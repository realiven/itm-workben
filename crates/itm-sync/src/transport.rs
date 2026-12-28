//! TCP 传输：banner → Noise XX 握手 → 加密帧。
//!
//! 未完成握手前只交换 5 字节 banner（产品标识），不解析任何业务消息。

use crate::frame::{HEADER_LEN, SecureChannel};
use crate::noise::{HandshakeState, MAX_HANDSHAKE_MSG, PeerAuth, StaticIdentity};
use crate::protocol::{BANNER, Message, PROTOCOL_VERSION};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const SESSION_TIMEOUT: Duration = Duration::from_secs(90);
// 6 秒：覆盖局域网/Wi-Fi 一次 SYN 重传窗口（首次 SYN 丢失后系统在 3 秒重传），避免 3 秒整误杀端口瞬时繁忙的对端。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);

pub struct Connection {
    stream: TcpStream,
    channel: SecureChannel,
    pub peer: PeerAuth,
    pub pairing_code: String,
    /// 对端 TCP 地址（服务端记录配对设备时使用）。
    pub remote_addr: String,
}

impl Connection {
    pub fn connect(
        addr: &str,
        identity: &StaticIdentity,
        expected: Option<[u8; 16]>,
    ) -> Result<Self, String> {
        let mut stream = match addr.parse::<std::net::SocketAddr>() {
            Ok(sock) => TcpStream::connect_timeout(&sock, CONNECT_TIMEOUT)
                .map_err(|e| format!("连接 {addr} 失败：{e}"))?,
            Err(_) => TcpStream::connect(addr)
                .map_err(|e| format!("连接 {addr} 失败：{e}"))?,
        };
        let remote_addr = stream
            .peer_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|_| addr.to_string());
        configure(&stream);
        exchange_banner(&mut stream)?;
        let mut hs = HandshakeState::new(identity.clone(), true);
        let m1 = hs.write_message().map_err(|e| e.to_string())?;
        write_handshake(&mut stream, &m1)?;
        let m2 = read_handshake(&mut stream)?;
        hs.read_message(&m2)
            .map_err(|e| format!("Noise 握手失败：{e}"))?;
        let m3 = hs.write_message().map_err(|e| e.to_string())?;
        write_handshake(&mut stream, &m3)?;
        finish(stream, hs, expected, remote_addr)
    }

    pub fn accept(
        listener: &TcpListener,
        identity: &StaticIdentity,
        expected: Option<[u8; 16]>,
    ) -> Result<Self, String> {
        let (stream, _) = listener
            .accept()
            .map_err(|e| format!("接受连接失败：{e}"))?;
        Self::accept_stream(stream, identity, expected)
    }

    /// 在已接受的原始 TCP 流上完成 banner 与 Noise 握手（供服务端 accept 循环把握手放到独立线程执行）。
    /// 握手阶段读超时单独收紧为 12 秒：正常握手在局域网毫秒级完成；端口探测等「连上即断」或慢连接
    /// 最多 12 秒自动释放线程，不再让 30 秒慢死连接长期占用服务端握手线程。`finish` 会把会话超时恢复为 90 秒。
    pub fn accept_stream(
        mut stream: TcpStream,
        identity: &StaticIdentity,
        expected: Option<[u8; 16]>,
    ) -> Result<Self, String> {
        let remote_addr = stream
            .peer_addr()
            .map(|a| a.to_string())
            .unwrap_or_default();
        configure(&stream);
        let hs_timeout = Duration::from_secs(12);
        let _ = stream.set_read_timeout(Some(hs_timeout));
        let _ = stream.set_write_timeout(Some(hs_timeout));
        exchange_banner(&mut stream)?;
        let mut hs = HandshakeState::new(identity.clone(), false);
        let m1 = read_handshake(&mut stream)?;
        hs.read_message(&m1)
            .map_err(|e| format!("Noise 握手失败：{e}"))?;
        let m2 = hs.write_message().map_err(|e| e.to_string())?;
        write_handshake(&mut stream, &m2)?;
        let m3 = read_handshake(&mut stream)?;
        hs.read_message(&m3)
            .map_err(|e| format!("Noise 握手失败：{e}"))?;
        finish(stream, hs, expected, remote_addr)
    }

    pub fn send(&mut self, msg: &Message) -> Result<(), String> {
        let frame = self
            .channel
            .seal(msg.kind(), &msg.encode())
            .map_err(|e| e.to_string())?;
        self.stream
            .write_all(&frame)
            .map_err(|e| format!("发送失败：{e}"))
    }

    pub fn recv(&mut self) -> Result<Message, String> {
        let mut header = [0u8; HEADER_LEN];
        self.stream
            .read_exact(&mut header)
            .map_err(|e| {
                if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) {
                    format!("传输中断：会话接收超时（对端长时间未响应，{e}）")
                } else {
                    format!("连接中断：{e}")
                }
            })?;
        let total = SecureChannel::frame_len(&header).map_err(|e| e.to_string())?;
        let mut frame = vec![0u8; total];
        frame[..HEADER_LEN].copy_from_slice(&header);
        self.stream
            .read_exact(&mut frame[HEADER_LEN..])
            .map_err(|e| format!("连接中断：{e}"))?;
        let (kind, body) = self.channel.open(&frame).map_err(|e| e.to_string())?;
        Message::decode(kind, &body)
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) {
        let _ = self.stream.set_read_timeout(timeout);
    }
}

fn configure(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));
}

fn exchange_banner(stream: &mut TcpStream) -> Result<(), String> {
    stream
        .write_all(BANNER)
        .map_err(|e| format!("发送 banner 失败：{e}"))?;
    let mut banner = [0u8; 5];
    stream
        .read_exact(&mut banner)
        .map_err(|e| format!("读取 banner 失败：{e}"))?;
    if &banner != BANNER {
        return Err("对端不是联齐消防工作台的同步服务".into());
    }
    Ok(())
}

fn write_handshake(stream: &mut TcpStream, msg: &[u8]) -> Result<(), String> {
    if msg.len() > MAX_HANDSHAKE_MSG {
        return Err("握手消息过长".into());
    }
    stream
        .write_all(&(msg.len() as u16).to_le_bytes())
        .and_then(|_| stream.write_all(msg))
        .map_err(|e| format!("发送握手消息失败：{e}"))
}

fn read_handshake(stream: &mut TcpStream) -> Result<Vec<u8>, String> {
    let mut len = [0u8; 2];
    stream
        .read_exact(&mut len)
        .map_err(|e| format!("读取握手消息失败：{e}"))?;
    let n = u16::from_le_bytes(len) as usize;
    if n == 0 || n > MAX_HANDSHAKE_MSG {
        return Err("握手消息长度非法".into());
    }
    let mut buf = vec![0u8; n];
    stream
        .read_exact(&mut buf)
        .map_err(|e| format!("读取握手消息失败：{e}"))?;
    Ok(buf)
}

fn finish(
    stream: TcpStream,
    hs: HandshakeState,
    expected: Option<[u8; 16]>,
    remote_addr: String,
) -> Result<Connection, String> {
    if !hs.is_finished() {
        return Err("握手未完成".into());
    }
    let peer = hs.peer().ok_or("对端未提供身份")?;
    if let Some(expected) = expected {
        if peer.device_id != expected {
            return Err(format!(
                "对端身份与配对记录不一致：收到 {}",
                hex16(&peer.device_id)
            ));
        }
    }
    let pairing_code = hs.pairing_code();
    let keys = hs.into_transport_keys().map_err(|e| e.to_string())?;
    let _ = stream.set_read_timeout(Some(SESSION_TIMEOUT));
    Ok(Connection {
        stream,
        channel: SecureChannel::new(keys),
        peer,
        pairing_code,
        remote_addr,
    })
}

pub fn hex16(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 协议版本检查（连接后第一件事）。
pub fn check_version(version: u16) -> Result<(), String> {
    if version == PROTOCOL_VERSION {
        Ok(())
    } else {
        Err(format!(
            "同步协议版本不一致：对端 {version}，本机 {PROTOCOL_VERSION}，请把两端升级到同一版本"
        ))
    }
}