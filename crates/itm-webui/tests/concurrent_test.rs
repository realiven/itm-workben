//! 并发安全：两个线程分别操作不同项目，数据不能串项目。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

fn data_dir() -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp").join(format!("concurrent-{}", std::process::id()));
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
fn concurrent_requests_do_not_cross_projects() {
    let state = Arc::new(AppState::new(data_dir()));
    // 建第二个项目
    let p2 = format!("并发项目{}", std::process::id());
    let r = call_q(&state, "POST", "/api/project/create", &[], json!({"name": p2}));
    assert_eq!(r["ok"], true, "建项目失败: {r}");
    call_q(&state, "POST", "/api/building/save", &[], json!({"project": p2, "name": "并发楼A", "systems": ["消火栓系统"]}));
    let p1 = call_q(&state, "GET", "/api/projects", &[], Value::Null)["data"][0]
        .as_str().unwrap().to_string();

    // 两线程并发读各自项目，反复多次
    let mut handles = Vec::new();
    for _ in 0..20 {
        let s1 = state.clone(); let p1c = p1.clone();
        handles.push(std::thread::spawn(move || {
            let v = call_q(&s1, "GET", "/api/project", &[("name", &p1c)], Value::Null);
            let names: Vec<String> = v["data"]["楼栋"].as_array().unwrap()
                .iter().map(|b| b["名称"].as_str().unwrap().to_string()).collect();
            assert!(!names.contains(&"并发楼A".to_string()), "项目1 不应看到项目2 的楼: {names:?}");
        }));
        let s2 = state.clone(); let p2c = p2.clone();
        handles.push(std::thread::spawn(move || {
            let v = call_q(&s2, "GET", "/api/project", &[("name", &p2c)], Value::Null);
            let names: Vec<String> = v["data"]["楼栋"].as_array().unwrap()
                .iter().map(|b| b["名称"].as_str().unwrap().to_string()).collect();
            assert!(names.contains(&"并发楼A".to_string()), "项目2 应看到自己的楼: {names:?}");
        }));
    }
    for h in handles { h.join().expect("线程 panic"); }
}