# Wingsuit

**A heads-up display for AI agents on Windows and macOS.**

[![Wingsuit demo: an agent reads the Hacker News front page in Chrome and charts it on the board](docs/demo.jpg)](docs/demo.mp4)

*Demo (26 s, [watch](docs/demo.mp4)): the agent reads the Hacker News front page out of Chrome with cua-driver, charts
it on the board, points at the hottest stories, and asks before opening the most discussed thread.*

A transparent, click-through, always-on-top board for Windows and macOS that agents drive over MCP. Use it to show the user
rich information (markdown, images, HTML), point at things with a second cursor, highlight regions, show a status
pill, and ask the user to pick an option before doing something irreversible.

It is meant to sit next to a desktop automation driver such as [cua-driver](https://github.com/trycua/cua): the
driver does the clicking and typing, wingsuit does the showing.

- A single small native binary:
  - Windows: about 0.5 MB, Win32 + DirectComposition + Direct2D/DirectWrite, with WebView2 for `html` boxes.
  - macOS: about 0.7 MB, AppKit + WebKit, with no Dock icon.
- Web views are created only while an `html` box exists.
- The window never takes focus. It is click-through everywhere except box title bars (drag, close), boxes marked
  `interactive`, and `board_ask` prompts.
- Hidden from screen capture by default (`WDA_EXCLUDEFROMCAPTURE` on Windows, `NSWindowSharingNone` on macOS), so
  automation screenshots don't see it. `board_screenshot` can include it.

## Build and run

### Windows

```powershell
cargo build --release
.\target\release\wingsuit.exe            # starts the board and the MCP server on 127.0.0.1:8765
```

It must run in the user's desktop session. Over SSH, register a logon task and start it:

```powershell
schtasks /create /tn wingsuit /tr "C:\path\to\wingsuit.exe" /sc onlogon /it /rl limited /f
schtasks /run /tn wingsuit
```

`Ctrl+Alt+B` shows or hides the board. Logs and the access token live in `%LOCALAPPDATA%\wingsuit`.

### macOS

```sh
cargo build --release
./target/release/wingsuit                # starts the board and the MCP server on 127.0.0.1:8765
```

To start it at login, save this as `~/Library/LaunchAgents/wingsuit.plist` with your path, then load it:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>wingsuit</string>
  <key>ProgramArguments</key><array><string>/path/to/wingsuit</string></array>
  <key>RunAtLoad</key><true/>
  <key>LimitLoadToSessionType</key><string>Aqua</string>
</dict>
</plist>
```

```sh
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/wingsuit.plist
```

The board covers the main display. `Ctrl+Option+B` shows or hides it. `board_screenshot` needs Screen Recording
permission, which macOS asks for on first use; nothing else needs a permission. Logs and the access token live in
`~/Library/Application Support/wingsuit`.

### Options

`--port <n>` or `WINGSUIT_PORT` (default 8765), `WINGSUIT_TOKEN` to set the token instead of the
generated `token.txt`.

## Connect an agent

Over stdio from another machine (nothing to tunnel, the token stays on the board's machine):

```json
{
  "mcpServers": {
    "wingsuit": {
      "command": "ssh",
      "args": ["my-pc", "C:\\path\\to\\wingsuit.exe", "--stdio"]
    },
    "cua-driver": {
      "command": "ssh",
      "args": ["my-pc", "C:\\path\\to\\cua-driver.exe", "mcp"]
    }
  }
}
```

For a Mac, use `"args": ["my-mac", "/path/to/wingsuit", "--stdio"]`. cua-driver for macOS installs with
`brew install --cask cuadriver` and runs as `cua-driver mcp`.

On the same machine, use Streamable HTTP at `http://127.0.0.1:8765/mcp` with
`Authorization: Bearer <token from token.txt in the data folder>`.

## Tools

| Tool | What it does |
| --- | --- |
| `board_show` | Show a `markdown`, `image` (base64, data URL or file path) or `html` (fragment, document or URL) box. Without `x`/`y` boxes stack at the top right. Options: `title`, `width`, `height`, `interactive`, `ttl_seconds`, `accent`. |
| `board_update` | Change fields of an existing box by `id`. |
| `board_remove`, `board_clear` | Remove one item or everything. |
| `board_status` | Status pill with a state colour (`listening`, `thinking`, `working`, `waiting`, `done`, `error`), at the top centre or at a given `x`/`y`. |
| `board_point` | Agent pointer with a caption that glides to a screen point. |
| `board_annotate` | Highlight rectangle or arrow with a label. |
| `board_ask` | Ask the user to pick an option and wait for the answer (or `timeout`), centred near the top or at a given `x`/`y`. Asks, the pointer and annotations always draw above html boxes. |
| `board_screenshot` | PNG of the screen with or without the board, with the scale to map back to screen pixels. |
| `board_info` | Screen size, scale, items, and boxes the user closed. |
| `board_config` | Show/hide the board, toggle hiding it from screen capture. |

Coordinates:
- Windows: physical screen pixels, the same space as cua-driver's `scope:"desktop"` and element `frame`s.
- macOS: points from the top-left of the main display, the same space as accessibility element frames.

Markdown support is deliberately small: headings, paragraphs, bullet and numbered lists, quotes, rules, fenced
code, pipe tables, `**bold**` and `` `code` ``. Use an `html` box for anything richer, including charts.
