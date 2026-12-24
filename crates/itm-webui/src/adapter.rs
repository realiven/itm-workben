//! 适配层：把 itm-view 的视图模型拼成旧版 v1.5.10 前端期望的 JSON。
//!
//! 旧版前端以「项目名 / 楼栋名 / 月份」字符串为身份，新版内核用稳定 UUID。
//! 这里做单向翻译：前端传名字，适配层用 itm-view 的查找方法定位到实体，
//! 读出的字段再按旧版中文键名组装，前端无需任何改动。

use crate::bridge::{err, ok, ok_data, Request, Response};
use itm_view::{Dataset, InspectionRow, TenantVisitRow};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// 应用状态：Dataset 常驻内存，写操作后重新 load（数据量小，符合内核"投影重建"原则）。
pub struct AppState {
    pub ds: Mutex<Dataset>,
    pub data_dir: PathBuf,
    pub exports: crate::export::ExportState,
    pub sync: Option<std::sync::Arc<crate::sync_service::SyncService>>,
    /// 程序内自动更新（检查线上版本 / 下载验签安装 / 进度状态）。
    pub update: std::sync::Arc<crate::update_service::UpdateService>,
    /// 上次 reload 时看到的同步数据版本；GET 请求时发现版本变化就 reload，
    /// 让对端同步过来的数据即时可见。
    last_sync_version: std::sync::atomic::AtomicU64,
    /// 串行化整个请求处理：进程级 active_project 是全局状态，并发请求带不同项目时
    /// 会互相串项目写错数据。数据量小（文本 <1MB），串行无性能代价。
    request_lock: Mutex<()>,
    /// 通用后台任务进度（耗时操作跑在后台线程，前端按任务号轮询）。
    pub tasks: crate::tasks::TaskRegistry,
}

impl AppState {
    pub fn new(data_dir: PathBuf) -> Self {
        Self::new_inner(data_dir, crate::update_service::UpdateService::new())
    }

    /// 指定更新源的实例（测试 / 私有部署用）。
    pub fn new_with_update_url(data_dir: PathBuf, update_url: &str) -> Self {
        Self::new_inner(data_dir, crate::update_service::UpdateService::with_url(update_url))
    }

    fn new_inner(data_dir: PathBuf, update: crate::update_service::UpdateService) -> Self {
        // Dataset::load 用 import 目录的父目录定位 itm.db / photos。
        // 发布包不含 data/import，全新安装时若回退成 data_dir，界面会去读
        // <程序根>/itm.db，而同步服务读 data/itm.db，两个库永久分裂。
        // 这里保证 data/import 一定存在（空目录即可），全流程统一用 data/ 作数据根。
        let import_dir = Self::ensure_import_dir(&data_dir);
        let ds = Dataset::load(import_dir);
        // 数据根就是 data_dir 本身（itm.db / sync / photos / blobs 都在其下）。
        let sync = crate::sync_service::SyncService::new(data_dir.clone()).ok();
        Self { ds: Mutex::new(ds), data_dir, exports: crate::export::ExportState::new(), sync, update: std::sync::Arc::new(update), last_sync_version: std::sync::atomic::AtomicU64::new(0), request_lock: Mutex::new(()), tasks: crate::tasks::TaskRegistry::new() }
    }

    /// 保证 data/import 存在并返回它，避免回退到 data_dir 导致数据根错位。
    fn ensure_import_dir(data_dir: &std::path::Path) -> PathBuf {
        let import_dir = data_dir.join("import");
        if !import_dir.is_dir() {
            let _ = std::fs::create_dir_all(&import_dir);
        }
        import_dir
    }

    fn reload(&self) {
        let fresh = Dataset::load(Self::ensure_import_dir(&self.data_dir));
        if let Ok(mut ds) = self.ds.lock() {
            *ds = fresh;
        }
    }

    /// 主分派：返回 None 表示未知 API（交给调用方回 404）。
    pub fn dispatch(&self, req: &Request) -> Option<Response> {
        // 进度查询要在拿到请求锁之前处理：耗时操作本身占着锁跑，
        // 如果进度查询也排队等锁，界面就会在整段操作期间完全不动（这正是旧版看不到进度的根因）。
        if req.method == "GET" {
            if req.path == "/api/progress" {
                return Some(Response::json(200, &self.progress_api(req.q("task"))));
            }
            if req.path == "/api/tasks/recent" {
                return Some(Response::json(200, &ok_data(serde_json::json!(
                    self.tasks.recent(20).iter().map(|t| t.to_json()).collect::<Vec<_>>()
                ))));
            }
        }
        if req.path == "/api/progress/cancel" || req.path == "/api/cancel" {
            let id = if req.method == "POST" { req.b("task") } else { req.q("task") };
            let ok_cancel = self.tasks.cancel(if id.is_empty() { req.q("task") } else { id });
            return Some(Response::json(200, &ok_data(serde_json::json!({ "cancelled": ok_cancel }))));
        }
        // 同步状态/发现/探测与更新进度：只依赖各自内部的锁，不碰 Dataset 与 active_project。
        // 必须放在请求锁之外处理：发现设备要广播等 1.8 秒、探测要连 TCP、更新下载期间
        // 进度查询每 500ms 一次，放在锁内会把整个界面的请求全部堵住。
        if req.method == "GET" {
            match req.path.as_str() {
                "/api/sync2/status" => return Some(Response::json(200, &self.sync_status())),
                "/api/sync2/history" => return Some(Response::json(200, &self.sync_history())),
                "/api/sync2/peers/probe" => return Some(Response::json(200, &self.sync_probe())),
                "/api/update/status" => {
                    return Some(Response::json(200, &ok_data(self.update.status_snapshot())))
                }
                _ => {}
            }
        }
        if req.method == "POST" && req.path == "/api/sync2/discover" {
            return Some(Response::json(200, &self.sync_discover()));
        }
        if req.method == "POST" && req.path == "/api/sync2/direct/connect-addrs" {
            return Some(Response::json(200, &self.sync_connect_addrs(req)));
        }
        if req.method == "POST" && req.path == "/api/update/apply" {
            // 下载/验签/安装可能持续几十秒，放到请求锁外，避免界面其它请求排队；
            // 进度查询 /api/update/status 同样在锁外，能实时刷新。
            return Some(Response::json(200, &self.update_apply()));
        }
        // 同步进行中不拦截业务操作：用户要求界面不被锁定、可继续编辑。
        // 本地写入照常落库，notify_local_change 会在本轮同步结束后自动再推一轮。
        // 串行化整个请求：active_project 是进程级全局状态，并发请求必须顺序处理，
        // 否则请求 A 切到项目 A 后、handler 执行前被请求 B 切到项目 B，数据会写错项目。
        let _req_guard = self.request_lock.lock().unwrap_or_else(|e| e.into_inner());
        let path = req.path.as_str();
        // 后台同步拉取/推送成功后，GET 请求时自动 reload 内存视图，让对端数据即时可见。
        if req.method == "GET" {
            if let Some(sync) = &self.sync {
                let v = sync.data_version();
                if v != self.last_sync_version.load(std::sync::atomic::Ordering::SeqCst) {
                    self.reload();
                    self.last_sync_version.store(v, std::sync::atomic::Ordering::SeqCst);
                }
            }
        }
        // 读接口也要按请求的项目切换视图：前端切换项目只改 S.project 然后 render()，
        // 不会发写请求，所以必须在每个请求入口按 project/name 参数定位 Dataset。
        let wanted = if !req.q("project").is_empty() {
            req.q("project")
        } else if path == "/api/project" {
            req.q("name")
        } else if !req.b("project").is_empty() {
            req.b("project")
        } else { "" };
        if !wanted.is_empty() {
            self.ensure_project(wanted);
        }
        let result = match path {
            // ---- 会话 / 版本（启动链）----
            "/api/auth/auto" => ok_data(json!({ "token": "local", "username": "本机" })),
            "/api/version" => self.version(req),
            "/api/update/status" => ok_data(self.update.status_snapshot()),
            "/api/update/apply" => self.update_apply(),

            // ---- 项目 / 基础信息 ----
            "/api/projects" => self.projects(),
            "/api/project" => self.project(req.q("name")),
            "/api/standard" => self.standard(),
            "/api/tenant/library" => self.tenant_library(),
            "/api/note/library" => self.note_library(),

            // ---- 消防实测 ----
            "/api/months" => self.months(req.q("project")),
            "/api/records/overview" => self.records_overview(req.q("project")),
            "/api/records" => self.records(req.q("project"), req.q("month")),
            "/api/photos" => self.photos(req.q("project"), req.q("month"), req.q("building")),
            "/api/photo/months" => self.photo_months(req.q("project")),

            // ---- 承租月检 ----
            "/api/tenant/base" => self.tenant_base(req.q("project")),
            "/api/tenant/months" => self.tenant_months(req.q("project")),
            "/api/tenant/records" => self.tenant_records(req.q("project"), req.q("month")),
            "/api/tenant/photos" => self.tenant_photos(req.q("project"), req.q("month"), req.q("tenant")),

            // ---- 台账 ----
            "/api/ledger" => self.ledger(req.q("project")),

            // ---- 数据目录 / 同步（发现 → 连接 → 勾选 → 开启）----
            "/api/data/dir" => self.data_dir_api(),
            "/api/sync2/status" => self.sync_status(),
            "/api/sync2/history" => self.sync_history(),
            "/api/sync2/config/save" => self.sync_config_save(req),
            "/api/sync2/discover" => self.sync_discover(),
            "/api/sync2/connect" => self.sync_connect(req),
            "/api/sync2/peer/sync" => self.sync_peer_sync(req),
            "/api/sync2/direct/connect-addrs" => self.sync_connect_addrs(req),
            "/api/sync2/run" => self.sync_run(req),
            "/api/sync2/pause" => self.sync_pause(req),
            "/api/sync2/peers/probe" => self.sync_probe(),
            "/api/sync2/peer/remove" => self.sync_peer_remove(req),
            "/api/sync2/pair/confirm" => self.sync_pair_confirm(req),

            // ---- 写操作：项目 / 楼栋 / 承租 / 忽略 ----
            "/api/project/create" => self.project_create(req),
            "/api/project/save" => self.project_save(req),
            "/api/project/rename" => self.project_rename(req),
            "/api/project/delete" => self.project_delete(req),
            "/api/project/staff/add" => self.staff_add(req),
            "/api/ignore/set" => self.ignore_set(req),
            "/api/merge" => self.merge_buildings(req),
            "/api/tenant/base/save" => self.tenant_base_save(req),
            "/api/tenant/rename" => self.tenant_rename(req),

            // ---- 写操作：记录（消防实测 / 承租月检）----
            "/api/record/save" => self.record_save(req),
            "/api/record/delete" => self.record_delete(req),
            "/api/tenant/records/save" => self.tenant_records_save(req),
            "/api/tenant/record/delete" => self.tenant_record_delete(req),

            // ---- 写操作：楼栋 / 照片 ----
            "/api/building/save" => self.building_save(req),
            "/api/photo/upload" => self.photo_upload(req),
            "/api/photo/delete" => self.photo_delete(req),
            "/api/photo/clear" => self.photo_clear(req),
            "/api/tenant/photo/upload" => self.tenant_photo_upload(req),
            "/api/tenant/photo/delete" => self.tenant_photo_delete(req),

            // ---- 写操作：台账 ----
            "/api/ledger/save" => self.ledger_save(req),
            "/api/ledger/delete" => self.ledger_delete(req),
            "/api/ledger/batch" => self.ledger_batch(req),
            "/api/ledger/import_rows" => self.ledger_import_rows(req),

            // ---- 写操作：词库 ----
            "/api/tenant/library/save" => self.tenant_library_save(req),
            "/api/note/library/save" => self.note_library_save(req),

            // ---- 导出（4 类报告 + 照片包 + 进度）----
            "/api/export/word" => self.export_fire_word(req),
            "/api/tenant/export/word" => self.export_tenant_word(req),
            "/api/tenant/export/ledger" => self.export_tenant_ledger_docx(req),
            "/api/tenant/export/ledger-xlsx" => self.export_tenant_ledger_xlsx(req),
            "/api/ledger/export" => self.export_ledger_xlsx(req),
            "/api/export/photos" => self.export_photos(req),
            "/api/export/progress" => self.exports.progress(req.q("task")),
            "/api/export/cancel" => {
                let id = req.b("task");
                let _ = self.exports.cancel(&id);
                let b = self.tasks.cancel(&id);
                ok_data(json!({ "cancelled": b }))
            }
            "/api/outputs/list" => self.exports.list_outputs(&self.data_dir),
            "/api/outputs/download-copy" => self.download_copy(req),
            "/api/outputs/reveal" => self.outputs_reveal(req),
            "/api/file/open" => self.file_open(req),
            "/api/file/reveal" => self.file_reveal(req),
            "/api/ledger/import_xlsx" => self.ledger_import_xlsx(req),

            // ---- 备份 / 恢复 / 回收站 / 日志 / 数据体检 ----
            "/api/backup/save-to" => self.backup_save_to(req),
            "/api/restore" => self.restore_from_zip(req),
            "/api/trash/list" => self.trash_list(),
            "/api/trash/restore" => self.trash_restore(req),
            "/api/trash/purge" => self.trash_purge(req),
            "/api/data/suspects" => self.suspects(),
            "/api/log/tail" => self.log_tail(req),
            "/api/log/open" => self.log_open(),
            "/api/downloads/default" => self.downloads_default(),
            "/api/downloads/list" => self.downloads_list(),
            "/api/pick-folder" => self.pick_folder(),

            // ---- 写操作：数据目录 / 文件 ----
            "/api/data/reveal" => self.reveal(req),
            "/api/downloads/open" => ok(),
            "/api/shortcut/create" => {
                match crate::shortcut::ensure_desktop_shortcut(
                    &self.data_dir,
                    env!("CARGO_PKG_VERSION"),
                    true,
                ) {
                    true => ok(),
                    false => err("创建桌面快捷方式失败（桌面不可写或被安全软件拦截）"),
                }
            },

            _ => return None,
        };
        // 所有写操作后统一刷新内存视图（投影重建）：保证下一次读能看到刚才的写入。
        // 排除纯查询/进度/同步控制类 POST（它们不构成业务数据变化）。
        if req.method == "POST" && !matches!(path,
            "/api/export/progress" | "/api/update/status" | "/api/update/apply" | "/api/sync2/peers/probe"
            | "/api/sync2/run" | "/api/sync2/config/save" | "/api/sync2/pause"
            | "/api/sync2/discover" | "/api/sync2/connect" | "/api/sync2/peer/sync"
            | "/api/sync2/direct/connect-addrs"
            | "/api/sync2/pair/confirm" | "/api/sync2/peer/remove"
        ) {
            // 只有写入成功才重建内存视图：失败（校验不通过等）没有改动数据，省掉一次全量加载。
            if result.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                self.reload();
                // 业务数据落盘后事件驱动通知对端（150ms 去抖，空闲零开销；局域网优先）。
                if let Some(sync) = &self.sync {
                    sync.notify_local_change();
                }
            }
        }
        Some(Response::json(200, &result))
    }

    /// 进度快照：前端 200–400ms 轮询。任务不存在时返回 running=false 的空快照，
    // 前端据此判定“还没登记”或“已结束”。
    fn progress_api(&self, task: &str) -> Value {
        let snapshot = if task.is_empty() {
            None
        } else {
            self.tasks.snapshot(task)
        };
        match snapshot {
            Some(s) => s.to_json(),
            None => serde_json::json!({
                "task": task,
                "label": "",
                "running": false,
                "state": "idle",
                "phase": "",
                "percent": null,
                "details": [],
                "error": null,
                "retryable": false,
                "cancelled": false,
                "elapsed_secs": 0,
                "result": null,
            }),
        }
    }

    // ===== 会话 / 版本 =====
    fn version(&self, req: &Request) -> Value {
        let current = env!("CARGO_PKG_VERSION").to_string();
        // 只有显式 ?check=1 才联网查线上版本（页面存活探测每 15 秒调一次不带 check）。
        // 联网放到后台线程：绝不能占着 request_lock 等网络，否则界面所有请求都会排队转圈。
        let want_check = matches!(req.q("check"), "1" | "true" | "TRUE" | "True");
        let mut checking = false;
        let latest_real = if want_check {
            match self.update.latest_version_async() {
                crate::update_service::VersionCheck::Ready(v) => v,
                crate::update_service::VersionCheck::Pending => {
                    checking = true;
                    None
                }
            }
        } else {
            None
        };
        // 查不到线上版本时不能谎称“已是最新”：单独标记 update_reachable=false。
        // 后台还在查时保持 null，前端看到 checking=true 会继续轮询直到有结果。
        let reachable = if want_check && !checking {
            json!(latest_real.is_some())
        } else {
            Value::Null
        };
        // 线上版本不比当前新（例如本机是更新的开发版）时按“已是最新”返回，
        // 避免前端把旧版本当成新版本提示“立即更新”。
        let latest = match latest_real {
            Some(l) if itm_sync::update::version_newer(&l, &current) => l,
            _ => current.clone(),
        };
        ok_data(json!({
            "current": current,
            "latest": latest,
            "channel": "stable",
            "update_configured": true,
            "update_reachable": reachable,
            "checking": checking,
            "data_version": 21,
            "data_version_supported": true,
            "isolated": false
        }))
    }

    /// 自动更新：暂停同步 → 下载并验签 → 安装 → 拉起新进程 → 响应后退出当前进程。
    fn update_apply(&self) -> Value {
        let current = env!("CARGO_PKG_VERSION");
        // 兜底：即使前端没先调暂停接口，更新一开始也由后端停住自动同步，
        // 避免替换程序与同步写 data 叠在一起。
        if let Some(sync) = &self.sync {
            sync.set_paused(true);
        }
        let root = self.data_dir.parent().unwrap_or(&self.data_dir);
        let resume_sync = || {
            if let Some(sync) = &self.sync {
                sync.set_paused(false);
            }
        };
        match self.update.apply(root, current) {
            Ok((cur, latest, true)) => {
                // 先拉起新进程（它带 --wait-pid 等本进程退出再初始化，不会抢同步端口）；
                // 拉不起来就立刻回滚已替换的文件并恢复同步，别把用户晾在坏版本上。
                if let Err(e) = crate::update_service::spawn_new_process() {
                    let _ = itm_sync::update::rollback_pending(root);
                    self.update.clear_restarting();
                    resume_sync();
                    return err(format!("启动新版本失败：{e}"));
                }
                crate::update_service::schedule_exit();
                ok_data(json!({ "current": cur, "latest": latest, "restarting": true }))
            }
            Ok((cur, latest, false)) => {
                resume_sync();
                ok_data(json!({ "current": cur, "latest": latest, "restarting": false }))
            }
            Err(e) => {
                // 更新失败必须恢复同步，否则用户之后的保存都不会再自动同步。
                resume_sync();
                err(e)
            }
        }
    }

    // ===== 项目 =====
    fn projects(&self) -> Value {
        let ds = self.ds.lock().unwrap();
        let names: Vec<String> = ds.projects.iter().map(|(_, n)| n.clone()).collect();
        ok_data(json!(names))
    }

    fn project(&self, name: &str) -> Value {
        let ds = self.ds.lock().unwrap();
        let (_, pname) = ds
            .projects
            .iter()
            .find(|(_, n)| n == name)
            .cloned()
            .unwrap_or_else(|| (ds.project_key.clone(), ds.project_name.clone()));
        if pname.is_empty() {
            return err("项目不存在");
        }
        // 楼栋 + 系统清单
        let mut buildings = Vec::new();
        for b in ds.buildings.iter().filter(|b| b.project == pname) {
            let systems: Vec<Value> = b
                .systems
                .iter()
                .map(|s| json!({ "名称": s }))
                .collect();
            buildings.push(json!({ "名称": b.name, "系统": systems }));
        }
        // 忽略楼栋 / 单位（按月份）
        let mut ignored_buildings: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut ignored_tenants: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (kk, months) in &ds.ignored {
            let mut it = kk.splitn(2, '|');
            let kind = it.next().unwrap_or("");
            let id = it.next().unwrap_or("");
            // 前端按名称匹配忽略名单，必须把稳定 ID 反查回显示名。
            let nm = if kind == "B" {
                ds.buildings.iter().find(|b| b.id == id).map(|b| b.name.clone()).unwrap_or_else(|| id.to_string())
            } else {
                ds.tenant_ids.iter().find(|(_, tid)| tid.as_str() == id).map(|(n, _)| n.clone()).unwrap_or_else(|| id.to_string())
            };
            for m in months {
                let target = if kind == "B" { &mut ignored_buildings } else { &mut ignored_tenants };
                target.entry(m.clone()).or_default().push(nm.clone());
            }
        }
        let staff = ds.staff.clone();
        ok_data(json!({
            "项目名称": pname,
            "维保单位": ds.maint_unit,
            "维保人员": ds.maint_people,
            "技术负责人": ds.tech_lead,
            "楼栋": buildings,
            "人员库": staff,
            "忽略楼栋": ignored_buildings,
            "忽略单位": ignored_tenants
        }))
    }

    fn standard(&self) -> Value {
        let bytes = include_bytes!("../assets/standards.json");
        match serde_json::from_slice::<Value>(bytes) {
            Ok(v) => ok_data(v),
            Err(_) => ok_data(json!({})),
        }
    }

    fn tenant_library(&self) -> Value {
        let ds = self.ds.lock().unwrap();
        let rules: Vec<Value> = ds.problem_library.iter().map(|(p, a)| json!([p, a])).collect();
        ok_data(json!(rules))
    }

    fn note_library(&self) -> Value {
        let ds = self.ds.lock().unwrap();
        ok_data(json!(ds.note_library))
    }

    // ===== 消防实测 =====
    fn months(&self, project: &str) -> Value {
        let ds = self.ds.lock().unwrap();
        let mut months: Vec<String> = ds
            .inspections
            .iter()
            .map(|r| r.month.clone())
            .collect();
        months.sort();
        months.dedup();
        ok_data(json!(months))
    }

    fn records_overview(&self, project: &str) -> Value {
        let ds = self.ds.lock().unwrap();
        let mut out = Map::new();
        for r in ds.inspections.iter() {
            let month = &r.month;
            let bname = &r.building;
            // 与旧版一致：类型和描述都为空的异常项不计入异常数。
            let count_valid = |s: &itm_view::SystemRow| {
                s.findings.iter().filter(|f| !f.system.trim().is_empty() || !f.desc.trim().is_empty()).count()
            };
            let abn: usize = r.systems.iter().map(count_valid).sum();
            let photos = list_photo_files(&ds.inspection_photo_dir(r)).len();
            let mut systems = Map::new();
            for s in &r.systems {
                let n = count_valid(s);
                if n > 0 {
                    systems.insert(s.name.clone(), json!(n));
                }
            }
            let month_map = out
                .entry(month.clone())
                .or_insert_with(|| Value::Object(Map::new()));
            month_map[bname] = json!({ "abn": abn, "photos": photos, "systems": systems });
        }
        ok_data(Value::Object(out))
    }

    fn records(&self, project: &str, month: &str) -> Value {
        let ds = self.ds.lock().unwrap();
        let mut out = Map::new();
        for r in ds.inspections.iter().filter(|r| r.month == month) {
            let photos = list_photo_files(&ds.inspection_photo_dir(r));
            let systems: Vec<Value> = r
                .systems
                .iter()
                .map(|s| {
                    let findings: Vec<Value> = s
                        .findings
                        .iter()
                        // 前端用 a['类型'] || a['描述'] 显示问题文本；内核里 f.desc 才是问题内容，
                        // f.system 是归属系统名（已在 系统[].名称 体现），不要放进来冒充异常文本。
                        .map(|f| json!({ "类型": f.desc, "描述": f.desc, "id": f.id }))
                        .collect();
                    json!({
                        "名称": s.name,
                        "状态": if s.findings.is_empty() { "正常" } else { "部分异常" },
                        "异常": findings
                    })
                })
                .collect();
            let mut rec = json!({
                "日期": r.date,
                "补测日期": r.extra_dates,
                "照片": photos,
                "系统": systems,
                "处理情况": r.handling
            });
            rec["_photos"] = json!(photos);
            out.insert(r.building.clone(), rec);
        }
        ok_data(Value::Object(out))
    }

    fn photos(&self, project: &str, month: &str, building: &str) -> Value {
        let ds = self.ds.lock().unwrap();
        let files = ds
            .inspections
            .iter()
            .find(|r| r.month == month && r.building == building)
            .map(|r| list_photo_files(&ds.inspection_photo_dir(r)))
            .unwrap_or_default();
        ok_data(json!(files))
    }

    fn photo_months(&self, project: &str) -> Value {
        let ds = self.ds.lock().unwrap();
        let mut months: Vec<String> = ds
            .inspections
            .iter()
            .filter(|r| !list_photo_files(&ds.inspection_photo_dir(r)).is_empty())
            .map(|r| r.month.clone())
            .collect();
        months.sort();
        months.dedup();
        ok_data(json!(months))
    }

    // ===== 承租月检 =====
    fn tenant_base(&self, project: &str) -> Value {
        let ds = self.ds.lock().unwrap();
        let mut ignored: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (kk, months) in &ds.ignored {
            let mut it = kk.splitn(2, '|');
            if it.next() == Some("T") {
                let id = it.next().unwrap_or("");
                // 反查单位名（前端按名称匹配）
                let nm = ds.tenant_ids.iter().find(|(_, tid)| tid.as_str() == id)
                    .map(|(n, _)| n.clone()).unwrap_or_else(|| id.to_string());
                for m in months {
                    ignored.entry(m.clone()).or_default().push(nm.clone());
                }
            }
        }
        ok_data(json!({
            "承租单位": ds.tenant_names,
            "检查问题项": [],
            "内置库新增": 0,
            "忽略单位": ignored
        }))
    }

    fn tenant_months(&self, project: &str) -> Value {
        let ds = self.ds.lock().unwrap();
        let mut months: Vec<String> = ds.visits.iter().map(|v| v.month.clone()).collect();
        months.sort();
        months.dedup();
        ok_data(json!(months))
    }

    fn tenant_records(&self, project: &str, month: &str) -> Value {
        let ds = self.ds.lock().unwrap();
        let mut out = Map::new();
        for v in ds.visits.iter().filter(|v| v.month == month) {
            let photos = list_photo_files(&ds.tenant_photo_dir(v));
            let problems: Vec<Value> = v.issues.iter().map(|i| json!(i.desc)).collect();
            let mut rec = json!({
                "日期": v.date,
                "状态": v.status,
                "问题项": problems,
                "整改建议": v.advice,
                "整改建议来源": v.advice_src,
                "照片": photos
            });
            rec["_photos"] = json!(photos);
            out.insert(v.tenant.clone(), rec);
        }
        ok_data(Value::Object(out))
    }

    fn tenant_photos(&self, project: &str, month: &str, tenant: &str) -> Value {
        let ds = self.ds.lock().unwrap();
        let files = ds
            .visits
            .iter()
            .find(|v| v.month == month && v.tenant == tenant)
            .map(|v| list_photo_files(&ds.tenant_photo_dir(v)))
            .unwrap_or_default();
        ok_data(json!(files))
    }

    // ===== 台账 =====
    fn ledger(&self, project: &str) -> Value {
        let ds = self.ds.lock().unwrap();
        let records: Vec<Value> = ds
            .ledger
            .iter()
            .map(|r| {
                {
                    // 手工条目没有来源实体：来源="手工"，且不写来源键/来源ID（否则前端
                    // 会误判为来源条目，锁死事实字段并显示无效的"去来源修改"按钮）。
                    let is_manual = r.source_kind == itm_view::LedgerSource::Manual;
                    let mut row = json!({
                        "id": r.source_key,
                        "发现日期": r.found_date,
                        "楼宇名称": r.building,
                        "问题描述": r.desc,
                        "销号日期": r.close_date,
                        "维修人员": r.repairer,
                        "备注": r.remark,
                        "来源": if is_manual { "手工" } else { r.source_kind.label() },
                        "源已删除": r.source_deleted,
                        "月份": r.month
                    });
                    if !is_manual {
                        row["来源ID"] = json!(r.source_ref);
                        row["来源键"] = json!(r.source_key);
                        row["来源月份"] = json!(r.month);
                        row["来源系统"] = json!(r.system);
                        row["来源记录"] = json!(r.source_ref);
                    }
                    row
                }
            })
            .collect();
        let staff = ds.staff.clone();
        ok_data(json!({
            "记录": records,
            "元数据": {
                "楼栋": ds.buildings.iter().map(|b| b.name.clone()).collect::<Vec<_>>(),
                "承租单位": ds.tenant_names,
                "人员库": staff
            },
            "统计": {
                "总数": ds.ledger.len(),
                "已销号": ds.ledger.iter().filter(|r| !r.close_date.is_empty()).count(),
                "未销号": ds.ledger.iter().filter(|r| r.close_date.is_empty()).count(),
                "源记录已删除": ds.ledger.iter().filter(|r| r.source_deleted).count()
            }
        }))
    }

    // ===== 数据目录 / 同步状态 =====
    fn data_dir_api(&self) -> Value {
        let root = self.data_dir.parent().unwrap_or(&self.data_dir);
        ok_data(json!({
            "root": root.to_string_lossy(),
            "data": self.data_dir.to_string_lossy(),
            "outputs": root.join("outputs").to_string_lossy(),
            "downloads": root.join("downloads").to_string_lossy(),
            "updates": root.join("data").join("updates").to_string_lossy()
        }))
    }

    fn sync(&self) -> Result<&std::sync::Arc<crate::sync_service::SyncService>, Value> {
        self.sync.as_ref().ok_or_else(|| err("同步服务未初始化"))
    }

    fn sync_status(&self) -> Value {
        match self.sync() {
            Ok(s) => ok_data(s.status_json()),
            Err(e) => e,
        }
    }

    fn sync_history(&self) -> Value {
        match self.sync() {
            Ok(s) => ok_data(s.history_json()),
            Err(e) => e,
        }
    }

    fn sync_config_save(&self, req: &Request) -> Value {
        let s = match self.sync() { Ok(s) => s, Err(e) => return e };
        let mut cfg = s.config.lock().unwrap().clone();
        if let Some(v) = req.body.get("enabled").and_then(|v| v.as_bool()) { cfg.enabled = v; }
        if let Some(v) = req.body.get("auto_discover").and_then(|v| v.as_bool()) { cfg.auto_discover = v; }
        if let Some(v) = req.body.get("sync_photos").and_then(|v| v.as_bool()) { cfg.sync_photos = v; }
        if let Some(arr) = req.body.get("manual_peers").and_then(|v| v.as_array()) {
            cfg.manual_peers = arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect();
        }
        match s.apply_config(cfg) {
            Ok(()) => ok_data(s.status_json()),
            Err(e) => err(format!("设置已保存，但同步服务启动失败：{e}")),
        }
    }

    /// 第 1 步：只广播发现附近设备，不自动连接/配对。
    fn sync_discover(&self) -> Value {
        let s = match self.sync() { Ok(s) => s, Err(e) => return e };
        match s.rediscover() {
            Ok(peers) => {
                let arr: Vec<Value> = peers.iter().map(|p| json!({
                    "name": p.name, "addr": p.addr, "device_id": crate::sync_service::hex16(&p.device_id),
                    "tcp_port": p.tcp_port, "machine": p.machine, "auto_pair": p.auto_pair,
                    "paired": s.is_paired(&p.device_id)
                })).collect();
                ok_data(json!({ "names": peers.iter().map(|p| p.name.clone()).collect::<Vec<_>>(), "peers": arr }))
            }
            Err(e) => err(e),
        }
    }

    /// 第 2 步：连接一台设备（Noise XX 握手 + SAS 配对，不传业务数据）。
    fn sync_connect(&self, req: &Request) -> Value {
        let s = match self.sync() { Ok(s) => s, Err(e) => return e };
        let addr = req.b("addr").trim().to_string();
        if addr.is_empty() { return err("请先选择要连接的设备"); }
        let svc = s.clone();
        let bg_addr = addr.clone();
        std::thread::spawn(move || {
            if let Err(e) = svc.connect_peer(&bg_addr) {
                svc.push_history_text("连接失败", &e);
            }
        });
        ok_data(json!({ "started": true, "addr": addr }))
    }

    /// 第 3 步：勾选/取消勾选某台已配对设备是否参与同步。
    fn sync_peer_sync(&self, req: &Request) -> Value {
        let s = match self.sync() { Ok(s) => s, Err(e) => return e };
        let device = req.b("device").trim().to_string();
        let sync = req.body.get("sync").and_then(|v| v.as_bool()).unwrap_or(false);
        if device.is_empty() { return err("缺少设备标识"); }
        match s.set_peer_sync(&device, sync) {
            Ok(()) => ok_data(s.status_json()),
            Err(e) => err(e),
        }
    }

    fn sync_connect_addrs(&self, req: &Request) -> Value {
        let s = match self.sync() { Ok(s) => s, Err(e) => return e };
        ok_data(s.connect_manual_addrs(&req.b("addrs")))
    }

    fn sync_run(&self, req: &Request) -> Value {
        let s = match self.sync() { Ok(s) => s, Err(e) => return e };
        let addr = req.b("addr").to_string();
        // 同步可能持续数秒到数十秒，放到后台线程执行，接口立即返回，进度由 status 轮询。
        let svc = s.clone();
        std::thread::spawn(move || {
            if addr.is_empty() {
                svc.user_sync_now();
            } else {
                let _ = svc.sync_now(&addr);
            }
        });
        ok_data(json!({ "started": true }))
    }

    fn sync_pause(&self, req: &Request) -> Value {
        let s = match self.sync() { Ok(s) => s, Err(e) => return e };
        let paused = req.body.get("paused").and_then(|v| v.as_bool()).unwrap_or(false);
        s.set_paused(paused);
        ok_data(s.status_json())
    }

    fn sync_probe(&self) -> Value {
        let s = match self.sync() { Ok(s) => s, Err(e) => return e };
        ok_data(json!({ "results": s.probe_addrs() }))
    }

    fn sync_peer_remove(&self, req: &Request) -> Value {
        let s = match self.sync() { Ok(s) => s, Err(e) => return e };
        match s.remove_peer(req.b("addr")) {
            Ok(()) => ok_data(s.status_json()),
            Err(e) => err(e),
        }
    }

    fn sync_pair_confirm(&self, req: &Request) -> Value {
        let s = match self.sync() { Ok(s) => s, Err(e) => return e };
        match s.confirm_pairing(req.b("token")) {
            Ok(()) => ok(),
            Err(e) => err(e),
        }
    }

    // ===== 导出 =====

    fn export_fire_word(&self, req: &Request) -> Value {
        let project = req.b("project");
        let month = req.b("month");
        let task = req.b("task");
        // 前端传 null（全套）或数组 ['summary','overview'] / ['detail','photos']。
        let sections = match req.body.get("sections").and_then(|v| v.as_array()) {
            Some(arr) if arr.iter().any(|v| v.as_str() == Some("summary")) => "summary",
            Some(arr) if arr.iter().any(|v| v.as_str() == Some("detail")) => "detail",
            _ => "all",
        };
        let handle = self.tasks.begin(&task, "导出实测记录报告");
        let mut progress = task_progress(&handle);
        let ds = self.ds.lock().unwrap();
        let result = self.exports.fire_report(&ds, &self.data_dir, &project, &month, sections, &task, &mut progress);
        settle(&handle, &result);
        result
    }

    fn export_tenant_word(&self, req: &Request) -> Value {
        let project = req.b("project");
        let month = req.b("month");
        let sort = req.b("sort");
        let task = req.b("task");
        let handle = self.tasks.begin(&task, "导出承租单位月检查报告");
        let mut progress = task_progress(&handle);
        let ds = self.ds.lock().unwrap();
        let result = self.exports.tenant_report(&ds, &self.data_dir, &project, &month, sort, &task, &mut progress);
        settle(&handle, &result);
        result
    }

    fn export_tenant_ledger_docx(&self, req: &Request) -> Value {
        let project = req.b("project");
        let month = req.b("month");
        let sort = req.b("sort");
        let task = req.b("task");
        let handle = self.tasks.begin(&task, "导出校园隐患台账 Word");
        let mut progress = task_progress(&handle);
        let ds = self.ds.lock().unwrap();
        let result = self.exports.tenant_ledger_docx(&ds, &self.data_dir, &project, &month, sort, &task, &mut progress);
        settle(&handle, &result);
        result
    }

    fn export_tenant_ledger_xlsx(&self, req: &Request) -> Value {
        let project = req.b("project");
        let month = req.b("month");
        let sort = req.b("sort");
        let task = req.b("task");
        let handle = self.tasks.begin(&task, "导出校园隐患台账 Excel");
        let mut progress = task_progress(&handle);
        let ds = self.ds.lock().unwrap();
        let result = self.exports.tenant_ledger_xlsx(&ds, &self.data_dir, &project, &month, sort, &task, &mut progress);
        settle(&handle, &result);
        result
    }

    fn export_ledger_xlsx(&self, req: &Request) -> Value {
        let project = req.b("project");
        let task = req.b("task");
        // 前端传的 ids 是「要导出的行 id 列表」；空 = 没有可导出的数据（旧版语义）。
        let ids: Vec<String> = req.body.get("ids").and_then(|v| v.as_array()).map(|a| {
            a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect()
        }).unwrap_or_default();
        if ids.is_empty() { return err("当前筛选没有可导出的数据"); }
        let handle = self.tasks.begin(&task, "导出隐患台账 Excel");
        let mut progress = task_progress(&handle);
        let ds = self.ds.lock().unwrap();
        let result = self.exports.ledger_xlsx(&ds, &self.data_dir, &project, Some(&ids), &task, &mut progress);
        settle(&handle, &result);
        result
    }

    fn export_photos(&self, req: &Request) -> Value {
        let project = req.b("project");
        let month = req.b("month");
        let kind = req.b("kind");
        let task = req.b("task");
        let handle = self.tasks.begin(&task, "导出照片包");
        let mut progress = task_progress(&handle);
        let ds = self.ds.lock().unwrap();
        let result = self.exports.photos_zip(&ds, &self.data_dir, &project, &month, &kind, &task, &mut progress, &|| self.tasks.is_cancelled(&task));
        settle(&handle, &result);
        result
    }

    // ===== 文件打开 / 定位（对齐旧版白名单口径）=====

    /// 白名单：只允许 outputs 内、downloads 内、或下载日志登记过的绝对路径。
    fn allow_user_file(&self, raw: &str) -> Option<PathBuf> {
        if raw.trim().is_empty() { return None; }
        let p = PathBuf::from(raw);
        if !p.is_absolute() { return None; }
        let canon = std::fs::canonicalize(&p).ok()?;
        if !canon.is_file() { return None; }
        let outputs = self.data_dir.parent().unwrap_or(&self.data_dir).join("outputs");
        let downloads = self.data_dir.parent().unwrap_or(&self.data_dir).join("downloads");
        if outputs.canonicalize().map(|d| canon.starts_with(d)).unwrap_or(false) { return Some(canon); }
        if downloads.canonicalize().map(|d| canon.starts_with(d)).unwrap_or(false) { return Some(canon); }
        // 下载日志登记过的路径（相等比较）
        let log = self.data_dir.join(".sync").join("downloads.json");
        if let Ok(text) = std::fs::read_to_string(&log) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                if let Some(arr) = v.as_array() {
                    for item in arr {
                        if let Some(s) = item.get("path").and_then(|x| x.as_str()) {
                            if let Ok(c) = std::fs::canonicalize(s) {
                                if c == canon { return Some(canon); }
                            }
                        }
                    }
                }
            }
        }
        None
    }

    fn outputs_reveal(&self, req: &Request) -> Value {
        let file = req.b("file");
        let pure = Path::new(&file).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        if file.is_empty() || pure != file { return err("文件名不正确"); }
        let path = self.data_dir.parent().unwrap_or(&self.data_dir).join("outputs").join(&file);
        match reveal_in_explorer(&path) {
            Ok(()) => ok(),
            Err(e) => err(e),
        }
    }

    fn file_open(&self, req: &Request) -> Value {
        match self.allow_user_file(req.b("path")) {
            Some(p) => match open_file_default(&p) {
                Ok(()) => ok(),
                Err(e) => err(format!("打开文件失败：{e}")),
            },
            None => err("文件不在可打开的位置"),
        }
    }

    fn file_reveal(&self, req: &Request) -> Value {
        match self.allow_user_file(req.b("path")) {
            Some(p) => match reveal_in_explorer(&p) {
                Ok(()) => ok(),
                Err(e) => err(e),
            },
            None => err("文件不在可定位的位置"),
        }
    }

    fn download_copy(&self, req: &Request) -> Value {
        let file = req.b("file");
        let dir = req.b("dir");
        let name = req.b("name");
        if file.is_empty() || file.contains('/') || file.contains('\\') || file.contains("..") {
            return err("文件名不正确");
        }
        let custom = if name.is_empty() { file.to_string() } else { name.to_string() };
        if custom.contains('/') || custom.contains('\\') || custom.contains("..") {
            return err("保存文件名不正确");
        }
        let root = self.data_dir.parent().unwrap_or(&self.data_dir);
        let src = root.join("outputs").join(&file);
        let target_dir = if dir.is_empty() { root.join("downloads") } else { PathBuf::from(dir) };
        if !src.is_file() { return err("文件不存在，可能已被移动或删除"); }
        let dest = unique_path(&target_dir, &custom);
        let size = match std::fs::copy(&src, &dest) {
            Ok(n) => n,
            Err(e) => return err(e.to_string()),
        };
        // 登记下载记录，让 file/open|reveal 白名单认得这个自选目录里的副本。
        record_download(&self.data_dir, &custom, &dest, size as u64);
        ok_data(json!({
            "filename": dest.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or(custom),
            "path": dest.to_string_lossy(),
            "size": size
        }))
    }

    // ===== 写操作：通用辅助 =====

    /// 按旧版前端传来的项目名，把 Dataset 切到对应项目（内部按 key 定位）。
    /// 返回 false 表示项目不存在或无需切换。
    fn ensure_project(&self, name: &str) -> bool {
        if name.is_empty() {
            return true;
        }
        let mut ds = self.ds.lock().unwrap();
        let key = ds.projects.iter().find(|(_, n)| n == name).map(|(k, _)| k.clone());
        match key {
            Some(k) => {
                if itm_view::active_project().as_deref() != Some(k.as_str()) {
                    itm_view::set_active_project(Some(k));
                    *ds = reload_ds(&self.data_dir);
                }
                true
            }
            None => false,
        }
    }

    // ===== 写操作：项目 / 楼栋 / 承租 / 忽略 =====

    fn project_create(&self, req: &Request) -> Value {
        let name = req.b("name");
        let result = self.ds.lock().unwrap().create_project(name);
        match result {
            Ok(key) => ok_data(json!(key)),
            Err(e) => err(e),
        }
    }

    fn project_save(&self, req: &Request) -> Value {
        let name = req.b("name");
        let data = &req.body["data"];
        let s = |k: &str| data.get(k).and_then(|v| v.as_str()).unwrap_or("");
        // 人员库数组 → 换行分隔字符串
        let staff = match data.get("人员库").and_then(|v| v.as_array()) {
            Some(arr) => arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join("\n"),
            None => s("人员库").to_string(),
        };
        let result = self.ds.lock().unwrap().save_project_info(
            name,
            s("维保单位"),
            s("维保人员"),
            s("技术负责人"),
            &staff,
        );
        if let Err(e) = result { return err(e); }
        // 楼栋增删：旧版前端把整个 proj（含楼栋）放进 data，必须按它同步楼栋名单。
        if let Some(buildings) = data.get("楼栋").and_then(|v| v.as_array()) {
            let wanted: Vec<(String, Option<Vec<String>>)> = buildings.iter().map(|b| {
                let nm = b.get("名称").and_then(|v| v.as_str()).unwrap_or("").to_string();
                // 区分「没传系统字段」与「明确传了空系统清单」，后者要能清空。
                let systems = b.get("系统").and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|s| s.get("名称").and_then(|n| n.as_str()).map(|x| x.to_string())).collect());
                (nm, systems)
            }).filter(|(n, _)| !n.is_empty()).collect();
            let wanted_names: Vec<String> = wanted.iter().map(|(n, _)| n.clone()).collect();
            let mut ds = self.ds.lock().unwrap();
            let existing: Vec<String> = ds.buildings.iter().map(|b| b.name.clone()).collect();
            // 删除：现有但不在目标名单
            for nm in &existing {
                if !wanted_names.contains(nm) { let _ = ds.delete_building(nm); }
            }
            // 新增或更新系统：只有明确传了「系统」字段才改，空数组也会清空。
            for (nm, systems) in &wanted {
                if let Some(systems) = systems {
                    let _ = ds.save_building(nm, systems.clone());
                }
            }
        }
        ok()
    }

    fn project_rename(&self, req: &Request) -> Value {
        let old = req.b("old");
        let new = req.b("new");
        if !self.ensure_project(old) {
            return err("项目不存在");
        }
        let mut ds = self.ds.lock().unwrap();
        // 先读原值再写，避免重命名时清空维保单位/人员/负责人。
        let (unit, people, lead, staff) = (
            ds.maint_unit.clone(),
            ds.maint_people.clone(),
            ds.tech_lead.clone(),
            ds.staff.join("\n"),
        );
        match ds.save_project_info(new, &unit, &people, &lead, &staff) {
            Ok(()) => ok_data(json!(new)),
            Err(e) => err(e),
        }
    }

    fn project_delete(&self, req: &Request) -> Value {
        let name = req.b("name");
        let mut ds = self.ds.lock().unwrap();
        let key = ds.projects.iter().find(|(_, n)| n == name).map(|(k, _)| k.clone());
        match key {
            Some(k) => match ds.delete_project(&k) {
                Ok(()) => ok_data(json!("项目已移入回收站")),
                Err(e) => err(e),
            },
            None => err("项目不存在"),
        }
    }

    fn staff_add(&self, req: &Request) -> Value {
        let name = req.b("name");
        let result = self.ds.lock().unwrap().ensure_staff(name);
        match result {
            Ok(()) => ok_data(json!(self.ds.lock().unwrap().staff)),
            Err(e) => err(e),
        }
    }

    fn ignore_set(&self, req: &Request) -> Value {
        let project = req.b("project");
        self.ensure_project(project);
        let month = req.b("month");
        if !valid_month(month) { return err("月份格式不正确（应为 YYYY-MM）"); }
        let name = req.b("name");
        let building = req.b("kind") == "building";
        let ignored = req.body.get("ignored").and_then(|v| v.as_bool()).unwrap_or(false);
        let mut ds = self.ds.lock().unwrap();
        ds.set_ignored(building, name, month, ignored);
        match ds.persist_ignored() {
            Ok(()) => ok_data(json!(collect_ignored(&ds, building))),
            Err(e) => err(e),
        }
    }

    fn merge_buildings(&self, req: &Request) -> Value {
        let project = req.b("project");
        let src = req.b("src");
        let dst = req.b("dst");
        if src.is_empty() || dst.is_empty() || src == dst { return err("源和目标不能相同"); }
        let months: Option<Vec<String>> = req.body.get("months").and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect());
        if let Some(ms) = &months {
            if ms.iter().any(|m| !valid_month(m)) { return err("月份格式不正确（应为 YYYY-MM）"); }
        }
        self.ensure_project(project);
        let task = req.b("task");
        let handle = self.tasks.begin(&task, &format!("合并楼栋：{src} → {dst}"));
        handle.step("正在读取楼栋记录", Some(5), None);

        let mut ds = self.ds.lock().unwrap();
        let src_id = match ds.building_id_by_name(src) { Some(id) => id, None => { fail_task(&handle, "源楼栋不存在"); return err("源楼栋不存在") } };
        let dst_id = match ds.building_id_by_name(dst) { Some(id) => id, None => { fail_task(&handle, "目标楼栋不存在"); return err("目标楼栋不存在") } };
        let in_scope = |m: &str| months.as_ref().map(|ms| ms.iter().any(|x| x == m)).unwrap_or(true);

        // 1) 重写巡检记录归属（相同 id → Op 覆盖，保留因果链）
        let src_inspections: Vec<_> = ds.inspections.iter()
            .filter(|r| r.building == src && in_scope(&r.month))
            .map(|r| (r.id.clone(), r.month.clone(), r.date.clone(), r.handling.clone(), r.extra_dates.clone(),
                      r.building_id.clone(), r.systems.iter().map(|s| (s.name.clone(), s.findings.iter().map(|f| (f.id.clone(), f.system.clone(), f.desc.clone())).collect::<Vec<_>>())).collect::<Vec<_>>()))
            .collect();
        let mut moved = 0usize;
        let mut failures: Vec<String> = Vec::new();
        let total_insp = src_inspections.len().max(1);
        let project_key = ds.project_key.clone();
        for (idx, (id, month, date, handling, extra, _bid, systems)) in src_inspections.iter().enumerate() {
            handle.step(
                format!("正在并入实测记录（{}/{}）：{month}", idx + 1, total_insp),
                Some(5 + ((idx + 1) * 45 / total_insp) as u8),
                Some(format!("✓ {month} 记录已并入")),
            );
            let result = if let Some(store) = ds.store.as_mut() {
                store.add_inspection_with_refs(
                    &itm_store::InspectionEntry {
                        id: id.clone(), project: project.to_string(), building: dst.to_string(),
                        month: month.clone(), date: date.clone(), handling: handling.clone(),
                    },
                    &project_key, dst_id.as_str(), None,
                ).and_then(|_| {
                    // 补测日期与系统/异常重签
                    let names: Vec<String> = systems.iter().map(|(n, _)| n.clone()).collect();
                    let json = serde_json::to_string(&names).unwrap_or_default();
                    let mut findings = Vec::new();
                    for (_, fs) in systems {
                        for (fid, fsys, fdesc) in fs {
                            findings.push(itm_store::FindingSave {
                                id: fid.clone(), system: fsys.clone(), desc: fdesc.clone(),
                                deleted: false, overlay: false,
                            });
                        }
                    }
                    store.save_inspection_full(id, date, handling, &extra.join("、"), Some(&json), &findings)
                })
            } else { Err("数据库未打开".into()) };
            match result {
                Ok(()) => moved += 1,
                Err(e) => failures.push(format!("{month}：{e}")),
            }
        }
        // 有任何记录搬迁失败就中止，不搬照片、不改系统、不删源楼栋，用户可安全重试。
        if !failures.is_empty() {
            let msg = format!(
                "有 {} 条巡检记录搬迁失败，已保留源楼栋「{src}」：{}",
                failures.len(), failures.join("；")
            );
            handle.fail(msg.clone());
            return err(msg);
        }

        // 2) 搬照片目录（源楼栋 ID → 目标楼栋 ID）
        let photos_root = ds.photos_root.clone();
        let pkey = ds.photo_project_dir_name(&ds.project_key, &ds.project_name);
        let months_set: Vec<String> = if let Some(ms) = &months { ms.clone() } else {
            let mut s: Vec<String> = src_inspections.iter().map(|(_, m, ..)| m.clone()).collect();
            s.sort(); s.dedup(); s
        };
        let total_months = months_set.len().max(1);
        for (mi, m) in months_set.iter().enumerate() {
            handle.step(
                format!("正在搬移照片（{}/{}）：{m}", mi + 1, total_months),
                Some(50 + ((mi + 1) * 35 / total_months) as u8),
                None,
            );
            let from = photos_root.join(&pkey).join(safe_name(m)).join(safe_name(&src_id));
            let to = photos_root.join(&pkey).join(safe_name(m)).join(safe_name(&dst_id));
            if from.exists() {
                let _ = std::fs::create_dir_all(to.parent().unwrap_or(&to));
                // 逐文件移动，避免覆盖目标同名文件
                if let Ok(entries) = std::fs::read_dir(&from) {
                    for e in entries.flatten() {
                        let dest = to.join(e.file_name());
                        if !dest.exists() { let _ = std::fs::rename(e.path(), &dest); }
                    }
                }
                let _ = std::fs::remove_dir(&from);
            }
        }

        // 3) 系统配置合并到目标楼栋
        let src_systems = ds.systems_for_building(src);
        let dst_systems = ds.systems_for_building(dst);
        let mut merged_systems = dst_systems;
        for s in src_systems { if !merged_systems.contains(&s) { merged_systems.push(s); } }
        let _ = ds.save_building(dst, merged_systems);

        // 4) 重建台账（从改后的巡检派生）+ 软删除源楼栋（仅整栋合并时）
        ds.rebuild_ledger();
        if months.is_none() {
            // 清掉源楼栋的忽略项，避免已删楼栋成为幽灵忽略项。
            let ignore_key = format!("B|{}", src_id);
            ds.ignored.remove(&ignore_key);
            let _ = ds.persist_ignored();
            let _ = ds.delete_building(src);
        }
        drop(ds);
        handle.step("正在重载数据", Some(95), Some("✓ 台账已重建".into()));
        self.reload();
        let out = ok_data(json!({ "moved": moved }));
        handle.succeed(Some(json!({ "moved": moved })), format!("✓ 已把「{src}」并入「{dst}」（{moved} 条记录）"));
        out
    }

    fn tenant_base_save(&self, req: &Request) -> Value {
        let project = req.b("project");
        self.ensure_project(project);
        let data = &req.body["data"];
        let mut names: Vec<String> = data.get("承租单位").and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str()).map(|s| truncate_text(s.trim(), 80)).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();
        // 去重 + 上限（对齐旧版 300 家 / 80 字）
        names.sort(); names.dedup();
        if names.len() > 300 { return err("承租单位最多 300 家"); }
        let mut ds = self.ds.lock().unwrap();
        // 逐一确保单位存在
        for n in &names {
            if let Err(e) = ds.ensure_tenant(n) { return err(e); }
        }
        // 保存顺序
        if let Err(e) = ds.save_tenant_order(names.clone()) { return err(e); }
        ok_data(json!({
            "承租单位": names,
            "检查问题项": [],
            "内置库新增": 0,
            "忽略单位": data.get("忽略单位").cloned().unwrap_or(json!({}))
        }))
    }

    fn tenant_rename(&self, req: &Request) -> Value {
        let old = req.b("old");
        let new = req.b("new");
        match self.ds.lock().unwrap().rename_tenant(old, new) {
            Ok(()) => ok_data(json!(new)),
            Err(e) => err(e),
        }
    }

    // ===== 写操作：记录（消防实测 / 承租月检）=====

    fn record_save(&self, req: &Request) -> Value {
        let project = req.b("project");
        let month = req.b("month");
        let building = req.b("building");
        self.ensure_project(project);
        let rec = &req.body["record"];
        let s = |k: &str| rec.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        let date = s("日期");
        let handling = s("处理情况");

        // 补测日期数组 → 顿号分隔
        let extra_dates: Vec<String> = rec.get("补测日期").and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(|x| x.to_string())).collect())
            .unwrap_or_default();

        // 系统清单 + 异常
        let mut system_names: Vec<String> = Vec::new();
        let mut findings: Vec<itm_store::FindingSave> = Vec::new();
        if let Some(arr) = rec.get("系统").and_then(|v| v.as_array()) {
            for sys in arr {
                let name = sys.get("名称").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if !name.is_empty() { system_names.push(name.clone()); }
                if let Some(fa) = sys.get("异常").and_then(|v| v.as_array()) {
                    for f in fa {
                        let desc = f.get("描述").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        let typ = f.get("类型").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        let id = f.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        if desc.is_empty() && typ.is_empty() { continue; }
                        findings.push(itm_store::FindingSave {
                            id: if id.is_empty() { itm_store::new_entity_id() } else { id },
                            system: name.clone(),
                            desc: if desc.is_empty() { typ } else { desc },
                            deleted: false,
                            overlay: false,
                        });
                    }
                }
            }
        }
        let systems_json = serde_json::to_string(&system_names).unwrap_or_default();

        let mut ds = self.ds.lock().unwrap();
        // 定位已有巡检 id（按楼栋名 + 月份）
        let existing = ds.inspections.iter()
            .find(|r| r.building == building && r.month == month)
            .map(|r| (r.id.clone(), r.building_id.clone()));
        // create_only=true 表示"新建"：已有记录时跳过，避免静默覆盖（旧版语义）。
        let create_only = req.body.get("create_only").and_then(|v| v.as_bool()).unwrap_or(false);
        if create_only && existing.is_some() {
            return ok();
        }

        let inspection_id = match existing {
            Some((id, _)) => id,
            None => {
                let id = itm_store::new_entity_id();
                let building_id = ds.building_id_by_name(building)
                    .unwrap_or_else(itm_store::new_entity_id);
                let pid = ds.project_key.clone();
                let result = if let Some(store) = ds.store.as_mut() {
                    store.add_inspection_with_refs(
                        &itm_store::InspectionEntry {
                            id: id.clone(),
                            project: project.to_string(),
                            building: building.to_string(),
                            month: month.to_string(),
                            date: date.clone(),
                            handling: handling.clone(),
                        },
                        &pid, &building_id, None,
                    )
                } else { Err("数据库未打开".into()) };
                if let Err(e) = result { return err(e); }
                id
            }
        };

        // 消失的旧异常写删除墓碑：否则编辑时移除的异常仍在台账里残留。
        // 注意：基线项改描述时 id 未变，必须走 overlay 更新文本，不能再写删除墓碑
        // （否则 overlay 先删基线、又屏蔽同 id 的新增行，编辑后这条异常会凭空消失）。
        let old_findings: Vec<(String, String, bool)> = ds.inspections.iter()
            .find(|r| r.id == inspection_id)
            .map(|r| r.systems.iter().flat_map(|s| s.findings.iter()
                .map(|f| (f.id.clone(), f.desc.clone(), f.base))).collect())
            .unwrap_or_default();
        let base_ids: std::collections::HashSet<String> = old_findings.iter()
            .filter(|(_, _, base)| *base)
            .map(|(id, _, _)| id.clone())
            .collect();
        for f in &mut findings {
            if base_ids.contains(&f.id) {
                f.overlay = true;
            }
        }
        let new_ids: std::collections::HashSet<String> = findings.iter().map(|f| f.id.clone()).collect();
        // 按「描述 → 剩余可保留条数」判删：有两条相同描述、只删一条时，
        // 不能因为描述还在就漏写墓碑，否则被删的那条刷新后会复活。
        let mut remain: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for f in &findings {
            *remain.entry(f.desc.clone()).or_default() += 1;
        }
        for (id, desc, base) in old_findings {
            if new_ids.contains(&id) { continue; }
            let left = remain.get(&desc).copied().unwrap_or(0);
            if left > 0 {
                remain.insert(desc, left - 1);
                continue;
            }
            findings.push(itm_store::FindingSave {
                id, system: String::new(), desc, deleted: true, overlay: base,
            });
        }
        let result = if let Some(store) = ds.store.as_mut() {
            store.save_inspection_full(
                &inspection_id, &date, &handling,
                &extra_dates.join("、"),
                Some(&systems_json), &findings,
            )
        } else { Err("数据库未打开".into()) };
        drop(ds);
        match result {
            Ok(()) => ok(),
            Err(e) => err(e),
        }
    }

    fn record_delete(&self, req: &Request) -> Value {
        let month = req.b("month");
        let building = req.b("building");
        let mut ds = self.ds.lock().unwrap();
        let id = ds.inspections.iter()
            .find(|r| r.building == building && r.month == month)
            .map(|r| r.id.clone());
        match id {
            Some(id) => match ds.delete_inspection(&id) {
                Ok(()) => ok(),
                Err(e) => err(e),
            },
            None => ok(),
        }
    }

    fn tenant_records_save(&self, req: &Request) -> Value {
        let project = req.b("project");
        let month = req.b("month");
        let default_date = req.b("date"); // 顶层 date：各户缺日期时的默认值
        self.ensure_project(project);
        let records = &req.body["records"];
        let mut ds = self.ds.lock().unwrap();
        let mut saved = 0;
        let mut out = Map::new();
        let handle = self.tasks.begin(&req.b("task"), "保存承租单位检查记录");
        if let Some(map) = records.as_object() {
            let total = map.len().max(1);
            for (idx, (tenant, rec)) in map.iter().enumerate() {
                handle.step(
                    format!("正在保存（{}/{}）：{tenant}", idx + 1, total),
                    Some(((idx + 1) * 95 / total) as u8),
                    Some(format!("✓ {tenant} 已保存")),
                );
                let date = {
                    let d = rec.get("日期").and_then(|v| v.as_str()).unwrap_or("");
                    if d.is_empty() { default_date } else { d }
                };
                let mut status = rec.get("状态").and_then(|v| v.as_str()).unwrap_or("未检查").to_string();
                if status.is_empty() { status = "未检查".into(); }
                let advice = rec.get("整改建议").and_then(|v| v.as_str()).unwrap_or("");
                let advice_src = rec.get("整改建议来源").and_then(|v| v.as_str()).unwrap_or("");
                // 状态非异常时清空问题项（旧版语义）
                let mut problems: Vec<String> = rec.get("问题项").and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
                    .unwrap_or_default();
                if status != "异常" { problems.clear(); }

                let existing = ds.visits.iter()
                    .find(|v| v.tenant == *tenant && v.month == month)
                    .map(|v| v.id.clone());
                let visit_id = match existing {
                    Some(id) => id,
                    None => {
                        let id = itm_store::new_entity_id();
                        let tid = ds.tenant_id_by_name(tenant).unwrap_or_else(itm_store::new_entity_id);
                        let pid = ds.project_key.clone();
                        let res = if let Some(store) = ds.store.as_mut() {
                            store.add_tenant_visit_refs(
                                &itm_store::TenantVisitEntry {
                                    id: id.clone(), project: project.to_string(),
                                    tenant: tenant.clone(), month: month.to_string(),
                                    date: date.to_string(), status: status.clone(),
                                    advice: advice.to_string(),
                                },
                                &pid, &tid,
                            )
                        } else { Err("数据库未打开".into()) };
                        if let Err(e) = res {
                            let msg = format!("新增「{tenant}」走访记录失败：{e}");
                            handle.fail(msg.clone());
                            return err(msg);
                        }
                        id
                    }
                };
                // 复用旧问题项 ID（按文本匹配），消失的旧项写删除墓碑——
                // 否则每次保存都生成新 ID，问题项与台账来源行逐次翻倍。
                let old_issues: Vec<(String, String, bool)> = ds.visits.iter()
                    .find(|v| v.tenant == *tenant && v.month == month)
                    .map(|v| v.issues.iter().map(|i| (i.id.clone(), i.desc.clone(), i.base)).collect())
                    .unwrap_or_default();
                let mut issues: Vec<itm_store::IssueSave> = Vec::new();
                for p in &problems {
                    let matched = old_issues.iter().find(|(_, d, _)| d == p);
                    issues.push(match matched {
                        Some((id, _, base)) => itm_store::IssueSave {
                            id: id.clone(), desc: p.clone(), deleted: false, overlay: *base,
                        },
                        None => itm_store::IssueSave {
                            id: itm_store::new_entity_id(), desc: p.clone(), deleted: false, overlay: false,
                        },
                    });
                }
                // 按描述计数判删：重复问题项只删一条时也要写墓碑，否则会复活。
                let new_issue_ids: std::collections::HashSet<String> = issues.iter().map(|i| i.id.clone()).collect();
                let mut remain: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
                for p in &problems {
                    *remain.entry(p.clone()).or_default() += 1;
                }
                for (id, desc, base) in &old_issues {
                    if new_issue_ids.contains(id) { continue; }
                    let left = remain.get(desc).copied().unwrap_or(0);
                    if left > 0 {
                        remain.insert(desc.clone(), left - 1);
                        continue;
                    }
                    issues.push(itm_store::IssueSave {
                        id: id.clone(), desc: desc.clone(), deleted: true, overlay: *base,
                    });
                }
                let photos = ds.visits.iter()
                    .find(|v| v.tenant == *tenant && v.month == month)
                    .map(|v| list_photo_files(&ds.tenant_photo_dir(v)))
                    .unwrap_or_default();
                let save_res = if let Some(store) = ds.store.as_mut() {
                    store.save_tenant_visit_full(&visit_id, date, &status, advice, advice_src, &issues)
                } else { Err("数据库未打开".into()) };
                match save_res {
                    Ok(()) => { saved += 1; }
                    Err(e) => {
                        let msg = format!("保存「{tenant}」走访记录失败：{e}");
                        handle.fail(msg.clone());
                        return err(msg);
                    }
                }
                // 返回归一化后的记录，供前端回填（旧版 api.rs 返回 records: out）
                out.insert(tenant.clone(), json!({
                    "日期": date,
                    "状态": status,
                    "问题项": problems,
                    "整改建议": advice,
                    "整改建议来源": advice_src,
                    "_photos": photos
                }));
            }
        }
        handle.succeed(
            Some(json!({ "saved": saved })),
            format!("✓ 已保存 {saved} 家承租单位的检查记录"),
        );
        ok_data(json!({ "saved": saved, "records": out }))
    }

    fn tenant_record_delete(&self, req: &Request) -> Value {
        let month = req.b("month");
        let tenant = req.b("tenant");
        let photos = req.body.get("photos").and_then(|v| v.as_bool()).unwrap_or(false);
        let mut ds = self.ds.lock().unwrap();
        // 前端"清理"固定传 photos:true：连照片一起删（带墓碑）。
        if photos {
            let dir = ds.visits.iter()
                .find(|v| v.tenant == tenant && v.month == month)
                .map(|v| ds.tenant_photo_dir(v));
            if let Some(d) = dir {
                for f in list_photo_files(&d) {
                    if let Err(e) = tombstone_and_delete(&mut ds, &d, &f) {
                        // 照片墓碑没落库就绝不能删记录，否则对端同步会把照片复活成孤儿。
                        return err(e);
                    }
                }
            }
        }
        let id = ds.visits.iter()
            .find(|v| v.tenant == tenant && v.month == month)
            .map(|v| v.id.clone());
        match id {
            Some(id) => match ds.delete_tenant_visit(&id) {
                Ok(()) => ok(),
                Err(e) => err(e),
            },
            None => ok(),
        }
    }

    // ===== 写操作：楼栋 / 照片 =====

    fn building_save(&self, req: &Request) -> Value {
        let name = req.b("name");
        let systems: Vec<String> = req.body.get("systems").and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
        match self.ds.lock().unwrap().save_building(name, systems) {
            Ok(()) => ok(),
            Err(e) => err(e),
        }
    }

    fn photo_upload(&self, req: &Request) -> Value {
        // 内容寻址：内容按 SHA-256 存 blobs/，目录留文件名文件 + 索引。前端逐张调用。
        let month = req.b("month");
        let building = req.b("building");
        let files = req.body.get("files").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let mut saved = 0;
        let mut names = Vec::new();
        let mut failed: Vec<String> = Vec::new();
        let blobs_root = self.data_dir.join("blobs");
        let blobs = itm_sync::blob::BlobStore::new(&blobs_root);
        {
            let mut ds = self.ds.lock().unwrap();
            let dir = ds.inspections.iter()
                .find(|r| r.month == month && r.building == building)
                .map(|r| ds.inspection_photo_dir(r));
            if let (Some(dir), Ok(blobs)) = (dir, blobs) {
                for f in files {
                    let raw_name = f.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let data = f.get("data").and_then(|v| v.as_str()).unwrap_or("");
                    let name = match safe_photo_name(raw_name) {
                        Some(n) => n,
                        None => continue,
                    };
                    if data.is_empty() { continue; }
                    if let Ok(bytes) = base64_decode(data) {
                        if bytes.is_empty() { continue; }
                        if crate::photo_store::store_photo(&blobs, &dir, &name, &bytes).is_ok() {
                            // 撤销删除墓碑失败时不能算成功，否则同步会把刚传的照片清掉。
                            match revive_photo(&mut ds, &dir, &name) {
                                Ok(()) => { saved += 1; names.push(name); }
                                Err(e) => failed.push(format!("{name}：{e}")),
                            }
                        }
                    }
                }
            }
        }
        ok_data(json!({ "saved": saved, "names": names, "failed": failed }))
    }

    fn photo_delete(&self, req: &Request) -> Value {
        let month = req.b("month");
        let building = req.b("building");
        let filename = req.b("filename");
        let mut ds = self.ds.lock().unwrap();
        let dir = ds.inspections.iter()
            .find(|r| r.month == month && r.building == building)
            .map(|r| ds.inspection_photo_dir(r));
        if let Some(dir) = dir {
            // 先落库再删文件；墓碑写失败时保留原文件并把错误返回给用户。
            if let Err(e) = tombstone_and_delete(&mut ds, &dir, filename) {
                return err(e);
            }
        }
        ok()
    }

    fn photo_clear(&self, req: &Request) -> Value {
        let month = req.b("month");
        let building = req.b("building");
        let mut ds = self.ds.lock().unwrap();
        let dir = ds.inspections.iter()
            .find(|r| r.month == month && r.building == building)
            .map(|r| ds.inspection_photo_dir(r));
        let mut deleted = 0;
        if let Some(dir) = dir {
            let files: Vec<String> = list_photo_files(&dir);
            let total = files.len().max(1);
            let handle = self.tasks.begin(&req.b("task"), &format!("清空「{building}」{month} 的照片"));
            let mut failed: Vec<String> = Vec::new();
            for (i, f) in files.iter().enumerate() {
                handle.step(
                    format!("正在删除照片（{}/{}）：{f}", i + 1, total),
                    Some(((i + 1) * 100 / total) as u8),
                    None,
                );
                match tombstone_and_delete(&mut ds, &dir, f) {
                    Ok(()) => { deleted += 1; }
                    Err(e) => failed.push(format!("{f}：{e}")),
                }
            }
            if failed.is_empty() {
                handle.succeed(Some(json!({ "deleted": deleted })), format!("✓ 已删除 {deleted} 张照片"));
            } else {
                handle.succeed(
                    Some(json!({ "deleted": deleted, "failed": failed })),
                    format!("✓ 已删除 {deleted} 张，{} 张因写入失败已保留", failed.len()),
                );
            }
        }
        ok_data(json!({ "deleted": deleted }))
    }

    fn tenant_photo_upload(&self, req: &Request) -> Value {
        let month = req.b("month");
        let tenant = req.b("tenant");
        let files = req.body.get("files").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let mut saved = 0;
        let mut names = Vec::new();
        let mut failed: Vec<String> = Vec::new();
        let blobs_root = self.data_dir.join("blobs");
        let blobs = itm_sync::blob::BlobStore::new(&blobs_root);
        {
            let mut ds = self.ds.lock().unwrap();
            let dir = ds.visits.iter()
                .find(|v| v.month == month && v.tenant == tenant)
                .map(|v| ds.tenant_photo_dir(v));
            if let (Some(dir), Ok(blobs)) = (dir, blobs) {
                for f in files {
                    let raw_name = f.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let data = f.get("data").and_then(|v| v.as_str()).unwrap_or("");
                    let name = match safe_photo_name(raw_name) {
                        Some(n) => n,
                        None => continue,
                    };
                    if data.is_empty() { continue; }
                    if let Ok(bytes) = base64_decode(data) {
                        if bytes.is_empty() { continue; }
                        if crate::photo_store::store_photo(&blobs, &dir, &name, &bytes).is_ok() {
                            match revive_photo(&mut ds, &dir, &name) {
                                Ok(()) => { saved += 1; names.push(name); }
                                Err(e) => failed.push(format!("{name}：{e}")),
                            }
                        }
                    }
                }
            }
        }
        ok_data(json!({ "saved": saved, "names": names, "photos": names, "failed": failed }))
    }

    fn tenant_photo_delete(&self, req: &Request) -> Value {
        let month = req.b("month");
        let tenant = req.b("tenant");
        let filename = req.b("filename");
        let mut ds = self.ds.lock().unwrap();
        let dir = ds.visits.iter()
            .find(|v| v.month == month && v.tenant == tenant)
            .map(|v| ds.tenant_photo_dir(v));
        if let Some(d) = dir.clone() {
            if let Err(e) = tombstone_and_delete(&mut ds, &d, filename) {
                return err(e);
            }
        }
        // 返回删除后的完整照片列表
        ok_data(json!(list_photo_files(&dir.unwrap_or_default())))
    }

    // ===== 写操作：台账 =====

    fn ledger_save(&self, req: &Request) -> Value {
        // 手工新增/编辑台账：旧版传整条记录（含 id 则编辑，否则新增）。
        let rec = &req.body["record"];
        let source_key = rec.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let s = |k: &str| rec.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        let mut ds = self.ds.lock().unwrap();
        // 校验（对齐旧版 normalize_entry）：必填、日期格式、销号不早于发现、文本截断。
        let found = s("发现日期");
        let close = s("销号日期");
        let building = truncate_text(&s("楼宇名称"), 120);
        let desc = truncate_text(&s("问题描述"), 1000);
        let remark = truncate_text(&s("备注"), 1000);
        if source_key.is_empty() {
            if !valid_date(&found) { return err("发现日期格式不正确（应为 YYYY-MM-DD）"); }
            if building.is_empty() { return err("楼宇名称不能为空"); }
            if desc.is_empty() { return err("问题描述不能为空"); }
            if !close.is_empty() && !valid_date(&close) { return err("销号日期格式不正确"); }
            if !close.is_empty() && close < found { return err("销号日期不能早于发现日期"); }
            let month = if s("月份").is_empty() { found[..7].to_string() } else { s("月份") };
            let id = itm_store::new_entity_id();
            let entry = itm_store::ManualLedger {
                id: id.clone(),
                project: ds.project_key.clone(),
                building,
                month,
                system: String::new(),
                desc,
                found_date: found,
            };
            let result = if let Some(store) = ds.store.as_mut() {
                store.add_manual_ledger(&entry)
            } else { Err("数据库未打开".into()) };
            match result {
                Ok(()) => {
                    ds.rebuild_ledger();
                    if !close.is_empty() || !remark.is_empty() || !s("维修人员").is_empty() {
                        if let Err(e) = ds.save_edit(&id, remark, s("维修人员"), close) {
                            return err(format!("台账已新增，但销号/备注/整改人保存失败：{e}"));
                        }
                    }
                    ok_data(json!({ "id": id }))
                }
                Err(e) => err(e),
            }
        } else {
            // 编辑：只改 remark/repairer/close_date 三个字段
            if !close.is_empty() && !valid_date(&close) { return err("销号日期格式不正确"); }
            let result = ds.save_edit(source_key, remark, truncate_text(&s("维修人员"), 120), close);
            match result {
                Ok(()) => ok_data(json!({ "id": source_key })),
                Err(e) => err(e),
            }
        }
    }

    fn ledger_delete(&self, req: &Request) -> Value {
        let ids: Vec<String> = req.body.get("ids").and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str()).map(|s| s.to_string()).collect())
            .unwrap_or_default();
        let handle = self.tasks.begin(&req.b("task"), &format!("删除 {} 条隐患", ids.len()));
        let mut ds = self.ds.lock().unwrap();
        let total = ids.len().max(1);
        let mut n = 0;
        let mut failed: Vec<String> = Vec::new();
        for (i, id) in ids.iter().enumerate() {
            match ds.delete_manual_ledger(id) {
                Ok(()) => n += 1,
                Err(e) => failed.push(format!("{id}：{e}")),
            }
            // 条数多时（几百条）逐条报，让用户看到在往下删。
            if i % 10 == 0 || i + 1 == total {
                handle.step(
                    format!("正在删除隐患（{}/{}）", i + 1, total),
                    Some(((i + 1) * 90 / total) as u8),
                    Some(format!("✓ 已删除 {n} 条")),
                );
            }
        }
        handle.step("正在重建台账", Some(95), Some(format!("✓ 已删除 {n} 条")));
        ds.rebuild_ledger();
        if failed.is_empty() {
            handle.succeed(Some(json!({ "删除": n })), format!("✓ 已删除 {n} 条隐患"));
            ok_data(json!({ "删除": n }))
        } else {
            // 部分失败必须让用户知道，否则重试会误以为都要重删。
            let msg = format!("已删除 {n} 条，{} 条删除失败：{}", failed.len(), failed.join("；"));
            handle.succeed(Some(json!({ "删除": n, "失败": failed })), msg.clone());
            ok_data(json!({ "删除": n, "失败": failed }))
        }
    }

    fn ledger_batch(&self, req: &Request) -> Value {
        let ids: Vec<String> = req.body.get("ids").and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str()).map(|s| s.to_string()).collect())
            .unwrap_or_default();
        let patch = &req.body["patch"];
        let close = patch.get("销号日期").and_then(|v| v.as_str()).unwrap_or("");
        let repairer = patch.get("维修人员").and_then(|v| v.as_str()).unwrap_or("");
        if !close.is_empty() && !valid_date(close) { return err("销号日期格式不正确（应为 YYYY-MM-DD）"); }
        let handle = self.tasks.begin(&req.b("task"), &format!("批量销号 {} 条", ids.len()));
        handle.step(format!("正在销号 {} 条隐患", ids.len()), Some(20), Some(format!("· 本次选中 {} 条", ids.len())));
        match self.ds.lock().unwrap().batch_close(&ids, close, repairer) {
            Ok(n) => {
                handle.succeed(Some(json!({ "更新": n })), format!("✓ 已销号 {n} 条"));
                ok_data(json!({ "更新": n }))
            }
            Err(e) => {
                handle.fail(e.clone());
                err(e)
            }
        }
    }

    /// 解析 Excel 为预览行（只预览不落库）。
    fn ledger_import_xlsx(&self, req: &Request) -> Value {
        let data = req.b("data");
        let filename = {
            let f = req.b("filename");
            if f.is_empty() { "导入.xlsx".to_string() } else { f.to_string() }
        };
        if data.len() > 80 * 1024 * 1024 { return err("Excel 文件过大（base64 后超过 80MB）"); }
        let handle = self.tasks.begin(&req.b("task"), "正在解析台账 Excel");
        handle.step("正在读取 Excel 文件", Some(15), None);
        let bytes = match crate::xlsx_reader::decode_base64(data) {
            Ok(b) => b,
            Err(e) => { handle.fail(e.clone()); return err(e); }
        };
        handle.step("正在解析表格内容", Some(50), None);
        let rows = match crate::xlsx_reader::parse_ledger(&bytes) {
            Ok(r) => r,
            Err(e) => { handle.fail(e.clone()); return err(e); }
        };
        handle.succeed(
            Some(json!({ "行数": rows.len() })),
            format!("✓ 已解析 {} 行", rows.len()),
        );
        ok_data(json!({ "filename": filename, "rows": rows, "行数": rows.len() }))
    }

    /// Excel 导入落库：校验 + 精确去重合并（日期+楼宇+描述一致视为同一条）。
    fn ledger_import_rows(&self, req: &Request) -> Value {
        let project = req.b("project");
        let rows: Vec<Value> = req.body.get("rows").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        if rows.is_empty() { return err("没有可导入的数据"); }
        if rows.len() > 20_000 { return err("一次最多导入 20000 条"); }
        let mut added = 0usize;
        let mut merged = 0usize;
        let mut skipped = 0usize;
        let mut errors = Vec::new();
        let handle = self.tasks.begin(&req.b("task"), &format!("导入 {} 行台账", rows.len()));
        handle.step(format!("正在校验 {} 行数据", rows.len()), Some(5), None);
        let mut ds = self.ds.lock().unwrap();
        let import_total = rows.len().max(1);

        // 现有台账的"精确身份"集合：发现日期|楼宇|描述
        let mut existing: std::collections::HashSet<String> = ds.ledger.iter().map(|r| {
            format!("{}|{}|{}", normalize_text(&r.found_date), normalize_text(&r.building), normalize_text(&r.desc))
        }).collect();

        for (i, raw) in rows.iter().enumerate() {
            // 每 20 行报一次进度：几千行时用户能看到在推进而不是卡死。
            if i % 20 == 0 || i + 1 == import_total {
                handle.step(
                    format!("正在导入（{}/{} 行）", i + 1, import_total),
                    Some((5 + ((i + 1) * 85 / import_total) as u32) as u8),
                    None,
                );
            }
            let row_no = raw.get("_行号").and_then(|v| v.as_u64()).unwrap_or((i + 1) as u64);
            let s = |k: &str| raw.get(k).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let found = s("发现日期");
            let building = s("楼宇名称");
            let desc = s("问题描述");
            // 校验（对齐旧版 normalize_entry：日期格式、必填）
            if !valid_date(&found) {
                skipped += 1;
                if errors.len() < 20 { errors.push(format!("第 {row_no} 行：发现日期格式不正确（应为 YYYY-MM-DD）")); }
                continue;
            }
            if building.is_empty() || desc.is_empty() {
                skipped += 1;
                if errors.len() < 20 { errors.push(format!("第 {row_no} 行：楼宇名称或问题描述不能为空")); }
                continue;
            }
            let close = s("销号日期");
            if !close.is_empty() && !valid_date(&close) {
                skipped += 1;
                if errors.len() < 20 { errors.push(format!("第 {row_no} 行：销号日期格式不正确")); }
                continue;
            }
            let key = format!("{}|{}|{}", normalize_text(&found), normalize_text(&building), normalize_text(&desc));
            if existing.contains(&key) {
                // 精确重复：合并备注/销号/整改人（只补空值），并落库。
                let target = ds.ledger.iter().find(|r| {
                    format!("{}|{}|{}", normalize_text(&r.found_date), normalize_text(&r.building), normalize_text(&r.desc)) == key
                }).map(|r| (r.source_key.clone(), r.close_date.clone(), r.repairer.clone(), r.remark.clone()));
                if let Some((source_key, old_close, old_repairer, old_remark)) = target {
                    let new_close = if old_close.is_empty() { close } else { old_close };
                    let new_repairer = if old_repairer.is_empty() { s("维修人员") } else { old_repairer };
                    let new_remark = if old_remark.is_empty() { s("备注") } else { old_remark };
                    if let Err(e) = ds.save_edit(&source_key, new_remark, new_repairer, new_close) {
                        skipped += 1;
                        if errors.len() < 20 { errors.push(format!("第 {row_no} 行：合并失败 {e}")); }
                        continue;
                    }
                }
                merged += 1;
                continue;
            }
            // 新增手工台账
            let id = itm_store::new_entity_id();
            let entry = itm_store::ManualLedger {
                id: id.clone(),
                project: ds.project_key.clone(),
                building: building.clone(),
                month: format!("{}-{}", &found[0..4], &found[5..7]),
                system: String::new(),
                desc: desc.clone(),
                found_date: found.clone(),
            };
            let result = if let Some(store) = ds.store.as_mut() { store.add_manual_ledger(&entry) } else { Err("数据库未打开".into()) };
            match result {
                Ok(()) => {
                    added += 1;
                    // 同一次导入里的重复行也要命中去重：把新行的身份登记进 existing，
                    // 并临时补进内存台账，供后续行合并备注/销号/整改人。
                    existing.insert(key);
                    ds.ledger.push(itm_view::LedgerRow {
                        source_key: id.clone(),
                        source_kind: itm_view::LedgerSource::Manual,
                        source_ref: id,
                        building: building.clone(),
                        month: format!("{}-{}", &found[0..4], &found[5..7]),
                        system: String::new(),
                        desc: desc.clone(),
                        found_date: found.clone(),
                        remark: s("备注"),
                        repairer: s("维修人员"),
                        close_date: close,
                        source_deleted: false,
                    });
                }
                Err(e) => { skipped += 1; if errors.len() < 20 { errors.push(format!("第 {row_no} 行：{e}")); } }
            }
        }
        handle.step("正在重建台账", Some(96), None);
        ds.rebuild_ledger();
        let summary = json!({
            "新增": added, "合并": merged, "跳过": skipped,
            "总行数": rows.len(), "错误": errors
        });
        handle.succeed(
            Some(summary.clone()),
            format!("✓ 导入完成：新增 {added} 条、合并 {merged} 条、跳过 {skipped} 条"),
        );
        ok_data(summary)
    }

    // ===== 写操作：词库 =====

    fn tenant_library_save(&self, req: &Request) -> Value {
        let items: Vec<(String, String)> = req.body.get("rules").and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| {
                let pair = v.as_array()?;
                Some((pair.get(0)?.as_str()?.to_string(), pair.get(1)?.as_str()?.to_string()))
            }).collect())
            .unwrap_or_default();
        let mut ds = self.ds.lock().unwrap();
        match ds.save_problem_library(items) {
            Ok(()) => ok_data(json!(ds.problem_library.iter().map(|(p,a)| json!([p,a])).collect::<Vec<_>>())),
            Err(e) => err(e),
        }
    }

    fn note_library_save(&self, req: &Request) -> Value {
        let notes: Vec<String> = req.body.get("notes").and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
        let mut ds = self.ds.lock().unwrap();
        match ds.save_note_library(notes) {
            Ok(()) => ok_data(json!(ds.note_library)),
            Err(e) => err(e),
        }
    }

    // ===== 备份 / 恢复 / 回收站 / 日志 / 数据体检 =====

    /// 恢复备份：前端用 XHR 上传原始 zip 字节（Content-Type: application/zip）。
    fn restore_from_zip(&self, req: &Request) -> Value {
        if req.raw_body.is_empty() { return err("备份文件为空"); }
        if req.raw_body.len() > 4 * 1024 * 1024 * 1024 { return err("备份文件过大（上限 4GB）"); }
        // 1. 写临时 zip
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let tmp = self.data_dir.parent().unwrap_or(&self.data_dir)
            .join(format!(".restore_upload_{}_{}.zip", std::process::id(), stamp));
        if let Err(e) = std::fs::write(&tmp, &req.raw_body) {
            return err(format!("写入上传文件失败：{e}"));
        }
        // 恢复会原子替换 itm.db，必须先暂停并停掉同步监听，
        // 否则 SyncService 另开的 Store 连接会让 Windows 上 rename 失败。
        let sync_guard = self.sync().ok().map(|s| {
            let was_paused = s.status_json()["paused"].as_bool().unwrap_or(false);
            s.set_paused(true);
            s.stop();
            (s.clone(), was_paused)
        });
        let resume_sync = |guard: &Option<(std::sync::Arc<crate::sync_service::SyncService>, bool)>| {
            if let Some((s, was_paused)) = guard {
                if s.config.lock().unwrap().enabled { let _ = s.start(); }
                s.set_paused(*was_paused);
            }
        };
        // 2. 关闭本机 Store 连接（Windows 文件锁会导致 copy/替换失败），再留底。
        {
            let mut ds = self.ds.lock().unwrap();
            ds.store = None; // drop Store → 释放 itm.db 句柄
        }
        let root = self.data_dir.parent().unwrap_or(&self.data_dir);
        let backup_dir = root.join("backups").join("data_before_last_restore");
        let _ = std::fs::remove_dir_all(&backup_dir);
        if let Err(e) = copy_dir_recursive(&self.data_dir, &backup_dir) {
            let _ = std::fs::remove_file(&tmp);
            self.reload();
            resume_sync(&sync_guard);
            return err(format!("留底旧数据失败：{e}"));
        }
        // 3. 恢复（内部校验后原子替换 data）
        // 恢复是 raw zip 上传，JSON body 为空，任务号只能从 query 取。
        let task_id = { let q = req.q("task"); if q.is_empty() { req.b("task").to_string() } else { q.to_string() } };
        let handle = self.tasks.begin(&task_id, "从备份恢复数据");
        handle.step(
            "正在解包并校验备份",
            Some(35),
            Some(r"✓ 旧数据已留底到 backups\data_before_last_restore".to_string()),
        );
        let mut progress = |phase: &str, done: usize, total: usize| {
            let percent = if total > 0 {
                Some((35.0 + (done.min(total) as f64 / total as f64 * 60.0).round()) as u8)
            } else {
                Some(40)
            };
            handle.stage(phase.to_string(), percent);
        };
        let result = itm_store::restore_backup_zip_with_progress(&tmp, &self.data_dir, &mut progress);
        let _ = std::fs::remove_file(&tmp);
        match result {
            Ok(n) => {
                handle.step("正在重新加载数据", Some(98), Some(format!("✓ 已恢复 {n} 个文件")));
                drop(self.ds.lock().unwrap());
                self.reload();
                resume_sync(&sync_guard);
                handle.succeed(
                    Some(json!(r"数据已恢复，旧数据保留在 backups\data_before_last_restore")),
                    "✓ 数据已恢复",
                );
                ok_data(json!(r"数据已恢复，旧数据保留在 backups\data_before_last_restore"))
            }
            Err(e) => {
                // 恢复失败时任务必须落在失败态并说明原因，不能静默消失。
                self.reload();
                resume_sync(&sync_guard);
                handle.fail(e.clone());
                err(e)
            }
        }
    }

    fn backup_save_to(&self, req: &Request) -> Value {
        let dir = req.b("dir");
        let name = req.b("name");
        let name = if name.is_empty() { "联齐消防工作台_数据备份.zip".to_string() } else { name.to_string() };
        let target = if dir.is_empty() {
            self.data_dir.parent().unwrap_or(&self.data_dir).join("backups").join(&name)
        } else {
            PathBuf::from(dir).join(&name)
        };
        // 先做 SQLite 一致性快照，再连同 import 目录打包（原子写由 write_backup_zip 保证）。
        // 照片动辄几百 MB，打包过程必须能看着走，所以逐步回报已打包/总数。
        let handle = self.tasks.begin(&req.b("task"), "生成数据备份");
        let snapshot = self.data_dir.join("backup-snapshot.tmp.db");
        handle.step("正在制作数据库快照", Some(2), None);
        let result = (|| -> Result<usize, String> {
            {
                let ds = self.ds.lock().unwrap();
                let store = ds.store.as_ref().ok_or("数据库未打开")?;
                store.backup_snapshot(&snapshot)?;
            }
            handle.step("正在打包数据与照片", Some(5), Some("✓ 数据库快照完成".into()));
            let import_dir = Self::ensure_import_dir(&self.data_dir);
            let mut progress = |phase: &str, done: usize, total: usize| {
                let percent = if total > 0 {
                    Some((5.0 + (done.min(total) as f64 / total as f64 * 90.0).round()) as u8)
                } else {
                    Some(5)
                };
                handle.stage(phase.to_string(), percent);
            };
            let n = itm_store::write_backup_zip_with_progress(&target, &snapshot, &import_dir, &mut progress)?;
            let _ = std::fs::remove_file(&snapshot);
            Ok(n)
        })();
        match result {
            Ok(n) => {
                record_download(&self.data_dir, &name, &target, n as u64);
                handle.succeed(
                    Some(json!({"filename": name, "path": target.to_string_lossy(), "size": n})),
                    format!("✓ 备份已保存：{name}"),
                );
                ok_data(json!({"filename": name, "path": target.to_string_lossy(), "size": n}))
            },
            Err(e) => {
                let _ = std::fs::remove_file(&snapshot);
                handle.fail(e.clone());
                err(e)
            }
        }
    }

    fn trash_list(&self) -> Value {
        let ds = self.ds.lock().unwrap();
        let purged = read_purged_projects(&self.data_dir);
        let items: Vec<Value> = ds.deleted_projects.iter()
            .filter(|(key, _)| !purged.contains(key))
            .map(|(key, name)| {
                json!({"entry": key, "name": name, "deleted_at": "", "files": 0, "bytes": 0})
            }).collect();
        ok_data(json!(items))
    }

    fn trash_restore(&self, req: &Request) -> Value {
        let entry = req.b("entry");
        // 已永久删除的项目写了 purge 标记、照片目录也已物理删除，不能再「恢复」成空壳。
        if read_purged_projects(&self.data_dir).iter().any(|p| p == entry) {
            return err("该项目已永久删除，无法恢复");
        }
        let mut ds = self.ds.lock().unwrap();
        let result = if let Some(store) = ds.store.as_mut() {
            store.set_project_deleted(entry, false)
        } else { return err("数据库未打开"); };
        match result {
            Ok(()) => {
                drop(ds);
                self.reload();
                ok_data(json!("已从回收站恢复"))
            }
            Err(e) => err(e),
        }
    }

    fn trash_purge(&self, req: &Request) -> Value {
        let entry = req.b("entry");
        // entry 必须是 photos 根下的单个目录名，绝不能含路径分隔符或 ..，
        // 否则可借「永久删除」删掉程序目录里任意文件夹。
        if entry.is_empty()
            || entry == "."
            || entry == ".."
            || entry.contains(['/', '\\', ':', '\0'])
            || entry.chars().any(|c| c.is_control())
            || entry.starts_with('.')
        {
            return err("项目标识非法");
        }
        // 永久删除：删照片目录 + 记 purge 标记（回收站不再显示）。
        // 数据库里的软删墓碑保留，避免同步把已删项目从对端拉回。
        let task = req.b("task");
        let handle = self.tasks.begin(&task, &format!("永久删除「{entry}」"));
        let photos = self.data_dir.join("photos").join(entry);
        if photos.exists() {
            // 先数清有多少文件，删除过程才有真实分母（大项目照片上千张）。
            let mut count = 0usize;
            let mut stack = vec![photos.clone()];
            while let Some(dir) = stack.pop() {
                if let Ok(entries) = std::fs::read_dir(&dir) {
                    for e in entries.flatten() {
                        if e.path().is_dir() { stack.push(e.path()); } else { count += 1; }
                    }
                }
            }
            handle.step(format!("正在删除照片（共 {count} 个文件）"), Some(10), None);
            let _ = std::fs::remove_dir_all(&photos);
            handle.step("正在写入删除标记", Some(85), Some(format!("✓ 已删除 {count} 个文件")));
        } else {
            handle.step("正在写入删除标记", Some(50), None);
        }
        let mut purged = read_purged_projects(&self.data_dir);
        if !purged.contains(&entry.to_string()) {
            purged.push(entry.to_string());
            let _ = write_purged_projects(&self.data_dir, &purged);
        }
        handle.succeed(Some(json!("已永久删除")), "✓ 已永久删除");
        ok_data(json!("已永久删除"))
    }

    fn suspects(&self) -> Value {
        let ds = self.ds.lock().unwrap();
        let items: Vec<Value> = ds.suspect_projects().iter().map(|(key, name)| {
            json!({"name": name, "key": key, "files": 0, "bytes": 0})
        }).collect();
        ok_data(json!(items))
    }

    fn log_tail(&self, req: &Request) -> Value {
        let logs = self.data_dir.join("logs");
        let mut dates: Vec<String> = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&logs) {
            for e in entries.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if n.ends_with(".log") { dates.push(n.trim_end_matches(".log").to_string()); }
            }
        }
        dates.sort();
        // 前端传 ?date=YYYYMMDD&lines=N；未指定则用最新一天。
        let wanted = req.q("date");
        let date = if !wanted.is_empty() && dates.contains(&wanted.to_string()) {
            wanted.to_string()
        } else {
            dates.last().cloned().unwrap_or_default()
        };
        let lines: usize = req.q("lines").parse().unwrap_or(1000);
        let text = if date.is_empty() { String::new() } else {
            let full = std::fs::read_to_string(logs.join(format!("{}.log", date))).unwrap_or_default();
            // 只保留最后 N 行
            let all: Vec<&str> = full.lines().collect();
            let start = all.len().saturating_sub(lines);
            all[start..].join("\n")
        };
        ok_data(json!({"dates": dates, "date": date, "text": text}))
    }

    fn log_open(&self) -> Value {
        #[cfg(windows)]
        { let _ = std::process::Command::new("explorer").arg(self.data_dir.join("logs")).spawn(); }
        ok()
    }

    fn downloads_default(&self) -> Value {
        let dir = self.data_dir.parent().unwrap_or(&self.data_dir).join("downloads");
        ok_data(json!({"dir": dir.to_string_lossy()}))
    }

    fn downloads_list(&self) -> Value {
        let log = self.data_dir.join(".sync").join("downloads.json");
        let mut items: Vec<Value> = std::fs::read_to_string(&log).ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        // 过滤已不存在的文件
        items.retain(|v| {
            v.get("path").and_then(|x| x.as_str())
                .map(|s| Path::new(s).is_file()).unwrap_or(false)
        });
        items.truncate(20);
        ok_data(json!(items))
    }

    fn pick_folder(&self) -> Value {
        // 窄桥下不弹原生文件夹对话框（会打扰用户）；返回默认 downloads 目录。
        let dir = self.data_dir.parent().unwrap_or(&self.data_dir).join("downloads");
        ok_data(json!({"dir": dir.to_string_lossy()}))
    }

    // ===== 写操作：数据目录 / 文件 =====

    fn reveal(&self, req: &Request) -> Value {
        // 只打开白名单目录，不拼用户路径。这里用系统资源管理器打开。
        let which = req.b("dir");
        let root = self.data_dir.parent().unwrap_or(&self.data_dir);
        let target = match which {
            "data" => self.data_dir.clone(),
            "backups" => root.join("backups"),
            "outputs" => root.join("outputs"),
            _ => return err("非法目录"),
        };
        #[cfg(windows)]
        {
            let _ = std::process::Command::new("explorer").arg(&target).spawn();
        }
        ok()
    }
}

/// 重新加载 Dataset（用于切换项目后刷新视图）。
fn reload_ds(data_dir: &std::path::Path) -> Dataset {
    let import_dir = data_dir.join("import");
    if !import_dir.is_dir() {
        let _ = std::fs::create_dir_all(&import_dir);
    }
    Dataset::load(import_dir)
}

/// 净化上传照片文件名：拒绝路径分隔符/绝对路径/控制字符，只留白名单扩展名。
/// 返回 None 表示非法文件名（应进 failed 列表）。
fn safe_photo_name(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.len() > 255 { return None; }
    // 拒绝路径分隔符、绝对路径、NTFS ADS、控制字符
    if raw.contains(['/', '\\', ':', '\0']) || raw.chars().any(|c| c.is_control()) { return None; }
    if raw.starts_with('.') { return None; }
    let base = Path::new(raw).file_name()?.to_string_lossy().to_string();
    if base != raw { return None; }
    let ext = Path::new(&base).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if !matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "bmp") { return None; }
    Some(base)
}

/// 删照片并写同步墓碑（否则对端同步会把照片"复活"）。
/// hash 从目录索引取；rel 是相对 photos 根的路径（用 / 分隔）。
fn tombstone_and_delete(ds: &mut Dataset, dir: &Path, filename: &str) -> Result<(), String> {
    let mut hash = crate::photo_store::hashes_in(dir).get(filename).cloned();
    // 同步过来的照片可能没有索引项：按文件内容算 SHA-256（put_file 对已存在对象不重复写）。
    if hash.is_none() {
        let path = dir.join(filename);
        if path.is_file() {
            let blobs = itm_sync::blob::BlobStore::new(&ds.photos_root.parent().unwrap_or(&ds.photos_root).join("blobs"));
            if let Ok(Ok(meta)) = blobs.map(|b| b.put_file(&path)) {
                hash = Some(meta.hash);
            }
        }
    }
    let rel = {
        let root = ds.photos_root.clone();
        dir.strip_prefix(&root).unwrap_or(dir)
            .join(filename).to_string_lossy().replace('\\', "/")
    };
    if let Some(h) = hash {
        // 红线 1：必须先落库再删文件。墓碑写失败就绝不删本地文件，
        // 否则下次同步会把照片从对端「复活」，用户的删除操作静默丢失。
        ds.record_photo_tombstone_at(&rel, &h)
            .map_err(|e| format!("照片删除标记写入失败，已保留原文件：{e}"))?;
    }
    crate::photo_store::delete_photo(dir, filename)
}

/// 重新上传照片时撤销墓碑（否则同步会把刚传的照片当已删除清掉）。
fn revive_photo(ds: &mut Dataset, dir: &Path, filename: &str) -> Result<(), String> {
    let hash = crate::photo_store::hashes_in(dir).get(filename).cloned();
    let rel = {
        let root = ds.photos_root.clone();
        dir.strip_prefix(&root).unwrap_or(dir)
            .join(filename).to_string_lossy().replace('\\', "/")
    };
    if let Some(h) = hash {
        ds.revive_photo_if_tombstoned_at(&rel, &h)
            .map_err(|e| format!("撤销照片删除标记失败：{e}"))?;
    }
    Ok(())
}

/// 读取已永久删除的项目 key 列表。
fn read_purged_projects(data_dir: &Path) -> Vec<String> {
    std::fs::read_to_string(data_dir.join("sync").join("purged_projects.json")).ok()
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .unwrap_or_default()
}

/// 写入已永久删除的项目 key 列表。
fn write_purged_projects(data_dir: &Path, list: &[String]) -> Result<(), String> {
    let path = data_dir.join("sync").join("purged_projects.json");
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(data_dir));
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(list).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

/// 递归复制目录（恢复前留底用）。
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for entry in std::fs::read_dir(src).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else {
            std::fs::copy(&from, &to).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// 文件名安全化：替换 Windows 非法字符（与 itm-view safe_name 口径一致）。
fn safe_name(s: &str) -> String {
    s.chars().map(|c| if "\\/:*?\"<>|".contains(c) || c.is_control() { '_' } else { c }).collect()
}

/// 校验 YYYY-MM。
fn valid_month(s: &str) -> bool {
    // 用字节切片，避免非 ASCII 输入落在 char boundary 中间导致 panic。
    let b = s.as_bytes();
    if b.len() != 7 || b[4] != b'-' { return false; }
    if !b[..4].iter().all(|c| c.is_ascii_digit()) || !b[5..].iter().all(|c| c.is_ascii_digit()) { return false; }
    let y = std::str::from_utf8(&b[..4]).unwrap_or("").parse::<i32>().unwrap_or(0);
    let m = std::str::from_utf8(&b[5..]).unwrap_or("").parse::<u32>().unwrap_or(0);
    y >= 1900 && y <= 2100 && m >= 1 && m <= 12
}

/// 文本规范化：去空白、统一大小写，用于精确去重比较。
fn normalize_text(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_lowercase()
}

/// 按字符数截断文本（对齐旧版 clean_text 口径）。
fn truncate_text(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// 校验 YYYY-MM-DD（含闰年）。
fn valid_date(s: &str) -> bool {
    let p: Vec<&str> = s.split('-').collect();
    if p.len() != 3
        || !p.iter().all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        || p[0].len() != 4 || p[1].len() != 2 || p[2].len() != 2 { return false; }
    let (Ok(y), Ok(m), Ok(d)) = (p[0].parse::<i32>(), p[1].parse::<u32>(), p[2].parse::<u32>()) else { return false; };
    if y < 1900 || y > 2100 || m < 1 || m > 12 { return false; }
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let max = match m { 1|3|5|7|8|10|12 => 31, 4|6|9|11 => 30, 2 => if leap { 29 } else { 28 }, _ => 0 };
    d >= 1 && d <= max
}

/// 在资源管理器里选中文件：必须用 raw_arg 原样传 /select,"路径"。
fn reveal_in_explorer(path: &Path) -> Result<(), String> {
    if !path.is_file() { return Err("文件不存在，可能已被移动或删除".into()); }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn()
            .map_err(|e| format!("打开文件位置失败：{e}"))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let dir = path.parent().unwrap_or(path);
        open_file_default(dir)
    }
}

/// 用系统默认程序打开文件/文件夹（不用 cmd /c start，避免闪出黑色命令行窗口）。
fn open_file_default(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows::core::HSTRING;
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let path_w = HSTRING::from(path.to_string_lossy().as_ref());
        let rc = unsafe {
            ShellExecuteW(
                None,
                windows::core::w!("open"),
                &path_w,
                None,
                None,
                SW_SHOWNORMAL,
            )
        };
        if rc.0 as isize <= 32 {
            return Err(format!("打开失败：系统返回 {}", rc.0));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("xdg-open").arg(path).spawn()
            .map(|_| ())
            .map_err(|e| format!("打开失败：{e}"))
    }
}

/// 不覆盖已有文件：同名时加 -2、-3… 后缀。
fn unique_path(dir: &Path, filename: &str) -> PathBuf {
    let direct = dir.join(filename);
    if !direct.exists() { return direct; }
    let stem = Path::new(filename).file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = Path::new(filename).extension().and_then(|e| e.to_str()).unwrap_or("");
    for i in 2..1000 {
        let name = if ext.is_empty() { format!("{stem}-{i}") } else { format!("{stem}-{i}.{ext}") };
        let p = dir.join(&name);
        if !p.exists() { return p; }
    }
    dir.join(format!("{stem}-{}", std::process::id()))
}

/// 登记下载副本：写入 data/.sync/downloads.json（去重、最多 50 条）。
fn record_download(data_dir: &Path, filename: &str, path: &Path, size: u64) {
    let dir = data_dir.join(".sync");
    let _ = std::fs::create_dir_all(&dir);
    let log = dir.join("downloads.json");
    let mut arr: Vec<Value> = std::fs::read_to_string(&log).ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let path_str = path.to_string_lossy().to_string();
    arr.retain(|v| v.get("path").and_then(|x| x.as_str()) != Some(path_str.as_str()));
    arr.insert(0, json!({
        "filename": filename,
        "path": path_str,
        "size": size,
        "ts": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
    }));
    arr.truncate(50);
    if let Ok(text) = serde_json::to_string_pretty(&json!(arr)) {
        let _ = std::fs::write(&log, text);
    }
}

/// 解码标准 base64（前端已去掉 data URI 前缀）。
fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut i = 0;
    while i + 4 <= bytes.len() {
        let a = val(bytes[i]).ok_or("无效 base64")?;
        let b = val(bytes[i + 1]).ok_or("无效 base64")?;
        let c = if bytes[i + 2] == b'=' { 0 } else { val(bytes[i + 2]).ok_or("无效 base64")? };
        let d = if bytes[i + 3] == b'=' { 0 } else { val(bytes[i + 3]).ok_or("无效 base64")? };
        out.push((a << 2) | (b >> 4));
        out.push((b << 4) | (c >> 2));
        out.push((c << 6) | d);
        i += 4;
    }
    // 去掉 padding 产生的多余字节：必须用已去空白的 bytes 判断，
    // 否则尾部带换行/空格时判断失效，照片末尾会多出 0 字节垃圾。
    if bytes.ends_with(b"==") { out.truncate(out.len().saturating_sub(2)); }
    else if bytes.ends_with(b"=") { out.truncate(out.len().saturating_sub(1)); }
    Ok(out)
}

/// 收集当前项目的忽略名单，按旧版结构返回 {ignored:[...] }。
fn collect_ignored(ds: &Dataset, building: bool) -> Vec<String> {
    let prefix = if building { "B|" } else { "T|" };
    ds.ignored.iter().filter(|(k, _)| k.starts_with(prefix))
        .map(|(k, _)| k[2..].to_string())
        .collect()
}

/// 列出目录下的图片文件名（按自然序），与旧版 list_photos 口径一致：只取文件、只认支持的扩展名。
fn list_photo_files(dir: &PathBuf) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if !p.is_file() { return None; }
            let ext = p.extension()?.to_string_lossy();
            if !itm_view::gallery::is_supported_image_ext(&ext) { return None; }
            Some(p.file_name()?.to_string_lossy().into_owned())
        })
        .collect();
    out.sort();
    out
}

// ===== 任务进度桥接（导出/备份/恢复/合并等耗时操作共用）=====

/// 把内核的 `(阶段, 已完成, 总数)` 回调转成任务进度：
/// 有总数就换算百分比，没总数只更新阶段文案（前端显示不确定态）。
/// 同时把阶段文案作为明细追加，用户能看到"卡在哪一步"而不是只有一个百分比。
fn task_progress(handle: &crate::tasks::TaskHandle) -> impl FnMut(&str, usize, usize) + '_ {
    let mut last_phase = String::new();
    move |phase: &str, done: usize, total: usize| {
        let percent = if total > 0 {
            Some(((done.min(total) as f64 / total as f64) * 100.0).round().min(100.0) as u8)
        } else {
            None
        };
        handle.stage(phase, percent);
        // 阶段文案变化时追加一条明细；同一阶段反复刷新只更新百分比，不刷屏。
        if phase != last_phase {
            handle.detail(phase);
            last_phase = phase.to_string();
        }
    }
}

/// 按接口返回结果结算任务：ok=true 记成功（结果存起来供前端取用），
/// ok=false 记失败并保留错误原因。
fn settle(handle: &crate::tasks::TaskHandle, result: &Value) {
    if result.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        let data = result.get("data").cloned().filter(|v| !v.is_null());
        let phase = data
            .as_ref()
            .and_then(|d| d.get("filename"))
            .and_then(|v| v.as_str())
            .map(|n| format!("已完成：{n}"))
            .unwrap_or_else(|| "已完成".to_string());
        handle.succeed(data, phase);
    } else {
        let msg = result
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("操作失败")
            .to_string();
        handle.fail(msg);
    }
}

/// 校验失败时把任务直接标记为失败（避免前端进度卡一直停在运行态）。
fn fail_task(handle: &crate::tasks::TaskHandle, msg: impl Into<String>) {
    handle.fail(msg);
}

