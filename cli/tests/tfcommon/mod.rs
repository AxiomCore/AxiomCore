//! Shared helpers for the CLI's real-OpenTofu tests (`--ignored`; run under
//! the emulator lock). Ported from `infra-terraform`'s test helpers with the
//! Mac defaults of the infrastructure workspace.
//!
//! Environment:
//! * `INFRA_WS`: the infrastructure workspace root holding `engines/`,
//!   `scratch/` and `tmp/` (default: the Mac's);
//! * `INFRA_TOFU_BIN`: OpenTofu 1.13.11 (default: the workspace's managed engine);
//! * `INFRA_SCRATCH`: scratch directory; its `plugin-cache` is shared;
//! * `INFRA_PG_BIN`: PostgreSQL 17 `bin` directory (default `/opt/homebrew/bin`);
//! * `INFRA_FLOCI_BIN`: Floci AWS 2.6.0;
//! * `INFRA_FLOCI_GCP_JAR`: floci-gcp 0.14.0 JVM build (`quarkus-run.jar`), run with `INFRA_JAVA` (default `java`).
#![allow(dead_code)]

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const MAC_WS: &str = "/Volumes/ExternalSSD/axiom-infra-dev";

/// The workspace root: `INFRA_WS`, else the Mac's.
fn ws() -> PathBuf {
    std::env::var("INFRA_WS").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(MAC_WS))
}

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").expect("HOME"))
}

pub fn engines() -> PathBuf {
    ws().join("engines")
}

pub fn tofu() -> PathBuf {
    std::env::var("INFRA_TOFU_BIN").map(PathBuf::from).unwrap_or_else(|_| engines().join("opentofu/1.13.11/bin/tofu"))
}

pub fn scratch() -> PathBuf {
    let p = std::env::var("INFRA_SCRATCH").map(PathBuf::from).unwrap_or_else(|_| ws().join("scratch/TFCLI"));
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// The CLI's TMPDIR for these tests: its `axiom-tf/plugin-cache`
/// is the shared provider cache (so providers are not fetched per test).
pub fn cli_tmp() -> PathBuf {
    // Short: providers' Unix sockets live below it (104-byte limit on macOS).
    let t = ws().join("tmp/tfc");
    std::fs::create_dir_all(scratch().join("plugin-cache")).unwrap();
    for runner in ["axiom-tf", "axiom-tfc"] {
        let d = t.join(runner);
        std::fs::create_dir_all(&d).unwrap();
        let cache = d.join("plugin-cache");
        if !cache.exists() {
            std::os::unix::fs::symlink(scratch().join("plugin-cache"), &cache).unwrap();
        }
    }
    t
}

/// The CLI binary: `TFCLI_AXIOM_BIN` (a private copy, so a shared target
/// directory's `debug/axiom-cli` rebuilt by another unit is never run), else
/// this build's binary.
pub fn axiom_bin() -> PathBuf {
    std::env::var("TFCLI_AXIOM_BIN").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(env!("CARGO_BIN_EXE_axiom-cli")))
}

/// Run the CLI: `axiom infra <args>` in `dir`, isolated, with `env` added.
pub fn axiom(dir: &Path, args: &[&str], env: &[(&str, String)]) -> Output {
    let home = dir.join(".home-cli");
    std::fs::create_dir_all(&home).unwrap();
    let mut cmd = Command::new(axiom_bin());
    cmd.current_dir(dir)
        .arg("infra")
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("CI", "true")
        .env("HOME", &home)
        .env("TMPDIR", cli_tmp())
        .env("NO_COLOR", "1")
        .env("AXIOM_TELEMETRY", "0")
        .env("AXIOM_NO_UPDATE_CHECK", "1")
        .env("AXIOM_CLOUD_URL", "http://invalid.invalid")
        .env("AXIOM_INFRA_ENGINE_DIR", engines());
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

pub fn text(o: &Output) -> String {
    format!("status: {}\nstdout:\n{}\nstderr:\n{}", o.status, String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

pub fn json(o: &Output) -> serde_json::Value {
    serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{e}\n{}", text(o)))
}

/// Every file of a directory tree with its bytes, sorted.
pub fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(d: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, out);
            } else {
                out.push((p.clone(), std::fs::read(&p).unwrap()));
            }
        }
    }
    let mut v = vec![];
    walk(dir, &mut v);
    v.sort();
    v
}

pub fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_file() {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// A fresh test directory under the scratch directory.
pub fn test_dir(name: &str) -> PathBuf {
    let d = scratch().join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

pub fn write(dir: &Path, files: &[(&str, &str)]) {
    std::fs::create_dir_all(dir).unwrap();
    for (n, c) in files {
        std::fs::write(dir.join(n), c).unwrap();
    }
}

/// Run `tofu` directly (as a team pipeline would) in `dir`, isolated.
pub fn tofu_direct(dir: &Path, env: &[(String, String)], args: &[&str]) -> std::process::Output {
    let home = dir.join(".home");
    std::fs::create_dir_all(&home).unwrap();
    let out = Command::new(tofu())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &home)
        .env("TF_DATA_DIR", dir.join(".tfdata"))
        .env("TF_PLUGIN_CACHE_DIR", scratch().join("plugin-cache"))
        .env("CHECKPOINT_DISABLE", "1")
        .envs(env.iter().cloned())
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "tofu {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    out
}

/// `serial` of a root's state read directly.
pub fn direct_serial(dir: &Path, env: &[(String, String)]) -> Option<u64> {
    let out = tofu_direct(dir, env, &["state", "pull"]);
    serde_json::from_slice::<serde_json::Value>(&out.stdout).ok()?.get("serial")?.as_u64()
}

// ------------------------------------------------------------ PostgreSQL

/// A private PostgreSQL 17 on a loopback port (trust auth), stopped on drop.
pub struct Pg {
    pub port: u16,
    dir: PathBuf,
    bin: PathBuf,
}

impl Pg {
    pub fn start(name: &str) -> Pg {
        let bin = std::env::var("INFRA_PG_BIN").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("/opt/homebrew/opt/postgresql@17/bin"));
        let dir = test_dir(&format!("postgres-{name}"));
        let data = dir.join("data");
        let ok = Command::new(bin.join("initdb")).args(["-A", "trust", "-U", "tf", "-D"]).arg(&data).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap();
        assert!(ok.success(), "initdb");
        let port = free_port();
        let ok = Command::new(bin.join("pg_ctl"))
            .args(["-w", "-D"])
            .arg(&data)
            .arg("-o")
            .arg(format!("-p {port} -k {} -c listen_addresses=127.0.0.1", dir.display()))
            .arg("-l")
            .arg(dir.join("pg.log"))
            .arg("start")
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(ok.success(), "pg_ctl start");
        let ok = Command::new(bin.join("createdb")).args(["-h", "127.0.0.1", "-p", &port.to_string(), "-U", "tf", "tf"]).status().unwrap();
        assert!(ok.success(), "createdb");
        Pg { port, dir, bin }
    }

    /// A connection string; the password is a canary (trust auth ignores it).
    pub fn conn_str(&self, password: &str) -> String {
        format!("postgres://tf:{password}@127.0.0.1:{}/tf?sslmode=disable", self.port)
    }
}

impl Drop for Pg {
    fn drop(&mut self) {
        let _ = Command::new(self.bin.join("pg_ctl")).args(["-m", "immediate", "-D"]).arg(self.dir.join("data")).arg("stop").stdout(Stdio::null()).status();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ------------------------------------------------------------ Floci AWS

/// A Floci AWS emulator on a free loopback port, killed on drop.
pub struct Floci {
    child: Child,
    pub url: String,
    dir: PathBuf,
}

impl Drop for Floci {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Floci {
    pub fn start() -> Floci {
        let bin = std::env::var("INFRA_FLOCI_BIN").map(PathBuf::from).unwrap_or_else(|_| engines().join("floci-aws/2.6.0/floci-aws-darwin-amd64"));
        let port = free_port();
        let dir = test_dir(&format!("floci-{port}"));
        std::fs::create_dir_all(dir.join("tmp")).unwrap();
        std::fs::create_dir_all(dir.join("hooks")).unwrap();
        let d = dir.display().to_string();
        let mut cmd = Command::new(&bin);
        cmd.env_clear()
            .current_dir(&dir)
            .env("HOME", &d)
            .env("PATH", "/usr/bin:/bin")
            .env("TMPDIR", format!("{d}/tmp"))
            .env("QUARKUS_HTTP_HOST", "127.0.0.1")
            .env("FLOCI_PORT", port.to_string())
            .env("FLOCI_BASE_URL", format!("http://127.0.0.1:{port}"))
            .env("FLOCI_STORAGE_MODE", "memory")
            .env("FLOCI_STORAGE_PERSISTENT_PATH", format!("{d}/data"))
            .env("FLOCI_SERVICES_EC2_MOCK", "true")
            .env("FLOCI_DOCKER_DOCKER_HOST", format!("unix://{d}/no-docker.sock"))
            .env("FLOCI_INIT_HOOKS_DIR", format!("{d}/hooks"))
            .env("FLOCI_DNS_BRIDGE_LISTENER_ENABLED", "false")
            .env("FLOCI_DEFAULT_REGION", "eu-west-2")
            .env("FLOCI_DEFAULT_ACCOUNT_ID", "000000000000")
            .env("FLOCI_AUTH_PRESIGN_SECRET", format!("presign-{port}"))
            .env("FLOCI_SERVICES_SQS_RECEIPT_HANDLE_SECRET", format!("receipt-{port}"));
        for svc in ["RDS", "ELASTICACHE", "MEMORYDB", "OPENSEARCH", "NEPTUNE", "DOCDB", "MSK", "EKS", "LAMBDA", "ECS", "CODEBUILD", "BATCH", "SAGEMAKER", "UI"] {
            cmd.env(format!("FLOCI_SERVICES_{svc}_ENABLED"), "false");
        }
        let log = std::fs::File::create(dir.join("floci.log")).unwrap();
        let child = cmd.stdin(Stdio::null()).stdout(log.try_clone().unwrap()).stderr(log).spawn().expect("start floci");
        let url = format!("http://127.0.0.1:{port}");
        let f = Floci { child, url, dir };
        let deadline = Instant::now() + Duration::from_secs(120);
        while !f.ready(port) {
            assert!(Instant::now() < deadline, "floci did not become ready; see {}", f.dir.join("floci.log").display());
            std::thread::sleep(Duration::from_millis(200));
        }
        f
    }

    fn ready(&self, port: u16) -> bool {
        use std::io::{Read, Write};
        let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", port)) else { return false };
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        if s.write_all(b"GET /_floci/init HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").is_err() {
            return false;
        }
        let mut b = String::new();
        let _ = s.read_to_string(&mut b);
        b.starts_with("HTTP/1.") && b.contains(" 200 ") && b.contains("ready")
    }
}

// ------------------------------------------------------------ floci-gcp

/// floci-gcp 0.14.0 on a free loopback port (memory storage, Cloud Run
/// mocked), killed on drop. `INFRA_FLOCI_GCP_BIN` overrides the binary
/// (default `~/axiom/engines/floci-gcp/0.14.0/application`).
pub struct FlociGcp {
    child: Child,
    pub url: String,
    pub port: u16,
    dir: PathBuf,
}

impl Drop for FlociGcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl FlociGcp {
    pub fn start() -> FlociGcp {
        let jar = std::env::var("INFRA_FLOCI_GCP_JAR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| ws().join("scratch/R-OBJ-GCP/floci-gcp-src/target/quarkus-app/quarkus-run.jar"));
        let java = std::env::var("INFRA_JAVA").unwrap_or_else(|_| "/opt/homebrew/opt/openjdk/bin/java".into());
        let port = free_port();
        let dir = test_dir(&format!("floci-gcp-{port}"));
        for d in ["tmp", "data"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let d = dir.display().to_string();
        let log = std::fs::File::create(dir.join("floci-gcp.log")).unwrap();
        let child = Command::new(&java)
            .args([&format!("-Djava.io.tmpdir={d}/tmp"), "-Xmx768m", "-jar", &jar.display().to_string()])
            .current_dir(&dir)
            .env("HOME", &d)
            .env("TMPDIR", format!("{d}/tmp"))
            .env("FLOCI_GCP_PORT", port.to_string())
            .env("QUARKUS_HTTP_PORT", port.to_string())
            .env("QUARKUS_HTTP_HOST", "127.0.0.1")
            .env("FLOCI_GCP_BASE_URL", format!("http://127.0.0.1:{port}"))
            .env("FLOCI_GCP_TLS_ENABLED", "false")
            .env("FLOCI_GCP_STORAGE_MODE", "memory")
            .env("FLOCI_GCP_STORAGE_PERSISTENT_PATH", format!("{d}/data"))
            .env("FLOCI_GCP_SERVICES_CLOUDRUN_MOCK", "true")
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .expect("start floci-gcp");
        let f = FlociGcp { child, url: format!("http://127.0.0.1:{port}"), port, dir };
        let deadline = Instant::now() + Duration::from_secs(120);
        while f.call("GET", "/storage/v1/b?project=probe", None).0 != 200 {
            assert!(Instant::now() < deadline, "floci-gcp did not become ready; see {}", f.dir.join("floci-gcp.log").display());
            std::thread::sleep(Duration::from_millis(200));
        }
        f
    }

    /// One HTTP/1.0 call: `(status, body)`; status 0 when nothing answered.
    pub fn call(&self, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
        use std::io::{Read, Write};
        let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", self.port)) else { return (0, String::new()) };
        let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
        let b = body.unwrap_or("");
        let req = format!("{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{b}", b.len());
        if s.write_all(req.as_bytes()).is_err() {
            return (0, String::new());
        }
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        let status = out.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
        let body = out.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
        (status, body)
    }

    /// POST that must succeed (seeding objects a root expects to exist).
    pub fn seed(&self, path: &str, body: &str) {
        let (status, text) = self.call("POST", path, Some(body));
        assert!((200..300).contains(&status), "seed {path}: {status} {text}");
    }
}
