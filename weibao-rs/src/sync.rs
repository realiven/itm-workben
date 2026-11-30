//! 局域网数据同步（合并式）。
//!
//! 设计取舍：
//! - 主界面服务始终只绑 127.0.0.1，绝不把业务接口暴露到局域网。
//! - 「提供数据」的一方开一个独立临时端口 + 配对码，配对码同时是 URL 路径段，
//!   光知道端口拿不到数据。通道有时效、可随时关闭。
//! - 同步是「拉取方主动合并」：拉取方拿到对方的清单，与本地对比，勾选后只拉
//!   自己要的文件，合并进本地。提供方的数据完全不动。
//! - 合并以 data 下的文件为单位（项目 / 每月记录 / 照片文件都算独立文件）：
//!     仅对方有 -> 可拉取
//!     仅本机有 -> 列出但不拉取
//!     两边都有且内容一致 -> 一致，无需拉取
//!     两边都有但内容不同 -> 冲突，由用户决定是否用对方覆盖
//! - 合并前把将被覆盖/新增的文件留底到 backups/sync_backup_<时间戳>/，
//!   误同步可回退。路径做严格校验，拒绝 ..、绝对路径、符号链接。
//! - 传输/合并全程有进度状态，前端轮询显示进度条与逐项明细。

use crate::store::AppState;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CODE_LEN: usize = 6;
/// 提供数据的临时通道有效期（长一点，方便用户对照清单勾选）。
const HOST_TTL: Duration = Duration::from_secs(900);
const MAX_SYNC_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_ENTRIES: usize = 20_000;

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn hash_bytes(data: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", h)
}

fn make_code() -> String {
    let nanos = now_secs() as u64 ^ (std::process::id() as u64).wrapping_mul(0x9E3779B97F4A7C15);
    let mut seed = nanos.rotate_left(13).wrapping_add(now_secs());
    let mut out = String::with_capacity(CODE_LEN);
    for _ in 0..CODE_LEN {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        out.push(char::from(b'0' + (seed % 10) as u8));
    }
    out
}

fn lan_ips() -> Vec<String> {
    let mut ips = Vec::new();
    // UDP connect 不会真正发包，只让系统选出通往外网的本地网卡地址。
    if let Ok(socket) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if socket.connect("8.8.8.8:80").is_ok() {
            if let Ok(addr) = socket.local_addr() {
                if let std::net::IpAddr::V4(v4) = addr.ip() {
                    if !v4.is_loopback() && !v4.is_link_local() {
                        ips.push(v4.to_string());
                    }
                }
            }
        }
    }
    for ip in local_ipv4_via_hostname() {
        if !ips.contains(&ip) {
            ips.push(ip);
        }
    }
    if ips.is_empty() {
        ips.push("（未能自动获取，请填本机 IPv4 地址）".to_string());
    }
    ips
}

fn local_ipv4_via_hostname() -> Vec<String> {
    use std::net::ToSocketAddrs;
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default();
    if host.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Ok(addrs) = (host.as_str(), 0).to_socket_addrs() {
        for sa in addrs {
            if let std::net::IpAddr::V4(v4) = sa.ip() {
                if !v4.is_loopback() && !v4.is_link_local() {
                    out.push(v4.to_string());
                }
            }
        }
    }
    out
}

// ---------- 清单 ----------

#[derive(Serialize, Deserialize, Clone, Debug)]
struct ManifestEntry {
    path: String,
    size: u64,
    hash: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Manifest {
    data_version: u32,
    files: Vec<ManifestEntry>,
}

fn is_cache_dir(name: &std::ffi::OsStr) -> bool {
    name == ".thumbs" || name == ".browser-profile"
}

fn push_entry(p: &Path, data: &Path, out: &mut Vec<ManifestEntry>) {
    if out.len() >= MAX_ENTRIES {
        return;
    }
    let Ok(rel) = p.strip_prefix(data) else { return };
    let name = rel.to_string_lossy().replace('\\', "/");
    let size = fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let hash = fs::read(p)
        .map(|b| hash_bytes(&b))
        .unwrap_or_else(|_| "unreadable".to_string());
    out.push(ManifestEntry {
        path: name,
        size,
        hash,
    });
}

fn walk_dir(dir: &Path, data: &Path, out: &mut Vec<ManifestEntry>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if p.file_name().map(is_cache_dir).unwrap_or(false) {
                continue;
            }
            walk_dir(&p, data, out);
        } else if p.is_file() {
            push_entry(&p, data, out);
        }
    }
}

fn build_manifest(root: &Path) -> Manifest {
    let data = root.join("data");
    let mut files = Vec::new();
    if data.exists() {
        walk_dir(&data, &data, &mut files);
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Manifest {
        data_version: crate::schema::data_version(root),
        files,
    }
}

// ---------- 差异对比 ----------

#[derive(Serialize, Clone, Debug)]
struct DiffItem {
    path: String,
    /// remote_only | local_only | same | conflict
    kind: String,
    size_remote: u64,
    size_local: u64,
    selected: bool,
}

fn compare(local: &Manifest, remote: &Manifest) -> Vec<DiffItem> {
    let lm: BTreeMap<&str, &ManifestEntry> = local
        .files
        .iter()
        .map(|e| (e.path.as_str(), e))
        .collect();
    let rm: BTreeMap<&str, &ManifestEntry> = remote
        .files
        .iter()
        .map(|e| (e.path.as_str(), e))
        .collect();
    let mut out = Vec::new();
    for (path, re) in &rm {
        match lm.get(*path) {
            None => out.push(DiffItem {
                path: path.to_string(),
                kind: "remote_only".into(),
                size_remote: re.size,
                size_local: 0,
                selected: true,
            }),
            Some(le) if le.hash == re.hash => out.push(DiffItem {
                path: path.to_string(),
                kind: "same".into(),
                size_remote: re.size,
                size_local: le.size,
                selected: false,
            }),
            Some(le) => out.push(DiffItem {
                path: path.to_string(),
                kind: "conflict".into(),
                size_remote: re.size,
                size_local: le.size,
                selected: false,
            }),
        }
    }
    for (path, le) in &lm {
        if !rm.contains_key(*path) {
            out.push(DiffItem {
                path: path.to_string(),
                kind: "local_only".into(),
                size_remote: 0,
                size_local: le.size,
                selected: false,
            });
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

// ---------- 提供数据方（临时服务） ----------

struct HostSession {
    code: String,
    port: u16,
    ips: Vec<String>,
    expires_at: u64,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<String>>,
}

static HOST: OnceLock<Mutex<Option<HostSession>>> = OnceLock::new();

fn host_slot() -> &'static Mutex<Option<HostSession>> {
    HOST.get_or_init(|| Mutex::new(None))
}

/// 开启「提供数据」通道，返回 IP / 端口 / 配对码。
pub fn host(st: &Arc<AppState>) -> Result<Value, String> {
    {
        let mut g = host_slot().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = g.as_ref() {
            if !old.stop.load(Ordering::Relaxed) && now_secs() < old.expires_at {
                return Err("已有一个同步通道开着，请先关闭它".into());
            }
        }
        *g = None;
    }

    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))
        .map_err(|e| format!("无法开启同步端口：{e}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("无法设置同步端口：{e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("读取同步端口失败：{e}"))?
        .port();
    let code = make_code();
    let ips = lan_ips();
    let manifest = Arc::new(Mutex::new(build_manifest(&st.root)));
    let stop = Arc::new(AtomicBool::new(false));
    let status = Arc::new(Mutex::new("等待对方连接…".to_string()));
    let sess = HostSession {
        code: code.clone(),
        port,
        ips: ips.clone(),
        expires_at: now_secs() + HOST_TTL.as_secs(),
        stop: stop.clone(),
        status: status.clone(),
    };

    let root = st.root.clone();
    let code_thread = code.clone();
    let manifest_thread = manifest.clone();
    let status_thread = status.clone();
    let stop_thread = stop.clone();
    std::thread::spawn(move || {
        let deadline = Instant::now() + HOST_TTL;
        while !stop_thread.load(Ordering::Relaxed) && Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = serve_host_conn(
                        &mut stream,
                        &code_thread,
                        &root,
                        &manifest_thread,
                        &status_thread,
                    );
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(_) => break,
            }
        }
        if let Ok(mut s) = status_thread.lock() {
            *s = "通道已关闭".into();
        }
    });

    let mut g = host_slot().lock().unwrap_or_else(|e| e.into_inner());
    *g = Some(sess);
    Ok(json!({
        "code": code,
        "port": port,
        "ips": ips,
        "expires_in": HOST_TTL.as_secs(),
    }))
}

pub fn host_status() -> Value {
    let g = host_slot().lock().unwrap_or_else(|e| e.into_inner());
    match g.as_ref() {
        None => json!({"active": false}),
        Some(s) => json!({
            "active": true,
            "code": s.code,
            "port": s.port,
            "ips": s.ips,
            "expires_in": s.expires_at.saturating_sub(now_secs()),
            "status": s.status.lock().map(|x| x.clone()).unwrap_or_default(),
        }),
    }
}

pub fn host_cancel() -> Value {
    let mut g = host_slot().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = g.take() {
        s.stop.store(true, Ordering::Relaxed);
        json!({"ok": true, "data": "同步通道已关闭"})
    } else {
        json!({"ok": true, "data": "当前没有同步通道"})
    }
}

/// 提供的临时服务处理单个连接：manifest 查询 / 文件拉取。
fn serve_host_conn(
    stream: &mut TcpStream,
    code: &str,
    root: &Path,
    manifest: &Arc<Mutex<Manifest>>,
    status: &Arc<Mutex<String>>,
) -> Result<(), String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .ok();
    let mut buf = Vec::with_capacity(16 * 1024);
    let mut tmp = [0u8; 8192];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 64 * 1024 {
            return Err("请求头过大".into());
        }
        let n = stream
            .read(&mut tmp)
            .map_err(|e| format!("读取请求失败：{e}"))?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]);
    let first = head.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let target_path = target.split('?').next().unwrap_or("");

    let manifest_path = format!("/{code}/manifest");
    let fetch_path = format!("/{code}/fetch");

    if target_path == manifest_path && method == "GET" {
        if let Ok(mut s) = status.lock() {
            *s = "对方正在查看清单".into();
        }
        let data = manifest
            .lock()
            .map(|m| serde_json::to_vec(&*m).unwrap_or_default())
            .unwrap_or_default();
        return http_reply(stream, 200, "application/json", &data);
    }

    if target_path == fetch_path && method == "POST" {
        let mut content_len: usize = 0;
        for line in head.lines() {
            let lower = line.to_ascii_lowercase();
            if let Some(v) = lower.strip_prefix("content-length:") {
                content_len = v.trim().parse().unwrap_or(0);
            }
        }
        if content_len == 0 || content_len > 4 * 1024 * 1024 {
            return http_reply(stream, 413, "text/plain", b"bad body");
        }
        let mut body = buf[header_end..].to_vec();
        while body.len() < content_len {
            let n = stream
                .read(&mut tmp)
                .map_err(|e| format!("读取请求体失败：{e}"))?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        let req: Value = serde_json::from_slice(&body).unwrap_or_default();
        let paths: Vec<String> = req
            .get("paths")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        if paths.is_empty() || paths.len() > MAX_ENTRIES {
            return http_reply(stream, 400, "text/plain", b"bad paths");
        }
        if let Ok(mut s) = status.lock() {
            *s = "对方正在拉取选中的数据".into();
        }
        let zip = match build_fetch_zip(root, &paths) {
            Ok(z) => z,
            Err(e) => {
                return http_reply(
                    stream,
                    400,
                    "text/plain",
                    format!("打包失败：{e}").as_bytes(),
                )
            }
        };
        if let Ok(mut s) = status.lock() {
            *s = "传输完成，等待下一步".into();
        }
        return http_reply(stream, 200, "application/zip", &zip);
    }

    http_reply(stream, 404, "text/plain", b"not found")
}

/// 把对方选中的文件打成 zip。路径严格限定在 data 下、无 ..、无绝对路径。
fn build_fetch_zip(root: &Path, paths: &[String]) -> Result<Vec<u8>, String> {
    let data = root.join("data");
    let mut valid: Vec<(String, PathBuf)> = Vec::new();
    for rel in paths {
        let p = Path::new(rel);
        if rel.contains('\\') || rel.contains(':') || p.is_absolute() {
            return Err(format!("非法路径：{rel}"));
        }
        if p
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(format!("非法路径：{rel}"));
        }
        let full = data.join(p);
        if !full.exists() || !full.is_file() {
            continue;
        }
        valid.push((rel.clone(), full));
    }
    let cursor = std::io::Cursor::new(Vec::new());
    let mut zip = zip::ZipWriter::new(cursor);
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (rel, full) in &valid {
        zip.start_file(rel, opts)
            .map_err(|e| format!("写入 zip 失败：{e}"))?;
        let bytes = fs::read(full).map_err(|e| format!("读取文件失败：{e}"))?;
        zip.write_all(&bytes)
            .map_err(|e| format!("写入 zip 失败：{e}"))?;
    }
    let cursor = zip
        .finish()
        .map_err(|e| format!("完成 zip 失败：{e}"))?;
    Ok(cursor.into_inner())
}

fn http_reply(stream: &mut TcpStream, code: u16, content_type: &str, body: &[u8]) -> Result<(), String> {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .and_then(|_| stream.write_all(body))
        .map_err(|e| format!("发送响应失败：{e}"))
}

// ---------- 拉取方（合并） ----------

#[derive(Clone, Debug)]
struct PullProgress {
    running: bool,
    phase: String,
    done: usize,
    total: usize,
    percent: u8,
    details: Vec<String>,
    result: Option<Value>,
}

static PULL: OnceLock<Mutex<Option<PullProgress>>> = OnceLock::new();

fn pull_slot() -> &'static Mutex<Option<PullProgress>> {
    PULL.get_or_init(|| Mutex::new(None))
}

fn update_pull<F: FnOnce(&mut PullProgress)>(f: F) {
    if let Ok(mut g) = pull_slot().lock() {
        if let Some(p) = g.as_mut() {
            f(p);
        }
    }
}

fn validate_target(rel: &str) -> Result<PathBuf, String> {
    let p = Path::new(rel);
    if rel.is_empty() || rel.contains('\\') || rel.contains(':') || p.is_absolute() {
        return Err(format!("非法路径：{rel}"));
    }
    if p.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(format!("非法路径：{rel}"));
    }
    Ok(p.to_path_buf())
}

/// 拉取方：连接对方，取回清单并对比，返回差异清单供用户勾选。
pub fn probe(ip: &str, port: u16, code: &str, root: &Path) -> Result<Value, String> {
    let no_progress: Option<fn(u64, u64)> = None;
    let (status, body) = http_request(ip, port, code, "GET", "/manifest", None, no_progress)?;
    if status != 200 {
        return Err(format!("获取对方清单失败（对方返回 {status}）"));
    }
    let remote: Manifest = serde_json::from_slice(&body)
        .map_err(|e| format!("对方清单格式不对：{e}"))?;
    let local = build_manifest(root);
    let diff = compare(&local, &remote);
    Ok(json!({
        "remote_version": remote.data_version,
        "local_version": local.data_version,
        "diff": diff,
    }))
}

/// 拉取方：启动后台合并任务，立即返回；进度用 progress() 查询。
pub fn pull(ip: &str, port: u16, code: &str, paths: Vec<String>, st: &Arc<AppState>) -> Result<Value, String> {
    // 校验目标参数
    let _: Ipv4Addr = ip.trim().parse().map_err(|_| "目标 IP 格式不正确".to_string())?;
    if port == 0 {
        return Err("端口不正确".into());
    }
    if code.len() != CODE_LEN || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Err("配对码必须是 6 位数字".into());
    }
    if paths.is_empty() {
        return Err("没有选中要同步的文件".into());
    }
    for rel in &paths {
        validate_target(rel)?;
    }
    // 不能并发跑两个同步
    {
        let g = pull_slot().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = g.as_ref() {
            if p.running {
                return Err("已有一个同步任务在进行中".into());
            }
        }
    }
    if let Ok(mut g) = pull_slot().lock() {
        *g = Some(PullProgress {
            running: true,
            phase: "准备连接".into(),
            done: 0,
            total: paths.len(),
            percent: 0,
            details: Vec::new(),
            result: None,
        });
    }

    let ip = ip.trim().to_string();
    let code = code.to_string();
    let st2 = st.clone();
    std::thread::spawn(move || do_pull(&ip, port, &code, &paths, &st2));
    Ok(json!({"started": true}))
}

fn do_pull(ip: &str, port: u16, code: &str, paths: &[String], st: &Arc<AppState>) {
    let outcome = (|| -> Result<String, String> {
        // 阶段 1：请求并接收 zip（进度 0-60%）
        update_pull(|p| {
            p.phase = "正在接收数据".into();
            p.percent = 2;
        });
        let payload = json!({"paths": paths}).to_string();
        let (status, zip_bytes) = http_request(
            ip,
            port,
            code,
            "POST",
            "/fetch",
            Some(payload.as_bytes()),
            Some(|received: u64, total: u64| {
                let pct = if total > 0 {
                    (2 + received * 58 / total) as u8
                } else {
                    2
                };
                update_pull(|p| p.percent = pct.min(60));
            }),
        )?;
        if status != 200 {
            return Err(format!("对方返回 {status}，传输失败"));
        }
        if zip_bytes.len() < 2 || zip_bytes[0] != 0x50 || zip_bytes[1] != 0x4b {
            return Err("收到的数据不是有效的 zip".into());
        }

        // 阶段 2：校验 zip（60-70%）
        update_pull(|p| {
            p.phase = "正在校验数据".into();
            p.percent = 62;
        });
        let cursor = std::io::Cursor::new(zip_bytes);
        let mut archive = zip::ZipArchive::new(cursor)
            .map_err(|e| format!("解压失败：{e}"))?;
        if archive.len() > MAX_ENTRIES {
            return Err("同步包内文件过多".into());
        }
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        for i in 0..archive.len() {
            let mut entry = archive
                .by_index(i)
                .map_err(|e| format!("读取同步包条目失败：{e}"))?;
            let raw = entry.name().to_string();
            let rel = entry
                .enclosed_name()
                .ok_or_else(|| format!("同步包内包含非法路径：{raw}"))?;
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            validate_target(&rel_str)?;
            if !paths.contains(&rel_str) {
                return Err(format!("同步包内出现未选中的文件：{rel_str}"));
            }
            if let Some(mode) = entry.unix_mode() {
                if mode & 0o170000 == 0o120000 {
                    return Err("同步包内包含符号链接".into());
                }
            }
            let mut data = Vec::new();
            entry
                .read_to_end(&mut data)
                .map_err(|e| format!("读取文件内容失败：{e}"))?;
            files.push((rel_str, data));
        }

        // 阶段 3：留底 + 写入（70-100%）
        update_pull(|p| {
            p.phase = "正在合并数据".into();
            p.percent = 70;
            p.total = files.len();
        });
        let stamp = now_secs();
        let backup_root = st.root.join(format!("backups/sync_backup_{stamp}"));
        let data_root = st.root.join("data");
        let _guard = st.lock_writes();
        let _export_guard = st.lock_exports();

        let mut done = 0usize;
        for (rel, data) in &files {
            let rel_path = Path::new(rel);
            let target = data_root.join(rel_path);
            // 留底：本地已存在则先备份旧文件
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).ok();
            }
            if target.exists() {
                let backup_path = backup_root.join(rel_path);
                if let Some(parent) = backup_path.parent() {
                    fs::create_dir_all(parent).ok();
                }
                let _ = fs::copy(&target, &backup_path);
            }
            // 原子写入
            let tmp = target.with_extension(format!("sync_tmp_{stamp}"));
            fs::write(&tmp, data)
                .map_err(|e| format!("写入文件失败（{rel}）：{e}"))?;
            fs::rename(&tmp, &target)
                .map_err(|e| format!("替换文件失败（{rel}）：{e}"))?;
            done += 1;
            let pct = 70 + if files.len() > 0 {
                done * 30 / files.len()
            } else {
                30
            };
            update_pull(|p| {
                p.done = done;
                p.percent = pct as u8;
                p.details.push(format!("已同步：{rel}"));
            });
        }
        Ok(format!(
            "同步完成，共合并 {done} 个文件；旧数据已留底到 backups/sync_backup_{stamp}"
        ))
    })();

    update_pull(|p| {
        p.running = false;
        p.percent = 100;
        p.phase = match &outcome {
            Ok(_) => "同步完成".into(),
            Err(_) => "同步失败".into(),
        };
        p.result = Some(match outcome {
            Ok(msg) => json!({"ok": true, "message": msg}),
            Err(e) => json!({"ok": false, "error": e}),
        });
    });
}

pub fn progress() -> Value {
    let g = pull_slot().lock().unwrap_or_else(|e| e.into_inner());
    match g.as_ref() {
        None => json!({"active": false}),
        Some(p) => json!({
            "active": true,
            "running": p.running,
            "phase": p.phase,
            "done": p.done,
            "total": p.total,
            "percent": p.percent,
            "details": p.details,
            "result": p.result,
        }),
    }
}

pub fn pull_cancel() -> Value {
    // 合并涉及写文件，一旦开始不能中途取消；这里只清理已结束的状态。
    let mut g = pull_slot().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(p) = g.as_ref() {
        if p.running {
            return json!({"ok": false, "error": "同步进行中，不能取消"});
        }
    }
    *g = None;
    json!({"ok": true, "data": "已清除同步状态"})
}

/// 客户端 HTTP 请求，可选进度回调（bytes_received, content_length）。
fn http_request<F>(
    ip: &str,
    port: u16,
    code: &str,
    method: &str,
    endpoint: &str,
    body: Option<&[u8]>,
    mut on_progress: Option<F>,
) -> Result<(u16, Vec<u8>), String>
where
    F: FnMut(u64, u64),
{
    let ip: Ipv4Addr = ip.trim().parse().map_err(|_| "目标 IP 格式不正确".to_string())?;
    let addr = SocketAddr::new(std::net::IpAddr::V4(ip), port);
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("连接对方失败：{e}（请确认两台电脑在同一局域网，且防火墙放行）"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .ok();
    stream
        .set_write_timeout(Some(Duration::from_secs(60)))
        .ok();
    let path = format!("/{code}{endpoint}");
    let len = body.map(|b| b.len()).unwrap_or(0);
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {ip}:{port}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(head.as_bytes())
        .map_err(|e| format!("发送请求失败：{e}"))?;
    if let Some(b) = body {
        stream
            .write_all(b)
            .map_err(|e| format!("发送请求体失败：{e}"))?;
    }

    // 先读响应头
    let mut head_buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 8192];
    let header_end = loop {
        if let Some(pos) = head_buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream
            .read(&mut tmp)
            .map_err(|e| format!("读取响应失败：{e}"))?;
        if n == 0 {
            return Err("对方提前关闭了连接".into());
        }
        if head_buf.len() > 64 * 1024 {
            return Err("响应头过大".into());
        }
        head_buf.extend_from_slice(&tmp[..n]);
    };
    let head_str = String::from_utf8_lossy(&head_buf[..header_end]);
    let status: u16 = head_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let content_len: u64 = head_str
        .lines()
        .find_map(|l| {
            let lower = l.to_ascii_lowercase();
            lower
                .strip_prefix("content-length:")
                .and_then(|v| v.trim().parse().ok())
        })
        .unwrap_or(0);
    let mut out = head_buf[header_end..].to_vec();
    if content_len > MAX_SYNC_BYTES {
        return Err("对方返回的数据过大".into());
    }
    while (out.len() as u64) < content_len {
        let n = stream
            .read(&mut tmp)
            .map_err(|e| format!("读取响应数据失败：{e}"))?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&tmp[..n]);
        if let Some(cb) = on_progress.as_mut() {
            cb(out.len() as u64, content_len);
        }
    }
    Ok((status, out))
}
