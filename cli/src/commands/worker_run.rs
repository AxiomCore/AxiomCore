//! `axiom run` for a `workload(runtime: worker)` (IF13 DC13-18, unit CFCLI).
//!
//! The selected environment is emulated (the development session refuses a
//! live one, `AIN231`). Steps, all on loopback, with no account and no token:
//!
//! 1. the environment is provisioned like any `axiom run` (the local Workers
//!    class names R2, Queues, KV and D1; nothing starts);
//! 2. the link step writes `deployment.json` and `worker-bindings.json` with
//!    the Worker class;
//! 3. `server package --target cloudflare-workers-local --bindings
//!    worker-bindings.json` into `<backend>/.axiom/run/<workload>/<digest>/`
//!    (the digest of the four inputs: an unchanged backend reuses its
//!    verified release), then `verify-bundle`. `--runtime-source` stays
//!    required: the Worker core builds with Rust 1.93.0;
//! 4. `npm ci` of the pinned wrangler ([`WRANGLER_VERSION`]) against the
//!    lockfile compiled into the CLI, cached by the lockfile's digest;
//! 5. `wrangler dev --local --ip <loopback> --persist-to <workers-state>` in
//!    its own process group, supervised like the backend process: Ctrl-C or
//!    SIGTERM stops the whole group, and `axiom infra sandbox down` stops a
//!    group a killed `axiom run` left behind ([`stop_recorded`]).
//!
//! Only `wrangler dev --local` is ever run ([`guard_wrangler_args`]): never
//! `deploy`, `publish` or `login`.
use super::infra_link::{BackendBuilt, DevSession};
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// The pinned wrangler (axiom-runtime `WORKER_WRANGLER_VERSION`).
pub const WRANGLER_VERSION: &str = "4.132.0";
/// The only Worker target until hosted certification (DEFERRED-HOST).
pub const TARGET: &str = "cloudflare-workers-local";
/// The message the packager gives without a runtime source.
const RUNTIME_SOURCE_REQUIRED: &str = "Worker packaging requires --runtime-source pointing to the reviewed workspace root";
/// `<env dir>/workers-run.json`: the serving `wrangler dev` process group.
const RUN_RECORD: &str = "workers-run.json";
/// Set to `1` to let `npm ci` reach the registry (default: the npm cache).
pub const NPM_ONLINE_ENV: &str = "AXIOM_WORKERS_NPM_ONLINE";

const PACKAGE_JSON: &str = include_str!("worker_run/package.json");
const PACKAGE_LOCK: &str = include_str!("worker_run/package-lock.json");

static RUNTIME_SOURCE: OnceLock<PathBuf> = OnceLock::new();

/// `axiom run --runtime-source <dir>`: the reviewed workspace root holding
/// `axiom-runtime/server/worker-core`.
pub fn set_runtime_source(source: Option<PathBuf>) {
    if let Some(s) = source {
        let _ = RUNTIME_SOURCE.set(s);
    }
}

/// Refuse every wrangler command except `dev --local` (DC13-19, §6.4).
pub fn guard_wrangler_args(args: &[String]) -> Result<()> {
    let ok = args.first().map(String::as_str) == Some("dev")
        && args.iter().any(|a| a == "--local")
        && !args.iter().any(|a| matches!(a.as_str(), "deploy" | "publish" | "login" | "--remote"));
    ensure!(ok, "refusing wrangler {}: `axiom run` runs only `wrangler dev --local` on loopback", args.join(" "));
    Ok(())
}

fn loopback(host: &str) -> bool {
    host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn sha_hex(parts: &[&[u8]]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_be_bytes());
        h.update(p);
    }
    hex::encode(h.finalize())
}

/// Serve the session's Worker workload. `contract` and `plan` are the built
/// backend's `backend.axiom` and `backend.server.json`.
pub async fn run(session: &DevSession, backend: &BackendBuilt, contract: &Path, plan: &Path, host: &str, port: u16) -> Result<()> {
    let source = RUNTIME_SOURCE.get().cloned().ok_or_else(|| anyhow!("{RUNTIME_SOURCE_REQUIRED}"))?;
    ensure!(loopback(host), "AXINFRA_WORKER_LOOPBACK: a local Worker serves on a loopback address only (got {host}); `wrangler dev` runs with --ip 127.0.0.1");
    let infra_root = session.import.infra_root.clone();
    let env = session.environment.clone();
    // 1. The environment (DC4-10): local Workers rows, nothing started.
    super::run::provision_environment(&infra_root, &env).await?;
    // 2. The Worker link.
    session.check(backend)?;
    let (dir, values) = session.link_worker(backend)?;
    let deployment = dir.join("deployment.json");
    let bindings = dir.join(axiom_lib::infrastructure::link::worker_bindings::WORKER_BINDINGS_FILE);
    // 3. Package (reused when the inputs are unchanged) and verify.
    let read = |p: &Path| std::fs::read(p).with_context(|| format!("read {}", p.display()));
    let digest = sha_hex(&[&read(contract)?, &read(plan)?, &read(&deployment)?, &read(&bindings)?]);
    let release = backend.root.join(".axiom/run").join(session.workload_name()).join(&digest[..16]);
    let verified = if release.join("worker-release.json").is_file() {
        match axiom_server::worker_package::verify_bundle(&release) {
            Ok(v) => Some(v),
            Err(e) => {
                eprintln!("Worker release {} does not verify ({e:#}); packaging it again", release.display());
                std::fs::remove_dir_all(&release).with_context(|| format!("remove {}", release.display()))?;
                None
            }
        }
    } else {
        if release.exists() {
            std::fs::remove_dir_all(&release).with_context(|| format!("remove {}", release.display()))?;
        }
        None
    };
    let verified = match verified {
        Some(v) => {
            eprintln!("Worker release {} (reused, verified)", release.display());
            v
        }
        None => {
            if let Some(parent) = release.parent() {
                std::fs::create_dir_all(parent)?;
            }
            eprintln!("Packaging the Worker ({TARGET}, Rust 1.93.0 core) into {}", release.display());
            axiom_server::worker_package::package(contract, plan, &deployment, Some(&bindings), TARGET, &source, &release)?;
            let v = axiom_server::worker_package::verify_bundle(&release)?;
            eprintln!("Worker release verified: {}", release.display());
            v
        }
    };
    let _ = verified;
    // 4. The pinned wrangler.
    let wrangler = install_wrangler(&backend.root.join(".axiom/run/wrangler")).await?;
    // 5. wrangler dev --local, supervised.
    let state = super::infra_cloudflare::workers_state_dir(&infra_root, &env);
    std::fs::create_dir_all(&state)?;
    let home = backend.root.join(".axiom/run/wrangler-home");
    std::fs::create_dir_all(&home)?;
    let inspector = free_port()?;
    let mut args: Vec<String> = [
        "dev",
        "--local",
        "--ip",
        host,
        "--port",
        &port.to_string(),
        "--inspector-port",
        &inspector.to_string(),
        "--persist-to",
        &state.display().to_string(),
        "-c",
        "wrangler.json",
        "--show-interactive-dev-session=false",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    // The configuration values the Worker reads from `env[reference]` (W4).
    for (name, value) in &values {
        args.push("--var".into());
        args.push(format!("{name}:{value}"));
    }
    guard_wrangler_args(&args)?;
    let mut cmd = tokio::process::Command::new(&wrangler);
    cmd.current_dir(&release).args(&args).stdin(Stdio::null()).kill_on_drop(true);
    wrangler_env(&mut cmd, &home);
    cmd.process_group(0);
    let mut child = cmd.spawn().with_context(|| format!("start {}", wrangler.display()))?;
    let pgid = child.id().ok_or_else(|| anyhow!("wrangler dev exited at start"))?;
    let record = super::infra_link::environment_dir(&infra_root, &env, None).join(RUN_RECORD);
    let base = format!("http://{host}:{port}");
    std::fs::write(&record, serde_json::to_vec(&json!({"pgid": pgid, "url": base, "release": release, "wrangler": WRANGLER_VERSION}))?)?;
    let outcome = supervise(&mut child, pgid, &base).await;
    stop_group(pgid);
    let _ = child.wait().await;
    let _ = std::fs::remove_file(&record);
    outcome
}

async fn supervise(child: &mut tokio::process::Child, pgid: u32, base: &str) -> Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate())?;
    let ready = async {
        let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(5)).build()?;
        let until = Instant::now() + Duration::from_secs(120);
        loop {
            if client.get(base).send().await.is_ok() {
                return Ok::<(), anyhow::Error>(());
            }
            ensure!(Instant::now() < until, "wrangler dev did not answer at {base} within 120 s");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    };
    tokio::select! {
        r = ready => {
            r?;
            eprintln!("Worker serving at {base} (wrangler {WRANGLER_VERSION} dev --local, process group {pgid}); Ctrl-C stops it");
        }
        s = child.wait() => bail!("wrangler dev exited before serving ({})", s?),
        _ = tokio::signal::ctrl_c() => return Ok(()),
        _ = term.recv() => return Ok(()),
    }
    tokio::select! {
        s = child.wait() => {
            let s = s?;
            ensure!(s.success(), "wrangler dev stopped ({s})");
            Ok(())
        }
        _ = tokio::signal::ctrl_c() => Ok(()),
        _ = term.recv() => Ok(()),
    }
}

/// What keeps a local wrangler off the network: no metrics or error
/// reports (sparrow), no `cf.json` fetch (Miniflare's request.cf), no npm
/// update check (banner and compatibility-date hint; the registry is a
/// closed loopback port, so a check that still runs fails at once).
pub const OFFLINE_ENV: &[(&str, &str)] = &[
    ("WRANGLER_SEND_METRICS", "false"),
    ("WRANGLER_SEND_ERROR_REPORTS", "false"),
    ("DO_NOT_TRACK", "1"),
    ("CLOUDFLARE_CF_FETCH_ENABLED", "false"),
    ("WRANGLER_HIDE_BANNER", "true"),
    ("npm_config_registry", "http://127.0.0.1:9/"),
    ("NO_UPDATE_NOTIFIER", "1"),
];

/// No token, no account, no outbound call; wrangler's config in the run folder.
fn wrangler_env(cmd: &mut tokio::process::Command, home: &Path) {
    for k in ["CLOUDFLARE_API_TOKEN", "CLOUDFLARE_ACCOUNT_ID", "CF_API_TOKEN", "CF_ACCOUNT_ID", "CLOUDFLARE_API_KEY", "CLOUDFLARE_EMAIL"] {
        cmd.env_remove(k);
    }
    cmd.envs(OFFLINE_ENV.iter().copied());
    cmd.env("CI", "1")
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("WRANGLER_LOG_PATH", home.join("logs"))
        .env("NO_PROXY", "127.0.0.1,localhost");
}

/// `npm ci` of the compiled-in lockfile into `<cache>/<lock digest>`, once.
async fn install_wrangler(cache: &Path) -> Result<PathBuf> {
    let digest = sha_hex(&[PACKAGE_JSON.as_bytes(), PACKAGE_LOCK.as_bytes()]);
    let dir = cache.join(&digest[..16]);
    let bin = dir.join("node_modules/.bin/wrangler");
    if !bin.is_file() {
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("package.json"), PACKAGE_JSON)?;
        std::fs::write(dir.join("package-lock.json"), PACKAGE_LOCK)?;
        let mut ci = tokio::process::Command::new("npm");
        ci.current_dir(&dir).args(["ci", "--no-audit", "--no-fund"]);
        if std::env::var(NPM_ONLINE_ENV).ok().as_deref() != Some("1") {
            ci.arg("--offline");
        }
        eprintln!("Installing wrangler {WRANGLER_VERSION} (npm ci, pinned lockfile) into {}", dir.display());
        let out = ci.output().await.context("run npm ci (Node.js and npm are needed for a Worker workload)")?;
        if !out.status.success() {
            let _ = std::fs::remove_dir_all(&dir);
            bail!(
                "npm ci of wrangler {WRANGLER_VERSION} failed ({}); with no npm cache, set {NPM_ONLINE_ENV}=1 to fetch the pinned packages:\n{}",
                out.status,
                String::from_utf8_lossy(&out.stderr).lines().rev().take(15).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n")
            );
        }
    }
    let v = tokio::process::Command::new(&bin).arg("--version").envs(OFFLINE_ENV.iter().copied()).output().await?;
    let version = String::from_utf8_lossy(&v.stdout).trim().to_owned();
    ensure!(version.contains(WRANGLER_VERSION), "npm ci installed wrangler `{version}`, expected {WRANGLER_VERSION}");
    Ok(bin)
}

fn free_port() -> Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

fn group_alive(pgid: u32) -> bool {
    std::process::Command::new("kill").args(["-0", "--", &format!("-{pgid}")]).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

/// SIGTERM the group, then SIGKILL after 5 s.
fn stop_group(pgid: u32) {
    if pgid <= 1 || !group_alive(pgid) {
        return;
    }
    let _ = std::process::Command::new("kill").args(["-TERM", "--", &format!("-{pgid}")]).stderr(Stdio::null()).status();
    let until = Instant::now() + Duration::from_secs(5);
    while group_alive(pgid) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
    if group_alive(pgid) {
        let _ = std::process::Command::new("kill").args(["-KILL", "--", &format!("-{pgid}")]).stderr(Stdio::null()).status();
    }
}

/// Stop a `wrangler dev` group a killed `axiom run` left serving for `env`
/// (`axiom infra sandbox down`). Returns what was stopped.
pub fn stop_recorded(infra_root: &Path, env: &str) -> Vec<String> {
    let record = super::infra_link::environment_dir(infra_root, env, None).join(RUN_RECORD);
    let Ok(bytes) = std::fs::read(&record) else { return Vec::new() };
    let _ = std::fs::remove_file(&record);
    let Some(pgid) = serde_json::from_slice::<serde_json::Value>(&bytes).ok().and_then(|v| v["pgid"].as_u64()).and_then(|p| u32::try_from(p).ok()) else {
        return Vec::new();
    };
    if !group_alive(pgid) {
        return Vec::new();
    }
    stop_group(pgid);
    vec![format!("wrangler dev (process group {pgid})")]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn only_local_dev_is_allowed() {
        assert!(guard_wrangler_args(&a("dev --local --ip 127.0.0.1 --port 8080")).is_ok());
        for bad in ["deploy", "publish", "login", "dev --remote --local", "dev --ip 127.0.0.1", "r2 object put b/k --local"] {
            assert!(guard_wrangler_args(&a(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_embedded_lockfile_pins_wrangler() {
        let p: serde_json::Value = serde_json::from_str(PACKAGE_JSON).unwrap();
        let l: serde_json::Value = serde_json::from_str(PACKAGE_LOCK).unwrap();
        assert_eq!(p["devDependencies"]["wrangler"], WRANGLER_VERSION);
        assert_eq!(l["packages"]["node_modules/wrangler"]["version"], WRANGLER_VERSION);
        assert_eq!(WRANGLER_VERSION, axiom_lib::backend::WORKER_WRANGLER_VERSION);
    }

    /// C13-7 found wrangler `dev --local` opening HTTPS to Cloudflare and
    /// npm (cf.json, update check); these switches keep it on loopback.
    #[test]
    fn wrangler_runs_with_every_outbound_switch_off() {
        let env: std::collections::BTreeMap<_, _> = OFFLINE_ENV.iter().copied().collect();
        assert_eq!(env["CLOUDFLARE_CF_FETCH_ENABLED"], "false");
        assert_eq!(env["WRANGLER_SEND_METRICS"], "false");
        assert_eq!(env["WRANGLER_SEND_ERROR_REPORTS"], "false");
        assert!(env["npm_config_registry"].starts_with("http://127.0.0.1:"));
    }

    #[test]
    fn loopback_only() {
        assert!(loopback("127.0.0.1") && loopback("::1"));
        assert!(!loopback("0.0.0.0") && !loopback("localhost"));
    }

    #[test]
    fn no_cli_script_deploys() {
        // §6.4: no `wrangler deploy|publish|login` in this module's commands.
        let src = include_str!("worker_run.rs");
        let needle = ["wrangler", " deploy"].concat();
        assert!(!src.lines().filter(|l| !l.trim_start().starts_with("//")).any(|l| l.contains(&needle) && !l.contains("needle")));
    }
}
