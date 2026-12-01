//! Opt-in local MCP server (Model Context Protocol, Streamable HTTP transport): AI clients on
//! this PC, such as Claude Desktop or Claude Code, read RoALT's state and control it through the
//! tools in `tools`.
//!
//! Security invariants:
//! - Off by default (`Settings.mcp.enabled`); listens on 127.0.0.1 only, never on the network.
//! - Every request needs `Authorization: Bearer <token>`; the token is random (256 bits), kept
//!   in the database, compared in constant time, and only shown in Settings.
//! - A request a web page makes (an `Origin` that isn't this PC) is refused, and there is no CORS,
//!   so a browser tab can't reach it (DNS rebinding included).
//! - Only the allowlisted tools in `tools` exist: cookies, vault passwords and unlock, recovery
//!   codes, cookie exports, backups, adding or removing accounts, and the Remote Dashboard's and
//!   this server's own settings are never exposed.
//!
//! `bridge` is the same server over stdio (`RoALT.exe --mcp-stdio`), for clients that only start
//! local commands.

pub mod bridge;
mod tools;

use std::sync::Mutex;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use tauri::{AppHandle, Manager};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;

use crate::App;
use crate::error::{AppError, Result};
use crate::model::McpStatus;

/// Where the token is kept (`Db::setting_value`).
pub const TOKEN_KEY: &str = "mcp_token_v1";
/// The newest MCP revision this server speaks; older ones it also answers.
const PROTOCOL: &str = "2025-06-18";
const PROTOCOLS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 1 << 20;
const READ_TIMEOUT: Duration = Duration::from_secs(15);
/// Connections served at once; more wait.
const CONNECTIONS: usize = 16;

struct Running {
    port: u16,
    task: tauri::async_runtime::JoinHandle<()>,
}

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);
static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Starts, stops or moves the server to match the settings. Called at start and when they change.
pub fn apply(app: &AppHandle) {
    let settings = match app.state::<App>().db.settings() {
        Ok(s) => s.mcp,
        Err(e) => {
            log::warn!("mcp: settings unreadable: {e}");
            return;
        }
    };
    let mut running = lock(&RUNNING);
    let want = settings.enabled.then_some(settings.port);
    if running.as_ref().map(|r| r.port) == want {
        return;
    }
    if let Some(old) = running.take() {
        old.task.abort();
        log::info!("mcp: stopped listening on port {}", old.port);
    }
    *lock(&LAST_ERROR) = None;
    let Some(port) = want else { return };
    if let Err(e) = token(app) {
        log::warn!("mcp: no token: {e}");
        *lock(&LAST_ERROR) = Some(e.message());
        return;
    }
    // Bound here, so a taken port is known at once (and said in Settings).
    let listener = match std::net::TcpListener::bind(("127.0.0.1", port)).and_then(|l| l.set_nonblocking(true).map(|()| l)) {
        Ok(l) => l,
        Err(e) => {
            log::warn!("mcp: can't listen on 127.0.0.1:{port}: {e}");
            *lock(&LAST_ERROR) = Some(format!("Port {port} can't be used: {e}"));
            return;
        }
    };
    log::info!("mcp: listening on 127.0.0.1:{port}");
    let app = app.clone();
    let task = tauri::async_runtime::spawn(async move {
        let listener = match tokio::net::TcpListener::from_std(listener) {
            Ok(l) => l,
            Err(e) => {
                log::warn!("mcp: listener: {e}");
                *lock(&LAST_ERROR) = Some(e.to_string());
                return;
            }
        };
        let slots = std::sync::Arc::new(Semaphore::new(CONNECTIONS));
        loop {
            let (stream, peer) = match listener.accept().await {
                Ok(c) => c,
                Err(e) => {
                    log::debug!("mcp: accept: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            };
            if !peer.ip().is_loopback() {
                continue;
            }
            let Ok(slot) = slots.clone().acquire_owned().await else { return };
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                serve(&app, stream).await;
                drop(slot);
            });
        }
    });
    *running = Some(Running { port, task });
}

/// The token, made on first use.
fn token(app: &AppHandle) -> Result<String> {
    let db = &app.state::<App>().db;
    if let Some(t) = db.setting_value(TOKEN_KEY)?.filter(|t| t.len() >= 32) {
        return Ok(t);
    }
    let t = URL_SAFE_NO_PAD.encode(crate::vault::master::random_bytes::<32>());
    db.set_setting_value(TOKEN_KEY, Some(&t))?;
    Ok(t)
}

pub fn rotate_token(app: &AppHandle) -> Result<()> {
    app.state::<App>().db.set_setting_value(TOKEN_KEY, None)?;
    token(app).map(|_| log::info!("mcp: token replaced"))
}

pub fn status(app: &AppHandle) -> Result<McpStatus> {
    let m = app.state::<App>().db.settings()?.mcp;
    let running = lock(&RUNNING).as_ref().is_some_and(|r| r.port == m.port);
    let token = if m.enabled || app.state::<App>().db.setting_value(TOKEN_KEY)?.is_some() { token(app)? } else { String::new() };
    Ok(McpStatus {
        enabled: m.enabled,
        port: m.port,
        running,
        error: if m.enabled { lock(&LAST_ERROR).clone() } else { None },
        url: format!("http://127.0.0.1:{}/mcp", m.port),
        token,
        exe: std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default(),
    })
}

fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

/// An HTTP status and body for a request that can't be read.
type Refusal = (u16, &'static str);

async fn read_request(stream: &mut TcpStream) -> std::result::Result<Request, Refusal> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > MAX_HEAD {
            return Err((431, "headers too large"));
        }
        let n = stream.read(&mut chunk).await.map_err(|_| (400, "read failed"))?;
        if n == 0 {
            return Err((400, "connection closed"));
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = std::str::from_utf8(&buf[..head_end]).map_err(|_| (400, "bad headers"))?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let (method, target) = (first.next().unwrap_or_default().to_owned(), first.next().unwrap_or_default());
    let path = target.split('?').next().unwrap_or_default().to_owned();
    let headers: Vec<(String, String)> =
        lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned())).collect();
    let mut req = Request { method, path, headers, body: Vec::new() };
    if req.header("transfer-encoding").is_some() {
        return Err((411, "send Content-Length"));
    }
    let len: usize = match req.header("content-length") {
        Some(v) => v.parse().map_err(|_| (400, "bad Content-Length"))?,
        None => 0,
    };
    if len > MAX_BODY {
        return Err((413, "body too large"));
    }
    let mut body = buf.split_off(head_end + 4);
    while body.len() < len {
        let n = stream.read(&mut chunk).await.map_err(|_| (400, "read failed"))?;
        if n == 0 {
            return Err((400, "connection closed"));
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(len);
    req.body = body;
    Ok(req)
}

async fn respond(stream: &mut TcpStream, status: u16, extra: &[(&str, &str)], content_type: Option<&str>, body: &[u8]) {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        _ => "Error",
    };
    let mut head = format!("HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n", body.len());
    if let Some(t) = content_type {
        head.push_str(&format!("Content-Type: {t}\r\n"));
    }
    for (k, v) in extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.shutdown().await;
}

/// Only this PC's own pages may send an Origin (none at all is what native clients send).
fn origin_ok(origin: Option<&str>) -> bool {
    let Some(o) = origin else { return true };
    let host = o.strip_prefix("http://").or_else(|| o.strip_prefix("https://")).unwrap_or("");
    let host = host.rsplit_once(':').filter(|(_, p)| p.chars().all(|c| c.is_ascii_digit())).map_or(host, |(h, _)| h);
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

async fn serve(app: &AppHandle, mut stream: TcpStream) {
    let req = match tokio::time::timeout(READ_TIMEOUT, read_request(&mut stream)).await {
        Ok(Ok(r)) => r,
        Ok(Err((status, why))) => return respond(&mut stream, status, &[], Some("text/plain"), why.as_bytes()).await,
        Err(_) => return,
    };
    if !origin_ok(req.header("origin")) {
        return respond(&mut stream, 403, &[], Some("text/plain"), b"forbidden origin").await;
    }
    if req.path != "/mcp" {
        return respond(&mut stream, 404, &[], Some("text/plain"), b"not found: use /mcp").await;
    }
    let Ok(expected) = token(app) else {
        return respond(&mut stream, 403, &[], Some("text/plain"), b"no token").await;
    };
    let given = req.header("authorization").and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer "))).unwrap_or("").trim();
    if !same(given.as_bytes(), expected.as_bytes()) {
        log::info!("mcp: request refused: wrong or missing token");
        return respond(&mut stream, 401, &[("WWW-Authenticate", "Bearer")], Some("text/plain"), b"missing or wrong token").await;
    }
    match req.method.as_str() {
        "POST" => {}
        // No server-to-client stream: this server only answers.
        "GET" | "DELETE" => return respond(&mut stream, 405, &[("Allow", "POST")], None, b"").await,
        _ => return respond(&mut stream, 405, &[("Allow", "POST")], None, b"").await,
    }
    let msg: Value = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(_) => {
            let body = rpc_error(Value::Null, -32700, "Parse error");
            return respond(&mut stream, 400, &[], Some("application/json"), body.to_string().as_bytes()).await;
        }
    };
    match handle(app, msg).await {
        Some(out) => respond(&mut stream, 200, &[], Some("application/json"), out.to_string().as_bytes()).await,
        None => respond(&mut stream, 202, &[], None, b"").await,
    }
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// One JSON-RPC message or batch; None when nothing is answered (notifications, responses).
pub async fn handle(app: &AppHandle, msg: Value) -> Option<Value> {
    if let Value::Array(batch) = msg {
        let mut out = Vec::new();
        for m in batch {
            if let Some(r) = Box::pin(handle(app, m)).await {
                out.push(r);
            }
        }
        return (!out.is_empty()).then_some(Value::Array(out));
    }
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).map(str::to_owned);
    let (Some(id), Some(method)) = (id, method) else {
        // A notification (`notifications/initialized`, ...) or a client's response: nothing to say.
        return None;
    };
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let result = match method.as_str() {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL);
            let version = if PROTOCOLS.contains(&asked) { asked } else { PROTOCOL };
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "roalt", "title": "RoALT", "version": env!("CARGO_PKG_VERSION") },
                "instructions": tools::INSTRUCTIONS,
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools::list() }),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(rpc_error(id, -32602, "tools/call needs a name"));
            };
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            if !tools::exists(name) {
                return Some(rpc_error(id, -32602, &format!("Unknown tool: {name}")));
            }
            log::info!("mcp: tool {name}");
            match tools::call(app, name, &args).await {
                Ok(data) => {
                    let text = serde_json::to_string_pretty(&data).unwrap_or_else(|_| data.to_string());
                    json!({ "content": [{ "type": "text", "text": text }], "isError": false })
                }
                Err(why) => {
                    log::info!("mcp: tool {name} failed: {why}");
                    json!({ "content": [{ "type": "text", "text": why }], "isError": true })
                }
            }
        }
        "resources/list" => json!({ "resources": [] }),
        "resources/templates/list" => json!({ "resourceTemplates": [] }),
        "prompts/list" => json!({ "prompts": [] }),
        _ => return Some(rpc_error(id, -32601, &format!("Method not found: {method}"))),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

impl From<AppError> for String {
    fn from(e: AppError) -> Self {
        e.message()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_this_pcs_origins_pass() {
        assert!(origin_ok(None));
        assert!(origin_ok(Some("http://127.0.0.1:47811")));
        assert!(origin_ok(Some("http://localhost")));
        assert!(!origin_ok(Some("https://evil.example")));
        assert!(!origin_ok(Some("http://127.0.0.1.evil.example")));
        assert!(!origin_ok(Some("null")));
    }

    #[test]
    fn tokens_compare_whole() {
        assert!(same(b"abc", b"abc"));
        assert!(!same(b"abc", b"abd"));
        assert!(!same(b"abc", b"ab"));
        assert!(!same(b"", b"a"));
    }
}
