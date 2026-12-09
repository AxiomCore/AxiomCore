//! IF16 C16-7 through the CLI: `axiom infra export --format tf-json`.
//!
//! * offline: the shop contract (bucket, queue, topic, subscription, secret
//!   container, key) exports one environment; the emit lock records every
//!   file; `axiom infra check` passes, then fails with `AIN489` once an
//!   emitted file is edited, and passes again after a re-export; a kind with
//!   no Terraform form (a workload) is `AIN490` and nothing is written.
//! * ignored (Floci, real OpenTofu 1.13.11): the emitted files apply from a
//!   private copy with TD-6's override (`axiom_override.tf.json`, the
//!   runner's own document), and `axiom infra import capture --state` of
//!   the result maps back to the same kinds (`import report`).

mod tfcommon;

use serde_json::Value;
use std::path::Path;
use tfcommon::*;

const MANIFEST: &str = "type = \"infrastructure\"\ntargets = [\"server\"]\n";

const SHOP: &str = r#"project(id: "shop.infra", version: "1.0.0")
module shop.infra

provider cloud(kind: ProviderKind.aws, default: true)

parameter stagingAccount(type: String)

encryptionKey data(rotation: 90d)

bucket uploads(
  access: BucketAccess.private,
  versioning: true,
  removal: RemovalPolicy.retain,
  expire: [rule(prefix: "tmp/", after: 7d)],
  encryption: Keys.data,
)

queue orders(visibility: 30s, retention: 4d, deadLetter: deadLetter(after: 5))

topic orderEvents()
subscription fulfilment(topic: Topics.orderEvents, queue: Queues.orders)

secret paymentKey(purpose: SecretPurpose.authenticateHttp)

environment sandbox(mode: EnvironmentMode.emulated)

environment staging(mode: EnvironmentMode.live) {
  parameter stagingAccount(value: "000000000000")
  provider cloud(region: "eu-west-2", account: Parameters.stagingAccount)
}
"#;

fn shop(dir: &Path, source: &str) {
    write(dir, &[("AxiomDeps.toml", MANIFEST), ("main.acore", source)]);
}

fn check_errors(dir: &Path) -> Vec<String> {
    let o = axiom(dir, &["--json", "check"], &[]);
    let v = json(&o);
    v["diagnostics"].as_array().unwrap().iter().filter(|d| d["severity"] == "error").map(|d| d["code"].as_str().unwrap().to_owned()).collect()
}

#[test]
fn c16_7_export_lock_and_refusals() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    shop(&dir, SHOP);
    let o = axiom(&dir, &["--json", "export", "--format", "tf-json", "--env", "staging", "--out", "tf"], &[]);
    assert!(o.status.success(), "{}", text(&o));
    let j = json(&o);
    let paths: Vec<&str> = j["files"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
    assert_eq!(
        paths,
        ["tf/bucket.tf.json", "tf/encryptionKey.tf.json", "tf/providers.tf.json", "tf/queue.tf.json", "tf/secret.tf.json", "tf/subscription.tf.json", "tf/topic.tf.json"]
    );
    let lock: Value = serde_json::from_slice(&std::fs::read(dir.join(".axiom/terraform/emit.lock.json")).unwrap()).unwrap();
    assert_eq!(lock["format"], "axiom-terraform-emit-lock/v1");
    assert_eq!(lock["environment"], "staging");
    assert_eq!(lock["files"].as_array().unwrap().len(), 7);
    // The secret is a container only.
    let secret = std::fs::read_to_string(dir.join("tf/secret.tf.json")).unwrap();
    assert!(secret.contains("aws_secretsmanager_secret") && !secret.contains("secret_version"), "{secret}");
    assert!(check_errors(&dir).is_empty());

    // An edited emitted file fails the compile with AIN489 …
    let bucket = dir.join("tf/bucket.tf.json");
    let edited = std::fs::read_to_string(&bucket).unwrap().replace("shop-infra-uploads-staging", "edited-by-hand");
    std::fs::write(&bucket, edited).unwrap();
    assert_eq!(check_errors(&dir), ["AIN489"]);
    // … until the export is written again.
    let o = axiom(&dir, &["export", "--format", "tf-json", "--env", "staging", "--out", "tf"], &[]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(String::from_utf8_lossy(&o.stdout).contains("Axiom never applies them"), "{}", text(&o));
    assert!(check_errors(&dir).is_empty());

    // --out must stay inside the project.
    let o = axiom(&dir, &["export", "--format", "tf-json", "--env", "staging", "--out", "../elsewhere"], &[]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));

    // A workload has no Terraform form: AIN490, nothing written.
    let tmp2 = tempfile::tempdir().unwrap();
    let w = tmp2.path().canonicalize().unwrap();
    shop(&w, &SHOP.replace("secret paymentKey", "cache sessions()\nsecret paymentKey"));
    let o = axiom(&w, &["export", "--format", "tf-json", "--env", "staging", "--out", "tf"], &[]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert!(text(&o).contains("AIN490") && text(&o).contains("cache.sessions"), "{}", text(&o));
    assert!(!w.join("tf").exists() && !w.join(".axiom/terraform/emit.lock.json").exists(), "nothing is written");
}

/// C16-7 against Floci: the emitted files apply with real OpenTofu from a
/// private copy carrying TD-6's override; a state capture of the result maps
/// back to the same kinds.
#[test]
#[ignore = "runs OpenTofu and Floci"]
fn c16_7_emitted_files_apply_on_floci() {
    let floci = Floci::start();
    let dir = test_dir("c16-7");
    // The workspace marker: the read-back project reads `../private`.
    write(&dir, &[("AxiomWorkspace.toml", "# workspace\n")]);
    shop(&dir, SHOP);
    // The emulated environment's export: no account pin (a live export pins
    // `allowed_account_ids`, which the emulator's unknown account fails).
    let o = axiom(&dir, &["--json", "export", "--format", "tf-json", "--env", "sandbox", "--out", "tf"], &[]);
    assert!(o.status.success(), "{}", text(&o));
    let emitted = snapshot(&dir.join("tf"));

    // The private copy: the emitted files, the aws 6.75.0 lock, TD-6's override.
    let private = dir.join("private");
    copy_dir(&dir.join("tf"), &private);
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../axiom-infra/crates/infra-terraform/tests/fixtures/floci-aws/.terraform.lock.hcl"),
        private.join(".terraform.lock.hcl"),
    )
    .unwrap();
    let scan = infra_terraform::scan::scan_root(&private).unwrap();
    let emu = infra_terraform::Emulators {
        aws: Some(infra_terraform::AwsEmulator::floci(&floci.url, "eu-west-2", "test", "test")),
        google: None,
        state_dir: dir.join("sandbox"),
    };
    let state = dir.join("sandbox/terraform.tfstate");
    std::fs::create_dir_all(state.parent().unwrap()).unwrap();
    let doc = infra_terraform::overrides::override_doc(&scan, &emu, &state);
    std::fs::write(private.join(infra_terraform::overrides::OVERRIDE_FILE), serde_json::to_vec_pretty(&doc).unwrap()).unwrap();
    tofu_direct(&private, &[], &["init", "-input=false", "-no-color", "-lockfile=readonly"]);
    tofu_direct(&private, &[], &["apply", "-input=false", "-no-color", "-auto-approve", "-var=aws_region=eu-west-2"]);
    assert_eq!(snapshot(&dir.join("tf")), emitted, "the emitted files are untouched");

    // `import capture --state` of the applied root maps back to the kinds.
    let back = dir.join("back");
    write(
        &back,
        &[
            ("AxiomDeps.toml", MANIFEST),
            ("main.acore", "amends \"axiom-terraform:../private\"\nproject(id: \"shop.back\", version: \"0.1.0\")\nprovider cloud(kind: ProviderKind.aws, default: true)\nterraform(evidence: TerraformEvidence.state)\nenvironment sandbox(mode: EnvironmentMode.emulated)\n"),
        ],
    );
    let o = axiom(&back, &["--json", "import", "capture", "--state", "--no-default-env"], &[]);
    assert!(o.status.success(), "{}", text(&o));
    let o = axiom(&back, &["--json", "import", "report"], &[]);
    assert!(o.status.success(), "{}", text(&o));
    let r = json(&o);
    let by_type: std::collections::BTreeMap<String, (String, Option<String>)> = r["roots"][0]["byType"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["type"].as_str().unwrap().to_owned(), (t["result"].as_str().unwrap().to_owned(), t["kind"].as_str().map(str::to_owned))))
        .collect();
    eprintln!("C16-7 read-back: {by_type:?}");
    // Every emitted resource is read back from state, typed as emitted.
    for ty in ["aws_s3_bucket", "aws_kms_key", "aws_secretsmanager_secret", "aws_sqs_queue", "aws_sns_topic", "aws_sns_topic_subscription"] {
        assert!(by_type.contains_key(ty), "{ty} read back: {r}");
    }
    // The kinds with a curated AWS mapping map back to the same kinds …
    for (ty, kind) in [("aws_s3_bucket", "bucket"), ("aws_kms_key", "encryptionKey"), ("aws_secretsmanager_secret", "secret")] {
        assert_eq!(by_type[ty].1.as_deref(), Some(kind), "{ty}: {r}");
    }
    // … while the curated mapping leaves the AWS queue and topic unpromoted
    // (mapping.rs `Role::Unpromoted`; recorded as a gap in the report).
    assert_eq!(by_type["aws_sqs_queue"].0, "unpromoted");
    assert_eq!(by_type["aws_sns_topic"].0, "unpromoted");
    let _ = std::fs::remove_dir_all(&dir);
}
