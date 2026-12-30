//! 窄命令桥：把旧版前端的 `fetch('/api/...')` 请求翻译成内核调用。
//!
//! 安全约束（对齐新版 ADR-0003）：
//! - 不监听任何 TCP 端口；请求只来自 WebView2 自定义协议 `http://itm.local.*`。
//! - 只暴露显式白名单命令，不通用路由、不任意参数透传。
//! - 文件访问限制在程序目录或显式传入的数据目录内。

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// 一个进来的请求：方法、路径、查询参数、JSON body（已解析）。
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub body: Value,
    /// 原始请求体字节（供 /api/restore 的 XHR zip 上传使用；JSON 接口忽略）。
    pub raw_body: Vec<u8>,
}

impl Request {
    pub fn q(&self, key: &str) -> &str {
        self.query.get(key).map(|s| s.as_str()).unwrap_or("")
    }
    pub fn b(&self, key: &str) -> &str {
        self.body.get(key).and_then(|v| v.as_str()).unwrap_or("")
    }
}

/// 响应：状态码 + Content-Type + 字节体。
pub struct Response {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
    /// 额外自定义响应头（默认空，仅流式播放等特定响应使用，如 Content-Range / Accept-Ranges）。
    pub extra_headers: Vec<(String, String)>,
}

impl Response {
    pub fn json(status: u16, v: &Value) -> Self {
        Self {
            status,
            content_type: "application/json; charset=utf-8".into(),
            body: serde_json::to_vec(v).unwrap_or_default(),
            extra_headers: Vec::new(),
        }
    }
    pub fn bytes(status: u16, content_type: &str, body: Vec<u8>) -> Self {
        Self {
            status,
            content_type: content_type.into(),
            body,
            extra_headers: Vec::new(),
        }
    }
    pub fn with_header(mut self, key: &str, value: String) -> Self {
        self.extra_headers.push((key.to_string(), value));
        self
    }
}

/// 统一 ApiResult：{ok, error?, data?}
pub fn ok() -> Value {
    json!({ "ok": true })
}
pub fn ok_data(v: Value) -> Value {
    json!({ "ok": true, "data": v })
}
pub fn err(msg: impl AsRef<str>) -> Value {
    json!({ "ok": false, "error": msg.as_ref() })
}

/// 静态资源：内嵌旧版前端，路径与旧版 web.rs 一致。
pub fn static_resource(path: &str) -> Option<Response> {
    let (ct, bytes): (&str, &[u8]) = match path {
        "/" | "/index.html" => ("text/html; charset=utf-8", include_bytes!("../assets/index.html")),
        "/app.js" => ("application/javascript; charset=utf-8", include_bytes!("../assets/app.js")),
        "/ui-sidebar.js" => ("application/javascript; charset=utf-8", include_bytes!("../assets/ui-sidebar.js")),
        "/ui-task-runners.js" => ("application/javascript; charset=utf-8", include_bytes!("../assets/ui-task-runners.js")),
        "/ui-task-center.js" => ("application/javascript; charset=utf-8", include_bytes!("../assets/ui-task-center.js")),
        "/ui-daily-link.js" => ("application/javascript; charset=utf-8", include_bytes!("../assets/ui-daily-link.js")),
        "/pinyin.js" => ("application/javascript; charset=utf-8", include_bytes!("../assets/pinyin.js")),
        "/style.css" => ("text/css; charset=utf-8", include_bytes!("../assets/style.css")),
        "/favicon.ico" | "/app.ico" => ("image/x-icon", include_bytes!("../assets/app.ico")),
        "/logo.png" | "/app-192.png" | "/app.png" => ("image/png", include_bytes!("../assets/app.png")),
        "/project-qr.png" => ("image/png", include_bytes!("../assets/project-qr.png")),
        "/project-qr-full.png" => ("image/png", include_bytes!("../assets/project-qr-full.png")),
        "/standards.json" => ("application/json; charset=utf-8", include_bytes!("../assets/standards.json")),
        _ => return None,
    };
    Some(Response::bytes(200, ct, bytes.to_vec()))
}

/// 数据目录：默认取 exe 同级 data；可用 ITM_DATA_DIR 环境变量覆盖（测试/开发用）。
pub fn data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("ITM_DATA_DIR") {
        return PathBuf::from(dir);
    }
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("itm-workben.exe"));
    exe.parent().unwrap_or(Path::new(".")).join("data")
}

/// 解析 URI：scheme://itm.local/path?query → (path, query)
pub fn parse_uri(uri: &str) -> (String, HashMap<String, String>) {
    let rest = uri.splitn(2, "://").nth(1).unwrap_or(uri);
    let path_and_query = rest.splitn(2, '/').nth(1).map(|s| format!("/{s}")).unwrap_or_else(|| "/".into());
    let (path, query_str) = path_and_query.split_once('?').unwrap_or((&path_and_query, ""));
    let mut query = HashMap::new();
    for pair in query_str.split('&') {
        if pair.is_empty() { continue; }
        let mut kv = pair.splitn(2, '=');
        // query 遵循表单编码规则：'+' 代表空格（如前端 URLSearchParams），'%2B' 才是字面加号。
        // 先替换 '+' 再 percent_decode 可保证 '%2B' 仍解为 '+'；与 encodeURIComponent 的 '%20' 完全兼容。
        // path 部分不走此规则（路径中的 '+' 是字面加号）。
        let k = percent_decode(&kv.next().unwrap_or("").replace('+', " "));
        let v = percent_decode(&kv.next().unwrap_or("").replace('+', " "));
        query.insert(k, v);
    }
    // 路径同样要做百分号解码：前端对照片路径里的中文/空格用了 encodeURIComponent，
    // WebView2 传来的原始 URI 保留 %XX，不解码就会拿字面 %E4%BA%B3... 当文件名而 404。
    (percent_decode(path), query)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::parse_uri;

    #[test]
    fn query_decodes_plus_as_space_but_path_keeps_literal_plus() {
        let (path, q) = parse_uri(
            "scheme://itm.local/api/daily/photos?project=%E7%A4%BA%E8%8C%83+%E5%B0%8F%E5%8C%BA&building=3+%E5%8F%B7%E6%A5%BC+%2B1&name=%E8%8C%85%E5%8F%B0%20%E5%B0%8F%E5%AD%A6&plus=%2B"
        );
        assert_eq!(path, "/api/daily/photos");
        assert_eq!(q.get("project").map(|s| s.as_str()), Some("示范 小区"), "URLSearchParams 的 + 代表空格");
        assert_eq!(q.get("building").map(|s| s.as_str()), Some("3 号楼 +1"), "%2B 必须还原为字面加号，不能被当成空格");
        assert_eq!(q.get("name").map(|s| s.as_str()), Some("茅台 小学"), "encodeURIComponent 的 %20 仍还原为空格");
        assert_eq!(q.get("plus").map(|s| s.as_str()), Some("+"), "单独的 %2B 仍是加号");

        let (p2, _) = parse_uri("scheme://itm.local/api/a+b?x=1");
        assert_eq!(p2, "/api/a+b", "路径里的 + 是字面加号，不得替换为空格");
    }
}

