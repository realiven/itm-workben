//! 验证 SyncService 编排：两个实例通过真实 TCP + Noise XX 收敛。
//! 内核同步本身由 itm-sync 的 two_nodes 测试覆盖；这里验证编排层（服务/状态/配对确认）正确。

use itm_webui::sync_service::{SyncConfig, SyncService};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn tmp_root(tag: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp").join(format!("webui-sync-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("sync")).unwrap();
    std::fs::create_dir_all(root.join("import")).unwrap();
    std::fs::create_dir_all(root.join("photos")).unwrap();
    std::fs::create_dir_all(root.join("blobs")).unwrap();
    root
}

/// 等待某实例的 pending pairing 出现并确认（模拟前端点"确认校验码"）。
fn confirm_loop(svc: Arc<SyncService>, stop: Arc<std::sync::atomic::AtomicBool>) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline && !stop.load(std::sync::atomic::Ordering::SeqCst) {
        if let Some(p) = svc.pending_pairing_json() {
            let token = p["token"].as_str().unwrap_or("").to_string();
            let _ = svc.confirm_pairing(&token);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn two_sync_services_converge() {
    // 动态选一个空闲端口，避免与本机正在运行的发布版（默认 7837）冲突。
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let dprobe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let dport = dprobe.local_addr().unwrap().port();
    drop(dprobe);
    unsafe { std::env::set_var("ITM_SYNC_PORT", port.to_string()); }
    unsafe { std::env::set_var("ITM_DISCOVERY_PORT", dport.to_string()); }
    let root_a = tmp_root("a");
    let root_b = tmp_root("b");

    // B 启用同步并监听；A 不监听，只做客户端。测试关闭自动广播，绝不碰真实局域网。
    let b = SyncService::new(root_b.clone()).unwrap();
    let mut cfg_b = SyncConfig::default();
    cfg_b.enabled = true;
    cfg_b.auto_discover = false;
    b.save_config(cfg_b).unwrap();
    b.start().unwrap();
    let a = SyncService::new(root_a.clone()).unwrap();

    // A 加一条巡检记录（模拟界面保存）。
    {
        let identity = itm_sync::identity::DeviceIdentity::load_or_create(&root_a.join("sync")).unwrap();
        let mut store = itm_store::Store::open(&root_a.join("itm.db")).unwrap();
        store.enable_sync(Box::new(identity.keys.clone())).unwrap();
        store.add_inspection(&itm_store::InspectionEntry {
            id: "sync-test-i1".into(), project: "亳州学院".into(),
            building: "图书馆".into(), month: "2026-12".into(),
            date: "2026-12-20".into(), handling: "正常".into(),
        }).unwrap();
        store.ensure_initial_ops().unwrap();
    }

    // A 的连接放线程里；主线程同时确认 A、B 两端的 SAS 配对码。
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_b = stop.clone();
    let b_conf = b.clone();
    let bt = std::thread::spawn(move || confirm_loop(b_conf, stop_b));
    let a_conf = a.clone();
    let stop_a = stop.clone();
    let at = std::thread::spawn(move || confirm_loop(a_conf, stop_a));

    // 第 2 步：连接（只配对）；第 3 步：两端勾选同步；第 4 步：发起同步。
    let a_conn = a.clone();
    let addr = format!("127.0.0.1:{port}");
    let conn_addr = addr.clone();
    assert!(std::thread::spawn(move || a_conn.connect_peer(&conn_addr)).join().unwrap().is_ok());
    // 等待两端都完成配对落库（A 返回只代表 A 端完成，B 端 SAS 确认和 save_peer 可能稍后）。
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline && b.list_peers().unwrap_or_default().is_empty() {
        std::thread::sleep(Duration::from_millis(40));
    }
    let identity_a = itm_sync::identity::DeviceIdentity::load_or_create(&root_a.join("sync")).unwrap();
    let identity_b = itm_sync::identity::DeviceIdentity::load_or_create(&root_b.join("sync")).unwrap();
    a.set_peer_sync(&itm_webui::sync_service::hex16(&identity_b.keys.device_id()), true).unwrap();
    b.set_peer_sync(&itm_webui::sync_service::hex16(&identity_a.keys.device_id()), true).unwrap();
    let a_sync = a.clone();
    let sync_thread = std::thread::spawn(move || a_sync.sync_now(&addr));
    let result = sync_thread.join().unwrap();
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    bt.join().unwrap();
    at.join().unwrap();

    assert!(result.is_ok(), "同步应成功: {:?}", result.err());
    let msg = result.unwrap();
    assert!(msg.contains("同步完成"), "应返回同步完成: {msg}");

    // 验证收敛：B 的库里应有 A 的那条巡检。
    let identity_b = itm_sync::identity::DeviceIdentity::load_or_create(&root_b.join("sync")).unwrap();
    let mut store_b = itm_store::Store::open(&root_b.join("itm.db")).unwrap();
    store_b.enable_sync(Box::new(identity_b.keys.clone())).unwrap();
    let inspections = store_b.all_inspections_extra().unwrap();
    assert!(inspections.iter().any(|e| e.id == "sync-test-i1"), "B 应收到 A 的巡检记录");

    // 状态查询应反映真实结果（A 是推送方，pushed > 0）。
    let status = a.status_json();
    assert!(status["pushed"].as_u64().unwrap_or(0) > 0, "状态应反映推送数: {status}");

    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
}
