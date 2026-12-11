//! The sandbox's local notification sink (IF11 DC11-12, SINK11).
//!
//! A sandbox never notifies a real person. In an emulated environment the
//! engine subscribes this sink instead of a `notification`'s declared target
//! (the sandbox subscription contract, infra-aws AWS-D56):
//!
//! ```text
//! http://127.0.0.1:<port>/notify/<name>?channel=<email|webhook>&target=<percent-encoded>
//! ```
//!
//! The sink is a small HTTP server on loopback, run as its own detached
//! process (`axiom infra sandbox notify-sink`, hidden) so that alarms which
//! fire after `axiom infra sandbox up` returns are still recorded. Its port
//! is **stable per sandbox**: it is chosen once, written to
//! `<sandbox>/notify-sink.json` and reused by every later start, because a
//! subscription keeps the endpoint it was created with.
//!
//! What it does with a request to `/notify/<name>`:
//!
//! * SNS `SubscriptionConfirmation`: GET the `SubscribeURL`, but only when
//!   that URL is on loopback (Floci does not confirm `http` subscriptions on
//!   its own, PROBE11). Any other URL is refused and nothing is fetched;
//!   redirects are never followed.
//! * SNS `Notification` and GCP webhook bodies (floci-gcp
//!   `webhook_tokenauth`): appended to `<sandbox>/notifications.jsonl`, one
//!   [`Record`] per line, with the provider-native payload kept as it came
//!   (lead ruling L11-4).
//!
//! Only `channel` and `target` are kept from the query: the GCP webhook
//! token travels in the URL (PROBE11) and is never written down.
//!
//! `axiom infra sandbox show notifications [--follow] [--json]` prints the
//! file ([`show`], [`follow`]).
use super::infra_engine::{Done, Fail, Res};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as UrlPath, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::Router;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// The deliveries file, under the sandbox folder.
pub const NOTIFICATIONS_FILE: &str = "notifications.jsonl";
/// The sink's record (port, pid), under the sandbox folder.
pub const SINK_RECORD_FILE: &str = "notify-sink.json";
/// The sink's own log, under the sandbox `logs/` folder.
pub const SINK_LOG_FILE: &str = "notify-sink.log";
/// The reserved `show` word.
pub const SHOW_WORD: &str = "notifications";
/// Format of one line of `notifications.jsonl`.
pub const RECORD_FORMAT: &str = "axiom-sandbox-notification/v1";
/// The identity route: answers with the sandbox folder the sink writes to.
pub const HEALTH_PATH: &str = "/_axiom/notify-sink";
/// Largest body the sink accepts.
pub const MAX_BODY: usize = 256 * 1024;
/// How long a `SubscribeURL` GET may take.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a start waits for the sink to answer.
const START_BUDGET: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------
// Records

/// One line of `notifications.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    /// Always [`RECORD_FORMAT`].
    pub format: String,
    /// RFC 3339, when the sink received the request.
    pub received_at: String,
    /// The notification row name (`notification.ops` → `ops`).
    pub notification: String,
    /// The declared channel (`email` or `webhook`), from the subscription URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// The declared target the sandbox did **not** notify.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// `aws`, `gcp` or `unknown` (from the body's shape).
    pub provider: String,
    /// `confirmation`, `notification`, `unsubscribe` or `delivery` (a body
    /// of no known shape).
    pub kind: String,
    /// The alarm or alert policy the delivery is about, when it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alert: Option<String>,
    /// The state it reports (`ALARM`, `OK`, `INSUFFICIENT_DATA` on AWS;
    /// `open`, `closed` on GCP).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// SNS `Subject`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// Confirmations: whether the subscription was confirmed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed: Option<bool>,
    /// Confirmations: why not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The body as delivered: JSON when it parses (with SNS `Message` parsed
    /// as JSON when it is JSON), else the text.
    pub payload: Value,
}

/// `channel` and `target` from a sink query; every other parameter (a
/// webhook token among them) is dropped.
pub fn declared(query: Option<&str>) -> (Option<String>, Option<String>) {
    let (mut channel, mut target) = (None, None);
    for kv in query.unwrap_or_default().split('&') {
        match kv.split_once('=') {
            Some(("channel", v)) => channel = unpct(v),
            Some(("target", v)) => target = unpct(v),
            _ => {}
        }
    }
    (channel, target)
}

/// Reverse percent-encoding (`+` is a space, as in a form query).
fn unpct(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let h = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
                out.push(u8::from_str_radix(h, 16).ok()?);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// Refuse any `SubscribeURL` that is not `http(s)` on loopback.
pub fn check_subscribe_url(url: &str) -> std::result::Result<(), String> {
    infra_model::driver::emulated_endpoint_authority(Some(url))
        .map(|_| ())
        .map_err(|e| format!("refused: the SubscribeURL is not on loopback ({})", e.message))
}

fn str_of(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(str::to_owned)
}

/// What the sink should do with one body.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Record it.
    Record(Record),
    /// GET this loopback URL, then record the outcome.
    Confirm(Record, String),
}

/// Classify one delivery. Pure: no I/O, so it is tested on its own.
pub fn classify(name: &str, query: Option<&str>, headers: &HeaderMap, body: &[u8], now: String) -> Action {
    let (channel, target) = declared(query);
    let text = String::from_utf8_lossy(body);
    let parsed: Option<Value> = serde_json::from_str(&text).ok();
    let mut r = Record {
        format: RECORD_FORMAT.into(),
        received_at: now,
        notification: name.to_owned(),
        channel,
        target,
        provider: "unknown".into(),
        kind: "delivery".into(),
        payload: parsed.clone().unwrap_or_else(|| Value::String(text.into_owned())),
        ..Default::default()
    };
    let Some(v) = parsed.filter(Value::is_object) else { return Action::Record(r) };
    let sns_type = headers
        .get("x-amz-sns-message-type")
        .and_then(|h| h.to_str().ok())
        .map(str::to_owned)
        .or_else(|| v.get("TopicArn").and(str_of(&v, "Type")));
    if let Some(t) = sns_type {
        r.provider = "aws".into();
        r.subject = str_of(&v, "Subject");
        match t.as_str() {
            "SubscriptionConfirmation" => {
                r.kind = "confirmation".into();
                return match str_of(&v, "SubscribeURL") {
                    None => {
                        r.confirmed = Some(false);
                        r.error = Some("the confirmation carries no SubscribeURL".into());
                        Action::Record(r)
                    }
                    Some(url) => match check_subscribe_url(&url) {
                        Ok(()) => Action::Confirm(r, url),
                        Err(e) => {
                            r.confirmed = Some(false);
                            r.error = Some(e);
                            Action::Record(r)
                        }
                    },
                };
            }
            "UnsubscribeConfirmation" => r.kind = "unsubscribe".into(),
            _ => {
                r.kind = "notification".into();
                // The CloudWatch alarm JSON is the SNS `Message` (a string).
                if let Some(m) = str_of(&v, "Message") {
                    if let Ok(alarm) = serde_json::from_str::<Value>(&m) {
                        r.alert = str_of(&alarm, "AlarmName");
                        r.state = str_of(&alarm, "NewStateValue");
                        let mut p = v.clone();
                        p["Message"] = alarm;
                        r.payload = p;
                    }
                }
            }
        }
        return Action::Record(r);
    }
    if let Some(incident) = v.get("incident").filter(|i| i.is_object()) {
        r.provider = "gcp".into();
        r.kind = "notification".into();
        r.alert = str_of(incident, "policy_name").or_else(|| str_of(incident, "condition_name"));
        r.state = str_of(incident, "state");
        r.subject = str_of(incident, "summary");
    }
    Action::Record(r)
}

// ---------------------------------------------------------------------------
// The server

struct Sink {
    file: PathBuf,
    root: PathBuf,
    lock: tokio::sync::Mutex<()>,
    http: reqwest::Client,
}

impl Sink {
    async fn append(&self, r: &Record) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(r).map_err(std::io::Error::other)?;
        line.push(b'\n');
        let _g = self.lock.lock().await;
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts.open(&self.file)?;
        f.write_all(&line)
    }
}

async fn deliver(
    State(sink): State<Arc<Sink>>,
    UrlPath(name): UrlPath<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    let now = infra_sandbox::util::now_rfc3339();
    let (record, status) = match classify(&name, query.as_deref(), &headers, &body, now) {
        Action::Record(r) => {
            let refused = r.kind == "confirmation" && r.confirmed == Some(false);
            (r, if refused { StatusCode::FORBIDDEN } else { StatusCode::OK })
        }
        Action::Confirm(mut r, url) => {
            match sink.http.get(&url).send().await {
                Ok(resp) if resp.status().is_success() => r.confirmed = Some(true),
                Ok(resp) => {
                    r.confirmed = Some(false);
                    r.error = Some(format!("the SubscribeURL answered {}", resp.status()));
                }
                Err(e) => {
                    r.confirmed = Some(false);
                    r.error = Some(format!("the SubscribeURL could not be fetched: {e}"));
                }
            }
            (r, StatusCode::OK)
        }
    };
    match sink.append(&record).await {
        Ok(()) => status,
        Err(e) => {
            eprintln!("notify-sink: could not write {}: {e}", sink.file.display());
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

async fn health(State(sink): State<Arc<Sink>>) -> axum::Json<Value> {
    axum::Json(json!({"sink": "axiom-notify-sink", "sandboxDir": sink.root, "pid": std::process::id()}))
}

/// The sink's router, writing into the sandbox folder `root`.
pub fn router(root: &Path) -> Router {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(CONFIRM_TIMEOUT)
        .no_proxy()
        .build()
        .expect("a reqwest client with static settings");
    let sink = Arc::new(Sink { file: root.join(NOTIFICATIONS_FILE), root: root.to_path_buf(), lock: tokio::sync::Mutex::new(()), http });
    Router::new()
        .route("/notify/:name", post(deliver).put(deliver))
        .route(HEALTH_PATH, get(health))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(sink)
}

/// Serve the sink on an already bound loopback listener until the process ends.
pub async fn serve(listener: tokio::net::TcpListener, root: &Path) -> std::io::Result<()> {
    axum::serve(listener, router(root)).await
}

/// The hidden `axiom infra sandbox notify-sink --dir <sandbox> --port <port>`.
pub async fn run_process(root: &Path, port: u16) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    // The GCP metric pump (DC11-14) lives beside the sink: it idles until
    // the GCP sandbox target writes `metric-pump.json` (INT11).
    tokio::spawn(super::infra_metric_pump::run_from_config(root.to_path_buf()));
    serve(listener, root).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Lifecycle: one detached sink per sandbox, on a stable port

/// `notify-sink.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SinkRecord {
    /// The port, kept for every later start.
    pub port: u16,
    /// The running process, when one was started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<i32>,
}

/// The sink's base URL for a port.
pub fn base_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

fn read_record(root: &Path) -> Option<SinkRecord> {
    serde_json::from_slice(&std::fs::read(root.join(SINK_RECORD_FILE)).ok()?).ok()
}

fn write_record(root: &Path, r: &SinkRecord) -> std::result::Result<(), Fail> {
    let bytes = serde_json::to_vec_pretty(r).map_err(|e| Fail::new("AXINFRA_STATE_IO", e.to_string()))?;
    super::infra_engine::write_private(&root.join(SINK_RECORD_FILE), &bytes)
}

/// True when a sink for this sandbox folder answers on `port`.
pub async fn answers(root: &Path, port: u16) -> bool {
    let Ok(client) = reqwest::Client::builder().timeout(Duration::from_secs(2)).no_proxy().build() else { return false };
    let Ok(resp) = client.get(format!("{}{HEALTH_PATH}", base_url(port))).send().await else { return false };
    let Ok(v) = resp.json::<Value>().await else { return false };
    v["sink"] == "axiom-notify-sink" && v["sandboxDir"].as_str().is_some_and(|d| infra_sandbox::process::same_path(Path::new(d), root))
}

/// Make sure this sandbox's sink runs and return its base URL. Reuses a
/// running sink; otherwise starts one on the recorded port (a new port only
/// when the recorded one is taken by another program, with a warning).
pub async fn ensure(root: &Path) -> std::result::Result<String, Fail> {
    let recorded = read_record(root);
    if let Some(r) = &recorded {
        if answers(root, r.port).await {
            return Ok(base_url(r.port));
        }
    }
    std::fs::create_dir_all(root.join("logs")).map_err(|e| Fail::new("AXINFRA_STATE_IO", format!("create {}: {e}", root.display())))?;
    let port = match recorded.as_ref().map(|r| r.port) {
        Some(p) if infra_sandbox::process::port_is_free(p) => p,
        old => {
            let p = infra_sandbox::process::free_port().map_err(|e| Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("no free port for the notification sink: {e}")))?;
            if let Some(old) = old {
                eprintln!(
                    "warning: the notification sink's port {old} is taken by another program; it now listens on {p}. Subscriptions made on {old} are fixed by `axiom infra sandbox reset`"
                );
            }
            p
        }
    };
    let exe = std::env::current_exe().map_err(|e| Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("the notification sink cannot find this program: {e}")))?;
    let log = root.join("logs").join(SINK_LOG_FILE);
    let open = |p: &Path| std::fs::OpenOptions::new().create(true).append(true).open(p);
    let out = open(&log).map_err(|e| Fail::new("AXINFRA_STATE_IO", format!("open {}: {e}", log.display())))?;
    let err = out.try_clone().map_err(|e| Fail::new("AXINFRA_STATE_IO", format!("open {}: {e}", log.display())))?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["infra", "sandbox", "notify-sink", "--port", &port.to_string(), "--dir"])
        .arg(root)
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(err);
    // Its own process group: the sink outlives this command and a Ctrl-C
    // here does not reach it; `sandbox down` and `destroy` stop it.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn().map_err(|e| Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("the notification sink could not start: {e}")))?;
    let pid = child.id() as i32;
    write_record(root, &SinkRecord { port, pid: Some(pid) })?;
    let start = std::time::Instant::now();
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            let tail = infra_sandbox::supervisor::tail_lines(&log, 5);
            return Err(Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("the notification sink exited ({status}): {}", tail.trim())));
        }
        if answers(root, port).await {
            // Detached: dropping the handle neither waits for nor stops it.
            drop(child);
            return Ok(base_url(port));
        }
        if start.elapsed() > START_BUDGET {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Fail::new("AXINFRA_SANDBOX_NOT_READY", "the notification sink did not answer in time"));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// How long a stopping sink gets after SIGTERM before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(3);
/// How long `stop` waits for the process to be gone after SIGKILL.
const KILL_WAIT: Duration = Duration::from_secs(5);

/// True when `pid`'s command line is this sandbox's sink: the hidden
/// `infra sandbox notify-sink` with this `--port` and this `--dir`. Used when
/// the sink does not answer its health check in time (a loaded machine), so
/// the process is still found and stopped, and a reused pid is never
/// signalled.
fn is_sink_process(pid: i32, root: &Path, port: u16) -> bool {
    if pid <= 1 {
        return false;
    }
    let Ok(out) = std::process::Command::new("/bin/ps").args(["-ww", "-o", "command=", "-p", &pid.to_string()]).env_clear().output() else {
        return false;
    };
    let cmd = String::from_utf8_lossy(&out.stdout);
    let mut dirs = vec![root.display().to_string()];
    if let Ok(c) = root.canonicalize() {
        dirs.push(c.display().to_string());
    }
    cmd.contains("notify-sink") && cmd.contains(&format!("--port {port} ")) && dirs.iter().any(|d| cmd.contains(&format!("--dir {d}")))
}

/// Reap `pid` if it is a child of this process (no-op otherwise), so a
/// stopped sink never lingers as a zombie.
fn reap(pid: i32) {
    let _ = infra_sandbox::process::try_reap(pid);
    #[cfg(unix)]
    {
        let mut status = 0;
        // SAFETY: plain waitpid with WNOHANG on one pid; ECHILD (not our child) is ignored.
        let _ = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
    }
}

/// Stop this sandbox's sink, if one runs (the port stays recorded). Returns
/// the stopped pid.
///
/// The process is found through its health answer or, when that times out
/// (the sink is slow on a loaded machine), through its command line. It gets
/// SIGTERM, then SIGKILL after [`STOP_GRACE`], and is reaped: `stop` never
/// leaves the sink running.
pub async fn stop(root: &Path) -> Option<i32> {
    let r = read_record(root)?;
    let pid = if answers(root, r.port).await {
        infra_sandbox::process::port_listener(r.port).or(r.pid)
    } else {
        [infra_sandbox::process::port_listener(r.port), r.pid].into_iter().flatten().find(|p| is_sink_process(*p, root, r.port))
    };
    let Some(pid) = pid else {
        if r.pid.is_some() {
            let _ = write_record(root, &SinkRecord { port: r.port, pid: None });
        }
        return None;
    };
    stop_pid(pid);
    let _ = write_record(root, &SinkRecord { port: r.port, pid: None });
    Some(pid)
}

/// SIGTERM to the sink's group, SIGKILL after the grace, then wait for it to
/// be gone and reap it.
fn stop_pid(pid: i32) {
    use infra_sandbox::process;
    if !process::terminate_group(pid, pid, STOP_GRACE) {
        // Not its own group leader, or still alive after the group SIGKILL.
        #[cfg(unix)]
        // SAFETY: SIGKILL to one pid that was checked to be this sandbox's sink.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
        reap(pid);
        if !process::wait_gone(pid, KILL_WAIT) {
            eprintln!("warning: the notification sink (pid {pid}) did not exit after SIGKILL");
        }
    }
    reap(pid);
}

/// Whether the plan has a `notification` on this provider (the sink is only
/// started when one needs it).
pub fn plan_needs_sink(plan: &infra_model::plan::Plan, provider: &str) -> bool {
    plan.resources.iter().any(|r| r.provider == provider && r.kind == infra_model::enums::ResourceKind::Notification)
}

// ---------------------------------------------------------------------------
// `axiom infra sandbox show notifications`

/// Read every record of the file (bad lines are skipped).
pub fn read_records(root: &Path) -> Vec<Record> {
    let Ok(text) = std::fs::read_to_string(root.join(NOTIFICATIONS_FILE)) else { return Vec::new() };
    text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

/// Whether this sandbox's sink confirmed the subscription of notification
/// `name` (the row name, `notification.ops` → `ops`): the latest
/// confirmation record for it, on `topic` when the row names its topic, says
/// confirmed. The engine records a notification's `status` at apply time,
/// often before the sink has confirmed; `status` reads this instead of
/// calling the emulator.
pub fn sink_confirmed(records: &[Record], name: &str, topic: Option<&str>) -> bool {
    records
        .iter()
        .rev()
        .filter(|r| r.kind == "confirmation" && r.notification == name)
        .find(|r| topic.is_none_or(|t| r.payload.get("TopicArn").and_then(Value::as_str) == Some(t)))
        .is_some_and(|r| r.confirmed == Some(true))
}

/// The DC11-12 fidelity sentence, once per distinct declared target.
pub fn notes(records: &[Record]) -> Vec<String> {
    let mut targets: Vec<&str> = records.iter().filter_map(|r| r.target.as_deref()).collect();
    targets.sort_unstable();
    targets.dedup();
    let mut out: Vec<String> = targets.iter().map(|t| format!("Notifications were delivered to the local sink, not to `{t}`.")).collect();
    if out.is_empty() {
        out.push("Notifications in a sandbox are delivered to the local sink, never to their declared target.".into());
    }
    out
}

/// One human line.
pub fn line(r: &Record) -> String {
    let who = match (&r.channel, &r.target) {
        (Some(c), Some(t)) => format!("{c} {t}"),
        (None, Some(t)) => t.clone(),
        _ => "-".into(),
    };
    let what = match r.kind.as_str() {
        "confirmation" => match (r.confirmed, &r.error) {
            (Some(true), _) => "subscription confirmed".to_owned(),
            (_, Some(e)) => format!("subscription not confirmed: {e}"),
            _ => "subscription not confirmed".to_owned(),
        },
        "unsubscribe" => "unsubscribed".to_owned(),
        _ => match (&r.alert, &r.state) {
            (Some(a), Some(s)) => format!("{a} {s}"),
            (Some(a), None) => a.clone(),
            (None, Some(s)) => s.clone(),
            (None, None) => r.subject.clone().unwrap_or_else(|| "delivery".into()),
        },
    };
    format!("{:<20}  {:<16}  {:<12}  {:<34}  {}", r.received_at, r.notification, r.kind, who, what)
}

/// The header of the human table.
pub fn header() -> String {
    format!("{:<20}  {:<16}  {:<12}  {:<34}  {}", "RECEIVED", "NOTIFICATION", "KIND", "WOULD HAVE NOTIFIED", "ALERT / STATE")
}

/// `show notifications`: the last `limit` records, as an
/// `axiom-sandbox-show/v1` document with `view: "notifications"`.
pub fn show(root: &Path, env: &str, limit: u32) -> Res {
    let records = read_records(root);
    let skip = records.len().saturating_sub(limit.max(1) as usize);
    let shown = &records[skip..];
    let notes = notes(&records);
    let doc = super::infra_show::ShowDoc {
        format: super::infra_show::SHOW_FORMAT.into(),
        environment: env.to_owned(),
        resource: SHOW_WORD.into(),
        kind: SHOW_WORD.into(),
        provider: "sandbox".into(),
        physical_name: Some(root.join(NOTIFICATIONS_FILE).display().to_string()),
        view: SHOW_WORD.into(),
        items: shown.iter().map(|r| serde_json::to_value(r).unwrap_or(Value::Null)).collect(),
        next: None,
        truncated: skip > 0,
        notes: notes.clone(),
    };
    let mut human = if shown.is_empty() {
        format!("No notifications have reached the local sink of `{env}` yet.\n")
    } else {
        let mut h = format!("{}\n", header());
        for r in shown {
            h.push_str(&line(r));
            h.push('\n');
        }
        if skip > 0 {
            h.push_str(&format!("({skip} earlier not shown; use --limit)\n"));
        }
        h
    };
    for n in &notes {
        human.push_str(n);
        human.push('\n');
    }
    let j = serde_json::to_value(&doc).map_err(|e| Fail::new("AXINFRA_CLI", e.to_string()))?;
    Ok(Done::ok(j, human.trim_end().to_owned()))
}

/// `show notifications --follow`: print the last `limit`, then each new
/// record as it arrives (one JSON line each with `--json`), until Ctrl-C.
pub async fn follow(root: &Path, env: &str, limit: u32, as_json: bool) -> std::result::Result<(), Fail> {
    let file = root.join(NOTIFICATIONS_FILE);
    let records = read_records(root);
    let skip = records.len().saturating_sub(limit.max(1) as usize);
    if as_json {
        for r in &records[skip..] {
            println!("{}", serde_json::to_string(r).unwrap_or_default());
        }
    } else {
        println!("{}", header());
        for r in &records[skip..] {
            println!("{}", line(r));
        }
        eprintln!("Following the local notification sink of `{env}`; Ctrl-C stops.");
    }
    let mut at = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
    let mut partial = String::new();
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = tokio::time::sleep(Duration::from_millis(300)) => {}
        }
        let len = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
        if len < at {
            at = 0; // replaced (sandbox destroyed and started again)
            partial.clear();
        }
        if len == at {
            continue;
        }
        use std::io::{Read, Seek};
        let Ok(mut f) = std::fs::File::open(&file) else { continue };
        let mut buf = Vec::new();
        if f.seek(std::io::SeekFrom::Start(at)).is_err() || f.read_to_end(&mut buf).is_err() {
            continue;
        }
        at += buf.len() as u64;
        partial.push_str(&String::from_utf8_lossy(&buf));
        while let Some(i) = partial.find('\n') {
            let l: String = partial.drain(..=i).collect();
            let Ok(r) = serde_json::from_str::<Record>(l.trim_end()) else { continue };
            if as_json {
                println!("{}", serde_json::to_string(&r).unwrap_or_default());
            } else {
                println!("{}", line(&r));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for (k, v) in pairs {
            m.insert(*k, v.parse().unwrap());
        }
        m
    }

    #[test]
    fn query_keeps_only_channel_and_target() {
        let (c, t) = declared(Some("channel=webhook&target=https%3A%2F%2Fhooks.example.com%2Fx%3Fa%3Db&auth_token=s3cret"));
        assert_eq!(c.as_deref(), Some("webhook"));
        assert_eq!(t.as_deref(), Some("https://hooks.example.com/x?a=b"));
        let r = match classify("ops", Some("channel=email&target=ops%40example.com&auth_token=s3cret"), &HeaderMap::new(), b"{}", "t".into()) {
            Action::Record(r) => r,
            other => panic!("{other:?}"),
        };
        assert!(!serde_json::to_string(&r).unwrap().contains("s3cret"), "a webhook token is never written");
        assert_eq!(r.target.as_deref(), Some("ops@example.com"));
    }

    #[test]
    fn loopback_subscribe_url_is_confirmed() {
        let body = json!({"Type": "SubscriptionConfirmation", "TopicArn": "arn:aws:sns:us-east-1:000000000000:t",
                          "SubscribeURL": "http://127.0.0.1:4566/?Action=ConfirmSubscription&TopicArn=x&Token=y"});
        let a = classify("ops", Some("channel=email&target=a%40b.c"), &h(&[("x-amz-sns-message-type", "SubscriptionConfirmation")]), body.to_string().as_bytes(), "t".into());
        match a {
            Action::Confirm(r, url) => {
                assert_eq!(r.kind, "confirmation");
                assert_eq!(r.provider, "aws");
                assert!(url.starts_with("http://127.0.0.1:4566/"));
            }
            other => panic!("{other:?}"),
        }
        // localhost and ::1 are loopback too.
        assert!(check_subscribe_url("http://localhost:4566/?x").is_ok());
        assert!(check_subscribe_url("http://[::1]:4566/?x").is_ok());
    }

    #[test]
    fn non_loopback_subscribe_url_is_refused() {
        for url in [
            "https://sns.us-east-1.amazonaws.com/?Action=ConfirmSubscription",
            "http://10.0.0.5:4566/",
            "http://127.0.0.1.evil.example/",
            "http://user@127.0.0.1:4566/",
            "file:///etc/passwd",
            "",
        ] {
            let body = json!({"Type": "SubscriptionConfirmation", "TopicArn": "arn:aws:sns:us-east-1:0:t", "SubscribeURL": url});
            match classify("ops", None, &HeaderMap::new(), body.to_string().as_bytes(), "t".into()) {
                Action::Record(r) => {
                    assert_eq!(r.kind, "confirmation", "{url}");
                    assert_eq!(r.confirmed, Some(false), "{url}");
                    assert!(r.error.is_some(), "{url}");
                }
                other => panic!("{url}: {other:?}"),
            }
        }
    }

    #[test]
    fn sns_alarm_notification_is_parsed() {
        let alarm = json!({"AlarmName": "ax-shop-dev-dlq", "NewStateValue": "ALARM", "OldStateValue": "OK"});
        let body = json!({"Type": "Notification", "TopicArn": "arn:aws:sns:us-east-1:0:t", "Subject": "ALARM: dlq", "Message": alarm.to_string()});
        match classify("ops", Some("channel=email&target=ops%40example.com"), &h(&[("x-amz-sns-message-type", "Notification")]), body.to_string().as_bytes(), "t".into()) {
            Action::Record(r) => {
                assert_eq!((r.provider.as_str(), r.kind.as_str()), ("aws", "notification"));
                assert_eq!(r.alert.as_deref(), Some("ax-shop-dev-dlq"));
                assert_eq!(r.state.as_deref(), Some("ALARM"));
                assert_eq!(r.payload["Message"]["OldStateValue"], "OK", "Message kept, parsed");
                assert!(line(&r).contains("ax-shop-dev-dlq ALARM"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn gcp_webhook_incident_is_parsed() {
        let body = json!({"version": "1.2", "incident": {"policy_name": "dlq", "state": "open", "summary": "num_undelivered_messages above 0"}});
        match classify("ops", Some("channel=webhook&target=https%3A%2F%2Fh.example.com&auth_token=t0k"), &HeaderMap::new(), body.to_string().as_bytes(), "t".into()) {
            Action::Record(r) => {
                assert_eq!((r.provider.as_str(), r.kind.as_str()), ("gcp", "notification"));
                assert_eq!((r.alert.as_deref(), r.state.as_deref()), (Some("dlq"), Some("open")));
            }
            other => panic!("{other:?}"),
        }
        // A body of no known shape is still recorded, as text.
        match classify("ops", None, &HeaderMap::new(), b"plain words", "t".into()) {
            Action::Record(r) => assert_eq!((r.kind.as_str(), r.payload.as_str()), ("delivery", Some("plain words"))),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn notes_name_each_target_once() {
        let r = |t: &str| Record { target: Some(t.into()), ..Default::default() };
        let n = notes(&[r("b@x.y"), r("a@x.y"), r("b@x.y")]);
        assert_eq!(n, vec!["Notifications were delivered to the local sink, not to `a@x.y`.", "Notifications were delivered to the local sink, not to `b@x.y`."]);
        assert_eq!(notes(&[]).len(), 1);
    }

    #[test]
    fn sink_confirmed_reads_the_latest_confirmation_of_the_topic() {
        let c = |name: &str, topic: &str, ok: bool| Record {
            notification: name.into(),
            kind: "confirmation".into(),
            confirmed: Some(ok),
            payload: json!({"Type": "SubscriptionConfirmation", "TopicArn": topic}),
            ..Default::default()
        };
        let recs = vec![c("ops", "arn:t1", false), c("ops", "arn:t1", true), c("oncall", "arn:t2", false), c("ops", "arn:old", false)];
        assert!(sink_confirmed(&recs, "ops", Some("arn:t1")), "the later confirmation wins");
        assert!(!sink_confirmed(&recs, "ops", None), "without a topic the latest record (arn:old, refused) counts");
        assert!(!sink_confirmed(&recs, "oncall", Some("arn:t2")));
        assert!(!sink_confirmed(&recs, "ops", Some("arn:other")), "another topic's confirmation does not count");
        assert!(!sink_confirmed(&recs, "missing", None));
        let delivery = Record { notification: "x".into(), kind: "notification".into(), confirmed: Some(true), ..Default::default() };
        assert!(!sink_confirmed(&[delivery], "x", None), "only confirmation records count");
    }

    /// C11-9 follow-up: a sink that does not answer its health check (a
    /// loaded machine) is still found by its command line, killed after the
    /// grace when it ignores SIGTERM, and reaped; a recorded pid that is not
    /// this sandbox's sink is never signalled.
    #[cfg(unix)]
    #[tokio::test]
    async fn stop_kills_a_sink_that_does_not_answer() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let port = infra_sandbox::process::free_port().unwrap();
        let spawn = |argv0: &str, port: u16, root: &Path| {
            let mut cmd = std::process::Command::new("/bin/sh");
            cmd.args(["-c", "trap '' TERM; while :; do sleep 1; done", argv0, "--port", &port.to_string(), "--dir"]).arg(root);
            std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
            cmd.spawn().unwrap()
        };
        // Not this sandbox's sink (another program reused the pid): left alone.
        let mut other = spawn("something-else", port, &root);
        write_record(&root, &SinkRecord { port, pid: Some(other.id() as i32) }).unwrap();
        assert_eq!(stop(&root).await, None);
        assert!(other.try_wait().unwrap().is_none(), "a foreign process is not signalled");
        assert_eq!(read_record(&root).unwrap().pid, None);
        let _ = other.kill();
        let _ = other.wait();

        // This sandbox's sink, silent on its port and ignoring SIGTERM.
        let child = spawn("notify-sink", port, &root);
        let pid = child.id() as i32;
        write_record(&root, &SinkRecord { port, pid: Some(pid) }).unwrap();
        let t = std::time::Instant::now();
        assert_eq!(stop(&root).await, Some(pid));
        assert!(t.elapsed() >= STOP_GRACE, "SIGTERM was ignored, so it was killed after the grace");
        assert!(!infra_sandbox::process::alive(pid), "the sink is gone and reaped");
        // SAFETY: probe only.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "no zombie left");
        assert_eq!(read_record(&root).unwrap(), SinkRecord { port, pid: None });
        drop(child);
    }

    /// End to end on loopback: a fake SNS confirms through the sink, the
    /// sink refuses a non-loopback SubscribeURL without fetching it, and
    /// records a delivery; `show` renders the file.
    #[tokio::test]
    async fn sink_confirms_refuses_and_records() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        // A fake SNS confirm endpoint that counts GETs.
        let hits = Arc::new(AtomicUsize::new(0));
        let h2 = hits.clone();
        let sns = Router::new().route(
            "/confirm",
            get(move || {
                let h = h2.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    "<ConfirmSubscriptionResponse/>"
                }
            }),
        );
        let sns_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sns_port = sns_l.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(sns_l, sns).await.unwrap() });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let r2 = root.clone();
        tokio::spawn(async move { serve(l, &r2).await.unwrap() });
        assert!(answers(&root, port).await, "health names this sandbox");
        assert!(!answers(Path::new("/elsewhere"), port).await, "and no other");

        let c = reqwest::Client::new();
        let url = format!("{}/notify/ops?channel=email&target=ops%40example.com", base_url(port));
        let post = |b: Value| c.post(&url).header("x-amz-sns-message-type", b["Type"].as_str().unwrap().to_owned()).body(b.to_string()).send();
        let ok = post(json!({"Type": "SubscriptionConfirmation", "TopicArn": "arn:aws:sns:us-east-1:0:t", "SubscribeURL": format!("http://127.0.0.1:{sns_port}/confirm")})).await.unwrap();
        assert_eq!(ok.status(), 200);
        let refused = post(json!({"Type": "SubscriptionConfirmation", "TopicArn": "arn:aws:sns:us-east-1:0:t", "SubscribeURL": "http://192.0.2.1/confirm"})).await.unwrap();
        assert_eq!(refused.status(), 403);
        let alarm = json!({"AlarmName": "dlq", "NewStateValue": "ALARM"});
        let n = post(json!({"Type": "Notification", "TopicArn": "arn:aws:sns:us-east-1:0:t", "Message": alarm.to_string()})).await.unwrap();
        assert_eq!(n.status(), 200);
        assert_eq!(hits.load(Ordering::SeqCst), 1, "only the loopback SubscribeURL was fetched");

        let recs = read_records(&root);
        assert_eq!(recs.len(), 3);
        assert_eq!(recs[0].confirmed, Some(true));
        assert_eq!(recs[1].confirmed, Some(false));
        assert!(recs[1].error.as_deref().unwrap().contains("not on loopback"));
        assert_eq!((recs[2].alert.as_deref(), recs[2].state.as_deref()), (Some("dlq"), Some("ALARM")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(root.join(NOTIFICATIONS_FILE)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let done = show(&root, "dev", 2).unwrap();
        assert_eq!(done.json["view"], "notifications");
        assert_eq!(done.json["items"].as_array().unwrap().len(), 2);
        assert_eq!(done.json["truncated"], true);
        assert!(done.human.contains("Notifications were delivered to the local sink, not to `ops@example.com`."));
        // A body over the limit is refused, not recorded.
        let big = c.post(&url).body(vec![b'x'; MAX_BODY + 1]).send().await.unwrap();
        assert_eq!(big.status(), 413);
        assert_eq!(read_records(&root).len(), 3);
    }
}
