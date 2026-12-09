//! IF15 HSB-DASH (check C15-13): the CLI half of the hosted infrastructure sandbox parity
//! fixture `tests/fixtures/infra-sandbox-parity.json`.
//!
//! The real binary runs `axiom infra sandbox status|reset|status|down --cloud --json` against a
//! loopback control plane that serves the fixture's `answers` through a small state machine
//! (the same one the dashboard test runs in axiom-frontend
//! `apps/dashboard/tests/project-infra-sandbox.test.cjs`). The requests the CLI sends to the
//! sandbox route and the JSON it prints must equal the fixture's `requests` and `cli`.
//! Regenerate with `AXIOM_UPDATE_FIXTURES=1`, then copy the file to the dashboard's
//! `tests/fixtures/` and run its test.
//!
//! Written by HSB-DASH before HSB-CLI landed; built and run at INT15. The assumptions about
//! HSB-CLI's surface are all in `cli()` and `project()` below:
//! - the subcommands take `--cloud`, `--env <name>`, `--json`, and `--yes` for reset and down;
//! - the Cloud project is the one linked to the infrastructure folder (`auth.json` `projects`,
//!   as `axiom project link` writes it), looked up through `GET /api/v1/projects`;
//! - `--json` prints one object: the `infra` envelope (`command`, `ok`, `exitCode`) plus
//!   `environment`, `cloud: true` and `sandbox` (the API's SandboxView, unchanged);
//! - none of these commands calls `POST .../sandbox/credentials`.
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

fn fixture_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/infra-sandbox-parity.json")
}

/// One request the control plane saw.
#[derive(Clone, Debug)]
struct Seen {
    method: String,
    target: String,
    body: String,
    idempotency_key: bool,
    authorization: bool,
}

/// The fixture's state machine: GET reads the current state (a reset settles at the first
/// read), reset and delete move it, everything else is 404.
struct ControlPlane {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl ControlPlane {
    fn start(fixture: &Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (log, done) = (seen.clone(), stop.clone());
        let answers = fixture["answers"].clone();
        let base = fixture["path"].as_str().unwrap().to_string();
        let project = fixture["project"].as_str().unwrap().to_string();
        let worker = std::thread::spawn(move || {
            let mut state = "ready".to_string();
            while !done.load(Ordering::SeqCst) {
                let (mut stream, _) = match listener.accept() {
                    Ok(s) => s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        continue;
                    }
                    Err(e) => panic!("{e}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let mut head = Vec::new();
                let mut byte = [0];
                while !head.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).to_string();
                let header = |name: &str| {
                    head.lines().find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case(name)
                            .then(|| v.trim().to_string())
                    })
                };
                let length = header("content-length")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0);
                let mut body = vec![0; length];
                let _ = stream.read_exact(&mut body);
                let mut first = head.lines().next().unwrap_or("").split_whitespace();
                let method = first.next().unwrap_or("").to_string();
                let target = first.next().unwrap_or("").to_string();
                let path = target.split('?').next().unwrap_or("").to_string();
                log.lock().unwrap().push(Seen {
                    method: method.clone(),
                    target: target.clone(),
                    body: String::from_utf8_lossy(&body).to_string(),
                    idempotency_key: header("idempotency-key").is_some_and(|v| !v.is_empty()),
                    authorization: header("authorization").is_some(),
                });
                let not_found = (404, answers["notFound"].clone());
                let (status, reply) = match (method.as_str(), path.as_str()) {
                    ("GET", "/api/v1/projects") => (
                        200,
                        json!([{"id": "p1", "slug": project, "name": "Demo", "visibility": "private", "created_at": "t", "updated_at": "t"}]),
                    ),
                    ("GET", p) if p == base => {
                        if state == "resetting" {
                            state = "readyAfterReset".into();
                        }
                        if state == "gone" {
                            not_found
                        } else {
                            (200, answers[state.as_str()].clone())
                        }
                    }
                    ("GET", p) if p == format!("{base}/events") => (200, answers["events"].clone()),
                    ("POST", p) if p == format!("{base}/reset") => {
                        state = "resetting".into();
                        (202, answers["resetting"].clone())
                    }
                    ("DELETE", p) if p == base => {
                        state = "deleting".into();
                        (202, answers["deleting"].clone())
                    }
                    _ => (
                        404,
                        json!({"code": "AXINFRA_API_NOT_FOUND", "category": "notFound", "message": "No such route", "retryable": false}),
                    ),
                };
                let text = reply.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
            }
        });
        Self {
            url,
            seen,
            stop,
            worker: Some(worker),
        }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for ControlPlane {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

/// A signed-in profile and an infrastructure project with one emulated environment, linked to
/// the fixture's Cloud project.
fn project(environment: &str, slug: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("infra");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
    std::fs::write(
        proj.join("main.acore"),
        format!(
            "project(id: \"demo.infra\", version: \"1.0.0\")\nmodule demo.infra\n\nprovider cloud(kind: ProviderKind.aws, default: true)\nenvironment {environment}(mode: EnvironmentMode.emulated)\nbucket uploads()\n"
        ),
    )
    .unwrap();
    let linked = std::fs::canonicalize(&proj).unwrap();
    let mut projects = serde_json::Map::new();
    projects.insert(linked.to_string_lossy().into_owned(), json!(slug));
    let auth = json!({"access_token": "stub-access", "refresh_token": "stub-refresh", "projects": projects});
    std::fs::write(dir.path().join("auth.json"), auth.to_string()).unwrap();
    (dir, linked)
}

fn cli(cloud: &ControlPlane, profile: &Path, proj: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_axiom-cli"))
        .args(args)
        .current_dir(proj)
        .env("AXIOM_CLOUD_URL", &cloud.url)
        .env("AXIOM_LOCAL_PROFILE_DIR", profile)
        .env("HOME", profile)
        .env("CI", "true")
        .env_remove("AXIOM_REFERRAL_CODE")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// One fixture entry per request to the sandbox route (project lookups are not recorded).
fn record(base: &str, s: &Seen) -> Option<Value> {
    let path = s.target.split('?').next().unwrap_or("");
    let rest = path.strip_prefix(base)?;
    let action = match (s.method.as_str(), rest) {
        ("GET", "") => "status",
        ("GET", "/events") => "events",
        ("POST", "/reset") => "reset",
        ("DELETE", "") => "delete",
        (m, r) => panic!("unexpected request {m} {base}{r}"),
    };
    let body = if s.body.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&s.body).expect("request bodies are JSON")
    };
    Some(
        json!({"action": action, "method": s.method, "path": path, "body": body, "idempotency_key": s.idempotency_key}),
    )
}

#[test]
fn parity_session_matches_infra_sandbox_fixture() {
    let path = fixture_path();
    let text = std::fs::read_to_string(&path).expect("tests/fixtures/infra-sandbox-parity.json");
    let mut fixture: Value = serde_json::from_str(&text).unwrap();
    let environment = fixture["environment"].as_str().unwrap().to_string();
    let slug = fixture["project"].as_str().unwrap().to_string();
    let base = fixture["path"].as_str().unwrap().to_string();
    assert_eq!(
        base,
        format!("/api/v1/projects/{slug}/infrastructure/environments/{environment}/sandbox")
    );

    let cloud = ControlPlane::start(&fixture);
    let (profile, proj) = project(&environment, &slug);
    let env = environment.as_str();
    let mut outputs = serde_json::Map::new();
    for (name, args) in [
        (
            "status",
            vec![
                "infra", "sandbox", "status", "--cloud", "--env", env, "--json",
            ],
        ),
        (
            "reset",
            vec![
                "infra", "sandbox", "reset", "--cloud", "--env", env, "--yes", "--json",
            ],
        ),
        (
            "statusAfterReset",
            vec![
                "infra", "sandbox", "status", "--cloud", "--env", env, "--json",
            ],
        ),
        (
            "down",
            vec![
                "infra", "sandbox", "down", "--cloud", "--env", env, "--yes", "--json",
            ],
        ),
    ] {
        let out = cli(&cloud, profile.path(), &proj, &args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {stderr}");
        let value: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "{args:?}: stdout is one JSON object ({e}): {}",
                String::from_utf8_lossy(&out.stdout)
            )
        });
        assert!(
            !stderr.contains("stub-access")
                && !String::from_utf8_lossy(&out.stdout).contains("stub-access"),
            "{args:?} printed the session token"
        );
        outputs.insert(name.to_string(), value);
    }

    let seen = cloud.seen();
    assert!(
        seen.iter().all(|s| s.authorization),
        "every request is authenticated"
    );
    assert!(
        !seen
            .iter()
            .any(|s| s.target.contains("/sandbox/credentials")),
        "status, reset and down never ask for credentials (HS-10)"
    );
    let requests: Vec<Value> = seen.iter().filter_map(|s| record(&base, s)).collect();
    // Writes carry an Idempotency-Key, and each one is fresh.
    let keys: Vec<&Seen> = seen.iter().filter(|s| s.method != "GET").collect();
    assert!(keys.iter().all(|s| s.idempotency_key), "{keys:?}");

    // No printed object carries a credential-shaped field.
    fn walk(v: &Value, at: &str) {
        if let Value::Object(map) = v {
            for (k, x) in map {
                let lower = k.to_ascii_lowercase();
                assert!(
                    !["secret", "token", "accesskeyid", "password", "gatewaykey"]
                        .iter()
                        .any(|w| lower.contains(w)),
                    "{at}.{k}"
                );
                walk(x, &format!("{at}.{k}"));
            }
        }
    }
    let outputs = Value::Object(outputs);
    walk(&outputs, "cli");

    if std::env::var_os("AXIOM_UPDATE_FIXTURES").is_some() {
        fixture["requests"] = Value::Array(requests.clone());
        fixture["cli"] = outputs.clone();
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&fixture).unwrap() + "\n",
        )
        .unwrap();
    }
    let recorded: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        recorded["requests"],
        Value::Array(requests),
        "the CLI's requests changed; regenerate with AXIOM_UPDATE_FIXTURES=1, copy the fixture to the dashboard and run its test"
    );
    assert_eq!(recorded["cli"], outputs, "the CLI's --json output changed; regenerate with AXIOM_UPDATE_FIXTURES=1 and update the dashboard");
}
