//! The Inspector's sandbox page data (IF5 design contract DC5-10, section 2.3).
//!
//! Two read-only routes:
//! - `GET /api/v1/sandbox`: per sandbox environment, the engine status, the
//!   fidelity report as written, the resources with their sandbox class and
//!   probe, and the last 50 events of `events.jsonl`. It reads files only (no
//!   engine call), so the page can poll it.
//! - `GET /api/v1/sandbox/show`: one `axiom-sandbox-show/v1` document, built
//!   by the same code as `axiom infra sandbox show --json`
//!   ([`infra_show::show_document`]). There is no reveal: a secret value never
//!   reaches the Inspector.
//!
//! Both need the session token, a loopback `Host` naming the Inspector's port
//! and, when a browser sends one, the Inspector's own `Origin`. Neither route
//! carries the permissive CORS layer of the older Inspector routes. The
//! sandbox engine's own web console is not embedded or proxied.
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Result;
use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use infra_engine::{LocalStateStore, StateStore};
use infra_sandbox::config::Mode as SandboxMode;
use infra_sandbox::engine::ProviderKind as SbProvider;
use infra_sandbox::supervisor::{EngineRecord, EngineStatus, Supervisor};
use infra_sandbox::{classes, events};
use serde_json::{json, Value};
use tower_http::cors::CorsLayer;

use super::{infra_engine as eng, infra_link, infra_show};

/// Events returned per environment.
pub(super) const RECENT_EVENTS: usize = 50;
/// The `show` query parameters the API accepts. `reveal` and `out` are not
/// among them (DC5-8).
const SHOW_PARAMS: [&str; 10] = ["token", "env", "resource", "object", "prefix", "key", "sort", "limit", "next", "to"];
/// Keys never passed through in a secret view, whatever the engine returned.
const SECRET_VALUE_KEYS: [&str; 4] = ["value", "secretString", "secretBinary", "SecretString"];

#[derive(Clone)]
struct SandboxState {
    token: Arc<str>,
    origin: Arc<str>,
    workspace: Arc<PathBuf>,
}

/// The two sandbox routes with their own CORS (the Inspector origin only,
/// `GET` only), ready to merge into the Inspector router.
pub(super) fn router<S: Clone + Send + Sync + 'static>(token: Arc<str>, origin: Arc<str>, workspace: Arc<PathBuf>) -> Result<Router<S>> {
    let cors = CorsLayer::new()
        .allow_origin(axum::http::HeaderValue::from_str(&origin)?)
        .allow_methods([axum::http::Method::GET])
        .allow_headers([axum::http::HeaderName::from_static("x-axiom-inspector-token")]);
    Ok(Router::new()
        .route("/api/v1/sandbox", get(api_sandbox))
        .route("/api/v1/sandbox/show", get(api_sandbox_show))
        .layer(cors)
        .with_state(SandboxState { token, origin, workspace }))
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(json!({"error": message.into()}))).into_response()
}

fn ok(body: Value) -> Response {
    (StatusCode::OK, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

/// Token first (401), then the loopback `Host` and the `Origin` (403).
fn gate(state: &SandboxState, headers: &HeaderMap, query_token: Option<&str>) -> Option<Response> {
    let header_token = headers.get("x-axiom-inspector-token").and_then(|v| v.to_str().ok());
    let token_ok = super::inspector_server::token_matches(&state.token, query_token) | super::inspector_server::token_matches(&state.token, header_token);
    if !token_ok {
        return Some(error(StatusCode::UNAUTHORIZED, "invalid Inspector session token"));
    }
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    if !super::inspector_server::host_header_allowed(&state.origin, host) {
        return Some(error(StatusCode::FORBIDDEN, "the sandbox routes answer only a loopback Host naming this Inspector"));
    }
    let origin_ok = headers
        .get(header::ORIGIN)
        .map(|v| v.to_str().ok() == Some(state.origin.as_ref()))
        .unwrap_or(true);
    if !origin_ok {
        return Some(error(StatusCode::FORBIDDEN, "the sandbox routes answer only the Inspector's own origin"));
    }
    None
}

// ---------------------------------------------------------------------------
// Locating the infrastructure project

/// The infrastructure project the Inspector workspace belongs to: the one the
/// backend imports, or the workspace's own project when it is one. `None`
/// when the application imports no infrastructure.
pub(super) fn infra_root(workspace: &Path) -> std::result::Result<Option<PathBuf>, String> {
    let Some(owning) = infra_link::owning_root(workspace) else {
        return Ok(None);
    };
    match infra_link::backend_import(&owning) {
        Ok(Some(import)) => Ok(Some(import.infra_root)),
        Ok(None) if is_infra_project(&owning) => Ok(Some(owning)),
        Ok(None) => Ok(None),
        Err(e) => Err(format!("{e:#}")),
    }
}

fn is_infra_project(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("AxiomDeps.toml"))
        .ok()
        .and_then(|text| axiom_lib::deps_manifest::parse_axiom_deps_v2(&text).ok())
        .is_some_and(|m| m.contract_type.as_deref() == Some(axiom_lib::deps_manifest::INFRASTRUCTURE_CONTRACT_TYPE))
}

// ---------------------------------------------------------------------------
// GET /api/v1/sandbox

async fn api_sandbox(State(state): State<SandboxState>, Query(query): Query<HashMap<String, String>>, headers: HeaderMap) -> Response {
    if let Some(refused) = gate(&state, &headers, query.get("token").map(String::as_str)) {
        return refused;
    }
    let workspace = state.workspace.clone();
    match tokio::task::spawn_blocking(move || summary(&workspace)).await {
        Ok(body) => ok(body),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, format!("sandbox summary failed: {e}")),
    }
}

/// The page's summary. Files only: `engine.json`, `fidelity.json`,
/// `events.jsonl` and the local state rows. No credential file is read.
pub(super) fn summary(workspace: &Path) -> Value {
    let root = match infra_root(workspace) {
        Ok(Some(root)) => root,
        Ok(None) => return json!({"infrastructure": null, "message": "This application imports no infrastructure", "environments": []}),
        Err(e) => return json!({"infrastructure": null, "message": e, "environments": []}),
    };
    let base = root.join(super::infra_sandbox::SANDBOX_DIR);
    let mut names: Vec<String> = std::fs::read_dir(&base)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().is_dir())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                // `.test/` holds test runs, not environments.
                .filter(|n| !n.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    let environments: Vec<Value> = names.iter().map(|env| environment(&root, env)).collect();
    let message = environments.is_empty().then_some("No sandbox has been started; run `axiom infra sandbox up`");
    json!({
        "infrastructure": root.to_string_lossy(),
        "message": message,
        "environments": environments,
    })
}

fn liveness(record: &EngineRecord) -> (&'static str, Option<String>) {
    if record.status == EngineStatus::Stopped || record.pid.is_none() {
        return ("stopped", None);
    }
    match Supervisor::os_identity(record) {
        Ok(()) => ("running", None),
        Err(why) => ("stale", Some(why)),
    }
}

fn environment(root: &Path, env: &str) -> Value {
    let paths = super::infra_sandbox::sandbox_paths(root, env);
    let supervisor = Supervisor::new(paths.clone(), root, env, SandboxMode::Local, eng::CLI_VERSION);
    let (status, engines, state_error) = match supervisor.read_state() {
        Ok(Some(s)) => {
            let engines: Vec<Value> = s
                .engines
                .iter()
                .map(|r| {
                    let (live, why) = liveness(r);
                    json!({
                        "provider": r.provider,
                        "port": r.port,
                        "version": r.version,
                        "status": r.status,
                        "liveness": live,
                        "livenessDetail": why,
                        "startedAt": r.started_at,
                    })
                })
                .collect();
            (serde_json::to_value(s.status).unwrap_or(Value::Null), engines, None)
        }
        Ok(None) => (json!("absent"), vec![], None),
        Err(e) => (json!("unreadable"), vec![], Some(e.to_string())),
    };
    let fidelity = std::fs::read(paths.fidelity()).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let events: Vec<Value> = events::read_last(&paths, RECENT_EVENTS)
        .iter()
        .filter_map(|e| serde_json::to_value(e).ok())
        .collect();
    json!({
        "name": env,
        "status": status,
        "stateError": state_error,
        "engines": engines,
        "fidelity": fidelity,
        "resources": resources(root, env, fidelity.as_ref()),
        "events": events,
    })
}

/// Resources of the environment: every row of the local state (physical
/// name) joined with the fidelity report (class, probe). A resource only one
/// of them knows is still listed; a class missing from the report comes from
/// the class table.
fn resources(root: &Path, env: &str, fidelity: Option<&Value>) -> Vec<Value> {
    let mut out: BTreeMap<String, serde_json::Map<String, Value>> = BTreeMap::new();
    let state_dir = root.join(".axiom/infrastructure/state");
    if state_dir.is_dir() {
        if let Some(state) = LocalStateStore::new(&state_dir).ok().and_then(|s| s.read(env).ok().flatten()) {
            for row in &state.resources {
                let entry = out.entry(row.id.clone()).or_default();
                entry.insert("kind".into(), json!(row.kind.as_str()));
                entry.insert("provider".into(), json!(row.provider_kind.as_str()));
                entry.insert("physicalName".into(), json!(row.physical_name));
            }
        }
    }
    for r in fidelity.and_then(|f| f["resources"].as_array()).into_iter().flatten() {
        let Some(id) = r["resource"].as_str() else { continue };
        let entry = out.entry(id.to_owned()).or_default();
        for (from, to) in [("kind", "kind"), ("provider", "provider"), ("class", "class"), ("probe", "probe"), ("reason", "reason"), ("note", "note")] {
            if let Some(v) = r.get(from).filter(|v| !v.is_null()) {
                entry.insert(to.into(), v.clone());
            }
        }
    }
    out.into_iter()
        .map(|(id, mut m)| {
            if !m.contains_key("class") {
                let provider = match m.get("provider").and_then(Value::as_str) {
                    Some("aws") => Some(SbProvider::Aws),
                    Some("gcp") => Some(SbProvider::Gcp),
                    _ => None,
                };
                let class = provider
                    .zip(m.get("kind").and_then(Value::as_str))
                    .and_then(|(p, k)| classes::class_for(p, k, false))
                    .map(|c| c.as_str());
                m.insert("class".into(), json!(class));
            }
            m.entry("physicalName").or_insert(Value::Null);
            m.entry("probe").or_insert(Value::Null);
            m.insert("id".into(), json!(id));
            Value::Object(m)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// GET /api/v1/sandbox/show

async fn api_sandbox_show(State(state): State<SandboxState>, Query(query): Query<HashMap<String, String>>, headers: HeaderMap) -> Response {
    if let Some(refused) = gate(&state, &headers, query.get("token").map(String::as_str)) {
        return refused;
    }
    if let Some(unknown) = query.keys().find(|k| !SHOW_PARAMS.contains(&k.as_str())) {
        return error(StatusCode::BAD_REQUEST, format!("unknown parameter `{unknown}`; the Inspector has no reveal and writes no file"));
    }
    let Some(resource) = query.get("resource").filter(|r| !r.is_empty()).cloned() else {
        return error(StatusCode::BAD_REQUEST, "`resource` is required (for example `bucket.uploads` or `mail`)");
    };
    let limit = match query.get("limit").map(|l| l.parse::<u32>()) {
        None => 50,
        Some(Ok(n)) => n,
        Some(Err(_)) => return error(StatusCode::BAD_REQUEST, "`limit` must be a whole number"),
    };
    let pick = |k: &str| query.get(k).filter(|v| !v.is_empty()).cloned();
    let request = infra_show::ShowRequest {
        resource,
        object: pick("object"),
        prefix: pick("prefix"),
        limit,
        next: pick("next"),
        key: pick("key"),
        sort: pick("sort"),
        to: pick("to"),
        id: None,
    };
    let env = pick("env");
    let root = match infra_root(&state.workspace) {
        Ok(Some(root)) => root,
        Ok(None) => return error(StatusCode::NOT_FOUND, "This application imports no infrastructure"),
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    // The project compile and the engine client run off the server's
    // threads, on a runtime of their own.
    let joined = tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        anyhow::Ok(runtime.block_on(infra_show::show_document(&root, env.as_deref(), &request)))
    })
    .await;
    match joined {
        Ok(Ok(Ok(doc))) => ok(redact(serde_json::to_value(doc).unwrap_or(Value::Null))),
        Ok(Ok(Err(fail))) if fail.code == "AXINFRA_SANDBOX_NOT_READY" => {
            (StatusCode::CONFLICT, [(header::CACHE_CONTROL, "no-store")], Json(json!({"error": "sandbox not running", "detail": fail.message}))).into_response()
        }
        Ok(Ok(Err(fail))) => (StatusCode::BAD_REQUEST, [(header::CACHE_CONTROL, "no-store")], Json(json!({"error": fail.message, "code": fail.code}))).into_response(),
        Ok(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, format!("show failed: {e}")),
    }
}

/// Belt and braces for DC5-8: a secret view never carries a value field.
fn redact(mut doc: Value) -> Value {
    if doc["view"] == "secret" {
        for item in doc["items"].as_array_mut().into_iter().flatten() {
            if let Some(map) = item.as_object_mut() {
                for k in SECRET_VALUE_KEYS {
                    map.remove(k);
                }
            }
        }
    }
    doc
}

#[cfg(test)]
mod tests {
    use super::*;
    use infra_sandbox::events::{EventActor, EventKind, SandboxEvent};

    const BACKEND_MANIFEST: &str = "type = \"backend\"\ntargets = [\"server\"]\n";
    const IMPORTING_BACKEND: &str = "type = \"backend\"\ntargets = [\"server\"]\n\n[packages.infra]\nartifact = \"../infra/.axiom/contracts/infra.axiom\"\nname = \"shop.infra\"\nkind = \"infrastructure\"\nversion = \"1.0.0\"\n";

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// An infrastructure project with one sandbox environment written by hand:
    /// a fidelity report, two events and a credentials file whose values must
    /// never reach a response.
    fn infra_fixture(dir: &Path) -> PathBuf {
        let root = dir.join("infra");
        write(&root.join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n");
        let paths = super::super::infra_sandbox::sandbox_paths(&root, "sandbox");
        write(
            &paths.fidelity(),
            &json!({
                "format": "axiom-sandbox-fidelity/v1",
                "environment": "sandbox",
                "engines": [{"id": "aws-emulator", "notes": []}],
                "resources": [
                    {"resource": "bucket.uploads", "kind": "bucket", "provider": "aws", "class": "emulated", "probe": "passed"},
                    {"resource": "queue.jobs", "kind": "queue", "provider": "aws", "class": "emulated", "probe": "failed", "reason": "timeout"}
                ],
                "notChecked": []
            })
            .to_string(),
        );
        write(&paths.credentials(), "{\"deployer\":{\"secretAccessKey\":\"NEVER-SHOWN-SECRET\"}}");
        events::append(&paths, &SandboxEvent::new("sandbox", EventKind::Up, EventActor::Cli, "engine started")).unwrap();
        events::append(&paths, &SandboxEvent::new("sandbox", EventKind::Apply, EventActor::Watch, "created queue.jobs").with_change("ab12")).unwrap();
        // A test run directory is not an environment.
        std::fs::create_dir_all(root.join(".axiom/infrastructure/.sandbox/.test/abc")).unwrap();
        root
    }

    #[test]
    fn summary_lists_classes_probes_and_events_from_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = infra_fixture(dir.path());
        let body = summary(&root);
        let envs = body["environments"].as_array().unwrap();
        assert_eq!(envs.len(), 1, "{body}");
        let env = &envs[0];
        assert_eq!(env["name"], "sandbox");
        assert_eq!(env["status"], "absent");
        let resources = env["resources"].as_array().unwrap();
        assert_eq!(resources.len(), 2);
        assert_eq!(resources[0]["id"], "bucket.uploads");
        assert_eq!(resources[0]["class"], "emulated");
        assert_eq!(resources[1]["probe"], "failed");
        assert_eq!(resources[1]["reason"], "timeout");
        let events = env["events"].as_array().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["kind"], "apply");
        assert_eq!(events[1]["format"], events::EVENT_FORMAT);
        assert_eq!(env["fidelity"]["format"], "axiom-sandbox-fidelity/v1");
        assert!(!body.to_string().contains("NEVER-SHOWN-SECRET"));
    }

    #[test]
    fn a_backend_workspace_finds_the_project_it_imports() {
        let dir = tempfile::tempdir().unwrap();
        let root = infra_fixture(dir.path());
        write(&dir.path().join("backend/AxiomDeps.toml"), IMPORTING_BACKEND);
        assert_eq!(infra_root(&dir.path().join("backend")).unwrap(), Some(root.canonicalize().unwrap()));
        let body = summary(&dir.path().join("backend"));
        assert_eq!(body["environments"][0]["name"], "sandbox", "{body}");
    }

    #[test]
    fn events_are_capped_at_fifty() {
        let dir = tempfile::tempdir().unwrap();
        let root = infra_fixture(dir.path());
        let paths = super::super::infra_sandbox::sandbox_paths(&root, "sandbox");
        for i in 0..70 {
            events::append(&paths, &SandboxEvent::new("sandbox", EventKind::Plan, EventActor::Watch, format!("plan {i}"))).unwrap();
        }
        let body = summary(&root);
        let events = body["environments"][0]["events"].as_array().unwrap();
        assert_eq!(events.len(), RECENT_EVENTS);
        assert_eq!(events.last().unwrap()["summary"], "plan 69");
    }

    #[test]
    fn a_workspace_without_infrastructure_says_so() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("app/AxiomDeps.toml"), BACKEND_MANIFEST);
        let body = summary(&dir.path().join("app"));
        assert_eq!(body["message"], "This application imports no infrastructure");
        assert_eq!(body["environments"], json!([]));
        let body = summary(dir.path());
        assert_eq!(body["infrastructure"], Value::Null);
    }

    #[test]
    fn a_class_missing_from_the_report_comes_from_the_class_table() {
        let dir = tempfile::tempdir().unwrap();
        let root = infra_fixture(dir.path());
        let paths = super::super::infra_sandbox::sandbox_paths(&root, "sandbox");
        write(&paths.fidelity(), &json!({"resources": [{"resource": "bucket.x", "kind": "bucket", "provider": "aws"}]}).to_string());
        let body = summary(&root);
        let r = &body["environments"][0]["resources"][0];
        assert_eq!(r["class"], json!(classes::class_for(SbProvider::Aws, "bucket", false).map(|c| c.as_str())));
        assert!(r["class"].is_string());
    }

    #[test]
    fn secret_views_never_carry_a_value() {
        let doc = json!({"view": "secret", "items": [{"name": "s", "value": "x", "secretString": "y", "versions": []}]});
        let out = redact(doc);
        assert_eq!(out["items"][0], json!({"name": "s", "versions": []}));
        let other = json!({"view": "item", "items": [{"value": "kept"}]});
        assert_eq!(redact(other.clone()), other);
    }

    async fn serve(root: PathBuf) -> (String, String) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let token = "t".repeat(64);
        let app: Router = router(Arc::from(token.as_str()), Arc::from(origin.as_str()), Arc::new(root)).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (origin, token)
    }

    /// The CORS header, when present, names the Inspector's own origin: never
    /// `*` and never the requesting foreign origin.
    fn only_own_origin(response: &reqwest::Response, origin: &str) -> bool {
        response.headers().get("access-control-allow-origin").is_none_or(|v| v.to_str().ok() == Some(origin))
    }

    #[tokio::test]
    async fn routes_need_the_token_a_loopback_host_and_no_wildcard_cors() {
        let dir = tempfile::tempdir().unwrap();
        let root = infra_fixture(dir.path());
        let (origin, token) = serve(root).await;
        let client = reqwest::Client::new();
        for path in ["/api/v1/sandbox", "/api/v1/sandbox/show?resource=bucket.uploads"] {
            let url = format!("{origin}{path}");
            let none = client.get(&url).header("origin", "http://evil.example").send().await.unwrap();
            assert_eq!(none.status(), 401, "{path}");
            assert!(only_own_origin(&none, &origin), "{path}");
            let host = client.get(&url).header("x-axiom-inspector-token", &token).header("host", "evil.example").send().await.unwrap();
            assert_eq!(host.status(), 403, "{path}");
            let foreign = client.get(&url).header("x-axiom-inspector-token", &token).header("origin", "http://evil.example").send().await.unwrap();
            assert_eq!(foreign.status(), 403, "{path}");
            assert!(only_own_origin(&foreign, &origin), "{path}");
            let preflight = client
                .request(reqwest::Method::OPTIONS, &url)
                .header("origin", "http://evil.example")
                .header("access-control-request-method", "GET")
                .send()
                .await
                .unwrap();
            assert!(only_own_origin(&preflight, &origin), "{path}");
        }
        let good = client.get(format!("{origin}/api/v1/sandbox")).header("x-axiom-inspector-token", &token).header("origin", &origin).send().await.unwrap();
        assert_eq!(good.status(), 200);
        assert_eq!(good.headers().get("access-control-allow-origin").and_then(|v| v.to_str().ok()), Some(origin.as_str()));
        let body: Value = good.json().await.unwrap();
        assert_eq!(body["environments"][0]["resources"][1]["id"], "queue.jobs");
        assert!(!body.to_string().contains("NEVER-SHOWN-SECRET"));
        let query = client.get(format!("{origin}/api/v1/sandbox?token={token}")).send().await.unwrap();
        assert_eq!(query.status(), 200);
    }

    #[tokio::test]
    async fn show_refuses_reveal_and_needs_a_resource() {
        let dir = tempfile::tempdir().unwrap();
        let root = infra_fixture(dir.path());
        let (origin, token) = serve(root).await;
        let client = reqwest::Client::new();
        let get = |q: &str| client.get(format!("{origin}/api/v1/sandbox/show?{q}")).header("x-axiom-inspector-token", &token).send();
        let reveal = get("resource=secret.x&reveal=1").await.unwrap();
        assert_eq!(reveal.status(), 400);
        assert!(reveal.text().await.unwrap().contains("reveal"));
        assert_eq!(get("resource=secret.x&out=f").await.unwrap().status(), 400);
        assert_eq!(get("env=sandbox").await.unwrap().status(), 400);
        assert_eq!(get("resource=bucket.uploads&limit=many").await.unwrap().status(), 400);
    }
}
