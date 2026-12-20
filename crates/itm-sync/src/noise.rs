//! Noise XX 握手（`Noise_XX_25519_ChaChaPoly_SHA256`）。
//!
//! 与设计文档的差异：文档写的是 `Noise_XX_25519_ChaChaPoly_BLAKE2s`，
//! 本项目离线构建环境没有 BLAKE2s 实现，改用 Noise 规范中的 SHA-256 组合；
//! 安全强度相同，且 SHA-256 已在全项目使用（见 ADR-0006）。
//!
//! 除 Noise 本体外，握手负载里额外携带 Ed25519 身份公钥及它对 X25519 静态公钥的签名，
//! 把「传输身份」和「设备身份」绑在一起；任一方都无法替换对方的静态密钥。

use crate::x25519;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use sha2::{Digest, Sha256};
use std::fmt;

const PROTOCOL: &[u8] = b"Noise_XX_25519_ChaChaPoly_SHA256";
const HASH_LEN: usize = 32;
const TAG_LEN: usize = 16;
const BIND_PREFIX: &[u8] = b"itm-bind-v1";
/// 握手消息上限，防止对端在握手前发超大包。
pub const MAX_HANDSHAKE_MSG: usize = 512;
/// 握手格式版本（Noise XX 握手的 payload 版本），值为 1。
/// 与 `crate::protocol::PROTOCOL_VERSION`（业务消息版本，现为 7）是两回事：
/// 两者同名只是历史遗留，各自独立演进；不要因为「值不同」去改任何一个。
pub const PROTOCOL_VERSION: u16 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoiseError {
    BadLength,
    Decrypt,
    BadState(&'static str),
    BadPayload(&'static str),
    KeyRejected,
    NonceExhausted,
}

impl fmt::Display for NoiseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadLength => write!(f, "握手消息长度非法"),
            Self::Decrypt => write!(f, "握手消息解密失败"),
            Self::BadState(s) => write!(f, "握手状态错误：{s}"),
            Self::BadPayload(s) => write!(f, "握手负载非法：{s}"),
            Self::KeyRejected => write!(f, "密钥被拒绝"),
            Self::NonceExhausted => write!(f, "nonce 用尽"),
        }
    }
}

impl std::error::Error for NoiseError {}

fn sha256(parts: &[&[u8]]) -> [u8; HASH_LEN] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

fn hkdf(ck: &[u8; HASH_LEN], ikm: &[u8], n: usize) -> Vec<[u8; HASH_LEN]> {
    let salt = ring::hkdf::Salt::new(ring::hkdf::HKDF_SHA256, ck);
    let prk = salt.extract(ikm);
    let okm = prk
        .expand(&[], KeyLen(HASH_LEN * n))
        .expect("HKDF 输出长度固定且合法");
    let mut out = vec![0u8; HASH_LEN * n];
    okm.fill(&mut out).expect("HKDF 填充长度一致");
    out.chunks_exact(HASH_LEN)
        .map(|c| c.try_into().unwrap())
        .collect()
}

struct KeyLen(usize);

impl ring::hkdf::KeyType for KeyLen {
    fn len(&self) -> usize {
        self.0
    }
}

fn nonce_bytes(n: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&n.to_le_bytes());
    nonce
}

/// Noise CipherState：key 为空时按规范透传明文（握手前半程用）。
#[derive(Clone)]
pub struct CipherState {
    key: Option<[u8; 32]>,
}

impl CipherState {
    fn empty() -> Self {
        Self { key: None }
    }

    fn new(key: [u8; 32]) -> Self {
        Self { key: Some(key) }
    }

    fn has_key(&self) -> bool {
        self.key.is_some()
    }

    /// 用显式 nonce 加密；返回密文（含 16 字节 tag）。
    pub fn encrypt_with_nonce(
        &self,
        n: u64,
        ad: &[u8],
        plaintext: &[u8],
    ) -> Result<Vec<u8>, NoiseError> {
        let Some(key) = self.key else {
            return Ok(plaintext.to_vec());
        };
        let unbound = UnboundKey::new(&CHACHA20_POLY1305, &key).map_err(|_| NoiseError::KeyRejected)?;
        let key = LessSafeKey::new(unbound);
        let mut out = plaintext.to_vec();
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce_bytes(n)),
            Aad::from(ad),
            &mut out,
        )
        .map_err(|_| NoiseError::Decrypt)?;
        Ok(out)
    }

    pub fn decrypt_with_nonce(
        &self,
        n: u64,
        ad: &[u8],
        ciphertext: &[u8],
    ) -> Result<Vec<u8>, NoiseError> {
        let Some(key) = self.key else {
            return Ok(ciphertext.to_vec());
        };
        if ciphertext.len() < TAG_LEN {
            return Err(NoiseError::BadLength);
        }
        let unbound = UnboundKey::new(&CHACHA20_POLY1305, &key).map_err(|_| NoiseError::KeyRejected)?;
        let key = LessSafeKey::new(unbound);
        let mut buf = ciphertext.to_vec();
        let plain = key
            .open_in_place(
                Nonce::assume_unique_for_key(nonce_bytes(n)),
                Aad::from(ad),
                &mut buf,
            )
            .map_err(|_| NoiseError::Decrypt)?;
        Ok(plain.to_vec())
    }

    /// Noise REKEY：k' = ENCRYPT(k, 2^64-1, empty, zeros(32))[:32]。
    pub fn rekey(&mut self) -> Result<(), NoiseError> {
        if let Some(key) = self.key {
            let unbound =
                UnboundKey::new(&CHACHA20_POLY1305, &key).map_err(|_| NoiseError::KeyRejected)?;
            let k = LessSafeKey::new(unbound);
            let mut out = vec![0u8; 32];
            k.seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce_bytes(u64::MAX)),
                Aad::empty(),
                &mut out,
            )
            .map_err(|_| NoiseError::Decrypt)?;
            self.key = Some(out[..32].try_into().unwrap());
        }
        Ok(())
    }
}

struct SymmetricState {
    ck: [u8; HASH_LEN],
    h: [u8; HASH_LEN],
    cipher: CipherState,
}

impl SymmetricState {
    fn new() -> Self {
        let mut h = [0u8; HASH_LEN];
        if PROTOCOL.len() <= HASH_LEN {
            h[..PROTOCOL.len()].copy_from_slice(PROTOCOL);
        } else {
            h = sha256(&[PROTOCOL]);
        }
        Self {
            ck: h,
            h,
            cipher: CipherState::empty(),
        }
    }

    fn mix_hash(&mut self, data: &[u8]) {
        self.h = sha256(&[&self.h, data]);
    }

    fn mix_key(&mut self, ikm: &[u8]) {
        let out = hkdf(&self.ck, ikm, 2);
        self.ck = out[0];
        self.cipher = CipherState::new(out[1]);
    }

    fn encrypt_and_hash(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, NoiseError> {
        let ct = self.cipher.encrypt_with_nonce(0, &self.h, plaintext)?;
        self.mix_hash(&ct);
        Ok(ct)
    }

    fn decrypt_and_hash(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>, NoiseError> {
        let pt = self.cipher.decrypt_with_nonce(0, &self.h, ciphertext)?;
        self.mix_hash(ciphertext);
        Ok(pt)
    }

    fn split(&self) -> Result<([u8; 32], [u8; 32]), NoiseError> {
        let out = hkdf(&self.ck, &[], 2);
        Ok((out[0], out[1]))
    }
}

/// 设备的两把身份密钥。
#[derive(Clone)]
pub struct StaticIdentity {
    pub x25519_secret: [u8; 32],
    pub x25519_public: [u8; 32],
    pub ed25519_seed: [u8; 32],
    pub ed25519_public: [u8; 32],
}

/// 设备 ID = SHA-256(Ed25519 公钥) 前 16 字节；用于验证他机声明的公钥自洽。
pub fn device_id_from_public(public: &[u8; 32]) -> [u8; 16] {
    let h = sha256(&[public]);
    h[..16].try_into().unwrap()
}

impl StaticIdentity {
    pub fn generate() -> Result<Self, NoiseError> {
        let rng = SystemRandom::new();
        let mut xs = [0u8; 32];
        let mut seed = [0u8; 32];
        rng.fill(&mut xs).map_err(|_| NoiseError::KeyRejected)?;
        rng.fill(&mut seed).map_err(|_| NoiseError::KeyRejected)?;
        Self::from_secrets(xs, seed)
    }

    pub fn from_secrets(x25519_secret: [u8; 32], ed25519_seed: [u8; 32]) -> Result<Self, NoiseError> {
        let kp = Ed25519KeyPair::from_seed_unchecked(&ed25519_seed)
            .map_err(|_| NoiseError::KeyRejected)?;
        let ed_pub: [u8; 32] = kp
            .public_key()
            .as_ref()
            .try_into()
            .map_err(|_| NoiseError::BadLength)?;
        Ok(Self {
            x25519_public: x25519::x25519_base(&x25519_secret),
            x25519_secret,
            ed25519_seed,
            ed25519_public: ed_pub,
        })
    }

    pub fn device_id(&self) -> [u8; 16] {
        device_id_from_public(&self.ed25519_public)
    }

    fn sign_binding(&self) -> Result<[u8; 64], NoiseError> {
        let kp = Ed25519KeyPair::from_seed_unchecked(&self.ed25519_seed)
            .map_err(|_| NoiseError::KeyRejected)?;
        let mut msg = Vec::with_capacity(BIND_PREFIX.len() + 64);
        msg.extend_from_slice(BIND_PREFIX);
        msg.extend_from_slice(&self.x25519_public);
        msg.extend_from_slice(&self.ed25519_public);
        Ok(kp.sign(&msg).as_ref().try_into().map_err(|_| NoiseError::BadLength)?)
    }

    fn payload(&self) -> Result<Vec<u8>, NoiseError> {
        let mut out = Vec::with_capacity(2 + 32 + 64);
        out.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
        out.extend_from_slice(&self.ed25519_public);
        out.extend_from_slice(&self.sign_binding()?);
        Ok(out)
    }

    /// 校验对端负载中的身份公钥与绑定签名。
    pub fn verify_peer_payload(
        payload: &[u8],
        peer_x25519: &[u8; 32],
    ) -> Result<PeerAuth, NoiseError> {
        if payload.len() != 2 + 32 + 64 {
            return Err(NoiseError::BadPayload("长度"));
        }
        let version = u16::from_le_bytes([payload[0], payload[1]]);
        if version != PROTOCOL_VERSION {
            return Err(NoiseError::BadPayload("协议版本"));
        }
        let ed_pub: [u8; 32] = payload[2..34].try_into().unwrap();
        let sig: [u8; 64] = payload[34..98].try_into().unwrap();
        let mut msg = Vec::with_capacity(BIND_PREFIX.len() + 64);
        msg.extend_from_slice(BIND_PREFIX);
        msg.extend_from_slice(peer_x25519);
        msg.extend_from_slice(&ed_pub);
        UnparsedPublicKey::new(&ED25519, &ed_pub)
            .verify(&msg, &sig)
            .map_err(|_| NoiseError::BadPayload("绑定签名"))?;
        let device_id = sha256(&[&ed_pub])[..16].try_into().unwrap();
        Ok(PeerAuth {
            ed25519_public: ed_pub,
            x25519_public: *peer_x25519,
            device_id,
            version,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerAuth {
    pub ed25519_public: [u8; 32],
    pub x25519_public: [u8; 32],
    pub device_id: [u8; 16],
    pub version: u16,
}

/// 握手后的两个方向密钥。
pub struct TransportKeys {
    pub send: CipherState,
    pub recv: CipherState,
    pub handshake_hash: [u8; 32],
    pub peer: PeerAuth,
}

pub struct HandshakeState {
    identity: StaticIdentity,
    initiator: bool,
    symmetric: SymmetricState,
    e_secret: Option<[u8; 32]>,
    e_public: Option<[u8; 32]>,
    re: Option<[u8; 32]>,
    rs: Option<[u8; 32]>,
    peer: Option<PeerAuth>,
    step: u8,
}

impl HandshakeState {
    pub fn new(identity: StaticIdentity, initiator: bool) -> Self {
        Self {
            identity,
            initiator,
            symmetric: SymmetricState::new(),
            e_secret: None,
            e_public: None,
            re: None,
            rs: None,
            peer: None,
            step: 0,
        }
    }

    fn gen_ephemeral(&mut self) -> Result<[u8; 32], NoiseError> {
        let rng = SystemRandom::new();
        let mut secret = [0u8; 32];
        rng.fill(&mut secret).map_err(|_| NoiseError::KeyRejected)?;
        let public = x25519::x25519_base(&secret);
        self.e_secret = Some(secret);
        self.e_public = Some(public);
        self.symmetric.mix_hash(&public);
        Ok(public)
    }

    /// 写出下一条握手消息。
    pub fn write_message(&mut self) -> Result<Vec<u8>, NoiseError> {
        if self.initiator {
            match self.step {
                0 => {
                    let e = self.gen_ephemeral()?;
                    self.step = 1;
                    Ok(e.to_vec())
                }
                2 => {
                    let static_pub = self.identity.x25519_public;
                    let mut out = Vec::new();
                    out.extend_from_slice(&self.symmetric.encrypt_and_hash(&static_pub)?);
                    let se = {
                        let s = self.identity.x25519_secret;
                        let re = self.re.ok_or(NoiseError::BadState("缺 re"))?;
                        x25519::x25519(&s, &re)
                    };
                    self.symmetric.mix_key(&se);
                    let payload = self.identity.payload()?;
                    let mut framed = Vec::with_capacity(2 + payload.len());
                    framed.extend_from_slice(&(payload.len() as u16).to_le_bytes());
                    framed.extend_from_slice(&payload);
                    out.extend_from_slice(&self.symmetric.encrypt_and_hash(&framed)?);
                    self.step = 3;
                    Ok(out)
                }
                _ => Err(NoiseError::BadState("发起方写消息顺序")),
            }
        } else {
            match self.step {
                1 => {
                    let e = self.gen_ephemeral()?;
                    let mut out = Vec::new();
                    out.extend_from_slice(&e);
                    let ee = {
                        let s = self.e_secret.ok_or(NoiseError::BadState("缺 e"))?;
                        let re = self.re.ok_or(NoiseError::BadState("缺 re"))?;
                        x25519::x25519(&s, &re)
                    };
                    self.symmetric.mix_key(&ee);
                    let static_pub = self.identity.x25519_public;
                    out.extend_from_slice(&self.symmetric.encrypt_and_hash(&static_pub)?);
                    let es = {
                        // es = 发起方临时 e_I × 响应方静态 s_R；响应方用自己的静态私钥算。
                        let s = self.identity.x25519_secret;
                        let re = self.re.ok_or(NoiseError::BadState("缺 re"))?;
                        x25519::x25519(&s, &re)
                    };
                    self.symmetric.mix_key(&es);
                    let payload = self.identity.payload()?;
                    let mut framed = Vec::with_capacity(2 + payload.len());
                    framed.extend_from_slice(&(payload.len() as u16).to_le_bytes());
                    framed.extend_from_slice(&payload);
                    out.extend_from_slice(&self.symmetric.encrypt_and_hash(&framed)?);
                    self.step = 2;
                    Ok(out)
                }
                _ => Err(NoiseError::BadState("响应方写消息顺序")),
            }
        }
    }

    /// 读取对端握手消息。
    pub fn read_message(&mut self, msg: &[u8]) -> Result<(), NoiseError> {
        if msg.is_empty() || msg.len() > MAX_HANDSHAKE_MSG {
            return Err(NoiseError::BadLength);
        }
        if self.initiator {
            match self.step {
                1 => {
                    if msg.len() < 32 + 48 + 2 + TAG_LEN {
                        return Err(NoiseError::BadLength);
                    }
                    let re: [u8; 32] = msg[0..32].try_into().unwrap();
                    self.re = Some(re);
                    self.symmetric.mix_hash(&re);
                    let ee = {
                        let s = self.e_secret.ok_or(NoiseError::BadState("缺 e"))?;
                        x25519::x25519(&s, &re)
                    };
                    self.symmetric.mix_key(&ee);
                    let rs = self.symmetric.decrypt_and_hash(&msg[32..80])?;
                    let rs: [u8; 32] = rs.try_into().map_err(|_| NoiseError::BadLength)?;
                    self.rs = Some(rs);
                    let es = {
                        let e = self.e_secret.ok_or(NoiseError::BadState("缺 e"))?;
                        let rs = self.rs.ok_or(NoiseError::BadState("缺 rs"))?;
                        x25519::x25519(&e, &rs)
                    };
                    self.symmetric.mix_key(&es);
                    let payload = self.symmetric.decrypt_and_hash(&msg[80..])?;
                    self.accept_payload(&payload, &rs)?;
                    self.step = 2;
                    Ok(())
                }
                3 => {
                    // 握手已完成，不再接受握手消息。
                    Err(NoiseError::BadState("握手已完成"))
                }
                _ => Err(NoiseError::BadState("发起方读消息顺序")),
            }
        } else {
            match self.step {
                0 => {
                    if msg.len() != 32 {
                        return Err(NoiseError::BadLength);
                    }
                    let re: [u8; 32] = msg.try_into().unwrap();
                    self.re = Some(re);
                    self.symmetric.mix_hash(&re);
                    self.step = 1;
                    Ok(())
                }
                2 => {
                    if msg.len() < 48 + 2 + TAG_LEN {
                        return Err(NoiseError::BadLength);
                    }
                    let rs = self.symmetric.decrypt_and_hash(&msg[0..48])?;
                    let rs: [u8; 32] = rs.try_into().map_err(|_| NoiseError::BadLength)?;
                    self.rs = Some(rs);
                    let se = {
                        let s = self.e_secret.ok_or(NoiseError::BadState("缺 e"))?;
                        x25519::x25519(&s, &rs)
                    };
                    self.symmetric.mix_key(&se);
                    let payload = self.symmetric.decrypt_and_hash(&msg[48..])?;
                    self.accept_payload(&payload, &rs)?;
                    self.step = 3;
                    Ok(())
                }
                1 => Err(NoiseError::BadState("响应方读消息顺序")),
                _ => Err(NoiseError::BadState("握手已完成")),
            }
        }
    }

    fn accept_payload(&mut self, framed: &[u8], peer_x25519: &[u8; 32]) -> Result<(), NoiseError> {
        if framed.len() < 2 {
            return Err(NoiseError::BadPayload("缺长度"));
        }
        let len = u16::from_le_bytes([framed[0], framed[1]]) as usize;
        if framed.len() != 2 + len {
            return Err(NoiseError::BadPayload("长度不一致"));
        }
        self.peer = Some(StaticIdentity::verify_peer_payload(&framed[2..], peer_x25519)?);
        Ok(())
    }

    pub fn is_finished(&self) -> bool {
        self.step == 3
    }

    pub fn handshake_hash(&self) -> [u8; 32] {
        self.symmetric.h
    }

    /// 配对 SAS：6 位数字，双端显示同一值。它只用于人眼比对，绝不参与密钥派生。
    pub fn pairing_code(&self) -> String {
        let code = sha256(&[&self.symmetric.h, b"itm-pair-sas-v1"]);
        let v = u32::from_le_bytes(code[0..4].try_into().unwrap()) % 1_000_000;
        format!("{v:06}")
    }

    pub fn remote_static(&self) -> Option<[u8; 32]> {
        self.rs
    }

    pub fn peer(&self) -> Option<PeerAuth> {
        self.peer
    }

    pub fn into_transport_keys(self) -> Result<TransportKeys, NoiseError> {
        if !self.is_finished() {
            return Err(NoiseError::BadState("握手未完成"));
        }
        let peer = self.peer.ok_or(NoiseError::BadState("缺对端身份"))?;
        let (k1, k2) = self.symmetric.split()?;
        let hash = self.symmetric.h;
        let (send, recv) = if self.initiator {
            (CipherState::new(k1), CipherState::new(k2))
        } else {
            (CipherState::new(k2), CipherState::new(k1))
        };
        Ok(TransportKeys {
            send,
            recv,
            handshake_hash: hash,
            peer,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (StaticIdentity, StaticIdentity) {
        (StaticIdentity::generate().unwrap(), StaticIdentity::generate().unwrap())
    }

    fn handshake(
        a: StaticIdentity,
        b: StaticIdentity,
    ) -> Result<(HandshakeState, HandshakeState), NoiseError> {
        let mut ai = HandshakeState::new(a, true);
        let mut br = HandshakeState::new(b, false);
        let m1 = ai.write_message()?;
        br.read_message(&m1)?;
        let m2 = br.write_message()?;
        ai.read_message(&m2)?;
        let m3 = ai.write_message()?;
        br.read_message(&m3)?;
        Ok((ai, br))
    }

    #[test]
    fn xx_handshake_succeeds_and_binds_identity() {
        let (a, b) = pair();
        let a_id = a.device_id();
        let b_id = b.device_id();
        let (ai, br) = handshake(a, b).unwrap();
        assert!(ai.is_finished() && br.is_finished());
        assert_eq!(ai.peer().unwrap().device_id, b_id);
        assert_eq!(br.peer().unwrap().device_id, a_id);
        assert_eq!(ai.pairing_code(), br.pairing_code());
        assert_eq!(ai.handshake_hash(), br.handshake_hash());
    }

    #[test]
    fn transport_keys_are_mirrored() {
        let (a, b) = pair();
        let (ai, br) = handshake(a, b).unwrap();
        let ta = ai.into_transport_keys().unwrap();
        let tb = br.into_transport_keys().unwrap();
        let ct = ta.send.encrypt_with_nonce(0, b"ad", b"hello").unwrap();
        assert_eq!(tb.recv.decrypt_with_nonce(0, b"ad", &ct).unwrap(), b"hello");
        let ct = tb.send.encrypt_with_nonce(0, b"ad", b"back").unwrap();
        assert_eq!(ta.recv.decrypt_with_nonce(0, b"ad", &ct).unwrap(), b"back");
    }

    #[test]
    fn tampered_message_is_rejected() {
        let (a, b) = pair();
        let mut ai = HandshakeState::new(a, true);
        let mut br = HandshakeState::new(b, false);
        let m1 = ai.write_message().unwrap();
        br.read_message(&m1).unwrap();
        let mut m2 = br.write_message().unwrap();
        m2[40] ^= 1;
        assert!(ai.read_message(&m2).is_err());
    }

    #[test]
    fn rekey_changes_key_and_roundtrips() {
        let mut cs = CipherState::new([7u8; 32]);
        let before = cs.encrypt_with_nonce(3, b"", b"x").unwrap();
        cs.rekey().unwrap();
        let after = cs.encrypt_with_nonce(3, b"", b"x").unwrap();
        assert_ne!(before, after);
        assert_eq!(cs.decrypt_with_nonce(3, b"", &after).unwrap(), b"x");
        assert!(cs.decrypt_with_nonce(3, b"", &before).is_err());
    }
}