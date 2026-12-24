//! 同步硬化回归测试（新增文件，不改动原有测试）：
//! - BUG-021：非零 op_count 但无正式 entities.ndjson 的新设备仍能拉到导入基线，且本地 Op 不丢；
//! - BUG-019：TOFU 身份守卫在业务数据交换前拒绝（客户端侧与服务端侧双向）；sync_photos 关闭时不死锁。

use itm_store::{InspectionEntry, Store};
use itm_sync::blob::BlobStore;
use itm_sync::identity::DeviceIdentity;
use itm_sync::replica::{
    client_sync, client_sync_full_opts, serve_once, serve_once_with_progress_opts, PeerIdentityGuard,
    SyncProgress,
};
use itm_sync::transport::Connection;
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::AtomicBool;

fn tmp(prefix: &str) -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(base)
        .unwrap()
}

fn open_node(root: &Path, identity: &DeviceIdentity) -> Store {
    std::fs::create_dir_all(root).unwrap();
    let mut store = Store::open(&root.join("itm.db")).unwrap();
    store.enable_sync(Box::new(identity.keys.clone())).unwrap();
    store
}

fn insp(id: &str) -> InspectionEntry {
    InspectionEntry {
        id: id.into(),
        project: "P".into(),
        building: "B".into(),
        month: "2026-12".into(),
        date: "2026-12-20".into(),
        handling: "正常".into(),
    }
}

fn has_insp(store: &Store, id: &str) -> bool {
    store.all_inspections_extra().unwrap().iter().any(|e| e.id == id)
}

#[test]
fn nonzero_op_count_device_receives_baseline_files_and_keeps_local_ops() {
    let dir = tmp("bug021-");
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let a_dev = id_a.device_id();
    let b_dev = id_b.device_id();

    let a_root = dir.path().join("a");
    std::fs::create_dir_all(a_root.join("import")).unwrap();
    let baseline = b"{\"project\":\"baseline-from-a\"}\n{\"row\":2}\n";
    std::fs::write(a_root.join("import/entities.ndjson"), baseline).unwrap();
    std::fs::write(a_root.join("import/photos.json"), b"{\"files\":[\"p1\"]}").unwrap();
    let mut a = open_node(&a_root, &id_a);
    a.add_inspection(&insp("a-base-insp")).unwrap();

    // B：没有正式 entities.ndjson，但本地已录过巡检（op_count > 0），且残留同名 photos.json。
    let b_root = dir.path().join("b");
    std::fs::create_dir_all(b_root.join("import")).unwrap();
    std::fs::write(b_root.join("import/photos.json"), b"{\"stale\":true}").unwrap();
    let mut b = open_node(&b_root, &id_b);
    b.add_inspection(&insp("b-local-before-sync")).unwrap();
    assert!(b.op_count().unwrap() > 0, "B 本地必须先有非零 Op");
    assert!(!b_root.join("import/entities.ndjson").exists());

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let a_keys = id_a.keys.clone();
    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &a_keys, Some(b_dev)).unwrap();
        serve_once(&mut a, None, &mut conn).unwrap();
        a
    });
    let mut conn = Connection::connect(&addr, &id_b.keys, Some(a_dev)).unwrap();
    let import_dir = b_root.join("import");
    let stats = client_sync(&mut b, &mut conn, Some(&import_dir)).unwrap();
    let mut a = server.join().unwrap();

    assert!(stats.snapshot_merged > 0, "非零 op_count 的新设备应合并对端基线快照 Op");
    assert_eq!(std::fs::read(import_dir.join("entities.ndjson")).unwrap(), baseline);
    assert_eq!(
        std::fs::read(import_dir.join("photos.json")).unwrap(),
        b"{\"files\":[\"p1\"]}",
        "同名残留非基线文件应安全替换而不是报错卡死"
    );
    assert!(has_insp(&b, "b-local-before-sync"), "B 自己原先录的本地记录必须保留");
    assert!(has_insp(&b, "a-base-insp"), "B 应拿到 A 的基线记录");
    assert!(has_insp(&a, "b-local-before-sync"), "B 的本地新记录也应通过常规 Op 推给 A");

    // 基线已落位后再次同步：不应重复拉快照。
    let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr2 = listener2.local_addr().unwrap().to_string();
    let a_keys2 = id_a.keys.clone();
    let b_dev2 = *b.device_id().as_bytes();
    let server2 = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener2, &a_keys2, Some(b_dev2)).unwrap();
        serve_once(&mut a, None, &mut conn).unwrap();
    });
    let mut conn2 = Connection::connect(&addr2, &id_b.keys, Some(a_dev)).unwrap();
    let stats2 = client_sync(&mut b, &mut conn2, Some(&import_dir)).unwrap();
    server2.join().unwrap();
    assert_eq!(stats2.snapshot_merged, 0, "已有 entities.ndjson 后再次同步不应重复拉快照");
}

#[test]
fn existing_baseline_is_not_refetched_even_with_local_ops() {
    let dir = tmp("bug021-skip-");
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let a_dev = id_a.device_id();
    let b_dev = id_b.device_id();

    let a_root = dir.path().join("a");
    std::fs::create_dir_all(a_root.join("import")).unwrap();
    std::fs::write(a_root.join("import/entities.ndjson"), b"{\"a\":1}\n").unwrap();
    let mut a = open_node(&a_root, &id_a);
    a.add_inspection(&insp("a-1")).unwrap();

    let b_root = dir.path().join("b");
    std::fs::create_dir_all(b_root.join("import")).unwrap();
    // B 已有自己的正式基线文件，即使 op_count == 0 也不拉快照。
    std::fs::write(b_root.join("import/entities.ndjson"), b"{\"b-own\":true}\n").unwrap();
    let mut b = open_node(&b_root, &id_b);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &id_a.keys, Some(b_dev)).unwrap();
        serve_once(&mut a, None, &mut conn).unwrap();
    });
    let mut conn = Connection::connect(&addr, &id_b.keys, Some(a_dev)).unwrap();
    let stats = client_sync(&mut b, &mut conn, Some(&b_root.join("import"))).unwrap();
    server.join().unwrap();
    assert_eq!(stats.snapshot_merged, 0, "已有 entities.ndjson 时不得重复拉快照");
    assert_eq!(
        std::fs::read(b_root.join("import/entities.ndjson")).unwrap(),
        b"{\"b-own\":true}\n"
    );
}

#[test]
fn server_guard_rejects_tofu_before_any_business_exchange() {
    let dir = tmp("bug019-sguard-");
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let a_dev = id_a.device_id();
    let b_dev = id_b.device_id();

    let a_root = dir.path().join("a");
    std::fs::create_dir_all(a_root.join("import")).unwrap();
    let mut a = open_node(&a_root, &id_a);
    a.add_inspection(&insp("a-private")).unwrap();

    let b_root = dir.path().join("b");
    std::fs::create_dir_all(b_root.join("import")).unwrap();
    std::fs::write(b_root.join("import/entities.ndjson"), b"{\"secret\":true}\n").unwrap();
    let mut b = open_node(&b_root, &id_b);
    b.add_inspection(&insp("b-private")).unwrap();

    let blobs_a = BlobStore::new(&a_root.join("blobs")).unwrap();
    let blobs_b = BlobStore::new(&b_root.join("blobs")).unwrap();

    let id_a_pub = id_a.keys.ed25519_public;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &id_b.keys, Some(a_dev)).unwrap();
        let expected_client_pk = id_a_pub;
        let server_guard = |peer_name: &str, pubkey: &[u8; 32]| -> Result<(), String> {
            assert_eq!(peer_name, "A-Computer", "服务端应在 HelloInfo 拿到真实对端电脑名");
            assert_eq!(pubkey, &expected_client_pk, "服务端 guard 应拿到客户端真实 Ed25519 公钥");
            Err("安全拒绝：电脑身份密钥与绑定不一致".to_string())
        };
        let r = serve_once_with_progress_opts(
            &mut b,
            Some(&blobs_b),
            &mut conn,
            7837,
            "B-Computer",
            None,
            None,
            true,
            Some(&server_guard as &PeerIdentityGuard<'_>),
        );
        (r, b)
    });

    let mut conn = Connection::connect(&addr, &id_a.keys, Some(b_dev)).unwrap();
    let client_guard = |_n: &str, _p: &[u8; 32]| -> Result<(), String> { Ok(()) };
    let mut cb = |_p: &SyncProgress| {};
    let client_err = client_sync_full_opts(
        &mut a,
        &mut conn,
        Some(&a_root.join("import")),
        &a_root.join("photos"),
        &blobs_a,
        0,
        "A-Computer",
        None,
        &mut cb,
        true,
        Some(&client_guard as &PeerIdentityGuard<'_>),
    )
    .unwrap_err();
    drop(conn);
    let (server_res, b) = server.join().unwrap();
    let server_err = server_res.unwrap_err();

    assert!(client_err.contains("安全拒绝"), "客户端应透传服务端拒绝原因：{client_err}");
    assert!(server_err.contains("安全拒绝"), "{server_err}");
    assert!(!has_insp(&a, "b-private"), "被拒客户端不得拉走服务端任何 Op");
    assert!(!has_insp(&b, "a-private"), "被拒客户端不得推入任何 Op 到服务端");
    assert!(
        !a_root.join("import/entities.ndjson").exists(),
        "被拒绝的会话不得拉取/落盘对端基线快照"
    );
}

#[test]
fn client_guard_rejects_server_helloinfo_before_snapshot_or_heads() {
    let dir = tmp("bug019-cguard-");
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let a_dev = id_a.device_id();
    let b_dev = id_b.device_id();

    let a_root = dir.path().join("a");
    std::fs::create_dir_all(a_root.join("import")).unwrap();
    let mut a = open_node(&a_root, &id_a);
    a.add_inspection(&insp("a-local")).unwrap();

    let b_root = dir.path().join("b");
    std::fs::create_dir_all(b_root.join("import")).unwrap();
    std::fs::write(b_root.join("import/entities.ndjson"), b"{\"baseline\":1}\n").unwrap();
    let mut b = open_node(&b_root, &id_b);
    b.add_inspection(&insp("b-baseline-op")).unwrap();

    let blobs_a = BlobStore::new(&a_root.join("blobs")).unwrap();
    let blobs_b = BlobStore::new(&b_root.join("blobs")).unwrap();

    let server_pubkey = id_b.keys.ed25519_public;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &id_b.keys, Some(a_dev)).unwrap();
        // 服务端不带 guard（旧式对端），正常回 HelloInfo，随后收到客户端 Error。
        let r = serve_once_with_progress_opts(
            &mut b, Some(&blobs_b), &mut conn, 7837, "WrongPC", None, None, true, None,
        );
        (r, b)
    });

    let mut conn = Connection::connect(&addr, &id_a.keys, Some(b_dev)).unwrap();
    let client_guard = |peer_name: &str, pubkey: &[u8; 32]| -> Result<(), String> {
        assert_eq!(peer_name, "WrongPC", "客户端守卫拿到的是对端 HelloInfo 自报名");
        assert_eq!(pubkey, &server_pubkey, "守卫拿到的是 Noise 验证后的对端公钥");
        Err("安全拒绝：对端电脑名与绑定密钥不符".to_string())
    };
    let mut cb = |_p: &SyncProgress| {};
    let client_err = client_sync_full_opts(
        &mut a,
        &mut conn,
        Some(&a_root.join("import")),
        &a_root.join("photos"),
        &blobs_a,
        0,
        "A-PC",
        None,
        &mut cb,
        true,
        Some(&client_guard as &PeerIdentityGuard<'_>),
    )
    .unwrap_err();
    drop(conn);
    let (server_res, b) = server.join().unwrap();
    let server_err = server_res.unwrap_err();

    assert_eq!(client_err, "安全拒绝：对端电脑名与绑定密钥不符");
    assert!(server_err.contains("安全拒绝"), "服务端应收到客户端发来的 Error 原因：{server_err}");
    assert!(b.op_count().unwrap() > 0 && !has_insp(&b, "a-local"));
    assert!(!has_insp(&a, "b-baseline-op"));
    assert!(!a_root.join("import/entities.ndjson").exists(), "客户端守卫拒绝在拉基线之前生效");
}

#[test]
fn server_guard_still_runs_if_client_omits_helloinfo() {
    // 客户端走老式 client_sync（不发 HelloInfo），服务端 guard 在首个业务消息 Heads 前兜底执行。
    let dir = tmp("bug019-fallback-");
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let a_dev = id_a.device_id();
    let b_dev = id_b.device_id();
    let mut a = open_node(&dir.path().join("a"), &id_a);
    let mut b = open_node(&dir.path().join("b"), &id_b);
    a.add_inspection(&insp("a-x")).unwrap();
    b.add_inspection(&insp("b-x")).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &id_b.keys, Some(a_dev)).unwrap();
        let g = |_name: &str, _pk: &[u8; 32]| -> Result<(), String> {
            Err("安全拒绝：未发送 HelloInfo 也不允许绕过身份核验".to_string())
        };
        let r = serve_once_with_progress_opts(&mut b, None, &mut conn, 0, "B", None, None, true, Some(&g));
        (r, b)
    });
    let mut conn = Connection::connect(&addr, &id_a.keys, Some(b_dev)).unwrap();
    let err = client_sync(&mut a, &mut conn, None).unwrap_err();
    drop(conn);
    let (server_res, b) = server.join().unwrap();
    let server_err = server_res.unwrap_err();
    assert!(err.contains("安全拒绝"), "{err}");
    assert!(server_err.contains("安全拒绝"), "{server_err}");
    assert!(!has_insp(&a, "b-x") && !has_insp(&b, "a-x"));
}

#[test]
fn include_photos_flag_matrix_never_deadlocks_and_respects_switch() {
    for (client_photos, server_photos) in [(false, false), (false, true), (true, false), (true, true)] {
        let dir = tmp("bug040-matrix-");
        let id_a = DeviceIdentity::generate().unwrap();
        let id_b = DeviceIdentity::generate().unwrap();
        let a_dev = id_a.device_id();
        let b_dev = id_b.device_id();

        let a_root = dir.path().join("a");
        let b_root = dir.path().join("b");
        let photos_a = a_root.join("photos");
        let photos_b = b_root.join("photos");
        std::fs::create_dir_all(photos_a.join("P/1号楼")).unwrap();
        std::fs::create_dir_all(photos_b.join("P/1号楼")).unwrap();
        std::fs::write(photos_a.join("P/1号楼/a.jpg"), b"photo-from-a").unwrap();
        std::fs::write(photos_b.join("P/1号楼/b.jpg"), b"photo-from-b").unwrap();

        let mut a = open_node(&a_root, &id_a);
        let mut b = open_node(&b_root, &id_b);
        a.add_inspection(&insp(&format!("a-{client_photos}-{server_photos}"))).unwrap();
        b.add_inspection(&insp(&format!("b-{client_photos}-{server_photos}"))).unwrap();
        let blobs_a = BlobStore::new(&a_root.join("blobs")).unwrap();
        let blobs_b = BlobStore::new(&b_root.join("blobs")).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let a_id_for_srv = a_dev;
        let server = std::thread::spawn(move || {
            let mut conn = Connection::accept(&listener, &id_b.keys, Some(a_id_for_srv)).unwrap();
            serve_once_with_progress_opts(
                &mut b,
                Some(&blobs_b),
                &mut conn,
                7837,
                "B",
                None,
                None,
                server_photos,
                None,
            )
            .map(|st| (st, b))
        });

        let mut conn = Connection::connect(&addr, &id_a.keys, Some(b_dev)).unwrap();
        let mut cb = |_p: &SyncProgress| {};
        let cancel = AtomicBool::new(false);
        let client_res = client_sync_full_opts(
            &mut a,
            &mut conn,
            None,
            &photos_a,
            &blobs_a,
            7837,
            "A",
            Some(&cancel),
            &mut cb,
            client_photos,
            None,
        );
        drop(conn);
        let server_res = server.join().unwrap();
        let stats_a = client_res.unwrap_or_else(|e| {
            panic!("客户端在 ({client_photos}, {server_photos}) 失败：{e}")
        });
        let (stats_b, b) = server_res.unwrap_or_else(|e| {
            panic!("服务端在 ({client_photos}, {server_photos}) 失败：{e}")
        });

        let a_id = format!("a-{client_photos}-{server_photos}");
        let b_id = format!("b-{client_photos}-{server_photos}");
        assert!(has_insp(&b, &a_id), "Op 同步不受照片开关影响（服务端应收到 A 的记录）");
        assert!(has_insp(&a, &b_id), "Op 同步不受照片开关影响（客户端应收到 B 的记录）");

        if client_photos && server_photos {
            assert_eq!(stats_a.photos_pulled, 1);
            assert_eq!(stats_b.photos_pulled, 1);
            assert!(photos_a.join("P/1号楼/b.jpg").is_file());
            assert!(photos_b.join("P/1号楼/a.jpg").is_file());
        } else {
            assert_eq!(stats_a.photos_pulled, 0, "任一端关闭照片同步时不应拉取照片");
            assert_eq!(stats_b.photos_pulled, 0);
            assert!(!photos_a.join("P/1号楼/b.jpg").exists(), "关闭照片时不应把 B 照片同步到 A");
            assert!(!photos_b.join("P/1号楼/a.jpg").exists(), "关闭照片时不应把 A 照片同步到 B");
        }
    }
}
