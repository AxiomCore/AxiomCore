//! Watch mode: `axiom infra sandbox up --watch` and `axiom run --watch` on a
//! backend that imports infrastructure (IF5 design contract §2.1, DC5-1 to
//! DC5-5).
//!
//! The loop compiles the infrastructure project again after each change to a
//! file the compile read, plans against the environment's state, and lets the
//! pure engine function `infra_engine::watch::classify` decide: creates,
//! in-place updates and replaces of stateless kinds apply at once; a change
//! set that deletes or replaces a stateful resource, or loses data, is held
//! as a whole. A held set is applied only after `y` at a terminal prompt;
//! without a terminal on stdin it is never applied (the `axiom infra apply`
//! command is printed instead), and no flag pre-confirms it (DC5-2).
//!
//! One watcher per sandbox: `watch.pid` is taken through
//! `infra_sandbox::watch_lock::WatchLock` and a second watcher fails with
//! `AXINFRA_SANDBOX_LOCKED`. The engine keeps running after Ctrl-C, as after
//! `up` (DC5-3); a backend child started by `axiom run --watch` is stopped.
//! Every up, apply, hold, confirmation, refusal, engine restart and error is
//! one line of `events.jsonl` (DC5-5).
use super::infra_engine::{self as eng, AllowFlags, Fail, Project};
use super::infra_sandbox::{self as sbx, sandbox_paths};
use anyhow::{bail, Result};
use infra_engine::watch::{classify, WatchDecision};
use infra_engine::EnvContext;
use infra_model::change::{ActionKind, ChangeSet, RiskClass};
use infra_model::enums::ProviderKind;
use infra_sandbox::config::SandboxPaths;
use infra_sandbox::events::{self, EventActor, EventKind, SandboxEvent};
use infra_sandbox::supervisor::Liveness;
use infra_sandbox::watch_lock::WatchLock;
use std::collections::{BTreeSet, VecDeque};
use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Set on the backend child of `axiom run --watch`: the watcher owns the
/// sandbox, so the child starts the local database servers only and does not
/// plan or apply (the watcher has).
pub(super) const WATCH_CHILD_ENV: &str = "AXIOM_RUN_WATCH_CHILD";

/// Quiet time after the last file event before a plan (contract §2.1).
const DEBOUNCE: Duration = Duration::from_millis(300);
/// Liveness tick (DC5-3).
const TICK: Duration = Duration::from_secs(5);
/// Watch exits after this many engine losses within [`DEATH_WINDOW`].
const MAX_DEATHS: usize = 3;
const DEATH_WINDOW: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Pure helpers

/// The apply command for a change set, with the `--allow-*` switches its
/// risks name.
pub(super) fn apply_command(change: &ChangeSet, env: &str) -> String {
    let flags: BTreeSet<&str> = change.risks.iter().filter_map(|r| r.flag.as_deref()).collect();
    let mut command = format!("axiom infra apply --env {env}");
    for f in flags {
        command.push(' ');
        command.push_str(f);
    }
    command
}

/// The switches that approve every risk of a confirmed set (and nothing
/// else). Used only after `y` at the terminal prompt.
fn confirmed_flags(change: &ChangeSet) -> AllowFlags {
    let has = |c: RiskClass| change.risks.iter().any(|r| r.class == c) || change.actions.iter().any(|a| a.risks.contains(&c));
    AllowFlags {
        allow_destroy: has(RiskClass::Destroy),
        allow_replace: has(RiskClass::Replace),
        allow_data_loss: has(RiskClass::DataLoss),
        allow_exposure: has(RiskClass::Exposure),
        allow_authority_increase: has(RiskClass::AuthorityIncrease),
        strict_flags: false,
    }
}

/// Actions that would run (everything but no-ops and reads).
fn pending(change: &ChangeSet) -> usize {
    change.actions.iter().filter(|a| !matches!(a.action, ActionKind::Noop | ActionKind::Read)).count()
}

/// The text printed for a held set: the held actions with why, then what is
/// kept and lost.
fn held_text(d: &WatchDecision) -> String {
    let mut s = String::from("Held: these changes delete or replace data and are not applied in watch mode until confirmed:\n");
    for h in &d.hold {
        let why = if h.because.is_empty() { String::new() } else { format!(" ({})", h.because.join("; ")) };
        s.push_str(&format!("  {} {}{why}\n", h.action.as_str(), h.resource));
    }
    for line in d.lines() {
        s.push_str(&format!("  {line}\n"));
    }
    s
}

/// Is a changed path one the watch reacts to? `files` are the
/// project-relative files the last compile read. `.axiom/` and other dot
/// folders are never watched; `seeds/` always is; a source kind is watched
/// even before a compile lists it (a new file, or a project that does not
/// compile).
fn relevant(root: &Path, files: &BTreeSet<String>, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(root) else { return false };
    if rel.components().any(|c| c.as_os_str().to_string_lossy().starts_with('.')) {
        return false;
    }
    let rel_s = rel.to_string_lossy().replace('\\', "/");
    if files.contains(&rel_s) || rel_s.starts_with("seeds/") {
        return true;
    }
    matches!(path.extension().and_then(|e| e.to_str()), Some("acore" | "toml" | "tf" | "tfvars"))
        || path.file_name().is_some_and(|n| n == "AxiomDeps.toml")
}

/// Is a changed path a backend source (for `axiom run --watch`)? Files under
/// the infrastructure root are the infrastructure watch's.
fn backend_relevant(backend_root: &Path, infra_root: &Path, path: &Path) -> bool {
    if path.starts_with(infra_root) {
        return false;
    }
    let Ok(rel) = path.strip_prefix(backend_root) else { return false };
    if rel.components().any(|c| c.as_os_str().to_string_lossy().starts_with('.')) {
        return false;
    }
    matches!(path.extension().and_then(|e| e.to_str()), Some("acore" | "toml" | "json"))
}

/// The files the infrastructure compile reads (project-relative).
fn watched_files(root: &Path) -> BTreeSet<String> {
    match acore::infrastructure::project::load(root, &std::collections::HashMap::new()) {
        Ok((_, input)) => input.files.into_keys().collect(),
        Err(_) => BTreeSet::new(),
    }
}

/// Engine losses within the window; true when watch must give up.
fn record_death(deaths: &mut VecDeque<Instant>, now: Instant) -> bool {
    deaths.push_back(now);
    while deaths.front().is_some_and(|t| now.duration_since(*t) > DEATH_WINDOW) {
        deaths.pop_front();
    }
    deaths.len() >= MAX_DEATHS
}

// ---------------------------------------------------------------------------
// The loop

/// What happened in one plan round.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Round {
    /// Nothing to do.
    Unchanged,
    /// Changes applied (creates, updates, or a confirmed held set).
    Applied,
    /// A held set left as it is (no terminal, or declined).
    Held,
    /// The project does not compile, or plan/apply failed.
    Failed,
}

struct Watch {
    root: PathBuf,
    env: String,
    paths: SandboxPaths,
    interactive: bool,
    /// The last held set announced (plan digest and held actions; the
    /// change digest differs per plan), so a held set is printed once, not
    /// after every unrelated save.
    last_held: Option<String>,
    files: BTreeSet<String>,
    uses_aws: bool,
    deaths: VecDeque<Instant>,
    /// Notified on SIGINT or SIGTERM (one listener for the whole run, so a
    /// signal during a round is not lost).
    stop: std::sync::Arc<tokio::sync::Notify>,
}

impl Watch {
    fn event(&self, kind: EventKind, summary: impl Into<String>, change: Option<&str>) {
        let mut e = SandboxEvent::new(self.env.clone(), kind, EventActor::Watch, summary);
        if let Some(sha) = change {
            e = e.with_change(sha);
        }
        if let Err(err) = events::append(&self.paths, &e) {
            eprintln!("warning: could not write {}: {}", self.paths.events().display(), err.message);
        }
    }

    /// The watcher started (`up`, actor `watch`).
    fn started(&self, command: &str) {
        self.event(EventKind::Up, format!("watching started: {command} (pid {})", std::process::id()), None);
    }

    /// The watcher stopped. The contract has no watch-stop kind; `down` with
    /// actor `watch` and this summary marks it (the engine keeps running).
    fn stopped(&self) {
        self.event(EventKind::Down, format!("watching stopped (pid {}); the sandbox keeps running", std::process::id()), None);
    }

    /// Announce a held set once per (plan, held actions); true when new.
    fn announce_held(&mut self, key: String, summary: String, sha: &str) -> bool {
        if self.last_held.as_deref() == Some(key.as_str()) {
            return false;
        }
        self.event(EventKind::Held, summary, Some(sha));
        self.last_held = Some(key);
        true
    }

    fn fail(&self, f: &Fail) {
        eprintln!("{}: {}", f.code, f.message);
        self.event(EventKind::Error, format!("{}: {}", f.code, first_line(&f.message)), None);
    }

    /// Compile, plan, classify, apply or hold. Never returns an error: the
    /// loop keeps running (contract §2.1).
    async fn round(&mut self) -> (Round, Option<Project>) {
        let p = match Project::load(&self.root) {
            Ok(p) => p,
            Err(f) => {
                self.fail(&f);
                self.files = watched_files(&self.root).into_iter().chain(self.files.iter().cloned()).collect();
                return (Round::Failed, None);
            }
        };
        self.files = watched_files(&self.root);
        let r = self.plan_and_apply(&p).await;
        if matches!(r, Round::Unchanged | Round::Applied) {
            self.reload_seeds(&p).await;
        }
        (r, Some(p))
    }

    /// Load seed files edited since they were loaded (an apply has loaded
    /// the seeds of what it created already). Nothing happens, and nothing
    /// is printed, when no seed file changed.
    async fn reload_seeds(&mut self, p: &Project) {
        if !self.uses_aws || !self.root.join("seeds").is_dir() {
            return;
        }
        let Ok(r) = eng::running(p, &self.env).await else { return };
        match super::infra_seed::load(p, &self.env, None, r.record.endpoint(), &r.record.region, &r.deployer, &super::infra_seed::Scope::Changed).await {
            Ok(Some((report, text))) => {
                if report["loaded"].as_array().is_some_and(|l| !l.is_empty()) {
                    if let Some(line) = text.lines().next() {
                        println!("[{}] {line}", clock());
                    }
                    if let Err(f) = super::infra_seed::refresh_secret_versions(p, &self.env, None, r.record.endpoint(), &r.record.region, &r.deployer).await {
                        self.fail(&f);
                    }
                }
            }
            Ok(None) => {}
            Err(f) => self.fail(&f),
        }
    }

    async fn plan_and_apply(&mut self, p: &Project) -> Round {
        let env = self.env.clone();
        let planned = async {
            let (target, _run) = eng::target(p, &env).await?;
            let imports = p.imports(&env, None)?;
            eng::compute(p, &env, &target, &imports, false, false).await
        }
        .await;
        let planned = match planned {
            Ok(x) => x,
            Err(f) => {
                self.fail(&f);
                return Round::Failed;
            }
        };
        let change = &planned.change_set;
        let sha = planned.change_sha256.to_hex();
        if pending(change) == 0 {
            self.last_held = None;
            return Round::Unchanged;
        }
        let cx = match EnvContext::new(p.plan(), &env, None) {
            Ok(cx) => cx,
            Err(e) => {
                self.fail(&Fail::from(e));
                return Round::Failed;
            }
        };
        let d = classify(change, &cx);
        let held_key = format!(
            "{}:{}",
            change.plan_sha256.to_hex(),
            d.hold.iter().map(|h| format!("{} {}", h.action.as_str(), h.resource)).collect::<Vec<_>>().join(",")
        );
        if !d.is_held() {
            self.last_held = None;
            return self.apply(p, change, &sha, &d, &AllowFlags::default(), EventKind::Apply).await;
        }
        if self.interactive {
            print!("{}", held_text(&d));
            match prompt("Apply these changes? [y/N] ", &self.stop).await {
                Some(true) => {
                    self.last_held = None;
                    self.event(EventKind::Confirmed, d.summary(), Some(&sha));
                    return self.apply(p, change, &sha, &d, &confirmed_flags(change), EventKind::Apply).await;
                }
                Some(false) => {
                    println!("Nothing applied. Watching for the next change.");
                    self.event(EventKind::Declined, d.summary(), Some(&sha));
                    self.last_held = Some(held_key);
                    return Round::Held;
                }
                None => {
                    // stdin closed: treat as no terminal from now on.
                    self.interactive = false;
                }
            }
        }
        if self.announce_held(held_key, d.summary(), &sha) {
            print!("{}", held_text(&d));
            println!(
                "Not applied: watch applies these only after confirmation at a terminal. Review and apply them in {}:\n  {}",
                self.root.display(),
                apply_command(change, &env)
            );
        }
        Round::Held
    }

    async fn apply(&mut self, p: &Project, change: &ChangeSet, sha: &str, d: &WatchDecision, flags: &AllowFlags, kind: EventKind) -> Round {
        let file = self.paths.root.join("watch-change.json");
        let bytes = match infra_model::codec::Document::to_canonical_bytes(change) {
            Ok(b) => b,
            Err(e) => {
                self.fail(&Fail::from(e));
                return Round::Failed;
            }
        };
        if let Err(f) = eng::write_private(&file, &bytes) {
            self.fail(&f);
            return Round::Failed;
        }
        let applied = eng::cmd_apply(p, &self.env, Some(file.as_path()), flags, false).await;
        let _ = std::fs::remove_file(&file);
        match applied {
            Ok(_) => {
                // DC8-20: the workload users follow the applied grants
                // (policy updated in place; the running backend's key stays).
                if self.uses_aws {
                    if let Err(f) = sbx::refresh_workload_keys(p, &self.env).await {
                        self.fail(&f);
                        return Round::Failed;
                    }
                }
                let lines = d.lines();
                println!("[{}] applied {} change(s)", clock(), pending(change));
                for line in &lines {
                    println!("  {line}");
                }
                // What was done (kept/lost/created), not the hold that preceded it.
                let summary = if lines.is_empty() { format!("applied {} change(s)", pending(change)) } else { lines.join("; ") };
                self.event(kind, summary, Some(sha));
                Round::Applied
            }
            Err(f) => {
                self.fail(&f);
                Round::Failed
            }
        }
    }

    /// The liveness tick (DC5-3). Returns `Err` when watch must stop.
    async fn tick(&mut self, last_good: Option<&Project>) -> Result<bool> {
        if !self.uses_aws {
            return Ok(false);
        }
        let Some(p) = last_good else { return Ok(false) };
        let sup = p.supervisor(&self.env);
        let engine = match sbx::aws_engine() {
            Ok(e) => e,
            Err(_) => return Ok(false),
        };
        let status = sup.status(&engine).await.ok().and_then(|v| v.into_iter().next());
        let dead = match &status {
            Some((_, Liveness::Running)) => return Ok(false),
            Some((_, Liveness::Stopped)) => {
                bail!(
                    "AXINFRA_SANDBOX_NOT_READY: the sandbox for `{}` was stopped (`axiom infra sandbox down`); watch ends. Run the command again to start it",
                    self.env
                );
            }
            Some((_, Liveness::Stale(why) | Liveness::Hung(why))) => why.clone(),
            None => {
                bail!("AXINFRA_SANDBOX_NOT_READY: the sandbox for `{}` is gone (destroyed); watch ends", self.env);
            }
        };
        if record_death(&mut self.deaths, Instant::now()) {
            let log = self.paths.root.join("logs/engine-aws.stdout");
            eprintln!("{}", infra_sandbox::supervisor::tail_lines(&log, 20));
            self.event(EventKind::Error, format!("the engine was lost {MAX_DEATHS} times within 60 s; watch ends"), None);
            bail!("AXINFRA_SANDBOX_START: the sandbox engine for `{}` was lost {MAX_DEATHS} times within 60 s ({dead}); watch ends. Its log is above", self.env);
        }
        match sbx::up(p, &self.env).await {
            Ok(done) => {
                let port = done.json["engines"].as_array().and_then(|e| e.iter().find(|x| x["provider"] == "aws")).map(|x| x["port"].clone());
                let pid = done.json["engines"].as_array().and_then(|e| e.iter().find(|x| x["provider"] == "aws")).map(|x| x["pid"].clone());
                let port = port.map(|v| v.to_string()).unwrap_or_default();
                let pid = pid.map(|v| v.to_string()).unwrap_or_default();
                println!("[{}] restarted the sandbox engine ({dead}): pid {pid}, port {port}; data kept", clock());
                self.event(EventKind::EngineRestart, format!("engine restarted on port {port} ({})", first_line(&dead)), None);
                Ok(true)
            }
            Err(f) => {
                self.fail(&f);
                Ok(false)
            }
        }
    }
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").chars().take(300).collect()
}

fn clock() -> String {
    let now = events::now_rfc3339_millis();
    now.get(11..19).unwrap_or(&now).to_owned()
}

/// Ask at the terminal. `None` when stdin is closed.
async fn prompt(question: &str, stop: &tokio::sync::Notify) -> Option<bool> {
    use std::io::Write;
    print!("{question}");
    let _ = std::io::stdout().flush();
    let read = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(line),
        }
    });
    tokio::select! {
        line = read => {
            let line = line.ok().flatten()?;
            Some(matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
        }
        _ = stop.notified() => {
            // The blocking read cannot be cancelled; leave at once. The
            // watch lock and the child are cleaned up by `exit_now`.
            exit_now(130);
        }
    }
}

// ---------------------------------------------------------------------------
// Backend child (`axiom run --watch`)

/// The backend of `axiom run --watch`, run as a child process in its own
/// process group so a restart stops it and everything it started.
struct Backend {
    args: Vec<OsString>,
    cwd: PathBuf,
    pid: Option<i32>,
}

impl Backend {
    fn start(&mut self) -> Result<()> {
        use std::os::unix::process::CommandExt;
        let exe = std::env::current_exe()?;
        let child = std::process::Command::new(exe)
            .args(&self.args)
            .current_dir(&self.cwd)
            .env(WATCH_CHILD_ENV, "1")
            .stdin(std::process::Stdio::null())
            .process_group(0)
            .spawn()?;
        let pid = infra_sandbox::process::register(child, true);
        CHILD_PID.store(pid, std::sync::atomic::Ordering::SeqCst);
        self.pid = Some(pid);
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(pid) = self.pid.take() {
            infra_sandbox::process::terminate_group(pid, pid, Duration::from_secs(3));
            let _ = infra_sandbox::process::try_reap(pid);
            CHILD_PID.store(0, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn restart(&mut self, why: &str) -> Result<()> {
        println!("[{}] restarting the backend ({why})", clock());
        self.stop();
        self.start()
    }

    /// Exit code once the child has exited on its own.
    fn exited(&mut self) -> Option<i32> {
        let pid = self.pid?;
        let code = infra_sandbox::process::try_reap(pid)?;
        self.pid = None;
        CHILD_PID.store(0, std::sync::atomic::Ordering::SeqCst);
        Some(code)
    }
}

static CHILD_PID: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static LOCK_FILE: std::sync::Mutex<Option<(PathBuf, u32)>> = std::sync::Mutex::new(None);

/// Leave from a place that cannot unwind (a blocked prompt): stop the child
/// and remove our `watch.pid`.
fn exit_now(code: i32) -> ! {
    let pid = CHILD_PID.load(std::sync::atomic::Ordering::SeqCst);
    if pid > 0 {
        infra_sandbox::process::terminate_group(pid, pid, Duration::from_secs(3));
    }
    if let Some((path, me)) = LOCK_FILE.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let ours = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .is_some_and(|v| v["pid"].as_i64() == Some(me as i64));
        if ours {
            let _ = std::fs::remove_file(&path);
        }
    }
    std::process::exit(code)
}

/// Digests of the link step's generated files, as on disk and as a link now
/// would write them. A difference means the backend must restart (DC5-4).
fn bindings_changed(backend_root: &Path, source: &Path, import: &super::infra_link::BackendImport, env: &str) -> Result<bool> {
    let session = super::infra_link::DevSession::prepare(import.clone(), Some(env))?;
    let output = backend_root.join(".axiom/contracts/backend.axiom");
    let plan_path = output.with_extension("server.json");
    if !output.is_file() || !plan_path.is_file() {
        return Ok(false);
    }
    let source_dir = source.parent().unwrap_or(backend_root).to_path_buf();
    let backend = super::infra_link::read_backend(backend_root, &source_dir, &output, &plan_path, Some(&session.import))?;
    let (dir, now) = session.generated(&backend)?;
    for name in super::infra_link::GENERATED_RUN_FILES {
        let on_disk = std::fs::read(dir.join(name)).ok();
        if on_disk.as_deref() != now.get(*name).map(|v| v.as_slice()) {
            return Ok(true);
        }
    }
    Ok(false)
}

// ---------------------------------------------------------------------------
// Entry points

/// What is watched besides the infrastructure project.
struct RunSide {
    backend: Backend,
    backend_root: PathBuf,
    source: PathBuf,
    import: super::infra_link::BackendImport,
}

/// `axiom infra sandbox up --watch`.
pub(super) async fn sandbox_up_watch(start: &Path, env: Option<&str>) -> Result<()> {
    let p = Project::load(start).map_err(to_anyhow)?;
    let env = p.environment(env).map_err(to_anyhow)?;
    watch_loop(p, env, "axiom infra sandbox up --watch", None).await
}

/// `axiom run --watch` on a backend that imports infrastructure (DC5-4).
pub(super) async fn run_watch(source: &Path, environment: Option<&str>) -> Result<()> {
    let source = source.canonicalize()?;
    let backend_root = super::infra_link::owning_root(&source).ok_or_else(|| anyhow::anyhow!("no AxiomDeps.toml at or above {}", source.display()))?;
    let Some(import) = super::infra_link::backend_import(&backend_root)? else {
        bail!("{} imports no infrastructure", source.display());
    };
    let p = Project::load(&import.infra_root).map_err(to_anyhow)?;
    let env = super::infra_link::select_environment(p.plan(), environment, "--environment")?;
    // The child is this command without --watch, from the same folder.
    let args: Vec<OsString> = std::env::args_os().skip(1).filter(|a| a != "--watch").collect();
    let run = RunSide {
        backend: Backend { args, cwd: std::env::current_dir()?, pid: None },
        backend_root,
        source,
        import,
    };
    watch_loop(p, env, "axiom run --watch", Some(run)).await
}

fn to_anyhow(f: Fail) -> anyhow::Error {
    anyhow::anyhow!("{}: {}", f.code, f.message)
}

async fn watch_loop(p: Project, env: String, command: &str, mut run: Option<RunSide>) -> Result<()> {
    use notify::{RecursiveMode, Watcher};
    p.emulated(&env).map_err(to_anyhow)?;
    sbx::refuse_stale(p.root(), &env).map_err(to_anyhow)?;
    let root = p.root().to_path_buf();
    let paths = sandbox_paths(&root, &env);
    // One watcher per sandbox, before anything starts (L6).
    let lock = WatchLock::acquire(&paths, &env, command).map_err(|e| anyhow::anyhow!("{}: {}", e.code, e.message))?;
    *LOCK_FILE.lock().unwrap_or_else(|e| e.into_inner()) = Some((paths.watch_pid(), std::process::id()));
    let stop = std::sync::Arc::new(tokio::sync::Notify::new());
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut int = signal(SignalKind::interrupt())?;
        let mut term = signal(SignalKind::terminate())?;
        let stop = stop.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = int.recv() => {}
                    _ = term.recv() => {}
                }
                stop.notify_one();
            }
        });
    }
    let uses = |k: ProviderKind| p.plan().providers.iter().any(|x| x.kind == k);
    let mut w = Watch {
        root: root.clone(),
        env: env.clone(),
        paths,
        interactive: std::io::stdin().is_terminal(),
        last_held: None,
        files: watched_files(&root),
        uses_aws: uses(ProviderKind::Aws),
        deaths: VecDeque::new(),
        stop: stop.clone(),
    };

    // Start (or reuse) the sandbox, then bring it to the plan.
    sbx::set_actor(EventActor::Watch);
    let up = sbx::up(&p, &env).await.map_err(to_anyhow)?;
    println!("{}", up.human.trim_end());
    w.started(command);
    w.plan_and_apply(&p).await;
    let mut last_good = Some(p);
    if let Some(r) = &mut run {
        r.backend.start()?;
    }

    // File events, bridged into the async loop.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(ev) = res {
            for path in ev.paths {
                let _ = tx.send(path);
            }
        }
    })?;
    watcher.watch(&root, RecursiveMode::Recursive)?;
    if let Some(r) = &run {
        if !r.backend_root.starts_with(&root) {
            watcher.watch(&r.backend_root, RecursiveMode::Recursive)?;
        }
    }
    println!(
        "Watching {} for changes to `{env}` (Ctrl-C stops watching; the sandbox keeps running).",
        root.display()
    );

    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await;
    let mut outcome: Result<()> = Ok(());
    loop {
        tokio::select! {
            Some(path) = rx.recv() => {
                let mut infra = relevant(&root, &w.files, &path);
                let mut backend = run.as_ref().is_some_and(|r| backend_relevant(&r.backend_root, &root, &path));
                if !infra && !backend {
                    continue;
                }
                // Debounce: wait for quiet, taking every path that arrives.
                while let Ok(Some(p)) = tokio::time::timeout(DEBOUNCE, rx.recv()).await {
                    infra |= relevant(&root, &w.files, &p);
                    backend |= run.as_ref().is_some_and(|r| backend_relevant(&r.backend_root, &root, &p));
                }
                let mut restarted = false;
                if infra {
                    let (round, project) = w.round().await;
                    if let Some(p) = project {
                        last_good = Some(p);
                    }
                    if round == Round::Applied {
                        if let Some(r) = &mut run {
                            match bindings_changed(&r.backend_root, &r.source, &r.import, &env) {
                                Ok(true) => {
                                    r.backend.restart("its bindings changed")?;
                                    restarted = true;
                                }
                                Ok(false) => println!("  backend unchanged (no binding changed); it keeps running"),
                                Err(e) => eprintln!("warning: could not check the backend's bindings: {e:#}"),
                            }
                        }
                    }
                }
                if let Some(r) = &mut run {
                    if backend && !restarted {
                        r.backend.restart("its source changed")?;
                    } else if r.backend.pid.is_none() {
                        // It exited earlier; a change starts it again.
                        r.backend.restart("after a change")?;
                    }
                }
            }
            _ = tick.tick() => {
                if let Some(r) = &mut run {
                    if let Some(code) = r.backend.exited() {
                        println!("[{}] the backend exited (code {code}); it starts again after the next change", clock());
                    }
                }
                match w.tick(last_good.as_ref()).await {
                    Ok(true) => {
                        if let Some(p) = &last_good {
                            let _ = w.plan_and_apply(p).await;
                        }
                    }
                    Ok(false) => {}
                    Err(e) => {
                        outcome = Err(e);
                        break;
                    }
                }
            }
            _ = stop.notified() => break,
        }
    }
    drop(watcher);
    if let Some(r) = &mut run {
        r.backend.stop();
    }
    w.stopped();
    drop(lock);
    LOCK_FILE.lock().unwrap_or_else(|e| e.into_inner()).take();
    println!("Stopped watching. The sandbox keeps running; stop it with `axiom infra sandbox down --env {env}`.");
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relevant_paths_skip_dot_folders_and_take_sources_and_seeds() {
        let root = Path::new("/p");
        let files: BTreeSet<String> = ["main.acore".to_string(), "AxiomDeps.toml".to_string(), "net/vpc.acore".to_string()].into();
        assert!(relevant(root, &files, Path::new("/p/main.acore")));
        assert!(relevant(root, &files, Path::new("/p/net/vpc.acore")));
        assert!(relevant(root, &files, Path::new("/p/new.acore")));
        assert!(relevant(root, &files, Path::new("/p/seeds/bucket.uploads.seed.json")));
        assert!(!relevant(root, &files, Path::new("/p/.axiom/infrastructure/.sandbox/sandbox/engine.json")));
        assert!(!relevant(root, &files, Path::new("/p/.axiom/infrastructure/sandbox/outputs.json")));
        assert!(!relevant(root, &files, Path::new("/p/notes.md")));
        assert!(!relevant(root, &files, Path::new("/elsewhere/main.acore")));
    }

    #[test]
    fn backend_paths_exclude_the_infrastructure_root() {
        let b = Path::new("/w/backend");
        let i = Path::new("/w/backend/infra");
        assert!(backend_relevant(b, i, Path::new("/w/backend/main.acore")));
        assert!(!backend_relevant(b, i, Path::new("/w/backend/infra/main.acore")));
        assert!(!backend_relevant(b, i, Path::new("/w/backend/.axiom/contracts/backend.server.json")));
        assert!(!backend_relevant(b, Path::new("/w/infra"), Path::new("/w/other/main.acore")));
    }

    #[test]
    fn held_text_names_actions_reasons_and_lost_data() {
        use infra_engine::watch::{Held, Lost};
        let d = WatchDecision {
            hold: vec![Held { resource: "queue.jobs".into(), action: ActionKind::Replace, because: vec!["replace of a queue".into()], risks: vec![] }],
            loses: vec![Lost { resource: "queue.jobs".into(), action: ActionKind::Replace, what: "messages", replace_because: vec!["ordering".into()] }],
            ..Default::default()
        };
        let t = held_text(&d);
        assert!(t.contains("  replace queue.jobs (replace of a queue)"), "{t}");
        assert!(t.contains("  lost queue.jobs messages (replaced: ordering changed)"), "{t}");
    }

    /// The events a watch cycle writes: start, an apply, a held set announced
    /// once though planned twice, a decline, an error, and the stop, each one
    /// `axiom-sandbox-event/v1` line with actor `watch`.
    #[test]
    fn a_watch_cycle_writes_its_events() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SandboxPaths::new(dir.path().join(".axiom/infrastructure/.sandbox/sandbox"));
        let mut w = Watch {
            root: dir.path().to_path_buf(),
            env: "sandbox".into(),
            paths: paths.clone(),
            interactive: false,
            last_held: None,
            files: BTreeSet::new(),
            uses_aws: false,
            deaths: VecDeque::new(),
            stop: std::sync::Arc::new(tokio::sync::Notify::new()),
        };
        w.started("axiom infra sandbox up --watch");
        w.event(EventKind::Apply, "created queue.orders", Some("aa11"));
        assert!(w.announce_held("plan1:replace queue.orders".into(), "held queue.orders; lost queue.orders messages (replaced)".into(), "bb22"));
        assert!(!w.announce_held("plan1:replace queue.orders".into(), "held queue.orders".into(), "cc33"), "announced once per plan");
        w.event(EventKind::Declined, "held queue.orders", Some("bb22"));
        w.fail(&Fail::new("AIN303", "the infrastructure project does not compile\nmore"));
        w.stopped();
        let got = events::read_last(&paths, 50);
        let kinds: Vec<EventKind> = got.iter().map(|e| e.kind).collect();
        assert_eq!(kinds, vec![EventKind::Up, EventKind::Apply, EventKind::Held, EventKind::Declined, EventKind::Error, EventKind::Down]);
        assert!(got.iter().all(|e| e.actor == EventActor::Watch && e.environment == "sandbox" && e.format == "axiom-sandbox-event/v1"));
        assert_eq!(got[1].change_sha256.as_deref(), Some("aa11"));
        assert_eq!(got[2].change_sha256.as_deref(), Some("bb22"));
        assert_eq!(got[4].summary, "AIN303: the infrastructure project does not compile");
        assert!(got[5].summary.starts_with("watching stopped"));
        let text = std::fs::read_to_string(paths.events()).unwrap();
        assert_eq!(text.lines().count(), 6);
    }

    /// CLI writers go only where a sandbox folder exists, as the current actor.
    #[test]
    fn record_writes_only_into_an_existing_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        sbx::record(dir.path(), "sandbox", EventKind::Down, "sandbox down; data kept", None);
        assert!(!sandbox_paths(dir.path(), "sandbox").root.exists(), "no folder made for an event");
        let paths = sandbox_paths(dir.path(), "sandbox");
        std::fs::create_dir_all(&paths.root).unwrap();
        sbx::record(dir.path(), "sandbox", EventKind::Apply, "applied: create queue.orders", Some("dd44"));
        let got = events::read_last(&paths, 10);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].kind, got[0].change_sha256.as_deref()), (EventKind::Apply, Some("dd44")));
    }

    #[test]
    fn three_engine_losses_in_a_minute_end_watch() {
        let mut d = VecDeque::new();
        let t0 = Instant::now();
        assert!(!record_death(&mut d, t0));
        assert!(!record_death(&mut d, t0 + Duration::from_secs(10)));
        assert!(record_death(&mut d, t0 + Duration::from_secs(20)));
        let mut d = VecDeque::new();
        assert!(!record_death(&mut d, t0));
        assert!(!record_death(&mut d, t0 + Duration::from_secs(40)));
        assert!(!record_death(&mut d, t0 + Duration::from_secs(70)));
    }
}
