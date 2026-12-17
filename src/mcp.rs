//! Minimal MCP server over Streamable HTTP (JSON responses only, no SSE).
//! Each tool call is forwarded to the UI thread and the request thread waits for the reply.

use std::{sync::mpsc, thread, time::Duration};

use serde_json::{Value, json};
use tiny_http::{Header, Method, Request, Response, Server};

use crate::util::{log, random_hex};

/// Content items for a tool result, or an error message.
pub type ToolResult = Result<Vec<Value>, String>;

pub struct Cmd {
    pub tool: String,
    pub args: Value,
    pub reply: mpsc::Sender<ToolResult>,
}

const INSTRUCTIONS: &str = "wingsuit draws a transparent, always-on-top board over the user's Windows desktop. \
Use it to show rich information (markdown, images, HTML), point at things, annotate regions, show a status pill and ask the user \
to pick an option. All coordinates are physical screen pixels, the same space as board_screenshot at scale 1 and as desktop \
automation tools such as cua-driver. Boxes without x/y stack in a column at the top right. The board is click-through except box \
title bars (drag, close) and boxes marked interactive. Prefer updating a box by id over creating new ones.";

pub fn serve(port: u16, token: String, tx: mpsc::Sender<Cmd>, wake: fn()) {
    let addr = format!("127.0.0.1:{port}");
    let server = match Server::http(&addr) {
        Ok(s) => s,
        Err(e) => {
            log(format!("http bind {addr} failed: {e}"));
            return;
        }
    };
    log(format!("mcp listening on http://{addr}/mcp"));
    for req in server.incoming_requests() {
        let tx = tx.clone();
        let token = token.clone();
        thread::spawn(move || handle(req, &token, &tx, wake));
    }
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("valid header")
}

fn json_response(body: &Value) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_data(serde_json::to_vec(body).unwrap_or_default())
        .with_header(header("Content-Type", "application/json"))
}

fn handle(mut req: Request, token: &str, tx: &mpsc::Sender<Cmd>, wake: fn()) {
    let path = req.url().split('?').next().unwrap_or("").to_string();
    if path != "/mcp" {
        let _ = req.respond(Response::empty(404));
        return;
    }
    let authed = req.headers().iter().any(|h| {
        h.field.equiv("Authorization") && h.value.as_str() == format!("Bearer {token}")
    });
    if !authed {
        let _ = req.respond(Response::empty(401));
        return;
    }
    match req.method() {
        Method::Post => {}
        Method::Delete => {
            let _ = req.respond(Response::empty(200));
            return;
        }
        _ => {
            let _ = req.respond(Response::empty(405).with_header(header("Allow", "POST, DELETE")));
            return;
        }
    }

    let mut body = String::new();
    if req.as_reader().read_to_string(&mut body).is_err() {
        let _ = req.respond(Response::empty(400));
        return;
    }
    let msg: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            let _ = req.respond(json_response(&rpc_error(Value::Null, -32700, &e.to_string())));
            return;
        }
    };

    let is_init = msg.get("method").and_then(Value::as_str) == Some("initialize");
    let reply = match &msg {
        Value::Array(batch) => {
            let out: Vec<Value> = batch.iter().filter_map(|m| dispatch(m, tx, wake)).collect();
            if out.is_empty() { None } else { Some(Value::Array(out)) }
        }
        m => dispatch(m, tx, wake),
    };
    let _ = match reply {
        None => req.respond(Response::empty(202)),
        Some(v) => {
            let mut resp = json_response(&v);
            if is_init {
                resp = resp.with_header(header("Mcp-Session-Id", &random_hex(16)));
            }
            req.respond(resp)
        }
    };
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// Returns `None` for notifications.
fn dispatch(msg: &Value, tx: &mpsc::Sender<Cmd>, wake: fn()) -> Option<Value> {
    let id = msg.get("id").cloned()?;
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    Some(match method {
        "initialize" => {
            let version = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("2025-06-18");
            rpc_result(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "wingsuit", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": INSTRUCTIONS,
                }),
            )
        }
        "ping" => rpc_result(id, json!({})),
        "tools/list" => rpc_result(id, json!({"tools": tools()})),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            rpc_result(id, call_tool(name, args, tx, wake))
        }
        _ => rpc_error(id, -32601, &format!("method not found: {method}")),
    })
}

fn call_tool(tool: String, args: Value, tx: &mpsc::Sender<Cmd>, wake: fn()) -> Value {
    if !tools().iter().any(|t| t["name"] == tool.as_str()) {
        return tool_error(&format!("unknown tool: {tool}"));
    }
    let wait = match tool.as_str() {
        "board_ask" => args
            .get("timeout_seconds")
            .and_then(Value::as_f64)
            .unwrap_or(120.0)
            .clamp(1.0, 3600.0)
            + 10.0,
        "board_screenshot" => 30.0,
        _ => 15.0,
    };
    let (reply_tx, reply_rx) = mpsc::channel();
    if tx.send(Cmd { tool, args, reply: reply_tx }).is_err() {
        return tool_error("board is not running");
    }
    wake();
    match reply_rx.recv_timeout(Duration::from_secs_f64(wait)) {
        Ok(Ok(content)) => json!({"content": content, "isError": false}),
        Ok(Err(e)) => tool_error(&e),
        Err(_) => tool_error("board did not answer in time"),
    }
}

fn tool_error(msg: &str) -> Value {
    json!({"content": [{"type": "text", "text": msg}], "isError": true})
}

fn tools() -> Vec<Value> {
    let geometry = json!({
        "x": {"type": "number", "description": "Left edge in screen pixels. Omit x and y to stack at the top right."},
        "y": {"type": "number", "description": "Top edge in screen pixels."},
        "width": {"type": "number", "description": "Width in pixels. Defaults: markdown 400, image 440, html 540 (scaled by DPI)."},
        "height": {"type": "number", "description": "Height in pixels. Markdown and image boxes size themselves when omitted."},
    });
    let mut box_props = json!({
        "id": {"type": "string", "description": "Stable id. Reusing an id replaces that box."},
        "kind": {"type": "string", "enum": ["markdown", "image", "html"], "default": "markdown"},
        "title": {"type": "string"},
        "content": {"type": "string", "description": "markdown: markdown text (headings, lists, **bold**, `code`, fenced code, pipe tables). image: base64 PNG/JPEG, a data: URL, or an absolute file path on this PC. html: an HTML fragment or document (scripts allowed, dark transparent default styles), or an http(s) URL."},
        "interactive": {"type": "boolean", "default": false, "description": "Let the user click, scroll and select inside the box body. Otherwise the body is click-through."},
        "ttl_seconds": {"type": "number", "description": "Remove the box automatically after this many seconds."},
        "accent": {"type": "string", "description": "Accent colour as #rrggbb, drawn as a left bar."},
    });
    box_props.as_object_mut().unwrap().extend(geometry.as_object().unwrap().clone());

    vec![
        json!({
            "name": "board_show",
            "description": "Show a box on the board (markdown, image or html). Returns its id and on-screen rectangle.",
            "inputSchema": {"type": "object", "properties": box_props, "required": ["content"]},
        }),
        json!({
            "name": "board_update",
            "description": "Change an existing box. Only the given fields change.",
            "inputSchema": {"type": "object", "properties": box_props, "required": ["id"]},
        }),
        json!({
            "name": "board_remove",
            "description": "Remove a box or annotation by id.",
            "inputSchema": {"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]},
        }),
        json!({
            "name": "board_clear",
            "description": "Remove every box, annotation, pointer and the status pill.",
            "inputSchema": {"type": "object", "properties": {}},
        }),
        json!({
            "name": "board_status",
            "description": "Show a status pill, at the top centre unless placed. An empty text hides it.",
            "inputSchema": {"type": "object", "properties": {
                "text": {"type": "string"},
                "state": {"type": "string", "enum": ["idle", "listening", "thinking", "working", "waiting", "done", "error"], "default": "working"},
                "x": {"type": "number", "description": "Horizontal centre of the pill in screen pixels. Kept for later updates until changed."},
                "y": {"type": "number", "description": "Top of the pill in screen pixels. Kept for later updates until changed."},
            }, "required": ["text"]},
        }),
        json!({
            "name": "board_point",
            "description": "Move the agent pointer (a second cursor with a caption) to a screen point. It glides from its last position.",
            "inputSchema": {"type": "object", "properties": {
                "x": {"type": "number"}, "y": {"type": "number"},
                "label": {"type": "string", "description": "Caption next to the pointer."},
                "hide": {"type": "boolean", "description": "Hide the pointer."},
            }},
        }),
        json!({
            "name": "board_annotate",
            "description": "Draw a highlight rectangle or an arrow with an optional label, e.g. to show the user where to click.",
            "inputSchema": {"type": "object", "properties": {
                "id": {"type": "string"},
                "shape": {"type": "string", "enum": ["rect", "arrow"], "default": "rect"},
                "x": {"type": "number", "description": "rect: left. arrow: start x."},
                "y": {"type": "number", "description": "rect: top. arrow: start y."},
                "width": {"type": "number"}, "height": {"type": "number"},
                "to_x": {"type": "number", "description": "arrow: tip x."}, "to_y": {"type": "number", "description": "arrow: tip y."},
                "label": {"type": "string"},
                "color": {"type": "string", "description": "#rrggbb, default amber."},
                "ttl_seconds": {"type": "number"},
            }, "required": ["x", "y"]},
        }),
        json!({
            "name": "board_ask",
            "description": "Ask the user to pick one option on screen and wait for the answer. Use before irreversible actions such as sending or deleting.",
            "inputSchema": {"type": "object", "properties": {
                "question": {"type": "string"},
                "options": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 6},
                "title": {"type": "string"},
                "timeout_seconds": {"type": "number", "default": 120},
                "x": {"type": "number", "description": "Left edge in screen pixels. Omit x and y to centre it near the top."},
                "y": {"type": "number", "description": "Top edge in screen pixels."},
            }, "required": ["question", "options"]},
        }),
        json!({
            "name": "board_screenshot",
            "description": "Capture the screen as PNG, with or without the board drawn on it.",
            "inputSchema": {"type": "object", "properties": {
                "include_board": {"type": "boolean", "default": true},
                "max_width": {"type": "number", "default": 1600, "description": "Downscale to at most this width. The reply states the scale."},
            }},
        }),
        json!({
            "name": "board_info",
            "description": "Screen size and DPI scale, current boxes and annotations, and boxes the user closed.",
            "inputSchema": {"type": "object", "properties": {}},
        }),
        json!({
            "name": "board_config",
            "description": "Show or hide the whole board, and choose whether other apps' screen captures (including cua-driver screenshots) can see it.",
            "inputSchema": {"type": "object", "properties": {
                "visible": {"type": "boolean"},
                "hide_from_capture": {"type": "boolean", "description": "Default true, so automation screenshots don't see the board."},
            }},
        }),
    ]
}
