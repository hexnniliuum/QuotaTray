use std::time::{Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::UI::WindowsAndMessaging::{IsWindowVisible, KillTimer, SetTimer};

pub(super) const PULSE_TIMER: usize = 1;
const PULSE_FRAME_MS: u32 = 16;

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

/// One pulse per refresh; a newer refresh takes over only the cards it covers.
pub(super) struct DashboardAnimation {
    generation: u64,
    pulses: Vec<Pulse>,
}

impl DashboardAnimation {
    pub fn new(generation: u64) -> Self {
        Self {
            generation,
            pulses: Vec::new(),
        }
    }

    pub fn on_refresh(&mut self, hwnd: HWND, generation: u64, scope: u8) {
        if self.observe_refresh(
            generation,
            unsafe { IsWindowVisible(hwnd).as_bool() },
            scope,
        ) {
            unsafe {
                SetTimer(Some(hwnd), PULSE_TIMER, PULSE_FRAME_MS, None);
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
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
        if !animating && !self.pulses.is_empty() {
            self.stop(hwnd);
        }
    }

    pub fn stop(&mut self, hwnd: HWND) {
        self.pulses.clear();
        unsafe {
            let _ = KillTimer(Some(hwnd), PULSE_TIMER);
        }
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
