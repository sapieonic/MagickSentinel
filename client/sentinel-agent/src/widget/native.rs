//! The widget's window: plain Win32 and GDI on a thread of its own.
//!
//! The thread sleeps in `GetMessageW` and paints only when the [`View`] changes, so an
//! idle widget uses no CPU. The only GDI objects it owns are three fonts; everything is
//! filled with stock brushes, so there is nothing to leak over a shift.
//!
//! Two rules the window keeps:
//!
//! * **It cannot be dismissed.** It is the recording indicator (spec 12.4), so there is
//!   no close button and a request to close, minimise or hide it is refused.
//! * **It never takes the keyboard from the dialer.** It is shown and clicked without
//!   being activated. Ctrl+Alt+Shift+M reaches it from the keyboard.

use super::position;
use super::view::{self, Command, Layout, Rgb, Tone, View, MAX_BUTTONS};
use super::{reposition, snap_to_edge, HostCall, Rect, WidgetShell, WidgetState, SNAP_THRESHOLD};
use anyhow::Context as _;
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;
use windows::core::{w, Owned, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    BOOLEAN, COLORREF, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, CreateFontW, DeleteObject, DrawFocusRect, DrawTextW, Ellipse,
    EndPaint, FillRect, FrameRect, GetDC, GetMonitorInfoW, GetStockObject, GetSysColor, InvalidateRect,
    MonitorFromRect, ReleaseDC, SelectObject, SetBkColor, SetBkMode, SetDCBrushColor, SetTextColor,
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, COLOR_BTNFACE, COLOR_BTNTEXT, COLOR_HIGHLIGHT,
    COLOR_HIGHLIGHTTEXT, COLOR_WINDOW, COLOR_WINDOWTEXT, DC_BRUSH, DEFAULT_CHARSET, DT_CALCRECT,
    DT_CENTER, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, HBRUSH, HDC, HFONT, HGDIOBJ,
    MONITORINFO, MONITOR_DEFAULTTONEAREST, NULL_PEN, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
    SYS_COLOR_INDEX, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTSRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows::Win32::System::Threading::{
    OpenEventW, RegisterWaitForSingleObject, INFINITE, SYNCHRONIZATION_SYNCHRONIZE,
    WT_EXECUTEINWAITTHREAD, WT_EXECUTEONLYONCE,
};
use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_FOCUS, ODS_SELECTED};
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, RegisterHotKey, ReleaseCapture, SetCapture, SetFocus, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::*;

/// How long Windows, which allows five seconds, is kept waiting at logoff while the agent
/// closes the call it is recording.
const SESSION_END_GRACE: Duration = Duration::from_secs(4);

const CLASS: PCWSTR = w!("MagickVoiceSentinelWidget");

const MSG_VIEW: u32 = WM_APP + 1;
const MSG_QUIT: u32 = WM_APP + 2;
const MSG_STOP_REQUESTED: u32 = WM_APP + 3;
const MSG_PLACE: u32 = WM_APP + 4;

const ID_HEADLINE: i32 = 100;
const ID_BADGE: i32 = 101;
const ID_DETAIL: i32 = 102;
const ID_BUTTON: i32 = 110;

const HOTKEY: i32 = 1;

/// What the agent's thread and the window's thread share.
struct Shared {
    view: Mutex<View>,
    calls: Mutex<Vec<HostCall>>,
    rect: Mutex<Rect>,
    /// Set when the agent lets go of the widget, which it does last.
    finished: Mutex<bool>,
    finished_changed: Condvar,
}

impl Shared {
    fn push(&self, call: HostCall) {
        let mut calls = self.calls.lock().unwrap();
        // Two clicks on a slow PC are one request.
        if !calls.contains(&call) {
            calls.push(call);
        }
    }
}

pub struct NativeWidget {
    shared: Arc<Shared>,
    hwnd: isize,
    last: View,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl NativeWidget {
    /// Create the window and show it.
    ///
    /// [`position::DEFAULT_RECT`] puts it where this Windows user last left it, or in the
    /// corner of the screen. Only the position of any other `rect` is used: the size
    /// follows the text and the screen's scale.
    pub fn create(rect: Rect) -> anyhow::Result<Self> {
        let first = View::of(&WidgetState {
            message: Some("Starting…".into()),
            ..WidgetState::signed_out("")
        });
        let shared = Arc::new(Shared {
            view: Mutex::new(first.clone()),
            calls: Mutex::default(),
            rect: Mutex::new(rect),
            finished: Mutex::new(false),
            finished_changed: Condvar::new(),
        });
        let (created, wait) = mpsc::channel();
        let theirs = shared.clone();
        let thread = std::thread::Builder::new()
            .name("widget".into())
            .stack_size(512 * 1024)
            .spawn(move || unsafe { ui_thread(theirs, created) })?;
        let hwnd = wait
            .recv()
            .context("the widget's thread ended before it had a window")?
            .context("could not create the widget's window")?;
        Ok(NativeWidget { shared, hwnd, last: first, thread: Some(thread) })
    }

    fn post(&self, message: u32) -> windows::core::Result<()> {
        unsafe { PostMessageW(HWND(self.hwnd as *mut _), message, WPARAM(0), LPARAM(0)) }
    }
}

impl WidgetShell for NativeWidget {
    fn post_state(&mut self, state: &WidgetState) -> anyhow::Result<()> {
        let view = View::of(state);
        if view == self.last {
            return Ok(());
        }
        *self.shared.view.lock().unwrap() = view.clone();
        self.last = view;
        // An error means that the window is gone. The caller must not carry on recording
        // without its indicator.
        self.post(MSG_VIEW).context("the recording indicator is gone")
    }

    fn drain_host_calls(&mut self) -> Vec<HostCall> {
        std::mem::take(&mut self.shared.calls.lock().unwrap())
    }

    fn set_position(&mut self, rect: Rect) -> anyhow::Result<()> {
        *self.shared.rect.lock().unwrap() = rect;
        Ok(self.post(MSG_PLACE)?)
    }

    fn position(&self) -> Rect {
        *self.shared.rect.lock().unwrap()
    }

    fn show(&mut self) -> anyhow::Result<()> {
        Ok(self.post(MSG_VIEW)?)
    }

    fn hide(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
}

impl Drop for NativeWidget {
    fn drop(&mut self) {
        // Before the message: the window's thread may be waiting for this in
        // WM_ENDSESSION.
        *self.shared.finished.lock().unwrap() = true;
        self.shared.finished_changed.notify_all();
        let _ = self.post(MSG_QUIT);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The three fonts, for one scale.
struct Fonts {
    headline: HFONT,
    body: HFONT,
    small: HFONT,
}

impl Fonts {
    unsafe fn new(dpi: u32) -> Fonts {
        let font = |points: i32, weight: i32| {
            CreateFontW(
                -(points * dpi as i32 + 36) / 72,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET.0.into(),
                OUT_DEFAULT_PRECIS.0.into(),
                CLIP_DEFAULT_PRECIS.0.into(),
                CLEARTYPE_QUALITY.0.into(),
                0,
                w!("Segoe UI"),
            )
        };
        Fonts { headline: font(12, 700), body: font(9, 400), small: font(8, 400) }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        for font in [self.headline, self.body, self.small] {
            unsafe {
                let _ = DeleteObject(font);
            }
        }
    }
}

/// The colours in use: ours, or the person's own when high contrast is on.
struct Palette {
    header: Rgb,
    header_text: Rgb,
    body: Rgb,
    text: Rgb,
    border: Rgb,
    high_contrast: bool,
}

impl Palette {
    unsafe fn new(tone: Tone) -> Palette {
        if !high_contrast() {
            return Palette {
                header: view::header_colour(tone),
                header_text: view::HEADER_TEXT,
                body: view::BODY,
                text: view::BODY_TEXT,
                border: view::BORDER,
                high_contrast: false,
            };
        }
        // Such a theme has no red, so recording is the one inverted header.
        let (header, header_text) = if tone == Tone::Recording {
            (COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT)
        } else {
            (COLOR_WINDOW, COLOR_WINDOWTEXT)
        };
        Palette {
            header: system_colour(header),
            header_text: system_colour(header_text),
            body: system_colour(COLOR_WINDOW),
            text: system_colour(COLOR_WINDOWTEXT),
            border: system_colour(COLOR_WINDOWTEXT),
            high_contrast: true,
        }
    }

    unsafe fn button(&self, primary: bool, pressed: bool) -> (Rgb, Rgb) {
        if self.high_contrast {
            return if pressed {
                (system_colour(COLOR_HIGHLIGHT), system_colour(COLOR_HIGHLIGHTTEXT))
            } else {
                (system_colour(COLOR_BTNFACE), system_colour(COLOR_BTNTEXT))
            };
        }
        match (primary, pressed) {
            (true, false) => (view::PRIMARY, view::HEADER_TEXT),
            (true, true) => (view::PRIMARY_PRESSED, view::HEADER_TEXT),
            (false, false) => (view::SECONDARY, view::BODY_TEXT),
            (false, true) => (view::SECONDARY_PRESSED, view::BODY_TEXT),
        }
    }
}

unsafe fn high_contrast() -> bool {
    let mut info =
        HIGHCONTRASTW { cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32, ..Default::default() };
    SystemParametersInfoW(
        SPI_GETHIGHCONTRAST,
        info.cbSize,
        Some(&mut info as *mut _ as *mut _),
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
    )
    .is_ok()
        && info.dwFlags.0 & HCF_HIGHCONTRASTON.0 != 0
}

/// `0xRRGGBB` and `COLORREF` have red and blue the other way round.
fn colorref(rgb: Rgb) -> COLORREF {
    COLORREF((rgb & 0xFF) << 16 | rgb & 0xFF00 | rgb >> 16 & 0xFF)
}

unsafe fn system_colour(index: SYS_COLOR_INDEX) -> Rgb {
    colorref(GetSysColor(index)).0
}

/// The stock DC brush, set to this colour. Nothing to free.
unsafe fn brush(dc: HDC, colour: Rgb) -> HBRUSH {
    SetDCBrushColor(dc, colorref(colour));
    HBRUSH(GetStockObject(DC_BRUSH).0)
}

fn to_win(r: Rect) -> RECT {
    RECT { left: r.x, top: r.y, right: r.right(), bottom: r.bottom() }
}

fn from_win(r: RECT) -> Rect {
    Rect { x: r.left, y: r.top, width: r.right - r.left, height: r.bottom - r.top }
}

unsafe fn window_rect(hwnd: HWND) -> Rect {
    let mut r = RECT::default();
    let _ = GetWindowRect(hwnd, &mut r);
    from_win(r)
}

unsafe fn cursor() -> POINT {
    let mut p = POINT::default();
    let _ = GetCursorPos(&mut p);
    p
}

/// The work area of the monitor this rectangle is on, or is nearest to.
unsafe fn work_area(near: Rect) -> Rect {
    let monitor = MonitorFromRect(&to_win(near), MONITOR_DEFAULTTONEAREST);
    let mut info =
        MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    if GetMonitorInfoW(monitor, &mut info).as_bool() {
        from_win(info.rcWork)
    } else {
        Rect { x: 0, y: 0, width: 1024, height: 728 }
    }
}

/// The window's own state. Owned by its thread; the window procedure, which Windows
/// re-enters, reaches it through a shared reference and never holds a borrow across a
/// call that can send a message.
struct Ui {
    shared: Arc<Shared>,
    hwnd: HWND,
    headline: HWND,
    badge: HWND,
    detail: HWND,
    buttons: [HWND; MAX_BUTTONS],
    view: RefCell<View>,
    layout: RefCell<Layout>,
    fonts: RefCell<Fonts>,
    dpi: Cell<u32>,
    /// Where the person left the window, and the work area it was in then.
    home: Cell<(Rect, Rect)>,
    /// While being dragged: where in the window the cursor holds it.
    grip: Cell<Option<(i32, i32)>>,
    /// The window that had the keyboard before the hotkey.
    previous: Cell<HWND>,
    quitting: Cell<bool>,
}

unsafe fn ui_thread(shared: Arc<Shared>, created: mpsc::Sender<windows::core::Result<isize>>) {
    // This thread only, so that it does not depend on the process having a manifest.
    SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    let ui = match Ui::create(shared) {
        Ok(ui) => ui,
        Err(e) => {
            let _ = created.send(Err(e));
            return;
        }
    };
    let _ = created.send(Ok(ui.hwnd.0 as isize));

    let mut message = MSG::default();
    // Not `as_bool`: an error is -1, which is also not zero.
    while GetMessageW(&mut message, None, 0, 0).0 > 0 {
        // Gives the buttons Tab, arrows, Space, Enter and their access keys.
        if !IsDialogMessageW(ui.hwnd, &message).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

/// `Ui::create` runs before there is a `Ui`, and Windows sends messages during it.
static WAIT_TARGET: AtomicIsize = AtomicIsize::new(0);

impl Ui {
    unsafe fn create(shared: Arc<Shared>) -> windows::core::Result<Box<Ui>> {
        let instance: HINSTANCE = GetModuleHandleW(None)?.into();
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: CLASS,
            ..Default::default()
        };
        // Zero when it is already registered, which CreateWindowExW will not mind.
        RegisterClassExW(&class);

        let view = shared.view.lock().unwrap().clone();
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_CONTROLPARENT,
            CLASS,
            &HSTRING::from(view.window_name()),
            WS_POPUP | WS_CLIPCHILDREN,
            0,
            0,
            0,
            0,
            None,
            None,
            instance,
            None,
        )?;
        let child = |class: PCWSTR, style: WINDOW_STYLE, id: i32| {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                None,
                WS_CHILD | style,
                0,
                0,
                0,
                0,
                hwnd,
                HMENU(id as isize as *mut _),
                instance,
                None,
            )
        };
        const SS_NOPREFIX: WINDOW_STYLE = WINDOW_STYLE(0x80);
        const SS_RIGHT: WINDOW_STYLE = WINDOW_STYLE(0x2);
        let button = WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32);

        // Placed on the right monitor before asking for the scale, which is that
        // monitor's.
        let asked = *shared.rect.lock().unwrap();
        let known = if asked == position::DEFAULT_RECT {
            position::load(&position::state_dir(), position::WINDOWS_USER)
        } else {
            asked
        };
        SetWindowPos(hwnd, None, known.x, known.y, 0, 0, SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE)?;
        let dpi = GetDpiForWindow(hwnd).max(96);

        let ui = Box::new(Ui {
            shared,
            hwnd,
            headline: child(w!("STATIC"), WS_VISIBLE | SS_NOPREFIX, ID_HEADLINE)?,
            badge: child(w!("STATIC"), WS_VISIBLE | SS_NOPREFIX | SS_RIGHT, ID_BADGE)?,
            detail: child(w!("STATIC"), WS_VISIBLE | SS_NOPREFIX, ID_DETAIL)?,
            buttons: [
                child(w!("BUTTON"), button, ID_BUTTON)?,
                child(w!("BUTTON"), button, ID_BUTTON + 1)?,
            ],
            view: RefCell::new(view),
            layout: RefCell::new(view::layout(dpi, 0, false, 1)),
            fonts: RefCell::new(Fonts::new(dpi)),
            dpi: Cell::new(dpi),
            home: Cell::new((known, work_area(known))),
            grip: Cell::new(None),
            previous: Cell::new(HWND::default()),
            quitting: Cell::new(false),
        });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, &*ui as *const Ui as isize);
        ui.apply_fonts();
        ui.apply_view();
        if known.width == 0 {
            let work = work_area(known);
            let size = ui.size();
            ui.home.set((position::in_corner(work, size.0, size.1), work));
        }
        ui.place();
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

        // Each of these is an extra; the widget works without it.
        let _ = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);
        let _ = RegisterHotKey(
            hwnd,
            HOTKEY,
            MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT,
            u32::from(b'M'),
        );
        watch_stop_event(hwnd);
        Ok(ui)
    }

    fn size(&self) -> (i32, i32) {
        let layout = self.layout.borrow();
        (layout.width, layout.height)
    }

    unsafe fn apply_fonts(&self) {
        let new = Fonts::new(self.dpi.get());
        for (control, font) in [
            (self.headline, new.headline),
            (self.badge, new.small),
            (self.detail, new.body),
            (self.buttons[0], new.body),
            (self.buttons[1], new.body),
        ] {
            SendMessageW(control, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(0));
        }
        // The old ones are deleted only now that no control uses them.
        let old = self.fonts.replace(new);
        drop(old);
    }

    /// Put the current view's text and layout into the controls, and repaint.
    unsafe fn apply_view(&self) {
        let view = self.view.borrow().clone();
        let dpi = self.dpi.get();

        let mut text: Vec<u16> = view.detail.encode_utf16().collect();
        let mut measured = RECT { right: view::detail_width(dpi), ..Default::default() };
        let font = self.fonts.borrow().body;
        let dc = GetDC(self.hwnd);
        let old = SelectObject(dc, font);
        DrawTextW(dc, &mut text, &mut measured, DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX);
        SelectObject(dc, old);
        ReleaseDC(self.hwnd, dc);

        let recording = view.tone == Tone::Recording;
        let layout = view::layout(dpi, measured.bottom, recording, view.buttons.len());
        *self.layout.borrow_mut() = layout.clone();

        set_text(self.hwnd, &view.window_name());
        set_text(self.headline, view.headline);
        set_text(self.badge, view.badge.unwrap_or(""));
        set_text(self.detail, &view.detail);
        put(self.headline, layout.headline);
        put(self.badge, layout.badge);
        put(self.detail, layout.detail);
        for (i, &control) in self.buttons.iter().enumerate() {
            put(control, layout.buttons[i]);
            match view.buttons.get(i) {
                Some(b) => {
                    set_text(control, b.label);
                    let _ = ShowWindow(control, SW_SHOWNA);
                }
                None => {
                    // A hidden control that keeps the focus swallows the keyboard.
                    if GetFocus() == control {
                        self.focus_first();
                    }
                    let _ = ShowWindow(control, SW_HIDE);
                }
            }
        }
        self.repaint();
    }

    /// Give the keyboard to the first button there is.
    unsafe fn focus_first(&self) {
        let none = self.view.borrow().buttons.is_empty();
        let _ = SetFocus(if none { self.hwnd } else { self.buttons[0] });
    }

    unsafe fn repaint(&self) {
        let _ = InvalidateRect(self.hwnd, None, true);
        for control in [self.headline, self.badge, self.detail, self.buttons[0], self.buttons[1]] {
            let _ = InvalidateRect(control, None, true);
        }
    }

    /// Put the window where it belongs, whole, on a screen that exists, above everything
    /// else.
    unsafe fn place(&self) {
        if self.grip.get().is_some() {
            return;
        }
        let (home, home_work) = self.home.get();
        let to = reposition(home, home_work, self.size(), work_area(home));
        *self.shared.rect.lock().unwrap() = to;
        let _ = SetWindowPos(
            self.hwnd,
            HWND_TOPMOST,
            to.x,
            to.y,
            to.width,
            to.height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }

    /// Where on the screen a mouse message happened. On a slow PC the mouse can be
    /// somewhere else by the time the message is dealt with.
    unsafe fn happened_at(&self, lparam: LPARAM) -> POINT {
        let mut at =
            POINT { x: i32::from(lparam.0 as i16), y: i32::from((lparam.0 >> 16) as i16) };
        let _ = ClientToScreen(self.hwnd, &mut at);
        at
    }

    /// While the window is held, keep it under the mouse.
    unsafe fn follow(&self, mouse: POINT) {
        if let Some((dx, dy)) = self.grip.get() {
            let flags = SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER;
            let (x, y) = (mouse.x - dx, mouse.y - dy);
            let _ = SetWindowPos(self.hwnd, None, x, y, 0, 0, flags);
        }
    }

    /// The person let go of the window.
    unsafe fn dropped(&self) {
        let at = window_rect(self.hwnd);
        let work = work_area(at);
        let threshold = view::scale(SNAP_THRESHOLD, self.dpi.get());
        let home = snap_to_edge(at, work, threshold);
        self.home.set((home, work));
        self.place();
        if let Err(e) = position::save(&position::state_dir(), position::WINDOWS_USER, home) {
            tracing::debug!(error = %e, "the widget's position was not saved");
        }
    }

    unsafe fn command(&self, slot: usize) {
        let command = self.view.borrow().buttons.get(slot).map(|b| b.command);
        let Some(command) = command else { return };
        if command == Command::SignOut && self.view.borrow().tone == Tone::Recording {
            let answer = MessageBoxW(
                self.hwnd,
                w!("You are on a call that is being recorded. Signing out ends the recording.\n\nSign out anyway?"),
                w!("MagickVoice Sentinel"),
                MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2 | MB_TOPMOST,
            );
            if answer != IDYES {
                return;
            }
        }
        self.shared.push(command.host_call());
    }

    unsafe fn paint(&self) {
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(self.hwnd, &mut ps);
        let layout = self.layout.borrow().clone();
        let tone = self.view.borrow().tone;
        let palette = Palette::new(tone);
        let all = Rect { x: 0, y: 0, width: layout.width, height: layout.height };
        FillRect(dc, &to_win(all), brush(dc, palette.body));
        FillRect(dc, &to_win(layout.header), brush(dc, palette.header));
        if tone == Tone::Recording {
            let old_brush = SelectObject(dc, HGDIOBJ(brush(dc, palette.header_text).0));
            let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
            let dot = to_win(layout.dot);
            let _ = Ellipse(dc, dot.left, dot.top, dot.right, dot.bottom);
            SelectObject(dc, old_pen);
            SelectObject(dc, old_brush);
        }
        FrameRect(dc, &to_win(all), brush(dc, palette.border));
        let _ = EndPaint(self.hwnd, &ps);
    }

    unsafe fn draw_button(&self, item: &DRAWITEMSTRUCT) {
        let slot = (item.CtlID as i32 - ID_BUTTON) as usize;
        let Some(button) = self.view.borrow().buttons.get(slot).copied() else { return };
        let palette = Palette::new(Tone::Ready);
        let (fill, text) = palette.button(button.primary, item.itemState.0 & ODS_SELECTED.0 != 0);
        let mut area = item.rcItem;
        FillRect(item.hDC, &area, brush(item.hDC, fill));
        FrameRect(item.hDC, &area, brush(item.hDC, palette.border));
        SetTextColor(item.hDC, colorref(text));
        SetBkMode(item.hDC, TRANSPARENT);
        let old = SelectObject(item.hDC, self.fonts.borrow().body);
        let mut label: Vec<u16> = button.label.encode_utf16().collect();
        DrawTextW(item.hDC, &mut label, &mut area, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        SelectObject(item.hDC, old);
        if item.itemState.0 & ODS_FOCUS.0 != 0 && GetForegroundWindow() == self.hwnd {
            let inset = view::scale(3, self.dpi.get());
            let ring = RECT {
                left: item.rcItem.left + inset,
                top: item.rcItem.top + inset,
                right: item.rcItem.right - inset,
                bottom: item.rcItem.bottom - inset,
            };
            let _ = DrawFocusRect(item.hDC, &ring);
        }
    }

    /// Windows is ending the session. Once this returns the process may be killed.
    fn session_ending(&self) {
        self.shared.push(HostCall::Shutdown);
        let finished = self.shared.finished.lock().unwrap();
        let _ = self
            .shared
            .finished_changed
            .wait_timeout_while(finished, SESSION_END_GRACE, |finished| !*finished);
    }

    /// `None` leaves the message to `DefWindowProcW`.
    unsafe fn handle(&self, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        let handled = Some(LRESULT(0));
        match message {
            MSG_VIEW => {
                let view = self.shared.view.lock().unwrap().clone();
                if *self.view.borrow() != view {
                    *self.view.borrow_mut() = view;
                    self.apply_view();
                }
                self.place();
                handled
            }
            MSG_PLACE => {
                let to = *self.shared.rect.lock().unwrap();
                self.home.set((to, work_area(to)));
                self.place();
                handled
            }
            MSG_QUIT => {
                self.quitting.set(true);
                let _ = DestroyWindow(self.hwnd);
                handled
            }
            MSG_STOP_REQUESTED => {
                self.shared.push(HostCall::Shutdown);
                handled
            }

            WM_PAINT => {
                self.paint();
                handled
            }
            // WM_PAINT covers everything.
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_CTLCOLORSTATIC => {
                let dc = HDC(wparam.0 as *mut _);
                let palette = Palette::new(self.view.borrow().tone);
                let (back, text) = if HWND(lparam.0 as *mut _) == self.detail {
                    (palette.body, palette.text)
                } else {
                    (palette.header, palette.header_text)
                };
                SetTextColor(dc, colorref(text));
                SetBkColor(dc, colorref(back));
                Some(LRESULT(brush(dc, back).0 as isize))
            }
            WM_DRAWITEM => {
                self.draw_button(&*(lparam.0 as *const DRAWITEMSTRUCT));
                Some(LRESULT(1))
            }

            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as i32;
                if id == IDOK.0 {
                    // Enter, from IsDialogMessageW.
                    let focus = GetFocus();
                    if self.buttons.contains(&focus) {
                        SendMessageW(focus, BM_CLICK, WPARAM(0), LPARAM(0));
                    }
                } else if id == IDCANCEL.0 {
                    // Escape gives the keyboard back; it does not close anything.
                    let _ = SetForegroundWindow(self.previous.get());
                } else if let Ok(slot) = usize::try_from(id - ID_BUTTON) {
                    if (wparam.0 >> 16) as u32 & 0xFFFF == BN_CLICKED {
                        self.command(slot);
                    }
                }
                handled
            }
            WM_HOTKEY => {
                self.previous.set(GetForegroundWindow());
                let _ = SetForegroundWindow(self.hwnd);
                self.focus_first();
                handled
            }
            WM_MOUSEACTIVATE => Some(LRESULT(MA_NOACTIVATE as isize)),
            // Dragged here and not by answering HTCAPTION, because Windows' own move loop
            // does not show a WS_EX_NOACTIVATE window moving until it is let go. The
            // labels pass their clicks on to this window.
            WM_LBUTTONDOWN => {
                let (pressed, at) = (self.happened_at(lparam), window_rect(self.hwnd));
                self.grip.set(Some((pressed.x - at.x, pressed.y - at.y)));
                SetCapture(self.hwnd);
                handled
            }
            WM_MOUSEMOVE => {
                self.follow(cursor());
                handled
            }
            WM_LBUTTONUP => {
                self.follow(self.happened_at(lparam));
                let _ = ReleaseCapture();
                handled
            }
            // However the drag ended.
            WM_CAPTURECHANGED => {
                if self.grip.take().is_some() {
                    self.dropped();
                }
                handled
            }

            WM_DPICHANGED => {
                self.dpi.set((wparam.0 & 0xFFFF) as u32);
                self.apply_fonts();
                self.apply_view();
                if self.grip.get().is_some() {
                    let (width, height) = self.size();
                    let flags = SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOMOVE;
                    let _ = SetWindowPos(self.hwnd, None, 0, 0, width, height, flags);
                }
                self.place();
                handled
            }
            WM_DISPLAYCHANGE | WM_WTSSESSION_CHANGE => {
                self.place();
                handled
            }
            // The taskbar moved, or high contrast was switched.
            WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_THEMECHANGED => {
                self.place();
                self.repaint();
                None
            }

            // The recording indicator is not the user's to dismiss.
            WM_CLOSE => handled,
            WM_SYSCOMMAND
                if matches!(wparam.0 as u32 & 0xFFF0, SC_CLOSE | SC_MINIMIZE | SC_MAXIMIZE) =>
            {
                handled
            }
            WM_WINDOWPOSCHANGING if !self.quitting.get() => {
                let change = &mut *(lparam.0 as *mut WINDOWPOS);
                change.flags &= !SWP_HIDEWINDOW;
                handled
            }
            WM_SIZE if wparam.0 as u32 == SIZE_MINIMIZED => {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                self.place();
                handled
            }

            WM_QUERYENDSESSION => Some(LRESULT(1)),
            WM_ENDSESSION => {
                if wparam.0 != 0 {
                    self.session_ending();
                }
                handled
            }
            WM_DESTROY => {
                WAIT_TARGET.store(0, Ordering::SeqCst);
                PostQuitMessage(0);
                handled
            }
            _ => None,
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // Null until `Ui::create` has finished building it. The box outlives the window: the
    // thread drops it after WM_DESTROY has ended the message loop.
    let ui = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Ui;
    if let Some(result) = ui.as_ref().and_then(|ui| ui.handle(message, wparam, lparam)) {
        return result;
    }
    DefWindowProcW(hwnd, message, wparam, lparam)
}

unsafe fn set_text(control: HWND, text: &str) {
    let _ = SetWindowTextW(control, &HSTRING::from(text));
}

unsafe fn put(control: HWND, r: Rect) {
    let flags = SWP_NOACTIVATE | SWP_NOZORDER;
    let _ = SetWindowPos(control, None, r.x, r.y, r.width, r.height, flags);
}

/// Turn the service's stop event into a message.
///
/// A message, and not a handle in the loop's own wait, because a message box
/// runs a loop of Windows' own and an upgrade must not have to wait for it.
unsafe fn watch_stop_event(hwnd: HWND) {
    let mut session = 0;
    if ProcessIdToSessionId(std::process::id(), &mut session).is_err() {
        return;
    }
    let name = HSTRING::from(sentinel_service::ipc::stop_event_name(session));
    // Absent when the service did not start us: a developer's machine.
    let Ok(event) = OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, &name) else { return };
    WAIT_TARGET.store(hwnd.0 as isize, Ordering::SeqCst);
    let mut wait = HANDLE::default();
    let registered = RegisterWaitForSingleObject(
        &mut wait,
        event,
        Some(stop_requested),
        None,
        INFINITE,
        WT_EXECUTEINWAITTHREAD | WT_EXECUTEONLYONCE,
    );
    match registered {
        // The wait needs the event for as long as the process lives.
        Ok(()) => {}
        Err(e) => {
            tracing::warn!(error = %e, "the service cannot ask this agent to stop");
            drop(Owned::new(event));
        }
    }
}

unsafe extern "system" fn stop_requested(_context: *mut std::ffi::c_void, _timed_out: BOOLEAN) {
    let hwnd = HWND(WAIT_TARGET.load(Ordering::SeqCst) as *mut _);
    if !hwnd.is_invalid() {
        let _ = PostMessageW(hwnd, MSG_STOP_REQUESTED, WPARAM(0), LPARAM(0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::MutexGuard;
    use std::time::Instant;
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::System::Threading::{
        CreateEventW, GetCurrentProcess, GetGuiResources, ResetEvent, SetEvent, GR_GDIOBJECTS,
    };

    /// One window at a time: GDI objects are counted per process, and there is one stop
    /// event.
    fn alone() -> MutexGuard<'static, ()> {
        static ONE: Mutex<()> = Mutex::new(());
        ONE.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn widget() -> (NativeWidget, HWND) {
        let widget =
            NativeWidget::create(Rect { x: 50, y: 50, width: 300, height: 130 }).unwrap();
        let hwnd = HWND(widget.hwnd as *mut _);
        (widget, hwnd)
    }

    fn signed_in(recording: bool) -> WidgetState {
        WidgetState {
            auth_state: "signed_in".into(),
            capture_state: if recording { "IN_CALL" } else { "IDLE" }.into(),
            message: None,
            recording,
            ..WidgetState::signed_out("")
        }
    }

    fn title(hwnd: HWND) -> String {
        let mut text = [0u16; 200];
        let len = unsafe { GetWindowTextW(hwnd, &mut text) };
        String::from_utf16_lossy(&text[..len as usize])
    }

    /// Wait for the window's thread to have dealt with everything posted so far.
    fn settle(hwnd: HWND) {
        unsafe { SendMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0)) };
    }

    fn wait_for_call(widget: &mut NativeWidget) -> Vec<HostCall> {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            let calls = widget.drain_host_calls();
            if !calls.is_empty() || Instant::now() > until {
                return calls;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_recording_indicator_cannot_be_closed_minimised_or_hidden() {
        let _alone = alone();
        let (mut widget, hwnd) = widget();
        widget.post_state(&signed_in(true)).unwrap();
        settle(hwnd);
        assert_eq!(title(hwnd), "MagickVoice Sentinel: RECORDING");
        unsafe {
            SendMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
            for command in [SC_CLOSE, SC_MINIMIZE] {
                SendMessageW(hwnd, WM_SYSCOMMAND, WPARAM(command as usize), LPARAM(0));
            }
            let _ = ShowWindow(hwnd, SW_HIDE);
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
            widget.hide().unwrap();
            settle(hwnd);
            assert!(IsWindowVisible(hwnd).as_bool());
            assert!(!IsIconic(hwnd).as_bool());
            assert_eq!(window_rect(hwnd), widget.position(), "it is where the agent thinks it is");
        }
    }

    #[test]
    fn a_click_on_sign_in_reaches_the_agent_once() {
        let _alone = alone();
        let (mut widget, hwnd) = widget();
        unsafe {
            let button = GetDlgItem(hwnd, ID_BUTTON).unwrap();
            SendMessageW(button, BM_CLICK, WPARAM(0), LPARAM(0));
            SendMessageW(button, BM_CLICK, WPARAM(0), LPARAM(0));
        }
        assert_eq!(widget.drain_host_calls(), [HostCall::SignIn]);
        widget.post_state(&signed_in(false)).unwrap();
        settle(hwnd);
        unsafe {
            let sign_out = GetDlgItem(hwnd, ID_BUTTON + 1).unwrap();
            SendMessageW(sign_out, BM_CLICK, WPARAM(0), LPARAM(0));
        }
        assert_eq!(widget.drain_host_calls(), [HostCall::SignOut]);
    }

    #[test]
    fn it_can_be_dragged_and_is_found_there_next_time() {
        let _alone = alone();
        let profile = tempfile::tempdir().unwrap();
        std::env::set_var("LOCALAPPDATA", profile.path());
        let (widget, hwnd) = widget();
        let mouse = |message, x: i32, y: i32| unsafe {
            let mut at = POINT { x, y };
            assert!(ScreenToClient(hwnd, &mut at).as_bool());
            let at = LPARAM(((at.y as u16 as isize) << 16) | at.x as u16 as isize);
            SendMessageW(hwnd, message, WPARAM(0), at);
            let rect = window_rect(hwnd);
            (rect.x, rect.y)
        };
        // Moving the mouse across it does nothing.
        unsafe { SetCursorPos(70, 60).unwrap() };
        assert_eq!(mouse(WM_MOUSEMOVE, 70, 60), (50, 50));

        // On a slow PC the mouse has moved on before the window hears that it was pressed.
        unsafe { SetCursorPos(150, 160).unwrap() };
        mouse(WM_LBUTTONDOWN, 60, 60);
        // Windows takes a moment to tell the window's thread where the mouse was put.
        for (x, y) in [(150, 160), (210, 260)] {
            unsafe { SetCursorPos(x, y).unwrap() };
            let until = Instant::now() + Duration::from_secs(5);
            while mouse(WM_MOUSEMOVE, x, y) != (x - 10, y - 10) {
                assert!(Instant::now() < until, "it does not follow the mouse to {x}, {y}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        mouse(WM_LBUTTONUP, 210, 260);
        let left_at = widget.position();
        assert_eq!((left_at.x, left_at.y), (200, 250));
        drop(widget);

        let next_day = NativeWidget::create(position::DEFAULT_RECT).unwrap();
        assert_eq!(next_day.position(), left_at);
    }

    #[test]
    fn a_shift_of_state_changes_leaks_no_gdi_objects() {
        let _alone = alone();
        let (mut widget, hwnd) = widget();
        let count = || unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) };
        let mut cycle = |times: usize| {
            for i in 0..times {
                widget.post_state(&signed_in(i % 2 == 0)).unwrap();
                settle(hwnd);
                unsafe {
                    let _ = windows::Win32::Graphics::Gdi::UpdateWindow(hwnd);
                    SendMessageW(hwnd, WM_THEMECHANGED, WPARAM(0), LPARAM(0));
                }
            }
        };
        cycle(20);
        let before = count();
        cycle(500);
        assert!(count() <= before + 5, "{before} objects grew to {}", count());
    }

    #[test]
    fn windows_waits_for_the_agent_at_logoff_but_not_for_ever() {
        let _alone = alone();
        let (mut widget, hwnd) = widget();
        let window = widget.hwnd;
        let ending = std::thread::spawn(move || {
            let from = Instant::now();
            unsafe {
                SendMessageW(HWND(window as *mut _), WM_ENDSESSION, WPARAM(1), LPARAM(0));
            }
            from.elapsed()
        });
        assert_eq!(wait_for_call(&mut widget), [HostCall::Shutdown]);
        std::thread::sleep(Duration::from_millis(300)); // closing the call
        assert!(!ending.is_finished(), "Windows would have killed the agent by now");
        drop(widget);
        assert!(ending.join().unwrap() < SESSION_END_GRACE);
        assert!(!unsafe { IsWindow(hwnd) }.as_bool());
    }

    #[test]
    fn the_services_stop_event_asks_the_agent_to_shut_down() {
        let _alone = alone();
        let mut session = 0;
        let event = unsafe {
            ProcessIdToSessionId(std::process::id(), &mut session).unwrap();
            let name = HSTRING::from(sentinel_service::ipc::stop_event_name(session));
            Owned::new(CreateEventW(None, true, false, &name).unwrap())
        };
        let (mut widget, _) = widget();
        assert!(widget.drain_host_calls().is_empty());
        unsafe { SetEvent(*event).unwrap() };
        let calls = wait_for_call(&mut widget);
        // The widget's own handle keeps the event alive for the tests after this one.
        unsafe { ResetEvent(*event).unwrap() };
        assert_eq!(calls, [HostCall::Shutdown]);
    }
}
