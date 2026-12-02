//! 内嵌 WebView2 窗口。
//!
//! 为什么不用"打开系统浏览器"：用户看到地址栏和标签页，会当成网页；
//! 关掉标签页后服务还在托盘里跑，容易被误认为程序坏了。内嵌窗口让
//! 双击 exe 出来就是一个独立桌面应用。
//!
//! 为什么不用 PWA（浏览器"安装为应用"）：那要求用户手动点安装，还要
//! 系统里有 Chromium 内核浏览器。维保人员不会做这一步。
//!
//! 关窗行为：
//! - 关网页 = 退出整个程序（含托盘），不驻留后台
//! - 只允许一个网页窗口：第二次启动/点托盘只把已有窗口叫回前台，
//!   WebView2 的 window.open / target=_blank 一律拒绝
//!
//! 兜底：WebView2 运行时缺失或窗口创建失败时返回 false，由 main 退回
//! 系统浏览器，用户至少还能用。

use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, Ordering};

use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop};
use tao::platform::windows::WindowExtWindows;
use tao::window::{Icon, WindowBuilder};
use wry::WebViewBuilder;

/// 主窗口句柄。
///
/// 不用闭包捕获 `Window`：`WebView` 借用了它，再 move 进闭包会和借用
/// 检查冲突。窗口句柄跨线程安全，托盘线程和第二个实例都能直接用它
/// 把窗口叫回来。
static HWND: AtomicIsize = AtomicIsize::new(0);

/// win32 的 HWND 在 windows-sys 0.59 里是裸指针，原子变量只能存整数，
/// 这里统一转换。
fn hwnd_ptr() -> windows_sys::Win32::Foundation::HWND {
    HWND.load(Ordering::Relaxed) as *mut std::ffi::c_void
}

/// 把已经存在的窗口显示到前台。返回 false 表示窗口还没建好。
pub fn request_show() -> bool {
    if HWND.load(Ordering::Relaxed) == 0 {
        return false;
    }
    let hwnd = hwnd_ptr();
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
        };
        ShowWindow(hwnd, SW_SHOW);
        ShowWindow(hwnd, SW_RESTORE);
        SetForegroundWindow(hwnd);
    }
    true
}

/// 从内嵌的 192px PNG 生成窗口图标。
pub fn load_icon() -> Option<Icon> {
    let img = image::load_from_memory(crate::assets::APP_LOGO_PNG)
        .ok()?
        .to_rgba8();
    let (w, h) = img.dimensions();
    Icon::from_rgba(img.into_raw(), w, h).ok()
}

/// 启动窗口并进入消息循环。
///
/// 正常情况这个函数直到用户关窗都不会返回（tao 在退出时直接结束进程）；
/// 返回 false 只有一种情况：窗口或 WebView2 创建失败，调用方应回退浏览器。
pub fn run(url: &str, icon: Option<Icon>, _keep_in_tray: bool, root: PathBuf) -> bool {
    let event_loop = EventLoop::new();

    let mut builder = WindowBuilder::new()
        .with_title("联齐消防工作台")
        .with_inner_size(tao::dpi::LogicalSize::new(1320.0, 860.0))
        .with_min_inner_size(tao::dpi::LogicalSize::new(960.0, 640.0));
    if let Some(icon) = icon {
        builder = builder.with_window_icon(Some(icon));
    }

    let window = match builder.build(&event_loop) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("创建窗口失败：{e}");
            return false;
        }
    };
    HWND.store(window.hwnd(), Ordering::Relaxed);

    let webview = match WebViewBuilder::new(&window)
        .with_url(url)
        // 调试版留 F12，发布版关掉：普通用户误按 F12 会看到一堆看不懂的东西。
        .with_devtools(cfg!(debug_assertions))
        .with_clipboard(true)
        .with_hotkeys_zoom(true)
        // 只允许一个网页：页面里任何 window.open / target=_blank 都不新开窗口。
        .with_new_window_req_handler(|_url| false)
        // 必须自己接管下载。WebView2 没有浏览器的下载栏，不注册这个回调时，
        // 带 Content-Disposition: attachment 的 PDF/Word 会被当成普通页面
        // 直接渲染在窗口里，工作台界面被顶掉、又没有后退按钮，用户出不来。
        .with_download_started_handler(|_url, path| {
            // WebView2 给的建议路径通常已是「下载」文件夹 + 原文件名，直接用。
            // 万一是空的（少数 blob 下载），退回用户下载目录，避免保存失败。
            if path.as_os_str().is_empty() || path.file_name().is_none() {
                let name = "download.bin".to_string();
                let dir = std::env::var("USERPROFILE")
                    .map(|h| std::path::PathBuf::from(h).join("Downloads"))
                    .unwrap_or_else(|_| std::env::temp_dir());
                let _ = std::fs::create_dir_all(&dir);
                *path = dir.join(name);
            }
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            true
        })
        .build()
    {
        Ok(w) => w,
        Err(e) => {
            eprintln!("创建 WebView2 失败：{e}");
            HWND.store(0, Ordering::Relaxed);
            return false;
        }
    };
    // WebView 必须在整个消息循环期间存活，drop 掉窗口就空了。
    let _webview = webview;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        if let Event::WindowEvent {
            event: WindowEvent::CloseRequested,
            ..
        } = event
        {
            // 用户关网页就是退出程序：先删托盘图标，再清实例记录。
            // tao 的 run 内部会直接 process::exit(0)，不会执行任何 Drop，
            // 所以这两步必须在这里主动做。
            crate::tray::shutdown();
            // tao 的 run 内部直接 process::exit(0)，不会执行任何 Drop。
            // 主动清掉实例记录，否则下次启动会被导向已关闭的端口。
            let _ = std::fs::remove_file(root.join(".instance.json"));
            *control_flow = ControlFlow::Exit;
        }
    })
}
