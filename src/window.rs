//! The taskbar widget: embedded inside the Windows taskbar (like CodeZeno's
//! monitor), rendering one monthly spend pill. Win32 patterns adapted from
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

// Base (96-dpi) widget size; height is derived from the taskbar when embedded.
const BASE_W: i32 = 200;
const BASE_H: i32 = 34;

const WM_APP_USAGE_UPDATED: u32 = 0x8000 + 1; // WM_APP + 1
const WM_APP_REPOSITION: u32 = 0x8000 + 2;

const TIMER_EMBED_RETRY: usize = 2;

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
    embedded: bool,
    taskbar_hwnd: Option<HWND>,
    _tray_hook: Option<HWINEVENTHOOK>,
    dragging: bool,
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

        APP_STATE = Some(AppState {
            shared: Arc::new(Mutex::new(Shared {
                snapshot: None,
                last_error: None,
            })),
            refresh_now: Arc::new(AtomicBool::new(false)),
            settings: settings::load(),
            taskbar_created_msg,
            embedded: false,
            taskbar_hwnd: None,
            _tray_hook: None,
            dragging: false,
            drag_start_mouse_x: 0,
            drag_start_offset: 0,
        });

        crate::diag::log("registered class; creating window");
        let title = wide(WINDOW_TITLE);
        let hwnd = match CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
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

        if !try_embed(hwnd) {
            crate::diag::log("embed failed; floating fallback + retry timer");
            float_fallback(hwnd);
            SetTimer(hwnd, TIMER_EMBED_RETRY, 5_000, None);
        }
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

// --- Taskbar embedding ---

fn primary_taskbar() -> Option<TaskbarWindow> {
    native_interop::find_taskbars().into_iter().next()
}

/// Reposition callback: the tray-icon area moved/resized (clock tick, icon
/// added, resolution change) — recompute our slot.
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
        let _ = unsafe { PostMessageW(HWND(raw as *mut _), WM_APP_REPOSITION, WPARAM(0), LPARAM(0)) };
    }
}

fn try_embed(hwnd: HWND) -> bool {
    let Some(taskbar) = primary_taskbar() else {
        return false;
    };
    native_interop::embed_in_taskbar(hwnd, taskbar.hwnd);

    let tray_notify = native_interop::find_child_window(taskbar.hwnd, "TrayNotifyWnd");
    let hook = tray_notify.and_then(|tray_hwnd| {
        let thread_id = native_interop::get_window_thread_id(tray_hwnd);
        native_interop::set_tray_event_hook(thread_id, on_tray_location_changed)
    });

    if let Some(s) = state() {
        s.embedded = true;
        s.taskbar_hwnd = Some(taskbar.hwnd);
        s._tray_hook = hook;
    }
    position_embedded(hwnd);
    crate::diag::log("embedded in taskbar");
    true
}

fn widget_size(hwnd: HWND, taskbar_h: i32) -> (i32, i32) {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
    let w = (BASE_W as f32 * scale) as i32;
    let h = (taskbar_h - 12).clamp((24.0 * scale) as i32, (40.0 * scale) as i32);
    (w, h)
}

fn tray_left(taskbar: &TaskbarWindow) -> i32 {
    native_interop::find_child_window(taskbar.hwnd, "TrayNotifyWnd")
        .and_then(native_interop::get_window_rect_safe)
        .map(|r| r.left)
        .unwrap_or(taskbar.rect.right)
}

/// Place the widget inside the taskbar: `tray_offset` px left of the tray icons.
fn position_embedded(hwnd: HWND) {
    let Some(s) = state() else { return };
    let Some(taskbar_hwnd) = s.taskbar_hwnd else { return };
    let Some(rect) = native_interop::get_taskbar_rect(taskbar_hwnd)
        .or_else(|| native_interop::get_window_rect_safe(taskbar_hwnd))
    else {
        return;
    };
    let taskbar = TaskbarWindow {
        hwnd: taskbar_hwnd,
        rect,
    };
    let taskbar_h = rect.bottom - rect.top;
    let (w, h) = widget_size(hwnd, taskbar_h);

    let tray_left_screen = tray_left(&taskbar);
    let max_offset = (tray_left_screen - rect.left - w).max(0);
    let offset = s.settings.tray_offset.clamp(0, max_offset);

    // Child coords are relative to the taskbar's client area.
    let x = (tray_left_screen - rect.left) - w - 8 - offset;
    let y = (taskbar_h - h) / 2;
    native_interop::move_window(hwnd, x.max(0), y, w, h);
}

/// Floating fallback when no taskbar is available (rare; e.g. explorer down).
fn float_fallback(hwnd: HWND) {
    unsafe {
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
    let (x, y) = state()
        .and_then(|s| s.settings.window_x.zip(s.settings.window_y))
        .unwrap_or((100, 100));
    native_interop::move_window(hwnd, x, y, BASE_W, BASE_H);
}

// --- Poll thread ---

fn spawn_poll_thread(hwnd: HWND, shared: Arc<Mutex<Shared>>, refresh_now: Arc<AtomicBool>) {
    let hwnd_raw = hwnd.0 as isize;
    std::thread::spawn(move || {
        let hwnd = HWND(hwnd_raw as *mut _);
        loop {
            let result = poller::poll();
            {
                let mut guard = shared.lock().unwrap();
                match result {
                    Ok(snapshot) => {
                        guard.snapshot = Some(snapshot);
                        guard.last_error = None;
                    }
                    Err(e) => guard.last_error = Some(e),
                }
            }
            unsafe {
                let _ = PostMessageW(hwnd, WM_APP_USAGE_UPDATED, WPARAM(0), LPARAM(0));
            }

            let interval = Duration::from_secs(current_poll_interval().max(10));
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
        // Explorer restarted: our parent window died. Re-embed and re-add tray.
        crate::diag::log("TaskbarCreated received; re-embedding");
        if let Some(s) = state() {
            s.embedded = false;
            s.taskbar_hwnd = None;
        }
        if !try_embed(hwnd) {
            float_fallback(hwnd);
            SetTimer(hwnd, TIMER_EMBED_RETRY, 5_000, None);
        }
        tray::add(hwnd, &tooltip_text());
        return LRESULT(0);
    }

    match msg {
        WM_APP_USAGE_UPDATED => {
            tray::update_tooltip(hwnd, &tooltip_text());
            let _ = InvalidateRect(hwnd, None, true);
            LRESULT(0)
        }
        WM_APP_REPOSITION => {
            if state().map(|s| s.embedded && !s.dragging).unwrap_or(false) {
                position_embedded(hwnd);
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_EMBED_RETRY {
                if try_embed(hwnd) {
                    let _ = KillTimer(hwnd, TIMER_EMBED_RETRY);
                }
            }
            LRESULT(0)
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
        WM_ERASEBKGND => LRESULT(1), // painted in WM_PAINT (avoids flicker)
        WM_LBUTTONDOWN => {
            if let Some(s) = state() {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                s.dragging = true;
                s.drag_start_mouse_x = pt.x;
                s.drag_start_offset = s.settings.tray_offset;
                SetCapture(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let dragging = state().map(|s| s.dragging).unwrap_or(false);
            if dragging {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                if let Some(s) = state() {
                    // Moving the mouse left increases the offset (further from tray).
                    let delta = s.drag_start_mouse_x - pt.x;
                    s.settings.tray_offset = (s.drag_start_offset + delta).max(0);
                }
                if state().map(|s| s.embedded).unwrap_or(false) {
                    position_embedded(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let was_dragging = state().map(|s| s.dragging).unwrap_or(false);
            if was_dragging {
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
        WM_DPICHANGED => {
            if state().map(|s| s.embedded).unwrap_or(false) {
                position_embedded(hwnd);
            }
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
        let _ = AppendMenuW(menu, autostart_flags, IDM_AUTOSTART, PCWSTR::from_raw(autostart.as_ptr()));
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

// --- Painting ---

fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

fn fill_color(percent: f64, stale: bool) -> u32 {
    if stale {
        return rgb(113, 113, 122); // zinc
    }
    if percent >= 90.0 {
        rgb(239, 68, 68) // red
    } else if percent >= 70.0 {
        rgb(245, 158, 11) // amber
    } else {
        rgb(52, 168, 111) // green
    }
}

fn paint(hwnd: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);

        let mut rect = RECT::default();
        let _ = GetClientRect(hwnd, &mut rect);
        let w = rect.right;
        let h = rect.bottom;

        // Double-buffer to avoid flicker inside the taskbar.
        let mem_dc = CreateCompatibleDC(hdc);
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        let old_bmp = SelectObject(mem_dc, bmp);

        // Background: match Win11 dark taskbar closely.
        let bg = CreateSolidBrush(COLORREF(rgb(23, 23, 26)));
        FillRect(mem_dc, &rect, bg);
        let _ = DeleteObject(bg);

        let (text, percent, stale) = {
            match state() {
                Some(state) => {
                    let guard = state.shared.lock().unwrap();
                    match (&guard.snapshot, &guard.last_error) {
                        (Some(s), err) => (
                            format!(
                                "{} / {}  ·  {}",
                                s.used_display(),
                                s.limit_display(),
                                s.percent_display()
                            ),
                            s.percent.unwrap_or(0.0),
                            err.is_some(),
                        ),
                        (None, Some(_)) => ("no data".to_string(), 0.0, true),
                        (None, None) => ("loading…".to_string(), 0.0, false),
                    }
                }
                None => ("loading…".to_string(), 0.0, false),
            }
        };

        // Rounded pill track across the full widget.
        let radius = h; // fully rounded ends
        let track = CreateSolidBrush(COLORREF(rgb(39, 39, 45)));
        let no_pen = GetStockObject(NULL_PEN);
        let old_pen = SelectObject(mem_dc, no_pen);
        let old_brush = SelectObject(mem_dc, track);
        let _ = RoundRect(mem_dc, 0, 0, w, h, radius, radius);

        // Fill: clip to the percentage width, draw the same pill in color.
        let fill_w = ((w as f64) * (percent / 100.0).clamp(0.0, 1.0)) as i32;
        if fill_w > 2 {
            let fill = CreateSolidBrush(COLORREF(fill_color(percent, stale)));
            SelectObject(mem_dc, fill);
            let clip = CreateRectRgn(0, 0, fill_w, h);
            SelectClipRgn(mem_dc, clip);
            let _ = RoundRect(mem_dc, 0, 0, w, h, radius, radius);
            SelectClipRgn(mem_dc, HRGN::default());
            let _ = DeleteObject(clip);
            let _ = DeleteObject(fill);
        }
        SelectObject(mem_dc, old_brush);
        SelectObject(mem_dc, old_pen);
        let _ = DeleteObject(track);

        // Text: Segoe UI, DPI-scaled, centered.
        let dpi = GetDpiForWindow(hwnd);
        let font_h = -((if dpi == 0 { 96 } else { dpi } as i32 * 12) / 96);
        let face = wide("Segoe UI");
        let font = CreateFontW(
            font_h,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            DEFAULT_PITCH.0 as u32,
            PCWSTR::from_raw(face.as_ptr()),
        );
        let old_font = SelectObject(mem_dc, font);
        SetBkMode(mem_dc, TRANSPARENT);
        SetTextColor(
            mem_dc,
            COLORREF(if stale {
                rgb(161, 161, 170)
            } else {
                rgb(244, 244, 245)
            }),
        );
        let mut text_rect = rect;
        let mut text_w: Vec<u16> = text.encode_utf16().collect();
        DrawTextW(
            mem_dc,
            &mut text_w,
            &mut text_rect,
            DT_SINGLELINE | DT_VCENTER | DT_CENTER | DT_END_ELLIPSIS,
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
