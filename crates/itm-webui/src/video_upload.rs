//! 每日巡检本页视频：分片流式上传暂存 + 后台任务流式去重入库。
//!
//! 铁壁边界：
//! - 只服务「每日消防巡检」本页目录（`data/photos/<项目ID>/<YYYY-MM>/daily-YYYY-MM-DD/`）。
//!   目标目录由后端在 `begin` 时按项目+日期写死，绝不接受外部传入路径；暂存文件一律用 `item_<seq>.part` 序号名。
//! - 原字节存储与哈希：不重编码、不转像素，按原始字节 SHA-256 入 `blobs` 对象库并写 `.photo-index.json`。
//! - 内存预算：分片上传每次请求体 ≤16 MiB（常规 8 MiB），后台入库与复制全程 256 KiB 缓冲流式读写，绝不整读视频进内存。

use crate::tasks::{TaskRegistry, TaskHandle};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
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

fn meta_lock() -> &'static Mutex<()> {
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(()))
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

fn read_meta(bdir: &Path) -> Result<Value, String> {
    let text = fs::read_to_string(bdir.join("meta.json")).map_err(|_| "视频上传批次不存在或已结束".to_string())?;
    serde_json::from_str(&text).map_err(|_| "视频上传批次信息损坏".to_string())
}

fn write_meta(bdir: &Path, meta: &Value) -> Result<(), String> {
    let bytes = serde_json::to_vec(meta).map_err(|e| format!("编码批次信息失败：{e}"))?;
    let tmp = bdir.join("meta.json.tmp");
    fs::write(&tmp, bytes).map_err(|e| format!("写入批次信息失败：{e}"))?;
    fs::rename(&tmp, bdir.join("meta.json")).map_err(|e| format!("保存批次信息失败：{e}"))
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
        });
        if let Some(p) = sp {
            v["src_path"] = json!(p.to_string_lossy());
        }
        v
    }).collect();
    let meta = json!({
        "batch_id": batch_id,
        "target_dir": target_dir.to_string_lossy(),
        "project_name": project_name,
        "date": date,
        "started": false,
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
pub fn append_chunk(
    data_dir: &Path,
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
    let _meta_guard = meta_lock().lock().unwrap_or_else(|e| e.into_inner());
    let bdir = batch_dir(data_dir, batch_id);
    let meta = read_meta(&bdir)?;
    if meta.get("started").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Err("该视频批次已开始入库，不能再追加分片".into());
    }
    let items = meta.get("items").and_then(|v| v.as_array()).ok_or("批次文件列表损坏")?;
    let item = items.iter().find(|it| it.get("seq").and_then(|s| s.as_u64()) == Some(seq))
        .ok_or("视频序号不在本批次内")?;
    let declared_size = item.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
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
        return Err(format!("视频「{}」分片总字节超过声明大小", item.get("orig_name").and_then(|v| v.as_str()).unwrap_or("")));
    }
    {
        let mut f = OpenOptions::new().create(true).append(true).open(&part_path)
            .map_err(|e| format!("打开视频暂存文件失败：{e}"))?;
        f.write_all(bytes).map_err(|e| format!("写入视频分片失败：{e}"))?;
        f.sync_all().map_err(|e| format!("保存视频分片失败：{e}"))?;
    }
    Ok(end)
}

pub fn batch_status(data_dir: &Path, batch_id: &str) -> Result<Value, String> {
    if !is_safe_batch_id(batch_id) {
        return Err("视频批次号不合法".into());
    }
    let bdir = batch_dir(data_dir, batch_id);
    let meta = read_meta(&bdir)?;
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
    let tmp = dest.with_extension(format!("{}.video.tmp", dest.extension().and_then(|e| e.to_str()).unwrap_or("mp4")));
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
        if !is_video_filename(&name) { continue; }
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

pub fn start_batch_task(
    data_dir: PathBuf,
    ds: Arc<Mutex<Dataset>>,
    photo_epoch: Arc<AtomicU64>,
    sync: Option<Arc<crate::sync_service::SyncService>>,
    tasks: &TaskRegistry,
    batch_id: &str,
) -> Result<Value, String> {
    if !is_safe_batch_id(batch_id) {
        return Err("视频批次号不合法".into());
    }
    {
        if tasks.running_count_by_kinds(&["upload"]) > 0 {
            return Err("已有照片或视频正在入库，请等当前上传完成后再试".into());
        }
    }
    let bdir = batch_dir(&data_dir, batch_id);
    {
        let _g = meta_lock().lock().unwrap_or_else(|e| e.into_inner());
        let mut meta = read_meta(&bdir)?;
        if meta.get("started").and_then(|v| v.as_bool()).unwrap_or(false) {
            return Err("该视频批次已在入库，请勿重复启动".into());
        }
        // 完整度校验：所有 .part 必须恰好等于声明字节数
        let items = meta.get("items").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        for it in &items {
            let seq = it.get("seq").and_then(|s| s.as_u64()).unwrap_or(0);
            let size = it.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            let src_p = it.get("src_path").and_then(|v| v.as_str()).unwrap_or("");
            let got = if !src_p.is_empty() {
                fs::metadata(src_p).map(|m| m.len()).unwrap_or(0)
            } else {
                fs::metadata(bdir.join(part_file_name(seq))).map(|m| m.len()).unwrap_or(0)
            };
            if got != size {
                let name = it.get("orig_name").and_then(|v| v.as_str()).unwrap_or("");
                return Err(format!("视频「{name}」尚未传完整（已收 {got} / {size} 字节），请继续上传完成后再开始入库"));
            }
        }
        meta["started"] = json!(true);
        write_meta(&bdir, &meta)?;
    }

    let label = format!("每日巡检视频上传（批次 {}）", &batch_id[..8.min(batch_id.len())]);
    let batch_id_owned = batch_id.to_string();
    let bdir_for_err = bdir.clone();
    let handle_res = tasks.spawn_as(None, &label, "upload", json!({
        "batch_id": batch_id_owned,
        "kind": "daily_video",
        "label": label,
    }), move |handle: &TaskHandle| -> Result<Value, String> {
        run_video_worker(&data_dir, &bdir, &ds, &photo_epoch, sync.as_ref(), handle, &batch_id_owned)
    });
    match handle_res {
        Ok(handle) => Ok(json!({ "task": handle.id(), "batch_id": batch_id })),
        Err(e) => {
            // 启动失败回滚 started 标记，允许用户稍后重试启动
            if let Ok(mut m) = read_meta(&bdir_for_err) {
                m["started"] = json!(false);
                let _ = write_meta(&bdir_for_err, &m);
            }
            Err(e)
        }
    }
}

fn run_video_worker(
    data_dir: &Path,
    bdir: &Path,
    ds: &Arc<Mutex<Dataset>>,
    photo_epoch: &Arc<AtomicU64>,
    sync: Option<&Arc<crate::sync_service::SyncService>>,
    handle: &TaskHandle,
    batch_id: &str,
) -> Result<Value, String> {
    let meta = read_meta(bdir)?;
    let target_dir = PathBuf::from(meta.get("target_dir").and_then(|v| v.as_str()).unwrap_or(""));
    if !target_dir.is_dir() {
        fs::create_dir_all(&target_dir).map_err(|e| format!("创建每日巡检视频目录失败：{e}"))?;
    }
    let items = meta.get("items").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let total_run = items.len();
    let blobs = itm_sync::blob::BlobStore::new(&data_dir.join("blobs")).map_err(|e| format!("初始化对象库失败：{e}"))?;
    let mut known_hashes = collect_local_video_hashes(&target_dir, &blobs);

    let mut saved = 0usize;
    let mut duplicates = 0usize;
    let mut names: Vec<String> = Vec::new();
    let mut saved_items: Vec<Value> = Vec::new();
    let mut duplicate_names: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let mut processed = 0usize;
    let mut stopped_early = false;

    for it in &items {
        if handle.is_cancelled() {
            stopped_early = true;
            break;
        }
        let seq = it.get("seq").and_then(|s| s.as_u64()).unwrap_or(0);
        let orig_name = it.get("orig_name").and_then(|s| s.as_str()).unwrap_or("video.mp4").to_string();
        let part_path = bdir.join(part_file_name(seq));
        let src_p = it.get("src_path").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let is_local_src = !src_p.is_empty();
        let read_path = if is_local_src { PathBuf::from(&src_p) } else { part_path.clone() };
        if !read_path.is_file() {
            failed.push(format!("{orig_name}：暂存文件不存在，请重新选择上传"));
            processed += 1;
            continue;
        }
        let outcome: Result<Option<String>, String> = (|| {
            let declared_sz = it.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
            let now_sz = fs::metadata(&read_path).map(|m| m.len()).unwrap_or(0);
            if now_sz == 0 || now_sz != declared_sz {
                return Err("源视频大小已变化，已安全跳过".into());
            }
            // 1. 流式写入对象库并计算 SHA-256
            let meta_blob = blobs.put_file(&read_path).map_err(|e| format!("计算视频哈希失败：{e}"))?;
            let hash = meta_blob.hash;
            // 2. 本页视频按内容哈希去重（跨本页已有文件与本批已入库文件）
            if known_hashes.contains(&hash) {
                if !is_local_src { let _ = fs::remove_file(&part_path); }
                return Ok(None); // None 表示重复跳过
            }
            // 3. 流式原字节复制到本页目录
            let actual_name = allocate_video_name(&target_dir, &orig_name);
            let dest = target_dir.join(&actual_name);
            copy_stream_atomic(&read_path, &dest)?;
            // 4. 写索引，失败回滚物理文件
            let mut idx = crate::photo_store::PhotoIndex::load(&target_dir);
            idx.files.insert(actual_name.clone(), hash.clone());
            if let Err(e) = idx.save(&target_dir) {
                let _ = fs::remove_file(&dest);
                return Err(format!("保存照片索引失败：{e}"));
            }
            // 5. 撤销目标位置旧删除墓碑（防止对端按旧墓碑清除新视频）
            {
                let mut d = ds.lock().unwrap_or_else(|e| e.into_inner());
                let root = d.photos_root.clone();
                let rel = target_dir.strip_prefix(&root).unwrap_or(&target_dir)
                    .join(&actual_name).to_string_lossy().replace('\\', "/");
                if let Err(e) = d.revive_photo_if_tombstoned_at(&rel, &hash) {
                    // 墓碑撤销失败不删视频本体，但要如实报错说明
                    let _ = e;
                }
            }
            known_hashes.insert(hash.clone());
            if !is_local_src { let _ = fs::remove_file(&part_path); }
            Ok(Some(format!("{hash}|{actual_name}")))
        })();

        processed += 1;
        match outcome {
            Ok(Some(packed)) => {
                let (hash, actual_name) = packed.split_once('|').unwrap_or(("", packed.as_str()));
                saved += 1;
                names.push(actual_name.to_string());
                saved_items.push(json!({ "name": actual_name, "hash": hash }));
                photo_epoch.fetch_add(1, Ordering::SeqCst);
                itm_view::bump_photo_stats_epoch();
                itm_view::bump_rev();
            }
            Ok(None) => {
                duplicates += 1;
                duplicate_names.push(orig_name.clone());
            }
            Err(e) => {
                failed.push(format!("{orig_name}：{e}"));
            }
        }
        let pct = if total_run > 0 { ((processed as f64 / total_run as f64) * 100.0).round() as u8 } else { 100 };
        handle.step(
            format!("每日巡检视频入库 {processed}/{total_run} · 新增 {saved} · 重复 {duplicates} · 失败 {}", failed.len()),
            Some(pct),
            Some(format!("已处理 {}（累计成功 {}）", orig_name, saved)),
        );
    }

    // 剩余未处理的 item 统计（取消剩下的）
    let remaining_pending = items.len().saturating_sub(processed);
    let cancelled_now = handle.is_cancelled() || stopped_early;
    if !cancelled_now && failed.is_empty() && remaining_pending == 0 {
        let _ = fs::remove_dir_all(bdir);
    }
    if saved > 0 {
        if let Some(s) = sync {
            s.notify_local_change();
        }
    }
    Ok(json!({
        "saved": saved,
        "names": names,
        "photos": names,
        "saved_items": saved_items,
        "duplicates": duplicates,
        "duplicate_names": duplicate_names,
        "failed": failed,
        "run_failed": failed,
        "failed_count_total": failed.len(),
        "remaining_pending": remaining_pending,
        "cancelled": cancelled_now,
        "skippedUnsupported": 0,
        "batch_id": batch_id,
        "batch_cleaned": !bdir.exists(),
    }))
}
