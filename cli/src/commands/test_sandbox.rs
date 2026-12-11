//! `axiom test --sandbox`: the `testConfig` suites of a backend that imports
//! infrastructure, run against an isolated sandbox started for this run and
//! removed after it (IF5 design contract DC5-11 to DC5-14, section 2.4).
//!
//! Each run gets a run directory,
//! `<infra>/.axiom/infrastructure/.sandbox/.test/<run id>/` (beside the
//! sandboxes of the environments), holding:
//! - `run.json`: the owner (this CLI's pid and start time) and the backend
//!   child, so the next run can sweep a run that was killed;
//! - `run.lock`: held for the whole run, so a sweep never touches a live run;
//! - `work/`: a private copy of the backend, the infrastructure project and
//!   the projects their manifests name, without any `.axiom/` folder. Every
//!   path the CLI derives from a project root (the sandbox state folder, the
//!   infrastructure state store, link folders, local database servers, the
//!   backend's contracts and development key) therefore lands in the run
//!   directory. Two runs share no port, folder, state file or database.
//!
//! The AWS emulator runs in test mode (memory storage, a fresh loopback port,
//! stopped with this process). The plan is applied and the apply loads the
//! declared seeds (`infra_seed`; each run starts with no `seeded.json`, so
//! every seed loads), and the backend starts as a child process (`axiom run`) on a free port;
//! the suites run with their base URL pointed at it. A drop guard stops the
//! backend, the engine and any local database server and deletes the run
//! directory on every path: success, a failing test, a preparation error, a
//! panic, and Ctrl-C. A `kill -9` leaves the run for the next run's sweep.
//!
//! Exit codes (DC5-12): 0 all passed, 1 a test failed, 2 the sandbox could
//! not be prepared, 130 interrupted.
use super::infra_engine::{self as eng, AllowFlags, Fail, Project};
use super::infra_link;
use super::infra_sandbox as sbx;
use axiom_test_runner::models::TestConfig;
use axiom_test_runner::runner::{Runner, TestRunResult};
use infra_model::enums::ProviderKind;
use infra_sandbox::config::{EngineConfig, Mode as SandboxMode, SandboxPaths};
use infra_sandbox::engine::SandboxEngine;
use infra_sandbox::events::EventActor;
use infra_sandbox::process::{self, ProcessStart};
use infra_sandbox::supervisor::Supervisor;
use infra_sandbox::Progress;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// `--isolate`: how much the suites of one run share.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Isolate {
    /// One sandbox for the whole run.
    #[default]
    Run,
    /// The sandbox is reset (data wiped, plan applied, seeds loaded) before
    /// every suite after the first.
    Suite,
}

/// The `--sandbox` options of `axiom test`.
#[derive(Clone, Debug, Default)]
pub struct SandboxTestArgs {
    /// `--env`: the emulated environment (default: the single emulated one).
    pub environment: Option<String>,
    pub isolate: Isolate,
}

/// Exit codes of `axiom test` (DC5-12).
pub mod exit {
    pub const PASSED: i32 = 0;
    pub const FAILED: i32 = 1;
    pub const NOT_PREPARED: i32 = 2;
    pub const INTERRUPTED: i32 = 130;
}

/// Run folders, under the infrastructure project, beside the environments'
/// sandboxes (`infra_sandbox::SANDBOX_DIR`).
const TEST_RUNS_DIR: &str = ".axiom/infrastructure/.sandbox/.test";
const RUN_RECORD: &str = "run.json";
const RUN_RECORD_FORMAT: &str = "axiom-test-run/v1";
const RUN_LOCK: &str = "run.lock";
const WORK_DIR: &str = "work";
const BACKEND_LOG: &str = "backend.log";
/// Folders never copied into a run: build output and per-project state.
const SKIPPED_DIRS: &[&str] = &[".axiom", ".git", "node_modules", "target"];
/// A copy larger than this is refused: the projects are not what a test
/// run should duplicate (a build folder that is not skipped, a data dump).
const COPY_MAX_FILES: usize = 20_000;
const COPY_MAX_BYTES: u64 = 512 * 1024 * 1024;
/// The backend child compiles the backend and migrates its database first.
const BACKEND_START_BUDGET: Duration = Duration::from_secs(180);
/// Grace for the backend child after SIGTERM before SIGKILL.
const BACKEND_STOP_GRACE: Duration = Duration::from_secs(5);
/// The authentication header of development backends.
const API_KEY_HEADER: &str = "apikey";

/// Progress lines to stderr, prefixed so they read apart from test output.
struct Say;

impl Progress for Say {
    fn update(&self, message: &str) {
        eprintln!("sandbox: {message}");
    }
}

/// Progress that is dropped (teardown reports its own summary).
struct Quiet;

impl Progress for Quiet {
    fn update(&self, _: &str) {}
}

/// A failure that ends the run before or between suites: exit 2.
fn not_prepared(fail: &Fail) -> i32 {
    eprintln!("axiom test: {}: {}", fail.code, fail.message);
    eprintln!("axiom test: the sandbox could not be prepared; no test ran against it");
    exit::NOT_PREPARED
}

fn cli_fail(e: anyhow::Error) -> Fail {
    Fail::cli(e)
}

// ---------------------------------------------------------------------------
// Entry

/// Run the `testConfig` suites of `source` against a sandbox of the
/// infrastructure it imports. Returns the exit code; never exits the process, so the drop
/// guard always runs.
pub async fn run(source: &Path, tag: Option<&str>, variant: Option<&str>, args: SandboxTestArgs) -> i32 {
    let start = Instant::now();
    let setup = match Setup::resolve(source, &args) {
        Ok(s) => s,
        Err(fail) => return not_prepared(&fail),
    };
    let swept = sweep(&setup.infra_root).await;
    if !swept.is_empty() {
        Say.update(&format!("removed {} test run(s) left by a run that did not finish", swept.len()));
    }
    let mut guard = match TestRun::create(&setup.infra_root, &setup.environment) {
        Ok(g) => g,
        Err(fail) => return not_prepared(&fail),
    };
    let code = {
        let body = guard.drive(&setup, tag, variant, args.isolate);
        tokio::pin!(body);
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        let terminated = async {
            match term.as_mut() {
                Some(t) => {
                    t.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            code = &mut body => code,
            _ = tokio::signal::ctrl_c() => {
                eprintln!("\naxiom test: interrupted; removing the sandbox");
                exit::INTERRUPTED
            }
            _ = terminated => {
                eprintln!("axiom test: terminated; removing the sandbox");
                exit::INTERRUPTED
            }
        }
    };
    drop(guard);
    eprintln!("sandbox: run finished in {:.1}s", start.elapsed().as_secs_f64());
    code
}

/// What is known before anything is written: the backend, its
/// infrastructure project and the environment, all checked.
struct Setup {
    source: PathBuf,
    backend_root: PathBuf,
    infra_root: PathBuf,
    environment: String,
}

impl Setup {
    fn resolve(source: &Path, args: &SandboxTestArgs) -> Result<Self, Fail> {
        let source = source.canonicalize().map_err(|e| Fail::new("AXINFRA_CLI", format!("{}: {e}", source.display())))?;
        let backend_root = infra_link::owning_root(&source)
            .ok_or_else(|| Fail::new("AIN303", format!("no AxiomDeps.toml at or above {}", source.display())))?;
        let import = infra_link::backend_import(&backend_root).map_err(cli_fail)?.ok_or_else(|| {
            Fail::new(
                "AXINFRA_TEST_NO_INFRASTRUCTURE",
                format!("{} imports no infrastructure; `--sandbox` tests a backend that does. Run `axiom test` without it", backend_root.display()),
            )
        })?;
        let project = Project::load(&import.infra_root)?;
        let environment = project.environment(args.environment.as_deref())?;
        // A live environment is refused with the permanent AIN231 (DC8-1),
        // before any credential is read.
        project.emulated(&environment)?;
        let plan = project.plan();
        // Classes before any engine: needsDocker or unsupported → exit 2.
        sbx::check_classes(&sbx::planned_resources(plan)?)?;
        let remote_gcp = plan.providers.iter().any(|p| {
            p.kind == ProviderKind::Gcp
                && plan.resources.iter().any(|r| r.provider == p.id)
                && !super::infra_local::provider_is_local_only(plan, &p.id)
        });
        if remote_gcp {
            return Err(Fail::new(
                "AXINFRA_ENGINE_PLATFORM",
                format!("`{environment}` uses Google Cloud; a sandbox test run starts AWS and local resources only, and the managed GCP sandbox engine is not available yet"),
            ));
        }
        Ok(Self { source, backend_root, infra_root: project.root().to_path_buf(), environment })
    }
}

// ---------------------------------------------------------------------------
// Run record and sweep

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunRecord {
    format: String,
    run_id: String,
    environment: String,
    owner: Pid,
    /// The infrastructure project's copy, once made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work_infra: Option<PathBuf>,
    /// The backend child, while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backend: Option<Pid>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pid {
    pid: i32,
    process_start: Option<ProcessStart>,
}

impl Pid {
    fn of(pid: i32) -> Self {
        Self { pid, process_start: process::start_time(pid) }
    }

    /// The same process is still running (pid reuse is told apart by start time).
    fn alive(&self) -> bool {
        process::alive(self.pid) && self.process_start.is_some() && process::start_time(self.pid) == self.process_start
    }
}

/// Stop and remove test runs whose owner is gone (part 70 §3.9): the
/// backend child, the engine, local database servers, then the folder.
/// A run whose lock is held is alive and left alone.
async fn sweep(infra_root: &Path) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    let Ok(entries) = std::fs::read_dir(infra_root.join(TEST_RUNS_DIR)) else { return removed };
    for entry in entries.flatten() {
        let dir = entry.path();
        if entry.file_type().map(|t| t.is_symlink() || !t.is_dir()).unwrap_or(true) {
            continue;
        }
        let Ok(record) = read_record(&dir) else { continue };
        if record.owner.alive() {
            continue;
        }
        let Ok(lock) = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(RUN_LOCK)) else { continue };
        if lock.try_lock().is_err() {
            continue;
        }
        if let Some(b) = record.backend.as_ref().filter(|b| b.alive()) {
            process::terminate_group(b.pid, b.pid, BACKEND_STOP_GRACE);
        }
        if let Some(work) = &record.work_infra {
            if work.starts_with(&dir) {
                stop_sandbox(work, &record.environment).await;
            }
        }
        drop(lock);
        if std::fs::remove_dir_all(&dir).is_ok() {
            removed.push(dir);
        }
    }
    removed
}

fn read_record(dir: &Path) -> Result<RunRecord, Fail> {
    let r: RunRecord = infra_sandbox::util::read_json(&dir.join(RUN_RECORD))?;
    if r.format != RUN_RECORD_FORMAT {
        return Err(Fail::new("AXINFRA_SANDBOX_IO", format!("{}: unknown format {}", dir.display(), r.format)));
    }
    Ok(r)
}

/// Stop the engine and the local database servers of a run's copy. Best
/// effort: returns what is still running afterwards.
async fn stop_sandbox(work_infra: &Path, env: &str) -> Vec<String> {
    let mut left = Vec::new();
    let sup = test_supervisor(work_infra, env);
    let pids: Vec<i32> = sup.read_state().ok().flatten().map(|s| s.engines.iter().filter_map(|r| r.pid).collect()).unwrap_or_default();
    if let Err(e) = sup.destroy(&Quiet) {
        left.push(format!("engine: {}", e.message));
    }
    left.extend(pids.into_iter().filter(|p| process::alive(*p)).map(|p| format!("engine process {p}")));
    let env_key = infra_model::identity::environment_key(env, None);
    if let Err(e) = super::infra_local::stop_environment(work_infra, &env_key).await {
        left.push(format!("local database server: {e}"));
    }
    left
}

/// The supervisor of a run's engine: the copy's sandbox folder, test mode.
fn test_supervisor(work_infra: &Path, env: &str) -> Supervisor {
    Supervisor::new(sbx::sandbox_paths(work_infra, env), work_infra, env, SandboxMode::Test, eng::CLI_VERSION)
}

// ---------------------------------------------------------------------------
// The run and its drop guard

/// One test run. Dropping it tears everything down.
struct TestRun {
    run_id: String,
    dir: PathBuf,
    environment: String,
    record: RunRecord,
    lock: Option<std::fs::File>,
    work_infra: Option<PathBuf>,
    backend: Option<i32>,
    /// The engine's endpoint once it is up.
    endpoint: Option<(infra_sandbox::engine::Endpoint, String)>,
}

impl TestRun {
    fn create(infra_root: &Path, environment: &str) -> Result<Self, Fail> {
        let run_id = infra_sandbox::util::random_hex(6);
        let dir = SandboxPaths::new(infra_root.join(TEST_RUNS_DIR).join(&run_id)).root;
        std::fs::create_dir_all(&dir).map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", format!("create {}: {e}", dir.display())))?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(RUN_LOCK))
            .map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", format!("create {}: {e}", dir.join(RUN_LOCK).display())))?;
        lock.lock().map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", format!("lock {}: {e}", dir.join(RUN_LOCK).display())))?;
        let record = RunRecord {
            format: RUN_RECORD_FORMAT.into(),
            run_id: run_id.clone(),
            environment: environment.to_owned(),
            owner: Pid::of(std::process::id() as i32),
            work_infra: None,
            backend: None,
        };
        let mut run = Self { run_id, dir, environment: environment.to_owned(), record, lock: Some(lock), work_infra: None, backend: None, endpoint: None };
        run.save()?;
        Say.update(&format!("test run {} in {}", run.run_id, run.dir.display()));
        Ok(run)
    }

    fn save(&mut self) -> Result<(), Fail> {
        self.record.work_infra = self.work_infra.clone();
        self.record.backend = self.backend.map(Pid::of);
        Ok(infra_sandbox::util::write_json(&self.dir.join(RUN_RECORD), &self.record, 0o600)?)
    }

    /// Prepare, run the suites, report. The exit code.
    async fn drive(&mut self, setup: &Setup, tag: Option<&str>, variant: Option<&str>, isolate: Isolate) -> i32 {
        let copy = match self.copy(setup, variant) {
            Ok(c) => c,
            Err(fail) => return not_prepared(&fail),
        };
        let (endpoints, mut config) = match super::test::load_test_configuration(&copy.source, variant) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("axiom test: {e:#}");
                return exit::FAILED;
            }
        };
        if !super::test::select_tag(&mut config, tag) {
            return exit::PASSED;
        }
        // DC5-13: a suite aimed at a remote host is refused before the sandbox starts.
        if let Err(e) = Runner::validate_for_sandbox(&config) {
            return not_prepared(&Fail::new("AXINFRA_TEST_REMOTE_SUITE", e.to_string()));
        }
        let prepared = match self.prepare(copy).await {
            Ok(p) => p,
            Err(fail) => return not_prepared(&fail),
        };
        let started = Instant::now();
        let result = match isolate {
            Isolate::Run => {
                let mut runner = Runner::new(endpoints).with_base_url(Some(prepared.base_url.clone()));
                match runner.run(with_api_key(config, prepared.api_key.as_deref())).await {
                    Ok(r) => r,
                    Err(e) => return not_prepared(&cli_fail(e)),
                }
            }
            Isolate::Suite => {
                let mut total = TestRunResult { suites: Vec::new(), total_passed: 0, total_failed: 0 };
                let mut prepared = prepared;
                for (i, suite) in config.suites.iter().enumerate() {
                    if i > 0 {
                        let t = Instant::now();
                        prepared = match self.reset(&prepared).await {
                            Ok(p) => p,
                            Err(fail) => return not_prepared(&fail),
                        };
                        Say.update(&format!("sandbox reset and backend restarted before suite `{}` in {} ms", suite.name, t.elapsed().as_millis()));
                    }
                    let one = TestConfig { suites: vec![suite.clone()], defaults: config.defaults.clone() };
                    let mut runner = Runner::new(endpoints.clone()).with_base_url(Some(prepared.base_url.clone()));
                    let r = match runner.run(with_api_key(one, prepared.api_key.as_deref())).await {
                        Ok(r) => r,
                        Err(e) => return not_prepared(&cli_fail(e)),
                    };
                    total.total_passed += r.total_passed;
                    total.total_failed += r.total_failed;
                    total.suites.extend(r.suites);
                }
                total
            }
        };
        super::test::print_results(&result, started.elapsed());
        if result.total_failed > 0 {
            exit::FAILED
        } else {
            exit::PASSED
        }
    }

    /// The private copy of the projects, with the infrastructure package
    /// built and the backend's package lock written (as `axiom run` does),
    /// so the backend source evaluates there.
    fn copy(&mut self, setup: &Setup, variant: Option<&str>) -> Result<Backend, Fail> {
        let work = self.dir.join(WORK_DIR);
        let copy = copy_projects(&setup.backend_root, &setup.infra_root, &work)?;
        let rebase = |p: &Path| -> Result<PathBuf, Fail> {
            p.strip_prefix(&copy.base)
                .map(|rel| work.join(rel))
                .map_err(|_| Fail::new("AXINFRA_CLI", format!("{} is outside the copied projects", p.display())))
        };
        let work_infra = rebase(&setup.infra_root)?;
        let work_backend = rebase(&setup.backend_root)?;
        let work_source = rebase(&setup.source)?;
        self.work_infra = Some(work_infra.clone());
        self.save()?;
        Say.update(&format!("copied {} file(s) of {} project folder(s)", copy.files, copy.roots));
        let import = infra_link::backend_import(&work_backend)
            .map_err(cli_fail)?
            .ok_or_else(|| Fail::new("AXINFRA_CLI", format!("the copy of {} imports no infrastructure", setup.backend_root.display())))?;
        infra_link::DevSession::prepare(import, Some(&self.environment)).map_err(cli_fail)?;
        Ok(Backend { root: work_backend, source: work_source, environment: self.environment.clone(), variant: variant.map(str::to_owned) })
    }

    /// Steps 4 to 6 of section 2.4: engine, apply, seeds, backend.
    async fn prepare(&mut self, backend: Backend) -> Result<Prepared, Fail> {
        sbx::set_actor(EventActor::Test);
        let work_infra = self.work_infra.clone().ok_or_else(|| Fail::new("AXINFRA_CLI", "the run has no project copy"))?;
        let project = Project::load(&work_infra)?;
        if needs_engine(&project) {
            self.engine_up(&project).await?;
        }
        self.apply(&project).await?;
        self.start_backend(&backend).await
    }

    async fn engine_up(&mut self, project: &Project) -> Result<(), Fail> {
        let env = &self.environment;
        let penv = project.emulated(env)?;
        let engine = sbx::aws_engine()?;
        let installed = engine.ensure_installed(&sbx::installer()?, &Say).await?;
        let sup = test_supervisor(project.root(), env);
        let secrets = sup.load_or_create_credentials()?.secrets();
        let config = EngineConfig { secrets, ..EngineConfig::test(&sup.paths.root, 0, Some(&sbx::aws_region(project.plan(), penv))) };
        let outcome = sup.up(&engine, &installed, config, &Say).await?;
        // DC8-20: the copy has no state yet, so every declared workload's
        // user allows nothing until `apply` refreshes the keys.
        sup.bootstrap(&engine, &outcome.endpoint, &outcome.record.region, sbx::workload_policies(project, env)?).await?;
        Say.update(&format!(
            "AWS emulator {} on port {} (memory storage, ready in {} ms)",
            outcome.record.version,
            outcome.record.port,
            outcome.startup.as_millis()
        ));
        self.endpoint = Some((outcome.endpoint, outcome.record.region.clone()));
        Ok(())
    }

    async fn apply(&mut self, project: &Project) -> Result<(), Fail> {
        // The apply also loads the declared seeds of the resources it
        // created (`infra_seed`, DC5-16); a seed that fails fails the apply.
        let done = eng::cmd_apply(project, &self.environment, None, &AllowFlags::default(), false).await?;
        // DC8-20: each workload's user with its derived policy; the backend
        // child (`axiom run`) runs with its workload's key.
        if self.endpoint.is_some() {
            sbx::refresh_workload_keys(project, &self.environment).await?;
        }
        let applied = done.json["results"].as_array().map(|r| r.iter().filter(|x| x["outcome"] == "applied").count()).unwrap_or(0);
        Say.update(&format!("plan applied ({applied} resource change(s))"));
        let seeded: Vec<&str> = done.json["seeds"]["loaded"].as_array().map(|l| l.iter().filter_map(|x| x["resource"].as_str()).collect()).unwrap_or_default();
        if !seeded.is_empty() {
            Say.update(&format!("seeds loaded: {}", seeded.join(", ")));
        }
        Ok(())
    }

    async fn start_backend(&mut self, backend: &Backend) -> Result<Prepared, Fail> {
        use std::os::unix::process::CommandExt;
        let port = process::free_port().map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", format!("choose a port: {e}")))?;
        let log_path = self.dir.join(BACKEND_LOG);
        let log = std::fs::File::create(&log_path).map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", format!("create {}: {e}", log_path.display())))?;
        let err_log = log.try_clone().map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", e.to_string()))?;
        let exe = std::env::current_exe().map_err(|e| Fail::new("AXINFRA_CLI", e.to_string()))?;
        let mut command = std::process::Command::new(exe);
        command.arg("run").arg(&backend.source).args(["--env", &backend.environment, "--host", "127.0.0.1", "--port", &port.to_string()]);
        if let Some(v) = &backend.variant {
            command.args(["--variant", v]);
        }
        // The sandbox is up and applied: the child only links and serves.
        let child = command
            .current_dir(&backend.root)
            .env(super::infra_watch::WATCH_CHILD_ENV, "1")
            .stdin(std::process::Stdio::null())
            .stdout(log)
            .stderr(err_log)
            .process_group(0)
            .spawn()
            .map_err(|e| Fail::new("AXINFRA_TEST_BACKEND", format!("start the backend: {e}")))?;
        let pid = process::register(child, true);
        self.backend = Some(pid);
        self.save()?;
        let t = Instant::now();
        loop {
            if let Some(code) = process::try_reap(pid) {
                self.backend = None;
                return Err(Fail::new("AXINFRA_TEST_BACKEND", format!("the backend exited with code {code} before it served{}", log_tail(&log_path))));
            }
            if std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(200)).is_ok() {
                break;
            }
            if t.elapsed() > BACKEND_START_BUDGET {
                return Err(Fail::new(
                    "AXINFRA_TEST_BACKEND",
                    format!("the backend did not listen on port {port} within {} s{}", BACKEND_START_BUDGET.as_secs(), log_tail(&log_path)),
                ));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Say.update(&format!("backend on http://127.0.0.1:{port} (started in {} ms)", t.elapsed().as_millis()));
        let api_key = std::fs::read_to_string(backend.root.join(".axiom/database/development.key")).ok().map(|k| k.trim().to_owned()).filter(|k| !k.is_empty());
        Ok(Prepared { base_url: format!("http://127.0.0.1:{port}"), api_key, backend: backend.clone() })
    }

    fn stop_backend(&mut self) {
        if let Some(pid) = self.backend.take() {
            process::terminate_group(pid, pid, BACKEND_STOP_GRACE);
            let _ = process::try_reap(pid);
            process::forget(pid);
            let _ = self.save();
        }
    }

    /// `--isolate suite` between suites: stop the backend, wipe the engine
    /// (`reset`, D-SB-26), mint keys again, remove the state, outputs and
    /// local database servers of the copy, apply, seed, start the backend.
    async fn reset(&mut self, prepared: &Prepared) -> Result<Prepared, Fail> {
        self.stop_backend();
        let wiped = Instant::now();
        let work_infra = self.work_infra.clone().ok_or_else(|| Fail::new("AXINFRA_CLI", "the run has no project copy"))?;
        let env = self.environment.clone();
        if let Some((endpoint, region)) = self.endpoint.clone() {
            let engine = sbx::aws_engine()?;
            let sup = test_supervisor(&work_infra, &env);
            engine.reset(&endpoint).await?;
            let mut creds = sup.load_or_create_credentials()?;
            creds.deployer = None;
            creds.workloads.clear();
            infra_sandbox::util::write_json(&sup.paths.credentials(), &creds, 0o600)?;
            // The state is removed below; `apply` mints the workload users again.
            sup.bootstrap(&engine, &endpoint, &region, BTreeMap::new()).await?;
        }
        let env_key = infra_model::identity::environment_key(&env, None);
        super::infra_local::stop_environment(&work_infra, &env_key)
            .await
            .map_err(|e| Fail::new("AXINFRA_SANDBOX_IDENTITY", format!("a local database server did not stop: {e}")))?;
        // The data is gone: the apply below seeds everything again.
        super::infra_seed::forget(&work_infra, &env);
        for dir in [
            work_infra.join(".axiom/infrastructure/state"),
            work_infra.join(".axiom/infrastructure/local-engine"),
            infra_link::environment_dir(&work_infra, &env, None),
        ] {
            remove_if_present(&dir)?;
        }
        let project = Project::load(&work_infra)?;
        self.apply(&project).await?;
        Say.update(&format!("sandbox reset: engine wiped, plan applied again in {} ms", wiped.elapsed().as_millis()));
        let backend = prepared.backend.clone();
        self.start_backend(&backend).await
    }

    /// Step 8: stop the backend, the engine and local database servers,
    /// delete the run folder, and say what (if anything) is left.
    fn teardown(&mut self) {
        self.stop_backend();
        let mut left = Vec::new();
        if let Some(work) = self.work_infra.take() {
            let env = self.environment.clone();
            left = std::thread::scope(|s| {
                s.spawn(|| match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt.block_on(stop_sandbox(&work, &env)),
                    Err(e) => vec![format!("teardown runtime: {e}")],
                })
                .join()
                .unwrap_or_else(|_| vec!["teardown panicked".to_owned()])
            });
        }
        drop(self.lock.take());
        if let Err(e) = std::fs::remove_dir_all(&self.dir) {
            if e.kind() != std::io::ErrorKind::NotFound {
                left.push(format!("run folder {}: {e}", self.dir.display()));
            }
        }
        // Folders this run created above its own (`.test` up to `.axiom`) go
        // when they are empty; `remove_dir` leaves any folder with content.
        for parent in self.dir.ancestors().skip(1).take(4) {
            if std::fs::remove_dir(parent).is_err() {
                break;
            }
        }
        if left.is_empty() {
            Say.update(&format!("test run {} removed (backend, engine and local servers stopped; run folder deleted)", self.run_id));
        } else {
            eprintln!("axiom test: warning: test run {} was not fully removed: {}", self.run_id, left.join("; "));
            eprintln!("axiom test: the next `axiom test --sandbox` in this project sweeps it");
        }
    }
}

impl Drop for TestRun {
    fn drop(&mut self) {
        self.teardown();
    }
}

/// What the suites run against.
struct Prepared {
    base_url: String,
    api_key: Option<String>,
    backend: Backend,
}

#[derive(Clone)]
struct Backend {
    root: PathBuf,
    source: PathBuf,
    environment: String,
    variant: Option<String>,
}

fn needs_engine(project: &Project) -> bool {
    let plan = project.plan();
    plan.providers.iter().any(|p| {
        matches!(p.kind, ProviderKind::Aws | ProviderKind::Gcp)
            && plan.resources.iter().any(|r| r.provider == p.id)
            && !super::infra_local::provider_is_local_only(plan, &p.id)
    })
}

fn remove_if_present(dir: &Path) -> Result<(), Fail> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Fail::new("AXINFRA_SANDBOX_IO", format!("remove {}: {e}", dir.display()))),
    }
}

/// The last lines of the backend log, without any line that names a key.
fn log_tail(path: &Path) -> String {
    let text = infra_sandbox::supervisor::tail_lines(path, 20);
    let lines: Vec<&str> = text.lines().filter(|l| !l.to_ascii_lowercase().contains("key")).collect();
    if lines.is_empty() {
        String::new()
    } else {
        format!(":\n{}", lines.join("\n"))
    }
}

/// The run's development key as the `apikey` header of every suite that
/// sets none (a suite or its defaults may name its own).
fn with_api_key(mut config: TestConfig, key: Option<&str>) -> TestConfig {
    let Some(key) = key else { return config };
    let named = |h: &HashMap<String, String>| h.keys().any(|k| k.eq_ignore_ascii_case(API_KEY_HEADER));
    if config.defaults.as_ref().is_some_and(|d| named(&d.headers)) {
        return config;
    }
    for suite in &mut config.suites {
        if !named(&suite.headers) {
            suite.headers.insert(API_KEY_HEADER.to_owned(), key.to_owned());
        }
    }
    config
}

// ---------------------------------------------------------------------------
// The private copy

struct Copied {
    /// The common folder of everything copied; `work/` mirrors it.
    base: PathBuf,
    roots: usize,
    files: usize,
}

/// Copy the backend, the infrastructure project and every project or
/// package artifact their manifests name into `work`, at the same places
/// relative to their common folder. `.axiom/` and build folders are left
/// out, so the copy starts with no state.
fn copy_projects(backend_root: &Path, infra_root: &Path, work: &Path) -> Result<Copied, Fail> {
    let mut roots: BTreeSet<PathBuf> = [backend_root.to_path_buf(), infra_root.to_path_buf()].into();
    let mut files: BTreeSet<PathBuf> = BTreeSet::new();
    for root in [backend_root, infra_root] {
        let (projects, artifacts) = manifest_paths(root)?;
        roots.extend(projects);
        files.extend(artifacts);
    }
    // Nested roots are copied with their parent.
    let outer: Vec<PathBuf> = roots.iter().filter(|r| !roots.iter().any(|o| o != *r && r.starts_with(o))).cloned().collect();
    files.retain(|f| !outer.iter().any(|r| f.starts_with(r)));
    let base = common_ancestor(outer.iter().chain(files.iter()).map(PathBuf::as_path))
        .ok_or_else(|| Fail::new("AXINFRA_CLI", "the projects share no common folder"))?;
    let mut budget = Budget::default();
    for root in &outer {
        let rel = root.strip_prefix(&base).expect("base is an ancestor");
        copy_tree(root, &work.join(rel), &mut budget)?;
    }
    for file in &files {
        let rel = file.strip_prefix(&base).expect("base is an ancestor");
        let to = work.join(rel);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent).map_err(|e| copy_err(parent, e))?;
        }
        budget.add(std::fs::copy(file, &to).map_err(|e| copy_err(file, e))?)?;
    }
    Ok(Copied { base, roots: outer.len(), files: budget.files })
}

/// `[projects.*].path` folders and `[packages.*].artifact` files of a
/// manifest that exist, made absolute.
fn manifest_paths(root: &Path) -> Result<(Vec<PathBuf>, Vec<PathBuf>), Fail> {
    let path = root.join("AxiomDeps.toml");
    let text = std::fs::read_to_string(&path).map_err(|e| copy_err(&path, e))?;
    let doc: toml::Table = toml::from_str(&text).map_err(|e| Fail::new("AXINFRA_CLI", format!("{}: {e}", path.display())))?;
    let resolve = |v: &toml::Value| v.as_str().map(|s| root.join(s)).and_then(|p| p.canonicalize().ok());
    let entries = |table: &str, key: &str| -> Vec<PathBuf> {
        doc.get(table)
            .and_then(toml::Value::as_table)
            .map(|t| t.values().filter_map(|e| e.get(key)).filter_map(resolve).collect())
            .unwrap_or_default()
    };
    let projects = entries("projects", "path").into_iter().filter(|p| p.join("AxiomDeps.toml").is_file()).collect();
    let artifacts = entries("packages", "artifact").into_iter().filter(|p| p.is_file()).collect();
    Ok((projects, artifacts))
}

fn common_ancestor<'a>(mut paths: impl Iterator<Item = &'a Path>) -> Option<PathBuf> {
    let first = paths.next()?;
    let mut base = if first.is_dir() { first.to_path_buf() } else { first.parent()?.to_path_buf() };
    for p in paths {
        while !p.starts_with(&base) {
            base = base.parent()?.to_path_buf();
        }
    }
    Some(base)
}

#[derive(Default)]
struct Budget {
    files: usize,
    bytes: u64,
}

impl Budget {
    fn add(&mut self, bytes: u64) -> Result<(), Fail> {
        self.files += 1;
        self.bytes += bytes;
        if self.files > COPY_MAX_FILES || self.bytes > COPY_MAX_BYTES {
            return Err(Fail::new(
                "AXINFRA_TEST_COPY_LIMIT",
                format!(
                    "a sandbox run copies the projects it tests, and they exceed {COPY_MAX_FILES} files or {} MiB; move build output or data out of the project folders",
                    COPY_MAX_BYTES / (1024 * 1024)
                ),
            ));
        }
        Ok(())
    }
}

fn copy_err(path: &Path, e: std::io::Error) -> Fail {
    Fail::new("AXINFRA_SANDBOX_IO", format!("copy {}: {e}", path.display()))
}

fn copy_tree(from: &Path, to: &Path, budget: &mut Budget) -> Result<(), Fail> {
    std::fs::create_dir_all(to).map_err(|e| copy_err(to, e))?;
    let entries = std::fs::read_dir(from).map_err(|e| copy_err(from, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| copy_err(from, e))?;
        let name = entry.file_name();
        let src = entry.path();
        let dst = to.join(&name);
        let kind = entry.file_type().map_err(|e| copy_err(&src, e))?;
        if kind.is_symlink() {
            let target = std::fs::read_link(&src).map_err(|e| copy_err(&src, e))?;
            std::os::unix::fs::symlink(&target, &dst).map_err(|e| copy_err(&src, e))?;
            budget.add(0)?;
        } else if kind.is_dir() {
            if SKIPPED_DIRS.iter().any(|s| name == *s) {
                continue;
            }
            copy_tree(&src, &dst, budget)?;
        } else if kind.is_file() {
            budget.add(std::fs::copy(&src, &dst).map_err(|e| copy_err(&src, e))?)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axiom_test_runner::models::TestSuite;

    fn suite(name: &str, headers: &[(&str, &str)]) -> TestSuite {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "headers": headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<HashMap<_, _>>(),
        }))
        .unwrap()
    }

    #[test]
    fn api_key_header_is_added_only_where_none_is_set() {
        let config = TestConfig { suites: vec![suite("a", &[]), suite("b", &[("ApiKey", "mine")])], defaults: None };
        let config = with_api_key(config, Some("k"));
        assert_eq!(config.suites[0].headers.get("apikey").map(String::as_str), Some("k"));
        assert_eq!(config.suites[1].headers.len(), 1);
        assert_eq!(config.suites[1].headers.get("ApiKey").map(String::as_str), Some("mine"));
        let unchanged = with_api_key(TestConfig { suites: vec![suite("c", &[])], defaults: None }, None);
        assert!(unchanged.suites[0].headers.is_empty());
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn copy_mirrors_the_projects_without_state() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().canonicalize().unwrap().join("shop");
        write(&top.join("backend/AxiomDeps.toml"), "type = \"backend\"\n[packages.infra]\nartifact = \"../infra/.axiom/contracts/infra.axiom\"\nkind = \"infrastructure\"\n[packages.c]\nartifact = \"../contracts/.axiom/contracts/c.axiom\"\n");
        write(&top.join("backend/main.acore"), "b");
        write(&top.join("backend/.axiom/database/development.key"), "secret");
        write(&top.join("infra/AxiomDeps.toml"), "type = \"infrastructure\"\n[projects.database]\npath = \"../database\"\n");
        write(&top.join("infra/main.acore"), "i");
        write(&top.join("infra/.axiom/infrastructure/state/x.json"), "{}");
        write(&top.join("infra/node_modules/m/index.js"), "x");
        write(&top.join("database/AxiomDeps.toml"), "type = \"database\"\n");
        write(&top.join("database/schema.acore"), "s");
        write(&top.join("contracts/.axiom/contracts/c.axiom"), "c");
        write(&top.join("unrelated/big.bin"), "u");
        let work = dir.path().join("run/work");
        let c = copy_projects(&top.join("backend"), &top.join("infra"), &work).unwrap();
        assert_eq!(c.base, top);
        assert_eq!(c.roots, 3);
        for kept in ["backend/main.acore", "infra/main.acore", "database/schema.acore", "contracts/.axiom/contracts/c.axiom"] {
            assert!(work.join(kept).is_file(), "{kept}");
        }
        for gone in ["backend/.axiom", "infra/.axiom", "infra/node_modules", "unrelated"] {
            assert!(!work.join(gone).exists(), "{gone}");
        }
    }

    #[test]
    fn copy_limit_is_refused() {
        let mut b = Budget::default();
        assert!(b.add(COPY_MAX_BYTES).is_ok());
        assert_eq!(b.add(1).unwrap_err().code, "AXINFRA_TEST_COPY_LIMIT");
    }

    #[tokio::test]
    async fn sweep_removes_runs_of_dead_owners_only() {
        let dir = tempfile::tempdir().unwrap();
        let infra = dir.path();
        let base = infra.join(TEST_RUNS_DIR);
        let record = |id: &str, owner: Pid| {
            let d = base.join(id);
            std::fs::create_dir_all(&d).unwrap();
            let r = RunRecord { format: RUN_RECORD_FORMAT.into(), run_id: id.into(), environment: "sandbox".into(), owner, work_infra: None, backend: None };
            infra_sandbox::util::write_json(&d.join(RUN_RECORD), &r, 0o600).unwrap();
            d
        };
        let live = record("aaaaaaaaaaaa", Pid::of(std::process::id() as i32));
        // A pid with a start time that does not match is a dead owner.
        let dead = record("bbbbbbbbbbbb", Pid { pid: std::process::id() as i32, process_start: None });
        let foreign = base.join("cccccccccccc");
        std::fs::create_dir_all(&foreign).unwrap();
        let removed = sweep(infra).await;
        assert_eq!(removed, vec![dead.clone()]);
        assert!(live.is_dir() && !dead.exists() && foreign.is_dir());
    }

    #[test]
    fn a_run_removes_its_folder_when_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let run = TestRun::create(dir.path(), "sandbox").unwrap();
        let folder = run.dir.clone();
        assert!(folder.join(RUN_RECORD).is_file());
        assert_eq!(read_record(&folder).unwrap().run_id.len(), 12);
        drop(run);
        assert!(!folder.exists());
        assert!(!dir.path().join(".axiom").exists());
    }
}
