//! 照片内容寻址：内容按 SHA-256 存 blobs/，目录内用文件名索引映射到哈希。
//!
//! 分层约定：
//! - `store_photo`：底层内容寻址原样写入（供测试与底层兼容路径使用）。
//! - `store_photo_upload`：工作台录入上传入口——先按拍板把像素一次性处理成正立竖版并打像素内标记，
//!   同名不同内容自动加序号不覆盖旧照片，失败如实返回 Err。
//! - `replace_photo_bytes`：手动旋转等场景覆盖指定文件名像素并刷新索引与缩略图缓存。
//! - 展示/导出层通过 JPEG 内的 `ITM_PORTRAIT_V1` 标记识别「已处理像素」不再二次自动旋转（手动旋转不被扭回）。
//!
//! 并发与一致性纪律：
//! - 所有对 `.photo-index.json` 的「读 → 改 BTreeMap → 写回」临界区统一持有 `itm_sync::PHOTO_INDEX_LOCK`，
//!   锁内只允许调用 `PhotoIndex::load` / `save_unlocked` / `write_file_atomic`（它们均不再加该锁，严禁同锁重入）。
//! - 锁顺序固定为 `request_lock` → `ds` → `PHOTO_INDEX_LOCK`：任何 `before_write`（撤墓碑）钩子都在不持有索引锁时执行，
//!   钩子内部只短暂借 `ds` 操作数据库；绝不在持有 `PHOTO_INDEX_LOCK` 时去抢 `ds`。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

const INDEX_NAME: &str = ".photo-index.json";
/// 与 itm-docs 中约定的 JPEG COM 标记内容一致（标识像素已处理为正立方向）。
pub const PROCESSED_TAG: &[u8] = b"ITM_PORTRAIT_V1";

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn lock_photo_index() -> std::sync::MutexGuard<'static, ()> {
    itm_sync::PHOTO_INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PhotoIndex {
    /// 文件名 -> 内容哈希（SHA-256 hex）。
    pub files: BTreeMap<String, String>,
}

/// `.photo-index.json` 读取缓存：键为索引文件完整路径，值为 (mtime_ns, len, 解析结果)。
/// 同一目录每次读照片/去重/旋转/删除都会读索引，缓存后不再每读一张照片就重解析一次整个 JSON。
/// 以索引文件自身的 mtime+len 校验，外部（同步/导入/测试）改动索引立即自动失效。
const PHOTO_INDEX_CACHE_LIMIT: usize = 256;
static PHOTO_INDEX_CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, (u128, u64, std::sync::Arc<PhotoIndex>)>>> =
    std::sync::OnceLock::new();

fn index_sig(path: &Path) -> Option<(u128, u64)> {
    let m = std::fs::metadata(path).ok()?;
    if !m.is_file() {
        return None;
    }
    let len = m.len();
    let ns = m.modified().ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some((ns, len))
}

impl PhotoIndex {
    /// 共享 Arc 版本：命中缓存只递增引用计数，不克隆整个目录的 BTreeMap 索引（大目录月速览读取提速显著）。
    pub fn load_arc(dir: &Path) -> std::sync::Arc<PhotoIndex> {
        let path = dir.join(INDEX_NAME);
        let sig_before = index_sig(&path);
        let cache = PHOTO_INDEX_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
        if let Some((ns, len)) = sig_before {
            if let Ok(g) = cache.lock() {
                if let Some((cns, clen, idx)) = g.get(&path) {
                    if *cns == ns && *clen == len {
                        return idx.clone();
                    }
                }
            }
        }
        let loaded: PhotoIndex = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<PhotoIndex>(&s).ok())
            .unwrap_or_default();
        let arc = std::sync::Arc::new(loaded);
        // 回填缓存前复查文件签名与读前一致：若读取期间索引已被原子替换，本次结果不入缓存，避免「新内容配旧签名」。
        let sig_after = index_sig(&path);
        if sig_before.is_some() && sig_before == sig_after {
            if let Some((ns, len)) = sig_after {
                if let Ok(mut g) = cache.lock() {
                    if g.len() >= PHOTO_INDEX_CACHE_LIMIT {
                        g.clear();
                    }
                    g.insert(path, (ns, len, arc.clone()));
                }
            }
        }
        arc
    }

    pub fn load(dir: &Path) -> Self {
        Self::load_arc(dir).as_ref().clone()
    }

    pub fn save(&self, dir: &Path) -> Result<(), String> {
        let _guard = lock_photo_index();
        self.save_unlocked(dir)
    }

    /// 不加锁的索引落盘：仅供已持有 `PHOTO_INDEX_LOCK` 的临界区调用，严禁未持锁直接调用。
    /// 临时文件固定为 `.photo-index.json.tmp` 并由 `PHOTO_INDEX_LOCK` 串行化（跨 `itm-sync` 与本 crate 同一约定），
    /// 写完 `sync_all` 再 rename；失败清理临时文件（绝不删除目标索引路径本身）。
    pub fn save_unlocked(&self, dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let path = dir.join(INDEX_NAME);
        let tmp = dir.join(format!("{INDEX_NAME}.tmp"));
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        let write_res = (|| -> Result<(), String> {
            let mut f = File::create(&tmp).map_err(|e| e.to_string())?;
            f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
            drop(f);
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = std::fs::rename(&tmp, &path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.to_string());
        }
        if let Some(cache) = PHOTO_INDEX_CACHE.get() {
            if let Ok(mut g) = cache.lock() {
                g.remove(&path);
            }
        }
        Ok(())
    }
}

/// 原子写文件：同目录唯一隐藏临时文件 → write_all + sync_all → rename 覆盖目标。
fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let fname = path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "photo".into());
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{fname}.{}.{seq}.upload.tmp", std::process::id()));
    let write_res = (|| -> Result<(), String> {
        let mut f = File::create(&tmp).map_err(|e| e.to_string())?;
        f.write_all(bytes).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        drop(f);
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

/// 清理某个文件名对应的缩略图缓存（.thumbs 下该 stem 的 jpg 与未完成 tmp）。
pub fn purge_thumb_cache(dir: &Path, filename: &str) {
    let stem = Path::new(filename)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| filename.to_string());
    // 只清 {stem}_w 开头的网页缩略图与 {stem}_w900rpt_ 开头的报告缓存：
        // 1) 旋转/覆盖源图后旧方向缓存一并失效；2) 不会误清相邻文件名（如 a_1）的缓存。
        let prefix = format!("{stem}_w");
    let thumb_dir = dir.join(".thumbs");
    let Ok(entries) = std::fs::read_dir(&thumb_dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with(&prefix)
            && (name.to_lowercase().ends_with(".jpg") || name.to_lowercase().ends_with(".tmp"))
        {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// 底层原样写入内容寻址库 + 目录文件 + 索引（保持原签名供内容寻址测试与兼容路径使用）。
pub fn store_photo(blobs: &itm_sync::blob::BlobStore, dir: &Path, filename: &str, bytes: &[u8]) -> Result<String, String> {
    let meta = blobs.put_bytes(bytes)?;
    {
        let _guard = lock_photo_index();
        write_file_atomic(&dir.join(filename), bytes)?;
        let mut idx = PhotoIndex::load(dir);
        idx.files.insert(filename.to_string(), meta.hash.clone());
        if let Err(e) = idx.save_unlocked(dir) {
            let _ = std::fs::remove_file(dir.join(filename));
            return Err(e);
        }
    }
    purge_thumb_cache(dir, filename);
    Ok(meta.hash)
}

/// 录入上传入口：先把像素转正竖版（去 EXIF 方向），同名不同内容自动加序号不覆盖旧照片。
/// 返回 (内容哈希, 实际落盘文件名, 是否复用了同名同内容的已有文件)。任何失败返回 Err。
pub fn store_photo_upload(
    blobs: &itm_sync::blob::BlobStore,
    dir: &Path,
    filename: &str,
    raw_bytes: &[u8],
) -> Result<(String, String, bool), String> {
    if raw_bytes.is_empty() {
        return Err("照片文件为空".into());
    }
    let processed = itm_docs::process_photo_pixels_jpeg(raw_bytes, 95)
        .map_err(|e| format!("照片处理失败：{e}"))?;
    let meta = blobs.put_bytes(&processed)?;
    {
        let _guard = lock_photo_index();
        let (actual, reused) = allocate_processed_name(dir, filename, &meta.hash)?;
        commit_processed_locked(dir, &actual, &processed, &meta.hash, reused)?;
        drop(_guard);
        purge_thumb_cache(dir, &actual);
        Ok((meta.hash.clone(), actual, reused))
    }
}

/// 在 `PHOTO_INDEX_LOCK` 内规划标准 JPEG 落盘文件名（纯规划，不写文件）。
fn allocate_processed_name(dir: &Path, filename: &str, hash: &str) -> Result<(String, bool), String> {
    let stem = Path::new(filename)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "photo".to_string());
    let mut actual = format!("{stem}.jpg");
    let mut reused_existing = false;
    if dir.join(&actual).exists() {
        if idx_hash(dir, &actual).as_deref() == Some(hash) {
            reused_existing = true;
        } else {
            let mut found = None;
            for n in 2..=9999u32 {
                let cand = format!("{stem} ({n}).jpg");
                if !dir.join(&cand).exists() {
                    found = Some((cand, false));
                    break;
                }
                if idx_hash(dir, &cand).as_deref() == Some(hash) {
                    found = Some((cand, true));
                    break;
                }
            }
            let (c, reuse) = found.ok_or("同名照片过多，无法分配文件名")?;
            actual = c;
            reused_existing = reuse;
        }
    }
    Ok((actual, reused_existing))
}

/// 在已持有 `PHOTO_INDEX_LOCK` 时落盘文件并更新索引；索引失败回滚本次新建的文件。
fn commit_processed_locked(
    dir: &Path,
    actual: &str,
    processed: &[u8],
    hash: &str,
    reused_existing: bool,
) -> Result<(), String> {
    write_file_atomic(&dir.join(actual), processed)?;
    let mut idx = PhotoIndex::load(dir);
    idx.files.insert(actual.to_string(), hash.to_string());
    if let Err(e) = idx.save_unlocked(dir) {
        if !reused_existing {
            let _ = std::fs::remove_file(dir.join(actual));
        }
        return Err(format!("照片索引保存失败：{e}"));
    }
    Ok(())
}

/// D01 磁盘兜底：备份恢复后 `.photo-index.json` 可能不存在或漏项，此时索引查不到已落盘照片。
/// 对「索引里未登记的」目录图片文件流式算内容 SHA-256，命中同内容哈希即视为重复并返回现有文件名。
fn find_unindexed_disk_photo(
    blobs: &itm_sync::blob::BlobStore,
    dir: &Path,
    hash: &str,
    idx: &PhotoIndex,
) -> Option<String> {
    let entries = std::fs::read_dir(dir).ok()?;
    for e in entries.flatten() {
        let path = e.path();
        if !path.is_file() { continue; }
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || idx.files.contains_key(&name) { continue; }
        let ext_ok = path.extension().and_then(|s| s.to_str())
            .map(|x| matches!(x.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png" | "bmp"))
            .unwrap_or(false);
        if !ext_ok { continue; }
        if let Ok(meta) = blobs.put_file(&path) {
            if meta.hash == hash {
                return Some(name);
            }
        }
    }
    None
}

/// 带去重语义的上传结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UploadPhotoOutcome {
    /// 新加入了照片（hash, 实际落盘文件名）。
    Added(String, String),
    /// 该户目录里已存在同内容照片，按拍板默认跳过（已存在的文件名）。
    Duplicate(String),
}

/// 通用「去重 + 写前钩子 + 原子落盘+索引」流程：
/// 1. 像素处理与算哈希、查重均先完成，未命中重复才分配目标文件名；
/// 2. 写目标文件前（不持索引锁）调用 `before_write(hash, actual_name)`（例如撤销旧删除墓碑并查库复核）；
///    钩子失败直接返回 Err —— 目标文件从未写出、索引从未改动，天然零残留、无需补偿；
/// 3. 随后持 `PHOTO_INDEX_LOCK` 复查文件名仍可用并写文件+索引（若并发被占则重新分配并重新跑钩子）。
fn store_processed_hooked(
    dir: &Path,
    filename: &str,
    processed: &[u8],
    hash: &str,
    before_write: Option<&dyn Fn(&str, &str) -> Result<(), String>>,
) -> Result<UploadPhotoOutcome, String> {
    for _ in 0..16 {
        let (cand, reused_existing) = {
            let _guard = lock_photo_index();
            allocate_processed_name(dir, filename, hash)?
        };
        if let Some(hook) = before_write {
            hook(hash, &cand)?;
        }
        {
            let _guard = lock_photo_index();
            // 复查：若并发期间该名已被其它内容占用，则下一轮重新取名并撤对应新名字的墓碑。
            if dir.join(&cand).exists() && idx_hash(dir, &cand).as_deref() != Some(hash) {
                continue;
            }
            commit_processed_locked(dir, &cand, processed, hash, reused_existing)?;
        }
        purge_thumb_cache(dir, &cand);
        return Ok(UploadPhotoOutcome::Added(hash.to_string(), cand));
    }
    Err("同名照片并发分配冲突，请重试".into())
}

/// 录入上传（按内容去重版）：同一目录内只要已有同内容哈希（且文件仍在）的照片，
/// 无论本次文件名是否相同都直接跳过、不新增目录副本；不同内容仍按原名或加序号保存。
pub fn store_photo_upload_dedup(
    blobs: &itm_sync::blob::BlobStore,
    dir: &Path,
    filename: &str,
    raw_bytes: &[u8],
) -> Result<UploadPhotoOutcome, String> {
    store_photo_upload_dedup_hook(blobs, dir, filename, raw_bytes, None)
}

pub(crate) fn store_photo_upload_dedup_hook(
    blobs: &itm_sync::blob::BlobStore,
    dir: &Path,
    filename: &str,
    raw_bytes: &[u8],
    before_write: Option<&dyn Fn(&str, &str) -> Result<(), String>>,
) -> Result<UploadPhotoOutcome, String> {
    if raw_bytes.is_empty() {
        return Err("照片文件为空".into());
    }
    let processed = itm_docs::process_photo_pixels_jpeg(raw_bytes, 95)
        .map_err(|e| format!("照片处理失败：{e}"))?;
    let meta = blobs.put_bytes(&processed)?;
    let idx = PhotoIndex::load(dir);
    for (existing_name, existing_hash) in &idx.files {
        if existing_hash == &meta.hash && dir.join(existing_name).is_file() {
            return Ok(UploadPhotoOutcome::Duplicate(existing_name.clone()));
        }
    }
    if let Some(existing_name) = find_unindexed_disk_photo(blobs, dir, &meta.hash, &idx) {
        return Ok(UploadPhotoOutcome::Duplicate(existing_name));
    }
    store_processed_hooked(dir, filename, &processed, &meta.hash, before_write)
}

/// 录入上传（跨来源去重版）：先查本目录索引，再查调用方提供的额外已存在哈希表
/// （`hash -> 已存在位置的中文说明`）。命中额外表时返回 `Duplicate(位置说明)`，
/// 不往本目录写重复副本；位置说明经 `duplicate_names` 透传给前端进度明细展示。
pub fn store_photo_upload_dedup_extra(
    blobs: &itm_sync::blob::BlobStore,
    dir: &Path,
    filename: &str,
    raw_bytes: &[u8],
    extra_known: &BTreeMap<String, String>,
) -> Result<UploadPhotoOutcome, String> {
    store_photo_upload_dedup_extra_hook(blobs, dir, filename, raw_bytes, extra_known, None)
}

pub(crate) fn store_photo_upload_dedup_extra_hook(
    blobs: &itm_sync::blob::BlobStore,
    dir: &Path,
    filename: &str,
    raw_bytes: &[u8],
    extra_known: &BTreeMap<String, String>,
    before_write: Option<&dyn Fn(&str, &str) -> Result<(), String>>,
) -> Result<UploadPhotoOutcome, String> {
    if raw_bytes.is_empty() {
        return Err("照片文件为空".into());
    }
    let processed = itm_docs::process_photo_pixels_jpeg(raw_bytes, 95)
        .map_err(|e| format!("照片处理失败：{e}"))?;
    let meta = blobs.put_bytes(&processed)?;
    let idx = PhotoIndex::load(dir);
    for (existing_name, existing_hash) in &idx.files {
        if existing_hash == &meta.hash && dir.join(existing_name).is_file() {
            return Ok(UploadPhotoOutcome::Duplicate(existing_name.clone()));
        }
    }
    if let Some(existing_name) = find_unindexed_disk_photo(blobs, dir, &meta.hash, &idx) {
        return Ok(UploadPhotoOutcome::Duplicate(existing_name));
    }
    if let Some(where_label) = extra_known.get(&meta.hash) {
        return Ok(UploadPhotoOutcome::Duplicate(where_label.clone()));
    }
    store_processed_hooked(dir, filename, &processed, &meta.hash, before_write)
}

fn allocate_raw_name(dir: &Path, filename: &str, hash: &str) -> Result<(String, bool), String> {
    let stem = Path::new(filename)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "photo".to_string());
    let ext = Path::new(filename)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("jpg")
        .to_ascii_lowercase();
    let mut actual = format!("{stem}.{ext}");
    if dir.join(&actual).exists() {
        let mut found = None;
        for n in 2..=9999u32 {
            let cand = format!("{stem} ({n}).{ext}");
            if !dir.join(&cand).exists() {
                found = Some((cand, true));
                break;
            }
            if idx_hash(dir, &cand).as_deref() == Some(hash) {
                return Ok((cand, false));
            }
        }
        let (c, is_new) = found.ok_or("同名照片过多，无法分配文件名")?;
        actual = c;
        return Ok((actual, is_new));
    }
    Ok((actual, true))
}

/// 跨目录关联专用（从每日巡检把已在库的照片关联到实测/承租目录）：
/// 直接按源文件原字节写入，绝不重新编码像素（重编码会改变哈希，导致每日巡检按哈希汇总时把同一张照片裂成两张卡）。
/// 保留源文件扩展名（兼容外部同步/导入进来的 PNG/BMP），同目录按内容哈希去重，同名不同内容自动加序号不覆盖。
pub fn store_photo_bytes_dedup(
    blobs: &itm_sync::blob::BlobStore,
    dir: &Path,
    filename: &str,
    raw_bytes: &[u8],
) -> Result<UploadPhotoOutcome, String> {
    store_photo_bytes_dedup_hook(blobs, dir, filename, raw_bytes, None)
}

pub(crate) fn store_photo_bytes_dedup_hook(
    blobs: &itm_sync::blob::BlobStore,
    dir: &Path,
    filename: &str,
    raw_bytes: &[u8],
    before_write: Option<&dyn Fn(&str, &str) -> Result<(), String>>,
) -> Result<UploadPhotoOutcome, String> {
    if raw_bytes.is_empty() {
        return Err("照片文件为空".into());
    }
    let meta = blobs.put_bytes(raw_bytes)?;
    let hash = meta.hash.as_str();
    let idx = PhotoIndex::load(dir);
    for (existing_name, existing_hash) in &idx.files {
        if existing_hash == hash && dir.join(existing_name).is_file() {
            return Ok(UploadPhotoOutcome::Duplicate(existing_name.clone()));
        }
    }
    if let Some(existing_name) = find_unindexed_disk_photo(blobs, dir, hash, &idx) {
        return Ok(UploadPhotoOutcome::Duplicate(existing_name));
    }

    for _ in 0..16 {
        let (cand, is_new_file) = {
            let _guard = lock_photo_index();
            allocate_raw_name(dir, filename, hash)?
        };
        if let Some(hook) = before_write {
            hook(hash, &cand)?;
        }
        {
            let _guard = lock_photo_index();
            if dir.join(&cand).exists() && idx_hash(dir, &cand).as_deref() != Some(hash) {
                continue;
            }
            let effective_new = !dir.join(&cand).exists();
            if !effective_new && !is_new_file {
                drop(_guard);
                return Ok(UploadPhotoOutcome::Duplicate(cand));
            }
            write_file_atomic(&dir.join(&cand), raw_bytes)?;
            let mut idx_w = PhotoIndex::load(dir);
            idx_w.files.insert(cand.clone(), hash.to_string());
            if let Err(e) = idx_w.save_unlocked(dir) {
                if effective_new {
                    let _ = std::fs::remove_file(dir.join(&cand));
                }
                return Err(format!("照片索引保存失败：{e}"));
            }
        }
        purge_thumb_cache(dir, &cand);
        return Ok(UploadPhotoOutcome::Added(hash.to_string(), cand));
    }
    Err("同名照片并发分配冲突，请重试".into())
}

/// 覆盖指定文件名的新像素（用于手动旋转后写回，不换文件名）：刷新 blobs、原子写盘、索引与缩略图缓存。
pub fn replace_photo_bytes(
    blobs: &itm_sync::blob::BlobStore,
    dir: &Path,
    filename: &str,
    new_jpeg_bytes: &[u8],
) -> Result<String, String> {
    let target = dir.join(filename);
    // 直接读磁盘当前像素做回滚备份，避免 `read_photo` 优先读旧 blob 导致回滚回错版本。
    let old_bytes = std::fs::read(&target).ok();
    let meta = blobs.put_bytes(new_jpeg_bytes)?;
    {
        let _guard = lock_photo_index();
        write_file_atomic(&target, new_jpeg_bytes)?;
        let old_idx = PhotoIndex::load(dir);
        let mut idx = old_idx.clone();
        idx.files.insert(filename.to_string(), meta.hash.clone());
        if let Err(e) = idx.save_unlocked(dir) {
            // C12b 回滚补偿：索引保存失败时把磁盘像素与索引退回旧状态，杜绝「像素已换、索引仍旧」三方撕裂。
            match &old_bytes {
                Some(ob) => {
                    let _ = write_file_atomic(&target, ob);
                }
                None => {
                    let _ = std::fs::remove_file(&target);
                }
            }
            let _ = old_idx.save_unlocked(dir);
            drop(_guard);
            purge_thumb_cache(dir, filename);
            return Err(format!("照片索引保存失败，已恢复原照片与索引：{e}"));
        }
    }
    purge_thumb_cache(dir, filename);
    Ok(meta.hash)
}

/// 本地删除/旋转中途失败后的文件与索引恢复：按内存备份的原字节与旧索引哈希写回并落盘。
pub fn restore_photo_local(dir: &Path, filename: &str, bytes: &[u8], index_hash: &str) -> Result<(), String> {
    let target = dir.join(filename);
    {
        let _guard = lock_photo_index();
        write_file_atomic(&target, bytes)?;
        let mut idx = PhotoIndex::load(dir);
        if index_hash.is_empty() {
            idx.files.remove(filename);
        } else {
            idx.files.insert(filename.to_string(), index_hash.to_string());
        }
        idx.save_unlocked(dir)?;
    }
    purge_thumb_cache(dir, filename);
    Ok(())
}

/// 给手动旋转编码后的 JPEG 打上「已处理像素」标记（幂等，已有则不重复插）。
pub fn insert_processed_tag(jpeg: &[u8]) -> Vec<u8> {
    if jpeg.len() < 2 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return jpeg.to_vec();
    }
    let check_len = jpeg.len().min(128);
    if jpeg[..check_len].windows(PROCESSED_TAG.len()).any(|w| w == PROCESSED_TAG) {
        return jpeg.to_vec();
    }
    let len = (PROCESSED_TAG.len() + 2) as u16;
    let mut out = Vec::with_capacity(jpeg.len() + 4 + PROCESSED_TAG.len());
    out.extend_from_slice(&jpeg[..2]);
    out.extend_from_slice(&[0xFF, 0xFE, (len >> 8) as u8, (len & 0xFF) as u8]);
    out.extend_from_slice(PROCESSED_TAG);
    out.extend_from_slice(&jpeg[2..]);
    out
}

fn idx_hash(dir: &Path, filename: &str) -> Option<String> {
    PhotoIndex::load(dir).files.get(filename).cloned()
}

/// 读取照片：优先按索引从 blob 取（内容寻址），取不到再回退直接读文件（兼容旧数据/无索引目录）。
pub fn read_photo(blobs: &itm_sync::blob::BlobStore, dir: &Path, filename: &str) -> Option<Vec<u8>> {
    let idx = PhotoIndex::load(dir);
    if let Some(hash) = idx.files.get(filename) {
        if let Ok(bytes) = blobs.read_all(hash) {
            return Some(bytes);
        }
    }
    std::fs::read(dir.join(filename)).ok()
}

/// 删除照片：先保存移除该项后的新索引（失败则文件未动直接返回 Err），再删物理文件；
/// 若物理删除返回非 NotFound 错误，立即写回旧索引恢复原状态并返回 Err —— 任何失败时点文件与索引一致。
/// 全程在 `PHOTO_INDEX_LOCK` 内串行（调用方若已持 `ds` 锁，锁顺序为 `ds` → `PHOTO_INDEX_LOCK`）。
pub fn delete_photo(dir: &Path, filename: &str) -> Result<(), String> {
    let path = dir.join(filename);
    {
        let _guard = lock_photo_index();
        let old_idx = PhotoIndex::load(dir);
        let mut new_idx = old_idx.clone();
        new_idx.files.remove(filename);
        new_idx
            .save_unlocked(dir)
            .map_err(|e| format!("照片索引保存失败（未删除照片文件）：{e}"))?;

        if let Err(e) = std::fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                let rollback = old_idx.save_unlocked(dir);
                return match rollback {
                    Ok(()) => Err(format!("照片文件删除失败（可能正被其它程序占用，已恢复原索引）：{e}")),
                    Err(rbe) => Err(format!("照片文件删除失败（可能正被其它程序占用）：{e}；恢复原索引亦失败：{rbe}")),
                };
            }
        }
    }
    purge_thumb_cache(dir, filename);
    remove_index_if_empty(dir);
    Ok(())
}

/// 该目录里所有受内容寻址管理的照片（文件名 -> 哈希）。
pub fn hashes_in(dir: &Path) -> BTreeMap<String, String> {
    PhotoIndex::load(dir).files
}

/// 清理空索引（目录照片全删后）。内部自行加 `PHOTO_INDEX_LOCK` 并复查仍为空，绝不与外层持锁重入。
pub fn remove_index_if_empty(dir: &Path) {
    let _guard = lock_photo_index();
    let idx = PhotoIndex::load(dir);
    if idx.files.is_empty() {
        let path = dir.join(INDEX_NAME);
        let _ = std::fs::remove_file(&path);
        if let Some(cache) = PHOTO_INDEX_CACHE.get() {
            if let Ok(mut g) = cache.lock() {
                g.remove(&path);
            }
        }
    }
}
