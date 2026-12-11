//! `axiom infra logs --env <name> [<workload>…]` (IF11 DC11-1, DC11-7,
//! DC11-8): a workload's log lines, read from the provider's log service.
//!
//! * **Where from.** The environment's `logGroup.<workload>` rows name the
//!   log groups (CloudWatch Logs) or buckets (Cloud Logging) and their
//!   provider. Each provider is read with its `LogSource`: the same reader
//!   for the sandbox's emulators and for a live cloud (DC11-1). In the
//!   sandbox, the backend's lines get there through the forwarder
//!   (`infra_logfwd`, DC11-2).
//! * **Who reads.** The operator's credential, never a workload's (DC11-8):
//!   the sandbox deployer key in an emulated environment. A live environment
//!   is refused until the live credential chain is in this build; the reader
//!   code it will use is the one here (`aws_reader`, `read_window`,
//!   `follow`), driven against fakes in the tests.
//! * **What is shown.** Lines in time order, merged across workloads, as
//!   `time workload severity event endpoint status durationMs requestId`;
//!   lines that are not JSON as `time workload text`. Defaults: every
//!   workload, `--since 15m`, the last 200 matching lines. `--filter` is a
//!   substring match done here, so it means the same on every cloud;
//!   `--event` and `--severity` read the JSON fields. `--json` prints one
//!   object with the lines (and one object per line with `--follow`).
//! * **`--follow`** polls every 2 s. Each poll reads from shortly before the
//!   last window's end (the overlap catches late lines) up to 2 s ago (lines
//!   settle first, so they print in order), and a seen-set prints each line
//!   once. Ctrl-C exits 0. No streaming API is used: neither emulator serves
//!   one, and polling means the same everywhere.
//! * Workloads realised by Axiom Cloud have their own logs command:
//!   `axiom deployments logs`.
use super::infra_engine::{self as eng, Fail, Project};
use infra_aws::logs::AwsLogSource;
use infra_model::driver::Ctx;
use infra_model::enums::ProviderKind;
use infra_model::identity::Ownership;
use infra_model::logs::{rfc3339_ms, LogGroupRef, LogLine, LogQuery, LogSource};
use infra_model::Mode;
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::time::Duration;

/// Default window start.
pub const DEFAULT_SINCE: &str = "15m";
/// Default number of lines shown.
pub const DEFAULT_LIMIT: u32 = 200;
/// Page size of each provider call.
const PAGE: u32 = 1000;
/// Pages read per window at most (a runaway guard).
const MAX_PAGES: usize = 200;
/// `--follow` poll interval.
pub(super) const POLL: Duration = Duration::from_secs(2);
/// `--follow` prints a line once it is this old, so that lines still being
/// forwarded cannot appear before it.
pub(super) const SETTLE_MS: i64 = 2_000;
/// `--follow` re-reads this much before the last window's end.
pub(super) const OVERLAP_MS: i64 = 15_000;

/// The arguments of `axiom infra logs`.
#[derive(Clone, Debug, clap::Args)]
pub struct LogsArgs {
    /// Environment to read (default: the single emulated environment).
    #[arg(long = "env", value_name = "NAME")]
    pub env: Option<String>,
    /// Instance name of a template environment (IF14).
    #[arg(long = "instance", value_name = "NAME")]
    pub instance: Option<String>,
    /// Workloads to show (`api` or `workload.api`); default: every workload.
    #[arg(value_name = "WORKLOAD")]
    pub workloads: Vec<String>,
    /// Keep printing new lines (polls every 2 s); Ctrl-C stops.
    #[arg(long)]
    pub follow: bool,
    /// Start of the window: a duration before now (`30s`, `15m`, `2h`, `1d`) or an RFC 3339 time.
    #[arg(long, value_name = "WHEN", default_value = DEFAULT_SINCE)]
    pub since: String,
    /// End of the window (same forms); default: now.
    #[arg(long, value_name = "WHEN", conflicts_with = "follow")]
    pub until: Option<String>,
    /// Only lines containing this text.
    #[arg(long, value_name = "TEXT")]
    pub filter: Option<String>,
    /// Only JSON lines with this `event` (`request.completed`).
    #[arg(long, value_name = "NAME")]
    pub event: Option<String>,
    /// Only lines at or above this severity (lines without one count as info).
    #[arg(long, value_name = "LEVEL", value_enum)]
    pub severity: Option<Severity>,
    /// Lines shown at most (the latest ones).
    #[arg(long, value_name = "N", default_value_t = DEFAULT_LIMIT, value_parser = clap::value_parser!(u32).range(1..=10_000))]
    pub limit: u32,
}

/// Severities, lowest first (Cloud Logging's names).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum)]
pub enum Severity {
    Debug,
    Info,
    Notice,
    Warning,
    Error,
    Critical,
}

impl Severity {
    fn parse(s: &str) -> Option<Self> {
        Some(match s.to_ascii_uppercase().as_str() {
            "DEBUG" => Self::Debug,
            "INFO" | "DEFAULT" => Self::Info,
            "NOTICE" => Self::Notice,
            "WARNING" | "WARN" => Self::Warning,
            "ERROR" => Self::Error,
            "CRITICAL" | "ALERT" | "EMERGENCY" => Self::Critical,
            _ => return None,
        })
    }

    /// A line's severity: its `severity` field, else info.
    fn of(line: &LogLine) -> Self {
        line.field_str("severity").and_then(Self::parse).unwrap_or(Self::Info)
    }
}

/// The client-side filters (the same on every cloud).
#[derive(Clone, Debug, Default)]
pub(super) struct Filters {
    pub text: Option<String>,
    pub event: Option<String>,
    pub severity: Option<Severity>,
}

impl Filters {
    pub(super) fn keep(&self, l: &LogLine) -> bool {
        self.text.as_deref().is_none_or(|t| l.raw.contains(t))
            && self.event.as_deref().is_none_or(|e| l.field_str("event") == Some(e))
            && self.severity.is_none_or(|s| Severity::of(l) >= s)
    }
}

// ---------------------------------------------------------------------------
// Time

/// `--since`/`--until`: a duration before `now_ms` (`45s`, `15m`, `2h`,
/// `1d`) or an RFC 3339 time.
pub(super) fn parse_when(s: &str, now_ms: i64) -> Result<i64, Fail> {
    let s = s.trim();
    if let Some(t) = infra_model::logs::parse_rfc3339_ms(s) {
        return Ok(t);
    }
    let bad = || Fail::new("AXINFRA_LOGS_ARGS", format!("`{s}` is neither a duration (30s, 15m, 2h, 1d) nor an RFC 3339 time"));
    let (n, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).ok_or_else(bad)?);
    let n: i64 = n.parse().map_err(|_| bad())?;
    let ms = match unit {
        "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return Err(bad()),
    };
    n.checked_mul(ms).map(|d| now_ms - d).ok_or_else(bad)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Readers

/// One provider's reader and the groups it reads.
pub(super) struct Reader {
    pub source: Box<dyn LogSource>,
    pub ctx: Ctx,
    pub groups: Vec<LogGroupRef>,
}

/// A CloudWatch Logs reader with an operator identity. `endpoint` is the
/// emulator in an emulated environment (`None` live: the regional
/// endpoint, DC8-23).
pub(super) fn aws_reader(identity: std::sync::Arc<infra_signers::aws::AwsIdentity>, endpoint: Option<String>, mode: Mode, account: &str, region: &str, ownership: Ownership, groups: Vec<LogGroupRef>) -> Reader {
    let ctx = Ctx { provider: ProviderKind::Aws, mode, account: account.into(), region: region.into(), endpoint: endpoint.clone(), ownership, deadline_ms: 30_000 };
    Reader { source: Box::new(AwsLogSource::new(identity, endpoint)), ctx, groups }
}

/// A Cloud Logging reader (the GCP driver signs with its configured identity).
#[cfg(feature = "infra-gcp")]
pub(super) fn gcp_reader(driver: infra_gcp::GcpDriver, endpoint: Option<String>, mode: Mode, project: &str, ownership: Ownership, groups: Vec<LogGroupRef>) -> Reader {
    let ctx = Ctx { provider: ProviderKind::Gcp, mode, account: project.into(), region: "global".into(), endpoint, ownership, deadline_ms: 30_000 };
    Reader { source: Box::new(driver), ctx, groups }
}

/// Read every page of `[since, until)` from every reader, keep the lines
/// `filters` keep, merged in time order. With `keep_last`, only the last
/// that many lines are kept.
pub(super) async fn read_window(readers: &[Reader], since_ms: i64, until_ms: Option<i64>, filters: &Filters, keep_last: Option<usize>) -> Result<Vec<LogLine>, Fail> {
    let mut all: Vec<LogLine> = Vec::new();
    for r in readers {
        let q = LogQuery { groups: r.groups.clone(), since_ms, until_ms, limit: PAGE };
        let mut kept: VecDeque<LogLine> = VecDeque::new();
        let mut cursor = None;
        for _ in 0..MAX_PAGES {
            let page = r.source.query(&r.ctx, &q, cursor.take()).await.map_err(|e| read_fail(&r.ctx, e))?;
            for l in page.lines.into_iter().filter(|l| filters.keep(l)) {
                kept.push_back(l);
                if keep_last.is_some_and(|n| kept.len() > n) {
                    kept.pop_front();
                }
            }
            match page.cursor {
                Some(c) => cursor = Some(c),
                None => break,
            }
        }
        all.extend(kept);
    }
    // Each reader's lines are in order; merge them (stable for equal times).
    all.sort_by_key(|a| a.time_ms);
    if let Some(n) = keep_last {
        let skip = all.len().saturating_sub(n);
        all.drain(..skip);
    }
    Ok(all)
}

/// A reader error as a CLI failure. Driver messages are already redacted;
/// no credential is ever part of them.
fn read_fail(ctx: &Ctx, e: infra_model::driver::DriverError) -> Fail {
    let service = match ctx.provider {
        ProviderKind::Aws => "CloudWatch Logs",
        _ => "Cloud Logging",
    };
    let hint = match e.category {
        infra_model::driver::ErrorCategory::Unauthorized => {
            "; reading logs needs logs:FilterLogEvents and logs:DescribeLogGroups (AWS) or logging.logEntries.list (GCP)"
        }
        _ => "",
    };
    Fail::new("AXINFRA_LOGS_READ", format!("{service} refused the read: {} ({}){hint}", e.provider_code, e.message))
}

// ---------------------------------------------------------------------------
// Rendering

fn field(l: &LogLine, name: &str) -> String {
    match l.fields.as_ref().and_then(|f| f.get(name)) {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(Value::Null) | None => "-".into(),
        Some(Value::String(_)) => "-".into(),
        Some(v) => v.to_string(),
    }
}

/// One line as text.
pub(super) fn render(l: &LogLine) -> String {
    let time = rfc3339_ms(l.time_ms);
    if l.fields.is_none() {
        return format!("{time} {} {}", l.workload, l.raw.trim_end());
    }
    let severity = l.field_str("severity").unwrap_or("INFO");
    format!(
        "{time} {} {severity} {} {} {} {} {}",
        l.workload,
        field(l, "event"),
        field(l, "endpoint"),
        field(l, "status"),
        field(l, "durationMs"),
        field(l, "requestId")
    )
}

/// One line as JSON (`--json`): its time, workload and the line as written.
pub(super) fn line_json(l: &LogLine) -> Value {
    let mut v = json!({"time": rfc3339_ms(l.time_ms), "timeMs": l.time_ms, "workload": l.workload, "raw": l.raw});
    if let Some(f) = &l.fields {
        v["fields"] = Value::Object(f.clone());
    }
    v
}

// ---------------------------------------------------------------------------
// Follow

/// What `--follow` has printed in its overlap window: per line, how many
/// times. A line read again is printed only beyond that count, so lines
/// that are equal and arrive in the same millisecond still print once each.
#[derive(Default)]
pub(super) struct Seen {
    counts: BTreeMap<(i64, String, String), usize>,
}

impl Seen {
    /// The lines of a window not printed before, in order; records them.
    pub(super) fn fresh(&mut self, window: Vec<LogLine>) -> Vec<LogLine> {
        let mut now: BTreeMap<(i64, String, String), usize> = BTreeMap::new();
        let mut out = Vec::new();
        for l in window {
            let key = (l.time_ms, l.workload.clone(), l.raw.clone());
            let n = now.entry(key.clone()).or_default();
            *n += 1;
            let printed = self.counts.entry(key).or_default();
            if *n > *printed {
                *printed = *n;
                out.push(l);
            }
        }
        out
    }

    /// Forget lines older than `before` (they are outside every later window).
    pub(super) fn prune(&mut self, before: i64) {
        self.counts.retain(|k, _| k.0 >= before);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.counts.len()
    }
}

/// Poll forever (until `stop`): every [`POLL`], read from `OVERLAP_MS`
/// before the last window's end to `SETTLE_MS` ago, print the new lines.
pub(super) async fn follow(
    readers: &[Reader],
    mut since_ms: i64,
    filters: &Filters,
    limit: usize,
    mut emit: impl FnMut(&LogLine) -> anyhow::Result<()>,
    stop: impl std::future::Future<Output = ()>,
    clock: impl Fn() -> i64,
) -> anyhow::Result<()> {
    tokio::pin!(stop);
    let mut seen = Seen::default();
    let mut first = true;
    loop {
        let until = clock() - SETTLE_MS;
        if until > since_ms {
            let window = read_window(readers, since_ms, Some(until), filters, None).await.map_err(fail_err)?;
            let mut fresh = seen.fresh(window);
            if first {
                // The first window shows only the latest `limit` lines, as without --follow.
                let skip = fresh.len().saturating_sub(limit);
                fresh.drain(..skip);
                first = false;
            }
            for l in &fresh {
                emit(l)?;
            }
            since_ms = since_ms.max(until - OVERLAP_MS);
            seen.prune(since_ms);
        }
        tokio::select! {
            _ = &mut stop => return Ok(()),
            _ = tokio::time::sleep(POLL) => {}
        }
    }
}

fn fail_err(f: Fail) -> anyhow::Error {
    anyhow::anyhow!("{}: {}", f.code, f.message)
}

// ---------------------------------------------------------------------------
// The command

/// The `logGroup.*` rows of an environment (or instance): workload → (group, provider).
fn log_rows(p: &Project, env: &str, instance: Option<&str>) -> Result<BTreeMap<String, (String, ProviderKind)>, Fail> {
    let cx = infra_engine::EnvContext::new(p.plan(), env, instance)?;
    use infra_engine::StateStore;
    let state = p.store()?.read(&cx.env_key)?;
    Ok(state
        .map(|s| {
            s.resources
                .iter()
                .filter_map(|r| infra_engine::derived::log_group_workload(&r.id).map(|w| (w.to_owned(), (r.physical_name.clone(), r.provider_kind))))
                .collect()
        })
        .unwrap_or_default())
}

/// The groups to read: every row, or the named workloads' rows. A named
/// workload without a row is explained: Axiom Cloud has its own command;
/// otherwise the environment has not been applied.
pub(super) fn select_groups(
    namespace: &str,
    declared: &[Declared],
    env: &str,
    rows: &BTreeMap<String, (String, ProviderKind)>,
    named: &[String],
) -> Result<Vec<(LogGroupRef, ProviderKind)>, Fail> {
    if named.is_empty() {
        if rows.is_empty() {
            return Err(Fail::new(
                "AXINFRA_LOGS_NONE",
                format!("no workload of `{env}` has a log group yet; declare a workload and run `axiom infra apply --env {env}`"),
            ));
        }
        return Ok(rows.iter().map(|(w, (g, k))| (LogGroupRef::new(w, g), *k)).collect());
    }
    let mut out = Vec::new();
    for n in named {
        let w = n.strip_prefix("workload.").unwrap_or(n);
        if let Some((g, k)) = rows.get(w) {
            out.push((LogGroupRef::new(w, g), *k));
            continue;
        }
        let Some(decl) = declared.iter().find(|x| x.name == w) else {
            let all: Vec<&str> = declared.iter().map(|x| x.name.as_str()).collect();
            return Err(Fail::new(
                "AXINFRA_LOGS_WORKLOAD",
                format!("`{w}` is not a workload of {namespace} (declared: {})", if all.is_empty() { "none".into() } else { all.join(", ") }),
            ));
        };
        if decl.axiom_cloud {
            return Err(Fail::new(
                "AXINFRA_LOGS_AXIOMCLOUD",
                format!("`{w}` runs on Axiom Cloud, whose logs this command does not read; use `axiom deployments logs`"),
            ));
        }
        return Err(Fail::new("AXINFRA_LOGS_NONE", format!("`{w}` has no log group in `{env}` yet; run `axiom infra apply --env {env}`")));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.dedup_by(|a, b| a.0 == b.0);
    Ok(out)
}

/// A declared workload, as `select_groups` needs it.
pub(super) struct Declared {
    pub name: String,
    /// Realised by Axiom Cloud (no log row ever).
    pub axiom_cloud: bool,
}

/// The declared workloads of a plan.
fn declared(plan: &infra_model::plan::Plan) -> Vec<Declared> {
    plan.workloads
        .iter()
        .map(|w| Declared { name: w.name().to_owned(), axiom_cloud: infra_engine::derived::workload_log_provider(plan, w).is_none() && on_axiom_cloud(plan, w) })
        .collect()
}

/// True when a workload's provider (the default provider, else its first
/// queue's) is Axiom Cloud.
fn on_axiom_cloud(plan: &infra_model::plan::Plan, w: &infra_model::plan::PlanWorkload) -> bool {
    let by_default = plan.providers.iter().find(|p| p.default).map(|p| p.id.as_str());
    let by_queue = || w.deliveries.first().and_then(|d| plan.resource(&d.queue)).map(|q| q.provider.as_str());
    by_default.or_else(by_queue).and_then(|id| plan.provider(id)).is_some_and(|p| p.kind == ProviderKind::AxiomCloud)
}

/// Readers for an emulated environment: the sandbox deployer key on Floci;
/// the GCP emulator named by `AXIOM_INFRA_GCP_ENDPOINT`.
async fn emulated_readers(p: &Project, env: &str, env_key: &str, groups: Vec<(LogGroupRef, ProviderKind)>) -> Result<Vec<Reader>, Fail> {
    let ownership = Ownership { project: p.plan().namespace.clone(), environment: env_key.into(), logical_id: "logs".into(), instance_id: "read".into() };
    let (aws, other): (Vec<_>, Vec<_>) = groups.into_iter().partition(|(_, k)| *k == ProviderKind::Aws);
    let mut readers = Vec::new();
    if !aws.is_empty() {
        let run = eng::running(p, env).await?;
        let creds = infra_signers::aws::AwsCredentials::from_static(&run.deployer.access_key_id, &run.deployer.secret_access_key)
            .map_err(|_| Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("the sandbox deployer key of `{env}` is unusable; run `axiom infra sandbox up`")))?;
        readers.push(aws_reader(
            infra_signers::aws::AwsIdentity::from_credentials(creds),
            Some(run.record.endpoint.clone()),
            Mode::Emulated,
            &run.record.account_id,
            &run.record.region,
            ownership.clone(),
            aws.into_iter().map(|(g, _)| g).collect(),
        ));
    }
    let gcp: Vec<LogGroupRef> = other.iter().filter(|(_, k)| *k == ProviderKind::Gcp).map(|(g, _)| g.clone()).collect();
    if !gcp.is_empty() {
        readers.push(emulated_gcp_reader(env, ownership, gcp)?);
    }
    if let Some((g, k)) = other.iter().find(|(_, k)| *k != ProviderKind::Gcp) {
        return Err(Fail::new("AXINFRA_LOGS_UNSUPPORTED", format!("`{}` keeps its logs on provider {k}, which this command does not read", g.workload)));
    }
    Ok(readers)
}

#[cfg(feature = "infra-gcp")]
fn emulated_gcp_reader(env: &str, ownership: Ownership, groups: Vec<LogGroupRef>) -> Result<Reader, Fail> {
    use infra_signers::google::{scopes, GoogleIdentity, GoogleSigner};
    let endpoint = std::env::var(eng::GCP_ENDPOINT_ENV)
        .ok()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("no GCP emulator for `{env}`; set {} to its loopback URL", eng::GCP_ENDPOINT_ENV)))?;
    infra_model::driver::emulated_endpoint_authority(Some(&endpoint)).map_err(|e| Fail::new("AXINFRA_SANDBOX_NOT_READY", e.message))?;
    let project = std::env::var(eng::GCP_PROJECT_ENV).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "axiom-sandbox".into());
    let signer = GoogleSigner::new(GoogleIdentity::emulator(), [scopes::CLOUD_PLATFORM]);
    let driver = infra_gcp::GcpDriver::new(infra_gcp::GcpConfig::new(signer)).map_err(|e| Fail::new("AXINFRA_PROVIDER_UNBOUND", e.to_string()))?;
    Ok(gcp_reader(driver, Some(endpoint), Mode::Emulated, &project, ownership, groups))
}

#[cfg(not(feature = "infra-gcp"))]
fn emulated_gcp_reader(_env: &str, _ownership: Ownership, groups: Vec<LogGroupRef>) -> Result<Reader, Fail> {
    let names: Vec<&str> = groups.iter().map(|g| g.workload.as_str()).collect();
    Err(Fail::new("AXINFRA_PROVIDER_UNBOUND", format!("the logs of {} are on GCP, which has no driver in this build", names.join(", "))))
}

/// `axiom infra logs`.
pub async fn run(start: &Path, args: &LogsArgs, as_json: bool) -> anyhow::Result<()> {
    match execute(start, args, as_json).await {
        Ok(()) => Ok(()),
        Err(f) => eng::emit("logs", as_json, Err(f)),
    }
}

async fn execute(start: &Path, args: &LogsArgs, as_json: bool) -> Result<(), Fail> {
    let p = Project::load(start)?;
    let env = p.environment(args.env.as_deref())?;
    let penv = p.plan().environment(&env).ok_or_else(|| Fail::new("AIN310", format!("environment `{env}` is not declared")))?;
    if penv.mode != Mode::Emulated {
        // DC11-8 live reads use the developer credential chain and its
        // account guard, which this build does not have yet.
        return Err(Fail::new("AIN112", format!("`{env}` is a live environment; reading the logs of live environments is available in a later release")));
    }
    let sel = p.select(&env, &eng::EngineOpts { instance: args.instance.clone(), ..Default::default() })?;
    let now = now_ms();
    let since = parse_when(&args.since, now)?;
    let until = args.until.as_deref().map(|u| parse_when(u, now)).transpose()?;
    if until.is_some_and(|u| u <= since) {
        return Err(Fail::new("AXINFRA_LOGS_ARGS", "--until is not after --since"));
    }
    let rows = log_rows(&p, &env, sel.inst())?;
    let groups = select_groups(&p.plan().namespace, &declared(p.plan()), &sel.key, &rows, &args.workloads)?;
    let readers = emulated_readers(&p, &env, &sel.key, groups).await?;
    let filters = Filters { text: args.filter.clone(), event: args.event.clone(), severity: args.severity };
    if args.follow {
        let emit = |l: &LogLine| -> anyhow::Result<()> {
            let text = if as_json { line_json(l).to_string() } else { render(l) };
            out_line(&text)
        };
        let stop = async {
            let _ = tokio::signal::ctrl_c().await;
        };
        return follow(&readers, since, &filters, args.limit as usize, emit, stop, now_ms).await.map_err(Fail::cli);
    }
    let lines = read_window(&readers, since, until, &filters, Some(args.limit as usize)).await?;
    let r = if as_json {
        let mut payload = json!({"environment": env, "since": rfc3339_ms(since), "until": until.map(rfc3339_ms), "lines": lines.iter().map(line_json).collect::<Vec<_>>()});
        if let Some(inst) = sel.inst() {
            payload["instance"] = json!(inst);
        }
        out_line(&payload.to_string())
    } else if lines.is_empty() {
        eprintln!("No log lines for `{}` since {}.", sel.key, rfc3339_ms(since));
        Ok(())
    } else {
        lines.iter().try_for_each(|l| out_line(&render(l)))
    };
    r.map_err(Fail::cli)
}

/// Print one line; a closed pipe ends the command quietly.
fn out_line(text: &str) -> anyhow::Result<()> {
    use std::io::Write;
    let mut o = std::io::stdout().lock();
    match writeln!(o, "{text}").and_then(|()| o.flush()) {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Err(super::infra::ClosedPipe.into()),
        other => Ok(other?),
    }
}

// ---------------------------------------------------------------------------
// `axiom doctor`

/// The doctor line of a sandbox's log forwarding (DC11-2, C11-10):
/// `log forwarding: on for api (N dropped, M forwarded)` while a forwarder
/// runs, else the last run's totals, with the total dropped; `None` when
/// nothing was ever forwarded in that sandbox folder.
pub(crate) fn doctor_line(sandbox_dir: &Path) -> Option<(String, u64)> {
    let paths = infra_sandbox::config::SandboxPaths::new(sandbox_dir.to_path_buf());
    let stats: Vec<super::infra_logfwd::ForwarderStats> =
        super::infra_logfwd::stats_files(&paths).iter().filter_map(|f| super::infra_logfwd::ForwarderStats::read(f)).collect();
    if stats.is_empty() {
        return None;
    }
    Some((forwarding_summary(&stats), stats.iter().map(|s| s.dropped).sum()))
}

/// The summary of a set of forwarder stats.
pub(super) fn forwarding_summary(stats: &[super::infra_logfwd::ForwarderStats]) -> String {
    let live: Vec<&super::infra_logfwd::ForwarderStats> = stats.iter().filter(|s| s.live()).collect();
    let dropped: u64 = stats.iter().map(|s| s.dropped).sum();
    let forwarded: u64 = stats.iter().map(|s| s.forwarded).sum();
    let names = |v: &[&super::infra_logfwd::ForwarderStats]| v.iter().map(|s| s.workload.as_str()).collect::<Vec<_>>().join(", ");
    let file_only: Vec<&super::infra_logfwd::ForwarderStats> = live.iter().copied().filter(|s| s.destination == "file").collect();
    let state = if live.is_empty() {
        "off (no backend running)".to_owned()
    } else if file_only.len() == live.len() {
        format!("file only for {}", names(&file_only))
    } else {
        format!("on for {}", names(&live))
    };
    let mut line = format!("log forwarding: {state} ({dropped} dropped, {forwarded} forwarded)");
    if let Some(e) = stats.iter().filter(|s| s.dropped > 0).filter_map(|s| s.last_error.as_deref()).next() {
        line.push_str(&format!("; last error: {e}"));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn l(t: i64, w: &str, raw: &str) -> LogLine {
        LogLine::new(t, w, raw)
    }

    #[test]
    fn when_takes_durations_and_rfc3339() {
        let now = 1_765_000_000_000;
        assert_eq!(parse_when("15m", now).unwrap(), now - 900_000);
        assert_eq!(parse_when("30s", now).unwrap(), now - 30_000);
        assert_eq!(parse_when("2h", now).unwrap(), now - 7_200_000);
        assert_eq!(parse_when("1d", now).unwrap(), now - 86_400_000);
        assert_eq!(parse_when("2026-12-10T08:30:00.250Z", now).unwrap(), infra_model::logs::parse_rfc3339_ms("2026-12-10T08:30:00.250Z").unwrap());
        for bad in ["", "m", "15", "15x", "-5m", "yesterday"] {
            assert_eq!(parse_when(bad, now).unwrap_err().code, "AXINFRA_LOGS_ARGS", "{bad}");
        }
    }

    #[test]
    fn filters_are_client_side_and_portable() {
        let a = l(1, "api", r#"{"event":"request.completed","severity":"WARNING","status":404,"endpoint":"orders.get"}"#);
        let b = l(2, "api", r#"{"event":"server.started"}"#);
        let c = l(3, "api", "plain text with orders");
        let f = Filters { text: Some("orders".into()), ..Default::default() };
        assert!(f.keep(&a) && !f.keep(&b) && f.keep(&c));
        let f = Filters { event: Some("request.completed".into()), ..Default::default() };
        assert!(f.keep(&a) && !f.keep(&b) && !f.keep(&c));
        let f = Filters { severity: Some(Severity::Warning), ..Default::default() };
        assert!(f.keep(&a) && !f.keep(&b) && !f.keep(&c), "no severity counts as info");
        assert!(Filters::default().keep(&c));
    }

    #[test]
    fn render_shows_the_access_line_columns() {
        let a = l(1_765_000_000_250, "api", r#"{"event":"request.completed","severity":"ERROR","status":500,"endpoint":"orders.get","durationMs":12,"requestId":"r-1","error":1}"#);
        assert_eq!(render(&a), format!("{} api ERROR request.completed orders.get 500 12 r-1", rfc3339_ms(1_765_000_000_250)));
        let b = l(1_765_000_000_250, "api", r#"{"event":"server.started"}"#);
        assert_eq!(render(&b), format!("{} api INFO server.started - - - -", rfc3339_ms(1_765_000_000_250)));
        let c = l(1_765_000_000_250, "worker", "panic: boom");
        assert_eq!(render(&c), format!("{} worker panic: boom", rfc3339_ms(1_765_000_000_250)));
        let j = line_json(&a);
        assert_eq!(j["fields"]["status"], 500);
        assert_eq!(j["raw"], a.raw);
        assert!(line_json(&c).get("fields").is_none());
    }

    #[test]
    fn seen_prints_each_line_once_even_equal_ones() {
        let mut s = Seen::default();
        let w1 = vec![l(1, "api", "a"), l(1, "api", "a"), l(2, "api", "b")];
        assert_eq!(s.fresh(w1.clone()).len(), 3);
        // The same window read again prints nothing; a third equal line prints once.
        assert!(s.fresh(w1.clone()).is_empty());
        let mut w2 = w1.clone();
        w2.push(l(1, "api", "a"));
        w2.push(l(3, "web", "c"));
        let fresh = s.fresh(w2);
        assert_eq!(fresh.iter().map(|x| (x.time_ms, x.raw.as_str())).collect::<Vec<_>>(), vec![(1, "a"), (3, "c")]);
        s.prune(2);
        assert_eq!(s.len(), 2);
    }

    #[test]
    fn groups_come_from_rows_and_named_workloads_are_explained() {
        let declared = vec![
            Declared { name: "api".into(), axiom_cloud: false },
            Declared { name: "worker".into(), axiom_cloud: false },
            Declared { name: "edge".into(), axiom_cloud: true },
            Declared { name: "late".into(), axiom_cloud: false },
        ];
        let mut rows = BTreeMap::new();
        assert_eq!(select_groups("shop", &declared, "dev", &rows, &[]).unwrap_err().code, "AXINFRA_LOGS_NONE");
        rows.insert("api".to_owned(), ("/axiom/shop/dev/api".to_owned(), ProviderKind::Aws));
        rows.insert("worker".to_owned(), ("/axiom/shop/dev/worker".to_owned(), ProviderKind::Aws));
        let all = select_groups("shop", &declared, "dev", &rows, &[]).unwrap();
        assert_eq!(all.iter().map(|(g, _)| g.workload.as_str()).collect::<Vec<_>>(), ["api", "worker"]);
        let one = select_groups("shop", &declared, "dev", &rows, &["workload.worker".into(), "worker".into()]).unwrap();
        assert_eq!(one, vec![(LogGroupRef::new("worker", "/axiom/shop/dev/worker"), ProviderKind::Aws)]);
        let e = select_groups("shop", &declared, "dev", &rows, &["nope".into()]).unwrap_err();
        assert_eq!(e.code, "AXINFRA_LOGS_WORKLOAD");
        assert!(e.message.contains("api, worker, edge, late"), "{}", e.message);
        let e = select_groups("shop", &declared, "dev", &rows, &["edge".into()]).unwrap_err();
        assert_eq!(e.code, "AXINFRA_LOGS_AXIOMCLOUD");
        assert!(e.message.contains("axiom deployments logs"), "{}", e.message);
        let e = select_groups("shop", &declared, "dev", &rows, &["late".into()]).unwrap_err();
        assert_eq!(e.code, "AXINFRA_LOGS_NONE");
    }

    // ------------------------------------------------------------------
    // C11-11 on fakes: the reader code a live environment uses, against a
    // fake CloudWatch Logs server, with a static (fake) operator key.

    const FAKE_SECRET: &str = "fakeSecretAccessKeyNeverPrinted0123456789";

    /// A tiny HTTP/1.1 server answering with `reply(body)`; records bodies.
    async fn fake_server(reply: impl Fn(&Value) -> (u16, Value) + Send + Sync + 'static) -> (String, Arc<Mutex<Vec<(String, Value)>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
        let (sink, reply) = (seen.clone(), Arc::new(reply));
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { return };
                let (sink, reply) = (sink.clone(), reply.clone());
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 65536];
                    loop {
                        let n = s.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        let Some(h) = buf.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
                        let head = String::from_utf8_lossy(&buf[..h]).to_string();
                        let len: usize = head.lines().find_map(|x| x.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap())).unwrap_or(0);
                        if buf.len() < h + 4 + len {
                            continue;
                        }
                        let body: Value = serde_json::from_slice(&buf[h + 4..h + 4 + len]).unwrap_or(Value::Null);
                        buf.drain(..h + 4 + len);
                        sink.lock().unwrap().push((head, body.clone()));
                        let (status, out) = reply(&body);
                        let out = out.to_string();
                        let msg = format!("HTTP/1.1 {status} X\r\ncontent-type: application/x-amz-json-1.1\r\ncontent-length: {}\r\n\r\n{out}", out.len());
                        let _ = s.write_all(msg.as_bytes()).await;
                    }
                });
            }
        });
        (url, seen)
    }

    fn live_reader(url: &str, groups: Vec<LogGroupRef>) -> Reader {
        let creds = infra_signers::aws::AwsCredentials::from_static("AKIAFAKEFAKEFAKE0000", FAKE_SECRET).unwrap();
        let ownership = Ownership { project: "shop".into(), environment: "staging".into(), logical_id: "logs".into(), instance_id: "read".into() };
        aws_reader(infra_signers::aws::AwsIdentity::from_credentials(creds), Some(url.to_owned()), Mode::Live, "123456789012", "eu-west-2", ownership, groups)
    }

    /// Two groups, each paged by the service (2 events per page): every line
    /// once, merged in time order; requests carry the window and tokens.
    #[tokio::test]
    async fn live_reader_pages_and_merges_groups_on_a_fake() {
        let events = |g: &str| -> Vec<(i64, String)> {
            match g {
                "/axiom/shop/staging/api" => vec![(10, "a1".into()), (30, "a2".into()), (50, r#"{"event":"request.completed","status":200}"#.into())],
                _ => vec![(20, "w1".into()), (40, "w2".into())],
            }
        };
        let (url, seen) = fake_server(move |b| {
            let g = b["logGroupName"].as_str().unwrap_or("");
            let start: usize = b["nextToken"].as_str().map(|t| t.parse().unwrap()).unwrap_or(0);
            let all = events(g);
            let page: Vec<Value> = all.iter().skip(start).take(2).map(|(t, m)| json!({"timestamp": t, "message": m, "logStreamName": "s"})).collect();
            let mut out = json!({"events": page});
            if start + 2 < all.len() {
                out["nextToken"] = json!((start + 2).to_string());
            }
            (200, out)
        })
        .await;
        let r = live_reader(&url, vec![LogGroupRef::new("api", "/axiom/shop/staging/api"), LogGroupRef::new("worker", "/axiom/shop/staging/worker")]);
        let lines = read_window(&[r], 0, Some(1_000), &Filters::default(), None).await.unwrap();
        assert_eq!(lines.iter().map(|x| (x.time_ms, x.workload.as_str())).collect::<Vec<_>>(), vec![(10, "api"), (20, "worker"), (30, "api"), (40, "worker"), (50, "api")]);
        assert_eq!(lines[4].field_str("event"), Some("request.completed"));
        let seen = seen.lock().unwrap().clone();
        assert!(seen.iter().all(|(h, b)| h.contains("Logs_20140328.FilterLogEvents") && b["startTime"] == 0 && b["endTime"] == 999), "{seen:?}");
        assert!(seen.iter().all(|(h, _)| h.to_ascii_lowercase().contains("authorization: aws4-hmac-sha256") && !h.contains(FAKE_SECRET)));
        assert!(seen.iter().any(|(_, b)| b["nextToken"] == "2"), "paging used the token");
        // keep_last keeps the latest lines.
        let r = live_reader(&url, vec![LogGroupRef::new("api", "/axiom/shop/staging/api")]);
        let last = read_window(&[r], 0, None, &Filters::default(), Some(2)).await.unwrap();
        assert_eq!(last.iter().map(|x| x.time_ms).collect::<Vec<_>>(), vec![30, 50]);
    }

    /// A refused read names the permission and never the credential.
    #[tokio::test]
    async fn live_reader_errors_carry_no_credential() {
        let (url, _) = fake_server(|_| (400, json!({"__type": "AccessDeniedException", "message": "User is not authorized to perform logs:FilterLogEvents"}))).await;
        let r = live_reader(&url, vec![LogGroupRef::new("api", "/axiom/shop/staging/api")]);
        let e = read_window(&[r], 0, None, &Filters::default(), None).await.unwrap_err();
        assert_eq!(e.code, "AXINFRA_LOGS_READ");
        assert!(!e.message.contains(FAKE_SECRET), "{}", e.message);
        assert!(e.message.contains("logs:FilterLogEvents"), "{}", e.message);
    }

    /// `--follow` on a fake whose lines appear over time: each line printed
    /// once, in order, and the stop ends it with success.
    #[tokio::test]
    async fn follow_prints_each_line_once_in_order() {
        let clock = Arc::new(Mutex::new(100_000i64));
        let store: Arc<Mutex<Vec<(i64, String)>>> = Arc::default();
        let s2 = store.clone();
        let (url, _) = fake_server(move |b| {
            let start = b["startTime"].as_i64().unwrap();
            let end = b["endTime"].as_i64().unwrap_or(i64::MAX);
            let ev: Vec<Value> = s2.lock().unwrap().iter().filter(|(t, _)| *t >= start && *t <= end).map(|(t, m)| json!({"timestamp": t, "message": m})).collect();
            (200, json!({"events": ev}))
        })
        .await;
        let r = live_reader(&url, vec![LogGroupRef::new("api", "/axiom/shop/staging/api")]);
        let printed: Arc<Mutex<Vec<String>>> = Arc::default();
        let p2 = printed.clone();
        let emit = move |l: &LogLine| -> anyhow::Result<()> {
            p2.lock().unwrap().push(l.raw.clone());
            Ok(())
        };
        // A writer adds 50 lines over the polls, 10 per tick of the fake
        // clock; each is stamped after every window end read so far (as a
        // forwarded line becomes visible before it has settled).
        let (s3, c3) = (store.clone(), clock.clone());
        let writer = tokio::spawn(async move {
            for i in 0..50i64 {
                let t = *c3.lock().unwrap();
                s3.lock().unwrap().push((t + 1, format!("req {i:02}")));
                if i % 10 == 9 {
                    *c3.lock().unwrap() += 2_000;
                    tokio::time::sleep(POLL).await;
                }
            }
        });
        let c4 = clock.clone();
        let stop = async {
            writer.await.unwrap();
            tokio::time::sleep(POLL * 3).await;
        };
        let clock_fn = move || {
            let mut c = c4.lock().unwrap();
            *c += 1;
            *c + SETTLE_MS
        };
        follow(&[r], 0, &Filters::default(), 200, emit, stop, clock_fn).await.unwrap();
        let got = printed.lock().unwrap().clone();
        assert_eq!(got, (0..50).map(|i| format!("req {i:02}")).collect::<Vec<_>>());
    }

    #[test]
    fn doctor_summary_counts_drops() {
        use super::super::infra_logfwd::ForwarderStats;
        let s = |w: &str, dest: &str, dropped: u64, running: bool| ForwarderStats {
            workload: w.into(),
            destination: dest.into(),
            dropped,
            forwarded: 10,
            running,
            pid: std::process::id(),
            last_error: (dropped > 0).then(|| "PutLogEvents: connection refused".into()),
            ..Default::default()
        };
        assert_eq!(forwarding_summary(&[s("api", "cloudwatchLogs", 0, true)]), "log forwarding: on for api (0 dropped, 10 forwarded)");
        assert_eq!(
            forwarding_summary(&[s("api", "cloudwatchLogs", 7, true)]),
            "log forwarding: on for api (7 dropped, 10 forwarded); last error: PutLogEvents: connection refused"
        );
        assert_eq!(forwarding_summary(&[s("api", "file", 0, true)]), "log forwarding: file only for api (0 dropped, 10 forwarded)");
        assert_eq!(forwarding_summary(&[s("api", "cloudwatchLogs", 0, false)]), "log forwarding: off (no backend running) (0 dropped, 10 forwarded)");
    }

    #[test]
    fn logs_args_accepts_instance_and_reads_instance_state() {
        use clap::Parser;
        #[derive(Debug, Parser)]
        struct Wrap {
            #[command(flatten)]
            logs: LogsArgs,
        }
        let parsed = Wrap::try_parse_from(["logs", "--env", "preview", "--instance", "pr-1", "--since", "10m"]).unwrap();
        assert_eq!(parsed.logs.env.as_deref(), Some("preview"));
        assert_eq!(parsed.logs.instance.as_deref(), Some("pr-1"));
        assert_eq!(parsed.logs.since, "10m");

        // Instance state lookup reads `<env>~<instance>` and requires `--instance` for templates.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
        std::fs::write(
            dir.path().join("main.acore"),
            "project(id: \"t.infra\", version: \"1.0.0\")\nmodule t.infra\n\nprovider cloud(kind: ProviderKind.aws, default: true)\nbucket uploads(access: BucketAccess.private)\nenvironment preview(mode: EnvironmentMode.emulated, instances: template(maxAge: 7d, max: 5))\n",
        )
        .unwrap();
        let p = Project::load(dir.path()).unwrap();
        let err = log_rows(&p, "preview", None).unwrap_err();
        assert_eq!(err.code, "AXINFRA_INSTANCE_REQUIRED", "{}", err.message);

        // Write a minimal instance state with a logGroup row and verify `log_rows` finds it.
        let cx = infra_engine::EnvContext::new(p.plan(), "preview", Some("pr-1")).unwrap();
        let mut st = cx.fresh_state(infra_model::codec::Uuid::new_v4().unwrap(), Some(infra_model::codec::Timestamp::parse("2030-01-01T00:00:00Z").unwrap())).unwrap();
        st.resources.push(infra_model::state::StateRow {
            id: "logGroup.api".into(),
            instance_id: "ab12cd34".into(),
            kind: infra_model::ResourceKind::LogGroup,
            provider: "provider.cloud".into(),
            provider_kind: ProviderKind::Aws,
            mode: Mode::Emulated,
            status: infra_model::state::ResourceStatus::Ready,
            physical_name: "ax-t-preview-pr-1-api".into(),
            properties: Vec::new(),
            attributes: Vec::new(),
            sealed: None,
            blocked_by: Vec::new(),
            removal: infra_model::RemovalPolicy::Destroy,
            serial: infra_model::codec::Dec(1),
            ownership_tag: infra_model::identity::owner_hash("t.infra", &cx.env_key, "logGroup.api"),
            native_ids: BTreeMap::new(),
            replacement: None,
            service_grants: Vec::new(),
            members: Vec::new(),
            writer: infra_model::state::RowWriter::Axiom,
            adoption: None,
        });
        use infra_engine::StateStore;
        let store = p.store().unwrap();
        let mut lock = store.lock(&cx.env_key, "test").unwrap();
        lock.commit(&mut st).unwrap();
        drop(lock);

        let rows = log_rows(&p, "preview", Some("pr-1")).unwrap();
        assert_eq!(rows.get("api"), Some(&("ax-t-preview-pr-1-api".to_owned(), ProviderKind::Aws)));
        let rows_pr2 = log_rows(&p, "preview", Some("pr-2")).unwrap();
        assert!(rows_pr2.is_empty());
    }
}
