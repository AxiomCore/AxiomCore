//! IF17 NATIVE-CLI: AWS `native` and `external native` through the CLI
//! (design contract SP-9; acceptance C17-7), against the Floci sandbox.
//!
//! The compiler accepts AWS Cloud Control types untyped (top-level
//! properties `lowerCamel`, nested keys verbatim; attributes are any
//! `Output<String>` the driver reads), and `external native` reads an AWS
//! type by its primary identifier (IF8 DC8-21 `origin: external`).
//!
//! * `aws_native_compiles_and_refuses_misuse` needs no emulator: `infra
//!   check`/`infra plan` shapes and the language refusals.
//! * `c17_7_aws_native_on_floci` (ignored by default) runs the C17-7
//!   lifecycle: create, read (no-op re-plan, no drift), `external native`
//!   read, a property change planned as `replace` with the
//!   `--allow-replace` risk, out-of-band delete reported as drift, removal
//!   deletes (idempotently when already gone). Run it under the emulator
//!   lock with `AXIOM_INFRA_ENGINE_DIR` set:
//!   `cargo test --test infra_native_cli -- --ignored`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use infra_aws::client::{Api, Endpoint, http_client};
use infra_aws::errors::{OpKind, Service};
use infra_signers::aws::{AwsCredentials, AwsIdentity};
use serde_json::{Value, json};

const QUEUE: &str = "axiom-cli-native-jobs";
const BUCKET: &str = "axiom-cli-native-assets";

struct Run {
    root: PathBuf,
    env: Vec<(String, String)>,
}

impl Run {
    fn new(dir: &Path) -> Self {
        let root = dir.to_path_buf();
        std::fs::create_dir_all(root.join(".home")).unwrap();
        Self { root, env: Vec::new() }
    }

    fn infra(&self) -> PathBuf {
        self.root.join("infra")
    }

    fn set(&mut self, k: &str, v: &str) {
        self.env.retain(|(n, _)| n != k);
        self.env.push((k.to_owned(), v.to_owned()));
    }

    fn axiom(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_axiom-cli"));
        cmd.current_dir(self.infra())
            .args(args)
            .env("CI", "true")
            .env("HOME", self.root.join(".home"))
            .env("NO_COLOR", "1")
            .env("AXIOM_TELEMETRY", "0")
            .env("AXIOM_NO_UPDATE_CHECK", "1")
            .env("AXIOM_CLOUD_URL", "http://invalid.invalid")
            .env_remove("DATABASE_URL")
            .env_remove("AXIOM_INFRA_GCP_ENDPOINT");
        for (k, _) in std::env::vars() {
            if k.starts_with("AWS_") {
                cmd.env_remove(k);
            }
        }
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        cmd.output().expect("run axiom")
    }

    fn write_infra(&self, source: &str) {
        let d = self.infra();
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
        std::fs::write(d.join("main.acore"), source).unwrap();
    }

    fn outputs(&self) -> String {
        std::fs::read_to_string(self.infra().join(".axiom/infrastructure/sandbox/outputs.json")).unwrap_or_default()
    }
}

fn json_of(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!("not JSON ({e}): stdout={} stderr={}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    })
}

fn code(out: &Output) -> String {
    let j = json_of(out);
    j["error"]["code"].as_str().or_else(|| j["code"].as_str()).unwrap_or_default().to_owned()
}

fn describe(out: &Output) -> String {
    format!("rc={:?}\nstdout={}\nstderr={}", out.status.code(), String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

fn ok(out: &Output, what: &str) {
    assert!(out.status.success(), "{what}: {}", describe(out));
}

/// The plan action of `id`.
fn action(j: &Value, id: &str) -> Value {
    j["actions"].as_array().unwrap_or_else(|| panic!("no actions: {j}")).iter().find(|a| a["resource"] == id).cloned().unwrap_or_else(|| panic!("no action for {id}: {j}"))
}

/// The C17-7 project: a queue and (optionally) a bucket as AWS natives, an
/// optional `external native` of an existing queue, and outputs of their
/// attributes.
fn project(visibility: u32, bucket: bool, legacy: Option<&str>) -> String {
    let mut s = String::from(
        "project(id: \"shop.infra\", version: \"1.0.0\")\n\
         provider cloud(kind: ProviderKind.aws, default: true)\n\
         environment sandbox(mode: EnvironmentMode.emulated)\n",
    );
    s.push_str(&format!(
        "native jobs(on: Providers.cloud, type: \"AWS::SQS::Queue\", properties: {{queueName: \"{QUEUE}\", visibilityTimeout: {visibility}}}, removal: RemovalPolicy.destroy)\n\
         output jobsUrl(value: Natives.jobs.identifier)\n"
    ));
    if bucket {
        s.push_str(&format!(
            "native assets(on: Providers.cloud, type: \"AWS::S3::Bucket\", properties: {{bucketName: \"{BUCKET}\", versioningConfiguration: {{Status: \"Enabled\"}}}}, removal: RemovalPolicy.destroy)\n"
        ));
    }
    if let Some(id) = legacy {
        s.push_str(&format!(
            "external native legacy(on: Providers.cloud, type: \"AWS::SQS::Queue\", id: \"{id}\")\n\
             output legacyName(value: Natives.legacy.queueName)\n"
        ));
    }
    s
}

#[test]
fn aws_native_compiles_and_refuses_misuse() {
    let base = std::env::temp_dir().join(format!("native-cli-lang-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let run = Run::new(&base);

    // Accepted: the plan carries native rows with their type, the external
    // row with `origin: external` and no properties.
    run.write_infra(&project(30, true, Some("https://sqs.eu-west-2.amazonaws.com/000000000000/legacy")));
    let out = run.axiom(&["infra", "check", "--json"]);
    ok(&out, "check");
    let out = run.axiom(&["infra", "build", "--json"]);
    ok(&out, "build");
    // `infra build` writes `<name>.plan.json` next to the package.
    let mut plan = String::new();
    let mut stack = vec![run.infra()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().is_some_and(|n| n.to_string_lossy().ends_with(".plan.json")) {
                plan = std::fs::read_to_string(&p).unwrap();
            }
        }
    }
    let plan: Value = serde_json::from_str(&plan).unwrap_or_else(|e| panic!("plan.json ({e}): {plan}"));
    let rows = plan["resources"].as_array().unwrap();
    let row = |id: &str| rows.iter().find(|r| r["id"] == id).cloned().unwrap_or_else(|| panic!("no {id}: {plan}"));
    let jobs = row("native.jobs");
    assert_eq!(jobs["kind"], "native");
    assert_eq!(jobs["nativeType"], "AWS::SQS::Queue");
    assert_eq!(jobs["removal"], "destroy");
    let names: Vec<&str> = jobs["properties"].as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["queueName", "visibilityTimeout"]);
    let assets = row("native.assets");
    assert_eq!(
        assets["properties"][1],
        json!({"name": "versioningConfiguration", "value": {"record": [{"name": "Status", "value": {"string": "Enabled"}}]}}),
        "nested keys verbatim"
    );
    let legacy = row("native.legacy");
    assert_eq!(legacy["origin"], json!({"kind": "external", "id": {"string": "https://sqs.eu-west-2.amazonaws.com/000000000000/legacy"}}), "{legacy}");
    assert!(legacy["properties"].as_array().is_none_or(|p| p.is_empty()), "{legacy}");
    assert_eq!(legacy["removal"], "retain");

    // Refused: PascalCase property name (AIN247), a GCP provider (AIN200),
    // liveOnly on AWS (AIN248), a non-integer number (AIN123), external
    // native of a SaaS type (AIN112), nested attribute access (AIN142).
    for (source, want) in [
        ("native q(on: Providers.cloud, type: \"AWS::SQS::Queue\", properties: {QueueName: \"x\"})", "AIN247"),
        ("native q(on: Providers.cloud, type: \"AWS::SQS::Queue\", properties: {queueName: \"x\"}, liveOnly: true)", "AIN248"),
        ("native q(on: Providers.cloud, type: \"AWS::SQS::Queue\", properties: {delaySeconds: 1.5})", "AIN123"),
        ("external native q(on: Providers.cloud, type: \"Stripe::WebhookEndpoint\", id: \"we_1\")", "AIN112"),
        (
            "native q(on: Providers.cloud, type: \"AWS::SQS::Queue\", properties: {})\noutput o(value: Natives.q.arn.x)",
            "AIN142",
        ),
        ("provider g(kind: ProviderKind.gcp)\nnative q(on: Providers.g, type: \"AWS::SQS::Queue\", properties: {})", "AIN200"),
    ] {
        run.write_infra(&format!(
            "project(id: \"shop.infra\", version: \"1.0.0\")\nprovider cloud(kind: ProviderKind.aws, default: true)\nenvironment sandbox(mode: EnvironmentMode.emulated)\n{source}\n"
        ));
        let out = run.axiom(&["infra", "check", "--json"]);
        assert!(!out.status.success(), "{source}: {}", describe(&out));
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(text.contains(want), "{source}: want {want}: {text}");
    }
    let _ = std::fs::remove_dir_all(&base);
}

fn cc_api(endpoint: &str, region: &str, account: &str) -> Api {
    let id = AwsIdentity::from_credentials(AwsCredentials::from_static("test", "test").unwrap());
    Api::new(http_client(), id, Endpoint::Custom(endpoint.to_owned()), region, account)
}

async fn cc_get(api: &Api, t: &str, ident: &str) -> Option<Value> {
    match api.json(Service::CloudControl, "GetResource", json!({"TypeName": t, "Identifier": ident}), OpKind::Read).await {
        Ok(v) => Some(serde_json::from_str(v.pointer("/ResourceDescription/Properties").unwrap().as_str().unwrap()).unwrap()),
        Err(e) => {
            assert_eq!(e.category, infra_model::driver::ErrorCategory::NotFound, "{e:?}");
            None
        }
    }
}

#[test]
#[ignore = "needs the Floci AWS emulator (AXIOM_INFRA_ENGINE_DIR) and the emulator lock"]
fn c17_7_aws_native_on_floci() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let base = std::env::var("NATIVECLI_RUN_DIR").map(PathBuf::from).unwrap_or_else(|_| std::env::temp_dir().join("native-cli-floci"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let mut run = Run::new(&base);
    if let Ok(d) = std::env::var("AXIOM_INFRA_ENGINE_DIR") {
        run.set("AXIOM_INFRA_ENGINE_DIR", &d);
    }
    run.write_infra(&project(30, true, None));

    let out = run.axiom(&["infra", "sandbox", "up", "--env", "sandbox", "--json"]);
    ok(&out, "sandbox up");
    let up = json_of(&out);
    let engine = up["engines"].as_array().unwrap().iter().find(|e| e["provider"] == "aws").cloned().expect("aws engine");
    let api = cc_api(engine["endpoint"].as_str().unwrap(), engine["region"].as_str().unwrap(), engine["accountId"].as_str().unwrap_or("000000000000"));

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // 1. Create through Cloud Control.
        let out = run.axiom(&["infra", "plan", "--env", "sandbox", "--json"]);
        ok(&out, "plan 1");
        let j = json_of(&out);
        assert_eq!(action(&j, "native.jobs")["action"], "create", "{j}");
        assert_eq!(action(&j, "native.assets")["action"], "create", "{j}");
        let out = run.axiom(&["infra", "apply", "--env", "sandbox", "--json"]);
        ok(&out, "apply 1");
        let outputs = run.outputs();
        let ov: Value = serde_json::from_str(&outputs).unwrap_or_else(|e| panic!("outputs.json ({e}): {outputs}"));
        let url = ov.to_string();
        let queue_url = url
            .split('"')
            .find(|s| s.ends_with(&format!("/{QUEUE}")))
            .unwrap_or_else(|| panic!("jobsUrl output: {outputs}"))
            .to_owned();
        let q = rt.block_on(cc_get(&api, "AWS::SQS::Queue", &queue_url)).expect("queue exists");
        assert_eq!(q["VisibilityTimeout"], 30, "{q}");
        assert!(rt.block_on(cc_get(&api, "AWS::S3::Bucket", BUCKET)).is_some(), "bucket exists");

        // 2. Read: re-plan is a no-op, drift is clean.
        let out = run.axiom(&["infra", "plan", "--env", "sandbox", "--json"]);
        ok(&out, "plan 2");
        let j = json_of(&out);
        for a in j["actions"].as_array().unwrap() {
            assert_eq!(a["action"], "noop", "{a}");
        }
        let out = run.axiom(&["infra", "drift", "--env", "sandbox", "--json"]);
        assert_eq!(out.status.code(), Some(0), "drift clean: {}", describe(&out));

        // 3. `external native` reads the queue (no write), its attribute
        //    resolves an output.
        run.write_infra(&project(30, true, Some(&queue_url)));
        let out = run.axiom(&["infra", "plan", "--env", "sandbox", "--json"]);
        ok(&out, "plan external");
        let j = json_of(&out);
        assert_eq!(action(&j, "native.legacy")["action"], "read", "{j}");
        assert_eq!(action(&j, "native.jobs")["action"], "noop", "{j}");
        let out = run.axiom(&["infra", "apply", "--env", "sandbox", "--json"]);
        ok(&out, "apply external");
        assert!(run.outputs().contains(&format!("\"{QUEUE}\"")), "legacyName output: {}", run.outputs());
        let q = rt.block_on(cc_get(&api, "AWS::SQS::Queue", &queue_url)).expect("queue still exists");
        assert_eq!(q["VisibilityTimeout"], 30, "the external read wrote nothing: {q}");

        // 4. A property change plans `replace` with the `--allow-replace`
        //    risk (Cloud Control is never asked to update).
        run.write_infra(&project(60, true, None));
        let out = run.axiom(&["infra", "plan", "--env", "sandbox", "--json"]);
        ok(&out, "plan replace");
        let j = json_of(&out);
        let a = action(&j, "native.jobs");
        assert_eq!(a["action"], "replace", "{a}");
        assert_eq!(a["changed"], json!(["visibilityTimeout"]), "{a}");
        let risk = j["risks"].as_array().unwrap().iter().find(|r| r["resource"] == "native.jobs" && r["class"] == "replace").cloned();
        assert_eq!(risk.as_ref().and_then(|r| r["flag"].as_str()), Some("--allow-replace"), "{j}");
        assert_eq!(action(&j, "native.assets")["action"], "noop");
        let out = run.axiom(&["infra", "apply", "--env", "sandbox", "--allow-replace", "--json"]);
        ok(&out, "apply replace");
        let q = rt.block_on(cc_get(&api, "AWS::SQS::Queue", &queue_url)).expect("replaced queue");
        assert_eq!(q["VisibilityTimeout"], 60, "{q}");
        let out = run.axiom(&["infra", "plan", "--env", "sandbox", "--json"]);
        ok(&out, "plan after replace");
        for a in json_of(&out)["actions"].as_array().unwrap() {
            assert_eq!(a["action"], "noop", "{a}");
        }

        // 5. Out-of-band delete is drift; removing the declaration then
        //    deletes idempotently (already gone).
        rt.block_on(api.json(Service::CloudControl, "DeleteResource", json!({"TypeName": "AWS::S3::Bucket", "Identifier": BUCKET}), OpKind::Delete))
            .expect("oob delete");
        let out = run.axiom(&["infra", "drift", "--env", "sandbox", "--json"]);
        assert_eq!(out.status.code(), Some(2), "drift reports the missing bucket: {}", describe(&out));
        assert!(String::from_utf8_lossy(&out.stdout).contains("native.assets"), "{}", describe(&out));
        run.write_infra(&project(60, false, None));
        let out = run.axiom(&["infra", "plan", "--env", "sandbox", "--json"]);
        ok(&out, "plan removal (gone)");
        assert_eq!(action(&json_of(&out), "native.assets")["action"], "delete");
        let out = run.axiom(&["infra", "apply", "--env", "sandbox", "--json"]);
        ok(&out, "apply removal (gone)");

        // 6. Removing the queue's declaration deletes it; the external read
        //    of the deleted queue is then refused (Axiom never creates it).
        run.write_infra(
            "project(id: \"shop.infra\", version: \"1.0.0\")\nprovider cloud(kind: ProviderKind.aws, default: true)\nenvironment sandbox(mode: EnvironmentMode.emulated)\n",
        );
        let out = run.axiom(&["infra", "apply", "--env", "sandbox", "--json"]);
        ok(&out, "apply removal");
        assert!(rt.block_on(cc_get(&api, "AWS::SQS::Queue", &queue_url)).is_none(), "queue deleted");
        let out = run.axiom(&["infra", "apply", "--env", "sandbox", "--json"]);
        ok(&out, "re-apply after removal");
        run.write_infra(&format!(
            "project(id: \"shop.infra\", version: \"1.0.0\")\nprovider cloud(kind: ProviderKind.aws, default: true)\nenvironment sandbox(mode: EnvironmentMode.emulated)\n\
             external native legacy(on: Providers.cloud, type: \"AWS::SQS::Queue\", id: \"{queue_url}\")\noutput legacyName(value: Natives.legacy.queueName)\n"
        ));
        let out = run.axiom(&["infra", "apply", "--env", "sandbox", "--json"]);
        let text = describe(&out);
        assert!(!out.status.success() || text.contains("was not found"), "missing external: {text}");
        assert!(text.contains("not found") || code(&out) == "AXINFRA_EXTERNAL_MISSING", "{text}");
    }));
    let out = run.axiom(&["infra", "sandbox", "down", "--env", "sandbox", "--json"]);
    eprintln!("sandbox down: {}", describe(&out));
    if let Err(p) = outcome {
        std::panic::resume_unwind(p);
    }
}
