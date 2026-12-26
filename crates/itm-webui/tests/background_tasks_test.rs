//! 后台任务中心与后台批量上传集成测试（纯 AppState::dispatch，不联网、不开窗口、不碰托盘、独立测试目录）：
//! - 导出后台快照不占 request_lock / ds 锁：导出运行期间其他写请求照常秒回，完成后文件完整生成；
//! - 导出/备份并发上限=1；失败任务进入未确认列表且不被时间清理，ack 后消失，排除障碍后一键重试成功；
//! - 批量照片上传先暂存后后台入库：部分失败保留失败暂存、仅重试失败项不重复入库、继续剩余 pending、丢弃与防路径穿越；
//! - blobs/gc 修复后只登记一条任务记录。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static SEQ: AtomicUsize = AtomicUsize::new(0);
/// 本文件内多个测试共享进程级 itm_view::active_project 全局状态（生产单进程只有一个 AppState 无此问题），
/// 并行执行会互相切换当前项目导致数据集串台，因此用进程内互斥锁串行化。
static SERIAL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn fs_retry(mut f: impl FnMut() -> std::io::Result<()>) {
    let mut last = None;
    for _ in 0..25 {
        match f() {
            Ok(()) => return,
            Err(e) => { last = Some(e); std::thread::sleep(Duration::from_millis(40)); }
        }
    }
    panic!("文件操作多次重试仍失败：{:?}", last);
}

fn data_dir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    // 每个测试独享外层 app_root，数据根为 app_root/data：
    // 这样 root.parent()（outputs / 测试目标目录）只属于本测试，绝不碰共享的 target/test-tmp。
    let app_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp")
        .join(format!("bg-task-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&app_root);
    let root = app_root.join("data");
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn call_full(state: &AppState, method: &str, path: &str, q: &[(&str, &str)], body: Value, raw: Vec<u8>) -> Value {
    let query: HashMap<String, String> = q.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let req = Request { method: method.into(), path: path.into(), query, body, raw_body: raw };
    let resp: Response = state.dispatch(&req).expect("API 路由必须存在");
    serde_json::from_slice(&resp.body).unwrap_or_else(|e| panic!("返回非 JSON ({path}): {e}"))
}

fn call(state: &AppState, method: &str, path: &str, body: Value) -> Value {
    call_full(state, method, path, &[], body, Vec::new())
}

fn call_q(state: &AppState, method: &str, path: &str, q: &[(&str, &str)]) -> Value {
    call_full(state, method, path, q, Value::Null, Vec::new())
}

fn png_bytes(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb(rgb));
    let mut c = std::io::Cursor::new(Vec::new());
    img.write_to(&mut c, image::ImageFormat::Png).unwrap();
    c.into_inner()
}

fn jpeg_noise_bytes(w: u32, h: u32, seed: u32) -> Vec<u8> {
    let mut img = image::RgbImage::new(w, h);
    let mut s = seed.wrapping_mul(2654435761) | 1;
    for px in img.pixels_mut() {
        s ^= s << 13; s ^= s >> 17; s ^= s << 5;
        px.0 = [s as u8, (s >> 8) as u8, (s >> 16) as u8];
    }
    let mut c = std::io::Cursor::new(Vec::new());
    img.write_to(&mut c, image::ImageFormat::Jpeg).unwrap();
    c.into_inner()
}

fn b64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn setup_project(state: &AppState, project: &str, buildings: &[&str], tenants: &[&str]) {
    assert_eq!(call(state, "POST", "/api/project/create", json!({ "name": project }))["ok"], true);
    for b in buildings {
        let r = call(state, "POST", "/api/building/save", json!({ "project": project, "name": b, "systems": ["消火栓系统"] }));
        assert_eq!(r["ok"], true, "添加楼栋失败: {r}");
    }
    if !tenants.is_empty() {
        let r = call(state, "POST", "/api/tenant/base/save", json!({ "project": project, "data": { "承租单位": tenants } }));
        assert_eq!(r["ok"], true, "保存承租名册失败: {r}");
    }
    // 确保内存 Dataset 定位到该项目
    assert_eq!(call_q(state, "GET", "/api/project", &[("name", project)])["ok"], true);
}

fn wait_task(state: &AppState, task_id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let snap = call_q(state, "GET", "/api/progress", &[("task", task_id)]);
        assert_ne!(snap["state"], "idle", "任务 {task_id} 应存在");
        if snap["state"] != "running" {
            return snap;
        }
        assert!(Instant::now() < deadline, "任务 {task_id} 超时未结束，最后快照：{snap}");
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn count_files_with_jpg(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .map(|rd| rd.flatten().filter(|e| {
            let n = e.file_name().to_string_lossy().to_ascii_lowercase();
            n.ends_with(".jpg") || n.ends_with(".jpeg") || n.ends_with(".png")
        }).count())
        .unwrap_or(0)
}

#[test]
fn background_photo_export_does_not_block_concurrent_write_and_finishes() {
    let _serial = SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = data_dir("export-snap");
    let state = AppState::new(root.clone());
    setup_project(&state, "后台导出项目", &["1号楼"], &[]);

    // 先落库一条 1 号楼当月实测记录（照片包导出按已落库的实测/走访记录行收集目录），再传 10 张噪点照片。
    let rec = call(&state, "POST", "/api/record/save", json!({
        "project": "后台导出项目", "month": "2026-12", "building": "1号楼",
        "record": { "日期": "2026-12-26", "状态": "正常", "系统": [{ "名称": "消火栓系统", "异常": [] }] }
    }));
    assert_eq!(rec["ok"], true, "保存实测记录失败: {rec}");
    for i in 0..10u32 {
        let bytes = jpeg_noise_bytes(600, 450, i + 11);
        let r = call(&state, "POST", "/api/photo/upload", json!({
            "project": "后台导出项目", "month": "2026-12", "building": "1号楼",
            "files": [{ "name": format!("p{i}.jpg"), "data": b64(&bytes) }]
        }));
        assert_eq!(r["ok"], true, "预置照片失败: {r}");
    }

    // 启动后台照片包导出（应在锁外立即返回任务号）
    let t0 = Instant::now();
    let start = call(&state, "POST", "/api/tasks/export", json!({
        "export_kind": "photos", "project": "后台导出项目", "month": "2026-12", "kind": "all"
    }));
    let elapsed_ms = t0.elapsed().as_millis();
    assert_eq!(start["ok"], true, "启动后台导出失败: {start}");
    let task_id = start["data"]["task"].as_str().unwrap().to_string();
    assert!(elapsed_ms < 3000, "后台导出接口应立即返回任务号，实际耗时 {elapsed_ms} ms");

    // 并发期间：同时只允许 1 个导出/备份（第二个不同类导出也拒绝并返回 running_task）
    let second = call(&state, "POST", "/api/tasks/export", json!({
        "export_kind": "ledger-xlsx", "project": "后台导出项目", "ids": ["nonexistent-id"]
    }));
    // ids 不存在但非空；若第一个导出已跑完第二个会正常执行，若在跑则返回 running_task 且 ok=false。
    if second["ok"] != true {
        assert_eq!(second["running_task"], json!(task_id), "并发拒绝时应回传正在运行的任务号");
    }

    // 关键断言：在后台导出期间发起「业务写请求」（需要 request_lock 与 ds 锁），必须能及时完成而不是等导出结束。
    let (tx, rx) = std::sync::mpsc::channel();
    let state_ptr = &state as *const AppState as usize;
    let writer = std::thread::spawn(move || {
        let st = unsafe { &*(state_ptr as *const AppState) };
        let r = call(st, "POST", "/api/ledger/save", json!({
            "project": "后台导出项目",
            "record": { "楼宇名称": "1号楼", "问题描述": "导出期间并发写入的隐患", "发现日期": "2026-12-27" }
        }));
        tx.send(r).unwrap();
    });
    // 在导出尚未结束时写请求必须及时返回（2 秒上限兼顾慢机器，导出若锁死写必超时）。
    let write_res = rx.recv_timeout(Duration::from_secs(2)).expect("导出期间写请求不应被锁阻塞超过 2 秒");
    assert_eq!(write_res["ok"], true, "导出期间写入台账应成功落库: {write_res}");
    let _ = writer.join();

    let snap = wait_task(&state, &task_id);
    assert_eq!(snap["state"], "done", "后台导出应成功: {snap}");
    assert_eq!(snap["kind"], "export");
    let filename = snap["result"]["filename"].as_str().unwrap_or("");
    assert!(!filename.is_empty(), "结果应含文件名: {snap}");
    let out_path = root.parent().unwrap().join("outputs").join(filename);
    assert!(out_path.is_file() && std::fs::metadata(&out_path).unwrap().len() > 1000, "导出 zip 应真实落盘: {}", out_path.display());

    // 期间写入的数据可正常读到
    let ledger = call_q(&state, "GET", "/api/ledger", &[("project", "后台导出项目")]);
    assert_eq!(ledger["ok"], true);
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn failed_backup_stays_unacked_and_retry_succeeds_after_removing_blocker() {
    let _serial = SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = data_dir("backup-retry");
    let state = AppState::new(root.clone());
    setup_project(&state, "备份重试项目", &[], &[]);

    // 用一个「已存在的普通文件」当作保存目录 dir，后台创建目录必失败。
    let parent_dir = root.parent().unwrap().join("blocked-target");
    fs_retry(|| std::fs::write(&parent_dir, b"occupying file"));

    let start = call(&state, "POST", "/api/tasks/export", json!({
        "export_kind": "backup", "dir": parent_dir.to_string_lossy(), "name": "retry_backup.zip"
    }));
    assert_eq!(start["ok"], true, "任务本身应成功登记进后台: {start}");
    let old_id = start["data"]["task"].as_str().unwrap().to_string();

    let failed = wait_task(&state, &old_id);
    assert_eq!(failed["state"], "failed", "坏目录应导致任务失败: {failed}");
    assert_eq!(failed["acknowledged"], false, "失败任务应未确认（不静默消失）");
    assert!(failed["error"].as_str().unwrap_or("").contains("无法创建备份保存目录"), "错误原因应可读: {failed}");

    // 未确认失败出现在 /api/tasks/active 的 unacked 中，不在 active 中。
    let ta = call_q(&state, "GET", "/api/tasks/active", &[]);
    assert_eq!(ta["ok"], true);
    assert!(ta["data"]["active"].as_array().unwrap().iter().all(|t| t["task"] != old_id.as_str()));
    assert!(ta["data"]["unacked"].as_array().unwrap().iter().any(|t| t["task"] == old_id.as_str()), "失败未确认任务应在 unacked 列表里");

    // 排除障碍：删掉占位文件，创建同名目录
    fs_retry(|| std::fs::remove_file(&parent_dir));
    fs_retry(|| std::fs::create_dir_all(&parent_dir));

    // 一键重试（服务端重放原请求参数）
    let retry = call(&state, "POST", "/api/tasks/retry", json!({ "task": old_id }));
    assert_eq!(retry["ok"], true, "重试应成功发起: {retry}");
    let new_id = retry["data"]["task"].as_str().unwrap().to_string();
    assert_ne!(new_id, old_id, "重试应生成新任务号");
    let done = wait_task(&state, &new_id);
    assert_eq!(done["state"], "done", "排除障碍后重试应成功: {done}");
    assert_eq!(done["result"]["filename"], "retry_backup.zip");
    let zip_path = parent_dir.join("retry_backup.zip");
    assert!(zip_path.is_file() && std::fs::metadata(&zip_path).unwrap().len() > 100, "备份 zip 应真实生成");

    // ack 后从未确认列表消失
    assert_eq!(call(&state, "POST", "/api/tasks/ack", json!({ "task": old_id }))["ok"], true);
    let ta2 = call_q(&state, "GET", "/api/tasks/active", &[]);
    assert!(ta2["data"]["unacked"].as_array().unwrap().iter().all(|t| t["task"] != old_id.as_str()), "ack 后不应再留在未确认列表");

    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn photo_batch_partial_failure_retry_resume_discard_and_safety() {
    let _serial = SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = data_dir("batch-upload");
    let state = AppState::new(root.clone());
    setup_project(&state, "后台上传项目", &["1号楼"], &["老食堂"]);

    // 1) 二进制 raw_body 通道 + 混合好图与坏字节：验证部分失败、暂存保留、仅重试失败项不重复入库。
    let b1 = call(&state, "POST", "/api/photo-batch/begin", json!({
        "kind": "fire", "project": "后台上传项目", "month": "2026-12", "building": "1号楼", "prefix": "测试上传 1号楼"
    }));
    assert_eq!(b1["ok"], true, "begin 失败: {b1}");
    let bid1 = b1["data"]["batch_id"].as_str().unwrap().to_string();

    for (name, bytes) in [
        ("a.png", png_bytes(32, 32, [200, 10, 10])),
        ("b.png", png_bytes(32, 32, [10, 200, 10])),
        ("bad.jpg", b"this-is-corrupt-not-an-image".to_vec()),
    ] {
        // 第一张用 raw_body 二进制（验证 XHR 二进制上传分支），其余用 JSON base64（验证测试与剪贴板 JSON 分支）
        if name == "a.png" {
            let r = call_full(&state, "POST", "/api/photo-batch/add", &[("batch", bid1.as_str()), ("name", name)], Value::Null, bytes);
            assert_eq!(r["ok"], true, "二进制暂存失败: {r}");
        } else {
            let r = call(&state, "POST", "/api/photo-batch/add", json!({ "batch_id": bid1, "name": name, "data": b64(&bytes) }));
            assert_eq!(r["ok"], true, "base64 暂存失败: {r}");
        }
    }

    // 批次详情：3 张全部 pending
    let det0 = call_q(&state, "GET", "/api/photo-batch/detail", &[("batch", bid1.as_str())]);
    assert_eq!(det0["data"]["summary"]["pending"], 3);
    assert_eq!(det0["data"]["summary"]["total"], 3);

    let s1 = call(&state, "POST", "/api/photo-batch/start", json!({ "batch_id": bid1, "task": "batch-test-task-1" }));
    assert_eq!(s1["ok"], true, "start 失败: {s1}");
    assert_eq!(s1["data"]["task"], "batch-test-task-1");

    let fin1 = wait_task(&state, "batch-test-task-1");
    assert_eq!(fin1["state"], "done", "部分成功应为 done（partial）: {fin1}");
    assert_eq!(fin1["result"]["saved"], 2, "应有 2 张成功入库: {fin1}");
    assert_eq!(fin1["result"]["failed"].as_array().unwrap().len(), 1, "坏字节应计 1 张失败: {fin1}");
    assert!(fin1["acknowledged"] == false, "部分失败结果应未确认，供红点提醒");

    // 正式照片目录已有 2 张照片
    let photos_dir_after_1 = {
        let r = call_q(&state, "GET", "/api/photos", &[("project", "后台上传项目"), ("month", "2026-12"), ("building", "1号楼")]);
        assert_eq!(r["ok"], true);
        r["data"].as_array().map(|a| a.len()).unwrap_or(0)
    };
    assert_eq!(photos_dir_after_1, 2, "照片接口应返回 2 张已入库照片");

    // 暂存目录里只剩失败那 1 张的字节文件（成功的 2 张已清理）
    let bdir1 = root.join("tmp").join("photo-batches").join(&bid1);
    assert!(bdir1.is_dir(), "有失败项时批次暂存目录应保留供重试");
    assert_eq!(count_files_with_jpg(&bdir1), 1, "暂存目录应只保留 1 张失败项图片文件");

    // 仅重试失败项：只重跑失败那 1 张（它仍是坏字节故仍失败），绝不重复入库那 2 张好图！
    let retry1 = call(&state, "POST", "/api/photo-batch/retry", json!({ "batch_id": bid1, "mode": "failed" }));
    assert_eq!(retry1["ok"], true, "重试失败项应启动成功: {retry1}");
    let retry_task_id = retry1["data"]["task"].as_str().unwrap().to_string();
    let fin_retry = wait_task(&state, &retry_task_id);
    assert_eq!(fin_retry["result"]["saved"], 0, "重试只跑失败那 1 张，本次新增应为 0: {fin_retry}");
    assert_eq!(fin_retry["state"], "failed", "唯一一张坏图重试后仍失败，整体应为 failed（全军覆没）: {fin_retry}");
    assert!(fin_retry["result"]["failed_items"].as_array().unwrap().len() == 1 || fin_retry["result"]["run_failed"].as_array().unwrap().len() == 1);
    let photos_after_retry = call_q(&state, "GET", "/api/photos", &[("project", "后台上传项目"), ("month", "2026-12"), ("building", "1号楼")])["data"].as_array().map(|a| a.len()).unwrap_or(0);
    assert_eq!(photos_after_retry, 2, "重试失败项绝不能把已成功照片重复入库");

    // 丢弃批次：暂存目录消失，已入库的 2 张照片不受影响
    let disc = call(&state, "POST", "/api/photo-batch/discard", json!({ "batch_id": bid1 }));
    assert_eq!(disc["ok"], true, "丢弃失败: {disc}");
    assert!(!bdir1.exists(), "丢弃后暂存目录应删除");
    let photos_after_disc = call_q(&state, "GET", "/api/photos", &[("project", "后台上传项目"), ("month", "2026-12"), ("building", "1号楼")])["data"].as_array().map(|a| a.len()).unwrap_or(0);
    assert_eq!(photos_after_disc, 2);

    // 2) 继续剩余（pending）：暂存后不启动模拟中断 → 出现在 pending 列表 → mode=pending 一键继续传完并自动清理目录。
    let b2 = call(&state, "POST", "/api/photo-batch/begin", json!({
        "kind": "tenant", "project": "后台上传项目", "month": "2026-12", "tenant": "老食堂", "prefix": "承租照片"
    }))["data"]["batch_id"].as_str().unwrap().to_string();
    for i in 0..2 {
        let r = call(&state, "POST", "/api/photo-batch/add", json!({ "batch_id": b2, "name": format!("t{i}.png"), "data": b64(&png_bytes(20, 20, [(30 + i * 90) as u8, 50, 120])) }));
        assert_eq!(r["ok"], true);
    }
    let pend = call_q(&state, "GET", "/api/photo-batches/pending", &[]);
    assert!(pend["data"].as_array().unwrap().iter().any(|x| x["batch_id"] == b2.as_str() && x["pending"] == 2), "未启动的 pending 批次应出现在可继续列表: {pend}");

    let resume = call(&state, "POST", "/api/photo-batch/retry", json!({ "batch_id": b2, "mode": "pending" }));
    assert_eq!(resume["ok"], true);
    let fin_res = wait_task(&state, resume["data"]["task"].as_str().unwrap());
    assert_eq!(fin_res["state"], "done");
    assert_eq!(fin_res["result"]["saved"], 2, "继续剩余应把 2 张 pending 全部入库");
    let bdir2 = root.join("tmp").join("photo-batches").join(&b2);
    assert!(!bdir2.exists(), "全部成功后批次暂存目录应自动清理不留垃圾");

    // 3) 路径穿越与非法批次号全部拒绝
    for evil in ["..", "../../escape", "a/b", "a\\b", "..%2f.."] {
        let r1 = call_q(&state, "GET", "/api/photo-batch/detail", &[("batch", evil)]);
        assert_eq!(r1["ok"], false, "detail 应拒绝 {evil}");
        let r2 = call(&state, "POST", "/api/photo-batch/start", json!({ "batch_id": evil }));
        assert_eq!(r2["ok"], false, "start 应拒绝 {evil}");
        let r3 = call(&state, "POST", "/api/photo-batch/discard", json!({ "batch_id": evil }));
        assert_eq!(r3["ok"], false, "discard 应拒绝 {evil}");
    }
    assert!(!root.parent().unwrap().join("escape").exists());

    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn blobs_gc_registers_single_task_and_keeps_summary_phase() {
    let _serial = SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = data_dir("gc-single");
    let state = AppState::new(root.clone());
    let r = call(&state, "POST", "/api/blobs/gc", json!({ "task": "gc-dedup-test", "older_than_secs": 86400 }));
    assert_eq!(r["ok"], true, "{r}");
    let active = call_q(&state, "GET", "/api/tasks/active", &[]);
    let mine: Vec<&Value> = active["data"]["active"].as_array().unwrap().iter().filter(|t| {
        t["label"] == "清理未引用照片缓存"
    }).collect();
    assert!(mine.len() <= 1, "清理缓存不应重复登记多条活跃任务: {mine:?}");
    let snap = wait_task(&state, "gc-dedup-test");
    assert_eq!(snap["state"], "done");
    assert!(snap["phase"].as_str().unwrap_or("").contains("清理"), "phase 应保留清理汇总文案而非光秃秃已完成: {snap}");
    // 汇总文案写进 phase 时 kind 应为 gc
    assert_eq!(snap["kind"], "gc");
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn upload_cancel_keeps_remaining_resumable_and_concurrent_batch_is_held() {
    let _serial = SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = data_dir("cancel-resume");
    let state = AppState::new(root.clone());
    setup_project(&state, "取消续传项目", &["1号楼"], &[]);

    // 批次 A：40 张 700x520 噪点 JPEG（够跑几秒，确保能在处理中途取消）
    let ba = call(&state, "POST", "/api/photo-batch/begin", json!({
        "kind": "fire", "project": "取消续传项目", "month": "2026-12", "building": "1号楼", "prefix": "取消续传批次A"
    }));
    assert_eq!(ba["ok"], true, "{ba}");
    let bid_a = ba["data"]["batch_id"].as_str().unwrap().to_string();
    for i in 0..40u32 {
        let bytes = jpeg_noise_bytes(700, 520, i + 100);
        let r = call(&state, "POST", "/api/photo-batch/add", json!({ "batch_id": bid_a, "name": format!("c{i}.jpg"), "data": b64(&bytes) }));
        assert_eq!(r["ok"], true, "暂存 A 失败: {r}");
    }
    let sa = call(&state, "POST", "/api/photo-batch/start", json!({ "batch_id": bid_a, "task": "cancel-up-task" }));
    assert_eq!(sa["ok"], true, "{sa}");

    // 等批次 A 至少入库成功 1 张（确保已进行到中途），期间另起批次 B 应被拒绝但暂存保留
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let snap = call_q(&state, "GET", "/api/progress", &[("task", "cancel-up-task")]);
        let has_saved = snap["details"].as_array().map(|a| a.iter().any(|d| d.as_str().unwrap_or("").starts_with("✓"))).unwrap_or(false);
        if has_saved || snap["state"] != "running" { break; }
        assert!(Instant::now() < deadline, "等待批次 A 处理第一张超时: {snap}");
        std::thread::sleep(Duration::from_millis(25));
    }
    let bb = call(&state, "POST", "/api/photo-batch/begin", json!({
        "kind": "fire", "project": "取消续传项目", "month": "2026-12", "building": "1号楼", "prefix": "并发批次B"
    }));
    let bid_b = bb["data"]["batch_id"].as_str().unwrap().to_string();
    for i in 0..2 {
        let bytes = png_bytes(40, 40, [(60 + i * 90) as u8, 120, 200]);
        let r = call(&state, "POST", "/api/photo-batch/add", json!({ "batch_id": bid_b, "name": format!("b{i}.png"), "data": b64(&bytes) }));
        assert_eq!(r["ok"], true);
    }
    let sb = call(&state, "POST", "/api/photo-batch/start", json!({ "batch_id": bid_b }));
    assert_eq!(sb["ok"], false, "已有上传任务在跑时第二批启动应被拒绝");
    assert!(sb["error"].as_str().unwrap_or("").contains("已有照片上传任务"), "应明确提示已有上传任务: {sb}");

    // 取消批次 A
    let c = call(&state, "POST", "/api/progress/cancel", json!({ "task": "cancel-up-task" }));
    assert_eq!(c["ok"], true);
    let fin = wait_task(&state, "cancel-up-task");
    assert_eq!(fin["state"], "failed");
    assert_eq!(fin["cancelled"], true, "取消态应标记 cancelled: {fin}");
    assert_eq!(fin["phase"], "已停止", "用户主动取消阶段应显示已停止: {fin}");
    assert!(fin["error"].is_null(), "主动取消不是失败，error 应为空: {fin}");
    let saved_before = fin["result"]["saved"].as_u64().unwrap_or(0);
    let rem_before = fin["result"]["remaining_pending"].as_u64().unwrap_or(0);
    assert!(rem_before > 0, "取消后应保留未传剩余项: {fin}");
    assert!(saved_before + rem_before + fin["result"]["failed"].as_array().map(|a| a.len() as u64).unwrap_or(0) >= 40);
    let bdir_a = root.join("tmp").join("photo-batches").join(&bid_a);
    assert!(bdir_a.is_dir(), "取消后批次暂存目录必须保留供继续剩余");
    // 待继续列表同时含 A（剩余）与 B（被并发拒绝暂存保留）
    let pend = call_q(&state, "GET", "/api/photo-batches/pending", &[]);
    let plist = pend["data"].as_array().unwrap();
    assert!(plist.iter().any(|x| x["batch_id"] == bid_a.as_str() && x["pending"] == rem_before), "A 应在可继续列表: {pend}");
    assert!(plist.iter().any(|x| x["batch_id"] == bid_b.as_str() && x["pending"] == 2), "被并发拒绝的 B 批次必须保留在可继续列表: {pend}");

    // 继续剩余 A：全部 40 张最终入库且暂存目录自动清理
    let ra = call(&state, "POST", "/api/photo-batch/retry", json!({ "batch_id": bid_a, "mode": "pending" }));
    assert_eq!(ra["ok"], true, "{ra}");
    let fin_a2 = wait_task(&state, ra["data"]["task"].as_str().unwrap());
    assert_eq!(fin_a2["state"], "done", "{fin_a2}");
    assert_eq!(fin_a2["result"]["saved"].as_u64().unwrap_or(0), rem_before, "继续剩余应只补传剩余项，不重复已入库的");
    let photos_a = call_q(&state, "GET", "/api/photos", &[("project", "取消续传项目"), ("month", "2026-12"), ("building", "1号楼")]);
    assert_eq!(photos_a["data"].as_array().map(|a| a.len()).unwrap_or(0), 40, "40 张应全部入库且无重复");
    assert!(!bdir_a.exists(), "全部成功后 A 暂存目录应自动删除");

    // 继续批次 B：2 张入库
    let rb = call(&state, "POST", "/api/photo-batch/retry", json!({ "batch_id": bid_b, "mode": "pending" }));
    assert_eq!(rb["ok"], true);
    let fin_b = wait_task(&state, rb["data"]["task"].as_str().unwrap());
    assert_eq!(fin_b["state"], "done");
    assert_eq!(fin_b["result"]["saved"], 2);
    let photos_b = call_q(&state, "GET", "/api/photos", &[("project", "取消续传项目"), ("month", "2026-12"), ("building", "1号楼")]);
    assert_eq!(photos_b["data"].as_array().map(|a| a.len()).unwrap_or(0), 42);
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn upload_dedup_invalid_inputs_and_project_switch_keeps_target() {
    let _serial = SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = data_dir("dedup-switch");
    let state = AppState::new(root.clone());
    setup_project(&state, "上传项目A", &["1号楼"], &[]);
    setup_project(&state, "上传项目B", &["1号楼"], &[]);
    // 切回项目 A 创建批次
    assert_eq!(call_q(&state, "GET", "/api/project", &[("name", "上传项目A")])["ok"], true);
    let ba = call(&state, "POST", "/api/photo-batch/begin", json!({
        "kind": "fire", "project": "上传项目A", "month": "2026-12", "building": "1号楼", "prefix": "切项目防错位"
    }));
    let bid = ba["data"]["batch_id"].as_str().unwrap().to_string();

    // 批次创建后把当前项目切到 B（模拟后台上传期间用户切换项目）
    assert_eq!(call_q(&state, "GET", "/api/project", &[("name", "上传项目B")])["ok"], true);

    // 两张同内容不同名 + 一张不同内容
    let same = png_bytes(50, 50, [12, 200, 90]);
    let other = png_bytes(50, 50, [200, 30, 60]);
    for (n, b) in [("same1.png", &same), ("same2.png", &same), ("other.png", &other)] {
        let r = call(&state, "POST", "/api/photo-batch/add", json!({ "batch_id": bid, "name": n, "data": b64(b) }));
        assert_eq!(r["ok"], true, "add {n} 失败: {r}");
    }
    let st = call(&state, "POST", "/api/photo-batch/start", json!({ "batch_id": bid }));
    assert_eq!(st["ok"], true, "{st}");
    let fin = wait_task(&state, st["data"]["task"].as_str().unwrap());
    assert_eq!(fin["state"], "done");
    assert_eq!(fin["result"]["saved"], 2, "同内容两张只入库一张: {fin}");
    assert_eq!(fin["result"]["duplicates"], 1, "重复内容应计 1 张跳过: {fin}");

    // 照片必须落到发起时的项目 A，而不是中途切到的项目 B
    let pa = call_q(&state, "GET", "/api/photos", &[("project", "上传项目A"), ("month", "2026-12"), ("building", "1号楼")]);
    let pb = call_q(&state, "GET", "/api/photos", &[("project", "上传项目B"), ("month", "2026-12"), ("building", "1号楼")]);
    assert_eq!(pa["data"].as_array().map(|a| a.len()).unwrap_or(0), 2, "应传到发起时固定的项目 A 目录");
    assert_eq!(pb["data"].as_array().map(|a| a.len()).unwrap_or(0), 0, "绝不能因中途切项目传到项目 B");

    // 已开始过的批次不能再追加
    let extra = call(&state, "POST", "/api/photo-batch/add", json!({ "batch_id": bid, "name": "late.png", "data": b64(&same) }));
    assert_eq!(extra["ok"], false, "已 start 批次不应再接受追加");

    // 非法文件名 / 空数据 / 超大文件 / 不存在的批次号
    let b2 = call(&state, "POST", "/api/photo-batch/begin", json!({
        "kind": "fire", "project": "上传项目A", "month": "2026-12", "building": "1号楼", "prefix": "非法输入测试"
    }));
    let bid2 = b2["data"]["batch_id"].as_str().unwrap().to_string();
    for bad in ["../evil.jpg", "a/b.jpg", "evil.txt", "evil.exe", ".hidden.jpg", ""] {
        let r = call(&state, "POST", "/api/photo-batch/add", json!({ "batch_id": bid2, "name": bad, "data": b64(&same) }));
        assert_eq!(r["ok"], false, "非法文件名应被拒绝: {bad} => {r}");
    }
    let empty = call(&state, "POST", "/api/photo-batch/add", json!({ "batch_id": bid2, "name": "empty.png", "data": "" }));
    assert_eq!(empty["ok"], false, "空内容应被拒绝: {empty}");
    let big = vec![7u8; 65 * 1024 * 1024];
    let too_big = call(&state, "POST", "/api/photo-batch/add", json!({ "batch_id": bid2, "name": "big.png", "data": b64(&big) }));
    assert_eq!(too_big["ok"], false, "超大文件应被拒绝: {too_big}");
    drop(big);
    for (path, body) in [
        ("/api/photo-batch/start", json!({ "batch_id": "no-such-batch" })),
        ("/api/photo-batch/retry", json!({ "batch_id": "no-such-batch" })),
        ("/api/photo-batch/discard", json!({ "batch_id": "no-such-batch" })),
        ("/api/photo-batch/add", json!({ "batch_id": "no-such-batch", "name": "x.png", "data": b64(&same) })),
    ] {
        let r = call(&state, "POST", path, body);
        assert_eq!(r["ok"], false, "不存在的批次应返回明确错误: {path} => {r}");
    }
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn export_cancel_cleans_partial_file_and_validation_rejects_bad_args() {
    let _serial = SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = data_dir("export-cancel");
    let state = AppState::new(root.clone());
    setup_project(&state, "导出取消项目", &["1号楼"], &[]);
    assert_eq!(call(&state, "POST", "/api/record/save", json!({
        "project": "导出取消项目", "month": "2026-12", "building": "1号楼",
        "record": { "日期": "2026-12-26", "状态": "正常", "系统": [{ "名称": "消火栓系统", "异常": [] }] }
    }))["ok"], true);
    for i in 0..30u32 {
        let bytes = jpeg_noise_bytes(600, 450, i + 200);
        let r = call(&state, "POST", "/api/photo/upload", json!({
            "project": "导出取消项目", "month": "2026-12", "building": "1号楼",
            "files": [{ "name": format!("e{i}.jpg"), "data": b64(&bytes) }]
        }));
        assert_eq!(r["ok"], true);
    }

    // 启动照片包导出后立刻取消：不能留下半成品 zip，且任务标记为已停止而非红错。
    let st = call(&state, "POST", "/api/tasks/export", json!({
        "export_kind": "photos", "project": "导出取消项目", "month": "2026-12", "kind": "all"
    }));
    assert_eq!(st["ok"], true, "{st}");
    let tid = st["data"]["task"].as_str().unwrap().to_string();
    let c = call(&state, "POST", "/api/progress/cancel", json!({ "task": tid }));
    assert_eq!(c["ok"], true);
    let fin = wait_task(&state, &tid);
    if fin["state"] != "done" {
        assert_eq!(fin["cancelled"], true, "取消后应标记 cancelled: {fin}");
        assert!(fin["error"].is_null(), "主动取消不应带失败红错: {fin}");
    }
    let outputs = root.parent().unwrap().join("outputs");
    if outputs.is_dir() {
        let leftovers: Vec<String> = std::fs::read_dir(&outputs).unwrap().flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".zip") || n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "取消/停止后不得残留半成品文件: {leftovers:?}");
    }

    // 各类非法导出参数必须给出明确错误且不崩。
    let bad_kind = call(&state, "POST", "/api/tasks/export", json!({ "export_kind": "bogus" }));
    assert_eq!(bad_kind["ok"], false, "不支持的导出类型应拒绝: {bad_kind}");
    let bad_proj = call(&state, "POST", "/api/tasks/export", json!({ "export_kind": "fire-word", "project": "不存在的项目", "month": "2026-12" }));
    assert_eq!(bad_proj["ok"], false, "不存在的项目应拒绝: {bad_proj}");
    assert!(bad_proj["error"].as_str().unwrap_or("").contains("项目不存在"), "{bad_proj}");
    let bad_ids = call(&state, "POST", "/api/tasks/export", json!({ "export_kind": "ledger-xlsx", "project": "导出取消项目", "ids": [] }));
    assert_eq!(bad_ids["ok"], false, "空 ids 应拒绝: {bad_ids}");
    let bad_retry = call(&state, "POST", "/api/tasks/retry", json!({ "task": "no-such-task" }));
    assert_eq!(bad_retry["ok"], false, "重试不存在的任务应给出明确错误: {bad_retry}");
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn shutting_down_rejects_new_tasks_and_restart_requires_pending_flag() {
    let _serial = SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = data_dir("shutdown-guard");
    let state = AppState::new(root.clone());
    setup_project(&state, "收尾保护项目", &["1号楼"], &[]);

    state.shutting_down.store(true, std::sync::atomic::Ordering::SeqCst);
    let r_exp = call(&state, "POST", "/api/tasks/export", json!({ "export_kind": "backup", "name": "x.zip" }));
    assert_eq!(r_exp["ok"], false, "收尾期间应拒绝启动新导出/备份: {r_exp}");
    assert!(r_exp["error"].as_str().unwrap_or("").contains("收尾退出"), "{r_exp}");
    let r_up = call(&state, "POST", "/api/photo-batch/begin", json!({
        "kind": "fire", "project": "收尾保护项目", "month": "2026-12", "building": "1号楼"
    }));
    assert_eq!(r_up["ok"], false, "收尾期间应拒绝新上传批次: {r_up}");
    let r_apply = call(&state, "POST", "/api/update/apply", json!({}));
    assert_eq!(r_apply["ok"], false, "收尾期间应拒绝更新操作: {r_apply}");
    state.shutting_down.store(false, std::sync::atomic::Ordering::SeqCst);

    // 没有已安装好的待重启版本时，立即重启接口应给出明确拒绝。
    let r_now = call(&state, "POST", "/api/update/restart-now", json!({}));
    assert_eq!(r_now["ok"], false, "无待重启版本时应拒绝重启: {r_now}");
    assert!(r_now["error"].as_str().unwrap_or("").contains("没有已安装好"), "{r_now}");
    // ack 全部在无任务时安全返回 ok。
    assert_eq!(call(&state, "POST", "/api/tasks/ack", json!({ "all": true }))["ok"], true);
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

