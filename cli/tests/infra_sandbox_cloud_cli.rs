//! `axiom infra sandbox … --cloud` (IF15 HSB-CLI): the hosted sandbox from the CLI.
//!
//! Always run, against a recording loopback control plane:
//! - C15-12: `up --cloud` on an Axiom Cloud contract is refused before any request;
//! - `--instance` is refused with `AIN112` before any request (HS-14, until IF14).
//!
//! Run against a real local control plane only when `AXIOM_TEST_LAXIOM_ENV` names its
//! `laxiom.env` (scratch/HSB-CLI/laxiom-up.sh: the Go API and worker built with `-tags
//! localprov`, PostgreSQL 17, the `axiom-sandbox-host` gateway and the pinned AWS engine), and
//! `AXIOM_TEST_LOCALPROV_GATEWAY_BIN` names the gateway binary the provisioner runs:
//! - C15-4: `up --cloud` with seed data (two objects, three queue messages, one collection
//!   item); the instance is killed; the next read waits out the cold start (503, Retry-After)
//!   and finds exactly the declared seed again, while an object written before the kill is
//!   gone (nothing persisted);
//! - reset gives a new revision with new keys (the old key is refused); down deletes;
//! - C15-10: no gateway key or token ever lands in the project, the profile (`$HOME`) or the
//!   CLI's state folder.
//! - hosted egress: `axiom infra link --target hosted` is `AIN372` without a live hosted
//!   sandbox, succeeds through it while it is live (`deployment.json` `egressHosts` names its
//!   gateway host, attested as the workload), and is `AIN372` again after `down`.
//!
//! - F1 (with the `infra-gcp` feature and laxiom's GCP engine): the same round trip for a GCP
//!   project through the gateway's bearer token, and C15-10 for the tokens.
//!
//! Needs the `hosted-sandbox-test-domain` feature (the local provisioner's endpoints are
//! `http://<instance>.sbx.localhost:<port>`).
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn axiom(cloud_url: &str, profile: &Path, proj: &Path, args: &[&str]) -> Output {
    // `AXIOM_TEST_AXIOM_CLI` pins a copy of the binary for the laxiom e2e (a shared target
    // dir may relink `axiom-cli` from another worktree while it runs).
    Command::new(std::env::var_os("AXIOM_TEST_AXIOM_CLI").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_axiom-cli"))))
        .args(args)
        .current_dir(proj)
        .env("AXIOM_CLOUD_URL", cloud_url)
        .env("AXIOM_LOCAL_PROFILE_DIR", profile)
        .env("HOME", profile)
        .env("CI", "true")
        .env_remove("AXIOM_REFERRAL_CODE")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn json_of(args: &[&str], out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!("{args:?}: stdout is not one JSON object ({e})\nstdout: {}\nstderr: {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    })
}

/// A signed-in profile (`auth.json`) and an infrastructure project linked to `slug`.
fn workspace(source: &str, slug: &str, token: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    let proj = dir.path().join("infra");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
    std::fs::write(proj.join("main.acore"), source).unwrap();
    let linked = std::fs::canonicalize(&proj).unwrap();
    let mut projects = serde_json::Map::new();
    projects.insert(linked.to_string_lossy().into_owned(), json!(slug));
    let auth = json!({"access_token": token, "refresh_token": "laxiom-refresh-unused", "projects": projects});
    std::fs::write(profile.join("auth.json"), auth.to_string()).unwrap();
    (dir, profile, linked)
}

/// A loopback control plane that answers 404 to everything and records what it saw.
struct Recorder {
    url: String,
    seen: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Recorder {
    fn start() -> Self {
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
                s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut head = Vec::new();
                let mut b = [0];
                while !head.ends_with(b"\r\n\r\n") && s.read_exact(&mut b).is_ok() {
                    head.push(b[0]);
                }
                log.lock().unwrap().push(String::from_utf8_lossy(&head).lines().next().unwrap_or("").to_owned());
                let body = br#"{"code":"AXINFRA_API_NOT_FOUND","category":"notFound","message":"No such route","retryable":false}"#;
                let _ = write!(s, "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = s.write_all(body);
            }
        });
        Self { url, seen, stop, worker: Some(worker) }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

const AWS_SOURCE: &str = "project(id: \"demo.infra\", version: \"1.0.0\")\nmodule demo.infra\n\nprovider cloud(kind: ProviderKind.aws, default: true)\nenvironment sandbox(mode: EnvironmentMode.emulated)\nbucket uploads()\nqueue jobs()\n";

/// C15-12: an Axiom Cloud contract (all, or mixed with AWS) never reaches the control plane.
/// This compiler still refuses the `axiomCloud` kind itself (`AIN112`); once it accepts it, the
/// CLI's own check answers `AIN297` (HS-15). Either way: no request.
#[test]
fn axiom_cloud_contracts_are_refused_before_any_request() {
    let cloud = Recorder::start();
    for source in [
        "project(id: \"demo.infra\", version: \"1.0.0\")\nmodule demo.infra\n\nprovider axiom(kind: ProviderKind.axiomCloud, default: true)\nenvironment sandbox(mode: EnvironmentMode.emulated)\nsecret token(purpose: SecretPurpose.authenticateHttp)\n",
        "project(id: \"demo.infra\", version: \"1.0.0\")\nmodule demo.infra\n\nprovider cloud(kind: ProviderKind.aws, default: true)\nprovider axiom(kind: ProviderKind.axiomCloud)\nenvironment sandbox(mode: EnvironmentMode.emulated)\nbucket uploads()\n",
    ] {
        let (_d, profile, proj) = workspace(source, "demo", "stub-access");
        let args = ["infra", "sandbox", "up", "--cloud", "--env", "sandbox", "--json"];
        let out = axiom(&cloud.url, &profile, &proj, &args);
        assert!(!out.status.success(), "{source}");
        let v = json_of(&args, &out);
        let code = v["error"]["code"].as_str().unwrap_or_default().to_owned();
        let stderr = String::from_utf8_lossy(&out.stderr);
        // AIN303 wraps the compiler's own refusal of the kind (`error[AIN112]`).
        assert!(code == "AIN297" || code == "AIN112" || (code == "AIN303" && stderr.contains("error[AIN112]")), "{source}: {v}\n{stderr}");
    }
    assert_eq!(cloud.seen.lock().unwrap().len(), 0, "no request: {:?}", cloud.seen.lock().unwrap());
}

/// HS-14: `--instance` waits for environment instances (IF14); refused before any request.
#[test]
fn instances_are_refused_before_any_request() {
    let cloud = Recorder::start();
    let (_d, profile, proj) = workspace(AWS_SOURCE, "demo", "stub-access");
    for verb in ["up", "status", "env", "down"] {
        let args = ["infra", "sandbox", verb, "--cloud", "--env", "sandbox", "--instance", "pr-7", "--json"];
        let out = axiom(&cloud.url, &profile, &proj, &args);
        assert!(!out.status.success(), "{verb}");
        assert_eq!(json_of(&args, &out)["error"]["code"], "AIN112", "{verb}");
    }
    assert_eq!(cloud.seen.lock().unwrap().len(), 0, "{:?}", cloud.seen.lock().unwrap());
}

/// `--instance` and `--yes` need `--cloud`; `--watch` and `--cloud` exclude each other.
#[test]
fn cloud_flags_are_checked_by_the_parser() {
    let cloud = Recorder::start();
    let (_d, profile, proj) = workspace(AWS_SOURCE, "demo", "stub-access");
    for args in [
        vec!["infra", "sandbox", "up", "--instance", "pr-7"],
        vec!["infra", "sandbox", "down", "--yes"],
        vec!["infra", "sandbox", "up", "--cloud", "--watch"],
    ] {
        let out = axiom(&cloud.url, &profile, &proj, &args);
        assert!(!out.status.success(), "{args:?}");
    }
    assert_eq!(cloud.seen.lock().unwrap().len(), 0);
}

// ---------------------------------------------------------------------------------------------
// Against laxiom with the local provisioner

struct Laxiom {
    url: String,
    project: String,
    token: String,
    gateway_bin: PathBuf,
}

fn laxiom() -> Option<Laxiom> {
    let env_file = std::env::var_os("AXIOM_TEST_LAXIOM_ENV")?;
    let gateway_bin = PathBuf::from(std::env::var_os("AXIOM_TEST_LOCALPROV_GATEWAY_BIN").expect("AXIOM_TEST_LOCALPROV_GATEWAY_BIN with AXIOM_TEST_LAXIOM_ENV"));
    let text = std::fs::read_to_string(env_file).unwrap();
    let get = |k: &str| text.lines().find_map(|l| l.strip_prefix(&format!("{k}="))).map(str::to_owned).unwrap_or_else(|| panic!("{k} missing"));
    let token = std::fs::read_to_string(get("LAXIOM_TOKEN_FILE")).unwrap().trim().to_owned();
    Some(Laxiom { url: get("LAXIOM_URL"), project: get("LAXIOM_PROJECT"), token, gateway_bin })
}

const SEEDED_SOURCE: &str = "project(id: \"demo.hosted\", version: \"1.0.0\")\nmodule demo.hosted\n\nprovider cloud(kind: ProviderKind.aws, default: true)\nenvironment sandbox(mode: EnvironmentMode.emulated)\nbucket uploads()\nqueue jobs()\ncollection items(key: .id)\n";

fn write_seeds(proj: &Path) {
    let seeds = proj.join("seeds");
    std::fs::create_dir_all(seeds.join("files")).unwrap();
    std::fs::write(seeds.join("files/logo.bin"), [0u8, 1, 2, 3, 255]).unwrap();
    std::fs::write(
        seeds.join("bucket.uploads.seed.json"),
        r#"{"format":"axiom-infrastructure-seed/v1","resource":"bucket.uploads","operations":[{"op":"put","key":"hello.txt","text":"hello hosted"},{"op":"put","key":"logo.bin","file":"seeds/files/logo.bin"}]}"#,
    )
    .unwrap();
    std::fs::write(
        seeds.join("queue.jobs.seed.json"),
        r#"{"format":"axiom-infrastructure-seed/v1","resource":"queue.jobs","operations":[{"op":"send","body":{"n":1},"dedup":"m1"},{"op":"send","body":{"n":2},"dedup":"m2"},{"op":"send","body":{"n":3},"dedup":"m3"}]}"#,
    )
    .unwrap();
    std::fs::write(
        seeds.join("collection.items.seed.json"),
        r#"{"format":"axiom-infrastructure-seed/v1","resource":"collection.items","operations":[{"op":"put","item":{"id":"a","name":"first"}}]}"#,
    )
    .unwrap();
}

/// Every file under `dir` (links not followed) whose bytes contain one of `canaries`.
fn files_containing(dir: &Path, canaries: &[String], found: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let path = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            files_containing(&path, canaries, found);
        } else if ft.is_file() {
            if let Ok(bytes) = std::fs::read(&path) {
                if canaries.iter().any(|c| !c.is_empty() && bytes.windows(c.len()).any(|w| w == c.as_bytes())) {
                    found.push(path);
                }
            }
        }
    }
}

/// The process groups of the gateways the provisioner runs (by their binary path).
fn gateway_groups(bin: &Path) -> Vec<i32> {
    let out = Command::new("/bin/ps").args(["-axo", "pid=,pgid=,command="]).output().unwrap();
    let bin = bin.to_string_lossy();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let (_pid, pgid, cmd) = (it.next()?, it.next()?, it.next()?);
            (cmd == bin).then(|| pgid.parse().ok()).flatten()
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn hosted_sandbox_round_trip_against_laxiom() {
    let Some(lx) = laxiom() else {
        eprintln!("skipped: set AXIOM_TEST_LAXIOM_ENV and AXIOM_TEST_LOCALPROV_GATEWAY_BIN (scratch/HSB-CLI/laxiom-up.sh)");
        return;
    };
    let (_d, profile, proj) = workspace(SEEDED_SOURCE, &lx.project, &lx.token);
    write_seeds(&proj);
    let run = |args: &[&str]| {
        let out = axiom(&lx.url, &profile, &proj, args);
        let v = json_of(args, &out);
        assert!(out.status.success(), "{args:?}: {v}\nstderr: {}", String::from_utf8_lossy(&out.stderr));
        v
    };
    // A clean start: no sandbox left by an earlier run.
    let st = run(&["infra", "sandbox", "status", "--cloud", "--env", "sandbox", "--json"]);
    if !st["sandbox"].is_null() && st["sandbox"]["status"] != "deleted" {
        run(&["infra", "sandbox", "down", "--cloud", "--env", "sandbox", "--yes", "--json"]);
        wait_status(&run, |s| s.is_null() || s["status"] == "deleted").await;
    }

    // up --cloud: the bundle is uploaded with its digest; the instance becomes ready.
    let t0 = Instant::now();
    let up = run(&["infra", "sandbox", "up", "--cloud", "--env", "sandbox", "--json"]);
    eprintln!("up --cloud ready in {:?}", t0.elapsed());
    assert_eq!(up["cloud"], true);
    assert_eq!(up["sandbox"]["status"], "ready", "{up}");
    assert_eq!(up["bundle"]["seeds"], 3, "{up}");
    assert_eq!(up["bundle"]["files"], 1, "{up}");
    assert_eq!(up["sandbox"]["bundleId"], up["bundle"]["id"]);
    let endpoint = up["sandbox"]["endpoint"].as_str().unwrap().to_owned();
    assert!(endpoint.starts_with("http://sbx-") && endpoint.contains(".sbx.localhost:"), "{endpoint}");
    let revision = up["sandbox"]["revision"].as_u64().unwrap();

    // env --cloud: the gateway credentials, in memory for this one command.
    let env1 = run(&["infra", "sandbox", "env", "--cloud", "--env", "sandbox", "--json"]);
    let key_id = env1["variables"]["AWS_ACCESS_KEY_ID"].as_str().unwrap().to_owned();
    let secret = env1["variables"]["AWS_SECRET_ACCESS_KEY"].as_str().unwrap().to_owned();
    assert_eq!(env1["variables"]["AWS_ENDPOINT_URL"], endpoint.as_str());
    assert!(!key_id.is_empty() && !secret.is_empty());

    // The declared seed, through the control plane's read-only views.
    let seed_present = |label: &str| {
        let b = run(&["infra", "sandbox", "show", "bucket.uploads", "--cloud", "--env", "sandbox", "--json"]);
        let mut keys: Vec<String> = b["items"].as_array().unwrap().iter().map(|o| o["key"].as_str().unwrap().to_owned()).collect();
        keys.sort();
        assert_eq!(keys, ["hello.txt", "logo.bin"], "{label}: {b}");
        let q = run(&["infra", "sandbox", "show", "queue.jobs", "--cloud", "--env", "sandbox", "--json"]);
        assert_eq!(q["items"].as_array().unwrap().len(), 3, "{label}: {q}");
        let c = run(&["infra", "sandbox", "show", "collection.items", "--cloud", "--env", "sandbox", "--json"]);
        assert_eq!(c["items"].as_array().unwrap().len(), 1, "{label}: {c}");
        let o = run(&["infra", "sandbox", "show", "bucket.uploads", "hello.txt", "--cloud", "--env", "sandbox", "--json"]);
        assert_eq!(o["items"][0]["text"], "hello hosted", "{label}: {o}");
        (b, q, c)
    };
    seed_present("after up");

    // A write through the gateway with the gateway key (re-signed toward the engine).
    let authority = endpoint.trim_start_matches("http://").trim_end_matches('/').to_owned();
    let bucket = run(&["infra", "sandbox", "show", "bucket.uploads", "--cloud", "--env", "sandbox", "--json"])["physicalName"].as_str().unwrap().to_owned();
    let client = infra_sandbox::http::loopback_client(Duration::from_secs(30));
    let key = infra_sandbox::sigv4::AccessKey::new(key_id.clone(), secret.clone());
    let put = infra_sandbox::http::signed(&client, &authority, "PUT", &format!("/{bucket}/after-start.txt"), &[], &[], &[], b"not persisted".to_vec(), "s3", "us-east-1", &key)
        .await
        .unwrap();
    assert_eq!(put.status, 200, "{}", put.text());
    let b = run(&["infra", "sandbox", "show", "bucket.uploads", "--cloud", "--env", "sandbox", "--json"]);
    assert_eq!(b["items"].as_array().unwrap().len(), 3, "{b}");

    // C15-4: kill the instance. The next read cold-starts it: 503 Retry-After while it
    // reseeds, then exactly the declared seed (the object written above is gone).
    let groups = gateway_groups(&lx.gateway_bin);
    assert_eq!(groups.len(), 1, "one running instance: {groups:?}");
    for g in &groups {
        let _ = Command::new("/bin/kill").args(["-KILL", &format!("-{g}")]).status();
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    while !gateway_groups(&lx.gateway_bin).is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(gateway_groups(&lx.gateway_bin).is_empty(), "the instance is gone");
    let q = run(&["infra", "sandbox", "show", "queue.jobs", "--cloud", "--env", "sandbox", "--json"]);
    assert!(q["startRetries"].as_u64().unwrap() >= 1, "the first read waited out the cold start (503): {q}");
    assert_eq!(q["items"].as_array().unwrap().len(), 3, "{q}");
    seed_present("after the instance was killed");
    assert_eq!(run(&["infra", "sandbox", "status", "--cloud", "--env", "sandbox", "--json"])["sandbox"]["revision"].as_u64(), Some(revision));

    // reset: a new revision with new keys; the old key is refused by the new instance.
    let reset = run(&["infra", "sandbox", "reset", "--cloud", "--env", "sandbox", "--yes", "--json"]);
    assert_eq!(reset["sandbox"]["status"], "resetting", "{reset}");
    wait_status(&run, |s| s["status"] == "ready" && s["revision"].as_u64() == Some(revision + 1)).await;
    let env2 = run(&["infra", "sandbox", "env", "--cloud", "--env", "sandbox", "--json"]);
    let key_id2 = env2["variables"]["AWS_ACCESS_KEY_ID"].as_str().unwrap().to_owned();
    let secret2 = env2["variables"]["AWS_SECRET_ACCESS_KEY"].as_str().unwrap().to_owned();
    assert_ne!(key_id2, key_id, "credentials are fetched again after a reset");
    let old = infra_sandbox::http::signed(&client, &authority, "GET", &format!("/{bucket}"), &[], &[], &[], Vec::new(), "s3", "us-east-1", &key).await.unwrap();
    assert_eq!(old.status, 401, "the previous revision's key is refused");
    seed_present("after reset");

    // down: deleted.
    let down = run(&["infra", "sandbox", "down", "--cloud", "--env", "sandbox", "--yes", "--json"]);
    assert!(matches!(down["sandbox"]["status"].as_str(), Some("deleting" | "deleted")), "{down}");
    wait_status(&run, |s| s.is_null() || s["status"] == "deleted").await;
    let deadline = Instant::now() + Duration::from_secs(15);
    while !gateway_groups(&lx.gateway_bin).is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(gateway_groups(&lx.gateway_bin).is_empty(), "no instance left after down");

    // C15-10: no gateway key or token on disk: the project (and its .axiom state folder) and
    // the profile, which is $HOME here.
    let canaries = vec![key_id, secret, key_id2, secret2];
    let mut found = Vec::new();
    files_containing(&proj, &canaries, &mut found);
    files_containing(&profile, &canaries, &mut found);
    assert!(found.is_empty(), "credentials written to {found:?}");
    eprintln!("C15-10: searched {} and {} for 4 canaries: none found", proj.display(), profile.display());
}

const GCP_SOURCE: &str = "project(id: \"demo.hostedgcp\", version: \"1.0.0\")\nmodule demo.hostedgcp\n\nprovider cloud(kind: ProviderKind.gcp, default: true)\nenvironment sandbox(mode: EnvironmentMode.emulated)\nbucket uploads()\n";

/// IF15 F1, against laxiom with the GCP engine: the hosted GCP binding. `up --cloud` on a GCP
/// project; `env --cloud` hands out the endpoint and the gateway's bearer token (in memory);
/// `show --cloud` names the bucket with the CLI's hosted GCP target (the instance's views read
/// AWS only, so it is refused with the name); the bucket answers through the gateway with the
/// token and only with it; C15-4 (a kill drops a write, the cold start re-applies the plan);
/// reset and down; C15-10 for the tokens.
#[cfg(feature = "infra-gcp")]
#[tokio::test(flavor = "multi_thread")]
async fn hosted_gcp_sandbox_round_trip_against_laxiom() {
    let Some(lx) = laxiom() else {
        eprintln!("skipped: set AXIOM_TEST_LAXIOM_ENV and AXIOM_TEST_LOCALPROV_GATEWAY_BIN (laxiom with a GCP engine)");
        return;
    };
    let (_d, profile, proj) = workspace(GCP_SOURCE, &lx.project, &lx.token);
    let run = |args: &[&str]| {
        let out = axiom(&lx.url, &profile, &proj, args);
        let v = json_of(args, &out);
        assert!(out.status.success(), "{args:?}: {v}\nstderr: {}", String::from_utf8_lossy(&out.stderr));
        v
    };
    let st = run(&["infra", "sandbox", "status", "--cloud", "--env", "sandbox", "--json"]);
    if !st["sandbox"].is_null() && st["sandbox"]["status"] != "deleted" {
        run(&["infra", "sandbox", "down", "--cloud", "--env", "sandbox", "--yes", "--json"]);
        wait_status(&run, |s| s.is_null() || s["status"] == "deleted").await;
    }

    let t0 = Instant::now();
    let up = run(&["infra", "sandbox", "up", "--cloud", "--env", "sandbox", "--json"]);
    eprintln!("up --cloud (gcp) ready in {:?}", t0.elapsed());
    assert_eq!(up["sandbox"]["status"], "ready", "{up}");
    let endpoint = up["sandbox"]["endpoint"].as_str().unwrap().trim_end_matches('/').to_owned();
    assert!(endpoint.starts_with("http://sbx-") && endpoint.contains(".sbx.localhost:"), "{endpoint}");
    let revision = up["sandbox"]["revision"].as_u64().unwrap();

    // env --cloud: GCP variables only (the plan uses no AWS provider).
    let env1 = run(&["infra", "sandbox", "env", "--cloud", "--env", "sandbox", "--json"]);
    assert_eq!(env1["variables"]["AXIOM_SANDBOX_GCP_ENDPOINT"].as_str().map(|e| e.trim_end_matches('/')), Some(endpoint.as_str()), "{env1}");
    assert!(env1["variables"]["AWS_ACCESS_KEY_ID"].is_null(), "{env1}");
    assert!(env1["gcpTokenExpiresAt"].as_str().is_some_and(|e| !e.is_empty()), "{env1}");
    let token1 = env1["variables"]["AXIOM_SANDBOX_GCP_TOKEN"].as_str().unwrap().to_owned();
    assert!(token1.len() > 40, "a signed token");

    // show --cloud: the hosted GCP target names the bucket, then refuses the view.
    let args = ["infra", "sandbox", "show", "bucket.uploads", "--cloud", "--env", "sandbox", "--json"];
    let out = axiom(&lx.url, &profile, &proj, &args);
    let shown = json_of(&args, &out);
    assert!(!out.status.success(), "{shown}");
    assert_eq!(shown["error"]["code"], "AXINFRA_SANDBOX_INSPECT", "{shown}");
    assert_eq!(shown["provider"], "gcp", "{shown}");
    let bucket = shown["physicalName"].as_str().unwrap().to_owned();
    assert!(!String::from_utf8_lossy(&out.stdout).contains(&token1) && !String::from_utf8_lossy(&out.stderr).contains(&token1));

    // The bucket, through the gateway: only with the bearer token.
    let client = infra_sandbox::http::loopback_client(Duration::from_secs(30));
    let bucket_url = format!("{endpoint}/storage/v1/b/{bucket}");
    let get = |token: Option<String>| {
        let (client, url) = (client.clone(), bucket_url.clone());
        async move {
            let mut req = client.get(&url);
            if let Some(t) = token {
                req = req.bearer_auth(t);
            }
            let r = req.send().await.unwrap();
            let status = r.status().as_u16();
            (status, r.text().await.unwrap())
        }
    };
    let (status, body) = get(Some(token1.clone())).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["name"], bucket.as_str(), "{body}");
    let (status, body) = get(None).await;
    assert_eq!((status, body.as_str()), (401, ""), "no credential: 401, empty body");
    // Flip one signature character well inside the last segment (the final base64url
    // character carries padding bits only).
    let mut forged: Vec<char> = token1.chars().collect();
    let i = forged.len() - 10;
    forged[i] = if forged[i] == 'A' { 'B' } else { 'A' };
    let forged: String = forged.into_iter().collect();
    let (status, body) = get(Some(forged)).await;
    assert_eq!((status, body.as_str()), (401, ""), "a tampered token: 401, empty body");

    // A write with the token, then C15-4: kill the instance; the next request cold-starts it
    // (503 Retry-After while it re-applies the plan); the bucket is back, the object is gone.
    let upload = format!("{endpoint}/upload/storage/v1/b/{bucket}/o?uploadType=media&name=after-start.txt");
    let put = client.post(&upload).bearer_auth(&token1).header("content-type", "text/plain").body("not persisted").send().await.unwrap();
    assert_eq!(put.status().as_u16(), 200, "{}", put.text().await.unwrap());
    let objects = format!("{bucket_url}/o");
    let names = |v: &Value| v["items"].as_array().map(|a| a.iter().filter_map(|o| o["name"].as_str().map(str::to_owned)).collect::<Vec<_>>()).unwrap_or_default();
    let listed: Value = client.get(&objects).bearer_auth(&token1).send().await.unwrap().json().await.unwrap();
    assert_eq!(names(&listed), ["after-start.txt"], "{listed}");
    let groups = gateway_groups(&lx.gateway_bin);
    assert_eq!(groups.len(), 1, "one running instance: {groups:?}");
    for g in &groups {
        let _ = Command::new("/bin/kill").args(["-KILL", &format!("-{g}")]).status();
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    while !gateway_groups(&lx.gateway_bin).is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(gateway_groups(&lx.gateway_bin).is_empty(), "the instance is gone");
    let (mut starting, deadline) = (0u32, Instant::now() + Duration::from_secs(120));
    let listed: Value = loop {
        let r = client.get(&objects).bearer_auth(&token1).send().await;
        match r {
            Ok(r) if r.status().as_u16() == 503 => {
                assert!(r.headers().get("retry-after").is_some(), "503 carries Retry-After");
                starting += 1;
            }
            Ok(r) if r.status().is_success() => break r.json().await.unwrap(),
            Ok(r) => panic!("cold start: {} {}", r.status(), r.text().await.unwrap_or_default()),
            Err(_) => starting += 1,
        }
        assert!(Instant::now() < deadline, "cold start timed out");
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    assert!(starting >= 1, "the first request waited out the cold start");
    assert!(names(&listed).is_empty(), "nothing persisted across the restart: {listed}");
    eprintln!("C15-4 (gcp): cold start answered after {starting} retries; the bucket is back and empty");
    assert_eq!(run(&["infra", "sandbox", "status", "--cloud", "--env", "sandbox", "--json"])["sandbox"]["revision"].as_u64(), Some(revision));

    // reset: a new revision; credentials are fetched again and the bucket answers.
    let reset = run(&["infra", "sandbox", "reset", "--cloud", "--env", "sandbox", "--yes", "--json"]);
    assert_eq!(reset["sandbox"]["status"], "resetting", "{reset}");
    wait_status(&run, |s| s["status"] == "ready" && s["revision"].as_u64() == Some(revision + 1)).await;
    let env2 = run(&["infra", "sandbox", "env", "--cloud", "--env", "sandbox", "--json"]);
    let token2 = env2["variables"]["AXIOM_SANDBOX_GCP_TOKEN"].as_str().unwrap().to_owned();
    let (status, body) = get(Some(token2.clone())).await;
    assert_eq!(status, 200, "{body}");

    let down = run(&["infra", "sandbox", "down", "--cloud", "--env", "sandbox", "--yes", "--json"]);
    assert!(matches!(down["sandbox"]["status"].as_str(), Some("deleting" | "deleted")), "{down}");
    wait_status(&run, |s| s.is_null() || s["status"] == "deleted").await;
    let deadline = Instant::now() + Duration::from_secs(15);
    while !gateway_groups(&lx.gateway_bin).is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(gateway_groups(&lx.gateway_bin).is_empty(), "no instance left after down");

    // C15-10 (gcp): no token on disk in the project, its .axiom folder, or the profile ($HOME).
    let canaries = vec![token1, token2];
    let mut found = Vec::new();
    files_containing(&proj, &canaries, &mut found);
    files_containing(&profile, &canaries, &mut found);
    assert!(found.is_empty(), "credentials written to {found:?}");
    eprintln!("C15-10 (gcp): searched {} and {} for 2 token canaries: none found", proj.display(), profile.display());
}

async fn wait_status(run: &impl Fn(&[&str]) -> Value, done: impl Fn(&Value) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let s = run(&["infra", "sandbox", "status", "--cloud", "--env", "sandbox", "--json"]);
        if done(&s["sandbox"]) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out: {s}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// The shop-full backend of `infra_link_cli.rs` (workload `api` binds `files`, `orders`,
/// `sessions` and `avatars`).
const SHOP_FULL_BACKEND: &str = include_str!("support/shop_full_backend.acore");

/// shop-full (infrastructure, without its SQL database: a hosted sandbox serves cloud resources
/// only), its backend and an empty database project; the infrastructure folder is linked to
/// `slug` in a signed-in profile. Returns (temp dir, profile, infrastructure folder).
fn hosted_shop(slug: &str, token: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../acore/tests/fixtures/infrastructure/imports/valid/shop-full");
    let (profile, infra, backend, database) = (root.join("profile"), root.join("infra"), root.join("backend"), root.join("database"));
    for d in [&profile, &infra, &backend, &database] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::copy(fixture.join("AxiomDeps.toml"), infra.join("AxiomDeps.toml")).unwrap();
    let source: String = std::fs::read_to_string(fixture.join("main.acore")).unwrap().lines().filter(|l| !l.contains("sqlDatabase")).map(|l| format!("{l}\n")).collect();
    std::fs::write(infra.join("main.acore"), source).unwrap();
    std::fs::write(
        backend.join("AxiomDeps.toml"),
        "type = \"backend\"\ntargets = [\"server\"]\n\n[packages.infra]\nartifact = \"../infra/.axiom/contracts/infra.axiom\"\nname = \"shop.infra\"\nkind = \"infrastructure\"\nversion = \"1.0.0\"\n",
    )
    .unwrap();
    std::fs::write(backend.join("main.acore"), SHOP_FULL_BACKEND).unwrap();
    std::fs::write(database.join("AxiomDeps.toml"), "type = \"database\"\ntargets = [\"server\"]\n").unwrap();
    let mut projects = serde_json::Map::new();
    projects.insert(infra.to_string_lossy().into_owned(), json!(slug));
    let auth = json!({"access_token": token, "refresh_token": "laxiom-refresh-unused", "projects": projects});
    std::fs::write(profile.join("auth.json"), auth.to_string()).unwrap();
    (dir, profile, infra)
}

/// F5 against laxiom: `axiom infra link --target hosted` asks the control plane for the
/// environment's live hosted sandbox. Without one the bindings are `AIN372`; while one is live
/// the link succeeds and `deployment.json` names its gateway host, attested as the workload;
/// after `down` the refusal is back.
#[tokio::test(flavor = "multi_thread")]
async fn hosted_link_follows_the_live_sandbox_against_laxiom() {
    let Some(lx) = laxiom() else {
        eprintln!("skipped: set AXIOM_TEST_LAXIOM_ENV and AXIOM_TEST_LOCALPROV_GATEWAY_BIN (scratch/HSB-CLI/laxiom-up.sh)");
        return;
    };
    let (_d, profile, infra) = hosted_shop(&lx.project, &lx.token);
    let run = |args: &[&str]| {
        let out = axiom(&lx.url, &profile, &infra, args);
        let v = json_of(args, &out);
        assert!(out.status.success(), "{args:?}: {v}\nstderr: {}", String::from_utf8_lossy(&out.stderr));
        v
    };
    let link = &["infra", "link", "--env", "sandbox", "--target", "hosted", "--json"];
    let refused = |label: &str| {
        let out = axiom(&lx.url, &profile, &infra, link);
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!out.status.success(), "{label}: the hosted link succeeded without a live sandbox\n{err}");
        assert!(err.contains("AIN372") && err.contains("sandbox up --cloud"), "{label}: {err}");
        assert!(!err.contains("could not ask Axiom Cloud"), "{label}: Cloud was asked: {err}");
    };
    let st = run(&["infra", "sandbox", "status", "--cloud", "--env", "sandbox", "--json"]);
    if !st["sandbox"].is_null() && st["sandbox"]["status"] != "deleted" {
        run(&["infra", "sandbox", "down", "--cloud", "--env", "sandbox", "--yes", "--json"]);
        wait_status(&run, |s| s.is_null() || s["status"] == "deleted").await;
    }
    refused("before up");

    let up = run(&["infra", "sandbox", "up", "--cloud", "--env", "sandbox", "--json"]);
    assert_eq!(up["sandbox"]["status"], "ready", "{up}");
    let endpoint = up["sandbox"]["endpoint"].as_str().unwrap().to_owned();
    let host = url::Url::parse(&endpoint).unwrap().host_str().unwrap().to_owned();
    let linked = run(link);
    let l = &linked["links"][0];
    assert_eq!(l["workload"], "workload.api", "{linked}");
    assert_eq!(l["egressHosts"], json!([{"host": host, "kind": "infraSandbox", "workload": "api"}]), "{linked}");
    let dir = PathBuf::from(l["directory"].as_str().unwrap());
    let deployment: Value = serde_json::from_slice(&std::fs::read(dir.join("deployment.json")).unwrap()).unwrap();
    assert_eq!(deployment["egressHosts"], l["egressHosts"], "{deployment}");
    eprintln!("F5: hosted link through {host}: {}", l["egressHosts"]);

    run(&["infra", "sandbox", "down", "--cloud", "--env", "sandbox", "--yes", "--json"]);
    wait_status(&run, |s| s.is_null() || s["status"] == "deleted").await;
    let deadline = Instant::now() + Duration::from_secs(15);
    while !gateway_groups(&lx.gateway_bin).is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    refused("after down");
}
