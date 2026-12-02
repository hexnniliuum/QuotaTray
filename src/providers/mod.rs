pub mod antigravity;
pub mod claude;
pub mod codex;

use crate::model::{Provider, ProviderSnapshot};
use crate::settings::ProviderSettings;

/// The end of a refresh error whose usage service answered HTTP 429.
pub const RATE_LIMITED: &str = "usage service is rate-limiting refreshes.";

pub fn is_rate_limited(error: &str) -> bool {
    error.contains(RATE_LIMITED)
}

pub fn refresh(provider: Provider, config: &ProviderSettings) -> Result<ProviderSnapshot, String> {
    match provider {
        Provider::Claude => claude::refresh(config),
        Provider::Codex => codex::refresh(config),
        Provider::Antigravity => antigravity::refresh(config),
    }
}
