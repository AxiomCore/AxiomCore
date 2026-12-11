//! The Linux `axiom-server-host` a function zip carries as `bootstrap` (IF12 DC12-11).
//! The release plane publishes one executable per runtime version and architecture,
//! `axiom-server-host-<version>-linux-<arch>`, and writes its sha256 into
//! `function-bootstrap.json` before it builds this CLI, so each CLI release pins exactly
//! one bootstrap per architecture (like the builder pin, `server_builder.rs`). Publishing
//! is owner-gated (L12-3): until it happens every pin is `null`, and only test and debug
//! builds can package a function, from `AXIOM_FUNCTION_BOOTSTRAP=<path>`.
use anyhow::{bail, ensure, Context, Result};
use axiom_server::container::RUNTIME_VERSION;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

const PIN: &str = include_str!("../../function-bootstrap.json");
/// Test and debug builds: a locally built `axiom-server-host` to seal as `bootstrap`.
pub(super) const OVERRIDE_ENV: &str = "AXIOM_FUNCTION_BOOTSTRAP";
/// Published executables are bounded like a release runtime file.
const MAX_BYTES: u64 = 268_435_456;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Pin {
    format: String,
    runtime_version: String,
    /// `<baseUrl>/axiom-server-host-<version>-linux-<arch>` is the published executable.
    base_url: String,
    /// `linux-<arch>` → sha256 (hex) of that executable; `null` until published.
    artifacts: BTreeMap<String, Option<String>>,
}

/// The bootstrap a function package seals, and where it came from.
#[derive(Debug)]
pub(super) struct Selected {
    pub path: PathBuf,
    pub sha256: String,
    /// `cli-release` (the pinned, published executable) or `override`
    /// (`AXIOM_FUNCTION_BOOTSTRAP`, test and debug builds only).
    pub source: &'static str,
}

/// `amd64` or `arm64` for a function target (`function-<cloud>-<arch>`).
pub(super) fn architecture(target: &str) -> Result<&'static str> {
    match target.rsplit_once('-').map(|(_, arch)| arch) {
        Some("amd64") => Ok("amd64"),
        Some("arm64") => Ok("arm64"),
        _ => bail!("{target} names no function architecture"),
    }
}

fn pin(text: &str) -> Result<Pin> {
    let pin: Pin = serde_json::from_str(text).context("function-bootstrap.json")?;
    ensure!(pin.format == "axiom-function-bootstrap-pin/v1", "unsupported function bootstrap pin format");
    for digest in pin.artifacts.values().flatten() {
        ensure!(digest.len() == 64 && digest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')), "function-bootstrap.json: a pin is a lowercase sha256");
    }
    Ok(pin)
}

/// The bootstrap for `target`: `AXIOM_FUNCTION_BOOTSTRAP` in a test or debug build of
/// this CLI, else the executable this CLI release pins (fetched once into the user cache
/// and verified by sha256). A release CLI refuses the override.
pub(super) fn select(target: &str) -> Result<Selected> {
    let cache = dirs::cache_dir().map(|root| root.join("axiom/function-bootstrap/v1"));
    select_from(PIN, target, std::env::var_os(OVERRIDE_ENV).map(PathBuf::from), cfg!(debug_assertions), cache.as_deref(), &fetch)
}

fn select_from(
    text: &str,
    target: &str,
    explicit: Option<PathBuf>,
    debug_build: bool,
    cache: Option<&Path>,
    fetch: &dyn Fn(&str) -> Result<Vec<u8>>,
) -> Result<Selected> {
    let arch = architecture(target)?;
    let pin = pin(text)?;
    if let Some(path) = explicit {
        ensure!(
            debug_build,
            "AXPACKAGE_BOOTSTRAP_OVERRIDE_REFUSED: {OVERRIDE_ENV} is honoured only by test and debug builds of the CLI; a release CLI seals the bootstrap it pins"
        );
        ensure!(!path.as_os_str().is_empty(), "{OVERRIDE_ENV} is empty");
        let data = read(&path)?;
        return Ok(Selected { path, sha256: hex::encode(Sha256::digest(&data)), source: "override" });
    }
    let name = format!("axiom-server-host-{RUNTIME_VERSION}-linux-{arch}");
    let Some(digest) = (pin.runtime_version == RUNTIME_VERSION).then(|| pin.artifacts.get(&format!("linux-{arch}")).cloned().flatten()).flatten() else {
        bail!(
            "AXPACKAGE_BOOTSTRAP_UNPINNED: this CLI build pins no published {name} for {target}; publishing the function bootstrap is owner-gated (L12-3). Test and debug builds of the CLI take {OVERRIDE_ENV}=<path to a Linux axiom-server-host>"
        )
    };
    let cache = cache.context("no user cache directory for the function bootstrap")?;
    let path = cache.join(&digest);
    if let Ok(data) = read(&path) {
        if hex::encode(Sha256::digest(&data)) == digest {
            return Ok(Selected { path, sha256: digest, source: "cli-release" });
        }
    }
    let url = format!("{}/{name}", pin.base_url.trim_end_matches('/'));
    let data = fetch(&url)?;
    ensure!(
        hex::encode(Sha256::digest(&data)) == digest,
        "AXPACKAGE_BOOTSTRAP_MISMATCH: {url} does not have the sha256 this CLI pins ({digest})"
    );
    std::fs::create_dir_all(cache)?;
    let staged = tempfile::NamedTempFile::new_in(cache)?;
    std::fs::write(staged.path(), &data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(staged.path(), std::fs::Permissions::from_mode(0o755))?;
    }
    staged.persist(&path)?;
    Ok(Selected { path, sha256: digest, source: "cli-release" })
}

fn read(path: &Path) -> Result<Vec<u8>> {
    let metadata = std::fs::metadata(path).with_context(|| format!("function bootstrap {}", path.display()))?;
    ensure!(metadata.is_file() && metadata.len() <= MAX_BYTES, "function bootstrap {} must be a file of at most 256 MiB", path.display());
    Ok(std::fs::read(path)?)
}

/// One HTTPS GET on its own thread and runtime (the command may already run on one).
fn fetch(url: &str) -> Result<Vec<u8>> {
    let url = url.to_owned();
    std::thread::spawn(move || -> Result<Vec<u8>> {
        tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
            let response = reqwest::get(&url).await?.error_for_status()?;
            ensure!(response.content_length().is_none_or(|n| n <= MAX_BYTES), "{url} is larger than 256 MiB");
            Ok(response.bytes().await?.to_vec())
        })
    })
    .join()
    .map_err(|_| anyhow::anyhow!("function bootstrap download panicked"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    fn text(amd64: Option<&str>, version: &str) -> String {
        serde_json::json!({"format":"axiom-function-bootstrap-pin/v1","runtimeVersion":version,"baseUrl":"https://releases.example/v","artifacts":{"linux-amd64":amd64,"linux-arm64":null}}).to_string()
    }
    fn never(_: &str) -> Result<Vec<u8>> {
        panic!("no download expected")
    }
    #[test]
    fn the_shipped_pin_parses_and_targets_this_runtime() {
        let shipped = pin(PIN).unwrap();
        assert_eq!(shipped.runtime_version, RUNTIME_VERSION, "function-bootstrap.json runtimeVersion must follow axiom-runtime");
        assert_eq!(shipped.artifacts.keys().map(String::as_str).collect::<Vec<_>>(), ["linux-amd64", "linux-arm64"]);
    }
    #[test]
    fn the_override_is_for_debug_builds_only() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host");
        std::fs::write(&file, b"elf").unwrap();
        let selected = select_from(&text(None, RUNTIME_VERSION), "function-aws-amd64", Some(file.clone()), true, None, &never).unwrap();
        assert_eq!((selected.source, selected.sha256.as_str()), ("override", hex::encode(Sha256::digest(b"elf")).as_str()));
        // A release CLI refuses it, pinned or not.
        let digest = hex::encode(Sha256::digest(b"elf"));
        for pin in [text(None, RUNTIME_VERSION), text(Some(&digest), RUNTIME_VERSION)] {
            let error = select_from(&pin, "function-aws-amd64", Some(file.clone()), false, None, &never).unwrap_err().to_string();
            assert!(error.starts_with("AXPACKAGE_BOOTSTRAP_OVERRIDE_REFUSED"), "{error}");
        }
    }
    #[test]
    fn pinned_bootstraps_are_fetched_once_verified_and_missing_pins_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let digest = hex::encode(Sha256::digest(b"published"));
        for (pin, target) in [(text(Some(&digest), RUNTIME_VERSION), "function-aws-arm64"), (text(None, RUNTIME_VERSION), "function-aws-amd64"), (text(Some(&digest), "0.0.9"), "function-gcp-amd64")] {
            let error = select_from(&pin, target, None, true, Some(&cache), &never).unwrap_err().to_string();
            assert!(error.starts_with("AXPACKAGE_BOOTSTRAP_UNPINNED") && error.contains(OVERRIDE_ENV), "{error}");
        }
        // A download that is not the pinned executable is refused and not cached.
        let error = select_from(&text(Some(&digest), RUNTIME_VERSION), "function-aws-amd64", None, true, Some(&cache), &|_| Ok(b"other".to_vec())).unwrap_err().to_string();
        assert!(error.starts_with("AXPACKAGE_BOOTSTRAP_MISMATCH"), "{error}");
        assert!(!cache.join(&digest).exists());
        let fetched = std::cell::Cell::new(0);
        let fetch = |url: &str| {
            assert_eq!(url, format!("https://releases.example/v/axiom-server-host-{RUNTIME_VERSION}-linux-amd64"));
            fetched.set(fetched.get() + 1);
            Ok(b"published".to_vec())
        };
        for _ in 0..2 {
            let selected = select_from(&text(Some(&digest), RUNTIME_VERSION), "function-gcp-amd64", None, false, Some(&cache), &fetch).unwrap();
            assert_eq!((selected.source, selected.sha256.as_str(), selected.path), ("cli-release", digest.as_str(), cache.join(&digest)));
        }
        assert_eq!(fetched.get(), 1, "the cached, verified executable is reused");
        assert!(pin(&text(Some("ABC"), RUNTIME_VERSION)).is_err());
        assert!(architecture("function-aws").is_err());
    }
}
