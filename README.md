# Wingsuit

**A heads-up display for AI agents on Windows.**

[![Wingsuit demo: an agent reads the Hacker News front page in Chrome and charts it on the board](docs/demo.jpg)](docs/demo.mp4)

*Demo (26 s, [watch](docs/demo.mp4)): the agent reads the Hacker News front page out of Chrome with cua-driver, charts
it on the board, points at the hottest stories, and asks before opening the most discussed thread.*

A transparent, click-through, always-on-top board for Windows that agents drive over MCP. Use it to show the user
rich information (markdown, images, HTML), point at things with a second cursor, highlight regions, show a status
pill, and ask the user to pick an option before doing something irreversible.

It is meant to sit next to a desktop automation driver such as [cua-driver](https://github.com/trycua/cua): the
driver does the clicking and typing, wingsuit does the showing.

- Single native exe (about 0.5 MB), Win32 + DirectComposition + Direct2D/DirectWrite.
- WebView2 is created only while an `html` box exists.
- The window never takes focus. It is click-through everywhere except box title bars (drag, close), boxes marked
  `interactive`, and `board_ask` prompts.
- Hidden from screen capture by default (`WDA_EXCLUDEFROMCAPTURE`), so automation screenshots don't see it.
  `board_screenshot` can include it.

## Build and run

```powershell
cargo build --release
.\target\release\wingsuit.exe            # starts the board and the MCP server on 127.0.0.1:8765
```

It must run in the user's desktop session. Over SSH, register a logon task and start it:

```powershell
schtasks /create /tn wingsuit /tr "D:\code\wingsuit\target\release\wingsuit.exe" /sc onlogon /it /rl limited /f
schtasks /run /tn wingsuit
```

`Ctrl+Alt+B` shows or hides the board. Logs and the access token live in `%LOCALAPPDATA%\wingsuit`.

Options: `--port <n>` or `WINGSUIT_PORT` (default 8765), `WINGSUIT_TOKEN` to set the token instead of the
generated `token.txt`.

## Connect an agent

Over stdio from another machine (nothing to tunnel, the token stays on the PC):

```json
{
  "mcpServers": {
    "wingsuit": {
      "command": "ssh",
      "args": ["my-pc", "D:\\code\\wingsuit\\target\\release\\wingsuit.exe", "--stdio"]
    },
    "cua-driver": {
      "command": "ssh",
      "args": ["my-pc", "C:\\Users\\<you>\\AppData\\Local\\Programs\\Cua\\cua-driver\\bin\\cua-driver.exe", "mcp"]
    }
  }
}
```

On the same machine, use Streamable HTTP at `http://127.0.0.1:8765/mcp` with
`Authorization: Bearer <token from %LOCALAPPDATA%\wingsuit\token.txt>`.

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
| `board_info` | Screen size, DPI scale, items, and boxes the user closed. |
| `board_config` | Show/hide the board, toggle hiding it from screen capture. |

All coordinates are physical screen pixels, the same space as cua-driver's `scope:"desktop"` and element `frame`s.

Markdown support is deliberately small: headings, paragraphs, bullet and numbered lists, quotes, rules, fenced
code, pipe tables, `**bold**` and `` `code` ``. Use an `html` box for anything richer, including charts.
