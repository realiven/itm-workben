//! 端到端同步：两台「设备」各自一个 SQLite 库，通过真实 TCP + Noise XX 收敛。

use itm_store::{InspectionEntry, LedgerEdit, Store, TenantVisitEntry};
use itm_sync::identity::DeviceIdentity;
use itm_sync::replica::{client_sync, serve_once, verify_op};
use itm_sync::transport::Connection;
use std::net::TcpListener;
use std::path::Path;

fn tmp() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix("two-nodes-")
        .tempdir_in(base)
        .unwrap()
}

fn open_node(dir: &Path, name: &str, identity: &DeviceIdentity) -> Store {
    let mut store = Store::open(&dir.join(name)).unwrap();
    store
        .enable_sync(Box::new(identity.keys.clone()))
        .unwrap();
    store
}

fn inspection(id: &str) -> InspectionEntry {
    InspectionEntry {
        id: id.into(),
        project: "亳州学院".into(),
        building: "图书馆".into(),
        month: "2026-12".into(),
        date: "2026-12-20".into(),
        handling: "正常".into(),
    }
}

fn visit(id: &str) -> TenantVisitEntry {
    TenantVisitEntry {
        id: id.into(),
        project: "亳州学院".into(),
        tenant: "一号食堂".into(),
        month: "2026-12".into(),
        date: "2026-12-21".into(),
        status: "正常".into(),
        advice: "保持".into(),
    }
}

fn edit(remark: &str) -> LedgerEdit {
    LedgerEdit {
        remark: remark.into(),
        repairer: "维保员".into(),
        close_date: "2026-12-22".into(),
    }
}

#[test]
fn two_nodes_converge_over_noise() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();

    let mut a = open_node(dir.path(), "a.db", &id_a);
    let mut b = open_node(dir.path(), "b.db", &id_b);

    a.add_inspection(&inspection("i1")).unwrap();
    a.save_ledger_edit("fire:1", &edit("A 的备注")).unwrap();
    b.add_tenant_visit(&visit("v1")).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let b_keys = id_b.keys.clone();
    let a_id = id_a.device_id();

    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &b_keys, Some(a_id)).unwrap();
        let code = conn.pairing_code.clone();
        let peer = conn.peer;
        serve_once(&mut b, None, &mut conn).unwrap();
        (code, peer, b)
    });

    let mut conn = Connection::connect(&addr, &id_a.keys, Some(id_b.device_id())).unwrap();
    let client_code = conn.pairing_code.clone();
    let stats = client_sync(&mut a, &mut conn, None).unwrap();
    let (server_code, peer_on_b, b) = server.join().unwrap();

    // SAS 双端一致；对端身份正确。
    assert_eq!(client_code, server_code);
    assert_eq!(peer_on_b.device_id, id_a.device_id());
    assert_eq!(conn.peer.device_id, id_b.device_id());

    // 拉到了对端的走访，推送了本机的巡检与台账覆盖。
    assert_eq!(stats.pulled, 1);
    assert_eq!(stats.pushed, 2);

    // 两端操作日志与投影完全一致。
    assert_eq!(a.heads().unwrap(), b.heads().unwrap());
    assert_eq!(a.op_count().unwrap(), b.op_count().unwrap());
    assert_eq!(
        a.all_inspections_extra().unwrap(),
        b.all_inspections_extra().unwrap()
    );
    assert_eq!(
        a.all_tenant_visits_extra().unwrap(),
        b.all_tenant_visits_extra().unwrap()
    );
    assert_eq!(a.all_ledger_edits().unwrap(), b.all_ledger_edits().unwrap());
    assert_eq!(a.all_inspections_extra().unwrap().len(), 1);
    assert_eq!(a.all_tenant_visits_extra().unwrap().len(), 1);
}

#[test]
fn wrong_expected_identity_is_refused() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let mut a = open_node(dir.path(), "a.db", &id_a);
    let mut b = open_node(dir.path(), "b.db", &id_b);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let b_keys = id_b.keys.clone();
    let a_dev = id_a.device_id();
    let b_dev = id_b.device_id();

    // 服务端只信任一个不存在的设备 ID，必须在握手完成后拒绝。
    let server = std::thread::spawn(move || -> Result<(), String> {
        let mut conn = Connection::accept(&listener, &b_keys, Some([9u8; 16]))?;
        let _ = serve_once(&mut b, None, &mut conn);
        Ok(())
    });

    let mut conn = Connection::connect(&addr, &id_a.keys, Some(b_dev)).unwrap();
    conn.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    // 服务端在握手末端校验 expected 后断开；客户端随后在业务阶段必须失败。
    let client_result = client_sync(&mut a, &mut conn, None);
    drop(conn);
    let server_result = server.join().unwrap();
    let server_err = server_result.expect_err("服务端必须拒绝未配对身份");
    assert!(server_err.contains("身份"), "服务端错误应说明身份不符：{server_err}");
    assert!(client_result.is_err(), "客户端不能在未配对身份下完成同步");
    let _ = a_dev;
}

#[test]
fn client_refuses_wrong_server_identity() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let mut a = open_node(dir.path(), "a.db", &id_a);
    let mut b = open_node(dir.path(), "b.db", &id_b);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let b_keys = id_b.keys.clone();
    let a_dev = id_a.device_id();

    // 服务端身份正常；客户端却期待一个错误的设备 ID（例如地址被抢占/中间人）。
    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &b_keys, Some(a_dev)).unwrap();
        let _ = serve_once(&mut b, None, &mut conn);
    });

    // 客户端身份校验在握手阶段：connect 就必须失败，绝不能进入业务报文阶段。
    let client_err = match Connection::connect(&addr, &id_a.keys, Some([9u8; 16])) {
        Ok(_) => panic!("客户端必须拒绝非预期对端身份"),
        Err(e) => e,
    };
    let _ = server.join();
    assert!(
        client_err.contains("身份"),
        "客户端错误应说明对端身份不符：{client_err}"
    );
    // 被拒绝后不能留下任何来自对端的数据。
    assert!(a.all_inspections_extra().unwrap().is_empty());
}

#[test]
fn forged_op_signature_is_rejected() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let mut a = open_node(dir.path(), "a.db", &id_a);
    a.add_inspection(&inspection("i1")).unwrap();
    let op = a.ops_after(a.device_id(), 0, 10).unwrap().remove(0);

    // 正常签名可以通过 a 的公钥校验。
    let peer_a = itm_sync::noise::PeerAuth {
        ed25519_public: id_a.keys.ed25519_public,
        x25519_public: id_a.keys.x25519_public,
        device_id: id_a.device_id(),
        version: 1,
    };
    assert!(verify_op(&op, &peer_a).is_ok());

    // 篡改字段但保留旧签名 → 必须失败。
    let mut forged = op.clone();
    forged
        .fields
        .insert("handling".into(), itm_core::Value::text("被篡改"));
    assert!(verify_op(&forged, &peer_a).is_err());

    // 换成另一台设备的公钥 → 也必须失败。
    let peer_b = itm_sync::noise::PeerAuth {
        ed25519_public: id_b.keys.ed25519_public,
        x25519_public: id_b.keys.x25519_public,
        device_id: id_b.device_id(),
        version: 1,
    };
    assert!(verify_op(&op, &peer_b).is_err());
}

#[test]
fn connect_to_closed_port_fails() {
    let id = DeviceIdentity::generate().unwrap();
    // 绑定后立即释放，得到一个几乎肯定没人监听的端口。
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    drop(listener);
    let result = Connection::connect(&addr, &id.keys, None);
    assert!(result.is_err(), "断网/无监听时必须明确报错，不能挂起");
}

#[test]
fn forked_op_chain_is_rejected_instead_of_silently_skipped() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();

    let mut a = open_node(dir.path(), "a.db", &id_a);
    let mut b = open_node(dir.path(), "b.db", &id_b);
    a.save_ledger_edit("fire:1", &edit("原始历史")).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let b_keys = id_b.keys.clone();
    let a_id = id_a.device_id();
    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &b_keys, Some(a_id)).unwrap();
        let _ = serve_once(&mut b, None, &mut conn);
        b
    });
    let mut conn = Connection::connect(&addr, &id_a.keys, Some(id_b.device_id())).unwrap();
    client_sync(&mut a, &mut conn, None).unwrap();
    drop(conn);
    let mut b = server.join().unwrap();
    assert_eq!(a.heads().unwrap(), b.heads().unwrap());

    // 模拟 A 恢复旧备份后重新写了一条不同的 seq=1 操作：同一设备、同序号、不同哈希。
    let mut forked = open_node(dir.path(), "a-fork.db", &id_a);
    forked.save_ledger_edit("fire:2", &edit("分叉历史")).unwrap();
    assert_eq!(forked.heads().unwrap()[0].seq, 1);

    let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr2 = listener2.local_addr().unwrap().to_string();
    let b_keys2 = id_b.keys.clone();
    let server2 = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener2, &b_keys2, Some(a_id)).unwrap();
        let res = serve_once(&mut b, None, &mut conn);
        (b, res)
    });
    let mut conn2 = Connection::connect(&addr2, &id_a.keys, Some(id_b.device_id())).unwrap();
    let result = client_sync(&mut forked, &mut conn2, None);
    drop(conn2);
    let (b, _server_res) = server2.join().unwrap();
    let err = result.expect_err("同序号不同哈希必须报错而不是静默跳过");
    assert!(err.contains("分叉"), "错误信息应明确提示分叉：{err}");
    // B 的链没有被分叉操作覆盖。
    assert_eq!(b.heads().unwrap()[0].seq, 1);
    let edits = b.all_ledger_edits().unwrap();
    assert_eq!(edits.get("fire:1").unwrap().remark, "原始历史");
}


/// 服务端拒绝会话时，客户端应收到明确的 Message::Error，而不是「连接中断」。
#[test]
fn server_rejection_reason_is_sent_back_to_client() {
    use itm_sync::protocol::Message;

    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let expected_b = id_b.device_id();
    let b_keys = id_b.keys.clone();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = std::thread::spawn(move || {
        let mut b = open_node(dir.path(), "b.db", &id_b);
        let mut conn = Connection::accept(&listener, &b_keys, None).unwrap();
        let _ = serve_once(&mut b, None, &mut conn);
    });

    let mut conn = Connection::connect(&addr, &id_a.keys, Some(expected_b)).unwrap();
    // 握手完成后，代替 client_sync 发一个版本错误的 Hello。
    conn.send(&Message::Hello {
        version: 999,
        device: id_a.device_id(),
    })
    .unwrap();
    let got = conn.recv();
    drop(conn);
    let _ = server.join();
    match got {
        Ok(Message::Error { text, .. }) => {
            assert!(text.contains("版本") || text.contains("不一致"), "{text}");
        }
        other => panic!("应收到服务端回传的明确错误，实际：{other:?}"),
    }
}
