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

/// 已配对地址上次重新握手的时间。对方重置过密钥时，靠定期握手自动换回来，
/// 界面上不再需要手填密钥。
fn repair_slot() -> &'static Mutex<std::collections::HashMap<String, u64>> {
    static M: OnceLock<Mutex<std::collections::HashMap<String, u64>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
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

/// 本机每块 IPv4 网卡的（地址, 子网广播地址），缓存 60 秒。
///
/// 蒲公英这类虚拟组网软件会多出一块网卡，它的地址不是默认出口，
/// `255.255.255.255` 广播不会从它发出去，所以在虚拟网里发现不到对方。
/// 这里逐块网卡算定向广播，虚拟网能转发广播时就能自动发现。
pub fn local_v4_nets() -> Vec<(String, String)> {
    static CACHE: OnceLock<Mutex<(u64, Vec<(String, String)>)>> = OnceLock::new();
    let slot = CACHE.get_or_init(|| Mutex::new((0, Vec::new())));
    let now = now_secs();
    if let Ok(c) = slot.lock() {
        if c.0 != 0 && now.saturating_sub(c.0) < 60 {
            return c.1.clone();
        }
    }
    let fresh = local_v4_nets_now();
    if let Ok(mut c) = slot.lock() {
        *c = (now, fresh.clone());
    }
    fresh
}

#[cfg(windows)]
fn local_v4_nets_now() -> Vec<(String, String)> {
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new("ipconfig");
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let Ok(o) = cmd.output() else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&o.stdout);
    let mut out: Vec<(String, String)> = Vec::new();
    let mut pending: Option<String> = None;
    for line in text.lines() {
        if line.contains("IPv6") {
            continue;
        }
        if line.contains("IPv4") {
            pending = first_quad(line).filter(|ip| ip != "0.0.0.0" && !ip.starts_with("169.254."));
            continue;
        }
        // 中文系统的 ipconfig 是 GBK 输出，按 UTF-8 读出来“子网掩码”是乱码，
        // 所以不认关键字，改判“紧跟 IPv4 的下一行里那个点分地址是不是合法掩码”，
        // 这样中英文系统都适用。
        if pending.is_some() {
            if let Some(q) = first_quad(line) {
                if ipv4_u32(&q).map(is_netmask).unwrap_or(false) {
                    let ip = pending.take().unwrap_or_default();
                    if let Some(b) = broadcast_of(&ip, &q) {
                        if !out.iter().any(|x| x.0 == ip) {
                            out.push((ip, b));
                        }
                    }
                }
            }
        }
    }
    out
}

#[cfg(not(windows))]
fn local_v4_nets_now() -> Vec<(String, String)> {
    // 其它平台没有 ipconfig：只能拿到默认出口，按 /24 估算广播地址。
    let ip = lan_ipv4();
    match broadcast_of(&ip, "255.255.255.0") {
        Some(b) => vec![(ip, b)],
        None => Vec::new(),
    }
}

/// 从一行文本里取第一个完整的 a.b.c.d（允许 255.255.255.0 这种掩码）。
fn first_quad(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
            i += 1;
        }
        let token = &line[start..i];
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() == 4 && parts.iter().all(|p| !p.is_empty() && p.parse::<u8>().is_ok()) {
            return Some(token.to_string());
        }
    }
    None
}

fn ipv4_u32(s: &str) -> Option<u32> {
    let parts: Vec<u32> = s
        .split('.')
        .map(|p| p.parse::<u32>().ok())
        .collect::<Option<Vec<u32>>>()?;
    if parts.len() != 4 || parts.iter().any(|v| *v > 255) {
        return None;
    }
    Some((parts[0] << 24) | (parts[1] << 16) | (parts[2] << 8) | parts[3])
}

fn u32_ipv4(v: u32) -> String {
    format!("{}.{}.{}.{}", (v >> 24) & 255, (v >> 16) & 255, (v >> 8) & 255, v & 255)
}

/// 是否是合法子网掩码（连续的 1 后接连续的 0）。
fn is_netmask(m: u32) -> bool {
    m != 0 && ((!m).wrapping_add(1) & !m) == 0
}

/// 由地址和子网掩码算广播地址；掩码为 0 或格式不对时返回 None。
fn broadcast_of(ip: &str, mask: &str) -> Option<String> {
    let a = ipv4_u32(ip)?;
    let m = ipv4_u32(mask)?;
    if m == 0 {
        return None;
    }
    Some(u32_ipv4(a | !m))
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
///
/// 除了默认出口和 IPv6，把每块网卡的 IPv4 都带上（包括蒲公英这类虚拟网卡），
/// 这样跨网时对方粘贴一次连接码就能直接连到虚拟网地址，不用手抄。
pub fn make_code(root: &Path) -> String {
    let cfg = crate::sync2::load_config(root);
    let mut addrs: Vec<String> = Vec::new();
    let mut push = |a: String| {
        if !addrs.iter().any(|x| x == &a) {
            addrs.push(a);
        }
    };
    let v6 = ipv6_addr();
    if !v6.is_empty() {
        push(format!("[{v6}]:{}", cfg.port));
    }
    let v4 = lan_ipv4();
    if !v4.is_empty() {
        push(format!("{v4}:{}", cfg.port));
    }
    for (ip, _) in local_v4_nets() {
        if !ip.is_empty() {
            push(format!("{ip}:{}", cfg.port));
        }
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
                // 用户主动粘贴连接码＝明确要同步，这里自动打开开关。
                let mut c = crate::sync2::load_config(&st.root);
                if !c.enabled {
                    c.enabled = true;
                    let _ = crate::sync2::save_config(&st.root, &c);
                }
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
    // 用户关掉「启用自动同步」或不允许自动发现时，不再广播。
    if !cfg.enabled || !cfg.auto_discover {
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
    // 全局广播只从默认网卡出去；虚拟网卡（蒲公英等）要分别发定向广播，
    // 否则登录了虚拟网也发现不到对方。同机多实例测试再补发一次回环。
    let mut targets: Vec<String> = vec!["255.255.255.255".into(), "127.0.0.1".into()];
    for (_, b) in local_v4_nets() {
        if !b.is_empty() && !targets.iter().any(|t| t == &b) {
            targets.push(b);
        }
    }
    for t in &targets {
        let _ = sock.send_to(&text, (t.as_str(), DISCOVERY_PORT));
    }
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
    // 关掉自动同步、或不允许自动发现时，不处理别人广播，也不自动配对
    // （手动粘贴连接码仍然可用）。
    if !cfg.enabled || !cfg.auto_discover {
        return;
    }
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
    let addr = if ip.contains(':') {
        format!("[{ip}]:{}", b.port)
    } else {
        format!("{ip}:{}", b.port)
    };
    // 没配对过的：立即配对。已配对过的：每 5 分钟重新握手一次，
    // 对方重置过密钥时能自动换回来（界面上已经没有手填密钥的入口）。
    let already = crate::sync2::load_config(&st.root)
        .peers
        .iter()
        .any(|p| p == &addr);
    let should_pair = if already {
        let mut seen = repair_slot().lock().unwrap_or_else(|e| e.into_inner());
        let last = seen.get(&addr).copied().unwrap_or(0);
        if now.saturating_sub(last) >= 300 {
            seen.retain(|_, t| now.saturating_sub(*t) < 3600);
            seen.insert(addr.clone(), now);
            true
        } else {
            false
        }
    } else {
        true
    };
    if should_pair {
        let paired = if same_group {
            crate::sync2::pair_with(&st.root, &ip, b.port)
        } else {
            // 连接码不同：仅限同一局域网、双方都开着自动发现时自动配对。
            crate::sync2::pair_with_lan(&st.root, &ip, b.port)
        };
        if let Ok(()) = paired {
            if !already {
                crate::api::log_op(
                    st,
                    &format!("直连同步：局域网发现「{}」（{addr}），已自动配对", b.name),
                );
            }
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

    #[test]
    fn broadcast_from_mask() {
        assert_eq!(broadcast_of("192.168.110.43", "255.255.255.0").unwrap(), "192.168.110.255");
        // 蒲公英常见的 /24 虚拟网段，同样能算出来。
        assert_eq!(broadcast_of("10.168.1.7", "255.255.255.0").unwrap(), "10.168.1.255");
        assert_eq!(broadcast_of("172.20.5.9", "255.255.0.0").unwrap(), "172.20.255.255");
        // 掩码为 0 或地址不合法时不能瞎发广播。
        assert!(broadcast_of("192.168.1.5", "0.0.0.0").is_none());
        assert!(broadcast_of("192.168.1.500", "255.255.255.0").is_none());
    }

    #[test]
    fn netmask_detection() {
        for m in ["255.255.255.0", "255.255.0.0", "255.255.255.255", "255.255.255.252"] {
            assert!(is_netmask(ipv4_u32(m).unwrap()), "{m} 应是掩码");
        }
        for m in ["0.0.0.0", "172.0.0.1", "255.0.255.0", "255.255.255.1"] {
            assert!(!is_netmask(ipv4_u32(m).unwrap()), "{m} 不是掩码");
        }
    }

    #[test]
    fn quad_parsing_keeps_mask() {
        // ipconfig 中文/英文两种输出都要能取到地址和掩码。
        assert_eq!(first_quad("   IPv4 地址 . . . . . . . . . . . . : 192.168.110.43").unwrap(), "192.168.110.43");
        assert_eq!(first_quad("   子网掩码  . . . . . . . . . . . . : 255.255.255.0").unwrap(), "255.255.255.0");
        assert_eq!(first_quad("   Subnet Mask . . . . . . . . . . . : 255.255.0.0").unwrap(), "255.255.0.0");
        assert!(first_quad("   IPv4 Address. . . . . . . . . . . : 10.168.1.6").is_some());
    }
}
