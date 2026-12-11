//! `axiom infra ci run | comment | render`: infrastructure review in CI
//! (IF14 DC14-14 to DC14-17, DC14-19).
//!
//! The CI logic lives here; the GitHub action only installs a pinned CLI
//! and runs `ci run` then `ci comment`.
//!
//! * `run` reads a GitHub event (`--event`, else `GITHUB_EVENT_PATH`; the
//!   name from `--event-name`, else `GITHUB_EVENT_NAME`), decides the
//!   lifecycle step ([`decide`]), runs it through the normal engine path
//!   with `RunKind::Ci`, and writes the pull-request comment's Markdown and a
//!   JSON summary:
//!   - `pull_request` opened, reopened or synchronize: plan the instance
//!     `pr-<n>` of the `--env` template into a saved change set, then apply
//!     exactly that change set. The comment is rendered from the saved
//!     change set, whose digest it shows;
//!   - `pull_request` closed: destroy `pr-<n>` (with the list pass); the
//!     comment says "0 resources left (checked by list)" or names what is
//!     left. A held state lock is waited for up to the stale time, never
//!     broken;
//!   - a pull request from a fork: plan only, and the OIDC request
//!     variables are withheld, so no cloud identity is requested;
//!   - `pull_request_target`: refused;
//!   - `schedule`: `instance sweep`; `workflow_dispatch` and `push` to the
//!     default branch (`--push-env`): plan only;
//!   - a template using Cloudflare: plan only (Cloudflare changes are never
//!     applied from CI), and the comment says so.
//!
//!   `GITHUB_TOKEN` is always withheld from the engine: it is only for the
//!   comment.
//! * `comment` posts or updates the one comment carrying the body's marker
//!   `<!-- axiom-infra:<project>:<template> -->` through the GitHub REST API
//!   (`GITHUB_API_URL`, `GITHUB_TOKEN`).
//! * `render` renders a saved change set (and its `cost.json`) as the
//!   comment; `--check <comment>` verifies a comment against the change set
//!   (digest and authority rows).
//!
//! The comment is at most [`COMMENT_LIMIT`] characters: cost lines are cut
//! first, then the resource table, then reachability, risks and authority,
//! each with a count of what was omitted. It never contains a credential,
//! an ARN, a full account id or a state URL ([`sanitize`]).
use super::infra_engine::{self as eng, AllowFlags, Done, EngineCommand, EngineOpts, Fail, Res};
use super::infra_instance::InstanceAction;
use clap::Subcommand;
use infra_model::cost::{Basis, CostReport, LineStatus};
use infra_model::{ChangeSet, Document};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Largest comment this command writes (GitHub's limit is 65,536).
pub const COMMENT_LIMIT: usize = 60_000;
/// GitHub's own limit on a comment body.
pub const GITHUB_COMMENT_LIMIT: usize = 65_536;
/// An event CI never acts on (`pull_request_target`).
pub const EVENT_REFUSED: &str = "AXINFRA_CI_EVENT_REFUSED";
/// An unreadable or incomplete event.
pub const EVENT_INVALID: &str = "AXINFRA_CI_EVENT_INVALID";
/// A GitHub API call failed.
pub const GITHUB_FAILED: &str = "AXINFRA_CI_GITHUB";
/// A comment that does not match its change set.
pub const COMMENT_MISMATCH: &str = "AXINFRA_CI_COMMENT_MISMATCH";
/// The comment token; only `ci comment` reads it.
pub const TOKEN_VAR: &str = "GITHUB_TOKEN";
/// The `gh` CLI's token variable: also a GitHub credential, so it is
/// withheld from the engine as well (VERIFY14).
pub const GH_TOKEN_VAR: &str = "GH_TOKEN";
/// GitHub credentials `ci run` withholds from the engine (DC14-17).
pub const ENGINE_HIDDEN: &[&str] = &[TOKEN_VAR, GH_TOKEN_VAR];
/// GitHub Actions' OIDC request variables.
pub const OIDC_VARS: [&str; 2] = ["ACTIONS_ID_TOKEN_REQUEST_URL", "ACTIONS_ID_TOKEN_REQUEST_TOKEN"];
/// A file to which `ci run` writes the names (never values) of the
/// variables the engine can see (the C14-14 probe).
const PROBE_VAR: &str = "AXIOM_INFRA_CI_PROBE_ENV";
/// How long a destroy waits for a held state lock, in seconds (DC14-19:
/// the remote-lock stale time, 10 min).
const LOCK_WAIT_VAR: &str = "AXIOM_INFRA_CI_LOCK_WAIT_SECS";
const LOCK_WAIT_DEFAULT_SECS: u64 = 600;
/// Retries of a GitHub call on 5xx or a rate limit.
const GITHUB_RETRIES: u32 = 3;
const GITHUB_PAGE: usize = 100;

#[derive(Debug, Subcommand)]
pub enum CiAction {
    /// Run the infrastructure step a GitHub event calls for, and write the pull-request comment.
    ///
    /// Pull request opened or pushed: apply the instance `pr-<number>` of the
    /// template. Closed: destroy it and check nothing is left. Fork pull
    /// requests are planned only and get no cloud identity;
    /// `pull_request_target` is refused; `schedule` sweeps expired instances.
    Run {
        /// The event payload (default: $GITHUB_EVENT_PATH).
        #[arg(long, value_name = "FILE")]
        event: Option<PathBuf>,
        /// The event name (default: $GITHUB_EVENT_NAME).
        #[arg(long, value_name = "NAME")]
        event_name: Option<String>,
        /// The instance template pull requests deploy to.
        #[arg(long = "env", value_name = "TEMPLATE")]
        env: Option<String>,
        /// The instance a manual run plans (workflow_dispatch).
        #[arg(long, value_name = "NAME")]
        instance: Option<String>,
        /// The environment a push to the default branch plans (plan only).
        #[arg(long, value_name = "NAME")]
        push_env: Option<String>,
        /// Write the comment's Markdown here (default: <work dir>/comment.md).
        #[arg(long, value_name = "FILE")]
        comment_out: Option<PathBuf>,
        /// Folder for the change set, cost.json and summary.json (default:
        /// .axiom/infrastructure/ci/<environment key> in the project).
        #[arg(long, value_name = "DIR")]
        work_dir: Option<PathBuf>,
        /// Print the step this event calls for and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Post or update the pull request's one infrastructure comment.
    ///
    /// The comment is found by the marker on the body's first line. Uses
    /// GITHUB_API_URL (default https://api.github.com) and GITHUB_TOKEN. A
    /// body file that does not exist (no step ran) posts nothing.
    Comment {
        /// `owner/repo`.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: String,
        /// Pull request number.
        #[arg(long, value_name = "NUMBER")]
        pr: u64,
        /// The Markdown `ci run` wrote.
        #[arg(long, value_name = "FILE")]
        body: PathBuf,
    },
    /// Render a saved change set (and the cost.json beside it) as the pull-request comment.
    Render {
        /// A change set written by `plan --out`.
        #[arg(long, value_name = "FILE")]
        change: PathBuf,
        /// Its cost report (default: cost.json beside the change set, when present).
        #[arg(long, value_name = "FILE")]
        cost: Option<PathBuf>,
        /// Write the Markdown here instead of stdout.
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
        /// Check this comment against the change set instead: the digest in
        /// its header and its authority rows. Exits 1 on a mismatch.
        #[arg(long, value_name = "COMMENT")]
        check: Option<PathBuf>,
    },
}

impl CiAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Run { .. } => "ci run",
            Self::Comment { .. } => "ci comment",
            Self::Render { .. } => "ci render",
        }
    }
}

pub async fn run(start: &Path, action: &CiAction, as_json: bool) -> anyhow::Result<()> {
    let result = match action {
        CiAction::Run { event, event_name, env, instance, push_env, comment_out, work_dir, dry_run } => {
            let vars = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
            let args = RunArgs {
                event: event.clone().or_else(|| vars("GITHUB_EVENT_PATH").map(PathBuf::from)),
                event_name: event_name.clone().or_else(|| vars("GITHUB_EVENT_NAME")),
                template: env.clone(),
                instance: instance.clone(),
                push_env: push_env.clone(),
                comment_out: comment_out.clone(),
                work_dir: work_dir.clone(),
                dry_run: *dry_run,
                lock_wait: Duration::from_secs(vars(LOCK_WAIT_VAR).and_then(|v| v.parse().ok()).unwrap_or(LOCK_WAIT_DEFAULT_SECS)),
                probe: vars(PROBE_VAR).map(PathBuf::from),
            };
            ci_run(start, &args).await
        }
        CiAction::Comment { repo, pr, body } => {
            let base = std::env::var("GITHUB_API_URL").ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| "https://api.github.com".to_owned());
            let token = zeroize::Zeroizing::new(std::env::var(TOKEN_VAR).unwrap_or_default());
            ci_comment(&base, &token, repo, *pr, body).await
        }
        CiAction::Render { change, cost, out, check } => ci_render(change, cost.as_deref(), out.as_deref(), check.as_deref()),
    };
    eng::emit(action.name(), as_json, result)
}

// ---------------------------------------------------------------------------
// Events and the lifecycle decision

/// The parts of a GitHub event the lifecycle needs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Event {
    pub name: String,
    pub action: Option<String>,
    pub number: Option<u64>,
    /// Head repository differs from the base repository (or is gone).
    pub fork: bool,
    pub merged: bool,
    pub repository: Option<String>,
    pub default_branch: Option<String>,
    pub git_ref: Option<String>,
    /// `inputs.instance` of a workflow_dispatch event.
    pub input_instance: Option<String>,
}

impl Event {
    /// Whether the run may use the job's cloud identity (OIDC): never for a
    /// fork pull request or `pull_request_target` (C8-18).
    pub fn trusted(&self) -> bool {
        !self.fork && self.name != "pull_request_target"
    }
}

/// Read the parts of `payload` that event `name` carries.
pub fn parse_event(name: &str, payload: &Value) -> Result<Event, Fail> {
    let bad = |m: String| Fail::new(EVENT_INVALID, m);
    if !payload.is_object() {
        return Err(bad("the event payload is not a JSON object".into()));
    }
    let s = |v: &Value| v.as_str().map(str::to_owned);
    let mut e = Event {
        name: name.to_owned(),
        action: s(&payload["action"]),
        repository: s(&payload["repository"]["full_name"]),
        default_branch: s(&payload["repository"]["default_branch"]),
        git_ref: s(&payload["ref"]),
        input_instance: s(&payload["inputs"]["instance"]),
        ..Event::default()
    };
    if name == "pull_request" || name == "pull_request_target" {
        let pr = &payload["pull_request"];
        if !pr.is_object() {
            return Err(bad(format!("a `{name}` event has no pull_request object")));
        }
        e.number = pr["number"].as_u64().or_else(|| payload["number"].as_u64());
        if e.number.is_none() {
            return Err(bad("the pull request has no number".into()));
        }
        let head = pr["head"]["repo"]["full_name"].as_str();
        let base = pr["base"]["repo"]["full_name"].as_str().or(e.repository.as_deref());
        // A deleted head repository counts as a fork: never trusted.
        e.fork = match (head, base) {
            (Some(h), Some(b)) => h != b,
            _ => true,
        };
        e.merged = pr["merged"].as_bool().unwrap_or(false);
    }
    Ok(e)
}

/// The step an event calls for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Plan the instance, then apply exactly that change set.
    Apply { instance: String },
    /// Destroy the instance and check nothing is left.
    Destroy { instance: String },
    /// Plan only (`why` is shown in the comment).
    Plan { env: String, instance: Option<String>, why: String },
    /// Destroy the template's expired instances.
    Sweep,
    /// Refused: the run fails.
    Refuse { why: String },
    /// Nothing to do.
    Skip { why: String },
}

impl Step {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Apply { .. } => "apply",
            Self::Destroy { .. } => "destroy",
            Self::Plan { .. } => "plan",
            Self::Sweep => "sweep",
            Self::Refuse { .. } => "refused",
            Self::Skip { .. } => "skip",
        }
    }
}

/// Why a fork pull request is planned only.
pub const FORK_LINE: &str = "This pull request comes from a fork: it is planned only. Nothing is applied and no cloud identity is requested.";
/// Why a Cloudflare template is planned only.
pub const CLOUDFLARE_LINE: &str = "This template uses Cloudflare, which is never applied from CI: plan only. Apply it from a terminal.";

/// DC14-15: the lifecycle step of `e` for `template` (pull requests,
/// schedule) or `push_env` (push to the default branch).
pub fn decide(e: &Event, template: Option<&str>, push_env: Option<&str>, instance: Option<&str>) -> Result<Step, Fail> {
    let need_template = || {
        template.map(str::to_owned).ok_or_else(|| Fail::new("AXINFRA_CLI", format!("a `{}` event needs --env <template>", e.name)))
    };
    Ok(match e.name.as_str() {
        "pull_request_target" => Step::Refuse {
            why: "`pull_request_target` runs with the base repository's secrets on the pull request's code; run infrastructure review on `pull_request`".into(),
        },
        "pull_request" => {
            let env = need_template()?;
            let instance = format!("pr-{}", e.number.unwrap_or_default());
            match e.action.as_deref() {
                Some("opened" | "reopened" | "synchronize") if e.fork => Step::Plan { env, instance: Some(instance), why: FORK_LINE.into() },
                Some("opened" | "reopened" | "synchronize") => Step::Apply { instance },
                Some("closed") if e.fork => Step::Skip { why: "a pull request from a fork never applied anything".into() },
                Some("closed") => Step::Destroy { instance },
                other => Step::Skip { why: format!("pull request `{}` needs no infrastructure step", other.unwrap_or("?")) },
            }
        }
        "schedule" => {
            need_template()?;
            Step::Sweep
        }
        "workflow_dispatch" => Step::Plan {
            env: need_template()?,
            instance: instance.map(str::to_owned).or_else(|| e.input_instance.clone()),
            why: "A manual run plans only.".into(),
        },
        "push" => {
            let default = e.default_branch.as_deref().map(|b| format!("refs/heads/{b}"));
            match (push_env, e.git_ref.as_deref()) {
                (Some(env), Some(r)) if default.as_deref() == Some(r) => Step::Plan {
                    env: env.to_owned(),
                    instance: None,
                    why: "A push to the default branch plans only; applying it is a reviewed step.".into(),
                },
                (None, _) => Step::Skip { why: "a push plans only with --push-env".into() },
                _ => Step::Skip { why: "a push to a branch other than the default needs no step".into() },
            }
        }
        other => Step::Skip { why: format!("event `{other}` needs no infrastructure step") },
    })
}

// ---------------------------------------------------------------------------
// ci run

/// DC14-17: a template that uses Cloudflare is planned only in CI (apply
/// becomes a plan, destroy and sweep are skipped), and the comment says so.
pub fn cloudflare_plan_only(step: Step, env: &str, notes: &mut Vec<String>) -> Step {
    let note = |notes: &mut Vec<String>| {
        if !notes.iter().any(|n| n == CLOUDFLARE_LINE) {
            notes.push(CLOUDFLARE_LINE.into());
        }
    };
    match step {
        Step::Apply { instance } => {
            note(notes);
            Step::Plan { env: env.to_owned(), instance: Some(instance), why: CLOUDFLARE_LINE.into() }
        }
        Step::Destroy { .. } | Step::Sweep => Step::Skip { why: CLOUDFLARE_LINE.into() },
        Step::Plan { env, instance, why } => {
            note(notes);
            Step::Plan { env, instance, why }
        }
        other => other,
    }
}

struct RunArgs {
    event: Option<PathBuf>,
    event_name: Option<String>,
    template: Option<String>,
    instance: Option<String>,
    push_env: Option<String>,
    comment_out: Option<PathBuf>,
    work_dir: Option<PathBuf>,
    dry_run: bool,
    lock_wait: Duration,
    probe: Option<PathBuf>,
}

fn event_json(e: &Event) -> Value {
    json!({"name": e.name, "action": e.action, "pullRequest": e.number, "fork": e.fork, "merged": e.merged})
}

fn uses_cloudflare(plan: &infra_model::plan::Plan) -> bool {
    plan.providers.iter().any(|p| p.kind == infra_model::ProviderKind::Cloudflare && plan.resources.iter().any(|r| r.provider == p.id))
}

async fn ci_run(start: &Path, a: &RunArgs) -> Res {
    // DC14-17: the comment token (and the `gh` CLI's) never reaches the engine.
    eng::hide_from_engine(ENGINE_HIDDEN);
    let path = a.event.as_deref().ok_or_else(|| Fail::new(EVENT_INVALID, "no event: pass --event or set GITHUB_EVENT_PATH"))?;
    let name = a.event_name.as_deref().ok_or_else(|| Fail::new(EVENT_INVALID, "no event name: pass --event-name or set GITHUB_EVENT_NAME"))?;
    let bytes = std::fs::read(path).map_err(|e| Fail::new(EVENT_INVALID, format!("read {}: {e}", path.display())))?;
    let payload: Value = serde_json::from_slice(&bytes).map_err(|e| Fail::new(EVENT_INVALID, format!("{}: {e}", path.display())))?;
    let event = parse_event(name, &payload)?;
    // A fork pull request (and pull_request_target) gets no cloud identity.
    if !event.trusted() {
        eng::hide_from_engine(&OIDC_VARS);
    }
    let mut step = decide(&event, a.template.as_deref(), a.push_env.as_deref(), a.instance.as_deref())?;
    let mut summary = json!({"event": event_json(&event), "runKind": "ci", "oidc": if event.trusted() { "allowed" } else { "withheld" }});
    if let Step::Refuse { why } = &step {
        summary["step"] = json!("refused");
        return Err(Fail::new(EVENT_REFUSED, why.clone()).data(summary));
    }
    if let Step::Skip { why } = &step {
        summary["step"] = json!("skip");
        summary["reason"] = json!(why);
        return Ok(Done::ok(summary, format!("Nothing to do: {why}\n")));
    }
    let p = eng::Project::load(start)?;
    let env = match &step {
        Step::Plan { env, .. } => env.clone(),
        _ => a.template.clone().unwrap_or_default(),
    };
    p.declared(&env)?;
    let mut notes: Vec<String> = Vec::new();
    if let Step::Plan { why, .. } = &step {
        notes.push(why.clone());
    }
    // DC14-17: Cloudflare is never applied from CI.
    if uses_cloudflare(p.plan()) {
        step = cloudflare_plan_only(step, &env, &mut notes);
    }
    let instance = match &step {
        Step::Apply { instance } | Step::Destroy { instance } => Some(instance.clone()),
        Step::Plan { instance, .. } => instance.clone(),
        _ => None,
    };
    let key = infra_model::identity::environment_key(&env, instance.as_deref());
    summary["step"] = json!(step.name());
    summary["environment"] = json!(env);
    summary["instance"] = json!(instance);
    summary["key"] = json!(key);
    if !notes.is_empty() {
        summary["notes"] = json!(notes);
    }
    if a.dry_run {
        summary["dryRun"] = json!(true);
        let human = format!("Event `{}` → {} `{key}` (dry run; nothing changed)\n", event.name, step.name());
        return Ok(Done::ok(summary, human));
    }
    if let Step::Skip { why } = &step {
        summary["reason"] = json!(why);
        return Ok(Done::ok(summary, format!("Nothing to do: {why}\n")));
    }
    let work = match &a.work_dir {
        Some(d) => d.clone(),
        None => p.root().join(".axiom/infrastructure/ci").join(&key),
    };
    std::fs::create_dir_all(&work).map_err(|e| Fail::new("AXINFRA_CLI", format!("create {}: {e}", work.display())))?;
    if let Some(probe) = &a.probe {
        write_probe(probe)?;
    }
    let opts = EngineOpts { instance: instance.clone(), ci: true, ..EngineOpts::default() };
    let project = p.plan().namespace.clone();
    let mut view = View { project: project.clone(), template: env.clone(), instance: instance.clone(), step: step.name().into(), notes, ..View::default() };
    let mut failure: Option<Fail> = None;
    match &step {
        Step::Apply { .. } | Step::Plan { .. } => {
            let change_path = work.join("change.json");
            match eng::dispatch_with(start, EngineCommand::Plan { env: Some(&env), out: Some(&change_path), refresh: false, driven: &Default::default(), impact: false, impact_from: None }, &opts).await {
                Ok(_) => {
                    let (change, sha) = read_change(&change_path)?;
                    view.change = Some(eng::change_json(&change, &sha, &[]));
                    view.cost = read_cost(&infra_engine::cost::path_beside(&change_path));
                    summary["changeSha256"] = json!(sha);
                    summary["changeOut"] = json!(change_path);
                    if matches!(step, Step::Apply { .. }) {
                        let applied = eng::dispatch_with(start, EngineCommand::Apply { env: Some(&env), plan: Some(&change_path), allow: AllowFlags::default(), wait: false, driven: &Default::default() }, &opts).await;
                        match applied {
                            Ok(done) => {
                                if done.json["changeSha256"].as_str() != Some(sha.as_str()) {
                                    failure = Some(Fail::new(COMMENT_MISMATCH, "the applied change set is not the planned one"));
                                }
                                summary["apply"] = apply_summary(&done.json);
                                view.result = Some(format!("Applied ({} resource change(s)).", count_changes(&done.json)));
                                if let Some(exp) = done.json["instance"]["expiresAt"].as_str() {
                                    view.footer.push(format!("Instance `{key}` expires at {exp}."));
                                }
                            }
                            Err(f) => {
                                summary["apply"] = apply_summary(&f.data);
                                failure = Some(f);
                            }
                        }
                    } else {
                        view.result = Some("Planned only; nothing was applied.".into());
                    }
                }
                Err(f) => failure = Some(f),
            }
        }
        Step::Destroy { .. } => {
            let deadline = std::time::Instant::now() + a.lock_wait;
            let mut waited = false;
            let result = loop {
                let r = eng::dispatch_with(start, EngineCommand::Destroy { env: Some(&env), allow: AllowFlags::default(), driven: &Default::default() }, &opts).await;
                match r {
                    Err(f) if f.code == infra_engine::codes::STATE_LOCKED && std::time::Instant::now() < deadline => {
                        if !waited {
                            eprintln!("The state of `{key}` is locked by another run; waiting up to {} s (the lock is never broken).", a.lock_wait.as_secs());
                            waited = true;
                        }
                        tokio::time::sleep(Duration::from_secs(5).min(a.lock_wait)).await;
                    }
                    Err(f) if f.code == infra_engine::codes::STATE_LOCKED => {
                        let message = format!(
                            "{} (waited {} s). If no other run is active, a person can break it with `axiom infra state unlock --env {env}`.",
                            f.message,
                            a.lock_wait.as_secs()
                        );
                        break Err(Fail::new(f.code, message).data(f.data));
                    }
                    other => break other,
                }
            };
            let data = match &result {
                Ok(d) => d.json.clone(),
                Err(f) => f.data.clone(),
            };
            if data.get("changeSha256").is_some() {
                view.change = Some(data.clone());
                summary["changeSha256"] = data["changeSha256"].clone();
            }
            summary["destroy"] = apply_summary(&data);
            let (line, clean) = destroy_line(&data);
            view.footer.push(line);
            summary["clean"] = json!(clean);
            match result {
                Ok(_) => view.result = Some("Destroyed.".into()),
                Err(f) => failure = Some(f),
            }
        }
        Step::Sweep => {
            match super::infra_instance::dispatch(start, &InstanceAction::Sweep { env: env.clone(), dry_run: false }).await {
                Ok(done) => {
                    let destroyed: Vec<String> = done.json["destroyed"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default();
                    view.result = Some(format!("Swept {} expired instance(s): {}.", destroyed.len(), if destroyed.is_empty() { "none".into() } else { destroyed.join(", ") }));
                    summary["sweep"] = done.json;
                }
                Err(f) => {
                    summary["sweep"] = f.data.clone();
                    failure = Some(f);
                }
            }
        }
        Step::Refuse { .. } | Step::Skip { .. } => unreachable!("handled above"),
    }
    if let Some(f) = &failure {
        view.error = Some(format!("{}: {}", f.code, f.message));
    }
    // The comment (pull requests and every other step alike) and the summary.
    let rendered = render(&view);
    let comment_path = a.comment_out.clone().unwrap_or_else(|| work.join("comment.md"));
    eng::write_private(&comment_path, rendered.body.as_bytes())?;
    summary["comment"] = json!({"path": comment_path, "chars": rendered.body.chars().count(), "omitted": rendered.omitted.json()});
    let summary_path = work.join("summary.json");
    summary["summaryOut"] = json!(summary_path);
    let ok = failure.is_none();
    summary["ok"] = json!(ok);
    eng::write_private(&summary_path, serde_json::to_string_pretty(&summary).unwrap_or_default().as_bytes())?;
    let human = format!(
        "Event `{}` → {} `{key}`: {}\nComment: {}\n",
        event.name,
        step.name(),
        view.error.clone().or(view.result.clone()).unwrap_or_default(),
        comment_path.display()
    );
    match failure {
        Some(f) => {
            eprint!("{human}");
            let exit = f.exit;
            Err(Fail::new(f.code, f.message).exit(exit).data(summary))
        }
        None => Ok(Done::ok(summary, human)),
    }
}

/// The C14-14 probe: the names of the variables a live engine command
/// would see, after the CI run withheld its own.
fn write_probe(path: &Path) -> Result<(), Fail> {
    let doc = json!({"names": eng::engine_env_names()?, "hidden": eng::hidden_from_engine()});
    std::fs::write(path, serde_json::to_vec_pretty(&doc).unwrap_or_default()).map_err(|e| Fail::new("AXINFRA_CLI", format!("write {}: {e}", path.display())))
}

fn read_change(path: &Path) -> Result<(ChangeSet, String), Fail> {
    let bytes = std::fs::read(path).map_err(|e| Fail::new("AXINFRA_CLI", format!("read {}: {e}", path.display())))?;
    let change = ChangeSet::from_canonical_bytes(&bytes)?;
    let sha = change.change_sha256()?.to_hex();
    Ok((change, sha))
}

fn read_cost(path: &Path) -> Option<CostReport> {
    let bytes = std::fs::read(path).ok()?;
    CostReport::from_canonical_bytes(&bytes).ok()
}

fn count_changes(j: &Value) -> usize {
    j["actions"].as_array().map(|a| a.iter().filter(|x| x["action"] != "noop").count()).unwrap_or(0)
}

/// What the summary keeps of an apply or destroy result.
fn apply_summary(j: &Value) -> Value {
    let mut o = serde_json::Map::new();
    for k in ["changeSha256", "complete", "serial", "runKind", "instance", "cleanup", "counts", "results"] {
        if let Some(v) = j.get(k) {
            o.insert(k.into(), v.clone());
        }
    }
    Value::Object(o)
}

/// The lifecycle footer of a destroy: "0 resources left (checked by
/// list)" or what is left.
fn destroy_line(j: &Value) -> (String, bool) {
    let c = &j["cleanup"];
    let left: Vec<String> = c["leftover"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|x| {
                    let id = x["physicalName"].as_str().or(x["identity"].as_str()).or(x["resource"].as_str()).unwrap_or("?");
                    let kind = x["kind"].as_str().unwrap_or("");
                    if kind.is_empty() { id.to_owned() } else { format!("{kind} {id}") }
                })
                .collect()
        })
        .unwrap_or_default();
    let clean = c["clean"].as_bool() == Some(true) && left.is_empty();
    if clean {
        let removed = if c["stateRemoved"].as_bool() == Some(true) { "; state removed" } else { "" };
        (format!("Destroyed; 0 resources left (checked by list){removed}."), true)
    } else if !left.is_empty() {
        (format!("Destroy left {} resource(s): {}. The instance's state is kept.", left.len(), left.join(", ")), false)
    } else {
        ("Destroy did not finish; the instance's state is kept.".into(), false)
    }
}

// ---------------------------------------------------------------------------
// Rendering (DC14-16)

/// What one comment shows.
#[derive(Clone, Debug, Default)]
pub struct View {
    pub project: String,
    pub template: String,
    pub instance: Option<String>,
    pub step: String,
    /// The change set as `change_json` renders it (the saved change set).
    pub change: Option<Value>,
    pub cost: Option<CostReport>,
    /// Plan-only reasons and other lines under the header.
    pub notes: Vec<String>,
    pub result: Option<String>,
    pub error: Option<String>,
    /// Lifecycle lines (expiry, the destroy result).
    pub footer: Vec<String>,
}

/// How many rows of each section are shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Limits {
    cost_lines: usize,
    resources: usize,
    reachability: usize,
    risks: usize,
    authority: usize,
}

const TOP_COST_LINES: usize = 10;

impl Limits {
    fn all() -> Self {
        Self { cost_lines: TOP_COST_LINES, resources: usize::MAX, reachability: usize::MAX, risks: usize::MAX, authority: usize::MAX }
    }
}

/// Rows omitted to keep the comment under the limit, by section.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Omitted {
    pub cost_lines: usize,
    pub resources: usize,
    pub reachability: usize,
    pub risks: usize,
    pub authority: usize,
}

impl Omitted {
    pub fn json(&self) -> Value {
        json!({"costLines": self.cost_lines, "resources": self.resources, "reachability": self.reachability, "risks": self.risks, "authority": self.authority})
    }
    pub fn any(&self) -> bool {
        self.cost_lines + self.resources + self.reachability + self.risks + self.authority > 0
    }
}

/// A rendered comment.
pub struct Rendered {
    pub body: String,
    pub omitted: Omitted,
}

/// The comment's first line, by which `ci comment` finds it.
pub fn marker(project: &str, template: &str) -> String {
    format!("<!-- axiom-infra:{}:{} -->", clean_marker(project), clean_marker(template))
}

fn clean_marker(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')).collect()
}

const CHANGE_MARK: &str = "<!-- axiom-infra-change:";

/// Render `v` within [`COMMENT_LIMIT`] characters, cutting rows in the
/// DC14-16 order (cost lines, resources, reachability, risks, authority).
pub fn render(v: &View) -> Rendered {
    render_within(v, COMMENT_LIMIT)
}

fn render_within(v: &View, limit: usize) -> Rendered {
    let mut l = Limits::all();
    let fits = |l: &Limits| render_with(v, l).0.chars().count() <= limit;
    if !fits(&l) {
        l.cost_lines = 0;
    }
    // Cut each section in turn to the most rows that fit (binary search).
    for which in 0..4 {
        if fits(&l) {
            break;
        }
        let total = section_len(v, which);
        let (mut lo, mut hi) = (0usize, total);
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let mut t = l;
            set_limit(&mut t, which, mid);
            if fits(&t) {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        set_limit(&mut l, which, lo);
    }
    let (mut body, omitted) = render_with(v, &l);
    if body.chars().count() > limit {
        // Only the fixed sections are left: cut at a line boundary.
        let mut cut: String = body.chars().take(limit.saturating_sub(80)).collect();
        if let Some(i) = cut.rfind('\n') {
            cut.truncate(i + 1);
        }
        cut.push_str("\n_The comment was cut at its size limit; the full change set is in the workflow artifact._\n");
        body = cut;
    }
    Rendered { body, omitted }
}

fn section_len(v: &View, which: usize) -> usize {
    let c = v.change.as_ref();
    let arr = |k: &str| c.and_then(|c| c[k].as_array()).map(Vec::len).unwrap_or(0);
    match which {
        0 => arr("actions"),
        1 => arr("reachability"),
        2 => arr("risks"),
        _ => arr("authority") + arr("providerGrants"),
    }
}

fn set_limit(l: &mut Limits, which: usize, n: usize) {
    match which {
        0 => l.resources = n,
        1 => l.reachability = n,
        2 => l.risks = n,
        _ => l.authority = n,
    }
}

/// One Markdown table cell: sanitized, no pipes or line breaks.
fn cell(s: &str) -> String {
    sanitize(s).replace('|', "\\|").replace(['\n', '\r'], " ").replace('`', "'")
}

fn code(s: &str) -> String {
    format!("`{}`", cell(s))
}

fn omitted_line(n: usize, what: &str) -> String {
    format!("\n_… {n} more {what} omitted to fit the comment; the full change set is in the workflow artifact._\n")
}

/// The authority rows of a change set, as the comment shows them.
pub fn authority_rows(change: &Value) -> Vec<String> {
    change["authority"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|r| {
                    let cg = &r["cloudGrant"];
                    let (action, on) = if cg.is_object() {
                        (code(cg["action"].as_str().unwrap_or("")), code(cg["logicalTarget"].as_str().unwrap_or("")))
                    } else {
                        ("".into(), "".into())
                    };
                    format!(
                        "| {} | {} | {} | {} | {} |",
                        code(r["workload"].as_str().unwrap_or("?")),
                        cell(r["change"].as_str().unwrap_or("?")),
                        code(r["grant"].as_str().unwrap_or("?")),
                        action,
                        on
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

fn render_with(v: &View, l: &Limits) -> (String, Omitted) {
    let mut o = Omitted::default();
    let mut s = String::new();
    s.push_str(&marker(&v.project, &v.template));
    s.push('\n');
    let sha = v.change.as_ref().and_then(|c| c["changeSha256"].as_str()).unwrap_or("");
    if !sha.is_empty() {
        s.push_str(&format!("{CHANGE_MARK}{} -->\n", clean_marker(sha)));
    }
    // 1. Header.
    let mut title = format!("### Infrastructure: {} · {}", code(&v.project), code(&v.template));
    if let Some(i) = &v.instance {
        title.push_str(&format!(" · {}", code(i)));
    }
    s.push_str(&title);
    s.push_str("\n\n");
    let mut head = vec![format!("Step: **{}**", cell(&v.step))];
    if !sha.is_empty() {
        head.push(format!("change set `{}`", &sha[..sha.len().min(12)]));
    }
    if let Some(serial) = v.change.as_ref().and_then(|c| c["stateSerial"].as_str()) {
        head.push(format!("plan base: state serial {}", cell(serial)));
    }
    s.push_str(&head.join(" · "));
    s.push_str("\n\n");
    for n in &v.notes {
        s.push_str(&format!("> {}\n", cell(n)));
    }
    if !v.notes.is_empty() {
        s.push('\n');
    }
    if let Some(e) = &v.error {
        s.push_str(&format!("**Failed:** {}\n\n", cell(e)));
    } else if let Some(r) = &v.result {
        s.push_str(&format!("{}\n\n", cell(r)));
    }
    if let Some(c) = &v.change {
        // 2. Resource changes.
        let actions: Vec<&Value> = c["actions"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
        let changing: Vec<&&Value> = actions.iter().filter(|a| a["action"] != "noop").collect();
        let unchanged = actions.len() - changing.len();
        s.push_str("#### Resource changes\n\n");
        if changing.is_empty() {
            s.push_str("No changes.");
        } else {
            s.push_str("| Action | Resource | Changed | Risks |\n| --- | --- | --- | --- |\n");
            for a in changing.iter().take(l.resources) {
                let list = |k: &str| a[k].as_array().map(|x| x.iter().filter_map(Value::as_str).map(cell).collect::<Vec<_>>().join(", ")).unwrap_or_default();
                let mut changed = list("changed");
                let because = list("replaceBecause");
                if !because.is_empty() {
                    changed = format!("{changed} (replace: {because})");
                }
                s.push_str(&format!("| {} | {} | {} | {} |\n", cell(a["action"].as_str().unwrap_or("?")), code(a["resource"].as_str().unwrap_or("?")), changed, list("risks")));
            }
            if changing.len() > l.resources {
                o.resources = changing.len() - l.resources;
                s.push_str(&omitted_line(o.resources, "resource rows"));
            }
        }
        if unchanged > 0 {
            s.push_str(&format!("\n{unchanged} resource(s) unchanged."));
        }
        s.push_str("\n\n");
        // 3. Authority, from the same change set.
        s.push_str("#### Authority\n\n");
        let rows = authority_rows(c);
        let grants: Vec<&Value> = c["providerGrants"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
        if rows.is_empty() && grants.is_empty() {
            s.push_str("No authority changes.\n\n");
        } else {
            let mut budget = l.authority;
            if !rows.is_empty() {
                s.push_str("| Workload | Change | Grant | Cloud action | On |\n| --- | --- | --- | --- | --- |\n");
                let shown = rows.len().min(budget);
                for r in rows.iter().take(shown) {
                    s.push_str(r);
                    s.push('\n');
                }
                budget -= shown;
                if shown < rows.len() {
                    o.authority += rows.len() - shown;
                    s.push_str(&omitted_line(rows.len() - shown, "authority rows"));
                }
                s.push('\n');
            }
            if !grants.is_empty() {
                s.push_str("Provider grants (known after apply):\n\n| Resource | Change | Role | Service |\n| --- | --- | --- | --- |\n");
                let shown = grants.len().min(budget);
                for g in grants.iter().take(shown) {
                    let f = |k: &str| g[k].as_str().unwrap_or("");
                    s.push_str(&format!("| {} | {} | {} | {} |\n", code(f("resource")), cell(f("change")), code(f("role")), cell(f("service"))));
                }
                if shown < grants.len() {
                    o.authority += grants.len() - shown;
                    s.push_str(&omitted_line(grants.len() - shown, "provider grants"));
                }
                s.push('\n');
            }
        }
        // 4. Reachability, or the exposure risks.
        s.push_str("#### Reachability\n\n");
        match c["reachability"].as_array() {
            Some(reach) if !reach.is_empty() => {
                s.push_str("| Change | From | To | Protocol | Ports |\n| --- | --- | --- | --- | --- |\n");
                let ep = |e: &Value| format!("{} {}", e["kind"].as_str().unwrap_or(""), e["id"].as_str().unwrap_or("")).trim().to_owned();
                for r in reach.iter().take(l.reachability) {
                    let ports = r["ports"].as_array().map(|p| p.iter().map(|x| cell(&x.to_string())).collect::<Vec<_>>().join(", ")).unwrap_or_default();
                    s.push_str(&format!("| {} | {} | {} | {} | {} |\n", cell(r["change"].as_str().unwrap_or("")), code(&ep(&r["from"])), code(&ep(&r["to"])), cell(r["protocol"].as_str().unwrap_or("")), ports));
                }
                if reach.len() > l.reachability {
                    o.reachability = reach.len() - l.reachability;
                    s.push_str(&omitted_line(o.reachability, "reachability rows"));
                }
            }
            _ => {
                let exposure: Vec<String> = c["risks"]
                    .as_array()
                    .map(|r| r.iter().filter(|x| x["class"] == "exposure").map(|x| code(x["resource"].as_str().unwrap_or("?"))).collect())
                    .unwrap_or_default();
                s.push_str("Reachability analysis is not available in this version; exposure risks are shown instead.\n\n");
                if exposure.is_empty() {
                    s.push_str("No exposure risks.\n");
                } else {
                    s.push_str(&format!("Exposure: {}\n", exposure.join(", ")));
                }
            }
        }
        s.push('\n');
        // 5. Risks.
        s.push_str("#### Risks\n\n");
        let risks: Vec<&Value> = c["risks"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
        if risks.is_empty() {
            s.push_str("No risks.\n");
        } else {
            s.push_str("| Class | Resource | Flag |\n| --- | --- | --- |\n");
            for r in risks.iter().take(l.risks) {
                s.push_str(&format!("| {} | {} | {} |\n", cell(r["class"].as_str().unwrap_or("?")), code(r["resource"].as_str().unwrap_or("?")), r["flag"].as_str().map(code).unwrap_or_default()));
            }
            if risks.len() > l.risks {
                o.risks = risks.len() - l.risks;
                s.push_str(&omitted_line(o.risks, "risks"));
            }
            let flags: BTreeSet<&str> = risks.iter().filter_map(|r| r["flag"].as_str()).collect();
            if !flags.is_empty() {
                s.push_str(&format!("\nNeeds: {}\n", flags.into_iter().map(code).collect::<Vec<_>>().join(" ")));
            }
        }
        s.push('\n');
    }
    // 6. Cost.
    if let Some(r) = &v.cost {
        s.push_str("#### Cost (estimate)\n\n");
        let basis = match r.basis {
            Basis::LiveEquivalentEstimate => "priced as its live equivalent",
            Basis::EstimateExcludingUsage => "fixed costs only",
        };
        s.push_str(&format!(
            "Monthly ({}, {basis}): before {} → after {} (delta {}).\n",
            cell(&r.currency),
            r.total.before,
            r.total.after,
            r.total.delta
        ));
        if let Some(n) = &r.note {
            s.push_str(&format!("{}.\n", cell(n)));
        }
        let mut lines: Vec<&infra_model::cost::CostLine> = r.resources.iter().filter(|x| x.status != LineStatus::Free).collect();
        lines.sort_by(|a, b| {
            let mag = |x: &infra_model::cost::CostLine| x.delta.to_string().trim_start_matches('-').parse::<f64>().unwrap_or(0.0);
            mag(b).partial_cmp(&mag(a)).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.resource.cmp(&b.resource))
        });
        if !lines.is_empty() {
            let shown = lines.len().min(l.cost_lines);
            if shown > 0 {
                s.push_str("\n| Resource | Status | Before | After | Delta |\n| --- | --- | --- | --- | --- |\n");
                for x in lines.iter().take(shown) {
                    let status = match x.status {
                        LineStatus::Priced => "priced",
                        LineStatus::Unpriced => "unpriced",
                        LineStatus::Free => "free",
                    };
                    s.push_str(&format!("| {} | {status} | {} | {} | {} |\n", code(&x.resource), x.before, x.after, x.delta));
                }
            }
            if lines.len() > shown {
                let rest = lines.len() - shown;
                if l.cost_lines < TOP_COST_LINES {
                    o.cost_lines = rest;
                    s.push_str(&omitted_line(rest, "cost lines"));
                } else {
                    s.push_str(&format!("\n_… and {rest} more cost line(s) (top {TOP_COST_LINES} shown)._\n"));
                }
            }
        }
        let excluded: BTreeSet<&str> = r.resources.iter().flat_map(|x| x.excluded.iter().map(String::as_str)).collect();
        if !excluded.is_empty() {
            s.push_str(&format!("\nExcludes usage-based charges: {}.\n", excluded.into_iter().map(cell).collect::<Vec<_>>().join(", ")));
        }
        // VERIFY14: Axiom Cloud prices are not final, as the CLI table, JSON and docs say.
        let pending = eng::not_final(r);
        if !pending.is_empty() {
            s.push_str(&format!("\nNot final: {} ({}).\n", pending.into_iter().map(code).collect::<Vec<_>>().join(", "), eng::NOT_FINAL_NOTE));
        }
        s.push('\n');
    }
    // 7. Lifecycle footer.
    if !v.footer.is_empty() {
        s.push_str("---\n");
        for f in &v.footer {
            s.push_str(&format!("{}\n", cell(f)));
        }
    }
    (sanitize(&s), o)
}

/// Remove what a comment must never show: ARNs, full 12-digit account ids
/// (kept as `****1234`), access keys and tokens, state URLs.
pub fn sanitize(text: &str) -> String {
    use std::sync::OnceLock;
    static RULES: OnceLock<Vec<(regex::Regex, &'static str)>> = OnceLock::new();
    let rules = RULES.get_or_init(|| {
        [
            (r"arn:aws[a-zA-Z-]*:[^\s|`)\]]*", "<arn hidden>"),
            (r"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b", "<redacted>"),
            (r"ya29\.[A-Za-z0-9_.-]+", "<redacted>"),
            (r"\bgh[pousr]_[A-Za-z0-9]{20,}", "<redacted>"),
            (r"\bgithub_pat_[A-Za-z0-9_]{20,}", "<redacted>"),
            (r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]+", "<redacted>"),
            (r"\b(?:s3|gs)://[^\s|`)\]]+", "<url hidden>"),
        ]
        .into_iter()
        .map(|(p, r)| (regex::Regex::new(p).expect("valid pattern"), r))
        .collect()
    });
    let mut out = text.to_owned();
    for (re, with) in rules {
        if re.is_match(&out) {
            out = re.replace_all(&out, *with).into_owned();
        }
    }
    static ACCOUNT: OnceLock<regex::Regex> = OnceLock::new();
    let account = ACCOUNT.get_or_init(|| regex::Regex::new(r"(^|[^0-9A-Za-z])([0-9]{8})([0-9]{4})($|[^0-9A-Za-z])").expect("valid pattern"));
    // Twice: adjacent matches share a separator.
    for _ in 0..2 {
        if account.is_match(&out) {
            out = account.replace_all(&out, "$1****$3$4").into_owned();
        }
    }
    out
}

// ---------------------------------------------------------------------------
// ci render

fn ci_render(change_path: &Path, cost: Option<&Path>, out: Option<&Path>, check: Option<&Path>) -> Res {
    let (change, sha) = read_change(change_path)?;
    let cost_path = cost.map(Path::to_path_buf).unwrap_or_else(|| infra_engine::cost::path_beside(change_path));
    let report = read_cost(&cost_path);
    if let Some(r) = &report {
        infra_engine::cost::verify(&change, r)?;
    }
    let c = eng::change_json(&change, &sha, &[]);
    if let Some(comment_path) = check {
        let comment = std::fs::read_to_string(comment_path).map_err(|e| Fail::new("AXINFRA_CLI", format!("read {}: {e}", comment_path.display())))?;
        return check_comment(&comment, &c, &sha).map(|j| Done::ok(j, format!("The comment matches change set {}.\n", &sha[..12])));
    }
    let view = View {
        project: change.namespace.clone(),
        template: change.environment.clone(),
        instance: change.instance.clone(),
        step: "plan".into(),
        change: Some(c),
        cost: report,
        ..View::default()
    };
    let r = render(&view);
    let j = json!({"changeSha256": sha, "chars": r.body.chars().count(), "omitted": r.omitted.json()});
    match out {
        Some(path) => {
            eng::write_private(path, r.body.as_bytes())?;
            Ok(Done::ok(json!({"out": path, "changeSha256": sha, "chars": r.body.chars().count(), "omitted": r.omitted.json()}), format!("Wrote {}\n", path.display())))
        }
        None => Ok(Done::ok(j, r.body)),
    }
}

/// C14-10: the comment shows the digest of `change` and exactly its
/// authority rows (in order).
pub fn check_comment(comment: &str, change: &Value, sha: &str) -> Result<Value, Fail> {
    let shown = comment.lines().find_map(|l| l.strip_prefix(CHANGE_MARK).and_then(|r| r.strip_suffix(" -->"))).unwrap_or("");
    if shown != sha {
        return Err(Fail::new(COMMENT_MISMATCH, format!("the comment shows change set {}, not {}", if shown.is_empty() { "none" } else { shown }, sha))
            .data(json!({"commentSha256": shown, "changeSha256": sha})));
    }
    let expected = authority_rows(change);
    let got = comment_authority_rows(comment);
    if got != expected {
        return Err(Fail::new(COMMENT_MISMATCH, format!("the comment's authority rows ({}) are not the change set's ({})", got.len(), expected.len()))
            .data(json!({"comment": got, "changeSet": expected})));
    }
    Ok(json!({"changeSha256": sha, "authorityRows": got.len(), "matches": true}))
}

/// The workload rows of a comment's Authority section.
pub fn comment_authority_rows(comment: &str) -> Vec<String> {
    let mut inside = false;
    let mut rows = Vec::new();
    for line in comment.lines() {
        if line.starts_with("#### ") {
            inside = line == "#### Authority";
            continue;
        }
        if inside && line.starts_with("Provider grants") {
            break;
        }
        if inside && line.starts_with("| `") {
            rows.push(line.to_owned());
        }
    }
    rows
}

// ---------------------------------------------------------------------------
// ci comment

async fn ci_comment(base: &str, token: &str, repo: &str, pr: u64, body_path: &Path) -> Res {
    let body = match std::fs::read_to_string(body_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("No comment to post: {} does not exist (no infrastructure step ran).", body_path.display());
            return Ok(Done::ok(json!({"action": "none", "body": body_path}), "No comment posted.\n"));
        }
        Err(e) => return Err(Fail::new("AXINFRA_CLI", format!("read {}: {e}", body_path.display()))),
    };
    let first = body.lines().next().unwrap_or("").trim().to_owned();
    if !(first.starts_with("<!-- axiom-infra:") && first.ends_with("-->")) {
        return Err(Fail::new("AXINFRA_CLI", format!("{} does not start with the infrastructure comment marker", body_path.display())));
    }
    if body.chars().count() > GITHUB_COMMENT_LIMIT {
        return Err(Fail::new("AXINFRA_CLI", format!("the comment is longer than GitHub's {GITHUB_COMMENT_LIMIT} characters")));
    }
    if token.is_empty() {
        return Err(Fail::new(GITHUB_FAILED, format!("{TOKEN_VAR} is not set (the workflow needs `pull-requests: write`)")));
    }
    let (owner, name) = repo.split_once('/').filter(|(o, n)| !o.is_empty() && !n.is_empty() && !n.contains('/')).ok_or_else(|| Fail::new("AXINFRA_CLI", format!("--repo `{repo}` is not owner/repo")))?;
    let gh = Github::new(base, token)?;
    let existing = gh.find_comment(owner, name, pr, &first).await?;
    let (action, id, url) = match existing {
        Some(id) => {
            let v = gh.call(reqwest::Method::PATCH, &format!("/repos/{owner}/{name}/issues/comments/{id}"), Some(json!({"body": body}))).await?.1;
            ("updated", id, v["html_url"].as_str().map(str::to_owned))
        }
        None => {
            let v = gh.call(reqwest::Method::POST, &format!("/repos/{owner}/{name}/issues/{pr}/comments"), Some(json!({"body": body}))).await?.1;
            ("created", v["id"].as_u64().unwrap_or_default(), v["html_url"].as_str().map(str::to_owned))
        }
    };
    Ok(Done::ok(json!({"action": action, "commentId": id, "url": url, "marker": first}), format!("Comment {action} on {repo}#{pr}.\n")))
}

struct Github {
    base: String,
    token: zeroize::Zeroizing<String>,
    client: reqwest::Client,
}

impl Github {
    fn new(base: &str, token: &str) -> Result<Self, Fail> {
        let base = base.trim_end_matches('/').to_owned();
        let url = reqwest::Url::parse(&base).map_err(|e| Fail::new(GITHUB_FAILED, format!("GITHUB_API_URL is not a URL: {e}")))?;
        let loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]" | "::1"));
        if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
            return Err(Fail::new(GITHUB_FAILED, "GITHUB_API_URL must be https (plain http only on loopback)"));
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| Fail::new(GITHUB_FAILED, format!("HTTP client: {e}")))?;
        Ok(Self { base, token: zeroize::Zeroizing::new(token.to_owned()), client })
    }

    /// One API call, retried on 5xx and rate limits (at most
    /// [`GITHUB_RETRIES`] times, honouring `retry-after`).
    async fn call(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Result<(u16, Value, Option<String>), Fail> {
        let url = if path.starts_with("http") { path.to_owned() } else { format!("{}{path}", self.base) };
        if !url.starts_with(&self.base) {
            return Err(Fail::new(GITHUB_FAILED, "GitHub returned a link to another host"));
        }
        let mut attempt = 0;
        loop {
            let mut req = self
                .client
                .request(method.clone(), &url)
                .header("authorization", format!("Bearer {}", self.token.as_str()))
                .header("accept", "application/vnd.github+json")
                .header("x-github-api-version", "2022-11-28")
                .header("user-agent", concat!("axiom-cli/", env!("CARGO_PKG_VERSION")));
            if let Some(b) = &body {
                req = req.json(b);
            }
            let sent = req.send().await;
            let (status, headers, text) = match sent {
                Ok(r) => {
                    let status = r.status().as_u16();
                    let headers = r.headers().clone();
                    (status, headers, r.text().await.unwrap_or_default())
                }
                Err(e) if attempt < GITHUB_RETRIES && (e.is_connect() || e.is_timeout()) => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
                    continue;
                }
                Err(e) => return Err(Fail::new(GITHUB_FAILED, format!("{method} {path}: {}", e.without_url()))),
            };
            let h = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).map(str::to_owned);
            let rate_limited = (status == 403 || status == 429)
                && (h("retry-after").is_some() || h("x-ratelimit-remaining").as_deref() == Some("0") || text.to_ascii_lowercase().contains("rate limit"));
            if (status >= 500 || rate_limited) && attempt < GITHUB_RETRIES {
                attempt += 1;
                let wait = h("retry-after").and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(1 << attempt).min(60);
                eprintln!("GitHub answered {status}; retrying in {wait} s ({attempt}/{GITHUB_RETRIES}).");
                tokio::time::sleep(Duration::from_secs(wait)).await;
                continue;
            }
            let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if !(200..300).contains(&status) {
                let message = v["message"].as_str().map(sanitize).unwrap_or_default();
                return Err(Fail::new(GITHUB_FAILED, format!("{method} {path}: HTTP {status} {message}").trim_end().to_owned()));
            }
            return Ok((status, v, h("link")));
        }
    }

    /// The id of the oldest comment whose first line is `marker`.
    async fn find_comment(&self, owner: &str, name: &str, pr: u64, marker: &str) -> Result<Option<u64>, Fail> {
        let mut next = Some(format!("/repos/{owner}/{name}/issues/{pr}/comments?per_page={GITHUB_PAGE}&page=1"));
        let mut page = 1;
        while let Some(path) = next.take() {
            let (_, v, link) = self.call(reqwest::Method::GET, &path, None).await?;
            let items = v.as_array().cloned().unwrap_or_default();
            for c in &items {
                if c["body"].as_str().is_some_and(|b| b.lines().next().map(str::trim) == Some(marker)) {
                    return Ok(c["id"].as_u64());
                }
            }
            page += 1;
            if page > 100 {
                break;
            }
            next = match link.as_deref().and_then(next_link) {
                Some(url) => Some(url),
                None if items.len() >= GITHUB_PAGE => Some(format!("/repos/{owner}/{name}/issues/{pr}/comments?per_page={GITHUB_PAGE}&page={page}")),
                None => None,
            };
        }
        Ok(None)
    }
}

/// The `rel="next"` URL of a `Link` header.
fn next_link(link: &str) -> Option<String> {
    link.split(',').find(|p| p.contains("rel=\"next\"")).and_then(|p| {
        let start = p.find('<')? + 1;
        let end = p.find('>')?;
        Some(p[start..end].to_owned())
    })
}

#[cfg(test)]
#[path = "infra_ci_tests.rs"]
mod tests;
