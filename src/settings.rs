//! Persistent settings in %APPDATA%\ClaudeUsageMonitor\settings.json.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Seconds between polls of the usage endpoint.
    pub poll_interval_secs: u64,
    /// Saved widget position (screen coordinates). None = auto (above tray).
    /// Used only in the floating fallback when taskbar embedding fails.
    pub window_x: Option<i32>,
    pub window_y: Option<i32>,
    /// Horizontal distance (physical px) from the taskbar's left edge.
    /// Default leaves room for the Windows widgets entry point.
    pub left_offset: i32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            poll_interval_secs: 60,
            window_x: None,
            window_y: None,
            left_offset: 180,
        }
    }
}

fn settings_path() -> Option<PathBuf> {
    Some(
        dirs::config_dir()? // %APPDATA%
            .join("ClaudeUsageMonitor")
            .join("settings.json"),
    )
}

pub fn load() -> Settings {
    let Some(path) = settings_path() else {
        return Settings::default();
    };
    std::fs::read_to_string(path)
        .ok()
        .and_then(|content| serde_json::from_str(&content).ok())
        .unwrap_or_default()
}

pub fn save(settings: &Settings) {
    let Some(path) = settings_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(settings) {
        let _ = std::fs::write(path, json);
    }
}

/// Enable/disable launch at login via the HKCU Run key.
pub fn set_start_with_windows(enable: bool) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE: &str = "ClaudeUsageMonitor";

    let mut cmd = std::process::Command::new("reg.exe");
    if enable {
        let exe = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        cmd.args(["add", RUN_KEY, "/v", VALUE, "/t", "REG_SZ", "/d", &exe, "/f"]);
    } else {
        cmd.args(["delete", RUN_KEY, "/v", VALUE, "/f"]);
    }
    let _ = cmd
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

pub fn is_start_with_windows() -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("reg.exe")
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "ClaudeUsageMonitor",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}
