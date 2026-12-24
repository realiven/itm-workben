//! 删除记录后台账保留「源已删除」追溯行。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

fn data_dir(tag: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp").join(format!("del-trace-{}-{}", tag, std::process::id()));
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.runtime/webui-write-test");
    let _ = std::fs::remove_dir_all(&root);
    for sub in ["import", "photos", "blobs", "sync"] { std::fs::create_dir_all(root.join(sub)).unwrap(); }
    std::fs::copy(src.join("itm.db"), root.join("itm.db")).unwrap();
    for e in std::fs::read_dir(src.join("import")).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), root.join("import").join(e.file_name())).unwrap();
    }
    root
}

fn call_q(state: &AppState, method: &str, path: &str, query: &[(&str, &str)], body: Value) -> Value {
    let mut q = HashMap::new();
    for (k, v) in query { q.insert(k.to_string(), v.to_string()); }
    let req = Request { method: method.into(), path: path.into(), query: q, body, raw_body: Vec::new() };
    let resp: Response = state.dispatch(&req).expect("API 存在");
    serde_json::from_slice(&resp.body).unwrap()
}

#[test]
fn deleting_inspection_keeps_ledger_row_marked_source_deleted() {
    let root = data_dir("insp");
    let state = AppState::new(root.clone());
    let project = call_q(&state, "GET", "/api/projects", &[], Value::Null)["data"][0]
        .as_str().unwrap().to_string();

    // 新建一条带异常的巡检（custom=true 才能删）
    // 先加入名册（BUG-028 修复后未入名册楼栋不允许生成悬空记录）
    let badd = call_q(&state, "POST", "/api/building/save", &[], json!({"name": "删除测试楼", "systems": ["消火栓系统"]}));
    assert_eq!(badd["ok"], true, "添加测试楼栋入名册失败: {badd}");

    let marker = format!("删记录追溯{}", std::process::id());
    let save = call_q(&state, "POST", "/api/record/save", &[], json!({
        "project": project, "month": "2026-10", "building": "删除测试楼",
        "create_only": false,
        "record": {"日期": "2026-10-10", "补测日期": [], "照片": [], "处理情况": "",
                   "系统": [{"名称": "消火栓系统", "状态": "部分异常",
                             "异常": [{"类型": marker, "描述": marker, "id": ""}]}]}
    }));
    assert_eq!(save["ok"], true, "保存失败: {save}");

    // 台账应有这条
    let before = call_q(&state, "GET", "/api/ledger", &[("project", &project)], Value::Null);
    let rows_before = before["data"]["记录"].as_array().unwrap();
    let hit = rows_before.iter().find(|r| r["问题描述"].as_str().unwrap_or("").contains(&marker));
    assert!(hit.is_some(), "删前台账应有该异常: {rows_before:?}");
    let closed_before = hit.unwrap()["源已删除"].clone();

    // 删除该巡检记录
    let del = call_q(&state, "POST", "/api/record/delete", &[], json!({
        "project": project, "month": "2026-10", "building": "删除测试楼"
    }));
    assert_eq!(del["ok"], true, "删除失败: {del}");

    // 删后台账行仍应存在，且标「源已删除」
    let after = call_q(&state, "GET", "/api/ledger", &[("project", &project)], Value::Null);
    let rows_after = after["data"]["记录"].as_array().unwrap();
    let hit_after = rows_after.iter().find(|r| r["问题描述"].as_str().unwrap_or("").contains(&marker));
    assert!(hit_after.is_some(), "删后台账应保留追溯行: {rows_after:?}");
    assert_eq!(hit_after.unwrap()["源已删除"], json!(true), "删后应标「源已删除」");
    let _ = closed_before;
}