//! `RoALT.exe --mcp-stdio`: the local MCP server over stdio, for AI clients that only start a
//! command (Claude Desktop's config file). Each JSON-RPC line read from stdin is POSTed to the
//! running RoALT's server on 127.0.0.1, and each answer written to stdout as one line. It starts
//! no window and touches no data: RoALT itself must be running with the MCP server on.
//!
//! Port and token: `ROALT_MCP_PORT` / `ROALT_MCP_TOKEN`, or `--port N` / `--token T`.

use std::io::{BufRead, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

pub const ARG: &str = "--mcp-stdio";

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

/// Runs the bridge until stdin closes; the process exits after.
pub fn run(args: &[String]) -> ! {
    let port: u16 = flag(args, "--port")
        .or_else(|| std::env::var("ROALT_MCP_PORT").ok())
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or(crate::model::McpSettings::default().port);
    let token = flag(args, "--token").or_else(|| std::env::var("ROALT_MCP_TOKEN").ok()).unwrap_or_default();
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let (out, token) = (out.clone(), token.clone());
        // Each on its own thread: a long launch doesn't hold a ping up.
        std::thread::spawn(move || {
            if let Some(answer) = forward(port, &token, &line) {
                let mut o = out.lock().unwrap_or_else(|e| e.into_inner());
                let _ = writeln!(o, "{answer}");
                let _ = o.flush();
            }
        });
    }
    // Let answers still on their way out finish.
    std::thread::sleep(Duration::from_millis(500));
    std::process::exit(0)
}

/// The server's answer to one line, or a JSON-RPC error naming what went wrong (None for a
/// notification, which gets no answer).
fn forward(port: u16, token: &str, line: &str) -> Option<String> {
    let id = serde_json::from_str::<Value>(line).ok().and_then(|v| v.get("id").cloned()).filter(|id| !id.is_null());
    match post(port, token, line) {
        Ok((200, body)) if !body.trim().is_empty() => Some(body.trim().replace('\n', " ")),
        Ok((200 | 202, _)) => None,
        Ok((401, _)) => id.map(|id| fail(id, "RoALT refused the MCP token. Copy the current one from RoALT: Settings > Remote > MCP.")),
        Ok((status, body)) => id.map(|id| fail(id, &format!("RoALT answered HTTP {status}: {}", body.trim()))),
        Err(e) => id.map(|id| fail(id, &format!("RoALT's MCP server isn't reachable on 127.0.0.1:{port} ({e}). Start RoALT and turn on Settings > Remote > MCP."))),
    }
}

fn fail(id: Value, message: &str) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": message } }).to_string()
}

fn post(port: u16, token: &str, body: &str) -> std::io::Result<(u16, String)> {
    let mut s = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(3))?;
    // Launches wait for Roblox: give them time.
    s.set_read_timeout(Some(Duration::from_secs(300)))?;
    let head = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes())?;
    s.write_all(body.as_bytes())?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head.split(' ').nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    Ok((status, body.to_owned()))
}
