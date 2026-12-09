//! Frontend wiring at build time (part 50 §7.3; IF2 design contract B12): a
//! frontend whose `[contracts.<n>]` says `baseUrlFrom = "<alias>.<output>"`
//! gets the URL from the infrastructure project named by
//! `[infrastructure.<alias>] project`, for the selected environment.
//!
//! * The output's name, type and `public` flag come from the project's
//!   public contract, `<project>/.axiom/contracts/<name>.axiom`, alone
//!   (`AIN391`–`AIN393`).
//! * The value comes from `<project>/.axiom/infrastructure/<env>[/<instance>]/outputs.json`,
//!   the same reader the link step uses (`AIN311` when missing, for another
//!   environment, or stale against the built plan).
//! * The environment is the one selected with [`set_environment`]; without
//!   one, the project's single emulated environment (as `axiom run` links).
//! * Each wired value's provenance `{alias, environment, instance?, output,
//!   outputsSha256}` is returned for the runtime configuration.
//!
//! The UI lock keeps the `baseUrlFrom` text; resolved URLs exist only in
//! memory for one build (axiom-lib `ui_contract::read_wired_lock`).
use super::infra_link::{environment_dir, read_outputs};
use anyhow::{anyhow, bail, Context, Result};
use axiom_lib::deps_manifest::{parse_axiom_deps_v2, AxiomDepsManifestV2, INFRASTRUCTURE_CONTRACT_TYPE};
use axiom_lib::infrastructure::contract::{contract_from_package_value, InfrastructureContractIR};
use axiom_lib::infrastructure::frontend::{parse_output_reference, wire_base_url, WiringProvenance};
use axiom_lib::infrastructure::outputs::Outputs;
use axiom_lib::infrastructure::{Mode, Plan};
use axiom_lib::ui_contract::{read_wired_lock, wire_base_urls, BaseUrlResolver, UiContractLock};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const MANIFEST: &str = "AxiomDeps.toml";

/// The environment (and instance) a frontend build wires outputs from.
static SELECTED: OnceLock<(String, Option<String>)> = OnceLock::new();

/// Select the infrastructure environment for this command's frontend build
/// (`--env`, `--instance`). Without a call, the single emulated environment
/// of each infrastructure project is used.
pub fn set_environment(environment: Option<String>, instance: Option<String>) -> Result<()> {
    match (environment, instance) {
        (Some(environment), instance) => SELECTED
            .set((environment, instance))
            .map_err(|_| anyhow!("--env is selected once per command")),
        (None, Some(_)) => bail!("--instance needs --env"),
        (None, None) => Ok(()),
    }
}

/// The `--env`/`--instance` selection of this command, if any.
pub fn selected() -> Option<&'static (String, Option<String>)> {
    SELECTED.get()
}

/// Check the `--env` selection of a frontend build before anything is
/// compiled or assembled (`axiom build`, `axiom ui build`): every
/// `baseUrlFrom` in the UI lock is wired for the selected environment
/// (`AIN310`, `AIN311`, `AIN391`–`AIN393`, including `AIN392` for a
/// non-https URL in a live environment), and every
/// `[infrastructure.<alias>]` project of the frontend must declare it
/// (`AIN310`). Without `--env` nothing is checked here: application
/// assembly wires the single emulated environment when it reads the lock.
pub fn check_selected_environment(lock_path: &Path) -> Result<()> {
    check_selection(lock_path, SELECTED.get().cloned())
}

fn check_selection(lock_path: &Path, selected: Option<(String, Option<String>)>) -> Result<()> {
    let Some(selected) = selected else {
        return Ok(());
    };
    let mut wiring = FrontendWiring::with_environment(lock_path, Some(selected.clone()));
    // Only the wiring is checked here; the build itself reads and verifies
    // the lock (artifacts, signatures) as before.
    if lock_path.is_file() {
        let bytes = std::fs::read(lock_path).with_context(|| format!("read UI lock {}", lock_path.display()))?;
        let mut lock: UiContractLock = serde_json::from_slice(&bytes).context("parse UI lock JSON")?;
        wire_base_urls(&mut lock, &mut wiring)?;
    }
    let aliases: Vec<String> = wiring.manifest()?.1.infrastructure.keys().cloned().collect();
    if aliases.is_empty() {
        bail!(
            "AIN310: --env {} selects an infrastructure environment, but this frontend declares no [infrastructure.<alias>] project",
            selected.0
        );
    }
    for alias in aliases {
        wiring.project(&alias)?;
    }
    Ok(())
}

/// One infrastructure project, read for the selected environment.
struct Project {
    contract: InfrastructureContractIR,
    outputs: Option<Outputs>,
    environment: String,
    instance: Option<String>,
}

/// The [`BaseUrlResolver`] of one frontend build.
pub struct FrontendWiring {
    lock_path: PathBuf,
    selected: Option<(String, Option<String>)>,
    manifest: Option<(PathBuf, AxiomDepsManifestV2)>,
    projects: BTreeMap<String, Project>,
    /// Provenance per contract alias, filled as values are wired.
    pub provenance: BTreeMap<String, WiringProvenance>,
}

impl FrontendWiring {
    /// A resolver for the frontend whose UI lock is `lock_path`, using the
    /// environment chosen with [`set_environment`].
    pub fn for_lock(lock_path: &Path) -> Self {
        Self::with_environment(lock_path, SELECTED.get().cloned())
    }

    /// A resolver with an explicit selection (`None`: the single emulated
    /// environment).
    pub fn with_environment(lock_path: &Path, selected: Option<(String, Option<String>)>) -> Self {
        Self { lock_path: lock_path.to_path_buf(), selected, manifest: None, projects: BTreeMap::new(), provenance: BTreeMap::new() }
    }

    /// The frontend manifest: the nearest `AxiomDeps.toml` above the lock
    /// (development locks live under `.axiom/dev`). Read only when a lock
    /// entry has `baseUrlFrom`, so other frontends are unaffected.
    fn manifest(&mut self) -> Result<&(PathBuf, AxiomDepsManifestV2)> {
        if self.manifest.is_none() {
            let lock = std::path::absolute(&self.lock_path)?;
            let path = lock
                .ancestors()
                .skip(1)
                .map(|d| d.join(MANIFEST))
                .find(|p| p.is_file())
                .ok_or_else(|| anyhow!("baseUrlFrom needs the frontend AxiomDeps.toml above {}", lock.display()))?;
            let text = std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
            let manifest = parse_axiom_deps_v2(&text).with_context(|| format!("{} is not a valid manifest", path.display()))?;
            if manifest.contract_type.as_deref() != Some("frontend") {
                bail!("{}: baseUrlFrom is allowed only in a frontend manifest (type = \"frontend\")", path.display());
            }
            self.manifest = Some((path.parent().unwrap_or(Path::new(".")).to_path_buf(), manifest));
        }
        Ok(self.manifest.as_ref().expect("set above"))
    }

    fn project(&mut self, alias: &str) -> Result<&Project> {
        if !self.projects.contains_key(alias) {
            let (dir, manifest) = self.manifest()?;
            let reference = manifest.infrastructure.get(alias).ok_or_else(|| {
                anyhow!("baseUrlFrom names `{alias}`, which is not declared; add [infrastructure.{alias}] project = \"<infrastructure project directory>\"")
            })?;
            let root = dir.join(&reference.project);
            let selected = self.selected.clone();
            let project = load_project(&root, selected)?;
            self.projects.insert(alias.to_owned(), project);
        }
        Ok(&self.projects[alias])
    }
}

impl BaseUrlResolver for FrontendWiring {
    fn resolve(&mut self, contract_alias: &str, base_url_from: &str) -> Result<String> {
        let reference = parse_output_reference(base_url_from).map_err(|e| anyhow!("{e}"))?;
        let project = self.project(&reference.alias)?;
        let wired = wire_base_url(
            &project.contract,
            project.outputs.as_ref(),
            &project.environment,
            project.instance.as_deref(),
            &reference,
        )
        .map_err(|e| anyhow!("{}: contracts.{contract_alias}.baseUrlFrom = \"{base_url_from}\": {}", e.code, e.message))?;
        self.provenance.insert(contract_alias.to_owned(), wired.provenance);
        Ok(wired.value)
    }
}

/// The UI lock of a frontend build with every `baseUrlFrom` wired, and the
/// provenance per contract alias (empty when nothing is wired).
pub fn read_lock_for_build(lock_path: &Path) -> Result<(UiContractLock, BTreeMap<String, WiringProvenance>)> {
    let mut wiring = FrontendWiring::for_lock(lock_path);
    let lock = read_wired_lock(lock_path, &mut wiring)?;
    Ok((lock, wiring.provenance))
}

/// Read the infrastructure project at `root`: its manifest type
/// (`AIN303`), its one built public contract, the environment, and that
/// environment's outputs (checked against the built plan when it exists).
fn load_project(root: &Path, selected: Option<(String, Option<String>)>) -> Result<Project> {
    let shown = root.display();
    let manifest_path = root.join(MANIFEST);
    let manifest = std::fs::read_to_string(&manifest_path)
        .ok()
        .and_then(|t| parse_axiom_deps_v2(&t).ok())
        .filter(|m| m.contract_type.as_deref() == Some(INFRASTRUCTURE_CONTRACT_TYPE));
    if manifest.is_none() {
        bail!("AIN303: `{shown}` is not an infrastructure project (its AxiomDeps.toml must say type = \"infrastructure\")");
    }
    let (contract, plan_path) = built_contract(root)?;
    let (environment, instance) = match selected {
        Some((environment, instance)) => {
            if !contract.environments.iter().any(|e| e.name == environment) {
                let all: Vec<&str> = contract.environments.iter().map(|e| e.name.as_str()).collect();
                bail!("AIN310: environment `{environment}` is not declared in {} (declared: {})", contract.namespace, all.join(", "));
            }
            (environment, instance)
        }
        None => {
            let emulated: Vec<&str> =
                contract.environments.iter().filter(|e| e.mode == Mode::Emulated).map(|e| e.name.as_str()).collect();
            match emulated.as_slice() {
                [one] => ((*one).to_owned(), None),
                [] => bail!("AIN310: {} declares no emulated environment; choose one with --env", contract.namespace),
                many => bail!("AIN310: {} declares several emulated environments ({}); choose one with --env", contract.namespace, many.join(", ")),
            }
        }
    };
    let outputs = read_outputs(&environment_dir(root, &environment, instance.as_deref()))?;
    if let (Some(outputs), Ok(bytes)) = (&outputs, std::fs::read(&plan_path)) {
        let mut plan = Plan::from_canonical_bytes(&bytes).map_err(|e| anyhow!("AIN303: {}: {e}", plan_path.display()))?;
        plan.normalize();
        let digest = plan.sha256().map_err(|e| anyhow!("AIN303: {}: {e}", plan_path.display()))?;
        if outputs.environment == environment && outputs.instance == instance && outputs.plan_sha256 != digest {
            bail!("AIN311: Outputs for {environment} are stale: they were applied from another plan; run `axiom infra apply --env {environment}` in {} to apply the current plan (emulated environments only in this release)", root.display());
        }
    }
    Ok(Project { contract, outputs, environment, instance })
}

/// The one infrastructure contract package in `<root>/.axiom/contracts`, and
/// its plan's path beside it.
fn built_contract(root: &Path) -> Result<(InfrastructureContractIR, PathBuf)> {
    let dir = root.join(".axiom/contracts");
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("axiom") || !path.is_file() {
            continue;
        }
        let Ok(value) = std::fs::read(&path).map_err(anyhow::Error::from).and_then(|b| Ok(serde_json::from_slice::<serde_json::Value>(&b)?)) else {
            continue;
        };
        if let Ok(contract) = contract_from_package_value(&value) {
            found.push((contract, path.with_extension("plan.json")));
        }
    }
    match found.len() {
        1 => Ok(found.pop().expect("one")),
        0 => bail!("AIN303: `{}` has no built infrastructure contract in .axiom/contracts; run `axiom infra build` there", root.display()),
        _ => bail!("AIN303: `{}` has several infrastructure contracts in .axiom/contracts; keep one", root.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axiom_lib::infrastructure::contract::{ContractEnvironment, ContractOutput};
    use axiom_lib::infrastructure::outputs::{OutputValue, StateSerialRef};
    use axiom_lib::infrastructure::{Dec, OutputType, Sha256Digest, TypedValue};
    use axiom_lib::package::PackageIdentity;

    /// B12 fixture: `infra` (a hand-built contract package with a public
    /// `apiUrl`, a private `internalUrl`, an int `replicas`; sandbox emulated,
    /// production live) and `web` with `baseUrlFrom = "infra.apiUrl"`.
    struct Fixture {
        _dir: tempfile::TempDir,
        infra: PathBuf,
        web: PathBuf,
    }

    fn contract() -> InfrastructureContractIR {
        let mut c = InfrastructureContractIR::new("shop.infra");
        c.environments = vec![
            ContractEnvironment { id: "environment.production".into(), name: "production".into(), mode: Mode::Live },
            ContractEnvironment { id: "environment.sandbox".into(), name: "sandbox".into(), mode: Mode::Emulated },
        ];
        let out = |name: &str, ty, public| ContractOutput { id: format!("output.{name}"), name: name.into(), ty, public };
        c.outputs = vec![
            out("apiUrl", OutputType::String, true),
            out("internalUrl", OutputType::String, false),
            out("replicas", OutputType::Int32, true),
        ];
        c
    }

    fn outputs(environment: &str, mode: Mode, api_url: &str) -> Outputs {
        Outputs {
            format: axiom_lib::infrastructure::OUTPUTS_FORMAT.into(),
            namespace: "shop.infra".into(),
            environment: environment.into(),
            instance: None,
            mode,
            plan_sha256: Sha256Digest::of(b"hand-made"),
            state: StateSerialRef { lineage: "3f2b8c1e-9a4d-4e6f-8b2a-1c3d5e7f9a0b".into(), serial: Dec(1) },
            outputs: vec![
                OutputValue { name: "apiUrl".into(), ty: OutputType::String, value: TypedValue::String(api_url.into()) },
                OutputValue { name: "internalUrl".into(), ty: OutputType::String, value: TypedValue::String("https://internal.example".into()) },
            ],
            attributes: vec![],
        }
    }

    fn write_outputs(infra: &Path, directory: &str, outputs: &Outputs) {
        let dir = infra.join(".axiom/infrastructure").join(directory);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("outputs.json"), outputs.to_canonical_bytes().unwrap()).unwrap();
    }

    fn fixture(base_url_from: &str) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let infra = dir.path().join("infra");
        let web = dir.path().join("web");
        std::fs::create_dir_all(infra.join(".axiom/contracts")).unwrap();
        std::fs::create_dir_all(web.join(".axiom/dev")).unwrap();
        std::fs::write(infra.join(MANIFEST), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
        let package = axiom_lib::infrastructure::package::encode_package(
            &contract(),
            PackageIdentity { name: "shop.infra".into(), version: "0.1.0".into() },
        )
        .unwrap();
        std::fs::write(infra.join(".axiom/contracts/infra.axiom"), package.bytes).unwrap();
        write_outputs(&infra, "sandbox", &outputs("sandbox", Mode::Emulated, "http://127.0.0.1:8787"));
        std::fs::write(
            web.join(MANIFEST),
            format!(
                "type = \"frontend\"\ntargets = [\"web\"]\n\n[contracts.shop]\nartifact = \"../backend/.axiom/contracts/backend.axiom\"\nbaseUrlFrom = \"{base_url_from}\"\n\n[infrastructure.infra]\nproject = \"../infra\"\n"
            ),
        )
        .unwrap();
        Fixture { _dir: dir, infra, web }
    }

    fn resolve(f: &Fixture, selected: Option<(&str, Option<&str>)>, from: &str) -> Result<(String, Option<WiringProvenance>)> {
        let lock = f.web.join(".axiom/dev/axiom.ui.lock.json");
        let mut wiring =
            FrontendWiring::with_environment(&lock, selected.map(|(e, i)| (e.to_owned(), i.map(str::to_owned))));
        let url = wiring.resolve("shop", from)?;
        Ok((url, wiring.provenance.remove("shop")))
    }

    fn code(r: Result<(String, Option<WiringProvenance>)>) -> String {
        let message = format!("{:#}", r.unwrap_err());
        message.split(':').next().unwrap().to_owned()
    }

    #[test]
    fn b12_the_build_uses_the_public_output_and_records_provenance() {
        let f = fixture("infra.apiUrl");
        let (url, provenance) = resolve(&f, None, "infra.apiUrl").unwrap();
        assert_eq!(url, "http://127.0.0.1:8787");
        let bytes = std::fs::read(f.infra.join(".axiom/infrastructure/sandbox/outputs.json")).unwrap();
        assert_eq!(
            provenance.unwrap(),
            WiringProvenance {
                alias: "infra".into(),
                environment: "sandbox".into(),
                instance: None,
                output: "apiUrl".into(),
                outputs_sha256: Sha256Digest::of(&bytes).to_hex(),
            }
        );
        // Explicit selection of the same environment gives the same value.
        assert_eq!(resolve(&f, Some(("sandbox", None)), "infra.apiUrl").unwrap().0, url);
    }

    #[test]
    fn b12_refusals() {
        let f = fixture("infra.apiUrl");
        assert_eq!(code(resolve(&f, None, "infra.internalUrl")), "AIN391");
        assert_eq!(code(resolve(&f, None, "infra.Buckets.uploads.url")), "AIN393");
        assert_eq!(code(resolve(&f, None, "infra.nothing")), "AIN393");
        assert_eq!(code(resolve(&f, None, "infra.replicas")), "AIN392");
        // Outputs for another environment: sandbox's file holds production.
        write_outputs(&f.infra, "sandbox", &outputs("production", Mode::Live, "https://api.shop.example"));
        assert_eq!(code(resolve(&f, None, "infra.apiUrl")), "AIN311");
        // No outputs for production yet.
        assert_eq!(code(resolve(&f, Some(("production", None)), "infra.apiUrl")), "AIN311");
        // Non-https in a live environment.
        write_outputs(&f.infra, "production", &outputs("production", Mode::Live, "http://localhost:8787"));
        assert_eq!(code(resolve(&f, Some(("production", None)), "infra.apiUrl")), "AIN392");
        write_outputs(&f.infra, "production", &outputs("production", Mode::Live, "https://api.shop.example"));
        assert_eq!(resolve(&f, Some(("production", None)), "infra.apiUrl").unwrap().0, "https://api.shop.example");
        // An instance without its own outputs.
        assert_eq!(code(resolve(&f, Some(("production", Some("pr7"))), "infra.apiUrl")), "AIN311");
        assert_eq!(code(resolve(&f, Some(("staging", None)), "infra.apiUrl")), "AIN310");
        // Not public is refused from the contract alone, with no outputs.
        std::fs::remove_dir_all(f.infra.join(".axiom/infrastructure")).unwrap();
        assert_eq!(code(resolve(&f, None, "infra.internalUrl")), "AIN391");
        assert_eq!(code(resolve(&f, None, "infra.apiUrl")), "AIN311");
    }

    #[test]
    fn project_and_manifest_refusals() {
        let f = fixture("infra.apiUrl");
        // Outputs applied from another plan than the built one are stale.
        std::fs::write(f.infra.join(".axiom/contracts/infra.plan.json"), b"{}").unwrap();
        assert_eq!(code(resolve(&f, None, "infra.apiUrl")), "AIN303");
        std::fs::remove_file(f.infra.join(".axiom/contracts/infra.plan.json")).unwrap();
        std::fs::write(f.infra.join(MANIFEST), "type = \"backend\"\n").unwrap();
        assert_eq!(code(resolve(&f, None, "infra.apiUrl")), "AIN303");
        std::fs::write(f.infra.join(MANIFEST), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
        std::fs::remove_file(f.infra.join(".axiom/contracts/infra.axiom")).unwrap();
        assert_eq!(code(resolve(&f, None, "infra.apiUrl")), "AIN303");
        let f = fixture("infra.apiUrl");
        assert!(format!("{:#}", resolve(&f, None, "platform.apiUrl").unwrap_err()).contains("[infrastructure.platform]"));
    }

    /// A UI lock whose one entry `shop` says `baseUrlFrom = from`.
    fn write_lock(f: &Fixture, from: &str) -> PathBuf {
        let lock = f.web.join(".axiom/dev/axiom.ui.lock.json");
        let text = serde_json::json!({
            "format": axiom_lib::ui_contract::UI_LOCK_FORMAT,
            "contracts": {"shop": {
                "artifact": "../backend/.axiom/contracts/backend.axiom",
                "artifactSha256": "0".repeat(64),
                "projectId": "shop.backend",
                "projectVersion": "1.0.0",
                "minRuntimeVersion": 1,
                "baseUrlFrom": from,
                "audience": "public",
                "operations": [],
            }},
        });
        std::fs::write(&lock, serde_json::to_vec(&text).unwrap()).unwrap();
        lock
    }

    fn check_code(lock: &Path, selected: Option<(&str, Option<&str>)>) -> Option<String> {
        check_selection(lock, selected.map(|(e, i)| (e.to_owned(), i.map(str::to_owned))))
            .err()
            .map(|e| format!("{e:#}").split(':').next().unwrap().to_owned())
    }

    #[test]
    fn b12_selected_environment_is_checked_before_the_build() {
        let f = fixture("infra.apiUrl");
        let lock = write_lock(&f, "infra.apiUrl");
        // No --env: nothing is checked here (assembly wires the emulated one).
        assert_eq!(check_code(&lock, None), None);
        assert_eq!(check_code(&lock, Some(("sandbox", None))), None);
        // Undeclared environment.
        assert_eq!(check_code(&lock, Some(("staging", None))).as_deref(), Some("AIN310"));
        // http in a live environment.
        write_outputs(&f.infra, "production", &outputs("production", Mode::Live, "http://api.shop.example"));
        assert_eq!(check_code(&lock, Some(("production", None))).as_deref(), Some("AIN392"));
        write_outputs(&f.infra, "production", &outputs("production", Mode::Live, "https://api.shop.example"));
        assert_eq!(check_code(&lock, Some(("production", None))), None);
        // A lock without baseUrlFrom still has its environment checked
        // against every declared infrastructure project.
        std::fs::remove_file(&lock).unwrap();
        assert_eq!(check_code(&lock, Some(("staging", None))).as_deref(), Some("AIN310"));
        assert_eq!(check_code(&lock, Some(("production", None))), None);
        // A frontend with no infrastructure project cannot select one.
        std::fs::write(f.web.join(MANIFEST), "type = \"frontend\"\ntargets = [\"web\"]\n").unwrap();
        assert_eq!(check_code(&lock, Some(("production", None))).as_deref(), Some("AIN310"));
    }

    #[test]
    fn locks_without_base_url_from_never_read_the_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("axiom.ui.lock.json");
        let mut wiring = FrontendWiring::with_environment(&lock, None);
        let mut empty = UiContractLock { format: axiom_lib::ui_contract::UI_LOCK_FORMAT.into(), contracts: BTreeMap::new() };
        axiom_lib::ui_contract::wire_base_urls(&mut empty, &mut wiring).unwrap();
        assert!(wiring.manifest.is_none() && wiring.provenance.is_empty());
    }
}
