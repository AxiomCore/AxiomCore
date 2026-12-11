//! Live credentials for the infrastructure engine (IF8 contract DC8-2 to
//! DC8-5, DC8-23).
//!
//! * [`LiveEnv`]: the process environment a live command reads, captured
//!   once, so tests can hand in their own.
//! * [`refuse_endpoint_overrides`]: a live environment always uses the
//!   provider's public endpoints; a variable that would redirect live calls
//!   (`AWS_ENDPOINT_URL*`, the GCP emulator variables) is refused before any
//!   credential is read (DC8-23).
//! * [`resolve`]: the per-provider credential chain of `infra-signers`
//!   (AWS: CI role, provider profile, environment keys, web identity, the
//!   selected profile with roles and SSO, container, IMDSv2; Google: the
//!   credential file, gcloud's ADC file, the metadata server). No network is
//!   used and nothing is printed.
//! * [`account_guard`]: STS `GetCallerIdentity` (AWS) or `projects.get`
//!   (GCP) with the resolved identity, before any state is read (DC8-2).
//!
//! No error text ever contains a credential: messages come from the signers
//! (which never quote secrets) and pass through [`redact`] as a second line
//! of defence.
use super::infra_engine::Fail;
use infra_model::enums::ProviderKind;
use infra_signers::aws::{AwsChainOptions, AwsIdentity, AwsSigner, SigningSettings};
use infra_signers::google::{scopes, GoogleChainOptions, GoogleIdentity, GoogleSigner};
use infra_signers::{CredentialProvenance, Signer, SignerExt};
use infra_state::Transport;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

/// No credential source produced a credential, or the credential was refused.
pub const CREDENTIALS: &str = "AXINFRA_CREDENTIALS";
/// The credential is for another account or project than the environment declares.
pub const ACCOUNT_MISMATCH: &str = "AXINFRA_ACCOUNT_MISMATCH";
/// A variable would redirect live calls away from the provider's public endpoints.
pub const ENDPOINT_OVERRIDE: &str = "AXINFRA_ENDPOINT_OVERRIDE";

// ---------------------------------------------------------------------------
// Environment

/// The environment variables a live command reads.
#[derive(Clone, Default)]
pub struct LiveEnv {
    vars: BTreeMap<String, String>,
}

impl std::fmt::Debug for LiveEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Names only: values may be credentials.
        f.debug_struct("LiveEnv").field("names", &self.vars.keys().collect::<Vec<_>>()).finish()
    }
}

impl LiveEnv {
    /// This process's environment.
    pub fn from_process() -> Self {
        Self { vars: std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect() }
    }

    /// An environment from pairs (tests).
    pub fn from_pairs<K: Into<String>, V: Into<String>>(pairs: impl IntoIterator<Item = (K, V)>) -> Self {
        Self { vars: pairs.into_iter().map(|(k, v)| (k.into(), v.into())).collect() }
    }

    /// A non-empty value.
    pub fn get(&self, name: &str) -> Option<String> {
        self.vars.get(name).filter(|v| !v.is_empty()).cloned()
    }

    /// This environment without `names` (a CI run's withheld variables).
    pub fn without(&self, names: &[&str]) -> Self {
        Self { vars: self.vars.iter().filter(|(k, _)| !names.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect() }
    }

    /// The names of the non-empty variables (never the values).
    pub fn var_names(&self) -> Vec<String> {
        self.names().map(str::to_owned).collect()
    }

    fn names(&self) -> impl Iterator<Item = &str> {
        self.vars.iter().filter(|(_, v)| !v.is_empty()).map(|(k, _)| k.as_str())
    }
}

/// Variables that would send live calls somewhere other than the provider's
/// public endpoints. `AWS_ENDPOINT_URL` and every `AWS_ENDPOINT_URL_<SERVICE>`
/// match by prefix.
const OVERRIDE_PREFIXES: &[&str] = &["AWS_ENDPOINT_URL", "CLOUDSDK_API_ENDPOINT_OVERRIDES_"];
const OVERRIDE_NAMES: &[&str] = &[
    super::infra_engine::GCP_ENDPOINT_ENV,
    super::infra_cloudflare::ENDPOINT_ENV,
    "STORAGE_EMULATOR_HOST",
    "PUBSUB_EMULATOR_HOST",
    "FIRESTORE_EMULATOR_HOST",
    "DATASTORE_EMULATOR_HOST",
];

/// DC8-23: refuse a live command when an endpoint override is set. Runs
/// before any credential is read; names the variables, never their values.
pub fn refuse_endpoint_overrides(env: &LiveEnv, environment: &str) -> Result<(), Fail> {
    let set: Vec<&str> = env.names().filter(|n| OVERRIDE_PREFIXES.iter().any(|p| n.starts_with(p)) || OVERRIDE_NAMES.contains(n)).collect();
    if set.is_empty() {
        return Ok(());
    }
    Err(Fail::new(
        ENDPOINT_OVERRIDE,
        format!(
            "`{environment}` is a live environment, which always uses the provider's public endpoints; unset {} (endpoint overrides apply to emulated environments only, on loopback)",
            set.join(", ")
        ),
    ))
}

// ---------------------------------------------------------------------------
// Resolution

/// A provider's resolved identity.
#[derive(Clone)]
pub enum Identity {
    Aws(Arc<AwsIdentity>),
    Google(Arc<GoogleIdentity>),
}

/// One provider's credential: the identity, where it came from, and a short
/// log-safe description of the source (a profile name at most).
#[derive(Clone)]
pub struct Resolved {
    pub provider: String,
    pub identity: Identity,
    pub provenance: CredentialProvenance,
    pub source: String,
}

impl std::fmt::Debug for Resolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resolved").field("provider", &self.provider).field("provenance", &self.provenance).field("source", &self.source).finish()
    }
}

const AWS_SOURCES: &str = "the provider's CI role (AXIOM_INFRA_<ID>_ROLE_ARN), the provider's profile (AXIOM_INFRA_<ID>_PROFILE), \
     AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY, web identity (AWS_ROLE_ARN), the selected profile (AWS_PROFILE or default, including SSO), \
     container credentials, instance metadata";
const GOOGLE_SOURCES: &str = "GOOGLE_APPLICATION_CREDENTIALS, gcloud's application default credentials, the metadata server";

/// Resolve the credential of provider `provider` (of `kind`) through the
/// DC8-3 chain. No network; nothing printed.
pub fn resolve(provider: &str, kind: ProviderKind, env: &LiveEnv) -> Result<Resolved, Fail> {
    let lookup = |k: &str| env.get(k);
    match kind {
        ProviderKind::Aws => {
            let options = AwsChainOptions::for_provider(provider, lookup);
            let r = AwsIdentity::resolve(lookup, &options).map_err(|e| {
                Fail::new(CREDENTIALS, format!("provider {provider}: {}; tried {AWS_SOURCES}", redact(&e.to_string(), env)))
            })?;
            let source = match &r.profile {
                Some(p) => format!("{} (profile {p})", r.provenance),
                None => r.provenance.to_string(),
            };
            Ok(Resolved { provider: provider.to_owned(), identity: Identity::Aws(r.identity), provenance: r.provenance, source })
        }
        ProviderKind::Gcp => {
            let r = GoogleIdentity::resolve(lookup, &GoogleChainOptions::default()).map_err(|e| {
                Fail::new(CREDENTIALS, format!("provider {provider}: {}; tried {GOOGLE_SOURCES}", redact(&e.to_string(), env)))
            })?;
            Ok(Resolved { provider: provider.to_owned(), identity: Identity::Google(r.identity), provenance: r.provenance, source: r.provenance.to_string() })
        }
        other => Err(Fail::new("AXINFRA_PROVIDER_UNBOUND", format!("provider `{provider}` ({other}) has no live driver in this build"))),
    }
}

// ---------------------------------------------------------------------------
// Account guard

/// Where the account guard sends its two calls. Production always uses the
/// public endpoints; only tests in this crate point them at a fake server.
#[derive(Clone, Debug, Default)]
pub struct GuardEndpoints {
    sts: Option<String>,
    resource_manager: Option<String>,
}

impl GuardEndpoints {
    /// The providers' public endpoints.
    pub fn public() -> Self {
        Self::default()
    }

    /// One loopback fake for both calls (tests).
    #[cfg(test)]
    pub fn fake(url: &str) -> Self {
        assert!(url.starts_with("http://127.0.0.1:"), "a fake guard endpoint is on loopback");
        Self { sts: Some(url.to_owned()), resource_manager: Some(url.to_owned()) }
    }
}

/// Refresh `signer`'s credential if due, sending through `transport`.
pub fn refresh(signer: &dyn Signer, transport: &dyn Transport, provider: &str, env: &LiveEnv) -> Result<(), Fail> {
    let Some(flow) = signer.refresh(SystemTime::now()) else { return Ok(()) };
    infra_signers::drive_refresh(flow, |req| transport.send(req).map_err(|e| e.message)).map_err(|e| {
        Fail::new(CREDENTIALS, format!("provider {provider}: the credential could not be obtained: {}", redact(&e.to_string(), env)))
    })
}

/// DC8-2: check `cred` against the environment before anything reads state.
/// AWS: STS `GetCallerIdentity`, whose account must equal `expected`
/// (the provider's `account`). GCP: `projects.get` on `expected` (the
/// provider's `project`); 403, 404 or another `projectId` fail.
///
/// Returns the caller's principal when the check reveals it (AWS: the
/// caller ARN, an assumed role written as its role ARN), so an approval
/// signed by the same principal is refused in CI (DC8-13).
pub fn account_guard(
    cred: &Resolved,
    environment: &str,
    expected: &str,
    region: &str,
    endpoints: &GuardEndpoints,
    transport: &dyn Transport,
    env: &LiveEnv,
) -> Result<Option<String>, Fail> {
    let p = &cred.provider;
    match &cred.identity {
        Identity::Aws(identity) => {
            let signer = AwsSigner::new(identity.clone(), SigningSettings::new("sts", region));
            refresh(&signer, transport, p, env)?;
            let endpoint = endpoints.sts.clone().unwrap_or_else(|| infra_signers::aws::protocols::regional_endpoint("sts", region));
            let mut req = infra_signers::aws::protocols::query_request(&endpoint, "GetCallerIdentity", "2011-06-15", &[])
                .map_err(|e| Fail::new(CREDENTIALS, format!("provider {p}: {}", redact(&e.to_string(), env))))?;
            signer
                .sign_request(&mut req, SystemTime::now())
                .map_err(|e| Fail::new(CREDENTIALS, format!("provider {p}: {}", redact(&e.to_string(), env))))?;
            let resp = transport.send(req).map_err(|e| Fail::new(CREDENTIALS, format!("provider {p}: STS is unreachable: {}", redact(&e.message, env))))?;
            let body = String::from_utf8_lossy(resp.body());
            if !resp.status().is_success() {
                let code = xml_text(&body, "Code").unwrap_or_else(|| format!("HTTP {}", resp.status().as_u16()));
                return Err(Fail::new(CREDENTIALS, format!("provider {p}: STS refused the credential ({}); log in again", redact(&code, env))));
            }
            let account = xml_text(&body, "Account").filter(|a| a.len() == 12 && a.bytes().all(|b| b.is_ascii_digit())).ok_or_else(|| {
                Fail::new(CREDENTIALS, format!("provider {p}: STS GetCallerIdentity returned no account"))
            })?;
            if account != expected {
                return Err(Fail::new(
                    ACCOUNT_MISMATCH,
                    format!("provider {p}: the credential is for AWS account {account}, but `{environment}` declares account {expected}"),
                ));
            }
            Ok(xml_text(&body, "Arn").map(|arn| principal_of(&arn)))
        }
        Identity::Google(identity) => {
            let signer = GoogleSigner::new(identity.clone(), [scopes::CLOUD_PLATFORM]);
            refresh(&signer, transport, p, env)?;
            let base = endpoints.resource_manager.clone().unwrap_or_else(|| "https://cloudresourcemanager.googleapis.com".to_owned());
            let valid = !expected.is_empty() && expected.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
            if !valid {
                return Err(Fail::new(ACCOUNT_MISMATCH, format!("provider {p}: `{environment}` declares no usable project (`{expected}`)")));
            }
            let mut req = http1::Request::get(format!("{base}/v3/projects/{expected}"))
                .body(Vec::new())
                .map_err(|e| Fail::new(CREDENTIALS, format!("provider {p}: {e}")))?;
            signer
                .sign_request(&mut req, SystemTime::now())
                .map_err(|e| Fail::new(CREDENTIALS, format!("provider {p}: {}", redact(&e.to_string(), env))))?;
            let resp = transport
                .send(req)
                .map_err(|e| Fail::new(CREDENTIALS, format!("provider {p}: Resource Manager is unreachable: {}", redact(&e.message, env))))?;
            match resp.status().as_u16() {
                200 => {}
                401 => return Err(Fail::new(CREDENTIALS, format!("provider {p}: Google refused the credential (401); run `gcloud auth application-default login` again"))),
                s @ (403 | 404) => {
                    return Err(Fail::new(
                        ACCOUNT_MISMATCH,
                        format!("provider {p}: the credential cannot read project {expected}, which `{environment}` declares (HTTP {s}); check the selected credential"),
                    ));
                }
                s => return Err(Fail::new(CREDENTIALS, format!("provider {p}: projects.get failed (HTTP {s})"))),
            }
            let v: serde_json::Value = serde_json::from_slice(resp.body()).unwrap_or(serde_json::Value::Null);
            let got = v.get("projectId").and_then(serde_json::Value::as_str).unwrap_or("");
            if got != expected {
                return Err(Fail::new(
                    ACCOUNT_MISMATCH,
                    format!("provider {p}: the credential reached project `{got}`, but `{environment}` declares project {expected}"),
                ));
            }
            // projects.get does not name the caller.
            Ok(None)
        }
    }
}

/// A principal in the form approvals compare: an STS assumed-role session
/// (`arn:aws:sts::<acct>:assumed-role/<role>/<session>`) and a role ARN with
/// a path both become `arn:aws:iam::<acct>:role/<role>`; anything else is
/// kept as it is.
pub fn principal_of(arn: &str) -> String {
    let parts: Vec<&str> = arn.splitn(6, ':').collect();
    if let [arn_, partition, service, _, account, resource] = parts.as_slice() {
        if *arn_ == "arn" {
            if *service == "sts" {
                if let Some(rest) = resource.strip_prefix("assumed-role/") {
                    let role = rest.split('/').next().unwrap_or(rest);
                    return format!("arn:{partition}:iam::{account}:role/{role}");
                }
            }
            if *service == "iam" {
                if let Some(rest) = resource.strip_prefix("role/") {
                    let role = rest.rsplit('/').next().unwrap_or(rest);
                    return format!("arn:{partition}:iam::{account}:role/{role}");
                }
            }
        }
    }
    arn.to_owned()
}

/// The text of the first `<tag>…</tag>` in `xml`.
fn xml_text(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&format!("</{tag}>"))? + start;
    Some(xml[start..end].trim().to_owned())
}

// ---------------------------------------------------------------------------
// Redaction

/// Variables whose values are credentials.
const SECRET_VARS: &[&str] = &[
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN",
    "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
];

/// Remove anything credential-shaped from `text`: the values of
/// [`SECRET_VARS`], AWS access key ids (`AKIA…`, `ASIA…`) and Google access
/// tokens (`ya29.…`).
pub fn redact(text: &str, env: &LiveEnv) -> String {
    let mut out = text.to_owned();
    for name in SECRET_VARS {
        if let Some(v) = env.get(name).filter(|v| v.len() >= 4) {
            out = out.replace(&v, "<redacted>");
        }
    }
    let mut result = String::with_capacity(out.len());
    let mut rest = out.as_str();
    while !rest.is_empty() {
        let hit = ["AKIA", "ASIA", "ya29."].iter().filter_map(|p| rest.find(p).map(|i| (i, *p))).min_by_key(|(i, _)| *i);
        let Some((i, prefix)) = hit else {
            result.push_str(rest);
            break;
        };
        result.push_str(&rest[..i]);
        let tail = &rest[i + prefix.len()..];
        let len = tail.find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')).unwrap_or(tail.len());
        if prefix != "ya29." && len < 12 {
            // Too short to be a key id: keep the text.
            result.push_str(prefix);
            rest = tail;
            continue;
        }
        result.push_str("<redacted>");
        rest = &tail[len..];
    }
    result
}

#[cfg(test)]
pub(crate) mod fake {
    //! A tiny loopback HTTP server for tests: canned replies by path prefix,
    //! every request recorded. Runs on its own thread (the transport under
    //! test is synchronous).
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// One recorded request: method, path and query, headers, body.
    #[derive(Clone, Debug)]
    pub struct Seen {
        pub method: String,
        pub target: String,
        pub headers: String,
        pub body: String,
    }

    /// A route: requests whose target contains `prefix` (and whose body
    /// contains `body`, when set) get `status` and `reply`.
    #[derive(Clone)]
    pub struct Route {
        pub prefix: String,
        pub body: Option<String>,
        pub status: u16,
        pub reply: String,
    }

    pub fn route(prefix: &str, body: Option<&str>, status: u16, reply: &str) -> Route {
        Route { prefix: prefix.into(), body: body.map(Into::into), status, reply: reply.into() }
    }

    pub struct Server {
        pub url: String,
        pub seen: Arc<Mutex<Vec<Seen>>>,
    }

    impl Server {
        pub fn start(routes: Vec<Route>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let seen = Arc::new(Mutex::new(Vec::new()));
            let log = seen.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut s) = stream else { continue };
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let header_end = loop {
                        let Ok(n) = s.read(&mut chunk) else { break None };
                        if n == 0 {
                            break None;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break Some(i + 4);
                        }
                    };
                    let Some(header_end) = header_end else { continue };
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let len = head
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                        .unwrap_or(0);
                    while buf.len() < header_end + len {
                        let Ok(n) = s.read(&mut chunk) else { break };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let body = String::from_utf8_lossy(&buf[header_end..]).to_string();
                    let mut first = head.lines().next().unwrap_or("").split(' ');
                    let method = first.next().unwrap_or("").to_owned();
                    let target = first.next().unwrap_or("").to_owned();
                    log.lock().unwrap().push(Seen { method, target: target.clone(), headers: head.clone(), body: body.clone() });
                    let r = routes
                        .iter()
                        .find(|r| target.contains(r.prefix.as_str()) && r.body.as_ref().is_none_or(|b| body.contains(b.as_str())))
                        .cloned()
                        .unwrap_or_else(|| route("/", None, 404, "{}"));
                    let reply = format!("HTTP/1.1 {} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", r.status, r.reply.len(), r.reply);
                    let _ = s.write_all(reply.as_bytes());
                }
            });
            Self { url, seen }
        }

        pub fn seen(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }
    }

    pub fn sts_identity(account: &str) -> String {
        format!(
            "<GetCallerIdentityResponse><GetCallerIdentityResult><Arn>arn:aws:iam::{account}:user/dev</Arn><UserId>X</UserId><Account>{account}</Account></GetCallerIdentityResult></GetCallerIdentityResponse>"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{route, sts_identity, Server};
    use super::*;
    use infra_signers::Federation;

    const SECRET: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
    const KEY_ID: &str = "AKIAIOSFODNN7EXAMPLE";

    fn transport() -> infra_state::ReqwestTransport {
        infra_state::ReqwestTransport::loopback_only().unwrap()
    }

    fn keys() -> Vec<(String, String)> {
        vec![("AWS_ACCESS_KEY_ID".into(), KEY_ID.into()), ("AWS_SECRET_ACCESS_KEY".into(), SECRET.into())]
    }

    /// A HOME with no AWS or gcloud files, so nothing on this machine is read.
    fn empty_home() -> (tempfile::TempDir, Vec<(String, String)>) {
        let home = tempfile::tempdir().unwrap();
        let h = home.path().display().to_string();
        let vars = vec![
            ("HOME".into(), h.clone()),
            ("AWS_CONFIG_FILE".into(), format!("{h}/aws-config")),
            ("AWS_SHARED_CREDENTIALS_FILE".into(), format!("{h}/aws-credentials")),
            ("CLOUDSDK_CONFIG".into(), format!("{h}/gcloud")),
            ("AWS_EC2_METADATA_DISABLED".into(), "true".into()),
        ];
        (home, vars)
    }

    fn env(base: &[(String, String)], extra: &[(&str, &str)]) -> LiveEnv {
        LiveEnv::from_pairs(base.iter().cloned().chain(extra.iter().map(|(k, v)| (k.to_string(), v.to_string()))))
    }

    /// C8-12: endpoint overrides are refused in a live environment, named but never quoted.
    #[test]
    fn endpoint_overrides_are_refused() {
        for var in ["AWS_ENDPOINT_URL", "AWS_ENDPOINT_URL_STS", "AWS_ENDPOINT_URL_S3", "AXIOM_INFRA_GCP_ENDPOINT", "STORAGE_EMULATOR_HOST"] {
            let e = LiveEnv::from_pairs([(var, "http://evil.example:4566")]);
            let f = refuse_endpoint_overrides(&e, "production").unwrap_err();
            assert_eq!(f.code, ENDPOINT_OVERRIDE, "{var}");
            assert!(f.message.contains(var) && !f.message.contains("evil.example"), "{}", f.message);
        }
        assert!(refuse_endpoint_overrides(&LiveEnv::from_pairs([("AWS_REGION", "eu-west-1"), ("AWS_ENDPOINT_URL", "")]), "production").is_ok());
    }

    /// C8-11: each AWS source is chosen in DC8-3 order, and the
    /// per-provider overrides win.
    #[test]
    fn aws_chain_order_and_overrides() {
        let (home, base) = empty_home();
        let h = home.path();
        std::fs::write(
            h.join("aws-credentials"),
            "[default]\naws_access_key_id = AKIADEFAULTDEFAULT01\naws_secret_access_key = d\n\n[other]\naws_access_key_id = AKIAOTHEROTHEROTH01\naws_secret_access_key = o\n",
        )
        .unwrap();
        std::fs::write(
            h.join("aws-config"),
            "[profile sso]\nsso_start_url = https://example.awsapps.com/start\nsso_region = us-east-1\nsso_account_id = 123456789012\nsso_role_name = Dev\nregion = us-east-1\n",
        )
        .unwrap();
        // Environment keys win over the default profile.
        let r = resolve("cloud", ProviderKind::Aws, &env(&base, &[("AWS_ACCESS_KEY_ID", KEY_ID), ("AWS_SECRET_ACCESS_KEY", SECRET)])).unwrap();
        assert_eq!(r.provenance, CredentialProvenance::Environment);
        // The provider's profile override wins over environment keys.
        let r = resolve(
            "cloud",
            ProviderKind::Aws,
            &env(&base, &[("AWS_ACCESS_KEY_ID", KEY_ID), ("AWS_SECRET_ACCESS_KEY", SECRET), ("AXIOM_INFRA_CLOUD_PROFILE", "other")]),
        )
        .unwrap();
        assert_eq!((r.provenance, r.source.as_str()), (CredentialProvenance::Profile, "profile (profile other)"));
        // ... and only for that provider: a second provider uses the keys.
        let r2 = resolve(
            "audit",
            ProviderKind::Aws,
            &env(&base, &[("AWS_ACCESS_KEY_ID", KEY_ID), ("AWS_SECRET_ACCESS_KEY", SECRET), ("AXIOM_INFRA_CLOUD_PROFILE", "other")]),
        )
        .unwrap();
        assert_eq!(r2.provenance, CredentialProvenance::Environment);
        // AWS_PROFILE naming an SSO profile.
        let r = resolve("cloud", ProviderKind::Aws, &env(&base, &[("AWS_PROFILE", "sso")])).unwrap();
        assert_eq!(r.provenance, CredentialProvenance::Sso);
        // Nothing else: the default profile.
        let r = resolve("cloud", ProviderKind::Aws, &env(&base, &[])).unwrap();
        assert_eq!((r.provenance, r.source.as_str()), (CredentialProvenance::Profile, "profile (profile default)"));
        // Container credentials when there are no files.
        std::fs::remove_file(h.join("aws-credentials")).unwrap();
        let r = resolve("cloud", ProviderKind::Aws, &env(&base, &[("AWS_CONTAINER_CREDENTIALS_FULL_URI", "http://127.0.0.1:9/creds")])).unwrap();
        assert_eq!(r.provenance, CredentialProvenance::Metadata);
        // A CI role outside GitHub Actions is an error, never a fallback.
        let f = resolve("cloud", ProviderKind::Aws, &env(&base, &[("AXIOM_INFRA_CLOUD_ROLE_ARN", "arn:aws:iam::123456789012:role/ci"), ("AWS_ACCESS_KEY_ID", KEY_ID), ("AWS_SECRET_ACCESS_KEY", SECRET)]))
            .unwrap_err();
        assert_eq!(f.code, CREDENTIALS);
        assert!(!f.message.contains(SECRET) && !f.message.contains(KEY_ID), "{}", f.message);
        // No source at all: the sources are named.
        let f = resolve("cloud", ProviderKind::Aws, &env(&base, &[])).unwrap_err();
        assert_eq!(f.code, CREDENTIALS);
        assert!(f.message.contains("provider cloud") && f.message.contains("AWS_PROFILE"), "{}", f.message);
    }

    /// C8-11: GitHub Actions OIDC → AssumeRoleWithWebIdentity on a fake STS,
    /// then the guard's GetCallerIdentity; the identity is federated.
    #[test]
    fn github_actions_role_through_fake_sts() {
        let (_home, base) = empty_home();
        let creds = "<AssumeRoleWithWebIdentityResponse><AssumeRoleWithWebIdentityResult><Credentials><AccessKeyId>ASIAFAKEFAKEFAKE0001</AccessKeyId>\
            <SecretAccessKey>s3cr3t-fake</SecretAccessKey><SessionToken>tok-fake</SessionToken><Expiration>2099-01-01T00:00:00Z</Expiration>\
            </Credentials></AssumeRoleWithWebIdentityResult></AssumeRoleWithWebIdentityResponse>";
        let server = Server::start(vec![
            route("/oidc", None, 200, r#"{"value":"header.payload.sig"}"#),
            route("/", Some("Action=AssumeRoleWithWebIdentity"), 200, creds),
            route("/", Some("Action=GetCallerIdentity"), 200, &sts_identity("123456789012")),
        ]);
        let oidc = format!("{}/oidc?x=1", server.url);
        let e = env(
            &base,
            &[
                ("AXIOM_INFRA_CLOUD_ROLE_ARN", "arn:aws:iam::123456789012:role/ci"),
                ("ACTIONS_ID_TOKEN_REQUEST_URL", &oidc),
                ("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "gh-request-token-value"),
                ("AWS_ENDPOINT_URL_STS", &server.url),
            ],
        );
        let r = resolve("cloud", ProviderKind::Aws, &e).unwrap();
        assert_eq!(r.provenance, CredentialProvenance::Federated(Federation::GithubActions));
        assert!(r.provenance.is_federated());
        let principal = account_guard(&r, "production", "123456789012", "eu-west-1", &GuardEndpoints::fake(&server.url), &transport(), &e).unwrap();
        assert_eq!(principal.as_deref(), Some("arn:aws:iam::123456789012:user/dev"), "the guard names the caller");
        let seen = server.seen();
        assert!(seen.iter().any(|s| s.target.starts_with("/oidc")), "{seen:?}");
        assert!(seen.iter().any(|s| s.body.contains("AssumeRoleWithWebIdentity")), "{seen:?}");
        let gci = seen.iter().find(|s| s.body.contains("GetCallerIdentity")).unwrap();
        assert!(gci.headers.to_ascii_lowercase().contains("authorization: aws4-hmac-sha256 credential=asiafakefakefake0001"), "{}", gci.headers);
    }

    /// C8-11: container credentials from a fake container endpoint, then STS.
    #[test]
    fn container_credentials_through_fake_endpoint() {
        let (_home, base) = empty_home();
        let server = Server::start(vec![
            route(
                "/creds",
                None,
                200,
                r#"{"AccessKeyId":"ASIACONTAINERCONT001","SecretAccessKey":"c","Token":"t","Expiration":"2099-01-01T00:00:00Z"}"#,
            ),
            route("/", Some("Action=GetCallerIdentity"), 200, &sts_identity("123456789012")),
        ]);
        let uri = format!("{}/creds", server.url);
        let e = env(&base, &[("AWS_CONTAINER_CREDENTIALS_FULL_URI", &uri)]);
        let r = resolve("cloud", ProviderKind::Aws, &e).unwrap();
        assert_eq!(r.provenance, CredentialProvenance::Metadata);
        account_guard(&r, "production", "123456789012", "eu-west-1", &GuardEndpoints::fake(&server.url), &transport(), &e).unwrap();
        assert!(server.seen().iter().any(|s| s.target.starts_with("/creds")));
    }

    /// C8-11 and DC8-2: the guard compares the STS account; a mismatch and a
    /// refused key are distinct codes, and no error text holds a credential.
    #[test]
    fn aws_guard_mismatch_and_redaction() {
        let (_home, base) = empty_home();
        let e = LiveEnv::from_pairs(base.iter().cloned().chain(keys()));
        let server = Server::start(vec![route("/", Some("GetCallerIdentity"), 200, &sts_identity("210987654321"))]);
        let r = resolve("cloud", ProviderKind::Aws, &e).unwrap();
        let f = account_guard(&r, "production", "123456789012", "eu-west-1", &GuardEndpoints::fake(&server.url), &transport(), &e).unwrap_err();
        assert_eq!(f.code, ACCOUNT_MISMATCH);
        assert_eq!(f.message, "provider cloud: the credential is for AWS account 210987654321, but `production` declares account 123456789012");
        // A refusal that echoes the key back is redacted.
        let echo = format!("<ErrorResponse><Error><Code>InvalidClientTokenId {KEY_ID} {SECRET}</Code></Error></ErrorResponse>");
        let bad = Server::start(vec![route("/", None, 403, &echo)]);
        let f = account_guard(&r, "production", "123456789012", "eu-west-1", &GuardEndpoints::fake(&bad.url), &transport(), &e).unwrap_err();
        assert_eq!(f.code, CREDENTIALS);
        assert!(!f.message.contains(SECRET) && !f.message.contains(KEY_ID) && f.message.contains("InvalidClientTokenId"), "{}", f.message);
    }

    /// C8-11: Google sources in order (credential file, then gcloud's ADC,
    /// then metadata), the guard's projects.get through a fake token
    /// endpoint and a fake Resource Manager.
    #[test]
    fn google_chain_order_and_guard() {
        let (home, base) = empty_home();
        let server = Server::start(vec![
            route("/token", None, 200, r#"{"access_token":"ya29.fakefakefake","expires_in":3600,"token_type":"Bearer"}"#),
            route("/computeMetadata/", None, 200, r#"{"access_token":"ya29.metadatafake","expires_in":3600,"token_type":"Bearer"}"#),
            route("/v3/projects/shop-prod-41", None, 200, r#"{"name":"projects/1234","projectId":"shop-prod-41"}"#),
            route("/v3/projects/other-proj-1", None, 403, r#"{"error":{"code":403}}"#),
        ]);
        let user = format!(
            r#"{{"type":"authorized_user","client_id":"c.apps.googleusercontent.com","client_secret":"cs-secret","refresh_token":"1//refresh-secret","token_uri":"{}/token"}}"#,
            server.url
        );
        let gac = home.path().join("gac.json");
        std::fs::write(&gac, &user).unwrap();
        std::fs::create_dir_all(home.path().join("gcloud")).unwrap();
        std::fs::write(home.path().join("gcloud/application_default_credentials.json"), r#"{"type":"service_account"}"#).unwrap();
        let gac_s = gac.display().to_string();
        // GOOGLE_APPLICATION_CREDENTIALS wins over a (broken) ADC file.
        let e = env(&base, &[("GOOGLE_APPLICATION_CREDENTIALS", &gac_s)]);
        let r = resolve("google", ProviderKind::Gcp, &e).unwrap();
        assert_eq!(r.provenance, CredentialProvenance::UserCredentials);
        account_guard(&r, "production", "shop-prod-41", "europe-west1", &GuardEndpoints::fake(&server.url), &transport(), &e).unwrap();
        let f = account_guard(&r, "production", "other-proj-1", "europe-west1", &GuardEndpoints::fake(&server.url), &transport(), &e).unwrap_err();
        assert_eq!(f.code, ACCOUNT_MISMATCH, "{}", f.message);
        // The ADC file is next.
        std::fs::write(home.path().join("gcloud/application_default_credentials.json"), &user).unwrap();
        let r = resolve("google", ProviderKind::Gcp, &env(&base, &[])).unwrap();
        assert_eq!(r.provenance, CredentialProvenance::UserCredentials);
        // Then the metadata server.
        std::fs::remove_file(home.path().join("gcloud/application_default_credentials.json")).unwrap();
        let host = server.url.trim_start_matches("http://").to_owned();
        let e = env(&base, &[("GCE_METADATA_HOST", &host)]);
        let r = resolve("google", ProviderKind::Gcp, &e).unwrap();
        assert_eq!(r.provenance, CredentialProvenance::Metadata);
        account_guard(&r, "production", "shop-prod-41", "europe-west1", &GuardEndpoints::fake(&server.url), &transport(), &e).unwrap();
        // No error and no request text leaks the refresh token or a bearer token.
        for s in server.seen() {
            if s.target.starts_with("/v3/") {
                assert!(s.headers.contains("ya29."), "bearer sent to the fake");
            }
        }
        let bad = Server::start(vec![route("/token", None, 400, r#"{"error":"invalid_grant","error_description":"1//refresh-secret ya29.leak"}"#)]);
        let user_bad = user.replace(&server.url, &bad.url);
        std::fs::write(&gac, &user_bad).unwrap();
        let e = env(&base, &[("GOOGLE_APPLICATION_CREDENTIALS", &gac_s)]);
        let r = resolve("google", ProviderKind::Gcp, &e).unwrap();
        let f = account_guard(&r, "production", "shop-prod-41", "europe-west1", &GuardEndpoints::fake(&bad.url), &transport(), &e).unwrap_err();
        assert_eq!(f.code, CREDENTIALS);
        assert!(!f.message.contains("ya29.leak") && !f.message.contains("cs-secret"), "{}", f.message);
    }

    #[test]
    fn redaction_patterns() {
        let e = LiveEnv::from_pairs(keys());
        let text = format!("a {KEY_ID} b {SECRET} c ya29.a0AfH6SM-x_y d ASIA1 AKIAIOSFODNN7EXAMPLF");
        let r = redact(&text, &e);
        assert_eq!(r, "a <redacted> b <redacted> c <redacted> d ASIA1 <redacted>");
    }

    /// Approvals compare principals: an assumed-role session and a role
    /// ARN with a path are the same role.
    #[test]
    fn principals_normalise_assumed_roles() {
        assert_eq!(principal_of("arn:aws:sts::123456789012:assumed-role/deployer/axc-1"), "arn:aws:iam::123456789012:role/deployer");
        assert_eq!(principal_of("arn:aws:iam::123456789012:role/ci/deployer"), "arn:aws:iam::123456789012:role/deployer");
        assert_eq!(principal_of("arn:aws:iam::123456789012:user/dev"), "arn:aws:iam::123456789012:user/dev");
        assert_eq!(principal_of("user:alice@example.com"), "user:alice@example.com");
    }
}
