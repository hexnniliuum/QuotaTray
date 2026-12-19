use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::model::{
    Provider, ProviderSnapshot, ServiceStatus, ServiceStatusLevel, TrayWindow, now_unix,
};
use crate::palette::TrayTheme;
use crate::settings::{Appearance, ProviderSettings, Settings};
use crate::{diagnostics, providers, service_status, visibility};

pub const WM_USAGE_UPDATED: u32 = 0x8001;
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// agy signs in to Google on every read, so Antigravity refreshes less often
/// than the other providers, and a failure waits for a manual refresh.
const ANTIGRAVITY_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// The shortest gap before opening the dashboard refreshes Antigravity again.
const ANTIGRAVITY_OPEN_GAP: Duration = Duration::from_secs(10 * 60);
/// The read was discarded for a newer source, which is already queued.
const SOURCE_CHANGED: &str = "Source settings changed. Refreshing the selected source.";
/// How long a failed usage refresh stays on its card unless a success replaces it first.
const ERROR_DISPLAY: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug)]
pub enum RefreshCommand {
    RefreshAll,
    RefreshUsage,
    /// Status and usage of one provider that was just shown.
    RefreshShown(Provider),
    Quit,
}

pub struct SharedState {
    snapshots: Mutex<[ProviderSnapshot; Provider::COUNT]>,
    service_statuses: Mutex<[ServiceStatus; Provider::COUNT]>,
    appearance: Mutex<Appearance>,
    refresh_tx: mpsc::Sender<RefreshCommand>,
    tray_hwnd: AtomicIsize,
    dashboard_hwnd: AtomicIsize,
    pub refreshing: AtomicBool,
    visible_providers: AtomicU8,
    /// Providers read on a schedule, one bit each; config.json persists it.
    auto_refresh: AtomicU8,
    /// The usage window each tray circle shows; config.json persists it.
    tray_windows: Mutex<[TrayWindow; Provider::COUNT]>,
    pub icon_handles: Mutex<[Option<isize>; Provider::COUNT]>,
    /// The latest refresh as `count << 8 | scope`, written in one store so the
    /// UI never pairs a count with another refresh's scope. The count tells a
    /// new refresh from the one already animated; the scope bits name the
    /// providers whose cards animate.
    refresh_pulse: AtomicU64,
    /// Counts usage failures per provider so a timer hides only its own error.
    error_serials: [AtomicU64; Provider::COUNT],
}

impl SharedState {
    pub fn new() -> (Arc<Self>, mpsc::Receiver<RefreshCommand>) {
        let (refresh_tx, refresh_rx) = mpsc::channel();
        let settings = Settings::load().unwrap_or_default();
        let state = Arc::new(Self {
            snapshots: Mutex::new(Provider::ALL.map(ProviderSnapshot::empty)),
            service_statuses: Mutex::new(std::array::from_fn(|_| {
                ServiceStatus::new(ServiceStatusLevel::Unavailable)
            })),
            appearance: Mutex::new(settings.appearance.unwrap_or_default()),
            refresh_tx,
            tray_hwnd: AtomicIsize::new(0),
            dashboard_hwnd: AtomicIsize::new(0),
            refreshing: AtomicBool::new(false),
            visible_providers: AtomicU8::new(visibility::load()),
            auto_refresh: AtomicU8::new(
                Provider::ALL
                    .iter()
                    .filter(|provider| settings.auto_refresh[provider.index()])
                    .fold(0, |mask, provider| mask | 1 << provider.index()),
            ),
            tray_windows: Mutex::new(settings.tray_windows),
            icon_handles: Mutex::new([None; Provider::COUNT]),
            refresh_pulse: AtomicU64::new(0),
            error_serials: std::array::from_fn(|_| AtomicU64::new(0)),
        });
        (state, refresh_rx)
    }

    pub fn tray_window(&self) -> Option<HWND> {
        window(&self.tray_hwnd)
    }

    pub fn set_tray_window(&self, hwnd: HWND) {
        self.tray_hwnd.store(hwnd.0 as isize, Ordering::Relaxed);
    }

    pub fn dashboard_window(&self) -> Option<HWND> {
        window(&self.dashboard_hwnd)
    }

    pub fn set_dashboard_window(&self, hwnd: HWND) {
        self.dashboard_hwnd
            .store(hwnd.0 as isize, Ordering::Relaxed);
    }

    pub fn snapshot(&self, provider: Provider) -> ProviderSnapshot {
        self.snapshots.lock().unwrap()[provider.index()].clone()
    }

    pub fn service_status(&self, provider: Provider) -> ServiceStatus {
        self.service_statuses.lock().unwrap()[provider.index()].clone()
    }

    pub fn tray_theme(&self) -> TrayTheme {
        self.appearance.lock().unwrap().tray_theme
    }

    pub fn set_tray_theme(&self, theme: TrayTheme) -> Result<(), String> {
        let mut current = self.appearance.lock().unwrap();
        let mut settings = Settings::load()?;
        settings
            .appearance
            .as_mut()
            .map_err(|error| error.clone())?
            .tray_theme = theme;
        settings.save()?;
        *current = settings.appearance?;
        self.notify_ui();
        Ok(())
    }

    pub fn request_refresh(&self) {
        let _ = self.refresh_tx.send(RefreshCommand::RefreshAll);
    }

    pub fn request_usage_refresh(&self) {
        let _ = self.refresh_tx.send(RefreshCommand::RefreshUsage);
    }

    /// The latest refresh's count and the provider bits its pulse animates.
    pub fn refresh_pulse(&self) -> (u64, u8) {
        let pulse = self.refresh_pulse.load(Ordering::Relaxed);
        (pulse >> 8, pulse as u8)
    }

    /// Called when the dashboard opens; the worker skips it unless Antigravity is due.
    pub fn request_antigravity_on_open(&self) {
        if self.is_provider_visible(Provider::Antigravity)
            && self.is_auto_refresh(Provider::Antigravity)
        {
            let _ = self
                .refresh_tx
                .send(RefreshCommand::RefreshShown(Provider::Antigravity));
        }
    }

    pub fn request_quit(&self) {
        let _ = self.refresh_tx.send(RefreshCommand::Quit);
    }

    pub fn is_provider_visible(&self, provider: Provider) -> bool {
        self.visible_providers.load(Ordering::Relaxed) & (1 << provider.index()) != 0
    }

    pub fn toggle_provider(&self, provider: Provider) -> bool {
        let bit = 1 << provider.index();
        let current = self.visible_providers.load(Ordering::Relaxed);
        let next = current ^ bit;
        if next == 0 {
            return false;
        }
        self.visible_providers.store(next, Ordering::Relaxed);
        if let Err(error) = visibility::save(next) {
            diagnostics::event("WARN", &error);
        }
        // Hidden providers are not refreshed, so a shown one may be stale.
        if next & bit != 0 {
            let _ = self.refresh_tx.send(RefreshCommand::RefreshShown(provider));
        }
        true
    }

    pub fn is_auto_refresh(&self, provider: Provider) -> bool {
        self.auto_refresh.load(Ordering::Relaxed) & (1 << provider.index()) != 0
    }

    /// Flips whether `provider` is read on a schedule and saves it. Turning it
    /// on refreshes the card as if it were just shown.
    pub fn toggle_auto_refresh(&self, provider: Provider) -> Result<(), String> {
        let on = !self.is_auto_refresh(provider);
        let mut settings = Settings::load()?;
        settings.auto_refresh[provider.index()] = on;
        settings.save()?;
        self.auto_refresh
            .fetch_xor(1 << provider.index(), Ordering::Relaxed);
        diagnostics::event(
            "INFO",
            &format!(
                "{} auto refresh {}",
                provider.name(),
                if on { "on" } else { "off" }
            ),
        );
        if on {
            let _ = self.refresh_tx.send(RefreshCommand::RefreshShown(provider));
        }
        Ok(())
    }

    pub fn tray_window_choice(&self, provider: Provider) -> TrayWindow {
        self.tray_windows.lock().unwrap()[provider.index()]
    }

    /// Moves `provider`'s tray circle to the next available window and saves it.
    pub fn cycle_tray_window(&self, provider: Provider) -> Result<(), String> {
        let snapshot = self.snapshot(provider);
        let current = snapshot.available_choice(self.tray_window_choice(provider));
        let next = snapshot.available_choice(current.next());
        let mut settings = Settings::load()?;
        settings.tray_windows[provider.index()] = next;
        settings.save()?;
        self.tray_windows.lock().unwrap()[provider.index()] = next;
        diagnostics::event(
            "INFO",
            &format!("{} tray circle set to {}", provider.name(), next.key()),
        );
        self.notify_ui();
        Ok(())
    }

    /// `scheduled` is the next full refresh when one is already planned;
    /// otherwise it follows this one by the refresh interval. Returns whether
    /// the refresh failed, not counting a read discarded for a source change.
    fn refresh_usage(
        self: &Arc<Self>,
        provider: Provider,
        previous_config: &mut Option<ProviderSettings>,
        scheduled: Option<Instant>,
    ) -> bool {
        diagnostics::event("INFO", &format!("refreshing {} usage", provider.name()));
        let result = self.read_usage(provider, previous_config);
        let mut snapshots = self.snapshots.lock().unwrap();
        let target = &mut snapshots[provider.index()];
        let had_error = target.error.take();
        let was_saved = target.from_session_history;
        let until_next = scheduled.map_or(REFRESH_INTERVAL, |at| {
            at.saturating_duration_since(Instant::now())
        });
        apply_usage(target, result, now_unix() + until_next.as_secs() as i64);
        match &target.error {
            Some(error) if had_error.as_ref() != Some(error) => diagnostics::event(
                "WARN",
                &format!("{} usage refresh failed: {error}", provider.name()),
            ),
            None if had_error.is_some() => {
                diagnostics::event("INFO", &format!("{} usage recovered", provider.name()))
            }
            _ => {}
        }
        if target.from_session_history && !was_saved {
            diagnostics::event("INFO", &format!("showing saved {} usage", provider.name()));
        }
        // Antigravity keeps its error, since it waits for a manual refresh.
        if target.error.is_some() && provider != Provider::Antigravity {
            self.hide_error_later(provider);
        }
        let failed = target
            .error
            .as_deref()
            .is_some_and(|error| error != SOURCE_CHANGED);
        drop(snapshots);
        self.notify_ui();
        failed
    }

    fn hide_error_later(self: &Arc<Self>, provider: Provider) {
        let serial = self.error_serials[provider.index()].fetch_add(1, Ordering::Relaxed) + 1;
        let state = Arc::clone(self);
        thread::spawn(move || {
            thread::sleep(ERROR_DISPLAY);
            let mut snapshots = state.snapshots.lock().unwrap();
            if state.error_serials[provider.index()].load(Ordering::Relaxed) == serial {
                snapshots[provider.index()].error_visible = false;
                drop(snapshots);
                state.notify_ui();
            }
        });
    }

    fn read_usage(
        &self,
        provider: Provider,
        previous_config: &mut Option<ProviderSettings>,
    ) -> Result<ProviderSnapshot, String> {
        let config = match Settings::load() {
            Ok(settings) => settings.providers[provider.index()].clone(),
            Err(error) => {
                self.clear_snapshot(provider);
                return Err(error);
            }
        };
        if previous_config.as_ref() != Some(&config) {
            self.clear_snapshot(provider);
        }
        *previous_config = Some(config.clone());
        let result = providers::refresh(provider, &config);
        let unchanged =
            Settings::load().is_ok_and(|settings| settings.providers[provider.index()] == config);
        if unchanged {
            return result;
        }
        self.clear_snapshot(provider);
        self.request_usage_refresh();
        Err(SOURCE_CHANGED.into())
    }

    /// Points every rate-limit countdown at the next full refresh, which
    /// retries every visible provider.
    fn reschedule_retries(&self, next_refresh_unix: i64) {
        for snapshot in self.snapshots.lock().unwrap().iter_mut() {
            if snapshot.retry_at_unix.is_some() {
                snapshot.retry_at_unix = Some(next_refresh_unix);
            }
        }
    }

    fn clear_snapshot(&self, provider: Provider) {
        self.snapshots.lock().unwrap()[provider.index()] = ProviderSnapshot::empty(provider);
        self.notify_ui();
    }

    fn refresh_service_status(&self, provider: Provider) {
        let result = service_status::refresh(provider);
        let mut statuses = self.service_statuses.lock().unwrap();
        let target = &mut statuses[provider.index()];
        match result {
            Ok(status) => {
                if *target != status {
                    diagnostics::event(
                        "INFO",
                        &format!("{} service status: {}", provider.name(), status.label()),
                    );
                }
                *target = status;
            }
            Err(error) => {
                if target.error.as_deref() != Some(error.as_str()) {
                    diagnostics::event(
                        "WARN",
                        &format!("{} status refresh failed: {error}", provider.name()),
                    );
                }
                *target = ServiceStatus::from_error(error);
            }
        }
        drop(statuses);
        self.notify_ui();
    }

    pub fn notify_ui(&self) {
        if let Some(hwnd) = self.tray_window() {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_USAGE_UPDATED, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// Puts one refresh result on a card. Saved usage, which carries the live
/// failure in `error`, replaces only data that is no newer. A failure keeps
/// the card's usage, and a rate limit notes `next_refresh_unix`.
fn apply_usage(
    target: &mut ProviderSnapshot,
    result: Result<ProviderSnapshot, String>,
    next_refresh_unix: i64,
) {
    let (snapshot, error) = match result {
        Ok(mut snapshot) => {
            let error = snapshot.error.take();
            (Some(snapshot), error)
        }
        Err(error) => (None, Some(error)),
    };
    if let Some(snapshot) = snapshot
        && (error.is_none() || snapshot.last_updated_unix >= target.last_updated_unix)
    {
        *target = snapshot;
    }
    if let Some(error) = error {
        target.retry_at_unix = providers::is_rate_limited(&error).then_some(next_refresh_unix);
        target.record_error(error);
    }
}

/// Whether Antigravity may refresh given when its last read started and
/// whether it failed: never after a failure, otherwise once `min_gap` passed.
fn antigravity_due(last_read: Option<(Instant, bool)>, min_gap: Duration) -> bool {
    match last_read {
        None => true,
        Some((_, true)) => false,
        Some((started, false)) => started.elapsed() >= min_gap,
    }
}

fn window(handle: &AtomicIsize) -> Option<HWND> {
    let value = handle.load(Ordering::Relaxed);
    (value != 0).then_some(HWND(value as *mut _))
}

pub fn start_refresh_worker(state: Arc<SharedState>, receiver: mpsc::Receiver<RefreshCommand>) {
    thread::Builder::new()
        .name("usage-refresh".to_string())
        .spawn(move || {
            let mut previous_config: [Option<ProviderSettings>; Provider::COUNT] =
                std::array::from_fn(|_| None);
            let mut appearance_error = None;
            let mut command = RefreshCommand::RefreshAll;
            // How long since the last Antigravity read this refresh requires;
            // None for the refresh button, which also retries after a failure.
            let mut antigravity_gap = Some(ANTIGRAVITY_INTERVAL);
            let mut antigravity_read: Option<(Instant, bool)> = None;
            // The refresh button, a tray right-click and a source change also
            // read providers whose auto refresh is off.
            let mut manual = false;
            let mut refresh_count: u64 = 0;
            let mut next_scheduled = Instant::now();
            loop {
                let (refresh_status, only) = match command {
                    RefreshCommand::RefreshAll => (true, None),
                    RefreshCommand::RefreshUsage => (false, None),
                    RefreshCommand::RefreshShown(provider) => (true, Some(provider)),
                    RefreshCommand::Quit => break,
                };
                let kind = match (refresh_status, only) {
                    (_, Some(provider)) => provider.name(),
                    (true, None) => "status and usage",
                    (false, None) => "usage-only",
                };
                diagnostics::event("INFO", &format!("{kind} refresh started"));
                refresh_count += 1;
                let skip_antigravity =
                    antigravity_gap.is_some_and(|gap| !antigravity_due(antigravity_read, gap));
                let mut scope = only.map_or(
                    state.visible_providers.load(Ordering::Relaxed),
                    |provider| 1 << provider.index(),
                );
                if skip_antigravity {
                    scope &= !(1 << Provider::Antigravity.index());
                }
                if !manual {
                    scope &= state.auto_refresh.load(Ordering::Relaxed);
                }
                state
                    .refresh_pulse
                    .store((refresh_count << 8) | u64::from(scope), Ordering::Relaxed);
                // A shown card's refresh animates only that card, not the button.
                state.refreshing.store(only.is_none(), Ordering::Relaxed);
                let mut appearance = state.appearance.lock().unwrap();
                if let Ok(settings) = Settings::load() {
                    match settings.appearance {
                        Ok(loaded) => {
                            *appearance = loaded;
                            appearance_error = None;
                        }
                        Err(error) => {
                            if appearance_error.as_ref() != Some(&error) {
                                diagnostics::event("WARN", &error);
                            }
                            appearance_error = Some(error);
                        }
                    }
                }
                drop(appearance);
                state.notify_ui();
                for provider in Provider::ALL {
                    if !state.is_provider_visible(provider)
                        || only.is_some_and(|only| only != provider)
                        || (skip_antigravity && provider == Provider::Antigravity)
                    {
                        continue;
                    }
                    if refresh_status && provider.has_status_page() {
                        state.refresh_service_status(provider);
                    }
                    // The card may have been hidden while its status loaded.
                    // Status pages are public, so they refresh even when
                    // auto refresh is off.
                    if !state.is_provider_visible(provider)
                        || !manual && !state.is_auto_refresh(provider)
                    {
                        continue;
                    }
                    let started = Instant::now();
                    let failed = state.refresh_usage(
                        provider,
                        &mut previous_config[provider.index()],
                        only.map(|_| next_scheduled),
                    );
                    if provider == Provider::Antigravity {
                        antigravity_read = Some((started, failed));
                    }
                }
                // A shown card's refresh keeps the other providers' schedule.
                if only.is_none() {
                    next_scheduled = Instant::now() + REFRESH_INTERVAL;
                    state.reschedule_retries(now_unix() + REFRESH_INTERVAL.as_secs() as i64);
                }
                state.refreshing.store(false, Ordering::Relaxed);
                state.notify_ui();
                diagnostics::event("INFO", &format!("{kind} refresh finished"));

                (command, antigravity_gap, manual) = loop {
                    let next = match receiver
                        .recv_timeout(next_scheduled.saturating_duration_since(Instant::now()))
                    {
                        Ok(RefreshCommand::RefreshAll) => (RefreshCommand::RefreshAll, None, true),
                        Ok(RefreshCommand::RefreshUsage) => {
                            (RefreshCommand::RefreshUsage, Some(Duration::ZERO), true)
                        }
                        Ok(command) => (command, Some(ANTIGRAVITY_OPEN_GAP), false),
                        Err(mpsc::RecvTimeoutError::Timeout) => (
                            RefreshCommand::RefreshAll,
                            Some(ANTIGRAVITY_INTERVAL),
                            false,
                        ),
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            (RefreshCommand::Quit, None, false)
                        }
                    };
                    if let RefreshCommand::RefreshShown(provider) = next.0 {
                        if provider == Provider::Antigravity
                            && !antigravity_due(antigravity_read, ANTIGRAVITY_OPEN_GAP)
                        {
                            continue;
                        }
                        // Queued shown-card refreshes never hold back a due full
                        // refresh, which covers the shown card too.
                        if Instant::now() >= next_scheduled {
                            let gap = if provider == Provider::Antigravity {
                                ANTIGRAVITY_OPEN_GAP
                            } else {
                                ANTIGRAVITY_INTERVAL
                            };
                            break (RefreshCommand::RefreshAll, Some(gap), false);
                        }
                    }
                    break next;
                };
            }
            diagnostics::event("INFO", "usage refresh worker stopped");
        })
        .expect("usage refresh worker could not be started");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::UsageWindow;

    const RATE_LIMITED: &str = "Claude usage service is rate-limiting refreshes.";

    fn usage(updated: i64, saved: bool, error: Option<&str>) -> ProviderSnapshot {
        let mut snapshot = ProviderSnapshot::empty(Provider::Claude);
        snapshot.weekly = Some(UsageWindow::new("Weekly", updated as f64 / 100.0, None));
        snapshot.last_updated_unix = Some(updated);
        snapshot.from_session_history = saved;
        snapshot.error = error.map(str::to_owned);
        snapshot
    }

    #[test]
    fn rate_limit_without_saved_usage_notes_the_retry() {
        let mut card = ProviderSnapshot::empty(Provider::Claude);
        apply_usage(&mut card, Err(RATE_LIMITED.into()), 1_300);
        assert_eq!(card.retry_at_unix, Some(1_300));
        assert_eq!(card.visible_error(), Some(RATE_LIMITED));
        assert!(card.weekly.is_none());

        apply_usage(&mut card, Ok(usage(1_300, false, None)), 1_600);
        assert_eq!(card.retry_at_unix, None);
        assert_eq!(card.error, None);
        assert_eq!(card.last_updated_unix, Some(1_300));
    }

    #[test]
    fn saved_usage_fills_the_card_but_never_replaces_newer_data() {
        let mut card = ProviderSnapshot::empty(Provider::Claude);
        apply_usage(&mut card, Ok(usage(900, true, Some(RATE_LIMITED))), 1_300);
        assert!(card.from_session_history);
        assert_eq!(card.last_updated_unix, Some(900));
        assert_eq!(card.retry_at_unix, Some(1_300));
        assert_eq!(card.visible_error(), Some(RATE_LIMITED));

        let mut card = usage(950, false, None);
        apply_usage(&mut card, Ok(usage(900, true, Some(RATE_LIMITED))), 1_300);
        assert!(!card.from_session_history);
        assert_eq!(card.last_updated_unix, Some(950));
        assert_eq!(card.retry_at_unix, Some(1_300));

        apply_usage(&mut card, Err("Offline".into()), 1_000);
        assert_eq!(card.last_updated_unix, Some(950));
        assert_eq!(card.retry_at_unix, None);
        assert_eq!(card.visible_error(), Some("Offline"));
    }
}
