//! 验证切项目读对数据（之前严重 bug：读接口不切换 active project）。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

fn data_dir() -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp").join(format!("switch-proj-{}", std::process::id()));
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.runtime/webui-write-test");
    let _ = std::fs::remove_dir_all(&root);
    {
        for sub in ["import", "photos", "blobs", "sync"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        std::fs::copy(src.join("itm.db"), root.join("itm.db")).unwrap();
        for e in std::fs::read_dir(src.join("import")).unwrap() {
            let e = e.unwrap();
            std::fs::copy(e.path(), root.join("import").join(e.file_name())).unwrap();
        }
    }
    root
}

fn call(state: &AppState, method: &str, path: &str, query: &[(&str, &str)], body: Value) -> Value {
    let mut q = HashMap::new();
    for (k, v) in query { q.insert(k.to_string(), v.to_string()); }
    let req = Request { method: method.into(), path: path.into(), query: q, body, raw_body: Vec::new() };
    let resp: Response = state.dispatch(&req).expect("API 存在");
    serde_json::from_slice(&resp.body).unwrap()
}

#[test]
fn switching_project_reads_correct_data() {
    let state = AppState::new(data_dir());
    let original = call(&state, "GET", "/api/projects", &[], Value::Null)["data"][0]
        .as_str().unwrap().to_string();

    // 建第二个项目 + 给它加一栋独有的楼
    let newproj = format!("切换测试项目{}", std::process::id());
    let r = call(&state, "POST", "/api/project/create", &[], json!({"name": newproj}));
    assert_eq!(r["ok"], true, "建项目失败: {r}");
    let r = call(&state, "POST", "/api/building/save", &[], json!({
        "project": newproj, "name": "专属楼栋", "systems": ["消火栓系统"]
    }));
    assert_eq!(r["ok"], true, "加楼栋失败: {r}");

    // 读新项目：应看到"专属楼栋"，且不应看到原项目的楼栋
    let p2 = call(&state, "GET", "/api/project", &[("name", &newproj)], Value::Null);
    let names: Vec<String> = p2["data"]["楼栋"].as_array().unwrap()
        .iter().map(|b| b["名称"].as_str().unwrap().to_string()).collect();
    assert!(names.contains(&"专属楼栋".to_string()), "新项目应有专属楼栋: {names:?}");
    assert!(!names.iter().any(|n| n.contains("博学楼")), "新项目不应有原项目的楼栋: {names:?}");

    // 切回原项目：应看到原项目楼栋，不应有"专属楼栋"
    let p1 = call(&state, "GET", "/api/project", &[("name", &original)], Value::Null);
    let names1: Vec<String> = p1["data"]["楼栋"].as_array().unwrap()
        .iter().map(|b| b["名称"].as_str().unwrap().to_string()).collect();
    assert!(names1.iter().any(|n| n.contains("博学楼")), "原项目应有博学楼: {names1:?}");
    assert!(!names1.contains(&"专属楼栋".to_string()), "原项目不应有专属楼栋: {names1:?}");
}
