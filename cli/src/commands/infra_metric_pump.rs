//! The GCP sandbox metric pump (IF11 DC11-14, SINK11).
//!
//! PROBE11 (G16) found that floci-gcp publishes no `pubsub.googleapis.com`
//! metrics, but accepts `timeSeries.create` for that type, and a written
//! series drives an alert policy. So the GCP sandbox writes
//! `pubsub.googleapis.com/subscription/num_undelivered_messages` itself:
//! every [`PERIOD`] it reads each watched subscription's depth from a
//! [`DepthSource`] and writes one GAUGE/INT64 point per subscription on the
//! `pubsub_subscription` resource, so the alert policy's filter stays
//! byte-identical to live. The sandbox class of such an alert is
//! `substituted (metric pump)`.
//!
//! Only loopback endpoints are written to: the pump never reaches a real
//! Monitoring API.
//!
//! Wiring (INT11): the GCP sandbox's target writes [`CONFIG_FILE`] (the
//! emulator endpoint and project) into the sandbox folder, and the sandbox's
//! notification sink process ([`super::infra_notify_sink`]) runs
//! [`run_from_config`] beside its HTTP server. Each round:
//! 1. finds the watched subscriptions from the Axiom-owned alert policies
//!    whose filter reads [`METRIC_TYPE`] (the exact `subscription_id` of a
//!    `deadLetters` alert, or the `T(-from-…)?` regex of a `queueDepth`
//!    alert), matched against the emulator's subscription list, so the
//!    queue subscription, its `-from-*` members and the `-dlq` subscription
//!    are all covered without a second naming rule;
//! 2. reads each depth with [`FlociPeek`]: pull (return immediately) and
//!    hand every message straight back (`modifyAckDeadline 0`).
//!
//! A pull counts as a delivery attempt, so a subscription that has its own
//! `deadLetterPolicy` (a queue with `deadLetter`, and its fan-out members)
//! is never peeked: that would dead-letter messages the application has not
//! failed. Its depth is not written (never written as 0) and the policy
//! does not fire in the sandbox; the `-dlq` subscription has no policy of
//! its own and is always pumped (INT11 decision, recorded in REPORT).
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

/// The pump settings file in the sandbox folder.
pub const CONFIG_FILE: &str = "metric-pump.json";
/// The most messages one peek counts (a larger backlog is written as this).
pub const PEEK_CAP: u64 = 10_000;

/// The metric type the pump writes.
pub const METRIC_TYPE: &str = "pubsub.googleapis.com/subscription/num_undelivered_messages";
/// How often it writes (floci-gcp evaluates policies every 30 s).
pub const PERIOD: Duration = Duration::from_secs(30);

/// One subscription the pump watches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watched {
    /// The project id of the emulator.
    pub project: String,
    /// The subscription id (not the full name).
    pub subscription: String,
}

/// Where depths come from (the queue inspection of the GCP sandbox).
pub trait DepthSource: Send + Sync {
    /// Messages not yet acknowledged on the subscription.
    fn depth<'a>(&'a self, w: &'a Watched) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<u64, String>> + Send + 'a>>;
}

/// The `timeSeries.create` body for one round, at RFC 3339 time `at`.
pub fn time_series_body(points: &[(Watched, u64)], at: &str) -> Value {
    let series: Vec<Value> = points
        .iter()
        .map(|(w, n)| {
            json!({
                "metric": {"type": METRIC_TYPE},
                "resource": {"type": "pubsub_subscription", "labels": {"project_id": w.project, "subscription_id": w.subscription}},
                "metricKind": "GAUGE",
                "valueType": "INT64",
                "points": [{"interval": {"endTime": at}, "value": {"int64Value": n.to_string()}}],
            })
        })
        .collect();
    json!({"timeSeries": series})
}

/// The pump: one Monitoring endpoint (loopback), the watched subscriptions.
pub struct Pump {
    endpoint: String,
    watched: Vec<Watched>,
    http: reqwest::Client,
}

impl Pump {
    /// A pump writing to `endpoint` (the floci-gcp base URL). Refused unless
    /// the endpoint is on loopback.
    pub fn new(endpoint: &str, watched: Vec<Watched>) -> Result<Self, String> {
        infra_model::driver::emulated_endpoint_authority(Some(endpoint)).map_err(|e| format!("the metric pump only writes to the emulator: {}", e.message))?;
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .no_proxy()
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { endpoint: endpoint.trim_end_matches('/').to_owned(), watched, http })
    }

    /// One round: read every depth, write one `timeSeries.create` per
    /// project. A subscription whose depth cannot be read is skipped (and
    /// named in the result) rather than written as zero.
    pub async fn round(&self, source: &dyn DepthSource, at: &str) -> Result<usize, String> {
        let mut by_project: std::collections::BTreeMap<&str, Vec<(Watched, u64)>> = Default::default();
        let mut skipped = Vec::new();
        for w in &self.watched {
            match source.depth(w).await {
                Ok(n) => by_project.entry(w.project.as_str()).or_default().push((w.clone(), n)),
                Err(e) => skipped.push(format!("{}: {e}", w.subscription)),
            }
        }
        let mut written = 0;
        for (project, points) in by_project {
            let url = format!("{}/v3/projects/{project}/timeSeries", self.endpoint);
            let resp = self.http.post(&url).json(&time_series_body(&points, at)).send().await.map_err(|e| format!("timeSeries.create: {e}"))?;
            if !resp.status().is_success() {
                return Err(format!("timeSeries.create answered {}", resp.status()));
            }
            written += points.len();
        }
        if skipped.is_empty() { Ok(written) } else { Err(format!("wrote {written}; skipped {}", skipped.join(", "))) }
    }
}

/// `metric-pump.json`: where the GCP emulator of this sandbox is.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PumpConfig {
    /// The floci-gcp base URL (loopback).
    pub endpoint: String,
    /// The emulator project id.
    pub project: String,
}

/// Write the settings (the GCP sandbox target does, when the plan has a
/// queue alert). Refused unless the endpoint is on loopback.
pub fn write_config(root: &Path, c: &PumpConfig) -> Result<(), String> {
    infra_model::driver::emulated_endpoint_authority(Some(&c.endpoint)).map_err(|e| format!("the metric pump only writes to the emulator: {}", e.message))?;
    std::fs::create_dir_all(root).map_err(|e| format!("create {}: {e}", root.display()))?;
    let text = serde_json::to_string_pretty(c).map_err(|e| e.to_string())?;
    std::fs::write(root.join(CONFIG_FILE), text).map_err(|e| format!("write {CONFIG_FILE}: {e}"))
}

/// Read the settings, if any.
pub fn read_config(root: &Path) -> Option<PumpConfig> {
    serde_json::from_str(&std::fs::read_to_string(root.join(CONFIG_FILE)).ok()?).ok()
}

/// Whether the plan has a `queueDepth` or `deadLetters` alert on a GCP provider.
pub fn plan_needs_pump(plan: &infra_model::plan::Plan, provider: &str) -> bool {
    use infra_model::enums::ResourceKind;
    plan.resources.iter().any(|r| {
        r.provider == provider
            && r.kind == ResourceKind::Alert
            && r.properties.iter().any(|p| p.name == "metric" && {
                let t = serde_json::to_string(&p.value).unwrap_or_default();
                t.contains("queueDepth") || t.contains("deadLetters")
            })
    })
}

/// The subscription selector of one alert filter that reads [`METRIC_TYPE`]:
/// an exact id, or a full-match regex.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selector {
    Exact(String),
    Regex(String),
}

/// The selector of a Monitoring filter, if it reads the backlog metric.
pub fn selector(filter: &str) -> Option<Selector> {
    if !filter.contains(METRIC_TYPE) {
        return None;
    }
    let key = "resource.labels.subscription_id=";
    let rest = &filter[filter.find(key)? + key.len()..];
    if let Some(r) = rest.strip_prefix("monitoring.regex.full_match(\"") {
        return Some(Selector::Regex(r[..r.find("\")")?].replace("\\\\", "\\")));
    }
    let r = rest.strip_prefix('"')?;
    Some(Selector::Exact(r[..r.find('"')?].to_owned()))
}

impl Selector {
    fn matches(&self, id: &str) -> bool {
        match self {
            Self::Exact(x) => x == id,
            Self::Regex(r) => regex::Regex::new(&format!("^(?:{r})$")).is_ok_and(|re| re.is_match(id)),
        }
    }
}

/// The depth reader of floci-gcp: a peek by pull, every message handed back.
pub struct FlociPeek {
    endpoint: String,
    http: reqwest::Client,
}

impl FlociPeek {
    pub fn new(endpoint: &str) -> Result<Self, String> {
        infra_model::driver::emulated_endpoint_authority(Some(endpoint)).map_err(|e| format!("the metric pump only reads the emulator: {}", e.message))?;
        let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(10)).no_proxy().build().map_err(|e| e.to_string())?;
        Ok(Self { endpoint: endpoint.trim_end_matches('/').to_owned(), http })
    }

    async fn call(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Result<Value, String> {
        let mut req = self.http.request(method, format!("{}{path}", self.endpoint));
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.map_err(|e| format!("{path}: {e}"))?;
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        if status.is_success() { Ok(v) } else { Err(format!("{path}: HTTP {status}")) }
    }

    /// The subscriptions to watch: every emulator subscription matched by an
    /// Axiom-owned backlog alert policy, minus those that have their own
    /// dead-letter policy (named in the second list).
    pub async fn discover(&self, project: &str) -> Result<(Vec<Watched>, Vec<String>), String> {
        let policies = self.call(reqwest::Method::GET, &format!("/v3/projects/{project}/alertPolicies"), None).await?;
        let mut selectors = Vec::new();
        for p in policies["alertPolicies"].as_array().into_iter().flatten() {
            let owned = p["userLabels"].as_object().is_some_and(|l| l.keys().any(|k| k.starts_with("axiom")));
            if !owned {
                continue;
            }
            for c in p["conditions"].as_array().into_iter().flatten() {
                if let Some(s) = c["conditionThreshold"]["filter"].as_str().and_then(selector) {
                    selectors.push(s);
                }
            }
        }
        if selectors.is_empty() {
            return Ok((vec![], vec![]));
        }
        let subs = self.call(reqwest::Method::GET, &format!("/v1/projects/{project}/subscriptions"), None).await?;
        let (mut watched, mut skipped) = (Vec::new(), Vec::new());
        for s in subs["subscriptions"].as_array().into_iter().flatten() {
            let Some(id) = s["name"].as_str().and_then(|n| n.rsplit('/').next()) else { continue };
            if !selectors.iter().any(|x| x.matches(id)) {
                continue;
            }
            if s.get("deadLetterPolicy").is_some_and(|d| d.get("deadLetterTopic").is_some()) {
                skipped.push(id.to_owned());
            } else {
                watched.push(Watched { project: project.to_owned(), subscription: id.to_owned() });
            }
        }
        watched.sort_by(|a, b| a.subscription.cmp(&b.subscription));
        skipped.sort();
        Ok((watched, skipped))
    }
}

impl DepthSource for FlociPeek {
    fn depth<'a>(&'a self, w: &'a Watched) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<u64, String>> + Send + 'a>> {
        Box::pin(async move {
            let base = format!("/v1/projects/{}/subscriptions/{}", w.project, w.subscription);
            let mut acks: Vec<String> = Vec::new();
            let mut result = Ok(());
            while (acks.len() as u64) < PEEK_CAP {
                match self.call(reqwest::Method::POST, &format!("{base}:pull"), Some(json!({"maxMessages": 1000, "returnImmediately": true}))).await {
                    Ok(v) => {
                        let got: Vec<String> = v["receivedMessages"].as_array().into_iter().flatten().filter_map(|m| m["ackId"].as_str().map(str::to_owned)).collect();
                        if got.is_empty() {
                            break;
                        }
                        acks.extend(got);
                    }
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                }
            }
            // Hand every peeked message straight back, even after an error.
            for chunk in acks.chunks(1000) {
                let _ = self.call(reqwest::Method::POST, &format!("{base}:modifyAckDeadline"), Some(json!({"ackIds": chunk, "ackDeadlineSeconds": 0}))).await;
            }
            result.map(|()| acks.len() as u64)
        })
    }
}

/// The pump loop of the sandbox sink process: every [`PERIOD`], if
/// [`CONFIG_FILE`] exists, discover and write one round. Errors go to the
/// sink log and the next round tries again.
pub async fn run_from_config(root: std::path::PathBuf) {
    let mut tick = tokio::time::interval(PERIOD);
    let mut last_skipped: Vec<String> = Vec::new();
    loop {
        tick.tick().await;
        let Some(cfg) = read_config(&root) else { continue };
        let peek = match FlociPeek::new(&cfg.endpoint) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("metric pump: {e}");
                continue;
            }
        };
        let (watched, skipped) = match peek.discover(&cfg.project).await {
            Ok(x) => x,
            Err(e) => {
                eprintln!("metric pump: {e}");
                continue;
            }
        };
        if skipped != last_skipped && !skipped.is_empty() {
            eprintln!("metric pump: not pumped (own dead-letter policy; a peek would spend delivery attempts): {}", skipped.join(", "));
        }
        last_skipped = skipped;
        if watched.is_empty() {
            continue;
        }
        match Pump::new(&cfg.endpoint, watched) {
            Ok(p) => {
                if let Err(e) = p.round(&peek, &infra_sandbox::util::now_rfc3339()).await {
                    eprintln!("metric pump: {e}");
                }
            }
            Err(e) => eprintln!("metric pump: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct Fixed;
    impl DepthSource for Fixed {
        fn depth<'a>(&'a self, w: &'a Watched) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<u64, String>> + Send + 'a>> {
            Box::pin(async move { if w.subscription == "gone" { Err("not found".into()) } else { Ok(3) } })
        }
    }

    fn w(s: &str) -> Watched {
        Watched { project: "axiom-local".into(), subscription: s.into() }
    }

    #[test]
    fn body_matches_the_probe_write() {
        let b = time_series_body(&[(w("jobs-dl-s"), 2)], "2026-12-10T00:00:00Z");
        let s = &b["timeSeries"][0];
        assert_eq!(s["metric"]["type"], METRIC_TYPE);
        assert_eq!(s["resource"], json!({"type": "pubsub_subscription", "labels": {"project_id": "axiom-local", "subscription_id": "jobs-dl-s"}}));
        assert_eq!((s["metricKind"].as_str(), s["valueType"].as_str()), (Some("GAUGE"), Some("INT64")));
        assert_eq!(s["points"][0]["value"]["int64Value"], "2");
    }

    #[test]
    fn selectors_follow_the_alert_filters() {
        let exact = "metric.type=\"pubsub.googleapis.com/subscription/num_undelivered_messages\" AND resource.type=\"pubsub_subscription\" AND resource.labels.subscription_id=\"shop-jobs-dlq\"";
        let re = "metric.type=\"pubsub.googleapis.com/subscription/num_undelivered_messages\" AND resource.type=\"pubsub_subscription\" AND resource.labels.subscription_id=monitoring.regex.full_match(\"shop-jobs(-from-[a-z2-7]{6})?\")";
        assert_eq!(selector(exact), Some(Selector::Exact("shop-jobs-dlq".into())));
        let r = selector(re).unwrap();
        assert_eq!(r, Selector::Regex("shop-jobs(-from-[a-z2-7]{6})?".into()));
        assert!(r.matches("shop-jobs") && r.matches("shop-jobs-from-abcdef"));
        assert!(!r.matches("shop-jobs-dlq") && !r.matches("xshop-jobs"));
        assert_eq!(selector("metric.type=\"logging.googleapis.com/user/x\""), None);
    }

    #[test]
    fn config_is_loopback_only_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        assert!(write_config(dir.path(), &PumpConfig { endpoint: "https://monitoring.googleapis.com".into(), project: "p".into() }).is_err());
        let c = PumpConfig { endpoint: "http://127.0.0.1:8085".into(), project: "axiom-local".into() };
        write_config(dir.path(), &c).unwrap();
        assert_eq!(read_config(dir.path()), Some(c));
    }

    /// Discovery and the peek against a fake floci-gcp: the `-dlq`
    /// subscription and a queue without a dead-letter policy are watched, a
    /// subscription with its own dead-letter policy is never pulled, foreign
    /// policies are ignored, and every peeked message is handed back.
    #[tokio::test]
    async fn discovery_and_peek_on_a_fake_emulator() {
        type Log = Arc<Mutex<Vec<(String, Value)>>>;
        let log: Log = Arc::default();
        let l2 = log.clone();
        let filter = |sel: &str| format!("metric.type=\"{METRIC_TYPE}\" AND resource.type=\"pubsub_subscription\" AND resource.labels.subscription_id={sel}");
        let policies = json!({"alertPolicies": [
            {"userLabels": {"axiom-owner": "x"}, "conditions": [{"conditionThreshold": {"filter": filter("\"jobs-dlq\"")}}]},
            {"userLabels": {"axiom-owner": "x"}, "conditions": [{"conditionThreshold": {"filter": filter("monitoring.regex.full_match(\"jobs(-from-[a-z2-7]{6})?\")")}}]},
            {"userLabels": {"axiom-owner": "x"}, "conditions": [{"conditionThreshold": {"filter": filter("monitoring.regex.full_match(\"work(-from-[a-z2-7]{6})?\")")}}]},
            {"conditions": [{"conditionThreshold": {"filter": filter("\"foreign\"")}}]},
        ]});
        let subs = json!({"subscriptions": [
            {"name": "projects/p/subscriptions/jobs", "deadLetterPolicy": {"deadLetterTopic": "projects/p/topics/jobs-dlq", "maxDeliveryAttempts": 5}},
            {"name": "projects/p/subscriptions/jobs-from-abcdef", "deadLetterPolicy": {"deadLetterTopic": "projects/p/topics/jobs-dlq", "maxDeliveryAttempts": 5}},
            {"name": "projects/p/subscriptions/jobs-dlq"},
            {"name": "projects/p/subscriptions/work"},
            {"name": "projects/p/subscriptions/foreign"},
        ]});
        let app = axum::Router::new()
            .route("/v3/projects/:p/alertPolicies", axum::routing::get(move || { let v = policies.clone(); async move { axum::Json(v) } }))
            .route("/v1/projects/:p/subscriptions", axum::routing::get(move || { let v = subs.clone(); async move { axum::Json(v) } }))
            .route(
                "/v1/projects/:p/subscriptions/:s",
                axum::routing::post(move |axum::extract::Path((_p, s)): axum::extract::Path<(String, String)>, axum::Json(v): axum::Json<Value>| {
                    let l = l2.clone();
                    async move {
                        let mut log = l.lock().unwrap();
                        let pulls = log.iter().filter(|(k, _)| k == &s).count();
                        log.push((s.clone(), v));
                        // jobs-dlq holds 2 messages: the first pull returns them, the next none.
                        if s == "jobs-dlq:pull" && pulls == 0 {
                            axum::Json(json!({"receivedMessages": [{"ackId": "a1"}, {"ackId": "a2"}]}))
                        } else {
                            axum::Json(json!({}))
                        }
                    }
                }),
            );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let peek = FlociPeek::new(&base).unwrap();
        let (watched, skipped) = peek.discover("p").await.unwrap();
        let names: Vec<&str> = watched.iter().map(|w| w.subscription.as_str()).collect();
        assert_eq!(names, ["jobs-dlq", "work"]);
        assert_eq!(skipped, ["jobs", "jobs-from-abcdef"]);
        assert_eq!(peek.depth(&watched[0]).await.unwrap(), 2);
        assert_eq!(peek.depth(&watched[1]).await.unwrap(), 0);
        let log = log.lock().unwrap();
        assert!(log.iter().all(|(k, _)| k.starts_with("jobs-dlq") || k.starts_with("work")), "never pulled a subscription with its own dead-letter policy: {log:?}");
        let back: Vec<&Value> = log.iter().filter(|(k, _)| k == "jobs-dlq:modifyAckDeadline").map(|(_, v)| v).collect();
        assert_eq!(back, [&json!({"ackIds": ["a1", "a2"], "ackDeadlineSeconds": 0})]);
    }

    #[test]
    fn only_loopback_endpoints() {
        assert!(Pump::new("https://monitoring.googleapis.com", vec![]).is_err());
        assert!(Pump::new("http://127.0.0.1:8085", vec![]).is_ok());
    }

    #[tokio::test]
    async fn a_round_writes_each_readable_subscription() {
        let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
        let s2 = seen.clone();
        let app = axum::Router::new().route(
            "/v3/projects/:p/timeSeries",
            axum::routing::post(move |axum::extract::Path(p): axum::extract::Path<String>, axum::Json(v): axum::Json<Value>| {
                let s = s2.clone();
                async move {
                    s.lock().unwrap().push((p, v));
                    "{}"
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let pump = Pump::new(&format!("http://127.0.0.1:{port}"), vec![w("jobs-dl-s"), w("gone")]).unwrap();
        let err = pump.round(&Fixed, "2026-12-10T00:00:00Z").await.unwrap_err();
        assert!(err.contains("wrote 1") && err.contains("gone"), "{err}");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "axiom-local");
        assert_eq!(seen[0].1["timeSeries"].as_array().unwrap().len(), 1, "an unreadable depth is skipped, never written as 0");
    }
}
