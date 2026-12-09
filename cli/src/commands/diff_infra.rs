//! `axiom diff` for infrastructure artifacts.
//!
//! Two JSON files whose `format` is one of [`INFRA_FORMATS`] are compared as
//! documents, not as Acore sources. A built contract package (`.axiom`) that
//! carries an infrastructure contract is read as that contract. Both sides
//! must share one format, or the command fails `AXDIFF_FORMAT_MISMATCH`.
//! State documents are refused (`AXDIFF_STATE_FILE`): they hold physical
//! names and serials but no review value, and `axiom infra state` is the
//! tool for them.
//!
//! Lists of resources, actions, authority rows and the other keyed lists of
//! these formats are identified by their logical id (or the documented
//! composite key) before the values go through `acore_diff::diff`, so a
//! renamed `name` or a reordered list never reads as remove plus add. A list
//! whose elements do not all carry their key uniquely stays a list and uses
//! acore-diff's own identity heuristic.
//!
//! Renderers: `infra` prints resources, authority, risks and outputs grouped
//! by kind; `text`, `semantic`, `atom` and `changelog` work as for Acore
//! files, over the identity-keyed documents.
use anyhow::{bail, Context, Result};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

/// The document formats `axiom diff` compares.
pub const INFRA_FORMATS: [&str; 6] = [
    "axiom-infrastructure-contract/v1",
    "axiom-infrastructure-plan/v1",
    "axiom-infrastructure-outputs/v1",
    "axiom-infrastructure-link/v1",
    "axiom-infrastructure-change/v1",
    "axiom-sandbox-fidelity/v1",
];
/// The state format, refused.
pub const STATE_FORMAT: &str = "axiom-infrastructure-state/v1";
/// Largest document read (the change set's own limit).
const MAX_BYTES: u64 = 16 * 1024 * 1024;
/// The contract package format that may wrap an infrastructure contract.
const PACKAGE_FORMAT: &str = "axiom-package/v1";

/// What one input file is.
#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    /// A document of one of [`INFRA_FORMATS`].
    Infra { format: String, doc: Value },
    /// An infrastructure-family document `axiom diff` does not compare
    /// (state, seed, projects lock, …).
    Refused { format: String },
    /// Anything else: an Acore source, a lockfile, other JSON.
    Other,
}

fn is_infra_family(format: &str) -> bool {
    format.starts_with("axiom-infrastructure-") || format.starts_with("axiom-sandbox-")
}

/// Classify a file by its `format` string. Files that are not JSON objects
/// with a `format` of the infrastructure family are [`Input::Other`].
pub fn classify(path: &Path) -> Result<Input> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if ext == "acore" || ext == "lockfile" {
        return Ok(Input::Other);
    }
    let Ok(meta) = std::fs::metadata(path) else {
        return Ok(Input::Other);
    };
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return Ok(Input::Other);
    }
    let Ok(bytes) = std::fs::read(path) else {
        return Ok(Input::Other);
    };
    let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(Input::Other);
    };
    Ok(classify_value(doc))
}

/// [`classify`] for a parsed document.
pub fn classify_value(doc: Value) -> Input {
    let Some(format) = doc.get("format").and_then(Value::as_str).map(str::to_owned) else {
        return Input::Other;
    };
    if format == PACKAGE_FORMAT {
        // A built contract package: its infrastructure export, if any.
        return match doc.pointer("/payload/exports/infrastructure") {
            Some(inner) if inner.get("format").and_then(Value::as_str) == Some(INFRA_FORMATS[0]) => {
                Input::Infra { format: INFRA_FORMATS[0].to_owned(), doc: inner.clone() }
            }
            _ => Input::Other,
        };
    }
    if INFRA_FORMATS.contains(&format.as_str()) {
        return Input::Infra { format, doc };
    }
    if is_infra_family(&format) {
        return Input::Refused { format };
    }
    Input::Other
}

/// The infrastructure branch of `axiom diff`. Returns `Ok(false)` when
/// neither input is an infrastructure-family document, so the Acore path
/// runs unchanged.
pub fn handle(file1: &Path, file2: Option<&Path>, format: &str) -> Result<bool> {
    let first = classify(file1)?;
    let Some(file2) = file2 else {
        return match first {
            Input::Other => Ok(false),
            Input::Refused { format } if format == STATE_FORMAT => Err(state_refusal(file1)),
            _ => bail!("AXDIFF_FORMAT_MISMATCH: {} is an infrastructure document; name the second document to compare it with", file1.display()),
        };
    };
    let second = classify(file2)?;
    let docs = match (first, second) {
        (Input::Other, Input::Other) => return Ok(false),
        (Input::Refused { format }, _) | (_, Input::Refused { format }) if format == STATE_FORMAT => {
            let which = if matches!(classify(file1)?, Input::Refused { .. }) { file1 } else { file2 };
            return Err(state_refusal(which));
        }
        (Input::Refused { format }, _) | (_, Input::Refused { format }) => {
            bail!("AXDIFF_FORMAT_UNSUPPORTED: `{format}` documents are not compared; axiom diff compares {}", INFRA_FORMATS.join(", "))
        }
        (Input::Infra { format: a, .. }, Input::Infra { format: b, .. }) if a != b => {
            bail!("AXDIFF_FORMAT_MISMATCH: {} is `{a}` but {} is `{b}`; both sides must share one format", file1.display(), file2.display())
        }
        (Input::Infra { format: a, .. }, Input::Other) => {
            bail!("AXDIFF_FORMAT_MISMATCH: {} is `{a}` but {} is not an infrastructure document; both sides must share one format", file1.display(), file2.display())
        }
        (Input::Other, Input::Infra { format: b, .. }) => {
            bail!("AXDIFF_FORMAT_MISMATCH: {} is not an infrastructure document but {} is `{b}`; both sides must share one format", file1.display(), file2.display())
        }
        (Input::Infra { format, doc: old }, Input::Infra { doc: new, .. }) => (format, old, new),
    };
    let (doc_format, old, new) = docs;
    let out = render(&doc_format, &old, &new, format, &file1.display().to_string(), &file2.display().to_string())?;
    println!("{out}");
    Ok(true)
}

fn state_refusal(path: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "AXDIFF_STATE_FILE: {} is an infrastructure state document; state holds physical names and serials, not reviewable changes. Use `axiom infra state` to read it, or diff the plans or change sets instead",
        path.display()
    )
}

/// Render the comparison of two documents of `doc_format` in `format`.
pub fn render(doc_format: &str, old: &Value, new: &Value, format: &str, old_name: &str, new_name: &str) -> Result<String> {
    let (old_n, new_n) = (normalise(old, None), normalise(new, None));
    match format.to_lowercase().as_str() {
        "infra" => Ok(render_infra(doc_format, &old_n, &new_n, old_name, new_name)),
        "text" => {
            let a = serde_json::to_string_pretty(old).context("serialise")?;
            let b = serde_json::to_string_pretty(new).context("serialise")?;
            Ok(acore_diff::renderers::render_text_diff(&acore_diff::diff_text(&a, &b)))
        }
        other => {
            let patch = acore_diff::diff(&acore_diff::value_utils::from_json(&old_n), &acore_diff::value_utils::from_json(&new_n));
            Ok(match other {
                "atom" | "json-atom" => acore_diff::renderers::render_atom(&patch)?,
                "semantic" => acore_diff::renderers::render_semantic_diff(&patch),
                _ => acore_diff::renderers::render_changelog(&patch),
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Identity

/// The identity key (fields, possibly dotted) of the lists held by each
/// property name, tried in order. The first key every element carries
/// uniquely is used.
fn identity_keys(property: &str) -> &'static [&'static [&'static str]] {
    match property {
        "resources" => &[&["id"], &["resource"]],
        "actions" | "overrides" => &[&["resource"]],
        "authority" => &[&["workload", "grant"], &["workload", "grant", "cloudGrant.action"]],
        "providerGrants" => &[&["resource", "principal", "role", "target"]],
        "risks" => &[&["class", "resource"]],
        "reachability" => &[&["from.id", "to.id", "protocol"], &["change", "from.id", "to.id", "protocol"]],
        "workloads" | "outputs" | "environments" | "providers" | "parameters" | "notifications" | "engines" | "imports" | "kinds" => {
            &[&["id"], &["name"], &["alias"]]
        }
        "terraform" => &[&["root"]],
        "binds" => &[&["resource"], &["resource", "to"]],
        "deliveries" => &[&["queue"]],
        "properties" => &[&["name"]],
        "attributes" => &[&["resource", "attribute"], &["name"]],
        "cloudGrants" => &[&["grant", "action", "target"]],
        "bindings" => &[&["resource"], &["resource", "via"]],
        "secrets" => &[&["secret"], &["reference"]],
        "configuration" => &[&["resource", "key"]],
        "backends" => &[&["workload"]],
        _ => &[],
    }
}

/// String lists compared as sets.
fn is_set_list(property: &str) -> bool {
    matches!(property, "dependsOn" | "renamedFrom" | "grants" | "changed" | "replaceBecause" | "targets" | "incomplete" | "notes" | "notChecked")
}

fn field<'a>(v: &'a Value, dotted: &str) -> Option<&'a Value> {
    dotted.split('.').try_fold(v, |v, k| v.get(k))
}

fn key_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// The identity of each element under `key`, if every element has one and
/// none repeats.
fn keyed(items: &[Value], key: &[&str]) -> Option<Vec<String>> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let parts: Option<Vec<String>> = key.iter().map(|k| field(item, k).and_then(key_text)).collect();
        let k = parts?.join(" ");
        if !seen.insert(k.clone()) {
            return None;
        }
        out.push(k);
    }
    Some(out)
}

/// Replace keyed lists by objects keyed by identity, recursively. `property`
/// is the name of the property holding `v`.
pub fn normalise(v: &Value, property: Option<&str>) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (k.clone(), normalise(x, Some(k)))).collect()),
        Value::Array(items) => {
            let prop = property.unwrap_or("");
            if is_set_list(prop) && items.iter().all(Value::is_string) {
                let set: BTreeSet<&str> = items.iter().filter_map(Value::as_str).collect();
                if set.len() == items.len() {
                    return Value::Object(set.into_iter().map(|s| (s.to_owned(), Value::Bool(true))).collect());
                }
            }
            if items.iter().all(Value::is_object) {
                for key in identity_keys(prop) {
                    // Both sides of a diff choose independently; a list that
                    // changes key between sides still compares by value.
                    if let Some(ids) = keyed(items, key) {
                        let mut m = Map::new();
                        for (id, item) in ids.into_iter().zip(items) {
                            m.insert(id, normalise(item, None));
                        }
                        return Value::Object(m);
                    }
                }
            }
            Value::Array(items.iter().map(|x| normalise(x, None)).collect())
        }
        other => other.clone(),
    }
}

// ---------------------------------------------------------------------------
// The `infra` renderer

/// One section of the report: a title and the keyed collections it shows.
struct Section {
    title: &'static str,
    /// Paths into the normalised document; `*` matches every key of an
    /// object and prefixes the entry names with that key.
    paths: &'static [&'static [&'static str]],
    /// Additions widen and removals narrow (authority sections).
    authority: bool,
}

fn s(title: &'static str, paths: &'static [&'static [&'static str]], authority: bool) -> Section {
    Section { title, paths, authority }
}

fn sections(doc_format: &str) -> Vec<Section> {
    match doc_format {
        "axiom-infrastructure-plan/v1" => vec![
            s("Resources", &[&["resources"]], false),
            s("Authority", &[&["workloads", "*", "binds"]], true),
            s("Outputs", &[&["outputs"]], false),
        ],
        "axiom-infrastructure-contract/v1" => vec![s("Resources", &[&["resources"]], false), s("Outputs", &[&["outputs"]], false)],
        "axiom-infrastructure-change/v1" => vec![
            s("Resources", &[&["actions"]], false),
            s("Authority", &[&["authority"], &["providerGrants"], &["reachability"]], true),
            s("Risks", &[&["risks"]], false),
        ],
        "axiom-infrastructure-outputs/v1" => vec![s("Outputs", &[&["outputs"], &["attributes"]], false)],
        "axiom-infrastructure-link/v1" => vec![
            s("Resources", &[&["bindings"]], false),
            s("Authority", &[&["authorityRequest", "grants"], &["cloudGrants"], &["secrets"]], true),
            s("Outputs", &[&["configuration"]], false),
        ],
        "axiom-sandbox-fidelity/v1" => vec![s("Resources", &[&["resources"]], false)],
        _ => Vec::new(),
    }
}

/// Entries of the collection at `path`, keyed by display name.
fn collect(doc: &Value, path: &[&str], prefix: &str, out: &mut BTreeMap<String, Value>) {
    let Some((head, rest)) = path.split_first() else {
        match doc {
            Value::Object(m) => {
                for (k, v) in m {
                    out.insert(format!("{prefix}{k}"), v.clone());
                }
            }
            Value::Array(items) => {
                for (i, v) in items.iter().enumerate() {
                    out.insert(format!("{prefix}[{i}]"), v.clone());
                }
            }
            Value::Null => {}
            other => {
                out.insert(prefix.trim_end_matches(": ").to_owned(), other.clone());
            }
        }
        return;
    };
    if *head == "*" {
        if let Value::Object(m) = doc {
            for (k, v) in m {
                collect(v, rest, &format!("{prefix}{k}: "), out);
            }
        }
    } else if let Some(v) = doc.get(*head) {
        collect(v, rest, prefix, out);
    }
}

/// Remove the collection at `path` from `doc`, so "Other" shows the rest.
fn remove(doc: &mut Value, path: &[&str]) {
    match path {
        [] => {}
        [last] if *last != "*" => {
            if let Value::Object(m) = doc {
                m.remove(*last);
            }
        }
        [head, rest @ ..] => {
            if *head == "*" {
                if let Value::Object(m) = doc {
                    for v in m.values_mut() {
                        remove(v, rest);
                    }
                }
            } else if let Some(v) = doc.get_mut(*head) {
                remove(v, rest);
            }
        }
    }
}

fn compact(v: &Value) -> String {
    let s = match v {
        Value::String(s) => s.clone(),
        // A typed value with one member (`{"enum": "BucketAccess.private"}`).
        Value::Object(m) if m.len() == 1 && !m.values().next().is_some_and(|x| x.is_object() || x.is_array()) => {
            m.values().next().map(compact).unwrap_or_default()
        }
        other => other.to_string(),
    };
    if s.chars().count() > 80 {
        format!("{}…", s.chars().take(79).collect::<String>())
    } else {
        s
    }
}

/// One field change inside a modified entry, from an acore-diff operation.
fn field_lines(old: &Value, new: &Value) -> Vec<String> {
    let patch = acore_diff::diff(&acore_diff::value_utils::from_json(old), &acore_diff::value_utils::from_json(new));
    let mut lines: Vec<String> = patch
        .operations
        .iter()
        .map(|op| {
            let path = op.path.strip_prefix("$.").or_else(|| op.path.strip_prefix('$')).unwrap_or(&op.path);
            let path = if path.is_empty() { "(value)" } else { path };
            match (&op.old_value, &op.value) {
                (Some(o), Some(n)) => format!("{path}: {} → {}", compact(o), compact(n)),
                (None, Some(n)) => format!("+ {path}: {}", compact(n)),
                (Some(o), None) => format!("- {path}: {}", compact(o)),
                (None, None) => format!("{path}: changed"),
            }
        })
        .collect();
    lines.sort();
    lines
}

/// A short description of an entry, for added and removed lines.
fn describe(v: &Value) -> String {
    let mut bits = Vec::new();
    for k in ["kind", "action", "change", "class", "to", "role", "grant"] {
        if let Some(x) = v.get(k).and_then(Value::as_str) {
            bits.push(format!("{k} {x}"));
        }
    }
    if v.is_boolean() || v.is_null() {
        return String::new();
    }
    if bits.is_empty() && !v.is_object() {
        bits.push(compact(v));
    }
    bits.join(", ")
}

/// Count of entries a section showed, by sign.
#[derive(Default)]
struct Tally {
    added: usize,
    removed: usize,
    modified: usize,
}

fn render_section(out: &mut String, sec: &Section, old: &Value, new: &Value, risks: &mut Vec<String>, tally: &mut Tally) {
    let (mut a, mut b) = (BTreeMap::new(), BTreeMap::new());
    for p in sec.paths {
        let label = if sec.paths.len() > 1 { format!("{}: ", p.iter().rev().find(|s| **s != "*").copied().unwrap_or("")) } else { String::new() };
        collect(old, p, &label, &mut a);
        collect(new, p, &label, &mut b);
    }
    let names: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    let mut body = String::new();
    for name in names {
        match (a.get(name), b.get(name)) {
            (None, Some(v)) => {
                tally.added += 1;
                let d = describe(v);
                let tag = if sec.authority { "  (widened)" } else { "" };
                let _ = writeln!(body, "  + {name}{}{tag}", if d.is_empty() { String::new() } else { format!("  [{d}]") });
                if sec.authority {
                    risks.push(format!("authority widened: {name}"));
                }
            }
            (Some(v), None) => {
                tally.removed += 1;
                let d = describe(v);
                let tag = if sec.authority { "  (narrowed)" } else { "" };
                let _ = writeln!(body, "  - {name}{}{tag}", if d.is_empty() { String::new() } else { format!("  [{d}]") });
                if sec.title == "Resources" && v.get("kind").is_some() {
                    let kept = v.get("removal").and_then(Value::as_str) == Some("retain");
                    risks.push(if kept {
                        format!("delete: {name} leaves the plan (removal retain: the cloud resource and its data are kept)")
                    } else {
                        format!("data loss: {name} leaves the plan and is deleted with its data")
                    });
                }
            }
            (Some(o), Some(n)) if o != n => {
                tally.modified += 1;
                let _ = writeln!(body, "  ~ {name}");
                for line in field_lines(o, n) {
                    let _ = writeln!(body, "      {line}");
                }
                if sec.title == "Resources" {
                    let access = |v: &Value| v.pointer("/properties/access/value").map(compact).unwrap_or_default();
                    let (ao, an) = (access(o), access(n));
                    if ao != an && an.to_lowercase().contains("public") && !ao.to_lowercase().contains("public") {
                        risks.push(format!("exposure: {name} becomes {an}"));
                    }
                }
            }
            _ => {}
        }
    }
    if !body.is_empty() {
        let _ = writeln!(out, "\n{}", sec.title);
        out.push_str(&body);
    }
}

/// The `infra` renderer: resources, authority, risks and outputs grouped by
/// kind, then any other field that changed.
pub fn render_infra(doc_format: &str, old: &Value, new: &Value, old_name: &str, new_name: &str) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{doc_format}: {old_name} → {new_name}");
    let secs = sections(doc_format);
    let mut risks = Vec::new();
    let mut tally = Tally::default();
    let mut listed_risks = None;
    for sec in &secs {
        if sec.title == "Risks" {
            listed_risks = Some(sec);
            continue;
        }
        render_section(&mut out, sec, old, new, &mut risks, &mut tally);
    }
    if let Some(sec) = listed_risks {
        // The change set lists its own risks; show those, not derived ones.
        risks.clear();
        render_section(&mut out, sec, old, new, &mut risks, &mut tally);
    } else if !risks.is_empty() {
        let _ = writeln!(out, "\nRisks");
        for r in &risks {
            let _ = writeln!(out, "  ! {r}");
        }
    }
    let (mut ro, mut rn) = (old.clone(), new.clone());
    for sec in &secs {
        for p in sec.paths {
            remove(&mut ro, p);
            remove(&mut rn, p);
        }
    }
    let other = field_lines(&ro, &rn);
    if !other.is_empty() {
        let _ = writeln!(out, "\nOther");
        for line in &other {
            let _ = writeln!(out, "  ~ {line}");
        }
    }
    if tally.added + tally.removed + tally.modified == 0 && other.is_empty() {
        let _ = writeln!(out, "\nNo changes.");
    } else {
        let _ = write!(out, "\n{} added, {} removed, {} modified", tally.added, tally.removed, tally.modified);
        if !other.is_empty() {
            let _ = write!(out, ", {} other field change{}", other.len(), if other.len() == 1 { "" } else { "s" });
        }
        out.push('\n');
    }
    out.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn plan(resources: Value, workloads: Value) -> Value {
        json!({"format": "axiom-infrastructure-plan/v1", "namespace": "t.infra", "resources": resources, "workloads": workloads, "outputs": []})
    }

    #[test]
    fn classifies_by_format_string() {
        assert!(matches!(classify_value(json!({"format": "axiom-infrastructure-plan/v1"})), Input::Infra { .. }));
        assert_eq!(classify_value(json!({"format": STATE_FORMAT})), Input::Refused { format: STATE_FORMAT.into() });
        assert_eq!(classify_value(json!({"format": "axiom-infrastructure-seed/v1"})), Input::Refused { format: "axiom-infrastructure-seed/v1".into() });
        assert_eq!(classify_value(json!({"format": "axiom-semantic-change/v1"})), Input::Other);
        assert_eq!(classify_value(json!({"name": "x"})), Input::Other);
        let pkg = json!({"format": "axiom-package/v1", "payload": {"exports": {"infrastructure": {"format": INFRA_FORMATS[0], "resources": []}}}});
        assert!(matches!(classify_value(pkg), Input::Infra { format, .. } if format == INFRA_FORMATS[0]));
        assert_eq!(classify_value(json!({"format": "axiom-package/v1", "payload": {}})), Input::Other);
    }

    #[test]
    fn resources_are_keyed_by_logical_id_not_name() {
        let v = json!({"resources": [{"id": "bucket.a", "name": "x"}, {"id": "queue.b", "name": "x"}]});
        let n = normalise(&v, None);
        assert!(n["resources"]["bucket.a"].is_object());
        assert!(n["resources"]["queue.b"].is_object());
        // Repeated ids keep the list.
        let dup = json!({"resources": [{"id": "a"}, {"id": "a"}]});
        assert!(normalise(&dup, None)["resources"].is_array());
        // Sets of strings.
        let s = normalise(&json!({"dependsOn": ["b", "a"]}), None);
        assert_eq!(s["dependsOn"], json!({"a": true, "b": true}));
    }

    #[test]
    fn infra_report_groups_resources_authority_and_risks() {
        let old = plan(
            json!([{"id": "queue.orders", "kind": "queue", "removal": "destroy", "properties": [{"name": "visibility", "value": {"duration": "30s"}}]},
                   {"id": "topic.events", "kind": "topic", "removal": "destroy", "properties": []}]),
            json!([{"id": "workload.api", "binds": [{"resource": "orders", "to": "queue.orders"}]}]),
        );
        let new = plan(
            json!([{"id": "queue.orders", "kind": "queue", "removal": "destroy", "properties": [{"name": "visibility", "value": {"duration": "60s"}}]},
                   {"id": "bucket.images", "kind": "bucket", "removal": "retain", "properties": []}]),
            json!([{"id": "workload.api", "binds": [{"resource": "orders", "to": "queue.orders"}, {"resource": "images", "to": "bucket.images"}]}]),
        );
        let r = render("axiom-infrastructure-plan/v1", &old, &new, "infra", "a", "b").unwrap();
        assert!(r.contains("Resources\n"), "{r}");
        assert!(r.contains("  + bucket.images  [kind bucket]"), "{r}");
        assert!(r.contains("  - topic.events  [kind topic]"), "{r}");
        assert!(r.contains("  ~ queue.orders\n      properties['visibility'].value.duration: 30s → 60s") || r.contains("  ~ queue.orders\n      properties.visibility.value.duration: 30s → 60s"), "{r}");
        assert!(r.contains("Authority\n  + workload.api: images  [to bucket.images]  (widened)"), "{r}");
        assert!(r.contains("Risks\n"), "{r}");
        assert!(r.contains("data loss: topic.events"), "{r}");
        assert!(r.contains("authority widened: workload.api: images"), "{r}");
        assert!(r.contains("2 added, 1 removed, 1 modified"), "{r}");
    }

    #[test]
    fn identical_documents_report_no_changes() {
        let p = plan(json!([{"id": "bucket.a", "kind": "bucket"}]), json!([]));
        let r = render("axiom-infrastructure-plan/v1", &p, &p, "infra", "a", "b").unwrap();
        assert!(r.ends_with("No changes."), "{r}");
    }

    #[test]
    fn exposure_risk_when_a_bucket_becomes_public() {
        let a = plan(json!([{"id": "bucket.a", "kind": "bucket", "properties": [{"name": "access", "value": {"enum": "BucketAccess.private"}}]}]), json!([]));
        let b = plan(json!([{"id": "bucket.a", "kind": "bucket", "properties": [{"name": "access", "value": {"enum": "BucketAccess.publicRead"}}]}]), json!([]));
        let r = render("axiom-infrastructure-plan/v1", &a, &b, "infra", "a", "b").unwrap();
        assert!(r.contains("exposure: bucket.a becomes BucketAccess.publicRead"), "{r}");
    }
}
