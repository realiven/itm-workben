//! 三方对等中继：A 与 B 直接同步后，B 可把 A 的已签名操作转发给 C。

use itm_store::{InspectionEntry, Store};
use itm_sync::identity::DeviceIdentity;
use itm_sync::protocol::{Message, PROTOCOL_VERSION};
use itm_sync::replica::{client_sync, serve_once};
use itm_sync::transport::Connection;
use std::net::TcpListener;
use std::path::Path;

fn tmp() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix("relay-")
        .tempdir_in(base)
        .unwrap()
}

fn open_node(dir: &Path, name: &str, identity: &DeviceIdentity) -> Store {
    let mut store = Store::open(&dir.join(name)).unwrap();
    store.enable_sync(Box::new(identity.keys.clone())).unwrap();
    store
}

fn inspection(id: &str) -> InspectionEntry {
    InspectionEntry {
        id: id.into(),
        project: "项目".into(),
        building: "图书馆".into(),
        month: "2026-12".into(),
        date: "2026-12-20".into(),
        handling: "正常".into(),
    }
}

/// 客户端 store 留在调用线程；服务端 store 移入线程并在结束后返回。
fn sync_pair(
    client_store: &mut Store,
    client_id: &DeviceIdentity,
    server_store: Store,
    server_id: &DeviceIdentity,
    server_expected: [u8; 16],
) -> (Store, usize) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server_keys = server_id.keys.clone();
    let server_id_bytes = server_id.device_id();
    let handle = std::thread::spawn(move || {
        let mut server_store = server_store;
        let mut conn = Connection::accept(&listener, &server_keys, Some(server_expected)).unwrap();
        serve_once(&mut server_store, None, &mut conn).unwrap();
        server_store
    });
    let mut conn = Connection::connect(&addr, &client_id.keys, Some(server_id_bytes)).unwrap();
    let stats = client_sync(client_store, &mut conn, None).unwrap();
    let server_store = handle.join().unwrap();
    (server_store, stats.pulled + stats.pushed)
}

#[test]
fn relay_forwards_signed_ops_from_third_device() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let id_c = DeviceIdentity::generate().unwrap();
    let mut a = open_node(dir.path(), "a.db", &id_a);
    let b = open_node(dir.path(), "b.db", &id_b);
    let mut c = open_node(dir.path(), "c.db", &id_c);

    a.add_inspection(&inspection("relay-i1")).unwrap();

    // A -> B：B 拿到 A 的巡检操作与 A 的公钥。
    let b = sync_pair(&mut a, &id_a, b, &id_b, id_a.device_id()).0;
    assert_eq!(b.all_inspections_extra().unwrap().len(), 1);
    let a_pub = id_a.keys.ed25519_public;
    assert!(b
        .device_keys()
        .unwrap()
        .iter()
        .any(|(d, k)| *d == id_a.device_id() && *k == a_pub));
    drop(b);
    let b = open_node(dir.path(), "b.db", &id_b);

    // C <- B：C 本不认识 A，但通过 B 交换到 A 的公钥并校验 A 的已签名操作。
    let b = sync_pair(&mut c, &id_c, b, &id_b, id_c.device_id()).0;
    assert_eq!(c.all_inspections_extra().unwrap().len(), 1);
    assert_eq!(c.all_inspections_extra().unwrap()[0].id, "relay-i1");
    assert!(c
        .device_keys()
        .unwrap()
        .iter()
        .any(|(d, k)| *d == id_a.device_id() && *k == a_pub));
    assert_eq!(c.heads().unwrap(), b.heads().unwrap());
}

#[test]
fn relay_rejects_forged_device_key() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let id_c = DeviceIdentity::generate().unwrap();
    let mut a = open_node(dir.path(), "a.db", &id_a);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let b_keys = id_b.keys.clone();
    let a_dev = id_a.device_id();
    let b_dev = id_b.device_id();
    let forged_pub = id_c.keys.ed25519_public;
    let fake_server = std::thread::spawn(move || {
        let Ok(mut conn) = Connection::accept(&listener, &b_keys, Some(a_dev)) else {
            return;
        };
        match conn.recv().unwrap() {
            Message::Hello { .. } => conn
                .send(&Message::Hello { version: PROTOCOL_VERSION, device: b_dev })
                .unwrap(),
            _ => panic!("expected hello"),
        }
        match conn.recv().unwrap() {
            Message::DeviceKeys { .. } => conn
                .send(&Message::DeviceKeys {
                    keys: vec![([7u8; 16], forged_pub)],
                })
                .unwrap(),
            _ => panic!("expected device keys"),
        }
        let _ = conn.recv();
    });

    let mut conn = Connection::connect(&addr, &id_a.keys, Some(b_dev)).unwrap();
    conn.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    let err = client_sync(&mut a, &mut conn, None).unwrap_err();
    drop(conn);
    fake_server.join().unwrap();
    assert!(
        err.contains("设备公钥与设备 ID 不一致"),
        "自称第三方的公钥必须与设备 ID 自洽：{err}"
    );
}

#[test]
fn cached_device_key_conflict_is_rejected() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let id_d = DeviceIdentity::generate().unwrap();
    let mut a = open_node(dir.path(), "a.db", &id_a);
    // 模拟库里已经存了一条错配记录（device_id 与公钥不对应，例如旧版本/损坏的数据库）。
    // 正常写入路径下 device_id = hash(公钥)，二者不可能错配；这里直接构造脏数据来覆盖防御分支。
    a.upsert_device_key(&id_d.device_id(), &id_a.keys.ed25519_public)
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let b_keys = id_b.keys.clone();
    let a_dev = id_a.device_id();
    let b_dev = id_b.device_id();
    // 对端提供的是 D 的正确公钥（与 D 的 device_id 自洽），但和库里那条错配记录不一致。
    let conflicting_pub = id_d.keys.ed25519_public;
    let d_dev = id_d.device_id();
    let fake_server = std::thread::spawn(move || {
        let Ok(mut conn) = Connection::accept(&listener, &b_keys, Some(a_dev)) else {
            return;
        };
        match conn.recv().unwrap() {
            Message::Hello { .. } => conn
                .send(&Message::Hello { version: PROTOCOL_VERSION, device: b_dev })
                .unwrap(),
            _ => panic!("expected hello"),
        }
        match conn.recv().unwrap() {
            Message::DeviceKeys { .. } => conn
                .send(&Message::DeviceKeys {
                    keys: vec![(d_dev, conflicting_pub)],
                })
                .unwrap(),
            _ => panic!("expected device keys"),
        }
        let _ = conn.recv();
    });

    let mut conn = Connection::connect(&addr, &id_a.keys, Some(b_dev)).unwrap();
    conn.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    let err = client_sync(&mut a, &mut conn, None).unwrap_err();
    drop(conn);
    fake_server.join().unwrap();
    assert!(
        err.contains("已记录公钥不一致"),
        "同一 device_id 换公钥必须拒绝：{err}"
    );
    // 库里那条旧记录不能被静默覆盖。
    assert!(a
        .device_keys()
        .unwrap()
        .iter()
        .any(|(d, k)| *d == d_dev && *k == id_a.keys.ed25519_public));
}
