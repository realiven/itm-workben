//! 后端审计确认 bug 的确定性回归测试（P0 数据安全 / 并发任务与批次 / 内存与协议体 / 视频契约闭环）。
//!
//! 运行纪律：
//! - 不启动窗口、不联网、不碰真实数据目录（全部临时目录在 `target/test-tmp/`）。
//! - 因 `itm_view::active_project` 是进程级静态变量，本文件全部测试用同一把 `TEST_LOCK` 串行执行。
//! - 只用 `python scripts/dev_test.py -p itm-webui --test audit_backend_regression_test` 运行。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use itm_webui::tasks::{TaskRegistry, TaskState};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

static SEQ: AtomicUsize = AtomicUsize::new(1);
static TEST_LOCK: Mutex<()> = Mutex::new(());

fn fresh_data_dir(tag: &str) -> (PathBuf, PathBuf) {
    unsafe { std::env::set_var("ITM_NO_AUTODISCOVER", "1"); }
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let app_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp")
        .join(format!("audit-be-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&app_root);
    let data = app_root.join("data");
    std::fs::create_dir_all(data.join("import")).unwrap();
    (app_root, data)
}

fn call_full(state: &AppState, method: &str, path: &str, query: &[(&str, &str)], body: Value, raw: Vec<u8>) -> Value {
    let q: HashMap<String, String> = query.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let req = Request { method: method.into(), path: path.into(), query: q, body, raw_body: raw };
    let resp: Response = state.dispatch(&req).unwrap_or_else(|| panic!("API 路由不存在: {path}"));
    serde_json::from_slice(&resp.body).unwrap_or_else(|_| json!({ "ok": false, "status": resp.status, "raw": String::from_utf8_lossy(&resp.body).to_string() }))
}

fn call(state: &AppState, method: &str, path: &str, body: Value) -> Value {
    call_full(state, method, path, &[], body, Vec::new())
}

fn get_q(state: &AppState, path: &str, query: &[(&str, &str)]) -> Value {
    call_full(state, "GET", path, query, Value::Null, Vec::new())
}

fn b64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let b0 = c[0] as u32;
        let b1 = if c.len() > 1 { c[1] as u32 } else { 0 };
        let b2 = if c.len() > 2 { c[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if c.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if c.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn jpeg_bytes(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb(rgb));
    let mut c = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img).write_to(&mut c, image::ImageFormat::Jpeg).unwrap();
    c.into_inner()
}

fn jpeg_noise_bytes(w: u32, h: u32, seed: u32) -> Vec<u8> {
    let mut img = image::RgbImage::new(w, h);
    let mut s = seed.wrapping_mul(2654435761) | 1;
    for px in img.pixels_mut() {
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        px.0 = [s as u8, (s >> 8) as u8, (s >> 16) as u8];
    }
    let mut c = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img).write_to(&mut c, image::ImageFormat::Jpeg).unwrap();
    c.into_inner()
}

fn mp4_bytes(seed: u8, len: usize) -> Vec<u8> {
    let mut v: Vec<u8> = (0..len).map(|i| ((i * 31 + seed as usize * 17) % 251) as u8).collect();
    if v.len() >= 12 {
        v[4..8].copy_from_slice(b"ftyp");
        v[8..12].copy_from_slice(b"isom");
    }
    v
}

fn setup_project(state: &AppState, name: &str, buildings: &[&str]) -> String {
    let c = call(state, "POST", "/api/project/create", json!({ "name": name }));
    assert_eq!(c["ok"], true, "创建项目失败: {c}");
    let pkey = c["data"].as_str().unwrap().to_string();
    for b in buildings {
        let r = call(state, "POST", "/api/building/save", json!({ "project": name, "name": b, "systems": ["消火栓系统"] }));
        assert_eq!(r["ok"], true, "添加楼栋失败: {r}");
    }
    let g = get_q(state, "/api/project", &[("name", name)]);
    assert_eq!(g["ok"], true, "切换项目失败: {g}");
    pkey
}

fn wait_task_done(state: &AppState, task_id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let snap = get_q(state, "/api/progress", &[("task", task_id)]);
        let st = snap["state"].as_str().unwrap_or("");
        if st != "running" && st != "idle" && !st.is_empty() {
            return snap;
        }
        assert!(Instant::now() < deadline, "任务超时未结束 {task_id}: {snap}");
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn upload_video_batch(state: &AppState, project: &str, date: &str, files: &[(String, Vec<u8>)]) -> (String, String) {
    let spec: Vec<Value> = files.iter().map(|(n, b)| json!({ "name": n, "size": b.len() })).collect();
    let b = call(state, "POST", "/api/daily/video/begin", json!({ "project": project, "date": date, "files": spec }));
    assert_eq!(b["ok"], true, "视频 begin 失败: {b}");
    let bid = b["data"]["batch_id"].as_str().unwrap().to_string();
    for (i, (_n, bytes)) in files.iter().enumerate() {
        let seq = (i + 1) as u64;
        let mut off = 0usize;
        while off < bytes.len() {
            let end = (off + 8 * 1024 * 1024).min(bytes.len());
            let seq_s = seq.to_string();
            let off_s = off.to_string();
            let q = [
                ("batch", bid.as_str()),
                ("seq", seq_s.as_str()),
                ("offset", off_s.as_str()),
            ];
            let r = call_full(state, "POST", "/api/daily/video/chunk", &q, Value::Null, bytes[off..end].to_vec());
            assert_eq!(r["ok"], true, "视频 chunk 失败: {r}");
            off = end;
        }
    }
    (bid.clone(), bid)
}

fn daily_local_dir(data_dir: &Path, pkey: &str, date: &str) -> PathBuf {
    data_dir.join("photos").join(pkey).join(&date[..7]).join(format!("daily-{date}"))
}

fn count_videos(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .map(|rd| rd.flatten().filter(|e| e.path().is_file() && itm_sync::photosync::is_video_filename(&e.file_name().to_string_lossy())).count())
        .unwrap_or(0)
}

// ==================== 1. P0-1 锁外切项目不污染另一项目写库/删除 ====================

#[test]
fn p0_1_video_begin_and_tasks_retry_lock_do_not_cross_project_writes() {
    let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_app, data_dir) = fresh_data_dir("p01");
    let state = Arc::new(AppState::new(data_dir.clone()));
    let key_a = setup_project(&state, "审计项目Alpha", &["同名测试楼"]);
    let key_b = setup_project(&state, "审计项目Beta", &["同名测试楼"]);
    assert_ne!(key_a, key_b);

    // 预先准备项目 B 的一条真实关联任务，让 tasks/retry 的 photo_link 分支在压测中反复执行。
    let j_b = jpeg_bytes(20, 30, [11, 22, 33]);
    let up_b = call(&state, "POST", "/api/daily/photo/upload", json!({
        "project": "审计项目Beta", "date": "2026-12-20",
        "files": [{"name": "b_src.jpg", "data": b64(&j_b)}],
    }));
    assert_eq!(up_b["data"]["saved"], 1, "B 每日照片上传成功: {up_b}");
    let rel_b = format!("{key_b}/2026-12/daily-2026-12-20/{}", up_b["data"]["names"][0].as_str().unwrap());
    let hash_b = up_b["data"]["saved_items"][0]["hash"].as_str().unwrap().to_string();
    let lk = call(&state, "POST", "/api/daily/link", json!({
        "project": "审计项目Beta", "target_kind": "fire", "month": "2026-12", "building": "同名测试楼",
        "date": "2026-12-20", "items": [{"rel": rel_b, "hash": hash_b}], "task": "link-seed-task",
    }));
    assert_eq!(lk["ok"], true, "关联启动成功: {lk}");
    let _ = wait_task_done(&state, "link-seed-task");

    // 项目 B 的 2026-11 基线记录（用于检测是否被 A 的 record_delete 跨项目误删）。
    let rb_init = call(&state, "POST", "/api/record/save", json!({
        "project": "审计项目Beta", "month": "2026-11", "building": "同名测试楼",
        "record": {"日期": "2026-11-05", "处理情况": "B的11月记录绝不能被动", "系统": [], "补测日期": []},
    }));
    assert_eq!(rb_init["ok"], true, "B 基线记录保存成功: {rb_init}");

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut handles = Vec::new();
    for (tid, proj) in [(1u32, "审计项目Beta"), (2u32, "审计项目Alpha"), (3u32, "审计项目Beta")] {
        let st = state.clone();
        let stop_c = stop.clone();
        let proj = proj.to_string();
        handles.push(std::thread::spawn(move || {
            let mut n = 0usize;
            while !stop_c.load(Ordering::SeqCst) && n < 120 {
                n += 1;
                if tid == 3 {
                    // tasks/retry 的 photo_link 分支（锁外分发入口）
                    let _ = call(&st, "POST", "/api/tasks/retry", json!({ "task": "link-seed-task" }));
                } else {
                    // /api/daily/video/begin（锁外分发入口，内部 ensure_project 切全局 ds）
                    let _ = call(&st, "POST", "/api/daily/video/begin", json!({
                        "project": proj, "date": "2026-12-20",
                        "files": [{"name": format!("stress-{tid}-{n}.mp4"), "size": 1024}],
                    }));
                }
            }
        }));
    }

    // 主线程在压测交叉期间反复对项目 A 写/删 2026-11 记录，每一步都必须成功且只落 A。
    for i in 0..30u32 {
        let rs = call(&state, "POST", "/api/record/save", json!({
            "project": "审计项目Alpha", "month": "2026-11", "building": "同名测试楼",
            "record": {"日期": "2026-11-06", "处理情况": format!("A迭代记录-{i}"), "系统": [], "补测日期": []},
        }));
        assert_eq!(rs["ok"], true, "压测中 A record_save 应成功: {rs}");
        if i % 2 == 1 {
            let rd = call(&state, "POST", "/api/record/delete", json!({
                "project": "审计项目Alpha", "month": "2026-11", "building": "同名测试楼",
            }));
            assert_eq!(rd["ok"], true, "压测中 A record_delete 应成功: {rd}");
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    // 收尾：让 A 的 2026-11 记录处于已删除状态，检验 B 的 2026-11 原封不动。
    let _ = call(&state, "POST", "/api/record/save", json!({
        "project": "审计项目Alpha", "month": "2026-11", "building": "同名测试楼",
        "record": {"日期": "2026-11-06", "处理情况": "A最后待删记录", "系统": [], "补测日期": []},
    }));
    let rd_final = call(&state, "POST", "/api/record/delete", json!({
        "project": "审计项目Alpha", "month": "2026-11", "building": "同名测试楼",
    }));
    assert_eq!(rd_final["ok"], true);
    stop.store(true, Ordering::SeqCst);
    for h in handles { h.join().unwrap(); }

    // 直接查数据库投影确认归属：A 的 11 月记录已删干净、B 的 11 月记录完整保留且没有任何 A 的记录串进 B。
    let store = itm_store::Store::open(&data_dir.join("itm.db")).unwrap();
    let rows = store.all_inspections_extra_refs().unwrap();
    let a_nov: Vec<_> = rows.iter().filter(|r| r.project_id == key_a && r.entry.month == "2026-11").collect();
    assert!(a_nov.is_empty(), "A 的 2026-11 记录应已全部删除，实际仍在: {a_nov:?}");
    let b_nov: Vec<_> = rows.iter().filter(|r| r.project_id == key_b && r.entry.month == "2026-11").collect();
    assert_eq!(b_nov.len(), 1, "B 的 2026-11 记录必须恰好 1 条不被跨项目误删: {b_nov:?}");
    assert_eq!(b_nov[0].entry.handling, "B的11月记录绝不能被动");
    for r in &rows {
        assert!(!r.entry.handling.starts_with("A迭代记录"), "任何 A 的记录都不应残留/串库: {r:?}");
        assert!(!r.entry.handling.starts_with('A'), "B 库中绝不能混入 A 的记录: {r:?}");
        if r.project_id == key_b {
            assert_eq!(r.entry.project, "审计项目Beta", "B 的 project_id 下记录的 project 字段必须属于 B");
        }
        if r.project_id == key_a {
            assert_eq!(r.entry.project, "审计项目Alpha", "A 的 project_id 下记录的 project 字段必须属于 A");
        }
    }
}

// ==================== 2. P0-3 恢复期间拒绝新任务、取消并等待运行任务后换库 ====================

#[test]
fn p0_3_restore_blocks_new_tasks_and_drains_running_upload_safely() {
    let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (app_root, data_dir) = fresh_data_dir("p03");
    let state = AppState::new(data_dir.clone());
    let proj = "恢复安全测试项目";
    setup_project(&state, proj, &["1号楼"]);

    // 先建好批次并暂存 1 张图（供恢复标志置位时验证 start/add/retry 拒绝）。
    let pb = call(&state, "POST", "/api/photo-batch/begin", json!({
        "kind": "fire", "project": proj, "month": "2026-12", "building": "1号楼",
    }));
    let bid_photo = pb["data"]["batch_id"].as_str().unwrap().to_string();
    let j = jpeg_bytes(20, 30, [50, 60, 70]);
    let add0 = call(&state, "POST", "/api/photo-batch/add", json!({
        "batch_id": bid_photo, "name": "a.jpg", "data": b64(&j),
    }));
    assert_eq!(add0["ok"], true);

    // 1) 模拟恢复窗口：restoring=true 时所有后台启动/暂存追加/retry 入口一律拒绝。
    state.restoring.store(true, Ordering::SeqCst);
    let denied_paths = [
        ("/api/photo-batch/start", json!({"batch_id": bid_photo})),
        ("/api/photo-batch/retry", json!({"batch_id": bid_photo, "mode": "pending"})),
        ("/api/video-batch/retry", json!({"batch_id": "no-such-video-batch"})),
        ("/api/daily/video/start", json!({"batch_id": "no-such-video-batch"})),
        ("/api/tasks/retry", json!({"task": "some-old-task"})),
        ("/api/tasks/export", json!({"export_kind": "backup"})),
        ("/api/daily/link", json!({"project": proj, "items": [{"rel": "a/b.jpg"}]})),
        ("/api/blobs/gc", json!({"older_than_secs": 86400})),
        ("/api/daily/video/begin", json!({"project": proj, "date": "2026-12-20", "files": [{"name": "v.mp4", "size": 100}]})),
    ];
    for (p, body) in denied_paths {
        let r = call(&state, "POST", p, body);
        assert_eq!(r["ok"], false, "恢复期间 {p} 必须拒绝: {r}");
        assert!(r["error"].as_str().unwrap_or("").contains("正在恢复备份"), "{p} 错误文案应说明正在恢复备份: {r}");
    }
    let add_during = call(&state, "POST", "/api/photo-batch/add", json!({
        "batch_id": bid_photo, "name": "b.jpg", "data": b64(&j),
    }));
    assert_eq!(add_during["ok"], false, "恢复期间批次追加必须拒绝");
    let add_staged_during = call(&state, "POST", "/api/photo-batch/add-staged", json!({
        "batch_id": bid_photo, "staged_batch": "nosuch", "staged_id": "0001", "name": "c.jpg",
    }));
    assert_eq!(add_staged_during["ok"], false, "恢复期间 add-staged 必须拒绝");
    let disc_during = call(&state, "POST", "/api/photo-batch/discard", json!({ "batch_id": bid_photo }));
    assert_eq!(disc_during["ok"], false, "恢复期间 discard 必须拒绝以防目录被删后批次状态混乱");

    // 批次项数未被恢复期间的追加改变。
    let det = get_q(&state, "/api/photo-batch/detail", &[("batch", &bid_photo)]);
    assert_eq!(det["data"]["summary"]["total"], 1, "被拒绝的追加不得改动批次项数: {det}");

    // 2) 清除模拟标志后接口恢复可用；接着做真实 restore 并在后台上传正在跑时触发。
    state.restoring.store(false, Ordering::SeqCst);
    let add_after = call(&state, "POST", "/api/photo-batch/add", json!({
        "batch_id": bid_photo, "name": "b.jpg", "data": b64(&j),
    }));
    assert_eq!(add_after["ok"], true, "恢复结束后暂存追加应自动恢复可用: {add_after}");

    // 生成干净备份 zip（存到 data 外的同级 backups 目录）。
    let backups_dir = app_root.join("backups");
    std::fs::create_dir_all(&backups_dir).unwrap();
    let bk = call(&state, "POST", "/api/backup/save-to", json!({
        "dir": backups_dir.to_string_lossy(), "name": "before-restore.zip",
    }));
    assert_eq!(bk["ok"], true, "生成备份失败: {bk}");
    let zip_bytes = std::fs::read(backups_dir.join("before-restore.zip")).unwrap();

    // 启动一个真实后台照片批次（30 张 800x600 噪点 JPEG，够跑几百毫秒）。
    let pb2 = call(&state, "POST", "/api/photo-batch/begin", json!({
        "kind": "fire", "project": proj, "month": "2026-12", "building": "1号楼",
    }))["data"]["batch_id"].as_str().unwrap().to_string();
    for i in 0..30u32 {
        let jb = jpeg_noise_bytes(800, 600, 1000 + i);
        let r = call(&state, "POST", "/api/photo-batch/add", json!({
            "batch_id": pb2, "name": format!("slow{i:02}.jpg"), "data": b64(&jb),
        }));
        assert_eq!(r["ok"], true);
    }
    let st_up = call(&state, "POST", "/api/photo-batch/start", json!({
        "batch_id": pb2, "task": "restore-drain-upload-task",
    }));
    assert_eq!(st_up["ok"], true, "启动后台上传失败: {st_up}");

    // 立即执行真实恢复：必须先取消并等待该上传停止，再关库换目录，最终返回成功。
    let rest = call_full(&state, "POST", "/api/restore", &[], Value::Null, zip_bytes);
    assert_eq!(rest["ok"], true, "带运行中上传的恢复应取消任务并顺利完成: {rest}");
    assert!(!state.restoring.load(Ordering::SeqCst), "恢复结束后 restoring 标志必须由 RAII 自动复位");
    assert!(!state.tasks.is_background_paused(), "恢复结束后后台任务登记封锁必须自动解除");
    assert_eq!(state.tasks.active_count(), 0, "恢复换库前必须等所有后台任务线程退出（active_count=0）");
    let up_snap = state.tasks.snapshot("restore-drain-upload-task").expect("上传任务记录仍存在");
    assert_ne!(up_snap.state, TaskState::Running, "被恢复取消的上传不得还在运行: {:?}", up_snap.phase);
    if up_snap.cancelled {
        assert_eq!(up_snap.phase, "已停止", "被取消任务阶段应如实为已停止: {up_snap:?}");
    }

    // 恢复完成后数据库与照片上传完全正常（没有带着半截库或脏锁留下）。
    let up_ok = call(&state, "POST", "/api/daily/photo/upload", json!({
        "project": proj, "date": "2026-12-21",
        "files": [{"name": "after-restore.jpg", "data": b64(&j)}],
    }));
    assert_eq!(up_ok["ok"], true, "恢复后上传接口正常: {up_ok}");
    assert_eq!(up_ok["data"]["saved"], 1, "恢复后新照片真实落盘成功: {up_ok}");

    let _ = std::fs::remove_dir_all(&app_root);
}

// ==================== 3. P0-4 剪贴板暂存照片失败保留、成功/重复删除 ====================

#[test]
fn p0_4_staged_clipboard_kept_on_failed_removed_on_added_and_duplicate() {
    let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_app, data_dir) = fresh_data_dir("p04");
    let state = AppState::new(data_dir.clone());
    let proj = "剪贴板暂存测试项目";
    setup_project(&state, proj, &["1号楼"]);
    let date = "2026-12-22";

    let j1 = jpeg_bytes(40, 60, [200, 10, 10]);
    let j2 = jpeg_bytes(40, 60, [10, 200, 10]);
    let prepared = itm_webui::clipboard::stage_candidates(
        &data_dir,
        vec![
            ("p1.jpg".to_string(), itm_webui::clipboard::CandidateSourceKind::Bytes(j1.clone())),
            ("p1_dup.jpg".to_string(), itm_webui::clipboard::CandidateSourceKind::Bytes(j1.clone())),
            ("p2.jpg".to_string(), itm_webui::clipboard::CandidateSourceKind::Bytes(j2.clone())),
        ],
        0,
        Vec::new(),
    )
    .unwrap();
    assert_eq!(prepared.items.len(), 3);
    let sb = &prepared.batch_id;

    // 1) 第 1 张正常新增 Added → 暂存被删
    let r1 = call(&state, "POST", "/api/daily/photo/upload", json!({
        "project": proj, "date": date, "staged_batch": sb, "staged_id": "0001", "staged_name": "p1.jpg",
    }));
    assert_eq!(r1["data"]["saved"], 1, "第 1 张应新增成功: {r1}");
    assert!(itm_webui::clipboard::read_staged_photo(&data_dir, sb, "0001").is_err(), "Added 后暂存文件应删除");

    // 2) 第 2 张同内容重复 Duplicate → 暂存也正常删
    let r2 = call(&state, "POST", "/api/daily/photo/upload", json!({
        "project": proj, "date": date, "staged_batch": sb, "staged_id": "0002", "staged_name": "p1_dup.jpg",
    }));
    assert_eq!(r2["data"]["duplicates"], 1, "第 2 张应判重复: {r2}");
    assert!(itm_webui::clipboard::read_staged_photo(&data_dir, sb, "0002").is_err(), "Duplicate 后暂存文件应删除");

    // 3) 第 3 张注入数据库不可用（ds.store=None）→ 入库 Failed：暂存文件必须原封不动保留，且目标目录不写新文件！
    let ddir = daily_local_dir(&data_dir, &state.ds.lock().unwrap().project_key, date);
    let files_before = std::fs::read_dir(&ddir).map(|rd| rd.count()).unwrap_or(0);
    state.ds.lock().unwrap().store = None;
    let r3 = call(&state, "POST", "/api/daily/photo/upload", json!({
        "project": proj, "date": date, "staged_batch": sb, "staged_id": "0003", "staged_name": "p2.jpg",
    }));
    assert_eq!(r3["data"]["saved"], 0, "store=None 绝不能报 saved: {r3}");
    assert_eq!(r3["data"]["failed"].as_array().map(|a| a.len()).unwrap_or(0), 1, "store=None 必须进 failed: {r3}");
    let staged3 = itm_webui::clipboard::read_staged_photo(&data_dir, sb, "0003");
    assert!(staged3.is_ok(), "入库失败后暂存文件必须保留在磁盘（截图唯一副本不丢）: {staged3:?}");
    assert_eq!(staged3.unwrap().1, j2, "保留的暂存字节与原图一致");
    let files_after = std::fs::read_dir(&ddir).map(|rd| rd.count()).unwrap_or(0);
    assert_eq!(files_after, files_before, "失败项绝不能往目标目录写入新照片文件");

    // 4) 同步实测接口 /api/photo/upload 同样保留失败暂存
    let prep2 = itm_webui::clipboard::stage_candidates(
        &data_dir,
        vec![("fire.jpg".to_string(), itm_webui::clipboard::CandidateSourceKind::Bytes(jpeg_bytes(30, 40, [9, 99, 199])))],
        0,
        Vec::new(),
    ).unwrap();
    let rf = call(&state, "POST", "/api/photo/upload", json!({
        "project": proj, "month": "2026-12", "building": "1号楼",
        "staged_batch": prep2.batch_id, "staged_id": "0001", "staged_name": "fire.jpg",
    }));
    assert_eq!(rf["data"]["saved"], 0);
    assert_eq!(rf["data"]["failed"].as_array().map(|a| a.len()).unwrap_or(0), 1);
    assert!(itm_webui::clipboard::read_staged_photo(&data_dir, &prep2.batch_id, "0001").is_ok(),
        "/api/photo/upload 失败时也必须保留剪贴板暂存文件");
}

// ==================== 4. P0-5 索引写失败时删除报错、文件字节仍在、无墓碑 ====================

#[test]
fn p0_5_delete_photo_index_save_failure_keeps_file_and_no_tombstone() {
    let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_app, data_dir) = fresh_data_dir("p05");
    let state = AppState::new(data_dir.clone());
    let proj = "删除一致性测试项目";
    let pkey = setup_project(&state, proj, &["1号楼"]);
    let date = "2026-12-23";

    let j = jpeg_bytes(32, 48, [10, 20, 200]);
    let up = call(&state, "POST", "/api/daily/photo/upload", json!({
        "project": proj, "date": date, "files": [{"name": "keepme.jpg", "data": b64(&j)}],
    }));
    assert_eq!(up["data"]["saved"], 1, "上传成功: {up}");
    let name = up["data"]["names"][0].as_str().unwrap().to_string();
    let hash = up["data"]["saved_items"][0]["hash"].as_str().unwrap().to_string();
    let ddir = daily_local_dir(&data_dir, &pkey, date);
    let orig_bytes = std::fs::read(ddir.join(&name)).unwrap();

    // 故障注入：把目标索引文件 `.photo-index.json` 换成非空目录，使唯一 tmp 也好、固定 tmp 也好 rename 必失败！
    let idx_path = ddir.join(".photo-index.json");
    let orig_index_bytes = std::fs::read(&idx_path).ok();
    if idx_path.exists() {
        std::fs::remove_file(&idx_path).unwrap();
    }
    std::fs::create_dir_all(&idx_path).unwrap();
    std::fs::write(idx_path.join("non-empty-marker"), b"block-rename").unwrap();

    let del = call(&state, "POST", "/api/daily/photo/delete", json!({
        "project": proj, "date": date, "filename": name,
    }));
    assert_eq!(del["ok"], false, "索引保存失败时删除接口必须如实返回失败: {del}");
    assert_eq!(del["data"]["deleted"], 0, "索引失败时 deleted 必须为 0: {del}");

    // 清理注入目录并恢复索引文件字节以便核对索引未丢项。
    std::fs::remove_dir_all(&idx_path).unwrap();
    if let Some(ob) = orig_index_bytes {
        std::fs::write(&idx_path, ob).unwrap();
    }

    assert_eq!(std::fs::read(ddir.join(&name)).unwrap(), orig_bytes, "索引写失败时磁盘原照片字节必须仍在且逐字节一致");
    {
        let ds = state.ds.lock().unwrap();
        let tombs = ds.store.as_ref().unwrap().photo_tombstones_with_path().unwrap();
        assert!(!tombs.iter().any(|(_, h)| h == &hash), "文件未删成时绝不能残留误写的删除墓碑!");
    }
    assert!(itm_webui::photo_store::hashes_in(&ddir).get(&name).is_some(), "索引里该项映射应仍存在");

    // 恢复正常后再次删除应成功且写墓碑。
    let del_ok = call(&state, "POST", "/api/daily/photo/delete", json!({
        "project": proj, "date": date, "filename": name,
    }));
    assert_eq!(del_ok["ok"], true, "排除故障后正常删除成功: {del_ok}");
    assert!(!ddir.join(&name).exists());
}

// ==================== 5. P1-7 任务并发原子性、begin 不顶号、照片/视频批次互斥 ====================

#[test]
fn p1_7_spawn_atomicity_begin_no_topple_and_photo_video_mutex() {
    let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // A. 并发 spawn_as 同 id：16 线程同时抢同 id，只有 1 个 Running 成功，旧句柄可控可取消。
    {
        let reg = TaskRegistry::new();
        let barrier = Arc::new(Barrier::new(16));
        let mut ths = Vec::new();
        for i in 0..16u32 {
            let reg_c = reg.clone();
            let bar = barrier.clone();
            ths.push(std::thread::spawn(move || {
                bar.wait();
                reg_c.spawn_as(Some("contended-same-id"), "并发同号任务", "general", json!({"i": i}), |h| {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !h.is_cancelled() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Ok(Value::Null)
                })
            }));
        }
        let mut oks = Vec::new();
        let mut errs = 0usize;
        for t in ths {
            match t.join().unwrap() {
                Ok(h) => oks.push(h),
                Err(_) => errs += 1,
            }
        }
        assert_eq!(oks.len(), 1, "同 id 并发 spawn_as 只能成功 1 个");
        assert_eq!(errs, 15);
        let winner = &oks[0];
        assert_eq!(winner.id(), "contended-same-id");
        assert!(reg.is_running("contended-same-id"));
        assert!(reg.cancel("contended-same-id"), "通过注册表取消运行中的胜出的任务必须可控");
        let deadline = Instant::now() + Duration::from_secs(5);
        while reg.is_running("contended-same-id") {
            assert!(Instant::now() < deadline, "取消后任务应及时停止");
            std::thread::sleep(Duration::from_millis(10));
        }
        let deadline2 = Instant::now() + Duration::from_secs(5);
        while reg.active_count() != 0 {
            assert!(Instant::now() < deadline2, "任务线程退出后 active_count 归零");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    // B. 并发容量上限（12）原子不突破 + begin_typed 不顶掉运行中同号。
    {
        let reg = TaskRegistry::new();
        let mut handles = Vec::new();
        for _ in 0..12 {
            let h = reg.spawn_as(None, "占坑长任务", "general", json!({}), |h| {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !h.is_cancelled() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(Value::Null)
            });
            match h {
                Ok(h) => handles.push(h),
                Err(e) => panic!("前 12 个任务应成功: {e}"),
            }
        }
        let thirteenth = reg.spawn_as(None, "第13个任务", "general", json!({}), |_h| Ok(Value::Null));
        assert!(thirteenth.is_err(), "第 13 个并发任务必须被容量上限拒绝");
        // 并发再抢容量：把 12 个取消前先 begin_typed 检查
        let b1 = reg.begin_typed("begin-same-running", "先跑", "general", json!({}));
        let b2 = reg.begin_typed("begin-same-running", "后到", "general", json!({}));
        assert_ne!(b1.id(), b2.id(), "begin_typed 遇到同号 Running 必须换发新 id");
        assert_eq!(reg.snapshot(b1.id()).unwrap().label, "先跑", "运行中的先登记任务不得被顶掉");
        assert_eq!(reg.snapshot(b2.id()).unwrap().label, "后到");
        b1.succeed(None, "完成");
        assert_eq!(reg.snapshot(b2.id()).unwrap().state, TaskState::Running);
        for h in &handles {
            assert!(reg.cancel(h.id()));
        }
        b2.succeed(None, "完成");
        let deadline = Instant::now() + Duration::from_secs(5);
        while reg.active_count() != 0 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    // C. 多轮并发 photo-batch/start 与 video-batch/start：互斥 kind ["upload","video_upload"] 原子保证每轮最多 1 个真正运行。
    {
        let (_app, data_dir) = fresh_data_dir("p17mutex");
        let state = Arc::new(AppState::new(data_dir.clone()));
        let proj = "批次互斥压测项目";
        setup_project(&state, proj, &["1号楼"]);

        for round in 0..6u32 {
            let bid_p = call(&state, "POST", "/api/photo-batch/begin", json!({
                "kind": "fire", "project": proj, "month": "2026-12", "building": "1号楼",
            }))["data"]["batch_id"].as_str().unwrap().to_string();
            let jp = jpeg_bytes(24, 36, [40 + round as u8, 50, 60]);
            assert_eq!(call(&state, "POST", "/api/photo-batch/add", json!({
                "batch_id": bid_p, "name": format!("p{round}.jpg"), "data": b64(&jp),
            }))["ok"], true);

            let v_bytes = mp4_bytes(20 + round as u8, 30_000);
            let (bid_v, _) = upload_video_batch(&state, proj, "2026-12-24", &[(format!("v{round}.mp4"), v_bytes)]);

            let bar = Arc::new(Barrier::new(3));
            let tid_p = format!("mutex-photo-{round}");
            let tid_v = format!("mutex-video-{round}");
            let sp = state.clone();
            let bp = bid_p.clone();
            let bar_p = bar.clone();
            let tp = tid_p.clone();
            let th_p = std::thread::spawn(move || {
                bar_p.wait();
                call(&sp, "POST", "/api/photo-batch/start", json!({ "batch_id": bp, "task": tp }))
            });
            let sv = state.clone();
            let bv = bid_v.clone();
            let bar_v = bar.clone();
            let tv = tid_v.clone();
            let th_v = std::thread::spawn(move || {
                bar_v.wait();
                call(&sv, "POST", "/api/daily/video/start", json!({ "batch_id": bv, "task": tv }))
            });
            bar.wait();
            let rp = th_p.join().unwrap();
            let rv = th_v.join().unwrap();
            assert_ne!(rp["ok"].as_bool(), rv["ok"].as_bool(), "第 {round} 轮照片与视频并发 start 必须恰好一个成功一个拒绝: rp={rp} rv={rv}");

            let (win_task, lose_is_photo) = if rp["ok"] == true {
                (rp["data"]["task"].as_str().unwrap().to_string(), false)
            } else {
                (rv["data"]["task"].as_str().unwrap().to_string(), true)
            };
            let fin = wait_task_done(&state, &win_task);
            assert_eq!(fin["state"], "done", "胜出的批次任务应干净完成: {fin}");
            // 被拒的一方从未运行，discard 直接成功清掉暂存目录。
            if lose_is_photo {
                let d = call(&state, "POST", "/api/photo-batch/discard", json!({ "batch_id": bid_p }));
                assert_eq!(d["ok"], true, "被拒照片批次可丢弃: {d}");
            } else {
                let d = call(&state, "POST", "/api/video-batch/discard", json!({ "batch_id": bid_v }));
                assert_eq!(d["ok"], true, "被拒视频批次可丢弃: {d}");
            }
        }
        let _ = std::fs::remove_dir_all(data_dir.parent().unwrap());
    }
}

// ==================== 6. P1-8 剪贴板 DIB 像素预算防 OOM ====================

#[test]
fn p1_8_dib_pixel_budget_rejects_oversized_quickly_without_oom() {
    let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // A. 仅 40 字节头的 30000×30000 1bpp DIB（边长合规但像素 9 亿）：立即拒绝，不做大内存分配也不报「数据不完整」。
    let mut hdr = vec![0u8; 40];
    hdr[0..4].copy_from_slice(&40u32.to_le_bytes());
    hdr[4..8].copy_from_slice(&30000i32.to_le_bytes());
    hdr[8..12].copy_from_slice(&30000i32.to_le_bytes());
    hdr[12..14].copy_from_slice(&1u16.to_le_bytes());
    hdr[14..16].copy_from_slice(&1u16.to_le_bytes());
    let t0 = Instant::now();
    let err1 = itm_webui::clipboard::dib_to_png_bytes(&hdr).unwrap_err();
    assert!(err1.contains("图片分辨率过大") && err1.contains("2400"), "应报像素分辨率超限错误: {err1}");
    assert!(t0.elapsed() < Duration::from_secs(1), "拒绝必须快速完成不分配 GB 缓冲");

    // B. 真实字节大小的 30000×12000 1bpp DIB（像素数据 ~45 MB，通过字节预算但像素 3.6 亿 → RGB 需 1.08 GB）：拒绝且快速返回。
    let w = 30000usize;
    let h = 12000usize;
    let stride = ((w + 31) / 32) * 4;
    let mut dib = vec![0u8; 40 + 8 + stride * h]; // 头 + 2 色调色板 + 像素数据
    dib[0..4].copy_from_slice(&40u32.to_le_bytes());
    dib[4..8].copy_from_slice(&(w as i32).to_le_bytes());
    dib[8..12].copy_from_slice(&(h as i32).to_le_bytes());
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&1u16.to_le_bytes());
    assert!((dib.len() as u64) < 64 * 1024 * 1024, "构造的 DIB 字节体积在 64MB 字节上限内，专门考验像素预算");
    let t1 = Instant::now();
    let err2 = itm_webui::clipboard::dib_to_png_bytes(&dib).unwrap_err();
    assert!(err2.contains("图片分辨率过大"), "大像素 1bpp 位图应按像素预算拒绝: {err2}");
    assert!(t1.elapsed() < Duration::from_secs(2), "大位图拒绝耗时应很短: {:?}", t1.elapsed());

    // C. 正常小尺寸 1bpp 位图不受影响（8×2，2 色调色板 + 8 字节像素行）。
    let mut small = vec![0u8; 40 + 8 + 8];
    small[0..4].copy_from_slice(&40u32.to_le_bytes());
    small[4..8].copy_from_slice(&8i32.to_le_bytes());
    small[8..12].copy_from_slice(&2i32.to_le_bytes());
    small[12..14].copy_from_slice(&1u16.to_le_bytes());
    small[14..16].copy_from_slice(&1u16.to_le_bytes());
    small[48..52].copy_from_slice(&0b10101010u32.to_le_bytes());
    small[52..56].copy_from_slice(&0b01010101u32.to_le_bytes());
    let png = itm_webui::clipboard::dib_to_png_bytes(&small).expect("正常小 1bpp 位图应正常解码");
    let img = image::load_from_memory(&png).unwrap().to_rgb8();
    assert_eq!(img.dimensions(), (8, 2));
}

// ==================== 7. P1-9 请求体 handler 上限与去 clone 二进制上传 ====================

#[test]
fn p1_9_handler_body_limits_and_photo_batch_raw_add_without_clone() {
    let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_app, data_dir) = fresh_data_dir("p19");
    let state = AppState::new(data_dir.clone());
    let proj = "请求体上限测试项目";
    setup_project(&state, proj, &["1号楼"]);

    let bid_p = call(&state, "POST", "/api/photo-batch/begin", json!({
        "kind": "fire", "project": proj, "month": "2026-12", "building": "1号楼",
    }))["data"]["batch_id"].as_str().unwrap().to_string();

    // 1) 正常 8KB 二进制 octet-stream 上传（走 raw_body 借用分支）：成功且字节一致。
    let raw_8k: Vec<u8> = (0..8192usize).map(|i| (i % 251) as u8).collect();
    let add_ok = call_full(&state, "POST", "/api/photo-batch/add",
        &[("batch", bid_p.as_str()), ("name", "raw8k.jpg")], Value::Null, raw_8k.clone());
    assert_eq!(add_ok["ok"], true, "8KB 二进制暂存应成功: {add_ok}");
    assert_eq!(add_ok["data"]["seq"], 1);

    // base64 分支同样正常（验证 decoded_buf 局部借用分支）
    let add_b64 = call(&state, "POST", "/api/photo-batch/add", json!({
        "batch_id": bid_p, "name": "b64.jpg", "data": b64(&jpeg_bytes(20, 20, [1, 2, 3])),
    }));
    assert_eq!(add_b64["ok"], true, "base64 暂存应成功: {add_b64}");
    assert_eq!(add_b64["data"]["seq"], 2);

    // 2) 超 64 MiB 的 raw_body 直接 handler 拒绝且批次项数不增加。
    let too_big_photo = vec![0u8; itm_webui::upload_batch::MAX_SINGLE_BYTES + 1];
    let add_big = call_full(&state, "POST", "/api/photo-batch/add",
        &[("batch", bid_p.as_str()), ("name", "huge.jpg")], Value::Null, too_big_photo);
    assert_eq!(add_big["ok"], false, "超 64MiB 照片批次追加分片/体必须拒绝: {add_big}");
    assert!(add_big["error"].as_str().unwrap_or("").contains("上传内容过大"), "错误文案明确: {add_big}");
    let det = get_q(&state, "/api/photo-batch/detail", &[("batch", &bid_p)]);
    assert_eq!(det["data"]["summary"]["total"], 2, "被拒绝的超限请求不得新增批次项: {det}");

    // 3) 超 16 MiB 的视频分片 raw_body 直接 handler 拒绝且不写 .part。
    let (bid_v, _) = upload_video_batch_decl_only(&state, &proj);
    let too_big_chunk = vec![0u8; itm_webui::video_upload::MAX_SINGLE_CHUNK_BYTES + 1];
    let chunk_big = call_full(&state, "POST", "/api/daily/video/chunk",
        &[("batch", bid_v.as_str()), ("seq", "1"), ("offset", "0")], Value::Null, too_big_chunk);
    assert_eq!(chunk_big["ok"], false, "超 16MiB 分片必须拒绝: {chunk_big}");
    assert!(chunk_big["error"].as_str().unwrap_or("").contains("上传内容过大"));
    let vst = call(&state, "POST", "/api/daily/video/status", json!({ "batch_id": bid_v }));
    assert_eq!(vst["data"]["items"][0]["received"], 0, "被拒分片不得写入任何字节到 .part");
    assert_eq!(vst["data"]["items"][0]["status"], "pending");

    let _ = std::fs::remove_dir_all(data_dir.parent().unwrap());
}

fn upload_video_batch_decl_only(state: &AppState, proj: &str) -> (String, ()) {
    let b = call(state, "POST", "/api/daily/video/begin", json!({
        "project": proj, "date": "2026-12-25",
        "files": [{"name": "declared.mp4", "size": 20 * 1024 * 1024}],
    }));
    assert_eq!(b["ok"], true);
    (b["data"]["batch_id"].as_str().unwrap().to_string(), ())
}

// ==================== 8. P1-10 清空照片任务响应取消且如实返回已删数量 ====================

#[test]
fn p1_10_photo_clear_and_daily_clear_honor_cancel_flag() {
    let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_app, data_dir) = fresh_data_dir("p110");
    let state = Arc::new(AppState::new(data_dir.clone()));
    let proj = "清空取消测试项目";
    let pkey = setup_project(&state, proj, &["1号楼"]);

    // 准备楼栋目录并直接落盘 80 张不同哈希的小图（用底层 store_photo 跳过像素重编码加速准备）。
    let _ = call(&state, "POST", "/api/photo/upload", json!({
        "project": proj, "month": "2026-12", "building": "1号楼",
        "files": [{"name": "seed.jpg", "data": b64(&jpeg_bytes(20, 20, [1, 2, 3]))}],
    }));
    let fire_dir = std::fs::read_dir(data_dir.join("photos").join(&pkey).join("2026-12")).unwrap()
        .flatten().map(|e| e.path()).find(|p| p.is_dir() && !p.file_name().unwrap().to_string_lossy().starts_with("daily-"))
        .expect("楼栋照片目录存在");
    let blobs = itm_sync::blob::BlobStore::new(&data_dir.join("blobs")).unwrap();
    for i in 0..80u32 {
        let _ = itm_webui::photo_store::store_photo(&blobs, &fire_dir, &format!("extra_{i:03}.jpg"), &jpeg_bytes(24, 32, [i as u8, 77, 99])).unwrap();
    }

    // 在后台线程跑同步清空接口；主线程观察到任务进入运行阶段立即取消。
    let st_clear = state.clone();
    let th = std::thread::spawn(move || {
        call(&st_clear, "POST", "/api/photo/clear", json!({
            "project": proj, "month": "2026-12", "building": "1号楼", "task": "audit-clear-cancel-fire",
        }))
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(s) = state.tasks.snapshot("audit-clear-cancel-fire") {
            if s.state == TaskState::Running && s.phase.contains("正在删除照片") {
                break;
            }
        }
        assert!(Instant::now() < deadline, "清空任务未进入执行阶段");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(state.tasks.cancel("audit-clear-cancel-fire"), "清空任务运行中取消标志应成功置位");
    let r = th.join().unwrap();
    assert_eq!(r["ok"], true, "取消清空的 HTTP 接口返回结构: {r}");
    assert_eq!(r["data"]["cancelled"], true, "响应必须如实标记 cancelled=true: {r}");
    assert!(r["data"]["deleted"].as_u64().unwrap() < 81, "取消后绝不能把全部 81 张删光: {r}");
    assert!(r["data"]["remaining"].as_u64().unwrap() > 0, "剩余未删张数如实大于 0: {r}");
    let snap = state.tasks.snapshot("audit-clear-cancel-fire").unwrap();
    assert_eq!(snap.state, TaskState::Failed, "取消的任务状态应为 stopped/failed 而非 done");
    assert!(snap.cancelled);
    assert_eq!(snap.phase, "已停止");

    // 每日巡检本页清空同样响应取消，且绝不清视频。
    let date = "2026-12-26";
    let _ = call(&state, "POST", "/api/daily/photo/upload", json!({
        "project": proj, "date": date,
        "files": [{"name": "dseed.jpg", "data": b64(&jpeg_bytes(20, 20, [9, 8, 7]))}],
    }));
    let ddir = daily_local_dir(&data_dir, &pkey, date);
    for i in 0..40u32 {
        let _ = itm_webui::photo_store::store_photo(&blobs, &ddir, &format!("dp_{i:03}.jpg"), &jpeg_bytes(24, 32, [i as u8, 11, 22])).unwrap();
    }
    let st_d = state.clone();
    let th_d = std::thread::spawn(move || {
        call(&st_d, "POST", "/api/daily/photo/clear", json!({
            "project": proj, "date": date, "task": "audit-clear-cancel-daily",
        }))
    });
    let deadline2 = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(s) = state.tasks.snapshot("audit-clear-cancel-daily") {
            if s.state == TaskState::Running && (s.details.len() > 0 || s.percent.is_some()) {
                break;
            }
        }
        assert!(Instant::now() < deadline2);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(state.tasks.cancel("audit-clear-cancel-daily"));
    let rd = th_d.join().unwrap();
    assert_eq!(rd["data"]["cancelled"], true, "每日清空取消响应 cancelled=true: {rd}");
    assert!(rd["data"]["deleted"].as_u64().unwrap() < 41, "每日清空取消后不能删光全部: {rd}");
    let snap_d = state.tasks.snapshot("audit-clear-cancel-daily").unwrap();
    assert!(snap_d.cancelled && snap_d.phase == "已停止");

    let _ = std::fs::remove_dir_all(data_dir.parent().unwrap());
}

// ==================== 9. P1-11 视频任务契约、allow_partial、失败/取消续传、丢弃闭环 ====================

#[test]
fn p1_11_video_contract_allow_partial_failure_retry_and_discard() {
    let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_app, data_dir) = fresh_data_dir("p111");
    let state = AppState::new(data_dir.clone());
    let proj = "视频契约闭环项目";
    let pkey = setup_project(&state, proj, &["1号楼"]);
    let date = "2026-12-27";
    let ddir = daily_local_dir(&data_dir, &pkey, date);

    // 1) 基础契约：2 个视频上传入库 → kind/context/videoSaved 正确，照片字段恒 0/[]，全成功自动清暂存目录。
    let v1 = mp4_bytes(1, 30_000);
    let v2 = mp4_bytes(2, 40_000);
    let (bid1, _) = upload_video_batch(&state, proj, date, &[("契约A.mp4".into(), v1.clone()), ("契约B.mp4".into(), v2.clone())]);
    let s1 = call(&state, "POST", "/api/daily/video/start", json!({ "batch_id": bid1 }));
    assert_eq!(s1["ok"], true, "batch1 start 失败: {s1}");
    let tid1 = s1["data"]["task"].as_str().unwrap().to_string();
    let fin1 = wait_task_done(&state, &tid1);
    assert_eq!(fin1["state"], "done", "干净成功应 done: {fin1}");
    assert_eq!(fin1["kind"], "video_upload", "顶层 kind 必须 video_upload: {fin1}");
    assert_eq!(fin1["context"]["batch_id"], json!(bid1));
    assert_eq!(fin1["context"]["upload_kind"], "daily");
    assert_eq!(fin1["context"]["media"], "video");
    assert_eq!(fin1["context"]["kind"], "daily_video");
    assert_eq!(fin1["context"]["project"], proj);
    assert_eq!(fin1["context"]["date"], date);
    assert_eq!(fin1["context"]["month"], "2026-12");
    assert_eq!(fin1["result"]["videoSaved"], 2);
    assert_eq!(fin1["result"]["videoSavedItems"].as_array().unwrap().len(), 2);
    for item in fin1["result"]["videoSavedItems"].as_array().unwrap() {
        assert!(item.get("name").and_then(|v| v.as_str()).is_some(), "videoSavedItems 项含 name: {item}");
        assert!(item.get("hash").and_then(|v| v.as_str()).unwrap_or("").len() == 64, "videoSavedItems 项含 hash: {item}");
    }
    assert_eq!(fin1["result"]["saved"], 0);
    assert_eq!(fin1["result"]["names"], json!([]));
    assert_eq!(fin1["result"]["photos"], json!([]));
    assert_eq!(fin1["result"]["saved_items"], json!([]));
    assert_eq!(count_videos(&ddir), 2, "本页应有 2 个视频");
    assert!(!data_dir.join("tmp").join("video-uploads").join(&bid1).exists(), "全成功暂存目录自动清理");

    // 2) allow_partial=false 严格拦截；allow_partial=true 只入完整项、meta 状态真实维护；discard 清剩余。
    let va = mp4_bytes(3, 16_000);
    let vb_full = mp4_bytes(4, 30_000);
    let b2 = call(&state, "POST", "/api/daily/video/begin", json!({
        "project": proj, "date": date,
        "files": [{"name": "完整1.mp4", "size": va.len()}, {"name": "未传完2.mp4", "size": vb_full.len()}],
    }))["data"]["batch_id"].as_str().unwrap().to_string();
    assert_eq!(call_full(&state, "POST", "/api/daily/video/chunk",
        &[("batch", &b2), ("seq", "1"), ("offset", "0")], Value::Null, va.clone())["ok"], true);
    assert_eq!(call_full(&state, "POST", "/api/daily/video/chunk",
        &[("batch", &b2), ("seq", "2"), ("offset", "0")], Value::Null, vb_full[..6000].to_vec())["ok"], true);

    let strict = call(&state, "POST", "/api/daily/video/start", json!({ "batch_id": b2 }));
    assert_eq!(strict["ok"], false, "allow_partial 缺省 false 时未传完整必须拒绝启动: {strict}");
    assert!(strict["error"].as_str().unwrap_or("").contains("尚未传完整"), "严格报错文案保留: {strict}");

    let part_s = call(&state, "POST", "/api/daily/video/start", json!({ "batch_id": b2, "allow_partial": true }));
    assert_eq!(part_s["ok"], true, "allow_partial=true 有完整项即可启动: {part_s}");
    let fin_part = wait_task_done(&state, part_s["data"]["task"].as_str().unwrap());
    assert_eq!(fin_part["state"], "done");
    assert_eq!(fin_part["result"]["videoSaved"], 1, "只入完整的那 1 个: {fin_part}");
    assert_eq!(fin_part["result"]["saved"], 0);
    // 未传完整的 .part 不能留在 pending 当「点了继续也传不上」的假待办：归入 failed 明细并明确提示重选文件，
    // 且 run_failed 为空（任务中心不画「重试失败」死按钮）、remaining_pending 为 0（不画「继续剩余」死按钮）。
    assert_eq!(fin_part["result"]["remaining_pending"], 0, "未完整项不制造假「继续剩余」待办: {fin_part}");
    assert_eq!(fin_part["result"]["run_failed"].as_array().unwrap().len(), 0, "未完整项不制造假「重试失败」按钮计数: {fin_part}");
    let failed_texts = fin_part["result"]["failed"].as_array().unwrap();
    assert_eq!(failed_texts.len(), 1, "未完整项在 failed 明细里如实列出原因: {fin_part}");
    let ftxt = failed_texts[0].as_str().unwrap_or("");
    assert!(ftxt.contains("未传完2.mp4") && ftxt.contains("重新选择"), "失败文案指明文件名与重新选择引导: {ftxt}");
    assert!(fin_part["phase"].as_str().unwrap_or("").contains("未成功"), "部分完成文案如实说明有未成功项: {fin_part}");
    assert_eq!(count_videos(&ddir), 3);

    let bdir2 = data_dir.join("tmp").join("video-uploads").join(&b2);
    let m2: Value = serde_json::from_slice(&std::fs::read(bdir2.join("meta.json")).unwrap()).unwrap();
    let its2 = m2["items"].as_array().unwrap();
    assert_eq!(its2[0]["status"], "saved", "成功项 meta status 为 saved");
    assert_eq!(its2[1]["status"], "failed", "未完整跳过项 meta status 标 failed 附原因");
    assert!(its2[1]["error"].as_str().unwrap_or("").contains("重新选择"), "meta error 写明重新选择引导");
    assert!(bdir2.join("item_0002.part").is_file(), "未完整 .part 保留");

    let disc2 = call(&state, "POST", "/api/video-batch/discard", json!({ "batch_id": b2 }));
    assert_eq!(disc2["ok"], true, "非运行中视频批次丢弃成功且返回结构与 photo-batch 一致: {disc2}");
    assert_eq!(disc2["data"]["removed_unfinished"], 1);
    assert!(!bdir2.exists());
    assert_eq!(count_videos(&ddir), 3, "丢弃暂存绝不影响已入库视频");

    // 3) 确定性失败 → 非已完成状态 → 恢复数据库后 /api/video-batch/retry 续传成功且不重复。
    let v3 = mp4_bytes(5, 25_000);
    let v4 = mp4_bytes(6, 35_000);
    let (bid3, _) = upload_video_batch(&state, proj, date, &[("失败重试3.mp4".into(), v3.clone()), ("失败重试4.mp4".into(), v4.clone())]);
    // 关闭库使 worker 内撤墓碑失败（验证 store=None 报 Failed 且撤墓碑失败绝不写视频文件）。
    let store_backup = state.ds.lock().unwrap().store.take();
    assert!(store_backup.is_some());
    let s3 = call(&state, "POST", "/api/daily/video/start", json!({ "batch_id": bid3 }));
    assert_eq!(s3["ok"], true, "完整批次 start 启动本身成功（失败在 worker 逐条体现）: {s3}");
    let tid3 = s3["data"]["task"].as_str().unwrap().to_string();
    let fin3 = wait_task_done(&state, &tid3);
    assert_eq!(fin3["state"], "failed", "全军覆没任务状态必须 failed 而非 done/已完成: {fin3}");
    assert_ne!(fin3["phase"], "已完成");
    assert_eq!(fin3["result"]["videoSaved"], 0, "撤墓碑/库失败绝不计 videoSaved");
    assert_eq!(fin3["result"]["saved"], 0);
    assert_eq!(fin3["result"]["failed"].as_array().unwrap().len(), 2);
    assert_eq!(fin3["result"]["failed_count_total"], 2);
    assert_eq!(count_videos(&ddir), 3, "失败时绝不能把视频文件落盘到本页目录");

    // 把 Store 放回 Dataset（模拟恢复后库重开可用），再用 /api/video-batch/retry（不填 mode 自动判断）续传。
    state.ds.lock().unwrap().store = store_backup;
    let retry3 = call(&state, "POST", "/api/video-batch/retry", json!({ "batch_id": bid3 }));
    assert_eq!(retry3["ok"], true, "失败后 /api/video-batch/retry 启动成功: {retry3}");
    let fin3r = wait_task_done(&state, retry3["data"]["task"].as_str().unwrap());
    assert_eq!(fin3r["state"], "done", "续传后干净完成: {fin3r}");
    assert_eq!(fin3r["kind"], "video_upload");
    assert_eq!(fin3r["result"]["videoSaved"], 2, "续传把 2 个失败项补齐");
    assert_eq!(fin3r["result"]["saved"], 0);
    assert_eq!(count_videos(&ddir), 5, "本页总计 5 个视频（无重复副本）");

    // 4) 中途取消 → 已停止而非已完成 → /api/tasks/retry 与 video-batch/retry 续跑剩余、已 saved 项不重传、同批次可重新 start。
    let mut vids4: Vec<(String, Vec<u8>)> = Vec::new();
    for i in 0..6u32 {
        vids4.push((format!("取消续传_{i}.mp4"), mp4_bytes(50 + i as u8, 10 * 1024 * 1024)));
    }
    let (bid4, _) = upload_video_batch(&state, proj, date, &vids4);
    let s4 = call(&state, "POST", "/api/daily/video/start", json!({ "batch_id": bid4, "task": "video-cancel-run-1" }));
    assert_eq!(s4["ok"], true);
    let c4 = call(&state, "POST", "/api/progress/cancel", json!({ "task": "video-cancel-run-1" }));
    assert_eq!(c4["ok"], true);
    let fin4 = wait_task_done(&state, "video-cancel-run-1");
    assert_eq!(fin4["state"], "failed", "取消收尾非 done: {fin4}");
    assert_eq!(fin4["cancelled"], true);
    assert_eq!(fin4["phase"], "已停止", "取消阶段文案必须是已停止: {fin4}");
    assert!(fin4["error"].is_null(), "主动取消不显示红字错误: {fin4}");
    assert_eq!(fin4["result"]["cancelled"], true);
    assert_eq!(fin4["result"]["saved"], 0);

    // 读取 meta：saved 项状态为 saved、未完成项非 saved，统计本次已落盘的视频数。
    let bdir4 = data_dir.join("tmp").join("video-uploads").join(&bid4);
    assert!(bdir4.is_dir(), "取消后暂存目录必须保留供续传");
    let m4: Value = serde_json::from_slice(&std::fs::read(bdir4.join("meta.json")).unwrap()).unwrap();
    let items4 = m4["items"].as_array().unwrap();
    let saved_cnt_meta = items4.iter().filter(|it| it["status"] == "saved").count();
    let videos_on_disk_before_retry = count_videos(&ddir);
    assert_eq!(videos_on_disk_before_retry, 5 + saved_cnt_meta, "磁盘已落盘数应与 meta 标记 saved 数一致");

    // 同批次取消后不允许在「仍在运行」时重复 start（用 running_count 互斥已在前面测过）；这里验证取消后可直接重新 start 或 retry 不卡死。
    let retry4 = call(&state, "POST", "/api/video-batch/retry", json!({ "batch_id": bid4 }));
    assert_eq!(retry4["ok"], true, "取消后同批次 retry 可立即重开，不再报永久卡死: {retry4}");
    let fin4r = wait_task_done(&state, retry4["data"]["task"].as_str().unwrap());
    assert_eq!(fin4r["state"], "done", "续传剩余干净完成: {fin4r}");
    assert_eq!(fin4r["result"]["saved"], 0);
    let rem4 = 6 - saved_cnt_meta;
    assert_eq!(fin4r["result"]["videoSaved"], rem4, "只补传未完成项，已 saved 项不重复重传: {fin4r}");
    assert_eq!(fin4r["result"]["duplicates"], 0, "已 saved 项直接跳过而非重算后走重复: {fin4r}");
    assert_eq!(count_videos(&ddir), 5 + 6, "最终本页视频总数严格无重复（原 5 + 本批 6）");
    assert!(!bdir4.exists(), "续传全部完成后暂存目录自动清理");

    // 再测 /api/tasks/retry 路由 kind == "video_upload"（不再落进 upload_batch 而报缺照片字段）。
    let mut vids5: Vec<(String, Vec<u8>)> = Vec::new();
    for i in 0..5u32 {
        vids5.push((format!("任务中心重试_{i}.mp4"), mp4_bytes(90 + i as u8, 8 * 1024 * 1024)));
    }
    let (bid5, _) = upload_video_batch(&state, proj, date, &vids5);
    let s5 = call(&state, "POST", "/api/daily/video/start", json!({ "batch_id": bid5, "task": "video-cancel-run-5" }));
    assert_eq!(s5["ok"], true);
    let _ = call(&state, "POST", "/api/progress/cancel", json!({ "task": "video-cancel-run-5" }));
    let fin5 = wait_task_done(&state, "video-cancel-run-5");
    assert_eq!(fin5["kind"], "video_upload");
    let r5 = call(&state, "POST", "/api/tasks/retry", json!({ "task": "video-cancel-run-5" }));
    assert_eq!(r5["ok"], true, "tasks/retry 支持 video_upload 分支: {r5}");
    let new_tid5 = r5["data"]["task"].as_str().unwrap().to_string();
    let fin5r = wait_task_done(&state, &new_tid5);
    assert_eq!(fin5r["kind"], "video_upload", "tasks/retry 分发到视频批次任务 kind=video_upload: {fin5r}");
    assert_eq!(fin5r["result"]["saved"], 0);
    assert_eq!(fin5r["state"], "done", "tasks/retry 续传成功完成: {fin5r}");
    assert_eq!(count_videos(&ddir), 5 + 6 + 5, "累计 16 个不同内容视频全部入库且无重复");

    let _ = std::fs::remove_dir_all(data_dir.parent().unwrap());
}
