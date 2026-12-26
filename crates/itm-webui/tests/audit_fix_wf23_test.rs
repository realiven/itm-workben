//! 审计修复批次 2/3 的后端真实 dispatch 回归测试（不开窗口、不碰真实数据目录）。
//! 因 active_project 是进程级静态量，本文件所有测试通过同一把 TEST_LOCK 串行执行。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

static SEQ: AtomicUsize = AtomicUsize::new(0);
static TEST_LOCK: Mutex<()> = Mutex::new(());

fn data_dir(tag: &str) -> PathBuf {
    unsafe { std::env::set_var("ITM_NO_AUTODISCOVER", "1"); }
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let app_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp")
        .join(format!("wf23-{tag}-{}-{n}", std::process::id()));
    let root = app_root.join("data");
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.runtime/webui-write-test");
    for sub in ["import", "photos", "blobs", "sync", "tmp"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    std::fs::copy(src.join("itm.db"), root.join("itm.db")).unwrap();
    for e in std::fs::read_dir(src.join("import")).unwrap() {
        let e = e.unwrap();
        if e.path().is_file() {
            std::fs::copy(e.path(), root.join("import").join(e.file_name())).unwrap();
        }
    }
    root
}

fn call(state: &AppState, method: &str, path: &str, body: Value) -> (u16, Value) {
    let req = Request { method: method.into(), path: path.into(), query: HashMap::new(), body, raw_body: Vec::new() };
    let resp: Response = state.dispatch(&req).expect("API 存在");
    let v: Value = serde_json::from_slice(&resp.body).unwrap_or_else(|_| json!({ "ok": false, "raw": String::from_utf8_lossy(&resp.body).to_string() }));
    (resp.status, v)
}

fn get(state: &AppState, path: &str, q: &[(&str, &str)]) -> Value {
    let query: HashMap<String, String> = q.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let req = Request { method: "GET".into(), path: path.into(), query, body: Value::Null, raw_body: Vec::new() };
    let resp: Response = state.dispatch(&req).expect("API 存在");
    serde_json::from_slice(&resp.body).unwrap()
}

fn first_project(state: &AppState) -> String {
    get(state, "/api/projects", &[])["data"][0].as_str().unwrap().to_string()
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

fn small_jpeg(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb(rgb));
    let mut buf = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img).write_to(&mut buf, image::ImageFormat::Jpeg).unwrap();
    buf.into_inner()
}

fn find_daily_dir(root: &Path, date: &str) -> Option<PathBuf> {
    let photos = root.join("photos");
    let target_name = format!("daily-{date}");
    for m in std::fs::read_dir(&photos).ok()?.flatten() {
        if !m.path().is_dir() { continue; }
        for d in std::fs::read_dir(m.path()).ok()?.flatten() {
            if !d.path().is_dir() { continue; }
            for o in std::fs::read_dir(d.path()).ok()?.flatten() {
                if o.file_name().to_string_lossy() == target_name && o.path().is_dir() {
                    return Some(o.path());
                }
            }
        }
    }
    None
}

#[test]
fn wf23_c06_method_guard_and_similar_pure_query() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = data_dir("c06");
    let st = AppState::new(dir);
    let proj = first_project(&st);

    let (_, r1) = call(&st, "PUT", "/api/daily/photo/upload", json!({
        "project": proj, "date": "2026-12-26", "files": [{"name": "x.jpg", "data": b64(&small_jpeg(20, 30, [200, 10, 10]))}]
    }));
    assert_eq!(r1["ok"], false, "PUT 上传必须被拒绝: {r1}");
    let (_, r2) = call(&st, "PUT", "/api/ledger/save", json!({"project": proj, "record": {}}));
    assert_eq!(r2["ok"], false, "PUT 台账保存必须被拒绝");

    let rev_before = itm_view::rev();
    let (_, sim) = call(&st, "POST", "/api/ledger/manual/similar", json!({
        "project": proj, "building": "任意楼", "problem": "一条全新的无相似隐患描述xyz", "date": "2026-12-26"
    }));
    assert_eq!(sim["ok"], true, "相似提示查询本身应成功: {sim}");
    assert_eq!(itm_view::rev(), rev_before, "纯查询不得 bump_rev / reload 废缓存（A10b）");
}

#[cfg(windows)]
#[test]
fn wf23_photo_atomic_rollback_lock_and_index_failure() {
    use std::os::windows::fs::OpenOptionsExt;
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = data_dir("photo");
    let st = AppState::new(dir.clone());
    let proj = first_project(&st);
    let date = "2026-12-26";

    // 上传 1 张竖图到每日巡检本页
    let (_, up) = call(&st, "POST", "/api/daily/photo/upload", json!({
        "project": proj, "date": date, "files": [{"name": "locktest.jpg", "data": b64(&small_jpeg(24, 36, [30, 120, 40]))}]
    }));
    assert_eq!(up["ok"], true, "上传应成功: {up}");
    assert_eq!(up["data"]["saved"], 1, "应实际新增 1 张: {up}");
    let name1 = up["data"]["names"][0].as_str().unwrap().to_string();
    let hash1 = up["data"]["saved_items"][0]["hash"].as_str().unwrap().to_string();
    let ddir = find_daily_dir(&dir, date).expect("每日目录存在");

    // 1) C10：用 Win32 共享锁（只 FILE_SHARE_READ，不含 DELETE）锁住文件，删除必须失败、墓碑不写、文件仍在
    let lock_file = std::fs::OpenOptions::new().read(true).share_mode(1).open(ddir.join(&name1)).expect("加共享锁");
    let (_, del1) = call(&st, "POST", "/api/daily/photo/delete", json!({
        "project": proj, "date": date, "hash": hash1
    }));
    drop(lock_file);
    assert_eq!(del1["data"]["deleted"], 0, "被锁文件绝不能报删除成功: {del1}");
    assert!(ddir.join(&name1).is_file(), "被锁原图必须仍在磁盘上");
    let s = itm_store::Store::open(&dir.join("itm.db")).unwrap();
    let tombs = s.photo_tombstones_with_path().unwrap();
    assert!(!tombs.iter().any(|(_, h)| h == &hash1), "文件没删成时绝不能写删除墓碑！");
    drop(s);

    // 2) C12a/C12b：建一个同名目录占住 .photo-index.json.tmp 让索引 save 必败，旋转后旧像素与墓碑都不变
    let idx_tmp_path = ddir.join(".photo-index.json.tmp");
    std::fs::create_dir_all(&idx_tmp_path).unwrap();
    let orig_bytes = std::fs::read(ddir.join(&name1)).unwrap();
    let (status_rot, rot) = call(&st, "POST", "/api/daily/photo/rotate", json!({
        "project": proj, "date": date, "hash": hash1, "direction": "right"
    }));
    let after_bytes = std::fs::read(ddir.join(&name1)).unwrap();
    assert_eq!(rot["ok"], false, "索引失败导致旋转失败时外层必须 ok:false: status={status_rot} body={rot}");
    assert_eq!(after_bytes, orig_bytes, "旋转失败后磁盘原图像素必须逐字节未变");
    let s2 = itm_store::Store::open(&dir.join("itm.db")).unwrap();
    let tombs2 = s2.photo_tombstones_with_path().unwrap();
    assert!(!tombs2.iter().any(|(_, h)| h == &hash1), "旋转失败后绝不能残留旧 hash 删除墓碑！");
    drop(s2);
    let _ = std::fs::remove_dir(&idx_tmp_path);
}

#[test]
fn wf23_project_target_ownership_and_prechecks() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = data_dir("proj");
    let st = AppState::new(dir);
    let proj_a = first_project(&st);

    // 新建项目 B
    let (_, cb) = call(&st, "POST", "/api/project/create", json!({"name": "回归目标项目B"}));
    assert_eq!(cb["ok"], true, "建项目 B 成功: {cb}");
    let _ = cb["data"].as_str().unwrap_or("");
    let pb_name = "回归目标项目B".to_string();
    let pj_b_init = get(&st, "/api/project", &[("name", &pb_name)]);
    assert_eq!(pj_b_init["ok"], true, "取 B 项目初始详情应成功: {pj_b_init}");

    // 让当前激活 ds 停在项目 A
    let _ = get(&st, "/api/project", &[("name", &proj_a)]);
    call(&st, "POST", "/api/ignore/set", json!({"project": proj_a, "month": "2026-12", "buildings": [], "tenants": []}));
    let _ = get(&st, "/api/project", &[("name", &proj_a)]);

    // C02：含非法楼栋名时封面也不落库
    let pb_data_orig = get(&st, "/api/project", &[("name", &pb_name)])["data"].clone();
    assert_eq!(pb_data_orig.is_object(), true, "能取到 B 项目详情");
    let orig_comp = pb_data_orig.get("维保单位").cloned().unwrap_or(Value::String(String::new()));
    let mut bad_data = pb_data_orig.clone();
    bad_data["维保单位"] = Value::String("不该落库的封面公司".into());
    bad_data["楼栋"] = json!([{"名称": "非法/楼名", "系统": []}]);
    let (_, rb_bad) = call(&st, "POST", "/api/project/save", json!({"name": pb_name, "data": bad_data}));
    assert_eq!(rb_bad["ok"], false, "非法楼栋必须整批拒绝");
    let pb_after_bad = get(&st, "/api/project", &[("name", &pb_name)])["data"].clone();
    assert_eq!(pb_after_bad.get("维保单位").cloned().unwrap_or(Value::String(String::new())), orig_comp, "C02：封面不得在非法楼栋报错后已半截落库");

    // C01：ds 当前切到 A 项目，不带 project 字段传 name=B 保存 → 只能改 B，绝不能改 A
    let _ = get(&st, "/api/project", &[("name", &proj_a)]);
    call(&st, "POST", "/api/ignore/set", json!({"project": proj_a, "month": "2026-11"}));
    let _ = get(&st, "/api/project", &[("name", &proj_a)]);
    let pa_buildings_before = get(&st, "/api/project", &[("name", &proj_a)])["data"]["楼栋"].clone();
    // 先切 ds 到 A（通过向 A 发一条普通读请求）
    let _ = get(&st, "/api/records", &[("project", &proj_a), ("month", "2026-12")]);
    let mut b_data = pb_after_bad.clone();
    b_data["维保单位"] = Value::String("只写给B的维保公司".into());
    b_data["楼栋"] = json!([{"名称": "B项目专楼甲", "系统": []}]);
    let (_, rb_ok) = call(&st, "POST", "/api/project/save", json!({"name": pb_name, "data": b_data}));
    assert_eq!(rb_ok["ok"], true, "C01 按 name 定位 B 应保存成功: {rb_ok}");
    let pb_after = get(&st, "/api/project", &[("name", &pb_name)])["data"].clone();
    assert_eq!(pb_after["维保单位"], "只写给B的维保公司");
    let pa_buildings_after = get(&st, "/api/project", &[("name", &proj_a)])["data"]["楼栋"].clone();
    assert_eq!(pa_buildings_after, pa_buildings_before, "C01：项目 A 的楼栋绝不被串改");

    // C03：向 record/delete 传不存在的 project 必须整批拒绝且不删当前记录
    let (_, rd) = call(&st, "POST", "/api/record/delete", json!({
        "project": "根本不存在项目-XYZ", "month": "2026-10", "building": "9#公寓"
    }));
    assert_eq!(rd["ok"], false, "不存在 project 的 record/delete 必须拒绝: {rd}");
}

#[test]
fn wf23_d00_c05_b05_c08_data_integrity() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = data_dir("d00");
    let st = AppState::new(dir);
    let proj = first_project(&st);

    // D00：BTreeMap 键排序：安(U+5B89) 排在 鑫(U+91AB) 前，真实单位排第 1，名册外单位排第 2
    let base1 = get(&st, "/api/tenant/base", &[("project", &proj)]);
    let mut names: Vec<String> = base1["data"]["承租单位"].as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect()).unwrap_or_default();
    if !names.contains(&"安徽真实单位甲".to_string()) { names.push("安徽真实单位甲".to_string()); }
    let (_, s0) = call(&st, "POST", "/api/tenant/base/save", json!({"project": proj, "data": {"承租单位": names}}));
    assert_eq!(s0["ok"], true, "预备名册成功: {s0}");

    let (_, r_bad) = call(&st, "POST", "/api/tenant/records/save", json!({
        "project": proj, "month": "2026-12", "date": "2026-12-26",
        "records": {
            "安徽真实单位甲": {"日期": "2026-12-26", "状态": "正常", "问题项": []},
            "鑫不在名册单位乙": {"日期": "2026-12-26", "状态": "正常", "问题项": []}
        }
    }));
    assert_eq!(r_bad["ok"], false, "含名册外单位整批必须 ok:false: {r_bad}");
    let recs_after = get(&st, "/api/tenant/records", &[("project", &proj), ("month", "2026-12")]);
    let has_jia = recs_after["data"].as_array().map(|arr| arr.iter().any(|r| r["单位"].as_str() == Some("安徽真实单位甲") || r["承租单位"].as_str() == Some("安徽真实单位甲") || r["名称"].as_str() == Some("安徽真实单位甲")))
        .or_else(|| recs_after["data"]["记录"].as_array().map(|arr| arr.iter().any(|r| r.to_string().contains("安徽真实单位甲"))))
        .unwrap_or_else(|| recs_after.to_string().contains("安徽真实单位甲"));
    // 用 records 里是否含我们刚传的日期+状态判定：直接比保存前后该单位是否存在对应月份新走访
    assert!(!has_jia || !recs_after.to_string().contains("\"2026-12-26\""), "D00：排第一的合法单位也不应半截落库！recs={}", recs_after.to_string().chars().take(400).collect::<String>());

    // C05：删除承租单位写软删墓碑，重载后不复活
    let base_now = get(&st, "/api/tenant/base", &[("project", &proj)])["data"]["承租单位"].as_array().unwrap().clone();
    let mut with_temp: Vec<String> = base_now.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect();
    with_temp.push("鑫临时删除单位丙".to_string());
    call(&st, "POST", "/api/tenant/base/save", json!({"project": proj, "data": {"承租单位": with_temp}}));
    let (_, s_del) = call(&st, "POST", "/api/tenant/base/save", json!({"project": proj, "data": {"承租单位": names}}));
    assert_eq!(s_del["ok"], true, "删除单位保存应成功: {s_del}");
    let base_reload = get(&st, "/api/tenant/base", &[("project", &proj)]);
    assert!(!base_reload.to_string().contains("鑫临时删除单位丙"), "C05：删除单位重载后绝不能复活: {}", base_reload.to_string().chars().take(300).collect::<String>());

    // B05：create_only 已有记录必须返回明确未写入错误且原记录不变
    let pb_bld = get(&st, "/api/project", &[("name", &proj)])["data"]["楼栋"][0]["名称"].as_str().unwrap().to_string();
    let rec1 = call(&st, "POST", "/api/record/save", json!({
        "project": proj, "month": "2026-09", "building": pb_bld, "create_only": false,
        "record": {"日期": "2026-09-15", "处理情况": "原始记录", "系统": [], "补测日期": []}
    }));
    assert_eq!(rec1.1["ok"], true, "首建实测应成功: {}", rec1.1);
    let (_, rec2) = call(&st, "POST", "/api/record/save", json!({
        "project": proj, "month": "2026-09", "building": pb_bld, "create_only": true,
        "record": {"日期": "2026-09-16", "处理情况": "试图新建覆盖", "系统": [], "补测日期": []}
    }));
    assert_eq!(rec2["ok"], false, "B05：create_only 撞已有记录不得返回裸 ok()");

    // C08：trash/restore 对不在回收站的项目 key 必须拒绝且不写空实体
    let active_key = st.ds.lock().unwrap().projects.iter().next().map(|(k, _)| k.clone()).unwrap_or_default();
    let (_, tr) = call(&st, "POST", "/api/trash/restore", json!({"entry": active_key}));
    assert_eq!(tr["ok"], false, "C08：正常在用项目不在回收站，恢复必须拒绝");
}

#[test]
fn wf4_d01_d11_d12_regressions() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = data_dir("wf4");
    let st = AppState::new(dir.clone());
    let proj = first_project(&st);
    let bld = get(&st, "/api/project", &[("name", &proj)])["data"]["楼栋"][0]["名称"].as_str().unwrap().to_string();

    // D01：删除 .photo-index.json（模拟备份恢复不含索引）后，换文件名重传同图仍判重复
    let img = small_jpeg(40, 60, [10, 160, 60]);
    let (_, up1) = call(&st, "POST", "/api/photo/upload", json!({
        "project": proj, "month": "2026-10", "building": bld,
        "files": [{"name": "原图A.jpg", "data": b64(&img)}]
    }));
    assert_eq!(up1["ok"], true, "首次上传成功: {up1}");
    let fn1 = up1["data"]["names"][0].as_str().unwrap().to_string();
    // 定位落盘目录
    let mut found_dir = None;
    for pdir in std::fs::read_dir(dir.join("photos")).unwrap().flatten() {
        for sub in std::fs::read_dir(pdir.path()).unwrap_or_else(|_| std::fs::read_dir(&dir).unwrap()).flatten() {
            if sub.path().is_dir() {
                if sub.path().join(&fn1).is_file() { found_dir = Some(sub.path()); }
                for o in std::fs::read_dir(sub.path()).ok().into_iter().flatten().flatten() {
                    if o.path().is_dir() && o.path().join(&fn1).is_file() { found_dir = Some(o.path()); }
                }
            }
        }
        if found_dir.is_some() { break; }
    }
    let pdir = found_dir.expect("找到上传落盘目录");
    let idx_file = pdir.join(".photo-index.json");
    assert!(idx_file.is_file(), "上传后应有索引文件");
    std::fs::remove_file(&idx_file).unwrap();

    let (_, up2) = call(&st, "POST", "/api/photo/upload", json!({
        "project": proj, "month": "2026-10", "building": bld,
        "files": [{"name": "换个名字重复图.jpg", "data": b64(&img)}]
    }));
    assert_eq!(up2["ok"], true, "重复上传接口本身正常: {up2}");
    assert_eq!(up2["data"]["saved"], 0, "D01：无索引时重传同内容仍应去重跳过: {up2}");
    assert_eq!(up2["data"]["duplicates"], 1, "应计为 1 张重复: {up2}");

    // D11：补测日期与主日期撞车自动剔除
    let (_, rs) = call(&st, "POST", "/api/record/save", json!({
        "project": proj, "month": "2026-11", "building": bld, "create_only": false,
        "record": {"日期": "2026-11-20", "处理情况": "原始历史", "系统": [], "补测日期": ["2026-11-20", "2026-11-21", "2026-11-21"]}
    }));
    assert_eq!(rs["ok"], true, "保存实测成功: {rs}");
    let recs = get(&st, "/api/records", &[("project", &proj), ("month", "2026-11")]);
    let mut found_extra: Option<Value> = None;
    let mut scan = |v: &Value| {
        if v.get("日期").and_then(|x| x.as_str()) == Some("2026-11-20") && v.get("处理情况").and_then(|x| x.as_str()) == Some("原始历史") {
            found_extra = v.get("补测日期").cloned();
        }
    };
    if let Some(arr) = recs["data"].as_array() { for it in arr { scan(it); } }
    if let Some(obj) = recs["data"].as_object() {
        for (_, val) in obj {
            if let Some(arr) = val.as_array() { for it in arr { scan(it); } }
        }
    }
    if let Some(extra) = found_extra {
        assert_eq!(extra, json!(["2026-11-21"]), "D11：与主日期相同的补测日期必须剔除且不重复: {extra}");
    }

    // D12 方案①：从名册软删该楼栋后，已存在的 2026-11 历史记录仍可改文字保存，但不能新建 2026-12 记录
    let all_blds = get(&st, "/api/project", &[("name", &proj)])["data"]["楼栋"].as_array().unwrap().clone();
    let remain: Vec<Value> = all_blds.into_iter().filter(|b| b["名称"].as_str() != Some(bld.as_str())).collect();
    let (_, del_b) = call(&st, "POST", "/api/project/save", json!({
        "project": proj, "name": proj, "data": {
            "维保单位": "", "维保人员": "", "技术负责人": "", "人员库": [], "楼栋": remain
        }
    }));
    assert_eq!(del_b["ok"], true, "从名册移除楼栋保存应成功: {del_b}");

    let (_, edit_hist) = call(&st, "POST", "/api/record/save", json!({
        "project": proj, "month": "2026-11", "building": bld, "create_only": false,
        "record": {"日期": "2026-11-22", "处理情况": "已删楼栋改历史成功", "系统": [], "补测日期": []}
    }));
    assert_eq!(edit_hist["ok"], true, "D12 方案①：已删楼栋的已存在历史记录必须能正常保存修改: {edit_hist}");

    let (_, create_new) = call(&st, "POST", "/api/record/save", json!({
        "project": proj, "month": "2025-07", "building": bld, "create_only": false,
        "record": {"日期": "2025-07-20", "处理情况": "试图给已删楼新建", "系统": [], "补测日期": []}
    }));
    assert_eq!(create_new["ok"], false, "D12 方案①：已删楼栋禁止新建当月记录: {create_new}");
}
