//! 快照 bootstrap：空设备从对端拿库快照（合并 Op）与导入文件；篡改必须被拒。

use itm_store::{InspectionEntry, LedgerEdit, Store};
use itm_sync::identity::DeviceIdentity;
use itm_sync::protocol::{Message, PROTOCOL_VERSION, SnapshotFile};
use itm_sync::replica::{client_sync, serve_once};
use itm_sync::transport::Connection;
use std::net::TcpListener;
use std::path::Path;

fn tmp() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix("snapshot-")
        .tempdir_in(base)
        .unwrap()
}

#[test]
fn empty_device_receives_snapshot_and_import_files() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let a_dev = id_a.device_id();
    let b_dev = id_b.device_id();

    // A：有库、有导入文件
    let a_root = dir.path().join("a");
    std::fs::create_dir_all(a_root.join("import")).unwrap();
    std::fs::write(a_root.join("import/entities.ndjson"), "{\"a\":1}\n").unwrap();
    std::fs::write(a_root.join("import/photos.json"), "{\"files\":[]}").unwrap();
    let mut a = Store::open(&a_root.join("itm.db")).unwrap();
    a.enable_sync(Box::new(id_a.keys.clone())).unwrap();
    a.add_inspection(&InspectionEntry {
        id: "i1".into(),
        project: "P".into(),
        building: "B".into(),
        month: "2026-12".into(),
        date: "2026-12-20".into(),
        handling: "正常".into(),
    })
    .unwrap();
    a.save_ledger_edit(
        "fire:1",
        &LedgerEdit {
            remark: "备注".into(),
            repairer: "甲".into(),
            close_date: "".into(),
        },
    )
    .unwrap();

    // B：空库、空导入目录
    let b_root = dir.path().join("b");
    std::fs::create_dir_all(b_root.join("import")).unwrap();
    let mut b = Store::open(&b_root.join("itm.db")).unwrap();
    b.enable_sync(Box::new(id_b.keys.clone())).unwrap();
    assert_eq!(b.op_count().unwrap(), 0);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &id_a.keys, Some(b_dev)).unwrap();
        serve_once(&mut a, None, &mut conn).unwrap();
        a
    });

    let mut conn = Connection::connect(&addr, &id_b.keys, Some(a_dev)).unwrap();
    let import_dir = b_root.join("import");
    let _stats = client_sync(&mut b, &mut conn, Some(&import_dir)).unwrap();
    let a = server.join().unwrap();

    assert_eq!(b.op_count().unwrap(), 2);
    assert_eq!(b.heads().unwrap(), a.heads().unwrap());
    assert_eq!(
        b.all_inspections_extra().unwrap(),
        a.all_inspections_extra().unwrap()
    );
    assert_eq!(b.all_ledger_edits().unwrap(), a.all_ledger_edits().unwrap());
    assert_eq!(
        std::fs::read(b_root.join("import/entities.ndjson")).unwrap(),
        b"{\"a\":1}\n"
    );
    assert_eq!(
        std::fs::read(b_root.join("import/photos.json")).unwrap(),
        b"{\"files\":[]}"
    );
    // 快照流程不留下临时快照文件
    let leftovers: Vec<_> = std::fs::read_dir(b_root.join("tmp"))
        .map(|it| it.flatten().filter(|e| e.file_name().to_string_lossy().contains("snapshot")).collect())
        .unwrap_or_default();
    assert!(leftovers.is_empty(), "临时快照应清理");
}

#[test]
fn tampered_snapshot_is_rejected() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let a_dev = id_a.device_id();
    let b_dev = id_b.device_id();
    let b_root = dir.path().join("b");
    std::fs::create_dir_all(b_root.join("import")).unwrap();
    let mut b = Store::open(&b_root.join("itm.db")).unwrap();
    b.enable_sync(Box::new(id_b.keys.clone())).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let a_id = a_dev;
    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &id_a.keys, Some(b_dev)).unwrap();
        match conn.recv().unwrap() {
            Message::Hello { .. } => conn
                .send(&Message::Hello {
                    version: PROTOCOL_VERSION,
                    device: a_id,
                })
                .unwrap(),
            _ => panic!("expected hello"),
        }
        match conn.recv().unwrap() {
            Message::DeviceKeys { .. } => conn
                .send(&Message::DeviceKeys { keys: vec![] })
                .unwrap(),
            _ => panic!("expected device keys"),
        }
        match conn.recv().unwrap() {
            Message::SnapshotWant => {}
            _ => panic!("expected snapshot want"),
        }
        // 声称 10 字节、哈希全 0，实际数据是随便的 10 字节 → 客户端必须拒绝。
        conn.send(&Message::SnapshotMeta {
            db_size: 10,
            db_sha256: [0; 32],
            db_chunks: 1,
            files: vec![SnapshotFile {
                name: "entities.ndjson".into(),
                size: 5,
                sha256: [0; 32],
            }],
        })
        .unwrap();
        conn.send(&Message::SnapshotChunk {
            index: 0,
            data: vec![7u8; 10],
        })
        .unwrap();
        // 客户端应在此后断开
        let _ = conn.recv();
    });

    let mut conn = Connection::connect(&addr, &id_b.keys, Some(a_dev)).unwrap();
    let result = client_sync(&mut b, &mut conn, Some(&b_root.join("import")));
    drop(conn);
    assert!(result.is_err(), "篡改的快照必须被拒绝");
    assert!(b.all_inspections_extra().unwrap().is_empty());
    server.join().expect("server thread");
}

#[test]
fn large_import_file_is_chunked_and_transferred() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let a_dev = id_a.device_id();
    let b_dev = id_b.device_id();

    let a_root = dir.path().join("a");
    std::fs::create_dir_all(a_root.join("import")).unwrap();
    // 3 MB 超过单帧 2 MB 上限，必须分块发送。
    let big: Vec<u8> = (0..(3 * 1024 * 1024 + 17)).map(|i| (i % 251) as u8).collect();
    std::fs::write(a_root.join("import/big.ndjson"), &big).unwrap();
    std::fs::write(a_root.join("import/empty.json"), b"").unwrap();
    let mut a = Store::open(&a_root.join("itm.db")).unwrap();
    a.enable_sync(Box::new(id_a.keys.clone())).unwrap();
    a.add_inspection(&InspectionEntry {
        id: "i-big".into(),
        project: "P".into(),
        building: "B".into(),
        month: "2026-12".into(),
        date: "2026-12-20".into(),
        handling: "正常".into(),
    })
    .unwrap();

    let b_root = dir.path().join("b");
    std::fs::create_dir_all(b_root.join("import")).unwrap();
    let mut b = Store::open(&b_root.join("itm.db")).unwrap();
    b.enable_sync(Box::new(id_b.keys.clone())).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &id_a.keys, Some(b_dev)).unwrap();
        serve_once(&mut a, None, &mut conn).unwrap();
        a
    });
    let mut conn = Connection::connect(&addr, &id_b.keys, Some(a_dev)).unwrap();
    let _ = client_sync(&mut b, &mut conn, Some(&b_root.join("import"))).unwrap();
    let _ = server.join().unwrap();

    assert_eq!(std::fs::read(b_root.join("import/big.ndjson")).unwrap(), big);
    assert_eq!(std::fs::read(b_root.join("import/empty.json")).unwrap(), b"");
    assert_eq!(b.op_count().unwrap(), 1);
}

#[test]
fn snapshot_chunk_larger_than_declared_size_is_rejected() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let a_dev = id_a.device_id();
    let b_dev = id_b.device_id();
    let b_root = dir.path().join("b");
    std::fs::create_dir_all(b_root.join("import")).unwrap();
    let mut b = Store::open(&b_root.join("itm.db")).unwrap();
    b.enable_sync(Box::new(id_b.keys.clone())).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &id_a.keys, Some(b_dev)).unwrap();
        match conn.recv().unwrap() {
            Message::Hello { .. } => conn
                .send(&Message::Hello { version: PROTOCOL_VERSION, device: a_dev })
                .unwrap(),
            _ => panic!("expected hello"),
        }
        match conn.recv().unwrap() {
            Message::DeviceKeys { .. } => conn
                .send(&Message::DeviceKeys { keys: vec![] })
                .unwrap(),
            _ => panic!("expected device keys"),
        }
        match conn.recv().unwrap() {
            Message::SnapshotWant => {}
            _ => panic!("expected snapshot want"),
        }
        conn.send(&Message::SnapshotMeta {
            db_size: 10,
            db_sha256: [0; 32],
            db_chunks: 1,
            files: vec![],
        })
        .unwrap();
        conn.send(&Message::SnapshotChunk { index: 0, data: vec![7u8; 11] })
            .unwrap();
        let _ = conn.recv();
    });

    let mut conn = Connection::connect(&addr, &id_b.keys, Some(a_dev)).unwrap();
    let result = client_sync(&mut b, &mut conn, Some(&b_root.join("import")));
    drop(conn);
    assert!(result.is_err(), "超过声明大小的快照分块必须被拒绝");
    server.join().expect("server thread");
}

#[test]
fn snapshot_meta_with_extra_chunks_is_rejected() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let a_dev = id_a.device_id();
    let b_dev = id_b.device_id();
    let b_root = dir.path().join("b");
    std::fs::create_dir_all(b_root.join("import")).unwrap();
    let mut b = Store::open(&b_root.join("itm.db")).unwrap();
    b.enable_sync(Box::new(id_b.keys.clone())).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &id_a.keys, Some(b_dev)).unwrap();
        match conn.recv().unwrap() {
            Message::Hello { .. } => conn
                .send(&Message::Hello { version: PROTOCOL_VERSION, device: a_dev })
                .unwrap(),
            _ => panic!("expected hello"),
        }
        match conn.recv().unwrap() {
            Message::DeviceKeys { .. } => conn
                .send(&Message::DeviceKeys { keys: vec![] })
                .unwrap(),
            _ => panic!("expected device keys"),
        }
        match conn.recv().unwrap() {
            Message::SnapshotWant => {}
            _ => panic!("expected snapshot want"),
        }
        // 声称 1024 字节却要发 4096 块：元数据自相矛盾，必须立即拒绝。
        conn.send(&Message::SnapshotMeta {
            db_size: 1024,
            db_sha256: [0; 32],
            db_chunks: 4096,
            files: vec![],
        })
        .unwrap();
        let _ = conn.recv();
    });

    let mut conn = Connection::connect(&addr, &id_b.keys, Some(a_dev)).unwrap();
    let result = client_sync(&mut b, &mut conn, Some(&b_root.join("import")));
    drop(conn);
    assert!(result.is_err(), "分块数与大小不一致的快照元数据必须被拒绝");
    server.join().expect("server thread");
}

#[test]
fn snapshot_file_failure_leaves_empty_device_retryable() {
    use sha2::{Digest, Sha256};

    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let a_dev = id_a.device_id();
    let b_dev = id_b.device_id();

    let a_root = dir.path().join("a");
    std::fs::create_dir_all(a_root.join("import")).unwrap();
    std::fs::write(a_root.join("import/entities.ndjson"), "{\"a\":1}\n").unwrap();
    let mut a = Store::open(&a_root.join("itm.db")).unwrap();
    a.enable_sync(Box::new(id_a.keys.clone())).unwrap();
    a.add_inspection(&InspectionEntry {
        id: "i1".into(),
        project: "P".into(),
        building: "B".into(),
        month: "2026-12".into(),
        date: "2026-12-20".into(),
        handling: "正常".into(),
    })
    .unwrap();

    // 给假服务端准备一份真实合法的数据库快照。
    let snap_path = dir.path().join("fake-snapshot.db");
    a.backup_snapshot(&snap_path).unwrap();
    let db_bytes = std::fs::read(&snap_path).unwrap();
    let db_sha: [u8; 32] = Sha256::digest(&db_bytes).into();

    let b_root = dir.path().join("b");
    std::fs::create_dir_all(b_root.join("import")).unwrap();
    let mut b = Store::open(&b_root.join("itm.db")).unwrap();
    b.enable_sync(Box::new(id_b.keys.clone())).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let fake_keys = id_a.keys.clone();
    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &fake_keys, Some(b_dev)).unwrap();
        match conn.recv().unwrap() {
            Message::Hello { .. } => conn
                .send(&Message::Hello { version: PROTOCOL_VERSION, device: a_dev })
                .unwrap(),
            _ => panic!("expected hello"),
        }
        match conn.recv().unwrap() {
            Message::DeviceKeys { .. } => conn
                .send(&Message::DeviceKeys { keys: vec![] })
                .unwrap(),
            _ => panic!("expected device keys"),
        }
        match conn.recv().unwrap() {
            Message::SnapshotWant => {}
            _ => panic!("expected snapshot want"),
        }
        let first = b"{\"a\":1}\n".to_vec();
        let second = b"{\"files\":[]}".to_vec();
        conn.send(&Message::SnapshotMeta {
            db_size: db_bytes.len() as u64,
            db_sha256: db_sha,
            db_chunks: 1,
            files: vec![
                SnapshotFile {
                    name: "entities.ndjson".into(),
                    size: first.len() as u64,
                    sha256: Sha256::digest(&first).into(),
                },
                SnapshotFile {
                    name: "photos.json".into(),
                    size: second.len() as u64,
                    sha256: Sha256::digest(&second).into(),
                },
            ],
        })
        .unwrap();
        conn.send(&Message::SnapshotChunk { index: 0, data: db_bytes.clone() }).unwrap();
        conn.send(&Message::SnapshotFileData {
            name: "entities.ndjson".into(),
            chunk: 0,
            data: first,
        })
        .unwrap();
        // 第二个文件开始前断开，模拟传输中断。
    });

    let mut conn = Connection::connect(&addr, &id_b.keys, Some(a_dev)).unwrap();
    let import_dir = b_root.join("import");
    let result = client_sync(&mut b, &mut conn, Some(&import_dir));
    drop(conn);
    server.join().expect("server thread");
    assert!(result.is_err(), "传输中断必须报错");
    // 关键：Op 不能先合并、正式导入文件不能半套落盘，否则下次同步不再拉快照。
    assert_eq!(b.op_count().unwrap(), 0, "失败后本地仍是空库");
    assert!(!import_dir.join("entities.ndjson").exists());
    assert!(!import_dir.join("photos.json").exists());
    let leftovers: Vec<_> = std::fs::read_dir(&import_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".snap.tmp"))
        .collect();
    assert!(leftovers.is_empty(), "失败后应清理临时文件");

    // 重试：对真实服务端重新拉快照应成功并补齐基线与 Op。
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &id_a.keys, Some(b_dev)).unwrap();
        serve_once(&mut a, None, &mut conn).unwrap();
    });
    let mut conn = Connection::connect(&addr, &id_b.keys, Some(a_dev)).unwrap();
    client_sync(&mut b, &mut conn, Some(&import_dir)).unwrap();
    server.join().unwrap();
    assert_eq!(b.op_count().unwrap(), 1);
    assert_eq!(std::fs::read(import_dir.join("entities.ndjson")).unwrap(), b"{\"a\":1}\n");
}
