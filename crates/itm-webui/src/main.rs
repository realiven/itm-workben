//! 联齐消防工作台 · 网页界面宿主
//!
//! 旧版 v1.5.10 的前端 + 新版天花板内核。界面与后端同进程，
//! 全部请求走 WebView2 自定义协议 `itm://localhost/...`，不监听任何 TCP 端口。
//!
//! 生命周期：关窗只释放界面（drop WebView 关闭 WebView2 进程），进程与后台同步保留；
//! 托盘"打开"重建 WebView，托盘"关闭"才真正结束进程。
//! 同一数据目录只允许一个进程：单实例锁 + 托盘唤起；无控制台窗口（GUI 子系统）。

#![cfg_attr(windows, windows_subsystem = "windows")]

use itm_webui::adapter::AppState;
use itm_webui::bridge::{data_dir, parse_uri, static_resource, Request, Response};
use itm_webui::instance::{self, Acquire};
use itm_webui::trace;
use itm_webui::tray::{spawn_tray, TrayEvent};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::Arc;
use tao::{
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoop},
    window::WindowBuilder,
};
use wry::{WebView, WebViewBuilder};

/// 等指定进程退出（自动更新重启时，新进程先等旧进程释放同步端口与数据库锁）。
#[cfg(windows)]
fn wait_process_exit(pid: u32, timeout: std::time::Duration) -> bool {
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else {
            return false;
        };
        let rc = WaitForSingleObject(handle, timeout.as_millis() as u32);
        let _ = CloseHandle(handle);
        rc == WAIT_OBJECT_0
    }
}

#[cfg(not(windows))]
fn wait_process_exit(_pid: u32, _timeout: std::time::Duration) -> bool {
    false
}

/// 更新看门狗：盯到新版本确认更新就自行退出；只有它在确认前崩溃才回滚。
/// 不再用 INFINITE 一直陪着主进程——那会让任务管理器里永远多出一个同名进程。
fn watch_update_process(pid: u32, root: &std::path::Path) -> Result<(), String> {
    #[cfg(windows)]
    let mut target_gone = false;
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
        unsafe {
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, false, pid)
                .map_err(|e| format!("打开新版本进程失败：{e}"))?;
            loop {
                let rc = WaitForSingleObject(handle, 500);
                if rc == WAIT_OBJECT_0 {
                    target_gone = true; // 主进程已终止，下面按 pending 决定是否回滚
                    break;
                }
                // 主进程建好界面后会删掉 pending；看到它消失就说明更新成功，看门狗立即收工。
                if itm_sync::update::pending_version(root).is_none() {
                    break;
                }
            }
            let _ = CloseHandle(handle);
        }
    }
    #[cfg(not(windows))]
    let target_gone = false;
    std::thread::sleep(std::time::Duration::from_millis(300));
    if target_gone && itm_sync::update::pending_version(root).is_some() {
        let _ = itm_sync::update::rollback_pending(root);
    }
    Ok(())
}

/// 新版本启动时先起看门狗等待本进程退出；窗口真正显示后才确认更新。
/// 中途崩溃没确认时，看门狗会把旧文件还原回去。
fn spawn_update_watch(root: &std::path::Path) {
    let Ok(exe) = std::env::current_exe() else { return };
    let pid = std::process::id().to_string();
    let root_text = root.to_string_lossy().to_string();
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["--update-watch", &pid, &root_text]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    if let Err(e) = cmd.spawn() {
        trace(&format!("更新看门狗启动失败：{e}"));
    }
}

/// 关窗后把工作集还给系统（旧原生界面同款做法），托盘常驻只留下必要的内核与同步。
#[cfg(windows)]
fn trim_working_set() {
    use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

#[cfg(not(windows))]
fn trim_working_set() {}

/// 取 Windows 工作区（任务栏上方的可用矩形，物理像素），用于把窗口完整摆在屏内。
#[cfg(windows)]
fn primary_work_area() -> Option<(i32, i32, i32, i32)> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SPI_GETWORKAREA,
    };
    let mut rc = RECT::default();
    unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut rc as *mut RECT as *mut std::ffi::c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        ).ok()?;
    }
    Some((rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top))
}

#[cfg(not(windows))]
fn primary_work_area() -> Option<(i32, i32, i32, i32)> {
    None
}

/// 用 Win32 直接量窗口真实外框（物理像素）。tao 的 outer_size() 在窗口尚未映射时
/// 返回的是缓存旧值，高 DPI 下会拿到放大数倍的错误尺寸，窗口就会被任务栏遮住。
#[cfg(windows)]
fn window_outer_rect(w: &tao::window::Window) -> Option<(i32, i32, i32, i32)> {
    use tao::platform::windows::WindowExtWindows;
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    let mut rc = RECT::default();
    unsafe {
        GetWindowRect(HWND(w.hwnd()), &mut rc).ok()?;
    }
    Some((rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top))
}

#[cfg(not(windows))]
fn window_outer_rect(_w: &tao::window::Window) -> Option<(i32, i32, i32, i32)> {
    None
}

fn main() -> wry::Result<()> {
    // 无控制台窗口：panic 也写运行日志，不能靠 stderr 排查。
    std::panic::set_hook(Box::new(|info| {
        trace(&format!("PANIC: {info}"));
    }));
    let args: Vec<String> = std::env::args().collect();
    // 更新看门狗模式：只等目标进程退出并按需回滚，不建窗口、不初始化数据。
    if let Some(pos) = args.iter().position(|a| a == "--update-watch") {
        if let (Some(pid), Some(root)) = (
            args.get(pos + 1).and_then(|p| p.parse::<u32>().ok()),
            args.get(pos + 2),
        ) {
            let _ = watch_update_process(pid, std::path::Path::new(root));
        }
        return Ok(());
    }
    // 自动更新重启模式：先等旧进程完全退出，再初始化界面与同步服务。
    let has_wait_pid = args.iter().position(|a| a == "--wait-pid").is_some();
    if let Some(pos) = args.iter().position(|a| a == "--wait-pid") {
        if let Some(pid) = args.get(pos + 1).and_then(|p| p.parse::<u32>().ok()) {
            wait_process_exit(pid, std::time::Duration::from_secs(30));
        }
    }

    trace("启动：计算数据目录");
    let data_dir = data_dir();
    trace(&format!("数据目录：{}", data_dir.display()));
    // 单实例互斥必须早于数据加载/更新/同步端口绑定，防止第二个进程并发写库或多开页面。
    let _single = match if has_wait_pid {
        instance::acquire_after_restart(&data_dir)
    } else {
        instance::acquire(&data_dir)
    } {
        Ok(Acquire::First(guard)) => {
            // 上次进程被强杀/崩溃时，通知区可能残留点不动的空壳图标，启动时清一次。
            if guard.abandoned {
                itm_webui::tray::clear_stale_icons();
            }
            guard
        }
        Ok(Acquire::AlreadyRunning) => {
            trace("已有实例在运行，本次启动退出");
            return Ok(());
        }
        Err(e) => {
            trace(&format!("单实例检查失败，为避免多开已退出：{e}"));
            return Ok(());
        }
    };
    // 程序根目录：数据目录的上级（默认就是 exe 所在目录）。
    let root = data_dir
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| data_dir.clone());
    let current_version = env!("CARGO_PKG_VERSION");
    // 启动更新自检：待确认版本等于当前版本 → 起看门狗（窗口显示后再确认）；
    // 否则处理上次中断安装的恢复 / 未起来的新版本回滚。
    match itm_sync::update::pending_info(&root) {
        Some((pending_ver, _)) if pending_ver == current_version => {
            spawn_update_watch(&root);
            trace(&format!("更新：v{current_version} 待确认，看门狗已启动"));
        }
        _ => match itm_sync::update::startup_check(&root, current_version) {
            Ok(Some(msg)) => trace(&format!("更新启动检查：{msg}")),
            Ok(None) => {}
            Err(e) => trace(&format!("更新启动检查失败：{e}")),
        },
    }
    match itm_sync::update::cleanup_updates(&root) {
        Ok(n) if n > 0 => trace(&format!("清理更新残留 {n} 个")),
        _ => {}
    }
    let state = Arc::new(AppState::new(data_dir.clone()));
    trace("Dataset 已加载");
    // 启动时清掉上次同步中断留下的对象库临时分块（用户暂停/取消同步后可能残留）。
    if let Ok(blobs) = itm_sync::blob::BlobStore::new(&data_dir.join("blobs")) {
        let removed = blobs.cleanup_temp();
        if removed > 0 {
            trace(&format!("清理对象库临时分块 {removed} 个"));
        }
    }

    // 离屏/自动化测试：ITM_OFFSCREEN=1 时窗口移到屏幕外，不打扰用户。
    let offscreen = std::env::var("ITM_OFFSCREEN").map(|v| v == "1").unwrap_or(false);

    // 启动同步服务（幂等；仅非离屏实例监听端口，避免测试占用 7837/7838）。
    // ITM_FORCE_SYNC=1 供双实例离屏自动化验证使用（不启托盘，只启同步监听）。
    let sync_enabled = !offscreen
        || std::env::var("ITM_TEST_TRAY").map(|v| v == "1").unwrap_or(false)
        || std::env::var("ITM_FORCE_SYNC").map(|v| v == "1").unwrap_or(false);
    if sync_enabled {
        if let Some(sync) = &state.sync {
            match sync.start() {
                Ok(()) => trace("同步服务已启动"),
                Err(e) => trace(&format!("同步服务启动失败：{e}")),
            }
        }
    }

    // 自检模式：离屏启动 N 毫秒后自动退出（自动化验证界面加载用）。
    let selftest = std::env::var("ITM_SELFTEST_MS")
        .ok().and_then(|v| v.parse::<u128>().ok()).map(|_| std::time::Instant::now());
    let selftest_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // 自定义脚本把结果写进 window.__probeResult，读到后置位并退出。
    let selftest_result_done = Arc::new(std::sync::atomic::AtomicBool::new(false));

    trace("创建事件循环与窗口");
    let event_loop = EventLoop::new();
    let window = WindowBuilder::new()
        .with_title("联齐消防工作台")
        .with_window_icon(tao::window::Icon::from_rgba(
            include_bytes!("../assets/app-64.rgba").to_vec(), 64, 64,
        ).ok())
        .with_inner_size(tao::dpi::LogicalSize::new(1200.0, 760.0))
        .with_visible(false)
        .build(&event_loop)
        .unwrap();
    // ITM_TEST_GEOMETRY=1：离屏实例也计算窗口尺寸/位置（验证不被任务栏遮挡），
    // 算完仍移回屏外，不打扰用户。
    let geometry_test = std::env::var("ITM_TEST_GEOMETRY").map(|v| v == "1").unwrap_or(false);
    if offscreen && !geometry_test {
        window.set_outer_position(tao::dpi::PhysicalPosition::new(-6000, -6000));
    } else {
        // 首次打开默认居中，并且完整落在"任务栏以上"的可用区域内。
        // 显示器、窗口、工作区统一用物理像素，避免 DPI 缩放导致偏移；
        // 高 DPI 下逻辑尺寸会被放大、窄屏也可能超宽，超出可用区时按比例缩小。
        if let Some(monitor) = window.current_monitor() {
            let mp = monitor.position();
            let ms = monitor.size();
            let taskbar = primary_work_area()
                .map(|(_, _, _, h)| (ms.height as i32 - h).max(0))
                .unwrap_or(0);
            let avail_w = (ms.width as i32 - 40).max(400);
            let avail_h = (ms.height as i32 - taskbar - 40).max(300);
            // 用 Win32 量真实外框，算出标题栏/边框占用的尺寸。
            let sf = monitor.scale_factor();
            let inner = window.inner_size();
            let (_, _, cur_w, cur_h) = window_outer_rect(&window)
                .unwrap_or((0, 0, (inner.width as f64 * sf) as i32, (inner.height as f64 * sf) as i32));
            let frame_w = (cur_w as i64 - (inner.width as f64 * sf) as i64).max(0) as u32;
            let frame_h = (cur_h as i64 - (inner.height as f64 * sf) as i64).max(0) as u32;
            // 期望内容区按物理像素直接设定，杜绝逻辑尺寸被 DPI 放大到屏外。
            let want_w = ((1200.0 * sf) as u32)
                .min(avail_w.saturating_sub(frame_w as i32) as u32)
                .max(400);
            let want_h = ((760.0 * sf) as u32)
                .min(avail_h.saturating_sub(frame_h as i32) as u32)
                .max(300);
            window.set_inner_size(tao::dpi::PhysicalSize::new(want_w, want_h));
            let (_, _, mut ww, mut wh) = window_outer_rect(&window)
                .unwrap_or((0, 0, (want_w + frame_w) as i32, (want_h + frame_h) as i32));
            // 边框估算有误差时再按比例收一次，保证完整落在可用区内。
            if ww > avail_w || wh > avail_h {
                let scale = (avail_w as f64 / ww as f64).min(avail_h as f64 / wh as f64);
                let fit_w = ((want_w as f64 * scale) as u32).max(400);
                let fit_h = ((want_h as f64 * scale) as u32).max(300);
                window.set_inner_size(tao::dpi::PhysicalSize::new(fit_w, fit_h));
                let (_, _, rw, rh) = window_outer_rect(&window).unwrap_or((
                    0, 0, fit_w as i32 + frame_w as i32, fit_h as i32 + frame_h as i32,
                ));
                ww = rw.min(avail_w);
                wh = rh.min(avail_h);
            }
            let x = (mp.x + (avail_w - ww) / 2 + 20).max(mp.x + 20);
            let y = (mp.y + (avail_h - wh) / 2 + 20).max(mp.y + 20);
            let _ = window.set_outer_position(tao::dpi::PhysicalPosition::new(x, y));
            trace(&format!(
                "窗口定位：外框 {ww}x{wh}，可用区 {avail_w}x{avail_h}，任务栏 {taskbar}px"
            ));
            if offscreen {
                // 测试实例：几何已算完并写入日志，移回屏外，不打扰用户。
                window.set_outer_position(tao::dpi::PhysicalPosition::new(-6000, -6000));
            }
        }
    }

    // 定位完成（含离屏移到屏幕外）后再显示窗口，避免先以默认位置在屏幕内闪一下再跳动。
    window.set_visible(true);

    // 托盘：仅非离屏实例启用。关窗只释放界面，进程与后台同步保留；托盘"关闭"才全关。
    let (tray_tx, tray_rx) = mpsc::channel::<TrayEvent>();
    // ITM_TEST_TRAY=1 允许离屏测试托盘逻辑（自动化验证用，不打扰用户）。
    let tray_enabled = (!offscreen && selftest.is_none())
        || std::env::var("ITM_TEST_TRAY").map(|v| v == "1").unwrap_or(false);
    let _tray_handle = if tray_enabled {
        let tray_title = format!("ITMWebTray_{}", itm_webui::instance::instance_tag(&data_dir));
        match spawn_tray(tray_tx, tray_title) {
            Ok(h) => { trace("托盘已启动"); Some(h) }
            Err(e) => { trace(&format!("托盘启动失败：{e}")); None }
        }
    } else { None };

    // 构建 WebView 的闭包（供首次与重建共用）。
    //
    // 必须用「异步」自定义协议：同步协议在 WebView2 的通信线程上就地执行，
    // 导出/备份这类几十秒的长请求会把该线程占死，连 `/api/progress` 都进不来——
    // 用户看到的就是"界面卡住、进度条不动"。异步版把请求丢到独立线程，
    // 通信线程立刻返回，进度轮询才能照常进行。
    // WebView2 用户数据统一放 data/webview/，程序根目录不再散落 itm-workben.exe.WebView2/。
    let build_webview_data_dir = data_dir.join("webview");
    let build_webview = move |window: &tao::window::Window, st: &Arc<AppState>| -> wry::Result<WebView> {
        let state_for_bridge = st.clone();
        let mut web_context = wry::WebContext::new(Some(build_webview_data_dir.clone()));
        let wb = WebViewBuilder::new(window)
            .with_web_context(&mut web_context)
            .with_asynchronous_custom_protocol("itm".into(), move |request, responder| {
                let st = state_for_bridge.clone();
                dispatch_protocol_request(request, st, responder);
            });
        // 仅供 debug 自动化测试使用：打开 WebView2 CDP 调试端口以注入真实文件拖拽（正式 release 不编译此段）。
        #[cfg(all(windows, debug_assertions))]
        let wb = {
            use wry::WebViewBuilderExtWindows;
            match std::env::var("ITM_CDP_DEBUG_PORT") {
                Ok(port) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => wb.with_additional_browser_args(format!(
                    "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --remote-debugging-port={port} --remote-allow-origins=*"
                )),
                _ => wb,
            }
        };
        wb.with_url("itm://localhost/index.html").build()
    };

    let mut webview: Option<WebView> = Some(build_webview(&window, &state)?);
    // 更新确认不在 WebView 刚创建时提前执行（此刻首屏 JS 尚未加载成功、看门狗不应解散），
    // 改为前端首次成功拉到 /api/projects（界面真正可用）后再确认（见 handle_request）。
    // 桌面快捷方式：首次启动自检（单实例已保证每进程一次；离屏/自检不碰用户桌面）。
    // 用户手动删掉后不再自动补建，帮助页按钮可随时显式重建。
    // ITM_TEST_SHORTCUT=1 供离屏实测验证启动钩子，桌面由 ITM_SHORTCUT_DESKTOP 重定向。
    let shortcut_test = std::env::var("ITM_TEST_SHORTCUT").map(|v| v == "1").unwrap_or(false);
    if (!offscreen && selftest.is_none()) || shortcut_test {
        if itm_webui::shortcut::ensure_desktop_shortcut(&data_dir, current_version, false) {
            trace("桌面快捷方式已就绪");
        } else {
            trace("桌面快捷方式未创建（不影响启动，可在帮助页点按钮重试）");
        }
    }
    trace("WebView 已创建，进入事件循环");

    // 托盘「退出 / 重启」若遇到后台任务正在跑：先挂起退出意图并拒绝新任务提交，等收尾完成再真正退出。
    // 仅存在于用户主动点了退出后的有界等待期（最多 60 秒），平时为 None，绝不产生空闲轮询。
    let mut pending_tray_exit: Option<(u8, std::time::Instant)> = None;

    event_loop.run(move |event, _, control_flow| {
        // 有托盘或自检时周期性醒来检查事件；否则纯事件驱动（空闲为零）。
        if _tray_handle.is_some() || selftest.is_some() {
            *control_flow = ControlFlow::WaitUntil(std::time::Instant::now() + std::time::Duration::from_millis(100));
        } else {
            *control_flow = ControlFlow::Wait;
        }

        if let Some((action_kind, requested_at)) = pending_tray_exit {
            *control_flow = ControlFlow::WaitUntil(std::time::Instant::now() + std::time::Duration::from_millis(150));
            let busy = state.tasks.active_count() > 0
                || state.update.status_snapshot().get("running").and_then(|v| v.as_bool()).unwrap_or(false);
            if !busy || requested_at.elapsed() >= std::time::Duration::from_secs(60) {
                pending_tray_exit = None;
                if action_kind == 2 {
                    match itm_webui::update_service::spawn_restart_process() {
                        Ok(()) => {
                            trace("托盘重启：后台任务已收尾，新进程已拉起");
                            itm_webui::tray::shutdown_tray();
                            itm_webui::instance::clear_run_marker(&data_dir);
                            *control_flow = ControlFlow::Exit;
                            return;
                        }
                        Err(e) => {
                            trace(&format!("托盘重启失败：{e}"));
                            state.shutting_down.store(false, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                } else {
                    trace("托盘关闭：后台任务已收尾，进程退出");
                    itm_webui::tray::shutdown_tray();
                    itm_webui::instance::clear_run_marker(&data_dir);
                    *control_flow = ControlFlow::Exit;
                    return;
                }
            }
        }

        // 自检逻辑（离屏自动化验证用）
        if let Some(start) = selftest {
            let elapsed = start.elapsed().as_millis();
            {
                static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
                let prev = LAST.load(Ordering::Relaxed);
                if prev == u64::MAX || (elapsed as u64) / 1000 != prev {
                    LAST.store((elapsed as u64) / 1000, Ordering::Relaxed);
                    trace(&format!("自检 tick：{elapsed} ms"));
                }
            }
            let custom_js = std::env::var("ITM_SELFTEST_JS")
                .ok()
                .and_then(|p| std::fs::read_to_string(p).ok());

            // 自定义脚本模式：每轮注入（脚本自带 __probeStarted 守卫只跑一次），
            // 再读 window.__probeResult；读到结果就落盘并退出。
            // 脚本是 async，evaluate 的返回值只能是 Promise（序列化成 {}），
            // 所以结果走 window 变量而不是返回值。
            if let Some(js) = custom_js {
                if elapsed >= 2500 && webview.is_some() {
                    if let Some(wv) = &webview {
                        if elapsed < 2700 { trace("自检：注入自定义脚本"); }
                        let _ = wv.evaluate_script(&js);
                        let done_flag = selftest_result_done.clone();
                        let _ = wv.evaluate_script_with_callback(
                            "JSON.stringify(window.__probeResult || null)",
                            move |result| {
                                // 回调拿到的是「JS 返回值的 JSON 编码」，字符串会再被包一层引号。
                                let text = serde_json::from_str::<serde_json::Value>(&result)
                                    .ok()
                                    .and_then(|v| v.as_str().map(|s| s.to_string()));
                                if let Some(text) = text {
                                    if !text.trim().is_empty() && text.trim() != "null" {
                                        trace(&format!("自检：拿到结果 {} 字节", text.len()));
                                        let path = std::env::var("ITM_SELFTEST_OUT")
                                            .unwrap_or_else(|_| "selftest.json".into());
                                        let _ = std::fs::write(&path, text.as_bytes());
                                        done_flag.store(true, Ordering::SeqCst);
                                    }
                                }
                            },
                        );
                    }
                }
                // 上限可用 ITM_SELFTEST_MAX_MS 放宽（大导出/大备份的长任务验证需要）。
                let max_ms = std::env::var("ITM_SELFTEST_MAX_MS")
                    .ok()
                    .and_then(|v| v.parse::<u128>().ok())
                    .unwrap_or(50_000);
                if selftest_result_done.load(Ordering::SeqCst) || elapsed >= max_ms {
                    *control_flow = ControlFlow::Exit;
                    return;
                }
                return;
            }

            // 默认自检：确认界面加载成功即可。
            if elapsed >= 3000 && !selftest_done.swap(true, Ordering::SeqCst) {
                if let Some(wv) = &webview {
                    let js = r#"
                    (function(){
                      var nav = document.querySelectorAll('.nav-item').length;
                      var boot = document.getElementById('bootMask');
                      var app = document.getElementById('appRoot');
                      var main = document.getElementById('main');
                      return JSON.stringify({
                        title: document.title, navItems: nav,
                        bootHidden: boot ? boot.classList.contains('hidden') : null,
                        appHidden: app ? app.hasAttribute('hidden') : null,
                        mainText: main ? main.innerText.slice(0,120) : ''
                      });
                    })()
                    "#;
                    let _ = wv.evaluate_script_with_callback(js, |result| {
                        let path = std::env::var("ITM_SELFTEST_OUT").unwrap_or_else(|_| "selftest.json".into());
                        let _ = std::fs::write(&path, result.as_bytes());
                    });
                }
            }
            if elapsed >= 8000 { *control_flow = ControlFlow::Exit; return; }
        }

        // 托盘事件：打开 / 关闭 / 重启（检查更新由托盘线程直接处理）
        if let Ok(ev) = tray_rx.try_recv() {
            match ev {
                TrayEvent::Open => {
                    // 只有一个窗口与一个 webview：无论触发多少次都不会多开页面。
                    if webview.is_none() {
                        match build_webview(&window, &state) {
                            Ok(wv) => { webview = Some(wv); trace("托盘唤起：WebView 已重建"); }
                            Err(e) => trace(&format!("WebView 重建失败：{e}")),
                        }
                    }
                    window.set_visible(true);
                    window.set_focus();
                }
                TrayEvent::Exit => {
                    let busy = state.tasks.active_count() > 0
                        || state.update.status_snapshot().get("running").and_then(|v| v.as_bool()).unwrap_or(false);
                    if busy {
                        state.shutting_down.store(true, std::sync::atomic::Ordering::SeqCst);
                        pending_tray_exit = Some((1, std::time::Instant::now()));
                        trace("托盘关闭：检测到后台任务进行中，等待其收尾（最多 60 秒）");
                        return;
                    }
                    trace("托盘关闭：进程退出");
                    itm_webui::tray::shutdown_tray();
                    // tao 在 Windows 上用 process::exit 结束事件循环，不会跑 SingleInstance::drop，
                    // 必须在这里显式撕掉运行标记，否则下次启动会误判为异常退出。
                    itm_webui::instance::clear_run_marker(&data_dir);
                    *control_flow = ControlFlow::Exit;
                    return;
                }
                TrayEvent::Restart => {
                    let busy = state.tasks.active_count() > 0
                        || state.update.status_snapshot().get("running").and_then(|v| v.as_bool()).unwrap_or(false);
                    if busy {
                        state.shutting_down.store(true, std::sync::atomic::Ordering::SeqCst);
                        pending_tray_exit = Some((2, std::time::Instant::now()));
                        trace("托盘重启：检测到后台任务进行中，等待其收尾（最多 60 秒）");
                        return;
                    }
                    match itm_webui::update_service::spawn_restart_process() {
                        Ok(()) => {
                            trace("托盘重启：新进程已拉起，旧进程退出");
                            itm_webui::tray::shutdown_tray();
                            itm_webui::instance::clear_run_marker(&data_dir);
                            *control_flow = ControlFlow::Exit;
                            return;
                        }
                        Err(e) => trace(&format!("托盘重启失败：{e}")),
                    }
                }
            }
        }

        // 关窗：只释放界面（drop WebView 关闭 WebView2 进程），进程与后台同步保留。
        if let Event::WindowEvent { event: WindowEvent::CloseRequested, .. } = event {
            webview.take();               // drop → InnerWebView::drop → controller.Close()
            window.set_visible(false);    // 隐藏窗口，HWND 保留，托盘继续可用
            trim_working_set();           // 界面内存真正还给系统，托盘常驻压到预算内
            trace("关窗：界面已释放，后台同步继续");
        }
    });
}

/// 长任务并发执行计数与 RAII 守卫（防异常 panic 漏减计数）。
static LONG_TASKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
struct LongTaskGuard;
impl Drop for LongTaskGuard {
    fn drop(&mut self) {
        LONG_TASKS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 自定义协议固定工作线程池：普通请求（页面、静态资源、缩略图、常规 API）复用固定 12 个线程，
/// 不再每张缩略图请求都 `thread::spawn` 新建一个 OS 线程（一页几百张图时线程创建与调度开销极大）。
/// 队列改为有界（128）：防止高并发/恶意请求无限囤积请求体到内存；队列满立即回 503 忙，绝不阻塞 WebView2 回调。
/// 耗时导出/备份/恢复等长任务走独立线程（并发上限 8，超出回 503），绝不占满线程池导致进度查询排队。
fn dispatch_protocol_request(
    request: wry::http::Request<Vec<u8>>,
    state: Arc<AppState>,
    responder: wry::RequestAsyncResponder,
) {
    type Job = Box<dyn FnOnce() + Send + 'static>;
    static POOL_TX: std::sync::OnceLock<std::sync::mpsc::SyncSender<Job>> = std::sync::OnceLock::new();
    const QUEUE_CAP: usize = 128;
    const MAX_LONG_TASKS: usize = 8;
    let tx = POOL_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Job>(QUEUE_CAP);
        let rx = Arc::new(std::sync::Mutex::new(rx));
        for i in 0..12 {
            let rx = rx.clone();
            let _ = std::thread::Builder::new()
                .name(format!("itm-proto-{i}"))
                .spawn(move || loop {
                    let job = {
                        let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
                        guard.recv()
                    };
                    match job {
                        Ok(j) => j(),
                        Err(_) => break,
                    }
                });
        }
        tx
    });

    let uri_path = request.uri().path();
    let is_long_task = uri_path.starts_with("/api/export/")
        || uri_path == "/api/backup/save-to"
        || uri_path == "/api/restore"
        || uri_path == "/api/blobs/gc"
        || uri_path == "/api/pick-folder"
        || uri_path == "/api/update/apply";

    // responder 共享句柄：任务成功派发时由执行线程取走并 respond；派发被拒时外层仍持有它回 503。
    let responder_shared = Arc::new(std::sync::Mutex::new(Some(responder)));
    let responder_in_job = responder_shared.clone();
    let task = move || {
        let resp = handle_request(request, &state);
        if let Some(r) = responder_in_job.lock().unwrap_or_else(|e| e.into_inner()).take() {
            r.respond(resp);
        }
    };

    let busy_response = |msg: &str| -> wry::http::Response<std::borrow::Cow<'static, [u8]>> {
        let bytes = serde_json::to_vec(&serde_json::json!({ "ok": false, "error": msg })).unwrap_or_default();
        wry::http::Response::builder()
            .status(503)
            .header("Content-Type", "application/json; charset=utf-8")
            .header("Cache-Control", "no-cache")
            .header("Retry-After", "1")
            .body(std::borrow::Cow::Owned(bytes))
            .unwrap()
    };

    if is_long_task {
        if LONG_TASKS.fetch_add(1, Ordering::SeqCst) >= MAX_LONG_TASKS {
            LONG_TASKS.fetch_sub(1, Ordering::SeqCst);
            if let Some(r) = responder_shared.lock().unwrap_or_else(|e| e.into_inner()).take() {
                r.respond(busy_response("服务繁忙（进行中的长任务较多），请稍后重试"));
            }
            return;
        }
        std::thread::spawn(move || {
            let _guard = LongTaskGuard;
            task();
        });
    } else {
        match tx.try_send(Box::new(task)) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(job)) => {
                // 队列满：绝不 send 阻塞协议回调线程，立即回 503 JSON。
                drop(job);
                if let Some(r) = responder_shared.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    r.respond(busy_response("服务繁忙，请稍后重试"));
                }
            }
            Err(mpsc::TrySendError::Disconnected(job)) => {
                // 线程池异常不可用时兜底直接独立线程执行，绝不丢请求。
                std::thread::spawn(job);
            }
        }
    }
}

/// 按 API 路由给出请求体硬上限（字节）：分片 16 MiB、照片批次与普通 API 64 MiB、备份恢复 4 GiB。
fn api_body_limit(path: &str) -> Option<u64> {
    match path {
        "/api/restore" => Some(4 * 1024 * 1024 * 1024),
        "/api/daily/video/chunk" => Some(itm_webui::video_upload::MAX_SINGLE_CHUNK_BYTES as u64),
        "/api/photo-batch/add" => Some(itm_webui::upload_batch::MAX_SINGLE_BYTES as u64),
        _ if path.starts_with("/api/") => Some(64 * 1024 * 1024),
        _ => None,
    }
}

fn request_too_large_response(limit_bytes: u64) -> wry::http::Response<std::borrow::Cow<'static, [u8]>> {
    let msg = format!("上传内容过大（超过上限 {} MB）", limit_bytes / 1024 / 1024);
    let bytes = serde_json::to_vec(&serde_json::json!({ "ok": false, "error": msg })).unwrap_or_default();
    let len = bytes.len();
    wry::http::Response::builder()
        .status(413)
        .header("Content-Type", "application/json; charset=utf-8")
        .header("Content-Length", len.to_string())
        .header("Cache-Control", "no-cache")
        .body(std::borrow::Cow::Owned(bytes))
        .unwrap()
}

/// 是否开启每请求访问日志：默认关闭（日常运行每张图片都不写磁盘日志），
/// 仅在设置 ITM_TRACE_OUT 的自动化取证模式下输出（与离屏测试脚本约定完全兼容）。
fn request_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("ITM_TRACE_OUT").is_some())
}

/// 自定义协议回调：把 wry 的请求转成 bridge::Request，处理后再转回 HttpResponse。
fn handle_request(
    request: wry::http::Request<Vec<u8>>,
    state: &AppState,
) -> wry::http::Response<std::borrow::Cow<'static, [u8]>> {
    let method = request.method().as_str().to_string();
    let uri = request.uri();
    let uri_str = uri.to_string();
    let (path, query) = parse_uri(&uri_str);
    if request_trace_enabled() {
        trace(&format!("REQ {} {uri_str} -> path={path}", method));
    }

    // 直接取得 body 所有权；JSON 接口只保留解析后的 Value，二进制上传只保留 raw_body，互不复制。
    // /api/photo-batch/add 仅在 Content-Type 为 application/octet-stream 时按原始二进制读取，兼容 JSON base64 调用。
    let content_type_hdr = request
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap_or("").to_ascii_lowercase())
        .unwrap_or_default();
    // 前置请求体上限拦截：在 JSON 解析前同时核对 Content-Length 声明值与当前请求体长度，超限直接 413 不进入 route。
    if let Some(limit) = api_body_limit(&path) {
        let content_len = request
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());
        let declared_over = content_len.map(|n| n > limit).unwrap_or(false);
        let actual_over = (request.body().len() as u64) > limit;
        if declared_over || actual_over {
            return request_too_large_response(limit);
        }
    }
    let range_hdr = request.headers().get("range").map(|v| v.to_str().unwrap_or("").to_string());
    let is_binary_upload = path == "/api/restore"
        || (path == "/api/photo-batch/add" && content_type_hdr.starts_with("application/octet-stream"))
        || (path == "/api/daily/video/chunk" && content_type_hdr.starts_with("application/octet-stream"));
    let raw_body = request.into_body();
    if let Some(limit) = api_body_limit(&path) {
        if (raw_body.len() as u64) > limit {
            return request_too_large_response(limit);
        }
    }
    let body: Value = if raw_body.is_empty() || is_binary_upload {
        Value::Null
    } else {
        match serde_json::from_slice(&raw_body) {
            Ok(v) => v,
            Err(_) => {
                // 非空 JSON 解析失败绝不静默当空对象继续执行（BUG-042），返回明确 400。
                let err_json = serde_json::json!({"ok": false, "error": "请求数据格式错误（JSON 无法解析），请刷新页面后重试"});
                let bytes = serde_json::to_vec(&err_json).unwrap_or_default();
                return wry::http::Response::builder()
                    .status(400)
                    .header("Content-Type", "application/json; charset=utf-8")
                    .header("Cache-Control", "no-cache")
                    .body(std::borrow::Cow::Owned(bytes))
                    .unwrap();
            }
        }
    };
    let raw_for_handler = if is_binary_upload { raw_body } else { Vec::new() };

    let resp = route(&method, &path, query, body, raw_for_handler, range_hdr.as_deref(), state);

    // 更新确认时机：前端已成功加载首页项目数据（说明新版本的界面与 API 真正工作）后再确认，
    // 此前看门狗与回滚备份一直保留守护（修复过早 confirm_update 删回滚保护的风险）。
    if path == "/api/projects" && resp.status == 200 {
        static UPDATE_CONFIRMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !UPDATE_CONFIRMED.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let root = state.data_dir.parent().unwrap_or(&state.data_dir).to_path_buf();
            std::thread::spawn(move || {
                match itm_sync::update::confirm_update(&root, env!("CARGO_PKG_VERSION")) {
                    Ok(Some(msg)) => trace(&format!("首屏数据加载成功后确认更新：{msg}")),
                    Ok(None) => {}
                    Err(e) => trace(&format!("更新确认失败：{e}")),
                }
            });
        }
    }

    // 图片 URL 均携带前端照片版本参数 `v`（旋转/上传/删除后前端递增该版本改变 URL），
    // 且后端缩略图缓存键含源文件长度+mtime 签名，故允许浏览器在版本不变时直接复用缓存（切页重绘零重下）。
    let cache = if resp.content_type.starts_with("image/") {
        "private, max-age=3600"
    } else {
        "no-cache"
    };
    let len = resp.body.len();
    let mut builder = wry::http::Response::builder().status(resp.status);
    builder = builder
        .header("Content-Type", resp.content_type)
        .header("Content-Length", len.to_string())
        .header("X-Data-Rev", itm_view::rev().to_string())
        .header("Cache-Control", cache);
    for (k, v) in &resp.extra_headers {
        builder = builder.header(k.as_str(), v.as_str());
    }
    builder.body(std::borrow::Cow::Owned(resp.body)).unwrap()
}

fn route(
    method: &str,
    path: &str,
    query: HashMap<String, String>,
    body: Value,
    raw_body: Vec<u8>,
    range_hdr: Option<&str>,
    state: &AppState,
) -> Response {
    // 静态资源
    if let Some(resp) = static_resource(path) {
        return resp;
    }

    if path.starts_with("/video/") {
        return serve_daily_video(path, range_hdr);
    }

    // 照片资源：/photo/ /thumb/ /tphoto/ /tthumb/
    if path.starts_with("/photo/")
        || path.starts_with("/thumb/")
        || path.starts_with("/tphoto/")
        || path.starts_with("/tthumb/")
    {
        return serve_photo(path, &query, state);
    }

    // API
    if path.starts_with("/api/") {
        let req = Request {
            method: method.to_string(),
            path: path.to_string(),
            query,
            body,
            raw_body,
        };
        if let Some(resp) = state.dispatch(&req) {
            return resp;
        }
        return Response::json(404, &serde_json::json!({ "ok": false, "error": "未知接口" }));
    }

    Response::bytes(404, "text/plain; charset=utf-8", b"not found".to_vec())
}

/// 每日巡检本页视频流式播放（支持 HTTP Range 分段读取，单次响应最多 8 MiB，绝不整读大视频入内存）。
/// 路径严格限制为 /video/<项目目录>/<YYYY-MM>/daily-YYYY-MM-DD/<视频.mp4|.mov> 四段结构。
fn serve_daily_video(path: &str, range_hdr: Option<&str>) -> Response {
    let rel = path.strip_prefix("/video/").unwrap_or("");
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() != 4 {
        return Response::bytes(403, "text/plain; charset=utf-8", b"forbidden: only daily videos allowed".to_vec());
    }
    if !itm_sync::photosync::is_daily_owner_segment(parts[2]) || !itm_sync::photosync::is_video_filename(parts[3]) {
        return Response::bytes(403, "text/plain; charset=utf-8", b"forbidden: invalid daily video".to_vec());
    }
    if parts.iter().any(|p| {
        p.is_empty() || p.starts_with('.') || *p == ".." || p.contains(':') || p.contains('\\')
            || p.ends_with('.') || p.ends_with(' ') || p.chars().any(|c| c.is_control())
    }) {
        return Response::bytes(403, "text/plain; charset=utf-8", b"forbidden".to_vec());
    }
    let root = itm_webui::bridge::data_dir().join("photos");
    let full = parts.iter().fold(root.clone(), |acc, seg| acc.join(seg));
    if !full.starts_with(&root) || !full.is_file() {
        return Response::bytes(404, "text/plain; charset=utf-8", b"video not found".to_vec());
    }
    let file_len = match std::fs::metadata(&full).map(|m| m.len()) {
        Ok(n) if n > 0 => n,
        _ => return Response::bytes(404, "text/plain; charset=utf-8", b"empty video".to_vec()),
    };
    let ct = if parts[3].to_ascii_lowercase().ends_with(".mov") { "video/quicktime" } else { "video/mp4" };
    const MAX_SEG: u64 = 8 * 1024 * 1024;

    let mut has_range = false;
    let (mut start, mut end) = (0u64, file_len - 1);
    if let Some(rh) = range_hdr {
        let s = rh.trim();
        if let Some(spec) = s.strip_prefix("bytes=") {
            if spec.contains(',') {
                return Response::bytes(416, "text/plain; charset=utf-8", b"multiple ranges unsupported".to_vec())
                    .with_header("Content-Range", format!("bytes */{file_len}"));
            }
            let Some((a, b)) = spec.split_once('-') else {
                return Response::bytes(416, "text/plain; charset=utf-8", b"bad range".to_vec())
                    .with_header("Content-Range", format!("bytes */{file_len}"));
            };
            match a.trim().parse::<u64>() {
                Ok(st) if st < file_len => {
                    start = st;
                    end = if b.trim().is_empty() { file_len - 1 } else { b.trim().parse::<u64>().unwrap_or(file_len - 1).min(file_len - 1) };
                    if end < start {
                        return Response::bytes(416, "text/plain; charset=utf-8", b"bad range end".to_vec())
                            .with_header("Content-Range", format!("bytes */{file_len}"));
                    }
                    has_range = true;
                }
                _ => {
                    return Response::bytes(416, "text/plain; charset=utf-8", b"range out of bounds".to_vec())
                        .with_header("Content-Range", format!("bytes */{file_len}"));
                }
            }
        }
    }
    end = end.min(start.saturating_add(MAX_SEG - 1));
    let want_len = (end - start + 1) as usize;
    let read_res = (|| -> Option<Vec<u8>> {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = std::fs::File::open(&full).ok()?;
        f.seek(SeekFrom::Start(start)).ok()?;
        let mut buf = vec![0u8; want_len];
        let mut filled = 0usize;
        while filled < want_len {
            match f.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(_) => return None,
            }
        }
        buf.truncate(filled);
        Some(buf)
    })();
    let Some(bytes) = read_res else {
        return Response::bytes(500, "text/plain; charset=utf-8", b"read video failed".to_vec());
    };
    let actual_end = if bytes.is_empty() { start } else { start + bytes.len() as u64 - 1 };
    if !has_range && file_len <= MAX_SEG {
        return Response::bytes(200, ct, bytes).with_header("Accept-Ranges", "bytes".to_string());
    }
    Response::bytes(206, ct, bytes)
        .with_header("Accept-Ranges", "bytes".to_string())
        .with_header("Content-Range", format!("bytes {start}-{actual_end}/{file_len}"))
}

/// 照片资源：从数据目录的 photos/ 下按路径取照片。
/// 旧版 URL 形如 /thumb/<项目名>/<月>/<楼栋名>/<文件名>?w=480
/// `/thumb/`、`/tthumb/` 优先返回缩略图（复用旧缓存 + 按需生成到 .thumbs/），
/// `/photo/`、`/tphoto/` 返回原图。
fn serve_photo(path: &str, query: &HashMap<String, String>, state: &AppState) -> Response {
    let tenant = path.starts_with("/tphoto/") || path.starts_with("/tthumb/");
    let want_thumb = path.starts_with("/thumb/") || path.starts_with("/tthumb/");
    let rel = ["/photo/", "/thumb/", "/tphoto/", "/tthumb/"]
        .iter()
        .find_map(|p| path.strip_prefix(p))
        .unwrap_or("");
    let parts: Vec<&str> = rel.split(['/', '\\']).collect();
    // 路径净化：拦空段、`.`、`..`、含尾随空格/点的变形段、盘符冒号与控制字符（双保险防 Windows 路径规范化绕过）。
    if parts.is_empty()
        || parts.iter().any(|p| {
            p.is_empty() || p.trim_end_matches([' ', '.']).is_empty()
                || p.trim_end_matches([' ', '.']) != *p && (p.ends_with(' ') || p.ends_with('.'))
                || *p == "." || *p == ".." || p.contains(':') || p.chars().any(|c| c.is_control())
        })
    {
        return Response::bytes(403, "text/plain; charset=utf-8", b"forbidden".to_vec());
    }
    let root = state.data_dir.join("photos");
    let direct = parts.iter().fold(root.clone(), |acc, part| acc.join(part));
    if !direct.starts_with(&root) || direct == root {
        return Response::bytes(403, "text/plain; charset=utf-8", b"forbidden".to_vec());
    }
    // 直接路径（已带稳定 UUID 目录）存在时直接使用，绝不为此去锁 Dataset 做名称映射；
    // 只有旧式「项目名/楼栋名」URL 直拼路径不存在时才回退查映射。
    let full = if direct.exists() {
        direct.clone()
    } else {
        match resolve_photo_path(state, &parts, tenant) {
            Some(m) if m != direct && m.exists() => m,
            _ => direct.clone(),
        }
    };

    let read_photo_at = |p: &std::path::Path| -> Option<Vec<u8>> {
        // 直接读目录下的实体照片文件（快路径，避免每读一张图都解析整目录 JSON 索引再去 blob 翻找）；
        // 仅当实体文件缺失（极端仅 blob 存在场景）时回退对象库。
        if let Ok(b) = std::fs::read(p) {
            return Some(b);
        }
        let blobs_root = state.data_dir.join("blobs");
        if let Ok(blobs) = itm_sync::blob::BlobStore::new(&blobs_root) {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if let Some(bytes) = itm_webui::photo_store::read_photo(&blobs, p.parent().unwrap_or(&root), name) {
                return Some(bytes);
            }
        }
        None
    };

    if want_thumb {
        let want_w = query
            .get("w")
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|w| (64..=2400).contains(w))
            .unwrap_or(900);
        // 1. 内存有界缩略图缓存（键含源文件长度+mtime 签名，上限 8 MB）：命中直接内存拷贝返回，零磁盘 I/O、零 Dataset 锁。
        let sig = photo_sig_string(&full);
        let mem_key = format!("{}|w{}|{}", full.to_string_lossy(), want_w, sig);
        if let Some(bytes) = thumb_mem_cache_get(&mem_key) {
            return Response::bytes(200, "image/jpeg", bytes);
        }
        // 2. 磁盘缩略图缓存（同样带源文件签名），命中后回填内存缓存。
        if let Some((cache_path, _)) = thumb_cache_path(&full, want_w) {
            if let Ok(b) = std::fs::read(&cache_path) {
                if !b.is_empty() {
                    thumb_mem_cache_put(&mem_key, &b);
                    return Response::bytes(200, "image/jpeg", b);
                }
            }
        }
        // 3. 两级缓存均未命中：读一次原图生成竖版缩略图（带已处理标记像素原样不旋转，历史未处理图 EXIF 摆正+横图向左转）。
        let Some(raw) = read_photo_at(&full).or_else(|| read_photo_at(&direct)) else {
            return Response::bytes(404, "text/plain; charset=utf-8", b"photo not found".to_vec());
        };
        let max_h = want_w.saturating_mul(2).max(480);
        match itm_docs::display_portrait_jpeg_from_bytes(&raw, want_w, max_h, 85) {
            Ok((thumb_bytes, _, _)) => {
                if let Some((cache_path, _)) = thumb_cache_path(&full, want_w) {
                    write_thumb_cache_atomic(&cache_path, &thumb_bytes);
                    // 磁盘淘汰节流：每写 32 个新缩略图检查一次目录上限，避免每张新图都对上千个缓存文件做 stat。
                    static WRITE_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                    if WRITE_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 32 == 0 {
                        prune_thumb_cache_dir(cache_path.parent().unwrap_or(&full), 1200, 1000);
                    }
                }
                thumb_mem_cache_put(&mem_key, &thumb_bytes);
                return Response::bytes(200, "image/jpeg", thumb_bytes);
            }
            Err(e) => {
                trace(&format!("缩略图生成失败 {}：{e}", full.display()));
                return Response::bytes(422, "text/plain; charset=utf-8", b"invalid image data".to_vec());
            }
        }
    }

    match read_photo_at(&full).or_else(|| read_photo_at(&direct)) {
        Some(bytes) => {
            // Content-Type 按真实字节魔数判断（防止 .png 名字里装 JPEG 导致类型不匹配）。
            let ct = if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
                "image/jpeg"
            } else if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
                "image/png"
            } else if bytes.starts_with(&[b'B', b'M']) {
                "image/bmp"
            } else {
                "application/octet-stream"
            };
            Response::bytes(200, ct, bytes)
        }
        None => Response::bytes(404, "text/plain; charset=utf-8", b"not found".to_vec()),
    }
}

fn photo_sig_string(full: &std::path::Path) -> String {
    std::fs::metadata(full)
        .ok()
        .map(|m| {
            let secs = m.modified().ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis())
                .unwrap_or(0);
            format!("{}-{}", m.len(), secs)
        })
        .unwrap_or_else(|| "0-0".to_string())
}

/// 缩略图内存缓存：按字节预算硬上限 8 MB、超限淘汰最久未访问条目（LRU 近似），
/// 单张超过 512 KB 的异常大图不入内存缓存，严格保护开窗内存预算。
struct ThumbMemCache {
    map: HashMap<String, (u64, Vec<u8>)>,
    bytes: usize,
    tick: u64,
}

const THUMB_MEM_LIMIT_BYTES: usize = 8 * 1024 * 1024;

static THUMB_MEM_CACHE: std::sync::OnceLock<std::sync::Mutex<ThumbMemCache>> = std::sync::OnceLock::new();

fn thumb_mem_cache_get(key: &str) -> Option<Vec<u8>> {
    let m = THUMB_MEM_CACHE.get()?;
    let mut g = m.lock().ok()?;
    g.tick += 1;
    let tick = g.tick;
    let entry = g.map.get_mut(key)?;
    entry.0 = tick;
    Some(entry.1.clone())
}

fn thumb_mem_cache_put(key: &str, bytes: &[u8]) {
    if bytes.is_empty() || bytes.len() > 512 * 1024 {
        return;
    }
    let m = THUMB_MEM_CACHE.get_or_init(|| std::sync::Mutex::new(ThumbMemCache { map: HashMap::new(), bytes: 0, tick: 0 }));
    let Ok(mut g) = m.lock() else { return };
    g.tick += 1;
    let tick = g.tick;
    if let Some((_, old)) = g.map.insert(key.to_string(), (tick, bytes.to_vec())) {
        g.bytes = g.bytes.saturating_sub(old.len());
    }
    g.bytes += bytes.len();
    if g.bytes > THUMB_MEM_LIMIT_BYTES {
        let mut aged: Vec<(u64, String, usize)> = g.map.iter().map(|(k, (t, v))| (*t, k.clone(), v.len())).collect();
        aged.sort_by_key(|(t, _, _)| *t);
        let mut remove_bytes = 0usize;
        let mut to_remove: Vec<String> = Vec::new();
        for (t, k, len) in aged {
            if t == g.tick { continue; } // 刚插入的保留
            if g.bytes.saturating_sub(remove_bytes) <= THUMB_MEM_LIMIT_BYTES * 3 / 4 { break; }
            remove_bytes += len;
            to_remove.push(k);
        }
        for k in to_remove {
            if let Some((_, v)) = g.map.remove(&k) {
                g.bytes = g.bytes.saturating_sub(v.len());
            }
        }
    }
}

/// 计算带源文件签名（长度 + mtime）的缩略图缓存路径：源文件一旦覆盖/旋转，签名变化，绝不命中旧图。
fn thumb_cache_path(full: &std::path::Path, want_w: u32) -> Option<(std::path::PathBuf, String)> {
    let dir = full.parent()?;
    let stem = full.file_stem()?.to_string_lossy().to_string();
    let sig = std::fs::metadata(full)
        .ok()
        .map(|m| {
            let secs = m.modified().ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis())
                .unwrap_or(0);
            format!("{}-{}", m.len(), secs)
        })
        .unwrap_or_else(|| "0-0".to_string());
    let fname = format!("{stem}_w{want_w}_{sig}.jpg");
    Some((dir.join(".thumbs").join(&fname), fname))
}

fn write_thumb_cache_atomic(cache_path: &std::path::Path, bytes: &[u8]) {
    if let Some(dir) = cache_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = cache_path.with_extension(format!("tmp{}", std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0)));
    if std::fs::write(&tmp, bytes).is_ok() {
        if std::fs::rename(&tmp, cache_path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// 磁盘缩略图缓存上限与淘汰：超过 hard_limit 时按修改时间最老淘汰到 keep_target 个（防止无限膨胀）。
fn prune_thumb_cache_dir(thumb_dir: &std::path::Path, hard_limit: usize, keep_target: usize) {
    let Ok(rd) = std::fs::read_dir(thumb_dir) else { return };
    let mut items: Vec<(std::time::SystemTime, std::path::PathBuf)> = rd.flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.extension().map(|x| x.to_string_lossy().to_lowercase()) == Some("jpg".into()) {
                let mt = e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
                Some((mt, p))
            } else { None }
        })
        .collect();
    if items.len() <= hard_limit { return; }
    items.sort_by_key(|(t, _)| *t);
    let remove_count = items.len().saturating_sub(keep_target);
    for (_, p) in items.into_iter().take(remove_count) {
        let _ = std::fs::remove_file(p);
    }
}

fn resolve_photo_path(
    state: &AppState,
    parts: &[&str],
    tenant: bool,
) -> Option<std::path::PathBuf> {
    if parts.len() < 4 {
        return None;
    }
    let (proj, month, name, file) = (parts[0], parts[1], parts[2], parts[3]);
    let ds = state.ds.lock().ok()?;
    let pkey = ds
        .projects
        .iter()
        .find(|(k, n)| n == proj || k == proj)
        .map(|(k, _)| k.clone())
        .or_else(|| {
            if ds.project_name == proj || ds.project_key == proj {
                Some(ds.project_key.clone())
            } else {
                None
            }
        })?;
    if file.is_empty() || file.contains(['/', '\\', ':']) || file.starts_with('.') {
        return None;
    }
    let fire_id = || {
        ds.inspections
            .iter()
            .find(|r| {
                r.project_key == pkey
                    && r.month == month
                    && (r.building == name || r.building_id == name)
            })
            .map(|r| r.building_id.clone())
            .or_else(|| {
                // 实测记录尚未保存时按名册楼栋 ID 定位目录（仅限当前激活项目名册）。
                if pkey != ds.project_key { return None; }
                ds.building_id_by_name(name).or_else(|| {
                    ds.buildings.iter().find(|b| b.id == name).map(|b| b.id.clone())
                })
            })
    };
    let tenant_id = || {
        ds.visits
            .iter()
            .find(|v| {
                v.project_key == pkey
                    && v.month == month
                    && (v.tenant == name || v.tenant_id == name)
            })
            .map(|v| v.tenant_id.clone())
            .or_else(|| {
                // 检查记录尚未保存时按名册单位 ID 定位目录（仅限当前激活项目名册）。
                if pkey != ds.project_key { return None; }
                ds.tenant_id_by_name(name).or_else(|| {
                    ds.tenant_ids.values().find(|id| id.as_str() == name).cloned()
                })
            })
    };
    let dir_id = if tenant {
        tenant_id().or_else(fire_id)?
    } else {
        fire_id().or_else(tenant_id)?
    };
    let root = state.data_dir.join("photos");
    // 楼栋与承租目录同为 <photos_root>/<project_id>/<month>/<owner_id> 结构。
    let full = ds.tenant_photo_dir_for(&pkey, month, &dir_id).join(file);
    if !full.starts_with(&root) {
        return None;
    }
    Some(full)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    static PROTO_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn proto_request(path: &str, content_type: &str, content_length: Option<u64>, body: Vec<u8>) -> wry::http::Request<Vec<u8>> {
        let mut b = wry::http::Request::builder()
            .method("POST")
            .uri(format!("http://itm.local{path}"))
            .header("content-type", content_type);
        if let Some(cl) = content_length {
            b = b.header("content-length", cl.to_string());
        }
        b.body(body).unwrap()
    }

    #[test]
    fn protocol_rejects_oversized_bodies_with_413_before_route() {
        let _g = PROTO_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe { std::env::set_var("ITM_NO_AUTODISCOVER", "1"); }
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("proto-413-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("data").join("import")).unwrap();
        let state = AppState::new(base.join("data"));

        // 1) 视频分片实际体超 16 MiB → 413
        let big_chunk = vec![0u8; itm_webui::video_upload::MAX_SINGLE_CHUNK_BYTES + 1];
        let r1 = handle_request(proto_request("/api/daily/video/chunk?batch=abc&seq=1&offset=0", "application/octet-stream", None, big_chunk), &state);
        assert_eq!(r1.status(), 413, "超大视频分片应返回 HTTP 413");
        let v1: Value = serde_json::from_slice(r1.body()).unwrap();
        assert_eq!(v1["ok"], false);
        assert!(v1["error"].as_str().unwrap_or("").contains("上传内容过大"));
        // 2) Content-Length 声明值超限（即便实际 body 很小）也必须 413 且不进入 handler
        let r2 = handle_request(proto_request("/api/restore", "application/zip", Some(5 * 1024 * 1024 * 1024), vec![1, 2, 3]), &state);
        assert_eq!(r2.status(), 413, "restore 声明 Content-Length 超 4GiB 应返回 413");
        // 3) 普通 JSON API 体超 64 MiB → 413
        let big_json = format!("{{\"pad\":\"{}\"}}", "x".repeat(64 * 1024 * 1024 + 16));
        let r3 = handle_request(proto_request("/api/daily/video/chunk", "application/json", None, big_json.into_bytes()), &state);
        assert_eq!(r3.status(), 413, "超 64MiB 的普通 API body 应返回 413");
        // 4) 正常小请求不返回 413
        let r4 = handle_request(proto_request("/api/photo-batch/add?batch=nosuch&name=a.jpg", "application/octet-stream", None, b"tiny".to_vec()), &state);
        assert_ne!(r4.status(), 413);
        let v4: Value = serde_json::from_slice(r4.body()).unwrap_or_else(|_| json!({}));
        assert_eq!(v4["ok"], false, "不存在批次应返回业务失败而非解析错误: {v4}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
