//! 稳定身份：128 位 ID，UUID 外形。
//!
//! 两条生成路径：
//! - [`Id128::derive`]：由「命名空间 + 名字部件」确定派生。用于把旧数据里用名字当键的对象
//!   一次性映射成稳定身份（迁移幂等，重复导入得到同一 ID）。
//! - [`Id128::v7`]：运行时新建实体，时间有序 + 随机尾，冲突概率可忽略。

use std::fmt;
use std::str::FromStr;

use sha2::{Digest, Sha256};

pub const ID_LEN: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Id128([u8; ID_LEN]);

impl Id128 {
    pub const ZERO: Self = Self([0; ID_LEN]);

    pub const fn from_bytes(bytes: [u8; ID_LEN]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; ID_LEN] {
        &self.0
    }

    pub fn to_hex(self) -> String {
        let b = self.0;
        format!(
            "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            b[0],
            b[1],
            b[2],
            b[3],
            b[4],
            b[5],
            b[6],
            b[7],
            b[8],
            b[9],
            b[10],
            b[11],
            b[12],
            b[13],
            b[14],
            b[15]
        )
    }

    pub fn short(self) -> String {
        self.to_hex()[..8].to_string()
    }

    pub fn from_hex(input: &str) -> Result<Self, IdError> {
        let mut out = [0u8; ID_LEN];
        let mut n = 0usize;
        let mut hi: Option<u8> = None;
        for ch in input.chars() {
            if ch == '-' || ch.is_whitespace() {
                continue;
            }
            let v = ch
                .to_digit(16)
                .ok_or_else(|| IdError(format!("非法十六进制字符: {ch}")))?
                as u8;
            match hi.take() {
                None => hi = Some(v),
                Some(h) => {
                    if n >= ID_LEN {
                        return Err(IdError("ID 过长（需要 32 个十六进制字符）".into()));
                    }
                    out[n] = (h << 4) | v;
                    n += 1;
                }
            }
        }
        if hi.is_some() || n != ID_LEN {
            return Err(IdError("ID 长度不正确（需要 32 个十六进制字符）".into()));
        }
        Ok(Self(out))
    }

    /// 名字派生：同一命名空间与同样的部件永远得到同一个 ID。
    ///
    /// 这是「把旧名字映射成身份」的迁移工具，不承担保密职责。
    pub fn derive(namespace: &str, parts: &[&str]) -> Self {
        let mut h = Sha256::new();
        h.update(namespace.as_bytes());
        h.update([0u8]);
        for part in parts {
            h.update(part.as_bytes());
            h.update([0x1f]);
        }
        let digest = h.finalize();
        let mut b = [0u8; ID_LEN];
        b.copy_from_slice(&digest[..ID_LEN]);
        b[6] = (b[6] & 0x0f) | 0x50;
        b[8] = (b[8] & 0x3f) | 0x80;
        Self(b)
    }

    /// 时间有序 ID（UUIDv7 形状）：48 位毫秒 + 10 字节随机。
    pub fn v7(ms: u64, rand: [u8; 10]) -> Self {
        let mut b = [0u8; ID_LEN];
        let m = ms & ((1u64 << 48) - 1);
        b[0] = (m >> 40) as u8;
        b[1] = (m >> 32) as u8;
        b[2] = (m >> 24) as u8;
        b[3] = (m >> 16) as u8;
        b[4] = (m >> 8) as u8;
        b[5] = m as u8;
        b[6] = (rand[0] & 0x0f) | 0x70;
        b[7] = rand[1];
        b[8] = (rand[2] & 0x3f) | 0x80;
        b[9..].copy_from_slice(&rand[3..]);
        Self(b)
    }
}

impl fmt::Display for Id128 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Id128 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Id({})", self.to_hex())
    }
}

impl FromStr for Id128 {
    type Err = IdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_hex(s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdError(pub String);

impl fmt::Display for IdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for IdError {}

pub type DeviceId = Id128;
pub type EntityId = Id128;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_is_deterministic_and_namespaced() {
        let a = Id128::derive("project", &["亳州学院南湖校区"]);
        let b = Id128::derive("project", &["亳州学院南湖校区"]);
        let c = Id128::derive("building", &["亳州学院南湖校区"]);
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn hex_roundtrip() {
        let id = Id128::derive("building", &["亳州学院南湖校区", "1#公寓"]);
        let parsed = Id128::from_hex(&id.to_hex()).unwrap();
        assert_eq!(id, parsed);
        let parsed2 = Id128::from_hex(&id.to_hex().replace('-', "")).unwrap();
        assert_eq!(id, parsed2);
    }

    #[test]
    fn v7_has_version_bits_and_prefix_order() {
        let early = Id128::v7(1_700_000_000_000, [0x11; 10]);
        let late = Id128::v7(1_700_000_001_000, [0x11; 10]);
        assert_eq!(early.to_hex().as_bytes()[14], b'7');
        assert!(early < late);
    }
}
