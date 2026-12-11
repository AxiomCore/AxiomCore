//! `axiom infra adopt --env <e> <resource>=<identifier>… [--allow-unowned]
//! [--out <file>]` (IF8 DC8-22).
//!
//! Plans the environment with each named resource taken over from an
//! existing cloud resource instead of created. The engine reads the
//! existing resource and refuses an adoption that would change it
//! (`AXINFRA_ADOPT_MISMATCH`, zero-difference rule), that finds nothing
//! (`AXINFRA_ADOPT_ABSENT`), or that belongs to no project of ours without
//! `--allow-unowned` (`AXINFRA_ADOPT_UNOWNED`). The change set shows each
//! as `adopt`; it is applied only through `apply --plan <file>`, approved
//! like any other change set. `apply` never adopts by itself.
use super::infra_engine::{self as eng, Done, Fail, Project, Res};
use infra_engine::{plan, AdoptRequest, EnvContext, PlanRequest};
use infra_model::codec::Document;
use infra_model::identity::InstanceIdGenerator;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;

/// The arguments of `axiom infra adopt`.
pub struct AdoptArgs<'a> {
    pub env: Option<&'a str>,
    /// `<resource>=<identifier>` pairs.
    pub resources: &'a [String],
    pub allow_unowned: bool,
    pub out: Option<&'a Path>,
}

/// Run `axiom infra adopt`.
pub async fn run(start: &Path, args: &AdoptArgs<'_>, as_json: bool) -> anyhow::Result<()> {
    let result = adopt(start, args).await;
    eng::emit("adopt", as_json, result)
}

/// `bucket.files=acme-files`, `queue.jobs=https://sqs…/jobs`,
/// `topic.events=arn:aws:sns:…:events`,
/// `topic.events=projects/p/topics/events`: the declared id and the
/// existing resource's physical name, plus a native id when the identifier
/// is an ARN, a URL or a full GCP name.
pub(super) fn parse_pair(pair: &str, allow_unowned: bool) -> Result<AdoptRequest, Fail> {
    let bad = |m: String| Fail::new("AXINFRA_CLI", m);
    let (resource, identifier) = pair
        .split_once('=')
        .filter(|(r, i)| !r.is_empty() && !i.is_empty())
        .ok_or_else(|| bad(format!("`{pair}` is not <resource>=<identifier> (for example bucket.files=acme-files)")))?;
    if !resource.contains('.') {
        return Err(bad(format!("`{resource}` is not a declared id such as bucket.files")));
    }
    let mut native_ids = BTreeMap::new();
    let physical = if identifier.starts_with("arn:") {
        native_ids.insert("arn".to_owned(), identifier.to_owned());
        identifier.rsplit([':', '/']).next().unwrap_or(identifier).to_owned()
    } else if identifier.starts_with("https://") {
        native_ids.insert("url".to_owned(), identifier.to_owned());
        identifier.trim_end_matches('/').rsplit('/').next().unwrap_or(identifier).to_owned()
    } else if identifier.starts_with("projects/") {
        native_ids.insert("name".to_owned(), identifier.to_owned());
        identifier.rsplit('/').next().unwrap_or(identifier).to_owned()
    } else {
        identifier.to_owned()
    };
    if physical.is_empty() {
        return Err(bad(format!("`{identifier}` names no resource")));
    }
    Ok(AdoptRequest { resource: resource.to_owned(), physical_name: physical, native_ids, allow_unowned })
}

pub(super) async fn adopt(start: &Path, args: &AdoptArgs<'_>) -> Res {
    if args.resources.is_empty() {
        return Err(Fail::new("AXINFRA_CLI", "name at least one <resource>=<identifier>"));
    }
    let requests: Vec<AdoptRequest> = args.resources.iter().map(|r| parse_pair(r, args.allow_unowned)).collect::<Result<_, _>>()?;
    let p = Project::load(start)?;
    let env = p.environment(args.env)?;
    // Each name must be a declared resource of the plan (before any cloud).
    for r in &requests {
        if !p.plan().resources.iter().any(|x| x.id == r.resource) {
            return Err(Fail::new("AIN310", format!("`{}` is not a resource of {}", r.resource, p.plan().namespace)));
        }
    }
    let bound = eng::engine_target(&p, &env).await?;
    let store = bound.store.as_dyn();
    let imports = p.imports(&env, None)?;
    let inputs = p.link_inputs(&env).await?;
    let cx = EnvContext::new(p.plan(), &env, None)?;
    let state = p.state(&cx, store)?;
    for r in &requests {
        if state.row(&r.resource).is_some() {
            return Err(Fail::new("AXINFRA_ADOPT_MISMATCH", format!("`{}` already has a state row in `{env}`; there is nothing to adopt", r.resource)));
        }
    }
    let mut req = PlanRequest::new(p.plan(), &env, &state, eng::now()?);
    req.store = store.kind();
    req.cli = eng::CLI_VERSION.into();
    req.imports = imports;
    req.authority = inputs.authority.clone();
    req.derived = inputs.derived.clone();
    req.adopt = requests;
    let planned = plan(&req, &bound.target, &mut InstanceIdGenerator::os()).await?;
    let sha = planned.change_sha256.to_hex();
    let mut j = eng::change_json(&planned.change_set, &sha, &planned.notes);
    if bound.live.is_some() {
        j["live"] = eng::live_json(&bound);
    }
    let mut human = eng::change_human(&planned.change_set, &sha);
    match args.out {
        Some(path) => {
            eng::write_private(path, &planned.change_set.to_canonical_bytes()?)?;
            j["out"] = json!(path);
            human.push_str(&format!("Wrote {}; apply it with `axiom infra apply --env {env} --plan {}`\n", path.display(), path.display()));
        }
        None => human.push_str(&format!("Nothing was adopted; save the change set with --out and apply it with `axiom infra apply --env {env} --plan <file>`\n")),
    }
    Ok(Done::ok(j, human))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_parse_to_adoption_requests() {
        let r = parse_pair("bucket.files=acme-files", false).unwrap();
        assert_eq!((r.resource.as_str(), r.physical_name.as_str(), r.native_ids.len(), r.allow_unowned), ("bucket.files", "acme-files", 0, false));
        let r = parse_pair("topic.events=arn:aws:sns:eu-west-1:123456789012:events", true).unwrap();
        assert_eq!(r.physical_name, "events");
        assert_eq!(r.native_ids["arn"], "arn:aws:sns:eu-west-1:123456789012:events");
        assert!(r.allow_unowned);
        let r = parse_pair("queue.jobs=https://sqs.eu-west-1.amazonaws.com/123456789012/jobs", false).unwrap();
        assert_eq!(r.physical_name, "jobs");
        assert!(r.native_ids.contains_key("url"));
        let r = parse_pair("topic.events=projects/shop-prod/topics/events", false).unwrap();
        assert_eq!((r.physical_name.as_str(), r.native_ids["name"].as_str()), ("events", "projects/shop-prod/topics/events"));
        for bad in ["bucket.files", "=x", "bucket.files=", "files=x"] {
            assert_eq!(parse_pair(bad, false).unwrap_err().code, "AXINFRA_CLI", "{bad}");
        }
    }
}

#[cfg(test)]
mod live_tests {
    use super::super::infra_state::fake::{self, Fake, ACCOUNT, BUCKET, CALLER};
    use super::*;

    /// DC8-22 on a fake AWS: an unknown resource is refused before any
    /// request; adopting a bucket that does not exist is
    /// `AXINFRA_ADOPT_ABSENT` (the driver read it through the fake).
    #[tokio::test]
    async fn adopt_reads_through_the_driver() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        fake::live_project(dir.path(), None);
        let fake = Fake::start(ACCOUNT, CALLER, BUCKET);
        fake::use_fake(&fake, home.path());
        let pairs = vec!["bucket.nope=legacy".to_owned()];
        let f = adopt(dir.path(), &AdoptArgs { env: Some("staging"), resources: &pairs, allow_unowned: false, out: None }).await.err().expect("unknown");
        assert_eq!(f.code, "AIN310", "{}", f.message);
        assert!(fake.seen().is_empty());
        let pairs = vec!["bucket.files=legacy-files".to_owned()];
        let out = dir.path().join("adopt.json");
        let f = adopt(dir.path(), &AdoptArgs { env: Some("staging"), resources: &pairs, allow_unowned: true, out: Some(&out) }).await.err().expect("absent");
        assert_eq!(f.code, infra_engine::codes::ADOPT_ABSENT, "{}: {}", f.code, f.message);
        assert!(fake.seen().iter().any(|s| s.path.contains("legacy-files")), "{:?}", fake.seen());
        assert!(!out.exists(), "nothing written");
    }
}
