//! 语义修复验证：同步状态字段、台账来源字段、导出照片包字段。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

fn data_dir(tag: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp").join(format!("semantic-{}-{}", tag, std::process::id()));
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
fn sync_status_has_frontend_fields() {
    let state = AppState::new(data_dir("sync"));
    let st = call(&state, "GET", "/api/sync2/status", Value::Null);
    assert_eq!(st["ok"], true);
    let d = &st["data"];
    // 前端同步弹窗必用字段
    for key in ["last_check_text", "last_sync_text", "computers", "connected_count", "online_count", "peer_online"] {
        assert!(d.get(key).is_some(), "同步状态缺字段: {key}");
    }
    let computers = d["computers"].as_array().unwrap();
    assert!(computers.len() >= 1, "computers 至少含 self 条目");
    assert_eq!(computers[0]["isSelf"], true, "第一项应是本机");
    assert!(computers[0].get("lanAddr").is_some(), "self 应有 lanAddr");
}

#[test]
fn ledger_rows_have_source_fields() {
    let state = AppState::new(data_dir("ledger"));
    let ledger = call(&state, "GET", "/api/ledger", json!({}));
    let rows = ledger["data"]["记录"].as_array().unwrap();
    if let Some(row) = rows.first() {
        for key in ["来源ID", "来源键", "来源月份"] {
            assert!(row.get(key).is_some(), "台账行缺字段: {key}");
        }
    }
}

#[test]
fn photo_export_has_notice_field() {
    let state = AppState::new(data_dir("photo"));
    let project = call(&state, "GET", "/api/projects", Value::Null)["data"][0]
        .as_str().unwrap().to_string();
    // 无照片时应报错（旧版语义）
    let empty = call(&state, "POST", "/api/export/photos", json!({
        "project": project, "month": "2026-12", "kind": "all", "task": "t-photo-empty"
    }));
    assert_eq!(empty["ok"], false, "无照片应报错: {empty}");
    // 上传一张测试图后再导出应成功且字段齐全
    let _ = call(&state, "GET", "/api/project", Value::Null);
    // 取项目对象（需要 query name）
    let mut q = std::collections::HashMap::new();
    q.insert("name".to_string(), project.clone());
    let req = itm_webui::bridge::Request { method: "GET".into(), path: "/api/project".into(), query: q, body: Value::Null, raw_body: Vec::new() };
    let resp = state.dispatch(&req).unwrap();
    let pv: Value = serde_json::from_slice(&resp.body).unwrap();
    let building = pv["data"]["楼栋"][0]["名称"].as_str().unwrap().to_string();
    let png = valid_png_b64();
    let up = call(&state, "POST", "/api/photo/upload", json!({
        "project": project, "month": "2026-12", "building": building,
        "files": [{"name": "semantic-test.png", "data": png}]
    }));
    assert_eq!(up["ok"], true, "上传失败: {up}");
    let r = call(&state, "POST", "/api/export/photos", json!({
        "project": project, "month": "2026-12", "kind": "all", "task": "t-photo"
    }));
    assert_eq!(r["ok"], true, "照片包导出失败: {r}");
    for key in ["photos", "skipped", "notice", "groups"] {
        assert!(r["data"].get(key).is_some(), "照片包返回缺字段: {key}");
    }
}

fn valid_png_b64() -> String {
    let mut img = image::RgbImage::new(16, 16);
    for (x, y, px) in img.enumerate_pixels_mut() {
        *px = image::Rgb([200, (x * 12) as u8, (y * 12) as u8]);
    }
    let mut cur = std::io::Cursor::new(Vec::new());
    img.write_to(&mut cur, image::ImageFormat::Png).unwrap();
    let bytes = cur.into_inner();
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = ((c[0] as u32) << 16) | ((c.get(1).copied().unwrap_or(0) as u32) << 8) | (c.get(2).copied().unwrap_or(0) as u32);
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if c.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if c.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}
