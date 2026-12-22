//! 局域网自动发现/配对、远程 IP、局域网优先与本地变更自动推送的隔离回归测试。
//!
//! 所有实例使用 target/test-tmp 下的独立数据目录与随机空闲端口，并关闭启动自动广播，
//! 绝不占用在用版的 7837/7838，也不向真实局域网发包或读写在用版数据。

use itm_sync::discover::{parse_response_with, response_packet_with, DiscoveredPeer};
use itm_webui::sync_service::{SyncConfig, SyncService};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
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

fn confirm_loop(svc: Arc<SyncService>, stop: Arc<AtomicBool>) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !stop.load(Ordering::SeqCst) {
        if let Some(p) = svc.pending_pairing_json() {
            let token = p["token"].as_str().unwrap_or("").to_string();
            let _ = svc.confirm_pairing(&token);
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn wait_until<F: Fn() -> bool>(timeout: Duration, cond: F) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() { return true; }
        std::thread::sleep(Duration::from_millis(50));
    }
    cond()
}

/// A 的 connect_peer 返回只代表 A 端完成配对；等 B 端 SAS 确认与 save_peer 也落库。
fn wait_b_paired(b: &Arc<SyncService>) {
    assert!(wait_until(Duration::from_secs(8), || {
        b.list_peers().map(|p| !p.is_empty()).unwrap_or(false)
    }), "对端应完成配对落库");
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

/// 发现结果经 SAS 确认完成连接；连接后不同步，勾选并开启同步后才收敛，并记入局域网优先地址簿。
#[test]
fn auto_discover_pairs_with_sas_and_syncs_lan_first() {
    let port_a = free_tcp_port();
    let port_b = free_tcp_port();
    let (a, root_a) = make_service("a", port_a, free_udp_port());
    let (b, root_b) = make_service("b", port_b, free_udp_port());
    add_inspection(&root_b, "autodisc-i1");

    let identity_b = itm_sync::identity::DeviceIdentity::load_or_create(&root_b.join("sync")).unwrap();
    let identity_a = itm_sync::identity::DeviceIdentity::load_or_create(&root_a.join("sync")).unwrap();
    let dev_b = itm_webui::sync_service::hex16(&identity_b.keys.device_id());
    let dev_a = itm_webui::sync_service::hex16(&identity_a.keys.device_id());
    // 注入 B 的发现结果：machine 与本机不同、地址是 B 的隔离端口。
    *a.discovered.lock().unwrap() = vec![DiscoveredPeer {
        device_id: identity_b.keys.device_id(),
        addr: format!("127.0.0.1:{port_b}"),
        name: "TEST-PEER-B".into(),
        tcp_port: port_b,
        machine: "TEST-MACHINE-B".into(),
        auto_pair: true,
    }];
    let discovered = a.status_json()["discovered"].clone();
    assert_eq!(discovered[0]["device_id"], dev_b);
    assert_eq!(discovered[0]["paired"], false, "仅发现时不应配对");

    let stop = Arc::new(AtomicBool::new(false));
    let a_c = a.clone();
    let b_c = b.clone();
    let stop_a = stop.clone();
    let stop_b = stop.clone();
    let ta = std::thread::spawn(move || confirm_loop(a_c, stop_a));
    let tb = std::thread::spawn(move || confirm_loop(b_c, stop_b));

    // 第 2 步：连接（只配对、不同步）
    let addr_b = format!("127.0.0.1:{port_b}");
    let a_conn = a.clone();
    let conn_addr = addr_b.clone();
    let tc = std::thread::spawn(move || a_conn.connect_peer(&conn_addr));
    assert!(tc.join().unwrap().is_ok(), "连接应成功");
    wait_b_paired(&b);
    assert!(!has_inspection(&root_a, "autodisc-i1"), "连接阶段不应同步业务数据");
    // 第 3 步：两端勾选同步
    a.set_peer_sync(&dev_b, true).unwrap();
    b.set_peer_sync(&dev_a, true).unwrap();
    // 第 4 步：开启同步
    let mut cfg = a.config.lock().unwrap().clone();
    cfg.enabled = true;
    a.apply_config(cfg).unwrap();
    assert!(a.sync_with_peer(&dev_b).is_ok());
    let ok = wait_until(Duration::from_secs(12), || has_inspection(&root_a, "autodisc-i1"));
    stop.store(true, Ordering::SeqCst);
    ta.join().unwrap();
    tb.join().unwrap();
    assert!(ok, "勾选并开启同步后应把 B 的记录收敛到 A");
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

    // 同机多实例（machine 相同）的发现结果必须被忽略，不自动配对。
    let identity_c = itm_sync::identity::DeviceIdentity::load_or_create(&tmp_root("c").join("sync")).unwrap();
    *a.discovered.lock().unwrap() = vec![DiscoveredPeer {
        device_id: identity_c.keys.device_id(),
        addr: format!("127.0.0.1:{}", free_tcp_port()),
        name: "SAME-PC".into(),
        tcp_port: 7899,
        machine: a.local_machine().to_string(),
        auto_pair: true,
    }];
    a.auto_discover_once();
    assert!(a.pending_pairing_json().is_none(), "同机实例不能触发自动配对");
    assert!(a.status_json()["pending_pairing"].is_null());

    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
}

/// 局域网优先、远程回退：两条路径都配置时先走局域网；局域网不通时自动回退远程。
#[test]
fn lan_priority_and_remote_fallback() {
    let port_b = free_tcp_port();
    let dead_port = free_tcp_port();
    let (a, root_a) = make_service("prio-a", free_tcp_port(), free_udp_port());
    let (b, root_b) = make_service("prio-b", port_b, free_udp_port());
    add_inspection(&root_b, "prio-i1");

    // 先完成一次正常配对（第 2 步连接 + 第 3 步勾选 + 第 4 步同步）。
    let identity_b = itm_sync::identity::DeviceIdentity::load_or_create(&root_b.join("sync")).unwrap();
    let identity_a = itm_sync::identity::DeviceIdentity::load_or_create(&root_a.join("sync")).unwrap();
    let dev_b = itm_webui::sync_service::hex16(&identity_b.keys.device_id());
    let dev_a = itm_webui::sync_service::hex16(&identity_a.keys.device_id());
    let stop = Arc::new(AtomicBool::new(false));
    let ta = std::thread::spawn({ let a = a.clone(); let s = stop.clone(); move || confirm_loop(a, s) });
    let tb = std::thread::spawn({ let b = b.clone(); let s = stop.clone(); move || confirm_loop(b, s) });
    let a_conn = a.clone();
    let addr = format!("127.0.0.1:{port_b}");
    let conn_addr = addr.clone();
    let t = std::thread::spawn(move || a_conn.connect_peer(&conn_addr));
    assert!(t.join().unwrap().is_ok(), "连接应成功");
    wait_b_paired(&b);
    a.set_peer_sync(&dev_b, true).unwrap();
    b.set_peer_sync(&dev_a, true).unwrap();
    let a_sync = a.clone();
    let sync_addr = addr.clone();
    let t = std::thread::spawn(move || a_sync.sync_now(&sync_addr));
    let res = t.join().unwrap();
    stop.store(true, Ordering::SeqCst);
    ta.join().unwrap();
    tb.join().unwrap();
    assert!(res.is_ok(), "配对同步应成功: {:?}", res.err());

    // 同时配置可达的 remote 路径：局域网优先，成功地址应仍是 lan。
    a.set_peer_routes(&dev_b, &format!("127.0.0.1:{port_b}"), &format!("127.0.0.1:{dead_port}"));
    assert!(a.sync_with_peer(&dev_b).is_ok());
    assert_eq!(a.last_peer_addr(&dev_b).as_deref(), Some(format!("127.0.0.1:{port_b}").as_str()));

    // 局域网路径失效、远程可达：自动回退远程并成功同步。
    a.set_peer_routes(&dev_b, &format!("127.0.0.1:{dead_port}"), &format!("127.0.0.1:{port_b}"));
    assert!(a.sync_with_peer(&dev_b).is_ok(), "局域网不通应自动回退远程");
    assert_eq!(a.last_peer_addr(&dev_b).as_deref(), Some(format!("127.0.0.1:{port_b}").as_str()));

    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
}

/// 本地数据写盘后事件驱动自动推送（150ms 去抖，无需手动点「立即同步」）。
#[test]
fn local_change_auto_syncs_paired_peer() {
    let port_b = free_tcp_port();
    let (a, root_a) = make_service("chg-a", free_tcp_port(), free_udp_port());
    let (b, root_b) = make_service("chg-b", port_b, free_udp_port());

    let stop = Arc::new(AtomicBool::new(false));
    let ta = std::thread::spawn({ let a = a.clone(); let s = stop.clone(); move || confirm_loop(a, s) });
    let tb = std::thread::spawn({ let b = b.clone(); let s = stop.clone(); move || confirm_loop(b, s) });
    let identity_b = itm_sync::identity::DeviceIdentity::load_or_create(&root_b.join("sync")).unwrap();
    let identity_a = itm_sync::identity::DeviceIdentity::load_or_create(&root_a.join("sync")).unwrap();
    let dev_b = itm_webui::sync_service::hex16(&identity_b.keys.device_id());
    let dev_a = itm_webui::sync_service::hex16(&identity_a.keys.device_id());
    let addr = format!("127.0.0.1:{port_b}");
    let a_conn = a.clone();
    let conn_addr = addr.clone();
    assert!(std::thread::spawn(move || a_conn.connect_peer(&conn_addr)).join().unwrap().is_ok());
    wait_b_paired(&b);
    a.set_peer_sync(&dev_b, true).unwrap();
    b.set_peer_sync(&dev_a, true).unwrap();
    let a_sync = a.clone();
    assert!(std::thread::spawn(move || a_sync.sync_now(&addr)).join().unwrap().is_ok());
    stop.store(true, Ordering::SeqCst);
    ta.join().unwrap();
    tb.join().unwrap();

    // B 新增一条记录后 A 通知对端；A 应自动拉取到该记录。
    add_inspection(&root_b, "chg-i1");
    a.notify_local_change();
    let ok = wait_until(Duration::from_secs(8), || has_inspection(&root_a, "chg-i1"));
    assert!(ok, "本地变更事件应驱动自动同步把 B 的新记录拉到 A");

    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
}
