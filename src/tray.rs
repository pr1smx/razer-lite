//! Native Windows system tray icon with crisp dynamic battery percentage glyph.
//!
//! Runs a dedicated hidden Win32 message-window thread (`GetMessageW`) so tray
//! clicks, context menus, Explorer restarts (`TaskbarCreated`), and icon updates
//! remain responsive even while the main `eframe` window is hidden.

use std::cell::RefCell;
use std::ffi::OsStr;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow,
    SetMenuDefaultItem, ShowWindow, TrackPopupMenu, TranslateMessage, HICON, ICONINFO,
    MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, SW_RESTORE, SW_SHOW, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP,
    WM_NULL, WM_RBUTTONUP, WNDCLASSW,
};

pub const TRAY_WINDOW_CLASS: &str = "MouseLiteTrayClass";
const TRAY_ICON_ID: u32 = 1;

const WM_APP_TRAY_CB: u32 = WM_APP + 1;
const WM_APP_UPDATE_TRAY: u32 = WM_APP + 2;
const WM_APP_BALLOON: u32 = WM_APP + 3;
const WM_APP_QUIT: u32 = WM_APP + 4;

const CMD_SHOW: usize = 1001;
const CMD_REFRESH: usize = 1002;
const CMD_EXIT: usize = 1003;

pub const ICON_SIZE: usize = 32;

#[derive(Debug, Clone, Default)]
pub struct TrayState {
    pub connected: bool,
    pub needs_admin: bool,
    pub sleeping: bool,
    pub charging: bool,
    pub device_name: String,
    pub battery_pct: Option<u8>,
    pub dpi_text: String,
    pub polling_hz: Option<u16>,
}

struct SharedTray {
    state: Mutex<TrayState>,
    balloon: Mutex<Option<(String, String)>>,
    tray_hwnd: AtomicIsize,
    main_hwnd: Arc<AtomicIsize>,
    allow_exit: Arc<AtomicBool>,
    egui_ctx: egui::Context,
    on_refresh: Box<dyn Fn() + Send + Sync>,
}

#[derive(Clone)]
pub struct TrayHandle {
    shared: Arc<SharedTray>,
}

pub struct TrayController {
    handle: TrayHandle,
    join: Option<JoinHandle<()>>,
}

impl TrayHandle {
    pub fn update_state(&self, state: TrayState) {
        if let Ok(mut guard) = self.shared.state.lock() {
            *guard = state;
        }
        let hwnd = self.shared.tray_hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            unsafe { PostMessageW(hwnd, WM_APP_UPDATE_TRAY, 0, 0) };
        }
    }

    pub fn show_balloon(&self, title: impl Into<String>, body: impl Into<String>) {
        if let Ok(mut guard) = self.shared.balloon.lock() {
            *guard = Some((title.into(), body.into()));
        }
        let hwnd = self.shared.tray_hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            unsafe { PostMessageW(hwnd, WM_APP_BALLOON, 0, 0) };
        }
    }

    pub fn shutdown(&self) {
        let hwnd = self.shared.tray_hwnd.swap(0, Ordering::SeqCst);
        if hwnd != 0 {
            unsafe { PostMessageW(hwnd, WM_APP_QUIT, 0, 0) };
        }
    }
}

impl TrayController {
    pub fn spawn(
        egui_ctx: egui::Context,
        main_hwnd: Arc<AtomicIsize>,
        allow_exit: Arc<AtomicBool>,
        on_refresh: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let shared = Arc::new(SharedTray {
            state: Mutex::new(TrayState::default()),
            balloon: Mutex::new(None),
            tray_hwnd: AtomicIsize::new(0),
            main_hwnd,
            allow_exit,
            egui_ctx,
            on_refresh: Box::new(on_refresh),
        });

        let thread_shared = Arc::clone(&shared);
        let join = thread::Builder::new()
            .name("mouse-tray".to_string())
            .spawn(move || tray_thread_main(thread_shared))
            .expect("failed to spawn tray thread");

        Self {
            handle: TrayHandle { shared },
            join: Some(join),
        }
    }

    pub fn handle(&self) -> TrayHandle {
        self.handle.clone()
    }

    pub fn shutdown(&mut self) {
        self.handle.shutdown();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for TrayController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// Per-thread state for the Win32 window procedure.
struct ThreadLocalTray {
    shared: Arc<SharedTray>,
    hwnd: HWND,
    current_icon: HICON,
    taskbar_created_msg: u32,
}

thread_local! {
    static TL_TRAY: RefCell<Option<ThreadLocalTray>> = const { RefCell::new(None) };
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn copy_wide_trunc(dst: &mut [u16], s: &str) {
    dst.fill(0);
    if dst.is_empty() {
        return;
    }
    let max_chars = dst.len() - 1;
    let mut i = 0;
    for unit in s.encode_utf16() {
        if i >= max_chars {
            break;
        }
        dst[i] = unit;
        i += 1;
    }
}

fn make_tooltip(state: &TrayState) -> String {
    if state.needs_admin {
        return "Mouse Lite\n需要管理员权限才能读取鼠标电量".to_string();
    }
    if !state.connected {
        return "Mouse Lite\n未检测到兼容鼠标 (Razer / Corsair)".to_string();
    }
    let name = if state.device_name.is_empty() {
        "Wireless Mouse"
    } else {
        state.device_name.as_str()
    };
    let bat = match state.battery_pct {
        Some(p) if state.charging => format!("{}% (充电中)", p),
        Some(p) if state.sleeping => format!("{}% (休眠)", p),
        Some(p) => format!("{}%", p),
        None if state.sleeping => "休眠中".to_string(),
        None => "--".to_string(),
    };
    let mut parts = vec![format!("电量: {}", bat)];
    if !state.dpi_text.is_empty() {
        parts.push(state.dpi_text.clone());
    }
    if let Some(hz) = state.polling_hz {
        parts.push(format!("{} Hz", hz));
    }
    format!("{}\n{}", name, parts.join(" | "))
}

fn make_menu_header(state: &TrayState) -> String {
    if state.needs_admin {
        return "需要管理员权限".to_string();
    }
    if !state.connected {
        return "未检测到兼容鼠标".to_string();
    }
    let name = if state.device_name.is_empty() {
        "Wireless Mouse"
    } else {
        state.device_name.as_str()
    };
    match (state.battery_pct, state.charging, state.sleeping) {
        (Some(p), true, _) => format!("{} · 电量 {}%（充电中）", name, p),
        (Some(p), false, true) => format!("{} · 电量 {}%（休眠）", name, p),
        (Some(p), false, false) => format!("{} · 电量 {}%", name, p),
        (None, _, true) => format!("{} · 休眠中", name),
        (None, _, false) => format!("{} · 在线", name),
    }
}

fn new_notify_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    nid
}

fn add_or_modify_icon(tl: &mut ThreadLocalTray, is_add: bool) {
    let state = tl
        .shared
        .state
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let bgra = render_battery_bgra(state.battery_pct, state.sleeping, state.connected);
    let new_icon = create_hicon_from_bgra(&bgra, ICON_SIZE as i32);

    let mut nid = new_notify_data(tl.hwnd);
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_APP_TRAY_CB;
    nid.hIcon = new_icon;
    copy_wide_trunc(&mut nid.szTip, &make_tooltip(&state));

    let msg = if is_add { NIM_ADD } else { NIM_MODIFY };
    let ok = unsafe { Shell_NotifyIconW(msg, &nid) };
    if ok == 0 && !is_add {
        // Fallback if icon was missing (e.g. after Explorer restart).
        unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
    }

    if tl.current_icon != 0 && tl.current_icon != new_icon {
        unsafe { DestroyIcon(tl.current_icon) };
    }
    tl.current_icon = new_icon;
}

fn show_balloon_now(tl: &ThreadLocalTray, title: &str, body: &str) {
    let mut nid = new_notify_data(tl.hwnd);
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = NIIF_INFO;
    copy_wide_trunc(&mut nid.szInfoTitle, title);
    copy_wide_trunc(&mut nid.szInfo, body);
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
}

fn delete_icon(tl: &mut ThreadLocalTray) {
    let nid = new_notify_data(tl.hwnd);
    unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
    if tl.current_icon != 0 {
        unsafe { DestroyIcon(tl.current_icon) };
        tl.current_icon = 0;
    }
}

fn restore_main_window(shared: &SharedTray) {
    let hwnd = shared.main_hwnd.load(Ordering::SeqCst);
    if hwnd != 0 {
        unsafe {
            ShowWindow(hwnd, SW_SHOW);
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        }
    }
    shared
        .egui_ctx
        .send_viewport_cmd(egui::ViewportCommand::Visible(true));
    shared
        .egui_ctx
        .send_viewport_cmd(egui::ViewportCommand::Minimized(false));
    shared
        .egui_ctx
        .send_viewport_cmd(egui::ViewportCommand::Focus);
    shared.egui_ctx.request_repaint();
}

fn request_exit(shared: &SharedTray) {
    shared.allow_exit.store(true, Ordering::SeqCst);
    let hwnd = shared.main_hwnd.load(Ordering::SeqCst);
    if hwnd != 0 {
        unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
    }
    shared
        .egui_ctx
        .send_viewport_cmd(egui::ViewportCommand::Close);
    shared.egui_ctx.request_repaint();
}

fn show_context_menu(tl: &ThreadLocalTray) {
    let state = tl
        .shared
        .state
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();

    unsafe {
        let menu = CreatePopupMenu();
        if menu == 0 {
            return;
        }
        let header = to_wide(&make_menu_header(&state));
        let show_txt = to_wide("显示主窗口");
        let refresh_txt = to_wide("立即刷新电量");
        let exit_txt = to_wide("退出程序");

        AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, header.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING, CMD_SHOW, show_txt.as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_REFRESH, refresh_txt.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING, CMD_EXIT, exit_txt.as_ptr());
        SetMenuDefaultItem(menu, CMD_SHOW as u32, 0);

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(tl.hwnd);
        TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_LEFTALIGN,
            pt.x,
            pt.y,
            0,
            tl.hwnd,
            null(),
        );
        PostMessageW(tl.hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_APP_UPDATE_TRAY => {
            TL_TRAY.with(|cell| {
                if let Some(ref mut tl) = *cell.borrow_mut() {
                    add_or_modify_icon(tl, false);
                }
            });
            0
        }
        WM_APP_BALLOON => {
            TL_TRAY.with(|cell| {
                if let Some(ref tl) = *cell.borrow() {
                    let item = tl.shared.balloon.lock().ok().and_then(|mut g| g.take());
                    if let Some((title, body)) = item {
                        show_balloon_now(tl, &title, &body);
                    }
                }
            });
            0
        }
        WM_APP_QUIT => {
            TL_TRAY.with(|cell| {
                if let Some(ref mut tl) = *cell.borrow_mut() {
                    delete_icon(tl);
                }
            });
            DestroyWindow(hwnd);
            0
        }
        WM_APP_TRAY_CB => {
            let evt = (lparam & 0xFFFF) as u32;
            match evt {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                    TL_TRAY.with(|cell| {
                        if let Some(ref tl) = *cell.borrow() {
                            restore_main_window(&tl.shared);
                        }
                    });
                }
                WM_RBUTTONUP => {
                    TL_TRAY.with(|cell| {
                        if let Some(ref tl) = *cell.borrow() {
                            show_context_menu(tl);
                        }
                    });
                }
                _ => {}
            }
            0
        }
        WM_COMMAND => {
            let cmd = wparam & 0xFFFF;
            match cmd {
                CMD_SHOW => {
                    TL_TRAY.with(|cell| {
                        if let Some(ref tl) = *cell.borrow() {
                            restore_main_window(&tl.shared);
                        }
                    });
                }
                CMD_REFRESH => {
                    TL_TRAY.with(|cell| {
                        if let Some(ref tl) = *cell.borrow() {
                            (tl.shared.on_refresh)();
                        }
                    });
                }
                CMD_EXIT => {
                    TL_TRAY.with(|cell| {
                        if let Some(ref mut tl) = *cell.borrow_mut() {
                            delete_icon(tl);
                            request_exit(&tl.shared);
                        }
                    });
                    DestroyWindow(hwnd);
                }
                _ => {}
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        other => {
            let recreated = TL_TRAY.with(|cell| {
                let mut borrow = cell.borrow_mut();
                if let Some(ref mut tl) = *borrow {
                    if tl.taskbar_created_msg != 0 && other == tl.taskbar_created_msg {
                        add_or_modify_icon(tl, true);
                        return true;
                    }
                }
                false
            });
            if recreated {
                0
            } else {
                DefWindowProcW(hwnd, other, wparam, lparam)
            }
        }
    }
}

fn tray_thread_main(shared: Arc<SharedTray>) {
    unsafe {
        let hinst = GetModuleHandleW(null());
        let class_name = to_wide(TRAY_WINDOW_CLASS);
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(tray_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: 0,
            hCursor: 0,
            hbrBackground: 0,
            lpszMenuName: null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            hinst,
            null(),
        );
        if hwnd == 0 {
            return;
        }

        let taskbar_msg_name = to_wide("TaskbarCreated");
        let taskbar_created_msg = RegisterWindowMessageW(taskbar_msg_name.as_ptr());

        let mut tl = ThreadLocalTray {
            shared: Arc::clone(&shared),
            hwnd,
            current_icon: 0,
            taskbar_created_msg,
        };
        add_or_modify_icon(&mut tl, true);

        TL_TRAY.with(|cell| {
            *cell.borrow_mut() = Some(tl);
        });
        shared.tray_hwnd.store(hwnd, Ordering::SeqCst);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        shared.tray_hwnd.store(0, Ordering::SeqCst);
        TL_TRAY.with(|cell| {
            if let Some(ref mut tl) = *cell.borrow_mut() {
                delete_icon(tl);
            }
            *cell.borrow_mut() = None;
        });
    }
}

/// Create a Windows `HICON` from a top-down 32bpp BGRA pixel buffer.
fn create_hicon_from_bgra(bgra: &[u8], size: i32) -> HICON {
    unsafe {
        let mut bi: BITMAPINFO = std::mem::zeroed();
        bi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = size;
        bi.bmiHeader.biHeight = -size; // top-down
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        bi.bmiHeader.biCompression = BI_RGB;

        let mut bits: *mut std::ffi::c_void = null_mut();
        let hbm_color = CreateDIBSection(0, &bi, DIB_RGB_COLORS, &mut bits, 0, 0);
        if hbm_color == 0 || bits.is_null() {
            return 0;
        }
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());

        let hbm_mask = CreateBitmap(size, size, 1, 1, null());
        let ii = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let hicon = CreateIconIndirect(&ii);
        DeleteObject(hbm_color);
        if hbm_mask != 0 {
            DeleteObject(hbm_mask);
        }
        hicon
    }
}

// --- Pure-Rust 32x32 BGRA battery badge renderer ---

fn status_color(pct: Option<u8>, sleeping: bool, connected: bool) -> (u8, u8, u8) {
    if !connected {
        return (0x94, 0xA3, 0xB8); // muted slate
    }
    if sleeping {
        return (0x9C, 0xA3, 0xAF); // gray when asleep
    }
    match pct {
        Some(p) if p > 50 => (0x44, 0xD6, 0x2C),  // Razer green
        Some(p) if p >= 20 => (0xF5, 0x9E, 0x0B), // amber
        Some(_) => (0xEF, 0x44, 0x44),            // red
        None => (0x94, 0xA3, 0xB8),
    }
}

/// 5x7 crisp bitmap font for digits and `-`.
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        '0' => [
            0b01110,
            0b10001,
            0b10011,
            0b10101,
            0b11001,
            0b10001,
            0b01110,
        ],
        '1' => [
            0b00100,
            0b01100,
            0b00100,
            0b00100,
            0b00100,
            0b00100,
            0b01110,
        ],
        '2' => [
            0b01110,
            0b10001,
            0b00001,
            0b00110,
            0b01000,
            0b10000,
            0b11111,
        ],
        '3' => [
            0b01110,
            0b10001,
            0b00001,
            0b00110,
            0b00001,
            0b10001,
            0b01110,
        ],
        '4' => [
            0b00010,
            0b00110,
            0b01010,
            0b10010,
            0b11111,
            0b00010,
            0b00010,
        ],
        '5' => [
            0b11111,
            0b10000,
            0b11110,
            0b00001,
            0b00001,
            0b10001,
            0b01110,
        ],
        '6' => [
            0b00110,
            0b01000,
            0b10000,
            0b11110,
            0b10001,
            0b10001,
            0b01110,
        ],
        '7' => [
            0b11111,
            0b00001,
            0b00010,
            0b00100,
            0b01000,
            0b01000,
            0b01000,
        ],
        '8' => [
            0b01110,
            0b10001,
            0b10001,
            0b01110,
            0b10001,
            0b10001,
            0b01110,
        ],
        '9' => [
            0b01110,
            0b10001,
            0b10001,
            0b01111,
            0b00001,
            0b00010,
            0b01100,
        ],
        '-' => [
            0b00000,
            0b00000,
            0b00000,
            0b11111,
            0b00000,
            0b00000,
            0b00000,
        ],
        _ => [0; 7],
    }
}

/// Narrower 4x7 glyph for `"100"` so 3 digits fit cleanly inside 32px.
fn glyph_4x7_narrow(ch: char) -> (usize, [u8; 7]) {
    match ch {
        '1' => (
            3,
            [
                0b010,
                0b110,
                0b010,
                0b010,
                0b010,
                0b010,
                0b111,
            ],
        ),
        '0' => (
            4,
            [
                0b0110,
                0b1001,
                0b1001,
                0b1001,
                0b1001,
                0b1001,
                0b0110,
            ],
        ),
        _ => (4, [0; 7]),
    }
}

fn set_px(buf: &mut [u8], x: i32, y: i32, r: u8, g: u8, b: u8, a: u8) {
    if x < 0 || y < 0 || x >= ICON_SIZE as i32 || y >= ICON_SIZE as i32 {
        return;
    }
    let idx = (y as usize * ICON_SIZE + x as usize) * 4;
    buf[idx] = b;
    buf[idx + 1] = g;
    buf[idx + 2] = r;
    buf[idx + 3] = a;
}

/// Render a 32x32 top-down BGRA tray badge showing battery percentage + bottom bar.
pub fn render_battery_bgra(pct: Option<u8>, sleeping: bool, connected: bool) -> Vec<u8> {
    let mut buf = vec![0u8; ICON_SIZE * ICON_SIZE * 4];
    let (ar, ag, ab) = status_color(pct, sleeping, connected);
    let (bg_r, bg_g, bg_b) = (0x10u8, 0x14u8, 0x1Au8);

    // Rounded dark card with 1px status border so it pops on both light & dark taskbars.
    let s = ICON_SIZE as f32;
    let radius = 6.0_f32;
    for y in 0..ICON_SIZE {
        for x in 0..ICON_SIZE {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let dx = if fx < radius {
                radius - fx
            } else if fx > s - radius {
                fx - (s - radius)
            } else {
                0.0
            };
            let dy = if fy < radius {
                radius - fy
            } else if fy > s - radius {
                fy - (s - radius)
            } else {
                0.0
            };
            let corner_dist = (dx * dx + dy * dy).sqrt();
            if corner_dist > radius + 0.1 {
                continue;
            }
            let on_edge =
                x == 0 || y == 0 || x == ICON_SIZE - 1 || y == ICON_SIZE - 1 || corner_dist >= radius - 1.1;
            if on_edge {
                set_px(&mut buf, x as i32, y as i32, ar, ag, ab, 255);
            } else {
                set_px(&mut buf, x as i32, y as i32, bg_r, bg_g, bg_b, 255);
            }
        }
    }

    // Determine text color (bright white/tinted for maximum readability).
    let (tr, tg, tb) = if !connected || sleeping {
        (ar, ag, ab)
    } else if pct.is_some_and(|p| p < 20) {
        (0xFF, 0x6B, 0x6B)
    } else {
        (0xF8, 0xFA, 0xFC)
    };

    // Draw percentage text in top area (rows 4..20).
    let text = if !connected {
        "--".to_string()
    } else {
        match pct {
            Some(p) => p.min(100).to_string(),
            None => "--".to_string(),
        }
    };

    if text == "100" {
        // 2x vertical-ish compact draw: scale 2x horizontally? Actually width = (3+1+4+1+4)*2 = 26px!
        let chars = ['1', '0', '0'];
        let total_w: i32 = (3 + 1 + 4 + 1 + 4) * 2; // 26px
        let start_x = (ICON_SIZE as i32 - total_w) / 2;
        let start_y = 5;
        let mut cursor_x = start_x;
        for ch in chars {
            let (cw, rows) = glyph_4x7_narrow(ch);
            for (ry, bits) in rows.iter().enumerate() {
                for cx in 0..cw {
                    if (bits >> (cw - 1 - cx)) & 1 == 1 {
                        for sx in 0..2 {
                            for sy in 0..2 {
                                set_px(
                                    &mut buf,
                                    cursor_x + cx as i32 * 2 + sx,
                                    start_y + ry as i32 * 2 + sy,
                                    tr,
                                    tg,
                                    tb,
                                    255,
                                );
                            }
                        }
                    }
                }
            }
            cursor_x += (cw as i32 + 1) * 2;
        }
    } else {
        // 1 or 2 chars at 2x scale: each char 10x14, gap 2px (total 22px for 2 chars).
        let chars: Vec<char> = text.chars().collect();
        let char_w = 10_i32;
        let gap = 2_i32;
        let total_w = chars.len() as i32 * char_w + (chars.len().saturating_sub(1)) as i32 * gap;
        let start_x = (ICON_SIZE as i32 - total_w) / 2;
        let start_y = 5;
        for (idx, ch) in chars.iter().enumerate() {
            let rows = glyph_5x7(*ch);
            let ox = start_x + idx as i32 * (char_w + gap);
            for (ry, bits) in rows.iter().enumerate() {
                for cx in 0..5 {
                    if (bits >> (4 - cx)) & 1 == 1 {
                        for sx in 0..2 {
                            for sy in 0..2 {
                                set_px(
                                    &mut buf,
                                    ox + cx * 2 + sx,
                                    start_y + ry as i32 * 2 + sy,
                                    tr,
                                    tg,
                                    tb,
                                    255,
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    // Bottom horizontal battery bar (x: 4..28, y: 23..27).
    let bar_x0 = 4_i32;
    let bar_x1 = 28_i32;
    let bar_y0 = 23_i32;
    let bar_y1 = 27_i32;
    let bar_w = bar_x1 - bar_x0;
    let fill_w = if connected {
        pct.map(|p| ((bar_w as f32 * p.min(100) as f32 / 100.0).round() as i32).max(if p > 0 { 2 } else { 0 }))
            .unwrap_or(0)
    } else {
        0
    };
    for y in bar_y0..bar_y1 {
        for x in bar_x0..bar_x1 {
            if x - bar_x0 < fill_w {
                set_px(&mut buf, x, y, ar, ag, ab, 255);
            } else {
                set_px(&mut buf, x, y, 0x26, 0x2E, 0x3A, 255);
            }
        }
    }

    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_icon_dimensions_and_colors() {
        let green = render_battery_bgra(Some(99), false, true);
        assert_eq!(green.len(), ICON_SIZE * ICON_SIZE * 4);
        // Bottom bar leftmost pixel should be Razer green in BGRA order.
        let idx = (24 * ICON_SIZE + 5) * 4;
        assert_eq!((green[idx + 2], green[idx + 1], green[idx]), (0x44, 0xD6, 0x2C));

        let hundred = render_battery_bgra(Some(100), false, true);
        assert_eq!(hundred.len(), ICON_SIZE * ICON_SIZE * 4);
        // Rightmost pixel of bottom bar filled at 100%.
        let idx_end = (24 * ICON_SIZE + 27) * 4;
        assert_eq!(
            (hundred[idx_end + 2], hundred[idx_end + 1], hundred[idx_end]),
            (0x44, 0xD6, 0x2C)
        );

        let low = render_battery_bgra(Some(10), false, true);
        let idx_low = (24 * ICON_SIZE + 5) * 4;
        assert_eq!((low[idx_low + 2], low[idx_low + 1], low[idx_low]), (0xEF, 0x44, 0x44));
    }

    #[test]
    fn tooltip_formats_nicely() {
        let s = TrayState {
            connected: true,
            needs_admin: false,
            sleeping: false,
            charging: false,
            device_name: "Razer Orochi V2 (2.4G)".to_string(),
            battery_pct: Some(99),
            dpi_text: "1600 DPI".to_string(),
            polling_hz: Some(1000),
        };
        assert_eq!(
            make_tooltip(&s),
            "Razer Orochi V2 (2.4G)\n电量: 99% | 1600 DPI | 1000 Hz"
        );

        let c = TrayState {
            connected: true,
            needs_admin: false,
            sleeping: false,
            charging: true,
            device_name: "Corsair M75 AIR Wireless".to_string(),
            battery_pct: Some(81),
            dpi_text: "1200 DPI".to_string(),
            polling_hz: Some(1000),
        };
        assert_eq!(
            make_tooltip(&c),
            "Corsair M75 AIR Wireless\n电量: 81% (充电中) | 1200 DPI | 1000 Hz"
        );
    }

    #[test]
    fn wide_trunc_is_null_terminated() {
        let mut buf = [1u16; 8];
        copy_wide_trunc(&mut buf, "1234567890");
        assert_eq!(buf[7], 0);
        assert_eq!(buf[0], b'1' as u16);
    }
}
