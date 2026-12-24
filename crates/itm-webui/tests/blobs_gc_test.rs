//! /api/blobs/gc 纯接口回归测试：不创建窗口、不启动托盘，验证只清理未引用的陈旧孤立 blob。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn setup_data(tag: &str) -> PathBuf {
    let app_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp")
        .join(format!("blobs-gc-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&app_root);
    let root = app_root.join("data");
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.runtime/webui-write-test");
    for sub in ["import", "photos", "blobs", "sync", "tmp"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    std::fs::copy(src.join("itm.db"), root.join("itm.db")).unwrap();
    if src.join("sync/identity.bin").is_file() {
        std::fs::copy(src.join("sync/identity.bin"), root.join("sync/identity.bin")).unwrap();
    }
    for e in std::fs::read_dir(src.join("import")).unwrap() {
        let e = e.unwrap();
        if e.path().is_file() {
            std::fs::copy(e.path(), root.join("import").join(e.file_name())).unwrap();
        }
    }
    root
}

fn call(state: &AppState, method: &str, path: &str, q: &[(&str, &str)], body: Value) -> Value {
    let query: HashMap<String, String> = q
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let req = Request {
        method: method.into(),
        path: path.into(),
        query,
        body,
        raw_body: Vec::new(),
    };
    let resp: Response = state.dispatch(&req).expect("API 路由存在");
    serde_json::from_slice(&resp.body).unwrap_or_else(|e| panic!("返回非 JSON：{e}"))
}

fn wait_task(state: &AppState, task_id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut first = true;
    loop {
        let snap = call(
            state,
            "GET",
            "/api/progress",
            &[("task", task_id)],
            Value::Null,
        );
        if first {
            assert_ne!(snap["state"], "idle", "任务应在 POST 返回前已同步登记进度");
            first = false;
        }
        if snap["state"] != "running" {
            return snap;
        }
        assert!(Instant::now() < deadline, "任务 {task_id} 超过 15 秒未结束");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn snapshot_tree_bytes(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if let Ok(b) = std::fs::read(&p) {
                    out.insert(p.strip_prefix(root).unwrap().to_path_buf(), b);
                }
            }
        }
    }
    out
}

fn make_jpeg(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb(rgb));
    let mut cur = std::io::Cursor::new(Vec::new());
    img.write_to(&mut cur, image::ImageFormat::Jpeg).unwrap();
    cur.into_inner()
}

#[test]
fn blobs_gc_removes_orphans_and_keeps_referenced_blobs_and_photos() {
    let root = setup_data("main");
    let blobs = itm_sync::blob::BlobStore::new(&root.join("blobs")).unwrap();

    // 1. 两张仍在使用的照片：落盘到 photos/ 下对应目录并写入 .photo-index.json + blobs。
    let dir_a = root.join("photos").join("proj-a").join("2026-12").join("1#");
    let dir_b = root.join("photos").join("proj-a").join("2026-12").join("2#");
    let bytes_a = make_jpeg(24, 32, [220, 30, 30]);
    let bytes_b = make_jpeg(24, 32, [30, 180, 40]);
    let hash_a = itm_webui::photo_store::store_photo(&blobs, &dir_a, "keep-a.jpg", &bytes_a).unwrap();
    let hash_b = itm_webui::photo_store::store_photo(&blobs, &dir_b, "keep-b.jpg", &bytes_b).unwrap();

    // 2. 第三条引用：只在 .photo-index.json 里有 hash、目录下文件已不存在的归档记录（验证索引引用保护）。
    let meta_index_only = blobs.put_bytes(b"archived-only-in-index-bytes-987654321").unwrap();
    {
        let mut idx = itm_webui::photo_store::PhotoIndex::load(&dir_b);
        idx.files.insert("archived.jpg".into(), meta_index_only.hash.clone());
        idx.save(&dir_b).unwrap();
    }

    // 3. 孤立 hash 字节：只进 blobs，没有任何索引或 photos 文件引用它。
    let orphan_bytes = vec![0xABu8; 8192];
    let meta_orphan = blobs.put_bytes(&orphan_bytes).unwrap();
    assert!(blobs.has(&hash_a) && blobs.has(&hash_b) && blobs.has(&meta_index_only.hash));
    assert!(blobs.has(&meta_orphan.hash));

    let before_photos = snapshot_tree_bytes(&root.join("photos"));
    assert_eq!(before_photos.len(), 4, "3 个照片/索引相关文件 + 2 个索引文件共 4 个文件");

    let state = AppState::new(root.clone());
    let resp = call(
        &state,
        "POST",
        "/api/blobs/gc",
        &[],
        json!({ "task": "gc-test-1", "older_than_secs": 0 }),
    );
    assert_eq!(resp["ok"], true, "GC 请求应受理：{resp}");
    assert_eq!(resp["data"]["task"], "gc-test-1");

    let done = wait_task(&state, "gc-test-1");
    assert_eq!(done["state"], "done", "任务应正常完成：{done}");
    assert_eq!(done["running"], false);
    assert!(done["result"]["removedFiles"].as_u64().unwrap() >= 1, "removedFiles 应 >= 1：{done}");
    assert!(done["result"]["freedBytes"].as_u64().unwrap() > 0, "freedBytes 应 > 0：{done}");
    assert!(done["percent"].as_u64().unwrap() == 100);
    assert!(done["phase"].as_str().unwrap_or("").starts_with("✓ 已清理"), "phase 应带清理摘要：{done}");

    // 孤立缓存已删除。
    assert!(!blobs.has(&meta_orphan.hash), "未被引用的孤立 blob 应被清理");

    // 仍被引用的 blob 字节全部原样保留。
    assert!(blobs.has(&hash_a), "被 photos 文件/索引引用的 blob A 不得被删");
    assert_eq!(blobs.read_all(&hash_a).unwrap(), bytes_a);
    assert!(blobs.has(&hash_b), "被 photos 文件/索引引用的 blob B 不得被删");
    assert_eq!(blobs.read_all(&hash_b).unwrap(), bytes_b);
    assert!(blobs.has(&meta_index_only.hash), "仅被 .photo-index.json 引用的 hash 也不得被删");

    // photos 目录里的文件一张没少、内容一个字节不变。
    let after_photos = snapshot_tree_bytes(&root.join("photos"));
    assert_eq!(before_photos, after_photos, "GC 绝不能增删或修改 photos 目录下的任何文件");
}

#[test]
fn blobs_gc_default_24h_threshold_keeps_fresh_unreferenced_uploads() {
    let root = setup_data("age");
    let blobs = itm_sync::blob::BlobStore::new(&root.join("blobs")).unwrap();
    // 刚写入但还没来得及落索引的新上传字节：即使暂时没被引用，默认 24 小时阈值也绝不能删。
    let meta_fresh = blobs.put_bytes(b"fresh-just-uploaded-bytes-still-syncing-index").unwrap();
    assert!(blobs.has(&meta_fresh.hash));

    let state = AppState::new(root.clone());
    let resp = call(
        &state,
        "POST",
        "/api/blobs/gc",
        &[],
        json!({ "task": "gc-default-age" }),
    );
    assert_eq!(resp["ok"], true);

    let done = wait_task(&state, "gc-default-age");
    assert_eq!(done["state"], "done", "任务应正常完成：{done}");
    assert_eq!(done["result"]["removedFiles"].as_u64().unwrap(), 0, "刚生成的孤立缓存不应被默认阈值清理");
    assert_eq!(done["result"]["freedBytes"].as_u64().unwrap(), 0);
    assert!(done["result"]["scannedBlobs"].as_u64().unwrap() >= 1);
    assert!(blobs.has(&meta_fresh.hash), "24 小时内的新写入 blob 必须保留");
}

#[test]
fn blobs_gc_rejects_concurrent_run_while_busy() {
    let root = setup_data("reentry");
    let state = AppState::new(root);
    // 直接把运行标记置位模拟正在清理，再发请求应立即拒绝且不覆盖当前进度。
    state
        .blobs_gc_running
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let resp = call(
        &state,
        "POST",
        "/api/blobs/gc",
        &[],
        json!({ "task": "gc-duplicate" }),
    );
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"], "正在清理照片缓存，请稍候");

    // 释放标记后可再次正常受理。
    state
        .blobs_gc_running
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let resp2 = call(
        &state,
        "POST",
        "/api/blobs/gc",
        &[],
        json!({ "task": "gc-after-release", "older_than_secs": 86400 }),
    );
    assert_eq!(resp2["ok"], true, "标记释放后应能正常发起清理：{resp2}");
    let done = wait_task(&state, "gc-after-release");
    assert_eq!(done["state"], "done");
}
