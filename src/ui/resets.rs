use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

use super::drawing::{Font, Layout, colorref, create_font, draw_text, fill_rect, fill_round_rect};
use crate::palette::TrayTheme;
use windows::Win32::Foundation::{FILETIME, HWND, LPARAM, LRESULT, RECT, SYSTEMTIME, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::CoCreateGuid;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTimeEx};
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForSystem, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::app::SharedState;
use crate::diagnostics;
use crate::model::{Provider, ResetCredit, ResetCredits, ResetOutcome, now_unix};
use crate::providers::{claude, codex};
use crate::settings::{ProviderSettings, Settings};

/// One flag per provider, so each card's Reset greys out only for its own dialog.
static OPEN: [AtomicBool; Provider::COUNT] = [const { AtomicBool::new(false) }; Provider::COUNT];
const DETAILS: usize = 101;
/// Chooser buttons use consecutive ids from here, one per offered reset.
const CHOICE_BASE: usize = 200;
// Dialog layout in unscaled pixels.
const PAD: i32 = 12;
const TITLE_HEIGHT: i32 = 18;
/// Owner-drawn buttons leave their bottom 4px unpainted.
const BUTTON_WIDTH: i32 = 72;
const BUTTON_HEIGHT: i32 = 26;
const BUTTON_PAINTED: i32 = BUTTON_HEIGHT - 4;
/// Posted to a dialog when its live session result is waiting in `Chooser::live`.
const WM_SESSION_READY: u32 = WM_APP + 1;
const CHECKING: &str = "Checking…";
const CLASS: PCWSTR = w!("QuotaTray.ResetChooser");

pub(super) fn is_open(provider: Provider) -> bool {
    OPEN[provider.index()].load(Ordering::Relaxed)
}

/// Opens the reset dialog for one provider; each provider has at most one.
pub(super) fn open(state: Arc<SharedState>, provider: Provider) {
    let flag = &OPEN[provider.index()];
    if flag.swap(true, Ordering::Relaxed) {
        return;
    }
    // Repaints the dashboard, which greys out this provider's Reset.
    state.notify_ui();
    let worker_state = state.clone();
    if std::thread::Builder::new()
        .name("reset-chooser".into())
        .spawn(move || {
            let result = run(&worker_state, provider);
            OPEN[provider.index()].store(false, Ordering::Relaxed);
            match result {
                Ok(()) => worker_state.notify_ui(),
                Err(error) => {
                    diagnostics::event("ERROR", &error);
                    let mut data = Chooser::new(
                        Offer::message(error),
                        provider,
                        worker_state.tray_theme(),
                        false,
                    );
                    let _ = show(&mut data, |_| Ok(()));
                }
            }
        })
        .is_err()
    {
        flag.store(false, Ordering::Relaxed);
        diagnostics::event("ERROR", "Could not open the reset dialog.");
    }
}

enum Session {
    Codex(codex::ResetSession),
    Claude(claude::ResetSession),
    #[cfg(test)]
    Test,
}

/// What a dialog shows: a Reset button per choice, with `content` above them
/// when there is something to explain. With no choices it is only a message.
#[derive(Clone, Debug)]
struct Offer {
    content: String,
    choices: Vec<ResetCredit>,
}

/// Choice id that lets Codex pick its next reset, when it reported only a count.
const NEXT_AVAILABLE: &str = "";

impl Offer {
    fn message(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            choices: Vec::new(),
        }
    }

    fn choose(choices: Vec<ResetCredit>) -> Self {
        Self {
            content: String::new(),
            choices,
        }
    }
}

/// Builds the offer for `credits`. Err explains why nothing can be applied.
fn offer_for(provider: Provider, credits: Option<&ResetCredits>) -> Result<Offer, String> {
    let no_resets = || {
        format!(
            "No resets are available for this {} account.",
            provider.name()
        )
    };
    let credits = credits.ok_or(match provider {
        Provider::Codex => "This Codex version or account did not provide reset availability. Update Codex and try again.",
        Provider::Claude => "This Claude account does not offer banked resets.",
        Provider::Antigravity => "Antigravity resets are not supported.",
    })?;
    let choices = credits.choices(now_unix());
    match provider {
        Provider::Codex => {
            if credits.available_count == 0 {
                return Err(no_resets());
            }
            // Codex is offered one reset: the soonest to expire, or its next
            // available one when no unexpired reset was listed.
            let mut choice = choices.into_iter().next().unwrap_or_else(|| ResetCredit {
                id: NEXT_AVAILABLE.into(),
                title: "Weekly reset".into(),
                expires_at: None,
                expiry_known: false,
            });
            if credits.available_count > 1 {
                choice.title = format!("{} ×{}", choice.title, credits.available_count);
            }
            Ok(Offer::choose(vec![choice]))
        }
        Provider::Claude => {
            if choices.is_empty() {
                return Err(no_resets());
            }
            Ok(Offer::choose(choices))
        }
        Provider::Antigravity => Err(no_resets()),
    }
}

/// Opens the live session the reset is applied through. The inner Err means
/// the account has no usable reset right now.
type LiveResult = Result<(Session, Result<Offer, String>), String>;

fn open_live(provider: Provider, config: &ProviderSettings) -> LiveResult {
    let (session, credits) = match provider {
        Provider::Codex => {
            let session = codex::ResetSession::open(config)?;
            let credits = session.snapshot.reset_credits.clone();
            (Session::Codex(session), credits)
        }
        Provider::Claude => {
            let session = claude::ResetSession::open(config)?;
            let credits = session.snapshot.reset_credits.clone();
            (Session::Claude(session), credits)
        }
        Provider::Antigravity => return Err("Antigravity resets are not supported.".into()),
    };
    let offer = offer_for(provider, credits.as_ref());
    Ok((session, offer))
}

/// Shows the dialog at once from the dashboard's cached usage with its actions
/// disabled, opens the live session in the background, then lets the user act
/// on the live offer. Redemption rechecks the account and credit again.
fn run(state: &SharedState, provider: Provider) -> Result<(), String> {
    let config = Settings::load()?.providers[provider.index()].clone();
    let cached = state.snapshot(provider);
    let offer = offer_for(provider, cached.reset_credits.as_ref())
        .unwrap_or_else(|_| Offer::message(CHECKING));
    let mut data = Chooser::new(offer, provider, state.tray_theme(), false);
    data.ready = false;
    let (tx, rx) = mpsc::channel();
    data.live = Some(rx);
    let opened = config.clone();
    show(&mut data, |hwnd| {
        let hwnd = hwnd.0 as isize;
        std::thread::Builder::new()
            .name("reset-session".into())
            .spawn(move || {
                if tx.send(open_live(provider, &opened)).is_ok() {
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(hwnd as *mut _)),
                            WM_SESSION_READY,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
            })
            .map(drop)
            .map_err(|_| "Could not check the account.".to_string())
    })?;

    if let Some(error) = data.broken.take() {
        return Err(error);
    }
    if let Some(error) = data.failure.take() {
        diagnostics::event("ERROR", &error);
        return Ok(());
    }
    if data.stale {
        state.request_usage_refresh();
    }
    let (Some(index), Some(session)) = (data.chosen, data.session.take()) else {
        return Ok(());
    };
    source_unchanged(provider, &config)?;
    let key = request_key()?;
    let choice = &data.offer.choices[index];
    let result = match session {
        Session::Codex(mut session) => session.consume(
            Some(choice.id.as_str()).filter(|id| *id != NEXT_AVAILABLE),
            &key,
        ),
        Session::Claude(session) => session.consume(&choice.id, &key),
        #[cfg(test)]
        Session::Test => unreachable!("test sessions are never redeemed"),
    };
    state.request_usage_refresh();
    match result? {
        ResetOutcome::Applied | ResetOutcome::AlreadyApplied => Ok(()),
        ResetOutcome::NothingToReset => {
            Err("There is no eligible usage window to reset. Nothing was applied.".into())
        }
        ResetOutcome::NoCredit => Err("No resets are available. Nothing was applied.".into()),
    }
}

fn request_key() -> Result<String, String> {
    let key = unsafe { CoCreateGuid() }.map_err(|_| "Could not prepare a reset request.")?;
    Ok(format!("{key:?}"))
}

fn source_unchanged(provider: Provider, opened: &ProviderSettings) -> Result<(), String> {
    if Settings::load()?.providers[provider.index()] != *opened {
        return Err("Source settings changed. Reopen Reset.".into());
    }
    Ok(())
}

pub(super) fn preview() -> Result<(), String> {
    let theme = Settings::load()?.appearance?.tray_theme;
    let sample = |title: &str, days: i64| ResetCredit {
        id: "preview-only".into(),
        title: title.into(),
        expires_at: Some(now_unix() + days * 86400),
        expiry_known: true,
    };
    let mut codex = Chooser::new(
        Offer::choose(vec![sample("Weekly reset", 19)]),
        Provider::Codex,
        theme,
        true,
    );
    show(&mut codex, |_| Ok(()))?;
    let mut claude = Chooser::new(
        Offer::choose(vec![
            sample("Weekly reset", 28),
            sample("Fable reset ×2", 116),
        ]),
        Provider::Claude,
        theme,
        true,
    );
    show(&mut claude, |_| Ok(()))?;
    Ok(())
}

struct DialogStyle {
    layout: Layout,
    background: HBRUSH,
    font: HFONT,
    /// Reset names in the chooser.
    bold: HFONT,
    icon: HICON,
}

impl DialogStyle {
    fn new(theme: TrayTheme) -> Self {
        let layout = Layout {
            scale: unsafe { GetDpiForSystem() } as f32 / 96.0,
            theme,
        };
        Self {
            layout,
            background: unsafe { CreateSolidBrush(colorref(layout.colors().background)) },
            font: create_font(layout, Font::regular(11)),
            bold: create_font(layout, Font::bold(11)),
            icon: super::create_circle_icon(
                "Q",
                100.0,
                layout.colors().text,
                crate::model::ServiceStatusLevel::Operational,
                theme,
            ),
        }
    }
}

impl Drop for DialogStyle {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.background.into());
            let _ = DeleteObject(self.font.into());
            let _ = DeleteObject(self.bold.into());
            let _ = DestroyIcon(self.icon);
        }
    }
}

/// State behind one dialog window. Actions stay disabled until `ready`.
struct Chooser {
    offer: Offer,
    provider: Provider,
    ready: bool,
    chosen: Option<usize>,
    /// Delivers the live session; WM_SESSION_READY announces it.
    live: Option<mpsc::Receiver<LiveResult>>,
    session: Option<Session>,
    /// The live session could not be opened.
    failure: Option<String>,
    /// The dialog closed itself because it could not show the live offer.
    broken: Option<String>,
    /// The live account had no usable reset, so the dashboard's count is stale.
    stale: bool,
    controls: Vec<HWND>,
    style: DialogStyle,
    preview: bool,
}

impl Chooser {
    fn new(offer: Offer, provider: Provider, theme: TrayTheme, preview: bool) -> Self {
        Self {
            offer,
            provider,
            ready: true,
            chosen: None,
            live: None,
            session: None,
            failure: None,
            broken: None,
            stale: false,
            controls: Vec::new(),
            style: DialogStyle::new(theme),
            preview,
        }
    }

    fn can_apply(&self) -> bool {
        !self.preview && self.ready && !self.offer.choices.is_empty()
    }

    fn choice_index(&self, id: usize) -> Option<usize> {
        id.checked_sub(CHOICE_BASE)
            .filter(|index| *index < self.offer.choices.len())
    }

    /// Takes the live session result, if it has arrived, and shows its offer.
    fn receive_live(&mut self) -> bool {
        let Some(result) = self.live.as_ref().and_then(|live| live.try_recv().ok()) else {
            return false;
        };
        self.live = None;
        self.ready = true;
        match result {
            Ok((session, Ok(offer))) => {
                self.session = Some(session);
                self.offer = offer;
            }
            Ok((_, Err(message))) => {
                self.stale = true;
                self.offer = Offer::message(message);
            }
            Err(message) => {
                self.failure = Some(message.clone());
                self.offer = Offer::message(message);
            }
        }
        true
    }
}

/// What a WM_COMMAND from one of the dialog's buttons does.
enum Command {
    Close,
    Ignore,
    Expired,
    /// Redeem the choice at this index.
    Apply(usize),
}

fn command(data: &Chooser, id: usize, now: i64) -> Command {
    if id == IDCANCEL.0 as usize {
        return Command::Close;
    }
    let Some(index) = data.choice_index(id) else {
        return Command::Ignore;
    };
    let expiry = data.offer.choices[index].expires_at;
    if !data.can_apply() {
        Command::Ignore
    } else if expiry.is_some_and(|expiry| expiry <= now) {
        Command::Expired
    } else {
        Command::Apply(index)
    }
}

/// Runs the dialog until it closes. `started` runs once the window exists;
/// an Err from it closes the window.
fn show(
    data: &mut Chooser,
    started: impl FnOnce(HWND) -> Result<(), String>,
) -> Result<(), String> {
    // The window reaches `data` only through this pointer until it closes.
    let data: *mut Chooser = data;
    unsafe {
        let hwnd = create_chooser(data)?;
        if let Err(error) = started(hwnd) {
            discard(hwnd);
            return Err(error);
        }
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        if let Ok(cancel) = GetDlgItem(Some(hwnd), IDCANCEL.0) {
            let _ = SetFocus(Some(cancel));
        }
        let mut msg = MSG::default();
        loop {
            let result = GetMessageW(&mut msg, None, 0, 0).0;
            if result == -1 {
                discard(hwnd);
                return Err("The reset dialog stopped unexpectedly.".into());
            }
            if result == 0 {
                break;
            }
            if !IsDialogMessageW(hwnd, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    Ok(())
}

/// Destroys a dialog outside its message loop. Its WM_DESTROY posts WM_QUIT,
/// which is removed so it cannot end the next dialog on this thread.
unsafe fn discard(hwnd: HWND) {
    unsafe {
        DestroyWindow(hwnd).ok();
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, WM_QUIT, WM_QUIT, PM_REMOVE).as_bool() {}
    }
}

/// Creates the dialog window for `data`. The caller keeps `data` at a stable
/// address until the window is destroyed and holds no reference to it while
/// Win32 calls can run the window procedure, which accesses it.
unsafe fn create_chooser(data: *mut Chooser) -> Result<HWND, String> {
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|_| "Could not load the dialog.")?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(dialog_proc),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&class);
        let (layout, preview, icon) = {
            let data = &*data;
            (data.style.layout, data.preview, data.style.icon)
        };
        // `populate` sizes the window to its content.
        let (width, height) = (0, 0);
        let hwnd = CreateWindowExW(
            WS_EX_CONTROLPARENT,
            CLASS,
            if preview {
                w!("QuotaTray (preview)")
            } else {
                w!("QuotaTray")
            },
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            layout.px(width),
            layout.px(height),
            None,
            None,
            Some(instance.into()),
            Some(data.cast()),
        )
        .map_err(|_| "Could not create the reset dialog.")?;
        for kind in [ICON_SMALL, ICON_BIG] {
            SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(kind as usize)),
                Some(LPARAM(icon.0 as isize)),
            );
        }
        let dark: i32 = i32::from(layout.theme == TrayTheme::Dark);
        let caption = colorref(layout.colors().background);
        let text = colorref(layout.colors().text);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark as *const i32).cast(),
            4,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            std::ptr::from_ref(&caption).cast(),
            4,
        );
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_TEXT_COLOR, std::ptr::from_ref(&text).cast(), 4);
        if let Err(error) = populate(hwnd, data) {
            discard(hwnd);
            return Err(error);
        }
        Ok(hwnd)
    }
}

/// Replaces the dialog's controls with ones for the current offer and resizes
/// the window to fit, keeping its position.
/// Same contract as `create_chooser`: `data` is only borrowed briefly,
/// never across a Win32 call.
unsafe fn populate(hwnd: HWND, data: *mut Chooser) -> Result<(), String> {
    unsafe {
        let (layout, font, bold, provider, offer, can_apply, old) = {
            let data = &mut *data;
            (
                data.style.layout,
                data.style.font,
                data.style.bold,
                data.provider,
                data.offer.clone(),
                data.can_apply(),
                std::mem::take(&mut data.controls),
            )
        };
        // Only a rebuild of the focused dialog moves focus; another dialog
        // may be in use while this one's live result arrives.
        let focus = GetFocus();
        let had_focus = focus == hwnd || old.contains(&focus);
        for control in old {
            DestroyWindow(control).ok();
        }
        let px = |v| layout.px(v);
        let chooser = !offer.choices.is_empty();
        let width = 320;
        let inner = width - 2 * PAD;
        let text_width = inner - BUTTON_WIDTH - 12;
        let height_of =
            |text: &str, font: HFONT, width: i32| text_height(hwnd, layout, font, text, width);

        // Lay out first, so the window can be sized before its controls exist.
        let mut specs: Vec<(PCWSTR, String, WINDOW_STYLE, usize, [i32; 4], HFONT)> = Vec::new();
        let enabled = if can_apply {
            WINDOW_STYLE::default()
        } else {
            WS_DISABLED
        };
        let button = WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32);
        let label = WINDOW_STYLE::default();
        let title = if chooser {
            format!("Choose a {} reset", provider.name())
        } else {
            format!("{} reset", provider.name())
        };
        specs.push((
            w!("STATIC"),
            title,
            label,
            0,
            [PAD, PAD, inner, TITLE_HEIGHT],
            font,
        ));
        let mut y = PAD + TITLE_HEIGHT + 6;
        if !offer.content.is_empty() {
            let height = height_of(&offer.content, font, inner);
            specs.push((
                w!("STATIC"),
                offer.content.clone(),
                label,
                DETAILS,
                [PAD, y, inner, height],
                font,
            ));
            y += height + 10;
        }
        for (index, choice) in offer.choices.iter().enumerate() {
            let name_height = height_of(&choice.title, bold, text_width);
            let expiry = expiry_label(choice.expires_at, choice.expiry_known, now_unix());
            let expiry_height = height_of(&expiry, font, text_width);
            let height = name_height + expiry_height;
            let row = height.max(BUTTON_PAINTED);
            specs.push((
                w!("STATIC"),
                choice.title.clone(),
                label,
                0,
                [PAD, y, text_width, name_height],
                bold,
            ));
            specs.push((
                w!("STATIC"),
                expiry,
                label,
                0,
                [PAD, y + name_height, text_width, expiry_height],
                font,
            ));
            specs.push((
                w!("BUTTON"),
                "Reset".into(),
                button | enabled,
                CHOICE_BASE + index,
                [
                    width - PAD - BUTTON_WIDTH,
                    y + (row - BUTTON_PAINTED) / 2,
                    BUTTON_WIDTH,
                    BUTTON_HEIGHT,
                ],
                font,
            ));
            y += row + 10;
        }
        specs.push((
            w!("BUTTON"),
            if chooser { "Cancel" } else { "Close" }.into(),
            button,
            IDCANCEL.0 as usize,
            [width - PAD - BUTTON_WIDTH, y, BUTTON_WIDTH, BUTTON_HEIGHT],
            font,
        ));
        let mut frame = RECT {
            left: 0,
            top: 0,
            right: px(width),
            bottom: px(y + BUTTON_PAINTED + PAD),
        };
        let _ = AdjustWindowRectExForDpi(
            &mut frame,
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
            false,
            WS_EX_CONTROLPARENT,
            // The frame follows the window's monitor, which can differ from
            // the system DPI the contents are laid out in.
            GetDpiForWindow(hwnd),
        );
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            frame.right - frame.left,
            frame.bottom - frame.top,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );

        let instance = GetModuleHandleW(None).map_err(|_| "Could not load the dialog.")?;
        let mut created = Vec::new();
        let mut result = Ok(());
        for (class, text, style, id, rect, font) in &specs {
            let text = crate::wide(text);
            match CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                *class,
                PCWSTR(text.as_ptr()),
                WS_CHILD | WS_VISIBLE | *style,
                px(rect[0]),
                px(rect[1]),
                px(rect[2]),
                px(rect[3]),
                Some(hwnd),
                Some(HMENU(*id as *mut _)),
                Some(instance.into()),
                None,
            ) {
                Ok(control) => {
                    SendMessageW(
                        control,
                        WM_SETFONT,
                        Some(WPARAM(font.0 as usize)),
                        Some(LPARAM(1)),
                    );
                    created.push(control);
                }
                Err(_) => {
                    result = Err("Could not create a reset dialog control.".to_string());
                    break;
                }
            }
        }
        (*data).controls = created;
        result?;
        if had_focus && let Ok(cancel) = GetDlgItem(Some(hwnd), IDCANCEL.0) {
            let _ = SetFocus(Some(cancel));
        }
        Ok(())
    }
}

/// Height in unscaled pixels of `text` wrapped to `width` in the dialog font.
unsafe fn text_height(hwnd: HWND, layout: Layout, font: HFONT, text: &str, width: i32) -> i32 {
    unsafe {
        let dc = GetDC(Some(hwnd));
        let old = SelectObject(dc, font.into());
        let mut wide = text.encode_utf16().collect::<Vec<_>>();
        let mut rect = RECT {
            right: layout.px(width),
            ..Default::default()
        };
        DrawTextW(
            dc,
            &mut wide,
            &mut rect,
            DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX,
        );
        SelectObject(dc, old);
        ReleaseDC(Some(hwnd), dc);
        ((rect.bottom - rect.top) as f32 / layout.scale).ceil() as i32
    }
}

// Reaches the dialog's `Chooser` through the raw pointer stored at
// creation, borrowing it only briefly: Win32 calls made here can re-enter.
unsafe extern "system" fn dialog_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let create = &*(lp.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        let data = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Chooser;
        if data.is_null() {
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        match msg {
            DM_GETDEFID => LRESULT(IDCANCEL.0 as isize | ((DC_HASDEFID as isize) << 16)),
            WM_ERASEBKGND => {
                let background = (*data).style.layout.colors().background;
                let mut rect = Default::default();
                let _ = GetClientRect(hwnd, &mut rect);
                fill_rect(HDC(wp.0 as *mut _), rect, background);
                LRESULT(1)
            }
            WM_CTLCOLORSTATIC => {
                let (colors, brush) = {
                    let data = &*data;
                    (data.style.layout.colors(), data.style.background)
                };
                let dc = HDC(wp.0 as *mut _);
                SetTextColor(dc, colorref(colors.muted_text));
                SetBkColor(dc, colorref(colors.background));
                LRESULT(brush.0 as isize)
            }
            WM_DRAWITEM => {
                let layout = (*data).style.layout;
                paint_item(&*(lp.0 as *const DRAWITEMSTRUCT), layout);
                LRESULT(1)
            }
            WM_SESSION_READY => {
                if (*data).receive_live()
                    && let Err(error) = populate(hwnd, data)
                {
                    (*data).broken = Some(error);
                    DestroyWindow(hwnd).ok();
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                let action = command(&*data, wp.0 & 0xffff, now_unix());
                match action {
                    Command::Close => {
                        DestroyWindow(hwnd).ok();
                    }
                    Command::Ignore => {}
                    Command::Expired => {
                        (*data).offer.content =
                            "This reset has expired. Reopen Reset to try again.".into();
                        if let Err(error) = populate(hwnd, data) {
                            (*data).broken = Some(error);
                            DestroyWindow(hwnd).ok();
                        }
                    }
                    Command::Apply(index) => {
                        (*data).chosen = Some(index);
                        DestroyWindow(hwnd).ok();
                    }
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

fn paint_item(item: &DRAWITEMSTRUCT, layout: Layout) {
    let colors = layout.colors();
    let dc = item.hDC;
    let selected = item.itemState.0 & ODS_SELECTED.0 != 0;
    let focused = item.itemState.0 & ODS_FOCUS.0 != 0;
    unsafe {
        SetBkMode(dc, TRANSPARENT);
    }
    fill_rect(dc, item.rcItem, colors.background);
    let mut rect = item.rcItem;
    rect.bottom -= layout.px(4);
    fill_round_rect(
        dc,
        rect,
        layout.px(7),
        if selected { colors.pill } else { colors.button },
    );
    let mut label = [0u16; 16];
    let length = unsafe { GetWindowTextW(item.hwndItem, &mut label) }.max(0) as usize;
    draw_text(
        dc,
        layout,
        rect,
        &String::from_utf16_lossy(&label[..length]),
        Font::semibold(11),
        if item.itemState.0 & ODS_DISABLED.0 != 0 {
            colors.off_text
        } else {
            colors.text
        },
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );
    if focused {
        rect.left += layout.px(3);
        rect.right -= layout.px(3);
        rect.top += layout.px(3);
        rect.bottom -= layout.px(3);
        unsafe {
            let _ = DrawFocusRect(dc, &rect);
        }
    }
}

fn expiry_label(expiry: Option<i64>, known: bool, now: i64) -> String {
    let Some(expiry) = expiry else {
        return if known {
            "Does not expire"
        } else {
            "Expiry unavailable"
        }
        .into();
    };
    let remaining = expiry.saturating_sub(now);
    let relative = if remaining <= 0 {
        "Expired".into()
    } else if remaining >= 86400 {
        format!(
            "Expires in {}d {}h",
            remaining / 86400,
            remaining % 86400 / 3600
        )
    } else if remaining >= 3600 {
        format!(
            "Expires in {}h {}m",
            remaining / 3600,
            remaining % 3600 / 60
        )
    } else {
        format!("Expires in {}m", (remaining / 60).max(1))
    };
    match local_date(expiry) {
        Some(date) => format!("{relative} · {date}"),
        None => relative,
    }
}

fn local_date(unix: i64) -> Option<String> {
    let local = local_time(unix)?;
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute
    ))
}

/// Converts a Unix time to the user's local calendar time.
pub(super) fn local_time(unix: i64) -> Option<SYSTEMTIME> {
    let ticks = u64::try_from(unix.checked_add(11_644_473_600)?)
        .ok()?
        .checked_mul(10_000_000)?;
    let file = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    unsafe {
        FileTimeToSystemTime(&file, &mut utc).ok()?;
        SystemTimeToTzSpecificLocalTimeEx(None, &utc, &mut local).ok()?;
    }
    Some(local)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credit(id: &str, expires_at: i64) -> ResetCredit {
        ResetCredit {
            id: id.into(),
            title: id.into(),
            expires_at: Some(expires_at),
            expiry_known: true,
        }
    }

    unsafe fn text(hwnd: HWND, id: usize) -> String {
        unsafe {
            let mut text = [0u16; 128];
            let control = GetDlgItem(Some(hwnd), id as i32).unwrap();
            let length = GetWindowTextW(control, &mut text) as usize;
            String::from_utf16_lossy(&text[..length])
        }
    }

    unsafe fn is_disabled(hwnd: HWND, id: usize) -> bool {
        unsafe {
            let control = GetDlgItem(Some(hwnd), id as i32).unwrap();
            GetWindowLongW(control, GWL_STYLE) as u32 & WS_DISABLED.0 != 0
        }
    }

    unsafe fn close(hwnd: HWND) {
        unsafe {
            if IsWindow(Some(hwnd)).as_bool() {
                SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(IDCANCEL.0 as usize)), None);
            }
            assert!(!IsWindow(Some(hwnd)).as_bool());
        }
    }

    #[test]
    fn native_dialog_applies_only_an_enabled_unexpired_choice() {
        std::thread::spawn(|| unsafe {
            let mut data = Chooser::new(
                Offer::choose(vec![credit("first", now_unix() + 3600)]),
                Provider::Codex,
                TrayTheme::Dark,
                false,
            );
            let hwnd = create_chooser(&mut data).unwrap();
            assert_eq!(text(hwnd, IDCANCEL.0 as usize), "Cancel");
            close(hwnd);

            // A message-only dialog has no Reset button and closes with Close.
            let mut data = Chooser::new(
                Offer::message("No resets"),
                Provider::Codex,
                TrayTheme::Dark,
                false,
            );
            let hwnd = create_chooser(&mut data).unwrap();
            assert!(GetDlgItem(Some(hwnd), CHOICE_BASE as i32).is_err());
            assert_eq!(text(hwnd, DETAILS), "No resets");
            assert_eq!(text(hwnd, IDCANCEL.0 as usize), "Close");
            SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(CHOICE_BASE)), None);
            assert!(data.chosen.is_none());
            close(hwnd);

            let live = || {
                vec![
                    credit("weekly", now_unix() + 3600),
                    credit("fable", now_unix() + 7200),
                ]
            };
            for (preview, command, expected) in [
                (false, CHOICE_BASE + 1, Some(1)),
                (false, CHOICE_BASE, Some(0)),
                (false, IDCANCEL.0 as usize, None),
                (false, CHOICE_BASE + 2, None),
                (true, CHOICE_BASE, None),
            ] {
                let mut data = Chooser::new(
                    Offer::choose(live()),
                    Provider::Claude,
                    TrayTheme::Dark,
                    preview,
                );
                let hwnd = create_chooser(&mut data).unwrap();
                assert_eq!(is_disabled(hwnd, CHOICE_BASE), preview);
                assert_eq!(
                    SendMessageW(hwnd, DM_GETDEFID, None, None).0 & 0xffff,
                    IDCANCEL.0 as isize
                );
                SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(command)), None);
                assert_eq!(data.chosen, expected);
                close(hwnd);
            }

            let mut data = Chooser::new(
                Offer::choose(vec![credit("expired", now_unix() - 1)]),
                Provider::Claude,
                TrayTheme::Dark,
                false,
            );
            let ptr: *mut Chooser = &mut data;
            let hwnd = create_chooser(ptr).unwrap();
            assert!(GetDlgItem(Some(hwnd), DETAILS as i32).is_err());
            SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(CHOICE_BASE)), None);
            assert!(IsWindow(Some(hwnd)).as_bool());
            assert_eq!((*ptr).chosen, None);
            assert!(GetDlgItem(Some(hwnd), DETAILS as i32).is_ok());
            close(hwnd);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn loading_dialog_waits_for_the_live_offer_and_rebuilds_for_it() {
        std::thread::spawn(|| unsafe {
            let cached = vec![
                credit("weekly", now_unix() + 3600),
                credit("fable", now_unix() + 7200),
            ];
            let mut data = Chooser::new(
                Offer::choose(cached),
                Provider::Claude,
                TrayTheme::Dark,
                false,
            );
            data.ready = false;
            let (tx, rx) = mpsc::channel();
            data.live = Some(rx);
            let hwnd = create_chooser(&mut data).unwrap();
            let window_height = |hwnd| {
                let mut rect = Default::default();
                let _ = GetWindowRect(hwnd, &mut rect);
                rect.bottom - rect.top
            };
            let loading_height = window_height(hwnd);
            assert!(is_disabled(hwnd, CHOICE_BASE) && is_disabled(hwnd, CHOICE_BASE + 1));
            SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(CHOICE_BASE)), None);
            assert_eq!(data.chosen, None);
            // A stray notification before the result arrives changes nothing.
            SendMessageW(hwnd, WM_SESSION_READY, None, None);
            assert!(!data.ready);

            tx.send(Ok((
                Session::Test,
                Ok(Offer::choose(vec![credit("fable", now_unix() + 7200)])),
            )))
            .unwrap();
            SendMessageW(hwnd, WM_SESSION_READY, None, None);
            assert!(data.ready && data.session.is_some());
            assert!(!is_disabled(hwnd, CHOICE_BASE));
            assert!(GetDlgItem(Some(hwnd), (CHOICE_BASE + 1) as i32).is_err());
            assert!(window_height(hwnd) < loading_height);
            SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(CHOICE_BASE)), None);
            assert_eq!(data.chosen, Some(0));
            assert_eq!(data.offer.choices[0].id, "fable");
            assert!(!IsWindow(Some(hwnd)).as_bool());
        })
        .join()
        .unwrap();
    }

    #[test]
    fn a_live_result_does_not_take_focus_from_another_dialog() {
        std::thread::spawn(|| unsafe {
            let mut other = Chooser::new(
                Offer::choose(vec![credit("first", now_unix() + 3600)]),
                Provider::Codex,
                TrayTheme::Dark,
                false,
            );
            let other_hwnd = create_chooser(&mut other).unwrap();
            let other_no = GetDlgItem(Some(other_hwnd), IDCANCEL.0).unwrap();
            let _ = SetFocus(Some(other_no));
            assert_eq!(GetFocus(), other_no);

            let mut data = Chooser::new(
                Offer::choose(vec![credit("weekly", now_unix() + 3600)]),
                Provider::Claude,
                TrayTheme::Dark,
                false,
            );
            data.ready = false;
            let (tx, rx) = mpsc::channel();
            data.live = Some(rx);
            // Later writes go through the pointer the window also uses.
            let ptr: *mut Chooser = &mut data;
            let hwnd = create_chooser(ptr).unwrap();
            tx.send(Ok((
                Session::Test,
                Ok(Offer::choose(vec![credit("fable", now_unix() + 60)])),
            )))
            .unwrap();
            SendMessageW(hwnd, WM_SESSION_READY, None, None);
            assert!((*ptr).ready);
            assert_eq!(GetFocus(), other_no);

            // The focused dialog keeps focus on its own Cancel after a rebuild.
            let cancel = GetDlgItem(Some(hwnd), IDCANCEL.0).unwrap();
            let _ = SetFocus(Some(cancel));
            (*ptr).ready = false;
            let (tx, rx) = mpsc::channel();
            (*ptr).live = Some(rx);
            tx.send(Ok((
                Session::Test,
                Ok(Offer::choose(vec![credit("weekly", now_unix() + 60)])),
            )))
            .unwrap();
            SendMessageW(hwnd, WM_SESSION_READY, None, None);
            let rebuilt_cancel = GetDlgItem(Some(hwnd), IDCANCEL.0).unwrap();
            assert_eq!(GetFocus(), rebuilt_cancel);
            close(hwnd);
            close(other_hwnd);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn a_failed_start_leaves_no_quit_for_the_next_dialog() {
        std::thread::spawn(|| unsafe {
            let mut data = Chooser::new(
                Offer::choose(vec![credit("first", now_unix() + 3600)]),
                Provider::Codex,
                TrayTheme::Dark,
                false,
            );
            assert_eq!(
                show(&mut data, |_| Err("no worker".into())),
                Err("no worker".to_string())
            );
            let mut msg = MSG::default();
            assert!(!PeekMessageW(&mut msg, None, WM_QUIT, WM_QUIT, PM_NOREMOVE).as_bool());
        })
        .join()
        .unwrap();
    }

    #[test]
    fn live_failures_leave_the_dialog_without_actions() {
        std::thread::spawn(|| unsafe {
            for (result, failure, stale) in [
                (Err("Offline".to_string()), true, false),
                (
                    Ok((Session::Test, Err("No resets".to_string()))),
                    false,
                    true,
                ),
            ] {
                let mut data = Chooser::new(
                    Offer::choose(vec![credit("first", now_unix() + 3600)]),
                    Provider::Codex,
                    TrayTheme::Dark,
                    false,
                );
                data.ready = false;
                let (tx, rx) = mpsc::channel();
                data.live = Some(rx);
                let hwnd = create_chooser(&mut data).unwrap();
                tx.send(result).unwrap();
                SendMessageW(hwnd, WM_SESSION_READY, None, None);
                assert_eq!(data.failure.is_some(), failure);
                assert_eq!(data.stale, stale);
                assert!(data.session.is_none());
                assert!(GetDlgItem(Some(hwnd), CHOICE_BASE as i32).is_err());
                SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(CHOICE_BASE)), None);
                assert!(data.chosen.is_none());
                close(hwnd);
            }
        })
        .join()
        .unwrap();
    }

    #[test]
    fn offers_explain_missing_or_empty_resets() {
        let now = now_unix();
        let credits = |count, rows: Option<Vec<ResetCredit>>| ResetCredits {
            available_count: count,
            credits: rows,
        };
        assert!(offer_for(Provider::Codex, None).is_err());
        assert!(offer_for(Provider::Claude, None).is_err());
        assert!(offer_for(Provider::Codex, Some(&credits(0, Some(vec![])))).is_err());
        assert!(offer_for(Provider::Claude, Some(&credits(2, Some(vec![])))).is_err());

        let auto = offer_for(Provider::Codex, Some(&credits(2, None))).unwrap();
        assert_eq!(auto.choices.len(), 1);
        assert_eq!(auto.choices[0].id, NEXT_AVAILABLE);
        assert_eq!(auto.choices[0].title, "Weekly reset ×2");
        let codex = offer_for(
            Provider::Codex,
            Some(&credits(
                3,
                Some(vec![credit("late", now + 120), credit("soon", now + 60)]),
            )),
        )
        .unwrap();
        assert_eq!(codex.choices.len(), 1);
        assert_eq!(codex.choices[0].id, "soon");
        assert_eq!(codex.choices[0].title, "soon ×3");
        assert!(codex.content.is_empty());
        let single = offer_for(
            Provider::Codex,
            Some(&credits(1, Some(vec![credit("one", now + 60)]))),
        )
        .unwrap();
        assert_eq!(single.choices[0].title, "one");
        let unlisted = offer_for(
            Provider::Codex,
            Some(&credits(1, Some(vec![credit("gone", now - 1)]))),
        )
        .unwrap();
        assert_eq!(unlisted.choices[0].id, NEXT_AVAILABLE);
        let claude = offer_for(
            Provider::Claude,
            Some(&credits(3, Some(vec![credit("weekly", now + 60)]))),
        )
        .unwrap();
        assert_eq!(claude.choices.len(), 1);
        assert!(claude.content.is_empty());
    }

    #[test]
    fn expiry_distinguishes_unknown_expired_and_remaining() {
        assert_eq!(expiry_label(None, false, 100), "Expiry unavailable");
        assert_eq!(expiry_label(None, true, 100), "Does not expire");
        assert!(expiry_label(Some(100), true, 100).starts_with("Expired"));
        assert!(expiry_label(Some(101), true, 100).starts_with("Expires in 1m"));
        assert!(expiry_label(Some(90100), true, 100).starts_with("Expires in 1d 1h"));
        assert!(expiry_label(Some(90100), true, 100).contains(" · "));
        assert!(local_date(i64::MAX).is_none());
    }
}
