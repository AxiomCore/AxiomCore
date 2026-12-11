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
    Apply { env: Option<&'a str>, plan: Option<&'a Path>, allow: AllowFlags },
    Drift { env: Option<&'a str> },
    Destroy { env: Option<&'a str>, allow: AllowFlags },
    Outputs { env: Option<&'a str> },
    Status { env: Option<&'a str> },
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
        EngineCommand::Apply { env, plan, allow } => {
            let env = project.environment(env)?;
            cmd_apply(&project, &env, plan, &allow, false).await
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
    let penv = p.emulated(env)?;
    let plan = p.plan();
    check_classes(plan)?;
    let mut t = Target { deadline_ms: DEADLINE_MS, ..Default::default() };
    let mut run = None;
    let local = Arc::new(infra_local::LocalDriver::new(p.root()));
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
                let driver = Arc::new(infra_aws::AwsDriver::new(identity, config));
                let driver = Arc::new(infra_local::Routed::new(driver, local.clone()));
                let b = ProviderBinding::from_plan(plan, penv, &prov.id, driver, Some(r.record.endpoint.clone()), &r.record.region, &r.record.account_id)?;
                t.providers.insert(prov.id.clone(), b);
            }
            ProviderKind::Gcp if infra_local::provider_is_local_only(plan, &prov.id) => {
                let b = ProviderBinding::from_plan(plan, penv, &prov.id, local.clone(), None, DEFAULT_EMULATED_GCP_REGION, DEFAULT_EMULATED_GCP_PROJECT)?;
                t.providers.insert(prov.id.clone(), b);
            }
            ProviderKind::Gcp => {
                let mut b = gcp_binding(plan, penv, &prov.id)?;
                b.driver = Arc::new(infra_local::Routed::new(b.driver, local.clone()));
                t.providers.insert(prov.id.clone(), b);
            }
            other => {
                return Err(Fail::new("AXINFRA_PROVIDER_UNBOUND", format!("provider `{}` ({other}) has no driver in this build", prov.id)));
            }
        }
    }
    Ok((t, run))
}

/// The gateway credentials of a hosted sandbox's current revision, fetched from the control
/// plane for one command and never stored (HS-10): the AWS key pair and the GCP bearer token.
pub(super) struct HostedCredentials<'a> {
    pub aws: &'a AccessKey,
    /// The bearer token and its expiry (RFC 3339), as `POST …/sandbox/credentials` answers.
    pub gcp: Option<(&'a str, &'a str)>,
}

/// IF15 (HS-9, HS-10): the engine target of an environment's **hosted** sandbox. The hosted
/// endpoint must be in the hosted endpoint class (`https://<instance>.<SANDBOX_DOMAIN>`, or the
/// test domain in a test build). AWS providers sign with the gateway key of the current
/// revision; GCP providers send the gateway's bearer token (`aud` = the instance, at most 1 h),
/// held in memory by the signer and never refreshed. The gateway re-signs toward its engines,
/// so no engine key reaches this process. Local-engine resources are refused: the hosted
/// instance does not serve them.
pub(super) fn hosted_target(p: &Project, env: &str, endpoint: &str, region: &str, creds: &HostedCredentials<'_>) -> std::result::Result<Target, Fail> {
    let penv = p.emulated(env)?;
    let plan = p.plan();
    let authority = match infra_model::driver::emulated_endpoint_class(Some(endpoint)) {
        Ok(infra_model::driver::EmulatedEndpoint::Hosted { authority, .. }) => authority,
        Ok(infra_model::driver::EmulatedEndpoint::Loopback(_)) | Err(_) => {
            return Err(Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("`{endpoint}` is not a hosted sandbox endpoint")));
        }
    };
    let mut t = Target { deadline_ms: DEADLINE_MS, ..Default::default() };
    for prov in &plan.providers {
        if !plan.resources.iter().any(|r| r.provider == prov.id) {
            continue;
        }
        match prov.kind {
            ProviderKind::Aws if !infra_local::provider_is_local_only(plan, &prov.id) => {
                let identity = aws_identity(creds.aws)?;
                let config = infra_aws::AwsDriverConfig { key_deletion_window_days: 7, secret_recovery_window_days: 7, ..Default::default() };
                let driver = Arc::new(infra_aws::AwsDriver::new(identity, config));
                let b = ProviderBinding::from_plan(plan, penv, &prov.id, driver, Some(endpoint.to_owned()), region, "000000000000")?;
                t.providers.insert(prov.id.clone(), b);
            }
            ProviderKind::Gcp if !infra_local::provider_is_local_only(plan, &prov.id) => {
                let (token, expires_at) = creds.gcp.ok_or_else(|| {
                    Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("provider `{}` (gcp) needs the hosted sandbox's GCP token", prov.id))
                })?;
                let b = hosted_gcp_binding(plan, penv, &prov.id, endpoint, &authority, token, expires_at)?;
                t.providers.insert(prov.id.clone(), b);
            }
            other => {
                return Err(Fail::new(
                    "AXINFRA_SANDBOX_CLASS",
                    format!("provider `{}` ({other}) is not served by a hosted sandbox yet (sandbox class: unsupported (hosted))", prov.id),
                ));
            }
        }
    }
    Ok(t)
}

/// The bearer token as an in-memory access token (zeroized on drop).
fn hosted_gcp_token(token: &str, expires_at: &str) -> std::result::Result<infra_signers::google::AccessToken, Fail> {
    if token.is_empty() {
        return Err(Fail::new("AXINFRA_SANDBOX_NOT_READY", "the hosted sandbox returned an empty GCP token"));
    }
    let expiry = infra_signers::parse_rfc3339(expires_at)
        .map_err(|_| Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("the hosted sandbox's GCP token has an unreadable expiry `{expires_at}`")))?;
    Ok(infra_signers::google::AccessToken::new(infra_signers::Secret::from(token), expiry))
}

/// IF15 F1: the GCP driver against a hosted sandbox. The instance's GCP engine serves the
/// emulated project and region the instance applied with (`infra-sandbox-host` reseed), which
/// are the CLI's emulated defaults; requests are signed only for the instance's host.
#[cfg(feature = "infra-gcp")]
fn hosted_gcp_binding(
    plan: &Plan,
    penv: &infra_model::plan::PlanEnvironment,
    provider: &str,
    endpoint: &str,
    authority: &str,
    token: &str,
    expires_at: &str,
) -> std::result::Result<ProviderBinding, Fail> {
    use infra_signers::google::{scopes, GoogleIdentity, GoogleSigner};
    let token = hosted_gcp_token(token, expires_at)?;
    let signer = GoogleSigner::new(GoogleIdentity::bearer(token), [scopes::CLOUD_PLATFORM]).with_allowed_hosts([authority]);
    let mut config = infra_gcp::GcpConfig::new(signer);
    config.poll = infra_gcp::PollPolicy {
        initial: std::time::Duration::from_millis(200),
        max: std::time::Duration::from_secs(2),
        budget: std::time::Duration::from_secs(120),
        max_polls: 200,
    };
    let driver = Arc::new(infra_gcp::GcpDriver::new(config).map_err(|e| Fail::new("AXINFRA_PROVIDER_UNBOUND", e.to_string()))?);
    Ok(ProviderBinding::from_plan(plan, penv, provider, driver, Some(endpoint.to_owned()), DEFAULT_EMULATED_GCP_REGION, DEFAULT_EMULATED_GCP_PROJECT)?)
}

#[cfg(not(feature = "infra-gcp"))]
fn hosted_gcp_binding(
    _plan: &Plan,
    _penv: &infra_model::plan::PlanEnvironment,
    provider: &str,
    _endpoint: &str,
    _authority: &str,
    token: &str,
    expires_at: &str,
) -> std::result::Result<ProviderBinding, Fail> {
    hosted_gcp_token(token, expires_at)?;
    Err(Fail::new("AXINFRA_PROVIDER_UNBOUND", format!("provider `{provider}` (gcp) has no driver in this build")))
}

/// IF15: the physical name of every resource in `env`'s hosted sandbox. The instance applies
/// the plan into fresh state with instance ids drawn from `infra_sandbox::hosted::naming_seed`;
/// planning the same plan with the same seed here gives the same names, so `show --cloud` can
/// name a bucket or queue without the instance's state.
pub(super) async fn hosted_physical_names(p: &Project, env: &str, target: &Target) -> std::result::Result<BTreeMap<String, String>, Fail> {
    let plan_doc = p.plan();
    let cx = EnvContext::new(plan_doc, env, None)?;
    let lineage = infra_model::codec::Uuid::new_v4().map_err(|e| Fail::new(e.code, e.message))?;
    let state = cx.fresh_state(lineage, None)?;
    let plan_sha = Document::sha256(plan_doc)?.to_hex();
    let mut ids = InstanceIdGenerator::seeded(&infra_sandbox::hosted::naming_seed(&cx.env_key, &plan_sha));
    let mut req = PlanRequest::new(plan_doc, env, &state, now()?);
    req.cli = CLI_VERSION.into();
    let planned = plan(&req, target, &mut ids).await?;
    Ok(planned.change_set.actions.into_iter().filter_map(|a| a.physical_name.map(|n| (a.resource, n))).collect())
}

fn aws_identity(key: &AccessKey) -> std::result::Result<Arc<infra_signers::aws::AwsIdentity>, Fail> {
    let creds = infra_signers::aws::AwsCredentials::from_static(&key.access_key_id, &key.secret_access_key)
        .map_err(|e| Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("the sandbox deployer key is unusable: {e}")))?;
    Ok(infra_signers::aws::AwsIdentity::from_credentials(creds))
}

#[cfg(feature = "infra-gcp")]
fn gcp_binding(plan: &Plan, penv: &infra_model::plan::PlanEnvironment, provider: &str) -> std::result::Result<ProviderBinding, Fail> {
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
    let driver = Arc::new(infra_gcp::GcpDriver::new(config).map_err(|e| Fail::new("AXINFRA_PROVIDER_UNBOUND", e.to_string()))?);
    Ok(ProviderBinding::from_plan(plan, penv, provider, driver, Some(endpoint), DEFAULT_EMULATED_GCP_REGION, &project)?)
}

#[cfg(not(feature = "infra-gcp"))]
fn gcp_binding(_plan: &Plan, _penv: &infra_model::plan::PlanEnvironment, provider: &str) -> std::result::Result<ProviderBinding, Fail> {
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
    json!({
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
    })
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
    Ok(plan(&req, target, &mut InstanceIdGenerator::os()).await?)
}

async fn cmd_plan(p: &Project, env: &str, out: Option<&Path>, refresh: bool) -> Res {
    let (target, _run) = target(p, env).await?;
    let imports = p.imports(env)?;
    let planned = compute(p, env, &target, &imports, false, refresh).await?;
    let sha = planned.change_sha256.to_hex();
    let mut j = change_json(&planned.change_set, &sha, &planned.notes);
    let mut human = change_human(&planned.change_set, &sha);
    if let Some(path) = out {
        let bytes = planned.change_set.to_canonical_bytes()?;
        write_private(path, &bytes)?;
        j["out"] = json!(path);
        human.push_str(&format!("Wrote {}\n", path.display()));
    }
    Ok(Done::ok(j, human))
}

pub(super) async fn cmd_apply(p: &Project, env: &str, change_file: Option<&Path>, flags: &AllowFlags, destroy: bool) -> Res {
    let (target, run) = target(p, env).await?;
    // Part 70 §3.3: an apply holds the sandbox lock, so `up`, `reset`,
    // `down` and `destroy` wait for it (and it waits for them).
    let _sandbox_lock = match &run {
        Some(r) => Some(r.sup.lock(if destroy { "infra destroy" } else { "infra apply" }, &super::infra_sandbox::Stderr)?),
        None => None,
    };
    let plan_doc = p.plan();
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
    let mut human = change_human(&change, &sha);
    for r in &summary.results {
        let outcome = match &r.outcome {
            Outcome::Failed { error } => format!("failed ({}: {})", error.code, error.message),
            Outcome::Skipped { blocked_by } => format!("skipped (blocked by {})", blocked_by.join(", ")),
            other => format!("{other:?}").to_lowercase(),
        };
        human.push_str(&format!("  → {} {outcome}\n", r.resource));
    }
    if !retained.is_empty() {
        human.push_str(&format!("Retained (left in the cloud, rows removed): {}\n", retained.join(", ")));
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
    let cx = cx.with_derived(derived.as_deref(), &state)?;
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

    // IF15 F1: the hosted GCP binding.
    const GCP_HOSTED: &str = "project(id: \"fixture.hostedgcp\", version: \"0.1.0\")\n\
        provider cloud(kind: ProviderKind.gcp, default: true)\n\
        environment sandbox(mode: EnvironmentMode.emulated)\n\
        bucket uploads()\n";
    const HOSTED_ENDPOINT: &str = "https://sbx-f1test.sbx.axiomcore.dev";
    const CANARY: &str = "f1-canary-token";

    fn rfc3339_in(secs: i64) -> String {
        let t = std::time::SystemTime::now();
        let t = if secs >= 0 { t + std::time::Duration::from_secs(secs as u64) } else { t - std::time::Duration::from_secs((-secs) as u64) };
        let d = t.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        let (days, rem) = (d.div_euclid(86_400), d.rem_euclid(86_400));
        // Civil from days (Howard Hinnant).
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
    }

    #[test]
    fn hosted_gcp_target_needs_a_readable_token() {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path(), GCP_HOSTED);
        let p = Project::load(dir.path()).unwrap();
        let key = AccessKey::new("AKIDGATEWAY", "gateway-secret");
        let exp = rfc3339_in(600);
        let none = HostedCredentials { aws: &key, gcp: None };
        let f = hosted_target(&p, "sandbox", HOSTED_ENDPOINT, "us-east-1", &none).err().expect("no token");
        assert_eq!(f.code, "AXINFRA_SANDBOX_NOT_READY", "{}", f.message);
        for (token, expiry) in [("", exp.as_str()), (CANARY, "not-a-time")] {
            let c = HostedCredentials { aws: &key, gcp: Some((token, expiry)) };
            let f = hosted_target(&p, "sandbox", HOSTED_ENDPOINT, "us-east-1", &c).err().expect("refused");
            assert_eq!(f.code, "AXINFRA_SANDBOX_NOT_READY", "{}", f.message);
            assert!(!f.message.contains(CANARY));
        }
        let c = HostedCredentials { aws: &key, gcp: Some((CANARY, exp.as_str())) };
        let f = hosted_target(&p, "sandbox", "http://127.0.0.1:4588", "us-east-1", &c).err().expect("loopback is not hosted");
        assert_eq!(f.code, "AXINFRA_SANDBOX_NOT_READY");
        #[cfg(not(feature = "infra-gcp"))]
        assert_eq!(hosted_target(&p, "sandbox", HOSTED_ENDPOINT, "us-east-1", &c).err().unwrap().code, "AXINFRA_PROVIDER_UNBOUND");
    }

    #[cfg(feature = "infra-gcp")]
    #[tokio::test]
    async fn hosted_gcp_target_binds_the_instance_project_and_names_stably() {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path(), GCP_HOSTED);
        let p = Project::load(dir.path()).unwrap();
        let key = AccessKey::new("AKIDGATEWAY", "gateway-secret");
        let exp = rfc3339_in(600);
        let c = HostedCredentials { aws: &key, gcp: Some((CANARY, exp.as_str())) };
        let t = hosted_target(&p, "sandbox", HOSTED_ENDPOINT, "us-east-1", &c).expect("bound");
        let b = t.binding(&p.plan().providers[0].id).unwrap();
        assert_eq!(b.kind, ProviderKind::Gcp);
        assert_eq!(b.account, infra_sandbox_host_project());
        assert_eq!(b.region, DEFAULT_EMULATED_GCP_REGION);
        assert_eq!(b.endpoint.as_deref(), Some(HOSTED_ENDPOINT));
        let a = hosted_physical_names(&p, "sandbox", &t).await.unwrap();
        let again = hosted_physical_names(&p, "sandbox", &t).await.unwrap();
        assert!(a.get("bucket.uploads").is_some_and(|n| !n.is_empty()), "{a:?}");
        assert_eq!(a, again, "the instance's naming seed gives the same names");
        assert!(!dir.path().join(".axiom").exists(), "nothing is written to the project");
    }

    /// The hosted instance applies GCP plans into this project id (`infra-sandbox-host`
    /// reseed `EMULATED_GCP_PROJECT`).
    #[cfg(feature = "infra-gcp")]
    fn infra_sandbox_host_project() -> &'static str {
        "axiom-sandbox"
    }

    /// The GCP driver bound to a hosted sandbox sends exactly `Authorization: Bearer <token>`
    /// to the instance's host, and an expired token sends nothing.
    #[cfg(all(feature = "infra-gcp", feature = "hosted-sandbox-test-domain"))]
    #[tokio::test(flavor = "multi_thread")]
    async fn hosted_gcp_requests_carry_the_bearer_token() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let Ok(mut s) = s else { return };
                s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                let mut head = Vec::new();
                let mut b = [0u8];
                while !head.ends_with(b"\r\n\r\n") && s.read_exact(&mut b).is_ok() {
                    head.push(b[0]);
                }
                log.lock().unwrap().push(String::from_utf8_lossy(&head).into_owned());
                let body = br#"{"error":{"code":404,"message":"Not Found","status":"NOT_FOUND"}}"#;
                let _ = write!(s, "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = s.write_all(body);
            }
        });
        let endpoint = format!("http://sbx-f1test.sbx.localhost:{port}");
        let dir = tempfile::tempdir().unwrap();
        project(dir.path(), GCP_HOSTED);
        let p = Project::load(dir.path()).unwrap();
        let key = AccessKey::new("AKIDGATEWAY", "gateway-secret");
        let identity = infra_model::driver::Identity { kind: "bucket".into(), physical_name: "f1-probe-bucket".into(), native_ids: Default::default() };
        let read = |expiry: String| {
            let (p, key, endpoint, identity) = (&p, &key, endpoint.clone(), identity.clone());
            async move {
                let c = HostedCredentials { aws: key, gcp: Some((CANARY, expiry.as_str())) };
                let t = hosted_target(p, "sandbox", &endpoint, "us-east-1", &c).expect("bound");
                let b = t.binding(&p.plan().providers[0].id).unwrap();
                let ctx = t.ctx(b, PlanMode::Emulated, ownership("fixture.hostedgcp", "sandbox", "bucket.uploads", "i1"));
                b.driver.read(&ctx, &identity).await
            }
        };
        let observed = read(rfc3339_in(600)).await;
        assert!(observed.is_ok(), "{observed:?}");
        let heads = seen.lock().unwrap().clone();
        assert!(!heads.is_empty(), "the driver called the instance");
        for h in &heads {
            let lower = h.to_ascii_lowercase();
            assert!(lower.contains(&format!("host: sbx-f1test.sbx.localhost:{port}")), "{h}");
            let auth: Vec<&str> = h.lines().filter(|l| l.to_ascii_lowercase().starts_with("authorization:")).collect();
            assert_eq!(auth.len(), 1, "{h}");
            assert!(auth[0].ends_with(&format!("Bearer {CANARY}")), "{h}");
            assert!(!lower.contains("x-amz") && !lower.contains("aws4-hmac"), "no AWS signature on GCP calls: {h}");
        }
        // Expired: refused before any request.
        let before = seen.lock().unwrap().len();
        let expired = read(rfc3339_in(-5)).await;
        assert!(expired.is_err(), "{expired:?}");
        assert!(!format!("{expired:?}").contains(CANARY));
        assert_eq!(seen.lock().unwrap().len(), before, "an expired token sends nothing");
    }

    #[tokio::test]
    async fn live_environments_are_refused_before_any_sandbox_or_credential() {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path(), SOURCE);
        for command in [
            EngineCommand::Plan { env: Some("production"), out: None, refresh: false },
            EngineCommand::Apply { env: Some("production"), plan: None, allow: AllowFlags::default() },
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
            let done = dispatch(&root, EngineCommand::Apply { env: Some(env), plan: None, allow: AllowFlags::default() }).await.unwrap_or_else(fail);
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
