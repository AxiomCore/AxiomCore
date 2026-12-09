//! Security Mode for infrastructure projects (IF18 design contract TR-3):
//! `axiom security check <infrastructure project>`.
//!
//! The project is compiled offline (no credentials, no cloud) and its plan
//! is evaluated by axiom-lib's `AXSEC-2xx` rules together with evidence
//! built here from the Terraform roots the compiler read (acore's
//! `RootRead`s): every managed resource instance with its known attribute
//! values, and every IAM triple of the Terraform IR. Unknown and withheld
//! values are left out, so no secret value reaches the evidence; evidence
//! names no environment, since a Terraform root is shared by all of them.
use super::infra::{self, Compiled};
use acore::infrastructure::terraform::RootRead;
use anyhow::{anyhow, bail, Result};
use axiom_lib::config::{compile_project_security_manifest, SecurityProject};
use axiom_lib::infrastructure::security::{
    blocks, EvidenceGrant, EvidenceResource, InfrastructureSecurityEvidence, InfrastructureSecurityInput,
};
use axiom_lib::security::{SecurityManifest, INFRASTRUCTURE_RULE_SET_VERSION};
use axiom_terraform::ir::{Actions, Arg, Effect, Grant, Mode, PathSeg, PrincipalKind, TfJson, TfValue};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// The infrastructure project that owns `path` (a folder, or a file inside
/// the project), when its `AxiomDeps.toml` says `type = "infrastructure"`.
pub fn infrastructure_root(path: &Path) -> Option<PathBuf> {
    if !path.exists() {
        return None;
    }
    let root = super::infra_link::owning_root(path)?;
    let text = std::fs::read_to_string(root.join("AxiomDeps.toml")).ok()?;
    let manifest = axiom_lib::deps_manifest::parse_axiom_deps_v2(&text).ok()?;
    (manifest.contract_type.as_deref() == Some(axiom_lib::deps_manifest::INFRASTRUCTURE_CONTRACT_TYPE)).then_some(root)
}

/// Sanitised evidence from the Terraform roots of a compiled project.
pub fn evidence(roots: &[RootRead]) -> InfrastructureSecurityEvidence {
    let mut out = InfrastructureSecurityEvidence::default();
    for root in roots {
        for r in root.ir.resources.iter().filter(|r| r.mode == Mode::Managed) {
            match &r.instance_values {
                Some(instances) if !instances.is_empty() => {
                    for i in instances {
                        out.resources.push(EvidenceResource {
                            address: i.address.clone(),
                            ty: r.ty.clone(),
                            environment: None,
                            values: values(&i.arguments),
                        });
                    }
                }
                _ => out.resources.push(EvidenceResource {
                    address: r.address.clone(),
                    ty: r.ty.clone(),
                    environment: None,
                    values: values(&r.arguments),
                }),
            }
        }
        out.grants.extend(root.ir.grants.iter().filter_map(grant));
    }
    out.resources.sort_by(|a, b| a.address.cmp(&b.address));
    out.resources.dedup_by(|a, b| a.address == b.address);
    out.grants.sort_by(|a, b| (&a.address, &a.principal, &a.target).cmp(&(&b.address, &b.principal, &b.target)));
    out.grants.dedup();
    out
}

/// Known attribute values as one JSON object, built from the arguments'
/// paths (`ingress[0].cidr_blocks`). Unknown and withheld values are absent.
fn values(args: &[Arg]) -> Value {
    let mut root = Value::Object(Map::new());
    for arg in args {
        if let Some(value) = known(&arg.value) {
            insert(&mut root, &arg.path, value);
        }
    }
    root
}

fn insert(at: &mut Value, path: &[PathSeg], value: Value) {
    let Some((first, rest)) = path.split_first() else {
        *at = value;
        return;
    };
    match first {
        PathSeg::Attr(name) | PathSeg::Key(name) => {
            if !at.is_object() {
                *at = Value::Object(Map::new());
            }
            if let Value::Object(map) = at {
                insert(map.entry(name.clone()).or_insert(Value::Null), rest, value);
            }
        }
        PathSeg::Index(index) => {
            let Ok(index) = index.parse::<usize>() else { return };
            if index > 4096 {
                return;
            }
            if !at.is_array() {
                *at = Value::Array(Vec::new());
            }
            if let Value::Array(items) = at {
                if items.len() <= index {
                    items.resize(index + 1, Value::Null);
                }
                insert(&mut items[index], rest, value);
            }
        }
    }
}

/// The plain JSON of a known value; `None` when it, or anything inside it,
/// is unknown or withheld (a partly known list is left out whole, so a rule
/// never reads half of it).
fn known(value: &TfValue) -> Option<Value> {
    let TfValue::Known(json) = value else { return None };
    Some(match json {
        TfJson::String(s) => Value::String(s.clone()),
        TfJson::Number(n) => n
            .parse::<i64>()
            .map(Value::from)
            .ok()
            .or_else(|| n.parse::<f64>().ok().and_then(serde_json::Number::from_f64).map(Value::Number))
            .unwrap_or_else(|| Value::String(n.clone())),
        TfJson::Bool(b) => Value::Bool(*b),
        TfJson::Null(_) => Value::Null,
        TfJson::List(items) | TfJson::Tuple(items) | TfJson::Set(items) => {
            Value::Array(items.iter().map(known).collect::<Option<Vec<_>>>()?)
        }
        TfJson::Map(entries) => {
            Value::Object(entries.iter().map(|e| Some((e.key.clone(), known(&e.value)?))).collect::<Option<Map<_, _>>>()?)
        }
        TfJson::Object(entries) => {
            Value::Object(entries.iter().map(|e| Some((e.name.clone(), known(&e.value)?))).collect::<Option<Map<_, _>>>()?)
        }
    })
}

fn known_string(value: &TfValue) -> Option<String> {
    match value {
        TfValue::Known(TfJson::String(s)) => Some(s.clone()),
        _ => None,
    }
}

/// One IAM triple of the Terraform IR; deny statements are not grants.
fn grant(g: &Grant) -> Option<EvidenceGrant> {
    if g.effect == Effect::Deny {
        return None;
    }
    let principal = known_string(&g.principal.value)
        .or_else(|| match g.principal.kind {
            PrincipalKind::AllUsers => Some("allUsers".to_owned()),
            PrincipalKind::AllAuthenticatedUsers => Some("allAuthenticatedUsers".to_owned()),
            _ => None,
        })
        .or_else(|| g.principal.r#ref.clone())
        .unwrap_or_else(|| "unknown".to_owned());
    let address = match &g.source.instance {
        Some(key) => format!("{}{}", g.source.address, key.suffix()),
        None => g.source.address.clone(),
    };
    let target = g
        .target
        .value
        .as_ref()
        .and_then(known_string)
        .or_else(|| g.target.address.clone())
        .unwrap_or_else(|| g.target.ty.clone());
    Some(EvidenceGrant {
        address,
        principal,
        role: g.role.as_ref().and_then(known_string),
        actions: match &g.actions {
            Actions::Decided(actions) => actions.clone(),
            Actions::Unknown(_) => Vec::new(),
        },
        target,
        environment: None,
    })
}

/// Compile the project and its security manifest.
pub fn manifest(compiled: &Compiled) -> Result<(SecurityManifest, InfrastructureSecurityEvidence)> {
    let Some(plan) = compiled.output.plan.as_ref().filter(|_| compiled.errors() == 0) else {
        eprint!("{}", infra::render_diagnostics(&compiled.output.diagnostics, &compiled.input));
        bail!("AIN303: the infrastructure project {} does not compile", compiled.root.display());
    };
    let evidence = evidence(&compiled.output.terraform);
    let input = InfrastructureSecurityInput { plan, evidence: Some(&evidence) };
    let manifest = compile_project_security_manifest(SecurityProject::Infrastructure(input))?
        .ok_or_else(|| anyhow!("internal: an infrastructure project always has a security manifest"))?;
    Ok((manifest, evidence))
}

/// `axiom security check` on an infrastructure project.
pub fn check(root: &Path, json: bool, fail_on_warning: bool) -> Result<()> {
    let compiled = infra::compile_at(root, None)?;
    let (report, evidence) = manifest(&compiled)?;
    let errors = report.findings.iter().filter(|f| f.severity == "error").count();
    let warnings = report.findings.iter().filter(|f| f.severity == "warning").count();
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "Security Mode (infrastructure, rules {}) · {} error(s), {} warning(s) · {} resource(s), {} Terraform resource(s), {} grant(s) read",
            INFRASTRUCTURE_RULE_SET_VERSION,
            errors,
            warnings,
            compiled.output.plan.as_ref().map_or(0, |p| p.resources.len()),
            evidence.resources.len(),
            evidence.grants.len(),
        );
        for finding in &report.findings {
            println!(
                "{} {} [{}] {}\n  → {}",
                finding.rule,
                finding.severity.to_uppercase(),
                finding.target,
                finding.message,
                finding.remediation
            );
        }
    }
    // Errors (a protected environment is affected) always block; warnings
    // block with `--fail-on-warning`.
    if blocks(&report, fail_on_warning) {
        return Err(anyhow!("security check found {errors} error(s) and {warnings} warning(s)"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axiom_terraform::ir::{Empty, ObjEntry, Tier};

    fn arg(path: Vec<PathSeg>, value: TfValue) -> Arg {
        Arg { path, value, tier: Tier::Declared, basis: None, observed_serial: None, span: None }
    }

    #[test]
    fn values_follow_paths_and_drop_unknown_or_withheld_values() {
        let attr = |s: &str| PathSeg::Attr(s.into());
        let args = vec![
            arg(vec![attr("ingress"), PathSeg::Index("0".into()), attr("from_port")], TfValue::Known(TfJson::Number("22".into()))),
            arg(
                vec![attr("ingress"), PathSeg::Index("0".into()), attr("cidr_blocks")],
                TfValue::Known(TfJson::List(vec![TfValue::string("0.0.0.0/0")])),
            ),
            arg(vec![attr("password")], TfValue::withheld(axiom_terraform::value::WithheldReason::SensitiveVariable)),
            arg(vec![attr("tags")], TfValue::Known(TfJson::Object(vec![ObjEntry { name: "team".into(), value: TfValue::string("shop") }]))),
            arg(vec![attr("nothing")], TfValue::Known(TfJson::Null(Empty {}))),
        ];
        let v = values(&args);
        assert_eq!(v["ingress"][0]["from_port"], 22);
        assert_eq!(v["ingress"][0]["cidr_blocks"][0], "0.0.0.0/0");
        assert_eq!(v["tags"]["team"], "shop");
        assert!(v.get("password").is_none(), "{v}");
        assert!(v["nothing"].is_null());
    }

    #[test]
    fn a_partly_unknown_list_is_left_out_whole() {
        let list = TfValue::Known(TfJson::List(vec![
            TfValue::string("10.0.0.0/8"),
            TfValue::unknown(axiom_terraform::value::UnknownReason::Computed, None),
        ]));
        assert!(known(&list).is_none());
    }
}
