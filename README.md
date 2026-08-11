# Claude Monthly Monitor

A lightweight Windows taskbar widget showing your **Claude Enterprise monthly dollar spend** against your seat's monthly limit — a single progress bar, updated every ~60 seconds.

Inspired by (and borrowing battle-tested Win32 patterns from) [CodeZeno/Claude-Code-Usage-Monitor](https://github.com/CodeZeno/Claude-Code-Usage-Monitor), which tracks the 5-hour/7-day percentage windows on subscription plans. This project instead tracks the **monthly `$used / $limit`** exposed for enterprise usage-based seats.

## How it works

- Reads your existing Claude Code OAuth credentials from `~/.claude/.credentials.json` (no API key or admin involvement required — it sees only *your* seat).
- Polls `https://api.anthropic.com/api/oauth/usage` and renders the `spend` block: dollars used, monthly limit, percent, and severity.
- If the token is expired, it triggers Claude Code's own refresh (by invoking the `claude` CLI) and re-reads the file — the same approach CodeZeno uses.

> **Note:** this endpoint is undocumented and may change without notice. The widget parses defensively and shows a "stale" state rather than failing if the response shape changes.

## Requirements

- Windows 10/11
- [Claude Code](https://claude.com/claude-code) installed and signed in to a Claude Enterprise account with usage-based seats

No other runtimes or tools required — the app is a single native executable.

## Install

Download `claude-monthly-monitor.exe` from the latest release and run it. Optionally enable **Start with Windows** from the tray menu.

## Development

```
cargo build --release
```

## License

MIT. Portions adapted from [Claude-Code-Usage-Monitor](https://github.com/CodeZeno/Claude-Code-Usage-Monitor) © Code Zeno Pty Ltd, MIT licensed — see `THIRD-PARTY-NOTICES.md`.
