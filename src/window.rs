//! The taskbar widget: a topmost popup positioned over the taskbar, next to
//! the tray icons — visually "in" the taskbar. (True SetParent embedding is
//! covered by the Win11 XAML taskbar surface, so like CodeZeno's monitor on
//! Win11 we overlay instead.) Win32 patterns and palette adapted from
//! CodeZeno/Claude-Code-Usage-Monitor (MIT) — see THIRD-PARTY-NOTICES.md.

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::HWINEVENTHOOK;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::native_interop::{self, TaskbarWindow};
use crate::poller::{self, PollError, SpendSnapshot};
use crate::settings::{self, Settings};
use crate::tray;

const CLASS_NAME: &str = "ClaudeMonthlyMonitorWidget";
const WINDOW_TITLE: &str = "Claude Monthly Monitor";

// Base (96-dpi) widget size.
const BASE_W: i32 = 206;
const BASE_H: i32 = 40;

// CodeZeno row geometry (MIT): 10 rounded segments, percent left, days right.
const SEG_W: i32 = 10;
const SEG_H: i32 = 13;
const SEG_GAP: i32 = 1;
const SEG_COUNT: i32 = 10;
const CORNER_RADIUS: i32 = 2;
const PAD: i32 = 6;
const PCT_W: i32 = 36;
const LABEL_MARGIN: i32 = 8;
const BAR_RIGHT_MARGIN: i32 = 6;
const DAYS_W: i32 = 36;

// CodeZeno palette (MIT), theme-aware — Claude terracotta accent (#D97757)
// with light/dark text and track shades. The "background" is a color key:
// pixels painted in it are fully transparent, so the taskbar shows through.
fn key_color(is_dark: bool) -> u32 {
    // Near the taskbar tone per theme, so antialiased text fringes blend in.
    if is_dark {
        rgb((0x1C, 0x1C, 0x1C))
    } else {
        rgb((0xF3, 0xF3, 0xF3))
    }
}

// CodeZeno's row text shades: muted grey on dark, dark grey on light.
fn text_color(is_dark: bool) -> u32 {
    if is_dark {
        rgb((0x88, 0x88, 0x88))
    } else {
        rgb((0x40, 0x40, 0x40))
    }
}

fn dim_color(_is_dark: bool) -> u32 {
    rgb((0x88, 0x88, 0x88))
}

fn track_color(is_dark: bool) -> u32 {
    if is_dark {
        rgb((0x44, 0x44, 0x44))
    } else {
        rgb((0xAA, 0xAA, 0xAA))
    }
}

const WM_APP_USAGE_UPDATED: u32 = 0x8000 + 1; // WM_APP + 1
const WM_APP_REPOSITION: u32 = 0x8000 + 2;

const TIMER_REPOSITION_FALLBACK: usize = 2;

const IDM_REFRESH: usize = 10;
const IDM_AUTOSTART: usize = 11;
const IDM_EXIT: usize = 12;

struct Shared {
    snapshot: Option<SpendSnapshot>,
    last_error: Option<PollError>,
}

struct AppState {
    shared: Arc<Mutex<Shared>>,
    refresh_now: Arc<AtomicBool>,
    settings: Settings,
    taskbar_created_msg: u32,
    is_dark: bool,
    _tray_hook: Option<HWINEVENTHOOK>,
    dragging: bool,
    drag_moved: bool,
    drag_start_mouse_x: i32,
    drag_start_offset: i32,
}

static mut APP_STATE: Option<AppState> = None;
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[allow(static_mut_refs)]
fn state() -> Option<&'static mut AppState> {
    unsafe { APP_STATE.as_mut() }
}

pub fn run() {
    unsafe {
        // Render at native resolution on scaled displays — without this,
        // Windows bitmap-stretches the window and the text looks blurry.
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );

        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class_name = wide(CLASS_NAME);

        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance.into(),
            lpszClassName: PCWSTR::from_raw(class_name.as_ptr()),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let taskbar_created_msg =
            RegisterWindowMessageW(PCWSTR::from_raw(wide("TaskbarCreated").as_ptr()));

        // Seed with the last-known snapshot (marked stale) so a launch during
        // an outage or rate-limit window shows real dollars, not "no data".
        let cached = poller::load_cache();
        let seed_error = cached.as_ref().map(|_| PollError::RequestFailed);
        APP_STATE = Some(AppState {
            shared: Arc::new(Mutex::new(Shared {
                snapshot: cached,
                last_error: seed_error,
            })),
            refresh_now: Arc::new(AtomicBool::new(false)),
            settings: settings::load(),
            taskbar_created_msg,
            is_dark: crate::theme::is_dark_mode(),
            _tray_hook: None,
            dragging: false,
            drag_moved: false,
            drag_start_mouse_x: 0,
            drag_start_offset: 0,
        });

        crate::diag::log("registered class; creating window");
        let title = wide(WINDOW_TITLE);
        let hwnd = match CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
            PCWSTR::from_raw(class_name.as_ptr()),
            PCWSTR::from_raw(title.as_ptr()),
            WS_POPUP,
            0,
            0,
            BASE_W,
            BASE_H,
            HWND::default(),
            HMENU::default(),
            hinstance,
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                crate::diag::log(format!("CreateWindowExW failed: {e:?}"));
                return;
            }
        };
        crate::diag::log("window created");
        MAIN_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
        apply_color_key(hwnd);

        install_tray_hook();
        position_over_taskbar(hwnd);
        // Belt-and-suspenders: reposition periodically in case tray events
        // are missed (e.g. hook install failed).
        SetTimer(hwnd, TIMER_REPOSITION_FALLBACK, 30_000, None);

        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        tray::add(hwnd, "Claude Monthly Monitor: loading…");

        let (shared, refresh_now) = {
            let s = state().unwrap();
            (s.shared.clone(), s.refresh_now.clone())
        };
        spawn_poll_thread(hwnd, shared, refresh_now);
        crate::diag::log("entering message loop");

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).into() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        crate::diag::log("message loop exited");
    }
}

// --- Positioning over the taskbar ---

fn primary_taskbar() -> Option<TaskbarWindow> {
    native_interop::find_taskbars().into_iter().next()
}

/// Make every pixel painted in the theme key color fully transparent.
fn apply_color_key(hwnd: HWND) {
    let is_dark = state().map(|s| s.is_dark).unwrap_or(true);
    unsafe {
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(key_color(is_dark)), 0, LWA_COLORKEY);
    }
}

/// Re-read the system theme; on change, update the color key and repaint.
fn refresh_theme(hwnd: HWND) {
    let new_dark = crate::theme::is_dark_mode();
    let changed = state().map(|s| {
        let changed = s.is_dark != new_dark;
        s.is_dark = new_dark;
        changed
    });
    if changed.unwrap_or(false) {
        apply_color_key(hwnd);
        unsafe {
            let _ = InvalidateRect(hwnd, None, true);
        }
    }
}

unsafe extern "system" fn on_tray_location_changed(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    let raw = MAIN_HWND.load(Ordering::SeqCst);
    if raw != 0 {
        let _ =
            unsafe { PostMessageW(HWND(raw as *mut _), WM_APP_REPOSITION, WPARAM(0), LPARAM(0)) };
    }
}

fn install_tray_hook() {
    let hook = primary_taskbar()
        .and_then(|tb| native_interop::find_child_window(tb.hwnd, "TrayNotifyWnd"))
        .and_then(|tray_hwnd| {
            let thread_id = native_interop::get_window_thread_id(tray_hwnd);
            native_interop::set_tray_event_hook(thread_id, on_tray_location_changed)
        });
    crate::diag::log(format!("tray hook installed: {}", hook.is_some()));
    if let Some(s) = state() {
        s._tray_hook = hook;
    }
}

fn widget_size(hwnd: HWND, taskbar_h: i32) -> (i32, i32) {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
    let w = (BASE_W as f32 * scale) as i32;
    let h = ((BASE_H as f32 * scale) as i32).min(taskbar_h - 4);
    (w, h)
}

fn tray_left(taskbar: &TaskbarWindow) -> i32 {
    native_interop::find_child_window(taskbar.hwnd, "TrayNotifyWnd")
        .and_then(native_interop::get_window_rect_safe)
        .map(|r| r.left)
        .unwrap_or(taskbar.rect.right)
}

/// Overlay the widget on the taskbar band, `tray_offset` px left of the tray
/// icons (screen coordinates — we are a popup, not a child).
fn position_over_taskbar(hwnd: HWND) {
    let Some(s) = state() else { return };
    let Some(taskbar) = primary_taskbar() else {
        // No taskbar (explorer down?) — park at last position; the fallback
        // timer will retry.
        return;
    };
    let taskbar_h = taskbar.rect.bottom - taskbar.rect.top;
    let (w, h) = widget_size(hwnd, taskbar_h);

    let tray_left_screen = tray_left(&taskbar);
    let max_offset = (tray_left_screen - taskbar.rect.left - w - 8).max(0);
    let offset = s.settings.tray_offset.clamp(0, max_offset);

    let x = tray_left_screen - w - 8 - offset;
    let y = taskbar.rect.top + (taskbar_h - h) / 2;
    native_interop::move_window(hwnd, x, y, w, h);
    unsafe {
        // Re-assert topmost without stealing focus.
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

// --- Poll thread ---

fn spawn_poll_thread(hwnd: HWND, shared: Arc<Mutex<Shared>>, refresh_now: Arc<AtomicBool>) {
    let hwnd_raw = hwnd.0 as isize;
    std::thread::spawn(move || {
        let hwnd = HWND(hwnd_raw as *mut _);
        let mut consecutive_failures: u32 = 0;
        loop {
            let result = poller::poll();
            {
                let mut guard = shared.lock().unwrap();
                match result {
                    Ok(snapshot) => {
                        poller::save_cache(&snapshot);
                        guard.snapshot = Some(snapshot);
                        guard.last_error = None;
                        consecutive_failures = 0;
                    }
                    Err(e) => {
                        guard.last_error = Some(e);
                        consecutive_failures = consecutive_failures.saturating_add(1);
                    }
                }
            }
            unsafe {
                let _ = PostMessageW(hwnd, WM_APP_USAGE_UPDATED, WPARAM(0), LPARAM(0));
            }

            // Exponential backoff on failures (60s → 2m → 4m → 8m, cap 10m)
            // so a rate-limited or down endpoint isn't hammered.
            let base = current_poll_interval().max(10);
            let interval_secs = if consecutive_failures == 0 {
                base
            } else {
                (base * 2u64.pow(consecutive_failures.min(4))).min(600)
            };
            let interval = Duration::from_secs(interval_secs);
            let start = std::time::Instant::now();
            while start.elapsed() < interval {
                if refresh_now.swap(false, Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    });
}

fn current_poll_interval() -> u64 {
    state().map(|s| s.settings.poll_interval_secs).unwrap_or(60)
}

// --- Window proc ---

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let taskbar_created = state().map(|s| s.taskbar_created_msg).unwrap_or(0);
    if msg == taskbar_created && msg != 0 {
        // Explorer restarted: re-add tray icon, re-hook, reposition.
        crate::diag::log("TaskbarCreated received; re-adding tray icon");
        tray::add(hwnd, &tooltip_text());
        install_tray_hook();
        position_over_taskbar(hwnd);
        return LRESULT(0);
    }

    match msg {
        WM_APP_USAGE_UPDATED => {
            tray::update_tooltip(hwnd, &tooltip_text());
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_APP_REPOSITION => {
            if state().map(|s| !s.dragging).unwrap_or(true) {
                position_over_taskbar(hwnd);
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_REPOSITION_FALLBACK
                && state().map(|s| !s.dragging).unwrap_or(true)
            {
                refresh_theme(hwnd);
                position_over_taskbar(hwnd);
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            // Fires on light/dark theme switches (ImmersiveColorSet).
            refresh_theme(hwnd);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        tray::WM_APP_TRAY => {
            let event = (lparam.0 as u32) & 0xFFFF;
            if event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
                show_context_menu(hwnd);
            }
            LRESULT(0)
        }
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_LBUTTONDOWN => {
            if let Some(s) = state() {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                s.dragging = true;
                s.drag_moved = false;
                s.drag_start_mouse_x = pt.x;
                s.drag_start_offset = s.settings.tray_offset;
                SetCapture(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if state().map(|s| s.dragging).unwrap_or(false) {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                if let Some(s) = state() {
                    let delta = s.drag_start_mouse_x - pt.x;
                    if delta.abs() > 3 {
                        s.drag_moved = true;
                    }
                    s.settings.tray_offset = (s.drag_start_offset + delta).max(0);
                }
                position_over_taskbar(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if state().map(|s| s.dragging).unwrap_or(false) {
                let _ = ReleaseCapture();
                if let Some(s) = state() {
                    s.dragging = false;
                    settings::save(&s.settings);
                }
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            show_context_menu(hwnd);
            LRESULT(0)
        }
        WM_DPICHANGED | WM_DISPLAYCHANGE => {
            position_over_taskbar(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            tray::remove(hwnd);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

// --- Menu / tooltip ---

fn tooltip_text() -> String {
    let Some(s) = state() else {
        return "Claude Monthly Monitor".to_string();
    };
    let guard = s.shared.lock().unwrap();
    match (&guard.snapshot, &guard.last_error) {
        (Some(snap), None) => format!(
            "Claude monthly spend: {} / {} ({})",
            snap.used_display(),
            snap.limit_display(),
            snap.percent_display()
        ),
        (Some(snap), Some(_)) => format!(
            "STALE — last known: {} / {}",
            snap.used_display(),
            snap.limit_display()
        ),
        (None, Some(e)) => format!("Claude Monthly Monitor: error {e:?}"),
        (None, None) => "Claude Monthly Monitor: loading…".to_string(),
    }
}

fn show_context_menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let autostart_flags = if settings::is_start_with_windows() {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING
        };
        let refresh = wide("Refresh now");
        let autostart = wide("Start with Windows");
        let exit = wide("Exit");
        let _ = AppendMenuW(menu, MF_STRING, IDM_REFRESH, PCWSTR::from_raw(refresh.as_ptr()));
        let _ = AppendMenuW(
            menu,
            autostart_flags,
            IDM_AUTOSTART,
            PCWSTR::from_raw(autostart.as_ptr()),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, IDM_EXIT, PCWSTR::from_raw(exit.as_ptr()));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);

        match cmd.0 as usize {
            IDM_REFRESH => {
                if let Some(s) = state() {
                    s.refresh_now.store(true, Ordering::SeqCst);
                }
            }
            IDM_AUTOSTART => {
                settings::set_start_with_windows(!settings::is_start_with_windows());
            }
            IDM_EXIT => {
                let _ = DestroyWindow(hwnd);
            }
            _ => {}
        }
    }
}

// --- Painting (CodeZeno-style: text row over a slim orange bar) ---

fn rgb(c: (u8, u8, u8)) -> u32 {
    c.0 as u32 | (c.1 as u32) << 8 | (c.2 as u32) << 16
}

fn claude_orange() -> u32 {
    // #D97757 → COLORREF is 0x00BBGGRR
    let (r, g, b) = (0xD9u32, 0x77u32, 0x57u32);
    r | g << 8 | b << 16
}

fn paint(hwnd: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);

        let mut rect = RECT::default();
        let _ = GetClientRect(hwnd, &mut rect);
        let w = rect.right;
        let h = rect.bottom;

        let mem_dc = CreateCompatibleDC(hdc);
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        let old_bmp = SelectObject(mem_dc, bmp);

        let is_dark = state().map(|s| s.is_dark).unwrap_or(true);

        // "Background" = the color key → rendered fully transparent, so the
        // taskbar shows through (no card/box).
        let bg = CreateSolidBrush(COLORREF(key_color(is_dark)));
        FillRect(mem_dc, &rect, bg);
        let _ = DeleteObject(bg);

        // CodeZeno-style single row: percent used, 10 rounded segments, days
        // until the monthly reset. Dollar detail lives in the tray tooltip.
        // `message` (when set) replaces the whole row with a status string.
        let (percent, pct_text, days_text, message, stale) = {
            match state() {
                Some(state) => {
                    let guard = state.shared.lock().unwrap();
                    match (&guard.snapshot, &guard.last_error) {
                        (Some(s), err) => {
                            // Only dim when the reading is meaningfully old —
                            // a minutes-old snapshot during a transient error
                            // still renders normally.
                            let old = s
                                .fetched_at
                                .elapsed()
                                .map(|d| d > Duration::from_secs(30 * 60))
                                .unwrap_or(true);
                            (
                                s.percent.unwrap_or(0.0),
                                s.percent_display(),
                                reset_remaining_text(),
                                None,
                                err.is_some() && old,
                            )
                        }
                        (None, Some(PollError::RateLimited)) => {
                            (0.0, String::new(), String::new(), Some("rate limited"), true)
                        }
                        (None, Some(_)) => {
                            (0.0, String::new(), String::new(), Some("no data"), true)
                        }
                        (None, None) => {
                            (0.0, String::new(), String::new(), Some("loading…"), false)
                        }
                    }
                }
                None => (0.0, String::new(), String::new(), Some("loading…"), false),
            }
        };

        let dpi = GetDpiForWindow(hwnd);
        let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
        let sc = |px: i32| (px as f32 * scale).round() as i32;

        let font_h = -((if dpi == 0 { 96 } else { dpi } as i32 * 12) / 96);
        let face = wide("Segoe UI Variable");
        let font = CreateFontW(
            font_h,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            // ClearType for maximum sharpness (matches the taskbar clock).
            // Its subpixel fringes blend into the key color, which tracks the
            // taskbar tone per theme.
            CLEARTYPE_QUALITY.0 as u32,
            DEFAULT_PITCH.0 as u32,
            PCWSTR::from_raw(face.as_ptr()),
        );
        let old_font = SelectObject(mem_dc, font);
        SetBkMode(mem_dc, TRANSPARENT);
        let row_text_color = if stale {
            dim_color(is_dark)
        } else {
            text_color(is_dark)
        };
        SetTextColor(mem_dc, COLORREF(row_text_color));

        let seg_h = sc(SEG_H);
        let row_y = (h - seg_h) / 2;

        // Status message replaces the whole row (no snapshot to render).
        if let Some(message) = message {
            let mut msg_rect = RECT {
                left: sc(PAD),
                top: row_y,
                right: w - sc(PAD),
                bottom: row_y + seg_h,
            };
            let mut msg_w: Vec<u16> = message.encode_utf16().collect();
            DrawTextW(
                mem_dc,
                &mut msg_w,
                &mut msg_rect,
                DT_SINGLELINE | DT_VCENTER | DT_CENTER,
            );
            SelectObject(mem_dc, old_font);
            let _ = DeleteObject(font);
            let _ = BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
            SelectObject(mem_dc, old_bmp);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(mem_dc);
            let _ = EndPaint(hwnd, &ps);
            return;
        }

        // Percent used, left of the bar (right-aligned against it).
        let mut pct_rect = RECT {
            left: sc(PAD),
            top: row_y,
            right: sc(PAD) + sc(PCT_W),
            bottom: row_y + seg_h,
        };
        let mut pct_w: Vec<u16> = pct_text.encode_utf16().collect();
        DrawTextW(
            mem_dc,
            &mut pct_w,
            &mut pct_rect,
            DT_SINGLELINE | DT_VCENTER | DT_RIGHT,
        );

        // Segmented bar (CodeZeno, MIT): each segment fully filled, empty, or
        // partially filled with the fill clipped to the segment's round rect.
        let accent = if stale { dim_color(is_dark) } else { claude_orange() };
        let track = track_color(is_dark);
        let bar_x = sc(PAD) + sc(PCT_W) + sc(LABEL_MARGIN);
        let seg_w = sc(SEG_W);
        let seg_gap = sc(SEG_GAP).max(1);
        let corner_r = sc(CORNER_RADIUS);
        let percent_clamped = percent.clamp(0.0, 100.0);
        let segment_percent = 100.0 / SEG_COUNT as f64;

        for i in 0..SEG_COUNT {
            let seg_x = bar_x + i * (seg_w + seg_gap);
            let seg_start = (i as f64) * segment_percent;
            let seg_end = seg_start + segment_percent;
            let seg_rect = RECT {
                left: seg_x,
                top: row_y,
                right: seg_x + seg_w,
                bottom: row_y + seg_h,
            };

            if percent_clamped >= seg_end {
                draw_rounded_rect(mem_dc, &seg_rect, accent, corner_r);
            } else if percent_clamped <= seg_start {
                draw_rounded_rect(mem_dc, &seg_rect, track, corner_r);
            } else {
                draw_rounded_rect(mem_dc, &seg_rect, track, corner_r);
                let fraction = (percent_clamped - seg_start) / segment_percent;
                let fill_width = (seg_w as f64 * fraction) as i32;
                if fill_width > 0 {
                    let fill_rect = RECT {
                        left: seg_x,
                        top: row_y,
                        right: seg_x + fill_width,
                        bottom: row_y + seg_h,
                    };
                    let rgn = CreateRoundRectRgn(
                        seg_rect.left,
                        seg_rect.top,
                        seg_rect.right + 1,
                        seg_rect.bottom + 1,
                        corner_r * 2,
                        corner_r * 2,
                    );
                    let _ = SelectClipRgn(mem_dc, rgn);
                    let brush = CreateSolidBrush(COLORREF(accent));
                    FillRect(mem_dc, &fill_rect, brush);
                    let _ = DeleteObject(brush);
                    let _ = SelectClipRgn(mem_dc, HRGN::default());
                    let _ = DeleteObject(rgn);
                }
            }
        }

        // Days remaining, right of the bar.
        let text_x = bar_x + SEG_COUNT * (seg_w + seg_gap) - seg_gap + sc(BAR_RIGHT_MARGIN);
        let mut days_rect = RECT {
            left: text_x,
            top: row_y,
            right: text_x + sc(DAYS_W),
            bottom: row_y + seg_h,
        };
        let mut days_w: Vec<u16> = days_text.encode_utf16().collect();
        DrawTextW(
            mem_dc,
            &mut days_w,
            &mut days_rect,
            DT_SINGLELINE | DT_VCENTER | DT_LEFT,
        );

        SelectObject(mem_dc, old_font);
        let _ = DeleteObject(font);

        let _ = BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(mem_dc);

        let _ = EndPaint(hwnd, &ps);
    }
}

/// Filled rounded rect via a region (CodeZeno, MIT).
fn draw_rounded_rect(hdc: HDC, rect: &RECT, color: u32, radius: i32) {
    unsafe {
        let brush = CreateSolidBrush(COLORREF(color));
        let rgn = CreateRoundRectRgn(
            rect.left,
            rect.top,
            rect.right + 1,
            rect.bottom + 1,
            radius * 2,
            radius * 2,
        );
        let _ = FillRgn(hdc, rgn, brush);
        let _ = DeleteObject(rgn);
        let _ = DeleteObject(brush);
    }
}

/// "21d" / "5h" until the monthly spend reset (1st of next month, UTC).
fn reset_remaining_text() -> String {
    let Some(reset) = poller::next_month_reset_utc() else {
        return String::new();
    };
    match reset.duration_since(std::time::SystemTime::now()) {
        Ok(d) => {
            let days = d.as_secs() / 86_400;
            if days >= 1 {
                format!("{days}d")
            } else {
                format!("{}h", (d.as_secs() / 3_600).max(1))
            }
        }
        Err(_) => String::new(),
    }
}
