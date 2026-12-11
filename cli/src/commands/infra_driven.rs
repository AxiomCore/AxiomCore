//! Driven Terraform roots in `axiom infra plan | apply | destroy` (IF16
//! TD-3 to TD-8). Experimental.
//!
//! A root declared `terraform(ownership: TerraformOwnership.driven)` is one
//! plan unit: the engine asks the OpenTofu runner (`infra-terraform`) for its
//! `terraformRoot` action at plan time and has it re-plan, stale-check and
//! apply at apply time. This module builds that runner for one environment:
//!
//! * the binary: the managed OpenTofu 1.13.11 (pinned digest), or `--tool
//!   <path>` (local only; a Terraform binary is "not verified");
//! * per root: the var files the project names and the compiler's TD-14
//!   override entries for this environment (`CompileOutput.driven_overrides`);
//! * emulated environments: the sandbox's emulators (TD-6): the running AWS
//!   emulator with its deployer key (`Supervisor::driven_targets`, which
//!   refuses hosted sandboxes) and the GCP emulator named by
//!   `AXIOM_INFRA_GCP_ENDPOINT` (loopback only). Root state lives in the
//!   sandbox directory;
//! * live environments: the root's own backend and the caller's provider
//!   credential variables (TF7's allowlist plus `PG*` for the `pg` backend).
//!   Axiom never copies Terraform state.
//!
//! The runner never puts child output in an error, a log or a result.
use super::infra_engine::{Fail, Project, GCP_ENDPOINT_ENV, GCP_PROJECT_ENV};
use infra_model::Mode;
use infra_terraform::{AwsEmulator, Emulators, GoogleEmulator, RootSettings, RunnerConfig, ToolSource, TofuRunner};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The driven-root switches of `plan`, `apply` and `destroy`.
#[derive(Clone, Debug, Default, clap::Args)]
pub struct DrivenFlags {
    /// Allow provisioners (`local-exec`, …) in driven Terraform roots.
    /// Ignored, with the refusal kept, in protected environments.
    #[arg(long)]
    pub allow_provisioners: bool,
    /// Accept a driven root's Terraform state that another applier changed
    /// since Axiom's last apply (AIN482); the new serial is recorded.
    #[arg(long)]
    pub accept_foreign_apply: bool,
    /// Run driven roots with this `tofu` or `terraform` binary instead of the
    /// managed OpenTofu. Local only; Terraform is not verified.
    #[arg(long, value_name = "PATH")]
    pub tool: Option<PathBuf>,
}

/// What the compiler gave for driven roots (kept with the compiled project).
#[derive(Clone, Debug, Default)]
pub struct DrivenInputs {
    /// The workspace root: plan roots and var files are relative to it.
    pub workspace: PathBuf,
    /// Workspace-relative `-var-file`s per root (OpenTofu's automatic var
    /// files excluded: it loads those itself).
    pub var_files: BTreeMap<String, Vec<String>>,
    /// TD-14 override entries, per root and environment.
    pub overrides: Vec<acore::infrastructure::lower::DrivenOverride>,
    /// Every root the project reads, with the names it can be selected by
    /// (the directory as written, the `use terraform` alias, the manifest
    /// alias, the workspace-relative root).
    pub roots: Vec<(String, Vec<String>)>,
}

impl DrivenInputs {
    /// From one compile: the workspace (the project folder minus
    /// `project_dir`), each root's declared var files and the overrides.
    pub fn from_compiled(c: &super::infra::Compiled) -> Self {
        let root = std::path::absolute(&c.root).unwrap_or_else(|_| c.root.clone());
        let mut workspace = root;
        if let Some(dir) = c.input.project_dir.as_deref() {
            for _ in dir.split('/').filter(|s| !s.is_empty()) {
                workspace.pop();
            }
        }
        let mut var_files = BTreeMap::new();
        let mut roots = Vec::new();
        for r in &c.output.terraform {
            let files: Vec<String> = r.ir.inputs.var_files.iter().map(|d| d.path.clone()).filter(|p| !automatic(&r.root, p)).collect();
            var_files.insert(r.root.clone(), files);
            let mut names = vec![r.dir.trim_end_matches('/').to_owned(), r.root.clone()];
            names.extend(r.alias.iter().cloned());
            names.extend(r.manifest_alias.iter().cloned());
            roots.push((r.root.clone(), names));
        }
        Self { workspace, var_files, overrides: c.output.driven_overrides.clone(), roots }
    }

    /// The workspace-relative root `selector` names.
    pub fn root_named(&self, selector: &str) -> Option<&str> {
        let sel = selector.trim_end_matches('/');
        self.roots.iter().find(|(_, names)| names.iter().any(|n| n == sel)).map(|(r, _)| r.as_str())
    }
}

/// `terraform.tfvars` and `*.auto.tfvars[.json]` in the root itself.
fn automatic(root: &str, path: &str) -> bool {
    path.rsplit_once('/').is_some_and(|(dir, name)| {
        dir == root
            && (name == "terraform.tfvars" || name == "terraform.tfvars.json" || name.ends_with(".auto.tfvars") || name.ends_with(".auto.tfvars.json"))
    })
}

/// Whether the plan has a driven root.
pub fn has_driven(plan: &infra_model::plan::Plan) -> bool {
    !infra_engine::driven::driven_roots(plan).is_empty()
}

/// The throwaway bearer token floci-gcp is given (it checks none).
const SANDBOX_GCP_TOKEN: &str = "axiom-sandbox-emulator-token";

/// Whether `url` is an `http(s)` URL on a loopback host.
pub fn is_loopback_url(url: &str) -> bool {
    let rest = url.strip_prefix("http://").or_else(|| url.strip_prefix("https://"));
    let Some(rest) = rest else { return false };
    let host = rest.split('/').next().unwrap_or("");
    let host = if let Some(h) = host.strip_prefix('[') { h.split(']').next().unwrap_or("") } else { host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host) };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

/// The sandbox's emulators for an emulated environment's driven roots.
pub(super) fn emulators(p: &Project, env: &str) -> Result<Emulators, Fail> {
    let t = p.supervisor(env).driven_targets()?;
    let aws = t.aws.map(|a| AwsEmulator::floci(&a.endpoint, &a.region, &a.deployer.access_key_id, &a.deployer.secret_access_key));
    let google = match std::env::var(GCP_ENDPOINT_ENV).ok().filter(|v| !v.is_empty()) {
        None => None,
        Some(url) if is_loopback_url(&url) => {
            let project = std::env::var(GCP_PROJECT_ENV).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "axiom-sandbox".to_owned());
            Some(GoogleEmulator::floci_gcp(url.trim_end_matches('/'), &project, SANDBOX_GCP_TOKEN))
        }
        Some(_) => return Err(Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("{GCP_ENDPOINT_ENV} must be a loopback URL (http://127.0.0.1:<port>)"))),
    };
    Ok(Emulators { aws, google, state_dir: t.state_dir })
}

/// The OpenTofu runner for `env`'s driven roots, or `None` when the plan
/// has none. `emulators` is required in an emulated environment.
pub(super) fn runner(p: &Project, env: &str, mode: Mode, flags: &DrivenFlags, emulators: Option<Emulators>) -> Result<Option<TofuRunner>, Fail> {
    if !has_driven(p.plan()) {
        return Ok(None);
    }
    let roots: Vec<String> = infra_engine::driven::driven_roots(p.plan()).iter().map(|r| r.root.clone()).collect();
    build(p, env, mode, flags, emulators, &roots, true).map(Some)
}

/// A runner for adoption captures of `root` (a `reference` root): no
/// override entries; never applies (`TofuRunner::capture` only).
pub(super) fn capture_runner(p: &Project, env: &str, mode: Mode, tool: Option<&Path>, root: &str) -> Result<TofuRunner, Fail> {
    let flags = DrivenFlags { tool: tool.map(Path::to_path_buf), ..Default::default() };
    let emulators = if mode == Mode::Emulated { Some(emulators(p, env)?) } else { None };
    build(p, env, mode, &flags, emulators, &[root.to_owned()], false)
}

fn build(p: &Project, env: &str, mode: Mode, flags: &DrivenFlags, emulators: Option<Emulators>, root_list: &[String], with_overrides: bool) -> Result<TofuRunner, Fail> {
    let (tool, tool_source) = match &flags.tool {
        Some(path) => {
            if !path.is_file() {
                return Err(Fail::new("AXINFRA_CLI", format!("--tool {} is not a file", path.display())));
            }
            let abs = std::path::absolute(path).unwrap_or_else(|_| path.clone());
            (abs, ToolSource::User)
        }
        None => (super::infra_import::managed_tofu().map_err(Fail::cli)?, ToolSource::Managed),
    };
    let inputs = p.driven_inputs();
    let mut roots = BTreeMap::new();
    for root in root_list {
        let var_files = inputs.var_files.get(root).cloned().unwrap_or_default().into_iter().map(PathBuf::from).collect();
        let overrides = if with_overrides { inputs.overrides.iter().find(|o| &o.root == root && o.environment == env).map(|o| o.document.clone()) } else { None };
        roots.insert(root.clone(), RootSettings { var_files, workspace: None, overrides });
    }
    let provider_env = match mode {
        // The sandbox's emulators get throwaway keys in the override file;
        // no caller credential is read.
        Mode::Emulated => Vec::new(),
        Mode::Live => live_provider_env()?,
    };
    let cfg = RunnerConfig {
        tool,
        tool_source,
        project_dir: inputs.workspace.clone(),
        scratch: scratch_dir()?,
        roots,
        provider_env,
        emulators,
        allow_provisioners: flags.allow_provisioners,
        accept_foreign_apply: flags.accept_foreign_apply,
    };
    Ok(TofuRunner::new(cfg)?)
}

/// The caller's provider and `pg` backend variables (names only are ever
/// printed; values go to the child alone).
fn live_provider_env() -> Result<Vec<(String, String)>, Fail> {
    let caller: BTreeMap<String, String> = std::env::vars().collect();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let (mut env, _names) = super::infra_import::child_env(&caller, &[], false, home.as_deref()).map_err(Fail::cli)?;
    for name in ["PG_CONN_STR", "PG_SCHEMA_NAME", "PGUSER", "PGPASSWORD", "PGHOST", "PGPORT", "PGDATABASE", "PGSSLMODE"] {
        if let Some(v) = caller.get(name) {
            env.push((name.to_owned(), v.clone()));
        }
    }
    Ok(env)
}

/// A private (0700) scratch directory for driven runs and the shared
/// provider cache, under the CLI's temporary directory.
fn scratch_dir() -> Result<PathBuf, Fail> {
    let dir = std::env::temp_dir().join("axiom-tf");
    let io = |e: std::io::Error| Fail::new("AXINFRA_CLI", format!("create {}: {e}", dir.display()));
    std::fs::create_dir_all(&dir).map_err(io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).map_err(io)?;
    }
    Ok(dir)
}

/// `true` when `path` lies in `dir` (both made absolute).
pub fn inside(dir: &Path, path: &Path) -> bool {
    let a = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    let b = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    b.starts_with(a)
}

// ---------------------------------------------------------------------------
// Rendering

/// `OpenTofu` or `Terraform`.
fn tool_name(t: &infra_model::change::TerraformTool) -> &'static str {
    match serde_json::to_value(t.name).ok().as_ref().and_then(|v| v.as_str()) {
        Some("terraform") => "Terraform",
        _ => "OpenTofu",
    }
}

/// The `terraformRoots` of a change set as JSON (for `--json`).
pub fn roots_json(roots: &[infra_model::change::TerraformRootAction]) -> serde_json::Value {
    serde_json::Value::Array(
        roots
            .iter()
            .map(|t| {
                serde_json::json!({
                    "root": t.root,
                    "ownership": "driven",
                    "tool": {"name": serde_json::to_value(t.tool.name).unwrap_or_default(), "version": t.tool.version, "binarySha256": t.tool.binary_sha256.to_hex()},
                    "planSha256": t.plan_sha256.to_hex(),
                    "backendFingerprint": t.backend_fingerprint.to_hex(),
                    "counts": {"add": t.counts.add, "change": t.counts.change, "destroy": t.counts.destroy, "replace": t.counts.replace, "forget": t.counts.forget},
                    "addresses": t.addresses.iter().map(|a| serde_json::json!({"address": a.address, "action": a.action.as_str()})).collect::<Vec<_>>(),
                    "risks": t.risks.iter().map(|r| r.as_str()).collect::<Vec<_>>(),
                })
            })
            .collect(),
    )
}

/// The `terraformRoots` of a change set as text (part of `plan`'s output).
pub fn roots_human(roots: &[infra_model::change::TerraformRootAction]) -> String {
    if roots.is_empty() {
        return String::new();
    }
    let mut s = String::from("Terraform roots (driven):\n");
    for t in roots {
        let c = &t.counts;
        s.push_str(&format!(
            "  {}  {} {}  add {}, change {}, destroy {}, replace {}, forget {}  plan {}\n",
            t.root,
            tool_name(&t.tool),
            t.tool.version,
            c.add,
            c.change,
            c.destroy,
            c.replace,
            c.forget,
            &t.plan_sha256.to_hex()[..12]
        ));
        if t.addresses.is_empty() {
            s.push_str("    no changes\n");
        }
        for a in &t.addresses {
            s.push_str(&format!("    {:<8} {}\n", a.action.as_str(), a.address));
        }
        if !t.risks.is_empty() {
            s.push_str(&format!("    risks {}\n", t.risks.iter().map(|r| r.as_str()).collect::<Vec<_>>().join(", ")));
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use infra_model::change::{RiskClass, TerraformAddressAction, TerraformAddressActionKind as K, TerraformCounts, TerraformRootAction, TerraformTool, TerraformToolName};
    use infra_model::codec::Sha256Digest;
    use infra_model::enums::TerraformOwnership;

    #[test]
    fn loopback_urls_only() {
        for ok in ["http://127.0.0.1:4566", "http://localhost:9", "https://[::1]:8443/x", "http://127.0.0.1"] {
            assert!(is_loopback_url(ok), "{ok}");
        }
        for bad in ["http://10.0.0.1:4566", "https://storage.googleapis.com", "127.0.0.1:4566", "http://127.0.0.1.evil.test:1"] {
            assert!(!is_loopback_url(bad), "{bad}");
        }
    }

    #[test]
    fn automatic_var_files_are_left_to_opentofu() {
        assert!(automatic("infra/a", "infra/a/terraform.tfvars"));
        assert!(automatic("infra/a", "infra/a/x.auto.tfvars"));
        assert!(!automatic("infra/a", "envs/prod.tfvars"));
    }

    /// The plan text golden for a driven root (contract: `terraformRoot`
    /// rendering in `change_human`).
    #[test]
    fn plan_text_golden() {
        let mut addresses = vec![
            TerraformAddressAction { address: "terraform_data.marker".into(), action: K::Create },
            TerraformAddressAction { address: "aws_s3_bucket.assets".into(), action: K::Replace },
            TerraformAddressAction { address: "aws_iam_role.runner".into(), action: K::Update },
            TerraformAddressAction { address: "aws_sqs_queue.jobs".into(), action: K::Forget },
        ];
        addresses.sort_by(|a, b| a.address.cmp(&b.address));
        let root = TerraformRootAction {
            root: "infra/core".into(),
            ownership: TerraformOwnership::Driven,
            tool: TerraformTool { name: TerraformToolName::Tofu, version: "1.13.11".into(), binary_sha256: Sha256Digest::of(b"tofu") },
            plan_sha256: Sha256Digest::of(b"plan"),
            backend_fingerprint: Sha256Digest::of(b"backend"),
            counts: TerraformCounts::of(&addresses),
            addresses,
            risks: vec![RiskClass::Replace, RiskClass::DataLoss, RiskClass::AuthorityIncrease],
        };
        let empty = TerraformRootAction { root: "infra/edge".into(), addresses: vec![], counts: TerraformCounts::default(), risks: vec![], ..root.clone() };
        let got = roots_human(&[root.clone(), empty]);
        let want = include_str!("../../tests/golden/infra_plan_terraform_roots.txt");
        if got != want && std::env::var_os("UPDATE_GOLDEN").is_some() {
            std::fs::write(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/infra_plan_terraform_roots.txt"), &got).unwrap();
        }
        assert_eq!(got, want);
        let j = roots_json(&[root]);
        assert_eq!(j[0]["counts"]["forget"], 1);
        assert_eq!(j[0]["tool"]["version"], "1.13.11");
        assert_eq!(j[0]["addresses"][0]["address"], "aws_iam_role.runner");
        assert!(roots_human(&[]).is_empty());
    }
}
