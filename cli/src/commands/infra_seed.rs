//! Seed files: declared data loaded into a sandbox (IF5 design contract
//! DC5-16, section 2.6, format `axiom-infrastructure-seed/v1`).
//!
//! A seed file is `seeds/<logical id>.seed.json` beside the infrastructure
//! project's sources. axiom-lib decodes and checks it
//! ([`Seed::decode`], [`Seed::check`]); this module does the I/O: it reads
//! the files, checks the canonical paths and sizes of the files they
//! reference, and writes the data to the running sandbox.
//!
//! **When.** Seeds load for a resource the first time it exists in the
//! sandbox: after an apply that created it (`axiom infra apply`, `axiom
//! run`, watch, the apply of `reset`), and on `sandbox up` for a resource
//! that exists but was never seeded. `seeded.json` in the sandbox folder
//! records, per resource, the instance id that was seeded, so a resource
//! that is deleted and created again (a new instance id) is seeded again,
//! and `reset` (which wipes the data and the state) seeds everything again.
//! A queue message is never sent twice to the same queue instance: its
//! `dedup` id is recorded.
//!
//! **How.** Through the engine's own data-plane client: SigV4 requests from
//! `infra_sandbox::http` (the client the sandbox inspector and maintenance
//! use), signed with the sandbox deployer key, against the loopback
//! endpoint. The data is written in the layout the backend's data-plane
//! cores read: an object is an S3 object; a collection item is the row
//! `{pk, sk?, b, v}` with `b` the item as canonical JSON; a queue message is
//! the payload as canonical JSON with the reserved `axiom-dedup` attribute;
//! a secret value is a Secrets Manager version. (The backend's cores live
//! in a private module of axiom-server; they are synchronous clients built
//! from a workload's deployment, not callable from here.)
//!
//! **Never printed:** a secret value, a message body or an object's
//! content. Messages and events name resources and counts only.
use super::infra_engine::{Fail, Project};
use super::infra_sandbox::{self as sbx};
use axiom_lib::infrastructure::seed::{self, codes, Seed, SeedOperation, SeedPut};
use axiom_lib::infrastructure::value::TypedValue;
use base64::Engine as _;
use infra_engine::{EnvContext, StateStore};
use infra_model::enums::{ProviderKind, ResourceKind};
use infra_model::plan::Plan;
use infra_model::state::{State, StateRow};
use infra_sandbox::engine::Endpoint;
use infra_sandbox::events::EventKind;
use infra_sandbox::http;
use infra_sandbox::sigv4::AccessKey;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Format of `seeded.json`.
pub const SEEDED_FORMAT: &str = "axiom-sandbox-seeded/v1";
/// Content type of a bucket object seeded from `text` without one.
const TEXT_CONTENT_TYPE: &str = "text/plain; charset=utf-8";
/// Content type of a bucket object seeded from `base64` or `file` without one.
const BINARY_CONTENT_TYPE: &str = "application/octet-stream";
/// Reserved queue attribute carrying the deduplication id (queue/v1 envelope).
const ATTR_DEDUP: &str = "axiom-dedup";

/// One seed file, read and checked.
#[derive(Debug)]
pub(super) struct SeedFile {
    /// Project-relative path (`seeds/bucket.uploads.seed.json`).
    pub path: String,
    pub seed: Seed,
    /// sha256 of the file bytes, hex.
    pub sha256: String,
}

/// What `seeded.json` remembers about one resource.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SeededResource {
    /// The instance id the seed was loaded into.
    instance_id: String,
    /// sha256 of the seed file that was loaded.
    seed_sha256: String,
    /// When (RFC 3339).
    at: String,
    /// Queue `dedup` ids sent to this instance.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    dedup: BTreeSet<String>,
}

/// `<sandbox dir>/seeded.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Seeded {
    format: String,
    resources: BTreeMap<String, SeededResource>,
}

impl Default for Seeded {
    fn default() -> Self {
        Self { format: SEEDED_FORMAT.into(), resources: BTreeMap::new() }
    }
}

/// Which seeds to load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Scope {
    /// Resources that exist and have not been seeded in their current instance.
    New,
    /// `New`, plus resources whose seed file changed since it was loaded
    /// (watch reloads an edited seed file). Objects and items are put again,
    /// messages with a `dedup` id not yet sent are sent, a secret gets a new
    /// version.
    Changed,
}

fn invalid(file: &str, message: impl std::fmt::Display) -> Fail {
    Fail::new(codes::SEED_INVALID, format!("{file}: {message}"))
}

fn from_infra(file: &str, e: axiom_lib::infrastructure::error::InfraError) -> Fail {
    let at = if e.path.is_empty() { String::new() } else { format!(" (at {})", e.path) };
    Fail::new(e.code, format!("{file}{at}: {}", e.message))
}

/// The project's seed folder.
pub(super) fn seed_dir(root: &Path) -> PathBuf {
    root.join(seed::SEED_DIR)
}

/// Read, decode and check every seed file of the project for `env`, in
/// file-name order. No `seeds/` folder: none. A file that is not
/// `<logical id>.seed.json` (for example under `seeds/files/`) is not a
/// seed file and is skipped.
pub(super) fn read_seeds(root: &Path, plan: &Plan, env: &str) -> Result<Vec<SeedFile>, Fail> {
    let dir = seed_dir(root);
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let canonical_root = std::fs::canonicalize(root).map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", format!("{}: {e}", root.display())))?;
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", format!("read {}: {e}", dir.display())))?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".seed.json"))
        .collect();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        let rel = format!("{}/{name}", seed::SEED_DIR);
        let Some(resource) = seed::resource_of_file_name(&name) else {
            return Err(invalid(&rel, "a seed file is named `<kind>.<name>.seed.json`, for example `bucket.uploads.seed.json`"));
        };
        let path = dir.join(&name);
        let real = inside(&canonical_root, &path, &rel)?;
        let len = std::fs::metadata(&real).map_err(|e| invalid(&rel, e))?.len();
        if len > seed::MAX_SEED_BYTES as u64 {
            return Err(invalid(&rel, format!("seed file is {len} bytes; the limit is {}", seed::MAX_SEED_BYTES)));
        }
        let bytes = std::fs::read(&real).map_err(|e| invalid(&rel, e))?;
        let parsed = Seed::decode(&bytes).map_err(|e| from_infra(&rel, e))?;
        if parsed.resource != resource {
            return Err(invalid(&rel, format!("the file is named for `{resource}` but seeds `{}`", parsed.resource)));
        }
        parsed.check(plan, env).map_err(|e| from_infra(&rel, e))?;
        let mut total = 0u64;
        for f in parsed.files() {
            let real = inside(&canonical_root, &root.join(f), &rel)?;
            total += std::fs::metadata(&real).map_err(|e| invalid(&rel, format!("{f}: {e}")))?.len();
        }
        seed::check_files_total(total).map_err(|e| from_infra(&rel, e))?;
        out.push(SeedFile { path: rel, seed: parsed, sha256: hex::encode(Sha256::digest(&bytes)) });
    }
    Ok(out)
}

/// The canonical path of `path`, refused unless it is a file inside the
/// project (links are followed).
fn inside(canonical_root: &Path, path: &Path, file: &str) -> Result<PathBuf, Fail> {
    let shown = path.strip_prefix(canonical_root).unwrap_or(path).display().to_string();
    let real = std::fs::canonicalize(path).map_err(|e| invalid(file, format!("{shown}: {e}")))?;
    if !real.starts_with(canonical_root) {
        return Err(invalid(file, format!("{shown} resolves outside the project")));
    }
    if real.strip_prefix(canonical_root).map(|r| r.starts_with(".axiom")).unwrap_or(false) {
        return Err(invalid(file, format!("{shown} resolves into `.axiom/`")));
    }
    if !real.is_file() {
        return Err(invalid(file, format!("{shown} is not a file")));
    }
    Ok(real)
}

fn seeded_path(root: &Path, env: &str, instance: Option<&str>) -> PathBuf {
    match instance {
        None => sbx::sandbox_paths(root, env).seeded(),
        Some(inst) => sbx::sandbox_paths(root, env).root.join(format!("seeded~{inst}.json")),
    }
}

fn read_seeded(root: &Path, env: &str, instance: Option<&str>) -> Seeded {
    let path = seeded_path(root, env, instance);
    match infra_sandbox::util::read_json::<Seeded>(&path) {
        Ok(s) if s.format == SEEDED_FORMAT => s,
        // Missing, unreadable or another format: nothing is known to be seeded.
        _ => Seeded::default(),
    }
}

fn write_seeded(root: &Path, env: &str, instance: Option<&str>, s: &Seeded) -> Result<(), Fail> {
    infra_sandbox::util::write_json(&seeded_path(root, env, instance), s, 0o600).map_err(Fail::from)
}

/// Forget what was seeded (the sandbox data was wiped).
pub(super) fn forget(root: &Path, env: &str) {
    let _ = std::fs::remove_file(seeded_path(root, env, None));
    if let Ok(entries) = std::fs::read_dir(&sbx::sandbox_paths(root, env).root) {
        for e in entries.flatten() {
            let name = e.file_name();
            let s = name.to_string_lossy();
            if s.starts_with("seeded~") && s.ends_with(".json") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

/// The data-plane client of the AWS sandbox.
pub(super) struct AwsSeeder {
    endpoint: Endpoint,
    region: String,
    key: AccessKey,
}

/// A data-plane failure, without the answer body (it can echo what was sent).
fn data_plane(resource: &str, what: &str, status: u16, body: &[u8]) -> Fail {
    let text = String::from_utf8_lossy(body);
    let code = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("__type").and_then(Value::as_str).map(|t| t.rsplit('#').next().unwrap_or(t).to_owned()))
        .or_else(|| http::xml_field(&text, "Code"))
        .filter(|c| c.len() <= 80 && c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '.' || ch == '_'))
        .unwrap_or_default();
    Fail::new("AXINFRA_SANDBOX_IO", format!("loading the seed of {resource}: {what} answered HTTP {status} {code}").trim_end().to_owned())
}

impl AwsSeeder {
    pub(super) fn new(endpoint: Endpoint, region: impl Into<String>, key: AccessKey) -> Self {
        Self { endpoint, region: region.into(), key }
    }

    async fn json(&self, resource: &str, service: &str, target: &str, content_type: &str, body: &Value) -> Result<Value, Fail> {
        let r = http::signed(
            &http::loopback_client(Duration::from_secs(30)),
            &self.endpoint.host_header(),
            "POST",
            "/",
            &[],
            &[("x-amz-target".into(), target.into()), ("content-type".into(), content_type.into())],
            &[],
            body.to_string().into_bytes(),
            service,
            &self.region,
            &self.key,
        )
        .await?;
        if r.status != 200 {
            return Err(data_plane(resource, target, r.status, &r.body));
        }
        Ok(serde_json::from_slice(&r.body).unwrap_or(Value::Null))
    }

    async fn put_object(&self, resource: &str, bucket: &str, key: &str, content_type: &str, bytes: Vec<u8>) -> Result<(), Fail> {
        let path = format!("/{}/{}", infra_sandbox::util::uri_encode(bucket, false), infra_sandbox::util::uri_encode(key, true));
        let r = http::signed(
            &http::loopback_client(Duration::from_secs(30)),
            &self.endpoint.host_header(),
            "PUT",
            &path,
            &[],
            &[("content-type".into(), content_type.into())],
            &[],
            bytes,
            "s3",
            &self.region,
            &self.key,
        )
        .await?;
        if !(200..300).contains(&r.status) {
            return Err(data_plane(resource, "PutObject", r.status, &r.body));
        }
        Ok(())
    }

    async fn put_item(&self, resource: &str, table: &str, item: Value) -> Result<(), Fail> {
        let body = json!({"TableName": table, "Item": item});
        self.json(resource, "dynamodb", "DynamoDB_20120810.PutItem", "application/x-amz-json-1.0", &body).await.map(|_| ())
    }

    async fn queue_url(&self, resource: &str, queue: &str) -> Result<String, Fail> {
        let v = self.json(resource, "sqs", "AmazonSQS.GetQueueUrl", "application/x-amz-json-1.0", &json!({"QueueName": queue})).await?;
        v["QueueUrl"].as_str().map(str::to_owned).ok_or_else(|| Fail::new("AXINFRA_SANDBOX_IO", format!("loading the seed of {resource}: GetQueueUrl returned no URL")))
    }

    async fn send(&self, resource: &str, url: &str, body: String, attributes: &BTreeMap<String, String>) -> Result<(), Fail> {
        let mut req = json!({"QueueUrl": url, "MessageBody": body});
        if !attributes.is_empty() {
            let m: serde_json::Map<String, Value> =
                attributes.iter().map(|(k, v)| (k.clone(), json!({"DataType": "String", "StringValue": v}))).collect();
            req["MessageAttributes"] = Value::Object(m);
        }
        self.json(resource, "sqs", "AmazonSQS.SendMessage", "application/x-amz-json-1.0", &req).await.map(|_| ())
    }

    async fn put_secret(&self, resource: &str, secret: &str, value: Vec<u8>) -> Result<(), Fail> {
        let mut req = json!({"SecretId": secret});
        match String::from_utf8(value) {
            Ok(text) => req["SecretString"] = Value::String(text),
            Err(e) => req["SecretBinary"] = Value::String(base64::engine::general_purpose::STANDARD.encode(e.into_bytes())),
        }
        self.json(resource, "secretsmanager", "secretsmanager.PutSecretValue", "application/x-amz-json-1.1", &req).await.map(|_| ())
    }
}

/// The key fields of a collection: `key`, then `sort` when it has one (the
/// environment's override first, as `Seed::check`).
fn collection_key_fields(plan: &Plan, env: &str, id: &str) -> Vec<String> {
    let Some(r) = plan.resource(id) else { return Vec::new() };
    let overridden = |name: &str| {
        plan.environment(env)
            .and_then(|e| e.overrides.iter().find(|o| o.resource == id))
            .and_then(|o| o.properties.iter().find(|p| p.name == name))
            .map(|p| &p.value)
    };
    ["key", "sort"]
        .into_iter()
        .filter_map(|name| match overridden(name).or_else(|| r.property(name)) {
            Some(TypedValue::String(field)) => Some(field.clone()),
            _ => None,
        })
        .collect()
}

/// A key component as the backend writes it: a string as is, a number as
/// its JSON text.
fn key_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// SQS refuses U+FFFE/U+FFFF; inside JSON strings they are escaped (the same
/// JSON value), as the backend's queue core does.
fn wire_body(body: &str) -> String {
    body.chars()
        .map(|c| if matches!(c, '\u{FFFE}' | '\u{FFFF}') { format!("\\u{:04x}", c as u32) } else { c.to_string() })
        .collect()
}

/// Contents of a project-relative file a seed references (checked again here).
fn read_file(root: &Path, file: &str, rel: &str) -> Result<Vec<u8>, Fail> {
    let canonical_root = std::fs::canonicalize(root).map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", format!("{}: {e}", root.display())))?;
    let real = inside(&canonical_root, &root.join(file), rel)?;
    std::fs::read(&real).map_err(|e| invalid(rel, format!("{file}: {e}")))
}

/// What one resource's seed did.
#[derive(Debug, Clone, Default)]
struct Loaded {
    puts: usize,
    sent: usize,
    skipped: usize,
    secret: bool,
}

impl Loaded {
    fn words(&self, kind: ResourceKind) -> String {
        let n = |k: usize, one: &str, many: &str| format!("{k} {}", if k == 1 { one } else { many });
        match kind {
            ResourceKind::Bucket => n(self.puts, "object", "objects"),
            ResourceKind::Collection => n(self.puts, "item", "items"),
            ResourceKind::Queue if self.skipped > 0 => format!("{}, {} already sent", n(self.sent, "message", "messages"), self.skipped),
            ResourceKind::Queue => n(self.sent, "message", "messages"),
            ResourceKind::Secret => "value".into(),
            _ => String::new(),
        }
    }
}

async fn load_one(
    seeder: &AwsSeeder,
    root: &Path,
    plan: &Plan,
    env: &str,
    file: &SeedFile,
    row: &StateRow,
    sent: &mut BTreeSet<String>,
) -> Result<Loaded, Fail> {
    let id = file.seed.resource.as_str();
    let phys = row.physical_name.as_str();
    let mut done = Loaded::default();
    match row.kind {
        ResourceKind::Bucket => {
            for op in &file.seed.operations {
                let SeedOperation::Put(SeedPut { key: Some(key), text, base64: b64, file: from, content_type, .. }) = op else { continue };
                let (bytes, default_type) = match (text, b64, from) {
                    (Some(t), _, _) => (t.clone().into_bytes(), TEXT_CONTENT_TYPE),
                    (_, Some(b), _) => (
                        base64::engine::general_purpose::STANDARD.decode(b).map_err(|_| invalid(&file.path, "not standard base64"))?,
                        BINARY_CONTENT_TYPE,
                    ),
                    (_, _, Some(f)) => (read_file(root, f, &file.path)?, BINARY_CONTENT_TYPE),
                    _ => continue,
                };
                seeder.put_object(id, phys, key, content_type.as_deref().unwrap_or(default_type), bytes).await?;
                done.puts += 1;
            }
        }
        ResourceKind::Collection => {
            let fields = collection_key_fields(plan, env, id);
            let Some(pk_field) = fields.first() else {
                return Err(invalid(&file.path, format!("{id} declares no key field")));
            };
            for (i, op) in file.seed.operations.iter().enumerate() {
                let SeedOperation::Put(SeedPut { item: Some(item @ Value::Object(m)), .. }) = op else { continue };
                let component = |f: &str| -> Result<String, Fail> {
                    let v = m.get(f).ok_or_else(|| invalid(&file.path, format!("operations[{i}].item: missing key field `{f}`")))?;
                    let s = key_text(v);
                    if s.is_empty() || s.len() > 512 || s.chars().any(|c| c <= '\u{1f}' || c == '\u{7f}') {
                        return Err(invalid(&file.path, format!("operations[{i}].item.{f}: a key is 1 to 512 bytes with no control characters")));
                    }
                    Ok(s)
                };
                let mut row_item = serde_json::Map::new();
                row_item.insert("pk".into(), json!({"S": component(pk_field)?}));
                if let Some(sort) = fields.get(1) {
                    row_item.insert("sk".into(), json!({"S": component(sort)?}));
                }
                let body = serde_jcs::to_string(item).map_err(|_| invalid(&file.path, format!("operations[{i}].item is not serialisable")))?;
                row_item.insert("b".into(), json!({"S": body}));
                row_item.insert("v".into(), json!({"S": uuid::Uuid::new_v4().simple().to_string()}));
                seeder.put_item(id, phys, Value::Object(row_item)).await?;
                done.puts += 1;
            }
        }
        ResourceKind::Queue => {
            let url = seeder.queue_url(id, phys).await?;
            for (i, op) in file.seed.operations.iter().enumerate() {
                let SeedOperation::Send(s) = op else { continue };
                if sent.contains(&s.dedup) {
                    done.skipped += 1;
                    continue;
                }
                let mut attributes = s.attributes.clone().unwrap_or_default();
                if let Some(bad) = attributes.keys().find(|k| {
                    let l = k.to_ascii_lowercase();
                    l.starts_with("axiom-") || l.starts_with("goog")
                }) {
                    return Err(invalid(&file.path, format!("operations[{i}].attributes: `{bad}` is reserved (names starting with `axiom-` or `goog`)")));
                }
                attributes.insert(ATTR_DEDUP.into(), s.dedup.clone());
                let body = serde_jcs::to_string(&s.body).map_err(|_| invalid(&file.path, format!("operations[{i}].body is not serialisable")))?;
                seeder.send(id, &url, wire_body(&body), &attributes).await?;
                sent.insert(s.dedup.clone());
                done.sent += 1;
            }
        }
        ResourceKind::Secret => {
            for op in &file.seed.operations {
                let SeedOperation::Value(v) = op else { continue };
                let bytes = match (&v.text, &v.file) {
                    (Some(t), _) => t.0.clone().into_bytes(),
                    (None, Some(f)) => read_file(root, f, &file.path)?,
                    _ => continue,
                };
                let target = row.native_ids.get("arn").cloned().unwrap_or_else(|| phys.to_owned());
                seeder.put_secret(id, &target, bytes).await?;
                done.secret = true;
            }
        }
        other => return Err(Fail::new(codes::SEED_KIND, format!("{}: a {other} takes no seed data", file.path))),
    }
    Ok(done)
}

/// Load the seeds `scope` selects into the running AWS sandbox of `env`.
/// Every seed file is read and checked first, so a bad file fails before
/// anything is written. Returns the JSON report and a human line, or
/// `None` when the project has no seed files.
pub(super) async fn load(
    p: &Project,
    env: &str,
    instance: Option<&str>,
    endpoint: Endpoint,
    region: &str,
    deployer: &AccessKey,
    scope: &Scope,
) -> Result<Option<(Value, String)>, Fail> {
    let root = p.root();
    let plan = p.plan();
    let files = read_seeds(root, plan, env)?;
    if files.is_empty() {
        return Ok(None);
    }
    let cx = EnvContext::new(plan, env, instance)?;
    let state: Option<State> = if root.join(".axiom/infrastructure/state").is_dir() { p.store()?.read(&cx.env_key)? } else { None };
    let mut seeded = read_seeded(root, env, instance);
    // A resource without a row, or with another instance, is no longer seeded.
    let before = seeded.clone();
    seeded.resources.retain(|id, r| state.as_ref().and_then(|s| s.row(id)).is_some_and(|row| row.instance_id == r.instance_id));
    let seeder = AwsSeeder::new(endpoint, region, deployer.clone());
    let mut loaded = Vec::new();
    let mut waiting = Vec::new();
    let mut skipped = Vec::new();
    let mut human = Vec::new();
    let mut failure = None;
    for file in &files {
        let id = file.seed.resource.as_str();
        let Some(row) = state.as_ref().and_then(|s| s.row(id)) else {
            waiting.push(json!(id));
            continue;
        };
        let wanted = match scope {
            Scope::New => !seeded.resources.contains_key(id),
            Scope::Changed => seeded.resources.get(id).is_none_or(|r| r.seed_sha256 != file.sha256),
        };
        if !wanted {
            continue;
        }
        if row.provider_kind != ProviderKind::Aws {
            skipped.push(json!({"resource": id, "reason": format!("seeds load into the AWS sandbox only; {id} is on {}", row.provider_kind.as_str())}));
            continue;
        }
        let entry = seeded.resources.entry(id.to_owned()).or_default();
        if entry.instance_id != row.instance_id {
            entry.dedup.clear();
        }
        let mut sent = entry.dedup.clone();
        let result = load_one(&seeder, root, plan, env, file, row, &mut sent).await;
        // Messages sent before a failure stay recorded, so a retry does not send them twice.
        entry.dedup = sent;
        match result {
            Ok(done) => {
                entry.instance_id = row.instance_id.clone();
                entry.seed_sha256 = file.sha256.clone();
                entry.at = infra_sandbox::events::now_rfc3339_millis();
                let words = done.words(row.kind);
                human.push(format!("{id} ({words})"));
                loaded.push(json!({
                    "resource": id, "file": file.path, "seedSha256": file.sha256,
                    "puts": done.puts, "sent": done.sent, "alreadySent": done.skipped, "secretValue": done.secret,
                }));
            }
            Err(f) => {
                if entry.instance_id.is_empty() {
                    // Never seeded: keep the dedup ids only.
                    if entry.dedup.is_empty() {
                        seeded.resources.remove(id);
                    } else {
                        entry.instance_id = row.instance_id.clone();
                    }
                }
                failure = Some(f);
                break;
            }
        }
    }
    if seeded != before {
        write_seeded(root, env, instance, &seeded)?;
    }
    if !loaded.is_empty() {
        sbx::record(root, env, EventKind::Seed, format!("seeded {}", human.join(", ")), None);
    }
    let report = json!({"loaded": loaded, "notApplied": waiting, "skipped": skipped});
    if let Some(f) = failure {
        if !loaded.is_empty() {
            sbx::record(root, env, EventKind::Error, format!("seeding stopped: {}", f.code), None);
        }
        return Err(f.data(json!({"seeds": report})));
    }
    let mut text = if human.is_empty() { String::new() } else { format!("Seeds loaded: {}", human.join(", ")) };
    for s in &skipped {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&format!("Seed skipped: {}", s["reason"].as_str().unwrap_or("")));
    }
    Ok(Some((report, text)))
}

/// The sandbox secret source pins a secret's `version` output (engine
/// M-D43), which apply reads before seeds give the secret a value. After
/// seeding, read each AWS secret row's current version again
/// (`DescribeSecret`, the `AWSCURRENT` stage) and write `outputs.json` with
/// it, so the link step pins the seeded version instead of refusing with
/// `AIN342`. Returns whether the file changed. Never reads a value.
pub(super) async fn refresh_secret_versions(p: &Project, env: &str, instance: Option<&str>, endpoint: Endpoint, region: &str, deployer: &AccessKey) -> Result<bool, Fail> {
    let root = p.root();
    if !root.join(".axiom/infrastructure/state").is_dir() {
        return Ok(false);
    }
    let cx = EnvContext::new(p.plan(), env, instance)?;
    let Some(state) = p.store()?.read(&cx.env_key)? else { return Ok(false) };
    let secrets: Vec<&StateRow> =
        state.resources.iter().filter(|r| r.kind == ResourceKind::Secret && r.provider_kind == ProviderKind::Aws).collect();
    if secrets.is_empty() {
        return Ok(false);
    }
    let dir = super::infra_link::environment_dir(root, env, instance);
    let Some(mut outputs) = super::infra_link::read_outputs(&dir).map_err(|e| Fail::new("AXINFRA_CLI", e.to_string()))? else { return Ok(false) };
    let seeder = AwsSeeder::new(endpoint, region, deployer.clone());
    let mut changed = false;
    for row in secrets {
        let target = row.native_ids.get("arn").cloned().unwrap_or_else(|| row.physical_name.clone());
        let v = seeder
            .json(&row.id, "secretsmanager", "secretsmanager.DescribeSecret", "application/x-amz-json-1.1", &json!({"SecretId": target}))
            .await?;
        let current = v["VersionIdsToStages"]
            .as_object()
            .and_then(|m| {
                m.iter().find(|(_, stages)| stages.as_array().is_some_and(|a| a.iter().any(|s| s == "AWSCURRENT"))).map(|(k, _)| k.clone())
            })
            .unwrap_or_default();
        let value = TypedValue::String(current);
        match outputs.attributes.binary_search_by(|a| (a.resource.as_str(), a.attribute.as_str()).cmp(&(row.id.as_str(), "version"))) {
            Ok(i) if outputs.attributes[i].value == value => {}
            Ok(i) => {
                outputs.attributes[i].value = value;
                changed = true;
            }
            Err(i) => {
                outputs.attributes.insert(
                    i,
                    axiom_lib::infrastructure::outputs::AttributeValue { resource: row.id.clone(), attribute: "version".into(), value },
                );
                changed = true;
            }
        }
    }
    if changed {
        let bytes = outputs.to_canonical_bytes().map_err(|e| Fail::new("AXINFRA_CLI", e.to_string()))?;
        super::infra_engine::write_private(&dir.join("outputs.json"), &bytes)?;
    }
    Ok(changed)
}

/// GCP counterpart of [`refresh_secret_versions`] (INT10). An emulated GCP
/// environment has no seeds (they load into the AWS sandbox only), so a GCP
/// secret is created empty and link refuses it (AIN342) until a version is
/// added in the emulator. A later no-op apply keeps the row's attributes, so
/// this pins each GCP secret's latest version in `outputs.json`: metadata
/// only (`versions/latest`, never `:access`), from the loopback emulator
/// named by `AXIOM_INFRA_GCP_ENDPOINT`. `Ok(false)` when there is nothing to
/// do (not emulated, no emulator, no GCP secret, no outputs).
pub(super) async fn refresh_gcp_secret_versions(p: &Project, env: &str, instance: Option<&str>) -> Result<bool, Fail> {
    let Some(endpoint) = std::env::var(super::infra_engine::GCP_ENDPOINT_ENV).ok().filter(|v| !v.is_empty()) else { return Ok(false) };
    refresh_gcp_secret_versions_at(p, env, instance, &endpoint).await
}

async fn refresh_gcp_secret_versions_at(p: &Project, env: &str, instance: Option<&str>, endpoint: &str) -> Result<bool, Fail> {
    let emulated = p.plan().environments.iter().any(|e| e.name == env && e.mode == infra_model::enums::Mode::Emulated);
    let root = p.root();
    if !emulated || !root.join(".axiom/infrastructure/state").is_dir() {
        return Ok(false);
    }
    let url = reqwest::Url::parse(endpoint).map_err(|e| Fail::new("AXINFRA_CLI", format!("{}: {e}", super::infra_engine::GCP_ENDPOINT_ENV)))?;
    if !matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]" | "::1")) {
        return Ok(false);
    }
    let cx = EnvContext::new(p.plan(), env, instance)?;
    let Some(state) = p.store()?.read(&cx.env_key)? else { return Ok(false) };
    let secrets: Vec<&StateRow> =
        state.resources.iter().filter(|r| r.kind == ResourceKind::Secret && r.provider_kind == ProviderKind::Gcp).collect();
    if secrets.is_empty() {
        return Ok(false);
    }
    let dir = super::infra_link::environment_dir(root, env, instance);
    let Some(mut outputs) = super::infra_link::read_outputs(&dir).map_err(|e| Fail::new("AXINFRA_CLI", e.to_string()))? else { return Ok(false) };
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| Fail::new("AXINFRA_CLI", e.to_string()))?;
    let base = endpoint.trim_end_matches('/');
    let mut changed = false;
    for row in secrets {
        let Some(name) = row.native_ids.get("name") else { continue };
        let response = client
            .get(format!("{base}/v1/{name}/versions/latest"))
            .send()
            .await
            .map_err(|e| Fail::new("AXINFRA_CLI", format!("{}: versions/latest: {e}", row.id)))?;
        let current = if response.status().is_success() {
            let body: serde_json::Value = serde_json::from_slice(&response.bytes().await.unwrap_or_default()).unwrap_or_default();
            let last = body["name"].as_str().unwrap_or_default().rsplit('/').next().unwrap_or_default().to_owned();
            if !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()) && !last.starts_with('0') { last } else { String::new() }
        } else {
            String::new()
        };
        let value = TypedValue::String(current);
        match outputs.attributes.binary_search_by(|a| (a.resource.as_str(), a.attribute.as_str()).cmp(&(row.id.as_str(), "version"))) {
            Ok(i) if outputs.attributes[i].value == value => {}
            Ok(i) => {
                outputs.attributes[i].value = value;
                changed = true;
            }
            Err(i) => {
                outputs.attributes.insert(
                    i,
                    axiom_lib::infrastructure::outputs::AttributeValue { resource: row.id.clone(), attribute: "version".into(), value },
                );
                changed = true;
            }
        }
    }
    if changed {
        let bytes = outputs.to_canonical_bytes().map_err(|e| Fail::new("AXINFRA_CLI", e.to_string()))?;
        super::infra_engine::write_private(&dir.join("outputs.json"), &bytes)?;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(dir: &Path, body: &str) {
        std::fs::write(dir.join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
        std::fs::write(dir.join("main.acore"), body).unwrap();
    }

    const SHOP: &str = "project(id: \"t.infra\", version: \"1.0.0\")\nmodule t.infra\n\nprovider cloud(kind: ProviderKind.aws, default: true)\n\nparameter prodAccount(type: String)\n\nbucket uploads(access: BucketAccess.private)\nqueue orders()\ncollection sessions(key: .id)\nsecret paymentKey(purpose: SecretPurpose.authenticateHttp)\ntopic events()\n\nenvironment sandbox(mode: EnvironmentMode.emulated)\nenvironment prod(mode: EnvironmentMode.live) {\n  parameter prodAccount(value: \"123456789012\")\n  provider cloud(region: \"ap-south-1\", account: Parameters.prodAccount)\n}\n";

    fn write(dir: &Path, rel: &str, body: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    fn load_project(dir: &Path) -> Project {
        Project::load(dir).unwrap_or_else(|f| panic!("{}: {}", f.code, f.message))
    }

    #[test]
    fn no_seed_folder_means_no_seeds() {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path(), SHOP);
        let p = load_project(dir.path());
        assert!(read_seeds(p.root(), p.plan(), "sandbox").unwrap().is_empty());
    }

    #[test]
    fn seed_files_are_read_checked_and_ordered() {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path(), SHOP);
        write(dir.path(), "seeds/queue.orders.seed.json", r#"{"format":"axiom-infrastructure-seed/v1","resource":"queue.orders","operations":[{"op":"send","body":{"n":1},"dedup":"m1"}]}"#);
        write(dir.path(), "seeds/bucket.uploads.seed.json", r#"{"format":"axiom-infrastructure-seed/v1","resource":"bucket.uploads","operations":[{"op":"put","key":"a.txt","file":"seeds/files/a.txt"}]}"#);
        write(dir.path(), "seeds/files/a.txt", "hello");
        write(dir.path(), "seeds/README.md", "not a seed");
        let p = load_project(dir.path());
        let seeds = read_seeds(p.root(), p.plan(), "sandbox").unwrap();
        let ids: Vec<&str> = seeds.iter().map(|s| s.seed.resource.as_str()).collect();
        assert_eq!(ids, ["bucket.uploads", "queue.orders"]);
        assert_eq!(seeds[0].sha256.len(), 64);
    }

    #[test]
    fn refusals_use_the_seed_codes_and_never_print_values() {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path(), SHOP);
        let p = load_project(dir.path());
        let check = |name: &str, body: &str| {
            let _ = std::fs::remove_dir_all(dir.path().join("seeds"));
            write(dir.path(), &format!("seeds/{name}"), body);
            read_seeds(p.root(), p.plan(), "sandbox").unwrap_err()
        };
        // A kind that takes no seed data.
        let f = check("topic.events.seed.json", r#"{"format":"axiom-infrastructure-seed/v1","resource":"topic.events","operations":[{"op":"put","key":"k","text":"x"}]}"#);
        assert_eq!(f.code, codes::SEED_KIND, "{}", f.message);
        // A resource the plan does not have.
        let f = check("bucket.missing.seed.json", r#"{"format":"axiom-infrastructure-seed/v1","resource":"bucket.missing","operations":[{"op":"put","key":"k","text":"x"}]}"#);
        assert_eq!(f.code, codes::SEED_INVALID);
        assert!(f.message.contains("seeds/bucket.missing.seed.json"), "{}", f.message);
        // File name and resource disagree.
        let f = check("bucket.other.seed.json", r#"{"format":"axiom-infrastructure-seed/v1","resource":"bucket.uploads","operations":[{"op":"put","key":"k","text":"x"}]}"#);
        assert_eq!(f.code, codes::SEED_INVALID);
        // A file outside the project, through a link.
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("x"), "secret-material-xyz").unwrap();
        let _ = std::fs::remove_dir_all(dir.path().join("seeds"));
        std::fs::create_dir_all(dir.path().join("seeds")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("x"), dir.path().join("seeds/link")).unwrap();
        write(dir.path(), "seeds/secret.paymentKey.seed.json", r#"{"format":"axiom-infrastructure-seed/v1","resource":"secret.paymentKey","operations":[{"op":"value","file":"seeds/link"}]}"#);
        let f = read_seeds(p.root(), p.plan(), "sandbox").unwrap_err();
        assert_eq!(f.code, codes::SEED_INVALID);
        assert!(f.message.contains("outside the project"), "{}", f.message);
        // A malformed secret seed never echoes its value.
        let f = check("secret.paymentKey.seed.json", r#"{"format":"axiom-infrastructure-seed/v1","resource":"secret.paymentKey","operations":[{"op":"value","text":42}]}"#);
        assert_eq!(f.code, codes::SEED_INVALID);
        assert!(!f.message.contains("42"), "{}", f.message);
        let f = check("secret.paymentKey.seed.json", r#"{"format":"axiom-infrastructure-seed/v1","resource":"secret.paymentKey","operations":[{"op":"value","text":"hunter2-value"},{"op":"value","text":"x"}]}"#);
        assert!(!f.message.contains("hunter2"), "{}", f.message);
        // Seeds are never read for a live environment.
        let _ = std::fs::remove_dir_all(dir.path().join("seeds"));
        write(dir.path(), "seeds/bucket.uploads.seed.json", r#"{"format":"axiom-infrastructure-seed/v1","resource":"bucket.uploads","operations":[{"op":"put","key":"k","text":"x"}]}"#);
        let f = read_seeds(p.root(), p.plan(), "prod").unwrap_err();
        assert_eq!(f.code, codes::SEED_INVALID);
        assert!(f.message.contains("live"), "{}", f.message);
    }

    #[test]
    fn seeded_record_round_trips_and_forget_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(sbx::sandbox_paths(dir.path(), "sandbox").root).unwrap();
        assert_eq!(read_seeded(dir.path(), "sandbox", None), Seeded::default());
        let mut s = Seeded::default();
        s.resources.insert(
            "queue.orders".into(),
            SeededResource { instance_id: "i-1".into(), seed_sha256: "ab".into(), at: "t".into(), dedup: ["m1".to_owned()].into() },
        );
        write_seeded(dir.path(), "sandbox", None, &s).unwrap();
        assert_eq!(read_seeded(dir.path(), "sandbox", None), s);
        write_seeded(dir.path(), "sandbox", Some("pr-1"), &s).unwrap();
        assert_eq!(read_seeded(dir.path(), "sandbox", Some("pr-1")), s);
        forget(dir.path(), "sandbox");
        assert_eq!(read_seeded(dir.path(), "sandbox", None), Seeded::default());
        assert_eq!(read_seeded(dir.path(), "sandbox", Some("pr-1")), Seeded::default());
    }

    #[test]
    fn collection_keys_and_wire_bodies() {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path(), SHOP);
        let p = load_project(dir.path());
        assert_eq!(collection_key_fields(p.plan(), "sandbox", "collection.sessions"), ["id"]);
        assert_eq!(key_text(&json!("a")), "a");
        assert_eq!(key_text(&json!(7)), "7");
        assert_eq!(wire_body("{\"a\":\"x\u{FFFF}\"}"), "{\"a\":\"x\\uffff\"}");
        let words = Loaded { sent: 1, skipped: 2, ..Default::default() }.words(ResourceKind::Queue);
        assert_eq!(words, "1 message, 2 already sent");
    }

    #[tokio::test]
    async fn refresh_gcp_secret_versions_uses_template_instance() {
        let dir = tempfile::tempdir().unwrap();
        let src = "project(id: \"t.infra\", version: \"1.0.0\")\nmodule t.infra\n\nprovider gcp(kind: ProviderKind.gcp, default: true)\nbucket uploads(access: BucketAccess.private)\nenvironment preview(mode: EnvironmentMode.emulated, instances: template(maxAge: 7d, max: 5))\n";
        project(dir.path(), src);
        std::fs::create_dir_all(dir.path().join(".axiom/infrastructure/state")).unwrap();
        let p = load_project(dir.path());
        assert_eq!(refresh_gcp_secret_versions_at(&p, "preview", Some("pr-1"), "http://127.0.0.1:4588").await.unwrap(), false);
        let err = refresh_gcp_secret_versions_at(&p, "preview", None, "http://127.0.0.1:4588").await.unwrap_err();
        assert_eq!(err.code, "AXINFRA_INSTANCE_REQUIRED");
    }
}
