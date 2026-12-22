//! 「发现设备 → 连接设备 → 勾选同步 → 开启同步」四步流程端到端回归。
//!
//! 所有实例使用 target/test-tmp 下的独立数据目录与随机空闲端口，关闭真实局域网广播，
//! 只走回环 TCP 握手，绝不占用在用版的 7837/7838，也不向真实局域网发包。

use itm_sync::discover::{parse_response_with, response_packet_with, DiscoveredPeer};
use itm_webui::sync_service::{hex16, SyncConfig, SyncService};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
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

fn confirm_loop(svc: Arc<SyncService>, stop: Arc<AtomicBool>) {
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline && !stop.load(Ordering::SeqCst) {
        for p in svc.pending_pairings_json() {
            if let Some(token) = p["token"].as_str() {
                let _ = svc.confirm_pairing(token);
            }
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

#[test]
fn four_steps_discover_connect_check_sync_enable() {
    let (a, root_a, _) = make_service("a");
    let (b, root_b, port_b) = make_service("b");
    add_inspection(&root_b, "fourstep-i1");
    let identity_b = itm_sync::identity::DeviceIdentity::load_or_create(&root_b.join("sync")).unwrap();
    let identity_a = itm_sync::identity::DeviceIdentity::load_or_create(&root_a.join("sync")).unwrap();
    let dev_b = hex16(&identity_b.keys.device_id());
    let dev_a = hex16(&identity_a.keys.device_id());
    let addr_b = format!("127.0.0.1:{port_b}");

    // 第 1 步：发现（只列设备，不配对、不连接、不同步）
    *a.discovered.lock().unwrap() = vec![DiscoveredPeer {
        device_id: identity_b.keys.device_id(),
        addr: addr_b.clone(),
        name: "TEST-PEER-B".into(),
        tcp_port: port_b,
        machine: "TEST-MACHINE-B".into(),
        auto_pair: true,
    }];
    let status = a.status_json();
    assert_eq!(status["discovered"].as_array().unwrap().len(), 1);
    assert_eq!(status["discovered"][0]["device_id"], dev_b);
    assert_eq!(status["discovered"][0]["paired"], false);
    assert!(a.list_peers().unwrap().is_empty(), "发现阶段不能自动配对");
    assert!(!has_inspection(&root_a, "fourstep-i1"), "发现阶段不能同步数据");

    // 第 2 步：连接（Noise XX 握手 + SAS 确认，建立配对关系，但不同步业务数据）
    let stop = Arc::new(AtomicBool::new(false));
    let stop_a = stop.clone();
    let stop_b = stop.clone();
    let ca = a.clone();
    let cb = b.clone();
    let ta = std::thread::spawn(move || confirm_loop(ca, stop_a));
    let tb = std::thread::spawn(move || confirm_loop(cb, stop_b));
    let a_conn = a.clone();
    let conn_addr = addr_b.clone();
    let tc = std::thread::spawn(move || a_conn.connect_peer(&conn_addr));
    let conn_result = tc.join().unwrap();
    assert!(conn_result.is_ok(), "连接应成功：{:?}", conn_result.err());
    assert!(wait_until(Duration::from_secs(8), || {
        b.list_peers().map(|p| !p.is_empty()).unwrap_or(false)
    }), "B 端应完成配对落库");
    stop.store(true, Ordering::SeqCst);
    ta.join().unwrap();
    tb.join().unwrap();
    assert_eq!(a.list_peers().unwrap().len(), 1, "连接后应建立配对关系");
    assert!(!a.peer_sync_enabled(&dev_b), "新连接的设备默认未勾选同步");
    assert!(!has_inspection(&root_a, "fourstep-i1"), "连接阶段不能同步业务数据");

    // 第 3 步：勾选同步（两端都要勾选，勾选状态出现在状态接口里）
    a.set_peer_sync(&dev_b, true).unwrap();
    b.set_peer_sync(&dev_a, true).unwrap();
    let status = a.status_json();
    let row = status["computers"].as_array().unwrap().iter()
        .find(|c| c["device"] == dev_b).expect("已连接电脑应出现在列表");
    assert_eq!(row["sync"], true, "勾选状态应同步到界面");
    assert!(!has_inspection(&root_a, "fourstep-i1"), "仅勾选还未开启同步，不应传数据");

    // 第 4 步：开启同步（总开关 + 立即同步已勾选设备）
    let mut cfg = a.config.lock().unwrap().clone();
    cfg.enabled = true;
    a.apply_config(cfg).unwrap();
    assert!(a.sync_all_paired() >= 1);
    assert!(wait_until(Duration::from_secs(5), || has_inspection(&root_a, "fourstep-i1")),
        "开启同步后应收敛数据");

    // 取消勾选后不再同步
    a.set_peer_sync(&dev_b, false).unwrap();
    assert!(a.sync_with_peer(&dev_b).is_err(), "未勾选的设备不能发起同步");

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
    assert_eq!(status["discovered"][0]["paired"], false);
    assert!(svc.list_peers().unwrap().is_empty(), "发现不能自动配对");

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

#[test]
fn multiple_pending_pairings_do_not_overwrite_each_other() {
    let (a, root_a, _) = make_service("pair-a");
    let (b1, root_b1, port_b1) = make_service("pair-b1");
    let (b2, root_b2, port_b2) = make_service("pair-b2");
    let stop = Arc::new(AtomicBool::new(false));
    let ca = a.clone();
    let cb1 = b1.clone();
    let cb2 = b2.clone();
    let sa = stop.clone();
    let sb1 = stop.clone();
    let sb2 = stop.clone();
    let ta = std::thread::spawn(move || confirm_loop(ca, sa));
    let tb1 = std::thread::spawn(move || confirm_loop(cb1, sb1));
    let tb2 = std::thread::spawn(move || confirm_loop(cb2, sb2));
    let a1 = a.clone();
    let a2 = a.clone();
    let addr1 = format!("127.0.0.1:{port_b1}");
    let addr2 = format!("127.0.0.1:{port_b2}");
    let t1 = std::thread::spawn(move || a1.connect_peer(&addr1));
    let t2 = std::thread::spawn(move || a2.connect_peer(&addr2));
    let r1 = t1.join().unwrap();
    let r2 = t2.join().unwrap();
    assert!(r1.is_ok(), "并发连接 1 应成功: {:?}", r1.err());
    assert!(r2.is_ok(), "并发连接 2 应成功: {:?}", r2.err());
    stop.store(true, Ordering::SeqCst);
    ta.join().unwrap();
    tb1.join().unwrap();
    tb2.join().unwrap();
    assert_eq!(a.list_peers().unwrap().len(), 2, "并发连接两台设备应全部配对成功");
    assert!(a.pending_pairings_json().is_empty(), "确认后待配对槽位应清空");

    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b1);
    let _ = std::fs::remove_dir_all(&root_b2);
}
