//! `axiom server package --target function-*` (IF12 DC12-11, DC12-12).
//!
//! *AWS* (`function-aws-amd64`, `function-aws-arm64`): one zip, never an image. It holds
//! `bootstrap` (the Linux `axiom-server-host` for the target's architecture, mode 0755;
//! [`super::server_bootstrap`]) and `bundle/`, the verified release bundle sealed with
//! that same executable (`release::package_function`). Lambda (`provided.al2023`) runs
//! `bootstrap` with no arguments; it serves the bundle under `$LAMBDA_TASK_ROOT/bundle`.
//! The zip is reproducible: sorted entries, fixed times and modes, so the same inputs
//! give the same sha256, which is the engine's upload key (`<sha256>.zip`).
//!
//! *GCP* (`function-gcp-amd64`): a Cloud Run service from the IF10 container image
//! under the function contract. The plan is assessed against the function profile
//! (its refusals apply), then the ordinary `container-amd64` packaging runs; the
//! service sets `AXIOM_FUNCTION_CONTRACT=1`. See [`gcp_assessment`].
use anyhow::{ensure, Context, Result};
use axiom_lib::{backend::*, contract::AxiomFile};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    path::{Path, PathBuf},
};

pub(super) const FORMAT: &str = "axiom-function-zip/v1";
/// The image target a GCP function is packaged as (DC12-12).
pub(super) const GCP_IMAGE_TARGET: &str = "container-amd64";

pub(super) fn is_aws(target: &str) -> bool {
    is_function_target(target) && target.starts_with("function-aws-")
}
pub(super) fn is_gcp(target: &str) -> bool {
    is_function_target(target) && target.starts_with("function-gcp-")
}

/// The AWS function zip at `output` (a new file). Returns the summary the CLI prints.
pub(super) fn package_aws(contract: &Path, plan: &Path, deployment: &Path, bindings: Option<&Path>, target: &str, output: &Path) -> Result<serde_json::Value> {
    ensure!(is_aws(target), "{target} is not an AWS function target");
    ensure!(std::fs::symlink_metadata(output).is_err(), "choose a new function zip path; existing packages are immutable");
    let bootstrap = super::server_bootstrap::select(target)?;
    let parent = output.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let staging = tempfile::Builder::new().prefix(".axiom-function-").tempdir_in(parent)?;
    let bundle = staging.path().join("bundle");
    let release = axiom_server::release::package_function(contract, plan, deployment, bindings, target, &bootstrap.path, &bundle)?;
    let boot = std::fs::read(&bootstrap.path)?;
    ensure!(hex::encode(Sha256::digest(&boot)) == bootstrap.sha256, "the function bootstrap changed while packaging");
    let zipped = staging.path().join("function.zip");
    let unzipped = write_zip(&zipped, &boot, &bundle)?;
    ensure!(
        unzipped <= LAMBDA_RELEASE_BYTES as u64,
        "AXPACKAGE_FUNCTION_TOO_LARGE: the function unzips to {unzipped} bytes; Lambda allows {LAMBDA_RELEASE_BYTES}"
    );
    let data = std::fs::read(&zipped)?;
    let sha256 = hex::encode(Sha256::digest(&data));
    std::fs::rename(&zipped, output).with_context(|| format!("write {}", output.display()))?;
    Ok(json!({
        "format": FORMAT,
        "function": output,
        "target": target,
        "sha256": sha256,
        "bytes": data.len(),
        "unzippedBytes": unzipped,
        "uploadKey": format!("{sha256}.zip"),
        "bootstrap": {"sha256": bootstrap.sha256, "source": bootstrap.source, "entry": "bootstrap"},
        "bundle": {"entry": "bundle/", "planSha256": release["planSha256"], "profile": release["profile"], "platform": release["platform"]},
        "preflight": "passed",
        "provisioning": "not-performed",
        "publication": "not-performed",
    }))
}

/// GCP (DC12-12): the plan must be compatible with `target`'s function profile
/// before the IF10 image is packaged. Returns the note the CLI adds to its output.
pub(super) fn gcp_assessment(contract: &Path, plan: &Path, deployment: &Path, bindings: Option<&Path>, target: &str) -> Result<serde_json::Value> {
    ensure!(is_gcp(target), "{target} is not a GCP function target");
    fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
        Ok(axiom_server::serve::read_json(path, 16_777_216)?)
    }
    let (c, p, d): (AxiomFile, ServerPlan, Deployment) = (read(contract)?, read(plan)?, read(deployment)?);
    let b: Option<ActionBindings> = bindings.map(read).transpose()?;
    let profile = axiom_server::release::selected_target(target, axiom_server::container::RUNTIME_VERSION)?;
    let assessment = assess_target(&c, &p, Some(&d), b.as_ref(), &profile, None)?;
    assessment.require_compatible()?;
    Ok(json!({"target": target, "assessment": "compatible", "targetSha256": assessment.target_sha256, "imageTarget": GCP_IMAGE_TARGET, "env": {axiom_server::function::CONTRACT_ENV: "1"}}))
}

/// Every file under `root`, relative and sorted, with directories (`a/`) first.
fn entries(root: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut found = vec![];
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            let relative = path.strip_prefix(root)?.to_str().context("release paths are UTF-8")?.replace('\\', "/");
            let metadata = std::fs::symlink_metadata(&path)?;
            ensure!(!metadata.file_type().is_symlink(), "release paths cannot contain symlinks");
            if metadata.is_dir() {
                found.push((format!("{relative}/"), path.clone()));
                pending.push(path);
            } else {
                found.push((relative, path));
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Writes the zip; returns the unzipped size. Times are the zip epoch (1980-01-01),
/// modes fixed: 0755 for `bootstrap`, `bundle/bin/axiom` and directories, 0644 for
/// data (Lambda's runtime user is not the file owner, so data is world-readable).
fn write_zip(path: &Path, bootstrap: &[u8], bundle: &Path) -> Result<u64> {
    use zip::{write::FileOptions, CompressionMethod, DateTime};
    let options = |mode: u32| FileOptions::default().compression_method(CompressionMethod::Deflated).last_modified_time(DateTime::default()).unix_permissions(mode);
    let mut zip = zip::ZipWriter::new(std::fs::File::create(path)?);
    zip.start_file("bootstrap", options(0o755))?;
    zip.write_all(bootstrap)?;
    let mut total = bootstrap.len() as u64;
    zip.add_directory("bundle/", options(0o755))?;
    for (name, source) in entries(bundle)? {
        let name = format!("bundle/{name}");
        if name.ends_with('/') {
            zip.add_directory(name, options(0o755))?;
            continue;
        }
        let data = std::fs::read(&source)?;
        total += data.len() as u64;
        zip.start_file(name.as_str(), options(if name == "bundle/bin/axiom" { 0o755 } else { 0o644 }))?;
        zip.write_all(&data)?;
    }
    zip.finish()?.sync_all()?;
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_zip_is_reproducible_and_carries_modes() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("bundle");
        std::fs::create_dir_all(bundle.join("bin")).unwrap();
        std::fs::create_dir_all(bundle.join("assets")).unwrap();
        std::fs::write(bundle.join("bin/axiom"), b"host").unwrap();
        std::fs::write(bundle.join("release.json"), b"{}").unwrap();
        std::fs::write(bundle.join("assets/a.wasm"), b"wasm").unwrap();
        let (a, b) = (dir.path().join("a.zip"), dir.path().join("b.zip"));
        assert_eq!(write_zip(&a, b"host", &bundle).unwrap(), 14);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        write_zip(&b, b"host", &bundle).unwrap();
        assert_eq!(std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap());
        let mut archive = zip::ZipArchive::new(std::fs::File::open(&a).unwrap()).unwrap();
        let names = (0..archive.len()).map(|i| archive.by_index(i).unwrap().name().to_owned()).collect::<Vec<_>>();
        assert_eq!(names, ["bootstrap", "bundle/", "bundle/assets/", "bundle/assets/a.wasm", "bundle/bin/", "bundle/bin/axiom", "bundle/release.json"]);
        let mode = |archive: &mut zip::ZipArchive<std::fs::File>, name: &str| archive.by_name(name).unwrap().unix_mode().unwrap() & 0o777;
        assert_eq!(mode(&mut archive, "bootstrap"), 0o755);
        assert_eq!(mode(&mut archive, "bundle/bin/axiom"), 0o755);
        assert_eq!(mode(&mut archive, "bundle/release.json"), 0o644);
        assert!(is_aws("function-aws-arm64") && !is_aws("function-gcp-amd64") && is_gcp("function-gcp-amd64") && !is_gcp("container-amd64"));
    }
}
