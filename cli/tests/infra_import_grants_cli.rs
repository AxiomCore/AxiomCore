//! IF7 `axiom infra import report --env|--link [--principal]`: the grants
//! comparison against the derived authority request (design contract §5
//! "Grants"; part 60 §4.5, §6.5 G1–G7, §7.1).
//!
//! The project promotes a bucket from a synthetic GCP root whose service
//! account `api` holds `roles/storage.objectViewer` on it, and a link record
//! (plan mode, written here with the link step's own types) asks for get,
//! list and put on it. Get and list are satisfied, put's create and delete
//! are missing and printed as Terraform snippets; Axiom writes nothing to
//! the Terraform root.

use axiom_lib::infrastructure::Sha256Digest;
use axiom_lib::infrastructure::enums::ProviderKind;
use axiom_lib::infrastructure::link::record::{BindingVia, Generated, LinkBackend, LinkBinding, LinkInfrastructure};
use axiom_lib::infrastructure::link::{AuthorityRequest, CloudGrant, GrantOrigin, GrantSource, LinkRecord, TargetClass};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const TF: &str = r#"
resource "google_service_account" "api" {
  account_id = "api"
}

resource "google_storage_bucket" "media" {
  name     = "media"
  location = "EU"
}

resource "google_storage_bucket_iam_member" "api_reads_media" {
  bucket = google_storage_bucket.media.name
  role   = "roles/storage.objectViewer"
  member = "serviceAccount:${google_service_account.api.email}"
}

resource "google_storage_bucket_iam_member" "ci_writes_media" {
  bucket = google_storage_bucket.media.name
  role   = "roles/storage.objectCreator"
  member = "serviceAccount:ci@p.iam.gserviceaccount.com"
}
"#;

const MAIN: &str = r#"amends "axiom-terraform:tf"
project(id: "fixture.tfgrants", version: "0.1.0")
provider cloud(kind: ProviderKind.gcp)
environment dev(mode: EnvironmentMode.emulated)
terraform(evidence: TerraformEvidence.source)
bucket media(from: Terraform.google_storage_bucket.media)
"#;

fn digest(c: char) -> Sha256Digest {
    Sha256Digest::parse(&c.to_string().repeat(64)).unwrap()
}

fn cloud(grant: &str, action: &str, reason: Option<&str>) -> CloudGrant {
    CloudGrant {
        grant: grant.into(),
        provider: ProviderKind::Gcp,
        action: action.into(),
        target: "bucket.media".into(),
        logical_target: "bucket.media".into(),
        reason: reason.map(str::to_string),
    }
}

/// A plan-mode link record for workload `api` (no approval, no files).
fn record() -> Vec<u8> {
    let grants = vec!["files.get".to_string(), "files.list".into(), "files.put".into()];
    let record = LinkRecord {
        format: "axiom-infrastructure-link/v1".into(),
        environment: "dev".into(),
        instance: None,
        target: TargetClass::Development,
        workload: "workload.api".into(),
        backend: LinkBackend { alias: "api".into(), contract_sha256: digest('a'), server_plan_sha256: digest('b') },
        infrastructure: LinkInfrastructure { artifact_sha256: digest('c'), contract_sha256: digest('d'), plan_sha256: digest('e') },
        outputs_sha256: None,
        bindings: vec![LinkBinding {
            resource: "files".into(),
            export: Some("bucket.media".into()),
            interface: None,
            provider: "cloud".into(),
            interface_sha256: digest('f'),
            via: BindingVia::Bind,
        }],
        configuration: vec![],
        secrets: vec![],
        authority_request: AuthorityRequest {
            sources: grants.iter().map(|g| GrantSource { grant: g.clone(), origin: GrantOrigin::Managed, at: "actions.upload".into() }).collect(),
            grants,
            incomplete: vec![],
            put_conditions: Default::default(),
        },
        cloud_grants: vec![
            cloud("files.get", "storage.objects.get", None),
            cloud("files.list", "storage.objects.list", None),
            cloud("files.put", "storage.objects.create", None),
            cloud("files.put", "storage.objects.delete", Some("replacing an existing object needs delete")),
        ],
        approval: None,
        generated: Generated::default(),
        derived: None,
    };
    record.to_canonical_bytes().expect("valid link record")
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
        std::fs::create_dir_all(infra.join("tf")).unwrap();
        std::fs::create_dir_all(infra.join(".axiom/infrastructure/dev/api")).unwrap();
        std::fs::write(infra.join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
        std::fs::write(infra.join("main.acore"), MAIN).unwrap();
        std::fs::write(infra.join("tf/main.tf"), TF).unwrap();
        std::fs::write(infra.join(".axiom/infrastructure/dev/api/link.json"), record()).unwrap();
        std::fs::create_dir_all(base.join("tmp")).unwrap();
        std::fs::create_dir_all(base.join(".home")).unwrap();
        Proj { _dir: dir, base }
    }
    fn infra(&self) -> PathBuf {
        self.base.join("infra")
    }
    fn axiom(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_axiom-cli"))
            .current_dir(self.infra())
            .arg("infra")
            .args(args)
            .env("CI", "true")
            .env("HOME", self.base.join(".home"))
            .env("TMPDIR", self.base.join("tmp"))
            .env("NO_COLOR", "1")
            .env("AXIOM_TELEMETRY", "0")
            .env("AXIOM_NO_UPDATE_CHECK", "1")
            .env("AXIOM_CLOUD_URL", "http://invalid.invalid")
            .env_remove("AXIOM_INFRA_ENGINE_DIR")
            .output()
            .unwrap()
    }
}

fn text(o: &Output) -> (String, String) {
    (String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
}

fn tree_digest(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = vec![];
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(tree_digest(&p));
        } else {
            out.push((p.clone(), std::fs::read(&p).unwrap()));
        }
    }
    out.sort();
    out
}

#[test]
fn report_compares_grants_with_the_link_records() {
    let p = Proj::new();
    let before = tree_digest(&p.infra().join("tf"));

    // Without --env: the report as before (no derived request).
    let o = p.axiom(&["--json", "import", "report"]);
    let (out, err) = text(&o);
    assert!(o.status.success(), "{out}\n{err}");
    let r: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(r["roots"][0]["grantsComparison"]["satisfied"], 0);

    // The workload runs as Terraform's `api` service account.
    let o = p.axiom(&["--json", "import", "report", "--env", "dev", "--principal", "api=Terraform.google_service_account.api"]);
    let (out, err) = text(&o);
    assert!(o.status.success(), "{out}\n{err}");
    let r: Value = serde_json::from_str(&out).unwrap();
    let g = &r["roots"][0]["grantsComparison"];
    assert_eq!((g["satisfied"].as_u64(), g["missing"].as_u64(), g["unknownExisting"].as_u64(), g["excess"].as_u64()), (Some(2), Some(2), Some(0), Some(1)), "{g}");
    let findings = r["roots"][0]["findings"].as_array().unwrap();
    let missing: Vec<&Value> = findings.iter().filter(|f| f["code"] == "AIN472").collect();
    assert_eq!(missing.len(), 2);
    assert!(missing.iter().all(|f| f["detail"].as_array().unwrap().iter().any(|d| d["name"] == "snippet")));
    assert!(findings.iter().any(|f| f["code"] == "AIN473" && f["subject"] == "google_storage_bucket_iam_member.ci_writes_media"));

    // Text: the counts line and the snippets.
    let o = p.axiom(&["import", "report", "--env", "dev", "--principal", "api=Terraform.google_service_account.api"]);
    let (out, err) = text(&o);
    assert!(o.status.success(), "{out}\n{err}");
    assert!(out.contains("grants: satisfied 2  missing 2  unknownExisting 0  excess 1"), "{out}");
    assert!(out.contains("resource \"google_storage_bucket_iam_member\""), "{out}");
    assert!(out.contains("member = \"serviceAccount:${google_service_account.api.email}\""), "{out}");
    assert!(out.contains("role   = \"roles/storage.objectCreator\"") && out.contains("role   = \"roles/storage.objectUser\""), "{out}");

    // An Axiom-managed identity: nothing satisfies it; `ci` is still excess.
    let o = p.axiom(&["--json", "import", "report", "--env", "dev"]);
    let (out, err) = text(&o);
    assert!(o.status.success(), "{out}\n{err}");
    let r: Value = serde_json::from_str(&out).unwrap();
    let g = &r["roots"][0]["grantsComparison"];
    assert_eq!((g["satisfied"].as_u64(), g["missing"].as_u64(), g["excess"].as_u64()), (Some(0), Some(4), Some(2)), "{g}");

    // An explicit link file works the same; a literal member is accepted.
    let link = p.infra().join(".axiom/infrastructure/dev/api/link.json");
    let o = p.axiom(&["--json", "import", "report", "--link", link.to_str().unwrap(), "--principal", "api=serviceAccount:ci@p.iam.gserviceaccount.com"]);
    let (out, err) = text(&o);
    assert!(o.status.success(), "{out}\n{err}");
    let r: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(r["roots"][0]["grantsComparison"]["satisfied"], 1, "objectCreator gives create");

    // Mistakes.
    for (args, needle) in [
        (vec!["import", "report", "--env", "prod"], "no link records for environment `prod`"),
        (vec!["import", "report", "--env", "dev", "--principal", "web=serviceAccount:x"], "no link record for workload `web`"),
        (vec!["import", "report", "--env", "dev", "--principal", "api=Terraform.google_service_account.nope"], "names no resource"),
        (vec!["import", "report", "--principal", "api=serviceAccount:x"], "--principal needs --env or --link"),
        (vec!["import", "status", "--env", "dev"], "apply to `axiom infra import report` only"),
    ] {
        let o = p.axiom(&args);
        let (out, err) = text(&o);
        assert!(!o.status.success(), "{args:?}: {out}");
        assert!(err.contains(needle) || out.contains(needle), "{args:?}: {out}\n{err}");
    }

    // Reference mode: nothing was written to the Terraform root.
    assert_eq!(tree_digest(&p.infra().join("tf")), before);
}
