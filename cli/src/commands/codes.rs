//! `axiom __codes [--json]` (hidden): the diagnostic code registries compiled
//! into this binary, for the documentation generators.
//!
//! The docs check (`docs/scripts/gen-infra-codes.mjs`,
//! `docs/scripts/tests/docs-vs-binary.test.mjs`) compares this export with
//! the error-codes reference page. A `required` registry must be listed in
//! full on the page; every code the page lists must be in some registry.
//!
//! Each list names the registry's constants, so a removed code fails to
//! compile here. A code added to a registry is caught by the test at the end
//! of this file, which reads the registry sources next to this repository.

use anyhow::Result;
use serde::Serialize;

/// One registry: where its codes are defined and the codes themselves.
#[derive(Debug, Serialize)]
pub struct Registry {
    /// Stable id, `<crate>/<module path>`.
    pub id: &'static str,
    /// Source file, relative to the workspace that holds the repositories.
    pub source: &'static str,
    /// Every code must appear on the error-codes page.
    pub required: bool,
    /// Sorted, without duplicates.
    pub codes: Vec<&'static str>,
}

/// The export written by `axiom __codes --json`.
#[derive(Debug, Serialize)]
pub struct Export {
    pub format: &'static str,
    pub version: &'static str,
    pub registries: Vec<Registry>,
}

pub const FORMAT: &str = "axiom-codes/v1";

/// Codes the CLI raises itself (`Fail::new("…")`) and that no library
/// registry defines.
pub const CLI_CODES: &[&str] = &[
    "AIN303",
    "AXINFRA_CLI",
    "AXINFRA_OUTPUTS_MISSING",
    "AXINFRA_RUN_DESTRUCTIVE",
    "AXINFRA_TEST_BACKEND",
    "AXINFRA_TEST_COPY_LIMIT",
    "AXINFRA_TEST_NO_INFRASTRUCTURE",
    "AXINFRA_TEST_REMOTE_SUITE",
    crate::commands::infra_impact::SIDE_CODE,
    crate::commands::infra_impact::CONSUMER_CODE,
    // Raised by the CLI since the IF9–IF17 train merges.
    "AIN297",
    "AXINFRA_ACCOUNT_MISMATCH",
    "AXINFRA_CLOUD",
    "AXINFRA_CLOUD_AUTH",
    "AXINFRA_CLOUD_PROJECT",
    "AXINFRA_CREDENTIALS",
    "AXINFRA_ENDPOINT_OVERRIDE",
    "AXINFRA_LOGS_ARGS",
    "AXINFRA_LOGS_READ",
    "AXINFRA_SANDBOX_CONFIG",
    "AXINFRA_SANDBOX_NOT_FOUND",
    "AXINFRA_SANDBOX_POLICY",
    "AXINFRA_SANDBOX_STARTING",
    "AXINFRA_SINK_FAILED",
    "AXINFRA_STATE_INVALID",
    "AXINFRA_STATE_STORE_UNAVAILABLE",
    // IF18: the per-sandbox MCP server (part 80 errata, 11 Dec).
    "AXINFRA_MCP_CLOUD",
    "AXINFRA_MCP_REQUEST",    // Raised outside a registry module: provider drivers (infra-aws, infra-gcp,
    // infra-cloudflare), the state store (infra-state), the reachability check
    // (AIN289; AIN287/AIN290 are registered, not raised yet) and CLI commands.
    "AIN205",
    "AIN287",
    "AIN289",
    "AIN290",
    "AXINFRA_BUILD_FAILED",
    "AXINFRA_BUILD_UNAVAILABLE",
    "AXINFRA_CHANGE_FOREIGN_RECORD",
    "AXINFRA_CI_CREDENTIAL_UNSUPPORTED",
    "AXINFRA_DNS_MANUAL",
    "AXINFRA_GCP_BUILD_MACHINE_TYPE",
    "AXINFRA_GCP_REGISTRY_MISSING",
    "AXINFRA_LOGS_AXIOMCLOUD",
    "AXINFRA_LOGS_NONE",
    "AXINFRA_LOGS_UNSUPPORTED",
    "AXINFRA_LOGS_WORKLOAD",
    "AXINFRA_STATE_ENVELOPE",
    "AXINFRA_STATE_KMS",
    "AXINFRA_STATE_MISSING",
    "AXINFRA_STATE_ROLLBACK",
    "AXINFRA_STATE_STORE_UNSAFE",
    "AXINFRA_WORKER_LOOPBACK",
    // IF14 pull-request previews (`axiom infra ci`).
    "AXINFRA_CI_COMMENT_MISMATCH",
    "AXINFRA_CI_EVENT_INVALID",
    "AXINFRA_CI_EVENT_REFUSED",
    "AXINFRA_CI_GITHUB",
    // IF17 native and SaaS provider checks (acore infrastructure/native.rs).
    "AIN246",
    "AIN247",
    "AIN248",
    "AIN249",
    "AIN252",
    "AIN253",
    // IF10 host-fit (axiom-lib link/hostfit.rs), IF17 secret value resolver, and M10 CLI codes.
    "AIN364",
    "AIN370",
    "AIN375",
    infra_engine::secret_value::SECRET_VALUE_UNAVAILABLE,
    "AXINFRA_AXIOM_CI_UNSUPPORTED",
    "AXINFRA_LINK_HOST_MISMATCH",
    "AXINFRA_SITE_CONTENT_STALE",
    "AXINFRA_SITE_IO",
    "AXINFRA_SITE_METHOD",
    "AXINFRA_SITE_NOT_FOUND",
    "AXINFRA_SITE_PATH",
];

fn diagnostics() -> Vec<&'static str> {
    use acore::infrastructure::diagnostics::codes::*;
    vec![
        AIN101, AIN102, AIN103, AIN104, AIN105, AIN106, AIN107, AIN110, AIN111, AIN112, AIN113,
        AIN114, AIN115, AIN120, AIN121, AIN122, AIN123, AIN124, AIN125, AIN126, AIN127, AIN128,
        AIN129, AIN130, AIN131, AIN134, AIN140, AIN141, AIN142, AIN143, AIN158, AIN160, AIN180,
        AIN181, AIN182, AIN183, AIN184, AIN185, AIN186, AIN187, AIN200, AIN201, AIN202, AIN203,
        AIN204, AIN220, AIN221, AIN222, AIN223, AIN224, AIN225, AIN226, AIN227, AIN240, AIN241,
        AIN242, AIN243, AIN244, AIN245, AIN260, AIN261, AIN262, AIN263, AIN264, AIN265, AIN268,
        AIN281, AIN282, AIN301, AIN305, AIN306,
        // Train (IF9–IF17) additions.
        AIN135, AIN231, AIN232, AIN233, AIN280, AIN283, AIN284, AIN285, AIN286, AIN288, AIN291,
        AIN292, AIN293, AIN294, AIN295, AIN296, AIN298, AIN299, AIN307, AIN371, AIN228, AIN229,
        AIN230,
    ]
}

fn format_errors() -> Vec<&'static str> {
    use axiom_lib::infrastructure::error::codes::*;
    vec![
        AIN127, AIN128, AIN129, AIN130, AIN134, AIN302, AIN311, AIN391, AIN392, AIN393,
        FORMAT_UNSUPPORTED, FORMAT_CONTRACT_MISMATCH, FORMAT_INVALID, FORMAT_NOT_CANONICAL,
    ]
}

fn model_errors() -> Vec<&'static str> {
    use infra_model::error::codes::*;
    vec![
        FORMAT_UNSUPPORTED, FORMAT_NOT_CANONICAL, FORMAT_CONTRACT_MISMATCH, FORMAT_INVALID,
        STATE_VERSION, STATE_MODE_MISMATCH, PROVIDER_ERROR, PROVIDER_UNMAPPED, ADOPT_UNOWNED,
        ADOPT_WRITER_CONFLICT,
    ]
}

fn link() -> Vec<&'static str> {
    use axiom_lib::infrastructure::link::codes::*;
    vec![
        AIN302, AIN304, AIN305, AIN306, AIN310, AIN311, AIN312, AIN324, AIN325, AIN328, AIN330,
        AIN331, AIN332, AIN333, AIN334, AIN335, AIN336, AIN337, AIN338, AIN339, AIN340, AIN341,
        AIN342, AIN343, AIN350, AIN360, AIN361, AIN362, AIN372, AIN382, AIN384, AIN385, AIN386,
        AIN363, AIN365, AIN366, AIN367, AIN368, AIN369, AIN373, AIN374, INTERNAL,
    ]
}

fn interfaces() -> Vec<&'static str> {
    use axiom_lib::infrastructure::interfaces::codes::*;
    vec![AIN323, AIN326, UNKNOWN_INTERFACE]
}

fn engine() -> Vec<&'static str> {
    use infra_engine::error::codes::*;
    vec![
        STATE_LOCKED, CHANGE_STALE, CHANGE_APPROVAL_REQUIRED, INSTANCE_EXPIRED, CHANGE_PROTECTED,
        CHANGE_CYCLE, CHANGE_UNRESOLVED, CHANGE_UNSUPPORTED, STATE_IO, STATE_CONFLICT,
        STATE_MISMATCH, APPLY_FAILED, APPLY_NEEDS_REPLAN, ADOPT_MISMATCH, ADOPT_UNOWNED,
        ADOPT_ABSENT, DRIFT_DETECTED, DRIFT_INTERRUPTED, FORMAT_INVALID, PROVIDER_UNBOUND,
        INSTANCE_REQUIRED, ADOPT_DRIVEN_ROOT, ADOPT_RELEASE_PENDING, CERTIFICATE_FAILED,
        EXTERNAL_MISSING, MIGRATION_FAILED, REGISTRY_REQUIRED, ROLLBACK_INCOMPATIBLE,
        ROLLOUT_UNHEALTHY, AIN227, INSTANCE_CAP, INSTANCE_EXPIRY, INSTANCE_LEFTOVER,
        STATE_UNSUPPORTED,
    ]
}

fn sandbox() -> Vec<&'static str> {
    use infra_sandbox::error::code::*;
    vec![
        ENGINE_PLATFORM, ENGINE_DISK, ENGINE_DOWNLOAD, ENGINE_INTEGRITY, ENGINE_SIGNATURE,
        ENGINE_CHANGED, ENGINE_RECEIPT, ENGINE_QUARANTINED, ENGINE_ROSETTA_MISSING,
        ENGINE_WARMUP_FAILED, SANDBOX_LOCKED, SANDBOX_START_FAILED, SANDBOX_NOT_READY,
        SANDBOX_CONFIG_DRIFT, SANDBOX_IDENTITY, SANDBOX_CLASS, SANDBOX_PROBE_FAILED,
        SANDBOX_RESEEDING, SANDBOX_LIMIT, SANDBOX_IO, SANDBOX_INSPECT, SANDBOX_NATIVE_SERVICE,
    ]
}

fn backend_imports() -> Vec<&'static str> {
    acore::backend::diagnostics::infrastructure::CODES.to_vec()
}

fn seeds() -> Vec<&'static str> {
    use axiom_lib::infrastructure::seed::codes::*;
    vec![SEED_KIND, SEED_INVALID]
}

/// A warning, not an error: printed once per escaped generated name.
fn link_names() -> Vec<&'static str> {
    vec![axiom_lib::infrastructure::link::names::ESCAPED]
}

/// The Terraform import stage registers its whole number range; several
/// numbers are reserved and not raised yet, so the page need not list them
/// (`required: false`). `AIN499` is its fallback for an unknown finding.
fn terraform() -> Vec<&'static str> {
    let mut codes = acore::infrastructure::terraform::CODES.to_vec();
    codes.push("AIN498");
    codes.push("AIN499");
    codes
}

fn registry(id: &'static str, source: &'static str, required: bool, mut codes: Vec<&'static str>) -> Registry {
    codes.sort_unstable();
    codes.dedup();
    Registry { id, source, required, codes }
}

/// Every registry, in a fixed order.
pub fn export() -> Export {
    Export {
        format: FORMAT,
        version: env!("CARGO_PKG_VERSION"),
        registries: vec![
            registry("acore/infrastructure/diagnostics", "acore/src/infrastructure/diagnostics.rs", true, diagnostics()),
            registry("axiom-lib/infrastructure/error", "axiom-lib/src/infrastructure/error.rs", true, format_errors()),
            registry("infra-model/error", "axiom-infra/crates/infra-model/src/error.rs", true, model_errors()),
            registry("axiom-lib/infrastructure/link", "axiom-lib/src/infrastructure/link/mod.rs", true, link()),
            registry("acore/backend/diagnostics/infrastructure", "acore/src/backend/diagnostics.rs", true, backend_imports()),
            registry("axiom-lib/infrastructure/seed", "axiom-lib/src/infrastructure/seed.rs", true, seeds()),
            registry("axiom-lib/infrastructure/link/names", "axiom-lib/src/infrastructure/link/names.rs", true, link_names()),
            registry("axiom-lib/infrastructure/interfaces", "axiom-lib/src/infrastructure/interfaces.rs", true, interfaces()),
            registry("infra-engine/error", "axiom-infra/crates/infra-engine/src/error.rs", true, engine()),
            registry("infra-sandbox/error", "axiom-infra/crates/infra-sandbox/src/error.rs", true, sandbox()),
            registry("axiom-cli/infra", "AxiomCore/cli/src/commands/codes.rs", true, CLI_CODES.to_vec()),
            registry("acore/infrastructure/terraform", "acore/src/infrastructure/terraform.rs", false, terraform()),
        ],
    }
}

/// `axiom __codes [--json]`. Text output is one `<registry> <code>` per line.
pub fn handle(json: bool) -> Result<()> {
    let export = export();
    if json {
        println!("{}", serde_json::to_string_pretty(&export)?);
    } else {
        for registry in &export.registries {
            for code in &registry.codes {
                println!("{} {code}", registry.id);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    /// The directory holding the sibling repositories (`cli/../..`).
    fn workspace() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    /// `pub const X: &str = "CODE";` inside `pub mod <module> { … }`.
    fn declared(file: &str, module: &str) -> BTreeSet<String> {
        let path = workspace().join(file);
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let start = text.find(&format!("pub mod {module} {{")).unwrap_or_else(|| panic!("no `pub mod {module}` in {file}"));
        let end = start + text[start..].find("\n}").expect("module end");
        text[start..end]
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                let rest = line.strip_prefix("pub const ")?;
                if let Some((_, value)) = rest.split_once(": &str = \"") {
                    return Some(value.split('"').next()?.to_string());
                }
                if rest.starts_with("ROLLOUT_UNHEALTHY: &str = infra_model::rollout::ROLLOUT_UNHEALTHY") {
                    return Some(infra_engine::error::codes::ROLLOUT_UNHEALTHY.to_string());
                }
                None
            })
            .collect()
    }

    fn listed(id: &str) -> BTreeSet<String> {
        let export = export();
        let registry = export.registries.iter().find(|r| r.id == id).expect("registry");
        registry.codes.iter().map(|c| c.to_string()).collect()
    }

    #[test]
    fn every_registry_constant_is_exported() {
        for (id, file, module) in [
            ("acore/infrastructure/diagnostics", "acore/src/infrastructure/diagnostics.rs", "codes"),
            ("axiom-lib/infrastructure/error", "axiom-lib/src/infrastructure/error.rs", "codes"),
            ("infra-model/error", "axiom-infra/crates/infra-model/src/error.rs", "codes"),
            ("axiom-lib/infrastructure/link", "axiom-lib/src/infrastructure/link/mod.rs", "codes"),
            ("axiom-lib/infrastructure/interfaces", "axiom-lib/src/infrastructure/interfaces.rs", "codes"),
            ("axiom-lib/infrastructure/seed", "axiom-lib/src/infrastructure/seed.rs", "codes"),
            ("acore/backend/diagnostics/infrastructure", "acore/src/backend/diagnostics.rs", "infrastructure"),
            ("infra-engine/error", "axiom-infra/crates/infra-engine/src/error.rs", "codes"),
            ("infra-sandbox/error", "axiom-infra/crates/infra-sandbox/src/error.rs", "code"),
        ] {
            assert_eq!(listed(id), declared(file, module), "{id} differs from {file}");
        }
    }

    /// Every infrastructure code literal in the CLI's own sources is in some
    /// registry. Test modules (after `#[cfg(test)]`) are skipped.
    #[test]
    fn every_cli_literal_is_in_a_registry() {
        let known: BTreeSet<String> = export().registries.iter().flat_map(|r| r.codes.iter().map(|c| c.to_string())).collect();
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut missing = BTreeSet::new();
        let mut stack = vec![src];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("read src") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().and_then(|e| e.to_str()) != Some("rs") || path.ends_with("commands/codes.rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).expect("read source");
                let text = text.split("#[cfg(test)]").next().unwrap_or("");
                for piece in text.split('"').skip(1).step_by(2) {
                    let is_code = (piece.len() == 6 && piece.starts_with("AIN") && piece[3..].bytes().all(|b| b.is_ascii_digit()))
                        || (piece.starts_with("AXINFRA_") && piece.len() > 8 && piece.bytes().all(|b| b.is_ascii_uppercase() || b == b'_' || b.is_ascii_digit()));
                    if is_code && !known.contains(piece) {
                        missing.insert(format!("{piece} ({})", path.display()));
                    }
                }
            }
        }
        assert!(missing.is_empty(), "codes raised by the CLI but in no registry: {missing:?}");
    }

    #[test]
    fn export_is_sorted_and_json_shaped() {
        let export = export();
        assert_eq!(export.format, FORMAT);
        for registry in &export.registries {
            let mut sorted = registry.codes.clone();
            sorted.sort_unstable();
            sorted.dedup();
            assert_eq!(sorted, registry.codes, "{}", registry.id);
        }
        let value = serde_json::to_value(&export).expect("json");
        assert_eq!(value["registries"].as_array().map(Vec::len), Some(12));
    }
}
