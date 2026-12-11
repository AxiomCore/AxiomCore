//! `axiom infra`: the offline infrastructure commands of IF1 (design contract
//! §2.4, A17). `check`, `build`, `fmt`, `inspect` and `graph` compile an
//! infrastructure project (`AxiomDeps.toml` with `type = "infrastructure"`)
//! with acore's pure infrastructure compiler. No network, no credentials, no
//! Cloud configuration: every subcommand is local (`is_local_command`).
//! The engine subcommands (`plan`, `apply`, `drift`, `destroy`, `outputs`,
//! `status`) live in `infra_engine`, and `approve`, `adopt` and `state` in
//! their own modules; they drive emulated environments (the local sandbox)
//! and live ones (credentials, account guard, remote state store).
//!
//! Conventions: `--json` prints one JSON object on stdout (status goes to
//! stderr); exit 0 on success, 1 on a failed check, build, `fmt --check` or
//! unreadable input, 2 for an invalid command line (clap).
use anyhow::{bail, Context, Result};
use acore::infrastructure::{self, diagnostics, project, CompileOutput, Diagnostic, ProjectInput};
use axiom_lib::infrastructure::plan::Origin;
use axiom_lib::infrastructure::{InfrastructureContractIR, Plan, Sha256Digest};
use axiom_lib::package::{DecodedAxiomPackage, PackageIdentity};
use clap::{Args, Subcommand, ValueEnum};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Check, build, format and explore an infrastructure project, offline.
///
/// The project is the folder whose AxiomDeps.toml says `type = "infrastructure"`.
/// It is found from the current directory, or from `--project`. Nothing here
/// reads credentials or talks to a cloud.
#[derive(Debug, Args)]
pub struct InfraArgs {
    /// Infrastructure project folder (or any folder inside it). Defaults to the current directory.
    #[arg(long, global = true, value_name = "DIR")]
    pub project: Option<PathBuf>,
    /// Entry source file, relative to the project folder. Defaults to main.acore.
    #[arg(long, global = true, value_name = "FILE")]
    pub entry: Option<String>,
    /// Print one JSON object on stdout instead of text.
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub action: InfraAction,
}

#[derive(Debug, Subcommand)]
pub enum InfraAction {
    /// Type-check the project and print its diagnostics. Writes nothing.
    ///
    /// Exits 1 when there is any error; warnings alone exit 0.
    Check,
    /// Compile the project into its contract package and private plan.
    ///
    /// Writes `.axiom/contracts/<name>.axiom` (the public contract package) and
    /// `.axiom/contracts/<name>.plan.json` (the private plan), where <name> is the
    /// last segment of `project(id:)`. Both files are owner-only and are replaced
    /// together; nothing is written when the project has an error.
    Build {
        /// Write the two files into this folder instead of .axiom/contracts.
        #[arg(long, value_name = "DIR")]
        out_dir: Option<PathBuf>,
    },
    /// Format infrastructure sources in the canonical style.
    ///
    /// Without --write or --check, prints the formatted source on stdout.
    /// With no FILE, formats every source the entry imports.
    Fmt {
        /// Rewrite files in place.
        #[arg(long, conflicts_with = "check")]
        write: bool,
        /// Change nothing; exit 1 if any file is not formatted.
        #[arg(long)]
        check: bool,
        /// Source files to format (default: the project's sources).
        #[arg(value_name = "FILE")]
        files: Vec<PathBuf>,
    },
    /// Summarise a project, a built contract package (.axiom) or a plan (.plan.json).
    ///
    /// With --json, prints the document as decoded and validated: the contract
    /// for a package, the plan for a plan file, both for a project.
    Inspect {
        /// A project folder, a .axiom package or a .plan.json plan. Defaults to the project.
        #[arg(value_name = "PATH")]
        path: Option<PathBuf>,
    },
    /// Print the resource dependency graph of the project.
    ///
    /// Presentation output only: the text, DOT and JSON shapes are not a
    /// versioned format.
    Graph {
        /// Output shape. --json is the same as --format json.
        #[arg(long, value_enum, default_value_t = GraphFormat::Text)]
        format: GraphFormat,
    },
    /// Generate a workload's deployment files for one environment.
    ///
    /// Builds the project and its backend, then writes deployment.json,
    /// link.json and, when they apply, delivery.json, secrets.toml and
    /// outputs.json under .axiom/infrastructure/<env>/<workload>/ (owner-only;
    /// nothing is written when the link fails). Without --workload, every
    /// declared workload is linked; with none declared, the development
    /// workload `_dev` of the single backend project. A live environment is
    /// linked against the outputs and approved authority of its last
    /// `axiom infra apply`; a backend that asks for more is refused (AIN350).
    Link {
        /// Environment to link (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
        /// Environment instance.
        #[arg(long, value_name = "NAME")]
        instance: Option<String>,
        /// Workload to link (`api` or `workload.api`; `_dev` for the development workload).
        #[arg(long, value_name = "NAME")]
        workload: Option<String>,
        /// Print the derivation and write nothing (no builds are written either).
        #[arg(long)]
        dry_run: bool,
        /// Where the backend runs.
        #[arg(long, value_enum, default_value_t = super::infra_link::LinkTarget::Development)]
        target: super::infra_link::LinkTarget,
    },
    /// Pin the backend and database projects' current artifacts in
    /// .axiom/AxiomProjects.lock (owner-only). Builds nothing.
    Lock,
    /// Read a Terraform root's evidence and report what Axiom can use from it
    /// (`capture`, `status`, `report`). Never writes to Terraform resources.
    Import(super::infra_import::ImportArgs),
    /// Compute the change set of an environment against its state (Experimental).
    ///
    /// Reads the cloud (the local sandbox for an emulated environment) and
    /// changes nothing there. Prints each resource's action, the risks that
    /// need an --allow-* switch and the workloads' authority changes. A live
    /// environment reads its credentials, checks the account, then reads the
    /// state store configured in AxiomDeps.toml.
    Plan {
        /// Environment (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
        /// Write the change set here, for `apply --plan`.
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
        /// Re-read every resource from the cloud before comparing.
        #[arg(long)]
        refresh: bool,
        /// Environment instance of an instance template (`pr-12`); required for a template.
        #[arg(long, value_name = "NAME")]
        instance: Option<String>,
        /// Skip the cost estimate (no cost.json, no costSha256).
        #[arg(long)]
        no_cost: bool,
        #[command(flatten)]
        driven: super::infra_driven::DrivenFlags,
        /// Add what the change breaks for the project's consumers (backends,
        /// frontends), compared with the last build of the project.
        #[arg(long)]
        impact: bool,
        /// Compare with this old side instead of the last build (a project
        /// folder, a .axiom package, a .plan.json plan or `git:<rev>`); implies --impact.
        #[arg(long, value_name = "OLD")]
        impact_from: Option<String>,
    },
    /// Create, update and delete resources so the environment matches the project (Experimental).
    ///
    /// Plans now, or applies a change set written by `plan --out`. Writes
    /// state under .axiom/infrastructure/state and the environment's
    /// outputs.json. Exits 4 when the change set needs approval.
    Apply {
        /// Environment (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
        /// A change set written by `plan --out`.
        #[arg(long, value_name = "FILE")]
        plan: Option<PathBuf>,
        /// Environment instance of an instance template (`pr-12`); required for a template.
        #[arg(long, value_name = "NAME")]
        instance: Option<String>,
        /// How long a new instance lives (`12h`, `3d`; default and ceiling the
        /// template's maxAge). On a later apply, moves the expiry within that ceiling.
        #[arg(long, value_name = "DURATION", requires = "instance")]
        expires: Option<String>,
        /// Skip the cost estimate.
        #[arg(long)]
        no_cost: bool,
        #[command(flatten)]
        allow: super::infra_engine::AllowFlags,
        /// Keep polling rows that are waiting (a certificate awaiting DNS
        /// validation, a provider operation still running) until they finish
        /// or the provider's limit passes, then apply the rows blocked on them.
        /// Without it, apply exits 0 with a "waiting" summary.
        #[arg(long)]
        wait: bool,
        /// How long --wait waits, in minutes (default: the provider's limit,
        /// 72 hours on AWS, 24 hours elsewhere). Rows still waiting then stay
        /// waiting; the apply succeeds.
        #[arg(long, value_name = "MINUTES", requires = "wait")]
        wait_minutes: Option<u64>,
        #[command(flatten)]
        driven: super::infra_driven::DrivenFlags,
    },
    /// Move a workload's traffic back to its previous version (Experimental).
    ///
    /// The fast path: the previous ECS slot or Cloud Run revision takes the
    /// traffic again. Nothing is built and no migration runs. Refused with
    /// AXINFRA_ROLLBACK_INCOMPATIBLE, naming each difference, when the
    /// previous version no longer fits the environment (its bindings,
    /// deliveries, network, provider, runAs, runtime or scheduler changed),
    /// when there is no previous version, or while a rollout is in flight.
    /// To go further back, apply the previous contract.
    Rollback {
        /// Environment (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
        /// Workload to roll back (`api` or `workload.api`).
        #[arg(value_name = "WORKLOAD")]
        workload: String,
    },
    /// Compare the cloud with state (Experimental).
    ///
    /// Exits 0 with no drift, 2 when drift is found, 3 when an earlier
    /// apply was interrupted.
    Drift {
        /// Environment (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
        /// Environment instance of an instance template (`pr-12`); required for a template.
        #[arg(long, value_name = "NAME")]
        instance: Option<String>,
    },
    /// Delete every resource of an environment (Experimental).
    ///
    /// Resources with `removal: RemovalPolicy.retain` are left in the cloud
    /// and reported. An environment instance is destroyed completely
    /// (retain does not apply), then every provider is listed for anything
    /// the instance still owns; its state is removed only when nothing is
    /// left (otherwise AXINFRA_INSTANCE_LEFTOVER, exit 1).
    Destroy {
        /// Environment (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
        /// Environment instance of an instance template (`pr-12`); required for a template.
        #[arg(long, value_name = "NAME")]
        instance: Option<String>,
        #[command(flatten)]
        allow: super::infra_engine::AllowFlags,
        #[command(flatten)]
        driven: super::infra_driven::DrivenFlags,
    },
    /// Print an environment's outputs, as the last complete apply wrote them (Experimental).
    Outputs {
        /// Environment (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
        /// Environment instance of an instance template (`pr-12`); required for a template.
        #[arg(long, value_name = "NAME")]
        instance: Option<String>,
    },
    /// Print the DNS records an environment needs published by hand (Experimental).
    ///
    /// Lists each hostname record and certificate validation record the
    /// last apply reported, with whether it was seen to resolve. Reads local
    /// state only; no credentials, no cloud.
    Dns {
        /// Environment (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
    },
    /// Show each environment's state, sandbox and outputs (Experimental).
    ///
    /// Reads local files and the sandbox only; no credentials, no cloud.
    Status {
        /// Only this environment.
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
        /// Environment instance of an instance template (`pr-12`); required for a template.
        #[arg(long, value_name = "NAME")]
        instance: Option<String>,
    },
    /// Approve a saved change set of a protected environment by its hash (Experimental).
    ///
    /// Shows the change set written by `plan --out` and asks you to type the
    /// environment's name, then writes an approval signed with your key
    /// beside the environment's state. `apply --plan <file>` uses it. Only a
    /// person at a terminal can approve; CI cannot.
    Approve {
        /// Protected environment.
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
        /// The change set file `plan --out` wrote (with --revoke, its SHA-256 also works).
        #[arg(value_name = "FILE")]
        change: String,
        /// Your Ed25519 private key (PKCS#8 PEM), whose public key is in [approvers]. Never stored.
        #[arg(long, value_name = "FILE")]
        key: Option<PathBuf>,
        /// How long the approval stays valid, 1 to 72 hours.
        #[arg(long, value_name = "HOURS", default_value_t = 24)]
        expires_in_hours: u64,
        /// A note shown to whoever applies.
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,
        /// Withdraw an earlier approval of this change set.
        #[arg(long)]
        revoke: bool,
    },
    /// Inspect an environment's state, break a stale lock, or print the document (Experimental).
    State {
        #[command(subcommand)]
        action: super::infra_state::StateAction,
    },
    /// Show the log lines of an environment's workloads (Experimental).
    ///
    /// Lines are read from the provider's log service (CloudWatch Logs, Cloud
    /// Logging); in the sandbox, from the emulator the backend's lines are
    /// forwarded to. They are shown in time order, merged across workloads.
    /// Reads with the operator's credential (the sandbox key in an emulated
    /// environment).
    Logs(super::infra_logs::LogsArgs),
    /// Show what a change to the project breaks for its consumers.
    ///
    /// Compares an old side (--from) with a new one (--to, default: the
    /// project now) and lists each backend, frontend and importing project
    /// that would fail, with the code it would raise. Offline; writes
    /// nothing unless --out or --relink is given.
    Impact(super::infra_impact::ImpactArgs),
    /// Run the local sandbox of an emulated environment (Experimental).
    ///
    /// The sandbox is a local emulator, installed on first use and verified
    /// against the pins built into this CLI. No Docker and no cloud
    /// credentials are used.
    Sandbox {
        #[command(subcommand)]
        action: super::infra_sandbox::SandboxAction,
    },
    /// Write the project's resources as Terraform files (Experimental).
    ///
    /// `--format tf-json` writes declarative `.tf.json` files for one
    /// environment under `--out` and records their digests in
    /// `.axiom/terraform/emit.lock.json`; an edited file then fails
    /// `axiom infra check` (AIN489). Kinds with no Terraform form (AIN490)
    /// stop the export. Axiom never applies the files.
    Export(super::infra_export::ExportArgs),
    /// Take over existing cloud resources, or move Terraform-owned resources under Axiom (Experimental).
    ///
    /// RESOURCE=IDENTIFIER names a declared resource and the existing
    /// resource's name, ARN, URL or full GCP name; the resource must match the
    /// declaration exactly. Nothing is applied: save the change set with
    /// --out and apply it with `apply --plan`.
    ///
    /// `--from-terraform <alias>` reads the root's fresh evidence, compares,
    /// writes the `removed`/`import` review file and checks that Terraform
    /// forgot the resource, then makes the row Axiom's with removal
    /// protection. Every step only reads the cloud. `--rollback` backs out;
    /// `--release` hands an adopted resource back to Terraform.
    Adopt(super::infra_adopt::AdoptArgs),
    /// List, extend and sweep the instances of an instance template (Experimental).
    ///
    /// An instance is created by `apply --env <template> --instance <name>
    /// [--expires <duration>]` and destroyed by `destroy --instance <name>`.
    /// After its expiry only `destroy`, `instance extend`, `status` and
    /// `instance list` work on it.
    Instance {
        #[command(subcommand)]
        action: super::infra_instance::InstanceAction,
    },
    /// Review infrastructure changes on pull requests from CI (Experimental).
    ///
    /// `ci run` reads the GitHub event and applies, destroys, plans or
    /// sweeps the pull request's instance; `ci comment` posts its one
    /// comment; `ci render` shows a saved change set as that comment.
    Ci {
        #[command(subcommand)]
        action: super::infra_ci::CiAction,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum GraphFormat {
    Text,
    Dot,
    Json,
}

/// A failure that already printed its report; exits 1 with a short line.
fn failed(message: impl Into<String>) -> anyhow::Error {
    super::auth::Exit {
        code: 1,
        message: message.into(),
    }
    .into()
}

pub async fn handle(args: &InfraArgs) -> Result<()> {
    let result = match &args.action {
        InfraAction::Link { env, instance, workload, dry_run, target } => {
            let start = args.project.clone().unwrap_or_else(|| PathBuf::from("."));
            super::infra_link::infra_link(
                &start,
                env.as_deref(),
                instance.as_deref(),
                workload.as_deref(),
                *dry_run,
                *target,
                args.json,
            )
            .await
        }
        InfraAction::Import(import) => {
            super::infra_import::execute(import, args.project.as_deref(), args.entry.as_deref(), args.json)
        }
        InfraAction::Plan { .. }
        | InfraAction::Apply { .. }
        | InfraAction::Rollback { .. }
        | InfraAction::Drift { .. }
        | InfraAction::Destroy { .. }
        | InfraAction::Outputs { .. }
        | InfraAction::Dns { .. }
        | InfraAction::Status { .. } => {
            let start = args.project.clone().unwrap_or_else(|| PathBuf::from("."));
            let (command, opts) = engine_command(&args.action);
            super::infra_engine::run_with(&start, command, &opts, args.json).await
        }
        InfraAction::Instance { action } => {
            let start = args.project.clone().unwrap_or_else(|| PathBuf::from("."));
            super::infra_instance::run(&start, action, args.json).await
        }
        InfraAction::Ci { action } => {
            let start = args.project.clone().unwrap_or_else(|| PathBuf::from("."));
            super::infra_ci::run(&start, action, args.json).await
        }
        InfraAction::Adopt(adopt) => {
            let start = args.project.clone().unwrap_or_else(|| PathBuf::from("."));
            super::infra_adopt::run(&start, adopt, args.json).await
        }
        InfraAction::Sandbox { action } => {
            let start = args.project.clone().unwrap_or_else(|| PathBuf::from("."));
            super::infra_sandbox::run(&start, action, args.json).await
        }
        InfraAction::Approve { env, change, key, expires_in_hours, note, revoke } => {
            let start = args.project.clone().unwrap_or_else(|| PathBuf::from("."));
            let a = super::infra_approve::ApproveArgs {
                env: env.as_deref(),
                change,
                key: key.as_deref(),
                expires_in_hours: *expires_in_hours,
                note: note.as_deref(),
                revoke: *revoke,
            };
            super::infra_approve::run(&start, &a, args.json).await
        }
        InfraAction::State { action } => {
            let start = args.project.clone().unwrap_or_else(|| PathBuf::from("."));
            super::infra_state::run(&start, action, args.json).await
        }
        InfraAction::Logs(logs) => {
            let start = args.project.clone().unwrap_or_else(|| PathBuf::from("."));
            super::infra_logs::run(&start, logs, args.json).await
        }
        InfraAction::Impact(impact) => {
            let start = args.project.clone().unwrap_or_else(|| PathBuf::from("."));
            super::infra_impact::run(&start, impact, args.json).await
        }
        _ => execute(args),
    };
    if result.as_ref().err().is_some_and(|e| e.is::<ClosedPipe>()) {
        // The reader went away (`| head`): stop quietly with the status a
        // shell reports for SIGPIPE (128 + 13), no message, no panic.
        std::process::exit(CLOSED_PIPE_STATUS);
    }
    result
}

/// Exit status after stdout's reader closed the pipe: 128 + SIGPIPE.
pub const CLOSED_PIPE_STATUS: i32 = 141;

/// Stdout was a pipe whose reader closed it.
#[derive(Debug)]
pub struct ClosedPipe;

impl std::fmt::Display for ClosedPipe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stdout closed")
    }
}

impl std::error::Error for ClosedPipe {}

/// Write to stdout. `println!` panics when the reader has closed the pipe;
/// this returns `ClosedPipe` instead, which `handle` turns into a quiet exit.
fn out(text: impl std::fmt::Display) -> Result<()> {
    write_out(&mut std::io::stdout().lock(), text)
}

fn write_out(w: &mut impl Write, text: impl std::fmt::Display) -> Result<()> {
    match write!(w, "{text}").and_then(|()| w.flush()) {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Err(ClosedPipe.into()),
        other => Ok(other?),
    }
}

pub fn execute(args: &InfraArgs) -> Result<()> {
    let start = args.project.clone().unwrap_or_else(|| PathBuf::from("."));
    match &args.action {
        InfraAction::Check => {
            let compiled = compile_at(&start, args.entry.as_deref())?;
            report_check(&compiled, args.json)
        }
        InfraAction::Build { out_dir } => {
            let compiled = compile_at(&start, args.entry.as_deref())?;
            if args.json && compiled.errors() > 0 {
                // The `check --json` document on stdout, as `check` prints it.
                out(format_args!("{}\n", check_json(&compiled)))?;
                return Err(failed(summary_line(&compiled).replace("check failed", "build failed")));
            }
            let built = build(&compiled, out_dir.as_deref(), None)?;
            print_built(&built, args.json)
        }
        InfraAction::Fmt { write, check, files } => {
            fmt(&start, args.entry.as_deref(), files, *write, *check, args.json)
        }
        InfraAction::Inspect { path } => inspect(&start, args.entry.as_deref(), path.as_deref(), args.json),
        InfraAction::Graph { format } => {
            let compiled = compile_at(&start, args.entry.as_deref())?;
            let format = if args.json { GraphFormat::Json } else { *format };
            let plan = compiled_plan(&compiled)?;
            out(format_args!("{}\n", graph(plan, format)))
        }
        InfraAction::Link { .. } => bail!("internal: `infra link` runs through `handle`"),
        InfraAction::Lock => super::infra_link::infra_lock(&start, args.json),
        InfraAction::Import(import) => {
            super::infra_import::execute(import, args.project.as_deref(), args.entry.as_deref(), args.json)
        }
        InfraAction::Export(export) => super::infra_export::execute(export, args.project.as_deref(), args.entry.as_deref(), args.json),
        InfraAction::Plan { .. }
        | InfraAction::Apply { .. }
        | InfraAction::Rollback { .. }
        | InfraAction::Drift { .. }
        | InfraAction::Destroy { .. }
        | InfraAction::Outputs { .. }
        | InfraAction::Dns { .. }
        | InfraAction::Status { .. }
        | InfraAction::Approve { .. }
        | InfraAction::Adopt(_)
        | InfraAction::State { .. }
        | InfraAction::Logs(_)
        | InfraAction::Sandbox { .. }
        | InfraAction::Instance { .. }
        | InfraAction::Ci { .. }
        | InfraAction::Impact(_) => bail!("internal: the engine commands run through `handle`"),
    }
}

/// The engine command of an engine `InfraAction`.
fn engine_command(action: &InfraAction) -> (super::infra_engine::EngineCommand<'_>, super::infra_engine::EngineOpts) {
    use super::infra_engine::{EngineCommand, EngineOpts};
    let opts = |instance: &Option<String>| EngineOpts { instance: instance.clone(), ..EngineOpts::default() };
    match action {
        InfraAction::Plan { env, out, refresh, driven, instance, no_cost, impact, impact_from } => (
            EngineCommand::Plan {
                env: env.as_deref(),
                out: out.as_deref(),
                refresh: *refresh,
                driven,
                impact: *impact || impact_from.is_some(),
                impact_from: impact_from.as_deref(),
            },
            EngineOpts { cost: !*no_cost, ..opts(instance) },
        ),
        InfraAction::Apply { env, plan, allow, wait, wait_minutes, driven, instance, expires, no_cost } => (
            EngineCommand::Apply { env: env.as_deref(), plan: plan.as_deref(), allow: *allow, wait: *wait, driven },
            EngineOpts { expires: expires.clone(), cost: !*no_cost, wait_minutes: *wait_minutes, ..opts(instance) },
        ),
        InfraAction::Drift { env, instance } => (EngineCommand::Drift { env: env.as_deref() }, opts(instance)),
        InfraAction::Destroy { env, allow, driven, instance } => (EngineCommand::Destroy { env: env.as_deref(), allow: *allow, driven }, opts(instance)),
        InfraAction::Outputs { env, instance } => (EngineCommand::Outputs { env: env.as_deref() }, opts(instance)),
        InfraAction::Dns { env } => (EngineCommand::Dns { env: env.as_deref() }, EngineOpts::default()),
        InfraAction::Status { env, instance } => (EngineCommand::Status { env: env.as_deref() }, opts(instance)),
        InfraAction::Rollback { env, workload } => (EngineCommand::Rollback { env: env.as_deref(), workload }, EngineOpts::default()),
        InfraAction::Check
        | InfraAction::Build { .. }
        | InfraAction::Fmt { .. }
        | InfraAction::Inspect { .. }
        | InfraAction::Graph { .. }
        | InfraAction::Link { .. }
        | InfraAction::Lock
        | InfraAction::Import(_)
        | InfraAction::Approve { .. }
        | InfraAction::Export(_)
        | InfraAction::Adopt(_)
        | InfraAction::State { .. }
        | InfraAction::Logs(_)
        | InfraAction::Sandbox { .. }
        | InfraAction::Instance { .. }
        | InfraAction::Ci { .. }
        | InfraAction::Impact(_) => unreachable!("not an engine command"),
    }
}

// ---------------------------------------------------------------------------
// Compilation

/// One compiled project: where it lives, what was read, what came out.
pub struct Compiled {
    pub root: PathBuf,
    pub input: ProjectInput,
    pub output: CompileOutput,
}

impl Compiled {
    pub fn errors(&self) -> usize {
        self.output.diagnostics.iter().filter(|d| d.is_error()).count()
    }
    pub fn warnings(&self) -> usize {
        self.output.diagnostics.len() - self.errors()
    }
}

/// Load the project that owns `start` (a folder or an entry file) and compile
/// it. A project that cannot be loaded (no manifest, unreadable file) yields
/// that one diagnostic, not an I/O error, so `check --json` stays one object.
pub fn compile_at(start: &Path, entry: Option<&str>) -> Result<Compiled> {
    let target = match entry {
        Some(entry) => {
            if Path::new(entry).is_absolute() || entry.split(['/', '\\']).any(|p| p == "..") {
                bail!("--entry must be a path inside the project folder (got `{entry}`)");
            }
            let root = find_root(start).unwrap_or_else(|| start.to_path_buf());
            root.join(entry)
        }
        None => start.to_path_buf(),
    };
    match project::load(&target, &HashMap::new()) {
        Ok((root, input)) => {
            let output = infrastructure::compile(&input);
            Ok(Compiled { root, input, output })
        }
        Err(diagnostic) => Ok(Compiled {
            root: start.to_path_buf(),
            input: ProjectInput::default(),
            output: CompileOutput {
                diagnostics: vec![diagnostic],
                ..Default::default()
            },
        }),
    }
}

/// The nearest folder at or above `start` holding AxiomDeps.toml.
fn find_root(start: &Path) -> Option<PathBuf> {
    let absolute = std::path::absolute(start).ok()?;
    let mut dir = if absolute.is_dir() {
        absolute
    } else {
        absolute.parent()?.to_path_buf()
    };
    loop {
        if dir.join(project::MANIFEST).is_file() {
            return Some(dir);
        }
        if !dir.pop() {
            return None;
        }
    }
}

fn compiled_plan(compiled: &Compiled) -> Result<&Plan> {
    match &compiled.output.plan {
        Some(plan) if compiled.errors() == 0 => Ok(plan),
        _ => {
            eprint!("{}", render_diagnostics(&compiled.output.diagnostics, &compiled.input));
            Err(failed(summary_line(compiled)))
        }
    }
}

fn summary_line(compiled: &Compiled) -> String {
    let (e, w) = (compiled.errors(), compiled.warnings());
    let mut codes: Vec<&str> = compiled.output.diagnostics.iter().filter(|d| d.is_error()).map(|d| d.code).collect();
    codes.dedup();
    format!(
        "infrastructure check failed: {e} error{} ({}), {w} warning{}",
        if e == 1 { "" } else { "s" },
        codes.join(", "),
        if w == 1 { "" } else { "s" }
    )
}

// ---------------------------------------------------------------------------
// Diagnostics

/// 1-based line and column (in characters) of a byte offset.
fn line_column(text: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(text.len());
    let offset = (0..=offset).rev().find(|o| text.is_char_boundary(*o)).unwrap_or(0);
    let before = &text[..offset];
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
    (line, column)
}

fn location(input: &ProjectInput, file: &str, start: usize) -> String {
    if file.is_empty() {
        return "<project>".into();
    }
    match input.files.get(file) {
        Some(text) => {
            let (line, column) = line_column(text, start);
            format!("{file}:{line}:{column}")
        }
        None => file.to_string(),
    }
}

/// `file:line:col: error[AIN123]: message`, one per diagnostic, with
/// `  note: file:line:col: message` lines for related locations.
pub fn render_diagnostics(diagnostics: &[Diagnostic], input: &ProjectInput) -> String {
    let mut out = String::new();
    for d in diagnostics {
        let severity = if d.is_error() { "error" } else { "warning" };
        out.push_str(&format!(
            "{}: {severity}[{}]: {}\n",
            location(input, &d.file, d.span.start),
            d.code,
            d.message
        ));
        for related in &d.related {
            out.push_str(&format!(
                "  note: {}: {}\n",
                location(input, &related.file, related.span.start),
                related.message
            ));
        }
    }
    out
}

/// The `check --json` object (and the `diagnostics` member of the other
/// commands' JSON): the diagnostics in the compiler's shape and order.
pub fn check_json(compiled: &Compiled) -> Value {
    json!({
        "valid": compiled.errors() == 0,
        "project": compiled.root,
        "errors": compiled.errors(),
        "warnings": compiled.warnings(),
        "diagnostics": serde_json::from_str::<Value>(&diagnostics::to_json(&compiled.output.diagnostics))
            .unwrap_or_else(|_| json!([])),
    })
}

fn report_check(compiled: &Compiled, as_json: bool) -> Result<()> {
    if as_json {
        out(format_args!("{}\n", check_json(compiled)))?;
    } else {
        out(render_diagnostics(&compiled.output.diagnostics, &compiled.input))?;
    }
    if compiled.errors() > 0 {
        return Err(failed(summary_line(compiled)));
    }
    if !as_json {
        let w = compiled.warnings();
        out(format_args!(
            "Valid infrastructure project: {} ({w} warning{})\n",
            compiled.root.display(),
            if w == 1 { "" } else { "s" }
        ))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Build

pub struct Built {
    pub package: PathBuf,
    pub plan: PathBuf,
    pub package_sha256: String,
    pub plan_sha256: String,
    pub contract_sha256: String,
    pub warnings: Value,
}

/// The artifact base name (IF1 DC10): the last dotted segment of `project(id:)`.
fn artifact_name(contract: &InfrastructureContractIR) -> &str {
    contract.namespace.rsplit('.').next().unwrap_or(&contract.namespace)
}

/// Write the package and plan of a compiled project. `package_path`
/// overrides the package location (the plan goes beside it, `<stem>.plan.json`);
/// otherwise both go to `out_dir` or `<root>/.axiom/contracts`. Nothing is
/// written when there is an error.
pub fn build(compiled: &Compiled, out_dir: Option<&Path>, package_path: Option<&Path>) -> Result<Built> {
    let output = &compiled.output;
    let (Some(contract), Some(plan_bytes), Some(compiled_package), true) = (
        output.contract.as_ref(),
        output.plan_bytes.as_ref(),
        output.package_bytes.as_ref(),
        compiled.errors() == 0,
    ) else {
        eprint!("{}", render_diagnostics(&output.diagnostics, &compiled.input));
        return Err(failed(summary_line(compiled).replace("check failed", "build failed")));
    };
    // The package bytes come from axiom-build's prepare (IF1 DC4); they must be
    // the compiler's bytes exactly.
    let identity = match axiom_lib::package::decode_axiom_package(compiled_package)? {
        DecodedAxiomPackage::Package(envelope) => envelope.package,
        DecodedAxiomPackage::LegacyService(_) => bail!("the compiler produced a legacy package"),
    };
    let package_bytes = axiom_build::core::infrastructure::prepare(
        contract,
        PackageIdentity {
            name: identity.name,
            version: identity.version,
        },
    )?
    .bytes;
    if &package_bytes != compiled_package {
        bail!("internal: axiom-build's package bytes differ from the compiler's");
    }
    let name = artifact_name(contract);
    let (package, plan) = match package_path {
        Some(path) => {
            super::contract_build::validate_output(path)?;
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
            (path.to_path_buf(), super::contract_build::parent(path).join(format!("{stem}.plan.json")))
        }
        None => {
            let dir = out_dir
                .map(Path::to_path_buf)
                .unwrap_or_else(|| compiled.root.join(".axiom").join("contracts"));
            (dir.join(format!("{name}.axiom")), dir.join(format!("{name}.plan.json")))
        }
    };
    // The plan first, the package last: the package is the commit point, so
    // no reader sees a new package beside an old plan (see write_private_pair).
    write_private_pair(&[(&plan, plan_bytes), (&package, &package_bytes)])?;
    Ok(Built {
        package_sha256: Sha256Digest::of(&package_bytes).to_hex(),
        plan_sha256: Sha256Digest::of(plan_bytes).to_hex(),
        contract_sha256: contract.sha256()?.to_hex(),
        package,
        plan,
        warnings: serde_json::from_str(&diagnostics::to_json(&output.diagnostics)).unwrap_or_else(|_| json!([])),
    })
}

/// Create `dir` (and missing parents); folders this creates are owner-only.
fn create_private_dir(dir: &Path) -> Result<()> {
    let mut missing = Vec::new();
    let mut cursor = Some(dir);
    while let Some(d) = cursor.filter(|d| !d.as_os_str().is_empty() && !d.exists()) {
        missing.push(d.to_path_buf());
        cursor = d.parent();
    }
    std::fs::create_dir_all(dir).with_context(|| format!("Create {}", dir.display()))?;
    #[cfg(unix)]
    for d in missing {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// [`write_private_pair`] for the link step's files (`infra_link.rs`).
pub(super) fn write_private_files(files: &[(&Path, &Vec<u8>)]) -> Result<()> {
    write_private_pair(files)
}

/// Stage every file next to its target (owner read/write only), then rename
/// them into place in the order given. A refused target is detected before
/// anything is staged.
///
/// Two renames cannot be one atomic step, so the order is the guarantee:
/// `build` passes the plan first and the package last, so a reader never sees
/// a new package beside an old plan. If a later rename fails, the files
/// already renamed are put back as they were (the previous file restored, or
/// the new one removed when there was none). Only a crash between the renames
/// can leave a new plan beside the old package; the plan's `contractSha256`
/// then differs from the package's contract digest, so a reader can tell.
fn write_private_pair(files: &[(&Path, &Vec<u8>)]) -> Result<()> {
    for (path, _) in files {
        if path.is_symlink() || path.is_dir() {
            bail!("Output must be a regular file: {}", path.display());
        }
    }
    let mut staged = Vec::new();
    for (path, bytes) in files {
        let parent = super::contract_build::parent(path);
        create_private_dir(parent)?;
        let mut temporary = private_temp(parent)?;
        temporary.write_all(bytes)?;
        temporary.as_file().sync_all()?;
        // A copy of the file this replaces, to put back if a later rename fails.
        let previous = if path.is_file() {
            let backup = private_temp(parent)?;
            std::fs::copy(path, backup.path()).with_context(|| format!("Back up {}", path.display()))?;
            Some(backup)
        } else {
            None
        };
        staged.push((temporary, *path, previous));
    }
    let mut done: Vec<(&Path, Option<tempfile::NamedTempFile>)> = Vec::new();
    for (index, (temporary, path, previous)) in staged.into_iter().enumerate() {
        #[cfg(test)]
        let temporary = match tests::FAIL_RENAME_AT.with(|f| f.get()) {
            Some(at) if at == index => {
                // Fault injection: persist into a missing folder fails.
                let missing = path.with_file_name("missing-folder").join("file");
                if let Err(error) = temporary.persist(&missing) {
                    rollback(done);
                    return Err(anyhow::Error::from(error.error).context(format!("Write {}", path.display())));
                }
                unreachable!()
            }
            _ => temporary,
        };
        let _ = index;
        if let Err(error) = temporary.persist(path) {
            rollback(done);
            return Err(anyhow::Error::from(error.error).context(format!("Write {}", path.display())));
        }
        done.push((path, previous));
    }
    Ok(())
}

/// Put back the files [`write_private_pair`] already renamed, newest first.
fn rollback(done: Vec<(&Path, Option<tempfile::NamedTempFile>)>) {
    for (path, previous) in done.into_iter().rev() {
        let _ = match previous {
            Some(backup) => backup.persist(path).map(drop).map_err(|e| e.error),
            None => std::fs::remove_file(path),
        };
    }
}

/// An owner-only temporary file in `dir`, removed when dropped.
fn private_temp(dir: &Path) -> Result<tempfile::NamedTempFile> {
    let temporary = tempfile::NamedTempFile::new_in(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(temporary)
}

fn print_built(built: &Built, as_json: bool) -> Result<()> {
    if as_json {
        out(format_args!(
            "{}\n",
            json!({
                "package": built.package,
                "packageSha256": built.package_sha256,
                "plan": built.plan,
                "planSha256": built.plan_sha256,
                "contractSha256": built.contract_sha256,
                "diagnostics": built.warnings,
            })
        ))?;
    } else {
        if let Some(warnings) = built.warnings.as_array() {
            for w in warnings {
                eprintln!("warning[{}]: {}", w["code"].as_str().unwrap_or(""), w["message"].as_str().unwrap_or(""));
            }
        }
        out(format_args!(
            "Built infrastructure contract package: {}\n  sha256 {}\nBuilt infrastructure plan (private): {}\n  sha256 {}\n",
            built.package.display(),
            built.package_sha256,
            built.plan.display(),
            built.plan_sha256
        ))?;
    }
    Ok(())
}

/// `axiom build <file.acore>` on an infrastructure project: the same build.
pub fn build_source(file: &Path, out: Option<&Path>) -> Result<PathBuf> {
    let compiled = compile_at(file, None)?;
    let built = build(&compiled, None, out)?;
    print_built(&built, false)?;
    Ok(built.package)
}

/// `axiom check <file.acore>` on an infrastructure project: the diagnostics
/// as JSON values, and the rendered report when there is an error.
pub fn check_source(file: &Path) -> Result<(Value, Option<String>)> {
    let compiled = compile_at(file, None)?;
    let diagnostics = check_json(&compiled)["diagnostics"].clone();
    let failure = (compiled.errors() > 0).then(|| {
        format!(
            "{}{}",
            render_diagnostics(&compiled.output.diagnostics, &compiled.input),
            summary_line(&compiled)
        )
    });
    Ok((diagnostics, failure))
}

// ---------------------------------------------------------------------------
// Format

fn fmt(start: &Path, entry: Option<&str>, files: &[PathBuf], write: bool, check: bool, as_json: bool) -> Result<()> {
    let targets: Vec<(String, PathBuf)> = if files.is_empty() {
        let compiled = compile_at(start, entry)?;
        if compiled.input.files.is_empty() {
            eprint!("{}", render_diagnostics(&compiled.output.diagnostics, &compiled.input));
            return Err(failed("no infrastructure project to format"));
        }
        compiled
            .input
            .files
            .keys()
            .filter(|p| p.ends_with(".acore"))
            .map(|p| (p.clone(), compiled.root.join(p)))
            .collect()
    } else {
        files.iter().map(|p| (p.display().to_string(), p.clone())).collect()
    };
    let mut results = Vec::new();
    let mut refused = 0usize;
    let mut changed = 0usize;
    let stdout_mode = !write && !check;
    for (label, path) in &targets {
        let source = std::fs::read_to_string(path).with_context(|| format!("Read {}", path.display()))?;
        match infrastructure::format(&source) {
            Ok(formatted) => {
                let is_changed = formatted != source;
                changed += usize::from(is_changed);
                if write && is_changed {
                    replace_keeping_mode(path, formatted.as_bytes())?;
                }
                if stdout_mode && !as_json {
                    if targets.len() > 1 {
                        eprintln!("==> {label} <==");
                    }
                    out(&formatted)?;
                } else if !as_json && is_changed {
                    eprintln!("{} {label}", if write { "Formatted" } else { "Not formatted:" });
                }
                let mut entry = json!({"file": label, "changed": is_changed});
                if stdout_mode {
                    entry["formatted"] = json!(formatted);
                }
                results.push(entry);
            }
            Err(mut diagnostics) => {
                refused += 1;
                for d in &mut diagnostics {
                    d.file = label.clone();
                }
                let input = ProjectInput {
                    files: [(label.clone(), source)].into(),
                    ..Default::default()
                };
                if !as_json {
                    eprint!("{}", render_diagnostics(&diagnostics, &input));
                }
                results.push(json!({
                    "file": label,
                    "changed": false,
                    "diagnostics": serde_json::from_str::<Value>(&diagnostics::to_json(&diagnostics)).unwrap_or_else(|_| json!([])),
                }));
            }
        }
    }
    if as_json {
        out(format_args!("{}\n", json!({"files": results, "changed": changed, "refused": refused})))?;
    }
    if refused > 0 {
        return Err(failed(format!("{refused} file(s) could not be formatted")));
    }
    if check && changed > 0 {
        return Err(failed(format!("{changed} file(s) are not formatted; run `axiom infra fmt --write`")));
    }
    Ok(())
}

fn replace_keeping_mode(path: &Path, bytes: &[u8]) -> Result<()> {
    let permissions = std::fs::metadata(path)?.permissions();
    if path.is_symlink() {
        bail!("Refusing to rewrite a symbolic link: {}", path.display());
    }
    let parent = super::contract_build::parent(path);
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    temporary.as_file().set_permissions(permissions)?;
    temporary
        .persist(path)
        .with_context(|| format!("Write {}", path.display()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Inspect

fn inspect(start: &Path, entry: Option<&str>, path: Option<&Path>, as_json: bool) -> Result<()> {
    let target = path.unwrap_or(start);
    let name = target.to_string_lossy();
    let (document, text) = if target.is_dir() || name.ends_with(".acore") {
        let compiled = compile_at(target, entry)?;
        let plan = compiled_plan(&compiled)?;
        let contract = compiled.output.contract.as_ref().context("no contract")?;
        (
            json!({"contract": contract, "plan": plan}),
            format!("{}{}", contract_summary(contract), plan_summary(plan)),
        )
    } else if name.ends_with(".plan.json") {
        let plan = read_plan(target)?;
        (serde_json::to_value(&plan)?, plan_summary(&plan))
    } else if name.ends_with(".axiom") {
        let (identity, contract) = read_package(target)?;
        let mut text = format!("Package {}@{}\n", identity.name, identity.version);
        text.push_str(&contract_summary(&contract));
        (serde_json::to_value(&contract)?, text)
    } else {
        bail!(
            "axiom infra inspect takes a project folder, a .axiom package or a .plan.json plan (got {})",
            target.display()
        );
    };
    if as_json {
        out(format_args!("{document}\n"))
    } else {
        out(text)
    }
}

/// Decode and validate an infrastructure contract package.
pub fn read_package(path: &Path) -> Result<(PackageIdentity, InfrastructureContractIR)> {
    let bytes = std::fs::read(path).with_context(|| format!("Read {}", path.display()))?;
    let envelope = match axiom_lib::package::decode_axiom_package(&bytes)
        .with_context(|| format!("{} is not a valid Axiom package", path.display()))?
    {
        DecodedAxiomPackage::Package(envelope) => envelope,
        DecodedAxiomPackage::LegacyService(_) => bail!("{} is a backend contract, not infrastructure", path.display()),
    };
    let contract = axiom_lib::infrastructure::contract_from_package(&envelope)
        .with_context(|| format!("{} is not a valid infrastructure package", path.display()))?;
    Ok((envelope.package, contract))
}

/// Decode and validate an infrastructure plan.
pub fn read_plan(path: &Path) -> Result<Plan> {
    let bytes = std::fs::read(path).with_context(|| format!("Read {}", path.display()))?;
    Plan::from_canonical_bytes(&bytes).map_err(|e| plan_error(path, e))
}

/// A plan in another (or no) format names the file and the format accepted;
/// any other defect keeps its code under "not a valid infrastructure plan".
fn plan_error(path: &Path, error: axiom_lib::infrastructure::InfraError) -> anyhow::Error {
    if error.code == axiom_lib::infrastructure::codes::FORMAT_UNSUPPORTED {
        anyhow::anyhow!(
            "{}: {}: {}; infrastructure plans have `\"format\": \"{}\"`",
            error.code,
            path.display(),
            error.message,
            axiom_lib::infrastructure::PLAN_FORMAT
        )
    } else {
        anyhow::Error::new(error).context(format!("{} is not a valid infrastructure plan", path.display()))
    }
}

fn contract_summary(contract: &InfrastructureContractIR) -> String {
    let mut out = format!("Contract {} ({})\n", contract.namespace, contract.format);
    if let Ok(sha) = contract.sha256() {
        out.push_str(&format!("  contractSha256 {}\n", sha.to_hex()));
    }
    out.push_str(&format!("  environments ({})\n", contract.environments.len()));
    for e in &contract.environments {
        out.push_str(&format!("    {} {}\n", e.name, serde_json::to_value(e.mode).unwrap_or_default().as_str().unwrap_or("")));
    }
    out.push_str(&format!("  resources ({})\n", contract.resources.len()));
    for r in &contract.resources {
        let kind = serde_json::to_value(r.kind).unwrap_or_default();
        let mut line = format!("    {} {}", r.id, kind.as_str().unwrap_or(""));
        if !r.interfaces.is_empty() {
            line.push_str(&format!(" [{}]", r.interfaces.join(", ")));
        }
        if !r.members.is_empty() {
            line.push_str(&format!(" members: {}", r.members.join(", ")));
        }
        out.push_str(&line);
        out.push('\n');
    }
    out.push_str(&format!("  outputs ({})\n", contract.outputs.len()));
    for o in &contract.outputs {
        let ty = serde_json::to_value(o.ty).unwrap_or_default();
        out.push_str(&format!("    {}: {}\n", o.name, ty.as_str().unwrap_or("")));
    }
    out
}

fn plan_summary(plan: &Plan) -> String {
    let word = |v: Value| v.as_str().unwrap_or("").to_string();
    let mut out = format!("Plan {} ({}, private)\n", plan.namespace, plan.format);
    out.push_str(&format!("  contractSha256 {}\n", plan.contract_sha256.to_hex()));
    out.push_str(&format!("  sourceSha256 {}\n", plan.source_sha256.to_hex()));
    out.push_str(&format!("  providers ({})\n", plan.providers.len()));
    for p in &plan.providers {
        let kind = word(serde_json::to_value(p.kind).unwrap_or_default());
        out.push_str(&format!("    {} {kind}{}\n", p.id, if p.default { " (default)" } else { "" }));
    }
    out.push_str(&format!("  environments ({})\n", plan.environments.len()));
    for e in &plan.environments {
        let mode = word(serde_json::to_value(e.mode).unwrap_or_default());
        out.push_str(&format!(
            "    {} {mode}{} overrides: {}\n",
            e.name,
            if e.protected { " protected" } else { "" },
            e.overrides.len()
        ));
    }
    out.push_str(&format!("  resources ({})\n", plan.resources.len()));
    for r in &plan.resources {
        out.push_str(&format!("    {} via {}\n", r.id, r.provider));
    }
    out.push_str(&format!("  outputs ({})\n", plan.outputs.len()));
    for o in &plan.outputs {
        out.push_str(&format!("    {}\n", o.id));
    }
    out
}

// ---------------------------------------------------------------------------
// Graph

fn origin_label(origin: &Origin) -> Option<String> {
    match origin {
        Origin::Authored | Origin::Derived => None,
        Origin::Composite { instance } => Some(format!("from {instance}")),
        Origin::Terraform { address } => Some(format!("from terraform {address}")),
        Origin::Import { alias } => Some(format!("from import {alias}")),
        Origin::External { id } => Some(match id {
            axiom_lib::infrastructure::value::TypedValue::String(s) => format!("external {s}"),
            other => format!("external {other:?}"),
        }),
    }
}

/// The dependency graph of a plan: one node per resource, one edge per
/// `dependsOn` entry (from the dependent to its dependency).
pub fn graph(plan: &Plan, format: GraphFormat) -> String {
    let kind = |r: &axiom_lib::infrastructure::plan::PlanResource| r.kind.as_str().to_string();
    match format {
        GraphFormat::Text => {
            let mut out = String::new();
            for r in &plan.resources {
                out.push_str(&format!("{} ({})", r.id, kind(r)));
                if let Some(origin) = origin_label(&r.origin) {
                    out.push_str(&format!(" {origin}"));
                }
                out.push('\n');
                for d in &r.depends_on {
                    out.push_str(&format!("  -> {d}\n"));
                }
            }
            out.trim_end().to_string()
        }
        GraphFormat::Dot => {
            let quote = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
            let mut out = format!("digraph {} {{\n  rankdir=LR;\n", quote(&plan.namespace));
            for r in &plan.resources {
                out.push_str(&format!(
                    "  {} [label={}];\n",
                    quote(&r.id),
                    quote(&format!("{}\\n{}", r.id, kind(r)))
                ));
            }
            for r in &plan.resources {
                for d in &r.depends_on {
                    out.push_str(&format!("  {} -> {};\n", quote(&r.id), quote(d)));
                }
            }
            out.push('}');
            out
        }
        GraphFormat::Json => {
            let nodes: Vec<Value> = plan
                .resources
                .iter()
                .map(|r| json!({"id": r.id, "kind": kind(r), "provider": r.provider, "origin": r.origin}))
                .collect();
            let edges: Vec<Value> = plan
                .resources
                .iter()
                .flat_map(|r| r.depends_on.iter().map(move |d| json!({"from": r.id, "to": d})))
                .collect();
            json!({"namespace": plan.namespace, "nodes": nodes, "edges": edges}).to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// Makes `write_private_pair`'s rename number N fail (fault injection).
        pub(super) static FAIL_RENAME_AT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    }

    /// IF1 VFIX L6: the plan is renamed before the package, and a failed
    /// package rename puts the plan back, so a new package never sits beside
    /// an old plan and a failed build leaves the old pair.
    #[test]
    fn a_failed_package_rename_leaves_the_old_pair() {
        let dir = shop();
        let out = dir.path().join("out");
        assert_eq!(exit_code(execute(&args(dir.path(), false, InfraAction::Build { out_dir: Some(out.clone()) }))), 0);
        let (package, plan) = (out.join("infra.axiom"), out.join("infra.plan.json"));
        let old = (std::fs::read(&package).unwrap(), std::fs::read(&plan).unwrap());
        edit(dir.path(), "retention: 4d", "retention: 5d");
        let compiled = compile_at(dir.path(), None).unwrap();
        FAIL_RENAME_AT.with(|f| f.set(Some(1)));
        let result = build(&compiled, Some(&out), None);
        FAIL_RENAME_AT.with(|f| f.set(None));
        assert!(result.is_err());
        assert_eq!((std::fs::read(&package).unwrap(), std::fs::read(&plan).unwrap()), old);
        #[cfg(unix)]
        assert_eq!(mode(&plan), 0o600);
        // A first build with no previous pair removes the plan it renamed.
        let fresh = dir.path().join("fresh");
        FAIL_RENAME_AT.with(|f| f.set(Some(1)));
        assert!(build(&compiled, Some(&fresh), None).is_err());
        FAIL_RENAME_AT.with(|f| f.set(None));
        assert!(!fresh.join("infra.plan.json").exists() && !fresh.join("infra.axiom").exists());
        // No staging or backup file is left behind, and a normal build works.
        let built = build(&compiled, Some(&out), None).unwrap();
        let mut names: Vec<_> = std::fs::read_dir(&out).unwrap().map(|e| e.unwrap().file_name()).collect();
        names.sort();
        assert_eq!(names, ["infra.axiom", "infra.plan.json"]);
        assert_ne!(std::fs::read(&built.plan).unwrap(), old.1);
        let empty: Vec<std::ffi::OsString> = Vec::new();
        assert_eq!(std::fs::read_dir(&fresh).unwrap().map(|e| e.unwrap().file_name()).collect::<Vec<_>>(), empty);
    }

    /// IF1 VFIX L5: `--json build` fails with exit 1 and writes nothing; its
    /// stdout is the `check --json` document (checked on the binary).
    #[test]
    fn json_build_failure_writes_nothing() {
        let dir = shop();
        broken(dir.path());
        assert_eq!(exit_code(execute(&args(dir.path(), true, InfraAction::Build { out_dir: None }))), 1);
        assert!(!dir.path().join(".axiom").exists());
    }

    const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/infrastructure/shop");
    /// The package digest acore's `valid/shop-aws/expected.sha256` pins.
    const SHOP_PACKAGE_SHA256: &str = "d7f7ad84a40fc830f2df3a8909130f48d1ed1f350cde579b3c01314315610f65";

    fn shop() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for name in ["AxiomDeps.toml", "main.acore"] {
            std::fs::copy(Path::new(FIXTURE).join(name), dir.path().join(name)).unwrap();
        }
        dir
    }

    fn edit(dir: &Path, from: &str, to: &str) {
        let path = dir.join("main.acore");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(from), "fixture contains {from}");
        std::fs::write(&path, text.replacen(from, to, 1)).unwrap();
    }

    fn args(project: &Path, json: bool, action: InfraAction) -> InfraArgs {
        InfraArgs {
            project: Some(project.to_path_buf()),
            entry: None,
            json,
            action,
        }
    }

    fn exit_code(result: Result<()>) -> i32 {
        match result {
            Ok(()) => 0,
            Err(e) => e.downcast_ref::<super::super::auth::Exit>().map_or(-1, |x| x.code),
        }
    }

    /// A literal account (DC7, `AIN123`) and an unknown argument (`AIN121`).
    fn broken(dir: &Path) {
        edit(dir, "account: Parameters.stagingAccount", "account: \"210987654321\"");
        edit(dir, "versioning: true,", "versioning: true,\n  colour: 3,");
    }

    #[test]
    fn check_passes_on_the_shop_fixture() {
        let dir = shop();
        let compiled = compile_at(dir.path(), None).unwrap();
        assert_eq!(compiled.errors(), 0, "{}", render_diagnostics(&compiled.output.diagnostics, &compiled.input));
        let value = check_json(&compiled);
        assert_eq!(value["valid"], true);
        assert!(value["diagnostics"].is_array());
        assert_eq!(exit_code(execute(&args(dir.path(), true, InfraAction::Check))), 0);
        // From a nested folder and an explicit entry, too.
        std::fs::create_dir(dir.path().join("nested")).unwrap();
        assert_eq!(compile_at(&dir.path().join("nested"), None).unwrap().errors(), 0);
        assert_eq!(compile_at(&dir.path().join("nested"), Some("main.acore")).unwrap().errors(), 0);
        assert!(compile_at(dir.path(), Some("../x.acore")).is_err());
    }

    #[test]
    fn failing_check_reports_ain_diagnostics_in_text_and_json() {
        let dir = shop();
        broken(dir.path());
        let compiled = compile_at(dir.path(), None).unwrap();
        let codes: Vec<&str> = compiled.output.diagnostics.iter().map(|d| d.code).collect();
        assert!(codes.contains(&"AIN121"), "{codes:?}");
        assert!(codes.contains(&"AIN123"), "{codes:?}");

        let text = render_diagnostics(&compiled.output.diagnostics, &compiled.input);
        let unknown = text.lines().find(|l| l.contains("error[AIN121]")).expect("AIN121 line");
        assert!(unknown.starts_with("main.acore:14:3: error[AIN121]: "), "{unknown}");
        assert!(text.contains("error[AIN123]: "), "{text}");

        let value = check_json(&compiled);
        assert_eq!(value["valid"], false);
        assert!(value["errors"].as_u64().unwrap() >= 2);
        let first = value["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["code"] == "AIN121")
            .unwrap();
        assert_eq!(first["severity"], "error");
        assert_eq!(first["file"], "main.acore");
        assert!(first["start"].as_u64().unwrap() < first["end"].as_u64().unwrap());

        for json in [true, false] {
            assert_eq!(exit_code(execute(&args(dir.path(), json, InfraAction::Check))), 1);
        }
        // `axiom check main.acore` routes to the same compiler.
        let (diagnostics, failure) = check_source(&dir.path().join("main.acore")).unwrap();
        assert_eq!(diagnostics, value["diagnostics"]);
        let error = failure.unwrap();
        assert!(error.contains("error[AIN121]") && error.contains("infrastructure check failed"), "{error}");
        let error = format!(
            "{:#}",
            super::super::contract_build::check(&dir.path().join("main.acore"), Default::default(), true).unwrap_err()
        );
        assert!(error.contains("error[AIN123]"), "{error}");
    }

    #[test]
    fn missing_manifest_is_one_diagnostic() {
        let dir = tempfile::tempdir().unwrap();
        let compiled = compile_at(dir.path(), None).unwrap();
        assert_eq!(compiled.output.diagnostics.len(), 1);
        assert_eq!(compiled.output.diagnostics[0].code, "AIN104");
        assert_eq!(check_json(&compiled)["valid"], false);
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn build_writes_owner_only_package_and_plan() {
        let dir = shop();
        assert_eq!(exit_code(execute(&args(dir.path(), true, InfraAction::Build { out_dir: None }))), 0);
        let contracts = dir.path().join(".axiom/contracts");
        let package = contracts.join("infra.axiom");
        let plan = contracts.join("infra.plan.json");
        let bytes = std::fs::read(&package).unwrap();
        assert_eq!(Sha256Digest::of(&bytes).to_hex(), SHOP_PACKAGE_SHA256);
        let (identity, contract) = read_package(&package).unwrap();
        assert_eq!((identity.name.as_str(), identity.version.as_str()), ("shop.infra", "1.0.0"));
        let decoded = read_plan(&plan).unwrap();
        decoded.check_contract(&contract.sha256().unwrap()).unwrap();
        #[cfg(unix)]
        {
            assert_eq!(mode(&package), 0o600);
            assert_eq!(mode(&plan), 0o600);
            assert_eq!(mode(&contracts), 0o700);
        }
        // Deterministic: a rebuild into --out-dir gives the same bytes.
        let out = dir.path().join("out");
        let built = build(&compile_at(dir.path(), None).unwrap(), Some(&out), None).unwrap();
        assert_eq!(std::fs::read(out.join("infra.axiom")).unwrap(), bytes);
        assert_eq!(std::fs::read(out.join("infra.plan.json")).unwrap(), std::fs::read(&plan).unwrap());
        assert_eq!(built.package_sha256, SHOP_PACKAGE_SHA256);
        // The public package never carries plan facts.
        let text = String::from_utf8(bytes).unwrap();
        for private in ["210987654321", "123456789012", "ap-south-1", "aws"] {
            assert!(!text.contains(private), "{private} leaked into the package");
        }
    }

    #[test]
    fn build_writes_nothing_on_failure() {
        let dir = shop();
        broken(dir.path());
        assert_eq!(exit_code(execute(&args(dir.path(), false, InfraAction::Build { out_dir: None }))), 1);
        assert!(!dir.path().join(".axiom").exists());
    }

    #[test]
    fn axiom_build_and_check_route_infrastructure_sources_here() {
        use super::super::contract_build;
        let dir = shop();
        let main = dir.path().join("main.acore");
        contract_build::check(&main, contract_build::Options::default(), true).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let written = runtime
            .block_on(contract_build::build(&main, None, contract_build::Options::default()))
            .unwrap();
        assert!(written.ends_with(".axiom/contracts/infra.axiom"), "{}", written.display());
        assert!(dir.path().join(".axiom/contracts/infra.plan.json").is_file());
        let out = dir.path().join("custom/shop.axiom");
        runtime
            .block_on(contract_build::build(&main, Some(&out), contract_build::Options::default()))
            .unwrap();
        assert!(out.is_file() && dir.path().join("custom/shop.plan.json").is_file());
        // Backend-only and frontend-only options are still refused.
        let release = contract_build::Options {
            release: true,
            ..Default::default()
        };
        assert!(contract_build::validate_options(contract_build::Kind::Infrastructure, release).is_err());
    }

    #[test]
    fn fmt_checks_writes_and_is_idempotent() {
        let dir = shop();
        edit(dir.path(), "topic orderEvents()", "topic    orderEvents(  )");
        let file = dir.path().join("main.acore");
        let check = |dir: &Path| {
            exit_code(execute(&args(
                dir,
                true,
                InfraAction::Fmt {
                    write: false,
                    check: true,
                    files: vec![],
                },
            )))
        };
        assert_eq!(check(dir.path()), 1);
        let before = std::fs::read_to_string(&file).unwrap();
        // Stdout mode changes nothing on disk.
        assert_eq!(
            exit_code(execute(&args(dir.path(), true, InfraAction::Fmt { write: false, check: false, files: vec![file.clone()] }))),
            0
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
        assert_eq!(
            exit_code(execute(&args(dir.path(), false, InfraAction::Fmt { write: true, check: false, files: vec![] }))),
            0
        );
        let after = std::fs::read_to_string(&file).unwrap();
        assert!(after.contains("topic orderEvents()"), "{after}");
        assert_eq!(check(dir.path()), 0);
        assert_eq!(infrastructure::format(&after).unwrap(), after);
        // A file that does not parse is refused with its diagnostics.
        std::fs::write(dir.path().join("bad.acore"), "bucket (\n").unwrap();
        assert_eq!(
            exit_code(execute(&args(
                dir.path(),
                true,
                InfraAction::Fmt { write: false, check: true, files: vec![dir.path().join("bad.acore")] }
            ))),
            1
        );
    }

    #[test]
    fn inspect_reads_projects_packages_and_plans() {
        let dir = shop();
        let compiled = compile_at(dir.path(), None).unwrap();
        let built = build(&compiled, None, None).unwrap();
        for path in [None, Some(built.package.clone()), Some(built.plan.clone()), Some(dir.path().to_path_buf())] {
            for json in [true, false] {
                assert_eq!(exit_code(execute(&args(dir.path(), json, InfraAction::Inspect { path: path.clone() }))), 0);
            }
        }
        let contract = compiled.output.contract.as_ref().unwrap();
        let summary = contract_summary(contract);
        assert!(summary.contains("bucket.uploads bucket [bucket/v1]"), "{summary}");
        let plan = plan_summary(compiled.output.plan.as_ref().unwrap());
        assert!(plan.contains("production live protected"), "{plan}");
        // A tampered plan is refused.
        let mut bytes = std::fs::read(&built.plan).unwrap();
        bytes.push(b' ');
        std::fs::write(&built.plan, bytes).unwrap();
        assert!(read_plan(&built.plan).is_err());
        assert!(execute(&args(dir.path(), true, InfraAction::Inspect { path: Some(dir.path().join("x.txt")) })).is_err());
    }

    #[test]
    fn plan_without_a_format_names_the_file_and_the_accepted_format() {
        let dir = tempfile::tempdir().unwrap();
        for (name, body) in [("none.plan.json", "{}"), ("other.plan.json", "{\"format\":\"x/v9\"}")] {
            let path = dir.path().join(name);
            std::fs::write(&path, body).unwrap();
            let error = format!("{:#}", read_plan(&path).unwrap_err());
            assert!(error.starts_with("AXINFRA_FORMAT_UNSUPPORTED: "), "{error}");
            assert!(error.contains(&path.display().to_string()), "{error}");
            assert!(error.contains("\"format\": \"axiom-infrastructure-plan/v1\""), "{error}");
        }
    }

    /// A writer whose reader has gone, as stdout is under `| head`.
    struct ClosedReader;

    impl Write for ClosedReader {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_closed_pipe_is_a_quiet_stop_not_a_panic() {
        let error = write_out(&mut ClosedReader, "{}\n").unwrap_err();
        assert!(error.is::<ClosedPipe>(), "{error}");
        let mut sink = Vec::new();
        write_out(&mut sink, format_args!("{}\n", 1)).unwrap();
        assert_eq!(sink, b"1\n");
        assert_eq!(CLOSED_PIPE_STATUS, 128 + libc::SIGPIPE);
    }

    #[test]
    fn graph_shows_dependencies_in_three_shapes() {
        let dir = shop();
        let compiled = compile_at(dir.path(), None).unwrap();
        let plan = compiled.output.plan.as_ref().unwrap();
        let text = graph(plan, GraphFormat::Text);
        assert!(text.contains("subscription.fulfilment (subscription)\n  -> "), "{text}");
        let dot = graph(plan, GraphFormat::Dot);
        assert!(dot.starts_with("digraph \"shop.infra\" {"), "{dot}");
        assert!(dot.contains("\"subscription.fulfilment\" -> \"topic.orderEvents\";"), "{dot}");
        let value: Value = serde_json::from_str(&graph(plan, GraphFormat::Json)).unwrap();
        assert!(value["edges"]
            .as_array()
            .unwrap()
            .contains(&json!({"from": "subscription.fulfilment", "to": "queue.orders"})));
        assert_eq!(value["nodes"].as_array().unwrap().len(), plan.resources.len());
        assert_eq!(exit_code(execute(&args(dir.path(), true, InfraAction::Graph { format: GraphFormat::Dot }))), 0);
        broken(dir.path());
        assert_eq!(exit_code(execute(&args(dir.path(), false, InfraAction::Graph { format: GraphFormat::Text }))), 1);
    }

    #[test]
    fn line_columns_count_characters() {
        assert_eq!(line_column("ab\ncé d", 7), (2, 4));
        assert_eq!(line_column("x", 99), (1, 2));
    }
}
