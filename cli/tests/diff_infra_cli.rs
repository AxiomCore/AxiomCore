//! `axiom diff` for infrastructure documents (IF18 C18-1).
//!
//! Fixtures under `tests/fixtures/diff_infra/`: two plans (one bucket added,
//! one queue property changed, one bind widened, resources reordered), two
//! change sets, a contract, a built contract package and a state document.
//! Nothing here needs the network or a sandbox.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/diff_infra")
}

fn axiom(args: &[&str]) -> Output {
    let home = tempfile::tempdir().unwrap();
    Command::new(env!("CARGO_BIN_EXE_axiom-cli"))
        .current_dir(fixtures())
        .args(args)
        .env("CI", "true")
        .env("HOME", home.path())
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

fn ok(args: &[&str]) -> String {
    let o = axiom(args);
    assert!(o.status.success(), "{}", text(&o));
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn fails(args: &[&str], code: &str) -> String {
    let o = axiom(args);
    assert!(!o.status.success(), "{}", text(&o));
    let all = text(&o);
    assert!(all.contains(code), "expected {code}: {all}");
    all
}

#[test]
fn plans_infra_format_keys_changes_by_logical_id() {
    let out = ok(&["diff", "plan-old.json", "plan-new.json", "--format", "infra"]);
    assert!(out.starts_with("axiom-infrastructure-plan/v1: plan-old.json → plan-new.json"), "{out}");
    // The bucket added, by logical id.
    assert!(out.contains("Resources\n"), "{out}");
    assert!(out.contains("  + bucket.images  [kind bucket]"), "{out}");
    // The queue property changed, not a remove plus add (the list was reordered).
    assert!(out.contains("  ~ queue.orders\n      properties.visibility.value.duration: 30s → 60s"), "{out}");
    assert!(!out.contains("- bucket.uploads"), "{out}");
    assert!(!out.contains("~ bucket.uploads"), "{out}");
    // The grant widened.
    assert!(out.contains("Authority\n  + workload.api: orders  [to queue.orders]  (widened)"), "{out}");
    assert!(out.contains("Risks\n  ! authority widened: workload.api: orders"), "{out}");
    // Digest fields land in Other.
    assert!(out.contains("Other\n  ~ sourceSha256: "), "{out}");
    assert!(out.contains("2 added, 0 removed, 1 modified, 1 other field change"), "{out}");
}

#[test]
fn plans_render_in_the_existing_formats() {
    let t = ok(&["diff", "plan-old.json", "plan-new.json", "--format", "text"]);
    assert!(t.contains("bucket.images"), "{t}");
    let s = ok(&["diff", "plan-old.json", "plan-new.json", "--format", "semantic"]);
    assert!(s.contains("bucket.images"), "{s}");
    let a = ok(&["diff", "plan-old.json", "plan-new.json", "--format", "atom"]);
    assert!(a.contains("\"$.resources['bucket.images']\""), "{a}");
    assert!(a.contains("\"$.resources['queue.orders'].properties.visibility.value.duration\""), "{a}");
    let c = ok(&["diff", "plan-old.json", "plan-new.json"]);
    assert!(c.contains("bucket.images"), "{c}");
}

#[test]
fn change_sets_show_actions_authority_and_listed_risks() {
    let out = ok(&["diff", "change-old.json", "change-new.json", "--format", "infra"]);
    assert!(out.contains("  + bucket.images  [action create]"), "{out}");
    assert!(out.contains("  ~ queue.orders\n"), "{out}");
    assert!(out.contains("action: update → replace"), "{out}");
    assert!(out.contains("+ changed.fifo: true"), "{out}");
    assert!(out.contains("Authority\n  + authority: workload.api orders.send  [change add, grant orders.send]  (widened)"), "{out}");
    assert!(out.contains("Risks\n  + replace queue.orders  [class replace]"), "{out}");
    // Derived risks are not added to a change set's own list.
    assert!(!out.contains("  ! "), "{out}");
}

#[test]
fn identical_documents_report_no_changes() {
    let out = ok(&["diff", "plan-old.json", "plan-old.json", "--format", "infra"]);
    assert!(out.trim_end().ends_with("No changes."), "{out}");
}

#[test]
fn a_format_mismatch_is_refused() {
    fails(&["diff", "contract.json", "plan-new.json"], "AXDIFF_FORMAT_MISMATCH");
    // A built contract package reads as its contract.
    fails(&["diff", "contract.axiom", "plan-new.json", "--format", "infra"], "AXDIFF_FORMAT_MISMATCH");
    let out = ok(&["diff", "contract.axiom", "contract.json", "--format", "infra"]);
    assert!(out.starts_with("axiom-infrastructure-contract/v1:"), "{out}");
    // One infrastructure document and one other file.
    let dir = tempfile::tempdir().unwrap();
    let other = dir.path().join("other.json");
    std::fs::write(&other, "{\"name\": \"x\"}").unwrap();
    fails(&["diff", "plan-old.json", other.to_str().unwrap()], "AXDIFF_FORMAT_MISMATCH");
    // A single infrastructure document has no lockfile baseline.
    fails(&["diff", "plan-old.json"], "AXDIFF_FORMAT_MISMATCH");
}

#[test]
fn state_documents_are_refused() {
    let all = fails(&["diff", "state.json", "state.json"], "AXDIFF_STATE_FILE");
    assert!(all.contains("axiom infra state"), "{all}");
    fails(&["diff", "plan-old.json", "state.json"], "AXDIFF_STATE_FILE");
    fails(&["diff", "state.json"], "AXDIFF_STATE_FILE");
}

#[test]
fn acore_text_diff_is_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.acore");
    let b = dir.path().join("b.acore");
    std::fs::write(&a, "project(id: \"x\", version: \"1.0.0\")\n").unwrap();
    std::fs::write(&b, "project(id: \"x\", version: \"1.0.1\")\n").unwrap();
    let out = ok(&["diff", a.to_str().unwrap(), b.to_str().unwrap(), "--format", "text"]);
    assert!(out.contains("1.0.1"), "{out}");
}
