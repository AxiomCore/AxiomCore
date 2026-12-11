//! The `cloudflare` provider in the CLI (IF13 DC13-6, DC13-7, DC13-18;
//! design contract §4.5, unit CFCLI).
//!
//! - **Emulated:** `cloudflare` is the local Workers class. Its data kinds
//!   (`bucket` → R2, `queue` → Queues, `collection` → KV, `sqlDatabase` →
//!   D1) bind to [`infra_cloudflare::local::LocalCloudflare`], a state-only
//!   driver over the environment's miniflare storage, [`workers_state_dir`].
//!   `axiom run` passes the same directory to `wrangler dev --local
//!   --persist-to`, so what the engine names is what the Worker reads. A
//!   `workload(runtime: worker)` row is recorded by the local driver, as the
//!   backend process's row is: `axiom run` serves the Worker
//!   ([`super::worker_run`]). No network call, no emulator process.
//! - **Live:** endpoint overrides are refused first (DC8-23, including
//!   [`ENDPOINT_ENV`]); an `apply` in a CI run is refused with
//!   `AXINFRA_CI_CREDENTIAL_UNSUPPORTED` before a token is looked for
//!   (L13-4); then the token is read (`AXIOM_INFRA_<ID>_TOKEN`, else
//!   `CLOUDFLARE_API_TOKEN`; never printed), the API client is built
//!   (refused in this build: the client reaches the real API only with the
//!   test-only `real-cloudflare` feature, DEFERRED-HOST), and the account
//!   guard runs before any state read. A `plan` with no token binds
//!   [`PlanOnly`]: the change set is computed from state alone (E-D44) and
//!   every driver call other than `diff` is refused without leaving the
//!   process.
use super::infra_engine::Fail;
use super::infra_local::LocalDriver;
use infra_cloudflare::api::CloudflareApi;
use infra_cloudflare::driver::{CloudflareDriver, KnownResources, StateView};
use infra_cloudflare::local::LocalCloudflare;
use infra_engine::ProviderBinding;
use infra_model::driver::{
    Attributes, Ctx, DeleteRemoval, Deleted, Desired, Diff, Driver, DriverError, DriverResult, ErrorCategory, Identity, ListPage, ListScope, Observed,
    Probe, Properties, Reconciled,
};
use infra_model::enums::{ProviderKind, ResourceKind};
use infra_model::plan::{Plan, PlanEnvironment};
use infra_model::state::State;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

type Fut<'a, T> = Pin<Box<dyn Future<Output = DriverResult<T>> + Send + 'a>>;

/// An emulated Cloudflare endpoint override. Refused in a live environment
/// like every other override (DC8-23 mirror, C13-10); nothing in an
/// emulated environment reads it (the local Workers class has no endpoint).
pub const ENDPOINT_ENV: &str = "AXIOM_INFRA_CF_ENDPOINT";

/// Folder (in the environment folder) holding miniflare's storage for the
/// environment: `wrangler dev --local --persist-to <this>` writes
/// `v3/{r2,kv,d1}` under it, and [`LocalCloudflare`] reads the same.
pub const WORKERS_STATE_DIR: &str = "workers-state";

/// Account and region words of an emulated binding (there is no account
/// locally; the local driver ignores both).
const LOCAL_ACCOUNT: &str = "local";
const LOCAL_REGION: &str = "local";

/// `<infra>/.axiom/infrastructure/<env>/workers-state`.
pub fn workers_state_dir(infra_root: &Path, env: &str) -> PathBuf {
    super::infra_link::environment_dir(infra_root, env, None).join(WORKERS_STATE_DIR)
}

/// Whether `plan` declares any resource on a `cloudflare` provider.
pub fn uses_cloudflare(plan: &Plan) -> bool {
    plan.resources.iter().any(|r| plan.provider(&r.provider).is_some_and(|p| p.kind == ProviderKind::Cloudflare))
}

// ---------------------------------------------------------------------------
// Emulated

/// The emulated binding of provider `id`: data kinds to [`LocalCloudflare`]
/// over [`workers_state_dir`] (consulting `states`), `workload` to the local
/// driver (recorded only).
pub fn emulated_binding(
    plan: &Plan,
    penv: &PlanEnvironment,
    id: &str,
    infra_root: &Path,
    states: &[State],
    local: Arc<LocalDriver>,
) -> Result<ProviderBinding, Fail> {
    let dir = workers_state_dir(infra_root, &penv.name);
    let view: Arc<dyn StateView> = Arc::new(KnownResources::from_states(states));
    let data = Arc::new(LocalCloudflare::new(dir).with_state(view));
    let driver = Arc::new(LocalWorkers::new(data, local));
    Ok(ProviderBinding::from_plan(plan, penv, id, driver, None, LOCAL_REGION, LOCAL_ACCOUNT)?)
}

/// The local Workers class as one driver: the data kinds to
/// [`LocalCloudflare`], `workload` to the local driver.
pub struct LocalWorkers {
    data: Arc<LocalCloudflare>,
    local: Arc<LocalDriver>,
    kinds: Vec<ResourceKind>,
}

impl LocalWorkers {
    pub fn new(data: Arc<LocalCloudflare>, local: Arc<LocalDriver>) -> Self {
        let mut kinds = data.kinds().to_vec();
        kinds.push(ResourceKind::Workload);
        Self { data, local, kinds }
    }

    fn pick_kind(&self, kind: ResourceKind) -> &dyn Driver {
        if kind == ResourceKind::Workload {
            self.local.as_ref()
        } else {
            self.data.as_ref()
        }
    }

    fn pick(&self, word: &str) -> &dyn Driver {
        match word.parse::<ResourceKind>() {
            Ok(k) => self.pick_kind(k),
            Err(_) => self.data.as_ref(),
        }
    }
}

impl Driver for LocalWorkers {
    fn provider(&self) -> ProviderKind {
        ProviderKind::Cloudflare
    }

    fn kinds(&self) -> &[ResourceKind] {
        &self.kinds
    }

    fn diff(&self, ctx: &Ctx, kind: ResourceKind, prior: &Properties, desired: &Properties) -> DriverResult<Diff> {
        self.pick_kind(kind).diff(ctx, kind, prior, desired)
    }

    fn read<'a, 'b, 'c, 't>(&'a self, ctx: &'b Ctx, identity: &'c Identity) -> Fut<'t, Observed>
    where
        'a: 't,
        'b: 't,
        'c: 't,
        Self: 't,
    {
        self.pick(&identity.kind).read(ctx, identity)
    }

    fn reconcile<'a, 'b, 'c, 't>(&'a self, ctx: &'b Ctx, desired: &'c Desired, observed: Observed) -> Fut<'t, Reconciled>
    where
        'a: 't,
        'b: 't,
        'c: 't,
        Self: 't,
    {
        self.pick_kind(desired.kind).reconcile(ctx, desired, observed)
    }

    fn delete<'a, 'b, 'c, 't>(&'a self, ctx: &'b Ctx, identity: &'c Identity, removal: DeleteRemoval) -> Fut<'t, Deleted>
    where
        'a: 't,
        'b: 't,
        'c: 't,
        Self: 't,
    {
        self.pick(&identity.kind).delete(ctx, identity, removal)
    }

    fn list<'a, 'b, 'c, 't>(&'a self, ctx: &'b Ctx, scope: &'c ListScope, cursor: Option<String>) -> Fut<'t, ListPage>
    where
        'a: 't,
        'b: 't,
        'c: 't,
        Self: 't,
    {
        match scope.kind {
            Some(k) => self.pick_kind(k).list(ctx, scope, cursor),
            None => self.data.list(ctx, scope, cursor),
        }
    }

    fn probe<'a, 'b, 'c, 'd, 't>(&'a self, ctx: &'b Ctx, identity: &'c Identity, attributes: &'d Attributes) -> Fut<'t, Probe>
    where
        'a: 't,
        'b: 't,
        'c: 't,
        'd: 't,
        Self: 't,
    {
        self.pick(&identity.kind).probe(ctx, identity, attributes)
    }
}

// ---------------------------------------------------------------------------
// Live

/// What a live engine command is about to do (the CI refusal needs it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveOp {
    /// `plan` (and `plan --refresh`): a plain plan reads state only.
    Plan,
    /// `apply` and `destroy`.
    Apply,
    /// `drift`, `refresh` and every other command that reads the account.
    Read,
}

/// A bound live Cloudflare provider.
pub struct LiveCloudflare {
    /// The binding (the API driver, or [`PlanOnly`]).
    pub binding: ProviderBinding,
    /// The view the driver consults; filled from state once the store opens
    /// (the guard has passed by then, DC8-2).
    pub view: Arc<KnownResources>,
    /// Log-safe credential provenance: the variable name, or `none (plan
    /// from state)`.
    pub source: String,
}

#[cfg(test)]
thread_local! {
    /// The API a test binds instead of the HTTP client (the in-memory fake).
    static TEST_API: std::cell::RefCell<Option<Arc<dyn CloudflareApi>>> = const { std::cell::RefCell::new(None) };
}

/// Bind live Cloudflare calls on this thread to `api` (tests only).
#[cfg(test)]
pub fn test_api(api: Option<Arc<dyn CloudflareApi>>) {
    TEST_API.with(|t| *t.borrow_mut() = api);
}

fn api_for(token: infra_cloudflare::http::ApiToken) -> Result<Arc<dyn CloudflareApi>, Fail> {
    #[cfg(test)]
    if let Some(api) = TEST_API.with(|t| t.borrow().clone()) {
        drop(token);
        return Ok(api);
    }
    match infra_cloudflare::http::HttpCloudflareApi::new(None, token) {
        Ok(api) => Ok(Arc::new(api)),
        Err(e) => Err(Fail::new(
            "AXINFRA_PROVIDER_UNBOUND",
            format!(
                "the Cloudflare API client is not available in this build ({e}): live Cloudflare environments are not supported in this release; emulated environments run on local Workers"
            ),
        )),
    }
}

/// A [`Fail`] from an engine error whose text already starts with its code
/// (`CODE: …`): the code is printed once (VERIFY13).
fn coded(code: &'static str, e: &impl std::fmt::Display) -> Fail {
    let text = e.to_string();
    let message = text.strip_prefix(code).and_then(|t| t.strip_prefix(": ")).map_or(text.clone(), str::to_owned);
    Fail::new(code, message)
}

/// The live binding of `cloudflare` provider `id` (declared name `name`):
/// the CI refusal, the token, the API client, then the account guard. Runs
/// before any state read; returns the view to fill once the store opens.
#[allow(clippy::too_many_arguments)]
pub async fn live_binding(
    plan: &Plan,
    penv: &PlanEnvironment,
    id: &str,
    name: &str,
    account: Option<String>,
    zone: Option<String>,
    op: LiveOp,
    ci_run: bool,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<LiveCloudflare, Fail> {
    infra_cloudflare::guard::refuse_ci_apply(ci_run, op == LiveOp::Apply).map_err(|e| coded(e.code(), &e))?;
    let account = account.ok_or_else(|| Fail::new("AIN310", format!("provider {name} has no account in `{}`", penv.name)))?;
    let view = Arc::new(KnownResources::default());
    let Some((token, var)) = infra_cloudflare::http::token_from_env(name, &lookup) else {
        if op == LiveOp::Plan {
            let driver = Arc::new(PlanOnly::default());
            let binding = ProviderBinding::from_plan(plan, penv, id, driver, None, "", &account)?;
            return Ok(LiveCloudflare { binding, view, source: "none (plan from state)".into() });
        }
        return Err(Fail::new(
            super::infra_credentials::CREDENTIALS,
            format!(
                "provider {name}: no Cloudflare API token; set {} or {} (account-scoped; never stored)",
                infra_cloudflare::http::provider_token_var(name),
                infra_cloudflare::http::GENERIC_TOKEN_VAR
            ),
        ));
    };
    let api = api_for(token)?;
    infra_cloudflare::guard::check_account(api.as_ref(), &account).await.map_err(|e| coded(e.code(), &e))?;
    let mut driver = CloudflareDriver::new(api).with_state(view.clone());
    if let Some(zone) = zone {
        driver = driver.with_zone(zone);
    }
    let binding = ProviderBinding::from_plan(plan, penv, id, Arc::new(driver), None, "", &account)?;
    Ok(LiveCloudflare { binding, view, source: var })
}

/// Fill a live view from the environment's state (after the guard).
pub fn fill_view(view: &KnownResources, state: &State) {
    let filled = KnownResources::from_states(std::slice::from_ref(state));
    for row in filled.rows() {
        view.record(row.kind, &row.physical_name, row.ownership, row.properties);
    }
}

/// The binding of a tokenless live `plan` (E-D44): `diff` is the API
/// driver's (pure); every other call is refused in process.
#[derive(Default)]
pub struct PlanOnly;

fn plan_only<T>() -> DriverResult<T> {
    Err(DriverError::new(
        ErrorCategory::Validation,
        super::infra_credentials::CREDENTIALS,
        "this Cloudflare binding computes a plan from state only (no API token was given); set a token to read or change the account",
    ))
}

fn diff_driver() -> &'static CloudflareDriver {
    use std::sync::OnceLock;
    static D: OnceLock<CloudflareDriver> = OnceLock::new();
    D.get_or_init(|| CloudflareDriver::new(Arc::new(infra_cloudflare::fake::FakeCloudflareApi::default())))
}

impl Driver for PlanOnly {
    fn provider(&self) -> ProviderKind {
        ProviderKind::Cloudflare
    }

    fn kinds(&self) -> &[ResourceKind] {
        infra_cloudflare::driver::SERVED
    }

    fn diff(&self, ctx: &Ctx, kind: ResourceKind, prior: &Properties, desired: &Properties) -> DriverResult<Diff> {
        // `CloudflareDriver::diff` is pure: it classifies the change and
        // never calls its API (an empty in-memory one here).
        diff_driver().diff(ctx, kind, prior, desired)
    }

    fn read<'a, 'b, 'c, 't>(&'a self, _ctx: &'b Ctx, _identity: &'c Identity) -> Fut<'t, Observed>
    where
        'a: 't,
        'b: 't,
        'c: 't,
        Self: 't,
    {
        Box::pin(async { plan_only() })
    }

    fn reconcile<'a, 'b, 'c, 't>(&'a self, _ctx: &'b Ctx, _desired: &'c Desired, _observed: Observed) -> Fut<'t, Reconciled>
    where
        'a: 't,
        'b: 't,
        'c: 't,
        Self: 't,
    {
        Box::pin(async { plan_only() })
    }

    fn delete<'a, 'b, 'c, 't>(&'a self, _ctx: &'b Ctx, _identity: &'c Identity, _removal: DeleteRemoval) -> Fut<'t, Deleted>
    where
        'a: 't,
        'b: 't,
        'c: 't,
        Self: 't,
    {
        Box::pin(async { plan_only() })
    }

    fn list<'a, 'b, 'c, 't>(&'a self, _ctx: &'b Ctx, _scope: &'c ListScope, _cursor: Option<String>) -> Fut<'t, ListPage>
    where
        'a: 't,
        'b: 't,
        'c: 't,
        Self: 't,
    {
        Box::pin(async { plan_only() })
    }

    fn probe<'a, 'b, 'c, 'd, 't>(&'a self, _ctx: &'b Ctx, _identity: &'c Identity, _attributes: &'d Attributes) -> Fut<'t, Probe>
    where
        'a: 't,
        'b: 't,
        'c: 't,
        'd: 't,
        Self: 't,
    {
        Box::pin(async { plan_only() })
    }
}
