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
/// 局域网发现端口：只在"提供数据"通道开着时监听，供同一网络的另一台电脑一键发现。
/// 选一个不易冲突的固定值；若被占用则跳过发现，手动填写仍可用。
const DISCOVERY_PORT: u16 = 18501;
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
    /// 文件最后修改时间（Unix 秒）。用来在「两边都有但内容不同」时
    /// 判断哪边更新，给用户一个“建议用对方/建议保留本机”的参考。
    /// 旧版程序发来的清单可能没有这个字段，反序列化时缺省为 0（视为未知）。
    #[serde(default)]
    mtime: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Manifest {
    data_version: u32,
    files: Vec<ManifestEntry>,
}

/// 每台电脑各自维护的状态/日志/账号文件：不属于业务数据，绝不参与同步。
/// 同步它们会把对方账号密码覆盖过来、把自己踢下线、或用对方的更新日志/版本戳
/// 污染本机状态；这些文件随程序各自生成即可。
fn is_local_only_name(name: &std::ffi::OsStr) -> bool {
    let s = name.to_string_lossy();
    matches!(
        s.as_ref(),
        "accounts.json"
            | "login_sessions.json"
            | "schema.json"
            | "update.log"
            | "apply_update.ps1"
            | ".shortcut-version"
    )
        // 账号备份 accounts.json.bak-YYYYMMDD 之类
        || s.contains(".bak-")
        // 更新/恢复过程留下的临时 zip
        || s.starts_with(".backup_")
        || s.starts_with(".restore_upload_")
}

fn is_cache_dir(name: &std::ffi::OsStr) -> bool {
    let s = name.to_string_lossy();
    s == ".thumbs"
        || s == ".browser-profile"
        || s == "logs" // 运行日志，每台电脑各自一份
}

fn push_entry(p: &Path, data: &Path, out: &mut Vec<ManifestEntry>) {
    if out.len() >= MAX_ENTRIES {
        return;
    }
    // 再兜一次底：只收录 data 下的文件，且文件名不属于本机状态文件。
    let Some(name) = p.file_name() else { return };
    if is_local_only_name(name) {
        return;
    }
    let Ok(rel) = p.strip_prefix(data) else { return };
    let name_str = rel.to_string_lossy().replace('\\', "/");
    let meta = fs::metadata(p);
    let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let mtime = meta
        .as_ref()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let hash = fs::read(p)
        .map(|b| hash_bytes(&b))
        .unwrap_or_else(|_| "unreadable".to_string());
    out.push(ManifestEntry {
        path: name_str,
        size,
        hash,
        mtime,
    });
}

fn walk_dir(dir: &Path, data: &Path, out: &mut Vec<ManifestEntry>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Some(name) = p.file_name() else { continue };
        if is_local_only_name(name) {
            continue;
        }
        if p.is_dir() {
            if is_cache_dir(name) {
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
    /// 双方文件修改时间（Unix 秒；0 = 未知，对方是旧版程序时可能缺）。
    mtime_remote: u64,
    mtime_local: u64,
    /// 冲突时的参考建议：remote_newer（对方较新，建议用对方）
    /// / local_newer（本机较新，建议保留本机）/ same_time（时间相同但内容不同，需人工判断）/ unknown。
    suggest: String,
    selected: bool,
}

/// 文件级别的中文说明：让用户在勾选清单里看得懂每一项是什么、
/// 同步了会发生什么。（前端在 syncFileDesc 里本地翻译；此函数留作
/// 后端测试与将来后端直出说明用。）
#[allow(dead_code)]
fn describe_path(path: &str) -> String {
    let p = path.replace('\\', "/");
    let parts: Vec<&str> = p.split('/').collect();
    match parts.as_slice() {
        ["projects", f] => format!("项目基础信息：{}", f.trim_end_matches(".json")),
        ["records", name, f] => format!("实测记录 · {} · {} 月", name, f.trim_end_matches(".json")),
        ["photos", ..] => format!("现场照片 · {}", parts[parts.len() - 1]),
        ["tenant_base", f] => format!("承租单位基础信息：{}", f.trim_end_matches(".json")),
        ["tenant_records", name, f] => format!("承租单位检查记录 · {} · {} 月", name, f.trim_end_matches(".json")),
        ["tenant_photos", ..] => format!("承租单位照片 · {}", parts[parts.len() - 1]),
        ["tenant_report_templates", f] => format!("承租单位报告模板：{}", f.trim_end_matches(".json")),
        ["ledger", f] => format!("隐患台账：{}", f.trim_end_matches(".json")),
        _ => "其他数据文件".to_string(),
    }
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
                mtime_remote: re.mtime,
                mtime_local: 0,
                suggest: String::new(),
                selected: true,
            }),
            Some(le) if le.hash == re.hash => out.push(DiffItem {
                path: path.to_string(),
                kind: "same".into(),
                size_remote: re.size,
                size_local: le.size,
                mtime_remote: re.mtime,
                mtime_local: le.mtime,
                suggest: String::new(),
                selected: false,
            }),
            Some(le) => {
                // 内容不同：按修改时间给个参考建议，最终仍由用户勾选决定。
                // 时间相同却内容不同（如两台机器同时改）→ 标记为需人工判断。
                let suggest = if re.mtime == 0 || le.mtime == 0 {
                    "unknown"
                } else if re.mtime > le.mtime {
                    "remote_newer"
                } else if re.mtime < le.mtime {
                    "local_newer"
                } else {
                    "same_time"
                };
                out.push(DiffItem {
                    path: path.to_string(),
                    kind: "conflict".into(),
                    size_remote: re.size,
                    size_local: le.size,
                    mtime_remote: re.mtime,
                    mtime_local: le.mtime,
                    suggest: suggest.into(),
                    // 对方明显较新时默认替用户勾上（仍可取消）；其余情况不默认勾。
                    selected: suggest == "remote_newer",
                });
            }
        }
    }
    for (path, le) in &lm {
        if !rm.contains_key(*path) {
            out.push(DiffItem {
                path: path.to_string(),
                kind: "local_only".into(),
                size_remote: 0,
                size_local: le.size,
                mtime_remote: 0,
                mtime_local: le.mtime,
                suggest: String::new(),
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
            // 旧通道已停止/过期：通知它的线程退出，释放发现端口，避免新通道扫不到
            old.stop.store(true, Ordering::Relaxed);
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

    // 发现服务：在固定端口回答"本机正在提供同步，端口 X，配对码 Y"，
    // 让同一网络的另一台电脑能一键自动发现，不用手输 IP/端口/配对码。
    // 端口被占用就跳过（自动发现不可用，但手动填写仍然可用）。
    let disc_port = port;
    let disc_stop = stop.clone();
    let disc_expires = sess.expires_at;
    std::thread::spawn(move || {
        let listener = match TcpListener::bind((Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT)) {
            Ok(l) => l,
            Err(_) => return, // 端口占用：静默跳过发现
        };
        let _ = listener.set_nonblocking(true);
        while !disc_stop.load(Ordering::Relaxed) && now_secs() < disc_expires {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    // 只告诉对方“我在提供数据、端口是多少”，配对码必须由对方看本机屏幕后手输。
                    // 以前把配对码一起广播出去，同网段任何人都能直接拉走全部数据，配对码形同虚设。
                    let body = json!({
                        "port": disc_port,
                        "expires_at": disc_expires,
                    }).to_string();
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(), body
                    );
                    let _ = stream.write_all(head.as_bytes());
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(_) => break,
            }
        }
    });

    let mut g = host_slot().lock().unwrap_or_else(|e| e.into_inner());
    *g = Some(sess);
    Ok(json!({
        "code": code,
        "port": port,
        "ips": ips,
        "expires_in": HOST_TTL.as_secs(),
        "discovery": true,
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
        // 拒绝同步本机状态/日志文件（即使对方清单里出现过）。
        if p.components().any(|c| {
            c.as_os_str()
                .to_str()
                .map(|s| is_local_only_name(std::ffi::OsStr::new(s)) || is_cache_dir(std::ffi::OsStr::new(s)))
                .unwrap_or(false)
        }) {
            return Err(format!("该文件不参与同步：{rel}"));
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
    // 本机状态/日志文件即便出现在对方清单里也拒绝写入。
    if p.components().any(|c| {
        c.as_os_str()
            .to_str()
            .map(|s| is_local_only_name(std::ffi::OsStr::new(s)) || is_cache_dir(std::ffi::OsStr::new(s)))
            .unwrap_or(false)
    }) {
        return Err(format!("该文件不参与同步：{rel}"));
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
    let mut remote: Manifest = serde_json::from_slice(&body)
        .map_err(|e| format!("对方清单格式不对：{e}"))?;
    // 对方可能是旧版本，清单里仍含账号/日志等本机状态文件；这里再过滤一遍，
    // 保证界面上永远不出现这些不该同步的项。
    remote.files.retain(|e| {
        Path::new(&e.path)
            .components()
            .all(|c| {
                c.as_os_str()
                    .to_str()
                    .map(|s| {
                        !is_local_only_name(std::ffi::OsStr::new(s))
                            && !is_cache_dir(std::ffi::OsStr::new(s))
                    })
                    .unwrap_or(false)
            })
    });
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

/// 自动扫描同一局域网里正在「提供数据」的电脑。
/// 原理：提供方开通道时会在固定端口 DISCOVERY_PORT 应答；这里并发探测本机
/// 所在网段（/24）的所有地址，收集应答里的 IP/端口/配对码，自动填好，免手输。
/// 配对码仍然存在——它是安全锁，扫描只是把它自动带出来，不是取消它。
pub fn discover() -> Value {
    // 取本机局域网 IP，推算 /24 网段前缀。
    let own = lan_ips()
        .into_iter()
        .find_map(|s| s.parse::<Ipv4Addr>().ok())
        .or_else(|| {
            std::net::UdpSocket::bind("0.0.0.0:0")
                .ok()
                .and_then(|s| {
                    s.connect("8.8.8.8:80").ok()?;
                    s.local_addr().ok()?.ip().to_string().parse::<Ipv4Addr>().ok()
                })
        });
    let Some(own) = own else {
        return json!({"ok": false, "error": "无法获取本机局域网地址，请手动填写 IP/端口/配对码"});
    };
    let oct = own.octets();
    let prefix = format!("{}.{}.{}", oct[0], oct[1], oct[2]);

    let found = Arc::new(Mutex::new(Vec::<Value>::new()));
    let mut threads = Vec::new();
    for last in 1u8..=254 {
        let ip = format!("{prefix}.{last}");
        let found = found.clone();
        threads.push(std::thread::spawn(move || {
            let addr = SocketAddr::new(
                std::net::IpAddr::V4(ip.parse().unwrap()),
                DISCOVERY_PORT,
            );
            let mut stream = match TcpStream::connect_timeout(&addr, Duration::from_millis(400)) {
                Ok(s) => s,
                Err(_) => return,
            };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(600)));
            let req = b"GET /discover HTTP/1.1\r\nHost: local\r\nConnection: close\r\n\r\n";
            if stream.write_all(req).is_err() {
                return;
            }
            let mut buf = [0u8; 2048];
            let n = match stream.read(&mut buf) {
                Ok(n) => n,
                Err(_) => return,
            };
            let text = String::from_utf8_lossy(&buf[..n]);
            if !text.contains(" 200 ") {
                return;
            }
            let body = text.split("\r\n\r\n").nth(1).unwrap_or("");
            let v: Value = match serde_json::from_str(body) {
                Ok(v) => v,
                Err(_) => return,
            };
            let port = v.get("port").and_then(|x| x.as_u64()).unwrap_or(0) as u16;
            let expires = v.get("expires_at").and_then(|x| x.as_u64()).unwrap_or(0);
            if port > 0 && expires >= now_secs() {
                if let Ok(mut f) = found.lock() {
                    f.push(json!({"ip": ip, "port": port}));
                }
            }
        }));
    }
    for t in threads {
        let _ = t.join();
    }
    let mut list = found.lock().map(|g| g.clone()).unwrap_or_default();
    list.sort_by(|a, b| a["ip"].as_str().cmp(&b["ip"].as_str()));
    json!({"ok": true, "data": list})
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
