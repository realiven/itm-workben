//! 直连同步：局域网自动发现 + 连接码配对 + 本机地址检测。
//!
//! 不依赖任何第三方组网软件，也不需要登录账号：
//! - 同一局域网的电脑通过 UDP 广播互相发现，带相同「连接码」才自动配对；
//! - 异地时由用户把一台电脑的连接码复制给另一台，粘贴一次即完成配对；
//! - 有公网 IPv6 时可以直接连，没有时只能走局域网或后续的中转服务器。
//!
//! 数据仍然走 `sync2` 的增量拉取、墓碑和条目合并逻辑，这里只负责
//! 「怎么找到对方」和「把对方地址写进 peers」。

use crate::store::AppState;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::net::{SocketAddr, UdpSocket};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const DISCOVERY_PORT: u16 = 17879;
const APP_TAG: &str = "itm-workben";

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct Device {
    pub ip: String,
    pub port: u16,
    pub name: String,
    pub machine: String,
    pub last_seen: u64,
}

fn devices_slot() -> &'static Mutex<Vec<Device>> {
    static D: OnceLock<Mutex<Vec<Device>>> = OnceLock::new();
    D.get_or_init(|| Mutex::new(Vec::new()))
}

#[derive(Clone, Default)]
struct NetInfo {
    public_ip: String,
    ipv6: String,
    last_check: u64,
}

fn info_slot() -> &'static Mutex<NetInfo> {
    static I: OnceLock<Mutex<NetInfo>> = OnceLock::new();
    I.get_or_init(|| Mutex::new(NetInfo::default()))
}

#[cfg(windows)]
fn no_window(cmd: &mut std::process::Command) -> &mut std::process::Command {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000)
}

#[cfg(not(windows))]
fn no_window(cmd: &mut std::process::Command) -> &mut std::process::Command {
    cmd
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn hash_fp(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in s.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:08x}", (h >> 32) as u32)
}

/// 本机默认出口 IPv4（局域网地址）。
fn lan_ipv4() -> String {
    let mut out = String::new();
    if let Ok(s) = UdpSocket::bind("0.0.0.0:0") {
        if s.connect("8.8.8.8:80").is_ok() {
            if let Ok(a) = s.local_addr() {
                out = a.ip().to_string();
            }
        }
    }
    out
}

/// 本机默认出口 IPv6（有公网/运营商 IPv6 时才有）。
pub fn ipv6_addr() -> String {
    let mut out = String::new();
    if let Ok(s) = UdpSocket::bind("[::]:0") {
        if s.connect("[2400:3200::1]:80").is_ok() {
            if let Ok(a) = s.local_addr() {
                let ip = a.ip();
                if matches!(ip, std::net::IpAddr::V6(v6) if !v6.is_loopback() && !v6.is_unspecified()) {
                    out = ip.to_string();
                }
            }
        }
    }
    out
}

/// 通过系统 curl 查询公网出口 IP。只用于展示和判断有没有公网地址，不传业务数据。
fn query_public_ip() -> String {
    let mut cmd = std::process::Command::new("curl.exe");
    cmd.args(["-s", "--max-time", "6", "https://myip.ipip.net"]);
    no_window(&mut cmd);
    let Ok(out) = cmd.output() else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    // 形如：当前 IP：1.2.3.4  来自于：...
    for part in text.split(|c: char| !(c.is_ascii_digit() || c == '.')) {
        let parts: Vec<&str> = part.split('.').collect();
        if parts.len() == 4 && parts.iter().all(|p| !p.is_empty() && p.parse::<u8>().is_ok()) {
            return part.to_string();
        }
    }
    String::new()
}

fn refresh_net_info(force: bool) {
    let mut info = info_slot().lock().unwrap_or_else(|e| e.into_inner());
    if !force && now_secs().saturating_sub(info.last_check) < 300 {
        return;
    }
    info.public_ip = query_public_ip();
    info.ipv6 = ipv6_addr();
    info.last_check = now_secs();
}

// ---------- 连接码 ----------

fn b64url_encode(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(T[((n >> 6) & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(T[(n & 63) as usize] as char);
        }
    }
    out
}

fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'-' => Some(62),
            b'_' => Some(63),
            _ => None,
        }
    }
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    for chunk in bytes.chunks(4) {
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= val(c)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

/// 连接码内容：令牌 + 本机可用地址。
pub fn make_code(root: &Path) -> String {
    let cfg = crate::sync2::load_config(root);
    let mut addrs: Vec<String> = Vec::new();
    let v6 = ipv6_addr();
    if !v6.is_empty() {
        addrs.push(format!("[{v6}]:{}", cfg.port));
    }
    let v4 = lan_ipv4();
    if !v4.is_empty() {
        addrs.push(format!("{v4}:{}", cfg.port));
    }
    if addrs.is_empty() {
        addrs.push(format!("127.0.0.1:{}", cfg.port));
    }
    let payload = format!("{}|{}", cfg.pair_token, addrs.join("|"));
    format!("ITM1-{}", b64url_encode(payload.as_bytes()))
}

fn parse_code(code: &str) -> Option<(String, Vec<String>)> {
    let body = code.trim().strip_prefix("ITM1-")?;
    let raw = b64url_decode(body)?;
    let text = String::from_utf8(raw).ok()?;
    let mut it = text.split('|');
    let token = it.next()?.trim().to_string();
    if token.chars().count() < 6 || token.chars().count() > 64 {
        return None;
    }
    let addrs: Vec<String> = it
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    // 连接码被截断/改坏时，解码结果里可能夹带控制字符或乱码。
    // 这里直接判为格式错误，避免把底层解析错误原文（如 NUL byte）抛给用户。
    if addrs.is_empty() || addrs.iter().any(|a| !addr_looks_valid(a)) {
        return None;
    }
    Some((token, addrs))
}

/// 连接码里的地址只允许 IP / 主机名 / IPv6 方括号和端口这些字符。
fn addr_looks_valid(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '[' | ']')
        })
}

/// 用户粘贴另一台的连接码：采用对方的令牌，并依次尝试码里的地址。
pub fn connect_with_code(st: &AppState, code: &str) -> Value {
    let Some((token, addrs)) = parse_code(code) else {
        return json!({"ok": false, "error": "连接码格式不正确，请整段复制"});
    };
    if addrs.is_empty() {
        return json!({"ok": false, "error": "连接码里没有可用地址，请在另一台重新生成"});
    }
    let cfg = crate::sync2::load_config(&st.root);
    let mut last = String::new();
    for addr in &addrs {
        let Ok((host, port)) = crate::sync2::split_peer(addr, cfg.port) else {
            continue;
        };
        // 令牌随配对成功一起落盘；任一步失败都保持本机原配置不变（QA-002）。
        match crate::sync2::pair_with_token(&st.root, &host, port, Some(&token)) {
            Ok(()) => {
                crate::api::log_op(st, &format!("直连同步：已通过连接码连接 {addr}"));
                crate::sync2::kick();
                return json!({"ok": true, "addr": addr});
            }
            Err(e) => last = e,
        }
    }
    // 失败原因只写日志，给用户的提示保持可读，不暴露 socket/解析错误原文。
    crate::api::log_op(st, &format!("直连同步：连接码地址均失败：{last}"));
    json!({"ok": false, "error": "连接码里的地址都连不上，请确认各台电脑在同一网络、对方工作台已打开后重试"})
}

// ---------- 局域网发现 ----------

#[derive(Serialize, Deserialize)]
struct Beacon {
    app: String,
    machine: String,
    name: String,
    port: u16,
    fp: String,
    /// 对方是否允许「同一局域网自动配对」。老版本没有这个字段，
    /// 默认 false；新版本默认 true。
    #[serde(default)]
    auto: bool,
}

fn send_beacon(sock: &UdpSocket, st: &AppState) {
    let cfg = crate::sync2::load_config(&st.root);
    if !cfg.enabled && !cfg.auto_discover {
        return;
    }
    let m = crate::sync2::machine_info(&st.root);
    let beacon = Beacon {
        app: APP_TAG.to_string(),
        machine: m.0,
        name: m.1,
        port: cfg.port,
        fp: hash_fp(&cfg.pair_token),
        auto: cfg.auto_discover,
    };
    let Ok(text) = serde_json::to_vec(&beacon) else {
        return;
    };
    let _ = sock.send_to(&text, ("255.255.255.255", DISCOVERY_PORT));
    // 同机多实例测试时 255.255.255.255 不一定能收到，补发本机回环。
    let _ = sock.send_to(&text, ("127.0.0.1", DISCOVERY_PORT));
}

fn handle_beacon(st: &AppState, data: &[u8], from: SocketAddr) {
    // 本机地址发来的广播＝同一台电脑上的另一个实例（如开发版 + 在用版）。
    // 绝不自动配对，否则测试数据会通过同步写进真实数据。
    if crate::sync2::is_self_ip(&from.ip()) {
        return;
    }
    let Ok(b) = serde_json::from_slice::<Beacon>(data) else {
        return;
    };
    if b.app != APP_TAG || b.machine.is_empty() || b.port < 1024 {
        return;
    }
    let cfg = crate::sync2::load_config(&st.root);
    let me = crate::sync2::machine_info(&st.root);
    if b.machine == me.0 {
        return;
    }
    let same_group = b.fp == hash_fp(&cfg.pair_token);
    if !same_group && !(b.auto && cfg.auto_discover) {
        // 连接码不同，而且对方明确不允许自动配对：只显示不配对。
        // 新版本默认允许同一局域网自动配对，首次使用不必再粘贴连接码。
        return;
    }
    let ip = from.ip().to_string();
    let now = now_secs();
    {
        let mut list = devices_slot().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(d) = list.iter_mut().find(|d| d.ip == ip && d.port == b.port) {
            d.name = b.name.clone();
            d.last_seen = now;
        } else {
            list.push(Device {
                ip: ip.clone(),
                port: b.port,
                name: b.name.clone(),
                machine: b.machine.clone(),
                last_seen: now,
            });
        }
        list.retain(|d| now.saturating_sub(d.last_seen) < 120);
    }
    // 已配对的跳过；未配对的自动交换密钥。
    let addr = if ip.contains(':') {
        format!("[{ip}]:{}", b.port)
    } else {
        format!("{ip}:{}", b.port)
    };
    let already = crate::sync2::load_config(&st.root)
        .peers
        .iter()
        .any(|p| p == &addr);
    if !already {
        let paired = if same_group {
            crate::sync2::pair_with(&st.root, &ip, b.port)
        } else {
            // 连接码不同：仅限同一局域网、双方都开着自动发现时自动配对。
            crate::sync2::pair_with_lan(&st.root, &ip, b.port)
        };
        if let Ok(()) = paired {
            crate::api::log_op(
                st,
                &format!("直连同步：局域网发现「{}」（{addr}），已自动配对", b.name),
            );
            crate::sync2::kick();
        }
    }
}

pub fn start(st: std::sync::Arc<AppState>) {
    // 地址检测线程（公网 IP / IPv6），每 5 分钟一次。
    {
        let st = st.clone();
        std::thread::spawn(move || loop {
            refresh_net_info(false);
            let _ = &st;
            std::thread::sleep(Duration::from_secs(60));
        });
    }
    std::thread::spawn(move || {
        let Ok(sock) = UdpSocket::bind(("0.0.0.0", DISCOVERY_PORT)) else {
            // 端口被占用（比如同机开了两个实例）就跳过自动发现，手动连接仍可用。
            return;
        };
        let _ = sock.set_broadcast(true);
        let _ = sock.set_read_timeout(Some(Duration::from_millis(800)));
        let mut last_send = Instant::now() - Duration::from_secs(10);
        let mut buf = [0u8; 2048];
        loop {
            if last_send.elapsed() >= Duration::from_secs(3) {
                send_beacon(&sock, &st);
                last_send = Instant::now();
            }
            match sock.recv_from(&mut buf) {
                Ok((n, from)) => handle_beacon(&st, &buf[..n], from),
                Err(_) => {}
            }
        }
    });
}

/// 「重新查找」：补发一次广播，短暂收集后返回结果。
pub fn discover_now() -> Value {
    // 广播线程本身每 3 秒就发一次，这里只需等待一个周期并读设备表。
    std::thread::sleep(Duration::from_millis(1200));
    let list = devices_slot().lock().unwrap_or_else(|e| e.into_inner());
    let now = now_secs();
    let names: Vec<String> = list
        .iter()
        .filter(|d| now.saturating_sub(d.last_seen) < 120)
        .map(|d| d.name.clone())
        .collect();
    json!({
        "ok": true,
        "found": names.len(),
        "names": names,
        "scanned": list.len(),
    })
}

pub fn status_json(root: &Path) -> Value {
    refresh_net_info(false);
    let info = info_slot().lock().unwrap_or_else(|e| e.into_inner()).clone();
    let cfg = crate::sync2::load_config(root);
    let list = devices_slot().lock().unwrap_or_else(|e| e.into_inner());
    let now = now_secs();
    let devices: Vec<Value> = list
        .iter()
        .filter(|d| now.saturating_sub(d.last_seen) < 120)
        .map(|d| {
            json!({
                "name": d.name,
                "addr": if d.ip.contains(':') { format!("[{}]:{}", d.ip, d.port) } else { format!("{}:{}", d.ip, d.port) },
                "online": now.saturating_sub(d.last_seen) < 15,
            })
        })
        .collect();
    let note = if !info.ipv6.is_empty() {
        "已检测到公网 IPv6，异地也可以直连"
    } else if !info.public_ip.is_empty() {
        "当前网络没有分配公网 IPv6（局域网同步不受影响）；异地需要在路由器上做端口映射"
    } else {
        "当前网络没有公网地址；同一局域网可自动直连，异地需要双方都有公网 IPv6"
    };
    json!({
        "pair_token": cfg.pair_token,
        "code": make_code(root),
        "port": cfg.port,
        "lan_ip": lan_ipv4(),
        "ipv6": info.ipv6,
        "public_ip": info.public_ip,
        "can_direct": !info.ipv6.is_empty(),
        "note": note,
        "devices": devices,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_round_trip() {
        let payload = "abc123def456|192.168.1.5:17878|[2408:8207::1]:17878";
        let enc = b64url_encode(payload.as_bytes());
        let dec = b64url_decode(&enc).unwrap();
        assert_eq!(dec, payload.as_bytes());
        let (token, addrs) = parse_code(&format!("ITM1-{enc}")).unwrap();
        assert_eq!(token, "abc123def456");
        assert_eq!(addrs.len(), 2);
    }

    #[test]
    fn code_rejects_bad_input() {
        assert!(parse_code("nope").is_none());
        assert!(parse_code("ITM1-!!!").is_none());
        assert!(parse_code("ITM1-").is_none());
    }

    #[test]
    fn code_rejects_corrupted_address() {
        // 连接码被改坏后解码出的地址夹带控制字符：应判格式错误，不能把解析错误抛给用户。
        let payload = "abc123def456|192.168.1.5:17878\u{0}BAD";
        let enc = b64url_encode(payload.as_bytes());
        assert!(parse_code(&format!("ITM1-{enc}")).is_none());
        assert!(!addr_looks_valid("192.168.1.5:17878\u{0}BAD"));
        assert!(addr_looks_valid("[2408:8207::1]:17878"));
    }

    #[test]
    fn token_fingerprint_is_stable() {
        assert_eq!(hash_fp("abc"), hash_fp("abc"));
        assert_ne!(hash_fp("abc"), hash_fp("abd"));
    }
}
