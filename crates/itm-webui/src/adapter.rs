//! 适配层：把 itm-view 的视图模型拼成旧版 v1.5.10 前端期望的 JSON。
//!
//! 旧版前端以「项目名 / 楼栋名 / 月份」字符串为身份，新版内核用稳定 UUID。
//! 这里做单向翻译：前端传名字，适配层用 itm-view 的查找方法定位到实体，
//! 读出的字段再按旧版中文键名组装，前端无需任何改动。

use crate::bridge::{err, ok, ok_data, Request, Response};
use itm_view::Dataset;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// 应用状态：Dataset 常驻内存，写操作后重新 load（数据量小，符合内核"投影重建"原则）。
pub struct AppState {
    pub ds: Arc<Mutex<Dataset>>,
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
    /// 手动清理未引用照片缓存（blobs GC）是否正在运行，防止并发重复点击。
    pub blobs_gc_running: Arc<AtomicBool>,
    /// 每日巡检照片磁盘哈希缓存（按文件大小+mtime 命中，容量有硬上限，避免切日期重算全部原图哈希）。
    daily_hash_cache: Arc<Mutex<crate::daily::HashCache>>,
    /// 当前复用中的 Store 是否已完成首次 ensure_initial_ops 补漏（热重载不再每次全扫 op_log）。
    init_ops_done: AtomicBool,
    /// 照片目录内容变更计数：照片上传/删除/旋转/清空后递增，使每日速览等缓存精确失效。
    photo_epoch: Arc<std::sync::atomic::AtomicU64>,
    /// 托盘退出/重启正在等待后台任务收尾：置位后拒绝启动新的耗时任务，保证程序能安全退出。
    pub shutting_down: Arc<AtomicBool>,
    /// 备份恢复进行中（原子标志）：置位期间所有后台任务启动、批次暂存追加、任务重试入口立即拒绝，
    /// 并由 `TaskRegistry::background_paused` 在任务注册表锁内做原子兜底，杜绝与恢复换库并发的后台写盘。
    pub restoring: AtomicBool,
    /// 本月日期速览缓存：(project_key, month, data_rev, photo_epoch, sync_version, days_json)。
    daily_days_cache: Mutex<Option<(String, String, u64, u64, u64, Vec<Value>)>>,
    /// 全量台账 JSON 响应字节缓存：(data_rev, project_key, sync_version, bytes)，rev 变化自动失效。
    ledger_bytes_cache: Mutex<Option<(u64, String, bool, u64, Arc<Vec<u8>>)>>,
    /// 首页各月汇总 JSON 响应字节缓存：(data_rev, project_key, sync_version, bytes)。
    overview_bytes_cache: Mutex<Option<(u64, String, u64, Arc<Vec<u8>>)>>,
    /// 单月实测记录 / 承租记录响应字节缓存：(data_rev, project_key, month, sync_version, bytes)。
    records_bytes_cache: Mutex<Option<(u64, String, String, u64, Arc<Vec<u8>>)>>,
    tenant_records_bytes_cache: Mutex<Option<(u64, String, String, u64, Arc<Vec<u8>>)>>,
}

/// 明确只接受 POST 的业务数据写路由：防止 PUT/GET 等非 POST 写入落库却跳过写后刷新块。
fn is_strict_post_business_write(path: &str) -> bool {
    matches!(path,
        "/api/project/create" | "/api/project/save" | "/api/project/rename" | "/api/project/delete"
        | "/api/project/staff/add" | "/api/ignore/set" | "/api/tenant/base/save" | "/api/tenant/rename"
        | "/api/record/save" | "/api/record/delete" | "/api/tenant/records/save" | "/api/tenant/record/delete"
        | "/api/building/save"
        | "/api/photo/upload" | "/api/photo/delete" | "/api/photo/rotate" | "/api/photo/clear"
        | "/api/tenant/photo/upload" | "/api/tenant/photo/delete"
        | "/api/daily/photo/upload" | "/api/daily/photo/delete" | "/api/daily/photo/rotate" | "/api/daily/photo/clear"
        | "/api/daily/video/delete" | "/api/daily/link"
        | "/api/ledger/save" | "/api/ledger/delete" | "/api/ledger/batch" | "/api/ledger/manual/batch-add"
        | "/api/tenant/library/save" | "/api/note/library/save" | "/api/conflict/resolve"
        | "/api/restore" | "/api/trash/restore" | "/api/trash/purge"
    )
}

/// base64 单文件/批次追加上限字符数（与 64 MiB 二进制请求体上限同量级，防直接 dispatch 传入超大 base64 撑爆内存）。
const MAX_BATCH_ADD_B64_STR: usize = 64 * 1024 * 1024;
/// 普通上传单张图片 base64 字符串上限（对应解码后 ≤64 MiB 约 90 MiB 文本）。
const MAX_PHOTO_B64_STR: usize = 90 * 1024 * 1024;
/// 单次普通上传接口允许的最大照片张数。
const MAX_PHOTOS_PER_UPLOAD_REQ: usize = 200;

/// 纵深防御：拿 ds 锁后核对当前 Dataset 所属项目与请求目标项目一致，防并发切项目时把 A 表单写进 B。
fn project_matches_dataset(ds: &Dataset, project: &str) -> bool {
    if project.is_empty() {
        return true;
    }
    if ds.project_key.is_empty() {
        return false;
    }
    match ds.projects.iter().find(|(k, n)| n == project || k == project) {
        Some((k, _)) => &ds.project_key == k,
        None => false,
    }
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
        let init_done = ds.init_ops_done();
        // 数据根就是 data_dir 本身（itm.db / sync / photos / blobs 都在其下）。
        let sync = crate::sync_service::SyncService::new(data_dir.clone()).ok();
        Self {
            ds: Arc::new(Mutex::new(ds)),
            data_dir,
            exports: crate::export::ExportState::new(),
            sync,
            update: std::sync::Arc::new(update),
            last_sync_version: std::sync::atomic::AtomicU64::new(0),
            request_lock: Mutex::new(()),
            tasks: crate::tasks::TaskRegistry::new(),
            blobs_gc_running: Arc::new(AtomicBool::new(false)),
            daily_hash_cache: Arc::new(Mutex::new(crate::daily::HashCache::new())),
            init_ops_done: AtomicBool::new(init_done),
            photo_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            shutting_down: Arc::new(AtomicBool::new(false)),
            restoring: AtomicBool::new(false),
            daily_days_cache: Mutex::new(None),
            ledger_bytes_cache: Mutex::new(None),
            overview_bytes_cache: Mutex::new(None),
            records_bytes_cache: Mutex::new(None),
            tenant_records_bytes_cache: Mutex::new(None),
        }
    }

    /// 保证 data/import 存在并返回它，避免回退到 data_dir 导致数据根错位。
    fn ensure_import_dir(data_dir: &std::path::Path) -> PathBuf {
        let import_dir = data_dir.join("import");
        if !import_dir.is_dir() {
            let _ = std::fs::create_dir_all(&import_dir);
        }
        import_dir
    }

    fn current_sync_version(&self) -> u64 {
        self.sync.as_ref().map(|s| s.data_version()).unwrap_or(0)
    }

    /// 热重载：复用当前 SQLite 连接（保留签名时钟与密钥，不重复 quick_check/migrate/密钥读盘），
    /// 在锁外重建投影后原子替换内存视图，缩短持锁时间。
    fn reload(&self) {
        let (prev_store, prev_init) = {
            let mut ds = self.ds.lock().unwrap();
            (ds.store.take(), ds.init_ops_done())
        };
        let fresh = Dataset::load_reusing(Self::ensure_import_dir(&self.data_dir), prev_store, prev_init);
        self.init_ops_done.store(fresh.init_ops_done(), Ordering::SeqCst);
        if let Ok(mut ds) = self.ds.lock() {
            *ds = fresh;
        }
    }

    /// 主分派：返回 None 表示未知 API（交给调用方回 404）。
    pub fn dispatch(&self, req: &Request) -> Option<Response> {
        // 超轻量数据版本查询：只读原子版本号，不占请求锁与 Dataset 锁，供前端切页 DOM 缓存校验数据是否变化。
        if req.method == "GET" && req.path == "/api/data/rev" {
            return Some(Response::json(200, &ok_data(json!({ "rev": itm_view::rev() }))));
        }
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
        if req.path == "/api/progress/cancel" || req.path == "/api/cancel" || req.path == "/api/export/cancel" {
            let id = if req.method == "POST" { req.b("task") } else { req.q("task") };
            let id = if id.is_empty() { req.q("task") } else { id };
            if !id.is_empty() { let _ = self.exports.cancel(id); }
            let ok_cancel = self.tasks.cancel(id);
            return Some(Response::json(200, &ok_data(serde_json::json!({ "cancelled": ok_cancel }))));
        }
        // 冲突收件箱查询：只读内存 Dataset 已加载冲突列表，不占 request_lock 也不重开数据库（轻量秒回）。
        if req.method == "GET" && req.path == "/api/conflicts" {
            let items = self.conflicts_json();
            let count = items.len();
            return Some(Response::json(200, &ok_data(serde_json::json!({ "count": count, "items": items }))));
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
        if req.method == "POST" && req.path == "/api/update/cancel" {
            // 取消必须放在请求锁外：update/apply 正在下载时锁外立即生效。
            self.update.cancel();
            return Some(Response::json(200, &ok()));
        }
        if req.method == "POST" && req.path == "/api/update/apply" {
            // 下载/验签/安装可能持续几十秒，放到请求锁外，避免界面其它请求排队；
            // 进度查询 /api/update/status 同样在锁外，能实时刷新。
            return Some(Response::json(200, &self.update_apply()));
        }
        // ---- 后台任务中心与后台批量上传接口：全部放在 request_lock 外处理 ----
        // 长任务线程与前端进度查询都不受全局请求锁阻塞；只有 begin/export 启动瞬间短暂借锁拍数据快照。
        if req.method == "GET" {
            match req.path.as_str() {
                "/api/tasks/active" => {
                    return Some(Response::json(200, &ok_data(json!({
                        "active": self.tasks.active_snapshots().iter().map(|t| t.to_json()).collect::<Vec<_>>(),
                        "unacked": self.tasks.unacked_snapshots().iter().map(|t| t.to_json()).collect::<Vec<_>>(),
                    }))));
                }
                "/api/photo-batches/pending" => {
                    let list = crate::upload_batch::list_unfinished_batches(&self.data_dir, &self.tasks);
                    return Some(Response::json(200, &ok_data(json!(list))));
                }
                "/api/video-batches/pending" => {
                    if self.restoring.load(Ordering::SeqCst) {
                        return Some(Response::json(200, &err("正在恢复备份，请稍后再试")));
                    }
                    let list = crate::video_upload::list_unfinished_video_batches(&self.data_dir, &self.tasks);
                    return Some(Response::json(200, &ok_data(json!(list))));
                }
                "/api/photo-batch/detail" => {
                    return Some(Response::json(200, &match crate::upload_batch::batch_detail_json(&self.data_dir, req.q("batch")) {
                        Ok(v) => ok_data(v),
                        Err(e) => err(e),
                    }));
                }
                _ => {}
            }
        }
        if req.method == "POST" {
            match req.path.as_str() {
                "/api/tasks/ack" => {
                    if req.body.get("all").and_then(|v| v.as_bool()).unwrap_or(false) {
                        self.tasks.ack_all();
                    } else {
                        self.tasks.ack(req.b("task"));
                    }
                    return Some(Response::json(200, &ok()));
                }
                "/api/tasks/export" => return Some(Response::json(200, &self.start_export_task(req))),
                "/api/tasks/retry" => return Some(Response::json(200, &self.tasks_retry(req))),
                "/api/update/restart-now" => return Some(Response::json(200, &self.update_restart_now())),
                "/api/update/postpone-restart" => {
                    // 只暂停前端的「自动重启」意图，保留后端 ready_to_restart 标记：
                    // 用户随时可以手动点「立即重启生效」完成重启，文件已安装好不会丢。
                    if let Some(sync) = &self.sync { sync.set_paused(false); }
                    return Some(Response::json(200, &ok()));
                }
                "/api/daily/video/begin" => return Some(Response::json(200, &self.daily_video_begin(req))),
                "/api/daily/video/chunk" => return Some(Response::json(200, &self.daily_video_chunk(req))),
                "/api/daily/video/status" => return Some(Response::json(200, &self.daily_video_status(req))),
                "/api/daily/video/start" => return Some(Response::json(200, &self.daily_video_start(req))),
                "/api/photo-batch/begin" => return Some(Response::json(200, &self.photo_batch_begin(req))),
                "/api/photo-batch/add" => return Some(Response::json(200, &self.photo_batch_add(req))),
                "/api/photo-batch/add-staged" => {
                    if self.restoring.load(Ordering::SeqCst) {
                        return Some(Response::json(200, &err("正在恢复备份，请稍后再试")));
                    }
                    let r = crate::upload_batch::append_staged_item(
                        &self.data_dir, req.b("batch_id"), req.b("staged_batch"), req.b("staged_id"), req.b("name"),
                    );
                    return Some(Response::json(200, &match r {
                        Ok(v) => ok_data(v),
                        Err(e) => err(e),
                    }));
                }
                "/api/photo-batch/start" => {
                    if self.restoring.load(Ordering::SeqCst) {
                        return Some(Response::json(200, &err("正在恢复备份，请稍后再试")));
                    }
                    let r = crate::upload_batch::start_batch_task(
                        &self.data_dir, self.ds.clone(), self.daily_hash_cache.clone(),
                        self.photo_epoch.clone(), self.sync.clone(), &self.tasks,
                        req.b("batch_id"), "pending", req.b("task"),
                    );
                    return Some(Response::json(200, &match r {
                        Ok(v) => ok_data(v),
                        Err(e) => err(e),
                    }));
                }
                "/api/photo-batch/retry" => {
                    if self.restoring.load(Ordering::SeqCst) {
                        return Some(Response::json(200, &err("正在恢复备份，请稍后再试")));
                    }
                    let mode = if req.b("mode") == "pending" { "pending" } else { "failed" };
                    let r = crate::upload_batch::start_batch_task(
                        &self.data_dir, self.ds.clone(), self.daily_hash_cache.clone(),
                        self.photo_epoch.clone(), self.sync.clone(), &self.tasks,
                        req.b("batch_id"), mode, req.b("task"),
                    );
                    return Some(Response::json(200, &match r {
                        Ok(v) => ok_data(v),
                        Err(e) => err(e),
                    }));
                }
                "/api/photo-batch/discard" => {
                    if self.restoring.load(Ordering::SeqCst) {
                        return Some(Response::json(200, &err("正在恢复备份，请稍后再试")));
                    }
                    return Some(Response::json(200, &match crate::upload_batch::discard_batch(&self.data_dir, &self.tasks, req.b("batch_id")) {
                        Ok(n) => ok_data(json!({ "removed_unfinished": n })),
                        Err(e) => err(e),
                    }));
                }
                "/api/video-batch/retry" => {
                    if self.restoring.load(Ordering::SeqCst) {
                        return Some(Response::json(200, &err("正在恢复备份，请稍后再试")));
                    }
                    let allow_partial = req.body.get("allow_partial").and_then(|v| v.as_bool()).unwrap_or(false);
                    let mode = match req.b("mode") {
                        "pending" => "pending",
                        _ => "failed",
                    };
                    let r = crate::video_upload::start_batch_task(
                        self.data_dir.clone(), self.ds.clone(), self.photo_epoch.clone(),
                        self.sync.clone(), &self.tasks,
                        req.b("batch_id"), allow_partial, mode, req.b("task"),
                    );
                    return Some(Response::json(200, &match r {
                        Ok(v) => ok_data(v),
                        Err(e) => err(e),
                    }));
                }
                "/api/video-batch/discard" => {
                    if self.restoring.load(Ordering::SeqCst) {
                        return Some(Response::json(200, &err("正在恢复备份，请稍后再试")));
                    }
                    return Some(Response::json(200, &match crate::video_upload::discard_batch(&self.data_dir, &self.tasks, req.b("batch_id")) {
                        Ok(n) => ok_data(json!({ "removed_unfinished": n })),
                        Err(e) => err(e),
                    }));
                }
                _ => {}
            }
        }
        // 同步进行中不拦截业务操作：用户要求界面不被锁定、可继续编辑。
        // 本地写入照常落库，notify_local_change 会在本轮同步结束后自动再推一轮。
        // 串行化整个请求：active_project 是进程级全局状态，并发请求必须顺序处理，
        // 否则请求 A 切到项目 A 后、handler 执行前被请求 B 切到项目 B，数据会写错项目。
        let _req_guard = self.request_lock.lock().unwrap_or_else(|e| e.into_inner());
        let path = req.path.as_str();
        // C06 修复：业务写接口严格只收 POST，非 POST（如 PUT）直接拒绝，杜绝落库后跳过写后刷新。
        if is_strict_post_business_write(path) && req.method != "POST" {
            return Some(Response::json(405, &err("写操作接口仅支持 POST 请求")));
        }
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
        if !wanted.is_empty() && path != "/api/project/create" && !self.ensure_project(wanted) {
            // C03：传入不存在的项目名必须拒绝，绝不能忽略 ensure_project(false) 改写/删除当前项目数据。
            return Some(Response::json(200, &err("项目不存在或已被移除")));
        }
        // 大列表读接口：按 (数据版本 rev, 项目, 同步版本) 缓存序列化后的响应字节。
        // 命中时直接拷贝字节返回，省去每次构造 1.4 万个 JSON 对象（约 28 万次键名分配）再序列化的数百 ms 开销。
        if req.method == "GET" {
            if path == "/api/ledger" {
                let bytes = self.ledger_cached_bytes(req.q("slim") == "1");
                return Some(Response::bytes(200, "application/json; charset=utf-8", bytes));
            }
            if path == "/api/records/overview" {
                let bytes = self.overview_cached_bytes();
                return Some(Response::bytes(200, "application/json; charset=utf-8", bytes));
            }
            if path == "/api/records" {
                let bytes = self.records_cached_bytes(req.q("month"), false);
                return Some(Response::bytes(200, "application/json; charset=utf-8", bytes));
            }
            if path == "/api/tenant/records" {
                let bytes = self.records_cached_bytes(req.q("month"), true);
                return Some(Response::bytes(200, "application/json; charset=utf-8", bytes));
            }
            if path == "/api/standard" {
                static STD_BYTES: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
                let bytes = STD_BYTES.get_or_init(|| serde_json::to_vec(&self.standard()).unwrap_or_default());
                return Some(Response::bytes(200, "application/json; charset=utf-8", bytes.clone()));
            }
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
            "/api/photo/rotate" => self.photo_rotate(req),
            "/api/conflict/resolve" => self.conflict_resolve(req),
            "/api/photo/clear" => self.photo_clear(req),
            "/api/tenant/photo/upload" => self.tenant_photo_upload(req),
            "/api/tenant/photo/delete" => self.tenant_photo_delete(req),
            "/api/daily/photos" => self.daily_photos(req),
            "/api/daily/photo/upload" => self.daily_photo_upload(req),
            "/api/daily/photo/delete" => self.daily_photo_delete(req),
            "/api/daily/photo/rotate" => self.daily_photo_rotate(req),
            "/api/daily/photo/clear" => self.daily_photo_clear(req),
            "/api/daily/link" => self.daily_link_start(req),
            "/api/daily/video/delete" => self.daily_video_delete(req),
            "/api/daily/video/open-system" => self.daily_video_open_system(req),
            "/api/clipboard/prepare" => self.clipboard_prepare(req),
            "/api/clipboard/cleanup" => {
                crate::clipboard::cleanup_clipboard_batch(&self.data_dir, req.b("batch_id"));
                ok()
            },

            // ---- 写操作：台账 ----
            "/api/ledger/save" => self.ledger_save(req),
            "/api/ledger/delete" => self.ledger_delete(req),
            "/api/ledger/batch" => self.ledger_batch(req),
            "/api/ledger/manual/batch-add" => self.ledger_manual_batch_add(req),
            "/api/ledger/manual/similar" => self.ledger_manual_similar(req),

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

            // ---- 备份 / 恢复 / 回收站 / 日志 / 数据体检 ----
            "/api/backup/save-to" => self.backup_save_to(req),
            "/api/restore" => self.restore_from_zip(req),
            "/api/trash/list" => self.trash_list(),
            "/api/trash/restore" => self.trash_restore(req),
            "/api/trash/purge" => self.trash_purge(req),
            "/api/data/suspects" => self.suspects(),
            "/api/blobs/gc" => self.blobs_gc(req),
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
            | "/api/sync2/pair/confirm" | "/api/sync2/peer/remove" | "/api/blobs/gc"
            | "/api/clipboard/prepare" | "/api/clipboard/cleanup"
            // 后台任务控制/暂存类：不改变业务数据，由后台任务自行精确通知缓存与同步
            | "/api/tasks/ack" | "/api/tasks/export" | "/api/tasks/retry"
            | "/api/photo-batch/begin" | "/api/photo-batch/add" | "/api/photo-batch/add-staged"
            | "/api/photo-batch/start" | "/api/photo-batch/retry" | "/api/photo-batch/discard"
            | "/api/daily/link"
            // 纯查询：相似/重复提示不 reload、不 bump_rev、不触发同步推送
            | "/api/ledger/manual/similar"
            | "/api/daily/video/open-system"
        ) {
            // 只有写入成功才重建内存视图：失败（校验不通过等）没有改动数据，省掉一次全量加载。
            if result.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                // 纯照片文件写操作（上传/删除/旋转/清空）只改磁盘文件与照片墓碑表，不改变
                // 巡检/走访/台账行的内存结构，无需全量重读整个 Dataset；递增照片 epoch 与数据版本号
                // 精确失效目录列表缓存、每日速览缓存与前端图片 URL 即可，同时照常事件驱动通知同步对端。
                let photo_only = matches!(path,
                    "/api/photo/upload" | "/api/photo/delete" | "/api/photo/rotate" | "/api/photo/clear"
                    | "/api/tenant/photo/upload" | "/api/tenant/photo/delete"
                    | "/api/daily/photo/upload" | "/api/daily/photo/delete" | "/api/daily/photo/rotate" | "/api/daily/photo/clear"
                    | "/api/daily/video/delete"
                );
                if photo_only {
                    self.photo_epoch.fetch_add(1, Ordering::SeqCst);
                    itm_view::bump_photo_stats_epoch();
                    itm_view::bump_rev();
                } else if matches!(path,
                    // 以下写接口在 handler 内部已同步维护好内存 Dataset 对应字段（台账三字段/手工行原地更新
                    // 或精确增量刷新、项目词库忽略名单已写内存、冲突处理内部已重载），无需全量重读整库投影。
                    "/api/ledger/save" | "/api/ledger/delete" | "/api/ledger/batch" | "/api/ledger/manual/batch-add"
                    | "/api/conflict/resolve" | "/api/project/staff/add" | "/api/ignore/set"
                    | "/api/tenant/rename"
                    | "/api/tenant/library/save" | "/api/note/library/save"
                ) {
                    itm_view::bump_rev();
                } else {
                    self.reload();
                }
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
            "data_version": itm_store::SCHEMA_VERSION,
            "data_version_supported": true,
            "isolated": false
        }))
    }

    /// 自动更新：暂停同步 → 下载并验签 → 安装 → 拉起新进程 → 响应后退出当前进程。
    fn update_apply(&self) -> Value {
        if self.shutting_down.load(Ordering::SeqCst) {
            return err("程序正在等待后台任务收尾并退出，请稍后再试");
        }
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
                // 最坏情况保护：更新包已落盘安装，但如果此刻还有导出/备份/批量上传等后台任务在跑，
                // 立刻退出进程会把它们拦腰杀断。此时恢复同步、标记「就绪待重启」，由前端在任务全部收尾后
                // （或用户手动点「立即重启」确认后）再调 /api/update/restart-now 完成重启。
                let other_tasks = self.tasks.active_snapshots();
                if !other_tasks.is_empty() {
                    resume_sync();
                    self.update.mark_pending_restart(&latest);
                    return ok_data(json!({
                        "current": cur,
                        "latest": latest,
                        "restarting": false,
                        "ready_to_restart": true,
                        "pending_tasks": other_tasks.iter().map(|t| t.label.clone()).collect::<Vec<_>>(),
                    }));
                }
                // 若没有导出/上传但当前正有一轮同步在传输，短暂等它安全写完临时文件并改名（最多 20 秒，用户取消立即不等）。
                if let Some(sync) = &self.sync {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
                    while sync.is_running() && std::time::Instant::now() < deadline {
                        if self.update.status_snapshot().get("phase").and_then(|p| p.as_str()) == Some("已取消更新") {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                }
                // 再复核一次刚等其他同步时有没有新任务开始：有则同样转「待重启」。
                let other_tasks = self.tasks.active_snapshots();
                if !other_tasks.is_empty() {
                    resume_sync();
                    self.update.mark_pending_restart(&latest);
                    return ok_data(json!({
                        "current": cur,
                        "latest": latest,
                        "restarting": false,
                        "ready_to_restart": true,
                        "pending_tasks": other_tasks.iter().map(|t| t.label.clone()).collect::<Vec<_>>(),
                    }));
                }
                self.spawn_and_exit_for_update(&cur, &latest)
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

    fn spawn_and_exit_for_update(&self, cur: &str, latest: &str) -> Value {
        let root = self.data_dir.parent().unwrap_or(&self.data_dir);
        if let Err(e) = crate::update_service::spawn_new_process() {
            let _ = itm_sync::update::rollback_pending(root);
            self.update.clear_restarting();
            if let Some(sync) = &self.sync {
                sync.set_paused(false);
            }
            return err(format!("启动新版本失败：{e}"));
        }
        crate::update_service::schedule_exit();
        ok_data(json!({ "current": cur, "latest": latest, "restarting": true }))
    }

    fn update_restart_now(&self) -> Value {
        if !self.update.is_pending_restart() {
            return err("当前没有已安装好、等待重启生效的新版本");
        }
        self.spawn_and_exit_for_update("", &self.update.status_snapshot()["latest"].as_str().unwrap_or(""))
    }

    // ===== 后台任务中心：导出 / 备份后台快照执行、一键重试、照片批次上传 =====

    /// 后台导出 / 备份启动：只在锁内短暂克隆内存快照（几毫秒），立刻释放 ds 锁与 request_lock，
    /// 由独立后台线程慢慢生成文件。导出期间其他页面读写数据完全不等它。
    fn start_export_task(&self, req: &Request) -> Value {
        if self.shutting_down.load(Ordering::SeqCst) {
            return err("程序正在收尾退出，请稍后再试");
        }
        if self.restoring.load(Ordering::SeqCst) {
            return err("正在恢复备份，请稍后再试");
        }
        let export_kind = req.b("export_kind").to_string();
        let valid_kinds = [
            "fire-word", "tenant-word", "tenant-ledger-docx", "tenant-ledger-xlsx",
            "ledger-xlsx", "photos", "videos", "backup",
        ];
        if !valid_kinds.contains(&export_kind.as_str()) {
            return err("不支持的导出类型");
        }
        // 导出/备份属于重内存与 IO 操作，同时只跑 1 个（超出明确提示并返回正在跑的任务号，前端可直接接管查看）。
        if self.tasks.running_count_by_kinds(&["export", "backup"]) > 0 {
            let running = self.tasks.active_snapshots().into_iter().find(|t| t.kind == "export" || t.kind == "backup");
            return json!({
                "ok": false,
                "error": "已有一个导出/备份任务正在进行中，可在左侧任务条查看进度；完成后再发起新的导出",
                "running_task": running.map(|t| t.id),
            });
        }

        let label = match export_kind.as_str() {
            "fire-word" => "导出消防维保报告",
            "tenant-word" => "导出承租单位检查报告",
            "tenant-ledger-docx" => "导出承租隐患台账 Word",
            "tenant-ledger-xlsx" => "导出承租隐患台账 Excel",
            "ledger-xlsx" => "导出隐患台账 Excel",
            "photos" => "导出照片包",
            "videos" => "导出每日巡检视频包",
            "backup" => "生成数据备份",
            _ => "导出",
        }
        .to_string();

        // ---- 备份：不需要 clone Dataset 行，只需在后台短暂借 ds 做 SQLite 快照后立刻放锁打包 ----
        if export_kind == "backup" {
            let dir = req.b("dir").to_string();
            let raw_name = req.b("name").to_string();
            let name = if raw_name.is_empty() { "联齐消防工作台_数据备份.zip".to_string() } else { raw_name };
            let target = if dir.is_empty() {
                self.data_dir.parent().unwrap_or(&self.data_dir).join("backups").join(&name)
            } else {
                PathBuf::from(&dir).join(&name)
            };
            // 保存目录检查与创建放到后台线程里做：失败时任务明确显示失败阶段与原因（并保留重试参数），
            // 用户清掉占用同名文件的障碍或换目录后可一键重试。
            let context = json!({ "export_kind": "backup", "filename": name, "path": target.to_string_lossy(), "label": label });
            let ds_arc = self.ds.clone();
            let data_dir = self.data_dir.clone();
            let name_c = name.clone();
            let target_c = target.clone();
            let label_c = label.clone();
            let spawned = self.tasks.spawn_singleton_as(None, &label, "backup", context, &["export", "backup"], "已有一个导出/备份任务正在进行中，可在左侧任务区查看进度；完成后再发起新的导出", move |handle| {
                if let Some(parent) = target_c.parent() {
                    if let Err(e) = std::fs::create_dir_all(parent) {
                        handle.fail(format!("无法创建备份保存目录：{e}"));
                        return Ok(Value::Null);
                    }
                }
                handle.step("正在制作数据库快照", Some(2), Some("✓ 开始生成一致性数据库快照".into()));
                let snapshot = data_dir.join(format!("backup-snapshot-{}-{}.tmp.db", std::process::id(), itm_store::new_entity_id()));
                let _ = std::fs::remove_file(&snapshot);
                let snap_res = {
                    let ds = ds_arc.lock().unwrap_or_else(|e| e.into_inner());
                    match ds.store.as_ref() {
                        Some(store) => store.backup_snapshot(&snapshot).map_err(|e| e.to_string()),
                        None => Err("数据库未打开".to_string()),
                    }
                };
                if let Err(e) = snap_res {
                    handle.fail(crate::export::humanize_os_error(&e));
                    return Ok(Value::Null);
                }
                if handle.is_cancelled() {
                    let _ = std::fs::remove_file(&snapshot);
                    handle.fail("已停止生成");
                    return Ok(Value::Null);
                }
                handle.step("正在打包数据与照片", Some(5), Some("✓ 数据库快照完成，开始打包数据与照片".into()));
                let import_dir = Self::ensure_import_dir(&data_dir);
                let mut progress = |phase: &str, done: usize, total: usize| {
                    let percent = if total > 0 {
                        Some((5.0 + (done.min(total) as f64 / total as f64 * 90.0).round()) as u8)
                    } else { Some(5) };
                    handle.stage(phase.to_string(), percent);
                };
                let write_res = itm_store::write_backup_zip_with_progress(&target_c, &snapshot, &import_dir, &mut progress);
                let _ = std::fs::remove_file(&snapshot);
                match write_res {
                    Ok(_) if !handle.is_cancelled() => {
                        let real_size = std::fs::metadata(&target_c).map(|m| m.len()).unwrap_or(0);
                        record_download(&data_dir, &name_c, &target_c, real_size);
                        let out = json!({ "filename": name_c, "path": target_c.to_string_lossy(), "size": real_size });
                        handle.succeed(Some(out), format!("✓ 备份已保存：{name_c}"));
                    }
                    Ok(_) => {
                        let _ = std::fs::remove_file(&target_c);
                        handle.fail("已停止生成");
                    }
                    Err(e) => {
                        let _ = std::fs::remove_file(&target_c);
                        handle.fail(crate::export::humanize_os_error(&e));
                    }
                }
                Ok(Value::Null)
            });
            return match spawned {
                Ok(h) => {
                    h.set_retry_payload(json!({ "endpoint": "export", "body": req.body }));
                    ok_data(json!({ "task": h.id(), "label": label_c }))
                }
                Err(e) => err(e),
            };
        }

        // ---- 导出文档/照片包：锁内 clone 快照后立刻放锁 ----
        let project = req.b("project").to_string();
        let month = req.b("month").to_string();
        let sort = if req.b("sort").is_empty() { "base".to_string() } else { req.b("sort").to_string() };
        let sections = match req.body.get("sections").and_then(|v| v.as_array()) {
            Some(arr) if arr.iter().any(|v| v.as_str() == Some("summary")) => "summary".to_string(),
            Some(arr) if arr.iter().any(|v| v.as_str() == Some("detail")) => "detail".to_string(),
            _ => "all".to_string(),
        };
        let ids: Vec<String> = req.body.get("ids").and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
        let photo_kind = if req.b("kind").is_empty() { "all".to_string() } else { req.b("kind").to_string() };
        let daily_scope = req.b("daily_scope").to_string();
        let date = req.b("date").to_string();

        if export_kind == "ledger-xlsx" && ids.is_empty() {
            return err("当前筛选没有可导出的数据");
        }

        let snap = {
            let _req_guard = self.request_lock.lock().unwrap_or_else(|e| e.into_inner());
            if !project.is_empty() && !self.ensure_project(&project) {
                return err("项目不存在或已被移除");
            }
            let ds = self.ds.lock().unwrap_or_else(|e| e.into_inner());
            ds.snapshot_for_export()
        }; // ds 锁与 request_lock 在这里立刻释放，后台导出全程不持有它们。

        let context = json!({
            "export_kind": export_kind,
            "label": label,
            "project": project,
            "month": month,
        });
        let data_dir = self.data_dir.clone();
        let exports = self.exports.clone();

        // spawn_as 同步先在注册表建好快照再返回 handle，接口返回 task id 时进度已可立即查询。
        let handle_res = self.tasks.spawn_singleton_as(None, &label, "export", context, &["export", "backup"], "已有一个导出/备份任务正在进行中，可在左侧任务区查看进度；完成后再发起新的导出", move |handle| {
            let task_str = handle.id().to_string();
            let is_cancelled = || handle.is_cancelled();
            let mut progress = task_progress(handle);
            let result = match export_kind.as_str() {
                "fire-word" => exports.fire_report(&snap, &data_dir, &project, &month, &sections, &task_str, &mut progress, &is_cancelled),
                "tenant-word" => exports.tenant_report(&snap, &data_dir, &project, &month, &sort, &task_str, &mut progress, &is_cancelled),
                "tenant-ledger-docx" => exports.tenant_ledger_docx(&snap, &data_dir, &project, &month, &sort, &task_str, &mut progress, &is_cancelled),
                "tenant-ledger-xlsx" => exports.tenant_ledger_xlsx(&snap, &data_dir, &project, &month, &sort, &task_str, &mut progress, &is_cancelled),
                "ledger-xlsx" => exports.ledger_xlsx(&snap, &data_dir, &project, Some(&ids), &task_str, &mut progress, &is_cancelled),
                "videos" => {
                    let scope_v = if daily_scope.is_empty() { "month".to_string() } else { daily_scope.clone() };
                    exports.videos_daily_zip(&snap, &data_dir, &project, &scope_v, &date, &month, &task_str, &mut progress, &is_cancelled)
                }
                "photos" => {
                    if !daily_scope.is_empty() {
                        exports.photos_daily_zip(&snap, &data_dir, &project, &daily_scope, &date, &month, photo_kind == "daily", &task_str, &mut progress, &is_cancelled)
                    } else {
                        exports.photos_zip(&snap, &data_dir, &project, &month, &photo_kind, &task_str, &mut progress, &is_cancelled)
                    }
                }
                _ => err("不支持的导出类型"),
            };
            settle(handle, &result);
            Ok(Value::Null)
        });
        match handle_res {
            Ok(h) => {
                h.set_retry_payload(json!({ "endpoint": "export", "body": req.body }));
                ok_data(json!({ "task": h.id(), "label": label }))
            }
            Err(e) => err(e),
        }
    }

    fn tasks_retry(&self, req: &Request) -> Value {
        if self.restoring.load(Ordering::SeqCst) {
            return err("正在恢复备份，请稍后再试");
        }
        if self.shutting_down.load(Ordering::SeqCst) {
            return err("程序正在收尾退出，请稍后再试");
        }
        let id = req.b("task").to_string();
        let Some(snap) = self.tasks.snapshot(&id) else {
            return err("原任务记录已不存在，请重新发起操作");
        };
        if snap.state == crate::tasks::TaskState::Running {
            return err("该任务正在运行中，无需重复重试");
        }
        match snap.kind.as_str() {
            "upload" => {
                let batch_id = snap.context.get("batch_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if batch_id.is_empty() {
                    return err("原任务缺少上传批次信息，请重新选择照片上传");
                }
                let rem = snap.result.as_ref().and_then(|r| r.get("remaining_pending")).and_then(|v| v.as_u64()).unwrap_or(0);
                let cancelled = snap.cancelled || snap.result.as_ref().and_then(|r| r.get("cancelled")).and_then(|v| v.as_bool()).unwrap_or(false);
                let mode = if rem > 0 || cancelled { "pending" } else { "failed" };
                match crate::upload_batch::start_batch_task(
                    &self.data_dir, self.ds.clone(), self.daily_hash_cache.clone(),
                    self.photo_epoch.clone(), self.sync.clone(), &self.tasks,
                    &batch_id, mode, "",
                ) {
                    Ok(v) => ok_data(v),
                    Err(e) => err(e),
                }
            }
            "video_upload" => {
                let batch_id = snap.context.get("batch_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if batch_id.is_empty() {
                    return err("原任务缺少视频批次信息，请重新发起视频上传");
                }
                let rem = snap.result.as_ref().and_then(|r| r.get("remaining_pending")).and_then(|v| v.as_u64()).unwrap_or(0);
                let cancelled = snap.cancelled || snap.result.as_ref().and_then(|r| r.get("cancelled")).and_then(|v| v.as_bool()).unwrap_or(false);
                let mode = if rem > 0 || cancelled { "pending" } else { "failed" };
                match crate::video_upload::start_batch_task(
                    self.data_dir.clone(), self.ds.clone(), self.photo_epoch.clone(),
                    self.sync.clone(), &self.tasks, &batch_id, false, mode, "",
                ) {
                    Ok(v) => ok_data(v),
                    Err(e) => err(e),
                }
            }
            "export" | "backup" => {
                let Some(mut body) = self.tasks.retry_payload(&id).and_then(|p| p.get("body").cloned()) else {
                    return err("原任务的参数已过期，请重新打开发起页面手动导出");
                };
                if let Some(obj) = body.as_object_mut() {
                    obj.remove("task");
                }
                let new_req = Request {
                    method: "POST".into(),
                    path: "/api/tasks/export".into(),
                    query: std::collections::HashMap::new(),
                    body,
                    raw_body: Vec::new(),
                };
                self.start_export_task(&new_req)
            }
            "gc" => {
                let secs = self.tasks.retry_payload(&id).and_then(|p| p.get("older_than_secs").and_then(|v| v.as_u64())).unwrap_or(86_400);
                let new_req = Request {
                    method: "POST".into(),
                    path: "/api/blobs/gc".into(),
                    query: std::collections::HashMap::new(),
                    body: json!({ "older_than_secs": secs, "task": "" }),
                    raw_body: Vec::new(),
                };
                self.blobs_gc(&new_req)
            }
            "photo_link" => {
                // ensure_project 会改进程级 active_project 并替换全局 ds，必须在 request_lock 内执行。
                // daily_link_start / start_link_task 内部均不重复获取 request_lock（已核实），故在此加锁无重入死锁；
                // export/backup 分支未持锁（start_export_task 内部自行短暂借 request_lock 拍快照）。
                let _req_guard = self.request_lock.lock().unwrap_or_else(|e| e.into_inner());
                if self.restoring.load(Ordering::SeqCst) {
                    return err("正在恢复备份，请稍后再试");
                }
                let Some(body) = self.tasks.retry_payload(&id).and_then(|p| p.get("body").cloned()) else {
                    return err("原关联任务的参数已过期，请重新从每日巡检选择照片");
                };
                let mut new_req = Request {
                    method: "POST".into(),
                    path: "/api/daily/link".into(),
                    query: std::collections::HashMap::new(),
                    body,
                    raw_body: Vec::new(),
                };
                let proj = new_req.b("project").to_string();
                if !proj.is_empty() && !self.ensure_project(&proj) {
                    return err("原项目已不存在，无法重试该关联任务");
                }
                if let Some(m) = new_req.body.as_object_mut() { m.remove("task"); }
                self.daily_link_start(&new_req)
            }
            _ => err("该类型任务不支持一键重试，请从对应功能入口重新发起"),
        }
    }

    /// 创建批量照片上传批次：在锁内解析并固定目标目录与项目 ID（防切项目后传错位置），随即放锁。
    fn photo_batch_begin(&self, req: &Request) -> Value {
        if self.shutting_down.load(Ordering::SeqCst) {
            return err("程序正在收尾退出，请稍后再试");
        }
        if self.restoring.load(Ordering::SeqCst) {
            return err("正在恢复备份，请稍后再试");
        }
        let kind = req.b("kind").to_string();
        if !matches!(kind.as_str(), "fire" | "tenant" | "daily") {
            return err("不支持的上传类型");
        }
        let month = req.b("month");
        let date = req.b("date");
        let building = req.b("building");
        let tenant = req.b("tenant");
        let project = req.b("project");

        let (dir, project_key, project_name) = {
            let _req_guard = self.request_lock.lock().unwrap_or_else(|e| e.into_inner());
            if self.restoring.load(Ordering::SeqCst) {
                return err("正在恢复备份，请稍后再试");
            }
            if !project.is_empty() {
                if !self.ensure_project(project) {
                    return err("项目不存在");
                }
            }
            let ds = self.ds.lock().unwrap_or_else(|e| e.into_inner());
            let pkey = ds.project_key.clone();
            if pkey.is_empty() {
                return err("请先选择项目");
            }
            match kind.as_str() {
                "fire" => {
                    if !valid_month(month) { return err("月份格式不正确（应为 YYYY-MM）"); }
                    let Some(d) = resolve_fire_photo_dir(&ds, &pkey, month, building) else {
                        return err("名册中找不到该楼栋，请先在「基础信息管理」中确认楼栋名单");
                    };
                    (d, pkey, ds.project_name.clone())
                }
                "tenant" => {
                    if !valid_month(month) { return err("月份格式不正确（应为 YYYY-MM）"); }
                    let Some(d) = resolve_tenant_photo_dir(&ds, &pkey, month, tenant) else {
                        return err("名册中找不到该承租单位，请先在「基础信息管理」中确认承租名单");
                    };
                    (d, pkey, ds.project_name.clone())
                }
                "daily" => {
                    if !valid_date(date) { return err("日期格式不正确（应为 YYYY-MM-DD）"); }
                    (crate::daily::daily_photo_dir(&ds, date), pkey, ds.project_name.clone())
                }
                _ => unreachable!(),
            }
        }; // 立刻释放 request_lock 与 ds 锁

        match crate::upload_batch::create_batch(&self.data_dir, &req.body, &dir, &project_key, &project_name) {
            Ok(batch_id) => ok_data(json!({ "batch_id": batch_id })),
            Err(e) => err(e),
        }
    }

    fn photo_batch_add(&self, req: &Request) -> Value {
        if self.restoring.load(Ordering::SeqCst) {
            return err("正在恢复备份，请稍后再试");
        }
        let (batch_id, name, bytes_slice);
        let decoded_buf: Vec<u8>;
        // main.rs 对 application/octet-stream 二进制请求会把 body 置为 Null、原始字节放 raw_body；
        // 因此 body.is_null() 或 raw_body 非空都走二进制通道。0 字节是字节未送达，不能落入 JSON 分支误报“缺少文件名”。
        let is_binary_channel = req.body.is_null() || !req.raw_body.is_empty();
        if is_binary_channel {
            if req.raw_body.is_empty() {
                return err("照片文件字节未送达（收到 0 字节），请重新上传");
            }
            if req.raw_body.len() > crate::upload_batch::MAX_SINGLE_BYTES {
                return err(format!("上传内容过大（超过上限 {} MB）", crate::upload_batch::MAX_SINGLE_BYTES / 1024 / 1024));
            }
            batch_id = req.q("batch").to_string();
            name = req.q("name").to_string();
            // 直接借用 req.raw_body 切片，零整文件复制。
            bytes_slice = req.raw_body.as_slice();
        } else {
            batch_id = if !req.b("batch_id").is_empty() { req.b("batch_id").to_string() } else { req.b("batch").to_string() };
            name = req.b("name").to_string();
            if req.b("data").len() > MAX_BATCH_ADD_B64_STR {
                return err(format!("上传内容过大（超过上限 {} MB）", crate::upload_batch::MAX_SINGLE_BYTES / 1024 / 1024));
            }
            match base64_decode(req.b("data")) {
                Ok(b) => {
                    if b.len() > crate::upload_batch::MAX_SINGLE_BYTES {
                        return err(format!("上传内容过大（超过上限 {} MB）", crate::upload_batch::MAX_SINGLE_BYTES / 1024 / 1024));
                    }
                    decoded_buf = b;
                    bytes_slice = decoded_buf.as_slice();
                }
                Err(_) => return err("照片数据编码损坏"),
            }
        }
        if batch_id.is_empty() || name.is_empty() {
            return err("缺少批次号或照片文件名");
        }
        match crate::upload_batch::append_item_bytes(&self.data_dir, &batch_id, &name, bytes_slice, false) {
            Ok(v) => ok_data(v),
            Err(e) => err(e),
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
        if ds.problem_library.is_empty() {
            let touched = ds.store.as_ref()
                .and_then(|st| st.library_touched("problem").ok())
                .unwrap_or(false);
            // 全新未导入词库且用户从未编辑/主动清空过：直接返回内置短语库供预填与展示；
            // 一旦用户主动清空（touched=true）则尊重空词库，绝不自动复活内置项（BUG-031）。
            if !touched {
                let builtin: Vec<Value> = crate::builtin_library::BUILTIN_PROBLEM_LIBRARY
                    .iter().map(|(p, a)| json!([p, a])).collect();
                return ok_data(json!(builtin));
            }
        }
        let rules: Vec<Value> = ds.problem_library.iter().map(|(p, a)| json!([p, a])).collect();
        ok_data(json!(rules))
    }

    fn note_library(&self) -> Value {
        let ds = self.ds.lock().unwrap();
        ok_data(json!(ds.note_library))
    }

    // ===== 消防实测 =====
    fn months(&self, _project: &str) -> Value {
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

    fn records_overview(&self, _project: &str) -> Value {
        let ds = self.ds.lock().unwrap();
        // 先并行预热未命中目录缓存的照片目录：避免在全局请求锁内串行 read_dir 上千个目录造成首屏数秒等待。
        prewarm_photo_dir_cache(ds.inspections.iter().map(|r| ds.inspection_photo_dir(r)).collect());
        let mut out = Map::new();
        for r in ds.inspections.iter() {
            let month = &r.month;
            let bname = &r.building;
            // 与旧版一致：类型和描述都为空的异常项不计入异常数。
            let count_valid = |s: &itm_view::SystemRow| {
                s.findings.iter().filter(|f| !f.system.trim().is_empty() || !f.desc.trim().is_empty()).count()
            };
            let abn: usize = r.systems.iter().map(count_valid).sum();
            let photos = photo_files_arc(&ds.inspection_photo_dir(r)).len();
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

    fn ledger_cached_bytes(&self, slim: bool) -> Vec<u8> {
        let ds = self.ds.lock().unwrap();
        let rev = itm_view::rev();
        let pk = ds.project_key.clone();
        drop(ds);
        let sv = self.current_sync_version();
        if let Ok(g) = self.ledger_bytes_cache.lock() {
            if let Some((crev, cpk, cslim, csv, bytes)) = g.as_ref() {
                if *crev == rev && cpk == &pk && *cslim == slim && *csv == sv {
                    return bytes.as_ref().clone();
                }
            }
        }
        let bytes = Arc::new({
            let ds = self.ds.lock().unwrap();
            ledger_fast_bytes(&ds, slim)
        });
        if let Ok(mut g) = self.ledger_bytes_cache.lock() {
            *g = Some((rev, pk, slim, sv, bytes.clone()));
        }
        bytes.as_ref().clone()
    }

    fn records_cached_bytes(&self, month: &str, tenant: bool) -> Vec<u8> {
        let rev = itm_view::rev();
        let (pk, month_str) = {
            let ds = self.ds.lock().unwrap();
            (ds.project_key.clone(), month.to_string())
        };
        let sv = self.current_sync_version();
        let cache = if tenant { &self.tenant_records_bytes_cache } else { &self.records_bytes_cache };
        if let Ok(g) = cache.lock() {
            if let Some((crev, cpk, cm, csv, bytes)) = g.as_ref() {
                if *crev == rev && cpk == &pk && cm == &month_str && *csv == sv {
                    return bytes.as_ref().clone();
                }
            }
        }
        let bytes = Arc::new({
            let ds = self.ds.lock().unwrap();
            if tenant { tenant_records_fast_bytes(&ds, &month_str) } else { records_fast_bytes(&ds, &month_str) }
        });
        if let Ok(mut g) = cache.lock() {
            *g = Some((rev, pk, month_str, sv, bytes.clone()));
        }
        bytes.as_ref().clone()
    }

    fn overview_cached_bytes(&self) -> Vec<u8> {
        let rev = itm_view::rev();
        let (pk, project_name) = {
            let ds = self.ds.lock().unwrap();
            (ds.project_key.clone(), ds.project_name.clone())
        };
        let sv = self.current_sync_version();
        if let Ok(g) = self.overview_bytes_cache.lock() {
            if let Some((crev, cpk, csv, bytes)) = g.as_ref() {
                if *crev == rev && cpk == &pk && *csv == sv {
                    return bytes.as_ref().clone();
                }
            }
        }
        let val = self.records_overview(&project_name);
        let bytes = Arc::new(serde_json::to_vec(&val).unwrap_or_default());
        if let Ok(mut g) = self.overview_bytes_cache.lock() {
            *g = Some((rev, pk, sv, bytes.clone()));
        }
        bytes.as_ref().clone()
    }

    fn records(&self, _project: &str, month: &str) -> Value {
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

    fn photos(&self, _project: &str, month: &str, building: &str) -> Value {
        let ds = self.ds.lock().unwrap();
        let files = resolve_fire_photo_dir(&ds, &ds.project_key, month, building)
            .map(|dir| list_photo_files(&dir))
            .unwrap_or_default();
        ok_data(json!(files))
    }

    fn photo_months(&self, _project: &str) -> Value {
        let ds = self.ds.lock().unwrap();
        // 只为「尚未确认有照片的月份」定位一个代表目录扫描即可：一个月份只要找到 1 张实测照片就有该月，
        // 旧实现逐条记录扫目录并收集排序全部文件名（1931 条记录时耗时 2.4 秒），现降到每月最多查一次。
        let mut found: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut checked_empty_dirs: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
        for r in &ds.inspections {
            if found.contains(&r.month) {
                continue;
            }
            let dir = ds.inspection_photo_dir(r);
            if checked_empty_dirs.contains(&dir) {
                continue;
            }
            if photo_files_arc(&dir).is_empty() {
                checked_empty_dirs.insert(dir);
            } else {
                found.insert(r.month.clone());
            }
        }
        // 兼容「照片已上传但对应巡检记录已删」的月份？原实现也只统计 ds.inspections 中有记录的月份，口径完全一致。
        let months: Vec<String> = found.into_iter().collect();
        ok_data(json!(months))
    }

    // ===== 承租月检 =====
    fn tenant_base(&self, _project: &str) -> Value {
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

    fn tenant_months(&self, _project: &str) -> Value {
        let ds = self.ds.lock().unwrap();
        let mut months: Vec<String> = ds.visits.iter().map(|v| v.month.clone()).collect();
        months.sort();
        months.dedup();
        ok_data(json!(months))
    }

    fn tenant_records(&self, _project: &str, month: &str) -> Value {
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

    fn tenant_photos(&self, _project: &str, month: &str, tenant: &str) -> Value {
        let ds = self.ds.lock().unwrap();
        let files = resolve_tenant_photo_dir(&ds, &ds.project_key, month, tenant)
            .map(|dir| list_photo_files(&dir))
            .unwrap_or_default();
        ok_data(json!(files))
    }

    // ===== 台账 =====
    fn ledger(&self, _project: &str) -> Value {
        let ds = self.ds.lock().unwrap();
        let records: Vec<Value> = ds.ledger.iter().map(ledger_row_json).collect();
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

    /// 批量新增手工隐患（每日巡检「添加隐患」入口）：
    /// - 发现日期强制使用传入的当天日期 `date`（服务端校验合法 YYYY-MM-DD），不接受客户端另改；
    /// - 服务端按「同楼宇/单位名称 + 完全相同问题描述」（与前端原判重口径一致，不分日期）去重跳过；
    /// - 单事务一次性写入全部新条目并写操作日志，失败整批回滚（红线 1：不部分写入）；
    /// - 最后只做一次内存视图重载，替代原来逐条 HTTP + 逐条全量重载导致的秒级延迟。
    fn ledger_manual_batch_add(&self, req: &Request) -> Value {
        let project = req.b("project");
        if project.is_empty() || !self.ensure_project(project) { return err("项目不存在"); }
        let date = req.b("date").trim().to_string();
        if !valid_date(&date) { return err("发现日期格式不正确（应为 YYYY-MM-DD）"); }
        let empty_arr = Vec::new();
        let arr = req.body.get("items").and_then(|v| v.as_array()).unwrap_or(&empty_arr);
        if arr.is_empty() { return err("没有可保存的隐患内容"); }
        if arr.len() > 500 { return err("单次最多保存 500 条隐患，请分批提交"); }

        let mut ds = self.ds.lock().unwrap();
        // 写库前先做签名身份保护检查，禁止先绕过保护落物化表、再被后续刷新步骤拦截报「未写入」的假失败。
        if let Err(e) = ds.ensure_store_writable() { return err(e); }
        let mut seen: std::collections::HashSet<(String, String)> = ds.ledger.iter()
            .filter(|r| r.source_kind == itm_view::LedgerSource::Manual)
            .map(|r| (r.building.trim().to_string(), r.desc.trim().to_string()))
            .collect();
        let month = date[..7].to_string();
        let project_key = ds.project_key.clone();
        let mut prepared: Vec<(itm_store::ManualLedger, itm_store::LedgerEdit)> = Vec::new();
        let mut skipped_texts: Vec<String> = Vec::new();
        let mut batch_bad = 0usize;
        for it in arr {
            let building = truncate_text(it.get("building").and_then(|v| v.as_str()).unwrap_or(""), 120).trim().to_string();
            let desc = truncate_text(it.get("desc").and_then(|v| v.as_str()).unwrap_or(""), 1000).trim().to_string();
            let remark = truncate_text(it.get("remark").and_then(|v| v.as_str()).unwrap_or(""), 1000);
            if building.is_empty() || desc.is_empty() { batch_bad += 1; continue; }
            let key = (building.clone(), desc.clone());
            if !seen.insert(key) {
                skipped_texts.push(desc);
                continue;
            }
            let id = itm_store::new_entity_id();
            prepared.push((
                itm_store::ManualLedger {
                    id,
                    project: project_key.clone(),
                    building,
                    month: month.clone(),
                    system: String::new(),
                    desc,
                    found_date: date.clone(),
                },
                itm_store::LedgerEdit { remark, repairer: String::new(), close_date: String::new() },
            ));
        }

        let mut saved = 0usize;
        if !prepared.is_empty() {
            let res = match ds.store.as_mut() {
                Some(store) => store.add_manual_ledger_batch_atomic(&prepared, &project_key),
                None => Err("数据库未打开".to_string()),
            };
            match res {
                Ok(n) => saved = n,
                Err(e) => return err(format!("批量保存隐患失败，整批未写入：{e}")),
            }
            if let Err(e) = ds.refresh_manual_rows() {
                return err(format!("刷新台账视图失败（数据已落库）：{e}"));
            }
        }
        let hazards: Vec<Value> = ds.ledger.iter()
            .filter(|r| r.source_kind == itm_view::LedgerSource::Manual && r.found_date == date)
            .map(ledger_row_json)
            .collect();
        let meta_final = self.ledger_meta_json_locked(&ds);
        drop(ds);
        ok_data(json!({
            "saved": saved,
            "skipped": skipped_texts.len(),
            "skippedTexts": skipped_texts,
            "invalid": batch_bad,
            "hazards": hazards,
            "元数据": meta_final,
        }))
    }

    fn ledger_meta_json_locked(&self, ds: &Dataset) -> Value {
        json!({
            "楼栋": ds.buildings.iter().map(|b| b.name.clone()).collect::<Vec<_>>(),
            "承租单位": ds.tenant_names,
            "人员库": ds.staff
        })
    }

    /// 轻量相似/重复手工隐患查询：供每日巡检录入提示使用，避免前端拉取并常驻全量数 MB 台账 JSON。
    fn ledger_manual_similar(&self, req: &Request) -> Value {
        let project = req.b("project");
        if project.is_empty() || !self.ensure_project(project) { return err("项目不存在"); }
        let building = req.b("building").trim().to_string();
        let problem = req.b("problem").trim().to_string();
        let date = req.b("date").trim().to_string();
        let ds = self.ds.lock().unwrap();
        // 拆分多行做精确重复比对（与前端 ledgerSplitForInput 简化规则一致：按换行/分号拆）
        let raw_lines: Vec<String> = problem
            .split(|c: char| c == '\n' || c == '\r' || c == '；' || c == ';')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let mut exact_texts: Vec<String> = Vec::new();
        if !building.is_empty() {
            for line in &raw_lines {
                let dup = ds.ledger.iter().any(|r| {
                    r.source_kind == itm_view::LedgerSource::Manual && r.building == building && r.desc.trim() == line
                });
                if dup && !exact_texts.contains(line) { exact_texts.push(line.clone()); }
            }
        }
        let terms: Vec<String> = problem
            .split(|c: char| !c.is_alphanumeric())
            .map(|s| s.trim().to_string())
            .filter(|s| s.chars().count() >= 2)
            .take(4)
            .collect();
        let mut similar: Vec<Value> = Vec::new();
        if !terms.is_empty() || !building.is_empty() {
            for r in ds.ledger.iter().filter(|r| r.source_kind == itm_view::LedgerSource::Manual) {
                if similar.len() >= 3 { break; }
                if exact_texts.iter().any(|t| r.desc.trim() == t && r.building == building) { continue; }
                let desc = &r.desc;
                let hit = terms.iter().any(|t| desc.contains(t.as_str())) || (desc.chars().count() >= 2 && problem.contains(desc.as_str()));
                if hit || (raw_lines.is_empty() && !building.is_empty() && r.building == building && desc.contains(&building)) {
                    similar.push(json!({
                        "building": r.building, "desc": r.desc, "found_date": r.found_date, "close_date": r.close_date
                    }));
                }
            }
        }
        let day_count = if valid_date(&date) {
            ds.ledger.iter().filter(|r| r.source_kind == itm_view::LedgerSource::Manual && r.found_date == date).count()
        } else { 0 };
        ok_data(json!({ "exactTexts": exact_texts, "similar": similar, "dayCount": day_count }))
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
        let is_cancelled = || self.tasks.is_cancelled(&task) || self.exports.is_cancelled(&task);
        let result = self.exports.fire_report(&ds, &self.data_dir, &project, &month, sections, &task, &mut progress, &is_cancelled);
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
        let is_cancelled = || self.tasks.is_cancelled(&task) || self.exports.is_cancelled(&task);
        let result = self.exports.tenant_report(&ds, &self.data_dir, &project, &month, sort, &task, &mut progress, &is_cancelled);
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
        let is_cancelled = || self.tasks.is_cancelled(&task) || self.exports.is_cancelled(&task);
        let result = self.exports.tenant_ledger_docx(&ds, &self.data_dir, &project, &month, sort, &task, &mut progress, &is_cancelled);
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
        let is_cancelled = || self.tasks.is_cancelled(&task) || self.exports.is_cancelled(&task);
        let result = self.exports.tenant_ledger_xlsx(&ds, &self.data_dir, &project, &month, sort, &task, &mut progress, &is_cancelled);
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
        let is_cancelled = || self.tasks.is_cancelled(&task) || self.exports.is_cancelled(&task);
        let result = self.exports.ledger_xlsx(&ds, &self.data_dir, &project, Some(&ids), &task, &mut progress, &is_cancelled);
        settle(&handle, &result);
        result
    }

    fn export_photos(&self, req: &Request) -> Value {
        let project = req.b("project");
        let month = req.b("month");
        let kind = req.b("kind");
        let daily_scope = req.b("daily_scope");
        let date = req.b("date");
        let task = req.b("task");
        let handle = self.tasks.begin(&task, "导出照片包");
        let mut progress = task_progress(&handle);
        let ds = self.ds.lock().unwrap();
        let is_cancelled = || self.tasks.is_cancelled(&task) || self.exports.is_cancelled(&task);
        let result = if !daily_scope.is_empty() {
            self.exports.photos_daily_zip(&ds, &self.data_dir, &project, daily_scope, &date, &month, kind == "daily", &task, &mut progress, &is_cancelled)
        } else {
            self.exports.photos_zip(&ds, &self.data_dir, &project, &month, &kind, &task, &mut progress, &is_cancelled)
        };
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
                    let prev_store = ds.store.take();
                    let prev_init = ds.init_ops_done();
                    let fresh = Dataset::load_reusing(Self::ensure_import_dir(&self.data_dir), prev_store, prev_init);
                    self.init_ops_done.store(fresh.init_ops_done(), Ordering::SeqCst);
                    *ds = fresh;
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
        // C01：优先用 body.project 定位目标项目；未传 project 时按 name 定位并确保 ds 切到该项目，
        // 绝不把请求内容写到当前恰好停驻的另一项目上。
        let req_project = req.b("project");
        let target_project = if !req_project.trim().is_empty() { req_project.trim() } else { name.trim() };
        if !target_project.is_empty() && !self.ensure_project(target_project) {
            return err(format!("项目「{target_project}」不存在"));
        }
        // C02：楼栋名称合法性预检全部前置到 save_project_info（封面提交）之前，非法楼栋整批 0 写入。
        let prechecked_buildings: Option<Vec<(String, Option<Vec<String>>)>> =
            if let Some(buildings) = data.get("楼栋").and_then(|v| v.as_array()) {
                let mut list: Vec<(String, Option<Vec<String>>)> = Vec::new();
                for b in buildings {
                    let nm = b.get("名称").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                    if nm.is_empty() { continue; }
                    if !valid_entity_name(&nm) {
                        return err(format!("楼栋名称「{nm}」不合法：不能含路径符号或特殊字符"));
                    }
                    let systems = b.get("系统").and_then(|v| v.as_array())
                        .map(|a| a.iter().filter_map(|s| s.get("名称").and_then(|n| n.as_str()).map(|x| x.to_string())).collect());
                    list.push((nm, systems));
                }
                Some(list)
            } else {
                None
            };
        let s = |k: &str| data.get(k).and_then(|v| v.as_str()).unwrap_or("");
        // 人员库数组 → 换行分隔字符串
        let staff = match data.get("人员库").and_then(|v| v.as_array()) {
            Some(arr) => arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join("\n"),
            None => s("人员库").to_string(),
        };
        let mut ds = self.ds.lock().unwrap();
        if let Err(e) = ds.save_project_info(
            name,
            s("维保单位"),
            s("维保人员"),
            s("技术负责人"),
            &staff,
        ) {
            return err(e);
        }
        // 楼栋增删：旧版前端把整个 proj（含楼栋）放进 data，必须按它同步楼栋名单。
        // 红线 1：所有落库错误如实返回且同步 reload 内存视图，绝不 let _ = 吞错仍报 ok()。
        if let Some(wanted) = prechecked_buildings {
            let wanted = wanted;
            let wanted_names: Vec<String> = wanted.iter().map(|(n, _)| n.clone()).collect();
            let existing: Vec<String> = ds.buildings.iter().map(|b| b.name.clone()).collect();
            for nm in &existing {
                if !wanted_names.contains(nm) {
                    if let Err(e) = ds.delete_building(nm) {
                        drop(ds);
                        self.reload();
                        return err(format!("移除楼栋「{nm}」失败：{e}"));
                    }
                }
            }
            for (nm, systems) in &wanted {
                if let Some(systems) = systems {
                    if let Err(e) = ds.save_building(nm, systems.clone()) {
                        drop(ds);
                        self.reload();
                        return err(format!("保存楼栋「{nm}」配置失败：{e}"));
                    }
                }
            }
        }
        drop(ds);
        self.reload();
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

    fn tenant_base_save(&self, req: &Request) -> Value {
        let project = req.b("project");
        if !self.ensure_project(project) { return err("项目不存在"); }
        let data = &req.body["data"];
        let mut names: Vec<String> = data.get("承租单位").and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str()).map(|s| truncate_text(s.trim(), 80)).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();
        // 去重 + 上限（对齐旧版 300 家 / 80 字）。
        // 必须保序去重：绝不能 names.sort()！上移/下移和新增追加的顺序都由前端排好传入，
        // 若按字典序重排会直接导致「提示已上移/已下移，但位置没变」。
        {
            let mut seen = std::collections::HashSet::new();
            names.retain(|n| seen.insert(n.clone()));
        }
        if names.len() > 300 { return err("承租单位最多 300 家"); }
        let mut ds = self.ds.lock().unwrap();
        // C05：本次名单里被去掉的原名册单位必须写软删墓碑（保留历史走访与照片），不能只写排序导致重载复活。
        let removed: Vec<String> = ds.tenant_names.iter().filter(|n| !names.contains(n)).cloned().collect();
        for n in &removed {
            if let Err(e) = ds.delete_tenant(n) { return err(format!("删除承租单位「{n}」失败：{e}")); }
        }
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
        let building = req.b("building").trim();
        if !self.ensure_project(project) { return err("项目不存在，请先在基础信息中添加项目"); }
        if !valid_month(month) { return err("月份格式不正确（应为 YYYY-MM）"); }
        if building.is_empty() { return err("楼栋名称不能为空"); }
        if !valid_entity_name(building) { return err("楼栋名称不合法"); }
        let rec = &req.body["record"];
        let s = |k: &str| rec.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        let date = s("日期");
        if !date.is_empty() && !valid_date(&date) { return err("实测日期格式不正确（应为 YYYY-MM-DD）"); }
        let handling = truncate_text(&s("处理情况"), 5000);

        // 补测日期数组 → 顿号分隔
        // D11：补测日期强制剔除与主日期相同项、非法日期并去重，保证「主日期+1 补测」计数一致。
        let mut extra_dates: Vec<String> = rec.get("补测日期").and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(|x| x.to_string())).collect())
            .unwrap_or_default();
        extra_dates.retain(|d| d != &date && valid_date(d));
        extra_dates.sort();
        extra_dates.dedup();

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
                            id, // 空 id 先留空，锁内拿到旧异常后统一按「精确 id → 同描述一对一」复用旧 id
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
        if !project_matches_dataset(&ds, project) {
            return err("项目已切换，请重试操作");
        }
        // 签名身份异常时直接拒绝，防止底层 Store 只写物化表不写 op_log 导致静默不同步/重投影丢失。
        if let Err(e) = ds.ensure_store_writable() { return err(e); }
        let active_bid = ds.building_id_by_name(building);
        // D12（用户拍板方案①）：名册内的楼正常定位；已从名册移除（软删）的楼允许维护它「已存在的历史记录」，
        // 但禁止用它新建记录；优先按稳定 building_id 匹配，不拿名字当身份（红线 3）。
        let existing = match &active_bid {
            Some(bid) => ds.inspections.iter()
                .find(|r| r.building_id == *bid && r.month == month)
                .or_else(|| ds.inspections.iter().find(|r| r.building == building && r.month == month))
                .map(|r| (r.id.clone(), r.building_id.clone())),
            None => ds.inspections.iter()
                .find(|r| r.building == building && r.month == month)
                .map(|r| (r.id.clone(), r.building_id.clone())),
        };
        if active_bid.is_none() && existing.is_none() {
            return err(format!("楼栋「{building}」不在当前项目名册中，请先在「基础信息管理」添加该楼栋"));
        }
        if active_bid.is_none() {
            // 孤儿楼栋仅允许在已有记录上修改；若前端误传 create_only=true 也按更新既有历史处理，不新建。
        }
        // create_only=true 表示"新建"：已有记录时跳过，避免静默覆盖（旧版语义）。
        let create_only = req.body.get("create_only").and_then(|v| v.as_bool()).unwrap_or(false) && active_bid.is_some();
        if create_only && existing.is_some() {
            // B05：未实际写入绝不能返回裸 ok() 让前端清草稿假成功；返回明确错误保留用户编辑器与草稿。
            return err("该楼栋本月已有实测记录，已保留现有记录未覆盖；请刷新后在现有记录上修改");
        }

        // 新建记录不再先插空壳再二次保存，改为下面一次性原子事务提交（失败整笔回滚不留空巡检记录）。
        let is_new_record = existing.is_none();
        let inspection_id = match existing {
            Some((id, _)) => id,
            None => itm_store::new_entity_id(),
        };

        // 消失的旧异常写删除墓碑：否则编辑时移除的异常仍在台账里残留。
        // 注意：基线项改描述时 id 未变，必须走 overlay 更新文本，不能再写删除墓碑
        // （否则 overlay 先删基线、又屏蔽同 id 的新增行，编辑后这条异常会凭空消失）。
        let old_findings: Vec<(String, String, bool, String)> = ds.inspections.iter()
            .find(|r| r.id == inspection_id)
            .map(|r| r.systems.iter().flat_map(|s| s.findings.iter()
                .map(|f| (f.id.clone(), f.desc.clone(), f.base, s.name.clone()))).collect())
            .unwrap_or_default();
        // BUG-006 根治（一对一消耗式匹配）：
        // 1) 先按前端传来的非空旧 id 精确匹配保留（基线项标 overlay=true 只改文本不删基线）；
        // 2) 未匹配上的项（新行或前端未传 id）在剩余未占用的旧异常里按「同描述」一对一复用旧 id，避免刷新后台账翻倍或断销号关联；
        // 3) 所有未被保留/复用的旧异常 id 一律写删除墓碑——两条同描述删掉其中一条时，被删那条 id 不在 new_ids 中必然写墓碑，绝不复活。
        let old_index_by_id: std::collections::HashMap<String, usize> = old_findings.iter()
            .enumerate().map(|(i, (id, _, _, _))| (id.clone(), i)).collect();
        let mut used_old = vec![false; old_findings.len()];
        let mut matched_exact = vec![false; findings.len()];
        for (fi, f) in findings.iter_mut().enumerate() {
            if f.id.is_empty() { continue; }
            if let Some(&oi) = old_index_by_id.get(&f.id) {
                if !used_old[oi] {
                    used_old[oi] = true;
                    matched_exact[fi] = true;
                    f.overlay = old_findings[oi].2;
                }
            }
        }
        for (fi, f) in findings.iter_mut().enumerate() {
            if matched_exact[fi] { continue; }
            let found = old_findings.iter().enumerate()
                .find(|(oi, (_, d, _, _))| !used_old[*oi] && d == &f.desc)
                .map(|(oi, _)| oi);
            if let Some(oi) = found {
                used_old[oi] = true;
                f.id = old_findings[oi].0.clone();
                f.overlay = old_findings[oi].2;
            } else {
                if f.id.is_empty() { f.id = itm_store::new_entity_id(); }
                f.overlay = false;
            }
        }
        let new_ids: std::collections::HashSet<String> = findings.iter().map(|f| f.id.clone()).collect();
        for (id, desc, base, sys_name) in old_findings {
            if new_ids.contains(&id) { continue; }
            findings.push(itm_store::FindingSave {
                id, system: sys_name, desc, deleted: true, overlay: base,
            });
        }
        let pid_for_new = ds.project_key.clone();
        let bld_id_for_new = active_bid.clone().unwrap_or_default();
        let result = if let Some(store) = ds.store.as_mut() {
            if is_new_record {
                store.save_new_inspection_atomic(
                    &itm_store::InspectionEntry {
                        id: inspection_id.clone(),
                        project: project.to_string(),
                        building: building.to_string(),
                        month: month.to_string(),
                        date: date.clone(),
                        handling: handling.clone(),
                    },
                    &pid_for_new, &bld_id_for_new, None,
                    &extra_dates.join("、"), Some(&systems_json), &findings,
                )
            } else {
                store.save_inspection_full(
                    &inspection_id, &date, &handling,
                    &extra_dates.join("、"),
                    Some(&systems_json), &findings,
                )
            }
        } else { Err("数据库未打开".into()) };
        drop(ds);
        match result {
            Ok(()) => ok(),
            Err(e) => err(e),
        }
    }

    fn record_delete(&self, req: &Request) -> Value {
        let req_project = req.b("project");
        if !req_project.is_empty() && !self.ensure_project(req_project) {
            return err("项目不存在或已被移除，未删除任何记录");
        }
        let month = req.b("month");
        let building = req.b("building");
        let mut ds = self.ds.lock().unwrap();
        if !project_matches_dataset(&ds, req_project) {
            return err("项目已切换，请重试操作");
        }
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
        if !self.ensure_project(project) { return err("项目不存在，请先在基础信息中添加项目"); }
        if !valid_month(month) { return err("月份格式不正确（应为 YYYY-MM）"); }
        if !default_date.is_empty() && !valid_date(default_date) { return err("检查日期格式不正确（应为 YYYY-MM-DD）"); }
        let records = &req.body["records"];
        let mut ds = self.ds.lock().unwrap();
        if !project_matches_dataset(&ds, project) {
            return err("项目已切换，请重试操作");
        }
        // 整批写入前先检查签名身份保护，避免进入逐户循环后产生无签名落库记录。
        if let Err(e) = ds.ensure_store_writable() { return err(e); }
        let mut saved = 0;
        let mut out = Map::new();
        let handle = self.tasks.begin(&req.b("task"), "保存承租单位检查记录");
        // D00：进入逐户写入前先整批预检名册与日期参数——任一单位不在名册或日期非法立即整批拒绝（0 写入），
        // 绝不出现「前 X 家已落库、遇到后一家报错中止」的部分写入。
        if let Some(map) = records.as_object() {
            for (tenant, rec) in map.iter() {
                let tid_ok = ds.tenant_id_by_name(tenant).map(|t| !t.is_empty()).unwrap_or(false);
                if !tid_ok {
                    let msg = format!("承租单位「{tenant}」不在当前项目名册中（或名册标识缺失），整批未保存；请核对名册后重试");
                    handle.fail(msg.clone());
                    return err(msg);
                }
                let d = rec.get("日期").and_then(|v| v.as_str()).unwrap_or("");
                let eff_date = if d.is_empty() { default_date } else { d };
                if !eff_date.is_empty() && !valid_date(eff_date) {
                    let msg = format!("承租单位「{tenant}」的检查日期格式不正确（应为 YYYY-MM-DD），整批未保存");
                    handle.fail(msg.clone());
                    return err(msg);
                }
            }
        }
        if let Some(map) = records.as_object() {
            let total = map.len().max(1);
            for (idx, (tenant, rec)) in map.iter().enumerate() {
                if ds.tenant_id_by_name(tenant).is_none() {
                    let msg = if saved > 0 {
                        format!("前 {saved} 家已保存成功；承租单位「{tenant}」不在名册中，本次中止，请核对后重试剩余单位")
                    } else {
                        format!("承租单位「{tenant}」不在当前项目名册中，请先在「基础信息管理」添加后再录入")
                    };
                    handle.fail(msg.clone());
                    drop(ds);
                    self.reload();
                    return err(msg);
                }
                handle.step(
                    format!("正在保存（{}/{}）：{tenant}", idx + 1, total),
                    Some(((idx + 1) * 95 / total) as u8),
                    Some(format!("✓ {tenant} 已保存")),
                );
                let date = {
                    let d = rec.get("日期").and_then(|v| v.as_str()).unwrap_or("");
                    if d.is_empty() { default_date } else { d }
                };
                if !date.is_empty() && !valid_date(&date) {
                    let msg = if saved > 0 {
                        format!("前 {saved} 家已保存成功；「{tenant}」的检查日期格式不正确（应为 YYYY-MM-DD），本次中止")
                    } else {
                        format!("承租单位「{tenant}」的检查日期格式不正确（应为 YYYY-MM-DD）")
                    };
                    handle.fail(msg.clone());
                    drop(ds);
                    self.reload();
                    return err(msg);
                }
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
                let is_new_visit = existing.is_none();
                let visit_id = existing.unwrap_or_else(itm_store::new_entity_id);
                // 复用旧问题项 ID（按文本匹配），消失的旧项写删除墓碑——
                // 否则每次保存都生成新 ID，问题项与台账来源行逐次翻倍。
                let old_issues: Vec<(String, String, bool)> = ds.visits.iter()
                    .find(|v| v.tenant == *tenant && v.month == month)
                    .map(|v| v.issues.iter().map(|i| (i.id.clone(), i.desc.clone(), i.base)).collect())
                    .unwrap_or_default();
                let mut issues: Vec<itm_store::IssueSave> = Vec::new();
                let mut used_old_issue: std::collections::HashSet<String> = std::collections::HashSet::new();
                for p in &problems {
                    let matched = old_issues.iter()
                        .find(|(id, d, _)| d == p && !used_old_issue.contains(id.as_str()));
                    issues.push(match matched {
                        Some((id, _, base)) => {
                            used_old_issue.insert(id.clone());
                            itm_store::IssueSave {
                                id: id.clone(), desc: p.clone(), deleted: false, overlay: *base,
                            }
                        }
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
                let pid_for_visit = ds.project_key.clone();
                let tid = ds.tenant_id_by_name(tenant).unwrap_or_default();
                if tid.is_empty() {
                    let msg = format!("承租单位「{tenant}」名册标识缺失");
                    handle.fail(msg.clone());
                    drop(ds);
                    self.reload();
                    return err(msg);
                }
                let save_res = if let Some(store) = ds.store.as_mut() {
                    if is_new_visit {
                        store.save_new_tenant_visit_atomic(
                            &itm_store::TenantVisitEntry {
                                id: visit_id.clone(), project: project.to_string(),
                                tenant: tenant.clone(), month: month.to_string(),
                                date: date.to_string(), status: status.clone(),
                                advice: advice.to_string(),
                            },
                            &pid_for_visit, &tid, advice_src, &issues,
                        )
                    } else {
                        store.save_tenant_visit_full(&visit_id, date, &status, advice, advice_src, &issues)
                    }
                } else { Err("数据库未打开".into()) };
                match save_res {
                    Ok(()) => { saved += 1; }
                    Err(e) => {
                        let msg = if saved > 0 {
                            format!("前 {saved} 家已保存成功；保存「{tenant}」走访记录失败：{e}。请核对后重试剩余单位")
                        } else {
                            format!("保存「{tenant}」走访记录失败：{e}")
                        };
                        handle.fail(msg.clone());
                        drop(ds);
                        self.reload();
                        return err(msg);
                    }
                }
                // 新走访尚未进内存投影 ds.visits，但照片可能已先传到按 ID 组织的目录：直接按 ID 目录现读。
                let photos = list_photo_files(&ds.tenant_photo_dir_for(&pid_for_visit, month, &tid));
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
        // 先预检走访存在与是否允许删除，未通过绝不删任何照片（修复先删照片后报错的半破坏 BUG-008）。
        let found = ds.visits.iter().find(|v| v.tenant == tenant && v.month == month)
            .map(|v| (v.id.clone(), v.custom, ds.tenant_photo_dir(v)));
        let Some((id, custom, dir)) = found else {
            return err("未找到该单位本月的走访记录，未执行删除");
        };
        if !custom {
            return err("导入的历史走访记录不能直接删除（已保留该记录与全部照片）；如需更新请用「编辑」");
        }
        // 先删记录落库成功，再清理照片——照片清理失败时文件保留并如实提示，绝不让用户丢现场照片。
        if let Err(e) = ds.delete_tenant_visit(&id) {
            return err(format!("删除走访记录失败，未删除任何照片：{e}"));
        }
        if photos {
            let mut photo_fail = 0usize;
            for f in list_photo_files(&dir) {
                if tombstone_and_delete(&mut ds, &dir, &f).is_err() {
                    photo_fail += 1;
                }
            }
            if photo_fail > 0 {
                return err(format!("走访记录已删除，但有 {photo_fail} 张照片因写入删除标记失败仍保留在文件夹中，请稍后重试清理"));
            }
        }
        ok()
    }

    // ===== 写操作：楼栋 / 照片 =====

    fn building_save(&self, req: &Request) -> Value {
        let name = req.b("name");
        if !valid_entity_name(name) { return err("楼栋名称不合法：不能为空、不能含 .. 或路径分隔符"); }
        let systems: Vec<String> = req.body.get("systems").and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
        match self.ds.lock().unwrap().save_building(name, systems) {
            Ok(()) => ok(),
            Err(e) => err(e),
        }
    }

    fn photo_upload(&self, req: &Request) -> Value {
        // 照片目录按项目/月份/楼栋稳定 ID 定位：允许先传照片、后点保存实测记录，不要求记录预先落库。
        let month = req.b("month");
        let building = req.b("building");
        if !valid_month(month) { return err("月份格式不正确（应为 YYYY-MM）"); }
        let dir_opt = {
            let ds = self.ds.lock().unwrap();
            if !project_matches_dataset(&ds, req.b("project")) {
                return err("项目已切换，请重试操作");
            }
            resolve_fire_photo_dir(&ds, &ds.project_key, month, building)
        };
        let Some(dir) = dir_opt else {
            return err("名册中找不到该楼栋，请先在「基础信息管理」中确认楼栋名单");
        };
        self.run_photo_upload(req, &dir)
    }

    /// 照片上传共用实现：内容去重（同目录已有同内容照片默认跳过）+ 支持剪贴板暂存文件逐张上传。
    /// 返回 { saved, names, photos, duplicates, duplicate_names, failed }。
    fn run_photo_upload(&self, req: &Request, dir: &Path) -> Value {
        let blobs_root = self.data_dir.join("blobs");
        let Ok(blobs) = itm_sync::blob::BlobStore::new(&blobs_root) else {
            return err("照片存储目录初始化失败");
        };
        let mut saved = 0usize;
        let mut names: Vec<String> = Vec::new();
        let mut duplicates = 0usize;
        let mut duplicate_names: Vec<String> = Vec::new();
        let mut failed: Vec<String> = Vec::new();

        let staged_batch = req.b("staged_batch");
        let staged_id = req.b("staged_id");
        if !staged_batch.is_empty() || !staged_id.is_empty() {
            let label = req.b("staged_name");
            let label = if label.is_empty() { "剪贴板照片".to_string() } else { label.to_string() };
            match crate::clipboard::read_staged_photo(&self.data_dir, staged_batch, staged_id) {
                Ok((_staged_name, bytes)) => {
                    let clean_stem = std::path::Path::new(&label)
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "photo".to_string());
                    let candidate_name = format!("{clean_stem}.jpg");
                    let outcome = crate::upload_batch::store_one_standard(&self.ds, &blobs, dir, &candidate_name, &bytes);
                    let ok_keep = matches!(outcome,
                        crate::upload_batch::SingleUploadOutcome::Added { .. } | crate::upload_batch::SingleUploadOutcome::Duplicate { .. });
                    accumulate_single(outcome, &mut saved, &mut names, &mut duplicates, &mut duplicate_names, &mut failed);
                    // 只有 Added/Duplicate 才删暂存文件；Failed 保留暂存唯一副本，避免截图丢失。
                    if ok_keep {
                        crate::clipboard::remove_staged_photo(&self.data_dir, staged_batch, staged_id);
                    }
                }
                Err(e) => {
                    failed.push(format!("{label}：{e}"));
                }
            }
        } else if let Some(arr) = req.body.get("files").and_then(|v| v.as_array()) {
            if arr.len() > MAX_PHOTOS_PER_UPLOAD_REQ {
                return err(format!("单次最多上传 {MAX_PHOTOS_PER_UPLOAD_REQ} 张照片，请分批上传"));
            }
            // 按引用逐张读取 name/data、即解码即处理即释放，不预先把所有 base64 字符串克隆进 pending 向量。
            for f in arr {
                let raw_name = f.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let data = f.get("data").and_then(|v| v.as_str()).unwrap_or("");
                let Some(name) = safe_photo_name(raw_name) else {
                    failed.push(format!("{raw_name}：文件名或格式不支持（仅支持 JPG/PNG/BMP，文件名不含路径符号）"));
                    continue;
                };
                if data.is_empty() {
                    failed.push(format!("{name}：文件内容为空"));
                    continue;
                }
                if data.len() > MAX_PHOTO_B64_STR {
                    failed.push(format!("{name}：照片过大（超过 64 MB 单张上限）"));
                    continue;
                }
                match base64_decode(data) {
                    Ok(b) if !b.is_empty() && b.len() <= crate::upload_batch::MAX_SINGLE_BYTES => {
                        accumulate_single(
                            crate::upload_batch::store_one_standard(&self.ds, &blobs, dir, &name, &b),
                            &mut saved, &mut names, &mut duplicates, &mut duplicate_names, &mut failed,
                        );
                    }
                    Ok(_) => failed.push(format!("{name}：照片过大或内容为空")),
                    Err(_) => failed.push(format!("{name}：文件数据编码损坏")),
                }
            }
        }
        ok_data(json!({
            "saved": saved,
            "names": names,
            "photos": names,
            "duplicates": duplicates,
            "duplicate_names": duplicate_names,
            "failed": failed,
        }))
    }

    fn clipboard_prepare(&self, req: &Request) -> Value {
        let allow_video = req.body.get("allow_video").and_then(|v| v.as_bool()).unwrap_or(false);
        match crate::clipboard::prepare_system_clipboard_with_opts(&self.data_dir, allow_video) {
            Ok(p) => ok_data(serde_json::to_value(p).unwrap_or_else(|_| json!({}))),
            Err(e) => err(e),
        }
    }

    fn photo_delete(&self, req: &Request) -> Value {
        let month = req.b("month");
        let building = req.b("building");
        let raw_fn = req.b("filename");
        let Some(filename) = safe_photo_name(raw_fn) else {
            return err("照片文件名不合法");
        };
        let mut ds = self.ds.lock().unwrap();
        let dir = resolve_fire_photo_dir(&ds, &ds.project_key, month, building);
        match dir {
            Some(dir) => {
                if let Err(e) = verify_photo_expect_hash(&dir, &filename, req.b("expect_hash")) {
                    return err(e);
                }
                if let Err(e) = tombstone_and_delete(&mut ds, &dir, &filename) {
                    return err(e);
                }
                ok()
            }
            None => err("没有找到对应楼栋的照片目录，未删除任何照片"),
        }
    }

    fn conflicts_json(&self) -> Vec<Value> {
        let ds = self.ds.lock().unwrap();
        ds.conflicts.iter().map(|c| {
            json!({
                "entity_id": c.entity_id,
                "entity_key": c.entity_key,
                "kind": c.kind,
                "field": c.field,
                "field_label": conflict_field_label(&c.field),
                "winner_value": c.winner_value,
                "loser_value": c.loser_value,
                "winner_device": c.winner_device,
                "loser_device": c.loser_device,
                "loser_seq": c.loser_seq,
                "loser_ms": c.loser_ms,
            })
        }).collect()
    }

    fn conflict_resolve(&self, req: &Request) -> Value {
        let entity_id = req.b("entity_id");
        let field = req.b("field");
        let loser_device = req.b("loser_device");
        let loser_seq = req.body.get("loser_seq").and_then(|v| v.as_u64()).unwrap_or(0);
        let adopt = req.body.get("adopt").and_then(|v| v.as_bool()).unwrap_or(false);
        if entity_id.is_empty() || field.is_empty() || loser_device.is_empty() {
            return err("冲突定位参数不完整");
        }
        let mut ds = self.ds.lock().unwrap();
        let Some(store) = ds.store.as_mut() else { return err("数据库未打开"); };
        match store.resolve_conflict(entity_id, field, loser_device, loser_seq, adopt) {
            Ok(()) => {
                // 落库后刷新内存 Dataset（含 ds.conflicts），返回后由 dispatch 触发同步推送。
                drop(ds);
                self.reload();
                if let Some(sync) = &self.sync { sync.refresh_conflicts_count(); }
                ok_data(json!({ "resolved": true, "adopt": adopt }))
            }
            Err(e) => err(format!("处理冲突失败：{e}")),
        }
    }

    /// 手动旋转照片：向左（逆时针 90°）或向右（顺时针 90°）。
    /// 像素旋转后打「已处理」标记并覆盖原名；先写旧哈希删除墓碑，确保各端替换同一文件而不另存副本、不被自动扭回。
    fn photo_rotate(&self, req: &Request) -> Value {
        let project = req.b("project");
        if !self.ensure_project(project) { return err("项目不存在"); }
        let month = req.b("month");
        if !valid_month(month) { return err("月份格式不正确（应为 YYYY-MM）"); }
        let Some(filename) = safe_photo_name(req.b("filename")) else { return err("照片文件名不合法"); };
        let direction = req.b("direction");
        if direction != "left" && direction != "right" { return err("旋转方向不正确（应为 left 或 right）"); }
        let tenant = req.b("tenant");

        let mut ds = self.ds.lock().unwrap();
        let dir = if !tenant.is_empty() {
            resolve_tenant_photo_dir(&ds, &ds.project_key, month, tenant)
        } else {
            let building = req.b("building");
            resolve_fire_photo_dir(&ds, &ds.project_key, month, building)
        };
        let Some(dir) = dir else { return err("没有找到对应的照片目录记录"); };

        let blobs_root = self.data_dir.join("blobs");
        let Ok(blobs) = itm_sync::blob::BlobStore::new(&blobs_root) else { return err("照片存储初始化失败"); };
        match rotate_one_photo_file(&mut ds, &blobs, &dir, &filename, direction) {
            Ok(new_hash) => ok_data(json!({ "filename": filename, "hash": new_hash, "direction": direction })),
            Err(e) => err(e),
        }
    }

    fn photo_clear(&self, req: &Request) -> Value {
        let month = req.b("month");
        let building = req.b("building");
        let mut ds = self.ds.lock().unwrap();
        let dir = resolve_fire_photo_dir(&ds, &ds.project_key, month, building);
        let mut deleted = 0;
        let mut failed: Vec<String> = Vec::new();
        if let Some(dir) = dir {
            let files: Vec<String> = list_photo_files(&dir);
            let total = files.len().max(1);
            let handle = self.tasks.begin(&req.b("task"), &format!("清空「{building}」{month} 的照片"));
            let mut processed = 0usize;
            for (i, f) in files.iter().enumerate() {
                if handle.is_cancelled() {
                    break;
                }
                handle.step(
                    format!("正在删除照片（{}/{}）：{f}", i + 1, total),
                    Some(((i + 1) * 100 / total) as u8),
                    None,
                );
                match tombstone_and_delete(&mut ds, &dir, f) {
                    Ok(()) => { deleted += 1; }
                    Err(e) => failed.push(format!("{f}：{e}")),
                }
                processed += 1;
            }
            if handle.is_cancelled() {
                let remaining = files.len().saturating_sub(processed);
                let out = json!({ "deleted": deleted, "failed": failed, "remaining": remaining, "cancelled": true });
                handle.fail_with_result("已停止", out.clone());
                drop(ds);
                return ok_data(out);
            } else if failed.is_empty() {
                handle.succeed(Some(json!({ "deleted": deleted })), format!("✓ 已删除 {deleted} 张照片"));
            } else {
                handle.succeed(
                    Some(json!({ "deleted": deleted, "failed": failed })),
                    format!("✓ 已删除 {deleted} 张，{} 张因写入失败已保留", failed.len()),
                );
            }
        }
        ok_data(json!({ "deleted": deleted, "failed": failed, "cancelled": false }))
    }

    // ===== 每日消防巡检（按天照片汇总 + 本页直传去重）=====

    fn daily_photos(&self, req: &Request) -> Value {
        let project = req.q("project");
        if project.is_empty() { return err("请先选择项目"); }
        if !self.ensure_project(project) { return err("项目不存在"); }
        let date = req.q("date");
        if !valid_date(date) { return err("日期格式不正确（应为 YYYY-MM-DD）"); }
        let source = req.q("source");
        if !matches!(source, "" | "all" | "local" | "fire" | "tenant") {
            return err("照片来源筛选不正确");
        }
        let month = req.q("month");
        let month = if valid_month(month) { month.to_string() } else { date[..7].to_string() };

        let ds = self.ds.lock().unwrap();
        if ds.project_key.is_empty() { return err("请先选择项目"); }
        let Ok(blobs) = itm_sync::blob::BlobStore::new(&self.data_dir.join("blobs")) else {
            return err("照片存储初始化失败");
        };
        // 可选「关联选择器」模式：传入 link_kind(fire/tenant) + link_month + building/tenant 时，
        // 直接按「目标目录里实际已有的内容哈希集合」计算 linked——即使用户刚关联完照片还没点保存记录，
        // linked 也立即为真，绝不会漏判或重复关联（不依赖 collect_day_origins 只收已落库记录的口径）。
        let link_kind = req.q("link_kind");
        let link_month = req.q("link_month");
        let link_month: &str = if valid_month(link_month) { link_month } else { month.as_str() };
        let target_dir_opt = match link_kind {
            "fire" => resolve_fire_photo_dir(&ds, &ds.project_key, link_month, req.q("building")),
            "tenant" => resolve_tenant_photo_dir(&ds, &ds.project_key, link_month, req.q("tenant")),
            _ => None,
        };

        let mut cache = self.daily_hash_cache.lock().unwrap();
        let target_info: Option<(String, std::collections::HashSet<String>)> = target_dir_opt.and_then(|d| {
            let rel_dir = d.strip_prefix(&ds.photos_root).ok().map(|p| p.to_string_lossy().replace('\\', "/"))?;
            let origin = crate::daily::PhotoOrigin {
                kind: "fire",
                target: String::new(),
                dir: d,
                dir_month: link_month.to_string(),
                owner_dir: String::new(),
            };
            let set = crate::daily::origin_files_unsorted(&origin, &blobs, &mut cache)
                .into_iter().map(|(_, h)| h).collect();
            Some((rel_dir, set))
        });

        let bundle = crate::daily::build_day_bundle(&ds, date, &blobs, &mut cache);
        let mut items: Vec<Value> = Vec::new();
        for it in &bundle.items {
            if !crate::daily::DayBundle::matches_kind(it, source) {
                continue;
            }
            let Some((first_origin, first_name)) = it.occurrences.first() else { continue };
            let first_rel = format!("{}/{}", first_origin.rel_dir(&ds.photos_root), first_name);
            let linked = target_info.as_ref().map(|(_, set)| set.contains(&it.hash)).unwrap_or(false);
            let sources: Vec<Value> = it.occurrences.iter().map(|(origin, name)| {
                let orel = origin.rel_dir(&ds.photos_root);
                let rel = format!("{orel}/{name}");
                json!({
                    "kind": origin.kind,
                    "label": origin.source_label(),
                    "target": origin.target,
                    "name": name,
                    "rel": rel,
                })
            }).collect();
            items.push(json!({
                "hash": it.hash,
                "name": first_name,
                "rel": first_rel,
                "sources": sources,
                "linked": linked,
            }));
        }
        let counts = json!({
            "all": bundle.count_kind("all"),
            "local": bundle.count_kind("local"),
            "fire": bundle.count_kind("fire"),
            "tenant": bundle.count_kind("tenant"),
        });

        // 当日手工隐患 + 本月每日手工隐患计数：在 ds.ledger 上做一次 O(N) 遍历同时得到，
        // 不再让前端为了「本日几条隐患」拉取并过滤整个 6.8MB 的全量台账。
        let mut manual_month_counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        let mut day_hazards: Vec<Value> = Vec::new();
        let mut month_manual_total = 0usize;
        let mut open_manual_total = 0usize;
        for r in &ds.ledger {
            if r.source_kind != itm_view::LedgerSource::Manual { continue; }
            if r.close_date.is_empty() { open_manual_total += 1; }
            if r.found_date.starts_with(&month) {
                *manual_month_counts.entry(r.found_date.as_str()).or_insert(0) += 1;
                month_manual_total += 1;
            }
            if r.found_date == date {
                day_hazards.push(ledger_row_json(r));
            }
        }
        let day_hazard_count = day_hazards.len();
        let day_open_count = day_hazards.iter().filter(|h| h.get("销号日期").and_then(|v| v.as_str()).unwrap_or("").is_empty()).count();

        // 本月日期速览按 (项目, 月份, 数据版本, 照片变更代数, 同步版本) 做精确缓存：
        // 同一月份内切换日期时直接复用速览数组（0 重扫目录），只重算当天照片明细。
        let rev = itm_view::rev();
        let pk = ds.project_key.clone();
        let pe = self.photo_epoch.load(Ordering::SeqCst);
        let sv = self.current_sync_version();
        let days: Vec<Value> = {
            let cached = self.daily_days_cache.lock().ok().and_then(|g| {
                g.as_ref().and_then(|(cpk, cm, crev, cpe, csv, d)| {
                    if cpk == &pk && cm == &month && *crev == rev && *cpe == pe && *csv == sv {
                        Some(d.clone())
                    } else { None }
                })
            });
            match cached {
                Some(d) => d,
                None => {
                    // 速览日期集合 = 本月有照片的日期 ∪ 本月有手工隐患的日期（只录了隐患没照片的日子也要能点进去！）
                    let mut by_date: std::collections::BTreeMap<String, (usize, usize)> =
                        std::collections::BTreeMap::new();
                    for (d, count, local) in crate::daily::month_day_summaries(&ds, &month, &blobs, &mut cache) {
                        by_date.insert(d, (count, local));
                    }
                    for (fd, _) in &manual_month_counts {
                        by_date.entry(fd.to_string()).or_insert((0, 0));
                    }
                    let local_d1 = crate::daily::daily_photo_dir(&ds, &format!("{month}-01"));
                    if let Some(parent) = local_d1.parent().map(|p| p.to_path_buf()) {
                        if let Ok(rd) = std::fs::read_dir(&parent) {
                            for e in rd.flatten() {
                                if !e.file_type().map(|t| t.is_dir()).unwrap_or(false) { continue; }
                                let name = e.file_name().to_string_lossy().to_string();
                                if let Some(d) = name.strip_prefix("daily-") {
                                    if d.starts_with(month.as_str()) && valid_date(d) {
                                        if let Ok(vrd) = std::fs::read_dir(e.path()) {
                                            let has_vid = vrd.flatten().any(|fe| itm_sync::photosync::is_video_filename(&fe.file_name().to_string_lossy()));
                                            if has_vid { by_date.entry(d.to_string()).or_insert((0, 0)); }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    let mut computed: Vec<Value> = by_date.into_iter().map(|(d, (count, local))| {
                        let hc = manual_month_counts.get(d.as_str()).copied().unwrap_or(0);
                        json!({ "date": d, "count": count, "local": local, "hazards": hc })
                    }).collect();
                    computed.sort_by(|a, b| {
                        b["date"].as_str().unwrap_or("").cmp(a["date"].as_str().unwrap_or(""))
                    });
                    if let Ok(mut g) = self.daily_days_cache.lock() {
                        *g = Some((pk, month.clone(), rev, pe, sv, computed.clone()));
                    }
                    computed
                }
            }
        };
        let videos_json: Vec<Value> = {
            let local_dir = crate::daily::daily_photo_dir(&ds, date);
            let owner = crate::daily::daily_owner_name(date);
            let proj_seg = ds.photo_project_dir_name(&ds.project_key, &ds.project_key);
            let mut vfiles: Vec<String> = std::fs::read_dir(&local_dir).map(|rd| {
                rd.flatten()
                    .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .filter(|n| itm_sync::photosync::is_video_filename(n))
                    .collect()
            }).unwrap_or_default();
            vfiles.sort_by(|a, b| itm_view::sort::natural_cmp(a, b));
            let pidx = crate::photo_store::PhotoIndex::load(&local_dir);
            vfiles.into_iter().map(|name| {
                let fp = local_dir.join(&name);
                let hash = pidx.files.get(&name).cloned().filter(|h| !h.is_empty())
                    .or_else(|| cache.file_hash(&blobs, &fp)).unwrap_or_default();
                let size = std::fs::metadata(&fp).map(|m| m.len()).unwrap_or(0);
                let rel = format!("{proj_seg}/{}/{owner}/{name}", &date[..7]);
                json!({
                    "kind": "video", "hash": hash, "name": name, "size": size, "rel": rel,
                })
            }).collect()
        };
        let video_count = videos_json.len();
        let meta = self.ledger_meta_json_locked(&ds);
        ok_data(json!({
            "date": date,
            "month": month,
            "items": items,
            "videos": videos_json,
            "videoCount": video_count,
            "counts": counts,
            "localFiles": bundle.local_file_count,
            "targetRel": target_info.map(|(r, _)| r).unwrap_or_default(),
            "days": days,
            "hazards": day_hazards,
            "hazardCounts": {
                "day": day_hazard_count,
                "dayOpen": day_open_count,
                "month": month_manual_total,
                "openManual": open_manual_total
            },
            "元数据": meta
        }))
    }

    // ===== 每日巡检本页视频（严格只限本页 daily-YYYY-MM-DD 目录） =====

    fn daily_video_begin(&self, req: &Request) -> Value {
        // /api/daily/video/begin 在 request_lock 外分发，但内部会调 ensure_project 切换进程级 active_project 与全局 ds，
        // 必须先拿 request_lock（内部只调 ensure_project/ds.lock/create_batch，均不再抢 request_lock，无重入死锁）。
        let _req_guard = self.request_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.restoring.load(Ordering::SeqCst) {
            return err("正在恢复备份，请稍后再试");
        }
        let project = req.b("project");
        if project.is_empty() || !self.ensure_project(project) { return err("项目不存在"); }
        let date = req.b("date");
        if !valid_date(date) { return err("日期格式不正确（应为 YYYY-MM-DD）"); }
        let target = {
            let ds = self.ds.lock().unwrap_or_else(|e| e.into_inner());
            if ds.project_key.is_empty() { return err("请先选择项目"); }
            crate::daily::daily_photo_dir(&ds, date)
        };
        let files_val = req.body.get("files").cloned().unwrap_or(Value::Null);
        match crate::video_upload::create_batch(&self.data_dir, &target, project, date, &files_val) {
            Ok(v) => ok_data(v),
            Err(e) => err(e),
        }
    }

    fn daily_video_chunk(&self, req: &Request) -> Value {
        if self.restoring.load(Ordering::SeqCst) {
            return err("正在恢复备份，请稍后再试");
        }
        let batch_id = req.query.get("batch").map(String::as_str).unwrap_or_else(|| req.b("batch_id"));
        let seq = req.query.get("seq").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        let offset = req.query.get("offset").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        if req.raw_body.is_empty() { return err("视频分片数据为空"); }
        if req.raw_body.len() > crate::video_upload::MAX_SINGLE_CHUNK_BYTES {
            return err(format!("上传内容过大（超过上限 {} MB）", crate::video_upload::MAX_SINGLE_CHUNK_BYTES / 1024 / 1024));
        }
        match crate::video_upload::append_chunk(&self.data_dir, &self.tasks, batch_id, seq, offset, &req.raw_body) {
            Ok(received) => ok_data(json!({ "received": received })),
            Err(e) => err(e),
        }
    }

    fn daily_video_status(&self, req: &Request) -> Value {
        let batch_id = req.b("batch_id");
        match crate::video_upload::batch_status(&self.data_dir, batch_id) {
            Ok(v) => ok_data(v),
            Err(e) => err(e),
        }
    }

    fn daily_video_start(&self, req: &Request) -> Value {
        if self.restoring.load(Ordering::SeqCst) {
            return err("正在恢复备份，请稍后再试");
        }
        if self.shutting_down.load(Ordering::SeqCst) {
            return err("程序正在收尾退出，请稍后再试");
        }
        let batch_id = req.b("batch_id");
        let allow_partial = req.body.get("allow_partial").and_then(|v| v.as_bool()).unwrap_or(false);
        match crate::video_upload::start_batch_task(
            self.data_dir.clone(), self.ds.clone(), self.photo_epoch.clone(),
            self.sync.clone(), &self.tasks, batch_id, allow_partial, "pending", req.b("task"),
        ) {
            Ok(v) => ok_data(v),
            Err(e) => err(e),
        }
    }

    /// 定位并校验某个本页视频文件的严格路径（防路径穿越、绝不触碰实测/承租目录）。
    fn resolve_daily_video_file(&self, project: &str, date: &str, filename: &str) -> Result<PathBuf, String> {
        if project.is_empty() || !self.ensure_project(project) {
            return Err("项目不存在".into());
        }
        if !valid_date(date) {
            return Err("日期格式不正确".into());
        }
        let Some(name) = crate::video_upload::safe_video_name(filename) else {
            return Err("视频文件名不合法（仅支持 MP4/MOV）".into());
        };
        let (dir, full) = {
            let ds = self.ds.lock().unwrap_or_else(|e| e.into_inner());
            let dir = crate::daily::daily_photo_dir(&ds, date);
            let full = dir.join(&name);
            (dir, full)
        };
        if !full.is_file() {
            return Err("未找到该视频文件，可能已被删除".into());
        }
        let canon_dir = std::fs::canonicalize(&dir).map_err(|e| format!("定位目录失败：{e}"))?;
        let canon_file = std::fs::canonicalize(&full).map_err(|e| format!("定位文件失败：{e}"))?;
        if !canon_file.starts_with(&canon_dir) {
            return Err("视频路径越界，已拒绝操作".into());
        }
        Ok(full)
    }

    /// 删除本页某个视频：先写删除墓碑落库，再删本地文件与索引；文件删除失败则立即撤销墓碑（不整读大视频进内存）。
    fn daily_video_delete(&self, req: &Request) -> Value {
        let project = req.b("project");
        let date = req.b("date");
        let filename = req.b("filename");
        let full = match self.resolve_daily_video_file(project, date, filename) {
            Ok(f) => f,
            Err(e) => return err(e),
        };
        let expect_hash = req.b("expect_hash").trim().to_ascii_lowercase();
        if !expect_hash.is_empty() {
            let actual = itm_sync::photosync::sha256_file(&full).map(|b| itm_sync::blob::hex(&b)).unwrap_or_default();
            if actual != expect_hash {
                return err("视频内容已变化，已取消本次删除（防止误删新替换的文件）");
            }
        }
        let (dir, name) = match (full.parent(), full.file_name()) {
            (Some(p), Some(n)) => (p.to_path_buf(), n.to_string_lossy().to_string()),
            _ => return err("路径解析失败"),
        };
        let hash = {
            let idx_h = crate::photo_store::hashes_in(&dir).get(&name).cloned();
            match idx_h {
                Some(h) if !h.is_empty() => Some(h),
                _ => itm_sync::photosync::sha256_file(&full).ok().map(|b| itm_sync::blob::hex(&b)),
            }
        };
        let rel = {
            let ds = self.ds.lock().unwrap_or_else(|e| e.into_inner());
            dir.strip_prefix(&ds.photos_root).unwrap_or(&dir).join(&name).to_string_lossy().replace('\\', "/")
        };
        if let Some(h) = &hash {
            if let Err(e) = {
                let mut ds = self.ds.lock().unwrap_or_else(|e| e.into_inner());
                ds.record_photo_tombstone_at(&rel, h)
            } {
                return err(format!("写入视频删除标记失败（未删除任何文件）：{e}"));
            }
            if let Err(e) = crate::photo_store::delete_photo(&dir, &name) {
                let mut ds = self.ds.lock().unwrap_or_else(|e| e.into_inner());
                let _ = ds.revive_photo_if_tombstoned_at(&rel, h);
                return err(format!("视频文件删除失败（已恢复原标记）：{e}"));
            }
        } else if let Err(e) = crate::photo_store::delete_photo(&dir, &name) {
            return err(e);
        }
        if let Some(s) = &self.sync {
            s.notify_local_change();
        }
        ok_data(json!({ "deleted": 1, "filename": name }))
    }

    fn daily_video_open_system(&self, req: &Request) -> Value {
        let full = match self.resolve_daily_video_file(req.b("project"), req.b("date"), req.b("filename")) {
            Ok(f) => f,
            Err(e) => return err(e),
        };
        match open_file_default(&full) {
            Ok(()) => ok_data(json!({ "opened": true })),
            Err(e) => err(e),
        }
    }

    /// 往指定日期的本页直传目录上传照片：跨「当天全部来源目录（本页+当天实测+当天月检）」按内容哈希去重。
    /// 兼容系统剪贴板暂存项（staged_batch/staged_id）与 base64 files，与现有上传接口返回结构一致。
    fn daily_photo_upload(&self, req: &Request) -> Value {
        let project = req.b("project");
        if project.is_empty() || !self.ensure_project(project) { return err("项目不存在"); }
        let date = req.b("date");
        if !valid_date(date) { return err("日期格式不正确（应为 YYYY-MM-DD）"); }
        let dir = {
            let ds = self.ds.lock().unwrap();
            if ds.project_key.is_empty() { return err("请先选择项目"); }
            if !project_matches_dataset(&ds, project) { return err("项目已切换，请重试操作"); }
            crate::daily::daily_photo_dir(&ds, date)
        };
        let Ok(blobs) = itm_sync::blob::BlobStore::new(&self.data_dir.join("blobs")) else {
            return err("照片存储初始化失败");
        };

        let mut saved = 0usize;
        let mut names: Vec<String> = Vec::new();
        let mut saved_items: Vec<Value> = Vec::new();
        let mut duplicates = 0usize;
        let mut duplicate_names: Vec<String> = Vec::new();
        let mut failed: Vec<String> = Vec::new();

        let staged_batch = req.b("staged_batch");
        let staged_id = req.b("staged_id");
        if !staged_batch.is_empty() || !staged_id.is_empty() {
            let label = req.b("staged_name");
            let label = if label.is_empty() { "剪贴板照片".to_string() } else { label.to_string() };
            match crate::clipboard::read_staged_photo(&self.data_dir, staged_batch, staged_id) {
                Ok((_staged_name, bytes)) => {
                    let stem = Path::new(&label)
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "photo".to_string());
                    let candidate_name = format!("{stem}.jpg");
                    let outcome = crate::upload_batch::store_one_daily(&self.ds, &self.daily_hash_cache, &blobs, &dir, date, &candidate_name, &bytes);
                    let ok_keep = matches!(outcome,
                        crate::upload_batch::SingleUploadOutcome::Added { .. } | crate::upload_batch::SingleUploadOutcome::Duplicate { .. });
                    match outcome {
                        crate::upload_batch::SingleUploadOutcome::Added { actual_name, hash } => {
                            saved += 1;
                            saved_items.push(json!({ "name": actual_name, "hash": hash }));
                            names.push(actual_name);
                        }
                        crate::upload_batch::SingleUploadOutcome::Duplicate { label: dup } => {
                            duplicates += 1;
                            duplicate_names.push(dup);
                        }
                        crate::upload_batch::SingleUploadOutcome::Failed { reason } => failed.push(reason),
                    }
                    // 拿到入库结果后再决定：只有 Added/Duplicate 才删暂存；Failed 保留暂存文件。
                    if ok_keep {
                        crate::clipboard::remove_staged_photo(&self.data_dir, staged_batch, staged_id);
                    }
                }
                Err(e) => failed.push(format!("{label}：{e}")),
            }
        } else if let Some(arr) = req.body.get("files").and_then(|v| v.as_array()) {
            if arr.len() > MAX_PHOTOS_PER_UPLOAD_REQ {
                return err(format!("单次最多上传 {MAX_PHOTOS_PER_UPLOAD_REQ} 张照片，请分批上传"));
            }
            for f in arr {
                let raw_name = f.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let data = f.get("data").and_then(|v| v.as_str()).unwrap_or("");
                let Some(name) = safe_photo_name(raw_name) else {
                    failed.push(format!("{raw_name}：文件名或格式不支持（仅支持 JPG/PNG/BMP，文件名不含路径符号）"));
                    continue;
                };
                if data.is_empty() {
                    failed.push(format!("{name}：文件内容为空"));
                    continue;
                }
                if data.len() > MAX_PHOTO_B64_STR {
                    failed.push(format!("{name}：照片过大（超过 64 MB 单张上限）"));
                    continue;
                }
                match base64_decode(data) {
                    Ok(b) if !b.is_empty() && b.len() <= crate::upload_batch::MAX_SINGLE_BYTES => {
                        match crate::upload_batch::store_one_daily(&self.ds, &self.daily_hash_cache, &blobs, &dir, date, &name, &b) {
                            crate::upload_batch::SingleUploadOutcome::Added { actual_name, hash } => {
                                saved += 1;
                                saved_items.push(json!({ "name": actual_name, "hash": hash }));
                                names.push(actual_name);
                            }
                            crate::upload_batch::SingleUploadOutcome::Duplicate { label } => {
                                duplicates += 1;
                                duplicate_names.push(label);
                            }
                            crate::upload_batch::SingleUploadOutcome::Failed { reason } => {
                                failed.push(reason);
                            }
                        }
                    }
                    Ok(_) => failed.push(format!("{name}：照片过大或内容为空")),
                    Err(_) => failed.push(format!("{name}：文件数据编码损坏")),
                }
            }
        }

        ok_data(json!({
            "saved": saved,
            "names": names,
            "photos": names,
            "saved_items": saved_items,
            "duplicates": duplicates,
            "duplicate_names": duplicate_names,
            "failed": failed,
        }))
    }

    /// 检查某内容哈希是否关联了当天的实测记录或承租月检（出现在任一非本页来源目录中）。
    fn daily_hash_has_external_source(&self, date: &str, hash: &str) -> bool {
        let Ok(blobs) = itm_sync::blob::BlobStore::new(&self.data_dir.join("blobs")) else {
            return false;
        };
        let ds = self.ds.lock().unwrap();
        let mut cache = self.daily_hash_cache.lock().unwrap();
        for origin in crate::daily::collect_day_origins(&ds, date) {
            if origin.kind == "local" { continue; }
            if crate::daily::list_origin_files(&origin, &blobs, &mut cache).iter().any(|(_, h)| h == hash) {
                return true;
            }
        }
        false
    }

    /// 收集指定内容哈希在「本页直传目录（daily-YYYY-MM-DD）」内的物理文件位置（绝不包含实测/月检目录）。
    fn daily_local_locations_for_hash(&self, date: &str, hash: &str) -> Vec<(PathBuf, String)> {
        let Ok(blobs) = itm_sync::blob::BlobStore::new(&self.data_dir.join("blobs")) else {
            return Vec::new();
        };
        let ds = self.ds.lock().unwrap();
        let mut cache = self.daily_hash_cache.lock().unwrap();
        let mut out: Vec<(PathBuf, String)> = Vec::new();
        for origin in crate::daily::collect_day_origins(&ds, date).into_iter().filter(|o| o.kind == "local") {
            for (name, h) in crate::daily::list_origin_files(&origin, &blobs, &mut cache) {
                if h == hash {
                    out.push((origin.dir.clone(), name));
                }
            }
        }
        out
    }

    /// 删除每日巡检中的一张照片（严格边界）：
    /// - 按 filename 删除（如「撤销刚上传」）：只删本页直传目录中该文件；
    /// - 按 hash 删除：只允许「未关联实测/月检、仅属于本页」的照片，只删本页目录对应文件；
    ///   一旦该 hash 关联了实测或月检，直接拒绝并提示去来源页面操作（前端也不展示删除按钮）。
    fn daily_photo_delete(&self, req: &Request) -> Value {
        let project = req.b("project");
        if project.is_empty() || !self.ensure_project(project) { return err("项目不存在"); }
        let date = req.b("date");
        if !valid_date(date) { return err("日期格式不正确（应为 YYYY-MM-DD）"); }
        let filename_param = req.b("filename");
        let targets: Vec<(PathBuf, String)> = if !filename_param.is_empty() {
            // 精确撤销/删除本页刚上传的文件名：只动本页直传目录，绝不碰月检/实测源目录。
            let Some(name) = safe_photo_name(filename_param) else {
                return err("照片文件名不合法");
            };
            let dir = {
                let ds = self.ds.lock().unwrap();
                crate::daily::daily_photo_dir(&ds, date)
            };
            if !dir.join(&name).is_file() {
                return err("本页上传目录中未找到该照片文件");
            }
            // 撤销可附 expect_hash 核对文件当前字节内容：若同名文件已被删掉重传了新内容，绝不误删新图。
            let expect_hash = req.b("expect_hash").trim().to_ascii_lowercase();
            if !expect_hash.is_empty() {
                if expect_hash.len() != 64 || !expect_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return err("expect_hash 参数不正确");
                }
                let actual = itm_sync::photosync::sha256_file(&dir.join(&name))
                    .map(|h| itm_sync::blob::hex(&h))
                    .unwrap_or_default();
                if actual != expect_hash {
                    return err("照片内容已变化（可能被重新上传过），为避免误删已取消本次撤销");
                }
            }
            vec![(dir, name)]
        } else {
            let hash = req.b("hash").trim().to_ascii_lowercase();
            if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return err("照片哈希参数不正确");
            }
            if self.daily_hash_has_external_source(date, &hash) {
                return err("这张照片来自实测记录或承租月检（或已与其关联），请到对应来源页面删除；本页未改动任何照片");
            }
            self.daily_local_locations_for_hash(date, &hash)
        };
        if targets.is_empty() {
            return err("未找到该照片，可能已被删除，请刷新后重试");
        }
        let mut deleted = 0usize;
        let mut failed: Vec<String> = Vec::new();
        {
            let mut ds = self.ds.lock().unwrap();
            for (dir, name) in &targets {
                match tombstone_and_delete(&mut ds, dir, name) {
                    Ok(()) => deleted += 1,
                    Err(e) => failed.push(format!("{name}：{e}")),
                }
            }
        }
        {
            let mut cache = self.daily_hash_cache.lock().unwrap();
            for (dir, _) in &targets {
                cache.invalidate_dir(dir);
            }
        }
        if deleted == 0 && !failed.is_empty() {
            // 全部失败时 ok:false 如实报错；同时保留 data.deleted=0 兼容既有调用方/测试读取的字段形状。
            return json!({
                "ok": false,
                "error": format!("照片删除失败，未删除任何照片：{}", failed.join("；")),
                "data": { "deleted": 0, "failed": failed },
            });
        }
        ok_data(json!({ "deleted": deleted, "failed": failed }))
    }

    /// 旋转每日巡检中的一张照片（严格边界）：只允许旋转「未关联实测/月检、仅属于本页」的照片，
    /// 只写回本页直传目录文件；关联了实测/月检的照片一律拒绝，避免改变实测报告/月检报告里的原图方向。
    fn daily_photo_rotate(&self, req: &Request) -> Value {
        let project = req.b("project");
        if project.is_empty() || !self.ensure_project(project) { return err("项目不存在"); }
        let date = req.b("date");
        if !valid_date(date) { return err("日期格式不正确（应为 YYYY-MM-DD）"); }
        let hash = req.b("hash").trim().to_ascii_lowercase();
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return err("照片哈希参数不正确");
        }
        let direction = req.b("direction");
        if direction != "left" && direction != "right" { return err("旋转方向不正确（应为 left 或 right）"); }
        if self.daily_hash_has_external_source(date, &hash) {
            return err("这张照片来自实测记录或承租月检（或已与其关联），请到对应来源页面旋转；本页未改动任何照片");
        }
        let targets = self.daily_local_locations_for_hash(date, &hash);
        if targets.is_empty() {
            return err("未找到该照片，可能已被删除，请刷新后重试");
        }
        let Ok(blobs) = itm_sync::blob::BlobStore::new(&self.data_dir.join("blobs")) else {
            return err("照片存储初始化失败");
        };
        let mut rotated = 0usize;
        let mut failed: Vec<String> = Vec::new();
        {
            let mut ds = self.ds.lock().unwrap();
            for (dir, name) in &targets {
                match rotate_one_photo_file(&mut ds, &blobs, dir, name, direction) {
                    Ok(_) => rotated += 1,
                    Err(e) => failed.push(format!("{name}：{e}")),
                }
            }
        }
        {
            let mut cache = self.daily_hash_cache.lock().unwrap();
            for (dir, _) in &targets {
                cache.invalidate_dir(dir);
            }
        }
        if rotated == 0 && !failed.is_empty() {
            return err(format!("照片旋转失败（原图与同步标记未改动）：{}", failed.join("；")));
        }
        ok_data(json!({ "rotated": rotated, "failed": failed }))
    }

    /// 清空本页直传照片：只清 `daily-YYYY-MM-DD` 目录，绝不触碰实测或月检目录的照片。
    fn daily_photo_clear(&self, req: &Request) -> Value {
        let project = req.b("project");
        if project.is_empty() || !self.ensure_project(project) { return err("项目不存在"); }
        let date = req.b("date");
        if !valid_date(date) { return err("日期格式不正确（应为 YYYY-MM-DD）"); }
        let dir = {
            let ds = self.ds.lock().unwrap();
            crate::daily::daily_photo_dir(&ds, date)
        };
        let mut deleted = 0usize;
        let mut failed: Vec<String> = Vec::new();
        let handle = self.tasks.begin(&req.b("task"), &format!("清空 {date} 本页上传的照片"));
        let files: Vec<String> = list_photo_files(&dir);
        let total = files.len().max(1);
        {
            let mut ds = self.ds.lock().unwrap();
            for (i, f) in files.iter().enumerate() {
                if handle.is_cancelled() {
                    break;
                }
                match tombstone_and_delete(&mut ds, &dir, f) {
                    Ok(()) => deleted += 1,
                    Err(e) => failed.push(format!("{f}：{e}")),
                }
                handle.step(
                    format!("正在清理本页照片（{}/{}）：{f}", i + 1, total),
                    Some(((i + 1) * 90 / total) as u8),
                    Some(format!("已删除 {deleted} 张")),
                );
            }
        }
        {
            let mut cache = self.daily_hash_cache.lock().unwrap();
            cache.invalidate_dir(&dir);
        }
        if handle.is_cancelled() {
            let remaining = files.len().saturating_sub(deleted + failed.len());
            let out = json!({ "deleted": deleted, "failed": failed, "remaining": remaining, "cancelled": true });
            handle.fail_with_result("已停止", out.clone());
            return ok_data(out);
        } else if failed.is_empty() {
            handle.succeed(Some(json!({ "deleted": deleted })), format!("✓ 已删除 {deleted} 张照片"));
        } else {
            handle.succeed(
                Some(json!({ "deleted": deleted, "failed": failed })),
                format!("✓ 已删除 {deleted} 张，{} 张因写入失败已保留", failed.len()),
            );
        }
        ok_data(json!({ "deleted": deleted, "failed": failed }))
    }

    /// 发起「从每日巡检选照片关联到实测/承租」后台任务：参数与目标目录在 request_lock 内固定后立即返回任务号。
    fn daily_link_start(&self, req: &Request) -> Value {
        if self.shutting_down.load(Ordering::SeqCst) {
            return err("程序正在收尾退出，请稍后再试");
        }
        if self.restoring.load(Ordering::SeqCst) {
            return err("正在恢复备份，请稍后再试");
        }
        let project = req.b("project");
        if project.is_empty() || !self.ensure_project(project) {
            return err("项目不存在，请先选择项目");
        }
        match crate::daily_link::start_link_task(
            &self.data_dir, &self.ds, &self.photo_epoch, self.sync.as_ref(), &self.tasks, &req.body,
        ) {
            Ok(v) => ok_data(v),
            Err(e) => err(e),
        }
    }

    fn tenant_photo_upload(&self, req: &Request) -> Value {
        // 照片目录按项目/月份/单位稳定 ID 定位：不要求检查记录预先落库，粘贴/选择照片即可立即上传。
        let month = req.b("month");
        let tenant = req.b("tenant");
        if !valid_month(month) { return err("月份格式不正确（应为 YYYY-MM）"); }
        let dir_opt = {
            let ds = self.ds.lock().unwrap();
            if !project_matches_dataset(&ds, req.b("project")) {
                return err("项目已切换，请重试操作");
            }
            resolve_tenant_photo_dir(&ds, &ds.project_key, month, tenant)
        };
        let Some(dir) = dir_opt else {
            return err("名册中找不到该承租单位，请先在「基础信息管理」中确认承租名单");
        };
        self.run_photo_upload(req, &dir)
    }

    fn tenant_photo_delete(&self, req: &Request) -> Value {
        let month = req.b("month");
        let tenant = req.b("tenant");
        let raw_fn = req.b("filename");
        let Some(filename) = safe_photo_name(raw_fn) else {
            return err("照片文件名不合法");
        };
        let dir = {
            let mut ds = self.ds.lock().unwrap();
            let dir = resolve_tenant_photo_dir(&ds, &ds.project_key, month, tenant);
            match dir {
                Some(d) => {
                    if let Err(e) = verify_photo_expect_hash(&d, &filename, req.b("expect_hash")) {
                        return err(e);
                    }
                    if let Err(e) = tombstone_and_delete(&mut ds, &d, &filename) {
                        return err(e);
                    }
                    d
                }
                None => return err("没有找到对应承租单位的照片目录，未删除任何照片"),
            }
        };
        ok_data(json!(list_photo_files(&dir)))
    }

    // ===== 写操作：台账 =====

    fn ledger_save(&self, req: &Request) -> Value {
        // 手工新增/编辑台账：旧版传整条记录（含 id 则编辑，否则新增）。
        let rec = &req.body["record"];
        let source_key = rec.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let s = |k: &str| rec.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        let mut ds = self.ds.lock().unwrap();
        // 新增分支直接调底层 store，须先与 Dataset 写方法一致执行数据保护检查（编辑分支内部亦已检查，错误一致）。
        if let Err(e) = ds.ensure_store_writable() { return err(e); }
        // 校验（对齐旧版 normalize_entry）：必填、日期格式、销号不早于发现、文本截断。
        let found = s("发现日期").trim().to_string();
        let close = s("销号日期").trim().to_string();
        let building = truncate_text(&s("楼宇名称"), 120).trim().to_string();
        let desc = truncate_text(&s("问题描述"), 1000).trim().to_string();
        let remark = truncate_text(&s("备注"), 1000);
        if source_key.is_empty() {
            if !valid_date(&found) { return err("发现日期格式不正确（应为 YYYY-MM-DD）"); }
            if building.is_empty() { return err("楼宇名称不能为空"); }
            if desc.is_empty() { return err("问题描述不能为空"); }
            if !close.is_empty() && !valid_date(&close) { return err("销号日期格式不正确"); }
            if !close.is_empty() && close < found { return err("销号日期不能早于发现日期"); }
            let month_raw = s("月份");
            let month = if month_raw.is_empty() { found[..7].to_string() } else { month_raw };
            if !valid_month(&month) { return err("月份格式不正确（应为 YYYY-MM）"); }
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
            let repairer = truncate_text(&s("维修人员"), 120);
            let edit = itm_store::LedgerEdit { remark, repairer, close_date: close };
            // 单事务原子写入台账行 + manual:{id} 三字段（修复先写台账后写三字段两步分离导致的丢字段/半提交，BUG-004）。
            let project_id = ds.project_key.clone();
            let result = if let Some(store) = ds.store.as_mut() {
                store.add_manual_ledger_atomic(&entry, &project_id, &edit)
            } else { Err("数据库未打开".into()) };
            match result {
                Ok(()) => match ds.refresh_manual_rows() {
                    Ok(()) => ok_data(json!({ "id": id })),
                    Err(e) => err(e),
                },
                Err(e) => err(e),
            }
        } else {
            // 手工来源行（manual:...）允许更正发现日期、楼宇/单位名称、问题描述；
            // 实测/月检来源行仍只改 remark/repairer/close_date 三个字段（事实内容去来源改）。
            let meta = ds.ledger.iter().find(|r| r.source_key == source_key)
                .map(|r| (r.source_kind == itm_view::LedgerSource::Manual, r.found_date.clone()));
            let Some((is_manual, row_found)) = meta else {
                return err("要编辑的台账行不存在或已删除，请刷新后重试");
            };
            if is_manual {
                if !valid_date(&found) { return err("发现日期格式不正确（应为 YYYY-MM-DD）"); }
                if building.is_empty() { return err("楼宇名称不能为空"); }
                if desc.is_empty() { return err("问题描述不能为空"); }
                if !close.is_empty() && !valid_date(&close) { return err("销号日期格式不正确"); }
                if !close.is_empty() && close < found { return err("销号日期不能早于发现日期"); }
                // 月份始终跟随发现日期所在月，避免修改日期跨月后月份字段残留旧月导致筛选错位。
                let month = found[..7].to_string();
                let edit = itm_store::LedgerEdit {
                    remark,
                    repairer: truncate_text(&s("维修人员"), 120),
                    close_date: close,
                };
                return match ds.update_manual_ledger(source_key, building, month, desc, found, edit) {
                    Ok(()) => ok_data(json!({ "id": source_key })),
                    Err(e) => err(e),
                };
            }
            if !close.is_empty() && !valid_date(&close) { return err("销号日期格式不正确"); }
            if !close.is_empty() && !row_found.is_empty() && close < row_found {
                return err("销号日期不能早于发现日期");
            }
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
        let task_label = format!("删除 {} 条隐患", ids.len());
        let handle = self.tasks.begin(&req.b("task"), &task_label);
        if ids.is_empty() {
            handle.fail("未选择要删除的隐患");
            return err("请先勾选要删除的手工新增隐患");
        }
        let mut ds = self.ds.lock().unwrap();
        // 红线 1/如实反馈：先整批预检。来源行（楼栋实测/承租单位）只读不允许在台账删除；
        // 任何非手工或不存在的 id 一律整批拒绝、一行不删，绝不「删一半却报成功」。
        let manual_keys: std::collections::HashSet<&str> = ds.ledger.iter()
            .filter(|r| r.source_kind == itm_view::LedgerSource::Manual)
            .map(|r| r.source_key.as_str())
            .collect();
        let non_manual = ids.iter().filter(|id| !manual_keys.contains(id.as_str())).count();
        if non_manual > 0 {
            let msg = format!("所选包含 {non_manual} 条非手工来源条目（来自楼栋实测/承租检查的隐患请到对应记录页修改），台账未删除任何条目");
            handle.fail(msg.clone());
            return err(msg);
        }
        // C11：单事务整批提交——全成或全败；失败时 0 行被删，重试时数据仍在，绝不会误报「非手工来源」。
        handle.step(format!("正在整批删除 {} 条隐患", ids.len()), Some(40), None);
        match ds.delete_manual_ledger_batch(&ids) {
            Ok(n) => {
                handle.step("正在刷新台账", Some(95), Some(format!("✓ 已删除 {n} 条")));
                let _ = ds.refresh_manual_rows();
                handle.succeed(Some(json!({ "删除": n })), format!("✓ 已删除 {n} 条隐患"));
                ok_data(json!({ "删除": n }))
            }
            Err(e) => {
                // 事务已回滚未删任何行，对齐一次内存视图确保与磁盘一致（不吞库内真实状态）。
                let _ = ds.refresh_manual_rows();
                let msg = format!("批量删除失败（整批已回滚，未删除任何条目）：{e}");
                handle.fail(msg.clone());
                err(msg)
            }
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
        if ids.is_empty() { return err("请先勾选要销号的隐患"); }
        if !close.is_empty() {
            let id_set: std::collections::HashSet<&str> = ids.iter().map(|s| s.as_str()).collect();
            let early = self.ds.lock().unwrap().ledger.iter()
                .filter(|r| id_set.contains(r.source_key.as_str()) && !r.found_date.is_empty() && close < r.found_date.as_str())
                .count();
            if early > 0 {
                return err(format!("有 {early} 条隐患的发现日期晚于销号日期（{close}），未执行批量销号"));
            }
        }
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

        // 独占恢复守卫 1：置位 restoring + 封锁任务注册表新后台任务登记；Drop 保证任何 return/提前退出都复位标志。
        struct RestoreStateGuard<'a> {
            flag: &'a AtomicBool,
            tasks: &'a crate::tasks::TaskRegistry,
        }
        impl Drop for RestoreStateGuard<'_> {
            fn drop(&mut self) {
                self.tasks.set_background_paused(false);
                self.flag.store(false, Ordering::SeqCst);
            }
        }
        if self.restoring.swap(true, Ordering::SeqCst) {
            return err("正在恢复备份，请稍后再试");
        }
        self.tasks.set_background_paused(true);
        let _restore_guard = RestoreStateGuard { flag: &self.restoring, tasks: &self.tasks };

        // 独占恢复守卫 2：暂停并停掉同步；Drop 恢复同步监听与原暂停状态（与 _restore_guard 配合，先恢复同步再解除业务封锁）。
        struct SyncResumeGuard {
            inner: Option<(std::sync::Arc<crate::sync_service::SyncService>, bool)>,
        }
        impl Drop for SyncResumeGuard {
            fn drop(&mut self) {
                if let Some((s, was_paused)) = self.inner.take() {
                    let enabled = s.config.lock().unwrap_or_else(|e| e.into_inner()).enabled;
                    if enabled { let _ = s.start(); }
                    s.set_paused(was_paused);
                }
            }
        }
        let sync_guard = SyncResumeGuard {
            inner: self.sync().ok().map(|s| {
                let was_paused = s.status_json()["paused"].as_bool().unwrap_or(false);
                s.set_paused(true);
                s.stop();
                (s.clone(), was_paused)
            }),
        };
        if let Some((s, _)) = &sync_guard.inner {
            // 等待进行中的同步会话在取消点退出（最多 5 秒），避免替换库时旧会话还在写文件。
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if !s.status_json()["running"].as_bool().unwrap_or(false) { break; }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }

        // 取消所有可能写照片/读库的后台任务，并有界等待最多 10 秒让后台任务线程全部退出（active_count 归零且无目标类型 Running）。
        // 本函数在 dispatch 的 request_lock 内执行，已持 request_lock 的同步请求不可能并发运行；
        // 锁外后台 worker 均不抢 request_lock（只短暂借 ds 或纯文件流式读写），可安全在 request_lock 内等其停止。
        const DRAIN_KINDS: &[&str] = &["upload", "video_upload", "photo_link", "gc", "export", "backup"];
        for snap in self.tasks.active_snapshots() {
            if DRAIN_KINDS.contains(&snap.kind.as_str()) {
                let _ = self.tasks.cancel(&snap.id);
            }
        }
        let drain_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let still_running_kind = self.tasks.active_snapshots().iter()
                .any(|t| t.state == crate::tasks::TaskState::Running && DRAIN_KINDS.contains(&t.kind.as_str()));
            if self.tasks.active_count() == 0 && !still_running_kind {
                break;
            }
            if std::time::Instant::now() >= drain_deadline {
                // 超时仍有未停任务：绝不置 ds.store=None、绝不搬移目录；RAII 自动恢复同步并清 restoring 标志。
                return err("仍有后台任务未停止，为防数据丢失已取消本次备份恢复（未改动数据库与照片目录），请稍后重试");
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }

        // 1. 写临时 zip（待后台任务停稳后再写，超时路径不留临时文件）
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let tmp_dir = self.data_dir.join("tmp");
        let _ = std::fs::create_dir_all(&tmp_dir);
        let tmp = tmp_dir.join(format!("restore_upload_{}_{}.zip", std::process::id(), stamp));
        if let Err(e) = std::fs::write(&tmp, &req.raw_body) {
            return err(format!("写入上传临时文件失败：{e}"));
        }

        // 2. 关闭本机 Store 连接（Windows 文件锁会导致 copy/替换失败），再留底。
        {
            let mut ds = self.ds.lock().unwrap();
            ds.store = None; // drop Store → 释放 itm.db 句柄
        }
        let root = self.data_dir.parent().unwrap_or(&self.data_dir);
        let backup_dir = root.join("backups").join("data_before_last_restore");
        let _ = std::fs::remove_dir_all(&backup_dir);
        // 只留底数据库一致性快照三件套与 import 基线小文件；绝不复制 data/webview 活跃锁文件与超大 blobs，
        // 正式替换与失败回滚由底层 restore_backup_zip_inner 的同盘原子回滚机制保证（BUG-002）。
        if let Err(e) = backup_db_and_import(&self.data_dir, &backup_dir) {
            let _ = std::fs::remove_file(&tmp);
            self.reload();
            return err(crate::export::humanize_os_error(&format!("留底旧数据失败：{e}")));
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
                handle.succeed(
                    Some(json!(r"数据已恢复，旧数据保留在 backups\data_before_last_restore")),
                    "✓ 数据已恢复",
                );
                ok_data(json!(r"数据已恢复，旧数据保留在 backups\data_before_last_restore"))
            }
            Err(e) => {
                // 恢复失败时任务必须落在失败态并说明原因，不能静默消失；错误文案去掉 os error 代码。
                let friendly = crate::export::humanize_os_error(&e);
                self.reload();
                handle.fail(friendly.clone());
                err(friendly)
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
        if let Some(parent) = target.parent() { let _ = std::fs::create_dir_all(parent); }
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
            Ok(_files_packed) => {
                let real_size = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
                record_download(&self.data_dir, &name, &target, real_size);
                handle.succeed(
                    Some(json!({"filename": name, "path": target.to_string_lossy(), "size": real_size})),
                    format!("✓ 备份已保存：{name}"),
                );
                ok_data(json!({"filename": name, "path": target.to_string_lossy(), "size": real_size}))
            },
            Err(e) => {
                let _ = std::fs::remove_file(&snapshot);
                let friendly = crate::export::humanize_os_error(&e);
                handle.fail(friendly.clone());
                err(friendly)
            }
        }
    }

    fn trash_list(&self) -> Value {
        let ds = self.ds.lock().unwrap();
        let purged = read_purged_projects(&self.data_dir);
        let photos_root = self.data_dir.join("photos");
        let items: Vec<Value> = ds.deleted_projects.iter()
            .filter(|(key, _)| !purged.contains(key))
            .map(|(key, name)| {
                let (files, bytes) = count_photo_files_and_bytes(&photos_root.join(key));
                json!({"entry": key, "name": name, "deleted_at": Value::Null, "files": files, "bytes": bytes})
            }).collect();
        ok_data(json!(items))
    }

    fn trash_restore(&self, req: &Request) -> Value {
        let entry = req.b("entry");
        // 已永久删除的项目写了 purge 标记、照片目录也已物理删除，不能再「恢复」成空壳。
        if read_purged_projects(&self.data_dir).iter().any(|p| p == entry) {
            return err("该项目已永久删除，无法恢复");
        }
        if entry.is_empty()
            || entry == "."
            || entry == ".."
            || entry.contains(['/', '\\', ':', '\0'])
            || entry.chars().any(|c| c.is_control())
        {
            return err("项目标识非法");
        }
        let mut ds = self.ds.lock().unwrap();
        // 恢复项目走底层 set_project_deleted 写 Op，须先检查签名身份保护，防止无 op_log 的假恢复。
        if let Err(e) = ds.ensure_store_writable() { return err(e); }
        if !ds.deleted_projects.iter().any(|(k, _)| k == entry) {
            return err("该项目不在回收站中，未执行任何恢复写入");
        }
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
        // BUG-001 安全硬校验：只能对「当前确实在回收站（已软删）」的项目永久删除，
        // 防止对正常在用项目调用 purge 物理删光照片并写入永久删除黑名单。
        {
            let ds = self.ds.lock().unwrap();
            let in_trash = ds.deleted_projects.iter().any(|(k, _)| k == entry);
            if !in_trash {
                return err("该项目不在回收站中（当前仍是正常使用状态），已拒绝永久删除以保护数据");
            }
        }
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
            if let Err(e) = std::fs::remove_dir_all(&photos) {
                handle.fail(format!("删除照片文件失败：{e}"));
                return err(format!("删除照片文件失败（未做任何标记，数据仍保留）：{e}"));
            }
            handle.step("正在写入删除标记", Some(85), Some(format!("✓ 已删除 {count} 个文件")));
        } else {
            handle.step("正在写入删除标记", Some(50), None);
        }
        let mut purged = read_purged_projects(&self.data_dir);
        if !purged.contains(&entry.to_string()) {
            purged.push(entry.to_string());
            if let Err(e) = write_purged_projects(&self.data_dir, &purged) {
                handle.fail(format!("写入永久删除标记失败：{e}"));
                return err(format!("照片目录已清理，但永久删除标记写入失败：{e}"));
            }
        }
        handle.succeed(Some(json!("已永久删除")), "✓ 已永久删除");
        ok_data(json!("已永久删除"))
    }

    fn suspects(&self) -> Value {
        let ds = self.ds.lock().unwrap();
        let photos_root = self.data_dir.join("photos");
        let items: Vec<Value> = ds.suspect_projects().iter().map(|(key, name)| {
            let (files, bytes) = count_photo_files_and_bytes(&photos_root.join(key));
            json!({"name": name, "key": key, "files": files, "bytes": bytes})
        }).collect();
        ok_data(json!(items))
    }

    /// 手动清理未被任何照片引用的 blobs 缓存对象：后台线程执行、可按 task 号查进度/取消，默认只删超过 24 小时的孤立对象。
    fn blobs_gc(&self, req: &Request) -> Value {
        if self.restoring.load(Ordering::SeqCst) {
            return err("正在恢复备份，请稍后再试");
        }
        if self.shutting_down.load(Ordering::SeqCst) {
            return err("程序正在收尾退出，请稍后再试");
        }
        if self
            .blobs_gc_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return err("正在清理照片缓存，请稍候");
        }
        let mut task_id = req.b("task").trim().to_string();
        if task_id.is_empty() {
            let ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            task_id = format!("blobs-gc-{ms}");
        }
        // older_than_secs 只接受 JSON u64，未传/非法类型一律按默认 24 小时（86400 秒）。
        let older_than_secs = req
            .body
            .get("older_than_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(86_400);

        // 用前端给的 task 号一次性登记并启动后台任务（spawn_as 同步先注册进度再返回，/api/progress 立即可查）。
        // 修复旧写法 begin + spawn 导致任务表重复登记两条、且 phase 被外层「已完成」覆盖的问题。
        let data_dir = self.data_dir.clone();
        let running_flag = self.blobs_gc_running.clone();
        let spawn_res = self.tasks.spawn_as(
            Some(&task_id),
            "清理未引用照片缓存",
            "gc",
            json!({ "older_than_secs": older_than_secs }),
            move |worker_handle| {
                struct RunningGuard(Arc<AtomicBool>);
                impl Drop for RunningGuard {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::SeqCst);
                    }
                }
                let _guard = RunningGuard(running_flag.clone());

                match run_blobs_gc(&data_dir, older_than_secs, worker_handle) {
                    Ok((removed_files, freed_bytes, scanned_blobs)) => {
                        running_flag.store(false, Ordering::SeqCst);
                        let mb = ((freed_bytes as f64 / 1_048_576.0) * 10.0).round() / 10.0;
                        let summary = format!(
                            "✓ 已清理 {removed_files} 个未引用缓存文件，释放 {mb:.1} MB"
                        );
                        let result = json!({
                            "removedFiles": removed_files,
                            "freedBytes": freed_bytes,
                            "scannedBlobs": scanned_blobs,
                        });
                        worker_handle.succeed(Some(result.clone()), summary);
                        Ok(Value::Null)
                    }
                    Err(e) => {
                        running_flag.store(false, Ordering::SeqCst);
                        worker_handle.fail(e.clone());
                        Ok(Value::Null)
                    }
                }
            },
        );
        if let Ok(h) = &spawn_res {
            h.set_retry_payload(json!({ "kind": "gc", "older_than_secs": older_than_secs }));
        }
        if let Err(e) = spawn_res {
            self.blobs_gc_running.store(false, Ordering::SeqCst);
            return err(e);
        }
        ok_data(json!({ "task": task_id }))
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
/// 直接借用 Dataset 切片流式序列化台账（跳过构建 1.4 万个 serde_json::Value 中间树的约 28 万次键名分配）。
#[derive(serde::Serialize)]
struct LedgerRowSer<'a> {
    id: &'a str,
    #[serde(rename = "发现日期")]
    found_date: &'a str,
    #[serde(rename = "楼宇名称")]
    building: &'a str,
    #[serde(rename = "问题描述")]
    desc: &'a str,
    #[serde(rename = "销号日期")]
    close_date: &'a str,
    #[serde(rename = "维修人员")]
    repairer: &'a str,
    #[serde(rename = "备注")]
    remark: &'a str,
    #[serde(rename = "来源")]
    source_label: &'a str,
    #[serde(rename = "源已删除")]
    source_deleted: bool,
    #[serde(rename = "月份")]
    month: &'a str,
    #[serde(rename = "来源ID", skip_serializing_if = "Option::is_none")]
    source_id: Option<&'a str>,
    #[serde(rename = "来源键", skip_serializing_if = "Option::is_none")]
    source_key: Option<&'a str>,
    #[serde(rename = "来源月份", skip_serializing_if = "Option::is_none")]
    source_month: Option<&'a str>,
    #[serde(rename = "来源系统", skip_serializing_if = "Option::is_none")]
    source_system: Option<&'a str>,
    #[serde(rename = "来源记录", skip_serializing_if = "Option::is_none")]
    source_rec: Option<&'a str>,
}

#[derive(serde::Serialize)]
struct LedgerMetaSer<'a> {
    #[serde(rename = "楼栋")]
    buildings: Vec<&'a str>,
    #[serde(rename = "承租单位")]
    tenants: &'a [String],
    #[serde(rename = "人员库")]
    staff: &'a [String],
}

#[derive(serde::Serialize)]
struct LedgerStatsSer {
    #[serde(rename = "总数")]
    total: usize,
    #[serde(rename = "已销号")]
    closed: usize,
    #[serde(rename = "未销号")]
    open: usize,
    #[serde(rename = "源记录已删除")]
    source_deleted: usize,
}

#[derive(serde::Serialize)]
struct LedgerDataSer<'a> {
    #[serde(rename = "记录")]
    records: Vec<LedgerRowSer<'a>>,
    #[serde(rename = "元数据")]
    meta: LedgerMetaSer<'a>,
    #[serde(rename = "统计")]
    stats: LedgerStatsSer,
}

#[derive(serde::Serialize)]
struct OkEnvelope<T: serde::Serialize> {
    ok: bool,
    data: T,
}

fn ledger_fast_bytes(ds: &Dataset, slim: bool) -> Vec<u8> {
    let mut closed = 0usize;
    let mut source_deleted = 0usize;
    let records: Vec<LedgerRowSer<'_>> = ds.ledger.iter().map(|r| {
        if !r.close_date.is_empty() { closed += 1; }
        if r.source_deleted { source_deleted += 1; }
        let is_manual = r.source_kind == itm_view::LedgerSource::Manual;
        LedgerRowSer {
            id: &r.source_key,
            found_date: &r.found_date,
            building: &r.building,
            desc: &r.desc,
            close_date: &r.close_date,
            repairer: &r.repairer,
            remark: &r.remark,
            source_label: if is_manual { "手工" } else { r.source_kind.label() },
            source_deleted: r.source_deleted,
            month: &r.month,
            source_id: if is_manual { None } else { Some(r.source_ref.as_str()) },
            // slim 模式省略与 id/月份 重复的键（前端解析后自动补齐），非 slim 保持原样。
            source_key: if is_manual || slim { None } else { Some(r.source_key.as_str()) },
            source_month: if is_manual || slim { None } else { Some(r.month.as_str()) },
            source_system: if is_manual { None } else { Some(r.system.as_str()) },
            source_rec: if is_manual || slim { None } else { Some(r.source_ref.as_str()) },
        }
    }).collect();
    let total = records.len();
    let envelope = OkEnvelope {
        ok: true,
        data: LedgerDataSer {
            records,
            meta: LedgerMetaSer {
                buildings: ds.buildings.iter().map(|b| b.name.as_str()).collect(),
                tenants: &ds.tenant_names,
                staff: &ds.staff,
            },
            stats: LedgerStatsSer {
                total,
                closed,
                open: total - closed,
                source_deleted,
            },
        },
    };
    serde_json::to_vec(&envelope).unwrap_or_default()
}

#[derive(serde::Serialize)]
struct FireFindingSer<'a> {
    #[serde(rename = "类型")]
    typ: &'a str,
    #[serde(rename = "描述")]
    desc: &'a str,
    id: &'a str,
}

#[derive(serde::Serialize)]
struct FireSystemSer<'a> {
    #[serde(rename = "名称")]
    name: &'a str,
    #[serde(rename = "状态")]
    status: &'a str,
    #[serde(rename = "异常")]
    findings: Vec<FireFindingSer<'a>>,
}

#[derive(serde::Serialize)]
struct FireRecordSer<'a> {
    #[serde(rename = "日期")]
    date: &'a str,
    #[serde(rename = "补测日期")]
    extra_dates: &'a [String],
    #[serde(rename = "照片")]
    photos: &'a [String],
    #[serde(rename = "系统")]
    systems: Vec<FireSystemSer<'a>>,
    #[serde(rename = "处理情况")]
    handling: &'a str,
    #[serde(rename = "_photos")]
    photos2: &'a [String],
}

fn records_fast_bytes(ds: &Dataset, month: &str) -> Vec<u8> {
    use std::collections::BTreeMap;
    let mut dir_cache: BTreeMap<PathBuf, Arc<Vec<String>>> = BTreeMap::new();
    let items: Vec<(&itm_view::InspectionRow, Arc<Vec<String>>)> = ds.inspections.iter()
        .filter(|r| r.month == month)
        .map(|r| {
            let dir = ds.inspection_photo_dir(r);
            let photos = dir_cache.entry(dir.clone()).or_insert_with(|| photo_files_arc(&dir)).clone();
            (r, photos)
        })
        .collect();
    let mut out: BTreeMap<String, FireRecordSer<'_>> = BTreeMap::new();
    for (r, photos) in &items {
        let systems: Vec<FireSystemSer<'_>> = r.systems.iter().map(|s| {
            let findings: Vec<FireFindingSer<'_>> = s.findings.iter().map(|f| {
                FireFindingSer { typ: &f.desc, desc: &f.desc, id: &f.id }
            }).collect();
            FireSystemSer {
                name: &s.name,
                status: if s.findings.is_empty() { "正常" } else { "部分异常" },
                findings,
            }
        }).collect();
        out.insert(r.building.clone(), FireRecordSer {
            date: &r.date,
            extra_dates: &r.extra_dates,
            photos: photos.as_slice(),
            systems,
            handling: &r.handling,
            photos2: photos.as_slice(),
        });
    }
    serde_json::to_vec(&OkEnvelope { ok: true, data: out }).unwrap_or_default()
}

#[derive(serde::Serialize)]
struct TenantRecordSer<'a> {
    #[serde(rename = "日期")]
    date: &'a str,
    #[serde(rename = "状态")]
    status: &'a str,
    #[serde(rename = "问题项")]
    problems: Vec<&'a str>,
    #[serde(rename = "整改建议")]
    advice: &'a str,
    #[serde(rename = "整改建议来源")]
    advice_src: &'a str,
    #[serde(rename = "照片")]
    photos: &'a [String],
    #[serde(rename = "_photos")]
    photos2: &'a [String],
}

fn tenant_records_fast_bytes(ds: &Dataset, month: &str) -> Vec<u8> {
    use std::collections::BTreeMap;
    let mut dir_cache: BTreeMap<PathBuf, Arc<Vec<String>>> = BTreeMap::new();
    let items: Vec<(&itm_view::TenantVisitRow, Arc<Vec<String>>)> = ds.visits.iter()
        .filter(|v| v.month == month)
        .map(|v| {
            let dir = ds.tenant_photo_dir(v);
            let photos = dir_cache.entry(dir.clone()).or_insert_with(|| photo_files_arc(&dir)).clone();
            (v, photos)
        })
        .collect();
    let mut out: BTreeMap<String, TenantRecordSer<'_>> = BTreeMap::new();
    for (v, photos) in &items {
        let problems: Vec<&str> = v.issues.iter().map(|i| i.desc.as_str()).collect();
        out.insert(v.tenant.clone(), TenantRecordSer {
            date: &v.date,
            status: &v.status,
            problems,
            advice: &v.advice,
            advice_src: &v.advice_src,
            photos: photos.as_slice(),
            photos2: photos.as_slice(),
        });
    }
    serde_json::to_vec(&OkEnvelope { ok: true, data: out }).unwrap_or_default()
}

/// 台账单行 JSON（与 /api/ledger 输出字段完全一致），供全量台账、每日巡检本日隐患与批量新增返回共用。
fn ledger_row_json(r: &itm_view::LedgerRow) -> Value {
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

/// 净化上传照片文件名：拒绝路径分隔符/绝对路径/控制字符，只留白名单扩展名。
/// 返回 None 表示非法文件名（应进 failed 列表）。
/// 解析楼栋照片目录：优先取已落库记录上的稳定 ID，未保存记录时按名册楼栋 ID 定位同一目录。
/// 同时兼容传入楼栋名或楼栋 ID。
pub(crate) fn resolve_fire_photo_dir(ds: &Dataset, project_key: &str, month: &str, building: &str) -> Option<PathBuf> {
    if month.is_empty() || building.is_empty() {
        return None;
    }
    ds.inspections
        .iter()
        .find(|r| r.month == month && (r.building == building || r.building_id == building))
        .map(|r| ds.inspection_photo_dir(r))
        .or_else(|| {
            let bid = ds.building_id_by_name(building).or_else(|| {
                ds.buildings.iter().find(|b| b.id == building).map(|b| b.id.clone())
            })?;
            if bid.is_empty() {
                return None;
            }
            Some(ds.inspection_photo_dir_for(project_key, month, &bid))
        })
}

/// 解析承租单位照片目录：优先取已落库记录上的稳定 ID，未保存记录时按名册单位 ID 定位同一目录。
/// 同时兼容传入单位名或单位 ID。
pub(crate) fn resolve_tenant_photo_dir(ds: &Dataset, project_key: &str, month: &str, tenant: &str) -> Option<PathBuf> {
    if month.is_empty() || tenant.is_empty() {
        return None;
    }
    ds.visits
        .iter()
        .find(|v| v.month == month && (v.tenant == tenant || v.tenant_id == tenant))
        .map(|v| ds.tenant_photo_dir(v))
        .or_else(|| {
            let tid = ds.tenant_id_by_name(tenant).or_else(|| {
                ds.tenant_ids.values().find(|id| id.as_str() == tenant).cloned()
            })?;
            if tid.is_empty() {
                return None;
            }
            Some(ds.tenant_photo_dir_for(project_key, month, &tid))
        })
}

pub(crate) fn safe_photo_name(raw: &str) -> Option<String> {
    // 按 Windows 文件名限制单位 UTF-16 码元计长度（而非 UTF-8 字节数，避免中文名被误卡 3 倍字节）；
    // 上限取 120 码元，为 36 位 UUID 目录路径前缀、重名后缀与 Windows MAX_PATH(260) 留足空间。
    if raw.is_empty() || raw.encode_utf16().count() > 120 { return None; }
    // 拒绝路径分隔符、绝对路径、NTFS ADS、控制字符
    if raw.contains(['/', '\\', ':', '\0']) || raw.chars().any(|c| c.is_control()) { return None; }
    if raw.starts_with('.') { return None; }
    let base = Path::new(raw).file_name()?.to_string_lossy().to_string();
    if base != raw { return None; }
    let ext = Path::new(&base).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if !matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "bmp") { return None; }
    Some(base)
}

/// 单文件像素旋转写回（公共实现：写旧像素删除墓碑 → 覆盖字节并打已处理标记 → 撤销新哈希墓碑）。
/// 返回新内容哈希；任何失败保留现场并返回原因。
fn rotate_one_photo_file(
    ds: &mut Dataset,
    blobs: &itm_sync::blob::BlobStore,
    dir: &Path,
    filename: &str,
    direction: &str,
) -> Result<String, String> {
    // 直接读磁盘当前字节：read_photo 会优先按索引从 blob 取旧像素，旋转/并发覆盖后可能拿到过期内容。
    let old_bytes = std::fs::read(dir.join(filename)).map_err(|_| "未找到该照片文件".to_string())?;
    let old_hash = sha256_hex_local(&old_bytes);
    let img = image::load_from_memory(&old_bytes).map_err(|e| format!("照片文件损坏无法旋转：{e}"))?;
    // image crate：rotate90 为顺时针（向右），rotate270 为逆时针（向左）。
    let rotated = if direction == "left" { img.rotate270() } else { img.rotate90() };
    let mut cursor = std::io::Cursor::new(Vec::new());
    rotated.write_to(&mut cursor, image::ImageFormat::Jpeg).map_err(|e| format!("旋转后图像编码失败：{e}"))?;
    let tagged = crate::photo_store::insert_processed_tag(&cursor.into_inner());

    let rel = {
        let root = ds.photos_root.clone();
        dir.strip_prefix(&root).unwrap_or(dir).join(filename).to_string_lossy().replace('\\', "/")
    };
    // C12a/C12b：先在内存备好新像素再替换文件（replace_photo_bytes 内部自带索引失败回滚像素），
    // 像素与索引就绪后再写旧 hash 墓碑；墓碑若写失败立即用内存 old_bytes 把原像素与索引恢复回去，
    // 保证「要么像素与墓碑一起成，要么完全退回原样」，绝不残留标记删除原图的孤儿墓碑。
    let new_hash = crate::photo_store::replace_photo_bytes(blobs, dir, filename, &tagged)
        .map_err(|e| format!("保存旋转后照片失败（原图未改动）：{e}"))?;
    if let Err(e) = ds.record_photo_tombstone_at(&rel, &old_hash) {
        let rb = crate::photo_store::restore_photo_local(dir, filename, &old_bytes, &old_hash);
        return match rb {
            Ok(()) => Err(format!("写入照片旋转同步标记失败，已恢复原照片与原索引：{e}")),
            Err(rb_e) => Err(format!("写入照片旋转同步标记失败且原图恢复异常：{e}；恢复错误：{rb_e}")),
        };
    }
    if let Err(e) = revive_photo(ds, dir, filename) {
        crate::trace(&format!("旋转后撤销新哈希墓碑复核异常（新像素已写入）：{e}"));
    }
    Ok(new_hash)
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
    // C10：先确认磁盘文件确实删除成功（Windows 文件锁/占用时 delete_photo 返回 Err，此时墓碑未写、索引未动），
    // 再写同步删除墓碑；若墓碑落库失败，用预先读入内存的原字节与旧索引哈希把文件完整恢复，绝不丢图也不留错墓碑。
    let path = dir.join(filename);
    let original_bytes = std::fs::read(&path).ok();
    let orig_index_hash = crate::photo_store::hashes_in(dir).get(filename).cloned().unwrap_or_default();
    if let Err(e) = crate::photo_store::delete_photo(dir, filename) {
        // 不裸 ?：若异常情况下原文件已不在磁盘且留有原字节备份，立即补偿恢复文件与索引；绝不漏墓碑还假报状态。
        if !path.exists() {
            if let Some(ob) = &original_bytes {
                match crate::photo_store::restore_photo_local(dir, filename, ob, &orig_index_hash) {
                    Ok(()) => return Err(format!("{e}（已恢复原文件与原索引）")),
                    Err(rbe) => return Err(format!("{e}；且恢复原文件失败：{rbe}")),
                }
            }
        }
        return Err(e);
    }
    if let Some(h) = &hash {
        if let Err(e) = ds.record_photo_tombstone_at(&rel, h) {
            if let Some(ob) = &original_bytes {
                let _ = crate::photo_store::restore_photo_local(dir, filename, ob, &orig_index_hash);
            }
            return Err(format!("照片删除标记写入失败，已恢复原文件：{e}"));
        }
    }
    Ok(())
}

/// 可选 `expect_hash` 核对（撤销本次关联/上传专用）：传了哈希就要求磁盘当前字节哈希一致才允许删除，
/// 防止关联后同名文件被用户删掉重传了新内容时，旧撤销请求误删新照片。
fn verify_photo_expect_hash(dir: &Path, filename: &str, expect_hash: &str) -> Result<(), String> {
    let eh = expect_hash.trim().to_ascii_lowercase();
    if eh.is_empty() {
        return Ok(());
    }
    if eh.len() != 64 || !eh.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("expect_hash 参数不正确".into());
    }
    let path = dir.join(filename);
    if !path.is_file() {
        return Err(format!("{filename}：文件已不在原位置，未重复删除"));
    }
    let actual = itm_sync::photosync::sha256_file(&path)
        .map(|h| itm_sync::blob::hex(&h))
        .unwrap_or_default();
    if !actual.eq_ignore_ascii_case(&eh) {
        return Err(format!("{filename}：照片内容已变化（可能被重新上传过），为避免误删已保留"));
    }
    Ok(())
}

/// 按指定内容哈希撤销目标位置墓碑并查库复核（供写文件前钩子与已落盘后调用共用）。
/// 严格要求：ds.store 必须可用；底层撤销后数据库中 (rel, hash) 与全局 ("", hash) 墓碑都必须不存在才算 Ok。
pub(crate) fn revive_photo_hash(ds: &mut Dataset, dir: &Path, filename: &str, hash: &str) -> Result<(), String> {
    if ds.store.is_none() {
        return Err("数据库暂不可用，撤销删除标记失败".into());
    }
    let rel = {
        let root = ds.photos_root.clone();
        dir.strip_prefix(&root).unwrap_or(dir)
            .join(filename).to_string_lossy().replace('\\', "/")
    };
    let h = hash.trim().to_ascii_lowercase();
    if h.is_empty() {
        return Err("照片哈希为空，无法撤销删除标记".into());
    }
    ds.revive_photo_if_tombstoned_at(&rel, &h)
        .map_err(|e| format!("撤销照片删除标记失败：{e}"))?;
    let store = ds.store.as_ref().ok_or_else(|| "数据库暂不可用，撤销删除标记失败".to_string())?;
    let still_rel = store.has_photo_tombstone(&rel, &h).map_err(|e| format!("校验照片删除标记失败：{e}"))?;
    let still_global = store.has_photo_tombstone("", &h).map_err(|e| format!("校验照片删除标记失败：{e}"))?;
    if still_rel || still_global {
        return Err("撤销照片删除标记未生效，已取消写入以防被同步误删".into());
    }
    Ok(())
}

/// 重新上传照片时撤销墓碑（否则同步会把刚传的照片当已删除清掉）；撤销后显式查库确认墓碑确已不存在。
pub(crate) fn revive_photo(ds: &mut Dataset, dir: &Path, filename: &str) -> Result<(), String> {
    if ds.store.is_none() {
        return Err("数据库暂不可用，撤销删除标记失败".into());
    }
    if let Some(h) = crate::photo_store::hashes_in(dir).get(filename).cloned() {
        revive_photo_hash(ds, dir, filename, &h)?;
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

/// 校验 YYYY-MM。
pub(crate) fn valid_month(s: &str) -> bool {
    // 用字节切片，避免非 ASCII 输入落在 char boundary 中间导致 panic。
    let b = s.as_bytes();
    if b.len() != 7 || b[4] != b'-' { return false; }
    if !b[..4].iter().all(|c| c.is_ascii_digit()) || !b[5..].iter().all(|c| c.is_ascii_digit()) { return false; }
    let y = std::str::from_utf8(&b[..4]).unwrap_or("").parse::<i32>().unwrap_or(0);
    let m = std::str::from_utf8(&b[5..]).unwrap_or("").parse::<u32>().unwrap_or(0);
    y >= 1900 && y <= 2100 && m >= 1 && m <= 12
}

/// 按字符数截断文本（对齐旧版 clean_text 口径）。
fn sha256_hex_local(bytes: &[u8]) -> String {
    // 复用 itm-core 的 SHA-256 与 itm-sync 的 hex 编码（itm-webui 本身不直接依赖 sha2 crate）。
    itm_sync::blob::hex(&itm_core::op::sha256(bytes))
}

fn conflict_field_label(field: &str) -> String {
    match field {
        "handling" => "处理情况".to_string(),
        "remark" => "备注".to_string(),
        "date" => "日期".to_string(),
        "close_date" => "销号日期".to_string(),
        "repairer" => "维修人员".to_string(),
        "advice" => "整改建议".to_string(),
        "status" => "状态".to_string(),
        "building" => "楼宇/单位名称".to_string(),
        "desc" => "问题描述".to_string(),
        "found_date" => "发现日期".to_string(),
        "month" => "月份".to_string(),
        other => other.to_string(),
    }
}

/// 楼栋/项目等名称校验：非空白、不含路径分隔符、冒号、.. 或控制字符。
fn valid_entity_name(name: &str) -> bool {
    let t = name.trim();
    if t.is_empty() || t.len() > 120 { return false; }
    if t.contains('/') || t.contains('\\') || t.contains(':') || t.contains("..") || t.chars().any(|c| c.is_control()) {
        return false;
    }
    true
}

/// 执行未引用 blobs 清理：先收集 `photos/` 下所有引用（索引 hash + 图片内容 SHA-256），
/// 再遍历 `blobs/<2位>/<2位>/<hash>.bin` 只删除未引用且 mtime 早于阈值的孤立对象。
/// 返回 Ok((removed_files, freed_bytes, scanned_blobs))；用户取消返回 Err("已取消")。
fn run_blobs_gc(
    data_dir: &Path,
    older_than_secs: u64,
    handle: &crate::tasks::TaskHandle,
) -> Result<(u64, u64, u64), String> {
    let mut refs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let photos_root = data_dir.join("photos");
    let mut index_files: Vec<PathBuf> = Vec::new();
    let mut image_files: Vec<PathBuf> = Vec::new();
    let mut visited_non_hidden_files = 0usize;

    // 1. 目录遍历收集索引与图片路径（跳过 .thumbs 与所有点开头的目录/普通文件）。
    let mut stack = vec![photos_root];
    while let Some(dir) = stack.pop() {
        if handle.is_cancelled() {
            return Err("已取消".to_string());
        }
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                if !name.starts_with('.') {
                    stack.push(entry.path());
                }
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            if name == ".photo-index.json" {
                index_files.push(entry.path());
                visited_non_hidden_files += 1;
                continue;
            }
            if name.starts_with('.') {
                continue;
            }
            visited_non_hidden_files += 1;
            let is_image = entry
                .path()
                .extension()
                .and_then(|e| e.to_str())
                .map(|ext| matches!(ext.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png" | "bmp" | "mp4" | "mov"))
                .unwrap_or(false);
            if is_image {
                image_files.push(entry.path());
            }
        }
    }

    // 2. 读取索引 hash + 计算图片文件内容 SHA-256，进度 0~40%。
    let total_units = (index_files.len() + image_files.len()).max(1);
    let mut done_units = 0usize;
    let update_scan_progress = |done: usize, checked_files: usize, handle: &crate::tasks::TaskHandle| {
        let pct = ((done.min(total_units) as f64 / total_units as f64) * 40.0).round().min(40.0) as u8;
        handle.step(
            format!("正在核对现有照片（已扫描 {checked_files} 个文件）"),
            Some(pct),
            None,
        );
    };
    for path in &index_files {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                if let Some(map) = v.get("files").and_then(|f| f.as_object()) {
                    for hv in map.values().filter_map(|x| x.as_str()) {
                        let h = hv.trim().to_ascii_lowercase();
                        if !h.is_empty() {
                            refs.insert(h);
                        }
                    }
                }
            }
        }
        done_units += 1;
        if done_units % 32 == 0 {
            update_scan_progress(done_units, visited_non_hidden_files, handle);
        }
    }
    let mut hashed_files = 0usize;
    for path in &image_files {
        if handle.is_cancelled() {
            return Err("已取消".to_string());
        }
        if let Ok(hb) = itm_sync::photosync::sha256_file(path) {
            refs.insert(itm_sync::blob::hex(&hb));
        }
        done_units += 1;
        hashed_files += 1;
        if hashed_files % 32 == 0 {
            handle.detail(format!("已核对 {hashed_files} 张现有照片内容"));
        }
        if done_units % 16 == 0 || done_units == total_units {
            update_scan_progress(done_units, visited_non_hidden_files, handle);
        }
    }
    handle.step(
        format!("正在核对现有照片（已扫描 {visited_non_hidden_files} 个文件）"),
        Some(40),
        None,
    );

    // 3. 遍历 blobs 分桶目录：跳过 .tmp 等点开头目录及非 64 位 hex 哈希文件。
    let blobs_root = data_dir.join("blobs");
    let mut candidates: Vec<(PathBuf, String)> = Vec::new();
    let mut bstack = vec![blobs_root];
    while let Some(dir) = bstack.pop() {
        if handle.is_cancelled() {
            handle.detail("已取消：尚未删除缓存文件（已释放 0 字节）");
            return Err("已取消".to_string());
        }
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                if !name.starts_with('.') {
                    bstack.push(entry.path());
                }
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            if name.starts_with('.') || name.ends_with(".tmp") || name.ends_with(".part") {
                continue;
            }
            let stem = name.strip_suffix(".bin").unwrap_or(&name);
            if stem.len() != 64 || !stem.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            candidates.push((entry.path(), stem.to_ascii_lowercase()));
        }
    }

    let scanned_blobs = candidates.len() as u64;
    let cutoff = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(older_than_secs))
        .unwrap_or(std::time::UNIX_EPOCH);
    let total_blobs = candidates.len();
    let report_every = (total_blobs / 20).max(1);
    let detail_every = (total_blobs / 10).max(1);
    let mut removed_files = 0u64;
    let mut freed_bytes = 0u64;
    let mut last_detail_bucket = 0usize;

    for (idx, (path, hash)) in candidates.into_iter().enumerate() {
        if handle.is_cancelled() {
            handle.detail(format!(
                "已停止前累计清理 {removed_files} 个文件，释放 {freed_bytes} 字节"
            ));
            return Err("已取消".to_string());
        }
        if !refs.contains(&hash) {
            if let Ok(meta) = std::fs::metadata(&path) {
                let old_enough = meta.modified().map(|t| t < cutoff).unwrap_or(false);
                if old_enough && std::fs::remove_file(&path).is_ok() {
                    removed_files += 1;
                    freed_bytes += meta.len();
                }
            }
        }
        let n = idx + 1;
        if n % report_every == 0 || n == total_blobs {
            let pct = 40u8.saturating_add(((n * 58) / total_blobs.max(1)) as u8).min(98);
            handle.stage(
                format!("正在清理未引用照片缓存（{n}/{total_blobs}）"),
                Some(pct),
            );
        }
        let bucket = n / detail_every;
        if bucket > last_detail_bucket && n < total_blobs {
            last_detail_bucket = bucket;
            let mb = ((freed_bytes as f64 / 1_048_576.0) * 10.0).round() / 10.0;
            handle.detail(format!(
                "已核对 {n}/{total_blobs} 个缓存对象，已清理 {removed_files} 个（释放 {mb:.1} MB）"
            ));
        }
    }

    Ok((removed_files, freed_bytes, scanned_blobs))
}

/// 统计目录下实际照片文件数量与总字节（跳过 .thumbs 缩略图缓存和点开头隐藏文件）。
fn count_photo_files_and_bytes(root: &Path) -> (usize, u64) {
    let mut count = 0usize;
    let mut bytes = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with('.') { continue; }
                let p = e.path();
                if p.is_dir() { stack.push(p); }
                else if let Ok(m) = e.metadata() { count += 1; bytes += m.len(); }
            }
        }
    }
    (count, bytes)
}

/// 恢复前轻量留底：数据库（含未 checkpoint 的 WAL/SHM）与 import 基线目录，不碰 webview 锁文件与 blobs。
fn backup_db_and_import(data_dir: &Path, backup_dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(backup_dir).map_err(|e| e.to_string())?;
    for name in ["itm.db", "itm.db-wal", "itm.db-shm"] {
        let src = data_dir.join(name);
        if src.is_file() {
            std::fs::copy(&src, backup_dir.join(name)).map_err(|e| format!("留底 {name} 失败：{e}"))?;
        }
    }
    let import_src = data_dir.join("import");
    if import_src.is_dir() {
        copy_dir_recursive(&import_src, &backup_dir.join("import")).map_err(|e| format!("留底 import 基线失败：{e}"))?;
    }
    Ok(())
}

fn truncate_text(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// 校验 YYYY-MM-DD（含闰年）。
pub(crate) fn valid_date(s: &str) -> bool {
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
    const MAX_B64_INPUT: usize = 96 * 1024 * 1024;
    if s.len() > MAX_B64_INPUT {
        return Err("base64 数据超过大小上限".into());
    }
    // 直接流式扫描原字符串按 4 字符一组解码：不再先 collect 一份完整去空白字节数组（省一份大内存分配）。
    let mut non_ws = 0usize;
    let mut pad = 0usize;
    for &b in s.as_bytes() {
        if !b.is_ascii_whitespace() { non_ws += 1; }
    }
    for &b in s.as_bytes().iter().rev() {
        if b.is_ascii_whitespace() { continue; }
        if b == b'=' { pad += 1; } else { break; }
    }
    if non_ws % 4 != 0 || pad > 2 {
        return Err("无效 base64".into());
    }
    let mut out = Vec::with_capacity(non_ws / 4 * 3);
    let mut quad = [0u8; 4];
    let mut qn = 0usize;
    for &byte in s.as_bytes() {
        if byte.is_ascii_whitespace() { continue; }
        quad[qn] = byte;
        qn += 1;
        if qn == 4 {
            if quad[2] == b'=' && quad[3] != b'=' {
                return Err("无效 base64".into());
            }
            let a = val(quad[0]).ok_or("无效 base64")?;
            let b2 = val(quad[1]).ok_or("无效 base64")?;
            let c = if quad[2] == b'=' { 0 } else { val(quad[2]).ok_or("无效 base64")? };
            let d = if quad[3] == b'=' { 0 } else { val(quad[3]).ok_or("无效 base64")? };
            out.push((a << 2) | (b2 >> 4));
            out.push((b2 << 4) | (c >> 2));
            out.push((c << 6) | d);
            qn = 0;
        }
    }
    if pad == 2 { out.truncate(out.len().saturating_sub(2)); }
    else if pad == 1 { out.truncate(out.len().saturating_sub(1)); }
    Ok(out)
}

/// 收集当前项目的忽略名单，按旧版结构返回 {ignored:[...] }。
fn collect_ignored(ds: &Dataset, building: bool) -> Vec<String> {
    let prefix = if building { "B|" } else { "T|" };
    ds.ignored.iter().filter(|(k, _)| k.starts_with(prefix))
        .map(|(k, _)| k[2..].to_string())
        .collect()
}

struct PhotoDirCacheEntry {
    mtime_ns: u128,
    files: Arc<Vec<String>>,
}

/// 照片目录文件名列表缓存：按目录自身 mtime 失效（增删/重命名文件立即改变目录 mtime；
/// 旋转覆盖同名文件不改变文件名列表，缓存依然正确）。进程内共享，跨请求命中零 read_dir。
/// 容量硬上限 4096 个目录（红线 7：缓存必须有上限，不常驻大对象，只存文件名）。
const PHOTO_DIR_CACHE_LIMIT: usize = 4096;
static PHOTO_DIR_CACHE: std::sync::OnceLock<Mutex<std::collections::HashMap<PathBuf, PhotoDirCacheEntry>>> =
    std::sync::OnceLock::new();

fn dir_mtime_ns(dir: &Path) -> u128 {
    std::fs::metadata(dir)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn scan_photo_dir_names(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        // 用 DirEntry::file_type() 代替 path().is_file()，省掉每个文件一次额外 stat 系统调用。
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if let Some(ext) = Path::new(name.as_ref()).extension() {
            if itm_view::gallery::is_supported_image_ext(&ext.to_string_lossy()) {
                out.push(name.into_owned());
            }
        }
    }
    out.sort();
    out
}

fn photo_files_arc(dir: &Path) -> Arc<Vec<String>> {
    let mtime_ns = dir_mtime_ns(dir);
    let cache = PHOTO_DIR_CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    if mtime_ns != 0 {
        if let Ok(g) = cache.lock() {
            if let Some(e) = g.get(dir) {
                if e.mtime_ns == mtime_ns {
                    return e.files.clone();
                }
            }
        }
    }
    let files = Arc::new(scan_photo_dir_names(dir));
    if mtime_ns != 0 {
        if let Ok(mut g) = cache.lock() {
            if g.len() >= PHOTO_DIR_CACHE_LIMIT {
                g.clear();
            }
            g.insert(dir.to_path_buf(), PhotoDirCacheEntry { mtime_ns, files: files.clone() });
        }
    }
    files
}

/// 对一批目录中尚未命中 mtime 缓存的目录做并行只读预热（4 线程，纯文件系统扫描，不碰 Dataset/SQLite），
/// 使首页 `records_overview` 首次统计上千个照片目录也不必在全局请求锁内串行 read_dir 数秒。
fn prewarm_photo_dir_cache(dirs: Vec<PathBuf>) {
    let cache = PHOTO_DIR_CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut missing: Vec<(PathBuf, u128)> = Vec::new();
    let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    if let Ok(g) = cache.lock() {
        for d in dirs {
            if !seen.insert(d.clone()) { continue; }
            let m = dir_mtime_ns(&d);
            if m == 0 { continue; }
            if g.get(&d).map(|e| e.mtime_ns != m).unwrap_or(true) {
                missing.push((d, m));
            }
        }
    }
    if missing.is_empty() { return; }
    let workers = 4usize;
    let chunk = missing.len().div_ceil(workers).max(1);
    std::thread::scope(|s| {
        for part in missing.chunks(chunk) {
            let part = part.to_vec();
            s.spawn(move || {
                let scanned: Vec<(PathBuf, u128, Arc<Vec<String>>)> = part
                    .into_iter()
                    .map(|(d, m)| {
                        let f = Arc::new(scan_photo_dir_names(&d));
                        (d, m, f)
                    })
                    .collect();
                if let Some(cache) = PHOTO_DIR_CACHE.get() {
                    if let Ok(mut g) = cache.lock() {
                        if g.len() >= PHOTO_DIR_CACHE_LIMIT {
                            g.clear();
                        }
                        for (d, m, f) in scanned {
                            g.insert(d, PhotoDirCacheEntry { mtime_ns: m, files: f });
                        }
                    }
                }
            });
        }
    });
}

/// 列出目录下的图片文件名（字典序，与原 list_photos 口径一致）：命中目录缓存时直接内存克隆，
/// 不再每次接口调用都重扫目录和重新排序。
fn list_photo_files(dir: &PathBuf) -> Vec<String> {
    photo_files_arc(dir.as_path()).as_ref().clone()
}

fn accumulate_single(
    outcome: crate::upload_batch::SingleUploadOutcome,
    saved: &mut usize,
    names: &mut Vec<String>,
    duplicates: &mut usize,
    duplicate_names: &mut Vec<String>,
    failed: &mut Vec<String>,
) {
    match outcome {
        crate::upload_batch::SingleUploadOutcome::Added { actual_name, .. } => {
            *saved += 1;
            names.push(actual_name);
        }
        crate::upload_batch::SingleUploadOutcome::Duplicate { label } => {
            *duplicates += 1;
            duplicate_names.push(label);
        }
        crate::upload_batch::SingleUploadOutcome::Failed { reason } => failed.push(reason),
    }
}

// ===== 任务进度桥接（导出/备份/恢复/合并等耗时操作共用）=====

/// 把内核的 `(阶段, 已完成, 总数)` 回调转成任务进度：
/// 有总数就换算百分比，没总数只更新阶段文案（前端显示不确定态）。
/// 同时把阶段文案作为明细追加，用户能看到"卡在哪一步"而不是只有一个百分比。
fn task_progress(handle: &crate::tasks::TaskHandle) -> impl FnMut(&str, usize, usize) + '_ {
    let mut last_phase = String::new();
    let mut max_percent: u8 = 0;
    move |phase: &str, done: usize, total: usize| {
        let raw_percent: Option<u8> = if total > 0 {
            Some(((done.min(total) as f64 / total as f64) * 100.0).round().min(100.0) as u8)
        } else {
            None
        };
        // 单调递增：封面/压缩/排版不同阶段分母不同，进度条只前进不倒退。
        let percent = match raw_percent {
            Some(p) => { if p > max_percent { max_percent = p; } Some(max_percent) }
            None => Some(max_percent),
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
    if result.get("cancelled").and_then(|v| v.as_bool()).unwrap_or(false) {
        handle.fail("已停止生成");
        return;
    }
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


#[cfg(test)]
mod photo_name_length_tests {
    use super::safe_photo_name;

    #[test]
    fn chinese_photo_name_length_uses_utf16_units_not_utf8_bytes() {
        let name90 = format!("{}.jpg", "楼".repeat(90));
        assert_eq!(name90.len(), 274, "90 个汉字 UTF-8 是 274 字节，但 Windows 仅 94 个 UTF-16 码元完全合法");
        assert!(safe_photo_name(&name90).is_some(), "合法的长中文照片名不得被误判为格式不支持");

        let too_long = format!("{}.jpg", "楼".repeat(300));
        assert!(safe_photo_name(&too_long).is_none(), "超出 NTFS 长度上限的名字仍须拒绝");
        for bad in ["../evil.jpg", "a.exe", ".jpg", "a/b.jpg", "a\\b.jpg", ""] {
            assert!(safe_photo_name(bad).is_none(), "非法路径或扩展名仍须拒绝: {bad}");
        }
    }
}
