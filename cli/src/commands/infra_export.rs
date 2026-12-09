//! `axiom infra export --format tf-json`: one environment of the project as
//! declarative `.tf.json` files (IF16 TD-12; part 60 §6.6). Experimental.
//!
//! The compiler builds the files (`acore::infrastructure::export::tf_json`,
//! the reverse of the curated mappings); this command writes them under
//! `--out` (a folder inside the project) and records their digests in the
//! emit lock `.axiom/terraform/emit.lock.json`. A later compile that finds a
//! recorded file changed fails with `AIN489`; a kind with no Terraform form
//! (a workload, a database, …) is `AIN490` and nothing is written.
//!
//! The emitted files are for the team's Terraform pipeline: Axiom never
//! applies them. Secrets are emitted as containers only, never a version or
//! a value.
use anyhow::{Context, Result};
use axiom_terraform::emit::{EmitLock, EMIT_LOCK_PATH, FORMAT_TF_JSON};
use clap::{Args, ValueEnum};
use serde_json::json;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

/// Write the project's resources for one environment in a Terraform format.
#[derive(Debug, Args)]
pub struct ExportArgs {
    /// Output format. `tf-json` is the only one.
    #[arg(long, value_enum)]
    pub format: ExportFormat,
    /// Environment to export (default: the single environment).
    #[arg(long = "env", value_name = "NAME")]
    pub env: Option<String>,
    /// Folder for the files, inside the project (default: `terraform/<env>`).
    #[arg(long, value_name = "DIR")]
    pub out: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ExportFormat {
    TfJson,
}

fn failed(message: impl Into<String>) -> anyhow::Error {
    super::auth::Exit { code: 1, message: message.into() }.into()
}

fn out(text: impl std::fmt::Display) -> Result<()> {
    let mut w = std::io::stdout().lock();
    match write!(w, "{text}").and_then(|()| w.flush()) {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Err(super::infra::ClosedPipe.into()),
        other => Ok(other?),
    }
}

/// `--out` as a plain project-relative path (`terraform/dev`). An absolute
/// path must lie inside the project.
pub fn project_relative(root: &Path, given: &Path) -> Result<String> {
    let rel: PathBuf = if given.is_absolute() {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let mut existing = given.to_path_buf();
        let mut rest = vec![];
        while !existing.exists() {
            match (existing.file_name().map(|n| n.to_os_string()), existing.parent()) {
                (Some(n), Some(p)) => {
                    rest.push(n);
                    existing = p.to_path_buf();
                }
                _ => break,
            }
        }
        let mut full = existing.canonicalize().unwrap_or(existing);
        for n in rest.into_iter().rev() {
            full.push(n);
        }
        full.strip_prefix(&root)
            .map(Path::to_path_buf)
            .map_err(|_| failed(format!("`--out {}` is outside the project {}; emitted files live inside it", given.display(), root.display())))?
    } else {
        given.to_path_buf()
    };
    let mut parts = vec![];
    for c in rel.components() {
        match c {
            Component::Normal(p) => parts.push(p.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => return Err(failed(format!("`--out {}` must be a folder inside the project (no `..`)", given.display()))),
        }
    }
    if parts.is_empty() {
        return Err(failed("`--out` must name a folder inside the project, not the project folder itself"));
    }
    if parts[0] == ".axiom" {
        return Err(failed("`--out` may not be inside `.axiom`"));
    }
    Ok(parts.join("/"))
}

pub fn execute(args: &ExportArgs, project: Option<&Path>, entry: Option<&str>, as_json: bool) -> Result<()> {
    let ExportFormat::TfJson = args.format;
    let start = project.map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    let mut compiled = super::infra::compile_at(&start, entry)?;
    // AIN489 (an emitted file edited by hand) does not block the export
    // that rewrites those files; every other error does.
    let blocking: Vec<&acore::infrastructure::Diagnostic> = compiled.output.diagnostics.iter().filter(|d| d.is_error() && d.code != "AIN489").collect();
    if !blocking.is_empty() {
        eprint!("{}", super::infra::render_diagnostics(&compiled.output.diagnostics, &compiled.input));
        return Err(failed(format!("the project has {} error(s); nothing was exported", blocking.len())));
    }
    let overwritten: Vec<String> = compiled.output.diagnostics.iter().filter(|d| d.code == "AIN489").map(|d| d.file.clone()).collect();
    if !overwritten.is_empty() {
        // The compiler builds no plan beside an error: compile again without
        // the emit lock, whose check is the only failure.
        compiled.input.files.remove(acore::infrastructure::project::EMIT_LOCK);
        compiled.output = acore::infrastructure::compile(&compiled.input);
    }
    let Some(plan) = compiled.output.plan.as_ref() else {
        return Err(failed("the project produced no plan; nothing was exported"));
    };
    let env = match &args.env {
        Some(e) => e.clone(),
        None => match plan.environments.as_slice() {
            [one] => one.name.clone(),
            many => {
                let names: Vec<&str> = many.iter().map(|e| e.name.as_str()).collect();
                return Err(failed(format!("the project declares {} environments; pass --env (one of: {})", names.len(), names.join(", "))));
            }
        },
    };
    let root = compiled.root.clone();
    let out_dir = match &args.out {
        Some(o) => project_relative(&root, o)?,
        None => format!("terraform/{env}"),
    };
    let entry_file = compiled.input.entry.clone().unwrap_or_else(|| "main.acore".to_string());
    let emitted = match acore::infrastructure::export::tf_json(plan, &env, &out_dir, &entry_file) {
        Ok(e) => e,
        Err(diags) => {
            eprint!("{}", super::infra::render_diagnostics(&diags, &compiled.input));
            let first = diags.first().map(|d| format!("{}: {}", d.code, d.message)).unwrap_or_else(|| "AIN490: nothing to export".into());
            return Err(failed(format!("{first}; nothing was exported")));
        }
    };
    let lock = emitted.lock.clone().context("the emitter returned no lock")?;
    // Files the previous export of this folder recorded but this one does
    // not write are removed (only those: nothing else under --out is touched).
    let lock_path = root.join(EMIT_LOCK_PATH);
    let mut removed = vec![];
    if let Ok(bytes) = std::fs::read(&lock_path) {
        if let Ok(old) = EmitLock::parse(&bytes) {
            for f in old.files {
                let in_out = f.path.starts_with(&format!("{out_dir}/"));
                if in_out && !lock.files.iter().any(|n| n.path == f.path) {
                    let p = root.join(&f.path);
                    if p.is_file() {
                        std::fs::remove_file(&p).with_context(|| format!("remove {}", p.display()))?;
                        removed.push(f.path);
                    }
                }
            }
        }
    }
    let mut written = vec![];
    for f in &emitted.files {
        let path = root.join(&f.path);
        write_file(&path, &f.bytes)?;
        written.push(json!({"path": f.path, "sha256": axiom_terraform::canon::sha256_hex(&f.bytes)}));
    }
    write_file(&lock_path, &lock.to_bytes())?;
    if as_json {
        let doc = json!({"command": "export", "format": FORMAT_TF_JSON, "environment": env, "out": out_dir, "files": written,
                         "lock": EMIT_LOCK_PATH, "contractSha256": lock.contract_sha256, "removed": removed,
                         "replacedEdits": overwritten});
        return out(format_args!("{}\n", serde_json::to_string_pretty(&doc)?));
    }
    let mut text = format!("Exported `{env}` as {} file(s) under {out_dir}/ (emit lock {EMIT_LOCK_PATH})\n", emitted.files.len());
    for f in &emitted.files {
        text.push_str(&format!("  {}\n", f.path));
    }
    if !removed.is_empty() {
        text.push_str(&format!("Removed files of the previous export: {}\n", removed.join(", ")));
    }
    if !overwritten.is_empty() {
        text.push_str(&format!("Replaced hand edits (AIN489): {}\n", overwritten.join(", ")));
    }
    text.push_str("These files are for your Terraform pipeline; Axiom never applies them. Editing one makes `axiom infra check` fail (AIN489) until you export again.\n");
    out(text)
}

/// Staged write and rename (0644 files; folders created as needed).
fn write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("path has no parent")?;
    std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    if path.is_symlink() || path.is_dir() {
        return Err(failed(format!("{} is not a regular file; nothing more was written", path.display())));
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_must_be_a_plain_project_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(project_relative(root, Path::new("terraform/dev")).unwrap(), "terraform/dev");
        assert_eq!(project_relative(root, Path::new("./tf")).unwrap(), "tf");
        assert_eq!(project_relative(root, &root.join("a/b")).unwrap(), "a/b");
        assert!(project_relative(root, Path::new("../x")).is_err());
        assert!(project_relative(root, Path::new(".")).is_err());
        assert!(project_relative(root, Path::new(".axiom/x")).is_err());
        assert!(project_relative(root, Path::new("/elsewhere/x")).is_err());
    }
}
