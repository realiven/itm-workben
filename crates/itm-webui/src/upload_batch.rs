//! 批量照片后台上传：先把整批字节落盘到程序目录暂存区，再由后台线程逐张入库。
//!
//! 为什么这样做（最坏情况设计）：
//! - 浏览器的 File 句柄只在当前页面会话有效；刷新页面、关窗（释放 WebView）后原前端循环就断了。
//!   先落盘到 `data/tmp/photo-batches/<batch_id>/` 后，入库在后端独立线程跑，切页/刷新/关窗都不中断。
//! - 每处理完一张就用「写 .tmp → rename」原子更新 `meta.json`：
//!   · 成功或重复跳过的项立刻删掉暂存字节副本（正式照片已在 photos/ 与 blobs/，不留垃圾）；
//!   · 失败项的暂存字节保留，支持「仅重试失败 N 张」无需重新选文件；
//!   · 取消/进程被强杀剩下的 `pending` 项字节也保留，重启软件后能在任务栏一键「继续剩余」。
//! - 目标照片目录在 `begin` 时一次性解析并写死进 `meta.json`，后台跑的过程中用户切换项目/月份/楼栋
//!   绝不会把照片传进错的地方。
//! - 业务入库核心与原同步上传接口共用同一份函数（`store_one_standard` / `store_one_daily`），不分叉。

use crate::adapter::{revive_photo, safe_photo_name};
use crate::photo_store::{self, UploadPhotoOutcome};
use crate::tasks::{TaskHandle, TaskRegistry};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// 单个暂存批次允许的最大文件数与单文件字节上限（防误把整个相册拖进来撑爆磁盘）。
pub const MAX_ITEMS_PER_BATCH: usize = 2000;
pub const MAX_SINGLE_BYTES: usize = 64 * 1024 * 1024; // 64 MB
/// 原子写 meta.json 的互斥（单进程内同一时刻只一个上传任务在写，跨接口 add/start 也可能写，统一串行）。
static META_IO_LOCK: Mutex<()> = Mutex::new(());

/// 把底层图片解码器的英文报错尾巴清洗成小白能看懂的中文说明（不带技术黑话）。
fn clean_photo_err(e: String) -> String {
    if e.contains("could not be determined") || e.contains("Unsupported") || e.contains("Invalid") || e.contains("Corrupt") || e.contains("corrupt") {
        return "图片文件损坏或格式不受支持（支持 JPG/PNG/BMP）".to_string();
    }
    // 避免「图片损坏或不是有效图片：英文原因」这种中英混排：冒号后若含纯英文说明则截断保留中文部分。
    if let Some((head, tail)) = e.split_once("：") {
        if tail.is_ascii() && tail.chars().any(|c| c.is_ascii_alphabetic()) && !head.contains("os error") {
            return head.to_string();
        }
    }
    e
}

#[derive(Clone, Debug)]
pub enum SingleUploadOutcome {
    Added { actual_name: String, hash: String },
    Duplicate { label: String },
    Failed { reason: String },
}

/// 标准（消防实测 / 承租月检）单张照片入库：与旧 `run_photo_upload` + `store_single_photo` 行为完全一致。
pub(crate) fn store_one_standard(
    ds: &Arc<Mutex<itm_view::Dataset>>,
    blobs: &itm_sync::blob::BlobStore,
    dir: &Path,
    candidate_name: &str,
    bytes: &[u8],
) -> SingleUploadOutcome {
    let Some(name) = safe_photo_name(candidate_name) else {
        return SingleUploadOutcome::Failed {
            reason: format!("{candidate_name}：文件名或格式不支持（仅支持 JPG/PNG/BMP，文件名不含路径符号）"),
        };
    };
    if bytes.is_empty() {
        return SingleUploadOutcome::Failed { reason: format!("{name}：文件内容为空") };
    }
    match photo_store::store_photo_upload_dedup(blobs, dir, &name, bytes) {
        Ok(UploadPhotoOutcome::Added(hash, actual_name)) => {
            let rev_res = {
                let mut d = ds.lock().unwrap_or_else(|e| e.into_inner());
                revive_photo(&mut d, dir, &actual_name)
            };
            match rev_res {
                Ok(()) => SingleUploadOutcome::Added { actual_name, hash },
                Err(e) => {
                    let _ = photo_store::delete_photo(dir, &actual_name);
                    SingleUploadOutcome::Failed { reason: format!("{actual_name}：{e}") }
                }
            }
        }
        Ok(UploadPhotoOutcome::Duplicate(existing_name)) => {
            SingleUploadOutcome::Duplicate { label: existing_name }
        }
        Err(e) => SingleUploadOutcome::Failed { reason: format!("{name}：{}", clean_photo_err(e)) },
    }
}

/// 从每日巡检关联已入库照片：按源文件原字节去重写入目标目录（不重编码、哈希不变）+ 撤销目标位置旧墓碑。
pub(crate) fn store_one_existing_bytes(
    ds: &Arc<Mutex<itm_view::Dataset>>,
    blobs: &itm_sync::blob::BlobStore,
    dir: &Path,
    candidate_name: &str,
    bytes: &[u8],
) -> SingleUploadOutcome {
    if safe_photo_name(candidate_name).is_none() {
        return SingleUploadOutcome::Failed { reason: format!("{candidate_name}：文件名或格式不支持") };
    }
    match photo_store::store_photo_bytes_dedup(blobs, dir, candidate_name, bytes) {
        Ok(UploadPhotoOutcome::Added(hash, actual_name)) => {
            let rev_res = {
                let mut d = ds.lock().unwrap_or_else(|e| e.into_inner());
                revive_photo(&mut d, dir, &actual_name)
            };
            match rev_res {
                Ok(()) => SingleUploadOutcome::Added { actual_name, hash },
                Err(e) => {
                    let _ = photo_store::delete_photo(dir, &actual_name);
                    SingleUploadOutcome::Failed { reason: format!("{actual_name}：{e}") }
                }
            }
        }
        Ok(UploadPhotoOutcome::Duplicate(existing_name)) => SingleUploadOutcome::Duplicate { label: existing_name },
        Err(e) => SingleUploadOutcome::Failed { reason: format!("{candidate_name}：{e}") },
    }
}

/// 每日巡检单张照片入库：与旧 `daily_photo_upload` 单张逻辑完全一致（当天全来源哈希去重）。
pub(crate) fn store_one_daily(
    ds: &Arc<Mutex<itm_view::Dataset>>,
    daily_hash_cache: &Arc<Mutex<crate::daily::HashCache>>,
    blobs: &itm_sync::blob::BlobStore,
    dir: &Path,
    date: &str,
    candidate_name: &str,
    bytes: &[u8],
) -> SingleUploadOutcome {
    if safe_photo_name(candidate_name).is_none() {
        return SingleUploadOutcome::Failed { reason: format!("{candidate_name}：文件名或格式不支持（仅支持 JPG/PNG/BMP）") };
    }
    if bytes.is_empty() {
        return SingleUploadOutcome::Failed { reason: format!("{candidate_name}：文件内容为空") };
    }
    let extra_known: BTreeMap<String, String> = {
        let d = ds.lock().unwrap_or_else(|e| e.into_inner());
        let mut cache = daily_hash_cache.lock().unwrap_or_else(|e| e.into_inner());
        let mut known: BTreeMap<String, String> = BTreeMap::new();
        for origin in crate::daily::collect_day_origins(&d, date) {
            let place = origin.place_label();
            for (_name, h) in crate::daily::list_origin_files(&origin, blobs, &mut cache) {
                known.entry(h).or_insert_with(|| place.clone());
            }
        }
        known
    };
    match photo_store::store_photo_upload_dedup_extra(blobs, dir, candidate_name, bytes, &extra_known) {
        Ok(UploadPhotoOutcome::Added(hash, actual_name)) => {
            let rev_res = {
                let mut d = ds.lock().unwrap_or_else(|e| e.into_inner());
                revive_photo(&mut d, dir, &actual_name)
            };
            match rev_res {
                Ok(()) => SingleUploadOutcome::Added { actual_name, hash },
                Err(e) => {
                    let _ = photo_store::delete_photo(dir, &actual_name);
                    SingleUploadOutcome::Failed { reason: format!("{actual_name}：{e}") }
                }
            }
        }
        Ok(UploadPhotoOutcome::Duplicate(label)) => SingleUploadOutcome::Duplicate { label },
        Err(e) => SingleUploadOutcome::Failed { reason: format!("{candidate_name}：{}", clean_photo_err(e)) },
    }
}

pub fn batches_root(data_dir: &Path) -> PathBuf {
    data_dir.join("tmp").join("photo-batches")
}

pub fn is_safe_batch_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn batch_dir(data_dir: &Path, batch_id: &str) -> PathBuf {
    batches_root(data_dir).join(batch_id)
}

fn meta_path(dir: &Path) -> PathBuf {
    dir.join("meta.json")
}

fn read_meta(dir: &Path) -> Result<Value, String> {
    let text = std::fs::read_to_string(meta_path(dir))
        .map_err(|e| format!("读取上传批次信息失败：{e}"))?;
    serde_json::from_str(&text).map_err(|_| "上传批次信息损坏，无法读取".to_string())
}

fn write_meta(dir: &Path, meta: &Value) -> Result<(), String> {
    let _guard = META_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = dir.join("meta.json.tmp");
    let bytes = serde_json::to_vec_pretty(meta).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, bytes).map_err(|e| format!("写入批次进度失败：{e}"))?;
    if let Err(e) = std::fs::rename(&tmp, meta_path(dir)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("保存批次进度失败：{e}"));
    }
    Ok(())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 供剪贴板暂存来源直接转成字节调用的统一入口（add-staged 走这里）。
pub fn is_valid_batch(data_dir: &Path, batch_id: &str) -> bool {
    is_safe_batch_id(batch_id) && meta_path(&batch_dir(data_dir, batch_id)).is_file()
}

/// 创建批次（由 adapter 在请求锁内解析好目标目录与项目后调用）。
pub fn create_batch(
    data_dir: &Path,
    spec: &Value,
    dir: &Path,
    project_key: &str,
    project_name: &str,
) -> Result<String, String> {
    let kind = spec.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    if !matches!(kind, "fire" | "tenant" | "daily") {
        return Err("不支持的上传类型".into());
    }
    let prefix = spec.get("prefix").and_then(|v| v.as_str()).unwrap_or("上传照片");
    let batch_id = itm_store::new_entity_id();
    let bdir = batch_dir(data_dir, &batch_id);
    std::fs::create_dir_all(&bdir).map_err(|e| format!("创建照片暂存目录失败：{e}"))?;
    let extra_failed: Vec<Value> = spec
        .get("extra_failed")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter(|x| !x.is_null()).cloned().collect())
        .unwrap_or_default();
    let non_image_skip = spec.get("non_image_skip").and_then(|v| v.as_u64()).unwrap_or(0);
    let meta = json!({
        "batch_id": batch_id,
        "kind": kind,
        "label": prefix,
        "project": project_name,
        "project_key": project_key,
        "month": spec.get("month").and_then(|v| v.as_str()).unwrap_or(""),
        "date": spec.get("date").and_then(|v| v.as_str()).unwrap_or(""),
        "building": spec.get("building").and_then(|v| v.as_str()).unwrap_or(""),
        "tenant": spec.get("tenant").and_then(|v| v.as_str()).unwrap_or(""),
        "dir": dir.to_string_lossy().to_string(),
        "extra_failed": extra_failed,
        "non_image_skip": non_image_skip,
        "started_once": false,
        "task_id": "",
        "created_ms": now_ms(),
        "items": [],
    });
    write_meta(&bdir, &meta)?;
    Ok(batch_id)
}

fn item_file_name(seq: usize, ext: &str) -> String {
    let clean_ext = match ext.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "jpg",
        "png" => "png",
        "bmp" => "bmp",
        _ => "jpg",
    };
    format!("item_{seq:05}.{clean_ext}")
}

/// 追加一张照片字节到批次暂存区（仅在未 start 前允许，保证批次清单固定）。
/// orig_name 仅作展示与入库候选名，绝不直接拼作暂存磁盘路径（防路径穿越与重名）。
pub fn append_item_bytes(
    data_dir: &Path,
    batch_id: &str,
    orig_name: &str,
    bytes: &[u8],
    force_jpg_name: bool,
) -> Result<Value, String> {
    if !is_safe_batch_id(batch_id) {
        return Err("批次号不合法".into());
    }
    if bytes.is_empty() {
        return Err("照片文件内容为空".into());
    }
    if bytes.len() > MAX_SINGLE_BYTES {
        return Err(format!("单张照片超过 {} MB 上限", MAX_SINGLE_BYTES / 1024 / 1024));
    }
    let bdir = batch_dir(data_dir, batch_id);
    let mut meta = read_meta(&bdir)?;
    if meta.get("started_once").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Err("该批次已开始上传，不能再追加新照片；如需补传请新建上传".into());
    }
    let cur_count = meta.get("items").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
    if cur_count >= MAX_ITEMS_PER_BATCH {
        return Err(format!("单批最多暂存 {MAX_ITEMS_PER_BATCH} 张照片，请分批上传"));
    }
    let candidate_name = if force_jpg_name {
        let stem = Path::new(orig_name)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "photo".into());
        format!("{stem}.jpg")
    } else {
        let Some(n) = safe_photo_name(orig_name) else {
            return Err(format!("{orig_name}：文件名或格式不支持（仅支持 JPG/PNG/BMP）"));
        };
        n
    };
    let ext = Path::new(&candidate_name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("jpg")
        .to_ascii_lowercase();
    let seq = cur_count + 1;
    let file_name = item_file_name(seq, &ext);
    let tmp = bdir.join(format!("{file_name}.tmp"));
    std::fs::write(&tmp, bytes).map_err(|e| format!("暂存照片写入失败：{e}"))?;
    if let Err(e) = std::fs::rename(&tmp, bdir.join(&file_name)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("暂存照片落盘失败：{e}"));
    }
    let item = json!({
        "seq": seq,
        "orig_name": candidate_name,
        "file_name": file_name,
        "status": "pending",
        "error": "",
        "actual_name": "",
        "dup_label": "",
    });
    if let Some(arr) = meta.get_mut("items").and_then(|v| v.as_array_mut()) {
        arr.push(item);
    }
    write_meta(&bdir, &meta)?;
    Ok(json!({ "seq": seq, "staged": seq }))
}

/// 把剪贴板已暂存的照片拷入批次目录（拷入成功后清理剪贴板暂存文件，与旧逐张上传一致）。
pub fn append_staged_item(
    data_dir: &Path,
    batch_id: &str,
    staged_batch: &str,
    staged_id: &str,
    orig_name: &str,
) -> Result<Value, String> {
    let (name, bytes) = crate::clipboard::read_staged_photo(data_dir, staged_batch, staged_id)
        .map_err(|e| format!("读取剪贴板暂存照片失败：{e}"))?;
    let display = if orig_name.trim().is_empty() { name.as_str() } else { orig_name };
    let r = append_item_bytes(data_dir, batch_id, display, &bytes, true)?;
    crate::clipboard::remove_staged_photo(data_dir, staged_batch, staged_id);
    Ok(r)
}

/// 启动后台入库任务（普通开始 / 继续剩余 / 仅重试失败共用）。
/// `mode`：`"pending"` 跑所有 pending 项；`"failed"` 把 failed 项重置为 pending 后一起跑。
pub fn start_batch_task(
    data_dir: &Path,
    ds: Arc<Mutex<itm_view::Dataset>>,
    daily_hash_cache: Arc<Mutex<crate::daily::HashCache>>,
    photo_epoch: Arc<AtomicU64>,
    sync: Option<Arc<crate::sync_service::SyncService>>,
    tasks: &TaskRegistry,
    batch_id: &str,
    mode: &str,
    req_task_id: &str,
) -> Result<Value, String> {
    if !is_safe_batch_id(batch_id) {
        return Err("批次号不合法".into());
    }
    let bdir = batch_dir(data_dir, batch_id);
    let mut meta = read_meta(&bdir)?;

    // 同一时刻最多一个批量上传在跑：保护磁盘 IO 与内存预算，避免多个大批次互相抢。
    if tasks.running_count_by_kinds(&["upload"]) > 0 {
        return Err("已有照片上传任务正在进行，请在左侧任务区查看或等它完成后再试".into());
    }

    if mode == "failed" {
        if let Some(items) = meta.get_mut("items").and_then(|v| v.as_array_mut()) {
            for it in items.iter_mut() {
                if it.get("status").and_then(|s| s.as_str()) == Some("failed") {
                    it["status"] = json!("pending");
                    it["error"] = json!("");
                }
            }
        }
    }
    let pending_seqs: Vec<u64> = meta
        .get("items")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|it| it.get("status").and_then(|s| s.as_str()) == Some("pending"))
                .filter_map(|it| it.get("seq").and_then(|s| s.as_u64()))
                .collect()
        })
        .unwrap_or_default();
    if pending_seqs.is_empty() {
        return Err("该批次没有待上传的照片".into());
    }

    let task_id = if req_task_id.trim().is_empty() {
        itm_store::new_entity_id()
    } else {
        req_task_id.trim().to_string()
    };
    let label = meta.get("label").and_then(|v| v.as_str()).unwrap_or("上传照片").to_string();
    let kind = meta.get("kind").and_then(|v| v.as_str()).unwrap_or("fire").to_string();
    let dir_str = meta.get("dir").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if dir_str.is_empty() {
        return Err("批次目标目录为空".into());
    }
    let dir = PathBuf::from(&dir_str);
    let date = meta.get("date").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let project = meta.get("project").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let month = meta.get("month").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let building = meta.get("building").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let tenant = meta.get("tenant").and_then(|v| v.as_str()).unwrap_or("").to_string();

    meta["started_once"] = json!(true);
    meta["task_id"] = json!(task_id.clone());
    write_meta(&bdir, &meta)?;

    let context = json!({
        "batch_id": batch_id,
        "upload_kind": kind,
        "project": project,
        "month": month,
        "date": date,
        "building": building,
        "tenant": tenant,
        "total_pending": pending_seqs.len(),
    });

    let data_dir_c = data_dir.to_path_buf();
    let bdir_c = bdir.clone();
    let bid_c = batch_id.to_string();
    let include_extra_failed = mode != "failed";

    tasks.spawn_as(Some(&task_id), &label, "upload", context, move |handle| {
        let result = run_batch_worker(
            &bdir_c,
            &data_dir_c,
            &bid_c,
            &kind,
            &dir,
            &date,
            &ds,
            &daily_hash_cache,
            photo_epoch.as_ref(),
            sync.as_ref(),
            handle,
            include_extra_failed,
        );
        match result {
            Ok(out) => {
                let failed_arr = out.get("failed").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                let saved = out.get("saved").and_then(|v| v.as_u64()).unwrap_or(0);
                let duplicates = out.get("duplicates").and_then(|v| v.as_u64()).unwrap_or(0);
                let rem_pending = out.get("remaining_pending").and_then(|v| v.as_u64()).unwrap_or(0);
                let was_cancelled = handle.is_cancelled();
                if was_cancelled {
                    handle.fail_with_result("已停止", out);
                } else if !failed_arr.is_empty() {
                    if saved > 0 || duplicates > 0 {
                        handle.partial(out.clone(), format!("部分完成：新增 {saved} 张，{} 张未成功", failed_arr.len()));
                    } else {
                        let msg = format!("上传未完成：{} 张照片未成功（点详情可重试失败项）", failed_arr.len());
                        handle.fail_with_result(msg, out);
                    }
                } else if rem_pending > 0 {
                    handle.partial(out, format!("已处理一部分，还剩 {rem_pending} 张待继续"));
                } else {
                    let dup_note = if duplicates > 0 { format!("，重复跳过 {duplicates} 张") } else { String::new() };
                    handle.succeed(Some(out), format!("已完成：新增 {saved} 张{dup_note}"));
                }
            }
            Err(e) => {
                handle.fail(e);
            }
        }
        Ok(Value::Null)
    })?;

    Ok(json!({ "task": task_id, "batch_id": batch_id }))
}

fn run_batch_worker(
    bdir: &Path,
    data_dir: &Path,
    batch_id: &str,
    kind: &str,
    dir: &Path,
    date: &str,
    ds: &Arc<Mutex<itm_view::Dataset>>,
    daily_hash_cache: &Arc<Mutex<crate::daily::HashCache>>,
    photo_epoch: &AtomicU64,
    sync: Option<&Arc<crate::sync_service::SyncService>>,
    handle: &TaskHandle,
    include_extra_failed: bool,
) -> Result<Value, String> {
    let meta = read_meta(bdir)?;
    let label = meta.get("label").and_then(|v| v.as_str()).unwrap_or("上传照片").to_string();
    let items = meta.get("items").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let total_all = items.len();
    let pending_seqs: Vec<u64> = items
        .iter()
        .filter(|it| it.get("status").and_then(|s| s.as_str()) == Some("pending"))
        .filter_map(|it| it.get("seq").and_then(|s| s.as_u64()))
        .collect();
    let total_run = pending_seqs.len();

    // 本次运行的计数（返回给原页面 afterXxxChanged 做收尾/撤销，语义与旧单次上传一致）。
    let mut saved = 0usize;
    let mut names: Vec<String> = Vec::new();
    let mut saved_items: Vec<Value> = Vec::new();
    let mut duplicates = 0usize;
    let mut duplicate_names: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let mut failed_items: Vec<Value> = Vec::new();
    let extra_failed: Vec<String> = meta
        .get("extra_failed")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .map(|x| match x {
                    Value::String(s) => s.clone(),
                    Value::Object(_) => {
                        let n = x.get("name").and_then(|v| v.as_str()).unwrap_or("照片");
                        let r = x.get("error").or_else(|| x.get("reason")).and_then(|v| v.as_str()).unwrap_or("上传失败");
                        format!("{n}：{r}")
                    }
                    other => other.to_string(),
                })
                .collect()
        })
        .unwrap_or_default();
    let extra_failed_count = if include_extra_failed { extra_failed.len() } else { 0 };
    let skipped_unsupported = if include_extra_failed { meta.get("non_image_skip").and_then(|v| v.as_u64()).unwrap_or(0) as usize } else { 0 };

    let Ok(blobs) = itm_sync::blob::BlobStore::new(&data_dir.join("blobs")) else {
        return Err("照片存储目录初始化失败".into());
    };

    handle.detail(format!("✓ 照片已暂存就绪，共 {total_all} 张待处理（本次处理 {total_run} 张）"));

    let mut processed_run = 0usize;
    let mut stopped_early = false;
    for seq in &pending_seqs {
        if handle.is_cancelled() {
            stopped_early = true;
            break;
        }
        // 找到当前项快照
        let item_opt = {
            let m = read_meta(bdir)?;
            m.get("items").and_then(|v| v.as_array()).and_then(|arr| {
                arr.iter().find(|it| it.get("seq").and_then(|s| s.as_u64()) == Some(*seq)).cloned()
            })
        };
        let Some(item) = item_opt else { continue };
        let orig_name = item.get("orig_name").and_then(|v| v.as_str()).unwrap_or("photo.jpg").to_string();
        let file_name = item.get("file_name").and_then(|v| v.as_str()).unwrap_or("").to_string();
        // 暂存文件名仅允许纯文件名（防 meta 损坏后被构造路径穿越）。
        if Path::new(&file_name).file_name().map(|f| f.to_string_lossy().to_string()) != Some(file_name.clone()) {
            failed.push(format!("{orig_name}：暂存文件路径异常"));
            continue;
        }
        let bytes_res = std::fs::read(bdir.join(&file_name));
        let outcome = match bytes_res {
            Ok(bytes) if kind == "daily" => store_one_daily(ds, daily_hash_cache, &blobs, dir, date, &orig_name, &bytes),
            Ok(bytes) => store_one_standard(ds, &blobs, dir, &orig_name, &bytes),
            Err(e) => SingleUploadOutcome::Failed { reason: format!("{orig_name}：读取暂存照片失败：{e}") },
        };

        let detail_line = match &outcome {
            SingleUploadOutcome::Added { actual_name, hash } => {
                saved += 1;
                names.push(actual_name.clone());
                saved_items.push(json!({ "name": actual_name, "hash": hash }));
                format!("✓ 已加入：{actual_name}")
            }
            SingleUploadOutcome::Duplicate { label: dup } => {
                duplicates += 1;
                duplicate_names.push(dup.clone());
                if dup != &orig_name && !dup.is_empty() {
                    format!("↷ 重复跳过：{orig_name}（与已有「{dup}」内容相同）")
                } else {
                    format!("↷ 重复跳过：{orig_name}（已有相同内容的照片）")
                }
            }
            SingleUploadOutcome::Failed { reason } => {
                failed.push(reason.clone());
                failed_items.push(json!({ "seq": seq, "name": orig_name, "reason": reason }));
                format!("✗ {reason}")
            }
        };
        processed_run += 1;

        // 更新 meta 中对应 seq 项状态并原子落盘（断电最多丢当前未写完的 1 张，重跑会被去重兜底不会重复）。
        {
            let mut m = read_meta(bdir).unwrap_or_else(|_| meta.clone());
            if let Some(arr) = m.get_mut("items").and_then(|v| v.as_array_mut()) {
                if let Some(slot) = arr.iter_mut().find(|it| it.get("seq").and_then(|s| s.as_u64()) == Some(*seq)) {
                    match &outcome {
                        SingleUploadOutcome::Added { actual_name, .. } => {
                            slot["status"] = json!("saved");
                            slot["actual_name"] = json!(actual_name);
                            slot["error"] = json!("");
                        }
                        SingleUploadOutcome::Duplicate { label: dup } => {
                            slot["status"] = json!("duplicate");
                            slot["dup_label"] = json!(dup);
                            slot["error"] = json!("");
                        }
                        SingleUploadOutcome::Failed { reason } => {
                            slot["status"] = json!("failed");
                            slot["error"] = json!(reason);
                        }
                    }
                }
            }
            if let Err(e) = write_meta(bdir, &m) {
                crate::trace(&format!("批次 {batch_id} meta 写入失败（继续处理后续照片）：{e}"));
            }
        }

        // 成功或重复跳过后删除暂存字节副本；失败保留供重试。
        if !matches!(outcome, SingleUploadOutcome::Failed { .. }) {
            let _ = std::fs::remove_file(bdir.join(&file_name));
        }

        // 照片写后精确失效缓存并事件驱动通知同步（与原 photo_only 路径一致，不整库 reload）。
        if matches!(outcome, SingleUploadOutcome::Added { .. }) {
            photo_epoch.fetch_add(1, Ordering::SeqCst);
            itm_view::bump_photo_stats_epoch();
            itm_view::bump_rev();
            if let Some(s) = sync {
                s.notify_local_change();
            }
        }

        let pct = if total_run > 0 { ((processed_run as f64 / total_run as f64) * 100.0).round() as u8 } else { 100 };
        let phase = format!("已处理 {processed_run}/{total_run} 张 · 新增 {saved} · 重复 {duplicates} · 失败 {}", failed.len() + extra_failed_count);
        handle.step(phase, Some(pct), Some(detail_line));
    }

    // 统计整个批次当前的 pending 剩余数（未传/被取消剩下的）。
    let final_meta = read_meta(bdir).unwrap_or_else(|_| meta.clone());
    let final_items = final_meta.get("items").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let remaining_pending = final_items
        .iter()
        .filter(|it| it.get("status").and_then(|s| s.as_str()) == Some("pending"))
        .count();

    let cancelled_now = handle.is_cancelled() || stopped_early;
    // 没有任何失败且没有剩余未传：整批干净结束，删除整个暂存目录，绝不残留垃圾。
    let counted_extra = if include_extra_failed { extra_failed.len() } else { 0 };
    if !cancelled_now && failed.is_empty() && counted_extra == 0 && remaining_pending == 0 {
        // 二次核对 meta 中没有 failed（例如上次失败项本次已重试成功）。
        let has_any_failed = final_items.iter().any(|it| it.get("status").and_then(|s| s.as_str()) == Some("failed"));
        if !has_any_failed {
            let _ = std::fs::remove_dir_all(bdir);
        }
    }

    // 若因为已删除目录而读不到磁盘也没关系；把上下文定位字段一并返回，供前端「去处理/重试/撤销」使用。
    let _ = label;
    let mut all_failed = failed.clone();
    if include_extra_failed {
        all_failed.extend(extra_failed.iter().cloned());
    }
    Ok(json!({
        "saved": saved,
        "names": names,
        "photos": names,
        "saved_items": saved_items,
        "duplicates": duplicates,
        "duplicate_names": duplicate_names,
        "failed": all_failed,
        "run_failed": failed,
        "failed_items": failed_items,
        "failed_count_total": failed.len() + extra_failed_count,
        "remaining_pending": remaining_pending,
        "cancelled": cancelled_now,
        "batch_id": batch_id,
        "skippedUnsupported": skipped_unsupported,
        "batch_cleaned": !bdir.exists(),
    }))
}

/// 查询批次详情（含逐张实时状态与失败原因），供任务详情弹窗展开看每一张照片。
pub fn batch_detail_json(data_dir: &Path, batch_id: &str) -> Result<Value, String> {
    if !is_safe_batch_id(batch_id) {
        return Err("批次号不合法".into());
    }
    let bdir = batch_dir(data_dir, batch_id);
    let meta = read_meta(&bdir)?;
    let items = meta.get("items").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let mut pending = 0usize;
    let mut saved_cnt = 0usize;
    let mut dup_cnt = 0usize;
    let mut fail_cnt = 0usize;
    for it in &items {
        match it.get("status").and_then(|s| s.as_str()).unwrap_or("") {
            "pending" => pending += 1,
            "saved" => saved_cnt += 1,
            "duplicate" => dup_cnt += 1,
            "failed" => fail_cnt += 1,
            _ => {}
        }
    }
    Ok(json!({
        "batch_id": batch_id,
        "label": meta.get("label").and_then(|v| v.as_str()).unwrap_or("上传照片"),
        "kind": meta.get("kind").and_then(|v| v.as_str()).unwrap_or("fire"),
        "project": meta.get("project").and_then(|v| v.as_str()).unwrap_or(""),
        "month": meta.get("month").and_then(|v| v.as_str()).unwrap_or(""),
        "date": meta.get("date").and_then(|v| v.as_str()).unwrap_or(""),
        "building": meta.get("building").and_then(|v| v.as_str()).unwrap_or(""),
        "tenant": meta.get("tenant").and_then(|v| v.as_str()).unwrap_or(""),
        "task_id": meta.get("task_id").and_then(|v| v.as_str()).unwrap_or(""),
        "summary": { "total": items.len(), "pending": pending, "saved": saved_cnt, "duplicate": dup_cnt, "failed": fail_cnt },
        "items": items,
    }))
}

/// 列出磁盘上仍有「未传 pending 项」且当前没有对应运行中任务的批次（供页面启动时提示一键继续）。
/// 只扫描 `data/tmp/photo-batches` 这一层目录，仅由前端启动或用户点击「检查未完成上传」时调用，不后台周期扫描。
pub fn list_unfinished_batches(data_dir: &Path, tasks: &TaskRegistry) -> Vec<Value> {
    let root = batches_root(data_dir);
    let Ok(rd) = std::fs::read_dir(&root) else { return Vec::new() };
    let mut out: Vec<(u64, Value)> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Ok(meta) = read_meta(&path) else { continue };
        let bid = meta.get("batch_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if !is_safe_batch_id(&bid) {
            continue;
        }
        let tid = meta.get("task_id").and_then(|v| v.as_str()).unwrap_or("");
        if !tid.is_empty() && tasks.is_running(tid) {
            continue; // 正在跑的任务已在活跃任务列表里展示，不重复出现。
        }
        let items = meta.get("items").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let pending = items.iter().filter(|it| it.get("status").and_then(|s| s.as_str()) == Some("pending")).count();
        if pending == 0 {
            continue;
        }
        let failed = items.iter().filter(|it| it.get("status").and_then(|s| s.as_str()) == Some("failed")).count();
        let created = meta.get("created_ms").and_then(|v| v.as_u64()).unwrap_or(0);
        out.push((created, json!({
            "batch_id": bid,
            "label": meta.get("label").and_then(|v| v.as_str()).unwrap_or("上传照片"),
            "kind": meta.get("kind").and_then(|v| v.as_str()).unwrap_or("fire"),
            "project": meta.get("project").and_then(|v| v.as_str()).unwrap_or(""),
            "month": meta.get("month").and_then(|v| v.as_str()).unwrap_or(""),
            "date": meta.get("date").and_then(|v| v.as_str()).unwrap_or(""),
            "building": meta.get("building").and_then(|v| v.as_str()).unwrap_or(""),
            "tenant": meta.get("tenant").and_then(|v| v.as_str()).unwrap_or(""),
            "pending": pending,
            "failed": failed,
            "total": items.len(),
            "created_ms": created,
        })));
    }
    out.sort_by(|a, b| b.0.cmp(&a.0));
    out.truncate(20);
    out.into_iter().map(|(_, v)| v).collect()
}

/// 用户确认放弃未传批次时删除暂存目录（绝不触碰已入库照片）。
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
    if !tid.is_empty() && tasks.is_running(tid) {
        return Err("该批次正在上传中，请先取消任务再丢弃未传照片".into());
    }
    let unhandled = meta
        .get("items")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter(|it| matches!(it.get("status").and_then(|s| s.as_str()), Some("pending" | "failed"))).count())
        .unwrap_or(0);
    std::fs::remove_dir_all(&bdir).map_err(|e| format!("清理暂存目录失败：{e}"))?;
    Ok(unhandled)
}
