//! The `axiomCloud` provider in `axiom infra plan | apply | drift | destroy`
//! (IF10 DC10-15): the `infra-axiomcloud` driver bound to the user's Axiom
//! session (`auth.json`).
//!
//! * **Where it runs.** An environment whose providers are all `axiomCloud`
//!   (or `local`) may be `live`: Axiom Cloud is the user's own account, reached
//!   with their session, so the live refusal (`AIN112`) does not apply to it.
//!   Any `aws`/`gcp` provider keeps the refusal. An `emulated` environment
//!   reaches only a loopback control plane (`AXIOM_CLOUD_URL` on loopback:
//!   `laxiom` or the local Axiom Cloud).
//! * **Origin.** Production (`https://api.axiomcore.dev`) unless
//!   `AXIOM_CLOUD_URL` names a loopback control plane; the CLI's own resolver
//!   refuses any other override, and the driver refuses any non-loopback,
//!   non-production origin again.
//! * **Project.** The environment's `project:` provider setting (the Cloud
//!   project slug), else the project this folder is linked to
//!   (`axiom project link`).
//! * **CI.** A CI run is refused until Cloud issues CI tokens (`/ci/token`,
//!   X6): a personal session must not be used unattended.
//! * **Bundles.** The engine never builds: a workload's container input
//!   (`axiom server package … --output-input DIR`) and a site's built folder
//!   are read from `.axiom/infrastructure/<env>/axiom/<resource id>/`; a
//!   workload's input digest is handed to the engine as its release digest.
//!   A site's digest is the plan's `bundleSha256` (the link step's).
//! * The session token is read on every call and never printed.

use super::deploy_bundle;
use super::infra_engine::Fail;
use infra_axiomcloud::api::{Bundle, BundleFile, BundleSource};
use infra_axiomcloud::http::{BearerToken, CredentialHandle};
use infra_axiomcloud::{AxiomCloudDriver, DriverConfig};
use infra_engine::ProviderBinding;
use infra_model::enums::{Mode as PlanMode, ProviderKind};
use infra_model::plan::{Plan, PlanEnvironment};
use infra_model::ResourceKind;
use infra_model::value::TypedValue;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Region hint for `axiomCloud` bindings (Cloud places; a hint only).
const REGION: &str = "auto";

/// True when every provider of the plan is `axiomCloud` or `local`, with at
/// least one `axiomCloud`: the environment may be live (DC10-15).
pub fn axiom_only(plan: &Plan) -> bool {
    plan.providers.iter().any(|p| p.kind == ProviderKind::AxiomCloud)
        && plan.providers.iter().all(|p| matches!(p.kind, ProviderKind::AxiomCloud | ProviderKind::Local))
}

/// Whether this process looks like a CI run.
fn in_ci() -> bool {
    ["CI", "GITHUB_ACTIONS", "GITLAB_CI", "BUILDKITE", "CIRCLECI", "TF_BUILD"]
        .iter()
        .any(|v| std::env::var(v).is_ok_and(|x| !x.is_empty() && x != "0" && !x.eq_ignore_ascii_case("false")))
}

/// The control-plane origin for the driver: `None` = production, or the
/// loopback `AXIOM_CLOUD_URL`. Emulated environments require the loopback one.
fn origin(penv: &PlanEnvironment) -> Result<Option<String>, Fail> {
    let base = axiom_cloud::cloud_base_url().map_err(|e| Fail::new("AXINFRA_PROVIDER_UNBOUND", format!("Axiom Cloud origin: {e}")))?;
    let local = axiom_cloud::uses_local_cloud().unwrap_or(false);
    match (penv.mode, local) {
        (_, true) => Ok(Some(base)),
        (PlanMode::Emulated, false) => Err(Fail::new(
            "AXINFRA_SANDBOX_NOT_READY",
            format!("`{}` is emulated: its axiomCloud provider needs a local Axiom Cloud; set AXIOM_CLOUD_URL to its loopback URL", penv.name),
        )),
        (_, false) => Ok(None),
    }
}

/// The session in `auth.json`, read on every call (a rotation by another
/// `axiom` command is picked up). A refused token is re-read once.
struct Session;

#[async_trait::async_trait]
impl CredentialHandle for Session {
    async fn bearer(&self) -> Result<BearerToken, infra_axiomcloud::api::ApiError> {
        let no = || infra_axiomcloud::api::ApiError::new(infra_axiomcloud::api::Family::Transport, 401, "AXCLOUD_NO_SESSION");
        let data = crate::auth_store::load_auth_data_if_present().ok().flatten().ok_or_else(no)?;
        let token = BearerToken::new(data.access_token);
        if token.is_empty() { Err(no()) } else { Ok(token) }
    }
    async fn refresh(&self) -> bool {
        false
    }
}

/// Bundles from `.axiom/infrastructure/<env>/axiom/<resource id>/`.
#[derive(Default)]
pub struct FolderBundles(BTreeMap<String, Bundle>);

impl BundleSource for FolderBundles {
    fn bundle(&self, sha: &str) -> Option<Bundle> {
        self.0.get(sha).cloned()
    }
}

fn convert(b: deploy_bundle::Bundle) -> Result<Bundle, Fail> {
    let mut files = Vec::new();
    for f in &b.files {
        let bytes = std::fs::read(&f.source).map_err(|e| Fail::new("AXINFRA_CLI", format!("read {}: {e}", f.source.display())))?;
        files.push(BundleFile { sha256: f.sha256.clone(), bytes });
    }
    Ok(Bundle { manifest_sha256: b.manifest_sha256, manifest: b.manifest, files })
}

/// The hand-off folder of one resource.
pub fn bundle_dir(root: &Path, env: &str, resource: &str) -> PathBuf {
    super::infra_link::environment_dir(root, env, None).join("axiom").join(resource)
}

/// Read every hand-off folder present: workload package inputs and site
/// build folders of the plan's `axiomCloud` rows.
pub fn folder_bundles(root: &Path, plan: &Plan, env: &str) -> Result<FolderBundles, Fail> {
    let mut out = BTreeMap::new();
    let axiom = |provider: &Option<String>| -> bool {
        let id = provider.clone().or_else(|| plan.providers.iter().find(|p| p.default).map(|p| p.id.clone()));
        id.and_then(|i| plan.provider(&i).map(|p| p.kind)) == Some(ProviderKind::AxiomCloud)
    };
    for w in plan.workloads.iter().filter(|w| axiom(&w.provider)) {
        let dir = bundle_dir(root, env, &w.id);
        if dir.is_dir() {
            let b = convert(deploy_bundle::backend(&dir).map_err(|e| Fail::new("AXINFRA_CLI", format!("{}: {e:#}", w.id)))?)?;
            out.insert(b.manifest_sha256.clone(), b);
        }
    }
    for r in plan.resources.iter().filter(|r| r.kind == ResourceKind::Site && plan.provider(&r.provider).map(|p| p.kind) == Some(ProviderKind::AxiomCloud)) {
        let dir = bundle_dir(root, env, &r.id);
        if dir.is_dir() {
            let b = convert(deploy_bundle::frontend(&dir, deploy_bundle::Spa::Auto).map_err(|e| Fail::new("AXINFRA_CLI", format!("{}: {e:#}", r.id)))?)?;
            out.insert(b.manifest_sha256.clone(), b);
        }
    }
    Ok(FolderBundles(out))
}

/// The ids of the workloads that run on an `axiomCloud` provider.
pub fn axiom_workloads(plan: &Plan) -> Vec<String> {
    plan.workloads
        .iter()
        .filter(|w| {
            let provider = w.provider.clone().or_else(|| plan.providers.iter().find(|p| p.default).map(|p| p.id.clone()));
            provider.and_then(|i| plan.provider(&i).map(|p| p.kind)) == Some(ProviderKind::AxiomCloud)
        })
        .map(|w| w.id.clone())
        .collect()
}

/// Release digests of the `axiomCloud` workloads: `sha256:<input.json digest>`
/// of each hand-off folder present.
pub fn workload_digests(root: &Path, plan: &Plan, env: &str) -> Result<BTreeMap<String, String>, Fail> {
    let mut out = BTreeMap::new();
    for w in &plan.workloads {
        let provider = w.provider.clone().or_else(|| plan.providers.iter().find(|p| p.default).map(|p| p.id.clone()));
        if provider.and_then(|i| plan.provider(&i).map(|p| p.kind)) != Some(ProviderKind::AxiomCloud) {
            continue;
        }
        let dir = bundle_dir(root, env, &w.id);
        if dir.is_dir() {
            let b = deploy_bundle::backend(&dir).map_err(|e| Fail::new("AXINFRA_CLI", format!("{}: {e:#}", w.id)))?;
            out.insert(w.id.clone(), format!("sha256:{}", b.manifest_sha256));
        }
    }
    Ok(out)
}

/// INT10-FIX (C10-25): `site.<s>` → `bundleSha256` of each `axiomCloud`
/// site whose hand-off folder is present: the manifest digest of the bundle
/// [`folder_bundles`] offers the driver, so the engine's site row names
/// exactly the bundle the driver can upload (a new build is a new digest,
/// hence one redeploy; the same build is a no-op).
pub fn site_digests(root: &Path, plan: &Plan, env: &str) -> Result<BTreeMap<String, String>, Fail> {
    let mut out = BTreeMap::new();
    for r in plan.resources.iter().filter(|r| r.kind == ResourceKind::Site && plan.provider(&r.provider).map(|p| p.kind) == Some(ProviderKind::AxiomCloud)) {
        let dir = bundle_dir(root, env, &r.id);
        if dir.is_dir() {
            let b = deploy_bundle::frontend(&dir, deploy_bundle::Spa::Auto).map_err(|e| Fail::new("AXINFRA_CLI", format!("{}: {e:#}", r.id)))?;
            out.insert(r.id.clone(), b.manifest_sha256);
        }
    }
    Ok(out)
}

/// INT10-FIX (C10-25): the link step's hand-off of each `axiomCloud` site:
/// the frontend's built output (`dist`, `build` or `out` of the project the
/// site names) copied into [`bundle_dir`], replacing what was there.
/// Symbolic links are refused, as for a site's content digest. A frontend
/// with no build output is reported and skipped (the apply then asks for
/// the link step). Returns `(site, folder or why skipped, written)`.
pub fn write_site_bundles(infra_root: &Path, plan: &Plan, projects: &BTreeMap<String, PathBuf>, env: &str) -> anyhow::Result<Vec<(String, String, bool)>> {
    use anyhow::Context as _;
    let mut out = Vec::new();
    for r in plan.resources.iter().filter(|r| r.kind == ResourceKind::Site && plan.provider(&r.provider).map(|p| p.kind) == Some(ProviderKind::AxiomCloud)) {
        let Some(TypedValue::String(alias)) = r.property("frontend") else { continue };
        let Some(project) = projects.get(alias) else {
            out.push((r.id.clone(), format!("frontend `{alias}` is not a [projects.<alias>] entry"), false));
            continue;
        };
        let Ok(built) = deploy_bundle::default_frontend_dir(project) else {
            out.push((r.id.clone(), format!("no build output in {} (dist/, build/ or out/); build the frontend, then link again", project.display()), false));
            continue;
        };
        let dest = bundle_dir(infra_root, env, &r.id);
        let parent = dest.parent().context("hand-off folder has no parent")?;
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        let staging = parent.join(format!(".{}.tmp", r.id));
        if staging.exists() {
            std::fs::remove_dir_all(&staging).with_context(|| format!("remove {}", staging.display()))?;
        }
        copy_tree(&built, &staging)?;
        if dest.exists() {
            std::fs::remove_dir_all(&dest).with_context(|| format!("remove {}", dest.display()))?;
        }
        std::fs::rename(&staging, &dest).with_context(|| format!("move {} to {}", staging.display(), dest.display()))?;
        out.push((r.id.clone(), dest.display().to_string(), true));
    }
    Ok(out)
}

fn copy_tree(from: &Path, to: &Path) -> anyhow::Result<()> {
    use anyhow::Context as _;
    std::fs::create_dir_all(to).with_context(|| format!("create {}", to.display()))?;
    for entry in std::fs::read_dir(from).with_context(|| format!("read {}", from.display()))? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let path = entry.path();
        let target = to.join(entry.file_name());
        if ty.is_symlink() {
            anyhow::bail!("{}: a site's built output may not contain symbolic links", path.display());
        } else if ty.is_dir() {
            copy_tree(&path, &target)?;
        } else if ty.is_file() {
            std::fs::copy(&path, &target).with_context(|| format!("copy {}", path.display()))?;
        }
    }
    Ok(())
}

/// The environment's `project:` setting of `provider` (a string, or a
/// parameter with a value in this environment).
fn project_setting(penv: &PlanEnvironment, provider: &str) -> Option<String> {
    let v = &penv.providers.iter().find(|x| x.provider == provider)?.settings.iter().find(|s| s.name == "project")?.value;
    let v = match v {
        TypedValue::Parameter(id) => &penv.parameters.iter().find(|p| &p.parameter == id)?.value,
        v => v,
    };
    match v {
        TypedValue::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

/// The engine binding of one `axiomCloud` provider (DC10-15).
pub fn binding(root: &Path, plan: &Plan, penv: &PlanEnvironment, provider: &str) -> Result<ProviderBinding, Fail> {
    if in_ci() {
        return Err(Fail::new(
            "AXINFRA_AXIOM_CI_UNSUPPORTED",
            "applying axiomCloud resources from CI needs a CI token from Axiom Cloud, which is not available yet; run it from your machine with your own session",
        ));
    }
    let endpoint = origin(penv)?;
    let linked = crate::auth_store::get_project_id_if_present(root).ok().flatten().unwrap_or_default();
    let bundles = folder_bundles(root, plan, &penv.name)?;
    let driver = AxiomCloudDriver::over_http_with(endpoint.as_deref(), Arc::new(Session), Arc::new(bundles), DriverConfig::for_plan(plan))
        .map_err(|e| Fail::new(e.provider_code.clone(), e.message.clone()))?;
    let b = ProviderBinding::from_plan(plan, penv, provider, Arc::new(driver), endpoint, REGION, &linked)?;
    // The environment's `project:` setting names the Cloud project.
    let account = project_setting(penv, provider).unwrap_or(b.account.clone());
    if account.is_empty() {
        return Err(Fail::new(
            "AXINFRA_PROVIDER_UNBOUND",
            format!("provider `{provider}` names no Axiom Cloud project: set `project:` in environment `{}`, or link this folder with `axiom project link`", penv.name),
        ));
    }
    Ok(ProviderBinding { account, ..b })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ci_is_detected() {
        // Only reads; the variables of this process decide.
        let _ = in_ci();
    }

    #[test]
    fn bundle_dir_is_under_the_environment() {
        let d = bundle_dir(Path::new("/p"), "production", "workload.api");
        assert!(d.ends_with("production/axiom/workload.api"), "{}", d.display());
    }
}
