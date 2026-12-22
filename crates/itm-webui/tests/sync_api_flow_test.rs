//! 同步中心四步流程的 API 契约测试：discover → connect → peer/sync → config/save + run。
//! 使用 target/test-tmp 下独立目录与随机端口，关闭真实局域网广播，只走回环 TCP。

use itm_webui::adapter::AppState;
use itm_webui::bridge::Request;
use itm_sync::discover::DiscoveredPeer;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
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

fn confirm_loop(state: &Arc<AppState>, stop: Arc<AtomicBool>) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !stop.load(Ordering::SeqCst) {
        let status = call(state, "GET", "/api/sync2/status", Value::Null);
        if let Some(token) = status["data"]["pending_pairing"]["token"].as_str() {
            let _ = call(state, "POST", "/api/sync2/pair/confirm", json!({ "token": token }));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_until<F: Fn() -> bool>(timeout: Duration, cond: F) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() { return true; }
        std::thread::sleep(Duration::from_millis(40));
    }
    cond()
}

#[test]
fn sync_center_api_four_steps() {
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
    let addr_b = format!("127.0.0.1:{port_b}");
    let identity_b = itm_sync::identity::DeviceIdentity::load_or_create(&root_b.join("sync")).unwrap();
    let identity_a = itm_sync::identity::DeviceIdentity::load_or_create(&root_a.join("sync")).unwrap();
    let dev_b = itm_webui::sync_service::hex16(&identity_b.keys.device_id());
    let dev_a = itm_webui::sync_service::hex16(&identity_a.keys.device_id());

    // 第 1 步：发现接口可用，注入发现结果后 status 展示且未配对
    let disc = call(&a, "POST", "/api/sync2/discover", json!({}));
    assert_eq!(disc["ok"], true);
    *sa.discovered.lock().unwrap() = vec![DiscoveredPeer {
        device_id: identity_b.keys.device_id(),
        addr: addr_b.clone(),
        name: "会议室电脑".into(),
        tcp_port: port_b,
        machine: "OTHER-PC".into(),
        auto_pair: true,
    }];
    let status = call(&a, "GET", "/api/sync2/status", Value::Null);
    assert_eq!(status["data"]["discovered"][0]["name"], "会议室电脑");
    assert_eq!(status["data"]["discovered"][0]["paired"], false);
    assert_eq!(status["data"]["peer_count"], 0);

    // 第 2 步：连接接口
    let stop = Arc::new(AtomicBool::new(false));
    let ca = a.clone();
    let cb = b.clone();
    let ta = std::thread::spawn({ let s = stop.clone(); move || confirm_loop(&ca, s) });
    let tb = std::thread::spawn({ let s = stop.clone(); move || confirm_loop(&cb, s) });
    let conn = call(&a, "POST", "/api/sync2/connect", json!({ "addr": addr_b }));
    assert_eq!(conn["ok"], true);
    assert!(wait_until(Duration::from_secs(10), || {
        sa.list_peers().map(|p| !p.is_empty()).unwrap_or(false)
            && sb.list_peers().map(|p| !p.is_empty()).unwrap_or(false)
    }), "connect 接口应完成双端配对");
    stop.store(true, Ordering::SeqCst);
    ta.join().unwrap();
    tb.join().unwrap();
    let status = call(&a, "GET", "/api/sync2/status", Value::Null);
    assert_eq!(status["data"]["peer_count"], 1);
    assert_eq!(status["data"]["computers"].as_array().unwrap().iter()
        .find(|c| c["device"] == dev_b).unwrap()["sync"], false, "新连接默认未勾选同步");

    // 第 3 步：勾选同步接口
    let r = call(&a, "POST", "/api/sync2/peer/sync", json!({ "device": dev_b, "sync": true }));
    assert_eq!(r["ok"], true);
    let r = call(&b, "POST", "/api/sync2/peer/sync", json!({ "device": dev_a, "sync": true }));
    assert_eq!(r["ok"], true);
    let status = call(&a, "GET", "/api/sync2/status", Value::Null);
    assert_eq!(status["data"]["computers"].as_array().unwrap().iter()
        .find(|c| c["device"] == dev_b).unwrap()["sync"], true);

    // 第 4 步：开启同步总开关 + 立即同步
    let r = call(&a, "POST", "/api/sync2/config/save", json!({ "enabled": true, "auto_discover": true }));
    assert_eq!(r["ok"], true);
    assert_eq!(r["data"]["enabled"], true);
    let r = call(&a, "POST", "/api/sync2/run", json!({}));
    assert_eq!(r["ok"], true);
    assert!(wait_until(Duration::from_secs(8), || {
        sa.status_json()["last_sync"].as_u64().unwrap_or(0) > 0
    }), "开启同步后应完成一轮同步");

    // 关闭总开关：发现与连接通道仍可用，数据交换停止
    let r = call(&a, "POST", "/api/sync2/config/save", json!({ "enabled": false }));
    assert_eq!(r["ok"], true);
    assert_eq!(r["data"]["enabled"], false);
    assert_eq!(call(&a, "POST", "/api/sync2/discover", json!({}))["ok"], true);

    sa.stop();
    sb.stop();
    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
}
