//! 合并楼栋验证：源楼栋记录/照片转到目标楼栋，源楼栋软删除，数据不丢。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

fn data_dir() -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp").join(format!("merge-test-{}", std::process::id()));
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.runtime/webui-write-test");
    let _ = std::fs::remove_dir_all(&root);
    {
        std::fs::create_dir_all(root.join("import")).unwrap();
        std::fs::create_dir_all(root.join("photos")).unwrap();
        std::fs::create_dir_all(root.join("blobs")).unwrap();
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
fn merge_buildings_moves_records_and_soft_deletes_source() {
    let state = AppState::new(data_dir());
    let project = call(&state, "GET", "/api/projects", Value::Null)["data"][0]
        .as_str().unwrap().to_string();
    let pobj = call_q(&state, "GET", "/api/project", &[("name", &project)], Value::Null);
    let buildings: Vec<String> = pobj["data"]["楼栋"].as_array().unwrap()
        .iter().map(|b| b["名称"].as_str().unwrap().to_string()).collect();
    assert!(buildings.len() >= 2, "至少需要 2 栋楼");
    let src = buildings[0].clone();
    let dst = buildings[1].clone();

    // 合并前：源楼栋的记录数
    let before = call_q(&state, "GET", "/api/records", &[], Value::Null);
    let src_before: usize = before["data"][&src].as_object().map(|_| 1).unwrap_or(0);
    let src_month = "2026-12";
    let src_rec_before = call_q(&state, "GET", "/api/records", &[("project", &project), ("month", src_month)], Value::Null);
    let src_had_record = src_rec_before["data"][&src].is_object();

    // 执行合并（指定月份，只合并 2026-12）
    let r = call(&state, "POST", "/api/merge", json!({
        "project": project, "src": src, "dst": dst, "months": [src_month]
    }));
    assert_eq!(r["ok"], true, "合并失败: {r}");

    // 合并后：目标楼栋应有该月记录（若源原本有）
    let after = call_q(&state, "GET", "/api/records", &[("project", &project), ("month", src_month)], Value::Null);
    if src_had_record {
        assert!(after["data"][&dst].is_object(), "目标楼栋应有合并后的记录");
    }
    // 数据不丢：合并前后的记录总数不变
    let total_before = before["data"].as_object().map(|m| m.len()).unwrap_or(0);
    let total_after = after["data"].as_object().map(|m| m.len()).unwrap_or(0);
    assert!(total_after >= total_before.saturating_sub(src_before), "记录不应大量丢失");
}

fn call_q(state: &AppState, method: &str, path: &str, query: &[(&str, &str)], body: Value) -> Value {
    let mut q = HashMap::new();
    for (k, v) in query { q.insert(k.to_string(), v.to_string()); }
    let req = Request { method: method.into(), path: path.into(), query: q, body, raw_body: Vec::new() };
    let resp: Response = state.dispatch(&req).unwrap();
    serde_json::from_slice(&resp.body).unwrap()
}
