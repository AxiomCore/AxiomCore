//! `axiom server package --target function-*` (IF12 DC12-11, C12-11; DC12-12). Offline;
//! no Docker. The bootstrap is a stand-in ELF header: packaging seals it, never runs it.
use std::io::Read;
use std::path::Path;
use std::process::{Command, Output};

const SOURCE: &str = r#"project(id: "docs.hello", version: "1.0.0")
variant default(include: ["*"])
model Greeting { message: String }
action hello(kind: ActionKind.query, output: Models.Greeting) {
  managed { return {message: "Hello from Acore"} }
}
endpoint hello(method: GET, path: "/hello") {
  handle(action: Actions.hello)
  response(type: Models.Greeting)
}
"#;
const DEPS: &str = "type = \"backend\"\ntargets = [\"server\"]\naudiences = [\"web\"]\n";

fn cli(directory: &Path, arguments: &[&str], bootstrap: Option<&Path>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_axiom-cli"));
    command
        .current_dir(directory)
        .args(arguments)
        .env("HOME", directory.join("home"))
        .env("XDG_CACHE_HOME", directory.join("home/.cache"))
        .env_remove("AXIOM_CLOUD_URL")
        .env_remove("AXIOM_REFERRAL_CODE")
        .env_remove("AXIOM_FUNCTION_BOOTSTRAP")
        .env("CI", "true");
    if let Some(path) = bootstrap {
        command.env("AXIOM_FUNCTION_BOOTSTRAP", path);
    }
    command.output().unwrap()
}
fn ok(output: &Output) -> String {
    assert!(output.status.success(), "stdout: {}\nstderr: {}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout.clone()).unwrap()
}
fn json(output: &Output) -> serde_json::Value {
    serde_json::from_str(&ok(output)).unwrap()
}
fn refused(output: &Output) -> String {
    assert!(!output.status.success(), "unexpected success: {}", String::from_utf8_lossy(&output.stdout));
    String::from_utf8_lossy(&output.stderr).into_owned()
}
/// A 64-bit little-endian ELF header for `machine` (0x3e x86_64, 0xb7 aarch64).
fn elf(machine: u8) -> Vec<u8> {
    let mut data = vec![0u8; 4096];
    data[..6].copy_from_slice(b"\x7fELF\x02\x01");
    data[18] = machine;
    data
}

#[test]
fn aws_function_zip_has_bootstrap_and_bundle_and_is_reproducible() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::create_dir(d.join("home")).unwrap();
    std::fs::write(d.join("main.acore"), SOURCE).unwrap();
    std::fs::write(d.join("AxiomDeps.toml"), DEPS).unwrap();
    std::fs::write(d.join("amd64"), elf(0x3e)).unwrap();
    ok(&cli(d, &["build", "main.acore", "--out", "backend.axiom"], None));
    ok(&cli(d, &["server", "deployment", "backend.axiom", "backend.server.json", "--output", "deployment.json"], None));
    let package = |target: &str, extra: &[&str], bootstrap: Option<&Path>| {
        let base = ["server", "package", "backend.axiom", "backend.server.json", "--deployment", "deployment.json", "--target", target];
        cli(d, &[&base[..], extra].concat(), bootstrap)
    };
    let amd64 = d.join("amd64");

    // The shipped pin decides the default: while publishing is owner-gated (L12-3) no
    // bootstrap is pinned, and the refusal names the test/debug override.
    let pin: serde_json::Value = serde_json::from_str(include_str!("../function-bootstrap.json")).unwrap();
    if pin["artifacts"]["linux-amd64"].is_null() {
        let error = refused(&package("function-aws-amd64", &["--output", "unpinned.zip"], None));
        assert!(error.contains("AXPACKAGE_BOOTSTRAP_UNPINNED") && error.contains("AXIOM_FUNCTION_BOOTSTRAP"), "{error}");
        assert!(!d.join("unpinned.zip").exists());
    }

    // C12-11: the zip holds `bootstrap` (0755) and `bundle/`, the release sealed with it.
    let first = json(&package("function-aws-amd64", &["--output", "a.zip"], Some(&amd64)));
    assert_eq!((first["format"].as_str(), first["target"].as_str()), (Some("axiom-function-zip/v1"), Some("function-aws-amd64")));
    assert_eq!(first["bootstrap"]["source"], "override");
    assert_eq!(first["bundle"]["profile"], "function-aws-amd64");
    assert_eq!(first["bundle"]["platform"], "x86_64-linux");
    let sha256 = first["sha256"].as_str().unwrap();
    assert_eq!(first["uploadKey"], format!("{sha256}.zip"));
    let mut archive = zip::ZipArchive::new(std::fs::File::open(d.join("a.zip")).unwrap()).unwrap();
    let names = (0..archive.len()).map(|i| archive.by_index(i).unwrap().name().to_owned()).collect::<Vec<_>>();
    assert_eq!(names[..2], ["bootstrap", "bundle/"]);
    for required in ["bootstrap", "bundle/", "bundle/release.json", "bundle/bin/axiom", "bundle/contract.axiom", "bundle/contract.server.json", "bundle/deployment.json", "bundle/launch.json"] {
        assert!(names.iter().any(|n| n == required), "{required} missing from {names:?}");
    }
    assert!(names.iter().all(|n| n == "bootstrap" || n.starts_with("bundle/")), "{names:?}");
    for (name, mode) in [("bootstrap", 0o755), ("bundle/bin/axiom", 0o755), ("bundle/release.json", 0o644)] {
        let mut entry = archive.by_name(name).unwrap();
        assert_eq!(entry.unix_mode().unwrap() & 0o777, mode, "{name}");
        if mode == 0o755 {
            let mut data = vec![];
            entry.read_to_end(&mut data).unwrap();
            assert_eq!(data, elf(0x3e), "{name} is the sealed bootstrap");
        }
    }
    let mut release = String::new();
    archive.by_name("bundle/release.json").unwrap().read_to_string(&mut release).unwrap();
    let release: serde_json::Value = serde_json::from_str(&release).unwrap();
    assert_eq!((release["profile"].as_str(), release["runtime"]["architecture"].as_str()), (Some("function-aws-amd64"), Some("x86_64")));

    // Reproducible: the same inputs give the same sha256.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let second = json(&package("function-aws-amd64", &["--output", "b.zip"], Some(&amd64)));
    assert_eq!(second["sha256"], first["sha256"]);
    assert_eq!(std::fs::read(d.join("a.zip")).unwrap(), std::fs::read(d.join("b.zip")).unwrap());

    // Immutable output; a bootstrap for the wrong architecture; container-only flags.
    assert!(refused(&package("function-aws-amd64", &["--output", "a.zip"], Some(&amd64))).contains("immutable"));
    let error = refused(&package("function-aws-arm64", &["--output", "arm.zip"], Some(&amd64)));
    assert!(error.contains("AXPACKAGE_BOOTSTRAP_PLATFORM"), "{error}");
    assert!(!d.join("arm.zip").exists());
    assert!(std::fs::read_dir(d).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with(".axiom-")), "staging left behind");
    assert!(refused(&package("function-aws-amd64", &["--output-input", "in"], Some(&amd64))).contains("AXPACKAGE_CONTAINER_ONLY"));

    // GCP (DC12-12): assessed against the function profile, packaged as the IF10 image input.
    let gcp = json(&package("function-gcp-amd64", &["--output-input", "gcp-input"], None));
    assert_eq!(gcp["metadata"]["target"], "container-amd64");
    assert_eq!((gcp["function"]["target"].as_str(), gcp["function"]["imageTarget"].as_str()), (Some("function-gcp-amd64"), Some("container-amd64")));
    assert_eq!(gcp["function"]["env"]["AXIOM_FUNCTION_CONTRACT"], "1");
    assert!(d.join("gcp-input/input.json").exists());
}
