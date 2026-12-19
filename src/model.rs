use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Provider {
    Claude,
    Codex,
    Antigravity,
}

impl Provider {
    pub const ALL: [Self; 3] = [Self::Claude, Self::Codex, Self::Antigravity];
    pub const COUNT: usize = Self::ALL.len();

    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
        }
    }

    /// Antigravity has no public status page, so its status is not shown.
    pub fn has_status_page(self) -> bool {
        self != Self::Antigravity
    }

    pub const fn index(self) -> usize {
        match self {
            Self::Claude => 0,
            Self::Codex => 1,
            Self::Antigravity => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServiceStatusLevel {
    Operational,
    Degraded,
    PartialOutage,
    MajorOutage,
    Maintenance,
    Unavailable,
}

impl ServiceStatusLevel {
    pub fn label(self) -> &'static str {
        match self {
            Self::Operational => "Operational",
            Self::Degraded => "Degraded",
            Self::PartialOutage => "Partial outage",
            Self::MajorOutage => "Major outage",
            Self::Maintenance => "Maintenance",
            Self::Unavailable => "Status unavailable",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServiceStatus {
    pub level: ServiceStatusLevel,
    pub error: Option<String>,
}

impl ServiceStatus {
    pub fn new(level: ServiceStatusLevel) -> Self {
        Self { level, error: None }
    }

    pub fn from_error(error: String) -> Self {
        Self {
            level: ServiceStatusLevel::Unavailable,
            error: Some(error),
        }
    }

    pub fn label(&self) -> &'static str {
        self.level.label()
    }
}

#[derive(Clone, Debug)]
pub struct UsageWindow {
    pub label: String,
    pub used_percent: f64,
    pub resets_at_unix: Option<i64>,
    pub duration_secs: Option<i64>,
}

impl UsageWindow {
    pub fn new(label: impl Into<String>, used_percent: f64, resets_at_unix: Option<i64>) -> Self {
        Self {
            label: label.into(),
            used_percent: used_percent.clamp(0.0, 100.0),
            resets_at_unix,
            duration_secs: None,
        }
    }

    pub fn with_duration_secs(mut self, duration_secs: Option<i64>) -> Self {
        self.duration_secs = duration_secs.filter(|secs| *secs > 0);
        self
    }

    pub fn is_applicable(&self, now_unix: i64) -> bool {
        self.resets_at_unix.is_none_or(|reset| reset > now_unix)
    }

    /// How much of the window has passed, when both its reset time and
    /// length are known.
    pub fn elapsed_percent(&self, now_unix: i64) -> Option<f64> {
        let reset = self.resets_at_unix?;
        let duration = self.duration_secs.filter(|secs| *secs > 0)?;
        let elapsed = now_unix - (reset - duration);
        Some((elapsed as f64 / duration as f64 * 100.0).clamp(0.0, 100.0))
    }
}

#[derive(Clone, Debug)]
pub struct ExtraUsageBudget {
    pub used_minor: i64,
    pub limit_minor: Option<i64>,
    pub currency: String,
    pub decimal_places: u32,
}

impl ExtraUsageBudget {
    pub fn new(
        used_minor: i64,
        limit_minor: Option<i64>,
        currency: impl Into<String>,
        decimal_places: u32,
    ) -> Self {
        Self {
            used_minor: used_minor.max(0),
            limit_minor: limit_minor.map(|limit| limit.max(0)),
            currency: currency.into(),
            decimal_places: decimal_places.min(9),
        }
    }

    pub fn remaining_minor(&self) -> Option<i64> {
        self.limit_minor
            .map(|limit| limit.saturating_sub(self.used_minor).max(0))
    }

    pub fn format_amount(&self, amount_minor: i64) -> String {
        format_money(amount_minor, self.currency.as_str(), self.decimal_places)
    }
}

#[derive(Clone, Debug)]
pub struct ResetCredit {
    pub id: String,
    pub title: String,
    pub expires_at: Option<i64>,
    pub expiry_known: bool,
}

#[derive(Clone, Debug)]
pub struct ResetCredits {
    pub available_count: u64,
    /// None means the service supplied only a count. Rows may be capped.
    pub credits: Option<Vec<ResetCredit>>,
}

impl ResetCredits {
    pub fn choices(&self, now: i64) -> Vec<ResetCredit> {
        let mut credits: Vec<_> = self
            .credits
            .iter()
            .flatten()
            .filter(|credit| credit.expires_at.is_none_or(|expiry| expiry > now))
            .cloned()
            .collect();
        credits.sort_by_key(|credit| credit.expires_at.unwrap_or(i64::MAX));
        credits
    }
}

#[derive(Debug, PartialEq)]
pub enum ResetOutcome {
    Applied,
    AlreadyApplied,
    NothingToReset,
    NoCredit,
}

/// Which usage window a provider's tray circle shows.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TrayWindow {
    #[default]
    Session,
    Weekly,
    /// Whichever of the two is more used.
    Auto,
}

impl TrayWindow {
    pub fn key(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Weekly => "weekly",
            Self::Auto => "auto",
        }
    }

    /// The text of its card option.
    pub fn label(self) -> &'static str {
        match self {
            Self::Session => "5h",
            Self::Weekly => "7d",
            Self::Auto => "Auto",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Session => Self::Weekly,
            Self::Weekly => Self::Auto,
            Self::Auto => Self::Session,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ProviderSnapshot {
    pub provider: Provider,
    pub session: Option<UsageWindow>,
    pub weekly: Option<UsageWindow>,
    pub model_windows: Vec<UsageWindow>,
    pub extra_usage: Option<ExtraUsageBudget>,
    pub reset_credits: Option<ResetCredits>,
    pub last_updated_unix: Option<i64>,
    /// Usage saved by the provider's own CLI instead of read live.
    pub from_session_history: bool,
    /// When the next scheduled refresh runs, set while the usage service is
    /// rate-limiting refreshes.
    pub retry_at_unix: Option<i64>,
    /// The last refresh failure, kept until a refresh succeeds.
    pub error: Option<String>,
    /// Whether the card still shows `error`; it hides shortly after the failure.
    pub error_visible: bool,
}

impl ProviderSnapshot {
    pub fn empty(provider: Provider) -> Self {
        Self {
            provider,
            session: None,
            weekly: None,
            model_windows: Vec::new(),
            extra_usage: None,
            reset_credits: None,
            last_updated_unix: None,
            from_session_history: false,
            retry_at_unix: None,
            error: None,
            error_visible: false,
        }
    }

    /// `choice` as it applies now: the session is no option while the provider
    /// reports only a weekly limit, as some plans have no session limit.
    pub fn available_choice(&self, choice: TrayWindow) -> TrayWindow {
        if choice == TrayWindow::Session && self.session.is_none() && self.weekly.is_some() {
            TrayWindow::Weekly
        } else {
            choice
        }
    }

    /// The window the tray circle shows. The other one stands in while the
    /// chosen one is missing or expired.
    pub fn displayed_window(&self, choice: TrayWindow, now_unix: i64) -> Option<&UsageWindow> {
        let applicable = |window: &&UsageWindow| window.is_applicable(now_unix);
        let session = self.session.as_ref().filter(applicable);
        let weekly = self.weekly.as_ref().filter(applicable);
        match (choice, session, weekly) {
            (TrayWindow::Weekly, _, Some(weekly)) => Some(weekly),
            (TrayWindow::Auto, Some(session), Some(weekly))
                if weekly.used_percent > session.used_percent =>
            {
                Some(weekly)
            }
            _ => session.or(weekly),
        }
    }

    pub fn record_error(&mut self, message: String) {
        self.error = Some(message);
        self.error_visible = true;
    }

    pub fn visible_error(&self) -> Option<&str> {
        self.error.as_deref().filter(|_| self.error_visible)
    }

    /// Whether saved usage is labelled on its own row instead of in the header.
    pub fn shows_history_row(&self) -> bool {
        self.from_session_history && self.provider == Provider::Codex
    }

    pub fn freshness_label(&self, now_unix: i64) -> String {
        match (self.from_session_history, self.last_updated_unix) {
            (true, Some(updated)) if self.provider == Provider::Claude => {
                format!("Recorded {}", age_label(updated, now_unix))
            }
            (true, Some(updated)) => {
                format!(
                    "Saved session usage · recorded {}",
                    age_label(updated, now_unix)
                )
            }
            (true, None) => "Saved session usage · recording time unknown".to_string(),
            (false, Some(updated)) => format!("Updated {}", age_label(updated, now_unix)),
            (false, None) => "Not updated yet".to_string(),
        }
    }

    /// The card's note while refreshes are rate-limited.
    pub fn retry_label(&self, now_unix: i64) -> Option<String> {
        let remaining = self.retry_at_unix?.saturating_sub(now_unix);
        let retry = if remaining > 0 {
            format!("retrying in {}m", (remaining + 59) / 60)
        } else {
            "retrying now".to_string()
        };
        Some(format!(
            "Rate-limited by {} · {retry}",
            self.provider.name()
        ))
    }
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub fn parse_rfc3339_unix(value: &str) -> Option<i64> {
    if value.len() < 19 {
        return None;
    }
    let year = value.get(0..4)?.parse::<i64>().ok()?;
    let month = value.get(5..7)?.parse::<i64>().ok()?;
    let day = value.get(8..10)?.parse::<i64>().ok()?;
    let hour = value.get(11..13)?.parse::<i64>().ok()?;
    let minute = value.get(14..16)?.parse::<i64>().ok()?;
    let second = value.get(17..19)?.parse::<i64>().ok()?;
    let mut timestamp =
        days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second;

    if let Some(position) = value.get(19..)?.find(['+', '-']) {
        let offset_start = 19 + position;
        let sign = if value.as_bytes().get(offset_start) == Some(&b'+') {
            1
        } else {
            -1
        };
        let offset_hour = value
            .get(offset_start + 1..offset_start + 3)?
            .parse::<i64>()
            .ok()?;
        let offset_minute = value
            .get(offset_start + 4..offset_start + 6)?
            .parse::<i64>()
            .ok()?;
        timestamp -= sign * (offset_hour * 3_600 + offset_minute * 60);
    }
    Some(timestamp)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let adjusted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * adjusted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

pub fn format_countdown(reset_unix: Option<i64>, now_unix: i64) -> String {
    let Some(reset) = reset_unix else {
        return "reset unknown".to_string();
    };
    let remaining = reset.saturating_sub(now_unix);
    if remaining <= 0 {
        return "reset due".to_string();
    }
    let days = remaining / 86_400;
    let hours = (remaining % 86_400) / 3_600;
    let minutes = (remaining % 3_600) / 60;
    if days > 0 {
        format!("resets in {days}d {hours}h")
    } else if hours > 0 {
        format!("resets in {hours}h {minutes}m")
    } else {
        format!("resets in {}m", minutes.max(1))
    }
}

fn age_label(updated_unix: i64, now_unix: i64) -> String {
    let seconds = now_unix.saturating_sub(updated_unix);
    if seconds < 60 {
        "just now".to_string()
    } else if seconds < 3_600 {
        format!("{}m ago", seconds / 60)
    } else {
        format!("{}h ago", seconds / 3_600)
    }
}

fn format_money(amount_minor: i64, currency: &str, decimal_places: u32) -> String {
    let divisor = 10_i64.pow(decimal_places);
    let amount = amount_minor.max(0);
    let major = amount / divisor;
    let fraction = amount % divisor;
    let number = if decimal_places == 0 {
        major.to_string()
    } else {
        format!(
            "{major}.{fraction:0width$}",
            width = decimal_places as usize
        )
    };
    match currency {
        "EUR" => format!("€{number}"),
        "GBP" => format!("£{number}"),
        "JPY" => format!("¥{number}"),
        "USD" => format!("${number}"),
        _ => format!("{number} {currency}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn countdown_handles_before_at_and_after_reset() {
        assert_eq!(format_countdown(Some(1_000), 999), "resets in 1m");
        assert_eq!(format_countdown(Some(1_000), 1_000), "reset due");
        assert_eq!(format_countdown(Some(1_000), 1_001), "reset due");
        assert_eq!(format_countdown(None, 1_001), "reset unknown");
    }

    #[test]
    fn the_tray_shows_the_chosen_window_and_auto_the_more_used_one() {
        let mut snapshot = ProviderSnapshot::empty(Provider::Claude);
        snapshot.session = Some(UsageWindow::new("Session", 12.0, Some(2_000)));
        snapshot.weekly = Some(UsageWindow::new("Weekly", 92.0, Some(9_000)));

        let label = |snapshot: &ProviderSnapshot, choice| {
            let window = snapshot.displayed_window(choice, 1_000);
            window.unwrap().label.clone()
        };
        assert_eq!(label(&snapshot, TrayWindow::Session), "Session");
        assert_eq!(label(&snapshot, TrayWindow::Weekly), "Weekly");
        assert_eq!(label(&snapshot, TrayWindow::Auto), "Weekly");
        snapshot.session = Some(UsageWindow::new("Session", 95.0, Some(2_000)));
        assert_eq!(label(&snapshot, TrayWindow::Weekly), "Weekly");
        assert_eq!(label(&snapshot, TrayWindow::Auto), "Session");
    }

    #[test]
    fn the_other_window_is_used_when_the_chosen_one_is_expired_or_missing() {
        let mut snapshot = ProviderSnapshot::empty(Provider::Codex);
        snapshot.session = Some(UsageWindow::new("Session", 80.0, Some(999)));
        snapshot.weekly = Some(UsageWindow::new("Weekly", 41.0, Some(9_000)));

        let choices = [TrayWindow::Session, TrayWindow::Weekly, TrayWindow::Auto];
        for choice in choices {
            let window = snapshot.displayed_window(choice, 1_000);
            assert_eq!(window.unwrap().used_percent, 41.0);
        }
        snapshot.weekly = None;
        for choice in choices {
            let window = snapshot.displayed_window(choice, 998);
            assert_eq!(window.unwrap().used_percent, 80.0);
        }
    }

    #[test]
    fn the_session_choice_comes_and_goes_with_the_session_limit() {
        let mut snapshot = ProviderSnapshot::empty(Provider::Claude);
        let cycle = |snapshot: &ProviderSnapshot| {
            let mut choice = snapshot.available_choice(TrayWindow::Session);
            [(); 3].map(|_| {
                let shown = choice;
                choice = snapshot.available_choice(choice.next());
                shown
            })
        };
        let all = [TrayWindow::Session, TrayWindow::Weekly, TrayWindow::Auto];
        // Nothing read yet.
        assert_eq!(cycle(&snapshot), all);
        snapshot.weekly = Some(UsageWindow::new("Weekly", 74.0, None));
        assert_eq!(
            cycle(&snapshot),
            [TrayWindow::Weekly, TrayWindow::Auto, TrayWindow::Weekly]
        );
        snapshot.session = Some(UsageWindow::new("Session", 10.0, None));
        assert_eq!(cycle(&snapshot), all);
    }

    #[test]
    fn elapsed_percent_needs_both_reset_and_duration() {
        let window =
            UsageWindow::new("Session", 10.0, Some(4_000)).with_duration_secs(Some(10_000));
        assert_eq!(window.elapsed_percent(1_000), Some(70.0));
        assert_eq!(window.elapsed_percent(-9_000), Some(0.0));
        assert_eq!(window.elapsed_percent(9_000), Some(100.0));
        assert_eq!(
            UsageWindow::new("Session", 10.0, Some(4_000)).elapsed_percent(1_000),
            None
        );
        assert_eq!(
            UsageWindow::new("Session", 10.0, None)
                .with_duration_secs(Some(10))
                .elapsed_percent(1_000),
            None
        );
        assert_eq!(
            UsageWindow::new("Session", 10.0, Some(4_000))
                .with_duration_secs(Some(0))
                .duration_secs,
            None
        );
    }

    #[test]
    fn extra_usage_calculates_and_formats_remaining_budget() {
        let budget = ExtraUsageBudget::new(7_426, Some(10_000), "EUR", 2);

        assert_eq!(budget.remaining_minor(), Some(2_574));
        assert_eq!(budget.format_amount(2_574), "€25.74");
    }

    #[test]
    fn extra_usage_never_reports_a_negative_remaining_budget() {
        let budget = ExtraUsageBudget::new(12_000, Some(10_000), "USD", 2);

        assert_eq!(budget.remaining_minor(), Some(0));
    }

    #[test]
    fn saved_usage_and_retry_labels() {
        let mut snapshot = ProviderSnapshot::empty(Provider::Claude);
        assert_eq!(snapshot.retry_label(1_000), None);
        snapshot.from_session_history = true;
        snapshot.last_updated_unix = Some(1_000);
        assert_eq!(snapshot.freshness_label(1_120), "Recorded 2m ago");
        snapshot.retry_at_unix = Some(1_300);
        assert_eq!(
            snapshot.retry_label(1_001).as_deref(),
            Some("Rate-limited by Claude · retrying in 5m")
        );
        assert_eq!(
            snapshot.retry_label(1_300).as_deref(),
            Some("Rate-limited by Claude · retrying now")
        );
    }

    #[test]
    fn parses_utc_and_offset_timestamps() {
        assert_eq!(parse_rfc3339_unix("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339_unix("1970-01-01T01:00:00+01:00"), Some(0));
    }
}
