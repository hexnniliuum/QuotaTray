use std::time::Duration;

use serde_json::Value;

use crate::model::{Provider, ProviderSnapshot, UsageWindow, now_unix, parse_rfc3339_unix};
use crate::process::{self, OutputError};
use crate::settings::{ProviderSettings, Source, try_sources};
use crate::wsl;

const SIGN_IN_NEEDED: &str = "Sign-in or verification needed. Run agy, then refresh.";
const TIMEOUT: Duration = Duration::from_secs(20);
const FIVE_HOURS: i64 = 5 * 60 * 60;
const SEVEN_DAYS: i64 = 7 * 24 * 60 * 60;

/// Reads usage from `agy usage --json`, which handles sign-in itself.
pub fn refresh(config: &ProviderSettings) -> Result<ProviderSnapshot, String> {
    try_sources(config.source, |source| {
        let command = if source == Source::Wsl {
            wsl::agy_usage_command(config)
        } else {
            let mut command = process::windows_command("agy");
            command.args(["usage", "--json"]);
            // agy reports no sign-in when run from a WSL network path.
            if let Some(home) = std::env::var_os("USERPROFILE") {
                command.current_dir(home);
            }
            command
        };
        let output = match process::output_timeout(command, TIMEOUT) {
            Ok((status, output)) if status.success() => output,
            // 127: the WSL shell could not find agy.
            Ok((status, _)) if source == Source::Wsl && status.code() == Some(127) => {
                return Err(not_found());
            }
            Ok(_) => return Err(SIGN_IN_NEEDED.to_string()),
            Err(OutputError::Spawn) => return Err(not_found()),
            Err(OutputError::TimedOut) => return Err("agy usage timed out.".to_string()),
            Err(OutputError::Read) => return Err("agy usage output could not be read.".into()),
        };
        let value: Value = serde_json::from_slice(&output)
            .map_err(|_| "agy usage returned invalid JSON.".to_string())?;
        parse_usage(&value, now_unix())
    })
    // The card shows one line, so the sign-in step wins over other sources' errors.
    .map_err(|error| {
        if error.contains(SIGN_IN_NEEDED) {
            SIGN_IN_NEEDED.to_string()
        } else {
            error
        }
    })
}

fn not_found() -> String {
    "agy was not found. Install the Antigravity CLI.".to_string()
}

/// Shows the Gemini group: Session (its 5-hour window, once opened) and Weekly.
fn parse_usage(value: &Value, now: i64) -> Result<ProviderSnapshot, String> {
    let groups = value
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .ok_or("agy usage returned no usage groups.")?;
    let group = groups
        .iter()
        .find(|group| {
            group
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.to_ascii_lowercase().contains("gemini"))
        })
        .ok_or("agy usage returned no Gemini group.")?;
    let mut snapshot = ProviderSnapshot::empty(Provider::Antigravity);
    snapshot.session =
        bucket(group, "5h", "Session", FIVE_HOURS).filter(|window| window.resets_at_unix.is_some());
    snapshot.weekly = bucket(group, "weekly", "Weekly", SEVEN_DAYS);
    if snapshot.weekly.is_none() {
        return Err("agy usage returned no weekly limit.".to_string());
    }
    snapshot.last_updated_unix = Some(now);
    Ok(snapshot)
}

/// A window not opened yet reports the 1970 epoch as its reset; its reset is
/// then unknown.
fn bucket(group: &Value, window: &str, label: &str, duration: i64) -> Option<UsageWindow> {
    let bucket = group
        .get("buckets")?
        .as_array()?
        .iter()
        .find(|bucket| bucket.get("window").and_then(Value::as_str) == Some(window))?;
    let remaining = bucket.get("remaining_fraction")?.as_f64()?;
    let reset = bucket
        .get("reset_time")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_unix)
        .filter(|reset| *reset > 0);
    Some(
        UsageWindow::new(label, (1.0 - remaining) * 100.0, reset)
            .with_duration_secs(Some(duration)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[
        {"name":"Claude and GPT models","buckets":[
            {"window":"weekly","remaining_fraction":0.75,"reset_time":"2026-12-09T15:38:35Z"},
            {"window":"5h","remaining_fraction":0.5,"reset_time":"2026-12-02T20:38:35Z"}]},
        {"name":"Gemini Models","buckets":[
            {"window":"weekly","remaining_fraction":0.99,"reset_time":"2026-12-09T15:38:35Z"},
            {"window":"5h","remaining_fraction":0.97,"reset_time":"2026-12-02T20:38:35Z"}]}]}}}"#;

    #[test]
    fn gemini_group_fills_session_and_weekly() {
        let value: Value = serde_json::from_str(SAMPLE).unwrap();
        let snapshot = parse_usage(&value, 1_000).unwrap();
        let session = snapshot.session.unwrap();
        assert!((session.used_percent - 3.0).abs() < 1e-9);
        assert_eq!(
            session.resets_at_unix,
            parse_rfc3339_unix("2026-12-02T20:38:35Z")
        );
        assert_eq!(session.duration_secs, Some(FIVE_HOURS));
        let weekly = snapshot.weekly.unwrap();
        assert!((weekly.used_percent - 1.0).abs() < 1e-9);
        assert_eq!(weekly.duration_secs, Some(SEVEN_DAYS));
        assert!(snapshot.model_windows.is_empty());
        assert_eq!(snapshot.last_updated_unix, Some(1_000));
    }

    #[test]
    fn unopened_windows_hide_the_session_and_have_no_reset() {
        let value: Value = serde_json::from_str(
            r#"{"command":{"data":{"groups":[{"name":"Gemini Models","buckets":[
                {"window":"weekly","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"},
                {"window":"5h","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"}]}]}}}"#,
        )
        .unwrap();
        let snapshot = parse_usage(&value, 1_000).unwrap();
        assert!(snapshot.session.is_none());
        let weekly = snapshot.weekly.unwrap();
        assert_eq!(weekly.used_percent, 0.0);
        assert_eq!(weekly.resets_at_unix, None);
    }

    #[test]
    fn missing_gemini_group_or_weekly_limit_are_errors() {
        for body in [
            r#"{"command":{"data":{"groups":[]}}}"#,
            r#"{"command":{"data":{"groups":[{"name":"Claude and GPT models","buckets":[
                {"window":"weekly","remaining_fraction":0.5,"reset_time":"2026-12-09T15:38:35Z"}]}]}}}"#,
            r#"{"command":{"data":{"groups":[{"name":"Gemini Models","buckets":[]}]}}}"#,
            r#"{"status":"SUCCESS"}"#,
        ] {
            assert!(parse_usage(&serde_json::from_str(body).unwrap(), 1_000).is_err());
        }
    }
}
