use crate::model::{ExtraUsageBudget, Provider, ProviderSnapshot, UsageWindow};

use super::{
    CARD_GAP, CARD_HEADER_HEIGHT, CARD_PAD_BOTTOM, CARD_PAD_TOP, ERROR_ROW_HEIGHT,
    EXTRA_USAGE_ROW_HEIGHT, HISTORY_ROW_HEIGHT, MESSAGE_ROW_HEIGHT, MODEL_ROW_HEIGHT,
    RESET_ROW_HEIGHT, WINDOW_ROW_HEIGHT,
};

pub(super) enum CardRow<'a> {
    History,
    Window(&'a UsageWindow),
    Models(&'a [UsageWindow]),
    ExtraUsage(&'a ExtraUsageBudget),
    Resets,
    Message,
    Error(&'a str),
    RateLimited,
}

impl CardRow<'_> {
    fn height(&self) -> i32 {
        match self {
            Self::History => HISTORY_ROW_HEIGHT,
            Self::Window(_) => WINDOW_ROW_HEIGHT,
            Self::Models(_) => MODEL_ROW_HEIGHT,
            Self::ExtraUsage(_) => EXTRA_USAGE_ROW_HEIGHT,
            Self::Resets => RESET_ROW_HEIGHT,
            Self::Message => MESSAGE_ROW_HEIGHT,
            Self::Error(_) | Self::RateLimited => ERROR_ROW_HEIGHT,
        }
    }

    /// Unpainted space at the bottom of the row.
    pub fn blank_below(&self) -> i32 {
        match self {
            Self::Window(_) => 10,
            Self::Models(_) | Self::Resets => 4,
            Self::ExtraUsage(_) => 3,
            _ => 0,
        }
    }
}

pub(super) struct PositionedRow<'a> {
    pub top: i32,
    pub content: CardRow<'a>,
}

pub(super) struct CardLayout<'a> {
    pub rows: Vec<PositionedRow<'a>>,
    pub height: i32,
}

impl<'a> CardLayout<'a> {
    pub fn new(snapshot: &'a ProviderSnapshot) -> Self {
        let mut rows = Vec::new();
        // Codex shows Reset while availability is unknown; Claude only when it has
        // credits; Antigravity never. None shows it while refreshes are rate-limited.
        let has_resets = snapshot.retry_at_unix.is_none()
            && match snapshot.provider {
                Provider::Codex => snapshot
                    .reset_credits
                    .as_ref()
                    .is_none_or(|credits| credits.available_count != 0),
                Provider::Claude => snapshot
                    .reset_credits
                    .as_ref()
                    .is_some_and(|credits| credits.available_count != 0),
                Provider::Antigravity => false,
            };
        if has_resets {
            rows.push(CardRow::Resets);
        }
        if snapshot.shows_history_row() {
            rows.push(CardRow::History);
        }
        let usage_start = rows.len();
        for window in [snapshot.session.as_ref(), snapshot.weekly.as_ref()]
            .into_iter()
            .flatten()
        {
            rows.push(CardRow::Window(window));
        }
        if !snapshot.model_windows.is_empty() {
            rows.push(CardRow::Models(&snapshot.model_windows));
        }
        if let Some(budget) = snapshot.extra_usage.as_ref() {
            rows.push(CardRow::ExtraUsage(budget));
        }
        if snapshot.retry_at_unix.is_some() {
            rows.push(CardRow::RateLimited);
        } else if let Some(error) = snapshot.visible_error() {
            rows.push(CardRow::Error(error));
        } else if rows.len() == usage_start {
            rows.push(CardRow::Message);
        }
        let mut top = CARD_PAD_TOP + CARD_HEADER_HEIGHT;
        let rows = rows
            .into_iter()
            .map(|content| {
                let row_top = top;
                top += content.height();
                PositionedRow {
                    top: row_top,
                    content,
                }
            })
            .collect();
        Self {
            rows,
            height: top + CARD_PAD_BOTTOM + CARD_GAP,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Provider;

    #[test]
    fn card_rows_include_history_usage_and_errors_in_display_order() {
        let mut snapshot = ProviderSnapshot::empty(Provider::Codex);
        snapshot.from_session_history = true;
        snapshot.session = Some(UsageWindow::new("Session", 10.0, None));
        snapshot.weekly = Some(UsageWindow::new("Weekly", 20.0, None));
        snapshot
            .model_windows
            .push(UsageWindow::new("Model", 30.0, None));
        snapshot.extra_usage = Some(ExtraUsageBudget::new(100, Some(200), "USD", 2));
        snapshot.record_error("Refresh failed".into());
        let layout = CardLayout::new(&snapshot);
        assert!(matches!(layout.rows.as_slice(), [
            PositionedRow { content: CardRow::Resets, .. },
            PositionedRow { content: CardRow::History, .. },
            PositionedRow { content: CardRow::Window(session), .. },
            PositionedRow { content: CardRow::Window(weekly), .. },
            PositionedRow { content: CardRow::Models(_), .. },
            PositionedRow { content: CardRow::ExtraUsage(_), .. },
            PositionedRow { content: CardRow::Error("Refresh failed"), .. },
        ] if session.label == "Session" && weekly.label == "Weekly"));
        assert_eq!(
            layout.rows.iter().map(|row| row.top).collect::<Vec<_>>(),
            [42, 64, 84, 130, 176, 206, 236]
        );
        assert_eq!(layout.height, 274);
    }

    #[test]
    fn rate_limit_note_stays_after_the_error_hides() {
        let mut snapshot = ProviderSnapshot::empty(Provider::Claude);
        snapshot.record_error("Claude usage service is rate-limiting refreshes.".into());
        snapshot.retry_at_unix = Some(1_000);
        snapshot.error_visible = false;
        assert!(matches!(
            CardLayout::new(&snapshot).rows.as_slice(),
            [PositionedRow {
                content: CardRow::RateLimited,
                ..
            }]
        ));
        // Claude labels saved usage in the header, not on a row.
        snapshot.from_session_history = true;
        snapshot.weekly = Some(UsageWindow::new("Weekly", 20.0, None));
        assert!(matches!(
            CardLayout::new(&snapshot).rows.as_slice(),
            [
                PositionedRow {
                    content: CardRow::Window(_),
                    ..
                },
                PositionedRow {
                    content: CardRow::RateLimited,
                    ..
                },
            ]
        ));
    }

    #[test]
    fn zero_resets_do_not_add_a_dashboard_action() {
        let mut snapshot = ProviderSnapshot::empty(Provider::Codex);
        snapshot.reset_credits = Some(crate::model::ResetCredits {
            available_count: 0,
            credits: Some(vec![]),
        });
        assert!(
            !CardLayout::new(&snapshot)
                .rows
                .iter()
                .any(|row| matches!(row.content, CardRow::Resets))
        );
    }

    #[test]
    fn claude_shows_reset_only_with_banked_credits() {
        let has_reset = |snapshot: &ProviderSnapshot| {
            CardLayout::new(snapshot)
                .rows
                .iter()
                .any(|row| matches!(row.content, CardRow::Resets))
        };
        let mut snapshot = ProviderSnapshot::empty(Provider::Claude);
        assert!(!has_reset(&snapshot));
        snapshot.reset_credits = Some(crate::model::ResetCredits {
            available_count: 2,
            credits: Some(vec![]),
        });
        assert!(has_reset(&snapshot));
        snapshot.retry_at_unix = Some(1_000);
        assert!(!has_reset(&snapshot));
    }

    #[test]
    fn empty_card_keeps_a_message_row_even_with_history() {
        let mut snapshot = ProviderSnapshot::empty(Provider::Codex);
        for history in [false, true] {
            snapshot.from_session_history = history;
            let layout = CardLayout::new(&snapshot);
            assert!(matches!(
                layout.rows.last().unwrap().content,
                CardRow::Message
            ));
        }
        snapshot.record_error("Offline".into());
        assert!(matches!(
            CardLayout::new(&snapshot).rows.last().unwrap().content,
            CardRow::Error("Offline")
        ));
        snapshot.error_visible = false;
        assert!(matches!(
            CardLayout::new(&snapshot).rows.last().unwrap().content,
            CardRow::Message
        ));
    }
}
