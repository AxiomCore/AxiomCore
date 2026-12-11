//! CI login for `axiom infra sandbox … --cloud` (IF15 HS-14, follow-up F2): in GitHub Actions
//! the hosted-sandbox commands never read `auth.json`. The job's OIDC token is exchanged with
//! Axiom Cloud for a short-lived `axci_` CI token (IF8 R14, DC8-5), the same exchange the
//! trusted `infra ci run` path uses for the Cloud state store.
//!
//! * A job is a GitHub Actions job when `GITHUB_ACTIONS=true`. Then the CI login is the only
//!   login: no session is looked for, so a forgotten `auth.json` on a runner is never used.
//! * A pull request from a fork, and any `pull_request_target` run, is refused with
//!   [`EVENT_REFUSED`] before any request (C8-18: fork code never gets the project's identity).
//!   A pull request whose payload cannot be read counts as a fork.
//! * Without `permissions: id-token: write` (no `ACTIONS_ID_TOKEN_REQUEST_*` variables) the
//!   command fails with [`CREDENTIALS`].
//! * `GITHUB_TOKEN` is never read: it is not an Axiom credential.
//!
//! The OIDC request is IF8's `infra_signers::github_actions::GithubOidcRequest` (variables, URL
//! rule, request shape and response parsing); [`OidcRequest`] only holds the job's URL and
//! bearer until the audience is known (TRAIN MF: the F2 mirror replaced by the IF8 module).
use super::infra_engine::Fail;
use infra_signers::github_actions::GithubOidcRequest;
use infra_signers::{Secret, SignError};
use axiom_cloud::infrastructure::{CiTokenGrant, InfraClient, InfraError, OidcToken};
use serde_json::Value;
use std::time::Duration;

pub const REQUEST_URL_VAR: &str = infra_signers::github_actions::REQUEST_URL_VAR;
pub const REQUEST_TOKEN_VAR: &str = infra_signers::github_actions::REQUEST_TOKEN_VAR;
/// The audience the job requests its OIDC token for; it must equal the audience of the
/// project's CI trust policy. Default: `https://api.axiomcore.dev/ci/<project id>` when the
/// project is given by id. Same variable as `infra ci run`.
pub const CLOUD_AUDIENCE_VAR: &str = "AXIOM_CLOUD_OIDC_AUDIENCE";
/// The Axiom Cloud project (slug or id); otherwise the project linked to the folder.
pub const CLOUD_PROJECT_VAR: &str = "AXIOM_CLOUD_PROJECT";
/// The trust policies' default audience prefix (axiom-backend `infraauth.DefaultAudiencePrefix`).
pub const DEFAULT_AUDIENCE_PREFIX: &str = "https://api.axiomcore.dev/ci/";
/// A fork pull request or `pull_request_target` (the `infra ci` code).
pub const EVENT_REFUSED: &str = "AXINFRA_CI_EVENT_REFUSED";
/// No usable CI credential (the `infra` credentials code).
pub const CREDENTIALS: &str = "AXINFRA_CREDENTIALS";

const OIDC_TIMEOUT: Duration = Duration::from_secs(20);

/// How a `--cloud` command signs in.
#[derive(Debug, PartialEq, Eq)]
pub enum Login {
    /// A person's `axiom login` session (`auth.json`).
    Session,
    /// A trusted GitHub Actions job: the OIDC token exchanged through R14.
    GithubActions(OidcRequest),
}

/// Pick the login from the environment. Errors are refusals made before any request.
pub fn select(env: &dyn Fn(&str) -> Option<String>) -> Result<Login, Fail> {
    let get = |k: &str| env(k).filter(|v| !v.trim().is_empty());
    if get("GITHUB_ACTIONS").as_deref() != Some("true") {
        return Ok(Login::Session);
    }
    if let Some(why) = untrusted(env) {
        return Err(Fail::new(EVENT_REFUSED, why));
    }
    let (Some(url), Some(token)) = (get(REQUEST_URL_VAR), get(REQUEST_TOKEN_VAR)) else {
        return Err(Fail::new(
            CREDENTIALS,
            "this GitHub Actions job has no OIDC token: give the job `permissions: id-token: write` (Axiom Cloud is reached with the job's identity, never with GITHUB_TOKEN or a stored login)",
        ));
    };
    OidcRequest::new(url, token).map(Login::GithubActions)
}

/// Why the job may not use the project's identity: a pull request from a fork (or one whose
/// payload cannot be read), or `pull_request_target`.
fn untrusted(env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let name = env("GITHUB_EVENT_NAME").unwrap_or_default();
    match name.as_str() {
        "pull_request_target" => Some(
            "`pull_request_target` runs with the base repository's identity on the pull request's code; hosted sandboxes are refused for it. Trigger the workflow on `pull_request`.".into(),
        ),
        "pull_request" => {
            let payload = env("GITHUB_EVENT_PATH")
                .and_then(|p| std::fs::read(p).ok())
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .unwrap_or(Value::Null);
            fork_pull_request(&payload).then(|| {
                "this pull request comes from a fork: it gets no Axiom Cloud identity, so no hosted sandbox. Run the preview from a branch of this repository.".into()
            })
        }
        _ => None,
    }
}

/// The `infra ci` rule: the head repository differs from the base repository, or either is
/// missing (a deleted head repository, an unreadable payload).
pub fn fork_pull_request(payload: &Value) -> bool {
    let pr = &payload["pull_request"];
    let head = pr["head"]["repo"]["full_name"].as_str();
    let base = pr["base"]["repo"]["full_name"].as_str().or(payload["repository"]["full_name"].as_str());
    match (head, base) {
        (Some(h), Some(b)) => h != b,
        _ => true,
    }
}

/// How to fetch one GitHub Actions ID token: the job's request URL and bearer, checked by the
/// IF8 signer module ([`GithubOidcRequest`]); the audience is chosen per exchange.
#[derive(Clone, PartialEq, Eq)]
pub struct OidcRequest {
    request_url: String,
    request_token: zeroize::Zeroizing<String>,
}

impl std::fmt::Debug for OidcRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let shown = url::Url::parse(&self.request_url).map(|u| format!("{}://{}{}", u.scheme(), u.host_str().unwrap_or(""), u.path())).unwrap_or_default();
        f.debug_struct("OidcRequest").field("request_url", &shown).field("request_token", &"[redacted]").finish()
    }
}

fn sign_fail(e: SignError) -> Fail {
    match e {
        SignError::Upstream { status, message, .. } => Fail::new(
            CREDENTIALS,
            format!("GitHub Actions OIDC: no token (HTTP {status}){}", if message.is_empty() { String::new() } else { format!(": {message}") }),
        ),
        SignError::Credentials(m) if m.contains(REQUEST_URL_VAR) => Fail::new(CREDENTIALS, format!("{REQUEST_URL_VAR} must use https (plain http is allowed only to a loopback address): {m}")),
        other => Fail::new(CREDENTIALS, format!("GitHub Actions OIDC: {other}")),
    }
}

impl OidcRequest {
    /// The request URL must be `https`, or `http` to a loopback IP literal (fakes), so the
    /// request bearer never crosses a network in clear (the IF8 signer's rule).
    pub fn new(request_url: String, request_token: String) -> Result<Self, Fail> {
        GithubOidcRequest::new(request_url.clone(), Secret::from(request_token.clone()), "check").map_err(sign_fail)?;
        Ok(Self { request_url, request_token: zeroize::Zeroizing::new(request_token) })
    }

    fn signer(&self, audience: &str) -> Result<GithubOidcRequest, Fail> {
        GithubOidcRequest::new(self.request_url.clone(), Secret::from(self.request_token.as_str().to_owned()), audience).map_err(sign_fail)
    }

    /// `GET <url>&audience=<aud>` (the URL already carries a query string on GitHub).
    pub fn url(&self, audience: &str) -> Result<String, Fail> {
        Ok(self.signer(audience)?.request().map_err(sign_fail)?.uri().to_string())
    }

    /// Fetch the ID token (`{"value": "<jwt>"}`); it lives in memory for one exchange.
    pub async fn fetch(&self, audience: &str) -> Result<zeroize::Zeroizing<String>, Fail> {
        let fail = |m: String| Fail::new(CREDENTIALS, format!("GitHub Actions OIDC: {m}"));
        let request = self.signer(audience)?.request().map_err(sign_fail)?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(OIDC_TIMEOUT)
            .build()
            .map_err(|_| fail("the HTTP client could not start".into()))?;
        let mut call = client.get(request.uri().to_string());
        for (name, value) in request.headers() {
            call = call.header(name.as_str(), value.as_bytes());
        }
        let answer = call
            .send()
            .await
            .map_err(|e| fail(format!("the token request failed ({})", if e.is_timeout() { "timeout" } else { "network" })))?;
        let status = answer.status().as_u16();
        let body = answer.bytes().await.map_err(|_| fail("the token response could not be read".into()))?;
        parse_response(status, &body)
    }
}

/// The ID token from the answer, or why there is none (never the body of a success).
pub fn parse_response(status: u16, body: &[u8]) -> Result<zeroize::Zeroizing<String>, Fail> {
    // The signer checks the status and the answer's shape; its `Secret` keeps
    // the bytes crate-private, so the (already validated) value is read here.
    drop(GithubOidcRequest::parse_response(status, body).map_err(sign_fail)?);
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    match v["value"].as_str() {
        Some(t) if !t.is_empty() => Ok(zeroize::Zeroizing::new(t.to_owned())),
        _ => Err(Fail::new(CREDENTIALS, "GitHub Actions OIDC: the response has no token")),
    }
}

/// The audience: [`CLOUD_AUDIENCE_VAR`], else the default of a project given by id.
pub fn audience(env: &dyn Fn(&str) -> Option<String>, project: &str) -> Result<String, Fail> {
    if let Some(a) = env(CLOUD_AUDIENCE_VAR).filter(|v| !v.trim().is_empty()) {
        return Ok(a.trim().to_owned());
    }
    if uuid::Uuid::parse_str(project).is_ok() {
        return Ok(format!("{DEFAULT_AUDIENCE_PREFIX}{project}"));
    }
    Err(Fail::new(
        CREDENTIALS,
        format!("set {CLOUD_AUDIENCE_VAR} to the audience of the project's CI trust policy (the default audience needs the project id, not the slug `{project}`)"),
    ))
}

/// R14: the job's OIDC token for `audience`, exchanged for a CI token scoped to `project` and
/// `environment`. Any refusal is the control plane's `AXINFRA_API_CI_DENIED`.
pub async fn exchange(request: &OidcRequest, base_url: &str, project: &str, environment: &str, audience: &str, cloud_fail: fn(InfraError) -> Fail) -> Result<CiTokenGrant, Fail> {
    let token = request.fetch(audience).await?;
    let oidc = OidcToken::new(token.as_str()).map_err(cloud_fail)?;
    InfraClient::exchange_ci_token(base_url, &oidc, project, environment).await.map_err(cloud_fail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |k: &str| m.get(k).cloned()
    }

    const OIDC: [(&str, &str); 3] = [("GITHUB_ACTIONS", "true"), (REQUEST_URL_VAR, "https://pipelines.actions.example/idtoken?api-version=2.0"), (REQUEST_TOKEN_VAR, "req-CANARY")];

    #[test]
    fn outside_github_actions_the_session_is_used() {
        assert_eq!(select(&env_of(&[])).unwrap(), Login::Session);
        assert_eq!(select(&env_of(&[("CI", "true"), (REQUEST_URL_VAR, "https://x/")])).unwrap(), Login::Session);
    }

    #[test]
    fn a_trusted_job_logs_in_with_oidc() {
        let mut pairs = OIDC.to_vec();
        pairs.push(("GITHUB_EVENT_NAME", "push"));
        let Login::GithubActions(r) = select(&env_of(&pairs)).unwrap() else { panic!("not CI") };
        assert_eq!(r.url("https://api.axiomcore.dev/ci/p").unwrap(), "https://pipelines.actions.example/idtoken?api-version=2.0&audience=https%3A%2F%2Fapi.axiomcore.dev%2Fci%2Fp");
        assert!(!format!("{r:?}").contains("CANARY"));
        assert!(!format!("{r:?}").contains("api-version"), "the query string is not shown");
    }

    #[test]
    fn a_job_without_id_token_permission_is_refused() {
        let e = select(&env_of(&[("GITHUB_ACTIONS", "true"), ("GITHUB_EVENT_NAME", "push"), ("GITHUB_TOKEN", "ghs_CANARY")])).unwrap_err();
        assert_eq!(e.code, CREDENTIALS);
        assert!(e.message.contains("id-token: write"), "{}", e.message);
        assert!(!e.message.contains("ghs_CANARY"));
    }

    #[test]
    fn forks_and_pull_request_target_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, v: Value| {
            let p = dir.path().join(name);
            std::fs::write(&p, v.to_string()).unwrap();
            p.to_string_lossy().into_owned()
        };
        let fork = write("fork.json", serde_json::json!({"pull_request": {"number": 7, "head": {"repo": {"full_name": "eve/shop"}}, "base": {"repo": {"full_name": "acme/shop"}}}, "repository": {"full_name": "acme/shop"}}));
        let same = write("same.json", serde_json::json!({"pull_request": {"number": 7, "head": {"repo": {"full_name": "acme/shop"}}, "base": {"repo": {"full_name": "acme/shop"}}}}));
        let deleted = write("deleted.json", serde_json::json!({"pull_request": {"number": 7, "head": {"repo": null}, "base": {"repo": {"full_name": "acme/shop"}}}}));
        let with = |event: &str, path: Option<&str>| {
            let mut pairs = OIDC.to_vec();
            pairs.push(("GITHUB_EVENT_NAME", event));
            if let Some(p) = path {
                pairs.push(("GITHUB_EVENT_PATH", p));
            }
            select(&env_of(&pairs))
        };
        for (event, path) in [("pull_request", Some(fork.as_str())), ("pull_request", Some(deleted.as_str())), ("pull_request", None), ("pull_request", Some("/nonexistent/event.json")), ("pull_request_target", Some(same.as_str()))] {
            let e = with(event, path).unwrap_err();
            assert_eq!(e.code, EVENT_REFUSED, "{event} {path:?}");
        }
        assert!(matches!(with("pull_request", Some(same.as_str())).unwrap(), Login::GithubActions(_)));
        assert!(matches!(with("workflow_dispatch", None).unwrap(), Login::GithubActions(_)));
    }

    #[test]
    fn the_request_url_must_be_https_or_loopback() {
        for bad in ["http://pipelines.actions.example/t", "ftp://127.0.0.1/t", "http://localhost/t", "not a url"] {
            assert_eq!(OidcRequest::new(bad.into(), "x".into()).unwrap_err().code, CREDENTIALS, "{bad}");
        }
        assert_eq!(OidcRequest::new("http://127.0.0.1:9/t".into(), "x".into()).unwrap().url("a b").unwrap(), "http://127.0.0.1:9/t?audience=a%20b");
    }

    #[test]
    fn responses_and_audiences() {
        assert_eq!(parse_response(200, br#"{"count":1,"value":"eyJ.gh.jwt"}"#).unwrap().as_str(), "eyJ.gh.jwt");
        let e = parse_response(403, br#"{"message":"no id-token permission"}"#).unwrap_err();
        assert!(e.message.contains("HTTP 403") && e.message.contains("no id-token permission"), "{}", e.message);
        assert!(parse_response(200, b"{}").is_err());
        let id = "6f1c6a52-6b0e-4a4e-9d1a-2f4b8d0c1e11";
        assert_eq!(audience(&env_of(&[]), id).unwrap(), format!("{DEFAULT_AUDIENCE_PREFIX}{id}"));
        assert_eq!(audience(&env_of(&[(CLOUD_AUDIENCE_VAR, "aud-x")]), "shop").unwrap(), "aud-x");
        assert!(audience(&env_of(&[]), "shop").unwrap_err().message.contains(CLOUD_AUDIENCE_VAR));
    }
}
