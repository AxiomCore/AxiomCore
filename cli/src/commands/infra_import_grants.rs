//! `axiom infra import report`: the grants comparison (IF7 design contract
//! §1 and §5 "Grants"; IF0 part 60 §4.5, §6.5 G1–G7, §7.1).
//!
//! The derived authority request is the `cloudGrants[]` of the link records
//! `axiom infra link` wrote for an environment (`--env`), or of named link
//! files (`--link`). Each workload's principal is named with `--principal
//! <workload>=<who>`: a Terraform address (`Terraform.google_service_account.api`
//! or `<Alias>.…`), or a literal member (`serviceAccount:…`, an AWS role
//! ARN). A workload without one runs as an identity Axiom manages.
//!
//! The comparison itself is acore's (`infrastructure::terraform_grants`).
//! Missing grants are printed as Terraform snippets for the author (G2
//! default); Axiom never writes to a Terraform resource.
use acore::infrastructure::terraform::RootRead;
use acore::infrastructure::terraform_grants::{self as tg, Comparison, Outcome, WorkloadPrincipal};
use anyhow::{Result, anyhow, bail};
use axiom_lib::infrastructure::link::LinkRecord;
use axiom_lib::infrastructure::plan::Plan;
use axiom_terraform::report::{Report, RootReport};
use clap::Args;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Options of `axiom infra import report` for the grants comparison.
#[derive(Debug, Clone, Default, Args)]
pub struct GrantsArgs {
    /// Compare the Terraform roots' grants with the authority the workloads
    /// of this environment need (the link records `axiom infra link` wrote).
    #[arg(long = "env", value_name = "ENV", global = true)]
    pub env: Option<String>,
    /// Compare with the authority of this link record (`link.json`). Repeatable.
    #[arg(long = "link", value_name = "FILE", global = true)]
    pub links: Vec<PathBuf>,
    /// Who a workload runs as: `<workload>=Terraform.<type>.<name>`, an alias
    /// reference, or a member (`serviceAccount:…`, an AWS role ARN). Repeatable.
    /// Without it the workload's identity is one Axiom manages.
    #[arg(long = "principal", value_name = "WORKLOAD=WHO", global = true)]
    pub principals: Vec<String>,
}

thread_local! {
    /// The options of this command, set by `execute` (the report function
    /// keeps its signature), and the comparison it computed, for the text
    /// output.
    static OPTIONS: RefCell<GrantsArgs> = RefCell::new(GrantsArgs::default());
    static LAST: RefCell<Option<Comparison>> = const { RefCell::new(None) };
}

/// Remember the command's options.
pub fn set(args: &GrantsArgs) {
    OPTIONS.with(|o| *o.borrow_mut() = args.clone());
}

fn requested(args: &GrantsArgs) -> bool {
    args.env.is_some() || !args.links.is_empty()
}

/// `<who>` of `--principal`.
pub fn parse_principal(who: &str, roots: &[RootRead]) -> Result<WorkloadPrincipal> {
    let who = who.trim();
    if who.is_empty() {
        bail!("--principal needs `<workload>=<who>`");
    }
    if who.contains(':') {
        return Ok(WorkloadPrincipal::Member(who.to_string()));
    }
    // `Terraform.<type>.<name>` or `<Alias>.<type>.<name>`: drop the namespace.
    let address = match who.split_once('.') {
        Some((ns, rest)) if ns.chars().next().is_some_and(char::is_uppercase) => rest,
        _ => who,
    };
    let base = |a: &str| a.split('[').next().unwrap_or(a).to_string();
    let known = roots.iter().any(|r| r.ir.resources.iter().any(|res| res.address == address || base(&res.address) == base(address)));
    if !known {
        bail!("--principal `{who}` names no resource of the project's Terraform roots");
    }
    Ok(WorkloadPrincipal::Terraform(address.to_string()))
}

/// Link records named by the options, sorted by path.
fn records(project_root: &Path, args: &GrantsArgs) -> Result<Vec<(PathBuf, LinkRecord)>> {
    let mut paths: Vec<PathBuf> = args.links.clone();
    if let Some(env) = &args.env {
        let dir = project_root.join(".axiom/infrastructure").join(env);
        let mut found = Vec::new();
        // `<env>/<workload>/link.json` and `<env>/<instance>/<workload>/link.json`.
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.join("link.json").is_file() {
                found.push(p.join("link.json"));
            } else if p.is_dir() {
                for f in std::fs::read_dir(&p).into_iter().flatten().flatten() {
                    if f.path().join("link.json").is_file() {
                        found.push(f.path().join("link.json"));
                    }
                }
            }
        }
        if found.is_empty() {
            bail!("no link records for environment `{env}` under {}; run `axiom infra link` first", dir.display());
        }
        paths.extend(found);
    }
    paths.sort();
    paths.dedup();
    paths
        .into_iter()
        .map(|p| {
            let bytes = std::fs::read(&p).map_err(|e| anyhow!("cannot read {}: {e}", p.display()))?;
            let record = LinkRecord::from_canonical_bytes(&bytes).map_err(|e| anyhow!("{}: {e}", p.display()))?;
            Ok((p, record))
        })
        .collect()
}

/// The report with the grants comparison, when the options ask for one.
pub fn with_grants(project_root: &Path, plan: Option<&Plan>, roots: &[RootRead], mut report: Report) -> Result<Report> {
    let args = OPTIONS.with(|o| o.borrow().clone());
    if !requested(&args) {
        if !args.principals.is_empty() {
            bail!("--principal needs --env or --link");
        }
        return Ok(report);
    }
    let Some(plan) = plan else {
        bail!("the project does not compile, so its authority cannot be compared");
    };
    let records = records(project_root, &args)?;
    // Records name `workload.<name>` (or `_dev`); the report says `<name>`.
    let name = |r: &LinkRecord| r.workload.strip_prefix("workload.").unwrap_or(&r.workload).to_string();
    let mut principals = BTreeMap::new();
    for p in &args.principals {
        let Some((workload, who)) = p.split_once('=') else {
            bail!("--principal `{p}`: write `<workload>=<who>`");
        };
        let workload = workload.trim().strip_prefix("workload.").unwrap_or(workload.trim());
        if !records.iter().any(|(_, r)| name(r) == workload) {
            let names: Vec<String> = records.iter().map(|(_, r)| name(r)).collect();
            bail!("--principal: no link record for workload `{workload}` (records: {})", names.join(", "));
        }
        principals.insert(workload.to_string(), parse_principal(who, roots)?);
    }
    let names: Vec<String> = records.iter().map(|(_, r)| name(r)).collect();
    let needs = tg::needs_from(names.iter().zip(&records).map(|(n, (_, r))| (n.as_str(), r.cloud_grants.as_slice())), &principals);
    let cmp = tg::compare(roots, plan, &needs);
    tg::apply(&mut report, &cmp);
    LAST.with(|l| *l.borrow_mut() = Some(cmp));
    Ok(report)
}

/// The grants line of one root in the text report.
pub fn root_line(r: &RootReport) -> String {
    if LAST.with(|l| l.borrow().is_none()) {
        return String::new();
    }
    let c = &r.grants_comparison;
    format!(
        "  grants: satisfied {}  missing {}  unknownExisting {}  excess {}\n",
        c.satisfied, c.missing, c.unknown_existing, c.excess
    )
}

/// The text after the roots: what was not compared, and the snippets.
pub fn tail_text() -> String {
    LAST.with(|l| {
        let Some(cmp) = l.borrow().clone() else {
            return String::new();
        };
        let mut text = String::new();
        if !cmp.not_terraform.is_empty() {
            text.push_str(&format!(
                "{} derived grant{} on resources Axiom owns (not compared)\n",
                cmp.not_terraform.len(),
                if cmp.not_terraform.len() == 1 { "" } else { "s" }
            ));
        }
        for row in cmp.rows.iter().filter(|r| r.outcome != Outcome::Satisfied) {
            let word = if row.outcome == Outcome::Missing { "missing" } else { "unknownExisting" };
            text.push_str(&format!("AIN472 {word}: workload `{}` needs `{}` on `{}` ({})\n", row.workload, row.action, row.address, row.root));
        }
        let snippets = cmp.snippets();
        if !snippets.is_empty() {
            text.push_str("\nTerraform to add for the missing grants (review it; Axiom does not apply it):\n\n");
            for s in snippets {
                text.push_str(s);
                text.push('\n');
            }
        }
        text
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn principals_parse() {
        assert_eq!(parse_principal("serviceAccount:a@p.iam.gserviceaccount.com", &[]).unwrap(), WorkloadPrincipal::Member("serviceAccount:a@p.iam.gserviceaccount.com".into()));
        assert_eq!(parse_principal("arn:aws:iam::1:role/api", &[]).unwrap(), WorkloadPrincipal::Member("arn:aws:iam::1:role/api".into()));
        assert!(parse_principal("Terraform.google_service_account.api", &[]).is_err(), "no root names it");
        assert!(parse_principal("", &[]).is_err());
    }

    #[test]
    fn nothing_requested_leaves_the_report() {
        set(&GrantsArgs::default());
        let report = axiom_terraform::report::report(vec![]);
        let same = with_grants(Path::new("."), None, &[], report.clone()).unwrap();
        assert_eq!(same, report);
        set(&GrantsArgs { principals: vec!["api=x".into()], ..Default::default() });
        assert!(with_grants(Path::new("."), None, &[], report).is_err());
        set(&GrantsArgs::default());
    }
}
