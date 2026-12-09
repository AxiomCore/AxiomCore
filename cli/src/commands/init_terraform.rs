//! `axiom init <dir> --module axiom-terraform --from <tf-root> [--alias a]`:
//! a new infrastructure project that reads an existing Terraform or OpenTofu
//! root (IF7 design contract §4.1, TF6).
//!
//! Writes exactly two files into an empty (or new) `<dir>`:
//!
//! * `AxiomDeps.toml`: `type = "infrastructure"`, plus `[terraform.<alias>]`
//!   when `--alias` is given;
//! * `main.acore`: `amends "axiom-terraform:<rel>"` (or `use terraform`), a
//!   `terraform(evidence: TerraformEvidence.source)` line, and one
//!   commented-out `from:` line per resource the source-tier report calls
//!   `promotable`. Nothing is promoted: a generated file never claims
//!   ownership the author did not choose (TF6).
//!
//! The root is read through the compiler, with no evidence, no network and
//! no OpenTofu. The root must be inside the workspace (the folder of the
//! nearest `AxiomWorkspace.toml`), as the compiler requires (`AIN401`).
use acore::infrastructure::terraform::{RootRead, WORKSPACE_MANIFEST};
use anyhow::{bail, Context, Result};
use axiom_terraform::ir::{InstanceKey, InstanceSet, Mode, Resource};
use axiom_terraform::mapping;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// The `--module` value this file handles.
pub const MODULE: &str = "axiom-terraform";

const MANIFEST: &str = "AxiomDeps.toml";
const MAIN: &str = "main.acore";
const SECRET_PURPOSES: &str = "signRequest, authenticateHttp, verifyToken, connectDatabase or authenticateWorker";

/// Entry point from `main.rs`.
pub fn handle(dir: Option<&str>, module: &str, from: Option<&Path>, alias: Option<&str>) -> Result<()> {
    if module != MODULE {
        bail!("--from is only used with --module {MODULE} (got --module {module})");
    }
    let Some(dir) = dir else {
        bail!("axiom init --module {MODULE} needs the new project directory: axiom init <dir> --module {MODULE} --from <terraform-root>");
    };
    let Some(from) = from else {
        bail!("axiom init --module {MODULE} needs --from <terraform-root>, the folder holding the root's .tf files");
    };
    let written = run(Path::new(dir), from, alias)?;
    print!("{written}");
    if !written.errors.is_empty() {
        eprint!("{}", written.errors);
        bail!("the new project does not compile yet; fix the errors above, then run `axiom infra check --project {dir}`");
    }
    Ok(())
}

/// What [`run`] wrote, for the summary and the tests.
#[derive(Debug)]
pub struct Written {
    pub dir: PathBuf,
    /// The root as written in `main.acore` or the manifest, relative to `dir`.
    pub root: String,
    pub provider: &'static str,
    pub resources: usize,
    /// Resources the source-tier report calls `promotable`.
    pub promotable: usize,
    /// Commented-out `from:` lines written (one per instance).
    pub lines: usize,
    /// Notes written for promotable resources with no listable instance.
    pub notes: usize,
    /// Error diagnostics of the final compile, rendered (empty when clean).
    pub errors: String,
}

impl std::fmt::Display for Written {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "Created an infrastructure project in {} that reads the Terraform root {}.", self.dir.display(), self.root)?;
        writeln!(f, "  {MANIFEST}")?;
        writeln!(
            f,
            "  {MAIN}: {} resource{}, {} promotable; {} commented-out `from:` line{}, {} note{}",
            self.resources,
            if self.resources == 1 { "" } else { "s" },
            self.promotable,
            self.lines,
            if self.lines == 1 { "" } else { "s" },
            self.notes,
            if self.notes == 1 { "" } else { "s" }
        )?;
        writeln!(f, "Next:")?;
        writeln!(f, "  axiom infra import report --project {}   # what Axiom can read from the root", self.dir.display())?;
        writeln!(f, "  axiom infra import capture --project {} --plan   # optional: plan evidence for later tiers", self.dir.display())?;
        writeln!(f, "Uncomment a `from:` line to let Axiom bind that resource. Terraform keeps owning it.")
    }
}

/// Write the project; see the module documentation.
pub fn run(dir: &Path, from: &Path, alias: Option<&str>) -> Result<Written> {
    if let Some(a) = alias {
        check_alias(a)?;
    }
    let from_abs = from
        .canonicalize()
        .with_context(|| format!("--from {}: no such directory", from.display()))?;
    if !from_abs.is_dir() {
        bail!("--from {} is not a directory", from.display());
    }
    if !has_terraform_files(&from_abs)? {
        bail!("--from {} holds no .tf or .tf.json file directly in it; name the root folder itself", from.display());
    }

    let created = prepare_dir(dir)?;
    let result = write_project(dir, &from_abs, alias);
    if result.is_err() {
        // Leave the folder as it was: remove only what this command wrote.
        for name in [MANIFEST, MAIN] {
            let _ = fs::remove_file(dir.join(name));
        }
        if created {
            let _ = fs::remove_dir(dir);
        }
    }
    result
}

fn write_project(dir: &Path, from_abs: &Path, alias: Option<&str>) -> Result<Written> {
    let dir_abs = dir.canonicalize().with_context(|| format!("cannot resolve {}", dir.display()))?;
    let workspace = workspace_root(&dir_abs);
    if !from_abs.starts_with(&workspace) {
        let hint = match common_ancestor(&dir_abs, from_abs) {
            Some(c) => format!("; add an empty {WORKSPACE_MANIFEST} to {} (a folder holding both)", c.display()),
            None => String::new(),
        };
        bail!(
            "AIN401: the Terraform root {} is outside the workspace {} (the folder of the nearest {WORKSPACE_MANIFEST}, else the new project){hint}",
            from_abs.display(),
            workspace.display()
        );
    }
    let rel = relative(&dir_abs, from_abs);

    // First pass: read the root with a provisional provider; the provider
    // only matters to promotions, which are all commented out.
    fs::write(dir.join(MANIFEST), manifest(alias, &rel)).with_context(|| format!("cannot write {}", dir.join(MANIFEST).display()))?;
    let id = project_id(&dir_abs);
    let head = Head { id: &id, rel: &rel, alias, provider: "aws" };
    fs::write(dir.join(MAIN), main_source(&head, &[])).with_context(|| format!("cannot write {}", dir.join(MAIN).display()))?;
    let first = super::infra::compile_at(&dir_abs, None)?;
    let Some(read) = first.output.terraform.first() else {
        let text = super::infra::render_diagnostics(&first.output.diagnostics, &first.input);
        bail!("cannot read the Terraform root {rel}:\n{text}");
    };
    let provider = provider_kind(read);
    let lines = promotable_lines(read, &reference_prefix(alias));
    let resources = read.ir.resources.iter().filter(|r| r.mode == Mode::Managed).count();
    let promotable = read
        .ir
        .resources
        .iter()
        .filter(|r| r.mode == Mode::Managed && mapping::report_result(r).0 == "promotable")
        .count();
    let notes = lines.iter().filter(|l| l.address.is_none()).count();
    let line_count = lines.len() - notes;

    let head = Head { provider, ..head };
    fs::write(dir.join(MAIN), main_source(&head, &lines)).with_context(|| format!("cannot write {}", dir.join(MAIN).display()))?;
    let last = super::infra::compile_at(&dir_abs, None)?;
    let errors: Vec<_> = last.output.diagnostics.iter().filter(|d| d.is_error()).cloned().collect();
    let errors = if errors.is_empty() { String::new() } else { super::infra::render_diagnostics(&errors, &last.input) };
    Ok(Written { dir: dir.to_path_buf(), root: rel, provider, resources, promotable, lines: line_count, notes, errors })
}

/// Refuse a non-empty `dir`; create it when missing. True when created.
fn prepare_dir(dir: &Path) -> Result<bool> {
    match fs::metadata(dir) {
        Ok(m) if !m.is_dir() => bail!("{} exists and is not a directory", dir.display()),
        Ok(_) => {
            let mut entries = fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))?;
            if entries.next().is_some() {
                bail!("{} is not empty; axiom init --module {MODULE} writes only into an empty or new folder", dir.display());
            }
            Ok(false)
        }
        Err(_) => {
            fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
            Ok(true)
        }
    }
}

fn has_terraform_files(dir: &Path) -> Result<bool> {
    for entry in fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (name.ends_with(".tf") || name.ends_with(".tf.json")) && entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The compiler's workspace root (acore `project.rs`): the nearest folder at
/// or above the project holding `AxiomWorkspace.toml`, else the project.
fn workspace_root(project: &Path) -> PathBuf {
    let mut dir = project.to_path_buf();
    loop {
        if dir.join(WORKSPACE_MANIFEST).is_file() {
            return dir;
        }
        if !dir.pop() {
            return project.to_path_buf();
        }
    }
}

fn common_ancestor(a: &Path, b: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for (x, y) in a.components().zip(b.components()) {
        if x != y {
            break;
        }
        out.push(x.as_os_str());
    }
    (out.components().count() > 1).then_some(out)
}

/// `to` relative to `from` (both absolute and canonical), `/`-separated.
fn relative(from: &Path, to: &Path) -> String {
    let f: Vec<Component> = from.components().collect();
    let t: Vec<Component> = to.components().collect();
    let common = f.iter().zip(&t).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> = std::iter::repeat_n("..".to_string(), f.len() - common).collect();
    parts.extend(t[common..].iter().map(|c| c.as_os_str().to_string_lossy().into_owned()));
    if parts.is_empty() {
        ".".into()
    } else {
        parts.join("/")
    }
}

/// `[terraform.*]` aliases: `[a-z][a-z0-9-]{0,62}` (the manifest rule).
fn check_alias(alias: &str) -> Result<()> {
    let b = alias.as_bytes();
    let ok = !b.is_empty()
        && b.len() <= 63
        && b[0].is_ascii_lowercase()
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-');
    if !ok {
        bail!("AIN131: --alias `{alias}` must match [a-z][a-z0-9-]{{0,62}}");
    }
    Ok(())
}

/// The `use terraform` name for a manifest alias: `legacy-net` → `LegacyNet`.
fn alias_name(alias: &str) -> String {
    alias
        .split('-')
        .filter(|s| !s.is_empty())
        .map(|s| {
            let mut c = s.chars();
            c.next().map(|f| f.to_ascii_uppercase().to_string() + c.as_str()).unwrap_or_default()
        })
        .collect()
}

fn reference_prefix(alias: Option<&str>) -> String {
    alias.map(alias_name).unwrap_or_else(|| "Terraform".into())
}

/// A valid project id from the folder name (lower-case segments).
fn project_id(dir: &Path) -> String {
    let name = dir.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    let mut id = String::new();
    for c in name.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            id.push(c);
        } else if !id.is_empty() && !id.ends_with('-') {
            id.push('-');
        }
    }
    let id = id.trim_end_matches('-').to_string();
    if id.starts_with(|c: char| c.is_ascii_lowercase()) {
        id
    } else {
        format!("infra-{}", id).trim_end_matches('-').to_string()
    }
}

fn manifest(alias: Option<&str>, rel: &str) -> String {
    let mut s = String::from("type = \"infrastructure\"\ntargets = [\"server\"]\n");
    if let Some(a) = alias {
        s.push_str(&format!("\n[terraform.{a}]\npath = {}\n", toml_string(rel)));
    }
    s
}

fn toml_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

/// The provider kind of the root's resources (most frequent family).
fn provider_kind(read: &RootRead) -> &'static str {
    let mut counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    for r in read.ir.resources.iter().filter(|r| r.mode == Mode::Managed) {
        let family = match r.provider.local_name.as_str() {
            "aws" => "aws",
            "google" | "google-beta" => "gcp",
            // `ProviderKind.cloudflare` is not available yet: no vote.
            _ => continue,
        };
        *counts.entry(family).or_default() += 1;
    }
    // Ties: the first in name order (BTreeMap), so the result is stable.
    let mut best: Option<(&'static str, usize)> = None;
    for (k, n) in counts {
        if best.is_none_or(|(_, b)| n > b) {
            best = Some((k, n));
        }
    }
    best.map(|(k, _)| k).unwrap_or("aws")
}

struct Head<'a> {
    id: &'a str,
    rel: &'a str,
    alias: Option<&'a str>,
    provider: &'static str,
}

/// One line of the promotion list: a commented-out declaration, or a note.
#[derive(Debug)]
struct Line {
    /// The Terraform address promoted, when the line is a declaration.
    address: Option<String>,
    text: String,
}

fn main_source(h: &Head<'_>, lines: &[Line]) -> String {
    let mut s = String::new();
    match h.alias {
        None => s.push_str(&format!("amends {}\n", serde_json::to_string(&format!("axiom-terraform:{}", h.rel)).unwrap_or_default())),
        Some(a) => s.push_str(&format!("use terraform {} from {}\n", alias_name(a), serde_json::to_string(a).unwrap_or_default())),
    }
    s.push_str(&format!("project(id: {}, version: \"0.1.0\")\n", serde_json::to_string(h.id).unwrap_or_default()));
    s.push_str(&format!("provider cloud(kind: ProviderKind.{})\n", h.provider));
    s.push_str("environment dev(mode: EnvironmentMode.emulated)\n");
    match h.alias {
        None => s.push_str("terraform(evidence: TerraformEvidence.source)\n"),
        Some(a) => s.push_str(&format!("terraform(root: {}, evidence: TerraformEvidence.source)\n", alias_name(a))),
    }
    if lines.is_empty() {
        return s;
    }
    s.push_str(
        "\n// Resources Axiom can bind. Uncomment a line to promote that resource:\n\
         // Axiom then reads it as the declared kind, and Terraform keeps owning it.\n",
    );
    for l in lines {
        s.push_str(&l.text);
        s.push('\n');
    }
    s
}

/// One commented-out line per `promotable` resource instance (TF6), in
/// address order. Instances the source tier cannot list get a note instead.
fn promotable_lines(read: &RootRead, prefix: &str) -> Vec<Line> {
    let mut used: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    let mut resources: Vec<&Resource> = read.ir.resources.iter().filter(|r| r.mode == Mode::Managed).collect();
    resources.sort_by(|a, b| a.address.cmp(&b.address));
    for r in resources {
        let (word, Some(kind)) = mapping::report_result(r) else { continue };
        if word != "promotable" {
            continue;
        }
        let Some(module_selectors) = module_selectors(read, r) else {
            out.push(Line { address: None, text: format!("// {}: its module's instances are not known from source alone; capture evidence, then add a `from:` line", r.address) });
            continue;
        };
        let keys = match &r.instances {
            InstanceSet::Decided(d) => d.keys.clone(),
            InstanceSet::Conditional(_) => {
                out.push(Line { address: None, text: format!("// {}: its instances are not known from source alone; capture evidence, then add a `from:` line", r.address) });
                continue;
            }
        };
        if keys.is_empty() || module_selectors.is_empty() {
            out.push(Line { address: None, text: format!("// {}: no instances with the variables' defaults; give their values in `vars:` or capture evidence, then add a `from:` line", r.address) });
            continue;
        }
        for (module_path, module_keys) in &module_selectors {
            for key in &keys {
                let address = format!("{module_path}{}.{}{}", r.ty, r.name, key.suffix());
                let name = unique(&mut used, &declaration_name(r, module_keys, key));
                let purpose = if kind == "secret" { ", purpose: SecretPurpose.signRequest" } else { "" };
                let mut text = format!("// {kind} {name}(from: {prefix}.{address}{purpose})");
                if kind == "secret" {
                    text.push_str(&format!("  // pick the purpose: {SECRET_PURPOSES}"));
                }
                out.push(Line { address: Some(address), text });
            }
        }
    }
    out
}

/// The `module.<m>[sel].` prefixes of a resource's instances, each with its
/// module instance keys; `None` when a module on its path has instances the
/// source tier cannot list. A module segment of the resource's module
/// address may already carry its key (`module.site[0]`); otherwise the
/// module call's instance set gives the keys.
fn module_selectors(read: &RootRead, r: &Resource) -> Option<Vec<(String, Vec<InstanceKey>)>> {
    let mut prefixes: Vec<(String, Vec<InstanceKey>)> = vec![(String::new(), Vec::new())];
    let Some(module) = r.module.as_deref() else { return Some(prefixes) };
    let mut config = String::new();
    for (name, key) in module_segments(module)? {
        config = if config.is_empty() { format!("module.{name}") } else { format!("{config}.module.{name}") };
        let keys: Vec<InstanceKey> = match key {
            Some(k) => vec![k],
            None => {
                let call = read.ir.modules.iter().find(|c| c.address == config)?;
                let InstanceSet::Decided(d) = &call.instances else { return None };
                d.keys.clone()
            }
        };
        let name = name.as_str();
        let keys = &keys;
        prefixes = prefixes
            .iter()
            .flat_map(|(p, ks)| {
                keys.iter().map(move |k| {
                    let mut all = ks.clone();
                    all.push(k.clone());
                    (format!("{p}module.{name}{}.", k.suffix()), all)
                })
            })
            .collect();
    }
    Some(prefixes)
}

/// `module.a[0].module.b["x"]` → `[("a", Some(0)), ("b", Some("x"))]`.
fn module_segments(module: &str) -> Option<Vec<(String, Option<InstanceKey>)>> {
    let mut out = Vec::new();
    let mut rest = module;
    while !rest.is_empty() {
        rest = rest.strip_prefix("module.")?;
        let end = rest.find(['[', '.']).unwrap_or(rest.len());
        let name = rest[..end].to_string();
        rest = &rest[end..];
        let mut key = None;
        if rest.starts_with('[') {
            let close = if rest[1..].starts_with('"') {
                // A quoted key may hold `]`: find the closing quote first.
                let q = rest[2..].find('"')? + 2;
                rest[q..].find(']')? + q
            } else {
                rest.find(']')?
            };
            let inner = &rest[1..close];
            key = Some(if let Ok(s) = serde_json::from_str::<String>(inner) {
                InstanceKey::String(s)
            } else {
                InstanceKey::Int(inner.to_string())
            });
            rest = &rest[close + 1..];
        }
        rest = rest.strip_prefix('.').unwrap_or(rest);
        out.push((name, key));
    }
    Some(out)
}

/// An Acore declaration name: lowerCamel of the Terraform name, the module
/// and resource instance keys' words appended (`backups["asia-south1"]` →
/// `backupsAsiaSouth1`).
fn declaration_name(r: &Resource, module_keys: &[InstanceKey], key: &InstanceKey) -> String {
    let mut words: Vec<String> = split_words(&r.name);
    for k in module_keys.iter().chain(std::iter::once(key)) {
        match k {
            InstanceKey::None(_) => {}
            InstanceKey::Int(i) => words.push(i.clone()),
            InstanceKey::String(s) => words.extend(split_words(s)),
        }
    }
    let mut name = String::new();
    for (i, w) in words.iter().enumerate() {
        if i == 0 {
            name.push_str(&w.to_ascii_lowercase());
        } else {
            let mut c = w.chars();
            if let Some(f) = c.next() {
                name.push(f.to_ascii_uppercase());
                name.push_str(&c.as_str().to_ascii_lowercase());
            }
        }
    }
    if !name.starts_with(|c: char| c.is_ascii_lowercase()) {
        name.insert_str(0, "r");
    }
    name
}

fn split_words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_string).collect()
}

fn unique(used: &mut BTreeSet<String>, name: &str) -> String {
    let mut candidate = name.to_string();
    let mut n = 2;
    while !used.insert(candidate.clone()) {
        candidate = format!("{name}{n}");
        n += 1;
    }
    candidate
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_paths() {
        assert_eq!(alias_name("legacy-net"), "LegacyNet");
        assert_eq!(alias_name("app"), "App");
        assert!(check_alias("legacy-net").is_ok());
        assert!(check_alias("Legacy").is_err() && check_alias("1a").is_err() && check_alias("").is_err());
        assert_eq!(project_id(Path::new("/x/My Infra_2")), "my-infra-2");
        assert_eq!(project_id(Path::new("/x/2026")), "infra-2026");
        assert_eq!(relative(Path::new("/w/apps/infra"), Path::new("/w/tf/root")), "../../tf/root");
        assert_eq!(common_ancestor(Path::new("/w/a/b"), Path::new("/w/c")), Some(PathBuf::from("/w")));
        assert_eq!(common_ancestor(Path::new("/a"), Path::new("/b")), None);
        let mut used = BTreeSet::new();
        assert_eq!(unique(&mut used, "logs"), "logs");
        assert_eq!(unique(&mut used, "logs"), "logs2");
        assert_eq!(split_words("asia-south1"), vec!["asia", "south1"]);
        let segs = module_segments("module.a[0].module.b[\"x.y\"].module.c").unwrap();
        assert_eq!(segs.len(), 3);
        assert_eq!((segs[0].0.as_str(), segs[0].1.as_ref().map(InstanceKey::suffix)), ("a", Some("[0]".to_string())));
        assert_eq!(segs[1].1.as_ref().map(InstanceKey::suffix), Some("[\"x.y\"]".to_string()));
        assert!(segs[2].1.is_none());
        assert_eq!(manifest(Some("net"), "../tf"), "type = \"infrastructure\"\ntargets = [\"server\"]\n\n[terraform.net]\npath = \"../tf\"\n");
    }
}
