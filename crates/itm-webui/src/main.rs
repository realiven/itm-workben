//! 联齐消防工作台 · 网页界面宿主
//!
//! 旧版 v1.5.10 的前端 + 新版天花板内核。界面与后端同进程，
//! 全部请求走 WebView2 自定义协议 `itm://localhost/...`，不监听任何 TCP 端口。
//!
//! 生命周期：关窗只释放界面（drop WebView 关闭 WebView2 进程），进程与后台同步保留；
//! 托盘"打开"重建 WebView，托盘"退出"才真正结束进程。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{data_dir, parse_uri, static_resource, Request, Response};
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

fn trace(msg: &str) {
    if let Ok(path) = std::env::var("ITM_TRACE_OUT") {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "{}", msg);
        }
    }
    eprintln!("[webui] {}", msg);
}

fn main() -> wry::Result<()> {
    trace("启动：计算数据目录");
    let data_dir = data_dir();
    trace(&format!("数据目录：{}", data_dir.display()));
    let state = Arc::new(AppState::new(data_dir.clone()));
    trace("Dataset 已加载");

    // 离屏/自动化测试：ITM_OFFSCREEN=1 时窗口移到屏幕外，不打扰用户。
    let offscreen = std::env::var("ITM_OFFSCREEN").map(|v| v == "1").unwrap_or(false);

    // 启动同步服务（幂等；仅非离屏实例监听端口，避免测试占用 7837/7838）。
    let sync_enabled = !offscreen || std::env::var("ITM_TEST_TRAY").map(|v| v == "1").unwrap_or(false);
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

    trace("创建事件循环与窗口");
    let event_loop = EventLoop::new();
    let window = WindowBuilder::new()
        .with_title("联齐消防工作台")
        .with_inner_size(tao::dpi::LogicalSize::new(1360.0, 860.0))
        .build(&event_loop)
        .unwrap();
    if offscreen { window.set_outer_position(tao::dpi::PhysicalPosition::new(-6000, -6000)); }

    // 托盘：仅非离屏实例启用。关窗只释放界面，进程与后台同步保留；托盘退出才全关。
    let (tray_tx, tray_rx) = mpsc::channel::<TrayEvent>();
    // ITM_TEST_TRAY=1 允许离屏测试托盘逻辑（自动化验证用，不打扰用户）。
    let tray_enabled = (!offscreen && selftest.is_none())
        || std::env::var("ITM_TEST_TRAY").map(|v| v == "1").unwrap_or(false);
    let _tray_handle = if tray_enabled {
        match spawn_tray(tray_tx) {
            Ok(h) => { trace("托盘已启动"); Some(h) }
            Err(e) => { trace(&format!("托盘启动失败：{e}")); None }
        }
    } else { None };

    // 构建 WebView 的闭包（供首次与重建共用）。
    let build_webview = |window: &tao::window::Window, st: &Arc<AppState>| -> wry::Result<WebView> {
        let state_for_bridge = st.clone();
        WebViewBuilder::new(window)
            .with_custom_protocol("itm".into(), move |request| {
                handle_request(request, &state_for_bridge)
            })
            .with_url("itm://localhost/index.html")
            .build()
    };

    let mut webview: Option<WebView> = Some(build_webview(&window, &state)?);
    trace("WebView 已创建，进入事件循环");

    event_loop.run(move |event, _, control_flow| {
        // 有托盘或自检时周期性醒来检查事件；否则纯事件驱动（空闲为零）。
        if _tray_handle.is_some() || selftest.is_some() {
            *control_flow = ControlFlow::WaitUntil(std::time::Instant::now() + std::time::Duration::from_millis(100));
        } else {
            *control_flow = ControlFlow::Wait;
        }

        // 自检逻辑（离屏自动化验证用）
        if let Some(start) = selftest {
            let elapsed = start.elapsed().as_millis();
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

        // 托盘事件：打开 / 退出
        if let Ok(ev) = tray_rx.try_recv() {
            match ev {
                TrayEvent::Open => {
                    if webview.is_none() {
                        match build_webview(&window, &state) {
                            Ok(wv) => { webview = Some(wv); trace("托盘唤起：WebView 已重建"); }
                            Err(e) => trace(&format!("WebView 重建失败：{e}")),
                        }
                    }
                    window.set_visible(true);
                    window.set_focus();
                }
                TrayEvent::Exit => { *control_flow = ControlFlow::Exit; return; }
            }
        }

        // 关窗：只释放界面（drop WebView 关闭 WebView2 进程），进程与后台同步保留。
        if let Event::WindowEvent { event: WindowEvent::CloseRequested, .. } = event {
            webview.take();               // drop → InnerWebView::drop → controller.Close()
            window.set_visible(false);    // 隐藏窗口，HWND 保留，托盘继续可用
            trace("关窗：界面已释放，后台同步继续");
        }
    });
}

/// 自定义协议回调：把 wry 的请求转成 bridge::Request，处理后再转回 HttpResponse。
fn handle_request(
    request: wry::http::Request<Vec<u8>>,
    state: &AppState,
) -> wry::http::Response<std::borrow::Cow<'static, [u8]>> {
    let method = request.method().as_str().to_string();
    let uri = request.uri().to_string();
    let (path, query) = parse_uri(&uri);
    if let Ok(p) = std::env::var("ITM_TRACE_OUT") {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
            let _ = writeln!(f, "REQ {} {} -> path={}", method, uri, path);
        }
    }

    let raw_body = request.body().clone();
    let body: Value = if raw_body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&raw_body).unwrap_or(Value::Null)
    };

    let resp = route(&method, &path, &query, &body, &raw_body, state);

    let mut builder = wry::http::Response::builder().status(resp.status);
    builder = builder.header("Content-Type", resp.content_type);
    builder = builder.header("Cache-Control", "no-cache");
    builder.body(std::borrow::Cow::Owned(resp.body)).unwrap()
}

fn route(
    method: &str,
    path: &str,
    query: &HashMap<String, String>,
    body: &Value,
    raw_body: &[u8],
    state: &AppState,
) -> Response {
    // 静态资源
    if let Some(resp) = static_resource(path) {
        return resp;
    }

    // 照片资源：/photo/ /thumb/ /tphoto/ /tthumb/
    if path.starts_with("/photo/")
        || path.starts_with("/thumb/")
        || path.starts_with("/tphoto/")
        || path.starts_with("/tthumb/")
    {
        return serve_photo(path, state);
    }

    // API
    if path.starts_with("/api/") {
        let req = Request {
            method: method.to_string(),
            path: path.to_string(),
            query: query.clone(),
            body: body.clone(),
            raw_body: raw_body.to_vec(),
        };
        if let Some(resp) = state.dispatch(&req) {
            return resp;
        }
        return Response::json(404, &serde_json::json!({ "ok": false, "error": "未知接口" }));
    }

    Response::bytes(404, "text/plain; charset=utf-8", b"not found".to_vec())
}

/// 照片资源：从数据目录的 photos/ 下按路径取原图。
/// 旧版 URL 形如 /thumb/<项目名>/<月>/<楼栋>/<文件名>?w=480
fn serve_photo(path: &str, state: &AppState) -> Response {
    let rel = path
        .trim_start_matches("/photo/")
        .trim_start_matches("/thumb/")
        .trim_start_matches("/tphoto/")
        .trim_start_matches("/tthumb/");
    let root = state.data_dir.join("photos");
    let full = root.join(rel);
    // 路径穿越防护：必须在 photos 根下
    if !full.starts_with(&root) {
        return Response::bytes(403, "text/plain", b"forbidden".to_vec());
    }
    // 内容寻址：优先按目录索引里的哈希从 blob 取；取不到回退直接读文件（兼容旧数据）。
    let blobs_root = state.data_dir.join("blobs");
    let bytes = if let Ok(blobs) = itm_sync::blob::BlobStore::new(&blobs_root) {
        let name = full.file_name().and_then(|n| n.to_str()).unwrap_or("");
        itm_webui::photo_store::read_photo(&blobs, full.parent().unwrap_or(&root), name)
    } else { None }
    .or_else(|| std::fs::read(&full).ok());

    match bytes {
        Some(bytes) => {
            let ct = match full.extension().and_then(|e| e.to_str()) {
                Some("png") => "image/png",
                Some("bmp") => "image/bmp",
                _ => "image/jpeg",
            };
            Response::bytes(200, ct, bytes)
        }
        None => Response::bytes(404, "text/plain", b"not found".to_vec()),
    }
}
