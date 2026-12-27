//! 从每日巡检选择部分照片，关联到实测记录 / 承租月检的现场照片。
//!
//! 核心语义（与现有「按目录归属 + 按内容哈希汇总」架构严丝合缝）：
//! - 关联 = 把选中的照片以「原字节」写入目标记录的照片目录（`<项目ID>/<月份>/<楼栋ID|单位ID>`），
//!   绝不重编码像素：哈希与源照片完全一致，每日巡检页按哈希自动合并为同一张卡并标齐来源。
//! - 原照片仍留在每日巡检本页目录中：之后在实测/月检页删掉关联照片只删目标目录那一份（按 `(rel, hash)` 墓碑），
//!   不会误删每日巡检里的原件；报告、台账、照片包、双机照片同步自动生效，无需改库表或同步协议。
//! - 目标目录在发起请求时一次性解析并固定，后台任务运行途中切换项目/月份/楼栋绝不会写错目录。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::adapter::{resolve_fire_photo_dir, resolve_tenant_photo_dir, safe_photo_name, valid_month};
use crate::tasks::{TaskHandle, TaskRegistry};
use crate::upload_batch::{store_one_existing_bytes, SingleUploadOutcome};

/// 单次允许关联的照片数上限（与批量上传单批上限一致，防误操作撑爆队列）。
pub const MAX_LINK_ITEMS: usize = 2000;

static LINK_SEQ: AtomicUsize = AtomicUsize::new(1);

/// 校验并解析目标照片目录；返回 `(目录绝对路径, 规范楼栋名或单位名)`。
pub fn resolve_target(
    ds: &itm_view::Dataset,
    target_kind: &str,
    month: &str,
    building: &str,
    tenant: &str,
) -> Result<(PathBuf, String), String> {
    if ds.project_key.is_empty() {
        return Err("请先选择项目".into());
    }
    if !valid_month(month) {
        return Err("月份格式不正确（应为 YYYY-MM）".into());
    }
    match target_kind {
        "fire" => {
            if building.trim().is_empty() {
                return Err("请先选择楼栋".into());
            }
            let dir = resolve_fire_photo_dir(ds, &ds.project_key, month, building)
                .ok_or_else(|| "名册中找不到该楼栋，请先在「基础信息管理」中确认楼栋名单".to_string())?;
            let canonical_name = ds.inspections
                .iter()
                .find(|r| r.month == month && (r.building == building || r.building_id == building))
                .map(|r| r.building.clone())
                .or_else(|| ds.buildings.iter().find(|b| b.name == building || b.id == building).map(|b| b.name.clone()))
                .unwrap_or_else(|| building.trim().to_string());
            Ok((dir, canonical_name))
        }
        "tenant" => {
            if tenant.trim().is_empty() {
                return Err("请先选择承租单位".into());
            }
            let dir = resolve_tenant_photo_dir(ds, &ds.project_key, month, tenant)
                .ok_or_else(|| "名册中找不到该承租单位，请先在「基础信息管理」中确认承租名单".to_string())?;
            let canonical_name = ds.visits
                .iter()
                .find(|v| v.month == month && (v.tenant == tenant || v.tenant_id == tenant))
                .map(|v| v.tenant.clone())
                .or_else(|| ds.tenant_names.iter().find(|n| n.as_str() == tenant).cloned())
                .unwrap_or_else(|| tenant.trim().to_string());
            Ok((dir, canonical_name))
        }
        _ => Err("关联目标类型不正确（仅支持 fire 实测或 tenant 承租月检）".into()),
    }
}

/// 严格校验选择器传来的相对路径 `rel`（相对 data/photos，`/` 分隔），防 `..` 穿越与符号链接逃逸。
pub fn resolve_source_path(photos_root: &Path, rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty() || rel.len() > 1024 {
        return Err("照片位置参数不正确".into());
    }
    if rel.starts_with('/') || rel.contains('\\') || rel.contains(':') || rel.chars().any(|c| c.is_control()) {
        return Err("照片路径含有非法字符".into());
    }
    let segs: Vec<&str> = rel.split('/').collect();
    if segs.len() < 2 {
        return Err("照片路径层级不正确".into());
    }
    for s in &segs {
        if s.is_empty() || *s == "." || *s == ".." {
            return Err("照片路径包含非法目录段".into());
        }
    }
    let name = segs[segs.len() - 1];
    if safe_photo_name(name).is_none() {
        return Err("不是支持的图片文件名（仅支持 JPG/PNG/BMP）".into());
    }
    let mut full = photos_root.to_path_buf();
    for s in &segs {
        full.push(s);
    }
    if !full.is_file() {
        return Err("原照片已不在原位置（可能已被删除），请刷新后重选".into());
    }
    if let (Ok(canon_root), Ok(canon_src)) = (std::fs::canonicalize(photos_root), std::fs::canonicalize(&full)) {
        if !canon_src.starts_with(&canon_root) {
            return Err("照片路径越界，已拒绝".into());
        }
    } else {
        return Err("无法读取照片路径".into());
    }
    Ok(full)
}

/// 解析并去重请求体里的 `items: [{rel, hash}]`，返回 `(rel, expect_hash)` 列表。
pub fn parse_items(body: &Value) -> Result<Vec<(String, String)>, String> {
    let arr = body.get("items").and_then(|v| v.as_array())
        .ok_or_else(|| "请先选择要关联的照片".to_string())?;
    if arr.is_empty() {
        return Err("请先勾选要关联的照片".into());
    }
    if arr.len() > MAX_LINK_ITEMS {
        return Err(format!("一次最多关联 {MAX_LINK_ITEMS} 张照片，请分批选择"));
    }
    // 按 (rel, hash) 精确去重：完全相同的请求只跑一次；同一路径携带不同 hash 的条目各自独立校验，
    // 绝不静默丢弃（若携带的是过期/伪造 hash，会如实报「内容已变化」进入失败明细）。
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut out: Vec<(String, String)> = Vec::with_capacity(arr.len());
    for it in arr {
        let rel = it.get("rel").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if rel.is_empty() {
            return Err("存在缺少位置信息的照片，请刷新每日巡检后重新选择".into());
        }
        let hash_raw = it.get("hash").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_lowercase();
        if !hash_raw.is_empty() && (hash_raw.len() != 64 || !hash_raw.bytes().all(|b| b.is_ascii_hexdigit())) {
            return Err("照片哈希参数不正确".into());
        }
        if seen.insert((rel.clone(), hash_raw.clone())) {
            out.push((rel, hash_raw));
        }
    }
    Ok(out)
}

/// 启动后台关联任务（调用方须已持有 `request_lock` 或处于单线程测试上下文；本函数内不再锁 `request_lock`）。
/// 立即返回 `{ task, total, target_label }`，实际关联在独立线程执行并汇入任务中心。
pub fn start_link_task(
    data_dir: &Path,
    ds: &Arc<Mutex<itm_view::Dataset>>,
    photo_epoch: &Arc<AtomicU64>,
    sync: Option<&Arc<crate::sync_service::SyncService>>,
    tasks: &TaskRegistry,
    body: &Value,
) -> Result<Value, String> {
    let target_kind = body.get("target_kind").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let project = body.get("project").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let month = body.get("month").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let building = body.get("building").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let tenant = body.get("tenant").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let date = body.get("date").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if project.trim().is_empty() {
        return Err("请先选择项目".into());
    }
    let items = parse_items(body)?;

    let (dir, canonical_name, project_key, photos_root) = {
        let ds_g = ds.lock().unwrap_or_else(|e| e.into_inner());
        let (dir, cname) = resolve_target(&ds_g, &target_kind, &month, &building, &tenant)?;
        if dir.strip_prefix(&ds_g.photos_root).is_err() {
            return Err("目标照片目录不在程序照片库内，已拒绝写入".into());
        }
        (dir, cname, ds_g.project_key.clone(), ds_g.photos_root.clone())
    };
    let target_label = canonical_name.clone();

    // 二次核对目标目录第一段就是当前项目 key，杜绝跨项目串写。
    if !project_key.is_empty() && dir.strip_prefix(&photos_root).ok()
        .and_then(|p| p.components().next()).map(|c| c.as_os_str().to_string_lossy().to_string())
        .map(|top| top != project_key).unwrap_or(false)
    {
        return Err("目标项目与当前项目视图不一致，请刷新页面后重试".into());
    }

    let mut task_id = body.get("task").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if task_id.is_empty() {
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let n = LINK_SEQ.fetch_add(1, Ordering::SeqCst);
        task_id = format!("plk-{ms}-{n}");
    }
    // task_id 长度限制，避免恶意超长 id 撑爆任务表键
    if task_id.len() > 96 {
        return Err("任务号过长".into());
    }

    let label = format!("从每日巡检关联照片到「{target_label}」（{month}）");
    let context = json!({
        "target_kind": target_kind,
        "project": project,
        "month": month,
        "date": date,
        "building": if target_kind == "fire" { canonical_name.clone() } else { String::new() },
        "tenant": if target_kind == "tenant" { canonical_name.clone() } else { String::new() },
        "target_label": target_label,
        "total": items.len(),
    });

    // 重试载荷：只保留业务参数与条目（不含旧 task 号，重试时由前端/后端分配新任务号）。
    let clean_retry_body = json!({
        "project": project,
        "target_kind": target_kind,
        "month": month,
        "building": if target_kind == "fire" { canonical_name.as_str() } else { building.as_str() },
        "tenant": if target_kind == "tenant" { canonical_name.as_str() } else { tenant.as_str() },
        "date": date,
        "items": items.iter().map(|(rel, h)| json!({ "rel": rel, "hash": h })).collect::<Vec<_>>(),
    });

    let target_label_ret = target_label.clone();
    let total_items = items.len();
    let data_dir_c = data_dir.to_path_buf();
    let ds_c = ds.clone();
    let photo_epoch_c = photo_epoch.clone();
    let sync_c = sync.cloned();
    let kind_c = target_kind.clone();
    let month_c = month.clone();

    tasks.spawn_as(Some(&task_id), &label, "photo_link", context, move |handle| {
        handle.set_retry_payload(json!({ "body": clean_retry_body }));
        let out = run_worker(
            &data_dir_c, &ds_c, &photo_epoch_c, sync_c.as_ref(),
            &dir, &photos_root, &kind_c, &month_c, &target_label,
            &items, handle,
        );
        let failed_count = out.get("failed").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
        let saved = out.get("saved").and_then(|v| v.as_u64()).unwrap_or(0);
        let duplicates = out.get("duplicates").and_then(|v| v.as_u64()).unwrap_or(0);
        let was_cancelled = out.get("cancelled").and_then(|v| v.as_bool()).unwrap_or(false) || handle.is_cancelled();

        if was_cancelled {
            handle.fail_with_result("已停止", out);
        } else if failed_count > 0 {
            if saved > 0 || duplicates > 0 {
                handle.partial(out.clone(), format!("部分完成：新关联 {saved} 张，{failed_count} 张未成功"));
            } else {
                handle.fail_with_result(format!("关联未完成：{failed_count} 张照片未成功（可点重试或去对应页面处理）"), out);
            }
        } else {
            let dup_note = if duplicates > 0 { format!("，{duplicates} 张原本就有已跳过") } else { String::new() };
            handle.succeed(Some(out), format!("已关联 {saved} 张照片{dup_note}"));
        }
        Ok(Value::Null)
    })?;

    Ok(json!({
        "task": task_id,
        "total": total_items,
        "target_label": target_label_ret,
    }))
}

#[allow(clippy::too_many_arguments)]
fn run_worker(
    data_dir: &Path,
    ds: &Arc<Mutex<itm_view::Dataset>>,
    photo_epoch: &AtomicU64,
    sync: Option<&Arc<crate::sync_service::SyncService>>,
    dir: &Path,
    photos_root: &Path,
    target_kind: &str,
    month: &str,
    target_label: &str,
    items: &[(String, String)],
    handle: &TaskHandle,
) -> Value {
    let mut saved = 0usize;
    let mut names: Vec<String> = Vec::new();
    let mut saved_items: Vec<Value> = Vec::new();
    let mut duplicates = 0usize;
    let mut duplicate_names: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let mut failed_items: Vec<Value> = Vec::new();

    let blobs = itm_sync::blob::BlobStore::new(&data_dir.join("blobs")).ok();
    let total = items.len();
    let mut processed = 0usize;

    if blobs.is_none() {
        handle.detail("✗ 照片存储目录初始化失败，未能关联任何照片");
        return summary_json(
            saved, names, saved_items, duplicates, duplicate_names,
            items.iter().map(|(rel, _)| format!("{rel}：照片存储目录初始化失败")).collect(),
            Vec::new(), items.len(), true, target_kind, month, target_label,
        );
    }
    let blobs = blobs.unwrap();

    handle.detail(format!("✓ 开始关联到「{target_label}」，共 {total} 张待处理"));

    for (rel, expect_hash) in items {
        if handle.is_cancelled() {
            break;
        }
        let src_name = Path::new(rel).file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "photo.jpg".to_string());

        let outcome: SingleUploadOutcome = (|| {
            let src_path = resolve_source_path(photos_root, rel)
                .map_err(|e| format!("{src_name}：{e}"))?;
            let bytes = std::fs::read(&src_path)
                .map_err(|e| format!("{src_name}：读取原照片失败（{e}）"))?;
            if bytes.is_empty() {
                return Err(format!("{src_name}：原照片文件为空"));
            }
            // 先算哈希核对选中时的内容：若选择期间源图被旋转/覆盖过，宁可跳过提示重选，绝不关联错内容。
            let meta = blobs.put_bytes(&bytes)
                .map_err(|e| format!("{src_name}：写入同步对象库失败（{e}）"))?;
            if !expect_hash.is_empty() && !meta.hash.eq_ignore_ascii_case(expect_hash) {
                return Err(format!("{src_name}：照片内容已变化（可能在选择后被旋转或重新上传），请刷新每日巡检后重新勾选"));
            }
            Ok(store_one_existing_bytes(ds, &blobs, dir, &src_name, &bytes))
        })().unwrap_or_else(|reason| SingleUploadOutcome::Failed { reason });

        let detail_line = match outcome {
            SingleUploadOutcome::Added { actual_name, hash } => {
                saved += 1;
                names.push(actual_name.clone());
                saved_items.push(json!({ "name": actual_name, "hash": hash }));
                photo_epoch.fetch_add(1, Ordering::SeqCst);
                itm_view::bump_photo_stats_epoch();
                itm_view::bump_rev();
                if let Some(s) = sync {
                    s.notify_local_change();
                }
                format!("✓ 已关联：{src_name}")
            }
            SingleUploadOutcome::Duplicate { label: existing } => {
                duplicates += 1;
                duplicate_names.push(existing.clone());
                format!("↷ 跳过（「{target_label}」已有这张照片）：{src_name}（已有文件 {existing}）")
            }
            SingleUploadOutcome::Failed { reason } => {
                failed.push(reason.clone());
                failed_items.push(json!({ "rel": rel, "hash": expect_hash, "name": src_name, "reason": reason }));
                format!("✗ {reason}")
            }
        };

        processed += 1;
        let pct = if total > 0 { ((processed as f64 / total as f64) * 100.0).round() as u8 } else { 100 };
        let phase = format!("已关联处理 {processed}/{total} 张 · 新增 {saved} · 已存在跳过 {duplicates} · 失败 {}", failed.len());
        handle.step(phase, Some(pct), Some(detail_line));
    }

    let cancelled_now = handle.is_cancelled();
    summary_json(
        saved, names, saved_items, duplicates, duplicate_names,
        failed, failed_items, total, cancelled_now, target_kind, month, target_label,
    )
}

#[allow(clippy::too_many_arguments)]
fn summary_json(
    saved: usize,
    names: Vec<String>,
    saved_items: Vec<Value>,
    duplicates: usize,
    duplicate_names: Vec<String>,
    failed: Vec<String>,
    failed_items: Vec<Value>,
    total: usize,
    cancelled: bool,
    target_kind: &str,
    month: &str,
    target_label: &str,
) -> Value {
    json!({
        "saved": saved,
        "names": names,
        "photos": names,
        "saved_items": saved_items,
        "duplicates": duplicates,
        "duplicate_names": duplicate_names,
        "failed": failed,
        "failed_items": failed_items,
        "total": total,
        "cancelled": cancelled,
        "target_kind": target_kind,
        "month": month,
        "building": if target_kind == "fire" { target_label } else { "" },
        "tenant": if target_kind == "tenant" { target_label } else { "" },
        "target_label": target_label,
    })
}
