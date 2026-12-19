mod animation;
mod drawing;
mod layout;
mod resets;

use std::cell::{Cell, RefCell};
use std::mem::size_of;
use std::ptr::null_mut;
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock};

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, TRUE, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, GetDpiForWindow,
    MDT_EFFECTIVE_DPI, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::app::{SharedState, WM_USAGE_UPDATED};
use crate::model::{
    ExtraUsageBudget, Provider, ProviderSnapshot, ServiceStatus, ServiceStatusLevel, TrayWindow,
    UsageWindow, format_countdown, now_unix,
};
use crate::palette::{self, Rgb, TrayTheme, blend};
use crate::pulse::{self, Frame, Trace};
use crate::settings::{self, Settings, Source};
use crate::tray_promotion;
use crate::{diagnostics, startup, update};

use animation::{DashboardAnimation, FRAME_TIMER, OptionsFrame, PulseClock};
use drawing::{
    Font, Layout, bgra, colorref, draw_hover_frame, draw_polyline, draw_text, fill_ellipse,
    fill_rect, fill_round_rect, measure_text, stroke_round_rect,
};
use layout::{CardLayout, CardRow};

const WM_TRAY: u32 = 0x8002;
static WM_TASKBAR_CREATED: LazyLock<u32> =
    LazyLock::new(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) });
const TRAY_CLASS: PCWSTR = w!("QuotaTray.MessageWindow");
const DASHBOARD_CLASS: PCWSTR = w!("QuotaTray.DashboardWindow");
const DASHBOARD_WIDTH: i32 = 380;
const CONTENT_LEFT: i32 = 16;
const CONTENT_RIGHT: i32 = 364;
const CARD_LEFT: i32 = 30;
const CARD_RIGHT: i32 = 350;
const CARD_PAD_TOP: i32 = 12;
const CARD_PAD_BOTTOM: i32 = 10;
const CARD_HEADER_HEIGHT: i32 = 30;
const CARD_GAP: i32 = 8;
const CARD_RADIUS: i32 = 10;
const HISTORY_ROW_HEIGHT: i32 = 20;
const WINDOW_ROW_HEIGHT: i32 = 46;
const MODEL_ROW_HEIGHT: i32 = 30;
const EXTRA_USAGE_ROW_HEIGHT: i32 = 30;
const RESET_ROW_HEIGHT: i32 = 22;
// Matches the model pills: edge on the content column, text inset 8px.
const RESET_PAD_X: i32 = 8;
const RESET_BUTTON_HEIGHT: i32 = 20;
const MESSAGE_ROW_HEIGHT: i32 = 54;
const ERROR_ROW_HEIGHT: i32 = 20;
const FOOTER_HEIGHT: i32 = 40;
/// Right edge of the usage bars; the percentage and reset columns follow.
const BARS_RIGHT: i32 = 204;
/// Right edge of the percentage text; the reset text ends at CARD_RIGHT.
const PERCENT_RIGHT: i32 = 258;
/// Left edge of the reset text column, which ends at CARD_RIGHT.
const RESET_LEFT: i32 = PERCENT_RIGHT + 6;
/// Gap between a footer link's text and its hover outline.
const LINK_PAD_X: i32 = 8;
/// Segoe MDL2 Assets "Refresh" glyph.
const REFRESH_ICON: &str = "\u{E72C}";
/// Segoe MDL2 Assets "Sync" glyph, the per-card auto refresh toggle.
const AUTO_REFRESH_ICON: &str = "\u{E895}";
/// Segoe MDL2 Assets "More" glyph, which slides a card's options in and out.
const OPTIONS_ICON: &str = "\u{E712}";
/// Right edge of a card's options, just left of the button that opens them.
const OPTIONS_RIGHT: i32 = CARD_RIGHT - 24;
const TRAY_WINDOW_OPTION_WIDTH: i32 = 38;
const AUTO_REFRESH_OPTION_WIDTH: i32 = 28;
const MENU_SOURCE_BASE: usize = 1;
const MENU_ADVANCED_SETTINGS: usize = MENU_SOURCE_BASE + Provider::COUNT * Source::ALL.len();
const MENU_APPEARANCE_ERROR: usize = MENU_ADVANCED_SETTINGS + 1;
const MENU_START_WITH_WINDOWS: usize = MENU_APPEARANCE_ERROR + 1;
const MENU_SHOW_IN_TRAY: usize = MENU_START_WITH_WINDOWS + 1;
const MENU_AUTO_UPDATE: usize = MENU_SHOW_IN_TRAY + 1;
const MENU_CHECK_UPDATES: usize = MENU_AUTO_UPDATE + 1;
const MENU_LIGHT_THEME: usize = MENU_CHECK_UPDATES + 1;
/// Polls the update line while the Settings menu is open.
const MENU_TIMER: usize = 2;

thread_local! {
    /// The update line the open Settings menu shows, while it is open.
    static SHOWN_UPDATE_LABEL: RefCell<Option<String>> = const { RefCell::new(None) };
    /// Set when MENU_TIMER closed the menu to show a new update line.
    static MENU_REFRESHED: Cell<bool> = const { Cell::new(false) };
}

#[derive(Clone, Copy)]
struct DashboardMetrics {
    provider_tops: [i32; Provider::COUNT],
    footer_top: i32,
    height: i32,
}

impl DashboardMetrics {
    fn from_state(state: &SharedState) -> Self {
        let mut provider_tops = [0; Provider::COUNT];
        let mut next_top = 58;
        for provider in Provider::ALL {
            if !state.is_provider_visible(provider) {
                continue;
            }
            provider_tops[provider.index()] = next_top;
            next_top += CardLayout::new(&state.snapshot(provider)).height;
        }
        let footer_top = next_top + 4;
        Self {
            provider_tops,
            footer_top,
            height: footer_top + FOOTER_HEIGHT,
        }
    }

    fn provider_top(self, provider: Provider) -> i32 {
        self.provider_tops[provider.index()]
    }

    fn refresh_rect(self, layout: Layout) -> RECT {
        layout.rect(CONTENT_RIGHT - 28, 16, CONTENT_RIGHT, 44)
    }

    fn provider_toggle_rect(self, provider: Provider, layout: Layout) -> RECT {
        let width = |provider: Provider| match provider {
            Provider::Antigravity => 76,
            _ => 56,
        };
        let left = CONTENT_LEFT
            + Provider::ALL[..provider.index()]
                .iter()
                .map(|&previous| width(previous) + 6)
                .sum::<i32>();
        layout.rect(
            left,
            self.footer_top + 4,
            left + width(provider),
            self.footer_top + 28,
        )
    }

    /// The Settings and Exit links, right-aligned and sized to their text.
    fn footer_links(self, dc: HDC, layout: Layout) -> [(Target, RECT, &'static str); 2] {
        let mut right = CONTENT_RIGHT;
        [(Target::Exit, "Exit"), (Target::Settings, "Settings")].map(|(target, label)| {
            let left = right - measure_text(dc, layout, label, Font::regular(11)) - 2 * LINK_PAD_X;
            let rect = layout.rect(left, self.footer_top + 4, right, self.footer_top + 28);
            right = left - 4;
            (target, rect, label)
        })
    }
}

/// A clickable dashboard element; the hovered one is drawn highlighted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Target {
    Refresh,
    Settings,
    Exit,
    Chip(Provider),
    /// Slides a card's options in or out.
    Options(Provider),
    /// Turns a provider's scheduled refreshes on or off.
    AutoRefresh(Provider),
    /// Cycles the usage window a provider's tray circle shows.
    TrayWindow(Provider),
    Reset(Provider),
    /// The percentage of a provider's nth usage window.
    Percent(Provider, usize),
    /// The reset time of a provider's nth usage window.
    ResetTime(Provider, usize),
}

/// How the dashboard presents usage windows, toggled by clicking their values.
#[derive(Clone, Copy, Default)]
struct View {
    hover: Option<Target>,
    /// Show how much of each window has elapsed instead of usage.
    time_percent: bool,
    /// Show the local reset date instead of the countdown.
    reset_dates: bool,
}

pub fn run(state: Arc<SharedState>) -> windows::core::Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let module = GetModuleHandleW(None)?;
        let instance = HINSTANCE(module.0);
        register_classes(instance)?;

        let tray = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            TRAY_CLASS,
            w!("Quota Tray"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            Some((&state as *const Arc<SharedState>).cast()),
        )?;
        state.set_tray_window(tray);
        update_tray_icons(tray, &state);
        update::start_launch_check(tray);

        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    Ok(())
}

unsafe fn register_classes(instance: HINSTANCE) -> windows::core::Result<()> {
    let tray_class = WNDCLASSW {
        hInstance: instance,
        lpszClassName: TRAY_CLASS,
        lpfnWndProc: Some(tray_proc),
        ..Default::default()
    };
    if unsafe { RegisterClassW(&tray_class) } == 0 {
        return Err(windows::core::Error::from_win32());
    }

    let dashboard_class = WNDCLASSW {
        hInstance: instance,
        lpszClassName: DASHBOARD_CLASS,
        lpfnWndProc: Some(dashboard_proc),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
        ..Default::default()
    };
    if unsafe { RegisterClassW(&dashboard_class) } == 0 {
        return Err(windows::core::Error::from_win32());
    }
    Ok(())
}

unsafe extern "system" fn tray_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_NCCREATE => {
            attach_window_state(hwnd, lparam);
            LRESULT(1)
        }
        WM_TRAY => {
            match lparam.0 as u32 {
                WM_LBUTTONUP => {
                    if let Some(state) = state_from_window(hwnd) {
                        unsafe { toggle_dashboard(hwnd, state) };
                    }
                }
                WM_RBUTTONUP => {
                    if let Some(state) = state_from_window(hwnd) {
                        state.request_usage_refresh();
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_USAGE_UPDATED => {
            if let Some(state) = state_from_window(hwnd) {
                unsafe { update_tray_icons(hwnd, state) };
                let (generation, scope) = state.refresh_pulse();
                if let Some(dashboard) = state.dashboard_window() {
                    unsafe {
                        if let Some(window) = window_state(dashboard) {
                            window
                                .animation
                                .borrow_mut()
                                .on_refresh(dashboard, generation, scope);
                        }
                        resize_dashboard_to_content(dashboard, state);
                        let _ = InvalidateRect(Some(dashboard), None, false);
                    };
                }
            }
            LRESULT(0)
        }
        message if message != 0 && message == *WM_TASKBAR_CREATED => {
            if let Some(state) = state_from_window(hwnd) {
                unsafe {
                    remove_tray_icons(hwnd, state);
                    update_tray_icons(hwnd, state);
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            if let Some(state) = state_from_window(hwnd) {
                unsafe { remove_tray_icons(hwnd, state) };
                state.request_quit();
            }
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        WM_NCDESTROY => {
            detach_window_state(hwnd);
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

unsafe extern "system" fn dashboard_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_NCCREATE => {
            attach_window_state(hwnd, lparam);
            LRESULT(1)
        }
        WM_PAINT => {
            if let Some(state) = state_from_window(hwnd) {
                unsafe { paint_dashboard(hwnd, state) };
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if let Some(window) = window_state(hwnd) {
                let state = window.shared.as_ref();
                let (x, y) = client_point(lparam);
                match hit_test(hwnd, x, y) {
                    Some(Target::Reset(provider)) => resets::open(window.shared.clone(), provider),
                    Some(Target::Refresh) => {
                        // The worker announces the refresh start, which begins the trace.
                        state.request_refresh();
                        unsafe {
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        };
                    }
                    Some(Target::Chip(provider)) => {
                        if state.toggle_provider(provider) {
                            if let Some(tray) = state.tray_window() {
                                unsafe { update_tray_icons(tray, state) };
                            }
                            unsafe {
                                resize_dashboard_to_content(hwnd, state);
                                let _ = InvalidateRect(Some(hwnd), None, false);
                            };
                        }
                    }
                    Some(Target::Options(provider)) => {
                        window.animation.borrow_mut().toggle_options(hwnd, provider)
                    }
                    Some(Target::AutoRefresh(provider)) => {
                        if let Err(error) = state.toggle_auto_refresh(provider) {
                            diagnostics::event("ERROR", &error);
                        }
                        unsafe {
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        };
                    }
                    Some(Target::TrayWindow(provider)) => {
                        if let Err(error) = state.cycle_tray_window(provider) {
                            diagnostics::event("ERROR", &error);
                        }
                    }
                    Some(target @ (Target::Percent(..) | Target::ResetTime(..))) => {
                        let mut view = window.view.get();
                        if matches!(target, Target::Percent(..)) {
                            view.time_percent = !view.time_percent;
                        } else {
                            view.reset_dates = !view.reset_dates;
                        }
                        window.view.set(view);
                        unsafe {
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        };
                    }
                    Some(Target::Settings) => {
                        if let Err(error) = show_settings_menu(hwnd, state) {
                            diagnostics::event("ERROR", &error);
                        }
                    }
                    Some(Target::Exit) => {
                        if let Some(tray) = state.tray_window() {
                            unsafe {
                                PostMessageW(Some(tray), WM_CLOSE, WPARAM(0), LPARAM(0)).ok()
                            };
                        }
                    }
                    None => {}
                }
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if let Some(window) = window_state(hwnd) {
                let (x, y) = client_point(lparam);
                set_hover(hwnd, window, hit_test(hwnd, x, y));
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                unsafe { TrackMouseEvent(&mut track) }.ok();
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            if let Some(window) = window_state(hwnd) {
                set_hover(hwnd, window, None);
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            // Sent before the matching WM_MOUSEMOVE, so hit-test the cursor now.
            // Windows sends it only while the dashboard owns the mouse.
            if (lparam.0 & 0xffff) as u32 == HTCLIENT
                && let Some(window) = window_state(hwnd)
            {
                let position = unsafe { GetMessagePos() };
                let mut point = POINT {
                    x: (position as i16) as i32,
                    y: ((position >> 16) as i16) as i32,
                };
                let hover = unsafe { ScreenToClient(hwnd, &mut point) }
                    .as_bool()
                    .then(|| hit_test(hwnd, point.x, point.y))
                    .flatten();
                set_hover(hwnd, window, hover);
                set_cursor(hover.is_some());
                return LRESULT(1);
            }
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        WM_TIMER => {
            if wparam.0 == FRAME_TIMER {
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                };
            } else if wparam.0 == MENU_TIMER {
                let stale = SHOWN_UPDATE_LABEL.with_borrow(|shown| {
                    shown
                        .as_ref()
                        .is_some_and(|shown| *shown != update::menu_label().0)
                });
                // The menu reopens with the new line; see show_settings_menu.
                if stale && unsafe { EndMenu() }.is_ok() {
                    MENU_REFRESHED.set(true);
                }
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if (wparam.0 & 0xffff) as u32 == WA_INACTIVE {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                };
                if let Some(window) = window_state(hwnd) {
                    window.animation.borrow_mut().reset(hwnd);
                    set_hover(hwnd, window, None);
                }
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            if let Some(state) = state_from_window(hwnd) {
                state.set_dashboard_window(HWND::default());
            }
            detach_window_state(hwnd);
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_DPICHANGED => {
            if let Some(state) = state_from_window(hwnd) {
                unsafe {
                    resize_dashboard_to_content(hwnd, state);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                };
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

/// Opens the Settings menu at the cursor. It reopens in place after "Check
/// for updates..." and whenever the update line changes, so only a click
/// elsewhere or another item closes it.
fn show_settings_menu(hwnd: HWND, state: &SharedState) -> Result<(), String> {
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }.map_err(|_| "Cursor position unavailable.".to_string())?;
    while settings_menu_once(hwnd, state, point)? {}
    Ok(())
}

/// Shows the Settings menu once and applies the choice. Returns whether the
/// menu should open again.
fn settings_menu_once(hwnd: HWND, state: &SharedState, point: POINT) -> Result<bool, String> {
    let loaded = Settings::load();
    let mut settings = loaded.clone().unwrap_or_default();
    let menu = unsafe { CreatePopupMenu() }.map_err(|_| "Could not open Settings.".to_string())?;
    let result = (|| {
        for provider in Provider::ALL {
            for (index, source) in Source::ALL.into_iter().enumerate() {
                let label = crate::wide(format!("{}: {}", provider.name(), source.label()));
                let mut flags = MF_STRING;
                if loaded.is_err() {
                    flags |= MF_GRAYED;
                }
                if settings.providers[provider.index()].source == source {
                    flags |= MF_CHECKED;
                }
                unsafe {
                    AppendMenuW(
                        menu,
                        flags,
                        MENU_SOURCE_BASE + provider.index() * Source::ALL.len() + index,
                        PCWSTR(label.as_ptr()),
                    )
                }
                .map_err(|_| "Could not build Settings menu.".to_string())?;
            }
            unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, None) }.ok();
        }
        let start_with_windows = startup::is_enabled();
        let show_in_tray = tray_promotion::is_promoted();
        let auto_update = update::auto_update_enabled();
        let theme = state.tray_theme();
        let toggles = [
            (
                MENU_START_WITH_WINDOWS,
                w!("Start with Windows"),
                Some(start_with_windows),
            ),
            (MENU_SHOW_IN_TRAY, w!("Show in tray"), show_in_tray),
            (
                MENU_AUTO_UPDATE,
                w!("Update automatically"),
                Some(auto_update),
            ),
            (
                MENU_LIGHT_THEME,
                w!("Light theme"),
                Some(theme == TrayTheme::Light),
            ),
        ];
        for (id, label, checked) in toggles {
            let Some(checked) = checked else {
                continue;
            };
            let flags = if checked {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            unsafe { AppendMenuW(menu, flags, id, label) }
                .map_err(|_| "Could not build Settings menu.".to_string())?;
        }
        unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, None) }.ok();
        let (update_label, update_enabled) = update::menu_label();
        let shown_label = update_label.clone();
        let update_label = crate::wide(update_label);
        let flags = if update_enabled {
            MF_STRING
        } else {
            MF_STRING | MF_GRAYED
        };
        unsafe {
            AppendMenuW(
                menu,
                flags,
                MENU_CHECK_UPDATES,
                PCWSTR(update_label.as_ptr()),
            )
        }
        .map_err(|_| "Could not build Settings menu.".to_string())?;
        unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, None) }.ok();
        if settings.appearance.is_err() {
            unsafe {
                AppendMenuW(
                    menu,
                    MF_STRING,
                    MENU_APPEARANCE_ERROR,
                    w!("Appearance settings error..."),
                )
            }
            .map_err(|_| "Could not build Settings menu.".to_string())?;
        }
        unsafe {
            AppendMenuW(
                menu,
                MF_STRING,
                MENU_ADVANCED_SETTINGS,
                w!("Edit advanced settings..."),
            )
        }
        .map_err(|_| "Could not build Settings menu.".to_string())?;
        SHOWN_UPDATE_LABEL.set(Some(shown_label));
        unsafe { SetTimer(Some(hwnd), MENU_TIMER, 250, None) };
        let selected = unsafe {
            TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY,
                point.x,
                point.y,
                None,
                hwnd,
                None,
            )
        }
        .0 as usize;
        unsafe { KillTimer(Some(hwnd), MENU_TIMER) }.ok();
        SHOWN_UPDATE_LABEL.take();
        let refreshed = MENU_REFRESHED.replace(false);
        if selected == 0 {
            // Reopen only after MENU_TIMER closed it while the dashboard is
            // still in front, not after a click elsewhere or Esc.
            let in_front =
                unsafe { IsWindowVisible(hwnd).as_bool() && GetForegroundWindow() == hwnd };
            return Ok(refreshed && in_front);
        }
        if (MENU_SOURCE_BASE..MENU_ADVANCED_SETTINGS).contains(&selected) {
            let choice = selected - MENU_SOURCE_BASE;
            let provider_index = choice / Source::ALL.len();
            settings.providers[provider_index].source = Source::ALL[choice % Source::ALL.len()];
            settings.save()?;
            state.request_usage_refresh();
        } else if selected == MENU_START_WITH_WINDOWS {
            startup::set_enabled(!start_with_windows)?;
        } else if selected == MENU_SHOW_IN_TRAY {
            if let Some(shown) = show_in_tray {
                tray_promotion::set_promoted(!shown);
            }
        } else if selected == MENU_AUTO_UPDATE {
            update::set_auto_update(!auto_update)?;
        } else if selected == MENU_LIGHT_THEME {
            // Applies the inverse of the state the menu showed. Repaints the
            // tray icons and the dashboard through notify_ui.
            state.set_tray_theme(theme.toggled())?;
        } else if selected == MENU_CHECK_UPDATES {
            if let Some(tray) = state.tray_window() {
                update::menu_clicked(tray);
            }
            return Ok(true);
        } else if selected == MENU_APPEARANCE_ERROR {
            if let Err(error) = &settings.appearance {
                return Err(format!(
                    "{error}\n\nOpen Settings > Edit advanced settings to fix it. Usage sources are unchanged."
                ));
            }
        } else if selected == MENU_ADVANCED_SETTINGS {
            let path = settings::settings_path()?;
            if !path.exists() {
                settings.save()?;
            }
            // A packaged launcher can redirect AppData. Notepad needs the
            // physical file path because it runs outside that package context.
            let path = path
                .canonicalize()
                .map_err(|_| "Could not resolve config.json for editing.".to_string())?;
            std::process::Command::new("notepad.exe")
                .arg(path)
                .spawn()
                .map_err(|_| "Could not open config.json in Notepad.".to_string())?;
        }
        Ok(false)
    })();
    unsafe { DestroyMenu(menu) }.ok();
    result
}

struct WindowState {
    shared: Arc<SharedState>,
    animation: RefCell<DashboardAnimation>,
    view: Cell<View>,
    /// Clickable areas from the last paint, so hits match what is on screen.
    targets: RefCell<Vec<(Target, RECT)>>,
}

fn attach_window_state(hwnd: HWND, lparam: LPARAM) {
    let create = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
    let shared = unsafe { &*(create.lpCreateParams as *const Arc<SharedState>) };
    let state = Box::new(WindowState {
        shared: shared.clone(),
        animation: RefCell::new(DashboardAnimation::new(shared.refresh_pulse().0)),
        view: Cell::new(View::default()),
        targets: RefCell::new(Vec::new()),
    });
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize) };
}

fn detach_window_state(hwnd: HWND) {
    let pointer = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowState;
    if !pointer.is_null() {
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(pointer));
        }
    }
}

fn window_state(hwnd: HWND) -> Option<&'static WindowState> {
    let pointer = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WindowState;
    unsafe { pointer.as_ref() }
}

fn state_from_window(hwnd: HWND) -> Option<&'static SharedState> {
    window_state(hwnd).map(|window| window.shared.as_ref())
}

unsafe fn update_tray_icons(hwnd: HWND, state: &SharedState) {
    let mut handles = state.icon_handles.lock().unwrap();
    for (index, provider) in Provider::ALL.into_iter().enumerate() {
        if state.is_provider_visible(provider) {
            let (icon, tooltip) = create_usage_icon_and_tip(
                state.snapshot(provider),
                state.service_status(provider),
                state.tray_window_choice(provider),
                state.tray_theme(),
            );
            let data = notification_data(hwnd, index as u32 + 1, icon, &tooltip);
            let operation = if handles[index].is_some() {
                NIM_MODIFY
            } else {
                NIM_ADD
            };
            unsafe {
                if !Shell_NotifyIconW(operation, &data).as_bool() && operation == NIM_MODIFY {
                    let _ = Shell_NotifyIconW(NIM_ADD, &data);
                }
            };
            if let Some(previous) = handles[index].replace(icon.0 as isize) {
                unsafe { DestroyIcon(HICON(previous as *mut _)).ok() };
            }
        } else if let Some(previous) = handles[index].take() {
            let data = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: index as u32 + 1,
                ..Default::default()
            };
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &data);
                DestroyIcon(HICON(previous as *mut _)).ok();
            }
        }
    }
}

unsafe fn remove_tray_icons(hwnd: HWND, state: &SharedState) {
    for id in 1..=Provider::COUNT as u32 {
        let data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: id,
            ..Default::default()
        };
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &data);
        };
    }
    for icon in state.icon_handles.lock().unwrap().iter_mut() {
        if let Some(handle) = icon.take() {
            unsafe { DestroyIcon(HICON(handle as *mut _)).ok() };
        }
    }
}

fn notification_data(hwnd: HWND, id: u32, icon: HICON, tooltip: &str) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: id,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: icon,
        ..Default::default()
    };
    copy_wide_fixed(tooltip, &mut data.szTip);
    data
}

fn create_usage_icon_and_tip(
    snapshot: ProviderSnapshot,
    service_status: ServiceStatus,
    tray_window: TrayWindow,
    theme: TrayTheme,
) -> (HICON, String) {
    let now = now_unix();
    let displayed = snapshot.displayed_window(tray_window, now);
    let text = displayed
        .map(|window| format!("{:.0}", window.used_percent))
        .unwrap_or_else(|| "--".to_string());
    let color = displayed
        .map(|window| {
            theme.usage_color(palette::usage_level_color(
                snapshot.provider,
                window.used_percent,
            ))
        })
        .unwrap_or(theme.track());
    let mut heading = snapshot.provider.name().to_string();
    if snapshot.provider.has_status_page() {
        heading = format!("{heading} · {}", service_status.label());
    }
    let tooltip = if let Some(window) = displayed {
        format!(
            "{heading} · {} {:.0}% · {}",
            window.label,
            window.used_percent,
            format_countdown(window.resets_at_unix, now)
        )
    } else {
        format!("{heading} · usage unavailable")
    };
    (
        create_circle_icon(
            &text,
            displayed.map_or(0.0, |window| window.used_percent),
            color,
            service_status.level,
            theme,
        ),
        tooltip,
    )
}

fn create_circle_icon(
    text: &str,
    percentage: f64,
    color: Rgb,
    service_status: ServiceStatusLevel,
    theme: TrayTheme,
) -> HICON {
    const SIZE: i32 = 64;
    unsafe {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: SIZE,
                biHeight: -SIZE,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = null_mut();
        let Ok(color_bitmap) = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)
        else {
            return HICON::default();
        };
        if bits.is_null() {
            let _ = DeleteObject(color_bitmap.into());
            return HICON::default();
        }
        let pixels = std::slice::from_raw_parts_mut(bits as *mut u32, (SIZE * SIZE) as usize);
        render_circle_pixels(pixels, SIZE, percentage, color, service_status, theme);

        let dc = CreateCompatibleDC(None);
        let old_bitmap = SelectObject(dc, color_bitmap.into());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, colorref(theme.text()));
        let font_height = if text.len() >= 3 { -24 } else { -31 };
        let font = CreateFontW(
            font_height,
            0,
            0,
            0,
            FW_HEAVY.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            DEFAULT_PITCH.0 as u32,
            w!("Segoe UI"),
        );
        let old_font = SelectObject(dc, font.into());
        let mut text_wide = text.encode_utf16().collect::<Vec<_>>();
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: SIZE,
            bottom: SIZE,
        };
        DrawTextW(
            dc,
            &mut text_wide,
            &mut rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        SelectObject(dc, old_font);
        SelectObject(dc, old_bitmap);
        let pixels = std::slice::from_raw_parts_mut(bits as *mut u32, (SIZE * SIZE) as usize);
        for pixel in pixels {
            if *pixel & 0x00ff_ffff != 0 && *pixel & 0xff00_0000 == 0 {
                *pixel |= 0xff00_0000;
            }
        }
        let _ = DeleteObject(font.into());
        let _ = DeleteDC(dc);

        let mask = CreateBitmap(SIZE, SIZE, 1, 1, None);
        let icon_info = ICONINFO {
            fIcon: TRUE,
            hbmColor: color_bitmap,
            hbmMask: mask,
            ..Default::default()
        };
        let icon = CreateIconIndirect(&icon_info).unwrap_or_default();
        let _ = DeleteObject(color_bitmap.into());
        let _ = DeleteObject(mask.into());
        icon
    }
}

fn render_circle_pixels(
    pixels: &mut [u32],
    size: i32,
    percentage: f64,
    color: Rgb,
    service_status: ServiceStatusLevel,
    theme: TrayTheme,
) {
    let center = (size as f64 - 1.0) / 2.0;
    let ring_outer = size as f64 * 0.50;
    let ring_inner = size as f64 * 0.37;
    let glow_inner = size as f64 * 0.14;
    let fill_angle = percentage.clamp(0.0, 100.0) / 100.0 * std::f64::consts::TAU;
    let glow = status_inner_glow(service_status);
    for y in 0..size {
        for x in 0..size {
            let dx = x as f64 - center;
            let dy = y as f64 - center;
            let distance = (dx * dx + dy * dy).sqrt();
            let pixel = if distance <= ring_inner {
                let background = glow.map_or(theme.background(), |(glow_color, strength)| {
                    if distance <= glow_inner {
                        theme.background()
                    } else {
                        let progress = (distance - glow_inner) / (ring_inner - glow_inner);
                        blend(
                            theme.background(),
                            glow_color,
                            strength * progress.powf(1.35),
                        )
                    }
                });
                bgra(background)
            } else if distance <= ring_outer {
                let angle = dx.atan2(-dy).rem_euclid(std::f64::consts::TAU);
                bgra(if angle <= fill_angle {
                    color
                } else {
                    theme.track()
                })
            } else {
                0
            };
            pixels[(y * size + x) as usize] = pixel;
        }
    }
}

fn status_inner_glow(level: ServiceStatusLevel) -> Option<(Rgb, f64)> {
    match level {
        ServiceStatusLevel::PartialOutage | ServiceStatusLevel::MajorOutage => {
            Some((palette::service_status_color(level), 0.5))
        }
        ServiceStatusLevel::Operational
        | ServiceStatusLevel::Degraded
        | ServiceStatusLevel::Maintenance
        | ServiceStatusLevel::Unavailable => None,
    }
}

unsafe fn create_dashboard(owner: HWND) -> Option<HWND> {
    let module = unsafe { GetModuleHandleW(None) }.ok()?;
    let shared = &window_state(owner)?.shared;
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            DASHBOARD_CLASS,
            w!("Quota Tray"),
            WS_POPUP | WS_BORDER,
            0,
            0,
            0,
            0,
            Some(owner),
            None,
            Some(HINSTANCE(module.0)),
            Some((shared as *const Arc<SharedState>).cast()),
        )
    }
    .ok()?;
    let corners = DWMWCP_ROUND;
    unsafe {
        // Windows 11 rounds the popup; older versions ignore the request.
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corners as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
            size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
    }
    Some(hwnd)
}

unsafe fn toggle_dashboard(owner: HWND, state: &SharedState) {
    let dashboard = match state.dashboard_window() {
        Some(dashboard) => dashboard,
        None => {
            let Some(created) = (unsafe { create_dashboard(owner) }) else {
                return;
            };
            state.set_dashboard_window(created);
            created
        }
    };
    if unsafe { IsWindowVisible(dashboard).as_bool() } {
        unsafe {
            let _ = ShowWindow(dashboard, SW_HIDE);
            if let Some(window) = window_state(dashboard) {
                window.animation.borrow_mut().reset(dashboard);
            }
        };
        return;
    }

    let mut cursor = POINT::default();
    unsafe { GetCursorPos(&mut cursor).ok() };
    let monitor = unsafe { MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST) };
    let mut monitor_info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let mut dpi = 96u32;
    let mut dpi_y = 96u32;
    unsafe {
        let _ = GetMonitorInfoW(monitor, &mut monitor_info);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
    };
    let layout = Layout {
        scale: dpi.max(96) as f32 / 96.0,
        theme: state.tray_theme(),
    };
    let metrics = DashboardMetrics::from_state(state);
    let width = layout.px(DASHBOARD_WIDTH);
    let height = layout.px(metrics.height);
    let x = (cursor.x - width / 2)
        .max(monitor_info.rcWork.left)
        .min(monitor_info.rcWork.right - width);
    let y = (cursor.y - height - layout.px(8))
        .max(monitor_info.rcWork.top)
        .min(monitor_info.rcWork.bottom - height);
    unsafe {
        SetWindowPos(
            dashboard,
            Some(HWND_TOPMOST),
            x,
            y,
            width,
            height,
            SWP_SHOWWINDOW,
        )
        .ok();
        let _ = SetForegroundWindow(dashboard);
        let _ = InvalidateRect(Some(dashboard), None, false);
    }
    state.request_antigravity_on_open();
}

unsafe fn resize_dashboard_to_content(hwnd: HWND, state: &SharedState) {
    if !unsafe { IsWindowVisible(hwnd).as_bool() } {
        return;
    }
    let layout = layout_for_window(hwnd);
    let width = layout.px(DASHBOARD_WIDTH);
    let height = layout.px(DashboardMetrics::from_state(state).height);
    let mut current = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut current) }.is_err() {
        return;
    }
    if current.right - current.left == width && current.bottom - current.top == height {
        return;
    }
    unsafe {
        SetWindowPos(
            hwnd,
            None,
            current.left,
            current.bottom - height,
            width,
            height,
            SWP_NOACTIVATE | SWP_NOZORDER,
        )
        .ok();
    }
}

/// Where the next usage bar sits in the pulse sequence and whether any bar is
/// still drawing.
struct PulseCursor {
    clock: Option<PulseClock>,
    next_bar: usize,
    animating: bool,
}

unsafe fn paint_dashboard(hwnd: HWND, state: &SharedState) {
    let mut paint = PAINTSTRUCT::default();
    let dc = unsafe { BeginPaint(hwnd, &mut paint) };
    let mut client = RECT::default();
    unsafe { GetClientRect(hwnd, &mut client).ok() };
    let width = (client.right - client.left).max(1);
    let height = (client.bottom - client.top).max(1);
    // Draw into an off-screen bitmap so the animation never flickers.
    let buffer = unsafe { CreateCompatibleDC(Some(dc)) };
    let bitmap = unsafe { CreateCompatibleBitmap(dc, width, height) };
    let previous = unsafe { SelectObject(buffer, bitmap.into()) };
    let animating = render_dashboard(buffer, client, hwnd, state);
    unsafe {
        let _ = BitBlt(dc, 0, 0, width, height, Some(buffer), 0, 0, SRCCOPY);
        SelectObject(buffer, previous);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(buffer);
        let _ = EndPaint(hwnd, &paint);
    }
    if let Some(window) = window_state(hwnd) {
        window.animation.borrow_mut().finish_frame(hwnd, animating);
    }
}

/// Paints the whole dashboard; returns whether anything on it is still moving.
fn render_dashboard(dc: HDC, client: RECT, hwnd: HWND, state: &SharedState) -> bool {
    let layout = layout_for_window(hwnd);
    let metrics = DashboardMetrics::from_state(state);
    let view = window_state(hwnd)
        .map(|window| window.view.get())
        .unwrap_or_default();
    let mut targets = vec![(Target::Refresh, metrics.refresh_rect(layout))];
    fill_rect(dc, client, layout.colors().background);
    unsafe { SetBkMode(dc, TRANSPARENT) };

    draw_text(
        dc,
        layout,
        layout.rect(CONTENT_LEFT, 16, 200, 44),
        "Usage",
        Font::semibold(17),
        layout.colors().text,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
    );
    let refreshing = state.refreshing.load(Ordering::Relaxed);
    let colors = layout.colors();
    let refresh_rect = metrics.refresh_rect(layout);
    let refresh_hovered = view.hover == Some(Target::Refresh);
    if refresh_hovered {
        // A soft halo: the icon repeated around itself in a faint tint.
        let halo = blend(colors.background, colors.text, 0.22);
        for (dx, dy) in [
            (-1, 0),
            (1, 0),
            (0, -1),
            (0, 1),
            (-1, -1),
            (1, 1),
            (-1, 1),
            (1, -1),
        ] {
            let mut rect = refresh_rect;
            rect.left += layout.px(dx);
            rect.right += layout.px(dx);
            rect.top += layout.px(dy);
            rect.bottom += layout.px(dy);
            draw_text(
                dc,
                layout,
                rect,
                REFRESH_ICON,
                Font::icon(13),
                halo,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        }
    }
    draw_text(
        dc,
        layout,
        refresh_rect,
        REFRESH_ICON,
        Font::icon(13),
        if refreshing {
            colors.off_text
        } else if refresh_hovered {
            colors.text
        } else {
            colors.muted_text
        },
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );

    let clocks = window_state(hwnd)
        .map(|window| window.animation.borrow().frames())
        .unwrap_or_default();
    let mut cursors: Vec<_> = clocks
        .into_iter()
        .map(|clock| PulseCursor {
            clock: Some(clock),
            next_bar: 0,
            animating: false,
        })
        .collect();
    let mut idle = PulseCursor {
        clock: None,
        next_bar: 0,
        animating: false,
    };
    let mut options_moving = false;
    for provider in Provider::ALL {
        if !state.is_provider_visible(provider) {
            continue;
        }
        let bit = 1 << provider.index();
        let cursor = cursors
            .iter_mut()
            .find(|cursor| cursor.clock.is_some_and(|clock| clock.scope & bit != 0))
            .unwrap_or(&mut idle);
        let options = window_state(hwnd)
            .map(|window| window.animation.borrow().options_frame(provider))
            .unwrap_or_default();
        options_moving |= options.moving;
        paint_provider(
            dc,
            state.snapshot(provider),
            state.service_status(provider),
            state.is_auto_refresh(provider),
            state.tray_window_choice(provider),
            options,
            metrics.provider_top(provider),
            layout,
            view,
            cursor,
            &mut targets,
        );
    }

    for provider in Provider::ALL {
        targets.push((
            Target::Chip(provider),
            metrics.provider_toggle_rect(provider, layout),
        ));
        draw_chip(
            dc,
            layout,
            metrics.provider_toggle_rect(provider, layout),
            provider,
            state.is_provider_visible(provider),
            view.hover == Some(Target::Chip(provider)),
        );
    }
    for (target, rect, label) in metrics.footer_links(dc, layout) {
        targets.push((target, rect));
        let colors = layout.colors();
        let hovered = view.hover == Some(target);
        if hovered {
            draw_hover_frame(dc, rect, layout.px(6), colors.button, colors.text);
        }
        draw_text(
            dc,
            layout,
            rect,
            label,
            Font::regular(11),
            if hovered {
                colors.text
            } else {
                colors.muted_text
            },
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
    }
    if let Some(window) = window_state(hwnd) {
        let previous = window.targets.replace(targets);
        // Hover follows mouse input only, so drop it when its element moved
        // or vanished; the next mouse move finds the new one.
        if let Some(hover) = view.hover {
            let rect_of = |targets: &[(Target, RECT)]| {
                targets
                    .iter()
                    .find(|(target, _)| *target == hover)
                    .map(|(_, rect)| *rect)
            };
            if rect_of(&previous) != rect_of(&window.targets.borrow()) {
                set_hover(hwnd, window, None);
            }
        }
    }
    options_moving || cursors.iter().any(|cursor| cursor.animating)
}

/// Paints one provider card and adds its clickable areas to `targets`.
#[allow(clippy::too_many_arguments)]
fn paint_provider(
    dc: HDC,
    snapshot: ProviderSnapshot,
    service_status: ServiceStatus,
    auto_refresh: bool,
    tray_window: TrayWindow,
    options: OptionsFrame,
    top: i32,
    layout: Layout,
    view: View,
    cursor: &mut PulseCursor,
    targets: &mut Vec<(Target, RECT)>,
) {
    let now = now_unix();
    let card = CardLayout::new(&snapshot);
    let provider = snapshot.provider;
    let mut window_index = 0;
    let card_bottom = top + card.height - CARD_GAP;
    fill_round_rect(
        dc,
        layout.rect(CONTENT_LEFT, top, CONTENT_RIGHT, card_bottom),
        layout.px(CARD_RADIUS),
        layout.colors().card,
    );

    let header_top = top + CARD_PAD_TOP;
    let header_rect = |left: i32, right: i32| {
        layout.rect(left, header_top, right, header_top + CARD_HEADER_HEIGHT - 8)
    };
    let name_width = measure_text(dc, layout, snapshot.provider.name(), Font::bold(14));
    draw_text(
        dc,
        layout,
        header_rect(CARD_LEFT, CARD_LEFT + name_width + 4),
        snapshot.provider.name(),
        Font::bold(14),
        layout.colors().text,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
    );
    if snapshot.provider.has_status_page() {
        let dot_left = CARD_LEFT + name_width + 8;
        let dot_top = header_top + (CARD_HEADER_HEIGHT - 8) / 2 - 3;
        fill_ellipse(
            dc,
            layout.rect(dot_left, dot_top, dot_left + 6, dot_top + 6),
            layout
                .theme
                .dashboard_usage_color(palette::service_status_color(service_status.level)),
        );
        draw_text(
            dc,
            layout,
            header_rect(dot_left + 11, 228),
            service_status.label(),
            Font::regular(11),
            layout.colors().muted_text,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
    }
    if !snapshot.shows_history_row() && options.shown < 1.0 {
        draw_text(
            dc,
            layout,
            header_rect(228, OPTIONS_RIGHT),
            &snapshot.freshness_label(now),
            Font::regular(11),
            blend(
                layout.colors().dim_text,
                layout.colors().card,
                options.shown,
            ),
            DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
        );
    }
    if options.shown > 0.0 {
        let tray_rect = header_rect(
            OPTIONS_RIGHT - TRAY_WINDOW_OPTION_WIDTH - AUTO_REFRESH_OPTION_WIDTH,
            OPTIONS_RIGHT,
        );
        paint_options(
            dc,
            layout,
            tray_rect,
            provider,
            auto_refresh,
            tray_window,
            options,
            view.hover,
            targets,
        );
    }
    let options_rect = header_rect(CARD_RIGHT - 18, CARD_RIGHT);
    targets.push((Target::Options(provider), options_rect));
    let colors = layout.colors();
    draw_text(
        dc,
        layout,
        options_rect,
        OPTIONS_ICON,
        Font::icon(16),
        if view.hover == Some(Target::Options(provider)) && !options.open {
            colors.text
        } else {
            blend(colors.soft_text, colors.off_text, options.shown)
        },
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );

    for row in card.rows {
        let row_top = top + row.top;
        match row.content {
            CardRow::History => draw_text(
                dc,
                layout,
                layout.rect(CARD_LEFT, row_top, CARD_RIGHT, row_top + HISTORY_ROW_HEIGHT),
                &snapshot.freshness_label(now),
                Font::regular(11),
                layout.colors().dim_text,
                DT_LEFT | DT_SINGLELINE,
            ),
            CardRow::Window(window) => {
                paint_window_row(
                    dc,
                    provider,
                    window,
                    window_index,
                    row_top,
                    layout,
                    view,
                    cursor,
                );
                let (percent_rect, reset_rect) = value_rects(layout, row_top);
                targets.push((Target::Percent(provider, window_index), percent_rect));
                targets.push((Target::ResetTime(provider, window_index), reset_rect));
                window_index += 1;
            }
            CardRow::Models(windows) => {
                paint_model_pills(dc, snapshot.provider, windows, row_top, layout)
            }
            CardRow::ExtraUsage(budget) => paint_extra_usage(dc, budget, row_top, layout),
            CardRow::Resets => {
                let label = reset_label(&snapshot);
                let rect = reset_rect(dc, layout, row_top, &label);
                let colors = layout.colors();
                // An open chooser greys out its Reset, which ignores clicks.
                let open = resets::is_open(provider);
                if !open {
                    targets.push((Target::Reset(provider), rect));
                }
                let color = if !open && view.hover == Some(Target::Reset(provider)) {
                    draw_hover_frame(
                        dc,
                        rect,
                        layout.px(8),
                        colors.card,
                        provider_accent(provider, layout),
                    );
                    colors.text
                } else {
                    stroke_round_rect(dc, rect, layout.px(8), colors.button_border);
                    if open {
                        colors.off_text
                    } else {
                        colors.dim_text
                    }
                };
                draw_text(
                    dc,
                    layout,
                    rect,
                    &label,
                    Font::regular(11),
                    color,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            }
            CardRow::Message => draw_text(
                dc,
                layout,
                layout.rect(
                    CARD_LEFT,
                    row_top + 4,
                    CARD_RIGHT,
                    row_top + MESSAGE_ROW_HEIGHT,
                ),
                if auto_refresh {
                    "Waiting for usage..."
                } else {
                    "Auto refresh is off. Use the refresh button to update."
                },
                Font::regular(12),
                layout.colors().muted_text,
                DT_LEFT | DT_WORDBREAK,
            ),
            CardRow::Error(error) => draw_text(
                dc,
                layout,
                layout.rect(CARD_LEFT, row_top, CARD_RIGHT, row_top + ERROR_ROW_HEIGHT),
                error,
                Font::regular(11),
                layout.colors().muted_text,
                DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
            ),
            CardRow::RateLimited => draw_text(
                dc,
                layout,
                layout.rect(CARD_LEFT, row_top, CARD_RIGHT, row_top + ERROR_ROW_HEIGHT),
                &snapshot.retry_label(now).unwrap_or_default(),
                Font::regular(11),
                layout.colors().muted_text,
                DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
            ),
        }
    }
}

/// A usage window: label, the usage bar with the elapsed-time bar beneath it,
/// the percentage, and the reset time. The last two toggle on click.
#[allow(clippy::too_many_arguments)]
fn paint_window_row(
    dc: HDC,
    provider: Provider,
    window: &UsageWindow,
    index: usize,
    top: i32,
    layout: Layout,
    view: View,
    cursor: &mut PulseCursor,
) {
    let now = now_unix();
    let colors = layout.colors();
    let applicable = window.is_applicable(now);
    let percentage = if applicable { window.used_percent } else { 0.0 };
    let label = if applicable {
        window.label.as_str()
    } else {
        "Expired window"
    };
    let color = layout
        .theme
        .dashboard_usage_color(palette::usage_level_color(provider, percentage));
    draw_text(
        dc,
        layout,
        layout.rect(CARD_LEFT, top + 4, BARS_RIGHT, top + 20),
        label,
        Font::regular(12),
        colors.text,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
    );
    let track = layout.rect(CARD_LEFT, top + 25, BARS_RIGHT, top + 30);
    let fill_end = paint_meter(dc, track, percentage, color, colors.card);
    if let Some(elapsed) = window.elapsed_percent(now).filter(|_| applicable) {
        let elapsed_track = layout.rect(CARD_LEFT, top + 34, BARS_RIGHT, top + 36);
        paint_meter(
            dc,
            elapsed_track,
            elapsed,
            blend(colors.card, colors.elapsed, 0.5),
            colors.card,
        );
    }
    if view.time_percent {
        draw_text(
            dc,
            layout,
            layout.rect(BARS_RIGHT, top + 4, PERCENT_RIGHT, top + 16),
            "elapsed",
            Font::regular(9),
            colors.dim_text,
            DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
        );
    }
    let (percent, reset) = window_values(window, view, now);
    let (percent_rect, reset_rect) = value_rects(layout, top);
    let accent = provider_accent(provider, layout);
    // Hovered values light up in a tint of the provider's color.
    let lit = blend(colors.text, accent, 0.7);
    let percent_hovered = view.hover == Some(Target::Percent(provider, index));
    let reset_hovered = view.hover == Some(Target::ResetTime(provider, index));
    draw_text(
        dc,
        layout,
        percent_rect,
        &percent,
        Font::bold(13),
        if percent_hovered {
            lit
        } else if view.time_percent {
            colors.elapsed
        } else {
            colors.text
        },
        DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
    );
    // One pixel lower so the smaller text shares the percentage's baseline.
    let mut reset_text = reset_rect;
    reset_text.top += layout.px(1);
    reset_text.bottom += layout.px(1);
    draw_text(
        dc,
        layout,
        reset_text,
        &reset,
        Font::regular(11),
        if reset_hovered { lit } else { colors.dim_text },
        DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
    );
    paint_trace(dc, track, fill_end, color, layout, cursor);
}

/// The percentage and reset time a usage window row shows in `view`.
fn window_values(window: &UsageWindow, view: View, now: i64) -> (String, String) {
    let applicable = window.is_applicable(now);
    let percent = if view.time_percent {
        window
            .elapsed_percent(now)
            .filter(|_| applicable)
            .map_or_else(|| "–".to_string(), |elapsed| format!("{elapsed:.0}%"))
    } else {
        format!("{:.0}%", if applicable { window.used_percent } else { 0.0 })
    };
    let reset = match window.resets_at_unix {
        None => "no reset".to_string(),
        Some(reset) if view.reset_dates => {
            short_local_date(reset).unwrap_or_else(|| countdown_text(window, now))
        }
        Some(_) => countdown_text(window, now),
    };
    (percent, reset)
}

/// The clickable percentage and reset-time columns of a usage window row.
/// They are fixed, so a click lands on what was painted even after the
/// text changes width.
fn value_rects(layout: Layout, top: i32) -> (RECT, RECT) {
    (
        layout.rect(BARS_RIGHT + 6, top + 16, PERCENT_RIGHT, top + 36),
        layout.rect(RESET_LEFT, top + 16, CARD_RIGHT, top + 36),
    )
}

fn countdown_text(window: &UsageWindow, now: i64) -> String {
    let countdown = format_countdown(window.resets_at_unix, now);
    match countdown.strip_prefix("resets in ") {
        Some(remaining) => remaining.to_string(),
        None => countdown,
    }
}

/// Formats a reset time as local `yy-mm-dd hh:mm`.
fn short_local_date(unix: i64) -> Option<String> {
    let local = resets::local_time(unix)?;
    Some(format!(
        "{:02}-{:02}-{:02} {:02}:{:02}",
        local.wYear % 100,
        local.wMonth,
        local.wDay,
        local.wHour,
        local.wMinute
    ))
}

/// Fills a bar and returns the device-pixel x where the fill ends.
fn paint_meter(dc: HDC, track: RECT, percentage: f64, color: Rgb, surface: Rgb) -> i32 {
    fill_rect(dc, track, blend(surface, color, 0.2));
    let mut fill = track;
    fill.right = fill.left + ((fill.right - fill.left) as f64 * percentage / 100.0).round() as i32;
    if fill.right > fill.left {
        fill_rect(dc, fill, color);
    }
    fill.right
}

/// Draws this bar's part of the refresh trace and advances the pulse cursor.
fn paint_trace(
    dc: HDC,
    track: RECT,
    fill_end: i32,
    color: Rgb,
    layout: Layout,
    cursor: &mut PulseCursor,
) {
    let index = cursor.next_bar;
    cursor.next_bar += 1;
    let Some(clock) = cursor.clock else {
        return;
    };
    let scale = f64::from(layout.scale);
    let width = f64::from(track.right - track.left) / scale;
    let trace = Trace::build(
        width,
        f64::from(fill_end - track.left) / scale,
        clock.seed,
        index,
    );
    let local_ms = clock.elapsed_ms - index as f64 * pulse::STAGGER_MS;
    if local_ms < 0.0 {
        cursor.animating = true;
        return;
    }
    let Some(frame) = Frame::at(&trace, local_ms) else {
        return;
    };
    cursor.animating = true;
    let center_y = f64::from(track.top + track.bottom) / 2.0;
    let to_device = |points: &[(f64, f64)]| {
        points
            .iter()
            .map(|(x, y)| POINT {
                x: (f64::from(track.left) + x * scale).round() as i32,
                y: (center_y + y * scale).round() as i32,
            })
            .collect::<Vec<_>>()
    };
    draw_polyline(
        dc,
        &to_device(&frame.trail),
        blend(layout.colors().card, color, 0.55 * frame.trail_opacity),
        1,
    );
    draw_polyline(
        dc,
        &to_device(&frame.head),
        layout.colors().trace_head,
        ((1.5 * scale) as i32).max(1),
    );
}

fn paint_model_pills(
    dc: HDC,
    provider: Provider,
    windows: &[UsageWindow],
    top: i32,
    layout: Layout,
) {
    let now = now_unix();
    let mut left = CARD_LEFT;
    for window in windows {
        let applicable = window.is_applicable(now);
        let percentage = if applicable { window.used_percent } else { 0.0 };
        let text = format!("{} · {:.0}%", window.label, percentage);
        let width = measure_text(dc, layout, &text, Font::regular(11)) + 16;
        let right = (left + width).min(CARD_RIGHT);
        if right - left < 24 {
            break;
        }
        let pill = layout.rect(left, top + 2, right, top + 26);
        fill_round_rect(dc, pill, layout.px(6), layout.colors().pill);
        draw_text(
            dc,
            layout,
            layout.rect(left, top + 2, right, top + 24),
            &text,
            Font::regular(11),
            layout.colors().soft_text,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        let color = layout
            .theme
            .dashboard_usage_color(palette::usage_level_color(provider, percentage));
        paint_meter(
            dc,
            layout.rect(left + 4, top + 24, right - 4, top + 26),
            percentage,
            color,
            layout.colors().pill,
        );
        left = right + 6;
    }
}

fn paint_extra_usage(dc: HDC, budget: &ExtraUsageBudget, top: i32, layout: Layout) {
    fill_rect(
        dc,
        layout.rect(CARD_LEFT, top + 2, CARD_RIGHT, top + 3),
        layout.colors().card_rule,
    );
    let text_rect = |left: i32, right: i32| layout.rect(left, top + 9, right, top + 27);
    draw_text(
        dc,
        layout,
        text_rect(CARD_LEFT, 180),
        "Extra usage",
        Font::regular(11),
        layout.colors().dim_text,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
    );
    let (amount, suffix) = match budget.remaining_minor().zip(budget.limit_minor) {
        Some((remaining, limit)) => (
            budget.format_amount(remaining),
            format!(" left of {}", budget.format_amount(limit)),
        ),
        None => (
            budget.format_amount(budget.used_minor),
            " spent · no cap".to_string(),
        ),
    };
    let suffix_width = measure_text(dc, layout, &suffix, Font::regular(11));
    draw_text(
        dc,
        layout,
        text_rect(180, CARD_RIGHT),
        &suffix,
        Font::regular(11),
        layout.colors().dim_text,
        DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
    );
    draw_text(
        dc,
        layout,
        text_rect(180, CARD_RIGHT - suffix_width),
        &amount,
        Font::semibold(11),
        layout.colors().text,
        DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
    );
}

/// A provider's show/hide chip; struck through while hidden.
fn draw_chip(dc: HDC, layout: Layout, rect: RECT, provider: Provider, on: bool, hovered: bool) {
    let colors = layout.colors();
    let radius = rect.bottom - rect.top;
    if hovered {
        let accent = if on {
            provider_accent(provider, layout)
        } else {
            colors.off_text
        };
        draw_hover_frame(dc, rect, radius, colors.chip, accent);
    } else {
        fill_round_rect(dc, rect, radius, colors.chip);
    }
    let font = Font::regular(11);
    draw_text(
        dc,
        layout,
        rect,
        provider.name(),
        if on { font } else { font.strikeout() },
        match (on, hovered) {
            (_, true) => colors.text,
            (true, false) => colors.soft_text,
            (false, false) => colors.off_text,
        },
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );
}

/// Paints a card's options on a pill that slides out of the options button,
/// and adds them to `targets` once it is fully out.
#[allow(clippy::too_many_arguments)]
fn paint_options(
    dc: HDC,
    layout: Layout,
    tray: RECT,
    provider: Provider,
    auto_refresh: bool,
    tray_window: TrayWindow,
    options: OptionsFrame,
    hover: Option<Target>,
    targets: &mut Vec<(Target, RECT)>,
) {
    let colors = layout.colors();
    let accent = provider_accent(provider, layout);
    let radius = tray.bottom - tray.top;
    let hidden = (f64::from(tray.right - tray.left) * (1.0 - options.shown)).round() as i32;
    let pill = RECT {
        left: tray.left + hidden,
        ..tray
    };
    // Both fade in from the card while the pill slides out.
    let fill = blend(colors.card, colors.pill, options.shown);
    let border = blend(colors.card, colors.button_border, options.shown);
    fill_round_rect(dc, pill, radius, fill);
    let saved = unsafe { SaveDC(dc) };
    unsafe {
        let shape = CreateRoundRectRgn(
            pill.left,
            pill.top,
            pill.right + 1,
            pill.bottom + 1,
            radius,
            radius,
        );
        SelectClipRgn(dc, Some(shape));
        let _ = DeleteObject(shape.into());
    }

    let split = tray.left + layout.px(TRAY_WINDOW_OPTION_WIDTH);
    for (target, left, right) in [
        (Target::TrayWindow(provider), tray.left, split),
        (Target::AutoRefresh(provider), split, tray.right),
    ] {
        let rect = RECT {
            left: left + hidden,
            right: right + hidden,
            ..tray
        };
        if options.open && hover == Some(target) {
            fill_round_rect(dc, rect, radius, blend(fill, colors.text, 0.16));
        }
        if target == Target::AutoRefresh(provider) {
            let color = if auto_refresh {
                accent
            } else {
                colors.off_text
            };
            draw_auto_refresh_icon(
                dc,
                layout,
                rect,
                auto_refresh,
                blend(fill, color, options.shown),
            );
        } else {
            draw_text(
                dc,
                layout,
                rect,
                tray_window.label(),
                Font::bold(11),
                blend(fill, accent, options.shown),
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        }
        if options.open && !options.moving {
            targets.push((
                target,
                RECT {
                    left,
                    right,
                    ..tray
                },
            ));
        }
    }
    unsafe {
        let _ = RestoreDC(dc, saved);
    }
    stroke_round_rect(dc, pill, radius, border);
}

/// The sync glyph, with a slash through it while auto refresh is off.
fn draw_auto_refresh_icon(dc: HDC, layout: Layout, rect: RECT, on: bool, color: Rgb) {
    draw_text(
        dc,
        layout,
        rect,
        AUTO_REFRESH_ICON,
        Font::icon(12),
        color,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );
    if !on {
        let center_x = (rect.left + rect.right) / 2;
        let center_y = (rect.top + rect.bottom) / 2;
        let half = layout.px(7);
        draw_polyline(
            dc,
            &[
                POINT {
                    x: center_x - half,
                    y: center_y + half,
                },
                POINT {
                    x: center_x + half,
                    y: center_y - half,
                },
            ],
            color,
            layout.px(2),
        );
    }
}

/// The provider's own color, used for hover highlights on its elements.
fn provider_accent(provider: Provider, layout: Layout) -> Rgb {
    layout
        .theme
        .dashboard_usage_color(palette::usage_level_color(provider, 0.0))
}

/// Finds the clickable element painted under a client-area point.
fn hit_test(hwnd: HWND, x: i32, y: i32) -> Option<Target> {
    window_state(hwnd)?
        .targets
        .borrow()
        .iter()
        .find(|(_, rect)| point_in_rect(x, y, *rect))
        .map(|(target, _)| *target)
}

fn set_hover(hwnd: HWND, window: &WindowState, hover: Option<Target>) {
    let mut view = window.view.get();
    if view.hover != hover {
        view.hover = hover;
        window.view.set(view);
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        };
    }
}

/// Shows the hand cursor over a clickable element, otherwise the arrow.
fn set_cursor(clickable: bool) {
    if let Ok(cursor) = unsafe { LoadCursorW(None, if clickable { IDC_HAND } else { IDC_ARROW }) } {
        unsafe { SetCursor(Some(cursor)) };
    }
}

fn client_point(lparam: LPARAM) -> (i32, i32) {
    ((lparam.0 as i16) as i32, ((lparam.0 >> 16) as i16) as i32)
}

fn layout_for_window(hwnd: HWND) -> Layout {
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    Layout {
        scale: dpi as f32 / 96.0,
        theme: state_from_window(hwnd)
            .map(SharedState::tray_theme)
            .unwrap_or_default(),
    }
}

fn point_in_rect(x: i32, y: i32, rect: RECT) -> bool {
    x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom
}

fn copy_wide_fixed<const N: usize>(value: &str, target: &mut [u16; N]) {
    for (destination, source) in target.iter_mut().zip(value.encode_utf16().chain(Some(0))) {
        *destination = source;
    }
}

fn reset_label(snapshot: &ProviderSnapshot) -> String {
    match snapshot.reset_credits.as_ref() {
        Some(credits) if snapshot.error.is_none() => {
            format!("Reset ×{}", credits.available_count)
        }
        _ => "Reset".into(),
    }
}

/// The Reset button's outline, which is also its click target. It is sized
/// to `label` so the border hugs the text, and raised 2px so its gaps to the
/// card header and the next row match.
fn reset_rect(dc: HDC, layout: Layout, row_top: i32, label: &str) -> RECT {
    let width = measure_text(dc, layout, label, Font::regular(11)) + 2 * RESET_PAD_X;
    let top = row_top - 2;
    layout.rect(CARD_LEFT, top, CARD_LEFT + width, top + RESET_BUTTON_HEIGHT)
}

/// Opens a standalone visual preview without starting providers or redeeming credits.
pub fn preview_resets() -> Result<(), String> {
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }.ok();
    resets::preview()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_errors_take_one_row() {
        let mut snapshot = ProviderSnapshot::empty(Provider::Claude);
        snapshot.record_error("Missing login. ".repeat(100));
        let card_chrome = CARD_PAD_TOP + CARD_HEADER_HEIGHT + CARD_PAD_BOTTOM + CARD_GAP;
        assert_eq!(
            CardLayout::new(&snapshot).height,
            card_chrome + ERROR_ROW_HEIGHT
        );
        snapshot.session = Some(UsageWindow::new("Session", 10.0, None));
        assert_eq!(
            CardLayout::new(&snapshot).height,
            card_chrome + WINDOW_ROW_HEIGHT + ERROR_ROW_HEIGHT
        );
    }

    #[test]
    fn model_usage_windows_share_one_row_of_pills() {
        let mut snapshot = ProviderSnapshot::empty(Provider::Claude);
        snapshot.session = Some(UsageWindow::new("Session", 10.0, None));
        snapshot.weekly = Some(UsageWindow::new("Weekly", 20.0, None));
        let without_model_window = CardLayout::new(&snapshot).height;

        snapshot
            .model_windows
            .push(UsageWindow::new("Fable 5", 30.0, None));
        assert_eq!(
            CardLayout::new(&snapshot).height,
            without_model_window + MODEL_ROW_HEIGHT
        );

        snapshot
            .model_windows
            .push(UsageWindow::new("Sonnet", 30.0, None));
        assert_eq!(
            CardLayout::new(&snapshot).height,
            without_model_window + MODEL_ROW_HEIGHT
        );
    }

    #[test]
    fn operational_icons_keep_the_original_background() {
        let mut pixels = vec![0; 64 * 64];
        render_circle_pixels(
            &mut pixels,
            64,
            50.0,
            Rgb(255, 255, 255),
            ServiceStatusLevel::Operational,
            TrayTheme::Dark,
        );

        assert_eq!(pixels[32 * 64 + 54], bgra(palette::BACKGROUND));
    }

    #[test]
    fn light_tray_uses_light_background_and_track_without_changing_ring_or_transparency() {
        let theme = TrayTheme::Light;
        let color = theme.usage_color(palette::usage_level_color(Provider::Codex, 0.0));
        for status in [
            ServiceStatusLevel::Operational,
            ServiceStatusLevel::MajorOutage,
        ] {
            let mut pixels = vec![0; 64 * 64];
            render_circle_pixels(&mut pixels, 64, 50.0, color, status, theme);
            assert_eq!(pixels[32 * 64 + 32], bgra(theme.background()));
            assert_eq!(pixels[32 * 64 + 58], bgra(color));
            assert_eq!(pixels[32 * 64 + 5], bgra(theme.track()));
            assert_eq!(pixels[0], 0);
        }
    }

    #[test]
    fn outage_glow_stays_inside_the_usage_ring_and_away_from_text() {
        let mut pixels = vec![0; 64 * 64];
        render_circle_pixels(
            &mut pixels,
            64,
            50.0,
            Rgb(255, 255, 255),
            ServiceStatusLevel::PartialOutage,
            TrayTheme::Dark,
        );

        assert_eq!(pixels[32 * 64 + 32], bgra(palette::BACKGROUND));
        assert_ne!(pixels[32 * 64 + 46], bgra(palette::BACKGROUND));
        assert_ne!(pixels[32 * 64 + 54], bgra(palette::BACKGROUND));
        assert_eq!(pixels[0], 0);
    }

    #[test]
    fn partial_and_major_outage_glows_differ_by_color_not_strength() {
        let mut partial = vec![0; 64 * 64];
        let mut major = vec![0; 64 * 64];
        render_circle_pixels(
            &mut partial,
            64,
            50.0,
            Rgb(255, 255, 255),
            ServiceStatusLevel::PartialOutage,
            TrayTheme::Dark,
        );
        render_circle_pixels(
            &mut major,
            64,
            50.0,
            Rgb(255, 255, 255),
            ServiceStatusLevel::MajorOutage,
            TrayTheme::Dark,
        );

        assert_ne!(major[32 * 64 + 54], partial[32 * 64 + 54]);
        assert_eq!(
            status_inner_glow(ServiceStatusLevel::PartialOutage),
            Some((
                palette::service_status_color(ServiceStatusLevel::PartialOutage),
                0.5
            ))
        );
        assert_eq!(
            status_inner_glow(ServiceStatusLevel::MajorOutage),
            Some((
                palette::service_status_color(ServiceStatusLevel::MajorOutage),
                0.5
            ))
        );
    }

    #[test]
    fn degraded_and_maintenance_have_no_inner_glow() {
        for status in [
            ServiceStatusLevel::Degraded,
            ServiceStatusLevel::Maintenance,
        ] {
            let mut pixels = vec![0; 64 * 64];
            render_circle_pixels(
                &mut pixels,
                64,
                50.0,
                Rgb(255, 255, 255),
                status,
                TrayTheme::Dark,
            );

            assert_eq!(pixels[32 * 64 + 54], bgra(palette::BACKGROUND));
        }
    }

    #[test]
    fn service_status_does_not_recolor_the_usage_ring() {
        let mut pixels = vec![0; 64 * 64];
        let usage_color = Rgb(12, 34, 56);
        render_circle_pixels(
            &mut pixels,
            64,
            100.0,
            usage_color,
            ServiceStatusLevel::MajorOutage,
            TrayTheme::Dark,
        );

        assert_eq!(pixels[32 * 64 + 58], bgra(usage_color));
    }
}
