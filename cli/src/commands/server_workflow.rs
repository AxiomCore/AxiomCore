//! CLI routing for shared release verification and packaging.
use super::server::ServerAction;
use anyhow::Result;
use axiom_lib::{backend::*, contract::AxiomFile};
use serde_json::json;
use std::{path::Path, sync::Arc, time::Duration};

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(axiom_server::serve::read_json(path, 16_777_216)?)
}
fn artifacts(
    contract: &Path,
    plan: &Path,
    deployment: &Path,
    bindings: Option<&Path>,
) -> Result<(AxiomFile, ServerPlan, Deployment, Option<ActionBindings>)> {
    Ok((
        read(contract)?,
        read(plan)?,
        read(deployment)?,
        bindings.map(read).transpose()?,
    ))
}
pub(super) fn selected_target(id: &str) -> Result<TargetProfile> {
    axiom_server::release::selected_target(id, env!("CARGO_PKG_VERSION"))
}
pub(super) fn prepare_bundle(
    directory: &Path,
    secrets: &super::server::SecretProfileArgs,
) -> Result<Arc<axiom_server::host::ActionHost>> {
    axiom_server::release::prepare_bundle_with_secrets(
        directory,
        env!("CARGO_PKG_VERSION"),
        |plan| secrets.resolve(&directory.join("contract.axiom"), plan),
    )
}
pub(super) fn inspection(
    contract: &AxiomFile,
    plan: &ServerPlan,
    deployment: Option<&Path>,
    bindings: Option<&Path>,
    target: &str,
) -> Result<serde_json::Value> {
    let d: Option<Deployment> = deployment.map(read).transpose()?;
    let b: Option<ActionBindings> = bindings.map(read).transpose()?;
    let mut view = plan.inspection(contract)?;
    view["targetAssessment"] = serde_json::to_value(assess_target(
        contract,
        plan,
        d.as_ref(),
        b.as_ref(),
        &selected_target(target)?,
        None,
    )?)?;
    Ok(view)
}
pub fn handle(action: &ServerAction) -> Result<bool> {
    match action {
        ServerAction::Validate {
            contract,
            plan,
            deployment,
            bindings,
            delivery,
            target,
            secrets,
        } => {
            anyhow::ensure!(secrets.environment.is_none() || target=="native-server", "AXSECRET_UNSUPPORTED_TARGET: this runtime profile requires the qualified native target");
            let (c, p, d, b) = artifacts(contract, plan, deployment, bindings.as_deref())?;
            let mut selected = selected_target(target)?;
            if delivery.is_some() {
                anyhow::ensure!(target=="native-server","an explicit delivery controller requires the native local host; other targets need a qualified delivery packaging adapter");
                selected.capabilities.insert(Capability::Jobs);
            }
            let mut assessment = assess_target(&c, &p, Some(&d), b.as_ref(), &selected, None)?;
            if secrets.environment.is_some() {
                axiom_server::release::require_protected_profile(&mut assessment)?;
            }
            assessment.require_compatible()?;
            if target == "cloudflare-workers-local" {
                let plan_sha256 = p.sha256()?;
                axiom_server::worker_package::preflight(c, p, d)?;
                println!(
                    "{}",
                    json!({"validated":true,"targetAssessment":assessment,"listenerOpened":false,"cleanup":"request-local; no remote dispatch","planSha256":plan_sha256})
                );
                return Ok(true);
            }
            let source = secrets.resolve(contract, &p)?;
            let plan_sha256 = p.sha256()?;
            let ready = super::serve::load_host_with_resolver(
                contract,
                plan,
                deployment,
                bindings.as_deref(),
                delivery.as_deref(),
                source,
            )?;
            ready.shutdown(Duration::from_secs(5))?;
            println!(
                "{}",
                json!({"validated":true,"targetAssessment":assessment,"listenerOpened":false,"cleanup":"passed","planSha256":plan_sha256})
            );
        }
        ServerAction::Targets => println!(
            "{}",
            serde_json::to_string(&target_catalog(
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS,
                std::env::consts::ARCH
            ))?
        ),
        ServerAction::Package {
            secrets,
            contract,
            plan,
            deployment,
            bindings,
            target,
            runtime_source,
            builder_image,
            base,
            output,
            output_input,
        } => {
            // A GCP function is the container image under the function contract (IF12
            // DC12-12): assessed against its function profile, packaged as the image target.
            let function = if super::function_package::is_gcp(target) {
                Some(super::function_package::gcp_assessment(contract, plan, deployment, bindings.as_deref(), target)?)
            } else {
                None
            };
            let target = if function.is_some() { super::function_package::GCP_IMAGE_TARGET } else { target.as_str() };
            let container = matches!(target, "container-amd64" | "container-arm64");
            anyhow::ensure!(container || secrets.environment.is_none(), "AXSECRET_UNSUPPORTED_TARGET: --environment seals a secrets profile into container releases only");
            anyhow::ensure!(container || (builder_image.is_none() && output_input.is_none() && base.is_none()), "AXPACKAGE_CONTAINER_ONLY: --builder-image, --base and --output-input apply to container targets only");
            let out = || output.as_deref().ok_or_else(|| anyhow::anyhow!("--output is required"));
            if super::function_package::is_aws(target) {
                // IF12 DC12-11: a zip with `bootstrap` and `bundle/`, never an image.
                anyhow::ensure!(runtime_source.is_none(), "--runtime-source applies only to container and Worker targets");
                println!("{}", super::function_package::package_aws(contract, plan, deployment, bindings.as_deref(), target, out()?)?);
            } else if container {
                let sealed = secrets.sealed(contract)?;
                if let Some(base) = base {
                    // IF9 DC9-17: the base from the runtime image manifest, or fallback A.
                    match super::server_builder::select_base(target, base)? {
                        super::server_builder::BaseSelection::Published { image, pinned_by } => {
                            anyhow::ensure!(runtime_source.is_none(), "AXPACKAGE_BASE_SOURCE: a published base needs no --runtime-source");
                            let metadata = axiom_server::container::package_prebuilt_context(contract, plan, deployment, bindings.as_deref(), target, &image, out()?, sealed.as_ref())?;
                            println!("{}", json!({"containerContext":out()?,"metadata":metadata,"base":{"image":image.reference(),"pinnedBy":pinned_by},"buildPath":"publishedBase","preflight":"artifacts-only","configuration":"validated before readiness"}));
                        }
                        super::server_builder::BaseSelection::FullCompile { warning } => {
                            let source = runtime_source.as_deref().ok_or_else(|| anyhow::anyhow!("AXPACKAGE_BASE_UNPUBLISHED: {warning}; pass --runtime-source DIR to package the full-compile context"))?;
                            eprintln!("warning: {warning}");
                            axiom_server::container::package_context_with_secrets(contract, plan, deployment, bindings.as_deref(), target, source, out()?, sealed.as_ref())?;
                            println!("{}", json!({"containerContext":out()?,"buildPath":"fullCompile","warning":warning,"preflight":"artifacts-only"}));
                        }
                    }
                } else if let Some(directory) = output_input {
                    let metadata = axiom_server::container::package_input_only(contract, plan, deployment, bindings.as_deref(), target, directory, sealed.as_ref())?;
                    println!("{}", json!({"containerInput":directory,"metadata":metadata,"preflight":"artifacts-only","function":function}));
                } else if let Some(source) = runtime_source {
                    axiom_server::container::package_context_with_secrets(contract, plan, deployment, bindings.as_deref(), target, source, out()?, sealed.as_ref())?;
                } else {
                    let builder = super::server_builder::select(target, builder_image.as_deref())?;
                    let metadata = axiom_server::container::package_prebuilt_context(contract, plan, deployment, bindings.as_deref(), target, &builder.image, out()?, sealed.as_ref())?;
                    println!("{}", json!({"containerContext":out()?,"metadata":metadata,"builder":{"image":builder.image.reference(),"pinnedBy":builder.pinned_by,"cosignPublicKey":builder.public_key},"preflight":"artifacts-only","configuration":"validated before readiness","function":function}));
                }
            } else if target.starts_with("cloudflare-workers") {
                axiom_server::worker_package::package(contract,plan,deployment,bindings.as_deref(),target,runtime_source.as_deref().ok_or_else(|| anyhow::anyhow!("Worker packaging requires --runtime-source pointing to the reviewed workspace root"))?,out()?)?;
            } else {
                anyhow::ensure!(
                    runtime_source.is_none(),
                    "--runtime-source applies only to container and Worker targets"
                );
                axiom_server::release::package(
                    contract,
                    plan,
                    deployment,
                    bindings.as_deref(),
                    target,
                    out()?,
                    env!("CARGO_PKG_VERSION"),
                )?;
            }
        }
        ServerAction::VerifyBundle { directory } => println!(
            "{}",
            if directory.join("worker-release.json").exists() {
                axiom_server::worker_package::verify_bundle(directory)?
            } else {
                axiom_server::release::verify_bundle(directory, env!("CARGO_PKG_VERSION"))?
            }
        ),
        ServerAction::RollbackCheck { current, previous } => println!(
            "{}",
            axiom_server::release::rollback_check(current, previous, env!("CARGO_PKG_VERSION"))?
        ),
        ServerAction::RunBundle { .. } | ServerAction::Dev { .. } => {
            anyhow::bail!("execution requires async command routing")
        }
        _ => return Ok(false),
    }
    Ok(true)
}
