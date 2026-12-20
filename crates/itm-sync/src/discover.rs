//! UDP 局域网发现（仅做发现，不自动信任/配对）。
//!
//! 协议是单行文本：`ITMDISC1 PROBE <device_id_hex>` 与
//! `ITMDISC1 RESP <device_id_hex> <tcp_port> <name>`。只暴露设备 ID、同步端口和
//! 主机名；真正连接仍走 Noise XX 握手与双端 6 位校验码确认。

use crate::blob::{hex, hex_byte};
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

pub const DISCOVERY_PORT: u16 = 7838;
const MAGIC: &str = "ITMDISC1";
/// `recv_from` 连续出错到这个次数就重建套接字（原套接字可能已经坏了）。
const REBUILD_AFTER_FAILURES: u32 = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredPeer {
    pub device_id: [u8; 16],
    pub addr: String,
    pub name: String,
    pub tcp_port: u16,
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

pub fn response_packet(device_id: &[u8; 16], tcp_port: u16, name: &str) -> Vec<u8> {
    let clean: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(40)
        .collect();
    let name = if clean.is_empty() { "ITM".to_string() } else { clean };
    format!("{MAGIC} RESP {} {tcp_port} {name}", hex(device_id)).into_bytes()
}

pub fn parse_response(packet: &[u8]) -> Option<([u8; 16], u16, String)> {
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
    Some((device_id, port, name))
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
) -> bool {
    let Some(probe_id) = parse_probe(packet) else {
        return false;
    };
    if probe_id == self_id {
        return false;
    }
    socket
        .send_to(&response_packet(&self_id, tcp_port, name), src)
        .is_ok()
}

/// 响应线程主循环：无请求时阻塞在 recv_from（空闲 CPU 为 0）。
///
/// 局域网里任何人都能往这个端口发包，所以线程必须扛得住任何输入：
/// - 单个畸形包只被丢弃；处理过程即使 panic 也不会让线程死掉；
/// - `recv_from` 持续出错时退避等待，连续失败后重建套接字，
///   不空转占满一个核。
pub fn respond_loop(mut socket: UdpSocket, self_id: [u8; 16], tcp_port: u16, name: String) {
    let port = socket.local_addr().map(|a| a.port()).ok();
    let mut buf = [0u8; 512];
    let mut failures: u32 = 0;
    loop {
        let step = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            socket
                .recv_from(&mut buf)
                .map(|(n, src)| answer_probe(&socket, &buf[..n], src, self_id, tcp_port, &name))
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
        .send_to(&response_packet(&self_id, tcp_port, name), src)
        .map_err(|e| format!("发送发现响应失败：{e}"))?;
    Ok(Some(src))
}

fn probe_targets(extra: &[SocketAddr]) -> Vec<SocketAddr> {
    let mut targets = Vec::new();
    let broadcast: SocketAddr = format!("255.255.255.255:{DISCOVERY_PORT}").parse().unwrap();
    let local: SocketAddr = format!("127.0.0.1:{DISCOVERY_PORT}").parse().unwrap();
    targets.push(broadcast);
    targets.push(local);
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
    discover_with_targets(self_id, timeout, &probe_targets(extra))
}

/// 只探测给定地址：测试用，避免本机/局域网其他正在运行的工作台响应广播干扰断言。
pub fn discover_with_targets(
    self_id: [u8; 16],
    timeout: Duration,
    targets: &[SocketAddr],
) -> Result<Vec<DiscoveredPeer>, String> {
    let socket = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("创建发现套接字失败：{e}"))?;
    let _ = socket.set_broadcast(true);
    let _ = socket.set_nonblocking(true);
    let probe = probe_packet(&self_id);
    for target in targets {
        let _ = socket.send_to(&probe, target);
    }
    let deadline = Instant::now() + timeout;
    let mut next_probe = Instant::now() + Duration::from_millis(250);
    let mut out: Vec<DiscoveredPeer> = Vec::new();
    let mut buf = [0u8; 512];
    while Instant::now() < deadline {
        if Instant::now() >= next_probe {
            for target in targets {
                let _ = socket.send_to(&probe, target);
            }
            next_probe = Instant::now() + Duration::from_millis(300);
        }
        match socket.recv_from(&mut buf) {
            Ok((n, src)) => {
                let Some((device_id, tcp_port, name)) = parse_response(&buf[..n]) else {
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
                    });
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                // Windows 对不可达 UDP 端口可能返回 ConnectionReset（ICMP），不能中断发现。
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
