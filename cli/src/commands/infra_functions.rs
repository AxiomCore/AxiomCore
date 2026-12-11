//! Function workloads in the CLI's engine commands (IF12 design contract
//! DC12-11, DC12-14, DC12-17, DC12-18; unit CLIFN).
//!
//! **Where a function runs.** An emulated environment realises a
//! `runtime: function` workload in one of two ways:
//!
//! * *Substituted* (the user sandbox, DC12-17): the AWS emulator runs no
//!   Lambda and the CLI's GCP driver runs no Cloud Run functions, so the
//!   engine plans no function row. `axiom run` serves the backend as a local
//!   process, its consumers poll (`consumerMode` `pull`), and the fidelity
//!   report lists the workload as `substituted` with the DC12-17 note.
//! * *On the emulator's Lambda* (tests only, DC12-18): when the sandbox's AWS
//!   emulator runs Lambda (Floci's process executor, which only a test or
//!   debug build of the CLI turns on: [`LAMBDA_EXECUTOR_ENV`]), the engine
//!   plans the function rows (EFN-CORE), the CLI packages each AWS function
//!   (`axiom server package --target function-aws-*`, with the bootstrap this
//!   CLI pins or `AXIOM_FUNCTION_BOOTSTRAP` in a test build) and uploads the
//!   zip to `bucket.$artifacts` by content, right before the workload's
//!   reconcile (the bucket exists by then: the function row references it).
//!   Lambda takes the code from S3 (`S3Bucket`/`S3Key`), which has no 50 MB
//!   request cap, so a zip of any size up to Lambda's limits deploys.
//!
//! GCP functions are assessed and packaged as the container input
//! (`function_package::gcp_assessment`); without Docker there is no image,
//! so their rows are never realised here.
use super::infra_engine::{Fail, Project};
use super::infra_link::FunctionLink;
use infra_engine::Target;
use infra_model::driver::{
    Attributes, Ctx, DeleteRemoval, Deleted, Desired, Driver, DriverError, DriverResult, ErrorCategory, Identity, ListPage, ListScope, Observed,
    Probe, Properties, Reconciled,
};
use infra_model::enums::{ProviderKind, ResourceKind};
use infra_model::value::TypedValue;
use infra_sandbox::engine::ProviderKind as SbProvider;
use infra_sandbox::fidelity::{ProbeOutcome, ResourceInput};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Fut<'a, T> = Pin<Box<dyn Future<Output = DriverResult<T>> + Send + 'a>>;

/// Test and debug builds: start the sandbox's AWS emulator with Lambda's
/// process executor (`process`), so function rows run on the emulator
/// (DC12-18). A release CLI refuses it; the user sandbox never runs Lambda.
pub const LAMBDA_EXECUTOR_ENV: &str = "AXIOM_INFRA_TEST_LAMBDA_EXECUTOR";
/// With [`LAMBDA_EXECUTOR_ENV`]: folders Floci may hot-reload function code
/// from (`:`-separated). Floci drops zip file modes, so emulator runs swap in
/// the extracted package by hot reload (lead ruling L12-PKG-1).
pub const LAMBDA_HOT_RELOAD_ENV: &str = "AXIOM_INFRA_TEST_LAMBDA_HOT_RELOAD";
/// Where packaged function zips are kept, by content (`<sha256>.zip`).
pub const PACKAGE_DIR: &str = ".axiom/infrastructure/.functions";

/// The test-only Lambda executor settings for a sandbox start, from the
/// environment. `None` unless [`LAMBDA_EXECUTOR_ENV`] is `process`.
pub(super) fn test_lambda_executor() -> std::result::Result<Option<Vec<String>>, Fail> {
    test_lambda_executor_from(std::env::var(LAMBDA_EXECUTOR_ENV).ok(), std::env::var(LAMBDA_HOT_RELOAD_ENV).ok(), cfg!(debug_assertions))
}

fn test_lambda_executor_from(executor: Option<String>, hot: Option<String>, debug_build: bool) -> std::result::Result<Option<Vec<String>>, Fail> {
    let Some(value) = executor.filter(|v| !v.is_empty()) else { return Ok(None) };
    if !debug_build {
        return Err(Fail::new(
            "AXINFRA_SANDBOX_CONFIG",
            format!("{LAMBDA_EXECUTOR_ENV} is honoured only by test and debug builds of the CLI; the sandbox runs functions as local processes"),
        ));
    }
    if value != "process" {
        return Err(Fail::new("AXINFRA_SANDBOX_CONFIG", format!("{LAMBDA_EXECUTOR_ENV} must be `process`")));
    }
    let paths = hot.unwrap_or_default().split(':').filter(|p| !p.is_empty()).map(str::to_owned).collect::<Vec<_>>();
    if let Some(p) = paths.iter().find(|p| !Path::new(p).is_absolute()) {
        return Err(Fail::new("AXINFRA_SANDBOX_CONFIG", format!("{LAMBDA_HOT_RELOAD_ENV}: `{p}` is not an absolute path")));
    }
    Ok(Some(paths))
}

/// Whether the AWS emulator at `endpoint` (loopback) runs Lambda: Floci's
/// health lists `lambda` as `running` only when the service is enabled
/// (`available` otherwise). Any failure is `false`.
pub(super) async fn lambda_served(endpoint: &str) -> bool {
    let url = format!("{}/_floci/health", endpoint.trim_end_matches('/'));
    let Ok(client) = reqwest::Client::builder().timeout(Duration::from_secs(5)).no_proxy().build() else { return false };
    let Ok(response) = client.get(url).send().await else { return false };
    let Ok(body) = response.json::<serde_json::Value>().await else { return false };
    body.pointer("/services/lambda").and_then(|v| v.as_str()) == Some("running")
}

/// Packages this process made, by sha256 (the engine's upload key).
static PACKAGES: Mutex<BTreeMap<String, PathBuf>> = Mutex::new(BTreeMap::new());

fn packaged(sha256: &str) -> Option<PathBuf> {
    PACKAGES.lock().ok().and_then(|m| m.get(sha256).cloned())
}

/// `axiom server package --target function-aws-*` for one function link,
/// kept at `<project>/.axiom/infrastructure/.functions/<sha256>.zip`.
/// Returns the sha256. The zip is reproducible, so planning and applying
/// the same inputs give the same digest.
pub(super) fn package(p: &Project, link: &FunctionLink) -> std::result::Result<String, Fail> {
    let inputs = link.inputs.as_ref().ok_or_else(|| Fail::new("AXINFRA_CLI", format!("{}: no staged release inputs to package", link.workload)))?;
    let dir = p.root().join(PACKAGE_DIR);
    let io = |e: std::io::Error| Fail::new("AXINFRA_CLI", format!("{}: {e}", dir.display()));
    {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&dir).map_err(io)?;
    }
    let staging = tempfile::Builder::new().prefix(".package-").tempdir_in(&dir).map_err(io)?;
    let out = staging.path().join("function.zip");
    let summary = super::function_package::package_aws(&inputs.contract, &inputs.plan, &inputs.deployment, None, link.target, &out).map_err(|e| {
        let text = format!("{e:#}");
        match text.split_once(": ") {
            Some((code, rest)) if code.starts_with("AXPACKAGE_") => Fail::new(code, format!("{}: {rest}", link.workload)),
            _ => Fail::new("AXPACKAGE_FUNCTION", format!("{}: {text}", link.workload)),
        }
    })?;
    let sha = summary["sha256"].as_str().unwrap_or_default().to_owned();
    let kept = dir.join(format!("{sha}.zip"));
    if !kept.is_file() {
        std::fs::rename(&out, &kept).map_err(io)?;
    }
    if let Ok(mut m) = PACKAGES.lock() {
        m.insert(sha.clone(), kept);
    }
    Ok(sha)
}

/// `link` retargeted to this host's architecture (AWS): an emulated function
/// runs as a host process (Floci's process executor), and plans carry no
/// `Aws.Workload(architecture:)` yet.
pub(super) fn for_host(link: &FunctionLink) -> FunctionLink {
    let host = if std::env::consts::ARCH == "aarch64" { "function-aws-arm64" } else { "function-aws-amd64" };
    let target = if link.target.starts_with("function-aws-") { host } else { link.target };
    FunctionLink { workload: link.workload.clone(), provider: link.provider, target, timeout_ms: link.timeout_ms, inputs: link.inputs.clone(), delivery_backoff: link.delivery_backoff.clone() }
}

/// The Lambda architecture of a function target (`arm64`, `x86_64`).
pub(super) fn lambda_architecture(target: &str) -> &'static str {
    if target.ends_with("-arm64") { "arm64" } else { "x86_64" }
}

/// Function rows realised by `target`'s binding of the workload's provider.
pub(super) fn realised(target: &Target, plan: &infra_model::plan::Plan, workload: &str) -> bool {
    let Some(w) = plan.workloads.iter().find(|w| w.id == workload) else { return false };
    let Some((provider, _)) = infra_engine::derived::workload_log_provider(plan, w) else { return false };
    target.providers.get(provider).is_some_and(|b| b.driver.serves_functions())
}

/// Fidelity inputs for the function workloads the sandbox substitutes
/// (DC12-17): a local process under the function contract on either cloud.
/// The probe is not run (the process is `axiom run`'s, not the engine's).
pub(super) fn substituted(target: &Target, plan: &infra_model::plan::Plan) -> Vec<ResourceInput> {
    let mut out = Vec::new();
    for w in plan.workloads.iter().filter(|w| w.runtime == infra_model::enums::WorkloadRuntime::Function) {
        let Some((_, kind)) = infra_engine::derived::workload_log_provider(plan, w) else { continue };
        let provider = match kind {
            ProviderKind::Aws => SbProvider::Aws,
            ProviderKind::Gcp => SbProvider::Gcp,
            _ => continue,
        };
        if realised(target, plan, &w.id) {
            continue;
        }
        out.push(ResourceInput { resource: w.id.clone(), kind: "workload.function".into(), provider, probe: ProbeOutcome::NotRun });
    }
    out
}

/// `(sandbox class, emulator class)` of each substituted function workload,
/// for `infra sandbox up` and `axiom run` (C12-9): `substituted`, and the GCP
/// emulator's own cell `unsupported` (it cannot run functions).
pub(super) fn classes(inputs: &[ResourceInput]) -> Vec<(String, &'static str, Option<&'static str>)> {
    use infra_sandbox::classes;
    inputs
        .iter()
        .map(|r| {
            let class = classes::class_for(r.provider, &r.kind, false).map(|c| c.as_str()).unwrap_or("unsupported");
            (r.resource.clone(), class, classes::emulator_class(r.provider, &r.kind).map(|c| c.as_str()))
        })
        .collect()
}

/// An AWS binding's driver with function rows switched on or off, which
/// routes `runtime: function` workloads to AWS Lambda (uploading the function
/// package zip right before reconcile, DC12-11) while keeping container
/// workloads on `inner` (`Routed` → `LocalDriver`, IF10).
pub(super) struct FunctionHost {
    inner: Arc<dyn Driver>,
    aws: Arc<infra_aws::AwsDriver>,
    kinds: Vec<ResourceKind>,
    functions: bool,
    function_ids: BTreeSet<String>,
}

impl FunctionHost {
    /// `inner` (the routed AWS driver), keeping `inner.kinds()` intact so
    /// container workloads remain served while `serves_functions()` gates
    /// function rows on whether the emulator runs Lambda (`functions`).
    pub(super) fn new(inner: Arc<dyn Driver>, aws: Arc<infra_aws::AwsDriver>, functions: bool, function_ids: BTreeSet<String>) -> Self {
        let kinds = inner.kinds().to_vec();
        Self { inner, aws, kinds, functions, function_ids }
    }

    fn is_function_ctx(&self, ctx: &Ctx) -> bool {
        self.functions && self.function_ids.contains(&ctx.ownership.logical_id)
    }

    fn is_function_props(&self, props: &Properties) -> bool {
        self.functions && infra_model::catalog::function_row::is_function(props)
    }

    fn is_function_identity(&self, ctx: &Ctx, identity: &Identity) -> bool {
        self.functions
            && (self.function_ids.contains(&ctx.ownership.logical_id)
                || identity.native_ids.get("arn").is_some_and(|a| a.contains(":function:")))
    }
}

/// The resolved `package` record of a function row: (bucket, sha256).
fn package_of(props: &Properties) -> Option<(String, String)> {
    let Some(TypedValue::Record(fields)) = props.get(infra_model::catalog::function_row::PACKAGE) else { return None };
    let get = |n: &str| match fields.iter().find(|f| f.name == n).map(|f| &f.value) {
        Some(TypedValue::String(s)) => Some(s.clone()),
        _ => None,
    };
    Some((get("bucket")?, get("sha256")?))
}

impl Driver for FunctionHost {
    fn provider(&self) -> ProviderKind {
        self.inner.provider()
    }

    fn rollout_ops(&self, ctx: &Ctx, identity: &Identity, desired: &Properties) -> Option<Box<dyn infra_model::rollout::RolloutOps>> {
        if self.is_function_ctx(ctx) || self.is_function_props(desired) {
            return None;
        }
        self.inner.rollout_ops(ctx, identity, desired)
    }

    fn kinds(&self) -> &[ResourceKind] {
        &self.kinds
    }

    fn serves_functions(&self) -> bool {
        self.functions
    }

    fn serves_workload_identities(&self) -> bool {
        self.inner.serves_workload_identities()
    }

    fn render_reachability(&self, kind: ResourceKind, old: &TypedValue, new: &TypedValue) -> DriverResult<Option<Vec<infra_model::change::Reachability>>> {
        self.inner.render_reachability(kind, old, new)
    }

    fn foreign_identity(&self, ctx: &Ctx, kind: ResourceKind, physical_name: &str, declared: &Properties) -> Identity {
        self.inner.foreign_identity(ctx, kind, physical_name, declared)
    }

    fn take_secret_output(&self, ownership: &infra_model::identity::Ownership) -> Option<infra_model::sink::SecretOutput> {
        self.inner.take_secret_output(ownership)
    }

    fn secret_sink(&self) -> Option<&dyn infra_model::sink::SecretSink> {
        self.inner.secret_sink()
    }

    fn diff(&self, ctx: &Ctx, kind: ResourceKind, prior: &Properties, desired: &Properties) -> DriverResult<infra_model::driver::Diff> {
        if kind == ResourceKind::Workload && (self.is_function_ctx(ctx) || self.is_function_props(desired) || self.is_function_props(prior)) {
            return self.aws.diff(ctx, kind, prior, desired);
        }
        self.inner.diff(ctx, kind, prior, desired)
    }

    fn read<'life0, 'life1, 'life2, 'async_trait>(&'life0 self, ctx: &'life1 Ctx, identity: &'life2 Identity) -> Fut<'async_trait, Observed>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        if identity.kind == ResourceKind::Workload.as_str() && self.is_function_identity(ctx, identity) {
            return self.aws.read(ctx, identity);
        }
        self.inner.read(ctx, identity)
    }

    fn reconcile<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        ctx: &'life1 Ctx,
        desired: &'life2 Desired,
        observed: Observed,
    ) -> Fut<'async_trait, Reconciled>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        let is_fn = desired.kind == ResourceKind::Workload && (self.is_function_ctx(ctx) || self.is_function_props(&desired.properties));
        Box::pin(async move {
            let mut steps = Vec::new();
            if is_fn {
                if let Some((bucket, sha)) = package_of(&desired.properties) {
                    if let Some(path) = packaged(&sha) {
                        let zip = tokio::fs::read(&path).await.map_err(|e| {
                            DriverError::new(ErrorCategory::Validation, "PackageUnreadable", format!("{}: {e}", path.display()))
                        })?;
                        let (_, upload) = self.aws.upload_package(ctx, &bucket, &sha, zip).await?;
                        steps = upload;
                    }
                }
                let mut done = self.aws.reconcile(ctx, desired, observed).await?;
                steps.append(&mut done.steps);
                done.steps = steps;
                return Ok(done);
            }
            self.inner.reconcile(ctx, desired, observed).await
        })
    }

    fn delete<'life0, 'life1, 'life2, 'async_trait>(&'life0 self, ctx: &'life1 Ctx, identity: &'life2 Identity, removal: DeleteRemoval) -> Fut<'async_trait, Deleted>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        if identity.kind == ResourceKind::Workload.as_str() && self.is_function_identity(ctx, identity) {
            return self.aws.delete(ctx, identity, removal);
        }
        self.inner.delete(ctx, identity, removal)
    }

    fn list<'life0, 'life1, 'life2, 'async_trait>(&'life0 self, ctx: &'life1 Ctx, scope: &'life2 ListScope, cursor: Option<String>) -> Fut<'async_trait, ListPage>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        if self.functions && scope.kind == Some(ResourceKind::Workload) && cursor.is_none() {
            return Box::pin(async move {
                let mut page = self.inner.list(ctx, scope, None).await?;
                let aws_page = match self.aws.list(ctx, scope, None).await {
                    Ok(p) => p,
                    Err(e) if ctx.mode == infra_model::Mode::Emulated && e.category == ErrorCategory::Unsupported => {
                        ListPage { items: Vec::new(), cursor: None }
                    }
                    Err(e) => return Err(e),
                };
                page.items.extend(aws_page.items);
                page.cursor = aws_page.cursor;
                Ok(page)
            });
        }
        self.inner.list(ctx, scope, cursor)
    }

    fn probe<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        ctx: &'life1 Ctx,
        identity: &'life2 Identity,
        attributes: &'life3 Attributes,
    ) -> Fut<'async_trait, Probe>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        if identity.kind == ResourceKind::Workload.as_str() && self.is_function_identity(ctx, identity) {
            return self.aws.probe(ctx, identity, attributes);
        }
        self.inner.probe(ctx, identity, attributes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use infra_model::value::RecordField;

    #[test]
    fn the_test_executor_is_for_debug_builds_only() {
        assert_eq!(test_lambda_executor_from(None, Some("/x".into()), true).unwrap(), None);
        assert_eq!(test_lambda_executor_from(Some("process".into()), Some("/a:/b".into()), true).unwrap(), Some(vec!["/a".to_owned(), "/b".to_owned()]));
        assert_eq!(test_lambda_executor_from(Some("process".into()), None, true).unwrap(), Some(vec![]));
        assert_eq!(test_lambda_executor_from(Some("process".into()), None, false).unwrap_err().code, "AXINFRA_SANDBOX_CONFIG");
        assert_eq!(test_lambda_executor_from(Some("docker".into()), None, true).unwrap_err().code, "AXINFRA_SANDBOX_CONFIG");
        assert!(test_lambda_executor_from(Some("process".into()), Some("rel".into()), true).is_err());
    }

    #[test]
    fn package_records_and_architectures() {
        let f = |n: &str, v: &str| RecordField { name: n.into(), value: TypedValue::String(v.into()) };
        let mut props = Properties::new();
        assert_eq!(package_of(&props), None);
        props.insert("package".into(), TypedValue::Record(vec![f("bucket", "b"), f("key", "s.zip"), f("sha256", "s")]));
        assert_eq!(package_of(&props), Some(("b".into(), "s".into())));
        assert_eq!(lambda_architecture("function-aws-arm64"), "arm64");
        assert_eq!(lambda_architecture("function-aws-amd64"), "x86_64");
    }

    #[test]
    fn substituted_functions_have_the_dc12_17_classes() {
        let inputs = vec![
            ResourceInput { resource: "workload.api".into(), kind: "workload.function".into(), provider: SbProvider::Aws, probe: ProbeOutcome::NotRun },
            ResourceInput { resource: "workload.web".into(), kind: "workload.function".into(), provider: SbProvider::Gcp, probe: ProbeOutcome::NotRun },
        ];
        assert_eq!(
            classes(&inputs),
            [("workload.api".to_owned(), "substituted", None), ("workload.web".to_owned(), "substituted", Some("unsupported"))]
        );
    }

    #[test]
    fn function_host_preserves_workload_and_routes_containers_vs_functions() {
        let dir = tempfile::tempdir().unwrap();
        let local = Arc::new(super::super::infra_local::LocalDriver::new(dir.path()));
        let creds = infra_signers::aws::AwsCredentials::from_static("test", "test").unwrap();
        let aws = Arc::new(infra_aws::AwsDriver::new(infra_signers::aws::AwsIdentity::from_credentials(creds), infra_aws::AwsDriverConfig::default()));
        let routed = Arc::new(super::super::infra_local::Routed::new(aws.clone(), local));
        let fn_ids = BTreeSet::from(["workload.fn".to_owned()]);

        let disabled = FunctionHost::new(routed.clone(), aws.clone(), false, fn_ids.clone());
        assert!(disabled.kinds().contains(&ResourceKind::Workload), "container workloads stay in kinds()");
        assert!(!disabled.serves_functions());
        assert!(disabled.serves_workload_identities());

        let enabled = FunctionHost::new(routed, aws, true, fn_ids);
        assert!(enabled.kinds().contains(&ResourceKind::Workload));
        assert!(enabled.serves_functions());
        assert!(enabled.serves_workload_identities());

        let make_ctx = |logical_id: &str| Ctx {
            provider: ProviderKind::Aws,
            mode: infra_model::Mode::Emulated,
            account: "000000000000".into(),
            region: "us-east-1".into(),
            endpoint: Some("http://127.0.0.1:4566".into()),
            ownership: infra_model::identity::Ownership {
                project: "shop.infra".into(),
                environment: "sandbox".into(),
                logical_id: logical_id.into(),
                instance_id: "ab12cd34".into(),
            },
            deadline_ms: 30_000,
        };
        let ctr_ctx = make_ctx("workload.api");
        let fn_ctx = make_ctx("workload.fn");
        let id = Identity::planned(ResourceKind::Workload, "shop-api-sandbox-ab12cd34");
        assert!(enabled.rollout_ops(&ctr_ctx, &id, &Properties::new()).is_some(), "container workload gets rollout_ops");
        assert!(enabled.rollout_ops(&fn_ctx, &id, &Properties::new()).is_none(), "function workload gets no container rollout_ops");
        assert!(disabled.rollout_ops(&ctr_ctx, &id, &Properties::new()).is_some(), "container workload gets rollout_ops when functions disabled");
    }
}
