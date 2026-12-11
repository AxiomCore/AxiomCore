//! The `local` provider: [`LocalDriver`], an ordinary engine driver that
//! realises resources on the developer's machine (IF4 design contract DC4-9).
//!
//! - `sqlDatabase` is a PostgreSQL server of the engine's major version,
//!   owned by the project: one data folder and one postmaster per resource
//!   instance under `<project>/.axiom/infrastructure/local-engine/`, listening
//!   on loopback only, trust authentication, no Unix socket. Connections go
//!   through the development database path (`database_dev::resolve`, then
//!   `axiom_database::developer::connect`).
//! - `workload` rows are recorded only: the backend process itself is started
//!   by `axiom run`, so a workload row has no data-plane probe.
//!
//! In emulated environments `sqlDatabase` on `aws` or `gcp` is routed here
//! too (sandbox class `localEngine`): [`Routed`] wraps the cloud driver and
//! sends local-engine kinds to the local driver.
//!
//! Ownership facts live in `resource.json` beside each data folder; `read`
//! decides ownership by the owner hash alone, like the cloud drivers. `list`
//! scans those files, so a destroy can stop every server it no longer has a
//! row for ([`stop_unlisted`]). The driver refuses any `live` call.
use super::database_dev::{self, ConnectionArgs};
use infra_engine::target::{ownership, row_attributes, row_identity};
use infra_engine::Target;
use infra_model::driver::{
    Attributes, Ctx, DeleteRemoval, Deleted, Desired, Diff, Driver, DriverError, DriverResult, ErrorCategory, Identity, ListItem, ListPage,
    ListScope, Observed, Probe, Properties, Reconciled, Step,
};
use infra_model::enums::{Mode, ProviderKind, ResourceKind};
use infra_model::identity::{owner_hash, Ownership};
use infra_model::state::{ResourceStatus, State};
use infra_model::value::TypedValue;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Kinds the local provider realises (AIN201).
pub const LOCAL_KINDS: &[ResourceKind] = &[ResourceKind::SqlDatabase, ResourceKind::Workload];
/// Kinds routed to the local driver when declared on `aws` or `gcp` in an
/// emulated environment (sandbox class `localEngine`). IF10 (CLI10-A,
/// DC10-8): a `migration.<db>` row follows its database, which is local in
/// an emulated environment: the migration never reaches Floci's `RunTask`
/// (which never stops, PR10-2) or a Cloud Run job. Here the row is recorded
/// with its `schemaSha256`; running `axiom database migrate` against the
/// local server is CLI10-B's migration runner. A container `workload.<w>`
/// row is `localEngine` too (DC10-21 `workload.process`): the sandbox's
/// Floci has no ECS, and the workload runs as the local `axiom serve`
/// process (CLI10-B), so the row is recorded here.
pub const LOCAL_ENGINE_KINDS: &[ResourceKind] = &[ResourceKind::SqlDatabase, ResourceKind::Migration, ResourceKind::Workload];
/// IF9 lead ruling L9-SBX-1: kinds whose sandbox class is `substituted` on
/// `aws` and `gcp` in emulated environments. The engine never reaches the
/// cloud driver for them: [`Routed`] sends them here, where the row is only
/// recorded. The CLI's loopback ingress stand-in
/// (`infra_sandbox::start_ingresses`) serves the routes, every hostname
/// resolves to loopback, and a certificate counts as issued at once. No
/// Route 53 or Cloud DNS zone, no Floci ELBv2, no ACM or Certificate Manager
/// call is made.
pub const SUBSTITUTED_KINDS: &[ResourceKind] = &[ResourceKind::Ingress, ResourceKind::Hostname, ResourceKind::Certificate];
/// Address every substituted hostname and ingress resolves to.
pub const SUBSTITUTED_ADDRESS: &str = "127.0.0.1";
/// Folder (under `.axiom/infrastructure`) holding local resources. Not a
/// valid environment name, so it never meets an environment folder.
const LOCAL_DIR: &str = "local-engine";
/// Format of `resource.json`.
const RECORD_FORMAT: &str = "axiom-local-resource/v1";
/// Superuser of every local server (trust authentication, loopback only).
const SUPERUSER: &str = "axiom";
/// Loopback host every local server listens on.
const HOST: &str = "127.0.0.1";
/// PostgreSQL major used when the plan names none.
const DEFAULT_MAJOR: u16 = 17;
/// How long a server may take to accept connections after start.
const START_BUDGET: Duration = Duration::from_secs(60);
/// Grace after SIGINT (fast shutdown) before SIGKILL.
const STOP_GRACE: Duration = Duration::from_secs(15);

type Fut<'a, T> = Pin<Box<dyn Future<Output = DriverResult<T>> + Send + 'a>>;

fn err(category: ErrorCategory, code: &str, message: impl Into<String>) -> DriverError {
    DriverError::new(category, code, message)
}

fn io_err(what: &str, path: &Path, e: std::io::Error) -> DriverError {
    err(ErrorCategory::Transient, "LocalIo", format!("{what} {}: {e}", path.display()))
}

/// What `resource.json` records for one local resource instance.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Record {
    format: String,
    kind: ResourceKind,
    physical_name: String,
    owner_hash: String,
    ownership: Ownership,
    properties: Properties,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    postgres: Option<PgRecord>,
    /// IF10 CLI10-B: the loopback port of a stand-in (`site`, local issuer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    port: Option<u16>,
}

/// The server of a `sqlDatabase` instance.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PgRecord {
    major: u16,
    port: u16,
    database: String,
}

/// The `local` provider's driver.
pub struct LocalDriver {
    /// `<project>/.axiom/infrastructure/local-engine`.
    dir: PathBuf,
    /// IF10 CLI10-B: the migration runner's project inputs.
    hooks: Option<Arc<super::infra_sandbox_local::Hooks>>,
}

impl LocalDriver {
    /// The driver for the project rooted at `project_root`.
    pub fn new(project_root: &Path) -> Self {
        Self { dir: project_root.join(".axiom/infrastructure").join(LOCAL_DIR), hooks: None }
    }

    /// With the migration runner's inputs (IF10 CLI10-B).
    pub fn with_hooks(mut self, hooks: super::infra_sandbox_local::Hooks) -> Self {
        self.hooks = Some(Arc::new(hooks));
        self
    }

    /// The local server of `sqlDatabase.<d>` for this ctx's project and
    /// environment (what `migration.<d>` migrates).
    fn local_database(&self, ctx: &Ctx, database_id: &str) -> DriverResult<super::infra_sandbox_local::LocalDatabase> {
        let scope = ListScope { project: ctx.ownership.project.clone(), environment: Some(ctx.ownership.environment.clone()), kind: Some(ResourceKind::SqlDatabase) };
        for (dir, item) in self.scan(&scope)? {
            if item.ownership.logical_id != database_id {
                continue;
            }
            let Some(record) = Self::read_record(&dir)? else { continue };
            let Some(pg) = record.postgres else { continue };
            let port = running_port(&dir.join("data")).unwrap_or(pg.port);
            return Ok(super::infra_sandbox_local::LocalDatabase { dir, port, database: pg.database, user: None });
        }
        Err(err(ErrorCategory::Validation, super::infra_sandbox_local::MIGRATION_FAILED, format!("{database_id} has no local server in this environment")))
    }

    /// The migration runner against `db`, then the row's record (IF10 CLI10-B).
    async fn record_migration(&self, ctx: &Ctx, desired: &Desired, dir: &Path, db: &super::infra_sandbox_local::LocalDatabase) -> DriverResult<Reconciled> {
        let (steps, mut attributes) =
            super::infra_sandbox_local::run_migration(self.hooks.as_deref(), &ctx.ownership.logical_id, &desired.properties, db).await?;
        let record = Record {
            format: RECORD_FORMAT.into(),
            kind: desired.kind,
            physical_name: desired.identity.physical_name.clone(),
            owner_hash: owner_hash(&ctx.ownership.project, &ctx.ownership.environment, &ctx.ownership.logical_id),
            ownership: ctx.ownership.clone(),
            properties: desired.properties.clone(),
            postgres: None,
            port: None,
        };
        Self::write_record(dir, &record)?;
        attributes.extend(workload_attributes(&desired.identity.physical_name));
        Ok(Reconciled {
            identity: Identity { kind: desired.kind.as_str().into(), physical_name: record.physical_name.clone(), native_ids: Default::default() },
            properties: record.properties,
            attributes,
            steps,
            service_grants: Vec::new(),
            members: Vec::new(),
        })
    }

    /// INT10-FIX (C10-25): `migration.<d>` of a local Axiom Cloud sandbox. Its
    /// `sqlDatabase` is the plane's (approximate), not a local server of this
    /// driver, so the runner migrates `db`, the plane's placement of it
    /// ([`infra_axiomcloud_local::LocalCloud::project_database`]); the row
    /// is recorded here as for a local database.
    pub async fn reconcile_migration_on(&self, ctx: &Ctx, desired: &Desired, observed: Observed, db: super::infra_sandbox_local::LocalDatabase) -> DriverResult<Reconciled> {
        emulated_only(ctx)?;
        if desired.kind != ResourceKind::Migration {
            return Err(err(ErrorCategory::Validation, "LocalKindUnsupported", format!("{} is not a migration", desired.kind)));
        }
        if matches!(observed, Observed::Unowned { .. }) && desired.adoption.is_none() {
            return Err(err(
                ErrorCategory::AlreadyExists,
                "LocalResourceUnowned",
                format!("{} already exists locally for another owner", desired.identity.physical_name),
            ));
        }
        let dir = self.resource_dir(desired.kind.as_str(), &desired.identity.physical_name)?;
        self.record_migration(ctx, desired, &dir, &db).await
    }

    /// The PostgreSQL `major` tools folder, when installed.
    pub fn tools_available(major: u16) -> Option<PathBuf> {
        postgres_tools(major).ok()
    }

    fn resource_dir(&self, kind: &str, physical: &str) -> DriverResult<PathBuf> {
        let ok = !physical.is_empty()
            && physical.len() <= 200
            && !physical.starts_with('.')
            && !physical.contains("..")
            && physical.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.');
        if !ok || !kind.chars().all(|c| c.is_ascii_alphanumeric() || c == '.') {
            return Err(err(ErrorCategory::Validation, "LocalNameInvalid", format!("`{physical}` is not a usable local resource name")));
        }
        Ok(self.dir.join(kind).join(physical))
    }

    fn read_record(dir: &Path) -> DriverResult<Option<Record>> {
        let path = dir.join("resource.json");
        match std::fs::read(&path) {
            Ok(bytes) => {
                let r: Record = serde_json::from_slice(&bytes)
                    .map_err(|e| err(ErrorCategory::Validation, "LocalRecordInvalid", format!("{}: {e}", path.display())))?;
                if r.format != RECORD_FORMAT {
                    return Err(err(ErrorCategory::Validation, "LocalRecordInvalid", format!("{}: unknown format `{}`", path.display(), r.format)));
                }
                Ok(Some(r))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_err("read", &path, e)),
        }
    }

    fn write_record(dir: &Path, record: &Record) -> DriverResult<()> {
        private_dir(dir)?;
        let path = dir.join("resource.json");
        let bytes = serde_json::to_vec_pretty(record).map_err(|e| err(ErrorCategory::Validation, "LocalRecordInvalid", e.to_string()))?;
        let tmp = dir.join("resource.json.tmp");
        write_private_file(&tmp, &bytes)?;
        std::fs::rename(&tmp, &path).map_err(|e| io_err("write", &path, e))
    }

    fn observed(record: &Record, ctx: &Ctx, identity: &Identity, attributes: Attributes) -> Observed {
        let o = &ctx.ownership;
        let ours = owner_hash(&o.project, &o.environment, &o.logical_id);
        let identity = Identity { kind: identity.kind.clone(), physical_name: record.physical_name.clone(), native_ids: Default::default() };
        if record.owner_hash == ours {
            Observed::Owned { identity, properties: record.properties.clone(), attributes, members: Vec::new() }
        } else {
            Observed::Unowned { identity, properties: record.properties.clone(), attributes, owner: Some(record.ownership.clone()) }
        }
    }

    async fn reconcile_sql(&self, desired: &Desired, ctx: &Ctx, dir: &Path, prior: Option<Record>) -> DriverResult<Reconciled> {
        let major = engine_major(&desired.properties)?;
        let tools = postgres_tools(major)?;
        let mut steps = Vec::new();
        let database = database_name(&desired.identity.physical_name);
        let mut port = prior.as_ref().and_then(|r| r.postgres.as_ref()).map(|p| p.port).unwrap_or(0);
        if let Some(p) = prior.as_ref().and_then(|r| r.postgres.as_ref()).filter(|p| p.major != major) {
            return Err(err(
                ErrorCategory::Validation,
                "LocalEngineChanged",
                format!("{} holds PostgreSQL {} data; a different major needs a new instance", desired.identity.physical_name, p.major),
            ));
        }
        let data = dir.join("data");
        private_dir(dir)?;
        if !data.join("PG_VERSION").is_file() {
            initdb(&tools, &data, &dir.join("postgres.log")).await?;
            steps.push(Step { call: "postgres:initdb".into(), outcome: "applied".into() });
        }
        let running = running_pid(&data).is_some();
        if !running && (port == 0 || !port_free(port)) {
            port = free_port()?;
        }
        // Record first, so a crash after start still leaves a findable server.
        let record = Record {
            format: RECORD_FORMAT.into(),
            kind: ResourceKind::SqlDatabase,
            physical_name: desired.identity.physical_name.clone(),
            owner_hash: owner_hash(&ctx.ownership.project, &ctx.ownership.environment, &ctx.ownership.logical_id),
            ownership: ctx.ownership.clone(),
            properties: desired.properties.clone(),
            postgres: Some(PgRecord { major, port, database: database.clone() }),
            port: None,
        };
        Self::write_record(dir, &record)?;
        if !running {
            start_postgres(&tools, &data, port, &dir.join("postgres.log")).await?;
            steps.push(Step { call: "postgres:start".into(), outcome: "applied".into() });
        } else {
            port = running_port(&data).unwrap_or(port);
        }
        let session = connect(dir, port, "postgres").await?;
        let exists = session
            .query(&format!("SELECT 1 FROM pg_database WHERE datname = '{database}'"))
            .await
            .map_err(|e| err(ErrorCategory::Transient, "LocalQuery", e.to_string()))?;
        if exists.rows.is_empty() {
            session
                .execute(&format!("CREATE DATABASE \"{database}\""))
                .await
                .map_err(|e| err(ErrorCategory::Transient, "LocalQuery", e.to_string()))?;
            steps.push(Step { call: "postgres:createDatabase".into(), outcome: "applied".into() });
        }
        if record.postgres.as_ref().map(|p| p.port) != Some(port) {
            let mut r = record.clone();
            r.postgres = Some(PgRecord { major, port, database: database.clone() });
            Self::write_record(dir, &r)?;
        }
        Ok(Reconciled {
            identity: Identity { kind: ResourceKind::SqlDatabase.as_str().into(), physical_name: desired.identity.physical_name.clone(), native_ids: Default::default() },
            properties: desired.properties.clone(),
            attributes: sql_attributes(&desired.identity.physical_name, &database, port),
            steps,
            service_grants: Vec::new(),
            members: Vec::new(),
        })
    }
}

impl Driver for LocalDriver {
    fn provider(&self) -> ProviderKind {
        ProviderKind::Local
    }

    fn kinds(&self) -> &[ResourceKind] {
        LOCAL_KINDS
    }

    /// IF10 CLI10-B: local workload slots ([`super::infra_sandbox_local::LocalSlots`]),
    /// so a workload row rolls out and `axiom infra rollback` works in the sandbox.
    fn rollout_ops(&self, ctx: &Ctx, identity: &Identity, desired: &Properties) -> Option<Box<dyn infra_model::rollout::RolloutOps>> {
        if ctx.mode != Mode::Emulated {
            return None;
        }
        let dir = self.resource_dir(ResourceKind::Workload.as_str(), &identity.physical_name).ok()?;
        Some(Box::new(super::infra_sandbox_local::LocalSlots { file: dir.join("slots.json"), min_healthy: super::infra_sandbox_local::min_instances(desired) }))
    }

    fn diff(&self, ctx: &Ctx, kind: ResourceKind, prior: &Properties, desired: &Properties) -> DriverResult<Diff> {
        emulated_only(ctx)?;
        supported(kind)?;
        let changed: Vec<String> = prior
            .keys()
            .chain(desired.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|k| prior.get(*k) != desired.get(*k))
            .cloned()
            .collect();
        if changed.is_empty() {
            return Ok(Diff::Noop);
        }
        // A different engine needs a new data folder: a new instance, so a
        // new physical name and folder; the old one goes afterwards.
        if kind == ResourceKind::SqlDatabase && changed.iter().any(|k| k == "engine") {
            return Ok(Diff::Replace { changed, delete_first: false });
        }
        Ok(Diff::Update { changed })
    }

    fn read<'life0, 'life1, 'life2, 'async_trait>(&'life0 self, ctx: &'life1 Ctx, identity: &'life2 Identity) -> Fut<'async_trait, Observed>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            emulated_only(ctx)?;
            let dir = self.resource_dir(&identity.kind, &identity.physical_name)?;
            let Some(record) = Self::read_record(&dir)? else { return Ok(Observed::Absent) };
            let attributes = match &record.postgres {
                Some(pg) => sql_attributes(&record.physical_name, &pg.database, running_port(&dir.join("data")).unwrap_or(pg.port)),
                None => {
                    let mut a = record_attributes(record.kind, &record.physical_name, &record.properties);
                    if let Some(port) = record.port {
                        a.extend(super::infra_sandbox_local::stand_in_attributes(record.kind, &record.physical_name, port));
                    }
                    a
                }
            };
            Ok(Self::observed(&record, ctx, identity, attributes))
        })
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
        Box::pin(async move {
            emulated_only(ctx)?;
            supported(desired.kind)?;
            if matches!(observed, Observed::Unowned { .. }) && desired.adoption.is_none() {
                return Err(err(
                    ErrorCategory::AlreadyExists,
                    "LocalResourceUnowned",
                    format!("{} already exists locally for another owner", desired.identity.physical_name),
                ));
            }
            let dir = self.resource_dir(desired.kind.as_str(), &desired.identity.physical_name)?;
            let prior = Self::read_record(&dir)?;
            match desired.kind {
                ResourceKind::SqlDatabase => self.reconcile_sql(desired, ctx, &dir, prior).await,
                // IF10 CLI10-B: the sandbox migration runner (localEngine).
                ResourceKind::Migration => {
                    let db_id = infra_engine::migration::database_of(&ctx.ownership.logical_id).unwrap_or_default();
                    let db = self.local_database(ctx, &db_id)?;
                    self.record_migration(ctx, desired, &dir, &db).await
                }
                _ => {
                    // IF10 CLI10-B: a stand-in (site, local issuer) keeps one loopback port.
                    let stand_in = super::infra_sandbox_local::STAND_IN_KINDS.contains(&desired.kind);
                    let port = match prior.as_ref().and_then(|p| p.port) {
                        Some(p) => Some(p),
                        None if stand_in => Some(free_port()?),
                        None => None,
                    };
                    let record = Record {
                        format: RECORD_FORMAT.into(),
                        kind: desired.kind,
                        physical_name: desired.identity.physical_name.clone(),
                        owner_hash: owner_hash(&ctx.ownership.project, &ctx.ownership.environment, &ctx.ownership.logical_id),
                        ownership: ctx.ownership.clone(),
                        properties: desired.properties.clone(),
                        postgres: None,
                        port,
                    };
                    let changed = prior.as_ref().is_none_or(|p| p.properties != record.properties || p.owner_hash != record.owner_hash || p.port != record.port);
                    if changed {
                        Self::write_record(&dir, &record)?;
                    }
                    let mut attributes = record_attributes(desired.kind, &desired.identity.physical_name, &desired.properties);
                    if let Some(port) = port {
                        attributes.extend(super::infra_sandbox_local::stand_in_attributes(desired.kind, &desired.identity.physical_name, port));
                    }
                    Ok(Reconciled {
                        identity: Identity { kind: desired.kind.as_str().into(), physical_name: record.physical_name.clone(), native_ids: Default::default() },
                        properties: record.properties,
                        attributes,
                        steps: vec![Step {
                            call: if SUBSTITUTED_KINDS.contains(&desired.kind) || stand_in { format!("local:substitute:{}", desired.kind) } else { "local:recordWorkload".into() },
                            outcome: if changed { "applied" } else { "skipped" }.into(),
                        }],
                        service_grants: Vec::new(),
                        members: Vec::new(),
                    })
                }
            }
        })
    }

    fn delete<'life0, 'life1, 'life2, 'async_trait>(&'life0 self, ctx: &'life1 Ctx, identity: &'life2 Identity, removal: DeleteRemoval) -> Fut<'async_trait, Deleted>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            emulated_only(ctx)?;
            let dir = self.resource_dir(&identity.kind, &identity.physical_name)?;
            if !dir.exists() {
                return Ok(Deleted::Gone);
            }
            // Either way no server keeps running for a row the engine drops.
            stop_postgres(&dir.join("data")).await?;
            match removal {
                DeleteRemoval::Retain => Ok(Deleted::Retained),
                DeleteRemoval::Destroy => {
                    std::fs::remove_dir_all(&dir).map_err(|e| io_err("remove", &dir, e))?;
                    Ok(Deleted::Gone)
                }
            }
        })
    }

    fn list<'life0, 'life1, 'life2, 'async_trait>(&'life0 self, ctx: &'life1 Ctx, scope: &'life2 ListScope, _cursor: Option<String>) -> Fut<'async_trait, ListPage>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            emulated_only(ctx)?;
            Ok(ListPage { items: self.scan(scope)?.into_iter().map(|(_, item)| item).collect(), cursor: None })
        })
    }

    fn probe<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        ctx: &'life1 Ctx,
        identity: &'life2 Identity,
        _attributes: &'life3 Attributes,
    ) -> Fut<'async_trait, Probe>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            emulated_only(ctx)?;
            let dir = self.resource_dir(&identity.kind, &identity.physical_name)?;
            let Some(record) = Self::read_record(&dir)? else {
                return Ok(Probe::Unhealthy { reason: format!("{} does not exist locally", identity.physical_name) });
            };
            let Some(pg) = record.postgres else { return Ok(Probe::NotApplicable) };
            let Some(port) = running_port(&dir.join("data")) else {
                return Ok(Probe::Unhealthy { reason: "the local PostgreSQL server is not running; run `axiom infra apply` again".into() });
            };
            let session = match connect(&dir, port, &pg.database).await {
                Ok(s) => s,
                Err(e) => return Ok(Probe::Unhealthy { reason: e.message }),
            };
            match session.query("SELECT 1").await {
                Ok(rows) if rows.rows.first().and_then(|r| r.first()).and_then(|v| v.as_deref()) == Some("1") => Ok(Probe::Healthy),
                Ok(_) => Ok(Probe::Unhealthy { reason: "SELECT 1 returned no row".into() }),
                Err(e) => Ok(Probe::Unhealthy { reason: e.to_string() }),
            }
        })
    }
}

impl LocalDriver {
    /// Every local resource whose ownership matches `scope`, with its folder.
    fn scan(&self, scope: &ListScope) -> DriverResult<Vec<(PathBuf, ListItem)>> {
        let mut out = Vec::new();
        let kinds = match std::fs::read_dir(&self.dir) {
            Ok(k) => k,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(io_err("list", &self.dir, e)),
        };
        for kind in kinds.flatten() {
            let Ok(entries) = std::fs::read_dir(kind.path()) else { continue };
            for entry in entries.flatten() {
                let dir = entry.path();
                let Ok(Some(r)) = Self::read_record(&dir) else { continue };
                if r.ownership.project != scope.project
                    || scope.environment.as_ref().is_some_and(|e| e != &r.ownership.environment)
                    || scope.kind.is_some_and(|k| k != r.kind)
                {
                    continue;
                }
                let identity = Identity { kind: r.kind.as_str().into(), physical_name: r.physical_name.clone(), native_ids: Default::default() };
                out.push((dir, ListItem { identity, ownership: r.ownership }));
            }
        }
        out.sort_by(|a, b| a.1.identity.cmp(&b.1.identity));
        Ok(out)
    }
}

fn emulated_only(ctx: &Ctx) -> DriverResult<()> {
    if ctx.mode != Mode::Emulated {
        return Err(err(ErrorCategory::Validation, "LocalLiveRefused", "local resources exist only in emulated environments"));
    }
    Ok(())
}

fn supported(kind: ResourceKind) -> DriverResult<()> {
    if LOCAL_KINDS.contains(&kind)
        || LOCAL_ENGINE_KINDS.contains(&kind)
        || SUBSTITUTED_KINDS.contains(&kind)
        || super::infra_sandbox_local::STAND_IN_KINDS.contains(&kind)
    {
        Ok(())
    } else {
        Err(err(ErrorCategory::Unsupported, "LocalKindUnsupported", format!("the local provider does not realise {kind}")))
    }
}

/// PostgreSQL major from `engine: SqlEngine.postgresNN`.
fn engine_major(p: &Properties) -> DriverResult<u16> {
    let Some(v) = p.get("engine") else { return Ok(DEFAULT_MAJOR) };
    let text = match v {
        TypedValue::Enum(s) | TypedValue::String(s) => s.as_str(),
        _ => "",
    };
    let word = text.rsplit('.').next().unwrap_or(text);
    word.strip_prefix("postgres").and_then(|d| d.parse::<u16>().ok()).ok_or_else(|| {
        err(ErrorCategory::Unsupported, "LocalEngineUnsupported", format!("the local database realises PostgreSQL only, not `{text}`"))
    })
}

/// Database name inside the server: the physical name, lower case, `_` for
/// `-`, at most 63 bytes.
fn database_name(physical: &str) -> String {
    let mut s: String = physical.chars().map(|c| if c == '-' { '_' } else { c.to_ascii_lowercase() }).collect();
    s.truncate(63);
    s
}

/// A local database's attributes. `credential` (IF10 CLI10-A) is the name of
/// the local server's credential, kept in its data folder, never a value: a
/// `migration.<db>` row references it, as it references the RDS-managed
/// secret ARN or the Secret Manager secret on a cloud.
fn sql_attributes(physical: &str, database: &str, port: u16) -> Attributes {
    Attributes::from([
        ("credential".to_owned(), TypedValue::String(format!("local:{physical}"))),
        ("databaseName".to_owned(), TypedValue::String(database.to_owned())),
        ("host".to_owned(), TypedValue::String(HOST.to_owned())),
        ("id".to_owned(), TypedValue::String(physical.to_owned())),
        ("port".to_owned(), TypedValue::Int(port.to_string())),
    ])
}

fn workload_attributes(physical: &str) -> Attributes {
    Attributes::from([("id".to_owned(), TypedValue::String(physical.to_owned()))])
}

/// Attributes of a recorded (non-database) row. Substituted kinds
/// (L9-SBX-1) carry what their dependents read from the cloud drivers'
/// rows, pointing at loopback: an ingress's `address` (a hostname's
/// `target`), a certificate's `arn`/`certificateMap` (the ingress's
/// `certificate`) and `validationStatus: issued`.
fn record_attributes(kind: ResourceKind, physical: &str, properties: &Properties) -> Attributes {
    let s = |v: &str| TypedValue::String(v.to_owned());
    let mut a = workload_attributes(physical);
    match kind {
        ResourceKind::Ingress => {
            let first_host = match properties.get("hostnames") {
                Some(TypedValue::List(items)) => items.iter().find_map(|v| match v {
                    TypedValue::String(h) if !h.is_empty() => Some(h.clone()),
                    _ => None,
                }),
                _ => None,
            };
            a.insert("address".into(), s(SUBSTITUTED_ADDRESS));
            a.insert("url".into(), s(&first_host.map_or_else(|| format!("http://{SUBSTITUTED_ADDRESS}"), |h| format!("https://{h}"))));
        }
        ResourceKind::Hostname => {
            if let Some(TypedValue::String(f)) = properties.get("fqdn") {
                a.insert("fqdn".into(), s(f));
            }
            a.insert("address".into(), s(SUBSTITUTED_ADDRESS));
        }
        ResourceKind::Certificate => {
            let id = format!("local-certificate:{physical}");
            a.insert("id".into(), s(&id));
            a.insert("arn".into(), s(&id));
            a.insert("certificateMap".into(), s(&id));
            a.insert(infra_engine::wait::VALIDATION_STATUS.into(), s(infra_engine::wait::STATUS_ISSUED));
        }
        // IF10 CLI10-B: the GCP ingress reads a workload's service `name`
        // (reachability `services`); the local slots answer to the row's name.
        ResourceKind::Workload => {
            a.insert("name".into(), s(physical));
        }
        _ => {}
    }
    a
}

// ---------------------------------------------------------------------------
// Routing for emulated cloud providers

/// A cloud driver whose local-engine kinds go to the local driver.
pub struct Routed {
    cloud: Arc<dyn Driver>,
    local: Arc<LocalDriver>,
    kinds: Vec<ResourceKind>,
}

impl Routed {
    /// `cloud` serving every kind except [`LOCAL_ENGINE_KINDS`] and
    /// [`SUBSTITUTED_KINDS`], which go to `local`.
    pub fn new(cloud: Arc<dyn Driver>, local: Arc<LocalDriver>) -> Self {
        let mut kinds: Vec<ResourceKind> = cloud.kinds().to_vec();
        let extra: Vec<ResourceKind> = LOCAL_ENGINE_KINDS
            .iter()
            .chain(SUBSTITUTED_KINDS)
            .chain(super::infra_sandbox_local::STAND_IN_KINDS)
            .copied()
            .filter(|k| !kinds.contains(k))
            .collect();
        kinds.extend(extra);
        Self { cloud, local, kinds }
    }

    fn pick_kind(&self, kind: ResourceKind) -> &dyn Driver {
        if LOCAL_ENGINE_KINDS.contains(&kind) || SUBSTITUTED_KINDS.contains(&kind) || kind == ResourceKind::Site {
            self.local.as_ref()
        } else {
            self.cloud.as_ref()
        }
    }

    /// IF10 CLI10-B: `site` (`localSiteServer`) on both clouds, and a user
    /// identity on `gcp` (`localIssuer`), go to the local driver too; a
    /// derived workload identity stays on the cloud driver.
    fn pick_for(&self, ctx: &Ctx, kind: ResourceKind) -> &dyn Driver {
        if super::infra_sandbox_local::is_local_issuer(self.cloud.provider(), kind, &ctx.ownership.logical_id) {
            return self.local.as_ref();
        }
        self.pick_kind(kind)
    }

    fn pick(&self, ctx: &Ctx, kind_word: &str) -> &dyn Driver {
        match kind_word.parse::<ResourceKind>() {
            Ok(k) => self.pick_for(ctx, k),
            Err(_) => self.cloud.as_ref(),
        }
    }
}

impl Driver for Routed {
    fn provider(&self) -> ProviderKind {
        self.cloud.provider()
    }

    /// The rollout of the driver that serves workloads here (IF10): the
    /// local engine's workload slots in an emulated environment (CLI10-B).
    fn rollout_ops(&self, ctx: &Ctx, identity: &Identity, desired: &Properties) -> Option<Box<dyn infra_model::rollout::RolloutOps>> {
        self.pick_kind(ResourceKind::Workload).rollout_ops(ctx, identity, desired)
    }

    fn kinds(&self) -> &[ResourceKind] {
        &self.kinds
    }

    fn diff(&self, ctx: &Ctx, kind: ResourceKind, prior: &Properties, desired: &Properties) -> DriverResult<Diff> {
        self.pick_for(ctx, kind).diff(ctx, kind, prior, desired)
    }

    fn read<'life0, 'life1, 'life2, 'async_trait>(&'life0 self, ctx: &'life1 Ctx, identity: &'life2 Identity) -> Fut<'async_trait, Observed>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        self.pick(ctx, &identity.kind).read(ctx, identity)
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
        self.pick_for(ctx, desired.kind).reconcile(ctx, desired, observed)
    }

    fn delete<'life0, 'life1, 'life2, 'async_trait>(&'life0 self, ctx: &'life1 Ctx, identity: &'life2 Identity, removal: DeleteRemoval) -> Fut<'async_trait, Deleted>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        self.pick(ctx, &identity.kind).delete(ctx, identity, removal)
    }

    fn list<'life0, 'life1, 'life2, 'async_trait>(&'life0 self, ctx: &'life1 Ctx, scope: &'life2 ListScope, cursor: Option<String>) -> Fut<'async_trait, ListPage>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        match scope.kind {
            // IF14 (DC14-7): an instance's destroy lists every kind the
            // binding serves. A kind the sandbox's emulator cannot serve
            // (GCP collections on floci-gcp, L9) is refused at plan time
            // (`check_classes`), so no instance resource of it can exist
            // there: its listing is empty rather than an error.
            Some(k) if ctx.mode == Mode::Emulated => {
                let inner = self.pick_kind(k).list(ctx, scope, cursor);
                Box::pin(async move {
                    match inner.await {
                        Err(e) if e.category == ErrorCategory::Unsupported => Ok(ListPage { items: Vec::new(), cursor: None }),
                        other => other,
                    }
                })
            }
            Some(k) => self.pick_kind(k).list(ctx, scope, cursor),
            None => self.cloud.list(ctx, scope, cursor),
        }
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
        self.pick(ctx, &identity.kind).probe(ctx, identity, attributes)
    }

    /// IF17 SP-7 (INT17): vendor-returned secrets come from the cloud side;
    /// the local engine (SQL databases) never returns one.
    fn take_secret_output(&self, ownership: &Ownership) -> Option<infra_model::sink::SecretOutput> {
        self.cloud.take_secret_output(ownership).or_else(|| self.local.take_secret_output(ownership))
    }

    /// IF17 SP-7 (INT17): `secret` rows are served by the cloud driver, so
    /// its secret-version writer is the sink.
    fn secret_sink(&self) -> Option<&dyn infra_model::sink::SecretSink> {
        self.cloud.secret_sink()
    }

    fn render_reachability(&self, kind: ResourceKind, old: &TypedValue, new: &TypedValue) -> DriverResult<Option<Vec<infra_model::change::Reachability>>> {
        self.cloud.render_reachability(kind, old, new)
    }

    fn foreign_identity(&self, ctx: &Ctx, kind: ResourceKind, physical_name: &str, declared: &Properties) -> Identity {
        self.pick_for(ctx, kind).foreign_identity(ctx, kind, physical_name, declared)
    }

    fn serves_workload_identities(&self) -> bool {
        self.cloud.serves_workload_identities()
    }

    fn serves_functions(&self) -> bool {
        self.cloud.serves_functions()
    }
}

/// Does every resource of `provider` in `plan` run on the local engine (so
/// the provider needs no cloud emulator)?
pub fn provider_is_local_only(plan: &infra_model::plan::Plan, provider: &str) -> bool {
    let mut any = false;
    for r in plan.resources.iter().filter(|r| r.provider == provider) {
        if !LOCAL_ENGINE_KINDS.contains(&r.kind) {
            return false;
        }
        any = true;
    }
    any
}

// ---------------------------------------------------------------------------
// After apply: probes and cleanup

/// Probe every ready row bound to a local driver (directly or routed); one
/// JSON entry per probed row. Used when no sandbox fidelity report runs.
pub async fn probe_rows(target: &Target, namespace: &str, env_key: &str, state: &State) -> Vec<Value> {
    let mut out = Vec::new();
    for row in &state.resources {
        let local = row.provider_kind == ProviderKind::Local || LOCAL_ENGINE_KINDS.contains(&row.kind);
        if !local {
            continue;
        }
        let Ok(b) = target.binding(&row.provider) else { continue };
        let ctx = target.ctx(b, Mode::Emulated, ownership(namespace, env_key, &row.id, &row.instance_id));
        let result = if row.status != ResourceStatus::Ready {
            json!({"probe": "notRun", "reason": format!("row is {}", row.status.as_str())})
        } else {
            match b.driver.probe(&ctx, &row_identity(row), &row_attributes(row)).await {
                Ok(Probe::Healthy) => json!({"probe": "passed"}),
                Ok(Probe::NotApplicable) => json!({"probe": "notRun"}),
                Ok(Probe::Unhealthy { reason }) => json!({"probe": "failed", "reason": reason}),
                Err(e) => json!({"probe": "failed", "reason": e.to_string()}),
            }
        };
        let mut entry = json!({"resource": row.id, "kind": row.kind.as_str()});
        merge_into(&mut entry, result);
        out.push(entry);
    }
    out
}

fn merge_into(o: &mut Value, extra: Value) {
    if let (Some(a), Value::Object(b)) = (o.as_object_mut(), extra) {
        a.extend(b);
    }
}

/// Stop the server of every local resource of this environment that has no
/// state row any more (a retained resource after `destroy`, or one removed
/// with `removal: retain`). Data folders stay. Returns the physical names
/// stopped.
pub async fn stop_unlisted(project_root: &Path, namespace: &str, env_key: &str, state: Option<&State>) -> DriverResult<Vec<String>> {
    let driver = LocalDriver::new(project_root);
    let keep: BTreeSet<&str> = state.map(|s| s.resources.iter().map(|r| r.physical_name.as_str()).collect()).unwrap_or_default();
    let scope = ListScope { project: namespace.to_owned(), environment: Some(env_key.to_owned()), kind: Some(ResourceKind::SqlDatabase) };
    let mut stopped = Vec::new();
    for (dir, item) in driver.scan(&scope)? {
        if keep.contains(item.identity.physical_name.as_str()) {
            continue;
        }
        if stop_postgres(&dir.join("data")).await? {
            stopped.push(item.identity.physical_name);
        }
    }
    Ok(stopped)
}

/// Start the server of every `sqlDatabase` row of `state` that is not
/// running (after `sandbox down`, a reboot or a killed server), on its
/// recorded port when that is free, else on a new one (the record follows).
/// Returns `(physical name, port, port changed)` per server started.
pub async fn start_listed(project_root: &Path, state: &State) -> DriverResult<Vec<(String, u16, bool)>> {
    let driver = LocalDriver::new(project_root);
    let mut started = Vec::new();
    for row in state.resources.iter().filter(|r| r.kind == ResourceKind::SqlDatabase) {
        let dir = driver.resource_dir(ResourceKind::SqlDatabase.as_str(), &row.physical_name)?;
        let Some(mut record) = LocalDriver::read_record(&dir)? else { continue };
        let Some(pg) = record.postgres.clone() else { continue };
        let data = dir.join("data");
        if running_pid(&data).is_some() || !data.join("PG_VERSION").is_file() {
            continue;
        }
        let tools = postgres_tools(pg.major)?;
        let port = if pg.port != 0 && port_free(pg.port) { pg.port } else { free_port()? };
        if port != pg.port {
            record.postgres = Some(PgRecord { port, ..pg.clone() });
            LocalDriver::write_record(&dir, &record)?;
        }
        start_postgres(&tools, &data, port, &dir.join("postgres.log")).await?;
        // Accepting TCP is not accepting sessions ("the database system is
        // starting up"): wait for a real one before callers connect.
        connect(&dir, port, &pg.database).await?;
        started.push((row.physical_name.clone(), port, port != pg.port));
    }
    Ok(started)
}

/// Stop every local server of environment `env_key` in this project (data
/// kept): `axiom infra sandbox down` and `destroy` leave no process.
/// Returns the physical names stopped.
pub async fn stop_environment(project_root: &Path, env_key: &str) -> DriverResult<Vec<String>> {
    let driver = LocalDriver::new(project_root);
    let mut stopped = Vec::new();
    let kinds = match std::fs::read_dir(driver.dir.join(ResourceKind::SqlDatabase.as_str())) {
        Ok(k) => k,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(stopped),
        Err(e) => return Err(io_err("list", &driver.dir, e)),
    };
    for entry in kinds.flatten() {
        let dir = entry.path();
        let Ok(Some(r)) = LocalDriver::read_record(&dir) else { continue };
        if r.ownership.environment != env_key {
            continue;
        }
        if stop_postgres(&dir.join("data")).await? {
            stopped.push(r.physical_name);
        }
    }
    stopped.sort();
    Ok(stopped)
}

/// Connection fields for database `database` on a local server: the
/// superuser over loopback, trust authentication, no TLS.
pub fn connection_args(port: u16, database: &str) -> ConnectionArgs {
    ConnectionArgs {
        host: Some(HOST.into()),
        port: Some(port),
        database: Some(database.into()),
        username: Some(SUPERUSER.into()),
        ssl_mode: Some("disable".into()),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// PostgreSQL processes

/// The folder holding `initdb` and `postgres` of `major`. Same search order
/// as the database validator: managed engines, then the environment's
/// `AXIOM_DATABASE_POSTGRES_BIN`/`PG_BIN`, `pg_config`, the usual package
/// locations, then `PATH`.
pub(super) fn postgres_tools(major: u16) -> DriverResult<PathBuf> {
    // `true`: a managed engine folder, whose `runtime.axiom` manifest must
    // be present and match (same rule as the database validator).
    let mut paths: Vec<(PathBuf, bool)> = Vec::new();
    if let Some(base) = std::env::var_os("AXIOM_DATABASE_ENGINE_DIR") {
        paths.push((PathBuf::from(base).join(format!("postgres/{major}/bin")), true));
    }
    if let Some(parent) = std::env::current_exe().ok().as_deref().and_then(Path::parent) {
        paths.push((parent.join(format!("engines/postgres/{major}/bin")), true));
        paths.push((parent.join(format!("../share/axiom/engines/postgres/{major}/bin")), true));
    }
    if let Some(home) = std::env::var_os("HOME") {
        paths.push((PathBuf::from(home).join(format!(".axiom/engines/postgres/{major}/bin")), true));
    }
    for name in ["AXIOM_DATABASE_POSTGRES_BIN", "PG_BIN"] {
        if let Some(p) = std::env::var_os(name) {
            paths.push((PathBuf::from(p), false));
        }
    }
    paths.extend(
        [
            format!("/opt/homebrew/opt/postgresql@{major}/bin"),
            format!("/usr/local/opt/postgresql@{major}/bin"),
            format!("/usr/lib/postgresql/{major}/bin"),
        ]
        .into_iter()
        .map(|p| (PathBuf::from(p), false)),
    );
    if let Some(o) = std::process::Command::new("pg_config").arg("--bindir").output().ok().filter(|o| o.status.success()) {
        paths.push((PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()), false));
    }
    if let Some(value) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&value).map(|p| (p, false)));
    }
    for (path, managed) in paths {
        if !path.join("initdb").is_file() || !path.join("postgres").is_file() {
            continue;
        }
        verify_runtime_manifest(&path, major, managed)?;
        let found = std::process::Command::new(path.join("postgres"))
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success() && postgres_major(&String::from_utf8_lossy(&o.stdout)) == Some(major));
        if found {
            return Ok(path);
        }
    }
    Err(err(
        ErrorCategory::Unsupported,
        "LocalPostgresUnavailable",
        format!("PostgreSQL {major} is not installed; install the Axiom database engine or PostgreSQL {major}, or set AXIOM_DATABASE_POSTGRES_BIN"),
    ))
}

/// The managed-engine integrity check of the database validator
/// (axiom-database `developer/validation.rs`, `ADB1106`): `<bin>/../runtime.axiom`
/// is required in a managed folder and checked wherever it exists — format
/// `axiom-postgres-runtime/v1`, the same major, hashes for `bin/initdb` and
/// `bin/postgres`, and every listed file matching its digest.
fn verify_runtime_manifest(bin: &Path, major: u16, managed: bool) -> DriverResult<()> {
    let refuse = |m: &str| err(ErrorCategory::Validation, "LocalPostgresIntegrity", format!("{}: {m}; reinstall the Axiom database engine", bin.display()));
    let root = bin.parent().unwrap_or(Path::new("."));
    let manifest = root.join("runtime.axiom");
    if !manifest.is_file() {
        return if managed { Err(refuse("the managed engine manifest is missing")) } else { Ok(()) };
    }
    let bytes = std::fs::read(&manifest).map_err(|_| refuse("the managed engine manifest is unreadable"))?;
    if bytes.len() > 1_048_576 {
        return Err(refuse("the managed engine manifest is too large"));
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| refuse("the managed engine manifest is invalid"))?;
    if value["format"] != "axiom-postgres-runtime/v1" {
        return Err(refuse("the managed engine manifest has an unsupported format"));
    }
    if value["version"].as_str().and_then(|v| v.split('.').next()) != Some(major.to_string().as_str())
        || value["files"]["bin/initdb"].as_str().is_none()
        || value["files"]["bin/postgres"].as_str().is_none()
    {
        return Err(refuse("the managed engine manifest lacks the version or executable hashes"));
    }
    let files = value["files"].as_object().ok_or_else(|| refuse("the managed engine manifest lists no file hashes"))?;
    for (name, hash) in files {
        if !acore::database::project::validate_path(name) {
            return Err(refuse("the managed engine manifest lists an invalid path"));
        }
        let asset = std::fs::read(root.join(name)).map_err(|_| refuse("a managed engine file is missing"))?;
        if hash.as_str() != Some(axiom_database::digest(&asset).as_str()) {
            return Err(refuse("a managed engine file does not match its hash"));
        }
    }
    Ok(())
}

/// `postgres (PostgreSQL) 17.11 (Homebrew)` → 17.
fn postgres_major(output: &str) -> Option<u16> {
    let mut words = output.split_whitespace();
    words.find(|w| *w == "(PostgreSQL)")?;
    words.next()?.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

pub(super) fn private_dir(dir: &Path) -> DriverResult<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir).map_err(|e| io_err("create", dir, e))
}

pub(super) fn write_private_file(path: &Path, bytes: &[u8]) -> DriverResult<()> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(path).map_err(|e| io_err("write", path, e))?;
    std::io::Write::write_all(&mut f, bytes).map_err(|e| io_err("write", path, e))
}

fn log_file(path: &Path) -> DriverResult<std::fs::File> {
    std::fs::OpenOptions::new().create(true).append(true).open(path).map_err(|e| io_err("open", path, e))
}

fn log_tail(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().rev().take(4).collect();
    lines.into_iter().rev().collect::<Vec<_>>().join(" | ")
}

async fn initdb(tools: &Path, data: &Path, log: &Path) -> DriverResult<()> {
    let out = log_file(log)?;
    let errf = out.try_clone().map_err(|e| io_err("open", log, e))?;
    // The C locale whatever the caller's environment holds: without one,
    // macOS's postmaster can abort ("became multithreaded during startup").
    let status = tokio::process::Command::new(tools.join("initdb"))
        .env("LC_ALL", "C")
        .args(["--auth=trust", "--encoding=UTF8", "--locale=C", "--no-sync"])
        .arg(format!("--username={SUPERUSER}"))
        .arg("-D")
        .arg(data)
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(errf)
        .status()
        .await
        .map_err(|e| err(ErrorCategory::Validation, "LocalPostgresInit", format!("initdb could not start: {e}")))?;
    if !status.success() {
        return Err(err(ErrorCategory::Validation, "LocalPostgresInit", format!("initdb failed: {}", log_tail(log))));
    }
    Ok(())
}

async fn start_postgres(tools: &Path, data: &Path, port: u16, log: &Path) -> DriverResult<()> {
    let out = log_file(log)?;
    let errf = out.try_clone().map_err(|e| io_err("open", log, e))?;
    let mut cmd = std::process::Command::new(tools.join("postgres"));
    cmd.env("LC_ALL", "C")
        .arg("-D")
        .arg(data)
        .args(["-h", HOST, "-p", &port.to_string(), "-c", "unix_socket_directories="])
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(errf);
    // Its own process group: the server outlives this command (`axiom run`
    // uses it) and a Ctrl-C here does not reach it; `delete` stops it.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn().map_err(|e| err(ErrorCategory::Validation, "LocalPostgresStart", format!("postgres could not start: {e}")))?;
    let start = Instant::now();
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(err(ErrorCategory::Validation, "LocalPostgresStart", format!("postgres exited ({status}): {}", log_tail(log))));
        }
        if postmaster_file_pid(data) == Some(child.id() as i32) && tokio::net::TcpStream::connect((HOST, port)).await.is_ok() {
            CHILDREN.lock().unwrap_or_else(|e| e.into_inner()).push(child);
            return Ok(());
        }
        if start.elapsed() > START_BUDGET {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err(ErrorCategory::Validation, "LocalPostgresStart", format!("postgres did not accept connections in time: {}", log_tail(log))));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// `(pid, port)` from `postmaster.pid` when that process is alive and serves
/// this data folder.
fn postmaster(data: &Path) -> Option<(i32, u16)> {
    let text = std::fs::read_to_string(data.join("postmaster.pid")).ok()?;
    let mut lines = text.lines();
    let pid: i32 = lines.next()?.trim().parse().ok()?;
    let dir = lines.next()?.trim();
    let _start = lines.next();
    let port: u16 = lines.next()?.trim().parse().ok()?;
    let same = Path::new(dir) == data || std::fs::canonicalize(dir).ok() == std::fs::canonicalize(data).ok();
    (same && pid > 0 && alive(pid)).then_some((pid, port))
}

fn postmaster_file_pid(data: &Path) -> Option<i32> {
    std::fs::read_to_string(data.join("postmaster.pid")).ok()?.lines().next()?.trim().parse().ok()
}

fn running_pid(data: &Path) -> Option<i32> {
    postmaster(data).map(|(p, _)| p)
}

fn running_port(data: &Path) -> Option<u16> {
    postmaster(data).map(|(_, p)| p)
}

/// Postmasters this process started and has not reaped yet. An exited child
/// is reaped here, so a zombie never counts as alive.
static CHILDREN: std::sync::Mutex<Vec<std::process::Child>> = std::sync::Mutex::new(Vec::new());

fn alive(pid: i32) -> bool {
    {
        let mut children = CHILDREN.lock().unwrap_or_else(|e| e.into_inner());
        let mut ours = None;
        children.retain_mut(|c| {
            let exited = !matches!(c.try_wait(), Ok(None));
            if i64::from(c.id()) == i64::from(pid) {
                ours = Some(!exited);
            }
            !exited
        });
        if let Some(running) = ours {
            return running;
        }
    }
    signal(pid, "0")
}

/// `kill -<sig> <pid>`; `true` when delivered.
fn signal(pid: i32, sig: &str) -> bool {
    if !cfg!(unix) || pid <= 0 {
        return false;
    }
    std::process::Command::new("/bin/kill")
        .args([format!("-{sig}"), pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Stop the server of `data` (SIGINT = fast shutdown, so the postmaster
/// releases its shared memory; SIGKILL after a grace). `true` when one was
/// running.
async fn stop_postgres(data: &Path) -> DriverResult<bool> {
    let Some(pid) = running_pid(data) else { return Ok(false) };
    signal(pid, "INT");
    let start = Instant::now();
    while alive(pid) {
        if start.elapsed() > STOP_GRACE {
            signal(pid, "KILL");
            tokio::time::sleep(Duration::from_millis(200)).await;
            if alive(pid) {
                return Err(err(ErrorCategory::Transient, "LocalPostgresStop", format!("the local PostgreSQL server (pid {pid}) did not stop")));
            }
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(true)
}

fn port_free(port: u16) -> bool {
    std::net::TcpListener::bind((HOST, port)).is_ok()
}

pub(super) fn free_port() -> DriverResult<u16> {
    let l = std::net::TcpListener::bind((HOST, 0)).map_err(|e| err(ErrorCategory::Transient, "LocalPort", format!("no free loopback port: {e}")))?;
    l.local_addr().map(|a| a.port()).map_err(|e| err(ErrorCategory::Transient, "LocalPort", e.to_string()))
}

/// A session on the local server, built by the development database path.
pub(super) async fn connect(dir: &Path, port: u16, database: &str) -> DriverResult<axiom_database::developer::Session> {
    connect_as(dir, port, database, None).await
}

/// [`connect`] as `user` (`None`: the local server's superuser).
pub(super) async fn connect_as(dir: &Path, port: u16, database: &str, user: Option<&str>) -> DriverResult<axiom_database::developer::Session> {
    let mut args = connection_args(port, database);
    if let Some(u) = user {
        args.username = Some(u.to_owned());
    }
    let connection = database_dev::resolve(&args, "postgresql", dir).map_err(|e| err(ErrorCategory::Validation, "LocalConnection", e.to_string()))?;
    let start = Instant::now();
    loop {
        match axiom_database::developer::connect(&connection, true).await {
            Ok(s) => return Ok(s),
            Err(e) if start.elapsed() > Duration::from_secs(10) => {
                return Err(err(ErrorCategory::Transient, "LocalConnection", format!("cannot connect to the local PostgreSQL server: {e}")));
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(project: &str, env: &str, lid: &str) -> Ctx {
        Ctx {
            provider: ProviderKind::Local,
            mode: Mode::Emulated,
            account: "local".into(),
            region: "local".into(),
            endpoint: None,
            ownership: Ownership { project: project.into(), environment: env.into(), logical_id: lid.into(), instance_id: "i-1".into() },
            deadline_ms: 60_000,
        }
    }

    /// A cloud driver whose `list` always fails with one category (INT14:
    /// the emulated "unsupported list is empty" rule must not hide other
    /// errors, or any error on a live binding).
    struct ListFails(ErrorCategory);

    impl Driver for ListFails {
        fn provider(&self) -> ProviderKind {
            ProviderKind::Gcp
        }
        fn kinds(&self) -> &[ResourceKind] {
            &[ResourceKind::Collection, ResourceKind::Bucket]
        }
        fn diff(&self, _: &Ctx, _: ResourceKind, _: &Properties, _: &Properties) -> DriverResult<Diff> {
            unreachable!("diff")
        }
        fn read<'l0, 'l1, 'l2, 'a>(&'l0 self, _: &'l1 Ctx, _: &'l2 Identity) -> Fut<'a, Observed>
        where
            'l0: 'a,
            'l1: 'a,
            'l2: 'a,
            Self: 'a,
        {
            unreachable!("read")
        }
        fn reconcile<'l0, 'l1, 'l2, 'a>(&'l0 self, _: &'l1 Ctx, _: &'l2 Desired, _: Observed) -> Fut<'a, Reconciled>
        where
            'l0: 'a,
            'l1: 'a,
            'l2: 'a,
            Self: 'a,
        {
            unreachable!("reconcile")
        }
        fn delete<'l0, 'l1, 'l2, 'a>(&'l0 self, _: &'l1 Ctx, _: &'l2 Identity, _: DeleteRemoval) -> Fut<'a, Deleted>
        where
            'l0: 'a,
            'l1: 'a,
            'l2: 'a,
            Self: 'a,
        {
            unreachable!("delete")
        }
        fn list<'l0, 'l1, 'l2, 'a>(&'l0 self, _: &'l1 Ctx, _: &'l2 ListScope, _: Option<String>) -> Fut<'a, ListPage>
        where
            'l0: 'a,
            'l1: 'a,
            'l2: 'a,
            Self: 'a,
        {
            let category = self.0;
            Box::pin(async move { Err(err(category, "StubList", "list failed")) })
        }
        fn probe<'l0, 'l1, 'l2, 'l3, 'a>(&'l0 self, _: &'l1 Ctx, _: &'l2 Identity, _: &'l3 Attributes) -> Fut<'a, Probe>
        where
            'l0: 'a,
            'l1: 'a,
            'l2: 'a,
            'l3: 'a,
            Self: 'a,
        {
            unreachable!("probe")
        }
    }

    #[tokio::test]
    async fn emulated_unsupported_list_is_empty_but_other_errors_surface() {
        let routed = |c| Routed::new(Arc::new(ListFails(c)), Arc::new(LocalDriver::new(Path::new("/nonexistent"))));
        let scope = |kind| ListScope { project: "p".into(), environment: Some("preview~pr-1".into()), kind };
        let mut emulated = ctx("p", "preview~pr-1", "collection.c");
        emulated.provider = ProviderKind::Gcp;
        let mut live = emulated.clone();
        live.mode = Mode::Live;

        // Emulated, a kind the emulator cannot serve: an empty last page.
        let page = routed(ErrorCategory::Unsupported).list(&emulated, &scope(Some(ResourceKind::Collection)), None).await.unwrap();
        assert!(page.items.is_empty() && page.cursor.is_none());
        // Emulated, any other failure still fails the list (and so the destroy).
        for c in [ErrorCategory::Transient, ErrorCategory::Unauthorized, ErrorCategory::NotFound, ErrorCategory::Validation] {
            let e = routed(c).list(&emulated, &scope(Some(ResourceKind::Collection)), None).await.unwrap_err();
            assert_eq!(e.category, c);
        }
        // Live: never masked, not even `unsupported`.
        for c in [ErrorCategory::Unsupported, ErrorCategory::Transient] {
            let e = routed(c).list(&live, &scope(Some(ResourceKind::Bucket)), None).await.unwrap_err();
            assert_eq!(e.category, c);
        }
        // A listing without a kind goes to the cloud driver unchanged.
        let e = routed(ErrorCategory::Unsupported).list(&emulated, &scope(None), None).await.unwrap_err();
        assert_eq!(e.category, ErrorCategory::Unsupported);
    }

    #[test]
    fn engine_major_and_names() {
        let p = Properties::from([("engine".to_owned(), TypedValue::Enum("SqlEngine.postgres17".into()))]);
        assert_eq!(engine_major(&p).unwrap(), 17);
        let p = Properties::from([("engine".to_owned(), TypedValue::Enum("SqlEngine.mysql8".into()))]);
        assert_eq!(engine_major(&p).unwrap_err().category, ErrorCategory::Unsupported);
        assert_eq!(database_name("Shop-main-dev-ab12cd"), "shop_main_dev_ab12cd");
        assert_eq!(postgres_major("postgres (PostgreSQL) 17.11 (Homebrew)"), Some(17));
    }

    #[test]
    fn diff_replaces_only_on_engine() {
        let d = LocalDriver::new(Path::new("/nonexistent"));
        let c = ctx("p", "dev", "sqlDatabase.main");
        let a = Properties::from([("engine".to_owned(), TypedValue::Enum("SqlEngine.postgres17".into())), ("size".to_owned(), TypedValue::Enum("SqlSize.small".into()))]);
        let mut b = a.clone();
        b.insert("size".into(), TypedValue::Enum("SqlSize.large".into()));
        assert_eq!(d.diff(&c, ResourceKind::SqlDatabase, &a, &a).unwrap(), Diff::Noop);
        assert_eq!(d.diff(&c, ResourceKind::SqlDatabase, &a, &b).unwrap(), Diff::Update { changed: vec!["size".into()] });
        b.insert("engine".into(), TypedValue::Enum("SqlEngine.postgres16".into()));
        assert!(matches!(d.diff(&c, ResourceKind::SqlDatabase, &a, &b).unwrap(), Diff::Replace { delete_first: false, .. }));
        assert_eq!(d.diff(&c, ResourceKind::Bucket, &a, &b).unwrap_err().category, ErrorCategory::Unsupported);
    }

    #[tokio::test]
    async fn live_calls_are_refused_and_names_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        let d = LocalDriver::new(dir.path());
        let mut c = ctx("p", "dev", "sqlDatabase.main");
        c.mode = Mode::Live;
        let id = Identity::planned(ResourceKind::SqlDatabase, "p-main-dev-abc");
        assert_eq!(d.read(&c, &id).await.unwrap_err().provider_code, "LocalLiveRefused");
        c.mode = Mode::Emulated;
        assert_eq!(d.read(&c, &id).await.unwrap(), Observed::Absent);
        let bad = Identity::planned(ResourceKind::SqlDatabase, "../escape");
        assert_eq!(d.read(&c, &bad).await.unwrap_err().provider_code, "LocalNameInvalid");
        assert!(!dir.path().join(".axiom").exists(), "reads write nothing");
    }

    #[tokio::test]
    async fn workload_rows_are_recorded_listed_and_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let d = LocalDriver::new(dir.path());
        let c = ctx("shop.infra", "dev", "workload.api");
        let desired = Desired {
            kind: ResourceKind::Workload,
            identity: Identity::planned(ResourceKind::Workload, "shop-api-dev-abc123"),
            properties: Properties::from([("backend".to_owned(), TypedValue::String("api".into()))]),
            removal: infra_model::enums::RemovalPolicy::Destroy,
            adoption: None,
            prior_status: None,
        };
        let r = d.reconcile(&c, &desired, Observed::Absent).await.unwrap();
        assert_eq!(r.applied_steps(), 1);
        let again = d.reconcile(&c, &desired, d.read(&c, &desired.identity).await.unwrap()).await.unwrap();
        assert_eq!(again.applied_steps(), 0, "a second reconcile changes nothing");
        assert!(matches!(d.read(&c, &desired.identity).await.unwrap(), Observed::Owned { .. }));
        let other = ctx("other.infra", "dev", "workload.api");
        assert!(matches!(d.read(&other, &desired.identity).await.unwrap(), Observed::Unowned { .. }));
        assert_eq!(d.reconcile(&other, &desired, Observed::Unowned { identity: desired.identity.clone(), properties: Default::default(), attributes: Default::default(), owner: None }).await.unwrap_err().category, ErrorCategory::AlreadyExists);
        let scope = ListScope { project: "shop.infra".into(), environment: Some("dev".into()), kind: None };
        assert_eq!(d.list(&c, &scope, None).await.unwrap().items.len(), 1);
        let scope = ListScope { project: "shop.infra".into(), environment: Some("prod".into()), kind: None };
        assert!(d.list(&c, &scope, None).await.unwrap().items.is_empty());
        assert_eq!(d.probe(&c, &desired.identity, &Attributes::new()).await.unwrap(), Probe::NotApplicable);
        assert_eq!(d.delete(&c, &desired.identity, DeleteRemoval::Destroy).await.unwrap(), Deleted::Gone);
        assert_eq!(d.read(&c, &desired.identity).await.unwrap(), Observed::Absent);
        assert_eq!(d.delete(&c, &desired.identity, DeleteRemoval::Destroy).await.unwrap(), Deleted::Gone, "idempotent");
    }

    /// A cloud driver that fails every call: the substituted kinds must never reach it.
    struct Refusing;
    fn refused<'a, T: Send + 'a>(what: &'static str) -> Fut<'a, T> {
        Box::pin(async move { Err(err(ErrorCategory::Validation, "CloudCalled", what)) })
    }
    impl Driver for Refusing {
        fn provider(&self) -> ProviderKind {
            ProviderKind::Aws
        }
        fn kinds(&self) -> &[ResourceKind] {
            &[ResourceKind::Bucket, ResourceKind::Ingress, ResourceKind::Hostname, ResourceKind::Certificate]
        }
        fn diff(&self, _: &Ctx, _: ResourceKind, _: &Properties, _: &Properties) -> DriverResult<Diff> {
            Err(err(ErrorCategory::Validation, "CloudCalled", "diff"))
        }
        fn read<'l0, 'l1, 'l2, 'a>(&'l0 self, _: &'l1 Ctx, _: &'l2 Identity) -> Fut<'a, Observed>
        where
            'l0: 'a,
            'l1: 'a,
            'l2: 'a,
            Self: 'a,
        {
            refused("read")
        }
        fn reconcile<'l0, 'l1, 'l2, 'a>(&'l0 self, _: &'l1 Ctx, _: &'l2 Desired, _: Observed) -> Fut<'a, Reconciled>
        where
            'l0: 'a,
            'l1: 'a,
            'l2: 'a,
            Self: 'a,
        {
            refused("reconcile")
        }
        fn delete<'l0, 'l1, 'l2, 'a>(&'l0 self, _: &'l1 Ctx, _: &'l2 Identity, _: DeleteRemoval) -> Fut<'a, Deleted>
        where
            'l0: 'a,
            'l1: 'a,
            'l2: 'a,
            Self: 'a,
        {
            refused("delete")
        }
        fn list<'l0, 'l1, 'l2, 'a>(&'l0 self, _: &'l1 Ctx, _: &'l2 ListScope, _: Option<String>) -> Fut<'a, ListPage>
        where
            'l0: 'a,
            'l1: 'a,
            'l2: 'a,
            Self: 'a,
        {
            refused("list")
        }
        fn probe<'l0, 'l1, 'l2, 'l3, 'a>(&'l0 self, _: &'l1 Ctx, _: &'l2 Identity, _: &'l3 Attributes) -> Fut<'a, Probe>
        where
            'l0: 'a,
            'l1: 'a,
            'l2: 'a,
            'l3: 'a,
            Self: 'a,
        {
            refused("probe")
        }
    }

    /// IF9 L9-SBX-1: in an emulated environment the AWS (and GCP) `ingress`,
    /// `hostname` and `certificate` rows never reach the cloud driver; they
    /// are recorded locally with loopback attributes, a certificate is issued
    /// at once, and a second reconcile changes nothing. Other kinds still go
    /// to the cloud driver.
    #[tokio::test]
    async fn substituted_kinds_never_reach_the_cloud_driver() {
        use infra_engine::wait::{certificate_status, CertificateStatus};
        let dir = tempfile::tempdir().unwrap();
        let routed = Routed::new(Arc::new(Refusing), Arc::new(LocalDriver::new(dir.path())));
        let s = |v: &str| TypedValue::String(v.into());
        let rows = [
            (ResourceKind::Certificate, "shop-edge-sandbox-ab12cd", Properties::from([("hostnames".to_owned(), TypedValue::List(vec![s("api.shop.example")]))])),
            (
                ResourceKind::Ingress,
                "shop-edge-sandbox-ab12cd",
                Properties::from([
                    ("hostnames".to_owned(), TypedValue::List(vec![s("api.shop.example")])),
                    ("certificate".to_owned(), s("local-certificate:shop-edge-sandbox-ab12cd")),
                ]),
            ),
            (ResourceKind::Hostname, "api.shop.example", Properties::from([("fqdn".to_owned(), s("api.shop.example")), ("target".to_owned(), s("127.0.0.1"))])),
        ];
        for (kind, physical, properties) in rows {
            let mut c = ctx("shop.infra", "sandbox", &format!("{kind}.edge"));
            c.provider = ProviderKind::Aws;
            let desired = Desired { kind, identity: Identity::planned(kind, physical), properties, removal: infra_model::enums::RemovalPolicy::Destroy, adoption: None, prior_status: None };
            assert_eq!(routed.read(&c, &desired.identity).await.unwrap(), Observed::Absent, "{kind}");
            let r = routed.reconcile(&c, &desired, Observed::Absent).await.unwrap_or_else(|e| panic!("{kind}: {e}"));
            assert_eq!(r.steps[0].call, format!("local:substitute:{kind}"));
            match kind {
                ResourceKind::Ingress => {
                    assert_eq!(r.attributes.get("address"), Some(&s("127.0.0.1")));
                    assert_eq!(r.attributes.get("url"), Some(&s("https://api.shop.example")));
                }
                ResourceKind::Hostname => assert_eq!(r.attributes.get("fqdn"), Some(&s("api.shop.example"))),
                _ => {
                    assert_eq!(certificate_status(kind, &r.attributes), CertificateStatus::Issued);
                    assert!(r.attributes.contains_key("arn") && r.attributes.contains_key("certificateMap"));
                }
            }
            let observed = routed.read(&c, &desired.identity).await.unwrap();
            assert!(matches!(&observed, Observed::Owned { attributes, .. } if *attributes == r.attributes), "{kind}");
            assert_eq!(routed.reconcile(&c, &desired, observed).await.unwrap().applied_steps(), 0, "{kind}: no-op");
            assert_eq!(routed.probe(&c, &desired.identity, &r.attributes).await.unwrap(), Probe::NotApplicable);
            assert_eq!(routed.delete(&c, &desired.identity, DeleteRemoval::Destroy).await.unwrap(), Deleted::Gone);
            assert_eq!(routed.read(&c, &desired.identity).await.unwrap(), Observed::Absent);
        }
        // Everything else still goes to the cloud driver.
        let c = ctx("shop.infra", "sandbox", "bucket.b");
        assert_eq!(routed.read(&c, &Identity::planned(ResourceKind::Bucket, "b")).await.unwrap_err().provider_code, "CloudCalled");
        assert!(routed.kinds().contains(&ResourceKind::SqlDatabase));
        // GCP-D37 / DC8-20: Routed serves user-pool `identity` via localIssuer
        // without advertising derived workload identities or function workloads
        // when the underlying cloud driver omits them.
        assert!(!routed.serves_workload_identities());
        assert!(!routed.serves_functions());
    }
}
