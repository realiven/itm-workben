//! 每日巡检本页视频：分片流式上传暂存 + 后台任务流式去重入库。
//!
//! 铁壁边界：
//! - 只服务「每日消防巡检」本页目录（`data/photos/<项目ID>/<YYYY-MM>/daily-YYYY-MM-DD/`）。
//!   目标目录由后端在 `begin` 时按项目+日期写死，绝不接受外部传入路径；暂存文件一律用 `item_<seq>.part` 序号名。
//! - 原字节存储与哈希：不重编码、不转像素，按原始字节 SHA-256 入 `blobs` 对象库并写 `.photo-index.json`。
//! - 内存预算：分片上传每次请求体 ≤16 MiB（常规 8 MiB），后台入库与复制全程 256 KiB 缓冲流式读写，绝不整读视频进内存。
//! - 任务契约：`kind = "video_upload"`（与照片批次共享 `["upload", "video_upload"]` 单例互斥）；结果里
//!   `saved/names/photos/saved_items` 只代表照片恒为 `0`/`[]`，视频新增在 `videoSaved`、视频明细在 `videoSavedItems`。
//! - 数据安全：撤墓碑在写目标视频与索引之前完成并查库复核（撤失败绝不写文件、不计 `videoSaved`）；
//!   `ds.store` 为 None 时明确记失败；`meta.json` 项状态真实维护为 `pending` / `saved` / `failed`。

use crate::tasks::{TaskHandle, TaskRegistry};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use itm_sync::photosync::{is_video_filename, MAX_VIDEO_SIZE};
use itm_view::Dataset;

/// 常规分片大小 8 MiB。
pub const CHUNK_BYTES: u64 = 8 * 1024 * 1024;
/// 单请求体硬上限 16 MiB。
pub const MAX_SINGLE_CHUNK_BYTES: usize = 16 * 1024 * 1024;
/// 单批最多视频数。
pub const MAX_FILES_PER_BATCH: usize = 50;

static VIDEO_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn meta_lock() -> &'static Mutex<()> {
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(()))
}

fn lock_meta() -> std::sync::MutexGuard<'static, ()> {
    meta_lock().lock().unwrap_or_else(|e| e.into_inner())
}

fn chunk_io_lock() -> &'static Mutex<()> {
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(()))
}

pub fn is_safe_batch_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// 视频文件名安全校验：非隐藏、≤255 字节、无路径分隔符/盘符/控制字符，扩展名仅 mp4/mov。
pub fn safe_video_name(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.len() > 255 || raw.starts_with('.') {
        return None;
    }
    if raw.contains(['/', '\\', ':', '\0']) || raw.chars().any(|c| c.is_control()) {
        return None;
    }
    if !is_video_filename(raw) {
        return None;
    }
    Some(raw.to_string())
}

fn videos_root(data_dir: &Path) -> PathBuf {
    data_dir.join("tmp").join("video-uploads")
}

fn batch_dir(data_dir: &Path, batch_id: &str) -> PathBuf {
    videos_root(data_dir).join(batch_id)
}

fn part_file_name(seq: u64) -> String {
    format!("item_{seq:04}.part")
}

/// 不加锁读 meta：仅供已持有 `meta_lock()` 的临界区调用，严禁持锁后调用 `read_meta` 重入。
fn read_meta_unlocked(bdir: &Path) -> Result<Value, String> {
    let text = fs::read_to_string(bdir.join("meta.json")).map_err(|_| "视频上传批次不存在或已结束".to_string())?;
    serde_json::from_str(&text).map_err(|_| "视频上传批次信息损坏".to_string())
}

fn read_meta(bdir: &Path) -> Result<Value, String> {
    let _g = lock_meta();
    read_meta_unlocked(bdir)
}

/// 不加锁写 meta：仅供已持有 `meta_lock()` 的临界区调用（同锁内串行 + fsync + 原子 rename）。
fn write_meta_unlocked(bdir: &Path, meta: &Value) -> Result<(), String> {
    let bytes = serde_json::to_vec(meta).map_err(|e| format!("编码批次信息失败：{e}"))?;
    let tmp = bdir.join("meta.json.tmp");
    let w = (|| -> Result<(), String> {
        let mut f = File::create(&tmp).map_err(|e| format!("写入批次信息失败：{e}"))?;
        f.write_all(&bytes).map_err(|e| format!("写入批次信息失败：{e}"))?;
        f.sync_all().map_err(|e| format!("保存批次信息失败：{e}"))?;
        drop(f);
        Ok(())
    })();
    if let Err(e) = w {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, bdir.join("meta.json")) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("保存批次信息失败：{e}"));
    }
    Ok(())
}

fn write_meta(bdir: &Path, meta: &Value) -> Result<(), String> {
    let _g = lock_meta();
    write_meta_unlocked(bdir, meta)
}

/// 事件驱动清理陈旧暂存批次（仅在新批次创建时顺手清理超过 48 小时未改动的目录，不做任何定时轮询）。
fn cleanup_stale_batches(data_dir: &Path) {
    let root = videos_root(data_dir);
    let Ok(rd) = fs::read_dir(root) else { return };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for e in rd.flatten() {
        let p = e.path();
        if !p.is_dir() { continue; }
        let mtime = fs::metadata(&p).ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(now);
        if now.saturating_sub(mtime) > 48 * 3600 {
            let _ = fs::remove_dir_all(&p);
        }
    }
}

pub fn create_batch(
    data_dir: &Path,
    target_dir: &Path,
    project_name: &str,
    date: &str,
    files_val: &Value,
) -> Result<Value, String> {
    let arr = files_val.as_array().ok_or("缺少文件列表 files")?;
    if arr.is_empty() {
        return Err("请至少选择一个视频文件".into());
    }
    if arr.len() > MAX_FILES_PER_BATCH {
        return Err(format!("单批最多上传 {MAX_FILES_PER_BATCH} 个视频，请分批上传"));
    }
    let mut clean_files: Vec<(String, u64, Option<PathBuf>)> = Vec::new();
    for f in arr {
        let raw_name = f.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let name = safe_video_name(raw_name)
            .ok_or_else(|| format!("不支持的视频文件「{raw_name}」（仅支持 MP4/MOV 视频，文件名不含特殊符号）"))?;
        let size = f.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        if size == 0 || size > MAX_VIDEO_SIZE {
            return Err(format!("视频「{name}」大小超出限制（单个上限 {} MB）", MAX_VIDEO_SIZE / 1024 / 1024));
        }
        let src_token = f.get("src_token").and_then(|v| v.as_str()).unwrap_or("");
        let mut src_path_opt: Option<PathBuf> = None;
        if !src_token.is_empty() {
            let Some((sp, reg_size)) = crate::clipboard::resolve_clip_video_token(src_token) else {
                return Err(format!("视频「{name}」的来源凭据已过期，请重新复制粘贴"));
            };
            let cur_size = fs::metadata(&sp).map(|m| m.len()).unwrap_or(0);
            if cur_size == 0 || cur_size != size || size != reg_size {
                return Err(format!("视频「{name}」源文件大小已变化，请重新复制后再粘贴"));
            }
            src_path_opt = Some(sp);
        }
        clean_files.push((name, size, src_path_opt));
    }

    cleanup_stale_batches(data_dir);
    let batch_id = itm_store::new_entity_id();
    let bdir = batch_dir(data_dir, &batch_id);
    fs::create_dir_all(&bdir).map_err(|e| format!("创建视频暂存目录失败：{e}"))?;
    let items: Vec<Value> = clean_files.iter().enumerate().map(|(i, (name, size, sp))| {
        let mut v = json!({
            "seq": (i + 1) as u64,
            "orig_name": name,
            "size": size,
            "status": "pending",
            "error": "",
            "actual_name": "",
        });
        if let Some(p) = sp {
            v["src_path"] = json!(p.to_string_lossy());
        }
        v
    }).collect();
    let month = date.get(..7).unwrap_or("");
    let meta = json!({
        "batch_id": batch_id,
        "target_dir": target_dir.to_string_lossy(),
        "project_name": project_name,
        "date": date,
        "month": month,
        "started": false,
        "task_id": "",
        "items": items,
    });
    if let Err(e) = write_meta(&bdir, &meta) {
        let _ = fs::remove_dir_all(&bdir);
        return Err(e);
    }
    Ok(json!({
        "batch_id": batch_id,
        "chunk_bytes": CHUNK_BYTES,
        "count": arr.len(),
    }))
}

/// 顺序追加写一片；重叠重发（断网重试）幂等返回当前已收字节数，不重复写入。
/// 非运行中的批次允许断点续传（含 `started == true` 但任务已结束/取消的批次）；
/// 正在入库运行、已 `saved` 或本地源文件直读（`src_path`）的项拒绝追加。
pub fn append_chunk(
    data_dir: &Path,
    tasks: &TaskRegistry,
    batch_id: &str,
    seq: u64,
    offset: u64,
    bytes: &[u8],
) -> Result<u64, String> {
    if !is_safe_batch_id(batch_id) {
        return Err("视频批次号不合法".into());
    }
    if bytes.is_empty() {
        return Err("视频分片内容为空".into());
    }
    if bytes.len() > MAX_SINGLE_CHUNK_BYTES {
        return Err("单个视频分片超过大小限制".into());
    }
    let _io = chunk_io_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _meta_guard = lock_meta();
    let bdir = batch_dir(data_dir, batch_id);
    // 已持 meta_lock，必须用 read_meta_unlocked 防同锁重入死锁。
    let mut meta = read_meta_unlocked(&bdir)?;
    // batch_is_running 只短暂读 tasks.active_snapshots()（tasks map 锁内不碰 meta_lock），持 meta_lock 调用安全。
    if batch_is_running(tasks, batch_id) {
        return Err("该视频批次正在入库中，请等本次结束后再续传".into());
    }
    let items = meta.get("items").and_then(|v| v.as_array()).ok_or("批次文件列表损坏")?;
    let pos = items.iter().position(|it| it.get("seq").and_then(|s| s.as_u64()) == Some(seq))
        .ok_or("视频序号不在本批次内")?;
    let (declared_size, orig_name, status, has_src_path) = {
        let item = &items[pos];
        (
            item.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
            item.get("orig_name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            item.get("status").and_then(|s| s.as_str()).unwrap_or("pending").to_string(),
            !item.get("src_path").and_then(|v| v.as_str()).unwrap_or("").is_empty(),
        )
    };
    if status == "saved" {
        return Err("该视频已入库完成，无需重复上传".into());
    }
    if has_src_path {
        return Err("该视频为本地源文件直读，不支持追加分片".into());
    }
    let part_path = bdir.join(part_file_name(seq));
    let cur = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
    let end = offset.saturating_add(bytes.len() as u64);
    if end <= cur {
        // 已写过的重叠部分（含整片重复重发）：幂等成功，直接回报当前进度。
        return Ok(cur);
    }
    if offset != cur {
        return Err(format!("分片偏移不一致（当前已接收 {cur} 字节，本次偏移 {offset}），请从 {cur} 字节处续传"));
    }
    if end > declared_size {
        return Err(format!("视频「{orig_name}」分片总字节超过声明大小"));
    }
    {
        let mut f = OpenOptions::new().create(true).append(true).open(&part_path)
            .map_err(|e| format!("打开视频暂存文件失败：{e}"))?;
        f.write_all(bytes).map_err(|e| format!("写入视频分片失败：{e}"))?;
        f.sync_all().map_err(|e| format!("保存视频分片失败：{e}"))?;
    }
    if status != "pending" {
        // 之前因部分入库跳过/失败标为 failed 的项，一旦补写新字节即恢复 pending 并清空错误提示。
        if let Some(slot) = meta.get_mut("items").and_then(|v| v.as_array_mut()).and_then(|arr| arr.get_mut(pos)) {
            slot["status"] = json!("pending");
            slot["error"] = json!("");
            write_meta_unlocked(&bdir, &meta)?;
        }
    }
    Ok(end)
}

/// 列出可重拖续传的未完成视频批次（含 `started == true` 但当前未运行的批次）。
/// 只扫 `data/tmp/video-uploads` 的直接合法子目录，坏目录/坏 meta 跳过，全部完成（remaining=0）的不列出；
/// 不删除目录以免与进行中的读写竞态，按 `batch_id` 字典序稳定返回。
pub fn list_unfinished_video_batches(data_dir: &Path, tasks: &TaskRegistry) -> Vec<Value> {
    let root = videos_root(data_dir);
    let Ok(rd) = fs::read_dir(&root) else { return Vec::new() };
    let mut out: Vec<Value> = Vec::new();
    for entry in rd.flatten() {
        // 只接受真实子目录（不跟随符号链接，防越界到暂存根之外）。
        if !entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name();
        let Some(bid) = name.to_str() else { continue };
        if !is_safe_batch_id(bid) {
            continue;
        }
        let bdir = batch_dir(data_dir, bid);
        if !bdir.join("meta.json").is_file() {
            continue;
        }
        let Ok(meta) = read_meta(&bdir) else { continue };
        let Some(raw_items) = meta.get("items").and_then(|v| v.as_array()) else { continue };
        let items: Vec<Value> = raw_items.iter().map(|it| {
            let seq = it.get("seq").and_then(|s| s.as_u64()).unwrap_or(0);
            let src_p = it.get("src_path").and_then(|v| v.as_str()).unwrap_or("");
            let has_src_token = !src_p.is_empty();
            let received = if has_src_token {
                fs::metadata(src_p).map(|m| m.len()).unwrap_or(0)
            } else {
                fs::metadata(bdir.join(part_file_name(seq))).map(|m| m.len()).unwrap_or(0)
            };
            json!({
                "seq": seq,
                "orig_name": it.get("orig_name").and_then(|v| v.as_str()).unwrap_or(""),
                "size": it.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                "received": received,
                "status": it.get("status").and_then(|s| s.as_str()).unwrap_or("pending"),
                "has_src_token": has_src_token,
            })
        }).collect();
        let remaining = items.iter().filter(|it| it.get("status").and_then(|s| s.as_str()) != Some("saved")).count();
        if remaining == 0 {
            continue;
        }
        let running = batch_is_running(tasks, bid);
        out.push(json!({
            "batch_id": bid,
            "project": meta.get("project_name").and_then(|v| v.as_str()).unwrap_or(""),
            "date": meta.get("date").and_then(|v| v.as_str()).unwrap_or(""),
            "started": meta.get("started").and_then(|v| v.as_bool()).unwrap_or(false),
            "running": running,
            "remaining": remaining,
            "items": items,
        }));
    }
    out.sort_by(|a, b| {
        a.get("batch_id").and_then(|v| v.as_str()).unwrap_or("")
            .cmp(b.get("batch_id").and_then(|v| v.as_str()).unwrap_or(""))
    });
    out
}

pub fn batch_status(data_dir: &Path, batch_id: &str) -> Result<Value, String> {
    if !is_safe_batch_id(batch_id) {
        return Err("视频批次号不合法".into());
    }
    let bdir = batch_dir(data_dir, batch_id);
    let _meta_guard = lock_meta();
    let meta = read_meta_unlocked(&bdir)?;
    let items: Vec<Value> = meta.get("items").and_then(|v| v.as_array()).map(|arr| {
        arr.iter().map(|it| {
            let seq = it.get("seq").and_then(|s| s.as_u64()).unwrap_or(0);
            let received = fs::metadata(bdir.join(part_file_name(seq))).map(|m| m.len()).unwrap_or(0);
            json!({
                "seq": seq,
                "orig_name": it.get("orig_name").and_then(|v| v.as_str()).unwrap_or(""),
                "size": it.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                "received": received,
                "status": it.get("status").and_then(|s| s.as_str()).unwrap_or("pending"),
            })
        }).collect()
    }).unwrap_or_default();
    Ok(json!({
        "batch_id": batch_id,
        "started": meta.get("started").and_then(|v| v.as_bool()).unwrap_or(false),
        "items": items,
    }))
}

fn copy_stream_atomic(src: &Path, dest: &Path) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建照片目录失败：{e}"))?;
    }
    let fname = dest.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "video.mp4".into());
    let seq = VIDEO_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dest.parent().unwrap_or_else(|| Path::new("."))
        .join(format!(".{fname}.{}.{seq}.video.tmp", std::process::id()));
    let r = (|| -> Result<(), String> {
        let mut inp = fs::File::open(src).map_err(|e| format!("打开暂存视频失败：{e}"))?;
        let mut out = fs::File::create(&tmp).map_err(|e| format!("创建目标临时视频失败：{e}"))?;
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = inp.read(&mut buf).map_err(|e| format!("读取暂存视频失败：{e}"))?;
            if n == 0 { break; }
            out.write_all(&buf[..n]).map_err(|e| format!("写入目标视频失败：{e}"))?;
        }
        out.sync_all().map_err(|e| format!("同步目标视频失败：{e}"))?;
        drop(out);
        Ok(())
    })();
    if let Err(e) = r {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("替换目标视频文件失败：{e}"));
    }
    Ok(())
}

/// 列出目标本页目录已有的全部视频哈希（索引优先、未索引文件流式算哈希）。
fn collect_local_video_hashes(dir: &Path, blobs: &itm_sync::blob::BlobStore) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let idx = crate::photo_store::PhotoIndex::load(dir);
    let Ok(rd) = fs::read_dir(dir) else { return out };
    for e in rd.flatten() {
        let p = e.path();
        if !p.is_file() { continue; }
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || !is_video_filename(&name) { continue; }
        let h = idx.files.get(&name).cloned().filter(|s| !s.is_empty())
            .or_else(|| blobs.put_file(&p).ok().map(|m| m.hash));
        if let Some(h) = h { out.insert(h); }
    }
    out
}

fn allocate_video_name(dir: &Path, orig_name: &str) -> String {
    let p = Path::new(orig_name);
    let stem_raw = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "video".into());
    let mut stem: String = stem_raw.trim_end_matches([' ', '.']).chars()
        .filter(|c| !matches!(c, '<' | '>' | '"' | '|' | '?' | '*') && !c.is_control())
        .take(120).collect();
    if stem.is_empty() { stem = "video".into(); }
    let ext = p.extension().map(|s| s.to_string_lossy().to_ascii_lowercase()).filter(|e| e == "mov").unwrap_or_else(|| "mp4".into());
    let direct = format!("{stem}.{ext}");
    if !dir.join(&direct).exists() {
        return direct;
    }
    for n in 2..=9999u32 {
        let cand = format!("{stem} ({n}).{ext}");
        if !dir.join(&cand).exists() {
            return cand;
        }
    }
    format!("{}_{}.{ext}", stem, std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0))
}

fn item_received_size(bdir: &Path, it: &Value) -> u64 {
    let seq = it.get("seq").and_then(|s| s.as_u64()).unwrap_or(0);
    let src_p = it.get("src_path").and_then(|v| v.as_str()).unwrap_or("");
    if !src_p.is_empty() {
        fs::metadata(src_p).map(|m| m.len()).unwrap_or(0)
    } else {
        fs::metadata(bdir.join(part_file_name(seq))).map(|m| m.len()).unwrap_or(0)
    }
}

fn batch_is_running(tasks: &TaskRegistry, batch_id: &str) -> bool {
    tasks.active_snapshots().into_iter().any(|t| {
        t.state == crate::tasks::TaskState::Running
            && (t.kind == "video_upload" || t.kind == "upload")
            && t.context.get("batch_id").and_then(|v| v.as_str()) == Some(batch_id)
            && (t.kind == "video_upload" || t.context.get("media").and_then(|m| m.as_str()) == Some("video"))
    })
}

/// 启动视频批次入库（首次 start、重试、继续剩余共用）。
/// - `allow_partial = true`：只把已传完整（.part 大小==声明 size 或 src_path 源大小匹配）的未完成项投入本次入库，
///   未完整项标记 `failed` 并写明「请重新选择该文件上传」（不混入原地可重试的 `run_failed`/`remaining_pending`，
///   防止任务中心出现点了也无法完成的假「继续/重试」按钮）；至少 1 项完整即可启动。`false`（缺省）：要求所有未完成项完整才启动。
/// - `mode`：`"failed"`（默认）或 `"pending"`：视频续传统一处理所有非 `saved` 未完成项（failed 重置回 pending），
///   已是 `saved` 的项一律跳过（即使其 `.part` 已删也绝不要求 `.part` 存在、绝不重传）。
pub fn start_batch_task(
    data_dir: PathBuf,
    ds: Arc<Mutex<Dataset>>,
    photo_epoch: Arc<AtomicU64>,
    sync: Option<Arc<crate::sync_service::SyncService>>,
    tasks: &TaskRegistry,
    batch_id: &str,
    allow_partial: bool,
    mode: &str,
    req_task_id: &str,
) -> Result<Value, String> {
    let _ = mode; // 两种 mode 对视频都覆盖全部未完成项；显式写出参数供路由透传契约一致。
    if !is_safe_batch_id(batch_id) {
        return Err("视频批次号不合法".into());
    }
    let bdir = batch_dir(&data_dir, batch_id);
    let bdir_worker = bdir.clone();
    let meta_now = read_meta(&bdir_worker)?;
    let prev_task_id = meta_now.get("task_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    // 同一批次当前有正在运行的任务 → 拒绝重复启动；但 meta["started"]==true 而任务已结束/被取消/进程重启后已不在跑 → 允许续跑。
    if batch_is_running(tasks, batch_id) || (!prev_task_id.is_empty() && tasks.is_running(&prev_task_id)) {
        return Err("该视频批次正在入库，请勿重复启动".into());
    }
    if tasks.running_count_by_kinds(&["upload", "video_upload"]) > 0 {
        return Err("已有照片或视频正在入库，请等当前上传完成后再试".into());
    }

    let (task_id, label, project_name, date, month, run_seqs) = {
        let _meta_guard = lock_meta();
        let mut meta = read_meta_unlocked(&bdir)?;
        // 先按原 meta 校验完整性（在重置 failed→pending 之前，status 不影响完整性判定；saved 项直接跳过）。
        let items = meta.get("items").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let mut run_seqs: Vec<u64> = Vec::new();
        for it in &items {
            let st = it.get("status").and_then(|s| s.as_str()).unwrap_or("pending");
            if st == "saved" {
                continue; // 已入库成功的项永不重传
            }
            let seq = it.get("seq").and_then(|s| s.as_u64()).unwrap_or(0);
            let size = it.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
            let got = item_received_size(&bdir, it);
            let complete = size > 0 && got == size;
            if !complete && !allow_partial {
                let name = it.get("orig_name").and_then(|v| v.as_str()).unwrap_or("");
                return Err(format!("视频「{name}」尚未传完整（已收 {got} / {size} 字节），请继续上传完成后再开始入库"));
            }
            if complete {
                run_seqs.push(seq);
            }
        }
        if run_seqs.is_empty() {
            if allow_partial {
                let has_unfinished = items.iter().any(|it| it.get("status").and_then(|s| s.as_str()) != Some("saved"));
                if !has_unfinished {
                    return Err("该视频批次没有待上传的视频".into());
                }
                return Err("本次暂无已传完整的视频可入库，请先继续上传分片后再开始（或补传完成后自动入库）".into());
            }
            return Err("该视频批次没有待上传的视频".into());
        }
        let task_id = if req_task_id.trim().is_empty() {
            itm_store::new_entity_id()
        } else {
            req_task_id.trim().to_string()
        };
        if task_id.len() > 96 {
            return Err("任务号过长".into());
        }
        let label = format!("每日巡检视频上传（批次 {}）", &batch_id[..8.min(batch_id.len())]);
        let project_name = meta.get("project_name").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let date = meta.get("date").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let month = meta.get("month").and_then(|v| v.as_str()).filter(|m| !m.is_empty())
            .map(str::to_string).unwrap_or_else(|| date.get(..7).unwrap_or("").to_string());

        if let Some(arr) = meta.get_mut("items").and_then(|v| v.as_array_mut()) {
            for it in arr.iter_mut() {
                if it.get("status").and_then(|s| s.as_str()) == Some("saved") {
                    continue;
                }
                let seq = it.get("seq").and_then(|s| s.as_u64()).unwrap_or(0);
                if run_seqs.contains(&seq) {
                    it["status"] = json!("pending");
                    it["error"] = json!("");
                } else {
                    // allow_partial 跳过的未传完整项：字节不全，留在本批点「继续剩余」原地重跑也永远不可能成功
                    // 取消或重试任务中心语义下不混入假「继续剩余」按钮；重拖原文件补片后 append_chunk 会将其重置回 pending。
                    // 标为 failed 写明「重新选择该文件」的引导，绝不制造假待办。
                    it["status"] = json!("failed");
                    it["error"] = json!("文件尚未传完整，本次已跳过（请到每日巡检重新选择该视频文件上传）");
                }
            }
        }
        meta["started"] = json!(true);
        meta["task_id"] = json!(task_id.clone());
        write_meta_unlocked(&bdir, &meta)?;
        (task_id, label, project_name, date, month, run_seqs)
    }; // meta_lock 在这里释放后才调用 tasks 方法

    let context = json!({
        "batch_id": batch_id,
        "upload_kind": "daily",
        "media": "video",
        "kind": "daily_video",
        "project": project_name,
        "date": date,
        "month": month,
        "total_pending": run_seqs.len(),
    });

    let batch_id_owned = batch_id.to_string();
    let bdir_c = bdir_worker;
    let spawn_res = tasks.spawn_singleton_as(
        Some(&task_id),
        &label,
        "video_upload",
        context,
        &["upload", "video_upload"],
        "已有照片或视频正在入库，请等当前上传完成后再试",
        move |handle: &TaskHandle| -> Result<Value, String> {
            let result = run_video_worker(
                &data_dir, &bdir_c, &ds, &photo_epoch, sync.as_ref(), handle, &batch_id_owned, &run_seqs,
            );
            match result {
                Ok(out) => {
                    let failed_arr = out.get("failed").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                    let video_saved = out.get("videoSaved").and_then(|v| v.as_u64()).unwrap_or(0);
                    let duplicates = out.get("duplicates").and_then(|v| v.as_u64()).unwrap_or(0);
                    let rem_pending = out.get("remaining_pending").and_then(|v| v.as_u64()).unwrap_or(0);
                    let was_cancelled = handle.is_cancelled()
                        || out.get("cancelled").and_then(|v| v.as_bool()).unwrap_or(false);
                    if was_cancelled {
                        handle.fail_with_result("已停止", out);
                    } else if !failed_arr.is_empty() {
                        if video_saved > 0 || duplicates > 0 {
                            handle.partial(out.clone(), format!("部分完成：新增 {video_saved} 个视频，{} 个未成功", failed_arr.len()));
                        } else {
                            let msg = format!("视频上传未完成：{} 个视频未成功（可点详情重试）", failed_arr.len());
                            handle.fail_with_result(msg, out);
                        }
                    } else if rem_pending > 0 {
                        handle.partial(out, format!("已处理一部分，还剩 {rem_pending} 个视频待继续"));
                    } else {
                        let dup_note = if duplicates > 0 { format!("，重复跳过 {duplicates} 个") } else { String::new() };
                        handle.succeed(Some(out), format!("已完成：新增 {video_saved} 个视频{dup_note}"));
                    }
                }
                Err(e) => {
                    handle.fail(e);
                }
            }
            Ok(Value::Null)
        },
    );
    match spawn_res {
        Ok(_handle) => Ok(json!({ "task": task_id, "batch_id": batch_id })),
        Err(e) => {
            // 原子登记失败回滚本次 task_id（started 保持 true 也可随时重开续跑，不再永久卡死）。
            let _meta_guard = lock_meta();
            if let Ok(mut m) = read_meta_unlocked(&bdir) {
                if m.get("task_id").and_then(|v| v.as_str()) == Some(task_id.as_str()) {
                    m["task_id"] = json!(prev_task_id);
                    let _ = write_meta_unlocked(&bdir, &m);
                }
            }
            Err(e)
        }
    }
}

enum VideoItemOutcome {
    Added { hash: String, name: String },
    Dup,
}

#[allow(clippy::too_many_arguments)]
fn run_video_worker(
    data_dir: &Path,
    bdir: &Path,
    ds: &Arc<Mutex<Dataset>>,
    photo_epoch: &Arc<AtomicU64>,
    sync: Option<&Arc<crate::sync_service::SyncService>>,
    handle: &TaskHandle,
    batch_id: &str,
    run_seqs: &[u64],
) -> Result<Value, String> {
    let meta = read_meta(bdir)?;
    let target_dir = PathBuf::from(meta.get("target_dir").and_then(|v| v.as_str()).unwrap_or(""));
    if target_dir.as_os_str().is_empty() {
        return Err("批次目标目录为空".into());
    }
    // 纵深校验：目标目录必须在 photos_root 之内，防 meta 被篡改写到任意位置。
    {
        let photos_root = ds.lock().unwrap_or_else(|e| e.into_inner()).photos_root.clone();
        if target_dir.strip_prefix(&photos_root).is_err() {
            return Err("批次目标目录不在照片库内，已拒绝写入".into());
        }
    }
    if !target_dir.is_dir() {
        fs::create_dir_all(&target_dir).map_err(|e| format!("创建每日巡检视频目录失败：{e}"))?;
    }
    let total_run = run_seqs.len();
    let blobs = itm_sync::blob::BlobStore::new(&data_dir.join("blobs")).map_err(|e| format!("初始化对象库失败：{e}"))?;
    let mut known_hashes = collect_local_video_hashes(&target_dir, &blobs);

    let mut video_saved = 0usize;
    let mut video_saved_items: Vec<Value> = Vec::new();
    let mut duplicates = 0usize;
    let mut duplicate_names: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let mut failed_items: Vec<Value> = Vec::new();
    let mut processed = 0usize;
    let mut stopped_early = false;

    handle.detail(format!("✓ 视频已暂存就绪，本次待入库 {total_run} 个（跳过已完成项，按原字节保留）"));

    for seq in run_seqs {
        if handle.is_cancelled() {
            stopped_early = true;
            break;
        }
        // 每轮从 meta 读最新状态，若该项已变为 saved 则跳过（双保险）。
        let fresh_item = {
            let _meta_guard = lock_meta();
            let m = read_meta_unlocked(bdir)?;
            m.get("items").and_then(|v| v.as_array()).and_then(|arr| {
                arr.iter().find(|it| it.get("seq").and_then(|s| s.as_u64()) == Some(*seq)).cloned()
            })
        };
        let item = match fresh_item {
            Some(it) if it.get("status").and_then(|s| s.as_str()) != Some("saved") => it,
            _ => continue,
        };
        let orig_name = item.get("orig_name").and_then(|s| s.as_str()).unwrap_or("video.mp4").to_string();
        let part_path = bdir.join(part_file_name(*seq));
        let src_p = item.get("src_path").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let is_local_src = !src_p.is_empty();
        let read_path = if is_local_src { PathBuf::from(&src_p) } else { part_path.clone() };

        let outcome: Result<VideoItemOutcome, String> = (|| {
            // 1. 数据库可用性前置检查：store=None 时明确失败，绝不写文件报成功。
            if ds.lock().unwrap_or_else(|e| e.into_inner()).store.is_none() {
                return Err("数据库暂不可用，撤销删除标记失败（未写入视频）".into());
            }
            if !read_path.is_file() {
                return Err("暂存文件不存在或尚未传完整，请继续上传分片后再试".into());
            }
            let declared_sz = item.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
            let now_sz = fs::metadata(&read_path).map(|m| m.len()).unwrap_or(0);
            if now_sz == 0 || now_sz != declared_sz {
                return Err("源视频大小已变化或未传完整，已安全跳过".into());
            }
            // 2. 流式写入对象库并计算 SHA-256
            let meta_blob = blobs.put_file(&read_path).map_err(|e| format!("计算视频哈希失败：{e}"))?;
            let hash = meta_blob.hash;
            // 3. 本页视频按内容哈希去重
            if known_hashes.contains(&hash) {
                return Ok(VideoItemOutcome::Dup);
            }
            // 4. 分配实际目标文件名后，先撤销该目标位置旧删除墓碑并查库复核，成功后再复制视频文件
            //    （杜绝撤墓碑失败吞错报成功 + 同步按旧快照墓碑删掉刚上传视频）。
            let actual_name = allocate_video_name(&target_dir, &orig_name);
            let dest = target_dir.join(&actual_name);
            {
                let mut d = ds.lock().unwrap_or_else(|e| e.into_inner());
                crate::adapter::revive_photo_hash(&mut d, &target_dir, &actual_name, &hash)?;
            }
            // 5. 流式原字节复制到本页目录（256 KiB 缓冲）
            copy_stream_atomic(&read_path, &dest)?;
            // 6. 写索引（PHOTO_INDEX_LOCK 内，不持 ds 锁），失败立即回滚刚复制的视频文件
            {
                let _idx_guard = itm_sync::PHOTO_INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                let mut idx = crate::photo_store::PhotoIndex::load(&target_dir);
                idx.files.insert(actual_name.clone(), hash.clone());
                if let Err(e) = idx.save_unlocked(&target_dir) {
                    let _ = fs::remove_file(&dest);
                    return Err(format!("保存照片索引失败：{e}"));
                }
            }
            known_hashes.insert(hash.clone());
            Ok(VideoItemOutcome::Added { hash, name: actual_name })
        })();

        processed += 1;
        let (meta_status, meta_actual, meta_err, detail_line) = match outcome {
            Ok(VideoItemOutcome::Added { hash, name }) => {
                video_saved += 1;
                video_saved_items.push(json!({ "name": name, "hash": hash }));
                ("saved", name.clone(), String::new(), format!("✓ 已加入视频：{name}（原字节保留）"))
            }
            Ok(VideoItemOutcome::Dup) => {
                duplicates += 1;
                duplicate_names.push(orig_name.clone());
                ("saved", String::new(), String::new(), format!("↷ 重复跳过：{orig_name}（本页已有相同内容的视频）"))
            }
            Err(e) => {
                let full = format!("{orig_name}：{e}");
                failed.push(full.clone());
                failed_items.push(json!({ "seq": seq, "name": orig_name, "reason": e }));
                ("failed", String::new(), e.clone(), format!("✗ {full}"))
            }
        };

        {
            let _meta_guard = lock_meta();
            let mut m = read_meta_unlocked(bdir).unwrap_or_else(|_| meta.clone());
            if let Some(arr) = m.get_mut("items").and_then(|v| v.as_array_mut()) {
                if let Some(slot) = arr.iter_mut().find(|it| it.get("seq").and_then(|s| s.as_u64()) == Some(*seq)) {
                    slot["status"] = json!(meta_status);
                    slot["actual_name"] = json!(meta_actual);
                    slot["error"] = json!(meta_err);
                }
            }
            if let Err(e) = write_meta_unlocked(bdir, &m) {
                crate::trace(&format!("视频批次 {batch_id} meta 写入失败（继续处理后续项）：{e}"));
            }
        }

        if meta_status == "saved" && !is_local_src {
            // 成功或重复跳过：非本地源文件的暂存 .part 可清理；失败保留 .part 供重试，源文件绝不删除。
            let _ = fs::remove_file(&part_path);
        }

        if meta_status == "saved" && !meta_actual.is_empty() {
            photo_epoch.fetch_add(1, Ordering::SeqCst);
            itm_view::bump_photo_stats_epoch();
            itm_view::bump_rev();
        }

        let pct = if total_run > 0 { ((processed as f64 / total_run as f64) * 100.0).round() as u8 } else { 100 };
        let phase = format!("每日巡检视频入库 {processed}/{total_run} · 新增 {video_saved} · 重复 {duplicates} · 失败 {}", failed.len());
        handle.step(phase, Some(pct), Some(detail_line));
    }

    let cancelled_now = handle.is_cancelled() || stopped_early;
    let remaining_pending;
    let skipped_incomplete: Vec<(u64, String, String)>;
    {
        let _meta_guard = lock_meta();
        let final_meta = read_meta_unlocked(bdir).unwrap_or_else(|_| meta.clone());
        let final_items = final_meta.get("items").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        remaining_pending = final_items
            .iter()
            .filter(|it| it.get("status").and_then(|s| s.as_str()) == Some("pending"))
            .count();
        let has_any_failed = final_items.iter().any(|it| it.get("status").and_then(|s| s.as_str()) == Some("failed"));
        // 被 allow_partial 跳过（不在 run_seqs 里）的未完整项：并入展示明细告知用户原因，
        // 但不混入 run_failed（避免任务中心画出「点了也传不上」的假「重试失败」按钮）。
        skipped_incomplete = final_items
            .iter()
            .filter(|it| {
                it.get("status").and_then(|s| s.as_str()) == Some("failed")
                    && !run_seqs.contains(&it.get("seq").and_then(|s| s.as_u64()).unwrap_or(0))
            })
            .map(|it| {
                let seq = it.get("seq").and_then(|s| s.as_u64()).unwrap_or(0);
                let nm = it.get("orig_name").and_then(|v| v.as_str()).unwrap_or("video.mp4").to_string();
                let rs = it.get("error").and_then(|v| v.as_str()).unwrap_or("文件尚未传完整已跳过").to_string();
                (seq, nm, rs)
            })
            .collect();
        if !cancelled_now && failed.is_empty() && skipped_incomplete.is_empty() && remaining_pending == 0 && !has_any_failed {
            let _ = fs::remove_dir_all(bdir);
        }
    }
    let run_failed_arr = failed.clone();
    for (seq, nm, rs) in &skipped_incomplete {
        failed.push(format!("{nm}：{rs}"));
        failed_items.push(json!({ "seq": seq, "name": nm, "reason": rs }));
        handle.detail(format!("↷ 未传完整跳过：{nm}（{rs}）"));
    }
    if video_saved > 0 {
        if let Some(s) = sync {
            s.notify_local_change();
        }
    }
    let failed_count_total = failed.len() as u64;
    Ok(json!({
        "saved": 0,
        "names": [],
        "photos": [],
        "saved_items": [],
        "videoSaved": video_saved,
        "videoSavedItems": video_saved_items,
        "duplicates": duplicates,
        "duplicate_names": duplicate_names,
        "failed": failed,
        "run_failed": run_failed_arr,
        "failed_items": failed_items,
        "failed_count_total": failed_count_total,
        "remaining_pending": remaining_pending,
        "cancelled": cancelled_now,
        "skippedUnsupported": 0,
        "batch_id": batch_id,
        "batch_cleaned": !bdir.exists(),
    }))
}

/// 用户确认丢弃视频批次暂存文件：正在运行则拒绝；否则删除暂存目录（绝不触碰已入库视频与本地源文件）。
pub fn discard_batch(data_dir: &Path, tasks: &TaskRegistry, batch_id: &str) -> Result<usize, String> {
    if !is_safe_batch_id(batch_id) {
        return Err("批次号不合法".into());
    }
    let bdir = batch_dir(data_dir, batch_id);
    if !bdir.exists() {
        return Err("批次不存在或已被清理".into());
    }
    let meta = read_meta(&bdir)?;
    let tid = meta.get("task_id").and_then(|v| v.as_str()).unwrap_or("");
    if (!tid.is_empty() && tasks.is_running(tid)) || batch_is_running(tasks, batch_id) {
        return Err("该视频批次正在上传中，请先取消任务再丢弃暂存视频".into());
    }
    let _meta_guard = lock_meta();
    let meta_now = read_meta_unlocked(&bdir)?;
    if meta_now.get("task_id").and_then(|v| v.as_str()).unwrap_or("")
        != meta.get("task_id").and_then(|v| v.as_str()).unwrap_or("")
    {
        return Err("批次刚启动或状态已变化，请确认任务未在运行后再丢弃".into());
    }
    let unhandled = meta_now
        .get("items")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter(|it| matches!(it.get("status").and_then(|s| s.as_str()), Some("pending" | "failed"))).count())
        .unwrap_or(0);
    fs::remove_dir_all(&bdir).map_err(|e| format!("清理暂存目录失败：{e}"))?;
    Ok(unhandled)
}
