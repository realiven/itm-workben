//! 阶段 3 导出验证：4 类报告能生成文件，且同数据同模板两次导出字节一致（确定性）。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

fn data_dir(tag: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp").join(format!("export-{}-{}", tag, std::process::id()));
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

fn call(state: &AppState, path: &str, body: Value) -> Value {
    let req = Request {
        method: "POST".into(), path: path.into(),
        query: HashMap::new(), body, raw_body: Vec::new(),
    };
    let resp: Response = state.dispatch(&req).expect("API 存在");
    serde_json::from_slice(&resp.body).unwrap()
}

fn setup(tag: &str) -> (AppState, String, String) {
    let state = AppState::new(data_dir(tag));
    let req = Request { method: "GET".into(), path: "/api/projects".into(), query: HashMap::new(), body: Value::Null, raw_body: Vec::new() };
    let resp: Response = state.dispatch(&req).unwrap();
    let v: Value = serde_json::from_slice(&resp.body).unwrap();
    let project = v["data"][0].as_str().unwrap().to_string();
    // 找一个有记录的月份
    let month = "2026-12".to_string();
    (state, project, month)
}

#[test]
fn export_fire_report_is_deterministic() {
    let (state, project, month) = setup("det");
    let body = json!({"project": project, "month": month, "sections": "all", "task": "t-fire-1"});

    let r1 = call(&state, "/api/export/word", body.clone());
    assert_eq!(r1["ok"], true, "消防报告导出失败: {r1}");
    let name1 = r1["data"]["filename"].as_str().unwrap().to_string();
    let p1 = data_dir("det").parent().unwrap().join("outputs").join(&name1);
    assert!(p1.exists(), "报告文件应生成");
    let bytes1 = std::fs::read(&p1).unwrap();
    assert!(bytes1.len() > 1000, "报告不应是空文件");

    // 同数据同模板再导一次（内容应字节一致；文件名因时间戳不同）
    let body2 = json!({"project": project, "month": month, "sections": "all", "task": "t-fire-2"});
    let r2 = call(&state, "/api/export/word", body2);
    assert_eq!(r2["ok"], true);
    let name2 = r2["data"]["filename"].as_str().unwrap().to_string();
    let p2 = data_dir("det").parent().unwrap().join("outputs").join(&name2);
    let bytes2 = std::fs::read(&p2).unwrap();
    assert_eq!(bytes1, bytes2, "同数据同模板两次导出必须字节一致");
}

#[test]
fn export_ledger_and_tenant_reports() {
    let (state, project, month) = setup("lt");

    // 隐患台账 Excel：空 ids 应报错（旧版语义），取全部 id 后导出应成功
    let r_empty = call(&state, "/api/ledger/export", json!({"project": project, "ids": [], "task": "t-ledger-empty"}));
    assert_eq!(r_empty["ok"], false, "空 ids 应报错: {r_empty}");
    let ledger = call_q(&state, "GET", "/api/ledger", &[("project", &project)], Value::Null);
    let all_ids: Vec<String> = ledger["data"]["记录"].as_array().unwrap().iter()
        .map(|x| x["id"].as_str().unwrap().to_string()).collect();
    let r = call(&state, "/api/ledger/export", json!({"project": project, "ids": all_ids, "task": "t-ledger"}));
    assert_eq!(r["ok"], true, "台账 Excel 导出失败: {r}");
    let name = r["data"]["filename"].as_str().unwrap();
    assert!(name.ends_with(".xlsx"));
    assert!(data_dir("lt").parent().unwrap().join("outputs").join(name).exists());

    // 造一条异常承租记录，确保有可导出隐患（先确保「台账测试单位」在当前项目名册中）
    {
        let tb = call(&state, "/api/tenant/base", json!({}));
        // /api/tenant/base 走 query project
        let req = Request { method: "GET".into(), path: "/api/tenant/base".into(), query: [("project".to_string(), project.clone())].into_iter().collect(), body: Value::Null, raw_body: Vec::new() };
        let resp: Response = state.dispatch(&req).unwrap();
        let tbj: Value = serde_json::from_slice(&resp.body).unwrap();
        let mut units: Vec<String> = tbj["data"]["承租单位"].as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect()).unwrap_or_default();
        let _ = tb;
        if !units.iter().any(|u| u == "台账测试单位") { units.push("台账测试单位".to_string()); }
        let sr = call(&state, "/api/tenant/base/save", json!({"project": project, "data": {"承租单位": units}}));
        assert_eq!(sr["ok"], true, "添加台账测试单位入名册失败: {sr}");
    }
    let save_tenant = call(&state, "/api/tenant/records/save", json!({
        "project": project, "month": month, "date": "",
        "records": {"台账测试单位": {"状态": "异常", "问题项": ["消防栓箱门无法打开"], "整改建议": "立即修复", "整改建议来源": "auto", "日期": "2026-12-19"}}
    }));
    assert_eq!(save_tenant["ok"], true, "异常承租记录保存失败: {save_tenant}");
    let r = call(&state, "/api/tenant/export/ledger", json!({"project": project, "month": month, "sort": "", "task": "t-tl-docx"}));
    assert_eq!(r["ok"], true, "校园台账 Word 导出失败: {r}");
    let r = call(&state, "/api/tenant/export/ledger-xlsx", json!({"project": project, "month": month, "sort": "", "task": "t-tl-xlsx"}));
    assert_eq!(r["ok"], true, "校园台账 Excel 导出失败: {r}");
}

#[test]
fn export_progress_and_outputs_list() {
    let (state, _, _) = setup("pr");
    let r = call(&state, "/api/export/progress", json!({"task": "nonexistent"}));
    assert_eq!(r["ok"], true);
    assert_eq!(r["data"]["done"], true);
    let r = call(&state, "/api/outputs/list", json!({}));
    assert_eq!(r["ok"], true);
    assert!(r["data"].is_array());
}
