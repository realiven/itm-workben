//! 第五轮：问题项/异常不翻倍、备份含同步配置、回收站永久删除。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

fn data_dir(tag: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp").join(format!("r5-{}-{}", tag, std::process::id()));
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

fn call(state: &AppState, method: &str, path: &str, body: Value) -> Value {
    let req = Request { method: method.into(), path: path.into(), query: HashMap::new(), body, raw_body: Vec::new() };
    let resp: Response = state.dispatch(&req).expect("API 存在");
    serde_json::from_slice(&resp.body).unwrap()
}

#[test]
fn tenant_issue_does_not_duplicate_on_resave() {
    let root = data_dir("tenant");
    let state = AppState::new(root.clone());
    let project = call(&state, "GET", "/api/projects", Value::Null)["data"][0].as_str().unwrap().to_string();

    // 先把测试单位加入当前项目名册（BUG-028 修复后未入名册单位不能录走访）
    {
        let mut units: Vec<String> = call(&state, "GET", "/api/tenant/base", json!({"project": &project}))["data"]["承租单位"].as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect()).unwrap_or_default();
        if !units.iter().any(|u| u == "复用测试单位") { units.push("复用测试单位".to_string()); }
        let r = call(&state, "POST", "/api/tenant/base/save", json!({"project": &project, "data": {"承租单位": units}}));
        assert_eq!(r["ok"], true, "测试单位加入名册失败: {r}");
    }

    // 第一次保存：2 个问题项
    let r1 = call(&state, "POST", "/api/tenant/records/save", json!({
        "project": project, "month": "2026-11", "date": "2026-11-20",
        "records": {"复用测试单位": {"状态": "异常", "问题项": ["问题A", "问题B"], "整改建议": "", "整改建议来源": "auto", "日期": ""}}
    }));
    assert_eq!(r1["ok"], true);
    let c1 = call(&state, "GET", "/api/records", json!({}));
    // 第二次保存：只留 1 个问题项（问题A），问题B 应被墓碑删除
    let r2 = call(&state, "POST", "/api/tenant/records/save", json!({
        "project": project, "month": "2026-11", "date": "2026-11-20",
        "records": {"复用测试单位": {"状态": "异常", "问题项": ["问题A"], "整改建议": "", "整改建议来源": "auto", "日期": ""}}
    }));
    assert_eq!(r2["ok"], true);
    // 读回：问题项应只有 1 个，不是 3 个（2 旧 + 1 新）
    let mut q = HashMap::new();
    q.insert("month".to_string(), "2026-11".to_string());
    q.insert("project".to_string(), project.clone());
    let req = Request { method: "GET".into(), path: "/api/tenant/records".into(), query: q, body: Value::Null, raw_body: Vec::new() };
    let resp: Response = state.dispatch(&req).unwrap();
    let recs: Value = serde_json::from_slice(&resp.body).unwrap();
    let _ = c1;
    let problems = recs["data"]["复用测试单位"]["问题项"].as_array().unwrap();
    let count = problems.iter().filter(|p| p.as_str() == Some("问题A")).count();
    let b_count = problems.iter().filter(|p| p.as_str() == Some("问题B")).count();
    assert!(count <= 1, "问题A 不应重复: {problems:?}");
    assert_eq!(b_count, 0, "问题B 应被删除: {problems:?}");
}

#[test]
fn backup_contains_sync_config() {
    let root = data_dir("backup");
    let state = AppState::new(root.clone());
    // 写一个同步配置
    std::fs::write(root.join("sync").join("config.json"), r#"{"enabled":true}"#).unwrap();
    let backups = root.parent().unwrap().join("backups");
    std::fs::create_dir_all(&backups).unwrap();
    let r = call(&state, "POST", "/api/backup/save-to", json!({
        "dir": backups.to_string_lossy(), "name": "cfg-backup.zip"
    }));
    assert_eq!(r["ok"], true, "备份失败: {r}");
    let zip = std::fs::File::open(backups.join("cfg-backup.zip")).unwrap();
    let mut archive = zip::ZipArchive::new(zip).unwrap();
    assert!(archive.by_name("sync/config.json").is_ok(), "备份应含 sync/config.json");
}
