//! 操作日志：每条修改是一个不可变、可排序、可验证的操作。
//!
//! - `seq`：本设备单调递增，`prev` 指向上一条操作哈希，形成防篡改链。
//! - `deps`：创建时该设备看到的「各设备最大 seq」，用于判断因果先后与并发。
//! - `sig`：设备 Ed25519 签名（由上层签名/验签，内核只负责规范字节与链哈希）。

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;

use sha2::{Digest, Sha256};

use crate::clock::Hlc;
use crate::ids::{DeviceId, EntityId};
use crate::value::Value;

pub type Hash32 = [u8; 32];
pub const ZERO_HASH: Hash32 = [0u8; 32];

pub fn sha256(bytes: &[u8]) -> Hash32 {
    let mut h = Sha256::new();
    h.update(bytes);
    let d = h.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&d);
    out
}

/// 因果依赖：创建某条操作时，本设备已经看到的各设备最大序号。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Deps(BTreeMap<DeviceId, u64>);

impl Deps {
    pub fn new() -> Self {
        Self(BTreeMap::new())
    }

    pub fn observe(&mut self, device: DeviceId, seq: u64) {
        let slot = self.0.entry(device).or_insert(0);
        if seq > *slot {
            *slot = seq;
        }
    }

    pub fn merge(&mut self, other: &Deps) {
        for (d, s) in &other.0 {
            self.observe(*d, *s);
        }
    }

    /// 是否已经看到 `device` 的第 `seq` 条操作。
    pub fn knows(&self, device: &DeviceId, seq: u64) -> bool {
        self.0.get(device).is_some_and(|seen| *seen >= seq)
    }

    pub fn get(&self, device: &DeviceId) -> u64 {
        self.0.get(device).copied().unwrap_or(0)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&DeviceId, &u64)> {
        self.0.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 规范编码：设备 ID 升序，用于签名与链哈希，保证任何机器得到同一串字节。
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.0.len() * 24 + 4);
        out.extend_from_slice(&(self.0.len() as u32).to_le_bytes());
        for (device, seq) in &self.0 {
            out.extend_from_slice(device.as_bytes());
            out.extend_from_slice(&seq.to_le_bytes());
        }
        out
    }

    /// 规范编码的逆操作；拒绝截断、多余字节、零序号、重复或乱序设备。
    pub fn decode(bytes: &[u8]) -> Result<Self, OpDecodeError> {
        let mut cur = Cursor::new(bytes);
        let n = cur.u32()? as usize;
        let need = n
            .checked_mul(24)
            .ok_or_else(|| OpDecodeError("依赖向量条目数溢出".into()))?;
        if cur.remaining() < need {
            return Err(OpDecodeError("数据截断".into()));
        }
        let mut deps = Deps::new();
        let mut prev_device: Option<DeviceId> = None;
        for _ in 0..n {
            let device = cur.id()?;
            let seq = cur.u64()?;
            if seq == 0 {
                return Err(OpDecodeError("依赖序号不能为 0".into()));
            }
            if let Some(prev) = prev_device {
                match device.cmp(&prev) {
                    Ordering::Equal => {
                        return Err(OpDecodeError(format!("依赖设备重复：{device}")));
                    }
                    Ordering::Less => {
                        return Err(OpDecodeError(format!("依赖设备未按升序排列：{device}")));
                    }
                    Ordering::Greater => {}
                }
            }
            prev_device = Some(device);
            deps.0.insert(device, seq);
        }
        if !cur.is_empty() {
            return Err(OpDecodeError("依赖向量有多余字节".into()));
        }
        Ok(deps)
    }
}

/// 操作记录解码错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpDecodeError(pub String);

impl fmt::Display for OpDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "操作解码失败：{}", self.0)
    }
}

impl std::error::Error for OpDecodeError {}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn is_empty(&self) -> bool {
        self.pos == self.buf.len()
    }

    fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], OpDecodeError> {
        if self.buf.len() - self.pos < n {
            return Err(OpDecodeError("数据截断".into()));
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, OpDecodeError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, OpDecodeError> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> Result<u32, OpDecodeError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64, OpDecodeError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn id(&mut self) -> Result<crate::ids::Id128, OpDecodeError> {
        Ok(crate::ids::Id128::from_bytes(
            self.take(16)?.try_into().unwrap(),
        ))
    }

    fn len_bytes(&mut self) -> Result<&'a [u8], OpDecodeError> {
        let n = self.u32()? as usize;
        self.take(n)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub device: DeviceId,
    pub seq: u64,
    pub hlc: Hlc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EntityKind {
    Project,
    Building,
    System,
    Inspection,
    InspectionSystem,
    Finding,
    Tenant,
    TenantVisit,
    TenantIssue,
    Person,
    LedgerManual,
    /// 台账人工覆盖（备注/维修人员/销号日期），与派生台账行分离同步。
    LedgerOverride,
    /// 照片删除墓碑：按内容哈希记录，随操作日志同步，阻止照片从对端/内容库“复活”。
    PhotoTombstone,
    /// 词库/常用语整表（短语库与备注常用语库各一条），随操作日志同步。
    /// 词库是一份有序列表，按 kind 分成一条实体整体替换，避免用短语当主键。
    Library,
}

impl EntityKind {
    pub const ALL: [EntityKind; 14] = [
        Self::Project,
        Self::Building,
        Self::System,
        Self::Inspection,
        Self::InspectionSystem,
        Self::Finding,
        Self::Tenant,
        Self::TenantVisit,
        Self::TenantIssue,
        Self::Person,
        Self::LedgerManual,
        Self::LedgerOverride,
        Self::PhotoTombstone,
        Self::Library,
    ];

    pub fn tag(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Building => "building",
            Self::System => "system",
            Self::Inspection => "inspection",
            Self::InspectionSystem => "inspection_system",
            Self::Finding => "finding",
            Self::Tenant => "tenant",
            Self::TenantVisit => "tenant_visit",
            Self::TenantIssue => "tenant_issue",
            Self::Person => "person",
            Self::LedgerManual => "ledger_manual",
            Self::LedgerOverride => "ledger_override",
            Self::PhotoTombstone => "photo_tombstone",
            Self::Library => "library",
        }
    }

    pub fn from_tag(tag: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.tag() == tag)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Op {
    pub device: DeviceId,
    pub seq: u64,
    pub hlc: Hlc,
    pub deps: Deps,
    pub kind: EntityKind,
    pub entity: EntityId,
    pub fields: BTreeMap<String, Value>,
    pub prev: Hash32,
    pub sig: Option<[u8; 64]>,
}

impl Op {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        device: DeviceId,
        seq: u64,
        hlc: Hlc,
        deps: Deps,
        kind: EntityKind,
        entity: EntityId,
        fields: BTreeMap<String, Value>,
        prev: Hash32,
    ) -> Self {
        Self {
            device,
            seq,
            hlc,
            deps,
            kind,
            entity,
            fields,
            prev,
            sig: None,
        }
    }

    pub fn stamp(&self) -> Stamp {
        Stamp {
            device: self.device,
            seq: self.seq,
            hlc: self.hlc,
        }
    }

    pub fn is_signed(&self) -> bool {
        self.sig.is_some_and(|s| s.iter().any(|b| *b != 0))
    }

    /// 签名/链哈希覆盖的规范字节（不含签名本身）。
    pub fn signing_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(128);
        out.extend_from_slice(self.kind.tag().as_bytes());
        out.push(0);
        out.extend_from_slice(self.device.as_bytes());
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.hlc.ms.to_le_bytes());
        out.extend_from_slice(&self.hlc.counter.to_le_bytes());
        let deps = self.deps.encode();
        out.extend_from_slice(&(deps.len() as u32).to_le_bytes());
        out.extend_from_slice(&deps);
        out.extend_from_slice(self.entity.as_bytes());
        out.extend_from_slice(&(self.fields.len() as u32).to_le_bytes());
        for (name, value) in &self.fields {
            put_bytes(&mut out, name.as_bytes());
            out.push(value.type_tag());
            match value {
                Value::Null => {}
                Value::Bool(b) => out.push(u8::from(*b)),
                Value::Int(i) => out.extend_from_slice(&i.to_le_bytes()),
                Value::Text(s) => put_bytes(&mut out, s.as_bytes()),
            }
        }
        out.extend_from_slice(&self.prev);
        out
    }

    pub fn hash(&self) -> Hash32 {
        sha256(&self.signing_bytes())
    }

    /// 完整记录编码：`[u32 规范字节长度][规范字节][u8 有签名][64 字节签名]`。
    /// 落库与网络传输都复用它；签名不在规范字节里，所以可先解码再验签。
    pub fn encode_record(&self) -> Vec<u8> {
        let sb = self.signing_bytes();
        let mut out = Vec::with_capacity(5 + sb.len() + 64);
        out.extend_from_slice(&(sb.len() as u32).to_le_bytes());
        out.extend_from_slice(&sb);
        match &self.sig {
            Some(sig) => {
                out.push(1);
                out.extend_from_slice(sig);
            }
            None => out.push(0),
        }
        out
    }

    /// 解码完整记录。调用方仍需自行校验链哈希与签名。
    pub fn decode_record(bytes: &[u8]) -> Result<Self, OpDecodeError> {
        let mut cur = Cursor::new(bytes);
        let sb_len = cur.u32()? as usize;
        let sb = cur.take(sb_len)?;
        let mut op = Self::decode_signing_bytes(sb)?;
        match cur.u8()? {
            0 => {}
            1 => {
                op.sig = Some(cur.take(64)?.try_into().unwrap());
            }
            _ => return Err(OpDecodeError("签名标记非法".into())),
        }
        if !cur.is_empty() {
            return Err(OpDecodeError("记录有多余字节".into()));
        }
        Ok(op)
    }

    fn decode_signing_bytes(bytes: &[u8]) -> Result<Self, OpDecodeError> {
        // 实体种类以 ASCII 标签 + 0 字节开头。
        let end = bytes
            .iter()
            .position(|b| *b == 0)
            .ok_or_else(|| OpDecodeError("缺少实体种类".into()))?;
        let tag = std::str::from_utf8(&bytes[..end])
            .map_err(|_| OpDecodeError("实体种类不是 UTF-8".into()))?;
        let kind =
            EntityKind::from_tag(tag).ok_or_else(|| OpDecodeError(format!("未知实体种类 {tag}")))?;
        let mut cur = Cursor::new(bytes);
        cur.take(end + 1)?;
        let device = cur.id()?;
        let seq = cur.u64()?;
        let ms = cur.u64()?;
        let counter = cur.u16()?;
        let deps = Deps::decode(cur.len_bytes()?)?;
        let entity = cur.id()?;
        let n = cur.u32()? as usize;
        let min_bytes = n
            .checked_mul(5)
            .ok_or_else(|| OpDecodeError("字段数量溢出".into()))?;
        if cur.remaining() < min_bytes {
            return Err(OpDecodeError("数据截断".into()));
        }
        let mut fields = BTreeMap::new();
        let mut prev_name: Option<String> = None;
        for _ in 0..n {
            let name = String::from_utf8(cur.len_bytes()?.to_vec())
                .map_err(|_| OpDecodeError("字段名不是 UTF-8".into()))?;
            if let Some(prev) = &prev_name {
                match name.cmp(prev) {
                    Ordering::Equal => {
                        return Err(OpDecodeError(format!("字段名重复：{name}")));
                    }
                    Ordering::Less => {
                        return Err(OpDecodeError(format!("字段名未按升序排列：{name}")));
                    }
                    Ordering::Greater => {}
                }
            }
            prev_name = Some(name.clone());
            let value = match cur.u8()? {
                0 => Value::Null,
                1 => match cur.u8()? {
                    0 => Value::Bool(false),
                    1 => Value::Bool(true),
                    b => return Err(OpDecodeError(format!("布尔值非法：{b}"))),
                },
                2 => Value::Int(i64::from_le_bytes(cur.take(8)?.try_into().unwrap())),
                3 => Value::text(
                    String::from_utf8(cur.len_bytes()?.to_vec())
                        .map_err(|_| OpDecodeError("文本不是 UTF-8".into()))?,
                ),
                t => return Err(OpDecodeError(format!("未知字段类型 {t}"))),
            };
            fields.insert(name, value);
        }
        let prev: Hash32 = cur.take(32)?.try_into().unwrap();
        if !cur.is_empty() {
            return Err(OpDecodeError("规范字节有多余内容".into()));
        }
        Ok(Self::new(
            device,
            seq,
            Hlc::new(ms, counter),
            deps,
            kind,
            entity,
            fields,
            prev,
        ))
    }
}

pub fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// 按设备收集操作；允许到达乱序，验证时要求连续。
#[derive(Clone, Debug, Default)]
pub struct OpLog {
    devices: BTreeMap<DeviceId, BTreeMap<u64, Op>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpLogError {
    ZeroSeq {
        device: DeviceId,
    },
    SeqConflict {
        device: DeviceId,
        seq: u64,
    },
    Gap {
        device: DeviceId,
        expected: u64,
        found: u64,
    },
    ChainBroken {
        device: DeviceId,
        seq: u64,
    },
    WrongOwner {
        device: DeviceId,
        seq: u64,
    },
}

impl fmt::Display for OpLogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroSeq { device } => write!(f, "操作序号必须从 1 开始：{device}"),
            Self::SeqConflict { device, seq } => {
                write!(f, "同一设备同一序号出现不同内容：{device} #{seq}")
            }
            Self::Gap {
                device,
                expected,
                found,
            } => write!(f, "操作链不连续：{device} 期望 #{expected}，实际 #{found}"),
            Self::ChainBroken { device, seq } => write!(f, "操作链哈希不匹配：{device} #{seq}"),
            Self::WrongOwner { device, seq } => write!(f, "操作归属不一致：{device} #{seq}"),
        }
    }
}

impl std::error::Error for OpLogError {}

impl OpLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// 插入一条操作。重复插入同一条返回 `Ok(false)`；同序号不同内容报错。
    pub fn insert(&mut self, op: Op) -> Result<bool, OpLogError> {
        if op.seq == 0 {
            return Err(OpLogError::ZeroSeq { device: op.device });
        }
        let device = op.device;
        let seq = op.seq;
        let slot = self.devices.entry(device).or_default();
        if let Some(existing) = slot.get(&seq) {
            if existing.signing_bytes() == op.signing_bytes() {
                return Ok(false);
            }
            return Err(OpLogError::SeqConflict { device, seq });
        }
        slot.insert(seq, op);
        Ok(true)
    }

    pub fn len(&self) -> usize {
        self.devices.values().map(BTreeMap::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 从 1 开始连续到手的位置。
    pub fn head(&self, device: &DeviceId) -> u64 {
        let Some(ops) = self.devices.get(device) else {
            return 0;
        };
        let mut head = 0u64;
        while let Some(next) = head.checked_add(1) {
            if !ops.contains_key(&next) {
                break;
            }
            head = next;
        }
        head
    }

    pub fn ops_of(&self, device: &DeviceId) -> impl Iterator<Item = &Op> {
        self.devices
            .get(device)
            .into_iter()
            .flat_map(|m| m.values())
    }

    pub fn devices(&self) -> impl Iterator<Item = &DeviceId> {
        self.devices.keys()
    }

    /// 校验每台设备的链：连续、归属、prev 哈希。
    pub fn verify(&self) -> Result<(), OpLogError> {
        for (device, ops) in &self.devices {
            let mut prev = ZERO_HASH;
            let mut expected = 1u64;
            for (seq, op) in ops {
                if *seq != expected {
                    return Err(OpLogError::Gap {
                        device: *device,
                        expected,
                        found: *seq,
                    });
                }
                if op.device != *device || op.seq != *seq {
                    return Err(OpLogError::WrongOwner {
                        device: *device,
                        seq: *seq,
                    });
                }
                if op.prev != prev {
                    return Err(OpLogError::ChainBroken {
                        device: *device,
                        seq: *seq,
                    });
                }
                prev = op.hash();
                match expected.checked_add(1) {
                    Some(next) => expected = next,
                    None => break,
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::Id128;

    fn dev(name: &str) -> DeviceId {
        Id128::derive("device", &[name])
    }

    fn sample() -> Op {
        let mut fields = BTreeMap::new();
        fields.insert("name".to_string(), Value::text("亳州学院"));
        Op::new(
            dev("A"),
            1,
            Hlc::new(1, 0),
            Deps::new(),
            EntityKind::Project,
            Id128::derive("project", &["x"]),
            fields,
            ZERO_HASH,
        )
    }

    #[test]
    fn chain_verifies_and_detects_tamper() {
        let mut log = OpLog::new();
        let a = dev("A");
        let mut first = sample();
        first.device = a;
        first.seq = 1;
        log.insert(first.clone()).unwrap();
        let mut second = first.clone();
        second.seq = 2;
        second.prev = first.hash();
        log.insert(second).unwrap();
        log.verify().unwrap();

        let mut bad = first.clone();
        bad.seq = 2;
        bad.prev = [9u8; 32];
        let mut log2 = OpLog::new();
        log2.insert(bad).unwrap();
        assert!(matches!(log2.verify(), Err(OpLogError::Gap { .. })));

        // 序号连续但 prev 哈希对不上：必须报 ChainBroken，而不是只看序号。
        let mut log3 = OpLog::new();
        log3.insert(first.clone()).unwrap();
        let mut broken = first;
        broken.seq = 2;
        broken.prev = [9u8; 32];
        log3.insert(broken).unwrap();
        assert!(
            matches!(log3.verify(), Err(OpLogError::ChainBroken { seq: 2, .. })),
            "prev 不匹配应报 ChainBroken"
        );
    }

    #[test]
    fn duplicate_insert_is_idempotent_but_conflict_is_error() {
        let mut log = OpLog::new();
        let op = sample();
        assert!(log.insert(op.clone()).unwrap());
        assert!(!log.insert(op.clone()).unwrap());
        let mut other = op;
        other.fields.insert("name".into(), Value::text("别的内容"));
        assert!(matches!(
            log.insert(other),
            Err(OpLogError::SeqConflict { .. })
        ));
    }

    #[test]
    fn signing_bytes_are_order_independent_for_fields() {
        let mut a = sample();
        let mut b = sample();
        a.fields.insert("z".into(), Value::text("1"));
        b.fields.insert("z".into(), Value::text("1"));
        assert_eq!(a.signing_bytes(), b.signing_bytes());

        let mut c = BTreeMap::new();
        c.insert("name".into(), Value::text("亳州学院"));
        c.insert("z".into(), Value::text("1"));
        let mut d = BTreeMap::new();
        d.insert("z".into(), Value::text("1"));
        d.insert("name".into(), Value::text("亳州学院"));
        let op1 = Op::new(
            a.device,
            a.seq,
            a.hlc,
            a.deps.clone(),
            a.kind,
            a.entity,
            c,
            a.prev,
        );
        let op2 = Op::new(
            a.device,
            a.seq,
            a.hlc,
            a.deps.clone(),
            a.kind,
            a.entity,
            d,
            a.prev,
        );
        assert_eq!(op1.hash(), op2.hash());
    }

    #[test]
    fn record_roundtrip_preserves_everything() {
        let device = DeviceId::from_bytes([3; 16]);
        let mut deps = Deps::new();
        deps.observe(device, 7);
        deps.observe(DeviceId::from_bytes([9; 16]), 2);
        let mut fields = BTreeMap::new();
        fields.insert("text".into(), Value::text("中文与 emoji 🧯"));
        fields.insert("int".into(), Value::Int(-42));
        fields.insert("bool".into(), Value::Bool(true));
        fields.insert("null".into(), Value::Null);
        let mut op = Op::new(
            device,
            8,
            Hlc::new(1_700_000_000_123, 4),
            deps,
            EntityKind::LedgerOverride,
            EntityId::from_bytes([5; 16]),
            fields,
            [7u8; 32],
        );
        op.sig = Some([1u8; 64]);
        let bytes = op.encode_record();
        let back = Op::decode_record(&bytes).unwrap();
        assert_eq!(back, op);
        assert_eq!(back.hash(), op.hash());
        assert!(back.is_signed());
    }

    #[test]
    fn photo_tombstone_kind_roundtrips() {
        assert_eq!(EntityKind::from_tag("photo_tombstone"), Some(EntityKind::PhotoTombstone));
        assert_eq!(EntityKind::PhotoTombstone.tag(), "photo_tombstone");
        let device = DeviceId::from_bytes([4; 16]);
        let mut fields = BTreeMap::new();
        fields.insert("hash".into(), Value::text("a".repeat(64)));
        fields.insert("deleted".into(), Value::Bool(true));
        let op = Op::new(
            device,
            1,
            Hlc::new(10, 0),
            Deps::new(),
            EntityKind::PhotoTombstone,
            EntityId::from_bytes([6; 16]),
            fields,
            ZERO_HASH,
        );
        let back = Op::decode_record(&op.encode_record()).unwrap();
        assert_eq!(back.kind, EntityKind::PhotoTombstone);
        assert_eq!(back.fields, op.fields);
    }

    #[test]
    fn record_rejects_bad_input() {
        let op = Op::new(
            DeviceId::from_bytes([1; 16]),
            1,
            Hlc::new(1, 0),
            Deps::new(),
            EntityKind::Inspection,
            EntityId::from_bytes([2; 16]),
            BTreeMap::new(),
            ZERO_HASH,
        );
        let bytes = op.encode_record();
        assert!(Op::decode_record(&bytes[..bytes.len() - 1]).is_err());
        let mut extra = bytes.clone();
        extra.push(0);
        assert!(Op::decode_record(&extra).is_err());
        let mut bad_tag = bytes.clone();
        bad_tag[5] = b'X';
        assert!(Op::decode_record(&bad_tag).is_err());
    }

    #[test]
    fn deps_decode_is_strict() {
        let mut deps = Deps::new();
        deps.observe(DeviceId::from_bytes([4; 16]), 3);
        let enc = deps.encode();
        assert_eq!(Deps::decode(&enc).unwrap(), deps);
        assert!(Deps::decode(&enc[..enc.len() - 1]).is_err());
        let mut extra = enc;
        extra.push(0);
        assert!(Deps::decode(&extra).is_err());
    }

    #[test]
    fn deps_decode_rejects_non_canonical_input() {
        let a = DeviceId::from_bytes([1; 16]);
        let b = DeviceId::from_bytes([2; 16]);

        // 乱序设备
        let mut unordered = Vec::new();
        unordered.extend_from_slice(&2u32.to_le_bytes());
        unordered.extend_from_slice(b.as_bytes());
        unordered.extend_from_slice(&1u64.to_le_bytes());
        unordered.extend_from_slice(a.as_bytes());
        unordered.extend_from_slice(&1u64.to_le_bytes());
        assert!(Deps::decode(&unordered).is_err(), "乱序依赖设备必须被拒绝");

        // 重复设备
        let mut dup = Vec::new();
        dup.extend_from_slice(&2u32.to_le_bytes());
        dup.extend_from_slice(a.as_bytes());
        dup.extend_from_slice(&1u64.to_le_bytes());
        dup.extend_from_slice(a.as_bytes());
        dup.extend_from_slice(&2u64.to_le_bytes());
        assert!(Deps::decode(&dup).is_err(), "重复依赖设备必须被拒绝");

        // 序号为 0
        let mut zero = Vec::new();
        zero.extend_from_slice(&1u32.to_le_bytes());
        zero.extend_from_slice(a.as_bytes());
        zero.extend_from_slice(&0u64.to_le_bytes());
        assert!(Deps::decode(&zero).is_err(), "依赖序号 0 必须被拒绝");
    }

    #[test]
    fn decode_record_rejects_non_canonical_fields_and_bools() {
        // 构造含 Bool 字段的合法 Op，然后把布尔负载从 1 改为 2
        let mut fields = BTreeMap::new();
        fields.insert("deleted".into(), Value::Bool(true));
        let op = Op::new(
            DeviceId::from_bytes([1; 16]),
            1,
            Hlc::new(1, 0),
            Deps::new(),
            EntityKind::Building,
            EntityId::from_bytes([2; 16]),
            fields,
            ZERO_HASH,
        );
        let record = op.encode_record();
        let sb_len = u32::from_le_bytes(record[..4].try_into().unwrap()) as usize;
        // 末尾是 prev(32) + sig_flag(1)，往前找 bool 负载在 prev 之前 1 字节
        let bool_pos = 4 + sb_len - 32 - 1;
        assert_eq!(record[bool_pos], 1);
        let mut bad_bool = record.clone();
        bad_bool[bool_pos] = 2;
        assert!(
            Op::decode_record(&bad_bool).is_err(),
            "非 0/1 的布尔负载必须被拒绝"
        );

        // 构造重复字段名：a=Int(1), a=Int(2)
        let mut dup_sb = Vec::new();
        dup_sb.extend_from_slice(b"building\0");
        dup_sb.extend_from_slice(&[1u8; 16]); // device
        dup_sb.extend_from_slice(&1u64.to_le_bytes()); // seq
        dup_sb.extend_from_slice(&1u64.to_le_bytes()); // hlc.ms
        dup_sb.extend_from_slice(&0u16.to_le_bytes()); // hlc.counter
        let deps_enc = Deps::new().encode();
        dup_sb.extend_from_slice(&(deps_enc.len() as u32).to_le_bytes());
        dup_sb.extend_from_slice(&deps_enc);
        dup_sb.extend_from_slice(&[2u8; 16]); // entity
        dup_sb.extend_from_slice(&2u32.to_le_bytes()); // 2 fields
        put_bytes(&mut dup_sb, b"dup");
        dup_sb.push(2);
        dup_sb.extend_from_slice(&1i64.to_le_bytes());
        put_bytes(&mut dup_sb, b"dup");
        dup_sb.push(2);
        dup_sb.extend_from_slice(&2i64.to_le_bytes());
        dup_sb.extend_from_slice(&ZERO_HASH);
        let mut dup_rec = Vec::new();
        dup_rec.extend_from_slice(&(dup_sb.len() as u32).to_le_bytes());
        dup_rec.extend_from_slice(&dup_sb);
        dup_rec.push(0);
        assert!(
            Op::decode_record(&dup_rec).is_err(),
            "重复字段名必须被拒绝"
        );

        // 构造乱序字段名：b=Int(1), a=Int(2)
        let mut unordered_sb = Vec::new();
        unordered_sb.extend_from_slice(b"building\0");
        unordered_sb.extend_from_slice(&[1u8; 16]);
        unordered_sb.extend_from_slice(&1u64.to_le_bytes());
        unordered_sb.extend_from_slice(&1u64.to_le_bytes());
        unordered_sb.extend_from_slice(&0u16.to_le_bytes());
        unordered_sb.extend_from_slice(&(deps_enc.len() as u32).to_le_bytes());
        unordered_sb.extend_from_slice(&deps_enc);
        unordered_sb.extend_from_slice(&[2u8; 16]);
        unordered_sb.extend_from_slice(&2u32.to_le_bytes());
        put_bytes(&mut unordered_sb, b"b");
        unordered_sb.push(2);
        unordered_sb.extend_from_slice(&1i64.to_le_bytes());
        put_bytes(&mut unordered_sb, b"a");
        unordered_sb.push(2);
        unordered_sb.extend_from_slice(&2i64.to_le_bytes());
        unordered_sb.extend_from_slice(&ZERO_HASH);
        let mut unordered_rec = Vec::new();
        unordered_rec.extend_from_slice(&(unordered_sb.len() as u32).to_le_bytes());
        unordered_rec.extend_from_slice(&unordered_sb);
        unordered_rec.push(0);
        assert!(
            Op::decode_record(&unordered_rec).is_err(),
            "乱序字段名必须被拒绝"
        );
    }

    #[test]
    fn oplog_head_and_verify_do_not_overflow_at_u64_max() {
        let a = dev("A");
        let mut log = OpLog::new();
        let make = |seq: u64| {
            Op::new(
                a,
                seq,
                Hlc::new(1, 0),
                Deps::new(),
                EntityKind::Project,
                Id128::derive("project", &["x"]),
                BTreeMap::new(),
                ZERO_HASH,
            )
        };
        log.devices
            .entry(a)
            .or_default()
            .insert(u64::MAX - 1, make(u64::MAX - 1));
        log.devices
            .entry(a)
            .or_default()
            .insert(u64::MAX, make(u64::MAX));
        // 从 1 开始没有连续链，head 应为 0 且不溢出
        assert_eq!(log.head(&a), 0);

        // 模拟 head 已推进到 u64::MAX - 1 的边界：单条 u64::MAX 不能让 head+1 溢出
        let mut only_max = OpLog::new();
        only_max
            .devices
            .entry(a)
            .or_default()
            .insert(u64::MAX, make(u64::MAX));
        assert_eq!(only_max.head(&a), 0);
        assert!(matches!(
            only_max.verify(),
            Err(OpLogError::Gap {
                expected: 1,
                found: u64::MAX,
                ..
            })
        ));
    }
}
