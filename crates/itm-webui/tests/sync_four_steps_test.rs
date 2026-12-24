//! 全自动同步回归：发现后无需人工确认/勾选，自动配对并双向收敛。
//! 所有实例使用 target/test-tmp 独立目录与随机空闲端口，关闭真实局域网广播。

use itm_sync::discover::{
    parse_probe_with, parse_response_with, probe_packet_with, response_packet_with, DiscoveredPeer,
};
use itm_webui::sync_service::{hex16, SyncConfig, SyncService};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn tmp_root(tag: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp")
        .join(format!("fourstep-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for sub in ["sync", "import", "photos", "blobs"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    root
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn free_udp_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn make_service(tag: &str) -> (Arc<SyncService>, PathBuf, u16) {
    unsafe { std::env::set_var("ITM_NO_AUTODISCOVER", "1"); }
    let port = free_port();
    let root = tmp_root(tag);
    let svc = SyncService::with_ports(root.clone(), port, free_udp_port()).unwrap();
    let mut cfg = SyncConfig::default();
    cfg.enabled = true;
    cfg.auto_discover = false;
    svc.save_config(cfg).unwrap();
    svc.start().unwrap();
    (svc, root, port)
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

fn wait_until<F: Fn() -> bool>(timeout: Duration, cond: F) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() { return true; }
        std::thread::sleep(Duration::from_millis(50));
    }
    cond()
}

/// 发现结果进入地址簿后自动配对 + 双向同步，无需任何确认/勾选/开启步骤。
#[test]
fn auto_discover_pairs_and_syncs_without_manual_steps() {
    let (a, root_a, _) = make_service("a");
    let (b, root_b, port_b) = make_service("b");
    add_inspection(&root_b, "fourstep-i1");
    add_inspection(&root_a, "fourstep-a1");
    let identity_b = itm_sync::identity::DeviceIdentity::load_or_create(&root_b.join("sync")).unwrap();
    let identity_a = itm_sync::identity::DeviceIdentity::load_or_create(&root_a.join("sync")).unwrap();
    let dev_b = hex16(&identity_b.keys.device_id());
    let dev_a = hex16(&identity_a.keys.device_id());
    let addr_b = format!("127.0.0.1:{port_b}");

    // 模拟局域网发现到 B：不点任何按钮，调用自动流程即可收敛。
    *a.discovered.lock().unwrap() = vec![DiscoveredPeer {
        device_id: identity_b.keys.device_id(),
        addr: addr_b.clone(),
        name: "TEST-PEER-B".into(),
        tcp_port: port_b,
        machine: "TEST-MACHINE-B".into(),
        auto_pair: true,
    }];
    a.auto_discover_once();

    assert!(wait_until(Duration::from_secs(8), || has_inspection(&root_a, "fourstep-i1")),
        "发现后应自动把 B 的记录同步到 A");
    assert!(wait_until(Duration::from_secs(8), || has_inspection(&root_b, "fourstep-a1")),
        "同一会话应把 A 的记录推送给 B");
    assert!(a.list_peers().unwrap().iter().any(|p| p["device"] == dev_b), "应自动建立配对");
    assert!(b.list_peers().unwrap().iter().any(|p| p["device"] == dev_a), "对端也应自动配对");
    assert!(a.pending_pairings_json().is_empty(), "不再需要人工确认配对码");
    assert!(a.status_json()["pending_pairing"].is_null());
    assert_eq!(a.status_json()["computers"].as_array().unwrap().iter()
        .find(|c| c["device"] == dev_b).unwrap()["sync"], true, "已配对设备自动参与同步");

    // 地址簿记录真实监听端口（局域网路径）。
    let routes_text = std::fs::read_to_string(root_a.join("sync").join("peers.json")).unwrap();
    let routes: serde_json::Value = serde_json::from_str(&routes_text).unwrap();
    assert_eq!(routes[&dev_b]["lan"], addr_b);

    a.stop();
    b.stop();
    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
}

#[test]
fn discovery_packet_empty_machine_preserves_auto_pair_false() {
    let id = [0xabu8; 16];
    let packet = response_packet_with(&id, 7837, "PC", "", false);
    let parsed = parse_response_with(&packet).unwrap();
    assert_eq!(parsed, (id, 7837, "PC".into(), "".into(), false));
}

/// 扩展探测包带监听端口/电脑名/机器标识，接收方据此可直接回连同步。
#[test]
fn probe_packet_carries_listen_port_and_name() {
    let id = [0x5au8; 16];
    let packet = probe_packet_with(&id, 19001, "会议室电脑", "OTHER-PC-01");
    let parsed = parse_probe_with(&packet).unwrap();
    assert_eq!(parsed.device_id, id);
    assert_eq!(parsed.tcp_port, 19001);
    assert_eq!(parsed.name, "会议室电脑");
    assert_eq!(parsed.machine, "OTHER-PC-01");
    // 旧版裸探测包仍可解析（端口为 0，由接收方按默认端口处理）。
    let legacy = b"ITMDISC1 PROBE abababababababababababababababab";
    let parsed_legacy = parse_probe_with(legacy).unwrap();
    assert_eq!(parsed_legacy.device_id, [0xabu8; 16]);
    assert_eq!(parsed_legacy.tcp_port, 0);
}

#[test]
fn real_udp_discovery_finds_peer_and_filters_same_machine() {
    use itm_sync::discover::{bind_responder, machine_token, respond_step_with};
    unsafe { std::env::set_var("ITM_NO_AUTODISCOVER", "1"); }
    let dport = free_udp_port();
    let root = tmp_root("udp");
    let svc = SyncService::with_ports(root.clone(), free_port(), dport).unwrap();

    // 第一轮：模拟另一台电脑（中文名称 + 不同机器标识）在 UDP 端口应答。
    let peer_id = [0x5au8; 16];
    let peer_tcp_port = 19001u16;
    let responder = std::thread::spawn(move || {
        let sock = bind_responder(dport).unwrap();
        let _ = sock.set_read_timeout(Some(Duration::from_millis(100)));
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            let _ = respond_step_with(&sock, peer_id, peer_tcp_port, "会议室电脑", "OTHER-PC-01", true);
        }
    });
    let found = svc.discover().unwrap();
    responder.join().unwrap();
    assert_eq!(found.len(), 1, "真实 UDP 广播应发现局域网对端: {:?}", found);
    assert_eq!(found[0].name, "会议室电脑", "中文电脑名应完整保留");
    assert!(found[0].addr.ends_with(&format!(":{peer_tcp_port}")), "发现地址应带对端同步端口: {}", found[0].addr);
    let status = svc.status_json();
    assert_eq!(status["discovered"].as_array().unwrap().len(), 1);
    assert!(svc.list_peers().unwrap().is_empty(), "仅发现不应写配对表");
    // 发现即记住地址，供自动同步直接使用。
    let routes: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("sync").join("peers.json")).unwrap()
    ).unwrap();
    assert_eq!(routes[&hex16(&peer_id)]["lan"], found[0].addr);

    // 第二轮：同机多实例（machine_token 与本机一致）必须被过滤，不能自己连自己。
    let same_machine = machine_token(&svc.local_machine().to_string());
    let responder = std::thread::spawn(move || {
        let sock = bind_responder(dport).unwrap();
        let _ = sock.set_read_timeout(Some(Duration::from_millis(100)));
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            let _ = respond_step_with(&sock, peer_id, peer_tcp_port, "同机实例", &same_machine, true);
        }
    });
    let found = svc.discover().unwrap();
    responder.join().unwrap();
    assert!(found.is_empty(), "同机多实例应被过滤: {:?}", found);

    let _ = std::fs::remove_dir_all(&root);
}
