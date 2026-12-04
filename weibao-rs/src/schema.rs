//! 数据版本化：记录 data 目录的结构版本，并在启动时把旧数据自动升级。
//!
//! 设计要点：
//! - 版本号单独存放在 `data/schema.json`，**不改动**业务 JSON 的顶层结构。
//!   业务文件多是「名字 → 记录」的映射，插入版本字段会被误当成一条记录。
//! - `无 schema.json` 视为版本 0（历史遗留数据），启动时按基线升级到当前版本。
//! - 升级链只做「能被安全重放」的改动；每一步失败都不阻断启动，
//!   而是降级为警告写进运行日志，保证用户仍能打开工作台自行修复。

use serde_json::{json, Value};
use std::fs;
use std::path::Path;

/// 当前数据版本。每次改数据结构都要 +1，并在 `MIGRATIONS` 里补上一步。
pub const CURRENT_DATA_VERSION: u32 = 4;

const SCHEMA_FILE: &str = "schema.json";

pub struct MigrationReport {
    /// 启动时读到的版本（不会被后续迁移改写）。
    pub original: u32,
    /// 结束时的版本。
    pub current: u32,
    pub applied: Vec<String>,
    pub warnings: Vec<String>,
}

impl MigrationReport {
    pub fn changed(&self) -> bool {
        self.original != self.current
    }
}

fn schema_path(root: &Path) -> std::path::PathBuf {
    root.join("data").join(SCHEMA_FILE)
}

/// 读取已记录的数据版本；没有 schema.json 时返回 0（历史数据）。
pub fn data_version(root: &Path) -> u32 {
    let p = schema_path(root);
    let text = match fs::read_to_string(&p) {
        Ok(t) => t,
        Err(_) => return 0,
    };
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v.get("data_version").and_then(|x| x.as_u64()))
        .map(|v| v as u32)
        .unwrap_or(0)
}

fn write_version(root: &Path, version: u32, note: &str) -> std::io::Result<()> {
    let p = schema_path(root);
    let value = json!({
        "data_version": version,
        "app_version": env!("CARGO_PKG_VERSION"),
        "note": note,
    });
    crate::store::AppState::write_json_atomic(&p, &value)
}

/// 数据目录是否已经有内容（有内容才需要迁移）。
fn has_business_data(root: &Path) -> bool {
    let data = root.join("data");
    ["projects", "records", "tenant_base", "tenant_records"]
        .iter()
        .any(|sub| {
            fs::read_dir(data.join(sub))
                .map(|rd| rd.filter_map(|e| e.ok()).next().is_some())
                .unwrap_or(false)
        })
}

/// 启动时调用：把数据升级到 `CURRENT_DATA_VERSION`。
///
/// 返回的报告用于写运行日志。任何错误都只会变成 `warnings`，不会让进程退出。
pub fn ensure_current(root: &Path) -> MigrationReport {
    let original = data_version(root);
    let mut cursor = original;
    let mut report = MigrationReport {
        original,
        current: original,
        applied: Vec::new(),
        warnings: Vec::new(),
    };

    // 全新安装：没有历史数据时直接落到当前版本，不跑任何迁移。
    // 这里把 original 也视为当前版本——数据本来就诞生于当前结构，
    // 若保留 0 会让启动日志误报「从 v0 升级」。
    if original == 0 && !has_business_data(root) {
        if let Err(e) = write_version(root, CURRENT_DATA_VERSION, "首次初始化") {
            report
                .warnings
                .push(format!("写入数据版本失败：{e}"));
        }
        report.original = CURRENT_DATA_VERSION;
        report.current = CURRENT_DATA_VERSION;
        return report;
    }

    if original > CURRENT_DATA_VERSION {
        report.warnings.push(format!(
            "数据版本 {} 高于程序支持的 {}，可能来自更新版本的程序；本次不做降级处理。",
            original, CURRENT_DATA_VERSION
        ));
        return report;
    }

    while cursor < CURRENT_DATA_VERSION {
        let step = cursor + 1;
        match migrate_to(root, step) {
            Ok(note) => {
                report.applied.push(format!("v{cursor} → v{step}：{note}"));
                cursor = step;
                report.current = step;
            }
            Err(e) => {
                // 迁移失败就停在原版本，下次启动重试；业务数据保持可读。
                report
                    .warnings
                    .push(format!("升级到 v{step} 失败，已保留原数据版本：{e}"));
                report.current = cursor;
                return report;
            }
        }
    }

    if report.changed() || !schema_path(root).exists() {
        if let Err(e) = write_version(
            root,
            report.current,
            &format!("自动升级，执行 {} 步迁移", report.applied.len()),
        ) {
            report.warnings.push(format!("写入数据版本失败：{e}"));
        }
    }
    report
}

/// 单步迁移。新增版本时在这里加一个分支，并保证该分支可重复执行。
fn migrate_to(root: &Path, target: u32) -> Result<String, String> {
    match target {
        1 => migrate_v0_to_v1(root),
        2 => migrate_v1_to_v2(root),
        3 => migrate_v2_to_v3(root),
        4 => migrate_v3_to_v4(root),
        other => Err(format!("没有版本 {other} 的迁移实现")),
    }
}

/// v3 → v4：隐患台账删除独立「楼层」列。
///
/// - 描述里没写楼层而楼层字段有值的，先把楼层并入描述开头（F0/0F 视为无楼层，直接删键）
/// - 然后删除所有条目的「楼层」键。可重复执行。
fn migrate_v3_to_v4(root: &Path) -> Result<String, String> {
    let data = root.join("data");
    let mut changed = 0usize;
    let mut skipped: Vec<String> = Vec::new();
    let mut ledger_files = Vec::new();
    collect_json_files(&data.join("ledger"), &mut ledger_files);
    for path in ledger_files {
        match read_json(&path) {
            Some(mut v) => {
                if ensure_ledger_floor(&mut v) {
                    write_migrated(&path, &v, &mut changed, &mut skipped);
                }
            }
            None => skipped.push(path.display().to_string()),
        }
    }
    Ok(note_text(changed, skipped, "隐患台账楼层列已并入问题描述并移除"))
}

fn note_text(changed: usize, skipped: Vec<String>, what: &str) -> String {
    if changed == 0 && skipped.is_empty() {
        format!("{what}：无需变更")
    } else if skipped.is_empty() {
        format!("{what}：{changed} 个文件已更新")
    } else {
        format!(
            "{what}：{} 个文件未处理（下次启动重试）：{}",
            skipped.len(),
            skipped.join("、")
        )
    }
}

/// v0 → v1：基线版本。
///
/// 历史数据（Python 版迁移而来）结构本来就是当前格式，这一步只做体检：
/// 扫描所有业务 JSON，确认能被解析；损坏文件只记录警告，绝不覆盖或删除。
fn migrate_v0_to_v1(root: &Path) -> Result<String, String> {
    let data = root.join("data");
    let mut broken = Vec::new();
    for sub in ["projects", "records", "tenant_base", "tenant_records"] {
        scan_json(&data.join(sub), &mut broken);
    }
    if broken.is_empty() {
        Ok("基线版本，数据结构无需调整".into())
    } else {
        Ok(format!(
            "基线版本；有 {} 个文件无法解析（未改动）：{}",
            broken.len(),
            broken.join("、")
        ))
    }
}

/// 递归扫描目录下的 .json 文件，把无法解析的相对路径收进 `broken`。
/// 相册目录里没有 JSON，成本可以忽略。
fn scan_json(dir: &Path, broken: &mut Vec<String>) {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return,
    };
    for entry in rd.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.is_dir() {
            scan_json(&path, broken);
        } else if path.extension().map(|x| x == "json").unwrap_or(false) {
            let ok = fs::read_to_string(&path)
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .is_some();
            if !ok {
                broken.push(path.display().to_string());
            }
        }
    }
}

/// v1 → v2：移除「设备」层。用户要求报告与录入直接显示「系统：问题」。
///
/// - 项目文件：楼栋.系统[].设备 删除
/// - 记录文件：记录.系统[].设备、系统[].异常[].设备 删除
/// - 异常类型库：旧「系统 → 设备 → 类型」展平为「系统 → 类型」
/// - 标准系统库：设备清单清空，只保留系统名
///
/// 可重复执行：字段不存在时文件保持原样。损坏文件只记录、不覆盖。
fn migrate_v1_to_v2(root: &Path) -> Result<String, String> {
    let data = root.join("data");
    let mut changed = 0usize;
    let mut skipped: Vec<String> = Vec::new();

    let mut project_files = Vec::new();
    collect_json_files(&data.join("projects"), &mut project_files);
    for path in project_files {
        match fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        {
            Some(mut v) => {
                if strip_project_devices(&mut v) {
                    if let Err(e) = crate::store::AppState::write_json_atomic(&path, &v) {
                        skipped.push(format!("{}（{e}）", path.display()));
                    } else {
                        changed += 1;
                    }
                }
            }
            None => skipped.push(path.display().to_string()),
        }
    }

    let mut record_files = Vec::new();
    collect_json_files(&data.join("records"), &mut record_files);
    for path in record_files {
        match fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        {
            Some(mut v) => {
                if strip_record_devices(&mut v) {
                    if let Err(e) = crate::store::AppState::write_json_atomic(&path, &v) {
                        skipped.push(format!("{}（{e}）", path.display()));
                    } else {
                        changed += 1;
                    }
                }
            }
            None => skipped.push(path.display().to_string()),
        }
    }

    // 旧「系统 → 设备 → 类型」展平；normalize 同时去空、去重。
    let at = data.join("anomaly_types.json");
    if at.exists() {
        match fs::read_to_string(&at)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        {
            Some(v) => {
                let flat = crate::api::normalize_anomaly_types(&v);
                if flat != v {
                    if let Err(e) = crate::store::AppState::write_json_atomic(&at, &flat) {
                        skipped.push(format!("{}（{e}）", at.display()));
                    } else {
                        changed += 1;
                    }
                }
            }
            None => skipped.push(at.display().to_string()),
        }
    }

    // 标准系统库只保留系统名；设备清单不再需要。
    let std = data.join("standard_systems.json");
    if std.exists() {
        match fs::read_to_string(&std)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        {
            Some(mut v) => {
                let mut dirty = false;
                if let Some(map) = v.as_object_mut() {
                    for val in map.values_mut() {
                        if val.as_array().map(|a| !a.is_empty()).unwrap_or(false) {
                            *val = json!([]);
                            dirty = true;
                        }
                    }
                }
                if dirty {
                    if let Err(e) = crate::store::AppState::write_json_atomic(&std, &v) {
                        skipped.push(format!("{}（{e}）", std.display()));
                    } else {
                        changed += 1;
                    }
                }
            }
            None => skipped.push(std.display().to_string()),
        }
    }

    let mut note = format!("移除设备层，更新 {changed} 个文件");
    if !skipped.is_empty() {
        note.push_str(&format!(
            "；{} 个文件未处理（下次启动重试）：{}",
            skipped.len(),
            skipped.join("、")
        ));
    }
    Ok(note)
}

/// v2 → v3：台账改为「源记录单向投影」。
///
/// - 项目：从「维保人员」初始化销号人员名单 `人员库`
/// - 实测记录：每条异常补稳定 `id`（台账用「来源ID」跟踪同一行）
/// - 承租记录：问题项补等长的 `问题项ID`
/// - 隐患台账：把旧的独立「楼层」并入问题描述开头，再重算派生楼层
///
/// 可重复执行：已经处理过的文件不变。损坏文件只记录、不覆盖。
fn migrate_v2_to_v3(root: &Path) -> Result<String, String> {
    let data = root.join("data");
    let mut changed = 0usize;
    let mut skipped: Vec<String> = Vec::new();

    let mut project_files = Vec::new();
    collect_json_files(&data.join("projects"), &mut project_files);
    for path in project_files {
        match read_json(&path) {
            Some(mut v) => {
                if ensure_staff_library(&mut v) {
                    write_migrated(&path, &v, &mut changed, &mut skipped);
                }
            }
            None => skipped.push(path.display().to_string()),
        }
    }

    let mut record_files = Vec::new();
    collect_json_files(&data.join("records"), &mut record_files);
    for path in record_files {
        match read_json(&path) {
            Some(mut v) => {
                if ensure_fire_anomaly_ids(&mut v) {
                    write_migrated(&path, &v, &mut changed, &mut skipped);
                }
            }
            None => skipped.push(path.display().to_string()),
        }
    }

    let mut tenant_record_files = Vec::new();
    collect_json_files(&data.join("tenant_records"), &mut tenant_record_files);
    for path in tenant_record_files {
        match read_json(&path) {
            Some(mut v) => {
                if ensure_tenant_problem_ids(&mut v) {
                    write_migrated(&path, &v, &mut changed, &mut skipped);
                }
            }
            None => skipped.push(path.display().to_string()),
        }
    }

    let mut ledger_files = Vec::new();
    collect_json_files(&data.join("ledger"), &mut ledger_files);
    for path in ledger_files {
        match read_json(&path) {
            Some(mut v) => {
                if ensure_ledger_floor(&mut v) {
                    write_migrated(&path, &v, &mut changed, &mut skipped);
                }
            }
            None => skipped.push(path.display().to_string()),
        }
    }

    let mut note = format!("台账单向同步：更新 {changed} 个文件");
    if !skipped.is_empty() {
        note.push_str(&format!(
            "；{} 个文件未处理（下次启动重试）：{}",
            skipped.len(),
            skipped.join("、")
        ));
    }
    Ok(note)
}

fn read_json(path: &Path) -> Option<Value> {
    fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
}

fn write_migrated(
    path: &Path,
    v: &Value,
    changed: &mut usize,
    skipped: &mut Vec<String>,
) {
    match crate::store::AppState::write_json_atomic(path, v) {
        Ok(_) => *changed += 1,
        Err(e) => skipped.push(format!("{}（{e}）", path.display())),
    }
}

/// 源条目 id 用内容哈希，保证迁移可重复执行且同步时能算出同一个值。
fn stable_source_id(kind: &str, system: &str, date: &str, desc: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in format!("{kind}|{system}|{date}|{desc}").as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("an_{kind}_{h:016x}")
}

fn ensure_staff_library(v: &mut Value) -> bool {
    let has = v
        .get("人员库")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter().any(|x| {
                x.as_str()
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);
    if has {
        return false;
    }
    let Some(txt) = v.get("维保人员").and_then(|x| x.as_str()) else {
        return false;
    };
    let list: Vec<String> = txt
        .split(|c: char| c.is_whitespace() || matches!(c, '、' | ',' | '，' | '/'))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if list.is_empty() {
        return false;
    }
    v["人员库"] = json!(list);
    true
}

fn ensure_fire_anomaly_ids(v: &mut Value) -> bool {
    let mut dirty = false;
    if let Some(map) = v.as_object_mut() {
        for rec in map.values_mut() {
            let rec_date = rec
                .get("日期")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            if let Some(sys) = rec.get_mut("系统").and_then(|x| x.as_array_mut()) {
                for s in sys {
                    let sys_name = s
                        .get("名称")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string();
                    if let Some(abn) = s.get_mut("异常").and_then(|x| x.as_array_mut()) {
                        for a in abn {
                            let has = a
                                .get("id")
                                .and_then(|x| x.as_str())
                                .map(|x| !x.trim().is_empty())
                                .unwrap_or(false);
                            if has {
                                continue;
                            }
                            let desc = a.get("描述").and_then(|x| x.as_str()).unwrap_or("");
                            let date = a
                                .get("日期")
                                .and_then(|x| x.as_str())
                                .unwrap_or(&rec_date);
                            a["id"] = json!(stable_source_id("fire", &sys_name, date, desc));
                            dirty = true;
                        }
                    }
                }
            }
        }
    }
    dirty
}

fn ensure_tenant_problem_ids(v: &mut Value) -> bool {
    let mut dirty = false;
    if let Some(map) = v.as_object_mut() {
        for rec in map.values_mut() {
            let date = rec
                .get("日期")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let Some(problems) = rec.get("问题项").and_then(|x| x.as_array()).cloned() else {
                continue;
            };
            let old_ids = rec
                .get("问题项ID")
                .and_then(|x| x.as_array())
                .cloned()
                .unwrap_or_default();
            let ids: Vec<Value> = problems
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let reuse = old_ids
                        .get(i)
                        .and_then(|x| x.as_str())
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string());
                    let id = reuse.unwrap_or_else(|| {
                        stable_source_id("tenant", "", &date, p.as_str().unwrap_or(""))
                    });
                    json!(id)
                })
                .collect();
            let next = Value::Array(ids);
            if rec.get("问题项ID") != Some(&next) {
                rec["问题项ID"] = next;
                dirty = true;
            }
        }
    }
    dirty
}

/// 楼层列已整体移除：启动迁移把旧数据里的独立「楼层」并入问题描述
/// （仅当描述里没写楼层时），然后删除该键。可重复执行。
fn ensure_ledger_floor(v: &mut Value) -> bool {
    let mut dirty = false;
    if let Some(recs) = v.get_mut("记录").and_then(|x| x.as_array_mut()) {
        for e in recs {
            let floor = e
                .get("楼层")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let desc = e
                .get("问题描述")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if floor.is_empty() || floor.eq_ignore_ascii_case("f0") || floor == "0F" {
                // F0 本来就是「不需要楼层」：直接删键
                if e.get("楼层").is_some() {
                    e.as_object_mut().unwrap().remove("楼层");
                    dirty = true;
                }
                continue;
            }
            if crate::ledger::extract_floor(&desc).is_empty() {
                let prefix = crate::ledger::display_floor(&floor);
                if !prefix.is_empty() {
                    e["问题描述"] = json!(format!("{prefix}{desc}"));
                }
            }
            e.as_object_mut().unwrap().remove("楼层");
            dirty = true;
        }
    }
    dirty
}

fn collect_json_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return,
    };
    for entry in rd.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.is_dir() {
            collect_json_files(&path, out);
        } else if path.extension().map(|x| x == "json").unwrap_or(false) {
            out.push(path);
        }
    }
}

fn strip_project_devices(v: &mut Value) -> bool {
    let mut dirty = false;
    if let Some(arr) = v.get_mut("楼栋").and_then(|x| x.as_array_mut()) {
        for b in arr {
            if let Some(sys) = b.get_mut("系统").and_then(|x| x.as_array_mut()) {
                for s in sys {
                    if let Some(o) = s.as_object_mut() {
                        if o.remove("设备").is_some() {
                            dirty = true;
                        }
                    }
                }
            }
        }
    }
    dirty
}

fn strip_record_devices(v: &mut Value) -> bool {
    let mut dirty = false;
    if let Some(map) = v.as_object_mut() {
        for rec in map.values_mut() {
            if let Some(sys) = rec.get_mut("系统").and_then(|x| x.as_array_mut()) {
                for s in sys {
                    if let Some(o) = s.as_object_mut() {
                        if o.remove("设备").is_some() {
                            dirty = true;
                        }
                    }
                    if let Some(abn) = s.get_mut("异常").and_then(|x| x.as_array_mut()) {
                        for a in abn {
                            if let Some(o) = a.as_object_mut() {
                                if o.remove("设备").is_some() {
                                    dirty = true;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    dirty
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> std::path::PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "wb_schema_{tag}_{}_{}",
            std::process::id(),
            stamp
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn fresh_install_gets_current_version_without_migration() {
        let root = temp_root("fresh");
        let rep = ensure_current(&root);
        assert_eq!(rep.original, CURRENT_DATA_VERSION);
        assert!(rep.applied.is_empty(), "全新安装不应跑迁移");
        assert_eq!(data_version(&root), CURRENT_DATA_VERSION);
        assert!(schema_path(&root).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_data_is_stamped_to_current_version() {
        let root = temp_root("legacy");
        let projects = root.join("data").join("projects");
        fs::create_dir_all(&projects).unwrap();
        fs::write(projects.join("项目.json"), r#"{"楼栋":[]}"#).unwrap();
        assert_eq!(data_version(&root), 0);

        let rep = ensure_current(&root);
        assert!(rep.changed());
        assert_eq!(rep.original, 0);
        assert_eq!(rep.current, CURRENT_DATA_VERSION);
        assert_eq!(rep.applied.len(), CURRENT_DATA_VERSION as usize);
        assert!(rep.warnings.is_empty());
        assert_eq!(data_version(&root), CURRENT_DATA_VERSION);
        // 业务文件原样保留
        let text = fs::read_to_string(projects.join("项目.json")).unwrap();
        assert_eq!(text, r#"{"楼栋":[]}"#);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn v1_data_drops_device_layer_and_flattens_type_library() {
        let root = temp_root("v1_to_v2");
        let data = root.join("data");
        fs::create_dir_all(data.join("projects")).unwrap();
        fs::create_dir_all(data.join("records").join("项目")).unwrap();
        fs::write(
            data.join("schema.json"),
            r#"{"data_version": 1, "app_version": "1.0.17"}"#,
        )
        .unwrap();
        fs::write(
            data.join("projects").join("项目.json"),
            r#"{"楼栋":[{"名称":"1#楼","系统":[{"名称":"消火栓系统","设备":["室内消火栓"]}]}]}"#,
        )
        .unwrap();
        fs::write(
            data.join("records").join("项目").join("2026-11.json"),
            r#"{"1#楼":{"系统":[{"名称":"消火栓系统","设备":["室内消火栓"],"状态":"部分异常","异常":[{"设备":"室内消火栓","描述":"栓口漏水"}]}]}}"#,
        )
        .unwrap();
        fs::write(
            data.join("anomaly_types.json"),
            r#"{"消火栓系统":{"室内消火栓":["栓口漏水"],"管网":["管网渗漏"]}}"#,
        )
        .unwrap();
        fs::write(
            data.join("standard_systems.json"),
            r#"{"消火栓系统":["室内消火栓"]}"#,
        )
        .unwrap();

        let rep = ensure_current(&root);
        assert_eq!(rep.current, CURRENT_DATA_VERSION);
        assert!(rep.warnings.is_empty(), "{:?}", rep.warnings);

        let proj: Value = serde_json::from_str(
            &fs::read_to_string(data.join("projects").join("项目.json")).unwrap(),
        )
        .unwrap();
        assert!(proj["楼栋"][0]["系统"][0].get("设备").is_none());
        assert_eq!(proj["楼栋"][0]["系统"][0]["名称"], "消火栓系统");

        let rec: Value = serde_json::from_str(
            &fs::read_to_string(data.join("records").join("项目").join("2026-11.json")).unwrap(),
        )
        .unwrap();
        assert!(rec["1#楼"]["系统"][0].get("设备").is_none());
        assert!(rec["1#楼"]["系统"][0]["异常"][0].get("设备").is_none());
        assert_eq!(rec["1#楼"]["系统"][0]["异常"][0]["描述"], "栓口漏水");

        let at: Value =
            serde_json::from_str(&fs::read_to_string(data.join("anomaly_types.json")).unwrap())
                .unwrap();
        assert_eq!(at["消火栓系统"], json!(["栓口漏水", "管网渗漏"]));

        let std: Value =
            serde_json::from_str(&fs::read_to_string(data.join("standard_systems.json")).unwrap())
                .unwrap();
        assert_eq!(std["消火栓系统"], json!([]));

        // 再跑一次：已无设备字段，保持可重复执行
        let again = ensure_current(&root);
        assert!(again.applied.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_json_is_reported_but_not_modified() {
        let root = temp_root("corrupt");
        let recs = root.join("data").join("records").join("项目");
        fs::create_dir_all(&recs).unwrap();
        fs::write(recs.join("2026-10.json"), "{ 这不是 JSON").unwrap();

        let rep = ensure_current(&root);
        assert!(rep.changed());
        assert!(
            rep.applied.iter().any(|s| s.contains("无法解析")),
            "应提示损坏文件：{:?}",
            rep.applied
        );
        // 损坏文件内容不能被改写
        let text = fs::read_to_string(recs.join("2026-10.json")).unwrap();
        assert_eq!(text, "{ 这不是 JSON");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn newer_data_version_is_not_downgraded() {
        let root = temp_root("newer");
        let data = root.join("data");
        fs::create_dir_all(data.join("projects")).unwrap();
        fs::write(
            data.join("schema.json"),
            format!(r#"{{"data_version":{}}}"#, CURRENT_DATA_VERSION + 5),
        )
        .unwrap();

        let rep = ensure_current(&root);
        assert_eq!(rep.original, CURRENT_DATA_VERSION + 5);
        assert_eq!(rep.current, CURRENT_DATA_VERSION + 5);
        assert!(rep.applied.is_empty());
        assert_eq!(rep.warnings.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn running_twice_is_idempotent() {
        let root = temp_root("idem");
        let projects = root.join("data").join("projects");
        fs::create_dir_all(&projects).unwrap();
        fs::write(projects.join("项目.json"), r#"{"楼栋":[]}"#).unwrap();

        let first = ensure_current(&root);
        assert!(first.changed());
        let second = ensure_current(&root);
        assert!(!second.changed(), "第二次启动不应重复迁移");
        assert!(second.applied.is_empty());
        let _ = fs::remove_dir_all(&root);
    }
}