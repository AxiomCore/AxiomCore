//! `axiom infra plan | apply | drift | destroy | outputs | status`: the
//! infrastructure engine in the CLI (IF4 design contract §2.4, CLIENG).
//!
//! Ported from the engine's development harness (`axiom-infra-dev`): the
//! project is compiled with acore's infrastructure compiler, checked with
//! the engine's stricter plan rules, and planned and applied by
//! `infra-engine` against the drivers of the selected environment. State
//! lives in `<project>/.axiom/infrastructure/state`, outputs in
//! `<project>/.axiom/infrastructure/<env>/outputs.json`.
//!
//! Only emulated environments are driven. A live environment is refused
//! with `AIN112` before any credential or cloud is read (DC4-8). An emulated
//! environment's AWS providers are bound to the running local sandbox with
//! its minted deployer key; GCP providers (non-default `infra-gcp` feature,
//! until the GCP sandbox engine exists) to the emulator named by
//! `AXIOM_INFRA_GCP_ENDPOINT`.
//!
//! Conventions: `--json` prints exactly one JSON object on stdout; progress
//! and human text go to stderr/stdout as in the other `infra` commands.
//! Exit codes: 0 ok, 1 failure, 2 drift found, 3 interrupted apply (rows
//! left in an intermediate status), 4 approval required or refused.
use super::infra_link::{self, InfraProject};
use super::infra_local;
use anyhow::Result;
use infra_engine::apply::Outcome;
use infra_engine::target::{ownership, row_attributes, row_identity};
use infra_engine::{
    apply, decide, drift, plan, ApplyRequest, ApprovalDecision, ApprovalInput, EnvContext, LocalStateStore, PlanRequest, Planned,
    ProviderBinding, RunKind, StateStore, Target, WorkloadAuthority, WorkloadDerived, DriftFinding,
};
use infra_engine::derived::image::ImageInput;
use infra_engine::derived::Release;
use infra_engine::{WaitPolicy, WaitReason};
use infra_model::change::{ChangeSet, RiskClass};
use infra_model::codec::{Document, Timestamp};
use infra_model::driver::Probe;
use infra_model::enums::{Mode as PlanMode, ProviderKind};
use infra_model::identity::InstanceIdGenerator;
use infra_model::outputs::{ImportedOutputs, Outputs};
use infra_model::plan::Plan;
use infra_model::state::{ResourceStatus, State};
use infra_sandbox::classes::{PlannedResource, SandboxClass};
use infra_sandbox::config::{Mode as SandboxMode, Permissions};
use infra_sandbox::engine::{EngineNote, ProviderKind as SbProvider};
use infra_sandbox::fidelity::{self, EngineInput, ProbeFailure, ProbeOutcome, ReportInput, ResourceInput};
use infra_sandbox::fidelity::{SandboxClass as FidelityClass, TerraformFidelity, TerraformFidelityReason};
use infra_sandbox::sigv4::AccessKey;
use infra_sandbox::supervisor::{EngineRecord, Liveness, SandboxStatus, Supervisor};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Exit codes of the engine commands.
pub mod exit {
    /// Success; for `drift`, no drift.
    pub const OK: i32 = 0;
    /// Any failure (engine, driver, sandbox, I/O, incomplete apply).
    pub const ERROR: i32 = 1;
    /// `drift`: drift found.
    pub const DRIFT: i32 = 2;
    /// Rows left in an intermediate status by an interrupted apply.
    pub const INTERRUPTED: i32 = 3;
    /// Approval required or refused; nothing was applied.
    pub const APPROVAL: i32 = 4;
}

/// The CLI version recorded in change sets and sandbox records.
pub(super) const CLI_VERSION: &str = concat!("axiom ", env!("CARGO_PKG_VERSION"));
/// Environment variable naming a GCP emulator base URL (loopback only).
pub const GCP_ENDPOINT_ENV: &str = "AXIOM_INFRA_GCP_ENDPOINT";
/// Environment variable naming the GCP project id used in emulated environments.
pub const GCP_PROJECT_ENV: &str = "AXIOM_INFRA_GCP_PROJECT";
/// Project id used in emulated GCP environments when none is set.
const DEFAULT_EMULATED_GCP_PROJECT: &str = "axiom-sandbox";
/// Region used in emulated GCP environments when the plan sets none.
const DEFAULT_EMULATED_GCP_REGION: &str = "us-central1";
/// `Ctx::deadline_ms` for every driver call.
const DEADLINE_MS: u64 = 600_000;

// ---------------------------------------------------------------------------
// Results

/// A command that ran to the end (possibly with a non-zero exit, as drift).
pub struct Done {
    pub exit: i32,
    pub json: Value,
    pub human: String,
}

impl Done {
    pub(super) fn ok(json: Value, human: impl Into<String>) -> Self {
        Self { exit: exit::OK, json, human: human.into() }
    }
}

/// A failed command: a stable code, a message, an exit code and any partial results.
#[derive(Debug)]
pub struct Fail {
    pub code: String,
    pub message: String,
    pub exit: i32,
    pub data: Value,
}

impl Fail {
    pub(super) fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        let code = code.into();
        let exit = if code == infra_engine::codes::DRIFT_INTERRUPTED { exit::INTERRUPTED } else { exit::ERROR };
        Self { code, message: message.into(), exit, data: Value::Null }
    }
    pub(super) fn exit(mut self, code: i32) -> Self {
        self.exit = code;
        self
    }
    pub(super) fn data(mut self, data: Value) -> Self {
        self.data = data;
        self
    }
    /// An `anyhow` failure from the shared CLI code (compile, link): its
    /// message usually starts with an `AINnnn:` code.
    pub(super) fn cli(error: anyhow::Error) -> Self {
        if let Some(exit) = error.downcast_ref::<super::auth::Exit>() {
            let (code, message) = split_code(&exit.message);
            return Fail::new(code, message).exit(exit.code);
        }
        let text = format!("{error:#}");
        let (code, message) = split_code(&text);
        Fail::new(code, message)
    }
}

/// `AIN303: message` → (`AIN303`, `message`); anything else is `AXINFRA_CLI`.
fn split_code(text: &str) -> (String, String) {
    match text.split_once(": ") {
        Some((code, rest)) if !code.is_empty() && code.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_') => {
            (code.to_owned(), rest.to_owned())
        }
        _ => ("AXINFRA_CLI".to_owned(), text.to_owned()),
    }
}

impl From<infra_engine::EngineError> for Fail {
    fn from(e: infra_engine::EngineError) -> Self {
        let message = match &e.resource {
            Some(r) => format!("{r}: {}", e.message),
            None => e.message.clone(),
        };
        Fail::new(e.code, message)
    }
}

impl From<infra_sandbox::Error> for Fail {
    fn from(e: infra_sandbox::Error) -> Self {
        Fail::new(e.code, e.message)
    }
}

impl From<infra_model::error::ModelError> for Fail {
    fn from(e: infra_model::error::ModelError) -> Self {
        Fail::new(e.code, if e.path.is_empty() { e.message } else { format!("{}: {}", e.path, e.message) })
    }
}

pub(super) type Res = std::result::Result<Done, Fail>;

/// Print a result (one JSON object with `--json`) and turn a non-zero exit
/// into the CLI's exit error (`axiom infra: <message>` on stderr).
pub(super) fn emit(command: &str, as_json: bool, result: Res) -> Result<()> {
    let (code, message) = match result {
        Ok(done) => {
            if as_json {
                let mut o = json!({"command": command, "ok": done.exit == exit::OK, "exitCode": done.exit});
                merge(&mut o, done.json);
                println!("{}", serde_json::to_string_pretty(&o).unwrap_or_default());
            } else if !done.human.is_empty() {
                println!("{}", done.human.trim_end());
            }
            let message = match done.exit {
                exit::OK => return Ok(()),
                exit::DRIFT => "drift found".to_owned(),
                exit::INTERRUPTED => "an earlier apply was interrupted; run `axiom infra apply` to finish it".to_owned(),
                other => format!("exit {other}"),
            };
            (done.exit, message)
        }
        Err(fail) => {
            if as_json {
                let mut o = json!({"command": command, "ok": false, "exitCode": fail.exit, "error": {"code": fail.code, "message": fail.message}});
                merge(&mut o, fail.data);
                println!("{}", serde_json::to_string_pretty(&o).unwrap_or_default());
            }
            (fail.exit, format!("{}: {}", fail.code, fail.message))
        }
    };
    Err(super::auth::Exit { code, message }.into())
}

fn merge(o: &mut Value, extra: Value) {
    if let (Some(dst), Value::Object(src)) = (o.as_object_mut(), extra) {
        for (k, v) in src {
            dst.entry(k).or_insert(v);
        }
    }
}

// ---------------------------------------------------------------------------
// Commands

/// The `--allow-*` switches of `apply` and `destroy`.
#[derive(Clone, Copy, Debug, Default, clap::Args)]
pub struct AllowFlags {
    /// Allow deleting resources.
    #[arg(long)]
    pub allow_destroy: bool,
    /// Allow replacing resources.
    #[arg(long)]
    pub allow_replace: bool,
    /// Allow changes that lose data.
    #[arg(long)]
    pub allow_data_loss: bool,
    /// Allow changes that widen public exposure.
    #[arg(long)]
    pub allow_exposure: bool,
    /// Allow a workload's authority to widen.
    #[arg(long)]
    pub allow_authority_increase: bool,
    /// Require each flagged risk's --allow-* switch even where emulated
    /// environments approve it automatically.
    #[arg(long)]
    pub strict_flags: bool,
}

impl AllowFlags {
    fn allowed(&self) -> BTreeSet<RiskClass> {
        [
            (self.allow_destroy, RiskClass::Destroy),
            (self.allow_replace, RiskClass::Replace),
            (self.allow_data_loss, RiskClass::DataLoss),
            (self.allow_exposure, RiskClass::Exposure),
            (self.allow_authority_increase, RiskClass::AuthorityIncrease),
        ]
        .into_iter()
        .filter_map(|(on, class)| on.then_some(class))
        .collect()
    }
}

/// One engine command.
pub enum EngineCommand<'a> {
    Plan { env: Option<&'a str>, out: Option<&'a Path>, refresh: bool },
    Apply { env: Option<&'a str>, plan: Option<&'a Path>, allow: AllowFlags, wait: bool },
    Drift { env: Option<&'a str> },
    Destroy { env: Option<&'a str>, allow: AllowFlags },
    Outputs { env: Option<&'a str> },
    Status { env: Option<&'a str> },
    /// `axiom infra dns` (manual DNS mode records, IF9 DC9-14).
    Dns { env: Option<&'a str> },
    /// `axiom infra rollback` (IF10 DC10-19).
    Rollback { env: Option<&'a str>, workload: &'a str },
}

impl EngineCommand<'_> {
    fn name(&self) -> &'static str {
        match self {
            Self::Plan { .. } => "plan",
            Self::Apply { .. } => "apply",
            Self::Drift { .. } => "drift",
            Self::Destroy { .. } => "destroy",
            Self::Outputs { .. } => "outputs",
            Self::Status { .. } => "status",
            Self::Dns { .. } => "dns",
            Self::Rollback { .. } => "rollback",
        }
    }
}

/// Run one engine command for the project that owns `start`.
pub async fn run(start: &Path, command: EngineCommand<'_>, as_json: bool) -> Result<()> {
    let name = command.name();
    let result = dispatch(start, command).await;
    emit(name, as_json, result)
}

async fn dispatch(start: &Path, command: EngineCommand<'_>) -> Res {
    let project = Project::load(start)?;
    match command {
        EngineCommand::Plan { env, out, refresh } => {
            let env = project.environment(env)?;
            cmd_plan(&project, &env, out, refresh).await
        }
        EngineCommand::Apply { env, plan, allow, wait } => {
            let env = project.environment(env)?;
            cmd_apply_with(&project, &env, plan, &allow, false, wait).await
        }
        EngineCommand::Destroy { env, allow } => {
            let env = project.environment(env)?;
            cmd_apply(&project, &env, None, &allow, true).await
        }
        EngineCommand::Drift { env } => {
            let env = project.environment(env)?;
            cmd_drift(&project, &env).await
        }
        EngineCommand::Outputs { env } => {
            let env = project.environment(env)?;
            cmd_outputs(&project, &env)
        }
        EngineCommand::Status { env } => cmd_status(&project, env).await,
        EngineCommand::Dns { env } => {
            let env = project.environment(env)?;
            super::infra_dns::cmd_dns(&project, &env)
        }
        EngineCommand::Rollback { env, workload } => {
            let env = project.environment(env)?;
            super::infra_rollback::cmd_rollback(&project, &env, workload).await
        }
    }
}

// ---------------------------------------------------------------------------
// Project

/// The compiled infrastructure project.
pub(super) struct Project {
    infra: InfraProject,
}

impl Project {
    /// Find, compile and check the project that owns `start`. Nothing is written.
    pub(super) fn load(start: &Path) -> std::result::Result<Self, Fail> {
        let root = infra_link::owning_root(start)
            .ok_or_else(|| Fail::new("AIN303", format!("no AxiomDeps.toml at or above {}", start.display())))?;
        let infra = infra_link::load_infra(&root, false).map_err(Fail::cli)?;
        infra_model::plan::check_for_engine(&infra.plan)?;
        Ok(Self { infra })
    }

    pub(super) fn plan(&self) -> &Plan {
        &self.infra.plan
    }

    /// The loaded project (manifest, lock, root). CLI10-B.
    pub(super) fn infra(&self) -> &InfraProject {
        &self.infra
    }

    pub(super) fn root(&self) -> &Path {
        &self.infra.root
    }

    /// The environment named, else the single emulated one.
    pub(super) fn environment(&self, named: Option<&str>) -> std::result::Result<String, Fail> {
        infra_link::select_environment(self.plan(), named, "--env").map_err(Fail::cli)
    }

    /// The environment, refused with `AIN112` when it is live (DC4-8). Runs
    /// before any credential, sandbox or cloud is read.
    pub(super) fn emulated(&self, env: &str) -> std::result::Result<&infra_model::plan::PlanEnvironment, Fail> {
        let e = self.plan().environment(env).ok_or_else(|| Fail::new("AIN310", format!("environment `{env}` is not declared")))?;
        if e.mode != PlanMode::Emulated {
            return Err(Fail::new(
                "AIN112",
                format!("`{env}` is a live environment; planning and applying live environments is available in a later release"),
            ));
        }
        Ok(e)
    }

    /// IF10 (DC10-15): the environment the engine commands drive. As
    /// [`Self::emulated`], except that a live environment of an
    /// `axiomCloud`-only plan is allowed: Axiom Cloud is reached with the
    /// user's own session (`infra_axiom`), so `AIN112` is lifted for it only.
    pub(super) fn engine_environment(&self, env: &str) -> std::result::Result<&infra_model::plan::PlanEnvironment, Fail> {
        match self.plan().environment(env) {
            Some(e) if e.mode == PlanMode::Live && super::infra_axiom::axiom_only(self.plan()) => Ok(e),
            _ => self.emulated(env),
        }
    }

    pub(super) fn store(&self) -> std::result::Result<LocalStateStore, Fail> {
        Ok(LocalStateStore::new(self.root().join(".axiom/infrastructure/state"))?)
    }

    fn state(&self, cx: &EnvContext<'_>, store: &LocalStateStore) -> std::result::Result<State, Fail> {
        match store.read(&cx.env_key)? {
            Some(s) => Ok(s),
            None => Ok(cx.fresh_state(infra_model::codec::Uuid::new_v4()?, None)?),
        }
    }

    pub(super) fn supervisor(&self, env: &str) -> Supervisor {
        Supervisor::new(super::infra_sandbox::sandbox_paths(self.root(), env), self.root(), env, SandboxMode::Local, CLI_VERSION)
    }

    fn env_dir(&self, env: &str) -> PathBuf {
        infra_link::environment_dir(self.root(), env, None)
    }

    /// Producer outputs for every project this environment imports from
    /// (`[packages.<alias>]` of kind infrastructure): the producer's
    /// `outputs.json` for the same environment. Aliases the plan does not
    /// read are skipped by the engine.
    pub(super) fn imports(&self, env: &str) -> std::result::Result<Vec<ImportedOutputs>, Fail> {
        let mut out = Vec::new();
        for (alias, package) in &self.infra.manifest.packages {
            if package.kind != axiom_lib::package::PackageKind::Infrastructure {
                continue;
            }
            let artifact = if package.artifact.is_absolute() { package.artifact.clone() } else { self.root().join(&package.artifact) };
            let Some(producer) = infra_link::owning_root(artifact.parent().unwrap_or(&artifact)) else { continue };
            let dir = infra_link::environment_dir(&producer, env, None);
            if let Some(outputs) = infra_link::read_outputs(&dir).map_err(Fail::cli)? {
                out.push(ImportedOutputs { alias: alias.clone(), outputs });
            }
        }
        Ok(out)
    }

    /// What the link step in plan mode gives the engine for every declared
    /// workload: its requested authority (cloud grants from the link record,
    /// never from `deployment.json`, whose grants keep the backend's own
    /// operation names) and its derived inputs (schedules and the delivery
    /// record store, IF6 E6-9). `None` when the project declares no workload.
    pub(super) async fn link_inputs(&self, env: &str) -> std::result::Result<LinkInputs, Fail> {
        let records = infra_link::plan_mode_records(&self.infra, env, None).await.map_err(Fail::cli)?;
        Ok(match records {
            Some(rs) => LinkInputs {
                authority: Some(rs.iter().map(WorkloadAuthority::from_link).collect()),
                derived: Some(rs.iter().map(WorkloadDerived::from_link).collect()),
            },
            None => LinkInputs::default(),
        })
    }
}

/// The plan-mode link step's inputs to plan, apply and drift.
#[derive(Default)]
pub(super) struct LinkInputs {
    pub(super) authority: Option<Vec<WorkloadAuthority>>,
    pub(super) derived: Option<Vec<WorkloadDerived>>,
}

// ---------------------------------------------------------------------------
// Target

/// A running sandbox: its engine record, the deployer key, its supervisor.
pub(super) struct Running {
    pub(super) record: EngineRecord,
    pub(super) deployer: AccessKey,
    pub(super) sup: Supervisor,
}

pub(super) async fn running(p: &Project, env: &str) -> std::result::Result<Running, Fail> {
    super::infra_sandbox::refuse_stale(p.root(), env)?;
    let sup = p.supervisor(env);
    let engine = super::infra_sandbox::aws_engine()?;
    let status = sup.status(&engine).await?;
    let Some((record, live)) = status.into_iter().next() else {
        return Err(Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("no sandbox is running for `{env}`; start it first")));
    };
    if live != Liveness::Running {
        return Err(Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("the sandbox for `{env}` is not running ({live:?}); start it again")));
    }
    let creds = sup.load_or_create_credentials()?;
    let deployer = creds.deployer.ok_or_else(|| Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("the sandbox for `{env}` has no deployer key; start it again")))?;
    Ok(Running { record, deployer, sup })
}

/// Sandbox class of every resource; refuses resources the sandbox cannot
/// realise yet, before any engine is contacted.
fn check_classes(plan: &Plan) -> std::result::Result<(), Fail> {
    let mut resources = Vec::new();
    for r in &plan.resources {
        let provider = match plan.provider(&r.provider).map(|x| x.kind) {
            Some(ProviderKind::Aws) => SbProvider::Aws,
            Some(ProviderKind::Gcp) => SbProvider::Gcp,
            // The local provider realises its kinds itself (AIN201).
            Some(ProviderKind::Local) => continue,
            // IF10 (DC10-15): Axiom Cloud realises its kinds (no sandbox class).
            Some(ProviderKind::AxiomCloud) => continue,
            other => {
                return Err(Fail::new(
                    "AXINFRA_PROVIDER_UNBOUND",
                    format!("{}: provider `{}` ({}) has no driver in this build", r.id, r.provider, other.map(|k| k.as_str()).unwrap_or("unknown")),
                ));
            }
        };
        resources.push(PlannedResource { resource: r.id.clone(), kind: r.kind.as_str().to_owned(), provider });
    }
    // localEngine resources (sqlDatabase) are routed to the local driver.
    let _classes: Vec<(String, SandboxClass)> = super::infra_sandbox::check_classes(&resources)?;
    Ok(())
}

/// The engine target of an emulated environment.
pub(super) async fn target(p: &Project, env: &str) -> std::result::Result<(Target, Option<Running>), Fail> {
    let penv = p.engine_environment(env)?;
    let plan = p.plan();
    check_classes(plan)?;
    // Image builds (IF9 DC9-16/17): the package contexts of this environment
    // and fallback A only outside protected environments.
    let contexts = Arc::new(PackageContexts::new(p, env));
    let mut t = Target { deadline_ms: DEADLINE_MS, ..Default::default() };
    let mut run = None;
    // IF10 CLI10-B: the sandbox migration runner reads the lock and binds.
    let local = Arc::new(infra_local::LocalDriver::new(p.root()).with_hooks(super::infra_sandbox_local::Hooks::of(p)));
    for prov in &plan.providers {
        match prov.kind {
            ProviderKind::Local => {
                let b = ProviderBinding::from_plan(plan, penv, &prov.id, local.clone(), None, "local", "local")?;
                t.providers.insert(prov.id.clone(), b);
            }
            // Only local-engine resources on this provider: no AWS emulator needed.
            ProviderKind::Aws if infra_local::provider_is_local_only(plan, &prov.id) => {
                let b = ProviderBinding::from_plan(plan, penv, &prov.id, local.clone(), None, "us-east-1", "000000000000")?;
                t.providers.insert(prov.id.clone(), b);
            }
            ProviderKind::Aws => {
                if run.is_none() {
                    run = Some(running(p, env).await?);
                }
                let r = run.as_ref().expect("set above");
                let identity = aws_identity(&r.deployer)?;
                let config = infra_aws::AwsDriverConfig { key_deletion_window_days: 7, secret_recovery_window_days: 7, ..Default::default() };
                let driver = Arc::new(infra_aws::AwsDriver::new(identity, config).with_image_build(aws_image_build(penv.protected, &contexts)));
                let driver = Arc::new(infra_local::Routed::new(driver, local.clone()));
                let b = ProviderBinding::from_plan(plan, penv, &prov.id, driver, Some(r.record.endpoint.clone()), &r.record.region, &r.record.account_id)?;
                t.providers.insert(prov.id.clone(), b);
            }
            ProviderKind::Gcp if infra_local::provider_is_local_only(plan, &prov.id) => {
                let b = ProviderBinding::from_plan(plan, penv, &prov.id, local.clone(), None, DEFAULT_EMULATED_GCP_REGION, DEFAULT_EMULATED_GCP_PROJECT)?;
                t.providers.insert(prov.id.clone(), b);
            }
            ProviderKind::Gcp => {
                let mut b = gcp_binding(plan, penv, &prov.id, &contexts)?;
                b.driver = Arc::new(infra_local::Routed::new(b.driver, local.clone()));
                t.providers.insert(prov.id.clone(), b);
            }
            // IF10 (DC10-16): an emulated environment whose sandbox is the
            // local Axiom Cloud: the plane's own session; workload and
            // migration rows on the local engine.
            ProviderKind::AxiomCloud if penv.mode == PlanMode::Emulated && super::infra_sandbox_axiom::claims(p.root(), plan, env) => {
                let b = super::infra_sandbox_axiom::binding(p.root(), plan, penv, &prov.id, local.clone())?;
                t.providers.insert(prov.id.clone(), b);
            }
            // IF10 (DC10-15): Axiom Cloud with the user's session.
            ProviderKind::AxiomCloud => {
                let b = super::infra_axiom::binding(p.root(), plan, penv, &prov.id)?;
                t.providers.insert(prov.id.clone(), b);
            }
            other => {
                return Err(Fail::new("AXINFRA_PROVIDER_UNBOUND", format!("provider `{}` ({other}) has no driver in this build", prov.id)));
            }
        }
    }
    Ok((t, run))
}

fn aws_identity(key: &AccessKey) -> std::result::Result<Arc<infra_signers::aws::AwsIdentity>, Fail> {
    let creds = infra_signers::aws::AwsCredentials::from_static(&key.access_key_id, &key.secret_access_key)
        .map_err(|e| Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("the sandbox deployer key is unusable: {e}")))?;
    Ok(infra_signers::aws::AwsIdentity::from_credentials(creds))
}

#[cfg(feature = "infra-gcp")]
fn gcp_binding(
    plan: &Plan,
    penv: &infra_model::plan::PlanEnvironment,
    provider: &str,
    contexts: &Arc<PackageContexts>,
) -> std::result::Result<ProviderBinding, Fail> {
    use infra_signers::google::{scopes, GoogleIdentity, GoogleSigner};
    let endpoint = std::env::var(GCP_ENDPOINT_ENV).ok().filter(|v| !v.is_empty()).ok_or_else(|| {
        Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("no GCP emulator for `{}`; set {GCP_ENDPOINT_ENV} to its loopback URL", penv.name))
    })?;
    let project = std::env::var(GCP_PROJECT_ENV).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| DEFAULT_EMULATED_GCP_PROJECT.to_owned());
    let signer = GoogleSigner::new(GoogleIdentity::emulator(), [scopes::CLOUD_PLATFORM]);
    let mut config = infra_gcp::GcpConfig::new(signer);
    config.poll = infra_gcp::PollPolicy {
        initial: std::time::Duration::from_millis(200),
        max: std::time::Duration::from_secs(2),
        budget: std::time::Duration::from_secs(120),
        max_polls: 200,
    };
    config.image_build = gcp_image_build(penv.protected, contexts);
    // IF10 lead ruling L10-SBX-2 (CLI10-B): Private Service Access is
    // `substituted` in floci-gcp runs (floci-gcp refuses `VPC_PEERING`
    // addresses; the sandbox's databases are local).
    config.psa_substituted = true;
    let driver = Arc::new(infra_gcp::GcpDriver::new(config).map_err(|e| Fail::new("AXINFRA_PROVIDER_UNBOUND", e.to_string()))?);
    Ok(ProviderBinding::from_plan(plan, penv, provider, driver, Some(endpoint), DEFAULT_EMULATED_GCP_REGION, &project)?)
}

#[cfg(not(feature = "infra-gcp"))]
fn gcp_binding(
    _plan: &Plan,
    _penv: &infra_model::plan::PlanEnvironment,
    provider: &str,
    _contexts: &Arc<PackageContexts>,
) -> std::result::Result<ProviderBinding, Fail> {
    let _ = (GCP_ENDPOINT_ENV, GCP_PROJECT_ENV, DEFAULT_EMULATED_GCP_PROJECT, DEFAULT_EMULATED_GCP_REGION);
    Err(Fail::new("AXINFRA_PROVIDER_UNBOUND", format!("provider `{provider}` (gcp) has no driver in this build")))
}

// ---------------------------------------------------------------------------
// plan, apply, destroy

fn now() -> std::result::Result<Timestamp, Fail> {
    Timestamp::parse(&infra_sandbox::util::now_rfc3339()).ok_or_else(|| Fail::new("AXINFRA_CLI", "the system clock is unreadable"))
}

fn change_json(c: &ChangeSet, sha: &str, notes: &[String]) -> Value {
    let actions: Vec<Value> = c
        .actions
        .iter()
        .map(|a| {
            json!({"resource": a.resource, "action": a.action.as_str(), "changed": a.changed, "replaceBecause": a.replace_because,
                   "risks": a.risks.iter().map(|r| r.as_str()).collect::<Vec<_>>(), "physicalName": a.physical_name,
                   "instanceId": a.instance_id, "dependsOn": a.depends_on})
        })
        .collect();
    let mut counts = serde_json::Map::new();
    for a in &c.actions {
        let e = counts.entry(a.action.as_str().to_owned()).or_insert(json!(0));
        *e = json!(e.as_u64().unwrap_or(0) + 1);
    }
    let flags: BTreeSet<String> = c.risks.iter().filter_map(|r| r.flag.clone()).collect();
    let authority: Vec<Value> = c
        .authority
        .iter()
        .map(|a| serde_json::to_value(a).unwrap_or(Value::Null))
        .collect();
    let mut j = json!({
        "environment": c.environment,
        "changeSha256": sha,
        "planSha256": c.plan_sha256.to_hex(),
        "stateSerial": c.state.serial.0.to_string(),
        "actions": actions,
        "counts": counts,
        "risks": c.risks.iter().map(|r| json!({"class": r.class.as_str(), "resource": r.resource, "flag": r.flag})).collect::<Vec<_>>(),
        "requiredFlags": flags,
        "authority": authority,
        "approval": c.approval.required.as_str(),
        "notes": notes,
    });
    // IF9 DC9-7: the change set's reachability section, in its own shape
    // (part 40 §2.6). Omitted when the change set has none.
    if let Some(r) = &c.reachability {
        j["reachability"] = serde_json::to_value(r).unwrap_or(Value::Null);
    }
    j
}

fn change_human(c: &ChangeSet, sha: &str) -> String {
    let mut s = format!("Change set for `{}` ({}):\n", c.environment, &sha[..12]);
    if c.actions.is_empty() {
        s.push_str("  no resources\n");
    }
    for a in &c.actions {
        let mut line = format!("  {:<8} {}", a.action.as_str(), a.resource);
        if !a.changed.is_empty() {
            line.push_str(&format!("  changed {}", a.changed.join(", ")));
        }
        if !a.replace_because.is_empty() {
            line.push_str(&format!("  replace because {}", a.replace_because.join(", ")));
        }
        if !a.risks.is_empty() {
            line.push_str(&format!("  risks {}", a.risks.iter().map(|r| r.as_str()).collect::<Vec<_>>().join(", ")));
        }
        s.push_str(&line);
        s.push('\n');
    }
    if !c.authority.is_empty() {
        s.push_str("Authority:\n");
        for a in &c.authority {
            let v = serde_json::to_value(a).unwrap_or(Value::Null);
            let workload = v.get("workload").and_then(Value::as_str).unwrap_or("?");
            let change = v.get("change").and_then(Value::as_str).unwrap_or("?");
            let grant = v.get("grant").and_then(Value::as_str).unwrap_or("?");
            s.push_str(&format!("  {workload:<20} {change:<6} {grant}\n"));
        }
    }
    let flags: BTreeSet<String> = c.risks.iter().filter_map(|r| r.flag.clone()).collect();
    if !flags.is_empty() {
        s.push_str(&format!("Needs: {}\n", flags.into_iter().collect::<Vec<_>>().join(" ")));
    }
    s
}

pub(super) async fn compute(p: &Project, env: &str, target: &Target, imports: &[ImportedOutputs], destroy: bool, refresh: bool) -> std::result::Result<Planned, Fail> {
    let plan_doc = p.plan();
    let cx = EnvContext::new(plan_doc, env, None)?;
    let store = p.store()?;
    let state = p.state(&cx, &store)?;
    let inputs = if destroy { LinkInputs::default() } else { p.link_inputs(env).await? };
    let mut req = PlanRequest::new(plan_doc, env, &state, now()?);
    req.destroy = destroy;
    req.refresh = refresh;
    req.cli = CLI_VERSION.into();
    req.imports = imports.to_vec();
    req.authority = inputs.authority;
    req.derived = inputs.derived;
    req.images = if destroy { None } else { PackageContexts::new(p, env).inputs(plan_doc)? };
    let release = if destroy { None } else { with_launch(p, env, release(p, env, Some(&state))?).await? };
    req.release = release;
    Ok(plan(&req, target, &mut InstanceIdGenerator::os()).await?)
}

async fn cmd_plan(p: &Project, env: &str, out: Option<&Path>, refresh: bool) -> Res {
    let (target, _run) = target(p, env).await?;
    let imports = p.imports(env)?;
    let planned = compute(p, env, &target, &imports, false, refresh).await?;
    let sha = planned.change_sha256.to_hex();
    let builds = image_warnings(p, env, &planned.change_set)?;
    let mut notes = planned.notes.clone();
    notes.extend(builds.iter().cloned());
    let mut j = change_json(&planned.change_set, &sha, &notes);
    let mut human = change_human(&planned.change_set, &sha);
    human.push_str(&reach_human(&planned.change_set, &planned.notes));
    human.push_str(&order_human(&planned.notes));
    for w in &builds {
        human.push_str(&format!("Warning: {w}\n"));
    }
    if let Some(path) = out {
        let bytes = planned.change_set.to_canonical_bytes()?;
        write_private(path, &bytes)?;
        j["out"] = json!(path);
        human.push_str(&format!("Wrote {}\n", path.display()));
    }
    Ok(Done::ok(j, human))
}

pub(super) async fn cmd_apply(p: &Project, env: &str, change_file: Option<&Path>, flags: &AllowFlags, destroy: bool) -> Res {
    cmd_apply_with(p, env, change_file, flags, destroy, false).await
}

/// `apply` with `--wait` (IF9 DC9-13): rows left waiting are polled in this
/// run until they finish or the provider's ceiling passes.
pub(super) async fn cmd_apply_with(p: &Project, env: &str, change_file: Option<&Path>, flags: &AllowFlags, destroy: bool, wait: bool) -> Res {
    let (target, run) = target(p, env).await?;
    // Part 70 §3.3: an apply holds the sandbox lock, so `up`, `reset`,
    // `down` and `destroy` wait for it (and it waits for them).
    let _sandbox_lock = match &run {
        Some(r) => Some(r.sup.lock(if destroy { "infra destroy" } else { "infra apply" }, &super::infra_sandbox::Stderr)?),
        None => None,
    };
    let plan_doc = p.plan();
    // DC10-18: a workload whose link is behind the applied plan is not rolled out.
    if !destroy {
        let stale = infra_link::stale_links(p.infra(), env).map_err(Fail::cli)?;
        // No cycle (VERIFY10): refuse only when `infra link` would succeed
        // now; a link that needs this apply's outputs is done by the apply
        // itself (L10-LINK-1).
        let linkable = !stale.is_empty() && relinks(p, env) && link_would_succeed(p, env).await;
        if !stale.is_empty() && !linkable {
            eprintln!(
                "Note: the link of {} is behind the applied plan and cannot run before this apply; apply links again before rollout.",
                stale.iter().map(|s| s.0.as_str()).collect::<Vec<_>>().join(", ")
            );
        }
        if let Some((w, linked, now)) = stale.first().filter(|_| linkable) {
            return Err(Fail::new(
                "AXINFRA_LINK_HOST_MISMATCH",
                format!(
                    "{w} was linked against plan {} but plan {} is applied; run `axiom infra link --env {env}` before apply{}",
                    &linked[..12.min(linked.len())],
                    &now[..12.min(now.len())],
                    if stale.len() > 1 { format!(" ({} workloads)", stale.len()) } else { String::new() }
                ),
            ));
        }
        // INT10: a version added to an emulated GCP secret since the last
        // apply reaches this apply's launch values (outputs pin it; written
        // again after the apply, which rewrites outputs from state).
        super::infra_seed::refresh_gcp_secret_versions(p, env).await?;
    }
    // LINK-RELINK: the outputs this apply started from; a post-apply link
    // runs when they moved.
    let outputs_before = std::fs::read(p.env_dir(env).join("outputs.json")).ok();
    let imports = p.imports(env)?;
    let (change, notes) = match change_file {
        Some(path) => {
            let bytes = std::fs::read(path).map_err(|e| Fail::new("AXINFRA_CLI", format!("read {}: {e}", path.display())))?;
            (ChangeSet::from_canonical_bytes(&bytes)?, Vec::new())
        }
        None => {
            let planned = compute(p, env, &target, &imports, destroy, false).await?;
            (planned.change_set, planned.notes)
        }
    };
    let sha = change.change_sha256()?.to_hex();
    let cx = EnvContext::new(plan_doc, env, None)?;
    // A protected environment refuses fallback A before anything is applied.
    let builds = if destroy { Vec::new() } else { image_warnings(p, env, &change)? };
    let mut notes = notes;
    notes.extend(builds.iter().cloned());
    let mut base = change_json(&change, &sha, &notes);
    let allowed = flags.allowed();
    let interactive = std::io::IsTerminal::is_terminal(&std::io::stdin()) && std::env::var_os("CI").is_none();
    let decision = decide(&ApprovalInput {
        change: &change,
        class: cx.class,
        run: if interactive { RunKind::Interactive } else { RunKind::Ci },
        flags: &allowed,
        confirmed: false,
        hash_approval: None,
        runner: "axiom",
        now_unix: infra_sandbox::util::unix_now(),
    });
    let approved = match decision {
        ApprovalDecision::Approved(a) => a,
        ApprovalDecision::NeedsConfirmation { risks } => {
            return Err(Fail::new(
                "AXINFRA_CHANGE_APPROVAL_REQUIRED",
                format!("the change set has {} flagged risk(s); pass the --allow-* switches it lists", risks.len()),
            )
            .exit(exit::APPROVAL)
            .data(base));
        }
        ApprovalDecision::Refused(e) => return Err(Fail::from(e).exit(exit::APPROVAL).data(base)),
    };
    if flags.strict_flags {
        let missing: BTreeSet<String> =
            change.risks.iter().filter(|r| r.flag.is_some() && !allowed.contains(&r.class)).filter_map(|r| r.flag.clone()).collect();
        if !missing.is_empty() {
            let m: Vec<String> = missing.into_iter().collect();
            base["missingFlags"] = json!(m);
            return Err(Fail::new(
                "AXINFRA_CHANGE_APPROVAL_REQUIRED",
                format!("the change set needs {} (--strict-flags); nothing was applied", m.join(" ")),
            )
            .exit(exit::APPROVAL)
            .data(base));
        }
    }
    let store = p.store()?;
    if let Some(r) = &run {
        let _ = r.sup.set_status(SandboxStatus::Applying, Some(&change.plan_sha256.to_hex()));
    }
    // Producer outputs are read again just before apply: the engine refuses
    // a change set whose imports moved since it was planned.
    let imports = p.imports(env)?;
    let mut req = ApplyRequest::new(plan_doc, &change, &approved, &store);
    req.holder = format!("axiom pid {}", std::process::id());
    req.imports = imports.clone();
    // The derived inputs the change set was planned with (schedules); a
    // destroy derives nothing.
    req.derived = if destroy { None } else { p.link_inputs(env).await?.derived };
    req.images = if destroy { None } else { PackageContexts::new(p, env).inputs(plan_doc)? };
    // IF10 hand-off (CLI10-A): image/package digests, schema digests and
    // site content digests, the same inputs the change set was planned with.
    req.release = if destroy { None } else { with_launch(p, env, release(p, env, store.read(&cx.env_key)?.as_ref())?).await? };
    req.wait = wait.then(WaitPolicy::default);
    req.progress = super::infra_rollback::stderr_progress();
    // IF10 LINK-RELINK (ruling L10-LINK-1): link again inside the apply,
    // with the outputs of the phases before rollout, and roll out with it.
    let relinks = !destroy && relinks(p, env);
    if relinks {
        req.relink = Some(relink_hook(p, env, run.as_ref()));
    }
    let summary = match apply(&req, &target).await {
        Ok(s) => s,
        Err(e) => {
            if let Some(r) = &run {
                let _ = r.sup.set_status(SandboxStatus::Ready, None);
            }
            let fail = Fail::from(e);
            apply_event(p, env, &change, &sha, Some(&fail));
            return Err(fail.data(base));
        }
    };
    let results: Vec<Value> = summary
        .results
        .iter()
        .map(|r| {
            let (outcome, detail) = match &r.outcome {
                Outcome::Noop => ("noop", Value::Null),
                Outcome::Applied => ("applied", Value::Null),
                Outcome::Retained => ("retained", Value::Null),
                Outcome::Scheduled { until } => ("scheduled", json!({"until": until})),
                Outcome::Failed { error } => ("failed", json!({"code": error.code, "message": error.message})),
                Outcome::Skipped { blocked_by } => ("skipped", json!({"blockedBy": blocked_by})),
                Outcome::NeedsReplan { reason } => ("needsReplan", json!({"reason": reason})),
                Outcome::Waiting { reason: WaitReason::AwaitingValidation { records } } => {
                    ("waiting", json!({"awaitingValidation": true, "records": record_lines(records)}))
                }
                Outcome::Waiting { reason: WaitReason::InProgress { operation, message } } => {
                    ("waiting", json!({"operation": operation, "message": message}))
                }
                Outcome::Blocked { blocked_by } => ("blocked", json!({"blockedBy": blocked_by})),
            };
            json!({"resource": r.resource, "action": r.action.as_str(), "outcome": outcome, "detail": detail})
        })
        .collect();
    let retained: Vec<String> = summary.results.iter().filter(|r| r.outcome == Outcome::Retained).map(|r| r.resource.clone()).collect();
    let scheduled: Vec<String> =
        summary.results.iter().filter(|r| matches!(r.outcome, Outcome::Scheduled { .. })).map(|r| r.resource.clone()).collect();
    base["results"] = json!(results);
    base["complete"] = json!(summary.complete);
    base["serial"] = json!(summary.serial.0.to_string());
    base["retained"] = json!(retained);
    base["scheduled"] = json!(scheduled);
    let waiting: Vec<String> = summary.waiting().iter().map(|r| r.resource.clone()).collect();
    if summary.is_waiting() {
        base["status"] = json!("waiting");
        base["waiting"] = json!(waiting);
    }
    let mut human = change_human(&change, &sha);
    human.push_str(&reach_human(&change, &[]));
    human.push_str(&order_human(&notes));
    for w in &builds {
        human.push_str(&format!("Warning: {w}\n"));
    }
    if let Some((j, text)) = super::infra_rollback::phase_report(&summary) {
        merge(&mut base, j);
        human.push_str(&text);
    }
    for r in &summary.results {
        let outcome = match &r.outcome {
            Outcome::Failed { error } => format!("failed ({}: {})", error.code, error.message),
            Outcome::Skipped { blocked_by } => format!("skipped (blocked by {})", blocked_by.join(", ")),
            Outcome::Waiting { reason: WaitReason::AwaitingValidation { records } } => {
                let lines = record_lines(records);
                if lines.is_empty() {
                    "waiting (certificate awaiting DNS validation)".to_owned()
                } else {
                    format!("waiting (certificate awaiting DNS validation; records: {})", lines.join("; "))
                }
            }
            Outcome::Waiting { reason: WaitReason::InProgress { message, .. } } => format!("waiting (still in progress: {message})"),
            Outcome::Blocked { blocked_by } => format!("blocked (waiting for {})", blocked_by.join(", ")),
            other => format!("{other:?}").to_lowercase(),
        };
        human.push_str(&format!("  → {} {outcome}\n", r.resource));
    }
    if !retained.is_empty() {
        human.push_str(&format!("Retained (left in the cloud, rows removed): {}\n", retained.join(", ")));
    }
    // IF9 ENG-STAB (DC9-5), shown at INT10: network rows kept widened because
    // a dependent did not succeed; the next apply narrows them.
    if !summary.widened.is_empty() {
        base["widened"] = json!(summary.widened);
        for (net, deps) in &summary.widened {
            human.push_str(&format!(
                "Widened: {net} keeps its old and new rules because {} did not finish; the next `axiom infra apply` narrows it.\n",
                deps.join(", ")
            ));
        }
    }
    if summary.is_waiting() {
        human.push_str(&format!(
            "Waiting: {} row(s) are not finished yet ({}); every other row was applied. Run `axiom infra apply --wait` to finish them; `axiom infra dns` lists records to publish.\n",
            waiting.len(),
            waiting.join(", ")
        ));
    }
    if let Some(e) = summary.error() {
        if let Some(r) = &run {
            let _ = r.sup.set_status(SandboxStatus::Ready, None);
        }
        eprint!("{human}");
        let fail = Fail::new(e.code, e.message);
        apply_event(p, env, &change, &sha, Some(&fail));
        return Err(fail.data(base));
    }
    apply_event(p, env, &change, &sha, None);
    // Local servers of resources that have no row any more (retained) stop.
    {
        let state = store.read(&cx.env_key).ok().flatten();
        match infra_local::stop_unlisted(p.root(), &plan_doc.namespace, &cx.env_key, state.as_ref()).await {
            Ok(stopped) if !stopped.is_empty() => {
                human.push_str(&format!("Stopped local database server(s), data kept: {}\n", stopped.join(", ")));
                base["localStopped"] = json!(stopped);
            }
            Ok(_) => {}
            Err(e) => base["localStopError"] = json!(e.to_string()),
        }
        if let (true, Some(state)) = (run.is_none(), &state) {
            let probes = infra_local::probe_rows(&target, &plan_doc.namespace, &cx.env_key, state).await;
            if !probes.is_empty() {
                for pr in &probes {
                    human.push_str(&format!("  probe {} {}\n", pr["resource"].as_str().unwrap_or(""), pr["probe"].as_str().unwrap_or("")));
                }
                base["probes"] = json!(probes);
            }
        }
    }
    // Outputs of the environment, for consumers, the link step and frontend builds.
    match write_outputs(p, env, &target, &imports, destroy) {
        Ok(Some(path)) => {
            base["outputsPath"] = json!(path);
            human.push_str(&format!("Outputs: {}\n", path.display()));
        }
        Ok(None) => {}
        Err(f) => {
            if let Some(r) = &run {
                let _ = r.sup.set_status(SandboxStatus::Ready, None);
            }
            return Err(f.data(base));
        }
    }
    // INT10: an emulated GCP environment pins its secrets' latest versions
    // (no seeds there; AIN342 asks for a version, then apply and link).
    if !destroy {
        if let Err(f) = super::infra_seed::refresh_gcp_secret_versions(p, env).await {
            base["secretVersionsError"] = json!(f.message);
        }
    }
    // LINK-RELINK: the in-apply link, and a link after the apply when the
    // outputs moved (a plan change without a rollout, seeded secrets, a link
    // the in-apply step could not finish), so the records pin the applied
    // plan and the next apply needs no `axiom infra link`.
    if let Some(r) = &summary.relink {
        base["relink"] = json!({"replaced": r.replaced, "error": r.error});
        if !r.replaced.is_empty() {
            human.push_str(&format!("Linked again before rollout: {}\n", r.replaced.join(", ")));
        }
        if let Some(e) = &r.error {
            human.push_str(&format!("Warning: the link before rollout gave nothing ({e}); rolled out with the planned launch values\n"));
        }
    }
    if let Some(r) = &run {
        let _ = r.sup.set_status(SandboxStatus::Applied, Some(&change.plan_sha256.to_hex()));
        match fidelity_report(p, env, &target, r).await {
            Ok((j, h)) => {
                base["fidelity"] = j;
                human.push_str(&h);
            }
            Err(f) => base["fidelityError"] = json!(f.message),
        }
        // Seeds of resources this apply created (IF5 DC5-16).
        if !destroy {
            let seeded = super::infra_seed::load(p, env, r.record.endpoint(), &r.record.region, &r.deployer, &super::infra_seed::Scope::New).await;
            match seeded {
                Ok(Some((j, h))) => {
                    base["seeds"] = j;
                    if !h.is_empty() {
                        human.push_str(&h);
                        human.push('\n');
                    }
                }
                Ok(None) => {}
                Err(f) => {
                    let seeds = f.data.get("seeds").cloned().unwrap_or(Value::Null);
                    base["seeds"] = seeds;
                    let message = format!("the change was applied, but loading seeds failed: {}", f.message);
                    let exit = f.exit;
                    return Err(Fail::new(f.code, message).exit(exit).data(base));
                }
            }
            // Outputs were written from state before the seeds: pin each
            // secret's current (seeded) version for the link step.
            if let Err(f) = super::infra_seed::refresh_secret_versions(p, env, r.record.endpoint(), &r.record.region, &r.deployer).await {
                base["secretVersionsError"] = json!(f.message);
            }
        }
    }
    if relinks {
        let after = std::fs::read(p.env_dir(env).join("outputs.json")).ok();
        let stale = infra_link::stale_links(p.infra(), env).map(|v| !v.is_empty()).unwrap_or(true);
        if after != outputs_before || stale {
            match post_apply_relink(p, env).await {
                Ok(done) => {
                    base["linkedAfterApply"] = json!({"linked": done.linked, "refused": done.refused});
                    for r in &done.refused {
                        human.push_str(&format!("Warning: link after apply refused {r}; run `axiom infra link --env {env}` once it is fixed\n"));
                    }
                }
                Err(e) => {
                    base["linkedAfterApply"] = json!({"error": format!("{e:#}")});
                    human.push_str(&format!("Warning: link after apply failed: {e:#}\n"));
                }
            }
        }
    }
    Ok(Done::ok(base, human))
}

/// One `events.jsonl` line for an apply in a sandbox (DC5-5): `apply` with
/// the actions (resources only), or `error` with the code. Watch writes its
/// own apply and error lines, with what is kept and lost, so it is skipped here.
fn apply_event(p: &Project, env: &str, change: &ChangeSet, sha: &str, failed: Option<&Fail>) {
    use infra_sandbox::events::{EventActor, EventKind};
    if super::infra_sandbox::actor() == EventActor::Watch {
        return;
    }
    let actions: Vec<String> = change
        .actions
        .iter()
        .filter(|a| !matches!(a.action, infra_model::change::ActionKind::Noop | infra_model::change::ActionKind::Read))
        .map(|a| format!("{} {}", a.action.as_str(), a.resource))
        .collect();
    match failed {
        Some(f) => super::infra_sandbox::record(p.root(), env, EventKind::Error, format!("apply failed: {}", f.code), Some(sha)),
        None => {
            let summary = if actions.is_empty() { "nothing to apply".to_owned() } else { format!("applied: {}", actions.join(", ")) };
            super::infra_sandbox::record(p.root(), env, EventKind::Apply, summary, Some(sha));
        }
    }
}

/// The value of every generated `INFRA_` variable of a delivery v2
/// `delivery.json` (IF6 CLI6, `LinkOutput.delivery_values`), for `axiom
/// run` against a sandbox. Queue URLs, topics, subscriptions, the record
/// store, notifying buckets and the scheduler's signer come from the
/// environment's state rows (attributes, native ids and members, as the
/// drivers recorded them); region and endpoint from the running sandbox.
/// Values are never printed. A value with no source is an `AIN311` error.
pub(crate) async fn delivery_env(
    infra: &InfraProject,
    env: &str,
    values: &BTreeMap<String, axiom_lib::infrastructure::link::DeliveryValue>,
) -> Result<Vec<(String, String)>> {
    use axiom_lib::infrastructure::link::DeliveryValue as V;
    if values.is_empty() {
        return Ok(Vec::new());
    }
    let cli = |f: Fail| anyhow::anyhow!("{}: {}", f.code, f.message);
    let cx = EnvContext::new(&infra.plan, env, None).map_err(|e| cli(e.into()))?;
    let store = LocalStateStore::new(infra.root.join(".axiom/infrastructure/state")).map_err(|e| cli(e.into()))?;
    let state = store.read(&cx.env_key).map_err(|e| cli(e.into()))?;
    let aws = infra.plan.providers.iter().any(|p| p.kind == ProviderKind::Aws);
    let sandbox = if aws {
        let place = super::infra_sandbox::Place { root: infra.root.clone(), env: env.to_owned() };
        Some(super::infra_sandbox::running_at(&place).await.map_err(cli)?.0)
    } else {
        None
    };
    let row = |id: &str| state.as_ref().and_then(|s| s.row(id));
    let attr = |id: &str, name: &str| {
        row(id).and_then(|r| r.attributes.iter().find(|a| a.name == name)).and_then(|a| match &a.value {
            infra_model::value::TypedValue::String(s) if !s.is_empty() => Some(s.clone()),
            _ => None,
        })
    };
    let native = |id: &str, name: &str| row(id).and_then(|r| r.native_ids.get(name)).filter(|v| !v.is_empty()).cloned();
    let mut out = Vec::new();
    let mut absent = Vec::new();
    for (name, value) in values {
        let found = match value {
            V::Region => sandbox.as_ref().map(|r| r.region.clone()),
            V::Endpoint => match &sandbox {
                Some(r) => Some(r.endpoint.clone()),
                None => std::env::var(GCP_ENDPOINT_ENV).ok().filter(|v| !v.is_empty()),
            },
            V::QueueUrl { queue } => attr(queue, "url").or_else(|| native(queue, "url")),
            // The driver's own dead-letter queue `<name>-dlq` beside the queue.
            V::DeadLetterUrl { queue } => attr(queue, "url").or_else(|| native(queue, "url")).and_then(|url| {
                let r = row(queue)?;
                let fifo = r.physical_name.ends_with(".fifo");
                let (base, _) = url.rsplit_once('/')?;
                Some(format!("{base}/{}", infra_aws::kinds::queue::dlq_name(&r.physical_name, fifo)))
            }),
            V::Topic { queue } => native(queue, "topic"),
            V::Subscription { queue, from: None } => native(queue, "subscription"),
            V::Subscription { queue, from: Some(sub) } => row(queue).and_then(|r| {
                r.members
                    .iter()
                    .find(|m| m.role == infra_model::state::MemberRole::FanOutSubscription && m.source.as_deref() == Some(sub.as_str()))
                    .map(|m| m.native_name.clone())
            }),
            V::DeadLetterTopic { queue } => native(queue, "deadLetterTopic"),
            V::DeadLetterSubscription { queue } => native(queue, "deadLetterSubscription"),
            // AWS: the DynamoDB table name; GCP: the database path.
            V::Records { collection } => match row(collection).map(|r| r.provider_kind) {
                Some(ProviderKind::Gcp) => native(collection, "name"),
                _ => attr(collection, "name"),
            },
            V::BucketName { bucket } => attr(bucket, "name").or_else(|| row(bucket).map(|r| r.physical_name.clone())),
            V::SchedulerServiceAccount { scheduler } => attr(scheduler, "serviceAccount"),
        };
        match found {
            Some(v) => out.push((name.clone(), v)),
            None => absent.push(name.clone()),
        }
    }
    if !absent.is_empty() {
        anyhow::bail!(
            "AIN311: the state of {env} provides no value for {}; run `axiom infra apply --env {env}` in {} to apply the environment",
            absent.join(", "),
            infra.root.display()
        );
    }
    Ok(out)
}

/// Write `outputs.json` after a complete apply (removed after a destroy
/// that left no rows). Returns the path written.
pub(super) fn write_outputs(p: &Project, env: &str, target: &Target, imports: &[ImportedOutputs], destroy: bool) -> std::result::Result<Option<PathBuf>, Fail> {
    let cx = EnvContext::new(p.plan(), env, None)?;
    let store = p.store()?;
    let path = p.env_dir(env).join("outputs.json");
    let state = store.read(&cx.env_key)?;
    let empty = state.as_ref().is_none_or(|s| s.resources.is_empty());
    if destroy && empty {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Fail::new("AXINFRA_CLI", format!("remove {}: {e}", path.display()))),
        }
        return Ok(None);
    }
    let Some(state) = state else { return Ok(None) };
    let outputs: Outputs = infra_engine::outputs::outputs(p.plan(), &state, target, imports)?;
    let bytes = Document::to_canonical_bytes(&outputs)?;
    write_private(&path, &bytes)?;
    Ok(Some(path))
}

/// Write `bytes` to `path` owner-only (folders 0700, file 0600), staged
/// then renamed so a reader never sees a partial file.
pub(super) fn write_private(path: &Path, bytes: &[u8]) -> std::result::Result<(), Fail> {
    let io = |e: std::io::Error| Fail::new("AXINFRA_CLI", format!("write {}: {e}", path.display()));
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    if !dir.exists() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(dir).map_err(io)?;
    }
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file().set_permissions(std::fs::Permissions::from_mode(0o600)).map_err(io)?;
    }
    std::io::Write::write_all(&mut tmp, bytes).map_err(io)?;
    tmp.as_file().sync_all().map_err(io)?;
    tmp.persist(path).map_err(|e| io(e.error))?;
    Ok(())
}

/// Probe every ready row and write the fidelity report beside the sandbox.
pub(super) async fn fidelity_report(p: &Project, env: &str, target: &Target, run: &Running) -> std::result::Result<(Value, String), Fail> {
    let plan_doc = p.plan();
    let cx = EnvContext::new(plan_doc, env, None)?;
    let store = p.store()?;
    let Some(state) = store.read(&cx.env_key)? else { return Ok((Value::Null, String::new())) };
    let mut resources = Vec::new();
    for row in &state.resources {
        let b = target.binding(&row.provider)?;
        let ctx = target.ctx(b, PlanMode::Emulated, ownership(&plan_doc.namespace, &cx.env_key, &row.id, &row.instance_id));
        let probe = if row.status != ResourceStatus::Ready {
            ProbeOutcome::NotRun
        } else {
            match b.driver.probe(&ctx, &row_identity(row), &row_attributes(row)).await {
                Ok(Probe::Healthy) => ProbeOutcome::Passed,
                Ok(Probe::NotApplicable) => ProbeOutcome::NotRun,
                Ok(Probe::Unhealthy { reason }) => ProbeOutcome::Failed { reason: ProbeFailure::EngineError, detail: reason },
                Err(e) => ProbeOutcome::Failed { reason: ProbeFailure::EngineError, detail: e.to_string() },
            }
        };
        let provider = if row.provider_kind == ProviderKind::Gcp { SbProvider::Gcp } else { SbProvider::Aws };
        resources.push(ResourceInput { resource: row.id.clone(), kind: row.kind.as_str().to_owned(), provider, probe });
    }
    let rec = &run.record;
    let input = ReportInput {
        environment: env.into(),
        mode: SandboxMode::Local,
        plan_sha256: Document::sha256(plan_doc)?.to_hex(),
        generated_at: infra_sandbox::util::now_rfc3339(),
        permissions: Permissions::Enforced,
        docker: false,
        engines: vec![EngineInput {
            id: rec.id.clone(),
            upstream_version: rec.version.clone(),
            sha256: rec.executable_sha256.clone(),
            endpoint: rec.endpoint.clone(),
            platform: rec.platform.clone(),
            translation: (rec.platform == "darwin-arm64").then(|| "rosetta2".to_string()),
            storage: rec.storage,
            signature_status: "pinnedOnly".into(),
            docker: false,
            notes: vec![EngineNote::UnverifiedEngine],
        }],
        resources,
        terraform: p.infra.terraform_fidelity.clone(),
    };
    let report = fidelity::build(&input)?;
    let bytes = fidelity::canonical_bytes(&report)?;
    let path = run.sup.paths.fidelity();
    write_private(&path, &bytes)?;
    let human = fidelity::render_human(&report, &|_| "AWS emulator");
    let j = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
    Ok((json!({"path": path, "healthy": report.healthy(), "report": j}), format!("{human}\n")))
}

// ---------------------------------------------------------------------------
// IF9: reachability section, image builds

/// The engine's apply-order note (IF10 DC10-7), when the change set runs in
/// phases: `Apply order: widen (…) → data (…) → migrate (…) → …`.
pub(super) fn order_human(notes: &[String]) -> String {
    notes
        .iter()
        .filter_map(|n| n.strip_prefix("apply order: "))
        .map(|o| format!("Apply order: {o}\n"))
        .collect()
}

// ---------------------------------------------------------------------------
// IF10 hand-off (CLI10-A): what was built, as digests

/// `sha256:<hex>`.
fn sha_ref(hex: &str) -> String {
    format!("sha256:{hex}")
}

/// The release the engine plans and applies with (IF10, `Release`):
///
/// * `digests` — per container workload: the registry digest of its
///   `image.<w>` row when that row was built from the current package
///   context (`contextSha256`), else `sha256:<contextSha256>` of the package
///   context, else `sha256:<artifact>` of the backend artifact pinned in
///   `AxiomProjects.lock`. A new digest is a rollout; the same one is not.
/// * `schemas` — per `sqlDatabase` whose `project` is a database project
///   pinned in `AxiomProjects.lock`: `sha256:<artifact>` (the
///   `database-schema` package). A new one runs the migration row.
/// * `sites` — per `aws`/`gcp` site: [`content_sha256`] of its frontend's
///   built output (`dist`, `build` or `out`), when built.
///
/// `None` when nothing is known: the engine keeps what state holds.
pub(super) fn release(p: &Project, env: &str, state: Option<&State>) -> std::result::Result<Option<Release>, Fail> {
    let plan = p.plan();
    let contexts: BTreeMap<String, String> = PackageContexts::new(p, env)
        .inputs(plan)?
        .unwrap_or_default()
        .into_iter()
        .map(|i| (i.workload, i.context_sha256))
        .collect();
    let lock = infra_link::read_projects_lock(&p.infra).map_err(Fail::cli)?;
    let locked = |alias: &str| lock.as_ref().and_then(|l| l.project(alias)).map(|x| x.artifact_sha256.to_hex());
    let mut r = Release::default();
    for w in plan.workloads.iter().filter(|w| w.runtime == infra_model::enums::WorkloadRuntime::Container) {
        let built = contexts.get(&w.id).and_then(|ctx| image_digest(state, &w.id, ctx));
        let digest = built.or_else(|| contexts.get(&w.id).map(|c| sha_ref(c))).or_else(|| locked(&w.backend).map(|h| sha_ref(&h)));
        if let Some(d) = digest {
            r.digests.insert(w.id.clone(), d);
        }
    }
    // IF10 (DC10-15): an axiomCloud workload's release digest is its
    // container input's manifest digest (the hand-off folder).
    // (Never an image digest: without a hand-off folder, state keeps its value.)
    let handed = super::infra_axiom::workload_digests(p.root(), plan, env)?;
    // INT10-FIX (C10-25): in the local Axiom Cloud sandbox the workload is
    // `localEngine` (`axiom serve`) and has no hand-off folder; its release
    // digest is the one an aws/gcp container workload gets (package context,
    // else the backend artifact pinned in the projects lock), so a backend
    // change is exactly one rollout there too.
    let plane_sandbox = super::infra_sandbox_axiom::exists(p.root(), env);
    for w in super::infra_axiom::axiom_workloads(plan) {
        let local = r.digests.remove(&w);
        if let (true, false, Some(d)) = (plane_sandbox, handed.contains_key(&w), local) {
            r.digests.insert(w, d);
        }
    }
    for (w, d) in handed {
        r.digests.insert(w, d);
    }
    for res in plan.resources.iter().filter(|x| x.kind == infra_model::ResourceKind::SqlDatabase) {
        if let Some(infra_model::value::TypedValue::String(alias)) = res.property("project") {
            if let Some(h) = locked(alias) {
                r.schemas.insert(res.id.clone(), sha_ref(&h));
            }
        }
    }
    for res in plan.resources.iter().filter(|x| x.kind == infra_model::ResourceKind::Site) {
        if !matches!(plan.provider(&res.provider).map(|x| x.kind), Some(ProviderKind::Aws | ProviderKind::Gcp)) {
            continue;
        }
        let Some(infra_model::value::TypedValue::String(alias)) = res.property("frontend") else { continue };
        let Some(reference) = p.infra.manifest.projects.get(alias) else { continue };
        let Ok(dir) = super::deploy_bundle::default_frontend_dir(&p.root().join(&reference.path)) else { continue };
        r.sites.insert(res.id.clone(), content_sha256(&dir)?);
    }
    // INT10-FIX (C10-25): an `axiomCloud` site's digest is its hand-off
    // bundle's manifest digest (written by the link step).
    for (site, sha) in super::infra_axiom::site_digests(p.root(), plan, env)? {
        r.sites.insert(site, sha);
    }
    Ok((!(r.digests.is_empty() && r.schemas.is_empty() && r.sites.is_empty())).then_some(r))
}

/// Whether `apply` links itself (ruling L10-LINK-1): an emulated
/// environment (link refuses live ones, AIN112) declaring workloads.
fn relinks(p: &Project, env: &str) -> bool {
    let plan = &p.infra().plan;
    !plan.workloads.is_empty() && plan.environments.iter().any(|e| e.name == env && e.mode == axiom_lib::infrastructure::Mode::Emulated)
}

/// The in-apply link (ruling L10-LINK-1): write the outputs the engine gives
/// (the plan being applied, rows before rollout) as `outputs.json`, pin the
/// sandbox secrets' current versions in it as after an apply, then link
/// every workload with it ([`infra_link::relink_environment`]) and hand the
/// launch values to the rollout. Runs on a blocking thread (the link builds
/// the backends).
fn relink_hook(p: &Project, env: &str, run: Option<&Running>) -> infra_engine::apply::RelinkHook {
    let root = p.infra().root.clone();
    let env = env.to_owned();
    let aws = run.map(|r| (r.record.endpoint(), r.record.region.clone(), r.deployer.clone()));
    let handle = tokio::runtime::Handle::current();
    std::sync::Arc::new(move |outputs: Outputs| -> infra_engine::apply::RelinkFuture {
        let (root, env, aws, handle) = (root.clone(), env.clone(), aws.clone(), handle.clone());
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                handle.block_on(async move {
                    let dir = infra_link::environment_dir(&root, &env, None);
                    let bytes = Document::to_canonical_bytes(&outputs).map_err(|e| format!("outputs: {e}"))?;
                    write_private(&dir.join("outputs.json"), &bytes).map_err(|f| f.message)?;
                    let p = Project::load(&root).map_err(|f| f.message)?;
                    if let Some((endpoint, region, deployer)) = &aws {
                        super::infra_seed::refresh_secret_versions(&p, &env, endpoint.clone(), region, deployer).await.map_err(|f| f.message)?;
                    }
                    super::infra_seed::refresh_gcp_secret_versions(&p, &env).await.map_err(|f| f.message)?;
                    let outputs = infra_link::read_outputs(&dir).map_err(|e| format!("{e:#}"))?.ok_or("outputs.json is missing")?;
                    let done = infra_link::relink_environment(&root, &env, &outputs).await.map_err(|e| format!("{e:#}"))?;
                    if !done.refused.is_empty() {
                        eprintln!("Link before rollout refused {}", done.refused.join("; "));
                    }
                    Ok(infra_engine::apply::Relinked { launch: done.launch })
                })
            })
            .await
            .map_err(|e| format!("link task: {e}"))?
        })
    })
}

/// Would `axiom infra link --env <env>` succeed now (every declared workload
/// links with the environment's current outputs)? Writes nothing.
async fn link_would_succeed(p: &Project, env: &str) -> bool {
    let Ok(Some(outputs)) = infra_link::read_outputs(&p.env_dir(env)) else { return false };
    matches!(infra_link::relink_environment_with(&p.infra().root, env, &outputs, false).await, Ok(d) if d.refused.is_empty())
}

/// The link after an apply (ruling L10-LINK-1), with the outputs it wrote.
async fn post_apply_relink(p: &Project, env: &str) -> anyhow::Result<infra_link::Relinked> {
    let Some(outputs) = infra_link::read_outputs(&p.env_dir(env))? else { return Ok(infra_link::Relinked::default()) };
    infra_link::relink_environment(&p.infra().root, env, &outputs).await
}

/// IF10 launch hand-off (CLI10-B): `release` with each container
/// workload's launch configuration ([`infra_link::launch_configurations`]),
/// when the environment's outputs give every value.
pub(super) async fn with_launch(p: &Project, env: &str, release: Option<Release>) -> std::result::Result<Option<Release>, Fail> {
    let (launch, concurrency) = infra_link::launch_and_concurrency(&p.infra, env).await.map_err(Fail::cli)?;
    if launch.is_empty() && concurrency.is_empty() {
        return Ok(release);
    }
    let mut r = release.unwrap_or_default();
    r.launch = launch;
    r.concurrency = concurrency;
    Ok(Some(r))
}

/// The registry digest of `image.<w>` when its row was built from `context`.
fn image_digest(state: Option<&State>, workload: &str, context: &str) -> Option<String> {
    let row = state?.row(&infra_engine::derived::image::image_id(workload))?;
    let ctx = row.properties.iter().find(|x| x.name == "contextSha256").map(|x| &x.value);
    if ctx != Some(&infra_model::value::TypedValue::String(context.to_owned())) {
        return None;
    }
    match row.attributes.iter().find(|a| a.name == "digest").map(|a| &a.value) {
        Some(infra_model::value::TypedValue::String(d)) if !d.is_empty() => Some(d.clone()),
        _ => None,
    }
}

/// `contentSha256` of a site (DC10-14): the SHA-256 (lowercase hex) of the
/// sorted manifest of the built output, one line `<sha256 of file>  <path>`
/// per regular file, paths relative with `/`. Symbolic links are refused:
/// the site must not publish what lies outside its folder.
pub fn content_sha256(dir: &Path) -> std::result::Result<String, Fail> {
    use sha2::Digest;
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) -> std::result::Result<(), Fail> {
        let io = |e: std::io::Error| Fail::new("AXINFRA_CLI", format!("read {}: {e}", dir.display()));
        for entry in std::fs::read_dir(dir).map_err(io)? {
            let entry = entry.map_err(io)?;
            let path = entry.path();
            let ty = entry.file_type().map_err(io)?;
            if ty.is_symlink() {
                return Err(Fail::new("AXINFRA_CLI", format!("{}: a site's built output may not contain symbolic links", path.display())));
            }
            if ty.is_dir() {
                walk(root, &path, out)?;
            } else if ty.is_file() {
                let bytes = std::fs::read(&path).map_err(io)?;
                let rel = path.strip_prefix(root).unwrap_or(&path).components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/");
                out.push((rel, hex::encode(sha2::Sha256::digest(&bytes))));
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    walk(dir, dir, &mut files)?;
    files.sort();
    let manifest: String = files.iter().map(|(path, sha)| format!("{sha}  {path}\n")).collect();
    Ok(hex::encode(sha2::Sha256::digest(manifest.as_bytes())))
}

/// The plan's reachability section (part 40 §2.6), after the resource
/// changes: one line per change-set `reachability[]` entry, then the
/// engine's reachability notes (edges unchanged, "Not reachable from
/// anywhere", required-not-managed edges). Empty without a network.
pub(super) fn reach_human(c: &ChangeSet, notes: &[String]) -> String {
    reach_section(&c.environment, c.reachability.as_deref(), notes)
}

fn reach_section(environment: &str, entries: Option<&[infra_model::change::Reachability]>, notes: &[String]) -> String {
    let mut s = String::new();
    if let Some(entries) = entries.filter(|e| !e.is_empty()) {
        s.push_str(&format!("Reachability changes for `{environment}`:\n"));
        for e in entries {
            s.push_str(&reach_line(e));
            s.push('\n');
        }
    }
    for n in notes.iter().filter(|n| n.starts_with("Reachability for ") || n.starts_with("Not reachable from anywhere") || n.contains("required, not managed")) {
        s.push_str(n);
        s.push('\n');
    }
    s
}

fn reach_endpoint(x: &infra_model::change::ReachEndpoint) -> String {
    let short = x.id.split_once('.').map(|(_, n)| n).unwrap_or(&x.id);
    match x.kind.as_str() {
        "internet" => "internet".to_owned(),
        "workload" => short.to_owned(),
        kind => format!("{short} ({kind})"),
    }
}

fn reach_line(e: &infra_model::change::Reachability) -> String {
    use infra_model::change::{AuthorityChangeKind, ReachLayer};
    let add = e.change == AuthorityChangeKind::Add;
    let ports: Vec<String> = e.ports.iter().map(|p| if p.from == p.to { p.from.to_string() } else { format!("{}-{}", p.from, p.to) }).collect();
    let mut line = format!(
        "  {} {:<36} {:<18}",
        if add { "+" } else { "-" },
        format!("{} -> {}", reach_endpoint(&e.from), reach_endpoint(&e.to)),
        format!("{}/{}", e.protocol, ports.join(","))
    );
    for l in &e.layers {
        match l.layer {
            ReachLayer::Network => {
                if let Some(n) = &l.native {
                    line.push_str(&format!(" {n}"));
                }
            }
            ReachLayer::Identity => {
                let what = l.native.as_deref().or(l.authority_ref.as_deref()).unwrap_or("?");
                line.push_str(&format!("  identity: {what} (see authority)"));
            }
        }
    }
    if e.risk == Some(RiskClass::Exposure) {
        line.push_str("  EXPOSURE");
        if add {
            line.push_str("  needs --allow-exposure");
        }
    }
    line.trim_end().to_owned()
}

/// `validation.<n>` records as zone-file lines.
fn record_lines(records: &[infra_model::Property]) -> Vec<String> {
    records
        .iter()
        .map(|p| match &p.value {
            infra_model::value::TypedValue::String(s) => s.clone(),
            other => format!("{}={other:?}", p.name),
        })
        .collect()
}

/// The package context archives of an environment: the `axiom server
/// package` output each `container` workload's image is built from, at
/// `.axiom/infrastructure/<env>/images/<workload>.tar.gz`. A context's hash
/// is the SHA-256 of the archive bytes (lowercase hex). With no `images`
/// folder there is no package step: image rows keep the context recorded in
/// state (`PlanRequest::images = None`, ENG9-IMG).
pub(super) struct PackageContexts {
    dir: PathBuf,
}

impl PackageContexts {
    pub(super) fn new(p: &Project, env: &str) -> Self {
        Self { dir: p.env_dir(env).join("images") }
    }

    #[cfg(test)]
    fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn archive(&self, workload: &str) -> PathBuf {
        let name = workload.strip_prefix("workload.").unwrap_or(workload);
        self.dir.join(format!("{name}.tar.gz"))
    }

    fn sha_hex(bytes: &[u8]) -> String {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(bytes))
    }

    /// The archive of `workload` when its hash is `sha256`.
    fn read(&self, workload: &str, sha256: &str) -> Option<Vec<u8>> {
        let bytes = std::fs::read(self.archive(workload)).ok()?;
        (Self::sha_hex(&bytes) == sha256).then_some(bytes)
    }

    /// The `PlanRequest::images` inputs: one per container workload with an
    /// archive; `None` without the folder.
    pub(super) fn inputs(&self, plan: &Plan) -> std::result::Result<Option<Vec<ImageInput>>, Fail> {
        if !self.dir.is_dir() {
            return Ok(None);
        }
        let mut out = Vec::new();
        for w in plan.workloads.iter().filter(|w| w.runtime == infra_model::enums::WorkloadRuntime::Container) {
            let path = self.archive(&w.id);
            match std::fs::read(&path) {
                Ok(bytes) => out.push(ImageInput { workload: w.id.clone(), context_sha256: Self::sha_hex(&bytes) }),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(Fail::new("AXINFRA_CLI", format!("read {}: {e}", path.display()))),
            }
        }
        Ok(Some(out))
    }
}

impl infra_aws::kinds::image::ContextSource for PackageContexts {
    fn context(&self, workload: &str, sha256: &str) -> Option<Vec<u8>> {
        self.read(workload, sha256)
    }
}

#[cfg(feature = "infra-gcp")]
impl infra_gcp::ImageContexts for PackageContexts {
    fn context(&self, workload: &str, context_sha256: &str) -> Option<Vec<u8>> {
        self.read(workload, context_sha256)
    }
}

/// The AWS driver's image build settings (REG-AWS): fallback A only outside
/// protected environments; contexts from the package folder.
fn aws_image_build(protected: bool, contexts: &Arc<PackageContexts>) -> infra_aws::kinds::image::ImageBuild {
    infra_aws::kinds::image::ImageBuild {
        allow_full_compile: !protected,
        contexts: Some(contexts.clone() as Arc<dyn infra_aws::kinds::image::ContextSource>),
        ..Default::default()
    }
}

/// The GCP driver's image build settings (REG-GCP).
#[cfg(feature = "infra-gcp")]
fn gcp_image_build(protected: bool, contexts: &Arc<PackageContexts>) -> infra_gcp::ImageBuild {
    infra_gcp::ImageBuild { allow_full_compile: !protected, contexts: Some(contexts.clone() as Arc<dyn infra_gcp::ImageContexts>), ..Default::default() }
}

/// The build path of `provider`'s image builds, from the driver settings
/// (`ImageBuild::path()` on AWS, `build_path()` on GCP).
fn build_path_for(provider: ProviderKind, protected: bool, contexts: &Arc<PackageContexts>) -> std::result::Result<Option<axiom_lib::backend::runtime_images::BuildPath>, Fail> {
    match provider {
        ProviderKind::Aws => aws_image_build(protected, contexts).path().map(Some).map_err(|e| Fail::new(e.provider_code, e.message)),
        #[cfg(feature = "infra-gcp")]
        ProviderKind::Gcp => gcp_image_build(protected, contexts).build_path().map(Some).map_err(|e| Fail::new(e.code, e.message)),
        #[cfg(not(feature = "infra-gcp"))]
        ProviderKind::Gcp => axiom_lib::backend::runtime_images::build_path(axiom_lib::backend::CONTAINER_RUNTIME_VERSION, "container-amd64", !protected)
            .map(Some)
            .map_err(|e| Fail::new(e.code, e.message)),
        _ => Ok(None),
    }
}

/// Fallback A (DC9-16/17): every image the change set builds (created or
/// replaced `image.*` rows) on a provider with no published
/// `axiom-server-host` base gets the long-build warning; in a protected
/// environment the build is refused with `AXINFRA_BUILD_UNAVAILABLE` before
/// anything is applied.
pub(super) fn image_warnings(p: &Project, env: &str, change: &ChangeSet) -> std::result::Result<Vec<String>, Fail> {
    use infra_model::change::ActionKind;
    let builds: Vec<&str> = change
        .actions
        .iter()
        .filter(|a| a.resource.starts_with(infra_engine::derived::image::IMAGE_PREFIX) && matches!(a.action, ActionKind::Create | ActionKind::Replace))
        .map(|a| a.resource.as_str())
        .collect();
    if builds.is_empty() {
        return Ok(Vec::new());
    }
    let plan = p.plan();
    let protected = plan.environments.iter().find(|e| e.name == env).is_some_and(|e| e.protected);
    let providers: BTreeSet<ProviderKind> = plan
        .resources
        .iter()
        .filter(|r| r.kind == infra_model::ResourceKind::Registry)
        .filter_map(|r| plan.provider(&r.provider).map(|x| x.kind))
        .collect();
    image_warnings_for(&builds, &providers, protected, &Arc::new(PackageContexts::new(p, env)))
}

fn image_warnings_for(
    builds: &[&str],
    providers: &BTreeSet<ProviderKind>,
    protected: bool,
    contexts: &Arc<PackageContexts>,
) -> std::result::Result<Vec<String>, Fail> {
    use axiom_lib::backend::runtime_images::BuildPath;
    let mut out = Vec::new();
    for provider in providers {
        match build_path_for(*provider, protected, contexts) {
            Ok(Some(BuildPath::FullCompile { warning, .. })) => out.push(format!("{} ({provider}): {warning}", builds.join(", "))),
            Ok(_) => {}
            Err(f) => return Err(Fail::new(f.code, format!("{}: {}", builds.join(", "), f.message))),
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// drift, outputs, status

async fn cmd_drift(p: &Project, env: &str) -> Res {
    let (target, _run) = target(p, env).await?;
    let cx = EnvContext::new(p.plan(), env, None)?;
    let store = p.store()?;
    let Some(state) = store.read(&cx.env_key)? else {
        return Ok(Done::ok(json!({"environment": env, "entries": [], "rows": 0, "note": "no state yet"}), format!("No state for `{env}`; nothing to compare")));
    };
    // Derived rows (schedules, delivery record stores) are compared like
    // declared ones.
    let derived = p.link_inputs(env).await?.derived;
    // IF9: the derived network rows and wiring (ENG9-NET), and the image
    // rows kept from state, exactly as plan and apply build the context.
    let cx = cx.with_networks(&target)?.with_derived(derived.as_deref(), &state)?.with_images(&target, None, &state)?;
    let report = drift(&cx, &state, &target, 1).await?;
    let entries: Vec<Value> = report
        .entries
        .iter()
        .map(|e| {
            let mut j = json!({"resource": e.resource, "action": e.action.as_str(), "finding": format!("{:?}", e.finding)});
            if let DriftFinding::MembersChanged { members, .. } = &e.finding {
                j["members"] = json!(members);
            }
            j
        })
        .collect();
    let human = if report.entries.is_empty() {
        format!("No drift in `{env}` ({} rows read)", state.resources.len())
    } else {
        report.entries.iter().map(|e| format!("  {} {} → {}", e.resource, finding_text(&e.finding), e.action.as_str())).collect::<Vec<_>>().join("\n")
    };
    let code = match report.exit_code {
        0 => exit::OK,
        2 => exit::DRIFT,
        3 => exit::INTERRUPTED,
        _ => exit::ERROR,
    };
    Ok(Done {
        exit: code,
        json: json!({"environment": env, "entries": entries, "rows": state.resources.len(),
                     "error": report.error().map(|e| json!({"code": e.code, "message": e.message}))}),
        human,
    })
}

/// One drift finding in words, for the human output.
fn finding_text(f: &DriftFinding) -> String {
    match f {
        DriftFinding::Changed { changed } => format!("changed ({})", changed.join(", ")),
        DriftFinding::MembersChanged { changed, members } if changed.is_empty() => format!("members changed ({})", members.join(", ")),
        DriftFinding::MembersChanged { changed, members } => {
            format!("changed ({}); members changed ({})", changed.join(", "), members.join(", "))
        }
        DriftFinding::Missing => "missing".into(),
        DriftFinding::Unowned => "no longer owned by this project".into(),
        DriftFinding::Interrupted { status } => format!("interrupted ({status:?})"),
        DriftFinding::Failed => "the last apply failed".into(),
        DriftFinding::ReadOnlyChanged { changed } => format!("Terraform-owned, differs ({})", changed.join(", ")),
        DriftFinding::ReadOnlyMissing => "Terraform-owned, not found".into(),
    }
}

fn cmd_outputs(p: &Project, env: &str) -> Res {
    p.emulated(env)?;
    let dir = p.env_dir(env);
    let Some(outputs) = infra_link::read_outputs(&dir).map_err(Fail::cli)? else {
        return Err(Fail::new("AXINFRA_OUTPUTS_MISSING", format!("`{env}` has no outputs yet; run `axiom infra apply --env {env}`")));
    };
    let doc = serde_json::to_value(&outputs).unwrap_or(Value::Null);
    let mut human = format!("Outputs of `{env}` (state serial {}):\n", outputs.state.serial.0);
    for o in &outputs.outputs {
        human.push_str(&format!("  {} = {}\n", o.name, scalar(&o.value)));
    }
    if !outputs.attributes.is_empty() {
        human.push_str("Attributes:\n");
        for a in &outputs.attributes {
            human.push_str(&format!("  {}.{} = {}\n", a.resource, a.attribute, scalar(&a.value)));
        }
    }
    Ok(Done::ok(json!({"environment": env, "path": dir.join("outputs.json"), "outputs": doc}), human))
}

fn scalar(v: &infra_model::value::TypedValue) -> String {
    use infra_model::value::TypedValue;
    match v {
        TypedValue::String(s) => s.clone(),
        TypedValue::Bool(b) => b.to_string(),
        TypedValue::Int(i) => i.to_string(),
        other => format!("{other:?}"),
    }
}

/// `status`: per environment, its mode, the local state, whether the plan
/// changed since the last apply, the sandbox and the outputs file. Reads no
/// credentials and calls no cloud.
async fn cmd_status(p: &Project, named: Option<&str>) -> Res {
    let plan_doc = p.plan();
    let names: Vec<String> = match named {
        Some(_) => vec![p.environment(named)?],
        None => plan_doc.environments.iter().map(|e| e.name.clone()).collect(),
    };
    let plan_sha = Document::sha256(plan_doc)?;
    // Read-only: no state folder is created for a project never applied.
    let store = if p.root().join(".axiom/infrastructure/state").is_dir() { Some(p.store()?) } else { None };
    let mut rows = Vec::new();
    let mut human = format!("{} (plan {}):\n", plan_doc.namespace, &plan_sha.to_hex()[..12]);
    for name in &names {
        let e = plan_doc.environment(name).ok_or_else(|| Fail::new("AIN310", format!("environment `{name}` is not declared")))?;
        let mode = if e.mode == PlanMode::Emulated { "emulated" } else { "live" };
        if e.mode != PlanMode::Emulated {
            rows.push(json!({"environment": name, "mode": mode, "state": Value::Null}));
            human.push_str(&format!("  {name:<12} live      (planned and applied in a later release)\n"));
            continue;
        }
        let cx = EnvContext::new(plan_doc, name, None)?;
        let state = match &store {
            Some(store) => store.read(&cx.env_key)?,
            None => None,
        };
        let mut counts: BTreeMap<&'static str, u64> = BTreeMap::new();
        if let Some(s) = &state {
            for r in &s.resources {
                *counts.entry(r.status.as_str()).or_default() += 1;
            }
        }
        let interrupted = state.as_ref().is_some_and(|s| s.resources.iter().any(|r| r.status.is_intermediate()));
        let applied = state.as_ref().and_then(|s| s.last_plan_sha256);
        let current = applied == Some(plan_sha);
        let sup = p.supervisor(name);
        let sandbox: Vec<Value> = sup
            .status(&super::infra_sandbox::aws_engine()?)
            .await
            .map(|st| {
                st.iter()
                    .map(|(r, l)| json!({"engine": r.id, "liveness": format!("{l:?}"), "running": *l == Liveness::Running, "endpoint": r.endpoint, "pid": r.pid}))
                    .collect()
            })
            .unwrap_or_default();
        let outputs = p.env_dir(name).join("outputs.json");
        rows.push(json!({
            "environment": name,
            "mode": mode,
            "state": state.as_ref().map(|s| json!({"serial": s.serial.0.to_string(), "rows": s.resources.len(), "byStatus": counts,
                                                    "lastPlanSha256": s.last_plan_sha256.map(|d| d.to_hex()),
                                                    "lastChangeSha256": s.last_change_sha256.map(|d| d.to_hex())})),
            "planApplied": current,
            "interrupted": interrupted,
            "sandbox": sandbox,
            "outputs": outputs.is_file().then_some(outputs),
        }));
        let state_text = match &state {
            None => "no state".to_owned(),
            Some(s) => format!(
                "serial {}, {} row(s){}",
                s.serial.0,
                s.resources.len(),
                if counts.is_empty() { String::new() } else { format!(" ({})", counts.iter().map(|(k, v)| format!("{v} {k}")).collect::<Vec<_>>().join(", ")) }
            ),
        };
        let plan_text = if state.is_none() {
            ""
        } else if interrupted {
            "; an apply was interrupted"
        } else if current {
            "; up to date with the plan"
        } else {
            "; the plan changed since the last apply"
        };
        let sandbox_text = if sandbox.iter().any(|s| s["running"] == json!(true)) { "sandbox running" } else { "sandbox not running" };
        human.push_str(&format!("  {name:<12} emulated  {state_text}{plan_text}; {sandbox_text}\n"));
    }
    Ok(Done::ok(json!({"namespace": plan_doc.namespace, "planSha256": plan_sha.to_hex(), "environments": rows}), human))
}

// ---------------------------------------------------------------------------
// Reference-mode sandbox: Terraform fidelity entries

/// The Terraform part of the sandbox fidelity report (reference mode): each
/// promoted row whose Terraform resource has arguments the mapping does not
/// carry over is `terraformCarried` (the promoted id, the carried argument
/// paths); every managed Terraform resource that is not promoted is
/// `terraformUnpromoted` (not emulated). Computed from the compiler's
/// Terraform report, so it matches `axiom infra import report`.
pub(super) fn terraform_fidelity(roots: &[acore::infrastructure::terraform::RootRead], plan: &Plan) -> Vec<TerraformFidelity> {
    if roots.is_empty() {
        return Vec::new();
    }
    let report = acore::infrastructure::terraform::report(roots);
    let mut out: BTreeMap<(String, &'static str), TerraformFidelity> = BTreeMap::new();
    let rows: Vec<&axiom_terraform::report::ResourceRow> = report.roots.iter().flat_map(|r| r.resources.iter()).collect();
    for r in &plan.resources {
        let infra_model::plan::Origin::Terraform { address } = &r.origin else { continue };
        let config = strip_instance_keys(address);
        let Some(row) = rows.iter().find(|x| strip_instance_keys(&x.address) == config) else { continue };
        let mut arguments: Vec<String> = row.carried.iter().filter(|p| !p.is_empty()).map(|p| p.join(".")).collect();
        arguments.sort();
        arguments.dedup();
        if arguments.is_empty() {
            continue;
        }
        out.insert(
            (address.clone(), "carried"),
            TerraformFidelity {
                address: address.clone(),
                resource: Some(r.id.clone()),
                class: FidelityClass::Substituted,
                reason: TerraformFidelityReason::TerraformCarried,
                arguments,
            },
        );
    }
    for row in rows.iter().filter(|x| x.result != "promoted") {
        out.entry((row.address.clone(), "unpromoted")).or_insert_with(|| TerraformFidelity {
            address: row.address.clone(),
            resource: None,
            class: FidelityClass::Unsupported,
            reason: TerraformFidelityReason::TerraformUnpromoted,
            arguments: vec![],
        });
    }
    out.into_values().collect()
}

/// `module.a["x"].aws_s3_bucket.b[0]` → `module.a.aws_s3_bucket.b`: the
/// configuration address a report row is keyed by.
fn strip_instance_keys(address: &str) -> String {
    let mut out = String::with_capacity(address.len());
    let (mut depth, mut quoted, mut escaped) = (0usize, false, false);
    for c in address.chars() {
        if depth > 0 {
            match c {
                _ if escaped => escaped = false,
                '\\' if quoted => escaped = true,
                '"' => quoted = !quoted,
                '[' if !quoted => depth += 1,
                ']' if !quoted => depth -= 1,
                _ => {}
            }
        } else if c == '[' {
            depth = 1;
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plan text golden (IF9 CLI9): the reachability section of the
    /// shop-net staging change set (the engine's C9-8 fixture, copied).
    #[test]
    fn plan_text_reachability_golden() {
        let entries: Vec<infra_model::change::Reachability> =
            serde_json::from_str(include_str!("../../tests/fixtures/infra_plan/shop-net-staging.reachability.json")).unwrap();
        let notes = vec![
            "Reachability for staging: 0 edge(s) unchanged, 4 change(s)".to_owned(),
            "Not reachable from anywhere: sqlDatabase.main (no public address)".to_owned(),
            "an unrelated note".to_owned(),
        ];
        let got = reach_section("staging", Some(&entries), &notes);
        assert_eq!(got, include_str!("../../tests/fixtures/infra_plan/shop-net-staging.plan.txt"));
        // No network, no section (plans of existing environments keep their text).
        assert_eq!(reach_section("staging", None, &[]), "");
        assert_eq!(reach_section("staging", Some(&[]), &["an unrelated note".to_owned()]), "");
    }

    /// C9-18 (CLI part): with no published `axiom-server-host` base, an image
    /// build takes fallback A with the long-build warning; a protected
    /// environment refuses it with `AXINFRA_BUILD_UNAVAILABLE`.
    #[test]
    fn image_builds_warn_on_fallback_a_and_protected_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let contexts = Arc::new(PackageContexts::at(dir.path().join("images")));
        let providers: BTreeSet<ProviderKind> = [ProviderKind::Aws, ProviderKind::Gcp].into_iter().collect();
        let warnings = image_warnings_for(&["image.api"], &providers, false, &contexts).unwrap();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].starts_with("image.api (aws): "), "{warnings:?}");
        assert!(warnings[1].starts_with("image.api (gcp): "), "{warnings:?}");
        for w in &warnings {
            assert!(w.to_lowercase().contains("compile"), "the warning names the long build: {w}");
        }
        let refused = image_warnings_for(&["image.api"], &providers, true, &contexts).unwrap_err();
        assert_eq!(refused.code, "AXINFRA_BUILD_UNAVAILABLE");
        assert!(refused.message.starts_with("image.api: "), "{}", refused.message);
        // The driver settings carry the same rule.
        assert!(!aws_image_build(true, &contexts).allow_full_compile);
        assert!(aws_image_build(false, &contexts).allow_full_compile);
        assert!(aws_image_build(false, &contexts).contexts.is_some());
    }

    /// The package contexts folder: hashes are the archive's SHA-256; a
    /// context is handed to a driver only for the hash it asks for.
    #[test]
    fn package_contexts_hash_and_serve_archives() {
        use infra_aws::kinds::image::ContextSource;
        let dir = tempfile::tempdir().unwrap();
        let src = "project(id: \"fixture.img\", version: \"0.1.0\")\nprovider cloud(kind: ProviderKind.aws, default: true)\nenvironment sandbox(mode: EnvironmentMode.emulated)\n";
        project(dir.path(), src);
        let p = Project::load(dir.path()).unwrap_or_else(|f| panic!("{}: {}", f.code, f.message));
        let ctx = PackageContexts::new(&p, "sandbox");
        assert_eq!(ctx.inputs(p.plan()).ok().flatten(), None, "no images folder: no package step");
        std::fs::create_dir_all(&ctx.dir).unwrap();
        assert_eq!(ctx.inputs(p.plan()).ok().flatten(), Some(vec![]));
        std::fs::write(ctx.dir.join("api.tar.gz"), b"context bytes").unwrap();
        let sha = PackageContexts::sha_hex(b"context bytes");
        assert_eq!(ctx.context("workload.api", &sha).as_deref(), Some(&b"context bytes"[..]));
        assert_eq!(ctx.context("workload.api", &"0".repeat(64)), None, "another hash is not served");
        assert_eq!(ctx.context("workload.web", &sha), None);
    }

    /// C9-19 (CLI part): the drivers the CLI binds refuse an emulated call to
    /// a non-loopback endpoint for every service IF9 adds, before any request.
    #[test]
    fn emulated_bindings_never_leave_loopback() {
        use infra_model::driver::Ctx;
        use infra_model::identity::Ownership;
        let ctx = |provider: ProviderKind, endpoint: Option<&str>| Ctx {
            provider,
            mode: PlanMode::Emulated,
            account: "000000000000".into(),
            region: "us-east-1".into(),
            endpoint: endpoint.map(str::to_owned),
            ownership: Ownership { project: "p".into(), environment: "sandbox".into(), logical_id: "network.$managed".into(), instance_id: "i".into() },
            deadline_ms: 1_000,
        };
        let contexts = Arc::new(PackageContexts::at(std::path::PathBuf::from("/nonexistent")));
        let key = AccessKey { access_key_id: "AKIDEXAMPLE".into(), secret_access_key: "secret".into() };
        let aws = infra_aws::AwsDriver::new(aws_identity(&key).unwrap(), infra_aws::AwsDriverConfig::default()).with_image_build(aws_image_build(false, &contexts));
        for bad in [None, Some("http://10.0.0.5:4566"), Some("https://ec2.us-east-1.amazonaws.com"), Some("http://user@127.0.0.1:4566")] {
            let err = aws.api(&ctx(ProviderKind::Aws, bad)).err().expect("refused");
            assert_eq!(err.category, infra_model::driver::ErrorCategory::Validation, "{bad:?}");
            assert!(err.provider_code.starts_with("EmulatedEndpoint"), "{bad:?}: {}", err.provider_code);
        }
        assert!(aws.api(&ctx(ProviderKind::Aws, Some("http://127.0.0.1:4566"))).is_ok());
        #[cfg(feature = "infra-gcp")]
        {
            use infra_signers::google::{scopes, GoogleIdentity, GoogleSigner};
            let mut config = infra_gcp::GcpConfig::new(GoogleSigner::new(GoogleIdentity::emulator(), [scopes::CLOUD_PLATFORM]));
            config.image_build = gcp_image_build(false, &contexts);
            let gcp = infra_gcp::GcpDriver::new(config).unwrap();
            for bad in [None, Some("http://192.168.1.20:4588"), Some("https://compute.googleapis.com")] {
                let Err(err) = gcp.endpoints(&ctx(ProviderKind::Gcp, bad)) else { panic!("{bad:?}: refused") };
                assert!(err.provider_code.starts_with("EmulatedEndpoint"), "{bad:?}: {}", err.provider_code);
            }
            let ok = gcp.endpoints(&ctx(ProviderKind::Gcp, Some("http://127.0.0.1:4588"))).unwrap();
            for s in [infra_gcp::Service::Compute, infra_gcp::Service::Dns, infra_gcp::Service::CertificateManager, infra_gcp::Service::ArtifactRegistry, infra_gcp::Service::CloudBuild, infra_gcp::Service::ServiceNetworking] {
                assert_eq!(ok.base(s), "http://127.0.0.1:4588", "{s:?} stays on the emulator");
            }
        }
    }

    const TF_SOURCE: &str = "amends \"axiom-terraform:tf\"\nproject(id: \"fixture.tsbx\", version: \"0.1.0\")\n\
        provider cloud(kind: ProviderKind.aws, default: true)\nterraform(evidence: TerraformEvidence.source)\n\
        bucket uploads(from: Terraform.aws_s3_bucket.uploads)\nbucket archive(from: Terraform.aws_s3_bucket.counted[0])\n\
        environment sandbox(mode: EnvironmentMode.emulated)\n";
    const TF_ROOT: &str = "resource \"aws_s3_bucket\" \"uploads\" {\n  bucket        = \"acme-shop-uploads\"\n  force_destroy = true\n  tags = { team = \"shop\" }\n}\n\
        resource \"aws_s3_bucket\" \"counted\" {\n  count  = 2\n  bucket = \"acme-archive-${count.index}\"\n}\n\
        resource \"aws_sqs_queue\" \"jobs\" {\n  name = \"jobs\"\n}\n";

    /// Reference mode: carried arguments of promoted rows and every resource
    /// not promoted, from the compiler's Terraform report.
    #[test]
    fn terraform_fidelity_lists_carried_and_unpromoted() {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path(), TF_SOURCE);
        std::fs::create_dir_all(dir.path().join("tf")).unwrap();
        std::fs::write(dir.path().join("tf/main.tf"), TF_ROOT).unwrap();
        let p = Project::load(dir.path()).unwrap_or_else(|f| panic!("{}: {}", f.code, f.message));
        let t = &p.infra.terraform_fidelity;
        let got: Vec<(&str, &str, Option<&str>, Vec<&str>)> = t
            .iter()
            .map(|x| (x.address.as_str(), x.reason.as_str(), x.resource.as_deref(), x.arguments.iter().map(String::as_str).collect()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("aws_s3_bucket.uploads", "terraformCarried", Some("bucket.uploads"), vec!["force_destroy", "tags"]),
                ("aws_sqs_queue.jobs", "terraformUnpromoted", None, vec![]),
            ],
            "{t:?}"
        );
        infra_model::fidelity::validate_terraform_fidelity(t).unwrap();
        // The promoted rows are origin.terraform rows of the plan.
        let origin = |id: &str| p.plan().resources.iter().find(|r| r.id == id).map(|r| r.origin.clone());
        assert!(matches!(origin("bucket.archive"), Some(infra_model::plan::Origin::Terraform { address }) if address == "aws_s3_bucket.counted[0]"));
        // A project without Terraform has none.
        let plain = tempfile::tempdir().unwrap();
        project(plain.path(), SOURCE);
        assert!(Project::load(plain.path()).unwrap_or_else(|f| panic!("{}", f.message)).infra.terraform_fidelity.is_empty());
    }

    #[test]
    fn instance_keys_are_stripped() {
        assert_eq!(strip_instance_keys("aws_s3_bucket.b[0]"), "aws_s3_bucket.b");
        assert_eq!(strip_instance_keys("module.a[\"x]y\"].aws_s3_bucket.b"), "module.a.aws_s3_bucket.b");
        assert_eq!(strip_instance_keys("module.a.t.n"), "module.a.t.n");
    }

    #[test]
    fn allow_flags_map_to_risk_classes() {
        let f = AllowFlags { allow_destroy: true, allow_data_loss: true, ..Default::default() };
        let a = f.allowed();
        assert!(a.contains(&RiskClass::Destroy) && a.contains(&RiskClass::DataLoss));
        assert_eq!(a.len(), 2);
        assert!(AllowFlags::default().allowed().is_empty());
    }

    #[test]
    fn codes_are_split_from_messages() {
        assert_eq!(split_code("AIN112: `production` is live"), ("AIN112".into(), "`production` is live".into()));
        assert_eq!(split_code("AXINFRA_SANDBOX_CLASS: x"), ("AXINFRA_SANDBOX_CLASS".into(), "x".into()));
        assert_eq!(split_code("Read /x: no such file"), ("AXINFRA_CLI".into(), "Read /x: no such file".into()));
    }

    #[test]
    fn interrupted_failures_exit_3() {
        assert_eq!(Fail::new(infra_engine::codes::DRIFT_INTERRUPTED, "x").exit, exit::INTERRUPTED);
        assert_eq!(Fail::new("AXINFRA_X", "x").exit, exit::ERROR);
    }

    fn project(dir: &Path, source: &str) {
        std::fs::write(dir.join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
        std::fs::write(dir.join("main.acore"), source).unwrap();
    }

    const SOURCE: &str = "project(id: \"fixture.engine\", version: \"0.1.0\")\n\
        provider cloud(kind: ProviderKind.aws, default: true)\n\
        parameter account(type: String)\n\
        bucket files()\n\
        environment dev(mode: EnvironmentMode.emulated)\n\
        environment production(mode: EnvironmentMode.live) {\n  parameter account(value: \"123456789012\")\n  provider cloud(region: \"eu-west-1\", account: Parameters.account)\n}\n";

    #[tokio::test]
    async fn live_environments_are_refused_before_any_sandbox_or_credential() {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path(), SOURCE);
        for command in [
            EngineCommand::Plan { env: Some("production"), out: None, refresh: false },
            EngineCommand::Apply { env: Some("production"), plan: None, allow: AllowFlags::default(), wait: false },
            EngineCommand::Drift { env: Some("production") },
            EngineCommand::Destroy { env: Some("production"), allow: AllowFlags::default() },
            EngineCommand::Outputs { env: Some("production") },
        ] {
            let name = command.name();
            let fail = dispatch(dir.path(), command).await.err().unwrap_or_else(|| panic!("{name} must fail"));
            assert_eq!(fail.code, "AIN112", "{name}: {}", fail.message);
            assert_eq!(fail.exit, exit::ERROR);
        }
        assert!(!dir.path().join(".axiom/infrastructure").exists(), "a refusal writes nothing");
    }

    #[tokio::test]
    async fn plan_without_a_sandbox_names_the_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path(), SOURCE);
        let fail = dispatch(dir.path(), EngineCommand::Plan { env: None, out: None, refresh: false }).await.err().expect("no sandbox");
        assert_eq!(fail.code, "AXINFRA_SANDBOX_NOT_READY", "{}", fail.message);
    }

    #[tokio::test]
    async fn status_reports_every_environment_without_a_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path(), SOURCE);
        let done = dispatch(dir.path(), EngineCommand::Status { env: None }).await.unwrap_or_else(|f| panic!("{}", f.message));
        let envs = done.json["environments"].as_array().unwrap();
        assert_eq!(envs.len(), 2);
        assert_eq!(envs[0]["environment"], "dev");
        assert_eq!(envs[0]["state"], Value::Null);
        assert_eq!(envs[1]["mode"], "live");
        assert!(!dir.path().join(".axiom/infrastructure/state").exists(), "status creates no state folder");
    }

    const AWS_DB: &str = "project(id: \"fixture.db\", version: \"0.1.0\")\nprovider cloud(kind: ProviderKind.aws, default: true)\n\
         sqlDatabase main(project: \"database\", engine: SqlEngine.postgres17, removal: RemovalPolicy.destroy)\n\
         environment dev(mode: EnvironmentMode.emulated)\n";
    const LOCAL_DB: &str = "project(id: \"fixture.localdb\", version: \"0.1.0\")\nprovider dev(kind: ProviderKind.local, default: true)\n\
         sqlDatabase main(project: \"database\", engine: SqlEngine.postgres17)\nenvironment sandbox(mode: EnvironmentMode.emulated)\n";

    #[tokio::test]
    async fn sql_databases_plan_on_the_local_engine_without_a_sandbox() {
        for source in [AWS_DB, LOCAL_DB] {
            let dir = tempfile::tempdir().unwrap();
            db_project(dir.path(), source);
            let done = dispatch(dir.path(), EngineCommand::Plan { env: None, out: None, refresh: false })
                .await
                .unwrap_or_else(|f| panic!("{}: {}", f.code, f.message));
            let actions = done.json["actions"].as_array().unwrap();
            assert_eq!(actions.len(), 1, "{}", done.json);
            assert_eq!(actions[0]["resource"], "sqlDatabase.main");
            assert_eq!(actions[0]["action"], "create");
            assert!(!dir.path().join(".axiom/infrastructure/local-engine").exists(), "plan starts no database");
        }
    }

    /// A project whose `sqlDatabase(project: "database")` alias is declared.
    fn db_project(dir: &Path, source: &str) {
        project(dir, source);
        std::fs::write(
            dir.join("AxiomDeps.toml"),
            "type = \"infrastructure\"\ntargets = [\"server\"]\n\n[projects.database]\npath = \"database\"\nkind = \"database\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("database")).unwrap();
    }

    fn fail(f: Fail) -> Done {
        panic!("{}: {}", f.code, f.message)
    }

    /// PostgreSQL processes serving a data folder under `root`.
    fn servers_under(root: &Path) -> Vec<String> {
        let out = std::process::Command::new("ps").args(["-axo", "pid=,command="]).output().unwrap();
        let root = root.canonicalize().unwrap_or(root.to_path_buf());
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.contains("postgres") && l.contains(root.to_str().unwrap()))
            .map(str::to_owned)
            .collect()
    }

    /// Create, probe, drift, destroy through the engine, on `local` and on
    /// emulated `aws`; no PostgreSQL process is left. Skipped where
    /// PostgreSQL 17 is not installed.
    #[tokio::test]
    async fn sql_databases_round_trip_on_the_local_engine() {
        if infra_local::LocalDriver::tools_available(17).is_none() {
            eprintln!("skipped: PostgreSQL 17 is not installed");
            return;
        }
        for (source, env, retained) in [(LOCAL_DB, "sandbox", true), (AWS_DB, "dev", false)] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            db_project(&root, source);
            let done = dispatch(&root, EngineCommand::Apply { env: Some(env), plan: None, allow: AllowFlags::default(), wait: false }).await.unwrap_or_else(fail);
            assert_eq!(done.json["complete"], true, "{}", done.json);
            assert_eq!(done.json["probes"][0]["probe"], "passed", "{}", done.json);
            assert_eq!(servers_under(&root).len(), 1, "one postmaster: {:?}", servers_under(&root));
            let outputs = std::fs::read_to_string(root.join(format!(".axiom/infrastructure/{env}/outputs.json"))).unwrap();
            assert!(outputs.contains("databaseName") && outputs.contains("127.0.0.1"), "{outputs}");
            let drift = dispatch(&root, EngineCommand::Drift { env: Some(env) }).await.unwrap_or_else(fail);
            assert_eq!(drift.exit, exit::OK, "{}", drift.json);
            let again = dispatch(&root, EngineCommand::Plan { env: Some(env), out: None, refresh: false }).await.unwrap_or_else(fail);
            assert_eq!(again.json["actions"].as_array().map(|a| a.iter().filter(|x| x["action"] != "noop").count()), Some(0), "{}", again.json);
            let gone = dispatch(&root, EngineCommand::Destroy { env: Some(env), allow: AllowFlags::default() }).await.unwrap_or_else(fail);
            assert_eq!(gone.json["complete"], true, "{}", gone.json);
            assert!(servers_under(&root).is_empty(), "no postmaster after destroy: {:?}", servers_under(&root));
            let kept = root.join(".axiom/infrastructure/local-engine/sqlDatabase");
            let left = std::fs::read_dir(&kept).map(|d| d.count()).unwrap_or(0);
            if retained {
                assert_eq!(gone.json["localStopped"].as_array().map(Vec::len), Some(1), "{}", gone.json);
                assert_eq!(left, 1, "retained data stays");
            } else {
                assert_eq!(left, 0, "removal destroy removes the data folder");
            }
        }
    }
}
