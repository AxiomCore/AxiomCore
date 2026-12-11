// src/main.rs
pub mod access_config;
pub mod access_gate;
pub mod auth_store;
pub mod commands;
pub mod components;
pub mod error_reporter;
pub mod state;
pub mod telemetry;
pub mod tui;

use crate::access_config::AccessConfig;
use crate::components::inspect::endpoint_detail::render_endpoint_detail;
use crate::components::inspect::endpoint_list::render_endpoint_list;
use crate::components::inspect::model_browser::render_model_browser;
use crate::state::InspectTab;
use crate::telemetry::Telemetry;
use axiom_cloud::uses_local_cloud;
use clap::{Parser, Subcommand};
use crossterm::event::KeyCode;
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Paragraph};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Parser)]
#[command(
    name = "axiom",
    bin_name = "axiom",
    author,
    version,
    about = "Check, build, inspect, and run Acore contracts; manage Axiom Cloud releases"
)]
struct Cli {
    #[command(subcommand)]
    command: Box<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Inspect and edit Cloud database data.
    Data(commands::data::DataArgs),
    /// Runtime secret sources and Cloud metadata; values never enter compilation.
    Secrets {
        #[command(subcommand)]
        action: commands::secrets::Action,
    },
    /// Offline saved-source checking and editor compatibility metadata
    Editor {
        #[command(subcommand)]
        action: commands::editor::Action,
    },
    Init {
        /// Entrypoint path (e.g., main.py:app), or the new project directory with --template
        entrypoint: Option<String>,
        /// The Acore compiler module to use (e.g., axiom-fastapi)
        #[arg(long)]
        module: Option<String>,
        /// Scaffold a complete project instead: `flutter` creates backend/ and a wired Flutter app/
        #[arg(long, conflicts_with = "module")]
        template: Option<String>,
        /// With `--module axiom-terraform`: the Terraform or OpenTofu root the new infrastructure project reads
        #[arg(long, value_name = "DIR", requires = "module", conflicts_with = "template")]
        from: Option<PathBuf>,
        /// With `--module axiom-terraform`: read the root through `use terraform` and this AxiomDeps.toml alias
        #[arg(long, value_name = "ALIAS", requires = "from")]
        alias: Option<String>,
    },
    /// Inspect local prerequisites without changing files, logging in, or pulling a contract
    Doctor {
        /// Emit a stable machine-readable report for CI or support tickets
        #[arg(long)]
        json: bool,
        /// Return a non-zero exit status when a required prerequisite fails
        #[arg(long)]
        strict: bool,
    },
    /// Detect a repository's role and print or apply the shortest supported first path
    Onboard {
        #[arg(long, value_enum)]
        role: Option<commands::onboard::OnboardRole>,
        /// Backend entrypoint, for example main.py:app
        #[arg(long)]
        entrypoint: Option<String>,
        /// Extractor module, for example axiom-fastapi
        #[arg(long)]
        module: Option<String>,
        /// Client target: flutter, dart, atmx-web, or atmx-react
        #[arg(long)]
        framework: Option<String>,
        /// Contract source to pull for a frontend path
        #[arg(long)]
        contract: Option<String>,
        /// Create the detected backend axiom.acore; no release is uploaded
        #[arg(long)]
        apply: bool,
    },
    /// Measure local contract build and artifact-load boundaries reproducibly
    Benchmark {
        /// The Acore contract source
        #[arg(default_value = "axiom.acore")]
        file: String,
        #[arg(long)]
        variant: Option<String>,
        #[arg(long, default_value_t = 10)]
        iterations: usize,
        #[arg(long, default_value_t = 2)]
        warmup: usize,
        #[arg(long, default_value = "axiom-benchmark.json")]
        output: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Sign in to AxiomCore through the device flow
    Login {
        /// Get a short step-up token (scope `resources:recovery`, 15 minutes, no refresh) for
        /// recovery actions, SQL writes and row edits. Approve it in a browser where you signed in
        /// within the last 15 minutes. Your normal session is kept.
        #[arg(long)]
        step_up: bool,
        /// Print the sign-in link and code as plain text instead of the full-screen view.
        /// This is automatic when output is not a terminal (headless CI, a pipe) or the terminal
        /// reports no size.
        #[arg(long)]
        no_tui: bool,
    },
    /// Join the waitlist if you don't have a referral code
    Join {
        email: String,
    },
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },
    /// Install lsp-server, an intact .axiomapp, or a compiler/extractor module
    Install {
        package: String,
        /// Installs an Acore/Axiom compiler extractor module
        #[arg(long)]
        module: bool,
    },
    /// Combine target-specific .axiomapp builds into one multi-target artifact
    Package {
        #[arg(required = true)]
        artifacts: Vec<PathBuf>,
        #[arg(short, long, default_value = "dist/application.axiomapp")]
        out: PathBuf,
    },
    Eval {
        file: PathBuf,
        #[arg(short, long)]
        format: Option<String>,
        #[arg(short, long)]
        variant: Option<String>,
    },
    /// Check a frontend, backend, or database contract without writing project outputs
    Check {
        /// Contract source to validate
        #[arg(default_value = "axiom.acore")]
        file: PathBuf,
        /// Backend contract variant (defaults to default)
        #[arg(long)]
        variant: Option<String>,
        /// Print a machine-readable validation report, including on failure
        #[arg(long)]
        json: bool,
        /// Frontend target override: web, ios, or android
        #[arg(long)]
        target: Option<String>,
        /// Existing frontend contract lock; never resolved or modified by check
        #[arg(long)]
        lock: Option<PathBuf>,
        /// Reject public interface drift from an explicitly approved backend artifact
        #[arg(long)]
        frozen_interface: Option<PathBuf>,
    },
    /// Print expanded backend JSON or the machine-readable declaration catalog
    Explain {
        #[arg(required_unless_present = "schema", conflicts_with = "schema")]
        file: Option<PathBuf>,
        #[arg(long)]
        variant: Option<String>,
        #[arg(long)]
        schema: bool,
        /// Include source spans, compiler defaults, identities and effective policy origins
        #[arg(long, conflicts_with = "schema")]
        provenance: bool,
    },
    /// Inspect and generate typed server plans, OpenAPI, and native handler interfaces offline
    Server {
        #[command(subcommand)]
        action: commands::server::ServerAction,
    },
    /// Migrate a legacy backend contract into a verified new sibling source
    Migrate {
        file: PathBuf,
        /// New sibling .acore file; the original source is preserved
        #[arg(short, long)]
        output: PathBuf,
    },
    Test {
        /// Optional path to an .acore file. If omitted, uses axiom.acore
        file: Option<PathBuf>,
        /// Only run test suites that match this tag
        #[arg(long)]
        tag: Option<String>,
        /// Contract variant used to resolve endpoint references
        #[arg(long)]
        variant: Option<String>,
        /// Run against an isolated sandbox started for this run and removed after it
        /// (a backend that imports infrastructure); exit 2 if it cannot be prepared
        #[arg(long)]
        sandbox: bool,
        /// Emulated environment for --sandbox (default: the single emulated one)
        #[arg(long = "env", requires = "sandbox")]
        environment: Option<String>,
        /// With --sandbox: one sandbox for the run (default), or a reset before each suite
        #[arg(long, value_enum, requires = "sandbox")]
        isolate: Option<commands::test_sandbox::Isolate>,
    },
    /// Print the diagnostic code registries compiled into this binary (docs tooling)
    #[command(name = "__codes", hide = true)]
    Codes {
        /// Print the `axiom-codes/v1` JSON export
        #[arg(long)]
        json: bool,
    },
    /// Validate and replay development scenarios against exact compiled artifacts
    Scenario {
        #[command(subcommand)]
        action: commands::scenario::ScenarioAction,
    },
    /// Start the real local API; never falls back to mocks or cloud
    Serve(commands::server_command_contract::ServeInput),
    /// Run isolated server simulation or explicit local/cloud contract mocks
    Mock(commands::server_command_contract::MockInput),
    /// Start the Acore REPL
    Repl,
    /// Run the Acore language server over stdin/stdout without cloud access
    Lsp {
        #[arg(long, conflicts_with = "version")]
        version_json: bool,
        #[arg(long)]
        version: bool,
    },
    /// Build a contract under .axiom/contracts, or export with --out
    Build {
        /// The Acore file to build (defaults to axiom.acore if not provided)
        #[arg(default_value = "axiom.acore")]
        file: String,

        /// Output .axiom path; relative paths are relative to the current directory
        #[arg(short, long)]
        out: Option<PathBuf>,

        /// Frontend target override: web, ios, or android
        #[arg(long)]
        target: Option<String>,

        /// Existing frontend contract lock; build does not fetch dependencies
        #[arg(long)]
        lock: Option<PathBuf>,

        /// Backend contract variant (defaults to default)
        #[arg(long)]
        variant: Option<String>,

        /// Existing artifact whose FlatBuffers field slots must remain compatible
        #[arg(long)]
        compatibility_baseline: Option<PathBuf>,
        /// Reject public interface drift before replacing any backend output
        #[arg(long)]
        frozen_interface: Option<PathBuf>,

        /// Release the compiled backend contract to Axiom Cloud
        #[arg(long)]
        release: bool,

        /// Optional Cloud project ID or slug override. By default the linked
        /// directory project is used automatically.
        #[arg(long, requires = "release")]
        project: Option<String>,

        /// Optional immutable Cloud release version. Interactive releases
        /// suggest the next available version on a collision.
        #[arg(long, requires = "release")]
        version: Option<String>,

        /// Frontend [auth.environments.<name>] baked into the runtime configuration (default development)
        #[arg(long, value_name = "NAME")]
        auth_environment: Option<String>,

        /// Infrastructure environment whose public outputs a frontend's baseUrlFrom reads (default: the single emulated one)
        #[arg(long = "env", value_name = "NAME")]
        infra_environment: Option<String>,

        /// Environment instance for --env
        #[arg(long, value_name = "NAME", requires = "infra_environment")]
        instance: Option<String>,
    },
    /// Inspect an application workspace, contract snapshot, or packaged application
    Inspect {
        #[command(subcommand)]
        action: Option<commands::inspector::InspectorAction>,
        /// Artifact or source path; omitted when using an Inspector subcommand
        path: Option<PathBuf>,
    },
    Release {
        /// Backend artifact (defaults to backend.axiom; legacy filenames also accepted)
        file_path: Option<PathBuf>,

        /// Optional Cloud project ID or slug override. A linked directory is
        /// resolved automatically when this is omitted.
        #[arg(long)]
        project: Option<String>,

        /// Optional immutable Cloud release version override.
        #[arg(long)]
        version: Option<String>,
    },
    Pull {
        /// Local .axiom artifact, AxiomDeps.toml/JSON config, AxiomCore URL,
        /// or organization/project[/version] contract reference.
        source: Option<String>,

        /// Explicit local artifact, config, URL, or contract reference.
        #[arg(long)]
        contract: Option<String>,

        #[arg(long)]
        contract_config: Option<PathBuf>,

        #[arg(long)]
        framework: Option<String>,

        #[arg(long)]
        name: Option<String>,

        #[arg(short, long)]
        out: Option<String>,

        /// Backend base URL baked into the generated client config
        /// (written to AxiomDeps.toml as contracts.<name>.base_url)
        #[arg(long)]
        base_url: Option<String>,

        /// Contract variant the generator emits (contracts.<name>.variant)
        #[arg(long)]
        variant: Option<String>,

        /// Apply the fixes offered by the post-pull project checks
        /// (iOS/macOS deployment targets, macOS network entitlement, Android INTERNET)
        #[arg(long)]
        fix: bool,

        /// Keep running and regenerate whenever the local source contract changes
        #[arg(long)]
        watch: bool,
    },
    /// Watch for changes and rebuild/pull automatically
    Watch {
        /// Build a local .axiom file on every change
        #[arg(long)]
        build: bool,
        /// Contract variant used for evaluation and rebuilds
        #[arg(long, requires = "build")]
        variant: Option<String>,
    },
    /// Inspect and administer Cloud project intelligence.
    Intel(commands::intel::IntelArgs),
    /// Check, build, format and explore an infrastructure project, offline
    Infra(commands::infra::InfraArgs),
    Project {
        #[command(subcommand)]
        action: ProjectAction,
    },
    /// Administer project authentication: settings, providers, users, keys
    Auth(commands::auth::AuthArgs),
    /// Short-lived branch environments of a hosted database: create, review, delete
    Branch(commands::branch::BranchArgs),
    /// Workspace settings, members, invitations, notifications, billing and onboarding
    Workspace(commands::workspace::WorkspaceArgs),
    /// Deploy a built frontend or this project's backend to Axiom hosting
    ///
    /// Checks the folder locally first, uploads only the files the server does not have,
    /// waits until the new version is ready and makes it live (unless --no-activate).
    /// Making a version live asks first; pass --yes without a terminal.
    Deploy {
        #[command(subcommand)]
        target: DeployTarget,
    },
    /// Hosted deployments of an environment: list, status, versions, activate, rollback, logs, delete
    Deployments(commands::deployments::DeploymentsArgs),
    /// Diff Acore files to see what changed
    Diff {
        /// The main acore file (or the old file if file2 is provided)
        file1: PathBuf,

        /// An optional second file to compare against. If omitted, diffs against the lockfile.
        file2: Option<PathBuf>,

        /// Output format: text, semantic, atom, or changelog (default)
        ///
        /// Two infrastructure documents of one format (contract, plan, change set,
        /// outputs, link record or fidelity report) are compared by logical id;
        /// `infra` groups them by resources, authority, risks and outputs.
        #[arg(long, default_value = "changelog")]
        format: String,

        /// Specify the variant to evaluate before diffing
        #[arg(long)]
        variant: Option<String>,
    },
    /// Resolve and verify signed contract artifacts for a future Acore UI app
    Contract {
        #[command(subcommand)]
        action: ContractAction,
    },
    /// Resolve, verify, inspect, diff, and source-check frontend .axiom packages
    Packages {
        #[command(subcommand)]
        action: PackagesAction,
    },
    /// Run and migrate versioned PostgreSQL and SQLite database contracts
    #[command(alias = "db")]
    Database {
        #[command(subcommand)]
        action: DatabaseAction,
    },
    /// Build, sign, verify, inspect, and review sandboxed extensions
    Extensions {
        #[command(subcommand)]
        action: ExtensionsAction,
    },
    /// Resolve and audit third-party packages used by authored extensions
    Dependencies {
        #[command(subcommand)]
        action: DependenciesAction,
    },
    /// Advanced frontend tooling: hosts, application packaging, tests, and inspection
    Ui {
        #[command(subcommand)]
        action: UiAction,
    },
    /// Run a backend, frontend, database SQL console, or packaged .axiomapp
    Run {
        /// Backend/frontend .acore source or a packaged .axiomapp
        source: PathBuf,
        /// Explicit protected secret profile for backend execution
        #[arg(long, alias = "env")]
        environment: Option<String>,
        /// Advanced UI lock override; normal development locks are prepared automatically
        #[arg(long)]
        lock: Option<PathBuf>,
        /// Acore defaults to ios; multi-target .axiomapp files prompt when omitted
        #[arg(long)]
        target: Option<String>,
        /// Backend execution mode; defaults to service for backend sources
        #[arg(long, value_enum)]
        mode: Option<commands::run::RunMode>,
        #[command(flatten)]
        connection: commands::database_dev::ConnectionArgs,
        #[command(flatten)]
        database_policy: commands::database_dev::Policy,
        /// Apply and verify database migrations without opening the SQL console
        #[arg(long)]
        no_shell: bool,
        /// SQL statement or script to execute after database synchronization
        #[arg(long)]
        execute: Option<String>,
        /// Backend contract variant
        #[arg(long)]
        variant: Option<String>,
        /// Reviewed backend deployment configuration
        #[arg(long)]
        deployment: Option<PathBuf>,
        /// Verified sandbox implementation references
        #[arg(long)]
        bindings: Option<PathBuf>,
        /// Reviewed durable controller for backend producer actions
        #[arg(long)]
        delivery: Option<PathBuf>,
        /// Private typed backend simulation fixtures (mock mode only)
        #[arg(long)]
        fixtures: Option<PathBuf>,
        /// Reviewed development identities (mock mode only)
        #[arg(long)]
        identities: Option<PathBuf>,
        /// Reload source-owned action plans within reviewed grants
        #[arg(long)]
        watch: bool,
        /// Redacted backend startup diagnostics
        #[arg(short, long)]
        debug: bool,
        /// Require reviewed locks and extension workflows without development regeneration
        #[arg(long)]
        frozen: bool,
        /// Compile once and exit; intended for CI and host-independent checks
        #[arg(long)]
        once: bool,
        /// Open the browser or native simulator after starting the UI session
        #[arg(long, conflicts_with = "once")]
        launch: bool,
        /// Frontend [auth.environments.<name>] baked into the runtime configuration (default development)
        #[arg(long, value_name = "NAME")]
        auth_environment: Option<String>,
        /// Reviewed workspace root holding axiom-runtime/server/worker-core;
        /// required for a workload(runtime: worker) (IF13 DC13-18)
        #[arg(long, value_name = "DIR")]
        runtime_source: Option<PathBuf>,
    },
    /// Validate or bootstrap the optional Domain Model v1 layer
    Domain {
        #[command(subcommand)]
        action: DomainAction,
    },
    /// Inspect opt-in security policy, source evidence, and coverage
    Security {
        #[command(subcommand)]
        action: SecurityAction,
    },
}

#[derive(Subcommand)]
enum DomainAction {
    /// Validate domain references and print the canonical manifest hash
    Validate {
        #[arg(default_value = "axiom.acore")]
        file: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Create a reviewable domain block from OpenAPI JSON or exported SQL DDL
    Bootstrap {
        input: PathBuf,
        #[arg(long, value_enum)]
        source: commands::domain::DomainSource,
        #[arg(long, default_value = "axiom.domain.acore")]
        output: PathBuf,
    },
}

#[derive(Subcommand)]
enum SecurityAction {
    /// Analyze an Acore contract without producing an artifact
    Check {
        #[arg(default_value = "axiom.acore")]
        file: PathBuf,
        #[arg(long)]
        json: bool,
        /// Treat warnings as a non-zero result, suitable for a review-only CI job
        #[arg(long)]
        fail_on_warning: bool,
    },
}

#[derive(Subcommand)]
enum ContractAction {
    /// Hosted contract releases of a Cloud project: list, inspect, compare, import, download
    Releases(commands::contract_releases::ReleasesArgs),
    /// Resolve AxiomDeps.toml contract artifacts into a deterministic lockfile
    Resolve {
        #[arg(long, default_value = "AxiomDeps.toml")]
        deps: PathBuf,
        #[arg(long, default_value = ".axiom/axiom.ui.lock.json")]
        lock: PathBuf,
    },
    /// Recompute and check every AxiomDeps.toml lock input without changing files
    Verify {
        #[arg(long, default_value = "AxiomDeps.toml")]
        deps: PathBuf,
        #[arg(long, default_value = ".axiom/axiom.ui.lock.json")]
        lock: PathBuf,
    },
    /// Show semantic changes between two UI contract locks
    Diff { before: PathBuf, after: PathBuf },
    /// Print read-only metadata for one future virtual facade
    Facade {
        alias: String,
        #[arg(long, default_value = ".axiom/axiom.ui.lock.json")]
        lock: PathBuf,
    },
    /// Validate `use contract` declarations against only a committed lock
    CheckSource {
        source: PathBuf,
        #[arg(long, default_value = ".axiom/axiom.ui.lock.json")]
        lock: PathBuf,
    },
}

#[derive(Subcommand)]
enum DatabaseAction {
    /// Apply pending versioned migrations using a URL or connection fields, or a hosted environment
    ///
    /// With --project and --environment, the release is built and signed locally
    /// exactly as for a local database, written to the catalog, uploaded to the
    /// project, and applied by the hosted executor. The command waits for the
    /// operation and prints its outcome and the new hosted head. With --dry-run it
    /// uploads the release and runs a hosted check that changes nothing; the
    /// catalog and source are not written.
    Migrate(commands::database_dev::MigrateArgs),
    /// Restore a recorded schema through a new versioned compensating migration
    ///
    /// With --project and --environment, the compensating release is prepared and
    /// signed locally from the hosted history, written to the catalog, uploaded,
    /// and applied by the hosted executor; the command waits and prints the
    /// outcome and the new hosted head. With --dry-run it runs a hosted check.
    Rollback(commands::database_dev::RollbackArgs),
    /// Inspect applied version, pending changes and drift without migrating
    ///
    /// With --project and --environment, reads the hosted head from the control
    /// plane's stored observation (a hosted status run with --live, or when the
    /// control plane cannot answer), then compares it with the local catalog and
    /// working contract. Drift then means
    /// the hosted history diverges from the local catalog; the hosted executor
    /// checks database drift itself before every apply.
    Status(commands::database_dev::ReadArgs),
    /// Download the applied hosted history into the local catalog
    ///
    /// Runs a hosted status for the head, downloads every applied release,
    /// verifies each signature, digest and parent link and that each signer is in
    /// the project signer registry, and refuses a history that diverges from
    /// local releases. Existing local releases are never rewritten. Nothing is
    /// executed against the database.
    Pull(commands::database_remote::PullArgs),
    /// Convert a hosted libSQL database to PostgreSQL: draft, plan and submit
    ///
    /// `draft` proposes a PostgreSQL contract from the hosted libSQL head; `plan` signs
    /// the PostgreSQL baseline release and the transition receipt after a local
    /// compatibility report; `submit` uploads them for the server check. The conversion
    /// runs with `axiom project resources request --action convert`.
    Convert {
        #[command(subcommand)]
        action: commands::database_convert::Action,
    },
    /// Release impact gates for CI (branches-v1 "CI policy")
    Impact {
        #[command(subcommand)]
        action: commands::database_impact::ImpactAction,
    },
    /// Schema-derived private backend operations and database-to-API impact
    #[command(hide = true)]
    Runtime {
        #[command(subcommand)]
        command: commands::database_runtime::Action,
    },
    /// Frozen tenant fleets, policy review, offline delivery and drift monitoring
    #[command(hide = true)]
    Fleet {
        #[command(subcommand)]
        command: commands::database_fleet::Action,
    },
    /// Independently scoped SQLite lifecycle; requires an external engine library
    #[command(hide = true)]
    Sqlite {
        #[command(subcommand)]
        command: commands::database_sqlite::Action,
    },
    /// Check the explicit source entry and its imports without database I/O
    Check { source: PathBuf },
    /// Build a canonical server-only schema package
    Build {
        source: PathBuf,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Inspect a source contract or schema package without connecting
    Inspect { source: PathBuf },
    /// Compare two source contracts or typed schema packages
    ///
    /// With --project and --environment, compares the hosted head release with
    /// the working contract.
    Diff {
        #[arg(value_name = "CONTRACT")]
        before: PathBuf,
        after: Option<PathBuf>,
        /// Catalog version to compare from
        #[arg(long)]
        from: Option<String>,
        /// Catalog version to compare to; defaults to `working`
        #[arg(long)]
        to: Option<String>,
        /// AxiomCore Cloud project slug. With --environment, compare the hosted head release with the working contract. Cannot be combined with a second contract, --from or --to.
        #[arg(long, requires = "environment", conflicts_with_all = ["after", "from", "to"])]
        project: Option<String>,
        /// Hosted environment slug, for example `development`. Requires --project.
        #[arg(long, requires = "project")]
        environment: Option<String>,
        /// Print machine-readable JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Format database source; prints to stdout unless --write is supplied
    Fmt {
        source: PathBuf,
        #[arg(long)]
        write: bool,
    },
    /// Describe supported offline declaration/type signatures
    #[command(hide = true)]
    Catalog,
    /// Validate private deployment fields without resolving providers or connecting
    #[command(hide = true)]
    BindingCheck { deployment: PathBuf },
    /// Explicit read-only PostgreSQL catalog observation (private binding required)
    #[command(hide = true)]
    InspectLive {
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        source: Option<PathBuf>,
    },
    /// Prepare Acore source from a static SQL schema; never execute SQL
    #[command(hide = true)]
    ImportSql {
        input: PathBuf,
        #[arg(long)]
        namespace: String,
        #[arg(long)]
        database: String,
        #[arg(long = "schema", required = true)]
        schemas: Vec<String>,
        #[arg(long, default_value_t = 17)]
        postgres_major: u16,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Prepare Acore source from static Atlas schema HCL; never evaluate HCL
    #[command(hide = true)]
    ImportHcl {
        input: PathBuf,
        #[arg(long)]
        namespace: String,
        #[arg(long)]
        database: String,
        #[arg(long = "schema", required = true)]
        schemas: Vec<String>,
        #[arg(long, default_value_t = 17)]
        postgres_major: u16,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Prepare adoption source; does not accept ownership or register a baseline
    #[command(hide = true)]
    Adopt {
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        source: Option<PathBuf>,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Observe target/dev separation without modifying either database
    #[command(hide = true)]
    VerifyIsolation {
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        source: Option<PathBuf>,
    },
    /// Show the contract graph or sanitized D2 inspection graph
    #[command(hide = true)]
    Graph { input: PathBuf },
    /// Explain one contract or catalog object and its dependency impact
    #[command(hide = true)]
    Explain { input: PathBuf, id: String },
    /// Pure typed evolution checking against selected contract snapshots
    #[command(hide = true)]
    EvolutionCheck {
        source: PathBuf,
        #[arg(long)]
        previous: Option<PathBuf>,
        #[arg(long)]
        evolution: PathBuf,
    },
    /// Generate hidden candidate history after replay on an isolated pinned dev DB
    #[command(hide = true)]
    Plan {
        source: PathBuf,
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        dev_profile: PathBuf,
        #[arg(long, value_parser = ["empty", "adoption"], conflicts_with = "parent")]
        baseline: Option<String>,
        #[arg(long)]
        parent: Option<String>,
        #[arg(long)]
        tests: Option<PathBuf>,
        #[arg(long)]
        evolution: Option<PathBuf>,
        #[arg(long, conflicts_with = "evolution", requires = "baseline")]
        checkpoint: Option<PathBuf>,
    },
    /// Display version history; advanced legacy subcommands remain available
    ///
    /// With --project and --environment, lists the hosted applied releases and the
    /// environment's operations, newest first, marking which releases are in the
    /// local catalog. It only reads; nothing runs and nothing is written.
    History {
        #[command(subcommand)]
        action: Option<DatabaseHistoryAction>,
        source: Option<PathBuf>,
        #[command(flatten)]
        connection: commands::database_dev::ConnectionArgs,
        #[command(flatten)]
        remote: commands::database_remote::RemoteArgs,
        /// Print machine-readable JSON instead of text
        #[arg(long)]
        json: bool,
        /// Refresh every two seconds until interrupted; local connections only
        #[arg(long, conflicts_with = "project")]
        watch: bool,
    },
    /// Sign or verify an exact private candidate prefix offline
    #[command(hide = true)]
    Release {
        #[command(subcommand)]
        action: DatabaseReleaseAction,
    },
    /// Explicit enrollment, status, verification and bounded reconciliation
    #[command(hide = true)]
    Target {
        #[command(subcommand)]
        action: DatabaseTargetAction,
    },
    /// Apply an authorized prefix to an explicitly enrolled local/staging target
    #[command(hide = true)]
    Apply {
        bundle: PathBuf,
        #[arg(long)]
        deployment: PathBuf,
    },
}

impl DatabaseAction {
    /// Hosted database commands use the control plane like `project resources`.
    fn hosted(&self) -> bool {
        match self {
            DatabaseAction::Migrate(args) => args.remote.target().is_some(),
            DatabaseAction::Rollback(args) => args.remote.target().is_some(),
            DatabaseAction::Status(args) => args.remote.target().is_some(),
            DatabaseAction::History { remote, .. } => remote.target().is_some(),
            DatabaseAction::Diff { project, .. } => project.is_some(),
            DatabaseAction::Pull(_) => true,
            DatabaseAction::Convert { .. } => true,
            DatabaseAction::Impact { action: commands::database_impact::ImpactAction::Get(_) } => true,
            _ => false,
        }
    }
}

#[derive(Subcommand)]
enum DatabaseHistoryAction {
    /// Export the complete verified prefix into a new private offline directory
    Export {
        source: PathBuf,
        #[arg(long)]
        head: Option<String>,
        #[arg(long)]
        out: PathBuf,
    },
    /// Export a complete-prefix checkpoint including deploy data lineage
    Checkpoint {
        source: PathBuf,
        #[arg(long)]
        head: Option<String>,
        #[arg(long)]
        out: PathBuf,
    },
    /// Verify an exported bundle; does not connect or grant apply authority
    Verify { bundle: PathBuf },
    /// Import exact generated history for the matching compiled project
    Import {
        bundle: PathBuf,
        #[arg(long)]
        source: PathBuf,
    },
    /// Adopt a verified Atlas directory/revision snapshot as private provenance
    ImportAtlas {
        bundle: PathBuf,
        #[arg(long)]
        directory: PathBuf,
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        revision_schema: String,
        #[arg(long, default_value = "atlas_schema_revisions")]
        revision_table: String,
        #[arg(long, required = true)]
        legacy_stopped: bool,
    },
}

#[derive(Subcommand)]
enum DatabaseReleaseAction {
    /// Generate a private Ed25519 key in a new owner-only file
    Keygen {
        #[arg(long)]
        out: PathBuf,
    },
    /// Approve the exact regenerated prefix and its explicitly reviewed risks
    Sign {
        bundle: PathBuf,
        #[arg(long)]
        key_file: PathBuf,
        #[arg(long)]
        allow_destructive: bool,
        #[arg(long)]
        allow_data_dependent: bool,
    },
    /// Sign a reviewed repair for an exact observed pending index OID
    RepairIndex {
        bundle: PathBuf,
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        index_id: String,
        #[arg(long)]
        index_oid: String,
        #[arg(long, value_parser = ["drop-rebuild-concurrently", "accept-valid"])]
        strategy: String,
        #[arg(long)]
        key_file: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Verify signature, checksums, continuity and typed generated SQL offline
    Verify {
        bundle: PathBuf,
        #[arg(long)]
        trusted_key: String,
    },
}

#[derive(Subcommand)]
enum DatabaseTargetAction {
    BindingCheck {
        deployment: PathBuf,
    },
    Register {
        bundle: PathBuf,
        #[arg(long)]
        deployment: PathBuf,
    },
    Status {
        bundle: PathBuf,
        #[arg(long)]
        deployment: PathBuf,
    },
    Verify {
        bundle: PathBuf,
        #[arg(long)]
        deployment: PathBuf,
    },
    Reconcile {
        bundle: PathBuf,
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        repair: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum PackagesAction {
    /// Verify exact upstream bytes, licenses, dependency pins and selected exports
    AdaptationInputs { inputs: PathBuf },
    /// Check a complete I06 report; this never grants runtime qualification
    CheckAdaptation {
        #[arg(long)]
        inputs: PathBuf,
        report: PathBuf,
    },
    /// Build an isolated ordinary-source adaptation candidate without editing locks
    AdaptLibrary {
        #[arg(long)]
        inputs: PathBuf,
        #[arg(long)]
        recipe: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Compare pinned adaptation candidates and require manual semantic review
    DiffAdaptation {
        before: PathBuf,
        after: PathBuf,
        #[arg(long)]
        before_inputs: PathBuf,
        #[arg(long)]
        after_inputs: PathBuf,
    },
    /// Copy validated author source into a new independently versioned package
    ForkLibrary {
        #[arg(long)]
        source_manifest: PathBuf,
        #[arg(long)]
        name: String,
        #[arg(long, default_value = "1.0.0")]
        version: String,
        #[arg(long)]
        out: PathBuf,
    },
    /// Validate typed pilot API surfaces, profile bindings and brand role meanings
    CheckLibraryApi {
        #[arg(long)]
        inputs: PathBuf,
        api: PathBuf,
    },
    /// Write a complete I06 API review plan without claiming implementation
    PlanAdaptation {
        #[arg(long)]
        inputs: PathBuf,
        #[arg(long)]
        api: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Create ordinary Acore library source, typed themes and an explicit profile
    InitLibrary {
        directory: PathBuf,
        #[arg(long, default_value = "example.widgets")]
        name: String,
        #[arg(long)]
        json: bool,
    },
    /// Check a source library through all declared targets and the actual reader
    CheckLibrary {
        #[arg(long, default_value = "AxiomLibrary.toml")]
        source_manifest: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Validate and canonically encode a typed package envelope
    Build {
        #[arg(required_unless_present = "source_manifest")]
        source: Option<PathBuf>,
        #[arg(long, conflicts_with = "source")]
        source_manifest: Option<PathBuf>,
        #[arg(short, long)]
        out: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Resolve frontend package dependencies into a canonical committed lock
    Resolve {
        #[arg(long, default_value = "AxiomDeps.toml")]
        deps: PathBuf,
        #[arg(long, default_value = ".axiom/AxiomPackages.lock")]
        lock: PathBuf,
    },
    /// Re-resolve and verify all locked package bytes and proofs
    Verify {
        #[arg(long, default_value = "AxiomDeps.toml")]
        deps: PathBuf,
        #[arg(long, default_value = ".axiom/AxiomPackages.lock")]
        lock: PathBuf,
    },
    /// Print one verified locked package envelope
    Inspect {
        alias: String,
        #[arg(long, default_value = ".axiom/AxiomPackages.lock")]
        lock: PathBuf,
    },
    /// Print a semantic package diff and enforce explicit review approvals
    Diff {
        before: PathBuf,
        after: PathBuf,
        #[arg(long = "approve")]
        approvals: Vec<String>,
    },
    /// Validate package imports and compile the unchanged source for one target
    CheckSource {
        source: PathBuf,
        #[arg(long, default_value = ".axiom/AxiomPackages.lock")]
        package_lock: PathBuf,
        #[arg(long, default_value = ".axiom/axiom.ui.lock.json")]
        ui_lock: PathBuf,
        #[arg(long, default_value = "ios")]
        target: String,
        #[arg(long)]
        json: bool,
    },
    /// Run the package-backed source through the normal target host/session
    Run {
        source: PathBuf,
        #[arg(long, default_value = ".axiom/AxiomPackages.lock")]
        package_lock: PathBuf,
        #[arg(long, default_value = ".axiom/axiom.ui.lock.json")]
        ui_lock: PathBuf,
        #[arg(long, default_value = "ios")]
        target: String,
        #[arg(long)]
        once: bool,
        #[arg(long, conflicts_with = "once")]
        launch: bool,
    },
}

#[derive(Subcommand)]
enum ExtensionsAction {
    /// Prepare digest-bound physical IDE helpers without compiling or executing guests
    PrepareIde {
        alias: String,
        #[arg(long, default_value = "AxiomDeps.toml")]
        deps: PathBuf,
        /// Optional canonical SDK interface; omitted means the manifest-generated SDK ABI
        #[arg(long)]
        interface: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Emit the canonical language-neutral SDK interface for one authored extension
    Interface {
        alias: String,
        #[arg(long, default_value = "AxiomDeps.toml")]
        deps: PathBuf,
        /// Optional resolved authority lock used to show a target-effective surface
        #[arg(long)]
        authority_lock: Option<PathBuf>,
        /// Required with --authority-lock
        #[arg(long, requires = "authority_lock")]
        target: Option<String>,
        /// Write the canonical requested-interface artifact
        #[arg(short, long)]
        out: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Compare two canonical SDK interface artifacts semantically
    InterfaceDiff {
        before: PathBuf,
        after: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Inspect Rust macro lowering, generated bindings, interface, and hidden workspace
    RustInspect {
        alias: String,
        #[arg(long, default_value = "AxiomDeps.toml")]
        deps: PathBuf,
        #[arg(long, default_value = "summary")]
        view: String,
        #[arg(long)]
        json: bool,
    },
    /// Move a legacy low-level Rust extension onto the explicit raw compatibility surface
    MigrateRust {
        /// Registered Rust extension alias
        alias: String,
        #[arg(long, default_value = "AxiomDeps.toml")]
        deps: PathBuf,
        /// Write the behavior-preserving migration to a new file
        #[arg(long, conflicts_with_all = ["write", "check"])]
        out: Option<PathBuf>,
        /// Atomically replace the registered source
        #[arg(long, conflicts_with_all = ["out", "check"])]
        write: bool,
        /// Fail when legacy top-level SDK imports remain
        #[arg(long, conflicts_with_all = ["out", "write"])]
        check: bool,
        #[arg(long)]
        json: bool,
    },
    /// Inspect generated TypeScript declarations, bridge entry, interface, and dependencies
    #[command(name = "typescript-inspect")]
    TypeScriptInspect {
        alias: String,
        #[arg(long, default_value = "AxiomDeps.toml")]
        deps: PathBuf,
        #[arg(long, default_value = "summary")]
        view: String,
        #[arg(long)]
        json: bool,
    },
    /// Inspect generated Python stubs, AOT lowering, source map, interface, and dependencies
    #[command(name = "python-inspect")]
    PythonInspect {
        alias: String,
        #[arg(long, default_value = "AxiomDeps.toml")]
        deps: PathBuf,
        #[arg(long, default_value = "summary")]
        view: String,
        #[arg(long)]
        json: bool,
    },
    /// Compile one Rust, TypeScript, or Python source module into verified WASM
    SourceBuild {
        /// Registered AxiomDeps.toml extension alias
        alias: String,
        #[arg(long, default_value = "AxiomDeps.toml")]
        deps: PathBuf,
        /// Application-local generated artifact/cache directory
        #[arg(long, default_value = ".axiom/extensions")]
        out: PathBuf,
        #[arg(long, default_value = "web")]
        target: String,
        /// Ignore a matching verified build cache entry
        #[arg(long)]
        clean: bool,
    },
    /// Build and sign one registered Rust, TypeScript, or Python source module into a local release workflow
    SourceRelease {
        /// Registered AxiomDeps.toml extension alias
        alias: String,
        #[arg(long, default_value = "AxiomDeps.toml")]
        deps: PathBuf,
        /// Application-local generated artifact/cache directory
        #[arg(long, default_value = ".axiom/extensions")]
        out: PathBuf,
        /// Root workflow consumed by ordinary `axiom run` commands
        #[arg(long, default_value = "AxiomExtensions.toml")]
        workflow: PathBuf,
        #[arg(long)]
        application: String,
        #[arg(long, default_value = "0.1.0")]
        application_version: String,
        #[arg(long)]
        clean: bool,
    },
    /// Validate and canonically encode an extension package draft
    Build {
        source: PathBuf,
        #[arg(short, long)]
        out: PathBuf,
    },
    /// Sign a canonical package and emit a detached proof document
    Sign {
        artifact: PathBuf,
        #[arg(long)]
        key: PathBuf,
        #[arg(short, long)]
        out: PathBuf,
    },
    /// Resolve local extension packages into the committed package lock
    Resolve {
        #[arg(long, default_value = "AxiomDeps.toml")]
        deps: PathBuf,
        #[arg(long, default_value = ".axiom/AxiomPackages.lock")]
        lock: PathBuf,
    },
    /// Verify signed packages, authority inputs, locks, targets, and provenance offline
    Verify {
        #[arg(long, default_value = "AxiomExtensions.toml")]
        manifest: PathBuf,
    },
    /// Explain one extension identity, provenance, and authority; with
    /// --ownership, show the live scope tree of a running development host
    Inspect {
        /// The extension to explain (required without --ownership)
        #[arg(required_unless_present_any = ["ownership", "schema"])]
        alias: Option<String>,
        #[arg(long, default_value = "AxiomExtensions.toml")]
        manifest: PathBuf,
        /// X10b: the live ownership tree (scopes, handles, budgets, usage)
        /// read from the running Inspector's development channel
        #[arg(long)]
        ownership: bool,
        /// Stable JSON (`axiom-extension-ownership/v1`) instead of the tree
        #[arg(long, requires = "ownership")]
        json: bool,
        /// Poll and redraw (with --json: one report per line)
        #[arg(long, requires = "ownership")]
        watch: bool,
        /// Print the JSON schema of the ownership report and exit
        #[arg(long)]
        schema: bool,
        /// Only this extension (alias); the positional alias is used when given
        #[arg(long, requires = "ownership")]
        extension: Option<String>,
        /// Only this scope id and its descendants
        #[arg(long, requires = "ownership")]
        scope: Option<u64>,
        /// Continue after a previous report (`more: --cursor ...`)
        #[arg(long, requires = "ownership")]
        cursor: Option<String>,
        /// Scopes per report (1-1000, default 200)
        #[arg(long, requires = "ownership")]
        limit: Option<usize>,
        /// Inspector connection file (default: .axiom/inspector/live-connection.json
        /// in this directory or an ancestor)
        #[arg(long, requires = "ownership")]
        connection: Option<PathBuf>,
        /// --watch poll interval in milliseconds
        #[arg(long, default_value_t = 1_000, requires = "watch")]
        interval_ms: u64,
        /// --watch: stop after this many reports
        #[arg(long, requires = "watch")]
        count: Option<u64>,
    },
    /// Show requested, granted, and target-effective authority
    Permissions {
        alias: String,
        #[arg(long, default_value = "AxiomExtensions.toml")]
        manifest: PathBuf,
    },
    /// Show extension dependencies and transitive origins
    Graph {
        #[arg(long, default_value = "AxiomExtensions.toml")]
        manifest: PathBuf,
    },
    /// Diff two canonical authority locks and enforce explicit increases
    Diff {
        before: PathBuf,
        after: PathBuf,
        #[arg(long = "approve")]
        approvals: Vec<String>,
    },
    /// Run deterministic offline release conformance checks
    Test {
        #[arg(long, default_value = "AxiomExtensions.toml")]
        manifest: PathBuf,
    },
    /// Verify and emit the exact descriptor handed to the selected target host
    Run {
        alias: String,
        #[arg(long, default_value = "AxiomExtensions.toml")]
        manifest: PathBuf,
        #[arg(long, default_value = "server")]
        target: String,
        /// Execute one verified export in the server reference host. Omit to
        /// inspect the selected target handoff without running guest code.
        #[arg(long)]
        export: Option<String>,
        /// JSON ABI input supplied to --export.
        #[arg(long, default_value = "null")]
        input: String,
        /// Optional deterministic UI/store fixture for a server reference
        /// invocation. Guest code never receives a native state reference.
        #[arg(long)]
        state: Option<PathBuf>,
        /// Write canonical, redacted correlated execution evidence to this
        /// explicit path in addition to the readable terminal report.
        #[arg(long)]
        audit_out: Option<PathBuf>,
        /// UI snapshot handed to the guest, `<scope>=<file.json>` (repeatable).
        /// The file holds `{"revision": n, "read": [fields], "value": {...}}`;
        /// the guest sees the `read` fields, and the reference host holds
        /// `value`, so proposed patches are committed and audited.
        #[arg(long = "snapshot", value_name = "SCOPE=FILE")]
        snapshots: Vec<String>,
        /// Scenario file in the X7 golden-harness format (`{"alias", "scenarios":
        /// [{"name", "export", "input", "ui"}]}`); supplies --export, --input
        /// and the snapshot of the scenario chosen with --scenario-name.
        #[arg(long, conflicts_with_all = ["export", "input"])]
        scenario: Option<PathBuf>,
        /// Scenario to run from --scenario (optional when it has one).
        #[arg(long, requires = "scenario")]
        scenario_name: Option<String>,
        /// Invocation deadline in milliseconds (debug builds of the managed
        /// engines can need more than the default). It also raises the
        /// reference host's deadline ceiling; the package's signed
        /// `limits.deadlineMs` (`[extensions.<alias>.budgets] deadlineMs`)
        /// still applies
        #[arg(long, default_value_t = 1_000)]
        deadline_ms: u64,
        /// Record a dev replay tape of the invocation into this directory
        /// (dev builds of the CLI only; see `axiom extensions replay`)
        #[arg(long)]
        record_tape: Option<PathBuf>,
    },
    /// Re-run a dev replay tape against the current build through the real
    /// kernel and broker with a tape-backed host (no real host calls); exit 0
    /// when identical, otherwise name the first difference (X9d)
    Replay {
        /// A tape recorded by a dev host (`*.axtape.json`)
        tape: PathBuf,
        #[arg(long, default_value = "AxiomExtensions.toml")]
        manifest: PathBuf,
        /// Extension alias (default: the one the tape recorded)
        #[arg(long)]
        alias: Option<String>,
        #[arg(long, default_value = "server")]
        target: String,
        /// Write the tape as a scenario for `axiom extensions run --scenario`
        /// instead of replaying it
        #[arg(long)]
        to_scenario: Option<PathBuf>,
        /// Replay against a different build of the same extension (module,
        /// interface, package ABI, negotiated ABI or SDK differ): the
        /// regression-testing use. Without it such a tape is refused
        /// (AXIOM_EXTENSION_REPLAY_IDENTITY). A tape of another application
        /// or extension is always refused.
        #[arg(long)]
        allow_identity_mismatch: bool,
        /// Invocation deadline in milliseconds
        #[arg(long, default_value_t = 1_000)]
        deadline_ms: u64,
    },
}

#[derive(Subcommand)]
enum DependenciesAction {
    /// Validate the complete AxiomDeps.toml v2 document without fetching
    Check {
        #[arg(long, default_value = "AxiomDeps.toml")]
        deps: PathBuf,
        #[arg(long)]
        json: bool,
        /// Review against an earlier AxiomDeps.toml: explain why the canonical
        /// digest changed (for example "exports now derived")
        #[arg(long)]
        against: Option<PathBuf>,
        /// Also report, per extension, the permissions its static effect
        /// summary needs (built here from source): missing, unused, not
        /// derivable. A missing permission fails the check
        #[arg(long)]
        from_summary: bool,
        /// Source-build output root used with --from-summary
        #[arg(long, default_value = ".axiom/extensions")]
        out: PathBuf,
    },
    /// Generate a permission request from what the extension's code can do
    /// (its static effect summary, built here from source) and show the
    /// semantic diff against AxiomDeps.toml. A proposal: the grant and lock
    /// change only through the existing approval step. Exits non-zero when
    /// the manifest lacks a permission a known effect needs
    Request {
        /// One extension alias (default: every extension)
        alias: Option<String>,
        #[arg(long, default_value = "AxiomDeps.toml")]
        deps: PathBuf,
        /// Generate from the static effect summary (the only source today)
        #[arg(long)]
        from_summary: bool,
        /// Update the extension permissions in AxiomDeps.toml (not the grant
        /// or the lock)
        #[arg(long)]
        write: bool,
        /// Permission spelling for the proposal and --write
        #[arg(long, value_enum, default_value = "preserve")]
        format: commands::dependencies_request::RequestFormatArg,
        /// Machine-readable output (array of axiom-extension-permission-request/v1)
        #[arg(long)]
        json: bool,
        /// Source-build output root
        #[arg(long, default_value = ".axiom/extensions")]
        out: PathBuf,
    },
    /// Canonically format a v2 manifest
    Format {
        #[arg(long, default_value = "AxiomDeps.toml")]
        deps: PathBuf,
        /// Fail if formatting would change the file
        #[arg(long, conflicts_with = "write")]
        check: bool,
        /// Replace the manifest after successful validation
        #[arg(long)]
        write: bool,
        /// How extension permissions are spelled: `long` (`resources`,
        /// `ui-state.<scope>`), `shorthand` (`network.<op>`, `secrets`,
        /// `ui.<scope>` where they apply), or `preserve` the file's choice
        #[arg(long, value_enum, default_value = "preserve")]
        permissions: commands::dependencies::PermissionsArg,
    },
    /// Convert a supported v1 manifest to the strict v2 schema
    Migrate {
        #[arg(long, default_value = "AxiomDeps.toml")]
        deps: PathBuf,
        #[arg(long, conflicts_with = "write")]
        out: Option<PathBuf>,
        /// Replace the input after a successful in-memory migration
        #[arg(long)]
        write: bool,
    },
    /// Print the checked-in AxiomDeps.toml v2 JSON Schema
    Schema,
    /// Return deterministic editor completion candidates for a TOML path
    Completions {
        #[arg(long, default_value = "")]
        path: String,
        #[arg(long)]
        json: bool,
    },
    /// Explain one AxiomDeps.toml v2 field
    Hover {
        path: String,
        #[arg(long)]
        json: bool,
    },
    /// Resolve exact package graphs and write canonical AxiomDeps.lock
    Resolve {
        #[arg(long, default_value = "AxiomDeps.toml")]
        deps: PathBuf,
        /// Lock to write [default: `.axiom/AxiomDeps.lock` beside `--deps`]
        #[arg(long)]
        lock: Option<PathBuf>,
        #[arg(long)]
        cache: Option<PathBuf>,
        #[arg(long, default_value = ".axiom/dependencies")]
        workspace_view: PathBuf,
        /// Require the existing lock and cache; never resolve or fetch
        #[arg(long, conflicts_with = "offline")]
        locked: bool,
        /// Reuse the existing lock and cache without network access
        #[arg(long)]
        offline: bool,
        #[arg(long)]
        json: bool,
    },
    /// Validate the canonical lock and every referenced cached byte
    Verify {
        #[arg(long, default_value = ".axiom/AxiomDeps.lock")]
        lock: PathBuf,
        #[arg(long)]
        cache: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Explain environments, provenance, licenses, advisories, and package scripts
    Inspect {
        #[arg(long, default_value = ".axiom/AxiomDeps.lock")]
        lock: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Verify, prune, or recover the immutable authored-dependency cache
    Cache {
        #[command(subcommand)]
        action: DependencyCacheAction,
    },
    /// Check whether an npm package can run in a TypeScript extension:
    /// resolve, build a probe that imports it, and run it in the sandbox
    CheckCompat {
        /// The package and exact version, e.g. zod@4.1.12 or @scope/name@1.0.0
        package: String,
        #[arg(long, default_value = "AxiomDeps.toml")]
        deps: PathBuf,
        /// TypeScript registry to resolve from when several are declared
        #[arg(long)]
        registry: Option<String>,
        #[arg(long)]
        cache: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum DependencyCacheAction {
    Verify {
        #[arg(long)]
        cache: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    Prune {
        #[arg(long)]
        cache: Option<PathBuf>,
        /// Canonical locks whose objects must be retained
        #[arg(long = "lock", required = true)]
        locks: Vec<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    Recover {
        #[arg(long, default_value = ".axiom/AxiomDeps.lock")]
        lock: PathBuf,
        #[arg(long)]
        cache: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum UiAction {
    /// Install or inspect the target UI Host used by Axiom run
    Host {
        #[command(subcommand)]
        action: UiHostAction,
    },
    /// Create a small authored Acore UI starter without generated source
    Init {
        /// Empty directory that will become the application root
        directory: PathBuf,
        #[arg(long, default_value = "ios")]
        target: String,
    },
    /// Parse, validate, and virtually lower a UI module without writing generated source
    Check {
        source: PathBuf,
        #[arg(long, default_value = ".axiom/axiom.ui.lock.json")]
        lock: PathBuf,
        #[arg(long, default_value = "ios")]
        target: String,
    },
    /// Start the virtual compiler/watch loop. A native transport is required for device rendering.
    Run {
        source: PathBuf,
        #[arg(long, default_value = ".axiom/axiom.ui.lock.json")]
        lock: PathBuf,
        #[arg(long, default_value = "ios")]
        target: String,
        #[arg(long)]
        once: bool,
        #[arg(long, conflicts_with = "once")]
        launch: bool,
    },
    /// Print a read-only compiler view tied to the current virtual graph revision
    Inspect {
        #[arg(value_enum)]
        view: commands::ui::UiInspectView,
        source: PathBuf,
        /// Verify frontend component libraries through this exact lock
        #[arg(long)]
        package_lock: Option<PathBuf>,
        #[arg(long, default_value = ".axiom/axiom.ui.lock.json")]
        lock: PathBuf,
        #[arg(long, default_value = "ios")]
        target: String,
        /// Maximum semantic symbols for `context`; this is not a token budget
        #[arg(long, default_value_t = 24)]
        max_symbols: usize,
    },
    /// Return compiler-checked compact, redacted semantic context for AI tooling
    Context {
        source: PathBuf,
        #[arg(long, default_value = ".axiom/axiom.ui.lock.json")]
        lock: PathBuf,
        #[arg(long, default_value = "ios")]
        target: String,
        #[arg(long, default_value_t = 24)]
        max_symbols: usize,
    },
    /// Validate an AI-proposed replacement without writing it to the workspace
    AiCheck {
        source: PathBuf,
        proposed: PathBuf,
        /// Graph revision on which the proposal was based
        #[arg(long)]
        base: String,
        #[arg(long, default_value = ".axiom/axiom.ui.lock.json")]
        lock: PathBuf,
        #[arg(long, default_value = "ios")]
        target: String,
    },
    /// Diagnose UI compiler and target-host prerequisites without modifying the workspace
    Doctor {
        #[arg(long, default_value = "ios")]
        target: String,
        #[arg(long)]
        json: bool,
    },
    /// Inspect the versioned Lynx/Acore capability registry for a target
    Capabilities {
        #[arg(long, default_value = "ios")]
        target: String,
        #[arg(long, value_enum)]
        kind: Option<commands::ui::UiCapabilityKind>,
        /// Case-insensitive match against capability ID, Lynx name, or Acore name
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Run compiler-session smoke, or an explicit application interaction suite
    Test {
        source: PathBuf,
        #[arg(long, default_value = ".axiom/axiom.ui.lock.json")]
        lock: PathBuf,
        #[arg(long, default_value = "ios")]
        target: String,
        /// Versioned acore-application-test/v1 JSON suite (omitting keeps session smoke)
        #[arg(long)]
        suite: Option<PathBuf>,
        /// Application execution layer; adapter executes emitted native owner hooks
        #[arg(long, value_enum, requires = "suite")]
        layer: Option<commands::ui::UiTestLayer>,
        /// Write a machine-readable report, including failed assertions and traces
        #[arg(long)]
        report: Option<PathBuf>,
    },
    /// Build a deterministic, target-specific Axiom application artifact
    Build {
        source: PathBuf,
        /// Exact frontend component-library lock for package-backed source
        #[arg(long)]
        package_lock: Option<PathBuf>,
        #[arg(long, default_value = ".axiom/axiom.ui.lock.json")]
        lock: PathBuf,
        #[arg(long, default_value = "ios")]
        target: String,
        /// Artifact path; defaults to dist/<module>-<target>.axiomapp
        #[arg(long)]
        out: Option<PathBuf>,
        /// Permit unsigned local contracts and mark the artifact development-only
        #[arg(long)]
        development: bool,
        /// Infrastructure environment whose public outputs a baseUrlFrom reads (default: the single emulated one)
        #[arg(long = "env", value_name = "NAME")]
        infra_environment: Option<String>,
        /// Environment instance for --env
        #[arg(long, value_name = "NAME", requires = "infra_environment")]
        instance: Option<String>,
    },
}

#[derive(Subcommand)]
enum UiHostAction {
    /// Set up the selected UI Host outside the application workspace
    Install {
        #[arg(long, default_value = "ios")]
        target: String,
        /// Axiom UI Host release manifest produced by the Axiom-owned host pipeline
        #[arg(long)]
        release_manifest: Option<PathBuf>,
        /// Select an exact signed UI Host release version
        #[arg(long, conflicts_with_all = ["release_manifest", "host_root"])]
        version: Option<String>,
        /// Install only from a signed local manifest or retained exact version
        #[arg(long, conflicts_with = "host_root")]
        offline: bool,
        /// Platform variant from the release manifest (for example `simulator` or `device`)
        #[arg(long)]
        variant: Option<String>,
        /// Existing host project directory; otherwise Axiom offers its local fixture default
        #[arg(long)]
        host_root: Option<PathBuf>,
        /// Fail instead of prompting when host information is missing
        #[arg(long)]
        non_interactive: bool,
    },
    /// Show the selected UI Host's local setup state
    Status {
        #[arg(long, default_value = "ios")]
        target: String,
    },
    /// Restart the installed development host and discard only stale delivery control records
    Recover {
        #[arg(long, default_value = "ios")]
        target: String,
    },
    /// Restore a retained signed host compatible with the current CLI and bundles
    Rollback {
        #[arg(long, default_value = "ios")]
        target: String,
        #[arg(long)]
        version: Option<String>,
        #[arg(long)]
        variant: Option<String>,
    },
    /// Exclude a rendering regression from local installation and automatic selection
    Quarantine {
        #[arg(long, default_value = "ios")]
        target: String,
        #[arg(long)]
        version: String,
        #[arg(long)]
        incident: String,
    },
}

#[derive(Subcommand)]
enum DeployTarget {
    /// Deploy a static site (your build output folder) and print its URL
    ///
    /// DIR defaults to the first of dist/, build/, out/. The folder must contain index.html.
    /// The server's path rules are checked first: `.env` files, credential and private-key
    /// files, `*.map` source maps, `.git/` and other credential folders,
    /// `_headers`/`_redirects`/`_worker.js` and the reserved `/_axiom/` path are refused;
    /// .DS_Store and Thumbs.db are skipped. Rerunning the same build resumes an interrupted
    /// deploy, or reports the live result.
    Frontend(commands::deployments::FrontendArgs),
    /// Package this project's backend (or upload --from-input DIR) and print its API URL
    ///
    /// Without --from-input, packages backend.axiom (or axiom.axiom), its .server.json plan
    /// and deployment.json as `axiom server package … --output-input` does, then uploads that
    /// data-only input (its input.json as the manifest, verbatim, and the files it lists);
    /// Axiom seals it on the server.
    Backend(commands::deployments::BackendArgs),
    /// Upload a mock server configuration (.acore) to Axiom Cloud
    MockServer {
        /// Optional path to the .acore file. If omitted, uses axiom.acore in current directory.
        file: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ProjectAction {
    /// List the Cloud projects you can access
    List {
        /// List only your archived projects (hidden from the normal list)
        #[arg(long)]
        archived: bool,
    },
    /// Archive a project (Owner): snapshot every database, then delete it from its provider
    ///
    /// Hides the project from `axiom project list` at once. Each database gets an encrypted,
    /// verified snapshot; only after its snapshot verifies is it deleted from the hosting
    /// provider. Before anything is sent it asks you to type `archive <project-slug>` for the
    /// slug you pass; `--yes` confirms without the prompt (required without a terminal).
    /// Needs a recent sign-in: the CLI steps up when asked.
    Archive {
        /// Project slug; with --yes also a name or ID (with --yes only, defaults to the project linked to this directory)
        #[arg(value_name = "PROJECT")]
        project: Option<String>,
        /// The project, as an option instead of the positional argument
        #[arg(long = "project", value_name = "PROJECT", conflicts_with = "project")]
        project_option: Option<String>,
        /// Confirm without the typed prompt (sends `archive <project-slug>`)
        #[arg(long)]
        yes: bool,
        /// Poll every 3 seconds until the project is archived or the archive failed (up to 60 minutes)
        #[arg(long)]
        wait: bool,
        /// Print the archive status as JSON
        #[arg(long)]
        json: bool,
    },
    /// Restore an archived project (Owner): list it again and bring its databases back
    ///
    /// The project is listed again at once; each database is rebuilt from its snapshot with
    /// its data. Restore is not destructive and asks for no confirmation.
    Restore {
        /// Project slug, name or ID (default: the project linked to this directory)
        #[arg(value_name = "PROJECT")]
        project: Option<String>,
        /// The project, as an option instead of the positional argument
        #[arg(long = "project", value_name = "PROJECT", conflicts_with = "project")]
        project_option: Option<String>,
        /// Poll every 3 seconds until the project is restored or the restore failed (up to 60 minutes)
        #[arg(long)]
        wait: bool,
        /// Print the archive status as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show a project's archive state, its databases and what would block an archive now
    ArchiveStatus {
        /// Project slug, name or ID (default: the project linked to this directory)
        #[arg(value_name = "PROJECT")]
        project: Option<String>,
        /// The project, as an option instead of the positional argument
        #[arg(long = "project", value_name = "PROJECT", conflicts_with = "project")]
        project_option: Option<String>,
        /// Print the archive status as JSON
        #[arg(long)]
        json: bool,
    },
    Resources {
        #[arg(long)]
        project: String,
        #[command(subcommand)]
        action: Option<commands::resources::Action>,
    },
    /// Manage the keys allowed to sign hosted database releases
    Signers {
        #[command(subcommand)]
        action: commands::signers::Action,
    },
    /// Managed sandboxes and hosted mocks: list, create, connect, reset, delete
    Sandboxes(commands::sandbox_environments::SandboxesArgs),
    /// The name of `axiom project sandboxes` up to CLI 0.153.0: refused locally (exit 2)
    #[command(name = "environments", hide = true, disable_help_flag = true)]
    RenamedEnvironments {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
        rest: Vec<String>,
    },
    Create {
        #[arg(long)]
        name: Option<String>,
        /// Lowercase project identifier used in release URLs, for example payments-api.
        #[arg(long)]
        slug: Option<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        path: Option<PathBuf>,
        #[arg(long, default_value="free",value_parser=["free","pro"])]
        tier: String,
        #[arg(long,value_parser=["sqlite","postgres"])]
        database: Option<String>,
        #[arg(long)]
        region: Option<String>,
        #[arg(long, default_value = "development")]
        environment: String,
    },
    Link {
        #[arg(long)]
        project_id: Option<String>,
    },
    /// Replace the active signing key while retaining old public keys for verification
    RotateKey {
        /// Project slug, for example `demo-app`
        #[arg(long)]
        project: String,
    },
    /// Resolves local acore project dependencies
    Resolve {
        dir: PathBuf,
    },
    /// Packages a local acore project
    Package {
        dir: PathBuf,
    },
}

#[derive(Subcommand)]
enum CacheAction {
    Ls,
    Get {
        #[arg(long)]
        key: String,
    },
    Clear,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    if commands::lsp::native_entry().await? {
        return Ok(());
    }
    // 1. Setup Error Hooks
    let (panic_hook, eyre_hook) = color_eyre::config::HookBuilder::default().into_hooks();
    eyre_hook.install()?;
    std::panic::set_hook(Box::new(move |panic_info| {
        let _ = crossterm::terminal::disable_raw_mode();
        let _ = crossterm::execute!(std::io::stdout(), crossterm::terminal::LeaveAlternateScreen);
        eprintln!("{}", panic_hook.panic_report(panic_info));
    }));

    let cli = Cli::parse();
    renamed_command_or_exit(&cli.command);
    confirmation_preflight(&cli.command);
    // PERF p-int: development and test commands run managed guests in
    // `live+verify` (unless AXIOM_MANAGED_ROUNDS names a mode), before any
    // host starts; production hosts (`serve`, deployments) stay `live`.
    if selects_development_managed_rounds(&cli.command)
        && std::env::var_os(MANAGED_ROUNDS_ENV).is_none_or(|value| value.is_empty())
    {
        std::env::set_var(MANAGED_ROUNDS_ENV, DEVELOPMENT_MANAGED_ROUNDS);
    }
    let start_time = Instant::now();
    // Mode/input errors must precede cloud credentials, registration and I/O.
    match &*cli.command {
        // A confirmation that cannot be asked, or a malformed --org, exits 2 before
        // registration or any request.
        Commands::Auth(args) => commands::auth::preflight_or_exit(args),
        Commands::Data(args) => commands::data::write_preflight_or_exit(args),
        Commands::Serve(input) => {
            input.resolve(&std::env::current_dir()?)?;
        }
        Commands::Mock(input) => {
            input.resolve(&std::env::current_dir()?)?;
        }
        // The project link, the folder and its path rules are checked before registration,
        // sign-in or any request; a problem exits 1 with what to do. Only then is an
        // activating deploy without --yes and without a terminal refused (exit 2, nothing
        // sent). On a terminal the y/N question comes in the handler, after the one read that
        // tells a project outside the hosting pilot so, and after hashing.
        Commands::Deploy { target } => {
            let prepared = match target {
                DeployTarget::Frontend(args) => commands::deployments::prepare_frontend(args),
                DeployTarget::Backend(args) => commands::deployments::prepare_backend(args),
                DeployTarget::MockServer { .. } => Ok(()),
            };
            if let Err(error) = prepared {
                // A usage problem (e.g. a missing or refused --env value) exits 2.
                let code = error.downcast_ref::<commands::auth::Exit>().map_or(1, |e| e.code);
                eprintln!("axiom deploy: {error:#}");
                std::process::exit(code);
            }
            let asks = match target {
                DeployTarget::Frontend(args) => commands::deployments::asks(&args.flags),
                DeployTarget::Backend(args) => commands::deployments::asks(&args.flags),
                DeployTarget::MockServer { .. } => false,
            };
            if asks {
                if let Err(error) = commands::auth::require_yes_or_terminal(false) {
                    eprintln!("axiom deploy: {error}");
                    std::process::exit(2);
                }
            }
        }
        Commands::Release { file_path, .. } => {
            let artifact = file_path.clone().unwrap_or_else(default_backend_artifact);
            if artifact.is_file() {
                commands::contract_build::validate_release(&artifact)?;
            }
        }
        Commands::Install {
            package,
            module: false,
        } if package != "lsp-server"
            && !commands::app::is_axiom_application(Path::new(package)) =>
        {
            anyhow::bail!("Unsupported install target `{package}`. Use `install lsp-server`, `install FILE.axiomapp`, or `install MODULE --module`.");
        }
        Commands::Build {
            file,
            target,
            lock,
            variant,
            compatibility_baseline,
            frozen_interface,
            release,
            ..
        } if Path::new(file).is_file() => {
            let source = commands::contract_build::source(Path::new(file))?;
            commands::contract_build::validate_options(
                source.kind,
                commands::contract_build::Options {
                    variant: variant.as_deref(),
                    target: target.as_deref(),
                    lock: lock.as_deref(),
                    compatibility_baseline: compatibility_baseline.as_deref(),
                    frozen_interface: frozen_interface.as_deref(),
                    release: *release,
                },
            )?;
        }
        _ => {}
    }

    // 2. GATEKEEPER LOGIC (Private Alpha Check)
    // -------------------------------------------------------------------------

    // Allow 'join' command to pass through without a referral code
    if let Commands::Join { email } = &*cli.command {
        return commands::join::handle_join(email.clone()).await;
    }

    let local_application_command = is_local_command(&cli.command);
    // Local compilation must work even when an unrelated cloud endpoint is
    // misconfigured. Resolve cloud settings only for commands that use them.
    let local_cloud = if local_application_command {
        false
    } else {
        uses_local_cloud()?
    };
    let is_first_login = matches!(&*cli.command, Commands::Login { step_up: false, .. });
    let mut active_config = if local_cloud
        || local_application_command
        || matches!(
            &*cli.command,
            Commands::Doctor { .. }
                | Commands::Benchmark { .. }
                // Acore UI development is local compiler work. It must not
                // trigger a cloud-auth prompt before an empty-workspace
                // starter, check, inspection, or virtual reload can run.
                | Commands::Ui { .. }
                | Commands::Extensions { .. }
                | Commands::Dependencies { .. }
                | Commands::Run { .. }
                | Commands::Lsp { .. }
        ) {
        // The private-alpha referral gate and its telemetry only apply to the
        // public control plane. A loopback endpoint is an explicit developer
        // choice and uses an isolated local CLI profile, never production
        // registration or telemetry state.
        None
    } else {
        // Load Access Config. A machine without one registers through the
        // gate: a signed-in Cloud account needs no referral code (W7 J1).
        match AccessConfig::load().await? {
            Some(config) => Some(config),
            None => access_gate::admit(is_first_login).await?,
        }
    };
    let register_after_login = is_first_login && !local_cloud && active_config.is_none();

    // 3. EXECUTE COMMAND
    // -------------------------------------------------------------------------
    let result = execute_command(&cli.command).await;
    let result = result.map_err(|error| {
        commands::missing_manifest::explain(acore_source_of(&cli.command).as_deref(), error)
    });
    if register_after_login && result.is_ok() {
        active_config = access_gate::after_login().await;
    }

    // 4. TELEMETRY
    // -------------------------------------------------------------------------
    let duration = start_time.elapsed();
    let (success, error_msg) = match &result {
        Ok(_) => (true, None),
        Err(e) => (false, Some(e.to_string())),
    };

    // Extract command name for logging
    let cmd_name = match &*cli.command {
        Commands::Data(_) => "data",
        Commands::Secrets { .. } => "secrets",
        Commands::Editor { .. } => "editor",
        Commands::Init { .. } => "init",
        Commands::Doctor { .. } => "doctor",
        Commands::Onboard { .. } => "onboard",
        Commands::Benchmark { .. } => "benchmark",
        Commands::Login { .. } => "login",
        Commands::Join { .. } => "join",
        Commands::Cache { .. } => "cache",
        Commands::Install { .. } => "install",
        Commands::Package { .. } => "package",
        Commands::Build { .. } => "build",
        Commands::Inspect { .. } => "inspect",
        Commands::Release { .. } => "release",
        Commands::Pull { .. } => "pull",
        Commands::Watch { .. } => "watch",
        Commands::Intel(..) => "intel",
        Commands::Infra(..) => "infra",
        Commands::Project { .. } => "project",
        Commands::Auth(..) => "auth",
        Commands::Branch(..) => "branch",
        Commands::Workspace(..) => "workspace",
        Commands::Diff { .. } => "diff",
        Commands::Contract { .. } => "contract",
        Commands::Packages { .. } => "packages",
        Commands::Database { .. } => "database",
        Commands::Extensions { .. } => "extensions",
        Commands::Dependencies { .. } => "dependencies",
        Commands::Ui { .. } => "ui",
        Commands::Run { .. } => "run",
        Commands::Domain { .. } => "domain",
        Commands::Security { .. } => "security",
        Commands::Serve(..) => "serve",
        Commands::Mock(..) => "mock",
        Commands::Deploy { .. } => "deploy",
        Commands::Deployments(..) => "deployments",
        Commands::Test { .. } => "test",
        Commands::Eval {
            file: _,
            format: _,
            variant: _,
        } => "eval",
        Commands::Check { .. } => "check",
        Commands::Explain { .. } => "explain",
        Commands::Migrate { .. } => "migrate",
        Commands::Server { .. } => "server",
        Commands::Repl => "repl",
        Commands::Lsp { .. } => "lsp",
        Commands::Scenario { .. } => "scenario",
        Commands::Codes { .. } => "__codes",
    };

    // Send Telemetry (This internally handles the "Kill Switch" / Access Revocation)
    if let Some(active_config) = active_config.as_ref() {
        Telemetry::track(
            active_config,
            cmd_name,
            duration,
            success,
            error_msg.as_deref(),
        )
        .await;
    }

    // A refused or cancelled confirmation (`axiom secrets`, `axiom project resources revoke`)
    // exits 2 with its message, as `axiom auth` does.
    if let Err(error) = &result {
        if let Some(exit) = error.downcast_ref::<commands::auth::Exit>() {
            eprintln!("axiom {cmd_name}: {}", exit.message);
            std::process::exit(exit.code);
        }
    }
    result
}

/// A renamed command exits 2 here, before registration, sign-in, telemetry or any request.
fn renamed_command_or_exit(command: &Commands) {
    if let Commands::Project {
        action: ProjectAction::RenamedEnvironments { .. },
    } = command
    {
        eprintln!("axiom project: `axiom project environments` was renamed to `axiom project sandboxes` (and `--environment` to `--sandbox`). Run `axiom project sandboxes --help`.");
        std::process::exit(2);
    }
}

/// A confirmation that cannot be asked (no terminal, no `--yes`) exits 2 here, before
/// registration, sign-in, telemetry or any request: data, workspace, intel and project
/// sandboxes writes, `auth disable`, an `auth mfa set` that may weaken or turn on
/// multi-factor, `project resources revoke` and `project archive` (whose typed phrase is
/// asked here, on a terminal). Data writes retain their reviewed preview confirmation
/// after this eligibility check. (`axiom secrets` is a local command with neither
/// registration nor telemetry; it refuses in its own handler.)
fn confirmation_preflight(command: &Commands) {
    let (name, yes) = match command {
        Commands::Data(args) => match commands::data::asks_first(args) {
            Some(yes) => ("data", yes),
            None => return,
        },
        Commands::Workspace(args) => match commands::workspace::asks_first(args) {
            Some(yes) => ("workspace", yes),
            None => return,
        },
        Commands::Intel(args) => match commands::intel::asks_first(args) {
            Some(yes) => ("intel", yes),
            None => return,
        },
        Commands::Project {
            action: ProjectAction::Sandboxes(args),
        } => match commands::sandbox_environments::asks_first(args) {
            Some(yes) => ("project", yes),
            None => return,
        },
        Commands::Auth(args) => match commands::auth::asks_first(args) {
            Some(yes) => ("auth", yes),
            None => return,
        },
        Commands::Project {
            action:
                ProjectAction::Resources {
                    action: Some(commands::resources::Action::Revoke { yes, .. }),
                    ..
                },
        } => ("project", *yes),
        // The typed `archive <project-slug>` prompt needs a terminal; refused (or asked,
        // below) before the project lookup, sign-in or any request.
        Commands::Project {
            action: ProjectAction::Archive { yes, .. },
        } => ("project archive", *yes),
        // Traffic changes (`activate`, `rollback`, `delete`), after the local check that a
        // project is named or linked. (`axiom deploy` is checked in `main`, after its folder.)
        Commands::Deployments(args) => match commands::deployments::asks_first(args) {
            Some(yes) => {
                if let Err(error) = std::env::current_dir().map_err(anyhow::Error::from).and_then(|cwd| commands::deployments::check_link(&args.target, &cwd)) {
                    eprintln!("axiom deployments: {error}");
                    std::process::exit(1);
                }
                ("deployments", yes)
            }
            None => return,
        },
        _ => return,
    };
    if let Err(error) = commands::auth::require_yes_or_terminal(yes) {
        eprintln!("axiom {name}: {error}");
        std::process::exit(2);
    }
    // On a terminal the y/N question naming project, environment and kind comes here too
    // (for `axiom deploy`, after the folder's local checks in `main`).
    let question = match command {
        Commands::Deployments(args) => commands::deployments::action_question(args),
        _ => None,
    };
    if let Some(question) = question.filter(|_| !yes) {
        if !commands::deployments::ask(&question) {
            eprintln!("axiom {name}: cancelled; nothing was changed");
            std::process::exit(2);
        }
    }
    // On a terminal the typed `archive <PROJECT>` prompt itself comes here, before the
    // registration gate, sign-in, the project lookup or any request.
    if let Commands::Project {
        action: ProjectAction::Archive { project, project_option, yes: false, .. },
    } = command
    {
        if let Err(error) = commands::project_archive::confirm_first(project.as_deref().or(project_option.as_deref())) {
            eprintln!("axiom {name}: {error}");
            std::process::exit(2);
        }
    }
}

// Helper to route commands (Refactored from original main)
/// Local compilation does not require private-alpha cloud registration. Commands
/// that publish or retrieve cloud data retain their existing access checks.
fn is_local_command(command: &Commands) -> bool {
    match command {
        Commands::Data(_) => true,
        Commands::Infra(_) => true,
        Commands::Secrets { .. } => true,
        Commands::Editor { .. } => true,
        Commands::Scenario { .. } => true,
        Commands::Codes { .. } => true,
        Commands::Package { .. }
        | Commands::Packages { .. }
        | Commands::Inspect { .. }
        | Commands::Eval { .. }
        | Commands::Check { .. }
        | Commands::Explain { .. }
        | Commands::Migrate { .. }
        | Commands::Server { .. }
        | Commands::Init { .. }
        | Commands::Domain { .. }
        | Commands::Security { .. }
        | Commands::Run { .. }
        | Commands::Lsp { .. }
        | Commands::Repl
        | Commands::Onboard { contract: None, .. }
        | Commands::Diff { .. }
        | Commands::Test { .. }
        | Commands::Build { release: false, .. }
        | Commands::Serve(..)
        | Commands::Watch { build: true, .. } => true,
        Commands::Database { action } => !action.hosted(),
        Commands::Contract { action } => !matches!(action, ContractAction::Releases(..)),
        Commands::Mock(input) => !input.cloud,
        Commands::Pull {
            source,
            contract,
            contract_config: None,
            ..
        } => match source.as_deref().or(contract.as_deref()) {
            Some(source) => commands::pull::is_local_artifact_source(source),
            // A re-pull (`axiom pull`, `--fix`, `--watch`) is local when every
            // source in AxiomDeps.toml is a local file.
            None => commands::pull::manifest_sources_are_local(Path::new("AxiomDeps.toml")),
        },
        Commands::Install { package, module } => {
            package == "lsp-server"
                || (!module && commands::app::is_axiom_application(Path::new(package)))
        }
        _ => false,
    }
}

/// The `.acore` source a command compiles, for the missing-manifest explanation.
fn acore_source_of(command: &Commands) -> Option<PathBuf> {
    match command {
        Commands::Check { file, .. } => Some(file.clone()),
        Commands::Build { file, .. } => Some(PathBuf::from(file)),
        Commands::Run { source, .. } => Some(source.clone()),
        _ => None,
    }
}

async fn execute_command(command: &Commands) -> anyhow::Result<()> {
    match command {
        Commands::Data(args) => commands::data::handle(args).await,
        Commands::Secrets { action } => commands::secrets::handle(action).await,
        Commands::Editor { action } => commands::editor::handle(action),
        Commands::Check {
            file,
            variant,
            json,
            target,
            lock,
            frozen_interface,
        } => commands::contract_build::check(
            file,
            commands::contract_build::Options {
                variant: variant.as_deref(),
                target: target.as_deref(),
                lock: lock.as_deref(),
                frozen_interface: frozen_interface.as_deref(),
                ..Default::default()
            },
            *json,
        ),
        Commands::Explain {
            file,
            variant,
            schema,
            provenance,
        } => commands::backend::explain(file.as_deref(), variant.as_deref(), *schema, *provenance),
        Commands::Migrate { file, output } => commands::backend::migrate(file, output),
        Commands::Server { action } => commands::server::handle_async(action).await,
        Commands::Doctor { json, strict } => commands::doctor::handle_doctor(*json, *strict).await,
        Commands::Onboard {
            role,
            entrypoint,
            module,
            framework,
            contract,
            apply,
        } => {
            commands::onboard::handle_onboard(
                role.clone(),
                entrypoint.clone(),
                module.clone(),
                framework.clone(),
                contract.clone(),
                *apply,
            )
            .await
        }
        Commands::Benchmark {
            file,
            variant,
            iterations,
            warmup,
            output,
            json,
        } => {
            commands::benchmark::handle_benchmark(
                file.clone(),
                variant.clone(),
                *iterations,
                *warmup,
                output.clone(),
                *json,
            )
            .await
        }
        Commands::Domain { action } => match action {
            DomainAction::Validate { file, json } => {
                commands::domain::handle_validate(file.clone(), *json).await
            }
            DomainAction::Bootstrap {
                input,
                source,
                output,
            } => {
                commands::domain::handle_bootstrap(input.clone(), source.clone(), output.clone())
                    .await
            }
        },
        Commands::Contract { action } => match action {
            ContractAction::Releases(args) => commands::contract_releases::handle(args).await,
            ContractAction::Resolve { deps, lock } => {
                commands::contract::handle_resolve(deps.clone(), lock.clone()).await
            }
            ContractAction::Verify { deps, lock } => {
                commands::contract::handle_verify(deps.clone(), lock.clone()).await
            }
            ContractAction::Diff { before, after } => {
                commands::contract::handle_diff(before.clone(), after.clone()).await
            }
            ContractAction::Facade { alias, lock } => {
                commands::contract::handle_facade(lock.clone(), alias.clone()).await
            }
            ContractAction::CheckSource { source, lock } => {
                commands::contract::handle_check_source(source.clone(), lock.clone()).await
            }
        },
        Commands::Packages { action } => match action {
            PackagesAction::AdaptationInputs { inputs } => {
                commands::packages::handle_adaptation_inputs(inputs.clone()).await
            }
            PackagesAction::CheckAdaptation { inputs, report } => {
                commands::packages::handle_check_adaptation(inputs.clone(), report.clone()).await
            }
            PackagesAction::AdaptLibrary {
                inputs,
                recipe,
                out,
            } => {
                commands::packages::handle_adapt_library(
                    inputs.clone(),
                    recipe.clone(),
                    out.clone(),
                )
                .await
            }
            PackagesAction::DiffAdaptation {
                before,
                after,
                before_inputs,
                after_inputs,
            } => {
                commands::packages::handle_diff_adaptation(
                    before.clone(),
                    after.clone(),
                    before_inputs.clone(),
                    after_inputs.clone(),
                )
                .await
            }
            PackagesAction::ForkLibrary {
                source_manifest,
                name,
                version,
                out,
            } => {
                commands::packages::handle_fork_library(
                    source_manifest.clone(),
                    name.clone(),
                    version.clone(),
                    out.clone(),
                )
                .await
            }
            PackagesAction::CheckLibraryApi { inputs, api } => {
                commands::packages::handle_check_library_api(inputs.clone(), api.clone()).await
            }
            PackagesAction::PlanAdaptation { inputs, api, out } => {
                commands::packages::handle_plan_adaptation(inputs.clone(), api.clone(), out.clone())
                    .await
            }
            PackagesAction::InitLibrary {
                directory,
                name,
                json,
            } => {
                commands::packages::handle_init_library(directory.clone(), name.clone(), *json)
                    .await
            }
            PackagesAction::CheckLibrary {
                source_manifest,
                json,
            } => commands::packages::handle_check_library(source_manifest.clone(), *json).await,
            PackagesAction::Build {
                source,
                source_manifest,
                out,
                json,
            } => {
                commands::packages::handle_build_input(
                    source.clone(),
                    source_manifest.clone(),
                    out.clone(),
                    *json,
                )
                .await
            }
            PackagesAction::Resolve { deps, lock } => {
                commands::packages::handle_resolve(deps.clone(), lock.clone()).await
            }
            PackagesAction::Verify { deps, lock } => {
                commands::packages::handle_verify(deps.clone(), lock.clone()).await
            }
            PackagesAction::Inspect { alias, lock } => {
                commands::packages::handle_inspect(lock.clone(), alias.clone()).await
            }
            PackagesAction::Diff {
                before,
                after,
                approvals,
            } => {
                commands::packages::handle_diff(before.clone(), after.clone(), approvals.clone())
                    .await
            }
            PackagesAction::CheckSource {
                source,
                package_lock,
                ui_lock,
                target,
                json,
            } => {
                commands::packages::handle_check_source(
                    source.clone(),
                    package_lock.clone(),
                    ui_lock.clone(),
                    target.clone(),
                    *json,
                )
                .await
            }
            PackagesAction::Run {
                source,
                package_lock,
                ui_lock,
                target,
                once,
                launch,
            } => {
                commands::ui::handle_run_with_packages(
                    source.clone(),
                    ui_lock.clone(),
                    package_lock.clone(),
                    target.clone(),
                    *once,
                    *launch,
                )
                .await
            }
        },
        Commands::Extensions { action } => match action {
            ExtensionsAction::PrepareIde {
                alias,
                deps,
                interface,
                json,
            } => {
                let result = acore::editor::foreign::prepare(deps, alias, interface.as_deref())?;
                if *json {
                    println!("{}", serde_json::to_string_pretty(&result)?);
                } else {
                    println!(
                        "Prepared {}: {}",
                        alias,
                        result["receipt"].as_str().unwrap_or("")
                    );
                }
                Ok(())
            }
            ExtensionsAction::Interface {
                alias,
                deps,
                authority_lock,
                target,
                out,
                json,
            } => {
                commands::extensions::handle_interface(
                    deps.clone(),
                    alias.clone(),
                    authority_lock.clone(),
                    target.clone(),
                    out.clone(),
                    *json,
                )
                .await
            }
            ExtensionsAction::InterfaceDiff {
                before,
                after,
                json,
            } => {
                commands::extensions::handle_interface_diff(before.clone(), after.clone(), *json)
                    .await
            }
            ExtensionsAction::RustInspect {
                alias,
                deps,
                view,
                json,
            } => {
                commands::extensions::handle_rust_inspect(
                    deps.clone(),
                    alias.clone(),
                    view.clone(),
                    *json,
                )
                .await
            }
            ExtensionsAction::MigrateRust {
                alias,
                deps,
                out,
                write,
                check,
                json,
            } => {
                commands::extensions::handle_migrate_rust(
                    deps.clone(),
                    alias.clone(),
                    out.clone(),
                    *write,
                    *check,
                    *json,
                )
                .await
            }
            ExtensionsAction::TypeScriptInspect {
                alias,
                deps,
                view,
                json,
            } => {
                commands::extensions::handle_typescript_inspect(
                    deps.clone(),
                    alias.clone(),
                    view.clone(),
                    *json,
                )
                .await
            }
            ExtensionsAction::PythonInspect {
                alias,
                deps,
                view,
                json,
            } => {
                commands::extensions::handle_python_inspect(
                    deps.clone(),
                    alias.clone(),
                    view.clone(),
                    *json,
                )
                .await
            }
            ExtensionsAction::SourceBuild {
                alias,
                deps,
                out,
                target,
                clean,
            } => {
                commands::extensions::handle_source_build(
                    deps.clone(),
                    alias.clone(),
                    out.clone(),
                    target.clone(),
                    *clean,
                )
                .await
            }
            ExtensionsAction::SourceRelease {
                alias,
                deps,
                out,
                workflow,
                application,
                application_version,
                clean,
            } => {
                commands::extensions::handle_source_release(
                    deps.clone(),
                    alias.clone(),
                    out.clone(),
                    workflow.clone(),
                    application.clone(),
                    application_version.clone(),
                    *clean,
                    true,
                )
                .await
            }
            ExtensionsAction::Build { source, out } => {
                commands::extensions::handle_build(source.clone(), out.clone()).await
            }
            ExtensionsAction::Sign { artifact, key, out } => {
                commands::extensions::handle_sign(artifact.clone(), key.clone(), out.clone()).await
            }
            ExtensionsAction::Resolve { deps, lock } => {
                commands::extensions::handle_resolve(deps.clone(), lock.clone()).await
            }
            ExtensionsAction::Verify { manifest } => {
                commands::extensions::handle_verify(manifest.clone()).await
            }
            ExtensionsAction::Inspect {
                alias,
                manifest,
                ownership,
                json,
                watch,
                schema,
                extension,
                scope,
                cursor,
                limit,
                connection,
                interval_ms,
                count,
            } => {
                if *ownership || *schema {
                    let code = commands::extensions_inspect::handle_ownership(
                        commands::extensions_inspect::OwnershipOptions {
                            json: *json,
                            watch: *watch,
                            schema: *schema,
                            extension: extension.clone().or_else(|| alias.clone()),
                            scope: *scope,
                            cursor: cursor.clone(),
                            limit: *limit,
                            connection: connection.clone(),
                            interval_ms: *interval_ms,
                            count: *count,
                        },
                    )
                    .await;
                    if code != 0 {
                        std::process::exit(code);
                    }
                    Ok(())
                } else {
                    let alias = alias.clone().expect("clap requires the alias without --ownership");
                    commands::extensions::handle_inspect(manifest.clone(), alias).await
                }
            }
            ExtensionsAction::Permissions { alias, manifest } => {
                commands::extensions::handle_permissions(manifest.clone(), alias.clone()).await
            }
            ExtensionsAction::Graph { manifest } => {
                commands::extensions::handle_graph(manifest.clone()).await
            }
            ExtensionsAction::Diff {
                before,
                after,
                approvals,
            } => {
                commands::extensions::handle_diff(before.clone(), after.clone(), approvals.clone())
                    .await
            }
            ExtensionsAction::Test { manifest } => {
                commands::extensions::handle_test(manifest.clone()).await
            }
            ExtensionsAction::Run {
                alias,
                manifest,
                target,
                export,
                input,
                state,
                audit_out,
                snapshots,
                scenario,
                scenario_name,
                deadline_ms,
                record_tape,
            } => {
                commands::extensions::handle_run(
                    manifest.clone(),
                    alias.clone(),
                    target.clone(),
                    export.clone(),
                    input.clone(),
                    state.clone(),
                    audit_out.clone(),
                    commands::extensions::RunUiOptions {
                        snapshots: snapshots.clone(),
                        scenario: scenario.clone(),
                        scenario_name: scenario_name.clone(),
                        deadline_ms: *deadline_ms,
                        record_tape: record_tape.clone(),
                    },
                )
                .await
            }
            ExtensionsAction::Replay { tape, manifest, alias, target, to_scenario, deadline_ms, allow_identity_mismatch } => {
                commands::extension_replay::handle_replay(
                    tape.clone(),
                    manifest.clone(),
                    alias.clone(),
                    target.clone(),
                    to_scenario.clone(),
                    *deadline_ms,
                    *allow_identity_mismatch,
                )
                .await
            }
        },
        Commands::Dependencies { action } => match action {
            DependenciesAction::Check { deps, json, against, from_summary, out } => {
                commands::dependencies::handle_check_with(deps.clone(), *json, against.clone(), from_summary.then(|| out.clone())).await
            }
            DependenciesAction::Request { alias, deps, from_summary, write, format, json, out } => {
                commands::dependencies_request::handle_request(deps.clone(), alias.clone(), *from_summary, *write, *format, *json, out.clone()).await
            }
            DependenciesAction::Format { deps, check, write, permissions } => {
                commands::dependencies::handle_format(deps.clone(), *check, *write, *permissions).await
            }
            DependenciesAction::Migrate { deps, out, write } => {
                commands::dependencies::handle_migrate(deps.clone(), out.clone(), *write).await
            }
            DependenciesAction::Schema => commands::dependencies::handle_schema().await,
            DependenciesAction::Completions { path, json } => {
                commands::dependencies::handle_completions(path.clone(), *json).await
            }
            DependenciesAction::Hover { path, json } => {
                commands::dependencies::handle_hover(path.clone(), *json).await
            }
            DependenciesAction::Resolve {
                deps,
                lock,
                cache,
                workspace_view,
                locked,
                offline,
                json,
            } => {
                commands::dependencies::handle_resolve(
                    deps.clone(),
                    lock.clone().unwrap_or_else(|| {
                        axiom_lib::project_state::deps_lock(
                            deps.parent()
                                .filter(|parent| !parent.as_os_str().is_empty())
                                .unwrap_or_else(|| std::path::Path::new(".")),
                        )
                    }),
                    cache.clone(),
                    workspace_view.clone(),
                    *locked,
                    *offline,
                    *json,
                )
                .await
            }
            DependenciesAction::Verify { lock, cache, json } => {
                commands::dependencies::handle_verify(lock.clone(), cache.clone(), *json).await
            }
            DependenciesAction::Inspect { lock, json } => {
                commands::dependencies::handle_inspect(lock.clone(), *json).await
            }
            DependenciesAction::CheckCompat {
                package,
                deps,
                registry,
                cache,
                json,
            } => {
                commands::dependencies::handle_check_compat(
                    package.clone(),
                    deps.clone(),
                    registry.clone(),
                    cache.clone(),
                    *json,
                )
                .await
            }
            DependenciesAction::Cache { action } => match action {
                DependencyCacheAction::Verify { cache, json } => {
                    commands::dependencies::handle_cache_verify(cache.clone(), *json).await
                }
                DependencyCacheAction::Prune { cache, locks, json } => {
                    commands::dependencies::handle_cache_prune(cache.clone(), locks.clone(), *json)
                        .await
                }
                DependencyCacheAction::Recover { lock, cache, json } => {
                    commands::dependencies::handle_cache_recover(lock.clone(), cache.clone(), *json)
                        .await
                }
            },
        },
        Commands::Database { action } => match action {
            DatabaseAction::Migrate(args) if args.remote.target().is_some() => {
                commands::database_remote::migrate(args).await
            }
            DatabaseAction::Migrate(args) => {
                commands::database_dev::migrate(args, false, None).await
            }
            DatabaseAction::Rollback(args) if args.remote.target().is_some() => {
                commands::database_remote::rollback(args).await
            }
            DatabaseAction::Rollback(args) => commands::database_dev::rollback(args).await,
            DatabaseAction::Status(args) if args.remote.target().is_some() => {
                commands::database_remote::status(args).await
            }
            DatabaseAction::Status(args) => commands::database_dev::read(args, false).await,
            DatabaseAction::Pull(args) => commands::database_remote::pull(args).await,
            DatabaseAction::Convert { action } => commands::database_convert::run(action).await,
            DatabaseAction::Runtime { command } => commands::database_runtime::run(command),
            DatabaseAction::Impact { action: commands::database_impact::ImpactAction::Get(args) } => commands::data_metadata::handle_impact(args).await,
            DatabaseAction::Impact { action } => commands::database_impact::run_check(action),
            DatabaseAction::Sqlite { command } => commands::database_sqlite::run(command),
            DatabaseAction::Fleet { command } => commands::database_fleet::run(command).await,
            DatabaseAction::Check { source } => commands::database::check(source),
            DatabaseAction::Build { source, out } => {
                commands::database::build(source, out.as_deref())
            }
            DatabaseAction::Inspect { source } => commands::database::inspect(source),
            DatabaseAction::Diff {
                before,
                after,
                from,
                to,
                project,
                environment,
                json,
            } => {
                if let (Some(project), Some(environment)) = (project, environment) {
                    commands::database_remote::diff(before, project, environment, *json).await
                } else if let Some(after) = after {
                    commands::database::diff(before, after)
                } else {
                    commands::database_dev::diff(
                        before,
                        from.as_deref()
                            .ok_or_else(|| anyhow::anyhow!("provide --from VERSION"))?,
                        to.as_deref().unwrap_or("working"),
                        *json,
                    )
                }
            }
            DatabaseAction::Fmt { source, write } => commands::database::format(source, *write),
            DatabaseAction::Catalog => commands::database::catalog(),
            DatabaseAction::BindingCheck { deployment } => {
                commands::database::binding_check(deployment)
            }
            DatabaseAction::InspectLive { deployment, source } => {
                commands::database::inspect_live(deployment, source.as_deref(), None).await
            }
            DatabaseAction::ImportSql {
                input,
                namespace,
                database,
                schemas,
                postgres_major,
                out,
            } => commands::database::import(
                input,
                namespace,
                database,
                schemas,
                *postgres_major,
                "sql",
                out.as_deref(),
            ),
            DatabaseAction::ImportHcl {
                input,
                namespace,
                database,
                schemas,
                postgres_major,
                out,
            } => commands::database::import(
                input,
                namespace,
                database,
                schemas,
                *postgres_major,
                "hcl",
                out.as_deref(),
            ),
            DatabaseAction::Adopt {
                deployment,
                source,
                out,
            } => {
                commands::database::inspect_live(deployment, source.as_deref(), out.as_deref())
                    .await
            }
            DatabaseAction::VerifyIsolation { deployment, source } => {
                commands::database::verify_isolation(deployment, source.as_deref()).await
            }
            DatabaseAction::Graph { input } => commands::database::graph(input, None),
            DatabaseAction::Explain { input, id } => commands::database::graph(input, Some(id)),
            DatabaseAction::EvolutionCheck {
                source,
                previous,
                evolution,
            } => commands::database::evolution_check(source, previous.as_deref(), evolution),
            DatabaseAction::Plan {
                source,
                deployment,
                dev_profile,
                baseline,
                parent,
                tests,
                evolution,
                checkpoint,
            } => {
                commands::database::plan(
                    source,
                    deployment,
                    dev_profile,
                    baseline.as_deref(),
                    parent.as_deref(),
                    tests.as_deref(),
                    evolution.as_deref(),
                    checkpoint.as_deref(),
                )
                .await
            }
            DatabaseAction::History {
                action,
                source,
                connection,
                remote,
                json,
                watch,
            } => match action {
                _ if remote.target().is_some() && action.is_some() => {
                    anyhow::bail!("--project and --environment apply to `database history CONTRACT`, not to its subcommands")
                }
                None if remote.target().is_some() => {
                    commands::database_remote::history(
                        source.as_deref().ok_or_else(|| {
                            anyhow::anyhow!("provide a database contract path")
                        })?,
                        remote,
                        *json,
                    )
                    .await
                }
                None => {
                    commands::database_dev::read(
                        &commands::database_dev::ReadArgs {
                            source: source.clone().ok_or_else(|| {
                                anyhow::anyhow!("provide a database contract path")
                            })?,
                            connection: connection.clone(),
                            remote: Default::default(),
                            json: *json,
                            watch: *watch,
                            check: false,
                            live: false,
                        },
                        true,
                    )
                    .await
                }
                Some(DatabaseHistoryAction::Export { source, head, out }) => {
                    commands::database::history_export(source, head.as_deref(), out)
                }
                Some(DatabaseHistoryAction::Checkpoint { source, head, out }) => {
                    commands::database::history_checkpoint(source, head.as_deref(), out)
                }
                Some(DatabaseHistoryAction::Verify { bundle }) => {
                    commands::database::history_verify(bundle)
                }
                Some(DatabaseHistoryAction::Import { bundle, source }) => {
                    commands::database::history_import(bundle, source)
                }
                Some(DatabaseHistoryAction::ImportAtlas {
                    bundle,
                    directory,
                    deployment,
                    revision_schema,
                    revision_table,
                    legacy_stopped,
                }) => {
                    commands::database::history_import_atlas(
                        bundle,
                        directory,
                        deployment,
                        revision_schema,
                        revision_table,
                        *legacy_stopped,
                    )
                    .await
                }
            },
            DatabaseAction::Release { action } => match action {
                DatabaseReleaseAction::Keygen { out } => commands::database::release_keygen(out),
                DatabaseReleaseAction::Sign {
                    bundle,
                    key_file,
                    allow_destructive,
                    allow_data_dependent,
                } => commands::database::release_sign(
                    bundle,
                    key_file,
                    *allow_destructive,
                    *allow_data_dependent,
                ),
                DatabaseReleaseAction::RepairIndex {
                    bundle,
                    deployment,
                    index_id,
                    index_oid,
                    strategy,
                    key_file,
                    out,
                } => commands::database::release_repair_index(
                    bundle, deployment, index_id, index_oid, strategy, key_file, out,
                ),
                DatabaseReleaseAction::Verify {
                    bundle,
                    trusted_key,
                } => commands::database::release_verify(bundle, trusted_key),
            },
            DatabaseAction::Target { action } => match action {
                DatabaseTargetAction::BindingCheck { deployment } => {
                    commands::database::target_binding_check(deployment)
                }
                DatabaseTargetAction::Register { bundle, deployment } => {
                    commands::database::target_operation(
                        bundle,
                        deployment,
                        axiom_database::execution::Action::Register,
                    )
                    .await
                }
                DatabaseTargetAction::Status { bundle, deployment } => {
                    commands::database::target_operation(
                        bundle,
                        deployment,
                        axiom_database::execution::Action::Status,
                    )
                    .await
                }
                DatabaseTargetAction::Verify { bundle, deployment } => {
                    commands::database::target_operation(
                        bundle,
                        deployment,
                        axiom_database::execution::Action::Verify,
                    )
                    .await
                }
                DatabaseTargetAction::Reconcile {
                    bundle,
                    deployment,
                    repair,
                } => {
                    commands::database::target_reconcile(bundle, deployment, repair.as_deref())
                        .await
                }
            },
            DatabaseAction::Apply { bundle, deployment } => {
                commands::database::target_operation(
                    bundle,
                    deployment,
                    axiom_database::execution::Action::Apply,
                )
                .await
            }
        },
        Commands::Ui { action } => match action {
            UiAction::Host { action } => match action {
                UiHostAction::Install {
                    target,
                    release_manifest,
                    version,
                    offline,
                    variant,
                    host_root,
                    non_interactive,
                } => {
                    commands::ui::handle_host_install(
                        target.clone(),
                        release_manifest.clone(),
                        variant.clone(),
                        host_root.clone(),
                        *non_interactive,
                        version.clone(),
                        *offline,
                    )
                    .await
                }
                UiHostAction::Status { target } => {
                    commands::ui::handle_host_status(target.clone()).await
                }
                UiHostAction::Recover { target } => {
                    commands::ui::handle_host_recover(target.clone()).await
                }
                UiHostAction::Rollback {
                    target,
                    version,
                    variant,
                } => {
                    commands::ui::handle_host_rollback(
                        target.clone(),
                        version.clone(),
                        variant.clone(),
                    )
                    .await
                }
                UiHostAction::Quarantine {
                    target,
                    version,
                    incident,
                } => {
                    commands::ui::handle_host_quarantine(
                        target.clone(),
                        version.clone(),
                        incident.clone(),
                    )
                    .await
                }
            },
            UiAction::Init { directory, target } => {
                commands::ui::handle_init(directory.clone(), target.clone()).await
            }
            UiAction::Check {
                source,
                lock,
                target,
            } => commands::ui::handle_check(source.clone(), lock.clone(), target.clone()).await,
            UiAction::Run {
                source,
                lock,
                target,
                once,
                launch,
            } => {
                commands::ui::handle_run(
                    source.clone(),
                    lock.clone(),
                    target.clone(),
                    *once,
                    *launch,
                )
                .await
            }
            UiAction::Inspect {
                view,
                source,
                lock,
                target,
                max_symbols,
                package_lock,
            } => {
                commands::ui::handle_inspect(
                    view.clone(),
                    source.clone(),
                    lock.clone(),
                    target.clone(),
                    *max_symbols,
                    package_lock.clone(),
                )
                .await
            }
            UiAction::Context {
                source,
                lock,
                target,
                max_symbols,
            } => {
                commands::ui::handle_context(
                    source.clone(),
                    lock.clone(),
                    target.clone(),
                    *max_symbols,
                )
                .await
            }
            UiAction::AiCheck {
                source,
                proposed,
                base,
                lock,
                target,
            } => {
                commands::ui::handle_ai_check(
                    source.clone(),
                    proposed.clone(),
                    base.clone(),
                    lock.clone(),
                    target.clone(),
                )
                .await
            }
            UiAction::Doctor { target, json } => {
                commands::ui::handle_doctor(target.clone(), *json).await
            }
            UiAction::Capabilities {
                target,
                kind,
                query,
                json,
            } => {
                commands::ui::handle_capabilities(target.clone(), *kind, query.clone(), *json).await
            }
            UiAction::Test {
                source,
                lock,
                target,
                suite,
                layer,
                report,
            } => {
                commands::ui::handle_test_options(
                    source.clone(),
                    lock.clone(),
                    target.clone(),
                    suite.clone(),
                    *layer,
                    report.clone(),
                )
                .await
            }
            UiAction::Build {
                source,
                lock,
                target,
                out,
                development,
                package_lock,
                infra_environment,
                instance,
            } => {
                commands::frontend_wiring::set_environment(infra_environment.clone(), instance.clone())?;
                commands::ui::handle_build_with_packages(
                    source.clone(),
                    lock.clone(),
                    target.clone(),
                    out.clone(),
                    *development,
                    package_lock.clone(),
                )
                .await
            }
        },
        Commands::Run {
            source,
            environment,
            lock,
            target,
            mode,
            connection,
            database_policy,
            no_shell,
            execute,
            debug,
            frozen,
            once,
            launch,
            variant,
            deployment,
            bindings,
            delivery,
            fixtures,
            identities,
            watch,
            auth_environment,
            runtime_source,
        } => {
            commands::ui::set_auth_environment(auth_environment.clone())?;
            commands::worker_run::set_runtime_source(runtime_source.clone());
            if commands::app::is_axiom_application(source) {
                if environment.is_some()
                    || mode.is_some()
                    || variant.is_some()
                    || deployment.is_some()
                    || bindings.is_some()
                    || delivery.is_some()
                    || fixtures.is_some()
                    || identities.is_some()
                    || *watch
                {
                    anyhow::bail!("--mode, --variant, --deployment, --bindings, --delivery, --fixtures, --identities and --watch apply only to backend .acore sources");
                }
                if *once {
                    anyhow::bail!("--once applies to authored .acore sessions, not packaged .axiomapp execution");
                }
                commands::app::handle_run(source.clone(), target.clone(), *launch).await
            } else {
                match commands::run::classify_acore_source(source)? {
                    commands::run::AcoreSourceKind::Database => {
                        if environment.is_some()
                            || target.is_some()
                            || mode.is_some()
                            || *launch
                            || *watch
                        {
                            anyhow::bail!("database run accepts connection, migration and SQL options; use database status --watch to monitor changes");
                        }
                        commands::database_dev::run(
                            source,
                            connection,
                            database_policy,
                            *frozen,
                            *no_shell || *once,
                            execute.as_deref(),
                        )
                        .await
                    }
                    commands::run::AcoreSourceKind::Backend => {
                        if target.is_some() {
                            anyhow::bail!("--target applies to frontend .acore sources, not backend execution");
                        }
                        if lock.is_some() || *frozen || *once {
                            anyhow::bail!(
                                "--lock, --frozen, and --once apply to frontend .acore sources"
                            );
                        }
                        if *launch {
                            anyhow::bail!("--launch applies to frontend .acore sources, not backend execution");
                        }
                        if environment.is_none()
                            && commands::database_dev::has_storage(source)
                            && deployment.is_none()
                            && mode.unwrap_or(commands::run::RunMode::Service)
                                == commands::run::RunMode::Service
                        {
                            commands::database_dev::run_backend(
                                source,
                                connection,
                                database_policy,
                                variant.as_deref(),
                                connection.host.as_deref().unwrap_or("127.0.0.1"),
                                connection.port.unwrap_or(8080),
                                *debug,
                            )
                            .await
                        } else {
                            commands::run::handle_backend(
                                source.clone(),
                                mode.unwrap_or(commands::run::RunMode::Service),
                                environment.clone(),
                                connection
                                    .host
                                    .clone()
                                    .unwrap_or_else(|| "127.0.0.1".into()),
                                connection.port.unwrap_or(8080),
                                *debug,
                                variant.clone(),
                                deployment.clone(),
                                bindings.clone(),
                                delivery.clone(),
                                fixtures.clone(),
                                identities.clone(),
                                *watch,
                                connection,
                                database_policy,
                            )
                            .await
                        }
                    }
                    commands::run::AcoreSourceKind::Frontend => {
                        // --env selects the infrastructure environment a
                        // baseUrlFrom reads (default: the single emulated one).
                        commands::frontend_wiring::set_environment(environment.clone(), None)?;
                        if mode.is_some()
                            || variant.is_some()
                            || deployment.is_some()
                            || bindings.is_some()
                            || delivery.is_some()
                            || fixtures.is_some()
                            || identities.is_some()
                            || *watch
                        {
                            anyhow::bail!(
                                "--mode, --variant, --deployment, --bindings, --delivery, --fixtures, --identities and --watch apply only to backend .acore sources"
                            );
                        }
                        let prepared_lock =
                            commands::run::prepare_frontend(source, lock.as_deref(), *frozen)
                                .await?;
                        let selected_target =
                            commands::run::frontend_target(source, target.as_deref())?;
                        if selected_target == "web" {
                            if let Some(port) = connection.port {
                                std::env::set_var("AXIOM_UI_WEB_PORT", port.to_string());
                            }
                        }
                        commands::ui::handle_run(
                            source.clone(),
                            prepared_lock,
                            selected_target,
                            *once,
                            *launch,
                        )
                        .await
                    }
                }
            }
        }
        Commands::Security { action } => match action {
            SecurityAction::Check {
                file,
                json,
                fail_on_warning,
            } => commands::security::handle_check(file.clone(), *json, *fail_on_warning).await,
        },
        Commands::Test { file, tag, variant, sandbox, environment, isolate } => {
            let sandbox = sandbox.then(|| commands::test_sandbox::SandboxTestArgs {
                environment: environment.clone(),
                isolate: isolate.unwrap_or_default(),
            });
            let code = commands::test::handle_test(file.clone(), tag.clone(), variant.clone(), sandbox).await?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Commands::Scenario { action } => commands::scenario::handle(action).await,
        Commands::Codes { json } => commands::codes::handle(*json),
        Commands::Serve(input) => commands::serve::handle(input.clone()).await,
        Commands::Mock(input) => commands::mock::handle(input.clone()).await,
        Commands::Deploy { target } => match target {
            DeployTarget::Frontend(args) => {
                deploy_exit(commands::deployments::handle_frontend(args).await)
            }
            DeployTarget::Backend(args) => {
                deploy_exit(commands::deployments::handle_backend(args).await)
            }
            DeployTarget::MockServer { file } => {
                let path = file
                    .clone()
                    .unwrap_or_else(|| std::path::PathBuf::from("axiom.acore"));
                commands::deploy::handle_deploy_mock_server(path).await
            }
        },
        Commands::Deployments(args) => deploy_exit(commands::deployments::handle(args).await),
        Commands::Repl => {
            tokio::task::spawn_blocking(|| {
                acore::repl::run_repl();
            })
            .await
            .unwrap();
            Ok(())
        }
        Commands::Lsp {
            version_json,
            version,
        } => {
            if *version_json || *version {
                commands::lsp::print_version(*version_json);
            } else {
                acore::server::run_server().await;
            }
            Ok(())
        }
        Commands::Eval {
            file,
            format,
            variant,
        } => {
            let mut evaluator =
                acore::evaluator::Evaluator::new(acore::security::SecurityManager::allow_all());
            evaluator.active_variant = variant.clone();

            let uri = format!(
                "file://{}",
                file.canonicalize()
                    .map_err(|error| anyhow::anyhow!("Cannot read {}: {error}", file.display()))?
                    .display()
            );
            let val = evaluator.evaluate_module(&uri)?;

            let out_fmt = match format.as_deref().unwrap_or("pcf").to_lowercase().as_str() {
                "json" => acore::render::OutputFormat::Json,
                "yaml" => acore::render::OutputFormat::Yaml,
                "md" | "markdown" => acore::render::OutputFormat::Markdown,
                _ => acore::render::OutputFormat::Pcf,
            };

            if let Some(out) = acore::render::process_outputs(&mut evaluator, &val, out_fmt, None)?
            {
                println!("{}", out);
            }
            Ok(())
        }
        Commands::Install { package, module } => {
            if package == "lsp-server" {
                if *module {
                    anyhow::bail!("install lsp-server does not accept --module");
                }
                commands::lsp::install()?;
                Ok(())
            } else if *module {
                acore::package::install_tool(package)
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?;
                Ok(())
            } else if commands::app::is_axiom_application(Path::new(package)) {
                commands::app::handle_install(PathBuf::from(package)).await
            } else {
                anyhow::bail!("Unsupported install target `{package}`. Use `install lsp-server`, `install FILE.axiomapp`, or `install MODULE --module`.")
            }
        }
        Commands::Package { artifacts, out } => {
            commands::app::handle_package(artifacts.clone(), out.clone()).await
        }

        Commands::Build {
            file,
            out,
            target,
            lock,
            variant,
            compatibility_baseline,
            frozen_interface,
            release,
            project,
            version,
            auth_environment,
            infra_environment,
            instance,
        } => {
            commands::ui::set_auth_environment(auth_environment.clone())?;
            commands::frontend_wiring::set_environment(infra_environment.clone(), instance.clone())?;
            let output = commands::contract_build::build(
                Path::new(file),
                out.as_deref(),
                commands::contract_build::Options {
                    variant: variant.as_deref(),
                    target: target.as_deref(),
                    lock: lock.as_deref(),
                    compatibility_baseline: compatibility_baseline.as_deref(),
                    frozen_interface: frozen_interface.as_deref(),
                    release: *release,
                },
            )
            .await?;
            if *release {
                commands::release::handle_release(
                    output
                        .to_str()
                        .ok_or_else(|| anyhow::anyhow!("Artifact path is not UTF-8"))?,
                    project.as_deref(),
                    version.as_deref(),
                    Some(Path::new(file)),
                    variant.as_deref().unwrap_or("default"),
                )
                .await?;
            }
            Ok(())
        }
        Commands::Release {
            file_path,
            project,
            version,
        } => {
            let path = file_path.clone().unwrap_or_else(default_backend_artifact);
            let default_source = Path::new("axiom.acore");
            commands::release::handle_release(
                path.to_str().unwrap(),
                project.as_deref(),
                version.as_deref(),
                default_source.is_file().then_some(default_source),
                "default",
            )
            .await
        }
        Commands::Inspect {
            action: Some(action),
            ..
        } => commands::inspector::handle(action).await,
        Commands::Inspect { path, .. } => {
            let path = path.clone().unwrap_or_else(default_backend_artifact);
            if path.is_dir()
                || path.extension().and_then(|extension| extension.to_str()) == Some("acore")
            {
                return commands::inspector::handle(
                    &commands::inspector::InspectorAction::Overview {
                        path,
                        format: commands::inspector::InspectorFormat::Human,
                    },
                )
                .await;
            }
            if commands::app::is_axiom_application(&path) {
                return commands::app::handle_inspect(path.clone()).await;
            }
            if commands::contract_build::inspect(&path)? {
                return Ok(());
            }
            handle_inspect(&path).await
        }
        Commands::Auth(args) => commands::auth::handle(args).await,
        Commands::Branch(args) => commands::branch::handle(args).await,
        Commands::Intel(args) => commands::intel::handle(args).await,
        Commands::Infra(args) => commands::infra::handle(args).await,
        Commands::Workspace(args) => commands::workspace::handle(args).await,
        Commands::Project { action } => match action {
            ProjectAction::List { archived: false } => commands::project::handle_project_list().await,
            ProjectAction::List { archived: true } => commands::project_archive::handle_list_archived().await,
            ProjectAction::Archive { project, project_option, yes, wait, json } => {
                commands::project_archive::handle_archive(project.as_deref().or(project_option.as_deref()), *yes, *wait, *json).await
            }
            ProjectAction::Restore { project, project_option, wait, json } => {
                commands::project_archive::handle_restore(project.as_deref().or(project_option.as_deref()), *wait, *json).await
            }
            ProjectAction::ArchiveStatus { project, project_option, json } => {
                commands::project_archive::handle_status(project.as_deref().or(project_option.as_deref()), *json).await
            }
            ProjectAction::Resources { project, action } => {
                commands::resources::handle(&project, action.as_ref()).await
            }
            ProjectAction::Signers { action } => commands::signers::handle(action).await,
            ProjectAction::Sandboxes(args) => commands::sandbox_environments::handle(args).await,
            ProjectAction::RenamedEnvironments { .. } => unreachable!("refused in renamed_command_or_exit"),
            ProjectAction::Create {
                name,
                slug,
                description,
                path,
                tier,
                database,
                region,
                environment,
            } => {
                let selection = axiom_cloud::resources::ResourceSelection::new(
                    &tier,
                    database.as_deref(),
                    region.as_deref(),
                    &environment,
                )?;
                commands::project::handle_project_create(
                    name.clone(),
                    slug.clone(),
                    description.clone(),
                    path.clone(),
                    selection,
                )
                .await
            }
            ProjectAction::Link { project_id } => {
                commands::project::handle_project_link(project_id.clone()).await
            }
            ProjectAction::RotateKey { project } => {
                commands::project::handle_project_rotate_key(project.clone()).await
            }
            ProjectAction::Resolve { dir } => {
                acore::project_cmd::resolve_project(dir.to_str().unwrap())
                    .map_err(|e| anyhow::anyhow!(e.to_string()))
            }
            ProjectAction::Package { dir } => {
                acore::project_cmd::package_project(dir.to_str().unwrap())
                    .map_err(|e| anyhow::anyhow!(e.to_string()))
            }
        },
        Commands::Pull {
            source,
            contract,
            contract_config,
            framework,
            name,
            out,
            base_url,
            variant,
            fix,
            watch,
        } => {
            commands::pull::handle_pull_with(
                source.clone(),
                contract.clone(),
                contract_config.clone(),
                framework.clone(),
                name.clone(),
                out.clone(),
                commands::pull::PullOptions {
                    base_url: base_url.clone(),
                    variant: variant.clone(),
                    fix: *fix,
                    watch: *watch,
                },
            )
            .await
        }
        Commands::Watch { build, variant } => {
            if *build {
                commands::watch::handle_watch_dynamic(true, variant.clone()).await
            } else {
                commands::watch::handle_watch_consumer().await
            }
        }
        Commands::Diff {
            file1,
            file2,
            format,
            variant,
        } => {
            crate::commands::diff::handle_diff(
                file1.clone(),
                file2.clone(),
                format.clone(),
                variant.clone(),
            )
            .await
        }
        Commands::Init {
            entrypoint,
            module: Some(module),
            template: None,
            from,
            alias,
        } if module == crate::commands::init_terraform::MODULE || from.is_some() => {
            crate::commands::init_terraform::handle(entrypoint.as_deref(), module, from.as_deref(), alias.as_deref())
        }
        Commands::Init {
            entrypoint,
            module,
            template: None,
            ..
        } => crate::commands::init::handle_init(entrypoint.clone(), module.clone()).await,
        Commands::Init {
            entrypoint,
            template: Some(template),
            ..
        } => match template.as_str() {
            "flutter" => {
                let dir = entrypoint.as_deref().ok_or_else(|| {
                    anyhow::anyhow!("pass the new project directory: `axiom init --template flutter <dir>`")
                })?;
                crate::commands::init_flutter::scaffold(Path::new(dir)).await
            }
            other => anyhow::bail!("Unknown template '{other}'. Available: flutter"),
        },
        Commands::Login { step_up: true, .. } => commands::step_up::handle_login_step_up().await,
        Commands::Login {
            step_up: false,
            no_tui,
        } => commands::login::handle_login(*no_tui).await,
        Commands::Join { email } => crate::commands::join::handle_join(email.clone()).await,
        Commands::Cache { action } => {
            let mut cache_dir = crate::auth_store::get_config_dir()?;
            cache_dir.push("cache");
            cache_dir.push("sled_db");
            std::fs::create_dir_all(&cache_dir)?;

            match action {
                CacheAction::Ls => crate::commands::cache::handle_ls(&cache_dir).await,
                CacheAction::Get { key } => {
                    crate::commands::cache::handle_get(&cache_dir, key).await
                }
                CacheAction::Clear => crate::commands::cache::handle_clear(&cache_dir).await,
            }
        }
    }
}

// =========================================================================================
//  EXISTING HELPERS (Kept exactly as original to ensure full file correctness)
// =========================================================================================

fn normalize_validator_yaml(raw_spec: &str) -> String {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw_spec) {
        serde_yaml::to_string(&value).unwrap_or_else(|_| raw_spec.to_string())
    } else {
        raw_spec.to_string()
    }
}

/// A deploy or deployments failure prints `axiom <command>: <reason and next step>` and exits 1
/// (usage errors keep their own exit code).
fn deploy_exit(result: anyhow::Result<()>) -> anyhow::Result<()> {
    result.map_err(|error| {
        if error.downcast_ref::<commands::auth::Exit>().is_some() {
            error
        } else {
            commands::auth::Exit {
                code: 1,
                message: format!("{error:#}"),
            }
            .into()
        }
    })
}

fn default_backend_artifact() -> PathBuf {
    ["backend.axiom", "axiom.axiom", ".axiom"]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("backend.axiom"))
}

pub async fn handle_inspect(file_path: &Path) -> anyhow::Result<()> {
    let contract = axiom_lib::unpackager::unpack_axiom_file(file_path)?;

    let mut state = crate::state::State::new();
    state.inspect_context.contract = Some(contract);

    let mut tui = crate::tui::Tui::new().map_err(|e| anyhow::anyhow!(e))?;
    tui.enter().map_err(|e| anyhow::anyhow!(e))?;

    loop {
        tui.draw(|f| {
            let area = f.size();

            // Search Bar at Top
            let chunks = Layout::vertical([
                Constraint::Length(3),
                Constraint::Min(0),
                Constraint::Length(1), // Bottom Help Bar
            ])
            .split(area);

            // Render Search
            f.render_widget(
                Paragraph::new(format!(" Search: {}_", state.inspect_context.filter_query)).block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(Color::Cyan)),
                ),
                chunks[0],
            );

            // Main Content based on Tab
            match state.inspect_context.active_tab {
                InspectTab::Endpoints => {
                    let body = Layout::horizontal([
                        Constraint::Percentage(40),
                        Constraint::Percentage(60),
                    ])
                    .split(chunks[1]);
                    render_endpoint_list(f, body[0], &state);
                    render_endpoint_detail(f, body[1], &state);
                }
                InspectTab::Models => {
                    render_model_browser(f, chunks[1], &state);
                }
            }

            // Help Bar
            let help = Line::from(vec![Span::raw(
                " [TAB] Switch View  [/] Search  [j/k] Navigate  [q] Quit ",
            )])
            .style(Style::default().bg(Color::Indexed(235)).fg(Color::DarkGray));
            f.render_widget(help, chunks[2]);
        })?;

        if let Some(event) = tui.event_rx.recv().await {
            match event {
                crate::tui::Event::Key(key) => match key.code {
                    KeyCode::Tab => {
                        state.inspect_context.active_tab = match state.inspect_context.active_tab {
                            InspectTab::Endpoints => InspectTab::Models,
                            InspectTab::Models => InspectTab::Endpoints,
                        };

                        state.inspect_context.selected_endpoint_idx = 0;
                        state.inspect_context.selected_model_idx = 0;
                    }
                    KeyCode::Char('q') | KeyCode::Esc => break,
                    KeyCode::Up | KeyCode::Char('k') => {
                        state.inspect_context.selected_endpoint_idx = state
                            .inspect_context
                            .selected_endpoint_idx
                            .saturating_sub(1)
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        match state.inspect_context.active_tab {
                            InspectTab::Endpoints => {
                                let count = state
                                    .inspect_context
                                    .contract
                                    .as_ref()
                                    .map(|c| c.endpoints.len())
                                    .unwrap_or(0);
                                state.inspect_context.selected_endpoint_idx =
                                    (state.inspect_context.selected_endpoint_idx + 1)
                                        .min(count.saturating_sub(1));
                            }
                            InspectTab::Models => {
                                if let Some(ref contract) = state.inspect_context.contract {
                                    // IMPORTANT: Use the combined length of models and enums
                                    let total_types =
                                        contract.ir.models.len() + contract.ir.enums.len();
                                    state.inspect_context.selected_model_idx =
                                        (state.inspect_context.selected_model_idx + 1)
                                            .min(total_types.saturating_sub(1));
                                }
                            }
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }

    tui.exit().map_err(|e| anyhow::anyhow!(e))
}

/// PERF p-int: the variable the managed kernel reads for its round mode, and
/// the mode development commands select (an explicit value is kept). The
/// test runner selects the same (`axiom_test_runner` `managed_rounds`, branch
/// `p/p-int`); the CLI does not depend on it so that it builds against either.
const MANAGED_ROUNDS_ENV: &str = "AXIOM_MANAGED_ROUNDS";
const DEVELOPMENT_MANAGED_ROUNDS: &str = "live+verify";

/// PERF p-int: the development commands (`acore run`, `acore test`) that
/// select `AXIOM_MANAGED_ROUNDS=live+verify` for the hosts they start.
fn selects_development_managed_rounds(command: &Commands) -> bool {
    matches!(command, Commands::Run { .. } | Commands::Test { .. })
}

#[cfg(test)]
mod p_int_managed_rounds_tests {
    use super::*;

    #[test]
    fn run_and_test_select_live_verify_and_serve_does_not() {
        let parse = |args: &[&str]| Cli::try_parse_from(args).unwrap();
        assert!(selects_development_managed_rounds(&parse(&["acore", "test"]).command));
        assert!(selects_development_managed_rounds(&parse(&["acore", "run", "app.acore"]).command));
        assert!(!selects_development_managed_rounds(&parse(&["acore", "serve"]).command));
        assert_eq!(DEVELOPMENT_MANAGED_ROUNDS, "live+verify");
        assert_eq!(MANAGED_ROUNDS_ENV, "AXIOM_MANAGED_ROUNDS");
    }
}

#[cfg(test)]
mod launch_tests {
    use super::*;

    #[test]
    fn hosted_database_flags_pair_and_refuse_local_connections_while_parsing() {
        use clap::error::ErrorKind;
        let kind = |args: &[&str]| Cli::try_parse_from(args).err().map(|e| e.kind());
        let hosted = ["--project", "acme", "--environment", "development"];
        for command in ["migrate", "status", "rollback", "history"] {
            let base = ["axiom", "database", command, "schema.acore"];
            let cli = Cli::try_parse_from(base.iter().chain(&hosted)).unwrap();
            assert!(!is_local_command(&cli.command), "{command} is hosted");
            assert!(is_local_command(&Cli::try_parse_from(base).unwrap().command));
            for half in [&hosted[..2], &hosted[2..]] {
                let args = base.iter().chain(half).copied().collect::<Vec<_>>();
                assert_eq!(kind(&args), Some(ErrorKind::MissingRequiredArgument), "{args:?}");
            }
            for local in [
                ["--database-url", "postgres://localhost/db"],
                ["--host", "localhost"],
                ["--port", "5432"],
                ["--database", "db"],
                ["--username", "user"],
                ["--password", "secret"],
                ["--database-file", "db.sqlite"],
                ["--ssl-mode", "require"],
                ["--tls-ca", "ca.pem"],
            ] {
                let args = base.iter().chain(&hosted).chain(&local).copied().collect::<Vec<_>>();
                assert_eq!(kind(&args), Some(ErrorKind::ArgumentConflict), "{args:?}");
            }
        }
        for command in ["status", "history"] {
            let args = ["axiom", "database", command, "schema.acore", "--watch"];
            let args = args.iter().chain(&hosted).copied().collect::<Vec<_>>();
            assert_eq!(kind(&args), Some(ErrorKind::ArgumentConflict));
        }
        let diff = ["axiom", "database", "diff", "schema.acore"];
        let cli = Cli::try_parse_from(diff.iter().chain(&hosted)).unwrap();
        assert!(!is_local_command(&cli.command));
        for extra in [&["other.acore"][..], &["--from", "1.0.0"], &["--to", "1.0.0"]] {
            let args = diff.iter().chain(&hosted).chain(extra).copied().collect::<Vec<_>>();
            assert_eq!(kind(&args), Some(ErrorKind::ArgumentConflict), "{args:?}");
        }
        let pull = ["axiom", "database", "pull", "schema.acore"];
        assert!(!is_local_command(&Cli::try_parse_from(pull.iter().chain(&hosted)).unwrap().command));
        assert_eq!(kind(&pull), Some(ErrorKind::MissingRequiredArgument));
        assert!(Cli::try_parse_from(["axiom", "project", "signers", "list", "--project", "acme"]).is_ok());
        assert!(Cli::try_parse_from(["axiom", "project", "signers", "add", "--project", "acme", "--label", "ci", "--schema", "schema.acore"]).is_ok());
        assert!(Cli::try_parse_from(["axiom", "project", "signers", "revoke", "--project", "acme"]).is_err());
    }

    #[test]
    fn database_controlled_execution_requires_a_bundle_and_explicit_binding() {
        for action in ["register", "status", "verify", "reconcile"] {
            assert!(Cli::try_parse_from([
                "axiom",
                "database",
                "target",
                action,
                "private-release",
                "--deployment",
                "target.json"
            ])
            .is_ok());
            assert!(Cli::try_parse_from([
                "axiom",
                "database",
                "target",
                action,
                "private-release"
            ])
            .is_err());
        }
        assert!(Cli::try_parse_from([
            "axiom",
            "database",
            "apply",
            "private-release",
            "--deployment",
            "target.json"
        ])
        .is_ok());
        assert!(Cli::try_parse_from(["axiom", "database", "apply", "private-release"]).is_err());
        // placement/v1 10.3: `axiom db convert draft|plan|submit`.
        let convert = Cli::try_parse_from(["axiom", "db", "convert", "plan", "pg/schema.acore", "--project", "p", "--environment", "development", "--encoding", "users.created=unix_ms", "--assume-utc", "logs.at", "--acknowledge-semantics"]).unwrap();
        assert!(matches!(*convert.command, Commands::Database { action: DatabaseAction::Convert { .. } }));
        assert!(Cli::try_parse_from(["axiom", "db", "convert", "draft", "--project", "p", "--environment", "development", "--stream", "app.data", "--out", "pg"]).is_ok());
        assert!(Cli::try_parse_from(["axiom", "database", "convert", "submit", "--project", "p", "--wait"]).is_ok());
        assert!(Cli::try_parse_from(["axiom", "db", "convert", "draft", "--project", "p", "--environment", "development"]).is_err());
        assert!(Cli::try_parse_from([
            "axiom",
            "database",
            "release",
            "sign",
            "private-release",
            "--key-file",
            "signing-key.json",
            "--allow-data-dependent"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "axiom",
            "database",
            "release",
            "verify",
            "private-release",
            "--trusted-key",
            "public-key"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "axiom",
            "database",
            "history",
            "import",
            "private-release",
            "--source",
            "schema.acore"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "axiom",
            "database",
            "history",
            "import-atlas",
            "private-release",
            "--directory",
            "atlas-history",
            "--deployment",
            "target.json",
            "--revision-schema",
            "public",
            "--legacy-stopped"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "axiom",
            "database",
            "history",
            "import-atlas",
            "private-release",
            "--directory",
            "atlas-history",
            "--deployment",
            "target.json",
            "--revision-schema",
            "public"
        ])
        .is_err());
        assert!(
            Cli::try_parse_from(["axiom", "database", "apply", "--sql", "injected.sql"]).is_err()
        );
    }

    #[test]
    fn database_authoring_and_observation_are_local_without_apply() {
        for args in [
            vec!["axiom", "database", "check", "schema.acore"],
            vec!["axiom", "database", "build", "schema.acore"],
            vec!["axiom", "database", "inspect", "schema.axiom"],
            vec!["axiom", "database", "diff", "before.axiom", "after.axiom"],
            vec!["axiom", "database", "fmt", "schema.acore", "--write"],
            vec!["axiom", "database", "catalog"],
            vec!["axiom", "database", "binding-check", "deployment.json"],
            vec![
                "axiom",
                "database",
                "inspect-live",
                "--deployment",
                "deployment.json",
            ],
            vec![
                "axiom",
                "database",
                "import-sql",
                "schema.sql",
                "--namespace",
                "example.storage",
                "--database",
                "storage",
                "--schema",
                "app",
            ],
            vec![
                "axiom",
                "database",
                "import-hcl",
                "schema.hcl",
                "--namespace",
                "example.storage",
                "--database",
                "storage",
                "--schema",
                "app",
            ],
            vec![
                "axiom",
                "database",
                "adopt",
                "--deployment",
                "deployment.json",
            ],
            vec![
                "axiom",
                "database",
                "verify-isolation",
                "--deployment",
                "deployment.json",
                "--source",
                "schema.acore",
            ],
            vec!["axiom", "database", "graph", "observation.json"],
            vec![
                "axiom",
                "database",
                "plan",
                "schema.acore",
                "--deployment",
                "target.json",
                "--dev-profile",
                "dev.json",
                "--baseline",
                "empty",
            ],
            vec![
                "axiom",
                "database",
                "history",
                "export",
                "schema.acore",
                "--out",
                "private-bundle",
            ],
            vec!["axiom", "database", "history", "verify", "private-bundle"],
            vec![
                "axiom",
                "database",
                "explain",
                "observation.json",
                "catalog-object",
            ],
        ] {
            let cli = Cli::try_parse_from(&args).unwrap();
            assert!(is_local_command(&cli.command), "{args:?}");
        }
        for action in ["connect", "sql", "deploy"] {
            assert!(Cli::try_parse_from(["axiom", "database", action]).is_err());
        }
        assert!(Cli::try_parse_from(["axiom", "database", "inspect-live"]).is_err());
    }

    #[test]
    fn frontend_package_commands_are_local_compiler_work() {
        for args in [
            vec![
                "axiom",
                "packages",
                "build",
                "package.json",
                "--out",
                "package.axiom",
            ],
            vec!["axiom", "packages", "resolve"],
            vec!["axiom", "packages", "verify"],
            vec!["axiom", "packages", "inspect", "widgets"],
            vec!["axiom", "packages", "diff", "before.axiom", "after.axiom"],
            vec!["axiom", "packages", "check-source", "main.acore"],
            vec!["axiom", "packages", "run", "main.acore", "--once"],
        ] {
            let cli = Cli::try_parse_from(&args).unwrap();
            assert!(is_local_command(&cli.command), "{args:?}");
        }
    }

    #[test]
    fn backend_local_commands_do_not_require_cloud_registration() {
        for args in [
            vec!["axiom", "eval", "contract.acore"],
            vec!["axiom", "check"],
            vec!["axiom", "domain", "validate"],
            vec!["axiom", "security", "check"],
            vec!["axiom", "lsp"],
            vec!["axiom", "contract", "resolve"],
            vec!["axiom", "contract", "verify"],
            vec!["axiom", "explain", "contract.acore"],
            vec!["axiom", "explain", "--schema"],
            vec!["axiom", "migrate", "old.acore", "--output", "new.acore"],
            vec!["axiom", "init", "main.py:app", "--module", "axiom-fastapi"],
            vec!["axiom", "onboard", "--role", "backend", "--apply"],
            vec!["axiom", "build"],
            vec!["axiom", "diff", "contract.acore"],
            vec!["axiom", "test"],
            vec!["axiom", "serve", "contract.acore"],
            vec!["axiom", "serve"],
            vec!["axiom", "mock"],
            vec!["axiom", "mock", "contract.acore", "--profile", "contract"],
            vec![
                "axiom",
                "serve",
                "contract.acore",
                "--mock",
                "--fixtures",
                "mock.json",
            ],
            vec!["axiom", "watch", "--build"],
            vec!["axiom", "run", "contract.acore"],
            vec![
                "axiom",
                "server",
                "plan",
                "axiom.axiom",
                "--output",
                "axiom.server.json",
            ],
            vec![
                "axiom",
                "server",
                "inspect",
                "axiom.axiom",
                "axiom.server.json",
            ],
        ] {
            let cli = Cli::try_parse_from(&args).unwrap();
            assert!(is_local_command(&cli.command), "{args:?}");
        }
        for args in [
            vec!["axiom", "build", "--release"],
            vec!["axiom", "release"],
            vec!["axiom", "deploy", "mock-server"],
            vec!["axiom", "mock", "--cloud"],
            vec!["axiom", "watch"],
            vec!["axiom", "pull"],
            vec![
                "axiom",
                "onboard",
                "--role",
                "frontend",
                "--contract",
                "org/project",
            ],
        ] {
            let cli = Cli::try_parse_from(&args).unwrap();
            assert!(!is_local_command(&cli.command), "{args:?}");
        }
    }

    #[test]
    fn backend_variant_and_baseline_flags_are_available() {
        for command in ["check", "explain", "build", "test", "serve", "diff"] {
            assert!(Cli::try_parse_from([
                "axiom",
                command,
                "contract.acore",
                "--variant",
                "mobile"
            ])
            .is_ok());
        }
        assert!(Cli::try_parse_from([
            "axiom",
            "build",
            "--compatibility-baseline",
            "released.axiom"
        ])
        .is_ok());
        assert!(Cli::try_parse_from(["axiom", "serve", "--variant", "mobile"]).is_ok());
        assert!(Cli::try_parse_from(["axiom", "explain"]).is_err());
        assert!(Cli::try_parse_from(["axiom", "explain", "contract.acore", "--schema"]).is_err());
    }

    #[test]
    fn run_does_not_launch_unless_requested() {
        let default =
            Cli::try_parse_from(["axiom", "run", "main.acore", "--target", "web"]).unwrap();
        assert!(matches!(
            *default.command,
            Commands::Run { launch: false, .. }
        ));
        let explicit =
            Cli::try_parse_from(["axiom", "run", "main.acore", "--target", "web", "--launch"])
                .unwrap();
        assert!(matches!(
            *explicit.command,
            Commands::Run { launch: true, .. }
        ));
        assert!(Cli::try_parse_from(["axiom", "run", "main.acore", "--once", "--launch"]).is_err());
    }
}

#[cfg(test)]
mod development_scenario_commands {
    use super::*;
    #[test]
    fn development_scenarios_are_offline_and_require_explicit_artifacts() {
        for args in [
            vec![
                "axiom",
                "scenario",
                "catalog",
                "axiom.axiom",
                "--plan",
                "axiom.server.json",
            ],
            vec![
                "axiom",
                "scenario",
                "check",
                "axiom.axiom",
                "--plan",
                "axiom.server.json",
                "--scenario",
                "test.scenario.json",
            ],
            vec![
                "axiom",
                "scenario",
                "run",
                "axiom.axiom",
                "--plan",
                "axiom.server.json",
                "--deployment",
                "deployment.json",
                "--scenario",
                "test.scenario.json",
            ],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(is_local_command(&cli.command));
        }
        assert!(Cli::try_parse_from([
            "axiom",
            "scenario",
            "run",
            "axiom.axiom",
            "--plan",
            "axiom.server.json",
            "--scenario",
            "test.scenario.json"
        ])
        .is_err());
    }

    #[test]
    fn infra_commands_are_local_compiler_work() {
        for args in [
            vec!["axiom", "infra", "check"],
            vec!["axiom", "infra", "check", "--json", "--project", "infra"],
            vec!["axiom", "infra", "build", "--out-dir", "out"],
            vec!["axiom", "infra", "fmt", "--write"],
            vec!["axiom", "infra", "fmt", "--check", "main.acore"],
            vec!["axiom", "infra", "inspect", "infra.plan.json"],
            vec!["axiom", "infra", "graph", "--format", "dot"],
        ] {
            let cli = Cli::try_parse_from(&args).unwrap();
            assert!(is_local_command(&cli.command), "{args:?}");
        }
        assert!(Cli::try_parse_from(["axiom", "infra", "fmt", "--write", "--check"]).is_err());
        assert!(Cli::try_parse_from(["axiom", "infra", "no-such-subcommand"]).is_err());
    }
}
