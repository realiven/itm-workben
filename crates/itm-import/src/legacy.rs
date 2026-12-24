//! 旧目录结构解析。

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

// 当前正在解析的 JSON 文件：让 `text` / `string_array` 能把「字段类型不符」记到
// 正确的文件名上。导入器是单线程的，线程局部上下文足够。
thread_local! {
    static AUDIT: RefCell<AuditState> = RefCell::new(AuditState::default());
}

#[derive(Default)]
struct AuditState {
    file: String,
    problems: Vec<String>,
}

fn audit_type(file: &str, field: &str, expected: &str, actual: &str) {
    AUDIT.with(|slot| {
        slot.borrow_mut().problems.push(format!(
            "字段类型不符（已按空值处理）：{file} 的「{field}」应为{expected}，实际为{actual}"
        ));
    });
}

fn json_kind(v: &J) -> &'static str {
    match v {
        J::Null => "空值",
        J::Bool(_) => "布尔值",
        J::Number(_) => "数字",
        J::String(_) => "字符串",
        J::Array(_) => "数组",
        J::Object(_) => "对象",
    }
}

use itm_core::clock::Hlc;
use itm_core::entity::Entity;
use itm_core::ids::{DeviceId, EntityId, Id128};
use itm_core::ledger::{LedgerOverride, LedgerSource, split_source_issue, split_source_key};
use itm_core::op::{Deps, EntityKind, Op, ZERO_HASH};
use itm_core::value::Value;
use serde_json::Value as J;
use sha2::{Digest, Sha256};

#[derive(Default)]
pub struct Counts {
    pub projects: usize,
    pub buildings: usize,
    pub systems: usize,
    pub inspections: usize,
    pub inspection_systems: usize,
    pub findings: usize,
    pub tenants: usize,
    pub visits: usize,
    pub issues: usize,
    pub ledger_rows: usize,
    pub ledger_matched: usize,
    pub ledger_unmatched: usize,
    pub ledger_manual: usize,
    pub ledger_quarantined: usize,
    pub photos: usize,
    pub photo_bytes: u64,
    pub photo_unique: usize,
    pub photo_duplicate_bytes: u64,
    pub missing_photo_refs: usize,
}

/// 无法安全归属的旧数据：原样保留，等人确认。绝不自动合并、绝不丢弃。
pub struct Quarantine {
    pub kind: &'static str,
    pub reason: String,
    pub project: String,
    pub row: J,
}

pub struct PhotoFile {
    pub rel: String,
    pub owner_type: &'static str,
    pub project: String,
    pub month: String,
    pub owner: String,
    pub sha256: String,
    pub bytes: u64,
}

/// 旧台账来源组合身份：旧来源 ID 不含楼栋/月份（内容哈希会撞车），
/// 必须连同类型、月份、楼栋/单位、实测系统一起匹配。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct LegacySourceKey {
    project: String,
    kind: String,
    source_id: String,
    month: String,
    owner: String,
    system: String,
}

impl LegacySourceKey {
    fn fire(project: &str, source_id: &str, month: &str, building: &str, system: &str) -> Self {
        Self {
            project: project.to_string(),
            kind: "fire".to_string(),
            source_id: source_id.to_string(),
            month: month.to_string(),
            owner: building.to_string(),
            system: system.to_string(),
        }
    }

    fn tenant(project: &str, source_id: &str, month: &str, tenant: &str) -> Self {
        Self {
            project: project.to_string(),
            kind: "tenant".to_string(),
            source_id: source_id.to_string(),
            month: month.to_string(),
            owner: tenant.to_string(),
            system: String::new(),
        }
    }

    fn label(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            self.kind, self.owner, self.month, self.system, self.source_id
        )
    }
}

pub struct Importer {
    pub data: PathBuf,
    device: DeviceId,
    seq: u64,
    hlc_ms: u64,

    pub entities: Vec<Entity>,
    pub sources: Vec<LedgerSource>,
    pub manual: Vec<LedgerSource>,
    pub overrides: BTreeMap<String, LedgerOverride>,
    pub deleted_sources: BTreeSet<String>,
    pub photos: Vec<PhotoFile>,
    pub quarantine: Vec<Quarantine>,
    pub problems: Vec<String>,
    pub corrupt_files: Vec<String>,
    pub problem_library: Vec<(String, String)>,
    pub note_library: Vec<String>,
    pub counts: Counts,

    projects: BTreeMap<String, EntityId>,
    buildings: BTreeMap<(String, String), EntityId>,
    systems: BTreeMap<String, EntityId>,
    tenants: BTreeMap<(String, String), EntityId>,
    /// 旧来源组合身份（项目+类型+来源ID+月份+楼栋/单位+实测系统）→ 台账来源键
    legacy_sources: BTreeMap<LegacySourceKey, String>,
    /// 旧来源组合身份重复（同一组合下出现多次）的集合
    ambiguous_sources: BTreeSet<LegacySourceKey>,
    /// 台账来源键 → 源记录描述（对账用）
    source_desc: BTreeMap<String, String>,
    seen_inspections: BTreeSet<(String, String, String)>,
    seen_visits: BTreeSet<(String, String, String)>,
}

impl Importer {
    pub fn new(data: PathBuf) -> Self {
        Self {
            data,
            device: Id128::derive("import-device", &["1.0.0"]),
            seq: 0,
            hlc_ms: 1,
            entities: Vec::new(),
            sources: Vec::new(),
            manual: Vec::new(),
            overrides: BTreeMap::new(),
            deleted_sources: BTreeSet::new(),
            photos: Vec::new(),
            quarantine: Vec::new(),
            problems: Vec::new(),
            corrupt_files: Vec::new(),
            problem_library: Vec::new(),
            note_library: Vec::new(),
            counts: Counts::default(),
            projects: BTreeMap::new(),
            buildings: BTreeMap::new(),
            systems: BTreeMap::new(),
            tenants: BTreeMap::new(),
            legacy_sources: BTreeMap::new(),
            ambiguous_sources: BTreeSet::new(),
            source_desc: BTreeMap::new(),
            seen_inspections: BTreeSet::new(),
            seen_visits: BTreeSet::new(),
        }
    }

    pub fn scan(&mut self) -> Result<(), String> {
        self.scan_projects()?;
        self.scan_records()?;
        self.scan_tenants()?;
        self.scan_ledger()?;
        self.scan_libraries()?;
        self.scan_photos()?;
        // 把字段类型审计收集到的问题并入报告。
        AUDIT.with(|slot| {
            let mut state = slot.borrow_mut();
            self.problems.append(&mut state.problems);
            state.problems.clear();
        });
        self.problems.sort();
        self.problems.dedup();
        Ok(())
    }

    // ---------- 实体写入 ----------

    fn add(&mut self, kind: EntityKind, id: EntityId, fields: BTreeMap<String, Value>) {
        // 重复身份的实体只写第一条，重复的记入 problems 并原样保留在隔离区等人确认。
        // 旧数据里同名/id 或同「楼宇+日期+描述」的手工行可能撞车；不处理会让产物里出现
        // 两行同 ID 的实体，导入新库时后者覆盖前者，等于静默丢一条。
        if self.entities.iter().any(|e| e.kind == kind && e.id == id) {
            self.problems.push(format!(
                "重复的实体身份已跳过：{} / {}",
                kind.tag(),
                id.to_hex()
            ));
            self.quarantine.push(Quarantine {
                kind: "duplicate_entity",
                reason: format!("实体身份重复：{} / {}", kind.tag(), id.to_hex()),
                project: String::new(),
                row: fields
                    .iter()
                    .map(|(k, v)| (k.clone(), value_to_json(v)))
                    .collect(),
            });
            return;
        }
        self.seq += 1;
        self.hlc_ms += 1;
        let mut entity = Entity::new(kind, id);
        let op = Op::new(
            self.device,
            self.seq,
            Hlc::new(self.hlc_ms, 0),
            Deps::new(),
            kind,
            id,
            fields,
            ZERO_HASH,
        );
        entity.apply(&op);
        self.entities.push(entity);
    }

    fn ensure_system(&mut self, name: &str) -> EntityId {
        let name = name.trim();
        if let Some(id) = self.systems.get(name) {
            return *id;
        }
        let id = Id128::derive("system", &[name]);
        let mut f = BTreeMap::new();
        f.insert("name".into(), Value::text(name));
        self.add(EntityKind::System, id, f);
        self.systems.insert(name.to_string(), id);
        self.counts.systems += 1;
        id
    }

    fn ensure_building(&mut self, project: &str, project_id: EntityId, name: &str) -> EntityId {
        let name = name.trim();
        let key = (project.to_string(), name.to_string());
        if let Some(id) = self.buildings.get(&key) {
            return *id;
        }
        let id = Id128::derive("building", &[project, name]);
        let mut f = BTreeMap::new();
        f.insert("project_id".into(), Value::text(project_id.to_hex()));
        f.insert("name".into(), Value::text(name));
        self.add(EntityKind::Building, id, f);
        self.buildings.insert(key, id);
        self.counts.buildings += 1;
        id
    }

    fn set_building_systems(&mut self, project: &str, name: &str, systems: &[String]) {
        let key = (project.to_string(), name.trim().to_string());
        let Some(id) = self.buildings.get(&key).copied() else {
            return;
        };
        let Some(entity) = self.entities.iter_mut().find(|e| e.id == id) else {
            return;
        };
        // 只保存配置里明确列出的系统；历史月度记录可能还有额外系统，以记录为准。
        let state = itm_core::merge::FieldState {
            value: Value::text(systems.join("\n")),
            stamp: itm_core::op::Stamp {
                device: self.device,
                seq: self.seq,
                hlc: Hlc::new(self.hlc_ms, 0),
            },
            deps: Deps::new(),
        };
        entity.fields.insert("systems".into(), state);
    }

    fn ensure_tenant(&mut self, project: &str, project_id: EntityId, name: &str) -> EntityId {
        let name = name.trim();
        let key = (project.to_string(), name.to_string());
        if let Some(id) = self.tenants.get(&key) {
            return *id;
        }
        let id = Id128::derive("tenant", &[project, name]);
        let mut f = BTreeMap::new();
        f.insert("project_id".into(), Value::text(project_id.to_hex()));
        f.insert("name".into(), Value::text(name));
        self.add(EntityKind::Tenant, id, f);
        self.tenants.insert(key, id);
        self.counts.tenants += 1;
        id
    }

    fn project_of(&mut self, stem: &str) -> (EntityId, String) {
        if let Some(id) = self.projects.get(stem) {
            return (*id, stem.to_string());
        }
        // 目录里出现了未登记的项目：补一个最小实体，不丢数据。
        let id = Id128::derive("project", &[stem]);
        let mut f = BTreeMap::new();
        f.insert("name".into(), Value::text(stem));
        f.insert("legacy_key".into(), Value::text(stem));
        self.add(EntityKind::Project, id, f);
        self.projects.insert(stem.to_string(), id);
        self.counts.projects += 1;
        self.problems
            .push(format!("记录目录中的项目未在 projects/ 登记：{stem}"));
        (id, stem.to_string())
    }

    // ---------- 项目 ----------

    fn scan_projects(&mut self) -> Result<(), String> {
        let dir = self.data.join("projects");
        if !dir.is_dir() {
            return Err(format!("缺少目录：{}", dir.display()));
        }
        for path in json_files(&dir)? {
            let stem = file_stem(&path)?;
            let Some(value) = self.read_json_soft(&path) else { continue };
            let name = non_empty(text(&value, "项目名称")).unwrap_or_else(|| stem.clone());
            let id = Id128::derive("project", &[&stem]);
            if self.projects.contains_key(&stem) {
                self.problems.push(format!("项目文件重复：{stem}"));
                continue;
            }

            let mut f = BTreeMap::new();
            f.insert("name".into(), Value::text(&name));
            f.insert("legacy_key".into(), Value::text(&stem));
            f.insert("tech_lead".into(), Value::text(text(&value, "技术负责人")));
            f.insert("maint_unit".into(), Value::text(text(&value, "维保单位")));
            f.insert("maint_people".into(), Value::text(text(&value, "维保人员")));
            let staff = string_array(&value, "人员库").join("、");
            f.insert("staff".into(), Value::text(staff));
            if let Some(ignored) = value.get("忽略楼栋") {
                f.insert("ignored_months".into(), Value::text(ignored.to_string()));
            }
            self.add(EntityKind::Project, id, f);
            self.projects.insert(stem.clone(), id);
            self.counts.projects += 1;

            for building in array(&value, "楼栋") {
                let bname = match building {
                    J::String(s) => s.clone(),
                    other => text(other, "名称"),
                };
                if bname.trim().is_empty() {
                    continue;
                }
                self.ensure_building(&stem, id, &bname);
                let mut names: Vec<String> = Vec::new();
                for system in array(building, "系统") {
                    let sname = match system {
                        J::String(s) => s.clone(),
                        other => text(other, "名称"),
                    };
                    let sname = sname.trim().to_string();
                    if !sname.is_empty() {
                        self.ensure_system(&sname);
                        if !names.contains(&sname) {
                            names.push(sname);
                        }
                    }
                }
                self.set_building_systems(&stem, &bname, &names);
            }
        }
        Ok(())
    }

    // ---------- 楼栋月记录 ----------

    fn scan_records(&mut self) -> Result<(), String> {
        let root = self.data.join("records");
        if !root.is_dir() {
            return Ok(());
        }
        for project_dir in dirs(&root)? {
            let stem = file_stem(&project_dir)?;
            let (project_id, project_key) = self.project_of(&stem);
            for month_path in json_files(&project_dir)? {
                let month = file_stem(&month_path)?;
                if !is_month(&month) {
                    self.problems.push(format!(
                        "非月份文件已跳过：{}",
                        rel(&self.data, &month_path)
                    ));
                    continue;
                }
                let Some(value) = self.read_json_soft(&month_path) else { continue };
                let Some(map) = value.as_object() else {
                    self.problems
                        .push(format!("月记录不是对象：{}", rel(&self.data, &month_path)));
                    continue;
                };
                for (building_name, record) in map {
                    let building_id = self.ensure_building(&project_key, project_id, building_name);
                    if !self.seen_inspections.insert((
                        project_key.clone(),
                        building_name.clone(),
                        month.clone(),
                    )) {
                        self.problems
                            .push(format!("月记录重复：{project_key}/{month}/{building_name}"));
                        continue;
                    }
                    let date = text(record, "日期");
                    let insp_id =
                        Id128::derive("inspection", &[&project_key, building_name, &month]);
                    let mut f = BTreeMap::new();
                    f.insert("project_id".into(), Value::text(project_id.to_hex()));
                    f.insert("building_id".into(), Value::text(building_id.to_hex()));
                    f.insert("month".into(), Value::text(&month));
                    f.insert("date".into(), Value::text(&date));
                    f.insert("handling".into(), Value::text(text(record, "处理情况")));
                    f.insert(
                        "extra_dates".into(),
                        Value::text(string_array(record, "补测日期").join("、")),
                    );
                    self.add(EntityKind::Inspection, insp_id, f);
                    self.counts.inspections += 1;

                    for system in array(record, "系统") {
                        let sname = text(system, "名称");
                        if sname.trim().is_empty() {
                            continue;
                        }
                        let system_id = self.ensure_system(&sname);
                        let is_id = Id128::derive(
                            "inspection_system",
                            &[&project_key, building_name, &month, &sname],
                        );
                        let mut sf = BTreeMap::new();
                        sf.insert("inspection_id".into(), Value::text(insp_id.to_hex()));
                        sf.insert("system_id".into(), Value::text(system_id.to_hex()));
                        sf.insert("system_name".into(), Value::text(&sname));
                        sf.insert("status".into(), Value::text(text(system, "状态")));
                        self.add(EntityKind::InspectionSystem, is_id, sf);
                        self.counts.inspection_systems += 1;

                        for (index, anomaly) in array(system, "异常").iter().enumerate() {
                            let legacy_id = text(anomaly, "id");
                            let desc = text(anomaly, "描述");
                            let local_key = if legacy_id.is_empty() {
                                format!("{building_name}|{sname}|#{index}")
                            } else {
                                legacy_id.clone()
                            };
                            let finding_id = Id128::derive(
                                "finding",
                                &[&project_key, building_name, &month, &sname, &local_key],
                            );
                            let mut an = BTreeMap::new();
                            an.insert("inspection_system_id".into(), Value::text(is_id.to_hex()));
                            an.insert("project_id".into(), Value::text(project_id.to_hex()));
                            an.insert("building_id".into(), Value::text(building_id.to_hex()));
                            an.insert("month".into(), Value::text(&month));
                            an.insert("system_name".into(), Value::text(&sname));
                            an.insert("sort".into(), Value::Int(index as i64));
                            for extra in ["类型", "楼层", "位置"] {
                                let v = text(anomaly, extra);
                                if !v.is_empty() {
                                    an.insert(format!("legacy_{extra}"), Value::text(v));
                                }
                            }
                            // 旧版把一条源描述里的多个问题拆成多行台账（来源 ID 依次为 X、X#2…）：
                            // 新库里按同样规则拆成多条隐患，旧台账的人工字段才能逐行对上。
                            let parts = if desc.trim().is_empty() {
                                vec![String::new()]
                            } else {
                                split_source_issue(&desc)
                            };
                            for (part_index, part) in parts.iter().enumerate() {
                                // 没有旧来源 ID 时必须以含记录下标的局部键派生拆分段身份；
                                // 否则同一系统下多条无 ID 记录的 `#2` 会相撞成同一个实体。
                                let part_base = if legacy_id.is_empty() {
                                    local_key.as_str()
                                } else {
                                    legacy_id.as_str()
                                };
                                let part_legacy_id = split_source_key(part_base, part_index);
                                let entity_id = if part_index == 0 {
                                    finding_id
                                } else {
                                    Id128::derive(
                                        "finding",
                                        &[&project_key, building_name, &month, &sname, &part_legacy_id],
                                    )
                                };
                                let mut fields = an.clone();
                                fields.insert("desc".into(), Value::text(part));
                                if part_index > 0 {
                                    fields.insert(
                                        "sort".into(),
                                        Value::Int((index * 10 + part_index) as i64),
                                    );
                                }
                                self.add(EntityKind::Finding, entity_id, fields);
                                self.counts.findings += 1;
                                if part.trim().is_empty() {
                                    continue;
                                }
                                let source = LedgerSource::fire(
                                    &project_key,
                                    building_name,
                                    &month,
                                    &sname,
                                    &entity_id.to_hex(),
                                    part,
                                    &date,
                                );
                                if !legacy_id.is_empty() {
                                    let map_key = LegacySourceKey::fire(
                                        &project_key,
                                        &part_legacy_id,
                                        &month,
                                        building_name,
                                        &sname,
                                    );
                                    self.register_legacy_source(map_key, &source.source_key);
                                }
                                self.source_desc
                                    .insert(source.source_key.clone(), part.clone());
                                self.sources.push(source);
                            }
                        }
                    }

                    for photo in string_array(record, "照片") {
                        self.check_photo(&project_key, &month, building_name, &photo)?;
                    }
                }
            }
        }
        Ok(())
    }

    // ---------- 承租单位 ----------

    fn scan_tenants(&mut self) -> Result<(), String> {
        let base_dir = self.data.join("tenant_base");
        if base_dir.is_dir() {
            for path in json_files(&base_dir)? {
                let stem = file_stem(&path)?;
                let (project_id, project_key) = self.project_of(&stem);
                let Some(value) = self.read_json_soft(&path) else { continue };
                for tenant in string_array(&value, "承租单位") {
                    self.ensure_tenant(&project_key, project_id, &tenant);
                }
            }
        }

        let root = self.data.join("tenant_records");
        if !root.is_dir() {
            return Ok(());
        }
        for project_dir in dirs(&root)? {
            let stem = file_stem(&project_dir)?;
            let (project_id, project_key) = self.project_of(&stem);
            for month_path in json_files(&project_dir)? {
                let month = file_stem(&month_path)?;
                if !is_month(&month) {
                    self.problems.push(format!(
                        "承租记录目录中非月份文件已跳过：{}",
                        rel(&self.data, &month_path)
                    ));
                    continue;
                }
                let Some(value) = self.read_json_soft(&month_path) else { continue };
                let Some(map) = value.as_object() else {
                    self.problems.push(format!(
                        "承租月记录不是对象：{}",
                        rel(&self.data, &month_path)
                    ));
                    continue;
                };
                for (tenant_name, record) in map {
                    let tenant_id = self.ensure_tenant(&project_key, project_id, tenant_name);
                    if !self.seen_visits.insert((
                        project_key.clone(),
                        tenant_name.clone(),
                        month.clone(),
                    )) {
                        self.problems.push(format!(
                            "承租月记录重复：{project_key}/{month}/{tenant_name}"
                        ));
                        continue;
                    }
                    let visit_id =
                        Id128::derive("tenant_visit", &[&project_key, tenant_name, &month]);
                    let mut f = BTreeMap::new();
                    f.insert("tenant_id".into(), Value::text(tenant_id.to_hex()));
                    f.insert("project_id".into(), Value::text(project_id.to_hex()));
                    f.insert("month".into(), Value::text(&month));
                    f.insert("date".into(), Value::text(text(record, "日期")));
                    f.insert("status".into(), Value::text(text(record, "状态")));
                    f.insert("advice".into(), Value::text(text(record, "整改建议")));
                    f.insert(
                        "advice_src".into(),
                        Value::text(text(record, "整改建议来源")),
                    );
                    f.insert(
                        "photos".into(),
                        Value::text(string_array(record, "照片").join("\n")),
                    );
                    self.add(EntityKind::TenantVisit, visit_id, f);
                    self.counts.visits += 1;

                    let issues = string_array(record, "问题项");
                    let ids = string_array(record, "问题项ID");
                    let date = text(record, "日期");
                    for (index, desc) in issues.iter().enumerate() {
                        if desc.trim().is_empty() {
                            continue;
                        }
                        let legacy_id = ids.get(index).cloned().unwrap_or_default();
                        let local_key = if legacy_id.is_empty() {
                            format!("{tenant_name}#{index}")
                        } else {
                            legacy_id.clone()
                        };
                        let issue_id = Id128::derive(
                            "tenant_issue",
                            &[&project_key, tenant_name, &month, &local_key],
                        );
                        let mut issue = BTreeMap::new();
                        issue.insert("visit_id".into(), Value::text(visit_id.to_hex()));
                        issue.insert("legacy_id".into(), Value::text(&legacy_id));
                        issue.insert("sort".into(), Value::Int(index as i64));
                        // 与楼栋实测一致：旧台账可把一条问题拆成 X、X#2… 多行。
                        let parts = split_source_issue(desc);
                        for (part_index, part) in parts.iter().enumerate() {
                            let part_base = if legacy_id.is_empty() {
                                local_key.as_str()
                            } else {
                                legacy_id.as_str()
                            };
                            let part_legacy_id = split_source_key(part_base, part_index);
                            let entity_id = if part_index == 0 {
                                issue_id
                            } else {
                                Id128::derive(
                                    "tenant_issue",
                                    &[&project_key, tenant_name, &month, &part_legacy_id],
                                )
                            };
                            let mut fields = issue.clone();
                            fields.insert("desc".into(), Value::text(part));
                            if part_index > 0 {
                                fields.insert(
                                    "sort".into(),
                                    Value::Int((index * 10 + part_index) as i64),
                                );
                            }
                            self.add(EntityKind::TenantIssue, entity_id, fields);
                            self.counts.issues += 1;
                            let source = LedgerSource::tenant(
                                &project_key,
                                tenant_name,
                                &month,
                                &entity_id.to_hex(),
                                part,
                                &date,
                            );
                            if !legacy_id.is_empty() {
                                let map_key = LegacySourceKey::tenant(
                                    &project_key,
                                    &part_legacy_id,
                                    &month,
                                    tenant_name,
                                );
                                self.register_legacy_source(map_key, &source.source_key);
                            }
                            self.source_desc
                                .insert(source.source_key.clone(), part.clone());
                            self.sources.push(source);
                        }
                    }

                    for photo in string_array(record, "照片") {
                        self.check_photo(&project_key, &month, tenant_name, &photo)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn register_legacy_source(&mut self, key: LegacySourceKey, source_key: &str) {
        if self.legacy_sources.contains_key(&key) {
            if *self.legacy_sources.get(&key).unwrap() != source_key {
                self.ambiguous_sources.insert(key.clone());
                self.problems.push(format!(
                    "旧来源组合键重复：{}（新实体各有身份，旧台账引用改为隔离待确认）",
                    key.label()
                ));
            }
            return;
        }
        self.legacy_sources.insert(key, source_key.to_string());
    }

    fn check_photo(
        &mut self,
        project: &str,
        month: &str,
        owner: &str,
        name: &str,
    ) -> Result<(), String> {
        if name.trim().is_empty() {
            return Ok(());
        }
        let candidates = [
            self.data
                .join("photos")
                .join(safe(project))
                .join(safe(month))
                .join(safe(owner))
                .join(name),
            self.data
                .join("tenant_photos")
                .join(safe(project))
                .join(safe(month))
                .join(safe(owner))
                .join(name),
        ];
        if candidates.iter().any(|p| p.is_file()) {
            Ok(())
        } else {
            self.counts.missing_photo_refs += 1;
            self.problems
                .push(format!("引用照片不存在：{project}/{month}/{owner}/{name}"));
            Ok(())
        }
    }

    // ---------- 台账 ----------

    fn scan_ledger(&mut self) -> Result<(), String> {
        let dir = self.data.join("ledger");
        if !dir.is_dir() {
            return Ok(());
        }
        for path in json_files(&dir)? {
            let stem = file_stem(&path)?;
            let (project_id, project_key) = self.project_of(&stem);
            let Some(value) = self.read_json_soft(&path) else { continue };
            for row in array(&value, "记录") {
                self.counts.ledger_rows += 1;
                let source_id = text(row, "来源ID");
                let remark = text(row, "备注");
                let repairer = text(row, "维修人员");
                let close_date = text(row, "销号日期");

                if !source_id.is_empty() {
                    let Some(map_key) = ledger_source_key(&project_key, row, &source_id) else {
                        self.counts.ledger_unmatched += 1;
                        self.counts.ledger_quarantined += 1;
                        self.quarantine.push(Quarantine {
                            kind: "unmatched_source",
                            reason: format!(
                                "台账缺少月份或楼宇信息，无法按组合身份匹配：{source_id}"
                            ),
                            project: project_key.clone(),
                            row: row.clone(),
                        });
                        self.problems.push(format!(
                            "台账来源缺少月份/楼宇信息：{project_key}/{source_id}（原行已隔离保留，不自动合并）"
                        ));
                        continue;
                    };
                    if self.ambiguous_sources.contains(&map_key) {
                        self.counts.ledger_quarantined += 1;
                        self.quarantine.push(Quarantine {
                            kind: "ambiguous_source",
                            reason: format!(
                                "旧来源组合身份有歧义，无法确定归属：{}",
                                map_key.label()
                            ),
                            project: project_key.clone(),
                            row: row.clone(),
                        });
                        continue;
                    }
                    if let Some(key) = self.legacy_sources.get(&map_key).cloned() {
                        if let Some(src_desc) = self.source_desc.get(&key).cloned() {
                            let ledger_desc = text(row, "问题描述");
                            if !ledger_desc.is_empty()
                                && !src_desc.is_empty()
                                && ledger_desc != src_desc
                            {
                                self.counts.ledger_quarantined += 1;
                                self.quarantine.push(Quarantine {
                                    kind: "desc_mismatch",
                                    reason: format!(
                                        "台账描述与源记录不一致，已保留源记录并隔离原行：{source_id}"
                                    ),
                                    project: project_key.clone(),
                                    row: row.clone(),
                                });
                                // 描述对不上：整行隔离保留，人工字段（备注/维修人员/销号日期）
                                // 也不能写进已匹配的源记录，否则会把别的问题的处置信息串过去。
                                continue;
                            }
                        }
                        self.counts.ledger_matched += 1;
                        let entry = self.overrides.entry(key.clone()).or_default();
                        // 同一来源出现多条台账行且人工字段互相矛盾时记入 problems：
                        // 原来「后者覆盖前者」是静默的，用户不知道哪条被丢弃。
                        for (field, incoming) in [
                            ("备注", &remark),
                            ("维修人员", &repairer),
                            ("销号日期", &close_date),
                        ] {
                            if incoming.is_empty() {
                                continue;
                            }
                            let existing = match field {
                                "备注" => &entry.remark,
                                "维修人员" => &entry.repairer,
                                _ => &entry.close_date,
                            };
                            if !existing.is_empty() && existing != incoming {
                                self.problems.push(format!(
                                    "同一来源的多条台账行「{field}」冲突（保留后一条）：{project_key}/{source_id}：{existing} / {incoming}"
                                ));
                            }
                        }
                        if !remark.is_empty() {
                            entry.remark = remark;
                        }
                        if !repairer.is_empty() {
                            entry.repairer = repairer;
                        }
                        if !close_date.is_empty() {
                            entry.close_date = close_date;
                        }
                        if row
                            .get("源已删除")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false)
                        {
                            self.deleted_sources.insert(key);
                        }
                        continue;
                    }
                    self.counts.ledger_unmatched += 1;
                    self.counts.ledger_quarantined += 1;
                    let label = map_key.label();
                    self.quarantine.push(Quarantine {
                        kind: "unmatched_source",
                        reason: format!("台账来源无法匹配：{source_id}（{label}）"),
                        project: project_key.clone(),
                        row: row.clone(),
                    });
                    self.problems.push(format!(
                        "台账来源无法匹配：{project_key}/{source_id}（{label}，原行已隔离保留，不自动合并）"
                    ));
                    continue;
                }

                // 无来源：手工/Excel 行，本身是事实。
                self.counts.ledger_manual += 1;
                let legacy_id = text(row, "id");
                let manual_key = if legacy_id.is_empty() {
                    format!(
                        "{project_key}|{}|{}|{}",
                        text(row, "楼宇名称"),
                        text(row, "发现日期"),
                        text(row, "问题描述")
                    )
                } else {
                    legacy_id
                };
                let manual_id = Id128::derive("ledger_manual", &[&project_key, &manual_key]);
                let mut f = BTreeMap::new();
                f.insert("project_id".into(), Value::text(project_id.to_hex()));
                f.insert("building".into(), Value::text(text(row, "楼宇名称")));
                f.insert("month".into(), Value::text(text(row, "来源月份")));
                f.insert("system".into(), Value::text(text(row, "来源系统")));
                f.insert("desc".into(), Value::text(text(row, "问题描述")));
                f.insert("found_date".into(), Value::text(text(row, "发现日期")));
                self.add(EntityKind::LedgerManual, manual_id, f);
                let source = LedgerSource::manual(
                    &project_key,
                    text(row, "楼宇名称"),
                    text(row, "来源月份"),
                    text(row, "来源系统"),
                    &manual_id.to_hex(),
                    text(row, "问题描述"),
                    text(row, "发现日期"),
                );
                if !remark.is_empty() || !repairer.is_empty() || !close_date.is_empty() {
                    // 与有来源 ID 分支一致：同一手工身份多条行的人工字段冲突要记入
                    // problems，不能像以前那样 insert 静默覆盖、让用户不知道哪条被丢。
                    let entry = self.overrides.entry(source.source_key.clone()).or_default();
                    for (field, incoming) in [
                        ("备注", &remark),
                        ("维修人员", &repairer),
                        ("销号日期", &close_date),
                    ] {
                        if incoming.is_empty() { continue; }
                        let existing = match field {
                            "备注" => &entry.remark,
                            "维修人员" => &entry.repairer,
                            _ => &entry.close_date,
                        };
                        if !existing.is_empty() && existing != incoming {
                            self.problems.push(format!(
                                "同一手工台账的多条行「{field}」冲突（保留后一条）：{project_key}/{manual_key}：{existing} / {incoming}"
                            ));
                        }
                    }
                    if !remark.is_empty() { entry.remark = remark; }
                    if !repairer.is_empty() { entry.repairer = repairer; }
                    if !close_date.is_empty() { entry.close_date = close_date; }
                }
                self.manual.push(source);
            }
        }
        Ok(())
    }

    // ---------- 词库 ----------

    fn scan_libraries(&mut self) -> Result<(), String> {
        // 高频隐患短语库：[[短语, 整改建议], ...]
        let lib_path = self.data.join("tenant_problem_library.json");
        let mut items: Vec<(String, String)> = Vec::new();
        if lib_path.is_file() {
            match read_json(&lib_path) {
                Ok(J::Array(rows)) => {
                    for row in rows {
                        let (phrase, advice) = match &row {
                            J::Array(pair) => (
                                pair.first()
                                    .map(|v| v.as_str().unwrap_or("").to_string())
                                    .unwrap_or_default(),
                                pair.get(1)
                                    .map(|v| v.as_str().unwrap_or("").to_string())
                                    .unwrap_or_default(),
                            ),
                            J::Object(obj) => (
                                obj.get("短语").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                                obj.get("建议").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                            ),
                            _ => (String::new(), String::new()),
                        };
                        let phrase = phrase.trim().to_string();
                        let advice = advice.trim().to_string();
                        if phrase.is_empty() || advice.is_empty() {
                            continue;
                        }
                        if items.iter().any(|(p, _)| p == &phrase) {
                            continue;
                        }
                        items.push((phrase, advice));
                    }
                }
                Ok(_) => self.problems.push("tenant_problem_library.json 格式不是数组".to_string()),
                Err(e) => { self.corrupt_files.push("tenant_problem_library.json".into()); self.problems.push(format!("读取词库失败：{e}")); },
            }
        }
        // 承租单位基础里的「检查问题项」：只有短语、没有建议，补充进词库（不覆盖已有建议）。
        if let Ok(paths) = json_files(&self.data.join("tenant_base")) {
            for path in paths {
                match read_json(&path) {
                    Ok(value) => {
                        for phrase in string_array(&value, "检查问题项") {
                            let phrase = phrase.trim().to_string();
                            if phrase.is_empty() || items.iter().any(|(p, _)| p == &phrase) {
                                continue;
                            }
                            items.push((phrase, String::new()));
                        }
                    }
                    Err(e) => {
                        self.corrupt_files.push(rel(&self.data, &path));
                        self.problems.push(format!("文件无法解析，已跳过：{e}"));
                    }
                }
            }
        }
        self.problem_library = items;

        // 备注常用语库：["已修复", ...]
        let note_path = self.data.join("note_library.json");
        if note_path.is_file() {
            match read_json(&note_path) {
                Ok(J::Array(rows)) => {
                    for row in rows {
                        if let Some(text) = row.as_str() {
                            let text = text.trim().to_string();
                            if !text.is_empty() && !self.note_library.contains(&text) {
                                self.note_library.push(text);
                            }
                        }
                    }
                }
                Ok(_) => self.problems.push("note_library.json 格式不是数组".to_string()),
                Err(e) => { self.corrupt_files.push("note_library.json".into()); self.problems.push(format!("读取备注库失败：{e}")); },
            }
        }
        Ok(())
    }

    // ---------- 照片 ----------

    fn scan_photos(&mut self) -> Result<(), String> {
        for (root, owner_type) in [("photos", "building"), ("tenant_photos", "tenant")] {
            let base = self.data.join(root);
            if !base.is_dir() {
                continue;
            }
            let mut files = Vec::new();
            walk_files(&base, &mut files)?;
            files.sort();
            for path in files {
                if !is_image(&path) {
                    self.problems.push(format!(
                        "照片目录中的非图片文件已跳过：{}",
                        rel(&self.data, &path)
                    ));
                    continue;
                }
                let Ok(meta) = fs::metadata(&path) else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                let (sha, bytes) = sha256_file(&path)?;
                let rel_path = rel(&self.data, &path);
                let parts: Vec<&str> = rel_path.split('/').collect();
                let (project, month, owner) = match (root, parts.as_slice()) {
                    (_, [_, project, month, owner, ..]) => (
                        (*project).to_string(),
                        (*month).to_string(),
                        (*owner).to_string(),
                    ),
                    _ => (String::new(), String::new(), String::new()),
                };
                self.photos.push(PhotoFile {
                    rel: rel_path,
                    owner_type,
                    project,
                    month,
                    owner,
                    sha256: hex(&sha),
                    bytes,
                });
                self.counts.photos += 1;
                self.counts.photo_bytes += bytes;
            }
        }

        let mut by_hash: BTreeMap<&str, (usize, u64)> = BTreeMap::new();
        for p in &self.photos {
            let slot = by_hash.entry(p.sha256.as_str()).or_insert((0, p.bytes));
            slot.0 += 1;
        }
        self.counts.photo_unique = by_hash.len();
        self.counts.photo_duplicate_bytes = by_hash
            .values()
            .map(|(n, bytes)| bytes.saturating_mul((*n as u64).saturating_sub(1)))
            .sum();
        Ok(())
    }
}

// ---------- 通用工具 ----------

/// 从旧台账行还原来源组合身份：优先显式字段，再用「来源记录」和「来源键」补齐。
fn ledger_source_key(project: &str, row: &J, source_id: &str) -> Option<LegacySourceKey> {
    let source_label = text(row, "来源");
    let kind = match source_label.as_str() {
        "承租单位" => "tenant",
        "楼栋实测" => "fire",
        _ => {
            if source_id.starts_with("an_tenant_") {
                "tenant"
            } else {
                "fire"
            }
        }
    };
    let mut month = text(row, "来源月份");
    let mut owner = text(row, "楼宇名称");
    let mut system = if kind == "fire" {
        text(row, "来源系统")
    } else {
        String::new()
    };
    if let Some(record) = row.get("来源记录") {
        if month.is_empty() {
            month = text(record, "月份");
        }
        if owner.is_empty() {
            let building = text(record, "楼栋");
            owner = if building.is_empty() {
                text(record, "承租单位")
            } else {
                building
            };
        }
        if kind == "fire" && system.is_empty() {
            system = text(record, "系统");
        }
    }
    if let Some(legacy_key) = row.get("来源键").and_then(|v| v.as_str()) {
        let parts: Vec<&str> = legacy_key.splitn(5, '|').collect();
        if parts.len() == 5 && parts[4] == source_id && parts[0] == kind {
            if month.is_empty() {
                month = parts[2].to_string();
            }
            if owner.is_empty() {
                owner = parts[1].to_string();
            }
            if kind == "fire" && system.is_empty() && parts[3] != "未命名" {
                system = parts[3].to_string();
            }
        }
    }
    if month.is_empty() || owner.is_empty() || (kind == "fire" && system.is_empty()) {
        return None;
    }
    Some(match kind {
        "tenant" => LegacySourceKey::tenant(project, source_id, &month, &owner),
        _ => LegacySourceKey::fire(project, source_id, &month, &owner, &system),
    })
}

pub fn json_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    let entries = fs::read_dir(dir).map_err(|e| format!("读取目录失败 {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("json") {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

pub fn dirs(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    let entries = fs::read_dir(dir).map_err(|e| format!("读取目录失败 {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if path.is_dir() {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("读取目录失败 {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            walk_files(&path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

pub fn read_json(path: &Path) -> Result<J, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("读取失败 {}: {e}", path.display()))?;
    // 旧数据里有的 JSON 带 UTF-8 BOM，serde_json 不认 BOM 会整份文件解析失败。
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str(text).map_err(|e| format!("解析失败 {}: {e}", path.display()))
}

impl Importer {
    /// 读一个「可以跳过」的 JSON：解析失败时记入 problems 并返回 None，由调用方跳过该文件，
    /// 不再让一个坏文件把整次导入中止。
    fn read_json_soft(&mut self, path: &Path) -> Option<J> {
        AUDIT.with(|slot| slot.borrow_mut().file = rel(&self.data, path));
        match read_json(path) {
            Ok(value) => Some(value),
            Err(e) => {
                self.corrupt_files.push(rel(&self.data, path));
                self.problems.push(format!("文件无法解析，已跳过：{e}"));
                None
            }
        }
    }
}

fn file_stem(path: &Path) -> Result<String, String> {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("文件名不可用：{}", path.display()))
}

pub fn text(value: &J, key: &str) -> String {
    match value.get(key) {
        Some(v) if v.is_string() => v.as_str().unwrap().trim().to_string(),
        Some(J::Null) | None => String::new(),
        Some(v) => {
            let file = AUDIT.with(|slot| slot.borrow().file.clone());
            audit_type(&file, key, "字符串", json_kind(v));
            String::new()
        }
    }
}

pub fn array<'a>(value: &'a J, key: &str) -> &'a [J] {
    value
        .get(key)
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[])
}

pub fn string_array(value: &J, key: &str) -> Vec<String> {
    let file = AUDIT.with(|slot| slot.borrow().file.clone());
    // 字段存在但不是数组：记入 problems（数组里的非字符串元素也一并记）。
    match value.get(key) {
        Some(v) if v.is_array() => {
            for item in v.as_array().unwrap() {
                if !item.is_string() {
                    audit_type(&file, key, "字符串数组的元素", json_kind(item));
                }
            }
        }
        Some(J::Null) | None => {}
        Some(v) => audit_type(&file, key, "字符串数组", json_kind(v)),
    }
    array(value, key)
        .iter()
        .filter_map(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// 把内部值转成 JSON，用于隔离区原样保留重复实体行。
fn value_to_json(value: &Value) -> J {
    match value {
        Value::Null => J::Null,
        Value::Bool(b) => J::Bool(*b),
        Value::Int(i) => J::Number((*i).into()),
        Value::Text(s) => J::String(s.clone()),
    }
}

fn non_empty(value: String) -> Option<String> {
    if value.trim().is_empty() {
        None
    } else {
        Some(value)
    }
}

fn is_month(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() == 7
        && bytes[4] == b'-'
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[5..].iter().all(u8::is_ascii_digit)
}

fn is_image(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("jpg" | "jpeg" | "png" | "bmp")
    )
}

pub fn rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"))
}

fn safe(name: &str) -> String {
    // 旧程序用 safe() 生成的目录名：非法字符换成下划线，去掉收尾点和空格。
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (ch as u32) < 32 {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let out = out.trim_end_matches(['.', ' ']).to_string();
    if out.is_empty() {
        "未命名".to_string()
    } else {
        out
    }
}

fn sha256_file(path: &Path) -> Result<([u8; 32], u64), String> {
    use std::io::Read;
    let mut file = fs::File::open(path).map_err(|e| format!("打开失败 {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut total = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("读取失败 {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    Ok((out, total))
}

pub fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp_data(tag: &str) -> PathBuf {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!(
                "import-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    fn write_json(path: &Path, value: &J) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, value.to_string()).unwrap();
    }

    fn base_data(tag: &str, ledger_rows: Vec<J>) -> PathBuf {
        let data = temp_data(tag);
        write_json(
            &data.join("projects").join("测试项目.json"),
            &json!({
                "项目名称": "测试项目",
                "人员库": [],
                "楼栋": [
                    {"名称": "1号楼", "系统": [{"名称": "消火栓系统"}]},
                    {"名称": "2号楼", "系统": [{"名称": "消火栓系统"}]}
                ]
            }),
        );
        write_json(
            &data.join("tenant_base").join("测试项目.json"),
            &json!({"承租单位": ["超市A", "超市B"], "检查问题项": []}),
        );
        write_json(
            &data.join("records").join("测试项目").join("2026-10.json"),
            &json!({
                "1号楼": {
                    "日期": "2026-10-10",
                    "处理情况": "",
                    "系统": [{
                        "名称": "消火栓系统",
                        "状态": "异常",
                        "异常": [{"id": "an_fire_same", "描述": "压力不足"}]
                    }]
                },
                "2号楼": {
                    "日期": "2026-10-10",
                    "处理情况": "",
                    "系统": [{
                        "名称": "消火栓系统",
                        "状态": "异常",
                        "异常": [{"id": "an_fire_same", "描述": "压力不足"}]
                    }]
                }
            }),
        );
        write_json(
            &data.join("tenant_records").join("测试项目").join("2026-10.json"),
            &json!({
                "超市A": {
                    "日期": "2026-10-11",
                    "状态": "异常",
                    "整改建议": "",
                    "问题项": ["灭火器过期或压力不足"],
                    "问题项ID": ["an_tenant_same"]
                },
                "超市B": {
                    "日期": "2026-10-11",
                    "状态": "异常",
                    "整改建议": "",
                    "问题项": ["灭火器过期或压力不足"],
                    "问题项ID": ["an_tenant_same"]
                }
            }),
        );
        write_json(
            &data.join("ledger").join("测试项目.json"),
            &json!({"记录": ledger_rows}),
        );
        data
    }

    fn ledger_row(kind: &str, source_id: &str, owner: &str, remark: &str) -> J {
        let (system, desc) = if kind == "楼栋实测" {
            ("消火栓系统", "压力不足")
        } else {
            ("", "灭火器过期或压力不足")
        };
        json!({
            "来源": kind,
            "来源ID": source_id,
            "楼宇名称": owner,
            "来源月份": "2026-10",
            "来源系统": system,
            "问题描述": desc,
            "备注": remark,
            "维修人员": "",
            "销号日期": ""
        })
    }

    #[test]
    fn ledger_source_matching_uses_composite_identity() {
        let data = base_data(
            "composite",
            vec![
                ledger_row("楼栋实测", "an_fire_same", "1号楼", "一号楼已修"),
                ledger_row("楼栋实测", "an_fire_same", "2号楼", "二号楼已修"),
                ledger_row("承租单位", "an_tenant_same", "超市A", "甲店已换"),
                ledger_row("承租单位", "an_tenant_same", "超市B", "乙店已换"),
            ],
        );
        let mut imp = Importer::new(data);
        imp.scan().unwrap();
        assert_eq!(imp.counts.ledger_rows, 4);
        assert_eq!(imp.counts.ledger_matched, 4, "组合键必须让 4 行都能各自匹配");
        assert_eq!(imp.counts.ledger_unmatched, 0);
        assert!(
            imp.quarantine.is_empty(),
            "不应把跨楼栋/跨单位的正常撞车来源 ID 当作歧义隔离"
        );
        assert_eq!(imp.sources.len(), 4);

        for source in &imp.sources {
            let expected = match (source.kind.tag(), source.building.as_str()) {
                ("fire", "1号楼") => "一号楼已修",
                ("fire", "2号楼") => "二号楼已修",
                ("tenant", "超市A") => "甲店已换",
                ("tenant", "超市B") => "乙店已换",
                other => panic!("意外来源：{other:?}"),
            };
            let override_row = imp
                .overrides
                .get(&source.source_key)
                .unwrap_or_else(|| panic!("来源 {} 应匹配到自己的覆盖行", source.source_key));
            assert_eq!(override_row.remark, expected);
        }
        assert!(imp
            .problems
            .iter()
            .all(|p| !p.contains("旧来源 ID 重复") && !p.contains("旧来源组合键重复")));
    }

    #[test]
    fn ledger_source_matching_quarantines_real_ambiguity_and_missing_identity() {
        let data = temp_data("ambiguous");
        write_json(
            &data.join("projects").join("测试项目.json"),
            &json!({
                "项目名称": "测试项目",
                "人员库": [],
                "楼栋": [{"名称": "1号楼", "系统": [{"名称": "消火栓系统"}]}]
            }),
        );
        write_json(
            &data.join("records").join("测试项目").join("2026-10.json"),
            &json!({
                "1号楼": {
                    "日期": "2026-10-10",
                    "处理情况": "",
                    "系统": [{
                        "名称": "消火栓系统",
                        "状态": "异常",
                        "异常": [
                            {"id": "an_fire_dup", "描述": "压力不足"},
                            {"id": "an_fire_dup", "描述": "压力不足"}
                        ]
                    }]
                }
            }),
        );
        let mut missing_identity = ledger_row("楼栋实测", "an_fire_dup", "1号楼", "缺月");
        missing_identity.as_object_mut().unwrap().remove("来源月份");
        write_json(
            &data.join("ledger").join("测试项目.json"),
            &json!({
                "记录": [
                    ledger_row("楼栋实测", "an_fire_dup", "1号楼", "重复组合"),
                    missing_identity
                ]
            }),
        );
        let mut imp = Importer::new(data);
        let key = LegacySourceKey::fire("测试项目", "an_fire_dup", "2026-10", "1号楼", "消火栓系统");
        imp.register_legacy_source(key.clone(), "manual:first");
        imp.register_legacy_source(key, "manual:second");
        imp.scan().unwrap();
        assert_eq!(imp.counts.ledger_rows, 2);
        assert_eq!(imp.counts.ledger_matched, 0);
        assert_eq!(imp.counts.ledger_unmatched, 1);
        // 两条同 id 的异常：第二条作为重复实体被隔离（不再产出两行同 ID 的实体）。
        assert_eq!(imp.quarantine.len(), 3);
        assert!(imp.quarantine.iter().any(|q| q.kind == "ambiguous_source"));
        assert!(imp
            .quarantine
            .iter()
            .any(|q| q.kind == "unmatched_source" && q.reason.contains("缺少月份或楼宇")));
        assert!(imp.quarantine.iter().any(|q| q.kind == "duplicate_entity"));
        assert!(imp.problems.iter().any(|p| p.contains("重复的实体身份")));
        assert!(imp
            .problems
            .iter()
            .any(|p| p.contains("旧来源组合键重复")));
    }

    #[test]
    fn desc_mismatch_is_quarantined_without_touching_matched_source() {
        let mut row = ledger_row("楼栋实测", "an_fire_same", "1号楼", "人工备注");
        row["问题描述"] = json!("与源记录不同的描述");
        row["维修人员"] = json!("张三");
        row["销号日期"] = json!("2026-10-20");
        let data = base_data("desc-mismatch", vec![row]);
        let mut imp = Importer::new(data);
        imp.scan().unwrap();
        assert_eq!(imp.counts.ledger_rows, 1);
        assert_eq!(imp.counts.ledger_matched, 0, "隔离行不应同时算作对上来源");
        assert_eq!(imp.counts.ledger_quarantined, 1);
        assert_eq!(imp.quarantine.len(), 1);
        assert_eq!(imp.quarantine[0].kind, "desc_mismatch");
        assert!(imp.overrides.is_empty(), "描述对不上时人工字段不能写进已匹配来源");
    }

    #[test]
    fn split_parts_without_legacy_ids_do_not_collide() {
        let data = temp_data("split-no-id");
        write_json(
            &data.join("projects").join("测试项目.json"),
            &json!({
                "项目名称": "测试项目",
                "人员库": [],
                "楼栋": [{"名称": "1号楼", "系统": [{"名称": "消火栓系统"}]}]
            }),
        );
        write_json(
            &data.join("tenant_base").join("测试项目.json"),
            &json!({"承租单位": ["超市A"], "检查问题项": []}),
        );
        // 旧记录没有来源 ID：同一楼栋/系统下两条异常都含分号，会各拆出两段。
        write_json(
            &data.join("records").join("测试项目").join("2026-10.json"),
            &json!({
                "1号楼": {
                    "日期": "2026-10-10",
                    "处理情况": "",
                    "系统": [{
                        "名称": "消火栓系统",
                        "状态": "异常",
                        "异常": [
                            {"描述": "压力不足；阀门损坏"},
                            {"描述": "压力不足；阀门损坏"}
                        ]
                    }]
                }
            }),
        );
        // 承租侧同样没有「问题项ID」：两条相同问题各拆出两段。
        write_json(
            &data.join("tenant_records").join("测试项目").join("2026-10.json"),
            &json!({
                "超市A": {
                    "日期": "2026-10-11",
                    "状态": "异常",
                    "整改建议": "",
                    "问题项": ["灭火器过期；压力不足", "灭火器过期；压力不足"]
                }
            }),
        );
        let mut imp = Importer::new(data);
        imp.scan().unwrap();
        assert_eq!(imp.counts.findings, 4);
        assert_eq!(imp.counts.issues, 4);
        let finding_ids: std::collections::BTreeSet<String> = imp
            .entities
            .iter()
            .filter(|e| e.kind == EntityKind::Finding)
            .map(|e| e.id.to_hex())
            .collect();
        let issue_ids: std::collections::BTreeSet<String> = imp
            .entities
            .iter()
            .filter(|e| e.kind == EntityKind::TenantIssue)
            .map(|e| e.id.to_hex())
            .collect();
        assert_eq!(finding_ids.len(), 4, "无旧 ID 的异常拆分段实体 ID 不应相撞");
        assert_eq!(issue_ids.len(), 4, "无旧 ID 的问题拆分段实体 ID 不应相撞");
    }
}

#[cfg(test)]
mod extra_tests {
    use super::*;
    use serde_json::json;

    fn temp(tag: &str) -> PathBuf {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("import-extra-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    fn put(path: &Path, value: &J) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, value.to_string()).unwrap();
    }

    #[test]
    fn bom_json_is_read_and_bad_json_is_skipped_with_problem() {
        let d = temp("bom");
        put(&d.join("projects").join("A.json"), &json!({"项目名称": "A", "楼栋": []}));
        // 手工加 BOM。
        let p = d.join("projects").join("A.json");
        let s = fs::read_to_string(&p).unwrap();
        fs::write(&p, format!("\u{feff}{s}")).unwrap();
        let parsed = read_json(&p).unwrap();
        assert_eq!(parsed["项目名称"], "A");

        // 一个坏 JSON：不应中止整次导入，而是记入 problems。
        fs::write(d.join("projects").join("B.json"), b"{broken").unwrap();
        let mut imp = Importer::new(d);
        imp.scan().unwrap();
        assert!(imp
            .problems
            .iter()
            .any(|p| p.contains("B.json") && p.contains("无法解析")));
        assert_eq!(imp.counts.projects, 1, "A.json 仍要正常导入");
    }

    #[test]
    fn wrong_field_types_are_reported_with_file_and_field() {
        let d = temp("types");
        put(
            &d.join("projects").join("A.json"),
            &json!({"项目名称": 123, "人员库": "不是数组", "楼栋": []}),
        );
        let mut imp = Importer::new(d);
        imp.scan().unwrap();
        assert!(imp
            .problems
            .iter()
            .any(|p| p.contains("projects/A.json") && p.contains("项目名称") && p.contains("数字")));
        assert!(imp
            .problems
            .iter()
            .any(|p| p.contains("人员库") && p.contains("字符串")));
    }

    #[test]
    fn tenant_record_non_month_and_non_object_are_reported() {
        let d = temp("tenant-records");
        put(&d.join("projects").join("A.json"), &json!({"项目名称": "A", "楼栋": []}));
        put(
            &d.join("tenant_records").join("A").join("notes.json"),
            &json!({}),
        );
        put(&d.join("tenant_records").join("A").join("2026-10.json"), &json!([]));
        let mut imp = Importer::new(d);
        imp.scan().unwrap();
        assert!(imp.problems.iter().any(|p| p.contains("非月份文件")));
        assert!(imp.problems.iter().any(|p| p.contains("承租月记录不是对象")));
    }

    #[test]
    fn duplicate_manual_ids_are_deduplicated_and_reported() {
        let d = temp("dups");
        put(&d.join("projects").join("A.json"), &json!({"项目名称": "A", "楼栋": []}));
        let row = json!({"楼宇名称": "1号楼", "发现日期": "2026-10-01", "问题描述": "同一问题", "id": "same-id"});
        put(
            &d.join("ledger").join("A.json"),
            &json!({"记录": [row.clone(), row]}),
        );
        let mut imp = Importer::new(d);
        imp.scan().unwrap();
        assert_eq!(imp.counts.ledger_manual, 2);
        let manual_entities = imp
            .entities
            .iter()
            .filter(|e| e.kind == EntityKind::LedgerManual)
            .count();
        assert_eq!(manual_entities, 1, "重复 ID 的实体只写一条");
        assert!(imp.problems.iter().any(|p| p.contains("重复的实体身份")));
        assert!(imp.quarantine.iter().any(|q| q.kind == "duplicate_entity"));
    }

    #[test]
    fn conflicting_manual_fields_are_reported() {
        let d = temp("conflict");
        put(
            &d.join("projects").join("A.json"),
            &json!({"项目名称": "A", "楼栋": [{"名称": "1号楼", "系统": [{"名称": "消火栓系统"}]}]}),
        );
        // 先造一条真实异常，台账行才能匹配到来源。
        put(
            &d.join("records").join("A").join("2026-10.json"),
            &json!({"1号楼": {
                "日期": "2026-10-01", "处理情况": "",
                "系统": [{"名称": "消火栓系统", "状态": "异常", "异常": [{"id": "an_fire_x", "描述": "压力不足"}]}]
            }}),
        );
        let row1 = json!({"来源": "楼栋实测", "来源ID": "an_fire_x", "楼宇名称": "1号楼", "来源月份": "2026-10", "来源系统": "消火栓系统", "问题描述": "压力不足", "备注": "甲"});
        let row2 = json!({"来源": "楼栋实测", "来源ID": "an_fire_x", "楼宇名称": "1号楼", "来源月份": "2026-10", "来源系统": "消火栓系统", "问题描述": "压力不足", "备注": "乙"});
        put(
            &d.join("ledger").join("A.json"),
            &json!({"记录": [row1, row2]}),
        );
        let mut imp = Importer::new(d);
        imp.scan().unwrap();
        assert_eq!(imp.counts.ledger_matched, 2, "两条都应匹配到同一来源");
        assert!(imp
            .problems
            .iter()
            .any(|p| p.contains("备注") && p.contains("冲突")));
    }
}
