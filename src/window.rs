//! The taskbar widget: a small always-on-top window rendering one monthly
//! spend bar. Win32 patterns adapted from CodeZeno/Claude-Code-Usage-Monitor
//! (MIT) — see THIRD-PARTY-NOTICES.md.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::{SHAppBarMessage, ABM_GETTASKBARPOS, APPBARDATA};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::poller::{self, PollError, SpendSnapshot};
use crate::settings::{self, Settings};
use crate::tray;

const CLASS_NAME: &str = "ClaudeMonthlyMonitorWidget";
const WINDOW_TITLE: &str = "Claude Monthly Monitor";

// Base (96-dpi) widget size; scaled by the window's DPI.
const BASE_W: i32 = 230;
const BASE_H: i32 = 34;

const TIMER_POLL_KICK: usize = 1;

const WM_APP_USAGE_UPDATED: u32 = 0x8000 + 1; // WM_APP + 1

// Menu command IDs
const IDM_REFRESH: usize = 10;
const IDM_AUTOSTART: usize = 11;
const IDM_EXIT: usize = 12;

struct Shared {
    snapshot: Option<SpendSnapshot>,
    last_error: Option<PollError>,
    last_success: Option<SystemTime>,
}

struct AppState {
    shared: Arc<Mutex<Shared>>,
    refresh_now: Arc<AtomicBool>,
    settings: Settings,
    taskbar_created_msg: u32,
}

static mut APP_STATE: Option<AppState> = None;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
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

        let shared = Arc::new(Mutex::new(Shared {
            snapshot: None,
            last_error: None,
            last_success: None,
        }));
        let refresh_now = Arc::new(AtomicBool::new(false));
        let settings = settings::load();

        // Explorer broadcasts this when it (re)starts; we re-add the tray icon.
        let taskbar_created_msg = RegisterWindowMessageW(PCWSTR::from_raw(wide("TaskbarCreated").as_ptr()));

        APP_STATE = Some(AppState {
            shared: shared.clone(),
            refresh_now: refresh_now.clone(),
            settings,
            taskbar_created_msg,
        });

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
            Err(_) => return,
        };

        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 235, LWA_ALPHA);
        position_window(hwnd);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        tray::add(hwnd, "Claude Monthly Monitor: loading…");

        spawn_poll_thread(hwnd, shared, refresh_now);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).into() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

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
                        guard.last_success = Some(snapshot.fetched_at);
                        guard.snapshot = Some(snapshot);
                        guard.last_error = None;
                    }
                    Err(e) => guard.last_error = Some(e),
                }
            }
            unsafe {
                let _ = PostMessageW(hwnd, WM_APP_USAGE_UPDATED, WPARAM(0), LPARAM(0));
            }

            // Sleep in short ticks so "Refresh now" reacts quickly.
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
    unsafe {
        #[allow(static_mut_refs)]
        APP_STATE
            .as_ref()
            .map(|s| s.settings.poll_interval_secs)
            .unwrap_or(60)
    }
}

/// Place the widget just above the taskbar's right end (or restore saved pos).
fn position_window(hwnd: HWND) {
    unsafe {
        #[allow(static_mut_refs)]
        let state = APP_STATE.as_ref();
        let (w, h) = scaled_size(hwnd);

        if let Some(state) = state {
            if let (Some(x), Some(y)) = (state.settings.window_x, state.settings.window_y) {
                let _ = MoveWindow(hwnd, x, y, w, h, true);
                return;
            }
        }

        let mut abd = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            ..Default::default()
        };
        let got_taskbar = SHAppBarMessage(ABM_GETTASKBARPOS, &mut abd) != 0;
        let (x, y) = if got_taskbar {
            // Bottom taskbar assumed for default placement; user can drag anywhere.
            (abd.rc.right - w - 16, abd.rc.top - h - 8)
        } else {
            (100, 100)
        };
        let _ = MoveWindow(hwnd, x, y, w, h, true);
    }
}

fn scaled_size(hwnd: HWND) -> (i32, i32) {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
    (
        (BASE_W as f32 * scale) as i32,
        (BASE_H as f32 * scale) as i32,
    )
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    #[allow(static_mut_refs)]
    let taskbar_created = APP_STATE
        .as_ref()
        .map(|s| s.taskbar_created_msg)
        .unwrap_or(0);
    if msg == taskbar_created && msg != 0 {
        // Explorer restarted — re-register the tray icon (CodeZeno's fix).
        tray::add(hwnd, &tooltip_text());
        return LRESULT(0);
    }

    match msg {
        WM_APP_USAGE_UPDATED => {
            tray::update_tooltip(hwnd, &tooltip_text());
            let _ = InvalidateRect(hwnd, None, false);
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
        WM_NCHITTEST => {
            // Whole surface drags the window.
            LRESULT(HTCAPTION as isize)
        }
        WM_RBUTTONUP => {
            show_context_menu(hwnd);
            LRESULT(0)
        }
        WM_EXITSIZEMOVE => {
            save_position(hwnd);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            position_window(hwnd);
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

fn tooltip_text() -> String {
    unsafe {
        #[allow(static_mut_refs)]
        let Some(state) = APP_STATE.as_ref() else {
            return "Claude Monthly Monitor".to_string();
        };
        let guard = state.shared.lock().unwrap();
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
}

fn show_context_menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let autostart_flags = if settings::is_start_with_windows() {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING
        };
        let _ = AppendMenuW(menu, MF_STRING, IDM_REFRESH, PCWSTR::from_raw(wide("Refresh now").as_ptr()));
        let _ = AppendMenuW(menu, autostart_flags, IDM_AUTOSTART, PCWSTR::from_raw(wide("Start with Windows").as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, IDM_EXIT, PCWSTR::from_raw(wide("Exit").as_ptr()));

        let mut pt = Default::default();
        let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt);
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
                #[allow(static_mut_refs)]
                if let Some(state) = APP_STATE.as_ref() {
                    state.refresh_now.store(true, Ordering::SeqCst);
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

fn save_position(hwnd: HWND) {
    unsafe {
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_ok() {
            #[allow(static_mut_refs)]
            if let Some(state) = APP_STATE.as_mut() {
                state.settings.window_x = Some(rect.left);
                state.settings.window_y = Some(rect.top);
                settings::save(&state.settings);
            }
        }
    }
}

fn bar_color(percent: f64, stale: bool) -> u32 {
    if stale {
        return rgb(120, 120, 120);
    }
    if percent >= 90.0 {
        rgb(239, 68, 68) // red
    } else if percent >= 70.0 {
        rgb(245, 158, 11) // amber
    } else {
        rgb(34, 197, 94) // green
    }
}

fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

fn paint(hwnd: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);

        let mut rect = RECT::default();
        let _ = GetClientRect(hwnd, &mut rect);
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;

        // Background
        let bg = CreateSolidBrush(COLORREF(rgb(24, 24, 27)));
        FillRect(hdc, &rect, bg);
        let _ = DeleteObject(bg);

        let (text, percent, stale) = {
            #[allow(static_mut_refs)]
            let state = APP_STATE.as_ref();
            match state {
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
                        (None, Some(e)) => (format!("{e:?}"), 0.0, true),
                        (None, None) => ("loading…".to_string(), 0.0, false),
                    }
                }
                None => ("loading…".to_string(), 0.0, false),
            }
        };

        // Progress fill
        let fill_w = ((w as f64) * (percent / 100.0).clamp(0.0, 1.0)) as i32;
        if fill_w > 0 {
            let fill_rect = RECT {
                left: 0,
                top: h - 4,
                right: fill_w,
                bottom: h,
            };
            let brush = CreateSolidBrush(COLORREF(bar_color(percent, stale)));
            FillRect(hdc, &fill_rect, brush);
            let _ = DeleteObject(brush);
        }

        // Text
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(
            hdc,
            COLORREF(if stale {
                rgb(150, 150, 150)
            } else {
                rgb(235, 235, 235)
            }),
        );
        let mut text_rect = RECT {
            left: 10,
            top: 0,
            right: w - 10,
            bottom: h - 4,
        };
        let mut text_w: Vec<u16> = text.encode_utf16().collect();
        DrawTextW(
            hdc,
            &mut text_w,
            &mut text_rect,
            DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_END_ELLIPSIS,
        );

        let _ = EndPaint(hwnd, &ps);
    }
}
