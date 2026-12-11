//! IF18 CLI18: `axiom infra impact` (design contract TR-1, check C18-2
//! through the CLI). The shop-full project (acore fixtures) is linked to a
//! backend, read by a frontend and imported by another infrastructure
//! project; then a bound bucket is removed, an output a frontend wires is
//! dropped and an exported output is renamed. Offline: no cloud, no sandbox.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BACKEND_MANIFEST: &str = "type = \"backend\"\ntargets = [\"server\"]\n\n[packages.infra]\nartifact = \"../infra/.axiom/contracts/infra.axiom\"\nname = \"shop.infra\"\nkind = \"infrastructure\"\nversion = \"1.0.0\"\n";

/// The backend of `infra_link_cli`: shop-full's workload binds these four.
const SHOP_FULL_BACKEND: &str = r#"project(id: "shop.backend", version: "1.0.0")
use infrastructure Infra from "infra"

model ObjectDelete { key: String ifVersion: String? }
model ItemKey { pk: String sk: String? }
model ItemDelete { key: Models.ItemKey ifVersion: String? }
model Order { orderId: String }
model OrderSend { body: Models.Order attributes: Map<String, String>? deduplicationId: String? }
model OrderSent { messageId: String }
model Ack { ok: Bool }

resource files(lifetime: ProviderLifetime.application) {
  operation delete(input: Models.ObjectDelete, output: Void, effect: EffectKind.delete)
}
resource avatars(lifetime: ProviderLifetime.application) {
  operation delete(input: Models.ObjectDelete, output: Void, effect: EffectKind.delete)
}
resource sessions(lifetime: ProviderLifetime.application) {
  operation delete(input: Models.ItemDelete, output: Void, effect: EffectKind.delete)
}
resource orders(lifetime: ProviderLifetime.application) {
  operation send(input: Models.OrderSend, output: Models.OrderSent, effect: EffectKind.publish)
}

action place(kind: ActionKind.command, input: Models.Order, output: Models.Ack) {
  managed {
    let sent = await Resources.orders.send(input: {body: {orderId: Input.orderId}})
    await Resources.files.delete(input: {key: sent.messageId})
    await Resources.avatars.delete(input: {key: sent.messageId})
    await Resources.sessions.delete(input: {key: {pk: sent.messageId}})
    return {ok: true}
  }
}
"#;

/// A frontend reading `uploadsBucket` from the shop.
const FRONTEND_MANIFEST: &str = "type = \"frontend\"\n\n[infrastructure.shop]\nproject = \"../infra\"\n\n[contracts.uploads]\nartifact = \"../backend/.axiom/contracts/backend.axiom\"\nbaseUrlFrom = \"shop.uploadsBucket\"\n";

/// An infrastructure project importing the shop and reading `avatarsBucket`.
const EDGE_MANIFEST: &str = "type = \"infrastructure\"\ntargets = [\"server\"]\n\n[packages.shop]\nartifact = \"../infra/.axiom/contracts/infra.axiom\"\nname = \"shop.infra\"\nkind = \"infrastructure\"\nversion = \"1.0.0\"\n";
const EDGE_SOURCE: &str = r#"project(id: "shop.edge", version: "1.0.0")

use infrastructure Shop from "shop"

provider cloud(kind: ProviderKind.aws, default: true)

environment sandbox(mode: EnvironmentMode.emulated)

queue local(visibility: 30s)

output avatars(value: Shop.Outputs.avatarsBucket)
"#;

fn acore_fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../acore/tests/fixtures")
}

fn fixture(path: &str) -> String {
    let p = acore_fixtures().join(path);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn axiom(dir: &Path, args: &[&str]) -> Output {
    let home = dir.parent().unwrap().join(".home");
    std::fs::create_dir_all(&home).unwrap();
    Command::new(env!("CARGO_BIN_EXE_axiom-cli"))
        .current_dir(dir)
        .args(args)
        .env("CI", "true")
        .env("HOME", &home)
        .env("NO_COLOR", "1")
        .env("AXIOM_TELEMETRY", "0")
        .env("AXIOM_NO_UPDATE_CHECK", "1")
        .env("AXIOM_CLOUD_URL", "http://invalid.invalid")
        .env_remove("DATABASE_URL")
        .output()
        .unwrap()
}

fn text(o: &Output) -> String {
    format!("status: {}\nstdout:\n{}\nstderr:\n{}", o.status, String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

fn json(o: &Output) -> Value {
    serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("not JSON ({e}):\n{}", text(o)))
}

struct Shop {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Shop {
    fn infra(&self) -> PathBuf {
        self.root.join("infra")
    }

    /// shop-full linked to its backend for `sandbox`; the build is copied to
    /// `old/` as the old side.
    fn linked() -> Shop {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for d in ["infra", "backend", "database", "web", "edge", "old"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("infra/AxiomDeps.toml"), fixture("infrastructure/imports/valid/shop-full/AxiomDeps.toml")).unwrap();
        std::fs::write(root.join("infra/main.acore"), fixture("infrastructure/imports/valid/shop-full/main.acore")).unwrap();
        std::fs::write(root.join("backend/AxiomDeps.toml"), BACKEND_MANIFEST).unwrap();
        std::fs::write(root.join("backend/main.acore"), SHOP_FULL_BACKEND).unwrap();
        std::fs::write(root.join("database/AxiomDeps.toml"), "type = \"database\"\ntargets = [\"server\"]\n").unwrap();
        std::fs::write(root.join("web/AxiomDeps.toml"), FRONTEND_MANIFEST).unwrap();
        std::fs::write(root.join("edge/AxiomDeps.toml"), EDGE_MANIFEST).unwrap();
        std::fs::write(root.join("edge/main.acore"), EDGE_SOURCE).unwrap();
        let shop = Shop { _dir: dir, root };
        let link = axiom(&shop.infra(), &["infra", "link", "--env", "sandbox"]);
        assert!(link.status.success(), "{}", text(&link));
        for name in ["infra.axiom", "infra.plan.json"] {
            std::fs::copy(shop.infra().join(".axiom/contracts").join(name), shop.root.join("old").join(name)).unwrap();
        }
        // The importer's lock pins the shop's build.
        let lock = axiom_lib::package_resolver::resolve_package_manifest(&shop.root.join("edge/AxiomDeps.toml")).unwrap();
        std::fs::create_dir_all(shop.root.join("edge/.axiom")).unwrap();
        axiom_lib::package_resolver::write_package_lock(&shop.root.join("edge/.axiom/AxiomPackages.lock"), &lock).unwrap();
        let edge = axiom(&shop.root.join("edge"), &["infra", "check"]);
        assert!(edge.status.success(), "{}", text(&edge));
        shop
    }

    fn source(&self) -> String {
        std::fs::read_to_string(self.infra().join("main.acore")).unwrap()
    }

    fn write_source(&self, source: &str) {
        std::fs::write(self.infra().join("main.acore"), source).unwrap();
    }

    /// Remove `bucket uploads` (bound by the workload as `files`), its
    /// binding and the `uploadsBucket` output the frontend wires; rename the
    /// `avatarsBucket` output the importer reads.
    fn break_consumers(&self) {
        let mut source = self.source();
        let start = source.find("bucket uploads(").unwrap();
        let end = start + source[start..].find(")\n").unwrap() + 2;
        source.replace_range(start..end, "");
        source = source
            .replace("  bind(resource: \"files\", to: Buckets.uploads)\n", "")
            .replace("output uploadsBucket(value: Buckets.uploads.name, public: true)\n", "")
            .replace("output avatarsBucket(", "output avatarsBucketName(");
        self.write_source(&source);
        let check = axiom(&self.infra(), &["infra", "check"]);
        assert!(check.status.success(), "{}", text(&check));
    }

    fn impact(&self, extra: &[&str]) -> Output {
        let mut args = vec!["infra", "impact", "--from", "../old/infra.axiom", "--frontend", "../web", "--importer", "../edge"];
        args.extend_from_slice(extra);
        axiom(&self.infra(), &args)
    }
}

fn consumers(report: &Value) -> Vec<(String, String, String)> {
    report["impact"]["impact"]["consumers"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|c| (c["consumer"].as_str().unwrap().to_owned(), c["code"].as_str().unwrap().to_owned(), c["subject"].as_str().unwrap().to_owned()))
                .collect()
        })
        .unwrap_or_default()
}

/// The `impact` member of `infra impact --json` (the envelope keeps it at
/// the top level; `plan --impact` nests it under `impact`).
fn wrap(top: Value) -> Value {
    serde_json::json!({"impact": top})
}

#[test]
fn identical_sides_have_no_change_and_no_consumer() {
    let shop = Shop::linked();
    let out = shop.impact(&["--json"]);
    assert!(out.status.success(), "{}", text(&out));
    let report = json(&out);
    assert_eq!(report["command"], "impact");
    assert_eq!(report["change"]["format"], "axiom-semantic-change/v1", "{report}");
    assert_eq!(report["change"]["changes"].as_array().map(Vec::len), Some(0), "{report}");
    assert_eq!(report["impact"]["format"], "axiom-impact-report/v1", "{report}");
    assert_eq!(report["impact"]["domain"], "infrastructure", "{report}");
    assert!(consumers(&wrap(report.clone())).is_empty(), "{report}");
    assert_eq!(report["consumersRead"]["links"], 1, "{report}");
    assert_eq!(report["consumersRead"]["frontends"], 1, "{report}");
    assert_eq!(report["consumersRead"]["importers"], 1, "{report}");
    let human = shop.impact(&[]);
    assert!(human.status.success(), "{}", text(&human));
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("No infrastructure change.") && stdout.contains("No consumer is affected."), "{stdout}");
}

#[test]
fn removed_bucket_dropped_output_and_renamed_export_list_each_consumer_with_its_code() {
    let shop = Shop::linked();
    shop.break_consumers();
    let out = shop.impact(&["--json", "--out", "../impact.json"]);
    assert!(out.status.success(), "{}", text(&out));
    let report = json(&out);
    assert_eq!(report["impact"]["domain"], "infrastructure", "{report}");
    let found = consumers(&wrap(report.clone()));
    let has = |consumer: &str, code: &str| found.iter().any(|(c, k, _)| c == consumer && k == code);
    // The backend's binding `files` names a removed bucket.
    assert!(has("backend:backend", "AIN304"), "{found:?}");
    // The frontend wires the dropped output.
    assert!(has("frontend:web", "AIN393"), "{found:?}");
    // The importer reads the renamed output.
    assert!(has("project:shop.edge", "AIN304"), "{found:?}");
    // The backend's grants on the bucket are narrowed (lost).
    let changes = report["change"]["changes"].as_array().unwrap();
    assert!(
        changes.iter().any(|c| c["operation"] == "removed" && c["reason"].as_str().unwrap_or("").starts_with("grant narrowed")),
        "{report}"
    );
    assert!(changes.iter().all(|c| c["domain"] == "infrastructure"), "{report}");
    // --out holds the same impact report, canonical.
    let written: Value = serde_json::from_slice(&std::fs::read(shop.root.join("impact.json")).unwrap()).unwrap();
    assert_eq!(written, report["impact"]);
    // Two runs give the same report.
    let again = json(&shop.impact(&["--json"]));
    assert_eq!(again["impact"], report["impact"]);
    assert_eq!(again["change"], report["change"]);
    // The text lists the consumers.
    let human = shop.impact(&[]);
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("Consumers (") && stdout.contains("frontend:web") && stdout.contains("AIN393"), "{stdout}");
    // `--to` with a project folder gives the same report as the default.
    let to = json(&shop.impact(&["--json", "--to", "."]));
    assert_eq!(to["impact"]["consumers"], report["impact"]["consumers"]);
    // Contract-only old side: still the same consumers for the removed
    // bucket and outputs.
    std::fs::remove_file(shop.root.join("old/infra.plan.json")).unwrap();
    let contract_only = json(&shop.impact(&["--json"]));
    let found = consumers(&wrap(contract_only));
    assert!(found.iter().any(|(c, k, _)| c == "frontend:web" && k == "AIN393"), "{found:?}");
}

#[test]
fn a_git_revision_is_an_old_side() {
    let shop = Shop::linked();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&shop.root)
            .args(["-c", "user.email=ci@example.invalid", "-c", "user.name=ci", "-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", shop.root.join(".home"))
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", text(&out));
    };
    git(&["init", "-q"]);
    git(&["add", "infra/AxiomDeps.toml", "infra/main.acore"]);
    git(&["commit", "-q", "-m", "shop"]);
    shop.break_consumers();
    for from in ["git:HEAD", "HEAD"] {
        let out = axiom(&shop.infra(), &["infra", "impact", "--from", from, "--frontend", "../web", "--json"]);
        assert!(out.status.success(), "{from}: {}", text(&out));
        let report = json(&out);
        assert_eq!(report["from"], "git:HEAD", "{report}");
        let found = consumers(&wrap(report));
        assert!(found.iter().any(|(c, k, _)| c == "frontend:web" && k == "AIN393"), "{from}: {found:?}");
        assert!(found.iter().any(|(c, k, _)| c == "backend:backend" && k == "AIN304"), "{from}: {found:?}");
    }
}

#[test]
fn unreadable_sides_and_bad_combinations_are_refused() {
    let shop = Shop::linked();
    let nope = axiom(&shop.infra(), &["infra", "impact", "--from", "no-such-thing", "--json"]);
    assert!(!nope.status.success(), "{}", text(&nope));
    assert_eq!(json(&nope)["error"]["code"], "AXINFRA_IMPACT_SIDE", "{}", text(&nope));
    std::fs::remove_file(shop.root.join("old/infra.axiom")).unwrap();
    let lone = axiom(&shop.infra(), &["infra", "impact", "--from", "../old/infra.plan.json", "--json"]);
    assert!(!lone.status.success(), "{}", text(&lone));
    assert!(json(&lone)["error"]["message"].as_str().unwrap().contains("no contract package beside it"), "{}", text(&lone));
    let relink = axiom(&shop.infra(), &["infra", "impact", "--from", ".", "--to", ".", "--relink"]);
    assert!(!relink.status.success(), "{}", text(&relink));
    assert!(String::from_utf8_lossy(&relink.stderr).contains("--relink"), "{}", text(&relink));
    let stranger = axiom(&shop.infra(), &["infra", "impact", "--from", ".", "--importer", "../backend"]);
    assert!(!stranger.status.success(), "{}", text(&stranger));
    assert!(String::from_utf8_lossy(&stranger.stderr).contains("AXINFRA_IMPACT_CONSUMER"), "{}", text(&stranger));
}

#[test]
fn relink_reads_the_records_the_link_step_computes_now() {
    let shop = Shop::linked();
    let out = axiom(&shop.infra(), &["infra", "impact", "--from", "../old/infra.axiom", "--relink", "--env", "sandbox", "--json"]);
    assert!(out.status.success(), "{}", text(&out));
    let report = json(&out);
    assert_eq!(report["consumersRead"]["relinked"], 1, "{report}");
    assert_eq!(report["change"]["changes"].as_array().map(Vec::len), Some(0), "{report}");
}
