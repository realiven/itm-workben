//! 拖拽上传视频断点续传与未完成批次发现（`/api/video-batches/pending`）集成测试。
//!
//! 纪律：
//! - 只用 `python scripts/dev_test.py -p itm-webui --test drag_video_resume_test` 运行。
//! - 不启窗口、不联网、不碰真实数据；临时目录全部在 `target/test-tmp/` 下并在收尾关闭库后清理。
//! - `active_project` 为进程级静态量，全部用例用同一把 `TEST_LOCK` 串行执行。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

static SEQ: AtomicUsize = AtomicUsize::new(1);
static TEST_LOCK: Mutex<()> = Mutex::new(());

struct Ctx {
    app_root: PathBuf,
    data_dir: PathBuf,
    state: Option<AppState>,
    project: String,
    project_key: String,
    _serial: MutexGuard<'static, ()>,
}

impl Drop for Ctx {
    fn drop(&mut self) {
        // 先释放 AppState（关闭 SQLite 句柄），再删 Windows 下的临时目录，避免占用导致残留。
        drop(self.state.take());
        let _ = std::fs::remove_dir_all(&self.app_root);
    }
}

impl Ctx {
    fn new(tag: &str) -> Self {
        let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe { std::env::set_var("ITM_NO_AUTODISCOVER", "1"); }
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let app_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("drag-video-resume-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&app_root);
        let data_dir = app_root.join("data");
        std::fs::create_dir_all(data_dir.join("import")).unwrap();
        let state = AppState::new(data_dir.clone());
        let project = format!("拖拽续传测试项目-{tag}-{n}");
        let mut ctx = Self {
            app_root,
            data_dir,
            state: Some(state),
            project: project.clone(),
            project_key: String::new(),
            _serial,
        };
        let created = ctx.post("/api/project/create", json!({ "name": project }));
        assert_eq!(created["ok"], true, "创建测试项目失败: {created}");
        ctx.project_key = created["data"].as_str().unwrap().to_string();
        let b = ctx.post("/api/building/save", json!({
            "project": project, "name": "1号楼", "systems": ["消火栓系统"]
        }));
        assert_eq!(b["ok"], true, "创建楼栋失败: {b}");
        ctx
    }

    fn state(&self) -> &AppState { self.state.as_ref().unwrap() }

    fn call_full(&self, method: &str, path: &str, query: &[(&str, &str)], body: Value, raw: Vec<u8>) -> Value {
        let q: HashMap<String, String> = query.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let req = Request { method: method.to_string(), path: path.to_string(), query: q, body, raw_body: raw };
        let resp: Response = self.state().dispatch(&req).unwrap_or_else(|| panic!("API 路由不存在: {path}"));
        serde_json::from_slice(&resp.body).unwrap_or_else(|_| {
            json!({ "ok": false, "status": resp.status, "raw": String::from_utf8_lossy(&resp.body).to_string() })
        })
    }

    fn post(&self, path: &str, body: Value) -> Value { self.call_full("POST", path, &[], body, Vec::new()) }
    fn get(&self, path: &str, query: &[(&str, &str)]) -> Value { self.call_full("GET", path, query, Value::Null, Vec::new()) }

    fn chunk(&self, batch: &str, seq: u64, offset: u64, bytes: &[u8]) -> Value {
        let seq_s = seq.to_string();
        let off_s = offset.to_string();
        self.call_full(
            "POST",
            "/api/daily/video/chunk",
            &[("batch", batch), ("seq", seq_s.as_str()), ("offset", off_s.as_str())],
            Value::Null,
            bytes.to_vec(),
        )
    }

    fn status(&self, batch: &str) -> Value {
        self.post("/api/daily/video/status", json!({ "batch_id": batch }))
    }

    fn pending_batches(&self) -> Vec<Value> {
        let r = self.get("/api/video-batches/pending", &[]);
        assert_eq!(r["ok"], true, "查询未完成视频批次失败: {r}");
        r["data"].as_array().cloned().expect("pending data 应为数组")
    }

    fn local_daily_dir(&self, date: &str) -> PathBuf {
        self.data_dir.join("photos").join(&self.project_key).join(&date[..7]).join(format!("daily-{date}"))
    }

    fn wait_task_done(&self, task_id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            let snap = self.get("/api/progress", &[("task", task_id)]);
            let st = snap["state"].as_str().unwrap_or("");
            if st != "running" && st != "idle" && !st.is_empty() {
                return snap;
            }
            assert!(Instant::now() < deadline, "任务超时未结束 {task_id}: {snap}");
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}

fn mp4_bytes(seed: u8, len: usize) -> Vec<u8> {
    let mut v: Vec<u8> = (0..len).map(|i| ((i * 31 + seed as usize * 17) % 251) as u8).collect();
    if v.len() >= 12 {
        v[4..8].copy_from_slice(b"ftyp");
        v[8..12].copy_from_slice(b"isom");
    }
    v
}

fn count_videos(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .map(|rd| rd.flatten().filter(|e| {
            e.path().is_file() && itm_sync::photosync::is_video_filename(&e.file_name().to_string_lossy())
        }).count())
        .unwrap_or(0)
}

fn local_video_bytes(dir: &Path) -> Vec<Vec<u8>> {
    std::fs::read_dir(dir)
        .map(|rd| rd.flatten().filter(|e| {
            e.path().is_file() && itm_sync::photosync::is_video_filename(&e.file_name().to_string_lossy())
        }).map(|e| std::fs::read(e.path()).unwrap()).collect())
        .unwrap_or_default()
}

fn item_of<'a>(status: &'a Value, seq: u64) -> &'a Value {
    status["data"]["items"].as_array().unwrap()
        .iter().find(|it| it["seq"].as_u64() == Some(seq))
        .unwrap_or_else(|| panic!("status 中找不到 seq={seq}: {status}"))
}

// ==================== 1. 断点续传闭环：重拖只补剩余字节，saved 项不重传 ====================

#[test]
fn resume_after_partial_start_only_uploads_remaining_bytes() {
    let ctx = Ctx::new("flow");
    let date = "2026-12-15";
    let va = mp4_bytes(11, 20_000);
    let vb = mp4_bytes(22, 30_000);

    let b = ctx.post("/api/daily/video/begin", json!({
        "project": ctx.project, "date": date,
        "files": [{ "name": "resume_a.mp4", "size": va.len() }, { "name": "resume_b.mp4", "size": vb.len() }],
    }));
    assert_eq!(b["ok"], true, "begin 失败: {b}");
    let bid = b["data"]["batch_id"].as_str().unwrap().to_string();

    // a 分两片传满 20_000B；b 只传 3_000 + 5_000 = 8_000B。
    assert_eq!(ctx.chunk(&bid, 1, 0, &va[..12_000])["data"]["received"], 12_000);
    assert_eq!(ctx.chunk(&bid, 1, 12_000, &va[12_000..])["data"]["received"], 20_000);
    assert_eq!(ctx.chunk(&bid, 2, 0, &vb[..3_000])["data"]["received"], 3_000);
    assert_eq!(ctx.chunk(&bid, 2, 3_000, &vb[3_000..8_000])["data"]["received"], 8_000);

    let s1 = ctx.post("/api/daily/video/start", json!({ "batch_id": bid, "allow_partial": true }));
    assert_eq!(s1["ok"], true, "首次 allow_partial start 失败: {s1}");
    let fin1 = ctx.wait_task_done(s1["data"]["task"].as_str().unwrap());
    assert_eq!(fin1["result"]["videoSaved"], 1, "首次只入库已传满的 a: {fin1}");

    let ddir = ctx.local_daily_dir(date);
    assert_eq!(count_videos(&ddir), 1, "首次后本页只有 a 一个视频");
    let st1 = ctx.status(&bid);
    assert_eq!(st1["ok"], true, "status 查询失败: {st1}");
    assert_eq!(item_of(&st1, 1)["status"], "saved", "a 应为 saved: {st1}");
    assert_ne!(item_of(&st1, 2)["status"], "saved", "b 不能标记为 saved: {st1}");

    let bdir = ctx.data_dir.join("tmp").join("video-uploads").join(&bid);
    assert!(bdir.is_dir(), "b 未完成，暂存批次目录必须保留");
    assert_eq!(std::fs::metadata(bdir.join("item_0002.part")).unwrap().len(), 8_000, "b 的 .part 应保留 8_000B");
    assert!(!bdir.join("item_0001.part").exists(), "a 已入库后其 .part 应清理");
    let meta_started = std::fs::read_to_string(bdir.join("meta.json")).unwrap();
    assert!(meta_started.contains("\"started\":true"), "批次 meta started 已为 true");

    // 旧 started=true 但任务已结束：pending 列表应能发现它，且 running=false。
    let list = ctx.pending_batches();
    let found = list.iter().find(|e| e["batch_id"] == bid)
        .unwrap_or_else(|| panic!("pending 列表应包含已 start 但未完成的历史批次 {bid}: {list:?}"));
    assert_eq!(found["started"], true);
    assert_eq!(found["running"], false);
    assert_eq!(found["remaining"], 1);
    assert_eq!(found["project"], ctx.project);
    assert_eq!(found["date"], date);
    let fb_items = found["items"].as_array().unwrap();
    assert_eq!(fb_items.len(), 2);
    let st_items = st1["data"]["items"].as_array().unwrap();
    let fb_b = fb_items.iter().find(|it| it["seq"] == 2).unwrap();
    let st_b = st_items.iter().find(|it| it["seq"] == 2).unwrap();
    for k in ["seq", "orig_name", "size", "received", "status"] {
        assert_eq!(fb_b[k], st_b[k], "字段 {k} 必须与 batch_status 同名同值: {fb_b}");
    }
    assert_eq!(fb_b["orig_name"], "resume_b.mp4");
    assert_eq!(fb_b["size"], 30_000);
    assert_eq!(fb_b["received"], 8_000);
    assert_eq!(fb_b["has_src_token"], false);

    // 从 offset=8000 补传剩余 22_000B：不得再报「已开始入库不能追加」。
    let c_rem = ctx.chunk(&bid, 2, 8_000, &vb[8_000..]);
    assert_eq!(c_rem["ok"], true, "started 非运行批次必须允许续传补片: {c_rem}");
    assert_eq!(c_rem["data"]["received"], 30_000);
    let st2 = ctx.status(&bid);
    assert_eq!(item_of(&st2, 2)["received"], 30_000);
    assert_eq!(item_of(&st2, 2)["status"], "pending", "failed 项补片后应恢复 pending: {st2}");

    // 已 saved 的 a 禁止再追加 .part：拒绝且不会重建 .part、不会在磁盘多造一份视频。
    let c_saved = ctx.chunk(&bid, 1, 0, &va[..1_000]);
    assert_eq!(c_saved["ok"], false, "已 saved 项追加必须拒绝: {c_saved}");
    assert!(c_saved["error"].as_str().unwrap_or("").contains("已入库完成"), "saved 拒绝文案应明确: {c_saved}");
    assert!(!bdir.join("item_0001.part").exists(), "saved 项拒绝追加绝不能重建 .part");
    assert_eq!(count_videos(&ddir), 1, "拒绝 saved 追加不得改动磁盘视频数");

    // 再次 start：只入库 b 这 1 个新增，本页累计 2 个，字节与源完全一致且无重复。
    let s2 = ctx.post("/api/daily/video/start", json!({ "batch_id": bid, "allow_partial": true }));
    assert_eq!(s2["ok"], true, "续传后重新 start 失败: {s2}");
    let fin2 = ctx.wait_task_done(s2["data"]["task"].as_str().unwrap());
    assert_eq!(fin2["state"], "done", "续传入库应干净完成: {fin2}");
    assert_eq!(fin2["result"]["videoSaved"], 1, "第二次 start 只新增 b 这 1 个视频: {fin2}");
    assert_eq!(fin2["result"]["duplicates"], 0, "已 saved 的 a 应直接跳过而非重传走哈希去重: {fin2}");
    assert_eq!(count_videos(&ddir), 2, "本页总视频数应为 2 且无重复");
    let disk_bytes = local_video_bytes(&ddir);
    assert!(disk_bytes.contains(&va) && disk_bytes.contains(&vb), "落盘两个视频字节必须与源一致");

    let dp = ctx.get("/api/daily/photos", &[("project", ctx.project.as_str()), ("date", date), ("month", "2026-12"), ("source", "all")]);
    assert_eq!(dp["data"]["videoCount"], 2, "每日巡检本页视频计数应为 2: {dp}");

    // 全部 saved：目录自动清理或不再出现在 pending 列表（remaining=0 不列出）。
    let list_after = ctx.pending_batches();
    assert!(list_after.iter().all(|e| e["batch_id"] != bid), "全部 saved 后不得出现在 pending 列表: {list_after:?}");
}

// ==================== 2. 运行中批次禁止追加分片与丢弃；取消后解封续传 ====================

#[test]
fn running_batch_rejects_chunk_and_discard_and_unblocks_after_cancel() {
    let ctx = Ctx::new("running");
    let date = "2026-12-16";
    let size = 4 * 1024 * 1024usize; // 每个声明 4 MiB

    let specs: Vec<Value> = (0..6).map(|i| json!({ "name": format!("v4m_{i}.mp4"), "size": size })).collect();
    let b = ctx.post("/api/daily/video/begin", json!({ "project": ctx.project, "date": date, "files": specs }));
    assert_eq!(b["ok"], true, "begin 失败: {b}");
    let bid = b["data"]["batch_id"].as_str().unwrap().to_string();
    let bdir = ctx.data_dir.join("tmp").join("video-uploads").join(&bid);

    // 前 5 个传满 4 MiB（提供足够长的入库运行窗口），第 6 个只传 1 MiB（用于验证未完整项拦截与取消后补片）。
    let payloads: Vec<Vec<u8>> = (0..6).map(|i| mp4_bytes(40 + i as u8, size)).collect();
    for i in 0..5 {
        let r = ctx.chunk(&bid, (i + 1) as u64, 0, &payloads[i]);
        assert_eq!(r["ok"], true, "第 {} 个完整上传失败: {r}", i + 1);
    }
    let part6 = 1024 * 1024usize;
    assert_eq!(ctx.chunk(&bid, 6, 0, &payloads[5][..part6])["data"]["received"], part6 as u64);

    let s = ctx.post("/api/daily/video/start", json!({
        "batch_id": bid, "allow_partial": true, "task": "drag-video-running-task"
    }));
    assert_eq!(s["ok"], true, "start 失败: {s}");
    let task_id = "drag-video-running-task";

    // 任务处于 Running 期间立刻对未完整 seq=6 追加分片、丢弃批次、查 pending running 标志。
    let mut rejected_chunk_while_running = false;
    let mut rejected_discard_while_running = false;
    let mut pending_running_true = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let snap = ctx.get("/api/progress", &[("task", task_id)]);
        if snap["state"] != "running" {
            break;
        }
        let rc = ctx.chunk(&bid, 6, part6 as u64, &payloads[5][part6..part6 + 4096]);
        if rc["ok"] == false && rc["error"].as_str().unwrap_or("").contains("正在入库") {
            rejected_chunk_while_running = true;
        }
        let rd = ctx.post("/api/video-batch/discard", json!({ "batch_id": bid }));
        if rd["ok"] == false {
            rejected_discard_while_running = true;
        }
        if let Some(entry) = ctx.pending_batches().iter().find(|e| e["batch_id"] == bid) {
            if entry["running"] == true {
                pending_running_true = true;
            }
        }
        if rejected_chunk_while_running && rejected_discard_while_running && pending_running_true {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(rejected_chunk_while_running, "运行中追加未完整 seq 必须 ok:false 且错误含「正在入库」");
    assert!(rejected_discard_while_running, "运行中丢弃批次必须被拒绝");
    assert!(pending_running_true, "运行中 pending 列表 running 字段应为 true");
    assert!(bdir.is_dir(), "被拒绝的 discard 绝不能删掉批次目录");

    // 取消任务并等结束：running 判断解封，未完整非 saved 项允许继续补片。
    let cancel = ctx.post("/api/progress/cancel", json!({ "task": task_id }));
    assert_eq!(cancel["ok"], true, "取消接口失败: {cancel}");
    let _ = ctx.wait_task_done(task_id);

    let list_after_cancel = ctx.pending_batches();
    if let Some(entry) = list_after_cancel.iter().find(|e| e["batch_id"] == bid) {
        assert_eq!(entry["running"], false, "任务结束后 pending 列表 running 必须为 false");
    }

    assert_eq!(std::fs::metadata(bdir.join("item_0006.part")).unwrap().len(), part6 as u64, "seq=6 未被 worker 触碰，仍为 1 MiB");
    let st_before = ctx.status(&bid);
    assert_ne!(item_of(&st_before, 6)["status"], "saved", "seq=6 未入库完成");

    // 从未完整位置 1 MiB 续传剩余 3 MiB：成功，且原先 allow_partial 标的 failed/error 被重置为 pending/空。
    let rem_bytes = &payloads[5][part6..];
    let rc_after = ctx.chunk(&bid, 6, part6 as u64, rem_bytes);
    assert_eq!(rc_after["ok"], true, "取消结束解封后必须允许向未完成非 saved 项补片: {rc_after}");
    assert_eq!(rc_after["data"]["received"], size as u64);

    let st_after = ctx.status(&bid);
    assert_eq!(item_of(&st_after, 6)["status"], "pending", "补片后 seq=6 应恢复 pending: {st_after}");
    let meta_after: Value = serde_json::from_str(&std::fs::read_to_string(bdir.join("meta.json")).unwrap()).unwrap();
    let m_item6 = meta_after["items"].as_array().unwrap().iter().find(|it| it["seq"] == 6).unwrap();
    assert_eq!(m_item6["status"], "pending");
    assert_eq!(m_item6["error"], "", "补片后 meta.error 必须清空并落盘");
}

// ==================== 3. 偏移幂等与越界保护不回归 ====================

#[test]
fn offset_idempotency_declared_size_and_path_traversal_guards_hold() {
    let ctx = Ctx::new("guards");
    let date = "2026-12-17";
    let data = mp4_bytes(77, 10_000);

    let b = ctx.post("/api/daily/video/begin", json!({
        "project": ctx.project, "date": date,
        "files": [{ "name": "guard.mp4", "size": data.len() }],
    }));
    assert_eq!(b["ok"], true);
    let bid = b["data"]["batch_id"].as_str().unwrap().to_string();
    let part_path = ctx.data_dir.join("tmp").join("video-uploads").join(&bid).join("item_0001.part");

    assert_eq!(ctx.chunk(&bid, 1, 0, &data[..4_000])["data"]["received"], 4_000);

    // 跳字节：offset 与当前 cur=4000 不一致 -> 拒绝并提示从 4000 续传。
    let jump = ctx.chunk(&bid, 1, 6_000, &data[6_000..7_000]);
    assert_eq!(jump["ok"], false, "跳字节偏移必须拒绝: {jump}");
    let jump_err = jump["error"].as_str().unwrap_or("");
    assert!(jump_err.contains("4000") && jump_err.contains("续传"), "偏移错误应提示从当前位置续传: {jump_err}");
    assert_eq!(std::fs::metadata(&part_path).unwrap().len(), 4_000, "被拒绝的跳字节片不得写入磁盘");

    // 重叠重发（end <= cur）：幂等返回当前 cur=4000，不重复写、不回退。
    for (off, end) in [(0usize, 4_000usize), (1_000, 3_000), (0, 2_500)] {
        let r = ctx.chunk(&bid, 1, off as u64, &data[off..end]);
        assert_eq!(r["ok"], true, "重叠重发应幂等成功: {r}");
        assert_eq!(r["data"]["received"], 4_000, "重叠重发应返回当前已收 cur: {r}");
    }
    assert_eq!(std::fs::metadata(&part_path).unwrap().len(), 4_000, "幂等重叠片不得改变文件大小");
    assert_eq!(std::fs::read(&part_path).unwrap(), data[..4_000], "幂等重叠片不得改写已有字节");

    // 超出声明 size=10_000：拒绝。
    let over = ctx.chunk(&bid, 1, 4_000, &vec![9u8; 7_000]);
    assert_eq!(over["ok"], false, "超过声明大小必须拒绝: {over}");
    assert!(over["error"].as_str().unwrap_or("").contains("超过声明大小"), "超声明大小提示明确: {over}");
    assert_eq!(std::fs::metadata(&part_path).unwrap().len(), 4_000);

    // 带 .. 或路径分隔符的 batch_id：status 与追加全部拒绝。
    for bad in ["..", "../evil", "..\\evil", "a/b.mp4", "sub/dir", "..\\..\\data"] {
        let st = ctx.status(bad);
        assert_eq!(st["ok"], false, "非法 batch_id 查询 status 必须拒绝 ({bad}): {st}");
        let ch = ctx.chunk(bad, 1, 0, &[1u8, 2, 3, 4]);
        assert_eq!(ch["ok"], false, "非法 batch_id 追加分片必须拒绝 ({bad}): {ch}");
    }
    // 确认越界写入未发生，正常批次内容也未被污染。
    assert_eq!(std::fs::read(&part_path).unwrap(), data[..4_000]);
    assert!(!ctx.data_dir.join("tmp").join("evil").exists());
}

// ==================== 4. 坏目录与本地源文件项不拖垮列表 ====================

#[test]
fn broken_dirs_local_src_items_and_restoring_flag_handled_safely() {
    let ctx = Ctx::new("bad dirs");
    let date = "2026-12-18";

    // 健康未完成批次（通过真实接口建，保证可比照）。
    let b = ctx.post("/api/daily/video/begin", json!({
        "project": ctx.project, "date": date,
        "files": [{ "name": "healthy.mp4", "size": 12_345 }],
    }));
    assert_eq!(b["ok"], true);
    let healthy_bid = b["data"]["batch_id"].as_str().unwrap().to_string();
    assert_eq!(ctx.chunk(&healthy_bid, 1, 0, &mp4_bytes(90, 5_000))["data"]["received"], 5_000);

    let root = ctx.data_dir.join("tmp").join("video-uploads");
    std::fs::create_dir_all(&root).unwrap();

    // 1) 无 meta.json 的空目录（合法名）。
    std::fs::create_dir_all(root.join("EmptyDir-001")).unwrap();

    // 2) 损坏 JSON 的 meta.json。
    std::fs::create_dir_all(root.join("BrokenJson-002")).unwrap();
    std::fs::write(root.join("BrokenJson-002").join("meta.json"), b"{ not valid json !!!").unwrap();

    // 3) meta.json 是合法 JSON 但结构损坏（items 非数组）。
    std::fs::create_dir_all(root.join("BadShape-003")).unwrap();
    std::fs::write(root.join("BadShape-003").join("meta.json"), r#"{"items":"oops","project_name":"坏结构"}"#).unwrap();

    // 4) 全部已 saved（remaining=0）的目录：不应列出。
    std::fs::create_dir_all(root.join("AllSaved-004")).unwrap();
    std::fs::write(root.join("AllSaved-004").join("meta.json"), serde_json::to_vec(&json!({
        "batch_id": "AllSaved-004", "project_name": "已完成", "date": date, "started": true,
        "items": [{ "seq": 1, "orig_name": "done.mp4", "size": 100, "status": "saved" }]
    })).unwrap()).unwrap();

    // 5) 名字不安全的目录（含点号等，过不了 is_safe_batch_id）：即使 meta 合法也不列出。
    std::fs::create_dir_all(root.join("bad.name-005")).unwrap();
    std::fs::write(root.join("bad.name-005").join("meta.json"), br#"{"items":[{"seq":1,"status":"pending"}]}"#).unwrap();

    // 6) 同名规则的普通文件（非目录）：不扫描。
    std::fs::write(root.join("PlainFile006"), b"not a dir").unwrap();

    // 7) 本地源文件直读项（src_path 非空）：has_src_token=true，且禁止向它追加 .part。
    let src_file = ctx.data_dir.join("tmp").join("local-clipboard-src.mp4");
    let src_bytes = mp4_bytes(123, 7_777);
    std::fs::write(&src_file, &src_bytes).unwrap();
    std::fs::create_dir_all(root.join("LocalSrc-007")).unwrap();
    std::fs::write(root.join("LocalSrc-007").join("meta.json"), serde_json::to_vec(&json!({
        "batch_id": "LocalSrc-007", "project_name": ctx.project, "date": date, "started": false,
        "items": [{ "seq": 1, "orig_name": "clip.mp4", "size": src_bytes.len(), "status": "pending", "src_path": src_file.to_string_lossy() }]
    })).unwrap()).unwrap();

    let list = ctx.pending_batches();
    let ids: Vec<&str> = list.iter().filter_map(|e| e["batch_id"].as_str()).collect();
    assert!(ids.contains(&healthy_bid.as_str()), "健康未完成批次必须列出: {ids:?}");
    for excluded in ["EmptyDir-001", "BrokenJson-002", "BadShape-003", "AllSaved-004", "bad.name-005", "PlainFile006"] {
        assert!(!ids.contains(&excluded), "不应列出目录 {excluded}: {ids:?}");
    }
    // 按 batch_id 字典序稳定排序。
    let mut sorted_ids = ids.clone();
    sorted_ids.sort();
    assert_eq!(ids, sorted_ids, "列表应按 batch_id 字典序排序");

    // 健康批次字段契约核对。
    let healthy = list.iter().find(|e| e["batch_id"] == healthy_bid.as_str()).unwrap();
    assert_eq!(healthy["project"], ctx.project);
    assert_eq!(healthy["date"], date);
    assert_eq!(healthy["started"], false);
    assert_eq!(healthy["running"], false);
    assert_eq!(healthy["remaining"], 1);
    let hi0 = &healthy["items"][0];
    assert_eq!(hi0["seq"], 1);
    assert_eq!(hi0["orig_name"], "healthy.mp4");
    assert_eq!(hi0["size"], 12_345);
    assert_eq!(hi0["received"], 5_000);
    assert_eq!(hi0["status"], "pending");
    assert_eq!(hi0["has_src_token"], false);

    // 本地源文件直读项：has_src_token=true，且拒绝追加 .part（不破坏源文件直读语义）。
    let local_entry = list.iter().find(|e| e["batch_id"] == "LocalSrc-007")
        .expect("含 pending 本地源文件项的批次若列出则须带 has_src_token=true");
    assert_eq!(local_entry["items"][0]["has_src_token"], true);
    let c_src = ctx.chunk("LocalSrc-007", 1, 0, &[1u8, 2, 3]);
    assert_eq!(c_src["ok"], false, "src_path 本地源文件直读项禁止追加 .part: {c_src}");
    assert!(!root.join("LocalSrc-007").join("item_0001.part").exists(), "不得为 src_path 项创建 .part");
    assert_eq!(std::fs::metadata(&src_file).unwrap().len(), 7_777, "源文件本身绝不能被追加改动");

    // 恢复备份保护：restoring=true 时该 GET 入口拒绝并提示正在恢复备份。
    ctx.state().restoring.store(true, Ordering::SeqCst);
    let blocked = ctx.get("/api/video-batches/pending", &[]);
    assert_eq!(blocked["ok"], false, "恢复期间查询 pending 应拒绝: {blocked}");
    assert!(blocked["error"].as_str().unwrap_or("").contains("正在恢复备份"));
    ctx.state().restoring.store(false, Ordering::SeqCst);
    assert_eq!(ctx.get("/api/video-batches/pending", &[])["ok"], true, "恢复标志清除后应恢复可用");
}
