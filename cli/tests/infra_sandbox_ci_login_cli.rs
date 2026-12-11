//! `axiom infra sandbox … --cloud` in GitHub Actions (IF15 follow-up F2): the CI login.
//!
//! Against one loopback fake that plays both GitHub's OIDC token endpoint and the Axiom Cloud
//! control plane (R14 `POST /api/v1/ci/token` and the sandbox status route), with the real
//! binary:
//! - a trusted job fetches the OIDC token (request bearer, audience), exchanges it through R14
//!   and calls the sandbox route with the `axci_` token only;
//! - `auth.json` is never used there (a profile with a canary session is present and never
//!   sent), and `GITHUB_TOKEN` is never sent anywhere;
//! - a fork pull request and `pull_request_target` are refused with `AXINFRA_CI_EVENT_REFUSED`,
//!   and a job without `id-token: write` with `AXINFRA_CREDENTIALS`, all before any request;
//! - an R14 refusal is the control plane's `AXINFRA_API_CI_DENIED`.
//!
//! Against a real local control plane only when `AXIOM_TEST_LAXIOM_ENV` names its `laxiom.env`
//! (scratch/HSB-F2/e2e: laxiom built with `-tags localprov`, R14 verifying against a loopback
//! fake of GitHub's JWKS, a seeded CI trust policy) and `AXIOM_TEST_FAKE_GITHUB_OIDC` names the
//! fake GitHub OIDC endpoint's env file: `ci_login_round_trip_against_laxiom` runs `up`, `env`,
//! `show` and `down --cloud` as a trusted job with no `auth.json` at all, then a fork run.
//! Needs the `hosted-sandbox-test-domain` feature for that test.
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SESSION_CANARY: &str = "laxiom_SESSION_CANARY_f2";
const GITHUB_TOKEN_CANARY: &str = "ghs_GITHUB_TOKEN_CANARY_f2";
const REQUEST_TOKEN: &str = "gh-request-token-f2";
const OIDC_JWT: &str = "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJmMiJ9.c2ln";
const CI_TOKEN: &str = "axci_f2_issued_token_0123456789";
const AUDIENCE: &str = "https://api.axiomcore.dev/ci/f2-test";
const SOURCE: &str = "project(id: \"demo.infra\", version: \"1.0.0\")\nmodule demo.infra\n\nprovider cloud(kind: ProviderKind.aws, default: true)\nenvironment sandbox(mode: EnvironmentMode.emulated)\nbucket uploads()\n";

/// One recorded request: the request line, the headers (lower-cased names) and the body.
#[derive(Clone, Debug)]
struct Seen {
    line: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
    fn raw(&self) -> String {
        format!("{}\n{:?}\n{}", self.line, self.headers, self.body)
    }
}

struct Fake {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Fake {
    /// `deny_exchange`: R14 answers 401 `AXINFRA_API_CI_DENIED`.
    fn start(deny_exchange: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (log, done) = (seen.clone(), stop.clone());
        let worker = std::thread::spawn(move || {
            while !done.load(Ordering::SeqCst) {
                let (mut s, _) = match listener.accept() {
                    Ok(x) => x,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(e) => panic!("{e}"),
                };
                s.set_nonblocking(false).unwrap();
                s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut head = Vec::new();
                let mut b = [0];
                while !head.ends_with(b"\r\n\r\n") && s.read_exact(&mut b).is_ok() {
                    head.push(b[0]);
                }
                let text = String::from_utf8_lossy(&head).into_owned();
                let mut lines = text.split("\r\n");
                let line = lines.next().unwrap_or("").to_owned();
                let headers: Vec<(String, String)> =
                    lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned())).collect();
                let len = headers.iter().find(|(k, _)| k == "content-length").and_then(|(_, v)| v.parse::<usize>().ok()).unwrap_or(0);
                let mut body = vec![0; len];
                let _ = s.read_exact(&mut body);
                let seen = Seen { line: line.clone(), headers, body: String::from_utf8_lossy(&body).into_owned() };
                log.lock().unwrap().push(seen.clone());
                let (status, body) = answer(&seen, deny_exchange);
                let _ = write!(s, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = s.write_all(body.as_bytes());
            }
        });
        Self { url, seen, stop, worker: Some(worker) }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

fn answer(r: &Seen, deny_exchange: bool) -> (&'static str, String) {
    let path = r.line.split_whitespace().nth(1).unwrap_or("");
    if r.line.starts_with("GET /oidc") {
        if r.header("authorization") != Some(&format!("bearer {REQUEST_TOKEN}")) {
            return ("401 Unauthorized", json!({"message": "bad request token"}).to_string());
        }
        return ("200 OK", json!({"count": 1, "value": OIDC_JWT}).to_string());
    }
    if r.line.starts_with("POST /api/v1/ci/token ") {
        if deny_exchange {
            return ("401 Unauthorized", json!({"code": "AXINFRA_API_CI_DENIED", "category": "auth", "message": "The CI token exchange was refused", "retryable": false}).to_string());
        }
        return (
            "200 OK",
            json!({"access_token": CI_TOKEN, "token_type": "Bearer", "expires_in": 900, "scope": {"project": "00000000-0000-4000-8000-000000000001", "environment": "sandbox", "role": "deployer"}, "principal": "ci:policy-1:42"}).to_string(),
        );
    }
    if r.line.starts_with("GET ") && path.starts_with("/api/v1/projects/shop/infrastructure/environments/sandbox/sandbox") {
        if r.header("authorization") != Some(&format!("Bearer {CI_TOKEN}")) {
            return ("401 Unauthorized", json!({"code": "AXINFRA_API_UNAUTHENTICATED", "category": "auth", "message": "no", "retryable": false}).to_string());
        }
        return (
            "200 OK",
            json!({"id": "row-1", "environment": "sandbox", "instanceId": "sbx-0123", "status": "ready", "revision": 1, "requestedAt": "2026-12-11T00:00:00Z", "endpoint": "https://sbx-0123.sbx.axiomcore.dev"}).to_string(),
        );
    }
    ("404 Not Found", json!({"code": "AXINFRA_API_NOT_FOUND", "category": "notFound", "message": "No such route", "retryable": false}).to_string())
}

/// A profile with a signed-in session (the canary) linking the project, and the project.
fn workspace() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    let proj = dir.path().join("infra");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
    std::fs::write(proj.join("main.acore"), SOURCE).unwrap();
    let linked = std::fs::canonicalize(&proj).unwrap();
    let mut projects = serde_json::Map::new();
    projects.insert(linked.to_string_lossy().into_owned(), json!("shop"));
    let auth = json!({"access_token": SESSION_CANARY, "refresh_token": "refresh-unused", "projects": projects});
    std::fs::write(profile.join("auth.json"), auth.to_string()).unwrap();
    (dir, profile, linked)
}

fn event_file(dir: &Path, name: &str, head: &str) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, json!({"action": "synchronize", "number": 7, "pull_request": {"number": 7, "head": {"repo": {"full_name": head}}, "base": {"repo": {"full_name": "acme/shop"}}}, "repository": {"full_name": "acme/shop"}}).to_string())
        .unwrap();
    p
}

/// The binary as a GitHub Actions job: `oidc` adds the id-token request variables.
fn axiom_ci(fake: &Fake, profile: &Path, proj: &Path, event: &str, event_path: Option<&Path>, oidc: bool, args: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_axiom-cli"));
    c.args(args)
        .current_dir(proj)
        .env("AXIOM_CLOUD_URL", &fake.url)
        .env("AXIOM_LOCAL_PROFILE_DIR", profile)
        .env("HOME", profile)
        .env("CI", "true")
        .env("GITHUB_ACTIONS", "true")
        .env("GITHUB_EVENT_NAME", event)
        .env("GITHUB_TOKEN", GITHUB_TOKEN_CANARY)
        .env("AXIOM_CLOUD_PROJECT", "shop")
        .env("AXIOM_CLOUD_OIDC_AUDIENCE", AUDIENCE)
        .env_remove("GITHUB_EVENT_PATH")
        .env_remove("ACTIONS_ID_TOKEN_REQUEST_URL")
        .env_remove("ACTIONS_ID_TOKEN_REQUEST_TOKEN")
        .env_remove("AXIOM_REFERRAL_CODE")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .stdin(Stdio::null());
    if let Some(p) = event_path {
        c.env("GITHUB_EVENT_PATH", p);
    }
    if oidc {
        c.env("ACTIONS_ID_TOKEN_REQUEST_URL", format!("{}/oidc?api-version=2.0", fake.url)).env("ACTIONS_ID_TOKEN_REQUEST_TOKEN", REQUEST_TOKEN);
    }
    c.output().unwrap()
}

fn json_of(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON object ({e})\nstdout: {}\nstderr: {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

const STATUS: [&str; 7] = ["infra", "sandbox", "status", "--cloud", "--env", "sandbox", "--json"];

#[test]
fn a_trusted_job_signs_in_with_the_oidc_exchange_only() {
    let fake = Fake::start(false);
    let (_d, profile, proj) = workspace();
    let event = event_file(proj.parent().unwrap(), "same.json", "acme/shop");
    for (name, path) in [("push", None), ("workflow_dispatch", None), ("pull_request", Some(event.as_path()))] {
        let out = axiom_ci(&fake, &profile, &proj, name, path, true, &STATUS);
        let v = json_of(&out);
        assert!(out.status.success(), "{name}: {v}\nstderr: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(v["sandbox"]["status"], "ready", "{name}: {v}");
    }
    let seen = fake.seen();
    assert_eq!(seen.len(), 9, "three requests per run: {seen:#?}");
    for run in seen.chunks(3) {
        // 1. GitHub's token endpoint: the request bearer, the trust policy's audience.
        assert!(run[0].line.starts_with("GET /oidc?api-version=2.0&audience=https%3A%2F%2Fapi.axiomcore.dev%2Fci%2Ff2-test "), "{}", run[0].line);
        assert_eq!(run[0].header("authorization"), Some(format!("bearer {REQUEST_TOKEN}").as_str()));
        // 2. R14 with the ID token as the only credential.
        assert!(run[1].line.starts_with("POST /api/v1/ci/token "), "{}", run[1].line);
        assert_eq!(run[1].header("authorization"), None, "R14 is unauthenticated");
        let body: Value = serde_json::from_str(&run[1].body).unwrap();
        assert_eq!(body["subject_token"], OIDC_JWT);
        assert_eq!(body["grant_type"], "urn:ietf:params:oauth:grant-type:token-exchange");
        assert_eq!(body["project"], "shop");
        assert_eq!(body["environment"], "sandbox");
        // 3. The sandbox route with the CI token.
        assert!(run[2].line.starts_with("GET /api/v1/projects/shop/infrastructure/environments/sandbox/sandbox"), "{}", run[2].line);
        assert_eq!(run[2].header("authorization"), Some(format!("Bearer {CI_TOKEN}").as_str()));
    }
    for r in &seen {
        let raw = r.raw();
        assert!(!raw.contains(SESSION_CANARY), "the auth.json session was sent: {raw}");
        assert!(!raw.contains(GITHUB_TOKEN_CANARY), "GITHUB_TOKEN was sent: {raw}");
    }
}

#[test]
fn forks_and_jobs_without_an_identity_are_refused_before_any_request() {
    let fake = Fake::start(false);
    let (_d, profile, proj) = workspace();
    let fork = event_file(proj.parent().unwrap(), "fork.json", "eve/shop");
    let same = event_file(proj.parent().unwrap(), "same.json", "acme/shop");
    let up = ["infra", "sandbox", "up", "--cloud", "--env", "sandbox", "--json"];
    type Case<'a> = (&'a str, Option<&'a Path>, bool, &'a [&'a str], &'a str);
    let cases: [Case<'_>; 5] = [
        ("pull_request", Some(fork.as_path()), true, &up, "AXINFRA_CI_EVENT_REFUSED"),
        ("pull_request", None, true, &up, "AXINFRA_CI_EVENT_REFUSED"),
        ("pull_request_target", Some(same.as_path()), true, &up, "AXINFRA_CI_EVENT_REFUSED"),
        ("pull_request", Some(fork.as_path()), true, &STATUS, "AXINFRA_CI_EVENT_REFUSED"),
        ("push", None, false, &up, "AXINFRA_CREDENTIALS"),
    ];
    for (name, path, oidc, args, code) in cases {
        let out = axiom_ci(&fake, &profile, &proj, name, path, oidc, args);
        let v = json_of(&out);
        assert!(!out.status.success(), "{name}: {v}");
        assert_eq!(v["error"]["code"], code, "{name} {path:?}: {v}");
        let text = format!("{v}{}", String::from_utf8_lossy(&out.stderr));
        assert!(!text.contains(GITHUB_TOKEN_CANARY) && !text.contains(SESSION_CANARY), "{text}");
    }
    assert!(fake.seen().is_empty(), "no request: {:#?}", fake.seen());
}

#[test]
fn an_exchange_refusal_is_the_control_planes_code() {
    let fake = Fake::start(true);
    let (_d, profile, proj) = workspace();
    let out = axiom_ci(&fake, &profile, &proj, "push", None, true, &STATUS);
    let v = json_of(&out);
    assert!(!out.status.success(), "{v}");
    assert_eq!(v["error"]["code"], "AXINFRA_API_CI_DENIED", "{v}");
    let seen = fake.seen();
    assert_eq!(seen.len(), 2, "no sandbox call after a refusal: {seen:#?}");
    assert!(seen.iter().all(|r| !r.raw().contains(SESSION_CANARY)), "{seen:#?}");
}

// ---------------------------------------------------------------------------
// e2e against laxiom

struct Laxiom {
    url: String,
    project: String,
    oidc_url: String,
    request_token: String,
    oidc_log: PathBuf,
    audience: String,
}

fn laxiom() -> Option<Laxiom> {
    let env_file = std::env::var_os("AXIOM_TEST_LAXIOM_ENV")?;
    let oidc_file = std::env::var_os("AXIOM_TEST_FAKE_GITHUB_OIDC").expect("AXIOM_TEST_FAKE_GITHUB_OIDC with AXIOM_TEST_LAXIOM_ENV");
    let read = |f: &std::ffi::OsStr| std::fs::read_to_string(f).unwrap();
    let (lx, oidc) = (read(&env_file), read(&oidc_file));
    let get = |text: &str, k: &str| text.lines().find_map(|l| l.strip_prefix(&format!("{k}="))).map(str::to_owned).unwrap_or_else(|| panic!("{k} missing"));
    Some(Laxiom {
        url: get(&lx, "LAXIOM_URL"),
        project: get(&lx, "LAXIOM_PROJECT"),
        oidc_url: get(&oidc, "FAKE_OIDC_URL"),
        request_token: std::fs::read_to_string(get(&oidc, "FAKE_OIDC_REQUEST_TOKEN_FILE")).unwrap().trim().to_owned(),
        oidc_log: PathBuf::from(get(&oidc, "FAKE_OIDC_LOG")),
        audience: get(&oidc, "FAKE_OIDC_AUDIENCE"),
    })
}

/// The binary as a GitHub Actions job against laxiom; `$HOME` is an empty profile.
/// `AXIOM_TEST_AXIOM_CLI` pins a copy of the binary (a shared target dir may relink
/// `axiom-cli` from another worktree while the e2e runs).
fn axiom_lx(lx: &Laxiom, profile: &Path, proj: &Path, event: &str, event_path: Option<&Path>, args: &[&str]) -> Output {
    let bin = std::env::var_os("AXIOM_TEST_AXIOM_CLI").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_axiom-cli")));
    let mut c = Command::new(bin);
    c.args(args)
        .current_dir(proj)
        .env("AXIOM_CLOUD_URL", &lx.url)
        .env("AXIOM_LOCAL_PROFILE_DIR", profile)
        .env("HOME", profile)
        .env("CI", "true")
        .env("GITHUB_ACTIONS", "true")
        .env("GITHUB_EVENT_NAME", event)
        .env("GITHUB_TOKEN", GITHUB_TOKEN_CANARY)
        .env("AXIOM_CLOUD_PROJECT", &lx.project)
        .env("AXIOM_CLOUD_OIDC_AUDIENCE", &lx.audience)
        .env("ACTIONS_ID_TOKEN_REQUEST_URL", &lx.oidc_url)
        .env("ACTIONS_ID_TOKEN_REQUEST_TOKEN", &lx.request_token)
        .env_remove("GITHUB_EVENT_PATH")
        .env_remove("AXIOM_REFERRAL_CODE")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .stdin(Stdio::null());
    if let Some(p) = event_path {
        c.env("GITHUB_EVENT_PATH", p);
    }
    c.output().unwrap()
}

fn oidc_requests(lx: &Laxiom) -> Vec<String> {
    std::fs::read_to_string(&lx.oidc_log).unwrap_or_default().lines().map(str::to_owned).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn ci_login_round_trip_against_laxiom() {
    let Some(lx) = laxiom() else {
        eprintln!("skipped: set AXIOM_TEST_LAXIOM_ENV and AXIOM_TEST_FAKE_GITHUB_OIDC (scratch/HSB-F2/e2e/e2e.sh)");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    let proj = dir.path().join("infra");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::create_dir_all(proj.join("seeds")).unwrap();
    std::fs::write(proj.join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
    std::fs::write(proj.join("main.acore"), SOURCE).unwrap();
    std::fs::write(
        proj.join("seeds/bucket.uploads.seed.json"),
        r#"{"format":"axiom-infrastructure-seed/v1","resource":"bucket.uploads","operations":[{"op":"put","key":"hello.txt","text":"hello from ci"}]}"#,
    )
    .unwrap();
    let proj = std::fs::canonicalize(&proj).unwrap();
    let run = |args: &[&str]| {
        let out = axiom_lx(&lx, &profile, &proj, "push", None, args);
        let v = json_of(&out);
        assert!(out.status.success(), "{args:?}: {v}\nstderr: {}", String::from_utf8_lossy(&out.stderr));
        v
    };
    // At most one exchange every 3 s while polling (R14 allows 30 per project and minute).
    let wait_gone = || async {
        for _ in 0..40 {
            let s = run(&["infra", "sandbox", "status", "--cloud", "--env", "sandbox", "--json"]);
            if s["sandbox"].is_null() || s["sandbox"]["status"] == "deleted" {
                return;
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        panic!("the hosted sandbox was not deleted in time");
    };
    let st = run(&["infra", "sandbox", "status", "--cloud", "--env", "sandbox", "--json"]);
    if !st["sandbox"].is_null() && st["sandbox"]["status"] != "deleted" {
        run(&["infra", "sandbox", "down", "--cloud", "--env", "sandbox", "--yes", "--json"]);
        wait_gone().await;
    }

    // A trusted push job: up --cloud with the CI token only.
    let t0 = std::time::Instant::now();
    let up = run(&["infra", "sandbox", "up", "--cloud", "--env", "sandbox", "--json"]);
    eprintln!("CI up --cloud ready in {:?}", t0.elapsed());
    assert_eq!(up["sandbox"]["status"], "ready", "{up}");
    assert_eq!(up["bundle"]["seeds"], 1, "{up}");
    let env = run(&["infra", "sandbox", "env", "--cloud", "--env", "sandbox", "--json"]);
    let key_id = env["variables"]["AWS_ACCESS_KEY_ID"].as_str().unwrap().to_owned();
    let secret = env["variables"]["AWS_SECRET_ACCESS_KEY"].as_str().unwrap().to_owned();
    assert!(!key_id.is_empty() && !secret.is_empty());
    let shown = run(&["infra", "sandbox", "show", "bucket.uploads", "hello.txt", "--cloud", "--env", "sandbox", "--json"]);
    assert_eq!(shown["items"][0]["text"], "hello from ci", "{shown}");

    // A fork pull request: refused before any request (no OIDC fetch, no exchange).
    let before = oidc_requests(&lx).len();
    let event = dir.path().join("fork.json");
    std::fs::write(&event, json!({"action": "synchronize", "pull_request": {"number": 9, "head": {"repo": {"full_name": "eve/shop"}}, "base": {"repo": {"full_name": "acme/shop"}}}, "repository": {"full_name": "acme/shop"}}).to_string()).unwrap();
    for verb in [&["infra", "sandbox", "up", "--cloud", "--env", "sandbox", "--json"][..], &["infra", "sandbox", "down", "--cloud", "--env", "sandbox", "--yes", "--json"][..]] {
        let out = axiom_lx(&lx, &profile, &proj, "pull_request", Some(&event), verb);
        let v = json_of(&out);
        assert!(!out.status.success(), "{verb:?}: {v}");
        assert_eq!(v["error"]["code"], "AXINFRA_CI_EVENT_REFUSED", "{verb:?}: {v}");
    }
    assert_eq!(oidc_requests(&lx).len(), before, "a fork run requests no OIDC token");
    assert_eq!(run(&["infra", "sandbox", "status", "--cloud", "--env", "sandbox", "--json"])["sandbox"]["status"], "ready", "the fork run changed nothing");

    // down --cloud as the trusted job.
    let down = run(&["infra", "sandbox", "down", "--cloud", "--env", "sandbox", "--yes", "--json"]);
    assert!(matches!(down["sandbox"]["status"].as_str(), Some("deleting" | "deleted")), "{down}");
    wait_gone().await;

    // No auth.json anywhere, no GITHUB_TOKEN sent to the OIDC endpoint, no gateway key on disk.
    let requests = oidc_requests(&lx);
    assert!(!requests.is_empty());
    assert!(requests.iter().all(|l| !l.contains(GITHUB_TOKEN_CANARY)), "GITHUB_TOKEN reached the OIDC endpoint");
    let mut files = Vec::new();
    let mut stack = vec![profile.clone(), proj.clone()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                stack.push(e.path());
            } else {
                files.push(e.path());
            }
        }
    }
    assert!(!profile.join("auth.json").exists(), "a CI run wrote auth.json");
    for f in &files {
        let bytes = std::fs::read(f).unwrap_or_default();
        for c in [key_id.as_str(), secret.as_str(), GITHUB_TOKEN_CANARY, lx.request_token.as_str()] {
            assert!(!bytes.windows(c.len()).any(|w| w == c.as_bytes()), "{} holds a credential", f.display());
        }
    }
    eprintln!("CI e2e: {} OIDC requests, {} files checked, profile entries: {:?}", requests.len(), files.len(), std::fs::read_dir(&profile).unwrap().flatten().map(|e| e.file_name()).collect::<Vec<_>>());
}
