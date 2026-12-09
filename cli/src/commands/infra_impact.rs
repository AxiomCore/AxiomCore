//! `axiom infra impact` and `axiom infra plan --impact` (IF18 design
//! contract TR-1): what a change to an infrastructure project breaks.
//!
//! Two sides are compared, each a contract plus (when available) its plan:
//!
//! * a project folder, compiled now;
//! * a built contract package (`<name>.axiom`, with `<name>.plan.json` beside
//!   it when present) or a plan (`<name>.plan.json`, whose package must lie
//!   beside it);
//! * a git revision of this project (`git:<rev>`, or a bare revision when no
//!   such file exists): the project's tracked files at that revision are
//!   compiled in place of the files on disk. Other projects' packages and
//!   Terraform roots are read as they are now.
//!
//! The comparison and the consumer mapping are axiom-lib's
//! (`infrastructure::change_report`). This module finds the consumers:
//!
//! * backends: the link records under `.axiom/infrastructure/<env>/…/link.json`
//!   (`--env` narrows them), and with `--relink` the records the link step
//!   computes against the project now (plan mode, as `infra plan` does);
//! * frontends: `[projects.<alias>] kind = "frontend"` of the project, and
//!   `--frontend <DIR>`, whose `[contracts.*] baseUrlFrom` names this project;
//! * importers: `--importer <DIR>`, another infrastructure project whose
//!   `[packages.*]` imports this one.
//!
//! The JSON is one object: the `axiom-semantic-change/v1` report under
//! `change` and the `axiom-impact-report/v1` report (`domain:
//! infrastructure`) under `impact`. Nothing is written except `--out` (the
//! impact report, canonical bytes) and, with `--relink`, what the link step
//! writes in plan mode (the build and the backends' lock entries).
use super::infra::{self, render_diagnostics};
use super::infra_engine::{emit, Done, Fail};
use super::infra_link;
use acore::infrastructure::{self as compiler, project};
use anyhow::{anyhow, bail, Context, Result};
use axiom_lib::application_change::{ImpactReport, SemanticChangeReport};
use axiom_lib::deps_manifest::{parse_axiom_deps_v2, AxiomDepsManifestV2};
use axiom_lib::infrastructure::change_report::{
    impact_canonical_bytes, infrastructure_change, infrastructure_impact, FrontendConsumer, ImporterConsumer,
    InfrastructureConsumers, InfrastructureSide,
};
use axiom_lib::infrastructure::frontend::parse_output_reference;
use axiom_lib::infrastructure::link::LinkRecord;
use axiom_lib::infrastructure::{InfrastructureContractIR, Plan};
use axiom_lib::package::PackageKind;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Code of an old or new side that cannot be read.
pub const SIDE_CODE: &str = "AXINFRA_IMPACT_SIDE";
/// Code of a consumer that cannot be read.
pub const CONSUMER_CODE: &str = "AXINFRA_IMPACT_CONSUMER";

/// Largest tracked file read from a git revision (the compiler's own
/// per-project budget is 1 MiB).
const GIT_FILE_MAX: usize = 1 << 20;
/// Most tracked files read from a git revision.
const GIT_FILES_MAX: usize = 2000;

/// Options of `axiom infra impact`.
#[derive(Debug, Clone, clap::Args)]
pub struct ImpactArgs {
    /// The old side: a project folder, a built package (.axiom), a plan
    /// (.plan.json) or a git revision of the project (`git:<rev>`).
    #[arg(long, value_name = "OLD")]
    pub from: String,
    /// The new side, in the same forms. Defaults to the project as it is now.
    #[arg(long, value_name = "NEW")]
    pub to: Option<String>,
    /// Read the backends' link records of this environment only (default: every environment).
    #[arg(long = "env", value_name = "NAME")]
    pub env: Option<String>,
    /// A frontend folder wired to this project's outputs, besides the
    /// project's `[projects.*] kind = "frontend"` entries. Repeatable.
    #[arg(long = "frontend", value_name = "DIR")]
    pub frontends: Vec<PathBuf>,
    /// Another infrastructure project folder that imports this one. Repeatable.
    #[arg(long = "importer", value_name = "DIR")]
    pub importers: Vec<PathBuf>,
    /// Also compute the backends' link records against the project now
    /// (plan mode; writes the build and the backends' lock entries, as
    /// `axiom infra plan` does). Needs the default new side.
    #[arg(long)]
    pub relink: bool,
    /// Write the impact report (canonical JSON) to this file.
    #[arg(long, value_name = "FILE")]
    pub out: Option<PathBuf>,
}

// ---------------------------------------------------------------------------
// Sides

/// One side of the comparison.
pub struct Side {
    /// What the side was read from, for the report.
    pub label: String,
    pub contract: InfrastructureContractIR,
    pub plan: Option<Plan>,
}

impl Side {
    fn side(&self) -> InfrastructureSide<'_> {
        match &self.plan {
            Some(plan) => InfrastructureSide::with_plan(&self.contract, plan),
            None => InfrastructureSide::contract(&self.contract),
        }
    }
}

/// Read a side named on the command line, relative to the current folder;
/// `root` is the project (for git revisions).
pub fn load_side(root: &Path, spec: &str) -> Result<Side> {
    if let Some(rev) = spec.strip_prefix("git:") {
        return git_side(root, rev);
    }
    let path = Path::new(spec);
    if path.is_dir() {
        return compile_side(path, &HashMap::new(), path.display().to_string());
    }
    if path.is_file() {
        return file_side(path);
    }
    git_side(root, spec).map_err(|e| anyhow!("{SIDE_CODE}: `{spec}` is not a file or folder, nor a git revision of the project ({e:#})"))
}

/// A built package or plan file.
fn file_side(path: &Path) -> Result<Side> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let (package, plan) = if let Some(stem) = name.strip_suffix(".plan.json") {
        let package = path.with_file_name(format!("{stem}.axiom"));
        if !package.is_file() {
            bail!(
                "{SIDE_CODE}: {} has no contract package beside it ({}); compare a package or a project folder",
                path.display(),
                package.display()
            );
        }
        (package, Some(path.to_path_buf()))
    } else if let Some(stem) = name.strip_suffix(".axiom") {
        let plan = path.with_file_name(format!("{stem}.plan.json"));
        (path.to_path_buf(), plan.is_file().then_some(plan))
    } else {
        bail!("{SIDE_CODE}: {} is not an infrastructure package (.axiom), plan (.plan.json) or project folder", path.display());
    };
    let (_, contract) = infra::read_package(&package)?;
    let plan = plan.as_deref().map(infra::read_plan).transpose()?;
    Ok(Side { label: path.display().to_string(), contract, plan })
}

/// Compile the project at `dir`, with `overlays` (absolute path → text)
/// in place of the files on disk.
fn compile_side(dir: &Path, overlays: &HashMap<String, String>, label: String) -> Result<Side> {
    let (_, input) = project::load(dir, overlays).map_err(|d| anyhow!("{SIDE_CODE}: {label}: {}: {}", d.code, d.message))?;
    let output = compiler::compile(&input);
    let errors = output.diagnostics.iter().filter(|d| d.is_error()).count();
    match (output.contract, output.plan, errors) {
        (Some(contract), Some(plan), 0) => Ok(Side { label, contract, plan: Some(plan) }),
        _ => {
            eprint!("{}", render_diagnostics(&output.diagnostics, &input));
            bail!("{SIDE_CODE}: {label} does not compile ({errors} error(s))")
        }
    }
}

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .context("git is not available")?;
    if !out.status.success() {
        bail!("git {}: {}", args.first().copied().unwrap_or(""), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

/// The project's tracked files at `rev`, compiled in place of the disk.
fn git_side(root: &Path, rev: &str) -> Result<Side> {
    if rev.is_empty() || rev.starts_with('-') || rev.contains(char::is_whitespace) {
        bail!("`{rev}` is not a git revision");
    }
    let prefix = String::from_utf8(git(root, &["rev-parse", "--show-prefix"])?)?.trim_end().to_owned();
    let commit = String::from_utf8(git(root, &["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")])?)?
        .trim()
        .to_owned();
    let listing = git(root, &["ls-tree", "-r", "-z", "--full-name", "--name-only", &commit, "--", "."])?;
    let names: Vec<&str> = listing.split(|b| *b == 0).filter_map(|n| std::str::from_utf8(n).ok()).filter(|n| !n.is_empty()).collect();
    if names.len() > GIT_FILES_MAX {
        bail!("the project has more than {GIT_FILES_MAX} tracked files at {rev}");
    }
    let mut overlays = HashMap::new();
    for full in names {
        let Some(relative) = full.strip_prefix(&prefix) else { continue };
        let bytes = git(root, &["cat-file", "blob", &format!("{commit}:{full}")])?;
        if bytes.len() > GIT_FILE_MAX {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else { continue };
        overlays.insert(root.join(relative).to_string_lossy().into_owned(), text);
    }
    if !overlays.keys().any(|k| k.ends_with("AxiomDeps.toml")) {
        bail!("the project has no AxiomDeps.toml at {rev}");
    }
    compile_side(root, &overlays, format!("git:{rev}"))
}

// ---------------------------------------------------------------------------
// Consumers

/// Every consumer found for a comparison.
#[derive(Default)]
pub struct Consumers {
    pub links: Vec<LinkRecord>,
    pub relinked: Vec<LinkRecord>,
    pub frontends: Vec<FrontendConsumer>,
    pub importers: Vec<ImporterConsumer>,
}

impl Consumers {
    fn view(&self) -> InfrastructureConsumers<'_> {
        InfrastructureConsumers {
            links: &self.links,
            relinked: &self.relinked,
            frontends: &self.frontends,
            importers: &self.importers,
        }
    }
}

/// The link records under `.axiom/infrastructure/<env>/<workload>/link.json`
/// and `<env>/<instance>/<workload>/link.json`, for one environment or all,
/// sorted by path.
pub fn link_records(root: &Path, env: Option<&str>) -> Result<Vec<LinkRecord>> {
    let base = root.join(".axiom/infrastructure");
    let envs: Vec<PathBuf> = match env {
        Some(env) => vec![base.join(env)],
        None => std::fs::read_dir(&base).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect(),
    };
    let mut paths = Vec::new();
    for dir in envs {
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.join("link.json").is_file() {
                paths.push(p.join("link.json"));
            } else if p.is_dir() {
                for f in std::fs::read_dir(&p).into_iter().flatten().flatten() {
                    if f.path().join("link.json").is_file() {
                        paths.push(f.path().join("link.json"));
                    }
                }
            }
        }
    }
    paths.sort();
    paths
        .into_iter()
        .map(|p| {
            let bytes = std::fs::read(&p).with_context(|| format!("{CONSUMER_CODE}: read {}", p.display()))?;
            LinkRecord::from_canonical_bytes(&bytes).map_err(|e| anyhow!("{CONSUMER_CODE}: {}: {e}", p.display()))
        })
        .collect()
}

fn read_manifest(dir: &Path) -> Result<AxiomDepsManifestV2> {
    let path = dir.join("AxiomDeps.toml");
    let text = std::fs::read_to_string(&path).with_context(|| format!("{CONSUMER_CODE}: read {}", path.display()))?;
    parse_axiom_deps_v2(&text).with_context(|| format!("{CONSUMER_CODE}: {} is not a valid manifest", path.display()))
}

fn same_dir(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// The outputs of the project at `root` the frontend at `dir` wires
/// (`[contracts.*] baseUrlFrom = "<alias>.<output>"` with
/// `[infrastructure.<alias>] project` naming `root`).
pub fn frontend(root: &Path, dir: &Path, name: &str) -> Result<FrontendConsumer> {
    let manifest = read_manifest(dir)?;
    if manifest.contract_type.as_deref() != Some("frontend") {
        bail!("{CONSUMER_CODE}: {} is not a frontend project (its AxiomDeps.toml has no type = \"frontend\")", dir.display());
    }
    let aliases: Vec<&String> =
        manifest.infrastructure.iter().filter(|(_, r)| same_dir(&dir.join(&r.project), root)).map(|(a, _)| a).collect();
    let mut outputs: Vec<String> = manifest
        .contracts
        .values()
        .filter_map(|c| c.base_url_from.as_deref())
        .filter_map(|text| parse_output_reference(text).ok())
        .filter(|r| aliases.contains(&&r.alias))
        .map(|r| r.output)
        .collect();
    outputs.sort();
    outputs.dedup();
    Ok(FrontendConsumer { name: name.to_owned(), outputs })
}

/// The frontends of the project: its `[projects.*] kind = "frontend"`
/// entries and `extra` folders; those that wire nothing are left out.
pub fn frontends(root: &Path, extra: &[PathBuf]) -> Result<Vec<FrontendConsumer>> {
    let manifest = read_manifest(root)?;
    let mut found = Vec::new();
    for (alias, p) in manifest.projects.iter().filter(|(_, p)| p.kind == "frontend") {
        found.push(frontend(root, &root.join(&p.path), alias)?);
    }
    for dir in extra {
        let name = dir
            .canonicalize()
            .ok()
            .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_else(|| dir.display().to_string());
        found.push(frontend(root, dir, &name)?);
    }
    found.retain(|f| !f.outputs.is_empty());
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found.dedup_by(|a, b| a.name == b.name);
    Ok(found)
}

/// The importer at `dir`: its alias for the project at `root` and the
/// references its plan makes through that alias.
pub fn importer(root: &Path, dir: &Path) -> Result<ImporterConsumer> {
    let manifest = read_manifest(dir)?;
    if manifest.contract_type.as_deref() != Some(axiom_lib::deps_manifest::INFRASTRUCTURE_CONTRACT_TYPE) {
        bail!("{CONSUMER_CODE}: {} is not an infrastructure project (its AxiomDeps.toml has no type = \"infrastructure\")", dir.display());
    }
    let alias = manifest
        .packages
        .iter()
        .filter(|(_, p)| p.kind == PackageKind::Infrastructure)
        .find(|(_, p)| {
            let artifact = if p.artifact.is_absolute() { p.artifact.clone() } else { dir.join(&p.artifact) };
            infra_link::owning_root(artifact.parent().unwrap_or(&artifact)).is_some_and(|owner| same_dir(&owner, root))
        })
        .map(|(alias, _)| alias.clone())
        .ok_or_else(|| anyhow!("{CONSUMER_CODE}: {} does not import {} as an infrastructure package", dir.display(), root.display()))?;
    let compiled = infra::compile_at(dir, None)?;
    let Some(plan) = compiled.output.plan.as_ref().filter(|_| compiled.errors() == 0) else {
        eprint!("{}", render_diagnostics(&compiled.output.diagnostics, &compiled.input));
        bail!("{CONSUMER_CODE}: the importing project {} does not compile", dir.display());
    };
    Ok(ImporterConsumer::from_plan(&alias, plan))
}

// ---------------------------------------------------------------------------
// Report

/// The change and impact reports of a comparison.
pub struct Computed {
    pub change: SemanticChangeReport,
    pub impact: ImpactReport,
}

pub fn compute(before: &Side, after: &Side, consumers: &Consumers) -> Result<Computed> {
    let change = infrastructure_change(before.side(), after.side(), consumers.view()).map_err(|e| anyhow!("{}: {}", e.code, e.message))?;
    let impact =
        infrastructure_impact(&change, before.side(), after.side(), consumers.view()).map_err(|e| anyhow!("{}: {}", e.code, e.message))?;
    Ok(Computed { change, impact })
}

fn word(v: impl serde::Serialize) -> String {
    serde_json::to_value(v).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default()
}

/// The JSON section of a comparison.
pub fn section_json(before: &Side, after: &Side, consumers: &Consumers, computed: &Computed) -> Value {
    json!({
        "from": before.label,
        "to": after.label,
        "project": after.contract.namespace,
        "consumersRead": {
            "links": consumers.links.len(),
            "relinked": consumers.relinked.len(),
            "frontends": consumers.frontends.len(),
            "importers": consumers.importers.len(),
        },
        "change": computed.change,
        "impact": computed.impact,
    })
}

/// The text of a comparison.
pub fn section_human(before: &Side, after: &Side, computed: &Computed) -> String {
    let mut s = format!("Impact on {}: {} → {}\n", after.contract.namespace, before.label, after.label);
    let changes = &computed.change.changes;
    if changes.is_empty() {
        s.push_str("No infrastructure change.\n");
    } else {
        s.push_str(&format!("Changes ({}):\n", changes.len()));
        for c in changes {
            s.push_str(&format!("  {:<9} {:<18} {}  ({})\n", word(c.operation), word(c.impact), c.label, c.reason));
        }
    }
    let consumers = &computed.impact.consumers;
    if consumers.is_empty() {
        s.push_str("No consumer is affected.\n");
    } else {
        s.push_str(&format!("Consumers ({}):\n", consumers.len()));
        for c in consumers {
            s.push_str(&format!("  {:<24} {:<7} {}: {}\n", c.consumer, c.code, c.subject, c.reason));
        }
    }
    s
}

// ---------------------------------------------------------------------------
// Commands

/// `axiom infra impact`.
pub async fn run(start: &Path, args: &ImpactArgs, as_json: bool) -> Result<()> {
    let result = impact(start, args).await;
    emit("impact", as_json, result)
}

async fn impact(start: &Path, args: &ImpactArgs) -> std::result::Result<Done, Fail> {
    let root = infra_link::owning_root(start)
        .ok_or_else(|| Fail::new("AIN303", format!("no AxiomDeps.toml at or above {}", start.display())))?;
    if args.relink && args.to.is_some() {
        return Err(Fail::new("AXINFRA_CLI", "--relink compares with the project as it is now; leave out --to"));
    }
    // Both sides are read before anything is relinked: relinking rewrites
    // the build, which `--from` may name.
    let before = load_side(&root, &args.from).map_err(Fail::cli)?;
    let after = match &args.to {
        Some(spec) => load_side(&root, spec).map_err(Fail::cli)?,
        None => compile_side(&root, &HashMap::new(), root.display().to_string()).map_err(Fail::cli)?,
    };
    let mut consumers = Consumers {
        links: link_records(&root, args.env.as_deref()).map_err(Fail::cli)?,
        frontends: frontends(&root, &args.frontends).map_err(Fail::cli)?,
        importers: args.importers.iter().map(|d| importer(&root, d)).collect::<Result<_>>().map_err(Fail::cli)?,
        ..Default::default()
    };
    if args.relink {
        let project = infra_link::load_infra(&root, false).map_err(Fail::cli)?;
        let env = infra_link::select_environment(&project.plan, args.env.as_deref(), "--env").map_err(Fail::cli)?;
        consumers.relinked = infra_link::plan_mode_records(&project, &env, None).await.map_err(Fail::cli)?.unwrap_or_default();
    }
    let computed = compute(&before, &after, &consumers).map_err(Fail::cli)?;
    let mut j = section_json(&before, &after, &consumers, &computed);
    let mut human = section_human(&before, &after, &computed);
    if let Some(path) = &args.out {
        let bytes = impact_canonical_bytes(&computed.impact).map_err(|e| Fail::new(e.code, e.message))?;
        super::infra_engine::write_private(path, &bytes)?;
        j["out"] = json!(path);
        human.push_str(&format!("Wrote {}\n", path.display()));
    }
    Ok(Done::ok(j, human))
}

/// The old side of `infra plan --impact`: `from` when given, else the
/// project's last build (`.axiom/contracts/<name>.axiom`, read before the
/// plan rebuilds it).
pub fn plan_before(root: &Path, contract: &InfrastructureContractIR, from: Option<&str>) -> Result<Side> {
    if let Some(spec) = from {
        return load_side(root, spec);
    }
    let name = contract.namespace.rsplit('.').next().unwrap_or(&contract.namespace);
    let package = root.join(".axiom/contracts").join(format!("{name}.axiom"));
    if !package.is_file() {
        bail!(
            "{SIDE_CODE}: there is no earlier build of this project ({}) to compare with; pass --impact-from <OLD>",
            package.display()
        );
    }
    let mut side = file_side(&package)?;
    side.label = "last build".into();
    Ok(side)
}

/// The `impact` section of `infra plan --impact`: the old side against the
/// project now, with the environment's link records, the records the plan's
/// link step computed, and the project's frontends.
pub fn plan_section(
    root: &Path,
    env: &str,
    before: &Side,
    contract: &InfrastructureContractIR,
    plan: &Plan,
    relinked: &[LinkRecord],
) -> Result<(Value, String)> {
    let after = Side { label: "project".into(), contract: contract.clone(), plan: Some(plan.clone()) };
    let consumers = Consumers {
        links: link_records(root, Some(env))?,
        relinked: relinked.to_vec(),
        frontends: frontends(root, &[])?,
        importers: Vec::new(),
    };
    let computed = compute(before, &after, &consumers)?;
    Ok((section_json(before, &after, &consumers, &computed), section_human(before, &after, &computed)))
}
