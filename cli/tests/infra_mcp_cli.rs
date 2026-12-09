//! `axiom infra sandbox mcp` (IF18 C18-4, offline part): a scripted stdio
//! session against a project with no running sandbox.
//!
//! The live part (a Floci sandbox: queue counts unchanged by `queue_peek`,
//! bounded reads, the deployer key never in a reply) runs under the emulator
//! lock from a script, not here: tests never start an emulator.

use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// Canary credential values: written where the sandbox keeps its keys and
/// put in the process environment. No reply may contain them.
const CANARY_KEY_ID: &str = "AKIACANARYKEYID00001";
const CANARY_SECRET: &str = "canarySecretAccessKey/0123456789+abcdefgh";
const CANARY_ENV: &str = "canaryEnvironmentSecret-9f8e7d6c";

const MAIN: &str = r#"project(id: "mcpcheck.infra", version: "1.0.0")
module mcpcheck.infra

provider cloud(kind: ProviderKind.aws, default: true)

bucket uploads(access: BucketAccess.private)
queue orders(visibility: 30s)
collection sessions(key: .id)
secret paymentKey(purpose: SecretPurpose.authenticateHttp)

environment sandbox(mode: EnvironmentMode.emulated)
"#;

fn project(dir: &Path) {
    std::fs::write(dir.join("AxiomDeps.toml"), "type = \"infrastructure\"\ntargets = [\"server\"]\n").unwrap();
    std::fs::write(dir.join("main.acore"), MAIN).unwrap();
    let sbx = dir.join(".axiom/infrastructure/.sandbox/sandbox");
    std::fs::create_dir_all(&sbx).unwrap();
    let creds = json!({
        "format": "axiom-sandbox-credentials/v1",
        "deployer": {"accessKeyId": CANARY_KEY_ID, "secretAccessKey": CANARY_SECRET},
        "presignSecret": "canaryPresignSecret-00000000000000000000",
        "receiptHandleSecret": "canaryReceiptSecret-00000000000000000000",
    });
    std::fs::write(sbx.join("credentials.json"), serde_json::to_vec(&creds).unwrap()).unwrap();
}

fn command(dir: &Path, args: &[&str]) -> Command {
    let home = dir.parent().unwrap().join(".home");
    std::fs::create_dir_all(&home).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_axiom-cli"));
    cmd.current_dir(dir)
        .args(args)
        .env("CI", "true")
        .env("HOME", &home)
        .env("NO_COLOR", "1")
        .env("AXIOM_TELEMETRY", "0")
        .env("AXIOM_NO_UPDATE_CHECK", "1")
        .env("AXIOM_CLOUD_URL", "http://invalid.invalid")
        .env("AWS_SECRET_ACCESS_KEY", CANARY_ENV)
        .env_remove("AXIOM_INFRA_GCP_ENDPOINT")
        .env_remove("DATABASE_URL");
    cmd
}

/// Run one session: write every message, close stdin, read every reply.
fn session(dir: &Path, messages: &[Value]) -> (Vec<Value>, Output) {
    let mut child = command(dir, &["infra", "sandbox", "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        for m in messages {
            writeln!(stdin, "{}", serde_json::to_string(m).unwrap()).unwrap();
        }
    }
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    for secret in [CANARY_KEY_ID, CANARY_SECRET, CANARY_ENV, "canaryPresignSecret", "canaryReceiptSecret"] {
        assert!(!stdout.contains(secret), "a credential reached a reply: {stdout}");
        assert!(!String::from_utf8_lossy(&out.stderr).contains(secret), "a credential reached stderr");
    }
    let replies = stdout.lines().map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}"))).collect();
    (replies, out)
}

fn by_id(replies: &[Value], id: i64) -> &Value {
    replies.iter().find(|r| r["id"] == json!(id)).unwrap_or_else(|| panic!("no reply {id}: {replies:?}"))
}

fn call(id: i64, name: &str, arguments: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": arguments}})
}

#[test]
fn scripted_session_is_read_only_and_never_leaks_credentials() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("infra");
    std::fs::create_dir_all(&dir).unwrap();
    project(&dir);
    let (replies, out) = session(
        &dir,
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            call(3, "list_resources", json!({})),
            call(4, "bucket_list", json!({"resource": "uploads"})),
            call(5, "bucket_put", json!({"resource": "uploads", "key": "x", "text": "y"})),
            call(6, "queue_purge", json!({"resource": "orders"})),
            // Arguments that would be echoed carry the canaries.
            call(7, CANARY_SECRET, json!({})),
            call(8, "bucket_list", json!({"resource": CANARY_KEY_ID})),
            call(9, "bucket_read", json!({"resource": "orders", "key": "k"})),
            call(10, "collection_scan", json!({"resource": "paymentKey"})),
            call(11, "queue_peek", json!({"resource": "mail"})),
            call(12, "bucket_list", json!({"resource": "uploads", "limit": 1000})),
            call(13, "bucket_list", json!({"resource": "uploads", "delete": true})),
            json!({"jsonrpc": "2.0", "id": 14, "method": "resources/list"}),
            json!({"jsonrpc": "2.0", "id": 15, "method": "resources/read", "params": {"uri": "axiom-sandbox://default/fidelity"}}),
            json!({"jsonrpc": "2.0", "id": 16, "method": "ping"}),
        ],
    );
    assert!(out.status.success(), "status {}: {}", out.status, String::from_utf8_lossy(&out.stderr));
    // One reply per request, none for the notification.
    assert_eq!(replies.len(), 16, "{replies:?}");

    let init = &by_id(&replies, 1)["result"];
    assert_eq!(init["protocolVersion"], json!("2025-06-18"));
    assert_eq!(init["serverInfo"]["name"], json!("axiom-infra-sandbox"));

    let tools: Vec<&str> = by_id(&replies, 2)["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(tools, ["list_resources", "bucket_list", "bucket_read", "queue_peek", "collection_scan"]);

    // The plan is read offline.
    let list = &by_id(&replies, 3)["result"];
    assert_eq!(list["isError"], json!(false), "{list}");
    let res = &list["structuredContent"]["resources"];
    let row = |id: &str| res.as_array().unwrap().iter().find(|r| r["resource"] == json!(id)).cloned().unwrap_or_else(|| panic!("{id}: {res}"));
    assert_eq!(row("bucket.uploads")["tools"], json!(["bucket_list", "bucket_read"]));
    assert_eq!(row("queue.orders")["tools"], json!(["queue_peek"]));
    assert_eq!(row("collection.sessions")["tools"], json!(["collection_scan"]));
    assert_eq!(row("secret.paymentKey")["tools"], json!([]));

    // Nothing applied, no sandbox: a data tool reports it as a tool error.
    let r4 = &by_id(&replies, 4)["result"];
    assert_eq!(r4["isError"], json!(true), "{r4}");
    let t4 = r4["content"][0]["text"].as_str().unwrap();
    assert!(t4.contains("not applied yet") || t4.contains("AXINFRA_SANDBOX_NOT_READY"), "{r4}");

    // Write tools do not exist.
    for id in [5, 6, 7] {
        assert_eq!(by_id(&replies, id)["error"]["code"], json!(-32602), "{}", by_id(&replies, id));
    }
    // An echoed canary is scrubbed.
    assert!(by_id(&replies, 7)["error"]["message"].as_str().unwrap().contains("[redacted]"));
    assert!(by_id(&replies, 8)["result"]["content"][0]["text"].as_str().unwrap().contains("[redacted]"), "{}", by_id(&replies, 8));

    // Kind checks happen before any engine read.
    let text = |id: i64| by_id(&replies, id)["result"]["content"][0]["text"].as_str().unwrap().to_owned();
    assert!(text(9).contains("queue.orders is a queue; bucket_read reads a bucket"), "{}", text(9));
    assert!(text(10).contains("secret.paymentKey is a secret"), "{}", text(10));
    assert!(text(11).contains("captured mail is not available"), "{}", text(11));
    assert!(text(12).contains("`limit` must be an integer from 1 to 100"), "{}", text(12));
    assert!(text(13).contains("unknown argument `delete`"), "{}", text(13));

    assert_eq!(by_id(&replies, 14)["result"]["resources"][0]["uri"], json!("axiom-sandbox://default/fidelity"));
    assert!(by_id(&replies, 15)["error"]["message"].as_str().unwrap().contains("no fidelity report"), "{}", by_id(&replies, 15));
    assert_eq!(by_id(&replies, 16)["result"], json!({}));

    // Nothing was written into the project but what the test wrote.
    let sbx = dir.join(".axiom/infrastructure/.sandbox/sandbox");
    let names: Vec<String> = std::fs::read_dir(&sbx).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(names, ["credentials.json"]);
    assert!(!dir.join(".axiom/infrastructure/state").exists());
}

#[test]
fn hosted_sandboxes_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("infra");
    std::fs::create_dir_all(&dir).unwrap();
    project(&dir);
    let out = command(&dir, &["infra", "sandbox", "mcp", "--cloud"]).stdin(Stdio::null()).output().unwrap();
    assert!(!out.status.success());
    let all = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(all.contains("AXINFRA_MCP_CLOUD"), "{all}");
}
