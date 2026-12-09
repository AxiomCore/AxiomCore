//! IF7 `axiom infra import capture|status|report` on disk (design contract
//! §4, A-T6 / part 60 §2 and §4.4 obligations 1–4).
//!
//! The project is a synthetic infrastructure project whose `tf/` root is
//! the crate's P2 synthetic root (`terraform_data` only, canary
//! `P2-CANARY-not-a-real-secret` as a sensitive variable default). Plan and
//! state JSON come from the crate's OpenTofu 1.13.11 fixtures. The runner
//! (`--plan`, `--state`, `--outputs`) is driven by a fake `tofu` script that
//! logs its arguments and environment *names*; the real binary runs only in
//! the ignored test at the end (`INFRA_TOFU_BIN`).

use serde_json::Value;
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const CANARY: &str = "P2-CANARY-not-a-real-secret";

const MAIN: &str = r#"amends "axiom-terraform:tf"
project(id: "fixture.tfcap", version: "0.1.0")
provider cloud(kind: ProviderKind.aws)
environment dev(mode: EnvironmentMode.emulated)
terraform(evidence: TerraformEvidence.source, vars: ["p2.tfvars"])
"#;

fn tf_fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../acore/crates/axiom-terraform/tests/fixtures")
}

fn fixture_bytes(name: &str) -> Vec<u8> {
    std::fs::read(tf_fixtures().join(name)).unwrap()
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let p = e.path();
        if p.is_dir() {
            copy_dir(&p, &to.join(e.file_name()));
        } else {
            std::fs::copy(&p, to.join(e.file_name())).unwrap();
        }
    }
}

/// Every encoded form the sanitiser hunts (raw, base64 std/url ± padding, hex).
fn canary_forms(s: &str) -> Vec<String> {
    use base64::Engine as _;
    let b = s.as_bytes();
    let std = base64::engine::general_purpose::STANDARD.encode(b);
    let url = base64::engine::general_purpose::URL_SAFE.encode(b);
    vec![
        s.to_string(),
        std.trim_end_matches('=').to_string(),
        url.trim_end_matches('=').to_string(),
        b.iter().map(|c| format!("{c:02x}")).collect(),
    ]
}

/// Contract §4.4: a canary scan of every file the capture wrote.
fn assert_no_canary(dir: &Path) {
    fn walk(d: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else {
                out.push(p);
            }
        }
    }
    let mut files = vec![];
    walk(dir, &mut files);
    for f in files {
        let text = String::from_utf8_lossy(&std::fs::read(&f).unwrap()).to_string();
        for form in canary_forms(CANARY) {
            assert!(!text.contains(&form), "{} holds a canary form", f.display());
        }
    }
}

struct Proj {
    _dir: tempfile::TempDir,
    base: PathBuf,
}

impl Proj {
    fn new() -> Proj {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let infra = base.join("infra");
        std::fs::create_dir_all(&infra).unwrap();
        std::fs::write(infra.join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
        std::fs::write(infra.join("main.acore"), MAIN).unwrap();
        copy_dir(&tf_fixtures().join("synthetic/root"), &infra.join("tf"));
        std::fs::copy(tf_fixtures().join("synthetic/p2.tfvars"), infra.join("p2.tfvars")).unwrap();
        std::fs::create_dir_all(base.join("tmp")).unwrap();
        std::fs::create_dir_all(base.join(".home")).unwrap();
        Proj { _dir: dir, base }
    }
    fn infra(&self) -> PathBuf {
        self.base.join("infra")
    }
    fn evidence(&self) -> PathBuf {
        self.infra().join(".axiom/terraform/tf/evidence.json")
    }
    fn lock(&self) -> PathBuf {
        self.infra().join(".axiom/terraform/evidence.lock.json")
    }
    /// The runner's scratch directory (under the CLI's TMPDIR).
    fn scratch(&self) -> PathBuf {
        self.base.join("tmp/axiom-terraform-capture")
    }
    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let p = self.base.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }
    fn axiom(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_axiom-cli"));
        cmd.current_dir(self.infra())
            .arg("infra")
            .args(args)
            .env("CI", "true")
            .env("HOME", self.base.join(".home"))
            .env("TMPDIR", self.base.join("tmp"))
            .env("NO_COLOR", "1")
            .env("AXIOM_TELEMETRY", "0")
            .env("AXIOM_NO_UPDATE_CHECK", "1")
            .env("AXIOM_CLOUD_URL", "http://invalid.invalid")
            .env_remove("AXIOM_INFRA_ENGINE_DIR");
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }
    fn run_dirs(&self) -> Vec<String> {
        std::fs::read_dir(self.scratch())
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("capture-"))
            .collect()
    }
}

fn text(o: &Output) -> String {
    format!("status: {}\nstdout:\n{}\nstderr:\n{}", o.status, String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

fn json_out(o: &Output) -> Value {
    serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{e}\n{}", text(o)))
}

fn read_json(p: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
}

fn status_json(p: &Proj) -> (Output, Value) {
    let o = p.axiom(&["--json", "import", "status"], &[]);
    let v = json_out(&o);
    (o, v)
}

#[test]
fn from_json_plan_writes_sanitised_evidence_then_lock() {
    let p = Proj::new();
    let plan = p.write("plan.json", &fixture_bytes("opentofu-1.13.11-plan.json"));
    let o = p.axiom(&["--json", "import", "capture", "--from-json", plan.to_str().unwrap(), "--kind", "plan"], &[]);
    assert!(o.status.success(), "{}", text(&o));
    let s = json_out(&o);
    assert_eq!(s["root"], "tf");
    assert_eq!(s["kind"], "plan");
    assert_eq!(s["tool"]["name"], "unidentified");
    assert_eq!(s["canary"], "passed");
    assert!(s["withheld"].as_u64().unwrap() >= 3, "{s}");
    let codes: Vec<&str> = s["findings"].as_array().unwrap().iter().map(|f| f["code"].as_str().unwrap()).collect();
    assert!(codes.contains(&"AIN447") && codes.contains(&"AIN452"), "{codes:?}");
    let ev = read_json(&p.evidence());
    assert_eq!(ev["format"], "axiom-terraform-evidence/v1");
    assert_eq!(ev["captures"][0]["kind"], "plan");
    let lock = read_json(&p.lock());
    assert_eq!(lock["format"], "axiom-terraform-evidence-lock/v1");
    assert_eq!(lock["roots"][0]["varFiles"], serde_json::json!({"undeclared": {}}));
    assert_eq!(lock["roots"][0]["evidence"]["committed"], true);
    // The input file is never copied: .axiom holds the evidence and the lock only.
    let mut written = vec![];
    for e in walk(&p.infra().join(".axiom")) {
        written.push(e.strip_prefix(p.infra()).unwrap().display().to_string());
    }
    written.sort();
    assert_eq!(written, vec![".axiom/terraform/evidence.lock.json", ".axiom/terraform/tf/evidence.json"]);
    assert_no_canary(&p.infra().join(".axiom"));
    let (o, st) = status_json(&p);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(st["roots"][0]["state"], "fresh");
    assert_eq!(st["roots"][0]["flags"], serde_json::json!(["varFilesUnverified"]));
    // The project still checks at T0 with the evidence beside it.
    let o = p.axiom(&["check"], &[]);
    assert!(o.status.success(), "{}", text(&o));
}

fn walk(d: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
        let path = e.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}

#[test]
fn declared_tool_and_var_files_then_state_keeps_the_plan() {
    let p = Proj::new();
    let plan = p.write("plan.json", &fixture_bytes("opentofu-1.13.11-plan.json"));
    let vars = p.infra().join("p2.tfvars");
    let o = p.axiom(
        &["import", "capture", "--from-json", plan.to_str().unwrap(), "--kind", "plan", "--tool", "opentofu", "--tool-version", "1.13.11", "--var-file", vars.to_str().unwrap()],
        &[],
    );
    assert!(o.status.success(), "{}", text(&o));
    let lock = read_json(&p.lock());
    assert_eq!(lock["roots"][0]["varFiles"]["declared"][0]["path"], "p2.tfvars");
    assert_eq!(lock["roots"][0]["captures"][0]["tool"]["identifiedBy"], "declared");
    // A state capture with the same var files keeps the fresh plan capture.
    let mut state: Value = serde_json::from_slice(&fixture_bytes("opentofu-1.13.11-state.json")).unwrap();
    state["lineage"] = "lineage-one".into();
    let sp = p.write("state.json", state.to_string().as_bytes());
    let o = p.axiom(
        &["--json", "import", "capture", "--from-json", sp.to_str().unwrap(), "--kind", "state", "--tool", "opentofu", "--var-file", vars.to_str().unwrap()],
        &[],
    );
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(json_out(&o)["keptCaptures"], serde_json::json!(["plan"]));
    let ev = read_json(&p.evidence());
    let kinds: Vec<&str> = ev["captures"].as_array().unwrap().iter().map(|c| c["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, vec!["plan", "state"]);
    assert_eq!(ev["tier"], "deployed");
    let (o, st) = status_json(&p);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(st["roots"][0]["state"], "fresh");
    assert_eq!(st["roots"][0]["flags"], serde_json::json!([]));
    assert_eq!(st["roots"][0]["captures"].as_array().unwrap().len(), 2);
    // A new lineage is reported (AIN459, warning) and still written.
    state["lineage"] = "lineage-two".into();
    let sp = p.write("state2.json", state.to_string().as_bytes());
    let o = p.axiom(&["--json", "import", "capture", "--from-json", sp.to_str().unwrap(), "--kind", "state", "--var-file", vars.to_str().unwrap()], &[]);
    assert!(o.status.success(), "{}", text(&o));
    let codes: Vec<String> = json_out(&o)["findings"].as_array().unwrap().iter().map(|f| f["code"].as_str().unwrap().to_string()).collect();
    assert!(codes.contains(&"AIN459".to_string()), "{codes:?}");
    assert_no_canary(&p.infra().join(".axiom"));
    // Report: the coverage document of the root.
    let o = p.axiom(&["--json", "import", "report"], &[]);
    assert!(o.status.success(), "{}", text(&o));
    let r = json_out(&o);
    assert_eq!(r["format"], "axiom-terraform-report/v1");
    assert_eq!(r["roots"][0]["root"], "tf");
    assert!(r["roots"][0]["counts"]["resources"].as_u64().unwrap() >= 6);
    let o = p.axiom(&["import", "report"], &[]);
    assert!(o.status.success() && String::from_utf8_lossy(&o.stdout).contains("1 root,"), "{}", text(&o));
}

/// §4.4 obligation 2: a seeded canary in an encoded form, in several
/// positions, aborts with AIN450 and writes nothing; as an instance key, AIN451.
#[test]
fn seeded_canaries_abort_and_write_nothing() {
    use base64::Engine as _;
    let plan: Value = serde_json::from_slice(&fixture_bytes("opentofu-1.13.11-plan.json")).unwrap();
    let b64 = base64::engine::general_purpose::STANDARD.encode(CANARY);
    let b64url = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(CANARY);
    let hex: String = CANARY.bytes().map(|c| format!("{c:02x}")).collect();
    let resource_after = |v: &mut Value, s: &str| {
        for rc in v["resource_changes"].as_array_mut().unwrap() {
            if rc["address"] == "terraform_data.always" {
                rc["change"]["after"]["input"] = s.into();
            }
        }
    };
    // `planned_values` and `before` are dropped by the reduce step, so a
    // seed there never reaches the file; the kept positions are seeded.
    let instance_value = |v: &mut Value, s: &str| {
        for rc in v["resource_changes"].as_array_mut().unwrap() {
            if rc["address"] == "terraform_data.per_service[\"api\"]" {
                rc["change"]["after"]["input"]["name"] = format!("prefix-{s}").into();
            }
        }
    };
    let output = |v: &mut Value, s: &str| {
        v["output_changes"]["always_id"]["after"] = s.into();
        v["output_changes"]["always_id"]["after_unknown"] = false.into();
    };
    let variable = |v: &mut Value, s: &str| {
        v["variables"]["regions"]["value"] = serde_json::json!([s, "us"]);
    };
    type Mutation<'a> = Box<dyn Fn(&mut Value) + 'a>;
    let cases: Vec<(&str, Mutation)> = vec![
        ("resource change, base64", Box::new(|v: &mut Value| resource_after(v, &b64))),
        ("instance value, base64url", Box::new(|v: &mut Value| instance_value(v, &b64url))),
        ("output change, hex", Box::new(|v: &mut Value| output(v, &hex))),
        ("variable value, base64", Box::new(|v: &mut Value| variable(v, &b64))),
    ];
    let p = Proj::new();
    for (name, mutate) in cases {
        let mut v = plan.clone();
        mutate(&mut v);
        let f = p.write("seeded.json", v.to_string().as_bytes());
        let o = p.axiom(&["import", "capture", "--from-json", f.to_str().unwrap(), "--kind", "plan"], &[]);
        assert_eq!(o.status.code(), Some(1), "{name}: {}", text(&o));
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains("AIN450"), "{name}: {}", text(&o));
        for form in canary_forms(CANARY) {
            assert!(!err.contains(&form), "{name}: the message names the path, never the value");
        }
        assert!(!p.infra().join(".axiom").exists(), "{name}: nothing written");
    }
    // A withheld value as an instance key (part 60 case 13).
    let mut v = plan.clone();
    for rc in v["resource_changes"].as_array_mut().unwrap() {
        if rc["address"] == "terraform_data.per_region[\"eu\"]" {
            rc["address"] = format!("terraform_data.per_region[\"{CANARY}\"]").into();
            rc["index"] = CANARY.into();
        }
    }
    let f = p.write("seeded.json", v.to_string().as_bytes());
    let o = p.axiom(&["import", "capture", "--from-json", f.to_str().unwrap(), "--kind", "plan"], &[]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert!(String::from_utf8_lossy(&o.stderr).contains("AIN451"), "{}", text(&o));
    assert!(!p.infra().join(".axiom").exists());
}

#[test]
fn config_drift_is_refused_unless_allowed() {
    let p = Proj::new();
    let main = p.infra().join("tf/main.tf");
    let mut src = std::fs::read_to_string(&main).unwrap();
    src.push_str("\nresource \"terraform_data\" \"added_later\" {\n  input = \"x\"\n}\n");
    std::fs::write(&main, src).unwrap();
    let plan = p.write("plan.json", &fixture_bytes("opentofu-1.13.11-plan.json"));
    let o = p.axiom(&["import", "capture", "--from-json", plan.to_str().unwrap(), "--kind", "plan"], &[]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("AIN457") && err.contains("terraform_data.added_later"), "{}", text(&o));
    assert!(!p.infra().join(".axiom").exists());
    let o = p.axiom(&["import", "capture", "--from-json", plan.to_str().unwrap(), "--kind", "plan", "--allow-config-drift"], &[]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(read_json(&p.lock())["roots"][0]["configCheck"], "overridden");
}

/// §4.4 obligation 3: a crash between the evidence and the lock writes
/// leaves `invalid`, which is never usable.
#[test]
fn crash_between_evidence_and_lock_is_invalid() {
    let p = Proj::new();
    let plan = p.write("plan.json", &fixture_bytes("opentofu-1.13.11-plan.json"));
    let o = p.axiom(&["import", "capture", "--from-json", plan.to_str().unwrap(), "--kind", "plan"], &[]);
    assert!(o.status.success(), "{}", text(&o));
    let lock_before = std::fs::read(p.lock()).unwrap();
    let state = p.write("state.json", &fixture_bytes("opentofu-1.13.11-state.json"));
    let o = p.axiom(
        &["import", "capture", "--from-json", state.to_str().unwrap(), "--kind", "state"],
        &[("AXIOM_TEST_TF_CAPTURE_CRASH_AFTER_EVIDENCE", "1")],
    );
    assert_eq!(o.status.code(), Some(101), "{}", text(&o));
    assert_eq!(std::fs::read(p.lock()).unwrap(), lock_before, "the lock is untouched");
    let (o, st) = status_json(&p);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert_eq!(st["roots"][0]["state"], "invalid");
    assert_eq!(st["usable"], false);
    // Even at `evidence: source`, a tampered file is an error (AIN444).
    let o = p.axiom(&["check"], &[]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert!(String::from_utf8_lossy(&o.stdout).contains("AIN444"), "{}", text(&o));
}

#[test]
fn no_commit_evidence_writes_a_gitignore_entry() {
    let p = Proj::new();
    let plan = p.write("plan.json", &fixture_bytes("opentofu-1.13.11-plan.json"));
    let o = p.axiom(&["import", "capture", "--from-json", plan.to_str().unwrap(), "--kind", "plan", "--no-commit-evidence"], &[]);
    assert!(o.status.success(), "{}", text(&o));
    let gi = std::fs::read_to_string(p.infra().join(".axiom/terraform/tf/.gitignore")).unwrap();
    assert!(gi.lines().any(|l| l == "evidence.json"));
    assert_eq!(read_json(&p.lock())["roots"][0]["evidence"]["committed"], false);
    // On another machine (no evidence file), the state is missing.
    std::fs::remove_file(p.evidence()).unwrap();
    let (o, st) = status_json(&p);
    assert!(o.status.success(), "source tier stays usable: {}", text(&o));
    assert_eq!(st["roots"][0]["state"], "missing");
}

// ---------------------------------------------------------------------------
// The runner, driven by a fake tool

const FAKE_TOFU: &str = r#"#!/bin/sh
if [ -n "$FAKE_LOG" ]; then
  echo "ARGS $*" >> "$FAKE_LOG"
  echo "ENV $(env | cut -d= -f1 | sort | tr '\n' ' ')" >> "$FAKE_LOG"
fi
step="$1"
if [ "$step" = "show" ]; then
  for a in "$@"; do case "$a" in show|-*) ;; *) step=showplan ;; esac; done
fi
if [ "$FAKE_FAIL_AT" = "$step" ]; then echo "SECRET-CHILD-OUTPUT" >&2; exit 3; fi
case "$step" in
  version) echo "OpenTofu v1.13.11"; echo "on darwin_arm64" ;;
  init) ;;
  plan) for a in "$@"; do case "$a" in -out=*) : > "${a#-out=}" ;; esac; done ;;
  showplan) cat "$FAKE_PLAN" ;;
  show) cat "$FAKE_STATE" ;;
  output) cat "$FAKE_OUTPUTS" ;;
  state) echo '{"version":4,"lineage":"fake-lineage","serial":3}' ;;
  *) exit 9 ;;
esac
"#;

struct Fake {
    tool: PathBuf,
    log: PathBuf,
    env: Vec<(String, String)>,
}

fn fake(p: &Proj) -> Fake {
    let tool = p.base.join("fake-tofu");
    std::fs::write(&tool, FAKE_TOFU).unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    let plan = p.write("fake-plan.json", &fixture_bytes("opentofu-1.13.11-plan.json"));
    let state = p.write("fake-state.json", &fixture_bytes("opentofu-1.13.11-state.json"));
    let outputs = p.write(
        "fake-outputs.json",
        format!(r#"{{"always_id":{{"sensitive":false,"type":"string","value":"abc-123"}},"secret_out":{{"sensitive":true,"type":"string","value":"{CANARY}"}}}}"#).as_bytes(),
    );
    let log = p.base.join("fake.log");
    let env = vec![
        ("FAKE_LOG".to_string(), log.display().to_string()),
        ("FAKE_PLAN".to_string(), plan.display().to_string()),
        ("FAKE_STATE".to_string(), state.display().to_string()),
        ("FAKE_OUTPUTS".to_string(), outputs.display().to_string()),
    ];
    Fake { tool, log, env }
}

impl Fake {
    fn args<'a>(&'a self, kind: &'a str, vars: &'a str) -> Vec<&'a str> {
        let mut a = vec!["--json", "import", "capture", kind, "--tool", self.tool.to_str().unwrap(), "--var-file", vars];
        for (k, _) in &self.env {
            a.push("--pass-env");
            a.push(k.as_str());
        }
        a
    }
    fn env(&self) -> Vec<(&str, &str)> {
        self.env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
    }
}

/// The child's environment names seen by the fake tool, minus the shell's own.
fn logged_env(log: &Path) -> BTreeSet<String> {
    let text = std::fs::read_to_string(log).unwrap();
    let mut names = BTreeSet::new();
    for l in text.lines().filter_map(|l| l.strip_prefix("ENV ")) {
        names.extend(l.split_whitespace().filter(|n| !matches!(*n, "PWD" | "OLDPWD" | "SHLVL" | "_")).map(str::to_string));
    }
    names
}

#[test]
fn runner_modes_with_allowlisted_environment_and_no_leftovers() {
    let p = Proj::new();
    let f = fake(&p);
    let vars = p.infra().join("p2.tfvars");
    let vars = vars.to_str().unwrap();
    let mut env = f.env();
    env.push(("AWS_ACCESS_KEY_ID", "AKIAFAKEFAKEFAKE"));
    env.push(("TF_VAR_region", "eu"));
    env.push(("UNLISTED_SECRET", "must-not-pass"));
    let o = p.axiom(&f.args("--plan", vars), &env);
    assert!(o.status.success(), "{}", text(&o));
    let s = json_out(&o);
    assert_eq!(s["tool"], serde_json::json!({"name": "opentofu", "version": "1.13.11", "identifiedBy": "userBinary"}));
    assert_eq!(s["passedEnv"], serde_json::json!(["AWS_ACCESS_KEY_ID", "FAKE_LOG", "FAKE_OUTPUTS", "FAKE_PLAN", "FAKE_STATE", "TF_VAR_region"]));
    let names = logged_env(&f.log);
    let expected: BTreeSet<String> = [
        "PATH", "HOME", "TMPDIR", "TF_DATA_DIR", "TF_PLUGIN_CACHE_DIR", "TF_CLI_CONFIG_FILE", "TF_IN_AUTOMATION", "CHECKPOINT_DISABLE",
        "AWS_ACCESS_KEY_ID", "TF_VAR_region", "FAKE_LOG", "FAKE_PLAN", "FAKE_STATE", "FAKE_OUTPUTS",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(names, expected);
    let log = std::fs::read_to_string(&f.log).unwrap();
    assert!(!log.contains("must-not-pass") && !log.contains("AKIAFAKE"), "values never reach the log");
    let plan_line = log.lines().find(|l| l.starts_with("ARGS plan")).unwrap();
    assert!(plan_line.contains("-lock=false") && plan_line.contains("-var-file="), "{plan_line}");
    assert!(log.lines().find(|l| l.starts_with("ARGS init")).unwrap().contains("-lock=false"));
    assert!(!log.lines().any(|l| l.starts_with("ARGS apply")), "no capture mode applies");
    // State and outputs keep the plan (same var files, fresh source).
    let o = p.axiom(&f.args("--state", vars), &f.env());
    assert!(o.status.success(), "{}", text(&o));
    assert!(std::fs::read_to_string(&f.log).unwrap().lines().any(|l| l == "ARGS show -json -no-color"), "state: show -json without a plan file");
    let o = p.axiom(&f.args("--outputs", vars), &f.env());
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(json_out(&o)["keptCaptures"], serde_json::json!(["plan", "state"]));
    let ev = read_json(&p.evidence());
    let outputs = &ev["captures"][0];
    assert_eq!(outputs["kind"], "outputs");
    // `state pull` gives the lineage and serial only (show -json has neither).
    assert_eq!(ev["captures"][2]["kind"], "state");
    assert_eq!(ev["captures"][2]["lineage"], "fake-lineage");
    assert_eq!(ev["captures"][2]["serial"], "3");
    assert_eq!(outputs["outputs"][1]["value"], serde_json::json!({"withheld": {"reason": "sensitiveOutput"}}));
    let lock = read_json(&p.lock());
    assert_eq!(lock["roots"][0]["captures"].as_array().unwrap().len(), 3);
    assert_eq!(lock["roots"][0]["captures"][0]["tool"]["binarySha256"].as_str().unwrap().len(), 64);
    assert_no_canary(&p.infra().join(".axiom"));
    assert!(p.run_dirs().is_empty(), "run directories left: {:?}", p.run_dirs());
    let (o, st) = status_json(&p);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(st["roots"][0]["state"], "fresh");
    // --no-default-env: only named variables pass.
    std::fs::remove_file(&f.log).unwrap();
    let mut args = f.args("--plan", vars);
    args.push("--no-default-env");
    let o = p.axiom(&args, &env);
    assert!(o.status.success(), "{}", text(&o));
    let names = logged_env(&f.log);
    assert!(!names.contains("AWS_ACCESS_KEY_ID") && !names.contains("TF_VAR_region"), "{names:?}");
}

/// §4.4 obligation 1: after a failure at each step, the run directory is
/// gone, nothing is written, and the child's output is withheld.
#[test]
fn a_failure_at_each_step_leaves_nothing() {
    let p = Proj::new();
    let f = fake(&p);
    let vars = p.infra().join("p2.tfvars");
    for step in ["version", "init", "plan", "showplan"] {
        let mut env = f.env();
        env.push(("FAKE_FAIL_AT", step));
        let mut args = f.args("--plan", vars.to_str().unwrap());
        args.extend(["--pass-env", "FAKE_FAIL_AT"]);
        let o = p.axiom(&args, &env);
        assert_eq!(o.status.code(), Some(1), "{step}: {}", text(&o));
        let all = text(&o);
        assert!(all.contains("output withheld"), "{step}: {all}");
        assert!(!all.contains("SECRET-CHILD-OUTPUT"), "{step}: child output leaked");
        assert!(p.run_dirs().is_empty(), "{step}: run directories left: {:?}", p.run_dirs());
        assert!(!p.infra().join(".axiom").exists(), "{step}: nothing written");
    }
    for (kind, step) in [("--state", "show"), ("--outputs", "output")] {
        let mut env = f.env();
        env.push(("FAKE_FAIL_AT", step));
        let mut args = f.args(kind, vars.to_str().unwrap());
        args.extend(["--pass-env", "FAKE_FAIL_AT"]);
        let o = p.axiom(&args, &env);
        assert_eq!(o.status.code(), Some(1), "{kind}: {}", text(&o));
        assert!(p.run_dirs().is_empty() && !p.infra().join(".axiom").exists());
    }
    // Isolation variables cannot be passed through.
    let mut args = f.args("--plan", vars.to_str().unwrap());
    args.extend(["--pass-env", "TF_CLI_ARGS"]);
    let o = p.axiom(&args, &[("TF_CLI_ARGS", "-auto-approve")]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    // Without --tool and without an installed managed OpenTofu: a clear refusal.
    let o = p.axiom(&["import", "capture", "--plan"], &[]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert!(String::from_utf8_lossy(&o.stderr).contains("managed OpenTofu 1.13.11 is not installed"), "{}", text(&o));
}

#[test]
fn command_line_rules() {
    let p = Proj::new();
    // Exactly one source.
    let o = p.axiom(&["import", "capture"], &[]);
    assert_eq!(o.status.code(), Some(2), "{}", text(&o));
    let o = p.axiom(&["import", "capture", "--plan", "--state"], &[]);
    assert_eq!(o.status.code(), Some(2), "{}", text(&o));
    // --from-json needs --kind.
    let o = p.axiom(&["import", "capture", "--from-json", "x.json"], &[]);
    assert_eq!(o.status.code(), Some(2), "{}", text(&o));
    // Unknown root.
    let plan = p.write("plan.json", &fixture_bytes("opentofu-1.13.11-plan.json"));
    let o = p.axiom(&["import", "capture", "--from-json", plan.to_str().unwrap(), "--kind", "plan", "--root", "nope"], &[]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert!(String::from_utf8_lossy(&o.stderr).contains("no Terraform root `nope`"), "{}", text(&o));
    // A state JSON offered as a plan.
    let state = p.write("state.json", &fixture_bytes("opentofu-1.13.11-state.json"));
    let o = p.axiom(&["import", "capture", "--from-json", state.to_str().unwrap(), "--kind", "plan"], &[]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert!(String::from_utf8_lossy(&o.stderr).contains("AIN445"), "{}", text(&o));
    assert!(!p.infra().join(".axiom").exists());
}

// ---------------------------------------------------------------------------
// Real OpenTofu (ignored; T-ACC runs it)

/// A-T6 with the real binary: plan, state and outputs captures against a
/// local backend at an absolute path (populated once by the test harness,
/// never by the CLI), canary scans, no leftovers, the backend's state
/// unchanged.
///
/// INFRA_TOFU_BIN=/Volumes/ExternalSSD/axiom-infra-dev/engines/opentofu/1.13.11/bin/tofu
#[test]
#[ignore = "runs the OpenTofu binary (INFRA_TOFU_BIN)"]
fn real_opentofu_plan_state_outputs() {
    let tofu = PathBuf::from(std::env::var("INFRA_TOFU_BIN").unwrap_or_else(|_| "/Volumes/ExternalSSD/axiom-infra-dev/engines/opentofu/1.13.11/bin/tofu".into()));
    let p = Proj::new();
    let state_dir = p.base.join("backend-state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let state_file = state_dir.join("terraform.tfstate");
    let main = p.infra().join("tf/main.tf");
    let src = std::fs::read_to_string(&main).unwrap().replace("../state/terraform.tfstate", state_file.to_str().unwrap());
    std::fs::write(&main, src).unwrap();
    // Harness: apply once so the backend has a state (never the CLI).
    let harness = p.base.join("harness");
    std::fs::create_dir_all(&harness).unwrap();
    for args in [vec!["init", "-input=false", "-no-color"], vec!["apply", "-input=false", "-no-color", "-auto-approve", "-var-file=../p2.tfvars"]] {
        let o = Command::new(&tofu)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &harness)
            .env("TF_DATA_DIR", harness.join("data"))
            .env("CHECKPOINT_DISABLE", "1")
            .env("TMPDIR", &harness)
            .current_dir(p.infra().join("tf"))
            .args(&args)
            .output()
            .unwrap();
        assert!(o.status.success(), "harness {args:?}: {}", text(&o));
    }
    std::fs::remove_dir_all(&harness).unwrap();
    // The harness's init wrote the provider lock into the root (part of the sources).
    let digest = || {
        use sha2::Digest as _;
        hex::encode(sha2::Sha256::digest(std::fs::read(&state_file).unwrap()))
    };
    let before = digest();
    let vars = p.infra().join("p2.tfvars");
    let engines = tofu.parent().unwrap().parent().unwrap().parent().unwrap().parent().unwrap().to_path_buf();
    let managed = engines.join("opentofu/1.13.11/bin/tofu") == tofu;
    let tool_args: Vec<&str> = if managed { vec![] } else { vec!["--tool", tofu.to_str().unwrap()] };
    let env: Vec<(&str, &str)> = if managed { vec![("AXIOM_INFRA_ENGINE_DIR", engines.to_str().unwrap())] } else { vec![] };
    for kind in ["--plan", "--state", "--outputs"] {
        let mut args = vec!["--json", "import", "capture", kind, "--var-file", vars.to_str().unwrap()];
        args.extend(&tool_args);
        let o = p.axiom(&args, &env);
        assert!(o.status.success(), "{kind}: {}", text(&o));
        let s = json_out(&o);
        assert_eq!(s["tool"]["name"], "opentofu");
        assert_eq!(s["tool"]["version"], "1.13.11");
        assert_eq!(s["tool"]["identifiedBy"], if managed { "managedEngine" } else { "userBinary" });
        assert!(p.run_dirs().is_empty(), "{kind}: run directories left: {:?}", p.run_dirs());
    }
    assert_eq!(digest(), before, "no capture writes the backend's state");
    let ev = read_json(&p.evidence());
    let kinds: Vec<&str> = ev["captures"].as_array().unwrap().iter().map(|c| c["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, vec!["outputs", "plan", "state"]);
    let st_cap = &ev["captures"][2];
    assert!(st_cap["lineage"].as_str().is_some());
    assert_no_canary(&p.infra().join(".axiom"));
    let (o, st) = status_json(&p);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(st["roots"][0]["state"], "fresh");
    assert!(!p.infra().join("tf/.terraform").exists(), "the runner never writes the root");
}
