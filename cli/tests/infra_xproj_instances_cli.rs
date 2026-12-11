//! IF14 INST-XPROJ: cross-project reads of environment instances through the
//! binary (part 50 §7.2, C14-15). A producer and a consumer, both with an
//! emulated `preview` instance template on the `local` provider, so no
//! sandbox or cloud is needed:
//! * the consumer's `preview~pr-3` reads the producer's `preview~pr-3`
//!   outputs (`.axiom/infrastructure/preview/pr-3/outputs.json`);
//! * the consumer's `preview~pr-4`, which the producer lacks, is `AIN227`;
//! * with `importing Platform(environment: "sandbox")` in the consumer's
//!   `preview`, `preview~pr-4` reads the producer's `sandbox`, and
//!   `preview~pr-3` still reads the producer's own `preview~pr-3`.

use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output};

const PLATFORM: &str = "project(id: \"acme.platform\", version: \"1.0.0\")\n\
    provider cloud(kind: ProviderKind.local, default: true)\n\
    environment sandbox(mode: EnvironmentMode.emulated)\n\
    environment preview(mode: EnvironmentMode.emulated, instances: template(maxAge: 7d, max: 5))\n\
    output greeting(value: \"hello\", public: true)\n";

const SERVICE: &str = "project(id: \"acme.service\", version: \"1.0.0\")\n\
    use infrastructure Platform from \"platform\"\n\
    provider cloud(kind: ProviderKind.local, default: true)\n\
    environment sandbox(mode: EnvironmentMode.emulated)\n\
    environment preview(mode: EnvironmentMode.emulated, instances: template(maxAge: 7d, max: 5))\n\
    output fromPlatform(value: Platform.Outputs.greeting)\n";

const SERVICE_DEPS: &str = "type = \"infrastructure\"\ntargets = [\"server\"]\n\n[packages.platform]\n\
    artifact = \"../platform/.axiom/contracts/platform.axiom\"\nname = \"acme.platform\"\nkind = \"infrastructure\"\nversion = \"1.0.0\"\n";

fn axiom(dir: &Path, args: &[&str]) -> Output {
    let home = dir.parent().unwrap().join(".home");
    std::fs::create_dir_all(&home).unwrap();
    let mut c = Command::new(env!("CARGO_BIN_EXE_axiom-cli"));
    c.current_dir(dir).args(args).env_clear();
    for k in ["PATH", "TMPDIR"] {
        if let Some(v) = std::env::var_os(k) {
            c.env(k, v);
        }
    }
    c.env("HOME", &home).env("NO_COLOR", "1").env("AXIOM_TELEMETRY", "0").env("AXIOM_NO_UPDATE_CHECK", "1").env("CI", "true");
    c.output().unwrap()
}

fn ok(o: Output, what: &str) -> Output {
    assert!(o.status.success(), "{what}: {}\n{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    o
}

fn json_of(o: &Output) -> Value {
    serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{e}: {}\n{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
}

/// `plan --env preview --instance <i> --out <file>` in the consumer: the
/// producer environment key its change set records for `platform`.
fn planned_import(service: &Path, instance: &str) -> Result<String, Value> {
    let out = service.join(format!("change-{instance}.json"));
    let o = axiom(service, &["infra", "--json", "plan", "--env", "preview", "--instance", instance, "--out", out.to_str().unwrap()]);
    let j = json_of(&o);
    if !o.status.success() {
        return Err(j);
    }
    let change: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    let imports = change["imports"].as_array().unwrap_or_else(|| panic!("no imports[]: {change}"));
    assert_eq!(imports.len(), 1, "{change}");
    assert_eq!(imports[0]["alias"], "platform");
    Ok(imports[0]["environment"].as_str().unwrap().to_owned())
}

#[test]
fn consumer_instances_read_producer_instances_or_the_mapping() {
    let tmp = tempfile::tempdir().unwrap();
    let platform = tmp.path().join("platform");
    let service = tmp.path().join("service");
    std::fs::create_dir_all(&platform).unwrap();
    std::fs::create_dir_all(&service).unwrap();
    std::fs::write(platform.join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
    std::fs::write(platform.join("main.acore"), PLATFORM).unwrap();
    std::fs::write(service.join("AxiomDeps.toml"), SERVICE_DEPS).unwrap();
    std::fs::write(service.join("main.acore"), SERVICE).unwrap();
    ok(axiom(&platform, &["build", "main.acore"]), "producer build");
    ok(axiom(&service, &["packages", "resolve"]), "consumer resolve");
    ok(axiom(&service, &["build", "main.acore"]), "consumer build");

    // The producer's preview~pr-3.
    ok(axiom(&platform, &["infra", "--json", "apply", "--env", "preview", "--instance", "pr-3"]), "producer apply pr-3");
    assert!(platform.join(".axiom/infrastructure/preview/pr-3/outputs.json").is_file());
    assert!(!platform.join(".axiom/infrastructure/preview/outputs.json").exists());

    // B1: the consumer's pr-3 reads the producer's pr-3.
    assert_eq!(planned_import(&service, "pr-3").unwrap_or_else(|j| panic!("{j}")), "preview~pr-3");
    let o = ok(axiom(&service, &["infra", "--json", "apply", "--env", "preview", "--instance", "pr-3"]), "consumer apply pr-3");
    let _ = json_of(&o);
    let o = ok(axiom(&service, &["infra", "--json", "outputs", "--env", "preview", "--instance", "pr-3"]), "consumer outputs pr-3");
    assert!(String::from_utf8_lossy(&o.stdout).contains("hello"), "{}", String::from_utf8_lossy(&o.stdout));

    // B2: pr-4, which the producer lacks, with no mapping: AIN227, nothing written.
    let j = planned_import(&service, "pr-4").expect_err("pr-4 refused");
    assert_eq!(j["error"]["code"], "AIN227", "{j}");
    let message = j["error"]["message"].as_str().unwrap();
    assert!(message.contains("preview~pr-4") && message.contains("importing"), "{message}");
    assert!(!service.join(".axiom/infrastructure/preview/pr-4").exists());

    // The mapping: preview reads the producer's sandbox when it lacks the instance.
    std::fs::write(
        service.join("main.acore"),
        SERVICE.replace(
            "instances: template(maxAge: 7d, max: 5))\n",
            "instances: template(maxAge: 7d, max: 5)) {\n  importing Platform(environment: \"sandbox\")\n}\n",
        ),
    )
    .unwrap();
    ok(axiom(&service, &["build", "main.acore"]), "mapped consumer build");
    // Mapped, but the producer's sandbox is not applied yet.
    let j = planned_import(&service, "pr-4").expect_err("sandbox not applied");
    assert_eq!(j["error"]["code"], "AXINFRA_CHANGE_UNRESOLVED", "{j}");
    ok(axiom(&platform, &["infra", "--json", "apply", "--env", "sandbox"]), "producer apply sandbox");
    assert_eq!(planned_import(&service, "pr-4").unwrap_or_else(|j| panic!("{j}")), "sandbox");
    // An instance the producer has is still read first.
    assert_eq!(planned_import(&service, "pr-3").unwrap_or_else(|j| panic!("{j}")), "preview~pr-3");

    ok(axiom(&service, &["infra", "--json", "destroy", "--env", "preview", "--instance", "pr-3"]), "consumer destroy pr-3");
    ok(axiom(&platform, &["infra", "--json", "destroy", "--env", "preview", "--instance", "pr-3"]), "producer destroy pr-3");
}

/// Cross-stage IF10+IF14 regression (`xstage`): a template environment with a
/// declared workload links, applies, re-applies, drifts and plans per instance
/// without writing `<env>/outputs.json` or tripping `AIN311`.
#[test]
fn template_instance_relink_apply_drift_isolated() {
    let tmp = tempfile::tempdir().unwrap();
    let infra = tmp.path().join("infra");
    let backend = tmp.path().join("backend");
    std::fs::create_dir_all(&infra).unwrap();
    std::fs::create_dir_all(&backend).unwrap();
    std::fs::write(
        infra.join("AxiomDeps.toml"),
        "type = \"infrastructure\"\ntargets = [\"server\"]\n\n[projects.backend]\npath = \"../backend\"\nkind = \"backend\"\n",
    )
    .unwrap();
    std::fs::write(
        infra.join("main.acore"),
        "project(id: \"acme.infra\", version: \"1.0.0\")\n\
         provider cloud(kind: ProviderKind.local, default: true)\n\
         workload api(backend: \"backend\", runtime: WorkloadRuntime.container)\n\
         environment preview(mode: EnvironmentMode.emulated, instances: template(maxAge: 7d, max: 5))\n\
         output tag(value: \"ok\")\n",
    )
    .unwrap();
    std::fs::write(
        backend.join("AxiomDeps.toml"),
        "type = \"backend\"\ntargets = [\"server\"]\n\n[packages.infra]\nartifact = \"../infra/.axiom/contracts/infra.axiom\"\nname = \"acme.infra\"\nkind = \"infrastructure\"\nversion = \"1.0.0\"\n",
    )
    .unwrap();
    std::fs::write(
        backend.join("main.acore"),
        "project(id: \"acme.api\", version: \"1.0.0\")\n\
         use infrastructure Infra from \"infra\"\n\
         model Pong { ok: Bool }\n\
         action ping(kind: ActionKind.query, output: Models.Pong) {\n  managed {\n    return {ok: true}\n  }\n}\n",
    )
    .unwrap();

    ok(axiom(&infra, &["infra", "link", "--env", "preview", "--instance", "pr-1"]), "link pr-1");
    ok(axiom(&infra, &["infra", "--json", "lock"]), "lock");
    ok(axiom(&infra, &["infra", "--json", "plan", "--env", "preview", "--instance", "pr-1"]), "plan pr-1");
    ok(axiom(&infra, &["infra", "--json", "apply", "--env", "preview", "--instance", "pr-1"]), "apply1 pr-1");
    assert!(infra.join(".axiom/infrastructure/preview/pr-1/outputs.json").is_file());
    assert!(!infra.join(".axiom/infrastructure/preview/outputs.json").exists(), "plain template outputs.json must never be written");

    // Second apply + drift on pr-1 must not trip AIN311.
    ok(axiom(&infra, &["infra", "--json", "apply", "--env", "preview", "--instance", "pr-1"]), "apply2 pr-1");
    let d1 = json_of(&ok(axiom(&infra, &["infra", "--json", "drift", "--env", "preview", "--instance", "pr-1"]), "drift1 pr-1"));
    assert_eq!(d1["entries"].as_array().map(Vec::len), Some(0), "{d1}");

    // Second instance pr-2 alongside pr-1.
    ok(axiom(&infra, &["infra", "link", "--env", "preview", "--instance", "pr-2"]), "link pr-2");
    ok(axiom(&infra, &["infra", "--json", "apply", "--env", "preview", "--instance", "pr-2"]), "apply pr-2");
    ok(axiom(&infra, &["infra", "--json", "destroy", "--env", "preview", "--instance", "pr-1", "--allow-destroy"]), "destroy pr-1");

    // pr-2 plan after pr-1 destroy must stay clean (0 non-noop actions, no AIN311).
    let p2 = json_of(&ok(axiom(&infra, &["infra", "--json", "plan", "--env", "preview", "--instance", "pr-2"]), "plan pr-2"));
    let non_noop: Vec<&Value> = p2["actions"].as_array().unwrap().iter().filter(|a| a["action"] != "noop").collect();
    assert!(non_noop.is_empty(), "pr-2 changed after pr-1 destroy: {p2}");

    ok(axiom(&infra, &["infra", "--json", "destroy", "--env", "preview", "--instance", "pr-2", "--allow-destroy"]), "destroy pr-2");
}
