//! The published `axiom-server-host` builder image a no-source container context starts
//! `FROM`. The release plane publishes and signs one image per runtime version and
//! architecture, then writes its digest into `builder-image.json` before it builds this CLI,
//! so each CLI release pins exactly one builder per target.
use anyhow::{ensure, Context, Result};
use axiom_server::container::{BuilderImage, RUNTIME_VERSION};
use serde::Deserialize;
use std::collections::BTreeMap;

const PIN: &str = include_str!("../../builder-image.json");

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Pin {
    format: String,
    repository: String,
    runtime_version: String,
    /// Target → manifest digest (`sha256:<hex>`) of that architecture's image; `null` until
    /// the release plane has published it.
    images: BTreeMap<String, Option<String>>,
    /// The PEM cosign public key the images are signed with; `null` until signing exists.
    cosign_public_key: Option<String>,
}

/// The builder a context uses, and where its pin came from.
#[derive(Debug)]
pub(super) struct Selected {
    pub image: BuilderImage,
    pub pinned_by: &'static str,
    pub public_key: Option<String>,
}

fn pin(text: &str) -> Result<Pin> {
    let pin: Pin = serde_json::from_str(text).context("builder-image.json")?;
    ensure!(pin.format == "axiom-builder-pin/v1", "unsupported builder pin format");
    Ok(pin)
}

/// The image pinned for `target` in this CLI, or `explicit` (`--builder-image`). Where this
/// CLI pins a digest, `explicit` must be a mirror of exactly that image (same digest);
/// without a pin it is operator-supplied, and the CLI vouches for nothing about it.
pub(super) fn select(target: &str, explicit: Option<&str>) -> Result<Selected> {
    select_from(PIN, target, explicit)
}

fn select_from(text: &str, target: &str, explicit: Option<&str>) -> Result<Selected> {
    let pin = pin(text)?;
    let digest = if pin.runtime_version == RUNTIME_VERSION { pin.images.get(target).cloned().flatten() } else { None };
    let pinned = digest.map(|digest| BuilderImage::parse(&format!("{}@{digest}", pin.repository))).transpose()?;
    match (explicit, pinned) {
        (Some(reference), Some(pinned)) => {
            let image = BuilderImage::parse(reference)?;
            ensure!(
                image.reference().rsplit_once('@').map(|(_, d)| d) == pinned.reference().rsplit_once('@').map(|(_, d)| d),
                "AXPACKAGE_BUILDER_MISMATCH: --builder-image must be a mirror of the builder this CLI pins for {target} ({}): the same digest",
                pinned.reference()
            );
            Ok(Selected { image, pinned_by: "mirror-of-cli-release", public_key: pin.cosign_public_key })
        }
        (Some(reference), None) => Ok(Selected { image: BuilderImage::parse(reference)?, pinned_by: "operator-supplied", public_key: None }),
        (None, Some(image)) => Ok(Selected { image, pinned_by: "cli-release", public_key: pin.cosign_public_key }),
        (None, None) => anyhow::bail!(
            "AXPACKAGE_BUILDER_UNPINNED: this CLI build pins no published builder image for {target} (runtime {RUNTIME_VERSION}); pass --builder-image <registry>/<repository>@sha256:<digest>, or --runtime-source DIR to build the runtime from source"
        ),
    }
}

/// What `axiom server package --base` builds from (IF9 DC9-17, C9-18): the
/// `axiom-server-host` base image the runtime image manifest
/// (`axiom_lib::backend::runtime_images`) pins for the target, or fallback A.
#[derive(Debug)]
pub(super) enum BaseSelection {
    /// Option B: the context starts `FROM` this digest-pinned base; no Rust
    /// stage and no `source/`.
    Published { image: BuilderImage, pinned_by: &'static str },
    /// Fallback A: no published base for this runtime and target. The
    /// context is the full-compile one (needs `--runtime-source`), and the
    /// build takes the long timeout; `warning` says so.
    FullCompile { warning: String },
}

/// `--base auto` takes the manifest's base; `--base <registry>/<repo>@sha256:<digest>`
/// names one explicitly, which must be a mirror of the manifest's base (same digest)
/// when the manifest pins one.
pub(super) fn select_base(target: &str, base: &str) -> Result<BaseSelection> {
    use axiom_lib::backend::runtime_images::{build_path, BuildPath};
    use axiom_lib::backend::CONTAINER_RUNTIME_VERSION;
    ensure!(matches!(target, "container-amd64" | "container-arm64"), "AXPACKAGE_CONTAINER_ONLY: --base applies to container targets only");
    let path = build_path(CONTAINER_RUNTIME_VERSION, target, true).map_err(|u| anyhow::anyhow!("{}: {}", u.code, u.message))?;
    match (base, path) {
        ("auto", BuildPath::PublishedBase { reference, .. }) => Ok(BaseSelection::Published { image: BuilderImage::parse(&reference)?, pinned_by: "runtime-image-manifest" }),
        ("auto", BuildPath::FullCompile { warning, .. }) => Ok(BaseSelection::FullCompile { warning }),
        (explicit, BuildPath::PublishedBase { reference, .. }) => {
            let image = BuilderImage::parse(explicit)?;
            ensure!(
                image.reference().rsplit_once('@').map(|(_, d)| d) == reference.rsplit_once('@').map(|(_, d)| d),
                "AXPACKAGE_BASE_MISMATCH: --base must be a mirror of the base this CLI pins for {target} ({reference}): the same digest"
            );
            Ok(BaseSelection::Published { image, pinned_by: "mirror-of-runtime-image-manifest" })
        }
        // No published base in the manifest: an explicit digest is operator-supplied.
        (explicit, BuildPath::FullCompile { .. }) => Ok(BaseSelection::Published { image: BuilderImage::parse(explicit)?, pinned_by: "operator-supplied" }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// C9-18 (CLI part): the manifest has no published base yet
    /// (`published: false`), so `--base auto` is fallback A with the warning;
    /// an explicit digest is operator-supplied and gives option B.
    #[test]
    fn base_selection_follows_the_runtime_image_manifest() {
        for target in ["container-amd64", "container-arm64"] {
            match select_base(target, "auto").unwrap() {
                BaseSelection::FullCompile { warning } => assert!(warning.to_lowercase().contains("compile"), "{warning}"),
                other => panic!("no base is published yet: {other:?}"),
            }
            let explicit = format!("ghcr.io/axiomcore/axiom-server-host@{DIGEST}");
            match select_base(target, &explicit).unwrap() {
                BaseSelection::Published { image, pinned_by } => {
                    assert_eq!((image.reference(), pinned_by), (explicit.as_str(), "operator-supplied"));
                }
                other => panic!("{other:?}"),
            }
            assert!(select_base(target, "ghcr.io/axiomcore/axiom-server-host:latest").is_err(), "tags are refused");
        }
        assert!(select_base("native-server", "auto").unwrap_err().to_string().starts_with("AXPACKAGE_CONTAINER_ONLY"));
    }
    const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    fn text(amd64: Option<&str>, version: &str) -> String {
        serde_json::json!({"format":"axiom-builder-pin/v1","repository":"ghcr.io/axiomcore/axiom-server-host","runtimeVersion":version,"images":{"container-amd64":amd64,"container-arm64":null},"cosignPublicKey":null}).to_string()
    }
    #[test]
    fn the_shipped_pin_parses_and_targets_this_runtime() {
        let shipped = pin(PIN).unwrap();
        assert_eq!(shipped.runtime_version, RUNTIME_VERSION, "builder-image.json runtimeVersion must follow axiom-runtime");
        assert_eq!(shipped.images.keys().map(String::as_str).collect::<Vec<_>>(), ["container-amd64", "container-arm64"]);
        for digest in shipped.images.values().flatten() {
            BuilderImage::parse(&format!("{}@{digest}", shipped.repository)).unwrap();
        }
    }
    #[test]
    fn pinned_images_are_used_and_missing_pins_fail_closed() {
        let selected = select_from(&text(Some(DIGEST), RUNTIME_VERSION), "container-amd64", None).unwrap();
        assert_eq!(selected.image.reference(), format!("ghcr.io/axiomcore/axiom-server-host@{DIGEST}"));
        assert_eq!(selected.pinned_by, "cli-release");
        // No pin for the target, no pin at all, or a pin for another runtime version.
        for (pin, target) in [(text(Some(DIGEST), RUNTIME_VERSION), "container-arm64"), (text(None, RUNTIME_VERSION), "container-amd64"), (text(Some(DIGEST), "0.0.9"), "container-amd64")] {
            let error = select_from(&pin, target, None).unwrap_err().to_string();
            assert!(error.starts_with("AXPACKAGE_BUILDER_UNPINNED"), "{error}");
        }
        // A tag in the pin is refused, not resolved.
        assert!(select_from(&text(Some(":0.1.0"), RUNTIME_VERSION), "container-amd64", None).is_err());
        // A mirror of the pinned image: same digest, any registry.
        let mirror = format!("asia-southeast1-docker.pkg.dev/p/r/axiom-server-host@{DIGEST}");
        assert_eq!(select_from(&text(Some(DIGEST), RUNTIME_VERSION), "container-amd64", Some(&mirror)).unwrap().pinned_by, "mirror-of-cli-release");
        let other = format!("ghcr.io/axiomcore/axiom-server-host@sha256:{}", "f".repeat(64));
        let error = select_from(&text(Some(DIGEST), RUNTIME_VERSION), "container-amd64", Some(&other)).unwrap_err().to_string();
        assert!(error.starts_with("AXPACKAGE_BUILDER_MISMATCH"), "{error}");
        // Without a pin, an explicit image is operator-supplied, with no key vouching for it.
        let supplied = select_from(&text(None, RUNTIME_VERSION), "container-arm64", Some(&mirror)).unwrap();
        assert_eq!((supplied.pinned_by, supplied.public_key), ("operator-supplied", None));
        assert!(select_from(&text(None, RUNTIME_VERSION), "container-arm64", Some("ghcr.io/a/b:latest")).is_err());
    }
}
