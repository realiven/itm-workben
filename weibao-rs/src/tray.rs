//! Windows 托盘图标与菜单。

use crate::store::AppState;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, OnceLock};

use windows_sys::Win32::Foundation::{LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW,
    DestroyIcon, GetCursorPos, GetMessageW, LoadCursorW, LoadImageW, PostMessageW, PostQuitMessage,
    RegisterClassW, SetForegroundWindow, TrackPopupMenu, TranslateMessage, IDC_ARROW,
    IMAGE_ICON, LR_DEFAULTSIZE, LR_LOADFROMFILE, MF_DISABLED, MF_GRAYED, MF_SEPARATOR, MF_STRING,
    MSG, TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_COMMAND, WM_DESTROY,
    WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
};

static TRAY_URL: OnceLock<String> = OnceLock::new();
static TRAY_STATE: OnceLock<Arc<AppState>> = OnceLock::new();
static TRAY_ICON_OK: AtomicBool = AtomicBool::new(false);
static ICON_PATH: OnceLock<std::path::PathBuf> = OnceLock::new();
/// 托盘隐藏窗口句柄。关网页时直接在这里删图标并结束托盘消息循环，
/// 不依赖进程退出后的系统清理（否则任务栏会残留一个“幽灵图标”）。
static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);

unsafe fn load_app_icon() -> windows_sys::Win32::UI::WindowsAndMessaging::HICON {
    if let Some(p) = ICON_PATH.get() {
        let w = wide(&p.to_string_lossy());
        let h = LoadImageW(
            std::ptr::null_mut(),
            w.as_ptr(),
            IMAGE_ICON,
            0,
            0,
            LR_LOADFROMFILE | LR_DEFAULTSIZE,
        );
        if !h.is_null() {
            return h as windows_sys::Win32::UI::WindowsAndMessaging::HICON;
        }
        log(&format!("托盘：自定义图标加载失败（{}），改用系统图标", p.display()));
    }
    windows_sys::Win32::UI::WindowsAndMessaging::LoadIconW(
        std::ptr::null_mut(),
        windows_sys::Win32::UI::WindowsAndMessaging::IDI_APPLICATION,
    )
}

const MENU_OPEN: u32 = 1001;
const MENU_RESTART: u32 = 1002;
const MENU_EXIT: u32 = 1003;
const WM_TRAY: u32 = WM_APP + 1;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn copy_wide(dst: &mut [u16], s: &str) {
    let w: Vec<u16> = s.encode_utf16().collect();
    let take = w.len().min(dst.len().saturating_sub(1));
    dst[..take].copy_from_slice(&w[..take]);
    if !dst.is_empty() {
        dst[take] = 0;
    }
}

fn log(msg: &str) {
    if let Some(state) = TRAY_STATE.get() {
        crate::api::log(state, msg);
    }
}

fn state_root() -> std::path::PathBuf {
    TRAY_STATE
        .get()
        .map(|s| s.root.clone())
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

fn remove_instance_info() {
    if let Some(state) = TRAY_STATE.get() {
        let _ = std::fs::remove_file(state.root.join(".instance.json"));
    }
}

/// 关网页时调用：删托盘图标、结束托盘消息循环。
/// 直接在主窗口线程里删图标，避免进程先退出、图标却留在任务栏。
pub fn shutdown() {
    let hwnd = TRAY_HWND.swap(0, Ordering::SeqCst);
    if hwnd != 0 {
        unsafe {
            remove_icon(hwnd as windows_sys::Win32::Foundation::HWND);
            PostMessageW(
                hwnd as windows_sys::Win32::Foundation::HWND,
                WM_DESTROY,
                0,
                0,
            );
        }
    }
}

fn open_workbench() {
    if let Some(_url) = TRAY_URL.get() {
        log("托盘：打开工作台");
        // 只允许一个网页窗口：把已有内嵌窗口叫回前台，不再另开浏览器页面。
        if !crate::window::request_show() {
            log("托盘：窗口尚未就绪，稍后再点一次");
        }
    }
}

fn restart_app() {
    log("托盘：重启工作台");
    #[cfg(windows)]
    crate::browser::close_workbench_browser(&state_root());
    let state = TRAY_STATE.get().cloned();
    let _guard = state.as_ref().map(|s| s.lock_writes());
    let _export_guard = state.as_ref().map(|s| s.lock_exports());
    let ok = match std::env::current_exe() {
        Ok(exe) => {
            let mut args: Vec<String> = std::env::args()
                .skip(1)
                .filter(|a| a != "--no-tray" && !a.starts_with("--restart-wait"))
                .collect();
            args.push("--restart-wait".to_string());
            // 重启应在新的普通实例里继续显示托盘，而不是继承测试/无托盘开关。
            args.retain(|a| a != "--no-shortcut");
            std::process::Command::new(exe).args(args).spawn().is_ok()
        }
        Err(_) => false,
    };
    if ok {
        remove_instance_info();
        std::process::exit(0);
    }
    log("托盘：重启失败，未退出当前进程");
}

fn exit_app() {
    log("托盘：完全退出");
    #[cfg(windows)]
    crate::browser::close_workbench_browser(&state_root());
    let state = TRAY_STATE.get().cloned();
    let _guard = state.as_ref().map(|s| s.lock_writes());
    let _export_guard = state.as_ref().map(|s| s.lock_exports());
    remove_instance_info();
    std::process::exit(0);
}

fn handle_menu(id: u32) {
    match id {
        MENU_OPEN => open_workbench(),
        MENU_RESTART => restart_app(),
        MENU_EXIT => exit_app(),
        _ => {}
    }
}

unsafe fn show_menu(hwnd: windows_sys::Win32::Foundation::HWND) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    // 顶部先放一行禁用的程序名当标题，再分隔开操作项。
    let title = wide("联齐消防工作台");
    AppendMenuW(
        menu,
        MF_STRING | MF_DISABLED | MF_GRAYED,
        0,
        title.as_ptr(),
    );
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    let open = wide("打开");
    let restart = wide("重启");
    let exit = wide("关闭");
    AppendMenuW(menu, MF_STRING, MENU_OPEN as usize, open.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_RESTART as usize, restart.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_EXIT as usize, exit.as_ptr());

    let mut pt: POINT = std::mem::zeroed();
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
        pt.x,
        pt.y,
        0,
        hwnd,
        std::ptr::null(),
    );
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);
    if cmd != 0 {
        handle_menu(cmd as u32);
    }
}

unsafe fn remove_icon(hwnd: windows_sys::Win32::Foundation::HWND) {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    Shell_NotifyIconW(NIM_DELETE, &mut nid);
    TRAY_ICON_OK.store(false, Ordering::Relaxed);
}

unsafe extern "system" fn wnd_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAY => {
            let event = lparam as u32;
            if event == WM_LBUTTONUP {
                open_workbench();
            } else if event == WM_RBUTTONUP {
                show_menu(hwnd);
            }
            0
        }
        WM_COMMAND => {
            handle_menu((wparam & 0xffff) as u32);
            0
        }
        WM_DESTROY => {
            remove_icon(hwnd);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn run_message_loop() {
    let hinst = GetModuleHandleW(std::ptr::null());
    let class_name = wide("ItmHubTrayWindow");
    let mut wc: WNDCLASSW = std::mem::zeroed();
    wc.lpfnWndProc = Some(wnd_proc);
    wc.hInstance = hinst;
    let app_icon = load_app_icon();
    wc.hIcon = app_icon;
    wc.hCursor = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
    wc.lpszClassName = class_name.as_ptr();
    if RegisterClassW(&wc) == 0 {
        // 类已存在时也继续尝试创建窗口。
    }
    let title = wide("联齐消防工作台");
    let hwnd = CreateWindowExW(
        0,
        class_name.as_ptr(),
        title.as_ptr(),
        WS_OVERLAPPED,
        0,
        0,
        0,
        0,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        hinst,
        std::ptr::null_mut(),
    );
    if hwnd.is_null() {
        log("托盘：创建隐藏窗口失败");
        return;
    }
    TRAY_HWND.store(hwnd as isize, Ordering::SeqCst);

    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = app_icon;
    copy_wide(&mut nid.szTip, "联齐消防工作台");
    let ok = Shell_NotifyIconW(NIM_ADD, &mut nid) != 0;
    TRAY_ICON_OK.store(ok, Ordering::Relaxed);
    if ok {
        log("托盘：图标已创建");
    } else {
        log("托盘：图标创建失败");
    }

    let mut msg: MSG = std::mem::zeroed();
    while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    remove_icon(hwnd);
    if !app_icon.is_null() {
        DestroyIcon(app_icon);
    }
}

pub fn start(url: String, state: Arc<AppState>, icon_path: std::path::PathBuf) {
    let _ = TRAY_URL.set(url);
    let _ = TRAY_STATE.set(state);
    let _ = ICON_PATH.set(icon_path);
    std::thread::spawn(|| {
        let _ = std::panic::catch_unwind(|| unsafe { run_message_loop() });
    });
}
