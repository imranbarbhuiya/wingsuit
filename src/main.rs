#![cfg_attr(windows, windows_subsystem = "windows")]
//! wingsuit: a transparent, click-through, always-on-top board that agents drive over MCP.

mod board;
mod mcp;
mod md;
mod shared;
mod stdio;
mod util;

#[cfg(windows)]
#[path = "win/mod.rs"]
mod platform;

#[cfg(target_os = "macos")]
#[path = "mac/mod.rs"]
mod platform;

use crate::util::log;

fn port_from_args() -> u16 {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == "--port")
        .and_then(|i| args.get(i + 1))
        .and_then(|p| p.parse().ok())
        .or_else(|| std::env::var("WINGSUIT_PORT").ok().and_then(|p| p.parse().ok()))
        .unwrap_or(8765)
}

fn main() {
    std::panic::set_hook(Box::new(|p| log(format!("panic: {p}"))));
    let port = port_from_args();
    if std::env::args().any(|a| a == "--stdio") {
        stdio::run(port, util::load_token());
        return;
    }
    platform::run(port);
}
