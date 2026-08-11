//! Fetches monthly spend data from the (undocumented) Claude OAuth usage endpoint.
//!
//! Unlike CodeZeno's monitor, which reads the `five_hour`/`seven_day` percentage
//! buckets, this parses the `spend` block (dollars used vs. monthly limit) that
//! the endpoint returns for Claude Enterprise usage-based seats, falling back to
//! the `extra_usage` block when `spend` is absent. Both are parsed defensively:
//! the endpoint is undocumented, so a shape change must degrade to a "stale"
//! display, never a crash.

use std::time::{Duration, SystemTime};

use serde::Deserialize;

use crate::credentials;

const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollError {
    NoCredentials,
    TokenExpired,
    AuthRequired,
    RateLimited,
    RequestFailed,
    NoSpendData,
}

#[derive(Clone, Debug)]
pub struct SpendSnapshot {
    /// Spend so far this period, in minor units (cents).
    pub used_minor: f64,
    /// Monthly limit in minor units; None = unlimited / not reported.
    pub limit_minor: Option<f64>,
    /// Percent of limit used (0-100), if computable.
    pub percent: Option<f64>,
    pub currency: String,
    /// Server-reported severity ("normal", ...) if present. Not rendered yet;
    /// kept for threshold notifications in a later phase.
    #[allow(dead_code)]
    pub severity: Option<String>,
    /// True when the server says the spend limit has been reached.
    pub limit_reached: bool,
    pub fetched_at: SystemTime,
}

impl SpendSnapshot {
    pub fn used_display(&self) -> String {
        format!("${:.2}", self.used_minor / 100.0)
    }

    pub fn limit_display(&self) -> String {
        match self.limit_minor {
            Some(limit) => format!("${:.0}", limit / 100.0),
            None => "∞".to_string(),
        }
    }

    pub fn percent_display(&self) -> String {
        match self.percent {
            Some(p) => format!("{p:.0}%"),
            None => "–".to_string(),
        }
    }
}

// --- Response shapes (all fields optional: parse defensively) ---

#[derive(Deserialize)]
struct UsageResponse {
    spend: Option<SpendBlock>,
    extra_usage: Option<ExtraUsageBlock>,
}

#[derive(Deserialize)]
struct SpendBlock {
    used: Option<Money>,
    limit: Option<Money>,
    percent: Option<f64>,
    severity: Option<String>,
    enabled: Option<bool>,
}

#[derive(Deserialize)]
struct Money {
    amount_minor: Option<f64>,
    currency: Option<String>,
}

#[derive(Deserialize)]
struct ExtraUsageBlock {
    monthly_limit: Option<f64>,
    used_credits: Option<f64>,
    utilization: Option<f64>,
    currency: Option<String>,
    spend_limit_reached: Option<bool>,
}

pub fn poll() -> Result<SpendSnapshot, PollError> {
    let creds = credentials::fresh_credentials().ok_or(PollError::NoCredentials)?;
    match fetch_spend(&creds.access_token) {
        Err(PollError::AuthRequired) => {
            // Token may have been revoked rather than expired; force a refresh
            // and retry once.
            credentials::cli_refresh_token();
            let refreshed = credentials::read_credentials().ok_or(PollError::TokenExpired)?;
            fetch_spend(&refreshed.access_token)
        }
        other => other,
    }
}

fn fetch_spend(token: &str) -> Result<SpendSnapshot, PollError> {
    let agent = build_agent()?;
    let resp = match agent
        .get(USAGE_URL)
        .set("Authorization", &format!("Bearer {token}"))
        .set("anthropic-beta", "oauth-2025-04-20")
        .call()
    {
        Ok(resp) => resp,
        Err(ureq::Error::Status(code, _)) if code == 401 || code == 403 => {
            return Err(PollError::AuthRequired);
        }
        Err(ureq::Error::Status(429, _)) => return Err(PollError::RateLimited),
        Err(_) => return Err(PollError::RequestFailed),
    };

    let body = resp.into_string().map_err(|_| PollError::RequestFailed)?;
    parse_spend(&body).ok_or(PollError::NoSpendData)
}

fn parse_spend(body: &str) -> Option<SpendSnapshot> {
    let response: UsageResponse = serde_json::from_str(body).ok()?;
    let now = SystemTime::now();

    // Preferred: the structured `spend` block.
    if let Some(spend) = response.spend {
        if spend.enabled.unwrap_or(true) {
            if let Some(used) = spend.used.as_ref().and_then(|m| m.amount_minor) {
                let limit = spend.limit.as_ref().and_then(|m| m.amount_minor);
                let percent = spend.percent.or_else(|| {
                    limit.filter(|l| *l > 0.0).map(|l| used / l * 100.0)
                });
                let limit_reached = percent.map(|p| p >= 100.0).unwrap_or(false);
                return Some(SpendSnapshot {
                    used_minor: used,
                    limit_minor: limit,
                    percent,
                    currency: spend
                        .used
                        .as_ref()
                        .and_then(|m| m.currency.clone())
                        .unwrap_or_else(|| "USD".to_string()),
                    severity: spend.severity,
                    limit_reached,
                    fetched_at: now,
                });
            }
        }
    }

    // Fallback: the `extra_usage` block (same data, older shape).
    if let Some(extra) = response.extra_usage {
        if let Some(used) = extra.used_credits {
            return Some(SpendSnapshot {
                used_minor: used,
                limit_minor: extra.monthly_limit,
                percent: extra.utilization,
                currency: extra.currency.unwrap_or_else(|| "USD".to_string()),
                severity: None,
                limit_reached: extra.spend_limit_reached.unwrap_or(false),
                fetched_at: now,
            });
        }
    }

    None
}

// --- Snapshot cache: survive restarts and outages with last-known values ---

#[derive(serde::Serialize, Deserialize)]
struct CachedSnapshot {
    used_minor: f64,
    limit_minor: Option<f64>,
    percent: Option<f64>,
    currency: String,
    limit_reached: bool,
    fetched_at_unix: u64,
}

fn cache_path() -> Option<std::path::PathBuf> {
    Some(
        dirs::config_dir()?
            .join("ClaudeMonthlyMonitor")
            .join("last_snapshot.json"),
    )
}

pub fn save_cache(snap: &SpendSnapshot) {
    let Some(path) = cache_path() else { return };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let cached = CachedSnapshot {
        used_minor: snap.used_minor,
        limit_minor: snap.limit_minor,
        percent: snap.percent,
        currency: snap.currency.clone(),
        limit_reached: snap.limit_reached,
        fetched_at_unix: snap
            .fetched_at
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    };
    if let Ok(json) = serde_json::to_string(&cached) {
        let _ = std::fs::write(path, json);
    }
}

pub fn load_cache() -> Option<SpendSnapshot> {
    let content = std::fs::read_to_string(cache_path()?).ok()?;
    let cached: CachedSnapshot = serde_json::from_str(&content).ok()?;
    Some(SpendSnapshot {
        used_minor: cached.used_minor,
        limit_minor: cached.limit_minor,
        percent: cached.percent,
        currency: cached.currency,
        severity: None,
        limit_reached: cached.limit_reached,
        fetched_at: std::time::UNIX_EPOCH + Duration::from_secs(cached.fetched_at_unix),
    })
}

fn build_agent() -> Result<ureq::Agent, PollError> {
    let tls = native_tls::TlsConnector::new().map_err(|_| PollError::RequestFailed)?;
    Ok(ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .tls_connector(std::sync::Arc::new(tls))
        .build())
}

/// UTC timestamp (secs since epoch) of the first instant of next month —
/// when monthly spend resets.
pub fn next_month_reset_utc() -> Option<SystemTime> {
    let now = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs() as i64;
    // Civil date math without a chrono dependency (days since epoch → y/m/d).
    let days = now.div_euclid(86_400);
    let (y, m, _d) = civil_from_days(days);
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    let next_days = days_from_civil(ny, nm, 1);
    Some(std::time::UNIX_EPOCH + Duration::from_secs((next_days * 86_400) as u64))
}

// Howard Hinnant's civil calendar algorithms.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL_RESPONSE: &str = r#"{
        "five_hour": null,
        "seven_day": null,
        "extra_usage": {
            "is_enabled": true, "monthly_limit": 20000, "used_credits": 3167.0,
            "utilization": 15.835, "currency": "USD", "spend_limit_reached": false
        },
        "spend": {
            "used": {"amount_minor": 3167, "currency": "USD", "exponent": 2},
            "limit": {"amount_minor": 20000, "currency": "USD", "exponent": 2},
            "percent": 16, "severity": "normal", "enabled": true
        }
    }"#;

    #[test]
    fn parses_spend_block() {
        let snap = parse_spend(REAL_RESPONSE).unwrap();
        assert_eq!(snap.used_minor, 3167.0);
        assert_eq!(snap.limit_minor, Some(20000.0));
        assert_eq!(snap.percent, Some(16.0));
        assert_eq!(snap.currency, "USD");
        assert!(!snap.limit_reached);
        assert_eq!(snap.used_display(), "$31.67");
        assert_eq!(snap.limit_display(), "$200");
    }

    #[test]
    fn falls_back_to_extra_usage() {
        let body = r#"{"extra_usage": {"monthly_limit": 20000, "used_credits": 3167.0, "utilization": 15.835, "currency": "USD"}}"#;
        let snap = parse_spend(body).unwrap();
        assert_eq!(snap.used_minor, 3167.0);
        assert_eq!(snap.percent, Some(15.835));
    }

    #[test]
    fn unknown_shape_returns_none_not_panic() {
        assert!(parse_spend(r#"{"totally": "different"}"#).is_none());
        assert!(parse_spend("not json").is_none());
        assert!(parse_spend(r#"{"spend": {"enabled": false}}"#).is_none());
    }

    #[test]
    fn computes_percent_when_missing() {
        let body = r#"{"spend": {"used": {"amount_minor": 5000}, "limit": {"amount_minor": 20000}}}"#;
        let snap = parse_spend(body).unwrap();
        assert_eq!(snap.percent, Some(25.0));
    }

    #[test]
    fn month_reset_is_first_of_month() {
        let reset = next_month_reset_utc().unwrap();
        let secs = reset.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        let (_, _, d) = civil_from_days(secs.div_euclid(86_400));
        assert_eq!(d, 1);
        assert_eq!(secs.rem_euclid(86_400), 0);
    }
}
