//! IF14 CICLI: `axiom infra ci` through the binary (C14-11 decisions and the
//! comment, C14-12 hygiene). Every event fixture in
//! `tests/fixtures/github-events` is decided with `--dry-run` (nothing is
//! read beyond the project, nothing written); `ci comment` runs against a
//! loopback fake of GitHub's issue-comments API. No GitHub network, no cloud.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

const SOURCE: &str = "project(id: \"shop.infra\", version: \"1.0.0\")\nprovider cloud(kind: ProviderKind.aws, default: true)\n\
    bucket uploads()\nenvironment staging(mode: EnvironmentMode.emulated)\n\
    environment preview(mode: EnvironmentMode.emulated, instances: template(maxAge: 7d, max: 3))\n";

fn events() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/github-events")
}

fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
    std::fs::write(dir.path().join("main.acore"), SOURCE).unwrap();
    dir
}

fn axiom(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let home = dir.join(".home");
    std::fs::create_dir_all(&home).unwrap();
    let mut c = Command::new(env!("CARGO_BIN_EXE_axiom-cli"));
    c.current_dir(dir).args(args).env_clear();
    for k in ["PATH", "TMPDIR"] {
        if let Some(v) = std::env::var_os(k) {
            c.env(k, v);
        }
    }
    c.env("HOME", &home).env("NO_COLOR", "1").env("AXIOM_TELEMETRY", "0").env("AXIOM_NO_UPDATE_CHECK", "1").env("CI", "true");
    for (k, v) in env {
        c.env(k, v);
    }
    c.output().unwrap()
}

fn json_of(o: &Output) -> Value {
    serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{e}: {}\n{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
}

fn dry(dir: &Path, file: &str, name: &str) -> Output {
    let ev = events().join(file);
    axiom(
        dir,
        &["infra", "--json", "ci", "run", "--event", ev.to_str().unwrap(), "--event-name", name, "--env", "preview", "--push-env", "staging", "--dry-run"],
        &[("GITHUB_TOKEN", "ghs_faketokenfaketokenfaketoken0001")],
    )
}

/// DC14-15 through the binary: each fixture's step; `pull_request_target`
/// refused (exit 1); nothing written.
#[test]
fn every_fixture_decides_its_step() {
    let p = project();
    for (file, name, step, key) in [
        ("opened.json", "pull_request", "apply", Some("preview~pr-7")),
        ("synchronize.json", "pull_request", "apply", Some("preview~pr-7")),
        ("closed-merged.json", "pull_request", "destroy", Some("preview~pr-7")),
        ("closed-unmerged.json", "pull_request", "destroy", Some("preview~pr-7")),
        ("fork.json", "pull_request", "plan", Some("preview~pr-7")),
        ("schedule.json", "schedule", "sweep", Some("preview")),
        ("workflow_dispatch.json", "workflow_dispatch", "plan", Some("preview~pr-7")),
        ("push-default.json", "push", "plan", Some("staging")),
    ] {
        let o = dry(p.path(), file, name);
        let j = json_of(&o);
        assert!(o.status.success(), "{file}: {j}");
        assert_eq!(j["step"], step, "{file}: {j}");
        assert_eq!(j["key"].as_str(), key, "{file}: {j}");
        assert_eq!(j["runKind"], "ci");
        assert_eq!(j["oidc"], if file == "fork.json" { "withheld" } else { "allowed" }, "{file}");
    }
    let o = dry(p.path(), "pull_request_target.json", "pull_request_target");
    assert_eq!(o.status.code(), Some(1));
    let j = json_of(&o);
    assert_eq!(j["error"]["code"], "AXINFRA_CI_EVENT_REFUSED", "{j}");
    assert!(!p.path().join(".axiom").exists(), "dry runs and refusals write nothing");
    // No event at all.
    let o = axiom(p.path(), &["infra", "--json", "ci", "run", "--env", "preview"], &[]);
    assert_eq!(json_of(&o)["error"]["code"], "AXINFRA_CI_EVENT_INVALID");
}

#[derive(Default)]
struct Store {
    comments: Vec<(u64, String)>,
    log: Vec<String>,
}

/// A loopback GitHub issue-comments API: GET (one page), POST, PATCH.
fn fake_github(token: &'static str) -> (String, Arc<Mutex<Store>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let store = Arc::new(Mutex::new(Store::default()));
    let st = store.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut r = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            let _ = r.read_line(&mut first);
            let (mut len, mut auth) = (0usize, false);
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                let l = line.to_ascii_lowercase();
                if let Some(v) = l.strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
                auth |= l.trim() == format!("authorization: bearer {token}");
            }
            let mut body = vec![0; len];
            let _ = r.read_exact(&mut body);
            let mut parts = first.split_whitespace();
            let (method, target) = (parts.next().unwrap_or("").to_owned(), parts.next().unwrap_or("").to_owned());
            let input: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let (status, reply) = {
                let mut s = st.lock().unwrap();
                s.log.push(format!("{method} {target}"));
                if !auth {
                    (401, json!({"message": "Bad credentials"}))
                } else if method == "GET" {
                    (200, Value::Array(s.comments.iter().map(|(id, b)| json!({"id": id, "body": b})).collect()))
                } else if method == "POST" {
                    let id = 500 + s.comments.len() as u64;
                    s.comments.push((id, input["body"].as_str().unwrap_or("").to_owned()));
                    (201, json!({"id": id}))
                } else {
                    let id: u64 = target.rsplit('/').next().unwrap_or("").parse().unwrap_or(0);
                    if let Some(c) = s.comments.iter_mut().find(|c| c.0 == id) {
                        c.1 = input["body"].as_str().unwrap_or("").to_owned();
                    }
                    (200, json!({"id": id}))
                }
            };
            let text = reply.to_string();
            let _ = stream.write_all(format!("HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}", text.len()).as_bytes());
        }
    });
    (url, store)
}

/// C14-11 (comment): created once, then the same comment updated; the
/// token never appears in output.
#[test]
fn comment_through_the_binary_is_one_per_marker() {
    const TOKEN: &str = "ghs_faketokenfaketokenfaketoken0001";
    let (url, store) = fake_github(TOKEN);
    let p = project();
    let body = p.path().join("comment.md");
    let env = [("GITHUB_API_URL", url.as_str()), ("GITHUB_TOKEN", TOKEN)];
    let args = ["infra", "--json", "ci", "comment", "--repo", "acme/shop", "--pr", "7", "--body", body.to_str().unwrap()];
    std::fs::write(&body, "<!-- axiom-infra:shop.infra:preview -->\n### Infrastructure\nfirst\n").unwrap();
    let o = axiom(p.path(), &args, &env);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(json_of(&o)["action"], "created");
    std::fs::write(&body, "<!-- axiom-infra:shop.infra:preview -->\n### Infrastructure\nsecond\n").unwrap();
    let o = axiom(p.path(), &args, &env);
    assert_eq!(json_of(&o)["action"], "updated");
    let s = store.lock().unwrap();
    assert_eq!(s.comments.len(), 1, "{:?}", s.log);
    assert!(s.comments[0].1.contains("second"));
    drop(s);
    // Without the token: refused, and nothing echoes a token.
    let o = axiom(p.path(), &args, &[("GITHUB_API_URL", url.as_str())]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(json_of(&o)["error"]["code"], "AXINFRA_CI_GITHUB");
    let o = axiom(p.path(), &args, &[("GITHUB_API_URL", url.as_str()), ("GITHUB_TOKEN", "ghs_wrongwrongwrongwrongwrong0002")]);
    let all = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    assert!(all.contains("401") && !all.contains("ghs_"), "{all}");
}
