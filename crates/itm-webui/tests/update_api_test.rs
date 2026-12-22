//! 自动更新接口接线验证：/api/version、/api/update/status、/api/update/apply。
//! 用本机回环地址（未监听的端口）模拟“更新源不可达”，验证前端拿到的字段与错误语义。

use itm_webui::adapter::AppState;
use itm_webui::bridge::Request;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

fn tmp_data(tag: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    let root = base.join(format!("update-api-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    data
}

/// 拿一个确定没人监听的本地端口。
fn closed_loopback_base() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{addr}/updates/")
}

fn call(state: &AppState, method: &str, path: &str, query: &[(&str, &str)]) -> Value {
    let mut q = HashMap::new();
    for (k, v) in query {
        q.insert(k.to_string(), v.to_string());
    }
    let req = Request {
        method: method.into(),
        path: path.into(),
        query: q,
        body: json!({}),
        raw_body: Vec::new(),
    };
    let resp = state.dispatch(&req).expect("接口应存在");
    assert_eq!(resp.status, 200, "接口 {path} 返回非 200");
    serde_json::from_slice(&resp.body).unwrap()
}

#[test]
fn version_reports_package_version_and_configured_source() {
    let data = tmp_data("version");
    let state = AppState::new_with_update_url(data, &closed_loopback_base());

    // 普通调用（前端存活探测每 15 秒一次）：不联网。
    let v = call(&state, "GET", "/api/version", &[]);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["current"], env!("CARGO_PKG_VERSION"));
    assert_eq!(v["data"]["latest"], env!("CARGO_PKG_VERSION"));
    assert_eq!(v["data"]["update_configured"], true);
    assert!(v["data"]["update_reachable"].is_null(), "未显式 check 时不该下结论");
    assert_eq!(v["data"]["channel"], "stable");

    // 显式检查：联网查版本在后台线程执行，接口立即返回（checking=true），
    // 轮询到有结果后：更新源不可达 → update_reachable=false，latest 回落为当前版本，
    // 前端据此提示“检查失败”，不会谎称已是最新。
    let mut v = call(&state, "GET", "/api/version", &[("check", "1")]);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while v["data"]["checking"] == true && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
        v = call(&state, "GET", "/api/version", &[("check", "1")]);
    }
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["checking"], false, "后台检查应在超时前结束");
    assert_eq!(v["data"]["update_reachable"], false);
    assert_eq!(v["data"]["latest"], env!("CARGO_PKG_VERSION"));
}

#[test]
fn update_status_defaults_and_apply_error_semantics() {
    let data = tmp_data("status");
    let state = AppState::new_with_update_url(data, &closed_loopback_base());

    let st = call(&state, "GET", "/api/update/status", &[]);
    assert_eq!(st["ok"], true);
    assert_eq!(st["data"]["running"], false);
    assert_eq!(st["data"]["percent"], 0);
    assert!(st["data"]["details"].as_array().unwrap().is_empty());

    // 更新源不可达时 apply 返回 ok=false + error，且状态里记下失败原因。
    let r = call(&state, "POST", "/api/update/apply", &[]);
    assert_eq!(r["ok"], false);
    assert!(
        r["error"].as_str().unwrap_or("").contains("无法获取线上版本"),
        "错误信息应说明取不到线上版本：{}",
        r["error"]
    );
    let st = call(&state, "GET", "/api/update/status", &[]);
    assert_eq!(st["data"]["running"], false);
    assert_eq!(st["data"]["phase"], "更新失败");
    assert!(!st["data"]["error"].as_str().unwrap_or("").is_empty());
    assert_eq!(st["data"]["percent"], 100);
}
