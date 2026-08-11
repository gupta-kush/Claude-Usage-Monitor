//! Minimal file logging for a windows-subsystem app (no console available).
//! Writes to %TEMP%\claude-monthly-monitor.log when the file's parent exists.

use std::io::Write;

pub fn log(msg: impl AsRef<str>) {
    let Some(path) = std::env::temp_dir().to_str().map(|t| format!("{t}\\claude-monthly-monitor.log")) else {
        return;
    };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let _ = writeln!(f, "[{ms}] {}", msg.as_ref());
    }
}
