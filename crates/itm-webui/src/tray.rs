//! Win32 原生托盘：独立线程 + 隐藏消息窗口，通过通道通知主循环。
//! 左键与菜单「打开」只显示唯一页面；「关闭」退出，「重启」拉起新进程，
//! 「检查更新」在后台联网验签并把结果显示成托盘气泡（不弹任何窗口）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{DefWindowProcW, WM_APP};

use crate::update_service::UpdateService;

/// 托盘隐藏消息窗口类名（单实例唤起也靠它 FindWindowW）。
pub const TRAY_CLASS_NAME: &str = "ITMWebTrayClass";
/// 第二个实例启动时发给已有实例的唤起消息。
pub const WM_APP_TRAY_ACTIVATE: u32 = WM_APP + 2;
/// 通知区点击由系统用 SendMessage 直接送进窗口过程，PeekMessage 循环收不到；
/// 窗口过程把它转成这条消息投递到队列，交给唯一的消息循环统一处理。
const WM_APP_TRAY_FORWARDED: u32 = WM_APP + 3;

const CMD_OPEN: u32 = 1;
const CMD_EXIT: u32 = 2;
const CMD_RESTART: u32 = 3;
const CMD_CHECK_UPDATE: u32 = 4;

/// 托盘事件。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEvent {
    /// 左键单击 / 菜单"打开"：显示或重建唯一界面
    Open,
    /// 菜单"关闭"：全关
    Exit,
    /// 菜单"重启"：拉起新进程后退出
    Restart,
}

fn menu_command(cmd: u32) -> Option<TrayEvent> {
    match cmd {
        CMD_OPEN => Some(TrayEvent::Open),
        CMD_EXIT => Some(TrayEvent::Exit),
        CMD_RESTART => Some(TrayEvent::Restart),
        _ => None,
    }
}

pub struct TrayHandle {
    stop: Arc<AtomicBool>,
}

// 退出路径（托盘关闭/重启、自动更新重启）必须同步等托盘线程删掉图标，
// 否则 process::exit 会抢在 NIM_DELETE 前执行，通知区留下点不动的死图标。
static TRAY_STOP: OnceLock<Arc<AtomicBool>> = OnceLock::new();
static TRAY_JOIN: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

/// 同步停掉托盘：置停止信号并 join 线程，确保 NIM_DELETE 执行完再退出进程。
/// 可在任意线程调用，重复调用安全。
pub fn shutdown_tray() {
    if let Some(stop) = TRAY_STOP.get() {
        stop.store(true, Ordering::SeqCst);
    }
    if let Ok(mut guard) = TRAY_JOIN.lock() {
        if let Some(join) = guard.take() {
            let _ = join.join();
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// 启动托盘线程，返回句柄。句柄 drop 即通知线程退出。
pub fn spawn_tray(tx: Sender<TrayEvent>, update: Arc<UpdateService>) -> Result<TrayHandle, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let join = std::thread::Builder::new()
        .name("itm-tray".into())
        .spawn(move || tray_thread(stop_thread, tx, update))
        .map_err(|e| format!("启动托盘线程失败：{e}"))?;
    let _ = TRAY_STOP.set(stop.clone());
    if let Ok(mut guard) = TRAY_JOIN.lock() {
        *guard = Some(join);
    }
    Ok(TrayHandle { stop })
}

/// 只在检测到上次进程非正常退出（崩溃/被强杀）时调用一次：
/// 通知区可能残留一个点不动的空壳图标，发一次 TaskbarCreated 让资源管理器清空通知区、
/// 各程序重挂图标；随后本程序再挂上自己的图标。正常退出时完全不触发。
pub fn clear_stale_icons() {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, RegisterWindowMessageW, SendMessageTimeoutW, SMTO_ABORTIFHUNG,
    };
    unsafe {
        let msg = RegisterWindowMessageW(windows::core::w!("TaskbarCreated"));
        if msg != 0 {
            let mut result = 0usize;
            let _ = SendMessageTimeoutW(
                HWND_BROADCAST,
                msg,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                1000,
                Some(&mut result),
            );
        }
    }
    crate::trace("已刷新通知区，清掉上次残留的托盘空壳");
}

/// 可靠把托盘隐藏窗口置前，保证 TrackPopupMenu 弹出的菜单能收到点击。
/// 后台线程直接 SetForegroundWindow 常被 Windows 前台锁拒绝，
/// 临时 AttachThreadInput 到当前前台线程即可绕开该限制。
unsafe fn bring_to_front(hwnd: HWND) {
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId, SetForegroundWindow,
    };
    let fg = GetForegroundWindow();
    let cur = GetCurrentThreadId();
    let fg_tid = if fg.0 != 0 { GetWindowThreadProcessId(fg, None) } else { 0 };
    let attached = fg_tid != 0 && fg_tid != cur && AttachThreadInput(cur, fg_tid, true).as_bool();
    let _ = SetForegroundWindow(hwnd);
    if attached {
        let _ = AttachThreadInput(cur, fg_tid, false);
    }
}

fn tray_thread(stop: Arc<AtomicBool>, tx: Sender<TrayEvent>, update: Arc<UpdateService>) {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD,
        NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DestroyMenu, DestroyWindow,
        DispatchMessageW, GetCursorPos, LoadIconW, MF_STRING, PeekMessageW, PostMessageW,
        RegisterClassW, TrackPopupMenu, TranslateMessage, UnregisterClassW,
        MSG, PM_REMOVE, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_COMMAND, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP,
        WNDCLASSW,
    };

    unsafe {
        let class_name = windows::core::w!("ITMWebTrayClass");
        let hmod = GetModuleHandleW(None).unwrap_or_default();
        let mut wc = WNDCLASSW::default();
        wc.lpfnWndProc = Some(wnd_proc);
        wc.hInstance = HINSTANCE(hmod.0);
        wc.lpszClassName = class_name;
        if RegisterClassW(&wc) == 0 {
            let _ = tx.send(TrayEvent::Open); // 让主循环至少能起来
            return;
        }
        let hwnd = CreateWindowExW(
            Default::default(), class_name, windows::core::w!(""), Default::default(),
            0, 0, 0, 0, HWND(0), None, HINSTANCE(hmod.0), None,
        );
        if hwnd.0 == 0 {
            let _ = UnregisterClassW(class_name, hmod);
            return;
        }
        // 资源 ID 1 = assets/app.ico（联齐消防），由 itm.rc 嵌入 exe。
        let icon = LoadIconW(HINSTANCE(hmod.0), windows::core::PCWSTR(1usize as *const u16)).unwrap_or_default();
        let mut data = NOTIFYICONDATAW::default();
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = 1;
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        data.uCallbackMessage = WM_APP + 1;
        data.hIcon = icon;
        let tip: Vec<u16> = "联齐消防工作台".encode_utf16().chain(std::iter::once(0)).collect();
        data.szTip[..tip.len()].copy_from_slice(&tip);
        let _ = Shell_NotifyIconW(NIM_ADD, &data);

        let checking = Arc::new(AtomicBool::new(false));
        // 菜单命令统一处理。右键菜单改用 TPM_RETURNCMD 直接拿选中项，
        // 不再让模态菜单卡住下面这条唯一的 PeekMessage 循环（否则左键消息会一直排队）。
        let handle_cmd = |cmd: u32| {
            if let Some(ev) = menu_command(cmd) {
                crate::trace(&format!("托盘菜单：{:?}", ev));
                let _ = tx.send(ev);
            } else if cmd == CMD_CHECK_UPDATE {
                if !checking.swap(true, Ordering::SeqCst) {
                    let update = update.clone();
                    let tx = tx.clone();
                    let stop = stop.clone();
                    let checking = checking.clone();
                    let _ = std::thread::Builder::new()
                        .name("itm-update-check".into())
                        .spawn(move || {
                            check_update_and_notify(update, hwnd, stop, checking, tx);
                        });
                }
            }
        };
        let mut msg = MSG::default();
        while !stop.load(Ordering::SeqCst) {
            if PeekMessageW(&mut msg, HWND(0), 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_APP_TRAY_FORWARDED {
                    match msg.lParam.0 as u32 {
                        WM_LBUTTONUP => {
                            crate::trace("托盘左键：打开页面");
                            let _ = tx.send(TrayEvent::Open);
                        }
                        WM_RBUTTONUP => {
                            crate::trace("托盘右键：弹出菜单");
                            let menu = CreatePopupMenu().unwrap_or_default();
                            let _ = AppendMenuW(menu, MF_STRING, CMD_OPEN as usize, windows::core::w!("打开"));
                            let _ = AppendMenuW(menu, MF_STRING, CMD_EXIT as usize, windows::core::w!("关闭"));
                            let _ = AppendMenuW(menu, MF_STRING, CMD_RESTART as usize, windows::core::w!("重启"));
                            let _ = AppendMenuW(menu, MF_STRING, CMD_CHECK_UPDATE as usize, windows::core::w!("检查更新"));
                            let mut pt = windows::Win32::Foundation::POINT::default();
                            let _ = GetCursorPos(&mut pt);
                            bring_to_front(hwnd);
                            // TPM_RETURNCMD：菜单不跑自己的模态循环，选中命令直接返回，
                            // 本线程的消息循环不中断，左键消息不会被卡在队列里。
                            let cmd = TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_RETURNCMD, pt.x, pt.y, 0, hwnd, None);
                            let _ = DestroyMenu(menu);
                            // 菜单消失需要一次空消息，否则下次右键可能不弹出。
                            let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
                            crate::trace(&format!("托盘菜单返回：cmd={}", cmd.0));
                            if cmd.as_bool() {
                                handle_cmd((cmd.0 as u32) & 0xffff);
                            }
                        }
                        _ => {}
                    }
                } else if msg.message == WM_APP_TRAY_ACTIVATE {
                    crate::trace("单实例：唤起已有页面");
                    let _ = tx.send(TrayEvent::Open);
                } else if msg.message == WM_COMMAND {
                    handle_cmd((msg.wParam.0 as u32) & 0xffff);
                }
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            } else {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        let _ = Shell_NotifyIconW(NIM_DELETE, &data);
        let _ = DestroyWindow(hwnd);
        let _ = UnregisterClassW(class_name, hmod);
    }
}

fn check_update_and_notify(
    update: Arc<UpdateService>,
    hwnd: HWND,
    stop: Arc<AtomicBool>,
    checking: Arc<AtomicBool>,
    tx: Sender<TrayEvent>,
) {
    let latest = update.latest_version_force();
    checking.store(false, Ordering::SeqCst);
    if stop.load(Ordering::SeqCst) {
        return;
    }
    match latest {
        Some(v) if itm_sync::update::version_newer(&v, env!("CARGO_PKG_VERSION")) => {
            crate::trace(&format!("托盘检查更新：发现新版本 v{v}"));
            show_balloon(hwnd, "发现新版本", &format!("发现新版本 v{v}，请在设置中更新"));
            let _ = tx.send(TrayEvent::Open);
        }
        Some(v) => {
            crate::trace(&format!("托盘检查更新：已是最新版本 v{v}"));
            show_balloon(hwnd, "已是最新版本", &format!("当前已是最新版本 v{v}"));
        }
        None => {
            crate::trace("托盘检查更新：检查失败");
            show_balloon(hwnd, "检查更新失败", "暂时连不上更新服务器，请稍后重试");
        }
    }
}

fn show_balloon(hwnd: HWND, title: &str, text: &str) {
    use windows::Win32::UI::Shell::{Shell_NotifyIconW, NIF_INFO, NIM_MODIFY, NOTIFYICONDATAW, NIIF_INFO};
    let mut info = NOTIFYICONDATAW::default();
    info.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    info.hWnd = hwnd;
    info.uID = 1;
    info.uFlags = NIF_INFO;
    info.Anonymous.uTimeout = 8000;
    info.dwInfoFlags = NIIF_INFO;
    let t: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let s: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let tn = t.len().min(info.szInfoTitle.len());
    let sn = s.len().min(info.szInfo.len());
    info.szInfoTitle[..tn].copy_from_slice(&t[..tn]);
    info.szInfo[..sn].copy_from_slice(&s[..sn]);
    unsafe { let _ = Shell_NotifyIconW(NIM_MODIFY, &info); }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // 通知区图标的点击/悬停由系统用 SendMessage 同步送进窗口过程，不会进入
    // PeekMessage 队列。若在这里只做 DefWindowProc，点击就石沉大海（真人点没反应、
    // 直接 PostMessage 却有日志，正是这个原因）。把回调消息原样转发到队列，
    // 交给 tray_thread 里唯一的处理循环，两条投递路径统一。
    if msg == WM_APP + 1 {
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                hwnd,
                WM_APP_TRAY_FORWARDED,
                wparam,
                lparam,
            );
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_commands_map_to_events() {
        assert_eq!(menu_command(CMD_OPEN), Some(TrayEvent::Open));
        assert_eq!(menu_command(CMD_EXIT), Some(TrayEvent::Exit));
        assert_eq!(menu_command(CMD_RESTART), Some(TrayEvent::Restart));
        assert_eq!(menu_command(CMD_CHECK_UPDATE), None); // 由托盘线程处理
        assert_eq!(menu_command(99), None);
    }
}
