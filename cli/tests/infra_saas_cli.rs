//! IF17 SAAS-CRED: SaaS providers through the CLI, against the loopback
//! vendor fakes of `infra-saas` (design contract SP-3, SP-4, SP-8; acceptance
//! C17-1, C17-2, C17-5 and C17-6).
//!
//! The CLI under test is built with the test feature `infra-saas-fake`, so a
//! SaaS binding calls the fake named by `AXIOM_INFRA_SAAS_FAKE_<VENDOR>` and
//! never a real vendor (a missing variable fails closed). Every credential is
//! a synthetic canary; no vendor account or key is used.
//!
//! * The tests without an emulator check the SP-8 refusals and the link
//!   step: each refusal happens before any sandbox, engine or vendor call.
//! * `c17_1_c17_2_c17_6_on_floci` (ignored by default) runs the Stripe
//!   webhook lifecycle with the AWS sandbox (Floci) holding the secret rows.
//!   Run it under the emulator lock with `AXIOM_INFRA_ENGINE_DIR` set:
//!   `cargo test --features infra-saas-fake --test infra_saas_cli -- --ignored`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use infra_saas::fake::stripe::StripeFake;
use infra_saas::fake::{FakeServer, Fault};
use serde_json::Value;

/// The provider credential (a Stripe test-mode key shape).
const CREDENTIAL: &str = "sk_test_SYNTHETIC_SAASCRED_CREDENTIAL_CANARY";
/// A live-mode key, refused in an emulated environment.
const LIVE_CREDENTIAL: &str = "sk_live_SYNTHETIC_SAASCRED_CREDENTIAL_CANARY";
/// Prefix of every signing secret the fake returns.
const SIGNING_MARK: &str = "SYNTHETIC_SAASCRED_SIGNING_CANARY_";

const BINDINGS: &str = "format = \"axiom-secret-bindings/v1\"\n\n\
[environments.sandbox.secrets.stripeTestKey]\nsource = \"environment\"\nkey = \"SAASCRED_STRIPE_KEY\"\n\n\
[environments.sandbox.secrets.stripeWebhook]\nsource = \"dotenv\"\nfile = \"webhook.env\"\nkey = \"STRIPE_WEBHOOK_SECRET\"\n";

struct Run {
    root: PathBuf,
    /// Every stdout and stderr of the CLI, for the secret scan.
    transcripts: Vec<String>,
    env: Vec<(String, String)>,
}

impl Run {
    fn new(dir: &Path) -> Self {
        let root = dir.to_path_buf();
        std::fs::create_dir_all(root.join(".home")).unwrap();
        Self { root, transcripts: Vec::new(), env: Vec::new() }
    }

    fn infra(&self) -> PathBuf {
        self.root.join("infra")
    }

    fn backend(&self) -> PathBuf {
        self.root.join("backend")
    }

    fn set(&mut self, k: &str, v: &str) {
        self.env.retain(|(n, _)| n != k);
        self.env.push((k.to_owned(), v.to_owned()));
    }

    fn axiom(&mut self, args: &[&str]) -> Output {
        self.axiom_in(&self.infra(), args)
    }

    fn axiom_in(&mut self, dir: &Path, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_axiom-cli"));
        cmd.current_dir(dir)
            .args(args)
            .env("CI", "true")
            .env("HOME", self.root.join(".home"))
            .env("NO_COLOR", "1")
            .env("AXIOM_TELEMETRY", "0")
            .env("AXIOM_NO_UPDATE_CHECK", "1")
            .env("AXIOM_CLOUD_URL", "http://invalid.invalid")
            .env_remove("DATABASE_URL")
            .env_remove("AXIOM_INFRA_GCP_ENDPOINT")
            .env_remove("AXIOM_INFRA_SAAS_FAKE_STRIPE")
            .env_remove("SAASCRED_STRIPE_KEY");
        for (k, _) in std::env::vars() {
            if k.starts_with("AWS_") {
                cmd.env_remove(k);
            }
        }
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("run axiom");
        let text = format!("$ axiom {}\n{}\n{}", args.join(" "), String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        self.transcripts.push(text);
        out
    }

    fn write_infra(&self, source: &str) {
        let d = self.infra();
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n\n[projects.backend]\npath = \"../backend\"\nkind = \"backend\"\n").unwrap();
        std::fs::write(d.join("main.acore"), source).unwrap();
        std::fs::write(d.join("AxiomSecrets.toml"), BINDINGS).unwrap();
    }

    fn write_backend(&self, import: bool) {
        let d = self.backend();
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("AxiomDeps.toml"),
            "type = \"backend\"\ntargets = [\"server\"]\n\n[packages.infra]\nartifact = \"../infra/.axiom/contracts/infra.axiom\"\nname = \"pay.infra\"\nkind = \"infrastructure\"\nversion = \"1.0.0\"\n",
        )
        .unwrap();
        let secret = if import { "secret stripe(from: Infra.Secrets.stripeTestKey)\n" } else { "" };
        std::fs::write(
            d.join("main.acore"),
            format!(
                "project(id: \"pay.backend\", version: \"1.0.0\")\nuse infrastructure Infra from \"infra\"\n{secret}\nmodel Ping {{ ok: Bool }}\n\naction ping(kind: ActionKind.query, input: Models.Ping, output: Models.Ping) {{\n  managed {{ return {{ok: true}} }}\n}}\n"
            ),
        )
        .unwrap();
    }

    /// Every file under the run directory except the sink's own dotenv file
    /// and its counters, plus every CLI transcript: none may hold `needle`.
    fn assert_absent(&self, needle: &str) {
        let mut hits = Vec::new();
        for t in &self.transcripts {
            if t.contains(needle) {
                hits.push(format!("transcript: {}", t.lines().next().unwrap_or("")));
            }
        }
        let sink = self.infra().join("webhook.env");
        let mut stack = vec![self.root.clone()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                let Ok(ft) = e.file_type() else { continue };
                if ft.is_dir() {
                    stack.push(p);
                } else if ft.is_file() && p != sink {
                    if let Ok(bytes) = std::fs::read(&p) {
                        if bytes.windows(needle.len()).any(|w| w == needle.as_bytes()) {
                            hits.push(p.display().to_string());
                        }
                    }
                }
            }
        }
        assert!(hits.is_empty(), "`{needle}` found in: {hits:#?}");
    }
}

fn json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!("not JSON ({e}): stdout={} stderr={}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    })
}

fn code(out: &Output) -> String {
    let j = json(out);
    j["error"]["code"].as_str().or_else(|| j["code"].as_str()).unwrap_or_default().to_owned()
}

fn describe(out: &Output) -> String {
    format!("rc={:?}\nstdout={}\nstderr={}", out.status.code(), String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

/// GitHub webhook, Stripe credential: the SP-8 projects.
fn github_project(live_only: bool) -> String {
    format!(
        r#"project(id: "pay.infra", version: "1.0.0")
module pay.infra

provider code(kind: ProviderKind.github)

environment sandbox(mode: EnvironmentMode.emulated)

native ci(on: Providers.code, type: "GitHub::RepositoryWebhook", {}properties: {{
  repository: "example/shop",
  url: "https://ci.example.com/hooks/github",
  events: ["push"],
  active: true,
  contentType: "json",
}})
"#,
        if live_only { "liveOnly: true, " } else { "" }
    )
}

/// Stripe webhook with a sink and a credential, secrets on AWS, and a
/// workload whose backend may import the credential.
fn stripe_project(url: &str, events: &[&str], hook: bool) -> String {
    let events = events.iter().map(|e| format!("\"{e}\"")).collect::<Vec<_>>().join(", ");
    let hook = if hook {
        format!(
            r#"native hook(on: Providers.pay, type: "Stripe::WebhookEndpoint", properties: {{
  url: "{url}",
  enabledEvents: [{events}],
  signingSecretTo: Secrets.stripeWebhook,
}})

output hookId(value: Natives.hook.id)
"#
        )
    } else {
        String::new()
    };
    format!(
        r#"project(id: "pay.infra", version: "1.0.0")
module pay.infra

provider cloud(kind: ProviderKind.aws, default: true)
provider pay(kind: ProviderKind.stripe)

environment sandbox(mode: EnvironmentMode.emulated) {{
  provider pay(credential: Secrets.stripeTestKey)
}}

secret stripeTestKey(purpose: SecretPurpose.authenticateHttp)
secret stripeWebhook(purpose: SecretPurpose.verifyToken)

workload api(backend: "backend", runtime: WorkloadRuntime.container, ingress: Ingress.public)

{hook}"#
    )
}

// ---------------------------------------------------------------------------
// C17-5: sandbox classes, before any engine starts

#[test]
fn c17_5_unsupported_vendor_without_live_only_fails_before_any_engine() {
    let dir = tempfile::tempdir().unwrap();
    let mut run = Run::new(dir.path());
    run.write_infra(&github_project(false));
    for args in [&["infra", "plan", "--env", "sandbox", "--json"][..], &["infra", "sandbox", "up", "--env", "sandbox", "--json"][..]] {
        let out = run.axiom(args);
        assert_eq!(code(&out), "AXINFRA_SANDBOX_CLASS", "{args:?}: {}", describe(&out));
        let msg = json(&out)["error"]["message"].as_str().unwrap_or_default().to_owned();
        assert!(msg.contains("native.ci") && msg.contains("liveOnly"), "{msg}");
    }
    assert!(!run.infra().join(".axiom/infrastructure/sandboxes").exists(), "no sandbox was prepared");
}

#[test]
fn c17_5_live_only_rows_are_skipped_and_listed() {
    let dir = tempfile::tempdir().unwrap();
    let mut run = Run::new(dir.path());
    run.write_infra(&github_project(true));
    let out = run.axiom(&["infra", "plan", "--env", "sandbox", "--json"]);
    assert!(out.status.success(), "{}", describe(&out));
    let j = json(&out);
    assert_eq!(j["actions"], serde_json::json!([]), "{j}");
    assert_eq!(j["skipped"], serde_json::json!([{"resource": "native.ci", "nativeType": "GitHub::RepositoryWebhook", "reason": "skipped (liveOnly)"}]));
    let text = run.axiom(&["infra", "plan", "--env", "sandbox"]);
    assert!(String::from_utf8_lossy(&text.stdout).contains("skipped (liveOnly)"), "{}", describe(&text));
}

#[test]
fn c17_5_reference_to_a_skipped_row_is_a_compile_error() {
    let dir = tempfile::tempdir().unwrap();
    let mut run = Run::new(dir.path());
    let source = github_project(true).replace("provider code(", "provider pay(kind: ProviderKind.stripe)\nprovider code(")
        + "\nnative hook(on: Providers.pay, type: \"Stripe::WebhookEndpoint\", properties: {url: $\"https://ci.example.com/{Natives.ci.id}\", enabledEvents: [\"invoice.paid\"]})\n";
    run.write_infra(&source);
    let out = run.axiom(&["infra", "plan", "--env", "sandbox", "--json"]);
    assert!(!out.status.success());
    assert!(format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)).contains("AIN249"), "{}", describe(&out));
}

/// A Stripe fake serving on a runtime of its own while the test thread runs
/// the CLI.
fn stripe_fake() -> (tokio::runtime::Runtime, FakeServer, StripeFake) {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let fake = StripeFake::new(SIGNING_MARK);
    let server = rt.block_on(FakeServer::start(fake.clone())).unwrap();
    (rt, server, fake)
}

#[test]
fn c17_5_stripe_live_key_in_emulated_is_refused_before_any_call() {
    let (_rt, server, _fake) = stripe_fake();
    let dir = tempfile::tempdir().unwrap();
    let mut run = Run::new(dir.path());
    run.write_infra(&stripe_project("https://api.example.com/webhooks/stripe", &["invoice.paid"], true));
    run.write_backend(false);
    run.set("AXIOM_INFRA_SAAS_FAKE_STRIPE", server.url());
    run.set("SAASCRED_STRIPE_KEY", LIVE_CREDENTIAL);
    let out = run.axiom(&["infra", "plan", "--env", "sandbox", "--json"]);
    assert_eq!(code(&out), "AXINFRA_CREDENTIALS", "{}", describe(&out));
    let msg = json(&out)["error"]["message"].as_str().unwrap_or_default().to_owned();
    assert!(msg.starts_with("credential for provider stripe ") && msg.contains("VendorTestModeRequired"), "{msg}");
    assert!(server.calls().is_empty(), "no HTTP call: {:?}", server.calls());
    // Before the sandbox: the error is the credential's, not a missing sandbox.
    assert!(!run.infra().join(".axiom/infrastructure/sandboxes").exists());
    // A missing variable fails closed, naming the setting, never the value.
    run.env.retain(|(k, _)| k != "SAASCRED_STRIPE_KEY");
    let out = run.axiom(&["infra", "plan", "--env", "sandbox", "--json"]);
    assert_eq!(code(&out), "AXINFRA_CREDENTIALS", "{}", describe(&out));
    assert!(json(&out)["error"]["message"].as_str().unwrap_or_default().contains("SAASCRED_STRIPE_KEY, which is not set"));
    // This test build never calls a real vendor: no fake named, no binding.
    run.set("SAASCRED_STRIPE_KEY", CREDENTIAL);
    run.env.retain(|(k, _)| k != "AXIOM_INFRA_SAAS_FAKE_STRIPE");
    let out = run.axiom(&["infra", "plan", "--env", "sandbox", "--json"]);
    assert_eq!(code(&out), "AXINFRA_PROVIDER_UNBOUND", "{}", describe(&out));
    assert!(server.calls().is_empty());
    run.assert_absent("SYNTHETIC_SAASCRED_CREDENTIAL_CANARY");
}

// ---------------------------------------------------------------------------
// C17-6: declaring a credential grants nothing

#[test]
fn c17_6_the_link_step_binds_the_credential_only_when_imported() {
    let dir = tempfile::tempdir().unwrap();
    let mut run = Run::new(dir.path());
    run.write_infra(&stripe_project("https://api.example.com/webhooks/stripe", &["invoice.paid"], true));
    run.write_backend(false);
    let out = run.axiom(&["infra", "link", "--env", "sandbox", "--json"]);
    assert!(out.status.success(), "{}", describe(&out));
    let without = String::from_utf8_lossy(&out.stdout).to_string();
    let records = link_records(&run.infra());
    assert!(!records.contains("stripeTestKey"), "no import, no binding: {records}");
    assert!(!without.contains("stripeTestKey"), "{without}");
    run.write_backend(true);
    let out = run.axiom(&["infra", "link", "--env", "sandbox", "--json"]);
    assert!(out.status.success(), "{}", describe(&out));
    let records = link_records(&run.infra());
    assert!(records.contains("stripeTestKey"), "the import is requested: {records}");
}

/// Every link record of the infrastructure project, concatenated.
fn link_records(infra: &Path) -> String {
    let mut out = String::new();
    let mut stack = vec![infra.join(".axiom")];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n == "link.json") {
                out.push_str(&std::fs::read_to_string(&p).unwrap_or_default());
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// C17-1, C17-2, C17-6 through the CLI with the AWS sandbox (Floci)

/// The lifecycle project: the Stripe project without the workload. (With a
/// workload, every changed infrastructure source makes the plan-mode link
/// step refuse the applied outputs as stale (AIN311) until an apply, which
/// runs that same link step; C17-6 therefore runs on its own project where
/// only the backend changes.)
fn lifecycle(url: &str, events: &[&str], hook: bool) -> String {
    stripe_project(url, events, hook).replace("workload api(backend: \"backend\", runtime: WorkloadRuntime.container, ingress: Ingress.public)\n", "")
}

#[test]
#[ignore = "needs the Floci AWS emulator (AXIOM_INFRA_ENGINE_DIR) and the emulator lock"]
fn c17_1_c17_2_c17_6_on_floci() {
    let (_rt, server, fake) = stripe_fake();
    server.require_bearer(CREDENTIAL);
    let base = std::env::var("SAASCRED_RUN_DIR").map(PathBuf::from).unwrap_or_else(|_| std::env::temp_dir().join("saascred-floci"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let mut run = Run::new(&base);
    if let Ok(d) = std::env::var("AXIOM_INFRA_ENGINE_DIR") {
        run.set("AXIOM_INFRA_ENGINE_DIR", &d);
    }
    run.set("AXIOM_INFRA_SAAS_FAKE_STRIPE", server.url());
    run.set("SAASCRED_STRIPE_KEY", CREDENTIAL);
    const URL1: &str = "https://api-k3f9qa2m.fixture.axiom.run/webhooks/stripe";
    const URL2: &str = "https://api-7hz0c1pd.fixture.axiom.run/webhooks/stripe";
    run.write_infra(&lifecycle(URL1, &["checkout.session.completed"], true));
    run.write_backend(false);
    let ax = |run: &mut Run, args: &[&str]| run.axiom(args);
    let ok = |out: &Output, what: &str| assert!(out.status.success(), "{what}: {}", describe(out));

    let out = ax(&mut run, &["infra", "sandbox", "up", "--env", "sandbox", "--json"]);
    ok(&out, "sandbox up");
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Apply: one endpoint with the resolved URL and the owner marker; the
        // signing secret lands in the sink and nowhere else.
        run.set("RUST_LOG", "trace");
        let out = ax(&mut run, &["infra", "apply", "--env", "sandbox", "--json"]);
        run.env.retain(|(k, _)| k != "RUST_LOG");
        ok(&out, "apply 1");
        let eps = fake.endpoints();
        assert_eq!(eps.len(), 1, "{eps:?}");
        let id = eps[0]["id"].as_str().unwrap().to_owned();
        assert_eq!(eps[0]["url"], URL1);
        assert!(eps[0]["metadata"]["axiom_owner"].as_str().is_some_and(|s| !s.is_empty()), "{:?}", eps[0]);
        assert_eq!(server.mutating_calls(), vec!["POST /v1/webhook_endpoints"]);
        let secret = fake.secret_of(&id).expect("signing secret");
        assert!(secret.starts_with(&format!("whsec_{SIGNING_MARK}")), "fake signing secret shape");
        let sink = std::fs::read_to_string(run.infra().join("webhook.env")).unwrap();
        assert!(sink.contains(&secret), "the sink holds the signing secret");
        let state = state_text(&run.infra());
        assert!(state.contains("sinkVersion"), "state keeps the sink version");
        let outputs = std::fs::read_to_string(run.infra().join(".axiom/infrastructure/sandbox/outputs.json")).unwrap_or_default();
        assert!(outputs.contains(&id), "hookId output: {outputs}");

        // Re-apply: no mutating call.
        server.clear_calls();
        let out = ax(&mut run, &["infra", "apply", "--env", "sandbox", "--json"]);
        ok(&out, "re-apply");
        assert!(server.mutating_calls().is_empty(), "{:?}", server.mutating_calls());

        // enabledEvents change: updated in place.
        run.write_infra(&lifecycle(URL1, &["checkout.session.completed", "invoice.paid"], true));
        server.clear_calls();
        let out = ax(&mut run, &["infra", "plan", "--env", "sandbox", "--json"]);
        ok(&out, "plan events");
        let j = json(&out);
        let a = j["actions"].as_array().unwrap().iter().find(|a| a["resource"] == "native.hook").cloned().unwrap();
        assert_eq!(a["action"], "update", "{a}");
        let out = ax(&mut run, &["infra", "apply", "--env", "sandbox", "--json"]);
        ok(&out, "apply events");
        assert_eq!(server.mutating_calls(), vec![format!("POST /v1/webhook_endpoints/{id}")]);
        assert_eq!(fake.endpoints().len(), 1);

        // URL change (the workload URL moved): updated in place.
        run.write_infra(&lifecycle(URL2, &["checkout.session.completed", "invoice.paid"], true));
        server.clear_calls();
        let out = ax(&mut run, &["infra", "apply", "--env", "sandbox", "--json"]);
        ok(&out, "apply url");
        assert_eq!(server.mutating_calls(), vec![format!("POST /v1/webhook_endpoints/{id}")]);
        assert_eq!(fake.endpoint(&id).unwrap()["url"], URL2);

        // Removing the declaration deletes the endpoint.
        run.write_infra(&lifecycle(URL2, &[], false));
        server.clear_calls();
        let out = ax(&mut run, &["infra", "apply", "--env", "sandbox", "--json"]);
        ok(&out, "apply removal");
        assert_eq!(server.mutating_calls(), vec![format!("DELETE /v1/webhook_endpoints/{id}")]);
        assert!(fake.endpoints().is_empty());

        // A lost create response replays by idempotency key: one endpoint.
        run.write_infra(&lifecycle(URL1, &["checkout.session.completed"], true));
        server.clear_calls();
        server.inject("POST /v1/webhook_endpoints", Fault::LostResponse);
        let out = ax(&mut run, &["infra", "apply", "--env", "sandbox", "--json"]);
        ok(&out, "apply after lost create");
        let posts: Vec<_> = server.requests().into_iter().filter(|r| r.key() == "POST /v1/webhook_endpoints").collect();
        assert_eq!(posts.len(), 2, "retried once");
        assert_eq!(posts[0].idempotency_key(), posts[1].idempotency_key());
        assert_eq!(fake.endpoints().len(), 1, "one endpoint");
        let id2 = fake.endpoints()[0]["id"].as_str().unwrap().to_owned();
        let secret2 = fake.secret_of(&id2).unwrap();
        assert!(std::fs::read_to_string(run.infra().join("webhook.env")).unwrap().contains(&secret2));

        // C17-2: neither the credential nor any signing secret is anywhere
        // else (plan, change sets, state, outputs, fidelity, logs, stdout,
        // stderr including the trace-level run).
        run.assert_absent("SYNTHETIC_SAASCRED_CREDENTIAL_CANARY");
        run.assert_absent(SIGNING_MARK);
        // The fake saw the credential only as the bearer header.
        assert!(server.requests().iter().all(|r| r.bearer() == Some(CREDENTIAL)));
    }));
    let out = ax(&mut run, &["infra", "sandbox", "down", "--env", "sandbox", "--json"]);
    eprintln!("sandbox down: {}", describe(&out));
    if let Err(p) = outcome {
        std::panic::resume_unwind(p);
    }

    // C17-6 on a project with a workload: importing the credential into the
    // backend widens the workload's authority, and the change set says so.
    let mut run2 = Run::new(&base.join("c17-6"));
    run2.env = run.env.clone();
    run2.write_infra(&stripe_project(URL1, &["checkout.session.completed"], true));
    run2.write_backend(false);
    // A backend import needs a version of the secret in the sandbox (AIN342):
    // a seed with a synthetic value (not the provider credential canary).
    std::fs::create_dir_all(run2.infra().join("seeds")).unwrap();
    std::fs::write(
        run2.infra().join("seeds/secret.stripeTestKey.seed.json"),
        r#"{"format":"axiom-infrastructure-seed/v1","resource":"secret.stripeTestKey","operations":[{"op":"value","text":"seeded-sandbox-value"}]}"#,
    )
    .unwrap();
    let run = &mut run2;
    let out = ax(run, &["infra", "link", "--env", "sandbox", "--json"]);
    ok(&out, "link (c17-6)");
    let out = ax(run, &["infra", "sandbox", "up", "--env", "sandbox", "--json"]);
    ok(&out, "sandbox up (c17-6)");
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let out = ax(run, &["infra", "apply", "--env", "sandbox", "--json"]);
        ok(&out, "apply (c17-6)");
        // C17-6: importing the credential into the backend widens the
        // workload's authority; the change set says so.
        let out = ax(run, &["infra", "plan", "--env", "sandbox", "--json"]);
        ok(&out, "plan before import");
        let j = json(&out);
        assert!(!j["authority"].to_string().contains("stripeTestKey"), "no import, nothing granted: {j}");
        assert!(!j["risks"].as_array().unwrap().iter().any(|r| r["class"] == "authorityIncrease"), "{j}");
        run.write_backend(true);
        let out = ax(run, &["infra", "plan", "--env", "sandbox", "--json"]);
        ok(&out, "plan with import");
        let j = json(&out);
        let widen: Vec<&Value> = j["authority"].as_array().unwrap().iter().filter(|a| a.to_string().contains("stripeTestKey")).collect();
        assert!(!widen.is_empty(), "authority widening listed: {j}");
        assert!(widen.iter().all(|a| a["change"] == "add"), "{widen:?}");
        assert!(j["risks"].as_array().unwrap().iter().any(|r| r["class"] == "authorityIncrease"), "{j}");
        run.write_backend(false);

        run.assert_absent("SYNTHETIC_SAASCRED_CREDENTIAL_CANARY");
        run.assert_absent(SIGNING_MARK);
    }));
    let out = ax(run, &["infra", "sandbox", "down", "--env", "sandbox", "--json"]);
    eprintln!("sandbox down (c17-6): {}", describe(&out));
    if let Err(p) = outcome {
        std::panic::resume_unwind(p);
    }
}


fn state_text(infra: &Path) -> String {
    let mut out = String::new();
    let mut stack = vec![infra.join(".axiom/infrastructure/state")];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push_str(&std::fs::read_to_string(&p).unwrap_or_default());
            }
        }
    }
    out
}
