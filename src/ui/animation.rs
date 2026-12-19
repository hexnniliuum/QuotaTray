use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::UI::WindowsAndMessaging::{IsWindowVisible, KillTimer, SetTimer};

use crate::model::Provider;

/// Repaints the dashboard while a refresh trace or a card's options move.
pub(super) const FRAME_TIMER: usize = 1;
const FRAME_MS: u32 = 16;
/// How long a card's options take to slide open or closed.
const OPTIONS_SLIDE: Duration = Duration::from_millis(180);

#[derive(Clone, Copy)]
pub(super) struct PulseClock {
    pub elapsed_ms: f64,
    pub seed: u64,
    /// Bits of the providers whose cards this pulse animates.
    pub scope: u8,
}

struct Pulse {
    started: Instant,
    seed: u64,
    scope: u8,
}

/// Whether a card's options are open, and when that last changed.
#[derive(Clone, Copy, Default)]
struct CardOptions {
    open: bool,
    toggled: Option<Instant>,
}

#[derive(Clone, Copy, Default)]
pub(super) struct OptionsFrame {
    pub open: bool,
    /// From 0 (hidden) to 1 (fully out), eased.
    pub shown: f64,
    pub moving: bool,
}

impl CardOptions {
    fn toggle(&mut self, now: Instant) {
        // A click mid-slide turns around from where the options are.
        let left = OPTIONS_SLIDE.saturating_sub(self.elapsed(now));
        self.open = !self.open;
        self.toggled = now.checked_sub(left);
    }

    fn elapsed(&self, now: Instant) -> Duration {
        self.toggled
            .map_or(OPTIONS_SLIDE, |toggled| now.duration_since(toggled))
    }

    fn frame(&self, now: Instant) -> OptionsFrame {
        let elapsed = self.elapsed(now);
        let slid = (elapsed.as_secs_f64() / OPTIONS_SLIDE.as_secs_f64()).min(1.0);
        let position = if self.open { slid } else { 1.0 - slid };
        OptionsFrame {
            open: self.open,
            shown: position * position * (3.0 - 2.0 * position),
            moving: elapsed < OPTIONS_SLIDE,
        }
    }
}

/// The refresh traces and card options in motion. One pulse per refresh; a
/// newer refresh takes over only the cards it covers.
pub(super) struct DashboardAnimation {
    generation: u64,
    pulses: Vec<Pulse>,
    options: [CardOptions; Provider::COUNT],
}

impl DashboardAnimation {
    pub fn new(generation: u64) -> Self {
        Self {
            generation,
            pulses: Vec::new(),
            options: Default::default(),
        }
    }

    pub fn on_refresh(&mut self, hwnd: HWND, generation: u64, scope: u8) {
        if self.observe_refresh(
            generation,
            unsafe { IsWindowVisible(hwnd).as_bool() },
            scope,
        ) {
            start_frames(hwnd);
        }
    }

    pub fn toggle_options(&mut self, hwnd: HWND, provider: Provider) {
        self.options[provider.index()].toggle(Instant::now());
        start_frames(hwnd);
    }

    pub fn options_frame(&self, provider: Provider) -> OptionsFrame {
        self.options[provider.index()].frame(Instant::now())
    }

    fn observe_refresh(&mut self, generation: u64, visible: bool, scope: u8) -> bool {
        if self.generation == generation {
            return false;
        }
        self.generation = generation;
        if !visible {
            return false;
        }
        for pulse in &mut self.pulses {
            pulse.scope &= !scope;
        }
        self.pulses.retain(|pulse| pulse.scope != 0);
        self.pulses.push(Pulse {
            started: Instant::now(),
            seed: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos() as u64)
                .unwrap_or(1),
            scope,
        });
        true
    }

    pub fn frames(&self) -> Vec<PulseClock> {
        self.pulses
            .iter()
            .map(|pulse| PulseClock {
                elapsed_ms: pulse.started.elapsed().as_secs_f64() * 1_000.0,
                seed: pulse.seed,
                scope: pulse.scope,
            })
            .collect()
    }

    pub fn finish_frame(&mut self, hwnd: HWND, animating: bool) {
        if !animating {
            self.pulses.clear();
            unsafe {
                let _ = KillTimer(Some(hwnd), FRAME_TIMER);
            }
        }
    }

    /// Ends all motion and closes every card's options, as the dashboard hides.
    pub fn reset(&mut self, hwnd: HWND) {
        self.options = Default::default();
        self.finish_frame(hwnd, false);
    }
}

fn start_frames(hwnd: HWND) {
    unsafe {
        SetTimer(Some(hwnd), FRAME_TIMER, FRAME_MS, None);
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_refresh_starts_once_when_its_notification_is_consumed() {
        let mut animation = DashboardAnimation::new(0);
        assert!(!animation.observe_refresh(0, true, 0b1));
        assert!(animation.observe_refresh(1, true, 0b1));
        let seed = animation.frames()[0].seed;
        assert!(!animation.observe_refresh(1, true, 0b1));
        assert_eq!(animation.frames()[0].seed, seed);
        assert!(animation.observe_refresh(3, true, 0b100));
        assert_eq!(animation.frames()[0].scope, 0b1);
        assert_eq!(animation.frames()[1].scope, 0b100);
    }

    #[test]
    fn options_slide_both_ways_and_turn_around_mid_slide() {
        let start = Instant::now();
        let mut options = CardOptions::default();
        let shown = |options: &CardOptions, at| {
            let frame = options.frame(at);
            (frame.shown * 100.0).round() as i32
        };
        assert_eq!(shown(&options, start), 0);
        assert!(!options.frame(start).moving);
        options.toggle(start);
        assert!(options.frame(start).moving);
        assert_eq!(shown(&options, start), 0);
        assert_eq!(shown(&options, start + OPTIONS_SLIDE / 2), 50);
        assert_eq!(shown(&options, start + OPTIONS_SLIDE), 100);
        assert!(!options.frame(start + OPTIONS_SLIDE).moving);

        let turn = start + OPTIONS_SLIDE / 4;
        let before = shown(&options, turn);
        options.toggle(turn);
        assert!(!options.open);
        assert_eq!(shown(&options, turn), before);
        assert_eq!(shown(&options, turn + OPTIONS_SLIDE / 4), 0);
    }

    #[test]
    fn hidden_dashboard_does_not_replay_old_refreshes() {
        let mut animation = DashboardAnimation::new(4);
        assert!(!animation.observe_refresh(4, true, 0b1));
        assert!(!animation.observe_refresh(5, false, 0b1));
        assert!(animation.frames().is_empty());
        assert!(!animation.observe_refresh(5, true, 0b1));
        assert!(animation.observe_refresh(6, true, 0b1));
    }

    #[test]
    fn a_newer_refresh_takes_over_only_its_own_cards() {
        let mut animation = DashboardAnimation::new(0);
        assert!(animation.observe_refresh(1, true, 0b001));
        assert!(animation.observe_refresh(2, true, 0b010));
        let scopes: Vec<_> = animation.frames().iter().map(|clock| clock.scope).collect();
        assert_eq!(scopes, [0b001, 0b010]);
        assert!(animation.observe_refresh(3, true, u8::MAX));
        let scopes: Vec<_> = animation.frames().iter().map(|clock| clock.scope).collect();
        assert_eq!(scopes, [u8::MAX]);
    }
}
