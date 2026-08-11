# Claude Monthly Monitor

A lightweight Windows taskbar widget showing **Claude Enterprise monthly dollar spend** against your monthly limit. It's a single progress bar that updates every ~60 seconds.

## How it works

- Reads your existing Claude Code OAuth credentials from `~/.claude/.credentials.json` (no API key or admin required).
- Polls `https://api.anthropic.com/api/oauth/usage` and renders the `spend` block: dollars used, monthly limit, percent, and severity.
- If the token is expired, it triggers Claude Code's own refresh (by invoking the `claude` CLI) and re-reads the file.

> **Note:** technically Anthropic's endpoint is undocumented and could change anytime.

## Requirements

- Windows 10/11
- [Claude Code](https://claude.com/claude-code) installed and signed in to a Claude Enterprise account with usage-based seats


## Install

The app is a single native executable.

Download `claude-monthly-monitor.exe` from the latest release and run it. Optionally enable **Start with Windows** from the tray menu.

## Development

```
cargo build --release
```

## License

MIT. Portions adapted from [Claude-Code-Usage-Monitor](https://github.com/CodeZeno/Claude-Code-Usage-Monitor) © Code Zeno Pty Ltd, MIT licensed — see `THIRD-PARTY-NOTICES.md`.
