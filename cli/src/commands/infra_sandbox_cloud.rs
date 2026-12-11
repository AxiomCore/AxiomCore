//! `axiom infra sandbox up | status | reset | down | env | show --cloud`: the hosted sandbox of
//! an emulated environment (IF15 design contract HS-7 to HS-10, HS-14, HS-15).
//!
//! The control plane runs one instance per project and emulated environment behind a
//! re-signing gateway. This CLI:
//!
//! * builds the **sandbox bundle** (`axiom-sandbox-bundle/v1`: the canonical plan, the seed
//!   files and every file a seed references, as their exact bytes), uploads it with its sha256
//!   and requests the instance (`up`); the instance applies the plan and loads the seed itself
//!   on every cold start (HS-7), so nothing is applied from here;
//! * keeps the gateway credentials **in memory only** (HS-10): they are fetched for the one
//!   command that needs them (`env`, `show`) and never written to the project, the profile or
//!   any state folder. A reset deploys a new revision with new keys, so every command fetches
//!   them again; none is cached across commands;
//! * refuses `--instance` (preview instances) with `AIN112` until environment instances land,
//!   and an `axiomCloud` provider with [`AXIOM_CLOUD_REFUSAL`] (HS-15), both before any request.
//!
//! The Cloud project is the one linked to the infrastructure folder (`axiom project link`).
use super::infra_engine::{self as eng, Done, Fail, Project, Res};
use super::infra_ci_login as ci_login;
use super::infra_seed;
use axiom_cloud::infra_sandbox::{InspectView, Sandbox, SandboxBundle, SandboxClient, SandboxCredentials, SandboxErrorCode, SandboxStatus, UpRequest};
use axiom_cloud::infrastructure::{EnvironmentRef, IdempotencyKey, InfraError};
use base64::Engine as _;
use infra_model::enums::{ProviderKind, ResourceKind};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::Path;
use std::time::{Duration, Instant};

// The test domain (`http://<instance>.sbx.localhost:<port>`) must never be accepted by a
// release build (HS-9).
#[cfg(all(feature = "hosted-sandbox-test-domain", not(debug_assertions)))]
compile_error!("the `hosted-sandbox-test-domain` feature is for tests only; a release build must not enable it");

/// HS-15: `up --cloud` on a contract with an `axiomCloud` provider (lead ruling L15-4:
/// `AIN297`; `AIN290` is the registry's external-subnet egress warning).
pub const AXIOM_CLOUD_REFUSAL: &str = "AIN297";
/// The bundle format the instance reseeds from (axiom-infra `infra-sandbox-host/src/reseed.rs`).
pub const BUNDLE_FORMAT: &str = "axiom-sandbox-bundle/v1";
/// Default wait for `up --cloud` to report ready.
const DEFAULT_WAIT: Duration = Duration::from_secs(300);
/// Most `show --cloud` retries while the instance cold-starts (`AXINFRA_SANDBOX_STARTING`).
const START_RETRIES: u32 = 60;

/// Flags shared by the `--cloud` forms.
#[derive(Debug, Clone, Default)]
pub struct CloudArgs {
    /// `--instance <name>`: a preview instance (refused until environment instances land).
    pub instance: Option<String>,
    /// `--yes`: confirm `reset` and `down` without a terminal prompt.
    pub yes: bool,
}

// ---------------------------------------------------------------------------
// Checks made before any request

/// `--instance` is refused until IF14's environment instances land (HS-14).
fn refuse_instance(args: &CloudArgs) -> Result<(), Fail> {
    match &args.instance {
        Some(i) => Err(Fail::new(
            "AIN112",
            format!("environment instances (`--instance {i}`) are not available in this version; a hosted sandbox serves the environment itself"),
        )),
        None => Ok(()),
    }
}

/// HS-15: an `axiomCloud` contract never gets an emulator. All-`axiomCloud` would route to a
/// `preview` environment instance (not available yet); a mixed contract is refused outright.
pub(super) fn refuse_axiom_cloud(plan: &infra_model::plan::Plan, env: &str) -> Result<(), Fail> {
    let used: Vec<ProviderKind> = plan
        .providers
        .iter()
        .filter(|prov| plan.resources.iter().any(|r| r.provider == prov.id))
        .map(|prov| prov.kind)
        .collect();
    let axiom = used.iter().filter(|k| **k == ProviderKind::AxiomCloud).count();
    if axiom == 0 {
        return Ok(());
    }
    let message = if axiom == used.len() {
        format!("`{env}` uses Axiom Cloud resources only; they are never emulated. A hosted preview of Axiom Cloud resources is not available in this version")
    } else {
        format!(
            "`{env}` mixes Axiom Cloud resources with emulated cloud resources; a hosted sandbox cannot serve real Axiom Cloud resources beside emulated ones. Use `axiom infra sandbox up` locally"
        )
    };
    Err(Fail::new(AXIOM_CLOUD_REFUSAL, message))
}

/// Resources a hosted instance cannot realise, refused before the upload: everything the local
/// sandbox refuses, plus local-engine kinds (`sqlDatabase`), which have no hosted engine.
fn refuse_unhosted(p: &Project) -> Result<(), Fail> {
    let resources = super::infra_sandbox::planned_resources(p.plan())?;
    super::infra_sandbox::check_classes(&resources)?;
    let plan = p.plan();
    for r in &plan.resources {
        let kind = plan.provider(&r.provider).map(|x| x.kind);
        if kind == Some(ProviderKind::Local) || r.kind == ResourceKind::SqlDatabase {
            return Err(Fail::new(
                "AXINFRA_SANDBOX_CLASS",
                format!("{}: {} has no hosted sandbox engine (sandbox class: unsupported (hosted)); use `axiom infra sandbox up` locally", r.id, r.kind.as_str()),
            ));
        }
    }
    if !plan.resources.iter().any(|r| matches!(plan.provider(&r.provider).map(|x| x.kind), Some(ProviderKind::Aws | ProviderKind::Gcp))) {
        return Err(Fail::new("AXINFRA_PROVIDER_UNBOUND", "the environment declares no AWS or GCP resource; there is nothing for a hosted sandbox to serve"));
    }
    Ok(())
}

/// `--yes`, or a terminal confirmation.
fn confirm(yes: bool, question: &str) -> Result<(), Fail> {
    if yes {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        return Err(Fail::new("AXINFRA_CLI", format!("{question} Nothing was changed: pass --yes to confirm when not on a terminal.")));
    }
    match dialoguer::Confirm::new().with_prompt(question).default(false).interact() {
        Ok(true) => Ok(()),
        Ok(false) => Err(Fail::new("AXINFRA_CLI", "cancelled; nothing was changed")),
        Err(e) => Err(Fail::new("AXINFRA_CLI", e.to_string())),
    }
}

// ---------------------------------------------------------------------------
// Bundle

/// A built bundle: its bytes and sha256 (hex).
pub(super) struct Built {
    pub bytes: Vec<u8>,
    pub sha256: String,
    pub plan_sha256: String,
    pub seeds: usize,
    pub files: usize,
}

/// `axiom-sandbox-bundle/v1`: the canonical plan, every seed file of `env` and every file a
/// seed references, base64 of their exact bytes, so the digests the instance reports are the
/// ones computed here.
pub(super) fn build_bundle(p: &Project, env: &str) -> Result<Built, Fail> {
    let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
    let plan_bytes = infra_model::codec::Document::to_canonical_bytes(p.plan())?;
    let root = p.root();
    let seeds = infra_seed::read_seeds(root, p.plan(), env)?;
    let canonical_root = std::fs::canonicalize(root).map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", format!("{}: {e}", root.display())))?;
    let read = |rel: &str| -> Result<Vec<u8>, Fail> {
        // read_seeds checked that each path stays inside the project; check again.
        let real = std::fs::canonicalize(root.join(rel)).map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", format!("{rel}: {e}")))?;
        if !real.starts_with(&canonical_root) {
            return Err(Fail::new("AXINFRA_SANDBOX_IO", format!("{rel} is outside the project")));
        }
        std::fs::read(&real).map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", format!("{rel}: {e}")))
    };
    let mut seed_map = BTreeMap::new();
    let mut file_map = BTreeMap::new();
    for s in &seeds {
        seed_map.insert(s.path.clone(), b64(&read(&s.path)?));
        for f in s.seed.files() {
            if !file_map.contains_key(f) {
                file_map.insert(f.to_owned(), b64(&read(f)?));
            }
        }
    }
    let doc = json!({"format": BUNDLE_FORMAT, "environment": env, "plan": b64(&plan_bytes), "seeds": seed_map, "files": file_map});
    let bytes = serde_json::to_vec(&doc).map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", e.to_string()))?;
    Ok(Built {
        sha256: hex::encode(Sha256::digest(&bytes)),
        plan_sha256: hex::encode(Sha256::digest(&plan_bytes)),
        seeds: seed_map.len(),
        files: file_map.len(),
        bytes,
    })
}

// ---------------------------------------------------------------------------
// Control plane

/// A failure of the control plane, with its code when it sent one.
fn cloud_fail(e: InfraError) -> Fail {
    match &e {
        InfraError::Api(api) => {
            let code = api.code.as_str().to_owned();
            let message = api.message.clone().unwrap_or_else(|| format!("Axiom Cloud refused the request (HTTP {})", api.status));
            let mut f = Fail::new(code, message);
            if let Some(id) = &api.request_id {
                f = f.data(json!({"requestId": id}));
            }
            f
        }
        _ => Fail::new("AXINFRA_CLOUD", e.to_string()),
    }
}

/// The sandbox client and the environment reference of the Cloud project linked to the
/// infrastructure folder: the signed-in session's, or in a trusted GitHub Actions job the CI
/// token R14 exchanges for the job's OIDC token (F2; `auth.json` is never read there).
async fn connect(root: &Path, env: &str) -> Result<(SandboxClient, EnvironmentRef), Fail> {
    let vars = |k: &str| std::env::var(k).ok();
    if let ci_login::Login::GithubActions(request) = ci_login::select(&vars)? {
        return connect_ci(env, &request, &vars).await;
    }
    let client = crate::auth_store::authenticated_cloud_client()
        .map_err(|e| Fail::new("AXINFRA_CLOUD_AUTH", format!("you are not signed in to Axiom Cloud; run `axiom login` ({e})")))?;
    let linked = [root.to_path_buf(), std::env::current_dir().unwrap_or_default()]
        .iter()
        .find_map(|dir| crate::auth_store::get_project_id(dir).ok().flatten())
        .ok_or_else(|| {
            Fail::new("AXINFRA_CLOUD_PROJECT", format!("{} is not linked to an Axiom Cloud project; run `axiom project link` there", root.display()))
        })?;
    let projects = client.list_projects().await.map_err(|e| Fail::new("AXINFRA_CLOUD", format!("could not list your Axiom Cloud projects: {e}")))?;
    let slug = projects
        .iter()
        .find(|p| p.id == linked || p.slug == linked)
        .map(|p| p.slug.clone())
        .ok_or_else(|| Fail::new("AXINFRA_CLOUD_PROJECT", "the Axiom Cloud project linked to this folder is no longer available; run `axiom project link`"))?;
    let sandbox = client.infra_sandbox().await.map_err(cloud_fail)?;
    let reference = EnvironmentRef::new(slug, env).map_err(cloud_fail)?;
    Ok((sandbox, reference))
}

/// A trusted GitHub Actions job: the project is `AXIOM_CLOUD_PROJECT` (slug or id, both
/// accepted by R14 and the sandbox routes; the folder link lives in `auth.json`, which CI never
/// reads). The CI token is scoped to that project and `env`, so a CI login manages only the
/// environment it was issued for.
async fn connect_ci(env: &str, request: &ci_login::OidcRequest, vars: &dyn Fn(&str) -> Option<String>) -> Result<(SandboxClient, EnvironmentRef), Fail> {
    let project = vars(ci_login::CLOUD_PROJECT_VAR).map(|v| v.trim().to_owned()).filter(|v| !v.is_empty()).ok_or_else(|| {
        Fail::new("AXINFRA_CLOUD_PROJECT", format!("no Axiom Cloud project for this CI job: set {} to the project slug", ci_login::CLOUD_PROJECT_VAR))
    })?;
    let audience = ci_login::audience(vars, &project)?;
    let base = axiom_cloud::cloud_base_url().map_err(|e| Fail::new("AXINFRA_CLOUD", e.to_string()))?;
    let grant = ci_login::exchange(request, &base, &project, env, &audience, cloud_fail).await?;
    let sandbox = SandboxClient::new(&base, grant.credential()).map_err(cloud_fail)?;
    let reference = EnvironmentRef::new(project, env).map_err(cloud_fail)?;
    Ok((sandbox, reference))
}

/// The live hosted sandbox of `env` for the link step (IF15 HS-11): the instance Axiom Cloud
/// reports, while it is ready or being started or reset, with its gateway's exact host. `None`
/// when the environment has none, or only a failed, expiring or deleted one. Never fetches a
/// credential.
pub(super) async fn live_sandbox(root: &Path, env: &str) -> Result<Option<axiom_lib::infrastructure::link::HostedSandbox>, Fail> {
    let (client, env_ref) = connect(root, env).await?;
    let Some(s) = client.status(&env_ref).await.map_err(cloud_fail)? else { return Ok(None) };
    if !(s.status == SandboxStatus::Ready || s.status.is_pending()) {
        return Ok(None);
    }
    let Some(endpoint) = &s.endpoint else { return Ok(None) };
    let host = url::Url::parse(endpoint)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .filter(|h| axiom_lib::backend::is_exact_host(h))
        .ok_or_else(|| Fail::new("AXINFRA_CLOUD", format!("the hosted sandbox of `{env}` reports an endpoint with no exact host")))?;
    Ok(Some(axiom_lib::infrastructure::link::HostedSandbox { environment: env.to_owned(), host }))
}

/// Stage 3 (IF15 HS-13) for the link step: the folder is linked to an Axiom Cloud project the
/// signed-in session reaches. The hosts a link derives still need an approval before a deploy.
pub(super) async fn cloud_project(root: &Path, env: &str) -> Result<(), Fail> {
    connect(root, env).await.map(|_| ())
}

/// The API's sandbox view as the CLI prints it (`--json` `sandbox`): the fields the control
/// plane sent, unchanged, absent ones left out. It never carries a key.
pub(super) fn sandbox_json(s: &Sandbox) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), json!(s.id));
    m.insert("environment".into(), json!(s.environment));
    m.insert("instanceId".into(), json!(s.instance_id));
    m.insert("status".into(), json!(s.status.as_str()));
    m.insert("revision".into(), json!(s.revision));
    m.insert("requestedAt".into(), json!(s.requested_at));
    let mut opt = |k: &str, v: &Option<String>| {
        if let Some(v) = v {
            m.insert(k.into(), json!(v));
        }
    };
    opt("endpoint", &s.endpoint);
    opt("bundleId", &s.bundle_id);
    opt("readyAt", &s.ready_at);
    opt("expiresAt", &s.expires_at);
    if let Some(h) = &s.health {
        let mut hm = Map::new();
        hm.insert("status".into(), json!(h.status));
        if let Some(d) = &h.detail {
            hm.insert("detail".into(), json!(d));
        }
        if let Some(c) = &h.checked_at {
            hm.insert("checkedAt".into(), json!(c));
        }
        m.insert("health".into(), Value::Object(hm));
    }
    if let Some(f) = &s.failure {
        m.insert("failure".into(), json!({"code": f.code, "message": f.message}));
    }
    Value::Object(m)
}

fn sandbox_human(env: &str, s: &Sandbox) -> String {
    let mut h = format!("Hosted sandbox `{env}`: {} (revision {}, instance {})", s.status, s.revision, s.instance_id);
    if let Some(e) = &s.endpoint {
        h.push_str(&format!("\n  endpoint  {e}"));
    }
    if let Some(hl) = &s.health {
        h.push_str(&format!("\n  health    {}", hl.status));
    }
    if let Some(x) = &s.expires_at {
        h.push_str(&format!("\n  expires   {x}"));
    }
    if let Some(f) = &s.failure {
        h.push_str(&format!("\n  failed    {}: {}", f.code, f.message));
    }
    h
}

fn done(env: &str, s: &Sandbox, human: String, extra: Value) -> Done {
    let mut j = json!({"environment": env, "cloud": true, "sandbox": sandbox_json(s)});
    if let (Some(o), Value::Object(x)) = (j.as_object_mut(), extra) {
        o.extend(x);
    }
    Done::ok(j, human)
}

// ---------------------------------------------------------------------------
// Commands

/// `up --cloud`: upload the bundle, request the instance, wait until it is ready.
pub(super) async fn up(start: &Path, named: Option<&str>, args: &CloudArgs, wait: bool) -> Res {
    refuse_instance(args)?;
    let p = Project::load(start)?;
    let env = p.environment(named)?;
    p.emulated(&env)?;
    refuse_axiom_cloud(p.plan(), &env)?;
    refuse_unhosted(&p)?;
    let built = build_bundle(&p, &env)?;
    let (client, env_ref) = connect(p.root(), &env).await?;
    let bundle = SandboxBundle::new(built.bytes).and_then(|b| b.with_sha256(built.sha256.clone())).map_err(cloud_fail)?;
    let uploaded = client.upload_bundle(&env_ref, &bundle).await.map_err(cloud_fail)?;
    let key = IdempotencyKey::generate();
    let request = UpRequest::new(uploaded.bundle.bundle_id.clone());
    let outcome = match client.up(&env_ref, &request, &key).await {
        Err(e) if e.is_retryable() => client.up(&env_ref, &request, &key).await,
        other => other,
    }
    .map_err(cloud_fail)?;
    let mut sandbox = outcome.sandbox;
    if wait {
        sandbox = wait_ready(&client, &env_ref, sandbox, DEFAULT_WAIT).await?;
    }
    let extra = json!({
        "bundle": {"id": uploaded.bundle.bundle_id, "sha256": built.sha256, "planSha256": built.plan_sha256, "sizeBytes": uploaded.bundle.size_bytes, "seeds": built.seeds, "files": built.files},
        "created": outcome.created,
    });
    let mut human = sandbox_human(&env, &sandbox);
    human.push_str(&format!(
        "\n  bundle    {} ({} seed file(s), sha256 {})",
        uploaded.bundle.bundle_id,
        built.seeds,
        &built.sha256[..12]
    ));
    if sandbox.status == SandboxStatus::Ready {
        human.push_str(&format!("\nCredentials stay in memory: `axiom infra sandbox env --cloud --env {env}` prints them for one shell."));
    }
    Ok(done(&env, &sandbox, human, extra))
}

/// Poll the instance until it is ready; a failed or deleted one is an error.
async fn wait_ready(client: &SandboxClient, env_ref: &EnvironmentRef, mut s: Sandbox, limit: Duration) -> Result<Sandbox, Fail> {
    let started = Instant::now();
    let mut last = String::new();
    loop {
        if s.status == SandboxStatus::Ready {
            return Ok(s);
        }
        if s.status.is_terminal() {
            let why = s.failure.as_ref().map(|f| format!(": {}: {}", f.code, f.message)).unwrap_or_default();
            return Err(Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("the hosted sandbox is {}{why}", s.status)).data(json!({"sandbox": sandbox_json(&s)})));
        }
        if started.elapsed() > limit {
            return Err(Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("the hosted sandbox is still {} after {} s; `axiom infra sandbox status --cloud` follows it", s.status, limit.as_secs()))
                .data(json!({"sandbox": sandbox_json(&s)})));
        }
        if s.status.as_str() != last {
            last = s.status.as_str().to_owned();
            eprintln!("Hosted sandbox: {last}…");
        }
        tokio::time::sleep(Duration::from_millis(1000)).await;
        s = client.status(env_ref).await.map_err(cloud_fail)?.ok_or_else(|| Fail::new("AXINFRA_SANDBOX_NOT_FOUND", "the hosted sandbox disappeared while starting"))?;
    }
}

/// `status --cloud`: the instance, or none.
pub(super) async fn status(start: &Path, named: Option<&str>, args: &CloudArgs) -> Res {
    refuse_instance(args)?;
    let p = Project::load(start)?;
    let env = p.environment(named)?;
    p.emulated(&env)?;
    let (client, env_ref) = connect(p.root(), &env).await?;
    match client.status(&env_ref).await.map_err(cloud_fail)? {
        Some(s) => Ok(done(&env, &s, sandbox_human(&env, &s), json!({}))),
        None => Ok(Done::ok(
            json!({"environment": env, "cloud": true, "sandbox": Value::Null}),
            format!("Hosted sandbox `{env}`: none (run `axiom infra sandbox up --cloud --env {env}`)"),
        )),
    }
}

/// `reset --cloud`: a new revision from the same bundle, with new keys (HS-8). Credentials
/// fetched before the reset stop working; `env --cloud` fetches the new ones.
pub(super) async fn reset(start: &Path, named: Option<&str>, args: &CloudArgs) -> Res {
    refuse_instance(args)?;
    let p = Project::load(start)?;
    let env = p.environment(named)?;
    p.emulated(&env)?;
    confirm(args.yes, &format!("Replace the hosted sandbox of `{env}` with a fresh instance (its data and keys are replaced)?"))?;
    let (client, env_ref) = connect(p.root(), &env).await?;
    let key = IdempotencyKey::generate();
    let outcome = match client.reset(&env_ref, &key).await {
        Err(e) if e.is_retryable() => client.reset(&env_ref, &key).await,
        other => other,
    }
    .map_err(cloud_fail)?;
    let mut human = sandbox_human(&env, &outcome.sandbox);
    human.push_str("\nA new revision is starting with new keys; fetch them again with `axiom infra sandbox env --cloud`.");
    Ok(done(&env, &outcome.sandbox, human, json!({})))
}

/// `down --cloud`: delete the instance (its data was never persisted).
pub(super) async fn down(start: &Path, named: Option<&str>, args: &CloudArgs) -> Res {
    refuse_instance(args)?;
    let p = Project::load(start)?;
    let env = p.environment(named)?;
    p.emulated(&env)?;
    confirm(args.yes, &format!("Delete the hosted sandbox of `{env}`?"))?;
    let (client, env_ref) = connect(p.root(), &env).await?;
    let key = IdempotencyKey::generate();
    let outcome = match client.down(&env_ref, &key).await {
        Err(e) if e.is_retryable() => client.down(&env_ref, &key).await,
        other => other,
    }
    .map_err(cloud_fail)?;
    let human = format!("{}\nThe hosted sandbox is being deleted.", sandbox_human(&env, &outcome.sandbox));
    Ok(done(&env, &outcome.sandbox, human, json!({})))
}

/// The current revision's gateway credentials (in memory; a fresh fetch every time).
async fn credentials(client: &SandboxClient, env_ref: &EnvironmentRef) -> Result<SandboxCredentials, Fail> {
    client.credentials(env_ref).await.map_err(cloud_fail)
}

/// `env --cloud`: `export` lines for one shell (HS-10: printed on request, never stored).
pub(super) async fn env_vars(start: &Path, named: Option<&str>, args: &CloudArgs) -> Res {
    refuse_instance(args)?;
    let p = Project::load(start)?;
    let env = p.environment(named)?;
    let penv = p.emulated(&env)?;
    let (client, env_ref) = connect(p.root(), &env).await?;
    let c = credentials(&client, &env_ref).await?;
    let plan = p.plan();
    let uses = |k: ProviderKind| plan.providers.iter().any(|x| x.kind == k && plan.resources.iter().any(|r| r.provider == x.id));
    let mut vars: Vec<(&'static str, String)> = Vec::new();
    if uses(ProviderKind::Aws) {
        vars.push(("AWS_ENDPOINT_URL", c.endpoint.clone()));
        vars.push(("AWS_REGION", super::infra_sandbox::aws_region(plan, penv)));
        vars.push(("AWS_ACCESS_KEY_ID", c.aws.access_key_id.expose().to_owned()));
        vars.push(("AWS_SECRET_ACCESS_KEY", c.aws.secret_access_key.expose().to_owned()));
    }
    if uses(ProviderKind::Gcp) {
        vars.push(("AXIOM_SANDBOX_GCP_ENDPOINT", c.endpoint.clone()));
        vars.push(("AXIOM_SANDBOX_GCP_TOKEN", c.gcp.token.expose().to_owned()));
    }
    let human = vars.iter().map(|(k, v)| format!("export {k}={}", shell_quote(v))).collect::<Vec<_>>().join("\n");
    let map: Map<String, Value> = vars.into_iter().map(|(k, v)| (k.to_owned(), Value::String(v))).collect();
    Ok(Done::ok(
        json!({"environment": env, "cloud": true, "revision": c.revision, "instanceId": c.instance_id, "gcpTokenExpiresAt": c.gcp.expires_at, "variables": map}),
        human,
    ))
}

fn shell_quote(v: &str) -> String {
    if !v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:+=@%".contains(c)) {
        v.to_owned()
    } else {
        format!("'{}'", v.replace('\'', "'\\''"))
    }
}

/// `show --cloud`: the instance's read-only views, through the control plane (HS-6). The
/// resource's physical name comes from planning the same plan with the instance's naming seed.
pub(super) async fn show(start: &Path, named: Option<&str>, args: &CloudArgs, req: &super::infra_show::ShowRequest) -> Res {
    refuse_instance(args)?;
    let p = Project::load(start)?;
    let env = p.environment(named)?;
    p.emulated(&env)?;
    if req.key.is_some() || req.sort.is_some() {
        return Err(Fail::new("AXINFRA_SANDBOX_INSPECT", "--key and --sort are not available for hosted sandboxes; a collection is scanned"));
    }
    let target = super::infra_show::resolve(p.plan(), &req.resource)?;
    let (client, env_ref) = connect(p.root(), &env).await?;
    let limit = req.limit.clamp(1, 1000);
    let mut q: Vec<(&str, String)> = vec![("limit", limit.to_string())];
    let (resource, kind, physical, view) = match target {
        super::infra_show::Target::Mail => {
            if let Some(to) = &req.to {
                q.push(("to", to.clone()));
            }
            if let Some(id) = &req.id {
                q.push(("id", id.clone()));
            }
            ("mail".to_owned(), "mail".to_owned(), None, InspectView::Mail)
        }
        super::infra_show::Target::Resource { id, kind } => {
            // The names this instance uses, computed with its credentials (fetched for this
            // command only).
            let c = credentials(&client, &env_ref).await?;
            let key = infra_sandbox::sigv4::AccessKey::new(c.aws.access_key_id.expose().to_owned(), c.aws.secret_access_key.expose().to_owned());
            let penv = p.emulated(&env)?;
            let region = super::infra_sandbox::aws_region(p.plan(), penv);
            let creds = eng::HostedCredentials { aws: &key, gcp: Some((c.gcp.token.expose(), c.gcp.expires_at.as_str())) };
            let t = eng::hosted_target(&p, &env, &c.endpoint, &region, &creds)?;
            drop(creds);
            drop(key);
            drop(c);
            let names = eng::hosted_physical_names(&p, &env, &t).await?;
            drop(t);
            let phys = names.get(&id).cloned().ok_or_else(|| Fail::new("AXINFRA_SANDBOX_INSPECT", format!("{id} has no physical name in `{env}`")))?;
            // The instance's read-only views read its AWS engine only; a GCP resource is named
            // (so it can be read with `env --cloud`'s token) but not shown.
            if resource_provider_kind(p.plan(), &id) == Some(ProviderKind::Gcp) {
                return Err(Fail::new(
                    "AXINFRA_SANDBOX_INSPECT",
                    format!("{id} is a GCP resource (`{phys}` in the hosted sandbox); hosted sandbox views show AWS buckets, queues, collections and mail"),
                )
                .data(json!({"resource": id, "physicalName": phys, "provider": "gcp", "cloud": true})));
            }
            let view = match (kind, &req.object) {
                (ResourceKind::Bucket, None) => {
                    q.push(("bucket", phys.clone()));
                    if let Some(prefix) = &req.prefix {
                        q.push(("prefix", prefix.clone()));
                    }
                    if let Some(next) = &req.next {
                        q.push(("token", next.clone()));
                    }
                    InspectView::Objects
                }
                (ResourceKind::Bucket, Some(object)) => {
                    q.retain(|(k, _)| *k != "limit");
                    q.push(("bucket", phys.clone()));
                    q.push(("key", object.clone()));
                    InspectView::Object
                }
                (ResourceKind::Queue, _) => {
                    q.push(("name", phys.clone()));
                    InspectView::Queue
                }
                (ResourceKind::Collection, _) => {
                    q.push(("collection", phys.clone()));
                    if let Some(next) = &req.next {
                        q.push(("token", next.clone()));
                    }
                    InspectView::Items
                }
                (other, _) => {
                    return Err(Fail::new(
                        "AXINFRA_SANDBOX_INSPECT",
                        format!("{id} is a {}; a hosted sandbox shows buckets, queues, collections and mail", other.as_str()),
                    ))
                }
            };
            (id, kind.as_str().to_owned(), Some(phys), view)
        }
    };
    // A cold start answers AXINFRA_SANDBOX_STARTING (503, Retry-After) until reseeded.
    let mut starting = 0u32;
    let answer = loop {
        match client.inspect(&env_ref, view, &q).await {
            Err(e) if SandboxErrorCode::of(&e).is_some_and(|c| c.as_str() == "AXINFRA_SANDBOX_STARTING") && starting < START_RETRIES => {
                starting += 1;
                if starting == 1 {
                    eprintln!("The hosted sandbox is starting (reseeding from its bundle)…");
                }
                let wait = e.api().and_then(|a| a.retry_after).unwrap_or(2).clamp(1, 10);
                tokio::time::sleep(Duration::from_secs(wait)).await;
            }
            other => break other.map_err(cloud_fail)?,
        }
    };
    let (view_name, items, next, truncated) = match view {
        InspectView::Objects => ("objects", answer["objects"].as_array().cloned().unwrap_or_default(), answer["next"].as_str().map(str::to_owned), !answer["next"].is_null()),
        InspectView::Object => {
            let mut item = json!({"key": req.object, "contentType": answer["contentType"], "size": answer["size"], "truncated": answer["truncated"]});
            if let Some(t) = answer["text"].as_str() {
                item["text"] = json!(t);
            }
            ("object", vec![item], None, answer["truncated"] == true)
        }
        InspectView::Queue => {
            let m = answer["messages"].as_array().cloned().unwrap_or_default();
            let t = m.len() >= limit as usize;
            ("messages", m, None, t)
        }
        InspectView::Items => ("items", answer["items"].as_array().cloned().unwrap_or_default(), answer["next"].as_str().map(str::to_owned), !answer["next"].is_null()),
        InspectView::Mail => ("mail", answer["messages"].as_array().cloned().unwrap_or_default(), None, false),
    };
    let doc = super::infra_show::ShowDoc {
        format: super::infra_show::SHOW_FORMAT.to_owned(),
        environment: env.clone(),
        resource,
        kind,
        provider: "aws".to_owned(),
        physical_name: physical,
        view: view_name.to_owned(),
        items,
        next,
        truncated,
        notes: vec!["hosted sandbox (read through Axiom Cloud)".to_owned()],
    };
    let human = super::infra_show::render(&doc);
    let mut j = serde_json::to_value(&doc).map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", e.to_string()))?;
    j["cloud"] = json!(true);
    j["startRetries"] = json!(starting);
    Ok(Done::ok(j, human))
}

/// The provider kind of the plan resource `id` (`<kind>.<name>`).
fn resource_provider_kind(plan: &infra_model::plan::Plan, id: &str) -> Option<ProviderKind> {
    let r = plan.resources.iter().find(|r| r.id == id)?;
    plan.provider(&r.provider).map(|x| x.kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(dir: &Path, body: &str) -> Project {
        std::fs::write(dir.join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
        std::fs::write(dir.join("main.acore"), format!("project(id: \"demo.infra\", version: \"1.0.0\")\nmodule demo.infra\n\n{body}")).unwrap();
        Project::load(dir).unwrap_or_else(|f| panic!("{}: {}", f.code, f.message))
    }

    #[test]
    fn instances_are_refused_with_ain112() {
        let f = refuse_instance(&CloudArgs { instance: Some("pr-7".into()), yes: false }).unwrap_err();
        assert_eq!(f.code, "AIN112");
        assert!(refuse_instance(&CloudArgs::default()).is_ok());
    }

    /// The bundle decodes as the instance expects: format, environment, the canonical plan and
    /// each seed file and referenced file as exact bytes.
    #[test]
    fn bundles_carry_exact_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let p = project(
            dir.path(),
            "provider cloud(kind: ProviderKind.aws, default: true)\nbucket uploads()\nenvironment sandbox(mode: EnvironmentMode.emulated)\n",
        );
        std::fs::create_dir_all(dir.path().join("seeds/files")).unwrap();
        let seed = r#"{"format":"axiom-infrastructure-seed/v1","resource":"bucket.uploads","operations":[{"op":"put","key":"a.bin","file":"seeds/files/a.bin"}]}"#;
        std::fs::write(dir.path().join("seeds/bucket.uploads.seed.json"), seed).unwrap();
        std::fs::write(dir.path().join("seeds/files/a.bin"), b"\x00\x01xyz").unwrap();
        let b = build_bundle(&p, "sandbox").unwrap();
        assert_eq!(b.sha256, hex::encode(Sha256::digest(&b.bytes)));
        let v: Value = serde_json::from_slice(&b.bytes).unwrap();
        assert_eq!(v["format"], BUNDLE_FORMAT);
        assert_eq!(v["environment"], "sandbox");
        let dec = |s: &Value| base64::engine::general_purpose::STANDARD.decode(s.as_str().unwrap()).unwrap();
        assert_eq!(dec(&v["seeds"]["seeds/bucket.uploads.seed.json"]), seed.as_bytes());
        assert_eq!(dec(&v["files"]["seeds/files/a.bin"]), b"\x00\x01xyz");
        let plan = dec(&v["plan"]);
        assert_eq!(hex::encode(Sha256::digest(&plan)), b.plan_sha256);
        assert!(infra_model::plan::decode(&plan).is_ok());
        assert_eq!((b.seeds, b.files), (1, 1));
    }

    /// C15-12: an Axiom Cloud contract, all or mixed, is refused before any request.
    #[test]
    fn axiom_cloud_contracts_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let p = project(
            dir.path(),
            "provider cloud(kind: ProviderKind.aws, default: true)\nprovider other(kind: ProviderKind.aws)\nbucket uploads()\nenvironment sandbox(mode: EnvironmentMode.emulated)\n",
        );
        assert!(refuse_axiom_cloud(p.plan(), "sandbox").is_ok());
        // The compiler of this version refuses `axiomCloud` itself (AIN112); the check here
        // keeps the HS-15 rule once it is accepted. All Axiom Cloud, then mixed:
        let mut all = p.plan().clone();
        for prov in &mut all.providers {
            prov.kind = ProviderKind::AxiomCloud;
        }
        let f = refuse_axiom_cloud(&all, "sandbox").unwrap_err();
        assert_eq!(f.code, AXIOM_CLOUD_REFUSAL);
        assert!(f.message.contains("Axiom Cloud resources only"), "{}", f.message);
        let mut mixed = p.plan().clone();
        mixed.providers.push(infra_model::plan::PlanProvider { kind: ProviderKind::AxiomCloud, ..mixed.providers[0].clone() });
        let last = mixed.providers.len() - 1;
        mixed.providers[last].id = "axiom".into();
        let mut r = mixed.resources[0].clone();
        r.provider = "axiom".into();
        r.id = "secret.extra".into();
        mixed.resources.push(r);
        let f = refuse_axiom_cloud(&mixed, "sandbox").unwrap_err();
        assert_eq!(f.code, AXIOM_CLOUD_REFUSAL);
        assert!(f.message.contains("mixes"), "{}", f.message);
    }

    #[test]
    fn sandbox_views_keep_the_api_fields() {
        let s: Sandbox = serde_json::from_value(json!({
            "id": "i", "environment": "staging", "instanceId": "sbx-1", "status": "resetting", "revision": 3,
            "requestedAt": "t0", "health": {"status": "unknown"}, "endpoint": "https://sbx-1.sbx.axiomcore.dev"
        }))
        .unwrap();
        assert_eq!(
            sandbox_json(&s),
            json!({"id": "i", "environment": "staging", "instanceId": "sbx-1", "status": "resetting", "revision": 3,
                   "requestedAt": "t0", "health": {"status": "unknown"}, "endpoint": "https://sbx-1.sbx.axiomcore.dev"})
        );
    }
}
