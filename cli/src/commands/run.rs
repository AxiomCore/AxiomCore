use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::SystemTime,
};

use anyhow::{bail, Context, Result};
use axiom_lib::{
    extension_source::resolve_extension_sources_allow_pending_exports,
    ui_contract::{
        read_manifest, resolve_manifest, verify_lock, write_lock, UiContractLock, UI_LOCK_FORMAT,
    },
};
use clap::ValueEnum;
use regex::Regex;
use serde::Deserialize;
use tokio::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RunMode {
    Service,
    Mock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcoreSourceKind {
    Frontend,
    Backend,
    Database,
}

#[derive(Debug, Deserialize)]
struct DevelopmentApplication {
    name: String,
    #[serde(default = "default_application_version")]
    version: String,
}

#[derive(Debug, Default, Deserialize)]
struct DevelopmentManifestMetadata {
    application: Option<DevelopmentApplication>,
}

fn default_application_version() -> String {
    "0.1.0".into()
}

/// IF1 L1 gate: `axiom run` never classifies infrastructure as a backend or
/// general source. Running infrastructure locally arrives with the sandbox.
pub const INFRASTRUCTURE_RUN_REFUSAL: &str = "AIN158: infrastructure declarations require the offline infrastructure compiler; `axiom run` cannot run an infrastructure project. Check and build it with `axiom infra`; running infrastructure locally arrives with the sandbox";

pub fn classify_acore_source(source: &Path) -> Result<AcoreSourceKind> {
    if source.extension().is_some_and(|e| e == "axiom") {
        if axiom_database::developer::read_release(source).is_ok()
            || axiom_database::developer::read_bundle(source).is_ok()
        {
            return Ok(AcoreSourceKind::Database);
        }
        if let Ok(axiom_lib::package::DecodedAxiomPackage::Package(package)) =
            axiom_lib::package::decode_axiom_package(&fs::read(source)?)
        {
            if package.contents.kind() == axiom_lib::package::PackageKind::Infrastructure {
                bail!("{INFRASTRUCTURE_RUN_REFUSAL}");
            }
            if axiom_lib::database::contract_from_package(&package).is_ok() {
                return Ok(AcoreSourceKind::Database);
            }
        }
    }
    let uri = reqwest::Url::from_file_path(source.canonicalize()?)
        .map_err(|_| anyhow::anyhow!("invalid Acore source path"))?;
    if let Some((_, manifest)) =
        acore::backend::audience::manifest(uri.as_str(), &std::collections::HashMap::new())
    {
        // On the authored type, before the strict read, so a malformed
        // infrastructure manifest is refused the same way.
        if axiom_lib::deps_manifest::contract_type_hint(&manifest).as_deref()
            == Some(axiom_lib::deps_manifest::INFRASTRUCTURE_CONTRACT_TYPE)
        {
            bail!("{INFRASTRUCTURE_RUN_REFUSAL}");
        }
        if axiom_lib::deps_manifest::authored_contract_type(&manifest)?.as_deref()
            == Some("database")
        {
            return Ok(AcoreSourceKind::Database);
        }
    }
    if source.extension().and_then(|value| value.to_str()) != Some("acore") {
        bail!(
            "`axiom run` expected an .acore source or .axiomapp package, got {}",
            source.display()
        );
    }
    let text = fs::read_to_string(source)
        .with_context(|| format!("read Acore source {}", source.display()))?;
    let module = Regex::new(r"(?m)^\s*module\s+[A-Za-z_][A-Za-z0-9_.]*\s*$")?;
    let ui_declaration = Regex::new(r"(?m)^\s*(app|page|component)\s+[A-Za-z_]")?;
    if module.is_match(&text) && ui_declaration.is_match(&text) {
        Ok(AcoreSourceKind::Frontend)
    } else {
        Ok(AcoreSourceKind::Backend)
    }
}

pub async fn handle_backend(
    source: PathBuf,
    mode: RunMode,
    environment: Option<String>,
    host: String,
    port: u16,
    debug: bool,
    variant: Option<String>,
    deployment: Option<PathBuf>,
    bindings: Option<PathBuf>,
    delivery: Option<PathBuf>,
    fixtures: Option<PathBuf>,
    identities: Option<PathBuf>,
    watch: bool,
) -> Result<()> {
    match mode {
        RunMode::Mock => {
            super::mock::handle(super::server_command_contract::MockInput {
                cloud: false,
                profile: super::server_command_contract::MockProfile::Auto,
                common: super::server_command_contract::CommonInput {
                    environment: environment.clone(),
                    input: Some(source),
                    plan: None,
                    delivery,
                    deployment,
                    bindings,
                    fixtures,
                    identities,
                    variant,
                    watch,
                    host: host.parse().context("mock host must be an IP address")?,
                    port,
                    debug,
                    inspect_ownership: false,
                },
            })
            .await
        }
        RunMode::Service => {
            super::serve::handle(super::server_command_contract::ServeInput {
                mock: false,
                common: super::server_command_contract::CommonInput {
                    environment,
                    input: Some(source),
                    plan: None,
                    delivery,
                    deployment,
                    bindings,
                    fixtures,
                    identities,
                    variant,
                    watch,
                    host: host
                        .parse()
                        .context("backend --host must be an IP address")?,
                    port,
                    debug,
                    inspect_ownership: false,
                },
            })
            .await
        }
    }
}

pub(super) async fn run_external_service(
    source: &Path,
    backend: axiom_lib::config::BackendConfig,
    listen: std::net::SocketAddr,
    debug: bool,
    cancellation: axiom_server::invocation::InvocationCancellation,
) -> Result<()> {
    if cancellation.is_cancelled() {
        return Ok(());
    }
    let host = listen.ip().to_string();
    let port = listen.port();
    let root = source
        .parent()
        .context("backend source has no containing directory")?;
    let language = backend.language.trim().to_ascii_lowercase();
    let mut command = match language.as_str() {
        "python" => python_service_command(&backend.entrypoint, &host, port)?,
        "go" => go_service_command(&backend.entrypoint, &host, port)?,
        other => bail!("real serving does not know how to launch backend language `{other}`; use its registered application runner"),
    };
    command
        .current_dir(root)
        .env("HOST", &host)
        .env("PORT", port.to_string())
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    // Own the complete process group: `go run` can launch a second executable.
    #[cfg(unix)]
    command.process_group(0);
    println!(
        "{}",
        serde_json::json!({"mode":"real","profile":"external-service","language":language,"address":listen,"debug":debug,"enforcement":"application-adapter-required"})
    );
    let mut child = command.spawn().with_context(|| format!("launch {} backend service; ensure its runtime and application dependencies are installed", backend.language))?;
    let process_id = child.id();
    let status = tokio::select! {
        result=child.wait()=>Some(result?),
        _=async { while !cancellation.is_cancelled() { tokio::time::sleep(std::time::Duration::from_millis(25)).await; } }=>None,
    };
    #[cfg(unix)]
    {
        // Also terminate descendants if the parent exited unexpectedly.
        if let Some(id) = process_id {
            let _ = Command::new("/bin/kill")
                .args(["-TERM", "--", &format!("-{id}")])
                .status()
                .await;
        }
    }
    if let Some(status) = status {
        if !status.success() {
            bail!("backend service exited with status {status}");
        }
    } else {
        #[cfg(not(unix))]
        child.start_kill()?;
        if tokio::time::timeout(std::time::Duration::from_secs(6), child.wait())
            .await
            .is_err()
        {
            #[cfg(unix)]
            if let Some(id) = process_id {
                let _ = Command::new("/bin/kill")
                    .args(["-KILL", "--", &format!("-{id}")])
                    .status()
                    .await;
            }
            child.kill().await?;
        }
    }
    Ok(())
}

fn python_service_command(entrypoint: &str, host: &str, port: u16) -> Result<Command> {
    let (module, symbol) = entrypoint.split_once(':').with_context(|| {
        format!("Python backend entrypoint `{entrypoint}` must use file.py:application syntax")
    })?;
    let module = module
        .trim_end_matches(".py")
        .trim_start_matches("./")
        .replace(['/', '\\'], ".");
    let mut command = Command::new("python3");
    command.args([
        "-m",
        "uvicorn",
        &format!("{module}:{symbol}"),
        "--host",
        host,
        "--port",
        &port.to_string(),
    ]);
    Ok(command)
}

fn go_service_command(entrypoint: &str, _host: &str, _port: u16) -> Result<Command> {
    if entrypoint.trim().is_empty() {
        bail!("Go backend entrypoint cannot be empty");
    }
    let mut command = Command::new("go");
    command.args(["run", entrypoint]);
    Ok(command)
}

pub async fn prepare_frontend(
    source: &Path,
    explicit_lock: Option<&Path>,
    frozen: bool,
) -> Result<PathBuf> {
    let source = fs::canonicalize(source)
        .with_context(|| format!("resolve frontend source {}", source.display()))?;
    let owner = axiom_lib::project_state::root(&source);
    let root = owner.as_path();
    axiom_lib::project_state::import_legacy(&source)?;

    if let Some(lock) = explicit_lock {
        let lock = if lock.is_absolute() {
            lock.to_path_buf()
        } else {
            std::env::current_dir()?.join(lock)
        };
        if !lock.is_file() {
            bail!("explicit UI lock does not exist: {}", lock.display());
        }
        prepare_extensions(root, &source, frozen).await?;
        return Ok(lock);
    }

    let development_root = root.join(".axiom").join("dev");
    fs::create_dir_all(&development_root)?;
    let lock = if frozen {
        axiom_lib::project_state::ui_lock(root)
    } else {
        development_root.join("axiom.ui.lock.json")
    };
    let contract_manifest = discover_contract_manifest(root)?;

    match contract_manifest {
        Some(manifest) if frozen => {
            if !lock.is_file() {
                bail!(
                    "frozen frontend run requires the reviewed lock {}; run without --frozen to prepare local development dependencies",
                    lock.display()
                );
            }
            let locked = axiom_lib::ui_contract::read_lock(&lock)?;
            verify_lock(&manifest, &locked)?;
        }
        Some(manifest) => {
            prepare_local_contracts(&manifest).await?;
            let mut resolved = resolve_manifest(&manifest)?;
            stage_development_contracts(&manifest, &lock, &mut resolved)?;
            write_lock(&lock, &resolved)?;
            println!(
                "Prepared {} local contract alias(es).",
                resolved.contracts.len()
            );
        }
        None if frozen => {
            if !lock.is_file() {
                bail!(
                    "frozen frontend run requires {}; no contract manifest or reviewed lock was found",
                    lock.display()
                );
            }
        }
        None => {
            write_lock(
                &lock,
                &UiContractLock {
                    format: UI_LOCK_FORMAT.into(),
                    contracts: BTreeMap::new(),
                },
            )?;
        }
    }

    prepare_extensions(root, &source, frozen).await?;
    Ok(lock)
}

pub fn frontend_target(source: &Path, explicit: Option<&str>) -> Result<String> {
    if let Some(target) = explicit {
        return Ok(target.into());
    }
    let root = axiom_lib::project_state::root(source);
    let configuration = root.join("AcoreUI.json");
    let targets = if configuration.is_file() {
        let manifest: axiom_ui::project::Manifest =
            serde_json::from_slice(&fs::read(configuration)?)?;
        manifest
            .targets
            .iter()
            .map(|t| t.as_str().to_string())
            .collect::<Vec<_>>()
    } else if root.join("AxiomDeps.toml").is_file() {
        axiom_lib::deps_manifest::parse_axiom_deps_v2(&fs::read_to_string(
            root.join("AxiomDeps.toml"),
        )?)?
        .targets
        .iter()
        .map(|t| t.as_str().to_string())
        .collect::<Vec<_>>()
    } else {
        vec![]
    };
    Ok(if targets.iter().any(|t| t == "web") {
        "web".into()
    } else if let Some(target) = targets.first() {
        target.clone()
    } else {
        "ios".into()
    })
}

/// Runtime lock inputs are deliberately confined beneath the lock directory.
/// A development manifest may reference a sibling backend with `..`, so copy
/// the already-resolved and verified bytes into the compiler-owned development
/// directory and make the generated lock point at that safe snapshot.
pub(crate) fn stage_development_contracts(
    manifest: &Path,
    lock: &Path,
    resolved: &mut UiContractLock,
) -> Result<()> {
    let manifest_root = manifest
        .parent()
        .context("contract manifest has no containing directory")?;
    let lock_root = lock
        .parent()
        .context("development UI lock has no containing directory")?;
    let staged_root = lock_root.join("contracts");
    fs::create_dir_all(&staged_root)?;

    for (alias, contract) in &mut resolved.contracts {
        if !alias
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
        {
            bail!("contract alias `{alias}` cannot be used as a development artifact name");
        }
        let source = manifest_root.join(&contract.artifact);
        let bytes = fs::read(&source)
            .with_context(|| format!("read resolved contract artifact {}", source.display()))?;
        let relative = PathBuf::from("contracts").join(format!("{alias}.axiom"));
        let staged = lock_root.join(&relative);
        let needs_write = fs::read(&staged)
            .map(|existing| existing != bytes)
            .unwrap_or(true);
        if needs_write {
            fs::write(&staged, &bytes).with_context(|| {
                format!("stage development contract artifact {}", staged.display())
            })?;
        }
        contract.artifact = relative;
    }
    Ok(())
}

pub fn is_managed_development_lock(lock: &Path) -> bool {
    lock.ends_with(Path::new(".axiom/dev/axiom.ui.lock.json"))
}

pub fn frontend_dependency_paths(source: &Path) -> Result<Vec<PathBuf>> {
    let source = fs::canonicalize(source)
        .with_context(|| format!("resolve frontend source {}", source.display()))?;
    let root = source
        .parent()
        .context("frontend source has no containing directory")?;
    let mut paths = Vec::new();
    if let Some(manifest) = discover_contract_manifest(root)? {
        let parsed = read_manifest(&manifest)?;
        paths.push(manifest.clone());
        let manifest_root = manifest
            .parent()
            .context("contract manifest has no containing directory")?;
        for reference in parsed.contracts.values() {
            let artifact = manifest_root.join(&reference.artifact);
            paths.push(artifact.clone());
            let local_source = local_contract_source(&artifact);
            if local_source.exists() {
                paths.push(local_source);
            }
        }
    }
    let deps = root.join("AxiomDeps.toml");
    if deps.is_file() && manifest_has_extensions(&deps)? {
        paths.push(deps.clone());
        // Watched inputs only: an extension whose exports are not derived yet
        // still has sources to watch (P4).
        for extension in resolve_extension_sources_allow_pending_exports(&deps)?.values() {
            paths.push(extension.source.clone());
            paths.extend(extension.shared_sources.iter().cloned());
        }
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn discover_contract_manifest(root: &Path) -> Result<Option<PathBuf>> {
    let dedicated = root.join("AxiomContracts.toml");
    if dedicated.is_file() {
        return Ok(Some(dedicated));
    }
    let shared = root.join("AxiomDeps.toml");
    if !shared.is_file() {
        return Ok(None);
    }
    let value: toml::Value = toml::from_str(&fs::read_to_string(&shared)?)?;
    Ok(value.get("contracts").map(|_| shared))
}

async fn prepare_local_contracts(manifest: &Path) -> Result<()> {
    let parsed = read_manifest(manifest)?;
    let root = manifest
        .parent()
        .context("contract manifest has no containing directory")?;
    for (alias, reference) in parsed.contracts {
        if reference.signature.is_some() {
            continue;
        }
        let artifact = root.join(&reference.artifact);
        let source = local_contract_source(&artifact);
        if !source.is_file() {
            if artifact.is_file() {
                continue;
            }
            bail!(
                "local contract `{alias}` is missing {} and no sibling Acore source exists at {}",
                artifact.display(),
                source.display()
            );
        }
        if !artifact.is_file()
            || fs::metadata(&artifact)?.len() == 0
            || newer_than(&source, &artifact)?
        {
            build_local_contract(&source, &artifact).await?;
            println!("Built local contract `{alias}` from {}.", source.display());
        }
    }
    Ok(())
}

fn local_contract_source(artifact: &Path) -> PathBuf {
    if artifact
        .parent()
        .is_some_and(|p| p.ends_with(".axiom/contracts"))
    {
        let owner = axiom_lib::project_state::root(artifact);
        for name in ["main.acore", "backend.acore", "axiom.acore"] {
            let source = owner.join(name);
            if source.is_file() {
                return source;
            }
        }
    }
    if matches!(
        artifact.file_name().and_then(|value| value.to_str()),
        Some("axiom.axiom" | "backend.axiom")
    ) {
        let named = artifact.with_extension("acore");
        if named.is_file() {
            return named;
        }
        artifact.with_file_name("axiom.acore")
    } else {
        artifact.with_extension("acore")
    }
}

fn newer_than(source: &Path, artifact: &Path) -> Result<bool> {
    let source_time = fs::metadata(source)?
        .modified()
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let artifact_time = fs::metadata(artifact)?
        .modified()
        .unwrap_or(SystemTime::UNIX_EPOCH);
    Ok(source_time > artifact_time)
}

async fn build_local_contract(source: &Path, artifact: &Path) -> Result<()> {
    let source = fs::canonicalize(source)?;
    if let Some(parent) = artifact.parent() {
        fs::create_dir_all(parent)?;
    }
    let artifact = normalized_destination(artifact)?;
    // Compile directly to the owning artifact and private companion. The legacy
    // builder emitted axiom.axiom/axiom.server.json in the source directory.
    super::backend::build_to(&source, "default", None, None, &artifact).await?;
    Ok(())
}

fn normalized_destination(path: &Path) -> Result<PathBuf> {
    let parent = path
        .parent()
        .context("contract artifact has no containing directory")?;
    let parent = fs::canonicalize(parent)
        .with_context(|| format!("resolve contract artifact directory {}", parent.display()))?;
    Ok(parent.join(
        path.file_name()
            .context("contract artifact has no filename")?,
    ))
}

async fn prepare_extensions(root: &Path, source: &Path, frozen: bool) -> Result<()> {
    let deps = root.join("AxiomDeps.toml");
    if !deps.is_file() || !manifest_has_extensions(&deps)? {
        return Ok(());
    }
    let workflow = root.join("AxiomExtensions.toml");
    if frozen {
        if !workflow.is_file() {
            bail!(
                "frozen frontend run imports sandbox extensions but {} is missing",
                workflow.display()
            );
        }
        return crate::commands::extensions::handle_verify(workflow).await;
    }
    // Each release below builds its extension, which derives and records
    // omitted `exports` (or refreshes a stale entry) before binding (P4).
    let extensions = resolve_extension_sources_allow_pending_exports(&deps)?;
    if let Some(summary) = fs::read_to_string(&deps)
        .ok()
        .and_then(|text| crate::commands::dependencies::deprecation_summary(&deps, &text))
    {
        eprintln!("{summary}");
    }
    let application = development_application(&deps, source)?;
    for alias in extensions.keys() {
        crate::commands::extensions::handle_source_release(
            deps.clone(),
            alias.clone(),
            PathBuf::from(".axiom/extensions"),
            PathBuf::from("AxiomExtensions.toml"),
            application.name.clone(),
            application.version.clone(),
            false,
            false,
        )
        .await?;
    }
    if !extensions.is_empty() {
        println!(
            "Prepared and verified {} sandbox extension(s).",
            extensions.len()
        );
    }
    Ok(())
}

fn manifest_has_extensions(path: &Path) -> Result<bool> {
    let value: toml::Value = toml::from_str(&fs::read_to_string(path)?)?;
    Ok(value.get("extensions").is_some())
}

fn development_application(deps: &Path, source: &Path) -> Result<DevelopmentApplication> {
    let metadata: DevelopmentManifestMetadata = toml::from_str(&fs::read_to_string(deps)?)?;
    if let Some(application) = metadata.application {
        return Ok(application);
    }
    let text = fs::read_to_string(source)?;
    let module = Regex::new(r"(?m)^\s*module\s+([A-Za-z_][A-Za-z0-9_.]*)\s*$")?
        .captures(&text)
        .and_then(|capture| capture.get(1))
        .map(|value| value.as_str().trim_end_matches(".ui").to_string())
        .unwrap_or_else(|| "local.acore.application".into());
    Ok(DevelopmentApplication {
        name: module,
        version: default_application_version(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary_file(name: &str, source: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("axiom-run-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join(name);
        fs::write(&path, source).unwrap();
        path
    }

    #[test]
    fn classifies_frontend_and_backend_acore_sources() {
        let frontend = temporary_file(
            "main.acore",
            "module example.ui\napp Example { route \"/\" => Home }\npage Home { view { Text(\"Hi\") } }",
        );
        let backend = temporary_file(
            "axiom.acore",
            "project { id = \"example\" version = \"v0.1.0\" }",
        );
        assert_eq!(
            classify_acore_source(&frontend).unwrap(),
            AcoreSourceKind::Frontend
        );
        assert_eq!(
            classify_acore_source(&backend).unwrap(),
            AcoreSourceKind::Backend
        );
    }

    fn infrastructure_project(manifest: &str, entry: &str, source: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("axiom-run-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("AxiomDeps.toml"), manifest).unwrap();
        let path = root.join(entry);
        fs::write(&path, source).unwrap();
        path
    }

    fn assert_refused(path: &Path) {
        let error = format!("{:#}", classify_acore_source(path).unwrap_err());
        assert!(error.starts_with("AIN158: "), "{error}");
        assert!(error.contains("`axiom infra`"), "{error}");
    }

    #[test]
    fn refuses_infrastructure_projects_before_backend_classification() {
        let valid = "format = \"axiom-deps/v2\"\ntype = \"infrastructure\"\ntargets = [\"server\"]\n";
        // Malformed for the strict reader; still refused on the authored type.
        let malformed = "format = \"axiom-deps/v2\"\ntype = \"infrastructure\"\ntargets = [\"web\"]\n";
        for manifest in [valid, malformed] {
            // Infrastructure shape, backend shape and a UI-looking module: none
            // may fall through to the regex fallback.
            for source in [
                "provider aws main {\n  region = \"eu-west-1\"\n}\n",
                "project { id = \"example\" version = \"v0.1.0\" }",
                "module example.ui\napp Example { route \"/\" => Home }\n",
            ] {
                assert_refused(&infrastructure_project(manifest, "main.acore", source));
            }
        }
        // A nested source still finds the infrastructure manifest.
        let nested = infrastructure_project(valid, "main.acore", "");
        let deeper = nested.parent().unwrap().join("modules");
        fs::create_dir_all(&deeper).unwrap();
        fs::write(deeper.join("network.acore"), "").unwrap();
        assert_refused(&deeper.join("network.acore"));
    }

    #[test]
    fn refuses_infrastructure_packages() {
        // axiom-lib's IF1 package fixture, re-encoded canonically.
        let package: axiom_lib::package::AxiomPackageEnvelope = serde_json::from_slice(
            include_bytes!("../../../../axiom-lib/tests/fixtures/infrastructure-kind/shop.infra.axiom"),
        )
        .unwrap();
        let path = temporary_file("shop.axiom", "");
        fs::write(&path, axiom_lib::package::encode_axiom_package(&package).unwrap().bytes).unwrap();
        assert_refused(&path);
    }

    #[test]
    fn backend_manifest_still_classifies_as_backend() {
        let path = infrastructure_project(
            "format = \"axiom-deps/v2\"\ntype = \"backend\"\n",
            "axiom.acore",
            "project { id = \"example\" version = \"v0.1.0\" }",
        );
        assert_eq!(classify_acore_source(&path).unwrap(), AcoreSourceKind::Backend);
    }

    #[test]
    fn derives_standard_local_contract_source() {
        assert_eq!(
            local_contract_source(Path::new("../backend/axiom.axiom")),
            PathBuf::from("../backend/axiom.acore")
        );
        assert_eq!(
            local_contract_source(Path::new("contracts/shop.axiom")),
            PathBuf::from("contracts/shop.acore")
        );
    }

    #[test]
    fn normalizes_contract_destinations_before_self_copy_checks() {
        let root = std::env::temp_dir().join(format!("axiom-run-test-{}", uuid::Uuid::new_v4()));
        let frontend = root.join("frontend");
        let backend = root.join("backend");
        fs::create_dir_all(&frontend).unwrap();
        fs::create_dir_all(&backend).unwrap();
        assert_eq!(
            normalized_destination(&frontend.join("../backend/axiom.axiom")).unwrap(),
            fs::canonicalize(backend).unwrap().join("axiom.axiom")
        );
    }
}
