//! The link step on disk (IF2 design contract §2.3, DC2-5 to DC2-9; part 50
//! §3 and §5): `axiom infra link`, `axiom infra lock`, and the link that
//! `axiom run` and `axiom server deployment` perform for a backend that
//! imports an infrastructure package.
//!
//! The link itself is axiom-lib's pure `infrastructure::link::link`; this
//! module finds the projects, runs the development builds, reads the inputs
//! and writes the outputs. Every generated file is owner read/write only,
//! its folders owner-only, and a link that fails writes nothing.
//!
//! Development build order: the infrastructure project first (the backend's
//! compiler reads its contract package and lock entry), then the backend
//! (`backend::build_to`), then the link. Database projects are compiled in
//! memory from the schema sources the backend's storage mappings name, for
//! `AIN305`; their artifacts are not written here.
use super::infra::{self, Compiled};
use anyhow::{anyhow, bail, Context, Result};
use axiom_lib::backend::{Deployment, ServerPlan};
use axiom_lib::contract::AxiomFile;
use axiom_lib::database::DatabaseContractIR;
use axiom_lib::deps_manifest::{parse_axiom_deps_v2, AxiomDepsManifestV2, INFRASTRUCTURE_CONTRACT_TYPE};
use axiom_lib::infrastructure::link::record::{BindingVia, ConfigurationSource, Generated, TargetClass};
use axiom_lib::infrastructure::link::{
    self, Approval, BackendInput, HostedEgress, LinkDiagnostic, LinkOutput, LinkRecord, LinkSeverity, SiblingInput,
    WorkloadSelector, IMPLICIT_DEV_WORKLOAD,
};
use axiom_lib::infrastructure::outputs::Outputs;
use axiom_lib::infrastructure::projects_lock::{LockedProject, LockedProjectKind, ProjectDigests, ProjectsLock};
use axiom_lib::infrastructure::{InfrastructureContractIR, Mode, Plan, Sha256Digest, TypedValue, PROJECTS_LOCK_FORMAT};
use axiom_lib::package::PackageKind;
use axiom_lib::package_resolver::{read_package_lock, resolve_package_manifest, write_package_lock, LockedPackage};
use clap::ValueEnum;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const MANIFEST: &str = "AxiomDeps.toml";
const PACKAGE_LOCK: &str = ".axiom/AxiomPackages.lock";
const PROJECTS_LOCK: &str = ".axiom/AxiomProjects.lock";
const BACKEND_ARTIFACT: &str = ".axiom/contracts/backend.axiom";
const DATABASE_ARTIFACT: &str = ".axiom/contracts/database.axiom";
const BACKEND_ENTRY: &str = "main.acore";

/// Whether the development host (`axiom run`) constructs `provider`. The
/// set is the runtime's own (`axiom_server::providers::native_host_providers`:
/// its fixed providers and the cloud families that have a core). A provider
/// outside it is refused before start with `AIN362` (DC2-7).
pub fn development_host_provides(provider: &str) -> bool {
    axiom_server::providers::native_host_providers().contains(provider)
}

/// `--target` of `axiom infra link` and `axiom server deployment`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum LinkTarget {
    /// `axiom run` against an emulated environment.
    Development,
    /// `axiom server run` with a local PostgreSQL database.
    LocalPostgres,
    /// Hosted on Axiom.
    Hosted,
    /// A `workload(runtime: worker)` on local workerd (IF13 DC13-12): native
    /// Cloudflare bindings and `worker-bindings.json`. A worker workload
    /// links with this class whatever `--target` says.
    Worker,
}

impl From<LinkTarget> for TargetClass {
    fn from(t: LinkTarget) -> Self {
        match t {
            LinkTarget::Development => TargetClass::Development,
            LinkTarget::LocalPostgres => TargetClass::LocalPostgres,
            LinkTarget::Hosted => TargetClass::Hosted,
            LinkTarget::Worker => TargetClass::Worker,
        }
    }
}

fn failed(message: impl Into<String>) -> anyhow::Error {
    super::auth::Exit { code: 1, message: message.into() }.into()
}

// ---------------------------------------------------------------------------
// Projects

/// The infrastructure project, compiled.
pub struct InfraProject {
    pub root: PathBuf,
    pub manifest: AxiomDepsManifestV2,
    pub plan: Plan,
    pub contract: InfrastructureContractIR,
    pub artifact_sha256: Sha256Digest,
    /// Terraform entries of the sandbox fidelity report (reference mode;
    /// empty without a Terraform root).
    pub terraform_fidelity: Vec<infra_model::fidelity::TerraformFidelity>,
    /// Driven Terraform roots' inputs (IF16): workspace, var files, TD-14 overrides.
    pub driven: super::infra_driven::DrivenInputs,
}

fn read_manifest(dir: &Path) -> Result<AxiomDepsManifestV2> {
    let path = dir.join(MANIFEST);
    let text = std::fs::read_to_string(&path).with_context(|| format!("Read {}", path.display()))?;
    parse_axiom_deps_v2(&text).with_context(|| format!("{} is not a valid manifest", path.display()))
}

/// Compile the infrastructure project at `root`. With `write`, its contract
/// package and plan are written (`axiom infra build`), as the development
/// sibling build of part 50 §5.3; otherwise nothing is written.
pub fn load_infra(root: &Path, write: bool) -> Result<InfraProject> {
    let (project, compiled) = compile_infra(root)?;
    if write {
        infra::build(&compiled, None, None)?;
    }
    Ok(project)
}

/// Compile the infrastructure project at `root` without writing anything;
/// the caller writes the build (`infra::build`) only once its checks pass
/// (a refusal such as `AIN112` leaves the tree unchanged).
fn compile_infra(root: &Path) -> Result<(InfraProject, Compiled)> {
    let compiled: Compiled = infra::compile_at(root, None)?;
    let (Some(plan), Some(contract), Some(package), 0) = (
        compiled.output.plan.clone(),
        compiled.output.contract.clone(),
        compiled.output.package_bytes.clone(),
        compiled.errors(),
    ) else {
        eprint!("{}", infra::render_diagnostics(&compiled.output.diagnostics, &compiled.input));
        return Err(failed(format!("AIN303: the infrastructure project {} does not compile", root.display())));
    };
    let terraform_fidelity = super::infra_engine::terraform_fidelity(&compiled.output.terraform, &plan);
    let project = InfraProject {
        manifest: read_manifest(&compiled.root)?,
        root: compiled.root.clone(),
        plan,
        contract,
        artifact_sha256: Sha256Digest::of(&package),
        terraform_fidelity,
        driven: super::infra_driven::DrivenInputs::from_compiled(&compiled),
    };
    Ok((project, compiled))
}

/// A backend's import of an infrastructure package.
#[derive(Clone, Debug)]
pub struct BackendImport {
    /// The backend project folder.
    pub backend_root: PathBuf,
    /// `[packages.<alias>]` alias in the backend manifest.
    pub package_alias: String,
    /// The infrastructure project folder the artifact lies in.
    pub infra_root: PathBuf,
}

/// The nearest folder at or above `start` holding `AxiomDeps.toml`.
pub fn owning_root(start: &Path) -> Option<PathBuf> {
    let start = std::path::absolute(start).ok()?;
    let dir = if start.is_dir() { start.as_path() } else { start.parent()? };
    dir.ancestors().find(|d| d.join(MANIFEST).is_file()).map(Path::to_path_buf)
}

/// The infrastructure package the backend at `backend_root` imports, if any.
/// More than one is refused: a workload links one infrastructure project.
pub fn backend_import(backend_root: &Path) -> Result<Option<BackendImport>> {
    let Ok(text) = std::fs::read_to_string(backend_root.join(MANIFEST)) else {
        return Ok(None);
    };
    let Ok(manifest) = parse_axiom_deps_v2(&text) else {
        // Unreadable manifests keep their existing error on the normal path.
        return Ok(None);
    };
    if manifest.contract_type.as_deref() != Some("backend") {
        return Ok(None);
    }
    let imports: Vec<_> = manifest.packages.iter().filter(|(_, p)| p.kind == PackageKind::Infrastructure).collect();
    let (alias, package) = match imports.as_slice() {
        [] => return Ok(None),
        [one] => *one,
        many => bail!(
            "AIN301: the backend imports {} infrastructure packages ({}); a backend links one infrastructure project",
            many.len(),
            many.iter().map(|(a, _)| a.as_str()).collect::<Vec<_>>().join(", ")
        ),
    };
    let artifact = backend_root.join(&package.artifact);
    let infra_root = std::path::absolute(&artifact)?
        .ancestors()
        .skip(1)
        .find(|d| {
            d.join(MANIFEST).is_file()
                && read_manifest(d).is_ok_and(|m| m.contract_type.as_deref() == Some(INFRASTRUCTURE_CONTRACT_TYPE))
        })
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            anyhow!(
                "AIN301: the artifact of infrastructure package `{alias}` ({}) is not inside an infrastructure project",
                package.artifact.display()
            )
        })?;
    Ok(Some(BackendImport {
        backend_root: backend_root.to_path_buf(),
        package_alias: alias.clone(),
        infra_root: infra_root.canonicalize()?,
    }))
}

/// Development sibling path (part 50 §5.3): after the infrastructure project
/// was rebuilt, rewrite the backend's lock entry for it when it changed,
/// and say so. Other lock entries are kept as they are.
pub fn refresh_lock(import: &BackendImport) -> Result<()> {
    let lock_path = import.backend_root.join(PACKAGE_LOCK);
    let resolved = resolve_package_manifest(&import.backend_root.join(MANIFEST))?;
    let Some(entry) = resolved.packages.get(&import.package_alias) else {
        bail!("AIN301: package `{}` did not resolve", import.package_alias);
    };
    let lock = match read_package_lock(&lock_path) {
        Ok(mut existing) => {
            if existing.packages.get(&import.package_alias) == Some(entry) {
                return Ok(());
            }
            existing.packages.insert(import.package_alias.clone(), entry.clone());
            existing
        }
        Err(_) => resolved.clone(),
    };
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    write_package_lock(&lock_path, &lock)?;
    eprintln!(
        "Updated {}: package `{}` → artifact sha256 {}",
        lock_path.display(),
        import.package_alias,
        entry.artifact_sha256
    );
    Ok(())
}

/// `--dry-run` writes nothing, so the backend compiles against the package
/// and lock already on disk: both must match the project as compiled now.
fn require_current_lock(import: &BackendImport, infra: &InfraProject) -> Result<()> {
    let expected = infra.artifact_sha256.to_hex();
    let current = read_package_lock(&import.backend_root.join(PACKAGE_LOCK))
        .ok()
        .and_then(|l| l.packages.get(&import.package_alias).cloned())
        .and_then(|entry| {
            let bytes = std::fs::read(import.backend_root.join(&entry.artifact)).ok()?;
            (entry.artifact_sha256 == expected && Sha256Digest::of(&bytes).to_hex() == expected).then_some(())
        });
    if current.is_none() {
        return Err(failed(format!(
            "AIN302: --dry-run links what is already built, and the infrastructure package or the lock entry `{}` of {} is missing or older than the project; run `axiom infra link` once without --dry-run",
            import.package_alias,
            import.backend_root.display()
        )));
    }
    Ok(())
}

/// `[projects.<alias>]` entries of `kind`, with absolute directories.
/// A sibling whose own manifest `type` differs from `kind` is `AIN303`.
fn projects_of_kind(infra: &InfraProject, kind: &str) -> Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    for (alias, project) in &infra.manifest.projects {
        if project.kind != kind {
            continue;
        }
        let dir = infra.root.join(&project.path);
        let dir = dir
            .canonicalize()
            .map_err(|_| anyhow!("AIN303: project `{alias}` ({}) does not exist", project.path))?;
        let found = read_manifest(&dir).ok().and_then(|m| m.contract_type);
        if found.as_deref() != Some(kind) {
            bail!(
                "AIN303: {} is not a {kind} project (its AxiomDeps.toml says type = {})",
                project.path,
                found.map(|t| format!("\"{t}\"")).unwrap_or_else(|| "nothing".into())
            );
        }
        out.push((alias.clone(), dir));
    }
    Ok(out)
}

/// The `[projects.<alias>]` alias of the backend at `backend_root`.
pub fn backend_alias(infra: &InfraProject, backend_root: &Path) -> Result<String> {
    let backend_root = backend_root.canonicalize()?;
    projects_of_kind(infra, "backend")?
        .into_iter()
        .find(|(_, dir)| *dir == backend_root)
        .map(|(alias, _)| alias)
        .ok_or_else(|| {
            anyhow!(
                "AIN306: {} has no [projects.<alias>] entry with kind = \"backend\" for {}; add one to its AxiomDeps.toml",
                infra.root.display(),
                backend_root.display()
            )
        })
}

/// A built backend.
pub struct BackendBuilt {
    pub root: PathBuf,
    /// Folder the storage `schema` paths are relative to (the entry's folder).
    pub source_dir: PathBuf,
    pub contract: AxiomFile,
    pub plan: ServerPlan,
    pub lock_entry: Option<LockedPackage>,
}

/// Read a built backend (`backend.axiom` and `backend.server.json`) and its
/// lock entry for the infrastructure package.
pub fn read_backend(root: &Path, source_dir: &Path, contract: &Path, plan: &Path, import: Option<&BackendImport>) -> Result<BackendBuilt> {
    let contract: AxiomFile = axiom_server::serve::read_json(contract, 16_777_216)?;
    let plan: ServerPlan = axiom_server::serve::read_json(plan, 16_777_216)?;
    let lock_entry = match import {
        Some(import) => read_package_lock(&root.join(PACKAGE_LOCK))
            .ok()
            .and_then(|l| l.packages.get(&import.package_alias).cloned()),
        None => None,
    };
    Ok(BackendBuilt { root: root.to_path_buf(), source_dir: source_dir.to_path_buf(), contract, plan, lock_entry })
}

/// Build the backend at `root` from `main.acore` into `out` (or its
/// `.axiom/contracts`), then read it. Without an entry, the backend's
/// existing artifacts are used.
async fn build_backend(root: &Path, import: &BackendImport, out: Option<&Path>) -> Result<BackendBuilt> {
    let entry = root.join(BACKEND_ENTRY);
    let artifact = out.map(Path::to_path_buf).unwrap_or_else(|| root.join(BACKEND_ARTIFACT));
    if entry.is_file() {
        super::backend::build_to(&entry, "default", None, None, &artifact)
            .await
            .map_err(|e| anyhow!("AIN303: the backend {} does not build: {e:#}", root.display()))?;
    } else if !artifact.is_file() {
        bail!(
            "AIN303: the backend {} has no {BACKEND_ENTRY} and no built contract; build it with `axiom build <entry>`",
            root.display()
        );
    }
    read_backend(root, root, &artifact, &artifact.with_extension("server.json"), Some(import))
}

// ---------------------------------------------------------------------------
// Selection

/// The environment to link: the one named, else the single emulated one.
pub fn select_environment(plan: &Plan, named: Option<&str>, flag: &str) -> Result<String> {
    let emulated: Vec<&str> =
        plan.environments.iter().filter(|e| e.mode == Mode::Emulated).map(|e| e.name.as_str()).collect();
    match named {
        Some(name) => {
            if plan.environments.iter().any(|e| e.name == name) {
                Ok(name.to_owned())
            } else {
                let all: Vec<&str> = plan.environments.iter().map(|e| e.name.as_str()).collect();
                bail!("AIN310: environment `{name}` is not declared in {} (declared: {})", plan.namespace, all.join(", "))
            }
        }
        None => match emulated.as_slice() {
            [one] => Ok((*one).to_owned()),
            [] => bail!(
                "AIN310: {} declares no emulated environment; declare `environment sandbox(mode: EnvironmentMode.emulated)`",
                plan.namespace
            ),
            many => bail!("AIN310: {} declares several emulated environments ({}); choose one with {flag}", plan.namespace, many.join(", ")),
        },
    }
}

fn is_emulated(plan: &Plan, environment: &str) -> bool {
    plan.environments.iter().any(|e| e.name == environment && e.mode == Mode::Emulated)
}

/// The workload `axiom run` links for `alias`: the declared one that runs it,
/// else the implicit development workload (DC2-9).
pub fn run_workload<'a>(plan: &'a Plan, alias: &'a str) -> WorkloadSelector<'a> {
    match plan.workloads.iter().find(|w| w.backend == alias) {
        Some(w) => WorkloadSelector::Declared(&w.id),
        None => WorkloadSelector::ImplicitDev { backend_alias: alias },
    }
}

/// Whether `selector` names a declared `workload(runtime: worker)`.
pub fn is_worker(plan: &Plan, selector: &WorkloadSelector<'_>) -> bool {
    use axiom_lib::infrastructure::enums::WorkloadRuntime;
    matches!(selector, WorkloadSelector::Declared(id) if plan.workloads.iter().any(|w| w.id == *id && w.runtime == WorkloadRuntime::Worker))
}

/// The target class a workload links with: a worker workload always links
/// as [`TargetClass::Worker`] (IF13 DC13-12); others keep `requested`.
pub fn effective_target(plan: &Plan, selector: &WorkloadSelector<'_>, requested: TargetClass) -> TargetClass {
    if is_worker(plan, selector) {
        TargetClass::Worker
    } else {
        requested
    }
}

/// W6 (IF13 §3.1): a worker workload in a live environment is `AIN360`
/// until hosted certification. Refused before anything else of a live
/// link, so the message names the target, not a missing approval.
fn refuse_live_worker(plan: &Plan, environment: &str, workload: &str) -> Result<()> {
    bail!(
        "AIN360: Workload \"{workload}\": target {} is unavailable in {environment} (hosted certification pending); link an emulated environment{}",
        axiom_lib::backend::worker_target(true).id,
        if plan.environments.iter().any(|e| e.mode == Mode::Emulated) { "" } else { " (this project declares none)" }
    )
}

fn workload_dir_name(selector: &WorkloadSelector<'_>) -> String {
    match selector {
        WorkloadSelector::Declared(id) => id.strip_prefix("workload.").unwrap_or(id).to_owned(),
        WorkloadSelector::ImplicitDev { .. } => IMPLICIT_DEV_WORKLOAD.to_owned(),
    }
}

/// DC10-18 (INT10): `AXINFRA_LINK_HOST_MISMATCH`. Each declared workload's
/// link record for `environment` (`<env>/<workload>/link.json`) pins the
/// infrastructure plan it was linked against (`infrastructure.planSha256`);
/// the environment's `outputs.json` pins the plan last applied.
///
/// IF10 LINK-RELINK (ruling L10-LINK-1): `apply` links again itself, inside
/// the apply (after the phases the link reads, before rollout) and after
/// it, so after any apply the records pin the applied plan. This check is
/// only the safety net for a record changed outside apply (an older
/// `link.json` put back, a post-apply link that refused): a record pinning
/// neither the applied plan nor the plan about to be applied (linked ahead
/// with `axiom infra link`, which apply links again anyway) is stale.
/// `apply` refuses before any change only when `axiom infra link` would
/// succeed now (VERIFY10 deadlock): a link that itself needs this apply's
/// outputs (`AIN311`) never blocks the apply, which links inside and after
/// it. So a refused apply can always be fixed by `infra link`, and a refused
/// link by `infra apply`: no cycle. No outputs yet, or a workload never
/// linked here: nothing to check. Returns `(workload, linked plan, applied
/// plan)` per stale workload.
pub fn stale_links(infra: &InfraProject, environment: &str, instance: Option<&str>) -> Result<Vec<(String, String, String)>> {
    let dir = environment_dir(&infra.root, environment, instance);
    let Some(outputs) = read_outputs(&dir)? else { return Ok(Vec::new()) };
    let applied = outputs.plan_sha256;
    // The digest link pins for the current plan (axiom-lib link/mod.rs).
    let mut normalised = infra.plan.clone();
    normalised.normalize();
    let current = normalised.sha256().ok();
    let mut stale = Vec::new();
    for w in &infra.plan.workloads {
        let short = w.id.strip_prefix("workload.").unwrap_or(&w.id);
        let Ok(bytes) = std::fs::read(dir.join(short).join("link.json")) else { continue };
        let Ok(record) = LinkRecord::from_canonical_bytes(&bytes) else { continue };
        let pinned = record.infrastructure.plan_sha256;
        if pinned != applied && Some(pinned) != current {
            stale.push((w.id.clone(), record.infrastructure.plan_sha256.to_hex(), applied.to_hex()));
        }
    }
    Ok(stale)
}

/// `<infra>/.axiom/infrastructure/<env>[/<instance>]`.
pub fn environment_dir(infra_root: &Path, environment: &str, instance: Option<&str>) -> PathBuf {
    let mut dir = infra_root.join(".axiom/infrastructure").join(environment);
    if let Some(i) = instance {
        dir.push(i);
    }
    dir
}

/// The outputs document of an environment folder (`outputs.json`), `None`
/// when there is none. A document that does not decode is `AIN311`. Shared
/// by the link step and frontend builds.
pub fn read_outputs(env_dir: &Path) -> Result<Option<Outputs>> {
    let path = env_dir.join("outputs.json");
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(Outputs::from_canonical_bytes(&bytes).map_err(|e| anyhow!("AIN311: {}: {e}", path.display()))?)),
        Err(_) => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// Link

/// Relative path from `from` to `to` (both absolute, canonical).
fn relative(from: &Path, to: &Path) -> String {
    let a: Vec<_> = from.components().collect();
    let b: Vec<_> = to.components().collect();
    let common = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut parts: Vec<String> = std::iter::repeat_n("..".to_owned(), a.len() - common).collect();
    parts.extend(b[common..].iter().map(|c| c.as_os_str().to_string_lossy().into_owned()));
    if parts.is_empty() {
        ".".into()
    } else {
        parts.join("/")
    }
}

/// The approved authority of a live environment's last apply, beside its
/// `outputs.json` (written by `axiom infra apply`; IF8 DC8-1, part 50 §4.2).
pub const APPROVED_FILE: &str = "approved.json";
/// `approved.json`'s format.
pub const APPROVED_FORMAT: &str = "axiom-infrastructure-approved/v1";

/// `approved.json`: the `approvedAuthority` rows of the state a live apply
/// left, so a live link needs no credential. The cloud identities enforce
/// the same set; this file only stops a link from writing a deployment
/// that asks for more (`AIN350`).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApprovedFile {
    pub format: String,
    pub namespace: String,
    pub environment: String,
    pub state: infra_model::change::StateSerialRef,
    pub approved_authority: Vec<infra_model::state::ApprovedAuthority>,
}

/// The approved set of a live environment, `None` when no live apply wrote one.
pub fn read_approved(env_dir: &Path) -> Result<Option<ApprovedFile>> {
    let path = env_dir.join(APPROVED_FILE);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let f: ApprovedFile = serde_json::from_slice(&bytes).map_err(|e| anyhow!("AIN311: {}: {e}", path.display()))?;
            if f.format != APPROVED_FORMAT {
                bail!("AIN311: {}: format `{}` is not {APPROVED_FORMAT}", path.display(), f.format);
            }
            Ok(Some(f))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow!("AIN311: {}: {e}", path.display())),
    }
}

/// A live link needs the outputs and approved authority of a live apply.
fn require_live_approval(infra: &InfraProject, environment: &str, instance: Option<&str>) -> Result<()> {
    let dir = environment_dir(&infra.root, environment, instance);
    if read_approved(&dir)?.is_none() || !dir.join("outputs.json").is_file() {
        bail!(
            "AIN350: `{environment}` is a live environment with no applied authority yet; run `axiom infra apply --env {environment}` first (or use --dry-run to see the derivation)"
        );
    }
    Ok(())
}

/// The link step's approval of a live workload: the approved set from
/// `approved.json`. A workload with no approved row gets an empty set, so
/// every grant it asks for is `AIN350`.
fn live_approval(infra: &InfraProject, environment: &str, instance: Option<&str>, workload: &WorkloadSelector<'_>) -> Result<Approval> {
    let dir = environment_dir(&infra.root, environment, instance);
    let Some(file) = read_approved(&dir)? else {
        bail!("AIN350: `{environment}` has no applied authority yet; run `axiom infra apply --env {environment}` first");
    };
    let mut state = infra_model::state::State::empty(&file.namespace, &file.environment, Mode::Live, file.state.lineage.clone());
    state.approved_authority = file.approved_authority;
    let id = match workload {
        WorkloadSelector::Declared(id) => (*id).to_owned(),
        WorkloadSelector::ImplicitDev { .. } => IMPLICIT_DEV_WORKLOAD.to_owned(),
    };
    let short = id.strip_prefix("workload.").unwrap_or(&id).to_owned();
    let found = infra_engine::link_approval(&state, &id).or_else(|| infra_engine::link_approval(&state, &short));
    Ok(found.unwrap_or_else(|| Approval::Approved {
        set: Default::default(),
        change_sha256: Sha256Digest::of(b""),
        method: axiom_lib::infrastructure::link::ApprovalMethod::Hash,
    }))
}

/// One link to perform.
pub struct LinkJob<'a> {
    pub infra: &'a InfraProject,
    pub backend: &'a BackendBuilt,
    pub alias: &'a str,
    pub environment: &'a str,
    pub instance: Option<&'a str>,
    pub workload: WorkloadSelector<'a>,
    pub target: TargetClass,
    /// Plan mode (`--dry-run` on a live environment): no deployment.
    pub plan_mode: bool,
}

/// The result of a successful link, not yet written.
pub struct Linked {
    pub dir: PathBuf,
    pub output: LinkOutput,
    /// `AIN384` and name-escape warnings.
    pub warnings: Vec<LinkDiagnostic>,
    /// `(file name, bytes)`, `link.json` last.
    pub files: Vec<(&'static str, Vec<u8>)>,
}

fn sibling_contracts(infra: &InfraProject, backend: &BackendBuilt) -> Result<Vec<(String, String, Option<DatabaseContractIR>)>> {
    let mut out = Vec::new();
    for (alias, dir) in projects_of_kind(infra, "database")? {
        let directory = relative(&backend.source_dir.canonicalize()?, &dir);
        let mut contract = None;
        for storage in backend.plan.storage.values() {
            let schema = backend.source_dir.join(&storage.schema);
            let Ok(real) = schema.canonicalize() else { continue };
            if real.starts_with(&dir) {
                let loaded = super::database_dev::load(&real)
                    .map_err(|e| anyhow!("AIN303: the database project `{alias}` does not compile: {e:#}"))?;
                contract = Some(loaded.compiled.contract);
                break;
            }
        }
        out.push((alias, directory, contract));
    }
    Ok(out)
}

/// Run the link step for `job`. Errors are printed and fail; nothing is written.
pub fn link_job(job: &LinkJob<'_>) -> Result<Linked> {
    link_job_egress(job, &HostedEgress::default())
}

/// `link_job` with what Axiom Cloud reported about hosted egress (IF15 HS-11, HS-13).
fn link_job_egress(job: &LinkJob<'_>, egress: &HostedEgress) -> Result<Linked> {
    let outputs = read_outputs(&environment_dir(&job.infra.root, job.environment, job.instance))?;
    link_job_with(job, outputs.as_ref(), egress)
}

/// `link_job` with the outputs given (`None`: link as if none were applied).
fn link_job_with(job: &LinkJob<'_>, outputs: Option<&Outputs>, egress: &HostedEgress) -> Result<Linked> {
    let siblings_owned = sibling_contracts(job.infra, job.backend)?;
    let siblings: Vec<SiblingInput<'_>> = siblings_owned
        .iter()
        .map(|(alias, directory, contract)| SiblingInput { alias, directory, contract: contract.as_ref() })
        .collect();
    let env_dir = environment_dir(&job.infra.root, job.environment, job.instance);
    let dir = env_dir.join(workload_dir_name(&job.workload));
    let previous = std::fs::read(dir.join("link.json")).ok().and_then(|b| LinkRecord::from_canonical_bytes(&b).ok());
    let contract_sha256 = Sha256Digest::parse(&job.backend.plan.contract_sha256)
        .ok_or_else(|| anyhow!("the backend plan's contractSha256 is not a digest"))?;
    let input = link::LinkInput {
        infrastructure: &job.infra.plan,
        contract: &job.infra.contract,
        artifact_sha256: job.infra.artifact_sha256,
        environment: job.environment,
        instance: job.instance,
        workload: job.workload,
        backend: BackendInput {
            alias: job.alias,
            plan: &job.backend.plan,
            contract: &job.backend.contract,
            contract_sha256,
            lock_entry: job.backend.lock_entry.as_ref(),
        },
        siblings: &siblings,
        outputs,
        target: job.target,
        approval: if job.plan_mode {
            Approval::PlanMode
        } else if is_emulated(&job.infra.plan, job.environment) {
            Approval::Auto
        } else {
            live_approval(job.infra, job.environment, job.instance, &job.workload)?
        },
        previous: previous.as_ref(),
    };
    let output = match link::link_with(&input, egress) {
        Ok(output) => output,
        Err(errors) => {
            print_diagnostics(&errors);
            let mut codes: Vec<&str> = errors.iter().map(|e| e.code).collect();
            codes.dedup();
            return Err(failed(format!(
                "infrastructure link failed: {} error{} ({})",
                errors.len(),
                if errors.len() == 1 { "" } else { "s" },
                codes.join(", ")
            )));
        }
    };
    let mut warnings = output.warnings.clone();
    if let Some(previous) = &previous {
        warnings.extend(link::hand_edits(previous, &on_disk(&dir)));
    }
    let mut files = Vec::new();
    if let Some(d) = &output.deployment {
        files.push(("deployment.json", link::deployment_bytes(d)));
    }
    if let Some(d) = &output.delivery {
        files.push(("delivery.json", link::delivery_bytes(d)));
    }
    if let Some(s) = &output.secrets {
        files.push(("secrets.toml", link::secrets_bytes(s)));
    }
    if let Some(o) = &output.outputs {
        files.push(("outputs.json", o.to_canonical_bytes()?));
    }
    // IF13 DC13-12, §3.2: beside deployment.json, canonical JCS.
    if let Some(w) = &output.worker_bindings {
        files.push((link::worker_bindings::WORKER_BINDINGS_FILE, w.to_canonical_bytes()?));
    }
    files.push(("link.json", output.record.to_canonical_bytes()?));
    Ok(Linked { dir, output, warnings, files })
}

/// Digests of the generated files present in `dir`.
fn on_disk(dir: &Path) -> Generated {
    let digest = |name: &str| std::fs::read(dir.join(name)).ok().map(|b| Sha256Digest::of(&b));
    Generated {
        deployment_sha256: digest("deployment.json"),
        delivery_sha256: digest("delivery.json"),
        secrets_sha256: digest("secrets.toml"),
    }
}

/// Write every link's files (owner-only, staged then renamed, `link.json`
/// of each workload last), then remove optional files a link no longer
/// produces. A failed rename puts back what was already replaced.
pub fn write_links(links: &[Linked]) -> Result<()> {
    let paths: Vec<(PathBuf, &Vec<u8>)> =
        links.iter().flat_map(|l| l.files.iter().map(|(name, bytes)| (l.dir.join(name), bytes))).collect();
    let refs: Vec<(&Path, &Vec<u8>)> = paths.iter().map(|(p, b)| (p.as_path(), *b)).collect();
    infra::write_private_files(&refs)?;
    for l in links {
        for name in ["delivery.json", "secrets.toml", "outputs.json", link::worker_bindings::WORKER_BINDINGS_FILE] {
            let path = l.dir.join(name);
            if !l.files.iter().any(|(n, _)| *n == name) && path.is_file() {
                std::fs::remove_file(&path).with_context(|| format!("Remove stale {}", path.display()))?;
            }
        }
    }
    Ok(())
}

pub fn print_diagnostics(diagnostics: &[LinkDiagnostic]) {
    for d in diagnostics {
        let severity = if d.severity == LinkSeverity::Error { "error" } else { "warning" };
        match &d.subject {
            Some(s) => eprintln!("{severity}[{}]: {s}: {}", d.code, d.message),
            None => eprintln!("{severity}[{}]: {}", d.code, d.message),
        }
    }
}

fn diagnostics_json(diagnostics: &[LinkDiagnostic]) -> Value {
    diagnostics
        .iter()
        .map(|d| json!({"code": d.code, "severity": if d.severity == LinkSeverity::Error { "error" } else { "warning" }, "subject": d.subject, "message": d.message}))
        .collect()
}

/// `APP_*` names the link lists that the process environment does not set.
pub fn unset_app_values(output: &LinkOutput) -> Vec<String> {
    output.missing_app_values.iter().filter(|n| std::env::var_os(n).is_none()).cloned().collect()
}

// ---------------------------------------------------------------------------
// axiom run (DC2-7, DC2-9)

/// A development session for a backend that imports infrastructure:
/// the infrastructure project built, the lock refreshed, the environment
/// and workload chosen.
/// The generated files whose change restarts the backend of `axiom run
/// --watch` (DC5-4).
pub const GENERATED_RUN_FILES: &[&str] = &["deployment.json", "delivery.json", "secrets.toml"];

pub struct DevSession {
    pub import: BackendImport,
    pub infra: InfraProject,
    pub alias: String,
    pub environment: String,
}

impl DevSession {
    /// `named`: the environment named on the command line.
    pub fn prepare(import: BackendImport, named: Option<&str>) -> Result<Self> {
        // Checked before the build is written: a refusal writes nothing.
        let (infra, compiled) = compile_infra(&import.infra_root)?;
        let environment = select_environment(&infra.plan, named, "--environment")?;
        if !is_emulated(&infra.plan, &environment) {
            bail!(
                "AIN231: `{environment}` is a live environment; `axiom run` links emulated environments only (running a backend locally against a live account is not supported)"
            );
        }
        infra::build(&compiled, None, None)?;
        let alias = backend_alias(&infra, &import.backend_root)?;
        refresh_lock(&import)?;
        Ok(Self { import, infra, alias, environment })
    }

    /// Whether `axiom run` serves this backend as a Worker (IF13 DC13-18).
    pub fn is_worker(&self) -> bool {
        is_worker(&self.infra.plan, &run_workload(&self.infra.plan, &self.alias))
    }

    /// The workload directory name (`api` for `workload.api`).
    pub fn workload_name(&self) -> String {
        workload_dir_name(&run_workload(&self.infra.plan, &self.alias))
    }

    fn job<'a>(&'a self, backend: &'a BackendBuilt) -> LinkJob<'a> {
        let workload = run_workload(&self.infra.plan, &self.alias);
        LinkJob {
            infra: &self.infra,
            backend,
            alias: &self.alias,
            environment: &self.environment,
            instance: None,
            workload,
            target: effective_target(&self.infra.plan, &workload, TargetClass::Development),
            plan_mode: false,
        }
    }

    /// Link without writing and refuse what cannot start, before any
    /// database is touched: link errors, an adapter the development host
    /// lacks (`AIN362`, DC2-7), values the developer has not set, and
    /// `INFRA_` values without outputs (`AIN311`, DC2-6).
    pub fn check(&self, backend: &BackendBuilt) -> Result<()> {
        let linked = link_job(&self.job(backend))?;
        if let Some(deployment) = linked.output.deployment.as_ref().filter(|_| !self.is_worker()) {
            check_providers(deployment)?;
        }
        self.values(&linked).map(drop)
    }

    /// `check` without the values: link errors and adapters the development
    /// host lacks. `axiom run` runs it before the sandbox starts, because
    /// `INFRA_` values exist only once the environment is applied.
    /// Outputs are not read: the environment is applied right after, which
    /// writes them again (they may be stale or absent before).
    pub fn check_link(&self, backend: &BackendBuilt) -> Result<()> {
        let linked = link_job_with(&self.job(backend), None, &HostedEgress::default())?;
        // A Worker's native providers are served by workerd, not the
        // development host (IF13 DC13-18).
        if let Some(deployment) = linked.output.deployment.as_ref().filter(|_| !self.is_worker()) {
            check_providers(deployment)?;
        }
        Ok(())
    }

    /// Backend resource → `sqlDatabase` logical id, for each storage
    /// resource the link binds to a declared `sqlDatabase` (DC2-8, `via`
    /// storage or bind).
    pub fn database_exports(&self, backend: &BackendBuilt) -> Result<BTreeMap<String, String>> {
        let linked = link_job(&self.job(backend))?;
        Ok(linked
            .output
            .record
            .bindings
            .iter()
            .filter(|b| matches!(b.via, BindingVia::Storage | BindingVia::Bind) && b.interface.is_none())
            .filter_map(|b| b.export.clone().map(|e| (b.resource.clone(), e)))
            .filter(|(_, e)| e.starts_with("sqlDatabase."))
            .collect())
    }

    /// Link with the plan the server runs, write the files, and set the
    /// `INFRA_` values from the workload's `outputs.json`. Returns the
    /// workload directory and what fills each `INFRA_` variable of a
    /// delivery v2 `delivery.json` (empty for v1; the caller sets them with
    /// `infra_engine::delivery_env`).
    ///
    /// `dev_key`: the development service key (its principal attests
    /// `axiom.identity = service`). Delivery attempts authenticate with it:
    /// each delivery credential the developer has not set is set to it (the
    /// link puts credentials in the API-key header).
    pub fn link(&self, backend: &BackendBuilt, dev_key: Option<&str>) -> Result<(PathBuf, BTreeMap<String, axiom_lib::infrastructure::link::DeliveryValue>)> {
        let linked = link_job(&self.job(backend))?;
        let deployment = linked.output.deployment.as_ref().ok_or_else(|| anyhow!("the link wrote no deployment"))?;
        check_providers(deployment)?;
        if let Some(key) = dev_key {
            for name in dev_key_credentials(&linked.output) {
                if std::env::var_os(&name).is_none() {
                    std::env::set_var(name, key);
                }
            }
        }
        let values = self.values(&linked)?;
        print_diagnostics(&linked.warnings);
        write_links(std::slice::from_ref(&linked))?;
        for (name, value) in values {
            std::env::set_var(name, value);
        }
        eprintln!(
            "Linked {} for {} (workload {}): {}",
            self.alias,
            self.environment,
            workload_dir_name(&self.job(backend).workload),
            linked.dir.join("deployment.json").display()
        );
        Ok((linked.dir, linked.output.delivery_values))
    }

    /// The Worker link of `axiom run` (IF13 DC13-18): link with the Worker
    /// class, write the files (`deployment.json`, `worker-bindings.json`,
    /// `link.json`), and return the workload directory. The configuration
    /// values a Worker reads (`env[reference]`) are returned, never set in
    /// this process: they become `wrangler dev` variables.
    pub fn link_worker(&self, backend: &BackendBuilt) -> Result<(PathBuf, Vec<(String, String)>)> {
        let linked = link_job(&self.job(backend))?;
        if linked.output.deployment.is_none() || linked.output.worker_bindings.is_none() {
            bail!("AIN311: the Worker link of {} wrote no deployment or worker-bindings.json; apply the environment first (`axiom infra apply --env {}`)", self.alias, self.environment);
        }
        let values = self.values(&linked)?;
        print_diagnostics(&linked.warnings);
        write_links(std::slice::from_ref(&linked))?;
        eprintln!("Linked {} for {} (worker {}): {}", self.alias, self.environment, self.workload_name(), linked.dir.display());
        Ok((linked.dir, values))
    }

    /// The files a link would write now, without writing them (for `axiom
    /// run --watch`, DC5-4): the workload directory and the bytes of each of
    /// [`GENERATED_RUN_FILES`] the link produces.
    pub fn generated(&self, backend: &BackendBuilt) -> Result<(PathBuf, BTreeMap<String, Vec<u8>>)> {
        let linked = link_job(&self.job(backend))?;
        let files = linked
            .files
            .iter()
            .filter(|(name, _)| GENERATED_RUN_FILES.contains(name))
            .map(|(name, bytes)| ((*name).to_owned(), bytes.clone()))
            .collect();
        Ok((linked.dir, files))
    }

    fn values(&self, linked: &Linked) -> Result<Vec<(String, String)>> {
        // Delivery credentials `axiom run` fills with its development key.
        let filled = dev_key_credentials(&linked.output);
        let missing: Vec<String> = unset_app_values(&linked.output).into_iter().filter(|n| !filled.contains(n)).collect();
        if !missing.is_empty() {
            return Err(failed(format!(
                "Set these values in the environment before `axiom run` (the link names them in {}): {}",
                linked.dir.join("link.json").display(),
                missing.join(", ")
            )));
        }
        let mut values = Vec::new();
        let mut absent = BTreeSet::new();
        for c in &linked.output.record.configuration {
            let ConfigurationSource::Attribute(source) = &c.source else { continue };
            let name = c.reference.strip_prefix("env:").unwrap_or(&c.reference).to_owned();
            match linked.output.outputs.as_ref().and_then(|o| o.attribute(&source.resource, &source.attribute)) {
                Some(value) => values.push((name, scalar(value))),
                None => {
                    absent.insert(format!("{} ({}.{})", c.resource, source.resource, source.attribute));
                }
            }
        }
        if !absent.is_empty() {
            return Err(failed(format!(
                "AIN311: no outputs for {} provide {}; run `axiom infra apply --env {}` in {} to apply the environment",
                self.environment,
                absent.into_iter().collect::<Vec<_>>().join(", "),
                self.environment,
                self.import.infra_root.display()
            )));
        }
        Ok(values)
    }
}

/// The variables of the delivery credentials that travel in the
/// deployment's API-key header: the development host authenticates delivery
/// attempts with its own development service key (`DevSession::link`).
fn dev_key_credentials(output: &LinkOutput) -> BTreeSet<String> {
    let (Some(delivery), Some(deployment)) = (&output.delivery, &output.deployment) else { return BTreeSet::new() };
    let Some(axiom_lib::backend::AuthenticationProvider::ApiKey { header, .. }) = &deployment.authentication else { return BTreeSet::new() };
    let credentials = match delivery {
        axiom_lib::infrastructure::link::DeliveryOutput::V1(d) => &d.credentials,
        axiom_lib::infrastructure::link::DeliveryOutput::V2(d) => &d.credentials,
    };
    credentials
        .values()
        .filter_map(|i| i.headers.get(header))
        // `secret:<NAME>`: a `secrets.toml` binding whose environment
        // source is `<NAME>` (`env:` on a hosted target).
        .map(|r| r.strip_prefix("secret:").or_else(|| r.strip_prefix("env:")).unwrap_or(r).to_owned())
        .collect()
}

pub(crate) fn scalar(value: &TypedValue) -> String {
    match value {
        TypedValue::String(s) | TypedValue::Int(s) | TypedValue::Enum(s) => s.clone(),
        TypedValue::Bool(b) => b.to_string(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// DC2-7: every binding's provider must be one this host constructs.
pub fn check_providers(deployment: &Deployment) -> Result<()> {
    let missing: Vec<(&String, &String)> = deployment
        .bindings
        .iter()
        .filter(|(_, b)| !development_host_provides(&b.provider))
        .map(|(name, b)| (name, &b.provider))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    for (name, provider) in &missing {
        eprintln!("error[AIN362]: {name}: `{name}` needs the {provider} adapter, which this Axiom server does not include yet");
    }
    Err(failed(format!(
        "AIN362: the backend cannot start: {}",
        missing.iter().map(|(n, p)| format!("`{n}` needs the {p} adapter")).collect::<Vec<_>>().join(", ")
    )))
}

// ---------------------------------------------------------------------------
// axiom server deployment (delegation)

/// Options of `axiom server deployment` for a backend that imports infrastructure.
pub struct ServerDeployment<'a> {
    pub contract: &'a Path,
    pub plan: &'a Path,
    pub environment: Option<&'a str>,
    pub target: LinkTarget,
    pub json: bool,
}

/// If the backend that owns `contract` imports an infrastructure package,
/// the import; otherwise `None` (the hand-written scaffold path).
pub fn server_import(contract: &Path) -> Result<Option<BackendImport>> {
    let Some(parent) = contract.parent() else { return Ok(None) };
    let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    match owning_root(parent) {
        Some(root) => backend_import(&root.canonicalize()?),
        None => Ok(None),
    }
}

/// `axiom server deployment` on a backend that imports infrastructure: link
/// the backend as built (no builds) for the environment and write the
/// workload's files. Prints where they were written.
pub fn server_deployment(import: BackendImport, options: &ServerDeployment<'_>) -> Result<()> {
    let infra = load_infra(&import.infra_root, false)?;
    let environment = select_environment(&infra.plan, options.environment, "--environment")?;
    // A live environment links against the authority its last apply
    // approved (IF8 DC8-1); nothing is written when there is none.
    if !is_emulated(&infra.plan, &environment) {
        require_live_approval(&infra, &environment, None)?;
    }
    let alias = backend_alias(&infra, &import.backend_root)?;
    let backend = read_backend(&import.backend_root, &import.backend_root, options.contract, options.plan, Some(&import))?;
    let job = LinkJob {
        infra: &infra,
        backend: &backend,
        alias: &alias,
        environment: &environment,
        instance: None,
        workload: run_workload(&infra.plan, &alias),
        target: options.target.into(),
        plan_mode: false,
    };
    let linked = link_job(&job)?;
    write_links(std::slice::from_ref(&linked))?;
    report(&[linked], options.json, false)
}

fn report(links: &[Linked], as_json: bool, dry_run: bool) -> Result<()> {
    if as_json {
        let items: Vec<Value> = links
            .iter()
            .map(|l| {
                json!({
                    "directory": l.dir,
                    "environment": l.output.record.environment,
                    "workload": l.output.record.workload,
                    "files": if dry_run { Vec::new() } else { l.files.iter().map(|(n, _)| l.dir.join(n)).collect::<Vec<_>>() },
                    "missingAppValues": unset_app_values(&l.output),
                    "egressHosts": l.output.deployment.as_ref().map(|d| serde_json::to_value(&d.egress_hosts).unwrap_or(Value::Null)).unwrap_or_else(|| json!([])),
                    "warnings": diagnostics_json(&l.warnings),
                    "record": serde_json::to_value(&l.output.record).unwrap_or(Value::Null),
                })
            })
            .collect();
        println!("{}", json!({"dryRun": dry_run, "links": items}));
        return Ok(());
    }
    for l in links {
        print_diagnostics(&l.warnings);
        let r = &l.output.record;
        if dry_run {
            println!("Link of {} for {} (dry run, nothing written):", r.workload, r.environment);
            println!("  authority request: {}", r.authority_request.grants.join(", "));
            if !r.authority_request.put_conditions.is_empty() {
                // DRV-IAM-01: the call sites' put conditions, which add the
                // read-back permissions to the cloud grants.
                let conditions: Vec<String> = r
                    .authority_request
                    .put_conditions
                    .iter()
                    .map(|(g, c)| format!("{g} ({})", serde_json::to_value(c).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default()))
                    .collect();
                println!("  put conditions: {}", conditions.join(", "));
            }
            for b in &r.bindings {
                println!("  {} → {}", b.resource, b.provider);
            }
        } else {
            println!("Linked {} for {}:", r.workload, r.environment);
            for (name, _) in &l.files {
                println!("  {}", l.dir.join(name).display());
            }
            for h in l.output.deployment.iter().flat_map(|d| &d.egress_hosts) {
                println!("  egress {} ({})", h.host, serde_json::to_value(h.kind).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default());
            }
        }
        let missing = unset_app_values(&l.output);
        if !missing.is_empty() {
            println!("Values to supply in the environment: {}", missing.join(", "));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// axiom infra link / lock

/// What Axiom Cloud says about hosted egress for a `--target hosted` link (IF15 HS-11, HS-13);
/// the other targets never ask. In an emulated environment, the project's live hosted sandbox
/// for it (`axiom infra sandbox up --cloud`) lifts `AIN372`: the bindings go through its
/// gateway, listed in `deployment.json` `egressHosts`. In a live environment (`--dry-run`),
/// stage 3 is available when the folder is linked to an Axiom Cloud project the signed-in
/// session reaches; the derived API hosts still need an approval before a deploy. When Cloud
/// cannot be asked (not signed in, no linked project, no network), the link keeps every
/// `AIN372` and says why on stderr.
async fn hosted_egress(infra: &InfraProject, environment: &str, target: LinkTarget, emulated: bool) -> HostedEgress {
    if target != LinkTarget::Hosted {
        return HostedEgress::default();
    }
    let looked_up = if emulated {
        super::infra_sandbox_cloud::live_sandbox(&infra.root, environment).await.map(|sandbox| HostedEgress { sandbox, cloud_api: false })
    } else {
        super::infra_sandbox_cloud::cloud_project(&infra.root, environment).await.map(|()| HostedEgress { sandbox: None, cloud_api: true })
    };
    looked_up.unwrap_or_else(|f| {
        eprintln!("note: could not ask Axiom Cloud about hosted egress for `{environment}` ({}: {}); hosted bindings stay AIN372", f.code, f.message);
        HostedEgress::default()
    })
}

/// `axiom infra link`.
pub async fn infra_link(
    start: &Path,
    environment: Option<&str>,
    instance: Option<&str>,
    workload: Option<&str>,
    dry_run: bool,
    target: LinkTarget,
    as_json: bool,
) -> Result<()> {
    let root = owning_root(start).ok_or_else(|| anyhow!("AIN303: no AxiomDeps.toml at or above {}", start.display()))?;
    // The live-environment refusal comes before the build is written, so it
    // leaves the tree unchanged.
    let (infra, compiled) = compile_infra(&root)?;
    let environment = select_environment(&infra.plan, environment, "--env")?;
    let emulated = is_emulated(&infra.plan, &environment);
    // A live link (IF8 DC8-1) writes files from the outputs and the approved
    // authority of the last live apply; without them it refuses before the
    // build is written, so the tree is unchanged.
    if !emulated {
        let named = workload.map(|w| if w.starts_with("workload.") { w.to_owned() } else { format!("workload.{w}") });
        for w in infra.plan.workloads.iter().filter(|w| named.as_deref().is_none_or(|n| n == w.id)) {
            if is_worker(&infra.plan, &WorkloadSelector::Declared(&w.id)) {
                refuse_live_worker(&infra.plan, &environment, &w.id)?;
            }
        }
    }
    if !emulated && !dry_run {
        require_live_approval(&infra, &environment, instance)?;
    }
    if !dry_run {
        infra::build(&compiled, None, None)?;
    }
    // The projects lock is optional here (a development link builds the
    // siblings from source); when it exists, the link refuses siblings that
    // differ from it (`AIN302`, part 50 §5.2).
    let projects_lock = read_projects_lock(&infra)?;
    // Workloads: the one named, else every declared one, else the implicit
    // development workload of the single backend project.
    let backends = projects_of_kind(&infra, "backend")?;
    let mut selected: Vec<(String, Option<String>)> = Vec::new(); // (backend alias, declared id)
    match workload {
        Some(w) if w == IMPLICIT_DEV_WORKLOAD => match backends.as_slice() {
            [(alias, _)] => selected.push((alias.clone(), None)),
            _ => bail!("AIN306: the development workload `_dev` needs exactly one [projects.<alias>] backend; found {}", backends.len()),
        },
        Some(w) => {
            let id = if w.starts_with("workload.") { w.to_owned() } else { format!("workload.{w}") };
            let Some(found) = infra.plan.workloads.iter().find(|x| x.id == id) else {
                let all: Vec<&str> = infra.plan.workloads.iter().map(|x| x.id.as_str()).collect();
                bail!("AIN306: `{w}` is not a workload of {} (declared: {})", infra.plan.namespace, if all.is_empty() { "none".into() } else { all.join(", ") });
            };
            selected.push((found.backend.clone(), Some(found.id.clone())));
        }
        None if !infra.plan.workloads.is_empty() => {
            for w in &infra.plan.workloads {
                selected.push((w.backend.clone(), Some(w.id.clone())));
            }
        }
        None => match backends.as_slice() {
            [(alias, _)] if emulated => selected.push((alias.clone(), None)),
            _ => bail!("AIN306: {} declares no workload; name one with --workload, or use `axiom run` in the backend", infra.plan.namespace),
        },
    }
    // Development builds, one per backend.
    let staging = tempfile::tempdir()?;
    let mut built: BTreeMap<String, BackendBuilt> = BTreeMap::new();
    for (alias, _) in &selected {
        if built.contains_key(alias) {
            continue;
        }
        let Some((_, dir)) = backends.iter().find(|(a, _)| a == alias) else {
            bail!("AIN306: workload backend `{alias}` is not a [projects.<alias>] entry with kind = \"backend\"");
        };
        let import = backend_import(dir)?.filter(|i| i.infra_root == infra.root).ok_or_else(|| {
            anyhow!("AIN301: backend `{alias}` ({}) does not import this infrastructure project as a package", dir.display())
        })?;
        let out = dry_run.then(|| staging.path().join(alias).join("backend.axiom"));
        if dry_run {
            require_current_lock(&import, &infra)?;
        } else {
            refresh_lock(&import)?;
        }
        built.insert(alias.clone(), build_backend(dir, &import, out.as_deref()).await?);
    }
    if let Some(lock) = &projects_lock {
        let artifacts: BTreeMap<String, PathBuf> = if dry_run {
            built.keys().map(|alias| (alias.clone(), staging.path().join(alias).join("backend.axiom"))).collect()
        } else {
            BTreeMap::new()
        };
        check_projects_lock(&infra, lock, &artifacts)?;
    }
    let egress = hosted_egress(&infra, &environment, target, emulated).await;
    let mut links = Vec::new();
    for (alias, declared) in &selected {
        let selector = match declared {
            Some(id) => WorkloadSelector::Declared(id),
            None => WorkloadSelector::ImplicitDev { backend_alias: alias },
        };
        let job = LinkJob {
            infra: &infra,
            backend: &built[alias],
            alias,
            environment: &environment,
            instance,
            workload: selector,
            target: effective_target(&infra.plan, &selector, target.into()),
            plan_mode: dry_run && !emulated,
        };
        links.push(link_job_egress(&job, &egress)?);
    }
    if !dry_run {
        write_links(&links)?;
        // INT10-FIX (C10-25): each `axiomCloud` site's hand-off bundle (the
        // frontend's built output), which the apply uploads and whose
        // manifest digest is the site row's `bundleSha256`.
        if instance.is_none() {
            let projects: BTreeMap<String, PathBuf> = infra.manifest.projects.iter().map(|(a, r)| (a.clone(), infra.root.join(&r.path))).collect();
            for (site, place, written) in super::infra_axiom::write_site_bundles(&infra.root, &infra.plan, &projects, &environment)? {
                if written {
                    eprintln!("Site bundle for {site}: {place}");
                } else {
                    eprintln!("Site {site} not bundled: {place}");
                }
            }
        }
    }
    report(&links, as_json, dry_run)
}

/// The projects-lock row of sibling `alias` (folder `dir`, manifest path
/// `path`) from its built artifact. `artifact` overrides where the bytes
/// are read (a `--dry-run` build into a staging folder); the row keeps the
/// project's own artifact path.
fn locked_project(dir: &Path, alias: &str, path: &str, kind: LockedProjectKind, artifact: Option<&Path>) -> Result<LockedProject> {
    let relative_artifact = match kind {
        LockedProjectKind::Backend => BACKEND_ARTIFACT,
        LockedProjectKind::Database => DATABASE_ARTIFACT,
    };
    let artifact = artifact.map(Path::to_path_buf).unwrap_or_else(|| dir.join(relative_artifact));
    let bytes = std::fs::read(&artifact)
        .map_err(|_| anyhow!("AIN302: project `{alias}` has no built artifact {}; build it first", artifact.display()))?;
    let (contract_sha256, server_plan_sha256) = match kind {
        LockedProjectKind::Backend => {
            let plan: ServerPlan = axiom_server::serve::read_json(&artifact.with_extension("server.json"), 16_777_216)?;
            let contract = Sha256Digest::parse(&plan.contract_sha256).ok_or_else(|| anyhow!("invalid backend plan"))?;
            (contract, Some(Sha256Digest::parse(&plan.sha256()?).ok_or_else(|| anyhow!("invalid backend plan"))?))
        }
        LockedProjectKind::Database => {
            let loaded = super::database_dev::load(&artifact)?;
            (Sha256Digest::parse(&loaded.compiled.contract.sha256()?).ok_or_else(|| anyhow!("invalid database contract"))?, None)
        }
    };
    Ok(LockedProject {
        alias: alias.to_owned(),
        kind,
        artifact: format!("{}/{relative_artifact}", path.trim_end_matches('/')),
        artifact_sha256: Sha256Digest::of(&bytes),
        contract_sha256,
        server_plan_sha256,
    })
}

/// The projects lock of the infrastructure project, if it has one. A lock
/// that exists must be valid and must list exactly the manifest's backend and
/// database projects (`check_against`), else `AIN302`.
pub(super) fn read_projects_lock(infra: &InfraProject) -> Result<Option<ProjectsLock>> {
    let path = infra.root.join(PROJECTS_LOCK);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(anyhow!("Read {}: {e}", path.display())),
    };
    let lock = ProjectsLock::from_canonical_bytes(&bytes)
        .map_err(|e| failed(format!("AIN302: {} is not a valid projects lock ({}); run `axiom infra lock`", path.display(), e.message)))?;
    lock.check_against(&infra.manifest.projects).map_err(|e| failed(e.to_string()))?;
    Ok(Some(lock))
}

/// Part 50 §5.2: every backend and database sibling's artifact (the backend
/// as just built) must equal its projects-lock row, else `AIN302`.
fn check_projects_lock(infra: &InfraProject, lock: &ProjectsLock, built: &BTreeMap<String, PathBuf>) -> Result<()> {
    for (alias, reference) in &infra.manifest.projects {
        let Some(kind) = LockedProjectKind::from_manifest(&reference.kind) else { continue };
        let dir = infra.root.join(&reference.path);
        let found = locked_project(&dir, alias, &reference.path, kind, built.get(alias).map(PathBuf::as_path))?;
        let digests = ProjectDigests {
            artifact_sha256: found.artifact_sha256,
            contract_sha256: found.contract_sha256,
            server_plan_sha256: found.server_plan_sha256,
        };
        lock.check_project(alias, &digests).map_err(|e| failed(e.to_string()))?;
    }
    Ok(())
}

/// `axiom infra lock`: pin every backend and database sibling's current
/// artifact in `.axiom/AxiomProjects.lock`. Nothing is built.
pub fn infra_lock(start: &Path, as_json: bool) -> Result<()> {
    let root = owning_root(start).ok_or_else(|| anyhow!("AIN303: no AxiomDeps.toml at or above {}", start.display()))?;
    let manifest = read_manifest(&root)?;
    if manifest.contract_type.as_deref() != Some(INFRASTRUCTURE_CONTRACT_TYPE) {
        bail!("{} is not an infrastructure project", root.display());
    }
    let mut projects = Vec::new();
    for (alias, reference) in &manifest.projects {
        let Some(kind) = LockedProjectKind::from_manifest(&reference.kind) else { continue };
        let dir = root.join(&reference.path);
        let found = read_manifest(&dir).ok().and_then(|m| m.contract_type);
        if found.as_deref() != Some(reference.kind.as_str()) {
            bail!("AIN303: {} is not a {} project", reference.path, reference.kind);
        }
        projects.push(locked_project(&dir, alias, &reference.path, kind, None)?);
    }
    projects.sort_by(|a, b| a.alias.cmp(&b.alias));
    let lock = ProjectsLock { format: PROJECTS_LOCK_FORMAT.into(), projects };
    let bytes = lock.to_canonical_bytes()?;
    let path = root.join(PROJECTS_LOCK);
    infra::write_private_files(&[(path.as_path(), &bytes)])?;
    if as_json {
        println!("{}", json!({"lock": path, "sha256": Sha256Digest::of(&bytes).to_hex(), "projects": lock.projects.len()}));
    } else {
        println!("Wrote {} ({} project{})", path.display(), lock.projects.len(), if lock.projects.len() == 1 { "" } else { "s" });
    }
    Ok(())
}

/// What the link step in plan mode gives the engine for every declared
/// workload: its link record (authority and derived inputs, for the
/// authority section of `axiom infra plan` and `apply`; IF4 design
/// contract §1.1 item 2; part 50 §4.2). `None` when the project declares no
/// workload. As the development link does, the infrastructure package and
/// each backend's lock entry for it are brought up to date first; the
/// backends are built into a staging folder and no link file is written.
pub async fn plan_mode_records(infra: &InfraProject, environment: &str, instance: Option<&str>) -> Result<Option<Vec<LinkRecord>>> {
    Ok(plan_mode_links(infra, environment, instance, false).await?.map(|l| l.records))
}

/// A function workload linked for its function target (IF12 DC12-7,
/// DC12-9, DC12-11): what packaging and the engine row need.
pub struct FunctionLink {
    /// `workload.<w>`.
    pub workload: String,
    /// The cloud it runs on.
    pub provider: axiom_lib::infrastructure::ProviderKind,
    /// `function-aws-arm64`, `function-aws-amd64` or `function-gcp-amd64`.
    pub target: &'static str,
    /// The function timeout (DC12-9): min(host maximum, longest action + 10 s).
    pub timeout_ms: u64,
    /// The built backend and the function target's deployment, in staging
    /// (`Some` only when packaging was asked for).
    pub inputs: Option<FunctionInputs>,
    /// Each delivered queue's route backoff in ms, `(backoff, maxBackoff)`,
    /// keyed by queue id (`queue.<q>`): on GCP, the push subscription's
    /// `retryPolicy` (DC12-10). Empty without delivery v2.
    pub delivery_backoff: BTreeMap<String, (u64, u64)>,
}

/// The route backoff of each queue a workload's delivery targets are routed
/// to (DC12-10). A subscription has one retry policy, so a queue carrying
/// several targets gets the smallest `backoff` and the largest `maxBackoff`
/// among them: no target retries sooner than Pub/Sub allows, and none is
/// held back by a shorter ceiling than it declared.
pub fn queue_backoff<'a>(
    routes: &BTreeMap<String, String>,
    retry: impl Fn(&str) -> Option<&'a axiom_lib::backend::DeliveryRetry>,
) -> BTreeMap<String, (u64, u64)> {
    let mut out: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for (target, queue) in routes {
        let Some(r) = retry(target) else { continue };
        out.entry(queue.clone())
            .and_modify(|(min, max)| {
                *min = (*min).min(r.backoff_ms);
                *max = (*max).max(r.max_backoff_ms);
            })
            .or_insert((r.backoff_ms, r.max_backoff_ms));
    }
    out
}

/// [`queue_backoff`] for a declared workload of `infra` in `environment`,
/// from its backend plan's delivery retry policies.
fn workload_backoff(infra: &InfraProject, environment: &str, w: &axiom_lib::infrastructure::plan::PlanWorkload, plan: &ServerPlan) -> BTreeMap<String, (u64, u64)> {
    let Some(env) = infra.plan.environment(environment) else { return BTreeMap::new() };
    let Ok(Some(v2)) = link::deployment::plan_v2(&infra.plan, env, w, plan) else { return BTreeMap::new() };
    let d = &plan.delivery;
    queue_backoff(&v2.routes, |t| match t.split_once(':') {
        Some(("job", n)) => d.jobs.get(n).map(|j| &j.retry),
        Some(("consumer", n)) => d.consumers.get(n).map(|c| &c.retry),
        Some(("webhook", n)) => d.webhooks.get(n).map(|h| &h.retry),
        _ => None,
    })
}

/// The release inputs of a function package (staged files), and what its
/// launch configuration needs (the Lambda or Cloud Run environment).
#[derive(Clone)]
pub struct FunctionInputs {
    pub contract: PathBuf,
    pub plan: PathBuf,
    pub deployment: PathBuf,
    /// `delivery.json` (v2) as canonical JSON text, when the workload has
    /// delivery: the function's `AXIOM_DELIVERY_CONFIG`.
    pub delivery: Option<String>,
    /// Each generated `INFRA_` variable of the delivery configuration and
    /// what fills it (queue URLs, records, region, endpoint, push identity).
    pub delivery_values: BTreeMap<String, axiom_lib::infrastructure::link::DeliveryValue>,
    /// Platform variables of the generated environment (`AXIOM_WORKLOAD`).
    pub environment: BTreeMap<String, String>,
    /// Configuration variables the deployment reads that the developer
    /// supplies (the JWT public key of a signed issuer).
    pub configuration: BTreeSet<String>,
    /// The `function` secrets profile (L12-FN-1): provider secret
    /// references the runtime resolves at init, never values.
    pub secrets: Option<axiom_lib::infrastructure::link::function_secrets::FunctionSecretsProfile>,
    /// Adapter settings the bindings read (`INFRA_<R>_<KEY>`) and the
    /// output attribute that fills each (`bucket.uploads`, `name`): the
    /// function reads them from its environment (FN-FIX).
    pub settings: BTreeMap<String, (String, String)>,
}

/// [`plan_mode_records`] plus the function workloads' links. The staging
/// folder lives as long as this value.
pub struct PlanModeLinks {
    pub records: Vec<LinkRecord>,
    pub functions: Vec<FunctionLink>,
    pub staging: tempfile::TempDir,
}

/// The cloud a function workload runs on: the plan's default provider, else
/// the provider of its first delivered queue (the engine's workload-provider
/// rule until workloads carry `on:`). `None` off AWS and GCP.
pub fn function_provider(plan: &Plan, w: &axiom_lib::infrastructure::plan::PlanWorkload) -> Option<axiom_lib::infrastructure::ProviderKind> {
    use axiom_lib::infrastructure::ProviderKind as K;
    let default = plan.providers.iter().find(|p| p.default).map(|p| p.kind);
    let queue = w
        .deliveries
        .first()
        .and_then(|d| plan.resources.iter().find(|r| r.id == d.queue))
        .and_then(|r| plan.providers.iter().find(|p| p.id == r.provider))
        .map(|p| p.kind);
    default.or(queue).filter(|k| matches!(k, K::Aws | K::Gcp))
}

/// The link step in plan mode for every declared workload. A workload with
/// `runtime: function` on AWS or GCP links for its function target
/// (`TargetClass::Function`), so the function host checks (`AIN361`,
/// `AIN365`–`AIN369`, `AIN331`) refuse the plan before anything is created,
/// and its authority carries the function grants (DC12-15). With `package`,
/// each function is also linked outside plan mode for its deployment, and
/// its built backend and deployment are staged for `axiom server package`.
pub async fn plan_mode_links(infra: &InfraProject, environment: &str, instance: Option<&str>, package: bool) -> Result<Option<PlanModeLinks>> {
    use axiom_lib::infrastructure::link::host_function;
    if infra.plan.workloads.is_empty() {
        return Ok(None);
    }
    load_infra(&infra.root, true)?;
    let backends = projects_of_kind(infra, "backend")?;
    let staging = tempfile::tempdir()?;
    let mut built: BTreeMap<String, BackendBuilt> = BTreeMap::new();
    let mut records = Vec::new();
    let mut functions = Vec::new();
    for w in &infra.plan.workloads {
        let alias = &w.backend;
        if !built.contains_key(alias) {
            let Some((_, dir)) = backends.iter().find(|(a, _)| a == alias) else {
                bail!("AIN306: workload backend `{alias}` is not a [projects.<alias>] entry with kind = \"backend\"");
            };
            let import = backend_import(dir)?.filter(|i| i.infra_root == infra.root).ok_or_else(|| {
                anyhow!("AIN301: backend `{alias}` ({}) does not import this infrastructure project as a package", dir.display())
            })?;
            refresh_lock(&import)?;
            let out = staging.path().join(alias).join("backend.axiom");
            built.insert(alias.clone(), build_backend(dir, &import, Some(&out)).await?);
        }
        let function = (w.runtime == axiom_lib::infrastructure::enums::WorkloadRuntime::Function)
            .then(|| function_provider(&infra.plan, w))
            .flatten();
        let target = match function {
            Some(provider) => TargetClass::Function { provider },
            None => TargetClass::Development,
        };
        let mut job = LinkJob {
            infra,
            backend: &built[alias],
            alias,
            environment,
            instance,
            workload: WorkloadSelector::Declared(&w.id),
            // A worker workload's records come from the Worker class (W3:
            // its authority is its binding names, no cloud grant).
            target: effective_target(&infra.plan, &WorkloadSelector::Declared(&w.id), target),
            plan_mode: true,
        };
        // Plan mode links the plan being planned: the outputs on disk are the
        // last apply's, of the previous plan by definition, so they are not
        // read (a source edit would otherwise refuse with AIN311 "stale").
        records.push(link_job_with(&job, None, &HostedEgress::default())?.output.record);
        let Some(provider) = function else { continue };
        let backend = &built[alias];
        let architecture = host_function::default_architecture(provider);
        let id = host_function::function_target_id(provider, architecture)
            .ok_or_else(|| anyhow!("AIN360: {} has no function target on {}", w.id, provider.as_str()))?;
        let mut link = FunctionLink {
            workload: w.id.clone(),
            provider,
            target: id,
            timeout_ms: host_function::function_timeout_ms(&backend.plan, provider),
            inputs: None,
            delivery_backoff: workload_backoff(infra, environment, w, &backend.plan),
        };
        if package {
            job.plan_mode = false;
            let linked = link_job(&job)?;
            let deployment = linked.output.deployment.as_ref().ok_or_else(|| anyhow!("the link step gave {} no deployment", w.id))?;
            let dir = staging.path().join(alias).join(w.id.replace('.', "-"));
            std::fs::create_dir_all(&dir)?;
            let path = dir.join("deployment.json");
            std::fs::write(&path, link::deployment_bytes(deployment))?;
            let contract = staging.path().join(alias).join("backend.axiom");
            let delivery = match &linked.output.delivery {
                Some(d @ link::DeliveryOutput::V2(_)) => Some(String::from_utf8(link::delivery_bytes(d))?),
                // v1 (Redis) runs a separate worker, which a function cannot host (AIN367).
                _ => None,
            };
            let configuration = match &deployment.authentication {
                Some(axiom_lib::backend::AuthenticationProvider::Jwt { key_env, .. }) => BTreeSet::from([key_env.clone()]),
                _ => BTreeSet::new(),
            };
            link.inputs = Some(FunctionInputs {
                plan: contract.with_extension("server.json"),
                contract,
                deployment: path,
                delivery,
                delivery_values: linked.output.delivery_values.clone(),
                environment: linked.output.environment.clone(),
                configuration,
                secrets: linked.output.function_secrets.clone(),
                settings: linked
                    .output
                    .record
                    .configuration
                    .iter()
                    .filter_map(|c| match &c.source {
                        ConfigurationSource::Attribute(a) => Some((
                            c.reference.strip_prefix("env:").unwrap_or(&c.reference).to_owned(),
                            (a.resource.clone(), a.attribute.clone()),
                        )),
                        _ => None,
                    })
                    .collect(),
            });
        }
        functions.push(link);
    }
    Ok(Some(PlanModeLinks { records, functions, staging }))
}

/// IF10 launch hand-off (CLI10-B, DC10-5): per container workload on `aws`
/// or `gcp`, the launch configuration's provider fragment (ECS
/// `environment`/`secrets`, Cloud Run `env`) as JSON text, the engine's
/// `launch` property. Only when the environment has outputs and every value
/// is known: a workload whose launch still has pending values (before the
/// first apply) or whose link refuses is left out, and the engine keeps the
/// state row's `launch`. Nothing is printed or written.
pub async fn launch_configurations(infra: &InfraProject, environment: &str, instance: Option<&str>) -> Result<BTreeMap<String, TypedValue>> {
    Ok(launch_and_concurrency(infra, environment, instance).await?.0)
}

/// [`launch_configurations`], plus (INT10, DC10-4 / AIN370) each container
/// workload's requests per instance when its backend has sandbox actions
/// (`1`: one invocation per instance). Workloads without sandbox actions are
/// absent (the driver's default applies).
pub async fn launch_and_concurrency(infra: &InfraProject, environment: &str, instance: Option<&str>) -> Result<(BTreeMap<String, TypedValue>, BTreeMap<String, i64>)> {
    let mut out = BTreeMap::new();
    let mut concurrency = BTreeMap::new();
    if !infra.plan.workloads.iter().any(|w| w.runtime == axiom_lib::infrastructure::enums::WorkloadRuntime::Container) {
        return Ok((out, concurrency));
    }
    let Some(outputs) = read_outputs(&environment_dir(&infra.root, environment, instance))? else { return Ok((out, concurrency)) };
    let Some(penv) = infra.plan.environments.iter().find(|e| e.name == environment) else { return Ok((out, concurrency)) };
    let (_staging, built) = build_workload_backends(infra, true).await?;
    for w in infra.plan.workloads.iter().filter(|w| w.runtime == axiom_lib::infrastructure::enums::WorkloadRuntime::Container) {
        let Some(backend) = built.get(&w.backend) else { continue };
        if backend.plan.actions.values().any(|a| matches!(a.implementation, axiom_lib::backend::Implementation::Sandbox { .. })) {
            concurrency.insert(w.id.clone(), 1);
        }
        if let Some(l) = launch_of(infra, penv, instance, w, backend, &outputs) {
            out.insert(w.id.clone(), l);
        }
    }
    Ok((out, concurrency))
}

/// Development builds (into a staging folder, kept alive by the returned
/// guard) of the backend of each declared workload (`containers`: container
/// workloads only), by alias. A backend that is not a `[projects.<alias>]`
/// entry importing this infrastructure project is left out.
async fn build_workload_backends(infra: &InfraProject, containers: bool) -> Result<(tempfile::TempDir, BTreeMap<String, BackendBuilt>)> {
    let backends = projects_of_kind(infra, "backend")?;
    let staging = tempfile::tempdir()?;
    let mut built: BTreeMap<String, BackendBuilt> = BTreeMap::new();
    for w in &infra.plan.workloads {
        if containers && w.runtime != axiom_lib::infrastructure::enums::WorkloadRuntime::Container {
            continue;
        }
        let alias = &w.backend;
        if built.contains_key(alias) {
            continue;
        }
        let Some((_, dir)) = backends.iter().find(|(a, _)| a == alias) else { continue };
        let Some(import) = backend_import(dir)?.filter(|i| i.infra_root == infra.root) else { continue };
        let out = staging.path().join(alias).join("backend.axiom");
        built.insert(alias.clone(), build_backend(dir, &import, Some(&out)).await?);
    }
    Ok((staging, built))
}

/// The launch configuration of container workload `w` (the engine's
/// `launch` property): its provider fragment from a link with `outputs`,
/// `None` when the link refuses, the host has no fragment, or a value is
/// still pending.
fn launch_of(infra: &InfraProject, penv: &axiom_lib::infrastructure::plan::PlanEnvironment, instance: Option<&str>, w: &axiom_lib::infrastructure::plan::PlanWorkload, backend: &BackendBuilt, outputs: &Outputs) -> Option<TypedValue> {
    use axiom_lib::infrastructure::link::launch::{self, LaunchHost, LaunchInput};
    let siblings_owned = sibling_contracts(infra, backend).ok()?;
    let siblings: Vec<SiblingInput<'_>> =
        siblings_owned.iter().map(|(alias, directory, contract)| SiblingInput { alias, directory, contract: contract.as_ref() }).collect();
    let contract_sha256 = Sha256Digest::parse(&backend.plan.contract_sha256)?;
    let input = link::LinkInput {
        infrastructure: &infra.plan,
        contract: &infra.contract,
        artifact_sha256: infra.artifact_sha256,
        environment: &penv.name,
        instance,
        workload: WorkloadSelector::Declared(&w.id),
        backend: BackendInput {
            alias: &w.backend,
            plan: &backend.plan,
            contract: &backend.contract,
            contract_sha256,
            lock_entry: backend.lock_entry.as_ref(),
        },
        siblings: &siblings,
        outputs: Some(outputs),
        target: TargetClass::Development,
        approval: Approval::Auto,
        previous: None,
    };
    let linked = link::link(&input).ok()?;
    let l = launch::launch(&LaunchInput { infrastructure: &infra.plan, environment: penv, workload: w, link: &linked, outputs: Some(outputs) }).ok()?;
    let fragment = match l.host {
        LaunchHost::Ecs => launch::ecs_container(&l),
        LaunchHost::CloudRun => launch::cloud_run_container(&l),
        _ => return None,
    };
    let pending = fragment.get("pending").is_some_and(|p| p.as_object().is_some_and(|o| !o.is_empty()) || p.as_array().is_some_and(|a| !a.is_empty()));
    (!pending).then(|| TypedValue::String(fragment.to_string()))
}

/// What [`relink_environment`] did.
#[derive(Debug, Default)]
pub struct Relinked {
    /// `workload.<w>` → launch configuration, from the outputs given (the
    /// same derivation as [`launch_and_concurrency`] on the next apply).
    pub launch: BTreeMap<String, TypedValue>,
    /// Workloads whose link files were written.
    pub linked: Vec<String>,
    /// Workloads whose link refused (`workload: message`); their files are
    /// left as they were.
    pub refused: Vec<String>,
}

/// IF10 LINK-RELINK (ruling L10-LINK-1): the link step `axiom infra apply`
/// runs itself in an emulated environment, with `outputs` (the outputs of
/// the plan being applied, as far as it is applied). Links every declared
/// workload as `axiom infra link --env <environment>` would, writes the
/// link files of those that link, and returns each container workload's
/// launch configuration from the same outputs. Nothing is printed to
/// stdout; link diagnostics go to stderr.
pub async fn relink_environment(root: &Path, environment: &str, instance: Option<&str>, outputs: &Outputs) -> Result<Relinked> {
    relink_environment_with(root, environment, instance, outputs, true).await
}

/// [`relink_environment`]; `write: false` links without writing anything
/// (apply's check whether `axiom infra link` would succeed now).
pub async fn relink_environment_with(root: &Path, environment: &str, instance: Option<&str>, outputs: &Outputs, write: bool) -> Result<Relinked> {
    let infra = load_infra(root, false)?;
    let mut done = Relinked::default();
    if infra.plan.workloads.is_empty() || !is_emulated(&infra.plan, environment) {
        return Ok(done);
    }
    let Some(penv) = infra.plan.environments.iter().find(|e| e.name == environment) else { return Ok(done) };
    let (_staging, built) = build_workload_backends(&infra, false).await?;
    let mut links = Vec::new();
    for w in &infra.plan.workloads {
        let Some(backend) = built.get(&w.backend) else {
            done.refused.push(format!("{}: backend `{}` is not a backend project importing this infrastructure", w.id, w.backend));
            continue;
        };
        let job = LinkJob {
            infra: &infra,
            backend,
            alias: &w.backend,
            environment,
            instance,
            workload: WorkloadSelector::Declared(&w.id),
            target: TargetClass::Development,
            plan_mode: false,
        };
        match link_job_with(&job, Some(outputs), &HostedEgress::default()) {
            Ok(l) => {
                done.linked.push(w.id.clone());
                links.push(l);
            }
            Err(e) => done.refused.push(format!("{}: {e:#}", w.id)),
        }
        if w.runtime == axiom_lib::infrastructure::enums::WorkloadRuntime::Container {
            if let Some(l) = launch_of(&infra, penv, instance, w, backend, outputs) {
                done.launch.insert(w.id.clone(), l);
            }
        }
    }
    if write {
        write_links(&links)?;
        // As `axiom infra link` (INT10-FIX): each `axiomCloud` site's
        // hand-off bundle.
        let projects: BTreeMap<String, PathBuf> = infra.manifest.projects.iter().map(|(a, r)| (a.clone(), infra.root.join(&r.path))).collect();
        for (site, place, written) in super::infra_axiom::write_site_bundles(&infra.root, &infra.plan, &projects, environment)? {
            if !written {
                eprintln!("Site {site} not bundled: {place}");
            }
        }
    }
    Ok(done)
}

#[cfg(test)]
mod development_host_tests {
    use super::development_host_provides;

    #[test]
    fn development_host_providers_come_from_the_runtime() {
        for p in ["awsS3", "gcpStorage", "awsSqs", "gcpPubSubQueue", "awsSns", "gcpPubSubTopic", "awsDynamoDb", "gcpFirestore"] {
            assert!(development_host_provides(p), "{p}");
        }
        for p in ["database", "httpClient", "jsonSnapshot", "localUpload", "memoryCache", "postgres", "publicConfiguration"] {
            assert!(development_host_provides(p), "{p}");
        }
        // The runtime's Valkey cache core (every family has a core now).
        for p in ["awsValkey", "gcpValkey"] {
            assert!(development_host_provides(p), "{p}");
        }
        // A provider no runtime core serves is refused with AIN362.
        assert!(!development_host_provides("nope"));
    }

    fn binding(provider: &str) -> axiom_lib::backend::ProviderBinding {
        axiom_lib::backend::ProviderBinding {
            configuration_sha256: None,
            secrets: Default::default(),
            provider: provider.into(),
            interface_sha256: String::new(),
            configuration: Default::default(),
        }
    }

    #[test]
    fn ain362_names_only_the_providers_without_a_core() {
        let mut deployment = axiom_lib::backend::Deployment {
            format: axiom_lib::backend::DEPLOYMENT_FORMAT.into(),
            plan_sha256: String::new(),
            capabilities: Default::default(),
            bindings: [("files", "awsS3"), ("orders", "awsSqs"), ("events", "gcpPubSubTopic")]
                .into_iter()
                .map(|(n, p)| (n.to_owned(), binding(p)))
                .collect(),
            grants: Default::default(),
            authentication: None,
            coordination: None,
            egress_hosts: Vec::new(),
        };
        super::check_providers(&deployment).unwrap();
        deployment.bindings.insert("hot".into(), binding("nope"));
        let e = super::check_providers(&deployment).unwrap_err().to_string();
        assert!(e.contains("AIN362") && e.contains("`hot` needs the nope adapter"), "{e}");
        assert!(!e.contains("awsS3") && !e.contains("awsSqs") && !e.contains("gcpPubSubTopic"), "{e}");
    }
}

#[cfg(test)]
mod queue_backoff_tests {
    use super::queue_backoff;
    use axiom_lib::backend::DeliveryRetry;
    use std::collections::BTreeMap;

    /// FN-BACKOFF (DC12-10): each queue gets its routes' backoff; one queue
    /// carrying several targets takes the smallest `backoff` and the largest
    /// `maxBackoff`; a queue with no retry policy gets nothing (the driver's
    /// default).
    #[test]
    fn route_backoff_per_queue() {
        let retries = BTreeMap::from([
            ("job:a".to_owned(), DeliveryRetry { max_attempts: 3, backoff_ms: 5_000, max_backoff_ms: 60_000 }),
            ("consumer:b".to_owned(), DeliveryRetry { max_attempts: 3, backoff_ms: 2_000, max_backoff_ms: 30_000 }),
            ("job:c".to_owned(), DeliveryRetry::default()),
        ]);
        let routes = BTreeMap::from([
            ("job:a".to_owned(), "queue.jobs".to_owned()),
            ("consumer:b".to_owned(), "queue.jobs".to_owned()),
            ("job:c".to_owned(), "queue.other".to_owned()),
            ("webhook:unknown".to_owned(), "queue.hooks".to_owned()),
        ]);
        let got = queue_backoff(&routes, |t| retries.get(t));
        assert_eq!(got.get("queue.jobs"), Some(&(2_000, 60_000)));
        assert_eq!(got.get("queue.other"), Some(&(1_000, 60_000)));
        assert_eq!(got.get("queue.hooks"), None);
        assert!(queue_backoff(&BTreeMap::new(), |t| retries.get(t)).is_empty());
    }
}
