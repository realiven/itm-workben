//! 数据保护红线回归测试：同步签名身份文件异常时，所有本地业务写入口必须拒绝落库。
//! 对照底层 Store：signer 为 None 时 write_op_in_tx 只改物化投影而不写 op_log，
//! 因此绕过 Dataset::ensure_store_writable 直接调底层 store 的业务保存 handler 会造成静默丢数据/不同步。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

static TEST_LOCK: Mutex<()> = Mutex::new(());

fn make_data_dir() -> PathBuf {
    unsafe { std::env::set_var("ITM_NO_AUTODISCOVER", "1"); }
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let app_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp")
        .join(format!("write-guard-{}-{n}", std::process::id()));
    let root = app_root.join("data");
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.runtime/webui-write-test");
    for sub in ["import", "photos", "blobs", "sync", "tmp"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    std::fs::copy(src.join("itm.db"), root.join("itm.db")).unwrap();
    let src_identity = src.join("sync").join("identity.bin");
    if src_identity.is_file() {
        std::fs::copy(&src_identity, root.join("sync").join("identity.bin")).unwrap();
    }
    for e in std::fs::read_dir(src.join("import")).unwrap() {
        let e = e.unwrap();
        if e.path().is_file() {
            std::fs::copy(e.path(), root.join("import").join(e.file_name())).unwrap();
        }
    }
    root
}

fn call(state: &AppState, method: &str, path: &str, body: Value) -> Value {
    let req = Request {
        method: method.into(),
        path: path.into(),
        query: HashMap::new(),
        body,
        raw_body: Vec::new(),
    };
    let resp: Response = state.dispatch(&req).expect("API 存在");
    serde_json::from_slice(&resp.body).unwrap_or_else(|_| {
        json!({ "ok": false, "error": format!("非 JSON 响应 status={} body={}", resp.status, String::from_utf8_lossy(&resp.body)) })
    })
}

fn get_q(state: &AppState, path: &str, q: &[(&str, &str)]) -> Value {
    let query: HashMap<String, String> = q.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let req = Request {
        method: "GET".into(),
        path: path.into(),
        query,
        body: Value::Null,
        raw_body: Vec::new(),
    };
    let resp: Response = state.dispatch(&req).expect("API 存在");
    serde_json::from_slice(&resp.body).unwrap()
}

fn ledger_descs(state: &AppState, project: &str) -> Vec<String> {
    let v = get_q(state, "/api/ledger", &[("project", project)]);
    v["data"]["记录"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|r| r.get("问题描述").or_else(|| r.get("desc")).and_then(|x| x.as_str()).map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn identity_corrupt_blocks_all_business_write_bypasses() {
    let _guard = TEST_LOCK.lock().unwrap();
    let dir = make_data_dir();

    // ---------- 第一阶段：身份正常，验证 5 个接口的参数本身合法且都能正常写入 ----------
    {
        let state = AppState::new(dir.clone());
        let projects = get_q(&state, "/api/projects", &[]);
        let proj = projects["data"][0].as_str().expect("基线应有至少一个项目").to_string();

        let detail = get_q(&state, "/api/project", &[("name", &proj)]);
        let building = detail["data"]["楼栋"][0]["名称"]
            .as_str()
            .or_else(|| detail["data"]["楼栋"][0].as_str())
            .expect("应有一个楼栋").to_string();

        let tbase = get_q(&state, "/api/tenant/base", &[("project", &proj)]);
        let tenant = tbase["data"]["承租单位"][0]["名称"]
            .as_str()
            .or_else(|| tbase["data"]["承租单位"][0].as_str())
            .expect("应有一个承租单位").to_string();

        // 1) 手工台账单条新增
        let r = call(&state, "POST", "/api/ledger/save", json!({
            "record": { "发现日期": "2026-07-15", "楼宇名称": building, "问题描述": "guard-ok-单条正常", "备注": "ok" }
        }));
        assert_eq!(r["ok"], json!(true), "正常身份下单条新增应成功: {r}");

        // 2) 手工台账批量新增
        let r = call(&state, "POST", "/api/ledger/manual/batch-add", json!({
            "project": proj, "date": "2026-07-15",
            "items": [{ "building": building, "desc": "guard-ok-批量正常", "remark": "ok" }]
        }));
        assert_eq!(r["ok"], json!(true), "正常身份下批量新增应成功: {r}");

        // 3) 巡检记录保存（新月份 2026-07 避免撞已有月份同楼记录）
        let r = call(&state, "POST", "/api/record/save", json!({
            "project": proj, "month": "2026-07", "building": building,
            "record": { "日期": "2026-07-15", "处理情况": "guard-ok-巡检正常", "系统": [] }
        }));
        assert_eq!(r["ok"], json!(true), "正常身份下巡检保存应成功: {r}");

        // 4) 承租走访保存
        let r = call(&state, "POST", "/api/tenant/records/save", json!({
            "project": proj, "month": "2026-07", "date": "2026-07-15",
            "records": { tenant: { "日期": "2026-07-15", "状态": "正常" } }
        }));
        assert_eq!(r["ok"], json!(true), "正常身份下走访保存应成功: {r}");

        // 5) 回收站恢复：建临时项目 -> 软删进回收站 -> 正常恢复成功 -> 再软删留作第二阶段测试对象
        let tmp_proj_name = "guard测试回收站项目";
        let r = call(&state, "POST", "/api/project/create", json!({ "name": tmp_proj_name }));
        assert_eq!(r["ok"], json!(true), "创建测试项目应成功: {r}");
        let r = call(&state, "POST", "/api/project/delete", json!({ "name": tmp_proj_name }));
        assert_eq!(r["ok"], json!(true), "软删测试项目应成功: {r}");
        let trash = get_q(&state, "/api/trash/list", &[]);
        let entry = trash["data"].as_array().unwrap().iter()
            .find(|it| it["name"].as_str() == Some(tmp_proj_name))
            .and_then(|it| it["entry"].as_str())
            .expect("回收站应有该测试项目")
            .to_string();
        let r = call(&state, "POST", "/api/trash/restore", json!({ "entry": entry }));
        assert_eq!(r["ok"], json!(true), "正常身份下回收站恢复应成功: {r}");
        let r = call(&state, "POST", "/api/project/delete", json!({ "name": tmp_proj_name }));
        assert_eq!(r["ok"], json!(true), "再次软删测试项目应成功: {r}");

    }

    // ---------- 第二阶段：破坏身份文件，使本机签名器无法启用，重新启动 AppState ----------
    let id_path: PathBuf = dir.join("sync").join("identity.bin");
    assert!(id_path.is_file(), "第一阶段应已生成身份文件");
    std::fs::write(&id_path, b"corrupted-garbage-identity-file").unwrap();

    let state = AppState::new(dir.clone());
    let proj_list = get_q(&state, "/api/projects", &[]);
    let proj = proj_list["data"][0].as_str().expect("项目仍存在").to_string();
    let detail = get_q(&state, "/api/project", &[("name", &proj)]);
    let building = detail["data"]["楼栋"][0]["名称"]
        .as_str()
        .or_else(|| detail["data"]["楼栋"][0].as_str())
        .expect("应有楼栋").to_string();
    let tbase = get_q(&state, "/api/tenant/base", &[("project", &proj)]);
    let tenant = tbase["data"]["承租单位"][0]["名称"]
        .as_str()
        .or_else(|| tbase["data"]["承租单位"][0].as_str())
        .expect("应有承租单位").to_string();

    let trash = get_q(&state, "/api/trash/list", &[]);
    let entry = trash["data"].as_array().unwrap().iter()
        .find(|it| it["name"].as_str() == Some("guard测试回收站项目"))
        .and_then(|it| it["entry"].as_str())
        .expect("被破坏身份后回收站项目仍在")
        .to_string();

    // 逐个尝试 5 个绕过保护的写接口（批量新增先执行：它内部会 ensure_project(proj) 把当前 ds 切到主项目）
    let r_batch = call(&state, "POST", "/api/ledger/manual/batch-add", json!({
        "project": proj, "date": "2026-07-16",
        "items": [{ "building": building, "desc": "guard-bypass-批量越权写入", "remark": "bypass" }]
    }));
    let results = vec![
        ("台账批量新增 /api/ledger/manual/batch-add", r_batch),
        ("台账单条新增 /api/ledger/save", call(&state, "POST", "/api/ledger/save", json!({
            "record": { "发现日期": "2026-07-16", "楼宇名称": building, "问题描述": "guard-bypass-单条越权写入", "备注": "bypass" }
        }))),
        ("巡检保存 /api/record/save", call(&state, "POST", "/api/record/save", json!({
            "project": proj, "month": "2026-07", "building": building,
            "record": { "日期": "2026-07-16", "处理情况": "guard-bypass-巡检越权写入", "系统": [] }
        }))),
        ("走访保存 /api/tenant/records/save", call(&state, "POST", "/api/tenant/records/save", json!({
            "project": proj, "month": "2026-07", "date": "2026-07-16",
            "records": { tenant: { "日期": "2026-07-16", "状态": "异常", "问题项": ["guard-bypass-走访越权写入"] } }
        }))),
        ("回收站恢复 /api/trash/restore", call(&state, "POST", "/api/trash/restore", json!({ "entry": entry }))),
    ];

    let descs_after = ledger_descs(&state, &proj);
    let ledger_single_leaked = descs_after.iter().any(|d| d.contains("guard-bypass-单条越权写入"));
    let ledger_batch_leaked = descs_after.iter().any(|d| d.contains("guard-bypass-批量越权写入"));

    let mut failures = Vec::new();
    for (name, r) in &results {
        let is_ok = r["ok"].as_bool().unwrap_or(false);
        let msg = r["error"].as_str().unwrap_or("").to_string();
        println!("[身份损坏测试] {name} -> ok={is_ok}, error={msg}");
        if is_ok || !msg.contains("本机数据保护") {
            failures.push(format!("{name} 未被数据保护拒绝（实际返回 {r}）"));
        }
    }
    if ledger_single_leaked {
        failures.push("手工台账物化表实际多出了绕过 op_log 的记录：guard-bypass-单条越权写入".into());
    }
    if ledger_batch_leaked {
        failures.push("手工台账物化表实际多出了绕过 op_log 的记录：guard-bypass-批量越权写入".into());
    }

    assert!(
        failures.is_empty(),
        "身份损坏时数据保护存在绕过漏洞：\n  - {}",
        failures.join("\n  - ")
    );
}
