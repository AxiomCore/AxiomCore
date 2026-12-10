//! `axiom infra rollback --env <e> <workload>` (IF10 DC10-19, C10-23) and
//! the apply-phase report (DC10-7, C10-11) of `axiom infra apply`.
//!
//! **Rollback** is the engine's fast path ([`infra_engine::rollback`]):
//! traffic moves back to the workload's previous slot (ECS) or revision
//! (Cloud Run). Nothing is built and no migration runs. The engine refuses
//! with `AXINFRA_ROLLBACK_INCOMPATIBLE`, naming each difference, when the
//! previous version no longer fits the current state (bindings, deliveries,
//! network, provider, runAs, runtime or scheduler changed since), when there
//! is no previous version, or while a rollout is in flight. The CLI refuses
//! the same way, before any sandbox or cloud is touched, when the project no
//! longer declares the workload: a full rollback is a forward apply of the
//! previous contract (assumption 4).
//!
//! **Apply phases.** The engine runs a change set that has workload or
//! migration rows in seven phases (widen → data → migrate → rollout → route
//! → narrow → delete, `infra_engine::order`). `apply` prints one line per
//! step on stderr as it starts, under a header per phase, and reports the
//! step log with each step's outcome (`steps` in `--json`), plus where the
//! apply stopped: a failed migration stops before any rollout, a failed
//! rollout before any routing, narrowing or delete.
use super::infra_engine::{exit, target, Done, Fail, Project, Res};
use infra_engine::apply::{ApplySummary, Outcome};
use infra_engine::order::{Phase, ProgressHook, StepRecord};
use infra_engine::rollback::{rollback, RollbackRequest, RollbackSummary};
use infra_engine::{codes, StateStore, Target};
use infra_model::plan::Plan;
use serde_json::{json, Value};
use std::io::Write;
use std::sync::{Arc, Mutex};

/// Number of apply phases (`infra_engine::order::Phase`).
pub const PHASES: u8 = 7;

/// `api` → `workload.api`; `workload.api` stays.
pub fn workload_id(name: &str) -> String {
    if name.starts_with("workload.") { name.to_owned() } else { format!("workload.{name}") }
}

/// `axiom infra rollback`.
pub(super) async fn cmd_rollback(p: &Project, env: &str, workload: &str) -> Res {
    // Live environments are refused before any sandbox or credential.
    p.emulated(env)?;
    let id = workload_id(workload);
    declared(p.plan(), &id)?;
    let (target, run) = target(p, env).await?;
    let _sandbox_lock = match &run {
        Some(r) => Some(r.sup.lock("infra rollback", &super::infra_sandbox::Stderr)?),
        None => None,
    };
    let store = p.store()?;
    rollback_with(p.plan(), env, &id, &store, &target, None).await
}

/// The project must still declare the workload (module docs).
pub fn declared(plan: &Plan, id: &str) -> std::result::Result<(), Fail> {
    if plan.workloads.iter().any(|w| w.id == id) {
        return Ok(());
    }
    Err(Fail::new(
        codes::ROLLBACK_INCOMPATIBLE,
        format!("{id}: the project no longer declares this workload; roll back by applying the previous contract (`axiom infra apply`)"),
    ))
}

/// The rollback against a bound target and state store; `clock` `None` is
/// the wall clock (tests pass a fake one).
pub async fn rollback_with(
    plan: &Plan,
    env: &str,
    id: &str,
    store: &dyn StateStore,
    target: &Target,
    clock: Option<Arc<dyn infra_model::rollout::Clock>>,
) -> Res {
    let req = RollbackRequest {
        plan,
        environment: env,
        instance: None,
        workload: id,
        store,
        holder: format!("axiom pid {} (rollback)", std::process::id()),
        clock,
    };
    match rollback(&req, target).await {
        Ok(done) => Ok(rolled_back(id, &done)),
        Err(e) => {
            let refused = e.code == codes::ROLLBACK_INCOMPATIBLE;
            let fail = Fail::from(e);
            Err(if refused { fail.data(json!({"workload": id, "refused": true})) } else { fail.data(json!({"workload": id})) })
        }
    }
}

fn rolled_back(id: &str, done: &RollbackSummary) -> Done {
    let j = json!({
        "workload": id,
        "serving": done.serving,
        "replaced": done.replaced,
        "build": false,
        "migration": false,
    });
    let human = format!(
        "Rolled back {id}: traffic is on {} (was {}).\nNo image was built and no migration ran. `axiom infra rollback` again returns to {}.\n",
        done.serving, done.replaced, done.replaced
    );
    Done { exit: exit::OK, json: j, human }
}

// ---------------------------------------------------------------------------
// Apply phases

/// The `[n/7 name]` label of a phase.
pub fn label(p: Phase) -> String {
    format!("{}/{PHASES} {}", p as u8, p.as_str())
}

/// A progress hook for `ApplyRequest::progress` that writes one line per
/// step to `out`, with a header whenever the phase changes.
pub fn progress_to<W: Write + Send + 'static>(out: W) -> ProgressHook {
    let state: Mutex<(W, Option<Phase>)> = Mutex::new((out, None));
    Arc::new(move |st: &StepRecord| {
        let Ok(mut g) = state.lock() else { return };
        let (w, last) = &mut *g;
        if *last != Some(st.phase) {
            let _ = writeln!(w, "Phase {}", label(st.phase));
            *last = Some(st.phase);
        }
        let _ = writeln!(w, "  {} {}", st.what, st.resource);
        let _ = w.flush();
    })
}

/// Stderr progress, unless `AXIOM_INFRA_PROGRESS=0`.
pub fn stderr_progress() -> Option<ProgressHook> {
    if std::env::var("AXIOM_INFRA_PROGRESS").is_ok_and(|v| v == "0") {
        return None;
    }
    Some(progress_to(std::io::stderr()))
}

fn outcome_word(o: &Outcome) -> &'static str {
    match o {
        Outcome::Noop => "noop",
        Outcome::Applied => "applied",
        Outcome::Retained => "retained",
        Outcome::Scheduled { .. } => "scheduled",
        Outcome::Failed { .. } => "failed",
        Outcome::Skipped { .. } => "skipped",
        Outcome::NeedsReplan { .. } => "needsReplan",
        Outcome::Waiting { .. } => "waiting",
        Outcome::Blocked { .. } => "blocked",
    }
}

/// The phase a failed step stopped the apply in, with the phases it
/// skipped (`infra_engine::order::stops_after`).
pub fn stopped(summary: &ApplySummary) -> Option<(Phase, Phase)> {
    summary
        .steps
        .iter()
        .filter(|st| summary.result(&st.resource).is_some_and(|r| matches!(r.outcome, Outcome::Failed { .. })))
        .filter_map(|st| infra_engine::order::stops_after(st.phase).map(|next| (st.phase, next)))
        .min()
}

/// The step log as JSON (`steps`, `stoppedIn`) and as text. `None` when
/// the apply ran no phased step (a change set with no workload or
/// migration row keeps the single pre-IF10 phase and an empty log).
pub fn phase_report(summary: &ApplySummary) -> Option<(Value, String)> {
    if summary.steps.is_empty() || !summary.steps.iter().any(|s| matches!(s.phase, Phase::Migrate | Phase::Rollout)) {
        return None;
    }
    let mut steps = Vec::new();
    let mut text = String::from("Apply phases:\n");
    let mut last = None;
    for st in &summary.steps {
        let outcome = summary.result(&st.resource).map(|r| outcome_word(&r.outcome)).unwrap_or("started");
        steps.push(json!({
            "phase": st.phase.as_str(),
            "phaseNumber": st.phase as u8,
            "resource": st.resource,
            "what": st.what,
            "outcome": outcome,
        }));
        if last != Some(st.phase) {
            text.push_str(&format!("  {}\n", label(st.phase)));
            last = Some(st.phase);
        }
        text.push_str(&format!("    {} {} → {outcome}\n", st.what, st.resource));
    }
    let mut j = json!({"steps": steps});
    if let Some((failed, next)) = stopped(summary) {
        j["stoppedIn"] = json!(failed.as_str());
        let why = if failed == Phase::Migrate {
            "a migration failed, so no workload rolled out and nothing was narrowed or deleted"
        } else {
            "a rollout failed, so no routing changed and nothing was narrowed or deleted; the running version keeps serving"
        };
        text.push_str(&format!("Stopped in phase {}: {why} (phases {} to {PHASES} skipped).\n", label(failed), next as u8));
    }
    Some((j, text))
}

#[cfg(test)]
mod tests {
    //! C10-11 (CLI) and C10-23 (command) against the engine's fake driver
    //! (`infra_engine::testing`), on AWS and GCP shapes.
    use super::*;
    use infra_engine::apply::ApplyRequest;
    use infra_engine::derived::Release;
    use infra_engine::testing::{FakeRollout, Harness, Op, PlanBuilder};
    use infra_model::driver::{DriverError, ErrorCategory};
    use infra_model::value::{RecordField, TypedValue};
    use infra_model::ProviderKind;

    const ENV: &str = "staging";

    fn s(v: &str) -> TypedValue {
        TypedValue::String(v.into())
    }

    fn shop(provider: ProviderKind) -> PlanBuilder {
        let route = TypedValue::Record(vec![RecordField { name: "path".into(), value: s("/") }, RecordField { name: "to".into(), value: s("workload.api") }]);
        PlanBuilder::new()
            .provider_kind(provider)
            .resource("sqlDatabase.main", vec![])
            .resource("network.main", vec![("addressSpace", s("10.20.0.0/16"))])
            .resource("ingress.web", vec![("routes", TypedValue::List(vec![route]))])
            .resource("topic.old", vec![])
            .workload("workload.api", &[("db", "sqlDatabase.main")])
    }

    fn release(api: &str, schema: &str) -> Release {
        let mut r = Release::default();
        r.digests.insert("workload.api".into(), api.into());
        r.schemas.insert("sqlDatabase.main".into(), schema.into());
        r
    }

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl Buf {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    /// Plan and apply with the CLI's progress hook writing to a buffer.
    async fn apply_with_progress(h: &mut Harness, p: &Plan) -> (ApplySummary, String) {
        let planned = h.plan(p, ENV).await.unwrap();
        let approved = h.approve(p, &planned).unwrap();
        let buf = Buf::default();
        let mut req = ApplyRequest::new(p, &planned.change_set, &approved, &h.store);
        req.release = h.release.clone();
        req.clock = h.clock.clone();
        req.progress = Some(progress_to(buf.clone()));
        let sum = infra_engine::apply(&req, &h.target).await.unwrap();
        (sum, buf.text())
    }

    fn line_of(text: &str, needle: &str) -> usize {
        text.lines().position(|l| l.contains(needle)).unwrap_or_else(|| panic!("`{needle}` not in:\n{text}"))
    }

    #[tokio::test]
    async fn c10_11_cli_shows_each_phase_in_engine_order() {
        for provider in [ProviderKind::Aws, ProviderKind::Gcp] {
            let mut h = Harness::with_if10(&format!("cli10-order-{provider}"), provider, FakeRollout::new());
            h.release = Some(release("sha256:v1", "sha256:s1"));
            let p = shop(provider).build();
            let (sum, progress) = apply_with_progress(&mut h, &p).await;
            assert!(sum.complete, "{:#?}", sum.results);
            let (j, text) = phase_report(&sum).expect("phased apply");
            // Progress (live, stderr) and report agree with the engine's step log.
            let steps = j["steps"].as_array().unwrap();
            assert_eq!(steps.len(), sum.steps.len());
            let nums: Vec<u64> = steps.iter().map(|x| x["phaseNumber"].as_u64().unwrap()).collect();
            assert!(nums.windows(2).all(|w| w[0] <= w[1]), "{nums:?}");
            assert!(steps.iter().all(|x| x["outcome"] == "applied"), "{steps:?}");
            assert!(j.get("stoppedIn").is_none());
            // widen → data → migrate → rollout/route, in both outputs.
            for out in [&progress, &text] {
                let w = line_of(out, "1/7 widen");
                let d = line_of(out, "2/7 data");
                let m = line_of(out, "3/7 migrate");
                assert!(w < d && d < m, "{provider}:\n{out}");
                assert!(m < line_of(out, "migration.main") && line_of(out, "migration.main") < line_of(out, "workload.api"), "{provider}:\n{out}");
                assert!(line_of(out, "sqlDatabase.main") < m, "{provider}:\n{out}");
            }
            // AWS: the routed workload follows its ingress in the route phase (E-D104).
            let wl_phase = if provider == ProviderKind::Aws { "5/7 route" } else { "4/7 rollout" };
            assert!(line_of(&progress, wl_phase) < line_of(&progress, "workload.api"), "{progress}");
        }
    }

    #[tokio::test]
    async fn c10_11_cli_failing_migration_stops_before_rollout() {
        for provider in [ProviderKind::Aws, ProviderKind::Gcp] {
            let roll = FakeRollout::new();
            let mut h = Harness::with_if10(&format!("cli10-migfail-{provider}"), provider, roll.clone());
            h.release = Some(release("sha256:v1", "sha256:s1"));
            let p = shop(provider).build();
            h.converge(&p, ENV).await;
            let p2 = shop(provider).without("topic.old").build();
            h.release = Some(release("sha256:v2", "sha256:s2"));
            h.driver.inject(Op::Update, "migration.main", DriverError::new(ErrorCategory::Validation, codes::MIGRATION_FAILED, "migration task exited 1"));
            let (sum, progress) = apply_with_progress(&mut h, &p2).await;
            assert!(!sum.complete);
            assert_eq!(sum.error().unwrap().code, codes::MIGRATION_FAILED);
            let (j, text) = phase_report(&sum).unwrap();
            assert_eq!(j["stoppedIn"], "migrate", "{j}");
            assert!(text.contains("Stopped in phase 3/7 migrate") && text.contains("phases 4 to 7 skipped"), "{text}");
            // Nothing from phase 4 on started: no rollout line, no delete.
            assert!(!progress.contains("4/7") && !progress.contains("5/7") && !progress.contains("7/7"), "{provider}:\n{progress}");
            assert!(roll.calls().is_empty(), "{:?}", roll.calls());
            assert!(matches!(sum.result("workload.api").unwrap().outcome, Outcome::Skipped { .. }));
        }
    }

    #[tokio::test]
    async fn c10_23_rollback_command_fast_path_then_refusal() {
        for provider in [ProviderKind::Aws, ProviderKind::Gcp] {
            let roll = FakeRollout::new();
            let mut h = Harness::with_if10(&format!("cli10-rollback-{provider}"), provider, roll.clone());
            let p = shop(provider).build();
            h.release = Some(release("sha256:v1", "sha256:s1"));
            h.converge(&p, ENV).await;
            h.release = Some(release("sha256:v2", "sha256:s1"));
            h.converge(&p, ENV).await;
            h.driver.reset_calls();
            let done = match rollback_with(&p, ENV, "workload.api", &h.store, &h.target, h.clock.clone()).await {
                Ok(d) => d,
                Err(f) => panic!("{provider}: {}: {}", f.code, f.message),
            };
            assert!(done.json["serving"].as_str().unwrap().starts_with("sha256:v1"), "{}", done.json);
            assert!(done.json["replaced"].as_str().unwrap().starts_with("sha256:v2"), "{}", done.json);
            assert_eq!(done.json["build"], false);
            assert!(done.human.contains("No image was built and no migration ran"));
            // No build and no migration: only reads reach the driver; the
            // rollout ops moved the traffic.
            assert!(h.driver.calls().iter().all(|(op, _, _)| *op == Op::Read), "{:?}", h.driver.calls());
            assert!(roll.calls_of("start").last().unwrap().2.starts_with("sha256:v1"));

            // Incompatible: the bindings changed after the previous version.
            h.release = Some(release("sha256:v3", "sha256:s1"));
            h.converge(&p, ENV).await;
            let p4 = shop(provider).resource("bucket.files", vec![]).workload("workload.api", &[("db", "sqlDatabase.main"), ("files", "bucket.files")]).build();
            h.converge(&p4, ENV).await;
            let f = rollback_with(&p4, ENV, "workload.api", &h.store, &h.target, h.clock.clone()).await.err().expect("refused");
            assert_eq!(f.code, codes::ROLLBACK_INCOMPATIBLE, "{}", f.message);
            assert!(f.message.contains("`binds`"), "{}", f.message);
            assert_eq!(f.data["refused"], true);
        }
    }

    #[test]
    fn rollback_refuses_a_workload_the_project_no_longer_declares() {
        let p = shop(ProviderKind::Aws).build();
        assert!(declared(&p, "workload.api").is_ok());
        let f = declared(&p, &workload_id("gone")).unwrap_err();
        assert_eq!(f.code, codes::ROLLBACK_INCOMPATIBLE);
        assert!(f.message.contains("workload.gone") && f.message.contains("previous contract"), "{}", f.message);
        assert_eq!(workload_id("api"), "workload.api");
        assert_eq!(workload_id("workload.api"), "workload.api");
    }

    #[test]
    fn content_sha256_is_a_sorted_manifest_digest() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        // Same files, written in different orders: same digest.
        std::fs::create_dir_all(a.path().join("assets")).unwrap();
        std::fs::write(a.path().join("index.html"), "<p>hi</p>").unwrap();
        std::fs::write(a.path().join("assets/app.js"), "1").unwrap();
        std::fs::create_dir_all(b.path().join("assets")).unwrap();
        std::fs::write(b.path().join("assets/app.js"), "1").unwrap();
        std::fs::write(b.path().join("index.html"), "<p>hi</p>").unwrap();
        let da = super::super::infra_engine::content_sha256(a.path()).unwrap();
        assert_eq!(da, super::super::infra_engine::content_sha256(b.path()).unwrap());
        assert_eq!(da.len(), 64);
        assert!(da.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)));
        // The manifest is `<sha>  <path>` lines in path order.
        use sha2::Digest;
        let h = |x: &str| hex::encode(sha2::Sha256::digest(x.as_bytes()));
        let manifest = format!("{}  assets/app.js\n{}  index.html\n", h("1"), h("<p>hi</p>"));
        assert_eq!(da, h(&manifest));
        // One changed byte changes it.
        std::fs::write(b.path().join("assets/app.js"), "2").unwrap();
        assert_ne!(da, super::super::infra_engine::content_sha256(b.path()).unwrap());
        // A symbolic link is refused.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc/hostname", a.path().join("leak")).unwrap();
            let e = super::super::infra_engine::content_sha256(a.path()).unwrap_err();
            assert!(e.message.contains("symbolic links"), "{}", e.message);
        }
    }

    #[test]
    fn order_note_is_shown() {
        let notes = vec!["Reachability for x".to_owned(), "apply order: widen (network.main) → migrate (migration.main)".to_owned()];
        assert_eq!(super::super::infra_engine::order_human(&notes), "Apply order: widen (network.main) → migrate (migration.main)\n");
    }
}
