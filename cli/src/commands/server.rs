//! Server-plan inspection and real managed/sandbox execution. Never starts mocks.
use anyhow::{Context, Result};
use axiom_lib::{backend::authentication::OAuthClients, backend::*, contract::AxiomFile};
use clap::{Subcommand, ValueEnum};
use std::{fs, io::Write, path::PathBuf};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Language {
    Python,
    Go,
}

#[derive(Clone, Debug, Default, clap::Args)]
pub struct SecretProfileArgs {
    #[arg(long)]
    pub environment: Option<String>,
    /// Project directory containing the reference-only AxiomSecrets.toml.
    #[arg(long, requires = "environment")]
    pub secret_root: Option<PathBuf>,
}
impl SecretProfileArgs {
    /// The selected environment as a sealable container profile (no values are read).
    pub(super) fn sealed(
        &self,
        contract: &std::path::Path,
    ) -> Result<Option<axiom_server::release::SealedProfile>> {
        let Some(environment) = &self.environment else {
            return Ok(None);
        };
        let root = self.secret_root.as_deref().unwrap_or_else(|| {
            contract
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."))
        });
        let bindings = axiom_server::secret_runtime::RuntimeSecrets::inspect(root, environment)?;
        Ok(Some(axiom_server::release::SealedProfile::new(environment, bindings)?))
    }
    pub(super) fn resolve(
        &self,
        contract: &std::path::Path,
        plan: &axiom_lib::backend::ServerPlan,
    ) -> Result<Option<std::sync::Arc<axiom_server::secret_runtime::RuntimeSecrets>>> {
        let Some(environment) = &self.environment else {
            return Ok(None);
        };
        let root = self.secret_root.as_deref().unwrap_or_else(|| {
            contract
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."))
        });
        // Some server commands are synchronous adapters. Isolate native login
        // HTTP from any caller's Tokio executor instead of nesting block_on.
        let source = std::thread::scope(|scope| {
            scope
                .spawn(|| -> Result<_> {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    runtime.block_on(super::secrets::runtime(root, environment, plan))
                })
                .join()
                .map_err(|_| anyhow::anyhow!("AXSECRET_UNAVAILABLE: runtime preparation failed"))?
        })?;
        Ok(Some(std::sync::Arc::new(source)))
    }
}

#[derive(Debug, Subcommand)]
pub enum ServerAction {
    /// Validate providers, credentials, handlers and cleanup before opening a listener
    Validate {
        #[command(flatten)]
        secrets: SecretProfileArgs,
        contract: PathBuf,
        plan: PathBuf,
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        bindings: Option<PathBuf>,
        #[arg(long)]
        delivery: Option<PathBuf>,
        #[arg(long, default_value = "native-server")]
        target: String,
    },
    /// List supported profiles; uncertified targets fail closed
    Targets,
    /// Create a reproducible, hash-bound conventional-server release directory
    Package {
        /// Container targets: seal this AxiomSecrets.toml environment (value-free; Cloud
        /// sources only) into the release, so run-bundle resolves it through the workload.
        #[command(flatten)]
        secrets: SecretProfileArgs,
        contract: PathBuf,
        plan: PathBuf,
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        bindings: Option<PathBuf>,
        #[arg(long, default_value = "native-server")]
        target: String,
        /// Reviewed workspace source root used to build a Worker runtime, or a container
        /// runtime from source instead of the published builder image
        #[arg(long)]
        runtime_source: Option<PathBuf>,
        /// Container targets without --runtime-source: the digest-pinned builder image
        /// (`<registry>/<repository>@sha256:<digest>`, for a mirror). Default: the image
        /// this CLI release pins for the target
        #[arg(long, conflicts_with = "runtime_source")]
        builder_image: Option<String>,
        /// Container targets: build on the `axiom-server-host` base image (`auto`: the one the
        /// runtime image manifest pins; or `<registry>/<repository>@sha256:<digest>`). The
        /// context then has no Rust build stage and no source. With no published base, `auto`
        /// falls back to the full compile, which needs --runtime-source and builds much longer
        #[arg(long, value_name = "REF", conflicts_with_all = ["builder_image", "output_input"])]
        base: Option<String>,
        /// New container context or release directory
        #[arg(short, long, required_unless_present = "output_input", conflicts_with = "output_input")]
        output: Option<PathBuf>,
        /// Container targets: write only the data-only input directory (no Dockerfile, no
        /// source), for an upload or a CI build
        #[arg(long, conflicts_with_all = ["runtime_source", "builder_image"])]
        output_input: Option<PathBuf>,
    },
    /// Verify all release files, platform, contracts and capability requirements
    VerifyBundle { directory: PathBuf },
    /// Run a verified release using its exact packaged executable and configuration
    RunBundle {
        #[command(flatten)]
        secrets: SecretProfileArgs,
        directory: PathBuf,
        #[arg(long, default_value = "127.0.0.1:8080")]
        listen: std::net::SocketAddr,
    },
    /// Compare immutable releases for public compatibility and review private behavior
    RollbackCheck { current: PathBuf, previous: PathBuf },
    /// Build and reload local source within the reviewed provider/grant boundary
    Dev {
        source: PathBuf,
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        bindings: Option<PathBuf>,
        #[arg(long)]
        delivery: Option<PathBuf>,
        #[arg(long, default_value = "127.0.0.1:8080")]
        listen: std::net::SocketAddr,
        #[arg(long, default_value = "250")]
        poll_ms: u64,
    },
    /// Execute durable jobs, consumers, schedules and signed webhook attempts
    Worker {
        #[command(flatten)]
        secrets: SecretProfileArgs,
        contract: PathBuf,
        plan: PathBuf,
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        delivery: PathBuf,
        #[arg(long)]
        bindings: Option<PathBuf>,
        #[arg(long)]
        once: bool,
        #[arg(long, default_value = "100")]
        poll_ms: u64,
    },
    /// Submit a typed job or publish to explicitly granted event bindings
    Enqueue {
        #[command(flatten)]
        secrets: SecretProfileArgs,
        contract: PathBuf,
        plan: PathBuf,
        #[arg(long)]
        delivery: PathBuf,
        #[arg(long)]
        request: PathBuf,
    },
    /// Inspect redacted provider state, attempts, failures and recovery history
    DeliveryInspect {
        #[command(flatten)]
        secrets: SecretProfileArgs,
        contract: PathBuf,
        plan: PathBuf,
        #[arg(long)]
        delivery: PathBuf,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        dead: bool,
        #[arg(long, default_value = "32")]
        limit: usize,
    },
    /// Cancel pending work or signal a leased attempt
    DeliveryCancel {
        #[command(flatten)]
        secrets: SecretProfileArgs,
        contract: PathBuf,
        plan: PathBuf,
        #[arg(long)]
        delivery: PathBuf,
        #[arg(long)]
        id: String,
    },
    /// Explicitly redrive a dead letter; external effects can repeat
    DeliveryRedrive {
        #[command(flatten)]
        secrets: SecretProfileArgs,
        contract: PathBuf,
        plan: PathBuf,
        #[arg(long)]
        delivery: PathBuf,
        #[arg(long)]
        id: String,
    },
    /// Scaffold private delivery references with empty operation grants
    DeliveryDeployment {
        contract: PathBuf,
        plan: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Execute managed/sandbox actions as an HTTP service; never starts mocks
    Run {
        #[command(flatten)]
        secrets: SecretProfileArgs,
        contract: PathBuf,
        plan: PathBuf,
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        bindings: Option<PathBuf>,
        /// Reviewed durable controller; producer input cannot select its grants.
        #[arg(long)]
        delivery: Option<PathBuf>,
        /// Export bounded payload-free native observations after owned shutdown.
        /// The destination must be new; the report is written privately.
        #[arg(long)]
        observations: Option<PathBuf>,
        #[arg(long, default_value = "127.0.0.1:8080")]
        listen: std::net::SocketAddr,
    },
    /// Invoke an authored action directly through its mandatory guards
    Invoke {
        #[command(flatten)]
        secrets: SecretProfileArgs,
        contract: PathBuf,
        plan: PathBuf,
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        bindings: Option<PathBuf>,
        /// Reviewed durable controller; producer input cannot select its grants.
        #[arg(long)]
        delivery: Option<PathBuf>,
        #[arg(long)]
        request: PathBuf,
    },
    /// Run the private JSON-lines enforcement bridge owned by a native adapter
    Boundary {
        contract: PathBuf,
        plan: PathBuf,
        #[arg(long)]
        deployment: Option<PathBuf>,
    },
    /// Scaffold native action bindings from a compiled contract; review status/body mappings
    Plan {
        contract: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Scaffold private provider references; review providers and explicit grants.
    /// Authentication scaffolds `axiomAuth` with the environment's Axiom issuer
    /// (`https://auth.axiomcore.dev/<project-id>/<environment-id>`); `--static-key` keeps
    /// a static-key JWT provider instead
    ///
    /// For a backend that imports an infrastructure package, the deployment is
    /// generated by the link step instead and written under the infrastructure
    /// project's .axiom/infrastructure/<env>/<workload>/ (no --output).
    Deployment {
        contract: PathBuf,
        plan: PathBuf,
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Backend that imports infrastructure: the infrastructure environment to
        /// link (default: the single emulated one)
        #[arg(long = "environment", value_name = "NAME")]
        infra_environment: Option<String>,
        /// Backend that imports infrastructure: where it runs
        #[arg(long, value_enum, default_value_t = super::infra_link::LinkTarget::Development)]
        target: super::infra_link::LinkTarget,
        /// Backend that imports infrastructure: print one JSON object
        #[arg(long)]
        json: bool,
        /// The Axiom project ID (lowercase UUID) of the `axiomAuth` issuer
        #[arg(long, value_name = "UUID", requires = "environment_id")]
        project_id: Option<String>,
        /// The Axiom environment ID (lowercase UUID) of the `axiomAuth` issuer
        #[arg(long, value_name = "UUID", requires = "project_id")]
        environment_id: Option<String>,
        /// Keep a static-key JWT provider (RS256, public key in `AXIOM_JWT_PUBLIC_KEY`); without
        /// a signed issuer it scaffolds the placeholder issuer `https://issuer.example`, to review
        #[arg(long, conflicts_with_all = ["project_id", "environment_id"])]
        static_key: bool,
        /// `axiomAuth` only: whether tokens issued to OAuth applications (`client_id`) are
        /// accepted (auth-advanced/v1 7.4); `deny` refuses them
        #[arg(long, value_enum, default_value = "deny", conflicts_with = "static_key")]
        oauth_clients: OAuthClientsFlag,
    },
    /// Validate exact contract identity and inspect action guards/effect evidence
    Inspect {
        contract: PathBuf,
        plan: PathBuf,
        #[arg(long)]
        deployment: Option<PathBuf>,
        #[arg(long)]
        bindings: Option<PathBuf>,
        #[arg(long, default_value = "native-server")]
        target: String,
    },
    /// Compare private behavior without changing the public JSON-Atom diff
    Diff {
        before_contract: PathBuf,
        before_plan: PathBuf,
        after_contract: PathBuf,
        after_plan: PathBuf,
    },
    /// Generate OpenAPI 3.1 from the effective contract and server mappings
    Openapi {
        contract: PathBuf,
        plan: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Generate Python or Go handler input/output types
    Types {
        contract: PathBuf,
        plan: PathBuf,
        #[arg(long, value_enum)]
        language: Language,
        #[arg(short, long)]
        output: PathBuf,
    },
}

/// Await long-lived execution on the CLI runtime without a blocking bridge.
pub async fn handle_async(action: &ServerAction) -> Result<()> {
    match action {
        ServerAction::Run {
            contract,
            plan,
            deployment,
            bindings,
            delivery,
            observations,
            listen,
            secrets,
        } => {
            let secrets = secrets.clone();
            let (contract, plan, deployment, bindings, delivery) = (
                contract.clone(),
                plan.clone(),
                deployment.clone(),
                bindings.clone(),
                delivery.clone(),
            );
            let cancellation = axiom_server::invocation::InvocationCancellation::default();
            let observation_output = observations
                .as_deref()
                .map(prepare_observation_output)
                .transpose()?;
            let token = cancellation.clone();
            let signal = tokio::spawn(async move {
                axiom_server::development::shutdown_signal().await;
                token.cancel();
            });
            let result = async {
                let host = tokio::task::spawn_blocking(move || {
                    let private_plan: ServerPlan = read(&plan)?;
                    let source = secrets.resolve(&contract, &private_plan)?;
                    super::serve::load_host_with_resolver(
                        &contract,
                        &plan,
                        &deployment,
                        bindings.as_deref(),
                        delivery.as_deref(),
                        source,
                    )
                })
                .await??;
                let observed = host.clone();
                let result = axiom_server::development::real_session(host, *listen, false)
                    .run(cancellation)
                    .await;
                if let Some((mut file, destination)) = observation_output {
                    let bytes = serde_json::to_vec_pretty(&observed.observations())?;
                    anyhow::ensure!(
                        bytes.len() <= 25 * 1024 * 1024,
                        "observation report exceeds its bound"
                    );
                    file.write_all(&bytes)?;
                    file.write_all(b"\n")?;
                    file.as_file().sync_all()?;
                    file.persist_noclobber(&destination)
                        .with_context(|| format!("save observations {}", destination.display()))?;
                }
                result.map_err(Into::into)
            }
            .await;
            signal.abort();
            result
        }
        ServerAction::RunBundle {
            directory,
            listen,
            secrets,
        } => {
            let directory = directory.clone();
            let secrets = secrets.clone();
            let cancellation = axiom_server::invocation::InvocationCancellation::default();
            let token = cancellation.clone();
            let signal = tokio::spawn(async move {
                axiom_server::development::shutdown_signal().await;
                token.cancel();
            });
            let result = async {
                let host = tokio::task::spawn_blocking(move || {
                    super::server_workflow::prepare_bundle(&directory, &secrets)
                })
                .await??;
                axiom_server::development::real_session(host, *listen, false)
                    .run(cancellation)
                    .await?;
                Ok(())
            }
            .await;
            signal.abort();
            result
        }
        ServerAction::Dev {
            source,
            deployment,
            bindings,
            delivery,
            listen,
            poll_ms,
        } => {
            super::server_development::run(
                source,
                deployment,
                bindings.as_deref(),
                delivery.as_deref(),
                *listen,
                *poll_ms,
            )
            .await
        }
        _ => handle(action),
    }
}

fn prepare_observation_output(
    path: &std::path::Path,
) -> Result<(tempfile::NamedTempFile, PathBuf)> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
        Ok(_) => anyhow::bail!("observation destination already exists; choose a new report path"),
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let file = tempfile::NamedTempFile::new_in(parent)
        .context("prepare private observation output before host activation")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok((file, path.into()))
}

fn read<T: serde::de::DeserializeOwned>(path: &std::path::Path) -> Result<T> {
    axiom_server::serve::read_json(path, 16_777_216)
        .with_context(|| format!("decode {}", path.display()))
}

fn write(path: &PathBuf, bytes: &[u8]) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| {
            format!(
                "create {}; choose a new output path to preserve an existing reviewed file",
                path.display()
            )
        })?;
    file.write_all(bytes)?;
    file.sync_all()?;
    println!("Created {}", path.display());
    Ok(())
}
/// `delivery.json` v1 or v2 (chosen by its `format`; v1 decodes as v2 with a
/// Redis queue and the in-process scheduler).
fn read_delivery(path: &PathBuf) -> Result<axiom_server::delivery::DeliveryDeploymentV2> {
    anyhow::ensure!(
        fs::metadata(path)?.len() <= 1_048_576,
        "delivery manifest exceeds 1 MiB"
    );
    Ok(axiom_server::delivery::DeliveryDeploymentV2::from_json(
        &fs::read_to_string(path)?,
    )?)
}

pub fn handle(action: &ServerAction) -> Result<()> {
    if super::server_workflow::handle(action)? {
        return Ok(());
    }
    match action {
        ServerAction::Worker {
            contract,
            plan,
            delivery,
            secrets,
            ..
        }
        | ServerAction::Enqueue {
            contract,
            plan,
            delivery,
            secrets,
            ..
        }
        | ServerAction::DeliveryInspect {
            contract,
            plan,
            delivery,
            secrets,
            ..
        }
        | ServerAction::DeliveryCancel {
            contract,
            plan,
            delivery,
            secrets,
            ..
        }
        | ServerAction::DeliveryRedrive {
            contract,
            plan,
            delivery,
            secrets,
            ..
        } => {
            let plan: ServerPlan = read(plan)?;
            let source = secrets.resolve(contract, &plan)?;
            let resolver: std::sync::Arc<
                dyn axiom_server::providers::ConfigurationResolver + Send + Sync,
            > = match source {
                Some(source) => source,
                None => std::sync::Arc::new(|key: &str| std::env::var(key).ok()),
            };
            let contract: AxiomFile = read(contract)?;
            let controller = axiom_server::delivery::DeliveryController::connect(
                contract.clone(),
                plan.clone(),
                read_delivery(delivery)?,
                resolver.clone(),
            )?;
            match action {
                ServerAction::Worker {
                    deployment,
                    bindings,
                    once,
                    poll_ms,
                    ..
                } => {
                    anyhow::ensure!((10..=60_000).contains(poll_ms), "poll-ms must be 10..60000");
                    let registry = axiom_server::serve::registry_from_file(
                        &contract,
                        &plan,
                        bindings.as_deref(),
                    )?;
                    let worker = std::sync::Arc::new(axiom_server::delivery::DeliveryWorker::new(
                        controller,
                        read(deployment)?,
                        registry,
                    )?);
                    if *once {
                        return tokio::task::block_in_place(|| {
                            worker.tick_schedules()?;
                            println!("{}", serde_json::to_string(&worker.run_one()?)?);
                            worker.shutdown(std::time::Duration::from_secs(1))?;
                            Ok(())
                        });
                    }
                    return tokio::task::block_in_place(|| {
                        tokio::runtime::Handle::current().block_on(async {
                        let task_worker=worker.clone();let interval=*poll_ms;
                        let mut task=tokio::task::spawn_blocking(move ||->Result<()> {loop {if let Err(e)=task_worker.tick_schedules() {match delivery_retry_line(e.code) {Some(line)=>{eprintln!("{line}");std::thread::sleep(std::time::Duration::from_millis(interval));continue;},None=>return Err(e.into())}}match task_worker.run_one() {Ok(Some(record))=>println!("{}",serde_json::to_string(&record)?),Ok(None)=>std::thread::sleep(std::time::Duration::from_millis(interval)),Err(e) if e.code=="draining"=>break,Err(e)=>match delivery_retry_line(e.code) {Some(line)=>{eprintln!("{line}");std::thread::sleep(std::time::Duration::from_millis(interval));},None=>return Err(e.into())}}}Ok(())});
                        #[cfg(unix)] let signal=async {let mut term=tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;tokio::select! {_=tokio::signal::ctrl_c()=>{},_=term.recv()=>{}}Ok::<(),std::io::Error>(())};
                        #[cfg(not(unix))] let signal=tokio::signal::ctrl_c();
                        tokio::select! {result=&mut task=>result??,_=signal=>{worker.begin_drain();task.await??;}}
                        worker.shutdown(std::time::Duration::from_secs(1))?;Ok(())
                    })
                    });
                }
                ServerAction::Enqueue { request, .. } => {
                    anyhow::ensure!(
                        std::fs::metadata(request)?.len() <= 70_000,
                        "delivery submission exceeds bounds"
                    );
                    let request = axiom_server::delivery::Submission::from_json(
                        &std::fs::read_to_string(request)?,
                    )?;
                    println!("{}", serde_json::to_string(&controller.submit(&request)?)?);
                }
                ServerAction::DeliveryInspect {
                    id, dead, limit, ..
                } => {
                    let value = if let Some(id) = id {
                        serde_json::to_value(controller.queue().inspect(id)?)?
                    } else {
                        serde_json::to_value(controller.queue().list(*dead, *limit)?)?
                    };
                    println!("{}", serde_json::to_string_pretty(&value)?);
                }
                ServerAction::DeliveryCancel { id, .. } => controller.cancel(id)?,
                ServerAction::DeliveryRedrive { id, .. } => controller.redrive(id)?,
                _ => unreachable!(),
            }
            return Ok(());
        }
        ServerAction::DeliveryDeployment {
            contract,
            plan,
            output,
        } => {
            let contract: AxiomFile = read(contract)?;
            let plan: ServerPlan = read(plan)?;
            plan.validate(&contract)?;
            let credentials = plan
                .delivery
                .jobs
                .keys()
                .map(|n| format!("job:{n}"))
                .chain(
                    plan.delivery
                        .consumers
                        .keys()
                        .map(|n| format!("consumer:{n}")),
                )
                .map(|n| {
                    let env = format!(
                        "AXIOM_DELIVERY_{}_TOKEN",
                        n.replace(':', "_").to_uppercase()
                    );
                    (
                        n,
                        axiom_server::delivery::DeliveryIdentity {
                            identity: axiom_server::invocation::InvocationIdentity::Service,
                            headers: std::collections::BTreeMap::from([(
                                "authorization".into(),
                                env,
                            )]),
                        },
                    )
                })
                .collect();
            let destinations = plan
                .delivery
                .webhooks
                .keys()
                .map(|n| {
                    (
                        n.clone(),
                        axiom_server::delivery::WebhookDestination {
                            url_env: format!("AXIOM_WEBHOOK_{}_URL", n.to_uppercase()),
                            signing_key_env: format!("AXIOM_WEBHOOK_{}_KEY", n.to_uppercase()),
                        },
                    )
                })
                .collect();
            let config = axiom_server::delivery::DeliveryDeployment {
                format: "axiom-delivery-deployment/v1".into(),
                plan_sha256: plan.sha256()?,
                redis_url_env: "AXIOM_DELIVERY_REDIS_URL".into(),
                namespace: "delivery".into(),
                lease_ms: 30_000,
                retention_ms: 86_400_000,
                grants: Default::default(),
                credentials,
                destinations,
                allow_loopback_http: false,
            };
            return write(output, &serde_json::to_vec_pretty(&config)?);
        }
        _ => {}
    }
    if let ServerAction::Run {
        contract,
        plan,
        deployment,
        bindings,
        delivery,
        secrets,
        ..
    }
    | ServerAction::Invoke {
        contract,
        plan,
        deployment,
        bindings,
        delivery,
        secrets,
        ..
    } = action
    {
        let private_plan: ServerPlan = read(plan)?;
        let source = secrets.resolve(contract, &private_plan)?;
        let host = super::serve::load_host_with_resolver(
            contract,
            plan,
            deployment,
            bindings.as_deref(),
            delivery.as_deref(),
            source,
        )?;
        if matches!(action, ServerAction::Run { .. }) {
            anyhow::bail!("HTTP execution requires async command routing");
        }
        let ServerAction::Invoke { request, .. } = action else {
            unreachable!()
        };
        anyhow::ensure!(
            std::fs::metadata(request)?.len() <= 1_114_112,
            "invocation request exceeds bounds"
        );
        let request = axiom_server::invocation::InvocationRequest::from_json(
            &std::fs::read_to_string(request)?,
        )?;
        let result = host.invoke(&request)?;
        host.shutdown(std::time::Duration::from_secs(1))?;
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(());
    }
    if let ServerAction::Diff {
        before_contract,
        before_plan,
        after_contract,
        after_plan,
    } = action
    {
        let diff = diff_plans(
            &read(before_contract)?,
            &read(before_plan)?,
            &read(after_contract)?,
            &read(after_plan)?,
        )?;
        println!("{}", serde_json::to_string_pretty(&diff)?);
        return Ok(());
    }
    if let ServerAction::Boundary {
        contract,
        plan,
        deployment,
    } = action
    {
        return axiom_server::protocol::run_with_deployment(contract, plan, deployment.as_deref())
            .map_err(anyhow::Error::from_boxed);
    }
    if let ServerAction::Plan { contract, output } = action {
        let contract: AxiomFile = read(contract)?;
        return write(output, &ServerPlan::native(&contract)?.canonical_bytes()?);
    }
    if let ServerAction::Deployment { contract, plan, output, infra_environment, target, json, .. } = action {
        if let Some(import) = super::infra_link::server_import(contract)? {
            if let Some(output) = output {
                anyhow::bail!(
                    "this backend imports infrastructure, so its deployment is generated by the link step under {}/.axiom/infrastructure/; drop --output {}",
                    import.infra_root.display(),
                    output.display()
                );
            }
            return super::infra_link::server_deployment(
                import,
                &super::infra_link::ServerDeployment {
                    contract,
                    plan,
                    environment: infra_environment.as_deref(),
                    target: *target,
                    json: *json,
                },
            );
        }
        if output.is_none() {
            // `--output` became optional for the link path; the hand-written
            // path keeps clap's refusal, text and exit status unchanged (B9).
            eprint!("error: the following required arguments were not provided:\n  --output <OUTPUT>\n\nUsage: axiom server deployment --output <OUTPUT> <CONTRACT> <PLAN>\n\nFor more information, try '--help'.\n");
            std::process::exit(2);
        }
    }
    let (contract, plan) = match action {
        ServerAction::Inspect { contract, plan, .. }
        | ServerAction::Deployment { contract, plan, .. }
        | ServerAction::Openapi { contract, plan, .. }
        | ServerAction::Types { contract, plan, .. } => (contract, plan),
        _ => {
            unreachable!()
        }
    };
    let contract: AxiomFile = read(contract)?;
    let plan: ServerPlan = read(plan)?;
    plan.validate(&contract)?;
    if matches!(action, ServerAction::Deployment { .. }) {
        refuse_infrastructure_import(&plan)?;
    }
    match action {
        ServerAction::Deployment { output, project_id, environment_id, static_key, oauth_clients, .. } => {
            let bindings = plan
                .resources
                .iter()
                .map(|(name, resource)| {
                    Ok((
                        name.clone(),
                        ProviderBinding {
                            configuration_sha256: resource
                                .configuration
                                .as_ref()
                                .map(|n| plan.configurations[n].digest())
                                .transpose()?,
                            secrets: resource
                                .secrets
                                .iter()
                                .map(|n| (n.clone(), format!("secret:{n}")))
                                .collect(),
                            provider: if resource.transaction_profile.as_deref() == Some(axiom_lib::database::runtime::HOSTED_LIBSQL_PROFILE) {
                                // Hosted libSQL: endpoint, credential and head come from the
                                // managed credential's lease (runtime-data/v1).
                                "libsql".into()
                            } else if resource.transaction_profile.is_some() {
                                "postgres".into()
                            } else if let Some(provider) = plan.integrations.provider(name) {
                                provider.into()
                            } else if resource.interface_schema_sha256.is_some() {
                                "reviewRequired".into()
                            } else {
                                "jsonSnapshot".into()
                            },
                            interface_sha256: resource.interface_hash()?,
                            configuration: if let Some(schema) = resource
                                .configuration
                                .as_ref()
                                .map(|n| &plan.configurations[n])
                            {
                                schema
                                    .fields
                                    .iter()
                                    .filter(|(_, f)| !f.optional && f.default.is_none())
                                    .map(|(key, _)| {
                                        (
                                            key.clone(),
                                            format!(
                                                "env:AXIOM_{}_{}",
                                                name.to_ascii_uppercase(),
                                                key.to_ascii_uppercase()
                                            ),
                                        )
                                    })
                                    .collect()
                            } else if plan.integrations.provider(name) == Some("memoryCache")
                                || resource.transaction_profile.as_deref() == Some(axiom_lib::database::runtime::HOSTED_LIBSQL_PROFILE)
                            {
                                Default::default()
                            } else if plan.integrations.provider(name) == Some("httpClient") {
                                [
                                    "origin",
                                    "credential",
                                    "allowLoopback",
                                    "idempotencySupported",
                                ]
                                .into_iter()
                                .filter(|key| *key != "credential" || resource.secrets.is_empty())
                                .map(|key| {
                                    (
                                        key.into(),
                                        format!(
                                            "AXIOM_HTTP_{}_{}",
                                            name.to_ascii_uppercase(),
                                            key.to_ascii_uppercase()
                                        ),
                                    )
                                })
                                .collect()
                            } else {
                                std::collections::BTreeMap::from([(
                                    (if resource.transaction_profile.is_some() {
                                        "binding"
                                    } else if plan.integrations.provider(name)
                                        == Some("localUpload")
                                    {
                                        "root"
                                    } else {
                                        "path"
                                    })
                                    .into(),
                                    format!(
                                        "AXIOM_RESOURCE_{}_FILE",
                                        name.chars()
                                            .map(|c| if c.is_ascii_alphanumeric() {
                                                c.to_ascii_uppercase()
                                            } else {
                                                '_'
                                            })
                                            .collect::<String>()
                                    ),
                                )])
                            },
                        },
                    ))
                })
                .collect::<std::result::Result<std::collections::BTreeMap<_, _>, PlanError>>()?;
            let shared = plan
                .required_capabilities
                .contains(&Capability::DistributedRateLimit)
                || plan
                    .required_capabilities
                    .contains(&Capability::DurableIdempotency);
            let coordination = if shared {
                Some(CoordinationProvider::Redis {
                    url_env: "AXIOM_REDIS_URL".into(),
                    namespace: "backend".into(),
                })
            } else if plan
                .actions
                .values()
                .any(|a| a.admission != AdmissionPolicy::default())
            {
                Some(CoordinationProvider::Memory)
            } else {
                None
            };
            let security = SecurityRequirements::compile(&contract)?;
            let deployment = Deployment {
                format: DEPLOYMENT_FORMAT.into(),
                plan_sha256: plan.sha256()?,
                capabilities: plan.required_capabilities.clone(),
                bindings,
                grants: Default::default(),
                coordination,
                authentication: deployment_authentication(
                    security.authentication.values().next().map(|p| (p.issuer.as_str(), p.audience.as_str())),
                    !plan.guards.is_empty() || contract.ir.endpoints.values().any(|e| e.auth.is_some()),
                    project_id.as_deref().zip(environment_id.as_deref()),
                    *static_key,
                    (*oauth_clients).into(),
                )?,
                egress_hosts: Vec::new(),
            };
            security.validate_provider(deployment.authentication.as_ref())?;
            if let Some(authentication) = &deployment.authentication {
                authentication.validate()?;
                authentication.validate_plan(&plan)?;
            }
            write(output.as_ref().expect("checked above"), &serde_json::to_vec_pretty(&deployment)?)
        }
        ServerAction::Inspect {
            deployment,
            bindings,
            target,
            ..
        } => {
            println!(
                "{}",
                serde_json::to_string_pretty(&super::server_workflow::inspection(
                    &contract,
                    &plan,
                    deployment.as_deref(),
                    bindings.as_deref(),
                    target
                )?)?
            );
            Ok(())
        }
        ServerAction::Openapi { output, .. } => write(
            output,
            &serde_json::to_vec_pretty(&axiom_server::openapi::generate(&contract, &plan)?)?,
        ),
        ServerAction::Types {
            language, output, ..
        } => write(
            output,
            axiom_server::interfaces::generate(
                &contract,
                &plan,
                match language {
                    Language::Python => axiom_server::interfaces::Language::Python,
                    Language::Go => axiom_server::interfaces::Language::Go,
                },
            )?
            .as_bytes(),
        ),
        _ => unreachable!(),
    }
}

/// The deployment's authentication provider (`auth-core/v1`, "CLI scaffolding").
/// `signed`: the contract's signed issuer and audience, which the provider must equal;
/// `needed`: guards or authenticated endpoints without a signed profile; `ids`: the
/// project and environment of the `axiomAuth` issuer; `static_key`: keep a static-key JWT
/// provider. An Axiom issuer scaffolds `axiomAuth` (no key reference); any other signed
/// issuer, or `--static-key`, a static-key RS256 provider.
fn deployment_authentication(signed: Option<(&str, &str)>, needed: bool, ids: Option<(&str, &str)>, static_key: bool, oauth_clients: OAuthClients) -> Result<Option<AuthenticationProvider>> {
    use axiom_lib::backend::authentication::axiom_auth_issuer;
    let static_jwt = |issuer: &str, audience: &str| AuthenticationProvider::Jwt { issuer: issuer.into(), audience: audience.into(), algorithm: JwtAlgorithm::RS256, key_env: "AXIOM_JWT_PUBLIC_KEY".into() };
    let uuid = |s: &str| s.len() == 36 && s.bytes().enumerate().all(|(i, b)| if [8, 13, 18, 23].contains(&i) { b == b'-' } else { b.is_ascii_digit() || (b'a'..=b'f').contains(&b) });
    let environment_issuer = match ids {
        Some((project, environment)) => {
            if !uuid(project) || !uuid(environment) {
                anyhow::bail!("--project-id and --environment-id are lowercase UUIDs");
            }
            Some(format!("{}/{project}/{environment}", axiom_lib::backend::authentication::AXIOM_AUTH_ORIGIN))
        }
        None => None,
    };
    if let Some((issuer, audience)) = signed {
        if axiom_auth_issuer(issuer, false).is_some() {
            if static_key {
                anyhow::bail!("the contract signs the Axiom issuer {issuer}, which only axiomAuth verifies; omit --static-key");
            }
            if environment_issuer.as_deref().is_some_and(|e| e != issuer) {
                anyhow::bail!("the contract signs the Axiom issuer {issuer}; --project-id and --environment-id name another environment");
            }
            return Ok(Some(AuthenticationProvider::AxiomAuth { issuer: issuer.into(), audience: audience.into(), oauth_clients }));
        }
        if !oauth_clients.is_deny() {
            anyhow::bail!("--oauth-clients allow applies to the axiomAuth provider only; the contract signs the issuer {issuer}");
        }
        if environment_issuer.is_some() {
            anyhow::bail!("the contract signs the issuer {issuer}, not an Axiom issuer; rebuild the contract for axiomAuth or omit --project-id and --environment-id");
        }
        return Ok(Some(static_jwt(issuer, audience)));
    }
    if !needed {
        return Ok(None);
    }
    if static_key {
        // No signed issuer to copy: a placeholder the operator must replace before deploying.
        eprintln!("review deployment.authentication: replace the placeholder issuer https://issuer.example and audience server with your token issuer's, and set AXIOM_JWT_PUBLIC_KEY");
        return Ok(Some(static_jwt("https://issuer.example", "server")));
    }
    let issuer = environment_issuer.ok_or_else(|| anyhow::anyhow!("authentication needs an issuer: pass --project-id and --environment-id for the environment's axiomAuth issuer, or --static-key for a static-key JWT provider"))?;
    Ok(Some(AuthenticationProvider::AxiomAuth { audience: format!("{issuer}/api"), issuer, oauth_clients }))
}

/// `--oauth-clients` (auth-advanced/v1 7.4): the deployment's `axiomAuth` `oauthClients`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum OAuthClientsFlag {
    Deny,
    Allow,
}
impl From<OAuthClientsFlag> for OAuthClients {
    fn from(flag: OAuthClientsFlag) -> Self {
        match flag {
            OAuthClientsFlag::Deny => OAuthClients::Deny,
            OAuthClientsFlag::Allow => OAuthClients::Allow,
        }
    }
}

/// The hand-written deployment path cannot bind a resource that imports
/// infrastructure (`from:`) or serves a standard interface: only the link
/// step can, and no placeholder binding is ever written (IF2 DC2-7). This
/// path is taken when the contract does not sit in a backend project that
/// imports an infrastructure package (for example, a copied contract).
fn refuse_infrastructure_import(plan: &ServerPlan) -> anyhow::Result<()> {
    let imported: Vec<&str> = plan
        .resources
        .iter()
        .filter(|(_, r)| r.from.is_some() || r.interface.is_some())
        .map(|(name, _)| name.as_str())
        .collect();
    if imported.is_empty() {
        return Ok(());
    }
    anyhow::bail!(
        "AIN301: this backend imports infrastructure ({}), so only the link step can generate its deployment; run `axiom server deployment` on the contract inside its backend project, or `axiom infra link` in the infrastructure project",
        imported.join(", ")
    )
}

/// What the long-running delivery worker prints for an error it retries after
/// the poll interval, or `None` when the error ends the worker. Retried: a
/// provider outage, a lost lease, and a provider permission denial
/// (`forbidden`): IAM grants take a while to propagate after a deploy and
/// operators fix grants without a restart, so a stopped worker would silently
/// halt delivery. The line names only the error class, never a credential.
fn delivery_retry_line(code: &str) -> Option<String> {
    match code {
        "forbidden" => Some(format!("warning: delivery provider: {code} (the workload identity lacks a permission; retrying)")),
        "delivery_unavailable" | "delivery_lease_lost" => Some(format!("delivery provider: {code}")),
        _ => None,
    }
}

#[cfg(test)]
mod deployment_authentication_tests {
    use super::*;
    const P: &str = "5d1f0c2e-8a7b-4c6d-9e0f-1a2b3c4d5e6f";
    const E: &str = "6e2a1d3f-9b8c-4d7e-8f1a-2b3c4d5e6f70";
    const D: OAuthClients = OAuthClients::Deny;
    #[test]
    fn scaffolds_axiom_auth_with_the_environment_issuer() {
        let issuer = format!("https://auth.axiomcore.dev/{P}/{E}");
        assert_eq!(deployment_authentication(None, true, Some((P, E)), false, D).unwrap(), Some(AuthenticationProvider::AxiomAuth { issuer: issuer.clone(), audience: format!("{issuer}/api"), oauth_clients: D }));
        // The signed Axiom issuer wins; another environment is refused.
        assert_eq!(deployment_authentication(Some((&issuer, "app")), true, None, false, D).unwrap(), Some(AuthenticationProvider::AxiomAuth { issuer: issuer.clone(), audience: "app".into(), oauth_clients: D }));
        assert!(deployment_authentication(Some((&issuer, "app")), true, Some((E, P)), false, D).is_err());
        // An Axiom issuer is never verified with a static key.
        assert!(deployment_authentication(Some((&issuer, "app")), true, None, true, D).is_err());
        // No issuer to scaffold without IDs, unless a static key is asked for.
        assert!(deployment_authentication(None, true, None, false, D).is_err());
        assert!(matches!(deployment_authentication(None, true, None, true, D).unwrap(), Some(AuthenticationProvider::Jwt { algorithm: JwtAlgorithm::RS256, .. })));
        // A signed external issuer keeps its static-key provider.
        assert!(matches!(deployment_authentication(Some(("https://login.example", "api")), true, None, false, D).unwrap(), Some(AuthenticationProvider::Jwt { .. })));
        assert!(deployment_authentication(Some(("https://login.example", "api")), true, Some((P, E)), false, D).is_err());
        // IDs are lowercase UUIDs; nothing is scaffolded when nothing authenticates.
        assert!(deployment_authentication(None, true, Some((&P.to_uppercase(), E)), false, D).is_err());
        assert_eq!(deployment_authentication(None, false, Some((P, E)), false, D).unwrap(), None);
        // `--oauth-clients allow` sets the axiomAuth setting and is refused for a static-key provider.
        let allow = OAuthClients::Allow;
        assert_eq!(deployment_authentication(None, true, Some((P, E)), false, allow).unwrap(), Some(AuthenticationProvider::AxiomAuth { issuer: issuer.clone(), audience: format!("{issuer}/api"), oauth_clients: allow }));
        assert!(deployment_authentication(Some(("https://login.example", "api")), true, None, false, allow).is_err());
    }
}

#[cfg(test)]
mod delivery_worker_retry_tests {
    use super::delivery_retry_line;

    #[test]
    fn worker_retries_on_forbidden_with_a_warning() {
        let line = delivery_retry_line("forbidden").expect("forbidden is retried, not fatal");
        assert!(line.starts_with("warning: delivery provider: forbidden"), "{line}");
        // Outages and lost leases keep their retry and their line.
        assert_eq!(delivery_retry_line("delivery_unavailable").as_deref(), Some("delivery provider: delivery_unavailable"));
        assert_eq!(delivery_retry_line("delivery_lease_lost").as_deref(), Some("delivery provider: delivery_lease_lost"));
        // Anything else still ends the worker.
        assert_eq!(delivery_retry_line("invalid_delivery_configuration"), None);
        assert_eq!(delivery_retry_line("internal_error"), None);
    }
}
