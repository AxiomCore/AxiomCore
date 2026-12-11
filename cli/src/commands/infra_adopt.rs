//! `axiom infra adopt`, two forms on one subcommand (TRAIN M16):
//!
//! ## `adopt --env <e> <resource>=<identifier>… [--allow-unowned] [--out <file>]` (IF8 DC8-22)
//!
//! Plans the environment with each named resource taken over from an
//! existing cloud resource instead of created. The engine reads the
//! existing resource and refuses an adoption that would change it
//! (`AXINFRA_ADOPT_MISMATCH`, zero-difference rule), that finds nothing
//! (`AXINFRA_ADOPT_ABSENT`), or that belongs to no project of ours without
//! `--allow-unowned` (`AXINFRA_ADOPT_UNOWNED`). The change set shows each
//! as `adopt`; it is applied only through `apply --plan <file>`, approved
//! like any other change set. `apply` never adopts by itself.
//!
//! ## `adopt --from-terraform <alias>`: move Terraform-owned
//! resources under Axiom, one step per run (IF16 TD-9, TD-10; part 60
//! §6.4). Experimental.
//!
//! Each selected instance moves one position per run
//! (`T → A1 → A2 → A3 → A4 → O`); the engine (`adopt_terraform`) moves it
//! under the Axiom state lock with **reads only** and prints the next
//! command or edit. Evidence comes from fresh OpenTofu captures of the root
//! (`infra-terraform`'s adopter, in private copies; never an apply). The
//! review files (`adopt-<date>.tf`: `removed { lifecycle { destroy = false }
//! }` and the reverse `import` blocks; `release-<date>.tf`) are written to
//! `.axiom/terraform/adopt/<alias>/` for the team to apply with their own
//! pipeline; the Terraform root itself is never written.
//!
//! `--rollback` backs instances at `A1`–`A3` out with no cloud call, and an
//! instance at `A4` once Terraform holds it again. `--release <address>`
//! hands an adopted instance (`O`) back: the row turns read-only and
//! `release-<date>.tf` holds the `import` block; after the team applies it,
//! the next `--release` run verifies a zero-change Terraform plan and
//! forgets the row (`AXINFRA_ADOPT_RELEASE_PENDING` until then).
//!
//! Adoption is for live environments and roots with `ownership: reference`;
//! a `driven` root is refused (`AXINFRA_ADOPT_DRIVEN_ROOT`) since Axiom
//! already applies it. A rollback from `A3` reads Terraform state first and
//! keeps the row (`AXINFRA_ADOPT_RELEASE_PENDING`) when the team already
//! applied the `removed` block. Exit 0 when every selected instance
//! moved or was already where the run leaves it; 1 on the first refusal
//! (its code: `AIN485`, `AIN486`, `AIN487`, `AIN495`,
//! `AXINFRA_ADOPT_RELEASE_PENDING`, …), with the per-instance report.

use super::infra_engine::{self as eng, Done, Fail, Project, Res};
use clap::Args;
use infra_engine::adopt::terraform::{terraform_instances, TfAdoptEvidence, TfAdoptOp, TfAdoptRequest, TfInstanceRef, TfPosition};
use infra_engine::{plan, AdoptRequest, EnvContext, PlanRequest};
use infra_model::codec::Document;
use infra_model::identity::InstanceIdGenerator;
use infra_model::Mode;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// `axiom infra adopt`: take existing cloud resources over by name (IF8),
/// or move Terraform-owned resources under Axiom one step per run (IF16).
#[derive(Debug, Args)]
pub struct AdoptArgs {
    /// `<resource>=<identifier>`, for example bucket.files=acme-files (IF8:
    /// plan taking over an existing cloud resource instead of creating it).
    #[arg(value_name = "RESOURCE=IDENTIFIER", required_unless_present = "from_terraform")]
    pub resources: Vec<String>,
    /// Adopt a resource that carries no Axiom ownership tag (with RESOURCE=IDENTIFIER).
    #[arg(long)]
    pub allow_unowned: bool,
    /// Write the change set here, for `apply --plan` (with RESOURCE=IDENTIFIER).
    #[arg(long, value_name = "FILE")]
    pub out: Option<PathBuf>,
    /// The Terraform root (its alias, its directory as written, or its path).
    #[arg(long = "from-terraform", value_name = "ALIAS", conflicts_with_all = ["resources", "allow_unowned", "out"])]
    pub from_terraform: Option<String>,
    /// Only this Terraform address (repeatable). Default: every resource the
    /// project promotes from the root.
    #[arg(long = "address", value_name = "ADDRESS", requires = "from_terraform")]
    pub addresses: Vec<String>,
    /// Environment (default: the single emulated environment; `--from-terraform`
    /// needs a live one).
    #[arg(long = "env", value_name = "NAME")]
    pub env: Option<String>,
    /// Back the selected instances out of adoption (A1–A3 with no cloud
    /// call, A3 only while Terraform state still holds the resource; A4 once
    /// Terraform holds the resource again).
    #[arg(long, conflicts_with = "release", requires = "from_terraform")]
    pub rollback: bool,
    /// Hand this adopted resource back to Terraform (repeatable).
    #[arg(long = "release", value_name = "ADDRESS", requires = "from_terraform")]
    pub release: Vec<String>,
    /// Run this `tofu` or `terraform` binary for the captures instead of the
    /// managed OpenTofu (Terraform: not verified).
    #[arg(long, value_name = "PATH", requires = "from_terraform")]
    pub tool: Option<PathBuf>,
}

/// Run one adoption step for the project that owns `start`.
pub async fn run(start: &Path, args: &AdoptArgs, as_json: bool) -> anyhow::Result<()> {
    let result = adopt(start, args).await;
    eng::emit("adopt", as_json, result)
}

/// The adoption record (`.axiom/terraform/<root>/adoption.json`): holds the
/// `resource` block of every instance still in the window (`A1`–`A3`, while
/// the root declares it), so the promoted `from:` keeps resolving after the
/// team deletes the block (steps 4 and 5); drops the instances that went back
/// to Terraform. Returns the record's path when it was written.
fn update_record(p: &Project, root: &str, outcomes: &[infra_engine::adopt::terraform::TfInstanceOutcome]) -> Result<Option<PathBuf>, Fail> {
    use infra_model::state::AdoptionStep as S;
    let mut hold = Vec::new();
    let mut release = Vec::new();
    for o in outcomes.iter().filter(|o| !o.instance.resource.is_empty()) {
        match o.to {
            TfPosition::Step(S::A1 | S::A2 | S::A3) => hold.push(o.instance.address.clone()),
            TfPosition::Terraform if o.from != TfPosition::Terraform => release.push(o.instance.address.clone()),
            _ => {}
        }
    }
    if hold.is_empty() && release.is_empty() {
        return Ok(None);
    }
    let compiled = super::infra::compile_at(p.root(), None).map_err(Fail::cli)?;
    let project = acore::infrastructure::project::parse_project(&compiled.input);
    let updated = acore::infrastructure::terraform::update_adoption_record(&compiled.input, &project, root, &hold, &release)
        .map_err(|m| Fail::new("AXINFRA_CHANGE_UNSUPPORTED", format!("adoption record: {m}")))?;
    let Some((key, text)) = updated else { return Ok(None) };
    let path = p.root().join(&key);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| Fail::cli(anyhow::anyhow!("create {}: {e}", dir.display())))?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, &path)).map_err(|e| Fail::cli(anyhow::anyhow!("write {}: {e}", path.display())))?;
    Ok(Some(path))
}

fn position_word(p: TfPosition) -> String {
    p.to_string()
}

/// Dispatch to the IF16 Terraform flow or the IF8 by-name adoption.
async fn adopt(start: &Path, args: &AdoptArgs) -> Res {
    match args.from_terraform.as_deref() {
        Some(from) => adopt_terraform(start, args, from).await,
        None => {
            let a = ResourceAdoptArgs { env: args.env.as_deref(), resources: &args.resources, allow_unowned: args.allow_unowned, out: args.out.as_deref() };
            adopt_resources(start, &a).await
        }
    }
}

async fn adopt_terraform(start: &Path, args: &AdoptArgs, from: &str) -> Res {
    let p = Project::load(start)?;
    let env = p.environment(args.env.as_deref())?;
    let penv = p.plan().environment(&env).ok_or_else(|| Fail::new("AIN310", format!("environment `{env}` is not declared")))?;
    if penv.mode != Mode::Live {
        return Err(Fail::new(
            "AXINFRA_CHANGE_UNSUPPORTED",
            format!("`{env}` is emulated: adoption from Terraform is for live environments (the sandbox realises Terraform-promoted rows itself)"),
        ));
    }
    let root = p
        .driven_inputs()
        .root_named(from)
        .map(str::to_owned)
        .ok_or_else(|| {
            let names: Vec<String> = p.driven_inputs().roots.iter().map(|(r, _)| r.clone()).collect();
            Fail::new("AXINFRA_CLI", format!("the project reads no Terraform root `{}` (roots: {})", from, names.join(", ")))
        })?;
    let (op, selected) = if !args.release.is_empty() {
        (TfAdoptOp::Release, args.release.clone())
    } else if args.rollback {
        (TfAdoptOp::Rollback, args.addresses.clone())
    } else {
        (TfAdoptOp::Advance, args.addresses.clone())
    };
    // A driven root is Axiom's to apply already: refused before any
    // credential, capture or cloud read (rollback stays allowed).
    infra_terraform::adopt::refuse_driven_root(p.plan(), &root, op)?;
    // Instances: the plan's `origin: terraform` rows; a named address no row
    // maps is passed with an empty resource (`AIN486`).
    let mut instances = terraform_instances(p.plan(), &selected);
    for a in &selected {
        if !instances.iter().any(|i| &i.address == a) {
            instances.push(TfInstanceRef { resource: String::new(), address: a.clone() });
        }
    }
    if instances.is_empty() {
        return Err(Fail::new("AIN486", format!("the project promotes no resource from Terraform root `{root}`; declare one with `from: Terraform.<type>.<name>` first")));
    }
    let bound = eng::engine_target(&p, &env).await?;
    let runner = super::infra_driven::capture_runner(&p, &env, penv.mode, args.tool.as_deref(), &root)?;
    let alias = from.trim_end_matches('/').replace('/', "_");
    let review_dir = p.root().join(".axiom/terraform/adopt").join(&alias);
    let adopter = infra_terraform::Adopter { runner: &runner, root: &root, alias: &alias, review_dir, date: chrono::Utc::now().format("%Y-%m-%d").to_string() };
    let holder = format!("axiom pid {}", std::process::id());
    let req = TfAdoptRequest {
        plan: p.plan(),
        environment: &env,
        instance: None,
        op,
        instances,
        evidence: TfAdoptEvidence::default(),
        now: eng::now()?,
        holder: &holder,
        fresh_lineage: infra_model::codec::Uuid::new_v4()?,
        expires_at: None,
        jitter_seed: infra_sandbox::util::unix_now(),
    };
    let ran = adopter.run(req, bound.store.as_dyn(), &bound.target).await?;
    let record = update_record(&p, &root, &ran.report.outcomes)?;
    let outcomes: Vec<Value> = ran
        .report
        .outcomes
        .iter()
        .map(|o| {
            json!({
                "resource": o.instance.resource, "address": o.instance.address,
                "from": position_word(o.from), "to": position_word(o.to),
                "refusal": o.refusal.as_ref().map(|e| json!({"code": e.code, "message": e.message})),
                "next": o.next,
            })
        })
        .collect();
    let op_word = match op {
        TfAdoptOp::Advance => "advance",
        TfAdoptOp::Rollback => "rollback",
        TfAdoptOp::Release => "release",
    };
    let j = json!({
        "environment": env, "root": root, "operation": op_word,
        "instances": outcomes,
        "serial": ran.report.serial.0.to_string(),
        "reviewFile": ran.review_file,
        "planActions": ran.plan_actions,
        "adoptionRecord": record.as_ref().map(|r| r.display().to_string()),
    });
    let mut human = format!("Adoption from Terraform root `{root}` in `{env}` ({op_word}):\n");
    for o in &ran.report.outcomes {
        let name = if o.instance.resource.is_empty() { "(no mapping)".to_owned() } else { o.instance.resource.clone() };
        let moved = if o.from == o.to { format!("stays {}", o.from) } else { format!("{} → {}", o.from, o.to) };
        human.push_str(&format!("  {:<28} {:<36} {moved}\n", name, o.instance.address));
        if let Some(e) = &o.refusal {
            human.push_str(&format!("    {}: {}\n", e.code, e.message));
        }
        if !o.next.is_empty() {
            human.push_str(&format!("    next: {}\n", o.next));
        }
    }
    if let Some(f) = &ran.review_file {
        human.push_str(&format!("Review file: {} (apply it with your Terraform pipeline; Axiom never applies it)\n", f.display()));
    }
    if let Some(actions) = &ran.plan_actions {
        let listed: Vec<String> = actions.iter().map(|(a, v)| format!("{a} {}", v.join("+"))).collect();
        if !listed.is_empty() {
            human.push_str(&format!("Terraform plan: {}\n", listed.join(", ")));
        }
    }
    match ran.report.error() {
        Some(e) => Err(Fail::new(e.code, e.message.clone()).data(j)),
        None => Ok(Done::ok(j, human)),
    }
}

/// The arguments of the IF8 by-name form of `axiom infra adopt`.
pub(super) struct ResourceAdoptArgs<'a> {
    pub env: Option<&'a str>,
    /// `<resource>=<identifier>` pairs.
    pub resources: &'a [String],
    pub allow_unowned: bool,
    pub out: Option<&'a Path>,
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

pub(super) async fn adopt_resources(start: &Path, args: &ResourceAdoptArgs<'_>) -> Res {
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
    let inputs = p.link_inputs(&env, None).await?;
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
        let f = adopt_resources(dir.path(), &ResourceAdoptArgs { env: Some("staging"), resources: &pairs, allow_unowned: false, out: None }).await.err().expect("unknown");
        assert_eq!(f.code, "AIN310", "{}", f.message);
        assert!(fake.seen().is_empty());
        let pairs = vec!["bucket.files=legacy-files".to_owned()];
        let out = dir.path().join("adopt.json");
        let f = adopt_resources(dir.path(), &ResourceAdoptArgs { env: Some("staging"), resources: &pairs, allow_unowned: true, out: Some(&out) }).await.err().expect("absent");
        assert_eq!(f.code, infra_engine::codes::ADOPT_ABSENT, "{}: {}", f.code, f.message);
        assert!(fake.seen().iter().any(|s| s.path.contains("legacy-files")), "{:?}", fake.seen());
        assert!(!out.exists(), "nothing written");
    }
}

#[cfg(test)]
mod tf_tests {
    use super::*;

    fn project(dir: &Path, source: &str) {
        std::fs::write(dir.join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
        std::fs::write(dir.join("main.acore"), source).unwrap();
    }

    /// Adoption runs only in live environments, and only from a root the
    /// project reads; both refusals come before any capture or cloud read.
    #[tokio::test]
    async fn refusals_before_any_capture() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("tf")).unwrap();
        std::fs::write(dir.path().join("tf/main.tf"), "resource \"aws_s3_bucket\" \"a\" {\n  bucket = \"a\"\n}\n").unwrap();
        project(
            dir.path(),
            "amends \"axiom-terraform:tf\"\nproject(id: \"fixture.adopt\", version: \"0.1.0\")\nprovider cloud(kind: ProviderKind.aws, default: true)\n\
             terraform(evidence: TerraformEvidence.source)\nbucket a(from: Terraform.aws_s3_bucket.a)\nenvironment dev(mode: EnvironmentMode.emulated)\n",
        );
        let args = |from: &str| AdoptArgs { from_terraform: Some(from.into()), resources: vec![], allow_unowned: false, out: None, addresses: vec![], env: Some("dev".into()), rollback: false, release: vec![], tool: None };
        let f = adopt(dir.path(), &args("tf")).await.err().expect("emulated is refused");
        assert_eq!(f.code, "AXINFRA_CHANGE_UNSUPPORTED", "{}", f.message);
        assert!(!dir.path().join(".axiom/terraform/adopt").exists());
    }

    /// A `driven` root is refused for advance and release with
    /// `AXINFRA_ADOPT_DRIVEN_ROOT`, before any target, capture or cloud read.
    #[tokio::test]
    async fn driven_root_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("tf")).unwrap();
        std::fs::write(
            dir.path().join("tf/main.tf"),
            "terraform {\n  required_version = \">= 1.6.0\"\n  required_providers {\n    aws = {\n      source  = \"hashicorp/aws\"\n      version = \"6.75.0\"\n    }\n  }\n  backend \"pg\" {}\n}\n\n\
             provider \"aws\" {\n  region = \"eu-west-2\"\n}\n\nresource \"aws_s3_bucket\" \"a\" {\n  bucket = \"a\"\n}\n",
        )
        .unwrap();
        let lock = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../axiom-infra/crates/infra-terraform/tests/fixtures/floci-aws/.terraform.lock.hcl");
        std::fs::copy(lock, dir.path().join("tf/.terraform.lock.hcl")).unwrap();
        project(
            dir.path(),
            "amends \"axiom-terraform:tf\"\nproject(id: \"fixture.adopt\", version: \"0.1.0\")\nprovider cloud(kind: ProviderKind.aws, default: true)\n\
             parameter account(type: String)\nterraform(evidence: TerraformEvidence.source, ownership: TerraformOwnership.driven)\nbucket a(from: Terraform.aws_s3_bucket.a)\n\
             environment staging(mode: EnvironmentMode.live) {\n  parameter account(value: \"000000000000\")\n  provider cloud(region: \"eu-west-2\", account: Parameters.account)\n}\n",
        );
        let args = |rollback: bool, release: Vec<String>| AdoptArgs {
            from_terraform: Some("tf".into()),
            resources: vec![],
            allow_unowned: false,
            out: None,
            addresses: vec![],
            env: Some("staging".into()),
            rollback,
            release,
            tool: None,
        };
        for a in [args(false, vec![]), args(false, vec!["aws_s3_bucket.a".into()])] {
            let f = adopt(dir.path(), &a).await.err().expect("driven root is refused");
            assert_eq!(f.code, "AXINFRA_ADOPT_DRIVEN_ROOT", "{}", f.message);
            assert!(f.message.contains("ownership: driven") && f.message.contains("ownership: reference"), "{}", f.message);
        }
        assert!(!dir.path().join(".axiom/terraform/adopt").exists());
    }

    /// IF16 C16-4 / C16-5 regression: `adopt --from-terraform` on a live
    /// environment binds through `engine_target` (not emulated-only `target`,
    /// which returned `AIN231`), so an unmapped `--address` reaches `AIN486`.
    #[tokio::test]
    async fn from_terraform_live_unknown_address_returns_ain486_not_ain231() {
        use super::super::infra_state::fake::{self, Fake, ACCOUNT, BUCKET, CALLER};
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("tf")).unwrap();
        std::fs::write(
            dir.path().join("tf/main.tf"),
            "terraform {\n  required_version = \">= 1.6.0\"\n  required_providers {\n    aws = {\n      source  = \"hashicorp/aws\"\n      version = \"6.75.0\"\n    }\n  }\n  backend \"local\" {}\n}\n\n\
             provider \"aws\" {\n  region = \"eu-west-2\"\n}\n\nresource \"aws_s3_bucket\" \"a\" {\n  bucket = \"a\"\n}\n",
        )
        .unwrap();
        let lock = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../axiom-infra/crates/infra-terraform/tests/fixtures/floci-aws/.terraform.lock.hcl");
        std::fs::copy(lock, dir.path().join("tf/.terraform.lock.hcl")).unwrap();
        std::fs::write(
            dir.path().join("AxiomDeps.toml"),
            format!(
                "type = \"infrastructure\"\ntargets = [\"server\"]\n\n[state]\ndefault = \"bucket\"\n\n[state.staging]\nstore = \"bucket\"\nprovider = \"cloud\"\nbucket = \"{BUCKET}\"\nkey = \"arn:aws:kms:eu-west-2:{ACCOUNT}:key/k\"\n"
            ),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("main.acore"),
            format!(
                "amends \"axiom-terraform:tf\"\nproject(id: \"fixture.adopt\", version: \"0.1.0\")\nprovider cloud(kind: ProviderKind.aws, default: true)\n\
                 parameter account(type: String)\nterraform(evidence: TerraformEvidence.source)\nbucket a(from: Terraform.aws_s3_bucket.a)\n\
                 environment staging(mode: EnvironmentMode.live) {{\n  parameter account(value: \"{ACCOUNT}\")\n  provider cloud(region: \"eu-west-2\", account: Parameters.account)\n}}\n"
            ),
        )
        .unwrap();
        let fake = Fake::start(ACCOUNT, CALLER, BUCKET);
        fake::use_fake(&fake, home.path());
        let fake_tofu = dir.path().join("tofu");
        std::fs::write(&fake_tofu, "").unwrap();
        let args = AdoptArgs {
            from_terraform: Some("tf".into()),
            resources: vec![],
            allow_unowned: false,
            out: None,
            addresses: vec!["aws_s3_bucket.nothing".into()],
            env: Some("staging".into()),
            rollback: false,
            release: vec![],
            tool: Some(fake_tofu),
        };
        let f = adopt(dir.path(), &args).await.err().expect("unknown address refused");
        assert_eq!(f.code, "AIN486", "{}", f.message);
    }
}
