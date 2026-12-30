//! 读取 `itm-import` 产物，构建界面用的视图模型。
//!
//! 台账不是静态文件：它由楼栋实测的异常项与承租单位的问题项实时派生，
//! 人工只改「备注 / 整改人 / 销号日期」三个字段（存 SQLite，走签名 Op 同步）。
//! 数据量很小（文本 < 1 MB），启动时一次性载入；不引入缓存，不常驻大对象。

pub mod sort;

/// 界面无关的图片扩展名判断（与原生界面 gallery、报告嵌入、照片同步口径一致）。
pub mod gallery {
    pub fn is_supported_image_ext(ext: &str) -> bool {
        matches!(ext.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png" | "bmp")
    }
}

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

static ACTIVE_PROJECT: Mutex<Option<String>> = Mutex::new(None);

/// 当前选中的项目 key（legacy key）。None 表示第一个项目。
pub fn set_active_project(key: Option<String>) {
    if let Ok(mut slot) = ACTIVE_PROJECT.lock() {
        *slot = key;
    }
}

pub fn active_project() -> Option<String> {
    ACTIVE_PROJECT.lock().ok().and_then(|s| s.clone())
}

use itm_core::ids::Id128;
use itm_store::Store;
use itm_sync::identity::DeviceIdentity;
use serde_json::Value;

static DATA_REV: AtomicU64 = AtomicU64::new(1);

/// 数据版本号：任何加载或写入后递增，供界面判断行缓存是否失效。
pub fn bump_rev() {
    DATA_REV.fetch_add(1, Ordering::Relaxed);
}

pub fn rev() -> u64 {
    DATA_REV.load(Ordering::Relaxed)
}

/// 把日期/月份解析成可比较的数字元组，容忍 `2026-1-5` 这类未补零写法。
pub fn date_key(text: &str) -> (i32, i32, i32) {
    let mut parts = text
        .trim()
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty());
    let y = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let m = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let d = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    (y, m, d)
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub projects: usize,
    pub buildings: usize,
    pub inspections: usize,
    pub findings: usize,
    pub tenants: usize,
    pub ledger: usize,
    pub quarantine: usize,
    pub photos: usize,
    pub photo_bytes: u64,
}

/// 一条隐患明细。`id` 是实体身份（导入派生或本机新增）。
#[derive(Clone, Debug)]
pub struct FindingItem {
    pub id: String,
    pub system: String,
    pub desc: String,
    /// 旧数据里的「类型」字段（导入时存到 legacy_类型）；新数据为空。
    pub kind: String,
    /// 导入基线（true）还是本机新增（false）；决定删除时用覆盖还是普通墓碑。
    pub base: bool,
}

#[derive(Clone, Debug)]
pub struct SystemRow {
    pub name: String,
    pub findings: Vec<FindingItem>,
    /// 系统是否显示为「正常」。有异常项时恒为 false；没有异常项时看系统原始状态，
    /// 没有状态记录的旧/自定义巡检按无描述回退为 true。
    pub ok: bool,
}

#[derive(Clone, Debug)]
pub struct InspectionRow {
    pub id: String,
    pub custom: bool,
    pub building_id: String,
    pub building: String,
    pub project: String,
    pub project_key: String,
    pub month: String,
    pub date: String,
    pub extra_dates: Vec<String>,
    pub systems: Vec<SystemRow>,
    pub photos: usize,
    pub handling: String,
}

impl InspectionRow {
    pub fn finding_count(&self) -> usize {
        self.systems.iter().map(|s| s.findings.len()).sum()
    }
    pub fn abnormal_systems(&self) -> usize {
        self.systems.iter().filter(|s| !s.findings.is_empty()).count()
    }
}

#[derive(Clone, Debug)]
pub struct BuildingRow {
    pub id: String,
    pub name: String,
    pub project: String,
    pub systems: Vec<String>,
    pub findings: usize,
    pub photos: usize,
}

#[derive(Clone, Debug)]
pub struct IssueItem {
    pub id: String,
    pub desc: String,
    pub base: bool,
}

#[derive(Clone, Debug)]
pub struct TenantVisitRow {
    pub id: String,
    pub custom: bool,
    pub tenant_id: String,
    pub tenant: String,
    pub project: String,
    /// 项目稳定 key（与照片目录一致；项目改名后仍能对上）。
    pub project_key: String,
    pub month: String,
    pub date: String,
    pub status: String,
    pub advice: String,
    pub advice_src: String,
    pub issues: Vec<IssueItem>,
    pub photos: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LedgerSource {
    Fire,
    Tenant,
    Manual,
}

impl LedgerSource {
    pub fn label(self) -> &'static str {
        match self {
            LedgerSource::Fire => "楼栋实测",
            LedgerSource::Tenant => "承租单位",
            LedgerSource::Manual => "手工录入",
        }
    }
}

#[derive(Clone, Debug)]
pub struct LedgerRow {
    pub source_key: String,
    pub source_kind: LedgerSource,
    /// 来源记录身份：实测=巡检 id；承租=走访 id；手工=手工 id。
    pub source_ref: String,
    pub building: String,
    pub month: String,
    pub system: String,
    pub desc: String,
    pub found_date: String,
    pub remark: String,
    pub repairer: String,
    pub close_date: String,
    pub source_deleted: bool,
}

#[derive(Clone, Debug)]
pub struct QuarantineRow {
    pub id: String,
    pub project: String,
    pub kind: String,
    pub reason: String,
    pub building: String,
    pub month: String,
    pub system: String,
    pub desc: String,
    pub found_date: String,
    pub remark: String,
    pub repairer: String,
    pub close_date: String,
    pub source: String,
}

pub struct Dataset {
    pub dir: PathBuf,
    pub project_name: String,
    pub project_key: String,
    /// 全部项目（含本机新建/改名，排除已删除）：(key, name)。
    pub projects: Vec<(String, String)>,
    /// 已软删除、可在回收站恢复的项目：(key, name)，按名称排序。
    pub deleted_projects: Vec<(String, String)>,
    /// 当前项目忽略楼栋/单位（'B|name' / 'T|name' → 月份集合）。
    pub maint_people_full: String,
    pub photos_root: PathBuf,
    pub error: Option<String>,
    pub warnings: Vec<String>,
    pub store: Option<Store>,
    pub store_error: Option<String>,
    pub stats: Stats,
    pub inspections: Vec<InspectionRow>,
    pub buildings: Vec<BuildingRow>,
    pub visits: Vec<TenantVisitRow>,
    pub ledger: Vec<LedgerRow>,
    pub quarantine_rows: Vec<QuarantineRow>,
    /// 未处理的字段级同步冲突（本地派生，不参与同步）。
    pub conflicts: Vec<itm_store::ConflictRow>,
    /// 项目人员库（台账整改人候选）。
    pub staff: Vec<String>,
    /// 高频隐患词库：短语 + 默认整改建议。
    pub problem_library: Vec<(String, String)>,
    /// 台账备注常用语。
    pub note_library: Vec<String>,
    /// 楼栋稳定 ID → 配置的系统名。
    pub building_systems: BTreeMap<String, Vec<String>>,
    /// 承租单位名册（未走访也要列出来）。
    pub tenant_names: Vec<String>,
    /// 承租单位名称 → 稳定 ID（仅作显示名查找，身份是 ID）。
    pub tenant_ids: BTreeMap<String, String>,
    /// 项目封面信息（报告封面用）。
    pub maint_unit: String,
    pub maint_people: String,
    pub tech_lead: String,
    /// 忽略名单：'B|<楼栋ID>' 或 'T|<单位ID>' → 月份集合。
    pub ignored: BTreeMap<String, BTreeSet<String>>,
    building_projects: BTreeMap<String, (String, String)>,
    tenant_projects: BTreeMap<String, (String, String)>,
    /// 导入基线里标记「源记录已删除」的台账行（anomaly:/tenant_issue:/manual:），仅本地派生。
    /// 重建台账视图时要沿用这个标记，不能把它抹掉。
    deleted_sources: BTreeSet<String>,
    /// 本 Store 实例是否已完成首次 `ensure_initial_ops` 补漏；复用同一连接重载时无需反复全扫 `op_log`。
    init_ops_done: bool,
}

impl Dataset {
    pub fn empty(dir: PathBuf, error: impl Into<String>) -> Self {
        Self {
            dir,
            project_name: String::new(),
            project_key: String::new(),
            projects: Vec::new(),
            deleted_projects: Vec::new(),
            maint_people_full: String::new(),
            photos_root: PathBuf::new(),
            error: Some(error.into()),
            warnings: Vec::new(),
            store: None,
            store_error: None,
            stats: Stats::default(),
            inspections: Vec::new(),
            buildings: Vec::new(),
            visits: Vec::new(),
            ledger: Vec::new(),
            quarantine_rows: Vec::new(),
            conflicts: Vec::new(),
            staff: Vec::new(),
            problem_library: Vec::new(),
            note_library: Vec::new(),
            building_systems: BTreeMap::new(),
            tenant_names: Vec::new(),
            tenant_ids: BTreeMap::new(),
            maint_unit: String::new(),
            maint_people: String::new(),
            tech_lead: String::new(),
            ignored: BTreeMap::new(),
            building_projects: BTreeMap::new(),
            tenant_projects: BTreeMap::new(),
            deleted_sources: BTreeSet::new(),
            init_ops_done: false,
        }
    }

    pub fn load(dir: PathBuf) -> Self {
        Self::load_inner(dir, None, false)
    }

    /// 进程内热重载：复用已打开的 SQLite `Store` 连接（保留签名时钟与同步密钥，不重跑 quick_check/migrate），
    /// 并缓存未变更的导入基线 ndjson 解析结果，避免每次写后全量重读文件与重开数据库。
    pub fn load_reusing(dir: PathBuf, prev_store: Option<Store>, prev_init_ops_done: bool) -> Self {
        Self::load_inner(dir, prev_store, prev_init_ops_done)
    }

    pub fn init_ops_done(&self) -> bool {
        self.init_ops_done
    }

    /// 导出/备份专用的内存数据快照：复制全部展示与导出所需的内存字段，但不携带 SQLite 连接。
    ///
    /// 用途：后台导出在锁内花几毫秒克隆一份快照后立刻释放 `ds` 锁与 `request_lock`，
    /// 之后后台线程拿着快照慢慢生成 Word/Excel/ZIP，界面其他页面读写数据完全不等它。
    /// 快照是纯只读内存数据，落盘文件仍按原规则写 `.tmp` → rename，照片直接读 `photos_root` 磁盘原图。
    pub fn snapshot_for_export(&self) -> Self {
        Self {
            dir: self.dir.clone(),
            project_name: self.project_name.clone(),
            project_key: self.project_key.clone(),
            projects: self.projects.clone(),
            deleted_projects: self.deleted_projects.clone(),
            maint_people_full: self.maint_people_full.clone(),
            photos_root: self.photos_root.clone(),
            error: self.error.clone(),
            warnings: self.warnings.clone(),
            store: None,
            store_error: self.store_error.clone(),
            stats: self.stats.clone(),
            inspections: self.inspections.clone(),
            buildings: self.buildings.clone(),
            visits: self.visits.clone(),
            ledger: self.ledger.clone(),
            quarantine_rows: self.quarantine_rows.clone(),
            conflicts: self.conflicts.clone(),
            staff: self.staff.clone(),
            problem_library: self.problem_library.clone(),
            note_library: self.note_library.clone(),
            building_systems: self.building_systems.clone(),
            tenant_names: self.tenant_names.clone(),
            tenant_ids: self.tenant_ids.clone(),
            maint_unit: self.maint_unit.clone(),
            maint_people: self.maint_people.clone(),
            tech_lead: self.tech_lead.clone(),
            ignored: self.ignored.clone(),
            building_projects: self.building_projects.clone(),
            tenant_projects: self.tenant_projects.clone(),
            deleted_sources: self.deleted_sources.clone(),
            init_ops_done: self.init_ops_done,
        }
    }

    fn load_inner(dir: PathBuf, mut prev_store: Option<Store>, prev_init_ops_done: bool) -> Self {
        let reuse = prev_store.is_some();
        let result = match Self::try_load(&dir, &mut prev_store, prev_init_ops_done, reuse) {
            Ok(v) => v,
            Err(e) => {
                let mut d = Self::empty(dir, e);
                d.store = prev_store;
                d.init_ops_done = prev_init_ops_done;
                d
            }
        };
        bump_rev();
        result
    }

    fn try_load(
        dir: &Path,
        store_slot: &mut Option<Store>,
        prev_init_ops_done: bool,
        use_baseline_cache: bool,
    ) -> Result<Self, String> {
        if !dir.is_dir() {
            return Err(format!("数据目录不存在：{}", dir.display()));
        }

        let mut warnings = Vec::new();
        // 全新安装时导入目录可能还是空的：没有导入基线就按空库继续，保证能新建第一个项目。
        // 热重载（reuse=true）时基线文件按 (mtime, len) 走有上限缓存，避免每次写后重解析 ndjson；
        // 普通 load 始终真读文件，保证测试/导入后立即看到最新基线。
        let entities = if dir.join("entities.ndjson").exists() {
            read_ndjson_cached(&dir.join("entities.ndjson"), &mut warnings, use_baseline_cache)?
        } else {
            Vec::new()
        };
        let imported_overrides = if use_baseline_cache {
            read_json_opt_cached(&dir.join("ledger_overrides.json"), &mut warnings)
        } else {
            read_json_opt(&dir.join("ledger_overrides.json"), &mut warnings)
        };
        let manual_import = read_ndjson_cached(&dir.join("ledger_manual.ndjson"), &mut warnings, use_baseline_cache)
            .unwrap_or_default();
        let deleted_sources: BTreeSet<String> =
            read_ndjson_cached(&dir.join("deleted_sources.ndjson"), &mut warnings, use_baseline_cache)
                .unwrap_or_default()
                .iter()
                .map(|v| str_field(v, "source_key"))
                .filter(|s| !s.is_empty())
                .collect();
        let quarantine_raw = if dir.join("quarantine.ndjson").exists() {
            read_ndjson_cached(&dir.join("quarantine.ndjson"), &mut warnings, use_baseline_cache)?
        } else {
            Vec::new()
        };
        let problem_library: Vec<(String, String)> =
            read_ndjson_cached(&dir.join("problem_library.ndjson"), &mut warnings, use_baseline_cache)
                .unwrap_or_default()
                .iter()
                .map(|v| (str_field(v, "phrase"), str_field(v, "advice")))
                .filter(|(p, _)| !p.is_empty())
                .collect();
        let note_library: Vec<String> = read_ndjson_cached(&dir.join("note_library.ndjson"), &mut warnings, use_baseline_cache)
            .unwrap_or_default()
            .iter()
            .map(|v| str_field(v, "text"))
            .filter(|s| !s.is_empty())
            .collect();

        let db_path = dir.parent().unwrap_or(dir).join("itm.db");
        let photos_root = dir.parent().unwrap_or(dir).join("photos");
        let (mut store, local_map, mut store_error) = if let Some(st) = store_slot.take() {
            // 复用已有 Store 连接：其 PRAGMA、迁移、签名密钥与逻辑时钟均已就绪，直接重读物化表即可。
            let edits = store_or_warn(
                st.all_ledger_edits(),
                BTreeMap::new(),
                &mut warnings,
                "台账编辑",
            );
            (Some(st), edits, None)
        } else {
            match Store::open(&db_path) {
                Ok(mut store) => {
                    let mut sync_error: Option<String> = None;
                    if let Some(root) = db_path.parent() {
                        match DeviceIdentity::load_or_create(&root.join("sync")) {
                            Ok(identity) => {
                                if let Err(e) = store.enable_sync(Box::new(identity.keys.clone())) {
                                    sync_error = Some(format!("启用同步签名失败：{e}"));
                                }
                            }
                            Err(e) => sync_error = Some(format!("加载设备身份失败：{e}")),
                        }
                    }
                    let edits = store_or_warn(
                        store.all_ledger_edits(),
                        BTreeMap::new(),
                        &mut warnings,
                        "台账编辑",
                    );
                    (Some(store), edits, sync_error)
                }
                Err(e) => (None, BTreeMap::new(), Some(e)),
            }
        };

        // ---------- 实体投影（稳定 UUID 为主键，名称只是字段） ----------
        let mut projects = BTreeMap::<String, String>::new(); // canonical id -> name
        let mut project_keys = BTreeMap::<String, String>::new(); // canonical id -> legacy key
        let mut project_alias = BTreeMap::<String, String>::new(); // 旧基线实体 id/旧 key/旧名 -> canonical id
        let mut legacy_project = BTreeMap::<String, String>::new(); // 旧 key/旧名 -> canonical id
        let mut project_meta: BTreeMap<String, (String, String, String, String)> = BTreeMap::new();
        let mut project_staff_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut project_ignored_raw: BTreeMap<String, (String, String)> = BTreeMap::new();
        let mut project_original_names: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut buildings = BTreeMap::<String, (String, String)>::new(); // 活跃楼栋 id -> (name, project_id)
        let mut all_buildings =
            BTreeMap::<String, (String, String, bool)>::new(); // id -> (name, project_id, deleted)
        let mut building_alias = BTreeMap::<String, String>::new(); // 基线楼栋 id -> canonical id
        let mut building_name_alias =
            BTreeMap::<(String, String), String>::new(); // (project id, 名称) -> 楼栋 id
        let mut building_systems = BTreeMap::<String, Vec<String>>::new(); // id -> systems
        let mut inspections = Vec::<Value>::new();
        let mut systems_of_inspection = BTreeMap::<String, Vec<String>>::new();
        let mut inspection_systems_meta = BTreeMap::<String, (String, String, String)>::new();
        // (inspection_id, system_name) → 原始状态（正常 / 部分异常…）。
        let mut system_status = BTreeMap::<(String, String), String>::new();
        let mut base_findings = Vec::<Value>::new();
        let mut tenants = BTreeMap::<String, (String, String)>::new(); // 活跃单位 id -> (name, project_id)
        let mut all_tenants =
            BTreeMap::<String, (String, String, bool)>::new(); // id -> (name, project_id, deleted)
        let mut tenant_alias = BTreeMap::<String, String>::new(); // 基线单位 id -> canonical id
        let mut tenant_name_alias = BTreeMap::<(String, String), String>::new();
        let mut visits = Vec::<Value>::new();
        let mut base_issues = Vec::<Value>::new();

        // 第一遍：项目实体（其它实体的 project_id 需要先归一）。
        for entity in &entities {
            if str_field(entity, "kind") != "project" {
                continue;
            }
            let baseline_id = str_field(entity, "id");
            let fields = entity.get("fields").cloned().unwrap_or(Value::Null);
            let name = text(&fields, "name");
            let legacy = {
                let k = text(&fields, "legacy_key");
                if k.is_empty() { name.clone() } else { k }
            };
            let canonical = Id128::derive("project", &[&legacy]).to_hex();
            project_alias.insert(baseline_id.clone(), canonical.clone());
            project_alias.insert(canonical.clone(), canonical.clone());
            if !legacy.is_empty() {
                project_alias.insert(legacy.clone(), canonical.clone());
                legacy_project.insert(legacy.clone(), canonical.clone());
                project_keys.insert(canonical.clone(), legacy.clone());
            }
            if !name.is_empty() {
                project_alias.entry(name.clone()).or_insert_with(|| canonical.clone());
                project_original_names
                    .entry(canonical.clone())
                    .or_default()
                    .insert(name.clone());
            }
            projects.insert(canonical.clone(), name.clone());
            project_meta.insert(
                canonical.clone(),
                (
                    name.clone(),
                    text(&fields, "maint_unit"),
                    text(&fields, "maint_people"),
                    text(&fields, "tech_lead"),
                ),
            );
            let staff = project_staff_map.entry(canonical.clone()).or_default();
            for person in split_names(&text(&fields, "staff")) {
                if !staff.contains(&person) {
                    staff.push(person);
                }
            }
            let raw_b = text(&fields, "ignored_months");
            let raw_t = text(&fields, "ignored_tenants");
            if !raw_b.is_empty() || !raw_t.is_empty() {
                project_ignored_raw.insert(canonical.clone(), (raw_b, raw_t));
            }
        }

        // 第二遍：楼栋、单位、巡检、走访、隐患等基线实体。
        for entity in &entities {
            let kind = str_field(entity, "kind");
            if kind == "project" {
                continue;
            }
            let id = str_field(entity, "id");
            let fields = entity.get("fields").cloned().unwrap_or(Value::Null);
            match kind.as_str() {
                "building" => {
                    let name = text(&fields, "name");
                    let raw_pid = text(&fields, "project_id");
                    let project_id = project_alias
                        .get(&raw_pid)
                        .cloned()
                        .unwrap_or_else(|| itm_store::canonical_project_id(&raw_pid));
                    let legacy = project_keys
                        .get(&project_id)
                        .cloned()
                        .unwrap_or_else(|| raw_pid.clone());
                    let canonical = Id128::derive("building", &[&legacy, &name]).to_hex();
                    building_alias.insert(id.clone(), canonical.clone());
                    building_name_alias
                        .entry((project_id.clone(), name.clone()))
                        .or_insert_with(|| canonical.clone());
                    let systems: Vec<String> = text(&fields, "systems")
                        .lines()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    if !systems.is_empty() {
                        building_systems.insert(canonical.clone(), systems);
                    }
                    all_buildings
                        .entry(canonical.clone())
                        .or_insert((name.clone(), project_id.clone(), false));
                }
                "inspection" => {
                    let mut with_id = fields.clone();
                    if let Some(obj) = with_id.as_object_mut() {
                        obj.insert("id".to_string(), Value::String(id.clone()));
                    }
                    inspections.push(with_id);
                }
                "inspection_system" => {
                    let inspection_id = text(&fields, "inspection_id");
                    let system_name = text(&fields, "system_name");
                    let status = text(&fields, "status");
                    systems_of_inspection
                        .entry(inspection_id.clone())
                        .or_default()
                        .push(system_name.clone());
                    system_status.insert(
                        (inspection_id.clone(), system_name.clone()),
                        status.clone(),
                    );
                    inspection_systems_meta.insert(
                        id,
                        (inspection_id, system_name, status),
                    );
                }
                "finding" => base_findings.push(fields),
                "tenant" => {
                    let name = text(&fields, "name");
                    let raw_pid = text(&fields, "project_id");
                    let project_id = project_alias
                        .get(&raw_pid)
                        .cloned()
                        .unwrap_or_else(|| itm_store::canonical_project_id(&raw_pid));
                    let legacy = project_keys
                        .get(&project_id)
                        .cloned()
                        .unwrap_or_else(|| raw_pid.clone());
                    let canonical = Id128::derive("tenant", &[&legacy, &name]).to_hex();
                    tenant_alias.insert(id.clone(), canonical.clone());
                    tenant_name_alias
                        .entry((project_id.clone(), name.clone()))
                        .or_insert_with(|| canonical.clone());
                    all_tenants
                        .entry(canonical.clone())
                        .or_insert((name.clone(), project_id.clone(), false));
                }
                "tenant_visit" => {
                    let mut with_id = fields.clone();
                    if let Some(obj) = with_id.as_object_mut() {
                        obj.insert("id".to_string(), Value::String(id.clone()));
                    }
                    visits.push(with_id);
                }
                "tenant_issue" => {
                    let mut with_id = fields.clone();
                    if let Some(obj) = with_id.as_object_mut() {
                        obj.insert("id".to_string(), Value::String(id.clone()));
                    }
                    base_issues.push(with_id);
                }
                _ => {}
            }
        }

        // ---------- 本机项目实体（稳定 UUID） ----------
        let mut deleted_projects: BTreeSet<String> = BTreeSet::new();
        let mut tenant_order: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut project_rows: Vec<itm_store::ProjectEditRow> = Vec::new();
        let mut building_entities: Vec<itm_store::BuildingEntity> = Vec::new();
        let mut tenant_entities: Vec<itm_store::TenantEntity> = Vec::new();
        if let Some(store) = store.as_ref() {
            project_rows = store_or_warn(
                store.all_project_edits(),
                Vec::new(),
                &mut warnings,
                "项目信息",
            );
            building_entities = store_or_warn(
                store.all_building_entities(),
                Vec::new(),
                &mut warnings,
                "楼栋维护",
            );
            tenant_entities = store_or_warn(
                store.all_tenant_entities(),
                Vec::new(),
                &mut warnings,
                "承租单位维护",
            );
        }
        for row in project_rows {
            let id = row.key.clone();
            project_alias.insert(id.clone(), id.clone());
            if !row.legacy_key.is_empty() {
                project_alias.insert(row.legacy_key.clone(), id.clone());
                legacy_project.insert(row.legacy_key.clone(), id.clone());
                project_keys.entry(id.clone()).or_insert(row.legacy_key.clone());
                project_original_names
                    .entry(id.clone())
                    .or_default()
                    .insert(row.legacy_key.clone());
            }
            if !row.name.is_empty() {
                project_alias.entry(row.name.clone()).or_insert_with(|| id.clone());
                project_original_names
                    .entry(id.clone())
                    .or_default()
                    .insert(row.name.clone());
            }
            let meta = project_meta
                .entry(id.clone())
                .or_insert_with(|| (row.name.clone(), String::new(), String::new(), String::new()));
            // 「项目信息」只要保存过一次（标志：库里有名称），维保单位/人员/负责人/人员库就以库值为准，
            // 空字符串代表用户主动清空，不能被导入基线的旧值复活；
            // 只动过忽略名单/排序/删除标记的项目（库里没有名称）仍沿用导入基线。
            let meta_saved = !row.name.is_empty();
            if meta_saved {
                meta.0 = row.name.clone();
                meta.1 = row.maint_unit.clone();
                meta.2 = row.maint_people.clone();
                meta.3 = row.tech_lead.clone();
            }
            if meta_saved || !row.staff.is_empty() {
                project_staff_map.insert(id.clone(), split_names(&row.staff));
            }
            if !row.ignored_months.is_empty() || !row.ignored_tenants.is_empty() {
                let raw = project_ignored_raw.entry(id.clone()).or_default();
                if !row.ignored_months.is_empty() {
                    raw.0 = row.ignored_months.clone();
                }
                if !row.ignored_tenants.is_empty() {
                    raw.1 = row.ignored_tenants.clone();
                }
            }
            projects.insert(id.clone(), meta.0.clone());
            if row.deleted {
                deleted_projects.insert(id);
            }
            if !row.tenant_order.is_empty() {
                tenant_order.insert(
                    row.key.clone(),
                    row.tenant_order
                        .lines()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect(),
                );
            }
        }
        for row in building_entities {
            let project_id = itm_store::canonical_project_id(&row.project_id);
            let systems: Vec<String> = row
                .systems
                .lines()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            let entry = all_buildings
                .entry(row.id.clone())
                .or_insert((row.name.clone(), project_id.clone(), false));
            if !row.name.is_empty() {
                entry.0 = row.name.clone();
            }
            entry.1 = project_id.clone();
            entry.2 = row.deleted;
            building_name_alias
                .entry((project_id.clone(), entry.0.clone()))
                .or_insert_with(|| row.id.clone());
            if !row.name.is_empty() {
                building_name_alias
                    .entry((project_id.clone(), row.name.clone()))
                    .or_insert_with(|| row.id.clone());
            }
            // 楼栋实体一旦存在，其系统清单（包括空清单）都以实体为准，才能支持清空。
            building_systems.insert(row.id.clone(), systems);
        }
        for row in tenant_entities {
            let project_id = itm_store::canonical_project_id(&row.project_id);
            let entry = all_tenants
                .entry(row.id.clone())
                .or_insert((row.name.clone(), project_id.clone(), false));
            if !row.name.is_empty() {
                entry.0 = row.name.clone();
            }
            entry.1 = project_id.clone();
            entry.2 = row.deleted;
            tenant_name_alias
                .entry((project_id.clone(), entry.0.clone()))
                .or_insert_with(|| row.id.clone());
            if !row.name.is_empty() {
                tenant_name_alias
                    .entry((project_id.clone(), row.name.clone()))
                    .or_insert_with(|| row.id.clone());
            }
        }

        // 项目列表：按名称自然排序
        for (id, meta) in &project_meta {
            projects.insert(id.clone(), meta.0.clone());
        }
        // 过滤基线未到达/空名幽灵项目：名字 trim 后为空的项不进 projects / 回收站 / 默认选中。
        let projects_list: Vec<(String, String)> = {
            let mut list: Vec<(String, String)> = project_meta
                .iter()
                .filter(|(k, m)| !deleted_projects.contains(*k) && !m.0.trim().is_empty())
                .map(|(k, m)| (k.clone(), m.0.clone()))
                .collect();
            list.sort_by(|a, b| crate::sort::natural_cmp(&a.1, &b.1));
            list
        };
        let deleted_list: Vec<(String, String)> = {
            let mut list: Vec<(String, String)> = project_meta
                .iter()
                .filter(|(k, m)| deleted_projects.contains(*k) && !m.0.trim().is_empty())
                .map(|(k, m)| (k.clone(), m.0.clone()))
                .collect();
            list.sort_by(|a, b| crate::sort::natural_cmp(&a.1, &b.1));
            list
        };
        let wanted = active_project();
        let active_key = wanted
            .as_deref()
            .and_then(|w| {
                if projects_list.iter().any(|(key, _)| key == w) {
                    Some(w.to_string())
                } else {
                    project_alias
                        .get(w)
                        .cloned()
                        .or_else(|| legacy_project.get(w).cloned())
                        .filter(|key| projects_list.iter().any(|(k, _)| k == key))
                }
            })
            .or_else(|| projects_list.first().map(|(k, _)| k.clone()))
            .unwrap_or_default();
        if !active_key.is_empty() && wanted.as_deref() != Some(active_key.as_str()) {
            set_active_project(Some(active_key.clone()));
        }
        let active_meta = project_meta
            .get(&active_key)
            .cloned()
            .unwrap_or_else(|| (String::new(), String::new(), String::new(), String::new()));
        let first_project_name = active_meta.0.clone();
        let first_project_key = active_key.clone();
        let mut project_staff = project_staff_map.get(&active_key).cloned().unwrap_or_default();
        if project_staff.is_empty() {
            project_staff = split_names(&active_meta.2);
        }
        let canonical_project_of = |project_id: &str| -> String {
            project_alias
                .get(project_id)
                .cloned()
                .or_else(|| {
                    if project_meta.contains_key(project_id) {
                        Some(project_id.to_string())
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| itm_store::canonical_project_id(project_id))
        };
        let project_name = |project_id: &str| -> String {
            let key = canonical_project_of(project_id);
            project_meta
                .get(&key)
                .map(|m| m.0.clone())
                .or_else(|| projects.get(&key).cloned())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "未命名项目".to_string())
        };
        let project_key_of = |project_id: &str| -> String { canonical_project_of(project_id) };

        // 活跃楼栋/单位名册；已删除的保留在 lookup 里供历史记录解析。
        for (id, (name, pid, deleted)) in &all_buildings {
            if !*deleted && project_key_of(pid) == active_key {
                buildings.insert(id.clone(), (name.clone(), pid.clone()));
            }
        }
        for (id, (name, pid, deleted)) in &all_tenants {
            if !*deleted && project_key_of(pid) == active_key {
                tenants.insert(id.clone(), (name.clone(), pid.clone()));
            }
        }
        let building_lookup = all_buildings.clone();
        let tenant_lookup = all_tenants.clone();
        let mut building_projects = BTreeMap::new();
        for (name, (_, project_id)) in &buildings {
            let pname = project_name(project_id);
            let pkey = project_key_of(project_id);
            building_projects.insert(name.clone(), (pname, pkey));
        }
        let mut tenant_projects = BTreeMap::new();
        for (name, (_, project_id)) in &tenants {
            let pname = project_name(project_id);
            let pkey = project_key_of(project_id);
            tenant_projects.insert(name.clone(), (pname, pkey));
        }
        let mut ignored: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut ignored_needs_persist = false;
        if let Some((raw_b, raw_t)) = project_ignored_raw.get(&active_key) {
            for (raw, is_building) in [(raw_b.as_str(), true), (raw_t.as_str(), false)] {
                let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) else {
                    continue;
                };
                let tag = if is_building { "B" } else { "T" };
                for (month, list) in map {
                    let Value::Array(items) = list else { continue };
                    for item in items {
                        let Some(item) = item.as_str() else { continue };
                        let id = if is_building {
                            if building_lookup.contains_key(item) {
                                Some(item.to_string())
                            } else {
                                building_name_alias
                                    .get(&(active_key.clone(), item.to_string()))
                                    .cloned()
                                    .or_else(|| {
                                        building_lookup
                                            .iter()
                                            .find(|(_, (name, pid, _))| {
                                                name == item && project_key_of(pid) == active_key
                                            })
                                            .map(|(id, _)| id.clone())
                                    })
                            }
                        } else if tenant_lookup.contains_key(item) {
                            Some(item.to_string())
                        } else {
                            tenant_name_alias
                                .get(&(active_key.clone(), item.to_string()))
                                .cloned()
                                .or_else(|| {
                                    tenant_lookup
                                        .iter()
                                        .find(|(_, (name, pid, _))| {
                                            name == item && project_key_of(pid) == active_key
                                        })
                                        .map(|(id, _)| id.clone())
                                })
                        };
                        match id {
                            Some(id) => {
                                if id != item {
                                    ignored_needs_persist = true;
                                }
                                ignored
                                    .entry(format!("{tag}|{id}"))
                                    .or_default()
                                    .insert(month.clone());
                            }
                            None => ignored_needs_persist = true,
                        }
                    }
                }
            }
        }

        // ---------- 照片目录一次性迁移：旧「项目名/旧key + 楼栋名/单位名」→ 稳定 UUID 路径 ----------
        {
            let mut photo_projects: Vec<(String, BTreeSet<String>)> = Vec::new();
            for (id, meta) in &project_meta {
                let mut aliases = BTreeSet::new();
                aliases.insert(meta.0.clone());
                if let Some(legacy) = project_keys.get(id) {
                    aliases.insert(legacy.clone());
                }
                if let Some(names) = project_original_names.get(id) {
                    aliases.extend(names.iter().cloned());
                }
                photo_projects.push((id.clone(), aliases));
            }
            if let Err(e) = migrate_photo_directories(
                &photos_root,
                &photo_projects,
                &building_name_alias,
                &tenant_name_alias,
                &project_keys,
                &mut warnings,
            ) {
                warnings.push(format!("照片目录迁移失败：{e}"));
            }
        }

        // ---------- 本机覆盖 ----------
        let mut finding_overlays = BTreeMap::new();
        let mut findings_extra = Vec::new();
        let mut systems_edit = BTreeMap::new();
        let mut inspection_edits = BTreeMap::new();
        let mut inspections_extra: Vec<itm_store::InspectionRecord> = Vec::new();
        let mut issue_overlays = BTreeMap::new();
        let mut issues_extra = Vec::new();
        let mut visit_edits = BTreeMap::new();
        let mut visits_extra: Vec<itm_store::TenantVisitRecord> = Vec::new();
        let mut manual_store: Vec<itm_store::ManualLedgerRecord> = Vec::new();
        let mut manual_tombstones: BTreeSet<String> = BTreeSet::new();
        let mut deleted_findings: Vec<(String, String, String, String, String, String, String, String)> = Vec::new();
        let mut deleted_issues: Vec<(String, String, String, String, String, String, String)> = Vec::new();
        if let Some(store) = store.as_ref() {
            finding_overlays = store_or_warn(
                store.all_finding_overlays(),
                BTreeMap::new(),
                &mut warnings,
                "异常项修改",
            );
            findings_extra = store_or_warn(
                store.all_findings_extra_full(),
                Vec::new(),
                &mut warnings,
                "新增异常",
            );
            systems_edit = store_or_warn(
                store.all_inspection_systems_edits(),
                BTreeMap::new(),
                &mut warnings,
                "系统清单",
            );
            inspection_edits = store_or_warn(
                store.all_inspection_edits_full(),
                BTreeMap::new(),
                &mut warnings,
                "巡检编辑",
            );
            inspections_extra = store_or_warn(
                store.all_inspections_extra_refs(),
                Vec::new(),
                &mut warnings,
                "新增巡检",
            );
            issue_overlays = store_or_warn(
                store.all_tenant_issue_overlays(),
                BTreeMap::new(),
                &mut warnings,
                "问题项修改",
            );
            issues_extra = store_or_warn(
                store.all_tenant_issues_extra_full(),
                Vec::new(),
                &mut warnings,
                "新增问题项",
            );
            visit_edits = store_or_warn(
                store.all_tenant_visit_edits_full(),
                BTreeMap::new(),
                &mut warnings,
                "走访编辑",
            );
            visits_extra = store_or_warn(
                store.all_tenant_visits_extra_refs(),
                Vec::new(),
                &mut warnings,
                "新增走访",
            );
            manual_store = store_or_warn(
                store.all_manual_ledger_records(),
                Vec::new(),
                &mut warnings,
                "手工台账",
            );
            manual_tombstones = store_or_warn(
                store.all_manual_ledger_tombstones(),
                Vec::new(),
                &mut warnings,
                "已删除手工台账",
            )
            .into_iter()
            .collect();
            // 已删巡检/走访的异常项/问题项：用于台账保留「源已删除」追溯行。
            deleted_findings = store_or_warn(
                store.deleted_findings_for_ledger(),
                Vec::new(),
                &mut warnings,
                "异常项删除追溯",
            );
            deleted_issues = store_or_warn(
                store.deleted_issues_for_ledger(),
                Vec::new(),
                &mut warnings,
                "问题项删除追溯",
            );
        }

        // 词库/备注库：本机编辑优先于导入基线。
        // 判断依据是「本机有没有编辑过这个 kind」（含主动清空的墓碑行），
        // 而不是「本机读出来是不是非空」——否则用户把词库删空后重启会被导入基线复活。
        let mut problem_library = problem_library;
        let mut note_library = note_library;
        if let Some(store) = store.as_ref() {
            if store.library_touched("problem").unwrap_or(false) {
                if let Ok(items) = store.library_get("problem") {
                    problem_library = items;
                }
            }
            if store.library_touched("note").unwrap_or(false) {
                if let Ok(items) = store.library_get("note") {
                    note_library = items.iter().map(|(t, _)| t.clone()).collect();
                }
            }
        }

        // 旧记录没有稳定引用 ID 时，按显示名/旧键一次性补全并写回本地库。
        let resolve_project_for_display = |raw_pid: &str, display: &str| -> String {
            if !raw_pid.is_empty() {
                return canonical_project_of(raw_pid);
            }
            if !display.is_empty() {
                if let Some((id, _)) = project_meta.iter().find(|(_, m)| m.0 == display) {
                    return id.clone();
                }
                if let Some(id) = project_alias.get(display) {
                    return id.clone();
                }
                if let Some((id, _)) = project_original_names
                    .iter()
                    .find(|(_, names)| names.contains(display))
                {
                    return id.clone();
                }
                if display == first_project_name {
                    return active_key.clone();
                }
            }
            String::new()
        };
        let resolve_building_ref = |project_id: &str, raw_bid: &str, name: &str| -> String {
            if !raw_bid.is_empty() {
                return building_alias
                    .get(raw_bid)
                    .cloned()
                    .or_else(|| building_lookup.contains_key(raw_bid).then(|| raw_bid.to_string()))
                    .unwrap_or_else(|| raw_bid.to_string());
            }
            if let Some(id) = building_name_alias.get(&(project_id.to_string(), name.to_string())) {
                return id.clone();
            }
            if let Some((id, _)) = building_lookup
                .iter()
                .find(|(_, (n, pid, _))| n == name && project_key_of(pid) == project_id)
            {
                return id.clone();
            }
            let legacy = project_keys
                .get(project_id)
                .cloned()
                .unwrap_or_else(|| project_id.to_string());
            Id128::derive("building", &[&legacy, name]).to_hex()
        };
        let resolve_tenant_ref = |project_id: &str, raw_tid: &str, name: &str| -> String {
            if !raw_tid.is_empty() {
                return tenant_alias
                    .get(raw_tid)
                    .cloned()
                    .or_else(|| tenant_lookup.contains_key(raw_tid).then(|| raw_tid.to_string()))
                    .unwrap_or_else(|| raw_tid.to_string());
            }
            if let Some(id) = tenant_name_alias.get(&(project_id.to_string(), name.to_string())) {
                return id.clone();
            }
            if let Some((id, _)) = tenant_lookup
                .iter()
                .find(|(_, (n, pid, _))| n == name && project_key_of(pid) == project_id)
            {
                return id.clone();
            }
            let legacy = project_keys
                .get(project_id)
                .cloned()
                .unwrap_or_else(|| project_id.to_string());
            Id128::derive("tenant", &[&legacy, name]).to_hex()
        };

        // ---------- 照片清单 ----------
        let mut photos_by_owner = BTreeMap::<(String, String, String), usize>::new();
        let mut photo_count = 0usize;
        let mut photo_bytes = 0u64;
        // 还没有项目（全新安装）时不扫描：否则会去扫「未命名」这个兜底目录名。
        let owners_sig = scan_photo_owners_cached(&photos_root, &mut photos_by_owner, use_baseline_cache);
        let sum_sig = owners_sig ^ PHOTO_STATS_EPOCH.load(Ordering::Relaxed);
        let sum_cache = photo_sum_cache();
        let mut reused_sum = false;
        if use_baseline_cache && !first_project_key.is_empty() {
            if let Ok(g) = sum_cache.lock() {
                if let Some((cs, ce, cpk, cc, cb)) = g.as_ref() {
                    if *cs == sum_sig && *ce == PHOTO_STATS_EPOCH.load(Ordering::Relaxed) && cpk == &first_project_key {
                        photo_count = *cc;
                        photo_bytes = *cb;
                        reused_sum = true;
                    }
                }
            }
        }
        if !reused_sum && !first_project_key.is_empty() {
            scan_photos(
                &photos_root.join(safe_name(&first_project_key)),
                &mut photo_count,
                &mut photo_bytes,
            );
            if use_baseline_cache {
                if let Ok(mut g) = sum_cache.lock() {
                    *g = Some((sum_sig, PHOTO_STATS_EPOCH.load(Ordering::Relaxed), first_project_key.clone(), photo_count, photo_bytes));
                }
            }
        }

        // 巡检/走访按所属项目过滤；楼栋/单位即使已从名册删除，历史记录仍保留。
        inspections.retain(|ins| {
            let raw = text(ins, "building_id");
            let building_id = building_alias.get(&raw).cloned().unwrap_or(raw);
            building_lookup
                .get(&building_id)
                .is_some_and(|(_, pid, _)| !active_key.is_empty() && project_key_of(pid) == active_key)
        });
        visits.retain(|v| {
            let raw = text(v, "tenant_id");
            let tenant_id = tenant_alias.get(&raw).cloned().unwrap_or(raw);
            tenant_lookup
                .get(&tenant_id)
                .is_some_and(|(_, pid, _)| !active_key.is_empty() && project_key_of(pid) == active_key)
        });

        // ---------- 巡检 ----------
        let mut finding_map = BTreeMap::<String, FindingItem>::new();
        // 基线异常原始信息：id -> (inspection_id, system, desc)，供已删除追溯行补全空字段。
        let mut base_finding_origin = BTreeMap::<String, (String, String, String)>::new();
        for entity in &entities {
            if str_field(entity, "kind") != "finding" {
                continue;
            }
            let id = str_field(entity, "id");
            let fields = entity.get("fields").cloned().unwrap_or(Value::Null);
            let is_id = text(&fields, "inspection_system_id");
            let Some((origin_inspection_id, system_name, _)) = inspection_systems_meta.get(&is_id) else {
                continue;
            };
            let desc = text(&fields, "desc");
            base_finding_origin.insert(
                id.clone(),
                (origin_inspection_id.clone(), system_name.clone(), desc.clone()),
            );
            finding_map.insert(
                id.clone(),
                FindingItem {
                    id,
                    system: system_name.clone(),
                    desc,
                    kind: text(&fields, "legacy_类型"),
                    base: true,
                },
            );
        }
        // 导入基线里的异常项 ID。
        let base_finding_ids: BTreeSet<String> = finding_map.keys().cloned().collect();
        for (id, (_, system, desc, deleted)) in &finding_overlays {
            if let Some(item) = finding_map.get_mut(id) {
                if *deleted {
                    finding_map.remove(id);
                    continue;
                }
                if !system.is_empty() {
                    item.system = system.clone();
                }
                if !desc.is_empty() {
                    item.desc = desc.clone();
                }
            }
        }
        // 同一 ID 同时出现在覆盖表和新增表（本机先新增、重新导入后变成了基线项）：覆盖表是更晚的意图，
        // 新增表的旧记录不能把它的修改盖回去，更不能把已删除的项复活。
        let shadowed_extras: BTreeSet<&String> = findings_extra
            .iter()
            .filter(|(id, ..)| base_finding_ids.contains(id) && finding_overlays.contains_key(id))
            .map(|(id, ..)| id)
            .collect();
        for (id, inspection_id, system, desc) in &findings_extra {
            if shadowed_extras.contains(id) {
                continue;
            }
            finding_map.insert(
                id.clone(),
                FindingItem {
                    id: id.clone(),
                    system: system.clone(),
                    desc: desc.clone(),
                    kind: String::new(),
                    base: false,
                },
            );
            let _ = inspection_id;
        }
        let mut findings_of_inspection = BTreeMap::<String, Vec<FindingItem>>::new();
        for entity in &entities {
            if str_field(entity, "kind") != "finding" {
                continue;
            }
            let id = str_field(entity, "id");
            let fields = entity.get("fields").cloned().unwrap_or(Value::Null);
            let is_id = text(&fields, "inspection_system_id");
            let Some((inspection_id, _, _)) = inspection_systems_meta.get(&is_id) else {
                continue;
            };
            if let Some(item) = finding_map.get(&id) {
                findings_of_inspection
                    .entry(inspection_id.clone())
                    .or_default()
                    .push(item.clone());
            }
        }
        for (id, inspection_id, _, _) in &findings_extra {
            if shadowed_extras.contains(id) {
                continue;
            }
            if let Some(item) = finding_map.get(id) {
                findings_of_inspection
                    .entry(inspection_id.clone())
                    .or_default()
                    .push(item.clone());
            }
        }

        // 组装巡检行（导入 + 本机新增）
        let mut inspection_rows = Vec::new();
        let mut inspection_backfill: Vec<(String, String, String)> = Vec::new();
        for ins in &inspections {
            let id = text(ins, "id");
            let month = text(ins, "month");
            let raw_bid = text(ins, "building_id");
            let canonical_bid = building_alias.get(&raw_bid).cloned().unwrap_or(raw_bid);
            let (building_name, building_project, building_project_key) = building_lookup
                .get(&canonical_bid)
                .map(|(name, pid, _)| {
                    let pname = project_name(pid);
                    let pkey = project_key_of(pid);
                    (name.clone(), pname, pkey)
                })
                .unwrap_or_else(|| ("未命名楼栋".to_string(), String::new(), String::new()));
            let mut sys_names = systems_of_inspection.get(&id).cloned().unwrap_or_default();
            if let Some(json) = systems_edit.get(&id) {
                if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(json) {
                    sys_names = items
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect();
                }
            }
            let items = findings_of_inspection.remove(&id).unwrap_or_default();
            let systems = build_system_rows(&sys_names, items, &system_status, &id);
            let photos = photos_by_owner
                .get(&(
                    safe_name(&building_project_key),
                    month.clone(),
                    safe_name(&canonical_bid),
                ))
                .copied()
                .unwrap_or(0);
            inspection_rows.push(InspectionRow {
                id,
                custom: false,
                building_id: canonical_bid,
                building: building_name,
                project: building_project,
                project_key: building_project_key,
                month,
                date: text(ins, "date"),
                extra_dates: split_names(&text(ins, "extra_dates")),
                systems,
                photos,
                handling: text(ins, "handling"),
            });
        }
        for record in &inspections_extra {
            let entry = &record.entry;
            let pkey = resolve_project_for_display(&record.project_id, &entry.project);
            if pkey != active_key {
                let _ = findings_of_inspection.remove(&entry.id);
                continue;
            }
            let bid = resolve_building_ref(&pkey, &record.building_id, &entry.building);
            if record.project_id != pkey || record.building_id != bid {
                inspection_backfill.push((entry.id.clone(), pkey.clone(), bid.clone()));
            }
            let items = findings_of_inspection.remove(&entry.id).unwrap_or_default();
            let building_name = building_lookup
                .get(&bid)
                .map(|(name, _, _)| name.clone())
                .unwrap_or_else(|| entry.building.clone());
            let pname = project_name(&pkey);
            let mut sys_names: Vec<String> = items.iter().map(|f| f.system.clone()).collect();
            if let Some(json) = systems_edit.get(&entry.id) {
                if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(json) {
                    sys_names = items
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect();
                }
            }
            let systems = build_system_rows(&sys_names, items, &system_status, &entry.id);
            let photos = photos_by_owner
                .get(&(safe_name(&pkey), entry.month.clone(), safe_name(&bid)))
                .copied()
                .unwrap_or(0);
            inspection_rows.push(InspectionRow {
                id: entry.id.clone(),
                custom: true,
                building_id: bid,
                building: building_name,
                project: pname,
                project_key: pkey,
                month: entry.month.clone(),
                date: entry.date.clone(),
                extra_dates: Vec::new(),
                systems,
                photos,
                handling: entry.handling.clone(),
            });
        }
        for row in &mut inspection_rows {
            if let Some((date, handling, extra)) = inspection_edits.get(&row.id) {
                // 保存过编辑就以编辑值为准；空值代表用户主动清空，不能退回基线旧值。
                row.date = date.clone();
                row.handling = handling.clone();
                row.extra_dates = split_names(extra);
            }
        }
        inspection_rows.sort_by(|a, b| {
            sort_date_key(&b.date, &b.month)
                .cmp(&sort_date_key(&a.date, &a.month))
                .then_with(|| date_key(&b.month).cmp(&date_key(&a.month)))
                .then_with(|| crate::sort::natural_cmp(&a.building, &b.building))
        });

        // ---------- 楼栋 ----------
        let mut building_rows = Vec::new();
        for (id, (name, project_id)) in &buildings {
            let findings = inspection_rows
                .iter()
                .filter(|r| &r.building_id == id)
                .map(|r| r.finding_count())
                .sum();
            let photos = photos_by_owner
                .iter()
                .filter(|((project, _, owner), _)| {
                    project == &safe_name(&project_key_of(project_id)) && owner == &safe_name(id)
                })
                .map(|(_, count)| *count)
                .sum();
            let systems = building_systems.get(id).cloned().unwrap_or_default();
            building_rows.push(BuildingRow {
                id: id.clone(),
                name: name.clone(),
                project: project_name(project_id),
                systems,
                findings,
                photos,
            });
        }
        building_rows.sort_by(|a, b| crate::sort::natural_cmp(&a.name, &b.name));

        // ---------- 承租单位 ----------
        let mut issue_map = BTreeMap::<String, IssueItem>::new();
        for issue in &base_issues {
            let id = text(issue, "id");
            if id.is_empty() {
                continue;
            }
            issue_map.insert(
                id.clone(),
                IssueItem {
                    id,
                    desc: text(issue, "desc"),
                    base: true,
                },
            );
        }
        // 导入基线里的问题项 ID。
        let base_issue_ids: BTreeSet<String> = issue_map.keys().cloned().collect();
        for (id, (_, desc, deleted)) in &issue_overlays {
            if let Some(item) = issue_map.get_mut(id) {
                if *deleted {
                    issue_map.remove(id);
                    continue;
                }
                if !desc.is_empty() {
                    item.desc = desc.clone();
                }
            }
        }
        // 同异常项：基线项以覆盖表为准，新增表的旧记录不盖回修改、不复活已删除项。
        let shadowed_issue_extras: BTreeSet<&String> = issues_extra
            .iter()
            .filter(|(id, ..)| base_issue_ids.contains(id) && issue_overlays.contains_key(id))
            .map(|(id, ..)| id)
            .collect();
        for (id, visit_id, desc) in &issues_extra {
            if shadowed_issue_extras.contains(id) {
                continue;
            }
            issue_map.insert(
                id.clone(),
                IssueItem {
                    id: id.clone(),
                    desc: desc.clone(),
                    base: false,
                },
            );
            let _ = visit_id;
        }
        let mut issues_of_visit = BTreeMap::<String, Vec<IssueItem>>::new();
        for issue in &base_issues {
            let id = text(issue, "id");
            if let Some(item) = issue_map.get(&id) {
                issues_of_visit
                    .entry(text(issue, "visit_id"))
                    .or_default()
                    .push(item.clone());
            }
        }
        for (id, visit_id, _) in &issues_extra {
            if shadowed_issue_extras.contains(id) {
                continue;
            }
            if let Some(item) = issue_map.get(id) {
                issues_of_visit
                    .entry(visit_id.clone())
                    .or_default()
                    .push(item.clone());
            }
        }

        let mut visit_rows = Vec::new();
        let mut visit_backfill: Vec<(String, String, String)> = Vec::new();
        for visit in &visits {
            let id = text(visit, "id");
            let raw_tid = text(visit, "tenant_id");
            let canonical_tid = tenant_alias.get(&raw_tid).cloned().unwrap_or(raw_tid);
            let (tenant_name, tproject, tkey) = tenant_lookup
                .get(&canonical_tid)
                .map(|(name, pid, _)| {
                    let pname = project_name(pid);
                    let pkey = project_key_of(pid);
                    (name.clone(), pname, pkey)
                })
                .unwrap_or_else(|| ("未命名单位".to_string(), String::new(), String::new()));
            let month = text(visit, "month");
            let photos = photos_by_owner
                .get(&(safe_name(&tkey), month.clone(), safe_name(&canonical_tid)))
                .copied()
                .unwrap_or(0);
            visit_rows.push(TenantVisitRow {
                id: id.clone(),
                custom: false,
                tenant_id: canonical_tid,
                tenant: tenant_name,
                project: tproject,
                project_key: tkey,
                month,
                date: text(visit, "date"),
                status: text(visit, "status"),
                advice: text(visit, "advice"),
                advice_src: text(visit, "advice_src"),
                issues: issues_of_visit.remove(&id).unwrap_or_default(),
                photos,
            });
        }
        for record in &visits_extra {
            let entry = &record.entry;
            let pkey = resolve_project_for_display(&record.project_id, &entry.project);
            if pkey != active_key {
                continue;
            }
            let tid = resolve_tenant_ref(&pkey, &record.tenant_id, &entry.tenant);
            if record.project_id != pkey || record.tenant_id != tid {
                visit_backfill.push((entry.id.clone(), pkey.clone(), tid.clone()));
            }
            let tenant_name = tenant_lookup
                .get(&tid)
                .map(|(name, _, _)| name.clone())
                .unwrap_or_else(|| entry.tenant.clone());
            let pname = project_name(&pkey);
            let photos = photos_by_owner
                .get(&(safe_name(&pkey), entry.month.clone(), safe_name(&tid)))
                .copied()
                .unwrap_or(0);
            visit_rows.push(TenantVisitRow {
                id: entry.id.clone(),
                custom: true,
                tenant_id: tid,
                tenant: tenant_name,
                project: pname,
                project_key: pkey,
                month: entry.month.clone(),
                date: entry.date.clone(),
                status: entry.status.clone(),
                advice: entry.advice.clone(),
                advice_src: String::new(),
                issues: issues_of_visit.remove(&entry.id).unwrap_or_default(),
                photos,
            });
        }
        for row in &mut visit_rows {
            if let Some((date, status, advice, advice_src)) = visit_edits.get(&row.id) {
                // 保存过编辑就以编辑值为准；空日期代表用户主动清空，不能退回基线旧值（与巡检编辑一致）。
                row.date = date.clone();
                row.status = status.clone();
                row.advice = advice.clone();
                // 建议来源为空只出现在旧版本写下的记录里（当时还没有这一列），保留基线值。
                if !advice_src.is_empty() {
                    row.advice_src = advice_src.clone();
                }
            }
        }
        visit_rows.sort_by(|a, b| {
            sort_date_key(&b.date, &b.month)
                .cmp(&sort_date_key(&a.date, &a.month))
                .then_with(|| crate::sort::natural_cmp(&a.tenant, &b.tenant))
        });

        // ---------- 台账（实时派生 + 手工 + 人工字段） ----------
        let override_map = imported_overrides.as_object().cloned().unwrap_or_default();
        let mut ledger_rows = Vec::new();
        let merged = |key: &str| -> (String, String, String) {
            if let Some(local) = local_map.get(key) {
                (local.remark.clone(), local.repairer.clone(), local.close_date.clone())
            } else if let Some(o) = override_map.get(key) {
                (text(o, "remark"), text(o, "repairer"), text(o, "close_date"))
            } else {
                (String::new(), String::new(), String::new())
            }
        };
        for row in &inspection_rows {
            for system in &row.systems {
                for finding in &system.findings {
                    let key = format!("anomaly:{}", finding.id);
                    let (remark, repairer, close_date) = merged(&key);
                    ledger_rows.push(LedgerRow {
                        source_key: key.clone(),
                        source_kind: LedgerSource::Fire,
                        source_ref: row.id.clone(),
                        building: row.building.clone(),
                        month: row.month.clone(),
                        system: system.name.clone(),
                        desc: finding.desc.clone(),
                        found_date: row.date.clone(),
                        remark,
                        repairer,
                        close_date,
                        source_deleted: deleted_sources.contains(&key),
                    });
                }
            }
        }
        for row in &visit_rows {
            for issue in &row.issues {
                let key = format!("tenant_issue:{}", issue.id);
                let (remark, repairer, close_date) = merged(&key);
                ledger_rows.push(LedgerRow {
                    source_key: key.clone(),
                    source_kind: LedgerSource::Tenant,
                    source_ref: row.id.clone(),
                    building: row.tenant.clone(),
                    month: row.month.clone(),
                    system: String::new(),
                    desc: issue.desc.clone(),
                    found_date: row.date.clone(),
                    remark,
                    repairer,
                    close_date,
                    source_deleted: deleted_sources.contains(&key),
                });
            }
        }
        // 已删巡检/走访或单条已删异常/问题：保留为「源已删除」台账行（可追溯，不丢历史与人工字段）。
        {
            let mut existing_keys: BTreeSet<String> = ledger_rows.iter().map(|r| r.source_key.clone()).collect();
            // 基线巡检 id -> (项目 key, 楼栋名, 月份, 日期)（inspection_extra 里没有基线巡检行，需从这里补）。
            let mut base_ins_meta: BTreeMap<String, (String, String, String, String)> = BTreeMap::new();
            for ins in &inspections {
                let id = text(ins, "id");
                if id.is_empty() {
                    continue;
                }
                let raw_bid = text(ins, "building_id");
                let bid = building_alias.get(&raw_bid).cloned().unwrap_or(raw_bid);
                let (bname, pid) = building_lookup
                    .get(&bid)
                    .map(|(n, p, _)| (n.clone(), p.clone()))
                    .unwrap_or_default();
                base_ins_meta.insert(id, (project_key_of(&pid), bname, text(ins, "month"), text(ins, "date")));
            }
            for (fid, iid, system, desc, proj, building, month, date) in &deleted_findings {
                let origin = base_finding_origin.get(fid);
                let parent = base_ins_meta.get(iid).or_else(|| {
                    origin.and_then(|(oi, _, _)| base_ins_meta.get(oi))
                });
                let pkey = if !proj.is_empty() {
                    canonical_project_of(proj)
                } else if let Some((pk, ..)) = parent {
                    pk.clone()
                } else {
                    active_key.clone()
                };
                if pkey != active_key { continue; }
                let key = format!("anomaly:{fid}");
                if !existing_keys.insert(key.clone()) { continue; }
                let building = if !building.is_empty() {
                    building.clone()
                } else {
                    parent.map(|(_, b, ..)| b.clone()).unwrap_or_default()
                };
                let month = if !month.is_empty() {
                    month.clone()
                } else {
                    parent.map(|(_, _, m, _)| m.clone()).unwrap_or_default()
                };
                let mut found_date = if !date.is_empty() {
                    date.clone()
                } else {
                    parent.map(|(_, _, _, d)| d.clone()).unwrap_or_default()
                };
                if let Some((d, _, _)) = inspection_edits.get(iid) {
                    found_date = d.clone();
                }
                let system = if !system.is_empty() {
                    system.clone()
                } else {
                    origin.map(|(_, s, _)| s.clone()).unwrap_or_default()
                };
                let desc = if !desc.is_empty() {
                    desc.clone()
                } else {
                    origin.map(|(_, _, d)| d.clone()).unwrap_or_default()
                };
                let source_ref = if !iid.is_empty() {
                    iid.clone()
                } else {
                    origin.map(|(oi, _, _)| oi.clone()).unwrap_or_default()
                };
                let (remark, repairer, close_date) = merged(&key);
                ledger_rows.push(LedgerRow {
                    source_key: key,
                    source_kind: LedgerSource::Fire,
                    source_ref,
                    building,
                    month,
                    system,
                    desc,
                    found_date,
                    remark, repairer, close_date,
                    source_deleted: true,
                });
            }
            // 基线走访 id -> (项目 key, 单位名, 月份, 日期)
            let mut base_visit_meta: BTreeMap<String, (String, String, String, String)> = BTreeMap::new();
            for v in &visits {
                let id = text(v, "id");
                if id.is_empty() {
                    continue;
                }
                let raw_tid = text(v, "tenant_id");
                let tid = tenant_alias.get(&raw_tid).cloned().unwrap_or(raw_tid);
                let tname = tenant_lookup
                    .get(&tid)
                    .map(|(n, _, _)| n.clone())
                    .unwrap_or_else(|| text(v, "tenant"));
                let pid = tenant_lookup
                    .get(&tid)
                    .map(|(_, p, _)| p.clone())
                    .unwrap_or_default();
                let pkey = if pid.is_empty() { active_key.clone() } else { project_key_of(&pid) };
                base_visit_meta.insert(id, (pkey, tname, text(v, "month"), text(v, "date")));
            }
            let base_issue_desc: BTreeMap<String, String> = base_issues
                .iter()
                .map(|v| (text(v, "id"), text(v, "desc")))
                .filter(|(k, _)| !k.is_empty())
                .collect();
            for (qid, vid, desc, proj, tenant, month, date) in &deleted_issues {
                let parent = base_visit_meta.get(vid);
                let pkey = if !proj.is_empty() {
                    canonical_project_of(proj)
                } else if let Some((pk, ..)) = parent {
                    pk.clone()
                } else {
                    active_key.clone()
                };
                if pkey != active_key { continue; }
                let key = format!("tenant_issue:{qid}");
                if !existing_keys.insert(key.clone()) { continue; }
                let tenant = if !tenant.is_empty() {
                    tenant.clone()
                } else {
                    parent.map(|(_, t, ..)| t.clone()).unwrap_or_default()
                };
                let month = if !month.is_empty() {
                    month.clone()
                } else {
                    parent.map(|(_, _, m, _)| m.clone()).unwrap_or_default()
                };
                let mut found_date = if !date.is_empty() {
                    date.clone()
                } else {
                    parent.map(|(_, _, _, d)| d.clone()).unwrap_or_default()
                };
                if let Some((d, _, _, _)) = visit_edits.get(vid) {
                    found_date = d.clone();
                }
                let desc = if !desc.is_empty() {
                    desc.clone()
                } else {
                    base_issue_desc.get(qid).cloned().unwrap_or_default()
                };
                let (remark, repairer, close_date) = merged(&key);
                ledger_rows.push(LedgerRow {
                    source_key: key,
                    source_kind: LedgerSource::Tenant,
                    source_ref: vid.clone(),
                    building: tenant,
                    month,
                    system: String::new(),
                    desc,
                    found_date,
                    remark, repairer, close_date,
                    source_deleted: true,
                });
            }
        }
        // 本机 SQLite 手工台账优先于同名导入基线手工行：本机对手工行（含基线来源行）做过编辑后，
        // 写入同 id 的 LedgerManual Op 覆盖行，重载视图时必须显示本机最新修改，不能被基线旧值盖回。
        let mut manual_backfill: Vec<(String, String)> = Vec::new();
        let mut manual_store_keys: BTreeSet<String> = BTreeSet::new();
        for record in &manual_store {
            let m = &record.entry;
            let resolved_pid = if !record.project_id.is_empty() {
                canonical_project_of(&record.project_id)
            } else if !m.project.is_empty() {
                resolve_project_for_display("", &m.project)
            } else {
                String::new()
            };
            if !resolved_pid.is_empty() && resolved_pid != active_key {
                continue;
            }
            if !resolved_pid.is_empty() && record.project_id != resolved_pid {
                manual_backfill.push((m.id.clone(), resolved_pid.clone()));
            }
            if manual_tombstones.contains(&m.id) {
                continue;
            }
            let key = format!("manual:{}", m.id);
            manual_store_keys.insert(key.clone());
            let (remark, repairer, close_date) = merged(&key);
            ledger_rows.push(LedgerRow {
                source_key: key.clone(),
                source_kind: LedgerSource::Manual,
                source_ref: m.id.clone(),
                building: m.building.clone(),
                month: m.month.clone(),
                system: m.system.clone(),
                desc: m.desc.clone(),
                found_date: m.found_date.clone(),
                remark,
                repairer,
                close_date,
                source_deleted: deleted_sources.contains(&key),
            });
        }
        for source in &manual_import {
            let src_proj = text(source, "project");
            if !src_proj.is_empty() && canonical_project_of(&src_proj) != active_key {
                continue;
            }
            let key = text(source, "source_key");
            if manual_store_keys.contains(&key) {
                continue;
            }
            if manual_tombstones.contains(key.strip_prefix("manual:").unwrap_or("")) {
                continue;
            }
            let (remark, repairer, close_date) = merged(&key);
            ledger_rows.push(LedgerRow {
                source_key: key.clone(),
                source_kind: LedgerSource::Manual,
                source_ref: key.strip_prefix("manual:").unwrap_or("").to_string(),
                building: text(source, "building"),
                month: text(source, "month"),
                system: text(source, "system"),
                desc: text(source, "desc"),
                found_date: text(source, "found_date"),
                remark,
                repairer,
                close_date,
                source_deleted: deleted_sources.contains(&key),
            });
        }
        ledger_rows.sort_by(|a, b| {
            date_key(&b.month)
                .cmp(&date_key(&a.month))
                .then_with(|| crate::sort::natural_cmp(&a.building, &b.building))
                .then_with(|| crate::sort::natural_cmp(&a.system, &b.system))
        });

        // 旧记录引用 ID 写回数据库，并刷新首次启用同步的初始 Op。
        // 签名身份加载失败（store_error 非空）或未启用签名时不做任何落库写回。
        let mut init_ops_done = prev_init_ops_done;
        if let Some(store) = store
            .as_mut()
            .filter(|s| store_error.is_none() && s.sync_enabled())
        {
            if !prev_init_ops_done {
                if !inspection_backfill.is_empty()
                    || !visit_backfill.is_empty()
                    || !manual_backfill.is_empty()
                {
                    if let Err(e) = store.backfill_identity_refs(
                        &inspection_backfill,
                        &visit_backfill,
                        &manual_backfill,
                    ) {
                        warnings.push(format!("旧记录身份引用回填失败：{e}"));
                    }
                }
                match store.ensure_initial_ops() {
                    Ok(_) => init_ops_done = true,
                    Err(e) => {
                        if store_error.is_none() {
                            store_error = Some(format!("初始化操作日志失败：{e}"));
                        }
                    }
                }
            }
            // 旧忽略名单按名称保存：解析成稳定 ID 后写回一次，改名后仍能对上。
            if ignored_needs_persist && !active_key.is_empty() {
                let mut by_month_b: BTreeMap<String, Vec<String>> = BTreeMap::new();
                let mut by_month_t: BTreeMap<String, Vec<String>> = BTreeMap::new();
                for (key, months) in &ignored {
                    let Some((kind, id)) = key.split_once('|') else { continue };
                    let target = if kind == "B" { &mut by_month_b } else { &mut by_month_t };
                    for month in months {
                        target.entry(month.clone()).or_default().push(id.to_string());
                    }
                }
                for list in by_month_b.values_mut().chain(by_month_t.values_mut()) {
                    list.sort_by(|a, b| crate::sort::natural_cmp(a, b));
                }
                let json_b = serde_json::to_string(&by_month_b).unwrap_or_default();
                let json_t = serde_json::to_string(&by_month_t).unwrap_or_default();
                if let Err(e) =
                    store.save_project_ignored_both(&active_key, &json_b, &json_t)
                {
                    warnings.push(format!("忽略名单稳定 ID 写回失败：{e}"));
                }
            }
        }

        // ---------- 隔离待确认 ----------
        let confirmed = match store.as_ref() {
            Some(store) => store_or_warn(
                store.all_quarantine_confirmed(),
                BTreeSet::new(),
                &mut warnings,
                "隔离确认记录",
            ),
            None => BTreeSet::new(),
        };
        let mut quarantine_rows = Vec::new();
        let mut q_seen: BTreeMap<String, usize> = BTreeMap::new();
        // 手工台账行按内容建索引：隔离行若已经作为手工台账存在，就不再重复列出。
        let manual_row_keys: BTreeSet<(&str, &str, &str, &str, &str)> = ledger_rows
            .iter()
            .filter(|r| r.source_kind == LedgerSource::Manual)
            .map(|r| {
                (
                    r.building.as_str(),
                    r.month.as_str(),
                    r.system.as_str(),
                    r.desc.as_str(),
                    r.found_date.as_str(),
                )
            })
            .collect();
        for item in &quarantine_raw {
            let raw_id = str_field(item, "id");
            let kind_raw = str_field(item, "kind");
            let project_raw = str_field(item, "project");
            let row = item.get("row").cloned().unwrap_or(Value::Null);
            // 老基线没有 id：用内容哈希兜底，绝不能用行号当主键。
            let base_id = if raw_id.is_empty() {
                itm_core::Id128::derive(
                    "quarantine",
                    &[&kind_raw, &project_raw, &row.to_string()],
                )
                .to_hex()
            } else {
                raw_id
            };
            let seen = q_seen.entry(base_id.clone()).or_insert(0);
            *seen += 1;
            let id = if *seen == 1 { base_id } else { format!("{base_id}-{seen}") };
            let q = QuarantineRow {
                id,
                project: project_raw,
                kind: kind_raw,
                reason: str_field(item, "reason"),
                building: text(&row, "楼宇名称"),
                month: text(&row, "来源月份"),
                system: text(&row, "来源系统"),
                desc: text(&row, "问题描述"),
                found_date: text(&row, "发现日期"),
                remark: text(&row, "备注"),
                repairer: text(&row, "维修人员"),
                close_date: text(&row, "销号日期"),
                source: text(&row, "来源"),
            };
            if !q.project.is_empty() && canonical_project_of(&q.project) != active_key {
                continue;
            }
            if confirmed.contains(&q.id) {
                continue;
            }
            if manual_row_keys.contains(&(
                q.building.as_str(),
                q.month.as_str(),
                q.system.as_str(),
                q.desc.as_str(),
                q.found_date.as_str(),
            )) {
                continue;
            }
            quarantine_rows.push(q);
        }

        // ---------- 统计 ----------
        let mut tenant_names: Vec<String> = tenants.values().map(|(n, _)| n.clone()).collect();
        tenant_names.sort_by(|a, b| crate::sort::natural_cmp(a, b));
        if let Some(order) = tenant_order.get(&active_key) {
            let mut rank: BTreeMap<&str, usize> = BTreeMap::new();
            for (index, id) in order.iter().enumerate() {
                rank.entry(id.as_str()).or_insert(index);
            }
            let id_of: BTreeMap<&str, &str> = tenants
                .iter()
                .map(|(id, (name, _))| (name.as_str(), id.as_str()))
                .collect();
            tenant_names.sort_by(|a, b| {
                let ra = id_of.get(a.as_str()).and_then(|id| rank.get(*id));
                let rb = id_of.get(b.as_str()).and_then(|id| rank.get(*id));
                match (ra, rb) {
                    (Some(x), Some(y)) => x.cmp(y),
                    // 排序表里没有的新单位排在已排好的之后，按名称自然序。
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => crate::sort::natural_cmp(a, b),
                }
            });
        }
        let tenant_ids: BTreeMap<String, String> = tenants
            .iter()
            .map(|(id, (name, _))| (name.clone(), id.clone()))
            .collect();
        let stats = Stats {
            projects: projects_list.len(),
            buildings: building_rows.len(),
            inspections: inspection_rows.len(),
            findings: inspection_rows.iter().map(|r| r.finding_count()).sum(),
            tenants: tenant_names.len(),
            ledger: ledger_rows.len(),
            quarantine: quarantine_rows.len(),
            photos: photo_count,
            photo_bytes,
        };
        let conflicts = match store.as_ref() {
            Some(store) => store_or_warn(store.conflicts(), Vec::new(), &mut warnings, "冲突收件箱"),
            None => Vec::new(),
        };

        Ok(Self {
            dir: dir.to_path_buf(),
            project_name: first_project_name,
            project_key: first_project_key,
            projects: projects_list,
            deleted_projects: deleted_list,
            maint_people_full: active_meta.2.clone(),
            photos_root,
            error: None,
            warnings,
            store,
            store_error,
            stats,
            inspections: inspection_rows,
            buildings: building_rows,
            visits: visit_rows,
            ledger: ledger_rows,
            quarantine_rows,
            conflicts,
            staff: project_staff,
            problem_library,
            note_library,
            building_systems,
            tenant_names,
            tenant_ids,
            maint_unit: active_meta.1.clone(),
            maint_people: active_meta.2.clone(),
            tech_lead: active_meta.3.clone(),
            ignored,
            building_projects,
            tenant_projects,
            deleted_sources,
            init_ops_done,
        })
    }

    pub fn building_id_by_name(&self, name: &str) -> Option<String> {
        self.buildings
            .iter()
            .find(|b| b.name == name)
            .map(|b| b.id.clone())
    }

    pub fn tenant_id_by_name(&self, name: &str) -> Option<String> {
        self.tenant_ids.get(name).cloned()
    }

    pub fn systems_for_building(&self, name: &str) -> Vec<String> {
        self.building_id_by_name(name)
            .and_then(|id| self.building_systems.get(&id).cloned())
            .unwrap_or_default()
    }

    /// 按稳定 ID 判断某主体在指定月份是否被忽略。
    pub fn ignored_contains_id(&self, month: &str, id: &str, building: bool) -> bool {
        let key = format!("{}|{}", if building { "B" } else { "T" }, id);
        self.ignored.get(&key).is_some_and(|months| months.contains(month))
    }

    /// 兼容按名称判断：名称只用于现场查找稳定 ID。
    pub fn ignored_contains(&self, month: &str, name: &str, building: bool) -> bool {
        let id = if building {
            self.building_id_by_name(name)
        } else {
            self.tenant_id_by_name(name)
        };
        let key = match id {
            Some(id) => format!("{}|{}", if building { "B" } else { "T" }, id),
            None => format!("{}|{}", if building { "B" } else { "T" }, name),
        };
        self.ignored.get(&key).is_some_and(|months| months.contains(month))
    }

    pub fn set_ignored(&mut self, building: bool, name: &str, month: &str, ignored: bool) {
        let id = if building {
            self.building_id_by_name(name)
        } else {
            self.tenant_id_by_name(name)
        }
        .unwrap_or_else(|| name.to_string());
        let key = format!("{}|{}", if building { "B" } else { "T" }, id);
        let entry = self.ignored.entry(key).or_default();
        if ignored {
            entry.insert(month.to_string());
        } else {
            entry.remove(month);
        }
    }

    /// 业务写库前统一检查：数据库未打开走原错误；库已打开但同步签名身份异常/未启用签名时拒绝落库，
    /// 防止静默走无签名投影覆盖（不写 op_log、不参与合并与冲突记录）。
    /// 除 Dataset 自身写方法外，也供 adapter 中直接调用底层 Store 原子事务方法的业务写入口在写库前统一调用。
    pub fn ensure_store_writable(&self) -> Result<(), String> {
        let Some(store) = self.store.as_ref() else {
            return Err(store_closed_error(&self.store_error));
        };
        if self.store_error.is_some() || !store.sync_enabled() {
            let detail = self.store_error.as_deref().unwrap_or("本机签名器未启用");
            return Err(format!(
                "本机数据保护：同步身份文件异常，本次修改未写入。请备份数据目录并检查 data/sync/identity.bin（{detail}）"
            ));
        }
        Ok(())
    }

    /// 把当前忽略名单写成旧版 JSON 结构（月份 → 名单）并落库（签名 Op）。
    pub fn persist_ignored(&mut self) -> Result<(), String> {
        let mut by_month_b: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut by_month_t: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (key, months) in &self.ignored {
            let Some((kind, name)) = key.split_once('|') else { continue };
            let target = if kind == "B" { &mut by_month_b } else { &mut by_month_t };
            for m in months {
                target.entry(m.clone()).or_default().push(name.to_string());
            }
        }
        for list in by_month_b.values_mut().chain(by_month_t.values_mut()) {
            list.sort_by(|a, b| crate::sort::natural_cmp(a, b));
        }
        let json_b = serde_json::to_string(&by_month_b).map_err(|e| e.to_string())?;
        let json_t = serde_json::to_string(&by_month_t).map_err(|e| e.to_string())?;
        self.ensure_store_writable()?;
        let Some(store) = self.store.as_mut() else {
            return Err(store_closed_error(&self.store_error));
        };
        store.save_project_ignored_both(&self.project_key, &json_b, &json_t)?;
        bump_rev();
        Ok(())
    }

    /// 校验项目名称：去首尾空白、非空、不超过 100 个字符（新建与改名共用同一规则）。
    fn check_project_name(name: &str) -> Result<String, String> {
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err("项目名称不能为空".to_string());
        }
        if name.chars().count() > 100 {
            return Err("项目名称不能超过 100 个字符".to_string());
        }
        Ok(name)
    }

    /// 项目名称查重：含回收站里的软删除项目，避免恢复后出现两个同名项目。
    /// `self_key` 是正在改名的项目自己的 key（新建项目传 None）。
    fn ensure_project_name_unique(&self, name: &str, self_key: Option<&str>) -> Result<(), String> {
        if self
            .projects
            .iter()
            .any(|(k, n)| Some(k.as_str()) != self_key && n == name)
        {
            return Err("已存在同名项目".to_string());
        }
        if self
            .deleted_projects
            .iter()
            .any(|(k, n)| Some(k.as_str()) != self_key && n == name)
        {
            return Err("回收站中已有同名项目，请换一个名称（也可到「备份与恢复 → 回收站」恢复或永久删除它）".to_string());
        }
        Ok(())
    }

    /// 保存当前项目信息（名称/维保单位/维保人员/负责人/整改人名单）。
    pub fn save_project_info(
        &mut self,
        name: &str,
        maint_unit: &str,
        maint_people: &str,
        tech_lead: &str,
        staff: &str,
    ) -> Result<(), String> {
        let name = Self::check_project_name(name)?;
        self.ensure_project_name_unique(&name, Some(&self.project_key))?;
        {
            self.ensure_store_writable()?;
            let Some(store) = self.store.as_mut() else {
                return Err(store_closed_error(&self.store_error));
            };
            store.save_project_meta(
                &self.project_key,
                &name,
                maint_unit,
                maint_people,
                tech_lead,
                staff,
            )?;
        }
        self.project_name = name.clone();
        self.maint_unit = maint_unit.to_string();
        self.maint_people = maint_people.to_string();
        self.maint_people_full = maint_people.to_string();
        self.tech_lead = tech_lead.to_string();
        self.staff = split_names(staff);
        if let Some(p) = self.projects.iter_mut().find(|(k, _)| k == &self.project_key) {
            p.1 = name.clone();
        }
        // 项目名在楼栋/巡检/走访行里只是冗余的显示字段：一并换成新名，界面不必重载数据。
        for row in &mut self.buildings {
            row.project = name.clone();
        }
        for meta in self
            .building_projects
            .values_mut()
            .chain(self.tenant_projects.values_mut())
        {
            meta.0 = name.clone();
        }
        for row in &mut self.inspections {
            if row.project_key == self.project_key {
                row.project = name.clone();
            }
        }
        for row in &mut self.visits {
            if row.project_key == self.project_key {
                row.project = name.clone();
            }
        }
        bump_rev();
        Ok(())
    }

    /// 新建项目（空项目：无楼栋/单位/记录），返回新项目 key。
    pub fn create_project(&mut self, name: &str) -> Result<String, String> {
        let name = Self::check_project_name(name)?;
        self.ensure_project_name_unique(&name, None)?;
        let key = itm_store::new_entity_id();
        {
            self.ensure_store_writable()?;
            let Some(store) = self.store.as_mut() else {
                return Err(store_closed_error(&self.store_error));
            };
            store.save_project_meta(&key, &name, "", "", "", "")?;
        }
        self.projects.push((key.clone(), name));
        self.projects
            .sort_by(|a, b| crate::sort::natural_cmp(&a.1, &b.1));
        bump_rev();
        Ok(key)
    }

    /// 删除项目（软删除：标记 deleted，可在回收站恢复）。
    pub fn delete_project(&mut self, key: &str) -> Result<(), String> {
        // 先确认目标真的存在：对不存在的 key 写墓碑会留下「看不见却占着名字」的幽灵项目。
        let Some(index) = self.projects.iter().position(|(k, _)| k == key) else {
            if self.deleted_projects.iter().any(|(k, _)| k == key) {
                return Err("该项目已在回收站中".to_string());
            }
            return Err("找不到要删除的项目".to_string());
        };
        if self.projects.len() <= 1 {
            return Err("至少保留一个项目".to_string());
        }
        {
            self.ensure_store_writable()?;
            let Some(store) = self.store.as_mut() else {
                return Err(store_closed_error(&self.store_error));
            };
            store.set_project_deleted(key, true)?;
        }
        let (_, name) = self.projects.remove(index);
        self.deleted_projects.push((key.to_string(), name));
        self.deleted_projects
            .sort_by(|a, b| crate::sort::natural_cmp(&a.1, &b.1));
        self.stats.projects = self.projects.len();
        bump_rev();
        Ok(())
    }

    /// 新增或编辑楼栋（含系统配置、改名）；同一楼栋 ID 不随名称变化。
    pub fn save_building_edit(
        &mut self,
        editing: Option<&str>,
        name: &str,
        systems: Vec<String>,
    ) -> Result<(), String> {
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err("楼栋名称不能为空".to_string());
        }
        if name.chars().count() > 100 {
            return Err("楼栋名称不能超过 100 个字符".to_string());
        }
        let project_key = self.project_key.clone();
        if let Some(old) = editing {
            let Some((id, old_name)) = self
                .buildings
                .iter()
                .find(|b| b.name == old)
                .map(|b| (b.id.clone(), b.name.clone()))
            else {
                return Err("找不到要修改的楼栋".to_string());
            };
            if self.buildings.iter().any(|b| b.id != id && b.name == name) {
                return Err("已存在同名楼栋".to_string());
            }
            {
                self.ensure_store_writable()?;
                let Some(store) = self.store.as_mut() else {
                    return Err(store_closed_error(&self.store_error));
                };
                store.save_building_entity(&id, &project_key, &name, &systems, false)?;
            }
            if let Some(row) = self.buildings.iter_mut().find(|b| b.id == id) {
                row.name = name.clone();
                row.systems = systems.clone();
            }
            self.building_systems.insert(id.clone(), systems);
            self.building_projects.remove(&old_name);
            self.building_projects
                .insert(name.clone(), (self.project_name.clone(), project_key));
            for row in &mut self.inspections {
                if row.building_id == id {
                    row.building = name.clone();
                }
            }
            for row in &mut self.ledger {
                if row.source_kind == LedgerSource::Fire && row.building == old_name {
                    row.building = name.clone();
                }
            }
            self.buildings
                .sort_by(|a, b| crate::sort::natural_cmp(&a.name, &b.name));
        } else {
            if self.buildings.iter().any(|b| b.name == name) {
                return Err("已存在同名楼栋".to_string());
            }
            let id = itm_store::new_entity_id();
            {
                self.ensure_store_writable()?;
                let Some(store) = self.store.as_mut() else {
                    return Err(store_closed_error(&self.store_error));
                };
                store.save_building_entity(&id, &project_key, &name, &systems, false)?;
            }
            self.building_systems.insert(id.clone(), systems.clone());
            self.building_projects
                .insert(name.clone(), (self.project_name.clone(), project_key));
            self.buildings.push(BuildingRow {
                id,
                name: name.clone(),
                project: self.project_name.clone(),
                systems,
                findings: 0,
                photos: 0,
            });
            self.buildings
                .sort_by(|a, b| crate::sort::natural_cmp(&a.name, &b.name));
        }
        self.stats.buildings = self.buildings.len();
        bump_rev();
        Ok(())
    }

    /// 新增或更新楼栋（同名视为更新系统配置）。
    pub fn save_building(&mut self, name: &str, systems: Vec<String>) -> Result<(), String> {
        let editing = self
            .buildings
            .iter()
            .find(|b| b.name == name)
            .map(|b| b.name.clone());
        self.save_building_edit(editing.as_deref(), name, systems)
    }

    /// 删除楼栋（历史记录保留，只从名册移除；按稳定 ID 打墓碑）。
    pub fn delete_building(&mut self, name: &str) -> Result<(), String> {
        let Some((id, systems)) = self
            .buildings
            .iter()
            .find(|b| b.name == name)
            .map(|b| (b.id.clone(), b.systems.clone()))
        else {
            return Err("找不到要删除的楼栋".to_string());
        };
        let project_key = self.project_key.clone();
        {
            self.ensure_store_writable()?;
            let Some(store) = self.store.as_mut() else {
                return Err(store_closed_error(&self.store_error));
            };
            store.save_building_entity(&id, &project_key, name, &systems, true)?;
        }
        self.buildings.retain(|b| b.id != id);
        self.building_systems.remove(&id);
        self.building_projects.remove(name);
        self.stats.buildings = self.buildings.len();
        bump_rev();
        Ok(())
    }

    /// 新增承租单位。
    pub fn save_tenant(&mut self, name: &str) -> Result<(), String> {
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err("承租单位名称不能为空".to_string());
        }
        if name.chars().count() > 100 {
            return Err("承租单位名称不能超过 100 个字符".to_string());
        }
        if self.tenant_names.iter().any(|n| n == &name) {
            return Err("该承租单位已存在".to_string());
        }
        let project_key = self.project_key.clone();
        let id = itm_store::new_entity_id();
        {
            self.ensure_store_writable()?;
            let Some(store) = self.store.as_mut() else {
                return Err(store_closed_error(&self.store_error));
            };
            store.save_tenant_entity(&id, &project_key, &name, false)?;
        }
        self.tenant_ids.insert(name.clone(), id);
        self.tenant_projects
            .insert(name.clone(), (self.project_name.clone(), project_key));
        self.tenant_names.push(name);
        self.stats.tenants = self.tenant_names.len();
        bump_rev();
        Ok(())
    }

    /// 按名称查找承租单位稳定 ID；名册外的新单位先登记实体再返回，
    /// 保证新增走访不会凭空造出没有实体的孤儿身份。
    pub fn ensure_tenant(&mut self, name: &str) -> Result<String, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("承租单位不能为空".to_string());
        }
        if let Some(id) = self.tenant_id_by_name(name) {
            return Ok(id);
        }
        if name.chars().count() > 100 {
            return Err("承租单位名称不能超过 100 个字符".to_string());
        }
        let project_key = self.project_key.clone();
        let id = itm_store::new_entity_id();
        self.ensure_store_writable()?;
        let Some(store) = self.store.as_mut() else {
            return Err(store_closed_error(&self.store_error));
        };
        store.save_tenant_entity(&id, &project_key, name, false)?;
        self.tenant_ids.insert(name.to_string(), id.clone());
        self.tenant_projects
            .insert(name.to_string(), (self.project_name.clone(), project_key));
        self.tenant_names.push(name.to_string());
        self.stats.tenants = self.tenant_names.len();
        bump_rev();
        Ok(id)
    }

    /// 承租单位改名：保持稳定 ID，历史走访/台账自动跟随新名称。
    pub fn rename_tenant(&mut self, old: &str, new: &str) -> Result<(), String> {
        let new = new.trim().to_string();
        if new.is_empty() {
            return Err("承租单位名称不能为空".to_string());
        }
        if new.chars().count() > 100 {
            return Err("承租单位名称不能超过 100 个字符".to_string());
        }
        let Some(id) = self.tenant_ids.get(old).cloned() else {
            return Err("找不到要改名的承租单位".to_string());
        };
        if self
            .tenant_names
            .iter()
            .any(|n| n != old && n == &new)
        {
            return Err("该承租单位已存在".to_string());
        }
        let project_key = self.project_key.clone();
        {
            self.ensure_store_writable()?;
            let Some(store) = self.store.as_mut() else {
                return Err(store_closed_error(&self.store_error));
            };
            store.save_tenant_entity(&id, &project_key, &new, false)?;
        }
        self.tenant_ids.remove(old);
        self.tenant_ids.insert(new.clone(), id.clone());
        // 保持改名前的显示位置（自定义排序靠 ID，不靠名称）。
        // 只替换这一条旧名：同步后可能出现同名单位，按名称整批删会把别人的名册项一起抹掉。
        match self.tenant_names.iter().position(|n| n == old) {
            Some(index) => {
                self.tenant_names.remove(index);
                self.tenant_names.insert(index, new.clone());
            }
            None => self.tenant_names.push(new.clone()),
        }
        let meta = self
            .tenant_projects
            .remove(old)
            .unwrap_or_else(|| (self.project_name.clone(), project_key));
        self.tenant_projects.insert(new.clone(), meta);
        for row in &mut self.visits {
            if row.tenant_id == id {
                row.tenant = new.clone();
            }
        }
        for row in &mut self.ledger {
            if row.source_kind == LedgerSource::Tenant && row.building == old {
                row.building = new.clone();
            }
        }
        bump_rev();
        Ok(())
    }

    /// 保存承租单位自定义显示顺序（界面已排好的名称列表）。
    pub fn save_tenant_order(&mut self, names: Vec<String>) -> Result<(), String> {
        let project_key = self.project_key.clone();
        let order: Vec<String> = names
            .iter()
            .filter_map(|name| self.tenant_ids.get(name).cloned())
            .collect();
        self.ensure_store_writable()?;
        let Some(store) = self.store.as_mut() else {
            return Err(store_closed_error(&self.store_error));
        };
        store.save_tenant_order(&project_key, &order.join("\n"))?;
        self.tenant_names = names;
        bump_rev();
        Ok(())
    }

    /// 删除承租单位（历史记录保留）。
    pub fn delete_tenant(&mut self, name: &str) -> Result<(), String> {
        let Some(id) = self.tenant_ids.get(name).cloned() else {
            return Err("找不到要删除的承租单位".to_string());
        };
        let project_key = self.project_key.clone();
        {
            self.ensure_store_writable()?;
            let Some(store) = self.store.as_mut() else {
                return Err(store_closed_error(&self.store_error));
            };
            store.save_tenant_entity(&id, &project_key, name, true)?;
        }
        self.tenant_ids.remove(name);
        // 只摘掉一条同名名册项：同步后可能有同名单位，不能按名称全部删掉。
        if let Some(index) = self.tenant_names.iter().position(|n| n == name) {
            self.tenant_names.remove(index);
        }
        self.tenant_projects.remove(name);
        self.stats.tenants = self.tenant_names.len();
        bump_rev();
        Ok(())
    }

    /// 保存高频短语库（短语 + 建议），整表替换。
    pub fn save_problem_library(&mut self, items: Vec<(String, String)>) -> Result<(), String> {
        self.ensure_store_writable()?;
        let Some(store) = self.store.as_mut() else {
            return Err(store_closed_error(&self.store_error));
        };
        store.library_replace("problem", &items)?;
        self.problem_library = items;
        bump_rev();
        Ok(())
    }

    /// 保存备注常用语库。
    pub fn save_note_library(&mut self, notes: Vec<String>) -> Result<(), String> {
        let items: Vec<(String, String)> =
            notes.into_iter().map(|n| (n, String::new())).collect();
        self.ensure_store_writable()?;
        let Some(store) = self.store.as_mut() else {
            return Err(store_closed_error(&self.store_error));
        };
        store.library_replace("note", &items)?;
        self.note_library = items.into_iter().map(|(n, _)| n).collect();
        bump_rev();
        Ok(())
    }

    /// 恢复内置短语库：删掉本机覆盖，重新读取导入基线。
    pub fn reset_problem_library(&mut self) -> Result<(), String> {
        // 数据库没打开就不能「恢复」：只改内存不落库的话，重启后本机覆盖又会回来。
        self.ensure_store_writable()?;
        let Some(store) = self.store.as_mut() else {
            return Err(store_closed_error(&self.store_error));
        };
        let mut warnings = Vec::new();
        let rows = read_ndjson(&self.dir.join("problem_library.ndjson"), &mut warnings)?;
        let items: Vec<(String, String)> = rows
            .iter()
            .map(|v| (text(v, "phrase"), text(v, "advice")))
            .filter(|(phrase, _)| !phrase.trim().is_empty())
            .collect();
        store.library_reset("problem")?;
        self.problem_library = items;
        bump_rev();
        Ok(())
    }

    /// 恢复内置备注常用语库。
    pub fn reset_note_library(&mut self) -> Result<(), String> {
        self.ensure_store_writable()?;
        let Some(store) = self.store.as_mut() else {
            return Err(store_closed_error(&self.store_error));
        };
        let mut warnings = Vec::new();
        let rows = read_ndjson(&self.dir.join("note_library.ndjson"), &mut warnings)?;
        let notes: Vec<String> = rows
            .iter()
            .map(|v| text(v, "text"))
            .filter(|t| !t.trim().is_empty())
            .collect();
        store.library_reset("note")?;
        self.note_library = notes;
        bump_rev();
        Ok(())
    }

    /// 整改人名单里没有的新名字，自动加入项目人员库。
    pub fn ensure_staff(&mut self, name: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() || self.staff.iter().any(|n| n == name) {
            return Ok(());
        }
        // 先落库再改内存（红线 1）：库写失败时内存名单保持原样。
        let mut staff = self.staff.clone();
        staff.push(name.to_string());
        let joined = staff.join(" ");
        self.ensure_store_writable()?;
        let Some(store) = self.store.as_mut() else {
            return Err(store_closed_error(&self.store_error));
        };
        store.save_project_meta(
            &self.project_key,
            &self.project_name,
            &self.maint_unit,
            &self.maint_people,
            &self.tech_lead,
            &joined,
        )?;
        self.staff = staff;
        bump_rev();
        Ok(())
    }

    /// 台账里手动填的新备注，自动收进「备注常用语」库。
    pub fn ensure_note(&mut self, note: &str) -> Result<(), String> {
        self.ensure_store_writable()?;
        let note = note.trim();
        if note.is_empty() || self.note_library.iter().any(|n| n == note) {
            return Ok(());
        }
        let mut notes = self.note_library.clone();
        notes.push(note.to_string());
        self.save_note_library(notes)
    }

    /// 批量销号：只更新填写的字段；空字段保留原值。
    pub fn batch_close(
        &mut self,
        keys: &[String],
        close_date: &str,
        repairer: &str,
    ) -> Result<usize, String> {
        self.ensure_store_writable()?;
        let close_date = close_date.trim();
        let repairer = repairer.trim();
        // 先全量校验并算好每条的新值，确认没有冲突后再一次性落库（预建索引避免 keys × 全表 O(N²) 查找）。
        let row_idx: std::collections::HashMap<String, usize> = self.ledger.iter().enumerate()
            .map(|(i, r)| (r.source_key.clone(), i)).collect();
        let mut updates: Vec<(String, itm_store::LedgerEdit)> = Vec::new();
        for key in keys {
            let Some(row) = row_idx.get(key.as_str()).and_then(|i| self.ledger.get(*i)) else {
                continue;
            };
            if !close_date.is_empty()
                && !row.found_date.is_empty()
                && date_key(close_date) < date_key(&row.found_date)
            {
                return Err(format!(
                    "{} 的销号日期不能早于发现日期 {}",
                    row.building, row.found_date
                ));
            }
            let new_date = if close_date.is_empty() {
                row.close_date.clone()
            } else {
                close_date.to_string()
            };
            let new_repairer = if repairer.is_empty() {
                row.repairer.clone()
            } else {
                repairer.to_string()
            };
            updates.push((
                key.clone(),
                itm_store::LedgerEdit {
                    remark: row.remark.clone(),
                    repairer: new_repairer,
                    close_date: new_date,
                },
            ));
        }
        if updates.is_empty() {
            return Ok(0);
        }
        self.ensure_store_writable()?;
        let Some(store) = self.store.as_mut() else {
            return Err(store_closed_error(&self.store_error));
        };
        store.save_ledger_edits_batch(&updates)?;
        for (key, edit) in &updates {
            if let Some(&i) = row_idx.get(key.as_str()) {
                let row = &mut self.ledger[i];
                row.remark = edit.remark.clone();
                row.repairer = edit.repairer.clone();
                row.close_date = edit.close_date.clone();
            }
        }
        bump_rev();
        Ok(updates.len())
    }

    /// 疑似自动化测试残留的项目（名称符合测试前缀规则）。
    pub fn suspect_projects(&self) -> Vec<(String, String)> {
        self.projects
            .iter()
            .filter(|(_, name)| is_test_project_name(name))
            .cloned()
            .collect()
    }

    pub fn project_for_building(&self, building: &str) -> (String, String) {
        self.building_projects
            .get(building)
            .cloned()
            .unwrap_or_else(|| (self.project_name.clone(), self.project_key.clone()))
    }

    pub fn project_for_tenant(&self, tenant: &str) -> (String, String) {
        self.tenant_projects
            .get(tenant)
            .cloned()
            .unwrap_or_else(|| (self.project_name.clone(), self.project_key.clone()))
    }

    /// 照片目录对应的项目级目录名：一律使用稳定项目 ID（旧目录在加载时已迁移）。
    pub fn photo_project_dir_name(&self, project_key: &str, _project_name: &str) -> String {
        safe_name(project_key)
    }

    /// 巡检记录对应的照片目录（`photos/<项目ID>/<月份>/<楼栋ID>`）。
    pub fn inspection_photo_dir(&self, row: &InspectionRow) -> PathBuf {
        self.photos_root
            .join(self.photo_project_dir_name(&row.project_key, &row.project))
            .join(safe_name(&row.month))
            .join(safe_name(&row.building_id))
    }

    /// 承租走访对应的照片目录（`photos/<项目ID>/<月份>/<单位ID>`）。
    pub fn tenant_photo_dir(&self, row: &TenantVisitRow) -> PathBuf {
        self.tenant_photo_dir_for(&row.project_key, &row.month, &row.tenant_id)
    }

    /// 按稳定 ID 直接构造楼栋实测照片目录（不要求实测记录已落库，照片可先传、记录后保存）。
    pub fn inspection_photo_dir_for(&self, project_key: &str, month: &str, building_id: &str) -> PathBuf {
        self.photos_root
            .join(self.photo_project_dir_name(project_key, project_key))
            .join(safe_name(month))
            .join(safe_name(building_id))
    }

    /// 按稳定 ID 直接构造承租走访照片目录（不要求检查记录已落库）。
    pub fn tenant_photo_dir_for(&self, project_key: &str, month: &str, tenant_id: &str) -> PathBuf {
        self.photos_root
            .join(self.photo_project_dir_name(project_key, project_key))
            .join(safe_name(month))
            .join(safe_name(tenant_id))
    }

    /// 记录照片删除墓碑（先落库再删文件，红线 1）。
    pub fn record_photo_tombstone(&mut self, hash: &str) -> Result<(), String> {
        self.ensure_store_writable()?;
        let Some(store) = self.store.as_mut() else {
            return Err(store_closed_error(&self.store_error));
        };
        store.tombstone_photo(hash)
    }

    /// 重新导入同一张照片时撤销墓碑；返回是否真的撤销过。
    pub fn revive_photo_if_tombstoned(&mut self, hash: &str) -> Result<bool, String> {
        if self.store.is_some() {
            self.ensure_store_writable()?;
        }
        let Some(store) = self.store.as_mut() else {
            return Ok(false);
        };
        if store.photo_tombstones()?.contains(hash) {
            store.revive_photo(hash)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// 给某个位置上的某张照片（按内容哈希）记删除墓碑；`rel` 是相对 photos 根目录、用 `/` 分隔的路径。
    pub fn record_photo_tombstone_at(&mut self, rel: &str, hash: &str) -> Result<(), String> {
        self.ensure_store_writable()?;
        let Some(store) = self.store.as_mut() else {
            return Err(store_closed_error(&self.store_error));
        };
        store.tombstone_photo_at(rel, hash)
    }

    /// 该位置上的这张照片若带删除墓碑（或内容命中不带路径的旧墓碑），撤销墓碑。返回是否撤销过。
    pub fn revive_photo_if_tombstoned_at(&mut self, rel: &str, hash: &str) -> Result<bool, String> {
        if self.store.is_some() {
            self.ensure_store_writable()?;
        }
        let Some(store) = self.store.as_mut() else {
            return Ok(false);
        };
        // 查询用的键按存储层同一规则归一；直接用主键索引点查，避免每传一张图都全表拉墓碑。
        let rel = rel.trim().replace('\\', "/").trim_start_matches('/').to_string();
        let hash = hash.trim().to_ascii_lowercase();
        if store.has_photo_tombstone("", &hash)? {
            store.revive_photo(&hash)?;
            return Ok(true);
        }
        if store.has_photo_tombstone(&rel, &hash)? {
            store.revive_photo_at(&rel, &hash)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// 仅增量刷新「手工来源」的台账行（重读手工表与三字段覆盖合并替换 manual 部分，非手工行保持原样不动）。
    /// 用于手工隐患新增/批量新增/删除后的毫秒级内存刷新，避免全量重载巡检/走访/重建全部投影。
    pub fn refresh_manual_rows(&mut self) -> Result<(), String> {
        self.ensure_store_writable()?;
        let mut manual_rows: Vec<LedgerRow> = Vec::new();
        {
            let Some(store) = self.store.as_ref() else {
                return Err(store_closed_error(&self.store_error));
            };
            let manual_store = store.all_manual_ledger_records()?;
            let manual_tombstones: BTreeSet<String> = store.all_manual_ledger_tombstones()?.into_iter().collect();
            let local_map = store.all_ledger_edits()?;
            let active_key = self.project_key.clone();
            let resolve_pk = |raw: &str| -> String {
                if raw.is_empty() { return String::new(); }
                self.projects.iter().find(|(k, n)| k == raw || n == raw)
                    .map(|(k, _)| k.clone())
                    .unwrap_or_else(|| raw.to_string())
            };
            let merged = |key: &str| -> (String, String, String) {
                local_map.get(key)
                    .map(|e| (e.remark.clone(), e.repairer.clone(), e.close_date.clone()))
                    .unwrap_or_default()
            };
            let mut manual_store_keys: BTreeSet<String> = BTreeSet::new();
            for record in &manual_store {
                let m = &record.entry;
                let resolved_pid = if !record.project_id.is_empty() {
                    resolve_pk(&record.project_id)
                } else if !m.project.is_empty() {
                    resolve_pk(&m.project)
                } else { String::new() };
                if !resolved_pid.is_empty() && resolved_pid != active_key { continue; }
                if manual_tombstones.contains(&m.id) { continue; }
                let key = format!("manual:{}", m.id);
                manual_store_keys.insert(key.clone());
                let (remark, repairer, close_date) = merged(&key);
                manual_rows.push(LedgerRow {
                    source_key: key.clone(),
                    source_kind: LedgerSource::Manual,
                    source_ref: m.id.clone(),
                    building: m.building.clone(),
                    month: m.month.clone(),
                    system: m.system.clone(),
                    desc: m.desc.clone(),
                    found_date: m.found_date.clone(),
                    remark, repairer, close_date,
                    source_deleted: self.deleted_sources.contains(&key),
                });
            }
            let source_file = self.dir.join("ledger_manual.ndjson");
            if source_file.is_file() {
                let manual_import: Vec<Value> = read_ndjson(&source_file, &mut Vec::new()).unwrap_or_default();
                for source in &manual_import {
                    let src_proj = text(source, "project");
                    if !src_proj.is_empty() && resolve_pk(&src_proj) != active_key { continue; }
                    let key = text(source, "source_key");
                    if manual_store_keys.contains(&key) { continue; }
                    if manual_tombstones.contains(key.strip_prefix("manual:").unwrap_or("")) { continue; }
                    let (remark, repairer, close_date) = merged(&key);
                    manual_rows.push(LedgerRow {
                        source_key: key.clone(),
                        source_kind: LedgerSource::Manual,
                        source_ref: key.strip_prefix("manual:").unwrap_or("").to_string(),
                        building: text(source, "building"),
                        month: text(source, "month"),
                        system: text(source, "system"),
                        desc: text(source, "desc"),
                        found_date: text(source, "found_date"),
                        remark, repairer, close_date,
                        source_deleted: self.deleted_sources.contains(&key),
                    });
                }
            }
        }
        let mut combined: Vec<LedgerRow> = self.ledger.iter()
            .filter(|r| r.source_kind != LedgerSource::Manual)
            .cloned()
            .collect();
        combined.extend(manual_rows);
        combined.sort_by(|a, b| {
            date_key(&b.month)
                .cmp(&date_key(&a.month))
                .then_with(|| crate::sort::natural_cmp(&a.building, &b.building))
                .then_with(|| crate::sort::natural_cmp(&a.system, &b.system))
        });
        self.stats.ledger = combined.len();
        self.ledger = combined;
        bump_rev();
        Ok(())
    }

    pub fn delete_manual_ledger(&mut self, source_key: &str) -> Result<(), String> {
        let Some(id) = source_key.strip_prefix("manual:") else {
            return Err("只有手工新增的台账行可以删除".to_string());
        };
        // 必须是当前台账里真实存在的行：对不存在的 key 写墓碑会留下幽灵记录。
        if !self
            .ledger
            .iter()
            .any(|r| r.source_key == source_key && r.source_kind == LedgerSource::Manual)
        {
            return Err("找不到要删除的手工台账".to_string());
        }
        self.ensure_store_writable()?;
        let Some(store) = self.store.as_mut() else {
            return Err(store_closed_error(&self.store_error));
        };
        store.delete_manual_ledger(id)?;
        self.ledger.retain(|r| r.source_key != source_key);
        self.stats.ledger = self.stats.ledger.saturating_sub(1);
        bump_rev();
        Ok(())
    }

    /// 批量删除手工台账：先整批校验目标存在且均为手工行，再单事务提交，最后一次性同步内存投影。
    pub fn delete_manual_ledger_batch(&mut self, source_keys: &[String]) -> Result<usize, String> {
        if source_keys.is_empty() {
            return Ok(0);
        }
        let mut key_set: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for sk in source_keys {
            key_set.insert(sk.as_str());
        }
        for sk in &key_set {
            if !sk.starts_with("manual:") {
                return Err("只有手工新增的台账行可以删除".to_string());
            }
            if !self.ledger.iter().any(|r| r.source_key == *sk && r.source_kind == LedgerSource::Manual) {
                return Err("找不到要删除的手工台账".to_string());
            }
        }
        self.ensure_store_writable()?;
        let ids: Vec<String> = key_set.iter().filter_map(|sk| sk.strip_prefix("manual:")).map(|s| s.to_string()).collect();
        {
            let Some(store) = self.store.as_mut() else {
                return Err(store_closed_error(&self.store_error));
            };
            store.delete_manual_ledger_batch_atomic(&ids)?;
        }
        self.ledger.retain(|r| !key_set.contains(r.source_key.as_str()));
        self.stats.ledger = self.ledger.len();
        bump_rev();
        Ok(ids.len())
    }

    pub fn delete_inspection(&mut self, inspection_id: &str) -> Result<(), String> {
        // 目标必须存在：对不存在的 id 写墓碑会留下幽灵记录，还会把统计数减错。
        let Some(row) = self.inspections.iter().find(|r| r.id == inspection_id) else {
            return Err("找不到要删除的巡检记录".to_string());
        };
        if !row.custom {
            return Err("只有新增巡检可以删除".to_string());
        }
        self.ensure_store_writable()?;
        let Some(store) = self.store.as_mut() else {
            return Err(store_closed_error(&self.store_error));
        };
        store.delete_inspection(inspection_id)?;
        let removed = row.finding_count();
        self.inspections.retain(|r| r.id != inspection_id);
        self.stats.inspections = self.stats.inspections.saturating_sub(1);
        self.stats.findings = self.stats.findings.saturating_sub(removed);
        bump_rev();
        Ok(())
    }

    pub fn delete_tenant_visit(&mut self, visit_id: &str) -> Result<(), String> {
        let Some(row) = self.visits.iter().find(|r| r.id == visit_id) else {
            return Err("找不到要删除的走访记录".to_string());
        };
        if !row.custom {
            return Err("只有新增走访可以删除".to_string());
        }
        self.ensure_store_writable()?;
        let Some(store) = self.store.as_mut() else {
            return Err(store_closed_error(&self.store_error));
        };
        store.delete_tenant_visit(visit_id)?;
        self.visits.retain(|r| r.id != visit_id);
        bump_rev();
        Ok(())
    }

    /// 按当前内存里的巡检/走访/手工行重建台账视图（保留已填的销号三字段）。
    pub fn rebuild_ledger(&mut self) {
        // 避免 clone 整个旧台账（1.4 万行 × 十余个 String）：只对保留源已删除标记所需的非手工行建索引。
        let mut old: std::collections::HashMap<&str, (&str, &str, &str)> =
            std::collections::HashMap::with_capacity(self.ledger.len());
        for r in &self.ledger {
            old.entry(r.source_key.as_str())
                .or_insert((r.remark.as_str(), r.repairer.as_str(), r.close_date.as_str()));
        }
        let mut rows: Vec<LedgerRow> = Vec::with_capacity(
            self.ledger.len() + self.inspections.iter().map(|r| r.finding_count()).sum::<usize>(),
        );
        for row in &self.inspections {
            for system in &row.systems {
                for finding in &system.findings {
                    let key = format!("anomaly:{}", finding.id);
                    let (remark, repairer, close_date) = old
                        .get(key.as_str())
                        .map(|(m, r, c)| (m.to_string(), r.to_string(), c.to_string()))
                        .unwrap_or_default();
                    // 导入基线的「源已删除」标记要沿用，重建视图不能把它抹掉。
                    let source_deleted = self.deleted_sources.contains(&key);
                    rows.push(LedgerRow {
                        source_key: key,
                        source_kind: LedgerSource::Fire,
                        source_ref: row.id.clone(),
                        building: row.building.clone(),
                        month: row.month.clone(),
                        system: system.name.clone(),
                        desc: finding.desc.clone(),
                        found_date: row.date.clone(),
                        remark,
                        repairer,
                        close_date,
                        source_deleted,
                    });
                }
            }
        }
        for row in &self.visits {
            for issue in &row.issues {
                let key = format!("tenant_issue:{}", issue.id);
                let (remark, repairer, close_date) = old
                    .get(key.as_str())
                    .map(|(m, r, c)| (m.to_string(), r.to_string(), c.to_string()))
                    .unwrap_or_default();
                let source_deleted = self.deleted_sources.contains(&key);
                rows.push(LedgerRow {
                    source_key: key,
                    source_kind: LedgerSource::Tenant,
                    source_ref: row.id.clone(),
                    building: row.tenant.clone(),
                    month: row.month.clone(),
                    system: String::new(),
                    desc: issue.desc.clone(),
                    found_date: row.date.clone(),
                    remark,
                    repairer,
                    close_date,
                    source_deleted,
                });
            }
        }
        for row in self.ledger.iter().filter(|r| r.source_kind == LedgerSource::Manual) {
            rows.push(row.clone());
        }
        // 源记录被删除后，台账行保留并标「源已删除」（旧版语义：留痕，不静默消失）。
        // 用 HashSet 记录已存在 source_key，消除原先 O(N²) 的 rows.iter().any 全表线性查找（1.4 万行时近 2 亿次字符串比较）。
        let mut present: std::collections::HashSet<String> =
            rows.iter().map(|r| r.source_key.clone()).collect();
        let old_missing: Vec<LedgerRow> = self
            .ledger
            .iter()
            .filter(|r| r.source_kind != LedgerSource::Manual)
            .filter(|r| !present.contains(r.source_key.as_str()) && present.insert(r.source_key.clone()))
            .map(|r| {
                let mut row = r.clone();
                row.source_deleted = true;
                row
            })
            .collect();
        rows.extend(old_missing);

        // 预计算排序键（月日期键 + 楼栋/系统自然段），避免 sort_by 每次比较重复 split/parse 与分配字符串。
        let mut keyed: Vec<((i32, i32, i32), crate::sort::NaturalKey, crate::sort::NaturalKey, LedgerRow)> = rows
            .into_iter()
            .map(|r| {
                let mk = date_key(&r.month);
                let bk = crate::sort::natural_key(&r.building);
                let sk = crate::sort::natural_key(&r.system);
                (mk, bk, sk, r)
            })
            .collect();
        keyed.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        rows = keyed.into_iter().map(|(_, _, _, r)| r).collect();

        self.stats.ledger = rows.len();
        self.stats.findings = self.inspections.iter().map(|r| r.finding_count()).sum();
        let mut b_findings: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for r in &self.inspections {
            *b_findings.entry(r.building_id.as_str()).or_insert(0) += r.finding_count();
        }
        for building in &mut self.buildings {
            building.findings = b_findings.get(building.id.as_str()).copied().unwrap_or(0);
        }
        self.ledger = rows;
        bump_rev();
    }

    pub fn save_edit(
        &mut self,
        source_key: &str,
        remark: String,
        repairer: String,
        close_date: String,
    ) -> Result<(), String> {
        self.ensure_store_writable()?;
        let Some(store) = self.store.as_mut() else {
            return Err(store_closed_error(&self.store_error));
        };
        let edit = itm_store::LedgerEdit { remark, repairer, close_date };
        store.save_ledger_edit(source_key, &edit)?;
        if let Some(row) = self.ledger.iter_mut().find(|r| r.source_key == source_key) {
            row.remark = edit.remark;
            row.repairer = edit.repairer;
            row.close_date = edit.close_date;
        }
        bump_rev();
        Ok(())
    }

    /// 更新手工台账隐患的事实字段（楼宇/单位、问题描述、发现日期、月份）与三字段：
    /// 保持 source_key / id 不变，单事务落库后同步刷新内存行，对基线来源与本机新增手工行均生效。
    pub fn update_manual_ledger(
        &mut self,
        source_key: &str,
        building: String,
        month: String,
        desc: String,
        found_date: String,
        edit: itm_store::LedgerEdit,
    ) -> Result<(), String> {
        let Some(id) = source_key.strip_prefix("manual:") else {
            return Err("只有手工新增的隐患可以修改内容".to_string());
        };
        let Some(pos) = self
            .ledger
            .iter()
            .position(|r| r.source_key == source_key && r.source_kind == LedgerSource::Manual)
        else {
            return Err("找不到要修改的手工隐患（可能已被删除）".to_string());
        };
        self.ensure_store_writable()?;
        let project_key = self.project_key.clone();
        let system = self.ledger[pos].system.clone();
        let Some(store) = self.store.as_mut() else {
            return Err(store_closed_error(&self.store_error));
        };
        let entry = itm_store::ManualLedger {
            id: id.to_string(),
            project: project_key.clone(),
            building: building.clone(),
            month: month.clone(),
            system,
            desc: desc.clone(),
            found_date: found_date.clone(),
        };
        store.update_manual_ledger_atomic(&entry, &project_key, &edit)?;
        let row = &mut self.ledger[pos];
        row.building = building;
        row.month = month;
        row.desc = desc;
        row.found_date = found_date;
        row.remark = edit.remark;
        row.repairer = edit.repairer;
        row.close_date = edit.close_date;
        self.ledger.sort_by(|a, b| {
            date_key(&b.month)
                .cmp(&date_key(&a.month))
                .then_with(|| crate::sort::natural_cmp(&a.building, &b.building))
                .then_with(|| crate::sort::natural_cmp(&a.system, &b.system))
        });
        bump_rev();
        Ok(())
    }
}

fn build_system_rows(
    names: &[String],
    findings: Vec<FindingItem>,
    statuses: &BTreeMap<(String, String), String>,
    inspection_id: &str,
) -> Vec<SystemRow> {
    // 系统名保序去重：新增巡检的系统清单是从异常项里收集的，同一系统多条异常会重复出现；
    // 不去重的话每个重复行都会挂上该系统的全部异常，行数和异常数翻倍。
    let mut order: Vec<String> = Vec::with_capacity(names.len());
    for name in names.iter().chain(findings.iter().map(|f| &f.system)) {
        if !order.contains(name) {
            order.push(name.clone());
        }
    }
    order
        .into_iter()
        .map(|name| {
            let mut items: Vec<FindingItem> = findings
                .iter()
                .filter(|f| f.system == name)
                .cloned()
                .collect();
            items.sort_by(|a, b| crate::sort::natural_cmp(&a.desc, &b.desc));
            // 有异常项就一定不是「正常」（补录异常后状态要跟着变）。
            // 没有异常项时按系统原始状态判；没有状态记录的旧/自定义巡检按无描述视为正常。
            let ok = items.is_empty()
                && statuses
                    .get(&(inspection_id.to_string(), name.clone()))
                    .map(|s| s == "正常")
                    .unwrap_or(true);
            SystemRow { name, findings: items, ok }
        })
        .collect()
}

fn split_names(text: &str) -> Vec<String> {
    text.split(|c: char| matches!(c, '、' | ',' | '，' | '\n' | '\r') || c.is_whitespace())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// 目录名长度上限（按字符计）：单个路径段过长会超出 Windows 路径长度限制。
const SAFE_NAME_MAX_CHARS: usize = 100;

/// 照片内容比对的分块大小：固定缓冲，不随照片大小增长（红线 7：大文件必须流式）。
const FILE_CMP_CHUNK: usize = 64 * 1024;

/// 目录名安全化：非法字符换成下划线、去掉收尾点和空格，与旧版生成的目录名保持一致。
/// 普通名称（中文、UUID、月份）的映射结果不能变，否则已有照片目录对不上；
/// 这里只对原本就会出错的输入做补救：Windows 保留设备名、超长名称。
fn safe_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (ch as u32) < 32 {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let mut out = out.trim_end_matches(['.', ' ']).to_string();
    if is_windows_device_name(&out) {
        // 叫 CON/NUL/COM1 这类名字的目录在 Windows 上建不出来，前面垫一个下划线。
        out.insert(0, '_');
    }
    if out.chars().count() > SAFE_NAME_MAX_CHARS {
        // 截断后补一段稳定短哈希：前缀相同的长名称不会撞成同一个目录。
        let head: String = out.chars().take(SAFE_NAME_MAX_CHARS).collect();
        let digest = Id128::derive("safe_name", &[name]).to_hex();
        out = format!("{head}-{}", &digest[digest.len() - 8..]);
    }
    if out.is_empty() { "未命名".to_string() } else { out }
}

/// 是否是 Windows 保留设备名（CON/PRN/AUX/NUL、COM1–9、LPT1–9；含「保留名.扩展名」写法，不分大小写）。
fn is_windows_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("");
    let upper = stem.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    matches!(
        upper.strip_prefix("COM").or_else(|| upper.strip_prefix("LPT")),
        Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
    )
}

fn store_or_warn<T>(
    result: Result<T, String>,
    empty: T,
    warnings: &mut Vec<String>,
    label: &str,
) -> T {
    match result {
        Ok(value) => value,
        Err(e) => {
            warnings.push(format!("{label}读取失败：{e}"));
            empty
        }
    }
}

/// 数据库未打开时的统一报错：优先带出打开失败的真实原因，而不是笼统的「数据库未打开」。
fn store_closed_error(store_error: &Option<String>) -> String {
    store_error
        .clone()
        .unwrap_or_else(|| "数据库未打开".to_string())
}

fn image_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(crate::gallery::is_supported_image_ext)
        .unwrap_or(false)
}

/// 目录项是否是「真实目录」：不是符号链接/目录联接（`file_type` 不跟随链接），也不是点开头的隐藏项。
fn is_plain_dir(entry: &fs::DirEntry) -> bool {
    if entry.file_name().to_string_lossy().starts_with('.') {
        return false;
    }
    entry.file_type().map(|t| t.is_dir()).unwrap_or(false)
}

/// 目录项是否是「真实文件」：不是链接，也不是点开头的隐藏项。
fn is_plain_file(entry: &fs::DirEntry) -> bool {
    if entry.file_name().to_string_lossy().starts_with('.') {
        return false;
    }
    entry.file_type().map(|t| t.is_file()).unwrap_or(false)
}

/// 统计一个目录下的照片数与字节数。
/// 跳过点开头的目录和文件（如 `.thumbs` 缩略图缓存），不跟随符号链接/目录联接。
fn scan_photos(dir: &Path, count: &mut usize, bytes: &mut u64) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if is_plain_dir(&entry) {
            scan_photos(&path, count, bytes);
        } else if is_plain_file(&entry) && image_ext(&path) {
            *count += 1;
            *bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
        }
    }
}

/// owner 目录照片计数缓存：(路径 -> (目录 mtime_ns, 照片文件数))，容量硬上限 16384 个目录。
/// 目录下任何文件增删/重命名都会改变目录自身 mtime（`.thumbs` 内部变动不影响且不计入统计），精确自动失效。
const OWNER_COUNT_CACHE_LIMIT: usize = 16384;
static OWNER_COUNT_CACHE: std::sync::OnceLock<Mutex<std::collections::HashMap<PathBuf, (u128, usize)>>> =
    std::sync::OnceLock::new();

fn dir_mtime_ns_raw(path: &Path) -> u128 {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// 照片统计代际：照片覆盖旋转等不改目录 mtime 的操作通过它让字节汇总缓存失效。
static PHOTO_STATS_EPOCH: AtomicU64 = AtomicU64::new(1);
pub fn bump_photo_stats_epoch() {
    PHOTO_STATS_EPOCH.fetch_add(1, Ordering::Relaxed);
}

/// (目录 mtime 签名, epoch, 当前项目 key) -> (总张数, 总字节数) 单槽缓存。
static PHOTO_SUM_CACHE: std::sync::OnceLock<Mutex<Option<(u64, u64, String, usize, u64)>>> =
    std::sync::OnceLock::new();

fn photo_sum_cache() -> &'static Mutex<Option<(u64, u64, String, usize, u64)>> {
    PHOTO_SUM_CACHE.get_or_init(|| Mutex::new(None))
}

/// 统计 `<root>/<项目>/<月份>/<所有者>/<文件>` 的照片数（返回所有 owner 目录 mtime 的滚动签名供汇总缓存复用）。
fn scan_photo_owners_cached(root: &Path, out: &mut BTreeMap<(String, String, String), usize>, use_cache: bool) -> u64 {
    let mut sig: u64 = 0x9e3779b97f4a7c15;
    let cache = OWNER_COUNT_CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let Ok(projects) = fs::read_dir(root) else {
        return sig;
    };
    for project in projects.flatten() {
        if !is_plain_dir(&project) {
            continue;
        }
        let project_name = project.file_name().to_string_lossy().to_string();
        let Ok(months) = fs::read_dir(project.path()) else {
            continue;
        };
        for month in months.flatten() {
            if !is_plain_dir(&month) {
                continue;
            }
            let month_name = month.file_name().to_string_lossy().to_string();
            let Ok(owners) = fs::read_dir(month.path()) else {
                continue;
            };
            for owner in owners.flatten() {
                if !is_plain_dir(&owner) {
                    continue;
                }
                let owner_path = owner.path();
                let owner_name = owner.file_name().to_string_lossy().to_string();
                let mtime = dir_mtime_ns_raw(&owner_path);
                let m64 = mtime as u64;
                sig ^= m64.wrapping_mul(owner_path.to_string_lossy().len() as u64 + 1).rotate_left(13);
                let n = if use_cache && mtime != 0 {
                    let hit = cache.lock().ok().and_then(|g| {
                        g.get(&owner_path).and_then(|(cm, cn)| if *cm == mtime { Some(*cn) } else { None })
                    });
                    match hit {
                        Some(v) => v,
                        None => {
                            let n = count_owner_dir_files(&owner_path);
                            if let Ok(mut g) = cache.lock() {
                                if g.len() >= OWNER_COUNT_CACHE_LIMIT { g.clear(); }
                                g.insert(owner_path, (mtime, n));
                            }
                            n
                        }
                    }
                } else {
                    count_owner_dir_files(&owner_path)
                };
                if n > 0 {
                    *out.entry((project_name.clone(), month_name.clone(), owner_name))
                        .or_default() += n;
                }
            }
        }
    }
    sig
}

fn count_owner_dir_files(dir: &Path) -> usize {
    let Ok(files) = fs::read_dir(dir) else { return 0 };
    let mut n = 0usize;
    for file in files.flatten() {
        if is_plain_file(&file) && image_ext(&file.path()) {
            n += 1;
        }
    }
    n
}


/// 清理照片目录里的缩略图缓存 `.thumbs`（可重建的派生数据，不必跟着迁移）。
/// 只认这一个已知缓存目录名；其它点开头的文件/目录可能是用户自己的，一律不动。
fn clean_thumb_caches(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if entry.file_name() == ".thumbs" {
            if is_dir {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        } else if is_dir {
            clean_thumb_caches(&path);
        }
    }
}

/// 尽量填满缓冲后返回读到的字节数（0 表示已到文件尾）；任何读取错误返回 None。
fn read_chunk<R: Read>(reader: &mut R, buf: &mut [u8]) -> Option<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    Some(filled)
}

/// 两个文件内容是否完全一致：先比长度，再用固定缓冲逐块比对（不把整张原图读进内存）。
/// 任何元数据/读取错误一律按「不同」处理——比对失败绝不能当成同一个文件。
fn file_same(a: &Path, b: &Path) -> bool {
    let (Ok(meta_a), Ok(meta_b)) = (fs::metadata(a), fs::metadata(b)) else {
        return false;
    };
    if !meta_a.is_file() || !meta_b.is_file() || meta_a.len() != meta_b.len() {
        return false;
    }
    let (Ok(file_a), Ok(file_b)) = (fs::File::open(a), fs::File::open(b)) else {
        return false;
    };
    let mut reader_a = BufReader::with_capacity(FILE_CMP_CHUNK, file_a);
    let mut reader_b = BufReader::with_capacity(FILE_CMP_CHUNK, file_b);
    let mut buf_a = vec![0u8; FILE_CMP_CHUNK];
    let mut buf_b = vec![0u8; FILE_CMP_CHUNK];
    loop {
        let (Some(read_a), Some(read_b)) = (
            read_chunk(&mut reader_a, &mut buf_a),
            read_chunk(&mut reader_b, &mut buf_b),
        ) else {
            return false;
        };
        if read_a != read_b || buf_a[..read_a] != buf_b[..read_b] {
            return false;
        }
        if read_a == 0 {
            return true;
        }
    }
}

fn merge_photo_dir(src: &Path, dst: &Path) -> Result<(), String> {
    if !dst.exists() {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建照片目录失败：{e}"))?;
        }
        fs::rename(src, dst).map_err(|e| format!("迁移照片目录失败：{e}"))?;
        clean_thumb_caches(dst);
        return Ok(());
    }
    for entry in fs::read_dir(src).map_err(|e| format!("读取照片目录失败：{e}"))?.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if name_text == ".thumbs" {
            // 缩略图缓存可重建：迁移时直接丢弃；其它点开头的条目按普通文件/目录对待。
            if path.is_dir() {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
            continue;
        }
        let target = dst.join(&name);
        if path.is_dir() {
            merge_photo_dir(&path, &target)?;
        } else if path.is_file() {
            if !target.exists() {
                fs::rename(&path, &target).map_err(|e| format!("迁移照片失败：{e}"))?;
            } else if file_same(&path, &target) {
                // 内容逐字节一致才去重；读不出来一律当「不同」，源照片另存，绝不删除。
                let _ = fs::remove_file(&path);
            } else {
                let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("photo");
                // 无扩展名的照片保持无扩展名，不强加 .jpg。
                let ext = path.extension().and_then(|s| s.to_str());
                let mut moved = false;
                for n in 1..10_000u32 {
                    let alt_name = match ext {
                        Some(ext) => format!("{stem}-legacy-{n}.{ext}"),
                        None => format!("{stem}-legacy-{n}"),
                    };
                    let alt = dst.join(alt_name);
                    if !alt.exists() {
                        fs::rename(&path, &alt)
                            .map_err(|e| format!("迁移同名照片失败：{e}"))?;
                        moved = true;
                        break;
                    }
                }
                if !moved {
                    return Err("照片重名过多，无法迁移".to_string());
                }
            }
        }
    }
    clean_thumb_caches(dst);
    let empty = fs::read_dir(src)
        .map(|mut it| it.next().is_none())
        .unwrap_or(false);
    if empty {
        fs::remove_dir(src).map_err(|e| format!("清理旧照片目录失败：{e}"))?;
    }
    Ok(())
}

/// 主体名 → 稳定 ID，按清洗后的目录名建索引（旧照片目录名是 `safe_name(名称)`）。
/// 值为 `None` 表示同一项目里有两个不同名称清洗后撞成同一个目录名，无法判断目录属于谁。
fn dir_name_index(
    names: &BTreeMap<(String, String), String>,
) -> BTreeMap<(String, String), Option<String>> {
    let mut out = BTreeMap::new();
    for ((project_id, name), id) in names {
        if name.is_empty() {
            continue;
        }
        let key = (project_id.clone(), safe_name(name));
        match out.get(&key) {
            Some(Some(existing)) if existing != id => {
                out.insert(key, None);
            }
            Some(_) => {}
            None => {
                out.insert(key, Some(id.clone()));
            }
        }
    }
    out
}

/// 一次性迁移旧照片目录：`<项目旧key或旧名>/<月份>/<楼栋名或单位名>` → `<项目ID>/<月份>/<主体ID>`。
/// 只在目标不存在时重命名目录；目标已存在则合并文件、同名不同内容保留 `-legacy-N` 后缀。
/// 无法判断归属的目录（楼栋与单位同名、名称清洗后撞车）保持原样不动，只记一条警告。
fn migrate_photo_directories(
    photos_root: &Path,
    projects: &[(String, BTreeSet<String>)],
    building_names: &BTreeMap<(String, String), String>,
    tenant_names: &BTreeMap<(String, String), String>,
    project_legacy: &BTreeMap<String, String>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    if !photos_root.is_dir() {
        return Ok(());
    }
    // 旧目录名是 safe_name(名称)：按清洗后的目录名建索引，含 : / ? * 等字符的名称才对得上。
    let building_dirs = dir_name_index(building_names);
    let tenant_dirs = dir_name_index(tenant_names);
    for (project_id, aliases) in projects {
        let target = photos_root.join(safe_name(project_id));
        let mut sources: Vec<PathBuf> = Vec::new();
        for alias in aliases {
            if alias.is_empty() {
                continue;
            }
            let dir_name = safe_name(alias);
            if dir_name == safe_name(project_id) {
                continue;
            }
            let src = photos_root.join(&dir_name);
            if src.is_dir() && !sources.contains(&src) {
                sources.push(src);
            }
        }
        for src in sources {
            let src_label = src
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let Ok(months) = fs::read_dir(&src) else { continue };
            let month_entries: Vec<_> = months.flatten().collect();
            for month_entry in month_entries {
                let month_path = month_entry.path();
                let month_name = month_entry.file_name().to_string_lossy().to_string();
                if !month_path.is_dir() || month_name.starts_with('.') {
                    continue;
                }
                let dest_month = target.join(&month_name);
                let Ok(owners) = fs::read_dir(&month_path) else { continue };
                for owner_entry in owners.flatten() {
                    let owner_path = owner_entry.path();
                    let owner_name = owner_entry.file_name().to_string_lossy().to_string();
                    if !owner_path.is_dir() || owner_name.starts_with('.') {
                        continue;
                    }
                    let dir_key = (project_id.clone(), owner_name.clone());
                    let owner_id = match (
                        building_dirs.get(&dir_key).cloned(),
                        tenant_dirs.get(&dir_key).cloned(),
                    ) {
                        (None, None) => None,
                        (Some(Some(id)), None) | (None, Some(Some(id))) => Some(id),
                        _ => {
                            // 楼栋和承租单位同名（或两边的名称清洗后撞车）：只凭目录名分不清照片属于谁，
                            // 不能盲目并进楼栋，保持原目录不动。
                            warnings.push(format!(
                                "照片目录「{src_label}/{month_name}/{owner_name}」同时对应同名的楼栋和承租单位，无法判断归属，已保持原样未迁移"
                            ));
                            continue;
                        }
                    };
                    let owner_id = match owner_id {
                        Some(id) => id,
                        // 目录名已经是稳定 ID：直接沿用，不再二次哈希。
                        None if Id128::from_hex(&owner_name).is_ok() => owner_name.clone(),
                        None => {
                            let legacy = project_legacy
                                .get(project_id)
                                .cloned()
                                .unwrap_or_else(|| project_id.clone());
                            Id128::derive("building", &[&legacy, &owner_name]).to_hex()
                        }
                    };
                    let dest_owner = dest_month.join(safe_name(&owner_id));
                    merge_photo_dir(&owner_path, &dest_owner)?;
                }
                clean_thumb_caches(&month_path);
                let empty = fs::read_dir(&month_path)
                    .map(|mut it| it.next().is_none())
                    .unwrap_or(false);
                if empty {
                    let _ = fs::remove_dir(&month_path);
                }
            }
            clean_thumb_caches(&src);
            let empty = fs::read_dir(&src)
                .map(|mut it| it.next().is_none())
                .unwrap_or(false);
            if empty {
                let _ = fs::remove_dir(&src);
            }
        }
    }
    Ok(())
}

fn sort_date_key(date: &str, month: &str) -> (i32, i32, i32) {
    if date.trim().is_empty() {
        date_key(month)
    } else {
        date_key(date)
    }
}

fn read_ndjson(path: &Path, warnings: &mut Vec<String>) -> Result<Vec<Value>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("读取失败 {}: {e}", path.display()))?;
    let mut out = Vec::new();
    let mut skipped = 0usize;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(value) => out.push(value),
            Err(_) => skipped += 1,
        }
    }
    if skipped > 0 {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("导入文件");
        warnings.push(format!("{name} 有 {skipped} 行无法解析，已跳过"));
    }
    Ok(out)
}

fn read_json_opt(path: &Path, warnings: &mut Vec<String>) -> Value {
    let Ok(text) = fs::read_to_string(path) else {
        return Value::Null;
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(value) => value,
        Err(e) => {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("数据文件");
            warnings.push(format!("{name} 解析失败：{e}"));
            Value::Null
        }
    }
}

enum BaselineCacheVal {
    Ndjson(Vec<Value>),
    Json(Value),
}

struct BaselineCacheEntry {
    path: PathBuf,
    mtime_ns: u128,
    len: u64,
    warnings: Vec<String>,
    val: BaselineCacheVal,
}

/// 基线文件缓存硬上限（红线 7：缓存必须有上限；仅 7 个基线文件，给 16 槽足够覆盖多项目目录切换）。
const BASELINE_CACHE_LIMIT: usize = 16;

static BASELINE_CACHE: std::sync::OnceLock<Mutex<Vec<BaselineCacheEntry>>> = std::sync::OnceLock::new();

fn file_sig(path: &Path) -> Option<(u128, u64)> {
    let m = fs::metadata(path).ok()?;
    let len = m.len();
    let ns = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some((ns, len))
}

fn read_ndjson_cached(path: &Path, warnings: &mut Vec<String>, enabled: bool) -> Result<Vec<Value>, String> {
    if !enabled {
        return read_ndjson(path, warnings);
    }
    let sig = file_sig(path);
    let cache = BASELINE_CACHE.get_or_init(|| Mutex::new(Vec::new()));
    if let Some((ns, len)) = sig {
        if let Ok(g) = cache.lock() {
            for e in g.iter() {
                if e.path == path && e.mtime_ns == ns && e.len == len {
                    if let BaselineCacheVal::Ndjson(v) = &e.val {
                        warnings.extend(e.warnings.iter().cloned());
                        return Ok(v.clone());
                    }
                }
            }
        }
    }
    let before = warnings.len();
    let res = read_ndjson(path, warnings);
    if let (Some((ns, len)), Ok(v)) = (sig, &res) {
        let new_w: Vec<String> = warnings[before..].to_vec();
        if let Ok(mut g) = cache.lock() {
            if g.len() >= BASELINE_CACHE_LIMIT {
                g.clear();
            }
            g.retain(|e| e.path != path);
            g.push(BaselineCacheEntry {
                path: path.to_path_buf(),
                mtime_ns: ns,
                len,
                warnings: new_w,
                val: BaselineCacheVal::Ndjson(v.clone()),
            });
        }
    }
    res
}

fn read_json_opt_cached(path: &Path, warnings: &mut Vec<String>) -> Value {
    let sig = file_sig(path);
    let cache = BASELINE_CACHE.get_or_init(|| Mutex::new(Vec::new()));
    if let Some((ns, len)) = sig {
        if let Ok(g) = cache.lock() {
            for e in g.iter() {
                if e.path == path && e.mtime_ns == ns && e.len == len {
                    if let BaselineCacheVal::Json(v) = &e.val {
                        warnings.extend(e.warnings.iter().cloned());
                        return v.clone();
                    }
                }
            }
        }
    }
    let before = warnings.len();
    let v = read_json_opt(path, warnings);
    if let Some((ns, len)) = sig {
        let new_w: Vec<String> = warnings[before..].to_vec();
        if let Ok(mut g) = cache.lock() {
            if g.len() >= BASELINE_CACHE_LIMIT {
                g.clear();
            }
            g.retain(|e| e.path != path);
            g.push(BaselineCacheEntry {
                path: path.to_path_buf(),
                mtime_ns: ns,
                len,
                warnings: new_w,
                val: BaselineCacheVal::Json(v.clone()),
            });
        }
    }
    v
}

fn str_field(value: &Value, key: &str) -> String {
    value.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string()
}

fn text(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// 与旧版一致的测试项目名判定：历次自动化测试留下的项目。
fn is_test_project_name(name: &str) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;
    use itm_core::DeviceId;
    use itm_store::{LedgerEdit, OpSigner, Store};
    use std::sync::Mutex;

    static ACTIVE_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct FakeSigner(DeviceId);
    impl OpSigner for FakeSigner {
        fn device(&self) -> DeviceId {
            self.0
        }
        fn sign(&self, bytes: &[u8]) -> [u8; 64] {
            let mut sig = [0u8; 64];
            for (i, b) in bytes.iter().enumerate() {
                sig[i % 64] = sig[i % 64].wrapping_mul(31).wrapping_add(*b);
            }
            sig[63] = 1;
            sig
        }
        fn ed25519_public(&self) -> [u8; 32] {
            [0u8; 32]
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!("ui-data-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    fn ledger_row(key: &str, found: &str) -> LedgerRow {
        LedgerRow {
            source_key: key.into(),
            source_kind: LedgerSource::Fire,
            source_ref: "r".into(),
            building: "图书馆".into(),
            month: "2026-12".into(),
            system: "消火栓系统".into(),
            desc: "问题".into(),
            found_date: found.into(),
            remark: String::new(),
            repairer: String::new(),
            close_date: String::new(),
            source_deleted: false,
        }
    }

    fn dataset_with_store(tag: &str) -> Dataset {
        let dir = temp_dir(tag);
        let mut store = Store::open(&dir.join("itm.db")).unwrap();
        store
            .enable_sync(Box::new(FakeSigner(DeviceId::from_bytes([3; 16]))))
            .unwrap();
        let mut data = Dataset::empty(dir, "");
        data.error = None;
        data.store = Some(store);
        data.project_key = "P".into();
        data.project_name = "项目".into();
        data
    }

    #[test]
    fn batch_close_validates_all_rows_before_writing_any() {
        let mut data = dataset_with_store("batch");
        data.ledger = vec![
            ledger_row("fire:1", "2026-01-05"),
            ledger_row("fire:2", "2026-12-20"),
        ];
        let err = data
            .batch_close(&["fire:1".into(), "fire:2".into()], "2026-06-01", "张三")
            .unwrap_err();
        assert!(err.contains("不能早于发现日期"), "{err}");
        assert_eq!(data.ledger[0].close_date, "");
        assert!(data
            .store
            .as_ref()
            .unwrap()
            .all_ledger_edits()
            .unwrap()
            .is_empty());

        // 未补零日期按数值比较：2026-02-01 晚于 2026-1-5，不应被字符串比较误拒。
        let mut data = dataset_with_store("batch-ok");
        data.ledger = vec![ledger_row("fire:1", "2026-1-5"), ledger_row("fire:2", "2026-02-01")];
        assert_eq!(
            data.batch_close(&["fire:1".into(), "fire:2".into()], "2026-02-01", "张三")
                .unwrap(),
            2
        );
        assert_eq!(data.ledger[0].close_date, "2026-02-01");
        let saved = data.store.as_ref().unwrap().all_ledger_edits().unwrap();
        assert_eq!(saved.len(), 2);
        assert_eq!(saved.get("fire:1").unwrap().repairer, "张三");
        // 两行必须各自落库，且备注/销号日期等其它字段不被批量销号覆盖成默认值。
        for key in ["fire:1", "fire:2"] {
            let edit = saved.get(key).unwrap();
            assert_eq!(edit.close_date, "2026-02-01");
            assert_eq!(edit.remark, "");
        }
    }

    #[test]
    fn photo_dir_uses_stable_ids_regardless_of_names() {
        let dir = temp_dir("photos");
        let photos_root = dir.join("photos");
        fs::create_dir_all(photos_root.join("改名后项目")).unwrap();
        let mut data = Dataset::empty(dir, "");
        data.photos_root = photos_root.clone();
        data.project_key = "稳定key".into();
        data.project_name = "改名后项目".into();
        assert_eq!(data.photo_project_dir_name("稳定key", "改名后项目"), "稳定key");
        let row = InspectionRow {
            id: "i1".into(),
            custom: false,
            building_id: "稳定楼栋".into(),
            building: "3#公寓".into(),
            project: "改名后项目".into(),
            project_key: "稳定key".into(),
            month: "2026-12".into(),
            date: "2026-12-20".into(),
            extra_dates: Vec::new(),
            systems: Vec::new(),
            photos: 0,
            handling: String::new(),
        };
        assert!(data
            .inspection_photo_dir(&row)
            .ends_with(Path::new("photos/稳定key/2026-12/稳定楼栋")));
    }

    #[test]
    fn empty_install_can_create_first_project() {
        let root = temp_dir("empty-first");
        let import = root.join("data").join("import");
        fs::create_dir_all(&import).unwrap();
        let mut data = Dataset::load(import.clone());
        assert!(data.error.is_none(), "空库不应报错：{:?}", data.error);
        assert!(data.store.is_some(), "空库也必须保留数据库连接");
        assert!(data.projects.is_empty());
        let key = data.create_project("新项目").unwrap();
        assert!(Id128::from_hex(&key).is_ok(), "新建项目主键必须是 UUID: {key}");
        assert_eq!(key.len(), 36, "新建项目主键应是带连字符的 UUID");
        let reloaded = Dataset::load(import);
        assert!(reloaded.error.is_none(), "{:?}", reloaded.error);
        assert_eq!(reloaded.projects, vec![(key.clone(), "新项目".into())]);
        assert_eq!(reloaded.project_name, "新项目");
        assert_eq!(reloaded.project_key, key);
    }

    #[test]
    fn deleted_building_and_tenant_keep_history_records() {
        let root = temp_dir("deleted-history");
        let import = root.join("data").join("import");
        fs::create_dir_all(&import).unwrap();
        let lines = [
            r#"{"kind":"project","id":"p1","fields":{"name":"测试项目","legacy_key":"测试项目"}}"#,
            r#"{"kind":"building","id":"b1","fields":{"name":"1号楼","project_id":"p1"}}"#,
            r#"{"kind":"inspection","id":"i1","fields":{"building_id":"b1","month":"2026-12","date":"2026-12-10","handling":""}}"#,
            r#"{"kind":"inspection_system","id":"is1","fields":{"inspection_id":"i1","system_name":"消火栓系统","status":"异常"}}"#,
            r#"{"kind":"finding","id":"f1","fields":{"inspection_system_id":"is1","desc":"消火栓压力不足"}}"#,
            r#"{"kind":"tenant","id":"t1","fields":{"name":"某超市","project_id":"p1"}}"#,
            r#"{"kind":"tenant_visit","id":"v1","fields":{"tenant_id":"t1","month":"2026-12","date":"2026-12-11","status":"异常","advice":""}}"#,
            r#"{"kind":"tenant_issue","id":"ti1","fields":{"visit_id":"v1","desc":"灭火器过期"}}"#,
        ];
        fs::write(import.join("entities.ndjson"), lines.join("\n")).unwrap();

        {
            let mut store = Store::open(&root.join("data").join("itm.db")).unwrap();
            store
                .enable_sync(Box::new(FakeSigner(DeviceId::from_bytes([4; 16]))))
                .unwrap();
            store.save_building("测试项目", "1号楼", &[], true).unwrap();
            store.save_tenant("测试项目", "某超市", true).unwrap();
        }

        let data = Dataset::load(import);
        assert!(data.error.is_none(), "{:?}", data.error);
        assert!(data.buildings.is_empty(), "删除后楼栋不应在名册里: {:?}", data.buildings);
        assert!(data.tenant_names.is_empty(), "删除后承租单位不应在名册里");
        assert_eq!(data.inspections.len(), 1, "历史巡检不能随楼栋删除消失");
        assert_eq!(data.inspections[0].building, "1号楼");
        assert_eq!(
            data.inspections[0].project_key,
            Id128::derive("project", &["测试项目"]).to_hex()
        );
        assert_eq!(
            data.inspections[0].building_id,
            Id128::derive("building", &["测试项目", "1号楼"]).to_hex()
        );
        assert_eq!(data.visits.len(), 1, "历史走访不能随单位删除消失");
        assert_eq!(data.visits[0].tenant, "某超市");
        assert_eq!(data.ledger.len(), 2, "历史台账行不能随删除消失");
    }

    #[test]
    fn legacy_photo_tree_migrates_to_stable_ids_and_survives_renames() {
        let _guard = ACTIVE_TEST_LOCK.lock().unwrap();
        set_active_project(None);
        let root = temp_dir("p0-2-rename");
        let import = root.join("data").join("import");
        fs::create_dir_all(&import).unwrap();
        let lines = [
            r#"{"kind":"project","id":"p1","fields":{"name":"测试项目","legacy_key":"测试项目","maint_unit":"联齐","maint_people":"张三","tech_lead":"李四","staff":"张三、李四"}}"#,
            r#"{"kind":"building","id":"b1","fields":{"name":"1号楼","project_id":"p1","systems":"消火栓系统"}}"#,
            r#"{"kind":"inspection","id":"i1","fields":{"building_id":"b1","month":"2026-12","date":"2026-12-10","handling":""}}"#,
            r#"{"kind":"inspection_system","id":"is1","fields":{"inspection_id":"i1","system_name":"消火栓系统","status":"异常"}}"#,
            r#"{"kind":"finding","id":"f1","fields":{"inspection_system_id":"is1","desc":"消火栓压力不足"}}"#,
            r#"{"kind":"tenant","id":"t1","fields":{"name":"某超市","project_id":"p1"}}"#,
            r#"{"kind":"tenant_visit","id":"v1","fields":{"tenant_id":"t1","month":"2026-12","date":"2026-12-11","status":"异常","advice":""}}"#,
            r#"{"kind":"tenant_issue","id":"ti1","fields":{"visit_id":"v1","desc":"灭火器过期"}}"#,
        ];
        fs::write(import.join("entities.ndjson"), lines.join("\n")).unwrap();
        let photos_root = root.join("data").join("photos");
        let old_b = photos_root.join("测试项目").join("2026-12").join("1号楼");
        let old_t = photos_root.join("测试项目").join("2026-12").join("某超市");
        fs::create_dir_all(old_b.join(".thumbs")).unwrap();
        fs::create_dir_all(&old_t).unwrap();
        fs::write(old_b.join("a.jpg"), b"aaa").unwrap();
        fs::write(old_b.join(".thumbs").join("x.jpg"), b"thumb").unwrap();
        fs::write(old_t.join("b.jpg"), b"bbb").unwrap();

        let pid = Id128::derive("project", &["测试项目"]).to_hex();
        let bid = Id128::derive("building", &["测试项目", "1号楼"]).to_hex();
        let tid = Id128::derive("tenant", &["测试项目", "某超市"]).to_hex();

        let mut data = Dataset::load(import.clone());
        assert!(data.error.is_none(), "{:?}", data.error);
        assert_eq!(data.project_key, pid, "项目主键必须是稳定 UUID");
        assert_eq!(data.buildings[0].id, bid);
        assert_eq!(data.inspections[0].building_id, bid);
        assert_eq!(data.tenant_ids.get("某超市"), Some(&tid));
        assert_eq!(data.visits[0].tenant_id, tid);
        assert_eq!(data.buildings[0].photos, 1);
        assert_eq!(data.inspections[0].photos, 1);
        assert_eq!(data.visits[0].photos, 1);
        assert!(!photos_root.join("测试项目").exists(), "旧照片目录应迁移并清理");
        assert!(photos_root.join(&pid).join("2026-12").join(&bid).join("a.jpg").is_file());
        assert!(photos_root.join(&pid).join("2026-12").join(&tid).join("b.jpg").is_file());
        assert!(!photos_root.join(&pid).join("2026-12").join(&bid).join(".thumbs").exists());

        // 再加载一次：迁移幂等，不重复计数、不产生后缀照片。
        let again = Dataset::load(import.clone());
        assert_eq!(again.inspections[0].photos, 1);
        assert_eq!(again.visits[0].photos, 1);
        assert!(!photos_root.join(&pid).join("2026-12").join(&bid).join("a-legacy-1.jpg").exists());

        data.set_ignored(true, "1号楼", "2026-12", true);
        data.set_ignored(false, "某超市", "2026-12", true);
        data.persist_ignored().unwrap();
        assert!(data.ignored_contains_id("2026-12", &bid, true));

        let systems = data.systems_for_building("1号楼");
        assert_eq!(systems, vec!["消火栓系统".to_string()]);
        data.save_building_edit(Some("1号楼"), "1号楼新名", systems).unwrap();
        data.rename_tenant("某超市", "新超市").unwrap();
        data.save_project_info("新项目名", "联齐", "张三", "李四", "张三、李四").unwrap();
        assert_eq!(data.project_key, pid);
        assert_eq!(data.buildings[0].id, bid);
        assert_eq!(data.inspections[0].building, "1号楼新名");
        assert!(data
            .ledger
            .iter()
            .filter(|r| r.source_kind == LedgerSource::Fire)
            .all(|r| r.building == "1号楼新名"));
        assert!(data.ignored_contains_id("2026-12", &bid, true));
        assert!(data.ignored_contains_id("2026-12", &tid, false));
        drop(data);

        let mut reloaded = Dataset::load(import.clone());
        assert!(reloaded.error.is_none(), "{:?}", reloaded.error);
        assert_eq!(reloaded.project_key, pid);
        assert_eq!(reloaded.project_name, "新项目名");
        assert_eq!(reloaded.buildings[0].id, bid);
        assert_eq!(reloaded.buildings[0].name, "1号楼新名");
        assert_eq!(reloaded.inspections[0].building, "1号楼新名");
        assert_eq!(reloaded.inspections[0].building_id, bid);
        assert_eq!(reloaded.inspections[0].photos, 1);
        assert_eq!(reloaded.visits[0].tenant, "新超市");
        assert_eq!(reloaded.visits[0].tenant_id, tid);
        assert_eq!(reloaded.visits[0].photos, 1);
        assert_eq!(reloaded.buildings[0].photos, 1);
        assert!(reloaded.ignored_contains_id("2026-12", &bid, true));
        assert!(reloaded.ignored_contains_id("2026-12", &tid, false));
        assert!(reloaded.inspection_photo_dir(&reloaded.inspections[0]).join("a.jpg").is_file());
        assert!(reloaded.tenant_photo_dir(&reloaded.visits[0]).join("b.jpg").is_file());

        // 删除只从名册移除：历史巡检、走访、台账和照片都保留。
        reloaded.delete_building("1号楼新名").unwrap();
        reloaded.delete_tenant("新超市").unwrap();
        assert!(reloaded.buildings.is_empty());
        assert!(reloaded.tenant_names.is_empty());
        assert_eq!(reloaded.inspections.len(), 1);
        assert_eq!(reloaded.inspections[0].building, "1号楼新名");
        assert_eq!(reloaded.visits.len(), 1);
        assert_eq!(reloaded.visits[0].tenant, "新超市");
        assert_eq!(reloaded.ledger.len(), 2);
        drop(reloaded);

        let after_delete = Dataset::load(import.clone());
        assert!(after_delete.buildings.is_empty());
        assert!(after_delete.tenant_names.is_empty());
        assert_eq!(after_delete.inspections.len(), 1);
        assert_eq!(after_delete.inspections[0].building_id, bid);
        assert_eq!(after_delete.inspections[0].building, "1号楼新名");
        assert_eq!(after_delete.visits.len(), 1);
        assert_eq!(after_delete.visits[0].tenant_id, tid);
        assert_eq!(after_delete.ledger.len(), 2);
    }

    #[test]
    fn old_custom_rows_backfill_and_old_ui_state_key_resolves() {
        let _guard = ACTIVE_TEST_LOCK.lock().unwrap();
        set_active_project(None);
        let root = temp_dir("p0-2-backfill");
        let import = root.join("data").join("import");
        fs::create_dir_all(&import).unwrap();
        let lines = [
            r#"{"kind":"project","id":"pA","fields":{"name":"A项目","legacy_key":"legacyA"}}"#,
            r#"{"kind":"project","id":"pB","fields":{"name":"B项目","legacy_key":"legacyB"}}"#,
            r#"{"kind":"building","id":"bB","fields":{"name":"B1号楼","project_id":"pB"}}"#,
            r#"{"kind":"inspection","id":"iB","fields":{"building_id":"bB","month":"2026-11","date":"2026-11-10","handling":""}}"#,
            r#"{"kind":"inspection_system","id":"isB","fields":{"inspection_id":"iB","system_name":"消火栓系统","status":"异常"}}"#,
            r#"{"kind":"finding","id":"fB","fields":{"inspection_system_id":"isB","desc":"压力不足"}}"#,
            r#"{"kind":"tenant","id":"tB","fields":{"name":"B单位","project_id":"pB"}}"#,
            r#"{"kind":"tenant_visit","id":"vB","fields":{"tenant_id":"tB","month":"2026-11","date":"2026-11-11","status":"异常","advice":""}}"#,
            r#"{"kind":"tenant_issue","id":"tiB","fields":{"visit_id":"vB","desc":"灭火器过期"}}"#,
        ];
        fs::write(import.join("entities.ndjson"), lines.join("\n")).unwrap();
        let pid_b = Id128::derive("project", &["legacyB"]).to_hex();
        let bid_b = Id128::derive("building", &["legacyB", "B1号楼"]).to_hex();
        let tid_b = Id128::derive("tenant", &["legacyB", "B单位"]).to_hex();
        {
            // 先建出完整 schema，再退回 v14 状态并写入旧表/旧记录。
            let seed = Dataset::load(import.clone());
            assert!(seed.error.is_none(), "{:?}", seed.error);
        }
        {
            let conn = rusqlite::Connection::open(root.join("data").join("itm.db")).unwrap();
            conn.execute_batch(
                "DELETE FROM project_entity;
                 DELETE FROM building_entity;
                 DELETE FROM tenant_entity;
                 DELETE FROM entity_alias;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO project_edit(project_key,name,maint_unit,maint_people,tech_lead,staff,ignored_months,ignored_tenants,deleted,updated_at)
                 VALUES('legacyB','B项目','联齐','张三','李四','','{\"2026-12\":[\"B1号楼\"]}','{\"2026-12\":[\"B单位\"]}',0,1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO building_edit(project_id,name,systems,deleted,updated_at)
                 VALUES('legacyB','B1号楼','消火栓系统',0,1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO tenant_edit(project_id,name,deleted,updated_at)
                 VALUES('legacyB','B单位',0,1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO inspection_extra(id,project,building,month,date,handling,created_at)
                 VALUES('old-i','B项目','B1号楼','2026-12','2026-12-01','',1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO tenant_visit_extra(id,project,tenant,month,date,status,advice,created_at)
                 VALUES('old-v','B项目','B单位','2026-12','2026-12-02','正常','',1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO ledger_manual_extra(id,project,building,month,system,desc,found_date,created_at)
                 VALUES('old-m','B项目','B1号楼','2026-12','','手工问题','2026-12-01',1)",
                [],
            )
            .unwrap();
            conn.execute_batch("PRAGMA user_version = 14;").unwrap();
        }
        // 旧 ui-state 里保存的是 legacy key：应解析到稳定项目 UUID。
        set_active_project(Some("legacyB".into()));
        let data = Dataset::load(import.clone());
        assert!(data.error.is_none(), "{:?}", data.error);
        assert_eq!(data.project_key, pid_b, "旧项目 key 必须解析到稳定 UUID");
        assert_eq!(data.project_name, "B项目");
        assert_eq!(data.buildings.len(), 1);
        assert_eq!(data.buildings[0].id, bid_b);
        assert_eq!(data.inspections.len(), 2, "基线巡检 + 旧自定义巡检都要保留");
        let custom_insp = data
            .inspections
            .iter()
            .find(|r| r.id == "old-i")
            .expect("旧自定义巡检应出现");
        assert_eq!(custom_insp.project_key, pid_b);
        assert_eq!(custom_insp.building_id, bid_b);
        assert_eq!(custom_insp.building, "B1号楼");
        let custom_visit = data
            .visits
            .iter()
            .find(|r| r.id == "old-v")
            .expect("旧自定义走访应出现");
        assert_eq!(custom_visit.project_key, pid_b);
        assert_eq!(custom_visit.tenant_id, tid_b);
        assert_eq!(custom_visit.tenant, "B单位");
        assert!(data.ledger.iter().any(|r| r.desc == "手工问题"));
        assert!(data.ignored_contains_id("2026-12", &bid_b, true));
        assert!(data.ignored_contains_id("2026-12", &tid_b, false));

        {
            let store = data.store.as_ref().unwrap();
            let insp_refs = store.all_inspections_extra_refs().unwrap();
            assert_eq!(insp_refs.len(), 1);
            assert_eq!(insp_refs[0].project_id, pid_b);
            assert_eq!(insp_refs[0].building_id, bid_b);
            let visit_refs = store.all_tenant_visits_extra_refs().unwrap();
            assert_eq!(visit_refs.len(), 1);
            assert_eq!(visit_refs[0].project_id, pid_b);
            assert_eq!(visit_refs[0].tenant_id, tid_b);
            let manual_refs = store.all_manual_ledger_records().unwrap();
            assert_eq!(manual_refs.len(), 1);
            assert_eq!(manual_refs[0].project_id, pid_b);
            assert!(store.op_count().unwrap() >= 4, "回填后首次初始 Op 必须包含这些本地记录");
            let projects = store.all_project_edits().unwrap();
            assert_eq!(projects.len(), 1);
            assert_eq!(projects[0].key, pid_b);
            assert!(
                projects[0].ignored_months.contains(&bid_b)
                    && !projects[0].ignored_months.contains("B1号楼"),
                "旧名称忽略名单应一次性改写成稳定 ID：{}",
                projects[0].ignored_months
            );
        }
        drop(data);

        // 重新加载后忽略名单按 ID 仍然有效；改名楼栋后也不丢。
        let mut reloaded = Dataset::load(import.clone());
        assert!(reloaded.error.is_none(), "{:?}", reloaded.error);
        assert!(reloaded.ignored_contains_id("2026-12", &bid_b, true));
        assert!(reloaded.ignored_contains_id("2026-12", &tid_b, false));
        let systems = reloaded.systems_for_building("B1号楼");
        reloaded
            .save_building_edit(Some("B1号楼"), "B1新名", systems)
            .unwrap();
        drop(reloaded);
        let renamed = Dataset::load(import.clone());
        set_active_project(None);
        assert_eq!(renamed.buildings[0].id, bid_b);
        assert_eq!(renamed.buildings[0].name, "B1新名");
        assert!(renamed.ignored_contains_id("2026-12", &bid_b, true));
        assert_eq!(renamed.inspections.len(), 2);
        assert!(renamed.inspections.iter().all(|r| r.building == "B1新名"));
    }

    #[test]
    fn deleted_project_shows_in_recycle_bin_and_restores() {
        let _guard = ACTIVE_TEST_LOCK.lock().unwrap();
        set_active_project(None);
        let root = temp_dir("project-restore");
        let import = root.join("data").join("import");
        fs::create_dir_all(&import).unwrap();
        let mut data = Dataset::load(import.clone());
        assert!(data.error.is_none(), "{:?}", data.error);
        let keep = data.create_project("保留项目").unwrap();
        let gone = data.create_project("待删项目").unwrap();
        assert_eq!(data.projects.len(), 2);

        data.delete_project(&gone).unwrap();
        drop(data);
        let after = Dataset::load(import.clone());
        assert_eq!(after.projects, vec![(keep.clone(), "保留项目".into())]);
        assert_eq!(
            after.deleted_projects,
            vec![(gone.clone(), "待删项目".into())],
            "软删除项目应出现在回收站列表"
        );
        assert_eq!(after.project_key, keep);

        {
            let mut reloaded = Dataset::load(import.clone());
            reloaded
                .store
                .as_mut()
                .unwrap()
                .set_project_deleted(&gone, false)
                .unwrap();
        }
        set_active_project(None);
        let restored = Dataset::load(import);
        assert!(
            restored.deleted_projects.is_empty(),
            "恢复后不应再出现在回收站列表"
        );
        assert!(
            restored.projects.iter().any(|(k, _)| k == &gone),
            "恢复后应重新出现在项目列表"
        );
    }

    #[test]
    fn baseline_manual_ledger_delete_persists_across_reload() {
        let root = temp_dir("manual-tombstone");
        let import = root.join("data").join("import");
        fs::create_dir_all(&import).unwrap();
        let entity = r#"{"kind":"project","id":"p1","fields":{"name":"测试项目","legacy_key":"测试项目"}}"#;
        fs::write(import.join("entities.ndjson"), format!("{entity}\n")).unwrap();
        let manual = [
            r#"{"project":"测试项目","source_key":"manual:m1","building":"1号楼","month":"2026-12","system":"","desc":"基线手工一","found_date":"2026-12-01"}"#,
            r#"{"project":"测试项目","source_key":"manual:m2","building":"1号楼","month":"2026-12","system":"","desc":"基线手工二","found_date":"2026-12-02"}"#,
        ];
        fs::write(import.join("ledger_manual.ndjson"), format!("{}\n{}\n", manual[0], manual[1])).unwrap();
        let mut data = Dataset::load(import.clone());
        assert!(data.error.is_none(), "{:?}", data.error);
        assert_eq!(
            data.ledger.iter().filter(|r| r.source_key.starts_with("manual:")).count(),
            2
        );
        data.delete_manual_ledger("manual:m1").unwrap();
        assert_eq!(
            data.ledger.iter().filter(|r| r.source_key.starts_with("manual:")).count(),
            1
        );
        let reloaded = Dataset::load(import);
        assert!(reloaded.error.is_none(), "{:?}", reloaded.error);
        let keys: Vec<&str> = reloaded
            .ledger
            .iter()
            .filter(|r| r.source_key.starts_with("manual:"))
            .map(|r| r.source_key.as_str())
            .collect();
        assert_eq!(keys, vec!["manual:m2"], "删除基线手工台账后重载不得复活");
    }

    #[test]
    fn ensure_tenant_registers_new_entity_once() {
        let mut data = dataset_with_store("ensure-tenant");
        let id1 = data.ensure_tenant("名册外单位").unwrap();
        let id2 = data.ensure_tenant("名册外单位").unwrap();
        assert_eq!(id1, id2, "同一单位必须复用同一稳定 UUID");
        assert!(Id128::from_hex(&id1).is_ok());
        assert!(data.tenant_names.contains(&"名册外单位".to_string()));
        let entities = data
            .store
            .as_ref()
            .unwrap()
            .all_tenant_entities()
            .unwrap();
        assert!(entities.iter().any(|e| e.id == id1 && e.name == "名册外单位"));
    }

    #[test]
    fn inspection_system_status_is_preserved_without_findings() {
        let _guard = ACTIVE_TEST_LOCK.lock().unwrap();
        set_active_project(None);
        let root = temp_dir("sys-status");
        let import = root.join("data").join("import");
        fs::create_dir_all(&import).unwrap();
        let lines = [
            r#"{"kind":"project","id":"p1","fields":{"name":"测试项目","legacy_key":"测试项目"}}"#,
            r#"{"kind":"building","id":"b1","fields":{"name":"1号楼","project_id":"p1"}}"#,
            r#"{"kind":"inspection","id":"i1","fields":{"building_id":"b1","month":"2026-12","date":"2026-12-10","handling":""}}"#,
            r#"{"kind":"inspection_system","id":"is1","fields":{"inspection_id":"i1","system_name":"消火栓系统","status":"部分异常"}}"#,
            r#"{"kind":"inspection_system","id":"is2","fields":{"inspection_id":"i1","system_name":"其他","status":"正常"}}"#,
        ];
        fs::write(import.join("entities.ndjson"), lines.join("\n")).unwrap();
        let data = Dataset::load(import);
        assert!(data.error.is_none(), "{:?}", data.error);
        assert_eq!(data.inspections.len(), 1);
        let systems = &data.inspections[0].systems;
        let bad = systems.iter().find(|s| s.name == "消火栓系统").expect("应加载系统");
        assert!(bad.findings.is_empty());
        assert!(!bad.ok, "标了部分异常但没填描述，也必须保持非正常");
        assert!(systems.iter().find(|s| s.name == "其他").unwrap().ok);
    }

    // ---------- 2026-12-20 数据层缺陷修复的回归测试 ----------

    fn write_lines(path: &Path, lines: &[&str]) {
        fs::write(path, lines.join("\n")).unwrap();
    }

    /// 在临时目录里建一个已启用签名（测试签名器）的数据库，供写入「本机编辑」类记录。
    fn seed_store(root: &Path, device: u8) -> Store {
        let mut store = Store::open(&root.join("data").join("itm.db")).unwrap();
        store
            .enable_sync(Box::new(FakeSigner(DeviceId::from_bytes([device; 16]))))
            .unwrap();
        store
    }

    #[test]
    fn merge_photo_dir_never_deletes_source_when_compare_fails() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = temp_dir("p0-1-merge");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        // 同名、同长度、内容不同：不能当成同一个文件。
        fs::write(src.join("a.jpg"), b"photo-one").unwrap();
        fs::write(dst.join("a.jpg"), b"photo-two").unwrap();
        // 大于 64KB 分块的同内容文件：逐块比到底，确认一致才去重。
        let big: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(src.join("same.jpg"), &big).unwrap();
        fs::write(dst.join("same.jpg"), &big).unwrap();
        // 只在最后一字节不同：不能因为长度一样、前面都一样就判成同一文件。
        let mut tail_diff = big.clone();
        *tail_diff.last_mut().unwrap() ^= 0xff;
        fs::write(src.join("tail.jpg"), &tail_diff).unwrap();
        fs::write(dst.join("tail.jpg"), &big).unwrap();
        // 两个文件都读不出来（别的进程占着、只允许删除）：比对失败绝不能当成同一文件删掉源照片。
        fs::write(src.join("locked.jpg"), b"locked-src!!").unwrap();
        fs::write(dst.join("locked.jpg"), b"locked-dst!!").unwrap();
        const FILE_SHARE_DELETE: u32 = 4;
        let guard_src = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_DELETE)
            .open(src.join("locked.jpg"))
            .unwrap();
        let guard_dst = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_DELETE)
            .open(dst.join("locked.jpg"))
            .unwrap();
        // 无扩展名的照片另存时不能被强加 .jpg。
        fs::write(src.join("noext"), b"n1").unwrap();
        fs::write(dst.join("noext"), b"n2").unwrap();

        merge_photo_dir(&src, &dst).unwrap();
        // 占用句柄跟着文件走（改名后仍占着），读文件前先放开。
        drop((guard_src, guard_dst));

        assert_eq!(&fs::read(dst.join("a.jpg")).unwrap()[..], &b"photo-two"[..], "目标原文件不能动");
        assert_eq!(&fs::read(dst.join("a-legacy-1.jpg")).unwrap()[..], &b"photo-one"[..]);
        assert!(
            !dst.join("same-legacy-1.jpg").exists() && !src.join("same.jpg").exists(),
            "内容逐字节一致才去重"
        );
        assert_eq!(
            fs::read(dst.join("tail-legacy-1.jpg")).unwrap(),
            tail_diff,
            "末字节不同必须判为不同"
        );
        assert_eq!(
            fs::read(dst.join("locked-legacy-1.jpg")).unwrap(),
            b"locked-src!!",
            "比对失败时源照片必须另存保留，不能删除"
        );
        assert!(dst.join("noext-legacy-1").is_file(), "无扩展名文件不能被强加 .jpg");
        assert!(!dst.join("noext-legacy-1.jpg").exists());
        assert_eq!(fs::read(dst.join("locked.jpg")).unwrap(), b"locked-dst!!");
        assert!(!src.exists(), "全部迁完后源目录应清理");
    }

    #[test]
    fn legacy_photo_migration_matches_sanitized_names_and_keeps_ambiguous_dirs() {
        let _guard = ACTIVE_TEST_LOCK.lock().unwrap();
        set_active_project(None);
        let root = temp_dir("p0-2-sanitized");
        let import = root.join("data").join("import");
        fs::create_dir_all(&import).unwrap();
        let lines = [
            r#"{"kind":"project","id":"p1","fields":{"name":"测试项目","legacy_key":"测试项目"}}"#,
            r#"{"kind":"building","id":"b1","fields":{"name":"A:B楼","project_id":"p1"}}"#,
            r#"{"kind":"building","id":"b2","fields":{"name":"2号楼","project_id":"p1"}}"#,
            r#"{"kind":"building","id":"b3","fields":{"name":"同名","project_id":"p1"}}"#,
            r#"{"kind":"tenant","id":"t1","fields":{"name":"C/D公司","project_id":"p1"}}"#,
            r#"{"kind":"tenant","id":"t3","fields":{"name":"同名","project_id":"p1"}}"#,
        ];
        write_lines(&import.join("entities.ndjson"), &lines);
        let pid = Id128::derive("project", &["测试项目"]).to_hex();
        let bid1 = Id128::derive("building", &["测试项目", "A:B楼"]).to_hex();
        let bid2 = Id128::derive("building", &["测试项目", "2号楼"]).to_hex();
        let tid1 = Id128::derive("tenant", &["测试项目", "C/D公司"]).to_hex();
        // 旧版目录名是 safe_name(名称) 之后的。
        let legacy_month = root.join("data").join("photos").join("测试项目").join("2026-12");
        fs::create_dir_all(legacy_month.join("A_B楼").join(".thumbs")).unwrap();
        fs::create_dir_all(legacy_month.join("A_B楼").join(".notes")).unwrap();
        fs::create_dir_all(legacy_month.join("C_D公司")).unwrap();
        fs::create_dir_all(legacy_month.join("同名")).unwrap();
        // 目录名已经是稳定 ID。
        fs::create_dir_all(legacy_month.join(&bid2)).unwrap();
        fs::write(legacy_month.join("A_B楼").join("a.jpg"), b"a").unwrap();
        fs::write(legacy_month.join("A_B楼").join(".thumbs").join("t.jpg"), b"t").unwrap();
        fs::write(legacy_month.join("A_B楼").join(".hidden.jpg"), b"h").unwrap();
        fs::write(legacy_month.join("A_B楼").join(".notes").join("x.jpg"), b"x").unwrap();
        fs::write(legacy_month.join("C_D公司").join("c.jpg"), b"c").unwrap();
        fs::write(legacy_month.join("同名").join("s.jpg"), b"s").unwrap();
        fs::write(legacy_month.join(&bid2).join("b.jpg"), b"b").unwrap();

        let data = Dataset::load(import);
        assert!(data.error.is_none(), "{:?}", data.error);
        assert!(
            data.warnings.iter().any(|w| w.contains("同名") && w.contains("未迁移")),
            "楼栋与单位同名时应给出可读警告：{:?}",
            data.warnings
        );
        let new_month = root.join("data").join("photos").join(&pid).join("2026-12");
        assert!(
            new_month.join(&bid1).join("a.jpg").is_file(),
            "含 : / ? * 等字符的楼栋名要按清洗后的目录名对上"
        );
        assert!(new_month.join(&tid1).join("c.jpg").is_file(), "含特殊字符的单位名同样要对上");
        assert!(new_month.join(&bid2).join("b.jpg").is_file(), "已是稳定 ID 的目录直接沿用");
        let hashed_again = Id128::derive("building", &["测试项目", &bid2]).to_hex();
        assert!(!new_month.join(&hashed_again).exists(), "UUID 目录不能被二次哈希");
        // 只丢弃 .thumbs 缩略图缓存；其它点开头的用户文件/目录原样带走。
        assert!(!new_month.join(&bid1).join(".thumbs").exists());
        assert!(new_month.join(&bid1).join(".hidden.jpg").is_file());
        assert!(new_month.join(&bid1).join(".notes").join("x.jpg").is_file());
        // 分不清归属的目录保持原样，旧项目目录也随之保留。
        assert!(legacy_month.join("同名").join("s.jpg").is_file());
        assert!(root.join("data").join("photos").join("测试项目").exists());
        // 点开头的文件不计入照片数。
        let b1 = data.buildings.iter().find(|b| b.id == bid1).unwrap();
        assert_eq!(b1.photos, 1);
        assert_eq!(data.stats.photos, 3);
    }

    #[test]
    fn dir_name_index_marks_sanitized_collisions_as_ambiguous() {
        let mut names = BTreeMap::new();
        names.insert(("p".to_string(), "A:B".to_string()), "id1".to_string());
        names.insert(("p".to_string(), "A?B".to_string()), "id2".to_string());
        names.insert(("p".to_string(), "普通".to_string()), "id3".to_string());
        let index = dir_name_index(&names);
        assert_eq!(index.get(&("p".to_string(), "A_B".to_string())), Some(&None));
        assert_eq!(
            index.get(&("p".to_string(), "普通".to_string())),
            Some(&Some("id3".to_string()))
        );
    }

    #[test]
    fn system_rows_dedupe_names_and_are_never_ok_with_findings() {
        let names = vec!["消火栓系统".to_string(), "消火栓系统".to_string(), "其他".to_string()];
        let finding = |id: &str, system: &str| FindingItem {
            id: id.into(),
            system: system.into(),
            desc: format!("问题{id}"),
            kind: String::new(),
            base: false,
        };
        let findings = vec![
            finding("f1", "消火栓系统"),
            finding("f2", "消火栓系统"),
            finding("f3", "应急照明"),
        ];
        let mut statuses = BTreeMap::new();
        statuses.insert(("i1".to_string(), "消火栓系统".to_string()), "正常".to_string());
        let rows = build_system_rows(&names, findings, &statuses, "i1");
        let row_names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(row_names, vec!["消火栓系统", "其他", "应急照明"], "系统名要保序去重");
        assert_eq!(rows[0].findings.len(), 2, "同一系统两条异常只出 1 行、挂 2 条");
        assert!(!rows[0].ok, "基线状态是正常，但补录了异常，就不能再显示正常");
        assert!(rows[1].ok, "没有异常也没有状态记录的系统回退为正常");
        assert!(!rows[2].ok);
        // 只有状态记录、没有异常时仍按状态判。
        let rows = build_system_rows(&["消火栓系统".to_string()], Vec::new(), &statuses, "i1");
        assert!(rows[0].ok);
        statuses.insert(("i1".to_string(), "消火栓系统".to_string()), "部分异常".to_string());
        let rows = build_system_rows(&["消火栓系统".to_string()], Vec::new(), &statuses, "i1");
        assert!(!rows[0].ok);
    }

    #[test]
    fn custom_inspection_with_same_system_findings_is_counted_once() {
        let _guard = ACTIVE_TEST_LOCK.lock().unwrap();
        set_active_project(None);
        let root = temp_dir("p0-3-dedupe");
        let import = root.join("data").join("import");
        fs::create_dir_all(&import).unwrap();
        let lines = [
            r#"{"kind":"project","id":"p1","fields":{"name":"测试项目","legacy_key":"测试项目"}}"#,
            r#"{"kind":"building","id":"b1","fields":{"name":"1号楼","project_id":"p1"}}"#,
        ];
        write_lines(&import.join("entities.ndjson"), &lines);
        let pid = Id128::derive("project", &["测试项目"]).to_hex();
        let bid = Id128::derive("building", &["测试项目", "1号楼"]).to_hex();
        {
            let mut store = seed_store(&root, 7);
            store
                .add_inspection_with_refs(
                    &itm_store::InspectionEntry {
                        id: "i-new".into(),
                        project: "测试项目".into(),
                        building: "1号楼".into(),
                        month: "2026-12".into(),
                        date: "2026-12-01".into(),
                        handling: String::new(),
                    },
                    &pid,
                    &bid,
                    None,
                )
                .unwrap();
            store.add_finding("x1", "i-new", "消火栓系统", "问题一").unwrap();
            store.add_finding("x2", "i-new", "消火栓系统", "问题二").unwrap();
        }
        let data = Dataset::load(import);
        assert!(data.error.is_none(), "{:?}", data.error);
        assert_eq!(data.inspections.len(), 1);
        let insp = &data.inspections[0];
        assert_eq!(insp.id, "i-new");
        assert!(insp.custom);
        assert_eq!(insp.systems.len(), 1, "同一系统的两条异常只能出一行：{:?}", insp.systems);
        assert_eq!(insp.finding_count(), 2, "异常数不能翻倍");
        assert_eq!(insp.abnormal_systems(), 1);
        assert_eq!(data.stats.findings, 2);
        assert_eq!(data.ledger.len(), 2, "台账行数不能翻倍");
    }

    #[test]
    fn scan_photos_skips_dot_entries_and_empty_project_key() {
        let root = temp_dir("p1-4-scan");
        let owner = root.join("p").join("2026-12").join("b");
        fs::create_dir_all(owner.join(".thumbs")).unwrap();
        fs::create_dir_all(owner.join(".notes")).unwrap();
        fs::write(owner.join("a.jpg"), b"abc").unwrap();
        fs::write(owner.join(".thumbs").join("a.jpg"), vec![0u8; 500]).unwrap();
        fs::write(owner.join(".hidden.jpg"), vec![0u8; 300]).unwrap();
        fs::write(owner.join(".notes").join("x.png"), vec![0u8; 300]).unwrap();
        fs::write(owner.join("b.txt"), b"not-an-image").unwrap();
        let (mut count, mut bytes) = (0usize, 0u64);
        scan_photos(&root.join("p"), &mut count, &mut bytes);
        assert_eq!((count, bytes), (1, 3), "缩略图缓存和点开头的文件不能计入照片数与体积");

        // 全新安装（一个项目都没有）时不能去扫「未命名」这个兜底目录。
        let _guard = ACTIVE_TEST_LOCK.lock().unwrap();
        set_active_project(None);
        let root = temp_dir("p1-4-scan-empty");
        let import = root.join("data").join("import");
        fs::create_dir_all(&import).unwrap();
        let stray = root.join("data").join("photos").join("未命名").join("2026-12").join("x");
        fs::create_dir_all(&stray).unwrap();
        fs::write(stray.join("a.jpg"), b"abc").unwrap();
        let data = Dataset::load(import);
        assert!(data.error.is_none(), "{:?}", data.error);
        assert_eq!(data.stats.photos, 0);
    }

    #[test]
    fn overlay_wins_over_stale_extra_for_baseline_findings() {
        let _guard = ACTIVE_TEST_LOCK.lock().unwrap();
        set_active_project(None);
        let root = temp_dir("p1-5-overlay");
        let import = root.join("data").join("import");
        fs::create_dir_all(&import).unwrap();
        let lines = [
            r#"{"kind":"project","id":"p1","fields":{"name":"测试项目","legacy_key":"测试项目"}}"#,
            r#"{"kind":"building","id":"b1","fields":{"name":"1号楼","project_id":"p1"}}"#,
            r#"{"kind":"inspection","id":"i1","fields":{"building_id":"b1","month":"2026-12","date":"2026-12-10","handling":""}}"#,
            r#"{"kind":"inspection_system","id":"is1","fields":{"inspection_id":"i1","system_name":"消火栓系统","status":"异常"}}"#,
            r#"{"kind":"finding","id":"f1","fields":{"inspection_system_id":"is1","desc":"基线描述一"}}"#,
            r#"{"kind":"inspection_system","id":"is2","fields":{"inspection_id":"i1","system_name":"应急照明","status":"异常"}}"#,
            r#"{"kind":"finding","id":"f2","fields":{"inspection_system_id":"is2","desc":"基线描述二"}}"#,
        ];
        write_lines(&import.join("entities.ndjson"), &lines);
        {
            let mut store = seed_store(&root, 8);
            // 早先这两条被当成「本机新增」写进了新增表。
            store.add_finding("f1", "i1", "消火栓系统", "新增表旧描述").unwrap();
            store.add_finding("f2", "i1", "应急照明", "新增表旧描述").unwrap();
            // 重新导入后它们成了基线项：用户删掉 f1、改了 f2 的描述。
            store
                .save_inspection_full(
                    "i1",
                    "",
                    "",
                    "",
                    None,
                    &[
                        itm_store::FindingSave {
                            id: "f1".into(),
                            system: String::new(),
                            desc: String::new(),
                            deleted: true,
                            overlay: true,
                        },
                        itm_store::FindingSave {
                            id: "f2".into(),
                            system: String::new(),
                            desc: "覆盖表新描述".into(),
                            deleted: false,
                            overlay: true,
                        },
                    ],
                )
                .unwrap();
        }
        let data = Dataset::load(import);
        assert!(data.error.is_none(), "{:?}", data.error);
        let insp = &data.inspections[0];
        assert_eq!(insp.finding_count(), 1);
        assert!(
            insp.systems.iter().all(|s| s.findings.iter().all(|f| f.id != "f1")),
            "已删除的基线项不能被新增表的旧记录复活"
        );
        let f2 = &insp.systems.iter().find(|s| s.name == "应急照明").unwrap().findings[0];
        assert_eq!(f2.desc, "覆盖表新描述", "新增表的旧内容不能盖掉覆盖表的修改");
        assert!(f2.base);
        // BUG-007 新语义：被移除的基线项 f1 不再直接消失，而是作为「源已删除」追溯行保留；f2 正常行不变。
        assert_eq!(data.ledger.len(), 2, "f2 正常台账行 + f1 源已删除追溯行");
        let live = data
            .ledger
            .iter()
            .find(|r| r.source_key == "anomaly:f2")
            .expect("f2 正常台账行存在");
        assert!(!live.source_deleted);
        assert_eq!(live.desc, "覆盖表新描述");
        let trace = data
            .ledger
            .iter()
            .find(|r| r.source_key == "anomaly:f1")
            .expect("f1 已删追溯行存在");
        assert!(trace.source_deleted);
        assert_eq!(trace.desc, "基线描述一");
        assert_eq!(trace.system, "消火栓系统");
    }

    #[test]
    fn cleared_visit_date_stays_cleared_after_reload() {
        let _guard = ACTIVE_TEST_LOCK.lock().unwrap();
        set_active_project(None);
        let root = temp_dir("p1-7-visit-date");
        let import = root.join("data").join("import");
        fs::create_dir_all(&import).unwrap();
        let lines = [
            r#"{"kind":"project","id":"p1","fields":{"name":"测试项目","legacy_key":"测试项目"}}"#,
            r#"{"kind":"tenant","id":"t1","fields":{"name":"某超市","project_id":"p1"}}"#,
            r#"{"kind":"tenant_visit","id":"v1","fields":{"tenant_id":"t1","month":"2026-12","date":"2026-12-11","status":"异常","advice":"","advice_src":"auto"}}"#,
        ];
        write_lines(&import.join("entities.ndjson"), &lines);
        seed_store(&root, 9)
            .save_tenant_visit_full("v1", "", "正常", "已整改", "", &[])
            .unwrap();
        let data = Dataset::load(import);
        assert!(data.error.is_none(), "{:?}", data.error);
        assert_eq!(data.visits[0].date, "", "清空的走访日期不能被基线旧值复活");
        assert_eq!(data.visits[0].status, "正常");
        assert_eq!(data.visits[0].advice, "已整改");
        assert_eq!(data.visits[0].advice_src, "auto", "记录里没写来源时保留基线来源");
    }

    #[test]
    fn cleared_project_meta_stays_cleared_but_ignore_only_keeps_baseline() {
        let _guard = ACTIVE_TEST_LOCK.lock().unwrap();
        set_active_project(None);
        let root = temp_dir("p1-7-project-meta");
        let import = root.join("data").join("import");
        fs::create_dir_all(&import).unwrap();
        let lines = [
            r#"{"kind":"project","id":"p1","fields":{"name":"测试项目","legacy_key":"测试项目","maint_unit":"联齐","maint_people":"张三","tech_lead":"李四","staff":"张三、李四"}}"#,
            r#"{"kind":"building","id":"b1","fields":{"name":"1号楼","project_id":"p1"}}"#,
        ];
        write_lines(&import.join("entities.ndjson"), &lines);
        let bid = Id128::derive("building", &["测试项目", "1号楼"]).to_hex();

        // 只动过忽略名单的项目：库里那条记录没有名称，基线信息必须原样保留。
        {
            let mut data = Dataset::load(import.clone());
            assert!(data.error.is_none(), "{:?}", data.error);
            data.set_ignored(true, "1号楼", "2026-12", true);
            data.persist_ignored().unwrap();
        }
        {
            let data = Dataset::load(import.clone());
            assert!(data.error.is_none(), "{:?}", data.error);
            assert_eq!(data.maint_unit, "联齐");
            assert_eq!(data.maint_people, "张三");
            assert_eq!(data.tech_lead, "李四");
            assert_eq!(data.staff, vec!["张三".to_string(), "李四".to_string()]);
        }

        // 保存项目信息时主动清空：以库值为准，重启后不能被基线旧值复活。
        {
            let mut data = Dataset::load(import.clone());
            data.save_project_info("测试项目", "", "", "", "").unwrap();
        }
        let reloaded = Dataset::load(import);
        assert!(reloaded.error.is_none(), "{:?}", reloaded.error);
        assert_eq!(reloaded.project_name, "测试项目");
        assert_eq!(reloaded.maint_unit, "");
        assert_eq!(reloaded.maint_people, "");
        assert_eq!(reloaded.maint_people_full, "");
        assert_eq!(reloaded.tech_lead, "");
        assert!(reloaded.staff.is_empty());
        assert!(reloaded.ignored_contains_id("2026-12", &bid, true), "保存项目信息不能动忽略名单");
    }

    #[test]
    fn ensure_staff_persists_before_updating_memory() {
        let mut data = dataset_with_store("p1-8-staff");
        data.staff = vec!["张三".to_string()];
        let before = rev();
        data.ensure_staff("李四").unwrap();
        assert!(rev() > before, "人员库变了要递增版本号，界面才会刷新整改人候选");
        assert_eq!(data.staff, vec!["张三".to_string(), "李四".to_string()]);
        let rows = data.store.as_ref().unwrap().all_project_edits().unwrap();
        let row = rows.iter().find(|r| r.legacy_key == "P").expect("应写入项目实体");
        assert_eq!(row.staff, "张三 李四");
        // 数据库没打开：报错要带出真实原因，内存名单保持不变。
        data.store = None;
        data.store_error = Some("数据库已损坏".to_string());
        let err = data.ensure_staff("王五").unwrap_err();
        assert!(err.contains("数据库已损坏"), "{err}");
        assert_eq!(data.staff, vec!["张三".to_string(), "李四".to_string()]);
    }

    #[test]
    fn rebuild_ledger_keeps_source_deleted_mark() {
        let _guard = ACTIVE_TEST_LOCK.lock().unwrap();
        set_active_project(None);
        let root = temp_dir("p1-9-source-deleted");
        let import = root.join("data").join("import");
        fs::create_dir_all(&import).unwrap();
        let lines = [
            r#"{"kind":"project","id":"p1","fields":{"name":"测试项目","legacy_key":"测试项目"}}"#,
            r#"{"kind":"building","id":"b1","fields":{"name":"1号楼","project_id":"p1"}}"#,
            r#"{"kind":"inspection","id":"i1","fields":{"building_id":"b1","month":"2026-12","date":"2026-12-10","handling":""}}"#,
            r#"{"kind":"inspection_system","id":"is1","fields":{"inspection_id":"i1","system_name":"消火栓系统","status":"异常"}}"#,
            r#"{"kind":"finding","id":"f1","fields":{"inspection_system_id":"is1","desc":"消火栓压力不足"}}"#,
        ];
        write_lines(&import.join("entities.ndjson"), &lines);
        fs::write(
            import.join("deleted_sources.ndjson"),
            r#"{"source_key":"anomaly:f1"}"#,
        )
        .unwrap();
        let mut data = Dataset::load(import);
        assert!(data.error.is_none(), "{:?}", data.error);
        let row = data.ledger.iter().find(|r| r.source_key == "anomaly:f1").unwrap();
        assert!(row.source_deleted);
        data.rebuild_ledger();
        let row = data.ledger.iter().find(|r| r.source_key == "anomaly:f1").unwrap();
        assert!(row.source_deleted, "重建台账不能抹掉「源已删除」标记");
    }

    #[test]
    fn same_named_tenants_keep_their_roster_entries_on_rename_or_delete() {
        // 同步后可能同时存在两个同名单位：按名称改名/删除只能动其中一条名册项。
        {
            let mut data = dataset_with_store("p1-11-tenant-rename");
            data.save_tenant("同名单位").unwrap();
            data.tenant_names.push("同名单位".to_string());
            data.rename_tenant("同名单位", "新名字").unwrap();
            assert_eq!(
                data.tenant_names,
                vec!["新名字".to_string(), "同名单位".to_string()],
                "改名不能把另一个同名单位从名册里抹掉"
            );
        }
        let mut data = dataset_with_store("p1-11-tenant-delete");
        data.save_tenant("同名单位").unwrap();
        data.tenant_names.push("同名单位".to_string());
        data.delete_tenant("同名单位").unwrap();
        assert_eq!(data.tenant_names, vec!["同名单位".to_string()]);
        assert_eq!(data.stats.tenants, 1, "删除一个同名单位只减一个");
    }

    #[test]
    fn safe_name_keeps_legacy_mapping_and_only_fixes_broken_inputs() {
        let uuid = Id128::derive("building", &["测试项目", "1号楼"]).to_hex();
        // 普通中文名、UUID、月份：映射结果必须与旧版完全一致，否则现有照片目录对不上。
        for unchanged in ["测试项目", "1号楼", "2026-12", uuid.as_str(), "A_B", "亳州学院南湖校区"] {
            assert_eq!(safe_name(unchanged), unchanged);
        }
        assert_eq!(safe_name("a:b"), "a_b");
        assert_eq!(safe_name("名字... "), "名字");
        assert_eq!(safe_name(""), "未命名");
        // Windows 保留设备名：原来建不出目录，补救后再次清洗结果稳定。
        for reserved in ["CON", "con", "NUL.txt", "Com1", "lpt9", "AUX", "PRN"] {
            let mapped = safe_name(reserved);
            assert!(mapped.starts_with('_'), "{reserved} -> {mapped}");
            assert_eq!(safe_name(&mapped), mapped);
        }
        assert_eq!(safe_name("COM10"), "COM10");
        // 超长名称截断并补稳定短哈希；上限以内的名称原样保留。
        let exact: String = "字".repeat(SAFE_NAME_MAX_CHARS);
        assert_eq!(safe_name(&exact), exact);
        let long = format!("{exact}再长一点");
        let mapped = safe_name(&long);
        assert!(mapped.starts_with(&exact));
        assert!(mapped.chars().count() <= SAFE_NAME_MAX_CHARS + 9);
        assert_eq!(safe_name(&long), mapped, "同一输入的映射必须稳定");
        assert_ne!(safe_name(&format!("{long}二")), mapped, "前缀相同的长名称不能撞成同一个目录");
    }

    #[test]
    fn deleting_missing_rows_is_rejected_without_ghost_tombstones() {
        let mut data = dataset_with_store("p2-13-delete-missing");
        data.stats.ledger = 5;
        data.stats.inspections = 3;
        data.stats.findings = 4;
        let before = data.store.as_ref().unwrap().op_count().unwrap();
        assert!(data.delete_manual_ledger("manual:nope").unwrap_err().contains("找不到"));
        assert!(data.delete_manual_ledger("anomaly:x").unwrap_err().contains("手工"));
        assert!(data.delete_inspection("nope").unwrap_err().contains("找不到"));
        assert!(data.delete_tenant_visit("nope").unwrap_err().contains("找不到"));
        assert_eq!(
            data.store.as_ref().unwrap().op_count().unwrap(),
            before,
            "对不存在的 id 不能写墓碑"
        );
        assert_eq!(
            (data.stats.ledger, data.stats.inspections, data.stats.findings),
            (5, 3, 4),
            "统计数不能被减错"
        );
    }

    #[test]
    fn delete_project_requires_existing_project_and_tracks_recycle_bin() {
        let _guard = ACTIVE_TEST_LOCK.lock().unwrap();
        set_active_project(None);
        let root = temp_dir("p2-13-delete-project");
        let import = root.join("data").join("import");
        fs::create_dir_all(&import).unwrap();
        let mut data = Dataset::load(import);
        assert!(data.error.is_none(), "{:?}", data.error);
        let keep = data.create_project("甲项目").unwrap();
        let gone = data.create_project("乙项目").unwrap();
        let before = data.store.as_ref().unwrap().op_count().unwrap();
        assert!(data.delete_project("不存在的key").unwrap_err().contains("找不到"));
        assert_eq!(data.store.as_ref().unwrap().op_count().unwrap(), before);

        data.delete_project(&gone).unwrap();
        assert_eq!(data.projects, vec![(keep.clone(), "甲项目".into())]);
        assert_eq!(
            data.deleted_projects,
            vec![(gone.clone(), "乙项目".into())],
            "删除后回收站列表要同步更新"
        );
        assert_eq!(data.stats.projects, 1);
        assert!(data.delete_project(&gone).unwrap_err().contains("回收站"));
        assert!(data.delete_project(&keep).unwrap_err().contains("至少保留一个项目"));
    }

    #[test]
    fn reset_library_requires_open_database() {
        let dir = temp_dir("p2-14-reset-library");
        fs::create_dir_all(&dir).unwrap();
        write_lines(
            &dir.join("problem_library.ndjson"),
            &[r#"{"phrase":"内置词","advice":"内置建议"}"#],
        );
        write_lines(&dir.join("note_library.ndjson"), &[r#"{"text":"内置备注"}"#]);
        let mut data = Dataset::empty(dir, "");
        data.error = None;
        data.store = None;
        data.store_error = Some("数据库已损坏".to_string());
        data.problem_library = vec![("本机词".into(), "建议".into())];
        data.note_library = vec!["本机备注".to_string()];
        let err = data.reset_problem_library().unwrap_err();
        assert!(err.contains("数据库已损坏"), "{err}");
        assert!(data.reset_note_library().unwrap_err().contains("数据库已损坏"));
        assert_eq!(data.problem_library, vec![("本机词".into(), "建议".into())], "没落库就不能改内存");
        assert_eq!(data.note_library, vec!["本机备注".to_string()]);
    }

    #[test]
    fn project_name_must_be_unique_and_bounded() {
        let mut data = dataset_with_store("p2-17-project-name");
        data.projects = vec![("k1".into(), "甲".into()), ("k2".into(), "乙".into())];
        data.project_key = "k1".into();
        data.deleted_projects = vec![("k9".into(), "丙".into())];
        // 新建：重名、回收站重名、超长、空名都要拦下。
        assert!(data.create_project("甲").unwrap_err().contains("同名"));
        assert!(data.create_project(" 丙 ").unwrap_err().contains("回收站"));
        assert!(data.create_project("   ").unwrap_err().contains("不能为空"));
        assert!(data.create_project(&"长".repeat(101)).unwrap_err().contains("100"));
        // 改名：与新建同一套校验。
        data.save_project_info("甲", "", "", "", "").unwrap();
        assert!(data.save_project_info("乙", "", "", "", "").unwrap_err().contains("同名"));
        assert!(data.save_project_info("丙", "", "", "", "").unwrap_err().contains("回收站"));
        assert!(data.save_project_info("", "", "", "", "").unwrap_err().contains("不能为空"));
        assert!(data.save_project_info(&"长".repeat(101), "", "", "", "").unwrap_err().contains("100"));
        let key = data.create_project(" 丁 ").unwrap();
        assert!(Id128::from_hex(&key).is_ok());
        assert_eq!(data.projects.iter().find(|(k, _)| k == &key).map(|(_, n)| n.clone()), Some("丁".into()));
    }

    #[test]
    fn project_rename_updates_display_names_in_memory_rows() {
        let mut data = dataset_with_store("p3-20-rename-propagate");
        data.projects = vec![("P".into(), "旧名".into())];
        data.project_name = "旧名".into();
        data.buildings.push(BuildingRow {
            id: "b1".into(),
            name: "1号楼".into(),
            project: "旧名".into(),
            systems: Vec::new(),
            findings: 0,
            photos: 0,
        });
        data.building_projects.insert("1号楼".into(), ("旧名".into(), "P".into()));
        data.tenant_projects.insert("某超市".into(), ("旧名".into(), "P".into()));
        data.inspections.push(InspectionRow {
            id: "i1".into(),
            custom: true,
            building_id: "b1".into(),
            building: "1号楼".into(),
            project: "旧名".into(),
            project_key: "P".into(),
            month: "2026-12".into(),
            date: "2026-12-01".into(),
            extra_dates: Vec::new(),
            systems: Vec::new(),
            photos: 0,
            handling: String::new(),
        });
        data.visits.push(TenantVisitRow {
            id: "v1".into(),
            custom: true,
            tenant_id: "t1".into(),
            tenant: "某超市".into(),
            project: "旧名".into(),
            project_key: "P".into(),
            month: "2026-12".into(),
            date: "2026-12-02".into(),
            status: "正常".into(),
            advice: String::new(),
            advice_src: String::new(),
            issues: Vec::new(),
            photos: 0,
        });
        data.save_project_info("新名", "", "", "", "").unwrap();
        assert_eq!(data.project_name, "新名");
        assert_eq!(data.projects, vec![("P".into(), "新名".into())]);
        assert_eq!(data.buildings[0].project, "新名", "楼栋行的「项目」列要跟着改");
        assert_eq!(data.project_for_building("1号楼"), ("新名".to_string(), "P".to_string()));
        assert_eq!(data.project_for_tenant("某超市").0, "新名");
        assert_eq!(data.inspections[0].project, "新名");
        assert_eq!(data.visits[0].project, "新名");
    }

    #[test]
    fn manual_ledger_and_quarantine_dedupe_still_work() {
        let _guard = ACTIVE_TEST_LOCK.lock().unwrap();
        set_active_project(None);
        let root = temp_dir("p3-19-dedupe");
        let import = root.join("data").join("import");
        fs::create_dir_all(&import).unwrap();
        write_lines(
            &import.join("entities.ndjson"),
            &[r#"{"kind":"project","id":"p1","fields":{"name":"测试项目","legacy_key":"测试项目"}}"#],
        );
        write_lines(
            &import.join("ledger_manual.ndjson"),
            &[r#"{"project":"测试项目","source_key":"manual:m1","building":"1号楼","month":"2026-12","system":"","desc":"手工一","found_date":"2026-12-01"}"#],
        );
        write_lines(
            &import.join("quarantine.ndjson"),
            &[
                r#"{"id":"q1","kind":"ledger","project":"测试项目","reason":"待确认","row":{"楼宇名称":"1号楼","来源月份":"2026-12","来源系统":"","问题描述":"手工一","发现日期":"2026-12-01"}}"#,
                r#"{"id":"q2","kind":"ledger","project":"测试项目","reason":"待确认","row":{"楼宇名称":"1号楼","来源月份":"2026-12","来源系统":"","问题描述":"隔离二","发现日期":"2026-12-02"}}"#,
            ],
        );
        let pid = Id128::derive("project", &["测试项目"]).to_hex();
        {
            let mut store = seed_store(&root, 10);
            // 与基线手工台账同一条（同 id）：只能保留一行。
            store
                .add_manual_ledger_refs(
                    &itm_store::ManualLedger {
                        id: "m1".into(),
                        project: "测试项目".into(),
                        building: "1号楼".into(),
                        month: "2026-12".into(),
                        system: String::new(),
                        desc: "手工一".into(),
                        found_date: "2026-12-01".into(),
                    },
                    &pid,
                )
                .unwrap();
            store
                .add_manual_ledger_refs(
                    &itm_store::ManualLedger {
                        id: "m2".into(),
                        project: "测试项目".into(),
                        building: "1号楼".into(),
                        month: "2026-12".into(),
                        system: String::new(),
                        desc: "手工二".into(),
                        found_date: "2026-12-03".into(),
                    },
                    &pid,
                )
                .unwrap();
        }
        let data = Dataset::load(import);
        assert!(data.error.is_none(), "{:?}", data.error);
        let manual: Vec<&str> = data
            .ledger
            .iter()
            .filter(|r| r.source_kind == LedgerSource::Manual)
            .map(|r| r.source_key.as_str())
            .collect();
        assert_eq!(manual, vec!["manual:m1", "manual:m2"]);
        // 已作为手工台账存在的隔离行不再列出。
        assert_eq!(data.quarantine_rows.len(), 1, "{:?}", data.quarantine_rows);
        assert_eq!(data.quarantine_rows[0].id, "q2");
    }

    #[test]
    fn photo_tombstone_with_path_wraps_store() {
        let mut data = dataset_with_store("photo-tombstone-at");
        let rel = "abc/2026-12/def";
        let hash_a = "a".repeat(64);
        let hash_c = "c".repeat(64);
        assert!(!data.revive_photo_if_tombstoned_at(rel, &hash_a).unwrap());
        data.record_photo_tombstone_at(rel, &hash_a).unwrap();
        assert!(!data.revive_photo_if_tombstoned_at(rel, &hash_c).unwrap(), "哈希不同不撤销");
        // 写法差异（反斜杠、开头斜杠、大写哈希）不能漏判；路径本身区分大小写，与存储层一致。
        assert!(data
            .revive_photo_if_tombstoned_at("/abc\\2026-12\\def", &hash_a.to_ascii_uppercase())
            .unwrap());
        assert!(!data.revive_photo_if_tombstoned_at(rel, &hash_a).unwrap(), "只撤销一次");
        // 不带路径的旧墓碑：任意位置的同内容照片都算命中。
        data.record_photo_tombstone(&hash_c).unwrap();
        assert!(data.revive_photo_if_tombstoned_at(rel, &hash_c).unwrap());
        // 数据库没打开：与旧方法一致。
        data.store = None;
        data.store_error = Some("数据库已损坏".to_string());
        assert!(data.record_photo_tombstone_at(rel, &hash_a).unwrap_err().contains("数据库已损坏"));
        assert!(!data.revive_photo_if_tombstoned_at(rel, &hash_a).unwrap());
    }

    struct ViewTmp(PathBuf);
    impl std::ops::Deref for ViewTmp {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for ViewTmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn view_tmp(tag: &str) -> ViewTmp {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
        fs::create_dir_all(&base).unwrap();
        let p = base.join(format!("{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        ViewTmp(p)
    }

    #[test]
    fn removed_finding_and_issue_keep_ledger_trace_with_manual_fields_on_reload() {
        let _guard = ACTIVE_TEST_LOCK.lock().unwrap();
        set_active_project(None);
        let root = view_tmp("bug007-ledger-trace");
        let import = root.join("data").join("import");
        fs::create_dir_all(&import).unwrap();
        write_lines(
            &import.join("entities.ndjson"),
            &[
                r#"{"kind":"project","id":"p1","fields":{"name":"测试项目","legacy_key":"测试项目"}}"#,
                r#"{"kind":"building","id":"b1","fields":{"name":"1号楼","project_id":"p1"}}"#,
                r#"{"kind":"inspection","id":"i-base","fields":{"building_id":"b1","month":"2026-12","date":"2026-12-10","handling":""}}"#,
                r#"{"kind":"inspection_system","id":"is-base","fields":{"inspection_id":"i-base","system_name":"消火栓系统","status":"异常"}}"#,
                r#"{"kind":"finding","id":"f-base","fields":{"inspection_system_id":"is-base","desc":"基线异常甲"}}"#,
            ],
        );

        // 建本机巡检（含 2 条异常）与走访（含 2 个问题项），并给待移除项填好人工三字段。
        {
            let mut data = Dataset::load(import.clone());
            assert!(data.error.is_none(), "{:?}", data.error);
            let pid = data.project_key.clone();
            let bid = data.buildings[0].id.clone();
            {
                let store = data.store.as_mut().unwrap();
                store
                    .save_new_inspection_atomic(
                        &itm_store::InspectionEntry {
                            id: "i-cust".into(),
                            project: "测试项目".into(),
                            building: "1号楼".into(),
                            month: "2026-12".into(),
                            date: "2026-12-15".into(),
                            handling: "跟进".into(),
                        },
                        &pid,
                        &bid,
                        None,
                        "",
                        Some(r#"["消火栓系统"]"#),
                        &[
                            itm_store::FindingSave {
                                id: "f-a".into(),
                                system: "消火栓系统".into(),
                                desc: "异常A".into(),
                                deleted: false,
                                overlay: false,
                            },
                            itm_store::FindingSave {
                                id: "f-b".into(),
                                system: "消火栓系统".into(),
                                desc: "异常B".into(),
                                deleted: false,
                                overlay: false,
                            },
                        ],
                    )
                    .unwrap();
                let tid = data.tenant_ids.get("甲食堂").cloned().unwrap_or_else(itm_store::new_entity_id);
                store
                    .save_new_tenant_visit_atomic(
                        &itm_store::TenantVisitEntry {
                            id: "v-cust".into(),
                            project: "测试项目".into(),
                            tenant: "甲食堂".into(),
                            month: "2026-12".into(),
                            date: "2026-12-16".into(),
                            status: "异常".into(),
                            advice: "整改".into(),
                        },
                        &pid,
                        &tid,
                        "",
                        &[
                            itm_store::IssueSave {
                                id: "q-a".into(),
                                desc: "问题甲".into(),
                                deleted: false,
                                overlay: false,
                            },
                            itm_store::IssueSave {
                                id: "q-b".into(),
                                desc: "问题乙".into(),
                                deleted: false,
                                overlay: false,
                            },
                        ],
                    )
                    .unwrap();
                store
                    .save_ledger_edit(
                        "anomaly:f-a",
                        &LedgerEdit {
                            remark: "已报修备注".into(),
                            repairer: "李维修".into(),
                            close_date: "2026-12-22".into(),
                        },
                    )
                    .unwrap();
                store
                    .save_ledger_edit(
                        "tenant_issue:q-a",
                        &LedgerEdit {
                            remark: "问题备注甲".into(),
                            repairer: "张整改".into(),
                            close_date: "2026-12-23".into(),
                        },
                    )
                    .unwrap();
            }
        }

        // 移除异常 A（只留 B）、基线异常 f-base（overlay 删除）与问题 q-a（只留 q-b）。
        {
            let mut data = Dataset::load(import.clone());
            let store = data.store.as_mut().unwrap();
            store
                .save_inspection_full(
                    "i-cust",
                    "2026-12-15",
                    "跟进",
                    "",
                    Some(r#"["消火栓系统"]"#),
                    &[
                        itm_store::FindingSave {
                            id: "f-a".into(),
                            system: String::new(),
                            desc: "异常A".into(),
                            deleted: true,
                            overlay: false,
                        },
                        itm_store::FindingSave {
                            id: "f-b".into(),
                            system: "消火栓系统".into(),
                            desc: "异常B".into(),
                            deleted: false,
                            overlay: false,
                        },
                    ],
                )
                .unwrap();
            store
                .save_inspection_full(
                    "i-base",
                    "2026-12-10",
                    "",
                    "",
                    None,
                    &[itm_store::FindingSave {
                        id: "f-base".into(),
                        system: String::new(),
                        desc: "基线异常甲".into(),
                        deleted: true,
                        overlay: true,
                    }],
                )
                .unwrap();
            store
                .save_tenant_visit_full(
                    "v-cust",
                    "2026-12-16",
                    "异常",
                    "整改",
                    "",
                    &[
                        itm_store::IssueSave {
                            id: "q-a".into(),
                            desc: "问题甲".into(),
                            deleted: true,
                            overlay: false,
                        },
                        itm_store::IssueSave {
                            id: "q-b".into(),
                            desc: "问题乙".into(),
                            deleted: false,
                            overlay: false,
                        },
                    ],
                )
                .unwrap();
        }

        // 重新 Dataset::load 验证台账追溯行与正常行并存。
        {
            let data = Dataset::load(import.clone());
            assert!(data.error.is_none(), "{:?}", data.error);
            let a_rows: Vec<_> = data
                .ledger
                .iter()
                .filter(|r| r.source_key == "anomaly:f-a")
                .collect();
            assert_eq!(a_rows.len(), 1, "A 台账行唯一不重复");
            let ra = a_rows[0];
            assert!(ra.source_deleted, "A 被移除后应标 source_deleted=true");
            assert_eq!(ra.source_kind, LedgerSource::Fire);
            assert_eq!(ra.source_ref, "i-cust");
            assert_eq!(ra.building, "1号楼");
            assert_eq!(ra.month, "2026-12");
            assert_eq!(ra.found_date, "2026-12-15");
            assert_eq!(ra.system, "消火栓系统", "system 空串删除 Op 不丢原系统");
            assert_eq!(ra.desc, "异常A");
            assert_eq!(ra.remark, "已报修备注");
            assert_eq!(ra.repairer, "李维修");
            assert_eq!(ra.close_date, "2026-12-22");

            let rb = data
                .ledger
                .iter()
                .find(|r| r.source_key == "anomaly:f-b")
                .expect("B 正常台账行存在");
            assert!(!rb.source_deleted);
            assert_eq!(rb.desc, "异常B");

            let rbase = data
                .ledger
                .iter()
                .find(|r| r.source_key == "anomaly:f-base")
                .expect("基线已删项也保留追溯行");
            assert!(rbase.source_deleted);
            assert_eq!(rbase.source_ref, "i-base");
            assert_eq!(rbase.system, "消火栓系统");
            assert_eq!(rbase.desc, "基线异常甲");
            assert_eq!(rbase.building, "1号楼");
            assert_eq!(rbase.month, "2026-12");
            assert_eq!(rbase.found_date, "2026-12-10");

            let rq = data
                .ledger
                .iter()
                .find(|r| r.source_key == "tenant_issue:q-a")
                .expect("已删问题项保留追溯行");
            assert!(rq.source_deleted);
            assert_eq!(rq.source_kind, LedgerSource::Tenant);
            assert_eq!(rq.source_ref, "v-cust");
            assert_eq!(rq.building, "甲食堂");
            assert_eq!(rq.month, "2026-12");
            assert_eq!(rq.found_date, "2026-12-16");
            assert_eq!(rq.desc, "问题甲");
            assert_eq!(rq.remark, "问题备注甲");
            assert_eq!(rq.close_date, "2026-12-23");
            let rqb = data
                .ledger
                .iter()
                .find(|r| r.source_key == "tenant_issue:q-b")
                .expect("问题 B 正常行存在");
            assert!(!rqb.source_deleted);

            let cust_insp = data.inspections.iter().find(|r| r.id == "i-cust").unwrap();
            assert_eq!(cust_insp.finding_count(), 1, "巡检详情里只剩 B 异常");
            let base_insp = data.inspections.iter().find(|r| r.id == "i-base").unwrap();
            assert_eq!(base_insp.finding_count(), 0, "基线巡检详情里 f-base 已移除");
            let cust_visit = data.visits.iter().find(|r| r.id == "v-cust").unwrap();
            assert_eq!(cust_visit.issues.len(), 1, "走访详情里只剩问题乙");
        }

        // 恢复 A（deleted=false）后重新加载：A 恢复为正常行，人工字段仍在且不重复。
        {
            let mut data = Dataset::load(import.clone());
            data.store
                .as_mut()
                .unwrap()
                .save_inspection_full(
                    "i-cust",
                    "2026-12-15",
                    "跟进",
                    "",
                    Some(r#"["消火栓系统"]"#),
                    &[itm_store::FindingSave {
                        id: "f-a".into(),
                        system: "消火栓系统".into(),
                        desc: "异常A".into(),
                        deleted: false,
                        overlay: false,
                    }],
                )
                .unwrap();
        }
        {
            let data = Dataset::load(import);
            let rows: Vec<_> = data
                .ledger
                .iter()
                .filter(|r| r.source_key == "anomaly:f-a")
                .collect();
            assert_eq!(rows.len(), 1);
            assert!(!rows[0].source_deleted, "恢复后回到正常行 source_deleted=false");
            assert_eq!(rows[0].remark, "已报修备注");
            assert_eq!(rows[0].close_date, "2026-12-22");
            assert_eq!(
                data.inspections.iter().find(|r| r.id == "i-cust").unwrap().finding_count(),
                2
            );
        }
    }

    #[test]
    fn empty_named_project_rows_are_filtered_out_of_projects() {
        let _guard = ACTIVE_TEST_LOCK.lock().unwrap();
        set_active_project(None);
        let root = view_tmp("bug021-empty-project-filter");
        let import = root.join("data").join("import");
        fs::create_dir_all(&import).unwrap();
        write_lines(
            &import.join("entities.ndjson"),
            &[
                r#"{"kind":"project","id":"p1","fields":{"name":"正常项目","legacy_key":"正常项目"}}"#,
                r#"{"kind":"building","id":"b1","fields":{"name":"1号楼","project_id":"p1"}}"#,
            ],
        );
        let db_path = root.join("data").join("itm.db");
        drop(Store::open(&db_path).unwrap());
        let ghost_empty = Id128::derive("project", &["ghost-empty"]).to_hex();
        let ghost_ws = Id128::derive("project", &["ghost-ws"]).to_hex();
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO project_entity(id, legacy_key, name, deleted, updated_at) VALUES(?1,'', '',0,1)",
                rusqlite::params![ghost_empty],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO project_entity(id, legacy_key, name, deleted, updated_at) VALUES(?1,'', '   ',0,2)",
                rusqlite::params![ghost_ws],
            )
            .unwrap();
        }

        let data = Dataset::load(import.clone());
        assert!(data.error.is_none(), "{:?}", data.error);
        assert!(data.projects.iter().all(|(_, n)| !n.trim().is_empty()), "projects 不含空名项");
        assert!(data.deleted_projects.iter().all(|(_, n)| !n.trim().is_empty()));
        assert_eq!(data.projects.len(), 1, "只保留真正有名项目");
        assert_eq!(data.projects[0].1, "正常项目");
        assert_ne!(data.project_key, ghost_empty);
        assert_ne!(data.project_key, ghost_ws);
        assert_eq!(data.project_name, "正常项目");
        assert_eq!(data.stats.projects, 1);

        drop(data);

        // 只有空名项目时（独立无基线数据目录）：projects 为空，project_key 不落到幽灵项目 UUID 上。
        let root_only = view_tmp("bug021-only-empty-project");
        let import_only = root_only.join("data").join("import");
        fs::create_dir_all(&import_only).unwrap();
        let db_only = root_only.join("data").join("itm.db");
        drop(Store::open(&db_only).unwrap());
        let ghost_only = Id128::derive("project", &["ghost-only"]).to_hex();
        {
            let conn = rusqlite::Connection::open(&db_only).unwrap();
            conn.execute(
                "INSERT INTO project_entity(id, legacy_key, name, deleted, updated_at) VALUES(?1,'', '',0,1)",
                rusqlite::params![ghost_only],
            )
            .unwrap();
        }
        set_active_project(Some(ghost_only.clone()));
        let data2 = Dataset::load(import_only);
        assert!(data2.projects.is_empty(), "空名幽灵项目全部过滤后列表为空");
        assert!(data2.project_key.is_empty(), "默认选中不能落到幽灵项目 key");
        assert_ne!(data2.project_key, ghost_only);
        drop(data2);
        set_active_project(None);
    }

    #[test]
    fn corrupted_identity_file_blocks_dataset_business_writes_without_writing_db() {
        let _guard = ACTIVE_TEST_LOCK.lock().unwrap();
        set_active_project(None);
        let root = view_tmp("identity-corrupt-write-guard");
        let import = root.join("data").join("import");
        fs::create_dir_all(&import).unwrap();
        write_lines(
            &import.join("entities.ndjson"),
            &[r#"{"kind":"project","id":"p1","fields":{"name":"保护测试项目","legacy_key":"保护测试项目"}}"#],
        );
        let sync_dir = root.join("data").join("sync");
        fs::create_dir_all(&sync_dir).unwrap();
        fs::write(sync_dir.join("identity.bin"), b"corrupted-identity-not-dpapi").unwrap();

        let db_path = root.join("data").join("itm.db");
        let count_sql = |sql: &str| -> i64 {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.query_row(sql, [], |r| r.get(0)).unwrap()
        };

        let mut data = Dataset::load(import.clone());
        assert!(data.error.is_none(), "{:?}", data.error);
        assert!(data.store.is_some(), "身份异常时 store 句柄仍在但不得写");
        assert!(data.store_error.is_some(), "身份损坏必须记入 store_error");
        assert!(!data.store.as_ref().unwrap().sync_enabled());
        assert!(!data.projects.is_empty(), "只读加载仍然可用");

        let op_before = count_sql("SELECT COUNT(*) FROM op_log");
        let proj_before = count_sql("SELECT COUNT(*) FROM project_entity");
        let edit_before = count_sql("SELECT COUNT(*) FROM ledger_edit");
        let lib_before = count_sql("SELECT COUNT(*) FROM library_edit");

        let check_err = |res: Result<(), String>| {
            let msg = res.unwrap_err();
            assert!(msg.contains("本机数据保护"), "{msg}");
            assert!(msg.contains("identity.bin"), "{msg}");
            assert!(msg.contains("本次修改未写入"), "{msg}");
        };
        check_err(data.create_project("保护期新建项目").map(|_| ()));
        check_err(data.save_project_info("保护期改名项目", "", "", "", ""));
        assert_eq!(data.project_name, "保护测试项目", "写失败时内存项目名不变");
        check_err(data.save_problem_library(vec![("短语".into(), "建议".into())]));
        assert!(data.problem_library.is_empty(), "写失败时内存词库不变");
        check_err(data.save_note_library(vec!["新备注".into()]));
        check_err(data.ensure_note("另一条新备注"));
        check_err(data.save_edit("anomaly:x", "备注".into(), "维修".into(), "2026-12-24".into()));
        check_err(data.persist_ignored());
        check_err(data.batch_close(&["anomaly:x".into()], "2026-12-24", "张三").map(|_| ()));
        check_err(data.record_photo_tombstone(&"a".repeat(64)));
        assert!(data.store_error.is_some());

        assert_eq!(count_sql("SELECT COUNT(*) FROM op_log"), op_before, "op_log 未被写入");
        assert_eq!(count_sql("SELECT COUNT(*) FROM project_entity"), proj_before);
        assert_eq!(count_sql("SELECT COUNT(*) FROM ledger_edit"), edit_before);
        assert_eq!(count_sql("SELECT COUNT(*) FROM library_edit"), lib_before);
        assert_eq!(count_sql("SELECT COUNT(*) FROM photo_tombstone"), 0);
        drop(data);

        // 身份仍损坏时重新加载也不会触发 ensure_initial_ops 或回填写入。
        let again = Dataset::load(import);
        assert!(again.store_error.is_some());
        drop(again);
        assert_eq!(count_sql("SELECT COUNT(*) FROM op_log"), op_before);
        assert_eq!(count_sql("SELECT COUNT(*) FROM project_entity"), proj_before);
        assert_eq!(count_sql("SELECT COUNT(*) FROM ledger_edit"), edit_before);
    }
}
