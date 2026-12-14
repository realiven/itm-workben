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
//! - 有托盘时隐藏窗口，驻留托盘，再点托盘/再双击 exe 唤回
//! - --no-tray 时清掉实例记录并退出
//!
//! 兜底：WebView2 运行时缺失或窗口创建失败时返回 false，由 main 退回
//! 系统浏览器，用户至少还能用。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tao::dpi::{LogicalPosition, LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop};
use tao::platform::windows::WindowExtWindows;
use tao::window::{Icon, WindowBuilder};
use wry::{WebContext, WebViewBuilder, WebViewBuilderExtWindows};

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

// ---------- 窗口大小与位置 ----------
//
// 以前窗口写死 1320×860，在 1366×768 或 125% 缩放的笔记本上，
// 标题栏会被顶出屏幕，关闭/最大化按钮点不到。现在按「屏幕工作区」
// （扣掉任务栏后的可用区域）算尺寸并居中，再记住上次的位置和大小。
//
// 不默认最大化：最大化后窗口和桌面糊在一起，切换程序时更难找；
// 小屏上按工作区的 92% 算，本身就已经接近满屏。

const DEFAULT_W: f64 = 1320.0;
const DEFAULT_H: f64 = 860.0;
const MIN_W: f64 = 960.0;
const MIN_H: f64 = 640.0;

#[derive(Serialize, Deserialize, Clone, Debug)]
struct SavedWindow {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    #[serde(default)]
    maximized: bool,
}

struct Geometry {
    size: LogicalSize<f64>,
    position: Option<LogicalPosition<f64>>,
    min_size: LogicalSize<f64>,
    maximized: bool,
}

/// `.window.json` 放在程序根目录，不放进 data/：它属于本机状态，
/// 不应该跟着局域网同步跑到另一台电脑上。
fn window_state_path(root: &Path) -> PathBuf {
    root.join(".window.json")
}

fn load_window_state(root: &Path) -> Option<SavedWindow> {
    let text = std::fs::read_to_string(window_state_path(root)).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_window_state(root: &Path, s: &SavedWindow) {
    if let Ok(text) = serde_json::to_string(s) {
        let _ = std::fs::write(window_state_path(root), text);
    }
}

/// 主显示器工作区（逻辑像素，左上角 x/y + 宽高）。
/// SystemParametersInfo 返回的是物理像素，除以缩放比才是 tao 用的逻辑像素。
fn work_area(scale: f64) -> Option<(f64, f64, f64, f64)> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETWORKAREA};
        let mut r: RECT = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETWORKAREA,
                0,
                &mut r as *mut RECT as *mut std::ffi::c_void,
                0,
            )
        };
        if ok == 0 {
            return None;
        }
        let scale = if scale > 0.1 { scale } else { 1.0 };
        let (x, y) = (r.left as f64 / scale, r.top as f64 / scale);
        let (w, h) = (
            (r.right - r.left) as f64 / scale,
            (r.bottom - r.top) as f64 / scale,
        );
        if w > 100.0 && h > 100.0 {
            return Some((x, y, w, h));
        }
        None
    }
    #[cfg(not(windows))]
    {
        let _ = scale;
        None
    }
}

fn geometry(event_loop: &EventLoop<()>, root: &Path) -> Geometry {
    let scale = event_loop
        .primary_monitor()
        .map(|m| m.scale_factor())
        .unwrap_or(1.0);
    let saved = load_window_state(root);

    let Some((wx, wy, ww, wh)) = work_area(scale) else {
        return Geometry {
            size: LogicalSize::new(DEFAULT_W, DEFAULT_H),
            position: None,
            min_size: LogicalSize::new(MIN_W, MIN_H),
            maximized: false,
        };
    };

    // 工作区本身比最小尺寸还小时，不能把 min_inner_size 设得比屏幕还大，
    // 否则窗口会再次被挤出屏幕。
    let min_w = MIN_W.min(ww);
    let min_h = MIN_H.min(wh);

    // 四周留一点空，避免窗口外框贴住工作区边缘后标题栏被任务栏压住。
    let mut w = DEFAULT_W.min(ww - 48.0).max(min_w);
    let mut h = DEFAULT_H.min(wh - 72.0).max(min_h);
    let mut position: Option<LogicalPosition<f64>> = None;
    // 极小的屏幕（远程桌面、老笔记本）直接最大化，保证按钮一定点得到。
    let mut maximized = ww < MIN_W + 80.0 || wh < MIN_H + 100.0;

    if let Some(s) = saved {
        let size_ok =
            s.w >= min_w - 0.5 && s.w <= ww + 0.5 && s.h >= min_h - 0.5 && s.h <= wh + 0.5;
        // 至少要有 120×80 落在当前工作区里才采用，防止上次在副屏/已拔掉的
        // 显示器上，这次窗口跑到看不见的地方。
        let overlap_x = (s.x + s.w).min(wx + ww) - s.x.max(wx);
        let overlap_y = (s.y + s.h).min(wy + wh) - s.y.max(wy);
        if size_ok && overlap_x >= 120.0 && overlap_y >= 80.0 {
            position = Some(LogicalPosition::new(
                s.x.max(wx).min(wx + ww - s.w),
                s.y.max(wy).min(wy + wh - s.h),
            ));
            w = s.w;
            h = s.h;
            maximized = s.maximized;
        }
    }

    Geometry {
        size: LogicalSize::new(w, h),
        position,
        min_size: LogicalSize::new(min_w.min(w), min_h.min(h)),
        maximized,
    }
}

/// 启动窗口并进入消息循环。
///
/// 正常情况这个函数直到用户关窗都不会返回（tao 在退出时直接结束进程）；
/// 返回 false 只有一种情况：窗口或 WebView2 创建失败，调用方应回退浏览器。
pub fn run(url: &str, icon: Option<Icon>, keep_in_tray: bool, root: PathBuf) -> bool {
    let event_loop = EventLoop::new();

    let geo = geometry(&event_loop, root.as_path());

    let mut builder = WindowBuilder::new()
        .with_title("联齐消防工作台")
        .with_inner_size(geo.size)
        .with_min_inner_size(geo.min_size);
    if let Some(pos) = geo.position {
        builder = builder.with_position(pos);
    }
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
    if geo.maximized {
        window.set_maximized(true);
    } else if let Some((wx, wy, ww, wh)) = work_area(
        event_loop
            .primary_monitor()
            .map(|m| m.scale_factor())
            .unwrap_or(1.0),
    ) {
        // 没有保存过位置时，按「窗口外框」居中。inner_size 不含标题栏和边框，
        // 只按客户区居中会让窗口整体偏下、底边贴住任务栏。
        let size = window.outer_size();
        let cur_scale = window.scale_factor();
        let ow = size.width as f64 / cur_scale;
        let oh = size.height as f64 / cur_scale;
        let x = wx + (ww - ow) / 2.0;
        let y = wy + (wh - oh) / 2.0;
        window.set_outer_position(PhysicalPosition::new(
            (x * cur_scale).round() as i32,
            (y * cur_scale).round() as i32,
        ));
    }

    // WebView2 的缓存/草稿 localStorage 全部放进程序目录的 webview\，
    // 不落 AppData，也不在 exe 旁生成 itm-workben.exe.WebView2 那种隐藏目录。
    let mut web_context = WebContext::new(Some(crate::runtime::webview_dir(&root)));
    let download_dir = crate::runtime::downloads_dir(&root);

    let webview = match WebViewBuilder::new(&window)
        .with_web_context(&mut web_context)
        .with_url(url)
        // 调试版留 F12，发布版关掉：普通用户误按 F12 会看到一堆看不懂的东西。
        .with_devtools(cfg!(debug_assertions))
        .with_clipboard(true)
        .with_hotkeys_zoom(true)
        // 常驻程序，窗口内核也要省资源：HTTP 缓存封顶 200MB，
        // 关掉翻译/优化提示/投屏扫描等后台网络，避免闲置时偷偷跑流量和磁盘。
        .with_additional_browser_args(
            "--disk-cache-size=209715200 \
             --disable-background-networking \
             --disable-component-update \
             --disable-features=Translate,OptimizationHints,MediaRouter",
        )
        // 必须自己接管下载。WebView2 没有浏览器的下载栏，不注册这个回调时，
        // 带 Content-Disposition: attachment 的 PDF/Word 会被当成普通页面
        // 直接渲染在窗口里，工作台界面被顶掉、又没有后退按钮，用户出不来。
        .with_download_started_handler(move |_url, path| {
            // 默认建议路径是系统「下载」文件夹；这里强制改到程序目录下的
            // downloads\，整个文件夹才能随时拷走、删掉即卸载。
            // 同名文件不覆盖：用「名字 (2)」避让，避免下载两次丢前一份。
            let _ = std::fs::create_dir_all(&download_dir);
            let raw = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let name = if raw.trim().is_empty() {
                format!("下载文件_{}.bin", crate::api_now_stamp())
            } else {
                crate::store::AppState::safe(&raw)
            };
            let name = if name.trim().is_empty() {
                format!("下载文件_{}.bin", crate::api_now_stamp())
            } else {
                name
            };
            *path = crate::runtime::unique_path(&download_dir, &name);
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
    // WebView 和 WebContext 都必须在整个消息循环期间存活，drop 掉窗口就空了。
    let _webview = webview;
    let _web_context = web_context;

    // 记录「非最大化」时的位置和大小。最大化状态下拿到的尺寸是铺满屏幕的，
    // 不能存进去，否则下次取消最大化会得到一个和屏幕一样大的窗口。
    let scale = event_loop
        .primary_monitor()
        .map(|m| m.scale_factor())
        .unwrap_or(1.0);
    let mut last = SavedWindow {
        x: geo.position.map(|p| p.x).unwrap_or(0.0),
        y: geo.position.map(|p| p.y).unwrap_or(0.0),
        w: geo.size.width,
        h: geo.size.height,
        maximized: geo.maximized,
    };
    let mut last_save = Instant::now() - Duration::from_secs(5);

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                save_window_state(&root, &last);
                if keep_in_tray {
                    unsafe {
                        use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
                        ShowWindow(hwnd_ptr(), SW_HIDE);
                    }
                } else {
                    // tao 的 run 内部直接 process::exit(0)，不会执行任何 Drop。
                    // 主动清掉实例记录，否则下次启动会被导向已关闭的端口。
                    let _ = std::fs::remove_file(root.join(".instance.json"));
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::WindowEvent {
                event: WindowEvent::Resized(_),
                ..
            } => {
                let maximized = window.is_maximized();
                last.maximized = maximized;
                if !maximized {
                    let size = window.inner_size();
                    if let Ok(pos) = window.outer_position() {
                        last.x = pos.x as f64 / scale;
                        last.y = pos.y as f64 / scale;
                    }
                    last.w = size.width as f64 / scale;
                    last.h = size.height as f64 / scale;
                }
                // 拖动边框会连续触发，限频写盘，避免一次拖动写几十次文件。
                if last_save.elapsed() >= Duration::from_millis(700) {
                    save_window_state(&root, &last);
                    last_save = Instant::now();
                }
            }
            Event::WindowEvent {
                event: WindowEvent::Moved(pos),
                ..
            } if !window.is_maximized() => {
                last.x = pos.x as f64 / scale;
                last.y = pos.y as f64 / scale;
                if last_save.elapsed() >= Duration::from_millis(700) {
                    save_window_state(&root, &last);
                    last_save = Instant::now();
                }
            }
            _ => {}
        }
    })
}
