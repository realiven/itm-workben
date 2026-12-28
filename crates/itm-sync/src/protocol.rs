//! 同步协议消息编解码（帧内负载）。
//!
//! 所有整数小端；字节串统一 `u32 长度 + 内容`。Op 用 `Op::encode_record()`
//! 的二进制形式，与链哈希共用同一套规范字节。

// v5：项目/楼栋/承租单位的 Op 实体改为稳定 UUID，旧 Op 通过实体别名归并。
// v6：新增 photo_tombstone（照片删除墓碑）。
// v7：新增 library（词库整表：高频短语库 / 备注常用语库）。
// v8：新增 hello_info（对端监听端口与电脑名，用于双向自动同步寻址）。
// v9：同步清单支持每日巡检本页目录下的视频文件（仅限 daily-YYYY-MM-DD 目录内 mp4/mov，独立大小上限）。
pub const PROTOCOL_VERSION: u16 = 9;
pub const BANNER: &[u8; 5] = b"ITM1\n";
pub const MAX_BATCH_OPS: usize = 500;
pub const MAX_BATCH_BYTES: usize = 1 << 20;
/// 快照数据库与导入文件统一按 1 MB 分块传输（单帧 ≤ 2 MB）。
pub const SNAPSHOT_CHUNK_SIZE: usize = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeadEntry {
    pub device: [u8; 16],
    pub seq: u64,
    pub hash: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotFile {
    pub name: String,
    pub size: u64,
    pub sha256: [u8; 32],
}

/// 照片清单条目：相对 `data/photos` 的 `/` 分隔路径 + 内容哈希。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhotoEntry {
    pub path: String,
    pub size: u64,
    pub hash: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    Hello {
        version: u16,
        device: [u8; 16],
    },
    Heads {
        entries: Vec<HeadEntry>,
    },
    WantOps {
        device: [u8; 16],
        after: u64,
    },
    OpsBatch {
        records: Vec<Vec<u8>>,
    },
    PushOps {
        records: Vec<Vec<u8>>,
    },
    Ack {
        device: [u8; 16],
        seq: u64,
    },
    BlobWant {
        hash: [u8; 32],
        chunk: u32,
    },
    BlobChunk {
        hash: [u8; 32],
        chunk: u32,
        data: Vec<u8>,
    },
    BlobDone {
        hash: [u8; 32],
    },
    Ping,
    Pong,
    Bye,
    Error {
        code: u16,
        text: String,
    },
    SnapshotWant,
    SnapshotMeta {
        db_size: u64,
        db_sha256: [u8; 32],
        db_chunks: u32,
        files: Vec<SnapshotFile>,
    },
    SnapshotChunk {
        index: u32,
        data: Vec<u8>,
    },
    SnapshotFileData {
        name: String,
        chunk: u32,
        data: Vec<u8>,
    },
    SnapshotDone,
    /// 交换已知设备 Ed25519 公钥，用于验证经对端转发的第三方已签名操作。
    DeviceKeys {
        keys: Vec<([u8; 16], [u8; 32])>,
    },
    /// 照片清单：客户端先发本地清单，服务端回自己的清单并拉取缺失照片。
    PhotoManifest {
        entries: Vec<PhotoEntry>,
    },
    /// 照片同步阶段结束标记（两端各发一次）。
    PhotoPhaseDone,
    /// 对端监听端口与电脑名：客户端先发，服务端回自己的，双方据此建立可回连地址。
    HelloInfo {
        listen_port: u16,
        name: String,
    },
}

impl Message {
    pub fn kind(&self) -> u8 {
        match self {
            Self::Hello { .. } => 1,
            Self::Heads { .. } => 2,
            Self::WantOps { .. } => 3,
            Self::OpsBatch { .. } => 4,
            Self::PushOps { .. } => 5,
            Self::Ack { .. } => 6,
            Self::BlobWant { .. } => 7,
            Self::BlobChunk { .. } => 8,
            Self::BlobDone { .. } => 9,
            Self::Ping => 10,
            Self::Pong => 11,
            Self::Bye => 12,
            Self::Error { .. } => 13,
            Self::SnapshotWant => 14,
            Self::SnapshotMeta { .. } => 15,
            Self::SnapshotChunk { .. } => 16,
            Self::SnapshotFileData { .. } => 17,
            Self::SnapshotDone => 18,
            Self::DeviceKeys { .. } => 19,
            Self::PhotoManifest { .. } => 20,
            Self::PhotoPhaseDone => 21,
            Self::HelloInfo { .. } => 22,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            Self::Hello { version, device } => {
                out.extend_from_slice(&version.to_le_bytes());
                out.extend_from_slice(device);
            }
            Self::Heads { entries } => {
                out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
                for e in entries {
                    out.extend_from_slice(&e.device);
                    out.extend_from_slice(&e.seq.to_le_bytes());
                    out.extend_from_slice(&e.hash);
                }
            }
            Self::WantOps { device, after } => {
                out.extend_from_slice(device);
                out.extend_from_slice(&after.to_le_bytes());
            }
            Self::OpsBatch { records } | Self::PushOps { records } => {
                out.extend_from_slice(&(records.len() as u32).to_le_bytes());
                for r in records {
                    out.extend_from_slice(&(r.len() as u32).to_le_bytes());
                    out.extend_from_slice(r);
                }
            }
            Self::Ack { device, seq } => {
                out.extend_from_slice(device);
                out.extend_from_slice(&seq.to_le_bytes());
            }
            Self::BlobWant { hash, chunk } => {
                out.extend_from_slice(hash);
                out.extend_from_slice(&chunk.to_le_bytes());
            }
            Self::BlobChunk { hash, chunk, data } => {
                out.extend_from_slice(hash);
                out.extend_from_slice(&chunk.to_le_bytes());
                out.extend_from_slice(&(data.len() as u32).to_le_bytes());
                out.extend_from_slice(data);
            }
            Self::BlobDone { hash } => out.extend_from_slice(hash),
            Self::Ping | Self::Pong | Self::Bye => {}
            Self::Error { code, text } => {
                out.extend_from_slice(&code.to_le_bytes());
                out.extend_from_slice(&(text.len() as u16).to_le_bytes());
                out.extend_from_slice(text.as_bytes());
            }
            Self::SnapshotWant | Self::SnapshotDone => {}
            Self::DeviceKeys { keys } => {
                out.extend_from_slice(&(keys.len() as u32).to_le_bytes());
                for (device, pubkey) in keys {
                    out.extend_from_slice(device);
                    out.extend_from_slice(pubkey);
                }
            }
            Self::SnapshotMeta {
                db_size,
                db_sha256,
                db_chunks,
                files,
            } => {
                out.extend_from_slice(&db_size.to_le_bytes());
                out.extend_from_slice(db_sha256);
                out.extend_from_slice(&db_chunks.to_le_bytes());
                out.extend_from_slice(&(files.len() as u32).to_le_bytes());
                for file in files {
                    out.extend_from_slice(&(file.name.len() as u16).to_le_bytes());
                    out.extend_from_slice(file.name.as_bytes());
                    out.extend_from_slice(&file.size.to_le_bytes());
                    out.extend_from_slice(&file.sha256);
                }
            }
            Self::SnapshotChunk { index, data } => {
                out.extend_from_slice(&index.to_le_bytes());
                out.extend_from_slice(&(data.len() as u32).to_le_bytes());
                out.extend_from_slice(data);
            }
            Self::SnapshotFileData { name, chunk, data } => {
                out.extend_from_slice(&(name.len() as u16).to_le_bytes());
                out.extend_from_slice(name.as_bytes());
                out.extend_from_slice(&chunk.to_le_bytes());
                out.extend_from_slice(&(data.len() as u32).to_le_bytes());
                out.extend_from_slice(data);
            }
            Self::PhotoManifest { entries } => {
                out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
                for entry in entries {
                    out.extend_from_slice(&(entry.path.len() as u16).to_le_bytes());
                    out.extend_from_slice(entry.path.as_bytes());
                    out.extend_from_slice(&entry.size.to_le_bytes());
                    out.extend_from_slice(&entry.hash);
                }
            }
            Self::PhotoPhaseDone => {}
            Self::HelloInfo { listen_port, name } => {
                out.extend_from_slice(&listen_port.to_le_bytes());
                out.extend_from_slice(&(name.len() as u16).to_le_bytes());
                out.extend_from_slice(name.as_bytes());
            }
        }
        out
    }

    pub fn decode(kind: u8, body: &[u8]) -> Result<Self, String> {
        let mut cur = Reader::new(body);
        let msg = match kind {
            1 => Self::Hello {
                version: cur.u16()?,
                device: cur.array16()?,
            },
            2 => {
                let n = cur.u32()? as usize;
                let mut entries = Vec::with_capacity(n.min(1024));
                for _ in 0..n {
                    entries.push(HeadEntry {
                        device: cur.array16()?,
                        seq: cur.u64()?,
                        hash: cur.array32()?,
                    });
                }
                Self::Heads { entries }
            }
            3 => Self::WantOps {
                device: cur.array16()?,
                after: cur.u64()?,
            },
            4 | 5 => {
                let n = cur.u32()? as usize;
                let mut records = Vec::with_capacity(n.min(MAX_BATCH_OPS));
                for _ in 0..n {
                    records.push(cur.bytes()?);
                }
                if kind == 4 {
                    Self::OpsBatch { records }
                } else {
                    Self::PushOps { records }
                }
            }
            6 => Self::Ack {
                device: cur.array16()?,
                seq: cur.u64()?,
            },
            7 => Self::BlobWant {
                hash: cur.array32()?,
                chunk: cur.u32()?,
            },
            8 => Self::BlobChunk {
                hash: cur.array32()?,
                chunk: cur.u32()?,
                data: cur.bytes()?,
            },
            9 => Self::BlobDone {
                hash: cur.array32()?,
            },
            10 => Self::Ping,
            11 => Self::Pong,
            12 => Self::Bye,
            13 => Self::Error {
                code: cur.u16()?,
                text: cur.string()?,
            },
            14 => Self::SnapshotWant,
            15 => {
                let db_size = cur.u64()?;
                let db_sha256 = cur.array32()?;
                let db_chunks = cur.u32()?;
                let n = cur.u32()? as usize;
                let mut files = Vec::with_capacity(n.min(1024));
                for _ in 0..n {
                    let name = cur.string()?;
                    let size = cur.u64()?;
                    let sha256 = cur.array32()?;
                    files.push(SnapshotFile { name, size, sha256 });
                }
                Self::SnapshotMeta {
                    db_size,
                    db_sha256,
                    db_chunks,
                    files,
                }
            }
            16 => Self::SnapshotChunk {
                index: cur.u32()?,
                data: cur.bytes()?,
            },
            17 => Self::SnapshotFileData {
                name: cur.string()?,
                chunk: cur.u32()?,
                data: cur.bytes()?,
            },
            18 => Self::SnapshotDone,
            19 => {
                let n = cur.u32()? as usize;
                if n > 4096 {
                    return Err("设备公钥列表过长".into());
                }
                let mut keys = Vec::with_capacity(n);
                for _ in 0..n {
                    keys.push((cur.array16()?, cur.array32()?));
                }
                Self::DeviceKeys { keys }
            }
            20 => {
                let n = cur.u32()? as usize;
                if n > 20_000 {
                    return Err("照片清单过长".into());
                }
                let mut entries = Vec::with_capacity(n.min(1024));
                for _ in 0..n {
                    let path = cur.string()?;
                    let size = cur.u64()?;
                    let hash = cur.array32()?;
                    entries.push(PhotoEntry { path, size, hash });
                }
                Self::PhotoManifest { entries }
            }
            21 => Self::PhotoPhaseDone,
            22 => Self::HelloInfo {
                listen_port: cur.u16()?,
                name: cur.string()?,
            },
            _ => return Err(format!("未知消息类型 {kind}")),
        };
        if !cur.is_empty() {
            return Err("消息尾部有多余字节".into());
        }
        Ok(msg)
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn is_empty(&self) -> bool {
        self.pos == self.buf.len()
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.buf.len() - self.pos < n {
            return Err("消息截断".into());
        }
        let out = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn array16(&mut self) -> Result<[u8; 16], String> {
        Ok(self.take(16)?.try_into().unwrap())
    }

    fn array32(&mut self) -> Result<[u8; 32], String> {
        Ok(self.take(32)?.try_into().unwrap())
    }

    fn bytes(&mut self) -> Result<Vec<u8>, String> {
        let n = self.u32()? as usize;
        Ok(self.take(n)?.to_vec())
    }

    fn string(&mut self) -> Result<String, String> {
        let n = self.u16()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| "字符串不是 UTF-8".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_message_roundtrips() {
        let msgs = vec![
            Message::Hello {
                version: 1,
                device: [1; 16],
            },
            Message::Heads {
                entries: vec![HeadEntry {
                    device: [2; 16],
                    seq: 17,
                    hash: [3; 32],
                }],
            },
            Message::WantOps {
                device: [4; 16],
                after: 9,
            },
            Message::OpsBatch {
                records: vec![vec![1, 2, 3], vec![]],
            },
            Message::PushOps {
                records: vec![vec![9; 100]],
            },
            Message::Ack {
                device: [5; 16],
                seq: 12,
            },
            Message::BlobWant {
                hash: [6; 32],
                chunk: 7,
            },
            Message::BlobChunk {
                hash: [7; 32],
                chunk: 2,
                data: vec![9; 1000],
            },
            Message::BlobDone { hash: [8; 32] },
            Message::Ping,
            Message::Pong,
            Message::Bye,
            Message::Error {
                code: 42,
                text: "版本不一致".into(),
            },
            Message::SnapshotWant,
            Message::SnapshotMeta {
                db_size: 123456,
                db_sha256: [9; 32],
                db_chunks: 3,
                files: vec![SnapshotFile {
                    name: "entities.ndjson".into(),
                    size: 777,
                    sha256: [4; 32],
                }],
            },
            Message::SnapshotChunk {
                index: 2,
                data: vec![1, 2, 3],
            },
            Message::SnapshotFileData {
                name: "photos.json".into(),
                chunk: 0,
                data: vec![5; 10],
            },
            Message::SnapshotDone,
            Message::DeviceKeys {
                keys: vec![([11; 16], [12; 32]), ([13; 16], [14; 32])],
            },
            Message::PhotoManifest {
                entries: vec![PhotoEntry {
                    path: "项目/2026-12/1号楼/照片.jpg".into(),
                    size: 12345,
                    hash: [15; 32],
                }],
            },
            Message::PhotoPhaseDone,
            Message::HelloInfo {
                listen_port: 7837,
                name: "电脑".into(),
            },
        ];
        for msg in msgs {
            let bytes = msg.encode();
            let back = Message::decode(msg.kind(), &bytes).unwrap();
            assert_eq!(back, msg);
        }
    }

    #[test]
    fn truncation_and_trailing_bytes_are_rejected() {
        let msg = Message::WantOps {
            device: [1; 16],
            after: 5,
        };
        let bytes = msg.encode();
        assert!(Message::decode(msg.kind(), &bytes[..bytes.len() - 1]).is_err());
        let mut extra = bytes;
        extra.push(0);
        assert!(Message::decode(msg.kind(), &extra).is_err());
    }
}