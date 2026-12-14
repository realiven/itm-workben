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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

type AddrList = Vec<(String, String)>;

const DISCOVERY_PORT: u16 = 17879;
const APP_TAG: &str = "itm-workben";

/// 用户点「重新查找」时置位，广播线程下一轮立刻补发，不用等 10 秒周期。
static FORCE_DISCOVER: AtomicBool = AtomicBool::new(false);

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

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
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

/// 本机每块 IPv4 网卡的（地址, 子网广播地址），缓存 5 分钟。
///
/// 蒲公英这类虚拟组网软件会多出一块网卡，它的地址不是默认出口，
/// `255.255.255.255` 广播不会从它发出去，所以在虚拟网里发现不到对方。
/// 这里逐块网卡算定向广播，虚拟网能转发广播时就能自动发现。
pub fn local_v4_nets() -> Vec<(String, String)> {
    static CACHE: OnceLock<Mutex<(u64, AddrList)>> = OnceLock::new();
    let slot = CACHE.get_or_init(|| Mutex::new((0, Vec::new())));
    let now = now_secs();
    if let Ok(c) = slot.lock() {
        // 网卡不会几秒钟变一次；ipconfig 是独立进程，拉长到 5 分钟能明显降 CPU。
        if c.0 != 0 && now.saturating_sub(c.0) < 300 {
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
        if parts.len() == 4
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.parse::<u8>().is_ok())
        {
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
    format!(
        "{}.{}.{}.{}",
        (v >> 24) & 255,
        (v >> 16) & 255,
        (v >> 8) & 255,
        v & 255
    )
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

/// 组网软件的品牌关键字：这些网卡优先当作“远程”。
fn is_overlay_adapter(name: &str) -> bool {
    let n = name.to_lowercase();
    [
        "oray",
        "pgy",
        "蒲公英",
        "zerotier",
        "easytier",
        "tailscale",
        "netbird",
        "wireguard",
        "openvpn",
        "tap-windows",
        "tun",
    ]
    .iter()
    .any(|k| n.contains(k))
}

/// 通用虚拟网卡：只有没认出品牌时才兜底，且排除 Hyper-V 默认交换机。
fn is_generic_virtual(name: &str) -> bool {
    let n = name.to_lowercase();
    (n.contains("virtual") || n.contains("虚拟") || n.contains("vpn")) && !n.contains("hyper-v")
}

/// 本机 IP 及所属网卡名（ipconfig 的“适配器 xxx”标题），缓存 10 分钟。
/// 这个函数要起 PowerShell，属于最贵的探测，只在配对/判断虚拟网时用，
/// 缓存拉长到 10 分钟，避免常驻后台每分钟拉起一个 PowerShell。
#[cfg(windows)]
fn adapter_desc_map() -> Vec<(String, String)> {
    static CACHE: OnceLock<Mutex<(u64, AddrList)>> = OnceLock::new();
    let slot = CACHE.get_or_init(|| Mutex::new((0, Vec::new())));
    let now = now_secs();
    if let Ok(c) = slot.lock() {
        if c.0 != 0 && now.saturating_sub(c.0) < 600 {
            return c.1.clone();
        }
    }
    let mut fresh: Vec<(String, String)> = Vec::new();
    let script = "Get-NetIPAddress -AddressFamily IPv4 | ForEach-Object { $_.IPAddress + '|' + (Get-NetAdapter -InterfaceIndex $_.InterfaceIndex -ErrorAction SilentlyContinue).InterfaceDescription }";
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new("powershell");
    cmd.args(["-NoProfile", "-Command", script]);
    cmd.creation_flags(0x0800_0000);
    if let Ok(o) = cmd.output() {
        let text = String::from_utf8_lossy(&o.stdout);
        for line in text.lines() {
            if let Some((ip, desc)) = line.split_once('|') {
                let ip = ip.trim();
                let desc = desc.trim();
                if !ip.is_empty() && !fresh.iter().any(|(x, _)| x == ip) {
                    fresh.push((ip.to_string(), desc.to_string()));
                }
            }
        }
    }
    if let Ok(mut c) = slot.lock() {
        *c = (now, fresh.clone());
    }
    fresh
}

/// 本机 IP 及所属网卡描述（用于区分物理网卡和虚拟组网网卡），缓存 60 秒。
fn local_addrs_with_adapter() -> Vec<(String, String)> {
    #[cfg(windows)]
    {
        let list = adapter_desc_map();
        if !list.is_empty() {
            return list;
        }
    }
    let ip = lan_ipv4();
    if ip.is_empty() {
        Vec::new()
    } else {
        vec![(ip, String::new())]
    }
}

/// 本机的（局域网 IP, 远程 IP）：默认出口那块网卡算局域网，虚拟网卡算远程。
pub fn self_lan_remote() -> (String, String) {
    let lan = lan_ipv4();
    let list = local_addrs_with_adapter();
    let mut remote = String::new();
    let mut fallback = String::new();
    for (ip, adapter) in &list {
        if ip == &lan || ip.starts_with("169.254.") {
            continue;
        }
        if is_overlay_adapter(adapter) {
            remote = ip.clone();
            break;
        }
        if fallback.is_empty() && is_generic_virtual(adapter) {
            fallback = ip.clone();
        }
    }
    if remote.is_empty() {
        remote = fallback;
    }
    let lan_out = if lan.is_empty() {
        list.iter()
            .map(|(ip, _)| ip.clone())
            .find(|ip| !ip.starts_with("169.254."))
            .unwrap_or_default()
    } else {
        lan
    };
    (lan_out, remote)
}

/// 来源 IP 是否和本机某块网卡在同一个 /24（用来判断对方是局域网还是远程）。
pub fn is_same_lan(ip: &str) -> bool {
    let prefix = |s: &str| {
        s.rsplit_once('.')
            .map(|(p, _)| p.to_string())
            .unwrap_or_default()
    };
    let src = prefix(ip);
    !src.is_empty()
        && local_addrs_with_adapter()
            .iter()
            .any(|(x, _)| prefix(x) == src)
}

/// 手动填多个地址（IP 或 IP:端口），逐个配对。
/// 地址可以用逗号、空格、分号或换行分隔；端口不写时用本机同步端口。
/// 每台最多等 3 秒，避免一台连不上拖住全部。
pub fn connect_addrs(root: &Path, input: &str) -> Value {
    let mut results: Vec<Value> = Vec::new();
    // 用户填过的完整列表（含本机），保存下来供界面回显。
    let mut saved: Vec<String> = Vec::new();
    let mut ok_count = 0usize;
    let mut self_count = 0usize;
    for raw in input.split(|c: char| matches!(c, '，' | ',' | '；' | ';') || c.is_whitespace()) {
        let raw = raw.trim();
        if raw.is_empty() || saved.len() >= 32 {
            continue;
        }
        // 端口没写时用默认 17878，而不是本机端口：
        // 本机可能为了测试改成别的端口，对方通常还是默认端口。
        let (host, port) = match crate::sync2::split_peer(raw, crate::sync2::DEFAULT_PORT) {
            Ok(v) => v,
            Err(e) => {
                results.push(json!({"addr": raw, "ok": false, "error": e}));
                if !saved.iter().any(|x| x == raw) {
                    saved.push(raw.to_string());
                }
                continue;
            }
        };
        let addr = format!("{host}:{port}");
        if !saved.iter().any(|x| x == &addr) {
            saved.push(addr.clone());
        }
        // 填了本机地址就跳过：同步只发生在不同电脑之间。
        let is_self = host
            .split('%')
            .next()
            .and_then(|h| h.parse::<std::net::IpAddr>().ok())
            .map(|ip| crate::sync2::is_self_ip(&ip))
            .unwrap_or(false);
        if is_self {
            self_count += 1;
            results.push(json!({"addr": addr, "ok": true, "self": true, "note": "本机，已跳过"}));
            continue;
        }
        match crate::sync2::pair_with_lan_quick(root, &host, port) {
            Ok(()) => {
                ok_count += 1;
                results.push(json!({"addr": addr, "ok": true}));
            }
            Err(e) => results.push(json!({"addr": addr, "ok": false, "error": e})),
        }
    }
    // 用读改写整段更新，避免和后台配对线程同时保存时互相覆盖。
    let _ = crate::sync2::update_config(root, |cfg| {
        cfg.manual_peers = saved.clone();
    });
    if ok_count > 0 {
        crate::sync2::kick();
    }
    json!({
        "ok": ok_count > 0,
        "ok_count": ok_count,
        "self_count": self_count,
        "manual_peers": saved,
        "results": results
    })
}

// ---------- 局域网发现 ----------

#[derive(Serialize, Deserialize)]
struct Beacon {
    app: String,
    machine: String,
    name: String,
    port: u16,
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
    // 关掉自动同步、或不允许自动发现时，不处理别人广播，也不自动配对。
    if !cfg.enabled || !cfg.auto_discover {
        return;
    }
    let me = crate::sync2::machine_info(&st.root);
    if b.machine == me.0 {
        return;
    }
    if !b.auto {
        // 对方明确不允许自动配对：只显示，不配对。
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
        let paired = crate::sync2::pair_with_lan(&st.root, &ip, b.port);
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
    std::thread::spawn(move || {
        let Ok(sock) = UdpSocket::bind(("0.0.0.0", DISCOVERY_PORT)) else {
            // 端口被占用（比如同机开了两个实例）就跳过自动发现，手动连接仍可用。
            return;
        };
        let _ = sock.set_broadcast(true);
        // 800ms 超时只为让“重新查找”最多等一秒就能补发；平时 recv 阻塞，不占 CPU。
        let _ = sock.set_read_timeout(Some(Duration::from_millis(800)));
        let mut last_send = Instant::now() - Duration::from_secs(30);
        let mut buf = [0u8; 2048];
        loop {
            // 自动发现每 10 秒广播一次即可：配对不是秒级业务，没必要 3 秒一包。
            // 用户点“重新查找”时 FORCE_DISCOVER 立即补发一次。
            let force = FORCE_DISCOVER.swap(false, Ordering::Relaxed);
            if force || last_send.elapsed() >= Duration::from_secs(10) {
                send_beacon(&sock, &st);
                last_send = Instant::now();
            }
            if let Ok((n, from)) = sock.recv_from(&mut buf) {
                handle_beacon(&st, &buf[..n], from);
            }
        }
    });
}

/// 「重新查找」：让广播线程立刻补发一次，短暂收集后返回结果。
pub fn discover_now() -> Value {
    FORCE_DISCOVER.store(true, Ordering::Relaxed);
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
    json!({
        "port": cfg.port,
        "lan_ip": lan_ipv4(),
        "devices": devices,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadcast_from_mask() {
        assert_eq!(
            broadcast_of("192.168.110.43", "255.255.255.0").unwrap(),
            "192.168.110.255"
        );
        // 蒲公英常见的 /24 虚拟网段，同样能算出来。
        assert_eq!(
            broadcast_of("10.168.1.7", "255.255.255.0").unwrap(),
            "10.168.1.255"
        );
        assert_eq!(
            broadcast_of("172.20.5.9", "255.255.0.0").unwrap(),
            "172.20.255.255"
        );
        // 掩码为 0 或地址不合法时不能瞎发广播。
        assert!(broadcast_of("192.168.1.5", "0.0.0.0").is_none());
        assert!(broadcast_of("192.168.1.500", "255.255.255.0").is_none());
    }

    #[test]
    fn netmask_detection() {
        for m in [
            "255.255.255.0",
            "255.255.0.0",
            "255.255.255.255",
            "255.255.255.252",
        ] {
            assert!(is_netmask(ipv4_u32(m).unwrap()), "{m} 应是掩码");
        }
        for m in ["0.0.0.0", "172.0.0.1", "255.0.255.0", "255.255.255.1"] {
            assert!(!is_netmask(ipv4_u32(m).unwrap()), "{m} 不是掩码");
        }
    }

    #[test]
    fn quad_parsing_keeps_mask() {
        // ipconfig 中文/英文两种输出都要能取到地址和掩码。
        assert_eq!(
            first_quad("   IPv4 地址 . . . . . . . . . . . . : 192.168.110.43").unwrap(),
            "192.168.110.43"
        );
        assert_eq!(
            first_quad("   子网掩码  . . . . . . . . . . . . : 255.255.255.0").unwrap(),
            "255.255.255.0"
        );
        assert_eq!(
            first_quad("   Subnet Mask . . . . . . . . . . . : 255.255.0.0").unwrap(),
            "255.255.0.0"
        );
        assert!(first_quad("   IPv4 Address. . . . . . . . . . . : 10.168.1.6").is_some());
    }
}
