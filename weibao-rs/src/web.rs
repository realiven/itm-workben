//! HTTP 服务：静态资源 + JSON API + 照片/下载文件

use crate::api;
use crate::assets;
use crate::store::AppState;
use std::io::{Read, Write};

use std::path::Path;
use std::sync::Arc;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

pub fn serve(listener: std::net::TcpListener, state: Arc<AppState>) {
    let server = match Server::from_listener(listener, None) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("启动服务失败：{e}");
            return;
        }
    };
    // 多线程处理：导出等长任务不会把静态资源和缩略图请求堵住
    let server = Arc::new(server);
    let mut handles = Vec::new();
    for _ in 0..4 {
        let srv = server.clone();
        let st = state.clone();
        handles.push(std::thread::spawn(move || {
            for req in srv.incoming_requests() {
                // 单个请求的 panic 只断开该请求，不让整个工作台进程退出
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    handle(req, &st)
                }));
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }
}

const MAX_BODY_BYTES: u64 = 256 * 1024 * 1024;

fn security_headers() -> Vec<Header> {
    vec![
        // 本应用没有跨域需求；不再返回 Access-Control-Allow-*，
        // 防止任意网页读取/写入本机 localhost 数据。
        Header::from_bytes(&b"X-Content-Type-Options"[..], &b"nosniff"[..]).unwrap(),
        Header::from_bytes(&b"X-Frame-Options"[..], &b"SAMEORIGIN"[..]).unwrap(),
        Header::from_bytes(&b"Referrer-Policy"[..], &b"no-referrer"[..]).unwrap(),
    ]
}

/// 只允许本机页面（或没有 Origin 的命令行请求）访问。
fn origin_allowed(req: &Request) -> bool {
    let Some(h) = req.headers().iter().find(|h| h.field.equiv("Origin")) else {
        return true;
    };
    let origin = h.value.as_str().trim().to_ascii_lowercase();
    let Some(rest) = origin.strip_prefix("http://") else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or("").split(':').next().unwrap_or("");
    host == "127.0.0.1" || host == "localhost"
}

fn handle(mut req: Request, st: &Arc<AppState>) {
    let method = req.method().clone();
    let url = req.url().to_string();
    let path = url.split('?').next().unwrap_or("/").to_string();
    let query = url
        .split_once('?')
        .map(|(_, q)| q.to_string())
        .unwrap_or_default();

    if !origin_allowed(&req) {
        let mut resp = Response::from_string("forbidden origin").with_status_code(403);
        for h in security_headers() {
            resp.add_header(h);
        }
        let _ = req.respond(resp);
        return;
    }

    // 同源请求不需要预检；不收跨域 JSON POST，避免 CSRF。
    if method == Method::Options {
        let mut resp = Response::empty(StatusCode(204));
        for h in security_headers() {
            resp.add_header(h);
        }
        let _ = req.respond(resp);
        return;
    }

    // ---------- 静态资源 ----------
    match path.as_str() {
        "/" | "/index.html" => {
            reply_html(req, "text/html; charset=utf-8", assets::INDEX_HTML);
            return;
        }
        "/app.js" => {
            reply_html(req, "application/javascript; charset=utf-8", assets::APP_JS);
            return;
        }
        "/pinyin.js" => {
            reply_html(req, "application/javascript; charset=utf-8", assets::PINYIN_JS);
            return;
        }
        "/style.css" => {
            reply_html(req, "text/css; charset=utf-8", assets::STYLE_CSS);
            return;
        }
        "/favicon.ico" | "/app.ico" => {
            let mut resp = Response::from_data(assets::APP_ICON);
            resp.add_header(
                Header::from_bytes(&b"Content-Type"[..], &b"image/x-icon"[..]).unwrap(),
            );
            resp.add_header(
                Header::from_bytes(&b"Cache-Control"[..], &b"no-cache"[..]).unwrap(),
            );
            for h in security_headers() {
                resp.add_header(h);
            }
            let _ = req.respond(resp);
            return;
        }
        // 界面内展示用的大图标（登录页/侧边栏品牌位）。
        // 用 PNG 而不是 ICO：浏览器对 ICO 的尺寸挑挑拣拣，PNG 表现稳定。
        "/app-192.png" | "/logo.png" => {
            let mut resp = Response::from_data(assets::APP_LOGO_PNG);
            resp.add_header(
                Header::from_bytes(&b"Content-Type"[..], &b"image/png"[..]).unwrap(),
            );
            resp.add_header(
                Header::from_bytes(&b"Cache-Control"[..], &b"no-cache"[..]).unwrap(),
            );
            for h in security_headers() {
                resp.add_header(h);
            }
            let _ = req.respond(resp);
            return;
        }
        // 亳州学院消防安全场所码（仅该项目的侧边栏展示用）。
        "/project-qr.png" => {
            let mut resp = Response::from_data(assets::PROJECT_QR_PNG);
            resp.add_header(
                Header::from_bytes(&b"Content-Type"[..], &b"image/png"[..]).unwrap(),
            );
            resp.add_header(
                Header::from_bytes(&b"Cache-Control"[..], &b"no-cache"[..]).unwrap(),
            );
            for h in security_headers() {
                resp.add_header(h);
            }
            let _ = req.respond(resp);
            return;
        }
        _ => {}
    }

    // ---------- 备份下载/恢复 ----------
    // 这两个接口必须走登录鉴权：备份 zip 里含全部客户照片和台账，
    // 未登录就能下载等于把数据直接裸奔。
    // 早先它们被放在 /api/ 鉴权分支之前，任何人都能 GET /api/backup 拿走全量数据。
    if path == "/api/backup" || path == "/api/restore" {
        let token = auth_token(&req);
        if token
            .as_deref()
            .and_then(|t| st.sessions.user_of(t))
            .is_none()
        {
            respond_json(
                req,
                401,
                serde_json::json!({"ok": false, "error": "未登录或登录已过期", "need_login": true}),
            );
            return;
        }
        if path == "/api/backup" {
            serve_backup(req, st, &query);
        } else {
            serve_restore(req, st);
        }
        return;
    }

    // ---------- 局域网同步 ----------
    // 同样要求登录：同步包里是全部客户数据。主界面只绑本机，同步用的是
    // 独立临时端口 + 配对码，这里的接口只负责「开通道/发起/查状态/取消」，
    // 都是本机页面调用，不会把数据接口暴露到局域网。
    if path.starts_with("/api/sync/") {
        let token = auth_token(&req);
        if token
            .as_deref()
            .and_then(|t| st.sessions.user_of(t))
            .is_none()
        {
            respond_json(
                req,
                401,
                serde_json::json!({"ok": false, "error": "未登录或登录已过期", "need_login": true}),
            );
            return;
        }
        handle_sync(req, st);
        return;
    }

    // 第二个实例双击 exe 时，用它把已有窗口叫到前台。
    // 同样要求 token：否则本机任意网页都能把窗口弹出来骚扰用户。
    if path == "/api/admin/show" {
        let token_ok = query.split('&').any(|pair| {
            let mut kv = pair.splitn(2, '=');
            kv.next() == Some("token") && kv.next() == Some(st.token.as_str())
        });
        if !token_ok {
            respond_json(
                req,
                403,
                serde_json::json!({"ok": false, "error": "forbidden"}),
            );
            return;
        }
        #[cfg(windows)]
        let shown = crate::window::request_show();
        #[cfg(not(windows))]
        let shown = false;
        respond_json(req, 200, serde_json::json!({"ok": shown}));
        return;
    }

    // 仅供新实例接管旧实例使用；必须带随机 token，避免本机网页误触。
    if path == "/api/admin/quit" {
        let token_ok = query.split('&').any(|pair| {
            let mut kv = pair.splitn(2, '=');
            kv.next() == Some("token") && kv.next() == Some(st.token.as_str())
        });
        if !token_ok {
            respond_json(
                req,
                403,
                serde_json::json!({"ok": false, "error": "forbidden"}),
            );
            return;
        }
        let _guard = st.lock_writes();
        let _export_guard = st.lock_exports();
        respond_json(
            req,
            200,
            serde_json::json!({"ok": true, "data": "shutdown"}),
        );
        // 先关掉本程序打开的工作台浏览器，再退出
        #[cfg(windows)]
        crate::browser::close_workbench_browser(&st.root);
        // process::exit 不会执行 InstanceGuard 的 Drop，主动清掉实例文件避免留下陈旧 PID
        let _ = std::fs::remove_file(st.root.join(".instance.json"));
        std::process::exit(0);
    }

    // ---------- JSON API ----------
    if path.starts_with("/api/") {
        let body = match read_body(&mut req) {
            Ok(b) => b,
            Err((code, msg)) => {
                let mut resp = Response::from_string(msg).with_status_code(code);
                resp.add_header(
                    Header::from_bytes(&b"Content-Type"[..], &b"text/plain; charset=utf-8"[..])
                        .unwrap(),
                );
                for h in security_headers() {
                    resp.add_header(h);
                }
                let _ = req.respond(resp);
                return;
            }
        };
        // ---------- 登录鉴权 ----------
        // 不需要登录的接口：登录/本机自动登录、账号状态、版本号、健康检查
        let open_api = matches!(
            path.as_str(),
            "/api/auth/login"
                | "/api/auth/auto"
                | "/api/auth/status"
                | "/api/version"
        );
        // 会话令牌在鉴权阶段已经取出来了，直接传给 dispatch：
        // 「改密码」这类接口必须知道当前登录的是谁，不能靠前端自报用户名。
        let token = auth_token(&req);
        if !open_api {
            let user = token.as_deref().and_then(|t| st.sessions.user_of(t));
            if user.is_none() {
                respond_json(
                    req,
                    401,
                    serde_json::json!({"ok": false, "error": "未登录或登录已过期", "need_login": true}),
                );
                return;
            }
        }
        let (code, payload) =
            api::dispatch(&path, &query, &method, &body, token.as_deref(), st);
        // 先判断再移动 payload（Response::from_string 会把它消费掉）
        let will_restart = path == "/api/update/apply" && payload.contains("\"restarting\":true");
        let mut resp = Response::from_string(payload).with_status_code(code);
        resp.add_header(
            Header::from_bytes(&b"Content-Type"[..], &b"application/json; charset=utf-8"[..])
                .unwrap(),
        );
        for h in security_headers() {
            resp.add_header(h);
        }
        let _ = req.respond(resp);
        // 自动更新已下载好整包、更新脚本也起来了：先让本进程退出，
        // 释放 exe 文件句柄，脚本才能覆盖它。延迟一点确保响应已送达前端。
        if will_restart {
            #[cfg(windows)]
            crate::browser::close_workbench_browser(&st.root);
            let _ = std::fs::remove_file(st.root.join(".instance.json"));
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(900));
                std::process::exit(0);
            });
        }
        return;
    }

    // ---------- 照片（原图/缩略图） ----------
    if path.starts_with("/photo/") || path.starts_with("/thumb/") {
        serve_photo(req, st, &path);
        return;
    }

    // ---------- 承租单位问题照片 ----------
    if path.starts_with("/tphoto/") || path.starts_with("/tthumb/") {
        serve_tenant_photo(req, st, &path);
        return;
    }

    // ---------- 导出文件下载 ----------
    if path.starts_with("/download/") {
        serve_download(req, st, &path);
        return;
    }

    let _ = req.respond(Response::from_string("not found").with_status_code(404));
}

fn auth_token(req: &Request) -> Option<String> {
    // 优先读自定义头，其次读 Cookie 里的 itm_session
    if let Some(h) = req.headers().iter().find(|h| h.field.equiv("X-Session")) {
        let v = h.value.as_str().trim();
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    if let Some(h) = req.headers().iter().find(|h| h.field.equiv("Cookie")) {
        for part in h.value.as_str().split(';') {
            let part = part.trim();
            if let Some(v) = part.strip_prefix("itm_session=") {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn reply_html(req: Request, ctype: &str, body: &'static str) {
    let mut resp = Response::from_string(body);
    resp.add_header(Header::from_bytes("Content-Type", ctype).unwrap());
    // 本地应用禁用缓存，改完刷新即生效
    resp.add_header(
        Header::from_bytes(&b"Cache-Control"[..], &b"no-cache"[..]).unwrap(),
    );
    for h in security_headers() {
        resp.add_header(h);
    }
    let _ = req.respond(resp);
}

fn read_body(req: &mut Request) -> Result<Vec<u8>, (u16, &'static str)> {
    let mut buf = Vec::new();
    let mut reader = req.as_reader().take(MAX_BODY_BYTES + 1);
    if reader.read_to_end(&mut buf).is_err() {
        return Err((400, "读取请求体失败"));
    }
    if buf.len() as u64 > MAX_BODY_BYTES {
        return Err((413, "请求体过大（上限 256MB）"));
    }
    Ok(buf)
}

fn serve_photo(req: Request, st: &AppState, path: &str) {
    // /photo/<project>/<month>/<building>/<filename>
    // /thumb/<project>/<month>/<building>/<filename>?w=480
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    if parts.len() < 5 {
        let _ = req.respond(Response::from_string("bad path").with_status_code(400));
        return;
    }
    let kind = parts[0];
    let project = pct_decode(parts[1]);
    let month = pct_decode(parts[2]);
    let building = pct_decode(parts[3]);
    let filename = pct_decode(&parts[4..].join("/"));

    let file_path = if kind == "thumb" {
        let w: u32 = 480;
        match st.thumbnail(&project, &month, &building, &filename, w) {
            Some(p) => p,
            None => {
                let _ = req.respond(Response::from_string("no thumb").with_status_code(404));
                return;
            }
        }
    } else {
        st.photo_abs_path(&project, &month, &building, &filename)
    };

    serve_file(req, &file_path, false);
}

fn serve_tenant_photo(req: Request, st: &AppState, path: &str) {
    // /tphoto/<project>/<month>/<tenant>/<filename>
    // /tthumb/<project>/<month>/<tenant>/<filename>
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    if parts.len() < 5 {
        let _ = req.respond(Response::from_string("bad path").with_status_code(400));
        return;
    }
    let kind = parts[0];
    let project = pct_decode(parts[1]);
    let month = pct_decode(parts[2]);
    let tenant = pct_decode(parts[3]);
    let filename = pct_decode(&parts[4..].join("/"));

    let file_path = if kind == "tthumb" {
        match st.tenant_fit_thumb(&project, &month, &tenant, &filename, 480) {
            Some(p) => p,
            None => {
                let _ = req.respond(Response::from_string("no thumb").with_status_code(404));
                return;
            }
        }
    } else {
        st.tenant_photo_abs_path(&project, &month, &tenant, &filename)
    };

    serve_file(req, &file_path, false);
}

/// 把 data 目录打成 zip，返回临时文件路径。备份下载和局域网同步都复用它，
/// 保证两条路打出来的包结构一致（恢复逻辑也只有一套）。
pub(crate) fn build_backup_zip(
    st: &AppState,
    task: Option<&str>,
) -> Result<std::path::PathBuf, String> {
    let data_dir = st.data_dir();
    if !data_dir.exists() {
        return Err("没有数据目录".into());
    }
    let stamp = super::api_now_stamp();
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp = st
        .root
        .join(format!(".backup_{stamp}_{}_{unique}.zip", std::process::id()));
    let total = count_backup_files(&data_dir);
    let write_result = (|| -> Result<(), String> {
        // 备份要拿到一致的快照：与保存记录/上传删除照片串行，
        // 避免把正在写的 JSON 或传了一半的照片打进包里。
        let _guard = st.lock_writes();
        st.export_task_report(task, 8, "正在收集数据文件");
        let file = std::fs::File::create(&tmp)
            .map_err(|e| format!("创建备份临时文件失败：{e}"))?;
        let mut zip = zip::ZipWriter::new(file);
        let mut entries = 0usize;
        zip_add_dir(&mut zip, &data_dir, &st.root, &mut entries, st, task, total)?;
        zip.finish()
            .map_err(|e| format!("生成备份失败：{e}"))?;
        if entries == 0 {
            return Err("数据目录里没有可备份的文件".into());
        }
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(tmp)
}

/// 备份：把 data 目录打成 zip 下载（跳过 .thumbs 缓存）。
/// 先写临时文件再流式返回，避免 300MB 数据全部进内存。
fn serve_backup(req: Request, st: &AppState, query: &str) {
    let task = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("task="))
        .filter(|t| {
            !t.is_empty()
                && t.len() <= 64
                && t.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        });
    st.export_task_begin(task);
    let tmp = match build_backup_zip(st, task) {
        Ok(p) => p,
        Err(e) => {
            st.export_task_finish(task, false, &e);
            let _ = req.respond(Response::from_string(e).with_status_code(500));
            return;
        }
    };
    st.export_task_report(task, 90, "正在发送备份文件");
    let stamp = super::api_now_stamp();
    let file = match std::fs::File::open(&tmp) {
        Ok(f) => f,
        Err(_) => {
            let _ = std::fs::remove_file(&tmp);
            let _ = req.respond(Response::from_string("读取备份失败").with_status_code(500));
            return;
        }
    };
    let mut resp = Response::from_file(file);
    resp.add_header(
        Header::from_bytes(&b"Content-Type"[..], &b"application/zip"[..]).unwrap(),
    );
    for h in security_headers() {
        resp.add_header(h);
    }
    resp.add_header(
        Header::from_bytes(
            &b"Content-Disposition"[..],
            format!(
                "attachment; filename*=UTF-8''{}",
                pct_encode(&format!("联齐消防工作台_数据备份_{stamp}.zip"))
            )
            .as_bytes(),
        )
        .unwrap(),
    );
    let _ = req.respond(resp);
    st.export_task_finish(task, true, "");
    let _ = std::fs::remove_file(&tmp);
}

/// 备份前统计要打包的文件数，用来计算真实进度。
fn count_backup_files(dir: &Path) -> usize {
    let mut n = 0usize;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if p.file_name()
                    .map(|x| x == ".thumbs" || x == ".browser-profile")
                    .unwrap_or(false)
                {
                    continue;
                }
                n += count_backup_files(&p);
            } else if p.is_file() {
                n += 1;
            }
        }
    }
    n
}

const MAX_RESTORE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// 恢复备份：把上传的 zip 流式写入临时文件，再交给数据层校验并替换 data。
fn serve_restore(mut req: Request, st: &AppState) {
    if req.method() != &Method::Post {
        respond_json(
            req,
            405,
            serde_json::json!({"ok": false, "error": "请使用 POST 上传备份"}),
        );
        return;
    }
    let stamp = super::api_now_stamp();
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp = st
        .root
        .join(format!(".restore_upload_{stamp}_{}_{unique}.zip", std::process::id()));
    let mut out = match std::fs::File::create(&tmp) {
        Ok(f) => f,
        Err(e) => {
            respond_json(
                req,
                500,
                serde_json::json!({"ok": false, "error": format!("创建临时文件失败：{e}")}),
            );
            return;
        }
    };
    let reader = req.as_reader();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                total += n as u64;
                if total > MAX_RESTORE_BYTES {
                    drop(out);
                    let _ = std::fs::remove_file(&tmp);
                    respond_json(
                        req,
                        413,
                        serde_json::json!({"ok": false, "error": "备份文件过大（上限 4GB）"}),
                    );
                    return;
                }
                if let Err(e) = out.write_all(&buf[..n]) {
                    drop(out);
                    let _ = std::fs::remove_file(&tmp);
                    respond_json(
                        req,
                        500,
                        serde_json::json!({"ok": false, "error": format!("写入临时文件失败：{e}")}),
                    );
                    return;
                }
            }
            Err(e) => {
                drop(out);
                let _ = std::fs::remove_file(&tmp);
                respond_json(
                    req,
                    400,
                    serde_json::json!({"ok": false, "error": format!("读取上传内容失败：{e}")}),
                );
                return;
            }
        }
    }
    drop(out);

    let _guard = st.lock_writes();
    // 恢复会整体替换 data 目录，必须等正在进行的导出结束，避免导出读到半截数据
    let _export_guard = st.lock_exports();
    let result = st.restore_backup_from_zip(&tmp);
    let _ = std::fs::remove_file(&tmp);
    match result {
        Ok(msg) => respond_json(
            req,
            200,
            serde_json::json!({"ok": true, "data": msg}),
        ),
        Err(e) => respond_json(
            req,
            400,
            serde_json::json!({"ok": false, "error": e}),
        ),
    }
}

/// 局域网同步接口（合并式）：对方开临时通道提供数据，本机对比清单后勾选合并。
/// 这些接口只由本机页面调用；真正的局域网传输在 sync.rs 的独立临时端口上。
fn handle_sync(mut req: Request, st: &Arc<AppState>) {
    let path = req.url().split('?').next().unwrap_or("").to_string();
    // 需要 JSON body 的接口：probe / pull。
    let body = if path == "/api/sync/probe" || path == "/api/sync/pull" {
        match read_body(&mut req) {
            Ok(b) => b,
            Err((code, msg)) => {
                let _ = req.respond(Response::from_string(msg).with_status_code(code));
                return;
            }
        }
    } else {
        Vec::new()
    };
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    let ip = v.get("ip").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let port = v.get("port").and_then(|x| x.as_u64()).unwrap_or(0) as u16;
    let code = v.get("code").and_then(|x| x.as_str()).unwrap_or("").to_string();
    match path.as_str() {
        // 提供数据方：开 / 查 / 关临时通道
        "/api/sync/host" => match crate::sync::host(st) {
            Ok(data) => respond_json(req, 200, serde_json::json!({"ok": true, "data": data})),
            Err(e) => respond_json(req, 400, serde_json::json!({"ok": false, "error": e})),
        },
        "/api/sync/host-status" => respond_json(
            req,
            200,
            serde_json::json!({"ok": true, "data": crate::sync::host_status()}),
        ),
        "/api/sync/host-cancel" => respond_json(req, 200, crate::sync::host_cancel()),
        // 拉取方：一键扫描同一局域网正在提供数据的电脑
        "/api/sync/discover" => respond_json(req, 200, crate::sync::discover()),
        // 拉取方：对比清单 / 发起合并 / 查进度 / 清状态
        "/api/sync/probe" => match crate::sync::probe(&ip, port, &code, &st.root) {
            Ok(data) => respond_json(req, 200, serde_json::json!({"ok": true, "data": data})),
            Err(e) => respond_json(req, 400, serde_json::json!({"ok": false, "error": e})),
        },
        "/api/sync/pull" => {
            let paths: Vec<String> = v
                .get("paths")
                .and_then(|x| x.as_array())
                .map(|a| a.iter().filter_map(|y| y.as_str().map(|s| s.to_string())).collect())
                .unwrap_or_default();
            match crate::sync::pull(&ip, port, &code, paths, st) {
                Ok(data) => respond_json(req, 200, serde_json::json!({"ok": true, "data": data})),
                Err(e) => respond_json(req, 400, serde_json::json!({"ok": false, "error": e})),
            }
        }
        "/api/sync/progress" => respond_json(
            req,
            200,
            serde_json::json!({"ok": true, "data": crate::sync::progress()}),
        ),
        "/api/sync/pull-cancel" => respond_json(req, 200, crate::sync::pull_cancel()),
        _ => respond_json(req, 404, serde_json::json!({"ok": false, "error": "未知同步接口"})),
    }
}

fn respond_json(req: Request, status: u16, value: serde_json::Value) {
    let payload = serde_json::to_string(&value)
        .unwrap_or_else(|_| "{\"ok\":false,\"error\":\"serialize error\"}".to_string());
    let mut resp = Response::from_string(payload).with_status_code(status);
    resp.add_header(
        Header::from_bytes(&b"Content-Type"[..], &b"application/json; charset=utf-8"[..]).unwrap(),
    );
    for h in security_headers() {
        resp.add_header(h);
    }
    let _ = req.respond(resp);
}

fn zip_add_dir<W: std::io::Write + std::io::Seek>(
    zip: &mut zip::ZipWriter<W>,
    dir: &std::path::Path,
    root: &std::path::Path,
    entries: &mut usize,
    st: &AppState,
    task: Option<&str>,
    total: usize,
) -> Result<(), String> {
    let total = total.max(1);
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    // 读不到目录必须报错：否则备份会静默缺一整块，用户还以为备份成功。
    let rd = std::fs::read_dir(dir).map_err(|e| format!("读取目录失败（{}）：{e}", dir.display()))?;
    for e in rd {
        let e = e.map_err(|e| format!("读取目录项失败（{}）：{e}", dir.display()))?;
        let p = e.path();
        if p.is_dir() {
            // 跳过纯缓存目录：`.thumbs` 是照片缩略图、`.browser-profile` 是浏览器缓存。
            // 它们不属于业务数据，打进备份会让 zip 暴涨，恢复时还可能与正在运行的浏览器抢文件。
            if p.file_name()
                .map(|n| n == ".thumbs" || n == ".browser-profile")
                .unwrap_or(false)
            {
                continue;
            }
            // 写目录条目：空项目（只剩空 data/projects 等）也能恢复出正确结构
            if let Ok(rel) = p.strip_prefix(root) {
                let name = format!("{}/", rel.to_string_lossy().replace('\\', "/"));
                match zip.add_directory(name, opts) {
                    Ok(_) => {}
                    Err(zip::result::ZipError::FileNotFound) => {}
                    Err(e) => return Err(format!("写入备份目录条目失败：{e}")),
                }
            }
            zip_add_dir(zip, &p, root, entries, st, task, total)?;
        } else if p.is_file() {
            let rel = p
                .strip_prefix(root)
                .map_err(|_| format!("文件不在数据目录内：{}", p.display()))?;
            let name = rel.to_string_lossy().replace('\\', "/");
            zip.start_file(name, opts)
                .map_err(|e| format!("写入备份条目失败（{}）：{e}", p.display()))?;
            let bytes = std::fs::read(&p)
                .map_err(|e| format!("读取文件失败（{}）：{e}", p.display()))?;
            use std::io::Write;
            zip.write_all(&bytes)
                .map_err(|e| format!("写入备份内容失败（{}）：{e}", p.display()))?;
            *entries += 1;
            if *entries % 20 == 0 || *entries == total {
                let pct = 10 + (*entries * 78 / total) as u8;
                st.export_task_report(
                    task,
                    pct.min(88),
                    &format!("正在打包数据 {}/{} 个文件", *entries, total),
                );
            }
        }
    }
    Ok(())
}

fn serve_download(req: Request, st: &AppState, path: &str) {
    let name = pct_decode(path.trim_start_matches("/download/"));
    let rel = Path::new(&name);
    // 只允许 outputs/ 下的普通相对路径；拒绝 ..、绝对路径、盘符和根路径。
    if rel
        .components()
        .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        let _ = req.respond(Response::from_string("bad path").with_status_code(400));
        return;
    }
    let rel = match rel.strip_prefix("outputs") {
        Ok(p) => p,
        Err(_) => {
            let _ = req.respond(Response::from_string("bad path").with_status_code(400));
            return;
        }
    };
    let outputs = st.outputs_dir();
    let Ok(outputs_canon) = outputs.canonicalize() else {
        let _ = req.respond(Response::from_string("outputs unavailable").with_status_code(500));
        return;
    };
    let file_path = outputs.join(rel);
    let Ok(file_canon) = file_path.canonicalize() else {
        let _ = req.respond(Response::from_string("not found").with_status_code(404));
        return;
    };
    if !file_canon.starts_with(&outputs_canon) {
        let _ = req.respond(Response::from_string("bad path").with_status_code(400));
        return;
    }
    serve_file(req, &file_canon, true);
}

fn serve_file(req: Request, file_path: &std::path::Path, attachment: bool) {
    if !file_path.exists() || !file_path.is_file() {
        let _ = req.respond(Response::from_string("not found").with_status_code(404));
        return;
    }
    let data = match std::fs::read(file_path) {
        Ok(d) => d,
        Err(_) => {
            let _ = req.respond(Response::from_string("read error").with_status_code(500));
            return;
        }
    };
    let ext = file_path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let ctype = match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "bmp" => "image/bmp",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        _ => "application/octet-stream",
    };
    let fname = file_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut resp = Response::from_data(data);
    resp.add_header(Header::from_bytes(&b"Content-Type"[..], ctype.as_bytes()).unwrap());
    // 照片可能被同名替换，缩略图必须每次回源校验，避免浏览器继续用旧图。
    resp.add_header(Header::from_bytes(&b"Cache-Control"[..], &b"no-cache"[..]).unwrap());
    let disposition = if attachment { "attachment" } else { "inline" };
    resp.add_header(
        Header::from_bytes(
            &b"Content-Disposition"[..],
            format!("{disposition}; filename*=UTF-8''{}", pct_encode(&fname)).as_bytes(),
        )
        .unwrap(),
    );
    for h in security_headers() {
        resp.add_header(h);
    }
    let _ = req.respond(resp);
}

/// URL 解码（%XX + UTF-8）
pub fn pct_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        // 必须按字节判断十六进制，不能写 &s[i+1..i+3]：
        // 若 % 后紧跟中文等多字节字符，按字符边界切片会 panic（release 下直接杀进程）。
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// URL 编码（仅保留字母数字和 -_.~）
pub fn pct_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::pct_decode;

    #[test]
    fn pct_decode_handles_multibyte_and_invalid_input() {
        assert_eq!(pct_decode("%E4%B8%AD"), "中");
        // % 后直接跟多字节字符：以前按字符边界切片会 panic
        assert_eq!(pct_decode("%中"), "%中");
        assert_eq!(pct_decode("%ZZ"), "%ZZ");
        assert_eq!(pct_decode("%"), "%");
        assert_eq!(pct_decode("%2B"), "+");
        assert_eq!(pct_decode("a+b"), "a b");
    }
}