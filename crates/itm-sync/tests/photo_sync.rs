//! 照片原图同步：清单交换 + 分块传输 + 同名不同内容不覆盖。

use itm_sync::blob::BlobStore;
use itm_sync::identity::DeviceIdentity;
use itm_sync::replica::{client_sync_with_photos, serve_once};
use itm_sync::transport::Connection;
use itm_store::Store;
use std::net::TcpListener;
use std::path::Path;

fn tmp() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix("photo-sync-")
        .tempdir_in(base)
        .unwrap()
}

fn open_node(root: &Path, identity: &DeviceIdentity) -> Store {
    std::fs::create_dir_all(root).unwrap();
    let mut store = Store::open(&root.join("itm.db")).unwrap();
    store
        .enable_sync(Box::new(identity.keys.clone()))
        .unwrap();
    store
}

#[test]
fn photos_transfer_both_directions_without_overwriting_local_files() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let root_a = dir.path().join("a");
    let root_b = dir.path().join("b");
    let photos_a = root_a.join("photos");
    let photos_b = root_b.join("photos");

    // 服务端：一张跨 3 个分块的大照片 + 同名冲突照片。
    let server_big: Vec<u8> = (0..(itm_sync::blob::CHUNK_SIZE * 2 + 17))
        .map(|i| (i % 251) as u8)
        .collect();
    let path_big = photos_b.join("项目/2026-12/1号楼/大图.jpg");
    std::fs::create_dir_all(path_big.parent().unwrap()).unwrap();
    std::fs::write(&path_big, &server_big).unwrap();
    let path_same_b = photos_b.join("项目/2026-12/1号楼/同名.jpg");
    std::fs::write(&path_same_b, b"server-original").unwrap();

    // 客户端：一张普通照片 + 同名冲突照片。
    let path_client = photos_a.join("项目/2026-12/2号楼/客户端.png");
    std::fs::create_dir_all(path_client.parent().unwrap()).unwrap();
    std::fs::write(&path_client, b"client-photo-bytes").unwrap();
    let path_same_a = photos_a.join("项目/2026-12/1号楼/同名.jpg");
    std::fs::create_dir_all(path_same_a.parent().unwrap()).unwrap();
    std::fs::write(&path_same_a, b"client-different").unwrap();

    let blobs_a = BlobStore::new(&root_a.join("blobs")).unwrap();
    let blobs_b = BlobStore::new(&root_b.join("blobs")).unwrap();

    let mut a = open_node(&root_a, &id_a);
    let mut b = open_node(&root_b, &id_b);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let b_keys = id_b.keys.clone();
    let a_id = id_a.device_id();
    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &b_keys, Some(a_id)).unwrap();
        let stats = serve_once(&mut b, Some(&blobs_b), &mut conn).unwrap();
        (stats, b)
    });

    let mut conn = Connection::connect(&addr, &id_a.keys, Some(id_b.device_id())).unwrap();
    let stats = client_sync_with_photos(&mut a, &mut conn, None, &photos_a, &blobs_a).unwrap();
    let (server_stats, _b) = server.join().unwrap();

    // 客户端拿到服务端的大图与同名原图另存的副本。
    assert_eq!(stats.photos_pulled, 2, "客户端应拉取大图 + 同名副本");
    assert_eq!(
        std::fs::read(photos_a.join("项目/2026-12/1号楼/大图.jpg")).unwrap(),
        server_big
    );
    assert_eq!(
        std::fs::read(&path_same_a).unwrap(),
        b"client-different",
        "本地同名照片不能被覆盖"
    );
    let a_files: Vec<String> = std::fs::read_dir(path_same_a.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert!(
        a_files.iter().any(|n| n.starts_with("同名-sync-") && n.ends_with(".jpg")),
        "同名冲突应另存副本：{a_files:?}"
    );

    // 服务端拿到客户端照片，同样保留自己的同名原图。
    assert_eq!(server_stats.photos_pulled, 2, "服务端应拉取客户端照片 + 同名副本");
    assert_eq!(
        std::fs::read(photos_b.join("项目/2026-12/2号楼/客户端.png")).unwrap(),
        b"client-photo-bytes"
    );
    assert_eq!(
        std::fs::read(&path_same_b).unwrap(),
        b"server-original",
        "服务端同名照片不能被覆盖"
    );
    let b_files: Vec<String> = std::fs::read_dir(path_same_b.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert!(
        b_files.iter().any(|n| n.starts_with("同名-sync-") && n.ends_with(".jpg")),
        "同名冲突应另存副本：{b_files:?}"
    );
}

fn sync_nodes(
    mut client: Store,
    server: Store,
    client_id: &DeviceIdentity,
    server_id: &DeviceIdentity,
    photos_client: &Path,
    photos_server: &Path,
    root_client: &Path,
    root_server: &Path,
) -> (Store, Store, itm_sync::replica::SyncStats, itm_sync::replica::SyncStats) {
    let blobs_client = BlobStore::new(&root_client.join("blobs")).unwrap();
    let blobs_server = BlobStore::new(&root_server.join("blobs")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server_keys = server_id.keys.clone();
    let client_dev = client_id.device_id();
    let _ = photos_server;
    let server_thread = std::thread::spawn(move || {
        let mut server = server;
        let mut conn = Connection::accept(&listener, &server_keys, Some(client_dev)).unwrap();
        let stats = serve_once(&mut server, Some(&blobs_server), &mut conn).unwrap();
        (server, stats)
    });
    let mut conn = Connection::connect(&addr, &client_id.keys, Some(server_id.device_id())).unwrap();
    let stats_client =
        client_sync_with_photos(&mut client, &mut conn, None, photos_client, &blobs_client).unwrap();
    let (server, stats_server) = server_thread.join().unwrap();
    (client, server, stats_client, stats_server)
}

#[test]
fn photo_deletion_propagates_and_does_not_resurrect() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let root_a = dir.path().join("a");
    let root_b = dir.path().join("b");
    let photos_a = root_a.join("photos");
    let photos_b = root_b.join("photos");
    let rel = "项目/2026-12/1号楼/照片.jpg";
    let bytes = b"same-photo-on-both-devices";
    for root in [&photos_a, &photos_b] {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
    }
    let hash = itm_sync::blob::hex(&itm_sync::photosync::sha256_file(&photos_a.join(rel)).unwrap());

    let a = open_node(&root_a, &id_a);
    let b = open_node(&root_b, &id_b);
    // 先同步一次，让两边内容库与清单都有这张照片。
    let (a2, b2, _, _) = sync_nodes(a, b, &id_a, &id_b, &photos_a, &photos_b, &root_a, &root_b);
    let (mut a, b) = (a2, b2);
    assert!(photos_a.join(rel).is_file());
    assert!(photos_b.join(rel).is_file());

    // A 删除照片：先落墓碑再删文件。
    a.tombstone_photo(&hash).unwrap();
    std::fs::remove_file(photos_a.join(rel)).unwrap();

    // A 客户端 → B 服务端：墓碑随 Ops 过去，B 的本地副本在照片阶段被清掉。
    let (a2, b2, _, _) = sync_nodes(a, b, &id_a, &id_b, &photos_a, &photos_b, &root_a, &root_b);
    let (a, b) = (a2, b2);
    assert!(!photos_a.join(rel).exists());
    assert!(!photos_b.join(rel).exists(), "对端照片应随墓碑删除，而不是把照片传回来");
    assert!(b.photo_tombstones().unwrap().contains(&hash));

    // B 客户端 → A 服务端再同步一次：照片不能复活。
    let (b2, a2, _, _) = sync_nodes(b, a, &id_b, &id_a, &photos_b, &photos_a, &root_b, &root_a);
    let (b, mut a) = (b2, a2);
    assert!(!photos_a.join(rel).exists(), "再次同步也不能复活已删照片");
    assert!(!photos_b.join(rel).exists());

    // A 重新导入同一张照片（界面会撤销墓碑），同步后 B 重新得到它。
    std::fs::create_dir_all(photos_a.join(rel).parent().unwrap()).unwrap();
    std::fs::write(photos_a.join(rel), bytes).unwrap();
    a.revive_photo(&hash).unwrap();
    let (_, _, _, _) = sync_nodes(a, b, &id_a, &id_b, &photos_a, &photos_b, &root_a, &root_b);
    assert!(photos_b.join(rel).is_file(), "撤销墓碑后照片应重新同步到对端");
    assert_eq!(std::fs::read(photos_b.join(rel)).unwrap(), bytes);
}

#[test]
fn second_sync_does_not_duplicate_same_name_conflict_copies() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let root_a = dir.path().join("a");
    let root_b = dir.path().join("b");
    let photos_a = root_a.join("photos");
    let photos_b = root_b.join("photos");
    let rel = "项目/2026-12/1号楼/同名.jpg";
    for (root, bytes) in [(&photos_a, b"from-a".as_slice()), (&photos_b, b"from-b".as_slice())] {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
    }
    let a = open_node(&root_a, &id_a);
    let b = open_node(&root_b, &id_b);
    let (a, b, _, _) = sync_nodes(a, b, &id_a, &id_b, &photos_a, &photos_b, &root_a, &root_b);
    // 只数非隐藏照片文件（同步维护的 .photo-index.json 索引与 .thumbs 目录不算照片副本）
    let count = |dir: &Path| {
        std::fs::read_dir(dir.join("项目/2026-12/1号楼"))
            .unwrap()
            .flatten()
            .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
            .count()
    };
    assert_eq!(count(&photos_a), 2);
    assert_eq!(count(&photos_b), 2);
    // 再同步两轮（正反方向各一次）：不能越同步越多。
    let (a, b, s_a, s_b) = sync_nodes(a, b, &id_a, &id_b, &photos_a, &photos_b, &root_a, &root_b);
    assert_eq!(s_a.photos_pulled, 0);
    assert_eq!(s_b.photos_pulled, 0);
    let (b, a, s_b, s_a) = sync_nodes(b, a, &id_b, &id_a, &photos_b, &photos_a, &root_b, &root_a);
    let _ = (b, a);
    assert_eq!(s_b.photos_pulled, 0);
    assert_eq!(s_a.photos_pulled, 0);
    assert_eq!(count(&photos_a), 2, "连续同步后本地仍是 2 张");
    assert_eq!(count(&photos_b), 2, "连续同步后本地仍是 2 张");
}

/// 同一张照片（内容相同）分别放在两个楼栋目录：删掉其中一处，
/// 另一处必须在两台设备上都保留——删除墓碑只作用于「那个位置上的那张」。
#[test]
fn deleting_one_copy_keeps_identical_photo_elsewhere() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let root_a = dir.path().join("a");
    let root_b = dir.path().join("b");
    let photos_a = root_a.join("photos");
    let photos_b = root_b.join("photos");
    let rel1 = "项目/2026-12/1号楼/现场.jpg";
    let rel2 = "项目/2026-12/2号楼/现场.jpg";
    let bytes = b"identical-photo-in-two-buildings";
    for (root, rel) in [
        (&photos_a, rel1),
        (&photos_a, rel2),
        (&photos_b, rel1),
        (&photos_b, rel2),
    ] {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
    }
    let hash = itm_sync::blob::hex(&itm_sync::photosync::sha256_file(&photos_a.join(rel1)).unwrap());
    let a = open_node(&root_a, &id_a);
    let b = open_node(&root_b, &id_b);
    let (mut a, b, _, _) = sync_nodes(a, b, &id_a, &id_b, &photos_a, &photos_b, &root_a, &root_b);

    // A 删除 1 号楼目录里的那一张：墓碑带位置。
    a.tombstone_photo_at(rel1, &hash).unwrap();
    std::fs::remove_file(photos_a.join(rel1)).unwrap();
    let (a, b, _, _) = sync_nodes(a, b, &id_a, &id_b, &photos_a, &photos_b, &root_a, &root_b);
    assert!(!photos_a.join(rel1).exists());
    assert!(!photos_b.join(rel1).exists(), "被删的那一张在对端也应消失");
    assert!(photos_a.join(rel2).is_file(), "本机另一栋楼里内容相同的照片必须保留");
    assert!(photos_b.join(rel2).is_file(), "对端另一栋楼里内容相同的照片必须保留");
    // 反向再同步一轮，仍然不能丢。
    let (b, a, _, _) = sync_nodes(b, a, &id_b, &id_a, &photos_b, &photos_a, &root_b, &root_a);
    let _ = (a, b);
    assert!(photos_a.join(rel2).is_file());
    assert!(photos_b.join(rel2).is_file());
    assert!(!photos_a.join(rel1).exists() && !photos_b.join(rel1).exists());
}

/// 照片被原地旋转（同一路径、内容变了）：旧内容带位置墓碑、新内容撤销墓碑后，
/// 对端在原位置更新成新内容，不会多出一份旧图或 `-sync-` 副本。
#[test]
fn rotating_photo_syncs_as_replacement_not_extra_copy() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let root_a = dir.path().join("a");
    let root_b = dir.path().join("b");
    let photos_a = root_a.join("photos");
    let photos_b = root_b.join("photos");
    let rel = "项目/2026-12/1号楼/要转正.jpg";
    let old_bytes = b"photo-before-rotation";
    let new_bytes = b"photo-after-rotation-rotated-90";
    let hash_of = |bytes: &[u8]| {
        use sha2::Digest;
        let digest: [u8; 32] = sha2::Sha256::digest(bytes).into();
        itm_sync::blob::hex(&digest)
    };
    for root in [&photos_a, &photos_b] {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, old_bytes).unwrap();
    }
    let a = open_node(&root_a, &id_a);
    let b = open_node(&root_b, &id_b);
    let (mut a, b, _, _) = sync_nodes(a, b, &id_a, &id_b, &photos_a, &photos_b, &root_a, &root_b);
    assert_eq!(std::fs::read(photos_b.join(rel)).unwrap(), old_bytes);

    // A 旋转照片：文件内容变化，旧内容打带位置的墓碑，新内容撤销墓碑。
    std::fs::write(photos_a.join(rel), new_bytes).unwrap();
    a.tombstone_photo_at(rel, &hash_of(old_bytes)).unwrap();
    a.revive_photo_at(rel, &hash_of(new_bytes)).unwrap();
    let dir_count = |root: &Path| {
        std::fs::read_dir(root.join("项目/2026-12/1号楼"))
            .unwrap()
            .flatten()
            .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
            .count()
    };
    let (a, b, _, _) = sync_nodes(a, b, &id_a, &id_b, &photos_a, &photos_b, &root_a, &root_b);
    assert_eq!(std::fs::read(photos_b.join(rel)).unwrap(), new_bytes, "对端应在原位置更新为新内容");
    assert_eq!(dir_count(&photos_a), 1, "本机不应多出副本");
    assert_eq!(dir_count(&photos_b), 1, "对端不应多出副本");
    // 反向再同步一轮，保持一致，不回退成旧图。
    let (b, a, _, _) = sync_nodes(b, a, &id_b, &id_a, &photos_b, &photos_a, &root_b, &root_a);
    let _ = (a, b);
    assert_eq!(std::fs::read(photos_a.join(rel)).unwrap(), new_bytes);
    assert_eq!(std::fs::read(photos_b.join(rel)).unwrap(), new_bytes);
    assert_eq!(dir_count(&photos_a), 1);
    assert_eq!(dir_count(&photos_b), 1);
}
