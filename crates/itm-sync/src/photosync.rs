//! 照片同步：交换照片清单（相对 `data/photos` 的路径 + SHA-256），
//! 通过已有 `BlobWant`/`BlobChunk` 分块通道按需传输缺失照片，再原子落盘到照片目录。
//!
//! 只传照片原图；`.thumbs` 缩略图是本地派生缓存，不参与同步。
//!
//! 删除墓碑按「位置 + 内容」记录：删掉某个位置上的一张照片，不会连带删除
//! 其他位置上内容相同的照片；不带位置的旧墓碑仍按内容生效。

use crate::blob::{self, BlobStore, CHUNK_SIZE};
use crate::protocol::{Message, PhotoEntry};
use crate::transport::Connection;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// 用户关闭自动同步时立即中止正在进行的同步（返回统一取消原因）。
pub fn check_cancel(cancel: Option<&AtomicBool>) -> Result<(), String> {
    if cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false) {
        Err("同步已取消".into())
    } else {
        Ok(())
    }
}

/// 单张照片大小上限（与设计文档单 blob 上限一致）。
pub const MAX_PHOTO_SIZE: u64 = 512 * 1024 * 1024;
pub const MAX_PHOTO_ENTRIES: usize = 20_000;
const MAX_PATH_LEN: usize = 400;

/// 照片删除墓碑集合：`(相对 photos 根目录的路径, 内容哈希)`。
/// 路径为空串的是不带位置的旧墓碑，对任何位置上的相同内容都生效。
pub type PhotoTombstones = BTreeSet<(String, String)>;

/// 照片是否已被删除：同一位置、同一内容带墓碑，或者内容命中不带位置的旧墓碑。
pub fn is_tombstoned(tombstones: &PhotoTombstones, rel: &str, hash_hex: &str) -> bool {
    tombstones.contains(&(rel.to_string(), hash_hex.to_string()))
        || tombstones.contains(&(String::new(), hash_hex.to_string()))
}

/// 与界面/报告一致的图片扩展名白名单。
fn is_photo_ext(ext: &str) -> bool {
    matches!(ext.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png" | "bmp")
}

fn is_photo_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_photo_ext)
}

/// 校验并对齐对端传来的相对路径，拒绝 `..`、绝对路径、隐藏目录和非法字符。
pub fn safe_rel_path(rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty() || rel.len() > MAX_PATH_LEN {
        return Err("照片路径为空或过长".into());
    }
    let mut out = PathBuf::new();
    for part in rel.split('/') {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.starts_with('.')
            || part.contains('\\')
            || part.contains(':')
            || part
                .chars()
                .any(|c| c.is_control() || matches!(c, '<' | '>' | '"' | '|' | '?' | '*'))
        {
            return Err(format!("照片路径非法：{rel}"));
        }
        out.push(part);
    }
    Ok(out)
}

fn validate_entry(entry: &PhotoEntry) -> Result<(), String> {
    if entry.size == 0 || entry.size > MAX_PHOTO_SIZE {
        return Err(format!("照片大小非法：{}", entry.path));
    }
    let rel = safe_rel_path(&entry.path)?;
    let ok = rel
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_photo_ext);
    if !ok {
        return Err(format!("照片文件类型不支持：{}", entry.path));
    }
    Ok(())
}

/// 清单单帧发送：估算编码后大小，超过帧上限时给出明确中文提示，
/// 而不是让对端只看到「帧长度非法」这种看不懂的错误。
///
/// 真正的分批需要改消息序列（新客户端 ↔ 旧服务端会错乱），属于高风险改动，
/// 本轮只做「明确报错」，分批处理留待主代理决策。
fn check_manifest_frame(entries: &[PhotoEntry]) -> Result<(), String> {
    let bytes = 4usize
        + entries
            .iter()
            .map(|e| 2 + e.path.len() + 8 + 32)
            .sum::<usize>();
    if bytes > crate::frame::MAX_PAYLOAD {
        return Err(format!(
            "照片清单过大：{} 张、约 {:.1} MB，超过单帧上限 {:.1} MB；请分批同步或减少照片数量",
            entries.len(),
            bytes as f64 / 1048576.0,
            crate::frame::MAX_PAYLOAD as f64 / 1048576.0
        ));
    }
    Ok(())
}

pub fn sha256_file(path: &Path) -> Result<[u8; 32], String> {
    let mut file = File::open(path).map_err(|e| format!("读取照片失败：{e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("读取照片失败：{e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

/// 清理某张照片在报告缩略图缓存（.thumbs）里的所有版本。
/// 缓存文件名以 `<照片文件名>_w` 开头，与 `itm-docs` 的命名约定一致。
pub fn purge_thumb_cache(path: &Path) {
    let Some(parent) = path.parent() else { return };
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { return };
    let prefix = format!("{stem}_w");
    let Ok(entries) = fs::read_dir(parent.join(".thumbs")) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with(&prefix) && name.ends_with(".jpg") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

const PHOTO_INDEX_NAME: &str = ".photo-index.json";

/// 本地照片索引缓存：与 `itm-webui` `photo_store::PhotoIndex` 格式一致（`{"files":{文件名:hash}}`）。
/// `read_photo` 优先按这里的哈希去 `blobs` 取字节，因此同步落盘/覆盖/删除必须同步维护它。
/// `itm-sync` 不依赖 serde_json，这里用最小 JSON 读写解析。
#[derive(Clone, Debug, Default)]
struct LocalPhotoIndex {
    files: std::collections::BTreeMap<String, String>,
}

impl LocalPhotoIndex {
    fn load(dir: &Path) -> Self {
        let Ok(text) = fs::read_to_string(dir.join(PHOTO_INDEX_NAME)) else {
            return Self::default();
        };
        Self {
            files: parse_index_files(&text),
        }
    }

    fn save(&self, dir: &Path) -> Result<(), String> {
        fs::create_dir_all(dir).map_err(|e| format!("创建照片目录失败：{e}"))?;
        let mut text = String::from("{\"files\":{");
        for (i, (k, v)) in self.files.iter().enumerate() {
            if i > 0 {
                text.push(',');
            }
            text.push('"');
            text.push_str(&json_escape(k));
            text.push_str("\":\"");
            text.push_str(&json_escape(v));
            text.push('"');
        }
        text.push_str("}}");
        let path = dir.join(PHOTO_INDEX_NAME);
        let tmp = dir.join(format!("{PHOTO_INDEX_NAME}.tmp"));
        let write_res = (|| -> Result<(), String> {
            let mut f = File::create(&tmp).map_err(|e| e.to_string())?;
            f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        if fs::rename(&tmp, &path).is_err() {
            // Windows 上目标已存在时 rename 会失败，先删旧索引再改名；索引只是缓存，失败不阻断同步。
            if let Err(e) = fs::remove_file(&path).and_then(|_| fs::rename(&tmp, &path)) {
                let _ = fs::remove_file(&tmp);
                return Err(e.to_string());
            }
        }
        Ok(())
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn skip_ws(bytes: &[u8], pos: &mut usize) {
    while *pos < bytes.len() && matches!(bytes[*pos], b' ' | b'\t' | b'\r' | b'\n') {
        *pos += 1;
    }
}

fn parse_json_string(bytes: &[u8], pos: &mut usize) -> Option<String> {
    skip_ws(bytes, pos);
    if *pos >= bytes.len() || bytes[*pos] != b'"' {
        return None;
    }
    *pos += 1;
    let mut out = String::new();
    while *pos < bytes.len() {
        let b = bytes[*pos];
        *pos += 1;
        match b {
            b'"' => return Some(out),
            b'\\' => {
                if *pos >= bytes.len() {
                    return None;
                }
                let esc = bytes[*pos];
                *pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{08}'),
                    b'f' => out.push('\u{0c}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        if *pos + 4 > bytes.len() {
                            return None;
                        }
                        let hex_str = std::str::from_utf8(&bytes[*pos..*pos + 4]).ok()?;
                        let code = u32::from_str_radix(hex_str, 16).ok()?;
                        *pos += 4;
                        out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                    }
                    _ => return None,
                }
            }
            _ => {
                let start = *pos - 1;
                let ch_len = match b {
                    0x00..=0x7f => 1,
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf7 => 4,
                    _ => return None,
                };
                if start + ch_len > bytes.len() {
                    return None;
                }
                let s = std::str::from_utf8(&bytes[start..start + ch_len]).ok()?;
                out.push_str(s);
                *pos = start + ch_len;
            }
        }
    }
    None
}

fn parse_index_files(text: &str) -> std::collections::BTreeMap<String, String> {
    let mut empty_map = std::collections::BTreeMap::new();
    let bytes = text.as_bytes();
    let mut pos = 0usize;
    skip_ws(bytes, &mut pos);
    if pos >= bytes.len() || bytes[pos] != b'{' {
        return empty_map;
    }
    pos += 1;
    let mut files_open = None;
    loop {
        skip_ws(bytes, &mut pos);
        if pos >= bytes.len() || bytes[pos] == b'}' {
            return empty_map;
        }
        let Some(key) = parse_json_string(bytes, &mut pos) else {
            return empty_map;
        };
        skip_ws(bytes, &mut pos);
        if pos >= bytes.len() || bytes[pos] != b':' {
            return empty_map;
        }
        pos += 1;
        skip_ws(bytes, &mut pos);
        if key == "files" {
            if pos < bytes.len() && bytes[pos] == b'{' {
                files_open = Some(pos + 1);
            }
            break;
        }
        if pos < bytes.len() && bytes[pos] == b'"' {
            if parse_json_string(bytes, &mut pos).is_none() {
                return empty_map;
            }
        } else {
            while pos < bytes.len() && bytes[pos] != b',' && bytes[pos] != b'}' {
                pos += 1;
            }
        }
        skip_ws(bytes, &mut pos);
        if pos < bytes.len() && bytes[pos] == b',' {
            pos += 1;
        } else {
            return empty_map;
        }
    }
    let Some(mut p) = files_open else {
        return empty_map;
    };
    loop {
        skip_ws(bytes, &mut p);
        if p >= bytes.len() {
            return empty_map;
        }
        if bytes[p] == b'}' {
            break;
        }
        let Some(fname) = parse_json_string(bytes, &mut p) else {
            return empty_map;
        };
        skip_ws(bytes, &mut p);
        if p >= bytes.len() || bytes[p] != b':' {
            return empty_map;
        }
        p += 1;
        let Some(h) = parse_json_string(bytes, &mut p) else {
            return empty_map;
        };
        empty_map.insert(fname, h);
        skip_ws(bytes, &mut p);
        if p < bytes.len() && bytes[p] == b',' {
            p += 1;
        } else if p < bytes.len() && bytes[p] == b'}' {
            break;
        } else {
            return std::collections::BTreeMap::new();
        }
    }
    empty_map
}

fn index_set_hash(dir: &Path, filename: &str, hash_hex: &str) {
    let mut idx = LocalPhotoIndex::load(dir);
    idx.files.insert(filename.to_string(), hash_hex.to_string());
    if let Err(e) = idx.save(dir) {
        eprintln!("更新照片索引 {} 失败：{e}", dir.join(PHOTO_INDEX_NAME).display());
    }
}

fn index_remove_hash(dir: &Path, filename: &str) {
    let mut idx = LocalPhotoIndex::load(dir);
    idx.files.remove(filename);
    if let Err(e) = idx.save(dir) {
        eprintln!("更新照片索引 {} 失败：{e}", dir.join(PHOTO_INDEX_NAME).display());
    }
}

fn index_set_for_dest(dest: &Path, hash_hex: &str) {
    if let (Some(parent), Some(name)) = (dest.parent(), dest.file_name().and_then(|n| n.to_str())) {
        index_set_hash(parent, name, hash_hex);
    }
}

/// 照片清单扫描结果：`entries` 是能同步的照片，`skipped` 是读不了/写不进对象库的张数。
#[derive(Clone, Debug, Default)]
pub struct ManifestScan {
    pub entries: Vec<PhotoEntry>,
    /// 单张失败（文件损坏、被占用、对象库写不进去）的照片数量。
    pub skipped: usize,
    /// 一张都没成功时，第一条失败的原始原因，便于向上汇报。
    pub first_error: Option<String>,
}

/// 扫描照片目录，把原图收进对象库并生成确定性排序的清单。
/// 命中删除墓碑的照片会被当作“已删除”处理：清掉本地文件与缩略图缓存，不再进入清单。
///
/// 单张照片读不了（例如文件正被占用、损坏）只跳过这一张并计数，不再让整次同步失败；
/// 结束时可据此提示「N 张未能同步」。
pub fn collect_manifest(
    photos_root: &Path,
    blobs: &BlobStore,
    tombstones: &PhotoTombstones,
) -> Result<ManifestScan, String> {
    let mut scan = ManifestScan::default();
    let entries = &mut scan.entries;
    if !photos_root.is_dir() {
        return Ok(scan);
    }
    // 递归遍历但不跟随目录符号链接；跳过 .thumbs/.tmp 等隐藏目录与文件。
    let mut stack: Vec<(PathBuf, String)> = vec![(photos_root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let Ok(read) = fs::read_dir(&dir) else { continue };
        let mut items: Vec<_> = read.flatten().collect();
        items.sort_by_key(|e| e.file_name());
        for item in items {
            let name = item.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with('.') {
                continue;
            }
            let Ok(ft) = item.file_type() else { continue };
            let rel = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}/{name}")
            };
            if ft.is_dir() {
                if rel.len() <= MAX_PATH_LEN {
                    stack.push((item.path(), rel));
                }
            } else if ft.is_file() && is_photo_name(name) {
                if rel.len() > MAX_PATH_LEN {
                    continue;
                }
                let Ok(meta) = item.metadata() else { continue };
                let size = meta.len();
                if size == 0 || size > MAX_PHOTO_SIZE {
                    continue;
                }
                let meta = match blobs.put_file(&item.path()) {
                    Ok(meta) => meta,
                    Err(e) => {
                        // 一张读不了不影响其它照片：跳过并计数，最后汇总提示。
                        if scan.first_error.is_none() {
                            scan.first_error = Some(format!("{}：{e}", item.path().display()));
                        }
                        scan.skipped += 1;
                        continue;
                    }
                };
                let hash = match blob::unhex(&meta.hash) {
                    Ok(hash) => hash,
                    Err(e) => {
                        if scan.first_error.is_none() {
                            scan.first_error = Some(format!("{}：{e}", item.path().display()));
                        }
                        scan.skipped += 1;
                        continue;
                    }
                };
                if is_tombstoned(tombstones, &rel, &meta.hash) {
                    let path = item.path();
                    if fs::remove_file(&path).is_ok() || !path.exists() {
                        if let (Some(parent), Some(fname)) =
                            (path.parent(), path.file_name().and_then(|n| n.to_str()))
                        {
                            index_remove_hash(parent, fname);
                        }
                    }
                    purge_thumb_cache(&path);
                    continue;
                }
                entries.push(PhotoEntry {
                    path: rel,
                    size: meta.size,
                    hash,
                });
            }
        }
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    if entries.len() > MAX_PHOTO_ENTRIES {
        return Err(format!(
            "照片数量 {} 超过单次同步上限 {MAX_PHOTO_ENTRIES}",
            entries.len()
        ));
    }
    Ok(scan)
}

/// 把对象库里的照片复制到目标路径：边复制边校验哈希，先落 `.tmp` → fsync → rename。
///
/// 校验失败时删掉临时文件、保留错误现场（坏对象由调用方决定是否清除后重拉），
/// 避免把断电留下的半截对象当成完整照片写进照片目录。
fn copy_atomic(src: &Path, dst: &Path, expect: &[u8; 32]) -> Result<(), String> {
    let parent = dst.parent().ok_or("照片目标路径无父目录")?;
    fs::create_dir_all(parent).map_err(|e| format!("创建照片目录失败：{e}"))?;
    let name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("photo");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(".{name}.{}-{nanos}.tmp", std::process::id()));
    let result = (|| -> Result<(), String> {
        let mut input = File::open(src).map_err(|e| format!("读取照片对象失败：{e}"))?;
        let mut output = File::create(&tmp).map_err(|e| format!("写入照片失败：{e}"))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = input.read(&mut buf).map_err(|e| format!("读取照片对象失败：{e}"))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            output
                .write_all(&buf[..n])
                .map_err(|e| format!("写入照片失败：{e}"))?;
        }
        let actual: [u8; 32] = hasher.finalize().into();
        if actual != *expect {
            return Err(format!(
                "照片对象已损坏：期望 {}，实际 {}（已跳过，下次同步会重拉）",
                &blob::hex(expect)[..12],
                &blob::hex(&actual)[..12]
            ));
        }
        output.sync_all().map_err(|e| format!("同步照片失败：{e}"))?;
        drop(output);
        fs::rename(&tmp, dst).map_err(|e| format!("落盘照片失败：{e}"))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// 同名不同内容时找一个不覆盖本地照片的落盘路径；已有同内容副本则返回 None。
fn alternate_dest(dest: &Path, hash_hex: &str, hash: &[u8; 32]) -> Result<Option<PathBuf>, String> {
    let parent = dest.parent().ok_or("照片目标路径无父目录")?;
    let stem = dest.file_stem().and_then(|s| s.to_str()).unwrap_or("photo");
    let ext = dest.extension().and_then(|s| s.to_str()).unwrap_or("jpg");
    for n in 0..10_000u32 {
        let suffix = if n == 0 {
            format!("-sync-{}", &hash_hex[..8])
        } else {
            format!("-sync-{}-{n}", &hash_hex[..8])
        };
        let candidate = parent.join(format!("{stem}{suffix}.{ext}"));
        if !candidate.exists() {
            return Ok(Some(candidate));
        }
        if sha256_file(&candidate).ok() == Some(*hash) {
            return Ok(None);
        }
    }
    Err("同名照片过多，无法落盘".into())
}

/// 判断相对路径文件名是否为 `alternate_dest` 为处理同名不同内容冲突而生成的派生别名：
/// 形如 `<原名>-sync-<8位hex>.jpg` 或 `<原名>-sync-<8位hex>-<序号>.jpg`。
fn is_sync_alias_file(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(name);
    let Some(idx) = stem.rfind("-sync-") else { return false; };
    let rest = &stem[idx + 6..];
    let is_hex8 = |s: &str| s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit());
    if is_hex8(rest) { return true; }
    if let Some((h, n)) = rest.split_once('-') {
        return is_hex8(h) && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

/// 把对象库中的照片放到照片目录；同名不同内容时另存为 `-sync-<哈希前缀>`，绝不覆盖。
/// 例外：同一位置上的旧内容已带删除墓碑（照片在本机被旋转或重新录入后同步过来），
/// 这时用新内容替换旧文件。
/// 返回是否新写入了文件。
pub fn materialize_blob(
    blobs: &BlobStore,
    photos_root: &Path,
    entry: &PhotoEntry,
    tombstones: &PhotoTombstones,
) -> Result<bool, String> {
    validate_entry(entry)?;
    let hash_hex = blob::hex(&entry.hash);
    if is_tombstoned(tombstones, &entry.path, &hash_hex) {
        return Ok(false);
    }
    if !blobs.has(&hash_hex) {
        return Err(format!("本地缺少照片对象 {}", &hash_hex[..8]));
    }
    let rel = safe_rel_path(&entry.path)?;
    let mut dest = photos_root.join(&rel);
    if dest.is_file() {
        match sha256_file(&dest) {
            Ok(h) if h == entry.hash => {
                // 顺手校准索引：老数据可能只有磁盘文件、索引缺失或仍指向旧 hash。
                index_set_for_dest(&dest, &hash_hex);
                return Ok(false);
            }
            Ok(h) if is_tombstoned(tombstones, &entry.path, &blob::hex(&h)) => {
                copy_atomic(&blobs.path_for(&hash_hex), &dest, &entry.hash)?;
                purge_thumb_cache(&dest);
                index_set_for_dest(&dest, &hash_hex);
                return Ok(true);
            }
            _ => {}
        }
    }
    if dest.exists() {
        match alternate_dest(&dest, &hash_hex, &entry.hash)? {
            Some(path) => dest = path,
            None => return Ok(false),
        }
    }
    copy_atomic(&blobs.path_for(&hash_hex), &dest, &entry.hash)?;
    purge_thumb_cache(&dest);
    index_set_for_dest(&dest, &hash_hex);
    Ok(true)
}

fn fetch_blob_from_peer(
    blobs: &BlobStore,
    conn: &mut Connection,
    entry: &PhotoEntry,
    send_done: bool,
    cancel: Option<&AtomicBool>,
    mut on_bytes: Option<&mut dyn FnMut(u64)>,
) -> Result<(), String> {
    validate_entry(entry)?;
    let hash_hex = blob::hex(&entry.hash);
    if blobs.has(&hash_hex) {
        return Ok(());
    }
    let chunks = entry.size.div_ceil(CHUNK_SIZE as u64);
    if chunks == 0 || chunks > u32::MAX as u64 {
        return Err("照片大小非法".into());
    }
    let mut got = 0u64;
    for index in 0..chunks {
        check_cancel(cancel)?;
        conn.send(&Message::BlobWant {
            hash: entry.hash,
            chunk: index as u32,
        })?;
        let data = loop {
            match conn.recv()? {
                Message::BlobChunk { hash, chunk, data } => {
                    if hash != entry.hash || chunk as u64 != index {
                        return Err("照片分块顺序不符".into());
                    }
                    break data;
                }
                Message::Ping => conn.send(&Message::Pong)?,
                Message::Error { text, .. } => return Err(text),
                _ => return Err("期望 BlobChunk".into()),
            }
        };
        let want = if index + 1 == chunks {
            (entry.size - index * CHUNK_SIZE as u64) as usize
        } else {
            CHUNK_SIZE
        };
        if data.len() != want {
            return Err(format!("照片分块大小非法：{}", entry.path));
        }
        blobs.write_part(&hash_hex, index, &data)?;
        got += data.len() as u64;
        if let Some(cb) = on_bytes.as_deref_mut() {
            cb(got);
        }
    }
    if send_done {
        conn.send(&Message::BlobDone { hash: entry.hash })?;
    }
    let meta = blobs.commit_part(&hash_hex)?;
    if meta.size != entry.size || meta.chunks as u64 != chunks {
        return Err(format!("照片大小与清单不符：{}", entry.path));
    }
    Ok(())
}

/// 一次照片同步的统计：新落盘张数 + 未能同步的张数（单张读不了时汇总提示）。
#[derive(Clone, Debug, Default)]
pub struct PhotoSyncResult {
    pub pulled: usize,
    pub skipped: usize,
    pub first_error: Option<String>,
    /// 服务端自己发出的照片清单张数/字节数（供分块发送时回报真实进度）。
    pub offered: usize,
    pub offered_bytes: u64,
}

/// 服务端：响应客户端照片清单，先发自己的清单，再把客户端有而本地缺的照片拉过来。
pub fn serve_manifest(
    blobs: Option<&BlobStore>,
    photos_root: &Path,
    conn: &mut Connection,
    client_entries: Vec<PhotoEntry>,
    tombstones: &PhotoTombstones,
) -> Result<PhotoSyncResult, String> {
    serve_manifest_inner(blobs, photos_root, conn, client_entries, tombstones, None, None)
}

/// 带真实进度的服务端照片同步：逐张回调 (done, total, bytes_done, bytes_total)。
pub fn serve_manifest_with_progress(
    blobs: Option<&BlobStore>,
    photos_root: &Path,
    conn: &mut Connection,
    client_entries: Vec<PhotoEntry>,
    tombstones: &PhotoTombstones,
    progress: &mut dyn FnMut(u64, u64, u64, u64),
) -> Result<PhotoSyncResult, String> {
    serve_manifest_inner(blobs, photos_root, conn, client_entries, tombstones, None, Some(progress))
}

/// 完整服务端照片同步：支持取消标志 + 进度回调。
pub fn serve_manifest_full(
    blobs: Option<&BlobStore>,
    photos_root: &Path,
    conn: &mut Connection,
    client_entries: Vec<PhotoEntry>,
    tombstones: &PhotoTombstones,
    cancel: Option<&AtomicBool>,
    progress: Option<&mut dyn FnMut(u64, u64, u64, u64)>,
) -> Result<PhotoSyncResult, String> {
    serve_manifest_inner(blobs, photos_root, conn, client_entries, tombstones, cancel, progress)
}

fn serve_manifest_inner(
    blobs: Option<&BlobStore>,
    photos_root: &Path,
    conn: &mut Connection,
    client_entries: Vec<PhotoEntry>,
    tombstones: &PhotoTombstones,
    cancel: Option<&AtomicBool>,
    mut progress: Option<&mut dyn FnMut(u64, u64, u64, u64)>,
) -> Result<PhotoSyncResult, String> {
    check_cancel(cancel)?;
    let mut result = PhotoSyncResult::default();
    let Some(blobs) = blobs else {
        conn.send(&Message::PhotoManifest { entries: Vec::new() })?;
        conn.send(&Message::PhotoPhaseDone)?;
        return Ok(result);
    };
    for entry in &client_entries {
        validate_entry(entry)?;
    }
    check_manifest_frame(&client_entries)?;
    let scan = collect_manifest(photos_root, blobs, tombstones)?;
    result.skipped = scan.skipped;
    result.first_error = scan.first_error;
    let server_entries = scan.entries;
    check_manifest_frame(&server_entries)?;
    result.offered = server_entries.len();
    result.offered_bytes = server_entries.iter().map(|e| e.size).sum();
    conn.send(&Message::PhotoManifest {
        entries: server_entries.clone(),
    })?;
    let mut received = 0usize;
    let total = client_entries.len() as u64;
    let bytes_total: u64 = client_entries.iter().map(|e| e.size).sum();
    let mut bytes_done = 0u64;
    for entry in &client_entries {
        check_cancel(cancel)?;
        let hash_hex = blob::hex(&entry.hash);
        if is_tombstoned(tombstones, &entry.path, &hash_hex) {
            bytes_done += entry.size;
            if let Some(cb) = progress.as_deref_mut() { cb(received as u64, total, bytes_done, bytes_total); }
            continue;
        }
        if server_entries
            .iter()
            .any(|e| e.path == entry.path && e.hash == entry.hash)
        {
            bytes_done += entry.size;
            if let Some(cb) = progress.as_deref_mut() { cb(received as u64, total, bytes_done, bytes_total); }
            continue;
        }
        // 冲突派生别名文件若字节已在本地对象库，不再为别名复制多余本地副本（防止两端别名互抄各多一份重复图）。
        if blobs.has(&hash_hex) && is_sync_alias_file(&entry.path) {
            bytes_done += entry.size;
            if let Some(cb) = progress.as_deref_mut() { cb(received as u64, total, bytes_done, bytes_total); }
            continue;
        }
        // 同内容在本地其它路径已有时不重复走网络下载，但仍需补齐目标路径上的文件（BUG-022）。
        if blobs.has(&hash_hex) {
            if materialize_blob(blobs, photos_root, entry, tombstones)? {
                received += 1;
            }
        } else {
            let base = bytes_done;
            let received_now = received as u64;
            {
                let mut on_bytes = |got: u64| {
                    if let Some(cb) = progress.as_deref_mut() {
                        cb(received_now, total, base + got, bytes_total);
                    }
                };
                fetch_blob_from_peer(blobs, conn, entry, false, cancel, Some(&mut on_bytes))?;
            }
            if materialize_blob(blobs, photos_root, entry, tombstones)? {
                received += 1;
            }
        }
        bytes_done += entry.size;
        if let Some(cb) = progress.as_deref_mut() { cb(received as u64, total, bytes_done, bytes_total); }
    }
    result.pulled = received;
    conn.send(&Message::PhotoPhaseDone)?;
    Ok(result)
}

/// 客户端：发本地照片清单，响应服务端拉取，再拉取并落盘本地缺失的照片。
pub fn client_sync_photos(
    conn: &mut Connection,
    photos_root: &Path,
    blobs: &BlobStore,
    tombstones: &PhotoTombstones,
) -> Result<PhotoSyncResult, String> {
    client_sync_photos_inner(conn, photos_root, blobs, tombstones, None, None)
}

/// 带真实进度的照片同步：逐张回调 (done, total, bytes_done, bytes_total)。
pub fn client_sync_photos_with_progress(
    conn: &mut Connection,
    photos_root: &Path,
    blobs: &BlobStore,
    tombstones: &PhotoTombstones,
    progress: &mut dyn FnMut(u64, u64, u64, u64),
) -> Result<PhotoSyncResult, String> {
    client_sync_photos_inner(conn, photos_root, blobs, tombstones, None, Some(progress))
}

/// 完整客户端照片同步：支持取消标志 + 进度回调。
pub fn client_sync_photos_full(
    conn: &mut Connection,
    photos_root: &Path,
    blobs: &BlobStore,
    tombstones: &PhotoTombstones,
    cancel: Option<&AtomicBool>,
    progress: Option<&mut dyn FnMut(u64, u64, u64, u64)>,
) -> Result<PhotoSyncResult, String> {
    client_sync_photos_inner(conn, photos_root, blobs, tombstones, cancel, progress)
}

fn client_sync_photos_inner(
    conn: &mut Connection,
    photos_root: &Path,
    blobs: &BlobStore,
    tombstones: &PhotoTombstones,
    cancel: Option<&AtomicBool>,
    mut progress: Option<&mut dyn FnMut(u64, u64, u64, u64)>,
) -> Result<PhotoSyncResult, String> {
    check_cancel(cancel)?;
    let mut result = PhotoSyncResult::default();
    let scan = collect_manifest(photos_root, blobs, tombstones)?;
    result.skipped = scan.skipped;
    result.first_error = scan.first_error;
    let local = scan.entries;
    let local_total = local.len() as u64;
    let local_bytes_total: u64 = local.iter().map(|e| e.size).sum();
    check_manifest_frame(&local)?;
    conn.send(&Message::PhotoManifest { entries: local })?;
    let mut remote = Vec::new();
    let mut sent_entries = 0u64;
    let mut sent_bytes = 0u64;
    loop {
        check_cancel(cancel)?;
        match conn.recv()? {
            Message::PhotoManifest { entries } => {
                for entry in &entries {
                    validate_entry(entry)?;
                }
                remote = entries;
            }
            Message::BlobWant { hash, chunk } => {
                let hash_hex = blob::hex(&hash);
                match blobs.read_chunk(&hash_hex, chunk as u64) {
                    Ok(data) => {
                        let len = data.len() as u64;
                        conn.send(&Message::BlobChunk { hash, chunk, data })?;
                        sent_bytes += len;
                        if chunk == 0 { sent_entries += 1; }
                        if let Some(cb) = progress.as_deref_mut() {
                            cb(sent_entries, local_total, sent_bytes, local_bytes_total);
                        }
                    }
                    Err(e) => conn.send(&Message::Error { code: 2, text: e })?,
                }
            }
            Message::PhotoPhaseDone => break,
            Message::Ping => conn.send(&Message::Pong)?,
            Message::Error { text, .. } => return Err(text),
            _ => return Err("照片同步阶段出现意外消息".into()),
        }
    }
    let mut received = 0usize;
    let photo_total = remote.len() as u64;
    let bytes_total: u64 = remote.iter().map(|e| e.size).sum();
    let mut bytes_done = 0u64;
    for entry in &remote {
        check_cancel(cancel)?;
        validate_entry(entry)?;
        let hash_hex = blob::hex(&entry.hash);
        if is_tombstoned(tombstones, &entry.path, &hash_hex) {
            continue;
        }
        // 冲突派生别名且本地对象库已有同字节：不下载也不额外落盘别名副本。
        if blobs.has(&hash_hex) && is_sync_alias_file(&entry.path) {
            bytes_done += entry.size;
            if let Some(cb) = progress.as_deref_mut() { cb(received as u64, photo_total, bytes_done, bytes_total); }
            continue;
        }
        // 本地对象库已有同内容字节时不重复网络下载，但仍要把目标路径补齐，保证目录位置收敛。
        let fetched = !blobs.has(&hash_hex);
        if fetched {
            let base = bytes_done;
            let received_now = received as u64;
            {
                let mut on_bytes = |got: u64| {
                    if let Some(cb) = progress.as_deref_mut() {
                        cb(received_now, photo_total, base + got, bytes_total);
                    }
                };
                fetch_blob_from_peer(blobs, conn, entry, true, cancel, Some(&mut on_bytes))?;
            }
        }
        let materialized = materialize_blob(blobs, photos_root, entry, tombstones)?;
        if fetched || materialized {
            received += 1;
        }
        bytes_done += entry.size;
        if let Some(cb) = progress.as_deref_mut() { cb(received as u64, photo_total, bytes_done, bytes_total); }
    }
    result.pulled = received;
    conn.send(&Message::PhotoPhaseDone)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_rel_path_rejects_traversal_and_absolute() {
        for bad in [
            "",
            "../a.jpg",
            "a/../../b.jpg",
            "/etc/passwd.jpg",
            "C:/x/a.jpg",
            "a\\..\\b.jpg",
            ".thumbs/a.jpg",
            "a/.hidden/b.jpg",
            "a//b.jpg",
            "a/b.",
            "a/b.exe",
        ] {
            let entry = PhotoEntry {
                path: bad.into(),
                size: 10,
                hash: [1; 32],
            };
            assert!(validate_entry(&entry).is_err(), "应拒绝：{bad}");
        }
        let good = PhotoEntry {
            path: "亳州学院/2026-12/1号楼/照片_1.jpg".into(),
            size: 10,
            hash: [1; 32],
        };
        assert!(validate_entry(&good).is_ok());
    }

    #[test]
    fn manifest_skips_thumbnails_and_is_sorted() {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
        fs::create_dir_all(&base).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("photo-manifest-")
            .tempdir_in(base)
            .unwrap();
        let photos = dir.path().join("photos");
        fs::create_dir_all(photos.join("项目/2026-12/楼/.thumbs")).unwrap();
        fs::write(photos.join("项目/2026-12/楼/b.JPG"), b"bbbb").unwrap();
        fs::write(photos.join("项目/2026-12/楼/a.png"), b"aaaa").unwrap();
        fs::write(photos.join("项目/2026-12/楼/.thumbs/a.jpg"), b"thumb").unwrap();
        fs::write(photos.join("项目/2026-12/楼/note.txt"), b"text").unwrap();
        let blobs = BlobStore::new(&dir.path().join("blobs")).unwrap();
        let scan = collect_manifest(&photos, &blobs, &BTreeSet::new()).unwrap();
        assert_eq!(scan.skipped, 0);
        assert_eq!(scan.entries.len(), 2);
        assert!(scan.entries[0].path.ends_with("/a.png"));
        assert!(scan.entries[1].path.ends_with("/b.JPG"));
        assert_eq!(scan.entries[0].size, 4);
    }

    /// 单张照片写不进对象库时只跳过这一张，其余照常进入清单，
    /// 并给出「N 张未能同步」的汇总依据。
    #[test]
    fn manifest_skips_unwritable_photo_and_counts_it() {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
        fs::create_dir_all(&base).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("photo-skip-")
            .tempdir_in(base)
            .unwrap();
        let photos = dir.path().join("photos");
        fs::create_dir_all(&photos).unwrap();
        fs::write(photos.join("a.jpg"), b"a").unwrap();
        fs::write(photos.join("b.jpg"), b"b").unwrap();
        let blobs = BlobStore::new(&dir.path().join("blobs")).unwrap();
        // 让临时对象无法创建：把 .tmp 目录换成同名文件，
        // put_file 的 File::create(tmp) 会失败，模拟对象库写不进去。
        fs::remove_dir_all(blobs.root().join(".tmp")).unwrap();
        fs::write(blobs.root().join(".tmp"), b"blocked").unwrap();
        let scan = collect_manifest(&photos, &blobs, &BTreeSet::new()).unwrap();
        assert_eq!(scan.entries.len(), 0, "写不进对象库时没有照片能进清单");
        assert_eq!(scan.skipped, 2, "每张都要计数，而不是整次失败");
        assert!(scan.first_error.is_some(), "要留下第一条失败原因供汇总提示");
    }

    #[test]
    fn manifest_frame_limit_gives_clear_error() {
        let mut entries = Vec::new();
        for i in 0..30_000 {
            entries.push(PhotoEntry {
                path: format!("项目/2026-12/1号楼/照片_{i}.jpg"),
                size: 100,
                hash: [1; 32],
            });
        }
        let err = check_manifest_frame(&entries).unwrap_err();
        assert!(err.contains("照片清单过大"), "{err}");
        assert!(err.contains("分批"), "{err}");
    }

    /// 坏对象复制到照片目录时要被哈希校验挡住，不能把半截内容写进照片目录。
    #[test]
    fn corrupt_blob_is_not_materialized() {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
        fs::create_dir_all(&base).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("photo-corrupt-")
            .tempdir_in(base)
            .unwrap();
        let blobs = BlobStore::new(&dir.path().join("blobs")).unwrap();
        let meta = blobs.put_bytes(b"correct-photo").unwrap();
        // 直接改写对象内容模拟断电半截对象。
        fs::write(blobs.path_for(&meta.hash), b"corrupt!!").unwrap();
        let dest = dir.path().join("photos/a.jpg");
        let expect = blob::unhex(&meta.hash).unwrap();
        assert!(copy_atomic(&blobs.path_for(&meta.hash), &dest, &expect).is_err());
        assert!(!dest.exists(), "坏对象不能落到照片目录");
    }
}
