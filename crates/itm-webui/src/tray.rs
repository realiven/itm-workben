//! Win32 原生托盘：独立线程 + 隐藏消息窗口，通过通道通知主循环。
//! 关窗后进程保留、后台同步继续；托盘"退出"才真正结束进程。

use std::sync::mpsc::{self, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::DefWindowProcW;

/// 托盘事件。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEvent {
    /// 左键单击 / 菜单"打开"：重建界面
    Open,
    /// 菜单"退出"：全关
    Exit,
}

pub struct TrayHandle {
    stop: Arc<AtomicBool>,
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// 启动托盘线程，返回句柄。句柄 drop 即通知线程退出。
pub fn spawn_tray(tx: Sender<TrayEvent>) -> Result<TrayHandle, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    std::thread::Builder::new()
        .name("itm-tray".into())
        .spawn(move || tray_thread(stop_thread, tx))
        .map_err(|e| format!("启动托盘线程失败：{e}"))?;
    Ok(TrayHandle { stop })
}

fn tray_thread(stop: Arc<AtomicBool>, tx: Sender<TrayEvent>) {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DestroyMenu, DestroyWindow,
        GetCursorPos, LoadIconW, PeekMessageW, RegisterClassW, SetForegroundWindow, TrackPopupMenu,
        TranslateMessage, UnregisterClassW, DispatchMessageW, MSG, PM_REMOVE,
        TPM_RIGHTBUTTON, WM_APP, WM_COMMAND, WM_LBUTTONUP, WM_RBUTTONUP, WNDCLASSW, WS_EX_NOACTIVATE,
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
            WS_EX_NOACTIVATE, class_name, windows::core::w!(""), Default::default(),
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

        let mut msg = MSG::default();
        while !stop.load(Ordering::SeqCst) {
            if PeekMessageW(&mut msg, HWND(0), 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_APP + 1 {
                    match msg.lParam.0 as u32 {
                        WM_LBUTTONUP => { let _ = tx.send(TrayEvent::Open); }
                        WM_RBUTTONUP => {
                            let menu = CreatePopupMenu().unwrap_or_default();
                            let _ = AppendMenuW(menu, windows::Win32::UI::WindowsAndMessaging::MF_STRING, 1, windows::core::w!("打开工作台"));
                            let _ = AppendMenuW(menu, windows::Win32::UI::WindowsAndMessaging::MF_STRING, 2, windows::core::w!("退出"));
                            let mut pt = windows::Win32::Foundation::POINT::default();
                            let _ = GetCursorPos(&mut pt);
                            let _ = SetForegroundWindow(hwnd);
                            let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, None);
                            let _ = DestroyMenu(menu);
                        }
                        _ => {}
                    }
                } else if msg.message == WM_COMMAND {
                    let cmd = (msg.wParam.0 as u32) & 0xffff;
                    if cmd == 1 { let _ = tx.send(TrayEvent::Open); }
                    else if cmd == 2 { let _ = tx.send(TrayEvent::Exit); }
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

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // 所有消息都在 tray_thread 的 PeekMessage 循环里处理，这里只做默认处理。
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
