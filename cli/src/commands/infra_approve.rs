//! `axiom infra approve`: approve a saved change set of a protected
//! environment by its hash (IF8 DC8-13, DC8-14; part 50 §4.3).
//!
//! The approver shows the change set a person reviewed (`plan --out`), with
//! its authority section, types the environment's name, and the CLI writes
//! a signed record beside the state:
//!
//! * **bucket store:** `approvals/<changeSha256>.json`, signed with the
//!   Ed25519 key at `--key` (never stored by Axiom). The key's public half
//!   must be registered in `[approvers]`; a bucket store with no
//!   `[approvers]` table cannot approve anything (N46).
//! * **Axiom Cloud store** (R10–R12): the approval is recorded by the
//!   service under the person's own session (no key file); the service
//!   also refuses a protected commit whose change set has no live human
//!   approval (AX0 erratum 2). `--revoke` revokes the live approval (R12).
//!
//! `apply --plan` then reads the record ([`stored_approval`]) and hands it
//! to the engine, which checks the digest, the human approver, expiry,
//! revocation and, in CI, that the run is not the approver itself.
//!
//! An approval is a person's act: the command refuses to run without a
//! terminal, in CI, or with a federated credential.
use super::infra_engine::{self as eng, Bound, Done, Fail, Live, Project, Res, Store};
use infra_engine::{EnvironmentClass, HashApproval};
use infra_model::change::ChangeSet;
use infra_model::codec::{Document, Sha256Digest};
use infra_model::enums::Mode as PlanMode;
use infra_state::approvals::{self, ApprovalRecord, ApprovalStore, ApproverKey, Expected};
use serde_json::json;
use std::path::{Path, PathBuf};

/// The arguments of `axiom infra approve`.
pub struct ApproveArgs<'a> {
    pub env: Option<&'a str>,
    /// A change set file written by `plan --out` (or, with `revoke`, its digest).
    pub change: &'a str,
    pub key: Option<&'a Path>,
    pub expires_in_hours: u64,
    pub note: Option<&'a str>,
    pub revoke: bool,
}

/// Run `axiom infra approve`.
pub async fn run(start: &Path, args: &ApproveArgs<'_>, as_json: bool) -> anyhow::Result<()> {
    let result = approve(start, args, &Prompt::Terminal).await;
    eng::emit("approve", as_json, result)
}

/// How the person confirms (tests answer for them).
pub(super) enum Prompt {
    /// A person at this terminal types the environment's name.
    Terminal,
    /// Tests: as if a person typed `typed`.
    #[cfg(test)]
    Typed(String),
}

impl Prompt {
    fn check_human(&self, live: Option<&Live>) -> Result<(), Fail> {
        let federated = live.is_some_and(|l| l.federated);
        let human = match self {
            Prompt::Terminal => std::io::IsTerminal::is_terminal(&std::io::stdin()) && std::env::var_os("CI").is_none(),
            #[cfg(test)]
            Prompt::Typed(_) => true,
        };
        if !human || federated {
            return Err(Fail::new(
                "AXINFRA_CHANGE_APPROVAL_REQUIRED",
                "approving a change set is a person's act: run `axiom infra approve` at a terminal with your own credential, not in CI",
            )
            .exit(eng::exit::APPROVAL));
        }
        Ok(())
    }

    fn confirm(&self, env: &str) -> Result<bool, Fail> {
        match self {
            Prompt::Terminal => eng::confirm_typed(env),
            #[cfg(test)]
            Prompt::Typed(t) => Ok(t == env),
        }
    }
}

/// The `[approvers]` keys of the project.
pub(super) fn approver_keys(p: &Project) -> Vec<ApproverKey> {
    p.manifest()
        .approvers
        .iter()
        .map(|(name, a)| ApproverKey { name: name.clone(), public_key: a.public_key.clone(), principal: a.principal.clone() })
        .collect()
}

fn approval_store(store: &Store) -> Option<&dyn ApprovalStore> {
    match store {
        Store::S3(s) => Some(s),
        Store::Gcs(s) => Some(s),
        Store::Local(_) | Store::Cloud(_) => None,
    }
}

/// The Cloud record of `change` (R11 filtered by its hash): the live
/// approval, else the newest decided one (so a revoked or expired approval
/// is refused by name, not as missing).
fn cloud_approval(cloud: &eng::CloudStore, change: &ChangeSet) -> Result<Option<HashApproval>, Fail> {
    use axiom_cloud::infrastructure::ApprovalStatus;
    let sha = change.change_sha256()?;
    let env_ref = cloud.env_ref(&env_key(change))?;
    let list = cloud.client.list_approvals(&env_ref, Some(&sha.to_hex()), None).map_err(eng::cloud_fail)?;
    let Some(a) = list.iter().find(|a| a.live).or_else(|| list.iter().find(|a| a.status != ApprovalStatus::Pending)) else {
        return Ok(None);
    };
    let digest = Sha256Digest::parse(&a.change_sha256).ok_or_else(|| Fail::new("AXINFRA_CLI", "Axiom Cloud returned an approval with a malformed changeSha256"))?;
    let expires_at_unix = match chrono::DateTime::parse_from_rfc3339(&a.expires_at) {
        Ok(t) => u64::try_from(t.timestamp()).unwrap_or(0),
        Err(_) if a.expired => 0,
        Err(_) => return Err(Fail::new("AXINFRA_CLI", "Axiom Cloud returned an approval with a malformed expiresAt")),
    };
    Ok(Some(HashApproval {
        change_sha256: digest,
        // The service records only a person's id as the approver (R10).
        approver: a.approved_by.clone().unwrap_or_default(),
        approver_is_human: a.approved_by.is_some(),
        expires_at_unix: if a.expired { expires_at_unix.min(infra_sandbox::util::unix_now().saturating_sub(1)) } else { expires_at_unix },
        revoked: a.revoked || a.status == ApprovalStatus::Revoked,
    }))
}

/// DC8-13: the hash approval of `change` in the store of `env`, checked
/// against `[approvers]`; `None` when there is none. A file that is there
/// but does not check out refuses the apply (exit 4): it is never ignored.
pub(super) fn stored_approval(p: &Project, env: &str, store: &Store, change: &ChangeSet) -> Result<Option<HashApproval>, Fail> {
    if let Store::Cloud(cloud) = store {
        return cloud_approval(cloud, change);
    }
    let Some(approvals_store) = approval_store(store) else { return Ok(None) };
    let sha = change.change_sha256()?;
    let Some(bytes) = approvals_store.read_approval(&sha)? else { return Ok(None) };
    let keys = approver_keys(p);
    if keys.is_empty() {
        return Err(Fail::new(
            "AXINFRA_CHANGE_APPROVAL_REQUIRED",
            format!("`{env}` keeps its state in a bucket and the project registers no [approvers], so no approval can be checked; add the approver's key to AxiomDeps.toml"),
        )
        .exit(eng::exit::APPROVAL));
    }
    let env_key = env_key(change);
    let expected = Expected { namespace: &p.plan().namespace, environment: &env_key, change_sha256: &sha };
    approvals::verify(&bytes, &expected, &keys).map(Some).map_err(|e| Fail::from(e).exit(eng::exit::APPROVAL))
}

/// The identity the engine compares with the approver (no self-approval in
/// CI): the approver's own principal when this run holds it on any
/// provider, else the store provider's (or the first) principal the guard
/// saw, else `axiom`.
pub(super) fn runner(live: Option<&Live>, approval: Option<&HashApproval>) -> String {
    let Some(live) = live else { return "axiom".into() };
    let normalise = |s: &str| super::infra_credentials::principal_of(s);
    if let Some(a) = approval {
        let approver = normalise(&a.approver);
        if live.principals.values().any(|p| normalise(p) == approver) {
            return a.approver.clone();
        }
    }
    live.principals.values().next().cloned().unwrap_or_else(|| "axiom".into())
}

fn env_key(change: &ChangeSet) -> String {
    match &change.instance {
        Some(i) => format!("{}~{i}", change.environment),
        None => change.environment.clone(),
    }
}

pub(super) async fn approve(start: &Path, args: &ApproveArgs<'_>, prompt: &Prompt) -> Res {
    let p = Project::load(start)?;
    let env = p.environment(args.env)?;
    let declared = p.declared(&env)?;
    // Refused before any credential is read.
    if declared.mode == PlanMode::Emulated {
        return Err(Fail::new("AXINFRA_CHANGE_UNSUPPORTED", format!("`{env}` is emulated; its changes are approved automatically")));
    }
    if EnvironmentClass::of(declared, None) != EnvironmentClass::Protected {
        return Err(Fail::new(
            "AXINFRA_CHANGE_UNSUPPORTED",
            format!("`{env}` is not protected; its change sets are approved at `apply` (typed confirmation, or the --allow-* switches in CI)"),
        ));
    }
    let (kind, _) = p.state_config(&env);
    let cloud = kind == axiom_lib::deps_manifest::StateStoreKind::AxiomCloud;
    if kind == axiom_lib::deps_manifest::StateStoreKind::Bucket && p.manifest().approvers.is_empty() {
        return Err(Fail::new(
            "AXINFRA_CHANGE_APPROVAL_REQUIRED",
            format!("`{env}` keeps its state in a bucket, and the project registers no [approvers]; add `[approvers.<name>] publicKey = \"ed25519:…\"` to AxiomDeps.toml first"),
        )
        .exit(eng::exit::APPROVAL));
    }
    // What is approved: a saved change set (DC8-14), or a digest to revoke.
    let (change, sha) = if args.revoke && Sha256Digest::parse(args.change).is_some() {
        (None, Sha256Digest::parse(args.change).expect("checked"))
    } else {
        let path = PathBuf::from(args.change);
        let bytes = std::fs::read(&path).map_err(|e| {
            Fail::new("AXINFRA_CLI", format!("read {}: {e} (approve the file `axiom infra plan --env {env} --out <file>` wrote)", path.display()))
        })?;
        let change = ChangeSet::from_canonical_bytes(&bytes)?;
        if change.environment != env || change.mode != PlanMode::Live {
            return Err(Fail::new(
                "AXINFRA_CHANGE_UNSUPPORTED",
                format!("{} is a change set for `{}` ({}), not for `{env}`", path.display(), change.environment, change.mode),
            ));
        }
        let sha = change.change_sha256()?;
        (Some(change), sha)
    };
    if cloud {
        return approve_cloud(&p, &env, args, prompt, change.as_ref(), &sha).await;
    }
    // The key is read and matched before any credential or network.
    let key_path = args.key.ok_or_else(|| Fail::new("AXINFRA_CLI", "--key <file> is required: the Ed25519 private key registered in [approvers]"))?;
    let key_bytes = std::fs::read(key_path).map_err(|e| Fail::new(approvals::codes::APPROVAL_KEY, format!("read {}: {}", key_path.display(), e.kind())))?;
    let key = approvals::signing_key(&key_bytes)?;
    let public = approvals::public_key_string(&key);
    let keys = approver_keys(&p);
    let approver = keys.iter().find(|k| k.public_key == public).ok_or_else(|| {
        Fail::new(
            approvals::codes::APPROVAL_INVALID,
            format!("the key at {} is not registered in [approvers] (its public key is {public})", key_path.display()),
        )
    })?;
    if !(1..=72).contains(&args.expires_in_hours) {
        return Err(Fail::new("AXINFRA_CLI", "--expires-in-hours is 1 to 72"));
    }
    let bound: Bound = eng::engine_target(&p, &env).await?;
    prompt.check_human(bound.live.as_ref())?;
    let store = approval_store(&bound.store).ok_or_else(|| Fail::new(eng::STATE_STORE_UNAVAILABLE, format!("`{env}` has no remote state store")))?;
    let mut human = String::new();
    if let Some(c) = &change {
        human = eng::change_human(c, &sha.to_hex());
        eprint!("{human}");
    }
    eprintln!(
        "{} change set {} of `{env}` as [approvers.{}], for {} hour(s).",
        if args.revoke { "Revoking the approval of" } else { "Approving" },
        sha.to_hex(),
        approver.name,
        args.expires_in_hours
    );
    if !prompt.confirm(&env)? {
        return Err(Fail::new("AXINFRA_CHANGE_APPROVAL_REQUIRED", "the environment name was not typed; nothing was approved").exit(eng::exit::APPROVAL));
    }
    let now = infra_sandbox::util::unix_now();
    let record = ApprovalRecord {
        namespace: p.plan().namespace.clone(),
        environment: change.as_ref().map(env_key).unwrap_or_else(|| env.clone()),
        change_sha256: sha.to_hex(),
        approver: approver.name.clone(),
        approved_at: now,
        expires_at: now + args.expires_in_hours * 3600,
        revoked: args.revoke,
        note: args.note.map(str::to_owned),
    };
    let bytes = approvals::sign(&record, &key)?;
    store.write_approval(&sha, &bytes)?;
    let location = store.approval_location(&sha);
    let mut j = json!({
        "environment": env,
        "changeSha256": sha.to_hex(),
        "approver": approver.name,
        "expiresAt": record.expires_at,
        "revoked": record.revoked,
        "location": location,
        "live": eng::live_json(&bound),
    });
    if let Some(c) = &change {
        j["change"] = eng::change_json(c, &sha.to_hex(), &[]);
    }
    let verb = if args.revoke { "Revoked" } else { "Approved" };
    human.push_str(&format!("{verb} {} for `{env}` ({location})\n", &sha.to_hex()[..12]));
    if !args.revoke {
        human.push_str(&format!("Apply it with `axiom infra apply --env {env} --plan {}`\n", args.change));
    }
    Ok(Done::ok(j, human))
}

/// `approve` against the Axiom Cloud store: R10 (or R12 with `--revoke`)
/// under the person's own session. The service records the person as the
/// approver and refuses CI principals; this command also refuses without a
/// terminal, in CI or with a federated credential.
async fn approve_cloud(p: &Project, env: &str, args: &ApproveArgs<'_>, prompt: &Prompt, change: Option<&ChangeSet>, sha: &Sha256Digest) -> Res {
    use axiom_cloud::infrastructure::{ApprovalStatus, ApproveRequest, IdempotencyKey};
    if args.key.is_some() {
        return Err(Fail::new("AXINFRA_CLI", format!("`{env}` keeps its state in Axiom Cloud, which records the approval under your session; --key is for bucket stores")));
    }
    if !(1..=72).contains(&args.expires_in_hours) {
        return Err(Fail::new("AXINFRA_CLI", "--expires-in-hours is 1 to 72"));
    }
    let bound: Bound = eng::engine_target(p, env).await?;
    prompt.check_human(bound.live.as_ref())?;
    let Store::Cloud(cloud) = &bound.store else {
        return Err(Fail::new(eng::STATE_STORE_UNAVAILABLE, format!("`{env}` has no Axiom Cloud store")));
    };
    let mut human = String::new();
    if let Some(c) = change {
        human = eng::change_human(c, &sha.to_hex());
        eprint!("{human}");
    }
    eprintln!(
        "{} change set {} of `{env}` in Axiom Cloud project {}, for {} hour(s).",
        if args.revoke { "Revoking the approval of" } else { "Approving" },
        sha.to_hex(),
        cloud.project,
        args.expires_in_hours
    );
    if !prompt.confirm(env)? {
        return Err(Fail::new("AXINFRA_CHANGE_APPROVAL_REQUIRED", "the environment name was not typed; nothing was approved").exit(eng::exit::APPROVAL));
    }
    let environment = change.map(env_key).unwrap_or_else(|| env.to_owned());
    let env_ref = cloud.env_ref(&environment)?;
    let approval = if args.revoke {
        let list = cloud.client.list_approvals(&env_ref, Some(&sha.to_hex()), None).map_err(eng::cloud_fail)?;
        let a = list
            .iter()
            .find(|a| a.live || a.status == ApprovalStatus::Pending)
            .ok_or_else(|| Fail::new("AXINFRA_CHANGE_UNSUPPORTED", format!("change set {} of `{env}` has no live approval to revoke", sha.to_hex())))?;
        cloud.client.revoke_approval(&env_ref, &a.id, &IdempotencyKey::generate()).map_err(eng::cloud_fail)?
    } else {
        let request = ApproveRequest { change_sha256: sha.to_hex(), note: args.note.map(str::to_owned), expires_in_hours: u32::try_from(args.expires_in_hours).ok() };
        cloud.client.approve(&env_ref, &request, &IdempotencyKey::generate()).map_err(eng::cloud_fail)?
    };
    let location = format!("axiom-cloud://{}/{environment}/approvals/{}", cloud.project, approval.id);
    let mut j = json!({
        "environment": env,
        "changeSha256": sha.to_hex(),
        "approver": approval.approved_by,
        "approvalId": approval.id,
        "expiresAt": approval.expires_at,
        "revoked": approval.revoked,
        "location": location,
        "live": eng::live_json(&bound),
    });
    if let Some(c) = change {
        j["change"] = eng::change_json(c, &sha.to_hex(), &[]);
    }
    let verb = if args.revoke { "Revoked" } else { "Approved" };
    human.push_str(&format!("{verb} {} for `{env}` ({location})\n", &sha.to_hex()[..12]));
    if !args.revoke {
        human.push_str(&format!("Apply it with `axiom infra apply --env {env} --plan {}`\n", args.change));
    }
    Ok(Done::ok(j, human))
}

/// C8-9 and the signed-approval half of C8-5, on a fake AWS (STS, S3 with
/// versioning and conditional writes, KMS) on loopback. No credential is
/// read and no real endpoint is called: the live drivers and the store are
/// bound to the fake.
#[cfg(test)]
mod tests {
    use super::super::infra_engine::{dispatch, AllowFlags, Decision, EngineCommand};
    use super::super::infra_driven::DrivenFlags;
    use super::super::infra_state::fake::{self, Fake, ACCOUNT, BUCKET, CALLER};
    use super::*;
    use infra_engine::{EnvironmentClass, RunKind};
    use infra_model::change::{ApprovalRequired, Risk, RiskClass};
    use std::collections::BTreeSet;

    const CLASSES: [RiskClass; 5] = [RiskClass::Destroy, RiskClass::Replace, RiskClass::DataLoss, RiskClass::Exposure, RiskClass::AuthorityIncrease];

    fn flags_for(classes: &[RiskClass]) -> AllowFlags {
        let mut f = AllowFlags::default();
        for c in classes {
            match c {
                RiskClass::Destroy => f.allow_destroy = true,
                RiskClass::Replace => f.allow_replace = true,
                RiskClass::DataLoss => f.allow_data_loss = true,
                RiskClass::Exposure => f.allow_exposure = true,
                RiskClass::AuthorityIncrease => f.allow_authority_increase = true,
                _ => {}
            }
        }
        f
    }

    struct World {
        dir: tempfile::TempDir,
        _home: tempfile::TempDir,
        fake: Fake,
    }

    fn world(principal: Option<&str>) -> World {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        fake::live_project(dir.path(), principal);
        let fake = Fake::start(ACCOUNT, CALLER, BUCKET);
        fake::use_fake(&fake, home.path());
        World { dir, _home: home, fake }
    }

    fn fail_done(f: Fail) -> Done {
        panic!("{}: {}", f.code, f.message)
    }

    /// `plan --out` for `env`, then the change set given one flagged risk of
    /// `class` on its create (a create rarely carries one, but the D4 table
    /// reads only the risks). Returns the file and its digest.
    async fn risky_change(w: &World, env: &str, class: RiskClass) -> (PathBuf, Sha256Digest) {
        let out = w.dir.path().join(format!("{env}-{}.json", class.as_str()));
        dispatch(w.dir.path(), EngineCommand::Plan { env: Some(env), out: Some(&out), refresh: false, driven: &DrivenFlags::default(), impact: false, impact_from: None }).await.unwrap_or_else(fail_done);
        let mut c = ChangeSet::from_canonical_bytes(&std::fs::read(&out).unwrap()).unwrap();
        let resource = c.actions[0].resource.clone();
        c.risks = vec![Risk::new(class, resource)];
        c.actions[0].risks = vec![class];
        c.approval.required = if env == "production" { ApprovalRequired::Hash } else { ApprovalRequired::Flags };
        let bytes = c.to_canonical_bytes().unwrap();
        std::fs::write(&out, &bytes).unwrap();
        (out, c.change_sha256().unwrap())
    }

    async fn apply(w: &World, env: &str, file: &Path, allow: AllowFlags) -> Res {
        dispatch(w.dir.path(), EngineCommand::Apply { env: Some(env), plan: Some(file), allow, wait: false, driven: &DrivenFlags::default() }).await
    }

    /// The decision let the apply through: it either finished or failed at
    /// a later step (here the fake has no bucket API), never with exit 4.
    fn past_approval(r: &Res) -> bool {
        match r {
            Ok(_) => true,
            Err(f) => f.exit != eng::exit::APPROVAL && f.code != "AXINFRA_CHANGE_APPROVAL_REQUIRED" && f.code != "AXINFRA_CHANGE_PROTECTED",
        }
    }

    fn refused(r: &Res) -> &Fail {
        match r {
            Ok(_) => panic!("applied"),
            Err(f) => {
                assert_eq!(f.exit, eng::exit::APPROVAL, "{}: {}", f.code, f.message);
                f
            }
        }
    }

    fn approve_args<'a>(env: &'a str, change: &'a str, key: &'a Path) -> ApproveArgs<'a> {
        ApproveArgs { env: Some(env), change, key: Some(key), expires_in_hours: 24, note: Some("reviewed"), revoke: false }
    }

    fn key_file(w: &World, seed_file: &str) -> PathBuf {
        let p = w.dir.path().join(format!("key-{}.txt", seed_file[13..17].replace('/', "_")));
        std::fs::write(&p, seed_file).unwrap();
        p
    }

    /// C8-9, staging in CI: each risk class needs its own switch; another
    /// class's switch does not count; with the right one the apply runs.
    #[tokio::test]
    async fn c8_9_staging_ci_takes_each_flag() {
        for class in [RiskClass::Destroy, RiskClass::Replace, RiskClass::DataLoss, RiskClass::Exposure] {
            // A fresh bucket per class: an approved run writes state.
            let w = world(None);
            let (file, _) = risky_change(&w, "staging", class).await;
            let f = refused(&apply(&w, "staging", &file, AllowFlags::default()).await).code.clone();
            assert_eq!(f, "AXINFRA_CHANGE_APPROVAL_REQUIRED", "{class:?} without its switch");
            let others: Vec<RiskClass> = CLASSES.iter().copied().filter(|c| *c != class).collect();
            refused(&apply(&w, "staging", &file, flags_for(&others)).await);
            let r = apply(&w, "staging", &file, flags_for(&[class])).await;
            assert!(past_approval(&r), "{class:?} with its switch: {:?}", r.as_ref().err().map(|f| (&f.code, &f.message)));
            // Only the approved run reached the store's writer lock.
            let locks = w.fake.seen().iter().filter(|s| s.method == "PUT" && s.path.ends_with("staging.lock")).count();
            assert!(locks >= 1, "{class:?}: {:?}", w.fake.seen());
        }
    }

    /// C8-9, staging at a terminal: the typed environment name approves;
    /// anything else refuses. Emulated: automatic, with no switch.
    #[tokio::test]
    async fn c8_9_typed_confirmation_and_emulated_auto() {
        let w = world(None);
        let (file, _) = risky_change(&w, "staging", RiskClass::Destroy).await;
        let change = ChangeSet::from_canonical_bytes(&std::fs::read(&file).unwrap()).unwrap();
        let none = BTreeSet::new();
        let d = Decision { change: &change, class: EnvironmentClass::Staging, run: RunKind::Interactive, allowed: &none, hash_approval: None, runner: "axiom" };
        let mut asked = 0;
        let a = eng::decide_apply(&d, &mut || {
            asked += 1;
            Ok(true)
        })
        .unwrap_or_else(|f| panic!("{}", f.message));
        assert_eq!((a.method(), asked), (infra_model::change::ApprovalMethod::Interactive, 1));
        let f = eng::decide_apply(&d, &mut || Ok(false)).unwrap_err();
        assert_eq!((f.code.as_str(), f.exit), ("AXINFRA_CHANGE_APPROVAL_REQUIRED", eng::exit::APPROVAL));
        // In CI the prompt is never shown.
        let ci = Decision { run: RunKind::Ci, ..d };
        assert!(eng::decide_apply(&ci, &mut || panic!("no prompt in CI")).is_err());
        // Emulated: automatic.
        let mut emulated = change.clone();
        emulated.mode = PlanMode::Emulated;
        let e = Decision { change: &emulated, class: EnvironmentClass::Emulated, run: RunKind::Ci, allowed: &none, hash_approval: None, runner: "axiom" };
        assert_eq!(eng::decide_apply(&e, &mut || panic!("no prompt")).unwrap().method(), infra_model::change::ApprovalMethod::Auto);
    }

    /// C8-9 and C8-5, protected: the switches are ignored with a warning;
    /// only a signed approval of this exact change set counts; it is
    /// refused when revoked, expired, for another change set, signed by an
    /// unregistered key, or (in CI) held by the run's own identity.
    #[tokio::test]
    async fn c8_9_protected_needs_the_signed_hash() {
        let w = world(Some("arn:aws:iam::123456789012:user/alice"));
        let (file, sha) = risky_change(&w, "production", RiskClass::Destroy).await;
        let all = flags_for(&CLASSES);
        let r = apply(&w, "production", &file, all).await;
        let f = refused(&r);
        assert_eq!(f.code, "AXINFRA_CHANGE_APPROVAL_REQUIRED", "{}", f.message);
        assert!(f.message.contains("no approval record"), "{}", f.message);
        assert_eq!(f.data["ignoredFlags"].as_array().map(Vec::len), Some(5), "{}", f.data);
        // Nothing was locked or written before the refusal.
        assert!(!w.fake.seen().iter().any(|s| s.method == "PUT"), "{:?}", w.fake.seen());

        // alice approves (typed confirmation), then CI applies.
        let key = key_file(&w, &fake::alice_seed());
        let file_s = file.display().to_string();
        let done = approve(w.dir.path(), &approve_args("production", &file_s, &key), &Prompt::Typed("production".into())).await.unwrap_or_else(fail_done);
        let object = format!("shop/fixture.live/approvals/{}.json", sha.to_hex());
        assert_eq!(done.json["location"], format!("s3://{BUCKET}/{object}"), "{}", done.json);
        assert!(w.fake.keys(BUCKET).contains(&object), "{:?}", w.fake.keys(BUCKET));
        let r = apply(&w, "production", &file, all).await;
        assert!(past_approval(&r), "{:?}", r.as_ref().err().map(|f| (&f.code, &f.message)));
        if let Err(f) = &r {
            assert_eq!(f.data["hashApproval"]["approver"], "arn:aws:iam::123456789012:user/alice", "{}", f.data);
        }

        // Revoked.
        let revoke = ApproveArgs { revoke: true, ..approve_args("production", &file_s, &key) };
        approve(w.dir.path(), &revoke, &Prompt::Typed("production".into())).await.unwrap_or_else(fail_done);
        assert!(refused(&apply(&w, "production", &file, AllowFlags::default()).await).message.contains("revoked"));

        // Expired (written directly; `approve` never writes one).
        let signing = infra_state::approvals::signing_key(fake::alice_seed().as_bytes()).unwrap();
        let now = infra_sandbox::util::unix_now();
        let mut rec = ApprovalRecord {
            namespace: "fixture.live".into(),
            environment: "production".into(),
            change_sha256: sha.to_hex(),
            approver: "alice".into(),
            approved_at: now - 7200,
            expires_at: now - 3600,
            revoked: false,
            note: None,
        };
        w.fake.world.lock().unwrap().put_raw(BUCKET, &object, approvals::sign(&rec, &signing).unwrap());
        assert!(refused(&apply(&w, "production", &file, AllowFlags::default()).await).message.contains("expired"));

        // Another change set's approval at this path.
        rec.approved_at = now;
        rec.expires_at = now + 3600;
        rec.change_sha256 = Sha256Digest::of(b"another change set").to_hex();
        w.fake.world.lock().unwrap().put_raw(BUCKET, &object, approvals::sign(&rec, &signing).unwrap());
        assert!(refused(&apply(&w, "production", &file, AllowFlags::default()).await).message.contains("another change set"));

        // Signed by a key nobody registered.
        rec.change_sha256 = sha.to_hex();
        let stranger = infra_state::approvals::signing_key(fake::seed_file(9).as_bytes()).unwrap();
        w.fake.world.lock().unwrap().put_raw(BUCKET, &object, approvals::sign(&rec, &stranger).unwrap());
        let r = apply(&w, "production", &file, AllowFlags::default()).await;
        assert_eq!(refused(&r).code, approvals::codes::APPROVAL_INVALID);
    }

    /// No self-approval in CI: the run's identity (the fake STS caller) is
    /// alice's registered principal.
    #[tokio::test]
    async fn c8_5_self_approval_in_ci_is_refused() {
        let w = world(Some(CALLER));
        let (file, _) = risky_change(&w, "production", RiskClass::Exposure).await;
        let key = key_file(&w, &fake::alice_seed());
        let file_s = file.display().to_string();
        approve(w.dir.path(), &approve_args("production", &file_s, &key), &Prompt::Typed("production".into())).await.unwrap_or_else(fail_done);
        let r = apply(&w, "production", &file, AllowFlags::default()).await;
        assert!(refused(&r).message.contains("self-approval"), "{}", refused(&r).message);
    }

    /// `approve` refusals: not protected, a key not in [approvers] (before
    /// any network), the name not typed (nothing written).
    #[tokio::test]
    async fn approve_refusals_write_nothing() {
        let w = world(None);
        let (file, _) = risky_change(&w, "production", RiskClass::Destroy).await;
        let before = w.fake.seen().len();
        let file_s = file.display().to_string();
        let key = key_file(&w, &fake::alice_seed());
        let f = approve(w.dir.path(), &approve_args("staging", &file_s, &key), &Prompt::Typed("staging".into())).await.err().expect("not protected");
        assert_eq!(f.code, "AXINFRA_CHANGE_UNSUPPORTED", "{}", f.message);
        let stranger = key_file(&w, &fake::seed_file(9));
        let f = approve(w.dir.path(), &approve_args("production", &file_s, &stranger), &Prompt::Typed("production".into())).await.err().expect("unregistered");
        assert_eq!(f.code, approvals::codes::APPROVAL_INVALID, "{}", f.message);
        assert!(!f.message.contains("ed25519-seed"), "the key file is never echoed: {}", f.message);
        assert_eq!(w.fake.seen().len(), before, "refused before any request");
        let f = approve(w.dir.path(), &approve_args("production", &file_s, &key), &Prompt::Typed("prod".into())).await.err().expect("name not typed");
        assert_eq!(f.exit, eng::exit::APPROVAL);
        assert!(!w.fake.keys(BUCKET).iter().any(|k| k.contains("/approvals/")), "{:?}", w.fake.keys(BUCKET));
    }

    /// The local Axiom backend the Cloud-store tests use (the same variables
    /// as infra-state's `cloud_store` suite): origin, project slug, an
    /// owner's and a second member's session. Unset: the test skips.
    struct CloudCfg {
        url: String,
        project: String,
        owner: String,
        member: String,
    }

    fn cloud_cfg(test: &str) -> Option<CloudCfg> {
        let get = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        match (get("INFRA_STATE_CLOUD_URL"), get("INFRA_STATE_CLOUD_PROJECT"), get("INFRA_STATE_CLOUD_TOKEN"), get("INFRA_STATE_CLOUD_TOKEN_2")) {
            (Some(url), Some(project), Some(owner), Some(member)) => Some(CloudCfg { url, project, owner, member }),
            _ => {
                eprintln!("SKIP {test}: INFRA_STATE_CLOUD_URL/_PROJECT/_TOKEN/_TOKEN_2 not set (no local Axiom backend)");
                None
            }
        }
    }

    /// Live commands on this thread: the fake AWS for the guard and drivers,
    /// the local Axiom backend for state and approvals, as `session`.
    fn use_cloud(fake: &Fake, home: &Path, c: &CloudCfg, session: &str) {
        let h = home.display().to_string();
        let env = super::super::infra_credentials::LiveEnv::from_pairs([
            ("HOME".to_owned(), h.clone()),
            ("AWS_CONFIG_FILE".to_owned(), format!("{h}/none")),
            ("AWS_SHARED_CREDENTIALS_FILE".to_owned(), format!("{h}/none")),
            ("AWS_EC2_METADATA_DISABLED".to_owned(), "true".to_owned()),
            ("AWS_ACCESS_KEY_ID".to_owned(), "AKIAIOSFODNN7EXAMPLE".to_owned()),
            ("AWS_SECRET_ACCESS_KEY".to_owned(), "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_owned()),
            ("AXIOM_CLOUD_URL".to_owned(), c.url.clone()),
            (eng::CLOUD_PROJECT_VAR.to_owned(), c.project.clone()),
            ("AXIOM_TEST_CLOUD_SESSION".to_owned(), session.to_owned()),
        ]);
        eng::test_live(env, super::super::infra_credentials::GuardEndpoints::fake(&fake.url), Some(fake.url.clone()));
    }

    /// INT8 wiring of the Axiom Cloud store (DC8-6 default, DC8-11, DC8-13
    /// Cloud half of C8-5, C8-2 lock refusal) against a local backend: a
    /// live environment with no `[state]` row keeps its state in Cloud; a
    /// lock held by another member refuses the apply with
    /// `AXINFRA_STATE_LOCKED`; a protected change set is refused without an
    /// approval, approved by a person over R10 (no key file), applied by a
    /// different member in CI, and refused again once revoked (R12).
    #[tokio::test]
    async fn cloud_store_state_lock_and_approvals() {
        use axiom_cloud::infrastructure::{BlockingInfraClient, Credential, EnvironmentRef, IdempotencyKey, LockRequest, SessionToken};
        let Some(c) = cloud_cfg("cloud_store_state_lock_and_approvals") else { return };
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
        std::fs::write(dir.path().join("main.acore"), fake::SOURCE).unwrap();
        let fake = Fake::start(ACCOUNT, CALLER, BUCKET);
        use_cloud(&fake, home.path(), &c, &c.owner);
        let w = World { dir, _home: home, fake };

        // Staging: the store is Cloud; a lock another member holds refuses the apply.
        let out = w.dir.path().join("staging.json");
        dispatch(w.dir.path(), EngineCommand::Plan { env: Some("staging"), out: Some(&out), refresh: false, driven: &DrivenFlags::default(), impact: false, impact_from: None }).await.unwrap_or_else(fail_done);
        let member = BlockingInfraClient::new(&c.url, Credential::Session(SessionToken::new(c.member.as_str()).unwrap())).unwrap();
        let staging = EnvironmentRef::new(&c.project, "staging").unwrap();
        let grant = member.lock(&staging, &LockRequest::new("int8-holder", "apply"), &IdempotencyKey::generate()).unwrap();
        let r = apply(&w, "staging", &out, AllowFlags::default()).await;
        let f = r.err().expect("locked");
        assert_eq!(f.code, "AXINFRA_STATE_LOCKED", "{}", f.message);
        assert!(f.message.contains("int8-holder"), "names the holder: {}", f.message);
        member.release(&staging, &grant.lock_id, &grant.token).unwrap();
        // Released: the apply takes the lock and commits to Cloud (the fake
        // has no bucket API, so the create itself fails after the commit).
        let r = apply(&w, "staging", &out, AllowFlags::default()).await;
        assert!(past_approval(&r), "{:?}", r.as_ref().err().map(|f| (&f.code, &f.message)));
        let st = member.get_state(&staging).unwrap().expect("state committed to Cloud");
        assert!(st.serial >= 1, "serial {}", st.serial);
        assert!(member.inspect_lock(&staging).unwrap().is_none(), "the lock is released");

        // Production (protected): refused without an approval, nothing locked.
        let (file, sha) = risky_change(&w, "production", RiskClass::Destroy).await;
        let r = apply(&w, "production", &file, AllowFlags::default()).await;
        assert_eq!(refused(&r).code, "AXINFRA_CHANGE_APPROVAL_REQUIRED", "{}", refused(&r).message);
        // The owner approves over R10 (no key file).
        let file_s = file.display().to_string();
        let args = ApproveArgs { env: Some("production"), change: &file_s, key: None, expires_in_hours: 2, note: Some("int8"), revoke: false };
        let done = approve(w.dir.path(), &args, &Prompt::Typed("production".into())).await.unwrap_or_else(fail_done);
        assert!(done.json["location"].as_str().unwrap_or_default().starts_with(&format!("axiom-cloud://{}/production/approvals/", c.project)), "{}", done.json);
        assert_eq!(done.json["changeSha256"], sha.to_hex());
        // A key file is a bucket-store thing.
        let key = key_file(&w, &fake::alice_seed());
        let f = approve(w.dir.path(), &ApproveArgs { key: Some(&key), ..args }, &Prompt::Typed("production".into())).await.err().expect("no --key for Cloud");
        assert_eq!(f.code, "AXINFRA_CLI", "{}", f.message);
        // Another member applies it in CI (the server refuses a commit by the approver).
        use_cloud(&w.fake, w._home.path(), &c, &c.member);
        let r = apply(&w, "production", &file, AllowFlags::default()).await;
        assert!(past_approval(&r), "{:?}", r.as_ref().err().map(|f| (&f.code, &f.message)));
        if let Err(f) = &r {
            assert!(f.data["hashApproval"]["approver"].as_str().is_some_and(|a| !a.is_empty()), "{}", f.data);
        }
        // Revoked (R12, by the owner): refused again.
        use_cloud(&w.fake, w._home.path(), &c, &c.owner);
        let revoke = ApproveArgs { revoke: true, key: None, ..args };
        approve(w.dir.path(), &revoke, &Prompt::Typed("production".into())).await.unwrap_or_else(fail_done);
        let r = apply(&w, "production", &file, AllowFlags::default()).await;
        assert!(refused(&r).message.contains("revoked"), "{}", refused(&r).message);
    }

    /// The runner is the approver when the run holds the approver's own
    /// principal (any provider, assumed roles normalised).
    #[test]
    fn runner_matches_the_approver_principal() {
        let mut live = Live::default();
        live.principals.insert("provider.cloud".into(), "arn:aws:iam::1:role/deployer".into());
        let a = HashApproval {
            change_sha256: Sha256Digest::of(b"x"),
            approver: "arn:aws:sts::1:assumed-role/deployer/s".into(),
            approver_is_human: true,
            expires_at_unix: 0,
            revoked: false,
        };
        assert_eq!(runner(Some(&live), Some(&a)), a.approver);
        let other = HashApproval { approver: "arn:aws:iam::1:user/alice".into(), ..a };
        assert_eq!(runner(Some(&live), Some(&other)), "arn:aws:iam::1:role/deployer");
        assert_eq!(runner(None, Some(&other)), "axiom");
    }
}
