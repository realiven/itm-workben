//! 局域网自动发现/同步、纯局域网地址过滤与本地变更自动推送的隔离回归测试。
//!
//! 所有实例使用 target/test-tmp 下的独立数据目录与随机空闲端口，并关闭启动自动广播，
//! 绝不占用在用版的 7837/7838，也不向真实局域网发包或读写在用版数据。

use itm_sync::discover::{parse_response_with, response_packet_with, DiscoveredPeer};
use itm_webui::sync_service::{hex16, SyncConfig, SyncService};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn tmp_root(tag: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp")
        .join(format!("autodisc-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for sub in ["sync", "import", "photos", "blobs"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    root
}

fn free_tcp_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

fn free_udp_port() -> u16 {
    let s = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    s.local_addr().unwrap().port()
}

fn make_service(tag: &str, port: u16, discover_port: u16) -> (Arc<SyncService>, PathBuf) {
    let root = tmp_root(tag);
    let svc = SyncService::with_ports(root.clone(), port, discover_port).unwrap();
    let mut cfg = SyncConfig::default();
    cfg.enabled = true;
    // 测试不向真实局域网广播；发现结果由测试显式注入（仅走隔离回环端口）。
    cfg.auto_discover = false;
    svc.save_config(cfg).unwrap();
    svc.start().unwrap();
    (svc, root)
}

fn add_inspection(root: &PathBuf, id: &str) {
    let identity = itm_sync::identity::DeviceIdentity::load_or_create(&root.join("sync")).unwrap();
    let mut store = itm_store::Store::open(&root.join("itm.db")).unwrap();
    store.enable_sync(Box::new(identity.keys.clone())).unwrap();
    store.add_inspection(&itm_store::InspectionEntry {
        id: id.into(),
        project: "亳州学院".into(),
        building: "图书馆".into(),
        month: "2026-12".into(),
        date: "2026-12-20".into(),
        handling: "正常".into(),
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

#[test]
fn discovery_packet_carries_machine_and_auto_pair() {
    let id = [0xabu8; 16];
    let packet = response_packet_with(&id, 7837, "MATEBOOK", "PC-01", true);
    let parsed = parse_response_with(&packet).unwrap();
    assert_eq!(parsed, (id, 7837, "MATEBOOK".into(), "PC-01".into(), true));
    // 兼容旧格式：缺省 machine 与 auto_pair。
    let legacy = b"ITMDISC1 RESP abababababababababababababababab 7837 PC-02";
    let parsed_legacy = parse_response_with(legacy).unwrap();
    assert_eq!(parsed_legacy, ([0xabu8; 16], 7837, "PC-02".into(), "".into(), true));
    // 禁止自动配对标志。
    let no_auto = response_packet_with(&id, 7837, "PC", "PC-03", false);
    assert_eq!(parse_response_with(&no_auto).unwrap().4, false);
}

/// 自动配对同步后记录局域网地址；同机多实例的发现结果必须被忽略，不能自己连自己。
#[test]
fn auto_sync_records_lan_route_and_ignores_same_machine() {
    let port_a = free_tcp_port();
    let port_b = free_tcp_port();
    let (a, root_a) = make_service("a", port_a, free_udp_port());
    let (b, root_b) = make_service("b", port_b, free_udp_port());
    add_inspection(&root_b, "autodisc-i1");
    add_inspection(&root_a, "autodisc-a1");

    let identity_b = itm_sync::identity::DeviceIdentity::load_or_create(&root_b.join("sync")).unwrap();
    let identity_a = itm_sync::identity::DeviceIdentity::load_or_create(&root_a.join("sync")).unwrap();
    let dev_b = hex16(&identity_b.keys.device_id());
    let dev_a = hex16(&identity_a.keys.device_id());

    // 模拟发现到 B 后自动同步。
    *a.discovered.lock().unwrap() = vec![DiscoveredPeer {
        device_id: identity_b.keys.device_id(),
        addr: format!("127.0.0.1:{port_b}"),
        name: "TEST-PEER-B".into(),
        tcp_port: port_b,
        machine: "TEST-MACHINE-B".into(),
        auto_pair: true,
    }];
    a.auto_discover_once();
    assert!(wait_until(Duration::from_secs(8), || has_inspection(&root_a, "autodisc-i1")),
        "自动同步应把 B 的记录拉到 A");
    assert!(wait_until(Duration::from_secs(8), || has_inspection(&root_b, "autodisc-a1")),
        "自动同步应把 A 的记录推到 B");

    // 地址簿应记录局域网路径，界面 computers 应输出 kind=lan 的条目。
    let routes_text = std::fs::read_to_string(root_a.join("sync").join("peers.json")).unwrap();
    let routes: serde_json::Value = serde_json::from_str(&routes_text).unwrap();
    assert_eq!(routes[&dev_b]["lan"], format!("127.0.0.1:{port_b}"));
    let _ = a.list_peers();
    let _ = a.probe_addrs();
    let computers = a.status_json()["computers"].clone();
    assert!(computers.as_array().unwrap().iter().any(|c| {
        c["device"] == dev_b && c["kind"] == "lan" && c["lanAddr"] == format!("127.0.0.1:{port_b}")
    }), "同步中心应显示局域网路径: {computers}");
    // 对端也要记录 A 的真实监听端口（不是临时源端口）。
    let routes_b: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(root_b.join("sync").join("peers.json")).unwrap()
    ).unwrap();
    assert_eq!(routes_b[&dev_a]["lan"], format!("127.0.0.1:{port_a}"));

    // 同机多实例（machine 相同）的发现结果必须被忽略，不自动配对/同步。
    let root_c = tmp_root("c");
    let identity_c = itm_sync::identity::DeviceIdentity::load_or_create(&root_c.join("sync")).unwrap();
    *a.discovered.lock().unwrap() = vec![DiscoveredPeer {
        device_id: identity_c.keys.device_id(),
        addr: format!("127.0.0.1:{}", free_tcp_port()),
        name: "SAME-PC".into(),
        tcp_port: 7899,
        machine: a.local_machine().to_string(),
        auto_pair: true,
    }];
    a.auto_discover_once();
    assert_eq!(a.list_peers().unwrap().len(), 1, "同机实例不能触发自动配对");
    assert!(a.status_json()["pending_pairing"].is_null());

    a.stop();
    b.stop();
    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
    let _ = std::fs::remove_dir_all(&root_c);
}

/// 只使用局域网：旧版手动远程地址和 remote 字段加载时被忽略，已配对设备仍走局域网。
#[test]
fn lan_only_ignores_legacy_manual_and_remote_routes() {
    let port_b = free_tcp_port();
    let (a, root_a) = make_service("lanonly-a", free_tcp_port(), free_udp_port());
    let (b, root_b) = make_service("lanonly-b", port_b, free_udp_port());
    add_inspection(&root_b, "lanonly-i1");
    let identity_b = itm_sync::identity::DeviceIdentity::load_or_create(&root_b.join("sync")).unwrap();
    let dev_b = hex16(&identity_b.keys.device_id());
    let addr_b = format!("127.0.0.1:{port_b}");

    // 首次自动同步（同时完成配对与双向同步）。
    assert!(a.sync_now(&addr_b).is_ok());
    assert!(wait_until(Duration::from_secs(5), || has_inspection(&root_a, "lanonly-i1")));
    let routes_text = std::fs::read_to_string(root_a.join("sync").join("peers.json")).unwrap();
    let routes: serde_json::Value = serde_json::from_str(&routes_text).unwrap();
    assert_eq!(routes[&dev_b]["lan"], addr_b);
    assert!(routes[&dev_b].get("remote").is_none(), "新地址簿不应再写 remote 字段: {routes}");
    a.stop();

    // 模拟旧版遗留：已配对设备带 remote 路径，同时还有 manual: 手动远程地址。
    let mut legacy = routes.clone();
    legacy[&dev_b]["remote"] = serde_json::json!(format!("127.0.0.1:{}", free_tcp_port()));
    legacy["manual:203.0.113.10:7837"] = serde_json::json!({
        "lan": "", "remote": "203.0.113.10:7837", "name": "", "kind": "remote", "sync": true
    });
    std::fs::write(
        root_a.join("sync").join("peers.json"),
        serde_json::to_string_pretty(&legacy).unwrap(),
    ).unwrap();

    let a2 = SyncService::with_ports(root_a.clone(), free_tcp_port(), free_udp_port()).unwrap();
    a2.start().unwrap();
    let computers = a2.status_json()["computers"].clone();
    let rows = computers.as_array().unwrap();
    assert!(rows.iter().any(|c| c["device"] == dev_b && c["kind"] == "lan" && c["lanAddr"] == addr_b),
        "重启后应只保留局域网地址: {computers}");
    assert!(rows.iter().all(|c| c.get("remoteAddr").is_none() && c.get("remoteOnline").is_none()),
        "不应再输出远程地址字段: {computers}");
    assert!(rows.iter().all(|c| c["device"] != "manual:203.0.113.10:7837"),
        "手动远程地址不应出现在同步电脑列表: {computers}");
    let probed = a2.probe_addrs();
    assert_eq!(probed.len(), 1, "只应探测局域网地址: {probed:?}");
    assert_eq!(probed[0]["addr"], addr_b);
    assert_eq!(probed[0]["kind"], "lan");
    let err = a2.sync_now("203.0.113.10:7837").unwrap_err();
    assert!(err.contains("只支持局域网同步地址"), "非局域网地址必须直接拒绝: {err}");

    a2.stop();
    b.stop();
    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
}

/// 本地数据写盘后事件驱动自动推送（150ms 去抖，无需手动点「立即同步」）。
/// 这里由接收端 B 主动推送回 A，专门覆盖「对端记录真实监听端口」的修复。
#[test]
fn local_change_auto_syncs_paired_peer() {
    let port_a = free_tcp_port();
    let port_b = free_tcp_port();
    let (a, root_a) = make_service("chg-a", port_a, free_udp_port());
    let (b, root_b) = make_service("chg-b", port_b, free_udp_port());
    let addr_b = format!("127.0.0.1:{port_b}");
    assert!(a.sync_now(&addr_b).is_ok(), "首次自动同步应成功");
    assert!(wait_until(Duration::from_secs(5), || {
        a.list_peers().map(|p| !p.is_empty()).unwrap_or(false)
            && b.list_peers().map(|p| !p.is_empty()).unwrap_or(false)
    }));

    // B 新增一条记录后触发本地变更通知：B 应凭地址簿里 A 的真实端口主动推送成功。
    add_inspection(&root_b, "chg-i1");
    b.notify_local_change();
    let ok = wait_until(Duration::from_secs(8), || has_inspection(&root_a, "chg-i1"));
    assert!(ok, "接收端本地变更也应自动推回对端（地址簿端口必须正确）");

    a.stop();
    b.stop();
    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
}
