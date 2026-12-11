//! `axiom infra sandbox up | status | env | logs | reset | down | destroy | show | purge`:
//! the local sandbox of an emulated environment (IF4 design contract §2.4,
//! part 70 §2–§3).
//!
//! The sandbox is one detached emulator process per cloud the project uses,
//! supervised through `infra-sandbox`: the engine is installed (and verified
//! against the pins in `cli/engine-manifest.json`) under the engine root
//! (`AXIOM_INFRA_ENGINE_DIR`, else `~/.axiom/engines`), started in its own
//! process group with a cleared environment, and recorded in
//! `<project>/.axiom/infrastructure/.sandbox/<env>/engine.json` before and
//! after the spawn, so a CLI killed in the middle of `up` leaves a state the
//! next command recovers from (part 70 §3.9). `engine.lock` serialises `up`,
//! `apply`, `reset`, `down` and `destroy`; `status`, `env`, `logs` and `show`
//! take no lock. Each project and environment has its own directory, port,
//! data, logs and lease, so two projects side by side share nothing but the
//! read-only engine install.
//!
//! No Docker and no cloud credentials: the engine runs with minted keys
//! only, and every call goes to a loopback endpoint. The managed GCP engine
//! is not available yet; a GCP plan uses the emulator named by
//! `AXIOM_INFRA_GCP_ENDPOINT` (builds with the `infra-gcp` feature).
//!
//! `show` and `purge` live in `infra_show.rs`.
//!
//! The state folder is dot-prefixed (`.sandbox`), so it can never meet a
//! link folder `.axiom/infrastructure/<env>/<workload>` (an environment name
//! never starts with a dot). A sandbox left at the earlier place
//! (`.axiom/infrastructure/sandbox/<env>/engine.json`) is stale: every
//! command but `destroy` refuses with `AXINFRA_SANDBOX_CONFIG_DRIFT`, and
//! `destroy` stops and removes it. It is never moved silently.
use super::infra_engine::{self as eng, AllowFlags, Done, Fail, Project, Res};
use super::infra_link;
use anyhow::Result;
use clap::Subcommand;
use infra_model::enums::ProviderKind;
use infra_model::plan::{Plan, PlanEnvironment};
use infra_model::value::TypedValue;
use infra_sandbox::classes::{self, PlannedResource};
use infra_sandbox::config::{EngineConfig, Mode as SandboxMode, SandboxPaths, DEFAULT_REGION};
use infra_sandbox::engine::{ProviderKind as SbProvider, SandboxEngine};
use infra_sandbox::events::{self, EventActor, EventKind, SandboxEvent};
use infra_sandbox::floci::FlociEngine;
use infra_sandbox::install::{self, Installer};
use infra_sandbox::manifest::{Manifest, Platform};
use infra_sandbox::supervisor::{EngineRecord, Liveness, SandboxStatus, Supervisor};
use infra_sandbox::{process, Progress};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use infra_engine::EnvContext;

/// The sandbox subcommands.
#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)] // boxing a variant changes the type's API
pub enum SandboxAction {
    /// Start the environment's sandbox, installing the emulator on first use.
    ///
    /// Reuses a running sandbox with the same configuration; recovers one
    /// left behind by an interrupted command. Prints the endpoint, the
    /// sandbox class of every resource and, once applied, the fidelity
    /// report. Refuses resources the sandbox cannot realise before starting
    /// anything.
    ///
    /// With --watch, keeps running: each change to the infrastructure
    /// sources is planned and applied to the running sandbox. Creates and
    /// in-place updates apply at once; a change that deletes or replaces
    /// data is held until confirmed at a terminal prompt (never without a
    /// terminal). Ctrl-C stops watching; the sandbox keeps running.
    ///
    /// With --cloud: upload the plan and seed files and start a hosted
    /// sandbox in Axiom Cloud (Experimental). It is reseeded from them on
    /// every start; credentials stay in memory (`sandbox env --cloud`).
    Up {
        /// Environment (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
        /// Keep watching the sources and apply changes to the sandbox.
        #[arg(long, conflicts_with = "cloud")]
        watch: bool,
        /// Act on the environment's hosted sandbox in Axiom Cloud instead of the local one.
        #[arg(long)]
        cloud: bool,
        /// A preview instance of the environment (with --cloud).
        #[arg(long, value_name = "NAME", requires = "cloud")]
        instance: Option<String>,
        /// With --cloud: return once the request is accepted, without waiting until ready.
        #[arg(long, requires = "cloud")]
        no_wait: bool,
    },
    /// Show whether the sandbox is running, where, and its last fidelity report.
    ///
    /// Reads the state file and asks the engine who it is; takes no lock.
    Status {
        /// Environment (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
        /// Act on the environment's hosted sandbox in Axiom Cloud instead of the local one.
        #[arg(long)]
        cloud: bool,
        /// A preview instance of the environment (with --cloud).
        #[arg(long, value_name = "NAME", requires = "cloud")]
        instance: Option<String>,
    },
    /// Print `export` lines for a local process to reach the sandbox.
    ///
    /// The values include the sandbox deployer key (minted for this sandbox
    /// only; it is not a cloud credential).
    ///
    /// With --cloud: the hosted sandbox's endpoint and short-lived gateway
    /// credentials, fetched for this command and never stored.
    Env {
        /// Environment (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
        /// Act on the environment's hosted sandbox in Axiom Cloud instead of the local one.
        #[arg(long)]
        cloud: bool,
        /// A preview instance of the environment (with --cloud).
        #[arg(long, value_name = "NAME", requires = "cloud")]
        instance: Option<String>,
    },
    /// Print the end of the emulator's logs.
    Logs {
        /// Environment (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
        /// Lines from the end of each log.
        #[arg(long, default_value_t = 40, value_name = "N")]
        lines: usize,
        /// Keep printing new lines until interrupted.
        #[arg(long)]
        follow: bool,
    },
    /// Wipe the sandbox's data in place, mint new keys and apply the project again.
    ///
    /// The emulator keeps running on the same port. The environment's old
    /// state document is moved aside.
    ///
    /// With --cloud: replace the hosted sandbox with a new instance (new
    /// keys, the declared seed loaded again).
    Reset {
        /// Environment (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
        /// Do not apply the project after the reset.
        #[arg(long, conflicts_with = "cloud")]
        no_apply: bool,
        /// Act on the environment's hosted sandbox in Axiom Cloud instead of the local one.
        #[arg(long)]
        cloud: bool,
        /// A preview instance of the environment (with --cloud).
        #[arg(long, value_name = "NAME", requires = "cloud")]
        instance: Option<String>,
        /// With --cloud: confirm without a terminal prompt.
        #[arg(long, requires = "cloud")]
        yes: bool,
    },
    /// Stop the sandbox and keep its data.
    ///
    /// With --cloud: delete the hosted sandbox (its data was never kept).
    Down {
        /// Environment (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
        /// Act on the environment's hosted sandbox in Axiom Cloud instead of the local one.
        #[arg(long)]
        cloud: bool,
        /// A preview instance of the environment (with --cloud).
        #[arg(long, value_name = "NAME", requires = "cloud")]
        instance: Option<String>,
        /// With --cloud: confirm without a terminal prompt.
        #[arg(long, requires = "cloud")]
        yes: bool,
    },
    /// Stop the sandbox and delete its folder, data and keys.
    ///
    /// The environment's state document is moved aside, because the
    /// resources it describes are gone.
    Destroy {
        /// Environment (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
    },
    /// Show one resource's data in the sandbox, read-only.
    ///
    /// RESOURCE is a logical id (`bucket.uploads`), a bare name unique across
    /// kinds (`uploads`), or `mail`. Buckets list objects (or show one object
    /// with KEY), queues are peeked without being received, collections are
    /// scanned (or looked up with --key/--sort), topics list subscriptions,
    /// subscriptions, secrets and keys show their settings. A secret's value
    /// appears only with --reveal, on a terminal or in a new --out file.
    ///
    /// `notifications` lists what reached the local notification sink: in a
    /// sandbox every `notification` is delivered there, never to its
    /// declared target. With --follow, keeps printing new deliveries.
    Show {
        /// Resource id, bare name or `mail`.
        #[arg(value_name = "RESOURCE")]
        resource: String,
        /// Object key (buckets).
        #[arg(value_name = "KEY")]
        object: Option<String>,
        /// Environment (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
        /// Most items to list.
        #[arg(long, default_value_t = 50, value_name = "N")]
        limit: u32,
        /// Only object keys starting with this prefix (buckets).
        #[arg(long, value_name = "PREFIX")]
        prefix: Option<String>,
        /// Continue from the token a previous page printed.
        #[arg(long, value_name = "TOKEN")]
        next: Option<String>,
        /// Partition key value (collections).
        #[arg(long, value_name = "VALUE")]
        key: Option<String>,
        /// Sort key value, with --key (collections).
        #[arg(long, value_name = "VALUE")]
        sort: Option<String>,
        /// Only mail to this address (mail).
        #[arg(long, value_name = "ADDRESS")]
        to: Option<String>,
        /// One captured message by id (mail).
        #[arg(long, value_name = "ID")]
        id: Option<String>,
        /// Show a secret's value (a terminal only, or with --out).
        #[arg(long, conflicts_with = "cloud")]
        reveal: bool,
        /// Write the object, or with --reveal the secret value, to this new file (mode 0600).
        #[arg(long, value_name = "FILE", conflicts_with = "cloud")]
        out: Option<PathBuf>,
        /// Keep printing new deliveries until interrupted (notifications).
        #[arg(long)]
        follow: bool,
        /// Act on the environment's hosted sandbox in Axiom Cloud instead of the local one.
        #[arg(long)]
        cloud: bool,
        /// A preview instance of the environment (with --cloud).
        #[arg(long, value_name = "NAME", requires = "cloud")]
        instance: Option<String>,
    },
    /// Delete every message in a sandbox queue.
    ///
    /// Asks for confirmation on a terminal; without one, --yes is required.
    Purge {
        /// Queue id or bare name, for example `queue.jobs`; add `.deadLetter`
        /// (`jobs.deadLetter`) to empty its dead-letter queue.
        #[arg(value_name = "QUEUE")]
        resource: String,
        /// Environment (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
        /// Purge without asking.
        #[arg(long)]
        yes: bool,
    },
    /// The local notification sink of one sandbox (started by the CLI).
    #[command(hide = true)]
    NotifySink {
        /// The sandbox folder.
        #[arg(long, value_name = "DIR")]
        dir: PathBuf,
        /// The loopback port.
        #[arg(long, value_name = "PORT")]
        port: u16,
    },
    /// Serve the sandbox's data to an agent over MCP on stdin/stdout, read-only.
    ///
    /// Tools: list_resources, bucket_list, bucket_read, queue_peek (AWS
    /// queues; never receives) and collection_scan, plus the fidelity report
    /// as a resource. There are no write tools. Secret values and captured
    /// mail are not offered, and the sandbox keys never appear in a reply.
    Mcp {
        /// Environment (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
        /// A hosted sandbox (not available in this CLI).
        #[arg(long)]
        cloud: bool,
    },
}

impl SandboxAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Up { .. } => "sandbox up",
            Self::Status { .. } => "sandbox status",
            Self::Env { .. } => "sandbox env",
            Self::Logs { .. } => "sandbox logs",
            Self::Reset { .. } => "sandbox reset",
            Self::Down { .. } => "sandbox down",
            Self::Destroy { .. } => "sandbox destroy",
            Self::Show { .. } => "sandbox show",
            Self::Purge { .. } => "sandbox purge",
            Self::NotifySink { .. } => "sandbox notify-sink",
            Self::Mcp { .. } => "sandbox mcp",
        }
    }
}

/// Progress lines to stderr (stdout carries the result).
pub struct Stderr;

impl Progress for Stderr {
    fn update(&self, message: &str) {
        eprintln!("{message}");
    }
}

// ---------------------------------------------------------------------------
// Engine manifest, installer, engines

/// The embedded engine manifest.
pub(super) fn embedded_manifest() -> std::result::Result<Manifest, Fail> {
    super::engine_manifest::manifest().map_err(Fail::from)
}

/// The AWS emulator at the version this CLI pins.
pub(super) fn aws_engine() -> std::result::Result<FlociEngine, Fail> {
    let m = embedded_manifest()?;
    let version = m
        .engine(infra_sandbox::floci::ENGINE_ID)
        .map(|e| e.version.clone())
        .ok_or_else(|| Fail::new("AXINFRA_ENGINE_PLATFORM", "the engine manifest has no AWS emulator"))?;
    Ok(FlociEngine::new(version))
}

/// The installer: the embedded manifest, this platform, the engine root
/// (part 70 §2.1; `AXIOM_INFRA_ENGINE_DIR` in every build), and the bundled
/// lookup roots after it.
pub(super) fn installer() -> std::result::Result<Installer, Fail> {
    let manifest = embedded_manifest()?;
    if let Err(message) = super::engine_manifest::release_guard(&manifest) {
        return Err(Fail::new("AXINFRA_ENGINE_SIGNATURE", message));
    }
    let root = install::engine_root()?;
    let mut i = Installer::new(root.clone(), manifest, Platform::current()?, env!("CARGO_PKG_VERSION").to_owned())?;
    i.extra_roots = install::lookup_roots().into_iter().filter(|r| r != &root).collect();
    Ok(i)
}

/// Folder (under the project) holding one sandbox state folder per environment.
pub(super) const SANDBOX_DIR: &str = ".axiom/infrastructure/.sandbox";
/// Where earlier CLIs kept it; it overlapped link folders of env `sandbox`.
const LEGACY_SANDBOX_DIR: &str = ".axiom/infrastructure/sandbox";

/// `<project>/.axiom/infrastructure/.sandbox/<env>`.
pub(super) fn sandbox_paths(project: &Path, env: &str) -> SandboxPaths {
    SandboxPaths::new(project.join(SANDBOX_DIR).join(env))
}

/// A sandbox at the earlier place, when one is recorded there.
pub(super) fn legacy_paths(project: &Path, env: &str) -> Option<SandboxPaths> {
    let dir = project.join(LEGACY_SANDBOX_DIR).join(env);
    (dir.join("engine.json").is_file() && !dir.is_symlink()).then(|| SandboxPaths::new(dir))
}

/// Refuse while a sandbox from an earlier CLI is recorded at the old place.
pub(super) fn refuse_stale(project: &Path, env: &str) -> std::result::Result<(), Fail> {
    match legacy_paths(project, env) {
        Some(old) => Err(Fail::new(
            "AXINFRA_SANDBOX_CONFIG_DRIFT",
            format!(
                "a sandbox for `{env}` made by an earlier version of the CLI is at {}; it is stale. Run `axiom infra sandbox destroy --env {env}` to stop and remove it, then run the command again",
                old.root.display()
            ),
        )),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// Sandbox events (`events.jsonl`, IF5 DC5-5)

/// Who is acting for the events this process writes: `cli` unless `axiom
/// run` or watch said otherwise at its start.
static ACTOR: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

pub(super) fn set_actor(actor: EventActor) {
    let n = match actor {
        EventActor::Cli => 0,
        EventActor::Run => 1,
        EventActor::Watch => 2,
        EventActor::Test => 3,
    };
    ACTOR.store(n, std::sync::atomic::Ordering::SeqCst);
}

pub(super) fn actor() -> EventActor {
    match ACTOR.load(std::sync::atomic::Ordering::SeqCst) {
        1 => EventActor::Run,
        2 => EventActor::Watch,
        3 => EventActor::Test,
        _ => EventActor::Cli,
    }
}

/// Append one event to the sandbox of `env`, as the current actor. Only
/// where a sandbox folder exists: a live environment, or one never brought
/// up, gets no folder for an event. Never fails the command (a warning).
pub(super) fn record(project: &Path, env: &str, kind: EventKind, summary: impl Into<String>, change: Option<&str>) {
    let paths = sandbox_paths(project, env);
    if !paths.root.is_dir() {
        return;
    }
    let mut e = SandboxEvent::new(env, kind, actor(), summary);
    if let Some(sha) = change {
        e = e.with_change(sha);
    }
    if let Err(err) = events::append(&paths, &e) {
        eprintln!("warning: could not write {}: {}", paths.events().display(), err.message);
    }
}

// ---------------------------------------------------------------------------
// Dispatch

/// Run one sandbox command for the project that owns `start`.
pub async fn run(start: &Path, action: &SandboxAction, as_json: bool) -> Result<()> {
    let name = action.name();
    if let Some(result) = cloud(start, action).await {
        return eng::emit(name, as_json, result);
    }
    if let SandboxAction::Up { env, watch: true, .. } = action {
        if as_json {
            return eng::emit(name, true, Err(Fail::new("AXINFRA_CLI", "--watch prints as it goes; it does not take --json")));
        }
        return super::infra_watch::sandbox_up_watch(start, env.as_deref()).await;
    }
    if let SandboxAction::Logs { env, lines, follow: true } = action {
        if !as_json {
            return match follow_logs(start, env.as_deref(), *lines).await {
                Ok(()) => Ok(()),
                Err(fail) => eng::emit(name, false, Err(fail)),
            };
        }
    }
    if let SandboxAction::Mcp { env, cloud } = action {
        return super::infra_mcp::serve(start, env.as_deref(), *cloud, as_json).await;
    }
    if let SandboxAction::NotifySink { dir, port } = action {
        return super::infra_notify_sink::run_process(dir, *port).await;
    }
    if let SandboxAction::Show { resource, env, limit, follow, .. } = action {
        if resource == super::infra_notify_sink::SHOW_WORD {
            let found = Place::find(start, env.as_deref()).and_then(|(place, _)| refuse_stale(&place.root, &place.env).map(|()| place));
            let place = match found {
                Ok(place) => place,
                Err(fail) => return eng::emit(name, as_json, Err(fail)),
            };
            let root = sandbox_paths(&place.root, &place.env).root;
            if *follow {
                return match super::infra_notify_sink::follow(&root, &place.env, *limit, as_json).await {
                    Ok(()) => Ok(()),
                    Err(fail) => eng::emit(name, false, Err(fail)),
                };
            }
            return eng::emit(name, as_json, super::infra_notify_sink::show(&root, &place.env, *limit));
        }
        if *follow {
            return eng::emit(name, as_json, Err(Fail::new("AXINFRA_SANDBOX_INSPECT", "--follow is only for `show notifications`")));
        }
    }
    let result = match action {
        SandboxAction::Show { resource, object, env, limit, prefix, next, key, sort, to, id, reveal, out, .. } => {
            let req = super::infra_show::ShowRequest {
                resource: resource.clone(),
                object: object.clone(),
                prefix: prefix.clone(),
                limit: *limit,
                next: next.clone(),
                key: key.clone(),
                sort: sort.clone(),
                to: to.clone(),
                id: id.clone(),
            };
            let output = super::infra_show::CliOutput { reveal: *reveal, out: out.clone() };
            super::infra_show::run_show(start, env.as_deref(), &req, &output, as_json).await
        }
        SandboxAction::Purge { resource, env, yes } => super::infra_show::run_purge(start, env.as_deref(), resource, *yes).await,
        _ => dispatch(start, action).await,
    };
    eng::emit(name, as_json, result)
}

/// The `--cloud` forms (IF15, `infra_sandbox_cloud.rs`); `None` for the local ones.
async fn cloud(start: &Path, action: &SandboxAction) -> Option<Res> {
    use super::infra_sandbox_cloud as hosted;
    let args = |instance: &Option<String>, yes: bool| hosted::CloudArgs { instance: instance.clone(), yes };
    Some(match action {
        SandboxAction::Up { env, cloud: true, instance, no_wait, .. } => hosted::up(start, env.as_deref(), &args(instance, false), !*no_wait).await,
        SandboxAction::Status { env, cloud: true, instance } => hosted::status(start, env.as_deref(), &args(instance, false)).await,
        SandboxAction::Env { env, cloud: true, instance } => hosted::env_vars(start, env.as_deref(), &args(instance, false)).await,
        SandboxAction::Reset { env, cloud: true, instance, yes, .. } => hosted::reset(start, env.as_deref(), &args(instance, *yes)).await,
        SandboxAction::Down { env, cloud: true, instance, yes } => hosted::down(start, env.as_deref(), &args(instance, *yes)).await,
        SandboxAction::Show { resource, object, env, limit, prefix, next, key, sort, to, id, cloud: true, instance, .. } => {
            let req = super::infra_show::ShowRequest {
                resource: resource.clone(),
                object: object.clone(),
                prefix: prefix.clone(),
                limit: *limit,
                next: next.clone(),
                key: key.clone(),
                sort: sort.clone(),
                to: to.clone(),
                id: id.clone(),
            };
            hosted::show(start, env.as_deref(), &args(instance, false), &req).await
        }
        _ => return None,
    })
}

async fn dispatch(start: &Path, action: &SandboxAction) -> Res {
    match action {
        SandboxAction::Up { env, .. } => {
            let p = Project::load(start)?;
            let env = p.environment(env.as_deref())?;
            up(&p, &env).await
        }
        SandboxAction::Status { env, .. } => {
            let (place, _) = Place::find(start, env.as_deref())?;
            refuse_stale(&place.root, &place.env)?;
            if super::infra_sandbox_axiom::exists(&place.root, &place.env) {
                return super::infra_sandbox_axiom::status(&place).await;
            }
            status(&place).await
        }
        SandboxAction::Env { env, .. } => {
            let (place, _) = Place::find(start, env.as_deref())?;
            refuse_stale(&place.root, &place.env)?;
            env_vars(&place).await
        }
        SandboxAction::Logs { env, lines, .. } => {
            let (place, _) = Place::find(start, env.as_deref())?;
            refuse_stale(&place.root, &place.env)?;
            logs(&place, *lines)
        }
        SandboxAction::Reset { env, no_apply, .. } => {
            let p = Project::load(start)?;
            let env = p.environment(env.as_deref())?;
            refuse_stale(p.root(), &env)?;
            reset(&p, &env, !*no_apply).await
        }
        SandboxAction::Down { env, .. } => {
            let (place, _) = Place::find(start, env.as_deref())?;
            refuse_stale(&place.root, &place.env)?;
            if super::infra_sandbox_axiom::exists(&place.root, &place.env) {
                return super::infra_sandbox_axiom::down(&place).await;
            }
            down(&place).await
        }
        SandboxAction::Destroy { env } => {
            let (place, project) = Place::find(start, env.as_deref())?;
            destroy(&place, project.as_ref()).await
        }
        SandboxAction::Show { .. } | SandboxAction::Purge { .. } | SandboxAction::NotifySink { .. } => {
            unreachable!("`run` sends show and purge to infra_show, and runs the sink itself")
        }
        SandboxAction::Mcp { .. } => unreachable!("`run` serves mcp before dispatch"),
    }
}

/// Where a sandbox lives. `status`, `env`, `logs`, `down` and `destroy`
/// work from this alone, so a project whose sources no longer compile can
/// still stop its sandbox.
pub(super) struct Place {
    pub(super) root: PathBuf,
    pub(super) env: String,
}

impl Place {
    fn find(start: &Path, named: Option<&str>) -> std::result::Result<(Self, Option<Project>), Fail> {
        let root = infra_link::owning_root(start)
            .ok_or_else(|| Fail::new("AIN303", format!("no AxiomDeps.toml at or above {}", start.display())))?;
        let project = Project::load(start);
        let env = match (named, &project) {
            (_, Ok(p)) => p.environment(named)?,
            (Some(n), Err(_)) => n.to_owned(),
            (None, Err(load)) => {
                // The project does not compile: the single sandbox folder, if any.
                let dirs: Vec<String> = std::fs::read_dir(root.join(SANDBOX_DIR))
                    .map(|rd| {
                        rd.flatten()
                            .filter(|e| e.path().join("engine.json").is_file())
                            .map(|e| e.file_name().to_string_lossy().into_owned())
                            .filter(|n| !n.starts_with('.'))
                            .collect()
                    })
                    .unwrap_or_default();
                match dirs.as_slice() {
                    [one] => one.clone(),
                    _ => return Err(Fail::new(load.code.clone(), format!("{} (pass --env to name the sandbox)", load.message))),
                }
            }
        };
        let root = project.as_ref().map(|p| p.root().to_path_buf()).unwrap_or(root);
        Ok((Self { root, env }, project.ok()))
    }

    fn supervisor(&self) -> Supervisor {
        Supervisor::new(sandbox_paths(&self.root, &self.env), &self.root, &self.env, SandboxMode::Local, eng::CLI_VERSION)
    }
}

// ---------------------------------------------------------------------------
// up

/// Each resource with the sandbox engine of its provider.
pub(super) fn planned_resources(plan: &Plan) -> std::result::Result<Vec<PlannedResource>, Fail> {
    let mut out = Vec::new();
    for r in &plan.resources {
        let provider = match plan.provider(&r.provider).map(|x| x.kind) {
            Some(ProviderKind::Aws) => SbProvider::Aws,
            Some(ProviderKind::Gcp) => SbProvider::Gcp,
            // IF13 DC13-7: the local Workers class (no engine process).
            Some(ProviderKind::Cloudflare) => SbProvider::Cloudflare,
            // `local` resources run beside the sandbox, not in it.
            Some(ProviderKind::Local) => continue,
            // SaaS rows call the vendor (or its fake), not the sandbox (IF17 SP-8).
            Some(k) if super::infra_saas::vendor(k).is_some() => continue,
            other => {
                return Err(Fail::new(
                    "AXINFRA_PROVIDER_UNBOUND",
                    format!("{}: provider `{}` ({}) has no sandbox engine", r.id, r.provider, other.map(|k| k.as_str()).unwrap_or("unknown")),
                ))
            }
        };
        out.push(PlannedResource { resource: r.id.clone(), kind: r.kind.as_str().to_owned(), provider });
    }
    Ok(out)
}

/// The sandbox class of every resource (no Docker). A resource the sandbox
/// cannot realise is refused with `AXINFRA_SANDBOX_CLASS`, naming its kind
/// and class, before any engine is installed or started.
pub(super) fn check_classes(resources: &[PlannedResource]) -> std::result::Result<Vec<(String, classes::SandboxClass)>, Fail> {
    classes::check_plan(resources, false).map_err(|e| {
        let class = classes::SandboxClass::Unsupported.as_str();
        Fail::new(e.code, format!("{} (sandbox class: {class})", e.message))
    })
}

/// The region of the environment's first AWS provider that sets one, else
/// the emulator's default.
/// IF9 SBX9 (lead ruling on PR9-4): each AWS `ingress` of an emulated
/// environment is stood in for by a loopback reverse proxy run by this
/// foreground process (`axiom run`), never by Floci's ALB. Routes come from
/// the plan in declaration order; every routed workload's slot `a` target is
/// the local `axiom serve` port. The listener port map goes to
/// `<sandbox>/ingress.json`, and a restart asks for the same ports again.
pub(super) fn ingress_specs(
    plan: &Plan,
    serve_port: u16,
    previous: Option<&infra_sandbox::ingress_proxy::IngressFile>,
) -> Vec<infra_sandbox::ingress_proxy::IngressSpec> {
    use infra_sandbox::ingress_proxy::{HealthCheck, IngressSpec, ListenerPorts, Route};
    let mut out = Vec::new();
    for r in plan.resources.iter().filter(|r| r.kind == infra_model::ResourceKind::Ingress) {
        if plan.provider(&r.provider).map(|x| x.kind) != Some(ProviderKind::Aws) {
            continue; // GCP ingress is `substituted` by the local serve URL itself.
        }
        let mut routes = Vec::new();
        if let Some(TypedValue::List(items)) = r.properties.iter().find(|p| p.name == "routes").map(|p| &p.value) {
            for item in items {
                let TypedValue::Record(fields) = item else { continue };
                let field = |n: &str| fields.iter().find(|f| f.name == n).map(|f| &f.value);
                let path = match field("path") {
                    Some(TypedValue::String(p)) => p.clone(),
                    _ => continue,
                };
                let to = match field("to") {
                    Some(TypedValue::Ref(rf)) => rf.resource.clone(),
                    Some(TypedValue::String(s)) => s.clone(),
                    _ => continue,
                };
                routes.push(Route { path, to });
            }
        }
        let targets = routes.iter().map(|rt| (rt.to.clone(), serve_port)).collect();
        let ports = previous
            .and_then(|f| f.ingresses.iter().find(|i| i.resource == r.id))
            .map(|i| {
                let port_of = |cloud: u16| {
                    i.listeners.iter().find(|l| l.port == cloud).and_then(|l| l.local.rsplit_once(':')).and_then(|(_, p)| p.parse().ok()).unwrap_or(0)
                };
                ListenerPorts { https: port_of(443), http: port_of(80) }
            })
            .unwrap_or_default();
        out.push(IngressSpec { resource: r.id.clone(), routes, targets, health: HealthCheck::default(), ports });
    }
    out
}

/// Start the stand-ins of `env`'s AWS ingresses (none: nothing starts) and
/// record them in `ingress.json`. The proxies stop when the returned values
/// are dropped.
pub(crate) async fn start_ingresses(
    root: &Path,
    env: &str,
    serve_port: u16,
) -> std::result::Result<Vec<infra_sandbox::ingress_proxy::IngressProxy>, Fail> {
    use infra_sandbox::ingress_proxy::{read_records, write_records, IngressProxy};
    let p = Project::load(root)?;
    let paths = sandbox_paths(p.root(), env);
    let previous = read_records(&paths).ok().flatten();
    let specs = ingress_specs(p.plan(), serve_port, previous.as_ref());
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    let mut proxies = Vec::new();
    for spec in specs {
        let mut retry = spec.clone();
        // A port recorded by an earlier run may be taken now: let the OS choose.
        let proxy = match IngressProxy::start(spec).await {
            Ok(x) => x,
            Err(_) => {
                retry.ports = Default::default();
                IngressProxy::start(retry).await?
            }
        };
        eprintln!("Ingress {} (local stand-in for the AWS load balancer): {}", proxy.record().resource, proxy.url());
        proxies.push(proxy);
    }
    write_records(&paths, &proxies.iter().map(|x| x.record()).collect::<Vec<_>>())?;
    Ok(proxies)
}

pub(super) fn aws_region(plan: &Plan, penv: &PlanEnvironment) -> String {
    let params = infra_engine::resolve::parameter_values(plan, penv);
    for prov in plan.providers.iter().filter(|p| p.kind == ProviderKind::Aws) {
        let setting = penv.providers.iter().find(|x| x.provider == prov.id).and_then(|x| x.settings.iter().find(|s| s.name == "region"));
        let value = match setting.map(|s| &s.value) {
            Some(TypedValue::Parameter(id)) => params.get(id).cloned(),
            Some(v) => Some(v.clone()),
            None => None,
        };
        if let Some(TypedValue::String(region)) = value {
            return region;
        }
    }
    DEFAULT_REGION.to_owned()
}

/// Warn once per `up` when `.axiom/` would be committed (it holds minted keys).
fn warn_unignored(root: &Path) {
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["check-ignore", "-q", SANDBOX_DIR])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    if status.is_ok_and(|s| s.code() == Some(1)) {
        eprintln!("Warning: .axiom/ is not ignored by git; it holds the sandbox keys and data. Add `.axiom/` to .gitignore.");
    }
}

/// The external GCP emulator of a GCP plan, or why there is none.
async fn gcp_engine(env: &str) -> std::result::Result<Value, Fail> {
    if !cfg!(feature = "infra-gcp") {
        return Err(Fail::new(
            "AXINFRA_ENGINE_PLATFORM",
            format!("`{env}` uses Google Cloud, and the managed GCP sandbox engine is not available on this platform yet"),
        ));
    }
    gcp_emulator(env).await
}

/// The GCP emulator named by `AXIOM_INFRA_GCP_ENDPOINT` (loopback only), if
/// it answers. Driven Terraform roots use it without the GCP driver.
async fn gcp_emulator(env: &str) -> std::result::Result<Value, Fail> {
    let unavailable = || {
        Fail::new(
            "AXINFRA_ENGINE_PLATFORM",
            format!("`{env}` uses Google Cloud, and the managed GCP sandbox engine is not available on this platform yet"),
        )
    };
    let Some(endpoint) = std::env::var(eng::GCP_ENDPOINT_ENV).ok().filter(|v| !v.is_empty()) else {
        return Err(unavailable());
    };
    let url = reqwest::Url::parse(&endpoint).map_err(|e| Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("{}: {e}", eng::GCP_ENDPOINT_ENV)))?;
    let loopback = matches!(url.host_str(), Some("127.0.0.1") | Some("localhost") | Some("[::1]") | Some("::1"));
    if !loopback {
        return Err(Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("{} must name a loopback address, not {endpoint}", eng::GCP_ENDPOINT_ENV)));
    }
    let client = reqwest::Client::builder().timeout(Duration::from_secs(3)).build().map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", e.to_string()))?;
    client
        .get(url.clone())
        .send()
        .await
        .map_err(|e| Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("the GCP emulator at {endpoint} does not answer: {e}")))?;
    Ok(json!({"provider": "gcp", "engine": "external", "endpoint": endpoint, "running": true}))
}

pub(super) async fn up(p: &Project, env: &str) -> Res {
    let penv = p.emulated(env)?;
    refuse_stale(p.root(), env)?;
    // IF10 (DC10-16): an axiomCloud-only environment's sandbox is the local Axiom Cloud.
    if super::infra_sandbox_axiom::serves(p.plan()) {
        return super::infra_sandbox_axiom::up(p, env).await;
    }
    let plan = p.plan();
    // Classes first: a resource the sandbox cannot realise fails before any
    // engine is installed or started.
    let resources = planned_resources(plan)?;
    let classes = check_classes(&resources)?;
    super::infra_saas::check_classes(plan)?;
    let uses = |k: ProviderKind| plan.providers.iter().any(|x| x.kind == k);
    // Driven Terraform roots (IF16 TD-6) use the GCP emulator named by
    // AXIOM_INFRA_GCP_ENDPOINT through their override file, not the driver.
    let driven = super::infra_driven::has_driven(plan);
    let gcp_for_driven = driven && std::env::var(eng::GCP_ENDPOINT_ENV).ok().is_some_and(|v| !v.is_empty());
    let gcp = if uses(ProviderKind::Gcp) {
        Some(gcp_engine(env).await?)
    } else if gcp_for_driven {
        Some(gcp_emulator(env).await?)
    } else {
        None
    };
    warn_unignored(p.root());

    let mut engines = Vec::new();
    let mut human = Vec::new();
    if let Some(g) = &gcp {
        human.push(format!("GCP: using the emulator at {}", g["endpoint"].as_str().unwrap_or("")));
        engines.push(g.clone());
    }
    let mut minted = false;
    let mut seed_target = None;
    if uses(ProviderKind::Aws) {
        let engine = aws_engine()?;
        let installer = installer()?;
        let installed = engine.ensure_installed(&installer, &Stderr).await?;
        let sup = p.supervisor(env);
        let lock = sup.lock("infra sandbox up", &Stderr)?;
        let secrets = sup.load_or_create_credentials()?.secrets();
        let mut config = EngineConfig::local(&sup.paths.root, 0, Some(&aws_region(plan, penv)), secrets);
        // IF12 DC12-18: Lambda's process executor, for tests only (a release CLI refuses it).
        if let Some(hot) = super::infra_functions::test_lambda_executor()? {
            config.lambda_process_executor = true;
            config.lambda_hot_reload_paths = hot;
        }
        let outcome = sup.up_locked(&engine, &installed, config, &Stderr).await?;
        // DC8-20: every workload's user with its derived policy (from the
        // state of the last apply; `refresh_workload_keys` updates them
        // after each apply).
        let creds = sup.bootstrap(&engine, &outcome.endpoint, &outcome.record.region, workload_policies(p, env)?).await?;
        minted = !creds.deployer.access_key_id.is_empty();
        if minted {
            seed_target = Some((outcome.endpoint.clone(), outcome.record.region.clone(), creds.deployer.clone()));
        }
        drop(lock);
        let r = &outcome.record;
        human.push(format!(
            "AWS: {} {} at {} (pid {}, port {}{})",
            if outcome.reused { "already running" } else { "started" },
            r.id,
            r.endpoint,
            r.pid.unwrap_or_default(),
            r.port,
            if outcome.reused { String::new() } else { format!(", ready in {} ms", outcome.startup.as_millis()) },
        ));
        engines.push(json!({
            "provider": "aws", "engine": r.id, "version": r.version, "platform": r.platform,
            "endpoint": r.endpoint, "port": r.port, "pid": r.pid, "region": r.region, "accountId": r.account_id,
            "reused": outcome.reused, "startupMs": outcome.startup.as_millis() as u64,
            "storage": r.storage.as_str(), "permissions": "enforced", "docker": false,
        }));
    }
    // IF13 DC13-7: `cloudflare` is the local Workers class. Nothing starts
    // here: the engine's local driver names the storage, and `axiom run`
    // serves the Worker from `wrangler dev --local` over the same folder.
    if uses(ProviderKind::Cloudflare) && super::infra_cloudflare::uses_cloudflare(plan) {
        let dir = super::infra_cloudflare::workers_state_dir(p.root(), env);
        human.push(format!("Cloudflare: local Workers (no emulator process; storage in {}; `axiom run` serves the Worker on loopback)", dir.display()));
        engines.push(json!({
            "provider": "cloudflare", "engine": "local-workers", "persistTo": dir, "wrangler": super::worker_run::WRANGLER_VERSION,
            "reused": false, "port": null, "pid": null, "docker": false, "account": "none",
        }));
    }
    if engines.is_empty() && !driven {
        return Err(Fail::new("AXINFRA_PROVIDER_UNBOUND", format!("`{env}` declares no AWS, GCP or Cloudflare provider; there is nothing to start")));
    }
    let mut class_map: BTreeMap<String, String> = classes.iter().map(|(r, c)| (r.clone(), c.as_str().to_owned())).collect();
    // IF12 DC12-17: function workloads the sandbox runs as local processes, and the
    // emulator's own cell where it differs (GCP: unsupported).
    let target = eng::target(p, env).await;
    let mut emulator_map: BTreeMap<String, String> = BTreeMap::new();
    if let Ok((t, _)) = &target {
        for (r, class, emulator) in super::infra_functions::classes(&super::infra_functions::substituted(t, plan)) {
            class_map.insert(r.clone(), class.to_owned());
            if let Some(e) = emulator {
                emulator_map.insert(r, e.to_owned());
            }
        }
    }
    if !class_map.is_empty() {
        human.push(format!("Classes: {}", class_map.iter().map(|(r, c)| format!("{r} {c}")).collect::<Vec<_>>().join(", ")));
    }
    // The fidelity report once something is applied (probes are read-only).
    let mut j_driven: Option<Value> = None;
    let mut j = json!({
        "environment": env,
        "sandboxDir": sandbox_paths(p.root(), env).root,
        "engines": engines,
        "classes": class_map,
        "deployerKey": if minted { "minted" } else { "none" },
    });
    if !emulator_map.is_empty() {
        j["emulatorClasses"] = json!(emulator_map);
    }
    // Driven roots (IF16 TD-6): what they will target in this sandbox;
    // a hosted sandbox or an AWS engine without a deployer key refuses here.
    if driven {
        let t = p.supervisor(env).driven_targets()?;
        let roots: Vec<&str> = infra_engine::driven::driven_roots(plan).iter().map(|r| r.root.as_str()).collect();
        let gcp_url = gcp.as_ref().and_then(|g| g["endpoint"].as_str().map(str::to_owned));
        j_driven = Some(json!({"roots": roots, "stateDir": t.state_dir.join(infra_sandbox::supervisor::DRIVEN_STATE_DIR),
                               "aws": t.aws.as_ref().map(|a| a.endpoint.clone()), "gcp": gcp_url}));
        human.push(format!(
            "Driven Terraform roots: {} (state under {}; apply with `axiom infra apply --env {env}`)",
            roots.join(", "),
            t.state_dir.join(infra_sandbox::supervisor::DRIVEN_STATE_DIR).display()
        ));
    }
    if let Some(d) = j_driven.take() {
        j["driven"] = d;
    }
    // GCP-only: a report only when function workloads are substituted (C12-9).
    let target = target.ok().filter(|(t, run)| run.is_some() || !super::infra_functions::substituted(t, plan).is_empty());
    if let Some((target, run)) = target {
        if let Ok((fidelity, text)) = eng::fidelity_report(p, env, None, &target, run.as_ref(), Vec::new()).await {
            if !fidelity.is_null() {
                j["fidelity"] = fidelity;
                human.push(text.trim_end().to_owned());
            }
        }
    }
    let summary: Vec<String> = engines
        .iter()
        .map(|e| match e["provider"].as_str() {
            Some("cloudflare") => "local-workers ready (no process)".to_owned(),
            _ => format!("{} {} on port {}", e["engine"].as_str().unwrap_or(""), if e["reused"] == true { "reused" } else { "started" }, e["port"]),
        })
        .collect();
    record(p.root(), env, EventKind::Up, format!("sandbox up: {}", summary.join(", ")), None);
    // Seeds of resources that exist but were never seeded (IF5 DC5-16).
    // Instance templates have no plain-environment state at `sandbox up`;
    // each instance loads its seeds when applied (`apply --instance`).
    let is_template = p.plan().environment(env).is_some_and(|e| e.instances.is_some());
    if let Some((endpoint, region, deployer)) = seed_target.filter(|_| !is_template) {
        match super::infra_seed::load(p, env, None, endpoint.clone(), &region, &deployer, &super::infra_seed::Scope::New).await {
            Ok(Some((seeds, text))) => {
                j["seeds"] = seeds;
                if !text.is_empty() {
                    human.push(text);
                }
                // The link step pins each secret's seeded version.
                if let Err(f) = super::infra_seed::refresh_secret_versions(p, env, None, endpoint, &region, &deployer).await {
                    j["secretVersionsError"] = json!(f.message);
                }
            }
            Ok(None) => {}
            Err(f) => {
                let seeds = f.data.get("seeds").cloned().unwrap_or(Value::Null);
                j["seeds"] = seeds;
                let message = format!("the sandbox is up, but loading seeds failed: {}", f.message);
                let exit = f.exit;
                return Err(Fail::new(f.code, message).exit(exit).data(j));
            }
        }
    }
    Ok(Done::ok(j, format!("Sandbox `{env}` is ready.\n{}", human.join("\n"))))
}

// ---------------------------------------------------------------------------
// status, env, logs

fn uptime(record: &EngineRecord) -> Option<u64> {
    let started = record.started_at.as_deref().and_then(install::parse_rfc3339)?;
    infra_sandbox::util::unix_now().checked_sub(started)
}

fn liveness_word(l: &Liveness) -> &'static str {
    match l {
        Liveness::Running => "running",
        Liveness::Stale(_) => "stale",
        Liveness::Hung(_) => "hung",
        Liveness::Stopped => "stopped",
    }
}

async fn status(place: &Place) -> Res {
    let env = &place.env;
    let sup = place.supervisor();
    let file = sup.read_state()?;
    let engine = aws_engine()?;
    let rows = sup.status(&engine).await?;
    let engines: Vec<Value> = rows
        .iter()
        .map(|(r, l)| {
            let detail = match l {
                Liveness::Stale(d) | Liveness::Hung(d) => Some(d.clone()),
                _ => None,
            };
            json!({
                "provider": r.provider.as_str(), "engine": r.id, "version": r.version, "status": liveness_word(l),
                "running": *l == Liveness::Running, "detail": detail, "pid": r.pid, "port": r.port,
                "endpoint": r.endpoint, "region": r.region, "startedAt": r.started_at,
                "uptimeSeconds": if *l == Liveness::Running { uptime(r) } else { None },
            })
        })
        .collect();
    let fidelity = std::fs::read(sup.paths.fidelity()).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let sandbox_status = file.as_ref().map(|f| serde_json::to_value(f.status).unwrap_or(Value::Null));
    let human = match &file {
        None => format!("Sandbox `{env}`: not created (run `axiom infra sandbox up`)"),
        Some(f) => {
            let mut h = format!("Sandbox `{env}`: {}", serde_json::to_value(f.status).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default());
            for (r, l) in &rows {
                h.push_str(&format!("\n  {} {} {}", r.provider.as_str(), r.id, liveness_word(l)));
                match l {
                    Liveness::Running => h.push_str(&format!(" at {} (pid {}, up {} s)", r.endpoint, r.pid.unwrap_or_default(), uptime(r).unwrap_or(0))),
                    Liveness::Stale(d) | Liveness::Hung(d) => h.push_str(&format!(": {d}; run `axiom infra sandbox up` to recover")),
                    Liveness::Stopped => h.push_str(&format!(" (port {} kept)", r.port)),
                }
            }
            if f.status == SandboxStatus::Applying {
                h.push_str("\n  An apply did not finish; run `axiom infra apply` to complete it.");
            }
            h
        }
    };
    Ok(Done::ok(
        json!({
            "environment": env,
            "sandboxDir": sup.paths.root,
            "sandboxStatus": sandbox_status,
            "planSha256": file.as_ref().and_then(|f| f.plan_sha256.clone()),
            "appliedAt": file.as_ref().and_then(|f| f.applied_at.clone()),
            "engines": engines,
            "fidelity": fidelity,
        }),
        human,
    ))
}

/// The running AWS engine of a sandbox and its deployer key.
pub(super) async fn running_at(place: &Place) -> std::result::Result<(EngineRecord, infra_sandbox::sigv4::AccessKey, Supervisor), Fail> {
    let env = &place.env;
    let sup = place.supervisor();
    let engine = aws_engine()?;
    let Some((record, live)) = sup.status(&engine).await?.into_iter().next() else {
        return Err(Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("no sandbox is running for `{env}`; run `axiom infra sandbox up`")));
    };
    if live != Liveness::Running {
        let why = match &live {
            Liveness::Stale(d) | Liveness::Hung(d) => format!(" ({d})"),
            Liveness::Running | Liveness::Stopped => String::new(),
        };
        return Err(Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("the sandbox for `{env}` is {}{why}; run `axiom infra sandbox up`", liveness_word(&live))));
    }
    let deployer = sup
        .load_or_create_credentials()?
        .deployer
        .ok_or_else(|| Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("the sandbox for `{env}` has no deployer key; run `axiom infra sandbox up`")))?;
    Ok((record, deployer, sup))
}

/// The four values a local process needs to reach the running AWS sandbox:
/// endpoint, region and the sandbox deployer key.
async fn aws_vars(place: &Place) -> std::result::Result<[(&'static str, String); 4], Fail> {
    let (record, deployer, _) = running_at(place).await?;
    Ok([
        ("AWS_ENDPOINT_URL", record.endpoint.clone()),
        ("AWS_REGION", record.region.clone()),
        ("AWS_ACCESS_KEY_ID", deployer.access_key_id.clone()),
        ("AWS_SECRET_ACCESS_KEY", deployer.secret_access_key.clone()),
    ])
}

/// Process variables that would give the backend another AWS identity than
/// the sandbox key (the host's signers read the process environment).
const AWS_IDENTITY_VARIABLES: &[&str] = &[
    "AWS_PROFILE",
    "AWS_DEFAULT_PROFILE",
    "AWS_SESSION_TOKEN",
    "AWS_SECURITY_TOKEN",
    "AWS_ROLE_ARN",
    "AWS_ROLE_SESSION_NAME",
    "AWS_WEB_IDENTITY_TOKEN_FILE",
    "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
];

/// A policy that allows nothing: the inline policy of a declared workload
/// with no approved cloud grant (IAM refuses a policy without statements).
const DENY_ALL_POLICY: &str = r#"{"Version":"2012-10-17","Statement":[{"Effect":"Deny","Action":"*","Resource":"*"}]}"#;

/// DC8-20: workload name → the inline policy of its sandbox user. Every
/// workload the plan declares gets a user; its policy is rendered from the
/// approved grants of its `identity.$workload.<name>` row in the
/// environment's state by the renderer the live identity uses
/// (`infra_aws::policy`), with the emulator's ARNs. A declared workload with
/// no identity row (no approved cloud grant, or not applied yet) gets a
/// policy that allows nothing. The implicit development workload is never
/// recorded, so it has no user.
pub(super) fn workload_policies(p: &Project, env: &str) -> std::result::Result<BTreeMap<String, String>, Fail> {
    use infra_engine::StateStore;
    use infra_model::catalog::identity_row;
    use infra_model::enums::ResourceKind;
    let short = |w: &str| w.strip_prefix("workload.").unwrap_or(w).to_owned();
    let mut out: BTreeMap<String, String> = p.plan().workloads.iter().map(|w| (short(&w.id), DENY_ALL_POLICY.to_owned())).collect();
    let env_key = infra_model::identity::environment_key(env, None);
    let Some(state) = p.store()?.read(&env_key)? else { return Ok(out) };
    for row in state.resources.iter().filter(|r| r.kind == ResourceKind::Identity && r.provider_kind == ProviderKind::Aws) {
        let Some(workload) = identity_row::workload_of(&row.id) else { continue };
        let props: infra_model::driver::Properties = row.properties.iter().map(|x| (x.name.clone(), x.value.clone())).collect();
        let grants = identity_row::grants(&props).map_err(|e| Fail::new("AXINFRA_STATE_INVALID", format!("{}: {e}", row.id)))?;
        let policy = infra_aws::policy::workload_policy_json(&grants)
            .map_err(|e| Fail::new("AXINFRA_SANDBOX_POLICY", format!("the derived policy of {}: {}", row.id, e.message)))?;
        out.insert(short(&workload), policy.unwrap_or_else(|| DENY_ALL_POLICY.to_owned()));
    }
    Ok(out)
}

/// DC8-20: mint or update the sandbox user of every workload with its
/// derived policy (`workload_policies`). An existing workload key keeps
/// working; only its policy changes. The deployer key is untouched and stays
/// with the engine. Called after every apply to a sandbox and before a
/// backend gets its key.
pub(super) async fn refresh_workload_keys(p: &Project, env: &str) -> std::result::Result<infra_sandbox::engine::SandboxCredentials, Fail> {
    let policies = workload_policies(p, env)?;
    let r = eng::running(p, env).await?;
    let engine = aws_engine()?;
    let _lock = r.sup.lock("workload keys", &Stderr)?;
    Ok(r.sup.bootstrap(&engine, &r.record.endpoint(), &r.record.region, policies).await?)
}

/// `axiom run` against a sandbox: give this process (and so the backend's
/// cloud identity, read from the process environment) the sandbox's AWS
/// endpoint and region and the key of the workload that runs the backend
/// (DC8-20, VERIFY-ALL S3): its user carries only the workload's derived
/// policy, so a call the workload was not granted is refused here as in the
/// cloud. A backend no declared workload runs (the implicit development
/// workload) gets the deployer key. Variables naming another AWS identity are
/// removed first, so the backend never reaches a real account. Values are
/// never printed.
pub(crate) async fn use_aws_sandbox_identity(root: &Path, env: &str, backend_alias: &str) -> Result<()> {
    let fail = |f: Fail| anyhow::anyhow!("{}: {}", f.code, f.message);
    let place = Place { root: root.to_path_buf(), env: env.to_owned() };
    let mut vars = aws_vars(&place).await.map_err(fail)?;
    let project = Project::load(root).map_err(fail)?;
    if let axiom_lib::infrastructure::link::WorkloadSelector::Declared(id) = infra_link::run_workload(project.plan(), backend_alias) {
        let name = id.strip_prefix("workload.").unwrap_or(id).to_owned();
        let creds = refresh_workload_keys(&project, env).await.map_err(fail)?;
        let key = creds
            .workloads
            .get(&name)
            .ok_or_else(|| anyhow::anyhow!("AXINFRA_SANDBOX_NOT_READY: the sandbox for `{env}` minted no key for {id}"))?;
        vars[2].1 = key.access_key_id.clone();
        vars[3].1 = key.secret_access_key.clone();
        eprintln!("AWS: the backend runs as {id} (sandbox user axiom-workload-{name}, its derived policy only).");
    }
    for name in AWS_IDENTITY_VARIABLES {
        std::env::remove_var(name);
    }
    for (name, value) in vars {
        if name == "AWS_ENDPOINT_URL" {
            // A service override in the developer's shell would win over
            // AWS_ENDPOINT_URL for Secrets Manager (the runtime reads it first).
            std::env::set_var("AWS_ENDPOINT_URL_SECRETS_MANAGER", &value);
        }
        std::env::set_var(name, value);
    }
    Ok(())
}

async fn env_vars(place: &Place) -> Res {
    let vars = aws_vars(place).await?;
    let human = vars.iter().map(|(k, v)| format!("export {k}={}", shell_quote(v))).collect::<Vec<_>>().join("\n");
    let map: serde_json::Map<String, Value> = vars.iter().map(|(k, v)| ((*k).to_owned(), Value::String(v.clone()))).collect();
    Ok(Done::ok(json!({"environment": place.env, "variables": map}), human))
}

/// Single-quote a value for a POSIX shell when it needs it.
fn shell_quote(v: &str) -> String {
    if !v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:+=@%".contains(c)) {
        v.to_owned()
    } else {
        format!("'{}'", v.replace('\'', "'\\''"))
    }
}

/// The log files of a sandbox, newest first per provider, then the
/// workloads' forwarded lines (`workload-<name>.log`, IF11 DC11-2).
fn log_files(paths: &SandboxPaths) -> Vec<PathBuf> {
    let engines = ["aws", "gcp"].iter().flat_map(|p| [paths.engine_log(p), paths.stdout_log(p)]).filter(|f| f.is_file());
    engines.chain(super::infra_logfwd::workload_logs(paths)).collect()
}

fn logs(place: &Place, lines: usize) -> Res {
    let paths = sandbox_paths(&place.root, &place.env);
    let files = log_files(&paths);
    if files.is_empty() {
        return Err(Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("sandbox `{}` has no logs yet; run `axiom infra sandbox up`", place.env)));
    }
    let mut human = String::new();
    let mut j = Vec::new();
    for f in &files {
        let tail = infra_sandbox::supervisor::tail_lines(f, lines);
        human.push_str(&format!("==> {} <==\n{}\n", f.display(), tail.trim_end()));
        j.push(json!({"path": f, "lines": tail.lines().collect::<Vec<_>>()}));
    }
    Ok(Done::ok(json!({"environment": place.env, "files": j}), human))
}

async fn follow_logs(start: &Path, env: Option<&str>, lines: usize) -> std::result::Result<(), Fail> {
    let (place, _) = Place::find(start, env)?;
    let done = logs(&place, lines)?;
    println!("{}", done.human.trim_end());
    let paths = sandbox_paths(&place.root, &place.env);
    let mut offsets: BTreeMap<PathBuf, u64> = log_files(&paths).into_iter().map(|f| (f.clone(), std::fs::metadata(&f).map(|m| m.len()).unwrap_or(0))).collect();
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = tokio::time::sleep(Duration::from_millis(300)) => {}
        }
        for f in log_files(&paths) {
            let len = std::fs::metadata(&f).map(|m| m.len()).unwrap_or(0);
            let at = offsets.entry(f.clone()).or_insert(0);
            if len < *at {
                *at = 0; // rotated or truncated
            }
            if len > *at {
                use std::io::{Read, Seek};
                if let Ok(mut file) = std::fs::File::open(&f) {
                    let mut buf = Vec::new();
                    if file.seek(std::io::SeekFrom::Start(*at)).is_ok() && file.read_to_end(&mut buf).is_ok() {
                        print!("{}", String::from_utf8_lossy(&buf));
                        *at += buf.len() as u64;
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// reset, down, destroy

/// Move the environment's state document aside (the sandbox no longer
/// holds what it describes). Returns where it went.
fn retire_state(p: &Project, env: &str) -> std::result::Result<Option<PathBuf>, Fail> {
    // An instance template's sandbox holds every instance: each instance's
    // document is retired (IF14).
    if p.plan().environment(env).is_some_and(|e| e.instances.is_some()) {
        let dir = p.root().join(".axiom/infrastructure/state");
        if !dir.is_dir() {
            return Ok(None);
        }
        let mut last = None;
        for s in infra_engine::StateStore::list_environments(&p.store()?, env)? {
            if let Some(i) = s.instance.as_deref() {
                last = retire_key(p, env, Some(i))?.or(last);
            }
        }
        return Ok(last);
    }
    retire_key(p, env, None)
}

/// [`retire_state`] of one environment key.
fn retire_key(p: &Project, env: &str, instance: Option<&str>) -> std::result::Result<Option<PathBuf>, Fail> {
    let cx = EnvContext::new(p.plan(), env, instance)?;
    let dir = p.root().join(".axiom/infrastructure/state");
    if !dir.is_dir() {
        return Ok(None);
    }
    let store = p.store()?;
    let path = store.state_path(&cx.env_key);
    if !path.exists() {
        return Ok(None);
    }
    let aside = path.with_extension(format!("json.retired-{}", infra_sandbox::util::unix_now()));
    std::fs::rename(&path, &aside).map_err(|e| Fail::new("AXINFRA_STATE_IO", format!("move {} aside: {e}", path.display())))?;
    // The outputs described resources that are gone too.
    let _ = std::fs::remove_file(infra_link::environment_dir(p.root(), env, instance).join("outputs.json"));
    Ok(Some(aside))
}

async fn reset(p: &Project, env: &str, apply: bool) -> Res {
    p.emulated(env)?;
    let place = Place { root: p.root().to_path_buf(), env: env.to_owned() };
    let engine = aws_engine()?;
    let retired = {
        let (record, _, sup) = running_at(&place).await?;
        let _lock = sup.lock("infra sandbox reset", &Stderr)?;
        engine.reset(&record.endpoint()).await?;
        // Driven roots' state described resources the reset wiped (IF16 TD-6).
        sup.reset_driven_state()?;
        // Reset wipes IAM too: mint the keys again.
        let mut c = sup.load_or_create_credentials()?;
        c.deployer = None;
        c.workloads.clear();
        infra_sandbox::util::write_json(&sup.paths.credentials(), &c, 0o600)?;
        // The state is retired below, so no workload has a derived policy
        // yet: the apply that follows mints the workload users again.
        sup.bootstrap(&engine, &record.endpoint(), &record.region, BTreeMap::new()).await?;
        let retired = retire_state(p, env)?;
        // The data is gone: everything is seeded again by the apply below.
        super::infra_seed::forget(p.root(), env);
        sup.set_status(SandboxStatus::Ready, None)?;
        retired
    };
    record(p.root(), env, EventKind::Reset, "sandbox data wiped, keys minted again", None);
    let mut j = json!({"environment": env, "reset": true, "stateRetiredTo": retired});
    let mut human = format!(
        "Sandbox `{env}` reset; keys minted again{}",
        retired.as_ref().map(|r| format!("; old state moved to {}", r.display())).unwrap_or_default()
    );
    if apply {
        match eng::cmd_apply(p, env, None, &AllowFlags::default(), false).await {
            Ok(done) => {
                refresh_workload_keys(p, env).await?;
                j["apply"] = done.json;
                human.push('\n');
                human.push_str(&done.human);
            }
            Err(fail) => {
                let message = format!("the sandbox was reset, but applying the project failed: {}", fail.message);
                return Err(Fail::new(fail.code, message).exit(fail.exit).data(j));
            }
        }
    }
    Ok(Done::ok(j, human))
}

/// Stop every engine of the sandbox, then prove it: no recorded pid alive
/// and every recorded port free (or held by someone else, reported).
/// What `stop_and_check` stopped and found.
struct Stopped {
    pids: Vec<i32>,
    ports: Vec<u16>,
    held: Vec<Value>,
}

fn stop_and_check(place: &Place, destroy: bool) -> std::result::Result<Stopped, Fail> {
    let sup = place.supervisor();
    let state = sup.read_state()?;
    let pids: Vec<i32> = state.as_ref().map(|s| s.engines.iter().filter_map(|r| r.pid).collect()).unwrap_or_default();
    let ports: Vec<u16> = state.as_ref().map(|s| s.engines.iter().map(|r| r.port).collect()).unwrap_or_default();
    if destroy {
        sup.destroy(&Stderr)?;
    } else {
        sup.down(&Stderr)?;
    }
    let alive: Vec<i32> = pids.iter().copied().filter(|pid| process::alive(*pid)).collect();
    if !alive.is_empty() {
        return Err(Fail::new("AXINFRA_SANDBOX_IDENTITY", format!("engine process(es) {alive:?} are still running after the stop")));
    }
    let held: Vec<Value> = ports
        .iter()
        .filter_map(|port| process::port_listener(*port).map(|pid| json!({"port": port, "pid": pid})))
        .collect();
    Ok(Stopped { pids, ports, held })
}

/// Stop the local database servers of the environment (data kept), so
/// `down` and `destroy` leave no process (part 70 §3.9, phased plan §6.6).
async fn stop_local(place: &Place) -> std::result::Result<Vec<String>, Fail> {
    let env_key = infra_model::identity::environment_key(&place.env, None);
    super::infra_local::stop_environment(&place.root, &env_key)
        .await
        .map_err(|e| Fail::new("AXINFRA_SANDBOX_IDENTITY", format!("a local database server did not stop: {e}")))
}

async fn down(place: &Place) -> Res {
    let sink = super::infra_notify_sink::stop(&sandbox_paths(&place.root, &place.env).root).await;
    let Stopped { mut pids, ports, held } = stop_and_check(place, false)?;
    pids.extend(sink);
    let mut local = stop_local(place).await?;
    // IF13 DC13-18: a Worker that `axiom run` left serving (it stops its
    // `wrangler dev` itself; this covers a killed `axiom run`).
    local.extend(super::worker_run::stop_recorded(&place.root, &place.env));
    let env = &place.env;
    let mut human = if pids.is_empty() {
        format!("Sandbox `{env}` was not running; data kept")
    } else {
        format!("Sandbox `{env}` stopped; data kept (port {} is kept for the next start)", ports.iter().map(u16::to_string).collect::<Vec<_>>().join(", "))
    };
    if !local.is_empty() {
        human.push_str(&format!("\nLocal database server(s) stopped, data kept: {}", local.join(", ")));
    }
    record(&place.root, env, EventKind::Down, if pids.is_empty() { "sandbox down (was not running); data kept" } else { "sandbox down; data kept" }, None);
    let mut done = Done::ok(json!({"environment": env, "stoppedPids": pids, "ports": ports, "portsHeldByOthers": held, "localStopped": local}), human);
    if !held.is_empty() {
        done.human.push_str("\nAnother program now listens on the sandbox port; the next start picks a new one.");
    }
    Ok(done)
}

async fn destroy(place: &Place, project: Option<&Project>) -> Res {
    let env = &place.env;
    // IF10 (DC10-16): stop and remove the local Axiom Cloud first, if this sandbox is one.
    super::infra_sandbox_axiom::destroy_plane(place)?;
    // A stale sandbox at the earlier place is stopped and removed too.
    let mut legacy_pids: Vec<i32> = Vec::new();
    let legacy = legacy_paths(&place.root, env);
    if let Some(old) = &legacy {
        let sup = Supervisor::new(old.clone(), &place.root, env, SandboxMode::Local, eng::CLI_VERSION);
        legacy_pids = sup.read_state()?.map(|s| s.engines.iter().filter_map(|r| r.pid).collect()).unwrap_or_default();
        sup.destroy(&Stderr)?;
        let alive: Vec<i32> = legacy_pids.iter().copied().filter(|pid| process::alive(*pid)).collect();
        if !alive.is_empty() {
            return Err(Fail::new("AXINFRA_SANDBOX_IDENTITY", format!("engine process(es) {alive:?} of the stale sandbox are still running after the stop")));
        }
    }
    let sink = super::infra_notify_sink::stop(&sandbox_paths(&place.root, &place.env).root).await;
    let Stopped { mut pids, .. } = stop_and_check(place, true)?;
    pids.extend(sink);
    pids.extend(legacy_pids);
    let local = stop_local(place).await?;
    let retired = match project {
        Some(p) => retire_state(p, env)?,
        None => None,
    };
    Ok(Done::ok(
        json!({"environment": env, "stoppedPids": pids, "stateRetiredTo": retired, "localStopped": local, "staleRemoved": legacy.as_ref().map(|l| l.root.clone())}),
        format!(
            "Sandbox `{env}` destroyed (folder, data and keys removed){}",
            retired.map(|r| format!("; state moved to {}", r.display())).unwrap_or_default()
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The engine manifest's `minCli` gate passes with this CLI's own
    /// version, in every build (no development-build substitute).
    #[test]
    fn cli_version_meets_the_engine_manifest() {
        let m = embedded_manifest().expect("embedded manifest");
        let v = env!("CARGO_PKG_VERSION");
        for e in &m.engines {
            assert!(!infra_sandbox::manifest::version_lt(v, &e.min_cli), "{v} < {} ({})", e.min_cli, e.id);
        }
    }

    #[test]
    fn aws_engine_is_the_pinned_version() {
        let m = embedded_manifest().unwrap();
        let pinned = m.engine("aws-emulator").unwrap().version.clone();
        assert_eq!(aws_engine().unwrap().descriptor().version, pinned);
    }

    #[test]
    fn shell_quoting() {
        assert_eq!(shell_quote("http://127.0.0.1:4566"), "http://127.0.0.1:4566");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote(""), "''");
    }

    fn project(dir: &Path, body: &str) {
        std::fs::write(dir.join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
        std::fs::write(dir.join("main.acore"), format!("project(id: \"t.infra\", version: \"1.0.0\")\nmodule t.infra\n\n{body}")).unwrap();
    }

    const INGRESS_BODY: &str = "provider cloud(kind: ProviderKind.aws, default: true)\n\
        hostname api(fqdn: \"api.shop.example\", zone: \"shop.example\")\n\
        certificate edge(hostnames: [Hostnames.api])\n\
        ingress edge(\n  routes: [\n    route(path: \"/api/*\", to: Workloads.api),\n    route(path: \"/\", to: Workloads.web),\n  ],\n  hostnames: [Hostnames.api],\n  certificate: Certificates.edge,\n)\n\
        registry images(keep: 10)\n\
        workload api(backend: \"backend\", runtime: WorkloadRuntime.container)\n\
        workload web(backend: \"backend\", runtime: WorkloadRuntime.container)\n\
        environment sandbox(mode: EnvironmentMode.emulated)\n";

    /// IF9 SBX9/CLI9: the AWS ingress stand-in takes the plan's routes in
    /// declaration order, targets every routed workload at the local serve
    /// port, binds loopback only, and records its port map in ingress.json;
    /// a later start asks for the same ports.
    #[tokio::test]
    async fn ingress_stand_ins_follow_the_plan() {
        use infra_sandbox::ingress_proxy::{read_records, Route};
        let backend = |dir: &Path| {
            std::fs::write(dir.join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n\n[projects.backend]\npath = \"backend\"\nkind = \"backend\"\n").unwrap();
            std::fs::create_dir_all(dir.join("backend")).unwrap();
        };
        let dir = tempfile::tempdir().unwrap();
        project(dir.path(), INGRESS_BODY);
        backend(dir.path());
        let p = Project::load(dir.path()).unwrap_or_else(|f| panic!("{}: {}", f.code, f.message));
        let specs = ingress_specs(p.plan(), 4100, None);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].resource, "ingress.edge");
        assert_eq!(
            specs[0].routes,
            [Route { path: "/api/*".into(), to: "workload.api".into() }, Route { path: "/".into(), to: "workload.web".into() }]
        );
        assert_eq!(specs[0].targets, BTreeMap::from([("workload.api".to_owned(), 4100), ("workload.web".to_owned(), 4100)]));
        assert_eq!((specs[0].ports.https, specs[0].ports.http), (0, 0));

        let proxies = start_ingresses(dir.path(), "sandbox", 1).await.unwrap_or_else(|f| panic!("{}: {}", f.code, f.message));
        assert_eq!(proxies.len(), 1);
        assert!(proxies[0].url().starts_with("http://127.0.0.1:"), "{}", proxies[0].url());
        let file = read_records(&sandbox_paths(dir.path(), "sandbox")).unwrap().expect("ingress.json");
        assert_eq!(file.ingresses.len(), 1);
        assert!(file.ingresses[0].listeners.iter().all(|l| l.local.starts_with("127.0.0.1:")), "{:?}", file.ingresses[0].listeners);
        let again = ingress_specs(p.plan(), 4100, Some(&file));
        assert_eq!(again[0].ports, proxies[0].ports(), "a restart asks for the recorded ports");
        drop(proxies);
        // GCP ingresses get no stand-in (substituted by the local serve URL).
        let gcp = tempfile::tempdir().unwrap();
        project(gcp.path(), &INGRESS_BODY.replace("ProviderKind.aws", "ProviderKind.gcp"));
        backend(gcp.path());
        if let Ok(p) = Project::load(gcp.path()) {
            assert!(ingress_specs(p.plan(), 4100, None).is_empty());
        }
    }

    #[tokio::test]
    async fn class_refusal_happens_before_any_engine() {
        let dir = tempfile::tempdir().unwrap();
        project(
            dir.path(),
            "provider cloud(kind: ProviderKind.aws, default: true)\ncache sessions(memory: 2Gi)\nenvironment sandbox(mode: EnvironmentMode.emulated)\n",
        );
        // No engine root is consulted: the class check fails first.
        let fail = dispatch(dir.path(), &SandboxAction::Up { env: None, watch: false, cloud: false, instance: None, no_wait: false }).await.err().expect("refused");
        assert_eq!(fail.code, "AXINFRA_SANDBOX_CLASS", "{}", fail.message);
        assert!(fail.message.contains("cache"), "{}", fail.message);
        assert!(fail.message.contains("cannot run in a sandbox") && fail.message.contains("(sandbox class: unsupported)"), "{}", fail.message);
        assert!(!fail.message.contains("opt Docker in"), "{}", fail.message);
        assert!(!dir.path().join(SANDBOX_DIR).exists());
    }

    /// A sandbox recorded at the earlier place is refused as stale (with the
    /// destroy command), never moved, and never mistaken for the new place.
    #[tokio::test]
    async fn a_sandbox_at_the_old_place_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path(), "provider cloud(kind: ProviderKind.aws, default: true)\nbucket files()\nenvironment sandbox(mode: EnvironmentMode.emulated)\n");
        let old = dir.path().join(".axiom/infrastructure/sandbox/sandbox");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("engine.json"), "{}").unwrap();
        for action in [SandboxAction::Status { env: None, cloud: false, instance: None }, SandboxAction::Up { env: None, watch: false, cloud: false, instance: None, no_wait: false }, SandboxAction::Down { env: None, cloud: false, instance: None, yes: false }] {
            let fail = dispatch(dir.path(), &action).await.err().expect("refused");
            assert_eq!(fail.code, "AXINFRA_SANDBOX_CONFIG_DRIFT", "{}", fail.message);
            assert!(fail.message.contains("axiom infra sandbox destroy --env sandbox"), "{}", fail.message);
        }
        assert!(old.join("engine.json").is_file(), "never moved silently");
        assert!(!dir.path().join(SANDBOX_DIR).exists());
        assert_eq!(sandbox_paths(dir.path(), "sandbox").root, dir.path().join(".axiom/infrastructure/.sandbox/sandbox"));
    }

    #[tokio::test]
    async fn live_environments_have_no_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        project(
            dir.path(),
            "provider cloud(kind: ProviderKind.aws, default: true)\nparameter account(type: String)\nbucket b(access: BucketAccess.private)\nenvironment sandbox(mode: EnvironmentMode.emulated)\nenvironment prod(mode: EnvironmentMode.live) {\n  parameter account(value: \"123456789012\")\n  provider cloud(region: \"eu-west-2\", account: Parameters.account)\n}\n",
        );
        let fail = dispatch(dir.path(), &SandboxAction::Up { env: Some("prod".into()), watch: false, cloud: false, instance: None, no_wait: false }).await.err().expect("refused");
        assert_eq!(fail.code, "AIN231", "{}", fail.message);
    }

    /// IF17 EGR-NATIVE: a project with two AWS native types gets each type's
    /// own service on the hosted allowlist, as well as Cloud Control.
    #[test]
    fn hosted_egress_names_each_native_types_service() {
        use infra_sandbox::native_egress::hosted_egress;
        let dir = tempfile::tempdir().unwrap();
        project(
            dir.path(),
            "provider cloud(kind: ProviderKind.aws, default: true)\nbucket files()\n\
             native jobs(on: Providers.cloud, type: \"AWS::SQS::Queue\", properties: {queueName: \"jobs\"})\n\
             native logs(on: Providers.cloud, type: \"AWS::Logs::LogGroup\", properties: {logGroupName: \"app\"})\n\
             environment sandbox(mode: EnvironmentMode.emulated)\n",
        );
        let p = Project::load(dir.path()).unwrap_or_else(|f| panic!("{}: {}", f.code, f.message));
        let region = aws_region(p.plan(), p.emulated("sandbox").unwrap_or_else(|f| panic!("{}", f.message)));
        let egress = hosted_egress(p.plan(), &region).unwrap_or_else(|e| panic!("{}: {}", e.code, e.message));
        assert_eq!(egress.services, ["cloudcontrol", "cloudwatchlogs", "iam", "s3", "sqs"]);
        assert_eq!(
            egress.native_hosts,
            [format!("cloudcontrolapi.{region}.amazonaws.com"), format!("logs.{region}.amazonaws.com"), format!("sqs.{region}.amazonaws.com")]
        );
    }

    /// IF17 EGR-NATIVE: a namespace with no mapping is refused, never guessed.
    #[test]
    fn hosted_egress_refuses_an_unknown_namespace() {
        use infra_sandbox::native_egress::hosted_egress;
        let dir = tempfile::tempdir().unwrap();
        project(
            dir.path(),
            "provider cloud(kind: ProviderKind.aws, default: true)\n\
             native jobs(on: Providers.cloud, type: \"AWS::SQS::Queue\", properties: {queueName: \"jobs\"})\n\
             native pool(on: Providers.cloud, type: \"AWS::Cognito::UserPool\", properties: {userPoolName: \"p\"})\n\
             environment sandbox(mode: EnvironmentMode.emulated)\n",
        );
        let p = Project::load(dir.path()).unwrap_or_else(|f| panic!("{}: {}", f.code, f.message));
        let e = hosted_egress(p.plan(), "eu-west-2").expect_err("refused");
        assert_eq!(e.code, "AXINFRA_SANDBOX_NATIVE_SERVICE", "{}", e.message);
        assert!(e.message.contains("native.pool (AWS::Cognito::UserPool: namespace `Cognito` has no hosted egress mapping)"), "{}", e.message);
        assert!(!e.message.contains("native.jobs"), "{}", e.message);
    }

    #[tokio::test]
    async fn status_and_down_without_a_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path(), "provider cloud(kind: ProviderKind.aws, default: true)\nbucket b(access: BucketAccess.private)\nenvironment sandbox(mode: EnvironmentMode.emulated)\n");
        let done = dispatch(dir.path(), &SandboxAction::Status { env: None, cloud: false, instance: None }).await.unwrap_or_else(|f| panic!("{}: {}", f.code, f.message));
        assert!(done.human.contains("not created"), "{}", done.human);
        let done = dispatch(dir.path(), &SandboxAction::Down { env: None, cloud: false, instance: None, yes: false }).await.unwrap_or_else(|f| panic!("{}: {}", f.code, f.message));
        assert!(done.human.contains("was not running"), "{}", done.human);
        let fail = dispatch(dir.path(), &SandboxAction::Env { env: None, cloud: false, instance: None }).await.err().expect("not running");
        assert_eq!(fail.code, "AXINFRA_SANDBOX_NOT_READY");
    }
}
