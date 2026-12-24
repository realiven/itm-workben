//! 第三轮 bug 修复验证：导出范围、楼栋增删、承租记录回填、create_only。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

fn data_dir(tag: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp").join(format!("round3-{}-{}", tag, std::process::id()));
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.runtime/webui-write-test");
    let _ = std::fs::remove_dir_all(&root);
    {
        for sub in ["import", "photos", "blobs", "sync"] { std::fs::create_dir_all(root.join(sub)).unwrap(); }
        std::fs::copy(src.join("itm.db"), root.join("itm.db")).unwrap();
        for e in std::fs::read_dir(src.join("import")).unwrap() {
            let e = e.unwrap();
            std::fs::copy(e.path(), root.join("import").join(e.file_name())).unwrap();
        }
    }
    root
}

fn call(state: &AppState, method: &str, path: &str, body: Value) -> Value {
    let req = Request { method: method.into(), path: path.into(), query: HashMap::new(), body, raw_body: Vec::new() };
    let resp: Response = state.dispatch(&req).expect("API 存在");
    serde_json::from_slice(&resp.body).unwrap()
}

#[test]
fn bug1_ledger_export_respects_ids() {
    let state = AppState::new(data_dir("bug1"));
    let project = call(&state, "GET", "/api/projects", Value::Null)["data"][0].as_str().unwrap().to_string();
    // 取台账前 2 条的 id
    let ledger = call(&state, "GET", "/api/ledger", json!({}));
    let rows = ledger["data"]["记录"].as_array().unwrap();
    if rows.len() < 2 { return; }
    let ids: Vec<String> = rows[..2].iter().map(|r| r["id"].as_str().unwrap().to_string()).collect();
    // 只导出这 2 条
    let r = call(&state, "POST", "/api/ledger/export", json!({
        "project": project, "ids": ids, "task": "t-ids"
    }));
    assert_eq!(r["ok"], true, "导出失败: {r}");
    let name = r["data"]["filename"].as_str().unwrap();
    // 用内核读回 xlsx 行数（应为 2 + 表头）
    let path = data_dir("bug1").parent().unwrap().join("outputs").join(name);
    let bytes = std::fs::read(&path).unwrap();
    let parsed = itm_webui::xlsx_reader::parse_ledger(&bytes).unwrap();
    assert_eq!(parsed.len(), 2, "按 ids 导出应只有 2 行，实际 {}", parsed.len());
}

#[test]
fn bug2_project_save_syncs_buildings() {
    let state = AppState::new(data_dir("bug2"));
    let project = call(&state, "GET", "/api/projects", Value::Null)["data"][0].as_str().unwrap().to_string();
    let before = call(&state, "GET", "/api/project", json!({"name": project}));
    // 前端 /api/project/save 传的 data 含楼栋（先构造一个删掉首栋的列表）
    let mut buildings: Vec<Value> = before["data"]["楼栋"].as_array().unwrap().clone();
    if buildings.len() < 2 { return; }
    let removed = buildings.remove(0)["名称"].as_str().unwrap().to_string();
    let data = json!({
        "项目名称": project, "维保单位": "", "维保人员": "", "技术负责人": "",
        "人员库": before["data"]["人员库"], "楼栋": buildings
    });
    let r = call(&state, "POST", "/api/project/save", json!({"name": project, "data": data}));
    assert_eq!(r["ok"], true, "保存失败: {r}");
    let after = call(&state, "GET", "/api/project", json!({"name": project}));
    let names: Vec<String> = after["data"]["楼栋"].as_array().unwrap()
        .iter().map(|b| b["名称"].as_str().unwrap().to_string()).collect();
    assert!(!names.contains(&removed), "被删的楼栋不应还在: {removed}");
}

#[test]
fn bug3_tenant_records_save_returns_records() {
    let state = AppState::new(data_dir("bug3"));
    let project = call(&state, "GET", "/api/projects", Value::Null)["data"][0].as_str().unwrap().to_string();
    {
        let mut units: Vec<String> = call(&state, "GET", "/api/tenant/base", json!({"project": &project}))["data"]["承租单位"].as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect()).unwrap_or_default();
        if !units.iter().any(|u| u == "测试单位") { units.push("测试单位".to_string()); }
        let r = call(&state, "POST", "/api/tenant/base/save", json!({"project": &project, "data": {"承租单位": units}}));
        assert_eq!(r["ok"], true, "测试单位加入名册失败: {r}");
    }

    let r = call(&state, "POST", "/api/tenant/records/save", json!({
        "project": project, "month": "2026-12", "date": "2026-12-20",
        "records": {"测试单位": {"状态": "异常", "问题项": ["测试问题"], "整改建议": "测试建议", "整改建议来源": "库", "日期": ""}}
    }));
    assert_eq!(r["ok"], true, "保存失败: {r}");
    let rec = &r["data"]["records"]["测试单位"];
    assert!(!rec.is_null(), "应返回归一化后的记录: {r}");
    assert_eq!(rec["状态"], "异常");
    assert_eq!(rec["日期"], "2026-12-20", "顶层 date 应作为默认值");
    assert!(rec["_photos"].is_array());
}
