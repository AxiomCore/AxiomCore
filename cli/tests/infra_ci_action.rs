//! IF14 CIACTION (C14-13): the composite action in `actions/infra/`.
//!
//! * `action_structure_snapshot` checks the DC14-14 rules on `action.yml`
//!   (no `${{ }}` in a `run:` script, a pinned CLI version, no
//!   `pull_request_target`, every `uses:` pinned to a commit, the comment
//!   token only on the comment step) and compares a structural snapshot
//!   with `tests/fixtures/infra-ci/action.snapshot` (`UPDATE_SNAPSHOTS=1`
//!   rewrites it).
//! * `examples_follow_the_contract` checks the example workflows
//!   (DC14-17 permissions, DC14-19 concurrency, `persist-credentials:
//!   false`).
//! * `action_runs_every_event_fixture` executes the action's steps with a
//!   small composite runner (expressions from the event fixture, `if:`
//!   with `always()`, `GITHUB_OUTPUT`, `GITHUB_PATH`; `uses:` steps are
//!   recorded, not run). The CLI is a recording shim around the real
//!   binary: `ci run` runs as `--dry-run`, `ci comment` runs for real
//!   against a loopback GitHub. It checks, per event, which variables the
//!   engine saw (never `GITHUB_TOKEN`; no OIDC for forks) and that one
//!   comment is created and then updated. No GitHub network, no `act`, no
//!   Docker.

use serde_json::{json, Value};
use serde_yaml::Value as Yaml;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

const TOKEN: &str = "ghs_faketokenfaketokenfaketoken0001";

fn action_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../actions/infra")
}

fn events() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/github-events")
}

fn load(path: &Path) -> (String, Yaml) {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let doc: Yaml = serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    (text, doc)
}

fn s(v: &Yaml) -> String {
    match v {
        Yaml::String(x) => x.clone(),
        Yaml::Bool(b) => b.to_string(),
        Yaml::Number(n) => n.to_string(),
        Yaml::Null => String::new(),
        other => panic!("not a scalar: {other:?}"),
    }
}

fn map_keys(v: &Yaml) -> Vec<String> {
    v.as_mapping().map(|m| m.keys().map(s).collect()).unwrap_or_default()
}

fn steps(doc: &Yaml) -> &Vec<Yaml> {
    doc["runs"]["steps"].as_sequence().expect("runs.steps")
}

/// `owner/repo[/path]@<40 hex>`.
fn pinned(uses: &str) -> bool {
    let Some((name, rev)) = uses.split_once('@') else { return false };
    name.split('/').count() >= 2 && rev.len() == 40 && rev.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn exact_version(v: &str) -> bool {
    let parts: Vec<&str> = v.split('.').collect();
    parts.len() == 3 && parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

/// The `axiom` invocations in a script, in order (`"$bin/axiom" --version`
/// excluded): the line's arguments, with `"${args[@]}"` expanded from the
/// script's `args=(...)` line.
fn axiom_calls(script: &str) -> Vec<String> {
    let args = script.lines().map(str::trim).find_map(|l| l.strip_prefix("args=(").and_then(|r| r.split_once(')')).map(|(a, _)| a.to_owned()));
    script
        .lines()
        .map(str::trim)
        .filter_map(|l| l.strip_prefix("axiom "))
        .map(|rest| {
            if rest.trim() == "\"${args[@]}\"" {
                args.clone().expect("axiom \"${args[@]}\" without an args=( line")
            } else {
                rest.to_owned()
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// C14-13: structure

#[test]
fn action_structure_snapshot() {
    let (text, doc) = load(&action_dir().join("action.yml"));
    assert_eq!(s(&doc["runs"]["using"]), "composite");
    assert!(!text.contains("pull_request_target"), "the action never names pull_request_target");
    assert!(!text.contains("secrets."), "the action reads no secret");

    // A pinned CLI: an exact release, the same as this CLI crate.
    let version = s(&doc["inputs"]["version"]["default"]);
    assert!(exact_version(&version), "version default `{version}` is not x.y.z");
    assert_eq!(version, env!("CARGO_PKG_VERSION"), "the action pins this CLI's version");

    let mut calls = Vec::new();
    let mut token_steps = Vec::new();
    for (i, st) in steps(&doc).iter().enumerate() {
        let name = s(&st["name"]);
        if let Some(run) = st["run"].as_str() {
            assert!(!run.contains("${{"), "step {i} `{name}`: `${{{{ }}}}` inside run:");
            assert_eq!(s(&st["shell"]), "bash", "step {i} `{name}`: shell");
            for c in axiom_calls(run) {
                calls.push((i, c));
            }
        }
        if let Some(uses) = st["uses"].as_str() {
            assert!(pinned(uses), "step {i} `{name}`: `{uses}` is not pinned to a commit");
        }
        let env = &st["env"];
        if !env.is_null() {
            let tok = s(&env["GITHUB_TOKEN"]);
            if !tok.is_empty() {
                token_steps.push((i, tok));
            }
        }
    }
    // Exactly `ci run`, then `ci comment`.
    let kinds: Vec<String> = calls.iter().map(|(_, c)| c.split_whitespace().take(3).collect::<Vec<_>>().join(" ")).collect();
    assert_eq!(kinds, ["infra ci run", "infra ci comment"], "{calls:?}");
    let (run_step, comment_step) = (calls[0].0, calls[1].0);
    // GITHUB_TOKEN: blanked and unset for `ci run`; only the comment step gets it.
    let run = &steps(&doc)[run_step];
    assert_eq!(s(&run["env"]["GITHUB_TOKEN"]), "", "ci run's step blanks GITHUB_TOKEN");
    assert!(run["run"].as_str().unwrap().contains("unset GITHUB_TOKEN"), "ci run's step unsets GITHUB_TOKEN");
    assert_eq!(token_steps, [(comment_step, "${{ inputs.github-token }}".to_owned())]);
    assert_eq!(text.matches("inputs.github-token").count(), 1, "the comment token is referenced once");
    // Fork safety: the run step drops the OIDC request variables for forks.
    let script = run["run"].as_str().unwrap();
    assert!(script.contains("unset ACTIONS_ID_TOKEN_REQUEST_URL ACTIONS_ID_TOKEN_REQUEST_TOKEN"), "{script}");

    // The structural snapshot.
    let mut snap = String::new();
    snap += &format!("name: {}\nusing: {}\n", s(&doc["name"]), s(&doc["runs"]["using"]));
    for (k, v) in doc["inputs"].as_mapping().unwrap() {
        snap += &format!("input {} required={} default={:?}\n", s(k), s(&v["required"]), s(&v["default"]));
    }
    for (k, v) in doc["outputs"].as_mapping().unwrap() {
        snap += &format!("output {} = {}\n", s(k), s(&v["value"]));
    }
    for (i, st) in steps(&doc).iter().enumerate() {
        snap += &format!("step {i} {:?}", s(&st["name"]));
        for key in ["id", "if", "shell", "working-directory", "uses"] {
            if !st[key].is_null() {
                snap += &format!(" {key}={:?}", s(&st[key]));
            }
        }
        snap += "\n";
        for (k, v) in st["env"].as_mapping().into_iter().flatten() {
            snap += &format!("  env {}={:?}\n", s(k), s(v));
        }
        for (k, v) in st["with"].as_mapping().into_iter().flatten() {
            snap += &format!("  with {}={:?}\n", s(k), s(v));
        }
        if let Some(run) = st["run"].as_str() {
            for c in axiom_calls(run) {
                snap += &format!("  axiom {c}\n");
            }
        }
    }
    let golden = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/infra-ci/action.snapshot");
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        std::fs::write(&golden, &snap).unwrap();
    }
    let want = std::fs::read_to_string(&golden).unwrap_or_else(|e| panic!("{}: {e} (run with UPDATE_SNAPSHOTS=1)", golden.display()));
    assert_eq!(snap, want, "action.yml changed shape: review it and run with UPDATE_SNAPSHOTS=1");
}

#[test]
fn examples_follow_the_contract() {
    let dir = action_dir().join("examples");
    let readme = std::fs::read_to_string(action_dir().join("README.md")).expect("README.md");
    assert!(readme.contains("id-token: write") && readme.contains("pull-requests: write") && readme.contains("issues: write"), "README names the permissions");
    for (file, events, perms) in [
        ("preview.yml", vec!["pull_request"], vec![("contents", "read"), ("id-token", "write"), ("issues", "write"), ("pull-requests", "write")]),
        ("sweep.yml", vec!["schedule"], vec![("contents", "read"), ("id-token", "write")]),
    ] {
        let (text, doc) = load(&dir.join(file));
        assert!(!text.contains("pull_request_target"), "{file}");
        assert!(!text.contains("secrets."), "{file}: no secret (OIDC only)");
        assert_eq!(map_keys(&doc["on"]), events, "{file}: triggers");
        let got: BTreeMap<String, String> = doc["permissions"].as_mapping().unwrap().iter().map(|(k, v)| (s(k), s(v))).collect();
        let want: BTreeMap<String, String> = perms.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        assert_eq!(got, want, "{file}: permissions");
        assert_eq!(s(&doc["concurrency"]["cancel-in-progress"]), "false", "{file}: DC14-19 never cancels a running apply");
        let mut used_action = false;
        for (job, j) in doc["jobs"].as_mapping().unwrap() {
            for st in j["steps"].as_sequence().unwrap() {
                if let Some(run) = st["run"].as_str() {
                    assert!(!run.contains("${{"), "{file}/{}: ${{{{ }}}} in run:", s(job));
                }
                let Some(uses) = st["uses"].as_str() else { continue };
                assert!(pinned(uses), "{file}: `{uses}` not pinned");
                if uses.starts_with("actions/checkout@") {
                    assert_eq!(s(&st["with"]["persist-credentials"]), "false", "{file}: the checkout keeps no token");
                }
                if uses.starts_with("AxiomCore/AxiomCore/actions/infra@") {
                    used_action = true;
                    assert_eq!(s(&st["with"]["environment"]), "preview", "{file}");
                }
            }
        }
        assert!(used_action, "{file} uses the action");
    }
    let (_, preview) = load(&dir.join("preview.yml"));
    let types: Vec<String> = preview["on"]["pull_request"]["types"].as_sequence().unwrap().iter().map(s).collect();
    assert_eq!(types, ["opened", "reopened", "synchronize", "closed"]);
    assert_eq!(s(&preview["concurrency"]["group"]), "axiom-infra-${{ github.event.pull_request.number }}");
}

// ---------------------------------------------------------------------------
// A small composite-action runner

struct Ctx {
    inputs: BTreeMap<String, String>,
    github: Value,
    runner_temp: PathBuf,
    outputs: BTreeMap<String, BTreeMap<String, String>>,
}

impl Ctx {
    fn lookup(&self, path: &str) -> String {
        let path = path.trim();
        let (head, rest) = path.split_once('.').unwrap_or((path, ""));
        match head {
            "inputs" => self.inputs.get(rest).cloned().unwrap_or_else(|| panic!("unknown input `{rest}`")),
            "runner" if rest == "temp" => self.runner_temp.display().to_string(),
            "steps" => {
                let mut p = rest.splitn(3, '.');
                let (id, _, key) = (p.next().unwrap(), p.next().unwrap(), p.next().unwrap());
                self.outputs.get(id).and_then(|o| o.get(key)).cloned().unwrap_or_default()
            }
            "github" => {
                let mut v = &self.github;
                for seg in rest.split('.') {
                    v = &v[seg];
                }
                match v {
                    Value::String(x) => x.clone(),
                    Value::Null => String::new(),
                    other => other.to_string(),
                }
            }
            other => panic!("unsupported expression context `{other}` in `{path}`"),
        }
    }

    fn subst(&self, text: &str) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(i) = rest.find("${{") {
            out += &rest[..i];
            let j = rest[i..].find("}}").expect("unclosed ${{") + i;
            out += &self.lookup(&rest[i + 3..j]);
            rest = &rest[j + 2..];
        }
        out + rest
    }

    /// `if:` with `always()`, `success()` and `a == 'b'` terms joined by `&&`.
    fn cond(&self, expr: &str, failed: bool) -> bool {
        let expr = expr.trim().trim_start_matches("${{").trim_end_matches("}}").trim();
        if expr.is_empty() {
            return !failed;
        }
        let (mut status, mut ok) = (false, true);
        for term in expr.split("&&").map(str::trim) {
            match term {
                "always()" => status = true,
                "success()" => {
                    status = true;
                    ok &= !failed;
                }
                t => {
                    let (l, r) = t.split_once("==").unwrap_or_else(|| panic!("unsupported if term `{t}`"));
                    ok &= self.lookup(l) == r.trim().trim_matches('\'');
                }
            }
        }
        ok && (status || !failed)
    }
}

#[derive(Debug, Default)]
struct JobResult {
    failed: bool,
    /// Steps that ran: (name, exit code or "uses").
    ran: Vec<(String, String)>,
    /// `uses:` steps that would run, with their evaluated `with:`.
    uses: Vec<(String, BTreeMap<String, String>)>,
    outputs: BTreeMap<String, String>,
    summary: String,
    log: String,
}

/// Run `action.yml` for one event, as a job whose own environment is
/// `job_env` (including variables a careless workflow might export).
fn run_action(workspace: &Path, temp: &Path, event_name: &str, event: &Path, with: &[(&str, &str)], job_env: &[(&str, &str)]) -> JobResult {
    let (_, doc) = load(&action_dir().join("action.yml"));
    let payload: Value = serde_json::from_slice(&std::fs::read(event).unwrap()).unwrap();
    let mut ctx = Ctx {
        inputs: BTreeMap::new(),
        github: json!({"event_name": event_name, "event": payload, "token": TOKEN, "repository": "acme/shop", "run_id": "1"}),
        runner_temp: temp.to_owned(),
        outputs: BTreeMap::new(),
    };
    for (k, v) in doc["inputs"].as_mapping().unwrap() {
        let d = ctx.subst(&s(&v["default"]));
        ctx.inputs.insert(s(k), d);
    }
    for (k, v) in with {
        assert!(ctx.inputs.contains_key(*k), "unknown input `{k}`");
        ctx.inputs.insert((*k).to_owned(), (*v).to_owned());
    }
    let path_file = temp.join("github_path");
    let summary_file = temp.join("step_summary.md");
    std::fs::write(&path_file, "").unwrap();
    std::fs::write(&summary_file, "").unwrap();
    let home = temp.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut res = JobResult::default();
    for (i, st) in steps(&doc).iter().enumerate() {
        let name = s(&st["name"]);
        if !ctx.cond(&s(&st["if"]), res.failed) {
            continue;
        }
        if let Some(uses) = st["uses"].as_str() {
            let w = st["with"].as_mapping().into_iter().flatten().map(|(k, v)| (s(k), ctx.subst(&s(v)))).collect();
            res.uses.push((uses.to_owned(), w));
            res.ran.push((name, "uses".into()));
            continue;
        }
        let script = temp.join(format!("step{i}.sh"));
        std::fs::write(&script, st["run"].as_str().unwrap()).unwrap();
        let out_file = temp.join(format!("output{i}"));
        std::fs::write(&out_file, "").unwrap();
        let extra: Vec<String> = std::fs::read_to_string(&path_file).unwrap().lines().filter(|l| !l.is_empty()).map(str::to_owned).collect();
        let mut path = extra.into_iter().rev().collect::<Vec<_>>();
        path.push(std::env::var("PATH").unwrap_or_default());
        let wd = workspace.join(ctx.subst(&s(&st["working-directory"])));
        let mut c = Command::new("bash");
        c.args(["--noprofile", "--norc", "-eo", "pipefail"]).arg(&script).current_dir(&wd).env_clear();
        c.env("PATH", path.join(":")).env("HOME", &home).env("TMPDIR", temp).env("NO_COLOR", "1");
        c.env("RUNNER_TEMP", temp).env("GITHUB_EVENT_PATH", event).env("GITHUB_EVENT_NAME", event_name);
        c.env("GITHUB_REPOSITORY", "acme/shop").env("GITHUB_WORKSPACE", workspace).env("CI", "true").env("GITHUB_ACTIONS", "true");
        c.env("GITHUB_OUTPUT", &out_file).env("GITHUB_PATH", &path_file).env("GITHUB_STEP_SUMMARY", &summary_file);
        for (k, v) in job_env {
            c.env(k, v);
        }
        for (k, v) in st["env"].as_mapping().into_iter().flatten() {
            c.env(s(k), ctx.subst(&s(v)));
        }
        let o = c.output().unwrap();
        res.log += &format!("--- step {i} {name}: {:?}\n{}{}", o.status.code(), String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        res.ran.push((name, o.status.code().map(|c| c.to_string()).unwrap_or_default()));
        if !o.status.success() {
            res.failed = true;
        }
        if let Some(id) = st["id"].as_str() {
            let outs = std::fs::read_to_string(&out_file).unwrap().lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_owned(), v.to_owned())).collect();
            ctx.outputs.insert(id.to_owned(), outs);
        }
    }
    for (k, v) in doc["outputs"].as_mapping().unwrap() {
        res.outputs.insert(s(k), ctx.subst(&s(&v["value"])));
    }
    res.summary = std::fs::read_to_string(&summary_file).unwrap();
    res
}

/// The recording CLI shim: logs each call's arguments and the names of the
/// variables it saw, runs `ci run` as a dry run of the real binary (and
/// writes a marker comment when a step was decided), and passes everything
/// else to the real binary.
fn shim(dir: &Path) -> PathBuf {
    let path = dir.join("axiom-shim");
    let script = format!(
        r#"#!/bin/bash
REAL={real:?}
LOG="$RUNNER_TEMP/shim.log"
{{ printf '%s ' "$@"; printf '\t'; compgen -e | tr '\n' ' '; printf '\n'; }} >> "$LOG"
if [ "$1 $2 $3" = "infra ci run" ]; then
  shift 3
  out=""
  prev=""
  for a in "$@"; do
    if [ "$prev" = "--comment-out" ]; then out="$a"; fi
    prev="$a"
  done
  "$REAL" infra --json ci run "$@" --dry-run > "$RUNNER_TEMP/shim-run.json"
  rc=$?
  if [ $rc -eq 0 ] && ! grep -Eq '"step": ?"skip"' "$RUNNER_TEMP/shim-run.json" && [ -n "$out" ]; then
    printf '<!-- axiom-infra:shop.infra:preview -->\n### Infrastructure\n%s\n' "$GITHUB_EVENT_NAME" > "$out"
  fi
  exit $rc
fi
exec "$REAL" "$@"
"#,
        real = env!("CARGO_BIN_EXE_axiom-cli")
    );
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

#[derive(Default)]
struct Store {
    comments: Vec<(u64, String)>,
    log: Vec<String>,
}

/// A loopback GitHub issue-comments API: GET (one page), POST, PATCH.
fn fake_github() -> (String, Arc<Mutex<Store>>) {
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
                auth |= l.trim() == format!("authorization: bearer {TOKEN}");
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

const SOURCE: &str = "project(id: \"shop.infra\", version: \"1.0.0\")\nprovider cloud(kind: ProviderKind.aws, default: true)\n\
    bucket uploads()\nenvironment staging(mode: EnvironmentMode.emulated)\n\
    environment preview(mode: EnvironmentMode.emulated, instances: template(maxAge: 7d, max: 3))\n";

/// The calls the shim logged: (arguments, variable names seen).
fn shim_calls(temp: &Path) -> Vec<(String, Vec<String>)> {
    std::fs::read_to_string(temp.join("shim.log"))
        .unwrap_or_default()
        .lines()
        .map(|l| {
            let (a, e) = l.split_once('\t').unwrap_or((l, ""));
            (a.trim().to_owned(), e.split_whitespace().map(str::to_owned).collect())
        })
        .collect()
}

/// C14-13 against the event fixtures: the action's own wiring, per event.
#[test]
fn action_runs_every_event_fixture() {
    let (api, store) = fake_github();
    let ws = tempfile::tempdir().unwrap();
    let project = ws.path().join("infra");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
    std::fs::write(project.join("main.acore"), SOURCE).unwrap();
    let tools = tempfile::tempdir().unwrap();
    let cli = shim(tools.path());
    let cli = cli.to_str().unwrap();
    // A careless workflow exports the token at job level; the job also has
    // an OIDC request endpoint (id-token: write).
    let job_env = [
        ("GITHUB_TOKEN", "ghs_joblevelleakjoblevelleak0002"),
        ("GH_TOKEN", "ghs_joblevelleakjoblevelleak0002"),
        ("ACTIONS_ID_TOKEN_REQUEST_URL", "http://127.0.0.1:9/oidc"),
        ("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "fake-oidc-request"),
        ("GITHUB_API_URL", api.as_str()),
        ("AXIOM_TELEMETRY", "0"),
        ("AXIOM_NO_UPDATE_CHECK", "1"),
    ];
    let with = [("environment", "preview"), ("push-environment", "staging"), ("working-directory", "infra"), ("cli-path", cli)];
    // (fixture, event name, step, comment call, OIDC visible to ci run)
    let cases = [
        ("opened.json", "pull_request", "apply", Some("POST"), true),
        ("synchronize.json", "pull_request", "apply", Some("PATCH"), true),
        ("closed-merged.json", "pull_request", "destroy", Some("PATCH"), true),
        ("closed-unmerged.json", "pull_request", "destroy", Some("PATCH"), true),
        ("fork.json", "pull_request", "plan", None, false),
        ("pull_request_target.json", "pull_request_target", "refused", None, false),
        ("schedule.json", "schedule", "sweep", None, true),
        ("workflow_dispatch.json", "workflow_dispatch", "plan", None, true),
        ("push-default.json", "push", "plan", None, true),
    ];
    let mut report = Vec::new();
    for (file, name, step, comment, oidc) in cases {
        let temp = tempfile::tempdir().unwrap();
        let before = store.lock().unwrap().log.len();
        let r = run_action(ws.path(), temp.path(), name, &events().join(file), &with, &job_env);
        let ctx = format!("{file}: {r:?}");
        // The engine run.
        let decided: Value = serde_json::from_slice(&std::fs::read(temp.path().join("shim-run.json")).unwrap()).unwrap();
        if step == "refused" {
            assert!(r.failed, "{ctx}");
            assert_eq!(decided["error"]["code"], "AXINFRA_CI_EVENT_REFUSED", "{ctx}");
        } else {
            assert!(!r.failed, "{ctx}");
            assert_eq!(decided["step"], step, "{ctx}\n{decided}");
            assert_eq!(decided["runKind"], "ci", "{ctx}");
            assert_eq!(decided["oidc"], if oidc { "allowed" } else { "withheld" }, "{ctx}");
        }
        let calls = shim_calls(temp.path());
        let kinds: Vec<&str> = calls.iter().map(|(a, _)| a.as_str()).collect();
        assert_eq!(kinds[0], "--version", "{ctx}");
        let runs: Vec<&(String, Vec<String>)> = calls.iter().filter(|(a, _)| a.starts_with("infra ci run")).collect();
        assert_eq!(runs.len(), 1, "{ctx}");
        let (args, seen) = runs[0];
        for must in [format!("--event-name {name}"), "--env preview".into(), "--push-env staging".into(), "--work-dir".into(), "--comment-out".into()] {
            assert!(args.contains(&must), "{ctx}: `{must}` missing from `{args}`");
        }
        // DC14-17: the comment token never reaches the engine.
        for leak in ["GITHUB_TOKEN", "GH_TOKEN"] {
            assert!(!seen.iter().any(|v| v == leak), "{file}: ci run saw {leak}");
        }
        // Forks (and pull_request_target) get no cloud identity.
        for v in ["ACTIONS_ID_TOKEN_REQUEST_URL", "ACTIONS_ID_TOKEN_REQUEST_TOKEN"] {
            assert_eq!(seen.iter().any(|x| x == v), oidc, "{file}: {v} visible to ci run");
        }
        // The comment: posted only for same-repository pull requests.
        let comment_calls: Vec<&(String, Vec<String>)> = calls.iter().filter(|(a, _)| a.starts_with("infra ci comment")).collect();
        let gh: Vec<String> = store.lock().unwrap().log[before..].to_vec();
        match comment {
            Some(method) => {
                assert_eq!(comment_calls.len(), 1, "{ctx}");
                assert!(comment_calls[0].0.contains("--repo acme/shop --pr 7 --body"), "{ctx}");
                assert!(comment_calls[0].1.iter().any(|v| v == "GITHUB_TOKEN"), "{ctx}");
                assert!(gh.iter().any(|l| l.starts_with(method)), "{file}: {gh:?}");
                assert!(r.ran.iter().all(|(_, code)| code == "0" || code == "uses"), "{ctx}");
            }
            None => {
                assert!(comment_calls.is_empty(), "{ctx}");
                assert!(gh.is_empty(), "{file}: {gh:?}");
            }
        }
        // The comment always lands in the job summary when a step ran.
        assert_eq!(r.summary.contains("<!-- axiom-infra:shop.infra:preview -->"), step != "refused", "{ctx}");
        // The artifact upload: always, from the work folder.
        let work = temp.path().join("axiom-infra-ci");
        assert_eq!(r.uses.len(), 1, "{ctx}");
        assert!(r.uses[0].0.starts_with("actions/upload-artifact@"), "{ctx}");
        assert_eq!(r.uses[0].1["path"], work.display().to_string(), "{ctx}");
        assert_eq!(r.outputs["summary"], work.join("summary.json").display().to_string(), "{ctx}");
        assert_eq!(r.outputs["comment"], work.join("comment.md").display().to_string(), "{ctx}");
        // Nothing echoes a token.
        assert!(!r.log.contains("ghs_"), "{ctx}");
        report.push(format!("{file}: {step}, comment {comment:?}, oidc {oidc}"));
    }
    let s = store.lock().unwrap();
    assert_eq!(s.comments.len(), 1, "one comment per marker: {:?}", s.log);
    assert!(s.comments[0].1.ends_with("pull_request\n"));
    assert!(s.log.iter().all(|l| !l.contains("api.github.com")));
    eprintln!("{}", report.join("\n"));
}

/// Inputs that would weaken the pin are refused before anything runs.
#[test]
fn action_refuses_an_unpinned_version() {
    let ws = tempfile::tempdir().unwrap();
    let tools = tempfile::tempdir().unwrap();
    let cli = shim(tools.path());
    for bad in ["latest", "0.160", "v0.160.0", "0.160.0; echo pwned"] {
        let temp = tempfile::tempdir().unwrap();
        let r = run_action(ws.path(), temp.path(), "schedule", &events().join("schedule.json"), &[("version", bad), ("cli-path", cli.to_str().unwrap()), ("environment", "preview")], &[]);
        assert!(r.failed, "{bad}: {r:?}");
        assert_eq!(r.ran[0].1, "1", "{bad}: install fails: {r:?}");
        assert!(shim_calls(temp.path()).is_empty(), "{bad}: the CLI never ran");
        assert!(!r.log.contains("pwned\n"), "{bad}");
    }
    // A CLI whose version differs from the pin is refused too.
    let temp = tempfile::tempdir().unwrap();
    let r = run_action(ws.path(), temp.path(), "schedule", &events().join("schedule.json"), &[("version", "9.9.9"), ("cli-path", cli.to_str().unwrap()), ("environment", "preview")], &[]);
    assert!(r.failed && r.log.contains("expected 9.9.9"), "{r:?}");
    assert!(!shim_calls(temp.path()).iter().any(|(a, _)| a.starts_with("infra")), "{r:?}");
}
