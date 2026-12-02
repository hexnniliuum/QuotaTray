use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Value, json};

use crate::model::{
    ExtraUsageBudget, Provider, ProviderSnapshot, ResetCredit, ResetCredits, ResetOutcome,
    UsageWindow, now_unix, parse_rfc3339_unix,
};
use crate::providers::RATE_LIMITED;
use crate::settings::{ProviderSettings, Source, try_sources};
use crate::{winhttp, wsl};

const USAGE_HOST: &str = "api.anthropic.com";
// cedar_ember asks the service to include banked reset credits.
const USAGE_PATH: &str = "/api/oauth/usage?cedar_ember=1";
// The service offers banked resets only to the Claude Code CLI surface.
const CLI_USER_AGENT: &str = "claude-cli/2.1.322 (external, cli)";

/// Reads live usage from the first environment that answers. When none does,
/// returns the usage Claude Code saved in the first environment that failed,
/// carrying the failure in `error`.
pub fn refresh(config: &ProviderSettings) -> Result<ProviderSnapshot, String> {
    let mut saved = None;
    try_sources(config.source, |source| {
        let root = source_root(config, source)?;
        let live = read_access_token_from(&root.join(".credentials.json"))
            .and_then(|token| fetch_usage(&token));
        if live.is_err() && saved.is_none() {
            saved = read_saved_usage(&root, now_unix());
        }
        live
    })
    .or_else(|error| match saved {
        Some(mut snapshot) => {
            snapshot.error = Some(error);
            Ok(snapshot)
        }
        None => Err(error),
    })
}

fn source_root(config: &ProviderSettings, source: Source) -> Result<PathBuf, String> {
    match source {
        Source::Wsl => wsl::config_path(config, Provider::Claude),
        _ => config.windows_dir(Provider::Claude),
    }
}

fn auth_headers(authorization: &str) -> [(&str, &str); 5] {
    [
        ("Authorization", authorization),
        ("Accept", "application/json"),
        ("Content-Type", "application/json"),
        ("anthropic-beta", "oauth-2025-04-20"),
        ("User-Agent", CLI_USER_AGENT),
    ]
}

fn fetch_usage(token: &str) -> Result<ProviderSnapshot, String> {
    let authorization = format!("Bearer {token}");
    let (status, body) = winhttp::get(USAGE_HOST, USAGE_PATH, &auth_headers(&authorization))?;
    if status != 200 {
        return Err(match status {
            401 => "Claude login expired. Sign in to Claude Code in the selected environment."
                .to_string(),
            403 => "Claude usage access is unavailable for this account.".to_string(),
            429 => format!("Claude {RATE_LIMITED}"),
            _ => format!("Claude usage service returned HTTP {status}."),
        });
    }

    let value: Value = serde_json::from_slice(&body)
        .map_err(|error| format!("Claude returned invalid usage data: {error}"))?;
    parse_usage(&value, now_unix())
}

fn parse_usage(value: &Value, now: i64) -> Result<ProviderSnapshot, String> {
    let mut snapshot = ProviderSnapshot::empty(Provider::Claude);
    snapshot.session = parse_window(value, "five_hour", "Session")
        .or_else(|| parse_limit_window(value, "session", "Session", None))
        .map(|window| window.with_duration_secs(Some(FIVE_HOURS)));
    snapshot.weekly = parse_window(value, "seven_day", "Weekly")
        .or_else(|| parse_limit_window(value, "weekly_all", "Weekly", None))
        .map(|window| window.with_duration_secs(Some(SEVEN_DAYS)));
    if let Some(fable) = parse_limit_window(value, "weekly_scoped", "Fable 5", Some("fable"))
        .or_else(|| parse_window(value, "seven_day_overage_included", "Fable 5"))
    {
        snapshot
            .model_windows
            .push(fable.with_duration_secs(Some(SEVEN_DAYS)));
    }
    snapshot.extra_usage = parse_extra_usage(value);
    snapshot.reset_credits = parse_reset_credits(value, now);
    snapshot.last_updated_unix = Some(now);
    if !has_usage(&snapshot) {
        return Err("Claude returned no session or weekly usage windows.".to_string());
    }
    Ok(snapshot)
}

fn has_usage(snapshot: &ProviderSnapshot) -> bool {
    snapshot.session.is_some()
        || snapshot.weekly.is_some()
        || !snapshot.model_windows.is_empty()
        || snapshot.extra_usage.is_some()
}

fn read_saved_usage(root: &Path, now: i64) -> Option<ProviderSnapshot> {
    let content = fs::read_to_string(account_file(root)).ok()?;
    saved_usage(&serde_json::from_str(&content).ok()?, now)
}

/// Parses `cachedUsageUtilization`, the last usage Claude Code fetched, from
/// a parsed `.claude.json`. It is used only when it belongs to the account
/// signed in there, and never offers resets or windows that already reset.
fn saved_usage(config: &Value, now: i64) -> Option<ProviderSnapshot> {
    let saved = config.get("cachedUsageUtilization")?;
    let account = config
        .pointer("/oauthAccount/accountUuid")?
        .as_str()
        .filter(|account| !account.is_empty())?;
    if saved.get("accountUuid")?.as_str()? != account {
        return None;
    }
    let fetched_at = saved.get("fetchedAtMs")?.as_f64()? / 1000.0;
    let mut snapshot = parse_usage(saved.get("utilization")?, now).ok()?;
    snapshot.session = snapshot.session.filter(|window| window.is_applicable(now));
    snapshot.weekly = snapshot.weekly.filter(|window| window.is_applicable(now));
    snapshot
        .model_windows
        .retain(|window| window.is_applicable(now));
    snapshot.reset_credits = None;
    snapshot.from_session_history = true;
    snapshot.last_updated_unix = Some(fetched_at as i64);
    has_usage(&snapshot).then_some(snapshot)
}

fn read_access_token_from(path: &std::path::Path) -> Result<String, String> {
    let content = fs::read_to_string(path).map_err(|_| {
        "Claude login was not found. Sign in to Claude Code or check Settings.".to_string()
    })?;
    let value: Value = serde_json::from_str(&content)
        .map_err(|_| "Claude credentials could not be read.".to_string())?;
    value
        .pointer("/claudeAiOauth/accessToken")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "Claude OAuth login was not found.".to_string())
}

/// The account a reset was offered for, read from one source. Redemption
/// rereads the login and refuses to run if the account or offered credit
/// changed. It never falls back to another source.
pub struct ResetSession {
    root: PathBuf,
    pub snapshot: ProviderSnapshot,
    organization: String,
}

// Request ids of attempts without a definite outcome, as (organization, grant
// id, request id). A retry of the same grant reuses its id, so the service can
// recognize a reset that already went through instead of spending another.
type PendingRequests = Mutex<Vec<(String, String, String)>>;
static PENDING_REQUESTS: PendingRequests = Mutex::new(Vec::new());

impl ResetSession {
    pub fn open(config: &ProviderSettings) -> Result<Self, String> {
        try_sources(config.source, |source| {
            let root = source_root(config, source)?;
            let token = read_access_token_from(&root.join(".credentials.json"))?;
            let organization = read_account(&root)?;
            let snapshot = fetch_usage(&token)?;
            Ok(Self {
                root,
                snapshot,
                organization,
            })
        })
    }

    /// Redeems `grant_id`, one of the choices offered from `snapshot`, after
    /// checking it is still offered. `fresh_request_id` is used unless an
    /// unconfirmed attempt for the same grant is still pending.
    pub fn consume(&self, grant_id: &str, fresh_request_id: &str) -> Result<ResetOutcome, String> {
        let token = read_access_token_from(&self.root.join(".credentials.json"))?;
        if read_account(&self.root)? != self.organization {
            return Err("The Claude account changed. Reopen Reset.".into());
        }
        let latest = fetch_usage(&token)?;
        let credits = latest
            .reset_credits
            .ok_or("Claude no longer offers resets for this account.")?;
        if credits.available_count == 0 {
            return Ok(ResetOutcome::NoCredit);
        }
        if !credits
            .choices(now_unix())
            .iter()
            .any(|credit| credit.id == grant_id)
        {
            return Err("That reset is no longer available. Reopen Reset.".into());
        }

        redeem_once(
            &PENDING_REQUESTS,
            &self.organization,
            grant_id,
            fresh_request_id,
            |request_id| redeem(&token, &self.organization, grant_id, request_id),
        )
    }
}

/// Sends one claim, reusing the request id of an earlier attempt on the same
/// grant. Only a definite outcome forgets the id; any error keeps it, because
/// an earlier attempt may have succeeded even if this one was rejected.
fn redeem_once(
    pending: &PendingRequests,
    organization: &str,
    grant_id: &str,
    fresh_request_id: &str,
    send: impl FnOnce(&str) -> Result<ResetOutcome, String>,
) -> Result<ResetOutcome, String> {
    let mut pending = pending.lock().unwrap_or_else(|error| error.into_inner());
    let position = pending
        .iter()
        .position(|(org, grant, _)| org == organization && grant == grant_id);
    let request_id = match position {
        Some(index) => pending[index].2.clone(),
        None => {
            pending.push((
                organization.to_string(),
                grant_id.to_string(),
                fresh_request_id.to_string(),
            ));
            fresh_request_id.to_string()
        }
    };
    let result = send(&request_id);
    if result.is_ok() {
        pending.retain(|(org, grant, _)| !(org == organization && grant == grant_id));
    }
    result
}

fn redeem(
    token: &str,
    organization: &str,
    grant_id: &str,
    request_id: &str,
) -> Result<ResetOutcome, String> {
    let authorization = format!("Bearer {token}");
    let body = json!({
        "program": "cedar_ember",
        "grant_id": grant_id,
        "request_id": request_id,
    })
    .to_string();
    let path = format!("/api/organizations/{organization}/reset_rate_limits");
    match winhttp::post(
        USAGE_HOST,
        &path,
        &auth_headers(&authorization),
        body.as_bytes(),
    ) {
        Ok((status, body)) => claim_outcome(status, &body),
        Err(_) => Err(unconfirmed()),
    }
}

fn unconfirmed() -> String {
    "Claude could not confirm the reset. Check Claude usage before trying again.".into()
}

fn claim_outcome(status: u32, body: &[u8]) -> Result<ResetOutcome, String> {
    match status {
        200 => {}
        401 | 403 => return Err("Sign in to Claude again to redeem resets.".into()),
        429 => return Err("Claude is rate-limiting resets. Try again soon.".into()),
        _ => return Err(unconfirmed()),
    }
    let value: Value = serde_json::from_slice(body).map_err(|_| unconfirmed())?;
    match value.get("result").and_then(Value::as_str) {
        Some("reset") => Ok(ResetOutcome::Applied),
        Some("already_used") => Ok(ResetOutcome::AlreadyApplied),
        Some("not_limited") => Ok(ResetOutcome::NothingToReset),
        Some("ineligible") => Ok(ResetOutcome::NoCredit),
        Some("cooldown") => Err("Claude resets are cooling down. Try again later.".into()),
        _ => Err(unconfirmed()),
    }
}

/// Reads the signed-in organization.
fn read_account(root: &Path) -> Result<String, String> {
    let content = fs::read_to_string(account_file(root))
        .map_err(|_| "Claude account details were not found. Sign in to Claude Code again.")?;
    let value: Value = serde_json::from_str(&content)
        .map_err(|_| "Claude account details could not be read.".to_string())?;
    value
        .pointer("/oauthAccount/organizationUuid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| valid_organization_id(id))
        .map(str::to_owned)
        .ok_or_else(|| "Sign in to Claude again to redeem resets.".to_string())
}

/// Claude Code keeps `.claude.json` inside a custom config dir, or beside the
/// default `.claude` dir. Other dirs never borrow their parent's file, which
/// may be another account's.
fn account_file(root: &Path) -> PathBuf {
    let inside = root.join(".claude.json");
    match root.parent() {
        Some(parent) if !inside.is_file() && root.file_name() == Some(".claude".as_ref()) => {
            parent.join(".claude.json")
        }
        _ => inside,
    }
}

fn valid_organization_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn valid_grant_id(id: &str) -> bool {
    (1..=40).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

struct Grant<'a> {
    id: &'a str,
    resets_left: u64,
    ends_at: Option<i64>,
    title: &'static str,
}

/// Counts usable banked resets and offers one choice per reset kind: the
/// kind's soonest-expiring grant. `next_grant_id` is ignored because it can
/// still name a spent grant right after a reset; redemption names the chosen
/// grant and the service refuses one that cannot be used yet.
fn parse_reset_credits(root: &Value, now: i64) -> Option<ResetCredits> {
    let block = root.get("cedar_ember")?;
    if !block.get("eligible")?.as_bool()? {
        return None;
    }
    let live: Vec<Grant> = block
        .get("grants")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|grant| {
            let id = grant.get("id")?.as_str().filter(|id| valid_grant_id(id))?;
            let resets_left = grant
                .get("resets_left")?
                .as_u64()
                .filter(|left| *left > 0)?;
            if grant.get("paused").and_then(Value::as_bool) == Some(true)
                || grant.get("usable_now").and_then(Value::as_bool) != Some(true)
            {
                return None;
            }
            let ends_at = match grant.get("ends_at") {
                None | Some(Value::Null) => None,
                Some(value) => {
                    Some(parse_rfc3339_unix(value.as_str()?).filter(|ends_at| *ends_at > now)?)
                }
            };
            let title = reset_kind(grant);
            Some(Grant {
                id,
                resets_left,
                ends_at,
                title,
            })
        })
        .collect();
    let mut credits: Vec<(ResetCredit, u64)> = Vec::new();
    for grant in &live {
        let existing = credits
            .iter_mut()
            .find(|(credit, _)| credit.title == grant.title);
        match existing {
            Some((credit, count)) => {
                *count += grant.resets_left;
                if grant.ends_at.unwrap_or(i64::MAX) < credit.expires_at.unwrap_or(i64::MAX) {
                    credit.id = grant.id.to_string();
                    credit.expires_at = grant.ends_at;
                }
            }
            None => credits.push((
                ResetCredit {
                    id: grant.id.to_string(),
                    title: grant.title.to_string(),
                    expires_at: grant.ends_at,
                    expiry_known: true,
                },
                grant.resets_left,
            )),
        }
    }
    Some(ResetCredits {
        available_count: credits.iter().map(|(_, count)| count).sum(),
        credits: Some(
            credits
                .into_iter()
                .map(|(mut credit, count)| {
                    if count > 1 {
                        credit.title = format!("{} ×{count}", credit.title);
                    }
                    credit
                })
                .collect(),
        ),
    })
}

/// Names a grant by the usage windows it clears.
fn reset_kind(grant: &Value) -> &'static str {
    let clears = |window: &str| {
        grant
            .get("clears")
            .and_then(Value::as_array)
            .is_some_and(|clears| clears.iter().any(|value| value.as_str() == Some(window)))
    };
    if clears("seven_day") {
        "Weekly reset"
    } else if clears("seven_day_overage_included") {
        "Fable reset"
    } else {
        "Claude reset"
    }
}

const FIVE_HOURS: i64 = 5 * 3_600;
const SEVEN_DAYS: i64 = 7 * 86_400;

fn parse_window(root: &Value, key: &str, label: &str) -> Option<UsageWindow> {
    let value = root.get(key)?;
    let utilization = value.get("utilization")?.as_f64()?;
    let resets_at = value
        .get("resets_at")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_unix);
    Some(UsageWindow::new(label, utilization, resets_at))
}

fn parse_limit_window(
    root: &Value,
    kind: &str,
    label: &str,
    model_name: Option<&str>,
) -> Option<UsageWindow> {
    let limit = root.get("limits")?.as_array()?.iter().find(|limit| {
        if limit.get("kind").and_then(Value::as_str) != Some(kind) {
            return false;
        }
        let Some(model_name) = model_name else {
            return true;
        };
        limit
            .pointer("/scope/model/display_name")
            .and_then(Value::as_str)
            .is_some_and(|display_name| {
                display_name
                    .to_ascii_lowercase()
                    .contains(&model_name.to_ascii_lowercase())
            })
    })?;
    let used_percent = limit.get("percent")?.as_f64()?;
    let resets_at = limit
        .get("resets_at")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_unix);
    if used_percent == 0.0 && resets_at.is_none() {
        return None;
    }
    Some(UsageWindow::new(label, used_percent, resets_at))
}

fn parse_extra_usage(root: &Value) -> Option<ExtraUsageBudget> {
    let extra = root.get("extra_usage")?;
    if !extra.get("is_enabled")?.as_bool()? {
        return None;
    }

    if let Some(used) = root.pointer("/spend/used") {
        let used_minor = used.get("amount_minor")?.as_i64()?;
        let currency = used.get("currency")?.as_str()?;
        let decimal_places = used.get("exponent")?.as_u64()?.try_into().ok()?;
        let limit_minor = root
            .pointer("/spend/limit")
            .filter(|limit| !limit.is_null())
            .and_then(|limit| {
                let same_units = limit.get("currency")?.as_str()? == currency
                    && limit.get("exponent")?.as_u64()? == u64::from(decimal_places);
                same_units
                    .then(|| limit.get("amount_minor")?.as_i64())
                    .flatten()
            });
        return Some(ExtraUsageBudget::new(
            used_minor,
            limit_minor,
            currency,
            decimal_places,
        ));
    }

    let used_minor = extra.get("used_credits")?.as_f64()?.round() as i64;
    let limit_minor = extra
        .get("monthly_limit")
        .filter(|limit| !limit.is_null())
        .and_then(Value::as_f64)
        .map(|limit| limit.round() as i64);
    let currency = extra.get("currency")?.as_str()?;
    let decimal_places = extra.get("decimal_places")?.as_u64()?.try_into().ok()?;
    Some(ExtraUsageBudget::new(
        used_minor,
        limit_minor,
        currency,
        decimal_places,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_extra_usage_spend_and_cap() {
        let value = serde_json::json!({
            "extra_usage": {
                "is_enabled": true,
                "monthly_limit": 10000,
                "used_credits": 7426.0,
                "currency": "EUR",
                "decimal_places": 2
            },
            "spend": {
                "used": {
                    "amount_minor": 7426,
                    "currency": "EUR",
                    "exponent": 2
                },
                "limit": {
                    "amount_minor": 10000,
                    "currency": "EUR",
                    "exponent": 2
                }
            }
        });

        let budget = parse_extra_usage(&value).unwrap();
        assert_eq!(budget.used_minor, 7_426);
        assert_eq!(budget.limit_minor, Some(10_000));
        assert_eq!(budget.remaining_minor(), Some(2_574));
    }

    #[test]
    fn ignores_disabled_extra_usage() {
        let value = serde_json::json!({
            "extra_usage": {
                "is_enabled": false
            }
        });

        assert!(parse_extra_usage(&value).is_none());
    }

    #[test]
    fn parses_fable_usage_from_scoped_weekly_limit() {
        let value = serde_json::json!({
            "limits": [
                {
                    "kind": "weekly_scoped",
                    "percent": 44.0,
                    "resets_at": "2026-07-17T22:59:59+00:00",
                    "scope": {
                        "model": {
                            "id": null,
                            "display_name": "Fable"
                        }
                    }
                }
            ]
        });

        let window = parse_limit_window(&value, "weekly_scoped", "Fable 5", Some("fable")).unwrap();
        assert_eq!(window.label, "Fable 5");
        assert_eq!(window.used_percent, 44.0);
        assert_eq!(window.resets_at_unix, Some(1_784_329_199));
    }

    #[test]
    fn ignores_non_fable_scoped_weekly_limit() {
        let value = serde_json::json!({
            "limits": [
                {
                    "kind": "weekly_scoped",
                    "percent": 31.0,
                    "resets_at": "2026-07-17T22:59:59+00:00",
                    "scope": {"model": {"display_name": "Opus"}}
                }
            ]
        });

        assert!(parse_limit_window(&value, "weekly_scoped", "Fable 5", Some("fable")).is_none());
    }

    #[test]
    fn reset_credits_offer_the_soonest_grant_of_each_kind() {
        let weekly = serde_json::json!(["seven_day", "seven_day_overage_included"]);
        let fable = serde_json::json!(["seven_day_overage_included"]);
        let value = serde_json::json!({"cedar_ember": {
            "eligible": true,
            "next_grant_id": "weekly",
            "grants": [
                {"id": "weekly", "resets_left": 1, "ends_at": "2026-01-10T00:00:00Z", "usable_now": true, "clears": weekly},
                {"id": "fable_late", "resets_left": 1, "ends_at": "2026-03-09T00:00:00Z", "usable_now": true, "clears": fable, "gives_back_weekly": true},
                {"id": "fable_soon", "resets_left": 1, "ends_at": "2026-03-01T00:00:00Z", "usable_now": true, "clears": fable, "gives_back_weekly": true},
                {"id": "open", "resets_left": 1, "ends_at": null, "usable_now": true},
                {"id": "empty", "resets_left": 0, "usable_now": true, "clears": weekly},
                {"id": "paused", "resets_left": 5, "paused": true, "usable_now": true},
                {"id": "later", "resets_left": 5, "usable_now": false},
                {"id": "expired", "resets_left": 5, "ends_at": "2025-12-31T00:00:00Z", "usable_now": true},
                {"id": "bad_time", "resets_left": 5, "ends_at": "soon", "usable_now": true},
                {"id": "Bad Id", "resets_left": 5, "usable_now": true}
            ]
        }});
        let now = parse_rfc3339_unix("2026-01-01T00:00:00Z").unwrap();
        let credits = parse_reset_credits(&value, now).unwrap();
        assert_eq!(credits.available_count, 4);
        let choices = credits.choices(now);
        let summary: Vec<_> = choices
            .iter()
            .map(|c| (c.id.as_str(), c.title.as_str()))
            .collect();
        assert_eq!(
            summary,
            [
                ("weekly", "Weekly reset"),
                ("fable_soon", "Fable reset ×2"),
                ("open", "Claude reset"),
            ]
        );
        assert_eq!(choices[0].expires_at, Some(now + 9 * 86_400));
    }

    #[test]
    fn reset_credits_absent_ineligible_or_spent() {
        assert!(parse_reset_credits(&serde_json::json!({}), 0).is_none());
        assert!(parse_reset_credits(&serde_json::json!({"cedar_ember": null}), 0).is_none());
        assert!(
            parse_reset_credits(&serde_json::json!({"cedar_ember": {"eligible": false}}), 0)
                .is_none()
        );
        // Right after a reset the next grant can still name the spent one.
        let after_reset = serde_json::json!({"cedar_ember": {
            "eligible": true,
            "next_grant_id": "spent",
            "grants": [
                {"id": "spent", "resets_left": 0, "usable_now": false, "clears": ["seven_day"]},
                {"id": "fable", "resets_left": 2, "usable_now": true, "clears": ["seven_day_overage_included"]}
            ]
        }});
        let credits = parse_reset_credits(&after_reset, 0).unwrap();
        assert_eq!(credits.available_count, 2);
        assert_eq!(credits.choices(0)[0].id, "fable");
        let none_left = serde_json::json!({"cedar_ember": {
            "eligible": true,
            "next_grant_id": null,
            "grants": [{"id": "spent", "resets_left": 0, "usable_now": false}]
        }});
        let credits = parse_reset_credits(&none_left, 0).unwrap();
        assert_eq!(credits.available_count, 0);
        assert!(credits.choices(0).is_empty());
    }

    #[test]
    fn claim_outcomes_map_results_and_reject_failures() {
        let body = |result: &str| serde_json::json!({"result": result}).to_string();
        assert_eq!(
            claim_outcome(200, body("reset").as_bytes()),
            Ok(ResetOutcome::Applied)
        );
        assert_eq!(
            claim_outcome(200, body("already_used").as_bytes()),
            Ok(ResetOutcome::AlreadyApplied)
        );
        assert_eq!(
            claim_outcome(200, body("not_limited").as_bytes()),
            Ok(ResetOutcome::NothingToReset)
        );
        assert_eq!(
            claim_outcome(200, body("ineligible").as_bytes()),
            Ok(ResetOutcome::NoCredit)
        );
        for failure in [
            claim_outcome(200, body("cooldown").as_bytes()),
            claim_outcome(401, b""),
            claim_outcome(429, b""),
            claim_outcome(200, body("unavailable").as_bytes()),
            claim_outcome(200, body("future").as_bytes()),
            claim_outcome(200, b"not json"),
            claim_outcome(500, b""),
        ] {
            assert!(failure.is_err());
        }
    }

    #[test]
    fn retries_reuse_the_request_id_until_an_outcome_is_known() {
        let pending = PendingRequests::new(Vec::new());
        let mut sent = Vec::new();
        let mut attempt = |grant: &str, fresh: &str, result: Result<ResetOutcome, String>| {
            redeem_once(&pending, "org", grant, fresh, |id| {
                sent.push(id.to_string());
                result
            })
        };
        // Timeout, then a rejected retry, then a retry that learns the outcome.
        assert!(attempt("g1", "first", Err("timed out".into())).is_err());
        assert!(attempt("g2", "other", Err("timed out".into())).is_err());
        assert!(attempt("g1", "second", Err("rate limited".into())).is_err());
        assert_eq!(
            attempt("g1", "third", Ok(ResetOutcome::AlreadyApplied)),
            Ok(ResetOutcome::AlreadyApplied)
        );
        assert_eq!(
            attempt("g1", "fourth", Ok(ResetOutcome::Applied)),
            Ok(ResetOutcome::Applied)
        );
        assert_eq!(sent, ["first", "other", "first", "first", "fourth"]);
        assert_eq!(pending.lock().unwrap().len(), 1);
    }

    #[test]
    fn account_is_read_inside_custom_dir_or_beside_default_dir() {
        let base = std::env::temp_dir().join(format!("quota-tray-claude-{}", std::process::id()));
        let root = base.join(".claude");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            base.join(".claude.json"),
            r#"{"oauthAccount":{"organizationUuid":"org-1","emailAddress":"a@example.invalid"}}"#,
        )
        .unwrap();
        assert_eq!(read_account(&root).unwrap(), "org-1");
        fs::write(
            root.join(".claude.json"),
            r#"{"oauthAccount":{"organizationUuid":"org/../x"}}"#,
        )
        .unwrap();
        assert!(read_account(&root).is_err());
        let custom = base.join("claude-work");
        fs::create_dir_all(&custom).unwrap();
        assert!(read_account(&custom).is_err());
        fs::remove_dir_all(base).unwrap();
    }

    fn claude_json(saved_account: &str, signed_in: &str) -> Value {
        serde_json::json!({
            "oauthAccount": {"accountUuid": signed_in},
            "cachedUsageUtilization": {
                "fetchedAtMs": 1_700_000_000_123_i64,
                "accountUuid": saved_account,
                "utilization": {
                    "five_hour": {"utilization": 40.0, "resets_at": "2023-11-15T01:00:00+00:00"},
                    "seven_day": {"utilization": 31.0, "resets_at": "2023-11-16T11:59:59.697933+00:00"},
                    "limits": [{
                        "kind": "weekly_scoped",
                        "percent": 12.0,
                        "resets_at": "2023-11-16T11:59:59+00:00",
                        "scope": {"model": {"display_name": "Fable"}}
                    }],
                    "cedar_ember": {"eligible": true, "grants": [
                        {"id": "weekly", "resets_left": 1, "usable_now": true}
                    ]}
                }
            }
        })
    }

    #[test]
    fn saved_usage_is_labelled_with_its_fetch_time() {
        let now = 1_700_000_120;
        let snapshot = saved_usage(&claude_json("acct-1", "acct-1"), now).unwrap();
        assert!(snapshot.from_session_history);
        assert_eq!(snapshot.last_updated_unix, Some(1_700_000_000));
        assert_eq!(snapshot.session.as_ref().unwrap().used_percent, 40.0);
        assert_eq!(snapshot.weekly.as_ref().unwrap().used_percent, 31.0);
        assert_eq!(snapshot.model_windows[0].label, "Fable 5");
        assert!(snapshot.reset_credits.is_none());
        assert_eq!(snapshot.freshness_label(now), "Recorded 2m ago");
    }

    #[test]
    fn saved_usage_needs_the_signed_in_account_and_current_windows() {
        let now = 1_700_000_120;
        assert!(saved_usage(&claude_json("acct-2", "acct-1"), now).is_none());
        assert!(saved_usage(&claude_json("", ""), now).is_none());
        let mut signed_out = claude_json("acct-1", "acct-1");
        signed_out.as_object_mut().unwrap().remove("oauthAccount");
        assert!(saved_usage(&signed_out, now).is_none());
        assert!(
            saved_usage(
                &serde_json::json!({"oauthAccount": {"accountUuid": "acct-1"}}),
                now
            )
            .is_none()
        );

        // After the session resets only the weekly windows remain; after both, nothing.
        let after_session = parse_rfc3339_unix("2023-11-15T02:00:00Z").unwrap();
        let snapshot = saved_usage(&claude_json("acct-1", "acct-1"), after_session).unwrap();
        assert!(snapshot.session.is_none());
        assert!(snapshot.weekly.is_some());
        let after_week = parse_rfc3339_unix("2023-11-17T00:00:00Z").unwrap();
        assert!(saved_usage(&claude_json("acct-1", "acct-1"), after_week).is_none());
    }

    #[test]
    fn saved_usage_is_read_from_the_environment_account_file() {
        let base = std::env::temp_dir().join(format!("quota-tray-saved-{}", std::process::id()));
        let root = base.join(".claude");
        fs::create_dir_all(&root).unwrap();
        let now = 1_700_000_120;
        assert!(read_saved_usage(&root, now).is_none());
        fs::write(
            base.join(".claude.json"),
            r#"{"oauthAccount":{"accountUuid":"acct-1"}}"#,
        )
        .unwrap();
        assert!(read_saved_usage(&root, now).is_none());
        fs::write(
            base.join(".claude.json"),
            claude_json("acct-1", "acct-1").to_string(),
        )
        .unwrap();
        assert!(read_saved_usage(&root, now).is_some());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn rate_limit_errors_are_recognized() {
        let error = format!("Claude {RATE_LIMITED}");
        assert!(crate::providers::is_rate_limited(&error));
        assert!(crate::providers::is_rate_limited(&format!(
            "WSL: {error} Windows: Claude login expired."
        )));
        assert!(!crate::providers::is_rate_limited("Claude login expired."));
    }

    #[test]
    fn parses_session_and_weekly_from_limits_array() {
        let value = serde_json::json!({
            "limits": [
                {
                    "kind": "session",
                    "percent": 12.0,
                    "resets_at": "2026-07-17T22:59:59+00:00"
                },
                {
                    "kind": "weekly_all",
                    "percent": 27.0,
                    "resets_at": "2026-07-20T22:59:59+00:00"
                }
            ]
        });

        let session = parse_limit_window(&value, "session", "Session", None).unwrap();
        let weekly = parse_limit_window(&value, "weekly_all", "Weekly", None).unwrap();
        assert_eq!(session.used_percent, 12.0);
        assert_eq!(weekly.used_percent, 27.0);
    }
}
