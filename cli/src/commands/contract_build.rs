//! One offline entry point for the three application contract compilers.
use anyhow::{bail, Context, Result};
use axiom_ui::{UiCompileOptions, UiDiagnostic, UiIr, UiTarget};
use logos::Logos;
use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    path::{Path, PathBuf},
};

pub const FRONTEND_FORMAT: &str = "axiom-frontend-contract/v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Backend,
    Frontend,
    Database,
    /// IF1: compiled by the offline infrastructure compiler (`axiom infra`),
    /// never built as a backend.
    Infrastructure,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Backend => "backend",
            Self::Frontend => "frontend",
            Self::Database => "database",
            Self::Infrastructure => "infrastructure",
        }
    }
}

pub struct Source {
    pub path: PathBuf,
    pub root: PathBuf,
    pub kind: Kind,
    manifest: Option<axiom_lib::deps_manifest::AxiomDepsManifestV2>,
}

/// The nearest manifest owns the source. Legacy headers are consulted only
/// when that manifest does not declare a type. Strings/comments are never
/// inspected as declarations.
pub fn source(path: &Path) -> Result<Source> {
    if path.extension().is_none_or(|value| value != "acore") {
        bail!("Expected an .acore contract, got {}", path.display());
    }
    let path = path
        .canonicalize()
        .with_context(|| format!("Read Acore source {}", path.display()))?;
    let text = std::fs::read_to_string(&path)?;
    let mut root = path
        .parent()
        .context("source has no parent directory")?
        .to_path_buf();
    let mut manifest = None;
    for directory in path.parent().unwrap().ancestors() {
        let candidate = directory.join("AxiomDeps.toml");
        if candidate.try_exists()? {
            let text = std::fs::read_to_string(&candidate)
                .with_context(|| format!("Read {}", candidate.display()))?;
            // On the authored type, before the strict read, so a malformed
            // infrastructure manifest is refused the same way (IF1 L1).
            if axiom_lib::deps_manifest::contract_type_hint(&text).as_deref()
                == Some(axiom_lib::deps_manifest::INFRASTRUCTURE_CONTRACT_TYPE)
            {
                let root = directory.to_path_buf();
                return Ok(Source {
                    path,
                    root,
                    kind: Kind::Infrastructure,
                    manifest: None,
                });
            }
            // Legacy manifests can contain extractor-owned fields. A typed
            // manifest, however, must pass the entire shared schema.
            if axiom_lib::deps_manifest::authored_contract_type(&text)?.is_some() {
                manifest = Some(axiom_lib::deps_manifest::parse_axiom_deps_v2(&text)?);
            }
            root = directory.to_path_buf();
            break;
        }
    }
    let kind = match manifest.as_ref().and_then(|m| m.contract_type.as_deref()) {
        Some("backend") => Kind::Backend,
        Some("frontend") => Kind::Frontend,
        Some("database") => Kind::Database,
        Some("infrastructure") => Kind::Infrastructure,
        Some(other) => bail!("Project type `{other}` is not an application contract; use `axiom packages` or `axiom extensions` for those artifacts"),
        None => legacy_kind(&text),
    };
    Ok(Source {
        path,
        root,
        kind,
        manifest,
    })
}

fn legacy_kind(text: &str) -> Kind {
    use acore::lexer::Token;
    let tokens: Vec<_> = Token::lexer(text.trim_start_matches('\u{feff}'))
        .filter_map(|t| t.ok())
        .collect();
    if let [Token::Ident(profile), Token::Ident(kind), ..] = tokens.as_slice() {
        if profile == "profile" {
            return match kind.as_str() {
                "database" => Kind::Database,
                "frontend" => Kind::Frontend,
                _ => Kind::Backend,
            };
        }
    }
    let has_module = tokens.iter().any(|token| matches!(token, Token::Module));
    let ui_module = if let [Token::Module, Token::Ident(first), ..] = tokens.as_slice() {
        let mut last = first.as_str();
        let mut index = 2;
        while let Some([Token::Dot, Token::Ident(next)]) = tokens.get(index..index + 2) {
            last = next;
            index += 2;
        }
        last == "ui"
    } else {
        false
    };
    let has_ui = tokens.windows(2).any(|pair| matches!(pair, [Token::Ident(kind), Token::Ident(_)] if matches!(kind.as_str(), "app" | "page" | "component")));
    if ui_module || (has_module && has_ui) {
        Kind::Frontend
    } else {
        Kind::Backend
    }
}

#[derive(Clone, Copy, Default)]
pub struct Options<'a> {
    pub variant: Option<&'a str>,
    pub target: Option<&'a str>,
    pub lock: Option<&'a Path>,
    pub compatibility_baseline: Option<&'a Path>,
    pub frozen_interface: Option<&'a Path>,
    pub release: bool,
}

pub fn validate_options(kind: Kind, options: Options<'_>) -> Result<()> {
    if kind != Kind::Backend
        && (options.variant.is_some()
            || options.compatibility_baseline.is_some()
            || options.frozen_interface.is_some()
            || options.release)
    {
        bail!("--variant, --compatibility-baseline, --frozen-interface and --release are backend-only options; this is a {} contract", kind.name());
    }
    if kind != Kind::Frontend && (options.target.is_some() || options.lock.is_some()) {
        bail!(
            "--target and --lock are frontend-only options; this is a {} contract",
            kind.name()
        );
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FrontendContract {
    pub format: String,
    pub profile: String,
    pub module: String,
    pub targets: Vec<UiIr>,
}

fn target(value: &str) -> Result<UiTarget> {
    match value {
        "web" => Ok(UiTarget::Web),
        "ios" => Ok(UiTarget::Ios),
        "android" => Ok(UiTarget::Android),
        _ => bail!("Frontend target must be web, ios, or android (got `{value}`)"),
    }
}

/// The UI lock a frontend build reads: `--lock`, else the committed lock,
/// else the development lock when only that exists.
fn frontend_lock(source: &Source, options: Options<'_>) -> PathBuf {
    options.lock.map(Path::to_path_buf).unwrap_or_else(|| {
        let committed = axiom_lib::project_state::ui_lock(&source.root);
        let development = source.root.join(".axiom/dev/axiom.ui.lock.json");
        if !committed.is_file() && development.is_file() {
            development
        } else {
            committed
        }
    })
}

fn compile_frontend(
    source: &Source,
    options: Options<'_>,
) -> Result<(FrontendContract, Vec<UiDiagnostic>)> {
    let mut targets = match options.target {
        Some(value) => vec![target(value)?],
        None => {
            let configuration = source.root.join("AcoreUI.json");
            if configuration.try_exists()? {
                let manifest: axiom_ui::project::Manifest =
                    serde_json::from_slice(&std::fs::read(&configuration)?)
                        .context("Read AcoreUI.json")?;
                if manifest.profile != axiom_ui::frontend_program::PROFILE_FORMAT {
                    bail!("Unsupported AcoreUI.json profile: {}", manifest.profile);
                }
                manifest.targets
            } else if let Some(manifest) = &source.manifest {
                manifest
                    .targets
                    .iter()
                    .map(|t| target(t.as_str()))
                    .collect::<Result<Vec<_>>>()?
            } else {
                vec![UiTarget::Web]
            }
        }
    };
    if targets.is_empty() {
        targets.push(UiTarget::Web);
    }
    targets.sort_by_key(|target| target.as_str());
    targets.dedup();
    let lock = frontend_lock(source, options);
    let text = std::fs::read_to_string(&source.path)?;
    let mut irs = Vec::new();
    let mut diagnostics = Vec::new();
    for target in targets {
        let compilation = axiom_ui::compile_ui_source_at_path(
            &text,
            &source.path,
            &UiCompileOptions {
                target,
                lock_path: lock.clone(),
                asset_root: Some(source.root.clone()),
            },
        );
        diagnostics.extend(compilation.diagnostics.clone());
        if !compilation.is_valid() {
            bail!(
                "Frontend check failed ({}): {}",
                target.as_str(),
                serde_json::to_string(&compilation.diagnostics)?
            );
        }
        irs.push(
            compilation
                .ir
                .context("Frontend compiler did not produce an IR")?,
        );
    }
    diagnostics.dedup();
    let module = irs[0].module.clone();
    Ok((
        FrontendContract {
            format: FRONTEND_FORMAT.into(),
            profile: axiom_ui::frontend_program::PROFILE_FORMAT.into(),
            module,
            targets: irs,
        },
        diagnostics,
    ))
}

/// Canonical output is replaced only after all targets have compiled.
pub fn write_artifact(path: &Path, bytes: &[u8]) -> Result<()> {
    validate_output(path)?;
    atomic_write(path, bytes)
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if path.is_symlink() || path.is_dir() {
        bail!("Output must be a regular file: {}", path.display());
    }
    let parent = parent(path);
    std::fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(path)
        .with_context(|| format!("Write artifact {}", path.display()))?;
    Ok(())
}

pub fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub fn validate_output(path: &Path) -> Result<()> {
    if path.extension().is_none_or(|e| e != "axiom") {
        bail!("Contract output must use .axiom: {}", path.display());
    }
    if path.is_symlink() {
        bail!("Contract output cannot be a symlink: {}", path.display());
    }
    if path.is_dir() {
        bail!("Contract output is a directory: {}", path.display());
    }
    Ok(())
}

pub async fn build(file: &Path, output: Option<&Path>, options: Options<'_>) -> Result<PathBuf> {
    let source = source(file)?;
    validate_options(source.kind, options)?;
    if source.kind != Kind::Frontend && super::frontend_wiring::selected().is_some() {
        bail!("--env and --instance are frontend-only options; this is a {} contract", source.kind.name());
    }
    if source.kind == Kind::Infrastructure {
        // `<name>.axiom` and `<name>.plan.json` (IF1 DC10), or `--out` and its plan beside it.
        return super::infra::build_source(&source.path, output);
    }
    if let Some(baseline) = options.frozen_interface {
        verify_frozen_interface(file, options.variant, baseline)?;
    }
    axiom_lib::project_state::import_legacy(&source.path)?;
    let output = output.map(Path::to_path_buf).unwrap_or_else(|| {
        source
            .root
            .join(".axiom/contracts")
            .join(format!("{}.axiom", source.kind.name()))
    });
    validate_output(&output)?;
    match source.kind {
        Kind::Backend => {
            super::backend::build_to(
                file,
                options.variant.unwrap_or("default"),
                None,
                options.compatibility_baseline,
                &output,
            )
            .await?;
        }
        Kind::Database => {
            super::database::build_artifact(file, Some(&output))?;
        }
        Kind::Frontend => {
            // --env: the same check `axiom ui build --env` makes, before
            // anything is compiled (the contract carries no base URL).
            super::frontend_wiring::check_selected_environment(&frontend_lock(&source, options))?;
            let (contract, diagnostics) = compile_frontend(&source, options)?;
            for diagnostic in diagnostics {
                eprintln!("{}: {}", diagnostic.code, diagnostic.message);
            }
            write_artifact(&output, &serde_jcs::to_vec(&contract)?)?;
        }
        Kind::Infrastructure => unreachable!("infrastructure returns above"),
    }
    println!(
        "Built {} contract: {}",
        source.kind.name(),
        output.display()
    );
    Ok(output)
}

pub fn check(file: &Path, options: Options<'_>, json: bool) -> Result<()> {
    let mut kind = None;
    let mut infrastructure_diagnostics = None;
    let result = (|| -> Result<serde_json::Value> {
        let source = source(file)?;
        kind = Some(source.kind);
        validate_options(source.kind, options)?;
        match source.kind {
            Kind::Backend => {
                if let Some(baseline) = options.frozen_interface {
                    verify_frozen_interface(file, options.variant, baseline)?;
                } else {
                    super::backend::validate(file, options.variant)?;
                }
                Ok(serde_json::json!([]))
            }
            Kind::Database => {
                super::database::source(file)?;
                Ok(serde_json::json!([]))
            }
            Kind::Frontend => Ok(serde_json::to_value(compile_frontend(&source, options)?.1)?),
            Kind::Infrastructure => {
                let (diagnostics, failure) = super::infra::check_source(&source.path)?;
                infrastructure_diagnostics = Some(diagnostics.clone());
                match failure {
                    Some(report) => bail!("{report}"),
                    None => Ok(diagnostics),
                }
            }
        }
    })();
    let diagnostics = match (&result, infrastructure_diagnostics) {
        (Ok(diagnostics), _) => diagnostics.clone(),
        // The compiler's structured `AIN` diagnostics, not the rendered text.
        (Err(_), Some(diagnostics)) => diagnostics,
        (Err(error), None) => serde_json::json!([format!("{error:#}")]),
    };
    if json {
        println!(
            "{}",
            serde_json::json!({"format":"axiom-contract-check/v1","valid":result.is_ok(),"file":file,"profile":kind,"variant":(kind == Some(Kind::Backend)).then_some(options.variant.unwrap_or("default")),"diagnostics":diagnostics})
        );
    } else if result.is_ok() {
        println!(
            "Valid {} contract: {}",
            kind.unwrap().name(),
            file.display()
        );
        if let Some(warnings) = diagnostics.as_array() {
            for diagnostic in warnings {
                eprintln!("{diagnostic}");
            }
        }
    }
    result.map(|_| ())
}

/// Return true for the new frontend envelope or an existing database schema.
pub fn inspect(path: &Path) -> Result<bool> {
    let bytes = std::fs::read(path)?;
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
        if value.get("format").and_then(|v| v.as_str()) == Some(FRONTEND_FORMAT) {
            let contract: FrontendContract = serde_json::from_value(value)?;
            if contract.profile != axiom_ui::frontend_program::PROFILE_FORMAT
                || contract.targets.is_empty()
                || contract.targets.iter().any(|ir| {
                    ![axiom_ui::UI_IR_FORMAT, axiom_ui::LEGACY_UI_IR_FORMAT]
                        .contains(&ir.format.as_str())
                        || ir.module != contract.module
                })
            {
                bail!("Unsupported or inconsistent frontend contract snapshot");
            }
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &serde_json::json!({"format":contract.format,"profile":contract.profile,"module":contract.module,"targets":contract.targets.iter().map(|ir| ir.target).collect::<Vec<_>>(),"pages":contract.targets[0].pages.len(),"components":contract.targets[0].components.len(),"artifact":path})
                )?
            );
            return Ok(true);
        }
    }
    if matches!(axiom_lib::package::decode_axiom_package(&bytes), Ok(axiom_lib::package::DecodedAxiomPackage::Package(package)) if matches!(package.contents, axiom_lib::package::PackageContents::DatabaseSchema(_)))
    {
        super::database::inspect(path)?;
        return Ok(true);
    }
    Ok(false)
}

pub fn validate_release(path: &Path) -> Result<()> {
    axiom_lib::unpackager::unpack_axiom_bytes(&std::fs::read(path)?).context(
        "Cloud release requires a compiled backend contract; frontend snapshots use application packaging and database schemas use database release tooling"
    )?;
    Ok(())
}

/// Compare the public interface against the caller-selected approved artifact.
/// This is read-only and never treats a generated local baseline as approval.
fn verify_frozen_interface(file: &Path, variant: Option<&str>, baseline: &Path) -> Result<()> {
    let approved: axiom_lib::contract::AxiomFile =
        serde_json::from_slice(&std::fs::read(baseline)?)
            .context("Read approved interface artifact")?;
    let config = axiom_extractor::evaluate_acore_config(
        file.to_str().context("Source path must be UTF-8")?,
        variant,
    )?;
    let staging = tempfile::tempdir()?;
    let candidate_path = staging.path().join("candidate.axiom");
    axiom_build::core::build::build_evaluated_config(
        config,
        variant.unwrap_or("default"),
        None,
        &candidate_path,
    )?;
    let candidate: axiom_lib::contract::AxiomFile =
        serde_json::from_slice(&std::fs::read(candidate_path)?)?;
    let projection = |contract: &axiom_lib::contract::AxiomFile| -> Result<serde_json::Value> {
        let json = serde_json::to_value(contract)?;
        Ok(serde_json::json!({
            "projectId":json["project"]["project_id"], "variant":json["project"]["variant"],
            "codec":json["project"]["codec"], "reader":json["header"],
            "ir":json["ir"], "endpoints":json["endpoints"], "policies":json["policies"],
            "domain":json["domain_manifest"], "language":json["language"],
            "failures":json["failure_contracts"], "ui":json["ui_contract_metadata"]
        }))
    };
    anyhow::ensure!(projection(&candidate)? == projection(&approved)?, "AXINTERFACE001: public interface differs from the approved artifact; review the semantic diff and explicitly update the approved baseline");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(manifest: &str, source: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("axiom-contract-build-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("AxiomDeps.toml"), manifest).unwrap();
        std::fs::write(root.join("main.acore"), source).unwrap();
        root.join("main.acore")
    }

    fn refused(result: Result<impl Sized>) {
        let error = format!("{:#}", result.err().expect("invalid infrastructure must fail"));
        assert!(error.contains("(AIN"), "infrastructure diagnostics, not a backend error: {error}");
    }

    #[test]
    fn infrastructure_projects_go_to_the_infrastructure_compiler_never_the_backend() {
        let valid = "format = \"axiom-deps/v2\"\ntype = \"infrastructure\"\ntargets = [\"server\"]\n";
        // Malformed for the strict reader; still classified on the authored type.
        let malformed = "format = \"axiom-deps/v2\"\ntype = \"infrastructure\"\ntargets = [\"web\"]\n";
        for manifest in [valid, malformed] {
            for text in [
                "provider aws main {\n  region = \"eu-west-1\"\n}\n",
                "project { id = \"example\" version = \"v0.1.0\" }",
                "profile backend 1\nmodule shop",
            ] {
                let file = project(manifest, text);
                let source = source(&file).unwrap();
                assert_eq!(source.kind, Kind::Infrastructure);
                assert_eq!(source.kind.name(), "infrastructure");
                validate_options(source.kind, Options::default()).unwrap();
                refused(check(&file, Options::default(), true));
                let out = file.with_file_name("out.axiom");
                let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                refused(runtime.block_on(build(&file, Some(&out), Options::default())));
                assert!(!out.exists(), "nothing is written on failure");
                assert!(!file.with_file_name("out.plan.json").exists());
            }
        }
    }

    #[test]
    fn typed_application_manifests_keep_their_kind() {
        let file = project(
            "format = \"axiom-deps/v2\"\ntype = \"backend\"\n",
            "project { id = \"example\" version = \"v0.1.0\" }",
        );
        assert_eq!(source(&file).unwrap().kind, Kind::Backend);
    }
    #[test]
    fn routing_ignores_strings_and_comments() {
        assert_eq!(legacy_kind("// module demo.ui\n// page Fake {}\nproject { description = \"\"\"module demo.ui\npage Fake {}\"\"\" }"), Kind::Backend);
        assert_eq!(
            legacy_kind("module helpers.ui\npure fn trim(value: String): String = value.trim()"),
            Kind::Frontend
        );
        assert_eq!(
            legacy_kind("// heading\nprofile database 1\nmodule storage"),
            Kind::Database
        );
        assert_eq!(
            legacy_kind("module demo.ui\npage Home { view { Text(\"Hi\") } }"),
            Kind::Frontend
        );
    }
}
