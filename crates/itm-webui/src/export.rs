//! 导出适配：把 itm-view 的视图数据拼成 itm-docs 导出行，调用确定性导出内核。
//! 输出落在程序目录 outputs/，与旧版口径一致。
//!
//! 进度：所有导出都接受一个 `&mut dyn FnMut(&str, usize, usize)` 回调，
//! 由调用方（adapter）转成任务进度写进 TaskRegistry（前端 200ms 轮询）。

use itm_docs::{legacy_report, Ledger6Row, TenantLedgerRow};
use itm_view::{Dataset, InspectionRow, TenantVisitRow};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// 导出进度回调：(阶段说明, 已处理数, 总数)。
pub type Progress<'a> = &'a mut dyn FnMut(&str, usize, usize);

/// 导出任务进度：前端 400ms 轮询。同步导出瞬间完成，故 done 恒为 true。
#[derive(Clone, Debug)]
pub struct ExportProgress {
    pub percent: u32,
    pub phase: String,
    pub detail: Vec<String>,
    pub done: bool,
    pub error: Option<String>,
    pub cancelled: bool,
}

impl Default for ExportProgress {
    fn default() -> Self {
        Self { percent: 100, phase: "完成".into(), detail: vec![], done: true, error: None, cancelled: false }
    }
}

pub struct ExportState {
    pub progress: Mutex<HashMap<String, ExportProgress>>,
}

impl ExportState {
    pub fn new() -> Self {
        Self { progress: Mutex::new(HashMap::new()) }
    }

    /// outputs 目录（数据目录同级）。
    fn outputs_dir(data_dir: &Path) -> PathBuf {
        data_dir.parent().unwrap_or(data_dir).join("outputs")
    }

    /// 生成文件名（带时间戳，避免覆盖历史）。
    fn filename(project: &str, kind: &str, month: &str, ext: &str) -> String {
        let ts = chrono_like_now();
        let safe = safe_file_part(project);
        format!("{}_{}_{}_{}.{}", safe, kind, month, ts, ext)
    }

    /// 消防实测 Word（全套/仅汇总/仅明细）。
    pub fn fire_report(&self, ds: &Dataset, data_dir: &Path, project: &str, month: &str, sections: &str, task: &str, progress: Progress<'_>) -> Value {
        // 楼栋筛选与排序对齐旧版 docgen：
        // 1) 按项目楼栋名册顺序，排除本月忽略楼栋；
        // 2) 名册内且有本月记录的楼栋；
        // 3) 已从名册移除但仍有记录的「遗留楼栋」追加末尾。
        let roster: Vec<String> = ds.buildings.iter().map(|b| b.name.clone()).collect();
        let mut in_roster: Vec<legacy_report::ReportBuilding> = Vec::new();
        let mut legacy: Vec<legacy_report::ReportBuilding> = Vec::new();
        for name in &roster {
            if ds.ignored_contains(month, name, true) { continue; }
            if let Some(r) = ds.inspections.iter().find(|r| r.month == month && &r.building == name) {
                in_roster.push(report_building(ds, r));
            }
        }
        let mut leftovers: Vec<&InspectionRow> = ds.inspections.iter()
            .filter(|r| r.month == month && !roster.contains(&r.building))
            .collect();
        leftovers.sort_by(|a, b| itm_view::sort::natural(&a.building).cmp(&itm_view::sort::natural(&b.building)));
        for r in leftovers { legacy.push(report_building(ds, r)); }
        let mut buildings = in_roster;
        buildings.append(&mut legacy);
        if buildings.is_empty() {
            self.progress.lock().unwrap().insert(task.to_string(), ExportProgress {
                done: true, error: Some("本月没有可导出的楼栋记录".into()), ..Default::default()
            });
            return json!({ "ok": false, "error": "本月没有可导出的楼栋记录" });
        }
        let meta = fire_meta(ds, project, month);
        let name = Self::filename(project, "实测记录", month, "docx");
        let out = Self::outputs_dir(data_dir).join(&name);
        let sec = match sections {
            "summary" => legacy_report::ReportSections::SummaryOnly,
            "detail" => legacy_report::ReportSections::DetailOnly,
            _ => legacy_report::ReportSections::All,
        };
        let result = legacy_report::write_fire_report_sections_with_progress(&out, &meta, &buildings, sec, progress);
        self.finish(task, result, &out, &name)
    }

    /// 承租月检 Word 报告。
    pub fn tenant_report(&self, ds: &Dataset, data_dir: &Path, project: &str, month: &str, sort: &str, task: &str, progress: Progress<'_>) -> Value {
        // 单位范围对齐旧版：以基础名册为基准（含本月未走访的），再补记录里多出的单位（标已移除），
        // 排除本月忽略单位与 purged。
        let configured: Vec<String> = ds.tenant_names.clone();
        let month_visit = |name: &str| ds.visits.iter().find(|v| v.month == month && v.tenant == name);
        let mut names: Vec<String> = configured.iter()
            .filter(|n| !ds.ignored_contains(month, n, false))
            .cloned().collect();
        for v in ds.visits.iter().filter(|v| v.month == month) {
            if !names.contains(&v.tenant) && !ds.ignored_contains(month, &v.tenant, false) {
                names.push(v.tenant.clone());
            }
        }
        if names.is_empty() {
            self.progress.lock().unwrap().insert(task.to_string(), ExportProgress {
                done: true, error: Some("本月没有可导出的承租单位".into()), ..Default::default()
            });
            return json!({ "ok": false, "error": "本月没有可导出的承租单位" });
        }
        // 排序：已移除永远排最后，再按各档位，最后回落基础名册顺序。
        let base_index = |n: &str| configured.iter().position(|x| x == n).unwrap_or(usize::MAX);
        let status_of = |n: &str| month_visit(n).map(|v| normalize_status(&v.status)).unwrap_or("未检查");
        let rank = |s: &str| match sort {
            "abnormal" => match s { "异常" => 0u8, "正常" => 1, _ => 2 },
            "unchecked" => match s { "未检查" => 0, "异常" => 1, _ => 2 },
            _ => 0,
        };
        let problems_of = |n: &str| month_visit(n).map(|v| v.issues.len()).unwrap_or(0);
        let date_of = |n: &str| month_visit(n).map(|v| v.date.clone()).unwrap_or_default();
        if sort != "base" {
            names.sort_by(|a, b| {
                let removed_a = !configured.contains(a);
                let removed_b = !configured.contains(b);
                let primary = match sort {
                    "abnormal" | "unchecked" => rank(status_of(a)).cmp(&rank(status_of(b))),
                    "problems" => problems_of(b).cmp(&problems_of(a))
                        .then_with(|| rank(status_of(a)).cmp(&rank(status_of(b)))),
                    "date" => date_of(b).cmp(&date_of(a)),
                    _ => std::cmp::Ordering::Equal,
                };
                removed_a.cmp(&removed_b)
                    .then(primary)
                    .then_with(|| base_index(a).cmp(&base_index(b)))
                    .then_with(|| a.cmp(b))
            });
        }
        let opts = load_tenant_template(data_dir, project);
        let tenants: Vec<legacy_report::ReportTenant> = names.iter().map(|n| {
            let removed = !configured.contains(n);
            match month_visit(n) {
                Some(v) => report_tenant_with_advice(ds, v, removed, &opts.default_advice),
                None => legacy_report::ReportTenant {
                    name: n.clone(), date: String::new(), status: "未检查".into(),
                    problems: Vec::new(), advice: String::new(),
                    photo_dir: data_dir.join("photos").join("__none__"), removed,
                },
            }
        }).collect();
        let label = month_label(month);
        let meta = legacy_report::ReportMeta {
            title: legacy_report::TENANT_REPORT_DEFAULT_TITLE.to_string(),
            month_label: label.clone(),
            subtitle: String::new(),
            cover_rows: vec![
                ("项目名称".into(), project.to_string()),
                ("检查单位".into(), ds.maint_unit.clone()),
                ("检查人员".into(), ds.maint_people.clone()),
                ("检查月份".into(), label),
            ],
        };
        let name = Self::filename(project, "承租单位月检查报告", month, "docx");
        let out = Self::outputs_dir(data_dir).join(&name);
        let result = legacy_report::write_tenant_report_with_progress(&out, &meta, &tenants, &opts, progress);
        self.finish(task, result, &out, &name)
    }

    /// 隐患台账 Excel（6 列，与导入模板一致）。
    pub fn ledger_xlsx(&self, ds: &Dataset, data_dir: &Path, project: &str, ids: Option<&[String]>, task: &str, progress: Progress<'_>) -> Value {
        progress(&format!("正在整理 {} 条台账", ds.ledger.len()), 0, 1);
        let rows: Vec<Ledger6Row> = ds.ledger.iter()
            .filter(|r| match ids {
                None | Some([]) => true,                    // 空 ids = 全部
                Some(list) => list.contains(&r.source_key), // 只导出选中的行
            })
            .map(|r| Ledger6Row {
                found_date: r.found_date.clone(), building: r.building.clone(),
                desc: r.desc.clone(), close_date: r.close_date.clone(),
                repairer: r.repairer.clone(), remark: r.remark.clone(),
            })
            .collect();
        progress(&format!("正在写入 {} 行台账", rows.len()), 0, 1);
        let name = Self::filename(project, "隐患台账", "", "xlsx");
        let out = Self::outputs_dir(data_dir).join(&name);
        let result = itm_docs::write_ledger_xlsx_6col(&out, &rows);
        progress("正在保存文件", 1, 1);
        self.finish(task, result, &out, &name)
    }

    /// 校园隐患台账 Word（12 列横版 + 照片）。
    pub fn tenant_ledger_docx(&self, ds: &Dataset, data_dir: &Path, project: &str, month: &str, sort: &str, task: &str, progress: Progress<'_>) -> Value {
        let rows = build_tenant_ledger_rows(ds, month, sort);
        if rows.is_empty() {
            self.progress.lock().unwrap().insert(task.to_string(), ExportProgress {
                done: true, error: Some("本月没有需要列入台账的隐患（没有异常承租单位）".into()), ..Default::default()
            });
            return json!({ "ok": false, "error": "本月没有需要列入台账的隐患（没有异常承租单位）" });
        }
        let title = format!("{}校园安全隐患排查整改台账", project);
        // 副标题：单位 + 本月最晚检查日期（对齐旧版标题行）。
        let latest = ds.visits.iter().filter(|v| v.month == month).map(|v| v.date.clone())
            .max().unwrap_or_default();
        let subtitle = if latest.is_empty() {
            format!("单位：{}", project)
        } else {
            format!("单位：{}　　日期：{}", project, date_cn(&latest))
        };
        let name = Self::filename(project, "校园安全隐患排查整改台账", month, "docx");
        let out = Self::outputs_dir(data_dir).join(&name);
        let groups = tenant_photo_groups(ds, month);
        let result = itm_docs::write_tenant_ledger_docx_with_progress(&out, &title, &subtitle, &rows, &groups, progress);
        self.finish(task, result, &out, &name)
    }

    /// 校园隐患台账 Excel（12 列 + 照片表）。
    pub fn tenant_ledger_xlsx(&self, ds: &Dataset, data_dir: &Path, project: &str, month: &str, sort: &str, task: &str, progress: Progress<'_>) -> Value {
        let rows = build_tenant_ledger_rows(ds, month, sort);
        if rows.is_empty() {
            self.progress.lock().unwrap().insert(task.to_string(), ExportProgress {
                done: true, error: Some("本月没有需要列入台账的隐患（没有异常承租单位）".into()), ..Default::default()
            });
            return json!({ "ok": false, "error": "本月没有需要列入台账的隐患（没有异常承租单位）" });
        }
        let name = Self::filename(project, "校园安全隐患排查整改台账", month, "xlsx");
        let out = Self::outputs_dir(data_dir).join(&name);
        let groups = tenant_photo_groups(ds, month);
        let result = itm_docs::write_tenant_ledger_xlsx_with_progress(&out, &rows, &groups, progress);
        self.finish(task, result, &out, &name)
    }

    /// 照片包 zip（按 月份→类型→楼栋/单位 分目录）。
    pub fn photos_zip(&self, ds: &Dataset, data_dir: &Path, project: &str, month: &str, kind: &str, task: &str, progress: Progress<'_>, cancelled: &dyn Fn() -> bool) -> Value {
        if !matches!(kind, "" | "all" | "fire" | "tenant") {
            return json!({ "ok": false, "error": "照片类型不正确" });
        }
        let mut entries: Vec<(String, PathBuf)> = Vec::new();
        let mut skipped = 0usize;
        let fire_rows: Vec<&InspectionRow> = if kind != "tenant" {
            ds.inspections.iter().filter(|r| r.month == month).collect()
        } else { Vec::new() };
        let tenant_rows: Vec<&TenantVisitRow> = if kind != "fire" {
            ds.visits.iter().filter(|v| v.month == month).collect()
        } else { Vec::new() };
        let total_units = fire_rows.len() + tenant_rows.len();
        let mut done_units = 0usize;
        for r in &fire_rows {
            progress(&format!("正在收集照片（{}/{total_units}）：{}", done_units + 1, r.building), done_units, total_units);
            let dir = ds.inspection_photo_dir(r);
            collect_images(&dir, &format!("{}/实测记录照片/{}", month, safe_file_part(&r.building)), &mut entries, &mut skipped);
            done_units += 1;
        }
        for v in &tenant_rows {
            progress(&format!("正在收集照片（{}/{total_units}）：{}", done_units + 1, v.tenant), done_units, total_units);
            let dir = ds.tenant_photo_dir(v);
            collect_images(&dir, &format!("{}/租赁单位检查照片/{}", month, safe_file_part(&v.tenant)), &mut entries, &mut skipped);
            done_units += 1;
        }
        if entries.is_empty() {
            return json!({ "ok": false, "error": "所选月份没有可导出的照片" });
        }
        // 重名条目追加序号，避免归档冲突
        let mut seen = std::collections::HashSet::new();
        let mut unique: Vec<(String, PathBuf)> = Vec::new();
        for (name, path) in entries {
            let mut final_name = name.clone();
            let mut n = 1;
            while !seen.insert(final_name.clone()) {
                n += 1;
                let (base, ext) = match name.rsplit_once('.') {
                    Some((b, e)) => (b.to_string(), format!(".{e}")),
                    None => (name.clone(), String::new()),
                };
                final_name = format!("{base}({n}){ext}");
            }
            unique.push((final_name, path));
        }
        let name = Self::filename(project, "照片包", month, "zip");
        let out = Self::outputs_dir(data_dir).join(&name);
        let photos = unique.len();
        progress(&format!("正在打包 {photos} 张照片"), total_units, total_units);
        let result = write_zip_progress(&out, &unique, progress, total_units, cancelled);
        match result {
            Ok(()) => {
                let size = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
                let notice = if skipped > 0 { Some(format!("{skipped} 张照片损坏或无法读取，已跳过")) } else { None };
                self.progress.lock().unwrap().insert(task.to_string(), ExportProgress::default());
                json!({ "ok": true, "data": {
                    "filename": name, "path": name, "size": size,
                    "photos": photos, "skipped": skipped, "notice": notice, "groups": []
                }})
            }
            Err(e) => {
                self.progress.lock().unwrap().insert(task.to_string(), ExportProgress {
                    done: true, error: Some(e.clone()), ..Default::default()
                });
                json!({ "ok": false, "error": e })
            }
        }
    }

    fn finish(&self, task: &str, result: Result<(), String>, out: &Path, name: &str) -> Value {
        match result {
            Ok(()) => {
                let size = std::fs::metadata(out).map(|m| m.len()).unwrap_or(0);
                self.progress.lock().unwrap().insert(task.to_string(), ExportProgress::default());
                json!({ "ok": true, "data": {
                    "filename": name,
                    "path": name,
                    "download_url": format!("itm://localhost/download/{}", name),
                    "size": size
                }})
            }
            Err(e) => {
                self.progress.lock().unwrap().insert(task.to_string(), ExportProgress {
                    done: true, error: Some(e.clone()), ..Default::default()
                });
                json!({ "ok": false, "error": e })
            }
        }
    }

    pub fn progress(&self, task: &str) -> Value {
        let p = self.progress.lock().unwrap()
            .get(task).cloned().unwrap_or_default();
        json!({ "ok": true, "data": {
            "percent": p.percent, "phase": p.phase, "detail": p.detail,
            "elapsed_secs": 0, "done": p.done, "cancelled": p.cancelled,
            "error": p.error
        }})
    }

    pub fn cancel(&self, task: &str) -> Value {
        if let Some(p) = self.progress.lock().unwrap().get_mut(task) {
            p.cancelled = true;
        }
        ok()
    }

    /// 列出最近导出（最多 20 条）。
    pub fn list_outputs(&self, data_dir: &Path) -> Value {
        let mut items = Vec::new();
        if let Ok(entries) = std::fs::read_dir(Self::outputs_dir(data_dir)) {
            for e in entries.flatten() {
                if !e.path().is_file() { continue; }
                let meta = match e.metadata() { Ok(m) => m, Err(_) => continue };
                items.push(json!({
                    "filename": e.file_name().to_string_lossy(),
                    "size": meta.len(),
                    "modified": meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0)
                }));
            }
        }
        items.sort_by(|a, b| b["modified"].as_u64().unwrap_or(0).cmp(&a["modified"].as_u64().unwrap_or(0)));
        items.truncate(20);
        json!({ "ok": true, "data": items })
    }
}

fn ok() -> Value { json!({ "ok": true }) }

fn report_building(ds: &Dataset, r: &InspectionRow) -> legacy_report::ReportBuilding {
    legacy_report::ReportBuilding {
        name: r.building.clone(),
        date: r.date.clone(),
        date_note: legacy_report::format_date_note(&r.date, &r.extra_dates),
        systems: r.systems.iter().map(|s| legacy_report::ReportSystem {
            name: s.name.clone(),
            // 保留原始状态：只标「部分异常」但未填描述的系统也必须显示为异常（旧版语义）。
            ok: s.ok,
            findings: s.findings.iter().filter_map(|f| {
                // 对齐旧版 anomaly_label：类型非空时「类型（描述）」或仅类型；否则仅描述。
                let d = f.desc.trim();
                let t = f.kind.trim();
                if t.is_empty() {
                    if d.is_empty() { None } else { Some(d.to_string()) }
                } else if !d.is_empty() && d != t {
                    Some(format!("{t}（{d}）"))
                } else {
                    Some(t.to_string())
                }
            }).collect(),
        }).collect(),
        handling: r.handling.clone(),
        photo_dir: ds.inspection_photo_dir(r),
    }
}

/// 状态归一化（对齐旧版 status_of）：异常/有问题→异常，空/未知→未检查，其余正常。
fn normalize_status(s: &str) -> &'static str {
    match s.trim() {
        "异常" | "有问题" => "异常",
        "" => "未检查",
        "正常" => "正常",
        _ => "未检查",
    }
}

fn report_tenant(ds: &Dataset, v: &TenantVisitRow, removed: bool) -> legacy_report::ReportTenant {
    legacy_report::ReportTenant {
        name: v.tenant.clone(),
        date: v.date.clone(),
        status: normalize_status(&v.status).to_string(),
        problems: v.issues.iter().map(|i| i.desc.clone()).collect(),
        advice: v.advice.clone(),
        photo_dir: ds.tenant_photo_dir(v),
        removed,
    }
}

/// 整改建议按旧版 advice_of 口径生成：
/// 来源=auto 时用当前词库/规则重算；手填建议保留；空建议且无问题项时回落模板默认建议。
fn report_tenant_with_advice(ds: &Dataset, v: &TenantVisitRow, removed: bool, default_advice: &str) -> legacy_report::ReportTenant {
    let problems: Vec<String> = v.issues.iter().map(|i| i.desc.clone()).collect();
    let advice = if !v.advice.trim().is_empty() {
        if v.advice_src.trim() == "auto" {
            itm_docs::advice::recommend_advice(&problems, &ds.problem_library)
        } else {
            v.advice.clone()
        }
    } else if problems.is_empty() {
        default_advice.trim().to_string()
    } else {
        String::new()
    };
    legacy_report::ReportTenant {
        name: v.tenant.clone(),
        date: v.date.clone(),
        status: normalize_status(&v.status).to_string(),
        problems,
        advice,
        photo_dir: ds.tenant_photo_dir(v),
        removed,
    }
}

fn build_tenant_ledger_rows(ds: &Dataset, month: &str, sort: &str) -> Vec<TenantLedgerRow> {
    // 单位范围：异常状态（归一后）且非本月忽略；按 sort 排序（与承租报告同规则）。
    let configured: Vec<String> = ds.tenant_names.clone();
    let is_abnormal = |v: &TenantVisitRow| normalize_status(&v.status) == "异常";
    let mut visitors: Vec<&TenantVisitRow> = ds.visits.iter()
        .filter(|v| v.month == month && is_abnormal(v) && !ds.ignored_contains(month, &v.tenant, false))
        .collect();
    let base_index = |n: &str| configured.iter().position(|x| x == n).unwrap_or(usize::MAX);
    let rank_status = |s: &str| match (sort, normalize_status(s)) {
        ("abnormal", "异常") => 0u8,
        ("abnormal", "正常") => 1,
        ("unchecked", "未检查") => 0,
        ("unchecked", "异常") => 1,
        _ => 2,
    };
    if sort == "problems" {
        visitors.sort_by(|a, b| b.issues.len().cmp(&a.issues.len())
            .then_with(|| rank_status(&a.status).cmp(&rank_status(&b.status)))
            .then_with(|| base_index(&a.tenant).cmp(&base_index(&b.tenant))));
    } else if sort == "date" {
        visitors.sort_by(|a, b| b.date.cmp(&a.date)
            .then_with(|| rank_status(&a.status).cmp(&rank_status(&b.status)))
            .then_with(|| base_index(&a.tenant).cmp(&base_index(&b.tenant))));
    } else if sort == "abnormal" || sort == "unchecked" {
        visitors.sort_by(|a, b| rank_status(&a.status).cmp(&rank_status(&b.status))
            .then_with(|| base_index(&a.tenant).cmp(&base_index(&b.tenant))));
    } else if sort != "base" {
        visitors.sort_by(|a, b| base_index(&a.tenant).cmp(&base_index(&b.tenant)));
    }
    let mut rows = Vec::new();
    let mut seq = 0usize;
    for v in visitors {
        // 异常但未填问题项的单位也保留一行（旧版：问题写「（未填写具体问题）」，等级/时限「—」）。
        if v.issues.is_empty() {
            seq += 1;
            rows.push(TenantLedgerRow {
                seq, tenant: v.tenant.clone(), dept: String::new(), date: v.date.clone(), item: "消防安全".into(),
                hazard: format!("{}：（未填写具体问题）", v.tenant),
                level: "—".into(), measure: v.advice.clone(), deadline: "—".into(),
                owner: String::new(), result: String::new(), close_date: String::new(), remark: String::new(),
            });
            continue;
        }
        for (idx, issue) in v.issues.iter().enumerate() {
            seq += 1;
            let level = hazard_level(&issue.desc);
            rows.push(TenantLedgerRow {
                seq,
                tenant: v.tenant.clone(),
                dept: String::new(), // 第 2 列「部门/院系」留空
                date: v.date.clone(),
                item: "消防安全".into(),
                hazard: format!("{}：{}", v.tenant, issue.desc), // 第 5 列带单位前缀
                level: level.into(),
                measure: hazard_advice(ds, v, &issue.desc, idx),
                deadline: hazard_deadline(&issue.desc, level).into(),
                owner: String::new(),
                result: String::new(),
                close_date: String::new(),
                remark: String::new(),
            });
        }
    }
    rows
}

// 隐患等级规则：与旧版 ledger_docgen.rs 的 LEVEL_RULES 完全一致（按优先级顺序匹配）。
const LEVEL_RULES: &[(&str, &str)] = &[
    (r"安全出口.*(锁闭|封堵|数量不足|无法开启)", "高"),
    (r"疏散(通道|楼梯|楼梯间|走道).*(堆放|堵塞|占用|锁闭|封闭)", "高"),
    (r"(消火栓|消防栓).*(无水|压力不足)", "高"),
    (r"(消防水泵|稳压|消防水池|消防水箱|水泵接合器|消防电源).*(故障|失效|不足|未处于自动|不能)", "高"),
    (r"防火卷帘.*(不能正常工作|故障|损坏)", "高"),
    (r"(手报|消报|手动报警|声光报警|火灾探测器).*(不能正常工作|故障|失效|误报)", "高"),
    (r"防火封堵|未封堵|孔洞.*(未|没有)", "高"),
    (r"(防盗窗|广告牌).*(逃生口|逃生窗|遮挡)", "高"),
    (r"违规住人|夹层住人", "高"),
    (r"电动自行车.*(室内|楼道|楼梯间)|室内.*充电", "高"),
    (r"易燃易爆|危险品", "高"),
    (r"燃气.*(泄漏|阀门未关闭)", "高"),
    (r"消防设施.*(停用|擅自停用)", "高"),
    (r"动火.*(未审批|无监护)", "高"),
    (r"消防控制室.*无人值班", "高"),
    (r"消防车通道.*(占用|堵塞|被占用)", "高"),
    (r"上月检查.*未整改", "高"),
    (r"状态卡|检查卡|检查记录|巡查记录|维保记录|台账|制度|责任人|记录", "低"),
    (r"灭火器", "中"),
    (r"安全出口灯具|疏散指示|应急照明", "中"),
    (r"防火门|闭门器|顺序器", "中"),
    (r"(消火栓|消防栓).*(缺少|缺失|丢失|损坏|柜门|箱门|遮挡|堵塞|堆放|灭火器)", "中"),
    (r"水带|水枪|连接头", "中"),
    (r"电气|电线|插座|配电箱|大功率|线路", "中"),
    (r"培训|演练", "中"),
    (r"油烟|厨房", "中"),
    (r"仓库|堆垛", "中"),
    (r"燃气|软管|灶具", "中"),
    (r"消防器材.*挪用|灭火器.*挪用", "中"),
    (r"消防设施.*(故障|报修)", "中"),
    (r"标志|标识", "中"),
];

// 整改时限规则：与旧版 DEADLINE_RULES 完全一致。
const DEADLINE_RULES: &[(&str, &str)] = &[
    (r"(消火栓|消防栓).*(无水|压力不足)", "30日"),
    (r"消防水泵|稳压|消防水池|消防水箱|水泵接合器|消防电源", "30日"),
    (r"防火卷帘", "30日"),
    (r"防火封堵|未封堵|孔洞|防火分隔|管道井", "30日"),
    (r"安全出口.*(数量不足|不足)", "30日"),
    (r"疏散门.*(开启方向|方向错误)", "30日"),
    (r"防盗窗|逃生口|逃生窗", "30日"),
    (r"电气线路|私拉乱接|线缆杂乱|未穿管|线路老化|老化.*线路", "30日"),
    (r"装修材料|阻燃|保温材料", "30日"),
    (r"仓库.*(未分隔|分隔)|冷库", "30日"),
    (r"消防设施.*(停用|擅自停用)", "30日"),
    (r"灭火器.*(过期|压力不足|失压|收走|未配置|数量不足|失效)", "7日"),
    (r"更换|充装|补配|补齐", "7日"),
    (r"(水带|水枪|连接头|灯具|闭门器|顺序器|探测器|手报|消报|声光|广播|箱门|柜门).*(缺少|缺失|丢失|损坏|脱落|故障|不亮|不能)", "7日"),
    (r"(缺少|缺失|丢失).*(水带|水枪|连接头|灯具|闭门器|顺序器|探测器|手报|消报|声光|广播|箱门|柜门)", "7日"),
    (r"培训|演练", "7日"),
    (r"油烟|厨房", "7日"),
    (r"燃气|软管|灶具", "7日"),
    (r"维修|报修", "7日"),
    (r"标志|标识", "7日"),
    (r"未整改", "7日"),
    (r"消火栓.*(内|柜门|箱门).*(灭火器|堵塞|遮挡)", "1日"),
    (r"清理|移开|移除|归位|关闭|开启|解除|拆除|劝离|停止|搬离|恢复|禁止", "1日"),
    (r"遮挡|堵塞|堆放|占用|锁闭|封堵|常开|挪用|超负荷|违规住人|违规动火|燃气泄漏", "1日"),
    (r"记录|台账|状态卡|检查卡|制度|责任人|巡查", "1日"),
];

fn classify_rules(text: &str, rules: &[(&'static str, &'static str)], fallback: &'static str) -> &'static str {
    for (pattern, value) in rules {
        if let Ok(re) = regex::Regex::new(pattern) {
            if re.is_match(text) { return value; }
        }
    }
    fallback
}

/// 单条隐患的整改措施（对齐旧版 hazard_advice）：
/// 手填建议按行对应问题（只有一行时视为整户统一要求），否则按词库/规则自动生成。
fn hazard_advice(ds: &Dataset, v: &TenantVisitRow, problem: &str, index: usize) -> String {
    let manual = v.advice.trim();
    let source = v.advice_src.trim();
    if source != "auto" && !manual.is_empty() {
        let lines: Vec<String> = manual.lines()
            .map(|l| strip_leading_number(l.trim()).trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        if let Some(line) = lines.get(index) { return line.clone(); }
        if lines.len() == 1 { return lines[0].clone(); }
    }
    let auto = itm_docs::advice::recommend_advice(&[problem.to_string()], &ds.problem_library);
    let joined = auto.lines()
        .map(|l| strip_leading_number(l.trim()).trim().to_string())
        .map(|l| l.trim_end_matches(['。', '；', ';', '，', ',']).to_string())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>().join("；");
    if joined.is_empty() { itm_docs::advice::ADVICE_FALLBACK.to_string() } else { format!("{joined}。") }
}

/// 去掉「1. 」形式的前导编号。
fn strip_leading_number(line: &str) -> &str {
    if let Some((num, body)) = line.split_once(". ") {
        if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
            return body;
        }
    }
    line
}

fn hazard_level(desc: &str) -> &'static str {
    classify_rules(desc, LEVEL_RULES, "中")
}

fn hazard_deadline(desc: &str, level: &str) -> &'static str {
    let fallback = match level { "高" | "低" => "1日", _ => "7日" };
    classify_rules(desc, DEADLINE_RULES, fallback)
}

fn fire_meta(ds: &Dataset, project: &str, month: &str) -> legacy_report::ReportMeta {
    legacy_report::ReportMeta {
        title: "消 防 设 施 维 保 实 测 记 录".into(),
        month_label: month_label(month),
        subtitle: "建筑消防设施月度检查".into(),
        cover_rows: vec![
            ("项目名称".into(), project.to_string()),
            ("维保单位".into(), ds.maint_unit.clone()),
            ("维保人员".into(), ds.maint_people.clone()),
            ("项目负责人".into(), ds.tech_lead.clone()),
        ],
    }
}

/// 收集本月各单位照片目录（供台账第二页/Sheet2）。
fn tenant_photo_groups(ds: &Dataset, month: &str) -> Vec<itm_docs::TenantPhotoGroup> {
    ds.visits.iter()
        .filter(|v| v.month == month)
        .map(|v| itm_docs::TenantPhotoGroup { tenant: v.tenant.clone(), dir: ds.tenant_photo_dir(v) })
        .collect()
}

/// 月份显示为「YYYY年M月」（去前导零，对齐旧版 month_label）。
fn month_label(m: &str) -> String {
    let (y, mo) = split_month(m);
    let month_num = mo.trim_start_matches('0');
    let month_num = if month_num.is_empty() { mo } else { month_num };
    if y.is_empty() || mo.is_empty() { return m.to_string(); }
    format!("{}年{}月", y, month_num)
}

/// 读取旧版承租报告模板（项目级优先，全局回退），字段与旧版 TenantTemplate 一致。
fn load_tenant_template(data_dir: &Path, project: &str) -> legacy_report::TenantReportOptions {
    let mut opts = legacy_report::TenantReportOptions::default();
    let candidates = [
        data_dir.join("tenant_report_templates").join(format!("{}.json", sanitize_file(project))),
        data_dir.join("tenant_report_template.json"),
    ];
    let text = candidates.iter().find_map(|p| std::fs::read_to_string(p).ok());
    let Some(text) = text else { return opts; };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return opts; };
    let get = |k: &str| v.get(k).and_then(|x| x.as_str()).map(|s| s.to_string());
    if let Some(t) = get("报告标题").filter(|s| !s.trim().is_empty()) { opts.title = t; }
    if let Some(u) = get("检查单位") { opts.unit = u; }
    if let Some(s) = get("检查人员") { opts.staff = s; }
    if let Some(i) = get("报告说明") { opts.intro = i; }
    if let Some(d) = get("默认整改建议") { opts.default_advice = d; }
    if let Some(c) = get("结尾说明") { opts.closing = c; }
    if let Some(b) = v.get("附现场照片").and_then(|x| x.as_bool()) { opts.include_photos = b; }
    opts
}

fn sanitize_file(s: &str) -> String {
    s.chars().map(|c| if "\\/:*?\"<>|".contains(c) || c.is_control() { '_' } else { c }).collect()
}

fn split_month(m: &str) -> (&str, &str) {
    m.split_once('-').unwrap_or((m, ""))
}

fn safe_file_part(s: &str) -> String {
    // 控制字符也要替换，否则 Windows 下 File::create 会因非法文件名失败。
    s.chars().map(|c| if "\\/:*?\"<>|".contains(c) || c.is_control() { '_' } else { c })
        .collect::<String>().trim().trim_end_matches('.').to_string()
}

fn chrono_like_now() -> String {
    // 纳秒时间戳：避免同一秒内连续导出两次生成同名文件互相覆盖。
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{}", nanos)
}

fn collect_images(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>, skipped: &mut usize) {
    let Ok(entries) = std::fs::read_dir(dir) else { return; };
    let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path())
        .filter(|p| p.is_file())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            !name.starts_with('.')
        })
        .filter(|p| {
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
            itm_view::gallery::is_supported_image_ext(ext)
        })
        .collect();
    files.sort_by(|a, b| itm_view::sort::natural(&a.file_name().unwrap_or_default().to_string_lossy())
        .cmp(&itm_view::sort::natural(&b.file_name().unwrap_or_default().to_string_lossy())));
    for p in files {
        // 校验图片魔数，损坏文件跳过并计数（与旧版一致）
        match std::fs::read(&p) {
            Ok(bytes) if is_image_magic(&bytes) => {
                let name = p.file_name().unwrap().to_string_lossy().to_string();
                out.push((format!("{}/{}", prefix, name), p));
            }
            _ => *skipped += 1,
        }
    }
}

/// JPEG/PNG/BMP 文件头魔数校验。
fn is_image_magic(bytes: &[u8]) -> bool {
    if bytes.len() < 3 { return false; }
    let jpeg = bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF;
    let png = bytes.len() >= 8 && &bytes[0..8] == &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let bmp = bytes.len() >= 2 && &bytes[0..2] == b"BM";
    jpeg || png || bmp
}

fn write_zip(path: &Path, entries: &[(String, PathBuf)]) -> Result<(), String> {
    let mut skip = |_: &str, _: usize, _: usize| {};
    write_zip_core(path, entries, &mut skip, 0, &|| false)
}

/// 带进度的打包：每写入一张照片就回报一次（照片包可能几百 MB，必须能看着它走）。
fn write_zip_progress(
    path: &Path,
    entries: &[(String, PathBuf)],
    progress: Progress<'_>,
    phase_base: usize,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    write_zip_core(path, entries, progress, phase_base, cancelled)
}

fn write_zip_core(
    path: &Path,
    entries: &[(String, PathBuf)],
    progress: Progress<'_>,
    phase_base: usize,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    use std::io::Write;
    // 先写 .tmp 再改名：中途失败或断电不会留下半个 zip 顶替好的旧文件。
    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension().and_then(|s| s.to_str()).unwrap_or("zip")
    ));
    let result = (|| -> Result<(), String> {
        let file = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
        let mut zip = zip::ZipWriter::new(file);
        let opts: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        let total = entries.len();
        for (i, (name, src)) in entries.iter().enumerate() {
            if cancelled() {
                return Err("已取消".into());
            }
            progress(
                &format!("正在打包照片（{}/{total}）：{name}", i + 1),
                phase_base + i + 1,
                phase_base + total,
            );
            zip.start_file(name, opts).map_err(|e| e.to_string())?;
            let bytes = std::fs::read(src).map_err(|e| e.to_string())?;
            zip.write_all(&bytes).map_err(|e| e.to_string())?;
        }
        let inner = zip.finish().map_err(|e| e.to_string())?;
        inner.sync_all().map_err(|e| e.to_string())?;
        Ok(())
    })();
    match result {
        Ok(()) => std::fs::rename(&tmp, path).map_err(|e| format!("保存照片包失败：{e}")),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// 把 YYYY-MM-DD 显示成「YYYY年M月D日」（去前导零）。
fn date_cn(d: &str) -> String {
    let p: Vec<&str> = d.split('-').collect();
    if p.len() != 3 { return d.to_string(); }
    let mo = p[1].trim_start_matches('0');
    let day = p[2].trim_start_matches('0');
    format!("{}年{}月{}日", p[0], if mo.is_empty() { p[1] } else { mo }, if day.is_empty() { p[2] } else { day })
}

#[cfg(test)]
mod export_rules_tests {
    use super::*;

    #[test]
    fn hazard_level_matches_legacy_rules() {
        // 旧版明确判「高」的若干条
        for d in ["安全出口锁闭", "疏散通道堆放杂物", "消火栓无水", "防火卷帘故障",
                  "消防控制室无人值班", "消防车通道被占用", "上月检查未整改", "易燃易爆物品堆放"] {
            assert_eq!(hazard_level(d), "高", "应为高：{d}");
        }
        // 低风险
        for d in ["灭火器检查记录缺失", "疏散指示状态卡未更新", "消防巡查台账未填写"] {
            assert_eq!(hazard_level(d), "低", "应为低：{d}");
        }
        // 中风险
        for d in ["灭火器过期", "安全出口灯具损坏", "配电箱线路杂乱但未老化", "应急照明不亮"] {
            assert_eq!(hazard_level(d), "中", "应为中：{d}");
        }
    }

    #[test]
    fn hazard_deadline_matches_legacy_rules() {
        // 旧版期望
        assert_eq!(hazard_deadline("消火栓无水", "高"), "30日");
        assert_eq!(hazard_deadline("灭火器过期", "中"), "7日");
        assert_eq!(hazard_deadline("疏散通道堆放杂物", "高"), "1日");
        assert_eq!(hazard_deadline("灭火器无检查记录", "低"), "1日");
        assert_eq!(hazard_deadline("安全出口标志缺失", "中"), "7日");
        // 无法识别时按等级回落
        assert_eq!(hazard_deadline("某种未见过的问题描述", "高"), "1日");
        assert_eq!(hazard_deadline("某种未见过的问题描述", "低"), "1日");
        assert_eq!(hazard_deadline("某种未见过的问题描述", "中"), "7日");
    }

    #[test]
    fn month_label_strips_leading_zero() {
        assert_eq!(month_label("2026-01"), "2026年1月");
        assert_eq!(month_label("2026-12"), "2026年12月");
        assert_eq!(month_label("bad"), "bad");
    }

    #[test]
    fn status_normalization_matches_legacy() {
        assert_eq!(normalize_status("异常"), "异常");
        assert_eq!(normalize_status("有问题"), "异常");
        assert_eq!(normalize_status("正常"), "正常");
        assert_eq!(normalize_status(""), "未检查");
        assert_eq!(normalize_status("随便什么"), "未检查");
    }
}
