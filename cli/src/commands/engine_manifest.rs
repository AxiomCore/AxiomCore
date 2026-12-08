//! The sandbox engine pins this CLI release ships (part 70 §1.1).
//!
//! `cli/engine-manifest.json` is the trust root for engine installs: the
//! installer checks every download against its `executable.sha256` pins.
//! The engine crate compiles no pins in; the CLI embeds this file and hands
//! the bytes to `infra_sandbox::manifest::Manifest::from_bytes`.
//!
//! The pin workflow (`.github/workflows/engine-pins.yml`) fills each pinned
//! platform's `signature.ciVerified` after `cosign verify-blob` and the
//! conformance smoke pass. A release build refuses a manifest with any pinned
//! platform still lacking it (see the `engine_manifest_release_guard` test);
//! debug and test builds allow it so development works before the first pin
//! run.
//!
//! Used by the sandbox commands (`infra_sandbox`) and `axiom doctor`.

use infra_sandbox::manifest::Manifest;

/// `cli/engine-manifest.json`, embedded at build time.
pub const ENGINE_MANIFEST_JSON: &str = include_str!("../../engine-manifest.json");

/// The embedded manifest, decoded and validated.
///
/// `Manifest::parse` of the embedded text is what `Manifest::from_bytes`
/// does after its UTF-8 check (the text is `&str` already); using it keeps
/// this file building against engine revisions with and without
/// `from_bytes`.
pub fn manifest() -> infra_sandbox::Result<Manifest> {
    Manifest::parse(ENGINE_MANIFEST_JSON)
}

/// Pinned platform rows (`<engine>/<platform>`) whose signature has no
/// `ciVerified`. Translated and unavailable rows carry no signature and are
/// not pinned assets, so they never appear here.
pub fn missing_ci_verified(manifest: &Manifest) -> Vec<String> {
    manifest
        .engines
        .iter()
        .flat_map(|e| {
            e.platforms
                .iter()
                .filter(|p| p.signature.as_ref().is_some_and(|s| s.ci_verified.is_none()))
                .map(move |p| format!("{}/{}", e.id, p.platform))
        })
        .collect()
}

/// The release guard: in a build without debug assertions, every pinned
/// platform must carry `ciVerified`. Debug and test builds always pass.
pub fn release_guard(manifest: &Manifest) -> Result<(), String> {
    check_ci_verified(manifest, cfg!(debug_assertions))
}

fn check_ci_verified(manifest: &Manifest, debug_build: bool) -> Result<(), String> {
    if debug_build {
        return Ok(());
    }
    let missing = missing_ci_verified(manifest);
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "cli/engine-manifest.json: a release build needs signature.ciVerified on every pinned engine platform; missing on {} (run the engine pin workflow first)",
            missing.join(", ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use infra_sandbox::manifest::CiVerified;

    #[test]
    fn embedded_manifest_decodes() {
        let m = manifest().expect("cli/engine-manifest.json is a valid engine manifest");
        let ids: Vec<&str> = m.engines.iter().map(|e| e.id.as_str()).collect();
        assert!(ids.contains(&"aws-emulator"), "{ids:?}");
    }

    /// DC4-7: fails in a release build while any pinned platform lacks
    /// `ciVerified`; passes in debug and test builds.
    #[test]
    fn engine_manifest_release_guard() {
        let m = manifest().expect("cli/engine-manifest.json is a valid engine manifest");
        if let Err(e) = release_guard(&m) {
            panic!("{e}");
        }
    }

    #[test]
    fn guard_logic_both_ways() {
        let mut m = manifest().unwrap();
        for e in &mut m.engines {
            for p in &mut e.platforms {
                if let Some(s) = p.signature.as_mut() {
                    s.ci_verified = None;
                }
            }
        }
        assert!(!missing_ci_verified(&m).is_empty());
        assert!(!missing_ci_verified(&m).iter().any(|r| r.starts_with("gcp-emulator/")), "unavailable rows are not pinned");
        assert!(!missing_ci_verified(&m).contains(&"aws-emulator/darwin-arm64".to_string()), "translated rows are not pinned");
        assert!(check_ci_verified(&m, true).is_ok());
        let err = check_ci_verified(&m, false).unwrap_err();
        assert!(err.contains("aws-emulator/darwin-amd64"), "{err}");
        for e in &mut m.engines {
            for p in &mut e.platforms {
                if let Some(s) = p.signature.as_mut() {
                    s.ci_verified = Some(CiVerified { at: "2026-12-08T00:00:00Z".into(), tool: "cosign v2".into(), rekor_log_index: "1".into() });
                }
            }
        }
        assert!(missing_ci_verified(&m).is_empty());
        assert!(check_ci_verified(&m, false).is_ok());
    }
}
