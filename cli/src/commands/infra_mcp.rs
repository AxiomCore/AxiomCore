//! `axiom infra sandbox mcp`: a per-sandbox MCP server for agents, on stdio,
//! read-only.
//!
//! The server speaks JSON-RPC 2.0, one message per line (the MCP stdio
//! transport), and offers exactly the read tools in [`TOOLS`] plus one
//! resource, the sandbox's last fidelity report. There are no write tools:
//! no reset, no put, no send, no purge, and no option that adds them. A call
//! to any other tool name is a protocol error.
//!
//! Every data tool goes through [`super::infra_show::show_document`], the
//! same read path as `axiom infra sandbox show --json` and the Inspector API:
//! queues are peeked (receive counts unchanged), objects are read up to the
//! preview limit, collections are scanned a page at a time. Secrets and
//! captured mail are not offered. No secret value is part of any document,
//! and as a second guard every outgoing message is scrubbed of the
//! sandbox's minted keys and of AWS credential variables in this process's
//! environment before it is written.
//!
//! The emulator's own MCP endpoint is never used or exposed.
//!
//! Hosted sandboxes (`--cloud`) are not available in this CLI and are
//! refused before the server starts.
use super::infra_engine::{self as eng, Fail, Project};
use super::infra_show::{self as show, ShowRequest, Target};
use infra_model::enums::{ProviderKind, ResourceKind};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// MCP protocol revision this server implements.
pub const PROTOCOL_VERSION: &str = "2025-06-18";
/// The tools, all read-only.
pub const TOOLS: [&str; 5] = ["list_resources", "bucket_list", "bucket_read", "queue_peek", "collection_scan"];
/// Largest message written (a tool result is cut to fit).
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// Most items one call returns.
pub const MAX_ITEMS: u32 = 100;
/// Default items per call.
const DEFAULT_ITEMS: u32 = 20;
/// Shortest credential value scrubbed (shorter strings are not keys).
const MIN_SECRET_LEN: usize = 8;
/// Process variables whose values are scrubbed from every message.
const CREDENTIAL_VARIABLES: [&str; 4] = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN", "AWS_SECURITY_TOKEN"];
/// What replaces a scrubbed value.
pub const REDACTED: &str = "[redacted]";

/// One server: the project folder it was started in and the environment.
pub struct Server {
    start: PathBuf,
    env: Option<String>,
}

fn tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {"type": "object", "properties": properties, "required": required, "additionalProperties": false},
        "annotations": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false},
    })
}

/// The `tools/list` result.
pub fn tool_list() -> Value {
    let resource = json!({"type": "string", "description": "Logical id (`bucket.uploads`) or a bare name unique across kinds"});
    let limit = json!({"type": "integer", "minimum": 1, "maximum": MAX_ITEMS, "description": "Most items to return"});
    let next = json!({"type": "string", "description": "Continuation token from the previous page"});
    json!({"tools": [
        tool("list_resources", "List the project's resources in this sandbox environment: logical id, kind, provider and the tool that reads each. Reads the plan only.", json!({}), &[]),
        tool("bucket_list", "List objects in a sandbox bucket, a page at a time. Read-only.",
            json!({"resource": resource, "prefix": {"type": "string", "description": "Only keys starting with this prefix"}, "limit": limit, "next": next}), &["resource"]),
        tool("bucket_read", "Read one object from a sandbox bucket: content type, size and, for text, the first 64 KiB. Read-only.",
            json!({"resource": resource, "key": {"type": "string", "description": "Object key"}}), &["resource", "key"]),
        tool("queue_peek", "Peek at messages waiting in a sandbox queue without receiving them: receive counts and visibility are unchanged, receipt handles are not shown. AWS queues only.",
            json!({"resource": resource, "limit": limit}), &["resource"]),
        tool("collection_scan", "Scan the items of a sandbox collection a page at a time, or query one partition with `key`. Read-only.",
            json!({"resource": resource, "key": {"type": "string", "description": "Partition key value (query instead of scan)"}, "limit": limit, "next": next}), &["resource"]),
    ]})
}

fn rpc_result(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_error(id: &Value, code: i64, message: impl Into<String>) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message.into()}})
}

fn tool_error(fail: &Fail) -> Value {
    json!({"content": [{"type": "text", "text": format!("{}: {}", fail.code, fail.message)}], "isError": true})
}

fn tool_ok(doc: Value) -> Value {
    let text = serde_json::to_string(&doc).unwrap_or_default();
    json!({"content": [{"type": "text", "text": text}], "structuredContent": doc, "isError": false})
}

fn refuse(message: impl Into<String>) -> Fail {
    Fail::new("AXINFRA_MCP_REQUEST", message)
}

fn arg_str(args: &Value, name: &str) -> Result<Option<String>, Fail> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(refuse(format!("`{name}` must be a string"))),
    }
}

fn arg_limit(args: &Value) -> Result<u32, Fail> {
    match args.get("limit") {
        None | Some(Value::Null) => Ok(DEFAULT_ITEMS),
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=MAX_ITEMS as u64).contains(n))
            .map(|n| n as u32)
            .ok_or_else(|| refuse(format!("`limit` must be an integer from 1 to {MAX_ITEMS}"))),
    }
}

/// Refuse arguments a tool does not take, rather than ignore them.
fn check_args(args: &Value, allowed: &[&str]) -> Result<(), Fail> {
    match args {
        Value::Null => Ok(()),
        Value::Object(m) => match m.keys().find(|k| !allowed.contains(&k.as_str())) {
            Some(k) => Err(refuse(format!("unknown argument `{k}`"))),
            None => Ok(()),
        },
        _ => Err(refuse("arguments must be an object")),
    }
}

/// Cut a tool result's items until the whole message fits the bound.
fn bound(mut doc: Value) -> Value {
    let size = |d: &Value| serde_json::to_string(d).map(|s| s.len()).unwrap_or(0);
    // The result carries the document twice (text and structured content).
    while size(&doc) * 2 + 512 > MAX_RESPONSE_BYTES {
        let Some(items) = doc.get_mut("items").and_then(Value::as_array_mut) else { break };
        if items.pop().is_none() {
            break;
        }
        doc["truncated"] = Value::Bool(true);
    }
    doc
}

impl Server {
    pub fn new(start: &Path, env: Option<&str>) -> Self {
        Self { start: start.to_path_buf(), env: env.map(str::to_owned) }
    }

    /// Every credential value this server must never write: each string of
    /// each sandbox `credentials.json` of the project, and AWS credential
    /// variables of this process. Read before every message, so a reset's
    /// new keys are covered.
    pub fn secrets(&self) -> Vec<String> {
        let mut out = Vec::new();
        for var in CREDENTIAL_VARIABLES {
            if let Ok(v) = std::env::var(var) {
                out.push(v);
            }
        }
        if let Some(root) = super::infra_link::owning_root(&self.start) {
            let dir = root.join(".axiom/infrastructure/.sandbox");
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path().join("credentials.json");
                if let Some(v) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
                    collect_strings(&v, None, &mut out);
                }
            }
        }
        out.retain(|s| s.len() >= MIN_SECRET_LEN);
        out.sort_by_key(|s| std::cmp::Reverse(s.len()));
        out.dedup();
        out
    }

    /// Handle one incoming line. Returns the response line (scrubbed), or
    /// `None` for a notification.
    pub async fn handle_line(&self, line: &str) -> Option<String> {
        let response = match serde_json::from_str::<Value>(line) {
            Err(_) => Some(rpc_error(&Value::Null, -32700, "parse error")),
            Ok(msg) => self.handle(&msg).await,
        }?;
        Some(scrub(&serde_json::to_string(&response).unwrap_or_default(), &self.secrets()))
    }

    /// Handle one message.
    pub async fn handle(&self, msg: &Value) -> Option<Value> {
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            // A response from the client, or junk: nothing to answer unless it has an id.
            return msg.get("id").map(|id| rpc_error(id, -32600, "invalid request"));
        };
        let id = msg.get("id")?.clone(); // notifications get no response
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        Some(match method {
            "initialize" => {
                let version = params.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL_VERSION);
                let version = if version == PROTOCOL_VERSION || version == "2025-03-26" || version == "2024-11-05" { version } else { PROTOCOL_VERSION };
                rpc_result(&id, json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": false}, "resources": {"listChanged": false, "subscribe": false}},
                    "serverInfo": {"name": "axiom-infra-sandbox", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": "Read-only view of a local Axiom infrastructure sandbox. Tools list resources, list and read bucket objects, peek queues and scan collections. Nothing here changes the sandbox. Secret values and captured mail are not available.",
                }))
            }
            "ping" => rpc_result(&id, json!({})),
            "tools/list" => rpc_result(&id, tool_list()),
            "tools/call" => {
                let Some(name) = params.get("name").and_then(Value::as_str) else {
                    return Some(rpc_error(&id, -32602, "tools/call needs a tool `name`"));
                };
                if !TOOLS.contains(&name) {
                    return Some(rpc_error(&id, -32602, format!("unknown tool `{name}`; this server is read-only and offers {}", TOOLS.join(", "))));
                }
                let args = params.get("arguments").cloned().unwrap_or(Value::Null);
                match self.call(name, &args).await {
                    Ok(doc) => rpc_result(&id, tool_ok(bound(doc))),
                    Err(fail) => rpc_result(&id, tool_error(&fail)),
                }
            }
            "resources/list" => rpc_result(&id, json!({"resources": [{
                "uri": self.fidelity_uri(),
                "name": "fidelity",
                "title": "Sandbox fidelity report",
                "description": "How closely this sandbox matches the cloud: engine, per-resource class and probe results.",
                "mimeType": "application/json",
            }]})),
            "resources/templates/list" => rpc_result(&id, json!({"resourceTemplates": []})),
            "resources/read" => {
                let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
                if uri != self.fidelity_uri() {
                    return Some(rpc_error(&id, -32002, format!("resource not found: {uri}")));
                }
                match self.fidelity() {
                    Ok(text) => rpc_result(&id, json!({"contents": [{"uri": uri, "mimeType": "application/json", "text": text}]})),
                    Err(fail) => rpc_error(&id, -32002, format!("{}: {}", fail.code, fail.message)),
                }
            }
            _ => rpc_error(&id, -32601, format!("method not found: {method}")),
        })
    }

    fn fidelity_uri(&self) -> String {
        format!("axiom-sandbox://{}/fidelity", self.env.as_deref().unwrap_or("default"))
    }

    fn project(&self) -> Result<(Project, String), Fail> {
        let p = Project::load(&self.start)?;
        let env = p.environment(self.env.as_deref())?;
        p.emulated(&env)?;
        Ok((p, env))
    }

    fn fidelity(&self) -> Result<String, Fail> {
        let (p, env) = self.project()?;
        let path = super::infra_sandbox::sandbox_paths(p.root(), &env).fidelity();
        let bytes = std::fs::read(&path)
            .map_err(|_| Fail::new("AXINFRA_SANDBOX_NOT_READY", format!("no fidelity report for `{env}` yet; run `axiom infra sandbox up`")))?;
        let v: Value = serde_json::from_slice(&bytes).map_err(|e| refuse(format!("the fidelity report is not valid JSON: {e}")))?;
        Ok(serde_json::to_string_pretty(&v).unwrap_or_default())
    }

    /// Resolve a resource for a tool and check its kind (and, for queues,
    /// its provider) before anything is read.
    fn target(&self, p: &Project, args: &Value, want: ResourceKind, tool: &str) -> Result<String, Fail> {
        let input = arg_str(args, "resource")?.ok_or_else(|| refuse(format!("{tool} needs `resource`")))?;
        match show::resolve(p.plan(), &input)? {
            Target::Mail => Err(refuse("captured mail is not available over MCP; use `axiom infra sandbox show mail` at a terminal")),
            Target::Resource { id, kind } if kind != want => Err(refuse(format!("{id} is a {}; {tool} reads a {}", kind.as_str(), want.as_str()))),
            Target::Resource { id, .. } => Ok(id),
        }
    }

    async fn show(&self, req: ShowRequest) -> Result<Value, Fail> {
        let doc = show::show_document(&self.start, self.env.as_deref(), &req).await?;
        serde_json::to_value(doc).map_err(|e| refuse(e.to_string()))
    }

    /// Run one read tool.
    pub async fn call(&self, name: &str, args: &Value) -> Result<Value, Fail> {
        match name {
            "list_resources" => {
                check_args(args, &[])?;
                let (p, env) = self.project()?;
                let plan = p.plan();
                let resources: Vec<Value> = plan
                    .resources
                    .iter()
                    .map(|r| {
                        let provider = plan.provider(&r.provider).map(|x| x.kind.as_str()).unwrap_or("");
                        let tools: Vec<&str> = match r.kind {
                            ResourceKind::Bucket => vec!["bucket_list", "bucket_read"],
                            ResourceKind::Queue if provider == ProviderKind::Aws.as_str() => vec!["queue_peek"],
                            ResourceKind::Collection => vec!["collection_scan"],
                            _ => vec![],
                        };
                        json!({"resource": r.id, "kind": r.kind.as_str(), "provider": provider, "tools": tools})
                    })
                    .collect();
                Ok(json!({"format": "axiom-sandbox-mcp-resources/v1", "environment": env, "resources": resources}))
            }
            "bucket_list" => {
                check_args(args, &["resource", "prefix", "limit", "next"])?;
                let (p, _) = self.project()?;
                let id = self.target(&p, args, ResourceKind::Bucket, name)?;
                self.show(ShowRequest { resource: id, prefix: arg_str(args, "prefix")?, limit: arg_limit(args)?, next: arg_str(args, "next")?, ..Default::default() })
                    .await
            }
            "bucket_read" => {
                check_args(args, &["resource", "key"])?;
                let (p, _) = self.project()?;
                let id = self.target(&p, args, ResourceKind::Bucket, name)?;
                let key = arg_str(args, "key")?.filter(|k| !k.is_empty()).ok_or_else(|| refuse("bucket_read needs `key`"))?;
                self.show(ShowRequest { resource: id, object: Some(key), limit: 1, ..Default::default() }).await
            }
            "queue_peek" => {
                check_args(args, &["resource", "limit"])?;
                let (p, _) = self.project()?;
                let id = self.target(&p, args, ResourceKind::Queue, name)?;
                let base = p.plan().resource(&id).and_then(|r| p.plan().provider(&r.provider)).map(|x| x.kind.as_str());
                if base == Some(ProviderKind::Gcp.as_str()) {
                    return Err(refuse(format!("{id} is a GCP queue; queue_peek reads AWS queues only (a GCP pull would change delivery state)")));
                }
                let doc = self.show(ShowRequest { resource: id.clone(), limit: arg_limit(args)?, ..Default::default() }).await?;
                if doc.get("provider").and_then(Value::as_str) == Some(ProviderKind::Gcp.as_str()) {
                    return Err(refuse(format!("{id} is a GCP queue; queue_peek reads AWS queues only")));
                }
                Ok(doc)
            }
            "collection_scan" => {
                check_args(args, &["resource", "key", "limit", "next"])?;
                let (p, _) = self.project()?;
                let id = self.target(&p, args, ResourceKind::Collection, name)?;
                self.show(ShowRequest { resource: id, key: arg_str(args, "key")?, limit: arg_limit(args)?, next: arg_str(args, "next")?, ..Default::default() })
                    .await
            }
            other => Err(refuse(format!("unknown tool `{other}`"))),
        }
    }
}

/// Every string value of a credentials document except its `format`.
fn collect_strings(v: &Value, key: Option<&str>, out: &mut Vec<String>) {
    match v {
        Value::String(s) if key != Some("format") => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|x| collect_strings(x, None, out)),
        Value::Object(m) => m.iter().for_each(|(k, x)| collect_strings(x, Some(k), out)),
        _ => {}
    }
}

/// Replace every occurrence of each secret, and of its JSON-escaped form.
pub fn scrub(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_owned();
    for s in secrets {
        if s.len() < MIN_SECRET_LEN {
            continue;
        }
        out = out.replace(s.as_str(), REDACTED);
        let escaped = serde_json::to_string(s).unwrap_or_default();
        let escaped = escaped.trim_matches('"');
        if escaped != s {
            out = out.replace(escaped, REDACTED);
        }
    }
    out
}

/// `axiom infra sandbox mcp`: serve until stdin closes.
pub async fn serve(start: &Path, env: Option<&str>, cloud: bool, as_json: bool) -> anyhow::Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    if cloud {
        return eng::emit(
            "sandbox mcp",
            as_json,
            Err(Fail::new("AXINFRA_MCP_CLOUD", "hosted sandboxes are not available in this CLI; run the MCP server against a local sandbox (without --cloud)")),
        );
    }
    let server = Server::new(start, env);
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(reply) = server.handle_line(&line).await {
            stdout.write_all(reply.as_bytes()).await?;
            stdout.write_all(b"\n").await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> Server {
        Server::new(Path::new("/nonexistent-axiom-mcp-test"), None)
    }

    async fn call(s: &Server, msg: Value) -> Value {
        s.handle(&msg).await.expect("a response")
    }

    #[tokio::test]
    async fn tools_list_has_exactly_the_read_tools() {
        let r = call(&server(), json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).await;
        let names: Vec<&str> = r["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, TOOLS);
        for t in r["result"]["tools"].as_array().unwrap() {
            assert_eq!(t["annotations"]["readOnlyHint"], json!(true), "{t}");
            assert_eq!(t["annotations"]["destructiveHint"], json!(false), "{t}");
        }
    }

    #[tokio::test]
    async fn write_tools_cannot_be_called() {
        let s = server();
        for name in ["bucket_put", "queue_send", "queue_purge", "reset", "collection_put", "secret_read", "mail"] {
            let r = call(&s, json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": name, "arguments": {}}})).await;
            assert_eq!(r["error"]["code"], json!(-32602), "{name}: {r}");
        }
    }

    #[tokio::test]
    async fn notifications_get_no_reply_and_unknown_methods_fail() {
        let s = server();
        assert!(s.handle(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await.is_none());
        let r = call(&s, json!({"jsonrpc": "2.0", "id": "x", "method": "sampling/createMessage"})).await;
        assert_eq!(r["error"]["code"], json!(-32601));
        let r = call(&s, json!({"jsonrpc": "2.0", "id": 2, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}})).await;
        assert_eq!(r["result"]["protocolVersion"], json!("2025-03-26"));
        assert_eq!(r["result"]["capabilities"]["tools"]["listChanged"], json!(false));
        let parse: Value = serde_json::from_str(&s.handle_line("not json").await.unwrap()).unwrap();
        assert_eq!(parse["error"]["code"], json!(-32700));
        assert_eq!(parse["id"], Value::Null);
    }

    #[tokio::test]
    async fn tool_failures_are_results_not_crashes() {
        let r = call(&server(), json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "bucket_list", "arguments": {"resource": "uploads"}}})).await;
        assert_eq!(r["result"]["isError"], json!(true), "{r}");
    }

    #[test]
    fn scrub_removes_secrets_and_their_escaped_forms() {
        let secrets = vec!["AKIACANARY0000000001".to_owned(), "canary/secret+key\"quoted".to_owned(), "short".to_owned()];
        let text = serde_json::to_string(&json!({"a": "x AKIACANARY0000000001 y", "b": "canary/secret+key\"quoted", "c": "short"})).unwrap();
        let out = scrub(&text, &secrets);
        assert!(!out.contains("AKIACANARY"), "{out}");
        assert!(!out.contains("canary/secret"), "{out}");
        assert!(out.contains("short"), "short values are not keys: {out}");
        assert_eq!(out.matches(REDACTED).count(), 2, "{out}");
    }

    #[test]
    fn bound_cuts_items_to_fit() {
        let big = "x".repeat(64 * 1024);
        let doc = json!({"items": (0..40).map(|_| json!({"text": big})).collect::<Vec<_>>(), "truncated": false});
        let out = bound(doc);
        assert!(serde_json::to_string(&out).unwrap().len() * 2 < MAX_RESPONSE_BYTES);
        assert_eq!(out["truncated"], json!(true));
    }

    #[test]
    fn limits_and_unknown_arguments_are_refused() {
        assert!(arg_limit(&json!({"limit": 0})).is_err());
        assert!(arg_limit(&json!({"limit": MAX_ITEMS + 1})).is_err());
        assert_eq!(arg_limit(&json!({})).unwrap(), DEFAULT_ITEMS);
        assert!(check_args(&json!({"resource": "a", "delete": true}), &["resource"]).is_err());
    }
}
