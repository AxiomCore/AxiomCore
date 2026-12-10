//! `axiom infra adopt --from-terraform <alias>`: move Terraform-owned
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
use infra_model::Mode;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Move Terraform-owned resources under Axiom, one step per run.
#[derive(Debug, Args)]
pub struct AdoptArgs {
    /// The Terraform root (its alias, its directory as written, or its path).
    #[arg(long = "from-terraform", value_name = "ALIAS")]
    pub from_terraform: String,
    /// Only this Terraform address (repeatable). Default: every resource the
    /// project promotes from the root.
    #[arg(long = "address", value_name = "ADDRESS")]
    pub addresses: Vec<String>,
    /// Environment (a live environment).
    #[arg(long = "env", value_name = "NAME")]
    pub env: Option<String>,
    /// Back the selected instances out of adoption (A1–A3 with no cloud
    /// call, A3 only while Terraform state still holds the resource; A4 once
    /// Terraform holds the resource again).
    #[arg(long, conflicts_with = "release")]
    pub rollback: bool,
    /// Hand this adopted resource back to Terraform (repeatable).
    #[arg(long = "release", value_name = "ADDRESS")]
    pub release: Vec<String>,
    /// Run this `tofu` or `terraform` binary for the captures instead of the
    /// managed OpenTofu (Terraform: not verified).
    #[arg(long, value_name = "PATH")]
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

async fn adopt(start: &Path, args: &AdoptArgs) -> Res {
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
        .root_named(&args.from_terraform)
        .map(str::to_owned)
        .ok_or_else(|| {
            let names: Vec<String> = p.driven_inputs().roots.iter().map(|(r, _)| r.clone()).collect();
            Fail::new("AXINFRA_CLI", format!("the project reads no Terraform root `{}` (roots: {})", args.from_terraform, names.join(", ")))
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
    let (target, _run) = eng::target(&p, &env).await?;
    let runner = super::infra_driven::capture_runner(&p, &env, penv.mode, args.tool.as_deref(), &root)?;
    let alias = args.from_terraform.trim_end_matches('/').replace('/', "_");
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
    let store = p.store()?;
    let ran = adopter.run(req, &store, &target).await?;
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

#[cfg(test)]
mod tests {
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
        let args = |from: &str| AdoptArgs { from_terraform: from.into(), addresses: vec![], env: Some("dev".into()), rollback: false, release: vec![], tool: None };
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
            from_terraform: "tf".into(),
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
}
