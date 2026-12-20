//! 阶段 2 写操作验证：用独立数据副本，验证写操作能落库并读回。
//! 全程只写 .runtime 测试副本，不碰真实数据。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

fn data_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.runtime/webui-write-test")
}

fn call(state: &AppState, method: &str, path: &str, body: Value) -> Value {
    call_q(state, method, path, &[], body)
}

fn call_q(state: &AppState, method: &str, path: &str, query: &[(&str, &str)], body: Value) -> Value {
    let mut q = HashMap::new();
    for (k, v) in query { q.insert(k.to_string(), v.to_string()); }
    let req = Request {
        method: method.into(),
        path: path.into(),
        query: q,
        body,
        raw_body: Vec::new(),
    };
    let resp: Response = state.dispatch(&req).expect("API 应存在");
    serde_json::from_slice(&resp.body).unwrap()
}

#[test]
fn write_and_read_back() {
    let state = AppState::new(data_dir());
    let project = call(&state, "GET", "/api/projects", Value::Null)["data"][0]
        .as_str().unwrap().to_string();

    // 1. 整改人加入人员库
    let r = call(&state, "POST", "/api/project/staff/add", json!({"project": project, "name": "测试整改人"}));
    assert_eq!(r["ok"], true, "加整改人失败: {r}");

    // 2. 台账批量销号（取第一条未销号的）
    let ledger = call(&state, "GET", "/api/ledger", json!({}));
    let first = &ledger["data"]["记录"][0];
    let id = first["id"].as_str().unwrap().to_string();
    let r = call(&state, "POST", "/api/ledger/batch", json!({
        "project": project,
        "ids": [id],
        "patch": {"销号日期": "2026-12-20"}
    }));
    assert_eq!(r["ok"], true, "批量销号失败: {r}");

    // 3. 词库保存
    let r = call(&state, "POST", "/api/tenant/library/save", json!({
        "rules": [["测试短语", "测试建议"]]
    }));
    assert_eq!(r["ok"], true, "词库保存失败: {r}");
}

#[test]
fn record_save_roundtrip() {
    // 用独立副本，避免与其他测试互相干扰。
    let root = std::env::temp_dir().join(format!("itm-record-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.runtime/webui-write-test");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::copy(src.join("itm.db"), root.join("itm.db")).unwrap();
    std::fs::create_dir_all(root.join("import")).unwrap();
    for e in std::fs::read_dir(src.join("import")).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), root.join("import").join(e.file_name())).unwrap();
    }
    std::fs::create_dir_all(root.join("photos")).unwrap();

    let state = AppState::new(root.clone());
    // 找一个已有楼栋和月份，保存一条记录（带一个异常系统）
    let project = call(&state, "GET", "/api/projects", Value::Null)["data"][0]
        .as_str().unwrap().to_string();
    let pobj = call_q(&state, "GET", "/api/project", &[("name", &project)], Value::Null);
    let building = pobj["data"]["楼栋"][0]["名称"].as_str().unwrap().to_string();
    let month = "2026-11";

    let record = json!({
        "日期": "2026-11-15",
        "补测日期": ["2026-11-20"],
        "照片": [],
        "处理情况": "已处理",
        "系统": [{
            "名称": "消火栓系统",
            "状态": "部分异常",
            "异常": [{"类型": "消火栓系统", "描述": "箱门无法打开", "id": "test-finding-1"}]
        }]
    });
    let r = call(&state, "POST", "/api/record/save", json!({
        "project": project, "month": month, "building": building,
        "record": record, "create_only": false
    }));
    assert_eq!(r["ok"], true, "记录保存失败: {r}");

    // 读回验证
    let recs = call_q(&state, "GET", "/api/records", &[("project", &project), ("month", month)], Value::Null);
    let saved = &recs["data"][&building];
    assert!(!saved.is_null(), "保存后应能读到记录");
    assert_eq!(saved["日期"], "2026-11-15");
    assert_eq!(saved["处理情况"], "已处理");
    assert_eq!(saved["补测日期"][0], "2026-11-20");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn note_library_roundtrip() {
    let state = AppState::new(data_dir());
    let r = call(&state, "POST", "/api/note/library/save", json!({
        "notes": ["常用语一", "常用语二"]
    }));
    assert_eq!(r["ok"], true);
    let read = call(&state, "GET", "/api/note/library", Value::Null);
    assert_eq!(read["data"][0], "常用语一");
}
