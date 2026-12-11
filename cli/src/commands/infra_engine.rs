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
//! An emulated environment's AWS providers are bound to the running local
//! sandbox with its minted deployer key; GCP providers to the emulator named
//! by `AXIOM_INFRA_GCP_ENDPOINT`. State lives in the local store.
//!
//! A live environment (IF8, DC8-1 and §2.3) is driven by `plan`, `apply`,
//! `destroy`, `drift`, `outputs` and `status`, in a fixed order: endpoint
//! overrides refused (DC8-23); the credential of every provider the plan
//! uses resolved (DC8-3, `infra_credentials`); the account guard (DC8-2);
//! only then the state store of `[state]` (DC8-6) is read. Sandbox-only
//! commands keep refusing a live environment, now with the permanent
//! `AIN231`, before any credential is read.
//!
//! Driven Terraform roots (IF16) are planned and applied with the rest of
//! the environment, by OpenTofu under their own backend (`infra_driven`):
//! against the sandbox's emulators in an emulated environment, against the
//! roots' own backends in a live one.
//!
//! Conventions: `--json` prints exactly one JSON object on stdout; progress
//! and human text go to stderr/stdout as in the other `infra` commands.
//! Exit codes: 0 ok, 1 failure, 2 drift found, 3 interrupted apply (rows
//! left in an intermediate status), 4 approval required or refused.
use super::infra_driven::{self, DrivenFlags};
use super::infra_functions;
use super::infra_link::{self, InfraProject};
use super::infra_local;
pub(super) use super::infra_cloudflare::LiveOp;
use anyhow::Result;
use infra_engine::apply::Outcome;
use infra_engine::target::{ownership, row_attributes, row_identity};
use infra_engine::{
    apply, decide, drift, plan, ApplyRequest, ApprovalDecision, ApprovalInput, EnvContext, LocalStateStore, PlanRequest, Planned,
    ProviderBinding, RunKind, StateStore, Target, WorkloadAuthority, WorkloadDerived, DriftFinding,
};
use infra_engine::{EnvironmentClass, LockInfo, LockRequest, StateLock, StoreDescription};
use super::infra_credentials::{self as creds, GuardEndpoints, LiveEnv};
use infra_engine::derived::image::ImageInput;
use infra_engine::derived::Release;
use infra_engine::{WaitPolicy, WaitReason};
use infra_model::change::{ChangeSet, RiskClass};
use infra_model::codec::{Document, Timestamp};
use infra_model::driver::Probe;
use infra_model::enums::{Mode as PlanMode, ProviderKind, ResourceKind};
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
/// `Ctx::deadline_ms` in a live environment: part 30 §5.3's `inProgress`
/// ceiling (60 min).
const LIVE_DEADLINE_MS: u64 = 3_600_000;
/// The permanent refusal of a live environment by a sandbox-only command (DC8-1).
pub const EMULATED_ONLY: &str = "AIN231";
/// A store kind this build cannot open for the environment.
pub const STATE_STORE_UNAVAILABLE: &str = "AXINFRA_STATE_STORE_UNAVAILABLE";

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
    Plan { env: Option<&'a str>, out: Option<&'a Path>, refresh: bool, driven: &'a DrivenFlags, impact: bool, impact_from: Option<&'a str> },
    Apply { env: Option<&'a str>, plan: Option<&'a Path>, allow: AllowFlags, wait: bool, driven: &'a DrivenFlags },
    Drift { env: Option<&'a str> },
    Destroy { env: Option<&'a str>, allow: AllowFlags, driven: &'a DrivenFlags },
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
    run_with(start, command, &EngineOpts::default(), as_json).await
}

/// [`run`] with the instance and cost options (IF14).
pub async fn run_with(start: &Path, command: EngineCommand<'_>, opts: &EngineOpts, as_json: bool) -> Result<()> {
    let name = command.name();
    let result = dispatch_with(start, command, opts).await;
    emit(name, as_json, result)
}

#[cfg(test)]
pub(super) async fn dispatch(start: &Path, command: EngineCommand<'_>) -> Res {
    dispatch_with(start, command, &EngineOpts::default()).await
}

/// The options of an engine command beyond the environment (IF14).
#[derive(Clone, Debug)]
pub struct EngineOpts {
    /// `--instance`: an environment instance of an instance template.
    pub instance: Option<String>,
    /// `apply --expires <duration>`.
    pub expires: Option<String>,
    /// Price the change set (`--no-cost` turns it off).
    pub cost: bool,
    /// The run is CI (`axiom infra ci run`): `RunKind::Ci` whatever the
    /// terminal (DC14-17).
    pub ci: bool,
    /// `apply --wait-minutes`: the `--wait` ceiling (IF17 SAAS-AWAIT);
    /// `None` takes the provider's (IF9 DC9-13).
    pub wait_minutes: Option<u64>,
}

impl Default for EngineOpts {
    fn default() -> Self {
        Self { instance: None, expires: None, cost: true, ci: false, wait_minutes: None }
    }
}

/// The selected environment instance and options of one command, checked
/// before any sandbox, credential or store is read (AIN228).
#[derive(Clone, Debug, Default)]
pub(super) struct Sel {
    pub(super) instance: Option<String>,
    /// The environment key (`<env>` or `<env>~<instance>`).
    pub(super) key: String,
    /// `--expires`, in milliseconds.
    pub(super) expires_ms: Option<u64>,
    pub(super) cost: bool,
    /// `RunKind::Ci` (IF14 `ci run`).
    pub(super) ci: bool,
    /// `apply --wait-minutes`, in milliseconds (IF17 SAAS-AWAIT).
    pub(super) wait_ceiling_ms: Option<u64>,
}

impl Sel {
    /// The plain environment, without a cost estimate (shared callers such
    /// as `axiom run`).
    pub(super) fn plain(env: &str) -> Self {
        Self { instance: None, key: env.to_owned(), expires_ms: None, cost: false, ci: false, wait_ceiling_ms: None }
    }
    pub(super) fn inst(&self) -> Option<&str> {
        self.instance.as_deref()
    }
}

/// AIN228 (template without `--instance`, or `--instance` on a plain
/// environment) and the instance name rule, as a CLI failure.
pub(super) fn selection_fail(e: infra_model::plan::InstanceSelectionError) -> Fail {
    match e.code() {
        Some(code) => Fail::new(code, e.to_string()),
        None => Fail::new(infra_engine::codes::INSTANCE_REQUIRED, e.to_string()),
    }
}

pub(super) async fn dispatch_with(start: &Path, command: EngineCommand<'_>, opts: &EngineOpts) -> Res {
    let project = Project::load(start)?;
    match command {
        EngineCommand::Plan { env, out, refresh, driven, impact, impact_from } => {
            let env = project.environment(env)?;
            let sel = project.select(&env, opts)?;
            let impact = impact.then_some(impact_from);
            cmd_plan(&project, &env, &sel, out, refresh, driven, impact).await
        }
        EngineCommand::Apply { env, plan, allow, wait, driven } => {
            let env = project.environment(env)?;
            let sel = project.select(&env, opts)?;
            cmd_apply_with(&project, &env, &sel, plan, &allow, false, wait, driven).await
        }
        EngineCommand::Destroy { env, allow, driven } => {
            let env = project.environment(env)?;
            let sel = project.select(&env, opts)?;
            cmd_apply_with(&project, &env, &sel, None, &allow, true, false, driven).await
        }
        EngineCommand::Drift { env } => {
            let env = project.environment(env)?;
            let sel = project.select(&env, opts)?;
            cmd_drift(&project, &env, &sel).await
        }
        EngineCommand::Outputs { env } => {
            let env = project.environment(env)?;
            let sel = project.select(&env, opts)?;
            cmd_outputs(&project, &env, &sel)
        }
        EngineCommand::Status { env } => cmd_status(&project, env, opts.instance.as_deref()).await,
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
    /// IF17 SP-8: `liveOnly` rows omitted from the engine's plan (only
    /// emulated environments are driven here).
    pub(super) skipped: Vec<infra_sandbox::fidelity::SkippedResource>,
}

impl Project {
    /// Find, compile and check the project that owns `start`. Nothing is written.
    pub(super) fn load(start: &Path) -> std::result::Result<Self, Fail> {
        let root = infra_link::owning_root(start)
            .ok_or_else(|| Fail::new("AIN303", format!("no AxiomDeps.toml at or above {}", start.display())))?;
        let mut infra = infra_link::load_infra(&root, false).map_err(Fail::cli)?;
        infra_model::plan::check_for_engine(&infra.plan)?;
        let skipped = super::infra_saas::omit_live_only(&mut infra.plan);
        Ok(Self { infra, skipped })
    }

    pub(super) fn plan(&self) -> &Plan {
        &self.infra.plan
    }

    /// The project's `AxiomDeps.toml` (`[state]`, `[approvers]`).
    pub(super) fn manifest(&self) -> &axiom_lib::deps_manifest::AxiomDepsManifestV2 {
        &self.infra.manifest
    }

    /// The loaded project (manifest, lock, root). CLI10-B.
    pub(super) fn infra(&self) -> &InfraProject {
        &self.infra
    }

    pub(super) fn root(&self) -> &Path {
        &self.infra.root
    }

    /// Driven roots' inputs (workspace, var files, TD-14 overrides).
    pub(super) fn driven_inputs(&self) -> &infra_driven::DrivenInputs {
        &self.infra.driven
    }

    /// Whether `env` is a live environment this build can plan and apply:
    /// its plan holds only driven Terraform roots and read-only
    /// Terraform-origin rows (IF16), with no workload.
    pub(super) fn live_driven_only(&self, env: &str) -> bool {
        let plan = self.plan();
        plan.environment(env).is_some_and(|e| e.mode == PlanMode::Live)
            && plan.workloads.is_empty()
            && plan.resources.iter().all(|r| matches!(r.origin, infra_model::plan::Origin::Terraform { .. }))
            && (infra_driven::has_driven(plan) || !plan.resources.is_empty())
    }

    /// The environment named, else the single emulated one.
    pub(super) fn environment(&self, named: Option<&str>) -> std::result::Result<String, Fail> {
        infra_link::select_environment(self.plan(), named, "--env").map_err(Fail::cli)
    }

    /// The environment, refused with the permanent `AIN231` when it is live:
    /// for the commands that only make sense against a sandbox (`sandbox`,
    /// `watch`, `show`, `test --sandbox`, `axiom run`; DC8-1). Runs before
    /// any credential, sandbox or cloud is read.
    pub(super) fn emulated(&self, env: &str) -> std::result::Result<&infra_model::plan::PlanEnvironment, Fail> {
        let e = self.declared(env)?;
        if e.mode != PlanMode::Emulated {
            return Err(Fail::new(
                EMULATED_ONLY,
                format!("`{env}` is a live environment; this command runs only against an emulated environment (running a backend locally against a live account is not supported)"),
            ));
        }
        Ok(e)
    }

    /// A declared environment, emulated or live (DC8-1 split).
    pub(super) fn declared(&self, env: &str) -> std::result::Result<&infra_model::plan::PlanEnvironment, Fail> {
        self.plan().environment(env).ok_or_else(|| Fail::new("AIN310", format!("environment `{env}` is not declared")))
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

    /// The emulated environments' file store.
    pub(super) fn store(&self) -> std::result::Result<LocalStateStore, Fail> {
        Ok(LocalStateStore::new(self.root().join(".axiom/infrastructure/state"))?)
    }

    /// The `[state]` row of a live environment (DC8-6): its store kind and,
    /// for a bucket store, the row. `axiomCloud` when nothing is configured.
    pub(super) fn state_config(&self, env: &str) -> (axiom_lib::deps_manifest::StateStoreKind, Option<&axiom_lib::deps_manifest::StateEnvironment>) {
        use axiom_lib::deps_manifest::StateStoreKind;
        let table = self.infra.manifest.state.as_ref();
        let row = table.and_then(|t| t.environments.get(env));
        let kind = row.map(|r| r.store).or_else(|| table.and_then(|t| t.default)).unwrap_or(StateStoreKind::AxiomCloud);
        (kind, row)
    }

    pub(super) fn state(&self, cx: &EnvContext<'_>, store: &dyn StateStore) -> std::result::Result<State, Fail> {
        match store.read(&cx.env_key)? {
            Some(s) => Ok(s),
            None => {
                // A new instance's baseline carries the default expiry; apply
                // sets the real one under the writer lock (DC14-5).
                let expires = match (&cx.env.instances, &cx.instance) {
                    (Some(t), Some(_)) => Some(infra_engine::instance::add_ms(&now()?, t.max_age_ms)?),
                    _ => None,
                };
                Ok(cx.fresh_state(infra_model::codec::Uuid::new_v4()?, expires)?)
            }
        }
    }

    pub(super) fn supervisor(&self, env: &str) -> Supervisor {
        Supervisor::new(super::infra_sandbox::sandbox_paths(self.root(), env), self.root(), env, SandboxMode::Local, CLI_VERSION)
    }

    /// `<project>/.axiom/infrastructure/<env>[/<instance>]`.
    pub(super) fn instance_dir(&self, env: &str, instance: Option<&str>) -> PathBuf {
        infra_link::environment_dir(self.root(), env, instance)
    }

    /// The instance and options of a command on `env`: AIN228 and the name
    /// rule, `--expires` parsed. Reads nothing.
    pub(super) fn select(&self, env: &str, opts: &EngineOpts) -> std::result::Result<Sel, Fail> {
        let penv = self.declared(env)?;
        let key = penv.select_instance(opts.instance.as_deref()).map_err(selection_fail)?;
        let expires_ms = match &opts.expires {
            Some(text) => Some(super::infra_instance::parse_duration_ms(text).map_err(|m| Fail::new("AXINFRA_CLI", format!("--expires: {m}")))?),
            None => None,
        };
        let wait_ceiling_ms = opts.wait_minutes.map(|m| m.saturating_mul(60_000));
        Ok(Sel { instance: opts.instance.clone(), key, expires_ms, cost: opts.cost, ci: opts.ci, wait_ceiling_ms })
    }

    /// Producer outputs for every project this environment imports from
    /// (`[packages.<alias>]` of kind infrastructure), part 50 §7.2:
    /// * environment `E`: the producer's `E` outputs;
    /// * instance `E~i`: the producer's `E~i` outputs
    ///   (`<producer>/.axiom/infrastructure/<E>/<i>/outputs.json`);
    /// * when the producer has none of those and `E` maps the alias with
    ///   `importing Alias(environment: "m")`, the producer's `m` outputs.
    ///
    /// An alias with no document is left out; the engine refuses it only when
    /// the plan reads it (`AIN227` for an unmapped instance, else
    /// `AXINFRA_CHANGE_UNRESOLVED`). Aliases the plan does not read are
    /// skipped by the engine.
    pub(super) fn imports(&self, env: &str, instance: Option<&str>) -> std::result::Result<Vec<ImportedOutputs>, Fail> {
        let mapping = self.plan().environments.iter().find(|e| e.name == env);
        let mut out = Vec::new();
        for (alias, package) in &self.infra.manifest.packages {
            if package.kind != axiom_lib::package::PackageKind::Infrastructure {
                continue;
            }
            let artifact = if package.artifact.is_absolute() { package.artifact.clone() } else { self.root().join(&package.artifact) };
            let Some(producer) = infra_link::owning_root(artifact.parent().unwrap_or(&artifact)) else { continue };
            let mut found = infra_link::read_outputs(&infra_link::environment_dir(&producer, env, instance)).map_err(Fail::cli)?;
            if found.is_none() {
                if let Some(mapped) = mapping.and_then(|e| e.importing_environment(alias)) {
                    found = infra_link::read_outputs(&infra_link::environment_dir(&producer, mapped, None)).map_err(Fail::cli)?;
                }
            }
            if let Some(outputs) = found {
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
    ///
    /// IF12: a function workload links for its function target, so its host
    /// checks refuse the plan here, before any engine or driver is reached
    /// (C12-4); in an emulated environment its release inputs are staged for
    /// [`LinkInputs::package`].
    pub(super) async fn link_inputs(&self, env: &str, instance: Option<&str>) -> std::result::Result<LinkInputs, Fail> {
        let stage = self.plan().environment(env).is_some_and(|e| e.mode == PlanMode::Emulated);
        let links = infra_link::plan_mode_links(&self.infra, env, instance, stage).await.map_err(Fail::cli)?;
        Ok(match links {
            Some(l) => LinkInputs {
                authority: Some(l.records.iter().map(WorkloadAuthority::from_link).collect()),
                derived: Some(l.records.iter().map(WorkloadDerived::from_link).collect()),
                functions: l.functions,
                records: l.records,
                _staging: Some(l.staging),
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
    /// IF12: the function workloads, linked for their function targets.
    pub(super) functions: Vec<infra_link::FunctionLink>,
    /// The plan-mode link records themselves (for `plan --impact`).
    pub(super) records: Vec<axiom_lib::infrastructure::link::LinkRecord>,
    _staging: Option<tempfile::TempDir>,
}

impl LinkInputs {
    /// IF12 (DC12-9, DC12-11): the function inputs of each function row the
    /// target realises: its timeout and architecture, and on AWS its package,
    /// built now (`axiom server package --target function-aws-*`, with this
    /// CLI's pinned bootstrap) and uploaded by the binding's driver right
    /// before the row's reconcile. Substituted functions (the user sandbox,
    /// DC12-17) are not packaged.
    pub(super) fn package(&mut self, p: &Project, target: &Target) -> std::result::Result<(), Fail> {
        for link in &self.functions {
            if !infra_functions::realised(target, p.plan(), &link.workload) {
                continue;
            }
            let aws = link.provider == axiom_lib::infrastructure::ProviderKind::Aws;
            // Function rows are realised only on the emulator (CLI environments are
            // emulated, AIN112), whose Lambda runs `bootstrap` as a host process: the
            // package targets the host's architecture.
            let link = &infra_functions::for_host(link);
            let package_sha256 = if aws { Some(infra_functions::package(p, link)?) } else { None };
            let function = infra_engine::functions::FunctionDerived {
                package_sha256,
                image: None,
                timeout_seconds: Some(link.timeout_ms.div_ceil(1000) as u32),
                architecture: Some(if aws { infra_functions::lambda_architecture(link.target) } else { infra_model::catalog::function_row::GCP_ARCHITECTURE }.to_owned()),
                environment: link.inputs.as_ref().map(|i| function_environment(i, target, &link.workload)).transpose()?,
                // GCP push retry policy (DC12-10); Lambda's runtime delays retries itself.
                delivery_backoff: (!aws).then(|| link.delivery_backoff.clone()),
            };
            if let Some(d) = self.derived.as_mut().and_then(|ds| ds.iter_mut().find(|d| d.workload == link.workload)) {
                d.function = Some(function);
            }
        }
        Ok(())
    }
}

/// The launch configuration of a function (E2E12, closing the CLIFN gap):
/// what `axiom run` sets for a sandbox backend, as the function's
/// environment. `AXIOM_LAUNCH_ROLE` `http+delivery` and
/// `AXIOM_DELIVERY_CONFIG` (delivery v2, `consumerMode` from the link step)
/// when the workload has delivery; every generated `INFRA_` delivery
/// variable as an engine reference to the row that fills it (resolved by
/// the engine at apply, like any property); the platform variables; and
/// the configuration the deployment reads that the developer supplies
/// (only when set in this process: a public key, never a secret value).
fn function_environment(
    inputs: &infra_link::FunctionInputs,
    target: &Target,
    workload: &str,
) -> std::result::Result<BTreeMap<String, infra_model::value::TypedValue>, Fail> {
    use axiom_lib::infrastructure::link::DeliveryValue as V;
    use infra_model::value::TypedValue as T;
    let mut env: BTreeMap<String, T> = inputs.environment.iter().map(|(k, v)| (k.clone(), T::String(v.clone()))).collect();
    if let Some(config) = &inputs.delivery {
        env.insert("AXIOM_LAUNCH_ROLE".into(), T::String("http+delivery".into()));
        env.insert("AXIOM_DELIVERY_CONFIG".into(), T::String(config.clone()));
    }
    // The AWS binding the function runs on (region and emulator endpoint).
    let aws = target.providers.values().find(|b| b.kind == ProviderKind::Aws);
    let unsupported = |name: &str| {
        Fail::new(
            "AXINFRA_CHANGE_UNSUPPORTED",
            format!("{workload}: the delivery variable {name} has no function source yet (a GCP function is substituted in the sandbox)"),
        )
    };
    for (name, value) in &inputs.delivery_values {
        let v = match value {
            V::Region => T::String(aws.map(|b| b.region.clone()).ok_or_else(|| unsupported(name))?),
            V::Endpoint => match aws.and_then(|b| b.endpoint.clone()) {
                Some(e) => T::String(e),
                // Live: the SDK's own endpoint.
                None => continue,
            },
            V::QueueUrl { queue } => T::reference(queue, "url"),
            // The driver's dead-letter queue `<name>-dlq` beside the queue
            // (`infra_aws::kinds::queue::dlq_name`; standard queues).
            V::DeadLetterUrl { queue } => T::Interpolate(vec![T::reference(queue, "url"), T::String("-dlq".into())]),
            V::Records { collection } => T::reference(collection, "name"),
            V::BucketName { bucket } => T::reference(bucket, "name"),
            V::Topic { .. }
            | V::Subscription { .. }
            | V::DeadLetterTopic { .. }
            | V::DeadLetterSubscription { .. }
            | V::SchedulerServiceAccount { .. }
            | V::PushAudience { .. }
            | V::PushServiceAccount { .. } => return Err(unsupported(name)),
        };
        env.insert(name.clone(), v);
    }
    for name in &inputs.configuration {
        if let Some(v) = std::env::var(name).ok().filter(|v| !v.is_empty()) {
            env.insert(name.clone(), T::String(v));
        }
    }
    // Adapter settings from outputs, filled by the engine at apply (FN-FIX).
    for (name, (resource, attribute)) in &inputs.settings {
        env.entry(name.clone()).or_insert_with(|| T::reference(resource, attribute));
    }
    // L12-FN-1: the `function` secrets profile, references only.
    if let Some(profile) = &inputs.secrets {
        env.insert(axiom_lib::infrastructure::link::function_secrets::FUNCTION_SECRETS_ENV.into(), function_secrets_value(profile));
    }
    Ok(env)
}

/// The `AXIOM_FUNCTION_SECRETS` value (FN-FIX, L12-FN-1): the profile as
/// JSON text in which every secret's `secret` and `version` are engine
/// references to its row's `id` and `version`. The engine fills them at
/// apply from the row it last observed (plan re-reads a pinned secret's
/// version, so a value written in the provider's secret manager is pinned
/// on the next apply), never from a value the link step saw once. Never a
/// secret value: the engine resolves ids and versions only.
fn function_secrets_value(profile: &axiom_lib::infrastructure::link::function_secrets::FunctionSecretsProfile) -> infra_model::value::TypedValue {
    use axiom_lib::infrastructure::link::function_secrets::FunctionSecretSource;
    use infra_model::value::TypedValue as T;
    let q = |s: &str| serde_json::Value::String(s.to_owned()).to_string();
    let mut parts = Vec::new();
    let configuration = serde_json::to_string(&profile.configuration).expect("names serialise");
    let mut text = format!("{{\"configuration\":{configuration},\"format\":{},\"secrets\":[", q(&profile.format));
    for (i, s) in profile.secrets.iter().enumerate() {
        if i > 0 {
            text.push(',');
        }
        let source = match &s.source {
            FunctionSecretSource::Output { provider: ProviderKind::Gcp, .. } | FunctionSecretSource::GcpSecretManager { .. } => "gcp-secret-manager",
            _ => "aws-secrets-manager",
        };
        text.push_str(&format!("{{\"name\":{},\"resource\":{},\"secret\":\"", q(&s.name), q(&s.resource)));
        parts.push(T::String(std::mem::take(&mut text)));
        parts.push(T::reference(&s.resource, "id"));
        parts.push(T::String(format!("\",\"source\":\"{source}\",\"version\":\"")));
        parts.push(T::reference(&s.resource, "version"));
        text.push_str("\"}");
    }
    text.push_str("]}");
    parts.push(T::String(text));
    T::Interpolate(parts)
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
            // IF13 DC13-7: the local Workers class (no emulator process).
            Some(ProviderKind::Cloudflare) => SbProvider::Cloudflare,
            // The local provider realises its kinds itself (AIN201).
            Some(ProviderKind::Local) => continue,
            // SaaS providers: checked below (IF17 SP-8).
            Some(k) if super::infra_saas::vendor(k).is_some() => continue,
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
    super::infra_saas::check_classes(plan)?;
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
    // IF17 SP-3/SP-8: SaaS credentials are resolved and checked against the
    // mode before any sandbox or vendor is contacted.
    let vars = |k: &str| std::env::var(k).ok();
    for (id, b) in super::infra_saas::bindings_for(p.root(), plan, penv, &vars)? {
        t.providers.insert(id, b);
    }
    t.sinks = super::infra_saas::sink_overrides(p.root(), plan, env)?;
    // IF17 L17-G1: write-only native properties that take a secret's value
    // read it from the project's secret source at plan and apply.
    t.secret_values = super::infra_saas::ProjectSecretValues::new(p.root(), env).bound();
    let mut run = None;
    // IF10 CLI10-B: the sandbox migration runner reads the lock and binds.
    let local = Arc::new(infra_local::LocalDriver::new(p.root()).with_hooks(super::infra_sandbox_local::Hooks::of(p)));
    for prov in &plan.providers {
        match prov.kind {
            // Bound above (only providers with rows).
            k if super::infra_saas::vendor(k).is_some() => continue,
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
                // DC11-12: a notification is delivered to the sandbox's
                // local sink, never to its declared target.
                let notify_sink = if super::infra_notify_sink::plan_needs_sink(plan, &prov.id) {
                    Some(super::infra_notify_sink::ensure(&r.sup.paths.root).await?)
                } else {
                    None
                };
                let config = infra_aws::AwsDriverConfig { key_deletion_window_days: 7, secret_recovery_window_days: 7, notify_sink, ..Default::default() };
                let aws = Arc::new(infra_aws::AwsDriver::new(identity, config).with_image_build(aws_image_build(penv.protected, &contexts)));
                let routed = Arc::new(infra_local::Routed::new(aws.clone(), local.clone()));
                // IF12: function rows only where the emulator runs Lambda (the
                // test-only process executor, DC12-18); the user sandbox
                // substitutes them (DC12-17). Container workloads (IF10) always
                // stay on `Routed` while function workloads route to `aws`.
                let function_ids: BTreeSet<String> = plan
                    .workloads
                    .iter()
                    .filter(|w| w.runtime == infra_model::enums::WorkloadRuntime::Function)
                    .map(|w| w.id.clone())
                    .collect();
                let functions = !function_ids.is_empty() && infra_functions::lambda_served(&r.record.endpoint).await;
                let driver = Arc::new(infra_functions::FunctionHost::new(routed, aws, functions, function_ids));
                let b = ProviderBinding::from_plan(plan, penv, &prov.id, driver, Some(r.record.endpoint.clone()), &r.record.region, &r.record.account_id)?;
                t.providers.insert(prov.id.clone(), b);
            }
            ProviderKind::Gcp if infra_local::provider_is_local_only(plan, &prov.id) => {
                let b = ProviderBinding::from_plan(plan, penv, &prov.id, local.clone(), None, DEFAULT_EMULATED_GCP_REGION, DEFAULT_EMULATED_GCP_PROJECT)?;
                t.providers.insert(prov.id.clone(), b);
            }
            ProviderKind::Gcp => {
                // DC11-12 on GCP too: notifications go to the sandbox's
                // local sink; DC11-14: queue alerts get the metric pump,
                // which runs in the sink process (INT11 wiring).
                let root = p.supervisor(env).paths.root.clone();
                let notify_sink = if super::infra_notify_sink::plan_needs_sink(plan, &prov.id) {
                    Some(super::infra_notify_sink::ensure(&root).await?)
                } else {
                    None
                };
                let mut b = gcp_binding(plan, penv, &prov.id, notify_sink, &contexts)?;
                if super::infra_metric_pump::plan_needs_pump(plan, &prov.id) {
                    if let Some(endpoint) = b.endpoint.clone() {
                        let cfg = super::infra_metric_pump::PumpConfig { endpoint, project: b.account.clone() };
                        super::infra_metric_pump::write_config(&root, &cfg).map_err(|e| Fail::new("AXINFRA_STATE_IO", e))?;
                    }
                }
                b.driver = Arc::new(infra_local::Routed::new(b.driver, local.clone()));
                t.providers.insert(prov.id.clone(), b);
            }
            // IF13 DC13-7: the local Workers class, consulting the state rows.
            ProviderKind::Cloudflare => {
                let env_key = infra_model::identity::environment_key(env, None);
                let states: Vec<State> = p.store()?.read(&env_key)?.into_iter().collect();
                let b = super::infra_cloudflare::emulated_binding(plan, penv, &prov.id, p.root(), &states, local.clone())?;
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
fn gcp_binding(
    plan: &Plan,
    penv: &infra_model::plan::PlanEnvironment,
    provider: &str,
    notify_sink: Option<String>,
    contexts: &Arc<PackageContexts>,
) -> std::result::Result<ProviderBinding, Fail> {
    use infra_signers::google::{scopes, GoogleIdentity, GoogleSigner};
    let endpoint = std::env::var(GCP_ENDPOINT_ENV).ok().filter(|v| !v.is_empty()).ok_or_else(|| {
        Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("no GCP emulator for `{}`; set {GCP_ENDPOINT_ENV} to its loopback URL", penv.name))
    })?;
    let project = std::env::var(GCP_PROJECT_ENV).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| DEFAULT_EMULATED_GCP_PROJECT.to_owned());
    let signer = GoogleSigner::new(GoogleIdentity::emulator(), [scopes::CLOUD_PLATFORM]);
    let mut config = infra_gcp::GcpConfig::new(signer);
    config.notify_sink = notify_sink;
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
    _notify_sink: Option<String>,
    _contexts: &Arc<PackageContexts>,
) -> std::result::Result<ProviderBinding, Fail> {
    let _ = (GCP_ENDPOINT_ENV, GCP_PROJECT_ENV, DEFAULT_EMULATED_GCP_PROJECT, DEFAULT_EMULATED_GCP_REGION);
    Err(Fail::new("AXINFRA_PROVIDER_UNBOUND", format!("provider `{provider}` (gcp) has no driver in this build")))
}

// ---------------------------------------------------------------------------
// Live environments (IF8 §2.3)

/// The state store an engine command uses: the local file store for an
/// emulated environment, a bucket store or the Axiom Cloud store for a live
/// one (DC8-6, DC8-7).
pub(super) enum Store {
    Local(LocalStateStore),
    S3(infra_state::S3StateStore),
    Gcs(infra_state::GcsStateStore),
    Cloud(Box<CloudStore>),
}

/// The Axiom Cloud store of a live environment (S1–S7) and a client for
/// the same project's approvals (R10–R12), with one credential.
pub(super) struct CloudStore {
    pub(super) store: infra_state::CloudStateStore,
    pub(super) client: axiom_cloud::infrastructure::BlockingInfraClient,
    pub(super) project: String,
}

impl CloudStore {
    /// The routes' environment reference of `env` (no instances until IF14).
    pub(super) fn env_ref(&self, env: &str) -> std::result::Result<axiom_cloud::infrastructure::EnvironmentRef, Fail> {
        axiom_cloud::infrastructure::EnvironmentRef::new(&self.project, env).map_err(cloud_fail)
    }
}

/// A Cloud client error as a CLI failure. The client's errors never carry a
/// token (CLOUDCLI); the server's code is kept when it sent one.
pub(super) fn cloud_fail(e: axiom_cloud::infrastructure::InfraError) -> Fail {
    let code = e.code().map(|c| c.as_str().to_owned()).filter(|c| c.starts_with("AXINFRA_")).unwrap_or_else(|| STATE_STORE_UNAVAILABLE.to_owned());
    Fail::new(code, format!("Axiom Cloud: {e}"))
}

impl Store {
    pub(super) fn as_dyn(&self) -> &dyn StateStore {
        match self {
            Self::Local(s) => s,
            Self::S3(s) => s,
            Self::Gcs(s) => s,
            Self::Cloud(c) => &c.store,
        }
    }

    /// A change set's base serial was seen: a remote store refuses an older
    /// object from now on as a rollback (STORE-S3 `observe_serial`,
    /// STORE-GCS `note_serial`, S-G3).
    pub(super) fn note_serial(&self, env_key: &str, serial: infra_model::codec::Dec) {
        match self {
            Self::Local(_) => {}
            Self::S3(s) => s.observe_serial(env_key, serial),
            Self::Gcs(s) => s.note_serial(env_key, serial),
            Self::Cloud(c) => c.store.observe_serial(env_key, serial),
        }
    }
}

/// A store whose writer lock records the operation (`apply`, `destroy`):
/// the engine's `apply` calls `lock(key, holder)`, so the operation is added
/// here (E-D79) and shows in `AXINFRA_STATE_LOCKED` and `state unlock`.
pub(super) struct WithOperation<'a> {
    pub(super) inner: &'a dyn StateStore,
    pub(super) operation: &'static str,
}

impl StateStore for WithOperation<'_> {
    fn kind(&self) -> infra_model::change::StateStore {
        self.inner.kind()
    }
    fn describe(&self) -> StoreDescription {
        self.inner.describe()
    }
    fn read(&self, environment_key: &str) -> infra_engine::EngineResult<Option<State>> {
        self.inner.read(environment_key)
    }
    fn lock_with(&self, environment_key: &str, request: &LockRequest) -> infra_engine::EngineResult<Box<dyn StateLock>> {
        let mut request = request.clone();
        if request.operation.is_none() {
            request.operation = Some(self.operation.to_owned());
        }
        self.inner.lock_with(environment_key, &request)
    }
    fn lock(&self, environment_key: &str, holder: &str) -> infra_engine::EngineResult<Box<dyn StateLock>> {
        self.lock_with(environment_key, &LockRequest::new(holder).with_operation(self.operation))
    }
    fn inspect_lock(&self, environment_key: &str) -> infra_engine::EngineResult<Option<LockInfo>> {
        self.inner.inspect_lock(environment_key)
    }
    fn break_lock(&self, environment_key: &str, lock_id: &str) -> infra_engine::EngineResult<Option<LockInfo>> {
        self.inner.break_lock(environment_key, lock_id)
    }
    fn list_environments(&self, environment: &str) -> infra_engine::EngineResult<Vec<infra_engine::EnvSummary>> {
        self.inner.list_environments(environment)
    }
}

/// What a live binding learned: each provider's credential provenance (kind
/// only) and the GCP drivers, for the plan-time custom-role budget.
#[derive(Default)]
pub(super) struct Live {
    /// Provider id → credential source (log-safe).
    pub(super) sources: BTreeMap<String, String>,
    /// Some provider's credential came from CI federation (DC8-5).
    pub(super) federated: bool,
    /// Provider id → the caller principal the account guard saw (AWS), for
    /// the no-self-approval rule (DC8-13).
    pub(super) principals: BTreeMap<String, String>,
    #[cfg(feature = "infra-gcp")]
    gcp: BTreeMap<String, Arc<infra_gcp::GcpDriver>>,
}

/// An engine command's target, store and (live) credentials.
pub(super) struct Bound {
    pub(super) target: Target,
    pub(super) run: Option<Running>,
    pub(super) store: Store,
    pub(super) live: Option<Live>,
}

/// The environment, the transport and the guard endpoints a live command
/// uses. Tests in this crate replace them through [`test_live`]; the binary
/// always reads the process environment and the public endpoints.
struct LiveInputs {
    env: LiveEnv,
    guard: GuardEndpoints,
    transport: Arc<dyn infra_state::Transport>,
    #[cfg(test)]
    store_endpoint: Option<String>,
}

#[cfg(test)]
thread_local! {
    static TEST_LIVE: std::cell::RefCell<Option<(LiveEnv, GuardEndpoints, Option<String>)>> = const { std::cell::RefCell::new(None) };
}

/// Run live commands on this thread against `env`, fake guard endpoints and
/// (optionally) a fake bucket endpoint (tests only).
#[cfg(test)]
pub(super) fn test_live(env: LiveEnv, guard: GuardEndpoints, store_endpoint: Option<String>) {
    TEST_LIVE.with(|t| *t.borrow_mut() = Some((env, guard, store_endpoint)));
}

/// Variables a CI run withholds from the engine (DC14-17: `GITHUB_TOKEN`
/// is only for the comment; a fork pull request gets no OIDC). Per thread
/// in tests, for the process otherwise.
#[cfg(not(test))]
static HIDDEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
#[cfg(test)]
thread_local! {
    static HIDDEN: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Withhold `names` from every later live command's environment (and, in
/// the binary, remove them from the process environment).
pub(super) fn hide_from_engine(names: &[&str]) {
    #[cfg(not(test))]
    {
        let mut h = HIDDEN.lock().unwrap_or_else(|e| e.into_inner());
        for n in names {
            std::env::remove_var(n);
            if !h.iter().any(|x| x == n) {
                h.push((*n).to_owned());
            }
        }
    }
    #[cfg(test)]
    HIDDEN.with(|h| {
        let mut h = h.borrow_mut();
        for n in names {
            if !h.iter().any(|x| x == n) {
                h.push((*n).to_owned());
            }
        }
    });
}

/// The variables withheld from the engine so far.
pub(super) fn hidden_from_engine() -> Vec<String> {
    #[cfg(not(test))]
    {
        HIDDEN.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    #[cfg(test)]
    {
        HIDDEN.with(|h| h.borrow().clone())
    }
}

fn live_inputs() -> std::result::Result<LiveInputs, Fail> {
    let mut inputs = live_inputs_unfiltered()?;
    let hidden = hidden_from_engine();
    if !hidden.is_empty() {
        let names: Vec<&str> = hidden.iter().map(String::as_str).collect();
        inputs.env = inputs.env.without(&names);
    }
    Ok(inputs)
}

/// The names (never the values) of the variables a live engine command
/// sees now: the probe of a CI run (IF14 C14-14).
pub(super) fn engine_env_names() -> std::result::Result<Vec<String>, Fail> {
    Ok(live_inputs()?.env.var_names())
}

fn live_inputs_unfiltered() -> std::result::Result<LiveInputs, Fail> {
    let io = |e: infra_engine::EngineError| Fail::new(e.code, e.message);
    #[cfg(test)]
    {
        // Tests never see the real environment or a real endpoint: without
        // `test_live`, an empty environment and a loopback-only transport.
        let (env, guard, store_endpoint) = TEST_LIVE.with(|t| t.borrow().clone()).unwrap_or_else(|| {
            (LiveEnv::from_pairs([("HOME", "/nonexistent"), ("AWS_EC2_METADATA_DISABLED", "true")]), GuardEndpoints::public(), None)
        });
        let transport = Arc::new(infra_state::ReqwestTransport::loopback_only().map_err(io)?);
        Ok(LiveInputs { env, guard, transport, store_endpoint })
    }
    #[cfg(not(test))]
    {
        let transport = Arc::new(infra_state::ReqwestTransport::new().map_err(io)?);
        Ok(LiveInputs { env: LiveEnv::from_process(), guard: GuardEndpoints::public(), transport })
    }
}

/// The target of an engine command (`plan`, `apply`, `destroy`, `drift`):
/// the sandbox binding and local store of an emulated environment, or the
/// live binding of §2.3.
pub(super) async fn engine_target(p: &Project, env: &str) -> std::result::Result<Bound, Fail> {
    engine_target_op(p, env, LiveOp::Read).await
}

/// [`engine_target`] for a command whose kind matters to a live binding: a
/// Cloudflare `apply` in CI is refused, and a Cloudflare `plan` needs no
/// token (IF13 DC13-6, L13-4).
pub(super) async fn engine_target_op(p: &Project, env: &str, op: LiveOp) -> std::result::Result<Bound, Fail> {
    let penv = p.declared(env)?;
    if penv.mode == PlanMode::Emulated {
        let (target, run) = target(p, env).await?;
        return Ok(Bound { target, run, store: Store::Local(p.store()?), live: None });
    }
    // IF16 (development builds only): a live environment of driven roots and
    // read-only Terraform-origin rows against a loopback emulator, with no
    // credential read (the CLI tests of live driven roots and adoption).
    if test_live_endpoint().is_some() && p.live_driven_only(env) {
        return Ok(Bound { target: test_live_driven_target(p, env)?, run: None, store: Store::Local(p.store()?), live: None });
    }
    live_target(p, env, penv, op).await
}
/// The target of a live environment that holds only driven roots and
/// read-only Terraform-origin rows (IF16), in a development build pointed at
/// a loopback emulator by `AXIOM_INFRA_TEST_LIVE_AWS_ENDPOINT` (fixed
/// throwaway keys, no credential read), which the CLI tests use. Otherwise a
/// live environment is bound by [`live_target`] (IF8).
fn test_live_driven_target(p: &Project, env: &str) -> std::result::Result<Target, Fail> {
    let plan = p.plan();
    let penv = plan.environment(env).ok_or_else(|| Fail::new("AIN310", format!("environment `{env}` is not declared")))?;
    let mut t = Target { deadline_ms: DEADLINE_MS, ..Default::default() };
    for prov in &plan.providers {
        if !plan.resources.iter().any(|r| r.provider == prov.id) {
            continue;
        }
        let endpoint = test_live_endpoint();
        match (prov.kind, endpoint) {
            (ProviderKind::Aws, Some(url)) => {
                let identity = aws_identity(&AccessKey { access_key_id: "test".into(), secret_access_key: "test".into() })?;
                let driver = Arc::new(infra_aws::AwsDriver::new(identity, infra_aws::AwsDriverConfig::default()));
                let b = ProviderBinding::from_plan(plan, penv, &prov.id, driver, Some(url), "us-east-1", "000000000000")?;
                t.providers.insert(prov.id.clone(), b);
            }
            _ => {
                return Err(Fail::new(
                    "AIN112",
                    format!("`{env}` is a live environment that reads resources through provider `{}`; reading live clouds is available in a later release", prov.id),
                ));
            }
        }
    }
    Ok(t)
}

/// Development builds only: a loopback AWS emulator standing in for a live
/// account (CLI tests of live driven roots and adoption; never a credential).
#[cfg(debug_assertions)]
fn test_live_endpoint() -> Option<String> {
    std::env::var("AXIOM_INFRA_TEST_LIVE_AWS_ENDPOINT").ok().filter(|u| infra_driven::is_loopback_url(u))
}

#[cfg(not(debug_assertions))]
fn test_live_endpoint() -> Option<String> {
    None
}

/// A provider setting of `penv` as a string (parameters resolved).
fn setting(plan: &Plan, penv: &infra_model::plan::PlanEnvironment, provider: &str, name: &str) -> Option<String> {
    use infra_model::value::TypedValue;
    let s = penv.providers.iter().find(|x| x.provider == provider)?.settings.iter().find(|s| s.name == name)?;
    let v = match &s.value {
        TypedValue::Parameter(id) => {
            let param = penv.parameters.iter().find(|x| &x.parameter == id).map(|x| x.value.clone());
            param.or_else(|| plan.parameters.iter().find(|x| &x.id == id).and_then(|x| x.default.clone()))?
        }
        v => v.clone(),
    };
    match v {
        TypedValue::String(s) if !s.is_empty() => Some(s),
        _ => None,
    }
}

/// §2.3: endpoint overrides refused; credentials of the providers the plan
/// uses (and of the bucket store's provider) resolved; each checked by the
/// account guard; drivers bound with no endpoint override (DC8-23); then the
/// state store of `[state]` opened. Nothing reads state before the guard.
async fn live_target(p: &Project, env: &str, penv: &infra_model::plan::PlanEnvironment, op: LiveOp) -> std::result::Result<Bound, Fail> {
    let plan = p.plan();
    // Image builds (IF9 DC9-16/17) for live container workloads (TRAIN M9).
    let contexts = Arc::new(PackageContexts::new(p, env));
    let inputs = live_inputs()?;
    creds::refuse_endpoint_overrides(&inputs.env, env)?;
    let (store_kind, store_row) = p.state_config(env);
    // A bucket store's row and provider; `None` for the Axiom Cloud store.
    let bucket = match store_kind {
        axiom_lib::deps_manifest::StateStoreKind::Bucket => {
            let row = store_row.ok_or_else(|| Fail::new("AIN135", format!("[state] has no row for `{env}` with store = \"bucket\"")))?;
            let store_provider = row.provider.clone().ok_or_else(|| Fail::new("AIN135", format!("[state.{env}] needs a provider")))?;
            // `[state]` names a root `provider` by name; plan ids are `provider.<name>`.
            let store_provider = if store_provider.starts_with("provider.") { store_provider } else { format!("provider.{store_provider}") };
            Some((row, store_provider))
        }
        axiom_lib::deps_manifest::StateStoreKind::Local => {
            return Err(Fail::new("AIN232", format!("`{env}` is a live environment; its state cannot use the local store (set [state.{env}] store = \"bucket\")")));
        }
        axiom_lib::deps_manifest::StateStoreKind::AxiomCloud => None,
    };
    // The providers the plan uses, plus a bucket store's.
    let mut used: BTreeSet<String> = plan.resources.iter().map(|r| r.provider.clone()).collect();
    if let Some((_, store_provider)) = &bucket {
        used.insert(store_provider.clone());
    }
    let mut t = Target { deadline_ms: LIVE_DEADLINE_MS, ..Default::default() };
    let mut live = Live::default();
    let mut identities: BTreeMap<String, creds::Resolved> = BTreeMap::new();
    // IF13: Cloudflare providers bind after the others, so a federated
    // credential seen there makes the run CI for the Cloudflare refusal.
    let is_cf = |id: &String| plan.provider(id).is_some_and(|x| x.kind == ProviderKind::Cloudflare);
    let ordered: Vec<&String> = used.iter().filter(|id| !is_cf(id)).chain(used.iter().filter(|id| is_cf(id))).collect();
    let mut cf_views: Vec<Arc<infra_cloudflare::driver::KnownResources>> = Vec::new();
    for id in ordered {
        // The plan keeps only providers some resource uses (with their
        // environment settings), so a store provider must carry resources.
        let prov = plan.provider(id).ok_or_else(|| {
            Fail::new(
                "AIN135",
                format!("[state.{env}] names provider `{id}`, which no resource of `{env}` uses, so its account and region are unknown; name a provider that carries resources"),
            )
        })?;
        // Overrides and messages use the declared name (`AXIOM_INFRA_CLOUD_PROFILE`).
        let name = id.strip_prefix("provider.").unwrap_or(id);
        if prov.kind == ProviderKind::Cloudflare {
            // DC13-6: CI refusal, token, client, account guard; no state read.
            let ci_run = live.federated || inputs.env.get("CI").is_some_and(|v| !v.is_empty());
            let bound = super::infra_cloudflare::live_binding(
                plan,
                penv,
                id,
                name,
                setting(plan, penv, id, "account"),
                setting(plan, penv, id, "zone"),
                op,
                ci_run,
                |k| inputs.env.get(k),
            )
            .await?;
            live.sources.insert(name.to_owned(), bound.source.clone());
            cf_views.push(bound.view.clone());
            t.providers.insert(id.clone(), bound.binding);
            continue;
        }
        let resolved = creds::resolve(name, prov.kind, &inputs.env)?;
        let (expected, region) = match prov.kind {
            ProviderKind::Aws => (setting(plan, penv, id, "account"), setting(plan, penv, id, "region")),
            _ => (setting(plan, penv, id, "project"), setting(plan, penv, id, "region")),
        };
        let what = if prov.kind == ProviderKind::Aws { "account" } else { "project" };
        let expected = expected.ok_or_else(|| Fail::new("AIN310", format!("provider {name} has no {what} in `{env}`")))?;
        let region = region.ok_or_else(|| Fail::new("AIN310", format!("provider {name} has no region in `{env}`")))?;
        // DC8-2: the guard, off the async runtime (the transport blocks).
        let (r, e, g, tr, envname) = (resolved.clone(), inputs.env.clone(), inputs.guard.clone(), inputs.transport.clone(), env.to_owned());
        let (exp, reg) = (expected.clone(), region.clone());
        let principal = tokio::task::spawn_blocking(move || creds::account_guard(&r, &envname, &exp, &reg, &g, tr.as_ref(), &e))
            .await
            .map_err(|e| Fail::new("AXINFRA_CLI", format!("the account check stopped: {e}")))??;
        if let Some(principal) = principal {
            live.principals.insert(id.clone(), principal);
        }
        live.federated |= resolved.provenance.is_federated();
        live.sources.insert(name.to_owned(), resolved.source.clone());
        if plan.resources.iter().any(|r| &r.provider == id) {
            let b = live_binding(plan, penv, id, &resolved, &region, &expected, &mut live, &contexts)?;
            t.providers.insert(id.clone(), b);
        }
        identities.insert(id.clone(), resolved);
    }
    // The store opens only after every account guard passed (DC8-2).
    let store = match &bucket {
        Some((row, store_provider)) => {
            let identity = identities.get(store_provider).ok_or_else(|| {
                Fail::new("AIN135", format!("[state.{env}] names provider `{store_provider}`, which cannot hold a state bucket (AWS or GCP only)"))
            })?;
            bucket_store(p, env, row, store_provider, identity, &inputs)?
        }
        None => cloud_store(p, env, &inputs, &mut live).await?,
    };
    // The Cloudflare drivers consult the state rows (DC13-4), read now that
    // every guard passed.
    if !cf_views.is_empty() {
        let env_key = infra_model::identity::environment_key(env, None);
        if let Some(state) = store.as_dyn().read(&env_key)? {
            for view in &cf_views {
                super::infra_cloudflare::fill_view(view, &state);
            }
        }
    }
    Ok(Bound { target: t, run: None, store, live: Some(live) })
}

/// The driver binding of one live provider: public endpoints only.
#[allow(clippy::too_many_arguments)]
fn live_binding(
    plan: &Plan,
    penv: &infra_model::plan::PlanEnvironment,
    id: &str,
    resolved: &creds::Resolved,
    region: &str,
    account: &str,
    live: &mut Live,
    contexts: &Arc<PackageContexts>,
) -> std::result::Result<ProviderBinding, Fail> {
    match &resolved.identity {
        creds::Identity::Aws(identity) => {
            // Tests never reach a real endpoint: their live drivers call the
            // test's fake (or a closed loopback port).
            #[cfg(test)]
            let endpoint = Some(TEST_LIVE.with(|t| t.borrow().as_ref().and_then(|x| x.2.clone())).unwrap_or_else(|| "http://127.0.0.1:9".to_owned()));
            #[cfg(not(test))]
            let endpoint = None;
            let config = infra_aws::AwsDriverConfig { endpoint, ..Default::default() };
            let driver = Arc::new(infra_aws::AwsDriver::new(identity.clone(), config).with_image_build(aws_image_build(penv.protected, contexts)));
            Ok(ProviderBinding::from_plan(plan, penv, id, driver, None, region, account)?)
        }
        creds::Identity::Google(identity) => gcp_live_binding(plan, penv, id, identity, region, account, live, contexts),
    }
}

#[cfg(feature = "infra-gcp")]
#[allow(clippy::too_many_arguments)]
fn gcp_live_binding(
    plan: &Plan,
    penv: &infra_model::plan::PlanEnvironment,
    id: &str,
    identity: &Arc<infra_signers::google::GoogleIdentity>,
    region: &str,
    project: &str,
    live: &mut Live,
    contexts: &Arc<PackageContexts>,
) -> std::result::Result<ProviderBinding, Fail> {
    use infra_signers::google::{scopes, GoogleSigner};
    let mut config = infra_gcp::GcpConfig::new(GoogleSigner::new(identity.clone(), [scopes::CLOUD_PLATFORM]));
    config.endpoints = None;
    // Tests never reach a real endpoint (see `live_binding`).
    #[cfg(test)]
    {
        let url = TEST_LIVE.with(|t| t.borrow().as_ref().and_then(|x| x.2.clone())).unwrap_or_else(|| "http://127.0.0.1:9".to_owned());
        config.endpoints = Some(infra_gcp::Endpoints::single(&url));
    }
    // §2.3: the live poll budget (15 min, at most 10 s between polls).
    config.poll = infra_gcp::PollPolicy {
        initial: std::time::Duration::from_millis(500),
        max: std::time::Duration::from_secs(10),
        budget: std::time::Duration::from_secs(15 * 60),
        max_polls: 1_000,
    };
    // GCP-D37: the live binding serves the derived workload identities.
    config.workload_identities = true;
    config.image_build = gcp_image_build(penv.protected, contexts);
    let driver = Arc::new(infra_gcp::GcpDriver::new(config).map_err(|e| Fail::new("AXINFRA_PROVIDER_UNBOUND", e.to_string()))?);
    live.gcp.insert(id.to_owned(), driver.clone());
    Ok(ProviderBinding::from_plan(plan, penv, id, driver, None, region, project)?)
}

#[cfg(not(feature = "infra-gcp"))]
#[allow(clippy::too_many_arguments)]
fn gcp_live_binding(
    _plan: &Plan,
    _penv: &infra_model::plan::PlanEnvironment,
    id: &str,
    _identity: &Arc<infra_signers::google::GoogleIdentity>,
    _region: &str,
    _project: &str,
    _live: &mut Live,
    _contexts: &Arc<PackageContexts>,
) -> std::result::Result<ProviderBinding, Fail> {
    Err(Fail::new("AXINFRA_PROVIDER_UNBOUND", format!("provider `{id}` (gcp) has no driver in this build")))
}

/// The bucket store of a live environment (DC8-6, DC8-9, DC8-10): S3 with
/// AWS KMS, or GCS with Cloud KMS, signed with the store provider's
/// credential.
fn bucket_store(
    p: &Project,
    env: &str,
    row: &axiom_lib::deps_manifest::StateEnvironment,
    provider: &str,
    resolved: &creds::Resolved,
    inputs: &LiveInputs,
) -> std::result::Result<Store, Fail> {
    let plan = p.plan();
    let penv = p.declared(env)?;
    let malformed = |m: String| Fail::new("AIN135", m);
    let bucket = row.bucket.clone().ok_or_else(|| malformed(format!("[state.{env}] needs a bucket")))?;
    let key = row.key.clone().ok_or_else(|| malformed(format!("[state.{env}] needs a key (the KMS key that wraps each data key)")))?;
    let prefix = row.prefix.clone().unwrap_or_default();
    let transport = inputs.transport.clone();
    let state_err = |e: infra_engine::EngineError| Fail::new(e.code, e.message);
    match &resolved.identity {
        creds::Identity::Aws(identity) => {
            use infra_signers::aws::{AwsSigner, SigningSettings};
            let region = setting(plan, penv, provider, "region").ok_or_else(|| Fail::new("AIN310", format!("provider {provider} has no region in `{env}`")))?;
            // A key ARN names its own region; an alias or id is in the bucket's.
            let key_region = key.strip_prefix("arn:aws:kms:").and_then(|r| r.split(':').next()).filter(|r| !r.is_empty()).unwrap_or(&region).to_owned();
            creds::refresh(&AwsSigner::new(identity.clone(), SigningSettings::s3(region.clone())), transport.as_ref(), provider, &inputs.env)?;
            let kms_signer = Arc::new(AwsSigner::new(identity.clone(), SigningSettings::new("kms", key_region.clone())));
            #[allow(unused_mut)]
            let mut kms = infra_state::AwsKms::new(key, &key_region, kms_signer, transport.clone());
            let location = infra_state::S3Location { bucket, prefix, namespace: plan.namespace.clone(), region: region.clone() };
            let signer = Arc::new(AwsSigner::new(identity.clone(), SigningSettings::s3(region)));
            #[cfg(test)]
            if let Some(url) = &inputs.store_endpoint {
                kms = kms.with_test_endpoint(url).map_err(state_err)?;
            }
            #[allow(unused_mut)]
            let mut store = infra_state::S3StateStore::new(location, signer, transport, Arc::new(kms)).map_err(state_err)?;
            #[cfg(test)]
            if let Some(url) = &inputs.store_endpoint {
                store = store.with_test_endpoint(url).map_err(state_err)?;
            }
            Ok(Store::S3(store))
        }
        creds::Identity::Google(identity) => {
            use infra_signers::google::GoogleSigner;
            let kms_signer = Arc::new(GoogleSigner::new(identity.clone(), [infra_state::kms::GCP_KMS_SCOPE]));
            #[allow(unused_mut)]
            let mut kms = infra_state::GcpKms::new(key, kms_signer, transport.clone()).map_err(state_err)?;
            let location = infra_state::GcsLocation::new(bucket, prefix, plan.namespace.clone()).map_err(state_err)?;
            let signer = Arc::new(GoogleSigner::new(identity.clone(), [infra_state::gcs::GCS_SCOPE]));
            #[cfg(test)]
            if let Some(url) = &inputs.store_endpoint {
                kms = kms.with_test_endpoint(url).map_err(state_err)?;
            }
            #[allow(unused_mut)]
            let mut store = infra_state::GcsStateStore::new(location, Arc::new(kms), signer, transport);
            #[cfg(test)]
            if let Some(url) = &inputs.store_endpoint {
                store = store.with_test_endpoint(url).map_err(state_err)?;
            }
            Ok(Store::Gcs(store))
        }
    }
}

/// The audience a GitHub Actions job requests its OIDC token for, to
/// exchange it with Axiom Cloud (R14). It must equal the audience of the
/// project's CI trust policy (default `https://api.axiomcore.dev/ci/<project id>`).
pub(super) const CLOUD_AUDIENCE_VAR: &str = "AXIOM_CLOUD_OIDC_AUDIENCE";
/// The Axiom Cloud project slug of the state routes; otherwise the project
/// linked to this directory (`axiom project link`).
pub(super) const CLOUD_PROJECT_VAR: &str = "AXIOM_CLOUD_PROJECT";

/// The Axiom Cloud state store of a live environment (DC8-6 default,
/// DC8-11): a person's `axiom login` session, or in GitHub Actions the
/// job's OIDC token exchanged for a short-lived CI token (R14, DC8-5; the
/// run is then CI). The project is `AXIOM_CLOUD_PROJECT`, else the linked
/// project. No credential text is ever printed.
async fn cloud_store(p: &Project, env: &str, inputs: &LiveInputs, live: &mut Live) -> std::result::Result<Store, Fail> {
    use axiom_cloud::infrastructure::{BlockingInfraClient, Credential, InfraClient, OidcToken, SessionToken};
    let unavailable = |m: String| Fail::new(STATE_STORE_UNAVAILABLE, m);
    // `AXIOM_CLOUD_URL` (production, or a loopback development server; the
    // client refuses any other origin), else production.
    let base = match inputs.env.get("AXIOM_CLOUD_URL").filter(|v| !v.trim().is_empty()) {
        Some(url) => url,
        None => axiom_cloud::cloud_base_url().map_err(|e| unavailable(format!("the Axiom Cloud state store of `{env}`: {e}")))?,
    };
    let lookup = |k: &str| inputs.env.get(k);
    let (credential, project) = if infra_signers::github_actions::GithubOidcRequest::available(lookup) {
        let project = inputs.env.get(CLOUD_PROJECT_VAR).filter(|v| !v.trim().is_empty()).ok_or_else(|| {
            unavailable(format!("`{env}` keeps its state in Axiom Cloud: in GitHub Actions set {CLOUD_PROJECT_VAR} to the project slug"))
        })?;
        let audience = inputs.env.get(CLOUD_AUDIENCE_VAR).filter(|v| !v.trim().is_empty()).ok_or_else(|| {
            unavailable(format!("`{env}` keeps its state in Axiom Cloud: in GitHub Actions set {CLOUD_AUDIENCE_VAR} to the audience of the project's CI trust policy"))
        })?;
        let request = infra_signers::github_actions::GithubOidcRequest::from_env_lookup(lookup, audience)
            .map_err(|e| Fail::new(creds::CREDENTIALS, format!("GitHub Actions OIDC: {e}")))?
            .ok_or_else(|| Fail::new(creds::CREDENTIALS, "GitHub Actions OIDC variables are incomplete"))?;
        let http = request.request().map_err(|e| Fail::new(creds::CREDENTIALS, format!("GitHub Actions OIDC: {e}")))?;
        let transport = inputs.transport.clone();
        let answer = tokio::task::spawn_blocking(move || transport.send(http))
            .await
            .map_err(|e| Fail::new("AXINFRA_CLI", format!("the OIDC request stopped: {e}")))?
            .map_err(|e| Fail::new(creds::CREDENTIALS, format!("GitHub Actions OIDC: {}", e.message)))?;
        let status = answer.status().as_u16();
        let body: Value = serde_json::from_slice(answer.body()).unwrap_or(Value::Null);
        let token = zeroize::Zeroizing::new(body["value"].as_str().filter(|_| (200..300).contains(&status)).unwrap_or_default().to_owned());
        if token.is_empty() {
            return Err(Fail::new(creds::CREDENTIALS, format!("GitHub Actions OIDC: no token (HTTP {status})")));
        }
        let oidc = OidcToken::new(token.as_str()).map_err(cloud_fail)?;
        let grant = InfraClient::exchange_ci_token(&base, &oidc, &project, env).await.map_err(cloud_fail)?;
        live.federated = true;
        live.sources.insert("axiomCloud".into(), "github-actions-oidc".into());
        (grant.credential(), project)
    } else {
        let (token, project) = cloud_session(p, inputs).await?;
        live.sources.insert("axiomCloud".into(), "session".into());
        (Credential::Session(SessionToken::new(token.as_str()).map_err(cloud_fail)?), project)
    };
    let client = InfraClient::new(&base, credential).map_err(cloud_fail)?;
    let state_err = |e: infra_engine::EngineError| Fail::new(e.code, e.message);
    let store = infra_state::CloudStateStore::with_client(BlockingInfraClient::wrap(client.clone()).map_err(cloud_fail)?, &project, &p.plan().namespace).map_err(state_err)?;
    let client = BlockingInfraClient::wrap(client).map_err(cloud_fail)?;
    Ok(Store::Cloud(Box::new(CloudStore { store, client, project })))
}

/// A person's session and the project slug. Tests: `AXIOM_TEST_CLOUD_SESSION`
/// and `AXIOM_CLOUD_PROJECT` from the test environment only.
#[cfg(test)]
async fn cloud_session(_p: &Project, inputs: &LiveInputs) -> std::result::Result<(zeroize::Zeroizing<String>, String), Fail> {
    let token = inputs.env.get("AXIOM_TEST_CLOUD_SESSION").ok_or_else(|| Fail::new(STATE_STORE_UNAVAILABLE, "Not logged in. Run 'axiom login' first."))?;
    let project = inputs.env.get(CLOUD_PROJECT_VAR).ok_or_else(|| Fail::new(STATE_STORE_UNAVAILABLE, "no project"))?;
    Ok((zeroize::Zeroizing::new(token), project))
}

/// A person's session (`axiom login`) and the project slug. The project
/// lookup (`GET /api/v1/projects`) refreshes an expired session first, so
/// the store gets a current token (the store itself never refreshes).
#[cfg(not(test))]
async fn cloud_session(p: &Project, inputs: &LiveInputs) -> std::result::Result<(zeroize::Zeroizing<String>, String), Fail> {
    let unavailable = |m: String| Fail::new(STATE_STORE_UNAVAILABLE, m);
    let api = super::resources_recovery::Api::from_profile().map_err(|e| unavailable(format!("the Axiom Cloud state store needs a session: {e}")))?;
    let wanted = match inputs.env.get(CLOUD_PROJECT_VAR).filter(|v| !v.trim().is_empty()) {
        Some(v) => v,
        None => crate::auth_store::get_project_id(p.root()).ok().flatten().ok_or_else(|| {
            unavailable(format!("no Axiom Cloud project: set {CLOUD_PROJECT_VAR}, or link this directory with `axiom project link`"))
        })?,
    };
    let project = super::cloud_cli::project_slug(&api, Some(&wanted)).await.map_err(|e| unavailable(format!("Axiom Cloud project: {e}")))?;
    let data = crate::auth_store::load_auth_data().map_err(|_| unavailable("Not logged in. Run 'axiom login' first.".into()))?;
    Ok((zeroize::Zeroizing::new(data.access_token), project))
}

/// IDENT-GCP: `AIN205` at plan time. The derived identities of a live GCP
/// provider may not push the project's custom roles past 300; checked with
/// one `iam.roles.list` per provider before anything is applied.
#[cfg(feature = "infra-gcp")]
async fn check_gcp_role_budget(p: &Project, env: &str, instance: Option<&str>, bound: &Bound, authority: Option<&[WorkloadAuthority]>) -> std::result::Result<(), Fail> {
    let Some(live) = &bound.live else { return Ok(()) };
    let Some(authority) = authority else { return Ok(()) };
    if live.gcp.is_empty() {
        return Ok(());
    }
    let grants = infra_engine::identities::requested_grants(authority);
    let serving = infra_engine::identities::serving_providers(&bound.target);
    let cx = EnvContext::new(p.plan(), env, instance)?.with_identities(&grants, &serving)?;
    for (provider, driver) in &live.gcp {
        let props: Vec<&infra_model::driver::Properties> = cx
            .resources
            .values()
            .filter(|r| r.kind == infra_model::ResourceKind::Identity && &r.provider == provider)
            .map(|r| &r.properties)
            .collect();
        if props.is_empty() {
            continue;
        }
        let b = bound.target.binding(provider)?;
        let ctx = bound.target.ctx(b, PlanMode::Live, ownership(&p.plan().namespace, &cx.env_key, "identity", ""));
        driver.check_custom_role_budget(&ctx, &props).await.map_err(|e| {
            let code = if e.provider_code.starts_with("AIN") { e.provider_code.clone() } else { "AXINFRA_PROVIDER_ERROR".to_owned() };
            Fail::new(code, format!("provider {provider}: {}", e.message))
        })?;
    }
    Ok(())
}

#[cfg(not(feature = "infra-gcp"))]
async fn check_gcp_role_budget(_p: &Project, _env: &str, _instance: Option<&str>, _bound: &Bound, _authority: Option<&[WorkloadAuthority]>) -> std::result::Result<(), Fail> {
    Ok(())
}

// ---------------------------------------------------------------------------
// plan, apply, destroy

pub(super) fn now() -> std::result::Result<Timestamp, Fail> {
    Timestamp::parse(&infra_sandbox::util::now_rfc3339()).ok_or_else(|| Fail::new("AXINFRA_CLI", "the system clock is unreadable"))
}

pub(super) fn change_json(c: &ChangeSet, sha: &str, notes: &[String]) -> Value {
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
        "providerGrants": c.provider_grants.iter().map(|g| serde_json::to_value(g).unwrap_or(Value::Null)).collect::<Vec<_>>(),
        "approval": c.approval.required.as_str(),
        "notes": notes,
        "terraformRoots": infra_driven::roots_json(&c.terraform_roots),
    });
    // IF9 DC9-7: the change set's reachability section, in its own shape
    // (part 40 §2.6). Omitted when the change set has none.
    if let Some(r) = &c.reachability {
        j["reachability"] = serde_json::to_value(r).unwrap_or(Value::Null);
    }
    j
}

pub(super) fn change_human(c: &ChangeSet, sha: &str) -> String {
    let mut s = format!("Change set for `{}` ({}):\n", c.environment, &sha[..12]);
    if c.actions.is_empty() && c.terraform_roots.is_empty() {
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
    s.push_str(&infra_driven::roots_human(&c.terraform_roots));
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
    let store = p.store()?;
    let inputs = if destroy { LinkInputs::default() } else { p.link_inputs(env, None).await? };
    compute_with(p, env, target, &store, imports, destroy, refresh, inputs, &Sel::plain(env), None).await
}

/// [`compute`] against any store, with the link inputs already computed
/// (refusals first, C12-4); function rows are packaged here; `driven` is
/// the OpenTofu runner for driven roots (IF16).
#[allow(clippy::too_many_arguments)]
pub(super) async fn compute_with(
    p: &Project,
    env: &str,
    target: &Target,
    store: &dyn StateStore,
    imports: &[ImportedOutputs],
    destroy: bool,
    refresh: bool,
    mut inputs: LinkInputs,
    sel: &Sel,
    driven: Option<&infra_terraform::TofuRunner>,
) -> std::result::Result<Planned, Fail> {
    let plan_doc = p.plan();
    let cx = EnvContext::new(plan_doc, env, sel.inst())?;
    let state = p.state(&cx, store)?;
    inputs.package(p, target)?;
    let mut req = PlanRequest::new(plan_doc, env, &state, now()?);
    req.instance = sel.inst();
    // DC14-8: a new instance is checked against the template's cap before
    // any driver call; a store that cannot list leaves it to apply.
    let listing = match sel.inst() {
        Some(_) if !destroy => match store.list_environments(env) {
            Ok(l) => Some(l),
            Err(e) if e.code == infra_engine::codes::STATE_UNSUPPORTED => None,
            Err(e) => return Err(e.into()),
        },
        _ => None,
    };
    req.instances = listing.as_deref();
    // DC14-11: the pinned price lists compiled into this build; no network.
    let lists = if sel.cost { Some(infra_engine::cost::builtin_price_lists()?) } else { None };
    req.cost = lists.as_deref();
    req.store = store.kind();
    req.destroy = destroy;
    req.refresh = refresh;
    req.cli = CLI_VERSION.into();
    req.imports = imports.to_vec();
    if !destroy {
        req.authority = inputs.authority.clone();
        req.derived = inputs.derived.clone();
    }
    req.images = if destroy { None } else { PackageContexts::new(p, env).inputs(plan_doc)? };
    req.driven = driven.map(|r| r as &dyn infra_engine::DrivenRoots);
    let release = if destroy { None } else { with_launch(p, env, sel.inst(), release(p, env, Some(&state))?).await? };
    req.release = release;
    Ok(plan(&req, target, &mut InstanceIdGenerator::os()).await?)
}

/// What a live command reports about its binding (never a credential).
pub(super) fn live_json(bound: &Bound) -> Value {
    match &bound.live {
        Some(live) => json!({"credentials": live.sources, "store": bound.store.as_dyn().describe().to_string(), "runKind": if live.federated { "ci" } else { "auto" }}),
        None => Value::Null,
    }
}

/// `impact`: `None` without `--impact`; `Some(from)` with it, where `from`
/// is `--impact-from` (default: the last build).
async fn cmd_plan(p: &Project, env: &str, sel: &Sel, out: Option<&Path>, refresh: bool, flags: &DrivenFlags, impact: Option<Option<&str>>) -> Res {
    // The old side is read first: the plan's link step rebuilds the project.
    let before = match impact {
        Some(from) => Some(super::infra_impact::plan_before(p.root(), &p.infra.contract, from).map_err(Fail::cli)?),
        None => None,
    };
    // The link step first: a plan a function host cannot serve (or any
    // other link refusal) fails before a sandbox or driver is reached.
    let inputs = p.link_inputs(env, sel.inst()).await?;
    let op = if refresh { LiveOp::Read } else { LiveOp::Plan };
    let bound = engine_target_op(p, env, op).await?;
    let imports = p.imports(env, sel.inst())?;
    check_gcp_role_budget(p, env, sel.inst(), &bound, inputs.authority.as_deref()).await?;
    let records = if before.is_some() { inputs.records.clone() } else { Vec::new() };
    let tofu = driven_runner(p, env, bound.run.as_ref(), flags)?;
    let planned = compute_with(p, env, &bound.target, bound.store.as_dyn(), &imports, false, refresh, inputs, sel, tofu.as_ref()).await;
    let planned = match planned {
        Ok(x) => x,
        Err(f) => return Err(with_driven_log(f, tofu.as_ref())),
    };
    let sha = planned.change_sha256.to_hex();
    let builds = image_warnings(p, env, &planned.change_set)?;
    let mut notes = planned.notes.clone();
    notes.extend(builds.iter().cloned());
    let mut j = change_json(&planned.change_set, &sha, &notes);
    if bound.live.is_some() {
        j["live"] = live_json(&bound);
    }
    let mut human = change_human(&planned.change_set, &sha);
    human.push_str(&reach_human(&planned.change_set, &planned.notes));
    human.push_str(&order_human(&planned.notes));
    for w in &builds {
        human.push_str(&format!("Warning: {w}\n"));
    }
    if let Some(before) = &before {
        let (section, text) =
            super::infra_impact::plan_section(p.root(), env, before, &p.infra.contract, p.plan(), &records).map_err(Fail::cli)?;
        j["impact"] = section;
        human.push_str(&text);
    }
    if !p.skipped.is_empty() {
        j["skipped"] = skipped_json(&p.skipped);
        human.push_str(&infra_sandbox::fidelity::render_skipped(&p.skipped));
    }
    if let Some(report) = &planned.cost {
        j["cost"] = cost_json(report);
        human.push_str(&cost_human(report));
    }
    if let Some(path) = out {
        let bytes = planned.change_set.to_canonical_bytes()?;
        write_private(path, &bytes)?;
        j["out"] = json!(path);
        human.push_str(&format!("Wrote {}\n", path.display()));
        // DC14-11: cost.json beside the change set; its SHA-256 is the
        // change set's costSha256.
        if let Some(report) = &planned.cost {
            let cost_path = infra_engine::cost::path_beside(path);
            write_private(&cost_path, &report.to_canonical_bytes().map_err(|e| Fail::new("AXINFRA_CLI", format!("encode cost.json: {e}")))?)?;
            j["costOut"] = json!(cost_path);
            human.push_str(&format!("Wrote {}\n", cost_path.display()));
        }
    }
    if let Some(r) = &tofu {
        for line in r.log() {
            human.push_str(&format!("note: {line}\n"));
        }
        j["drivenLog"] = json!(r.log());
    }
    Ok(Done::ok(j, human))
}

/// The OpenTofu runner for `env`'s driven roots, if the plan has any: the
/// sandbox's emulators in an emulated environment, the roots' own backends
/// in a live one.
fn driven_runner(p: &Project, env: &str, _run: Option<&Running>, flags: &DrivenFlags) -> std::result::Result<Option<infra_terraform::TofuRunner>, Fail> {
    if !infra_driven::has_driven(p.plan()) {
        return Ok(None);
    }
    let mode = p.plan().environment(env).map(|e| e.mode).unwrap_or(PlanMode::Emulated);
    let emulators = if mode == PlanMode::Emulated { Some(infra_driven::emulators(p, env)?) } else { None };
    infra_driven::runner(p, env, mode, flags, emulators)
}

/// A failure with the runner's notes (accepted foreign applies, allowed
/// provisioners) attached.
fn with_driven_log(f: Fail, runner: Option<&infra_terraform::TofuRunner>) -> Fail {
    match runner {
        Some(r) if !r.log().is_empty() => {
            let mut data = if f.data.is_object() { f.data.clone() } else { json!({}) };
            data["drivenLog"] = json!(r.log());
            f.data(data)
        }
        _ => f,
    }
}

/// The cost report as JSON (`axiom-infrastructure-cost/v1`), plus the lines
/// whose prices are not final yet.
pub(super) fn cost_json(report: &infra_model::cost::CostReport) -> Value {
    let mut v = serde_json::to_value(report).unwrap_or(Value::Null);
    let pending: Vec<&str> = not_final(report);
    if !pending.is_empty() {
        v["notFinal"] = json!({"resources": pending, "note": NOT_FINAL_NOTE});
    }
    v
}

/// Axiom Cloud prices are a policy row (0.000000, included in the plan),
/// still waiting for the owner's decision.
pub(super) const NOT_FINAL_NOTE: &str = "Axiom Cloud prices are not final; these lines show the current included-in-plan price of 0.000000";

pub(super) fn not_final(report: &infra_model::cost::CostReport) -> Vec<&str> {
    report.resources.iter().filter(|l| l.provider == Some(infra_model::ProviderKind::AxiomCloud)).map(|l| l.resource.as_str()).collect()
}

/// The cost table for the human output (the report's own totals).
pub(super) fn cost_human(report: &infra_model::cost::CostReport) -> String {
    let mut s = infra_engine::cost::table(report);
    let pending = not_final(report);
    if !pending.is_empty() {
        s.push_str(&format!("  Not final: {} ({NOT_FINAL_NOTE})\n", pending.join(", ")));
    }
    let excluded: BTreeSet<&str> = report.resources.iter().flat_map(|l| l.excluded.iter().map(String::as_str)).collect();
    if !excluded.is_empty() {
        s.push_str(&format!("  Excludes usage-based charges: {}\n", excluded.into_iter().collect::<Vec<_>>().join(", ")));
    }
    s
}

/// `apply`/`destroy` with driven roots: as [`cmd_apply`], with the runner.
#[allow(dead_code)] // kept as a thin helper over cmd_apply_with for non-waiting driven applies
pub(super) async fn cmd_apply_driven(p: &Project, env: &str, change_file: Option<&Path>, flags: &AllowFlags, destroy: bool, driven: &DrivenFlags) -> Res {
    cmd_apply_with(p, env, &Sel::plain(env), change_file, flags, destroy, false, driven).await
}

pub(super) async fn cmd_apply(p: &Project, env: &str, change_file: Option<&Path>, flags: &AllowFlags, destroy: bool) -> Res {
    cmd_apply_with(p, env, &Sel::plain(env), change_file, flags, destroy, false, &DrivenFlags::default()).await
}

/// `apply` with `--wait` (IF9 DC9-13): rows left waiting are polled in this
/// run until they finish or the provider's ceiling passes; `driven_flags`
/// configure the OpenTofu runner of driven roots (IF16); `sel` is the
/// environment or one of its instances (IF14).
#[allow(clippy::too_many_arguments)]
pub(super) async fn cmd_apply_with(
    p: &Project,
    env: &str,
    sel: &Sel,
    change_file: Option<&Path>,
    flags: &AllowFlags,
    destroy: bool,
    wait: bool,
    driven_flags: &DrivenFlags,
) -> Res {
    let class = EnvironmentClass::of(p.declared(env)?, sel.inst());
    // DC8-14: a protected environment applies only a saved change set, whose
    // bytes are what was approved. Refused before any credential is read.
    if class == EnvironmentClass::Protected && (change_file.is_none() || destroy) {
        let what = if destroy { "`destroy` is not available in a protected environment; remove the resources from the source, then" } else { "apply only a saved, approved change set:" };
        return Err(Fail::new(
            "AXINFRA_CHANGE_APPROVAL_REQUIRED",
            format!(
                "`{env}` is protected; {what} run `axiom infra plan --env {env} --out change.json`, approve it with `axiom infra approve --env {env} change.json`, then `axiom infra apply --env {env} --plan change.json`"
            ),
        )
        .exit(exit::APPROVAL));
    }
    // The link step first (refusals before any engine, C12-4); a destroy
    // derives nothing.
    let mut inputs = if destroy { LinkInputs::default() } else { p.link_inputs(env, sel.inst()).await? };
    let bound = engine_target_op(p, env, LiveOp::Apply).await?;
    let (target, run, store, live) = (&bound.target, &bound.run, &bound.store, &bound.live);
    let tofu = driven_runner(p, env, run.as_ref(), driven_flags)?;
    let tofu = tofu.as_ref();
    inputs.package(p, target)?;
    // Part 70 §3.3: an apply holds the sandbox lock, so `up`, `reset`,
    // `down` and `destroy` wait for it (and it waits for them).
    let _sandbox_lock = match &run {
        Some(r) => Some(r.sup.lock(if destroy { "infra destroy" } else { "infra apply" }, &super::infra_sandbox::Stderr)?),
        None => None,
    };
    let plan_doc = p.plan();
    // DC10-18: a workload whose link is behind the applied plan is not rolled out.
    if !destroy {
        let stale = infra_link::stale_links(p.infra(), env, sel.inst()).map_err(Fail::cli)?;
        // No cycle (VERIFY10): refuse only when `infra link` would succeed
        // now; a link that needs this apply's outputs is done by the apply
        // itself (L10-LINK-1).
        let linkable = !stale.is_empty() && relinks(p, env) && link_would_succeed(p, env, sel.inst()).await;
        if !stale.is_empty() && !linkable {
            eprintln!(
                "Note: the link of {} is behind the applied plan and cannot run before this apply; apply links again before rollout.",
                stale.iter().map(|s| s.0.as_str()).collect::<Vec<_>>().join(", ")
            );
        }
        if let Some((w, linked, now)) = stale.first().filter(|_| linkable) {
            let inst_flag = sel.inst().map(|i| format!(" --instance {i}")).unwrap_or_default();
            return Err(Fail::new(
                "AXINFRA_LINK_HOST_MISMATCH",
                format!(
                    "{w} was linked against plan {} but plan {} is applied; run `axiom infra link --env {env}{inst_flag}` before apply{}",
                    &linked[..12.min(linked.len())],
                    &now[..12.min(now.len())],
                    if stale.len() > 1 { format!(" ({} workloads)", stale.len()) } else { String::new() }
                ),
            ));
        }
        // INT10: a version added to an emulated GCP secret since the last
        // apply reaches this apply's launch values (outputs pin it; written
        // again after the apply, which rewrites outputs from state).
        super::infra_seed::refresh_gcp_secret_versions(p, env, sel.inst()).await?;
    }
    // LINK-RELINK: the outputs this apply started from; a post-apply link
    // runs when they moved.
    let outputs_before = std::fs::read(p.instance_dir(env, sel.inst()).join("outputs.json")).ok();
    let imports = p.imports(env, sel.inst())?;
    let cx = EnvContext::new(plan_doc, env, sel.inst())?;
    let (change, notes) = match change_file {
        Some(path) => {
            let bytes = std::fs::read(path).map_err(|e| Fail::new("AXINFRA_CLI", format!("read {}: {e}", path.display())))?;
            let change = ChangeSet::from_canonical_bytes(&bytes)?;
            if change.instance.as_deref() != sel.inst() {
                return Err(Fail::new(
                    infra_engine::codes::CHANGE_STALE,
                    format!(
                        "the change set is for {}, not {}",
                        infra_model::identity::environment_key(&change.environment, change.instance.as_deref()),
                        sel.key
                    ),
                ));
            }
            // The change set's base serial has been seen: a remote store
            // refuses an older object from now on (rollback, S-G3).
            store.note_serial(&cx.env_key, change.state.serial);
            (change, Vec::new())
        }
        None => {
            check_gcp_role_budget(p, env, sel.inst(), &bound, inputs.authority.as_deref()).await?;
            let linked = LinkInputs { authority: inputs.authority.clone(), derived: inputs.derived.clone(), ..Default::default() };
            let planned = compute_with(p, env, target, store.as_dyn(), &imports, destroy, false, linked, sel, tofu).await.map_err(|f| with_driven_log(f, tofu))?;
            (planned.change_set, planned.notes)
        }
    };
    let sha = change.change_sha256()?.to_hex();
    let cx = EnvContext::new(plan_doc, env, sel.inst())?;
    // A protected environment refuses fallback A before anything is applied.
    let builds = if destroy { Vec::new() } else { image_warnings(p, env, &change)? };
    let mut notes = notes;
    notes.extend(builds.iter().cloned());
    let mut base = change_json(&change, &sha, &notes);
    let mut allowed = flags.allowed();
    // DC8-15: in a protected environment the hash is the approval; the
    // switches are ignored, with a warning.
    if class == EnvironmentClass::Protected && !allowed.is_empty() {
        let ignored: Vec<&str> = allowed.iter().filter_map(|c| c.flag()).collect();
        eprintln!("warning: `{env}` is protected; {} ignored (the approved change set decides)", ignored.join(" "));
        base["ignoredFlags"] = json!(ignored);
        allowed.clear();
    }
    // DC8-5: a federated credential makes the run CI even with a terminal.
    // Tests never prompt.
    let federated = live.as_ref().is_some_and(|l| l.federated);
    // `ci run` is always CI (DC14-17).
    let interactive = !sel.ci && !cfg!(test) && std::io::IsTerminal::is_terminal(&std::io::stdin()) && std::env::var_os("CI").is_none() && !federated;
    let run_kind = if interactive { RunKind::Interactive } else { RunKind::Ci };
    base["runKind"] = json!(if run_kind == RunKind::Ci { "ci" } else { "interactive" });
    // DC8-13: the hash approval record comes from the store's signed
    // approvals (protected environments only). In CI, a run whose own
    // identity is the approver's registered principal is that approver
    // (no self-approval).
    let hash_approval = if class == EnvironmentClass::Protected {
        super::infra_approve::stored_approval(p, env, store, &change).map_err(|f| f.data(base.clone()))?
    } else {
        None
    };
    let runner = super::infra_approve::runner(live.as_ref(), hash_approval.as_ref());
    if let Some(a) = &hash_approval {
        base["hashApproval"] = json!({"approver": a.approver, "expiresAt": a.expires_at_unix, "revoked": a.revoked});
    }
    let decision = Decision { change: &change, class: cx.class, run: run_kind, allowed: &allowed, hash_approval: hash_approval.as_ref(), runner: &runner };
    let approved = decide_apply(&decision, &mut || {
        eprint!("{}", change_human(&change, &sha));
        confirm_typed(env)
    })
    .map_err(|f| f.data(base.clone()))?;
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
    if let Some(r) = run {
        let _ = r.sup.set_status(SandboxStatus::Applying, Some(&change.plan_sha256.to_hex()));
    }
    // Producer outputs are read again just before apply: the engine refuses
    // a change set whose imports moved since it was planned.
    let imports = p.imports(env, sel.inst())?;
    // E-D79: the writer lock records the operation.
    let locking = WithOperation { inner: store.as_dyn(), operation: if destroy { "destroy" } else { "apply" } };
    let mut req = ApplyRequest::new(plan_doc, &change, &approved, &locking);
    req.holder = format!("axiom pid {}", std::process::id());
    req.imports = imports.clone();
    // The derived inputs the change set was planned with (schedules); a
    // destroy derives nothing.
    req.derived = if destroy { None } else { inputs.derived.clone() };
    req.images = if destroy { None } else { PackageContexts::new(p, env).inputs(plan_doc)? };
    // IF10 hand-off (CLI10-A): image/package digests, schema digests and
    // site content digests, the same inputs the change set was planned with.
    req.release = if destroy { None } else { with_launch(p, env, sel.inst(), release(p, env, store.as_dyn().read(&cx.env_key)?.as_ref())?).await? };
    req.wait = wait.then(|| WaitPolicy { ceiling_ms: sel.wait_ceiling_ms, ..WaitPolicy::default() });
    req.driven = tofu.map(|r| r as &dyn infra_engine::DrivenRoots);
    // IF14 instances: one clock for the expiry and the approval record; a
    // destroy ends with the list pass (DC14-5, DC14-7).
    if sel.instance.is_some() {
        let now = now()?;
        req.expires_at = match sel.expires_ms {
            Some(ms) if !destroy => Some(infra_engine::instance::add_ms(&now, ms)?),
            _ => None,
        };
        req.now = Some(now);
        req.destroy = destroy;
        base["instance"] = json!({"name": sel.instance, "key": sel.key});
    }
    // IF10 LINK-RELINK (ruling L10-LINK-1): link again inside the apply,
    // with the outputs of the phases before rollout, and roll out with it.
    req.progress = super::infra_rollback::stderr_progress();
    let relinks = !destroy && relinks(p, env);
    if relinks {
        req.relink = Some(relink_hook(p, env, sel.inst(), run.as_ref()));
    }
    if live.is_some() {
        base["live"] = live_json(&bound);
    }
    let summary = match apply(&req, target).await {
        Ok(s) => s,
        Err(e) => {
            if let Some(r) = run {
                let _ = r.sup.set_status(SandboxStatus::Ready, None);
            }
            let fail = with_driven_log(Fail::from(e), tofu);
            if live.is_none() {
                apply_event(p, env, &change, &sha, Some(&fail));
            }
            let mut data = base;
            if let Some(log) = fail.data.get("drivenLog") {
                data["drivenLog"] = log.clone();
            }
            return Err(fail.data(data));
        }
    };
    let results: Vec<Value> = summary
        .results
        .iter()
        .map(|r| {
            let (outcome, detail) = outcome_json(&r.outcome);
            json!({"resource": r.resource, "action": r.action.as_str(), "outcome": outcome, "detail": detail})
        })
        .collect();
    let retained: Vec<String> = summary.results.iter().filter(|r| r.outcome == Outcome::Retained).map(|r| r.resource.clone()).collect();
    let scheduled: Vec<String> =
        summary.results.iter().filter(|r| matches!(r.outcome, Outcome::Scheduled { .. })).map(|r| r.resource.clone()).collect();
    let root_results: Vec<Value> = summary
        .terraform_roots
        .iter()
        .map(|r| {
            let (outcome, detail) = outcome_json(&r.outcome);
            json!({"root": r.root, "outcome": outcome, "detail": detail})
        })
        .collect();
    base["results"] = json!(results);
    base["terraformRootResults"] = json!(root_results);
    if let Some(r) = tofu {
        base["drivenLog"] = json!(r.log());
    }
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
    for r in &summary.terraform_roots {
        let (outcome, detail) = outcome_json(&r.outcome);
        let detail = if detail.is_null() { String::new() } else { format!(" ({})", detail) };
        human.push_str(&format!("  → terraform root {} {outcome}{detail}\n", r.root));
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
    if let Some(c) = &summary.cleanup {
        let (j, h) = cleanup_json(c);
        base["cleanup"] = j;
        human.push_str(&h);
    }
    if let Some(e) = summary.error() {
        if let Some(r) = run {
            let _ = r.sup.set_status(SandboxStatus::Ready, None);
        }
        eprint!("{human}");
        let fail = Fail::new(e.code, e.message);
        if live.is_none() {
            apply_event(p, env, &change, &sha, Some(&fail));
        }
        return Err(fail.data(base));
    }
    if live.is_none() {
        apply_event(p, env, &change, &sha, None);
    }
    // Local servers of resources that have no row any more (retained) stop.
    if live.is_none() {
        let state = store.as_dyn().read(&cx.env_key).ok().flatten();
        match infra_local::stop_unlisted(p.root(), &plan_doc.namespace, &cx.env_key, state.as_ref()).await {
            Ok(stopped) if !stopped.is_empty() => {
                human.push_str(&format!("Stopped local database server(s), data kept: {}\n", stopped.join(", ")));
                base["localStopped"] = json!(stopped);
            }
            Ok(_) => {}
            Err(e) => base["localStopError"] = json!(e.to_string()),
        }
        if let (true, Some(state)) = (run.is_none(), &state) {
            let probes = infra_local::probe_rows(target, &plan_doc.namespace, &cx.env_key, state).await;
            if !probes.is_empty() {
                for pr in &probes {
                    human.push_str(&format!("  probe {} {}\n", pr["resource"].as_str().unwrap_or(""), pr["probe"].as_str().unwrap_or("")));
                }
                base["probes"] = json!(probes);
            }
        }
    }
    // Outputs of the environment, for consumers, the link step and frontend
    // builds; with the attributes read from external and Terraform-owned
    // rows (EXTENG).
    if sel.instance.is_some() {
        // The instance's lifetime, as stored (absent once destroyed).
        match store.as_dyn().read(&cx.env_key) {
            Ok(Some(s)) => {
                base["instance"]["expiresAt"] = json!(s.expires_at);
                base["instance"]["createdAt"] = json!(s.created_at);
                if let Some(exp) = &s.expires_at {
                    human.push_str(&format!("Instance {} expires at {}\n", cx.env_key, exp.as_str()));
                }
            }
            Ok(None) => {
                base["instance"]["stateRemoved"] = json!(true);
                human.push_str(&format!("Instance {} destroyed; its state is removed\n", cx.env_key));
            }
            Err(_) => {}
        }
    }
    match write_outputs_with(p, env, sel.inst(), target, store.as_dyn(), &imports, destroy, &summary.reads) {
        Ok(Some(path)) => {
            base["outputsPath"] = json!(path);
            human.push_str(&format!("Outputs: {}\n", path.display()));
        }
        Ok(None) => {}
        Err(f) => {
            if let Some(r) = run {
                let _ = r.sup.set_status(SandboxStatus::Ready, None);
            }
            return Err(f.data(base));
        }
    }
    // INT10: an emulated GCP environment pins its secrets' latest versions
    // (no seeds there; AIN342 asks for a version, then apply and link).
    if !destroy {
        if let Err(f) = super::infra_seed::refresh_gcp_secret_versions(p, env, sel.inst()).await {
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
    let driven_fidelity = tofu.map(|r| r.driven_fidelity()).unwrap_or_default();
    // IF12 C12-9: a GCP-only emulated environment has no supervised engine,
    // but its substituted function workloads still get a fidelity report.
    if run.is_none() && live.is_none() && !infra_functions::substituted(target, p.plan()).is_empty() {
        match fidelity_report(p, env, sel.inst(), target, None, driven_fidelity.clone()).await {
            Ok((j, h)) => {
                base["fidelity"] = j;
                human.push_str(&h);
            }
            Err(f) => base["fidelityError"] = json!(f.message),
        }
    } else if run.is_none() && !driven_fidelity.is_empty() {
        // IF16: an emulated environment with driven roots and no AWS sandbox
        // (a GCP emulator): the report has the driven entries only.
        match driven_only_fidelity(p, env, driven_fidelity.clone()) {
            Ok((j, h)) => {
                base["fidelity"] = j;
                human.push_str(&h);
            }
            Err(f) => base["fidelityError"] = json!(f.message),
        }
    }
    if let Some(r) = run {
        let _ = r.sup.set_status(SandboxStatus::Applied, Some(&change.plan_sha256.to_hex()));
        match fidelity_report(p, env, sel.inst(), target, Some(r), driven_fidelity).await {
            Ok((j, h)) => {
                base["fidelity"] = j;
                human.push_str(&h);
            }
            Err(f) => base["fidelityError"] = json!(f.message),
        }
        // Seeds of resources this apply created (IF5 DC5-16), scoped to
        // the applied environment or template instance.
        if !destroy {
            let seeded = super::infra_seed::load(p, env, sel.inst(), r.record.endpoint(), &r.record.region, &r.deployer, &super::infra_seed::Scope::New).await;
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
            if let Err(f) = super::infra_seed::refresh_secret_versions(p, env, sel.inst(), r.record.endpoint(), &r.record.region, &r.deployer).await {
                base["secretVersionsError"] = json!(f.message);
            }
        }
    }
    if relinks {
        let after = std::fs::read(p.instance_dir(env, sel.inst()).join("outputs.json")).ok();
        let stale = infra_link::stale_links(p.infra(), env, sel.inst()).map(|v| !v.is_empty()).unwrap_or(true);
        if after != outputs_before || stale {
            let inst_flag = sel.inst().map(|i| format!(" --instance {i}")).unwrap_or_default();
            match post_apply_relink(p, env, sel.inst()).await {
                Ok(done) => {
                    base["linkedAfterApply"] = json!({"linked": done.linked, "refused": done.refused});
                    for r in &done.refused {
                        human.push_str(&format!("Warning: link after apply refused {r}; run `axiom infra link --env {env}{inst_flag}` once it is fixed\n"));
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

/// What decides whether a change set may be applied (C8-9).
pub(super) struct Decision<'a> {
    pub(super) change: &'a ChangeSet,
    pub(super) class: EnvironmentClass,
    pub(super) run: RunKind,
    /// Risk classes whose switch counts (cleared in protected environments).
    pub(super) allowed: &'a BTreeSet<RiskClass>,
    pub(super) hash_approval: Option<&'a infra_engine::HashApproval>,
    pub(super) runner: &'a str,
}

/// The D4 table for `apply` (part 50 §4.2): automatic in emulated
/// environments; in staging the switches, or (a person at a terminal) the
/// typed environment name that `confirm` asks for; in protected ones the
/// hash approval only. Refusals exit 4.
pub(super) fn decide_apply(d: &Decision<'_>, confirm: &mut dyn FnMut() -> std::result::Result<bool, Fail>) -> std::result::Result<infra_engine::Approved, Fail> {
    let input = |confirmed: bool| ApprovalInput {
        change: d.change,
        class: d.class,
        run: d.run,
        flags: d.allowed,
        confirmed,
        hash_approval: d.hash_approval,
        runner: d.runner,
        now_unix: infra_sandbox::util::unix_now(),
    };
    let mut decision = decide(&input(false));
    // DC8-14: staging asks a person at a terminal to type the environment name.
    if matches!(decision, ApprovalDecision::NeedsConfirmation { .. }) && d.run == RunKind::Interactive && d.class == EnvironmentClass::Staging && confirm()? {
        decision = decide(&input(true));
    }
    match decision {
        ApprovalDecision::Approved(a) => Ok(a),
        ApprovalDecision::NeedsConfirmation { risks } => Err(Fail::new(
            "AXINFRA_CHANGE_APPROVAL_REQUIRED",
            format!("the change set has {} flagged risk(s) and the environment name was not typed; nothing was applied", risks.len()),
        )
        .exit(exit::APPROVAL)),
        ApprovalDecision::Refused(e) => Err(Fail::from(e).exit(exit::APPROVAL)),
    }
}

/// DC8-14: a person at a terminal confirms a staging change set by typing
/// the environment's name. Anything else leaves it unapproved.
pub(super) fn confirm_typed(env: &str) -> std::result::Result<bool, Fail> {
    eprint!("Type the environment name `{env}` to apply this change set: ");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).map_err(|e| Fail::new("AXINFRA_CLI", format!("read the confirmation: {e}")))?;
    Ok(line.trim() == env)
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
            // IF12 Pub/Sub push to a function (DC12-10): the audience is the function's
            // service URL (the GCP workload row's `url`), the token signer its derived push
            // service account (the row's `pushServiceAccount` member, by email).
            V::PushAudience { workload } => attr(workload, "url"),
            V::PushServiceAccount { workload } => row(workload).and_then(|r| {
                r.members
                    .iter()
                    .find(|m| m.role == infra_model::state::MemberRole::PushServiceAccount)
                    .map(|m| m.native_name.clone())
                    .filter(|v| !v.is_empty())
            }),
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
    let store = p.store()?;
    write_outputs_with(p, env, None, target, &store, imports, destroy, &BTreeMap::new())
}

/// [`write_outputs`] from any store, with the attributes an apply read from
/// rows it keeps no state for (`ApplySummary::reads`).
#[allow(clippy::too_many_arguments)]
pub(super) fn write_outputs_with(
    p: &Project,
    env: &str,
    instance: Option<&str>,
    target: &Target,
    store: &dyn StateStore,
    imports: &[ImportedOutputs],
    destroy: bool,
    reads: &BTreeMap<String, infra_model::driver::Attributes>,
) -> std::result::Result<Option<PathBuf>, Fail> {
    let cx = EnvContext::new(p.plan(), env, instance)?;
    let path = p.instance_dir(env, instance).join("outputs.json");
    let state = store.read(&cx.env_key)?;
    let empty = state.as_ref().is_none_or(|s| s.resources.is_empty());
    let approved = p.instance_dir(env, instance).join(infra_link::APPROVED_FILE);
    if destroy && empty {
        for f in [&path, &approved] {
            match std::fs::remove_file(f) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(Fail::new("AXINFRA_CLI", format!("remove {}: {e}", f.display()))),
            }
        }
        return Ok(None);
    }
    let Some(state) = state else { return Ok(None) };
    let outputs: Outputs = infra_engine::outputs::outputs_with_reads(p.plan(), &state, target, imports, reads)?;
    let bytes = Document::to_canonical_bytes(&outputs)?;
    // A live link reads the approved authority beside the outputs, so it
    // needs no credential (IF8 DC8-1).
    if state.mode == PlanMode::Live {
        let file = infra_link::ApprovedFile {
            format: infra_link::APPROVED_FORMAT.into(),
            namespace: state.namespace.clone(),
            environment: state.environment.clone(),
            state: infra_model::change::StateSerialRef { lineage: state.lineage.clone(), serial: state.serial },
            approved_authority: state.approved_authority.clone(),
        };
        let mut a = serde_json::to_vec_pretty(&file).map_err(|e| Fail::new("AXINFRA_CLI", format!("encode {}: {e}", approved.display())))?;
        a.push(b'\n');
        write_private(&approved, &a)?;
    }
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
pub(super) async fn fidelity_report(
    p: &Project,
    env: &str,
    instance: Option<&str>,
    target: &Target,
    run: Option<&Running>,
    driven: Vec<infra_model::fidelity::TerraformDrivenFidelity>,
) -> std::result::Result<(Value, String), Fail> {
    let plan_doc = p.plan();
    let cx = EnvContext::new(plan_doc, env, instance)?;
    let store = p.store()?;
    // IF12 DC12-17: function workloads the sandbox runs as local processes.
    let functions = infra_functions::substituted(target, plan_doc);
    let state = store.read(&cx.env_key)?;
    if state.is_none() && functions.is_empty() {
        return Ok((Value::Null, String::new()));
    }
    let rows = state.as_ref().map(|s| s.resources.as_slice()).unwrap_or_default();
    let mut resources = functions;
    let mut saas = Vec::new();
    for row in rows {
        // IF17: SaaS rows have no emulator engine; they are listed with their
        // sandbox class instead (Stripe: vendor test mode, fake only here).
        if let Some(v) = super::infra_saas::vendor(row.provider_kind) {
            let class = infra_sandbox::classes::saas_class(row.provider_kind).map(|c| c.as_str()).unwrap_or("unsupported");
            saas.push(json!({"resource": row.id, "provider": v.id(), "class": class}));
            continue;
        }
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
    let engines = run
        .map(|run| {
            let rec = &run.record;
            vec![EngineInput {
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
            }]
        })
        .unwrap_or_default();
    let input = ReportInput {
        environment: env.into(),
        mode: SandboxMode::Local,
        plan_sha256: Document::sha256(plan_doc)?.to_hex(),
        generated_at: infra_sandbox::util::now_rfc3339(),
        permissions: Permissions::Enforced,
        docker: false,
        engines,
        resources,
        terraform: p.infra.terraform_fidelity.clone(),
    };
    let mut report = fidelity::build(&input)?;
    let path = match run {
        Some(run) => run.sup.paths.fidelity(),
        None => p.supervisor(env).paths.fidelity(),
    };
    // IF16: without new driven entries (a probe-only report from `sandbox
    // up`), keep the ones the last apply recorded.
    let driven = if driven.is_empty() { previous_driven(&path) } else { driven };
    fidelity::add_terraform_driven(&mut report, driven)?;
    let bytes = fidelity::canonical_bytes(&report)?;
    write_private(&path, &bytes)?;
    let mut human = fidelity::render_human(&report, &|_| "AWS emulator");
    human.push_str(&fidelity::render_skipped(&p.skipped));
    let j = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
    // The emulator's own cell where the sandbox stands in for it (C12-9: the GCP
    // emulator cannot run functions).
    let emulator: serde_json::Map<String, Value> = infra_functions::classes(&infra_functions::substituted(target, plan_doc))
        .into_iter()
        .filter_map(|(r, _, e)| e.map(|e| (r, json!(e))))
        .collect();
    let mut out = json!({"path": path, "healthy": report.healthy(), "report": j, "emulatorClasses": emulator});
    if !saas.is_empty() {
        out["saas"] = json!(saas);
    }
    if !p.skipped.is_empty() {
        out["skipped"] = skipped_json(&p.skipped);
    }
    Ok((out, format!("{human}\n")))
}

/// The `terraformDriven` entries of the fidelity report at `path`, if any.
fn previous_driven(path: &Path) -> Vec<infra_model::fidelity::TerraformDrivenFidelity> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.get("terraformDriven").cloned())
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

/// The fidelity report of an emulated environment whose only sandbox use is
/// driven roots against the GCP emulator: no engine record, the
/// `terraformDriven` entries.
fn driven_only_fidelity(p: &Project, env: &str, driven: Vec<infra_model::fidelity::TerraformDrivenFidelity>) -> std::result::Result<(Value, String), Fail> {
    let input = ReportInput {
        environment: env.into(),
        mode: SandboxMode::Local,
        plan_sha256: Document::sha256(p.plan())?.to_hex(),
        generated_at: infra_sandbox::util::now_rfc3339(),
        permissions: Permissions::NotEnforced,
        docker: false,
        engines: vec![],
        resources: vec![],
        terraform: p.infra.terraform_fidelity.clone(),
    };
    let mut report = fidelity::build(&input)?;
    fidelity::add_terraform_driven(&mut report, driven)?;
    let bytes = fidelity::canonical_bytes(&report)?;
    let path = p.supervisor(env).paths.fidelity();
    write_private(&path, &bytes)?;
    let human = fidelity::render_human(&report, &|_| "GCP emulator");
    let j = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
    Ok((json!({"path": path, "healthy": report.healthy(), "report": j}), format!("{human}\n")))
}

/// IF17 SP-8: `liveOnly` rows omitted from an emulated environment.
fn skipped_json(skipped: &[infra_sandbox::fidelity::SkippedResource]) -> Value {
    json!(skipped
        .iter()
        .map(|s| json!({"resource": s.resource, "nativeType": s.native_type, "reason": infra_sandbox::classes::SKIPPED_LIVE_ONLY}))
        .collect::<Vec<_>>())
}

/// `(outcome word, detail)` of one apply outcome.
fn outcome_json(o: &Outcome) -> (&'static str, Value) {
    match o {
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
        Outcome::Waiting { reason: WaitReason::InProgress { operation, message } } => ("waiting", json!({"operation": operation, "message": message})),
        Outcome::Blocked { blocked_by } => ("blocked", json!({"blockedBy": blocked_by})),
    }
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
fn relink_hook(p: &Project, env: &str, instance: Option<&str>, run: Option<&Running>) -> infra_engine::apply::RelinkHook {
    let root = p.infra().root.clone();
    let env = env.to_owned();
    let instance = instance.map(str::to_owned);
    let aws = run.map(|r| (r.record.endpoint(), r.record.region.clone(), r.deployer.clone()));
    let handle = tokio::runtime::Handle::current();
    std::sync::Arc::new(move |outputs: Outputs| -> infra_engine::apply::RelinkFuture {
        let (root, env, instance, aws, handle) = (root.clone(), env.clone(), instance.clone(), aws.clone(), handle.clone());
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                handle.block_on(async move {
                    let dir = infra_link::environment_dir(&root, &env, instance.as_deref());
                    let bytes = Document::to_canonical_bytes(&outputs).map_err(|e| format!("outputs: {e}"))?;
                    write_private(&dir.join("outputs.json"), &bytes).map_err(|f| f.message)?;
                    let p = Project::load(&root).map_err(|f| f.message)?;
                    if let Some((endpoint, region, deployer)) = &aws {
                        super::infra_seed::refresh_secret_versions(&p, &env, instance.as_deref(), endpoint.clone(), region, deployer)
                            .await
                            .map_err(|f| f.message)?;
                    }
                    super::infra_seed::refresh_gcp_secret_versions(&p, &env, instance.as_deref()).await.map_err(|f| f.message)?;
                    let outputs = infra_link::read_outputs(&dir).map_err(|e| format!("{e:#}"))?.ok_or("outputs.json is missing")?;
                    let done = infra_link::relink_environment(&root, &env, instance.as_deref(), &outputs).await.map_err(|e| format!("{e:#}"))?;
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

/// Would `axiom infra link --env <env> [--instance <inst>]` succeed now (every
/// declared workload links with the environment/instance's current outputs)? Writes nothing.
async fn link_would_succeed(p: &Project, env: &str, instance: Option<&str>) -> bool {
    let Ok(Some(outputs)) = infra_link::read_outputs(&p.instance_dir(env, instance)) else { return false };
    matches!(infra_link::relink_environment_with(&p.infra().root, env, instance, &outputs, false).await, Ok(d) if d.refused.is_empty())
}

/// The link after an apply (ruling L10-LINK-1), with the outputs it wrote.
async fn post_apply_relink(p: &Project, env: &str, instance: Option<&str>) -> anyhow::Result<infra_link::Relinked> {
    let Some(outputs) = infra_link::read_outputs(&p.instance_dir(env, instance))? else { return Ok(infra_link::Relinked::default()) };
    infra_link::relink_environment(&p.infra().root, env, instance, &outputs).await
}

/// IF10 launch hand-off (CLI10-B): `release` with each container
/// workload's launch configuration ([`infra_link::launch_configurations`]),
/// when the environment's outputs give every value.
pub(super) async fn with_launch(p: &Project, env: &str, instance: Option<&str>, release: Option<Release>) -> std::result::Result<Option<Release>, Fail> {
    let (launch, concurrency) = infra_link::launch_and_concurrency(&p.infra, env, instance).await.map_err(Fail::cli)?;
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
        Self { dir: p.instance_dir(env, None).join("images") }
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

async fn cmd_drift(p: &Project, env: &str, sel: &Sel) -> Res {
    let bound = engine_target(p, env).await?;
    let target = &bound.target;
    let cx = EnvContext::new(p.plan(), env, sel.inst())?;
    let Some(state) = bound.store.as_dyn().read(&cx.env_key)? else {
        return Ok(Done::ok(json!({"environment": env, "entries": [], "rows": 0, "note": "no state yet"}), format!("No state for `{env}`; nothing to compare")));
    };
    // Derived rows (schedules, delivery record stores) are compared like
    // declared ones.
    let derived = p.link_inputs(env, sel.inst()).await?.derived;
    // IF9: the derived network rows and wiring (ENG9-NET), and the image
    // rows kept from state, exactly as plan and apply build the context.
    let cx = cx.with_networks(target)?.with_derived(derived.as_deref(), &state)?.with_images(target, None, &state)?;
    let report = drift(&cx, &state, target, 1).await?;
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

fn cmd_outputs(p: &Project, env: &str, sel: &Sel) -> Res {
    // Live environments too: the outputs file of the last apply (DC8-1).
    p.declared(env)?;
    let dir = p.instance_dir(env, sel.inst());
    let Some(outputs) = infra_link::read_outputs(&dir).map_err(Fail::cli)? else {
        let flag = sel.inst().map(|i| format!(" --instance {i}")).unwrap_or_default();
        return Err(Fail::new("AXINFRA_OUTPUTS_MISSING", format!("`{}` has no outputs yet; run `axiom infra apply --env {env}{flag}`", sel.key)));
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
/// Ids of `notification` rows whose `status` attribute is
/// `awaitingConfirmation` (an in-progress state, not a failure), less those
/// the sandbox's sink has confirmed since: the attribute is recorded at
/// apply time, often before the sink confirms, so `sink` (the sink's
/// records) is the fresher answer.
pub(super) fn awaiting_confirmation(rows: &[infra_model::state::StateRow], sink: &[super::infra_notify_sink::Record]) -> Vec<String> {
    use infra_model::value::TypedValue;
    let attr = |r: &infra_model::state::StateRow, name: &str| {
        r.attributes.iter().find(|a| a.name == name).and_then(|a| match &a.value {
            TypedValue::String(s) => Some(s.clone()),
            _ => None,
        })
    };
    rows.iter()
        .filter(|r| r.kind == ResourceKind::Notification)
        .filter(|r| attr(r, "status").as_deref() == Some("awaitingConfirmation"))
        .filter(|r| {
            let name = r.id.strip_prefix("notification.").unwrap_or(&r.id);
            let topic = r.native_ids.get("arn").cloned().or_else(|| attr(r, "id"));
            !super::infra_notify_sink::sink_confirmed(sink, name, topic.as_deref())
        })
        .map(|r| r.id.clone())
        .collect()
}

async fn cmd_status(p: &Project, named: Option<&str>, instance: Option<&str>) -> Res {
    let plan_doc = p.plan();
    let names: Vec<String> = match (named, instance) {
        (_, Some(i)) => {
            // `--instance` names one instance of one template (AIN228).
            let env = p.environment(named)?;
            p.declared(&env)?.select_instance(Some(i)).map_err(selection_fail)?;
            vec![env]
        }
        (Some(_), None) => vec![p.environment(named)?],
        (None, None) => plan_doc.environments.iter().map(|e| e.name.clone()).collect(),
    };
    let plan_sha = Document::sha256(plan_doc)?;
    // Read-only: no state folder is created for a project never applied.
    let store = if p.root().join(".axiom/infrastructure/state").is_dir() { Some(p.store()?) } else { None };
    let mut rows = Vec::new();
    let mut human = format!("{} (plan {}):\n", plan_doc.namespace, &plan_sha.to_hex()[..12]);
    for name in &names {
        let e = plan_doc.environment(name).ok_or_else(|| Fail::new("AIN310", format!("environment `{name}` is not declared")))?;
        let mode = if e.mode == PlanMode::Emulated { "emulated" } else { "live" };
        let inst = instance.filter(|_| e.instances.is_some());
        if e.mode != PlanMode::Emulated {
            // Reads no credential: the configured store and the outputs of
            // the last apply. `plan --env` reads the state itself.
            let (kind, row) = p.state_config(name);
            let location = row.and_then(|r| r.bucket.as_ref().map(|b| format!("{b}/{}", r.prefix.clone().unwrap_or_default())));
            let outputs = p.instance_dir(name, inst).join("outputs.json");
            let protected = e.protected;
            rows.push(json!({"environment": name, "mode": mode, "protected": protected, "state": Value::Null,
                             "store": {"kind": kind.as_str(), "location": location}, "outputs": outputs.is_file().then_some(&outputs)}));
            let store_text = match &location {
                Some(l) => format!("{} store {l}", kind.as_str()),
                None => format!("{} store", kind.as_str()),
            };
            let outputs_text = if outputs.is_file() { "outputs written" } else { "no outputs yet" };
            human.push_str(&format!("  {name:<12} live{}  {store_text}; {outputs_text}; run `axiom infra plan --env {name}` to read its state\n", if protected { ", protected" } else { "" }));
            continue;
        }
        // An instance template without `--instance`: its instances (IF14).
        if let (Some(t), None) = (&e.instances, inst) {
            let now = now()?;
            let listed = match &store {
                Some(store) => infra_engine::instance::list(store, name, &now, false)?,
                None => Vec::new(),
            };
            let expired = listed.iter().filter(|s| s.expired).count();
            rows.push(json!({"environment": name, "mode": mode, "template": template_json(t),
                             "instances": listed.iter().map(instance_json).collect::<Vec<_>>()}));
            human.push_str(&format!("  {name:<12} {mode}  instance template, {} instance(s), {expired} expired\n", listed.len()));
            for i in &listed {
                human.push_str(&format!("    {}\n", instance_line(i)));
            }
            continue;
        }
        let cx = EnvContext::new(plan_doc, name, inst)?;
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
        // A notification whose receiver has not confirmed yet (IF11, AWS-D56).
        // The sink's confirmations are read fresh (local file, no cloud call).
        let sink_records = super::infra_notify_sink::read_records(&super::infra_sandbox::sandbox_paths(p.root(), name).root);
        let awaiting: Vec<String> = state.as_ref().map(|s| awaiting_confirmation(&s.resources, &sink_records)).unwrap_or_default();
        // Rows waiting for an outside validation (a certificate's or a
        // domain's DNS record), and rows not applied yet because they wait on
        // one (IF9 DC9-13, IF17 SAAS-AWAIT).
        let awaiting_validation: Vec<&str> =
            state.iter().flat_map(|s| s.resources.iter()).filter(|r| r.status == ResourceStatus::AwaitingValidation).map(|r| r.id.as_str()).collect();
        let blocked: Vec<Value> = state
            .iter()
            .flat_map(|s| s.resources.iter())
            .filter(|r| !r.blocked_by.is_empty())
            .map(|r| json!({"resource": r.id, "blockedBy": r.blocked_by}))
            .collect();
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
        let outputs = p.instance_dir(name, inst).join("outputs.json");
        let instance_info = inst.map(|i| {
            let expired = state.as_ref().and_then(|s| s.expires_at.as_ref()).zip(now().ok()).is_some_and(|(e, n)| e <= &n);
            json!({"name": i, "key": cx.env_key, "expiresAt": state.as_ref().and_then(|s| s.expires_at.clone()),
                   "createdAt": state.as_ref().and_then(|s| s.created_at.clone()), "expired": expired})
        });
        rows.push(json!({
            "environment": name,
            "instance": instance_info,
            "mode": mode,
            "state": state.as_ref().map(|s| json!({"serial": s.serial.0.to_string(), "rows": s.resources.len(), "byStatus": counts,
                                                    "lastPlanSha256": s.last_plan_sha256.map(|d| d.to_hex()),
                                                    "lastChangeSha256": s.last_change_sha256.map(|d| d.to_hex())})),
            "planApplied": current,
            "interrupted": interrupted,
            "awaitingConfirmation": awaiting,
            "awaitingValidation": awaiting_validation,
            "blocked": blocked,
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
        let label = match inst {
            Some(_) => cx.env_key.clone(),
            None => name.clone(),
        };
        let expiry_text = match state.as_ref().and_then(|s| s.expires_at.as_ref()) {
            Some(e) => format!("; expires {}", e.as_str()),
            None => String::new(),
        };
        let validation_text = if awaiting_validation.is_empty() {
            String::new()
        } else {
            format!("; awaiting validation: {} (the next apply checks again)", awaiting_validation.join(", "))
        };
        human.push_str(&format!("  {label:<12} emulated  {state_text}{plan_text}{validation_text}{expiry_text}; {sandbox_text}\n"));
        for id in &awaiting {
            human.push_str(&format!("    {id}: awaitingConfirmation (the receiver has not confirmed the subscription yet)\n"));
        }
    }
    Ok(Done::ok(json!({"namespace": plan_doc.namespace, "planSha256": plan_sha.to_hex(), "environments": rows}), human))
}

/// An instance template's limits for JSON output.
pub(super) fn template_json(t: &infra_model::plan::InstanceTemplate) -> Value {
    json!({"maxAgeHours": t.max_age_ms / 3_600_000, "max": t.max})
}

/// One row of an instance listing.
pub(super) fn instance_json(i: &infra_engine::instance::InstanceStatus) -> Value {
    serde_json::to_value(i).unwrap_or(Value::Null)
}

/// One instance in words.
pub(super) fn instance_line(i: &infra_engine::instance::InstanceStatus) -> String {
    let s = &i.summary;
    let expires = s.expires_at.as_ref().map(|t| t.as_str().to_owned()).unwrap_or_else(|| "?".into());
    format!("{:<28} serial {:<4} expires {expires}{}", s.key, s.serial.0, if i.expired { " (expired)" } else { "" })
}

/// The destroy list pass of an instance (DC14-7) as JSON and text: what was
/// listed, the orphans deleted, deletions scheduled, and anything left.
pub(super) fn cleanup_json(c: &infra_engine::instance::CleanupReport) -> (Value, String) {
    let found = |f: &infra_engine::instance::Found| {
        json!({"provider": f.provider, "kind": f.identity.kind.as_str(), "physicalName": f.identity.physical_name})
    };
    let j = json!({
        "listed": c.listed.iter().map(|(p, k)| json!({"provider": p, "kind": k})).collect::<Vec<_>>(),
        "deleted": c.deleted.iter().map(found).collect::<Vec<_>>(),
        "scheduled": c.scheduled.iter().map(|(f, until)| { let mut v = found(f); v["until"] = json!(until); v }).collect::<Vec<_>>(),
        "leftover": c.leftover.iter().map(found).collect::<Vec<_>>(),
        "error": c.error.as_ref().map(|e| json!({"code": e.code, "message": e.message})),
        "clean": c.is_clean(),
        "stateRemoved": c.state_removed,
    });
    let mut h = format!("List pass: {} listing(s)", c.listed.len());
    if !c.deleted.is_empty() {
        h.push_str(&format!(", deleted {} resource(s) with no state row ({})", c.deleted.len(), c.deleted.iter().map(|f| f.identity.physical_name.as_str()).collect::<Vec<_>>().join(", ")));
    }
    if !c.scheduled.is_empty() {
        h.push_str(&format!(", {} deletion(s) scheduled", c.scheduled.len()));
    }
    if c.is_clean() {
        h.push_str("; 0 resources left");
    } else {
        h.push_str(&format!("; LEFT: {}", c.leftover.iter().map(|f| format!("{} {}", f.identity.kind.as_str(), f.identity.physical_name)).collect::<Vec<_>>().join(", ")));
    }
    h.push('\n');
    (j, h)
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
        let f = hosted_target(&p, "sandbox", HOSTED_ENDPOINT, "us-east-1", &none).expect_err("no token");
        assert_eq!(f.code, "AXINFRA_SANDBOX_NOT_READY", "{}", f.message);
        for (token, expiry) in [("", exp.as_str()), (CANARY, "not-a-time")] {
            let c = HostedCredentials { aws: &key, gcp: Some((token, expiry)) };
            let f = hosted_target(&p, "sandbox", HOSTED_ENDPOINT, "us-east-1", &c).expect_err("refused");
            assert_eq!(f.code, "AXINFRA_SANDBOX_NOT_READY", "{}", f.message);
            assert!(!f.message.contains(CANARY));
        }
        let c = HostedCredentials { aws: &key, gcp: Some((CANARY, exp.as_str())) };
        let f = hosted_target(&p, "sandbox", "http://127.0.0.1:4588", "us-east-1", &c).expect_err("loopback is not hosted");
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

    /// C8-10: sandbox-only commands refuse a live environment with the
    /// permanent code, before any credential lookup (an `AWS_PROFILE` naming a
    /// missing profile is never read).
    #[test]
    fn sandbox_only_commands_refuse_live_with_the_permanent_code() {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path(), SOURCE);
        let p = Project::load(dir.path()).unwrap_or_else(|f| panic!("{}", f.message));
        let fail = p.emulated("production").expect_err("refused");
        assert_eq!(fail.code, EMULATED_ONLY, "{}", fail.message);
        assert!(!fail.message.contains("later release") && !fail.message.contains("profile"), "{}", fail.message);
        assert!(p.emulated("dev").is_ok());
        assert!(!dir.path().join(".axiom/infrastructure").exists(), "a refusal writes nothing");
    }

    /// DC8-6: a live environment with no `[state]` row uses the Axiom Cloud
    /// store (wired at INT8). The store opens only after the providers'
    /// credentials and account guard (DC8-2), so with no credential the
    /// command stops at the credential chain, and nothing is written.
    #[tokio::test]
    async fn live_cloud_store_opens_only_after_the_credential_chain() {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path(), SOURCE);
        for command in [
            EngineCommand::Plan { env: Some("production"), out: None, refresh: false, driven: &DrivenFlags::default(), impact: false, impact_from: None },
            EngineCommand::Apply { env: Some("production"), plan: None, allow: AllowFlags::default(), wait: false, driven: &DrivenFlags::default() },
            EngineCommand::Drift { env: Some("production") },
        ] {
            let name = command.name();
            let fail = dispatch(dir.path(), command).await.err().unwrap_or_else(|| panic!("{name} must fail"));
            assert_eq!(fail.code, creds::CREDENTIALS, "{name}: {}", fail.message);
        }
        assert!(!dir.path().join(".axiom/infrastructure").exists(), "a refusal writes nothing");
    }

    /// DC8-14: a protected environment applies only a saved change set;
    /// refused (exit 4) before any credential is read.
    #[tokio::test]
    async fn protected_apply_needs_a_saved_change_set() {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path(), &SOURCE.replace("environment production(mode: EnvironmentMode.live)", "environment production(mode: EnvironmentMode.live, protected: true)"));
        for command in [
            EngineCommand::Apply { env: Some("production"), plan: None, allow: AllowFlags { allow_destroy: true, ..Default::default() }, wait: false, driven: &DrivenFlags::default() },
            EngineCommand::Destroy { env: Some("production"), allow: AllowFlags::default(), driven: &DrivenFlags::default() },
        ] {
            let name = command.name();
            let fail = dispatch(dir.path(), command).await.err().unwrap_or_else(|| panic!("{name} must fail"));
            assert_eq!(fail.code, "AXINFRA_CHANGE_APPROVAL_REQUIRED", "{name}: {}", fail.message);
            assert_eq!(fail.exit, exit::APPROVAL);
            assert!(fail.message.contains("--out change.json") && fail.message.contains("axiom infra approve"), "{}", fail.message);
        }
    }

    /// `outputs` and `status` work for a live environment without credentials.
    #[tokio::test]
    async fn outputs_and_status_of_a_live_environment() {
        let dir = tempfile::tempdir().unwrap();
        live_project(dir.path(), LIVE_EMPTY);
        let fail = dispatch(dir.path(), EngineCommand::Outputs { env: Some("production") }).await.err().expect("no outputs yet");
        assert_eq!(fail.code, "AXINFRA_OUTPUTS_MISSING", "{}", fail.message);
        let done = dispatch(dir.path(), EngineCommand::Status { env: Some("production") }).await.unwrap_or_else(fail_done);
        let row = &done.json["environments"][0];
        assert_eq!(row["mode"], "live");
        assert_eq!(row["store"]["kind"], "bucket");
        assert_eq!(row["store"]["location"], "acme-infra-state/shop/");
    }

    const ACCOUNT: &str = "123456789012";
    /// A live AWS project with one bucket and a bucket state store. A fresh
    /// plan (no state, no refresh, no adoption) reads nothing from the cloud.
    const LIVE_EMPTY: &str = "project(id: \"fixture.live\", version: \"0.1.0\")\n\
        provider cloud(kind: ProviderKind.aws, default: true)\n\
        parameter account(type: String)\n\
        bucket files()\n\
        environment dev(mode: EnvironmentMode.emulated)\n\
        environment production(mode: EnvironmentMode.live) {\n  parameter account(value: \"123456789012\")\n  provider cloud(region: \"eu-west-1\", account: Parameters.account)\n}\n";

    fn live_project(dir: &Path, source: &str) {
        std::fs::write(
            dir.join("AxiomDeps.toml"),
            "type = \"infrastructure\"\ntargets = [\"server\"]\n\n[state.production]\nstore = \"bucket\"\nprovider = \"cloud\"\nbucket = \"acme-infra-state\"\nprefix = \"shop/\"\n\
             key = \"arn:aws:kms:eu-west-1:123456789012:key/1234abcd-12ab-34cd-56ef-1234567890ab\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("main.acore"), source).unwrap();
    }

    fn fail_done(f: Fail) -> Done {
        panic!("{}: {}", f.code, f.message)
    }

    /// Keys in a test environment whose HOME holds no AWS or gcloud files.
    fn live_env(home: &Path, extra: &[(&str, &str)]) -> LiveEnv {
        let h = home.display().to_string();
        let mut v: Vec<(String, String)> = vec![
            ("HOME".into(), h.clone()),
            ("AWS_CONFIG_FILE".into(), format!("{h}/none")),
            ("AWS_SHARED_CREDENTIALS_FILE".into(), format!("{h}/none")),
            ("AWS_EC2_METADATA_DISABLED".into(), "true".into()),
            ("AWS_ACCESS_KEY_ID".into(), "AKIAIOSFODNN7EXAMPLE".into()),
            ("AWS_SECRET_ACCESS_KEY".into(), "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into()),
        ];
        v.extend(extra.iter().map(|(k, x)| (k.to_string(), x.to_string())));
        LiveEnv::from_pairs(v)
    }

    /// C8-12: an endpoint override with a live environment is refused before
    /// any credential is read (the environment holds none of its own here,
    /// so a later step would fail with another code).
    #[tokio::test]
    async fn live_endpoint_override_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        live_project(dir.path(), LIVE_EMPTY);
        for var in ["AWS_ENDPOINT_URL", "AWS_ENDPOINT_URL_S3", "AXIOM_INFRA_GCP_ENDPOINT"] {
            test_live(LiveEnv::from_pairs([(var, "http://127.0.0.1:4566")]), GuardEndpoints::public(), None);
            let fail = dispatch(dir.path(), EngineCommand::Plan { env: Some("production"), out: None, refresh: false, driven: &DrivenFlags::default(), impact: false, impact_from: None }).await.err().expect("refused");
            assert_eq!(fail.code, creds::ENDPOINT_OVERRIDE, "{var}: {}", fail.message);
        }
        // No credential at all is a credential error once no override is set.
        test_live(LiveEnv::from_pairs([("HOME", "/nonexistent"), ("AWS_CONFIG_FILE", "/nonexistent"), ("AWS_EC2_METADATA_DISABLED", "true")]), GuardEndpoints::public(), None);
        let fail = dispatch(dir.path(), EngineCommand::Plan { env: Some("production"), out: None, refresh: false, driven: &DrivenFlags::default(), impact: false, impact_from: None }).await.err().expect("refused");
        assert_eq!(fail.code, creds::CREDENTIALS, "{}", fail.message);
    }

    /// DC8-2 (C8-6 on a fake STS): a credential for another account stops
    /// the command before the state store is read; the fake saw only STS.
    #[tokio::test]
    async fn live_account_guard_runs_before_any_state_read() {
        use super::super::infra_credentials::fake::{route, sts_identity, Server};
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        live_project(dir.path(), LIVE_EMPTY);
        let server = Server::start(vec![
            route("/", Some("GetCallerIdentity"), 200, &sts_identity("210987654321")),
            route("versioning", None, 200, "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>"),
        ]);
        test_live(live_env(home.path(), &[]), GuardEndpoints::fake(&server.url), Some(server.url.clone()));
        let fail = dispatch(dir.path(), EngineCommand::Plan { env: Some("production"), out: None, refresh: false, driven: &DrivenFlags::default(), impact: false, impact_from: None }).await.err().expect("mismatch");
        assert_eq!(fail.code, creds::ACCOUNT_MISMATCH, "{}", fail.message);
        assert!(fail.message.contains("210987654321") && fail.message.contains(ACCOUNT), "{}", fail.message);
        let seen = server.seen();
        assert!(!seen.is_empty() && seen.iter().all(|s| s.body.contains("GetCallerIdentity")), "only STS was called: {seen:?}");
    }

    /// §2.3 on fakes: guard, then the bucket store (versioning probe, state
    /// read) — a live plan of an empty project with no state.
    #[tokio::test]
    async fn live_plan_reads_the_bucket_store_after_the_guard() {
        use super::super::infra_credentials::fake::{route, sts_identity, Server};
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        live_project(dir.path(), LIVE_EMPTY);
        let server = Server::start(vec![
            route("/", Some("GetCallerIdentity"), 200, &sts_identity(ACCOUNT)),
            route("versioning", None, 200, "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>"),
        ]);
        test_live(live_env(home.path(), &[]), GuardEndpoints::fake(&server.url), Some(server.url.clone()));
        let done = dispatch(dir.path(), EngineCommand::Plan { env: Some("production"), out: None, refresh: false, driven: &DrivenFlags::default(), impact: false, impact_from: None }).await.unwrap_or_else(fail_done);
        assert_eq!(done.json["actions"].as_array().map(Vec::len), Some(1), "{}", done.json);
        assert_eq!(done.json["actions"][0]["action"], "create", "{}", done.json);
        assert_eq!(done.json["live"]["credentials"]["cloud"], "environment", "{}", done.json);
        assert!(done.json["live"]["store"].as_str().unwrap_or("").contains("acme-infra-state"), "{}", done.json);
        let seen = server.seen();
        let first_s3 = seen.iter().position(|s| s.method == "GET").expect("the store was read");
        assert!(seen[..first_s3].iter().any(|s| s.body.contains("GetCallerIdentity")), "the guard ran first: {seen:?}");
        assert!(seen.iter().any(|s| s.target.contains("/acme-infra-state/shop/") && s.target.contains("production.state")), "{seen:?}");
        // Nothing about the run is written locally (the state is remote).
        assert!(!dir.path().join(".axiom/infrastructure/state").exists());
        // A saved change set records the bucket store kind.
        let out = dir.path().join("change.json");
        let done = dispatch(dir.path(), EngineCommand::Plan { env: Some("production"), out: Some(&out), refresh: false, driven: &DrivenFlags::default(), impact: false, impact_from: None }).await.unwrap_or_else(fail_done);
        let change = ChangeSet::from_canonical_bytes(&std::fs::read(&out).unwrap()).unwrap();
        assert_eq!(change.state.store, infra_model::change::StateStore::Bucket, "{}", done.json);
        assert_eq!(change.mode, PlanMode::Live);
    }

    // -----------------------------------------------------------------
    // IF13 CFCLI: `cloudflare` (C13-10, DC13-6, DC13-7)

    const CF_ACCOUNT: &str = infra_cloudflare::fake::ACCOUNT;

    /// An AWS provider holds the state bucket (and one resource, as a store
    /// provider must); the Cloudflare provider holds an R2 bucket.
    fn cf_live_source() -> String {
        format!(
            "project(id: \"fixture.cf\", version: \"0.1.0\")\n\
             provider cloud(kind: ProviderKind.aws, default: true)\n\
             provider edge(kind: ProviderKind.cloudflare)\n\
             parameter account(type: String)\n\
             parameter cfAccount(type: String)\n\
             bucket files()\n\
             bucket uploads(on: Providers.edge)\n\
             environment dev(mode: EnvironmentMode.emulated)\n\
             environment production(mode: EnvironmentMode.live) {{\n  parameter account(value: \"123456789012\")\n  parameter cfAccount(value: \"{CF_ACCOUNT}\")\n  provider cloud(region: \"eu-west-1\", account: Parameters.account)\n  provider edge(account: Parameters.cfAccount)\n}}\n"
        )
    }

    fn cf_server() -> super::super::infra_credentials::fake::Server {
        use super::super::infra_credentials::fake::{route, sts_identity, Server};
        Server::start(vec![
            route("/", Some("GetCallerIdentity"), 200, &sts_identity(ACCOUNT)),
            route("versioning", None, 200, "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>"),
        ])
    }

    /// C13-10: `AXIOM_INFRA_CF_ENDPOINT` with a live environment is refused
    /// before any credential (DC8-23 mirror).
    #[tokio::test]
    async fn cloudflare_live_endpoint_override_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        live_project(dir.path(), &cf_live_source());
        test_live(LiveEnv::from_pairs([(super::super::infra_cloudflare::ENDPOINT_ENV, "http://127.0.0.1:8787")]), GuardEndpoints::public(), None);
        let fail = dispatch(dir.path(), EngineCommand::Plan { env: Some("production"), out: None, refresh: false, driven: &DrivenFlags::default(), impact: false, impact_from: None }).await.err().expect("refused");
        assert_eq!(fail.code, creds::ENDPOINT_OVERRIDE, "{}", fail.message);
        assert!(fail.message.contains("AXIOM_INFRA_CF_ENDPOINT") && !fail.message.contains("8787"), "{}", fail.message);
    }

    /// C13-10 / L13-4: a Cloudflare apply in CI is refused before a token
    /// is looked for (none is set) and before any state read; a CI plan with
    /// no token succeeds from state alone and makes no Cloudflare call.
    #[tokio::test]
    async fn cloudflare_ci_apply_is_refused_and_a_ci_plan_needs_no_token() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        live_project(dir.path(), &cf_live_source());
        let server = cf_server();
        let fake = Arc::new(infra_cloudflare::fake::FakeCloudflareApi::with_account());
        super::super::infra_cloudflare::test_api(Some(fake.clone()));
        test_live(live_env(home.path(), &[("CI", "1")]), GuardEndpoints::fake(&server.url), Some(server.url.clone()));
        let fail = dispatch(dir.path(), EngineCommand::Apply { env: Some("production"), plan: None, allow: AllowFlags::default(), wait: false, driven: &DrivenFlags::default() }).await.err().expect("refused");
        assert_eq!(fail.code, infra_cloudflare::guard::CI_CREDENTIAL_UNSUPPORTED, "{}", fail.message);
        assert!(!fail.message.contains(infra_cloudflare::guard::CI_CREDENTIAL_UNSUPPORTED), "the code is printed once: {}", fail.message);
        assert!(!server.seen().iter().any(|s| s.method == "GET" && s.target.contains("production.state")), "no state read: {:?}", server.seen());
        // The plan: no token in the environment, no Cloudflare call at all.
        let done = dispatch(dir.path(), EngineCommand::Plan { env: Some("production"), out: None, refresh: false, driven: &DrivenFlags::default(), impact: false, impact_from: None }).await.unwrap_or_else(fail_done);
        let creates: Vec<&str> = done.json["actions"].as_array().unwrap().iter().filter(|a| a["action"] == "create").filter_map(|a| a["resource"].as_str()).collect();
        assert!(creates.contains(&"bucket.uploads"), "{}", done.json);
        assert_eq!(done.json["live"]["credentials"]["edge"], "none (plan from state)", "{}", done.json);
        assert!(fake.calls().is_empty(), "a tokenless plan makes no Cloudflare call: {:?}", fake.calls());
        // Without a token, anything but a plan needs one.
        test_live(live_env(home.path(), &[]), GuardEndpoints::fake(&server.url), Some(server.url.clone()));
        let fail = dispatch(dir.path(), EngineCommand::Apply { env: Some("production"), plan: None, allow: AllowFlags::default(), wait: false, driven: &DrivenFlags::default() }).await.err().expect("no token");
        assert_eq!(fail.code, creds::CREDENTIALS, "{}", fail.message);
        assert!(fail.message.contains("AXIOM_INFRA_EDGE_TOKEN") && fail.message.contains("CLOUDFLARE_API_TOKEN"), "{}", fail.message);
        super::super::infra_cloudflare::test_api(None);
    }

    /// DC13-6 / C13-9 through the CLI: a token for another account stops
    /// the command at the guard; the fake saw only the two guard calls and
    /// the state bucket was never read. The token never appears in output.
    #[tokio::test]
    async fn cloudflare_guard_runs_before_any_state_read() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let source = cf_live_source().replace(CF_ACCOUNT, infra_cloudflare::fake::OTHER_ACCOUNT);
        live_project(dir.path(), &source);
        let server = cf_server();
        let fake = Arc::new(infra_cloudflare::fake::FakeCloudflareApi::with_account());
        super::super::infra_cloudflare::test_api(Some(fake.clone()));
        let token = "cf-test-token-value-0001";
        test_live(live_env(home.path(), &[("AXIOM_INFRA_EDGE_TOKEN", token)]), GuardEndpoints::fake(&server.url), Some(server.url.clone()));
        let fail = dispatch(dir.path(), EngineCommand::Plan { env: Some("production"), out: None, refresh: true, driven: &DrivenFlags::default(), impact: false, impact_from: None }).await.err().expect("mismatch");
        assert_eq!(fail.code, infra_cloudflare::guard::ACCOUNT_MISMATCH, "{}", fail.message);
        assert!(!fail.message.contains(token), "{}", fail.message);
        let calls = fake.calls();
        assert!(!calls.is_empty() && calls.len() <= 2, "{calls:?}");
        assert!(!server.seen().iter().any(|s| s.method == "GET" && s.target.contains("production.state")), "no state read: {:?}", server.seen());
        // The right account passes the guard and the plan reads state.
        live_project(dir.path(), &cf_live_source());
        let done = dispatch(dir.path(), EngineCommand::Plan { env: Some("production"), out: None, refresh: false, driven: &DrivenFlags::default(), impact: false, impact_from: None }).await.unwrap_or_else(fail_done);
        assert_eq!(done.json["live"]["credentials"]["edge"], "AXIOM_INFRA_EDGE_TOKEN", "{}", done.json);
        assert!(!done.json.to_string().contains(token));
        super::super::infra_cloudflare::test_api(None);
        // Without the test API, the real client is refused in this build.
        test_live(live_env(home.path(), &[("CLOUDFLARE_API_TOKEN", token)]), GuardEndpoints::fake(&server.url), Some(server.url.clone()));
        let fail = dispatch(dir.path(), EngineCommand::Plan { env: Some("production"), out: None, refresh: false, driven: &DrivenFlags::default(), impact: false, impact_from: None }).await.err().expect("no real client");
        assert_eq!(fail.code, "AXINFRA_PROVIDER_UNBOUND", "{}", fail.message);
        assert!(!fail.message.contains(token), "{}", fail.message);
    }

    /// DC13-7: an emulated `cloudflare` provider binds the local Workers
    /// class (no emulator, no network) and applies R2, Queue and KV rows.
    #[tokio::test]
    async fn emulated_cloudflare_applies_on_local_workers() {
        let dir = tempfile::tempdir().unwrap();
        project(
            dir.path(),
            "project(id: \"fixture.cfdev\", version: \"0.1.0\")\nprovider edge(kind: ProviderKind.cloudflare)\nbucket uploads()\nqueue orders()\ncollection sessions(key: .id)\nenvironment dev(mode: EnvironmentMode.emulated)\n",
        );
        let done = dispatch(dir.path(), EngineCommand::Apply { env: Some("dev"), plan: None, allow: AllowFlags::default(), wait: false, driven: &DrivenFlags::default() }).await.unwrap_or_else(fail_done);
        let results = done.json["results"].as_array().unwrap_or_else(|| panic!("{}", done.json));
        assert!(results.len() >= 3, "{}", done.json);
        assert!(results.iter().all(|r| r["outcome"] == "applied"), "{}", done.json);
        let outputs = std::fs::read_to_string(dir.path().join(".axiom/infrastructure/dev/outputs.json")).unwrap();
        for attr in ["bucketName", "queueName", "namespaceId", "bindingName"] {
            assert!(outputs.contains(attr), "{attr}: {outputs}");
        }
        // Re-apply changes nothing.
        let again = dispatch(dir.path(), EngineCommand::Plan { env: Some("dev"), out: None, refresh: false, driven: &DrivenFlags::default(), impact: false, impact_from: None }).await.unwrap_or_else(fail_done);
        assert!(again.json["actions"].as_array().unwrap().iter().all(|a| a["action"] == "noop"), "{}", again.json);
    }

    /// E-D79: the lock a store wrapper takes records the operation.
    #[test]
    fn locks_record_the_operation() {
        let dir = tempfile::tempdir().unwrap();
        let local = LocalStateStore::new(dir.path().join("state")).unwrap();
        let s = WithOperation { inner: &local, operation: "destroy" };
        let _lock = s.lock("production", "axiom pid 1").unwrap();
        let info = local.inspect_lock("production").unwrap().expect("held");
        assert_eq!(info.operation.as_deref(), Some("destroy"));
        assert_eq!(info.holder, "axiom pid 1");
    }

    #[tokio::test]
    async fn plan_without_a_sandbox_names_the_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path(), SOURCE);
        let fail = dispatch(dir.path(), EngineCommand::Plan { env: None, out: None, refresh: false, driven: &DrivenFlags::default(), impact: false, impact_from: None }).await.err().expect("no sandbox");
        assert_eq!(fail.code, "AXINFRA_SANDBOX_NOT_READY", "{}", fail.message);
    }

    /// A state row for the status test.
    fn status_row(cx: &EnvContext<'_>, id: &str, kind: infra_model::ResourceKind, provider: (&str, ProviderKind), status: ResourceStatus) -> infra_model::state::StateRow {
        infra_model::state::StateRow {
            id: id.into(),
            instance_id: "a1b2c3d4".into(),
            kind,
            provider: provider.0.into(),
            provider_kind: provider.1,
            mode: infra_model::Mode::Emulated,
            status,
            physical_name: id.replace('.', "-"),
            properties: vec![],
            attributes: vec![],
            sealed: None,
            blocked_by: vec![],
            removal: infra_model::RemovalPolicy::Destroy,
            serial: infra_model::codec::Dec(1),
            ownership_tag: infra_model::identity::owner_hash(&cx.plan.namespace, &cx.env_key, id),
            native_ids: BTreeMap::new(),
            replacement: None,
            service_grants: vec![],
            members: vec![],
            writer: Default::default(),
            adoption: None,
        }
    }

    /// `status` names rows awaiting validation and the rows waiting on them
    /// (IF17 C17-9; TRAIN MF: on IF9 DC9-13), from local state only.
    #[tokio::test]
    async fn status_names_rows_awaiting_validation() {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path(), SOURCE);
        let p = Project::load(dir.path()).unwrap_or_else(|f| panic!("{}", f.message));
        let cx = EnvContext::new(p.plan(), "dev", None).unwrap();
        let mut state = cx.fresh_state(infra_model::codec::Uuid::parse("0b6f3c2e-1a2b-4c3d-8e4f-5a6b7c8d9e0f").unwrap(), None).unwrap();
        let mut blocked = status_row(&cx, "bucket.files", infra_model::ResourceKind::Bucket, ("provider.cloud", ProviderKind::Aws), ResourceStatus::Ready);
        blocked.blocked_by = vec!["native.domain".into()];
        let domain =
            status_row(&cx, "native.domain", infra_model::ResourceKind::Native, ("provider.web", ProviderKind::Vercel), ResourceStatus::AwaitingValidation);
        state.resources = vec![blocked, domain];
        // IF9 M-D51: a row with `blockedBy` needs the v2 state format.
        state.seal_format();
        let store = p.store().unwrap_or_else(|f| panic!("{}", f.message));
        store.lock(&cx.env_key, "test").unwrap().commit(&mut state).unwrap();

        let done = dispatch(dir.path(), EngineCommand::Status { env: Some("dev") }).await.unwrap_or_else(|f| panic!("{}", f.message));
        let env = &done.json["environments"][0];
        assert_eq!(env["awaitingValidation"], json!(["native.domain"]), "{}", done.json);
        assert_eq!(env["blocked"], json!([{"resource": "bucket.files", "blockedBy": ["native.domain"]}]));
        assert_eq!(env["state"]["byStatus"]["awaitingValidation"], 1);
        assert_eq!(env["interrupted"], false, "awaiting validation is not an interrupted apply");
        assert!(done.human.contains("1 awaitingValidation"), "{}", done.human);
        assert!(done.human.contains("; awaiting validation: native.domain (the next apply checks again)"), "{}", done.human);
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
            let done = dispatch(dir.path(), EngineCommand::Plan { env: None, out: None, refresh: false, driven: &DrivenFlags::default(), impact: false, impact_from: None })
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
            let done = dispatch(&root, EngineCommand::Apply { env: Some(env), plan: None, allow: AllowFlags::default(), wait: false, driven: &DrivenFlags::default() }).await.unwrap_or_else(fail);
            assert_eq!(done.json["complete"], true, "{}", done.json);
            assert_eq!(done.json["probes"][0]["probe"], "passed", "{}", done.json);
            assert_eq!(servers_under(&root).len(), 1, "one postmaster: {:?}", servers_under(&root));
            let outputs = std::fs::read_to_string(root.join(format!(".axiom/infrastructure/{env}/outputs.json"))).unwrap();
            assert!(outputs.contains("databaseName") && outputs.contains("127.0.0.1"), "{outputs}");
            let drift = dispatch(&root, EngineCommand::Drift { env: Some(env) }).await.unwrap_or_else(fail);
            assert_eq!(drift.exit, exit::OK, "{}", drift.json);
            let again = dispatch(&root, EngineCommand::Plan { env: Some(env), out: None, refresh: false, driven: &DrivenFlags::default(), impact: false, impact_from: None }).await.unwrap_or_else(fail);
            assert_eq!(again.json["actions"].as_array().map(|a| a.iter().filter(|x| x["action"] != "noop").count()), Some(0), "{}", again.json);
            let gone = dispatch(&root, EngineCommand::Destroy { env: Some(env), allow: AllowFlags::default(), driven: &DrivenFlags::default() }).await.unwrap_or_else(fail);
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

#[cfg(test)]
mod function_secrets_tests {
    use axiom_lib::infrastructure::link::function_secrets::{FunctionSecret, FunctionSecretSource, FunctionSecretsProfile, FUNCTION_SECRETS_FORMAT};
    use infra_model::value::TypedValue as T;

    use super::*;

    /// FN-FIX (L12-FN-1): an unpinned credential renders as engine
    /// references to the secret row's `id` and `version`; once the engine
    /// fills them the text is the runtime's profile, with no value in it.
    #[test]
    fn unpinned_credentials_render_as_id_and_version_references() {
        let profile = FunctionSecretsProfile {
            format: FUNCTION_SECRETS_FORMAT.into(),
            secrets: vec![FunctionSecret {
                name: "INFRA_DELIVERY_QUEUE_JOBS_AUTH".into(),
                resource: "secret.$delivery.api".into(),
                source: FunctionSecretSource::Output { resource: "secret.$delivery.api".into(), provider: ProviderKind::Aws },
            }],
            configuration: vec!["INFRA_JOBS_URL".into()],
        };
        let T::Interpolate(parts) = function_secrets_value(&profile) else { panic!("an unpinned profile interpolates") };
        let mut refs = Vec::new();
        let text: String = parts
            .iter()
            .map(|p| match p {
                T::String(s) => s.clone(),
                T::Ref(r) => {
                    refs.push(format!("{}.{}", r.resource, r.attribute));
                    if r.attribute == "id" { "arn:aws:secretsmanager:us-east-1:000000000000:secret:x-AbCdEf".into() } else { "v-1".into() }
                }
                other => panic!("unexpected part {other:?}"),
            })
            .collect();
        assert_eq!(refs, ["secret.$delivery.api.id", "secret.$delivery.api.version"]);
        let v: serde_json::Value = serde_json::from_str(&text).expect("the filled profile is JSON");
        assert_eq!(v["format"], FUNCTION_SECRETS_FORMAT);
        assert_eq!(v["configuration"], serde_json::json!(["INFRA_JOBS_URL"]));
        assert_eq!(v["secrets"][0]["source"], "aws-secrets-manager");
        assert_eq!(v["secrets"][0]["version"], "v-1");
        assert_eq!(v["secrets"][0]["name"], "INFRA_DELIVERY_QUEUE_JOBS_AUTH");
    }

    /// A source the link step saw pinned still renders as references: a
    /// later version written in Secret Manager is pinned by the engine.
    #[test]
    fn pinned_sources_still_render_as_references() {
        let profile = FunctionSecretsProfile {
            format: FUNCTION_SECRETS_FORMAT.into(),
            secrets: vec![FunctionSecret {
                name: "A".into(),
                resource: "secret.a".into(),
                source: FunctionSecretSource::GcpSecretManager { secret: "projects/shop-test/secrets/a".into(), version: "3".into() },
            }],
            configuration: vec![],
        };
        let T::Interpolate(parts) = function_secrets_value(&profile) else { panic!("the profile interpolates") };
        let text: String = parts.iter().map(|p| match p { T::String(s) => s.clone(), T::Ref(r) => format!("<{}.{}>", r.resource, r.attribute), _ => unreachable!() }).collect();
        assert!(text.contains("\"secret\":\"<secret.a.id>\",\"source\":\"gcp-secret-manager\",\"version\":\"<secret.a.version>\""), "{text}");
        assert!(!text.contains("\"3\""));
    }
}
