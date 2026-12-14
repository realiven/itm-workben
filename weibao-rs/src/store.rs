//! 数据层：项目/记录/照片（与 Python 版数据结构完全一致）
//!
//! 目录结构：
//!   data/projects/<项目名>.json            项目基础信息
//!   data/records/<项目名>/<月份>.json       每月实测记录
//!   data/photos/<项目名>/<月份>/<楼栋>/      照片归档
//!   data/tenant_base/<项目名>.json          承租单位名称 + 检查问题项
//!   data/tenant_records/<项目名>/<月份>.json 承租单位月检查记录
//!   data/tenant_photos/<项目名>/<月份>/<承租单位>/  问题照片
//!   data/standard_systems.json              标准系统库
//!   data/abnormal_phrases.json              常用异常短语
//!   data/logo.png                           封面 logo

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use image::ImageDecoder as _;

/// 一次导出任务的进度快照。前端用 task id 轮询，实现真实阶段进度。
#[derive(Clone)]
pub struct ExportTask {
    pub percent: u8,
    pub phase: String,
    pub detail: Vec<String>,
    pub done: bool,
    /// 用户在进度弹窗点了"停止生成"：各耗时循环看到后尽快收尾。
    pub cancelled: bool,
    pub error: String,
    pub started: u64,
    pub updated: u64,
}

pub struct AppState {
    pub root: PathBuf,
    /// 仅供本机单实例接管/退出接口使用的随机令牌。
    pub token: String,
    /// 开发/测试版实例（exe 名含 -dev / -test）：自动同步强制关闭，
    /// 并只在这样的实例上允许创建测试专用项目名。
    pub isolated: bool,
    write_lock: Mutex<()>,
    export_lock: Mutex<()>,
    /// 导出任务进度：key 是前端生成的 task id。导出接口本身仍是同步的，
    /// 前端在等待响应期间轮询 /api/export/progress 读取这里的阶段。
    export_tasks: Mutex<HashMap<String, ExportTask>>,
    pub sessions: crate::auth::Sessions,
    /// 最近一次有 HTTP 请求的 Unix 秒。内存守护靠它判断“真的没人用了”，
    /// 只在空闲时整理工作集，避免用户回来时页面被换出、点一下卡半天。
    last_activity: AtomicU64,
}

/// 当前 Unix 秒（内存守护/活动时间共用）。
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn make_instance_token(root: &Path) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut h = 0xcbf29ce484222325u64;
    for b in root.to_string_lossy().as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    for b in format!(":{}:{nanos}", std::process::id()).as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}{:016x}", nanos as u64)
}

/// 导出任务计时用的 Unix 秒。
fn export_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

// ---------- 按月忽略名单 ----------
//
// 楼栋和承租单位都可能「以前月份还没有、这个月才新增」。直接按当前名单统计
// 历史月份，会把新楼栋/新单位算成“未录入/未检查”，甚至导进报告。
// 忽略名单按月存放，只影响该月的统计和导出，不影响任何记录和照片：
//   项目 JSON：        "忽略楼栋": { "2026-10": ["风雨操场"] }
//   承租基础数据 JSON： "忽略单位": { "2026-10": ["某新商户"] }
pub const IGNORE_BUILDINGS: &str = "忽略楼栋";
pub const IGNORE_TENANTS: &str = "忽略单位";

/// 读取某个月的忽略名单（保持原顺序，去掉空值/重复）。
pub fn ignored_names(v: &Value, field: &str, month: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(arr) = v
        .get(field)
        .and_then(|m| m.get(month))
        .and_then(|a| a.as_array())
    {
        for item in arr {
            let Some(s) = item.as_str() else { continue };
            let s = s.trim();
            if !s.is_empty() && !out.iter().any(|x| x == s) {
                out.push(s.to_string());
            }
        }
    }
    out
}

/// 把名字加入指定月份的忽略名单。返回真正新增的条数。
pub fn add_ignored_names(v: &mut Value, field: &str, month: &str, names: &[String]) -> usize {
    if names.is_empty() || !v.is_object() {
        return 0;
    }
    let mut current = ignored_names(v, field, month);
    let mut added = 0;
    for name in names {
        let name = name.trim();
        if name.is_empty() || current.iter().any(|x| x == name) {
            continue;
        }
        current.push(name.to_string());
        added += 1;
    }
    if added > 0 {
        write_ignored_month(v, field, month, &current);
    }
    added
}

/// 忽略 / 恢复一个名字。返回该月最新的忽略名单。
pub fn set_ignored(
    v: &mut Value,
    field: &str,
    month: &str,
    name: &str,
    ignored: bool,
) -> Result<Vec<String>, String> {
    if !v.is_object() {
        return Err("数据格式异常（应为对象）".into());
    }
    let name = name.trim();
    if name.is_empty() {
        return Err("名称不能为空".into());
    }
    let mut current = ignored_names(v, field, month);
    if ignored {
        if !current.iter().any(|x| x == name) {
            current.push(name.to_string());
        }
    } else {
        current.retain(|x| x != name);
    }
    write_ignored_month(v, field, month, &current);
    Ok(current)
}

/// 只保留仍在名单里的名字（删除楼栋/单位后清掉过期忽略项）。
pub fn retain_ignored(v: &mut Value, field: &str, valid: &[String]) -> usize {
    let Some(months) = v.get(field).and_then(|x| x.as_object()).cloned() else {
        return 0;
    };
    let mut changed = 0;
    for (month, _) in months {
        let mut current = ignored_names(v, field, &month);
        let before = current.len();
        current.retain(|n| valid.iter().any(|x| x == n));
        if current.len() != before {
            changed += before - current.len();
            write_ignored_month(v, field, &month, &current);
        }
    }
    changed
}

/// 旧名字改名后，所有月份的忽略项一起跟过去。
pub fn rename_ignored(v: &mut Value, field: &str, old: &str, new: &str) -> usize {
    let Some(months) = v.get(field).and_then(|x| x.as_object()).cloned() else {
        return 0;
    };
    let mut changed = 0;
    for (month, _) in months {
        let mut current = ignored_names(v, field, &month);
        let mut hit = false;
        for item in current.iter_mut() {
            if item == old {
                *item = new.to_string();
                hit = true;
            }
        }
        if !hit {
            continue;
        }
        current.sort_by(|a, b| crate::store::name_cmp(a, b));
        current.dedup();
        write_ignored_month(v, field, &month, &current);
        changed += 1;
    }
    changed
}

/// 删除某名字在所有月份的忽略项（合并/删除楼栋后清理）。
pub fn remove_ignored(v: &mut Value, field: &str, name: &str) -> usize {
    let Some(months) = v.get(field).and_then(|x| x.as_object()).cloned() else {
        return 0;
    };
    let mut changed = 0;
    for (month, _) in months {
        let mut current = ignored_names(v, field, &month);
        let before = current.len();
        current.retain(|x| x != name);
        if current.len() != before {
            write_ignored_month(v, field, &month, &current);
            changed += 1;
        }
    }
    changed
}

/// 写入某个月的忽略数组；空数组时删掉该月键，保持文件干净。
fn write_ignored_month(v: &mut Value, field: &str, month: &str, names: &[String]) {
    let Some(root) = v.as_object_mut() else {
        return;
    };
    let entry = root.entry(field.to_string()).or_insert_with(|| json!({}));
    let Some(map) = entry.as_object_mut() else {
        return;
    };
    if names.is_empty() {
        map.remove(month);
        return;
    }
    map.insert(month.to_string(), json!(names));
}

/// 是否是开发/测试版：按 exe 文件名判断（itm-workben-dev.exe / itm-workben-test.exe）。
/// 这类实例永远不启动自动同步，避免测试项目顺着局域网写进真实电脑的数据。
pub fn is_test_build_name(file_stem: &str) -> bool {
    let s = file_stem.to_lowercase();
    s.contains("-dev") || s.contains("-test")
}

pub fn is_test_build() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().to_string()))
        .map(|s| is_test_build_name(&s))
        .unwrap_or(false)
}

/// 历次自动化测试使用的项目名。只认这些固定前缀/名字，真实项目不受影响。
pub fn is_test_project_name(name: &str) -> bool {
    let n = name.trim();
    let low = n.to_lowercase();
    low.starts_with("e2e_")
        || low.starts_with("e2e-")
        || low.starts_with("restore_a_")
        || low.starts_with("restore_b_")
        || low.starts_with("photo_e2e_")
        || low.starts_with("test_")
        || low.starts_with("tmp_")
        || low.starts_with("zz_ui测试")
        || n.starts_with("测试项目")
        || n == "台账单向测试"
        || n == "一致性测试项目"
        || n == "拆分测试"
        || n == "数据项目"
}

impl AppState {
    pub fn new(root: PathBuf) -> Self {
        let token = make_instance_token(&root);
        let sessions = crate::auth::Sessions::load(&root);
        let s = Self {
            root,
            token,
            isolated: is_test_build(),
            write_lock: Mutex::new(()),
            export_lock: Mutex::new(()),
            export_tasks: Mutex::new(HashMap::new()),
            sessions,
            last_activity: AtomicU64::new(now_secs()),
        };
        s.ensure_dirs();
        s
    }

    /// 每个 HTTP 请求打一次点，内存守护据此判断是否空闲。
    pub fn touch_activity(&self) {
        self.last_activity.store(now_secs(), Ordering::Relaxed);
    }

    pub fn idle_secs(&self) -> u64 {
        now_secs().saturating_sub(self.last_activity.load(Ordering::Relaxed))
    }

    /// 是否有重任务正在进行（导出/恢复会长时间持有这两个锁）。
    /// 内存守护看到有人在干活就不整理，避免把正在用的缓冲换出去。
    pub fn heavy_task_running(&self) -> bool {
        self.export_lock.try_lock().is_err() || self.write_lock.try_lock().is_err()
    }

    /// 导出过程中的临时图片落点（程序目录内，绝不写系统临时目录）。
    pub fn tmp_dir(&self) -> PathBuf {
        let d = crate::runtime::tmp_dir(&self.root);
        let _ = fs::create_dir_all(&d);
        d
    }

    /// 串行化“读-改-写”操作，避免多线程请求互相覆盖。
    pub fn lock_writes(&self) -> std::sync::MutexGuard<'_, ()> {
        self.write_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 导出会写同一个 docx 并生成缩略图缓存，必须串行，避免两个导出互相覆盖。
    pub fn lock_exports(&self) -> std::sync::MutexGuard<'_, ()> {
        self.export_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ---------- 导出任务进度 ----------

    /// 登记一个新导出任务；顺手清掉 5 分钟没有更新过的旧任务。
    pub fn export_task_begin(&self, task: Option<&str>) {
        let Some(task) = task.filter(|t| !t.is_empty()) else {
            return;
        };
        let now = export_now_secs();
        let mut m = self.export_tasks.lock().unwrap_or_else(|e| e.into_inner());
        m.retain(|_, t| now.saturating_sub(t.updated) < 300);
        m.insert(
            task.to_string(),
            ExportTask {
                percent: 1,
                phase: "准备中".into(),
                detail: Vec::new(),
                done: false,
                cancelled: false,
                error: String::new(),
                started: now,
                updated: now,
            },
        );
        // 再兜一层硬上限：极端情况下（比如脚本反复提交任务）也不让表无限长。
        while m.len() > 32 {
            let oldest = m
                .iter()
                .min_by_key(|(_, t)| t.updated)
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => {
                    m.remove(&k);
                }
                None => break,
            }
        }
    }

    /// 上报阶段与百分比。百分比只增不减，避免照片循环里出现回退。
    pub fn export_task_report(&self, task: Option<&str>, percent: u8, phase: &str) {
        let Some(task) = task.filter(|t| !t.is_empty()) else {
            return;
        };
        let mut m = self.export_tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = m.get_mut(task) {
            t.percent = t.percent.max(percent.min(99));
            t.phase = phase.to_string();
            t.updated = export_now_secs();
        }
    }

    /// 追加一行阶段明细（照片逐张推进等）。
    pub fn export_task_detail(&self, task: Option<&str>, detail: &str) {
        let Some(task) = task.filter(|t| !t.is_empty()) else {
            return;
        };
        let mut m = self.export_tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = m.get_mut(task) {
            t.detail.push(detail.to_string());
            if t.detail.len() > 100 {
                let drop_n = t.detail.len() - 100;
                t.detail.drain(0..drop_n);
            }
            t.updated = export_now_secs();
        }
    }

    /// 导出结束：成功补到 100%，失败保留真实停下的阶段并记录原因。
    pub fn export_task_finish(&self, task: Option<&str>, ok: bool, err: &str) {
        let Some(task) = task.filter(|t| !t.is_empty()) else {
            return;
        };
        let mut m = self.export_tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = m.get_mut(task) {
            if ok {
                t.percent = 100;
                t.phase = "完成".into();
            } else {
                t.error = err.to_string();
                t.phase = "失败".into();
            }
            t.done = true;
            t.updated = export_now_secs();
        }
    }

    /// 用户点"停止生成"：标记取消，导出循环下次检查时收尾。
    pub fn export_task_cancel(&self, task: &str) {
        if let Some(t) = self.export_tasks.lock().unwrap_or_else(|e| e.into_inner()).get_mut(task) {
            t.cancelled = true;
            t.updated = export_now_secs();
        }
    }

    pub fn export_task_is_cancelled(&self, task: Option<&str>) -> bool {
        let Some(task) = task.filter(|t| !t.is_empty()) else { return false };
        self.export_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(task)
            .map(|t| t.cancelled)
            .unwrap_or(false)
    }

    pub fn export_task_snapshot(&self, task: &str) -> Option<Value> {
        let now = export_now_secs();
        let mut m = self.export_tasks.lock().unwrap_or_else(|e| e.into_inner());
        // 已结束的任务保留 2 分钟供前端收尾查询，之后清掉。
        m.retain(|_, t| now.saturating_sub(t.updated) < 120);
        m.get(task).map(|t| {
            json!({
                "percent": t.percent,
                "phase": t.phase,
                "detail": t.detail,
                "done": t.done,
                "cancelled": t.cancelled,
                "error": t.error,
                "elapsed_secs": now.saturating_sub(t.started),
            })
        })
    }

    fn ensure_dirs(&self) {
        let _ = fs::create_dir_all(self.data_dir().join("projects"));
        let _ = fs::create_dir_all(self.data_dir().join("records"));
        let _ = fs::create_dir_all(self.data_dir().join("photos"));
        let _ = fs::create_dir_all(self.data_dir().join("tenant_base"));
        let _ = fs::create_dir_all(self.data_dir().join("tenant_records"));
        let _ = fs::create_dir_all(self.data_dir().join("tenant_photos"));
        let _ = fs::create_dir_all(self.data_dir().join("tenant_report_templates"));
        let _ = fs::create_dir_all(self.data_dir().join("ledger"));
    }

    pub fn data_dir(&self) -> PathBuf {
        self.root.join("data")
    }

    /// data/ 下的相对路径（同步墓碑用，统一用正斜杠）。
    fn rel_of_data(&self, p: &Path) -> Option<String> {
        p.strip_prefix(self.data_dir())
            .ok()
            .map(|r| r.to_string_lossy().replace('\\', "/"))
    }

    /// 删除单个文件后写一条墓碑，下一次同步对方才会跟着删。
    fn mark_deleted_file(&self, p: &Path, note: &str) {
        if let Some(rel) = self.rel_of_data(p) {
            crate::sync2::mark_deleted(&self.root, &[(rel, note.to_string())]);
        }
    }

    /// 递归收集某个目录/文件在 data/ 下的相对路径（删项目、改名时用）。
    /// 不收集 .thumbs 等缓存：它们本来就不参与同步。
    fn collect_rel_under(&self, p: &Path, note: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        fn rec(p: &Path, data: &Path, note: &str, out: &mut Vec<(String, String)>) {
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                return;
            };
            if matches!(name, ".thumbs" | ".sync" | "logs") {
                return;
            }
            if p.is_dir() {
                if let Ok(rd) = fs::read_dir(p) {
                    for e in rd.flatten() {
                        rec(&e.path(), data, note, out);
                    }
                }
            } else if p.is_file() {
                if let Ok(rel) = p.strip_prefix(data) {
                    out.push((rel.to_string_lossy().replace('\\', "/"), note.to_string()));
                }
            }
        }
        rec(p, &self.data_dir(), note, &mut out);
        out
    }

    /// 取 JSON 对象里某个数组字段的条目名（楼栋/承租单位/问题项）。
    fn list_item_keys(v: &Value, field: &str) -> Vec<String> {
        v.get(field)
            .and_then(|x| x.as_array())
            .map(|a| a.iter().map(crate::sync2::item_key_text).collect())
            .unwrap_or_default()
    }

    /// 保存时比较新旧条目，把“消失的条目”记成条目墓碑。
    /// 这样按条目合并时，删除的楼栋/承租单位不会被对方的旧文件带回来。
    fn note_removed_items(&self, file: &str, old: &[String], new: &[String], note: &str) {
        let removed: Vec<String> = old.iter().filter(|k| !new.contains(k)).cloned().collect();
        if !removed.is_empty() {
            crate::sync2::mark_item_deleted(&self.root, file, &removed, note);
        }
    }

    /// 去掉同步内部标记后再比较内容：`_同步时间`/`_字段时间` 不是业务内容，
    /// 不能因为它们存在就认为条目变了（否则每次保存都会刷新一遍时间）。
    fn strip_sync_meta(v: &mut Value) {
        match v {
            Value::Object(m) => {
                m.remove(crate::sync2::ITEM_TS);
                m.remove(crate::sync2::FIELD_TS);
                m.remove(crate::sync2::LEGACY_SYNCED);
                for (_, x) in m.iter_mut() {
                    Self::strip_sync_meta(x);
                }
            }
            Value::Array(a) => {
                for x in a.iter_mut() {
                    Self::strip_sync_meta(x);
                }
            }
            _ => {}
        }
    }

    /// 给每条记录写“最后修改时间”。合并时用条目时间判断
    /// “删除后对方是否又改过这一条”，不能拿整个文件的 mtime 代替——
    /// 否则对方只改了同文件里的另一条，也会把删掉的条目“复活”。
    fn stamp_record_map(old: Option<&Value>, data: &mut BTreeMap<String, Value>) {
        let now = crate::sync2::now_secs();
        let old_obj = old.and_then(|v| v.as_object());
        for (k, v) in data.iter_mut() {
            let old_v = old_obj.and_then(|o| o.get(k));
            let same = match (old_v, v.as_object()) {
                (Some(ov), Some(_)) => {
                    let mut a = ov.clone();
                    let mut b = v.clone();
                    Self::strip_sync_meta(&mut a);
                    Self::strip_sync_meta(&mut b);
                    a == b
                }
                _ => false,
            };
            let ts = if same {
                old_v
                    .and_then(|o| o.get(crate::sync2::ITEM_TS))
                    .and_then(|x| x.as_u64())
                    .unwrap_or(now)
            } else {
                now
            };
            if let Some(o) = v.as_object_mut() {
                o.insert(crate::sync2::ITEM_TS.into(), json!(ts));
            }
        }
    }

    /// 楼栋内部的细粒度时间：`处理情况` 的字段时间 + 每条异常自己的
    /// `_同步时间`。同步合并按这些时间判断“谁改得更晚”，用户把描述改短、
    /// 删半句或整句重写时，旧文本不会再被拼回来。
    fn stamp_record_fields(old: Option<&Value>, data: &mut BTreeMap<String, Value>) {
        let now = crate::sync2::now_secs();
        let old_obj = old.and_then(|v| v.as_object());
        for (bname, v) in data.iter_mut() {
            let old_b = old_obj.and_then(|o| o.get(bname));
            let Some(new_obj) = v.as_object_mut() else {
                continue;
            };
            let old_b_obj = old_b.and_then(|x| x.as_object());

            // 处理情况：变了就记 now，没变沿用旧时间（旧数据没有就不写）。
            {
                let same = old_b_obj
                    .map(|ob| ob.get("处理情况") == new_obj.get("处理情况"))
                    .unwrap_or(false);
                let ts = if same {
                    old_b_obj
                        .map(|ob| Self::field_ts_of(ob.get(crate::sync2::FIELD_TS), "处理情况"))
                        .unwrap_or(0)
                } else if old_b_obj.is_some() {
                    now
                } else {
                    0
                };
                if ts > 0 {
                    Self::set_field_ts(new_obj, "处理情况", ts);
                }
            }

            let old_systems: Vec<Value> = old_b
                .and_then(|x| x.get("系统"))
                .and_then(|x| x.as_array())
                .cloned()
                .unwrap_or_default();
            let Some(systems) = new_obj.get_mut("系统").and_then(|x| x.as_array_mut()) else {
                continue;
            };
            for sys in systems.iter_mut() {
                let sname = sys
                    .get("名称")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let old_anoms: Vec<Value> = old_systems
                    .iter()
                    .find(|x| x.get("名称").and_then(|n| n.as_str()).unwrap_or("") == sname)
                    .and_then(|x| x.get("异常"))
                    .and_then(|x| x.as_array())
                    .cloned()
                    .unwrap_or_default();
                let Some(anoms) = sys.get_mut("异常").and_then(|x| x.as_array_mut()) else {
                    continue;
                };
                for a in anoms.iter_mut() {
                    let key = crate::sync2::item_key_text(a);
                    let old_a = old_anoms
                        .iter()
                        .find(|x| crate::sync2::item_key_text(x) == key);
                    let same = old_a
                        .map(|oa| {
                            let mut x = oa.clone();
                            let mut y = a.clone();
                            Self::strip_sync_meta(&mut x);
                            Self::strip_sync_meta(&mut y);
                            x == y
                        })
                        .unwrap_or(false);
                    let ts = if same {
                        old_a
                            .and_then(|x| x.get(crate::sync2::ITEM_TS))
                            .and_then(|x| x.as_u64())
                            .unwrap_or(0)
                    } else {
                        now
                    };
                    if ts > 0 {
                        if let Some(o) = a.as_object_mut() {
                            o.insert(crate::sync2::ITEM_TS.into(), json!(ts));
                        }
                    }
                }
            }
        }
    }

    fn field_ts_of(m: Option<&Value>, field: &str) -> u64 {
        m.and_then(|x| x.as_object())
            .and_then(|x| x.get(field))
            .and_then(|x| x.as_u64())
            .unwrap_or(0)
    }

    fn set_field_ts(o: &mut serde_json::Map<String, Value>, field: &str, ts: u64) {
        let entry = o
            .entry(crate::sync2::FIELD_TS)
            .or_insert_with(|| json!({}));
        if !entry.is_object() {
            *entry = json!({});
        }
        if let Some(m) = entry.as_object_mut() {
            let old = m.get(field).and_then(|x| x.as_u64()).unwrap_or(0);
            if ts >= old {
                m.insert(field.to_string(), json!(ts));
            }
        }
    }

    /// 保存记录时把“被删掉的异常项”记成墓碑，避免同步时被对方带回来。
    fn note_removed_anomalies(&self, file: &str, old: Option<&Value>, data: &BTreeMap<String, Value>) {
        let Some(old_obj) = old.and_then(|v| v.as_object()) else {
            return;
        };
        let keys_of = |rec: &Value| -> Vec<(String, String)> {
            let mut out = Vec::new();
            for sys in rec
                .get("系统")
                .and_then(|x| x.as_array())
                .map(|a| a.as_slice())
                .unwrap_or(&[])
            {
                let sname = sys
                    .get("名称")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                for a in sys
                    .get("异常")
                    .and_then(|x| x.as_array())
                    .map(|a| a.as_slice())
                    .unwrap_or(&[])
                {
                    out.push((sname.clone(), crate::sync2::item_key_text(a)));
                }
            }
            out
        };
        let mut removed: Vec<String> = Vec::new();
        for (bname, ov) in old_obj {
            let new_anoms = data.get(bname).map(|v| keys_of(v)).unwrap_or_default();
            for (sname, id) in keys_of(ov) {
                if !new_anoms.iter().any(|(s, i)| s == &sname && i == &id) {
                    removed.push(crate::sync2::anomaly_tomb_key(bname, &sname, &id));
                }
            }
        }
        if !removed.is_empty() {
            crate::sync2::mark_item_deleted(&self.root, file, &removed, "删除实测异常项");
        }
    }

    /// 数组类清单（楼栋/承租单位/检查问题项）逐项记录时间，写到 `_同步时间` 里。
    fn stamp_list_times(old: Option<&Value>, data: &mut Value, fields: &[&str]) {
        let now = crate::sync2::now_secs();
        for field in fields {
            let old_keys = old
                .map(|v| Self::list_item_keys(v, field))
                .unwrap_or_default();
            let new_keys = Self::list_item_keys(data, field);
            let old_times = old
                .and_then(|v| v.get(crate::sync2::ITEM_TS))
                .and_then(|m| m.get(*field));
            let mut times = serde_json::Map::new();
            for k in new_keys {
                let ts = if old_keys.contains(&k) {
                    old_times
                        .and_then(|m| m.get(&k))
                        .and_then(|x| x.as_u64())
                        .unwrap_or(now)
                } else {
                    now
                };
                times.insert(k, json!(ts));
            }
            if let Some(o) = data.as_object_mut() {
                if !o.contains_key(crate::sync2::ITEM_TS) {
                    o.insert(crate::sync2::ITEM_TS.into(), json!({}));
                }
                if let Some(Value::Object(m)) = o.get_mut(crate::sync2::ITEM_TS) {
                    m.insert(field.to_string(), Value::Object(times));
                }
            }
        }
    }

    pub fn outputs_dir(&self) -> PathBuf {
        let d = self.root.join("outputs");
        let _ = fs::create_dir_all(&d);
        d
    }

    // ---------- 文件名安全化（同 Python _safe） ----------

    pub fn safe(name: &str) -> String {
        let mut out = String::new();
        for ch in name.chars() {
            // Windows 文件名非法字符 + 控制字符
            if ch.is_control() || matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            {
                out.push('_');
            } else {
                out.push(ch);
            }
        }
        // Windows 会忽略结尾的点和空格，去掉避免不同名字落到同一个文件
        let mut t = out.trim().to_string();
        while t.ends_with('.') || t.ends_with(' ') {
            t.pop();
        }
        if t.is_empty() {
            "未命名".to_string()
        } else if is_windows_reserved(&t) {
            format!("_{t}")
        } else {
            t
        }
    }

    // ---------- 原子写入 ----------

    /// 同目录临时文件 + 写入/刷盘 + rename 覆盖。
    /// 读取方只会看到完整的旧文件或完整的新文件，不会看到半个 JSON。
    fn write_text_atomic(path: &Path, text: &str) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let fname = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "data.json".into());
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp = path.with_file_name(format!(".{fname}.tmp-{}-{stamp}", std::process::id()));
        let write_result = (|| -> std::io::Result<()> {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            drop(f);
            fs::rename(&tmp, path)
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&tmp);
        } else {
            // 本机数据有变化：让对端尽快来拉（近实时同步）。
            crate::sync2::signal_local_change();
        }
        write_result
    }

    /// 对外：把 JSON 值原子写入指定文件（标准库/短语等使用）。
    pub fn write_json_atomic(path: &Path, value: &Value) -> std::io::Result<()> {
        let text = serde_json::to_string_pretty(value)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        Self::write_text_atomic(path, &text)
    }

    // ---------- 备份恢复 ----------

    /// 从 zip 备份恢复 data 目录。
    /// 先完整解压到临时目录并校验，全部成功后才替换现有 data；
    /// 旧 data 会保留在 backups/data_before_last_restore，便于误恢复时回退。
    pub fn restore_backup_from_zip(&self, zip_path: &Path) -> Result<String, String> {
        let file = fs::File::open(zip_path).map_err(|e| format!("打开备份失败：{e}"))?;
        let mut archive =
            zip::ZipArchive::new(file).map_err(|e| format!("备份不是有效的 zip：{e}"))?;
        if archive.is_empty() {
            return Err("备份文件为空".into());
        }

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let staging = self.root.join(format!(".restore_staging_{stamp}"));
        let staging_data = staging.join("data");
        fs::create_dir_all(&staging_data).map_err(|e| format!("创建恢复临时目录失败：{e}"))?;

        let extract = (|| -> Result<(), String> {
            const MAX_TOTAL: u64 = 8 * 1024 * 1024 * 1024;
            const MAX_ENTRIES: usize = 20_000;
            if archive.len() > MAX_ENTRIES {
                return Err("备份内文件过多".into());
            }
            let mut total: u64 = 0;
            let mut actual: u64 = 0;
            for i in 0..archive.len() {
                let mut entry = archive
                    .by_index(i)
                    .map_err(|e| format!("读取备份条目失败：{e}"))?;
                let raw_name = entry.name().to_string();
                if raw_name.contains('\\') || raw_name.contains(':') {
                    return Err("备份内包含非法路径".into());
                }
                let rel = entry
                    .enclosed_name()
                    .ok_or_else(|| "备份内包含非法路径".to_string())?;
                let rest = match rel.strip_prefix("data") {
                    Ok(p) => p,
                    Err(_) => match rel.strip_prefix("维保数据") {
                        Ok(p) => p,
                        Err(_) => {
                            return Err(format!("备份内包含未知目录：{raw_name}"));
                        }
                    },
                };
                if rest
                    .components()
                    .any(|c| !matches!(c, std::path::Component::Normal(_)))
                {
                    return Err("备份内包含非法路径".into());
                }
                if let Some(mode) = entry.unix_mode() {
                    if mode & 0o170000 == 0o120000 {
                        return Err("备份内包含符号链接".into());
                    }
                }
                // 按“声明大小”先拦一道；后面还会按实际写出的字节再算，
                // 防止 zip 头伪造小尺寸、实际解压成超大文件把磁盘写满。
                total = total.saturating_add(entry.size());
                if total > MAX_TOTAL {
                    return Err("备份解压后超过 8GB".into());
                }
                let target = staging_data.join(rest);
                if entry.is_dir() {
                    fs::create_dir_all(&target).map_err(|e| format!("创建目录失败：{e}"))?;
                } else {
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
                    }
                    let mut out =
                        fs::File::create(&target).map_err(|e| format!("写入文件失败：{e}"))?;
                    let written = std::io::copy(&mut entry, &mut out)
                        .map_err(|e| format!("解压文件失败：{e}"))?;
                    actual = actual.saturating_add(written);
                    if actual > MAX_TOTAL {
                        return Err("备份解压后超过 8GB".into());
                    }
                    out.sync_all().map_err(|e| format!("写入文件失败：{e}"))?;
                }
            }
            if !staging_data.join("projects").is_dir()
                && !staging_data.join("records").is_dir()
                && !staging_data.join("photos").is_dir()
            {
                return Err("备份里没有找到有效的数据目录".into());
            }
            Ok(())
        })();

        if let Err(e) = extract {
            let _ = fs::remove_dir_all(&staging);
            return Err(e);
        }

        // 拒绝恢复「更新版本程序导出的数据」，否则旧程序可能读不懂新结构，造成隐性损坏。
        let backup_ver = crate::schema::data_version(&staging);
        if backup_ver > crate::schema::CURRENT_DATA_VERSION {
            let _ = fs::remove_dir_all(&staging);
            return Err(format!(
                "备份的数据版本（v{}）高于当前程序支持的版本（v{}），请先升级程序再恢复。",
                backup_ver,
                crate::schema::CURRENT_DATA_VERSION
            ));
        }

        let data = self.data_dir();
        let backups = self.root.join("backups");
        fs::create_dir_all(&backups).map_err(|e| format!("创建备份目录失败：{e}"))?;
        let old = backups.join("data_before_last_restore");
        if old.exists() {
            fs::remove_dir_all(&old).map_err(|e| format!("清理旧恢复备份失败：{e}"))?;
        }
        if data.exists() {
            rename_retry(&data, &old, 4).map_err(|e| {
                let _ = fs::remove_dir_all(&staging);
                format!("当前数据目录被占用，恢复已取消：{e}")
            })?;
        }
        if let Err(e) = rename_retry(&staging_data, &data, 4) {
            if old.exists() {
                let _ = rename_retry(&old, &data, 4);
            }
            let _ = fs::remove_dir_all(&staging);
            return Err(format!("替换数据目录失败：{e}"));
        }
        let _ = fs::remove_dir_all(&staging);
        self.ensure_dirs();
        Ok("备份已恢复；原数据保存在 backups/data_before_last_restore".into())
    }

    // ---------- 项目 ----------

    pub fn list_projects(&self) -> Vec<String> {
        let dir = self.data_dir().join("projects");
        let mut names: Vec<String> = fs::read_dir(&dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter_map(|e| {
                        let p = e.path();
                        if p.extension().map(|x| x == "json").unwrap_or(false) {
                            p.file_stem().map(|s| s.to_string_lossy().to_string())
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        names.sort_by(|a, b| name_cmp(a, b));
        names
    }

    /// 项目的磁盘占用：返回（记录文件数 + 照片文件数, 总字节数）。
    /// 只读统计，供「数据体检」判断哪些是自动化测试留下的空壳项目。
    pub fn project_usage(&self, name: &str) -> (usize, u64) {
        let safe = Self::safe(name);
        let mut files = 0usize;
        let mut bytes = 0u64;
        for dir in [
            self.data_dir().join("records").join(&safe),
            self.data_dir().join("photos").join(&safe),
        ] {
            let mut stack = vec![dir];
            while let Some(d) = stack.pop() {
                let Ok(rd) = fs::read_dir(&d) else { continue };
                for e in rd.filter_map(|e| e.ok()) {
                    let p = e.path();
                    match fs::metadata(&p) {
                        Ok(md) if md.is_dir() => stack.push(p),
                        Ok(md) => {
                            files += 1;
                            bytes += md.len();
                        }
                        Err(_) => {}
                    }
                }
            }
        }
        (files, bytes)
    }

    pub fn project_path(&self, name: &str) -> PathBuf {
        self.data_dir()
            .join("projects")
            .join(format!("{}.json", Self::safe(name)))
    }

    pub fn load_project(&self, name: &str) -> Result<Value, String> {
        let p = self.project_path(name);
        let text = match fs::read_to_string(&p) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err("项目不存在".into()),
            Err(e) => return Err(format!("读取项目失败：{e}")),
        };
        let mut v: Value = serde_json::from_str(&text)
            .map_err(|e| format!("项目数据损坏（{}）：{e}", p.display()))?;
        // 楼栋统一按名称排序（资源管理器同款），新增/删除后顺序不跳来跳去
        sort_project_buildings(&mut v);
        Ok(v)
    }

    pub fn save_project(&self, name: &str, data: &Value) -> std::io::Result<()> {
        let p = self.project_path(name);
        // 已存在的项目文件如果无法解析，绝不覆盖，避免把损坏文件“洗掉”。
        let mut old_v: Option<Value> = None;
        if p.exists() {
            let old = fs::read_to_string(&p)?;
            let v: Value = serde_json::from_str(&old).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("现有项目文件已损坏，拒绝覆盖：{e}"),
                )
            })?;
            let file = self.rel_of_data(&p).unwrap_or_default();
            self.note_removed_items(
                &file,
                &Self::list_item_keys(&v, "楼栋"),
                &Self::list_item_keys(data, "楼栋"),
                "删除项目楼栋",
            );
            old_v = Some(v);
        }
        let mut out = data.clone();
        Self::stamp_list_times(old_v.as_ref(), &mut out, &["楼栋"]);
        Self::write_json_atomic(&p, &out)
    }

    pub fn delete_project(&self, name: &str) -> Result<String, String> {
        let project_json = self.project_path(name);
        if !project_json.exists() {
            return Err("项目不存在".into());
        }
        let stamp = crate::api_now_stamp();
        let trash = self
            .root
            .join("backups")
            .join("deleted_projects")
            .join(format!("{}_{}", Self::safe(name), stamp));
        fs::create_dir_all(&trash).map_err(|e| format!("创建回收站目录失败：{e}"))?;

        let items: Vec<(PathBuf, &str)> = vec![
            (project_json.clone(), "project.json"),
            (
                self.data_dir().join("records").join(Self::safe(name)),
                "records",
            ),
            (
                self.data_dir().join("photos").join(Self::safe(name)),
                "photos",
            ),
            (self.tenant_base_path(name), "tenant_base.json"),
            (
                self.data_dir()
                    .join("tenant_records")
                    .join(Self::safe(name)),
                "tenant_records",
            ),
            (
                self.data_dir().join("tenant_photos").join(Self::safe(name)),
                "tenant_photos",
            ),
            (
                self.tenant_template_path(name),
                "tenant_report_template.json",
            ),
            (
                self.data_dir()
                    .join("ledger")
                    .join(format!("{}.json", Self::safe(name))),
                "ledger.json",
            ),
        ];

        // 导出报告的文件名以「项目名称」开头（不是文件夹名），两者可能不同；
        // 删除项目时必须一并归档，否则客户现场照片会永久留在 outputs/ 里。
        let display_name = std::fs::read_to_string(&project_json)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| {
                v.get("项目名称")
                    .and_then(|x| x.as_str())
                    .map(|x| x.to_string())
            })
            .unwrap_or_else(|| name.to_string());
        let mut prefixes = vec![Self::safe(name)];
        let p2 = Self::safe(&display_name);
        if !prefixes.contains(&p2) {
            prefixes.push(p2);
        }
        let mut items: Vec<(PathBuf, String)> =
            items.into_iter().map(|(p, l)| (p, l.to_string())).collect();
        if let Ok(rd) = fs::read_dir(self.outputs_dir()) {
            for e in rd.flatten() {
                let fname = e.file_name().to_string_lossy().to_string();
                // 精确匹配「项目名 + 报告名」：避免项目名互为前缀时误归档别人的报告
                let is_report = prefixes.iter().any(|p| {
                    ["实测记录", "承租单位月检查报告", "隐患台账"]
                        .iter()
                        .any(|m| fname.starts_with(&format!("{p}{m}")))
                });
                if is_report
                    && (fname.to_lowercase().ends_with(".docx")
                        || fname.to_lowercase().ends_with(".pdf")
                        || fname.to_lowercase().ends_with(".xlsx"))
                {
                    items.push((e.path(), format!("输出件/{fname}")));
                }
            }
        }

        let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
        // 项目文件被移出 data/ 后，同步对端不会自己知道；先把这些路径
        // 收集好，移动成功后再统一写墓碑（失败会回滚，不能提前标删）。
        let mut deleted_rels: Vec<(String, String)> = Vec::new();
        for (src, label) in items {
            if !src.exists() {
                continue;
            }
            if src.starts_with(self.data_dir()) {
                deleted_rels
                    .extend(self.collect_rel_under(&src, &format!("删除项目「{name}」：{label}")));
            }
            let dst = trash.join(&label);
            if let Some(parent) = dst.parent() {
                if fs::create_dir_all(parent).is_err() {
                    return Err(format!("创建回收站子目录失败：{}", parent.display()));
                }
            }
            if let Err(e) = fs::rename(&src, &dst) {
                for (from, to) in moved.iter().rev() {
                    let _ = fs::rename(to, from);
                }
                return Err(format!("删除项目失败（{}）：{e}", src.display()));
            }
            moved.push((src, dst));
        }
        crate::sync2::mark_deleted(&self.root, &deleted_rels);
        Ok(format!("项目已删除，数据已移入回收站：{}", trash.display()))
    }

    /// 把一个测试残留目录/文件移入回收站，并收集同步墓碑。
    fn archive_test_orphan(
        &self,
        src: &Path,
        label: &str,
        name: &str,
        stamp: &str,
        rels: &mut Vec<(String, String)>,
    ) -> bool {
        if !src.exists() {
            return false;
        }
        let dst = self
            .trash_dir()
            .join(format!("{}_测试残留_{}", Self::safe(name), stamp))
            .join(label);
        if let Some(parent) = dst.parent() {
            if fs::create_dir_all(parent).is_err() {
                return false;
            }
        }
        let before = rels.len();
        if src.starts_with(self.data_dir()) {
            rels.extend(self.collect_rel_under(src, &format!("清理测试残留「{name}」：{label}")));
        }
        if fs::rename(src, &dst).is_err() {
            rels.truncate(before);
            return false;
        }
        true
    }

    /// 启动自检：把历次自动化测试留下的项目、孤儿目录/台账移入回收站。
    /// 只认固定测试命名，真实项目一律不动；走常规删除通道（可恢复，并同步墓碑）。
    /// 返回 (清掉的项目, 清掉的残留目录/文件)。
    pub fn cleanup_test_residue(&self) -> (Vec<String>, Vec<String>) {
        let mut removed_projects = Vec::new();
        for name in self.list_projects() {
            if !is_test_project_name(&name) {
                continue;
            }
            if self.delete_project(&name).is_ok() {
                removed_projects.push(name);
            }
        }

        let data = self.data_dir();
        let stamp = crate::api_now_stamp();
        let mut removed_orphans: Vec<String> = Vec::new();
        let mut rels: Vec<(String, String)> = Vec::new();

        // 没有项目文件、只剩目录的残留（项目已删/测试脚本半途退出）
        for dir in ["records", "photos", "tenant_records", "tenant_photos"] {
            let root = data.join(dir);
            let Ok(rd) = fs::read_dir(&root) else { continue };
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if !is_test_project_name(&name) || self.project_path(&name).exists() {
                    continue;
                }
                if self.archive_test_orphan(&e.path(), dir, &name, &stamp, &mut rels) {
                    removed_orphans.push(format!("{dir}/{name}"));
                }
            }
        }

        // 同名 JSON：承租单位基础信息 / 台账 / 报告模板
        for (dir, label) in [
            ("tenant_base", "tenant_base.json"),
            ("ledger", "ledger.json"),
            ("tenant_report_templates", "tenant_report_template.json"),
        ] {
            let root = data.join(dir);
            let Ok(rd) = fs::read_dir(&root) else { continue };
            for e in rd.flatten() {
                let fname = e.file_name().to_string_lossy().to_string();
                let Some(name) = fname.strip_suffix(".json") else { continue };
                if !is_test_project_name(name) || self.project_path(name).exists() {
                    continue;
                }
                if self.archive_test_orphan(&e.path(), label, name, &stamp, &mut rels) {
                    removed_orphans.push(format!("{dir}/{fname}"));
                }
            }
        }

        if !rels.is_empty() {
            crate::sync2::mark_deleted(&self.root, &rels);
        }
        (removed_projects, removed_orphans)
    }

    // ---------- 回收站 ----------

    pub fn trash_dir(&self) -> PathBuf {
        self.root.join("backups").join("deleted_projects")
    }

    /// 列出回收站里的项目备份。
    /// 目录名格式为 `<项目名>_<YYYYMMDD_HHMMSS>`，这里拆开方便界面展示。
    pub fn list_trash(&self) -> Vec<Value> {
        let dir = self.trash_dir();
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(_) => return Vec::new(),
        };
        let mut out: Vec<Value> = rd
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .map(|e| {
                let entry = e.file_name().to_string_lossy().to_string();
                let path = e.path();
                // 统计体积，用户需要知道删掉的项目占多少空间
                let mut bytes: u64 = 0;
                let mut files: usize = 0;
                let mut stack = vec![path.clone()];
                while let Some(p) = stack.pop() {
                    if let Ok(rd) = fs::read_dir(&p) {
                        for f in rd.filter_map(|x| x.ok()) {
                            let fp = f.path();
                            if fp.is_dir() {
                                stack.push(fp);
                            } else if let Ok(m) = fs::metadata(&fp) {
                                bytes += m.len();
                                files += 1;
                            }
                        }
                    }
                }
                // 尽量还原项目原名与删除时间
                let (name, deleted_at) = split_trash_entry(&entry);
                json!({
                    "entry": entry,
                    "name": name,
                    "deleted_at": deleted_at,
                    "bytes": bytes,
                    "files": files,
                })
            })
            .collect();
        // 最近删除的排在前面
        out.sort_by(|a, b| {
            b.get("deleted_at")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .cmp(a.get("deleted_at").and_then(|v| v.as_str()).unwrap_or(""))
        });
        out
    }

    /// 永久删除回收站里的某个条目。拒绝越界路径。
    pub fn purge_trash_entry(&self, entry: &str) -> Result<String, String> {
        let name = Self::safe(entry);
        // 安全化后名字必须与原值一致，否则说明含有路径分隔符等危险字符
        if name != entry || entry.trim().is_empty() || entry == "." || entry == ".." {
            return Err("非法的回收站条目".into());
        }
        let target = self.trash_dir().join(&name);
        if !target.exists() {
            return Err("条目不存在".into());
        }
        // 再确认一次：必须是 trash 目录的直接子项，不能通过符号链接逃出去
        let canon_parent = fs::canonicalize(&target).map_err(|e| format!("解析路径失败：{e}"))?;
        let canon_trash =
            fs::canonicalize(self.trash_dir()).map_err(|e| format!("解析回收站目录失败：{e}"))?;
        if canon_parent.parent() != Some(canon_trash.as_path()) {
            return Err("拒绝删除回收站之外的数据".into());
        }
        fs::remove_dir_all(&target).map_err(|e| format!("删除失败：{e}"))?;
        Ok(format!("已永久删除：{entry}"))
    }

    /// 从回收站恢复一个项目：把删除时移走的文件原样放回。
    /// 同名项目已存在时拒绝（不覆盖现有数据）；恢复成功后摘掉删除墓碑，
    /// 否则下一轮同步会把刚恢复的文件又删掉。
    pub fn restore_trash_entry(&self, entry: &str) -> Result<String, String> {
        let name = Self::safe(entry);
        if name != entry || entry.trim().is_empty() || entry == "." || entry == ".." {
            return Err("非法的回收站条目".into());
        }
        let src = self.trash_dir().join(&name);
        if !src.is_dir() {
            return Err("条目不存在".into());
        }
        // 必须是回收站目录的直接子项，不能通过符号链接逃出去
        let canon_src = fs::canonicalize(&src).map_err(|e| format!("解析路径失败：{e}"))?;
        let canon_trash =
            fs::canonicalize(self.trash_dir()).map_err(|e| format!("解析回收站目录失败：{e}"))?;
        if canon_src.parent() != Some(canon_trash.as_path()) {
            return Err("拒绝恢复回收站之外的数据".into());
        }
        let (proj_name, _deleted_at) = split_trash_entry(entry);
        if proj_name.trim().is_empty() {
            return Err("无法识别项目名称".into());
        }
        if self.project_path(&proj_name).exists() {
            return Err(format!(
                "同名项目「{proj_name}」已存在，请先改名或删除后再恢复"
            ));
        }

        let data = self.data_dir();
        let safe = Self::safe(&proj_name);
        let mut pairs: Vec<(PathBuf, PathBuf)> = vec![
            (src.join("project.json"), self.project_path(&proj_name)),
            (src.join("records"), data.join("records").join(&safe)),
            (src.join("photos"), data.join("photos").join(&safe)),
            (
                src.join("tenant_base.json"),
                self.tenant_base_path(&proj_name),
            ),
            (
                src.join("tenant_records"),
                data.join("tenant_records").join(&safe),
            ),
            (
                src.join("tenant_photos"),
                data.join("tenant_photos").join(&safe),
            ),
            (
                src.join("tenant_report_template.json"),
                self.tenant_template_path(&proj_name),
            ),
            (
                src.join("ledger.json"),
                data.join("ledger").join(format!("{safe}.json")),
            ),
        ];
        // 导出报告放在 outputs/，删除时归到「输出件/」下
        if let Ok(rd) = fs::read_dir(src.join("输出件")) {
            for e in rd.flatten() {
                if e.path().is_file() {
                    pairs.push((e.path(), self.outputs_dir().join(e.file_name())));
                }
            }
        }

        let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
        let rollback = |moved: &[(PathBuf, PathBuf)]| {
            for (from, to) in moved.iter().rev() {
                let _ = fs::rename(to, from);
            }
        };
        for (from, to) in &pairs {
            if !from.exists() {
                continue;
            }
            if to.exists() {
                rollback(&moved);
                return Err(format!("目标位置已有同名内容：{}", to.display()));
            }
            if let Some(parent) = to.parent() {
                if let Err(e) = fs::create_dir_all(parent) {
                    rollback(&moved);
                    return Err(format!("创建目录失败（{}）：{e}", parent.display()));
                }
            }
            if let Err(e) = fs::rename(from, to) {
                rollback(&moved);
                return Err(format!("恢复失败（{}）：{e}", from.display()));
            }
            moved.push((from.clone(), to.clone()));
        }

        // 恢复出来的文件要把修改时间刷新为现在：对端可能还留着这次删除的
        // 墓碑，同步端用「文件比删除标记新」判断这是恢复而不是旧文件；
        // 不刷新的话，下一轮同步会按旧时间把刚恢复的文件又删掉。
        fn touch_tree(path: &Path) {
            let Ok(meta) = fs::metadata(path) else { return };
            if meta.is_dir() {
                if let Ok(rd) = fs::read_dir(path) {
                    for e in rd.flatten() {
                        touch_tree(&e.path());
                    }
                }
            } else if let Ok(f) = fs::OpenOptions::new().write(true).open(path) {
                let _ = f.set_modified(std::time::SystemTime::now());
            }
        }
        for (_, to) in &moved {
            touch_tree(to);
        }

        // 恢复出来的文件在 data/ 下的相对路径：这些墓碑要摘掉
        let mut rels: Vec<String> = Vec::new();
        for (_, to) in &moved {
            if to.is_dir() {
                rels.extend(
                    self.collect_rel_under(to, "")
                        .into_iter()
                        .map(|(rel, _)| rel),
                );
            } else if let Ok(rel) = to.strip_prefix(&data) {
                rels.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
        crate::sync2::clear_deleted(&self.root, &rels);
        let _ = fs::remove_dir_all(&src);
        Ok(format!("已恢复项目「{proj_name}」"))
    }

    // ---------- 承租单位基础数据 ----------

    pub fn tenant_template_path(&self, project: &str) -> PathBuf {
        self.data_dir()
            .join("tenant_report_templates")
            .join(format!("{}.json", Self::safe(project)))
    }

    fn tenant_base_path(&self, project: &str) -> PathBuf {
        self.data_dir()
            .join("tenant_base")
            .join(format!("{}.json", Self::safe(project)))
    }

    /// 承租单位基础数据：承租单位名称 + 检查问题项。
    /// 文件不存在时返回空结构，方便新项目直接开始配置。
    pub fn load_tenant_base(&self, project: &str) -> Result<Value, String> {
        let p = self.tenant_base_path(project);
        let text = match fs::read_to_string(&p) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(json!({"承租单位": [], "检查问题项": []}))
            }
            Err(e) => return Err(format!("读取承租单位基础数据失败：{e}")),
        };
        serde_json::from_str(&text)
            .map_err(|e| format!("承租单位基础数据损坏（{}）：{e}", p.display()))
    }

    pub fn save_tenant_base(&self, project: &str, data: &Value) -> std::io::Result<()> {
        let p = self.tenant_base_path(project);
        // 已损坏的文件不能被一次保存“洗掉”，否则用户无法排查。
        let mut old_v: Option<Value> = None;
        if p.exists() {
            let old = fs::read_to_string(&p)?;
            let v: Value = serde_json::from_str(&old).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("现有承租单位数据已损坏，拒绝覆盖：{e}"),
                )
            })?;
            let file = self.rel_of_data(&p).unwrap_or_default();
            self.note_removed_items(
                &file,
                &Self::list_item_keys(&v, "承租单位"),
                &Self::list_item_keys(data, "承租单位"),
                "删除承租单位",
            );
            self.note_removed_items(
                &file,
                &Self::list_item_keys(&v, "检查问题项"),
                &Self::list_item_keys(data, "检查问题项"),
                "删除检查问题项",
            );
            old_v = Some(v);
        }
        let mut out = data.clone();
        Self::stamp_list_times(old_v.as_ref(), &mut out, &["承租单位", "检查问题项"]);
        Self::write_json_atomic(&p, &out)
    }

    // ---------- 承租单位月检查记录 ----------

    fn tenant_records_dir(&self, project: &str) -> PathBuf {
        self.data_dir()
            .join("tenant_records")
            .join(Self::safe(project))
    }

    pub fn tenant_record_months(&self, project: &str) -> Vec<String> {
        let dir = self.tenant_records_dir(project);
        let mut months: Vec<String> = fs::read_dir(&dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter_map(|e| {
                        let p = e.path();
                        if p.extension().map(|x| x == "json").unwrap_or(false) {
                            p.file_stem().map(|s| s.to_string_lossy().to_string())
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        months.sort_by(|a, b| natural_cmp(a, b));
        months
    }

    fn tenant_record_path(&self, project: &str, month: &str) -> PathBuf {
        self.tenant_records_dir(project)
            .join(format!("{}.json", Self::safe(month)))
    }

    pub fn load_tenant_record(
        &self,
        project: &str,
        month: &str,
    ) -> Result<BTreeMap<String, Value>, String> {
        let p = self.tenant_record_path(project, month);
        let text = match fs::read_to_string(&p) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(e) => return Err(format!("读取承租单位检查记录失败：{e}")),
        };
        serde_json::from_str(&text)
            .map_err(|e| format!("承租单位检查记录损坏（{}）：{e}", p.display()))
    }

    pub fn save_tenant_record(
        &self,
        project: &str,
        month: &str,
        data: &BTreeMap<String, Value>,
    ) -> std::io::Result<()> {
        let p = self.tenant_record_path(project, month);
        let old_v: Option<Value> = fs::read_to_string(&p)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok());
        // 删除某个承租单位后，它的 key 会从文件里消失；记墓碑，
        // 否则另一台按条目合并时会把旧单位带回来。
        if let Some(Value::Object(obj)) = &old_v {
            let old_keys: Vec<String> = obj.keys().cloned().collect();
            let new_keys: Vec<String> = data.keys().cloned().collect();
            let file = self.rel_of_data(&p).unwrap_or_default();
            self.note_removed_items(&file, &old_keys, &new_keys, "删除承租单位月检查记录");
        }
        let mut out = data.clone();
        Self::stamp_record_map(old_v.as_ref(), &mut out);
        let text =
            serde_json::to_string_pretty(&out).map_err(|e| std::io::Error::other(e.to_string()))?;
        Self::write_text_atomic(&p, &text)
    }

    // ---------- 承租单位照片 ----------

    pub fn tenant_photo_dir(&self, project: &str, month: &str, tenant: &str) -> PathBuf {
        self.data_dir()
            .join("tenant_photos")
            .join(Self::safe(project))
            .join(Self::safe(month))
            .join(Self::safe(tenant))
    }

    pub fn list_tenant_photos(&self, project: &str, month: &str, tenant: &str) -> Vec<String> {
        let dir = self.tenant_photo_dir(project, month, tenant);
        let mut files: Vec<String> = fs::read_dir(&dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter_map(|e| {
                        let p = e.path();
                        let ext = p
                            .extension()
                            .map(|x| x.to_string_lossy().to_lowercase())
                            .unwrap_or_default();
                        if matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "bmp") {
                            p.file_name().map(|n| n.to_string_lossy().to_string())
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        files.sort_by(|a, b| name_cmp(a, b));
        files
    }

    pub fn tenant_photo_abs_path(
        &self,
        project: &str,
        month: &str,
        tenant: &str,
        filename: &str,
    ) -> PathBuf {
        self.tenant_photo_dir(project, month, tenant)
            .join(Self::safe(filename))
    }

    pub fn save_tenant_photo_bytes(
        &self,
        project: &str,
        month: &str,
        tenant: &str,
        filename: &str,
        data: &[u8],
    ) -> std::io::Result<PathBuf> {
        let dir = self.tenant_photo_dir(project, month, tenant);
        fs::create_dir_all(&dir)?;
        let base = Path::new(filename);
        let stem = Self::safe(
            &base
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "photo".into()),
        );
        let ext = base
            .extension()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_else(|| "jpg".into());
        // 文件名同样走 safe()：避免 a:b.jpg 在 NTFS 上写成备用数据流、列表里看不到
        let stem = Self::safe(&stem);
        let mut target = dir.join(format!("{stem}.{ext}"));
        let mut n = 1;
        while target.exists() {
            target = dir.join(format!("{stem} ({n}).{ext}"));
            n += 1;
        }
        // 先写临时文件再改名：中途失败不会留下截断的 JPEG
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp = dir.join(format!(".{stem}.{ext}.tmp-{}-{unique}", std::process::id()));
        if let Err(e) = fs::write(&tmp, data) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        // 新照片上传成功：按门铃让对端马上来拉。
        crate::sync2::signal_local_change();
        Ok(target)
    }

    pub fn delete_tenant_photo(&self, project: &str, month: &str, tenant: &str, filename: &str) {
        let src = self.tenant_photo_abs_path(project, month, tenant, filename);
        if let (Some(parent), Some(stem)) = (
            src.parent(),
            src.file_stem().map(|s| s.to_string_lossy().to_string()),
        ) {
            let cache_dir = parent.join(".thumbs");
            if let Ok(rd) = fs::read_dir(&cache_dir) {
                for e in rd.filter_map(|e| e.ok()) {
                    let name = e.file_name().to_string_lossy().to_string();
                    if name.starts_with(&format!("{stem}_")) {
                        let _ = fs::remove_file(e.path());
                    }
                }
            }
        }
        if fs::remove_file(&src).is_ok() {
            self.mark_deleted_file(&src, &format!("删除承租单位照片 {filename}"));
            crate::sync2::signal_local_change();
        }
    }

    /// 保持原图比例的缩略图（问题照片不能裁掉关键位置）
    pub fn tenant_fit_thumb(
        &self,
        project: &str,
        month: &str,
        tenant: &str,
        filename: &str,
        max_dim: u32,
    ) -> Option<PathBuf> {
        let dir = self.tenant_photo_dir(project, month, tenant);
        self.fit_thumb_at(&dir, filename, max_dim)
    }

    /// 重命名承租单位：基础信息、所有月记录 key、照片目录同步迁移。
    /// 采用名称迁移而不是引入稳定 ID，保持现有数据结构兼容。
    pub fn rename_tenant(&self, project: &str, old: &str, new: &str) -> Result<String, String> {
        let old = old.trim();
        let new = new.trim();
        if old.is_empty() {
            return Err("原承租单位名称为空".into());
        }
        if new.is_empty() {
            return Err("新名称不能为空".into());
        }
        if new.chars().count() > 80 {
            return Err("承租单位名称最多 80 字".into());
        }
        if old == new {
            return Ok(new.to_string());
        }
        self.load_project(project)?;

        let mut base = self.load_tenant_base(project)?;
        let units = base
            .get("承租单位")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if !units.iter().any(|v| v.as_str() == Some(old)) {
            return Err("承租单位不存在".into());
        }
        if units.iter().any(|v| v.as_str() == Some(new)) {
            return Err("已有同名承租单位".into());
        }
        let new_safe = Self::safe(new);
        for u in &units {
            if let Some(s) = u.as_str() {
                if s != old && Self::safe(s) == new_safe {
                    return Err(format!("「{s}」与新名称会映射到同一照片目录，请换一个名称"));
                }
            }
        }
        let old_safe = Self::safe(old);

        // 所有月份：记录月份 ∪ 照片目录月份
        let mut months = self.tenant_record_months(project);
        let photo_root = self
            .data_dir()
            .join("tenant_photos")
            .join(Self::safe(project));
        if let Ok(rd) = fs::read_dir(&photo_root) {
            for e in rd.filter_map(|e| e.ok()) {
                if e.path().is_dir() {
                    if let Some(name) = e.file_name().to_str() {
                        if !months.iter().any(|m| m == name) {
                            months.push(name.to_string());
                        }
                    }
                }
            }
        }

        // 预检：任何目标记录/目录已存在都先拒绝，避免半迁移。
        let mut rec_originals: Vec<(String, BTreeMap<String, Value>)> = Vec::new();
        let mut rec_updates: Vec<(String, BTreeMap<String, Value>)> = Vec::new();
        for m in &months {
            let recs = self.load_tenant_record(project, m)?;
            if recs.contains_key(new) {
                return Err(format!("{m} 已存在同名承租单位记录"));
            }
            if recs.contains_key(old) {
                let mut nr = recs.clone();
                let v = nr.remove(old).unwrap_or_else(|| json!({}));
                nr.insert(new.to_string(), v);
                rec_originals.push((m.clone(), recs));
                rec_updates.push((m.clone(), nr));
            }
        }
        let mut photo_moves: Vec<(PathBuf, PathBuf)> = Vec::new();
        if old_safe != new_safe {
            for m in &months {
                let from = photo_root.join(Self::safe(m)).join(&old_safe);
                let to = photo_root.join(Self::safe(m)).join(&new_safe);
                if from.exists() {
                    if to.exists() {
                        return Err(format!("{m} 的目标照片目录已存在：{}", to.display()));
                    }
                    photo_moves.push((from, to));
                }
            }
        }

        // 迁移照片目录
        let mut moved_photos: Vec<(PathBuf, PathBuf)> = Vec::new();
        for (from, to) in &photo_moves {
            if let Err(e) = fs::rename(from, to) {
                for (f, t) in moved_photos.iter().rev() {
                    let _ = fs::rename(t, f);
                }
                return Err(format!("迁移照片目录失败（{}）：{e}", from.display()));
            }
            moved_photos.push((from.clone(), to.clone()));
        }

        // 迁移所有月份记录
        for (m, nr) in &rec_updates {
            if let Err(e) = self.save_tenant_record(project, m, nr) {
                for (om, odata) in rec_originals.iter() {
                    let _ = self.save_tenant_record(project, om, odata);
                }
                for (f, t) in moved_photos.iter().rev() {
                    let _ = fs::rename(t, f);
                }
                return Err(format!("保存 {m} 记录失败：{e}"));
            }
        }

        // 最后更新基础信息；失败则回滚记录和照片。
        let arr = base
            .get_mut("承租单位")
            .and_then(|v| v.as_array_mut())
            .ok_or("承租单位基础数据异常")?;
        for item in arr.iter_mut() {
            if item.as_str() == Some(old) {
                *item = json!(new);
            }
        }
        // 按月忽略名单跟随改名，否则历史月份的旧名字会失效、新名字又变成未忽略。
        rename_ignored(&mut base, IGNORE_TENANTS, old, new);
        if let Err(e) = self.save_tenant_base(project, &base) {
            for (om, odata) in rec_originals.iter() {
                let _ = self.save_tenant_record(project, om, odata);
            }
            for (f, t) in moved_photos.iter().rev() {
                let _ = fs::rename(t, f);
            }
            return Err(format!("保存承租单位基础数据失败：{e}"));
        }
        // 照片目录从旧名字改成了新名字，旧路径要补墓碑，
        // 否则另一台电脑会一直留着旧单位的照片目录。
        let mut renamed_rels: Vec<(String, String)> = Vec::new();
        for (from, _) in &photo_moves {
            renamed_rels
                .extend(self.collect_rel_under(from, &format!("承租单位重命名：{old} → {new}")));
        }
        crate::sync2::mark_deleted(&self.root, &renamed_rels);
        Ok(new.to_string())
    }

    /// 重命名项目：JSON + records 目录 + photos 目录同步改名（同 Python 逻辑）
    pub fn rename_project(&self, old: &str, new: &str) -> Result<(), String> {
        let new = new.trim();
        if new.is_empty() {
            return Err("新名称不能为空".into());
        }
        if new.chars().count() > 80 {
            return Err("项目名称最多 80 字".into());
        }
        let new = Self::safe(new);
        if new == old {
            return Ok(());
        }
        let old_json = self.project_path(old);
        if !old_json.exists() {
            return Err("原项目不存在".into());
        }
        let new_json = self.project_path(&new);
        if new_json.exists() {
            return Err("已有同名项目".into());
        }
        let rec_old = self.data_dir().join("records").join(Self::safe(old));
        let rec_new = self.data_dir().join("records").join(&new);
        let ph_old = self.data_dir().join("photos").join(Self::safe(old));
        let ph_new = self.data_dir().join("photos").join(&new);
        let tb_old = self
            .data_dir()
            .join("tenant_base")
            .join(format!("{}.json", Self::safe(old)));
        let tb_new = self
            .data_dir()
            .join("tenant_base")
            .join(format!("{}.json", new));
        let tr_old = self.data_dir().join("tenant_records").join(Self::safe(old));
        let tr_new = self.data_dir().join("tenant_records").join(&new);
        let tp_old = self.data_dir().join("tenant_photos").join(Self::safe(old));
        let tp_new = self.data_dir().join("tenant_photos").join(&new);
        let tt_old = self.tenant_template_path(old);
        let tt_new = self.tenant_template_path(&new);
        let lg_old = self
            .data_dir()
            .join("ledger")
            .join(format!("{}.json", Self::safe(old)));
        let lg_new = self.data_dir().join("ledger").join(format!("{}.json", new));
        if rec_new.exists()
            || ph_new.exists()
            || tb_new.exists()
            || tr_new.exists()
            || tp_new.exists()
            || tt_new.exists()
            || lg_new.exists()
        {
            return Err("目标名称的数据目录已存在".into());
        }

        // 先读取并校验原项目 JSON，再动目录（损坏时不会留下半状态）。
        let mut data = self.load_project(old)?;
        data["项目名称"] = json!(new);

        // 消防记录、照片和承租单位数据一起迁移；任何一步失败都回滚。
        let moves = [
            (rec_old, rec_new),
            (ph_old, ph_new),
            (tb_old, tb_new),
            (tr_old, tr_new),
            (tp_old, tp_new),
            (tt_old, tt_new),
            (lg_old, lg_new),
        ];
        let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
        // 旧路径的文件在改名后会消失，必须写墓碑，否则另一台电脑会一直保留
        // 旧项目/旧照片目录，越同步越多。
        let mut renamed_rels: Vec<(String, String)> = Vec::new();
        if let Some(rel) = self.rel_of_data(&old_json) {
            renamed_rels.push((rel, format!("项目重命名：{old} → {new}")));
        }
        for (from, _) in &moves {
            renamed_rels
                .extend(self.collect_rel_under(from, &format!("项目重命名：{old} → {new}")));
        }
        for (from, to) in moves {
            if !from.exists() {
                continue;
            }
            if fs::rename(&from, &to).is_err() {
                for (f, t) in moved.iter().rev() {
                    let _ = fs::rename(t, f);
                }
                return Err("项目数据目录暂时被占用（可能刚浏览过照片），请等几秒再试".into());
            }
            moved.push((from, to));
        }

        if let Err(e) = self.save_project(&new, &data) {
            for (f, t) in moved.iter().rev() {
                let _ = fs::rename(t, f);
            }
            return Err(format!("保存失败：{e}"));
        }
        // 旧文件删不掉（被占用/杀软锁）时必须回滚，否则项目列表会出现新旧两份
        if let Err(e) = fs::remove_file(&old_json) {
            let _ = fs::remove_file(&new_json);
            for (f, t) in moved.iter().rev() {
                let _ = fs::rename(t, f);
            }
            return Err(format!("重命名失败（旧项目文件被占用）：{e}"));
        }
        crate::sync2::mark_deleted(&self.root, &renamed_rels);
        Ok(())
    }

    // ---------- 每月记录 ----------

    fn records_dir(&self, project: &str) -> PathBuf {
        self.data_dir().join("records").join(Self::safe(project))
    }

    pub fn record_months(&self, project: &str) -> Vec<String> {
        let dir = self.records_dir(project);
        let mut months: Vec<String> = fs::read_dir(&dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter_map(|e| {
                        let p = e.path();
                        if p.extension().map(|x| x == "json").unwrap_or(false) {
                            p.file_stem().map(|s| s.to_string_lossy().to_string())
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        months.sort_by(|a, b| natural_cmp(a, b));
        months
    }

    fn record_path(&self, project: &str, month: &str) -> PathBuf {
        self.records_dir(project)
            .join(format!("{}.json", Self::safe(month)))
    }

    pub fn load_record(
        &self,
        project: &str,
        month: &str,
    ) -> Result<BTreeMap<String, Value>, String> {
        let p = self.record_path(project, month);
        let text = match fs::read_to_string(&p) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(e) => return Err(format!("读取记录失败：{e}")),
        };
        serde_json::from_str(&text).map_err(|e| format!("记录数据损坏（{}）：{e}", p.display()))
    }

    pub fn save_record(
        &self,
        project: &str,
        month: &str,
        data: &BTreeMap<String, Value>,
    ) -> std::io::Result<()> {
        let p = self.record_path(project, month);
        let old_v: Option<Value> = fs::read_to_string(&p)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok());
        // 删除某栋楼的实测记录后记条目墓碑，防止按条目合并时被对方带回来。
        let file = self.rel_of_data(&p).unwrap_or_default();
        if let Some(Value::Object(obj)) = &old_v {
            let old_keys: Vec<String> = obj.keys().cloned().collect();
            let new_keys: Vec<String> = data.keys().cloned().collect();
            self.note_removed_items(&file, &old_keys, &new_keys, "删除楼栋实测记录");
        }
        // 单条异常被删掉也要记墓碑，否则下次同步会从对方那里拉回来。
        self.note_removed_anomalies(&file, old_v.as_ref(), data);
        let mut out = data.clone();
        Self::stamp_record_map(old_v.as_ref(), &mut out);
        Self::stamp_record_fields(old_v.as_ref(), &mut out);
        let text =
            serde_json::to_string_pretty(&out).map_err(|e| std::io::Error::other(e.to_string()))?;
        Self::write_text_atomic(&p, &text)
    }

    // ---------- 照片 ----------

    pub fn photo_dir(&self, project: &str, month: &str, building: &str) -> PathBuf {
        self.data_dir()
            .join("photos")
            .join(Self::safe(project))
            .join(Self::safe(month))
            .join(Self::safe(building))
    }

    pub fn list_photos(&self, project: &str, month: &str, building: &str) -> Vec<String> {
        let dir = self.photo_dir(project, month, building);
        let mut files: Vec<String> = fs::read_dir(&dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter_map(|e| {
                        let p = e.path();
                        let ext = p
                            .extension()
                            .map(|x| x.to_string_lossy().to_lowercase())
                            .unwrap_or_default();
                        if matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "bmp") {
                            p.file_name().map(|n| n.to_string_lossy().to_string())
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        files.sort_by(|a, b| name_cmp(a, b));
        files
    }

    /// 有照片的月份（实测 + 承租）。导出中心的月份下拉不能只看记录文件：
    /// 用户可能只传了照片、还没保存记录，或者记录被清空但照片还在。
    pub fn photo_months(&self, project: &str) -> Vec<String> {
        let mut months: Vec<String> = Vec::new();
        for base in ["photos", "tenant_photos"] {
            let dir = self.data_dir().join(base).join(Self::safe(project));
            if let Ok(rd) = fs::read_dir(&dir) {
                for e in rd.filter_map(|e| e.ok()) {
                    if !e.path().is_dir() {
                        continue;
                    }
                    let m = e.file_name().to_string_lossy().to_string();
                    if crate::docgen::valid_month(&m) {
                        months.push(m);
                    }
                }
            }
        }
        months.sort_by(|a, b| natural_cmp(a, b));
        months.dedup();
        months
    }

    pub fn photo_abs_path(
        &self,
        project: &str,
        month: &str,
        building: &str,
        filename: &str,
    ) -> PathBuf {
        self.photo_dir(project, month, building)
            .join(Self::safe(filename))
    }

    pub fn save_photo_bytes(
        &self,
        project: &str,
        month: &str,
        building: &str,
        filename: &str,
        data: &[u8],
    ) -> std::io::Result<PathBuf> {
        let dir = self.photo_dir(project, month, building);
        fs::create_dir_all(&dir)?;
        // 同名自动加序号
        let base = Path::new(filename);
        let stem = base
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let ext = base
            .extension()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        // 文件名同样走 safe()：避免 a:b.jpg 在 NTFS 上写成备用数据流、列表里看不到
        let stem = Self::safe(&stem);
        let mut target = dir.join(format!("{stem}.{ext}"));
        let mut n = 1;
        while target.exists() {
            target = dir.join(format!("{stem} ({n}).{ext}"));
            n += 1;
        }
        // 先写临时文件再改名：中途失败不会留下截断的 JPEG
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp = dir.join(format!(".{stem}.{ext}.tmp-{}-{unique}", std::process::id()));
        if let Err(e) = fs::write(&tmp, data) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        // 新照片上传成功：按门铃让对端马上来拉。
        crate::sync2::signal_local_change();
        Ok(target)
    }

    /// 清空某楼栋某月的全部照片（含 .thumbs 缩略图缓存），返回删除的张数。
    /// 只删照片目录本身，目录外的任何东西都不碰；目录不存在就当 0 张。
    pub fn clear_photos(
        &self,
        project: &str,
        month: &str,
        building: &str,
    ) -> Result<usize, String> {
        let files = self.list_photos(project, month, building);
        if files.is_empty() {
            return Ok(0);
        }
        let dir = self.photo_dir(project, month, building);
        let mut failed = 0usize;
        let mut deleted_files: Vec<String> = Vec::new();
        for f in &files {
            if fs::remove_file(dir.join(f)).is_ok() {
                deleted_files.push(f.clone());
            } else {
                failed += 1;
            }
        }
        // 已删掉的文件必须补墓碑，否则另一台同步时会把它们当成
        // “本机没有、对方有”又拉回来。
        let items: Vec<(String, String)> = deleted_files
            .iter()
            .filter_map(|f| {
                self.rel_of_data(&dir.join(f))
                    .map(|rel| (rel, format!("清空现场照片 {f}")))
            })
            .collect();
        crate::sync2::mark_deleted(&self.root, &items);
        if !deleted_files.is_empty() {
            crate::sync2::signal_local_change();
        }
        if failed > 0 {
            // 文件被预览程序/杀软占用时会删不掉，不能假装成功，
            // 否则记录里的「照片」字段被清空、文件却还躺在目录里。
            return Err(format!(
                "有 {failed} 张照片删除失败（可能正被其他程序打开），请关闭预览后重试"
            ));
        }
        let _ = fs::remove_dir_all(dir.join(".thumbs"));
        Ok(files.len())
    }

    pub fn delete_photo(
        &self,
        project: &str,
        month: &str,
        building: &str,
        filename: &str,
    ) -> Result<(), String> {
        let src = self.photo_abs_path(project, month, building, filename);
        // 同步清理缩略图缓存，避免删图后重新上传同名文件时继续用旧缩略图。
        if let (Some(parent), Some(stem)) = (
            src.parent(),
            src.file_stem().map(|s| s.to_string_lossy().to_string()),
        ) {
            let cache_dir = parent.join(".thumbs");
            if let Ok(rd) = fs::read_dir(&cache_dir) {
                for e in rd.filter_map(|e| e.ok()) {
                    let name = e.file_name().to_string_lossy().to_string();
                    if name.starts_with(&format!("{stem}_w"))
                        && (name.ends_with("c34.jpg") || name.ends_with("c34v2.jpg"))
                    {
                        let _ = fs::remove_file(e.path());
                    }
                }
            }
        }
        match fs::remove_file(&src) {
            Ok(()) => {
                self.mark_deleted_file(&src, &format!("删除现场照片 {filename}"));
                crate::sync2::signal_local_change();
                Ok(())
            }
            Err(e) => Err(format!("删除照片失败（可能正被其他程序打开）：{e}")),
        }
    }

    /// 缩略图（3:4 居中裁剪 + LANCZOS，缓存到 .thumbs/<name>_w{width}c34v2.jpg）
    pub fn thumbnail(
        &self,
        project: &str,
        month: &str,
        building: &str,
        filename: &str,
        width: u32,
    ) -> Option<PathBuf> {
        let dir = self.photo_dir(project, month, building);
        self.thumbnail_at(&dir, filename, width)
    }

    /// 图片字节是否有效（上传时立即校验，避免把文本/损坏文件当照片存进去）
    pub fn valid_image_bytes(data: &[u8]) -> bool {
        image::load_from_memory(data)
            .map(|img| img.width() > 0 && img.height() > 0)
            .unwrap_or(false)
    }

    /// 统一成竖向构图：横向照片向左旋转 90°，保证在固定 3:4 缩略图格里不被严重拉伸。
    pub(crate) fn portrait(img: image::DynamicImage) -> image::DynamicImage {
        if img.width() > img.height() {
            img.rotate270()
        } else {
            img
        }
    }

    /// 打开图片并按 EXIF Orientation 摆正。
    /// 手机照片常见 Orientation=6/8，如果直接 image::open 会横躺或裁错方向。
    pub(crate) fn open_oriented(path: &Path) -> Option<image::DynamicImage> {
        let reader = image::ImageReader::open(path)
            .ok()?
            .with_guessed_format()
            .ok()?;
        let mut decoder = reader.into_decoder().ok()?;
        let orientation = decoder
            .orientation()
            .unwrap_or(image::metadata::Orientation::NoTransforms);
        let mut img = image::DynamicImage::from_decoder(decoder).ok()?;
        img.apply_orientation(orientation);
        Some(img)
    }

    /// 通用 3:4 缩略图：消防实测照片与承租单位照片共用同一套缓存规则。
    fn thumbnail_at(&self, dir: &Path, filename: &str, width: u32) -> Option<PathBuf> {
        let src = dir.join(Self::safe(filename));
        if !src.exists() {
            return None;
        }
        let cache_dir = src.parent()?.join(".thumbs");
        let _ = fs::create_dir_all(&cache_dir);
        let stem = src.file_stem()?.to_string_lossy().to_string();
        let out = cache_dir.join(format!("{stem}_w{width}c34v2.jpg"));
        if out.exists() && thumb_fresh(&src, &out) {
            return Some(out);
        }
        let img = Self::portrait(Self::open_oriented(&src)?);
        let tw = width * 2;
        let th = (tw as f64 * 4.0 / 3.0) as u32;
        let target_ratio = tw as f64 / th as f64;
        let ratio = img.width() as f64 / img.height() as f64;
        let cropped = if ratio > target_ratio {
            let new_w = (img.height() as f64 * target_ratio) as u32;
            let x0 = (img.width() - new_w) / 2;
            img.crop_imm(x0, 0, new_w, img.height())
        } else if ratio < target_ratio {
            let new_h = (img.width() as f64 / target_ratio) as u32;
            let y0 = (img.height() - new_h) / 2;
            img.crop_imm(0, y0, img.width(), new_h)
        } else {
            img
        };
        let resized = cropped.resize_exact(tw, th, image::imageops::FilterType::Lanczos3);
        Self::save_jpeg_atomic(&resized, &out)?;
        Some(out)
    }

    /// 保持原图比例的缩略图：问题照片用于 Word 举证，不能裁剪掉关键位置。
    fn fit_thumb_at(&self, dir: &Path, filename: &str, max_dim: u32) -> Option<PathBuf> {
        let src = dir.join(Self::safe(filename));
        if !src.exists() {
            return None;
        }
        let cache_dir = src.parent()?.join(".thumbs");
        let _ = fs::create_dir_all(&cache_dir);
        let stem = src.file_stem()?.to_string_lossy().to_string();
        let out = cache_dir.join(format!("{stem}_fit{max_dim}v2.jpg"));
        if out.exists() && thumb_fresh(&src, &out) {
            return Some(out);
        }
        let img = Self::portrait(Self::open_oriented(&src)?);
        let (w, h) = (img.width(), img.height());
        if w == 0 || h == 0 {
            return None;
        }
        let scale = (max_dim as f64 / w.max(h) as f64).min(1.0);
        let nw = ((w as f64 * scale).round() as u32).max(1);
        let nh = ((h as f64 * scale).round() as u32).max(1);
        let resized = img.resize_exact(nw, nh, image::imageops::FilterType::Lanczos3);
        Self::save_jpeg_atomic(&resized, &out)?;
        Some(out)
    }

    /// 缩略图缓存原子写入：先写临时文件再 rename。
    /// 多个请求线程（浏览器缩略图 + 导出预热）可能同时生成同一张缓存，
    /// 直接写目标文件会互相截断，产生半张/损坏的 JPEG，被导出进 Word。
    pub fn save_jpeg_atomic(img: &image::DynamicImage, out: &Path) -> Option<()> {
        let parent = out.parent()?;
        fs::create_dir_all(parent).ok()?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp = out.with_file_name(format!(".thumb-{}-{stamp}.jpg", std::process::id()));
        // 质量 86：这些图会嵌进 Word/PDF 用于举证。默认 75 在打印尺寸下发糊，
        // 90 又让整份报告偏大（266 张会到 89MB），86 在清晰度和体积间更均衡。
        let rgb = img.to_rgb8();
        let write_ok = (|| -> Result<(), String> {
            let mut f = fs::File::create(&tmp).map_err(|e| e.to_string())?;
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut f, 86);
            enc.encode(
                &rgb,
                rgb.width(),
                rgb.height(),
                image::ExtendedColorType::Rgb8,
            )
            .map_err(|e| e.to_string())
        })()
        .is_ok();
        if !write_ok {
            let _ = fs::remove_file(&tmp);
            return None;
        }
        if fs::rename(&tmp, out).is_err() {
            let _ = fs::remove_file(&tmp);
            return None;
        }
        Some(())
    }
}

/// 缓存是否比原图新（原图被替换后自动重建）。
pub fn thumb_fresh(src: &Path, out: &Path) -> bool {
    let src_m = fs::metadata(src).and_then(|m| m.modified()).ok();
    let out_m = fs::metadata(out).and_then(|m| m.modified()).ok();
    match (src_m, out_m) {
        (Some(s), Some(o)) => o >= s,
        _ => false,
    }
}

fn rename_retry(from: &Path, to: &Path, attempts: u32) -> std::io::Result<()> {
    let mut last = None;
    for _ in 0..attempts {
        match fs::rename(from, to) {
            Ok(_) => return Ok(()),
            Err(e) => {
                last = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

/// 把回收站目录名 `<项目名>_<YYYYMMDD_HHMMSS>` 拆回 (项目名, 删除时间)。
///
/// 项目名本身可能带下划线，所以从**末尾**找形如 `_20261129_050049` 的片段。
/// 注意必须按字符而不是字节切片：项目名常含中文，按字节切会落在字符中间 panic。
fn split_trash_entry(entry: &str) -> (String, String) {
    const TAIL: usize = 16; // "_YYYYMMDD_HHMMSS"
    let chars: Vec<char> = entry.chars().collect();
    if chars.len() <= TAIL {
        return (entry.to_string(), String::new());
    }
    let tail: String = chars[chars.len() - TAIL..].iter().collect();
    let tb: Vec<char> = tail.chars().collect();
    let is_digit = |c: char| c.is_ascii_digit();

    let looks_like_stamp = tb[0] == '_'
        && tb[1..9].iter().all(|c| is_digit(*c))
        && tb[9] == '_'
        && tb[10..16].iter().all(|c| is_digit(*c));

    if !looks_like_stamp {
        return (entry.to_string(), String::new());
    }

    let name: String = chars[..chars.len() - TAIL].iter().collect();
    let stamp: String = tb[1..].iter().collect();
    // stamp = YYYYMMDD_HHMMSS
    let formatted = format!(
        "{}-{}-{} {}:{}:{}",
        &stamp[0..4],
        &stamp[4..6],
        &stamp[6..8],
        &stamp[9..11],
        &stamp[11..13],
        &stamp[13..15]
    );
    (name, formatted)
}

fn is_windows_reserved(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    if let Some(n) = base
        .strip_prefix("COM")
        .or_else(|| base.strip_prefix("LPT"))
    {
        return n.len() == 1 && n.as_bytes()[0].is_ascii_digit() && n.as_bytes()[0] != b'0';
    }
    false
}

/// 名称排序：与 Windows 资源管理器里按名称排文件夹的顺序一致。
///
/// 用户习惯先把照片按楼栋分文件夹（"1#公寓""7#公寓""10#公寓"），
/// 希望工作台和报告里的楼栋顺序跟资源管理器看到的一样。
/// Windows 用 StrCmpLogicalW 做“逻辑排序”：数字按数值比、文字按系统语言习惯比。
/// 非 Windows 平台（仅测试用）退回内置自然排序。
pub fn name_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wa: Vec<u16> = std::ffi::OsStr::new(a)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let wb: Vec<u16> = std::ffi::OsStr::new(b)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let r = unsafe { windows_sys::Win32::UI::Shell::StrCmpLogicalW(wa.as_ptr(), wb.as_ptr()) };
        r.cmp(&0)
    }
    #[cfg(not(windows))]
    natural_cmp(a, b)
}

/// 把项目里的楼栋按名称排好序（资源管理器同款顺序）。
/// 只在读取时排序：用户已有数据不用迁移，下次保存自然落到新顺序。
pub fn sort_project_buildings(proj: &mut serde_json::Value) {
    let Some(arr) = proj.get_mut("楼栋").and_then(|v| v.as_array_mut()) else {
        return;
    };
    fn bname(v: &serde_json::Value) -> &str {
        v.get("名称").and_then(|x| x.as_str()).unwrap_or("")
    }
    arr.sort_by(|a, b| name_cmp(bname(a), bname(b)));
}

/// 自然排序（数字段按数值比较："(9)" 在 "(14)" 前）
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let ta = tokenize(a);
    let tb = tokenize(b);
    for (x, y) in ta.iter().zip(tb.iter()) {
        let ord = match (x, y) {
            (Tok::Num(nx), Tok::Num(ny)) => nx.cmp(ny),
            _ => x.as_str().to_lowercase().cmp(&y.as_str().to_lowercase()),
        };
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    ta.len().cmp(&tb.len())
}

#[derive(PartialEq)]
enum Tok {
    Num(u64),
    Str(String),
}

impl Tok {
    fn as_str(&self) -> String {
        match self {
            Tok::Num(n) => n.to_string(),
            Tok::Str(s) => s.clone(),
        }
    }
}

fn tokenize(s: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_num = false;
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            if !cur.is_empty() && !cur_num {
                out.push(Tok::Str(std::mem::take(&mut cur)));
            }
            cur.push(ch);
            cur_num = true;
        } else {
            if !cur.is_empty() && cur_num {
                out.push(Tok::Num(cur.parse().unwrap_or(0)));
                cur.clear();
            }
            cur.push(ch);
            cur_num = false;
        }
    }
    if !cur.is_empty() {
        if cur_num {
            out.push(Tok::Num(cur.parse().unwrap_or(0)));
        } else {
            out.push(Tok::Str(cur));
        }
    }
    out
}

#[derive(Serialize, Deserialize)]
pub struct ApiResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl ApiResult {
    pub fn ok() -> Self {
        Self {
            ok: true,
            error: None,
            data: None,
        }
    }
    pub fn data(v: Value) -> Self {
        Self {
            ok: true,
            error: None,
            data: Some(v),
        }
    }
    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(msg.into()),
            data: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_record_fields_keeps_unchanged_ts_and_updates_changed_desc() {
        let old = json!({
            "勤政楼": {
                "_同步时间": 100,
                "处理情况": "已上报",
                "_字段时间": {"处理情况": 50},
                "系统": [{
                    "名称": "消火栓系统",
                    "状态": "部分异常",
                    "异常": [
                        {"id": "an_1", "描述": "旧描述", "_同步时间": 40},
                        {"id": "an_2", "描述": "另一条", "_同步时间": 60}
                    ]
                }]
            }
        });
        let mut data: BTreeMap<String, Value> = serde_json::from_value(json!({
            "勤政楼": {
                "处理情况": "已上报",
                "系统": [{
                    "名称": "消火栓系统",
                    "状态": "部分异常",
                    "异常": [
                        {"id": "an_1", "描述": "改短了"},
                        {"id": "an_2", "描述": "另一条", "_同步时间": 60}
                    ]
                }]
            }
        }))
        .unwrap();
        AppState::stamp_record_fields(Some(&old), &mut data);
        let rec = &data["勤政楼"];
        // 处理情况没变，沿用旧字段时间；没被改成“现在”。
        assert_eq!(rec[crate::sync2::FIELD_TS]["处理情况"], 50);
        // 改过描述的异常记新时间；没改的保留原时间。
        assert!(
            rec["系统"][0]["异常"][0][crate::sync2::ITEM_TS]
                .as_u64()
                .unwrap()
                > 60
        );
        assert_eq!(rec["系统"][0]["异常"][1][crate::sync2::ITEM_TS], 60);
    }

    #[test]
    fn strip_sync_meta_ignores_internal_fields() {
        let mut a = json!({"x": 1, "_同步时间": 5, "系统": [{"异常": [{"_同步时间": 9}]}]});
        let mut b = json!({"x": 1, "系统": [{"异常": [{}]}]});
        AppState::strip_sync_meta(&mut a);
        AppState::strip_sync_meta(&mut b);
        assert_eq!(a, b);
    }

    #[test]
    fn safe_replaces_windows_invalid_chars() {
        assert_eq!(
            AppState::safe("a/b\\c:d*e?f\"g<h>i|j"),
            "a_b_c_d_e_f_g_h_i_j"
        );
        assert_eq!(AppState::safe("a\tb"), "a_b");
    }

    #[test]
    fn safe_strips_trailing_dots_and_spaces() {
        assert_eq!(AppState::safe("项目..."), "项目");
        assert_eq!(AppState::safe("  项目  "), "项目");
        assert_eq!(AppState::safe("..."), "未命名");
        assert_eq!(AppState::safe("   "), "未命名");
    }

    #[test]
    fn portrait_rotates_landscape_left() {
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            120,
            80,
            image::Rgb([9, 9, 9]),
        ));
        let p = AppState::portrait(img);
        assert_eq!((p.width(), p.height()), (80, 120));
        let portrait = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            80,
            120,
            image::Rgb([9, 9, 9]),
        ));
        let same = AppState::portrait(portrait);
        assert_eq!((same.width(), same.height()), (80, 120));
    }

    #[test]
    fn safe_prefixes_windows_reserved_names() {
        assert_eq!(AppState::safe("CON"), "_CON");
        assert_eq!(AppState::safe("con.txt"), "_con.txt");
        assert_eq!(AppState::safe("COM1"), "_COM1");
        assert_eq!(AppState::safe("LPT9"), "_LPT9");
        assert_eq!(AppState::safe("COM0"), "COM0");
    }

    #[test]
    fn natural_sort_orders_numbers() {
        use std::cmp::Ordering;
        assert_eq!(natural_cmp("(9)", "(14)"), Ordering::Less);
        assert_eq!(natural_cmp("图 2", "图 10"), Ordering::Less);
        assert_eq!(natural_cmp("a2", "a2"), Ordering::Equal);
    }

    #[test]
    fn name_sort_matches_explorer_numbering() {
        use std::cmp::Ordering;
        // 资源管理器同款：数字按数值比，1 < 2 < 10；大小写不敏感
        assert_eq!(name_cmp("1#公寓", "2#公寓"), Ordering::Less);
        assert_eq!(name_cmp("2#公寓", "10#公寓"), Ordering::Less);
        assert_eq!(name_cmp("7#公寓", "7#公寓"), Ordering::Equal);
        assert_eq!(name_cmp("a栋", "A栋"), Ordering::Equal);
    }

    #[test]
    fn project_buildings_are_sorted_by_name() {
        let mut proj = json!({
            "项目名称": "P",
            "楼栋": [
                { "名称": "10#公寓", "系统": [] },
                { "名称": "2#公寓", "系统": [] },
                { "名称": "1#公寓", "系统": [] }
            ]
        });
        sort_project_buildings(&mut proj);
        let names: Vec<&str> = proj["楼栋"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["名称"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["1#公寓", "2#公寓", "10#公寓"]);
        // 没有楼栋字段也不能 panic
        let mut empty = json!({ "项目名称": "P" });
        sort_project_buildings(&mut empty);
        assert!(empty.get("楼栋").is_none());
    }

    fn put_photo(st: &AppState, p: &str, m: &str, b: &str, name: &str) -> PathBuf {
        let dir = st.photo_dir(p, m, b);
        fs::create_dir_all(dir.join(".thumbs")).unwrap();
        fs::write(
            dir.join(".thumbs").join(format!("{name}_w450c34v2.jpg")),
            b"thumb",
        )
        .unwrap();
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            4,
            4,
            image::Rgb([1, 2, 3]),
        ));
        let path = dir.join(name);
        img.save_with_format(&path, image::ImageFormat::Jpeg)
            .unwrap();
        path
    }

    #[test]
    fn clear_photos_only_touches_that_building_and_month() {
        let (st, _dir) = temp_state("clearphotos");
        put_photo(&st, "P", "2026-11", "A栋", "1.jpg");
        put_photo(&st, "P", "2026-11", "A栋", "2.jpg");
        put_photo(&st, "P", "2026-11", "B栋", "keep1.jpg");
        put_photo(&st, "P", "2026-10", "A栋", "keep2.jpg");
        assert_eq!(st.clear_photos("P", "2026-11", "A栋"), Ok(2));
        assert!(st.list_photos("P", "2026-11", "A栋").is_empty());
        // 缩略图缓存也要一起清掉，否则重新上传同名文件会继续用旧缩略图
        assert!(!st.photo_dir("P", "2026-11", "A栋").join(".thumbs").exists());
        // 其他楼栋、其他月份不受影响
        assert_eq!(
            st.list_photos("P", "2026-11", "B栋"),
            vec!["keep1.jpg".to_string()]
        );
        assert_eq!(
            st.list_photos("P", "2026-10", "A栋"),
            vec!["keep2.jpg".to_string()]
        );
        // 目录不存在时返回 0 而不是报错
        assert_eq!(st.clear_photos("P", "2026-11", "不存在的楼栋"), Ok(0));
    }

    fn temp_state(tag: &str) -> (AppState, PathBuf) {
        let dir = crate::testutil::temp_dir(&format!("store-{tag}"));
        (AppState::new(dir.clone()), dir)
    }

    #[test]
    fn test_build_name_detection() {
        assert!(is_test_build_name("itm-workben-dev"));
        assert!(is_test_build_name("itm-workben-test"));
        assert!(is_test_build_name("ITM-Workben-TEST"));
        assert!(!is_test_build_name("itm-workben"));
        assert!(!is_test_build_name("工作台"));
    }

    #[test]
    fn test_residue_detection_keeps_real_projects() {
        for n in [
            "E2E_1796784898809",
            "E2E_OTHER_1796784898809",
            "RESTORE_A_1",
            "RESTORE_B_1",
            "PHOTO_E2E_1",
            "ZZ_UI测试_1",
            "测试项目A",
            "台账单向测试",
            "一致性测试项目",
            "拆分测试",
            "数据项目",
            "TEST_1",
            "TMP_1",
        ] {
            assert!(is_test_project_name(n), "应识别为测试：{n}");
        }
        for n in ["亳州学院南湖校区", "1#公寓项目", "测试记录院区", "台账测试楼"] {
            assert!(!is_test_project_name(n), "不应误伤：{n}");
        }
    }

    #[test]
    fn startup_cleanup_moves_test_residue_to_trash() {
        let (st, dir) = temp_state("residue");
        let real = "真实项目";
        st.save_project(real, &json!({"项目名称": real, "楼栋": []}))
            .unwrap();
        let fake = "E2E_123";
        st.save_project(fake, &json!({"项目名称": fake, "楼栋": []}))
            .unwrap();
        st.save_tenant_base(fake, &json!({"承租单位": ["甲"], "检查问题项": []}))
            .unwrap();

        // 孤儿目录：只有记录、没有项目文件（测试脚本半途退出会留下）
        let orphan = "测试项目B";
        let rec_dir = st.data_dir().join("records").join(orphan);
        std::fs::create_dir_all(&rec_dir).unwrap();
        std::fs::write(rec_dir.join("2026-12.json"), b"{}").unwrap();

        let (projects, orphans) = st.cleanup_test_residue();
        assert!(projects.contains(&fake.to_string()), "测试项目应被清理");
        assert!(
            orphans.iter().any(|x| x.contains(orphan)),
            "孤儿目录应被清理：{orphans:?}"
        );
        assert!(!st.project_path(fake).exists());
        assert!(!st.tenant_base_path(fake).exists());
        assert!(!rec_dir.exists());
        assert!(st.project_path(real).exists(), "真实项目不能被清理");
        assert!(
            std::fs::read_dir(st.trash_dir()).unwrap().count() >= 2,
            "清理物应进入回收站"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_tenant_migrates_records_and_photos() {
        let (st, dir) = temp_state("rename");
        let project = "项目";
        st.save_project(project, &json!({"项目名称": project, "楼栋": []}))
            .unwrap();
        st.save_tenant_base(
            project,
            &json!({"承租单位": ["A/B", "C"], "检查问题项": []}),
        )
        .unwrap();
        let mut recs = BTreeMap::new();
        recs.insert("A/B".to_string(), json!({"状态": "异常"}));
        recs.insert("C".to_string(), json!({"状态": "正常"}));
        st.save_tenant_record(project, "2026-11", &recs).unwrap();
        let src = st.tenant_photo_dir(project, "2026-11", "A/B");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("x.jpg"), b"x").unwrap();

        assert_eq!(st.rename_tenant(project, "A/B", "A店").unwrap(), "A店");
        let base = st.load_tenant_base(project).unwrap();
        let units: Vec<_> = base["承租单位"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(units.contains(&"A店"));
        assert!(!units.contains(&"A/B"));
        let recs = st.load_tenant_record(project, "2026-11").unwrap();
        assert!(recs.contains_key("A店"));
        assert!(!recs.contains_key("A/B"));
        assert!(st
            .tenant_photo_dir(project, "2026-11", "A店")
            .join("x.jpg")
            .exists());
        assert!(!st.tenant_photo_dir(project, "2026-11", "A/B").exists());

        // 安全化重名必须拒绝
        st.save_tenant_base(
            project,
            &json!({"承租单位": ["C", "D/E"], "检查问题项": []}),
        )
        .unwrap();
        assert!(st.rename_tenant(project, "C", "D:E").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_project_moves_tenant_data_to_trash() {
        let (st, dir) = temp_state("delete");
        let project = "待删除项目";
        st.save_project(project, &json!({"项目名称": "对外名称", "楼栋": []}))
            .unwrap();
        st.save_tenant_base(project, &json!({"承租单位": ["旧单位"], "检查问题项": []}))
            .unwrap();
        let mut recs = BTreeMap::new();
        recs.insert("旧单位".to_string(), json!({"状态": "正常"}));
        st.save_tenant_record(project, "2026-11", &recs).unwrap();
        let photo = st.tenant_photo_dir(project, "2026-11", "旧单位");
        fs::create_dir_all(&photo).unwrap();
        fs::write(photo.join("x.jpg"), b"x").unwrap();

        // 已导出的报告（含现场照片）也必须随项目一起进回收站，不能留在 outputs/
        fs::create_dir_all(st.outputs_dir()).unwrap();
        // 文件名用的是「项目名称」而非文件夹名
        let export = st.outputs_dir().join("对外名称承租单位月检查报告2611.docx");
        fs::write(&export, b"PK").unwrap();
        // 其它项目的报告不能被误删
        let other = st.outputs_dir().join("别的项目实测记录2610.docx");
        fs::write(&other, b"PK").unwrap();

        let msg = st.delete_project(project).unwrap();
        assert!(msg.contains("回收站"));
        assert!(!st.project_path(project).exists());
        assert!(!st.tenant_base_path(project).exists());
        assert!(!st.tenant_record_path(project, "2026-11").exists());
        assert!(!st.tenant_photo_dir(project, "2026-11", "旧单位").exists());
        assert!(!export.exists(), "导出报告应随项目归档，不能留在 outputs/");
        assert!(other.exists(), "不能误删其它项目的导出报告");
        let trash_root = dir.join("backups").join("deleted_projects");
        let trash_entry = fs::read_dir(&trash_root)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert!(
            trash_entry.join("输出件").is_dir(),
            "导出报告应在回收站 输出件/ 下"
        );
        assert!(fs::read_dir(&trash_root).unwrap().next().is_some());

        // 重建同名项目不会复活旧承租数据
        st.save_project(project, &json!({"项目名称": project, "楼栋": []}))
            .unwrap();
        let base = st.load_tenant_base(project).unwrap();
        assert_eq!(base["承租单位"].as_array().unwrap().len(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trash_lists_and_purges_with_path_guard() {
        let (st, dir) = temp_state("trash");
        let project = "回收站项目";
        st.save_project(project, &json!({"项目名称": project, "楼栋": []}))
            .unwrap();
        st.delete_project(project).unwrap();

        let items = st.list_trash();
        assert_eq!(items.len(), 1, "回收站应有 1 项：{:?}", items);
        let it = &items[0];
        assert_eq!(it["name"].as_str().unwrap(), project);
        assert!(it["bytes"].as_u64().unwrap() > 0, "应统计出占用体积");
        assert!(
            !it["deleted_at"].as_str().unwrap().is_empty(),
            "应有删除时间"
        );
        let entry = it["entry"].as_str().unwrap().to_string();

        // 路径穿越必须拒绝
        for bad in ["..", ".", "../data", "a/b", "..\\data", ""] {
            assert!(st.purge_trash_entry(bad).is_err(), "应拒绝：{bad:?}");
        }

        // 正常删除
        assert!(st.purge_trash_entry(&entry).is_ok());
        assert!(st.list_trash().is_empty(), "删除后回收站应为空");
        assert!(!dir
            .join("backups")
            .join("deleted_projects")
            .join(&entry)
            .exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trash_restores_project_back_to_original_paths() {
        let (st, dir) = temp_state("restore");
        let project = "恢复项目";
        st.save_project(project, &json!({"项目名称": project, "楼栋": []}))
            .unwrap();
        st.save_tenant_base(project, &json!({"承租单位": ["甲"], "检查问题项": []}))
            .unwrap();
        let mut recs = BTreeMap::new();
        recs.insert("甲".to_string(), json!({"状态": "正常"}));
        st.save_tenant_record(project, "2026-11", &recs).unwrap();
        let ledger = json!({"版本": 1, "记录": [{
            "id": "a", "发现日期": "2026-11-01", "楼宇名称": "1号楼",
            "问题描述": "灭火器过期", "销号日期": "", "维修人员": "", "备注": ""
        }]});
        crate::ledger::save(&st, project, &ledger).unwrap();

        st.delete_project(project).unwrap();
        assert!(!st.project_path(project).exists());

        let entry = st.list_trash()[0]["entry"].as_str().unwrap().to_string();
        // 路径穿越必须拒绝
        assert!(st.restore_trash_entry("../data").is_err());
        let before_restore = std::time::SystemTime::now();
        let msg = st.restore_trash_entry(&entry).unwrap();
        assert!(msg.contains("恢复"));
        assert!(st.project_path(project).exists());
        // 恢复出来的文件时间必须刷新到“现在”，否则同步会按旧时间再次删除。
        let mtime = fs::metadata(st.project_path(project))
            .unwrap()
            .modified()
            .unwrap();
        assert!(
            mtime >= before_restore - std::time::Duration::from_secs(5),
            "恢复后的文件修改时间没有刷新：{mtime:?} < {before_restore:?}"
        );
        assert_eq!(st.load_tenant_base(project).unwrap()["承租单位"][0], "甲");
        assert!(st.tenant_record_path(project, "2026-11").exists());
        assert_eq!(
            crate::ledger::load(&st, project).unwrap()["记录"][0]["问题描述"],
            "灭火器过期"
        );
        assert!(st.list_trash().is_empty(), "恢复后回收站应为空");

        // 同名项目已存在时拒绝恢复，不能覆盖现有数据
        st.delete_project(project).unwrap();
        st.save_project(project, &json!({"项目名称": project, "楼栋": []}))
            .unwrap();
        let entry2 = st.list_trash()[0]["entry"].as_str().unwrap().to_string();
        assert!(st.restore_trash_entry(&entry2).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn split_trash_entry_keeps_underscores_in_name() {
        // 项目名本身带下划线时，只能从末尾识别时间戳
        let (name, at) = split_trash_entry("my_项目_20261129_050049");
        assert_eq!(name, "my_项目");
        assert_eq!(at, "2026-11-29 05:00:49");

        // 不符合格式时原样返回
        let (name2, at2) = split_trash_entry("没有时间戳的项目");
        assert_eq!(name2, "没有时间戳的项目");
        assert_eq!(at2, "");
    }

    #[test]
    fn ignore_lists_are_month_scoped_and_rename_safe() {
        let mut v = json!({});
        assert!(ignored_names(&v, IGNORE_BUILDINGS, "2026-10").is_empty());

        // 按月隔离 + 去重
        assert_eq!(
            add_ignored_names(
                &mut v,
                IGNORE_BUILDINGS,
                "2026-10",
                &["风雨操场".into(), "1#楼".into()]
            ),
            2
        );
        assert_eq!(
            ignored_names(&v, IGNORE_BUILDINGS, "2026-10"),
            vec!["风雨操场", "1#楼"]
        );
        assert!(ignored_names(&v, IGNORE_BUILDINGS, "2026-11").is_empty());
        assert_eq!(
            add_ignored_names(&mut v, IGNORE_BUILDINGS, "2026-10", &["1#楼".into()]),
            0
        );

        // 恢复单个名字；删空后不留下空月份键
        let left = set_ignored(&mut v, IGNORE_BUILDINGS, "2026-10", "1#楼", false).unwrap();
        assert_eq!(left, vec!["风雨操场"]);
        let left = set_ignored(&mut v, IGNORE_BUILDINGS, "2026-10", "风雨操场", false).unwrap();
        assert!(left.is_empty());
        assert!(v[IGNORE_BUILDINGS].as_object().unwrap().is_empty());

        // 改名跟随；删除/合并后清理；保留名单过滤过期项
        add_ignored_names(&mut v, IGNORE_BUILDINGS, "2026-10", &["风雨操场".into()]);
        assert_eq!(
            rename_ignored(&mut v, IGNORE_BUILDINGS, "风雨操场", "新风雨操场"),
            1
        );
        assert_eq!(
            ignored_names(&v, IGNORE_BUILDINGS, "2026-10"),
            vec!["新风雨操场"]
        );
        assert_eq!(
            retain_ignored(&mut v, IGNORE_BUILDINGS, &["别的楼".to_string()]),
            1
        );
        assert!(ignored_names(&v, IGNORE_BUILDINGS, "2026-10").is_empty());
        add_ignored_names(&mut v, IGNORE_BUILDINGS, "2026-10", &["新风雨操场".into()]);
        assert_eq!(remove_ignored(&mut v, IGNORE_BUILDINGS, "新风雨操场"), 1);
        assert!(ignored_names(&v, IGNORE_BUILDINGS, "2026-10").is_empty());
    }

    #[test]
    fn save_jpeg_atomic_writes_and_replaces() {
        let dir = crate::testutil::temp_dir("store-thumb");
        let out = dir.join("t.jpg");

        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            8,
            8,
            image::Rgb([1, 2, 3]),
        ));
        assert!(AppState::save_jpeg_atomic(&img, &out).is_some());
        assert!(out.is_file());
        assert_eq!(image::open(&out).unwrap().width(), 8);

        // 再次写入（模拟并发/替换）必须整体覆盖且不留下临时文件
        let img2 = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            4,
            4,
            image::Rgb([9, 9, 9]),
        ));
        assert!(AppState::save_jpeg_atomic(&img2, &out).is_some());
        assert_eq!(image::open(&out).unwrap().width(), 4);
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".thumb-"))
            .collect();
        assert!(leftovers.is_empty(), "临时文件未清理");

        let _ = fs::remove_dir_all(&dir);
    }
}
