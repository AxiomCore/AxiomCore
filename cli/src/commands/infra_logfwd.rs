//! The sandbox log forwarder (IF11 DC11-2): the backend's log lines go to the
//! terminal, to a local file and to the emulator's log service, so that
//! `axiom infra logs` reads them through the same code a live environment
//! uses (DC11-1).
//!
//! * **What is forwarded.** The backend's **stderr**, where the server writes
//!   its structured operator lines and the `request.completed` access line
//!   (DC11-5, DC11-6). `axiom run` serves the backend in this process, so the
//!   forwarder takes over file descriptor 2 with a pipe ([`capture_stderr`]);
//!   the backend child of `axiom run --watch` and of `axiom test --sandbox` is
//!   itself an `axiom run`, so it forwards its own output the same way.
//!   Stdout is not forwarded: it carries the development API key.
//! * **Tee.** Every line is written, in this order, to the terminal (the
//!   stderr the process had before), to `<sandbox>/logs/workload-<name>.log`
//!   (rotated at 10 MiB, 3 old files kept), and offered to the batcher. Only
//!   the last step can lose a line.
//! * **Batching.** A batch is sent after 1 s or 256 lines, whichever comes
//!   first, and never holds more than 1 MiB or 10,000 events (the
//!   `PutLogEvents` limits). Timestamps are the receipt time, never earlier
//!   than the line before. CloudWatch Logs gets `PutLogEvents` into one log
//!   stream per process (no sequence token); Cloud Logging gets `entries:write`
//!   with the entry label `workload=<name>` (the reader's convention, GCP-D62).
//! * **Back-pressure.** The backend never waits for the log service: lines are
//!   offered to a bounded queue and dropped when it is full. A failed send
//!   drops its batch, and for 5 s after a failure lines are dropped without a
//!   call. Drops are counted: a `forwarder.dropped` line goes to the terminal
//!   and the file (at most every 5 s), and the totals are kept in
//!   `<sandbox>/logs/forwarder-<name>.json` for `axiom doctor` (C11-10).
//! * **Where to.** The `logGroup.<workload>` row of the environment's state
//!   names the group and its provider. Without that row, without a running
//!   emulator, or for the development workload `_dev` (no row), lines go to
//!   the terminal and the file only. Only loopback endpoints are used; the
//!   AWS sandbox is reached with its deployer key (DC11-8).
use super::infra_engine::CLI_VERSION;
use super::infra_sandbox as sbx;
use infra_aws::logs::AwsLogSource;
use infra_model::driver::{emulated_endpoint_authority, Ctx};
use infra_model::enums::ProviderKind;
use infra_model::identity::Ownership;
use infra_model::Mode;
use infra_sandbox::config::{Mode as SandboxMode, SandboxPaths};
use infra_sandbox::supervisor::{Liveness, Supervisor};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The local file rotates when it would grow past this size.
pub(super) const ROTATE_BYTES: u64 = 10 * 1024 * 1024;
/// Rotated files kept (`.1` newest to `.3` oldest).
pub(super) const ROTATE_KEEP: usize = 3;
/// A batch is sent at the latest this long after its first line.
pub(super) const FLUSH_INTERVAL: Duration = Duration::from_secs(1);
/// A batch is sent when it holds this many lines.
pub(super) const BATCH_LINES: usize = 256;
/// `PutLogEvents` limit: bytes per call (message bytes + 26 per event).
pub(super) const BATCH_BYTES: usize = 1_048_576;
/// `PutLogEvents` limit: events per call.
pub(super) const BATCH_EVENTS: usize = 10_000;
/// Per-event overhead counted by CloudWatch Logs.
const EVENT_OVERHEAD: usize = 26;
/// Largest message of one event (256 KiB minus the overhead); longer lines
/// are cut when forwarded (the file keeps them whole).
pub(super) const MAX_MESSAGE_BYTES: usize = 262_144 - EVENT_OVERHEAD;
/// Lines waiting for the sender; more are dropped.
pub(super) const QUEUE_LINES: usize = 4096;
/// One call to the log service.
const CALL_TIMEOUT: Duration = Duration::from_secs(3);
/// After a failed send, lines are dropped without a call for this long.
pub(super) const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(5);
/// A `forwarder.dropped` line at most this often.
const DROP_REPORT_EVERY: Duration = Duration::from_secs(5);
/// The stats file is written at most this often while lines flow.
const STATS_EVERY: Duration = Duration::from_secs(1);
/// Format of the stats file.
pub(super) const STATS_FORMAT: &str = "axiom-log-forwarder/v1";
/// The Cloud Logging log the forwarder writes (`projects/<p>/logs/<this>`).
pub(super) const GCP_LOG_ID: &str = "axiom-workload";
/// The entry label the GCP reader filters on (GCP-D62).
pub(super) const WORKLOAD_LABEL: &str = "workload";

/// The local file of a workload's lines.
pub(super) fn workload_log(paths: &SandboxPaths, workload: &str) -> PathBuf {
    paths.logs().join(format!("workload-{workload}.log"))
}

/// The stats file of a workload's forwarder.
pub(super) fn stats_path(paths: &SandboxPaths, workload: &str) -> PathBuf {
    paths.logs().join(format!("forwarder-{workload}.json"))
}

/// Every forwarder stats file of a sandbox.
pub(super) fn stats_files(paths: &SandboxPaths) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(paths.logs())
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("forwarder-") && n.ends_with(".json")))
        .collect();
    out.sort();
    out
}

/// Every current (not rotated) workload log file of a sandbox.
pub(super) fn workload_logs(paths: &SandboxPaths) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(paths.logs())
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("workload-") && n.ends_with(".log")))
        .collect();
    out.sort();
    out
}

// ---------------------------------------------------------------------------
// Stats

/// What `forwarder-<name>.json` holds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ForwarderStats {
    pub format: String,
    pub workload: String,
    /// `cloudwatchLogs`, `cloudLogging` or `file` (no log service).
    pub destination: String,
    /// The log group (AWS) or log id (GCP); absent for `file`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Why lines go to the file only, when they do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_only_because: Option<String>,
    pub pid: u32,
    pub started_at: String,
    pub updated_at: String,
    /// Lines the log service accepted.
    pub forwarded: u64,
    /// Lines that never reached it (queue full, failed send, retry pause).
    pub dropped: u64,
    /// The last send error, redacted (no credential is ever in it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// False once the process has stopped forwarding.
    pub running: bool,
}

impl ForwarderStats {
    /// Read a stats file; `None` when absent or unreadable.
    pub(super) fn read(path: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    /// True while the process that wrote it is alive and forwarding.
    pub(super) fn live(&self) -> bool {
        self.running && infra_sandbox::process::alive(self.pid as i32)
    }
}

/// Counters shared by the tee (queue-full drops) and the sender.
struct Shared {
    forwarded: AtomicU64,
    dropped: AtomicU64,
    stats: Mutex<StatsWriter>,
}

struct StatsWriter {
    path: PathBuf,
    doc: ForwarderStats,
    written: Option<Instant>,
}

impl Shared {
    fn new(path: PathBuf, doc: ForwarderStats) -> Arc<Self> {
        let s = Arc::new(Self { forwarded: AtomicU64::new(0), dropped: AtomicU64::new(0), stats: Mutex::new(StatsWriter { path, doc, written: None }) });
        s.save(true, None, true);
        s
    }

    fn drop_lines(&self, n: u64) {
        self.dropped.fetch_add(n, Ordering::SeqCst);
    }

    /// Write the stats file (`force`, or at most every [`STATS_EVERY`]).
    fn save(&self, force: bool, error: Option<String>, running: bool) {
        let mut w = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        if error.is_some() {
            w.doc.last_error = error;
        }
        if !force && w.written.is_some_and(|t| t.elapsed() < STATS_EVERY) {
            return;
        }
        w.doc.forwarded = self.forwarded.load(Ordering::SeqCst);
        w.doc.dropped = self.dropped.load(Ordering::SeqCst);
        w.doc.running = running;
        w.doc.updated_at = infra_sandbox::util::now_rfc3339();
        w.written = Some(Instant::now());
        if let Ok(bytes) = serde_json::to_vec_pretty(&w.doc) {
            let tmp = w.path.with_extension("json.tmp");
            if std::fs::write(&tmp, bytes).is_ok() {
                let _ = std::fs::rename(&tmp, &w.path);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Local file

/// An append-only file rotated at [`ROTATE_BYTES`], keeping [`ROTATE_KEEP`]
/// old files (`<file>.1` newest).
pub(super) struct RotatingFile {
    path: PathBuf,
    file: Option<std::fs::File>,
    size: u64,
    limit: u64,
}

impl RotatingFile {
    pub(super) fn open(path: PathBuf) -> Self {
        Self::with_limit(path, ROTATE_BYTES)
    }

    pub(super) fn with_limit(path: PathBuf, limit: u64) -> Self {
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        Self { path, file: None, size, limit }
    }

    fn rotated(&self, n: usize) -> PathBuf {
        let mut s = self.path.clone().into_os_string();
        s.push(format!(".{n}"));
        PathBuf::from(s)
    }

    fn rotate(&mut self) {
        self.file = None;
        let _ = std::fs::remove_file(self.rotated(ROTATE_KEEP));
        for n in (1..ROTATE_KEEP).rev() {
            let _ = std::fs::rename(self.rotated(n), self.rotated(n + 1));
        }
        let _ = std::fs::rename(&self.path, self.rotated(1));
        self.size = 0;
    }

    /// Append one line (a newline is added). Errors are ignored: the file is
    /// a convenience, never a reason to stop the backend.
    pub(super) fn write_line(&mut self, line: &str) {
        let len = line.len() as u64 + 1;
        if self.size > 0 && self.size + len > self.limit {
            self.rotate();
        }
        // The file was deleted (or moved) under us: start a new one at the
        // path instead of appending to the unlinked inode (INT11).
        if self.file.is_some() && !self.path.exists() {
            self.file = None;
            self.size = 0;
        }
        if self.file.is_none() {
            if let Some(dir) = self.path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            self.file = std::fs::OpenOptions::new().create(true).append(true).open(&self.path).ok();
        }
        if let Some(f) = &mut self.file {
            if f.write_all(line.as_bytes()).and_then(|_| f.write_all(b"\n")).is_ok() {
                self.size += len;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Batching

/// One line on its way to the log service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Line {
    /// Receipt time, Unix ms.
    pub time_ms: i64,
    pub text: String,
}

/// The message of a line as forwarded: cut to [`MAX_MESSAGE_BYTES`] on a
/// character boundary.
pub(super) fn message(text: &str) -> &str {
    if text.len() <= MAX_MESSAGE_BYTES {
        return text;
    }
    let mut end = MAX_MESSAGE_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Collects lines into batches (pure; the sender drives the clock).
#[derive(Default)]
pub(super) struct Batcher {
    lines: Vec<Line>,
    bytes: usize,
    first_at: Option<Instant>,
    last_ms: i64,
}

impl Batcher {
    /// Add a line. Returns a full batch when this line completes one (256
    /// lines), or the batch before it when this line would break the byte
    /// or event limit (the line then starts the next batch).
    pub(super) fn push(&mut self, mut line: Line, now: Instant) -> Option<Vec<Line>> {
        // Timestamps never go backwards (CloudWatch Logs wants them sorted).
        line.time_ms = line.time_ms.max(self.last_ms);
        self.last_ms = line.time_ms;
        let size = message(&line.text).len() + EVENT_OVERHEAD;
        let mut out = None;
        if !self.lines.is_empty() && (self.bytes + size > BATCH_BYTES || self.lines.len() + 1 > BATCH_EVENTS) {
            out = Some(self.take());
        }
        if self.lines.is_empty() {
            self.first_at = Some(now);
        }
        self.bytes += size;
        self.lines.push(line);
        if out.is_none() && self.lines.len() >= BATCH_LINES {
            out = Some(self.take());
        }
        out
    }

    /// When the open batch is due ([`FLUSH_INTERVAL`] after its first line).
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.first_at.map(|t| t + FLUSH_INTERVAL)
    }

    pub(super) fn take(&mut self) -> Vec<Line> {
        self.bytes = 0;
        self.first_at = None;
        std::mem::take(&mut self.lines)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

// ---------------------------------------------------------------------------
// Destinations

/// Where batches go.
pub(super) enum Destination {
    /// CloudWatch Logs (Floci).
    Aws { source: AwsLogSource, ctx: Box<Ctx>, group: String, stream: String, stream_ready: bool },
    /// Cloud Logging (floci-gcp), no credential (emulator).
    Gcp { http: reqwest::Client, endpoint: String, project: String, workload: String },
}

impl Destination {
    fn kind(&self) -> &'static str {
        match self {
            Destination::Aws { .. } => "cloudwatchLogs",
            Destination::Gcp { .. } => "cloudLogging",
        }
    }

    fn group(&self) -> String {
        match self {
            Destination::Aws { group, .. } => group.clone(),
            Destination::Gcp { project, .. } => format!("projects/{project}/logs/{GCP_LOG_ID}"),
        }
    }

    /// Send one batch. Returns how many lines the service refused (they are
    /// counted as dropped), or an error naming what failed.
    pub(super) async fn send(&mut self, batch: &[Line]) -> Result<u64, String> {
        match self {
            Destination::Aws { source, ctx, group, stream, stream_ready } => {
                if !*stream_ready {
                    match source.call(ctx, "CreateLogStream", json!({"logGroupName": group, "logStreamName": stream})).await {
                        Ok(_) => {}
                        Err(e) if e.provider_code == "ResourceAlreadyExistsException" => {}
                        Err(e) => return Err(format!("CreateLogStream: {} ({})", e.provider_code, e.message)),
                    }
                    *stream_ready = true;
                }
                let v = source
                    .call(ctx, "PutLogEvents", put_log_events_body(group, stream, batch))
                    .await
                    .map_err(|e| {
                        if e.provider_code == "ResourceNotFoundException" {
                            // The group or stream went away (sandbox reset): make the stream again next time.
                            *stream_ready = false;
                        }
                        format!("PutLogEvents: {} ({})", e.provider_code, e.message)
                    })?;
                Ok(rejected(&v, batch.len()))
            }
            Destination::Gcp { http, endpoint, project, workload } => {
                let url = format!("{}/v2/entries:write", endpoint.trim_end_matches('/'));
                let resp = http
                    .post(&url)
                    .json(&entries_write_body(project, workload, batch))
                    .send()
                    .await
                    .map_err(|e| format!("entries:write: {}", e.without_url()))?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    return Err(format!("entries:write: HTTP {} ({})", status.as_u16(), body.chars().take(200).collect::<String>()));
                }
                Ok(0)
            }
        }
    }
}

/// The `PutLogEvents` request of a batch (sequence-token free).
pub(super) fn put_log_events_body(group: &str, stream: &str, batch: &[Line]) -> Value {
    let events: Vec<Value> = batch.iter().map(|l| json!({"timestamp": l.time_ms, "message": message(&l.text)})).collect();
    json!({"logGroupName": group, "logStreamName": stream, "logEvents": events})
}

/// Lines `PutLogEvents` refused (`rejectedLogEventsInfo`): events before
/// `tooOldLogEventEndIndex`, from `tooNewLogEventStartIndex`, and before
/// `expiredLogEventEndIndex`.
pub(super) fn rejected(v: &Value, n: usize) -> u64 {
    let Some(info) = v.get("rejectedLogEventsInfo") else { return 0 };
    let idx = |k: &str| info.get(k).and_then(Value::as_u64).map(|x| (x as usize).min(n));
    let mut refused = vec![false; n];
    for end in [idx("tooOldLogEventEndIndex"), idx("expiredLogEventEndIndex")].into_iter().flatten() {
        refused[..end].iter_mut().for_each(|r| *r = true);
    }
    if let Some(start) = idx("tooNewLogEventStartIndex") {
        refused[start..].iter_mut().for_each(|r| *r = true);
    }
    refused.iter().filter(|r| **r).count() as u64
}

/// The `entries:write` request of a batch: a JSON object line becomes
/// `jsonPayload` (with its `severity`), anything else `textPayload`; every
/// entry carries the label `workload=<name>`.
pub(super) fn entries_write_body(project: &str, workload: &str, batch: &[Line]) -> Value {
    let entries: Vec<Value> = batch
        .iter()
        .map(|l| {
            let mut e = json!({"timestamp": infra_model::logs::rfc3339_ms(l.time_ms)});
            match serde_json::from_str::<Value>(l.text.trim()) {
                Ok(Value::Object(m)) => {
                    if let Some(s) = m.get("severity").and_then(Value::as_str) {
                        e["severity"] = json!(s);
                    }
                    e["jsonPayload"] = Value::Object(m);
                }
                _ => e["textPayload"] = json!(message(&l.text)),
            }
            e
        })
        .collect();
    json!({
        "logName": format!("projects/{project}/logs/{GCP_LOG_ID}"),
        "resource": {"type": "global", "labels": {"project_id": project}},
        "labels": {WORKLOAD_LABEL: workload},
        "entries": entries,
    })
}


// ---------------------------------------------------------------------------
// The tee and the sender

/// The `forwarder.dropped` line (an operator line, DC11-5 shape).
pub(super) fn dropped_line(workload: &str, count: u64, total: u64, why: &str) -> String {
    json!({
        "component": "forwarder",
        "event": "forwarder.dropped",
        "workload": workload,
        "count": count,
        "total": total,
        "reason": why,
        "severity": "WARNING",
    })
    .to_string()
}

/// Receives the backend's lines: terminal, file, queue.
pub(super) struct Tee<W: Write> {
    terminal: W,
    file: RotatingFile,
    queue: Option<tokio::sync::mpsc::Sender<Line>>,
    shared: Arc<Shared>,
    workload: String,
    reported: u64,
    reported_at: Option<Instant>,
}

impl<W: Write> Tee<W> {
    /// One line (without its newline).
    pub(super) fn line(&mut self, text: &str) {
        let _ = self.terminal.write_all(text.as_bytes());
        let _ = self.terminal.write_all(b"\n");
        let _ = self.terminal.flush();
        self.file.write_line(text);
        if let Some(q) = &self.queue {
            if !text.trim().is_empty() && q.try_send(Line { time_ms: now_ms(), text: text.to_owned() }).is_err() {
                self.shared.drop_lines(1);
            }
        }
        self.report_drops(false);
    }

    /// Write a `forwarder.dropped` line for drops not yet reported, at most
    /// every [`DROP_REPORT_EVERY`] unless `now`.
    fn report_drops(&mut self, now: bool) {
        let total = self.shared.dropped.load(Ordering::SeqCst);
        if total <= self.reported || (!now && self.reported_at.is_some_and(|t| t.elapsed() < DROP_REPORT_EVERY)) {
            return;
        }
        let why = {
            let w = self.shared.stats.lock().unwrap_or_else(|e| e.into_inner());
            w.doc.last_error.clone().unwrap_or_else(|| "the log service is not keeping up".into())
        };
        let line = dropped_line(&self.workload, total - self.reported, total, &why);
        let _ = self.terminal.write_all(line.as_bytes());
        let _ = self.terminal.write_all(b"\n");
        let _ = self.terminal.flush();
        self.file.write_line(&line);
        self.reported = total;
        self.reported_at = Some(Instant::now());
    }

    /// Read lines from `input` until it ends.
    pub(super) fn pump(&mut self, input: impl std::io::Read) {
        use std::io::BufRead;
        let mut reader = std::io::BufReader::new(input);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    while buf.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
                        buf.pop();
                    }
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    self.line(&text);
                }
            }
        }
        self.queue = None; // the sender sees the end, flushes and stops
        self.report_drops(true);
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// The sender loop: batches lines and sends them; never blocks the tee.
async fn send_loop(mut rx: tokio::sync::mpsc::Receiver<Line>, mut dest: Destination, shared: Arc<Shared>) {
    let mut batcher = Batcher::default();
    let mut paused_until: Option<Instant> = None;
    loop {
        let deadline = batcher.deadline();
        let next = tokio::select! {
            l = rx.recv() => Some(l),
            _ = async { match deadline { Some(d) => tokio::time::sleep_until(d.into()).await, None => std::future::pending().await } } => None,
        };
        let batch = match next {
            Some(Some(line)) => {
                if paused_until.is_some_and(|t| Instant::now() < t) {
                    shared.drop_lines(1);
                    continue;
                }
                match batcher.push(line, Instant::now()) {
                    Some(b) => b,
                    None => continue,
                }
            }
            Some(None) => {
                // The input ended: send what is left (bounded), then stop.
                if !batcher.is_empty() && paused_until.is_none_or(|t| Instant::now() >= t) {
                    let b = batcher.take();
                    deliver(&mut dest, &b, &shared, &mut paused_until).await;
                } else {
                    shared.drop_lines(batcher.take().len() as u64);
                }
                shared.save(true, None, false);
                return;
            }
            None => batcher.take(),
        };
        if batch.is_empty() {
            continue;
        }
        deliver(&mut dest, &batch, &shared, &mut paused_until).await;
    }
}

async fn deliver(dest: &mut Destination, batch: &[Line], shared: &Shared, paused_until: &mut Option<Instant>) {
    let n = batch.len() as u64;
    match tokio::time::timeout(CALL_TIMEOUT, dest.send(batch)).await {
        Ok(Ok(refused)) => {
            shared.forwarded.fetch_add(n - refused, Ordering::SeqCst);
            shared.drop_lines(refused);
            *paused_until = None;
            shared.save(false, None, true);
        }
        Ok(Err(e)) => {
            shared.drop_lines(n);
            *paused_until = Some(Instant::now() + RETRY_AFTER_FAILURE);
            shared.save(true, Some(e), true);
        }
        Err(_) => {
            shared.drop_lines(n);
            *paused_until = Some(Instant::now() + RETRY_AFTER_FAILURE);
            shared.save(true, Some(format!("{} did not answer within {} s", dest.kind(), CALL_TIMEOUT.as_secs())), true);
        }
    }
}

/// A running forwarder: the sender thread and the shared counters.
pub(super) struct Forwarder {
    shared: Arc<Shared>,
    sender: Option<std::thread::JoinHandle<()>>,
}

impl Forwarder {
    /// Start the sender for `dest` (or none: file only) and return the tee
    /// that feeds it.
    pub(super) fn start<W: Write>(paths: &SandboxPaths, workload: &str, dest: Result<Destination, String>, terminal: W) -> (Self, Tee<W>) {
        let _ = std::fs::create_dir_all(paths.logs());
        let (destination, group, because) = match &dest {
            Ok(d) => (d.kind().to_owned(), Some(d.group()), None),
            Err(why) => ("file".to_owned(), None, Some(why.clone())),
        };
        let doc = ForwarderStats {
            format: STATS_FORMAT.into(),
            workload: workload.into(),
            destination,
            group,
            file_only_because: because,
            pid: std::process::id(),
            started_at: infra_sandbox::util::now_rfc3339(),
            ..Default::default()
        };
        let shared = Shared::new(stats_path(paths, workload), doc);
        let (queue, sender) = match dest {
            Ok(d) => {
                let (tx, rx) = tokio::sync::mpsc::channel(QUEUE_LINES);
                let s = shared.clone();
                let handle = std::thread::Builder::new().name("axiom-log-forwarder".into()).spawn(move || {
                    if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
                        rt.block_on(send_loop(rx, d, s));
                    }
                });
                (Some(tx), handle.ok())
            }
            Err(_) => (None, None),
        };
        let tee = Tee { terminal, file: RotatingFile::open(workload_log(paths, workload)), queue, shared: shared.clone(), workload: workload.into(), reported: 0, reported_at: None };
        (Self { shared, sender }, tee)
    }

    /// Wait (at most `limit`) for the sender to send what is left; the tee
    /// must have ended first.
    pub(super) fn finish(mut self, limit: Duration) {
        if let Some(h) = self.sender.take() {
            let until = Instant::now() + limit;
            while !h.is_finished() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        self.shared.save(true, None, false);
    }
}

// ---------------------------------------------------------------------------
// Resolving the destination

/// The `logGroup.<workload>` row of an environment's state: physical name
/// and provider kind.
pub(super) fn log_group_row(infra_root: &Path, plan: &infra_model::plan::Plan, env: &str, workload: &str) -> Result<Option<(String, ProviderKind)>, String> {
    let cx = infra_engine::EnvContext::new(plan, env, None).map_err(|e| e.to_string())?;
    let store = infra_engine::LocalStateStore::new(infra_root.join(".axiom/infrastructure/state")).map_err(|e| e.to_string())?;
    use infra_engine::StateStore;
    let Some(state) = store.read(&cx.env_key).map_err(|e| e.to_string())? else { return Ok(None) };
    let id = infra_engine::derived::log_group_of(workload);
    Ok(state.resources.iter().find(|r| r.id == id).map(|r| (r.physical_name.clone(), r.provider_kind)))
}

/// The destination of a workload's lines in an emulated environment.
pub(super) async fn destination(infra_root: &Path, plan: &infra_model::plan::Plan, env: &str, workload: &str) -> Result<Destination, String> {
    let Some((group, kind)) = log_group_row(infra_root, plan, env, workload)? else {
        return Err(format!("no log group for `{workload}` in `{env}` (no logGroup.{workload} row)"));
    };
    let ownership = Ownership {
        project: plan.namespace.clone(),
        environment: env.into(),
        logical_id: infra_engine::derived::log_group_of(workload),
        instance_id: "forwarder".into(),
    };
    match kind {
        ProviderKind::Aws => {
            let sup = Supervisor::new(sbx::sandbox_paths(infra_root, env), infra_root, env, SandboxMode::Local, CLI_VERSION);
            let engine = sbx::aws_engine().map_err(|f| f.message)?;
            let status = sup.status(&engine).await.map_err(|e| e.to_string())?;
            let Some((record, Liveness::Running)) = status.into_iter().next() else {
                return Err(format!("the sandbox emulator for `{env}` is not running"));
            };
            let deployer = sup.load_or_create_credentials().map_err(|e| e.to_string())?.deployer.ok_or("the sandbox has no deployer key")?;
            let creds = infra_signers::aws::AwsCredentials::from_static(&deployer.access_key_id, &deployer.secret_access_key)
                .map_err(|_| "the sandbox deployer key is unusable".to_owned())?;
            emulated_endpoint_authority(Some(&record.endpoint)).map_err(|e| e.message)?;
            let source = AwsLogSource::new(infra_signers::aws::AwsIdentity::from_credentials(creds), Some(record.endpoint.clone()));
            let ctx = Box::new(Ctx {
                provider: ProviderKind::Aws,
                mode: Mode::Emulated,
                account: record.account_id.clone(),
                region: record.region.clone(),
                endpoint: Some(record.endpoint.clone()),
                ownership,
                deadline_ms: CALL_TIMEOUT.as_millis() as u64,
            });
            let stream = format!("axiom-run-{}-{}", std::process::id(), now_ms());
            Ok(Destination::Aws { source, ctx, group, stream, stream_ready: false })
        }
        ProviderKind::Gcp => {
            let endpoint = std::env::var(super::infra_engine::GCP_ENDPOINT_ENV)
                .ok()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| format!("no GCP emulator; {} is not set", super::infra_engine::GCP_ENDPOINT_ENV))?;
            emulated_endpoint_authority(Some(&endpoint)).map_err(|e| e.message)?;
            let project = std::env::var(super::infra_engine::GCP_PROJECT_ENV).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "axiom-sandbox".into());
            let http = reqwest::Client::builder().no_proxy().build().map_err(|e| e.to_string())?;
            Ok(Destination::Gcp { http, endpoint, project, workload: workload.into() })
        }
        other => Err(format!("provider {other} has no log service")),
    }
}

// ---------------------------------------------------------------------------
// Capturing this process's stderr

/// This process's stderr, captured: fd 2 is a pipe read by the tee until the
/// capture is dropped, which puts the original stderr back.
#[cfg(unix)]
pub(crate) struct Capture {
    saved: libc::c_int,
    reader: Option<std::thread::JoinHandle<()>>,
    forwarder: Option<Forwarder>,
}

/// Without POSIX descriptors there is no capture: lines stay on the
/// terminal only.
#[cfg(not(unix))]
pub(crate) struct Capture;

#[cfg(not(unix))]
pub(super) fn capture_stderr(_paths: &SandboxPaths, _workload: &str, _dest: Result<Destination, String>) -> Option<Capture> {
    None
}

/// Point fd 2 at a pipe read by a tee to the original stderr, the
/// workload's file and `dest`. `None` (nothing changed) when the pipe
/// cannot be made.
#[cfg(unix)]
pub(super) fn capture_stderr(paths: &SandboxPaths, workload: &str, dest: Result<Destination, String>) -> Option<Capture> {
    use std::os::fd::FromRawFd;
    let _ = std::io::stderr().flush();
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: plain POSIX calls on descriptors this function owns.
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return None;
        }
        let saved = libc::dup(2);
        if saved < 0 {
            libc::close(fds[0]);
            libc::close(fds[1]);
            return None;
        }
        // The saved copy and the read end must not leak into children.
        libc::fcntl(saved, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
        let copy = libc::dup(saved);
        if copy < 0 {
            libc::close(fds[0]);
            libc::close(fds[1]);
            libc::close(saved);
            return None;
        }
        libc::fcntl(copy, libc::F_SETFD, libc::FD_CLOEXEC);
        let terminal = std::fs::File::from_raw_fd(copy);
        let (forwarder, mut tee) = Forwarder::start(paths, workload, dest, terminal);
        let read = std::fs::File::from_raw_fd(fds[0]);
        let reader = std::thread::Builder::new().name("axiom-log-tee".into()).spawn(move || tee.pump(read)).ok();
        if libc::dup2(fds[1], 2) < 0 {
            libc::close(fds[1]);
            libc::close(saved);
            return None;
        }
        libc::close(fds[1]);
        Some(Capture { saved, reader, forwarder: Some(forwarder) })
    }
}

#[cfg(unix)]
impl Drop for Capture {
    fn drop(&mut self) {
        let _ = std::io::stderr().flush();
        // SAFETY: restores the descriptor saved in `capture_stderr`.
        unsafe {
            libc::dup2(self.saved, 2);
            libc::close(self.saved);
        }
        // fd 2 no longer holds the pipe: the tee ends once every child that
        // inherited it has exited. Wait briefly, never forever.
        if let Some(r) = self.reader.take() {
            let until = Instant::now() + Duration::from_secs(2);
            while !r.is_finished() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        if let Some(f) = self.forwarder.take() {
            f.finish(Duration::from_secs(2));
        }
    }
}

/// `axiom run` on a backend that imports infrastructure: name the workload
/// for the server's lines and forward this process's stderr (see the module
/// notes). Never fails the run: problems are a warning, and lines still go
/// to the terminal.
pub(crate) async fn forward_backend(infra_root: &Path, plan: &infra_model::plan::Plan, env: &str, alias: &str) -> Option<Capture> {
    use axiom_lib::infrastructure::link::{WorkloadSelector, IMPLICIT_DEV_WORKLOAD};
    let workload = match super::infra_link::run_workload(plan, alias) {
        WorkloadSelector::Declared(id) => id.strip_prefix("workload.").unwrap_or(id).to_owned(),
        WorkloadSelector::ImplicitDev { .. } => IMPLICIT_DEV_WORKLOAD.to_owned(),
    };
    axiom_server::telemetry::init_workload(Some(workload.clone()));
    let paths = sbx::sandbox_paths(infra_root, env);
    let dest = destination(infra_root, plan, env, &workload).await;
    match &dest {
        Ok(d) => eprintln!("Logs of `{workload}`: forwarded to the sandbox ({}, {}) and kept in {}", d.kind(), d.group(), workload_log(&paths, &workload).display()),
        Err(why) => eprintln!("Logs of `{workload}`: kept in {} only ({why})", workload_log(&paths, &workload).display()),
    }
    capture_stderr(&paths, &workload, dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(t: i64, s: &str) -> Line {
        Line { time_ms: t, text: s.into() }
    }

    #[test]
    fn batches_close_at_256_lines_and_keep_time_order() {
        let mut b = Batcher::default();
        let now = Instant::now();
        assert!(b.deadline().is_none());
        for i in 0..255 {
            assert!(b.push(line(1000 - i, "x"), now).is_none());
        }
        assert_eq!(b.deadline(), Some(now + FLUSH_INTERVAL));
        let full = b.push(line(5, "y"), now).expect("256th line closes the batch");
        assert_eq!(full.len(), BATCH_LINES);
        assert!(full.windows(2).all(|w| w[0].time_ms <= w[1].time_ms), "timestamps never go back");
        assert!(b.is_empty() && b.deadline().is_none());
    }

    #[test]
    fn batches_respect_the_byte_limit_and_cut_long_lines() {
        let mut b = Batcher::default();
        let now = Instant::now();
        let big = "a".repeat(300_000);
        assert_eq!(message(&big).len(), MAX_MESSAGE_BYTES);
        let mut sent = Vec::new();
        for i in 0..5 {
            if let Some(x) = b.push(line(i, &big), now) {
                sent.push(x);
            }
        }
        // 4 cut lines fit in 1 MiB (4 × 256 KiB); the 5th starts a new batch.
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].len(), 4);
        let body = put_log_events_body("g", "s", &sent[0]);
        let size: usize = body["logEvents"].as_array().unwrap().iter().map(|e| e["message"].as_str().unwrap().len() + EVENT_OVERHEAD).sum();
        assert!(size <= BATCH_BYTES, "{size}");
        assert_eq!(b.take().len(), 1);
        // A multi-byte character is never split.
        let s = "é".repeat(200_000);
        assert!(message(&s).len() <= MAX_MESSAGE_BYTES && s.is_char_boundary(message(&s).len()));
    }

    #[test]
    fn rotation_keeps_three_old_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("logs/workload-api.log");
        let mut f = RotatingFile::with_limit(p.clone(), 100);
        for i in 0..40 {
            f.write_line(&format!("line {i:02} {}", "x".repeat(20)));
        }
        let names: Vec<String> = {
            let mut v: Vec<String> = std::fs::read_dir(dir.path().join("logs")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            v.sort();
            v
        };
        assert_eq!(names, vec!["workload-api.log", "workload-api.log.1", "workload-api.log.2", "workload-api.log.3"]);
        for n in &names {
            assert!(std::fs::metadata(dir.path().join("logs").join(n)).unwrap().len() <= 100, "{n}");
        }
        let current = std::fs::read_to_string(&p).unwrap();
        assert!(current.ends_with(&format!("line 39 {}\n", "x".repeat(20))), "{current}");
    }

    #[test]
    fn a_deleted_file_is_reopened_at_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("logs/workload-api.log");
        let mut f = RotatingFile::with_limit(p.clone(), 10_000);
        f.write_line("one");
        std::fs::remove_file(&p).unwrap();
        f.write_line("two");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "two\n");
        std::fs::remove_dir_all(dir.path().join("logs")).unwrap();
        f.write_line("three");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "three\n");
    }

    /// `sandbox logs` lists the current workload files, not rotated ones or
    /// the stats; doctor reads the stats files.
    #[test]
    fn workload_files_and_stats_are_listed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SandboxPaths::new(dir.path().join("sandbox"));
        std::fs::create_dir_all(paths.logs()).unwrap();
        for f in ["engine-aws.log", "workload-api.log", "workload-api.log.1", "workload-worker.log", "forwarder-api.json", "forwarder-api.json.tmp"] {
            std::fs::write(paths.logs().join(f), "x").unwrap();
        }
        let names = |v: Vec<PathBuf>| v.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert_eq!(names(workload_logs(&paths)), ["workload-api.log", "workload-worker.log"]);
        assert_eq!(names(stats_files(&paths)), ["forwarder-api.json"]);
    }

    #[test]
    fn rejected_events_are_counted() {
        assert_eq!(rejected(&json!({}), 5), 0);
        assert_eq!(rejected(&json!({"rejectedLogEventsInfo": {"tooOldLogEventEndIndex": 2}}), 5), 2);
        assert_eq!(rejected(&json!({"rejectedLogEventsInfo": {"tooNewLogEventStartIndex": 3, "expiredLogEventEndIndex": 1}}), 5), 3);
        assert_eq!(rejected(&json!({"rejectedLogEventsInfo": {"tooNewLogEventStartIndex": 9}}), 5), 0);
    }

    #[test]
    fn gcp_entries_carry_the_workload_label_and_json_payloads() {
        let body = entries_write_body("p1", "api", &[line(1_765_000_000_000, r#"{"event":"request.completed","severity":"WARNING","status":404}"#), line(1_765_000_000_001, "plain text")]);
        assert_eq!(body["logName"], "projects/p1/logs/axiom-workload");
        assert_eq!(body["labels"]["workload"], "api");
        let e = body["entries"].as_array().unwrap();
        assert_eq!(e[0]["jsonPayload"]["status"], 404);
        assert_eq!(e[0]["severity"], "WARNING");
        assert_eq!(e[0]["timestamp"], infra_model::logs::rfc3339_ms(1_765_000_000_000));
        assert_eq!(e[1]["textPayload"], "plain text");
        assert!(e[1].get("jsonPayload").is_none());
    }

    #[test]
    fn dropped_line_is_an_operator_line() {
        let l: Value = serde_json::from_str(&dropped_line("api", 7, 9, "PutLogEvents: connection refused")).unwrap();
        assert_eq!(l["event"], "forwarder.dropped");
        assert_eq!((l["count"].as_u64(), l["total"].as_u64()), (Some(7), Some(9)));
        assert_eq!(l["severity"], "WARNING");
    }

    /// A destination that always fails: every line still reaches the
    /// terminal and the file, the forwarder drops and counts, the stats file
    /// shows the count, and the tee never waits on the sender.
    #[test]
    fn a_dead_log_service_never_blocks_and_drops_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SandboxPaths::new(dir.path().join("sandbox"));
        // A loopback port with nothing listening.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let dest = Destination::Gcp { http: reqwest::Client::builder().no_proxy().build().unwrap(), endpoint: format!("http://127.0.0.1:{port}"), project: "p".into(), workload: "api".into() };
        let terminal: Vec<u8> = Vec::new();
        let (fwd, mut tee) = Forwarder::start(&paths, "api", Ok(dest), terminal);
        let started = Instant::now();
        let input: String = (0..20_000).map(|i| format!("{{\"event\":\"request.completed\",\"n\":{i}}}\n")).collect();
        tee.pump(input.as_bytes());
        assert!(started.elapsed() < Duration::from_secs(10), "the tee never waits on the log service");
        let terminal = String::from_utf8(tee.terminal.clone()).unwrap();
        drop(tee);
        fwd.finish(Duration::from_secs(5));
        let file = std::fs::read_to_string(workload_log(&paths, "api")).unwrap();
        assert_eq!(file.lines().filter(|l| l.contains("request.completed")).count(), 20_000, "every line is in the file");
        assert_eq!(terminal.lines().filter(|l| l.contains("request.completed")).count(), 20_000, "every line is on the terminal");
        let stats = ForwarderStats::read(&stats_path(&paths, "api")).unwrap();
        assert_eq!(stats.format, STATS_FORMAT);
        assert_eq!(stats.destination, "cloudLogging");
        assert_eq!(stats.forwarded, 0);
        assert_eq!(stats.dropped, 20_000, "{stats:?}");
        assert!(!stats.running);
        assert!(stats.last_error.as_deref().is_some_and(|e| e.starts_with("entries:write")), "{stats:?}");
    }

    /// Drops not yet reported give one `forwarder.dropped` line on the
    /// terminal and in the file, then none until more are dropped.
    #[test]
    fn drops_are_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SandboxPaths::new(dir.path().join("sandbox"));
        let (fwd, mut tee) = Forwarder::start(&paths, "api", Err("no log group".into()), Vec::new());
        tee.line("one");
        tee.shared.drop_lines(3);
        tee.line("two");
        tee.line("three");
        let terminal = String::from_utf8(tee.terminal.clone()).unwrap();
        drop(tee);
        fwd.finish(Duration::from_secs(1));
        assert_eq!(terminal.lines().filter(|l| l.contains("forwarder.dropped")).count(), 1, "{terminal}");
        let file = std::fs::read_to_string(workload_log(&paths, "api")).unwrap();
        assert_eq!(file.lines().collect::<Vec<_>>()[..2], ["one", "two"]);
        assert!(file.lines().nth(2).unwrap().contains("\"count\":3"), "{file}");
        let stats = ForwarderStats::read(&stats_path(&paths, "api")).unwrap();
        assert_eq!((stats.destination.as_str(), stats.file_only_because.as_deref()), ("file", Some("no log group")));
    }

    /// A fake Cloud Logging server: lines arrive in batches, in order, with
    /// the workload label; the stats count them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lines_reach_the_log_service_in_order() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let got: Arc<Mutex<Vec<Value>>> = Arc::default();
        let sink = got.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { return };
                let sink = sink.clone();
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
                        let head = String::from_utf8_lossy(&buf[..h]).to_ascii_lowercase();
                        let len: usize = head.lines().find_map(|l| l.strip_prefix("content-length:")).map(|v| v.trim().parse().unwrap()).unwrap_or(0);
                        if buf.len() < h + 4 + len {
                            continue;
                        }
                        let body: Value = serde_json::from_slice(&buf[h + 4..h + 4 + len]).unwrap();
                        sink.lock().unwrap().push(body);
                        buf.drain(..h + 4 + len);
                        let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}").await;
                    }
                });
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = SandboxPaths::new(dir.path().join("sandbox"));
        let dest = Destination::Gcp { http: reqwest::Client::builder().no_proxy().build().unwrap(), endpoint: format!("http://127.0.0.1:{port}"), project: "p".into(), workload: "api".into() };
        let (fwd, mut tee) = Forwarder::start(&paths, "api", Ok(dest), std::io::sink());
        let input: String = (0..600).map(|i| format!("line {i}\n")).collect();
        tokio::task::spawn_blocking(move || tee.pump(input.as_bytes())).await.unwrap();
        tokio::task::spawn_blocking(move || fwd.finish(Duration::from_secs(5))).await.unwrap();
        let bodies = got.lock().unwrap().clone();
        let texts: Vec<String> = bodies.iter().flat_map(|b| b["entries"].as_array().unwrap().iter().map(|e| e["textPayload"].as_str().unwrap().to_owned()).collect::<Vec<_>>()).collect();
        assert_eq!(texts, (0..600).map(|i| format!("line {i}")).collect::<Vec<_>>());
        assert!(bodies.len() >= 3 && bodies.iter().all(|b| b["entries"].as_array().unwrap().len() <= BATCH_LINES), "batches of at most 256");
        assert!(bodies.iter().all(|b| b["labels"]["workload"] == "api"));
        let stats = ForwarderStats::read(&stats_path(&paths, "api")).unwrap();
        assert_eq!((stats.forwarded, stats.dropped), (600, 0));
    }
}
