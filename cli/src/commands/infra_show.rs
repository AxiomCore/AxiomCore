//! `axiom infra sandbox show <resource>` and `axiom infra sandbox purge <queue>`:
//! read-only views of the data in a running sandbox, and the one
//! data-changing maintenance command beside them (IF5 design contract
//! DC5-6 to DC5-9, section 2.2; part 70 §8.2).
//!
//! A resource is named by its logical id (`bucket.uploads`), by its bare
//! name when that is unique across kinds (`uploads`), or by the reserved
//! word `mail`. The physical name and native ids come from the
//! environment's state rows, never from the plan: a resource the plan
//! names but the engine does not hold yet is "not applied yet".
//!
//! Every view produces one document, `axiom-sandbox-show/v1` ([`ShowDoc`]).
//! `--json` prints it; the human tables are rendered from it; the Inspector
//! API returns it through [`show_document`]. Engine views never consume
//! anything: a queue is peeked (receive counts unchanged, receipt handles
//! redacted) and no `DELETE /_aws/*` route is ever called.
//!
//! Secret values are never part of the document. `--reveal` prints one only
//! to a terminal, or writes it to a new file given by `--out` (mode 0600);
//! the Inspector API has no reveal at all.
use super::infra_engine::{self as eng, Done, Fail, Project, Res};
use super::infra_sandbox::{self as sbx, Place};
use infra_engine::{EnvContext, StateStore};
use infra_model::enums::{ProviderKind, ResourceKind};
use infra_model::state::StateRow;
use infra_sandbox::engine::SandboxEngine;
use infra_sandbox::inspect::{GcsInspector, ItemKey, MailFilter, ObjectBody, Page, QueueRef, SandboxInspector, SecretValue};
use serde::Serialize;
use serde_json::{json, Value};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

/// The document format of every `show` view.
pub const SHOW_FORMAT: &str = "axiom-sandbox-show/v1";
/// Bytes of an object read for display (contract section 2.2).
pub const OBJECT_PREVIEW_BYTES: u64 = 64 * 1024;
/// Largest object `--out` writes.
const OBJECT_OUT_MAX: u64 = 256 * 1024 * 1024;
/// The kinds `show` has a view for.
pub const SHOWN_KINDS: [&str; 8] = ["bucket", "queue", "collection", "topic", "subscription", "secret", "encryptionKey", "scheduler"];
/// Reserved resource word for captured mail.
pub const MAIL: &str = "mail";

/// One `show` request, as the CLI parsed it or the Inspector API received it.
#[derive(Debug, Clone, Default)]
pub struct ShowRequest {
    /// Logical id, bare name or `mail`.
    pub resource: String,
    /// Object key (buckets only).
    pub object: Option<String>,
    /// Key prefix (buckets).
    pub prefix: Option<String>,
    /// Most items to return.
    pub limit: u32,
    /// Continuation token from the previous page.
    pub next: Option<String>,
    /// Partition key value (collections).
    pub key: Option<String>,
    /// Sort key value (collections; needs `key`).
    pub sort: Option<String>,
    /// Recipient filter (mail).
    pub to: Option<String>,
    /// Message id (mail).
    pub id: Option<String>,
}

/// `axiom-sandbox-show/v1` (contract section 2.2).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShowDoc {
    pub format: String,
    pub environment: String,
    pub resource: String,
    pub kind: String,
    pub provider: String,
    pub physical_name: Option<String>,
    /// `objects`, `object`, `messages`, `items`, `item`, `subscriptions`,
    /// `subscription`, `secret`, `key` or `mail`.
    pub view: String,
    /// The engine view type of `view`, serialised.
    pub items: Vec<Value>,
    pub next: Option<String>,
    pub truncated: bool,
    pub notes: Vec<String>,
}

// ---------------------------------------------------------------------------
// Resolution (DC5-6)

/// A resolved `show` target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Target {
    Mail,
    Resource { id: String, kind: ResourceKind },
}

/// Resolve a logical id, a unique bare name or `mail` against the plan.
pub(super) fn resolve(plan: &infra_model::plan::Plan, input: &str) -> std::result::Result<Target, Fail> {
    if input == MAIL {
        return Ok(Target::Mail);
    }
    if let Some(r) = plan.resources.iter().find(|r| r.id == input) {
        return Ok(Target::Resource { id: r.id.clone(), kind: r.kind });
    }
    let matches: Vec<_> = plan
        .resources
        .iter()
        .filter(|r| r.id.split_once('.').is_some_and(|(_, name)| name == input))
        .collect();
    match matches.as_slice() {
        [one] => Ok(Target::Resource { id: one.id.clone(), kind: one.kind }),
        [] => Err(Fail::new(
            "AXINFRA_SANDBOX_INSPECT",
            format!("`{input}` is not a resource of this project; name it as `kind.name` (for example `bucket.uploads`) or `mail`"),
        )),
        many => Err(Fail::new(
            "AXINFRA_SANDBOX_INSPECT",
            format!("`{input}` names more than one resource ({}); use the full id", many.iter().map(|r| r.id.as_str()).collect::<Vec<_>>().join(", ")),
        )),
    }
}

/// Refuse kinds `show` has no view for, before any state or engine is read.
fn check_kind(id: &str, kind: ResourceKind) -> std::result::Result<(), Fail> {
    if kind == ResourceKind::SqlDatabase {
        return Err(Fail::new(
            "AXINFRA_SANDBOX_INSPECT",
            format!("{id} runs on the bundled PostgreSQL, not in the sandbox; inspect it with `axiom database`"),
        ));
    }
    if !SHOWN_KINDS.contains(&kind.as_str()) {
        return Err(Fail::new(
            "AXINFRA_SANDBOX_INSPECT",
            format!("`show` has no view for {id} ({}); it shows {} and `mail`", kind.as_str(), SHOWN_KINDS.join(", ")),
        ));
    }
    Ok(())
}

/// The options each view accepts; anything else is refused rather than ignored.
fn check_options(id: &str, kind: Option<ResourceKind>, req: &ShowRequest) -> std::result::Result<(), Fail> {
    let bad = |opt: &str| Fail::new("AXINFRA_SANDBOX_INSPECT", format!("{opt} does not apply to {id}"));
    let is = |k: ResourceKind| kind == Some(k);
    if req.object.is_some() && !is(ResourceKind::Bucket) {
        return Err(bad("an object key"));
    }
    if req.prefix.is_some() && (!is(ResourceKind::Bucket) || req.object.is_some()) {
        return Err(bad("--prefix"));
    }
    if (req.key.is_some() || req.sort.is_some()) && !is(ResourceKind::Collection) {
        return Err(bad("--key/--sort"));
    }
    if req.sort.is_some() && req.key.is_none() {
        return Err(Fail::new("AXINFRA_SANDBOX_INSPECT", "--sort needs --key (the partition key value)"));
    }
    if (req.to.is_some() || req.id.is_some()) && kind.is_some() {
        return Err(bad("--to/--id"));
    }
    let pages = (is(ResourceKind::Bucket) && req.object.is_none()) || (is(ResourceKind::Collection) && req.sort.is_none());
    if req.next.is_some() && !pages {
        return Err(bad("--next"));
    }
    Ok(())
}

/// The state row of a resource, or "not applied yet".
fn state_row(p: &Project, env: &str, id: &str) -> std::result::Result<StateRow, Fail> {
    let cx = EnvContext::new(p.plan(), env, None)?;
    let state = if p.root().join(".axiom/infrastructure/state").is_dir() { p.store()?.read(&cx.env_key)? } else { None };
    state
        .as_ref()
        .and_then(|s| s.row(id))
        .cloned()
        .ok_or_else(|| Fail::new("AXINFRA_SANDBOX_INSPECT", format!("{id} is not applied yet in `{env}`; run `axiom infra apply --env {env}`")))
}

// ---------------------------------------------------------------------------
// Engines

/// The inspector of the AWS sandbox, with the deployer key.
async fn aws_inspector(p: &Project, env: &str) -> std::result::Result<Box<dyn SandboxInspector>, Fail> {
    let place = Place { root: p.root().to_path_buf(), env: env.to_owned() };
    let (record, deployer, _) = sbx::running_at(&place).await?;
    sbx::aws_engine()?
        .inspector(&record.endpoint(), &record.region, &deployer)
        .ok_or_else(|| Fail::new("AXINFRA_SANDBOX_INSPECT", "this engine cannot show data"))
}

/// The inspector of the GCP emulator named by `AXIOM_INFRA_GCP_ENDPOINT`.
fn gcp_inspector(env: &str) -> std::result::Result<Box<dyn SandboxInspector>, Fail> {
    let endpoint = std::env::var(eng::GCP_ENDPOINT_ENV)
        .ok()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("no GCP emulator for `{env}`; set {} to its loopback URL", eng::GCP_ENDPOINT_ENV)))?;
    let url = reqwest::Url::parse(&endpoint).map_err(|e| Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("{}: {e}", eng::GCP_ENDPOINT_ENV)))?;
    if !matches!(url.host_str(), Some("127.0.0.1") | Some("localhost") | Some("[::1]") | Some("::1")) {
        return Err(Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("{} must name a loopback address", eng::GCP_ENDPOINT_ENV)));
    }
    Ok(Box::new(GcsInspector::new(endpoint, None)))
}

/// Fidelity notes for one resource (and its engine) from the last report.
fn fidelity_notes(root: &Path, env: &str, resource: Option<&str>, provider: &str) -> Vec<String> {
    let path = super::infra_sandbox::sandbox_paths(root, env).fidelity();
    let Some(report) = std::fs::read(path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else {
        return Vec::new();
    };
    let mut notes = Vec::new();
    let engine_id = match provider {
        "aws" => "aws-emulator",
        "gcp" => "gcp-emulator",
        _ => "",
    };
    for e in report["engines"].as_array().into_iter().flatten().filter(|e| e["id"] == engine_id) {
        notes.extend(e["notes"].as_array().into_iter().flatten().filter_map(|n| n.as_str().map(str::to_owned)));
    }
    if let Some(id) = resource {
        for r in report["resources"].as_array().into_iter().flatten().filter(|r| r["resource"] == id) {
            if let Some(class) = r["class"].as_str().filter(|c| *c != "emulated") {
                notes.push(format!("class {class}"));
            }
            if r["probe"] == "failed" {
                notes.push(format!("probe failed{}", r["reason"].as_str().map(|x| format!(": {x}")).unwrap_or_default()));
            }
            if let Some(n) = r["note"].as_str() {
                notes.push(n.to_owned());
            }
        }
    }
    notes
}

fn to_values<T: Serialize>(items: &[T]) -> Vec<Value> {
    items.iter().map(|i| serde_json::to_value(i).unwrap_or(Value::Null)).collect()
}

// ---------------------------------------------------------------------------
// Views

/// What one view read, beside the document: the object bytes for `--out`,
/// the secret's engine name for `--reveal`. Neither ever reaches JSON.
pub(super) struct Shown {
    pub doc: ShowDoc,
    /// Bucket and key of an object view.
    object: Option<(String, String, ObjectBody)>,
    /// The engine name (ARN or physical name) of a secret view.
    secret: Option<String>,
    inspector: Option<Box<dyn SandboxInspector>>,
}

/// Build the document for one request. No secret value, no object bytes.
pub(super) async fn view(p: &Project, env: &str, req: &ShowRequest) -> std::result::Result<Shown, Fail> {
    p.emulated(env)?;
    let target = resolve(p.plan(), &req.resource)?;
    let limit = req.limit.clamp(1, 1000);
    let mut doc = ShowDoc {
        format: SHOW_FORMAT.to_owned(),
        environment: env.to_owned(),
        resource: String::new(),
        kind: String::new(),
        provider: "aws".to_owned(),
        physical_name: None,
        view: String::new(),
        items: Vec::new(),
        next: None,
        truncated: false,
        notes: Vec::new(),
    };
    let (id, kind) = match target {
        Target::Mail => {
            check_options(MAIL, None, req)?;
            let insp = aws_inspector(p, env).await?;
            let mut mail = insp.captured_mail(MailFilter { id: req.id.clone(), source: None, to: req.to.clone() }).await?;
            doc.truncated = mail.len() > limit as usize;
            mail.truncate(limit as usize);
            doc.resource = MAIL.to_owned();
            doc.kind = MAIL.to_owned();
            doc.view = "mail".to_owned();
            doc.items = to_values(&mail);
            doc.notes = fidelity_notes(p.root(), env, None, "aws");
            return Ok(Shown { doc, object: None, secret: None, inspector: Some(insp) });
        }
        Target::Resource { id, kind } => (id, kind),
    };
    check_kind(&id, kind)?;
    check_options(&id, Some(kind), req)?;
    let row = state_row(p, env, &id)?;
    let insp = match row.provider_kind {
        ProviderKind::Aws => aws_inspector(p, env).await?,
        ProviderKind::Gcp => gcp_inspector(env)?,
        other => {
            return Err(Fail::new("AXINFRA_SANDBOX_INSPECT", format!("{id} runs on provider kind {}, which has no sandbox view", other.as_str())));
        }
    };
    doc.resource = id.clone();
    doc.kind = kind.as_str().to_owned();
    doc.provider = row.provider_kind.as_str().to_owned();
    doc.physical_name = Some(row.physical_name.clone());
    doc.notes = fidelity_notes(p.root(), env, Some(&id), &doc.provider);
    let phys = row.physical_name.as_str();
    let arn_or_name = || row.native_ids.get("arn").cloned().unwrap_or_else(|| row.physical_name.clone());
    let page = Page { limit, token: req.next.clone() };
    let mut object = None;
    let mut secret = None;
    match kind {
        ResourceKind::Bucket => match &req.object {
            None => {
                let pg = insp.list_objects(phys, req.prefix.as_deref().unwrap_or(""), page).await?;
                doc.view = "objects".into();
                doc.items = to_values(&pg.objects);
                doc.truncated = pg.next.is_some();
                doc.next = pg.next;
            }
            Some(key) => {
                let body = insp.read_object(phys, key, OBJECT_PREVIEW_BYTES).await?;
                doc.view = "object".into();
                doc.truncated = body.truncated;
                let mut item = json!({"key": key, "contentType": body.content_type, "size": body.size, "truncated": body.truncated});
                if let Some(t) = &body.text {
                    item["text"] = json!(t);
                }
                doc.items = vec![item];
                object = Some((phys.to_owned(), key.clone(), body));
            }
        },
        ResourceKind::Queue => {
            // By name: the engine resolves the current URL, so a queue URL
            // recorded against an earlier port cannot mislead the peek.
            let msgs = insp.peek_queue(&QueueRef::Name(phys.to_owned()), limit).await?;
            doc.view = "messages".into();
            doc.truncated = msgs.len() >= limit as usize;
            doc.items = to_values(&msgs);
        }
        ResourceKind::Collection => match (&req.key, &req.sort) {
            (Some(k), Some(s)) => {
                let item = insp.get_item(phys, &ItemKey { partition: k.clone(), sort: Some(s.clone()) }).await?;
                doc.view = "item".into();
                doc.items = item.into_iter().collect();
                if doc.items.is_empty() {
                    doc.notes.push("no item has this key".into());
                }
            }
            (Some(k), None) => {
                let pg = insp.query_items(phys, k, page).await?;
                doc.view = "items".into();
                doc.items = pg.items;
                doc.truncated = pg.next.is_some();
                doc.next = pg.next;
            }
            _ => {
                let pg = insp.scan_items(phys, page).await?;
                doc.view = "items".into();
                doc.items = pg.items;
                doc.truncated = pg.next.is_some();
                doc.next = pg.next;
            }
        },
        ResourceKind::Topic => {
            let subs = insp.topic_subscriptions(&arn_or_name()).await?;
            doc.view = "subscriptions".into();
            doc.items = to_values(&subs);
        }
        ResourceKind::Subscription => {
            let arn = row
                .native_ids
                .get("arn")
                .cloned()
                .ok_or_else(|| Fail::new("AXINFRA_SANDBOX_INSPECT", format!("{id} has no subscription ARN in state; run `axiom infra apply --env {env}`")))?;
            let v = insp.subscription_attributes(&arn).await?;
            doc.view = "subscription".into();
            doc.items = to_values(&[v]);
        }
        ResourceKind::Secret => {
            let name = arn_or_name();
            let v = insp.describe_secret(&name).await?;
            doc.view = "secret".into();
            doc.items = to_values(&[v]);
            secret = Some(name);
        }
        ResourceKind::EncryptionKey => {
            let key = row.native_ids.get("keyId").cloned().unwrap_or_else(|| row.physical_name.clone());
            let v = insp.describe_key(&key).await?;
            doc.view = "key".into();
            doc.items = to_values(&[v]);
        }
        // The schedules of the scheduler's group (IF6: ESCHED's view).
        ResourceKind::Scheduler => {
            let schedules = insp.describe_schedules(phys).await?;
            doc.view = "schedules".into();
            doc.items = to_values(&schedules);
        }
        _ => unreachable!("check_kind admits only shown kinds"),
    }
    Ok(Shown { doc, object, secret, inspector: Some(insp) })
}

/// The Inspector API entry (DC5-10): the same document as `--json`, with no
/// reveal and no file output.
pub async fn show_document(start: &Path, env: Option<&str>, req: &ShowRequest) -> std::result::Result<ShowDoc, Fail> {
    let p = Project::load(start)?;
    let env = p.environment(env)?;
    super::infra_sandbox::refuse_stale(p.root(), &env)?;
    Ok(view(&p, &env, req).await?.doc)
}

// ---------------------------------------------------------------------------
// CLI

/// CLI-only output switches.
#[derive(Debug, Clone, Default)]
pub struct CliOutput {
    pub reveal: bool,
    pub out: Option<PathBuf>,
}

/// Write bytes to a new file only the user can read (0600). An existing file
/// is never overwritten.
fn write_private(path: &Path, bytes: &[u8]) -> std::result::Result<(), Fail> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let mut f = o.open(path).map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", format!("{}: {e} (an existing file is never overwritten)", path.display())))?;
    f.write_all(bytes).map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", format!("{}: {e}", path.display())))
}

fn secret_bytes(v: &SecretValue) -> Option<&[u8]> {
    v.string.as_deref().map(str::as_bytes).or(v.binary.as_deref())
}

/// `axiom infra sandbox show`.
pub(super) async fn run_show(start: &Path, env: Option<&str>, req: &ShowRequest, out: &CliOutput, as_json: bool) -> Res {
    let p = Project::load(start)?;
    let env = p.environment(env)?;
    super::infra_sandbox::refuse_stale(p.root(), &env)?;
    // Reveal rules first, so a refused reveal reads nothing (DC5-8).
    let to_terminal = std::io::stdout().is_terminal();
    if out.reveal {
        let is_secret = matches!(resolve(p.plan(), &req.resource)?, Target::Resource { kind: ResourceKind::Secret, .. });
        if !is_secret {
            return Err(Fail::new("AXINFRA_SANDBOX_INSPECT", "--reveal applies to secrets only"));
        }
        if out.out.is_none() && (as_json || !to_terminal) {
            return Err(Fail::new(
                "AXINFRA_SANDBOX_INSPECT",
                "--reveal prints a secret value only to a terminal; to keep it, write it to a new file with --out FILE",
            ));
        }
    }
    if let Some(path) = &out.out {
        if path.exists() {
            return Err(Fail::new("AXINFRA_SANDBOX_IO", format!("{} exists; --out writes a new file only", path.display())));
        }
    }
    let mut shown = view(&p, &env, req).await?;
    let mut revealed: Option<String> = None;
    let view_name = shown.doc.view.clone();
    match (view_name.as_str(), &out.out) {
        ("object", Some(path)) => {
            let (bucket, key, body) = shown.object.take().expect("object view");
            let bytes = if body.truncated {
                if body.size > OBJECT_OUT_MAX {
                    return Err(Fail::new("AXINFRA_SANDBOX_INSPECT", format!("{key} is {} bytes; --out writes at most {OBJECT_OUT_MAX}", body.size)));
                }
                let insp = shown.inspector.as_ref().expect("inspector");
                insp.read_object(&bucket, &key, body.size.max(1)).await?.bytes
            } else {
                body.bytes
            };
            write_private(path, &bytes)?;
            shown.doc.items[0]["writtenTo"] = json!(path);
            shown.doc.items[0]["writtenBytes"] = json!(bytes.len());
        }
        ("secret", _) if out.reveal => {
            let name = shown.secret.clone().expect("secret view");
            let insp = shown.inspector.as_ref().expect("inspector");
            let value = insp.secret_value(&name, None).await?;
            let bytes = secret_bytes(&value).ok_or_else(|| Fail::new("AXINFRA_SANDBOX_INSPECT", format!("{} has no value", shown.doc.resource)))?;
            match &out.out {
                Some(path) => {
                    write_private(path, bytes)?;
                    shown.doc.items[0]["valueWrittenTo"] = json!(path);
                }
                None => {
                    // Terminal only (checked above); never part of the document.
                    revealed = Some(match &value.string {
                        Some(s) => s.clone(),
                        None => format!("(binary, {} bytes; use --out FILE to save it)", bytes.len()),
                    });
                }
            }
        }
        (_, Some(_)) if !out.reveal => {
            return Err(Fail::new("AXINFRA_SANDBOX_INSPECT", "--out writes an object (`show bucket.x <key> --out FILE`) or, with --reveal, a secret value"));
        }
        _ => {}
    }
    let mut human = render(&shown.doc);
    if let Some(v) = revealed {
        human.push_str(&format!("\nValue: {v}"));
    }
    let json = serde_json::to_value(&shown.doc).map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", e.to_string()))?;
    Ok(Done::ok(json, human))
}

/// `axiom infra sandbox purge <queue>`: SQS `PurgeQueue` with the deployer
/// key, after a terminal confirmation or `--yes` (DC5-9).
/// The suffix that names a queue's dead-letter queue to `purge`.
const DEAD_LETTER_SUFFIX: &str = ".deadLetter";

/// Physical name of the SQS dead-letter queue the AWS driver creates for a queue.
fn dead_letter_name(queue: &str) -> String {
    infra_aws::kinds::queue::dlq_name(queue, queue.ends_with(".fifo"))
}

pub(super) async fn run_purge(start: &Path, env: Option<&str>, resource: &str, yes: bool) -> Res {
    let p = Project::load(start)?;
    let env = p.environment(env)?;
    super::infra_sandbox::refuse_stale(p.root(), &env)?;
    p.emulated(&env)?;
    // `<queue>.deadLetter` empties the queue's dead-letter queue (C11-6).
    let (base_input, dead_letter) = match resource.strip_suffix(DEAD_LETTER_SUFFIX) {
        Some(base) if !base.is_empty() => (base, true),
        _ => (resource, false),
    };
    let id = match resolve(p.plan(), base_input)? {
        Target::Resource { id, kind: ResourceKind::Queue } => id,
        Target::Resource { id, kind } => {
            return Err(Fail::new("AXINFRA_SANDBOX_INSPECT", format!("purge empties queues only; {id} is a {}", kind.as_str())));
        }
        Target::Mail => return Err(Fail::new("AXINFRA_SANDBOX_INSPECT", "purge empties queues only")),
    };
    let row = state_row(&p, &env, &id)?;
    if row.provider_kind != ProviderKind::Aws {
        return Err(Fail::new("AXINFRA_SANDBOX_INSPECT", format!("purge is offered for AWS queues only; {id} is on {}", row.provider_kind.as_str())));
    }
    let (id, phys) = if dead_letter {
        if !row.properties.iter().any(|p| p.name == "deadLetter") {
            return Err(Fail::new("AXINFRA_SANDBOX_INSPECT", format!("{id} has no deadLetter queue; purge {id} itself")));
        }
        (format!("{id}{DEAD_LETTER_SUFFIX}"), dead_letter_name(&row.physical_name))
    } else {
        (id, row.physical_name.clone())
    };
    let base = json!({"environment": env, "resource": id, "physicalName": phys});
    if !yes {
        let interactive = std::io::stdin().is_terminal() && std::env::var_os("CI").is_none();
        if !interactive {
            return Err(Fail::new(
                "AXINFRA_CHANGE_APPROVAL_REQUIRED",
                format!("purging {id} deletes every message in it; confirm in a terminal or pass --yes"),
            )
            .exit(eng::exit::APPROVAL)
            .data(base));
        }
        eprint!("Delete every message in {id} ({phys})? [y/N] ");
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        let _ = std::io::stdin().read_line(&mut answer);
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            return Err(Fail::new("AXINFRA_CHANGE_APPROVAL_REQUIRED", format!("not confirmed; nothing was purged from {id}")).exit(eng::exit::APPROVAL).data(base));
        }
    }
    let place = Place { root: p.root().to_path_buf(), env: env.clone() };
    let (record, deployer, _) = sbx::running_at(&place).await?;
    let maint = sbx::aws_engine()?
        .maintenance(&record.endpoint(), &record.region, &deployer)
        .ok_or_else(|| Fail::new("AXINFRA_SANDBOX_INSPECT", "this engine cannot purge queues"))?;
    maint.purge_queue(&QueueRef::Name(phys.clone())).await?;
    let mut j = base;
    j["purged"] = json!(true);
    Ok(Done::ok(j, format!("Purged {id} ({phys}).")))
}

// ---------------------------------------------------------------------------
// Tables

fn clip(s: &str, n: usize) -> String {
    let one: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    if one.chars().count() <= n {
        one
    } else {
        format!("{}…", one.chars().take(n).collect::<String>())
    }
}

fn s(v: &Value) -> String {
    match v {
        Value::String(x) => x.clone(),
        Value::Null => "-".into(),
        other => other.to_string(),
    }
}

/// A DynamoDB attribute value as plain JSON, for display.
fn plain(av: &Value) -> Value {
    let Some(obj) = av.as_object().filter(|o| o.len() == 1) else {
        return av.clone();
    };
    let (t, v) = obj.iter().next().expect("one entry");
    match t.as_str() {
        "S" | "B" => v.clone(),
        "N" => v.as_str().and_then(|n| serde_json::from_str::<Value>(n).ok()).unwrap_or_else(|| v.clone()),
        "BOOL" => v.clone(),
        "NULL" => Value::Null,
        "L" => Value::Array(v.as_array().into_iter().flatten().map(plain).collect()),
        "M" => Value::Object(v.as_object().into_iter().flatten().map(|(k, x)| (k.clone(), plain(x))).collect()),
        "SS" | "NS" | "BS" => v.clone(),
        _ => av.clone(),
    }
}

fn plain_item(item: &Value) -> Value {
    match item.as_object() {
        Some(o) => Value::Object(o.iter().map(|(k, v)| (k.clone(), plain(v))).collect()),
        None => item.clone(),
    }
}

/// The human rendering of a document.
pub(super) fn render(d: &ShowDoc) -> String {
    let head = match &d.physical_name {
        Some(p) => format!("{} ({p})", d.resource),
        None => d.resource.clone(),
    };
    let n = d.items.len();
    let mut out = match d.view.as_str() {
        "objects" if n == 0 => format!("{head}: no objects"),
        "objects" => {
            let mut t = format!("{head}: {n} object(s)");
            for o in &d.items {
                t.push_str(&format!("\n  {}  {} B  {}", s(&o["key"]), s(&o["size"]), s(&o["lastModified"])));
            }
            t
        }
        "object" => {
            let o = &d.items[0];
            let mut t = format!("{head} {}: {}, {} B", s(&o["key"]), s(&o["contentType"]), s(&o["size"]));
            match o["text"].as_str() {
                Some(text) => {
                    t.push('\n');
                    t.push_str(text);
                    if o["truncated"] == true {
                        t.push_str(&format!("\n… (first {} KiB shown)", OBJECT_PREVIEW_BYTES / 1024));
                    }
                }
                None if o.get("writtenTo").is_none() => t.push_str("\n(not text; use --out FILE to save it)"),
                None => {}
            }
            if let Some(p) = o["writtenTo"].as_str() {
                t.push_str(&format!("\nWrote {} bytes to {p}", s(&o["writtenBytes"])));
            }
            t
        }
        "messages" if n == 0 => format!("{head}: no messages"),
        "messages" => {
            let mut t = format!("{head}: {n} message(s), peeked (not received)");
            for m in &d.items {
                let count = m["attributes"]["ApproximateReceiveCount"].as_str().unwrap_or("0");
                let state = if m["receiptHandle"].is_null() { "visible" } else { "in flight" };
                t.push_str(&format!("\n  {}  received {count}x  {state}  {}", s(&m["messageId"]), clip(&s(&m["body"]), 120)));
            }
            t
        }
        "items" | "item" if n == 0 => format!("{head}: no items"),
        "items" | "item" => {
            let mut t = format!("{head}: {n} item(s)");
            for i in &d.items {
                t.push_str(&format!("\n  {}", clip(&plain_item(i).to_string(), 200)));
            }
            t
        }
        "subscriptions" if n == 0 => format!("{head}: no subscriptions"),
        "subscriptions" => {
            let mut t = format!("{head}: {n} subscription(s)");
            for x in &d.items {
                let pending = if x["pendingConfirmation"] == true { "  (pending confirmation)" } else { "" };
                t.push_str(&format!("\n  {}  {} → {}{pending}", s(&x["subscriptionArn"]), s(&x["protocol"]), s(&x["endpoint"])));
            }
            t
        }
        "subscription" => {
            let x = &d.items[0];
            format!(
                "{head}\n  arn       {}\n  topic     {}\n  protocol  {}\n  endpoint  {}\n  raw       {}\n  filter    {}",
                s(&x["subscriptionArn"]),
                s(&x["topicArn"]),
                s(&x["protocol"]),
                s(&x["endpoint"]),
                s(&x["rawMessageDelivery"]),
                s(&x["filterPolicy"])
            )
        }
        "secret" => {
            let x = &d.items[0];
            let mut t = format!(
                "{head}\n  arn          {}\n  created      {}\n  last changed {}\n  rotation     {}",
                s(&x["arn"]),
                s(&x["created"]),
                s(&x["lastChanged"]),
                s(&x["rotationEnabled"])
            );
            for v in x["versions"].as_array().into_iter().flatten() {
                let stages: Vec<String> = v["stages"].as_array().into_iter().flatten().map(s).collect();
                t.push_str(&format!("\n  version {}  {}  {}", s(&v["versionId"]), stages.join(","), s(&v["created"])));
            }
            if let Some(p) = x["valueWrittenTo"].as_str() {
                t.push_str(&format!("\nWrote the value to {p}"));
            }
            t
        }
        "key" => {
            let x = &d.items[0];
            format!(
                "{head}\n  key id   {}\n  state    {}\n  usage    {}\n  spec     {}\n  rotation {}",
                s(&x["keyId"]),
                s(&x["state"]),
                s(&x["usage"]),
                s(&x["spec"]),
                s(&x["rotationEnabled"])
            )
        }
        "schedules" if n == 0 => format!("{head}: no schedules"),
        "schedules" => {
            let mut t = format!("{head}: {n} schedule(s)");
            for x in &d.items {
                t.push_str(&format!(
                    "\n  {}  {} ({})  {}  job {}  → {}",
                    s(&x["name"]),
                    s(&x["expression"]),
                    s(&x["timezone"]),
                    s(&x["state"]),
                    s(&x["job"]),
                    s(&x["target"])
                ));
            }
            t
        }
        "mail" if n == 0 => "No captured mail.".to_owned(),
        "mail" => {
            let mut t = format!("{n} captured message(s)");
            for m in &d.items {
                let to: Vec<String> = m["to"].as_array().into_iter().flatten().map(s).collect();
                t.push_str(&format!("\n  {}  {} → {}  {}", s(&m["id"]), s(&m["source"]), to.join(", "), clip(&s(&m["subject"]), 80)));
            }
            t
        }
        other => format!("{head}: {other}"),
    };
    if let Some(next) = &d.next {
        out.push_str(&format!("\nMore: --next {next}"));
    } else if d.truncated && d.view != "object" {
        out.push_str("\nMore items exist; raise --limit");
    }
    for note in &d.notes {
        out.push_str(&format!("\nNote: {note}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(body: &str) -> infra_model::plan::Plan {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
        std::fs::write(dir.path().join("main.acore"), format!("project(id: \"t.infra\", version: \"1.0.0\")\nmodule t.infra\n\n{body}")).unwrap();
        let p = Project::load(dir.path()).unwrap_or_else(|f| panic!("{}: {}", f.code, f.message));
        p.plan().clone()
    }

    const SHOP: &str = "provider cloud(kind: ProviderKind.aws, default: true)\nbucket uploads(access: BucketAccess.private)\nqueue orders()\nqueue uploads2()\ncollection sessions(key: .id)\nenvironment sandbox(mode: EnvironmentMode.emulated)\n";

    #[test]
    fn resolves_ids_bare_names_and_mail() {
        let p = plan(SHOP);
        assert_eq!(resolve(&p, "mail").unwrap(), Target::Mail);
        assert_eq!(resolve(&p, "bucket.uploads").unwrap(), Target::Resource { id: "bucket.uploads".into(), kind: ResourceKind::Bucket });
        assert_eq!(resolve(&p, "orders").unwrap(), Target::Resource { id: "queue.orders".into(), kind: ResourceKind::Queue });
        let f = resolve(&p, "nothing").unwrap_err();
        assert_eq!(f.code, "AXINFRA_SANDBOX_INSPECT");
        assert!(f.message.contains("not a resource"), "{}", f.message);
    }

    #[test]
    fn ambiguous_bare_names_are_refused() {
        let p = plan("provider cloud(kind: ProviderKind.aws, default: true)\nbucket jobs(access: BucketAccess.private)\nqueue jobs()\nenvironment sandbox(mode: EnvironmentMode.emulated)\n");
        let f = resolve(&p, "jobs").unwrap_err();
        assert!(f.message.contains("bucket.jobs") && f.message.contains("queue.jobs"), "{}", f.message);
        assert!(resolve(&p, "queue.jobs").is_ok());
    }

    #[test]
    fn options_are_checked_per_view() {
        let r = |f: fn(&mut ShowRequest)| {
            let mut q = ShowRequest { limit: 10, ..Default::default() };
            f(&mut q);
            q
        };
        assert!(check_options("bucket.b", Some(ResourceKind::Bucket), &r(|q| q.object = Some("k".into()))).is_ok());
        assert!(check_options("queue.q", Some(ResourceKind::Queue), &r(|q| q.object = Some("k".into()))).is_err());
        assert!(check_options("collection.c", Some(ResourceKind::Collection), &r(|q| q.sort = Some("s".into()))).is_err());
        assert!(check_options("collection.c", Some(ResourceKind::Collection), &r(|q| {
            q.key = Some("k".into());
            q.next = Some("t".into());
        }))
        .is_ok());
        assert!(check_options("queue.q", Some(ResourceKind::Queue), &r(|q| q.next = Some("t".into()))).is_err());
        assert!(check_options("mail", None, &r(|q| q.to = Some("a@b".into()))).is_ok());
        assert!(check_options("bucket.b", Some(ResourceKind::Bucket), &r(|q| q.to = Some("a@b".into()))).is_err());
        assert!(check_kind("sqlDatabase.d", ResourceKind::SqlDatabase).unwrap_err().message.contains("axiom database"));
    }

    #[tokio::test]
    async fn not_applied_yet_before_any_engine() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
        std::fs::write(dir.path().join("main.acore"), format!("project(id: \"t.infra\", version: \"1.0.0\")\nmodule t.infra\n\n{SHOP}")).unwrap();
        let req = ShowRequest { resource: "uploads".into(), limit: 10, ..Default::default() };
        let f = run_show(dir.path(), None, &req, &CliOutput::default(), true).await.err().expect("refused");
        assert_eq!(f.code, "AXINFRA_SANDBOX_INSPECT");
        assert!(f.message.contains("not applied yet"), "{}", f.message);
        assert!(!dir.path().join(".axiom/infrastructure/sandbox").exists());
    }

    #[tokio::test]
    async fn reveal_is_refused_off_a_terminal_and_for_non_secrets() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
        std::fs::write(
            dir.path().join("main.acore"),
            "project(id: \"t.infra\", version: \"1.0.0\")\nmodule t.infra\n\nprovider cloud(kind: ProviderKind.aws, default: true)\nbucket b(access: BucketAccess.private)\nsecret k(purpose: SecretPurpose.authenticateHttp)\nenvironment sandbox(mode: EnvironmentMode.emulated)\n",
        )
        .unwrap();
        let reveal = CliOutput { reveal: true, out: None };
        let req = |r: &str| ShowRequest { resource: r.into(), limit: 10, ..Default::default() };
        // `--json` never carries a value, terminal or not.
        let f = run_show(dir.path(), None, &req("secret.k"), &reveal, true).await.err().expect("refused");
        assert!(f.message.contains("only to a terminal"), "{}", f.message);
        let f = run_show(dir.path(), None, &req("bucket.b"), &reveal, false).await.err().expect("refused");
        assert!(f.message.contains("secrets only"), "{}", f.message);
    }

    #[test]
    fn documents_render_and_serialise() {
        let doc = ShowDoc {
            format: SHOW_FORMAT.into(),
            environment: "sandbox".into(),
            resource: "queue.jobs".into(),
            kind: "queue".into(),
            provider: "aws".into(),
            physical_name: Some("p-jobs".into()),
            view: "messages".into(),
            items: vec![json!({"messageId": "m1", "body": "hi", "md5OfBody": null, "receiptHandle": "<redacted>", "attributes": {"ApproximateReceiveCount": "2"}, "messageAttributes": {}})],
            next: None,
            truncated: false,
            notes: vec!["unverifiedEngine".into()],
        };
        let j = serde_json::to_value(&doc).unwrap();
        assert_eq!(j["format"], SHOW_FORMAT);
        assert_eq!(j["physicalName"], "p-jobs");
        let h = render(&doc);
        assert!(h.contains("received 2x") && h.contains("in flight") && h.contains("Note: unverifiedEngine"), "{h}");
        assert_eq!(plain_item(&json!({"id": {"S": "a"}, "n": {"N": "3"}, "m": {"M": {"x": {"BOOL": true}}}})), json!({"id": "a", "n": 3, "m": {"x": true}}));
    }

    #[test]
    fn a_dead_letter_purge_names_the_driver_dead_letter_queue() {
        assert_eq!(dead_letter_name("obs-infra-jobs-sandbox-ab12cd"), "obs-infra-jobs-sandbox-ab12cd-dlq");
        assert_eq!(dead_letter_name("orders-dev-x1.fifo"), "orders-dev-x1-dlq.fifo");
        assert_eq!("jobs.deadLetter".strip_suffix(DEAD_LETTER_SUFFIX), Some("jobs"));
    }
}
