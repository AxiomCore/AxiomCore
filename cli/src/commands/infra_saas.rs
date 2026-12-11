//! SaaS providers (Stripe, GitHub, Neon, Vercel) in the infrastructure engine
//! commands: credential resolution, driver bindings, `liveOnly` rows and the
//! sandbox class check (IF17 design contract SP-3, SP-4, SP-6, SP-7, SP-8).
//!
//! * **Credentials (SP-3).** A SaaS provider's environment block names its
//!   credential: `provider pay(credential: Secrets.stripeKey)`, which the plan
//!   carries as a `ref` to `secret.stripeKey`. [`saas_credential`] resolves
//!   that secret's **value** for the environment from the infrastructure
//!   project's `AxiomSecrets.toml` (`axiom-secret-bindings/v1`): an
//!   `environment` or `dotenv` source. The value lives in an
//!   [`infra_saas::Credential`] (zeroed on drop, prints `[redacted]`) and goes
//!   only to the driver. It never enters the plan, change set, state,
//!   outputs, fidelity report, logs or an error: errors say
//!   `credential for provider <id>` and nothing more. Declaring a credential
//!   grants nothing to any workload; a backend that imports it is an
//!   ordinary authority widening of the link step.
//! * **Endpoints (SP-4).** Drivers call the vendor's compiled-in API. Only a
//!   build with the test feature `infra-saas-fake` can point a vendor at a
//!   loopback fake (`AXIOM_INFRA_SAAS_FAKE_<VENDOR>`), and such a build
//!   refuses to call any real vendor. A release build never carries that
//!   feature (`infra-saas`'s build script, and the assertion below).
//! * **Sandbox classes (SP-8).** In an emulated environment Stripe is
//!   `vendorTestMode` (a test-mode key is required, and a live key is refused
//!   before any HTTP call); GitHub, Neon and Vercel have no test mode, so a
//!   row on them fails with `AXINFRA_SANDBOX_CLASS` before any engine starts,
//!   unless it says `liveOnly: true`. `liveOnly` rows are omitted from what
//!   the engine sees in an emulated environment ([`omit_live_only`]), with
//!   the outputs that read them, and are listed as `skipped (liveOnly)`.
//! * **Native types.** The engine gives a `native` row's driver the kind word
//!   `native`. [`NativeTyped`] puts the row's `nativeType` in its place (from
//!   the plan, or from the `nativeType` attribute it keeps on the state row,
//!   for rows no longer declared), so one driver can serve several types.
//! * **Secret sinks (SP-7).** A sink secret (`signingSecretTo`,
//!   `connectionSecretTo`) whose `AxiomSecrets.toml` source is a dotenv file
//!   gets its versions written to that file ([`sink_overrides`]); otherwise
//!   the driver of the secret's own provider writes them.
use super::infra_engine::Fail;
use async_trait::async_trait;
use infra_engine::ProviderBinding;
use infra_model::driver::{
    Attributes, Ctx, DeleteRemoval, Deleted, Desired, Diff, Driver, DriverResult, Identity, ListPage, ListScope, Observed, Probe, Properties,
    Reconciled,
};
use infra_model::enums::{ProviderKind, ResourceKind};
use infra_model::identity::Ownership;
use infra_model::plan::{Plan, PlanEnvironment};
use infra_model::value::TypedValue;
use infra_saas::{Credential, Endpoint, Vendor};
use infra_sandbox::classes::{check_saas_plan, PlannedSaasResource, SaasClass};
use infra_sandbox::fidelity::SkippedResource;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

// SP-4 (the DC8-23 mirror): what ships never points a vendor at a fake.
// `infra-saas`'s build script already refuses the feature in a release
// build; this keeps the CLI's own promise visible where the bindings are made.
#[cfg(not(debug_assertions))]
const _: () = assert!(!infra_saas::FAKE_ENDPOINTS_ENABLED, "a release CLI must not carry infra-saas fake endpoints");

/// The provider setting naming the credential secret.
pub const CREDENTIAL_SETTING: &str = "credential";
/// Prefix of the test-build variables naming a loopback fake per vendor
/// (`AXIOM_INFRA_SAAS_FAKE_STRIPE`). Read only with feature `infra-saas-fake`.
pub const FAKE_ENV_PREFIX: &str = "AXIOM_INFRA_SAAS_FAKE_";
/// Credential resolution failed (missing setting, source or value).
pub const CREDENTIALS: &str = "AXINFRA_CREDENTIALS";
/// The state attribute carrying a native row's type.
pub const NATIVE_TYPE_ATTR: &str = "nativeType";
/// The region every SaaS binding reports (vendors have none to choose).
pub const SAAS_REGION: &str = "global";
/// The file holding the project's secret bindings.
const SECRETS_FILE: &str = "AxiomSecrets.toml";

/// The SaaS vendor of a provider kind.
pub fn vendor(kind: ProviderKind) -> Option<Vendor> {
    Vendor::from_provider(kind)
}

fn credential_label(provider_id: &str, v: Vendor) -> String {
    // `credential for provider stripe` (SP-3); the plan's provider id is a
    // declaration name, never a value, so it may be added for context.
    format!("{} (`{provider_id}`)", infra_saas::credential::credential_label(v))
}

// ---------------------------------------------------------------------------
// liveOnly

/// Remove `liveOnly` rows from a plan the engine runs in an emulated
/// environment, with every output, override and `dependsOn` entry that
/// names one. Returns the rows removed, sorted. The compiler already refuses
/// a reference to such a row from a realised row (AIN249), so only outputs
/// can lose a value; they are not written in that environment.
pub fn omit_live_only(plan: &mut Plan) -> Vec<SkippedResource> {
    let skipped: BTreeMap<String, String> =
        plan.resources.iter().filter(|r| r.live_only).map(|r| (r.id.clone(), r.native_type.clone().unwrap_or_default())).collect();
    if skipped.is_empty() {
        return Vec::new();
    }
    plan.resources.retain(|r| !skipped.contains_key(&r.id));
    for r in &mut plan.resources {
        r.depends_on.retain(|d| !skipped.contains_key(d));
    }
    plan.outputs.retain(|o| {
        let mut reads_skipped = false;
        o.value.visit_refs(&mut |rf| reads_skipped |= skipped.contains_key(&rf.resource));
        !reads_skipped
    });
    for e in &mut plan.environments {
        e.overrides.retain(|o| !skipped.contains_key(&o.resource));
    }
    skipped.into_iter().map(|(resource, native_type)| SkippedResource { resource, native_type }).collect()
}

/// SP-8 before any engine starts, for an emulated environment: every native
/// row on a SaaS provider must have a sandbox class. Call it on the plan
/// after [`omit_live_only`]. Returns the realised SaaS rows with their class.
pub fn check_classes(plan: &Plan) -> Result<Vec<(String, SaasClass)>, Fail> {
    let mut rows = Vec::new();
    for r in &plan.resources {
        let Some(kind) = plan.provider(&r.provider).map(|p| p.kind) else { continue };
        if vendor(kind).is_none() {
            continue;
        }
        rows.push(PlannedSaasResource {
            resource: r.id.clone(),
            native_type: r.native_type.clone().unwrap_or_else(|| r.kind.as_str().to_owned()),
            provider: kind,
            live_only: r.live_only,
        });
    }
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    check_saas_plan(&rows).map(|c| c.realised).map_err(|e| {
        let class = infra_sandbox::classes::SandboxClass::Unsupported.as_str();
        Fail::new(e.code, format!("{} (sandbox class: {class})", e.message))
    })
}

/// SaaS provider ids that have at least one row in `plan`.
fn providers_with_rows(plan: &Plan) -> BTreeSet<&str> {
    plan.resources.iter().map(|r| r.provider.as_str()).collect()
}

// ---------------------------------------------------------------------------
// Credentials

/// The secret logical name a provider's `credential` setting refers to in
/// `env` (`stripeKey` for `ref secret.stripeKey`).
pub fn credential_secret(env: &PlanEnvironment, provider_id: &str) -> Option<String> {
    let setting = env.providers.iter().find(|p| p.provider == provider_id)?.settings.iter().find(|s| s.name == CREDENTIAL_SETTING)?;
    match &setting.value {
        TypedValue::Ref(r) => r.resource.strip_prefix("secret.").map(str::to_owned),
        _ => None,
    }
}

/// The environment's secret bindings from `AxiomSecrets.toml`, if any.
fn bindings(root: &Path, env: &str) -> Result<Option<axiom_lib::secrets::EnvironmentBindings>, String> {
    let path = root.join(SECRETS_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(format!("{SECRETS_FILE} cannot be read")),
    };
    let doc = axiom_lib::secrets::SecretBindings::parse(&text).map_err(|_| format!("{SECRETS_FILE} is not valid secret bindings"))?;
    Ok(doc.environments.get(env).cloned())
}

/// Resolve the value of `secret` for `env` from `AxiomSecrets.toml` under
/// `root`. `label` names the requester in errors. `vars` reads process
/// variables (tests pass their own). Errors never contain a value.
pub fn resolve_secret(
    root: &Path,
    env: &str,
    secret: &str,
    label: &str,
    vars: &dyn Fn(&str) -> Option<String>,
) -> Result<Credential, Fail> {
    let value = resolve_secret_value(root, env, secret, label, vars)?;
    let c = Credential::new(value.as_str());
    if c.is_empty() {
        return Err(Fail::new(CREDENTIALS, format!("{label}: secret `{secret}` is empty")));
    }
    Ok(c)
}

/// The value of `secret` for `env` from `AxiomSecrets.toml` under `root`
/// (sources `environment` and `dotenv`), in a zeroed buffer. Errors name
/// `label` and the secret, never a value.
pub fn resolve_secret_value(
    root: &Path,
    env: &str,
    secret: &str,
    label: &str,
    vars: &dyn Fn(&str) -> Option<String>,
) -> Result<zeroize::Zeroizing<String>, Fail> {
    use axiom_lib::secrets::SecretSource;
    let fail = |why: String| Fail::new(CREDENTIALS, format!("{label}: {why}"));
    let b = bindings(root, env).map_err(fail)?.ok_or_else(|| {
        fail(format!("{SECRETS_FILE} has no `{env}` environment; bind secret `{secret}` there (source `environment` or `dotenv`)"))
    })?;
    let source = b.secrets.get(secret).ok_or_else(|| fail(format!("secret `{secret}` has no source for `{env}` in {SECRETS_FILE}")))?;
    let value: zeroize::Zeroizing<String> = match source {
        SecretSource::Environment { key } => {
            zeroize::Zeroizing::new(vars(key.as_str()).ok_or_else(|| fail(format!("secret `{secret}` reads variable {key}, which is not set")))?)
        }
        SecretSource::Dotenv { file, key } => {
            let text = zeroize::Zeroizing::new(
                std::fs::read_to_string(root.join(file)).map_err(|_| fail(format!("secret `{secret}` reads {file}, which cannot be read")))?,
            );
            // Errors of the parser name keys and line numbers, never values.
            let mut values = super::deployments::env::parse_dotenv(&text).map_err(|e| fail(format!("{file}: {e}")))?;
            let v = values.remove(key).ok_or_else(|| fail(format!("secret `{secret}` reads key {key}, which {file} does not set")))?;
            for (_, mut other) in values {
                zeroize::Zeroize::zeroize(&mut other);
            }
            zeroize::Zeroizing::new(v)
        }
        other => {
            let kind = serde_json::to_value(other).ok().and_then(|v| v.get("source").and_then(|s| s.as_str()).map(str::to_owned)).unwrap_or_default();
            return Err(fail(format!(
                "secret `{secret}` uses source `{kind}`, which the CLI does not read for infrastructure values yet; use `environment` or `dotenv`"
            )));
        }
    };
    if value.is_empty() {
        return Err(fail(format!("secret `{secret}` is empty")));
    }
    Ok(value)
}

// ---------------------------------------------------------------------------
// Secret values (IF17 ruling L17-G1)

/// Reads a process variable (tests pass their own).
pub type Vars = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The secret that holds the key of the secret value digests, when
/// `AxiomSecrets.toml` binds it for an environment (F17-1).
pub const DIGEST_KEY_SECRET: &str = "axiomInfraDigestKey";

/// The dotenv file that holds the generated digest key when
/// `AxiomSecrets.toml` binds none, relative to the project (F17-1).
pub const DIGEST_KEY_FILE: &str = ".axiom/secrets/infra-digest.env";

/// The key of [`DIGEST_KEY_FILE`].
pub const DIGEST_KEY_VAR: &str = "AXIOM_INFRA_DIGEST_KEY";

/// The engine's [`infra_engine::secret_value::SecretValueResolver`] for one
/// environment: a write-only native property that takes a secret's value
/// (`value: Secrets.deployKey` on a `GitHub::RepositorySecret`) reads it from
/// the project's `AxiomSecrets.toml`, the same source and rules as provider
/// credentials ([`resolve_secret_value`]). The engine keeps only a keyed
/// digest; the value goes to the driver alone.
///
/// **Digest key (F17-1).** The state stores (local, S3/GCS, Axiom Cloud)
/// hold no sealed key (`sealed` is unused), so the key of the digests lives
/// in the project's own secret source and never in state: secret
/// [`DIGEST_KEY_SECRET`] when `AxiomSecrets.toml` binds it for the
/// environment (`environment` or `dotenv`, how a team or CI that shares
/// remote state shares the key), else the dotenv file [`DIGEST_KEY_FILE`],
/// generated on first use (32 random bytes, hex, mode 0600). A machine with
/// another key sees every stored digest as changed and re-seals once.
pub struct ProjectSecretValues {
    root: std::path::PathBuf,
    env: String,
    vars: Vars,
    key: std::sync::Mutex<Option<infra_engine::secret_value::DigestKey>>,
}

impl ProjectSecretValues {
    /// Values of `env`'s secrets under `root`, with process variables.
    pub fn new(root: &Path, env: &str) -> Self {
        Self::with_vars(root, env, Arc::new(|k: &str| std::env::var(k).ok()))
    }
    /// As [`Self::new`], reading variables through `vars` (tests).
    pub fn with_vars(root: &Path, env: &str, vars: Vars) -> Self {
        Self { root: root.to_owned(), env: env.to_owned(), vars, key: std::sync::Mutex::new(None) }
    }
    /// The engine binding.
    pub fn bound(self) -> infra_engine::secret_value::SecretValues {
        infra_engine::secret_value::SecretValues::new(Arc::new(self))
    }

    /// The digest key: the bound secret, else the project's generated file.
    /// Errors name the source, never key material.
    fn load_key(&self) -> Result<infra_engine::secret_value::DigestKey, String> {
        use infra_engine::secret_value::DigestKey;
        let bound = bindings(&self.root, &self.env)?.is_some_and(|b| b.secrets.contains_key(DIGEST_KEY_SECRET));
        if bound {
            let vars = self.vars.clone();
            let v = resolve_secret_value(&self.root, &self.env, DIGEST_KEY_SECRET, "secret value digest key", &move |k| vars(k))
                .map_err(|f| format!("{} ({})", f.message, f.code))?;
            return DigestKey::new(v.as_bytes()).map_err(|why| format!("secret `{DIGEST_KEY_SECRET}`: {why}"));
        }
        let path = self.root.join(DIGEST_KEY_FILE);
        if !path.exists() {
            generate_digest_key(&path)?;
        }
        let text = zeroize::Zeroizing::new(std::fs::read_to_string(&path).map_err(|_| format!("{DIGEST_KEY_FILE} cannot be read"))?);
        let mut values = super::deployments::env::parse_dotenv(&text).map_err(|e| format!("{DIGEST_KEY_FILE}: {e}"))?;
        let v = zeroize::Zeroizing::new(values.remove(DIGEST_KEY_VAR).ok_or_else(|| format!("{DIGEST_KEY_FILE} does not set {DIGEST_KEY_VAR}"))?);
        for (_, mut other) in values {
            zeroize::Zeroize::zeroize(&mut other);
        }
        DigestKey::new(v.as_bytes()).map_err(|why| format!("{DIGEST_KEY_FILE}: {why}"))
    }
}

/// Write a new digest key file at `path`: 32 bytes from the OS, hex, owner
/// read/write only. A file another process created first wins.
fn generate_digest_key(path: &Path) -> Result<(), String> {
    use std::io::Write;
    let fail = |what: &str| format!("{DIGEST_KEY_FILE} cannot be {what}");
    let mut raw = zeroize::Zeroizing::new([0u8; 32]);
    getrandom::getrandom(raw.as_mut()).map_err(|_| "no OS randomness for the secret value digest key".to_owned())?;
    let line = zeroize::Zeroizing::new(format!(
        "# Key of the secret value digests in infrastructure state (axiom). Keep it private; never commit it.\n{DIGEST_KEY_VAR}={}\n",
        hex::encode(raw.as_ref())
    ));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|_| fail("created"))?;
    }
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    match o.open(path) {
        Ok(mut f) => f.write_all(line.as_bytes()).and_then(|_| f.sync_all()).map_err(|_| fail("written")),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(_) => Err(fail("created")),
    }
}

#[async_trait]
impl infra_engine::secret_value::SecretValueResolver for ProjectSecretValues {
    async fn value(&self, secret: &str) -> Result<zeroize::Zeroizing<String>, String> {
        let vars = self.vars.clone();
        resolve_secret_value(&self.root, &self.env, secret, "secret value", &move |k| vars(k))
            .map_err(|f| format!("{} ({})", f.message, f.code))
    }
    async fn digest_key(&self) -> Result<infra_engine::secret_value::DigestKey, String> {
        let mut cached = self.key.lock().expect("digest key mutex");
        if let Some(k) = cached.as_ref() {
            return Ok(k.clone());
        }
        let k = self.load_key()?;
        *cached = Some(k.clone());
        Ok(k)
    }
}

/// SP-3: the credential of SaaS provider `provider_id` in environment `env`.
pub fn saas_credential(
    root: &Path,
    plan: &Plan,
    env: &PlanEnvironment,
    provider_id: &str,
    vars: &dyn Fn(&str) -> Option<String>,
) -> Result<Credential, Fail> {
    let kind = plan.provider(provider_id).map(|p| p.kind);
    let v = kind.and_then(vendor).ok_or_else(|| Fail::new("AXINFRA_PROVIDER_UNBOUND", format!("provider `{provider_id}` is not a SaaS provider")))?;
    let label = credential_label(provider_id, v);
    let secret = credential_secret(env, provider_id).ok_or_else(|| {
        Fail::new(
            CREDENTIALS,
            format!("{label} is not set for `{}`; add `credential: Secrets.<name>` to the provider in that environment", env.name),
        )
    })?;
    resolve_secret(root, &env.name, &secret, &label, vars)
}

// ---------------------------------------------------------------------------
// Bindings

/// Where `v`'s driver sends its calls.
#[cfg(not(feature = "infra-saas-fake"))]
fn endpoint(v: Vendor, _vars: &dyn Fn(&str) -> Option<String>) -> Result<Endpoint, Fail> {
    Ok(Endpoint::live(v))
}

/// Test builds: a loopback fake named by `AXIOM_INFRA_SAAS_FAKE_<VENDOR>`,
/// and never the real vendor (a missing variable fails closed).
#[cfg(feature = "infra-saas-fake")]
fn endpoint(v: Vendor, vars: &dyn Fn(&str) -> Option<String>) -> Result<Endpoint, Fail> {
    let name = format!("{FAKE_ENV_PREFIX}{}", v.id().to_ascii_uppercase());
    let url = vars(&name).filter(|u| !u.trim().is_empty()).ok_or_else(|| {
        Fail::new("AXINFRA_PROVIDER_UNBOUND", format!("this test build calls only loopback fakes; set {name} for provider {}", v.id()))
    })?;
    Endpoint::loopback(v, &url).map_err(|e| Fail::new("AXINFRA_PROVIDER_UNBOUND", format!("{name}: {}", e.message)))
}

fn driver_for(v: Vendor, endpoint: Endpoint, credential: Credential) -> DriverResult<Arc<dyn Driver>> {
    Ok(match v {
        Vendor::Stripe => Arc::new(infra_saas::stripe::StripeDriver::new(endpoint, credential)?) as Arc<dyn Driver>,
        Vendor::Github => Arc::new(infra_saas::github::GithubDriver::new(endpoint, credential)?) as Arc<dyn Driver>,
        Vendor::Neon => Arc::new(infra_saas::neon::NeonDriver::new(endpoint, credential)?) as Arc<dyn Driver>,
        Vendor::Vercel => Arc::new(infra_saas::vercel::VercelDriver::new(endpoint, credential)?) as Arc<dyn Driver>,
    })
}

/// Native type of every native row, by logical id.
pub fn native_types(plan: &Plan) -> BTreeMap<String, String> {
    plan.resources
        .iter()
        .filter(|r| r.kind == ResourceKind::Native)
        .filter_map(|r| Some((r.id.clone(), r.native_type.clone()?)))
        .collect()
}

/// Bindings for the SaaS providers of `plan` (after [`omit_live_only`]) in
/// environment `env`. The credential is resolved and checked against the
/// environment's mode (SP-8) here, before any engine, sandbox or vendor is
/// contacted. A provider with rows must bind. A provider without rows is
/// bound only when its credential resolves and fits the mode (so rows left
/// in state from earlier applies can still be deleted); otherwise it is
/// skipped, and nothing is asked of it.
pub fn bindings_for(
    root: &Path,
    plan: &Plan,
    env: &PlanEnvironment,
    vars: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<(String, ProviderBinding)>, Fail> {
    let used = providers_with_rows(plan);
    let types = Arc::new(native_types(plan));
    let mut out = Vec::new();
    for prov in &plan.providers {
        let Some(v) = vendor(prov.kind) else { continue };
        let bind = || -> Result<ProviderBinding, Fail> {
            let credential = saas_credential(root, plan, env, &prov.id, vars)?;
            infra_saas::credential::check_mode(v, env.mode, &credential)
                .map_err(|e| Fail::new(CREDENTIALS, format!("{} ({})", e.message, e.provider_code)))?;
            binding(plan, env, &prov.id, v, credential, types.clone(), vars)
        };
        match bind() {
            Ok(b) => out.push((prov.id.clone(), b)),
            Err(f) if used.contains(prov.id.as_str()) => return Err(f),
            Err(_) => {}
        }
    }
    Ok(out)
}

fn binding(
    plan: &Plan,
    env: &PlanEnvironment,
    provider_id: &str,
    v: Vendor,
    credential: Credential,
    types: Arc<BTreeMap<String, String>>,
    vars: &dyn Fn(&str) -> Option<String>,
) -> Result<ProviderBinding, Fail> {
    let endpoint = endpoint(v, vars)?;
    // The engine records `region` and `endpoint` on every row, and a row's
    // string attributes become its native ids, which must not be empty:
    // the API base stands for the endpoint and `global` for the region.
    let base = endpoint.url("", &[]).as_str().trim_end_matches('/').to_owned();
    let driver = driver_for(v, endpoint, credential).map_err(|e| Fail::new("AXINFRA_PROVIDER_UNBOUND", e.message))?;
    let driver: Arc<dyn Driver> = Arc::new(NativeTyped { inner: driver, types });
    Ok(ProviderBinding::from_plan(plan, env, provider_id, driver, Some(base), SAAS_REGION, v.id())?)
}

/// SP-7: dotenv sink writers for sink secrets bound to a dotenv file in
/// `AxiomSecrets.toml`, by the secret's logical id (`secret.stripeWebhook`).
pub fn sink_overrides(root: &Path, plan: &Plan, env: &str) -> Result<infra_engine::sink::SinkOverrides, Fail> {
    let mut out = infra_engine::sink::SinkOverrides::default();
    let sinks: BTreeSet<String> = plan
        .resources
        .iter()
        .filter(|r| r.kind == ResourceKind::Native)
        .flat_map(|r| r.properties.iter())
        .filter(|p| infra_model::native::is_sink_property(&p.name))
        .filter_map(|p| match &p.value {
            TypedValue::Ref(rf) if rf.resource.starts_with("secret.") => Some(rf.resource.clone()),
            _ => None,
        })
        .collect();
    if sinks.is_empty() {
        return Ok(out);
    }
    let Some(b) = bindings(root, env).map_err(|e| Fail::new(CREDENTIALS, e))? else { return Ok(out) };
    for id in sinks {
        let name = id.trim_start_matches("secret.");
        if let Some(axiom_lib::secrets::SecretSource::Dotenv { file, key }) = b.secrets.get(name) {
            let store = infra_sandbox::dotenv_sink::DotenvSecretStore::new(root.join(file), key.clone())
                .map_err(|e| Fail::new("AXINFRA_SINK_FAILED", format!("sink {id}: {}", e.message)))?;
            out.insert(id, Arc::new(store));
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// NativeTyped

/// A SaaS driver whose identities carry the row's native type instead of the
/// engine's kind word `native`, and whose rows keep that type in state as
/// attribute [`NATIVE_TYPE_ATTR`] (so a row no longer declared can still be
/// read and deleted by the right type).
pub struct NativeTyped {
    inner: Arc<dyn Driver>,
    types: Arc<BTreeMap<String, String>>,
}

impl NativeTyped {
    fn typed(&self, ctx: &Ctx, identity: &Identity) -> Identity {
        let mut i = identity.clone();
        let stored = i.native_ids.remove(NATIVE_TYPE_ATTR);
        if i.kind == ResourceKind::Native.as_str() {
            if let Some(t) = self.types.get(&ctx.ownership.logical_id).cloned().or(stored) {
                i.kind = t;
            }
        }
        i
    }

    fn native_type(&self, ctx: &Ctx, identity: &Identity) -> Option<String> {
        let t = self.typed(ctx, identity).kind;
        (t != ResourceKind::Native.as_str() && t.contains("::")).then_some(t)
    }

    fn mark(attrs: &mut Attributes, t: Option<String>) {
        if let Some(t) = t {
            attrs.insert(NATIVE_TYPE_ATTR.to_owned(), TypedValue::String(t));
        }
    }

    fn untyped(identity: &mut Identity) {
        identity.kind = ResourceKind::Native.as_str().to_owned();
    }
}

#[async_trait]
impl Driver for NativeTyped {
    fn provider(&self) -> ProviderKind {
        self.inner.provider()
    }
    fn kinds(&self) -> &[ResourceKind] {
        &[ResourceKind::Native]
    }
    fn diff(&self, ctx: &Ctx, kind: ResourceKind, prior: &Properties, desired: &Properties) -> DriverResult<Diff> {
        self.inner.diff(ctx, kind, prior, desired)
    }
    async fn read(&self, ctx: &Ctx, identity: &Identity) -> DriverResult<Observed> {
        let t = self.native_type(ctx, identity);
        let mut o = self.inner.read(ctx, &self.typed(ctx, identity)).await?;
        match &mut o {
            Observed::Owned { identity, attributes, .. } | Observed::Unowned { identity, attributes, .. } => {
                Self::untyped(identity);
                Self::mark(attributes, t);
            }
            Observed::Absent => {}
        }
        Ok(o)
    }
    async fn reconcile(&self, ctx: &Ctx, desired: &Desired, observed: Observed) -> DriverResult<Reconciled> {
        let t = self.native_type(ctx, &desired.identity);
        let mut d = desired.clone();
        d.identity = self.typed(ctx, &desired.identity);
        let observed = match observed {
            Observed::Owned { identity, properties, mut attributes, members } => {
                attributes.remove(NATIVE_TYPE_ATTR);
                Observed::Owned { identity: self.typed(ctx, &identity), properties, attributes, members }
            }
            Observed::Unowned { identity, properties, mut attributes, owner } => {
                attributes.remove(NATIVE_TYPE_ATTR);
                Observed::Unowned { identity: self.typed(ctx, &identity), properties, attributes, owner }
            }
            Observed::Absent => Observed::Absent,
        };
        let mut r = self.inner.reconcile(ctx, &d, observed).await?;
        Self::untyped(&mut r.identity);
        Self::mark(&mut r.attributes, t);
        // A sink property (`signingSecretTo`) is the engine's, not the
        // vendor's: the driver never reads it back. Keep the declared value
        // in the row, or every later plan would see it changed (a replace).
        for (k, v) in &desired.properties {
            if infra_model::native::is_sink_property(k) {
                r.properties.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
        Ok(r)
    }
    async fn delete(&self, ctx: &Ctx, identity: &Identity, removal: DeleteRemoval) -> DriverResult<Deleted> {
        self.inner.delete(ctx, &self.typed(ctx, identity), removal).await
    }
    async fn list(&self, ctx: &Ctx, scope: &ListScope, cursor: Option<String>) -> DriverResult<ListPage> {
        self.inner.list(ctx, scope, cursor).await
    }
    async fn probe(&self, ctx: &Ctx, identity: &Identity, attributes: &Attributes) -> DriverResult<Probe> {
        let mut a = attributes.clone();
        a.remove(NATIVE_TYPE_ATTR);
        self.inner.probe(ctx, &self.typed(ctx, identity), &a).await
    }
    fn take_secret_output(&self, ownership: &Ownership) -> Option<infra_model::sink::SecretOutput> {
        self.inner.take_secret_output(ownership)
    }
    fn secret_sink(&self) -> Option<&dyn infra_model::sink::SecretSink> {
        self.inner.secret_sink()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANARY: &str = "sk_test_SYNTHETIC_UNIT_CREDENTIAL_CANARY";

    fn vars(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).to_owned())
    }

    fn write(dir: &Path, name: &str, text: &str) {
        std::fs::write(dir.join(name), text).unwrap();
    }

    const BINDINGS: &str = "format = \"axiom-secret-bindings/v1\"\n\n\
        [environments.sandbox.secrets.fromEnv]\nsource = \"environment\"\nkey = \"STRIPE_TEST_KEY\"\n\n\
        [environments.sandbox.secrets.fromFile]\nsource = \"dotenv\"\nfile = \"secrets.env\"\nkey = \"STRIPE_KEY\"\n\n\
        [environments.sandbox.secrets.cloud]\nsource = \"aws-secrets-manager\"\nsecret = \"arn:aws:secretsmanager:us-east-1:123456789012:secret:stripe-AbCdEf\"\nversion = \"0f8fad5b-d9cb-469f-a165-70867728950e\"\n";

    #[test]
    fn credentials_resolve_from_environment_and_dotenv_without_leaking() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), SECRETS_FILE, BINDINGS);
        write(dir.path(), "secrets.env", &format!("OTHER=1\nSTRIPE_KEY=\"{CANARY}\"\n"));
        let v = vars(&[("STRIPE_TEST_KEY", CANARY)]);
        let c = resolve_secret(dir.path(), "sandbox", "fromEnv", "credential for provider stripe", &v).unwrap();
        assert_eq!(format!("{c:?}"), "Credential([redacted])");
        let c = resolve_secret(dir.path(), "sandbox", "fromFile", "credential for provider stripe", &v).unwrap();
        assert_eq!(format!("{c}"), "[redacted]");
        // Every failure names the requester and the secret, never a value.
        let none = vars(&[]);
        for (secret, env, want) in [
            ("fromEnv", "sandbox", "STRIPE_TEST_KEY, which is not set"),
            ("missing", "sandbox", "no source"),
            ("cloud", "sandbox", "source `aws-secrets-manager`"),
            ("fromEnv", "production", "no `production` environment"),
        ] {
            let e = resolve_secret(dir.path(), env, secret, "credential for provider stripe", &none).unwrap_err();
            assert_eq!(e.code, CREDENTIALS);
            assert!(e.message.starts_with("credential for provider stripe: "), "{}", e.message);
            assert!(e.message.contains(want), "{}", e.message);
            assert!(!e.message.contains("SYNTHETIC"), "{}", e.message);
        }
        write(dir.path(), "secrets.env", "STRIPE_KEY\n");
        let e = resolve_secret(dir.path(), "sandbox", "fromFile", "credential for provider stripe", &v).unwrap_err();
        assert!(!e.message.contains("SYNTHETIC"));
    }

    /// The acore fixture `native/valid/saas-stripe`: a live `production` and
    /// an emulated `sandbox`, each with its Stripe credential.
    fn stripe_fixture(dir: &Path, bindings: &str) -> super::super::infra_engine::Project {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../acore/tests/fixtures/infrastructure/native/valid/saas-stripe/main.acore");
        write(dir, "AxiomDeps.toml", "type = \"infrastructure\"\ntargets = [\"server\"]\n");
        write(dir, "main.acore", &std::fs::read_to_string(src).unwrap());
        write(dir, SECRETS_FILE, bindings);
        super::super::infra_engine::Project::load(dir).unwrap_or_else(|f| panic!("{}: {}", f.code, f.message))
    }

    #[test]
    fn stripe_key_mode_is_checked_before_any_binding_or_call() {
        let dir = tempfile::tempdir().unwrap();
        let p = stripe_fixture(
            dir.path(),
            "format = \"axiom-secret-bindings/v1\"\n\n[environments.production.secrets.stripeKey]\nsource = \"environment\"\nkey = \"K\"\n\n\
             [environments.sandbox.secrets.stripeTestKey]\nsource = \"environment\"\nkey = \"K\"\n",
        );
        let plan = p.plan();
        let env = |n: &str| plan.environment(n).unwrap().clone();
        // A test key in a live environment, a live key in an emulated one:
        // refused by the credential check, before any endpoint is chosen.
        for (environment, key, code) in [("production", CANARY, "VendorLiveModeRequired"), ("sandbox", "sk_live_SYNTHETIC_UNIT_CANARY", "VendorTestModeRequired")] {
            let v = move |k: &str| (k == "K").then(|| key.to_owned());
            let e = bindings_for(p.root(), plan, &env(environment), &v).expect_err("refused");
            assert_eq!(e.code, CREDENTIALS, "{environment}");
            assert!(e.message.contains(code) && e.message.starts_with("credential for provider stripe "), "{}", e.message);
            assert!(!e.message.contains("SYNTHETIC"), "{}", e.message);
        }
        // The plan carries the reference only, never a value.
        assert_eq!(credential_secret(&env("production"), "provider.pay").as_deref(), Some("stripeKey"));
        assert_eq!(credential_secret(&env("sandbox"), "provider.pay").as_deref(), Some("stripeTestKey"));
        assert_eq!(native_types(plan).get("native.hook").map(String::as_str), Some("Stripe::WebhookEndpoint"));
    }

    #[test]
    fn live_only_rows_and_their_outputs_are_omitted() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../acore/tests/fixtures/infrastructure/native/valid/saas-live-only/main.acore");
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "AxiomDeps.toml", "type = \"infrastructure\"\ntargets = [\"server\"]\n");
        write(dir.path(), "main.acore", &std::fs::read_to_string(src).unwrap());
        let p = super::super::infra_engine::Project::load(dir.path()).unwrap_or_else(|f| panic!("{}: {}", f.code, f.message));
        let ids: Vec<&str> = p.skipped.iter().map(|s| s.resource.as_str()).collect();
        assert_eq!(ids.len(), 8, "{ids:?}");
        assert!(p.plan().resources.iter().all(|r| !r.live_only));
        assert!(p.plan().outputs.is_empty(), "outputs reading skipped rows are not written here");
        assert!(check_classes(p.plan()).unwrap().is_empty());
    }

    #[test]
    fn no_bindings_file_is_a_named_failure() {
        let dir = tempfile::tempdir().unwrap();
        let e = resolve_secret(dir.path(), "sandbox", "k", "credential for provider github", &vars(&[])).unwrap_err();
        assert_eq!(e.code, CREDENTIALS);
        assert!(e.message.contains("has no `sandbox` environment"), "{}", e.message);
    }

    /// IF17 L17-G1 (SAAS-SECRET), the CLI path end to end: acore compiles
    /// `value: Secrets.deployKey`; the CLI resolves the GitHub credential and
    /// the deploy key from `AxiomSecrets.toml` (environment variable and
    /// dotenv file), binds the GitHub driver (fake endpoint, test build), and
    /// the engine plans and applies a live environment with state in the
    /// project. The fake decrypts the sealed body to the dotenv value; no
    /// project file holds it; a changed value is an update; without the
    /// resolver apply is refused. (The `axiom infra` commands drive only
    /// emulated environments on this base, AIN112 for live, and GitHub is
    /// `unsupported` there, SP-8, so the command layer itself cannot reach
    /// this row yet.)
    #[cfg(feature = "infra-saas-fake")]
    #[tokio::test]
    async fn github_secret_value_through_the_cli_path() {
        use infra_engine::secret_value::SECRET_VALUE_UNAVAILABLE;
        use infra_engine::testing::Harness;
        use infra_model::change::ActionKind;
        use infra_saas::fake::github::GithubFake;
        use infra_saas::fake::FakeServer;

        const TOKEN: &str = "ghp_SYNTHETIC_SAASSECRET_TOKEN_CANARY";
        const V1: &str = "SYNTHETIC_SAASSECRET_DEPLOY_KEY_ONE";
        const V2: &str = "SYNTHETIC_SAASSECRET_DEPLOY_KEY_TWO";
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "AxiomDeps.toml", "type = \"infrastructure\"\ntargets = [\"server\"]\n");
        write(
            root,
            "main.acore",
            "project(id: \"secret.infra\", version: \"1.0.0\")\n\n\
             provider cloud(kind: ProviderKind.aws, default: true)\nprovider code(kind: ProviderKind.github)\n\n\
             environment production(mode: EnvironmentMode.live) {\n  provider cloud(account: Parameters.account, region: \"eu-west-1\")\n  provider code(credential: Secrets.githubToken)\n}\n\n\
             parameter account(type: String, default: \"123456789012\")\n\n\
             secret githubToken(purpose: SecretPurpose.authenticateHttp)\nsecret deployKey(purpose: SecretPurpose.signRequest)\n\n\
             native deploy(on: Providers.code, type: \"GitHub::RepositorySecret\", liveOnly: true, properties: {repository: \"example/shop\", name: \"DEPLOY_KEY\", value: Secrets.deployKey})\n",
        );
        write(
            root,
            SECRETS_FILE,
            "format = \"axiom-secret-bindings/v1\"\n\n\
             [environments.production.secrets.githubToken]\nsource = \"environment\"\nkey = \"SAASSECRET_GH_TOKEN\"\n\n\
             [environments.production.secrets.deployKey]\nsource = \"dotenv\"\nfile = \"deploy.env\"\nkey = \"DEPLOY_KEY\"\n",
        );
        write(root, "deploy.env", &format!("DEPLOY_KEY=\"{V1}\"\n"));

        let fake = GithubFake::new();
        fake.add_repo("example/shop");
        let server = FakeServer::start(fake.clone()).await.unwrap();
        server.require_bearer(TOKEN);
        let url = server.url().to_owned();
        let vars: Vars = Arc::new(move |k: &str| match k {
            "SAASSECRET_GH_TOKEN" => Some(TOKEN.to_owned()),
            "AXIOM_INFRA_SAAS_FAKE_GITHUB" => Some(url.clone()),
            _ => None,
        });

        // The CLI's compile: acore lowers the value to a reference only.
        let infra = super::super::infra_link::load_infra(root, false).unwrap();
        let plan = infra.plan.clone();
        let row = plan.resources.iter().find(|r| r.id == "native.deploy").unwrap();
        assert!(matches!(&row.properties.iter().find(|p| p.name == "value").unwrap().value, TypedValue::Ref(r) if r.resource == "secret.deployKey"));
        let env = plan.environment("production").unwrap().clone();

        // The CLI's bindings and resolver; the secret rows sit on the
        // harness's fake cloud driver (`provider.cloud`).
        let mut h = Harness::new("saas-secret-cli");
        h.store = infra_engine::LocalStateStore::new(root.join(".axiom/infrastructure/state")).unwrap();
        let v = vars.clone();
        for (id, b) in bindings_for(root, &plan, &env, &move |k| v(k)).unwrap_or_else(|f| panic!("{}: {}", f.code, f.message)) {
            h.target.providers.insert(id, b);
        }
        h.target.secret_values = ProjectSecretValues::with_vars(root, "production", vars.clone()).bound();

        let sealed = || fake.secret_value("example/shop", "DEPLOY_KEY").map(|b| String::from_utf8(b).unwrap());
        let mut seen = String::new();
        let (planned, _) = h.converge(&plan, "production").await;
        seen.push_str(&String::from_utf8(infra_model::Document::to_canonical_bytes(&planned.change_set).unwrap()).unwrap());
        assert_eq!(sealed().as_deref(), Some(V1), "the fake received the dotenv value, sealed");

        let again = h.plan_with(&plan, "production", |r| r.refresh = true).await.unwrap();
        let act = |p: &infra_engine::Planned| p.change_set.actions.iter().find(|a| a.resource == "native.deploy").map(|a| a.action);
        assert!(act(&again).is_none_or(|a| a == ActionKind::Noop), "{:?}", again.change_set.actions);

        write(root, "deploy.env", &format!("DEPLOY_KEY=\"{V2}\"\n"));
        let (planned, _) = h.converge(&plan, "production").await;
        seen.push_str(&format!("{:?}", planned.notes));
        assert_eq!(act(&planned), Some(ActionKind::Update));
        assert_eq!(sealed().as_deref(), Some(V2));

        // Without the resolver: refused, nothing written.
        write(root, "deploy.env", &format!("DEPLOY_KEY=\"{V1}\"\n"));
        h.target.secret_values = Default::default();
        let planned = h.plan(&plan, "production").await.unwrap();
        server.clear_calls();
        let e = h.apply(&plan, &planned).await.unwrap_err();
        assert_eq!(e.code, SECRET_VALUE_UNAVAILABLE, "{e}");
        seen.push_str(&e.to_string());
        assert!(server.mutating_calls().is_empty());
        assert_eq!(sealed().as_deref(), Some(V2));

        // F17-1: the digest key was generated on first use, owner-only,
        // and the stored digest is keyed.
        let key_path = root.join(DIGEST_KEY_FILE);
        let key_text = std::fs::read_to_string(&key_path).unwrap();
        let key = super::super::deployments::env::parse_dotenv(&key_text).unwrap().remove(DIGEST_KEY_VAR).unwrap();
        assert_eq!(key.len(), 64, "32 random bytes, hex");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777, 0o600);
        }

        // Canary: no project file but the dotenv source holds a value, and
        // none but the key file holds the key.
        let mut stack = vec![root.to_path_buf()];
        let mut scanned = 0;
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.file_name().is_some_and(|n| n != "deploy.env") && p != key_path {
                    seen.push_str(&String::from_utf8_lossy(&std::fs::read(&p).unwrap()));
                    scanned += 1;
                }
            }
        }
        assert!(scanned >= 4 && seen.contains(infra_engine::secret_value::DIGEST_PREFIX), "state was scanned ({scanned} files)");
        for canary in [V1, V2, "SYNTHETIC_SAASSECRET_DEPLOY", TOKEN, key.as_str()] {
            assert!(!seen.contains(canary), "leaked {canary}");
        }
    }

    /// F17-1: the digest key comes from `AxiomSecrets.toml` when it binds
    /// `axiomInfraDigestKey` (no file is generated, and two resolvers with
    /// the same bound key agree); otherwise from the generated file, which
    /// is reused, not regenerated. A short key is refused without showing it.
    #[tokio::test]
    async fn digest_key_from_the_project_secret_source() {
        use infra_engine::secret_value::SecretValueResolver;
        const BOUND: &str = "SYNTHETIC_F17_BOUND_DIGEST_KEY_0123456789abcdef";
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            SECRETS_FILE,
            "format = \"axiom-secret-bindings/v1\"\n\n\
             [environments.production.secrets.axiomInfraDigestKey]\nsource = \"environment\"\nkey = \"F17_DIGEST_KEY\"\n\n\
             [environments.short.secrets.axiomInfraDigestKey]\nsource = \"environment\"\nkey = \"F17_SHORT_KEY\"\n",
        );
        let vars: Vars = Arc::new(|k: &str| match k {
            "F17_DIGEST_KEY" => Some(BOUND.to_owned()),
            "F17_SHORT_KEY" => Some("SYNTHETIC_F17_SHORT".to_owned()),
            _ => None,
        });
        let d = |k: &infra_engine::secret_value::DigestKey| infra_engine::secret_value::digest(k, "ns", "production", "native.k", "value", "SYNTHETIC_V");
        let a = ProjectSecretValues::with_vars(root, "production", vars.clone()).digest_key().await.unwrap();
        let b = ProjectSecretValues::with_vars(root, "production", vars.clone()).digest_key().await.unwrap();
        assert_eq!(d(&a), d(&b));
        assert!(!root.join(DIGEST_KEY_FILE).exists(), "a bound key generates no file");
        assert!(!format!("{a:?}").contains("SYNTHETIC"));
        let e = ProjectSecretValues::with_vars(root, "short", vars.clone()).digest_key().await.unwrap_err();
        assert!(e.contains("shorter than") && !e.contains("SYNTHETIC"), "{e}");
        // Unbound environment: the generated file, stable across resolvers.
        let g1 = ProjectSecretValues::with_vars(root, "staging", vars.clone()).digest_key().await.unwrap();
        assert!(root.join(DIGEST_KEY_FILE).exists());
        let file = std::fs::read(root.join(DIGEST_KEY_FILE)).unwrap();
        let g2 = ProjectSecretValues::with_vars(root, "staging", vars.clone()).digest_key().await.unwrap();
        assert_eq!(d(&g1), d(&g2));
        assert_eq!(file, std::fs::read(root.join(DIGEST_KEY_FILE)).unwrap(), "not regenerated");
        assert_ne!(d(&g1), d(&a), "the generated key is not the bound one");
    }
}
