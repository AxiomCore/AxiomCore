//! IF16 C16-4 to C16-6 through the CLI: `axiom infra adopt --from-terraform`
//! against Floci AWS with real OpenTofu 1.13.11 and `hashicorp/aws` 6.75.0.
//!
//! The team root (an S3 bucket and an SQS queue, provider pointed at Floci,
//! state in a local file outside the root) is applied with `tofu` directly,
//! as a team pipeline would. The Axiom project promotes both resources in a
//! live environment (reference mode, read-only rows). A live environment
//! reads the cloud only through a development build's loopback stand-in,
//! `AXIOM_INFRA_TEST_LIVE_AWS_ENDPOINT` (fixed throwaway keys; no
//! credential is read). Each `adopt` run moves each instance one step.
//!
//! The project promotes both (`aws_sqs_queue` → `queue` since INT16).
//! Steps 4 and 5 run after the team deletes the `resource` blocks: the
//! promoted `from:` keeps resolving from the adoption record
//! (`.axiom/terraform/<root>/adoption.json`, written by every forward run).
//!
//! Not through the CLI here (engine level, ADOPT-ENG `adopt_floci`): the
//! driver call log (no create, update or delete) and the writer conflict of
//! a native change set during A1–A4 (a native row makes a live environment
//! `AIN112` in this build). The release runs on the bucket (OpenTofu's
//! `aws` provider refuses Floci's `http://127.0.0.1` queue URL as an import
//! id, ADOPT-ENG).
//!
//! Run under the emulator lock:
//! `elock.py cargo.sh test --test infra_adopt_terraform_cli -- --ignored --test-threads=1`

mod tfcommon;

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tfcommon::*;

const REGION: &str = "eu-west-2";
const BUCKET_ADDR: &str = "aws_s3_bucket.assets";
const QUEUE_ADDR: &str = "aws_sqs_queue.jobs";
const MANIFEST: &str = "type = \"infrastructure\"\ntargets = [\"server\"]\n";

fn lock_file() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../axiom-infra/crates/infra-terraform/tests/fixtures/floci-aws/.terraform.lock.hcl")
}

fn creds() -> Vec<(String, String)> {
    vec![("AWS_ACCESS_KEY_ID".into(), "test".into()), ("AWS_SECRET_ACCESS_KEY".into(), "test".into()), ("AWS_REGION".into(), REGION.into())]
}

struct World {
    _floci: Floci,
    url: String,
    project: PathBuf,
    root: PathBuf,
    state: PathBuf,
    bucket: String,
    queue: String,
}

impl World {
    fn new(name: &str) -> World {
        let floci = Floci::start();
        let project = test_dir(name);
        let root = project.join("infra/aws");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::copy(lock_file(), root.join(".terraform.lock.hcl")).unwrap();
        let sfx = format!("{}-{}", name.replace('_', "-"), std::process::id());
        let w = World {
            url: floci.url.clone(),
            _floci: floci,
            state: project.join("team-state/terraform.tfstate"),
            bucket: format!("adopt-assets-{sfx}"),
            queue: format!("adopt-jobs-{sfx}"),
            root,
            project,
        };
        w.write_main(true, true);
        let main = format!(
            "amends \"axiom-terraform:infra/aws\"\nproject(id: \"shop.infra\", version: \"0.1.0\")\nprovider cloud(kind: ProviderKind.aws, default: true)\n\
             parameter account(type: String)\nterraform(evidence: TerraformEvidence.source)\n\
             bucket assets(from: Terraform.{BUCKET_ADDR})\nqueue jobs(from: Terraform.{QUEUE_ADDR})\n\
             environment staging(mode: EnvironmentMode.live) {{\n  parameter account(value: \"000000000000\")\n  provider cloud(region: \"{REGION}\", account: Parameters.account)\n}}\n"
        );
        write(&w.project, &[("AxiomDeps.toml", MANIFEST), ("main.acore", &main)]);
        w
    }

    /// The team's `main.tf`, with or without each resource block.
    fn write_main(&self, bucket: bool, queue: bool) {
        let mut s = format!(
            "terraform {{\n  required_version = \">= 1.6.0\"\n  required_providers {{\n    aws = {{\n      source  = \"hashicorp/aws\"\n      version = \"6.75.0\"\n    }}\n  }}\n  backend \"local\" {{\n    path = \"{state}\"\n  }}\n}}\n\n\
             provider \"aws\" {{\n  region                      = \"{REGION}\"\n  skip_credentials_validation = true\n  skip_requesting_account_id  = true\n  skip_metadata_api_check     = true\n  skip_region_validation      = true\n  s3_use_path_style           = true\n  endpoints {{\n    s3  = \"{url}\"\n    sqs = \"{url}\"\n    sts = \"{url}\"\n  }}\n}}\n\n\
             variable \"retention\" {{\n  type    = number\n  default = 345600\n}}\n",
            state = self.state.display(),
            url = self.url
        );
        if bucket {
            s.push_str(&format!("\nresource \"aws_s3_bucket\" \"assets\" {{\n  bucket = \"{}\"\n}}\n", self.bucket));
        }
        if queue {
            s.push_str(&format!("\nresource \"aws_sqs_queue\" \"jobs\" {{\n  name                      = \"{}\"\n  message_retention_seconds = var.retention\n}}\n", self.queue));
        }
        std::fs::write(self.root.join("main.tf"), s).unwrap();
    }

    /// The team's pipeline: `tofu apply` in a working copy of the root (so
    /// the root itself only holds the team's sources).
    fn team_apply(&self, extra: &[&str]) {
        let work = self.project.join("team-work");
        let _ = std::fs::remove_dir_all(work.join("src"));
        copy_dir(&self.root, &work.join("src"));
        let src = work.join("src");
        tofu_direct(&src, &creds(), &["init", "-input=false", "-no-color"]);
        let mut a = vec!["apply", "-input=false", "-no-color", "-auto-approve"];
        a.extend_from_slice(extra);
        tofu_direct(&src, &creds(), &a);
    }

    /// `tofu plan -detailed-exitcode` of the team's root: 0 = no changes.
    fn team_plan_exit(&self) -> i32 {
        let src = self.project.join("team-work/src");
        let _ = std::fs::remove_dir_all(&src);
        copy_dir(&self.root, &src);
        tofu_direct(&src, &creds(), &["init", "-input=false", "-no-color"]);
        let out = std::process::Command::new(tofu())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", src.join(".home"))
            .env("TF_DATA_DIR", src.join(".tfdata"))
            .env("TF_PLUGIN_CACHE_DIR", scratch().join("plugin-cache"))
            .env("CHECKPOINT_DISABLE", "1")
            .envs(creds())
            .current_dir(&src)
            .args(["plan", "-input=false", "-no-color", "-detailed-exitcode"])
            .output()
            .unwrap();
        out.status.code().unwrap_or(-1)
    }

    fn adopt(&self, args: &[&str]) -> (std::process::Output, Value) {
        let mut a = vec!["--json", "adopt", "--from-terraform", "infra/aws", "--env", "staging"];
        a.extend_from_slice(args);
        let mut env: Vec<(&str, String)> = vec![("AXIOM_INFRA_TEST_LIVE_AWS_ENDPOINT", self.url.clone())];
        for (k, v) in creds() {
            env.push((Box::leak(k.into_boxed_str()), v));
        }
        let o = axiom(&self.project, &a, &env);
        let v = json(&o);
        eprintln!("adopt {args:?} → exit {:?}\n{}\n{}", o.status.code(), serde_json::to_string_pretty(&v["instances"]).unwrap_or_default(), v["error"]);
        (o, v)
    }

    fn row(&self, id: &str) -> Option<Value> {
        let dir = self.project.join(".axiom/infrastructure/state");
        for e in std::fs::read_dir(&dir).ok()?.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) == Some("json") {
                let v: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
                if let Some(r) = v["resources"].as_array().and_then(|a| a.iter().find(|r| r["id"] == id)) {
                    return Some(r.clone());
                }
            }
        }
        None
    }

    /// An out-of-band write (not through Terraform or Axiom): the queue's
    /// visibility timeout.
    async fn set_visibility(&self, seconds: u64) {
        use infra_aws::errors::{OpKind, Service};
        use infra_engine::target::{ownership, ProviderBinding, Target};
        use infra_model::{Mode, ProviderKind};
        let identity = infra_signers::aws::AwsIdentity::from_credentials(infra_signers::aws::AwsCredentials::from_static("test", "test").unwrap());
        let driver = Arc::new(infra_aws::AwsDriver::new(identity, infra_aws::AwsDriverConfig { endpoint: Some(self.url.clone()), ..Default::default() }));
        let binding = ProviderBinding { kind: ProviderKind::Aws, account: "000000000000".into(), region: REGION.into(), endpoint: None, driver: driver.clone() };
        let target = Target { deadline_ms: 60_000, ..Default::default() };
        let ctx = target.ctx(&binding, Mode::Live, ownership("shop.infra", "staging", "probe", "00000000"));
        let api = driver.api(&ctx).unwrap();
        let q = api.json(Service::Sqs, "GetQueueUrl", json!({"QueueName": self.queue}), OpKind::Read).await.unwrap();
        api.json(Service::Sqs, "SetQueueAttributes", json!({"QueueUrl": q["QueueUrl"], "Attributes": {"VisibilityTimeout": seconds.to_string()}}), OpKind::Mutate).await.unwrap();
    }

    /// Queue URL, ARN and creation time; bucket creation time (read through
    /// the engine's AWS client against Floci).
    async fn identities(&self) -> Value {
        use infra_aws::errors::{OpKind, Service};
        use infra_engine::target::{ownership, ProviderBinding, Target};
        use infra_model::{Mode, ProviderKind};
        let identity = infra_signers::aws::AwsIdentity::from_credentials(infra_signers::aws::AwsCredentials::from_static("test", "test").unwrap());
        let driver = Arc::new(infra_aws::AwsDriver::new(identity, infra_aws::AwsDriverConfig { endpoint: Some(self.url.clone()), ..Default::default() }));
        let binding = ProviderBinding { kind: ProviderKind::Aws, account: "000000000000".into(), region: REGION.into(), endpoint: None, driver: driver.clone() };
        let target = Target { deadline_ms: 60_000, ..Default::default() };
        let ctx = target.ctx(&binding, Mode::Live, ownership("shop.infra", "staging", "probe", "00000000"));
        let api = driver.api(&ctx).unwrap();
        let q = api.json(Service::Sqs, "GetQueueUrl", json!({"QueueName": self.queue}), OpKind::Read).await.unwrap();
        let url = q["QueueUrl"].as_str().unwrap().to_owned();
        let a = api.json(Service::Sqs, "GetQueueAttributes", json!({"QueueUrl": url, "AttributeNames": ["All"]}), OpKind::Read).await.unwrap();
        let r = api.s3("ListBuckets", http1::Method::GET, "", "", None, OpKind::Read).await.unwrap();
        let body = String::from_utf8_lossy(&r.body).into_owned();
        let at = body.find(&format!("<Name>{}</Name>", self.bucket)).expect("bucket listed");
        let created = body[at..].split("<CreationDate>").nth(1).and_then(|x| x.split('<').next()).unwrap_or("").to_owned();
        json!({"queueUrl": url, "queueArn": a["Attributes"]["QueueArn"], "queueCreated": a["Attributes"]["CreatedTimestamp"], "bucketCreated": created})
    }
}

fn outcome<'a>(v: &'a Value, resource: &str) -> &'a Value {
    v["instances"].as_array().unwrap_or_else(|| panic!("no per-instance report: {v}")).iter().find(|i| i["resource"] == resource).unwrap_or_else(|| panic!("{resource}: {v}"))
}

fn to(v: &Value, resource: &str) -> String {
    outcome(v, resource)["to"].as_str().unwrap().to_owned()
}

fn refusal(v: &Value, resource: &str) -> Option<String> {
    outcome(v, resource)["refusal"]["code"].as_str().map(str::to_owned)
}

/// C16-4 (T → A1 → … → O with zero changes), C16-5 (AIN485, AIN486,
/// AIN487, AIN495) and C16-6 from `O` (`--release`), all through the CLI.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs OpenTofu and Floci AWS"]
async fn c16_4_to_6_adopt_through_the_cli() {
    let w = World::new("cli-adopt");
    w.team_apply(&[]);
    let before = w.identities().await;

    // C16-5: an address no promoted resource maps: AIN486.
    let (o, v) = w.adopt(&["--address", "aws_s3_bucket.nothing"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert_eq!(v["error"]["code"], "AIN486", "{v}");

    // Step 1: read-only rows from fresh state evidence.
    let (o, v) = w.adopt(&[]);
    assert!(o.status.success(), "{}", text(&o));
    for id in ["bucket.assets", "queue.jobs"] {
        assert_eq!(to(&v, id), "A1", "{v}");
        assert_eq!(w.row(id).unwrap()["writer"], "terraform");
    }
    assert!(outcome(&v, "bucket.assets")["next"].as_str().unwrap().contains("adopt"), "{v}");
    let record = w.project.join(".axiom/terraform/infra/aws/adoption.json");
    assert!(record.is_file(), "the adoption record holds the blocks: {v}");

    // C16-5: a non-zero diff (an out-of-band write) is AIN485, nothing moves.
    w.set_visibility(45).await;
    let (o, v) = w.adopt(&["--address", QUEUE_ADDR]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert_eq!(refusal(&v, "queue.jobs").as_deref(), Some("AIN485"), "{v}");
    assert!(outcome(&v, "queue.jobs")["refusal"]["message"].as_str().unwrap().contains("visibility"), "{v}");
    assert_eq!(w.row("queue.jobs").unwrap()["adoption"]["step"], "A1");
    w.set_visibility(30).await;

    // Step 2: zero change.
    let (o, v) = w.adopt(&[]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!((to(&v, "bucket.assets"), to(&v, "queue.jobs")), ("A2".into(), "A2".into()), "{v}");

    // Step 3: the review file, under .axiom/terraform/adopt/<alias>/.
    let (o, v) = w.adopt(&[]);
    assert!(o.status.success(), "{}", text(&o));
    let file = PathBuf::from(v["reviewFile"].as_str().expect("review file"));
    assert!(file.starts_with(w.project.join(".axiom/terraform/adopt")), "{}", file.display());
    let review = std::fs::read_to_string(&file).unwrap();
    for addr in [BUCKET_ADDR, QUEUE_ADDR] {
        assert!(review.contains(&format!("removed {{\n  from = {addr}\n\n  lifecycle {{\n    destroy = false\n  }}\n}}")), "{review}");
    }
    assert_eq!(snapshot(&w.root).iter().filter(|(p, _)| p.extension().is_some_and(|x| x == "tf")).count(), 1, "the root itself is never written");

    // Step 4 before the team acts: AIN487.
    let (o, v) = w.adopt(&[]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(refusal(&v, "bucket.assets").as_deref(), Some("AIN487"), "{v}");

    // C16-5: a `removed` block with `destroy = true` is AIN495 (the team
    // has not applied it; nothing is destroyed).
    w.write_main(false, false);
    std::fs::write(w.root.join("adopt.tf"), review.replace("destroy = false", "destroy = true")).unwrap();
    let (o, v) = w.adopt(&[]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert_eq!(v["error"]["code"], "AIN495", "{v}");
    assert!(v["planActions"][BUCKET_ADDR].as_array().unwrap().iter().any(|a| a == "delete"), "{v}");
    assert_eq!(w.row("bucket.assets").unwrap()["adoption"]["step"], "A3");

    // The team applies the review file with the `resource` blocks deleted;
    // the project still compiles (the adoption record holds the blocks).
    std::fs::write(w.root.join("adopt.tf"), &review).unwrap();
    w.team_apply(&[]);
    // A rollback now would leave both owned by neither side: refused, rows
    // kept at A3, only Terraform state read (no plan capture).
    let (o, v) = w.adopt(&["--rollback"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert_eq!(v["error"]["code"], "AXINFRA_ADOPT_RELEASE_PENDING", "{v}");
    for id in ["bucket.assets", "queue.jobs"] {
        assert_eq!(refusal(&v, id).as_deref(), Some("AXINFRA_ADOPT_RELEASE_PENDING"), "{v}");
        assert!(outcome(&v, id)["refusal"]["message"].as_str().unwrap().contains("no longer in Terraform state"), "{v}");
        assert_eq!(w.row(id).unwrap()["adoption"]["step"], "A3");
    }
    assert!(v["planActions"].is_null(), "{v}");
    let (o, v) = w.adopt(&[]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!((to(&v, "bucket.assets"), to(&v, "queue.jobs")), ("A4".into(), "A4".into()), "{v}");
    assert!(v["planActions"].as_object().unwrap().values().all(|a| a.as_array().unwrap().iter().all(|x| x != "delete")), "{v}");

    // Step 5: zero change again; Axiom writes, removal protect.
    let (o, v) = w.adopt(&[]);
    assert!(o.status.success(), "{}", text(&o));
    for id in ["bucket.assets", "queue.jobs"] {
        assert_eq!(to(&v, id), "O", "{v}");
        let row = w.row(id).unwrap();
        // `writer` is omitted when it is `axiom` (the default).
        assert_eq!((row["writer"].as_str().unwrap_or("axiom"), row["removal"].as_str()), ("axiom", Some("protect")), "{row}");
        assert!(row["adoption"].is_null(), "{row}");
    }
    assert!(outcome(&v, "queue.jobs")["next"].as_str().unwrap().contains("never writes"), "{v}");
    assert_eq!(w.identities().await, before, "identity unchanged (ARN/URL, creation time)");
    assert_eq!(w.team_plan_exit(), 0, "Terraform holds neither and plans nothing");

    // C16-6 from O: release the bucket back to Terraform.
    let (o, v) = w.adopt(&["--release", BUCKET_ADDR]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(to(&v, "bucket.assets"), "A4", "{v}");
    let release = std::fs::read_to_string(v["reviewFile"].as_str().expect("release file")).unwrap();
    assert!(release.contains(&format!("import {{\n  to = {BUCKET_ADDR}\n  id = \"{}\"\n}}", w.bucket)), "{release}");
    // Before the team applies it: pending.
    let (o, v) = w.adopt(&["--release", BUCKET_ADDR]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert_eq!(v["error"]["code"], "AXINFRA_ADOPT_RELEASE_PENDING", "{v}");
    // The team restores the block and applies the import.
    w.write_main(true, false);
    std::fs::write(w.root.join("adopt.tf"), review.replace(&format!("removed {{\n  from = {BUCKET_ADDR}\n\n  lifecycle {{\n    destroy = false\n  }}\n}}\n"), "")).unwrap();
    std::fs::write(w.root.join("release.tf"), &release).unwrap();
    w.team_apply(&[]);
    let (o, v) = w.adopt(&["--release", BUCKET_ADDR]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(to(&v, "bucket.assets"), "T", "{v}");
    assert!(w.row("bucket.assets").is_none(), "Axiom forgot the bucket");
    let held = std::fs::read_to_string(&record).unwrap();
    assert!(!held.contains(BUCKET_ADDR) && held.contains(QUEUE_ADDR), "{held}");
    assert_eq!(w.team_plan_exit(), 0, "Terraform holds the bucket again with zero change");
    assert_eq!(w.identities().await, before, "nothing was recreated");
    let _ = std::fs::remove_dir_all(&w.project);
}

/// C16-6 from A2: `--rollback` deletes the read-only rows with no capture.
/// Then from A3 while Terraform still holds both (ADOPT-FIX): a state
/// capture is read and the rows are deleted.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs OpenTofu and Floci AWS"]
async fn c16_6_rollback_from_a2() {
    let w = World::new("cli-rollback");
    w.team_apply(&[]);
    let before = w.identities().await;
    w.adopt(&[]);
    let (_, v) = w.adopt(&[]);
    assert_eq!(to(&v, "bucket.assets"), "A2");
    let (o, v) = w.adopt(&["--rollback"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(v["planActions"].is_null(), "no capture for a rollback from A2: {v}");
    assert!(w.row("bucket.assets").is_none());
    assert_eq!(w.identities().await, before);
    assert_eq!(w.team_plan_exit(), 0, "Terraform still holds both, zero change");

    // From A3 (review file written, not applied by the team).
    for want in ["A1", "A2", "A3"] {
        let (o, v) = w.adopt(&[]);
        assert!(o.status.success(), "{}", text(&o));
        assert_eq!(to(&v, "bucket.assets"), want, "{v}");
    }
    let (o, v) = w.adopt(&["--rollback"]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!((to(&v, "bucket.assets"), to(&v, "queue.jobs")), ("T".into(), "T".into()), "{v}");
    assert!(w.row("bucket.assets").is_none() && w.row("queue.jobs").is_none());
    assert_eq!(w.identities().await, before);
    assert_eq!(w.team_plan_exit(), 0, "Terraform still holds both, zero change");
    let _ = std::fs::remove_dir_all(&w.project);
}
