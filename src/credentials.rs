//! Claude Code OAuth credential discovery and refresh.
//!
//! Adapted from CodeZeno/Claude-Code-Usage-Monitor (MIT) — see THIRD-PARTY-NOTICES.md.
//! The refresh strategy invokes the `claude` CLI with a trivial prompt, which
//! forces Claude Code's own internal OAuth token refresh, then re-reads the
//! credentials file. This avoids handling OAuth client secrets ourselves.

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Debug)]
pub struct Credentials {
    pub access_token: String,
    pub expires_at: Option<i64>,
}

#[derive(Deserialize)]
struct CredentialsFile {
    #[serde(rename = "claudeAiOauth")]
    claude_ai_oauth: Option<OauthBlock>,
}

#[derive(Deserialize)]
struct OauthBlock {
    #[serde(rename = "accessToken")]
    access_token: String,
    #[serde(rename = "expiresAt")]
    expires_at: Option<i64>,
}

pub fn credentials_path() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".claude").join(".credentials.json"))
}

pub fn read_credentials() -> Option<Credentials> {
    let path = credentials_path()?;
    let content = std::fs::read_to_string(path).ok()?;
    parse_credentials(&content)
}

fn parse_credentials(content: &str) -> Option<Credentials> {
    let file: CredentialsFile = serde_json::from_str(content).ok()?;
    let oauth = file.claude_ai_oauth?;
    if oauth.access_token.is_empty() {
        return None;
    }
    Some(Credentials {
        access_token: oauth.access_token,
        expires_at: oauth.expires_at,
    })
}

pub fn is_token_expired(expires_at: Option<i64>) -> bool {
    let Some(expires_at_ms) = expires_at else {
        // No expiry recorded — assume valid and let the API's 401 decide.
        return false;
    };
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    // Refresh 60s early to avoid using a token that dies mid-request.
    now_ms >= expires_at_ms - 60_000
}

/// Return valid credentials, triggering a CLI-driven refresh if expired.
pub fn fresh_credentials() -> Option<Credentials> {
    let creds = read_credentials()?;
    if !is_token_expired(creds.expires_at) {
        return Some(creds);
    }
    cli_refresh_token();
    let refreshed = read_credentials()?;
    if is_token_expired(refreshed.expires_at) {
        None
    } else {
        Some(refreshed)
    }
}

/// Invoke the Claude CLI with a minimal prompt to force its internal
/// OAuth token refresh. (Pattern from CodeZeno, MIT.)
pub fn cli_refresh_token() {
    let claude_path = resolve_claude_path();
    let is_cmd = claude_path.to_lowercase().ends_with(".cmd");

    let args: &[&str] = &["-p", "."];
    let mut cmd = if is_cmd {
        let mut c = Command::new("cmd.exe");
        c.arg("/c").arg(&claude_path).args(args);
        c
    } else {
        let mut c = Command::new(&claude_path);
        c.args(args);
        c
    };
    cmd.env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    let Ok(mut child) = cmd.spawn() else {
        return;
    };

    // Wait up to 30 seconds — never block the poll thread forever.
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if start.elapsed() > Duration::from_secs(30) {
                    let _ = child.kill();
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            Err(_) => break,
        }
    }
}

fn resolve_claude_path() -> String {
    for name in &["claude.cmd", "claude"] {
        if Command::new(name)
            .arg("--version")
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok()
        {
            return name.to_string();
        }
    }
    for name in &["claude.cmd", "claude"] {
        if let Ok(output) = Command::new("where.exe")
            .arg(name)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                if let Some(first_line) = stdout.lines().next() {
                    let path = first_line.trim().to_string();
                    if !path.is_empty() {
                        return path;
                    }
                }
            }
        }
    }
    "claude.cmd".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_credentials_file() {
        let json = r#"{"claudeAiOauth":{"accessToken":"tok","expiresAt":1786475980266,"scopes":["user:inference"]}}"#;
        let creds = parse_credentials(json).unwrap();
        assert_eq!(creds.access_token, "tok");
        assert_eq!(creds.expires_at, Some(1786475980266));
    }

    #[test]
    fn rejects_empty_token() {
        let json = r#"{"claudeAiOauth":{"accessToken":""}}"#;
        assert!(parse_credentials(json).is_none());
    }
}
