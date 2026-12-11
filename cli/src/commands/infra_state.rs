//! `axiom infra state status | unlock | pull` (IF8 DC8-8, DC8-11; L8-5),
//! and the live rows of `axiom doctor`.
//!
//! * `status` shows where an environment's state lives, its serial and
//!   rows, the writer lock's holder, and how many versions the store keeps.
//! * `unlock --lock <id>` breaks a writer lock left by a crashed run. It is
//!   a person's act (DC8-8): a terminal, not CI, the holder printed, the
//!   environment's name typed. Breaking is conditional on the lock still
//!   being the one inspected.
//! * `pull` prints the decrypted state document on stdout, for support. It
//!   never prints a `sealed` value (L8-5): every row's `sealed` is dropped.
//!
//! A live environment's store is opened exactly as `plan` opens it:
//! endpoint overrides refused, credentials resolved, the account guard,
//! then the store (`infra_engine::engine_target`). An emulated one uses the
//! local file store and needs no sandbox.
use super::infra_engine::{self as eng, Bound, Done, Fail, Live, Project, Res, Store};
use super::doctor::{DoctorCheck, DoctorStatus};
use infra_engine::{EnvContext, LockInfo};
use infra_model::codec::Document;
use infra_model::enums::Mode as PlanMode;
use serde_json::{json, Value};
use std::path::Path;

/// `axiom infra state …`.
#[derive(Debug, clap::Subcommand)]
pub enum StateAction {
    /// Show where an environment's state lives, its serial, rows and writer lock (Experimental).
    Status {
        /// Environment (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
    },
    /// Break a writer lock left by a run that died (Experimental).
    ///
    /// Prints the holder and asks you to type the environment's name. Only
    /// a person at a terminal can do this; CI cannot.
    Unlock {
        /// Environment (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
        /// The lock id `state status` (or the locked command) printed.
        #[arg(long, value_name = "ID")]
        lock: String,
    },
    /// Print the decrypted state document on stdout, for support (Experimental).
    ///
    /// Sealed values are never printed.
    Pull {
        /// Environment (default: the single emulated environment).
        #[arg(long = "env", value_name = "NAME")]
        env: Option<String>,
    },
}

/// Run one `state` command.
pub async fn run(start: &Path, action: &StateAction, as_json: bool) -> anyhow::Result<()> {
    let (name, result) = match action {
        StateAction::Status { env } => ("state status", status(start, env.as_deref()).await),
        StateAction::Unlock { env, lock } => ("state unlock", unlock(start, env.as_deref(), lock, &Confirm::Terminal).await),
        StateAction::Pull { env } => ("state pull", pull(start, env.as_deref()).await),
    };
    eng::emit(name, as_json, result)
}

/// The store of an environment: the local one, or a live binding's.
enum Opened {
    Local(Store),
    Live(Box<Bound>),
}

impl Opened {
    fn store(&self) -> &Store {
        match self {
            Opened::Local(s) => s,
            Opened::Live(b) => &b.store,
        }
    }
    fn bound(&self) -> Option<&Bound> {
        match self {
            Opened::Local(_) => None,
            Opened::Live(b) => Some(b),
        }
    }
}

/// The store of `env`, with the live binding when it is live.
async fn open(p: &Project, env: &str) -> Result<Opened, Fail> {
    if p.declared(env)?.mode == PlanMode::Emulated {
        return Ok(Opened::Local(Store::Local(p.store()?)));
    }
    Ok(Opened::Live(Box::new(eng::engine_target(p, env).await?)))
}

fn lock_json(l: &LockInfo) -> Value {
    json!({"id": l.id, "holder": l.holder, "operation": l.operation, "host": l.host, "pid": l.pid,
           "acquiredAt": l.acquired_at, "heartbeatAt": l.heartbeat_at})
}

fn lock_text(l: &LockInfo) -> String {
    let age = infra_sandbox::util::unix_now().saturating_sub(l.heartbeat_at);
    format!(
        "lock {} held by {}{} on {} (pid {}), last heartbeat {age} s ago",
        l.id,
        l.holder,
        l.operation.as_deref().map(|o| format!(" for {o}")).unwrap_or_default(),
        l.host.as_deref().unwrap_or("an unknown host"),
        l.pid
    )
}

/// How many versions the store keeps for `env_key` (bucket stores).
fn versions(store: &Store, env_key: &str) -> Result<Option<usize>, Fail> {
    Ok(match store {
        Store::S3(s) => Some(s.history(env_key)?.len()),
        Store::Gcs(s) => Some(s.history(env_key)?.len()),
        Store::Cloud(c) => Some(c.store.history(env_key)?.len()),
        Store::Local(_) => None,
    })
}

async fn status(start: &Path, env: Option<&str>) -> Res {
    let p = Project::load(start)?;
    let env = p.environment(env)?;
    let opened = open(&p, &env).await?;
    let store = opened.store();
    let cx = EnvContext::new(p.plan(), &env, None)?;
    let s = store.as_dyn();
    let state = s.read(&cx.env_key)?;
    let lock = s.inspect_lock(&cx.env_key)?;
    let history = versions(store, &cx.env_key)?;
    let description = s.describe().to_string();
    let mut human = format!("`{env}`: {description}\n");
    match &state {
        Some(st) => human.push_str(&format!(
            "  serial {}, lineage {}, {} row(s){}\n",
            st.serial.0,
            serde_json::to_value(&st.lineage).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default(),
            st.resources.len(),
            st.last_change_sha256.map(|d| format!(", last change set {}", &d.to_hex()[..12])).unwrap_or_default()
        )),
        None => human.push_str("  no state yet\n"),
    }
    match &lock {
        Some(l) => human.push_str(&format!("  {}\n  break it with `axiom infra state unlock --env {env} --lock {}`\n", lock_text(l), l.id)),
        None => human.push_str("  not locked\n"),
    }
    if let Some(n) = history {
        human.push_str(&format!("  {n} version(s) kept by the store\n"));
    }
    let mut j = json!({
        "environment": env,
        "store": description,
        "state": state.as_ref().map(|st| json!({"serial": st.serial.0.to_string(), "lineage": st.lineage, "rows": st.resources.len(),
                                                "lastChangeSha256": st.last_change_sha256.map(|d| d.to_hex())})),
        "lock": lock.as_ref().map(lock_json),
        "versions": history,
    });
    if let Some(b) = opened.bound() {
        j["live"] = eng::live_json(b);
    }
    Ok(Done::ok(j, human))
}

/// How the person confirms a break (tests answer for them).
pub(super) enum Confirm {
    Terminal,
    #[cfg(test)]
    Typed(String),
}

impl Confirm {
    fn human(&self, live: Option<&Live>) -> bool {
        let federated = live.is_some_and(|l| l.federated);
        let at_terminal = match self {
            Confirm::Terminal => std::io::IsTerminal::is_terminal(&std::io::stdin()) && std::env::var_os("CI").is_none(),
            #[cfg(test)]
            Confirm::Typed(_) => true,
        };
        at_terminal && !federated
    }

    fn typed(&self, env: &str) -> Result<bool, Fail> {
        match self {
            Confirm::Terminal => eng::confirm_typed(env),
            #[cfg(test)]
            Confirm::Typed(t) => Ok(t == env),
        }
    }
}

pub(super) async fn unlock(start: &Path, env: Option<&str>, lock_id: &str, confirm: &Confirm) -> Res {
    let p = Project::load(start)?;
    let env = p.environment(env)?;
    let opened = open(&p, &env).await?;
    if !confirm.human(opened.bound().and_then(|b| b.live.as_ref())) {
        return Err(Fail::new(
            infra_engine::codes::STATE_LOCKED,
            format!("breaking a writer lock is a person's act: run `axiom infra state unlock --env {env} --lock {lock_id}` at a terminal, not in CI"),
        ));
    }
    let cx = EnvContext::new(p.plan(), &env, None)?;
    let s = opened.store().as_dyn();
    let Some(info) = s.inspect_lock(&cx.env_key)? else {
        return Ok(Done::ok(json!({"environment": env, "broken": false, "note": "not locked"}), format!("`{env}` is not locked; nothing to break")));
    };
    if info.id != lock_id {
        return Err(Fail::new(
            infra_engine::codes::STATE_LOCKED,
            format!("`{env}` is locked by another lock ({}); check `axiom infra state status --env {env}` again", lock_text(&info)),
        ));
    }
    eprintln!("`{env}`: {}", lock_text(&info));
    eprintln!("Breaking it lets another run write state while that run may still be working.");
    if !confirm.typed(&env)? {
        return Err(Fail::new(infra_engine::codes::STATE_LOCKED, "the environment name was not typed; the lock was kept"));
    }
    let broken = s.break_lock(&cx.env_key, lock_id)?;
    let j = json!({"environment": env, "broken": broken.is_some(), "lock": broken.as_ref().map(lock_json)});
    let human = match &broken {
        Some(l) => format!("Broke {} of `{env}`", l.id),
        None => format!("`{env}` was no longer locked by {lock_id}"),
    };
    Ok(Done::ok(j, human))
}

async fn pull(start: &Path, env: Option<&str>) -> Res {
    let p = Project::load(start)?;
    let env = p.environment(env)?;
    let opened = open(&p, &env).await?;
    let cx = EnvContext::new(p.plan(), &env, None)?;
    let Some(mut state) = opened.store().as_dyn().read(&cx.env_key)? else {
        return Err(Fail::new("AXINFRA_STATE_MISSING", format!("`{env}` has no state yet")));
    };
    // L8-5: never a sealed value.
    for row in &mut state.resources {
        row.sealed = None;
    }
    let bytes = Document::to_canonical_bytes(&state)?;
    let doc: Value = serde_json::from_slice(&bytes).map_err(|e| Fail::new("AXINFRA_CLI", format!("the state document is unreadable: {e}")))?;
    let human = serde_json::to_string_pretty(&doc).unwrap_or_default();
    Ok(Done::ok(json!({"environment": env, "document": doc}), human))
}

// ---------------------------------------------------------------------------
// doctor

fn row(id: &'static str, status: DoctorStatus, summary: String, detail: String, fix: Option<String>) -> DoctorCheck {
    DoctorCheck { id, status, summary, detail, fix }
}

/// The live section of `axiom doctor` (IF8 §4.1): per live environment of
/// the infrastructure project at `root`, the credential source of each
/// provider (kind only), the account guard, the state store's reachability
/// and versioning, and the writer lock's holder. Nothing is written. A
/// project with no live environment adds no row.
pub async fn doctor_rows(root: &Path) -> Vec<DoctorCheck> {
    let Some(project_root) = super::infra_link::owning_root(root) else { return Vec::new() };
    let is_infra = std::fs::read_to_string(project_root.join("AxiomDeps.toml"))
        .is_ok_and(|s| s.lines().any(|l| l.replace(' ', "") == "type=\"infrastructure\""));
    if !is_infra {
        return Vec::new();
    }
    let p = match Project::load(&project_root) {
        Ok(p) => p,
        Err(f) => {
            return vec![row("infra_live", DoctorStatus::Warn, "Live environments not checked".into(), format!("the project does not compile: {}: {}", f.code, f.message), None)];
        }
    };
    let live: Vec<String> = p.plan().environments.iter().filter(|e| e.mode != PlanMode::Emulated).map(|e| e.name.clone()).collect();
    let mut out = Vec::new();
    for env in live {
        out.extend(doctor_env(&p, &env).await);
    }
    out
}

async fn doctor_env(p: &Project, env: &str) -> Vec<DoctorCheck> {
    let (kind, _) = p.state_config(env);
    if kind != axiom_lib::deps_manifest::StateStoreKind::Bucket {
        return vec![row(
            "infra_live_store",
            DoctorStatus::Warn,
            format!("`{env}`: state in {}", kind.as_str()),
            "This CLI cannot reach the Axiom Cloud state store yet.".into(),
            Some(format!("Configure a bucket store: [state.{env}] store = \"bucket\" in AxiomDeps.toml.")),
        )];
    }
    let bound = match eng::engine_target(p, env).await {
        Ok(b) => b,
        Err(f) => {
            let (id, what) = match f.code.as_str() {
                super::infra_credentials::CREDENTIALS => ("infra_live_credentials", "no usable credential"),
                super::infra_credentials::ACCOUNT_MISMATCH => ("infra_live_account", "the credential is for another account"),
                super::infra_credentials::ENDPOINT_OVERRIDE => ("infra_live_credentials", "an endpoint override is set"),
                _ => ("infra_live_store", "the state store cannot be opened"),
            };
            return vec![row(id, DoctorStatus::Fail, format!("`{env}`: {what}"), format!("{}: {}", f.code, f.message), None)];
        }
    };
    let mut out = Vec::new();
    if let Some(live) = &bound.live {
        let sources: Vec<String> = live.sources.iter().map(|(k, v)| format!("{k}: {v}")).collect();
        out.push(row("infra_live_credentials", DoctorStatus::Pass, format!("`{env}`: credentials found"), sources.join("; "), None));
        out.push(row("infra_live_account", DoctorStatus::Pass, format!("`{env}`: the account guard passed"), "Each credential reaches the declared account or project.".into(), None));
    }
    let cx = match EnvContext::new(p.plan(), env, None) {
        Ok(cx) => cx,
        Err(e) => return vec![row("infra_live_store", DoctorStatus::Fail, format!("`{env}`: no environment context"), e.message, None)],
    };
    let s = bound.store.as_dyn();
    // The first read probes versioning (AXINFRA_STATE_STORE_UNSAFE).
    match s.read(&cx.env_key) {
        Ok(state) => out.push(row(
            "infra_live_store",
            DoctorStatus::Pass,
            format!("`{env}`: {} reachable, versioning on", s.describe()),
            state.map(|st| format!("serial {}, {} row(s)", st.serial.0, st.resources.len())).unwrap_or_else(|| "no state yet".into()),
            None,
        )),
        Err(e) => {
            out.push(row("infra_live_store", DoctorStatus::Fail, format!("`{env}`: {} not usable", s.describe()), format!("{}: {}", e.code, e.message), None));
            return out;
        }
    }
    out.push(match s.inspect_lock(&cx.env_key) {
        Ok(None) => row("infra_live_lock", DoctorStatus::Pass, format!("`{env}`: not locked"), String::new(), None),
        Ok(Some(l)) => row(
            "infra_live_lock",
            DoctorStatus::Warn,
            format!("`{env}`: locked"),
            lock_text(&l),
            Some(format!("If that run is gone: axiom infra state unlock --env {env} --lock {}", l.id)),
        ),
        Err(e) => row("infra_live_lock", DoctorStatus::Fail, format!("`{env}`: the lock cannot be read"), format!("{}: {}", e.code, e.message), None),
    });
    out
}

// ---------------------------------------------------------------------------
// A fake AWS for the live CLI tests (STS, S3 with versioning and
// conditional writes, KMS), on loopback.

#[cfg(test)]
pub(super) mod fake {
    use base64::Engine as _;
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    const B64: base64::engine::general_purpose::GeneralPurpose = base64::engine::general_purpose::STANDARD;

    pub const ACCOUNT: &str = "123456789012";
    pub const BUCKET: &str = "acme-infra-state";
    /// The CI identity the fake STS reports.
    pub const CALLER: &str = "arn:aws:iam::123456789012:user/ci";

    /// A live AWS project: `staging` (live) and `production` (live,
    /// protected), one bucket, both in a bucket store, approver `alice`.
    pub const SOURCE: &str = "project(id: \"fixture.live\", version: \"0.1.0\")\n\
        provider cloud(kind: ProviderKind.aws, default: true)\n\
        parameter account(type: String)\n\
        bucket files()\n\
        environment dev(mode: EnvironmentMode.emulated)\n\
        environment staging(mode: EnvironmentMode.live) {\n  parameter account(value: \"123456789012\")\n  provider cloud(region: \"eu-west-1\", account: Parameters.account)\n}\n\
        environment production(mode: EnvironmentMode.live, protected: true) {\n  parameter account(value: \"123456789012\")\n  provider cloud(region: \"eu-west-1\", account: Parameters.account)\n}\n";

    /// A key file for a fixed seed (`ed25519-seed:` form).
    pub fn seed_file(seed: u8) -> String {
        format!("ed25519-seed:{}\n", B64.encode([seed; 32]))
    }

    /// The registered approver `alice` is seed 7.
    pub fn alice_seed() -> String {
        seed_file(7)
    }

    /// `ed25519:<base64>` of a seed's key.
    pub fn public_of(seed_file: &str) -> String {
        infra_state::approvals::public_key_string(&infra_state::approvals::signing_key(seed_file.as_bytes()).unwrap())
    }

    /// Write the project; `principal` is alice's registered principal.
    pub fn live_project(dir: &std::path::Path, principal: Option<&str>) {
        let store = |env: &str| {
            format!(
                "[state.{env}]\nstore = \"bucket\"\nprovider = \"cloud\"\nbucket = \"{BUCKET}\"\nprefix = \"shop/\"\n\
                 key = \"arn:aws:kms:eu-west-1:123456789012:key/1234abcd-12ab-34cd-56ef-1234567890ab\"\n\n"
            )
        };
        let principal = principal.map(|p| format!("principal = \"{p}\"\n")).unwrap_or_default();
        let manifest = format!(
            "type = \"infrastructure\"\ntargets = [\"server\"]\n\n{}{}[approvers.alice]\npublicKey = \"{}\"\n{principal}",
            store("staging"),
            store("production"),
            public_of(&alice_seed())
        );
        std::fs::write(dir.join("AxiomDeps.toml"), manifest).unwrap();
        std::fs::write(dir.join("main.acore"), SOURCE).unwrap();
    }

    /// Run live commands on this thread against `fake`, with static keys
    /// and an empty home (no AWS or gcloud files are read).
    pub fn use_fake(fake: &Fake, home: &std::path::Path) {
        let h = home.display().to_string();
        let env = super::super::infra_credentials::LiveEnv::from_pairs([
            ("HOME".to_owned(), h.clone()),
            ("AWS_CONFIG_FILE".to_owned(), format!("{h}/none")),
            ("AWS_SHARED_CREDENTIALS_FILE".to_owned(), format!("{h}/none")),
            ("AWS_EC2_METADATA_DISABLED".to_owned(), "true".to_owned()),
            ("AWS_ACCESS_KEY_ID".to_owned(), "AKIAIOSFODNN7EXAMPLE".to_owned()),
            ("AWS_SECRET_ACCESS_KEY".to_owned(), "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_owned()),
        ]);
        super::super::infra_engine::test_live(env, super::super::infra_credentials::GuardEndpoints::fake(&fake.url), Some(fake.url.clone()));
    }

    #[derive(Clone, Debug)]
    pub struct Seen {
        pub method: String,
        pub path: String,
    }

    #[derive(Clone, Debug)]
    pub struct Version {
        pub etag: String,
        pub body: Vec<u8>,
        pub deleted: bool,
        pub seq: u64,
    }

    #[derive(Default)]
    pub struct World {
        /// bucket → key → versions (last is current).
        pub buckets: HashMap<String, HashMap<String, Vec<Version>>>,
        pub blobs: HashMap<String, (String, String, String)>,
        pub seen: Vec<Seen>,
        pub seq: u64,
        /// What STS reports: (account, ARN).
        pub caller: (String, String),
    }

    impl World {
        fn next(&mut self) -> u64 {
            self.seq += 1;
            self.seq
        }
        pub fn current(&self, bucket: &str, key: &str) -> Option<&Version> {
            self.buckets.get(bucket)?.get(key)?.last().filter(|v| !v.deleted)
        }
        pub fn put_raw(&mut self, bucket: &str, key: &str, body: Vec<u8>) -> String {
            let n = self.next();
            let etag = format!("\"etag-{n}\"");
            self.buckets.entry(bucket.into()).or_default().entry(key.into()).or_default().push(Version { etag: etag.clone(), body, deleted: false, seq: n });
            etag
        }
    }

    pub struct Fake {
        pub url: String,
        pub world: Arc<Mutex<World>>,
    }

    impl Fake {
        /// A fake whose STS answers for `account` as `arn`, with `bucket`
        /// (versioning on).
        pub fn start(account: &str, arn: &str, bucket: &str) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let world = Arc::new(Mutex::new(World { caller: (account.into(), arn.into()), ..Default::default() }));
            world.lock().unwrap().buckets.insert(bucket.into(), HashMap::new());
            let w = world.clone();
            std::thread::spawn(move || {
                for conn in listener.incoming() {
                    let Ok(conn) = conn else { continue };
                    let w = w.clone();
                    std::thread::spawn(move || serve(conn, &w));
                }
            });
            Self { url, world }
        }

        pub fn seen(&self) -> Vec<Seen> {
            self.world.lock().unwrap().seen.clone()
        }

        pub fn keys(&self, bucket: &str) -> Vec<String> {
            let w = self.world.lock().unwrap();
            let mut k: Vec<String> = w.buckets.get(bucket).map(|b| b.iter().filter(|(_, v)| v.last().is_some_and(|x| !x.deleted)).map(|(k, _)| k.clone()).collect()).unwrap_or_default();
            k.sort();
            k
        }
    }

    fn pct_decode(s: &str) -> String {
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' && i + 2 < b.len() {
                if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
            out.push(b[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn serve(conn: TcpStream, world: &Mutex<World>) {
        let mut r = BufReader::new(conn.try_clone().unwrap());
        let mut line = String::new();
        if r.read_line(&mut line).is_err() {
            return;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or("").to_owned();
        let target = parts.next().unwrap_or("").to_owned();
        let (path, query) = target.split_once('?').map(|(p, q)| (p.to_owned(), q.to_owned())).unwrap_or((target.clone(), String::new()));
        let mut headers = HashMap::new();
        loop {
            let mut h = String::new();
            if r.read_line(&mut h).is_err() {
                return;
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }
        let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
        let mut body = vec![0u8; len];
        if r.read_exact(&mut body).is_err() {
            return;
        }
        let text = String::from_utf8_lossy(&body).to_string();
        let (status, extra, out) = {
            let mut w = world.lock().unwrap();
            w.seen.push(Seen { method: method.clone(), path: path.clone() });
            if let Some(t) = headers.get("x-amz-target") {
                let (s, v) = kms(&mut w, t, &serde_json::from_slice(&body).unwrap_or(Value::Null));
                (s, Vec::new(), v.to_string().into_bytes())
            } else if method == "POST" && text.contains("Action=GetCallerIdentity") {
                let (account, arn) = w.caller.clone();
                (200, Vec::new(), format!("<GetCallerIdentityResponse><GetCallerIdentityResult><Arn>{arn}</Arn><UserId>X</UserId><Account>{account}</Account></GetCallerIdentityResult></GetCallerIdentityResponse>").into_bytes())
            } else {
                s3(&mut w, &method, &path, &query, &headers, body)
            }
        };
        let mut head = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n", out.len());
        for (k, v) in extra {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        let mut c = conn;
        let _ = c.write_all(head.as_bytes());
        let _ = c.write_all(&out);
    }

    fn kms(k: &mut World, target: &str, body: &Value) -> (u16, Value) {
        let s = |v: &Value, f: &str| v.get(f).and_then(|x| x.as_str()).unwrap_or("").to_owned();
        match target {
            "TrentService.Encrypt" => {
                let n = k.next();
                let id = format!("aws-blob-{n}");
                k.blobs.insert(id.clone(), (s(body, "KeyId"), s(body, "Plaintext"), body["EncryptionContext"].to_string()));
                (200, json!({ "CiphertextBlob": B64.encode(&id), "KeyId": s(body, "KeyId") }))
            }
            "TrentService.Decrypt" => {
                let id = String::from_utf8(B64.decode(s(body, "CiphertextBlob")).unwrap_or_default()).unwrap_or_default();
                match k.blobs.get(&id) {
                    Some((key, plain, ctx)) if *key == s(body, "KeyId") && serde_json::from_str::<Value>(ctx).ok().as_ref() == Some(&body["EncryptionContext"]) => (200, json!({ "Plaintext": plain, "KeyId": key })),
                    _ => (400, json!({ "__type": "com.amazonaws.kms#InvalidCiphertextException", "message": "" })),
                }
            }
            _ => (400, json!({ "__type": "UnknownOperationException" })),
        }
    }

    fn err(status: u16, code: &str) -> (u16, Vec<(String, String)>, Vec<u8>) {
        (status, vec![("Content-Type".into(), "application/xml".into())], format!("<Error><Code>{code}</Code><Message>{code}</Message></Error>").into_bytes())
    }

    fn s3(w: &mut World, method: &str, path: &str, query: &str, headers: &HashMap<String, String>, body: Vec<u8>) -> (u16, Vec<(String, String)>, Vec<u8>) {
        if !headers.get("authorization").is_some_and(|a| a.starts_with("AWS4-HMAC-SHA256 ")) {
            return err(403, "AccessDenied");
        }
        let path = path.trim_start_matches('/');
        let (bucket, key) = path.split_once('/').map(|(b, k)| (b.to_owned(), pct_decode(k))).unwrap_or((path.to_owned(), String::new()));
        if !w.buckets.contains_key(&bucket) {
            return err(404, "NoSuchBucket");
        }
        if key.is_empty() {
            if method == "GET" && query.contains("versioning") {
                return (200, Vec::new(), b"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>".to_vec());
            }
            if method == "GET" && query.contains("versions") {
                let prefix = query.split('&').find_map(|kv| kv.strip_prefix("prefix=")).map(pct_decode).unwrap_or_default();
                let mut out = String::from("<ListVersionsResult><IsTruncated>false</IsTruncated>");
                for (k, list) in &w.buckets[&bucket] {
                    if !k.starts_with(&prefix) {
                        continue;
                    }
                    let last = list.len().saturating_sub(1);
                    for (i, v) in list.iter().enumerate() {
                        let tag = if v.deleted { "DeleteMarker" } else { "Version" };
                        out.push_str(&format!("<{tag}><Key>{k}</Key><VersionId>v{}</VersionId><IsLatest>{}</IsLatest><LastModified>2026-12-09T00:00:00.000Z</LastModified></{tag}>", v.seq, i == last));
                    }
                }
                out.push_str("</ListVersionsResult>");
                return (200, Vec::new(), out.into_bytes());
            }
            return err(400, "NotImplemented");
        }
        let cur = w.current(&bucket, &key).map(|v| v.etag.clone());
        match method {
            "GET" => match w.current(&bucket, &key) {
                Some(v) => (200, vec![("ETag".into(), v.etag.clone())], v.body.clone()),
                None => err(404, "NoSuchKey"),
            },
            "PUT" => {
                if headers.get("if-none-match").map(String::as_str) == Some("*") && cur.is_some() {
                    return err(412, "PreconditionFailed");
                }
                if let Some(want) = headers.get("if-match") {
                    match &cur {
                        None => return err(404, "NoSuchKey"),
                        Some(e) if e != want => return err(412, "PreconditionFailed"),
                        _ => {}
                    }
                }
                let etag = w.put_raw(&bucket, &key, body);
                (200, vec![("ETag".into(), etag)], Vec::new())
            }
            "DELETE" => {
                if let Some(want) = headers.get("if-match") {
                    match &cur {
                        None => return err(404, "NoSuchKey"),
                        Some(e) if e != want => return err(412, "PreconditionFailed"),
                        _ => {}
                    }
                }
                let n = w.next();
                w.buckets.get_mut(&bucket).unwrap().entry(key).or_default().push(Version { etag: String::new(), body: Vec::new(), deleted: true, seq: n });
                (204, Vec::new(), Vec::new())
            }
            _ => err(405, "MethodNotAllowed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{self, Fake, ACCOUNT, BUCKET, CALLER};
    use super::*;
    use infra_engine::LockRequest;
    use infra_model::state::State;

    fn fail_done(f: Fail) -> Done {
        panic!("{}: {}", f.code, f.message)
    }

    struct W {
        dir: tempfile::TempDir,
        _home: tempfile::TempDir,
        fake: Fake,
    }

    fn world(account: &str) -> W {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        fake::live_project(dir.path(), None);
        let fake = Fake::start(account, CALLER, BUCKET);
        fake::use_fake(&fake, home.path());
        W { dir, _home: home, fake }
    }

    const LOCK_KEY: &str = "shop/fixture.live/staging.lock";

    /// status, pull, then a lock left by a dead run: status names it,
    /// unlock refuses another id and an untyped name, then breaks it.
    #[tokio::test]
    async fn status_pull_and_unlock_on_a_bucket_store() {
        let w = world(ACCOUNT);
        let done = status(w.dir.path(), Some("staging")).await.unwrap_or_else(fail_done);
        assert_eq!(done.json["state"], Value::Null, "{}", done.json);
        assert_eq!(done.json["lock"], Value::Null);
        assert!(done.json["store"].as_str().unwrap().contains("acme-infra-state"), "{}", done.json);
        assert_eq!(done.json["live"]["credentials"]["cloud"], "environment", "{}", done.json);
        let f = pull(w.dir.path(), Some("staging")).await.err().expect("no state");
        assert_eq!(f.code, "AXINFRA_STATE_MISSING");

        // A committed state (through the CLI's own store binding).
        let p = Project::load(w.dir.path()).unwrap_or_else(|f| panic!("{}", f.message));
        let bound = eng::engine_target(&p, "staging").await.unwrap_or_else(|f| panic!("{}", f.message));
        {
            let mut lock = bound.store.as_dyn().lock_with("staging", &LockRequest::new("test").with_operation("apply")).unwrap();
            let mut s = State::empty(&p.plan().namespace, "staging", PlanMode::Live, infra_model::codec::Uuid::parse("3f2b8c1e-9a4d-4e6f-8b2a-1c3d5e7f9a0b").unwrap());
            lock.commit(&mut s).unwrap();
        }
        let done = status(w.dir.path(), Some("staging")).await.unwrap_or_else(fail_done);
        assert_eq!(done.json["state"]["serial"], "1", "{}", done.json);
        assert_eq!(done.json["versions"], 1, "{}", done.json);
        let done = pull(w.dir.path(), Some("staging")).await.unwrap_or_else(fail_done);
        assert_eq!(done.json["document"]["serial"], "1", "{}", done.json);
        assert!(!done.human.contains("sealed") && !done.human.contains("ciphertext"), "{}", done.human);

        // A lock left by a run on another host.
        let info = LockInfo {
            id: "lock-1".into(),
            holder: "axiom pid 4242".into(),
            operation: Some("apply".into()),
            host: Some("ci-runner-7".into()),
            pid: 4242,
            acquired_at: 1,
            heartbeat_at: 1,
        };
        w.fake.world.lock().unwrap().put_raw(BUCKET, LOCK_KEY, serde_json::to_vec(&info).unwrap());
        let done = status(w.dir.path(), Some("staging")).await.unwrap_or_else(fail_done);
        assert_eq!(done.json["lock"]["id"], "lock-1", "{}", done.json);
        assert!(done.human.contains("state unlock --env staging --lock lock-1"), "{}", done.human);
        let f = unlock(w.dir.path(), Some("staging"), "lock-2", &Confirm::Typed("staging".into())).await.err().expect("other id");
        assert_eq!(f.code, infra_engine::codes::STATE_LOCKED);
        let f = unlock(w.dir.path(), Some("staging"), "lock-1", &Confirm::Typed("stage".into())).await.err().expect("not typed");
        assert_eq!(f.code, infra_engine::codes::STATE_LOCKED);
        assert!(w.fake.keys(BUCKET).contains(&LOCK_KEY.to_owned()), "kept");
        let done = unlock(w.dir.path(), Some("staging"), "lock-1", &Confirm::Typed("staging".into())).await.unwrap_or_else(fail_done);
        assert_eq!(done.json["broken"], true, "{}", done.json);
        assert!(!w.fake.keys(BUCKET).contains(&LOCK_KEY.to_owned()), "broken");
    }

    /// The doctor's live rows: credentials, guard, store, lock; a wrong
    /// account fails the guard row and reads no state.
    #[tokio::test]
    async fn doctor_live_rows() {
        let w = world(ACCOUNT);
        let rows = doctor_rows(w.dir.path()).await;
        let ids: Vec<(&str, DoctorStatus)> = rows.iter().map(|r| (r.id, r.status)).collect();
        // Two live environments, four rows each.
        assert_eq!(ids.len(), 8, "{ids:?}");
        assert!(ids.iter().all(|(_, s)| *s == DoctorStatus::Pass), "{:?}", rows.iter().map(|r| (&r.summary, &r.detail)).collect::<Vec<_>>());
        assert!(rows.iter().any(|r| r.id == "infra_live_credentials" && r.detail.contains("cloud: environment")), "{rows:?}");

        let w = world("210987654321");
        let rows = doctor_rows(w.dir.path()).await;
        assert!(rows.iter().all(|r| r.id == "infra_live_account" && r.status == DoctorStatus::Fail), "{rows:?}");
        assert!(!w.fake.seen().iter().any(|s| s.method == "GET"), "no state read: {:?}", w.fake.seen());
        // Not an infrastructure project: no rows.
        let empty = tempfile::tempdir().unwrap();
        assert!(doctor_rows(empty.path()).await.is_empty());
    }

    /// Emulated environments use the local store, with no sandbox.
    #[tokio::test]
    async fn emulated_status_uses_the_local_store() {
        let w = world(ACCOUNT);
        let done = status(w.dir.path(), Some("dev")).await.unwrap_or_else(fail_done);
        assert!(done.json["store"].as_str().unwrap().starts_with("local"), "{}", done.json);
        assert!(w.fake.seen().is_empty());
    }
}
