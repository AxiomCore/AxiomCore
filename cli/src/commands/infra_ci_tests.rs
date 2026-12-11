//! Tests of `axiom infra ci` (IF14 C14-10 to C14-12, C14-14): the event
//! fixtures' lifecycle decisions, the comment renderer (golden, limits,
//! hygiene), the comment check against a change set, the GitHub client on
//! a loopback fake, and what a CI run withholds from the engine (the comment
//! token always, the OIDC request for a fork) on a fake OIDC endpoint.
use super::*;
use crate::commands::infra_credentials::fake::{route, sts_identity, Server};
use crate::commands::infra_credentials::LiveEnv;
use crate::commands::infra_engine::test_live;
use crate::commands::infra_credentials::GuardEndpoints;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

/// The failure of a command expected to fail (`Done` has no Debug).
fn failed(r: Res, what: &str) -> Fail {
    match r {
        Ok(d) => panic!("{what}: expected a failure, got {}", d.json),
        Err(f) => f,
    }
}

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn event(file: &str, name: &str) -> Event {
    let v: Value = serde_json::from_slice(&std::fs::read(fixtures().join("github-events").join(file)).unwrap()).unwrap();
    parse_event(name, &v).unwrap_or_else(|f| panic!("{file}: {}", f.message))
}

fn step(file: &str, name: &str) -> Step {
    decide(&event(file, name), Some("preview"), Some("staging"), None).unwrap_or_else(|f| panic!("{file}: {}", f.message))
}

/// DC14-15 on every fixture.
#[test]
fn fixtures_decide_the_lifecycle() {
    let pr7 = || "pr-7".to_owned();
    assert_eq!(step("opened.json", "pull_request"), Step::Apply { instance: pr7() });
    assert_eq!(step("synchronize.json", "pull_request"), Step::Apply { instance: pr7() });
    assert_eq!(step("closed-merged.json", "pull_request"), Step::Destroy { instance: pr7() });
    assert_eq!(step("closed-unmerged.json", "pull_request"), Step::Destroy { instance: pr7() });
    assert!(event("closed-merged.json", "pull_request").merged && !event("closed-unmerged.json", "pull_request").merged);
    // A fork: plan only, never trusted with OIDC.
    let fork = event("fork.json", "pull_request");
    assert!(fork.fork && !fork.trusted());
    assert_eq!(step("fork.json", "pull_request"), Step::Plan { env: "preview".into(), instance: Some(pr7()), why: FORK_LINE.into() });
    assert!(event("opened.json", "pull_request").trusted());
    // pull_request_target: refused, and untrusted.
    assert!(matches!(step("pull_request_target.json", "pull_request_target"), Step::Refuse { .. }));
    assert!(!event("pull_request_target.json", "pull_request_target").trusted());
    assert_eq!(step("schedule.json", "schedule"), Step::Sweep);
    assert_eq!(step("workflow_dispatch.json", "workflow_dispatch"), Step::Plan { env: "preview".into(), instance: Some(pr7()), why: "A manual run plans only.".into() });
    assert!(matches!(step("push-default.json", "push"), Step::Plan { ref env, instance: None, .. } if env == "staging"));
    // Other actions and events need nothing.
    let mut labeled = event("opened.json", "pull_request");
    labeled.action = Some("labeled".into());
    assert!(matches!(decide(&labeled, Some("preview"), None, None).unwrap(), Step::Skip { .. }));
    let mut closed_fork = event("fork.json", "pull_request");
    closed_fork.action = Some("closed".into());
    assert!(matches!(decide(&closed_fork, Some("preview"), None, None).unwrap(), Step::Skip { .. }), "a fork's close destroys nothing");
    assert!(matches!(decide(&event("push-default.json", "push"), Some("preview"), None, None).unwrap(), Step::Skip { .. }));
    let mut other_branch = event("push-default.json", "push");
    other_branch.git_ref = Some("refs/heads/feature".into());
    assert!(matches!(decide(&other_branch, None, Some("staging"), None).unwrap(), Step::Skip { .. }));
    assert!(matches!(decide(&event("opened.json", "issue_comment"), None, None, None).unwrap(), Step::Skip { .. }));
    // A pull request without --env is a usage error.
    assert!(decide(&event("opened.json", "pull_request"), None, None, None).is_err());
}

#[test]
fn events_without_a_head_repository_are_forks() {
    let v = json!({"action": "opened", "pull_request": {"number": 3, "head": {"repo": null}, "base": {"repo": {"full_name": "acme/shop"}}}});
    let e = parse_event("pull_request", &v).unwrap();
    assert!(e.fork && !e.trusted());
    assert_eq!(e.number, Some(3));
    assert_eq!(parse_event("pull_request", &json!({"action": "opened"})).unwrap_err().code, EVENT_INVALID);
    assert_eq!(parse_event("pull_request", &json!([1])).unwrap_err().code, EVENT_INVALID);
}

/// A change set view with one of everything, including values a comment
/// must never show (an ARN in a cloud grant's target, a principal with an
/// account id).
fn sample_change() -> Value {
    json!({
        "environment": "preview",
        "changeSha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "stateSerial": "3",
        "actions": [
            {"resource": "bucket.uploads", "action": "create", "changed": [], "replaceBecause": [], "risks": []},
            {"resource": "queue.orders", "action": "update", "changed": ["visibility"], "replaceBecause": [], "risks": []},
            {"resource": "secret.old", "action": "delete", "changed": [], "replaceBecause": [], "risks": ["destroy"]},
            {"resource": "topic.events", "action": "noop", "changed": [], "replaceBecause": [], "risks": []},
            {"resource": "bucket.site", "action": "update", "changed": ["access"], "replaceBecause": [], "risks": ["exposure"]}
        ],
        "risks": [
            {"class": "exposure", "resource": "bucket.site", "flag": "--allow-exposure"},
            {"class": "destroy", "resource": "secret.old", "flag": "--allow-destroy"}
        ],
        "authority": [
            {"workload": "workload.api", "change": "add", "grant": "files.put",
             "cloudGrant": {"provider": "aws", "action": "s3:PutObject", "target": "arn:aws:s3:::shop-uploads-123456789012/*", "logicalTarget": "bucket.uploads/*"}},
            {"workload": "workload.api", "change": "add", "grant": "orders.send"}
        ],
        "providerGrants": [
            {"resource": "queue.orders", "change": "keep", "principal": "arn:aws:iam::123456789012:role/svc", "role": "sqs:SendMessage", "target": "arn:aws:sqs:us-east-1:123456789012:orders", "service": "events.amazonaws.com"}
        ],
        "reachability": null
    })
}

fn sample_cost() -> CostReport {
    CostReport::from_canonical_bytes(&std::fs::read(fixtures().join("infra-ci/cost.json")).unwrap()).unwrap()
}

fn sample_view() -> View {
    View {
        project: "shop.infra".into(),
        template: "preview".into(),
        instance: Some("pr-7".into()),
        step: "apply".into(),
        change: Some(sample_change()),
        cost: Some(sample_cost()),
        notes: vec![],
        result: Some("Applied (4 resource change(s)).".into()),
        error: None,
        footer: vec!["Instance `preview~pr-7` expires at 2026-12-18T00:00:00Z.".into()],
    }
}

/// Patterns no comment may contain (C14-12's grep).
fn leaks(body: &str) -> Vec<String> {
    let patterns = [
        r"arn:aws",
        r"\b[0-9]{12}\b",
        r"\b(AKIA|ASIA)[A-Z0-9]{16}\b",
        r"ya29\.",
        r"\bgh[pousr]_[A-Za-z0-9]{20,}",
        r"github_pat_",
        r"eyJ[A-Za-z0-9_-]{8,}\.",
        r"(s3|gs)://",
        r"gh-request-token|fake-github-token|s3cr3t",
    ];
    patterns.iter().filter(|p| regex::Regex::new(p).unwrap().is_match(body)).map(|p| p.to_string()).collect()
}

/// C14-12: the renderer golden. Bless with AXIOM_CI_BLESS=1.
#[test]
fn comment_golden() {
    let r = render(&sample_view());
    let path = fixtures().join("infra-ci/comment-golden.md");
    if std::env::var_os("AXIOM_CI_BLESS").is_some() || !path.exists() {
        std::fs::write(&path, &r.body).unwrap();
        eprintln!("blessed {}", path.display());
    }
    assert_eq!(r.body, std::fs::read_to_string(&path).unwrap(), "golden {}", path.display());
    assert!(!r.omitted.any());
    // The DC14-16 sections, in order.
    let at = |s: &str| r.body.find(s).unwrap_or_else(|| panic!("no {s:?} in\n{}", r.body));
    assert_eq!(at("<!-- axiom-infra:shop.infra:preview -->"), 0);
    let order = ["### Infrastructure", "#### Resource changes", "#### Authority", "#### Reachability", "#### Risks", "#### Cost (estimate)", "expires at"];
    assert!(order.windows(2).all(|w| at(w[0]) < at(w[1])), "{}", r.body);
    assert!(r.body.contains("change set `0123456789ab`") && r.body.contains("plan base: state serial 3"));
    assert!(r.body.contains("Provider grants (known after apply)"));
    assert!(r.body.contains("exposure risks are shown instead") && r.body.contains("Exposure: `bucket.site`"));
    assert!(r.body.contains("1 resource(s) unchanged"));
    assert!(r.body.contains("before 16.000000 → after 361.610000 (delta 345.610000)"));
    // Hygiene: no ARN, no account id, no principal.
    assert!(leaks(&r.body).is_empty(), "{:?}\n{}", leaks(&r.body), r.body);
    assert!(!r.body.contains("role/svc") && !r.body.contains("shop-uploads"));
    assert!(r.body.chars().count() <= COMMENT_LIMIT);
}

/// A change set view with `n` changing resources, `n` authority rows and a
/// cost report with `n` lines.
fn big_view(n: usize, authority: usize) -> View {
    let actions: Vec<Value> = (0..n)
        .map(|i| json!({"resource": format!("bucket.b{i:05}"), "action": "create", "changed": ["access", "versioning"], "replaceBecause": [], "risks": []}))
        .collect();
    let auth: Vec<Value> = (0..authority).map(|i| json!({"workload": "workload.api", "change": "add", "grant": format!("b{i:05}.put")})).collect();
    let mut change = sample_change();
    change["actions"] = json!(actions);
    change["authority"] = json!(auth);
    change["providerGrants"] = json!([]);
    change["risks"] = json!([]);
    let mut cost = serde_json::to_value(sample_cost()).unwrap();
    let lines: Vec<Value> = (0..n)
        .map(|i| json!({"resource": format!("bucket.b{i:05}"), "provider": "aws", "status": "priced", "before": "0.000000", "after": "1.000000", "delta": "1.000000", "components": [], "excluded": ["requests"]}))
        .collect();
    cost["resources"] = json!(lines);
    let total = format!("{n}.000000");
    cost["total"] = json!({"before": "0.000000", "after": total, "delta": total});
    let cost: CostReport = serde_json::from_value(cost).unwrap();
    View { change: Some(change), cost: Some(cost), ..sample_view() }
}

fn omitted_count(body: &str, what: &str) -> Option<usize> {
    let re = regex::Regex::new(&format!(r"_… (\d+) more {what} omitted")).unwrap();
    re.captures(body).map(|c| c[1].parse().unwrap())
}

/// C14-12: a plan with 2,000 rows stays under 60,000 characters, cut in the
/// DC14-16 order with counts: cost lines first, then the resource table;
/// authority is kept whole while anything else can give.
#[test]
fn comment_of_2000_rows_is_cut_in_order() {
    let r = render(&big_view(2_000, 40));
    let chars = r.body.chars().count();
    assert!(chars <= COMMENT_LIMIT, "{chars}");
    assert!(chars > COMMENT_LIMIT - 2_000, "cut no more than needed: {chars}");
    assert_eq!(r.omitted.cost_lines, 2_000, "cost lines go first: {:?}", r.omitted);
    assert!(r.omitted.resources > 0 && r.omitted.resources < 2_000, "{:?}", r.omitted);
    assert_eq!((r.omitted.authority, r.omitted.risks), (0, 0), "{:?}", r.omitted);
    assert_eq!(omitted_count(&r.body, "resource rows"), Some(r.omitted.resources));
    assert_eq!(omitted_count(&r.body, "cost lines"), Some(2_000));
    assert_eq!(comment_authority_rows(&r.body).len(), 40);
    // The totals stay even when the lines go.
    assert!(r.body.contains("before 0.000000 → after 2000.000000"));
    assert!(leaks(&r.body).is_empty(), "{:?}", leaks(&r.body));
    // Shown + omitted = all.
    let shown = r.body.lines().filter(|l| l.starts_with("| create |")).count();
    assert_eq!(shown + r.omitted.resources, 2_000);

    // A small cost section only: nothing is cut.
    let small = render(&big_view(20, 2));
    assert!(!small.omitted.any(), "{:?}", small.omitted);
    assert!(small.body.contains("and 10 more cost line(s) (top 10 shown)"));

    // When authority alone is too big, the resource table is emptied first.
    let r = render(&big_view(2_000, 2_000));
    assert!(r.body.chars().count() <= COMMENT_LIMIT);
    assert_eq!(r.omitted.resources, 2_000, "{:?}", r.omitted);
    assert!(r.omitted.authority > 0 && comment_authority_rows(&r.body).len() + r.omitted.authority == 2_000, "{:?}", r.omitted);
}

/// C14-12: the hygiene filter.
#[test]
fn sanitize_removes_what_a_comment_must_never_show() {
    let dirty = "arn:aws:iam::123456789012:role/x | 210987654321 AKIAIOSFODNN7EXAMPLE ya29.a0AfH6SMB \
                 ghp_abcdefghijklmnopqrstuvwxyz0123 github_pat_11ABCDEFG0123456789_abcdefghij \
                 eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJyZXBvIn0.c2lnbmF0dXJl s3://acme-infra-state/shop/ gs://b/x";
    let clean = sanitize(dirty);
    assert!(leaks(&clean).is_empty(), "{clean}");
    assert!(clean.contains("****4321"), "the account guard's form: {clean}");
    // Ordinary text survives: hashes, versions, short numbers.
    let plain = "change set 0123456789ab, serial 42, 2026-12-11T00:00:00Z, bucket.uploads";
    assert_eq!(sanitize(plain), plain);
}

/// C14-10 on the renderer: the comment shows the digest and exactly the
/// authority rows of its change set; an edited comment or another change
/// set fails the check.
#[test]
fn check_comment_detects_edits() {
    let v = sample_view();
    let c = v.change.clone().unwrap();
    let sha = c["changeSha256"].as_str().unwrap().to_owned();
    let body = render(&v).body;
    let ok = check_comment(&body, &c, &sha).unwrap();
    assert_eq!(ok["authorityRows"], 2);
    assert_eq!(comment_authority_rows(&body), authority_rows(&c));
    // A row removed from the comment.
    let edited = body.replace("| `workload.api` | add | `orders.send` |  |  |\n", "");
    assert_ne!(edited, body);
    assert_eq!(check_comment(&edited, &c, &sha).unwrap_err().code, COMMENT_MISMATCH);
    // Another change set (a hand-edited one has another digest).
    let other = "f".repeat(64);
    let f = check_comment(&body, &c, &other).unwrap_err();
    assert_eq!(f.code, COMMENT_MISMATCH);
    assert!(f.message.contains("not ffff"), "{}", f.message);
}

/// `ci render` and `--check` on a real saved change set: a hand-edited
/// change set gets another digest and fails the check (C14-10).
#[tokio::test]
async fn render_and_check_a_saved_change_set() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    local_project(&root);
    let out = root.join("work/change.json");
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    let opts = EngineOpts { instance: Some("pr-1".into()), ..EngineOpts::default() };
    eng::dispatch_with(&root, EngineCommand::Plan { env: Some("preview"), out: Some(&out), refresh: false, driven: &Default::default(), impact: false, impact_from: None }, &opts)
        .await
        .unwrap_or_else(|f| panic!("{}: {}", f.code, f.message));
    let comment = root.join("work/comment.md");
    let done = ci_render(&out, None, Some(&comment), None).unwrap_or_else(|f| panic!("{}: {}", f.code, f.message));
    let sha = done.json["changeSha256"].as_str().unwrap().to_owned();
    let body = std::fs::read_to_string(&comment).unwrap();
    assert!(body.starts_with("<!-- axiom-infra:fixture.ci:preview -->\n"), "{body}");
    assert!(body.contains(&format!("change set `{}`", &sha[..12])));
    ci_render(&out, None, None, Some(&comment)).unwrap_or_else(|f| panic!("{}: {}", f.code, f.message));
    // Hand-edit the change set: its digest changes, the comment no longer matches.
    let mut change = ChangeSet::from_canonical_bytes(&std::fs::read(&out).unwrap()).unwrap();
    change.refreshed = !change.refreshed;
    std::fs::write(&out, change.to_canonical_bytes().unwrap()).unwrap();
    // cost.json no longer matches either: check without it.
    std::fs::remove_file(infra_engine::cost::path_beside(&out)).unwrap();
    let f = failed(ci_render(&out, None, None, Some(&comment)), "must fail");
    assert_eq!(f.code, COMMENT_MISMATCH, "{}", f.message);
}

const LOCAL_SOURCE: &str = "project(id: \"fixture.ci\", version: \"0.1.0\")\nprovider dev(kind: ProviderKind.local, default: true)\n\
     sqlDatabase main(project: \"database\", engine: SqlEngine.postgres17)\n\
     environment preview(mode: EnvironmentMode.emulated, instances: template(maxAge: 7d, max: 3))\n";

fn local_project(dir: &Path) {
    std::fs::write(
        dir.join("AxiomDeps.toml"),
        "type = \"infrastructure\"\ntargets = [\"server\"]\n\n[projects.database]\npath = \"database\"\nkind = \"database\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("database")).unwrap();
    std::fs::write(dir.join("main.acore"), LOCAL_SOURCE).unwrap();
}

// ---------------------------------------------------------------------------
// What a CI run withholds (C14-11 fork, C14-14)

const ACCOUNT: &str = "123456789012";

/// A live instance template whose state is in Axiom Cloud (no [state] row).
fn live_template(dir: &Path) {
    std::fs::write(dir.join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
    std::fs::write(
        dir.join("main.acore"),
        format!(
            "project(id: \"fixture.cilive\", version: \"0.1.0\")\nprovider cloud(kind: ProviderKind.aws, default: true)\nparameter account(type: String)\nbucket files()\n\
             environment preview(mode: EnvironmentMode.live, instances: template(maxAge: 7d, max: 3)) {{\n  parameter account(value: \"{ACCOUNT}\")\n  provider cloud(region: \"eu-west-1\", account: Parameters.account)\n}}\n"
        ),
    )
    .unwrap();
}

fn live_ci_env(home: &Path, server: &str) -> LiveEnv {
    let h = home.display().to_string();
    LiveEnv::from_pairs([
        ("HOME".to_owned(), h.clone()),
        ("AWS_CONFIG_FILE".to_owned(), format!("{h}/none")),
        ("AWS_SHARED_CREDENTIALS_FILE".to_owned(), format!("{h}/none")),
        ("AWS_EC2_METADATA_DISABLED".to_owned(), "true".to_owned()),
        ("AWS_ACCESS_KEY_ID".to_owned(), "AKIAIOSFODNN7EXAMPLE".to_owned()),
        ("AWS_SECRET_ACCESS_KEY".to_owned(), "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_owned()),
        ("ACTIONS_ID_TOKEN_REQUEST_URL".to_owned(), format!("{server}/oidc?api-version=2.0")),
        ("ACTIONS_ID_TOKEN_REQUEST_TOKEN".to_owned(), "gh-request-token-value".to_owned()),
        ("AXIOM_CLOUD_URL".to_owned(), server.to_owned()),
        ("AXIOM_CLOUD_PROJECT".to_owned(), "shop".to_owned()),
        ("AXIOM_CLOUD_OIDC_AUDIENCE".to_owned(), "https://api.axiomcore.dev/ci/shop".to_owned()),
        ("GITHUB_TOKEN".to_owned(), "fake-github-token-value".to_owned()),
    ])
}

fn run_args(dir: &Path, file: &str, name: &str) -> RunArgs {
    RunArgs {
        event: Some(fixtures().join("github-events").join(file)),
        event_name: Some(name.into()),
        template: Some("preview".into()),
        instance: None,
        push_env: None,
        comment_out: None,
        work_dir: Some(dir.join("work")),
        dry_run: false,
        lock_wait: Duration::from_secs(0),
        probe: Some(dir.join("probe.json")),
    }
}

/// C14-14 and C14-11 (fork): a trusted pull request's run is CI and uses
/// the job's OIDC token (the R14 exchange is attempted against the fake);
/// `GITHUB_TOKEN` never reaches the engine (probe).
#[tokio::test]
async fn trusted_run_requests_oidc_and_withholds_the_comment_token() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    live_template(&root);
    let server = Server::start(vec![
        route("/oidc", None, 200, r#"{"value":"eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJyZXBvIn0.c2ln"}"#),
        route("/", Some("GetCallerIdentity"), 200, &sts_identity(ACCOUNT)),
    ]);
    test_live(live_ci_env(home.path(), &server.url), GuardEndpoints::fake(&server.url), None);
    let f = failed(ci_run(&root, &run_args(&root, "opened.json", "pull_request")).await, "the fake has no exchange route");
    let seen = server.seen();
    assert!(seen.iter().any(|s| s.target.starts_with("/oidc")), "OIDC requested: {seen:?}");
    // The probe: what the engine sees, after the run withheld its own.
    let probe: Value = serde_json::from_slice(&std::fs::read(root.join("probe.json")).unwrap()).unwrap();
    let names: Vec<&str> = probe["names"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(!names.contains(&"GITHUB_TOKEN"), "{names:?}");
    assert!(names.contains(&"ACTIONS_ID_TOKEN_REQUEST_URL"), "trusted runs keep OIDC: {names:?}");
    assert!(!eng::engine_env_names().unwrap().contains(&"GITHUB_TOKEN".to_owned()));
    // The run is CI; the comment shows the failure, with no credential.
    assert_eq!(f.data["runKind"], "ci");
    assert_eq!(f.data["step"], "apply");
    assert_eq!(f.data["oidc"], "allowed");
    let body = std::fs::read_to_string(root.join("work/comment.md")).unwrap();
    assert!(body.contains("**Failed:**"), "{body}");
    assert!(leaks(&body).is_empty(), "{:?}\n{body}", leaks(&body));
    assert!(!f.message.contains("fake-github-token") && !f.message.contains("gh-request-token"), "{}", f.message);
}

/// C14-11: a fork pull request is planned only and no OIDC request reaches
/// the fake token endpoint.
#[tokio::test]
async fn fork_run_requests_no_oidc() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    live_template(&root);
    let server = Server::start(vec![
        route("/oidc", None, 200, r#"{"value":"eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJyZXBvIn0.c2ln"}"#),
        route("/", Some("GetCallerIdentity"), 200, &sts_identity(ACCOUNT)),
    ]);
    test_live(live_ci_env(home.path(), &server.url), GuardEndpoints::fake(&server.url), None);
    let f = failed(ci_run(&root, &run_args(&root, "fork.json", "pull_request")).await, "no session in the test");
    assert_eq!(f.data["step"], "plan");
    assert_eq!(f.data["oidc"], "withheld");
    let seen = server.seen();
    assert!(!seen.iter().any(|s| s.target.contains("oidc")), "no OIDC request: {seen:?}");
    let probe: Value = serde_json::from_slice(&std::fs::read(root.join("probe.json")).unwrap()).unwrap();
    let names: Vec<&str> = probe["names"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    for n in ["GITHUB_TOKEN", "ACTIONS_ID_TOKEN_REQUEST_URL", "ACTIONS_ID_TOKEN_REQUEST_TOKEN"] {
        assert!(!names.contains(&n), "{n} withheld: {names:?}");
    }
    let body = std::fs::read_to_string(root.join("work/comment.md")).unwrap();
    assert!(body.contains("comes from a fork"), "{body}");
}

/// C14-11: `pull_request_target` is refused before anything is read; a
/// Cloudflare template is planned only (the decision; the plan itself
/// needs the Cloudflare class).
#[tokio::test]
async fn pull_request_target_is_refused_and_dry_runs_change_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    local_project(&root);
    let f = failed(ci_run(&root, &run_args(&root, "pull_request_target.json", "pull_request_target")).await, "must fail");
    assert_eq!(f.code, EVENT_REFUSED);
    assert!(!root.join("work").exists(), "a refusal writes nothing");
    let mut a = run_args(&root, "opened.json", "pull_request");
    a.dry_run = true;
    let done = ci_run(&root, &a).await.unwrap_or_else(|f| panic!("{}: {}", f.code, f.message));
    assert_eq!((done.json["step"].as_str(), done.json["key"].as_str()), (Some("apply"), Some("preview~pr-7")));
    assert!(!root.join("work").exists() && !root.join(".axiom/infrastructure/state").exists());
    let mut a = run_args(&root, "schedule.json", "schedule");
    a.dry_run = true;
    assert_eq!(ci_run(&root, &a).await.unwrap_or_else(|f| panic!("{}", f.message)).json["step"], "sweep");
}

/// C14-14 (decision): a Cloudflare template is planned only in CI, with
/// the comment line; its close and sweep apply nothing.
#[test]
fn cloudflare_templates_are_planned_only() {
    let mut notes = Vec::new();
    let s = cloudflare_plan_only(Step::Apply { instance: "pr-7".into() }, "preview", &mut notes);
    assert_eq!(s, Step::Plan { env: "preview".into(), instance: Some("pr-7".into()), why: CLOUDFLARE_LINE.into() });
    assert_eq!(notes, vec![CLOUDFLARE_LINE.to_owned()]);
    assert!(matches!(cloudflare_plan_only(Step::Destroy { instance: "pr-7".into() }, "preview", &mut notes), Step::Skip { .. }));
    assert!(matches!(cloudflare_plan_only(Step::Sweep, "preview", &mut notes), Step::Skip { .. }));
    let fork = cloudflare_plan_only(Step::Plan { env: "preview".into(), instance: Some("pr-7".into()), why: FORK_LINE.into() }, "preview", &mut notes);
    assert!(matches!(fork, Step::Plan { ref why, .. } if why == FORK_LINE));
    assert_eq!(notes.len(), 1, "the line once");
    // The comment carries the line.
    let v = View { notes: notes.clone(), step: "plan".into(), ..sample_view() };
    assert!(render(&v).body.contains("never applied from CI"));
}

#[test]
fn cloudflare_templates_are_detected() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
    std::fs::write(
        dir.path().join("main.acore"),
        "project(id: \"fixture.cf\", version: \"0.1.0\")\nprovider edge(kind: ProviderKind.cloudflare, default: true)\nbucket files()\n\
         environment preview(mode: EnvironmentMode.emulated, instances: template(maxAge: 7d, max: 3))\n",
    )
    .unwrap();
    match eng::Project::load(dir.path()) {
        Ok(p) => assert!(uses_cloudflare(p.plan())),
        // A build without the Cloudflare provider refuses the project itself.
        Err(f) => eprintln!("skipped: {}: {}", f.code, f.message),
    }
}

// ---------------------------------------------------------------------------
// The GitHub client (C14-11 comment part)

#[derive(Default)]
struct GhState {
    comments: Vec<(u64, String)>,
    next_id: u64,
    /// Statuses to answer before serving (retry tests): (status, retry-after).
    fail_first: Vec<(u16, Option<u64>)>,
    log: Vec<String>,
    auth_ok: bool,
}

/// A loopback GitHub issue-comments API with a store.
struct FakeGithub {
    url: String,
    state: Arc<Mutex<GhState>>,
}

impl FakeGithub {
    fn start(token: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(GhState { next_id: 1000, ..GhState::default() }));
        let st = state.clone();
        let want = format!("authorization: bearer {token}");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).is_err() {
                    continue;
                }
                let mut headers = String::new();
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                    headers.push_str(&line.to_ascii_lowercase());
                }
                let mut body = vec![0; len];
                let _ = reader.read_exact(&mut body);
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("").to_owned();
                let target = parts.next().unwrap_or("").to_owned();
                let (status, extra, reply) = {
                    let mut s = st.lock().unwrap();
                    s.log.push(format!("{method} {target}"));
                    s.auth_ok = headers.contains(&want);
                    if !s.fail_first.is_empty() {
                        let (code, after) = s.fail_first.remove(0);
                        let extra = after.map(|a| format!("retry-after: {a}\r\n")).unwrap_or_default();
                        (code, extra, r#"{"message":"You have exceeded a secondary rate limit"}"#.to_owned())
                    } else if !headers.contains(&want) {
                        (401, String::new(), r#"{"message":"Bad credentials"}"#.to_owned())
                    } else {
                        serve(&mut s, &method, &target, &body)
                    }
                };
                let text = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n{extra}\r\n{reply}", reply.len());
                let _ = stream.write_all(text.as_bytes());
            }
        });
        Self { url, state }
    }
}

fn serve(s: &mut GhState, method: &str, target: &str, body: &[u8]) -> (u16, String, String) {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let q = |k: &str| query.split('&').find_map(|p| p.strip_prefix(&format!("{k}="))).and_then(|v| v.parse::<usize>().ok());
    let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
    let input: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    match (method, segs.as_slice()) {
        ("GET", ["repos", _, _, "issues", _, "comments"]) => {
            let per = q("per_page").unwrap_or(30);
            let page = q("page").unwrap_or(1);
            let items: Vec<Value> = s.comments.iter().skip((page - 1) * per).take(per).map(|(id, b)| json!({"id": id, "body": b})).collect();
            (200, String::new(), Value::Array(items).to_string())
        }
        ("POST", ["repos", _, _, "issues", _, "comments"]) => {
            s.next_id += 1;
            let id = s.next_id;
            s.comments.push((id, input["body"].as_str().unwrap_or("").to_owned()));
            (201, String::new(), json!({"id": id, "html_url": format!("https://github.example/c/{id}")}).to_string())
        }
        ("PATCH", ["repos", _, _, "issues", "comments", id]) => {
            let id: u64 = id.parse().unwrap_or(0);
            match s.comments.iter_mut().find(|c| c.0 == id) {
                Some(c) => {
                    c.1 = input["body"].as_str().unwrap_or("").to_owned();
                    (200, String::new(), json!({"id": id}).to_string())
                }
                None => (404, String::new(), r#"{"message":"Not Found"}"#.to_owned()),
            }
        }
        _ => (404, String::new(), r#"{"message":"Not Found"}"#.to_owned()),
    }
}

/// C14-11: one comment per marker: created once, then updated in place
/// (found on the second page), other comments untouched; retries on 5xx and
/// secondary rate limits; the token never appears in output.
#[tokio::test]
async fn comment_is_created_once_then_updated_by_marker() {
    let token = "ghs_faketokenfaketokenfaketoken0001";
    let gh = FakeGithub::start(token);
    // 120 unrelated comments: the marker comment lands on page 2.
    {
        let mut s = gh.state.lock().unwrap();
        for i in 0..120 {
            s.comments.push((i + 1, format!("comment {i}")));
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let body = dir.path().join("comment.md");
    std::fs::write(&body, render(&sample_view()).body).unwrap();
    let done = ci_comment(&gh.url, token, "acme/shop", 7, &body).await.unwrap_or_else(|f| panic!("{}: {}", f.code, f.message));
    assert_eq!(done.json["action"], "created");
    let id = done.json["commentId"].as_u64().unwrap();
    // A second run (synchronize): the same comment, updated.
    let mut v = sample_view();
    v.result = Some("Applied again.".into());
    std::fs::write(&body, render(&v).body).unwrap();
    gh.state.lock().unwrap().fail_first = vec![(502, None), (403, Some(1))];
    let done = ci_comment(&gh.url, token, "acme/shop", 7, &body).await.unwrap_or_else(|f| panic!("{}: {}", f.code, f.message));
    assert_eq!((done.json["action"].as_str(), done.json["commentId"].as_u64()), (Some("updated"), Some(id)));
    {
        let s = gh.state.lock().unwrap();
        let ours: Vec<&(u64, String)> = s.comments.iter().filter(|c| c.1.starts_with("<!-- axiom-infra:shop.infra:preview -->")).collect();
        assert_eq!(ours.len(), 1, "one comment per marker");
        assert!(ours[0].1.contains("Applied again."));
        assert_eq!(s.comments.len(), 121);
        assert!(s.log.iter().any(|l| l.contains("page=2")), "paged: {:?}", s.log);
        assert!(s.log.iter().any(|l| l.starts_with("PATCH /repos/acme/shop/issues/comments/")));
    }
    // Another template's marker is another comment.
    let mut other = sample_view();
    other.template = "review".into();
    std::fs::write(&body, render(&other).body).unwrap();
    assert_eq!(ci_comment(&gh.url, token, "acme/shop", 7, &body).await.unwrap_or_else(|f| panic!("{}", f.message)).json["action"], "created");
    // A wrong token: a GitHub error that does not echo the token.
    let f = failed(ci_comment(&gh.url, "ghs_wrongwrongwrongwrongwrong0002", "acme/shop", 7, &body).await, "must fail");
    assert_eq!(f.code, GITHUB_FAILED);
    assert!(f.message.contains("401") && !f.message.contains("ghs_"), "{}", f.message);
    // No token, no marker, a missing body.
    assert_eq!(failed(ci_comment(&gh.url, "", "acme/shop", 7, &body).await, "must fail").code, GITHUB_FAILED);

    let none = ci_comment(&gh.url, token, "acme/shop", 7, &dir.path().join("missing.md")).await.unwrap();
    assert_eq!(none.json["action"], "none");
    // Only https, or http on loopback.
    assert_eq!(failed(ci_comment("http://api.github.com", token, "acme/shop", 7, &body).await, "must fail").code, GITHUB_FAILED);
    std::fs::write(&body, "no marker").unwrap();
    assert_eq!(failed(ci_comment(&gh.url, token, "acme/shop", 7, &body).await, "must fail").code, "AXINFRA_CLI");
}

#[test]
fn link_headers() {
    let l = r#"<https://api.github.com/repositories/1/issues/7/comments?page=2>; rel="next", <https://api.github.com/repositories/1/issues/7/comments?page=5>; rel="last""#;
    assert_eq!(next_link(l).as_deref(), Some("https://api.github.com/repositories/1/issues/7/comments?page=2"));
    assert_eq!(next_link(r#"<x>; rel="prev""#), None);
}

/// VERIFY14: both GitHub token variables are withheld from the engine.
#[test]
fn ci_run_withholds_both_github_token_variables() {
    assert!(ENGINE_HIDDEN.contains(&"GITHUB_TOKEN") && ENGINE_HIDDEN.contains(&"GH_TOKEN"), "{ENGINE_HIDDEN:?}");
}

/// VERIFY14: the comment marks Axiom Cloud prices "not final", like the CLI table.
#[test]
fn comment_marks_axiom_cloud_prices_not_final() {
    let mut cost = serde_json::to_value(sample_cost()).unwrap();
    let mut lines = cost["resources"].as_array().cloned().unwrap_or_default();
    lines.push(json!({"resource": "sqlDatabase.main", "provider": "axiomCloud", "status": "priced", "before": "0.000000", "after": "0.000000", "delta": "0.000000", "components": [], "excluded": []}));
    lines.sort_by(|a, b| a["resource"].as_str().cmp(&b["resource"].as_str()));
    cost["resources"] = json!(lines);
    let cost: CostReport = serde_json::from_value(cost).unwrap();
    let body = render(&View { cost: Some(cost), ..sample_view() }).body;
    assert!(body.contains("Not final: `sqlDatabase.main`") && body.contains("Axiom Cloud prices are not final"), "{body}");
    assert!(!render(&sample_view()).body.contains("Not final"), "no Axiom Cloud line, no note");
}
