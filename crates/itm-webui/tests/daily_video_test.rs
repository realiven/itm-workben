//! 每日巡检独享视频 · 后端铁壁隔离、分片上传/断点幂等、去重、删除保护、导出与同步边界集成测试。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static SEQ: AtomicUsize = AtomicUsize::new(1);
static TEST_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Ctx {
    base: PathBuf,
    state: Option<AppState>,
    project: String,
    project_key: String,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl Ctx {
    fn new(tag: &str) -> Self {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let id = SEQ.fetch_add(1, Ordering::SeqCst);
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("daily-video-{tag}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("data").join("import")).unwrap();
        unsafe { std::env::set_var("ITM_NO_AUTODISCOVER", "1"); }
        let state = AppState::new(base.join("data"));
        let project = "每日巡检视频测试项目".to_string();
        let mut ctx = Self { base, state: Some(state), project: project.clone(), project_key: String::new(), _serial };
        let created = ctx.post("/api/project/create", json!({ "name": project }));
        assert_eq!(created["ok"], true, "创建测试项目失败: {created}");
        ctx.project_key = created["data"].as_str().unwrap().to_string();
        assert_eq!(ctx.post("/api/building/save", json!({
            "project": project, "name": "1#楼", "systems": ["消火栓系统"]
        }))["ok"], true);
        ctx
    }

    fn data_dir(&self) -> PathBuf { self.base.join("data") }

    fn call_full(&self, method: &str, path: &str, query: &[(&str, &str)], body: Value, raw: Vec<u8>) -> Value {
        let mut q = HashMap::new();
        for (k, v) in query { q.insert(k.to_string(), v.to_string()); }
        let req = Request {
            method: method.to_string(), path: path.to_string(), query: q, body, raw_body: raw,
        };
        let resp: Response = self.state.as_ref().unwrap().dispatch(&req).expect("路由存在");
        serde_json::from_slice(&resp.body).unwrap_or(Value::Null)
    }

    fn post(&self, path: &str, body: Value) -> Value { self.call_full("POST", path, &[], body, Vec::new()) }
    fn get(&self, path: &str, query: &[(&str, &str)]) -> Value { self.call_full("GET", path, query, Value::Null, Vec::new()) }

    fn chunk(&self, batch: &str, seq: u64, offset: u64, bytes: &[u8]) -> Value {
        let q = vec![
            ("batch", batch.to_string()),
            ("seq", seq.to_string()),
            ("offset", offset.to_string()),
        ];
        let qref: Vec<(&str, &str)> = q.iter().map(|(a, b)| (*a, b.as_str())).collect();
        self.call_full("POST", "/api/daily/video/chunk", &qref, Value::Null, bytes.to_vec())
    }

    fn local_daily_dir(&self, date: &str) -> PathBuf {
        self.data_dir().join("photos").join(&self.project_key).join(&date[..7]).join(format!("daily-{date}"))
    }

    fn wait_task(&self, task_id: &str) -> Value {
        let start = Instant::now();
        loop {
            let snap = self.get("/api/progress", &[("task", task_id)]);
            let state = snap["state"].as_str().unwrap_or("");
            if state != "running" && state != "idle" && !state.is_empty() {
                return snap;
            }
            assert!(start.elapsed() < Duration::from_secs(40), "视频任务超时未完成: {task_id} last={snap}");
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    /// 通过分片接口上传一批视频（chunk_size 自定义以覆盖多片尾片场景）
    fn upload_videos(&self, date: &str, files: &[(String, Vec<u8>)], chunk_size: usize) -> Value {
        let spec: Vec<Value> = files.iter().map(|(n, b)| json!({ "name": n, "size": b.len() })).collect();
        let b = self.post("/api/daily/video/begin", json!({
            "project": self.project, "date": date, "files": spec,
        }));
        assert_eq!(b["ok"], true, "begin 失败: {b}");
        let batch_id = b["data"]["batch_id"].as_str().unwrap().to_string();
        for (i, (_name, bytes)) in files.iter().enumerate() {
            let seq = (i + 1) as u64;
            let mut off = 0usize;
            while off < bytes.len() {
                let end = (off + chunk_size).min(bytes.len());
                let r = self.chunk(&batch_id, seq, off as u64, &bytes[off..end]);
                assert_eq!(r["ok"], true, "分片上传失败 seq={seq} off={off}: {r}");
                off = r["data"]["received"].as_u64().unwrap() as usize;
            }
        }
        let s = self.post("/api/daily/video/start", json!({ "batch_id": batch_id }));
        assert_eq!(s["ok"], true, "start 失败: {s}");
        let tid = s["data"]["task"].as_str().unwrap().to_string();
        self.wait_task(&tid)
    }
}

fn make_payload(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 31 + seed as usize) % 256) as u8).collect()
}

#[test]
fn ironclad_isolation_fire_tenant_link_and_foreign_dirs_reject_video() {
    let ctx = Ctx::new("iso");
    let date = "2026-12-10";
    let payload = make_payload(1, 5000);

    // 1) 实测上传、承租上传、fire 批量上传均拒绝 mp4
    let bad_fire = ctx.post("/api/photo/upload", json!({
        "project": ctx.project, "month": "2026-12", "building": "1#楼",
        "files": [{ "name": "video.mp4", "data": "" }]
    }));
    assert_eq!(bad_fire["ok"], true);
    assert_eq!(bad_fire["data"]["saved"].as_u64().unwrap_or(0), 0, "实测绝不能保存 mp4: {bad_fire}");

    let bad_batch = ctx.post("/api/photo-batch/begin", json!({
        "kind": "fire", "project": ctx.project, "month": "2026-12", "building": "1#楼"
    }));
    let bid = bad_batch["data"]["batch_id"].as_str().unwrap_or("").to_string();
    let add_r = ctx.call_full("POST", "/api/photo-batch/add", &[("batch", &bid), ("name", "video.mp4")], Value::Null, payload.clone());
    assert_eq!(add_r["ok"], false, "fire 批量上传绝不能收 mp4: {add_r}");

    // 2) 手工把 mp4 拷进楼栋目录：实测照片列表、每日巡检视频列表、同步清单都不收它
    let pid_month = ctx.data_dir().join("photos").join(&ctx.project_key).join("2026-12");
    let building_dirs: Vec<PathBuf> = std::fs::read_dir(&pid_month).ok().into_iter().flatten().flatten()
        .map(|e| e.path()).filter(|p| p.is_dir() && !p.file_name().unwrap().to_string_lossy().starts_with("daily-")).collect();
    let bdir = if let Some(d) = building_dirs.first() { d.clone() } else {
        let d = pid_month.join("11111111-2222-3333-4444-555555555555");
        std::fs::create_dir_all(&d).unwrap();
        d
    };
    std::fs::write(bdir.join("foreign.mp4"), &payload).unwrap();

    // 楼栋图片列表不含 mp4
    let fire_photos = ctx.get("/api/photos", &[("project", &ctx.project), ("month", "2026-12"), ("building", "1#楼")]);
    assert_eq!(fire_photos["data"].as_array().map(|a| a.len()).unwrap_or(0), 0, "实测照片接口绝不能返回 mp4: {fire_photos}");

    // 每日巡检 videos 只含本页 daily- 目录视频，不含楼栋目录里的 foreign.mp4
    let dp = ctx.get("/api/daily/photos", &[("project", &ctx.project), ("date", date), ("month", "2026-12"), ("source", "all")]);
    let vids = dp["data"]["videos"].as_array().cloned().unwrap_or_default();
    assert!(vids.iter().all(|v| v["name"] != "foreign.mp4"), "每日巡检视频绝不能混入楼栋目录 mp4: {vids:?}");

    // 同步清单 collect_manifest 也不收录非 daily 目录的 mp4
    let blobs = itm_sync::blob::BlobStore::new(&ctx.data_dir().join("blobs")).unwrap();
    let manifest = itm_sync::photosync::collect_manifest(&ctx.data_dir().join("photos"), &blobs, &Default::default()).unwrap();
    assert!(manifest.entries.iter().all(|e| !e.path.contains("foreign.mp4")), "同步清单绝不能收录楼栋目录 mp4: {:?}", manifest.entries);

    // 手工在楼栋目录放的 mp4 原文件保留不被程序误删
    assert!(bdir.join("foreign.mp4").is_file(), "外部手工文件不应被静默删除");
}

#[test]
fn chunked_resume_overlap_idempotent_dedup_clear_protects_video_and_delete_tombstone() {
    let ctx = Ctx::new("flow");
    let date = "2026-12-11";
    let v1 = make_payload(10, 30 * 1024 + 123); // 跨多片尾片非整倍数
    let v2 = make_payload(20, 18 * 1024);

    // begin 参数安全校验
    assert_eq!(ctx.post("/api/daily/video/begin", json!({
        "project": ctx.project, "date": date, "files": [{ "name": "../evil.mp4", "size": 100 }]
    }))["ok"], false, "路径穿越文件名必须拒绝");
    assert_eq!(ctx.post("/api/daily/video/begin", json!({
        "project": ctx.project, "date": date, "files": [{ "name": "bad.exe", "size": 100 }]
    }))["ok"], false, "非视频扩展名必须拒绝");

    let b = ctx.post("/api/daily/video/begin", json!({
        "project": ctx.project, "date": date,
        "files": [{ "name": "现场视频A.mp4", "size": v1.len() }, { "name": "现场视频B.mov", "size": v2.len() }]
    }));
    let batch_id = b["data"]["batch_id"].as_str().unwrap().to_string();

    // 先发 10KB（offset=0）
    let c1 = ctx.chunk(&batch_id, 1, 0, &v1[..10 * 1024]);
    assert_eq!(c1["data"]["received"].as_u64().unwrap(), 10 * 1024);
    // 重叠整片重发：幂等，不翻倍字节
    let c1_repeat = ctx.chunk(&batch_id, 1, 0, &v1[..10 * 1024]);
    assert_eq!(c1_repeat["ok"], true);
    assert_eq!(c1_repeat["data"]["received"].as_u64().unwrap(), 10 * 1024, "重发重叠片不能重复写字节");
    // 跳序偏移：拒绝并提示当前已收位置
    let jump = ctx.chunk(&batch_id, 1, 20 * 1024, &v1[20 * 1024..25 * 1024]);
    assert_eq!(jump["ok"], false, "跳序偏移必须拒绝: {jump}");

    // status 查询断点后继续传完两个文件
    let st = ctx.post("/api/daily/video/status", json!({ "batch_id": batch_id }));
    assert_eq!(st["data"]["items"][0]["received"].as_u64().unwrap(), 10 * 1024);
    let mut off = 10 * 1024usize;
    while off < v1.len() {
        let end = (off + 9 * 1024).min(v1.len());
        let r = ctx.chunk(&batch_id, 1, off as u64, &v1[off..end]);
        assert_eq!(r["ok"], true);
        off = r["data"]["received"].as_u64().unwrap() as usize;
    }
    // v2 还没传完整时 start 必须拒绝
    let early = ctx.post("/api/daily/video/start", json!({ "batch_id": batch_id }));
    assert_eq!(early["ok"], false, "文件未传完时开始入库必须拒绝: {early}");

    let mut off2 = 0usize;
    while off2 < v2.len() {
        let end = (off2 + 7 * 1024).min(v2.len());
        ctx.chunk(&batch_id, 2, off2 as u64, &v2[off2..end]);
        off2 = end;
    }
    let s = ctx.post("/api/daily/video/start", json!({ "batch_id": batch_id }));
    assert_eq!(s["ok"], true, "start 失败: {s}");
    let snap = ctx.wait_task(s["data"]["task"].as_str().unwrap());
    assert_eq!(snap["kind"], "video_upload", "视频上传任务 kind 应为 video_upload: {snap}");
    assert_eq!(snap["context"]["upload_kind"], "daily");
    assert_eq!(snap["context"]["media"], "video");
    assert_eq!(snap["context"]["kind"], "daily_video");
    assert_eq!(snap["context"]["project"], ctx.project);
    assert_eq!(snap["context"]["date"], date);
    assert_eq!(snap["context"]["month"], "2026-12");
    assert_eq!(snap["result"]["videoSaved"].as_u64().unwrap_or(0), 2, "应入库 2 个视频（videoSaved）: {snap}");
    assert_eq!(snap["result"]["videoSavedItems"].as_array().map(|a| a.len()).unwrap_or(0), 2);
    assert_eq!(snap["result"]["saved"], 0, "saved 只代表照片，视频任务恒为 0: {snap}");
    assert_eq!(snap["result"]["photos"], json!([]));
    assert_eq!(snap["result"]["names"], json!([]));
    assert_eq!(snap["result"]["saved_items"], json!([]));
    assert_eq!(snap["result"]["failed"].as_array().map(|a| a.len()).unwrap_or(1), 0);

    let ddir = ctx.local_daily_dir(date);
    // 文件字节与源完全一致（SHA-256）
    let files: Vec<_> = std::fs::read_dir(&ddir).unwrap().flatten().filter(|e| {
        itm_sync::photosync::is_video_filename(&e.file_name().to_string_lossy())
    }).collect();
    assert_eq!(files.len(), 2);
    let all_bytes: Vec<Vec<u8>> = files.iter().map(|e| std::fs::read(e.path()).unwrap()).collect();
    assert!(all_bytes.contains(&v1) && all_bytes.contains(&v2), "落盘视频字节必须与源完全一致");
    assert!(!std::fs::exists(&ddir.join("item_0001.part")).unwrap_or(true));

    // 每日巡检 items（照片）与 videos（视频）严格分离
    let dp = ctx.get("/api/daily/photos", &[("project", &ctx.project), ("date", date), ("month", "2026-12"), ("source", "all")]);
    assert_eq!(dp["data"]["videoCount"].as_u64().unwrap(), 2);
    assert_eq!(dp["data"]["items"].as_array().map(|a| a.len()).unwrap_or(0), 0, "照片列表绝不能混入视频");

    // 重复上传同内容不同文件名 → 自动按哈希去重跳过
    let r2 = ctx.upload_videos(date, &[("改名再传一遍.mp4".into(), v1.clone())], 4096);
    assert_eq!(r2["result"]["videoSaved"].as_u64().unwrap_or(99), 0, "同内容视频不应重复入库（videoSaved=0）: {r2}");
    assert_eq!(r2["result"]["saved"], 0, "照片 saved 恒为 0: {r2}");
    assert_eq!(r2["result"]["duplicates"].as_u64().unwrap_or(0), 1, "应记 1 条重复跳过");

    // 传一张真实 JPG 照片进本页，再点「清空本页上传」：必须只清照片、绝不删视频！
    let jpg_bytes = make_tiny_valid_jpeg();
    let up_img = ctx.post("/api/daily/photo/upload", json!({
        "project": ctx.project, "date": date,
        "files": [{ "name": "本页照片.jpg", "data": base64_simple(&jpg_bytes) }]
    }));
    assert_eq!(up_img["data"]["saved"].as_u64().unwrap_or(0), 1, "本页照片上传失败: {up_img}");

    let clear_r = ctx.post("/api/daily/photo/clear", json!({ "project": ctx.project, "date": date }));
    assert_eq!(clear_r["ok"], true, "清空本页照片失败: {clear_r}");
    let videos_after_clear: Vec<_> = std::fs::read_dir(&ddir).unwrap().flatten()
        .filter(|e| itm_sync::photosync::is_video_filename(&e.file_name().to_string_lossy())).collect();
    assert_eq!(videos_after_clear.len(), 2, "清空本页照片绝不能删除本页视频！");

    // 按视频删除接口：expect_hash 错拒删；正确后删除并产生同步墓碑
    let vname = vids_first_name(&ctx, date);
    let wrong_del = ctx.post("/api/daily/video/delete", json!({
        "project": ctx.project, "date": date, "filename": vname, "expect_hash": "0000000000000000000000000000000000000000000000000000000000000000"
    }));
    assert_eq!(wrong_del["ok"], false, "哈希不符必须拒绝删除视频");
    let target_hash = itm_sync::photosync::sha256_file(&videos_after_clear[0].path()).unwrap();
    let vtarget = videos_after_clear[0].file_name().to_string_lossy().to_string();
    let del_ok = ctx.post("/api/daily/video/delete", json!({
        "project": ctx.project, "date": date, "filename": vtarget,
        "expect_hash": itm_sync::blob::hex(&target_hash)
    }));
    assert_eq!(del_ok["ok"], true, "删除视频失败: {del_ok}");
    assert!(!ddir.join(&vtarget).exists());
    let rel_expected = format!("{}/{}/daily-{}/{}", ctx.project_key, "2026-12", date, vtarget);
    let hash_hex = itm_sync::blob::hex(&target_hash);
    let ds = ctx.state.as_ref().unwrap().ds.lock().unwrap();
    let tombstones = ds.store.as_ref().unwrap().photo_tombstones_with_path().unwrap();
    assert!(tombstones.contains(&(rel_expected, hash_hex)), "删除视频必须写入对应同步删除墓碑（防对端复活）");
}

fn vids_first_name(ctx: &Ctx, date: &str) -> String {
    let dp = ctx.get("/api/daily/photos", &[("project", &ctx.project), ("date", date), ("month", "2026-12"), ("source", "all")]);
    dp["data"]["videos"][0]["name"].as_str().unwrap().to_string()
}

fn make_tiny_valid_jpeg() -> Vec<u8> {
    // 用 itm-docs 同一 image crate 编码 4x6 竖图 JPEG（避免依赖手写的字节）
    let img = image::RgbImage::from_pixel(4, 6, image::Rgb([200, 30, 30]));
    let mut buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut buf, image::ImageFormat::Jpeg).unwrap();
    buf.into_inner()
}

fn base64_simple(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        s.push(T[((n >> 18) & 63) as usize] as char);
        s.push(T[((n >> 12) & 63) as usize] as char);
        s.push(if chunk.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        s.push(if chunk.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    s
}

#[test]
fn videos_export_zip_original_bytes_and_deterministic_and_reports_unaffected() {
    let ctx = Ctx::new("export");
    let date = "2026-12-12";
    let va = make_payload(33, 60_000);
    let vb = make_payload(44, 45_000);
    let snap = ctx.upload_videos(date, &[("a.mp4".into(), va.clone()), ("b.mov".into(), vb.clone())], 16 * 1024);
    assert_eq!(snap["result"]["videoSaved"].as_u64().unwrap_or(0), 2, "应入库 2 个视频（videoSaved）: {snap}");
    assert_eq!(snap["result"]["saved"], 0, "照片 saved 恒为 0");
    assert_eq!(snap["result"]["photos"], json!([]));

    let blobs_before = ctx.get("/api/daily/photos", &[("project", &ctx.project), ("date", date), ("month", "2026-12"), ("source", "all")]);

    // 通过 tasks/export 后台任务导出视频包两次（同一天范围），验证两次字节完全一致
    let run_export = || -> Vec<u8> {
        let r = ctx.post("/api/tasks/export", json!({
            "export_kind": "videos", "project": ctx.project, "month": "2026-12", "date": date, "daily_scope": "day"
        }));
        assert_eq!(r["ok"], true, "导出任务启动失败: {r}");
        let tid = r["data"]["task"].as_str().unwrap();
        let fin = ctx.wait_task(tid);
        assert_eq!(fin["state"], "done", "导出任务未成功: {fin}");
        let fname = fin["result"]["filename"].as_str().unwrap().to_string();
        let p = ctx.data_dir().parent().unwrap().join("outputs").join(&fname);
        std::fs::read(&p).unwrap()
    };
    let zip1 = run_export();
    let zip2 = run_export();
    assert_eq!(zip1, zip2, "同数据同范围两次导出视频包必须逐字节一致（确定性）");

    // 解压核对视频原字节与清单 CSV
    let tmp_zip = ctx.base.join("verify.zip");
    std::fs::write(&tmp_zip, &zip1).unwrap();
    let f = std::fs::File::open(&tmp_zip).unwrap();
    let mut za = zip::ZipArchive::new(f).unwrap();
    let mut has_csv = false;
    let mut found_va = false;
    let mut found_vb = false;
    for i in 0..za.len() {
        let mut entry = za.by_index(i).unwrap();
        if entry.name() == "视频清单.csv" {
            has_csv = true;
            use std::io::Read;
            let mut txt = String::new();
            entry.read_to_string(&mut txt).unwrap();
            assert!(txt.starts_with('\u{feff}'), "清单 CSV 必须带 UTF-8 BOM 供 Excel 直接打开");
            assert!(txt.lines().count() >= 3, "清单应含表头 + 2 个视频: {txt}");
        } else {
            use std::io::Read;
            let mut b = Vec::new();
            entry.read_to_end(&mut b).unwrap();
            if b == va { found_va = true; }
            if b == vb { found_vb = true; }
        }
    }
    assert!(has_csv && found_va && found_vb, "视频包内必须含原字节视频与清单 CSV");

    // Word/Excel 不包含视频：本页视频不在实测目录，导出的实测报告 media 条目只含实测照片（此处实测目录 0 张照片 → 0 media）
    let _ = blobs_before;
    let wr = ctx.post("/api/tasks/export", json!({
        "export_kind": "fire-word", "project": ctx.project, "month": "2026-12", "sections": "all"
    }));
    assert_eq!(wr["ok"], true);
    let wfin = ctx.wait_task(wr["data"]["task"].as_str().unwrap());
    if wfin["state"] == "succeeded" {
        let fname = wfin["result"]["filename"].as_str().unwrap().to_string();
        let p = ctx.data_dir().parent().unwrap().join("outputs").join(fname);
        let zf = std::fs::File::open(&p).unwrap();
        let mut z = zip::ZipArchive::new(zf).unwrap();
        let media_cnt = (0..z.len()).filter(|i| z.by_index(*i).map(|e| e.name().starts_with("word/media/")).unwrap_or(false)).count();
        assert_eq!(media_cnt, 0, "实测目录无照片时不应嵌入任何媒体（视频绝不被带进 Word）");
    }
}

#[test]
fn forged_src_token_rejected_on_video_begin() {
    let ctx = Ctx::new("forged");
    let r = ctx.post("/api/daily/video/begin", json!({
        "project": ctx.project, "date": "2026-12-12",
        "files": [{ "name": "evil.mp4", "size": 1024, "src_token": "cv_forged_token_not_registered" }]
    }));
    assert_eq!(r["ok"], false, "伪造 src_token 必须被拒绝（防任意路径读取）: {r}");
}
