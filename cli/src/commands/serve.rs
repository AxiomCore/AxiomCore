//! Local real serving and explicitly selected full server simulation.
use super::server_command_contract::{PreparationInput, ServeInput};
use anyhow::{bail, ensure, Context, Result};
use axiom_lib::{backend::ServerPlan, contract::AxiomFile};
use axiom_server::{host::ActionHost, invocation::InvocationCancellation};
use std::{net::SocketAddr, sync::Arc};

pub async fn handle(input: ServeInput) -> Result<()> {
    if input.mock {
        return super::mock::handle_resolved(input.resolve(&std::env::current_dir()?)?).await;
    }
    let resolved = input.resolve(&std::env::current_dir()?)?;
    let cancellation = InvocationCancellation::default();
    let token = cancellation.clone();
    let signal = tokio::spawn(async move {
        axiom_server::development::shutdown_signal().await;
        token.cancel();
    });
    let result = async {
        let listen = SocketAddr::new(resolved.host, resolved.port);
        if resolved.watch {
            let PreparationInput::Source { path, variant } = &resolved.input else {
                bail!("watch requires source input");
            };
            let deployment = resolved.deployment.as_deref().context("watch requires a source-owned server plan and reviewed --deployment (or adjacent deployment.json); external Python/Go services use their own reload tooling")?;
            if let Some(environment)=resolved.environment.as_deref() {
                return super::secret_development::supervise(path,deployment,resolved.bindings.as_deref(),resolved.delivery.as_deref(),listen,resolved.debug,variant.as_deref(),environment,cancellation).await;
            }
            return super::server_development::supervise(path, deployment, resolved.bindings.as_deref(), resolved.delivery.as_deref(), listen, 250, variant.as_deref(), cancellation).await;
        }
        // Source compilation and provider preflight can block; use the existing
        // compiler on a worker thread and write only to an owned temporary dir.
        let prepared = tokio::task::spawn_blocking(move || -> Result<_> {
            let secret_root=match &resolved.input {
                PreparationInput::Source{path,..}=>path.parent(),
                PreparationInput::Artifact{contract,..}=>contract.parent(),
                _=>None,
            }.map(std::path::Path::to_path_buf);
            let mut temporary = None;
            let (contract, plan) = match resolved.input {
                PreparationInput::Source { path, variant } => {
                    let variant = variant.as_deref().unwrap_or("default");
                    let config = axiom_extractor::evaluate_acore_config(path.to_str().context("source path must be UTF-8")?, Some(variant))?;
                    let backend = config.backend.clone();
                    let directory = tempfile::Builder::new().prefix("axiom-serve-").tempdir()?;
                    let artifact = directory.path().join("axiom.axiom");
                    axiom_build::core::build::build_evaluated_config(config, variant, None, &artifact)?;
                    let plan = artifact.with_extension("server.json");
                    if !plan.is_file() {
                        ensure!(resolved.deployment.is_none() && resolved.bindings.is_none() && resolved.delivery.is_none(), "external services cannot consume ActionHost deployment/bindings without a private server plan; configure their application adapter explicitly");
                        ensure!(resolved.environment.is_none(),"AXSECRET_UNSUPPORTED_TARGET: external Python/Go adapters need a qualified protected runtime integration");
                        let backend = backend.context("no executable server plan or declared Python/Go backend; real serving never starts a mock or retrieves cloud mock data. Declare action implementations or use `axiom run <source.acore> --mode mock` explicitly")?;
                        ensure!(resolved.inspect_ownership.is_none(), "--inspect-ownership inspects sandboxed extensions of an Axiom server plan; external Python/Go services have none");
                        return Ok(Prepared::External { source: path, backend, listen, debug: resolved.debug });
                    }
                    temporary = Some(directory);
                    (artifact, plan)
                }
                PreparationInput::Artifact { contract, plan } => (contract, plan.context("real serving requires the exact private plan")?),
                PreparationInput::Cloud => bail!("real serving never retrieves cloud mock data"),
            };
            let deployment = resolved.deployment.context("real action serving requires reviewed --deployment or adjacent deployment.json; run `axiom server deployment` to scaffold and explicitly review providers, credentials and grants")?;
            let secrets=if let Some(environment)=resolved.environment.as_deref() {
                let private_plan:ServerPlan=axiom_server::serve::read_json(&plan,16_777_216)?;
                Some(Arc::new(tokio::runtime::Handle::current().block_on(super::secrets::runtime(secret_root.as_deref().context("runtime profile requires a project root")?,environment,&private_plan))?))
            }else{None};
            let host = load_host_with_resolver(&contract, &plan, &deployment, resolved.bindings.as_deref(), resolved.delivery.as_deref(), secrets.clone())?;
            Ok(Prepared::Host { host, listen, debug: resolved.debug, inspect_ownership: resolved.inspect_ownership, _artifacts: temporary })
        }).await.context("real server preparation task failed")??;
        match prepared {
            Prepared::Host { host, listen, debug, inspect_ownership, _artifacts } => {
                let _artifacts = _artifacts;
                super::ownership_session::session(host, listen, debug, inspect_ownership.as_deref())?.run(cancellation).await?;
            }
            Prepared::External { source, backend, listen, debug } => {
                axiom_server::development::PreparedSession::new(axiom_lib::backend::ServingMode::Real, Box::new(ExternalRunner { source, backend, listen, debug })).run(cancellation).await?;
            }
        }
        Ok(())
    }.await;
    signal.abort();
    result
}

struct ExternalRunner {
    source: std::path::PathBuf,
    backend: axiom_lib::config::BackendConfig,
    listen: SocketAddr,
    debug: bool,
}
impl axiom_server::development::DevelopmentRunner for ExternalRunner {
    fn run(
        self: Box<Self>,
        cancellation: InvocationCancellation,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = axiom_server::Result<()>> + Send>> {
        Box::pin(async move {
            super::run::run_external_service(&self.source, self.backend, self.listen, self.debug, cancellation).await.map_err(|_| axiom_server::BoundaryError { typed_failure: None, validation: None, cleanup: None,
                status: 500, code: "external_service_failed", path: "backend".into(),
                message: "external backend failed; check its entrypoint, installed runtime/dependencies and application startup diagnostic".into(),
            })
        })
    }
}

enum Prepared {
    Host {
        host: Arc<ActionHost>,
        listen: SocketAddr,
        debug: bool,
        inspect_ownership: Option<std::path::PathBuf>,
        _artifacts: Option<tempfile::TempDir>,
    },
    External {
        source: std::path::PathBuf,
        backend: axiom_lib::config::BackendConfig,
        listen: SocketAddr,
        debug: bool,
    },
}

pub(super) fn load_host(
    contract: &std::path::Path,
    plan: &std::path::Path,
    deployment: &std::path::Path,
    bindings: Option<&std::path::Path>,
    delivery: Option<&std::path::Path>,
) -> Result<Arc<ActionHost>> {
    load_host_with_resolver(contract, plan, deployment, bindings, delivery, None)
}

pub(super) fn load_host_with_resolver(
    contract: &std::path::Path,
    plan: &std::path::Path,
    deployment: &std::path::Path,
    bindings: Option<&std::path::Path>,
    delivery: Option<&std::path::Path>,
    secrets: Option<Arc<axiom_server::secret_runtime::RuntimeSecrets>>,
) -> Result<Arc<ActionHost>> {
    load_host_delivery(contract, plan, deployment, bindings, delivery, secrets, false)
}

/// As [`load_host_with_resolver`]; with `delivery_from_env`, `delivery.json`
/// resolves its references from the process environment even when a secret
/// profile serves the bindings. `axiom run` against a sandbox sets those
/// values itself (the `INFRA_` delivery values from state, the delivery
/// credentials the link names), and the generated profile lists only the
/// deployment's references.
pub(super) fn load_host_delivery(
    contract: &std::path::Path,
    plan: &std::path::Path,
    deployment: &std::path::Path,
    bindings: Option<&std::path::Path>,
    delivery: Option<&std::path::Path>,
    secrets: Option<Arc<axiom_server::secret_runtime::RuntimeSecrets>>,
    delivery_from_env: bool,
) -> Result<Arc<ActionHost>> {
    let contract: AxiomFile = axiom_server::serve::read_json(contract, 16_777_216)?;
    let plan: ServerPlan = axiom_server::serve::read_json(plan, 16_777_216)?;
    plan.validate(&contract)?;
    ensure!(plan.actions.values().all(|action| !matches!(action.implementation, axiom_lib::backend::Implementation::Native { .. })), "native actions require a registered trusted Rust application host; generic `axiom serve` cannot resolve arbitrary native symbols. Use that application's runner and `axiom_server::development::real_session`");
    let legacy = |key: &str| std::env::var(key).ok();
    let resolver: &dyn axiom_server::providers::ConfigurationResolver = secrets
        .as_deref()
        .map(|value| value as &dyn axiom_server::providers::ConfigurationResolver)
        .unwrap_or(&legacy);
    let mut registry = axiom_server::serve::registry_from_file_with_resolver(
        &contract, &plan, bindings, resolver,
    )?;
    let delivery_resolver: Arc<dyn axiom_server::providers::ConfigurationResolver + Send + Sync> =
        match &secrets {
            Some(value) if !delivery_from_env => value.clone(),
            _ => Arc::new(|key: &str| std::env::var(key).ok()),
        };
    attach_delivery_with_resolver(&contract, &plan, &mut registry, delivery, delivery_resolver)?;
    let host = Arc::new(ActionHost::configured(
        contract,
        plan,
        axiom_server::serve::read_json(deployment, 16_777_216)?,
        registry,
        resolver,
    )?);
    if let Some(secrets) = secrets {
        host.retain_runtime_secrets(secrets)?;
    }
    Ok(host)
}

/// Explicit private configuration; never discovered from an action input.
pub(super) fn attach_delivery(
    contract: &AxiomFile,
    plan: &ServerPlan,
    registry: &mut axiom_server::host::HostRegistry,
    path: Option<&std::path::Path>,
) -> Result<()> {
    attach_delivery_with_resolver(
        contract,
        plan,
        registry,
        path,
        Arc::new(|key: &str| std::env::var(key).ok()),
    )
}
/// `axiom run` with a delivery v2 `delivery.json` (cloud queues, IF6 CLI6):
/// an in-process delivery worker beside the server, as `axiom server
/// worker` runs one. It ticks the backend's schedules (an in-process
/// scheduler; a cloud scheduler's ticks arrive on the queue) and runs one
/// attempt at a time. `None` for a v1 (Redis) file, which keeps its
/// separate `axiom server worker`. Build it on a blocking thread: cloud
/// cores create blocking HTTP clients.
pub(super) fn delivery_worker_v2(
    contract: &std::path::Path,
    plan: &std::path::Path,
    deployment: &std::path::Path,
    delivery: &std::path::Path,
    secrets: Option<Arc<axiom_server::secret_runtime::RuntimeSecrets>>,
) -> Result<Option<Arc<axiom_server::delivery::DeliveryWorker>>> {
    let bytes = axiom_server::serve::read(delivery, 1_048_576)?;
    let config = axiom_server::delivery::DeliveryDeploymentV2::from_json(std::str::from_utf8(&bytes)?)?;
    if config.format != axiom_server::delivery::DELIVERY_FORMAT_V2 {
        return Ok(None);
    }
    let contract: AxiomFile = axiom_server::serve::read_json(contract, 16_777_216)?;
    let plan: ServerPlan = axiom_server::serve::read_json(plan, 16_777_216)?;
    let deployment: axiom_lib::backend::Deployment = axiom_server::serve::read_json(deployment, 16_777_216)?;
    let legacy = |key: &str| std::env::var(key).ok();
    let resolver: &dyn axiom_server::providers::ConfigurationResolver =
        secrets.as_deref().map(|value| value as &dyn axiom_server::providers::ConfigurationResolver).unwrap_or(&legacy);
    let registry = axiom_server::serve::registry_from_file_with_resolver(&contract, &plan, None, resolver)?;
    // As the server's controller (`load_host_delivery`): delivery
    // references resolve from the process environment `axiom run` set.
    let delivery_resolver: Arc<dyn axiom_server::providers::ConfigurationResolver + Send + Sync> =
        Arc::new(|key: &str| std::env::var(key).ok());
    let controller = axiom_server::delivery::DeliveryController::connect(contract, plan, config, delivery_resolver)?;
    Ok(Some(Arc::new(axiom_server::delivery::DeliveryWorker::new(controller, deployment, registry)?)))
}

/// Run a delivery worker until it drains: tick schedules, run one attempt,
/// wait `poll` when the queue is empty. A provider outage is reported and
/// retried, never fatal. Blocking; run it on a blocking thread.
pub(super) fn run_delivery_worker(worker: &axiom_server::delivery::DeliveryWorker, poll: std::time::Duration) {
    loop {
        if let Err(e) = worker.tick_schedules() {
            if e.code == "draining" {
                break;
            }
            eprintln!("delivery worker: schedules: {}", e.code);
        }
        match worker.run_one() {
            Ok(Some(_)) => {}
            Ok(None) => std::thread::sleep(poll),
            Err(e) if e.code == "draining" => break,
            Err(e) => {
                eprintln!("delivery worker: {}", e.code);
                std::thread::sleep(poll);
            }
        }
    }
}

pub(super) fn attach_delivery_with_resolver(
    contract: &AxiomFile,
    plan: &ServerPlan,
    registry: &mut axiom_server::host::HostRegistry,
    path: Option<&std::path::Path>,
    resolver: Arc<dyn axiom_server::providers::ConfigurationResolver + Send + Sync>,
) -> Result<()> {
    if let Some(path) = path {
        let bytes = axiom_server::serve::read(path, 1_048_576)?;
        let config =
            axiom_server::delivery::DeliveryDeploymentV2::from_json(std::str::from_utf8(&bytes)?)?;
        let controller = axiom_server::delivery::DeliveryController::connect(
            contract.clone(),
            plan.clone(),
            config,
            resolver,
        )?;
        registry.delivery(Arc::new(controller))?;
    }
    Ok(())
}
