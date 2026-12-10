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
//! Not wired into a command yet: the GCP sandbox has no queue-depth
//! inspection to serve as the [`DepthSource`] (floci-gcp exposes no backlog
//! count, and pulling would change delivery attempts), and the GCP alert
//! policy rows are EALERT-GCP's. E2E11/INT11 wires it beside the sink.
#![cfg_attr(not(test), allow(dead_code))]
use serde_json::{json, Value};
use std::time::Duration;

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

    /// Run rounds every [`PERIOD`] until the task is dropped. Errors are
    /// reported on stderr and the next round tries again.
    pub async fn run(self, source: &dyn DepthSource) {
        let mut tick = tokio::time::interval(PERIOD);
        loop {
            tick.tick().await;
            if let Err(e) = self.round(source, &infra_sandbox::util::now_rfc3339()).await {
                eprintln!("metric pump: {e}");
            }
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
