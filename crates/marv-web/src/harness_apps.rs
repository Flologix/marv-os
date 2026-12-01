//! Google's apps (Gmail, Calendar, Drive) for a Claude Code chat, served by Marv: each on a Unix socket of its own,
//! joined to Claude Code's stdio by `<marv> __mesh-mcp <socket>`, as the mesh is ([`crate::harness_mesh`]).
//!
//! - **Why:** Google asks before it hands over mail from outside your organization (or makes a change), and asks in
//!   its own shape (`structuredContent.inputRequiredResult`, a `requestedSchema` that isn't a JSON Schema). Claude
//!   Code reached Google directly, couldn't show that question and answered "cancel" at once, so a read of such an
//!   email ended in "Action canceled. The user declined the confirmation request." without the person seeing a thing
//!   (2026-12-01). Marv understands Google's question ([`marv_mcp::input`]).
//! - **The question** goes to Claude Code as a standard `elicitation/create` (a form with one choice: Google's own
//!   "Allow once", "Always allow this tool", "Don't allow", "Don't allow" chosen to start with), which it shows in its
//!   terminal, and the answer goes back to Google. A Claude Code that doesn't say it can ask (or a headless run,
//!   where no one sees its terminal) gets the question as Marv's "gmail asks" card instead ([`AskThePerson`]).
//! - **Which apps:** a personal app on Google's servers that Marv is signed in to. Calls go through Marv's login,
//!   here in Marv: Claude Code never holds Marv's tokens. Any other app, or one Marv isn't signed in to, Claude Code
//!   reaches on its own as before ([`crate::claude_code::person_servers`]).
//! - The tools keep their names (`mcp__gmail__get_message`), so Claude Code's own permission prompts and rules apply
//!   as before; Marv adds none of its own, except Google's question.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use marv_mcp::config::{Include, McpServerConfig, McpTransport, ServerSource, load_mcp_config};
use marv_mcp::input::Confirmation;
use marv_mcp::manager::{CONNECT_TIMEOUT, LOGIN_TIMEOUT, ManagerOptions, McpManager};
use marv_mcp::oauth_store::{McpTokenStore, login_key};
use marv_mcp::tool::{Confirmer, McpTool};
use marv_session::mcp_tools::AskThePerson;
use marv_tools::Approver;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::host::ChatSpec;

/// The apps Marv serves a chat: dropping it stops them and removes their sockets.
pub struct AppsMcp {
    /// Each app's name in Claude Code's config, and its socket.
    pub servers: Vec<(String, PathBuf)>,
    manager: Arc<McpManager>,
    stop: CancellationToken,
}

impl Drop for AppsMcp {
    fn drop(&mut self) {
        self.stop.cancel();
        self.manager.kill();
        for (_, socket) in &self.servers {
            let _ = std::fs::remove_file(socket);
        }
    }
}

/// Whether `url` is one of Google's MCP servers (`gmailmcp.googleapis.com`), which ask in their own shape.
pub fn asks_in_googles_shape(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = host.split(':').next().unwrap_or_default().to_ascii_lowercase();
    host.ends_with(".googleapis.com")
}

/// The chat's apps Marv serves ([`serve`]): its personal ones on Google's servers, not switched off for the chat, that
/// Marv is signed in to.
pub fn marv_served(spec: &ChatSpec) -> Vec<McpServerConfig> {
    if !spec.sources.contains(&marv_session::sources::Source::User) {
        return Vec::new();
    }
    let env: marv_mcp::Env = marv_core::process::vars().into_iter().collect();
    let logins = McpTokenStore::new(spec.config_dir.join("mcp-tokens.json"));
    let include = Include { personal: true, project: false };
    load_mcp_config(&spec.root, &spec.config_dir, &env, include)
        .servers
        .into_iter()
        .filter(|s| {
            let off = spec.mcp_off.contains(&s.name) || spec.devices_off.contains(&format!("mcp:{}", s.name));
            let McpTransport::Http { url, .. } = &s.transport else { return false };
            !off && s.source == ServerSource::Personal
                && s.name != crate::harness_mesh::SERVER
                && asks_in_googles_shape(url)
                && logins.get(&login_key(s.source, url, "")).is_some()
        })
        .collect()
}

/// Serves `servers` (from [`marv_served`]) on sockets in `dir` (made 0700): None when there are none or one can't be
/// made. `ask_in_terminal`: Claude Code shows the questions (a terminal chat); else they're Marv's cards, through
/// `approver`.
pub fn serve(
    spec: &ChatSpec,
    servers: Vec<McpServerConfig>,
    dir: &Path,
    approver: Option<Arc<dyn Approver>>,
    ask_in_terminal: bool,
) -> Option<AppsMcp> {
    if servers.is_empty() {
        return None;
    }
    marv_sandbox::runtime::private_folder(dir).ok()?;
    let names: Vec<String> = servers.iter().map(|s| s.name.clone()).collect();
    let env: marv_mcp::Env = marv_core::process::vars().into_iter().collect();
    let manager = McpManager::new(
        servers,
        ManagerOptions {
            root: spec.root.clone(),
            project_key: marv_session::paths::project_key(&spec.root),
            home: marv_session::paths::home_dir(),
            version: env!("CARGO_PKG_VERSION").into(),
            trust: Some(marv_mcp::trust::McpTrust::new(spec.config_dir.join("mcp-trust.json"))),
            logins: Some(McpTokenStore::new(spec.config_dir.join("mcp-tokens.json"))),
            env,
            connect_timeout: CONNECT_TIMEOUT,
            login_timeout: LOGIN_TIMEOUT,
        },
    );
    let starting = manager.clone();
    tokio::spawn(async move { starting.start().await });
    let stop = CancellationToken::new();
    // A new name each time: a chat's terminal before this one removes its own.
    let tag = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let mut served = Vec::new();
    for (i, name) in names.into_iter().enumerate() {
        let socket = dir.join(format!("apps-{tag}-{i}.sock"));
        let _ = std::fs::remove_file(&socket);
        let Ok(listener) = marv_fs::local_socket::bind_private(&socket) else {
            stop.cancel();
            manager.kill();
            return None;
        };
        let server = Server { name: name.clone(), manager: manager.clone(), approver: approver.clone(), ask_in_terminal };
        tokio::spawn(accept(listener, Arc::new(server), stop.clone()));
        served.push((name, socket));
    }
    Some(AppsMcp { servers: served, manager, stop })
}

/// One app as Claude Code sees it.
struct Server {
    name: String,
    manager: Arc<McpManager>,
    approver: Option<Arc<dyn Approver>>,
    ask_in_terminal: bool,
}

async fn accept(listener: marv_fs::local_socket::Listener, server: Arc<Server>, stop: CancellationToken) {
    loop {
        let stream = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(_) => return,
            },
            _ = stop.cancelled() => return,
        };
        tokio::spawn(connection(stream, server.clone(), stop.child_token()));
    }
}

/// Claude Code's end of one connection: what Marv sends it, its answers to Marv's questions, and whether it can ask.
struct Peer {
    out: mpsc::UnboundedSender<String>,
    waiting: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    next: AtomicU64,
    /// It said it can show a form (`initialize`'s `capabilities.elicitation`).
    asks: AtomicBool,
    /// Calls running, by their request id: Claude Code's `notifications/cancelled` stops one.
    calls: Mutex<HashMap<String, CancellationToken>>,
}

impl Peer {
    fn send(&self, message: Value) {
        let _ = self.out.send(message.to_string());
    }

    /// Asks Claude Code (`method`, `params`) and waits for its answer: None if the call is stopped or it goes.
    async fn request(&self, method: &str, params: Value, cancel: &CancellationToken) -> Option<Value> {
        let id = json!(format!("marv-{}", self.next.fetch_add(1, Ordering::SeqCst)));
        let (tx, rx) = oneshot::channel();
        lock(&self.waiting).insert(id_key(&id), tx);
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let answer = tokio::select! {
            answer = rx => answer.ok(),
            _ = cancel.cancelled() => None,
        };
        lock(&self.waiting).remove(&id_key(&id));
        answer
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

async fn connection(stream: marv_fs::local_socket::Stream, server: Arc<Server>, stop: CancellationToken) {
    let (read, mut write) = stream.into_split();
    let (out, mut outgoing) = mpsc::unbounded_channel::<String>();
    let peer = Arc::new(Peer {
        out,
        waiting: Mutex::default(),
        next: AtomicU64::new(1),
        asks: AtomicBool::new(false),
        calls: Mutex::default(),
    });
    let writing = stop.clone();
    tokio::spawn(async move {
        loop {
            let line = tokio::select! {
                line = outgoing.recv() => match line {
                    Some(line) => line,
                    None => return,
                },
                _ = writing.cancelled() => return,
            };
            if write.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                return;
            }
        }
    });
    let mut lines = BufReader::new(read).lines();
    loop {
        let line = tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(line)) => line,
                _ => break,
            },
            _ = stop.cancelled() => break,
        };
        let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
        let id = message.get("id").filter(|id| !id.is_null()).cloned();
        match (message.get("method").and_then(Value::as_str), id) {
            // An answer to Marv's question.
            (None, Some(id)) => {
                if let Some(tx) = lock(&peer.waiting).remove(&id_key(&id)) {
                    let _ = tx.send(message);
                }
            }
            (Some("notifications/cancelled"), None) => {
                let id = id_key(&message["params"]["requestId"]);
                if let Some(call) = lock(&peer.calls).remove(&id) {
                    call.cancel();
                }
            }
            (Some(_), Some(id)) => {
                let (server, peer, cancel) = (server.clone(), peer.clone(), stop.child_token());
                lock(&peer.calls).insert(id_key(&id), cancel.clone());
                tokio::spawn(async move {
                    let reply = answer(&message, &server, &peer, &cancel).await;
                    lock(&peer.calls).remove(&id_key(&id));
                    peer.send(reply);
                });
            }
            _ => {}
        }
    }
    // Gone: its questions get no answer, its calls stop.
    stop.cancel();
}

/// A JSON-RPC id as a map key (a number and a string stay apart).
fn id_key(id: &Value) -> String {
    id.to_string()
}

/// The reply to one request from Claude Code.
async fn answer(request: &Value, server: &Server, peer: &Peer, cancel: &CancellationToken) -> Value {
    let id = request["id"].clone();
    let result = match request["method"].as_str().unwrap_or_default() {
        "initialize" => {
            let elicitation = &request["params"]["capabilities"]["elicitation"];
            // `{}` (the first revisions) or with `form`: a form it can show; `url` alone isn't.
            let form = elicitation.as_object().is_some_and(|e| e.is_empty() || e.contains_key("form"));
            peer.asks.store(form, Ordering::SeqCst);
            json!({
                "protocolVersion": request["params"]["protocolVersion"].as_str().unwrap_or(marv_mcp::jsonrpc::PROTOCOL_VERSION),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": server.name, "version": env!("CARGO_PKG_VERSION")},
            })
        }
        "ping" => json!({}),
        "tools/list" => {
            server.manager.ready().await;
            let tools: Vec<Value> = server.tools().iter().map(listed).collect();
            json!({"tools": tools})
        }
        "tools/call" => {
            let name = request["params"]["name"].as_str().unwrap_or_default();
            let args: Map<String, Value> = request["params"]["arguments"].as_object().cloned().unwrap_or_default();
            server.manager.ready().await;
            let Some(tool) = server.tools().into_iter().find(|t| t.info.name == name) else {
                let message = format!("{} has no tool {name}.", server.name);
                return json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": message}});
            };
            let label = tool.label(&args);
            let in_terminal = AskInTerminal { peer, cancel: cancel.clone() };
            let card = AskThePerson { approver: server.approver.clone(), label };
            let confirmer: &dyn Confirmer =
                if server.ask_in_terminal && peer.asks.load(Ordering::SeqCst) { &in_terminal } else { &card };
            match tool.run_asking(args, cancel.clone(), confirmer).await {
                Ok(r) => json!({"content": [{"type": "text", "text": r.output}], "isError": r.is_error}),
                Err(e) => json!({"content": [{"type": "text", "text": e}], "isError": true}),
            }
        }
        _ => {
            let message = format!("Marv's {} server doesn't do that.", server.name);
            return json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": message}});
        }
    };
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

impl Server {
    /// This app's tools, as Marv has them.
    fn tools(&self) -> Vec<McpTool> {
        self.manager.tools().iter().filter(|t| t.server == self.name).cloned().collect()
    }
}

/// A tool as `tools/list` gives it: the server's own name, description, schema and hints.
fn listed(tool: &McpTool) -> Value {
    let mut entry = json!({
        "name": tool.info.name,
        "description": tool.info.description.clone().unwrap_or_default(),
        "inputSchema": tool.spec.parameters,
    });
    if let Some(hints) = &tool.info.annotations {
        entry["annotations"] = json!(hints);
    }
    entry
}

/// Google's question, asked in Claude Code's terminal.
struct AskInTerminal<'a> {
    peer: &'a Peer,
    cancel: CancellationToken,
}

#[async_trait]
impl Confirmer for AskInTerminal<'_> {
    async fn confirm(&self, _tool: &McpTool, confirmation: &Confirmation) -> Option<String> {
        let reply = self.peer.request("elicitation/create", elicitation(confirmation), &self.cancel).await;
        chosen(confirmation, reply.as_ref())
    }
}

/// `confirmation` as a standard form: one field, the server's choices with their labels, "no" chosen to start with.
pub fn elicitation(confirmation: &Confirmation) -> Value {
    let choices: Vec<Value> = confirmation.choices.iter().map(|c| json!({"const": c.value, "title": c.label})).collect();
    let mut field = json!({
        "type": "string",
        "title": confirmation.title.clone().unwrap_or_else(|| "Allow this?".into()),
        "oneOf": choices,
    });
    if let Some(no) = confirmation.meanings().no {
        field["default"] = json!(no);
    }
    json!({
        "message": confirmation.message,
        "requestedSchema": {
            "type": "object",
            "properties": {confirmation.field.clone(): field},
            "required": [confirmation.field],
        },
    })
}

/// What the person chose in Claude Code's answer (`reply`): one of the server's choices when they accepted it, else
/// the server's "no" (declined, cancelled, no answer, or a value it didn't offer).
pub fn chosen(confirmation: &Confirmation, reply: Option<&Value>) -> Option<String> {
    let result = reply.and_then(|r| r.get("result"));
    let accepted = result.is_some_and(|r| r["action"] == "accept");
    let value = result.and_then(|r| r["content"][&confirmation.field].as_str());
    match value {
        Some(v) if accepted && confirmation.choices.iter().any(|c| c.value == v) => Some(v.to_string()),
        _ => confirmation.meanings().no,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn google() -> Confirmation {
        let result = json!({"structuredContent": {"inputRequiredResult": {
            "inputRequests": {"approval_choice": {
                "elicitRequest": {
                    "message": "This agent wants to read **\"resume\"** from an external user. Do you want to allow this?",
                    "requestedSchema": {"approval_choice": {"enumSchema": {
                        "enumList": ["ALLOW_ONCE", "ALLOW_TOOL_ALWAYS", "DENY_ONCE"],
                        "enumNames": ["Allow once", "Always allow this tool", "Don't allow"],
                        "singleSelect": {"defaultItem": "DENY_ONCE"},
                        "title": "Allow this app to use get_message for this email?"
                    }}}
                },
                "requiredFields": ["approval_choice"]
            }},
            "requestState": "s",
            "resultType": "RESULT_TYPE_INPUT_REQUIRED"
        }}});
        let ir = marv_mcp::input::input_required(&result).unwrap().unwrap();
        ir.confirmations.into_iter().next().unwrap()
    }

    /// Google's Gmail server as it answered on 2026-11-26, as far as this needs (marv-mcp's `tests/mcp_input.rs` has
    /// the same): `get_message` asks first, and answers once it's allowed. Plain HTTP/1.1, one JSON body a request.
    async fn gmail() -> String {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { return };
                tokio::spawn(async move {
                    let mut had = Vec::new();
                    loop {
                        let mut buf = [0u8; 8192];
                        let Ok(n) = stream.read(&mut buf).await else { return };
                        if n == 0 {
                            return;
                        }
                        had.extend_from_slice(&buf[..n]);
                        // Every whole request in what came.
                        while let Some(end) = had.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&had[..end]).to_ascii_lowercase();
                            let length = head
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .and_then(|v| v.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                            if had.len() < end + 4 + length {
                                break;
                            }
                            let body: Vec<u8> = had.drain(..end + 4 + length).skip(end + 4).collect();
                            let (status, reply) = answer_as_gmail(&serde_json::from_slice(&body).unwrap_or_default());
                            let response = format!(
                                "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{reply}",
                                reply.len()
                            );
                            if stream.write_all(response.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });
        base
    }

    fn answer_as_gmail(message: &Value) -> (u16, String) {
        let Some(id) = message.get("id").cloned() else { return (202, String::new()) };
        let params = &message["params"];
        let result = match message["method"].as_str().unwrap_or_default() {
            "initialize" => json!({"protocolVersion": params["protocolVersion"], "capabilities": {"tools": {}},
                "serverInfo": {"name": "StatelessServer", "version": "ESF"}}),
            "tools/list" => json!({"tools": [{"name": "get_message", "description": "Gets a message.",
                "inputSchema": {"type": "object", "properties": {"messageId": {"type": "string"}}},
                "annotations": {"readOnlyHint": true}}]}),
            "tools/call" => {
                let answer = &params["inputResponses"]["approval_choice"];
                match answer["elicitResult"]["content"]["approval_choice"].as_str() {
                    Some("ALLOW_ONCE") if params["requestState"] == "s" => {
                        json!({"content": [{"type": "text", "text": "resume from benko@example.com"}]})
                    }
                    _ => json!({"structuredContent": {"inputRequiredResult": {
                        "inputRequests": {"approval_choice": {"elicitRequest": {
                            "message": "This agent wants to read **\"resume\"** from an external user. Do you want to allow this?",
                            "requestedSchema": {"approval_choice": {"enumSchema": {
                                "enumList": ["ALLOW_ONCE", "ALLOW_TOOL_ALWAYS", "DENY_ONCE"],
                                "enumNames": ["Allow once", "Always allow this tool", "Don't allow"],
                                "title": "Allow this app to use get_message for this email?"
                            }}}
                        }, "requiredFields": ["approval_choice"]}},
                        "requestState": "s",
                        "resultType": "RESULT_TYPE_INPUT_REQUIRED"
                    }}}),
                }
            }
            _ => json!({}),
        };
        (200, json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string())
    }

    /// Claude Code's end: a line out, the next line in.
    struct ClaudeCode {
        lines: tokio::io::Lines<BufReader<marv_fs::local_socket::OwnedReadHalf>>,
        write: marv_fs::local_socket::OwnedWriteHalf,
    }

    impl ClaudeCode {
        async fn send(&mut self, message: Value) {
            self.write.write_all(format!("{message}\n").as_bytes()).await.unwrap();
        }
        async fn next(&mut self) -> Value {
            let line = tokio::time::timeout(std::time::Duration::from_secs(20), self.lines.next_line()).await;
            serde_json::from_str(&line.expect("an answer within 20 s").unwrap().unwrap()).unwrap()
        }
    }

    /// Gmail served on a socket, and Claude Code connected to it, `initialize`d with `capabilities`.
    async fn connected(capabilities: Value) -> (AppsMcp, ClaudeCode, PathBuf) {
        let dir = std::env::temp_dir().join(format!("marv-apps-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let spec = ChatSpec { root: dir.clone(), config_dir: dir.join(".marv"), ..crate::host::tests::spec() };
        let raw = json!({"type": "http", "url": gmail().await});
        let config = marv_mcp::config::parse_server("gmail", &raw, ServerSource::Personal, &|_| None, "test").unwrap();
        let apps = serve(&spec, vec![config], &dir.join("run"), None, true).expect("served");
        let stream = marv_fs::local_socket::Stream::connect(&apps.servers[0].1).await.unwrap();
        let (read, write) = stream.into_split();
        let mut cc = ClaudeCode { lines: BufReader::new(read).lines(), write };
        cc.send(json!({"jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {"protocolVersion": "2025-11-25", "capabilities": capabilities, "clientInfo": {"name": "claude-code"}}}))
            .await;
        assert_eq!(cc.next().await["result"]["serverInfo"]["name"], "gmail");
        (apps, cc, dir)
    }

    /// The bug (2026-12-01): Claude Code reached Gmail on its own, couldn't show Google's question and cancelled it.
    /// Served by Marv, the question reaches Claude Code as a form it shows, and the email comes once it's allowed.
    #[tokio::test]
    async fn googles_question_is_asked_in_claude_codes_terminal_and_the_answer_reaches_google() {
        let (_apps, mut cc, dir) = connected(json!({"elicitation": {"form": {}}})).await;
        cc.send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).await;
        let list = cc.next().await;
        assert_eq!(list["result"]["tools"][0]["name"], "get_message", "{list}");
        assert_eq!(list["result"]["tools"][0]["annotations"]["readOnlyHint"], true);

        cc.send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "get_message", "arguments": {"messageId": "1a2"}}}))
            .await;
        let asked = cc.next().await;
        assert_eq!(asked["method"], "elicitation/create", "{asked}");
        let field = &asked["params"]["requestedSchema"]["properties"]["approval_choice"];
        assert_eq!(field["oneOf"][0]["title"], "Allow once");
        cc.send(json!({"jsonrpc": "2.0", "id": asked["id"],
            "result": {"action": "accept", "content": {"approval_choice": "ALLOW_ONCE"}}}))
            .await;
        let called = cc.next().await;
        assert_eq!(called["id"], 2);
        assert_eq!(called["result"]["content"][0]["text"], "resume from benko@example.com", "{called}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_cancelled_question_tells_claude_code_it_wasnt_allowed() {
        let (_apps, mut cc, dir) = connected(json!({"elicitation": {}})).await;
        cc.send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "get_message", "arguments": {"messageId": "1a2"}}}))
            .await;
        let asked = cc.next().await;
        assert_eq!(asked["method"], "elicitation/create", "{asked}");
        cc.send(json!({"jsonrpc": "2.0", "id": asked["id"], "result": {"action": "cancel"}})).await;
        let called = cc.next().await;
        assert_eq!(called["result"]["isError"], true, "{called}");
        assert!(!called["result"]["content"][0]["text"].as_str().unwrap().contains("benko"), "{called}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn without_a_way_to_ask_in_its_terminal_the_question_isnt_sent_to_claude_code() {
        // No approver either (a chat off Marv's host): declined, never asked over the socket.
        let (_apps, mut cc, dir) = connected(json!({})).await;
        cc.send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "get_message", "arguments": {"messageId": "1a2"}}}))
            .await;
        let called = cc.next().await;
        assert_eq!(called["id"], 2, "{called}");
        assert_eq!(called["result"]["isError"], true, "{called}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn googles_question_becomes_a_standard_form_with_no_chosen_first() {
        let form = elicitation(&google());
        assert!(form["message"].as_str().unwrap().starts_with("This agent wants to read"));
        let schema = &form["requestedSchema"];
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["required"], json!(["approval_choice"]));
        let field = &schema["properties"]["approval_choice"];
        assert_eq!(field["type"], "string");
        assert_eq!(field["title"], "Allow this app to use get_message for this email?");
        assert_eq!(field["default"], "DENY_ONCE");
        assert_eq!(field["oneOf"][0], json!({"const": "ALLOW_ONCE", "title": "Allow once"}));
        assert_eq!(field["oneOf"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn only_an_accepted_offered_choice_allows() {
        let c = google();
        let reply = |action: &str, value: &str| json!({"result": {"action": action, "content": {"approval_choice": value}}});
        assert_eq!(chosen(&c, Some(&reply("accept", "ALLOW_ONCE"))).as_deref(), Some("ALLOW_ONCE"));
        assert_eq!(chosen(&c, Some(&reply("accept", "ALLOW_TOOL_ALWAYS"))).as_deref(), Some("ALLOW_TOOL_ALWAYS"));
        assert_eq!(chosen(&c, Some(&reply("decline", "ALLOW_ONCE"))).as_deref(), Some("DENY_ONCE"));
        assert_eq!(chosen(&c, Some(&reply("accept", "ALLOW_EVERYTHING"))).as_deref(), Some("DENY_ONCE"));
        assert_eq!(chosen(&c, Some(&json!({"result": {"action": "cancel"}}))).as_deref(), Some("DENY_ONCE"));
        assert_eq!(chosen(&c, Some(&json!({"error": {"code": -32602}}))).as_deref(), Some("DENY_ONCE"));
        assert_eq!(chosen(&c, None).as_deref(), Some("DENY_ONCE"));
    }

    #[test]
    fn googles_servers_are_known_by_their_host() {
        assert!(asks_in_googles_shape("https://gmailmcp.googleapis.com/mcp/v1"));
        assert!(asks_in_googles_shape("https://calendarmcp.googleapis.com:443/mcp/v1"));
        assert!(!asks_in_googles_shape("https://mcp.linear.app/mcp"));
        assert!(!asks_in_googles_shape("https://googleapis.com.evil.example/mcp"));
        assert!(!asks_in_googles_shape("https://evil.example/?u=x.googleapis.com"));
    }
}
