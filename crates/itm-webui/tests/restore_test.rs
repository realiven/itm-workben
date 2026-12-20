//! 备份/恢复端到端验证：生成备份 zip -> 改动数据 -> 恢复 -> 验证数据还原 + 留底。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

fn data_dir(tag: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp").join(format!("restore-{}-{}", tag, std::process::id()));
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

fn call(state: &AppState, method: &str, path: &str, body: Value, raw: Vec<u8>) -> Value {
    let req = Request { method: method.into(), path: path.into(), query: HashMap::new(), body, raw_body: raw };
    let resp: Response = state.dispatch(&req).expect("API 存在");
    serde_json::from_slice(&resp.body).unwrap()
}

#[test]
fn backup_then_restore_roundtrip() {
    let root = data_dir("rt");
    let state = AppState::new(root.clone());
    let project = call(&state, "GET", "/api/projects", Value::Null, vec![])["data"][0]
        .as_str().unwrap().to_string();
    let before_count = call(&state, "GET", "/api/ledger", json!({}), vec![])["data"]["记录"].as_array().unwrap().len();

    // 1. 生成备份到 backups 目录
    let backups = root.parent().unwrap().join("backups");
    std::fs::create_dir_all(&backups).unwrap();
    let bak = call(&state, "POST", "/api/backup/save-to", json!({
        "dir": backups.to_string_lossy(), "name": "test-backup.zip"
    }), vec![]);
    assert_eq!(bak["ok"], true, "备份失败: {bak}");
    let zip_path = backups.join("test-backup.zip");
    let zip_bytes = std::fs::read(&zip_path).unwrap();
    assert!(!zip_bytes.is_empty());

    // 2. 改动数据：新增一条手工台账
    let rec = call(&state, "POST", "/api/ledger/save", json!({
        "project": project,
        "record": {"发现日期": "2026-12-18", "楼宇名称": "恢复测试楼", "问题描述": "恢复前新增", "销号日期": "", "维修人员": "", "备注": ""}
    }), vec![]);
    assert_eq!(rec["ok"], true);
    let after_add = call(&state, "GET", "/api/ledger", json!({}), vec![])["data"]["记录"].as_array().unwrap().len();
    assert!(after_add > before_count, "应先新增一条");

    // 3. 恢复备份（XHR 原始 zip 字节）
    let rest = call(&state, "POST", "/api/restore", Value::Null, zip_bytes);
    assert_eq!(rest["ok"], true, "恢复失败: {rest}");

    // 4. 验证：数据回到备份时的状态
    let after_restore = call(&state, "GET", "/api/ledger", json!({}), vec![])["data"]["记录"].as_array().unwrap().len();
    assert_eq!(after_restore, before_count, "恢复后台账数应回到备份前");

    // 5. 留底存在
    assert!(root.join("..").join("backups").join("data_before_last_restore").exists()
        || backups.join("data_before_last_restore").exists(), "应有恢复前留底");
}
