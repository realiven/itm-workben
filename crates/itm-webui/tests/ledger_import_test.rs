//! Excel 导入验证：生成台账 xlsx -> 解析预览 -> 落库 -> 读回。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

fn data_dir() -> PathBuf {
    // 独立临时副本，避免重复运行互相污染。
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp").join(format!("ledger-import-{}", std::process::id()));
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

fn b64(bytes: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

#[test]
fn xlsx_import_preview_and_commit() {
    let state = AppState::new(data_dir());
    let project = call(&state, "GET", "/api/projects", Value::Null)["data"][0]
        .as_str().unwrap().to_string();

    // 用内核的写函数造一个标准台账 xlsx（6 列）
    let xlsx_path = std::env::temp_dir().join(format!("itm-import-test-{}.xlsx", std::process::id()));
    let marker = format!("导入测试{}：消火栓箱门损坏", std::process::id());
    let rows = vec![itm_docs::Ledger6Row {
        found_date: "2026-12-19".into(),
        building: "测试楼A".into(),
        desc: marker.clone(),
        close_date: String::new(),
        repairer: String::new(),
        remark: String::new(),
    }];
    itm_docs::write_ledger_xlsx_6col(&xlsx_path, &rows).unwrap();
    let bytes = std::fs::read(&xlsx_path).unwrap();

    // 1. 预览解析
    let preview = call(&state, "POST", "/api/ledger/import_xlsx", json!({
        "filename": "测试台账.xlsx", "data": b64(&bytes)
    }));
    assert_eq!(preview["ok"], true, "解析失败: {preview}");
    let parsed = preview["data"]["rows"].as_array().unwrap();
    assert!(!parsed.is_empty(), "应解析出行");
    let row0 = &parsed[0];
    assert_eq!(row0["楼宇名称"], "测试楼A");
    assert!(row0["问题描述"].as_str().unwrap().contains(&marker));

    // 2. 落库
    let result = call(&state, "POST", "/api/ledger/import_rows", json!({
        "project": project, "rows": parsed
    }));
    assert_eq!(result["ok"], true, "导入失败: {result}");
    assert_eq!(result["data"]["新增"].as_u64().unwrap(), 1, "应新增 1 条");

    // 3. 读回：台账里应有这条
    let ledger = call(&state, "GET", "/api/ledger", json!({}));
    let found = ledger["data"]["记录"].as_array().unwrap()
        .iter().any(|r| r["问题描述"].as_str().unwrap_or("").contains(&marker));
    assert!(found, "导入的记录应出现在台账中");

    let _ = std::fs::remove_file(&xlsx_path);
}
