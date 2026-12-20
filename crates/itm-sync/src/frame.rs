//! 握手后的帧层：显式 nonce、AAD、滑动窗口防重放、按字节/时间自动 rekey。
//!
//! 帧格式（全部小端）：
//! ```text
//! [0..4]   total_len: u32   整帧长度（含头）
//! [4]      kind: u8         业务消息类型（作为 AAD）
//! [5]      flags: u8        bit0 = 本帧发送前已 rekey
//! [6..14]  nonce: u64       发送方单调递增
//! [14..]   ciphertext       明文 + 16 字节 Poly1305 tag
//! ```

use crate::noise::{CipherState, NoiseError, PeerAuth, TransportKeys};
use std::fmt;
use std::time::{Duration, Instant};

pub const HEADER_LEN: usize = 14;
pub const TAG_LEN: usize = 16;
pub const MAX_FRAME: usize = 1 << 21;
pub const MAX_PAYLOAD: usize = MAX_FRAME - HEADER_LEN - TAG_LEN;
pub const REKEY_BYTES: u64 = 1 << 30;
pub const REKEY_INTERVAL: Duration = Duration::from_secs(3600);
pub const FLAG_REKEY: u8 = 0x01;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    BadLength,
    Decrypt,
    Replay,
    NonceOverflow,
    Noise(NoiseError),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadLength => write!(f, "帧长度非法"),
            Self::Decrypt => write!(f, "帧解密失败"),
            Self::Replay => write!(f, "检测到重放帧"),
            Self::NonceOverflow => write!(f, "nonce 用尽"),
            Self::Noise(e) => write!(f, "加密层错误：{e}"),
        }
    }
}

impl std::error::Error for FrameError {}

impl From<NoiseError> for FrameError {
    fn from(e: NoiseError) -> Self {
        Self::Noise(e)
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ReplayWindow {
    highest: u64,
    bitmap: u64,
    any: bool,
}

impl ReplayWindow {
    fn acceptable(&self, n: u64) -> bool {
        if !self.any || n > self.highest {
            return true;
        }
        let off = self.highest - n;
        off < 64 && (self.bitmap >> off) & 1 == 0
    }

    fn mark(&mut self, n: u64) {
        if !self.any {
            self.highest = n;
            self.bitmap = 1;
            self.any = true;
            return;
        }
        if n > self.highest {
            let shift = n - self.highest;
            self.bitmap = if shift >= 64 { 1 } else { (self.bitmap << shift) | 1 };
            self.highest = n;
        } else {
            let off = self.highest - n;
            if off < 64 {
                self.bitmap |= 1 << off;
            }
        }
    }
}

pub struct SecureChannel {
    send: CipherState,
    recv: CipherState,
    send_nonce: u64,
    window: ReplayWindow,
    send_bytes: u64,
    last_rekey: Instant,
    pub peer: PeerAuth,
    pub handshake_hash: [u8; 32],
}

impl SecureChannel {
    pub fn new(keys: TransportKeys) -> Self {
        Self {
            send: keys.send,
            recv: keys.recv,
            send_nonce: 0,
            window: ReplayWindow::default(),
            send_bytes: 0,
            last_rekey: Instant::now(),
            peer: keys.peer,
            handshake_hash: keys.handshake_hash,
        }
    }

    /// 加密一帧。`kind` 是业务类型，作为 AAD 参与认证。
    pub fn seal(&mut self, kind: u8, payload: &[u8]) -> Result<Vec<u8>, FrameError> {
        if payload.len() > MAX_PAYLOAD {
            return Err(FrameError::BadLength);
        }
        if self.send_nonce == u64::MAX {
            return Err(FrameError::NonceOverflow);
        }
        let mut flags = 0u8;
        if self.send_bytes >= REKEY_BYTES || self.last_rekey.elapsed() >= REKEY_INTERVAL {
            self.send.rekey()?;
            self.send_bytes = 0;
            self.last_rekey = Instant::now();
            flags |= FLAG_REKEY;
        }
        let nonce = self.send_nonce;
        let mut header = [0u8; HEADER_LEN];
        header[4] = kind;
        header[5] = flags;
        header[6..14].copy_from_slice(&nonce.to_le_bytes());
        let total = HEADER_LEN + payload.len() + TAG_LEN;
        header[0..4].copy_from_slice(&(total as u32).to_le_bytes());
        let ct = self.send.encrypt_with_nonce(nonce, &header, payload)?;
        self.send_nonce += 1;
        self.send_bytes += payload.len() as u64 + TAG_LEN as u64;
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&header);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    /// 解密一帧，返回（业务类型，明文）。重放、篡改、乱序超窗口全部拒绝。
    pub fn open(&mut self, frame: &[u8]) -> Result<(u8, Vec<u8>), FrameError> {
        if frame.len() < HEADER_LEN + TAG_LEN || frame.len() > MAX_FRAME {
            return Err(FrameError::BadLength);
        }
        let total = u32::from_le_bytes(frame[0..4].try_into().unwrap()) as usize;
        if total != frame.len() {
            return Err(FrameError::BadLength);
        }
        let kind = frame[4];
        let flags = frame[5];
        let nonce = u64::from_le_bytes(frame[6..14].try_into().unwrap());
        if !self.window.acceptable(nonce) {
            return Err(FrameError::Replay);
        }
        if flags & FLAG_REKEY != 0 {
            // 先用候选密钥解密，验签通过后再提交换钥；
            // 否则一个带 REKEY 标志的伪造帧就能把接收密钥带偏，通道永久失步。
            let mut candidate = self.recv.clone();
            candidate.rekey()?;
            let pt = candidate
                .decrypt_with_nonce(nonce, &frame[0..HEADER_LEN], &frame[HEADER_LEN..])
                .map_err(|_| FrameError::Decrypt)?;
            self.recv = candidate;
            self.window.mark(nonce);
            return Ok((kind, pt));
        }
        let pt = self
            .recv
            .decrypt_with_nonce(nonce, &frame[0..HEADER_LEN], &frame[HEADER_LEN..])
            .map_err(|_| FrameError::Decrypt)?;
        self.window.mark(nonce);
        Ok((kind, pt))
    }

    /// 只读检查帧头是否完整（TCP 流解析用）。
    pub fn frame_len(header: &[u8]) -> Result<usize, FrameError> {
        if header.len() < 4 {
            return Err(FrameError::BadLength);
        }
        let total = u32::from_le_bytes(header[0..4].try_into().unwrap()) as usize;
        if !(HEADER_LEN + TAG_LEN..=MAX_FRAME).contains(&total) {
            return Err(FrameError::BadLength);
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::noise::{HandshakeState, StaticIdentity};

    fn channel_pair() -> (SecureChannel, SecureChannel) {
        let a = StaticIdentity::generate().unwrap();
        let b = StaticIdentity::generate().unwrap();
        let mut ai = HandshakeState::new(a, true);
        let mut br = HandshakeState::new(b, false);
        let m1 = ai.write_message().unwrap();
        br.read_message(&m1).unwrap();
        let m2 = br.write_message().unwrap();
        ai.read_message(&m2).unwrap();
        let m3 = ai.write_message().unwrap();
        br.read_message(&m3).unwrap();
        (
            SecureChannel::new(ai.into_transport_keys().unwrap()),
            SecureChannel::new(br.into_transport_keys().unwrap()),
        )
    }

    #[test]
    fn frames_roundtrip_in_order() {
        let (mut a, mut b) = channel_pair();
        for i in 0..100u32 {
            let msg = format!("消息 {i}");
            let frame = a.seal(7, msg.as_bytes()).unwrap();
            let (kind, pt) = b.open(&frame).unwrap();
            assert_eq!(kind, 7);
            assert_eq!(pt, msg.as_bytes());
        }
    }

    #[test]
    fn replay_is_rejected() {
        let (mut a, mut b) = channel_pair();
        let frame = a.seal(1, b"once").unwrap();
        assert!(b.open(&frame).is_ok());
        assert_eq!(b.open(&frame), Err(FrameError::Replay));
    }

    #[test]
    fn window_allows_reorder_within_64() {
        let (mut a, mut b) = channel_pair();
        let f0 = a.seal(1, b"0").unwrap();
        let f1 = a.seal(1, b"1").unwrap();
        let f2 = a.seal(1, b"2").unwrap();
        assert!(b.open(&f2).is_ok());
        assert!(b.open(&f0).is_ok());
        assert!(b.open(&f1).is_ok());
        assert_eq!(b.open(&f1), Err(FrameError::Replay));
    }

    #[test]
    fn old_frames_fall_out_of_window() {
        let (mut a, mut b) = channel_pair();
        let old = a.seal(1, b"old").unwrap();
        for _ in 0..70 {
            let f = a.seal(1, b"x").unwrap();
            assert!(b.open(&f).is_ok());
        }
        assert_eq!(b.open(&old), Err(FrameError::Replay));
    }

    #[test]
    fn tampering_and_kind_swap_fail() {
        let (mut a, mut b) = channel_pair();
        let mut frame = a.seal(1, b"payload").unwrap();
        let last = frame.len() - 1;
        frame[last] ^= 1;
        assert_eq!(b.open(&frame), Err(FrameError::Decrypt));

        let mut a2 = a;
        let (mut c, mut d) = channel_pair();
        let mut frame = c.seal(1, b"payload").unwrap();
        frame[4] = 2; // 改 kind：AAD 变化必须失败
        assert_eq!(d.open(&frame), Err(FrameError::Decrypt));
        // 正常帧仍可解
        let frame = a2.seal(1, b"ok").unwrap();
        assert!(d.open(&frame).is_err()); // 不同会话
    }

    #[test]
    fn rekey_marker_switches_both_sides() {
        let (mut a, mut b) = channel_pair();
        // 直接把发送方推到阈值之外，触发下一帧携带 rekey 标记。
        a.send_bytes = REKEY_BYTES;
        let frame = a.seal(3, b"after-rekey").unwrap();
        assert_eq!(frame[5] & FLAG_REKEY, FLAG_REKEY);
        let (_, pt) = b.open(&frame).unwrap();
        assert_eq!(pt, b"after-rekey");
        // 之后的帧用新密钥继续工作
        let frame = a.seal(3, b"next").unwrap();
        assert_eq!(frame[5] & FLAG_REKEY, 0);
        assert_eq!(b.open(&frame).unwrap().1, b"next");
    }

    #[test]
    fn forged_rekey_frame_does_not_desync() {
        let (mut a, mut b) = channel_pair();
        // 正常帧上人为置 REKEY 标志：AAD 变化，必然解密失败。
        let mut forged = a.seal(1, b"forged").unwrap();
        forged[5] |= FLAG_REKEY;
        assert_eq!(b.open(&forged), Err(FrameError::Decrypt));
        // 接收方密钥不应被带偏：下一帧仍能用原密钥解开。
        let frame = a.seal(1, b"after").unwrap();
        assert_eq!(b.open(&frame).unwrap().1, b"after");
    }
}