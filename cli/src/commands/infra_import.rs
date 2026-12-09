//! `axiom infra import`: Terraform evidence capture, evidence status and the
//! coverage report (IF7 design contract §4; IF0 part 60 §2 and §7.1).
//!
//! * `capture` reads plan, state or outputs JSON (from a file, or by running
//!   OpenTofu against the root's real backend), sanitises it in memory, runs
//!   the canary gate, and writes `.axiom/terraform/<root>/evidence.json`
//!   then `.axiom/terraform/evidence.lock.json`, each atomically. Raw JSON
//!   is never written anywhere; the runner's private directory (binary plan
//!   included) is removed before the command returns, also on error.
//! * `status` prints each root's evidence state with the CLI's clock (age).
//! * `report` compiles the project and prints `axiom-terraform-report/v1`.
//!
//! Capture never applies and never takes a state lock. The child sees an
//! isolated environment plus an explicit credential allowlist (TF7,
//! [`child_env`]); its output is never copied into errors or logs.
use anyhow::{bail, Context, Result};
use acore::infrastructure::terraform::{self as tf, RootRead};
use axiom_terraform::canon::sha256_hex;
use axiom_terraform::capture::{self as runner, CaptureRun};
use axiom_terraform::evidence::{
    self, CaptureKind, CaptureOptions, Evidence, EvidenceLock, IdentifiedBy, LockEntry, Mutations, Requested,
    Sanitized, ToolId, ToolName, Undeclared, VarFiles,
};
use axiom_terraform::ir::{EvidenceStateName, FileDigest};
use axiom_terraform::{Finding, Severity};
use clap::{ArgGroup, Args, Subcommand, ValueEnum};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Read a Terraform or OpenTofu root's plan, state or outputs as sanitised
/// evidence, and report what Axiom can read from it. Axiom never writes to a
/// Terraform-owned resource.
#[derive(Debug, Args)]
pub struct ImportArgs {
    #[command(subcommand)]
    pub action: ImportAction,
    #[command(flatten)]
    pub grants: super::infra_import_grants::GrantsArgs,
}

#[derive(Debug, Subcommand)]
pub enum ImportAction {
    /// Capture evidence for one Terraform root.
    ///
    /// `--from-json FILE --kind plan|state|outputs` reads JSON you produced
    /// (`tofu show -json`, `output -json`); no network. `--plan`, `--state`
    /// and `--outputs` run OpenTofu (the managed 1.13.11, or `--tool PATH`)
    /// on a private copy of the root against its real backend, with the
    /// credentials of the allowlist only. Nothing is applied and no state
    /// lock is taken. Secrets are withheld before anything is written.
    Capture(CaptureArgs),
    /// Print the evidence state of every Terraform root.
    ///
    /// States: fresh, stale, missing, invalid, with the flags aged and
    /// varFilesUnverified. Exits 1 when a root's requested tier
    /// (`terraform(evidence:)`) cannot be used.
    Status {
        /// Only this root (its directory as written, its path, or its alias).
        #[arg(long, value_name = "DIR")]
        root: Option<String>,
    },
    /// Print the coverage report of the project's Terraform roots.
    ///
    /// With --json, prints `axiom-terraform-report/v1`.
    Report {
        /// Only this root (its directory as written, its path, or its alias).
        #[arg(long, value_name = "DIR")]
        root: Option<String>,
    },
    /// Write a native Acore draft of one Terraform root into a new folder (Experimental).
    ///
    /// The draft is `main.acore` (with a review header), `AxiomDeps.toml`
    /// and the coverage report `import report` prints for the root. Every
    /// resource whose curated mapping decides it is declared with `from:`;
    /// secrets get a `purpose` placeholder that `axiom infra check` refuses
    /// (`AIN476`) until you set it; the rest stay in Terraform as
    /// `// external` lines. The Terraform root is only read. `--out` must be
    /// new or empty.
    Convert(ConvertArgs),
}

#[derive(Debug, Args)]
pub struct ConvertArgs {
    /// The Terraform root (its directory as written, its path, or its alias).
    /// Needed when the project reads more than one.
    #[arg(long = "from", value_name = "ALIAS")]
    pub from: Option<String>,
    /// The new project folder for the draft (created; must be new or empty).
    #[arg(long, value_name = "DIR")]
    pub out: PathBuf,
    /// `project(id:)` of the draft (default: this project's id plus `.draft`).
    #[arg(long, value_name = "ID")]
    pub project_id: Option<String>,
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("source").required(true).args(["from_json", "plan", "state", "outputs"])))]
pub struct CaptureArgs {
    /// Read plan, state or `output -json` JSON from this file (at most 256 MiB).
    #[arg(long, value_name = "FILE", requires = "kind")]
    pub from_json: Option<PathBuf>,
    /// What the --from-json file holds.
    #[arg(long, value_enum, requires = "from_json")]
    pub kind: Option<JsonKind>,
    /// Run a plan (`plan -lock=false`, then `show -json`).
    #[arg(long)]
    pub plan: bool,
    /// Read the current state from the root's backend (`show -json`).
    #[arg(long)]
    pub state: bool,
    /// Read the root's outputs from its backend (`output -json`).
    #[arg(long)]
    pub outputs: bool,
    /// The Terraform root (its directory as written, its path, or its alias).
    /// Needed when the project reads more than one.
    #[arg(long, value_name = "DIR")]
    pub root: Option<String>,
    /// With --from-json: the tool that wrote the JSON (`opentofu` or
    /// `terraform`). Otherwise: the path of a `tofu` or `terraform` binary
    /// to run instead of the managed OpenTofu.
    #[arg(long, value_name = "TOOL")]
    pub tool: Option<String>,
    /// With --from-json --tool: the tool's version.
    #[arg(long, value_name = "VERSION", requires = "from_json")]
    pub tool_version: Option<String>,
    /// A var file that produced (or produces) the plan. Repeatable.
    #[arg(long = "var-file", value_name = "FILE")]
    pub var_files: Vec<PathBuf>,
    /// The Terraform workspace to capture (default: `default`).
    #[arg(long, value_name = "NAME", conflicts_with = "from_json")]
    pub workspace: Option<String>,
    /// With --from-json plan: accept a configuration that differs from the
    /// current source (recorded in the lock as `configCheck: overridden`).
    #[arg(long)]
    pub allow_config_drift: bool,
    /// Write the evidence with a generated `.gitignore` entry, so only the
    /// lock is committed. Other machines then see the evidence as missing.
    #[arg(long)]
    pub no_commit_evidence: bool,
    /// Pass this environment variable to OpenTofu. Repeatable. The name is
    /// printed; the value never is.
    #[arg(long = "pass-env", value_name = "NAME", conflicts_with = "from_json")]
    pub pass_env: Vec<String>,
    /// Do not pass the default cloud credential variables and files.
    #[arg(long, conflicts_with = "from_json")]
    pub no_default_env: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum JsonKind {
    Plan,
    State,
    Outputs,
}

impl From<JsonKind> for CaptureKind {
    fn from(k: JsonKind) -> CaptureKind {
        match k {
            JsonKind::Plan => CaptureKind::Plan,
            JsonKind::State => CaptureKind::State,
            JsonKind::Outputs => CaptureKind::Outputs,
        }
    }
}

/// The pinned managed OpenTofu (engine manifest `opentofu 1.13.11`).
pub const MANAGED_TOFU_VERSION: &str = "1.13.11";

/// The pinned `tofu` executable digests per platform (engine manifest).
const MANAGED_TOFU_SHA256: &[(&str, &str)] = &[
    ("darwin-amd64", "d8525228c6efac04c30053258b02ec94857a3f9a009ac120f33bf4c53486d0c6"),
    ("darwin-arm64", "aaea92876533f7bcf5055047fe179de4bcd58e4ec75e5dbb4a79da514a9b596f"),
    ("linux-amd64", "932936976b1de05f122dd3ead932364280a1078d0cc960345646d3656c9251a6"),
    ("linux-arm64", "d058097341d9b576aa04bba03d19a06266e1cbfb63522281ba2364aaed563f2a"),
];

/// Evidence older than this many days is `aged` (part 60 §2.4 default).
pub const MAX_AGE_DAYS: i64 = 30;

/// Credential variables passed by default when set in the caller (TF7).
pub const DEFAULT_ENV: &[&str] = &[
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_PROFILE",
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
    "AWS_SHARED_CREDENTIALS_FILE",
    "AWS_CONFIG_FILE",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "CLOUDSDK_CORE_PROJECT",
    "CLOUDFLARE_API_TOKEN",
];

/// Variables the runner sets to isolate the child; `--pass-env` may not
/// replace them. `TF_CLI_ARGS*` would add arguments to every command.
const RESERVED_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "TF_DATA_DIR",
    "TF_PLUGIN_CACHE_DIR",
    "TF_CLI_CONFIG_FILE",
    "TF_WORKSPACE",
    "TF_IN_AUTOMATION",
    "CHECKPOINT_DISABLE",
];

fn failed(message: impl Into<String>) -> anyhow::Error {
    super::auth::Exit { code: 1, message: message.into() }.into()
}

fn finding_error(f: &Finding) -> anyhow::Error {
    failed(format!("{}: {}", f.code, f.message))
}

fn out(text: impl std::fmt::Display) -> Result<()> {
    let mut w = std::io::stdout().lock();
    match write!(w, "{text}").and_then(|()| w.flush()) {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Err(super::infra::ClosedPipe.into()),
        other => Ok(other?),
    }
}

pub fn execute(args: &ImportArgs, project: Option<&Path>, entry: Option<&str>, as_json: bool) -> Result<()> {
    let start = project.map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    let g = &args.grants;
    if !matches!(args.action, ImportAction::Report { .. }) && (g.env.is_some() || !g.links.is_empty() || !g.principals.is_empty()) {
        return Err(failed("--env, --link and --principal apply to `axiom infra import report` only"));
    }
    super::infra_import_grants::set(g);
    match &args.action {
        ImportAction::Capture(c) => capture(c, &start, entry, as_json),
        ImportAction::Status { root } => status(&start, entry, root.as_deref(), as_json),
        ImportAction::Report { root } => report(&start, entry, root.as_deref(), as_json),
        ImportAction::Convert(c) => convert(c, &start, entry, as_json),
    }
}

// ---------------------------------------------------------------------------
// Project and roots

struct Loaded {
    compiled: super::infra::Compiled,
    /// The workspace root (contract §2.2): the project folder minus `project_dir`.
    workspace: PathBuf,
}

fn load(start: &Path, entry: Option<&str>) -> Result<Loaded> {
    let compiled = super::infra::compile_at(start, entry)?;
    if compiled.input.files.is_empty() {
        // The project could not be loaded: that one diagnostic says why.
        eprint!("{}", super::infra::render_diagnostics(&compiled.output.diagnostics, &compiled.input));
        return Err(failed("cannot load the infrastructure project"));
    }
    let root = std::path::absolute(&compiled.root).unwrap_or_else(|_| compiled.root.clone());
    let mut workspace = root.clone();
    if let Some(dir) = compiled.input.project_dir.as_deref() {
        for _ in dir.split('/').filter(|s| !s.is_empty()) {
            workspace.pop();
        }
    }
    Ok(Loaded { compiled, workspace })
}

fn root_names(r: &RootRead) -> String {
    match &r.alias {
        Some(a) => format!("{} ({a})", r.dir),
        None => r.dir.clone(),
    }
}

/// The roots `selector` names (all when `None`).
fn select<'a>(loaded: &'a Loaded, selector: Option<&str>) -> Result<Vec<&'a RootRead>> {
    let roots = &loaded.compiled.output.terraform;
    if roots.is_empty() {
        eprint!("{}", super::infra::render_diagnostics(&loaded.compiled.output.diagnostics, &loaded.compiled.input));
        return Err(failed(format!(
            "the infrastructure project at {} reads no Terraform root (add `amends \"axiom-terraform:<dir>\"` or `use terraform`)",
            loaded.compiled.root.display()
        )));
    }
    let Some(sel) = selector else { return Ok(roots.iter().collect()) };
    let sel_trim = sel.trim_end_matches('/');
    let as_path = std::path::absolute(sel).ok().and_then(|p| p.canonicalize().ok());
    let found: Vec<&RootRead> = roots
        .iter()
        .filter(|r| {
            r.dir.trim_end_matches('/') == sel_trim
                || r.root == sel_trim
                || r.alias.as_deref() == Some(sel)
                || r.manifest_alias.as_deref() == Some(sel)
                || as_path.as_ref().is_some_and(|p| loaded.workspace.join(&r.root).canonicalize().ok().as_ref() == Some(p))
        })
        .collect();
    if found.is_empty() {
        let names: Vec<String> = roots.iter().map(root_names).collect();
        return Err(failed(format!("no Terraform root `{sel}` in this project (roots: {})", names.join(", "))));
    }
    Ok(found)
}

fn one_root<'a>(loaded: &'a Loaded, selector: Option<&str>) -> Result<&'a RootRead> {
    let roots = select(loaded, selector)?;
    if roots.len() > 1 {
        let names: Vec<String> = roots.iter().map(|r| root_names(r)).collect();
        return Err(failed(format!("the project reads {} Terraform roots; pass --root (one of: {})", roots.len(), names.join(", "))));
    }
    Ok(roots[0])
}

fn now_rfc3339() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn requested_name(r: Requested) -> &'static str {
    match r {
        Requested::Source => "source",
        Requested::Plan => "plan",
        Requested::State => "state",
    }
}

fn kind_name(k: CaptureKind) -> &'static str {
    match k {
        CaptureKind::Plan => "plan",
        CaptureKind::State => "state",
        CaptureKind::Outputs => "outputs",
    }
}

/// The serialised (camelCase) name of a unit enum value.
fn wire_name<T: serde::Serialize>(t: &T) -> String {
    serde_json::to_value(t).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

fn state_name(s: EvidenceStateName) -> String {
    wire_name(&s)
}

fn lock_path(project: &Path) -> PathBuf {
    project.join(tf::EVIDENCE_LOCK)
}

/// The lock on disk; a lock of another format is refused (`AIN445`), never overwritten.
fn read_lock(project: &Path) -> Result<Option<EvidenceLock>> {
    let path = lock_path(project);
    match std::fs::read(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
        Ok(bytes) => match serde_json::from_slice::<EvidenceLock>(&bytes) {
            Ok(lock) if lock.format == evidence::LOCK_FORMAT => Ok(Some(lock)),
            _ => Err(failed(format!(
                "AIN445: Evidence or lock format is not supported by this CLI: `{}` is not `{}`; nothing was written",
                tf::EVIDENCE_LOCK,
                evidence::LOCK_FORMAT
            ))),
        },
    }
}

// ---------------------------------------------------------------------------
// Capture

/// The child's extra environment pairs and their names (values never printed).
pub type ChildEnv = (Vec<(String, String)>, Vec<String>);

/// The child's credential environment (TF7, contract §4.3): `--pass-env`
/// names, then (unless `no_defaults`) [`DEFAULT_ENV`] and every `TF_VAR_*`
/// set in `caller`, plus the AWS shared files and the gcloud application
/// default credentials found under `home` when their variables are unset.
/// Returns the pairs and the names, sorted. Values are never printed.
pub fn child_env(
    caller: &BTreeMap<String, String>,
    pass: &[String],
    no_defaults: bool,
    home: Option<&Path>,
) -> Result<ChildEnv> {
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    for name in pass {
        let valid = !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid {
            bail!("--pass-env `{name}` is not an environment variable name");
        }
        if RESERVED_ENV.contains(&name.as_str()) || name.starts_with("TF_CLI_ARGS") {
            bail!("--pass-env `{name}` is refused: the capture sets it to isolate OpenTofu");
        }
        match caller.get(name) {
            Some(v) => {
                env.insert(name.clone(), v.clone());
            }
            None => eprintln!("note: --pass-env {name} is not set; nothing passed"),
        }
    }
    if !no_defaults {
        for (k, v) in caller {
            if DEFAULT_ENV.contains(&k.as_str()) || (k.starts_with("TF_VAR_") && k.len() > 7) {
                env.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
        if let Some(home) = home {
            let files = [
                ("AWS_SHARED_CREDENTIALS_FILE", home.join(".aws/credentials")),
                ("AWS_CONFIG_FILE", home.join(".aws/config")),
                ("GOOGLE_APPLICATION_CREDENTIALS", home.join(".config/gcloud/application_default_credentials.json")),
            ];
            for (var, path) in files {
                if !env.contains_key(var) && path.is_file() {
                    env.insert(var.to_string(), path.display().to_string());
                }
            }
        }
    }
    let names = env.keys().cloned().collect();
    Ok((env.into_iter().collect(), names))
}

fn platform() -> Option<&'static str> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "linux" => "linux",
        _ => return None,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        _ => return None,
    };
    MANAGED_TOFU_SHA256.iter().map(|(p, _)| *p).find(|p| *p == format!("{os}-{arch}"))
}

fn file_sha256(path: &Path) -> Option<String> {
    std::fs::read(path).ok().map(|b| sha256_hex(&b))
}

/// The managed OpenTofu, installed by the engine installer: lookup roots of
/// part 70 §2.1 (`$AXIOM_INFRA_ENGINE_DIR`, the executable's `engines/`,
/// `../share/axiom/engines/`, `~/.axiom/engines/`), each holding
/// `opentofu/1.13.11/bin/tofu` with the pinned digest. Never downloaded.
pub(crate) fn managed_tofu() -> Result<PathBuf> {
    let mut roots: Vec<PathBuf> = vec![];
    if let Some(dir) = std::env::var_os("AXIOM_INFRA_ENGINE_DIR").map(PathBuf::from).filter(|p| p.is_absolute()) {
        roots.push(dir);
    }
    if let Some(parent) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
        roots.push(parent.join("engines"));
        roots.push(parent.join("../share/axiom/engines"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home).join(".axiom/engines"));
    }
    let want = platform().and_then(|p| MANAGED_TOFU_SHA256.iter().find(|(q, _)| *q == p).map(|(_, d)| *d));
    let Some(want) = want else {
        bail!("the managed OpenTofu has no build for this platform; pass --tool <path to tofu>");
    };
    for root in &roots {
        let bin = root.join("opentofu").join(MANAGED_TOFU_VERSION).join("bin/tofu");
        if bin.is_file() {
            if file_sha256(&bin).as_deref() == Some(want) {
                return Ok(bin);
            }
            eprintln!("note: {} does not match the pinned OpenTofu {MANAGED_TOFU_VERSION} digest; skipped", bin.display());
        }
    }
    Err(failed(format!(
        "the managed OpenTofu {MANAGED_TOFU_VERSION} is not installed (looked under {}); install the infrastructure engines, or pass --tool <path to tofu or terraform>",
        roots.iter().map(|r| r.display().to_string()).collect::<Vec<_>>().join(", ")
    )))
}

/// A private (0700) scratch directory for the runner, under the CLI's
/// temporary directory.
fn scratch_dir() -> Result<PathBuf> {
    // Short: OpenTofu providers put their Unix sockets below it (104-byte limit on macOS).
    let dir = std::env::temp_dir().join("axiom-tfc");
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

/// `--var-file` paths as workspace-relative digests, with the root's
/// automatic var files the reader also read (OpenTofu loads them too).
fn declared_var_files(loaded: &Loaded, read: &RootRead, given: &[PathBuf]) -> Result<(Vec<FileDigest>, Vec<PathBuf>)> {
    let workspace = loaded.workspace.canonicalize().unwrap_or_else(|_| loaded.workspace.clone());
    let mut out: Vec<FileDigest> = read
        .ir
        .inputs
        .var_files
        .iter()
        .filter(|d| {
            d.path.rsplit_once('/').map(|(dir, name)| {
                dir == read.root
                    && (name == "terraform.tfvars"
                        || name == "terraform.tfvars.json"
                        || name.ends_with(".auto.tfvars")
                        || name.ends_with(".auto.tfvars.json"))
            }) == Some(true)
        })
        .cloned()
        .collect();
    let mut absolute = vec![];
    for f in given {
        let real = f.canonicalize().with_context(|| format!("--var-file {}", f.display()))?;
        let Ok(rel) = real.strip_prefix(&workspace) else {
            return Err(failed(format!("AIN401: var file {} is outside the workspace {}", f.display(), workspace.display())));
        };
        let bytes = std::fs::read(&real).with_context(|| format!("read {}", real.display()))?;
        let path = rel.to_string_lossy().replace('\\', "/");
        if !out.iter().any(|d| d.path == path) {
            out.push(FileDigest { path, sha256: sha256_hex(&bytes) });
        }
        absolute.push(real);
    }
    out.sort();
    Ok((out, absolute))
}

fn read_json_input(path: &Path) -> Result<Vec<u8>> {
    let meta = std::fs::metadata(path).with_context(|| format!("--from-json {}", path.display()))?;
    if meta.len() > evidence::MAX_INPUT_BYTES as u64 {
        return Err(failed(format!("AIN458: Input JSON exceeds 256 MiB ({})", path.display())));
    }
    std::fs::read(path).with_context(|| format!("read {}", path.display()))
}

fn declared_tool(tool: Option<&str>, version: Option<&str>) -> Result<ToolId> {
    match tool {
        None => {
            if version.is_some() {
                bail!("--tool-version needs --tool opentofu|terraform");
            }
            Ok(ToolId::unidentified())
        }
        Some("opentofu") => Ok(ToolId::declared(ToolName::Opentofu, version.map(str::to_string))),
        Some("terraform") => Ok(ToolId::declared(ToolName::Terraform, version.map(str::to_string))),
        Some(other) => bail!("with --from-json, --tool is `opentofu` or `terraform` (got `{other}`)"),
    }
}

#[cfg(debug_assertions)]
fn test_crash_after_evidence() -> bool {
    std::env::var_os("AXIOM_TEST_TF_CAPTURE_CRASH_AFTER_EVIDENCE").is_some()
}

#[cfg(not(debug_assertions))]
fn test_crash_after_evidence() -> bool {
    false
}

/// Write `bytes` to `path`: a temporary file in the same directory,
/// fsync, rename, then fsync the directory.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("evidence path has no parent")?;
    std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    if path.is_symlink() || path.is_dir() {
        bail!("Output must be a regular file: {}", path.display());
    }
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o644))?;
    }
    tmp.persist(path).map_err(|e| e.error).with_context(|| format!("write {}", path.display()))?;
    if let Ok(d) = std::fs::File::open(parent) {
        let _ = d.sync_all();
    }
    Ok(())
}

const GITIGNORE: &str = "# Written by `axiom infra import capture --no-commit-evidence`.\nevidence.json\n";

fn capture(c: &CaptureArgs, start: &Path, entry: Option<&str>, as_json: bool) -> Result<()> {
    let loaded = load(start, entry)?;
    let read = one_root(&loaded, c.root.as_deref())?;
    let project = std::path::absolute(&loaded.compiled.root)?;
    let root_dir = loaded.workspace.join(&read.root);
    if !root_dir.is_dir() {
        return Err(failed(format!("AIN400: Terraform root {} is not a directory", root_dir.display())));
    }
    let now = now_rfc3339();
    let (var_digests, var_abs) = declared_var_files(&loaded, read, &c.var_files)?;
    let mut notes: Vec<Finding> = vec![];
    let mut passed_env: Vec<String> = vec![];
    // --- the capture: nothing is written before the evidence is assembled.
    let (sanitized, binary_sha256, var_files, config_check): (Sanitized, Option<String>, VarFiles, Option<String>) =
        if let Some(path) = &c.from_json {
            let kind: CaptureKind = c.kind.context("--from-json needs --kind")?.into();
            let tool = declared_tool(c.tool.as_deref(), c.tool_version.as_deref())?;
            let bytes = read_json_input(path)?;
            let opts = CaptureOptions { tool, captured_at: now.clone(), workspace: None, mutations: Mutations::default() };
            // S4 (IF16 TD-13): the bundled catalogs for the provider versions
            // the root's lock file pins; schema-sensitive values are withheld.
            let lock = std::fs::read_to_string(loaded.workspace.join(&read.root).join(".terraform.lock.hcl")).unwrap_or_default();
            let schemas = axiom_terraform::catalog::Schemas::bundled_for_lock(&lock);
            let s = evidence::sanitize_with(&bytes, kind, &opts, &schemas).map_err(|f| finding_error(&f))?;
            drop(bytes);
            let mut config_check = None;
            if kind == CaptureKind::Plan {
                let drift = evidence::config_drift(&read.ir, &s.capture);
                if !drift.is_empty() {
                    if !c.allow_config_drift {
                        return Err(failed(format!(
                            "AIN457: The JSON's configuration does not match the current source ({} addresses differ: {}); pass --allow-config-drift to accept. Nothing was written",
                            drift.len(),
                            drift.join(", ")
                        )));
                    }
                    config_check = Some("overridden".to_string());
                }
            }
            let var_files = if c.var_files.is_empty() { VarFiles::Undeclared(Undeclared {}) } else { VarFiles::Declared(var_digests.clone()) };
            (s, None, var_files, config_check)
        } else {
            let kind = if c.plan {
                CaptureKind::Plan
            } else if c.state {
                CaptureKind::State
            } else {
                CaptureKind::Outputs
            };
            let (tool, identified_by) = match &c.tool {
                Some(p) => {
                    let p = PathBuf::from(p);
                    if !p.is_file() {
                        return Err(failed(format!("--tool {}: no such file (Axiom never downloads `terraform`; AIN491)", p.display())));
                    }
                    (p, IdentifiedBy::UserBinary)
                }
                None => (managed_tofu()?, IdentifiedBy::ManagedEngine),
            };
            let caller: BTreeMap<String, String> =
                std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect();
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let (extra_env, names) = child_env(&caller, &c.pass_env, c.no_default_env, home.as_deref())?;
            passed_env = names;
            let run = CaptureRun {
                tool,
                identified_by,
                root_dir: root_dir.clone(),
                scratch: scratch_dir()?,
                var_files: var_abs,
                workspace: c.workspace.clone(),
                captured_at: now.clone(),
                extra_env,
            };
            let one = runner::capture(&run, kind).map_err(|f| finding_error(&f))?;
            (one.capture, Some(one.binary_sha256), VarFiles::Declared(var_digests.clone()), None)
        };
    let kind = sanitized.capture.kind;
    notes.extend(sanitized.findings.iter().cloned());
    if kind == CaptureKind::State {
        let undeclared = evidence::undeclared_in_state(&read.ir, &sanitized.capture);
        if !undeclared.is_empty() {
            notes.push(
                Finding::new(
                    axiom_terraform::Code::EvidenceDisagrees,
                    format!("{} state addresses are not declared in the current source: {}", undeclared.len(), undeclared.join(", ")),
                )
                .severity(Severity::Warning),
            );
        }
    }
    // --- previous evidence: other kinds are kept only while still fresh
    // against the current source with the same var files and workspace.
    let lock = read_lock(&project)?;
    let evidence_rel = evidence::evidence_path(&read.root);
    let evidence_file = project.join(&evidence_rel);
    let previous_bytes = std::fs::read(&evidence_file).ok();
    let previous_entry: Option<&LockEntry> = lock.as_ref().and_then(|l| l.entry(&read.root));
    let previous_any: Option<Evidence> = previous_bytes.as_deref().and_then(|b| serde_json::from_slice(b).ok());
    if kind == CaptureKind::State {
        if let Some(f) = evidence::lineage_change(previous_any.as_ref(), &sanitized.capture) {
            notes.push(f);
        }
    }
    let workspace_name = c.workspace.clone().unwrap_or_else(|| "default".into());
    let (prev_status, prev_ev) = evidence::evidence_status(previous_entry, previous_bytes.as_deref(), &read.ir, &now, i64::MAX);
    let keep_ok = prev_status.state == EvidenceStateName::Fresh
        && previous_entry.is_some_and(|e| e.var_files == var_files && e.workspace == workspace_name);
    let kept: Vec<evidence::Capture> = if keep_ok {
        prev_ev.map(|e| e.captures.into_iter().filter(|x| x.kind != kind).collect()).unwrap_or_default()
    } else {
        vec![]
    };
    let dropped: Vec<&'static str> = previous_any
        .as_ref()
        .map(|e| e.captures.iter().filter(|x| x.kind != kind && !kept.iter().any(|k| k.kind == x.kind)).map(|x| kind_name(x.kind)).collect())
        .unwrap_or_default();
    let kept_kinds: Vec<CaptureKind> = kept.iter().map(|k| k.kind).collect();
    let withheld = sanitized.capture.sanitizer.clone();
    let tool = sanitized.capture.tool.clone();
    let (ev, bytes) = evidence::assemble_with(&read.root, kept, vec![sanitized]).map_err(|f| finding_error(&f))?;
    // --- the lock entry.
    let mut entry = evidence::lock_entry(&read.ir, &ev, &bytes, var_files, binary_sha256, !c.no_commit_evidence);
    entry.workspace = workspace_name;
    entry.config_check = config_check;
    if let Some(prev) = previous_entry {
        for lc in entry.captures.iter_mut().filter(|lc| kept_kinds.contains(&lc.kind)) {
            if let Some(old) = prev.captures.iter().find(|p| p.kind == lc.kind) {
                *lc = old.clone();
            }
        }
    }
    let mut lock = lock.unwrap_or_default();
    lock.upsert(entry);
    // --- write: evidence first, then the lock (a crash between leaves `invalid`).
    let gitignore = evidence_file.with_file_name(".gitignore");
    write_atomic(&evidence_file, &bytes)?;
    if c.no_commit_evidence {
        write_atomic(&gitignore, GITIGNORE.as_bytes())?;
    } else if std::fs::read_to_string(&gitignore).ok().as_deref() == Some(GITIGNORE) {
        let _ = std::fs::remove_file(&gitignore);
    }
    if test_crash_after_evidence() {
        std::process::exit(101);
    }
    write_atomic(&lock_path(&project), &lock.canonical_bytes())?;
    // --- summary (names and counts only).
    let by_reason: Vec<String> = withheld.by_reason.iter().map(|r| format!("{}: {}", wire_name(&r.reason), r.count)).collect();
    if as_json {
        let doc = json!({
            "root": read.root,
            "kind": kind_name(kind),
            "tool": tool,
            "evidence": evidence_file,
            "lock": lock_path(&project),
            "committed": !c.no_commit_evidence,
            "withheld": withheld.withheld,
            "byReason": withheld.by_reason,
            "canary": withheld.canary,
            "passedEnv": passed_env,
            "keptCaptures": kept_kinds.iter().map(|k| kind_name(*k)).collect::<Vec<_>>(),
            "droppedCaptures": dropped,
            "findings": notes,
        });
        out(format_args!("{doc}\n"))?;
    } else {
        let tool_text = match &tool.version {
            Some(v) if tool.name != ToolName::Unidentified => format!("{} {v}", wire_name(&tool.name)),
            _ => wire_name(&tool.name),
        };
        let mut text = format!("Captured {} evidence for `{}` with {tool_text}\n", kind_name(kind), read.root);
        text.push_str(&format!("  withheld: {} ({}); canary {}\n", withheld.withheld, if by_reason.is_empty() { "none".into() } else { by_reason.join(", ") }, withheld.canary));
        if c.from_json.is_none() {
            text.push_str(&format!("  environment passed: {}\n", if passed_env.is_empty() { "none".to_string() } else { passed_env.join(", ") }));
        }
        if !kept_kinds.is_empty() {
            text.push_str(&format!("  kept: {}\n", kept_kinds.iter().map(|k| kind_name(*k)).collect::<Vec<_>>().join(", ")));
        }
        if !dropped.is_empty() {
            text.push_str(&format!("  dropped (no longer fresh): {}\n", dropped.join(", ")));
        }
        text.push_str(&format!("  wrote {}{}\n", evidence_file.display(), if c.no_commit_evidence { " (git-ignored)" } else { "" }));
        text.push_str(&format!("  wrote {}\n", lock_path(&project).display()));
        for f in &notes {
            let sev = match f.severity {
                Severity::Error => "error",
                Severity::Warning => "warning",
                Severity::Info => "info",
            };
            text.push_str(&format!("{sev}[{}]: {}\n", f.code, f.message));
        }
        out(text)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Status

fn status(start: &Path, entry: Option<&str>, selector: Option<&str>, as_json: bool) -> Result<()> {
    let loaded = load(start, entry)?;
    let roots = select(&loaded, selector)?;
    let project = std::path::absolute(&loaded.compiled.root)?;
    let lock_text = loaded.compiled.input.files.get(tf::EVIDENCE_LOCK);
    let lock: Option<EvidenceLock> = lock_text.and_then(|t| serde_json::from_str::<EvidenceLock>(t).ok()).filter(|l| l.format == evidence::LOCK_FORMAT);
    let lock_bad = lock_text.is_some() && lock.is_none();
    let now = now_rfc3339();
    let today = evidence::rfc3339_days(&now).unwrap_or(0);
    let mut rows = vec![];
    let mut all_usable = true;
    let mut text = String::new();
    for r in roots {
        let entry = lock.as_ref().and_then(|l| l.entry(&r.root));
        let bytes = loaded.compiled.input.files.get(&evidence::evidence_path(&r.root)).map(|t| t.as_bytes().to_vec());
        let (mut st, ev) = evidence::evidence_status(entry, bytes.as_deref(), &r.ir, &now, MAX_AGE_DAYS);
        if lock_bad {
            st = evidence::EvidenceStatus { state: EvidenceStateName::Invalid, flags: vec![], reasons: vec!["lockFormat".into()] };
        }
        let (_, findings) = evidence::decide_tier(r.requested, &r.root, &st, ev.as_ref());
        let usable = !lock_bad && !findings.iter().any(Finding::is_error);
        all_usable &= usable;
        let captures: Vec<Value> = entry
            .map(|e| {
                e.captures
                    .iter()
                    .map(|c| {
                        json!({
                            "kind": kind_name(c.kind),
                            "tier": c.tier,
                            "capturedAt": c.captured_at,
                            "ageDays": evidence::rfc3339_days(&c.captured_at).map(|d| today - d),
                            "tool": {"name": c.tool.name, "version": c.tool.version, "identifiedBy": c.tool.identified_by},
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let state = state_name(st.state);
        let label = if st.flags.is_empty() { state.clone() } else { format!("{state} ({})", st.flags.join(", ")) };
        text.push_str(&format!(
            "{}  {label}{}  requested: {}{}\n",
            r.root,
            if st.reasons.is_empty() { String::new() } else { format!(": {} changed", st.reasons.join(", ")) },
            requested_name(r.requested),
            if usable { "" } else { "  (unusable)" }
        ));
        if let Some(e) = entry {
            for c in &e.captures {
                let age = evidence::rfc3339_days(&c.captured_at).map(|d| format!("{} days", today - d)).unwrap_or_default();
                text.push_str(&format!("  {}  captured {} ({age})\n", kind_name(c.kind), c.captured_at));
            }
        }
        for f in &findings {
            text.push_str(&format!("  {}[{}]: {}\n", if f.is_error() { "error" } else { "warning" }, f.code, f.message));
        }
        rows.push(json!({
            "root": r.root,
            "dir": r.dir,
            "alias": r.alias,
            "requested": requested_name(r.requested),
            "state": state,
            "flags": st.flags,
            "reasons": st.reasons,
            "usable": usable,
            "evidence": project.join(evidence::evidence_path(&r.root)),
            "captures": captures,
            "findings": findings,
        }));
    }
    if as_json {
        out(format_args!("{}\n", json!({"usable": all_usable, "roots": rows})))?;
    } else {
        out(text)?;
    }
    if !all_usable {
        return Err(failed("a requested Terraform evidence tier cannot be used; run `axiom infra import capture`"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Report

fn report(start: &Path, entry: Option<&str>, selector: Option<&str>, as_json: bool) -> Result<()> {
    let loaded = load(start, entry)?;
    let roots: Vec<RootRead> = select(&loaded, selector)?.into_iter().cloned().collect();
    let report = tf::report(&roots);
    let report = super::infra_import_grants::with_grants(&loaded.compiled.root, loaded.compiled.output.plan.as_ref(), &roots, report)?;
    if as_json {
        out(format_args!("{}\n", String::from_utf8_lossy(&report.canonical_bytes())))?;
        return Ok(());
    }
    let mut text = String::new();
    for r in &report.roots {
        let c = &r.counts;
        let state = state_name(r.evidence_state.state);
        text.push_str(&format!("{}  tier {}, evidence {state}\n", r.root, wire_name(&r.tier)));
        text.push_str(&format!(
            "  resources {}  decided: strict {}, with defaults {}  conditional {}\n",
            c.resources, c.decided_strict, c.decided_with_defaults, c.conditional
        ));
        text.push_str(&format!(
            "  promoted {}  promotable {}  blocked {}  unpromoted {}  opaque modules {}  unsupported {}\n",
            c.promoted, c.promotable, c.blocked, c.unpromoted, c.opaque_modules, c.unsupported_features
        ));
        for t in &r.by_type {
            text.push_str(&format!("    {:<48} {:>4}  {}{}\n", t.ty, t.count, t.result, t.kind.as_ref().map(|k| format!(" → {k}")).unwrap_or_default()));
        }
        text.push_str(&super::infra_import_grants::root_line(r));
    }
    let t = &report.totals;
    text.push_str(&format!(
        "{} root{}, {} resources, {} types; strict {}, with defaults {}, conditional {}\n",
        t.roots,
        if t.roots == 1 { "" } else { "s" },
        t.resources,
        t.types,
        t.decided_strict,
        t.decided_with_defaults,
        t.conditional
    ));
    text.push_str(&super::infra_import_grants::tail_text());
    out(text)
}

// ---------------------------------------------------------------------------
// Convert

/// `to` relative to the directory `from` (both absolute, `/`-separated in
/// the result): `../../infra/core`.
pub fn relative_to(from: &Path, to: &Path) -> String {
    use std::path::Component;
    let a: Vec<Component> = from.components().collect();
    let b: Vec<Component> = to.components().collect();
    let common = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut parts: Vec<String> = vec!["..".to_string(); a.len() - common];
    parts.extend(b[common..].iter().map(|c| c.as_os_str().to_string_lossy().into_owned()));
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

/// An absolute, lexically normalised path (no `.`/`..`), following
/// symlinks of the part that exists.
fn normalised(path: &Path) -> Result<PathBuf> {
    let abs = std::path::absolute(path).with_context(|| format!("resolve {}", path.display()))?;
    // Canonicalise the longest existing ancestor, then append the rest.
    let mut existing = abs.clone();
    let mut rest = vec![];
    while !existing.exists() {
        match (existing.file_name().map(|n| n.to_os_string()), existing.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent.to_path_buf();
            }
            _ => break,
        }
    }
    let mut out = existing.canonicalize().unwrap_or(existing);
    for name in rest.into_iter().rev() {
        out.push(name);
    }
    Ok(out)
}

/// Whether a workspace-relative var file is one OpenTofu loads by itself
/// from the root (`terraform.tfvars`, `*.auto.tfvars[.json]`).
fn automatic_var_file(root: &str, path: &str) -> bool {
    path.rsplit_once('/').is_some_and(|(dir, name)| {
        dir == root
            && (name == "terraform.tfvars" || name == "terraform.tfvars.json" || name.ends_with(".auto.tfvars") || name.ends_with(".auto.tfvars.json"))
    })
}

/// `axiom infra import convert`: one Terraform root → a new draft project
/// (IF16 TD-11). Writes only into a new or empty `--out`.
fn convert(c: &ConvertArgs, start: &Path, entry: Option<&str>, as_json: bool) -> Result<()> {
    use axiom_terraform::convert::{self as cv, Evidence as DraftTier, Options, Outcome};
    let loaded = load(start, entry)?;
    let read = one_root(&loaded, c.from.as_deref())?.clone();
    // The report `axiom infra import report --root <it>` prints, byte for byte.
    let report = tf::report(std::slice::from_ref(&read));
    let report = super::infra_import_grants::with_grants(&loaded.compiled.root, loaded.compiled.output.plan.as_ref(), std::slice::from_ref(&read), report)?;
    let out_dir = normalised(&c.out)?;
    let shown = c.out.display().to_string();
    if out_dir.exists() && !out_dir.is_dir() {
        return Err(failed(format!("`--out {shown}` is a file; convert writes a new draft only into a new or empty directory")));
    }
    let entries: Vec<String> = match std::fs::read_dir(&out_dir) {
        Ok(d) => d.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect(),
        Err(_) => vec![],
    };
    if let Some(why) = cv::out_dir_refusal(&shown, &entries) {
        return Err(failed(why));
    }
    let workspace = normalised(&loaded.workspace)?;
    let project_root = normalised(&loaded.compiled.root)?;
    if !out_dir.starts_with(&workspace) {
        return Err(failed(format!(
            "AIN401: `--out {shown}` is outside the workspace {}; the draft must read the Terraform root from inside it",
            workspace.display()
        )));
    }
    let evidence = match read.requested {
        Requested::Source => DraftTier::Source,
        Requested::Plan => DraftTier::Plan,
        Requested::State => DraftTier::State,
    };
    let vars: Vec<String> = read
        .ir
        .inputs
        .var_files
        .iter()
        .filter(|d| !automatic_var_file(&read.root, &d.path))
        .map(|d| relative_to(&out_dir, &workspace.join(&d.path)))
        .collect();
    let project_id = match &c.project_id {
        Some(id) => id.clone(),
        None => match loaded.compiled.output.plan.as_ref() {
            Some(p) => format!("{}.draft", p.namespace),
            None => "converted.draft".to_string(),
        },
    };
    let options = Options {
        project_id,
        amends: relative_to(&out_dir, &workspace.join(&read.root)),
        evidence,
        vars,
        provider_released: acore::infrastructure::catalog::provider_kind_released,
    };
    let draft = cv::convert(&read.ir, &report, &options, None);
    std::fs::create_dir_all(&out_dir).with_context(|| format!("create {}", out_dir.display()))?;
    let mut written = vec![];
    for (name, bytes) in &draft.files {
        let path = out_dir.join(name);
        write_atomic(&path, bytes)?;
        written.push(path);
    }
    // A tier above `source` reads evidence through the lock beside the
    // manifest; the evidence itself is workspace-keyed and shared.
    let mut lock_copied = None;
    if evidence != DraftTier::Source {
        let from = lock_path(&project_root);
        match std::fs::read(&from) {
            Ok(bytes) => {
                let to = lock_path(&out_dir);
                write_atomic(&to, &bytes)?;
                written.push(to.clone());
                lock_copied = Some(to);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("note: {} has no evidence lock; the draft reads `{}` evidence only after `axiom infra import capture` in it", project_root.display(), evidence.member());
            }
            Err(e) => return Err(e).with_context(|| format!("read {}", from.display())),
        }
    }
    let (promoted, secrets, external) = (draft.count(Outcome::Promoted), draft.count(Outcome::NeedsPurpose), draft.count(Outcome::External));
    if as_json {
        let decisions: Vec<Value> = draft
            .entries
            .iter()
            .map(|e| {
                json!({"address": e.address, "type": e.ty, "kind": e.kind, "name": e.name,
                       "outcome": match e.outcome { Outcome::Promoted => "promoted", Outcome::NeedsPurpose => "needsPurpose", Outcome::External => "external" },
                       "result": e.result, "code": e.code, "reason": e.reason})
            })
            .collect();
        let doc = json!({
            "root": read.root, "out": out_dir, "projectId": options.project_id, "amends": options.amends,
            "evidence": evidence.member(), "vars": options.vars, "reportSha256": draft.report_sha256,
            "files": written, "evidenceLock": lock_copied,
            "counts": {"promoted": promoted, "needsPurpose": secrets, "external": external},
            "decisions": decisions,
        });
        return out(format_args!("{}\n", serde_json::to_string_pretty(&doc)?));
    }
    let mut text = format!("Draft of {} written to {}\n", read.root, out_dir.display());
    text.push_str(&format!("  promoted {promoted}  secrets needing a purpose {secrets}  external (stay in Terraform) {external}\n"));
    text.push_str(&format!("  coverage report {} (sha256 {})\n", cv::REPORT_FILE, &draft.report_sha256[..12]));
    if let Some(l) = &lock_copied {
        text.push_str(&format!("  evidence lock copied to {}\n", l.display()));
    }
    if secrets > 0 {
        text.push_str(&format!("Next: set `purpose:` on the {secrets} secret(s) marked TODO, then `axiom infra check --project {}`\n", out_dir.display()));
    } else {
        text.push_str(&format!("Next: review the draft, then `axiom infra check --project {}`\n", out_dir.display()));
    }
    out(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths_climb_and_descend() {
        assert_eq!(relative_to(Path::new("/w/apps/draft"), Path::new("/w/infra/core")), "../../infra/core");
        assert_eq!(relative_to(Path::new("/w/apps"), Path::new("/w/apps/x.tfvars")), "x.tfvars");
        assert_eq!(relative_to(Path::new("/w"), Path::new("/w")), ".");
        assert!(automatic_var_file("infra/a", "infra/a/terraform.tfvars"));
        assert!(automatic_var_file("infra/a", "infra/a/x.auto.tfvars.json"));
        assert!(!automatic_var_file("infra/a", "apps/s/prod.tfvars"));
    }

    fn caller(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn allowlist_passes_defaults_tf_vars_and_named_only() {
        let c = caller(&[
            ("AWS_ACCESS_KEY_ID", "a"),
            ("AWS_SECRET_ACCESS_KEY", "b"),
            ("TF_VAR_region", "eu"),
            ("TF_VAR_", "x"),
            ("GITHUB_TOKEN", "g"),
            ("MY_BACKEND", "m"),
            ("PATH", "/x"),
        ]);
        let (env, names) = child_env(&c, &["MY_BACKEND".into()], false, None).unwrap();
        assert_eq!(names, vec!["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "MY_BACKEND", "TF_VAR_region"]);
        assert!(!env.iter().any(|(k, _)| k == "GITHUB_TOKEN" || k == "PATH"));
        let (_, names) = child_env(&c, &[], true, None).unwrap();
        assert!(names.is_empty(), "--no-default-env passes nothing unnamed");
    }

    #[test]
    fn allowlist_refuses_isolation_variables() {
        let c = caller(&[("HOME", "/h"), ("TF_CLI_ARGS_plan", "-x")]);
        assert!(child_env(&c, &["HOME".into()], false, None).is_err());
        assert!(child_env(&c, &["TF_CLI_ARGS_plan".into()], false, None).is_err());
        assert!(child_env(&c, &["1BAD".into()], false, None).is_err());
        assert!(child_env(&c, &["A-B".into()], false, None).is_err());
    }

    #[test]
    fn allowlist_points_at_shared_credential_files() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".aws")).unwrap();
        std::fs::write(home.path().join(".aws/credentials"), "x").unwrap();
        let (env, names) = child_env(&BTreeMap::new(), &[], false, Some(home.path())).unwrap();
        assert_eq!(names, vec!["AWS_SHARED_CREDENTIALS_FILE"]);
        assert_eq!(env[0].1, home.path().join(".aws/credentials").display().to_string());
        let set = caller(&[("AWS_SHARED_CREDENTIALS_FILE", "/elsewhere")]);
        let (env, _) = child_env(&set, &[], false, Some(home.path())).unwrap();
        assert_eq!(env, vec![("AWS_SHARED_CREDENTIALS_FILE".to_string(), "/elsewhere".to_string())]);
        let (env, _) = child_env(&BTreeMap::new(), &[], true, Some(home.path())).unwrap();
        assert!(env.is_empty());
    }

    #[test]
    fn declared_tools() {
        assert_eq!(declared_tool(None, None).unwrap().name, ToolName::Unidentified);
        let t = declared_tool(Some("terraform"), Some("1.9.0")).unwrap();
        assert_eq!((t.name, t.version.as_deref(), t.identified_by), (ToolName::Terraform, Some("1.9.0"), IdentifiedBy::Declared));
        assert!(declared_tool(Some("tofu"), None).is_err());
        assert!(declared_tool(None, Some("1")).is_err());
    }

    /// Contract §4.4 obligation 4: the CLI never constructs an applying capture.
    #[test]
    fn the_cli_never_applies() {
        let src = include_str!("infra_import.rs");
        let forbidden = ["apply_for", "_state: true"].concat();
        assert!(!src.contains(&forbidden));
        assert!(!src.contains(&["\"app", "ly\""].concat()));
    }
}
