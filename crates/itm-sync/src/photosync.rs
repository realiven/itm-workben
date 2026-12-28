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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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
/// 每日巡检本页视频单文件大小上限 1 GiB。
pub const MAX_VIDEO_SIZE: u64 = 1024 * 1024 * 1024;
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

/// 每日巡检本页视频扩展名（仅 mp4/mov）。
pub fn is_video_filename(name: &str) -> bool {
    if name.starts_with('.') {
        return false;
    }
    let ext = Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    matches!(ext.as_str(), "mp4" | "mov")
}

/// 合法的 `daily-YYYY-MM-DD` 目录段（不含第三方依赖的纯格式与月日范围校验）。
pub fn is_daily_owner_segment(seg: &str) -> bool {
    let Some(d) = seg.strip_prefix("daily-") else { return false };
    if d.len() != 10 { return false; }
    let b = d.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || !b.iter().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit()) {
        return false;
    }
    let month: u32 = d[5..7].parse().unwrap_or(0);
    let day: u32 = d[8..10].parse().unwrap_or(0);
    (1..=12).contains(&month) && (1..=31).contains(&day) && day <= match month { 2 => 29, 4 | 6 | 9 | 11 => 30, _ => 31 }
}

/// 相对 photos_root 的路径是否为「每日巡检本页视频」：恰好 4 段，形如 `<项目ID>/<YYYY-MM>/daily-YYYY-MM-DD/<视频>`。
/// 铁壁规则：非每日巡检目录（楼栋/承租目录）下的视频绝不进入同步清单，也拒绝从对端清单落盘。
pub fn is_daily_video_rel_path(rel: &str) -> bool {
    if rel.contains('\\') { return false; }
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() != 4 { return false; }
    if parts.iter().any(|p| p.is_empty() || *p == "." || *p == "..") { return false; }
    is_daily_owner_segment(parts[2]) && is_video_filename(parts[3])
}

/// Windows 保留设备名（按第一个 `.` 前的 stem 去首尾空格/点后大写匹配，含上标 ¹²³ 形式）。
fn is_windows_reserved_segment(part: &str) -> bool {
    let stem = part
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches([' ', '.']);
    let upper = stem.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    matches!(
        upper.strip_prefix("COM").or_else(|| upper.strip_prefix("LPT")),
        Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
    )
}

/// 校验并对齐对端传来的相对路径，拒绝 `..`、绝对路径、隐藏目录、非法字符、
/// 段尾 `.`/空格与 Windows 保留设备名（含 COM¹/LPT² 等上标写法及带扩展名形式）。
pub fn safe_rel_path(rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty() || rel.len() > MAX_PATH_LEN {
        return Err("照片路径为空或过长".into());
    }
    // 反斜杠一律拒绝（与历史行为及 is_daily_video_rel_path 一致，避免路径分隔符歧义）。
    if rel.contains('\\') {
        return Err(format!("照片路径非法：{rel}"));
    }
    let mut out = PathBuf::new();
    for part in rel.split(['/', '\\']) {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.starts_with('.')
            || part.ends_with('.')
            || part.ends_with(' ')
            || is_windows_reserved_segment(part)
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
    let name = Path::new(&entry.path).file_name().and_then(|s| s.to_str()).unwrap_or("");
    let vid = is_video_filename(name);
    let limit = if vid { MAX_VIDEO_SIZE } else { MAX_PHOTO_SIZE };
    if entry.size == 0 || entry.size > limit {
        return Err(format!("照片/视频大小非法：{}", entry.path));
    }
    let rel = safe_rel_path(&entry.path)?;
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    if vid {
        if !is_daily_video_rel_path(&rel_str) {
            return Err(format!("视频文件仅允许位于每日巡检本页目录（daily-日期）：{}", entry.path));
        }
        return Ok(());
    }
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

    /// 不加锁的原子写盘实现：只允许在已持有 `PHOTO_INDEX_LOCK`（或由不加锁内部函数组合）时调用。
    /// 写唯一后缀 `.tmp` → `sync_all` → `fs::rename` 原子替换；失败时保留旧索引、清理自己的 tmp 并返回 Err。
    fn save_unlocked(&self, dir: &Path) -> Result<(), String> {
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
        static INDEX_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = INDEX_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = dir.join(format!(
            "{PHOTO_INDEX_NAME}.{}-{nanos}-{seq}.tmp",
            std::process::id()
        ));
        let write_res = (|| -> Result<(), String> {
            let mut f = File::create(&tmp).map_err(|e| e.to_string())?;
            f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
            drop(f);
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        // Windows 的 std::fs::rename（MoveFileEx REPLACE_EXISTING）本就原子替换已存在目标文件；
        // 绝不再先 remove_file(&path)——rename 失败（如目标被占用）时保留旧索引原样并清理自己的 tmp。
        if let Err(e) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("替换照片索引失败：{e}"));
        }
        Ok(())
    }

    #[cfg(test)]
    fn save(&self, dir: &Path) -> Result<(), String> {
        let _guard = lock_photo_index();
        self.save_unlocked(dir)
    }
}

fn lock_photo_index() -> std::sync::MutexGuard<'static, ()> {
    crate::PHOTO_INDEX_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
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

/// 不加锁的内部读改写实现：调用方必须已持有 `PHOTO_INDEX_LOCK`。
fn index_set_hash_unlocked(dir: &Path, filename: &str, hash_hex: &str) {
    let mut idx = LocalPhotoIndex::load(dir);
    idx.files.insert(filename.to_string(), hash_hex.to_string());
    if let Err(e) = idx.save_unlocked(dir) {
        eprintln!("更新照片索引 {} 失败：{e}", dir.join(PHOTO_INDEX_NAME).display());
    }
}

/// 不加锁的内部读改写实现：调用方必须已持有 `PHOTO_INDEX_LOCK`。
fn index_remove_hash_unlocked(dir: &Path, filename: &str) {
    let mut idx = LocalPhotoIndex::load(dir);
    idx.files.remove(filename);
    if let Err(e) = idx.save_unlocked(dir) {
        eprintln!("更新照片索引 {} 失败：{e}", dir.join(PHOTO_INDEX_NAME).display());
    }
}

/// 带进程级锁的原子「读-改-写」设置索引项（多线程并发写同目录不丢键、不互相覆盖）。
/// 注意：不要在已持有 `PHOTO_INDEX_LOCK` 的临界区内调用本函数。
pub fn index_set_hash(dir: &Path, filename: &str, hash_hex: &str) {
    let _guard = lock_photo_index();
    index_set_hash_unlocked(dir, filename, hash_hex);
}

/// 带进程级锁的原子「读-改-写」删除索引项。
/// 注意：不要在已持有 `PHOTO_INDEX_LOCK` 的临界区内调用本函数。
pub fn index_remove_hash(dir: &Path, filename: &str) {
    let _guard = lock_photo_index();
    index_remove_hash_unlocked(dir, filename);
}

/// 按目标文件路径原子更新其所在目录的 `.photo-index.json`（内部经 `index_set_hash` 加锁一次，无重入）。
pub fn index_set_for_dest(dest: &Path, hash_hex: &str) {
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

/// 本地哈希缓存文件名（位于 photos_root 根、以 `.` 开头，遍历时自动跳过且不参与同步）。
const HASH_CACHE_NAME: &str = ".photo-hash-cache";

type HashCacheMap = std::collections::BTreeMap<String, (String, u64, u128)>;

fn file_mtime_ns(meta: &fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// 读取 `路径 -> (hash_hex, size, mtime_ns)` 缓存（损坏行自动忽略，回退重算哈希）。
fn load_hash_cache(photos_root: &Path) -> HashCacheMap {
    let mut out = HashCacheMap::new();
    let Ok(text) = fs::read_to_string(photos_root.join(HASH_CACHE_NAME)) else { return out };
    for line in text.lines() {
        let mut parts = line.splitn(4, '\t');
        let (Some(hash), Some(size), Some(mt), Some(rel)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else { continue };
        if hash.len() != 64 || rel.is_empty() || rel.contains(['\n', '\r', '\0']) { continue; }
        let (Ok(size), Ok(mt)) = (size.parse::<u64>(), mt.parse::<u128>()) else { continue };
        if mt == 0 { continue; }
        out.insert(rel.to_string(), (hash.to_string(), size, mt));
    }
    out
}

fn save_hash_cache(photos_root: &Path, map: &HashCacheMap) -> Result<(), String> {
    let mut text = String::with_capacity(map.len() * 120);
    for (rel, (hash, size, mt)) in map {
        if rel.contains(['\n', '\r', '\t']) { continue; }
        text.push_str(&format!("{hash}\t{size}\t{mt}\t{rel}\n"));
    }
    let path = photos_root.join(HASH_CACHE_NAME);
    let tmp = photos_root.join(format!("{HASH_CACHE_NAME}.tmp"));
    {
        let mut f = File::create(&tmp).map_err(|e| e.to_string())?;
        f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
    }
    fs::rename(&tmp, &path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}

/// 判断元数据是否为符号链接或重解析点（Windows junction 的 `is_symlink()` 为 false，
/// 必须额外检查 `FILE_ATTRIBUTE_REPARSE_POINT = 0x0400` 属性位）。
fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// 检查 `target` 位于 `photos_root` 内的已存在祖先目录链均无 symlink/reparse，且真实路径不越出 `photos_root`。
fn ensure_ancestors_safe(photos_root: &Path, target: &Path) -> Result<(), String> {
    if target == photos_root || !target.starts_with(photos_root) {
        return Err(format!("照片目标路径不在照片根目录内：{}", target.display()));
    }
    // 逐级向上（不含 photos_root 本身）检查每个已存在的中间目录：不允许是 symlink / junction / reparse。
    let mut cur = target.parent();
    while let Some(dir) = cur {
        if dir == photos_root || !dir.starts_with(photos_root) {
            break;
        }
        match fs::symlink_metadata(dir) {
            Ok(md) => {
                if is_symlink_or_reparse(&md) {
                    return Err(format!(
                        "照片父目录含符号链接或目录联接（reparse point），拒绝越界访问：{}",
                        dir.display()
                    ));
                }
                if !md.is_dir() {
                    return Err(format!("照片父路径不是目录：{}", dir.display()));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("检查照片父目录失败 {}：{e}", dir.display())),
        }
        cur = dir.parent();
    }
    // 兜底真实路径核对：已存在的最近祖先 canonicalize 后必须仍位于 canonicalize(photos_root) 之下。
    if let Ok(canon_root) = fs::canonicalize(photos_root) {
        let mut anc = target.parent();
        while let Some(dir) = anc {
            if fs::symlink_metadata(dir).is_ok() {
                let canon_dir = fs::canonicalize(dir)
                    .map_err(|e| format!("解析照片父目录真实路径失败：{e}"))?;
                if !canon_dir.starts_with(&canon_root) {
                    return Err(format!(
                        "照片目标目录真实路径越出照片根目录：{}",
                        target.display()
                    ));
                }
                break;
            }
            anc = dir.parent();
        }
    }
    Ok(())
}

/// 落盘覆盖/物理删除前的安全检查：祖先目录链无 reparse/symlink，且目标本身不是 symlink/reparse。
fn ensure_safe_write_target(photos_root: &Path, target: &Path) -> Result<(), String> {
    ensure_ancestors_safe(photos_root, target)?;
    if let Ok(md) = fs::symlink_metadata(target) {
        if is_symlink_or_reparse(&md) {
            return Err(format!(
                "目标路径本身是符号链接或重解析点，拒绝覆盖/删除：{}",
                target.display()
            ));
        }
    }
    Ok(())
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
    // 哈希缓存：文件大小 + mtime 未变且对象库中该 blob 仍在时，直接复用哈希，
    // 避免每次同步都把几百 MB 旧照片重新读盘算 SHA-256（改一条文字也卡照片阶段几秒）。
    let prev_cache = load_hash_cache(photos_root);
    let mut next_cache: HashCacheMap = HashCacheMap::new();
    // 递归遍历但不跟随目录符号链接/junction/reparse；跳过 .thumbs/.tmp 等隐藏目录与文件。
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
            let path = item.path();
            // 用 symlink_metadata 配合 reparse 属性判断：junction 的 DirEntry::file_type().is_dir() 为 true，
            // 若只看 file_type 会递归扫进 junction 指向的外部目录。
            let Ok(md) = fs::symlink_metadata(&path) else { continue };
            if is_symlink_or_reparse(&md) {
                continue;
            }
            let ft = md.file_type();
            let rel = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}/{name}")
            };
            if ft.is_dir() {
                if rel.len() <= MAX_PATH_LEN {
                    stack.push((item.path(), rel));
                }
            } else if ft.is_file() && (is_photo_name(name) || (is_video_filename(name) && is_daily_video_rel_path(&rel))) {
                if rel.len() > MAX_PATH_LEN {
                    continue;
                }
                if let Err(e) = safe_rel_path(&rel) {
                    if scan.first_error.is_none() {
                        scan.first_error = Some(format!("{}：{e}", path.display()));
                    }
                    scan.skipped += 1;
                    continue;
                }
                let fs_size = md.len();
                let size_limit = if is_video_filename(name) { MAX_VIDEO_SIZE } else { MAX_PHOTO_SIZE };
                if fs_size == 0 || fs_size > size_limit {
                    continue;
                }
                let mtime_ns = file_mtime_ns(&md);
                let cached_hit = if mtime_ns > 0 {
                    prev_cache.get(&rel).and_then(|(h, s, mt)| {
                        if *s == fs_size && *mt == mtime_ns && blobs.has(h) {
                            Some(h.clone())
                        } else {
                            None
                        }
                    })
                } else {
                    None
                };
                let (hash_hex, entry_size, hash_bytes) = match cached_hit {
                    Some(h) => match blob::unhex(&h) {
                        Ok(hb) => (h, fs_size, hb),
                        Err(_) => match blobs.put_file(&path) {
                            Ok(m) => match blob::unhex(&m.hash) {
                                Ok(hb) => (m.hash, m.size, hb),
                                Err(e) => {
                                    if scan.first_error.is_none() { scan.first_error = Some(e); }
                                    scan.skipped += 1;
                                    continue;
                                }
                            },
                            Err(e) => {
                                if scan.first_error.is_none() { scan.first_error = Some(format!("{}：{e}", item.path().display())); }
                                scan.skipped += 1;
                                continue;
                            }
                        },
                    },
                    None => match blobs.put_file(&path) {
                        Ok(meta) => match blob::unhex(&meta.hash) {
                            Ok(hb) => (meta.hash, meta.size, hb),
                            Err(e) => {
                                if scan.first_error.is_none() { scan.first_error = Some(e); }
                                scan.skipped += 1;
                                continue;
                            }
                        },
                        Err(e) => {
                            // 一张读不了不影响其它照片：跳过并计数，最后汇总提示。
                            if scan.first_error.is_none() {
                                scan.first_error = Some(format!("{}：{e}", path.display()));
                            }
                            scan.skipped += 1;
                            continue;
                        }
                    },
                };
                if is_tombstoned(tombstones, &rel, &hash_hex) {
                    // 墓碑物理删除前必须确认路径链无 junction/symlink 且目标本身不是链接：
                    // 宁可拒删，也绝不顺着 junction 删到外部真实文件。
                    if ensure_safe_write_target(photos_root, &path).is_ok() {
                        if fs::remove_file(&path).is_ok() || !path.exists() {
                            if let (Some(parent), Some(fname)) =
                                (path.parent(), path.file_name().and_then(|n| n.to_str()))
                            {
                                index_remove_hash(parent, fname);
                            }
                            purge_thumb_cache(&path);
                        }
                    }
                    continue;
                }
                if mtime_ns > 0 {
                    next_cache.insert(rel.clone(), (hash_hex, entry_size, mtime_ns));
                }
                entries.push(PhotoEntry {
                    path: rel,
                    size: entry_size,
                    hash: hash_bytes,
                });
            }
        }
    }
    if next_cache != prev_cache {
        // 缓存只是加速层：写失败不影响本次同步结果，下次再试。
        let _ = save_hash_cache(photos_root, &next_cache);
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
    static COPY_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = COPY_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{name}.{}-{nanos}-{seq}.tmp", std::process::id()));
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

/// 把内容哈希不符的坏对象从对象库隔离/移除，确保后续 `blobs.has` 返回 false、能从对端重新拉取。
fn quarantine_blob(blobs: &BlobStore, hash_hex: &str) {
    let path = blobs.path_for(hash_hex);
    if !path.exists() {
        return;
    }
    if fs::remove_file(&path).is_ok() {
        return;
    }
    // 直接删除失败（如占用）时退而改名隔离，同样让 `path_for(hash)` 不再指向该坏文件。
    let isolated = path.with_file_name(format!("{hash_hex}.bin.corrupt"));
    let _ = fs::remove_file(&isolated);
    let _ = fs::rename(&path, &isolated);
}

/// 从对象库复制到照片目录；若失败原因是对象库中该 blob 本身内容哈希损坏，先隔离坏 blob 再返回 Err。
fn copy_blob_to_dest(
    blobs: &BlobStore,
    photos_root: &Path,
    hash_hex: &str,
    dst: &Path,
    expect: &[u8; 32],
) -> Result<(), String> {
    ensure_safe_write_target(photos_root, dst)?;
    let src = blobs.path_for(hash_hex);
    match copy_atomic(&src, dst, expect) {
        Ok(()) => Ok(()),
        Err(e) => {
            // 只有确认 blob 库内对象内容与 hash 不符（或已丢失）时才清除隔离，
            // 避免把「目标目录写不进去」误当成「对象坏」而删掉好对象。
            if blobs.verify(hash_hex).ok() != Some(true) {
                quarantine_blob(blobs, hash_hex);
            }
            Err(e)
        }
    }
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
        // 用 symlink_metadata 判断存在性：悬空 symlink 也视为占用该名，不往链接上写。
        if fs::symlink_metadata(&candidate).is_err() {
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
    // 落盘/覆盖前先校验父目录链无 junction/reparse、目标本身不是 symlink，拒绝写穿到 photos_root 外。
    ensure_safe_write_target(photos_root, &dest)?;
    if dest.is_file() {
        match sha256_file(&dest) {
            Ok(h) if h == entry.hash => {
                // 顺手校准索引：老数据可能只有磁盘文件、索引缺失或仍指向旧 hash。
                index_set_for_dest(&dest, &hash_hex);
                return Ok(false);
            }
            Ok(h) if is_tombstoned(tombstones, &entry.path, &blob::hex(&h)) => {
                copy_blob_to_dest(blobs, photos_root, &hash_hex, &dest, &entry.hash)?;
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
    ensure_safe_write_target(photos_root, &dest)?;
    copy_blob_to_dest(blobs, photos_root, &hash_hex, &dest, &entry.hash)?;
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
    // 每次下载使用独立会话临时文件 `{hash}.{session}.part` 并在退出时自清：
    // 多会话并发拉同一 hash 时互不抢文件、不残留半截 `.part` 污染后续写入。
    static FETCH_SESSION_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let session = format!(
        "p{}-{}",
        std::process::id(),
        FETCH_SESSION_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    struct PartCleanup<'a> {
        blobs: &'a BlobStore,
        session: &'a str,
        hash_hex: &'a str,
    }
    impl Drop for PartCleanup<'_> {
        fn drop(&mut self) {
            self.blobs.discard_part_in(self.session, self.hash_hex);
        }
    }
    let _cleanup = PartCleanup { blobs, session: &session, hash_hex: &hash_hex };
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
        blobs.write_part_in(&session, &hash_hex, index, &data)?;
        got += data.len() as u64;
        if let Some(cb) = on_bytes.as_deref_mut() {
            cb(got);
        }
    }
    if send_done {
        conn.send(&Message::BlobDone { hash: entry.hash })?;
    }
    let meta = blobs.commit_part_in(&session, &hash_hex)?;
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
    /// 服务端自己发出的照片清单张数/字节数（保留兼容字段，不再作为进度分母）。
    pub offered: usize,
    pub offered_bytes: u64,
    /// 本次本端经网络实际拉取的照片内容数（按内容哈希去重）与字节数。
    pub net_pulled_count: u64,
    pub net_pulled_bytes: u64,
    /// 本次本端经网络实际发给对方完整照片的内容数（按哈希去重）与实际已发字节数。
    /// 修复「把上千张照片发给对方，总结却只统计本机拉取导致报 0 张/数据已是最新」。
    pub sent_count: u64,
    pub sent_bytes: u64,
}

/// 记录单张照片本地落盘/materialize 失败：计入 `skipped` 与首条错误原因，不中止整批。
/// 调用前提：该条目的网络分块已全部读完（或本就无需网络读取），协议帧边界保持同步；
/// 用户取消（`check_cancel`）与网络读取/帧错误仍在各自位置用 `?` 立即中止会话。
fn record_photo_skip(result: &mut PhotoSyncResult, entry: &PhotoEntry, err: String) {
    result.skipped += 1;
    if result.first_error.is_none() {
        result.first_error = Some(format!("{}：{err}", entry.path));
    }
}

/// 服务端视角：某条客户端清单项是否必须从客户端走网络拉取字节。
/// 与 serve_manifest_inner 循环内进入 fetch 分支的条件保持完全一致。
fn server_entry_needs_fetch(
    blobs: &BlobStore,
    tombstones: &PhotoTombstones,
    entry: &PhotoEntry,
    server_entries: &[PhotoEntry],
) -> bool {
    let hash_hex = blob::hex(&entry.hash);
    if is_tombstoned(tombstones, &entry.path, &hash_hex) {
        return false;
    }
    if server_entries.iter().any(|e| e.path == entry.path && e.hash == entry.hash) {
        return false;
    }
    !blobs.has(&hash_hex)
}

/// 客户端视角：某条远端清单项是否必须从对端走网络拉取字节。
fn client_entry_needs_fetch(blobs: &BlobStore, tombstones: &PhotoTombstones, entry: &PhotoEntry) -> bool {
    let hash_hex = blob::hex(&entry.hash);
    !is_tombstoned(tombstones, &entry.path, &hash_hex) && !blobs.has(&hash_hex)
}

/// 按内容哈希去重汇总差集的照片张数与字节数（同内容不同路径只走一次网络）。
fn unique_hash_totals<'a>(entries: impl Iterator<Item = &'a PhotoEntry>) -> (u64, u64) {
    let mut seen = std::collections::BTreeSet::new();
    let mut count = 0u64;
    let mut bytes = 0u64;
    for e in entries {
        if seen.insert(e.hash) {
            count += 1;
            bytes += e.size;
        }
    }
    (count, bytes)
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
    let mut wrapped = |_: &str, d: u64, t: u64, bd: u64, bt: u64| progress(d, t, bd, bt);
    serve_manifest_inner(blobs, photos_root, conn, client_entries, tombstones, None, Some(&mut wrapped))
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
    match progress {
        Some(cb) => {
            let mut wrapped = |_: &str, d: u64, t: u64, bd: u64, bt: u64| cb(d, t, bd, bt);
            serve_manifest_inner(blobs, photos_root, conn, client_entries, tombstones, cancel, Some(&mut wrapped))
        }
        None => serve_manifest_inner(blobs, photos_root, conn, client_entries, tombstones, cancel, None),
    }
}

/// 带阶段名的服务端照片同步（"同步照片" 走网络 / "照片收尾" 本地核对落盘）；仅进程内回调，不跨网络传输。
pub fn serve_manifest_phased_full(
    blobs: Option<&BlobStore>,
    photos_root: &Path,
    conn: &mut Connection,
    client_entries: Vec<PhotoEntry>,
    tombstones: &PhotoTombstones,
    cancel: Option<&AtomicBool>,
    progress: Option<&mut dyn FnMut(&str, u64, u64, u64, u64)>,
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
    mut progress: Option<&mut dyn FnMut(&str, u64, u64, u64, u64)>,
) -> Result<PhotoSyncResult, String> {
    check_cancel(cancel)?;
    let mut result = PhotoSyncResult::default();
    let Some(blobs) = blobs else {
        conn.send(&Message::PhotoManifest { entries: Vec::new() })?;
        conn.send(&Message::PhotoPhaseDone)?;
        return Ok(result);
    };
    // 单条客户端清单路径非法（Windows 保留名、尾点/空格等）只跳过该条，不让一条坏路径卡死整批；
    // 过滤后再算拉取差集与进度分母，保证网络行为与分母口径完全一致。
    let mut valid_client_entries: Vec<PhotoEntry> = Vec::with_capacity(client_entries.len());
    let mut invalid_client_count = 0usize;
    let mut invalid_client_first_error: Option<String> = None;
    for entry in &client_entries {
        match validate_entry(entry) {
            Ok(()) => valid_client_entries.push(entry.clone()),
            Err(e) => {
                invalid_client_count += 1;
                if invalid_client_first_error.is_none() {
                    invalid_client_first_error = Some(format!("{}：{e}", entry.path));
                }
            }
        }
    }
    check_manifest_frame(&client_entries)?;
    let scan = collect_manifest(photos_root, blobs, tombstones)?;
    result.skipped = scan.skipped + invalid_client_count;
    result.first_error = scan.first_error.or(invalid_client_first_error);
    let server_entries = scan.entries;
    check_manifest_frame(&server_entries)?;
    result.offered = server_entries.len();
    result.offered_bytes = server_entries.iter().map(|e| e.size).sum();
    conn.send(&Message::PhotoManifest {
        entries: server_entries.clone(),
    })?;
    let mut received = 0usize;
    // 进度分母只统计本次真正需要经网络从客户端拉取的照片（按内容哈希去重）；
    // 本地已存在直接跳过 / 本地补目录文件的字节一律不计入「已传输字节」。
    let (need_count, need_bytes_total) = unique_hash_totals(
        valid_client_entries
            .iter()
            .filter(|e| server_entry_needs_fetch(blobs, tombstones, e, &server_entries)),
    );
    let mut net_done_hashes = std::collections::BTreeSet::new();
    let mut net_bytes_done = 0u64;
    // 本地补目录项先暂存，待网络差集拉取全部完成后统一核对落盘，避免阶段名在网络与本地之间来回跳。
    let mut deferred_local: Vec<&PhotoEntry> = Vec::new();
    for entry in &valid_client_entries {
        check_cancel(cancel)?;
        let hash_hex = blob::hex(&entry.hash);
        if is_tombstoned(tombstones, &entry.path, &hash_hex) {
            continue;
        }
        if server_entries
            .iter()
            .any(|e| e.path == entry.path && e.hash == entry.hash)
        {
            continue;
        }
        // 冲突派生别名文件若字节已在本地对象库，不再为别名复制多余本地副本（防止两端别名互抄各多一份重复图）。
        if blobs.has(&hash_hex) && is_sync_alias_file(&entry.path) {
            continue;
        }
        // 同内容在本地其它路径已有时不重复走网络下载，但仍需补齐目标路径上的文件（BUG-022）。
        if blobs.has(&hash_hex) {
            deferred_local.push(entry);
        } else {
            let base = net_bytes_done;
            let done_now = net_done_hashes.len() as u64;
            {
                let mut on_bytes = |got: u64| {
                    if need_count > 0 {
                        if let Some(cb) = progress.as_deref_mut() {
                            cb("同步照片", done_now, need_count, base + got, need_bytes_total);
                        }
                    }
                };
                fetch_blob_from_peer(blobs, conn, entry, false, cancel, Some(&mut on_bytes))?;
            }
            if net_done_hashes.insert(entry.hash) {
                net_bytes_done += entry.size;
            }
            match materialize_blob(blobs, photos_root, entry, tombstones) {
                Ok(true) => received += 1,
                Ok(false) => {}
                Err(e) => record_photo_skip(&mut result, entry, e),
            }
            if need_count > 0 {
                if let Some(cb) = progress.as_deref_mut() {
                    cb("同步照片", net_done_hashes.len() as u64, need_count, net_bytes_done, need_bytes_total);
                }
            }
        }
    }
    let local_total = deferred_local.len() as u64;
    for (i, entry) in deferred_local.into_iter().enumerate() {
        check_cancel(cancel)?;
        match materialize_blob(blobs, photos_root, entry, tombstones) {
            Ok(true) => received += 1,
            Ok(false) => {}
            Err(e) => record_photo_skip(&mut result, entry, e),
        }
        if local_total > 0 {
            if let Some(cb) = progress.as_deref_mut() {
                cb("照片收尾", (i + 1) as u64, local_total, 0, 0);
            }
        }
    }
    result.pulled = received;
    result.net_pulled_count = net_done_hashes.len() as u64;
    result.net_pulled_bytes = net_bytes_done;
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
    let mut wrapped = |_: &str, d: u64, t: u64, bd: u64, bt: u64| progress(d, t, bd, bt);
    client_sync_photos_inner(conn, photos_root, blobs, tombstones, None, Some(&mut wrapped))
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
    match progress {
        Some(cb) => {
            let mut wrapped = |_: &str, d: u64, t: u64, bd: u64, bt: u64| cb(d, t, bd, bt);
            client_sync_photos_inner(conn, photos_root, blobs, tombstones, cancel, Some(&mut wrapped))
        }
        None => client_sync_photos_inner(conn, photos_root, blobs, tombstones, cancel, None),
    }
}

/// 带阶段名的客户端照片同步（"同步照片" / "照片收尾"）；仅进程内回调，不改变网络协议。
pub fn client_sync_photos_phased_full(
    conn: &mut Connection,
    photos_root: &Path,
    blobs: &BlobStore,
    tombstones: &PhotoTombstones,
    cancel: Option<&AtomicBool>,
    progress: Option<&mut dyn FnMut(&str, u64, u64, u64, u64)>,
) -> Result<PhotoSyncResult, String> {
    client_sync_photos_inner(conn, photos_root, blobs, tombstones, cancel, progress)
}

fn client_sync_photos_inner(
    conn: &mut Connection,
    photos_root: &Path,
    blobs: &BlobStore,
    tombstones: &PhotoTombstones,
    cancel: Option<&AtomicBool>,
    mut progress: Option<&mut dyn FnMut(&str, u64, u64, u64, u64)>,
) -> Result<PhotoSyncResult, String> {
    check_cancel(cancel)?;
    let mut result = PhotoSyncResult::default();
    let scan = collect_manifest(photos_root, blobs, tombstones)?;
    result.skipped = scan.skipped;
    result.first_error = scan.first_error;
    let local = scan.entries;
    // local 内容哈希 -> 字节大小（响应对方 BlobWant 时给出真实单张大小）
    let local_size_by_hash: std::collections::BTreeMap<[u8; 32], u64> =
        local.iter().map(|e| (e.hash, e.size)).collect();
    check_manifest_frame(&local)?;
    conn.send(&Message::PhotoManifest { entries: local })?;
    let mut remote: Vec<PhotoEntry> = Vec::new();
    let mut need_pull_count = 0u64;
    let mut need_pull_bytes_total = 0u64;
    // 对方（服务端）主动向本端索要的照片：只按对方实际发来的 BlobWant 统计，绝不用本地全部照片当分母。
    let mut wanted_hashes: std::collections::BTreeMap<[u8; 32], u64> = std::collections::BTreeMap::new();
    let mut sent_per_hash: std::collections::BTreeMap<[u8; 32], u64> = std::collections::BTreeMap::new();
    let mut sent_done_hashes = std::collections::BTreeSet::new();
    let mut sent_real_bytes = 0u64;
    loop {
        check_cancel(cancel)?;
        match conn.recv()? {
            Message::PhotoManifest { entries } => {
                // 远端清单中单条非法路径只跳过并计入 skipped，不中止整个照片会话；
                // 过滤后再算待拉分母，避免跳过的条目留在分母里造成进度永远不满。
                let mut valid_remote: Vec<PhotoEntry> = Vec::with_capacity(entries.len());
                for entry in &entries {
                    if let Err(e) = validate_entry(entry) {
                        record_photo_skip(&mut result, entry, e);
                    } else {
                        valid_remote.push(entry.clone());
                    }
                }
                let (nc, nb) = unique_hash_totals(
                    valid_remote
                        .iter()
                        .filter(|e| client_entry_needs_fetch(blobs, tombstones, e)),
                );
                need_pull_count = nc;
                need_pull_bytes_total = nb;
                remote = valid_remote;
            }
            Message::BlobWant { hash, chunk } => {
                let hash_hex = blob::hex(&hash);
                match blobs.read_chunk(&hash_hex, chunk as u64) {
                    Ok(data) => {
                        let len = data.len() as u64;
                        conn.send(&Message::BlobChunk { hash, chunk, data })?;
                        let sz = local_size_by_hash.get(&hash).copied().unwrap_or(len);
                        let entry_sz = *wanted_hashes.entry(hash).or_insert(sz);
                        sent_real_bytes += len;
                        let cur = sent_per_hash.entry(hash).or_insert(0);
                        *cur += len;
                        if entry_sz > 0 && *cur >= entry_sz {
                            sent_done_hashes.insert(hash);
                        }
                        if let Some(cb) = progress.as_deref_mut() {
                            let wanted_bytes_sum: u64 = wanted_hashes.values().sum();
                            cb(
                                "照片发送",
                                sent_done_hashes.len() as u64,
                                wanted_hashes.len() as u64 + need_pull_count,
                                sent_real_bytes,
                                wanted_bytes_sum + need_pull_bytes_total,
                            );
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
    // 前半段发送已收尾，分母合并「已确定的对方索要量 + 本地拉取差集」，全程固定不再变化。
    let wanted_total_count_final = wanted_hashes.len() as u64;
    let wanted_bytes_total_final: u64 = wanted_hashes.values().sum();
    let grand_total_count = wanted_total_count_final + need_pull_count;
    let grand_bytes_total = wanted_bytes_total_final + need_pull_bytes_total;
    let sent_real_bytes_final = sent_real_bytes;
    let sent_done_final = sent_done_hashes.len() as u64;

    let mut received = 0usize;
    let mut pull_done_hashes = std::collections::BTreeSet::new();
    let mut pull_bytes_done = 0u64;
    // 先集中做完所有需要走网络拉取的条目（回调「同步照片」），再统一处理本地对象库已有字节的核对落盘，
    // 保证阶段单调推进不回跳；每个条目的 fetched 判定仍在按原顺序遍历到它时实时查 blobs.has，落盘结果与原逻辑一致。
    let mut deferred_local: Vec<&PhotoEntry> = Vec::new();
    for entry in &remote {
        check_cancel(cancel)?;
        let hash_hex = blob::hex(&entry.hash);
        if is_tombstoned(tombstones, &entry.path, &hash_hex) {
            continue;
        }
        // 冲突派生别名且本地对象库已有同字节：不下载也不额外落盘别名副本。
        if blobs.has(&hash_hex) && is_sync_alias_file(&entry.path) {
            continue;
        }
        // 本地对象库已有同内容字节时不重复网络下载，延后到收尾阶段统一补齐目标路径。
        if blobs.has(&hash_hex) {
            deferred_local.push(entry);
            continue;
        }
        let base = pull_bytes_done;
        let pull_done_now = pull_done_hashes.len() as u64;
        {
            let mut on_bytes = |got: u64| {
                if grand_total_count > 0 {
                    if let Some(cb) = progress.as_deref_mut() {
                        cb("同步照片", sent_done_final + pull_done_now, grand_total_count,
                           sent_real_bytes_final + base + got, grand_bytes_total);
                    }
                }
            };
            fetch_blob_from_peer(blobs, conn, entry, true, cancel, Some(&mut on_bytes))?;
        }
        match materialize_blob(blobs, photos_root, entry, tombstones) {
            Ok(_) => {
                // 原口径：经网络拉取成功的条目计入 pulled（无论目标位置是否新写）。
                received += 1;
                if pull_done_hashes.insert(entry.hash) {
                    pull_bytes_done += entry.size;
                }
            }
            Err(e) => record_photo_skip(&mut result, entry, e),
        }
        if grand_total_count > 0 {
            if let Some(cb) = progress.as_deref_mut() {
                cb("同步照片", sent_done_final + pull_done_hashes.len() as u64, grand_total_count,
                   sent_real_bytes_final + pull_bytes_done, grand_bytes_total);
            }
        }
    }
    let local_total = deferred_local.len() as u64;
    for (i, entry) in deferred_local.into_iter().enumerate() {
        check_cancel(cancel)?;
        match materialize_blob(blobs, photos_root, entry, tombstones) {
            Ok(true) => received += 1,
            Ok(false) => {}
            Err(e) => record_photo_skip(&mut result, entry, e),
        }
        if local_total > 0 {
            if let Some(cb) = progress.as_deref_mut() {
                cb("照片收尾", (i + 1) as u64, local_total, 0, 0);
            }
        }
    }
    result.pulled = received;
    result.net_pulled_count = pull_done_hashes.len() as u64;
    result.net_pulled_bytes = pull_bytes_done;
    result.sent_count = sent_done_final;
    result.sent_bytes = sent_real_bytes;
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

    /// 索引 rename 失败（预置同名目录挡住目标路径）时必须返回 Err、旧目标原样保留、自己的 tmp 被清理。
    #[test]
    fn photo_index_save_failure_preserves_existing_target_and_cleans_tmp() {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
        fs::create_dir_all(&base).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("photo-index-save-fail-")
            .tempdir_in(base)
            .unwrap();
        let root = dir.path();
        // 先正常写一份索引，验证覆盖已有索引走原子 rename。
        let mut idx = LocalPhotoIndex::default();
        idx.files.insert("a.jpg".into(), "hash-a".into());
        idx.save(root).unwrap();
        let old_bytes = fs::read(root.join(PHOTO_INDEX_NAME)).unwrap();
        assert!(String::from_utf8_lossy(&old_bytes).contains("hash-a"));

        // 预置同名目录作为「目标被占用/无法替换」的确定性场景（文件 rename 到目录上跨平台必失败）。
        let blocked_dir = root.join("blocked");
        fs::create_dir_all(blocked_dir.join(PHOTO_INDEX_NAME)).unwrap();
        fs::write(blocked_dir.join(PHOTO_INDEX_NAME).join("keep.txt"), b"sentinel").unwrap();
        assert!(idx.save(&blocked_dir).is_err(), "rename 到同名目录必须返回 Err");
        assert_eq!(
            fs::read(blocked_dir.join(PHOTO_INDEX_NAME).join("keep.txt")).unwrap(),
            b"sentinel",
            "失败时原目标目录/内容不得被删"
        );
        let leftovers: Vec<_> = fs::read_dir(&blocked_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "失败后不得残留索引 .tmp：{leftovers:?}");
    }
}
