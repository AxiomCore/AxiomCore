//! `axiom infra instance list | extend | sweep`: the environment instances
//! of an instance template (IF14 DC14-4, part 50 §6.4).
//!
//! An instance is created by `axiom infra apply --env <template> --instance
//! <name> [--expires <duration>]` and destroyed by `axiom infra destroy
//! --env <template> --instance <name>`, which ends with the list pass that
//! proves nothing is left (DC14-7). This module adds the commands that act
//! on the template's instances as a set:
//!
//! * `list`: every stored instance with its serial, `createdAt`,
//!   `expiresAt` and whether it has expired. Reads the state store only (no
//!   sandbox, no driver, no lock).
//! * `extend`: moves one instance's `expiresAt` by a duration, never past
//!   `createdAt + 30d`, under the instance's writer lock. Works on an
//!   expired instance.
//! * `sweep`: destroys every expired instance, each with the list pass,
//!   and stops at the first that fails or leaves something behind
//!   (`AXINFRA_INSTANCE_LEFTOVER`). `--dry-run` lists them and calls no
//!   driver.
//!
//! Time is the system clock; the engine takes it as an input, so its tests
//! inject it.
use super::infra_engine::{self as eng, Done, Fail, Project, Res, Store};
use clap::Subcommand;
use infra_engine::instance::{self, SweepRequest};
use infra_engine::RunKind;
use infra_model::identity::InstanceIdGenerator;
use infra_model::enums::Mode as PlanMode;
use serde_json::{json, Value};
use std::path::Path;

#[derive(Debug, Subcommand)]
pub enum InstanceAction {
    /// List a template's instances, oldest key first.
    List {
        /// The instance template.
        #[arg(long = "env", value_name = "NAME")]
        env: String,
        /// Only instances whose expiry has passed.
        #[arg(long)]
        expired: bool,
    },
    /// Move an instance's expiry later (never past 30 days after it was created).
    Extend {
        /// The instance template.
        #[arg(long = "env", value_name = "NAME")]
        env: String,
        /// The instance.
        #[arg(long, value_name = "NAME")]
        instance: String,
        /// How much later (`12h`, `3d`), counted from the current expiry or now, whichever is later.
        #[arg(long, value_name = "DURATION")]
        by: String,
    },
    /// Destroy every expired instance of a template, each checked empty by listing the provider.
    ///
    /// Stops at the first instance that fails or leaves a resource behind.
    Sweep {
        /// The instance template.
        #[arg(long = "env", value_name = "NAME")]
        env: String,
        /// List the expired instances and change nothing (no provider is called).
        #[arg(long)]
        dry_run: bool,
    },
}

impl InstanceAction {
    fn name(&self) -> &'static str {
        match self {
            Self::List { .. } => "instance list",
            Self::Extend { .. } => "instance extend",
            Self::Sweep { .. } => "instance sweep",
        }
    }
}

pub async fn run(start: &Path, action: &InstanceAction, as_json: bool) -> anyhow::Result<()> {
    let result = dispatch(start, action).await;
    eng::emit(action.name(), as_json, result)
}

pub(super) async fn dispatch(start: &Path, action: &InstanceAction) -> Res {
    let p = Project::load(start)?;
    match action {
        InstanceAction::List { env, expired } => list(&p, env, *expired).await,
        InstanceAction::Extend { env, instance, by } => extend(&p, env, instance, by).await,
        InstanceAction::Sweep { env, dry_run } => sweep(&p, env, *dry_run).await,
    }
}

/// `<n><unit>` repeated, units `s`, `m`, `h`, `d` (`90m`, `1d12h`), in
/// milliseconds. Zero is refused.
pub(super) fn parse_duration_ms(text: &str) -> Result<u64, String> {
    let bad = || format!("`{text}` is not a duration (for example 30m, 12h, 3d, 1d12h)");
    let mut total: u64 = 0;
    let mut digits = String::new();
    let mut any = false;
    for c in text.trim().chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let unit: u64 = match c {
            's' => 1_000,
            'm' => 60_000,
            'h' => 3_600_000,
            'd' => 86_400_000,
            _ => return Err(bad()),
        };
        let n: u64 = digits.parse().map_err(|_| bad())?;
        total = n.checked_mul(unit).and_then(|v| total.checked_add(v)).ok_or_else(bad)?;
        digits.clear();
        any = true;
    }
    if !digits.is_empty() || !any {
        return Err(bad());
    }
    if total == 0 {
        return Err(format!("`{text}` is zero"));
    }
    Ok(total)
}

/// The template `env` (AIN228 when it is not one).
fn template<'a>(p: &'a Project, env: &str) -> Result<&'a infra_model::plan::PlanEnvironment, Fail> {
    let penv = p.declared(env)?;
    if penv.instances.is_none() {
        return Err(Fail::new("AIN228", format!("{env} is not an instance template")));
    }
    Ok(penv)
}

/// The store holding `env`'s instances, without a sandbox or driver: the
/// local store of an emulated template; a live template's configured store
/// (credentials and account guard first, as for `plan`).
async fn store_for(p: &Project, env: &str) -> Result<Store, Fail> {
    if p.declared(env)?.mode == PlanMode::Emulated {
        return Ok(Store::Local(p.store()?));
    }
    Ok(eng::engine_target(p, env).await?.store)
}

async fn list(p: &Project, env: &str, only_expired: bool) -> Res {
    let penv = template(p, env)?;
    let t = penv.instances.as_ref().expect("checked above");
    let store = store_for(p, env).await?;
    let now = eng::now()?;
    let rows = instance::list(store.as_dyn(), env, &now, only_expired)?;
    let mut human = format!(
        "Instances of `{env}` (max {}, maxAge {}h){}:\n",
        t.max,
        t.max_age_ms / 3_600_000,
        if only_expired { ", expired only" } else { "" }
    );
    if rows.is_empty() {
        human.push_str("  none\n");
    }
    for r in &rows {
        human.push_str(&format!("  {}\n", eng::instance_line(r)));
    }
    let j = json!({
        "environment": env,
        "template": eng::template_json(t),
        "now": now,
        "instances": rows.iter().map(eng::instance_json).collect::<Vec<_>>(),
        "count": rows.len(),
        "expired": rows.iter().filter(|r| r.expired).count(),
    });
    Ok(Done::ok(j, human))
}

async fn extend(p: &Project, env: &str, name: &str, by: &str) -> Res {
    let penv = template(p, env)?;
    penv.select_instance(Some(name)).map_err(eng::selection_fail)?;
    let by_ms = parse_duration_ms(by).map_err(|m| Fail::new(infra_engine::codes::INSTANCE_EXPIRY, format!("--by: {m}")))?;
    let store = store_for(p, env).await?;
    let now = eng::now()?;
    let before = store.as_dyn().read(&infra_model::identity::environment_key(env, Some(name)))?.and_then(|s| s.expires_at);
    let holder = format!("axiom pid {}", std::process::id());
    let summary = instance::extend(store.as_dyn(), penv, name, by_ms, &now, &holder)?;
    let after = summary.expires_at.clone();
    let human = format!(
        "Extended {}: expires {} (was {})\n",
        summary.key,
        after.as_ref().map(|t| t.as_str()).unwrap_or("?"),
        before.as_ref().map(|t| t.as_str()).unwrap_or("?")
    );
    Ok(Done::ok(json!({"environment": env, "instance": name, "key": summary.key, "previousExpiresAt": before, "expiresAt": after,
                       "createdAt": summary.created_at, "serial": summary.serial.0.to_string()}), human))
}

async fn sweep(p: &Project, env: &str, dry_run: bool) -> Res {
    template(p, env)?;
    let now = eng::now()?;
    if dry_run {
        // No sandbox, no driver: the store's listing only.
        let store = store_for(p, env).await?;
        let expired = instance::list(store.as_dyn(), env, &now, true)?;
        let mut human = format!("Would destroy {} expired instance(s) of `{env}` (dry run; nothing changed):\n", expired.len());
        for r in &expired {
            human.push_str(&format!("  {}\n", eng::instance_line(r)));
        }
        let j = json!({"environment": env, "dryRun": true, "now": now,
                       "expired": expired.iter().map(eng::instance_json).collect::<Vec<_>>(), "destroyed": [], "stopped": Value::Null});
        return Ok(Done::ok(j, human));
    }
    let bound = eng::engine_target(p, env).await?;
    // Part 70 §3.3: the sweep's destroys hold the sandbox lock, as apply does.
    let _sandbox_lock = match &bound.run {
        Some(r) => Some(r.sup.lock("infra instance sweep", &super::infra_sandbox::Stderr)?),
        None => None,
    };
    let locking = eng::WithOperation { inner: bound.store.as_dyn(), operation: "destroy" };
    let req = SweepRequest {
        plan: p.plan(),
        environment: env,
        store: &locking,
        now: now.clone(),
        dry_run: false,
        // A sweep never prompts: the schedule event and people alike.
        run: RunKind::Ci,
        holder: format!("axiom pid {} (sweep)", std::process::id()),
        cli: eng::CLI_VERSION.into(),
    };
    let report = instance::sweep(&req, &bound.target, &mut InstanceIdGenerator::os()).await?;
    let mut human = format!("Sweep of `{env}`: {} expired instance(s)\n", report.expired.len());
    let mut results = serde_json::Map::new();
    for (key, summary) in &report.summaries {
        let mut r = json!({"complete": summary.complete});
        if let Some(c) = &summary.cleanup {
            let (j, h) = eng::cleanup_json(c);
            r["cleanup"] = j;
            human.push_str(&format!("  {key}: {h}"));
        }
        results.insert(key.clone(), r);
    }
    // Outputs of destroyed instances describe nothing any more.
    for key in &report.destroyed {
        if let Some(i) = key.split_once('~').map(|(_, i)| i) {
            let dir = p.instance_dir(env, Some(i));
            for f in ["outputs.json", super::infra_link::APPROVED_FILE] {
                let _ = std::fs::remove_file(dir.join(f));
            }
        }
    }
    human.push_str(&format!("Destroyed: {}\n", if report.destroyed.is_empty() { "none".to_owned() } else { report.destroyed.join(", ") }));
    let stopped = report.stopped.as_ref().map(|(k, e)| json!({"key": k, "code": e.code, "message": e.message}));
    let j = json!({
        "environment": env,
        "dryRun": false,
        "now": now,
        "expired": report.expired.iter().map(|s| serde_json::to_value(s).unwrap_or(Value::Null)).collect::<Vec<_>>(),
        "destroyed": report.destroyed,
        "stopped": stopped,
        "results": results,
    });
    if let Some((key, e)) = &report.stopped {
        eprint!("{human}");
        return Err(Fail::new(e.code, format!("sweep stopped at {key}: {}", e.message)).data(j));
    }
    Ok(Done::ok(j, human))
}

#[cfg(test)]
mod tests {
    use super::parse_duration_ms;

    #[test]
    fn durations() {
        assert_eq!(parse_duration_ms("30s"), Ok(30_000));
        assert_eq!(parse_duration_ms("90m"), Ok(5_400_000));
        assert_eq!(parse_duration_ms("12h"), Ok(43_200_000));
        assert_eq!(parse_duration_ms("1d12h"), Ok(129_600_000));
        for bad in ["", "7", "d", "3w", "1.5h", "-1h", "0h", "h1"] {
            assert!(parse_duration_ms(bad).is_err(), "{bad}");
        }
    }
}
