//! `axiom infra sandbox` for an emulated environment whose providers are
//! all `axiomCloud` (IF10 DC10-16, contract §3.5): the local Axiom Cloud
//! (`infra-axiomcloud-local`) runs the real Axiom Cloud control plane on
//! loopback as the sandbox, instead of an AWS or GCP emulator.
//!
//! * **Where.** The plane's group (its own PostgreSQL cluster, object store,
//!   API, workers and, with a `laxiom` build, project-auth) lives in
//!   `<project>/.axiom/infrastructure/.sandbox/<env>/axiom-cloud/`. Its
//!   binaries are built from the Axiom backend outside the CLI and named by
//!   `AXIOM_INFRA_AXIOM_LOCAL_BIN` (binaries) and `AXIOM_INFRA_AXIOM_LOCAL_SRC`
//!   (the backend tree, for migrations and role provisioning); `up` records
//!   both in `axiom-cloud.json`, so `status`, `down` and `destroy` need no
//!   variables.
//! * **Classes.** `secret` is exact; `sqlDatabase`, `site` and (with
//!   project-auth) `identity` are approximate; `workload` and `migration` are
//!   `localEngine`: the workload runs as the local `axiom serve` (`axiom run`)
//!   and the engine records both rows with the local driver
//!   ([`LocalRouted`]), never through Axiom hosting. Anything else is refused
//!   before the plane starts (`AXINFRA_SANDBOX_CLASS`).
//! * **No credentials.** The engine reaches the plane with the plane's own
//!   seeded session token (`run/token`, 0600, read on every call, never
//!   printed); the user's `auth.json` is never read for a sandbox.
//! * Nothing listens beyond loopback, and `down` proves nothing is left.

use super::infra_engine::{Done, Fail, Project, Res};
use super::infra_local::LocalDriver;
use super::infra_sandbox::{record, sandbox_paths, Place, Stderr};
use infra_axiomcloud::api::{ApiError, Family};
use infra_axiomcloud::http::{BearerToken, CredentialHandle};
use infra_axiomcloud::{AxiomCloudDriver, DriverConfig};
use infra_axiomcloud_local::classes::{self, PlannedResource};
use infra_axiomcloud_local::fidelity::{self, ProbeOutcome, ReportInput, ResourceInput, SandboxRunMode};
use infra_axiomcloud_local::{LocalCloud, LocalCloudSpec};
use infra_engine::ProviderBinding;
use infra_model::driver::{
    Attributes, Ctx, DeleteRemoval, Deleted, Desired, Diff, Driver, DriverResult, Identity, ListPage, ListScope, Observed, Probe, Properties,
    Reconciled,
};
use infra_model::enums::ProviderKind;
use infra_model::plan::{Plan, PlanEnvironment};
use infra_model::ResourceKind;
use infra_sandbox::events::EventKind;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

/// The plane's binaries (`api`, `migrate`, `deployments-worker`,
/// `laxiom-resource-worker`, optionally `project-auth`).
pub const BIN_ENV: &str = "AXIOM_INFRA_AXIOM_LOCAL_BIN";
/// The backend tree the binaries were built from (`db/migrations`, `db/provision`).
pub const SRC_ENV: &str = "AXIOM_INFRA_AXIOM_LOCAL_SRC";
/// PostgreSQL 17 `bin` directory (default: Homebrew's).
pub const PG_BIN_ENV: &str = "AXIOM_INFRA_AXIOM_LOCAL_PG_BIN";
/// Kinds the engine realises beside the plane (sandbox class `localEngine`).
pub const LOCAL_ENGINE_KINDS: &[ResourceKind] = &[ResourceKind::Workload, ResourceKind::Migration];
const SETUP_FILE: &str = "axiom-cloud.json";
const SETUP_FORMAT: &str = "axiom-sandbox-axiom-cloud/v1";

/// True when this sandbox is the local Axiom Cloud: every provider is
/// `axiomCloud` or `local`, with at least one `axiomCloud`.
pub fn serves(plan: &Plan) -> bool {
    super::infra_axiom::axiom_only(plan)
}

fn plane_dir(root: &Path, env: &str) -> PathBuf {
    sandbox_paths(root, env).root.join("axiom-cloud")
}

fn setup_path(root: &Path, env: &str) -> PathBuf {
    sandbox_paths(root, env).root.join(SETUP_FILE)
}

/// True when `up` made a local Axiom Cloud for this environment.
pub fn exists(root: &Path, env: &str) -> bool {
    setup_path(root, env).is_file()
}

/// What `up` recorded: where the binaries and backend tree are.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Setup {
    format: String,
    bin_dir: PathBuf,
    backend_src: PathBuf,
    pg_bin: PathBuf,
    project: String,
}

/// The Cloud project slug of the sandbox: the environment's `project:`
/// setting when it is a plain slug, else `local-<env>`.
fn project_slug(env: &str) -> String {
    let mut s: String = format!("local-{env}").chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    s.truncate(40);
    s.trim_end_matches('-').to_owned()
}

fn fail(e: infra_sandbox::error::Error) -> Fail {
    Fail::new(e.code, e.message)
}

fn spec_of(root: &Path, env: &str, setup: &Setup) -> LocalCloudSpec {
    let mut spec = LocalCloudSpec::new(plane_dir(root, env), &setup.bin_dir, &setup.backend_src);
    spec.pg_bin = setup.pg_bin.clone();
    spec.project_slug = setup.project.clone();
    // The sandbox environment is not protected; the driver creates it.
    spec.protected_environments = vec![];
    spec
}

fn read_setup(root: &Path, env: &str) -> Result<Setup, Fail> {
    let s: Setup = infra_sandbox::util::read_json(&setup_path(root, env)).map_err(fail)?;
    if s.format != SETUP_FORMAT {
        return Err(Fail::new("AXINFRA_SANDBOX_CONFIG_DRIFT", format!("{}: unknown format {}", setup_path(root, env).display(), s.format)));
    }
    Ok(s)
}

/// The plane recorded for `env`.
fn recorded(root: &Path, env: &str) -> Result<LocalCloud, Fail> {
    let setup = read_setup(root, env)?;
    LocalCloud::new(spec_of(root, env, &setup)).map_err(fail)
}

/// The setup from the environment variables (first `up`), else the recorded one.
fn setup_for_up(root: &Path, env: &str) -> Result<Setup, Fail> {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty()).map(PathBuf::from);
    match (var(BIN_ENV), var(SRC_ENV)) {
        (Some(bin_dir), Some(backend_src)) => Ok(Setup {
            format: SETUP_FORMAT.into(),
            bin_dir,
            backend_src,
            pg_bin: var(PG_BIN_ENV).unwrap_or_else(|| PathBuf::from("/opt/homebrew/opt/postgresql@17/bin")),
            project: project_slug(env),
        }),
        _ if exists(root, env) => read_setup(root, env),
        _ => Err(Fail::new(
            "AXINFRA_ENGINE_PLATFORM",
            format!(
                "`{env}` uses Axiom Cloud only; its sandbox is the local Axiom Cloud, whose control-plane binaries are not bundled with this CLI. Set {BIN_ENV} (the binaries) and {SRC_ENV} (the backend tree they were built from)"
            ),
        )),
    }
}

/// The plan's resources on `axiomCloud`, and its `axiomCloud` workloads
/// (their rows are derived by the engine). Resources of `local` run beside
/// the sandbox, not in it.
pub(super) fn planned(plan: &Plan) -> Vec<PlannedResource> {
    let mut out: Vec<PlannedResource> = plan
        .resources
        .iter()
        .filter(|r| plan.provider(&r.provider).map(|p| p.kind) == Some(ProviderKind::AxiomCloud))
        .map(|r| PlannedResource { resource: r.id.clone(), kind: r.kind.as_str().to_owned() })
        .collect();
    for w in super::infra_axiom::axiom_workloads(plan) {
        let id = if w.starts_with("workload.") { w } else { format!("workload.{w}") };
        if !out.iter().any(|r| r.resource == id) {
            out.push(PlannedResource { resource: id, kind: "workload".into() });
        }
    }
    out
}

/// True when the engine binds `axiomCloud` in emulated `env` to the local
/// Axiom Cloud: its sandbox exists, or the environment is axiom-only and no
/// loopback control plane is named (`AXIOM_CLOUD_URL`), so the binding can
/// say to start the sandbox.
pub fn claims(root: &Path, plan: &Plan, env: &str) -> bool {
    exists(root, env) || (serves(plan) && std::env::var("AXIOM_CLOUD_URL").map_or(true, |v| v.is_empty()))
}

pub(super) async fn up(p: &Project, env: &str) -> Res {
    let plan = p.plan();
    let setup = setup_for_up(p.root(), env)?;
    let cloud = LocalCloud::new(spec_of(p.root(), env, &setup)).map_err(fail)?;
    // Classes first: nothing starts for a plan the plane cannot serve.
    let features = cloud.features();
    let classes = classes::check_plan_on(&planned(plan), features).map_err(|e| Fail::new(e.code, format!("{} (sandbox class: unsupported)", e.message)))?;
    std::fs::create_dir_all(sandbox_paths(p.root(), env).root).map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", e.to_string()))?;
    infra_sandbox::util::write_json(&setup_path(p.root(), env), &setup, 0o600).map_err(fail)?;
    let running = cloud.up(&Stderr).await.map_err(fail)?;
    let auth = cloud.auth_public_url().map_err(fail)?;

    let class_map: std::collections::BTreeMap<String, String> =
        classes.iter().map(|(r, f)| (r.clone(), f.class().as_str().to_owned())).collect();
    // The fidelity report of the classes (probes run with `infra apply`).
    let plan_sha = infra_sandbox::util::sha256_hex(&plan.to_canonical_bytes().map_err(|e| Fail::new("AXINFRA_CLI", e.to_string()))?);
    let report = fidelity::build_on(
        &ReportInput {
            environment: env.to_owned(),
            mode: SandboxRunMode::Local,
            plan_sha256: plan_sha,
            generated_at: infra_sandbox::util::now_rfc3339(),
            engine: fidelity::engine_input(&cloud).map_err(fail)?,
            resources: classes.iter().map(|(r, _)| ResourceInput { resource: r.clone(), probe: ProbeOutcome::NotRun }).collect(),
        },
        features,
    )
    .map_err(fail)?;
    let bytes = fidelity::canonical_bytes(&report).map_err(fail)?;
    let fidelity_path = sandbox_paths(p.root(), env).fidelity();
    infra_sandbox::util::atomic_write(&fidelity_path, &bytes, 0o600).map_err(fail)?;
    let report_json: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();

    record(
        p.root(),
        env,
        EventKind::Up,
        format!("sandbox up: local Axiom Cloud {} at {}", if running.reused { "reused" } else { "started" }, running.url),
        None,
    );
    let mut human = vec![format!(
        "Axiom Cloud: local control plane {} at {} (project {})",
        if running.reused { "already running" } else { "started" },
        running.url,
        running.project
    )];
    if let Some(a) = &auth {
        human.push(format!("Identity: project-auth (local keys) at {a}"));
    }
    human.push(fidelity::render_human(&report, &running.url).trim_end().to_owned());
    human.push(format!("Apply with `axiom infra apply --env {env}`; `axiom run` starts the workload as a local process."));
    Ok(Done::ok(
        json!({
            "environment": env,
            "sandboxDir": sandbox_paths(p.root(), env).root,
            "engines": [{
                "provider": "axiomCloud", "engine": "axiom-cloud-local", "endpoint": running.url, "project": running.project,
                "ports": running.ports, "reused": running.reused, "identity": features.identity, "authPublic": auth, "docker": false,
            }],
            "classes": class_map,
            "fidelity": report_json,
            "deployerKey": "none",
        }),
        format!("Sandbox `{env}` is ready.\n{}", human.join("\n")),
    ))
}

pub(super) async fn status(place: &Place) -> Res {
    let cloud = recorded(&place.root, &place.env)?;
    let rows = cloud.status().map_err(fail)?;
    let state = cloud.read_state().map_err(fail)?;
    let healthy = state.is_some() && cloud.health().await.is_ok();
    let procs: Vec<serde_json::Value> = rows
        .iter()
        .map(|(name, l)| match l {
            infra_axiomcloud_local::Liveness::Running => json!({"name": name, "status": "running"}),
            infra_axiomcloud_local::Liveness::Stale(why) => json!({"name": name, "status": "stale", "detail": why}),
        })
        .collect();
    let env = &place.env;
    let human = match &state {
        None => format!("Sandbox `{env}`: local Axiom Cloud stopped (run `axiom infra sandbox up`)"),
        Some(s) => format!(
            "Sandbox `{env}`: local Axiom Cloud {} at {}\n{}",
            if healthy { "running" } else { "running with problems" },
            s.url,
            rows.iter()
                .map(|(n, l)| format!("  {n} {}", if matches!(l, infra_axiomcloud_local::Liveness::Running) { "running" } else { "stale" }))
                .collect::<Vec<_>>()
                .join("\n")
        ),
    };
    let fidelity = std::fs::read(sandbox_paths(&place.root, env).fidelity()).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
    Ok(Done::ok(
        json!({"environment": env, "engine": "axiom-cloud-local", "running": state.is_some(), "healthy": healthy, "url": state.as_ref().map(|s| s.url.clone()), "processes": procs, "fidelity": fidelity}),
        human,
    ))
}

fn stop(place: &Place) -> Result<Vec<String>, Fail> {
    let cloud = recorded(&place.root, &place.env)?;
    let names: Vec<String> = cloud.read_state().map_err(fail)?.map(|s| s.processes.iter().map(|r| format!("{} ({})", r.name, r.pid)).collect()).unwrap_or_default();
    let left = cloud.down(&Stderr).map_err(fail)?;
    if !left.is_empty() {
        return Err(Fail::new(
            "AXINFRA_SANDBOX_IDENTITY",
            format!("the local Axiom Cloud left processes {:?} or ports {:?} after the stop", left.processes, left.ports),
        ));
    }
    Ok(names)
}

pub(super) async fn down(place: &Place) -> Res {
    let stopped = stop(place)?;
    let env = &place.env;
    record(&place.root, env, EventKind::Down, "sandbox down (local Axiom Cloud); data kept", None);
    let human = if stopped.is_empty() {
        format!("Sandbox `{env}` was not running; data kept")
    } else {
        format!("Sandbox `{env}` stopped (local Axiom Cloud: {}); data kept", stopped.join(", "))
    };
    Ok(Done::ok(json!({"environment": env, "engine": "axiom-cloud-local", "stopped": stopped}), human))
}

/// Before `destroy` removes the sandbox folder: stop the plane and remove
/// its data. The caller then removes the folder and retires the state.
pub(super) fn destroy_plane(place: &Place) -> Result<Vec<String>, Fail> {
    if !exists(&place.root, &place.env) {
        return Ok(vec![]);
    }
    let stopped = stop(place)?;
    let cloud = recorded(&place.root, &place.env)?;
    cloud.destroy(&Stderr).map_err(fail)?;
    let _ = std::fs::remove_file(setup_path(&place.root, &place.env));
    Ok(stopped)
}

// ---------------------------------------------------------------------------
// Engine binding

/// The plane's seeded session, read from its token file on every call.
struct PlaneToken(PathBuf);

#[async_trait::async_trait]
impl CredentialHandle for PlaneToken {
    async fn bearer(&self) -> Result<BearerToken, ApiError> {
        let no = || ApiError::new(Family::Transport, 401, "AXCLOUD_NO_SESSION");
        let text = zeroize::Zeroizing::new(std::fs::read_to_string(&self.0).map_err(|_| no())?);
        let token = BearerToken::new(text.trim().to_owned());
        if token.is_empty() { Err(no()) } else { Ok(token) }
    }
    async fn refresh(&self) -> bool {
        false
    }
}

/// The engine binding of an `axiomCloud` provider in an emulated
/// environment whose sandbox is the local Axiom Cloud.
pub fn binding(root: &Path, plan: &Plan, penv: &PlanEnvironment, provider: &str, local: Arc<LocalDriver>) -> Result<ProviderBinding, Fail> {
    if !exists(root, &penv.name) {
        return Err(Fail::new(
            "AXINFRA_SANDBOX_NOT_READY",
            format!("`{}` is emulated and uses Axiom Cloud only; start its sandbox (the local Axiom Cloud) with `axiom infra sandbox up --env {}`", penv.name, penv.name),
        ));
    }
    let cloud = recorded(root, &penv.name)?;
    let state = cloud.read_state().map_err(fail)?.ok_or_else(|| {
        Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("the local Axiom Cloud of `{}` is not running; run `axiom infra sandbox up --env {}`", penv.name, penv.name))
    })?;
    let bundles = super::infra_axiom::folder_bundles(root, plan, &penv.name)?;
    let driver = AxiomCloudDriver::over_http_with(Some(&state.url), Arc::new(PlaneToken(cloud.token_file())), Arc::new(bundles), DriverConfig::for_plan(plan))
        .map_err(|e| Fail::new(e.provider_code.clone(), e.message.clone()))?;
    let routed = Arc::new(LocalRouted::new(Arc::new(driver), local).with_plane(cloud));
    let b = ProviderBinding::from_plan(plan, penv, provider, routed, Some(state.url.clone()), "auto", &state.project)?;
    Ok(ProviderBinding { account: state.project.clone(), ..b })
}

type Fut<'a, T> = Pin<Box<dyn Future<Output = DriverResult<T>> + Send + 'a>>;

/// The Axiom Cloud driver, with [`LOCAL_ENGINE_KINDS`] sent to the local
/// driver (recorded rows; the workload runs as `axiom serve`).
pub struct LocalRouted {
    cloud: Arc<dyn Driver>,
    local: Arc<LocalDriver>,
    kinds: Vec<ResourceKind>,
    /// INT10-FIX (C10-25): the plane whose cluster holds the `sqlDatabase`
    /// a `migration` row migrates.
    plane: Option<Arc<LocalCloud>>,
}

impl LocalRouted {
    pub fn new(cloud: Arc<dyn Driver>, local: Arc<LocalDriver>) -> Self {
        let mut kinds: Vec<ResourceKind> = cloud.kinds().to_vec();
        kinds.extend(LOCAL_ENGINE_KINDS.iter().copied().filter(|k| !kinds.contains(k)).collect::<Vec<_>>());
        Self { cloud, local, kinds, plane: None }
    }

    /// With the plane whose project database the migration runner migrates.
    pub fn with_plane(mut self, plane: LocalCloud) -> Self {
        self.plane = Some(Arc::new(plane));
        self
    }

    /// INT10-FIX (C10-25): the plane's placement of this environment's
    /// database, as the migration runner's target.
    fn plane_database(plane: &LocalCloud, ctx: &Ctx) -> DriverResult<super::infra_sandbox_local::LocalDatabase> {
        let fail = |m: String| infra_model::driver::DriverError::new(infra_model::driver::ErrorCategory::Validation, super::infra_sandbox_local::MIGRATION_FAILED, m);
        let env = infra_axiomcloud::scope::env_slug(&ctx.ownership.environment)?;
        let db = plane
            .project_database(&env)
            .map_err(|e| fail(format!("the local Axiom Cloud's database of `{env}`: {}", e.message)))?
            .ok_or_else(|| fail(format!("the local Axiom Cloud has no ready database for `{env}` yet; apply its sqlDatabase first")))?;
        Ok(super::infra_sandbox_local::LocalDatabase { dir: plane.spec().sandbox_dir.clone(), port: db.port, database: db.database, user: Some(db.user) })
    }

    fn pick_kind(&self, kind: ResourceKind) -> &dyn Driver {
        if LOCAL_ENGINE_KINDS.contains(&kind) { self.local.as_ref() } else { self.cloud.as_ref() }
    }

    fn pick(&self, kind_word: &str) -> &dyn Driver {
        match kind_word.parse::<ResourceKind>() {
            Ok(k) => self.pick_kind(k),
            Err(_) => self.cloud.as_ref(),
        }
    }
}

impl Driver for LocalRouted {
    fn provider(&self) -> ProviderKind {
        self.cloud.provider()
    }

    /// Workloads run on the local engine here: no Axiom hosting rollout.
    fn rollout_ops(&self, ctx: &Ctx, identity: &Identity, desired: &Properties) -> Option<Box<dyn infra_model::rollout::RolloutOps>> {
        self.pick_kind(ResourceKind::Workload).rollout_ops(ctx, identity, desired)
    }

    fn kinds(&self) -> &[ResourceKind] {
        &self.kinds
    }

    fn diff(&self, ctx: &Ctx, kind: ResourceKind, prior: &Properties, desired: &Properties) -> DriverResult<Diff> {
        self.pick_kind(kind).diff(ctx, kind, prior, desired)
    }

    fn read<'life0, 'life1, 'life2, 'async_trait>(&'life0 self, ctx: &'life1 Ctx, identity: &'life2 Identity) -> Fut<'async_trait, Observed>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        self.pick(&identity.kind).read(ctx, identity)
    }

    fn reconcile<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        ctx: &'life1 Ctx,
        desired: &'life2 Desired,
        observed: Observed,
    ) -> Fut<'async_trait, Reconciled>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        match (&self.plane, desired.kind) {
            (Some(plane), ResourceKind::Migration) => {
                let plane = plane.clone();
                Box::pin(async move {
                    let db = Self::plane_database(&plane, ctx)?;
                    self.local.reconcile_migration_on(ctx, desired, observed, db).await
                })
            }
            _ => self.pick_kind(desired.kind).reconcile(ctx, desired, observed),
        }
    }

    fn delete<'life0, 'life1, 'life2, 'async_trait>(&'life0 self, ctx: &'life1 Ctx, identity: &'life2 Identity, removal: DeleteRemoval) -> Fut<'async_trait, Deleted>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        self.pick(&identity.kind).delete(ctx, identity, removal)
    }

    fn list<'life0, 'life1, 'life2, 'async_trait>(&'life0 self, ctx: &'life1 Ctx, scope: &'life2 ListScope, cursor: Option<String>) -> Fut<'async_trait, ListPage>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        match scope.kind {
            Some(k) => self.pick_kind(k).list(ctx, scope, cursor),
            None => self.cloud.list(ctx, scope, cursor),
        }
    }

    fn probe<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        ctx: &'life1 Ctx,
        identity: &'life2 Identity,
        attributes: &'life3 Attributes,
    ) -> Fut<'async_trait, Probe>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        self.pick(&identity.kind).probe(ctx, identity, attributes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_slugs_are_plane_slugs() {
        assert_eq!(project_slug("sandbox"), "local-sandbox");
        assert_eq!(project_slug("Dev_Box"), "local-dev-box");
        let long = project_slug(&"x".repeat(80));
        assert!(long.len() <= 40 && long.starts_with("local-"));
    }

    #[test]
    fn up_without_binaries_names_the_variables() {
        let dir = tempfile::tempdir().unwrap();
        // Only reads the variables of this process; a set pair would be used instead.
        if std::env::var(BIN_ENV).is_err() {
            let e = setup_for_up(dir.path(), "sandbox").unwrap_err();
            assert_eq!(e.code, "AXINFRA_ENGINE_PLATFORM");
            assert!(e.message.contains(BIN_ENV) && e.message.contains(SRC_ENV), "{}", e.message);
            assert!(!exists(dir.path(), "sandbox"));
        }
    }

    #[test]
    fn workload_and_migration_go_to_the_local_engine() {
        assert!(LOCAL_ENGINE_KINDS.contains(&ResourceKind::Workload) && LOCAL_ENGINE_KINDS.contains(&ResourceKind::Migration));
        assert!(!LOCAL_ENGINE_KINDS.contains(&ResourceKind::SqlDatabase), "the database is the plane's (approximate)");
    }
}
