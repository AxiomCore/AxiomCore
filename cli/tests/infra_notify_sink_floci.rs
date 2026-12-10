//! C11-9 (IF11 contract §6) and the SINK11 sink checks through the real
//! `axiom` binary against Floci AWS 2.6.0: no SNS subscription made by a
//! sandbox has an endpoint other than the CLI's loopback sink; the sink
//! confirmed each subscription through its `SubscribeURL`; an alarm's
//! delivery lands in `sandbox show notifications`, which names the declared
//! targets that were *not* notified; the sink's port is stable across
//! `sandbox down` / `up`; `down` and `destroy` stop it.
//!
//! ```sh
//! AXIOM_INFRA_ENGINE_DIR=$HOME/axiom/engines SINK11_SCRATCH=$HOME/axiom/scratch/SINK11 \
//!   ws/elock.sh ws/cargo.sh test --test infra_notify_sink_floci -- --ignored --nocapture
//! ```
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

const MAIN: &str = r#"project(id: "shop.alerts", version: "1.0.0")
module shop.alerts

provider cloud(kind: ProviderKind.aws, default: true)

environment sandbox(mode: EnvironmentMode.emulated)

queue jobs(deadLetter: deadLetter(after: 5))

notification ops(channel: NotificationChannel.webhook, target: "https://hooks.example.invalid/ops")
notification oncall(channel: NotificationChannel.email, target: "oncall@shop.example")

alert dlq(metric: Metric.deadLetters(queue: Queues.jobs), above: 0, for: 1m, notify: [Notifications.ops, Notifications.oncall])
"#;

const DECLARED: [&str; 2] = ["https://hooks.example.invalid/ops", "oncall@shop.example"];

fn scratch() -> PathBuf {
    PathBuf::from(std::env::var("SINK11_SCRATCH").unwrap_or_else(|_| std::env::temp_dir().join("sink11").display().to_string()))
}

struct Proj {
    dir: PathBuf,
    home: PathBuf,
}

impl Proj {
    fn new() -> Proj {
        let base = scratch().join(format!("c11-9-{}", std::process::id()));
        let dir = base.join("infra");
        let home = base.join(".home");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(dir.join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
        std::fs::write(dir.join("main.acore"), MAIN).unwrap();
        Proj { dir: dir.canonicalize().unwrap(), home }
    }

    fn axiom(&self, args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_axiom-cli"));
        c.current_dir(&self.dir)
            .arg("infra")
            .arg("--json")
            .args(args)
            .env("CI", "true")
            .env("HOME", &self.home)
            .env("NO_COLOR", "1")
            .env("AXIOM_TELEMETRY", "0")
            .env("AXIOM_NO_UPDATE_CHECK", "1")
            .env("AXIOM_CLOUD_URL", "http://invalid.invalid");
        if let Ok(d) = std::env::var("AXIOM_INFRA_ENGINE_DIR") {
            c.env("AXIOM_INFRA_ENGINE_DIR", d);
        }
        let t = Instant::now();
        let out = c.output().unwrap();
        eprintln!("[sink11] axiom infra {args:?} → {} in {} ms", out.status, t.elapsed().as_millis());
        out
    }

    fn ok(&self, args: &[&str]) -> Value {
        let out = self.axiom(args);
        let v: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        assert!(out.status.success(), "{args:?}: {}\nstderr: {}", serde_json::to_string_pretty(&v).unwrap(), String::from_utf8_lossy(&out.stderr));
        v
    }

    fn sandbox_dir(&self) -> PathBuf {
        self.dir.join(".axiom/infrastructure/.sandbox/sandbox")
    }

    fn sink_record(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.sandbox_dir().join("notify-sink.json")).unwrap()).unwrap()
    }
}

/// Destroys the sandbox even when the test fails.
struct Destroy<'a>(&'a Proj);
impl Drop for Destroy<'_> {
    fn drop(&mut self) {
        let _ = self.0.axiom(&["sandbox", "destroy", "--env", "sandbox"]);
    }
}

struct Aws {
    host: String,
    region: String,
    key: infra_sandbox::sigv4::AccessKey,
}

impl Aws {
    fn from_env(v: &Value) -> Aws {
        let vars = &v["variables"];
        Aws {
            host: vars["AWS_ENDPOINT_URL"].as_str().unwrap().trim_start_matches("http://").to_owned(),
            region: vars["AWS_REGION"].as_str().unwrap().to_owned(),
            key: infra_sandbox::sigv4::AccessKey::new(vars["AWS_ACCESS_KEY_ID"].as_str().unwrap(), vars["AWS_SECRET_ACCESS_KEY"].as_str().unwrap()),
        }
    }

    async fn query(&self, service: &str, params: &[(&str, &str)]) -> String {
        let q: Vec<(String, String)> = params.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        let r = infra_sandbox::http::signed(&infra_sandbox::http::loopback_client(Duration::from_secs(20)), &self.host, "GET", "/", &q, &[], &[], vec![], service, &self.region, &self.key).await.unwrap();
        assert!(r.status < 300, "{service} {params:?}: {} {}", r.status, r.text());
        r.text()
    }
}

/// Every `<tag>…</tag>` value in a Query-protocol XML answer.
fn all(xml: &str, tag: &str) -> Vec<String> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    xml.split(&open).skip(1).filter_map(|s| s.split_once(&close).map(|(v, _)| v.replace("&amp;", "&"))).collect()
}

fn records(p: &Proj) -> Value {
    p.ok(&["sandbox", "show", "notifications", "--env", "sandbox", "--limit", "500"])
}

#[test]
#[ignore = "needs floci"]
fn c11_9_sandbox_subscribes_only_the_loopback_sink() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let p = Proj::new();
    let _destroy = Destroy(&p);

    let up = p.ok(&["sandbox", "up", "--env", "sandbox"]);
    eprintln!("[sink11] classes: {}", up["classes"]);
    let applied = p.ok(&["apply", "--env", "sandbox"]);
    assert_eq!(applied["complete"], true, "{applied}");
    let port = p.sink_record()["port"].as_u64().expect("the sink recorded its port");
    let sink = format!("http://127.0.0.1:{port}/notify/");

    // C11-9: every subscription on the emulator is the loopback sink, and
    // none is a declared target.
    let aws = Aws::from_env(&p.ok(&["sandbox", "env", "--env", "sandbox"]));
    let subs = rt.block_on(aws.query("sns", &[("Action", "ListSubscriptions"), ("Version", "2010-03-31")]));
    let endpoints = all(&subs, "Endpoint");
    let protocols = all(&subs, "Protocol");
    let arns = all(&subs, "SubscriptionArn");
    eprintln!("[sink11] subscriptions: {endpoints:?} {protocols:?} {arns:?}");
    assert_eq!(endpoints.len(), 2, "one subscription per notification: {subs}");
    for (e, proto) in endpoints.iter().zip(&protocols) {
        assert!(e.starts_with(&sink), "{e} is not the loopback sink {sink}");
        assert_eq!(proto, "http");
        assert!(!DECLARED.contains(&e.as_str()));
    }
    assert!(endpoints.iter().any(|e| e.starts_with(&format!("{sink}ops?"))) && endpoints.iter().any(|e| e.starts_with(&format!("{sink}oncall?"))));
    // The sink confirmed both through their SubscribeURL.
    assert!(arns.iter().all(|a| a.starts_with("arn:")), "unconfirmed subscription: {arns:?}");
    let shown = records(&p);
    let items = shown["items"].as_array().unwrap();
    let confirmations: Vec<&Value> = items.iter().filter(|r| r["kind"] == "confirmation").collect();
    assert_eq!(confirmations.len(), 2, "{shown}");
    assert!(confirmations.iter().all(|r| r["confirmed"] == true), "{shown}");
    let notes: Vec<&str> = shown["notes"].as_array().unwrap().iter().map(|n| n.as_str().unwrap()).collect();
    for t in DECLARED {
        assert!(notes.contains(&format!("Notifications were delivered to the local sink, not to `{t}`.").as_str()), "{notes:?}");
    }
    // The notification rows read back as confirmed, not awaiting.
    let status = p.ok(&["status", "--env", "sandbox"]);
    assert_eq!(status["environments"][0]["awaitingConfirmation"], serde_json::json!([]), "{status}");

    // A dead letter: the alarm goes to ALARM and its delivery reaches the
    // sink for both notifications (DC11-13 timing; 150 s ceiling).
    let queues = rt.block_on(aws.query("sqs", &[("Action", "ListQueues"), ("Version", "2012-11-05")]));
    let urls = all(&queues, "QueueUrl");
    eprintln!("[sink11] queues: {urls:?}");
    let dlq = urls.iter().find(|u| u.contains("dead") || u.contains("dlq") || u.contains("-dl")).unwrap_or_else(|| panic!("no dead-letter queue in {urls:?}"));
    rt.block_on(aws.query("sqs", &[("Action", "SendMessage"), ("Version", "2012-11-05"), ("QueueUrl", dlq), ("MessageBody", "dead")]));
    let t = Instant::now();
    let alarms = loop {
        let v = records(&p);
        let alarms: Vec<Value> = v["items"].as_array().unwrap().iter().filter(|r| r["kind"] == "notification" && r["state"] == "ALARM").cloned().collect();
        if alarms.len() >= 2 {
            break alarms;
        }
        assert!(t.elapsed() < Duration::from_secs(150), "no ALARM delivery after 150 s: {v}");
        std::thread::sleep(Duration::from_secs(5));
    };
    eprintln!("[sink11] ALARM delivered to the sink after {} s: {}", t.elapsed().as_secs(), alarms[0]);
    let mut names: Vec<&str> = alarms.iter().map(|r| r["notification"].as_str().unwrap()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names, ["oncall", "ops"]);
    assert!(alarms.iter().all(|r| r["provider"] == "aws" && r["payload"]["Message"]["NewStateValue"] == "ALARM"));

    // Stable port: down stops the sink, up starts it on the same port.
    let pid = p.sink_record()["pid"].as_i64().expect("pid recorded") as i32;
    let down = p.ok(&["sandbox", "down", "--env", "sandbox"]);
    assert!(down["stoppedPids"].as_array().unwrap().iter().any(|x| x.as_i64() == Some(pid as i64)), "{down}");
    assert!(unsafe { libc::kill(pid, 0) } != 0, "sink {pid} still alive after down");
    p.ok(&["sandbox", "up", "--env", "sandbox"]);
    assert_eq!(p.sink_record()["port"].as_u64(), Some(port), "the sink's port is stable per sandbox");
    let pid2 = p.sink_record()["pid"].as_i64().unwrap() as i32;
    assert_ne!(pid, pid2);
    let destroyed = p.ok(&["sandbox", "destroy", "--env", "sandbox"]);
    assert!(destroyed["stoppedPids"].as_array().unwrap().iter().any(|x| x.as_i64() == Some(pid2 as i64)), "{destroyed}");
    assert!(unsafe { libc::kill(pid2, 0) } != 0, "sink {pid2} still alive after destroy");
    assert!(!Path::new(&p.sandbox_dir()).exists());
}
