use crate::model::{Provider, ServiceStatusLevel};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Rgb(pub u8, pub u8, pub u8);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TrayTheme {
    #[default]
    Dark,
    Light,
}

impl TrayTheme {
    pub fn dashboard(self) -> DashboardColors {
        match self {
            Self::Dark => DashboardColors {
                background: BACKGROUND,
                card: CARD,
                card_rule: CARD_RULE,
                pill: PILL,
                button: BUTTON,
                button_border: BUTTON_BORDER,
                chip: CHIP,
                elapsed: ELAPSED,
                text: TEXT,
                soft_text: SOFT_TEXT,
                muted_text: MUTED_TEXT,
                dim_text: DIM_TEXT,
                off_text: OFF_TEXT,
                trace_head: TRACE_HEAD,
            },
            Self::Light => DashboardColors {
                // Tri Repetae cover base: #949576.
                background: Rgb(148, 149, 118),
                card: Rgb(177, 178, 150),
                card_rule: Rgb(133, 135, 104),
                pill: Rgb(163, 165, 135),
                button: Rgb(179, 181, 151),
                button_border: Rgb(112, 114, 86),
                chip: Rgb(164, 166, 136),
                elapsed: Rgb(47, 50, 34),
                text: Rgb(25, 28, 19),
                soft_text: Rgb(37, 40, 27),
                muted_text: Rgb(40, 43, 30),
                dim_text: Rgb(43, 46, 32),
                off_text: Rgb(63, 66, 47),
                trace_head: Rgb(25, 28, 19),
            },
        }
    }

    pub fn dashboard_usage_color(self, color: Rgb) -> Rgb {
        if self == Self::Dark {
            return color;
        }
        let mut adjusted = self.usage_color(color);
        let colors = self.dashboard();
        while contrast(adjusted, blend(colors.pill, adjusted, 0.2)) < 3.0 {
            adjusted = blend(adjusted, Rgb(0, 0, 0), 0.08);
        }
        adjusted
    }

    pub fn toggled(self) -> Self {
        match self {
            Self::Dark => Self::Light,
            Self::Light => Self::Dark,
        }
    }

    pub fn background(self) -> Rgb {
        match self {
            Self::Dark => BACKGROUND,
            Self::Light => Rgb(245, 245, 247),
        }
    }

    pub fn text(self) -> Rgb {
        match self {
            Self::Dark => TEXT,
            Self::Light => Rgb(28, 28, 30),
        }
    }

    pub fn track(self) -> Rgb {
        match self {
            Self::Dark => TRACK,
            Self::Light => Rgb(205, 205, 210),
        }
    }

    pub fn usage_color(self, color: Rgb) -> Rgb {
        if self == Self::Dark {
            return color;
        }
        let mut adjusted = color;
        while contrast(adjusted, self.track()) < 3.0 {
            adjusted = blend(adjusted, Rgb(0, 0, 0), 0.08);
        }
        adjusted
    }
}

#[derive(Clone, Copy)]
pub struct DashboardColors {
    pub background: Rgb,
    pub card: Rgb,
    pub card_rule: Rgb,
    pub pill: Rgb,
    pub button: Rgb,
    /// Thin outline for text buttons drawn directly on a card.
    pub button_border: Rgb,
    pub chip: Rgb,
    pub elapsed: Rgb,
    pub text: Rgb,
    pub soft_text: Rgb,
    pub muted_text: Rgb,
    pub dim_text: Rgb,
    pub off_text: Rgb,
    pub trace_head: Rgb,
}

fn contrast(a: Rgb, b: Rgb) -> f64 {
    let luminance = |Rgb(red, green, blue): Rgb| {
        let linear = |channel: u8| {
            let value = f64::from(channel) / 255.0;
            if value <= 0.04045 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(red) + 0.7152 * linear(green) + 0.0722 * linear(blue)
    };
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Usage color for a provider: its own color until the whole-number
/// percentage shown next to it reads 100, then red.
pub fn usage_level_color(provider: Provider, used_percent: f64) -> Rgb {
    if used_percent >= 99.5 {
        return USAGE_LIMIT;
    }
    match provider {
        Provider::Claude => Rgb(0xD9, 0x77, 0x57),
        Provider::Codex => Rgb(0x10, 0xA3, 0x7F),
        Provider::Antigravity => Rgb(0x31, 0x86, 0xFF),
    }
}

pub const USAGE_LIMIT: Rgb = Rgb(255, 0, 0);
pub const BACKGROUND: Rgb = Rgb(28, 28, 30);
pub const CARD: Rgb = Rgb(36, 36, 38);
pub const CARD_RULE: Rgb = Rgb(49, 49, 51);
pub const PILL: Rgb = Rgb(49, 49, 51);
pub const BUTTON: Rgb = Rgb(46, 46, 48);
pub const BUTTON_BORDER: Rgb = Rgb(82, 82, 87);
pub const CHIP: Rgb = Rgb(42, 42, 44);
pub const TRACK: Rgb = Rgb(70, 70, 74);
pub const ELAPSED: Rgb = Rgb(154, 154, 163);
pub const TEXT: Rgb = Rgb(255, 255, 255);
pub const SOFT_TEXT: Rgb = Rgb(208, 208, 213);
pub const MUTED_TEXT: Rgb = Rgb(166, 166, 172);
pub const DIM_TEXT: Rgb = Rgb(142, 142, 147);
pub const OFF_TEXT: Rgb = Rgb(110, 110, 115);
pub const TRACE_HEAD: Rgb = Rgb(255, 255, 255);

/// Mixes `amount` of `foreground` into `background`.
pub fn blend(background: Rgb, foreground: Rgb, amount: f64) -> Rgb {
    let amount = amount.clamp(0.0, 1.0);
    let channel = |back: u8, front: u8| {
        (f64::from(back) + (f64::from(front) - f64::from(back)) * amount).round() as u8
    };
    Rgb(
        channel(background.0, foreground.0),
        channel(background.1, foreground.1),
        channel(background.2, foreground.2),
    )
}

pub fn service_status_color(level: ServiceStatusLevel) -> Rgb {
    match level {
        ServiceStatusLevel::Operational => Rgb(34, 197, 94),
        ServiceStatusLevel::Degraded => Rgb(250, 204, 21),
        ServiceStatusLevel::PartialOutage => Rgb(249, 115, 22),
        ServiceStatusLevel::MajorOutage => Rgb(239, 68, 68),
        ServiceStatusLevel::Maintenance => Rgb(59, 130, 246),
        ServiceStatusLevel::Unavailable => MUTED_TEXT,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn olive_dashboard_keeps_text_and_usage_readable() {
        let theme = TrayTheme::Light;
        let colors = theme.dashboard();
        for surface in [
            colors.background,
            colors.card,
            colors.pill,
            colors.button,
            colors.chip,
        ] {
            for text in [
                colors.text,
                colors.soft_text,
                colors.muted_text,
                colors.dim_text,
            ] {
                assert!(contrast(text, surface) >= 4.5);
            }
        }
        for color in usage_colors() {
            assert_eq!(TrayTheme::Dark.dashboard_usage_color(color), color);
            let color = theme.dashboard_usage_color(color);
            for surface in [colors.card, colors.pill] {
                assert!(contrast(color, blend(surface, color, 0.2)) >= 3.0);
            }
        }
    }

    #[test]
    fn light_tray_usage_colors_have_contrast() {
        let theme = TrayTheme::Light;
        assert!(contrast(theme.text(), theme.background()) >= 7.0);
        for color in usage_colors() {
            assert_eq!(TrayTheme::Dark.usage_color(color), color);
            let light = theme.usage_color(color);
            assert!(contrast(light, theme.track()) >= 3.0);
            assert!(contrast(light, theme.background()) >= 3.0);
        }
        for color in [Rgb(0, 0, 0), Rgb(255, 255, 255), Rgb(255, 255, 0)] {
            assert!(contrast(theme.usage_color(color), theme.track()) >= 3.0);
        }
    }

    fn usage_colors() -> [Rgb; 4] {
        let [claude, codex, antigravity] =
            Provider::ALL.map(|provider| usage_level_color(provider, 0.0));
        [claude, codex, antigravity, USAGE_LIMIT]
    }

    #[test]
    fn usage_keeps_each_provider_color_until_shown_as_100() {
        for provider in Provider::ALL {
            let color = usage_level_color(provider, 0.0);
            for percentage in [0.0, 80.0, 99.4] {
                assert_eq!(usage_level_color(provider, percentage), color);
                assert_ne!(format!("{percentage:.0}"), "100");
            }
            for percentage in [99.5, 99.9, 100.0] {
                assert_eq!(format!("{percentage:.0}"), "100");
                assert_eq!(usage_level_color(provider, percentage), USAGE_LIMIT);
            }
        }
        let colors = usage_colors();
        for (index, color) in colors.iter().enumerate() {
            assert!(!colors[index + 1..].contains(color));
        }
    }

    #[test]
    fn blend_moves_between_the_two_colors() {
        assert_eq!(blend(Rgb(0, 0, 0), Rgb(255, 255, 255), 0.0), Rgb(0, 0, 0));
        assert_eq!(
            blend(Rgb(0, 0, 0), Rgb(255, 255, 255), 1.0),
            Rgb(255, 255, 255)
        );
        assert_eq!(
            blend(Rgb(0, 100, 200), Rgb(100, 100, 0), 0.5),
            Rgb(50, 100, 100)
        );
        assert_eq!(
            blend(Rgb(0, 0, 0), Rgb(255, 255, 255), 2.0),
            Rgb(255, 255, 255)
        );
    }

    #[test]
    fn service_status_colors_follow_severity() {
        assert_eq!(
            service_status_color(ServiceStatusLevel::Operational),
            Rgb(34, 197, 94)
        );
        assert_eq!(
            service_status_color(ServiceStatusLevel::MajorOutage),
            Rgb(239, 68, 68)
        );
        assert_eq!(
            service_status_color(ServiceStatusLevel::Unavailable),
            MUTED_TEXT
        );
    }
}
