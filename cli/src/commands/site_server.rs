//! The sandbox's local site server (IF10 CLI10-B; DC10-21, contract §3.5):
//! sandbox class `substituted` by `localSiteServer` for `site` rows on `aws`
//! and `gcp` in emulated environments. CloudFront, the load balancer,
//! caching and invalidation are not exercised.
//!
//! **Bundle check.** The server serves exactly the content the engine
//! applied: at start it hashes the frontend's built folder
//! ([`super::infra_engine::content_sha256`], the sorted manifest digest the
//! release hands the engine) and refuses (`AXINFRA_SITE_CONTENT_STALE`) when
//! it differs from the digest the site's state row holds (`bundleSha256`,
//! else `contentSha256`). It keeps each file's SHA-256 from that manifest,
//! and every request re-hashes the file it serves: a file changed, added or
//! removed since the check answers `409` with the same code instead of
//! serving content no apply recorded. `axiom infra apply` (or `axiom run`)
//! records the new content and the next start serves it.
//!
//! **Serving.** Loopback only, `GET`/`HEAD`. `/` and folders serve their
//! `index.html`; with `spa` an unknown path without an extension serves the
//! root `index.html` (as SITE-AWS/SITE-GCP do); otherwise `404`. Paths
//! that escape the folder are refused.
use super::infra_engine::Fail;
use axum::{
    body::Body,
    extract::State,
    http::{header, Method, Request, StatusCode},
    response::{IntoResponse, Response},
    Router,
};
use sha2::Digest;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// The refusal code of a site whose built folder differs from the applied one.
pub const STALE: &str = "AXINFRA_SITE_CONTENT_STALE";
/// The sandbox stand-in id of the site class (infra-sandbox `classes`).
pub const STAND_IN: &str = "localSiteServer";
/// The fidelity note of every substituted site (contract §3.5).
pub const FIDELITY_NOTE: &str = "Served by a local static server; CloudFront or the load balancer, caching and invalidation were not exercised.";

/// What a site server serves.
#[derive(Clone, Debug)]
pub struct SiteSpec {
    /// `site.<name>`.
    pub resource: String,
    /// The frontend's built folder.
    pub dir: PathBuf,
    /// The applied digest (state row `bundleSha256` / `contentSha256`).
    pub expected: String,
    /// Single-page application fallback.
    pub spa: bool,
    /// Loopback port (0: any).
    pub port: u16,
}

struct Served {
    dir: PathBuf,
    /// Relative path → SHA-256 (hex) at start.
    files: BTreeMap<String, String>,
    spa: bool,
}

/// A running site server; it stops when dropped.
pub struct LocalSiteServer {
    resource: String,
    addr: SocketAddr,
    digest: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for LocalSiteServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The per-file manifest and its digest (identical to `content_sha256`).
pub fn manifest(dir: &Path) -> std::result::Result<(BTreeMap<String, String>, String), Fail> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) -> std::result::Result<(), Fail> {
        let io = |e: std::io::Error| Fail::new("AXINFRA_CLI", format!("read {}: {e}", dir.display()));
        for entry in std::fs::read_dir(dir).map_err(io)? {
            let entry = entry.map_err(io)?;
            let path = entry.path();
            let ty = entry.file_type().map_err(io)?;
            if ty.is_symlink() {
                return Err(Fail::new("AXINFRA_CLI", format!("{}: a site's built output may not contain symbolic links", path.display())));
            }
            if ty.is_dir() {
                walk(root, &path, out)?;
            } else if ty.is_file() {
                let bytes = std::fs::read(&path).map_err(io)?;
                let rel = path.strip_prefix(root).unwrap_or(&path).components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/");
                out.insert(rel, hex::encode(sha2::Sha256::digest(&bytes)));
            }
        }
        Ok(())
    }
    let mut files = BTreeMap::new();
    walk(dir, dir, &mut files)?;
    let text: String = files.iter().map(|(path, sha)| format!("{sha}  {path}\n")).collect();
    Ok((files, hex::encode(sha2::Sha256::digest(text.as_bytes()))))
}

/// `sha256:<hex>` or `<hex>` → `<hex>`.
fn bare(d: &str) -> &str {
    d.strip_prefix("sha256:").unwrap_or(d)
}

impl LocalSiteServer {
    /// Check the folder against the applied digest, then serve it on
    /// `127.0.0.1:<port>`.
    pub async fn start(spec: SiteSpec) -> std::result::Result<Self, Fail> {
        let (files, digest) = manifest(&spec.dir)?;
        if bare(&spec.expected) != digest {
            return Err(Fail::new(
                STALE,
                format!(
                    "{}: the built folder {} (sha256:{digest}) is not the content the last apply recorded ({}); run `axiom infra apply` to publish it",
                    spec.resource,
                    spec.dir.display(),
                    spec.expected
                ),
            ));
        }
        let listener = match tokio::net::TcpListener::bind(("127.0.0.1", spec.port)).await {
            Ok(l) => l,
            Err(_) if spec.port != 0 => tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", e.to_string()))?,
            Err(e) => return Err(Fail::new("AXINFRA_SANDBOX_IO", e.to_string())),
        };
        let addr = listener.local_addr().map_err(|e| Fail::new("AXINFRA_SANDBOX_IO", e.to_string()))?;
        let state = Arc::new(Served { dir: spec.dir.clone(), files, spa: spec.spa });
        let app = Router::new().fallback(serve).with_state(state);
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self { resource: spec.resource, addr, digest, task })
    }

    /// `http://127.0.0.1:<port>`.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The bound port.
    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// `site.<name>`.
    pub fn resource(&self) -> &str {
        &self.resource
    }

    /// The served digest (`sha256:<hex>`).
    pub fn digest(&self) -> String {
        format!("sha256:{}", self.digest)
    }
}

fn refuse(status: StatusCode, code: &str, message: &str) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json")], serde_json::json!({"code": code, "message": message}).to_string()).into_response()
}

/// The relative file a request path names, or `None` when it escapes.
fn relative(path: &str) -> Option<String> {
    let decoded = percent_decode(path)?;
    let mut parts = Vec::new();
    for c in Path::new(decoded.trim_start_matches('/')).components() {
        match c {
            Component::Normal(p) => parts.push(p.to_str()?.to_owned()),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let h = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let text = String::from_utf8(out).ok()?;
    (!text.contains('\0')).then_some(text)
}

async fn serve(State(s): State<Arc<Served>>, req: Request<Body>) -> Response {
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return refuse(StatusCode::METHOD_NOT_ALLOWED, "AXINFRA_SITE_METHOD", "the local site server serves GET and HEAD only");
    }
    let Some(rel) = relative(req.uri().path()) else {
        return refuse(StatusCode::BAD_REQUEST, "AXINFRA_SITE_PATH", "the path leaves the site folder");
    };
    let mut candidates = Vec::new();
    if rel.is_empty() {
        candidates.push("index.html".to_owned());
    } else {
        candidates.push(rel.clone());
        candidates.push(format!("{rel}/index.html"));
    }
    let last = rel.rsplit('/').next().unwrap_or("");
    if s.spa && !last.contains('.') {
        candidates.push("index.html".to_owned());
    }
    let Some(file) = candidates.into_iter().find(|c| s.files.contains_key(c) || s.dir.join(c).is_file()) else {
        return refuse(StatusCode::NOT_FOUND, "AXINFRA_SITE_NOT_FOUND", "no such file in the site");
    };
    let path = s.dir.join(&file);
    let Some(expected) = s.files.get(&file) else {
        return refuse(StatusCode::CONFLICT, STALE, "this file was added after the last apply; run `axiom infra apply`");
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return refuse(StatusCode::CONFLICT, STALE, "this file was removed after the last apply; run `axiom infra apply`");
    };
    if &hex::encode(sha2::Sha256::digest(&bytes)) != expected {
        return refuse(StatusCode::CONFLICT, STALE, "this file changed after the last apply; run `axiom infra apply`");
    }
    let mime = mime_guess::from_path(&path).first_or_octet_stream();
    let body = if req.method() == Method::HEAD { Body::empty() } else { Body::from(bytes) };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime.as_ref())
        .header("x-axiom-site-file-sha256", expected.as_str())
        .body(body)
        .unwrap_or_else(|_| refuse(StatusCode::INTERNAL_SERVER_ERROR, "AXINFRA_SITE_IO", "response"))
}

/// The site rows of `env` with what they serve: built folder, applied
/// digest, `spa`, recorded port. A site whose frontend has no built folder
/// or whose row holds no digest is listed in the second vector, with why.
pub(super) type SiteSpecList = (Vec<SiteSpec>, Vec<(String, String)>);

pub(super) fn site_specs(p: &super::infra_engine::Project, env: &str) -> std::result::Result<SiteSpecList, Fail> {
    use infra_engine::StateStore;
    use infra_model::value::TypedValue;
    use infra_model::ProviderKind;
    let plan = p.plan();
    let env_key = infra_model::identity::environment_key(env, None);
    let state = p.store()?.read(&env_key).map_err(|e| -> Fail { e.into() })?;
    let mut specs = Vec::new();
    let mut skipped = Vec::new();
    for res in plan.resources.iter().filter(|r| r.kind == infra_model::ResourceKind::Site) {
        if !matches!(plan.provider(&res.provider).map(|x| x.kind), Some(ProviderKind::Aws | ProviderKind::Gcp)) {
            continue;
        }
        let Some(row) = state.as_ref().and_then(|s| s.row(&res.id)) else {
            skipped.push((res.id.clone(), "not applied yet".to_owned()));
            continue;
        };
        let prop = |n: &str| row.properties.iter().find(|x| x.name == n).map(|x| &x.value);
        let attr = |n: &str| row.attributes.iter().find(|x| x.name == n).map(|x| &x.value);
        let expected = match prop("bundleSha256").or_else(|| prop(infra_engine::derived::SITE_CONTENT)) {
            Some(TypedValue::String(d)) if !d.is_empty() => d.clone(),
            _ => {
                skipped.push((res.id.clone(), "the applied row holds no content digest (build the frontend, then apply)".to_owned()));
                continue;
            }
        };
        let Some(TypedValue::String(alias)) = res.property("frontend") else {
            skipped.push((res.id.clone(), "no `frontend` project".to_owned()));
            continue;
        };
        let Some(reference) = p.infra().manifest.projects.get(alias) else {
            skipped.push((res.id.clone(), format!("frontend `{alias}` is not a [projects] entry")));
            continue;
        };
        let Ok(dir) = super::deploy_bundle::default_frontend_dir(&p.root().join(&reference.path)) else {
            skipped.push((res.id.clone(), format!("frontend `{alias}` has no built folder (dist/, build/ or out/)")));
            continue;
        };
        let port = match attr("port") {
            Some(TypedValue::Int(n)) => n.parse().unwrap_or(0),
            _ => 0,
        };
        let spa = !matches!(prop("spa"), Some(TypedValue::Bool(false)));
        specs.push(SiteSpec { resource: res.id.clone(), dir, expected, spa, port });
    }
    Ok((specs, skipped))
}

/// Start the site servers of `env` (none: nothing starts). A stale folder
/// refuses that site only, with [`STALE`], printed on stderr.
pub async fn start_sites(root: &Path, env: &str) -> std::result::Result<Vec<LocalSiteServer>, Fail> {
    let p = super::infra_engine::Project::load(root)?;
    let (specs, skipped) = site_specs(&p, env)?;
    for (id, why) in skipped {
        eprintln!("Site {id}: not served ({why})");
    }
    let mut out = Vec::new();
    for spec in specs {
        match LocalSiteServer::start(spec).await {
            Ok(s) => {
                eprintln!("Site {} ({STAND_IN}, {}): {}", s.resource(), s.digest(), s.url());
                out.push(s);
            }
            Err(f) => eprintln!("{}: {}", f.code, f.message),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn get(url: &str) -> (u16, String) {
        let r = reqwest::Client::builder().no_proxy().build().unwrap().get(url).send().await.unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    /// C10-20 (site part): the folder the apply recorded is served; a stale
    /// folder is refused at start and a file changed afterwards is refused
    /// per request; SPA fallback; no escape.
    #[tokio::test]
    async fn serves_only_the_applied_bundle() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<h1>shop</h1>").unwrap();
        std::fs::create_dir(dir.path().join("assets")).unwrap();
        std::fs::write(dir.path().join("assets/app.js"), "console.log(1)").unwrap();
        let digest = super::super::infra_engine::content_sha256(dir.path()).unwrap();
        let (_, mine) = manifest(dir.path()).unwrap();
        assert_eq!(mine, digest, "same digest as the release hand-off");
        let spec = |expected: &str| SiteSpec { resource: "site.web".into(), dir: dir.path().to_path_buf(), expected: expected.into(), spa: true, port: 0 };
        let stale = LocalSiteServer::start(spec("sha256:00")).await.err().unwrap();
        assert_eq!(stale.code, STALE);
        let s = LocalSiteServer::start(spec(&format!("sha256:{digest}"))).await.unwrap();
        assert_eq!(get(&format!("{}/", s.url())).await, (200, "<h1>shop</h1>".into()));
        assert_eq!(get(&format!("{}/assets/app.js", s.url())).await.0, 200);
        assert_eq!(get(&format!("{}/orders/42", s.url())).await, (200, "<h1>shop</h1>".into()), "spa fallback");
        assert_eq!(get(&format!("{}/missing.css", s.url())).await.0, 404);
        assert_eq!(get(&format!("{}/..%2f..%2fsecret", s.url())).await.0, 400);
        std::fs::write(dir.path().join("assets/app.js"), "console.log(2)").unwrap();
        let (status, body) = get(&format!("{}/assets/app.js", s.url())).await;
        assert_eq!(status, 409);
        assert!(body.contains(STALE), "{body}");
        std::fs::write(dir.path().join("new.html"), "x").unwrap();
        assert_eq!(get(&format!("{}/new.html", s.url())).await.0, 409);
    }
}
