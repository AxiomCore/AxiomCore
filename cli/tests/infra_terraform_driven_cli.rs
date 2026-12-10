//! IF16 driven Terraform roots through the CLI (`axiom infra plan | apply`
//! with `terraform(ownership: TerraformOwnership.driven)`), real OpenTofu
//! 1.13.11 from the managed engine directory, no cloud credentials.
//!
//! * C16-2: live-mode markers without a cloud: a `terraform_data` root on a
//!   loopback PostgreSQL 17 `pg` backend, a live environment with no Axiom
//!   resource. `drivenPending → driven`, a direct `tofu apply` is `AIN482`
//!   until `--accept-foreign-apply`; `local` backend `AIN493`, no lock file
//!   `AIN409`, `required_version = "> 9"` `AIN483`, a `local-exec`
//!   `AIN484` (allowed by `--allow-provisioners` in staging, never in a
//!   protected environment).
//! * C16-3: two `axiom infra apply` processes within 100 ms: one applies,
//!   the other is `AXINFRA_STATE_LOCKED`; the Terraform serial moves once.
//! * C16-11: `plan --out`, a changed tfvars value, `apply --plan` is
//!   `AXINFRA_CHANGE_STALE` before `tofu apply` runs.
//! * C16-1: the cut-down `project-resources` root (google 6.50.0) on
//!   floci-gcp via `sandbox up` + `apply`; the fidelity report lists the
//!   tool, the substituted endpoints and the unserved types; the team's files
//!   are byte-identical; state only in the sandbox directory. The full
//!   corpus root is refused by the fidelity pre-check (x(emulator)).
//!
//! All are `#[ignore]`d: they run OpenTofu, PostgreSQL and (C16-1) floci-gcp.
//! Run under the emulator lock:
//! `elock.py cargo.sh test --test infra_terraform_driven_cli -- --ignored --test-threads=1`

mod tfcommon;

use serde_json::Value;
use std::path::{Path, PathBuf};
use tfcommon::*;

const MANIFEST: &str = "type = \"infrastructure\"\ntargets = [\"server\"]\n";
const LOCK: &str = "# No providers: terraform_data is built in.\n";

/// The project: a live environment (staging, or protected prod) with a
/// stub AWS provider binding and no Axiom resource.
fn main_acore(protected: bool) -> String {
    let mut s = String::from(
        "amends \"axiom-terraform:tf\"\nproject(id: \"fixture.drivenlive\", version: \"0.1.0\")\nprovider cloud(kind: ProviderKind.aws, default: true)\n\
         parameter account(type: String)\n\
         terraform(evidence: TerraformEvidence.source, ownership: TerraformOwnership.driven, vars: [\"root.tfvars\"])\n",
    );
    s.push_str(&format!(
        "environment staging(mode: EnvironmentMode.live{}) {{\n  parameter account(value: \"123456789012\")\n  provider cloud(region: \"eu-west-2\", account: Parameters.account)\n}}\n",
        if protected { ", protected: true" } else { "" }
    ));
    s
}

fn main_tf(backend: &str, required: &str, provisioner: bool) -> String {
    let mut s = format!("terraform {{\n  required_version = \"{required}\"\n  backend \"{backend}\" {{}}\n}}\n\nvariable \"label\" {{\n  type = string\n}}\n\nresource \"terraform_data\" \"marker\" {{\n  input = var.label\n}}\n");
    if provisioner {
        s.push_str("\nresource \"terraform_data\" \"hook\" {\n  provisioner \"local-exec\" {\n    command = \"true\"\n  }\n}\n");
    }
    s
}

struct LiveProj {
    dir: PathBuf,
    env: Vec<(&'static str, String)>,
}

impl LiveProj {
    fn new(name: &str, pg: &Pg, tf: &str, lock: bool, protected: bool) -> LiveProj {
        let dir = test_dir(name);
        write(&dir, &[("AxiomDeps.toml", MANIFEST), ("main.acore", &main_acore(protected)), ("root.tfvars", "label = \"one\"\n")]);
        write(&dir.join("tf"), &[("main.tf", tf)]);
        if lock {
            write(&dir.join("tf"), &[(".terraform.lock.hcl", LOCK)]);
        }
        LiveProj { dir, env: vec![("PG_CONN_STR", pg.conn_str("CANARY-pg-password-c16")), ("PG_SCHEMA_NAME", name.replace('-', "_"))] }
    }
    fn axiom(&self, args: &[&str]) -> std::process::Output {
        axiom(&self.dir, args, &self.env)
    }
    /// The team's own pipeline: `tofu apply` on a copy of the root, same backend.
    fn team_apply(&self, label: &str) {
        let team = self.dir.join("team");
        copy_dir(&self.dir.join("tf"), &team);
        let env: Vec<(String, String)> = self.env.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        tofu_direct(&team, &env, &["init", "-input=false", "-no-color"]);
        tofu_direct(&team, &env, &["apply", "-input=false", "-no-color", "-auto-approve", &format!("-var=label={label}")]);
    }
    fn serial(&self) -> u64 {
        let team = self.dir.join("team");
        let env: Vec<(String, String)> = self.env.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        if !team.join(".tfdata").exists() {
            copy_dir(&self.dir.join("tf"), &team);
            tofu_direct(&team, &env, &["init", "-input=false", "-no-color"]);
        }
        direct_serial(&team, &env).expect("serial")
    }
    /// The driven root's marker in Axiom state.
    fn marker(&self) -> Value {
        let dir = self.dir.join(".axiom/infrastructure/state");
        for e in std::fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            if p.extension().and_then(|x| x.to_str()) == Some("json") {
                let v: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
                if let Some(m) = v["terraformRoots"].as_array().and_then(|a| a.first()) {
                    return m.clone();
                }
            }
        }
        panic!("no terraformRoots marker under {}", dir.display());
    }
}

fn code(o: &std::process::Output) -> String {
    json(o)["error"]["code"].as_str().unwrap_or("").to_owned()
}

#[test]
#[ignore = "runs OpenTofu and PostgreSQL 17"]
fn c16_2_live_markers_and_guards() {
    let pg = Pg::start("c16-2");
    let p = LiveProj::new("c16-2", &pg, &main_tf("pg", ">= 1.6.0", false), true, false);
    let before = snapshot(&p.dir.join("tf"));

    // First apply: drivenPending → driven with the serial recorded.
    let o = p.axiom(&["--json", "apply", "--env", "staging"]);
    assert!(o.status.success(), "{}", text(&o));
    let j = json(&o);
    let root = &j["terraformRoots"][0];
    assert_eq!(root["root"], "tf", "{j}");
    assert_eq!(root["tool"]["version"], "1.13.11");
    assert_eq!(root["counts"]["add"], 1);
    assert_eq!(j["terraformRootResults"][0]["outcome"], "applied", "{j}");
    let m = p.marker();
    assert_eq!(m["status"], "driven", "{m}");
    let serial = p.serial();
    assert_eq!(m["lastSerial"].as_str().map(|s| s.parse::<u64>().unwrap()).or(m["lastSerial"].as_u64()), Some(serial), "{m}");
    assert_eq!(snapshot(&p.dir.join("tf")), before, "the team's files are byte-identical");
    // Human plan shows the root.
    let o = p.axiom(&["plan", "--env", "staging"]);
    assert!(o.status.success(), "{}", text(&o));
    let human = String::from_utf8_lossy(&o.stdout);
    assert!(human.contains("Terraform roots (driven):") && human.contains("tf  OpenTofu 1.13.11"), "{human}");

    // A direct apply by the team moves the serial: AIN482 until accepted.
    p.team_apply("two");
    let o = p.axiom(&["--json", "plan", "--env", "staging"]);
    assert_eq!(code(&o), "AIN482", "{}", text(&o));
    let o = p.axiom(&["--json", "apply", "--env", "staging", "--accept-foreign-apply", "--allow-replace", "--allow-destroy"]);
    assert!(o.status.success(), "{}", text(&o));
    let j = json(&o);
    assert!(j["drivenLog"].as_array().is_some_and(|l| !l.is_empty()), "the accepted foreign apply is logged: {j}");
    let m = p.marker();
    let s2 = p.serial();
    assert_eq!(m["lastSerial"].as_str().map(|s| s.parse::<u64>().unwrap()).or(m["lastSerial"].as_u64()), Some(s2), "re-recorded: {m}");
    assert!(s2 > serial);
    let o = p.axiom(&["--json", "plan", "--env", "staging"]);
    assert!(o.status.success(), "no AIN482 after re-recording: {}", text(&o));

    // C16-10 (this path): the backend password canary is in no artefact.
    for f in snapshot(&p.dir.join(".axiom")) {
        assert!(!String::from_utf8_lossy(&f.1).contains("CANARY-pg-password-c16"), "{} leaks the canary", f.0.display());
    }

    // Guards.
    let local = LiveProj::new("c16-2-local", &pg, &main_tf("local", ">= 1.6.0", false), true, false);
    let o = local.axiom(&["--json", "plan", "--env", "staging"]);
    assert!(!o.status.success() && text(&o).contains("AIN493"), "{}", text(&o));
    let nolock = LiveProj::new("c16-2-nolock", &pg, &main_tf("pg", ">= 1.6.0", false), false, false);
    let o = nolock.axiom(&["--json", "plan", "--env", "staging"]);
    assert!(!o.status.success() && text(&o).contains("AIN409"), "{}", text(&o));
    let version = LiveProj::new("c16-2-version", &pg, &main_tf("pg", "> 9", false), true, false);
    let o = version.axiom(&["--json", "plan", "--env", "staging"]);
    assert_eq!(code(&o), "AIN483", "{}", text(&o));
    let prov = LiveProj::new("c16-2-prov", &pg, &main_tf("pg", ">= 1.6.0", true), true, false);
    let o = prov.axiom(&["--json", "plan", "--env", "staging"]);
    assert_eq!(code(&o), "AIN484", "{}", text(&o));
    let o = prov.axiom(&["--json", "plan", "--env", "staging", "--allow-provisioners"]);
    assert!(o.status.success(), "staging allows it: {}", text(&o));
    let protected = LiveProj::new("c16-2-protected", &pg, &main_tf("pg", ">= 1.6.0", true), true, true);
    let o = protected.axiom(&["--json", "plan", "--env", "staging", "--allow-provisioners"]);
    assert_eq!(code(&o), "AIN484", "protected ignores --allow-provisioners: {}", text(&o));
    for d in [&p.dir, &local.dir, &nolock.dir, &version.dir, &prov.dir, &protected.dir] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
#[ignore = "runs OpenTofu and PostgreSQL 17"]
fn c16_3_one_applier_and_c16_11_stale_plan() {
    let pg = Pg::start("c16-3");
    let p = LiveProj::new("c16-3", &pg, &main_tf("pg", ">= 1.6.0", false), true, false);
    let o = p.axiom(&["--json", "apply", "--env", "staging"]);
    assert!(o.status.success(), "{}", text(&o));
    let s0 = p.serial();

    // One sequential replace, to know how far one apply moves the serial.
    std::fs::write(p.dir.join("root.tfvars"), "label = \"two\"\n").unwrap();
    let o = p.axiom(&["--json", "apply", "--env", "staging", "--allow-replace", "--allow-destroy"]);
    assert!(o.status.success(), "{}", text(&o));
    let s1 = p.serial();
    let one_apply = s1 - s0;

    // C16-3: two appliers within 100 ms.
    std::fs::write(p.dir.join("root.tfvars"), "label = \"three\"\n").unwrap();
    let spawn = |p: &LiveProj| {
        let p_dir = p.dir.clone();
        let env = p.env.clone();
        std::thread::spawn(move || axiom(&p_dir, &["--json", "apply", "--env", "staging", "--allow-replace", "--allow-destroy"], &env))
    };
    let a = spawn(&p);
    std::thread::sleep(std::time::Duration::from_millis(50));
    let b = spawn(&p);
    let (a, b) = (a.join().unwrap(), b.join().unwrap());
    let ok: Vec<&std::process::Output> = [&a, &b].into_iter().filter(|o| o.status.success()).collect();
    assert_eq!(ok.len(), 1, "exactly one applies:\n{}\n{}", text(&a), text(&b));
    let loser = if a.status.success() { &b } else { &a };
    assert_eq!(code(loser), "AXINFRA_STATE_LOCKED", "{}", text(loser));
    assert_eq!(p.serial() - s1, one_apply, "the Terraform serial moved once");

    // C16-11: a saved plan goes stale when a tfvars value changes.
    std::fs::write(p.dir.join("root.tfvars"), "label = \"four\"\n").unwrap();
    let saved = p.dir.join("a.json");
    let o = p.axiom(&["--json", "plan", "--env", "staging", "--out", saved.to_str().unwrap()]);
    assert!(o.status.success(), "{}", text(&o));
    let before = p.serial();
    std::fs::write(p.dir.join("root.tfvars"), "label = \"five\"\n").unwrap();
    let o = p.axiom(&["--json", "apply", "--env", "staging", "--plan", saved.to_str().unwrap(), "--allow-replace", "--allow-destroy"]);
    assert_eq!(code(&o), "AXINFRA_CHANGE_STALE", "{}", text(&o));
    assert_eq!(p.serial(), before, "nothing was applied");
    let _ = std::fs::remove_dir_all(&p.dir);
}

// ------------------------------------------------------------ C16-1

const GCP_PROJECT: &str = "demo";

fn corpus() -> PathBuf {
    std::env::var("AXIOM_BACKEND_INFRA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../axiom-backend/infra"))
}

fn tofu_lock() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../axiom-infra/crates/infra-terraform/tests/fixtures/gcp/opentofu.lock.hcl")
}

/// Remove every top-level block that starts with `head`.
fn drop_blocks(text: &str, head: &str) -> String {
    let mut s = text.to_string();
    while let Some(i) = s.find(head) {
        let j = s[i..].find("\n}\n").map(|k| i + k + 3).expect("block end");
        s.replace_range(i..j, "");
    }
    s
}

/// The "sandbox cut" of `project-resources` (TFD-SBX): what floci-gcp
/// cannot serve is taken out (Cloud Tasks and its IAM, KMS key IAM), the
/// queue name read from its variable, `=~` log filters as `:`.
fn sandbox_cut(dir: &Path) {
    let refs = regex::Regex::new(r"google_kms_crypto_key_iam_member\.\w+(\[[^\]]*\])?,?\s*").unwrap();
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.extension().and_then(|x| x.to_str()) != Some("tf") {
            continue;
        }
        let mut s = std::fs::read_to_string(&p).unwrap();
        // INT16: scheduler jobs too (their `http_target` is unserved on floci-gcp, DOGFIX R-2).
        for head in [
            "resource \"google_cloud_tasks_queue_iam_member\"",
            "resource \"google_cloud_tasks_queue\"",
            "resource \"google_kms_crypto_key_iam_member\"",
            "resource \"google_cloud_scheduler_job\"",
        ] {
            s = drop_blocks(&s, head);
        }
        s = s.replace("google_cloud_tasks_queue.resources.name", "var.queue_name");
        // References to the dropped KMS IAM members in depends_on lists.
        s = refs.replace_all(&s, "").into_owned();
        s = s.replace("textPayload=~", "textPayload:");
        std::fs::write(&p, s).unwrap();
    }
}

fn seed(gcp: &FlociGcp) {
    gcp.seed(&format!("/v1/projects/{GCP_PROJECT}/serviceAccounts"), r#"{"accountId":"axiom-api"}"#);
    for s in ["worker-db", "turso-api", "neon-pool", "neon-api"] {
        gcp.seed(&format!("/v1/projects/{GCP_PROJECT}/secrets?secretId={s}"), r#"{"replication":{"automatic":{}}}"#);
    }
    gcp.seed(&format!("/v1/projects/{GCP_PROJECT}/locations/us-central1/keyRings?keyRingId=seed"), "{}");
    gcp.seed(&format!("/v1/projects/{GCP_PROJECT}/locations/us-central1/keyRings/seed/cryptoKeys?cryptoKeyId=secrets"), r#"{"purpose":"ENCRYPT_DECRYPT"}"#);
}

const PROJECT_RESOURCES_VARS: &str = r#"project_id = "demo"
region = "us-central1"
worker_image = "us-docker.pkg.dev/demo/axiom/worker:sandbox"
api_service_account = "axiom-api@demo.iam.gserviceaccount.com"
worker_database_secret = "worker-db"
turso_api_secret = "turso-api"
turso_organization = "axiom-sandbox"
neon_pool_secret = "neon-pool"
neon_project_api_secret = "neon-api"
neon_pool_reference = "pool-a"
neon_pool_location = "us-central1"
kms_key_id = "projects/demo/locations/us-central1/keyRings/seed/cryptoKeys/secrets"
dashboard_url = "https://dashboard.example.test"
"#;

fn gcp_project(dir: &Path, root: &str) {
    let main = format!(
        "amends \"axiom-terraform:{root}\"\nproject(id: \"fixture.drivengcp\", version: \"0.1.0\")\n\
         terraform(evidence: TerraformEvidence.source, ownership: TerraformOwnership.driven, vars: [\"sandbox.tfvars\"])\n\
         environment sandbox(mode: EnvironmentMode.emulated)\n"
    );
    write(dir, &[("AxiomDeps.toml", MANIFEST), ("main.acore", &main), ("sandbox.tfvars", PROJECT_RESOURCES_VARS)]);
}

#[test]
#[ignore = "runs OpenTofu and floci-gcp"]
fn c16_1_project_resources_cut_on_floci_gcp() {
    assert!(corpus().join("project-resources").is_dir(), "corpus not found at {}", corpus().display());
    let gcp = FlociGcp::start();
    seed(&gcp);
    let env = vec![("AXIOM_INFRA_GCP_ENDPOINT", gcp.url.clone()), ("AXIOM_INFRA_GCP_PROJECT", GCP_PROJECT.to_string())];

    // The full corpus root: refused by the fidelity pre-check (x(emulator)).
    let full = test_dir("c16-1-full");
    let root = full.join("infra/project-resources");
    copy_dir(&corpus().join("project-resources"), &root);
    std::fs::copy(tofu_lock(), root.join(".terraform.lock.hcl")).unwrap();
    gcp_project(&full, "infra/project-resources");
    let o = axiom(&full, &["--json", "plan", "--env", "sandbox"], &env);
    assert_eq!(json(&o)["error"]["code"], "AXINFRA_SANDBOX_CLASS", "{}", text(&o));
    let msg = json(&o)["error"]["message"].as_str().unwrap().to_owned();
    assert!(msg.contains("google_cloud_tasks_queue") && msg.contains("google_kms_crypto_key_iam_member") && msg.contains("google_cloud_scheduler_job") && msg.contains("ownership: reference"), "{msg}");
    eprintln!("C16-1 x(emulator): {msg}");

    // The cut applies through `sandbox up` and `apply`.
    let proj = test_dir("c16-1-cut");
    let cut = proj.join("infra/project-resources-sandbox");
    copy_dir(&corpus().join("project-resources"), &cut);
    std::fs::copy(tofu_lock(), cut.join(".terraform.lock.hcl")).unwrap();
    sandbox_cut(&cut);
    gcp_project(&proj, "infra/project-resources-sandbox");
    let before = snapshot(&cut);
    let o = axiom(&proj, &["--json", "sandbox", "up", "--env", "sandbox"], &env);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(json(&o)["driven"]["roots"][0], "infra/project-resources-sandbox", "{}", text(&o));
    let o = axiom(&proj, &["--json", "apply", "--env", "sandbox"], &env);
    assert!(o.status.success(), "{}", text(&o));
    let j = json(&o);
    assert_eq!(j["complete"], true, "{j}");
    assert_eq!(j["terraformRootResults"][0]["outcome"], "applied", "{j}");
    let adds = j["terraformRoots"][0]["counts"]["add"].as_u64().unwrap();
    eprintln!("C16-1 apply: {adds} resources");
    assert!(adds >= 20, "{j}");
    // The fidelity report: terraformDriven with the tool, every substituted
    // endpoint, every unserved type (none in the cut).
    let report = &j["fidelity"]["report"];
    let driven = report["terraformDriven"].as_array().unwrap_or_else(|| panic!("no terraformDriven: {j}"));
    let entry = driven.iter().find(|e| e["root"] == "infra/project-resources-sandbox").unwrap();
    assert_eq!(entry["tool"]["version"], "1.13.11", "{entry}");
    assert!(entry["endpoints"].as_array().unwrap().len() >= 8, "{entry}");
    assert!(entry["endpoints"].as_array().unwrap().iter().all(|e| e["endpoint"].as_str().unwrap().starts_with(&gcp.url)), "{entry}");
    // Team files byte-identical; state only in the sandbox directory.
    assert_eq!(snapshot(&cut), before, "the team's files are byte-identical");
    assert!(!cut.join("terraform.tfstate").exists() && !cut.join(".terraform").exists() && !cut.join("axiom_override.tf.json").exists());
    let states: Vec<PathBuf> = snapshot(&proj).into_iter().map(|(p, _)| p).filter(|p| p.file_name().is_some_and(|n| n == "terraform.tfstate")).collect();
    assert_eq!(states.len(), 1, "{states:?}");
    assert!(states[0].starts_with(proj.join(".axiom")), "{states:?}");
    // A zero-change re-plan.
    let o = axiom(&proj, &["--json", "plan", "--env", "sandbox"], &env);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(json(&o)["terraformRoots"][0]["addresses"], serde_json::json!([]), "{}", text(&o));
    // The emulator token never reaches an artefact.
    for f in snapshot(&proj.join(".axiom")) {
        if f.0.extension().is_some_and(|x| x == "tfstate") {
            continue;
        }
        assert!(!String::from_utf8_lossy(&f.1).contains("axiom-sandbox-emulator-token"), "{} holds the emulator token", f.0.display());
    }
    let _ = std::fs::remove_dir_all(&full);
    let _ = std::fs::remove_dir_all(&proj);
}
