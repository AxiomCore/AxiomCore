//! IF18 CLI18: `axiom security check` on infrastructure projects (design
//! contract TR-3, check C18-3 through the CLI). Offline: the project is
//! compiled, the plan and the Terraform roots' evidence are evaluated with
//! the `AXSEC-2xx` rules; nothing touches a cloud.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn acore_fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../acore/tests/fixtures")
}

fn cli_fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/infrastructure")
}

fn fixture(path: &str) -> String {
    let p = acore_fixtures().join(path);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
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

/// `infra/` (shop-full, from the acore fixtures, with `source` in place of
/// its main.acore when given), `backend/` and `database/` beside it.
fn shop_full(dir: &Path, source: Option<&str>) -> PathBuf {
    let infra = dir.join("infra");
    for d in [&infra, &dir.join("backend"), &dir.join("database")] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(infra.join("AxiomDeps.toml"), fixture("infrastructure/imports/valid/shop-full/AxiomDeps.toml")).unwrap();
    let main = source.map(str::to_owned).unwrap_or_else(|| fixture("infrastructure/imports/valid/shop-full/main.acore"));
    std::fs::write(infra.join("main.acore"), main).unwrap();
    std::fs::write(dir.join("backend/AxiomDeps.toml"), "type = \"backend\"\ntargets = [\"server\"]\n").unwrap();
    std::fs::write(dir.join("database/AxiomDeps.toml"), "type = \"database\"\ntargets = [\"server\"]\n").unwrap();
    infra
}

fn rules(manifest: &Value) -> Vec<(String, String, String)> {
    manifest["findings"]
        .as_array()
        .unwrap_or_else(|| panic!("no findings array: {manifest}"))
        .iter()
        .map(|f| (f["rule"].as_str().unwrap().to_owned(), f["severity"].as_str().unwrap().to_owned(), f["target"].as_str().unwrap().to_owned()))
        .collect()
}

#[test]
fn the_shop_is_clean_with_the_infrastructure_rule_set() {
    let dir = tempfile::tempdir().unwrap();
    let infra = shop_full(&dir.path().canonicalize().unwrap(), None);
    let out = axiom(&infra, &["security", "check", ".", "--json"]);
    assert!(out.status.success(), "{}", text(&out));
    let manifest = json(&out);
    assert_eq!(manifest["format"], "axiom-security-manifest/v1", "{manifest}");
    assert_eq!(manifest["ruleSetVersion"], "2026-12-09", "{manifest}");
    assert_eq!(rules(&manifest), Vec::<(String, String, String)>::new(), "{manifest}");
    // A file inside the project and the default argument (no axiom.acore
    // here) check the same project.
    for args in [&["security", "check", "main.acore", "--json"][..], &["security", "check", "--json"][..]] {
        let again = axiom(&infra, args);
        assert!(again.status.success(), "{args:?}: {}", text(&again));
        assert_eq!(json(&again), manifest, "{args:?}");
    }
    let human = axiom(&infra, &["security", "check", "."]);
    assert!(human.status.success(), "{}", text(&human));
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("infrastructure, rules 2026-12-09") && stdout.contains("0 error(s), 0 warning(s)"), "{stdout}");
    // Strict CI mode passes a clean project.
    assert!(axiom(&infra, &["security", "check", ".", "--fail-on-warning"]).status.success());
}

#[test]
fn a_public_bucket_is_axsec_201_an_error_in_the_protected_environment_with_a_stable_id() {
    let dir = tempfile::tempdir().unwrap();
    let source = fixture("infrastructure/imports/valid/shop-full/main.acore").replace("access: BucketAccess.private", "access: BucketAccess.publicRead");
    let infra = shop_full(&dir.path().canonicalize().unwrap(), Some(&source));
    let first = axiom(&infra, &["security", "check", ".", "--json"]);
    // `production` is protected: the finding is an error, which blocks.
    assert!(!first.status.success(), "{}", text(&first));
    assert!(String::from_utf8_lossy(&first.stderr).contains("1 error(s)"), "{}", text(&first));
    let manifest = json(&first);
    assert_eq!(rules(&manifest), vec![("AXSEC-201".to_owned(), "error".to_owned(), "bucket.uploads".to_owned())], "{manifest}");
    let second = json(&axiom(&infra, &["security", "check", ".", "--json"]));
    assert_eq!(manifest["findings"][0]["id"], second["findings"][0]["id"], "finding id moved between runs");
    assert_eq!(manifest["hash"], second["hash"]);
    let evidence = manifest["findings"][0]["evidence"].to_string();
    assert!(evidence.contains("environment:production") && evidence.contains("resource:bucket.uploads"), "{evidence}");
}

/// The Terraform root of the shop-terraform fixture with one resource per
/// rule: a public ACL, SSH open to the internet, unencrypted storage and an
/// administrator policy.
const RISKY_TERRAFORM: &str = r#"
resource "aws_s3_bucket_acl" "uploads" {
  bucket = "acme-shop-uploads"
  acl    = "public-read"
}

resource "aws_security_group_rule" "ssh" {
  type              = "ingress"
  from_port         = 22
  to_port           = 22
  protocol          = "tcp"
  cidr_blocks       = ["0.0.0.0/0"]
  security_group_id = "sg-0123456789abcdef0"
}

resource "aws_security_group" "web" {
  name = "web"
  ingress {
    from_port   = 443
    to_port     = 443
    protocol    = "tcp"
    cidr_blocks = ["0.0.0.0/0"]
  }
}

resource "aws_db_instance" "legacy" {
  identifier        = "legacy"
  engine            = "postgres"
  instance_class    = "db.t3.micro"
  storage_encrypted = false
}

resource "aws_iam_policy" "admin" {
  name   = "admin"
  policy = "{\"Version\":\"2012-10-17\",\"Statement\":[{\"Effect\":\"Allow\",\"Action\":\"*\",\"Resource\":\"*\"}]}"
}
"#;

#[test]
fn terraform_evidence_fires_each_rule_and_fail_on_warning_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap().join("shop");
    copy_dir(&cli_fixtures().join("shop-terraform"), &root);
    let infra = root.join("infra");
    // The fixture as committed is clean.
    let clean = axiom(&infra, &["security", "check", ".", "--json"]);
    assert!(clean.status.success(), "{}", text(&clean));
    assert_eq!(rules(&json(&clean)), Vec::<(String, String, String)>::new(), "{}", text(&clean));

    let tf = infra.join("tf/main.tf");
    let mut source = std::fs::read_to_string(&tf).unwrap();
    source.push_str(RISKY_TERRAFORM);
    std::fs::write(&tf, source).unwrap();
    let check = axiom(&infra, &["infra", "check"]);
    assert!(check.status.success(), "{}", text(&check));

    // No environment of this project is protected: every finding is a
    // warning, which does not block without --fail-on-warning.
    let out = axiom(&infra, &["security", "check", ".", "--json"]);
    assert!(out.status.success(), "{}", text(&out));
    let manifest = json(&out);
    let found = rules(&manifest);
    let has = |rule: &str, target: &str| found.iter().any(|(r, s, t)| r == rule && s == "warning" && t.starts_with(target));
    assert!(has("AXSEC-201", "aws_s3_bucket_acl.uploads"), "{found:?}");
    assert!(has("AXSEC-202", "aws_security_group_rule.ssh"), "{found:?}");
    assert!(has("AXSEC-203", "aws_db_instance.legacy"), "{found:?}");
    assert!(has("AXSEC-204", "aws_iam_policy.admin"), "{found:?}");
    // HTTPS open to the internet is not reported.
    assert!(!found.iter().any(|(r, _, t)| r == "AXSEC-202" && t.starts_with("aws_security_group.web")), "{found:?}");
    assert!(manifest["coverage"]["evidenceCount"].as_u64().unwrap() >= 5, "{manifest}");
    let again = json(&axiom(&infra, &["security", "check", ".", "--json"]));
    assert_eq!(manifest, again, "the manifest is not stable");

    let strict = axiom(&infra, &["security", "check", ".", "--fail-on-warning"]);
    assert!(!strict.status.success(), "{}", text(&strict));
    let stdout = String::from_utf8_lossy(&strict.stdout);
    assert!(stdout.contains("AXSEC-202 WARNING [aws_security_group_rule.ssh]"), "{stdout}");
    assert!(String::from_utf8_lossy(&strict.stderr).contains("warning(s)"), "{}", text(&strict));
}

#[test]
fn an_application_contract_keeps_the_application_rules() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    // No AxiomDeps.toml and no axiom.acore: the application path reports
    // the missing contract, as before.
    let out = axiom(&root, &["security", "check"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("AXSEC-2"), "{}", text(&out));
}
