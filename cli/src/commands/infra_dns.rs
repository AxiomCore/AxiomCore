//! `axiom infra dns --env <e>`: reprint the DNS records an environment needs
//! (manual DNS mode, contract DC9-14; acceptance C9-15).
//!
//! When no zone the engine can see holds a hostname, the hostname and
//! certificate drivers do not write records: they report them, and the
//! engine waits until a resolver answers. Those records live on the state
//! rows the last apply wrote:
//!
//! * `hostname` rows: `dnsMode` (`zone` | `manual`), `records` (one
//!   zone-file line per record), `dnsVerified` (the resolver check);
//! * `certificate` rows: `validation.<n>` (`<name> CNAME <value>` lines),
//!   `validationStatus` (`pending` | `issued` | `failed`), `dnsMode`.
//!
//! This command reads local state only (no credentials, no cloud) and
//! prints every such record, so a person can publish them at their DNS
//! host. Records in a visible zone are listed too, marked as written by the
//! engine.
use super::infra_engine::{Done, Fail, Project, Res};
use infra_engine::EnvContext;
use infra_model::state::{State, StateRow};
use infra_model::value::TypedValue;
use infra_model::ResourceKind;
use serde_json::{json, Value};

/// One record to publish, from one row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DnsRecord {
    /// The row (`hostname.api`, `certificate.web`).
    pub resource: String,
    /// `hostname` or `certificateValidation`.
    pub purpose: &'static str,
    /// Zone-file line (`api.example.com. A 203.0.113.7`).
    pub record: String,
    /// `manual` (publish by hand) or `zone` (the engine wrote it).
    pub mode: String,
    /// `resolved`, `pending`, `issued`, `failed` or `unknown`.
    pub status: String,
}

fn attr<'a>(row: &'a StateRow, name: &str) -> Option<&'a TypedValue> {
    row.attributes.iter().find(|a| a.name == name).map(|a| &a.value)
}

fn text(v: Option<&TypedValue>) -> Option<String> {
    match v {
        Some(TypedValue::String(s)) => Some(s.clone()),
        Some(TypedValue::Enum(s)) => Some(s.clone()),
        _ => None,
    }
}

/// The records of every hostname and certificate row, in state order.
pub(super) fn records(state: &State) -> Vec<DnsRecord> {
    let mut out = Vec::new();
    for row in &state.resources {
        let mode = text(attr(row, "dnsMode")).unwrap_or_else(|| "zone".to_owned());
        match row.kind {
            ResourceKind::Hostname => {
                let status = match attr(row, "dnsVerified") {
                    Some(TypedValue::Bool(true)) => "resolved",
                    Some(TypedValue::Bool(false)) => "pending",
                    _ => "unknown",
                };
                let lines: Vec<String> = match attr(row, "records") {
                    Some(TypedValue::List(items)) => items.iter().filter_map(|v| text(Some(v))).collect(),
                    other => text(other).into_iter().collect(),
                };
                for record in lines {
                    out.push(DnsRecord { resource: row.id.clone(), purpose: "hostname", record, mode: mode.clone(), status: status.to_owned() });
                }
            }
            ResourceKind::Certificate => {
                let status = text(attr(row, "validationStatus")).unwrap_or_else(|| "pending".to_owned());
                let mut validation: Vec<(u32, String)> = row
                    .attributes
                    .iter()
                    .filter_map(|a| {
                        let n = a.name.strip_prefix("validation.")?.parse::<u32>().ok()?;
                        Some((n, text(Some(&a.value))?))
                    })
                    .collect();
                validation.sort();
                for (_, record) in validation {
                    out.push(DnsRecord {
                        resource: row.id.clone(),
                        purpose: "certificateValidation",
                        record,
                        mode: mode.clone(),
                        status: status.clone(),
                    });
                }
            }
            _ => {}
        }
    }
    out
}

/// The human listing (also used by `plan`/`apply` when records are waiting).
pub(super) fn render(env: &str, records: &[DnsRecord]) -> String {
    if records.is_empty() {
        return format!("No DNS records for `{env}`\n");
    }
    let manual = records.iter().filter(|r| r.mode == "manual").count();
    let mut s = format!("DNS records for `{env}`");
    if manual > 0 {
        s.push_str(&format!(" ({manual} to publish at your DNS host)"));
    }
    s.push_str(":\n");
    for r in records {
        let who = if r.mode == "manual" { "publish" } else { "written" };
        s.push_str(&format!("  {:<8} {:<44} {:<10} {}  ({})\n", who, r.record, r.status, r.resource, r.purpose));
    }
    s
}

pub(super) fn json_of(records: &[DnsRecord]) -> Value {
    json!(records
        .iter()
        .map(|r| json!({"resource": r.resource, "purpose": r.purpose, "record": r.record, "mode": r.mode, "status": r.status}))
        .collect::<Vec<_>>())
}

/// `axiom infra dns`.
pub(super) fn cmd_dns(p: &Project, env: &str) -> Res {
    let cx = EnvContext::new(p.plan(), env, None)?;
    let store = p.store()?;
    let Some(state) = store_read(&store, &cx.env_key)? else {
        return Ok(Done::ok(json!({"environment": env, "records": [], "note": "no state yet"}), format!("No state for `{env}`; apply it first\n")));
    };
    let records = records(&state);
    let manual = records.iter().filter(|r| r.mode == "manual").count();
    Ok(Done::ok(json!({"environment": env, "records": json_of(&records), "manual": manual}), render(env, &records)))
}

fn store_read(store: &infra_engine::LocalStateStore, key: &str) -> std::result::Result<Option<State>, Fail> {
    use infra_engine::StateStore;
    Ok(store.read(key)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use infra_model::codec::Uuid;
    use infra_model::{Mode, Property};

    fn row(id: &str, kind: ResourceKind, attrs: &[(&str, TypedValue)]) -> StateRow {
        let mut r: StateRow = serde_json::from_value(json!({
            "id": id, "instanceId": "i-0", "kind": kind.as_str(), "provider": "aws", "providerKind": "aws", "mode": "live",
            "status": "ready", "physicalName": id, "properties": [], "attributes": [], "removal": "destroy", "serial": "1",
            "ownershipTag": "t"
        }))
        .expect("row");
        r.attributes = attrs.iter().map(|(k, v)| Property::new((*k).to_owned(), v.clone())).collect();
        r
    }

    fn s(v: &str) -> TypedValue {
        TypedValue::String(v.into())
    }

    #[test]
    fn manual_records_are_listed_with_their_status() {
        let rows = vec![
            row(
                "certificate.web",
                ResourceKind::Certificate,
                &[
                    ("dnsMode", s("manual")),
                    ("validationStatus", s("pending")),
                    ("validation.1", s("_b.www.example.com. CNAME _y.acm-validations.aws.")),
                    ("validation.0", s("_a.example.com. CNAME _x.acm-validations.aws.")),
                ],
            ),
            row(
                "hostname.www",
                ResourceKind::Hostname,
                &[("dnsMode", s("manual")), ("records", TypedValue::List(vec![s("www.example.com. A 203.0.113.7")])), ("dnsVerified", TypedValue::Bool(false))],
            ),
            row("hostname.api", ResourceKind::Hostname, &[("records", TypedValue::List(vec![s("api.example.com. A 203.0.113.8")]))]),
            row("bucket.files", ResourceKind::Bucket, &[]),
        ];
        let mut state = State::empty("ns", "staging", Mode::Live, Uuid::parse("3f2b8c1e-9a4d-4e6f-8b2a-1c3d5e7f9a0b").unwrap());
        state.resources = rows;
        let got = records(&state);
        assert_eq!(got.len(), 4);
        // validation.<n> in numeric order, whatever the attribute order.
        assert_eq!(got[0].record, "_a.example.com. CNAME _x.acm-validations.aws.");
        assert_eq!(got[1].record, "_b.www.example.com. CNAME _y.acm-validations.aws.");
        assert_eq!((got[2].mode.as_str(), got[2].status.as_str()), ("manual", "pending"));
        assert_eq!((got[3].mode.as_str(), got[3].status.as_str()), ("zone", "unknown"));
        let text = render("staging", &got);
        assert!(text.starts_with("DNS records for `staging` (3 to publish at your DNS host):\n"), "{text}");
        assert!(text.contains("publish  www.example.com. A 203.0.113.7"), "{text}");
        assert!(text.contains("written  api.example.com. A 203.0.113.8"), "{text}");
        assert_eq!(json_of(&got)[0]["purpose"], "certificateValidation");
        assert_eq!(render("dev", &[]), "No DNS records for `dev`\n");
    }
}
