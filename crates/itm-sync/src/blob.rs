//! 内容寻址对象库：`blobs/ab/cd/<sha256>.bin`，无扩展名，mime 存库。
//!
//! 写入路径：流式读 → SHA-256 → `.tmp` → fsync → rename；已存在则跳过。
//! 分块：1 MB 一块，块哈希清单用于断点续传与坏块定位（设计文档的 Merkle 树
//! 在 M3 先用「整文件哈希 + 块哈希清单」实现，等价能力，见 ADR-0006）。

use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const CHUNK_SIZE: usize = 1 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobMeta {
    pub hash: String,
    pub size: u64,
    pub chunks: u32,
}

pub struct BlobStore {
    root: PathBuf,
}

pub fn hex(hash: &[u8]) -> String {
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 把相邻两个 ASCII 十六进制字符解析成一个字节。
///
/// 输入可能来自网络对端或未验签的下载内容：一律按**字节**取值，不做 `&text[a..b]`
/// 字符串切片——多字节字符落在切片中间会直接 panic。
pub fn hex_byte(pair: &[u8]) -> Option<u8> {
    let hi = hex_nibble(*pair.first()?)?;
    let lo = hex_nibble(*pair.get(1)?)?;
    Some((hi << 4) | lo)
}

/// 解析 64 位十六进制哈希。
pub fn unhex(text: &str) -> Result<[u8; 32], String> {
    let bytes = text.as_bytes();
    if bytes.len() != 64 {
        return Err("哈希长度必须是 64 个十六进制字符".into());
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = hex_byte(&bytes[i * 2..i * 2 + 2])
            .ok_or_else(|| "哈希包含非十六进制字符".to_string())?;
    }
    Ok(out)
}

impl BlobStore {
    pub fn new(root: &Path) -> Result<Self, String> {
        fs::create_dir_all(root.join(".tmp")).map_err(|e| format!("创建对象库失败：{e}"))?;
        Ok(Self {
            root: root.to_path_buf(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 分桶路径：前 2 个 hex 字符 / 再 2 个 / 全哈希。
    /// 按字节取桶名：哈希字符串畸形时落到 `_` 桶，不会因为切在多字节字符中间而 panic。
    pub fn path_for(&self, hash: &str) -> PathBuf {
        let bytes = hash.as_bytes();
        let bucket = |from: usize| -> String {
            bytes
                .get(from..from + 2)
                .and_then(|pair| hex_byte(pair))
                .map(|_| String::from_utf8_lossy(&bytes[from..from + 2]).into_owned())
                .unwrap_or_else(|| "_".to_string())
        };
        self.root
            .join(bucket(0))
            .join(bucket(2))
            .join(format!("{hash}.bin"))
    }

    pub fn has(&self, hash: &str) -> bool {
        self.path_for(hash).is_file()
    }

    pub fn put_bytes(&self, bytes: &[u8]) -> Result<BlobMeta, String> {
        let tmp = self.tmp_path();
        {
            let mut out = File::create(&tmp).map_err(|e| format!("创建临时对象失败：{e}"))?;
            out.write_all(bytes)
                .map_err(|e| format!("写入临时对象失败：{e}"))?;
            out.sync_all().map_err(|e| format!("同步临时对象失败：{e}"))?;
        }
        let hash = hex(&Sha256::digest(bytes));
        self.finish(tmp, hash, bytes.len() as u64)
    }

    pub fn put_file(&self, source: &Path) -> Result<BlobMeta, String> {
        // 单遍流式：只打开源文件一次，边读边更新 Sha256 边写同一份缓冲到 tmp。
        // 杜绝「第一遍算哈希、第二遍重新 open 复制」之间源文件被旋转/覆盖导致「哈希≠内容」坏对象。
        let mut src = File::open(source).map_err(|e| format!("读取源文件失败：{e}"))?;
        let initial_size = src
            .metadata()
            .map_err(|e| format!("读取源文件信息失败：{e}"))?
            .len();
        let tmp = self.tmp_path();
        let mut hasher = Sha256::new();
        let copied = (|| -> Result<u64, String> {
            let mut out = File::create(&tmp).map_err(|e| format!("创建临时对象失败：{e}"))?;
            let mut copied = 0u64;
            let mut buf = vec![0u8; 256 * 1024];
            loop {
                let n = match src.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(format!("读取源文件失败：{e}")),
                };
                hasher.update(&buf[..n]);
                out.write_all(&buf[..n])
                    .map_err(|e| format!("写入临时对象失败：{e}"))?;
                copied += n as u64;
            }
            out.sync_all().map_err(|e| format!("同步临时对象失败：{e}"))?;
            Ok(copied)
        })();
        let copied = match copied {
            Ok(n) => n,
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
        };
        // 源在读取期间若被截断/并发改写导致实际读到的字节数与首尾元数据大小都对不上，拒绝入库。
        let final_size = src.metadata().map(|m| m.len()).unwrap_or(copied);
        if copied != initial_size && copied != final_size {
            let _ = fs::remove_file(&tmp);
            return Err(format!(
                "源文件在写入对象库期间大小发生变化（{initial_size}→{copied}），请稍后重试"
            ));
        }
        let size = copied;
        let hash = hex(&hasher.finalize());
        self.finish(tmp, hash, size)
    }

    fn tmp_path(&self) -> PathBuf {
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.root
            .join(".tmp")
            .join(format!("{}-{n}-{seq}.tmp", std::process::id()))
    }

    fn finish(&self, tmp: PathBuf, hash: String, size: u64) -> Result<BlobMeta, String> {
        let chunks = size.div_ceil(CHUNK_SIZE as u64) as u32;
        let target = self.path_for(&hash);
        if target.is_file() {
            // 目标 hash 文件已存在且大小一致：走原有去重分支不重复写，清理本次 tmp。
            let same_size = fs::metadata(&target).map(|m| m.len()).ok() == Some(size);
            if same_size {
                let _ = fs::remove_file(&tmp);
                return Ok(BlobMeta { hash, size, chunks });
            }
            // 同名目标大小不一致（历史遗留坏对象）：清掉后用本次已校验内容替换自愈。
            let _ = fs::remove_file(&target);
        }
        if let Some(parent) = target.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                let _ = fs::remove_file(&tmp);
                return Err(format!("创建对象分桶失败：{e}"));
            }
        }
        if let Err(e) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("落盘对象失败：{e}"));
        }
        Ok(BlobMeta { hash, size, chunks })
    }

    pub fn read_all(&self, hash: &str) -> Result<Vec<u8>, String> {
        let path = self.path_for(hash);
        fs::read(&path).map_err(|e| format!("读取对象失败：{e}"))
    }

    pub fn read_chunk(&self, hash: &str, index: u64) -> Result<Vec<u8>, String> {
        let mut file = File::open(self.path_for(hash)).map_err(|e| format!("读取对象失败：{e}"))?;
        file.seek(SeekFrom::Start(index * CHUNK_SIZE as u64))
            .map_err(|e| format!("定位对象失败：{e}"))?;
        let mut buf = vec![0u8; CHUNK_SIZE];
        let n = read_full(&mut file, &mut buf)?;
        buf.truncate(n);
        Ok(buf)
    }

    /// 块哈希清单；同步时用来精确请求缺失块。
    pub fn chunk_hashes(&self, hash: &str) -> Result<Vec<[u8; 32]>, String> {
        let mut file = File::open(self.path_for(hash)).map_err(|e| format!("读取对象失败：{e}"))?;
        let mut out = Vec::new();
        let mut buf = vec![0u8; CHUNK_SIZE];
        loop {
            let n = read_full(&mut file, &mut buf)?;
            if n == 0 {
                break;
            }
            out.push(Sha256::digest(&buf[..n]).into());
        }
        Ok(out)
    }

    fn part_path(&self, session: &str, hash: &str) -> PathBuf {
        let clean: String = session
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(64)
            .collect();
        if clean.is_empty() {
            self.root.join(".tmp").join(format!("{hash}.part"))
        } else {
            self.root.join(".tmp").join(format!("{hash}.{clean}.part"))
        }
    }

    /// 接收端：把分块按序号写入临时文件，最后用整文件哈希校验并落盘。
    pub fn write_part(&self, hash: &str, index: u64, data: &[u8]) -> Result<(), String> {
        self.write_part_in("", hash, index, data)
    }

    /// 带下载会话标识的分块写入：不同会话各写各的临时文件，杜绝并发会话互相移走/覆盖 `.part`。
    pub fn write_part_in(&self, session: &str, hash: &str, index: u64, data: &[u8]) -> Result<(), String> {
        let part = self.part_path(session, hash);
        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open(&part)
            .map_err(|e| format!("打开临时对象失败：{e}"))?;
        file.seek(SeekFrom::Start(index * CHUNK_SIZE as u64))
            .map_err(|e| format!("定位临时对象失败：{e}"))?;
        file.write_all(data)
            .map_err(|e| format!("写入临时对象失败：{e}"))?;
        Ok(())
    }

    /// 清理指定会话自己的分块临时文件（已成功改名时不存在，忽略即可；中断/取消时立即清不留半截）。
    pub fn discard_part_in(&self, session: &str, hash: &str) {
        let _ = fs::remove_file(self.part_path(session, hash));
    }

    /// 清掉对象库 `.tmp` 下的残留（写入中断留下的 `*.tmp`、同步中断留下的 `*.part`）。
    /// 只在启动时（没有同步在进行）调用；返回清掉的文件数。
    pub fn cleanup_temp(&self) -> usize {
        let mut removed = 0;
        let Ok(entries) = fs::read_dir(self.root.join(".tmp")) else {
            return 0;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".tmp") || name.ends_with(".part") {
                if fs::remove_file(entry.path()).is_ok() {
                    removed += 1;
                }
            }
        }
        removed
    }

    pub fn commit_part(&self, hash: &str) -> Result<BlobMeta, String> {
        self.commit_part_in("", hash)
    }

    pub fn commit_part_in(&self, session: &str, hash: &str) -> Result<BlobMeta, String> {
        let part = self.part_path(session, hash);
        // 以可写方式打开：读完校验后要把内容真正刷到磁盘再改名，
        // 断电时才不会留下「文件名是正常对象、内容却是半截」的坏对象。
        let mut file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&part)
            .map_err(|e| format!("读取临时对象失败：{e}"))?;
        let mut hasher = Sha256::new();
        let mut size = 0u64;
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = file.read(&mut buf).map_err(|e| format!("读取临时对象失败：{e}"))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            size += n as u64;
        }
        let actual = hex(&hasher.finalize());
        if actual != hash {
            drop(file);
            let _ = fs::remove_file(&part);
            return Err(format!("对象校验失败：期望 {hash}，实际 {actual}"));
        }
        file.sync_all().map_err(|e| format!("同步临时对象失败：{e}"))?;
        drop(file);
        self.finish(part, actual, size)
    }

    pub fn verify(&self, hash: &str) -> Result<bool, String> {
        let path = self.path_for(hash);
        if !path.is_file() {
            return Ok(false);
        }
        let mut file = File::open(&path).map_err(|e| format!("读取对象失败：{e}"))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = file.read(&mut buf).map_err(|e| format!("读取对象失败：{e}"))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hex(&hasher.finalize()) == hash)
    }
}

fn read_full(file: &mut File, buf: &mut [u8]) -> Result<usize, String> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = file.read(&mut buf[filled..]).map_err(|e| format!("读取对象失败：{e}"))?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root() -> tempfile::TempDir {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
        std::fs::create_dir_all(&base).unwrap();
        tempfile::Builder::new()
            .prefix("blobs-")
            .tempdir_in(base)
            .unwrap()
    }

    #[test]
    fn put_and_read_roundtrip() {
        let dir = tmp_root();
        let store = BlobStore::new(dir.path()).unwrap();
        let meta = store.put_bytes("消防维保".as_bytes()).unwrap();
        assert_eq!(meta.size, "消防维保".len() as u64);
        assert_eq!(meta.chunks, 1);
        assert_eq!(store.read_all(&meta.hash).unwrap(), "消防维保".as_bytes());
        assert!(store.verify(&meta.hash).unwrap());
        assert!(store.has(&meta.hash));
    }

    #[test]
    fn same_content_is_deduplicated() {
        let dir = tmp_root();
        let store = BlobStore::new(dir.path()).unwrap();
        let a = store.put_bytes(b"same").unwrap();
        let mtime = fs::metadata(store.path_for(&a.hash)).unwrap().modified().unwrap();
        let b = store.put_bytes(b"same").unwrap();
        assert_eq!(a.hash, b.hash);
        assert_eq!(
            fs::metadata(store.path_for(&b.hash)).unwrap().modified().unwrap(),
            mtime
        );
    }

    #[test]
    fn chunks_and_partial_transfer() {
        let dir = tmp_root();
        let store = BlobStore::new(dir.path()).unwrap();
        let data = vec![7u8; CHUNK_SIZE * 2 + 123];
        let meta = store.put_bytes(&data).unwrap();
        assert_eq!(meta.chunks, 3);
        let hashes = store.chunk_hashes(&meta.hash).unwrap();
        assert_eq!(hashes.len(), 3);
        assert_eq!(hashes[0], <[u8; 32]>::from(Sha256::digest(&data[..CHUNK_SIZE])));
        assert_eq!(hashes[2].len(), 32);
        assert_eq!(store.read_chunk(&meta.hash, 2).unwrap().len(), 123);

        // 接收端逐块写 part，最后校验落盘。
        for index in 0..3u64 {
            let chunk = store.read_chunk(&meta.hash, index).unwrap();
            store.write_part(&meta.hash, index, &chunk).unwrap();
        }
        let committed = store.commit_part(&meta.hash).unwrap();
        assert_eq!(committed.hash, meta.hash);
    }

    #[test]
    fn concurrent_part_sessions_do_not_clobber_each_other() {
        let dir = tmp_root();
        let store = BlobStore::new(dir.path()).unwrap();
        let c0 = vec![1u8; CHUNK_SIZE];
        let c1 = vec![2u8; CHUNK_SIZE];
        let c2 = vec![3u8; 456];
        let mut full = Vec::new();
        full.extend_from_slice(&c0);
        full.extend_from_slice(&c1);
        full.extend_from_slice(&c2);
        let hash = hex(&Sha256::digest(&full));

        // A、B 两个会话交错写同一 hash：A 先提交移走文件后，B 写最后一块提交也不能丢前两块。
        store.write_part_in("sA", &hash, 0, &c0).unwrap();
        store.write_part_in("sB", &hash, 0, &c0).unwrap();
        store.write_part_in("sB", &hash, 1, &c1).unwrap();
        store.write_part_in("sA", &hash, 1, &c1).unwrap();
        store.write_part_in("sA", &hash, 2, &c2).unwrap();
        store.commit_part_in("sA", &hash).unwrap();

        store.write_part_in("sB", &hash, 2, &c2).unwrap();
        store.commit_part_in("sB", &hash).unwrap();
        assert_eq!(store.read_all(&hash).unwrap(), full);
        store.discard_part_in("sA", &hash);
        store.discard_part_in("sB", &hash);
        let leftovers: Vec<_> = fs::read_dir(dir.path().join(".tmp")).unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
            .collect();
        assert!(leftovers.is_empty(), "会话结束后不应残留 .part: {leftovers:?}");
    }

    #[test]
    fn corrupt_object_fails_verify_and_commit() {
        let dir = tmp_root();
        let store = BlobStore::new(dir.path()).unwrap();
        let meta = store.put_bytes(b"payload").unwrap();
        let path = store.path_for(&meta.hash);
        let mut bytes = fs::read(&path).unwrap();
        bytes[0] ^= 1;
        fs::write(&path, &bytes).unwrap();
        assert!(!store.verify(&meta.hash).unwrap());

        // 错误的 part 不能被提交
        store.write_part("deadbeef", 0, b"wrong").unwrap();
        assert!(store.commit_part("deadbeef").is_err());
        assert!(!dir.path().join(".tmp").join("deadbeef.part").exists());
    }

    /// 对端送来的哈希文本可能是任意字节：解析只能返回错误，不能 panic。
    #[test]
    fn malformed_hex_is_rejected_without_panicking() {
        // 64 字节长但含多字节字符：旧实现按字符下标切片会切在字符中间而 panic。
        let multibyte = format!("{}a", "消".repeat(21));
        assert_eq!(multibyte.len(), 64);
        assert!(unhex(&multibyte).is_err());
        assert!(unhex(&"消".repeat(22)).is_err());
        assert!(unhex("").is_err());
        assert!(unhex("zz").is_err());
        // 只认 0-9a-fA-F：正负号等前缀不再被当成数字。
        let signed = format!("+{}", "a".repeat(63));
        assert!(unhex(&signed).is_err(), "带符号前缀的哈希应被拒绝");
        assert_eq!(hex_byte(b"0A"), Some(10));
        assert_eq!(hex_byte(b"ff"), Some(255));
        assert_eq!(hex_byte(b"+f"), None);
        assert_eq!(hex_byte("消".as_bytes()), None);
        assert_eq!(hex_byte(b"G0"), None);
        assert_eq!(hex_byte(b"1"), None);
        // 合法哈希的结果不变。
        let hash = hex(&Sha256::digest(b"payload"));
        assert_eq!(hex(&unhex(&hash).unwrap()), hash);
    }

    #[test]
    fn bucket_path_survives_malformed_hash_and_is_unchanged_for_valid_hash() {
        let dir = tmp_root();
        let store = BlobStore::new(dir.path()).unwrap();
        let hash = hex(&Sha256::digest(b"payload"));
        assert_eq!(
            store.path_for(&hash),
            dir.path()
                .join(&hash[0..2])
                .join(&hash[2..4])
                .join(format!("{hash}.bin"))
        );
        // 畸形哈希：不 panic，落进占位桶。
        for bad in ["", "消", &"消".repeat(2), "abc", &"a".repeat(64)] {
            let path = store.path_for(bad);
            assert!(path.starts_with(dir.path()), "{bad:?}");
        }
        assert_eq!(
            store.path_for(&"a".repeat(64)),
            dir.path().join("aa").join("aa").join(format!("{}.bin", "a".repeat(64)))
        );
        assert!(!store.has(&"a".repeat(64)));
    }

    #[test]
    fn commit_leaves_no_part_file_and_temp_cleanup_only_touches_known_residue() {
        let dir = tmp_root();
        let store = BlobStore::new(dir.path()).unwrap();
        let meta = store.put_bytes(b"payload").unwrap();
        store.write_part(&meta.hash, 0, b"payload").unwrap();
        let committed = store.commit_part(&meta.hash).unwrap();
        assert_eq!(committed.hash, meta.hash);
        assert!(store.verify(&meta.hash).unwrap());
        let tmp = dir.path().join(".tmp");
        assert!(!tmp.join(format!("{}.part", meta.hash)).exists(), "提交后不留 .part");

        // 残留：半截对象、没收尾的分块；无关文件必须保留。
        std::fs::write(tmp.join("123-456.tmp"), b"half").unwrap();
        std::fs::write(tmp.join("abcd.part"), b"chunk").unwrap();
        std::fs::write(tmp.join("notes.txt"), b"keep").unwrap();
        assert_eq!(store.cleanup_temp(), 2);
        assert!(!tmp.join("123-456.tmp").exists());
        assert!(!tmp.join("abcd.part").exists());
        assert!(tmp.join("notes.txt").exists(), "非已知模式的文件不能被清理");
        assert_eq!(store.cleanup_temp(), 0, "没有残留时返回 0");
    }
}
