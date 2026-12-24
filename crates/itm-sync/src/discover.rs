//! UDP 局域网发现（发现结果只填地址；真正配对仍走 Noise XX + SAS 确认）。
//!
//! 协议是单行文本：`ITMDISC1 PROBE <device_id_hex>` 与
//! `ITMDISC1 RESP <device_id_hex> <tcp_port> <name> [machine_id] [auto_pair]`。
//! 只暴露设备 ID、同步端口、主机名、机器标识和是否允许局域网自动配对；
//! 兼容旧格式（后两段缺省时 machine 为空、auto_pair 视为 true）。

use crate::blob::{hex, hex_byte};
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

pub const DISCOVERY_PORT: u16 = 7838;
/// 同步服务默认监听端口（旧版探测包不带端口时用它回连）。
pub const DEFAULT_SYNC_PORT: u16 = 7837;
const MAGIC: &str = "ITMDISC1";
/// `recv_from` 连续出错到这个次数就重建套接字（原套接字可能已经坏了）。
const REBUILD_AFTER_FAILURES: u32 = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredPeer {
    pub device_id: [u8; 16],
    pub addr: String,
    pub name: String,
    pub tcp_port: u16,
    /// 对端机器标识（区分同一台电脑上的多个实例，不自动跟自己配对）。
    pub machine: String,
    /// 对端是否允许局域网自动配对（默认 true，兼容旧格式）。
    pub auto_pair: bool,
}

/// 解析 32 个十六进制字符的设备 ID。输入来自局域网上任何人都能发的 UDP 包，
/// 所以按字节取值；用 `&text[a..b]` 切片遇到多字节字符会 panic。
fn parse_device_id(text: &str) -> Option<[u8; 16]> {
    let bytes = text.as_bytes();
    if bytes.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = hex_byte(&bytes[i * 2..i * 2 + 2])?;
    }
    Some(out)
}

/// 扩展探测包：带本机同步端口、电脑名和机器标识，收到探测的一方可直接回连同步。
/// 旧版只认前三段，额外字段会被忽略，兼容旧客户端。
pub fn probe_packet_with(device_id: &[u8; 16], tcp_port: u16, name: &str, machine: &str) -> Vec<u8> {
    let name = clean_token(name);
    let machine = if machine.is_empty() { "-".to_string() } else { clean_token(machine) };
    format!("{MAGIC} PROBE {} {tcp_port} {name} {machine}", hex(device_id)).into_bytes()
}

pub fn probe_packet(device_id: &[u8; 16]) -> Vec<u8> {
    format!("{MAGIC} PROBE {}", hex(device_id)).into_bytes()
}

pub fn parse_probe(packet: &[u8]) -> Option<[u8; 16]> {
    let text = std::str::from_utf8(packet).ok()?.trim();
    let mut parts = text.split_whitespace();
    if parts.next()? != MAGIC || parts.next()? != "PROBE" {
        return None;
    }
    parse_device_id(parts.next()?)
}

/// 解析探测包里的扩展信息（端口/电脑名/机器标识）；旧格式缺失的字段给空值。
pub fn parse_probe_with(packet: &[u8]) -> Option<ProbePeer> {
    let text = std::str::from_utf8(packet).ok()?.trim();
    let mut parts = text.split_whitespace();
    if parts.next()? != MAGIC || parts.next()? != "PROBE" {
        return None;
    }
    let device_id = parse_device_id(parts.next()?)?;
    let tcp_port = parts.next().and_then(|p| p.parse::<u16>().ok()).filter(|p| *p != 0).unwrap_or(0);
    let name = match parts.next() {
        Some("-") | None => String::new(),
        Some(n) => n.to_string(),
    };
    let machine = match parts.next() {
        Some("-") | None => String::new(),
        Some(m) => m.to_string(),
    };
    Some(ProbePeer { device_id, addr: String::new(), name, machine, tcp_port })
}

/// 收到的局域网探测（带来源地址），供同步服务事件驱动地回连。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbePeer {
    pub device_id: [u8; 16],
    pub addr: String,
    pub name: String,
    pub machine: String,
    pub tcp_port: u16,
}

fn clean_token(text: &str) -> String {
    // 保留中文等 Unicode 名称，只去掉空白/控制字符（协议按空白分词）。
    let clean: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control())
        .take(40)
        .collect();
    if clean.is_empty() { "ITM".to_string() } else { clean }
}

/// 机器标识：同一台电脑的多个实例必须得到完全一致的 token，
/// 中文/超长机器名不能像 clean_token 那样被洗成 "ITM" 导致自发现过滤失效。
/// 纯 ASCII 短名保持原样（兼容旧版协议）；其余输出稳定的短哈希。
pub fn machine_token(raw: &str) -> String {
    let ascii_short = raw.len() <= 40
        && raw.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ascii_short && !raw.is_empty() {
        return raw.to_string();
    }
    // 必须跨进程/跨线程稳定：用 SHA-256 前 8 字节，不能依赖每次随机的 DefaultHasher。
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(raw.as_bytes());
    let mut out = String::from("h:");
    for b in &digest[..8] {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub fn response_packet(device_id: &[u8; 16], tcp_port: u16, name: &str) -> Vec<u8> {
    response_packet_with(device_id, tcp_port, name, "", true)
}

/// 扩展响应：带上机器标识与是否允许局域网自动配对（仍兼容只认前 4 段的旧版）。
/// machine 为空时用 `-` 占位，避免 split_whitespace 折叠空格导致 auto_pair 错位。
pub fn response_packet_with(
    device_id: &[u8; 16],
    tcp_port: u16,
    name: &str,
    machine: &str,
    auto_pair: bool,
) -> Vec<u8> {
    let name = clean_token(name);
    let machine = if machine.is_empty() { "-".to_string() } else { clean_token(machine) };
    format!(
        "{MAGIC} RESP {} {tcp_port} {name} {machine} {}",
        hex(device_id),
        if auto_pair { 1 } else { 0 }
    )
    .into_bytes()
}

pub fn parse_response(packet: &[u8]) -> Option<([u8; 16], u16, String)> {
    let (id, port, name, _, _) = parse_response_with(packet)?;
    Some((id, port, name))
}

/// 解析扩展响应：第 5/6 段缺省时兼容旧格式（machine 为空、auto_pair 默认 true）。
pub fn parse_response_with(packet: &[u8]) -> Option<([u8; 16], u16, String, String, bool)> {
    let text = std::str::from_utf8(packet).ok()?.trim();
    let mut parts = text.split_whitespace();
    if parts.next()? != MAGIC || parts.next()? != "RESP" {
        return None;
    }
    let device_id = parse_device_id(parts.next()?)?;
    let port: u16 = parts.next()?.parse().ok()?;
    if port == 0 {
        return None;
    }
    let name = parts.next().unwrap_or("ITM").to_string();
    let machine = match parts.next() {
        Some("-") | None => String::new(),
        Some(m) => m.to_string(),
    };
    let auto_pair = match parts.next() {
        Some("0") => false,
        Some("1") => true,
        Some(_) => return None,
        None => true,
    };
    Some((device_id, port, name, machine, auto_pair))
}

pub fn local_hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "ITM".to_string())
}

/// 绑定发现响应端口（0.0.0.0:port）。调用方用后台线程阻塞在 `respond_loop`。
pub fn bind_responder(port: u16) -> Result<UdpSocket, String> {
    UdpSocket::bind(("0.0.0.0", port)).map_err(|e| format!("绑定局域网发现端口 {port} 失败：{e}"))
}

/// 出错后的等待时长：50ms 起步逐次翻倍，最长 2s。
fn failure_backoff(failures: u32) -> Duration {
    Duration::from_millis((50u64 << failures.saturating_sub(1).min(6)).min(2000))
}

/// 处理一个发现请求：是别人的合法探测就回一句，返回是否已答复。
/// 畸形包、自己的探测都只丢弃，不报错。
fn answer_probe(
    socket: &UdpSocket,
    packet: &[u8],
    src: SocketAddr,
    self_id: [u8; 16],
    tcp_port: u16,
    name: &str,
    machine: &str,
    auto_pair: bool,
) -> bool {
    let Some(probe_id) = parse_probe(packet) else {
        return false;
    };
    if probe_id == self_id {
        return false;
    }
    socket
        .send_to(&response_packet_with(&self_id, tcp_port, name, machine, auto_pair), src)
        .is_ok()
}

/// 响应线程主循环：无请求时阻塞在 recv_from（空闲 CPU 为 0）。
///
/// 局域网里任何人都能往这个端口发包，所以线程必须扛得住任何输入：
/// - 单个畸形包只被丢弃；处理过程即使 panic 也不会让线程死掉；
/// - `recv_from` 持续出错时退避等待，连续失败后重建套接字，
///   不空转占满一个核。
pub fn respond_loop(mut socket: UdpSocket, self_id: [u8; 16], tcp_port: u16, name: String) {
    respond_loop_with(socket, self_id, tcp_port, name, String::new(), true);
}

pub fn respond_loop_with(
    mut socket: UdpSocket,
    self_id: [u8; 16],
    tcp_port: u16,
    name: String,
    machine: String,
    auto_pair: bool,
) {
    let port = socket.local_addr().map(|a| a.port()).ok();
    let mut buf = [0u8; 512];
    let mut failures: u32 = 0;
    loop {
        let step = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            socket.recv_from(&mut buf).map(|(n, src)| {
                answer_probe(&socket, &buf[..n], src, self_id, tcp_port, &name, &machine, auto_pair)
            })
        }));
        match step {
            Ok(Ok(_)) => failures = 0,
            Ok(Err(_)) => {
                failures += 1;
                std::thread::sleep(failure_backoff(failures));
                if failures >= REBUILD_AFTER_FAILURES {
                    failures = 0;
                    if let Some(port) = port {
                        if let Ok(fresh) = bind_responder(port) {
                            socket = fresh;
                        }
                    }
                }
            }
            Err(_) => {
                // 处理某个包时发生了 panic：退避后继续服务，发现功能不中断。
                failures += 1;
                std::thread::sleep(failure_backoff(failures));
            }
        }
    }
}

/// 处理一个发现请求（供测试与单次响应复用）。
pub fn respond_once(
    socket: &UdpSocket,
    self_id: [u8; 16],
    tcp_port: u16,
    name: &str,
) -> Result<Option<SocketAddr>, String> {
    respond_once_with(socket, self_id, tcp_port, name, "", true)
}

/// 单次处理一个发现请求（供常驻服务按配置动态决定 auto_pair 与退出）。
/// 返回 Ok(None) 表示本次没有需要答复的探测（超时、畸形包或自己的探测）。
pub fn respond_step_with(
    socket: &UdpSocket,
    self_id: [u8; 16],
    tcp_port: u16,
    name: &str,
    machine: &str,
    auto_pair: bool,
) -> Result<Option<SocketAddr>, String> {
    let mut buf = [0u8; 512];
    let (n, src) = match socket.recv_from(&mut buf) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock
            || e.kind() == std::io::ErrorKind::TimedOut =>
        {
            return Ok(None);
        }
        Err(e) => return Err(format!("接收发现请求失败：{e}")),
    };
    let Some(probe_id) = parse_probe(&buf[..n]) else {
        return Ok(None);
    };
    if probe_id == self_id {
        return Ok(None);
    }
    socket
        .send_to(&response_packet_with(&self_id, tcp_port, name, machine, auto_pair), src)
        .map_err(|e| format!("发送发现响应失败：{e}"))?;
    Ok(Some(src))
}

pub fn respond_once_with(
    socket: &UdpSocket,
    self_id: [u8; 16],
    tcp_port: u16,
    name: &str,
    machine: &str,
    auto_pair: bool,
) -> Result<Option<SocketAddr>, String> {
    let mut buf = [0u8; 512];
    let (n, src) = socket
        .recv_from(&mut buf)
        .map_err(|e| format!("接收发现请求失败：{e}"))?;
    let Some(probe_id) = parse_probe(&buf[..n]) else {
        return Ok(None);
    };
    if probe_id == self_id {
        return Ok(None);
    }
    socket
        .send_to(&response_packet_with(&self_id, tcp_port, name, machine, auto_pair), src)
        .map_err(|e| format!("发送发现响应失败：{e}"))?;
    Ok(Some(src))
}

/// 常驻服务用：答复探测的同时把探测方的可回连地址解析出来，
/// 用来做事件驱动的自动回连（对方主动找过来，我们也能立刻同步过去）。
pub fn respond_step_peer(
    socket: &UdpSocket,
    self_id: [u8; 16],
    tcp_port: u16,
    name: &str,
    machine: &str,
    auto_pair: bool,
) -> Result<Option<ProbePeer>, String> {
    let mut buf = [0u8; 512];
    let (n, src) = match socket.recv_from(&mut buf) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock
            || e.kind() == std::io::ErrorKind::TimedOut =>
        {
            return Ok(None);
        }
        Err(e) => return Err(format!("接收发现请求失败：{e}")),
    };
    let Some(mut peer) = parse_probe_with(&buf[..n]) else {
        return Ok(None);
    };
    if peer.device_id == self_id {
        return Ok(None);
    }
    socket
        .send_to(&response_packet_with(&self_id, tcp_port, name, machine, auto_pair), src)
        .map_err(|e| format!("发送发现响应失败：{e}"))?;
    let port = if peer.tcp_port != 0 { peer.tcp_port } else { DEFAULT_SYNC_PORT };
    peer.addr = format!("{}:{port}", src.ip());
    Ok(Some(peer))
}

/// 本机一块网卡的 IPv4 信息（含定向广播地址）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalNet {
    pub ip: String,
    pub mask: String,
    pub broadcast: String,
}

/// 本机各网卡 IPv4 与定向广播地址（含蒲公英/ZeroTier等虚拟网卡）。
/// 成功结果缓存 300 秒；空结果只缓存 10 秒，避免 ipconfig 偶发超时后 5 分钟都不发定向广播。
pub fn local_nets() -> Vec<LocalNet> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<(u64, Vec<LocalNet>)>> =
        std::sync::OnceLock::new();
    let slot = CACHE.get_or_init(|| std::sync::Mutex::new((0, Vec::new())));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(c) = slot.lock() {
        let ttl = if c.1.is_empty() { 10 } else { 300 };
        if c.0 != 0 && now.saturating_sub(c.0) < ttl {
            return c.1.clone();
        }
    }
    let fresh = local_nets_now();
    if let Ok(mut c) = slot.lock() {
        *c = (now, fresh.clone());
    }
    fresh
}

/// 本机所有网卡 IPv4（不含 127.0.0.1，供排除自己/展示本机 IP 用）。
pub fn local_ipv4s() -> Vec<std::net::Ipv4Addr> {
    local_nets().iter()
        .filter_map(|n| n.ip.parse::<std::net::Ipv4Addr>().ok())
        .collect()
}

pub fn local_broadcast_targets() -> Vec<SocketAddr> {
    local_broadcast_targets_on_port(DISCOVERY_PORT)
}

fn local_broadcast_targets_on_port(port: u16) -> Vec<SocketAddr> {
    local_nets().into_iter()
        .filter_map(|n| format!("{}:{port}", n.broadcast).parse().ok())
        .collect()
}

#[cfg(windows)]
fn local_nets_now() -> Vec<LocalNet> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    // ipconfig 在某些环境（无网络/权限受限）会挂起；必须限时并杀掉，
    // 否则状态查询与局域网发现都会卡死。拿不到就只走全局广播，不影响基本发现。
    let mut cmd = Command::new("ipconfig");
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let _ = cmd.stdout(Stdio::piped()).stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return Vec::new();
    };
    let deadline = Instant::now() + Duration::from_millis(1200);
    let output = loop {
        match child.try_wait() {
            Ok(Some(_)) => break child.wait_with_output().ok(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Vec::new();
            }
        }
    };
    let Some(output) = output else { return Vec::new() };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut out: Vec<LocalNet> = Vec::new();
    let mut pending: Option<String> = None;
    for line in text.lines() {
        if line.contains("IPv6") {
            continue;
        }
        if line.contains("IPv4") {
            pending = first_quad(line).filter(|ip| ip != "0.0.0.0" && !ip.starts_with("169.254."));
            continue;
        }
        if let Some(ip) = pending.take() {
            if let Some(q) = first_quad(line) {
                if is_netmask(q.as_str()) {
                    if let Some(b) = broadcast_of(ip.as_str(), q.as_str()) {
                        if !out.iter().any(|n| n.ip == ip) {
                            out.push(LocalNet { ip, mask: q, broadcast: b });
                        }
                    }
                    continue;
                }
            }
            // IPv4 行后面不是紧邻的子网掩码（例如某些本地化格式），保留 pending 继续找。
            pending = Some(ip);
        }
    }
    out
}

#[cfg(not(windows))]
fn local_nets_now() -> Vec<LocalNet> {
    Vec::new()
}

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
    let parts: Vec<u32> = s.split('.').map(|p| p.parse::<u32>().ok()).collect::<Option<Vec<_>>>()?;
    if parts.len() != 4 || parts.iter().any(|v| *v > 255) {
        return None;
    }
    Some((parts[0] << 24) | (parts[1] << 16) | (parts[2] << 8) | parts[3])
}

fn is_netmask(m: &str) -> bool {
    let Some(m) = ipv4_u32(m) else { return false };
    m != 0 && ((!m).wrapping_add(1) & !m) == 0
}

fn broadcast_of(ip: &str, mask: &str) -> Option<String> {
    let a = ipv4_u32(ip)?;
    let m = ipv4_u32(mask)?;
    if m == 0 {
        return None;
    }
    let b = a | !m;
    Some(format!("{}.{}.{}.{}", (b >> 24) & 255, (b >> 16) & 255, (b >> 8) & 255, b & 255))
}

fn probe_targets(extra: &[SocketAddr]) -> Vec<SocketAddr> {
    probe_targets_on_port(DISCOVERY_PORT, extra)
}

fn probe_targets_on_port(port: u16, extra: &[SocketAddr]) -> Vec<SocketAddr> {
    let mut targets = Vec::new();
    let broadcast: SocketAddr = format!("255.255.255.255:{port}").parse().unwrap();
    let local: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    targets.push(broadcast);
    targets.push(local);
    for addr in local_broadcast_targets_on_port(port) {
        if !targets.contains(&addr) {
            targets.push(addr);
        }
    }
    for addr in extra {
        if !targets.contains(addr) {
            targets.push(*addr);
        }
    }
    targets
}

/// 广播发现，最多等待 timeout。`extra` 用于测试或手动指定目标地址。
pub fn discover(
    self_id: [u8; 16],
    timeout: Duration,
    extra: &[SocketAddr],
) -> Result<Vec<DiscoveredPeer>, String> {
    discover_with_port(self_id, timeout, DISCOVERY_PORT, extra)
}

/// 可指定发现端口的广播发现（测试隔离用独立端口，绝不碰到在用版）。
pub fn discover_with_port(
    self_id: [u8; 16],
    timeout: Duration,
    port: u16,
    extra: &[SocketAddr],
) -> Result<Vec<DiscoveredPeer>, String> {
    discover_with_targets(self_id, timeout, &probe_targets_on_port(port, extra))
}

/// 带本机监听端口/名称的广播发现：对端收到后可直接回连，实现双向自动同步。
pub fn discover_with_port_full(
    self_id: [u8; 16],
    self_port: u16,
    self_name: &str,
    self_machine: &str,
    timeout: Duration,
    port: u16,
    extra: &[SocketAddr],
) -> Result<Vec<DiscoveredPeer>, String> {
    discover_with_targets_and_probe(
        self_id,
        timeout,
        &probe_targets_on_port(port, extra),
        &probe_packet_with(&self_id, self_port, self_name, self_machine),
    )
}

/// 只探测给定地址：测试用，避免本机/局域网其他正在运行的工作台响应广播干扰断言。
pub fn discover_with_targets(
    self_id: [u8; 16],
    timeout: Duration,
    targets: &[SocketAddr],
) -> Result<Vec<DiscoveredPeer>, String> {
    discover_with_targets_and_probe(self_id, timeout, targets, &probe_packet(&self_id))
}

fn discover_with_targets_and_probe(
    self_id: [u8; 16],
    timeout: Duration,
    targets: &[SocketAddr],
    probe: &[u8],
) -> Result<Vec<DiscoveredPeer>, String> {
    let mut socket = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("创建发现套接字失败：{e}"))?;
    let _ = socket.set_broadcast(true);
    let _ = socket.set_nonblocking(true);
    for target in targets {
        let _ = socket.send_to(probe, target);
    }
    let deadline = Instant::now() + timeout;
    let mut next_probe = Instant::now() + Duration::from_millis(250);
    let mut out: Vec<DiscoveredPeer> = Vec::new();
    let mut buf = [0u8; 512];
    let mut failures: u32 = 0;
    while Instant::now() < deadline {
        if Instant::now() >= next_probe {
            for target in targets {
                let _ = socket.send_to(probe, target);
            }
            next_probe = Instant::now() + Duration::from_millis(300);
        }
        match socket.recv_from(&mut buf) {
            Ok((n, src)) => {
                failures = 0;
                let Some((device_id, tcp_port, name, machine, auto_pair)) =
                    parse_response_with(&buf[..n])
                else {
                    continue;
                };
                if device_id == self_id {
                    continue;
                }
                let addr = format!("{}:{tcp_port}", src.ip());
                if !out.iter().any(|p| p.device_id == device_id) {
                    out.push(DiscoveredPeer {
                        device_id,
                        addr,
                        name,
                        tcp_port,
                        machine,
                        auto_pair,
                    });
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                // Windows 对不可达 UDP 端口可能返回 ConnectionReset（ICMP），
                // 套接字可能因此失效，连续出错时重建，避免整个发现窗口收不到任何 RESP。
                failures += 1;
                if failures >= REBUILD_AFTER_FAILURES {
                    failures = 0;
                    if let Ok(fresh) = UdpSocket::bind("0.0.0.0:0") {
                        let _ = fresh.set_broadcast(true);
                        let _ = fresh.set_nonblocking(true);
                        socket = fresh;
                        for target in targets {
                            let _ = socket.send_to(probe, target);
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_and_response_roundtrip() {
        let id = [0xabu8; 16];
        let probe = probe_packet(&id);
        assert_eq!(parse_probe(&probe), Some(id));
        assert!(parse_probe(b"junk").is_none());
        let resp = response_packet(&id, 7837, "PC-01");
        let (got_id, port, name) = parse_response(&resp).unwrap();
        assert_eq!(got_id, id);
        assert_eq!(port, 7837);
        assert_eq!(name, "PC-01");
        assert!(parse_response(&response_packet(&id, 0, "x")).is_none());
    }

    #[test]
    fn responder_and_discovery_find_each_other_on_loopback() {
        let responder_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        responder_sock
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let port = responder_sock.local_addr().unwrap().port();
        let peer_id = [7u8; 16];
        let handle = std::thread::spawn(move || {
            respond_once(&responder_sock, peer_id, 7837, "TEST-PC").unwrap();
        });
        // 给响应线程一点启动时间。
        std::thread::sleep(Duration::from_millis(50));
        let me = [3u8; 16];
        let target: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        // 只探测这个临时端口：局域网里有真实工作台在跑也不会被算进来。
        let found = discover_with_targets(me, Duration::from_millis(400), &[target]).unwrap();
        handle.join().unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].device_id, peer_id);
        assert_eq!(found[0].name, "TEST-PC");
        assert_eq!(found[0].tcp_port, 7837);
        assert!(found[0].addr.ends_with(":7837"));
    }

    #[test]
    fn own_probe_is_ignored() {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        let me = [5u8; 16];
        sock.send_to(&probe_packet(&me), sock.local_addr().unwrap()).unwrap();
        let res = respond_once(&sock, me, 7837, "SELF");
        // 自己发的探测被忽略，不向自己回复。
        assert_eq!(res.unwrap(), None);
    }

    /// 局域网里任何人都能往发现端口发包：畸形包只能被丢弃，不能让响应线程 panic。
    #[test]
    fn malformed_probe_is_dropped_without_panicking() {
        // 32 字节长但含多字节字符：旧实现按字符下标切片会切在字符中间而 panic。
        let payload = format!("{}ab", "消".repeat(10));
        assert_eq!(payload.len(), 32);
        assert_eq!(parse_probe(format!("{MAGIC} PROBE {payload}").as_bytes()), None);
        assert_eq!(parse_probe(format!("{MAGIC} PROBE {}", "+1").as_bytes()), None);
        assert_eq!(parse_probe(format!("{MAGIC} PROBE {}", "-1".repeat(16)).as_bytes()), None);
        // 回应包里的设备 ID 同理。
        let resp = format!("{MAGIC} RESP {payload} 7837 X");
        assert_eq!(parse_response(resp.as_bytes()), None);
        // 合法探测的结果不变。
        let id = [0xabu8; 16];
        assert_eq!(parse_probe(&probe_packet(&id)), Some(id));
    }

    #[test]
    fn failure_backoff_grows_and_is_capped() {
        assert_eq!(failure_backoff(0), Duration::from_millis(50));
        assert_eq!(failure_backoff(1), Duration::from_millis(50));
        assert_eq!(failure_backoff(3), Duration::from_millis(200));
        assert_eq!(failure_backoff(40), Duration::from_millis(2000));
        assert!(failure_backoff(u32::MAX) <= Duration::from_secs(2));
    }

    /// 真实回环：响应线程先收到畸形包，之后仍必须正常答复合法探测。
    #[test]
    fn responder_thread_survives_malformed_packets() {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let server: SocketAddr = sock.local_addr().unwrap();
        let self_id = [7u8; 16];
        std::thread::spawn(move || respond_loop(sock, self_id, 7837, "TEST-PC".to_string()));
        // 给响应线程一点启动时间。
        std::thread::sleep(Duration::from_millis(100));
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let bad = format!("{MAGIC} PROBE {}ab", "消".repeat(10));
        client.send_to(bad.as_bytes(), server).unwrap();
        let mut buf = [0u8; 512];
        assert!(
            client.recv_from(&mut buf).is_err(),
            "畸形探测不应得到回应"
        );
        for _ in 0..3 {
            client.send_to(bad.as_bytes(), server).unwrap();
            let _ = client.recv_from(&mut buf);
        }
        client.send_to(&probe_packet(&[3u8; 16]), server).unwrap();
        client.send_to(&probe_packet(&[3u8; 16]), server).unwrap();
        let mut got = None;
        for _ in 0..3 {
            match client.recv_from(&mut buf) {
                Ok((n, _)) => {
                    if let Some((device_id, tcp_port, name)) = parse_response(&buf[..n]) {
                        got = Some((device_id, tcp_port, name));
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let (device_id, tcp_port, name) = got.expect("畸形包之后响应线程仍要能答复");
        assert_eq!(device_id, self_id);
        assert_eq!(tcp_port, 7837);
        assert_eq!(name, "TEST-PC");
    }
}
