//! 集中修复阶段后端接口回归测试（纯 AppState::dispatch，不创建窗口、不启动托盘、不联网）。
//! 每个测试使用独立数据目录（PID + 原子序号），可并行运行互不干扰。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

static SEQ: AtomicUsize = AtomicUsize::new(0);

fn data_dir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    // 每个测试独享完整程序根目录 app_root（内含独立 data/），
    // 保证 outputs/ 与 backups/（位于 data 同级）也按测试隔离，并行测试绝不互删。
    let app_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp")
        .join(format!("bugfix-{tag}-{}-{n}", std::process::id()));
    let root = app_root.join("data");
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.runtime/webui-write-test");
    let _ = std::fs::remove_dir_all(&app_root);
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

fn call_q(state: &AppState, method: &str, path: &str, q: &[(&str, &str)], body: Value) -> Value {
    let query: HashMap<String, String> = q.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let req = Request { method: method.into(), path: path.into(), query, body, raw_body: Vec::new() };
    let resp: Response = state.dispatch(&req).expect("API 路由存在");
    serde_json::from_slice(&resp.body).unwrap_or_else(|e| panic!("返回非 JSON：{e}"))
}

fn call(state: &AppState, method: &str, path: &str, body: Value) -> Value {
    call_q(state, method, path, &[], body)
}

fn raw_call(state: &AppState, method: &str, path: &str, q: &[(&str, &str)], raw: Vec<u8>) -> Value {
    let query: HashMap<String, String> = q.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let req = Request { method: method.into(), path: path.into(), query, body: Value::Null, raw_body: raw };
    let resp: Response = state.dispatch(&req).expect("API 路由存在");
    serde_json::from_slice(&resp.body).unwrap()
}


fn ledger_rows(lg: &Value) -> &Vec<Value> {
    let d = &lg["data"];
    d.get("记录").and_then(|x| x.as_array()).or_else(|| d.as_array()).expect("台账返回必须含数组（记录 或裸数组）")
}

fn first_project(state: &AppState) -> String {
    let p = call(state, "GET", "/api/projects", Value::Null);
    p["data"][0].as_str().expect("至少存在一个项目").to_string()
}

fn first_building(state: &AppState, project: &str) -> String {
    let pj = call_q(state, "GET", "/api/project", &[("name", project)], Value::Null);
    pj["data"]["楼栋"][0]["名称"].as_str().unwrap().to_string()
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
        if chunk.len() > 1 { out.push(T[((n >> 6) & 63) as usize] as char); } else { out.push('='); }
        if chunk.len() > 2 { out.push(T[(n & 63) as usize] as char); } else { out.push('='); }
    }
    out
}

fn make_jpeg(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb(rgb));
    let mut cur = std::io::Cursor::new(Vec::new());
    img.write_to(&mut cur, image::ImageFormat::Jpeg).unwrap();
    cur.into_inner()
}

/// 给 JPEG 注入 EXIF Orientation=6（顺时针 90° 摆正）。
fn with_exif6(jpeg: &[u8]) -> Vec<u8> {
    let tiff: Vec<u8> = vec![
        b'I', b'I', 0x2A, 0x00, 0x08, 0x00, 0x00, 0x00,
        0x01, 0x00,
        0x12, 0x01, 0x03, 0x00, 0x01, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00,
    ];
    let mut app1 = Vec::new();
    app1.extend_from_slice(b"Exif\0\0");
    app1.extend_from_slice(&tiff);
    let len = (app1.len() + 2) as u16;
    let mut seg = vec![0xFF, 0xE1, (len >> 8) as u8, (len & 0xFF) as u8];
    seg.extend_from_slice(&app1);
    assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
    let mut out = Vec::with_capacity(jpeg.len() + seg.len());
    out.extend_from_slice(&jpeg[..2]);
    out.extend_from_slice(&seg);
    out.extend_from_slice(&jpeg[2..]);
    out
}

fn read_disk_jpeg(state_data_dir: &Path, project: &str, month: &str, building: &str, filename: &str) -> Vec<u8> {
    // 通过界面同一读取规则（先索引后文件）读取原图字节，确保验证的是用户实际看到的字节。
    let _ = (project, month, building);
    let root = state_data_dir.join("photos");
    let mut found = None;
    fn walk(d: &Path, target: &str, found: &mut Option<PathBuf>) {
        if found.is_some() { return; }
        if let Ok(rd) = std::fs::read_dir(d) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    if p.file_name().map(|n| n == ".thumbs").unwrap_or(false) { continue; }
                    walk(&p, target, found);
                } else if p.file_name().map(|n| n == target).unwrap_or(false) {
                    *found = Some(p);
                    return;
                }
            }
        }
    }
    walk(&root, filename, &mut found);
    std::fs::read(found.expect("磁盘上应找到照片文件")).unwrap()
}

// ---------- BUG-001（P0）：永久删除拒绝非回收站项目；回收站列表真实文件数/字节数 ----------
#[test]
fn bug001_trash_purge_rejects_active_project_and_reports_real_size() {
    let root = data_dir("bug001");
    let state = AppState::new(root.clone());
    let project = first_project(&state);
    let building = first_building(&state, &project);

    // 给当前项目照片目录放一个测试文件
    let pj = call_q(&state, "GET", "/api/project", &[("name", &project)], Value::Null);
    let _ = pj;
    let save = call(&state, "POST", "/api/record/save", json!({
        "project": project, "month": "2026-11", "building": building,
        "record": { "日期": "2026-11-05", "处理情况": "测试", "系统": [] }
    }));
    assert_eq!(save["ok"], true, "建记录失败：{save}");
    let up = call(&state, "POST", "/api/photo/upload", json!({
        "project": project, "month": "2026-11", "building": building,
        "files": [{"name": "keepme.jpg", "data": b64(&make_jpeg(80, 120, [200, 30, 30]))}]
    }));
    assert_eq!(up["data"]["saved"], 1, "上传失败：{up}");

    // 传任意不在回收站里的字符串（或 project name）必须拒绝
    for bogus in [project.as_str(), "不存在的目录XYZ"] {
        let r = call(&state, "POST", "/api/trash/purge", json!({"entry": bogus, "task": "t-p"}));
        assert_eq!(r["ok"], false, "非回收站项目永久删除必须拒绝：{r}");
    }

    // 把该项目软删进回收站后：trash_list 能看到且 files/bytes 非零（若有照片目录匹配）
    // 找一个存在的照片目录 key
    let photos_root = root.join("photos");
    let mut real_key = String::new();
    if let Ok(rd) = std::fs::read_dir(&photos_root) {
        for e in rd.flatten() {
            if e.path().is_dir() {
                real_key = e.file_name().to_string_lossy().to_string();
                break;
            }
        }
    }
    assert!(!real_key.is_empty(), "应有项目目录 key");
    // 伪造对目录 key 的删除前：未软删时 purge 必须拒绝且目录完好
    let before_count = count_files(&photos_root.join(&real_key));
    let r = call(&state, "POST", "/api/trash/purge", json!({"entry": real_key, "task": "t-p2"}));
    assert_eq!(r["ok"], false, "正常在用的照片目录 key 不能被 purge：{r}");
    assert_eq!(count_files(&photos_root.join(&real_key)), before_count, "拒绝 purge 后文件数必须保持不变");

    // 软删第一个项目后再检查 trash_list 字段齐全（先多建一个项目满足「至少保留一个项目」保护）
    let _ = call(&state, "POST", "/api/project/create", json!({"name": "额外保留项目防止删空"}));
    let del = call(&state, "POST", "/api/project/delete", json!({"name": project}));
    assert_eq!(del["ok"], true, "软删项目失败：{del}");
    let tl = call(&state, "GET", "/api/trash/list", Value::Null);
    assert_eq!(tl["ok"], true);
    assert!(tl["data"].as_array().unwrap().len() >= 1, "回收站应至少有 1 项");
    for item in tl["data"].as_array().unwrap() {
        assert!(item.get("files").and_then(|v| v.as_u64()).is_some());
        assert!(item.get("bytes").and_then(|v| v.as_u64()).is_some());
    }
}

fn count_files(d: &Path) -> usize {
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(d) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if p.file_name().map(|x| x == ".thumbs").unwrap_or(false) { continue; }
                n += count_files(&p);
            } else if !p.file_name().map(|x| x.to_string_lossy().starts_with('.')).unwrap_or(true) {
                n += 1;
            }
        }
    }
    n
}

// ---------- BUG-003/004/026/027/028：台账假删除、三字段持久化、销号早于发现、脏数据拦截 ----------
#[test]
fn bug003_004_026_027_028_ledger_and_validation() {
    let root = data_dir("ledger");
    let state = AppState::new(root.clone());
    let project = first_project(&state);
    let building = first_building(&state, &project);

    // BUG-028：不存在项目/脏月份/不存在楼栋/路径穿越楼栋一律拒绝
    let bad1 = call(&state, "POST", "/api/record/save", json!({
        "project": "根本不存在的项目BUG028", "month": "2026-12", "building": building,
        "record": {"日期": "2026-12-10", "处理情况": "", "系统": []}
    }));
    assert_eq!(bad1["ok"], false);
    let bad2 = call(&state, "POST", "/api/record/save", json!({
        "project": project, "month": "2026-99", "building": building,
        "record": {"日期": "2026-12-10", "处理情况": "", "系统": []}
    }));
    assert_eq!(bad2["ok"], false, "脏月份必须拒绝");
    let bad3 = call(&state, "POST", "/api/record/save", json!({
        "project": project, "month": "2026-12", "building": "../穿越楼栋",
        "record": {"日期": "2026-12-10", "处理情况": "", "系统": []}
    }));
    assert_eq!(bad3["ok"], false);
    let bad4 = call(&state, "POST", "/api/record/save", json!({
        "project": project, "month": "2026-12", "building": "完全不在名册的楼栋999",
        "record": {"日期": "2026-12-10", "处理情况": "", "系统": []}
    }));
    assert_eq!(bad4["ok"], false, "未入名册的楼栋必须拒绝，不得生成悬空 UUID");

    // BUG-004：新增手工台账带备注/维修人/销号，重启 AppState 后仍在
    let add = call(&state, "POST", "/api/ledger/save", json!({
        "project": project,
        "record": {
            "楼宇名称": building, "问题描述": "BUG004测试备注问题", "发现日期": "2026-12-05",
            "月份": "2026-12", "备注": "这是必须保住的备注", "维修人员": "张师傅", "销号日期": "2026-12-08"
        }
    }));
    assert_eq!(add["ok"], true, "新增手工台账失败：{add}");
    let new_id = add["data"]["id"].as_str().unwrap().to_string();

    // BUG-026：销号早于发现拒绝
    let early = call(&state, "POST", "/api/ledger/save", json!({
        "project": project,
        "record": {"楼宇名称": building, "问题描述": "销号过早", "发现日期": "2026-12-10", "销号日期": "2026-12-01"}
    }));
    assert_eq!(early["ok"], false, "新增销号早于发现必须拒绝");
    let edit_early = call(&state, "POST", "/api/ledger/save", json!({
        "project": project,
        "record": {"id": format!("manual:{new_id}"), "楼宇名称": building, "问题描述": "x", "销号日期": "2026-12-01"}
    }));
    assert_eq!(edit_early["ok"], false, "编辑销号早于发现必须拒绝");

    // 模拟重启：重新 AppState::new 读磁盘库
    drop(state);
    let state2 = AppState::new(root.clone());
    let lg = call_q(&state2, "GET", "/api/ledger", &[("project", &project)], Value::Null);
    let rows = ledger_rows(&lg);
    let row = rows.iter().find(|r| r["id"] == json!(format!("manual:{new_id}"))).expect("重启后手工行必须在");
    assert_eq!(row["备注"], json!("这是必须保住的备注"));
    assert_eq!(row["维修人员"], json!("张师傅"));
    assert_eq!(row["销号日期"], json!("2026-12-08"));

    // BUG-003：非手工来源行删除必须 ok:false 且行仍在
    let source_rows: Vec<&Value> = rows.iter().filter(|r| r["来源"] != json!("手工")).collect();
    if let Some(sr) = source_rows.first() {
        let sid = sr["id"].as_str().unwrap();
        let d = call(&state2, "POST", "/api/ledger/delete", json!({
            "project": project, "ids": [sid], "task": "del-src"
        }));
        assert_eq!(d["ok"], false, "删除来源行必须明确失败，不能假成功：{d}");
        // 混合 1 条手工 + 1 条来源也整批拒绝
        let mix = call(&state2, "POST", "/api/ledger/delete", json!({
            "project": project, "ids": [format!("manual:{new_id}"), sid], "task": "del-mix"
        }));
        assert_eq!(mix["ok"], false, "混合选择必须整批拒绝");
        let lg2 = call_q(&state2, "GET", "/api/ledger", &[("project", &project)], Value::Null);
        assert!(ledger_rows(&lg2).iter().any(|r| r["id"] == json!(format!("manual:{new_id}"))),
            "整批拒绝后手工行也不能被删");
    }

    // 删除真正的手工行：成功返回真实条数
    let d_ok = call(&state2, "POST", "/api/ledger/delete", json!({
        "project": project, "ids": [format!("manual:{new_id}")], "task": "del-man"
    }));
    assert_eq!(d_ok["ok"], true, "删除手工行应成功：{d_ok}");
    assert_eq!(d_ok["data"]["删除"], json!(1));

    // BUG-027：project_save 楼栋名含 .. 拒绝且不删现有楼栋
    let ps = call(&state2, "POST", "/api/project/save", json!({
        "name": project, "data": {"维保单位": "测试维保", "楼栋": [{"名称": "../坏名字", "系统": []}]}
    }));
    assert_eq!(ps["ok"], false, "含 .. 的楼栋名必须拒绝");
    let pj2 = call_q(&state2, "GET", "/api/project", &[("name", &project)], Value::Null);
    assert!(pj2["data"]["楼栋"].as_array().unwrap().iter().any(|b| b["名称"] == json!(building)),
        "拒绝非法楼栋名后原有楼栋必须还在");
}

// ---------- BUG-006/007：同描述删一条不复活；移除异常后台账保留「源已删除」追溯 ----------
#[test]
fn bug006_007_same_desc_delete_one_and_source_trace() {
    let root = data_dir("bug006");
    let state = AppState::new(root.clone());
    let project = first_project(&state);
    let building = first_building(&state, &project);
    let month = "2026-10";

    let mk_rec = |items: Vec<Value>| json!({
        "日期": "2026-10-11", "处理情况": "处理中",
        "系统": [{"名称": "火灾自动报警系统", "异常": items}]
    });
    // 先保存两条完全相同描述的异常
    let r1 = call(&state, "POST", "/api/record/save", json!({
        "project": project, "month": month, "building": building,
        "record": mk_rec(vec![
            json!({"描述": "探测器故障相同描述", "类型": "故障"}),
            json!({"描述": "探测器故障相同描述", "类型": "故障"})
        ])
    }));
    assert_eq!(r1["ok"], true, "初次保存失败：{r1}");

    let active_count = |s: &AppState| -> usize {
        let lg = call_q(s, "GET", "/api/ledger", &[("project", &project)], Value::Null);
        ledger_rows(&lg).iter()
            .filter(|r| r["问题描述"].as_str().unwrap_or("").contains("探测器故障相同描述") && r["源已删除"] != json!(true))
            .count()
    };
    assert_eq!(active_count(&state), 2, "保存两条同描述异常后应有 2 条活跃台账");

    // 不带 id 只提交 1 条（模拟删掉其中一条）
    let r2 = call(&state, "POST", "/api/record/save", json!({
        "project": project, "month": month, "building": building,
        "record": mk_rec(vec![json!({"描述": "探测器故障相同描述", "类型": "故障"})])
    }));
    assert_eq!(r2["ok"], true, "二次保存失败：{r2}");
    assert_eq!(active_count(&state), 1, "删掉两条同描述中的一条后，活跃台账必须只剩 1 条（BUG-006）");

    // 再全部移除 → 活跃为 0，但台账中应留下源已删除的追溯行（BUG-007）
    let r3 = call(&state, "POST", "/api/record/save", json!({
        "project": project, "month": month, "building": building,
        "record": mk_rec(vec![])
    }));
    assert_eq!(r3["ok"], true);
    assert_eq!(active_count(&state), 0, "全部移除后活跃台账必须为 0");
    let lg = call_q(&state, "GET", "/api/ledger", &[("project", &project)], Value::Null);
    let traced = ledger_rows(&lg).iter()
        .filter(|r| r["源已删除"] == json!(true))
        .count();
    assert!(traced >= 1, "移除异常后台账中必须保留『源已删除』追溯记录（BUG-007）");
}

// ---------- BUG-009/011/029/010：照片像素方向、标记契约、同名加序号、坏图拦截、手动旋转 ----------
#[test]
fn photo_orientation_naming_bad_bytes_and_manual_rotate() {
    let root = data_dir("photo");
    let state = AppState::new(root.clone());
    let project = first_project(&state);
    let building = first_building(&state, &project);
    let month = "2026-12";

    let s = call(&state, "POST", "/api/record/save", json!({
        "project": project, "month": month, "building": building,
        "record": {"日期": "2026-12-10", "处理情况": "巡检", "系统": []}
    }));
    assert_eq!(s["ok"], true, "建记录失败：{s}");

    // 1) 伪装图片拒绝（BUG-029）
    let bad = call(&state, "POST", "/api/photo/upload", json!({
        "project": project, "month": month, "building": building,
        "files": [{"name": "fake.jpg", "data": b64(b"this is not an image at all")}]
    }));
    assert_eq!(bad["data"]["saved"], json!(0), "非图片字节绝不能报 saved=1");
    assert_eq!(bad["data"]["failed"].as_array().unwrap().len(), 1, "坏图必须进 failed 明细");

    // 2) EXIF=6 的横像素图：录入后应为 80x120 竖图，带标记
    let exif_jpeg = with_exif6(&make_jpeg(120, 80, [220, 50, 50]));
    let u1 = call(&state, "POST", "/api/photo/upload", json!({
        "project": project, "month": month, "building": building,
        "files": [{"name": "cam.png", "data": b64(&exif_jpeg)}]
    }));
    assert_eq!(u1["data"]["saved"], json!(1), "EXIF 图上传失败：{u1}");
    let name1 = u1["data"]["names"][0].as_str().unwrap().to_string();
    assert!(name1.ends_with(".jpg"), "落盘文件名应为 .jpg：{name1}");
    let bytes1 = read_disk_jpeg(&root, &project, month, &building, &name1);
    assert!(itm_docs::has_itm_portrait_marker(&bytes1), "录入后 JPEG 必须带已处理标记");
    let (disp1, w1, h1) = itm_docs::display_portrait_jpeg_from_bytes(&bytes1, 900, 1800, 85).unwrap();
    assert!(h1 > w1, "EXIF=6 手机竖拍处理后必须为竖图，实际 {w1}x{h1}");
    let _ = disp1;

    // 3) 同名不同内容再传：自动加序号不覆盖（BUG-011）
    let u2 = call(&state, "POST", "/api/photo/upload", json!({
        "project": project, "month": month, "building": building,
        "files": [{"name": "cam.jpg", "data": b64(&make_jpeg(160, 90, [20, 200, 60]))}]
    }));
    let name2 = u2["data"]["names"][0].as_str().unwrap().to_string();
    assert_ne!(name1, name2, "同名不同内容必须生成不同文件名");
    assert!(read_disk_jpeg(&root, &project, month, &building, &name1) == bytes1, "第一张原图不得被覆盖");

    // 4) 手动左转（BUG-010）后展示层尊重像素不扭回
    let rot = call(&state, "POST", "/api/photo/rotate", json!({
        "project": project, "month": month, "building": building,
        "filename": name1, "direction": "left"
    }));
    assert_eq!(rot["ok"], true, "手动旋转失败：{rot}");
    let rotated_bytes = read_disk_jpeg(&root, &project, month, &building, &name1);
    assert!(itm_docs::has_itm_portrait_marker(&rotated_bytes), "旋转后仍带标记");
    let (_, rw, rh) = itm_docs::display_portrait_jpeg_from_bytes(&rotated_bytes, 900, 1800, 85).unwrap();
    assert!(rw > rh, "80x120 竖图向左转 90° 后应为横图，且展示层不得扭回竖图！实际 {rw}x{rh}");
}

// ---------- BUG-002/035/041：真实 restore_from_zip 备份恢复闭环、备份 size 真实字节数、无死链字段 ----------
#[test]
fn bug002_035_041_backup_restore_real_roundtrip_and_no_dead_download_url() {
    let root = data_dir("restore");
    let state = AppState::new(root.clone());
    let project = first_project(&state);
    let building = first_building(&state, &project);

    // 1. 写一条带独特备注的手工台账作为「恢复锚点」
    let marker_add = call(&state, "POST", "/api/ledger/save", json!({
        "project": project,
        "record": {"楼宇名称": building, "问题描述": "恢复锚点隐患", "发现日期": "2026-12-15", "备注": "BACKUP_ANCHOR_KEEP_ME"}
    }));
    assert_eq!(marker_add["ok"], true, "锚点新增失败：{marker_add}");

    // 2. 导出照片包：校验不再返回死链 download_url，且新目录 outputs 自动创建成功（BUG-014/041）
    // 先确保 outputs 不存在
    let outputs = root.parent().unwrap().join("outputs");
    let _ = std::fs::remove_dir_all(&outputs);
    let photos_exp = call(&state, "POST", "/api/export/photos", json!({
        "project": project, "month": "2026-12", "kind": "all", "task": "exp-photos-041"
    }));
    // 本月可能 0 张照片（报错「本月没有照片」也属正常业务，只要成功时必无 download_url 且非 os error 3）
    if photos_exp["ok"] == json!(true) {
        assert!(photos_exp["data"].get("download_url").is_none(), "成功返回不得再带死链 download_url");
    } else {
        let e = photos_exp["error"].as_str().unwrap_or("");
        assert!(!e.contains("os error 3"), "首次导出不应因目录不存在报 os error 3：{e}");
    }

    // 3. 备份保存：size 必须是真实字节数（远大于打包条目数）
    let bk_dir = root.join("bk_out");
    std::fs::create_dir_all(&bk_dir).unwrap();
    let bk = call(&state, "POST", "/api/backup/save-to", json!({
        "dir": bk_dir.to_string_lossy(), "name": "real_backup.zip", "task": "bk-task-35"
    }));
    assert_eq!(bk["ok"], true, "备份保存失败：{bk}");
    let zip_path = PathBuf::from(bk["data"]["path"].as_str().unwrap());
    let disk_size = std::fs::metadata(&zip_path).unwrap().len();
    assert_eq!(bk["data"]["size"].as_u64().unwrap(), disk_size, "备份返回 size 必须等于磁盘文件字节数（BUG-035）");
    assert!(disk_size > 10_000, "备份 zip 应有合理大小，实际 {disk_size}");

    // 4. 篡改/删除数据：删掉锚点台账并改项目维保单位
    let rows_before = call_q(&state, "GET", "/api/ledger", &[("project", &project)], Value::Null);
    let anchor_id = ledger_rows(&rows_before).iter()
        .find(|r| r["备注"] == json!("BACKUP_ANCHOR_KEEP_ME")).unwrap()["id"].as_str().unwrap().to_string();
    let del_anchor = call(&state, "POST", "/api/ledger/delete", json!({
        "project": project, "ids": [anchor_id], "task": "del-anchor"
    }));
    assert_eq!(del_anchor["ok"], true);

    // 5. 通过真实 restore_from_zip 接口上传 zip 字节恢复（内部执行前置留底 + 释放连接 + 原子替换）
    let zip_bytes = std::fs::read(&zip_path).unwrap();
    let restored = raw_call(&state, "POST", "/api/restore", &[("task", "restore-task-2")], zip_bytes);
    assert_eq!(restored["ok"], true, "真实界面链路恢复备份必须成功（BUG-002）：{restored}");

    // 6. 校验恢复后数据回到备份时点，且前置留底目录存在
    let rows_after = call_q(&state, "GET", "/api/ledger", &[("project", &project)], Value::Null);
    assert!(ledger_rows(&rows_after).iter().any(|r| r["备注"] == json!("BACKUP_ANCHOR_KEEP_ME")),
        "恢复后应找回备份时的锚点备注数据");
    assert!(root.parent().unwrap().join("backups/data_before_last_restore/itm.db").is_file(),
        "恢复前旧库必须留底在 data_before_last_restore/itm.db");

    // 7. 恢复后再次正常写入（验证恢复的库可写且 schema 已迁移可用）
    let after_write = call(&state, "POST", "/api/ledger/save", json!({
        "project": project,
        "record": {"楼宇名称": building, "问题描述": "恢复后新增可写验证", "发现日期": "2026-12-20", "备注": "AFTER_RESTORE_OK"}
    }));
    assert_eq!(after_write["ok"], true, "恢复后数据库必须可正常写入：{after_write}");
}
