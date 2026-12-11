//! IF16 C16-8 through the CLI: `axiom infra import convert` on each of the
//! six corpus roots and on the synthetic AWS root.
//!
//! Pass when: the drafts parse, `axiom infra check` on each fails only on
//! the documented `purpose` placeholders (`AIN476`, one per secret); the
//! coverage report written beside the draft is byte-identical to `axiom
//! infra import report --json`; a non-empty `--out` is refused and writes
//! nothing; the Terraform root is never touched.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const MANIFEST: &str = "type = \"infrastructure\"\ntargets = [\"server\"]\n";

const RESOURCES_VARS: &str = r#"project_id = "p"
region = "asia-south1"
kms_key_id = "projects/p/locations/asia-south1/keyRings/r/cryptoKeys/k"
database_archive_bucket = "axiom-archives"
backup_buckets = {
  "asia-south1" = "axiom-backups-as1"
  "asia-southeast1" = "axiom-backups-ase1"
  "australia-southeast1" = "axiom-backups-au1"
}
enable_resource_connection_tokens = true
enable_move_receipt_key = true
"#;

/// (root under the workspace, vars)
const ROOTS: &[(&str, Option<&str>)] = &[
    ("axiom-backend/infra/data-editor", None),
    ("axiom-backend/infra/deployments-hosting", None),
    ("axiom-backend/infra/deployments-hosting-control", None),
    ("axiom-backend/infra/project-auth", None),
    ("axiom-backend/infra/project-resources", Some(RESOURCES_VARS)),
    ("axiom-backend/infra/runtime-data", None),
    ("synthetic/aws", None),
];

fn tf_tests() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../acore/crates/axiom-terraform/tests")
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let p = e.unwrap().path();
        let target = to.join(p.file_name().unwrap());
        if p.is_dir() {
            copy_tree(&p, &target);
        } else {
            std::fs::copy(&p, &target).unwrap();
        }
    }
}

/// Every file under `dir` with its bytes, sorted by path.
fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(d: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, out);
            } else {
                out.push((p.clone(), std::fs::read(&p).unwrap()));
            }
        }
    }
    let mut v = vec![];
    walk(dir, &mut v);
    v.sort();
    v
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn axiom(ws: &Path, project: &Path, args: &[&str]) -> Output {
    let bin = std::env::var("TFCLI_AXIOM_BIN").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(env!("CARGO_BIN_EXE_axiom-cli")));
    Command::new(bin)
        .current_dir(ws)
        .arg("infra")
        .arg("--project")
        .arg(project)
        .args(args)
        .env("CI", "true")
        .env("HOME", ws.join(".home"))
        .env("NO_COLOR", "1")
        .env("AXIOM_TELEMETRY", "0")
        .env("AXIOM_NO_UPDATE_CHECK", "1")
        .env("AXIOM_CLOUD_URL", "http://invalid.invalid")
        .output()
        .unwrap()
}

fn text(o: &Output) -> String {
    format!("status: {}\nstdout:\n{}\nstderr:\n{}", o.status, String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

fn json(o: &Output) -> Value {
    serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{e}\n{}", text(o)))
}

#[test]
fn c16_8_convert_through_the_cli() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().canonicalize().unwrap();
    write(&ws.join("AxiomWorkspace.toml"), b"# workspace marker\n");
    std::fs::create_dir_all(ws.join(".home")).unwrap();
    copy_tree(&tf_tests().join("corpus/infra"), &ws.join("axiom-backend/infra"));
    copy_tree(&tf_tests().join("fixtures/synthetic-aws"), &ws.join("synthetic/aws"));
    let roots_before = snapshot(&ws.join("axiom-backend"));
    let synthetic_before = snapshot(&ws.join("synthetic"));
    let mut totals = (0u64, 0u64, 0u64);
    for (i, (root, vars)) in ROOTS.iter().enumerate() {
        let source = ws.join(format!("apps/source{i}"));
        let mut head = format!(
            "amends \"axiom-terraform:../../{root}\"\nproject(id: \"convert.source{i}\", version: \"0.1.0\")\nenvironment dev(mode: EnvironmentMode.emulated)\n"
        );
        if let Some(v) = vars {
            write(&source.join("root.tfvars"), v.as_bytes());
            head.push_str("terraform(evidence: TerraformEvidence.source, vars: [\"root.tfvars\"])\n");
        } else {
            head.push_str("terraform(evidence: TerraformEvidence.source)\n");
        }
        write(&source.join("AxiomDeps.toml"), MANIFEST.as_bytes());
        write(&source.join("main.acore"), head.as_bytes());

        // A non-empty --out is refused and nothing is written there.
        let busy = ws.join(format!("apps/busy{i}"));
        write(&busy.join("keep.txt"), b"x");
        let o = axiom(&ws, &source, &["import", "convert", "--out", busy.to_str().unwrap()]);
        assert_eq!(o.status.code(), Some(1), "{root}: {}", text(&o));
        assert!(String::from_utf8_lossy(&o.stderr).contains("is not empty"), "{root}: {}", text(&o));
        assert_eq!(std::fs::read_dir(&busy).unwrap().count(), 1, "{root}: nothing written to a refused --out");

        // Convert, selecting the root by its directory as written.
        let out_dir = ws.join(format!("apps/convert{i}"));
        let o = axiom(&ws, &source, &["--json", "import", "convert", "--from", &format!("../../{root}"), "--out", out_dir.to_str().unwrap()]);
        assert!(o.status.success(), "{root}: {}", text(&o));
        let doc = json(&o);
        assert_eq!(doc["amends"], format!("../../{root}"), "{root}");
        if vars.is_some() {
            assert_eq!(doc["vars"], serde_json::json!([format!("../source{i}/root.tfvars")]), "{root}");
        }
        let counts = &doc["counts"];
        let secrets = counts["needsPurpose"].as_u64().unwrap();
        totals.0 += counts["promoted"].as_u64().unwrap();
        totals.1 += secrets;
        totals.2 += counts["external"].as_u64().unwrap();

        // The coverage report beside the draft is `import report`'s, byte for byte.
        let report = axiom(&ws, &source, &["--json", "import", "report"]);
        assert!(report.status.success(), "{root}: {}", text(&report));
        let written = std::fs::read(out_dir.join("axiom-terraform-report.json")).unwrap();
        assert_eq!(written, report.stdout.strip_suffix(b"\n").unwrap(), "{root}: report differs from `import report`");

        // The draft parses and fails check only on the purpose placeholders.
        let check = axiom(&ws, &out_dir, &["--json", "check"]);
        let c = json(&check);
        let errors: Vec<&Value> = c["diagnostics"].as_array().unwrap().iter().filter(|d| d["severity"] == "error").collect();
        let not_476: Vec<&&Value> = errors.iter().filter(|d| d["code"] != "AIN476").collect();
        assert!(not_476.is_empty(), "{root}: {not_476:#?}\n{}", std::fs::read_to_string(out_dir.join("main.acore")).unwrap());
        assert_eq!(errors.len() as u64, secrets, "{root}: one AIN476 per secret");
        assert_eq!(check.status.code(), Some(if secrets > 0 { 1 } else { 0 }), "{root}: {}", text(&check));

        // A second convert into the same (now non-empty) folder is refused.
        let again = axiom(&ws, &source, &["import", "convert", "--out", out_dir.to_str().unwrap()]);
        assert_eq!(again.status.code(), Some(1), "{root}: {}", text(&again));
    }
    eprintln!("C16-8 totals: promoted {}, secrets {}, external {}", totals.0, totals.1, totals.2);
    assert!(totals.0 > 0 && totals.1 > 0 && totals.2 > 0, "{totals:?}");
    // The Terraform roots are only read.
    assert_eq!(snapshot(&ws.join("axiom-backend")), roots_before);
    assert_eq!(snapshot(&ws.join("synthetic")), synthetic_before);
}
