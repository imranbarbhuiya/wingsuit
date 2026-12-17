//! `wingsuit --stdio`: bridges MCP over stdio to the running board's local HTTP endpoint,
//! so a remote agent can connect with `ssh <host> /path/to/wingsuit --stdio` and no tunnel.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    sync::{Arc, Mutex},
    thread,
};

pub fn run(port: u16, token: String) {
    let stdout = Arc::new(Mutex::new(std::io::stdout()));
    let stdin = std::io::stdin();
    let mut workers = Vec::new();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let stdout = Arc::clone(&stdout);
        let token = token.clone();
        // Each message gets its own thread, so a blocking board_ask doesn't hold up pings.
        workers.push(thread::spawn(move || {
            let reply = match post(port, &token, &line) {
                Ok(body) => body,
                Err(e) => error_reply(&line, &e),
            };
            if let Some(body) = reply {
                let mut out = stdout.lock().expect("stdout");
                let _ = writeln!(out, "{}", body.trim());
                let _ = out.flush();
            }
        }));
    }
    for w in workers {
        let _ = w.join();
    }
}

fn error_reply(line: &str, e: &str) -> Option<String> {
    let id = serde_json::from_str::<serde_json::Value>(line).ok()?.get("id").cloned()?;
    Some(
        serde_json::json!({
            "jsonrpc": "2.0", "id": id,
            "error": {"code": -32000, "message": format!("wingsuit is not reachable on this machine: {e}")},
        })
        .to_string(),
    )
}

/// Returns the response body, or `None` for 202 Accepted (notifications).
fn post(port: u16, token: &str, body: &str) -> Result<Option<String>, String> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).map_err(|e| e.to_string())?;
    let req = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(s);
    let mut status = String::new();
    reader.read_line(&mut status).map_err(|e| e.to_string())?;
    let code: u16 = status.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let mut len: Option<usize> = None;
    let mut chunked = false;
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).map_err(|e| e.to_string())?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().ok();
            } else if k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }
    let mut buf = Vec::new();
    match len {
        _ if chunked => read_chunked(&mut reader, &mut buf)?,
        Some(n) => {
            buf.resize(n, 0);
            reader.read_exact(&mut buf).map_err(|e| e.to_string())?;
        }
        None => {
            reader.read_to_end(&mut buf).map_err(|e| e.to_string())?;
        }
    }
    match code {
        202 => Ok(None),
        200 => Ok(Some(String::from_utf8_lossy(&buf).into_owned())),
        other => Err(format!("HTTP {other}")),
    }
}

/// Decodes an HTTP/1.1 chunked body (large replies such as screenshots arrive this way).
fn read_chunked(reader: &mut impl BufRead, out: &mut Vec<u8>) -> Result<(), String> {
    loop {
        let mut size_line = String::new();
        reader.read_line(&mut size_line).map_err(|e| e.to_string())?;
        let size_hex = size_line.trim().split(';').next().unwrap_or("");
        let size = usize::from_str_radix(size_hex, 16).map_err(|_| format!("bad chunk size {size_hex:?}"))?;
        if size == 0 {
            // Skip optional trailers up to the blank line.
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 || line.trim().is_empty() {
                    return Ok(());
                }
            }
        }
        let start = out.len();
        out.resize(start + size, 0);
        reader.read_exact(&mut out[start..]).map_err(|e| e.to_string())?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf).map_err(|e| e.to_string())?;
    }
}
