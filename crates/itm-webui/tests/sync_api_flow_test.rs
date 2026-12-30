//! 全自动同步 API 契约测试：无需人工确认/勾选，一次 run 即完成配对与双向同步。
//! 使用 target/test-tmp 下独立目录与随机端口，关闭真实局域网广播，只走回环 TCP。

use itm_webui::adapter::AppState;
use itm_webui::bridge::Request;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn tmp_root(tag: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp")
        .join(format!("syncapi-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("import")).unwrap();
    root
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn call(state: &AppState, method: &str, path: &str, body: Value) -> Value {
    let req = Request {
        method: method.into(), path: path.into(), query: HashMap::new(), body, raw_body: Vec::new(),
    };
    let resp = state.dispatch(&req).expect("API 应存在");
    assert_eq!(resp.status, 200, "{path} 返回非 200");
    serde_json::from_slice(&resp.body).unwrap()
}

fn wait_until<F: Fn() -> bool>(timeout: Duration, cond: F) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() { return true; }
        std::thread::sleep(Duration::from_millis(40));
    }
    cond()
}

fn add_inspection(root: &PathBuf, id: &str) {
    let identity = itm_sync::identity::DeviceIdentity::load_or_create(&root.join("sync")).unwrap();
    let mut store = itm_store::Store::open(&root.join("itm.db")).unwrap();
    store.enable_sync(Box::new(identity.keys.clone())).unwrap();
    store.add_inspection(&itm_store::InspectionEntry {
        id: id.into(), project: "亳州学院".into(), building: "图书馆".into(),
        month: "2026-12".into(), date: "2026-12-20".into(), handling: "正常".into(),
    }).unwrap();
    store.ensure_initial_ops().unwrap();
}

fn has_inspection(root: &PathBuf, id: &str) -> bool {
    let identity = itm_sync::identity::DeviceIdentity::load_or_create(&root.join("sync")).unwrap();
    let mut store = itm_store::Store::open(&root.join("itm.db")).unwrap();
    store.enable_sync(Box::new(identity.keys.clone())).unwrap();
    store.all_inspections_extra().unwrap().iter().any(|e| e.id == id)
}

#[test]
fn auto_sync_api_contract() {
    unsafe {
        std::env::set_var("ITM_NO_AUTODISCOVER", "1");
        std::env::set_var("ITM_DISCOVERY_PORT", free_port().to_string());
    }
    let port_a = free_port();
    let port_b = free_port();
    let root_a = tmp_root("a");
    let root_b = tmp_root("b");
    // AppState::new 内部按环境变量读取同步端口；两个实例必须先分别设端口再构造。
    unsafe { std::env::set_var("ITM_SYNC_PORT", port_a.to_string()); }
    let a = Arc::new(AppState::new(root_a.clone()));
    unsafe { std::env::set_var("ITM_SYNC_PORT", port_b.to_string()); }
    let b = Arc::new(AppState::new(root_b.clone()));
    let sa = a.sync.as_ref().unwrap().clone();
    let sb = b.sync.as_ref().unwrap().clone();
    sa.start().unwrap();
    sb.start().unwrap();
    add_inspection(&root_a, "api-a1");
    add_inspection(&root_b, "api-b1");
    let addr_b = format!("127.0.0.1:{port_b}");

    // 默认就是开启自动同步。
    let status = call(&a, "GET", "/api/sync2/status", Value::Null);
    assert_eq!(status["data"]["enabled"], true, "默认应开启自动同步");
    assert_eq!(status["data"]["peer_count"], 0);
    assert!(status["data"]["pending_pairing"].is_null(), "不再有人工配对码");

    // 发现接口可用（不会自动连接，但同步服务默认已就绪）。
    let disc = call(&a, "POST", "/api/sync2/discover", json!({}));
    assert_eq!(disc["ok"], true);

    // 一次 run 即自动配对 + 双向同步，无需勾选/确认。
    let r = call(&a, "POST", "/api/sync2/run", json!({ "addr": addr_b }));
    assert_eq!(r["ok"], true);
    assert!(wait_until(Duration::from_secs(10), || {
        has_inspection(&root_a, "api-b1") && has_inspection(&root_b, "api-a1")
            && sa.status_json()["last_sync"].as_u64().unwrap_or(0) > 0
    }), "一次 run 应完成双向同步");

    let status = call(&a, "GET", "/api/sync2/status", Value::Null);
    assert_eq!(status["data"]["percent"], 100);
    assert_eq!(status["data"]["step"], 4);
    assert_eq!(status["data"]["phase"], "完成");
    assert!(status["data"]["details"].as_array().map(|v| !v.is_empty()).unwrap_or(false));
    assert!(status["data"]["last_result"].as_str().unwrap_or("").contains("同步完成"));
    assert_eq!(status["data"]["peer_count"], 1);
    assert_eq!(status["data"]["computers"].as_array().unwrap().iter()
        .find(|c| c["isSelf"] == false).unwrap()["sync"], true);
    // 数据版本变化：界面下一次 GET 会自动重载新数据。
    assert!(sa.data_version() > 0);
    assert!(sb.data_version() > 0);

    // 同步控制接口在同步进行中仍可用（用于查询进度/暂停）。
    sa.state.lock().unwrap().running = true;
    let ok_ctrl = call(&a, "POST", "/api/sync2/peer/sync", json!({ "device": "x", "sync": true }));
    assert_eq!(ok_ctrl["ok"], true, "同步控制接口不应被锁: {ok_ctrl}");
    sa.state.lock().unwrap().running = false;

    // 同步过来的数据必须在下一次页面 GET 时自动生效（适配层按 data_version 重载视图）。
    let created = call(&b, "POST", "/api/project/create", json!({ "name": "同步测试项目" }));
    assert_eq!(created["ok"], true, "B 创建项目失败: {created}");
    let r = call(&a, "POST", "/api/sync2/run", json!({ "addr": addr_b }));
    assert_eq!(r["ok"], true);
    assert!(wait_until(Duration::from_secs(10), || {
        let projects = call(&a, "GET", "/api/projects", Value::Null);
        projects["data"].as_array().map(|arr| arr.iter().any(|v| v == "同步测试项目")).unwrap_or(false)
    }), "同步后 A 的页面数据应实时生效（无需重启）");

    // 关闭自动同步：状态如实反映。
    let r = call(&a, "POST", "/api/sync2/config/save", json!({ "enabled": false }));
    assert_eq!(r["ok"], true);
    assert_eq!(r["data"]["enabled"], false);
    let r = call(&a, "POST", "/api/sync2/config/save", json!({ "enabled": true }));
    assert_eq!(r["ok"], true);
    assert_eq!(r["data"]["enabled"], true);

    // 纯局域网契约：状态不再下发手动远程地址，手动远程入口已删除。
    let status = call(&a, "GET", "/api/sync2/status", Value::Null);
    assert!(status["data"].get("manual_peers").is_none(), "状态不应再下发 manual_peers: {status}");
    assert!(status["data"].get("peer_list").is_none(), "状态不应再下发 peer_list: {status}");
    assert!(status["data"]["computers"].as_array().unwrap().iter()
        .all(|c| c.get("remoteAddr").is_none() && c.get("remoteOnline").is_none()),
        "同步电脑列表不应再带远程地址字段: {status}");
    let removed = Request {
        method: "POST".into(),
        path: "/api/sync2/direct/connect-addrs".into(),
        query: HashMap::new(),
        body: json!({ "addrs": "203.0.113.10:7837" }),
        raw_body: Vec::new(),
    };
    assert!(a.dispatch(&removed).is_none(), "手动远程地址入口应已删除");

    sa.stop();
    sb.stop();
    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
}
