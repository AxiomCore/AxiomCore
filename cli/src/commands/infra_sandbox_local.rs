//! What the IF10 sandbox runs locally (CLI10-B; DC10-8, DC10-11, DC10-21,
//! contract §3.5): the stand-ins the local driver records rows for, and what
//! `axiom run` starts for them.
//!
//! * **Migration runner** (`migration` `localEngine`): a `migration.<db>`
//!   row whose `schemaSha256` changed runs `axiom database migrate` (this
//!   CLI, a child process) with the database artifact the projects lock pins
//!   at that digest, against the environment's bundled PostgreSQL server.
//!   The artifact's bytes must hash to `schemaSha256` (the bundle check).
//!   Then the workload logins of DC10-11: one login per container workload
//!   that binds the database (named after the workload; it stands in for
//!   the RDS IAM user or the Cloud SQL IAM user, created first), granted the
//!   contract's managed application role with the runtime's own statements
//!   (`axiom_server::migrate_grants`). The run declares those logins as the
//!   environment's workload roles (DBOBS), so the next migration keeps the
//!   grants instead of refusing them (`ADB603`). `rds_iam` is not exercised
//!   locally. A failure is `AXINFRA_MIGRATION_FAILED`; the same digest never
//!   reaches the driver (engine no-op).
//! * **Local workload slots** (`workload.process` `localEngine`): the
//!   workload row's rollout runs on two recorded slots `a`/`b`
//!   (`slots.json` beside the row's record): a candidate starts in the free
//!   slot, takes the traffic share the engine shifts, and the previous one
//!   is retired (kept, stopped) so `axiom infra rollback` moves the traffic
//!   back with no build and no migration. The backend itself runs as one
//!   local process (`axiom run`): "Rollout was not exercised in the
//!   sandbox; the backend runs as one local process."
//! * **Local issuer** (`identity` on `gcp`, `substituted` by `localIssuer`):
//!   the row records a loopback port; its outputs are the issuer
//!   (`http://127.0.0.1:<port>/local/<pool>`), `audience`, `jwksUrl` and
//!   `jwtAlgorithm: EdDSA`. `axiom run` starts the `axiom auth emulate`
//!   engine on that port, and the backend verifies its tokens from the
//!   JWKS over loopback http (the runtime's emulated-sandbox switch).
//! * **Sites** (`site`, `substituted` by `localSiteServer`): the row records
//!   a loopback port and its `url`; [`super::site_server`] serves it.
//! * **Launch hand-off**: the launch configuration's variables for the
//!   local process (`AXIOM_JWT_JWKS_URL` from the bound identity's
//!   `jwksUrl`), and for cloud workloads the engine's `launch` property
//!   ([`launch_values`]).
use infra_model::driver::{Attributes, DriverError, DriverResult, ErrorCategory, Properties, Reconciled, Step};
use infra_model::rollout::{HealthReport, RolloutOps, StepKey, Version};
use infra_model::value::TypedValue;
use infra_model::{ProviderKind, ResourceKind};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Kinds the local driver stands in for on `aws`/`gcp` in emulated
/// environments besides IF9's (L9-SBX-1): `site` (both), `identity` (user
/// pools on `gcp`, [`is_local_issuer`]).
pub const STAND_IN_KINDS: &[ResourceKind] = &[ResourceKind::Site, ResourceKind::Identity];
/// The local issuer's stand-in id.
pub const LOCAL_ISSUER: &str = "localIssuer";
/// Its fidelity note (contract §3.5; the fidelity report's own, SBX10).
pub const ISSUER_NOTE: &str = infra_sandbox::fidelity::IDENTITY_GCP_NOTE;
/// The workload fidelity note (contract §3.5; the fidelity report's own, SBX10).
pub const WORKLOAD_NOTE: &str = infra_sandbox::fidelity::WORKLOAD_NOTE;
/// The migration failure code.
pub const MIGRATION_FAILED: &str = "AXINFRA_MIGRATION_FAILED";

fn err(code: &str, message: impl Into<String>) -> DriverError {
    DriverError::new(ErrorCategory::Validation, code, message)
}

/// Whether a row of `kind` on `provider` with this logical id is stood in
/// for by the local issuer: a user identity on `gcp` (never a derived
/// workload identity `identity.$workload.<w>`).
pub fn is_local_issuer(provider: ProviderKind, kind: ResourceKind, logical_id: &str) -> bool {
    provider == ProviderKind::Gcp && kind == ResourceKind::Identity && !logical_id.starts_with("identity.$workload.")
}

/// The local issuer's project segment for an identity's physical name.
fn issuer_project(physical: &str) -> String {
    let p: String = physical.to_ascii_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let p = p.trim_matches('-').chars().take(64).collect::<String>();
    if p.is_empty() { "app".into() } else { p }
}

/// The outputs of a stand-in row on its recorded loopback port.
pub fn stand_in_attributes(kind: ResourceKind, physical: &str, port: u16) -> Attributes {
    let s = |v: String| TypedValue::String(v);
    let mut a = Attributes::new();
    a.insert("port".into(), TypedValue::Int(port.to_string()));
    match kind {
        ResourceKind::Site => {
            a.insert("url".into(), s(format!("http://127.0.0.1:{port}")));
        }
        ResourceKind::Identity => {
            let issuer = format!("http://127.0.0.1:{port}/local/{}", issuer_project(physical));
            a.insert("jwksUrl".into(), s(format!("{issuer}/.well-known/jwks.json")));
            a.insert("issuer".into(), s(issuer));
            a.insert("audience".into(), s(issuer_project(physical)));
            a.insert("jwtAlgorithm".into(), s("EdDSA".into()));
        }
        _ => {}
    }
    a
}

// ---------------------------------------------------------------------------
// Migration runner

/// What the migration runner needs from the project (set by the CLI's
/// target; `None` in driver unit tests, which then refuse to migrate).
#[derive(Clone, Debug, Default)]
pub struct Hooks {
    /// `sha256:<hex>` → the pinned database artifact.
    pub schemas: BTreeMap<String, PathBuf>,
    /// `sqlDatabase.<d>` → the container workloads (names) that bind it.
    pub binds: BTreeMap<String, Vec<String>>,
    /// The CLI to run `database migrate` with (default: this executable).
    pub cli: Option<PathBuf>,
}

impl Hooks {
    /// From the project: the lock's database artifacts and the plan's binds.
    pub fn of(p: &super::infra_engine::Project) -> Self {
        let mut h = Hooks::default();
        let infra = p.infra();
        if let Ok(Some(lock)) = super::infra_link::read_projects_lock(infra) {
            for row in &lock.projects {
                if row.kind == axiom_lib::infrastructure::projects_lock::LockedProjectKind::Database {
                    h.schemas.insert(format!("sha256:{}", row.artifact_sha256.to_hex()), p.root().join(&row.artifact));
                }
            }
        }
        for w in p.plan().workloads.iter().filter(|w| w.runtime == infra_model::enums::WorkloadRuntime::Container) {
            let name = w.id.strip_prefix("workload.").unwrap_or(&w.id).to_owned();
            for b in &w.binds {
                if b.to.starts_with("sqlDatabase.") {
                    let list = h.binds.entry(b.to.clone()).or_default();
                    if !list.contains(&name) {
                        list.push(name.clone());
                    }
                }
            }
        }
        h
    }
}

/// The local database a migration row migrates: its folder, port, name.
pub struct LocalDatabase {
    pub dir: PathBuf,
    pub port: u16,
    pub database: String,
    /// INT10-FIX: the login (trust, loopback): `None` is the local server's
    /// own superuser; the local Axiom Cloud names its cluster's superuser.
    pub user: Option<String>,
}

/// Run the migration of `migration.<db>` (module docs).
pub async fn run_migration(hooks: Option<&Hooks>, migration_id: &str, props: &Properties, db: &LocalDatabase) -> DriverResult<(Vec<Step>, Attributes)> {
    let Some(hooks) = hooks else {
        return Err(err(MIGRATION_FAILED, "no migration runner in this driver (the CLI sets one for emulated environments)"));
    };
    let schema = match props.get("schemaSha256") {
        Some(TypedValue::String(s)) if !s.is_empty() => s.clone(),
        _ => return Err(err(MIGRATION_FAILED, format!("{migration_id}: no schemaSha256"))),
    };
    let artifact = hooks.schemas.get(&schema).ok_or_else(|| {
        err(MIGRATION_FAILED, format!("{migration_id}: no database artifact pinned at {schema} in AxiomProjects.lock; run `axiom infra lock`"))
    })?;
    // The bundle check: the artifact on disk is the pinned one.
    let bytes = std::fs::read(artifact).map_err(|e| err(MIGRATION_FAILED, format!("read {}: {e}", artifact.display())))?;
    let actual = format!("sha256:{}", hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bytes)));
    if actual != schema {
        return Err(err(MIGRATION_FAILED, format!("{}: {actual} is not the pinned {schema}; run `axiom infra lock`", artifact.display())));
    }
    let db_id = infra_engine::migration::database_of(migration_id).unwrap_or_default();
    let workloads = hooks.binds.get(&db_id).cloned().unwrap_or_default();
    let mut steps = Vec::new();
    let admin = super::infra_local::connect_as(&db.dir, db.port, &db.database, db.user.as_deref()).await?;
    let q = |e: axiom_database::Error| err(MIGRATION_FAILED, format!("{migration_id}: {}", e.message));
    // The workload logins first (what users.insert / CREATE ROLE does on a cloud).
    for w in &workloads {
        let lit = w.replace('\'', "''");
        let quoted = axiom_server::migrate_grants::quote(w);
        admin
            .execute(&format!(
                "DO $axiom_role$ BEGIN IF NOT EXISTS (SELECT FROM pg_catalog.pg_roles WHERE rolname = '{lit}') THEN CREATE ROLE {quoted} LOGIN; END IF; END $axiom_role$"
            ))
            .await
            .map_err(q)?;
    }
    // `axiom database migrate` (this CLI) against the local server.
    let cli = hooks.cli.clone().map_or_else(std::env::current_exe, Ok).map_err(|e| err(MIGRATION_FAILED, format!("this CLI's path: {e}")))?;
    let url = format!("postgres://{}@127.0.0.1:{}/{}?sslmode=disable", db.user.as_deref().unwrap_or("axiom"), db.port, db.database);
    let tools = super::infra_local::postgres_tools(17).ok();
    let path = match (tools, std::env::var_os("PATH")) {
        (Some(t), Some(p)) => std::env::join_paths(std::iter::once(t).chain(std::env::split_paths(&p))).ok(),
        (Some(t), None) => Some(t.into_os_string()),
        (None, p) => p,
    };
    let mut cmd = tokio::process::Command::new(&cli);
    cmd.args(["database", "migrate"])
        .arg(artifact)
        .args(["--database-url", &url, "--non-interactive", "--allow-security-changes", "--json"])
        .env(super::database_dev::SANDBOX_WORKLOAD_ROLES_ENV, workloads.join(","))
        .env("AXIOM_TELEMETRY", "0")
        .env("AXIOM_NO_UPDATE_CHECK", "1")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    if let Some(p) = path {
        cmd.env("PATH", p);
    }
    let out = cmd.output().await.map_err(|e| err(MIGRATION_FAILED, format!("run {} database migrate: {e}", cli.display())))?;
    if !out.status.success() {
        let text = String::from_utf8_lossy(&out.stderr);
        let line = text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("no output").chars().take(400).collect::<String>();
        return Err(err(MIGRATION_FAILED, format!("{migration_id}: axiom database migrate exited {}: {line}", out.status.code().unwrap_or(-1))));
    }
    steps.push(Step { call: "local:databaseMigrate".into(), outcome: "applied".into() });
    // DC10-11: each workload login is granted the application role.
    if !workloads.is_empty() {
        let loaded = super::database_dev::load(artifact).map_err(|e| err(MIGRATION_FAILED, format!("{migration_id}: {e:#}")))?;
        let (_, history) = admin.history(&loaded.compiled.identity.name).await.map_err(q)?;
        let head = history.last().ok_or_else(|| err(MIGRATION_FAILED, format!("{migration_id}: no release applied")))?;
        let forms: Vec<axiom_server::migrate_grants::Workload> =
            workloads.iter().map(|w| axiom_server::migrate_grants::Workload { cloud: axiom_server::migrate_grants::Cloud::Gcp, role: w.clone() }).collect();
        let application = axiom_server::migrate_grants::preflight(&admin, &forms, head).await.map_err(|f| err(MIGRATION_FAILED, format!("{migration_id}: {}: {}", f.code, f.message)))?;
        for f in &forms {
            axiom_server::migrate_grants::apply(&admin, f, &application).await.map_err(|e| err(MIGRATION_FAILED, format!("{migration_id}: {}: {}", e.code, e.message)))?;
            steps.push(Step { call: format!("local:workloadRole:{}", f.role), outcome: "applied".into() });
        }
    }
    let mut a = Attributes::new();
    a.insert("schemaSha256".into(), TypedValue::String(schema));
    a.insert("workloadRoles".into(), TypedValue::List(workloads.into_iter().map(TypedValue::String).collect()));
    Ok((steps, a))
}

// ---------------------------------------------------------------------------
// Local workload slots

/// `slots.json`: the versions recorded in slots `a` and `b`, and which one
/// takes the traffic.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Slots {
    /// The slot taking 100% (or the larger share).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serving: Option<String>,
    /// The candidate's share while shifting.
    #[serde(default)]
    pub candidate_percent: u8,
    /// `a`/`b` → what runs there.
    #[serde(default)]
    pub slots: BTreeMap<String, Slot>,
}

/// One slot.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Slot {
    /// The version id.
    pub version: String,
    /// `candidate`, `serving` or `stopped`.
    pub state: String,
}

/// The local driver's rollout: bookkeeping slots over the one local
/// process (module docs).
pub struct LocalSlots {
    /// `slots.json`.
    pub file: PathBuf,
    /// `instances.min` (what the engine waits for).
    pub min_healthy: u32,
}

impl LocalSlots {
    /// Read `slots.json` (empty when absent).
    pub fn load(file: &Path) -> DriverResult<Slots> {
        match std::fs::read(file) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| err("LocalSlotsInvalid", format!("{}: {e}", file.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Slots::default()),
            Err(e) => Err(DriverError::new(ErrorCategory::Transient, "LocalIo", format!("read {}: {e}", file.display()))),
        }
    }

    fn save(&self, s: &Slots) -> DriverResult<()> {
        if let Some(dir) = self.file.parent() {
            super::infra_local::private_dir(dir)?;
        }
        let bytes = serde_json::to_vec_pretty(s).map_err(|e| err("LocalSlotsInvalid", e.to_string()))?;
        let tmp = self.file.with_extension("json.tmp");
        super::infra_local::write_private_file(&tmp, &bytes)?;
        std::fs::rename(&tmp, &self.file).map_err(|e| DriverError::new(ErrorCategory::Transient, "LocalIo", format!("write {}: {e}", self.file.display())))
    }

    fn other(slot: &str) -> &'static str {
        if slot == "a" { "b" } else { "a" }
    }
}

/// The slot of `v`: its recorded target, else the slot holding its id.
fn slot_of(s: &Slots, v: &Version) -> Option<String> {
    v.target.clone().filter(|t| s.slots.contains_key(t)).or_else(|| s.slots.iter().find(|(_, x)| x.version == v.id).map(|(k, _)| k.clone()))
}

#[async_trait::async_trait]
impl RolloutOps for LocalSlots {
    async fn start_candidate(&self, _key: &StepKey, current: &Version, candidate: &Version) -> DriverResult<String> {
        let mut s = Self::load(&self.file)?;
        // The current version, first seen: it serves from `a` (or its target).
        let cur = match slot_of(&s, current) {
            Some(c) => c,
            None => {
                let c = current.target.clone().filter(|t| t == "a" || t == "b").unwrap_or_else(|| "a".into());
                s.slots.insert(c.clone(), Slot { version: current.id.clone(), state: "serving".into() });
                s.serving = Some(c.clone());
                c
            }
        };
        // Replay or rollback: the candidate already has a slot (not the current one).
        let slot = match slot_of(&s, candidate).filter(|x| *x != cur) {
            Some(x) => x,
            None => Self::other(&cur).to_owned(),
        };
        s.slots.insert(slot.clone(), Slot { version: candidate.id.clone(), state: "candidate".into() });
        s.candidate_percent = 0;
        self.save(&s)?;
        Ok(slot)
    }

    async fn health(&self, _key: &StepKey, candidate: &Version) -> DriverResult<HealthReport> {
        let s = Self::load(&self.file)?;
        if slot_of(&s, candidate).is_none() {
            return Ok(HealthReport { healthy: 0, failed: true, reasons: vec![format!("version {} has no local slot", candidate.id)] });
        }
        Ok(HealthReport { healthy: self.min_healthy.max(1), failed: false, reasons: vec![WORKLOAD_NOTE.into()] })
    }

    async fn shift(&self, _key: &StepKey, current: &Version, candidate: &Version, percent: u8) -> DriverResult<()> {
        let mut s = Self::load(&self.file)?;
        let cand = slot_of(&s, candidate).ok_or_else(|| err("LocalSlotMissing", format!("version {} has no local slot", candidate.id)))?;
        s.candidate_percent = percent;
        if percent >= 100 {
            if let Some(c) = slot_of(&s, current).filter(|c| *c != cand) {
                if let Some(x) = s.slots.get_mut(&c) {
                    x.state = "draining".into();
                }
            }
            if let Some(x) = s.slots.get_mut(&cand) {
                x.state = "serving".into();
            }
            s.serving = Some(cand);
            s.candidate_percent = 0;
        }
        self.save(&s)
    }

    async fn retire(&self, _key: &StepKey, previous: &Version) -> DriverResult<()> {
        let mut s = Self::load(&self.file)?;
        if let Some(p) = slot_of(&s, previous).filter(|p| s.serving.as_deref() != Some(p.as_str())) {
            if let Some(x) = s.slots.get_mut(&p) {
                x.state = "stopped".into();
            }
        }
        self.save(&s)
    }

    async fn abandon(&self, _key: &StepKey, current: &Version, candidate: &Version) -> DriverResult<()> {
        let mut s = Self::load(&self.file)?;
        if let Some(c) = slot_of(&s, current) {
            if let Some(x) = s.slots.get_mut(&c) {
                x.state = "serving".into();
            }
            s.serving = Some(c);
        }
        if let Some(c) = slot_of(&s, candidate).filter(|c| s.serving.as_deref() != Some(c.as_str())) {
            if let Some(x) = s.slots.get_mut(&c) {
                x.state = "stopped".into();
            }
        }
        s.candidate_percent = 0;
        self.save(&s)
    }
}

/// The workload logins the migration runner declared for `database` (a
/// `sqlDatabase.<db>` row id): the `workloadRoles` attribute of the
/// environment's `migration.<db>` row in local state. Empty when there is no
/// state, no row or no such attribute. `axiom run` declares exactly these
/// when it re-runs the migration (DBOBS `with_workload_roles`), so the
/// observer exempts only them (INT10: ADB603 on the sandbox login `api`).
pub fn declared_workload_roles(infra_root: &Path, env: &str, database: &str) -> Vec<String> {
    use infra_engine::StateStore;
    let Some(db) = database.strip_prefix("sqlDatabase.") else {
        return Vec::new();
    };
    let migration = infra_engine::migration::migration_id(db);
    let state = infra_engine::LocalStateStore::new(infra_root.join(".axiom/infrastructure/state")).ok().and_then(|s| s.read(env).ok().flatten());
    let Some(row) = state.as_ref().and_then(|s| s.resources.iter().find(|r| r.id == migration)) else {
        return Vec::new();
    };
    match row.attributes.iter().find(|a| a.name == "workloadRoles").map(|a| &a.value) {
        Some(TypedValue::List(v)) => v.iter().filter_map(|x| if let TypedValue::String(s) = x { Some(s.clone()) } else { None }).collect(),
        _ => Vec::new(),
    }
}

/// `instances.min` of a workload's desired properties (default 1).
pub fn min_instances(desired: &Properties) -> u32 {
    match desired.get("instances") {
        Some(TypedValue::Record(f)) => f
            .iter()
            .find(|x| x.name == "min")
            .and_then(|x| match &x.value {
                TypedValue::Int(n) => n.parse().ok(),
                _ => None,
            })
            .unwrap_or(1),
        _ => 1,
    }
}

// ---------------------------------------------------------------------------
// Local issuer (axiom run)

/// A running local issuer; stops when dropped.
pub struct LocalIssuer {
    pub resource: String,
    pub issuer: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for LocalIssuer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Start the local issuer of every applied `gcp` user identity of `env`
/// on its recorded port (the issuer its outputs name).
pub async fn start_issuers(root: &Path, env: &str) -> anyhow::Result<Vec<LocalIssuer>> {
    use infra_engine::StateStore;
    let p = super::infra_engine::Project::load(root).map_err(|f| anyhow::anyhow!("{}: {}", f.code, f.message))?;
    let env_key = infra_model::identity::environment_key(env, None);
    let state = p.store().map_err(|f| anyhow::anyhow!("{}: {}", f.code, f.message))?.read(&env_key)?;
    let Some(state) = state else { return Ok(Vec::new()) };
    let mut out = Vec::new();
    for row in state.resources.iter().filter(|r| is_local_issuer(r.provider_kind, r.kind, &r.id)) {
        let attr = |n: &str| row.attributes.iter().find(|a| a.name == n).map(|a| &a.value);
        let (Some(TypedValue::Int(port)), Some(TypedValue::String(issuer)), Some(TypedValue::String(audience))) = (attr("port"), attr("issuer"), attr("audience")) else {
            continue;
        };
        let port: u16 = port.parse()?;
        let project = issuer.rsplit('/').next().unwrap_or("app").to_owned();
        let dir = root.join(".axiom/infrastructure/local-engine/identity").join(&row.physical_name).join("issuer");
        std::fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .map_err(|e| anyhow::anyhow!("{}: the local issuer's port 127.0.0.1:{port} is taken ({e}); run `axiom infra apply` again", row.id))?;
        let origin = format!("http://127.0.0.1:{port}");
        let config = super::auth::emulate::defaults(&project);
        let (emulator, _) = super::auth::emulate::Emulator::open(&dir, &origin, &project, audience, config, Vec::new()).await?;
        if &emulator.issuer != issuer {
            anyhow::bail!("{}: the local issuer {} differs from the recorded {issuer}", row.id, emulator.issuer);
        }
        let app = super::auth::emulate::router(emulator, &project);
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        eprintln!("Identity {} ({LOCAL_ISSUER}, EdDSA): {issuer}", row.id);
        eprintln!("  {ISSUER_NOTE}");
        out.push(LocalIssuer { resource: row.id.clone(), issuer: issuer.clone(), task });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Launch hand-off

/// The JWKS URL a local process fetches: Floci's `localhost` endpoint as
/// `127.0.0.1` (the runtime's loopback rule names the address).
pub fn loopback_jwks(url: &str) -> String {
    match url.strip_prefix("http://localhost:") {
        Some(rest) => format!("http://127.0.0.1:{rest}"),
        None => url.to_owned(),
    }
}

/// The launch variables of the local process (`axiom run`): for a
/// deployment whose `jwt` provider reads [`JWKS_URL_ENV`], the bound
/// identity's `jwksUrl`. Turns on the runtime's emulated-sandbox switch when
/// the URL is loopback http.
pub fn sandbox_launch_env(deployment: &axiom_lib::backend::Deployment, outputs: Option<&axiom_lib::infrastructure::outputs::Outputs>) -> Vec<(String, String)> {
    use axiom_lib::infrastructure::link::identity::JWKS_URL_ENV;
    let mut out = Vec::new();
    let Some(outputs) = outputs else { return out };
    let auth = serde_json::to_value(&deployment.authentication).unwrap_or_default();
    let providers: Vec<&serde_json::Value> = match &auth {
        serde_json::Value::Array(a) => a.iter().collect(),
        v => vec![v],
    };
    for p in providers {
        if p.get("keyEnv").and_then(|k| k.as_str()) != Some(JWKS_URL_ENV) {
            continue;
        }
        let Some(issuer) = p.get("issuer").and_then(|v| v.as_str()) else { continue };
        let Some(id) = outputs.attributes.iter().find(|a| a.attribute == "issuer" && a.value == TypedValue::String(issuer.to_owned())).map(|a| a.resource.clone()) else {
            continue;
        };
        if let Some(TypedValue::String(url)) = outputs.attribute(&id, "jwksUrl") {
            let url = loopback_jwks(url);
            if url.starts_with("http://127.0.0.1") {
                axiom_server::allow_loopback_jwks_for_emulated_sandbox();
            }
            out.push((JWKS_URL_ENV.to_owned(), url));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(id: &str, target: Option<&str>) -> Version {
        let mut v = Version::new(id.to_owned());
        v.target = target.map(str::to_owned);
        v
    }

    /// Local workload slots: rollout v1 → v2 (candidate in `b`, promoted,
    /// `a` retired), then the rollback fast path (v1 back in `a` with no new
    /// slot), and an abandoned candidate leaves the current one serving.
    #[tokio::test]
    async fn slots_rollout_rollback_abandon() {
        let dir = tempfile::tempdir().unwrap();
        let ops = LocalSlots { file: dir.path().join("slots.json"), min_healthy: 2 };
        let k = StepKey::new("api", 1, "start");
        let v1 = v("sha256:v1#1", None);
        let v2 = v("sha256:v2#1", None);
        let slot = ops.start_candidate(&k, &v1, &v2).await.unwrap();
        assert_eq!(slot, "b");
        assert_eq!(ops.health(&k, &v2).await.unwrap().healthy, 2);
        ops.shift(&k, &v1, &v2, 10).await.unwrap();
        assert_eq!(LocalSlots::load(&ops.file).unwrap().serving.as_deref(), Some("a"));
        ops.shift(&k, &v1, &v2, 100).await.unwrap();
        ops.retire(&k, &v1).await.unwrap();
        let s = LocalSlots::load(&ops.file).unwrap();
        assert_eq!(s.serving.as_deref(), Some("b"));
        assert_eq!(s.slots["a"], Slot { version: "sha256:v1#1".into(), state: "stopped".into() });
        // Rollback: the previous version at its old target.
        let back = v("sha256:v1#1", Some("a"));
        let cur = v("sha256:v2#1", Some("b"));
        assert_eq!(ops.start_candidate(&k, &cur, &back).await.unwrap(), "a");
        ops.shift(&k, &cur, &back, 100).await.unwrap();
        ops.retire(&k, &cur).await.unwrap();
        let s = LocalSlots::load(&ops.file).unwrap();
        assert_eq!(s.serving.as_deref(), Some("a"));
        assert_eq!(s.slots.len(), 2, "no third slot");
        // A broken candidate is abandoned: `a` keeps serving.
        let v3 = v("sha256:v3#1", None);
        let cur = v("sha256:v1#1", Some("a"));
        assert_eq!(ops.start_candidate(&k, &cur, &v3).await.unwrap(), "b");
        ops.abandon(&k, &cur, &v3).await.unwrap();
        let s = LocalSlots::load(&ops.file).unwrap();
        assert_eq!(s.serving.as_deref(), Some("a"));
        assert_eq!(s.slots["b"].state, "stopped");
    }

    #[test]
    fn stand_ins() {
        assert!(is_local_issuer(ProviderKind::Gcp, ResourceKind::Identity, "identity.users"));
        assert!(!is_local_issuer(ProviderKind::Gcp, ResourceKind::Identity, "identity.$workload.api"));
        assert!(!is_local_issuer(ProviderKind::Aws, ResourceKind::Identity, "identity.users"));
        let a = stand_in_attributes(ResourceKind::Identity, "Shop_Users-sbx", 41000);
        assert_eq!(a["issuer"], TypedValue::String("http://127.0.0.1:41000/local/shop-users-sbx".into()));
        assert_eq!(a["jwksUrl"], TypedValue::String("http://127.0.0.1:41000/local/shop-users-sbx/.well-known/jwks.json".into()));
        assert_eq!(a["jwtAlgorithm"], TypedValue::String("EdDSA".into()));
        assert_eq!(stand_in_attributes(ResourceKind::Site, "web", 41001)["url"], TypedValue::String("http://127.0.0.1:41001".into()));
        assert_eq!(loopback_jwks("http://localhost:4566/us-east-1_x/.well-known/jwks.json"), "http://127.0.0.1:4566/us-east-1_x/.well-known/jwks.json");
    }
}
