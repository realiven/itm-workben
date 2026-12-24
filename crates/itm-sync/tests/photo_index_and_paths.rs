//! 照片同步硬化测试（新增文件）：
//! - BUG-022：同内容 hash 在本地其它路径已有时，仍补齐缺失路径的文件且不重复网络下载；
//! - `.photo-index.json` 与 `.thumbs` 缓存在替换（旋转）、新增、删除、自愈时的同步维护。

use itm_store::Store;
use itm_sync::blob::{hex, BlobStore};
use itm_sync::identity::DeviceIdentity;
use itm_sync::photosync::{materialize_blob, PhotoTombstones};
use itm_sync::protocol::{Message, PhotoEntry};
use itm_sync::replica::SyncStats;
use itm_sync::transport::Connection;
use std::collections::BTreeSet;
use std::net::TcpListener;
use std::path::Path;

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

fn hash_of(bytes: &[u8]) -> String {
    hex(&sha256_file_bytes(bytes))
}

fn sha256_file_bytes(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).into()
}

fn sync_pair_with_photos(
    mut client: Store,
    mut server: Store,
    client_id: &DeviceIdentity,
    server_id: &DeviceIdentity,
    client_root: &Path,
    server_root: &Path,
) -> (Store, Store, SyncStats, SyncStats) {
    let photos_c = client_root.join("photos");
    let blobs_c = BlobStore::new(&client_root.join("blobs")).unwrap();
    let blobs_s = BlobStore::new(&server_root.join("blobs")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let s_keys = server_id.keys.clone();
    let c_dev = client_id.device_id();
    let server_handle = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &s_keys, Some(c_dev)).unwrap();
        let st = itm_sync::replica::serve_once(&mut server, Some(&blobs_s), &mut conn).unwrap();
        (server, st)
    });
    let mut conn = Connection::connect(&addr, &client_id.keys, Some(server_id.device_id())).unwrap();
    let st_c = itm_sync::replica::client_sync_with_photos(
        &mut client, &mut conn, None, &photos_c, &blobs_c,
    )
    .unwrap();
    let (server, st_s) = server_handle.join().unwrap();
    (client, server, st_c, st_s)
}

#[test]
fn bug022_missing_path_with_known_hash_is_materialized() {
    let dir = tmp("bug022-real-");
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let root_a = dir.path().join("a");
    let root_b = dir.path().join("b");
    let p1_rel = "项目/2026-12/1号楼/现场.jpg";
    let p2_rel = "项目/2026-12/2号楼/现场.jpg";
    let bytes = b"identical-bytes-two-buildings";

    // A 有 P1；B 只有 P2（内容相同 hash H），缺 P1。
    std::fs::create_dir_all(root_a.join("photos/项目/2026-12/1号楼")).unwrap();
    std::fs::write(root_a.join("photos").join(p1_rel), bytes).unwrap();
    std::fs::create_dir_all(root_b.join("photos/项目/2026-12/2号楼")).unwrap();
    std::fs::write(root_b.join("photos").join(p2_rel), bytes).unwrap();

    let a = open_node(&root_a, &id_a);
    let b = open_node(&root_b, &id_b);
    let (_a, _b, st_a, st_b) =
        sync_pair_with_photos(b, a, &id_b, &id_a, &root_b, &root_a);
    let _ = st_a;

    assert!(
        root_b.join("photos").join(p1_rel).is_file(),
        "B 缺失的 P1 路径必须被补齐，不能因为 P2 已有同 hash 就跳过"
    );
    assert_eq!(std::fs::read(root_b.join("photos").join(p1_rel)).unwrap(), bytes);
    assert!(root_b.join("photos").join(p2_rel).is_file(), "B 原有 P2 文件不能被删");
    assert_eq!(std::fs::read(root_b.join("photos").join(p2_rel)).unwrap(), bytes);
    assert_eq!(st_b.photos_pulled, 1, "B 作为客户端应落盘 1 张 P1 照片");

    // 反方向（B 作服务端）：A 新增 P1 同内容但 B 服务端缺其它路径的场景，同样覆盖服务端分支。
    let root_c = dir.path().join("c");
    let root_d = dir.path().join("d");
    let id_c = DeviceIdentity::generate().unwrap();
    let id_d = DeviceIdentity::generate().unwrap();
    // 服务端 D 只有 P2（hash H），客户端 C 有 P1（hash H）。
    std::fs::create_dir_all(root_c.join("photos/项目/2026-12/1号楼")).unwrap();
    std::fs::write(root_c.join("photos").join(p1_rel), b"server-missing-p1").unwrap();
    std::fs::create_dir_all(root_d.join("photos/项目/2026-12/2号楼")).unwrap();
    std::fs::write(root_d.join("photos").join(p2_rel), b"server-missing-p1").unwrap();
    let c = open_node(&root_c, &id_c);
    let d = open_node(&root_d, &id_d);
    let (_c, _d, _st_c, st_d) =
        sync_pair_with_photos(c, d, &id_c, &id_d, &root_c, &root_d);
    assert!(
        root_d.join("photos").join(p1_rel).is_file(),
        "服务端分支同样必须补齐缺失的 P1 路径"
    );
    assert_eq!(
        std::fs::read(root_d.join("photos").join(p1_rel)).unwrap(),
        b"server-missing-p1"
    );
    assert!(root_d.join("photos").join(p2_rel).is_file(), "服务端 P2 原文件保留");
    assert_eq!(st_d.photos_pulled, 1);
}

#[test]
fn bug022_client_does_not_redownload_blob_already_in_local_blobstore() {
    let dir = tmp("bug022-noredl-");
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let a_dev = id_a.device_id();
    let b_dev = id_b.device_id();

    let b_root = dir.path().join("b");
    let p1_rel = "项目/2026-12/1号楼/图.jpg";
    let p2_rel = "项目/2026-12/2号楼/图.jpg";
    let bytes = b"already-in-b-blob-store-bytes";
    let hash_arr: [u8; 32] = sha256_file_bytes(bytes);
    let hash_hex = hex(&hash_arr);

    // B 本地 P2 有该文件，且 B 的对象库已有 H 字节，只缺 P1 路径。
    std::fs::create_dir_all(b_root.join("photos/项目/2026-12/2号楼")).unwrap();
    std::fs::write(b_root.join("photos").join(p2_rel), bytes).unwrap();
    let blobs_b = BlobStore::new(&b_root.join("blobs")).unwrap();
    blobs_b.put_bytes(bytes).unwrap();
    assert!(blobs_b.has(&hash_hex));
    let mut b = open_node(&b_root, &id_b);

    // 假服务端：回一份只含 P1(H) 的照片清单，若客户端再发 BlobWant 就说明重复下载了。
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let fake_keys = id_a.keys.clone();
    let server = std::thread::spawn(move || -> Result<(), String> {
        let mut conn = Connection::accept(&listener, &fake_keys, Some(b_dev)).unwrap();
        match conn.recv()? {
            Message::Hello { .. } => {
                conn.send(&Message::Hello { version: itm_sync::protocol::PROTOCOL_VERSION, device: a_dev })?
            }
            other => return Err(format!("期望 Hello，收到 {other:?}")),
        }
        match conn.recv()? {
            Message::DeviceKeys { .. } => conn.send(&Message::DeviceKeys { keys: vec![] })?,
            other => return Err(format!("期望 DeviceKeys，收到 {other:?}")),
        }
        // 客户端同步前会先交换 Heads（无业务 Op）。
        match conn.recv()? {
            Message::Heads { .. } => conn.send(&Message::Heads { entries: vec![] })?,
            other => return Err(format!("期望 Heads，收到 {other:?}")),
        }
        // 照片阶段：客户端发本地清单（含 P2），服务端回清单（含 P1）。
        match conn.recv()? {
            Message::PhotoManifest { .. } => {}
            other => return Err(format!("期望 PhotoManifest，收到 {other:?}")),
        }
        conn.send(&Message::PhotoManifest {
            entries: vec![PhotoEntry { path: p1_rel.into(), size: bytes.len() as u64, hash: hash_arr }],
        })?;
        conn.send(&Message::PhotoPhaseDone)?;
        // 接下来客户端必须直接发 PhotoPhaseDone（结束拉取阶段），绝不能发 BlobWant。
        match conn.recv()? {
            Message::PhotoPhaseDone => {}
            Message::BlobWant { .. } => {
                return Err("本地对象库已有 hash H 时客户端不应再发 BlobWant 重复下载".into());
            }
            other => return Err(format!("期望 PhotoPhaseDone，收到 {other:?}")),
        }
        // 等客户端发完 Bye 再关闭连接，避免客户端最后一次 write 撞对端 RST。
        let _ = conn.recv();
        Ok(())
    });

    let mut conn = Connection::connect(&addr, &id_b.keys, Some(a_dev)).unwrap();
    // 客户端在服务端回完 PhotoPhaseDone 后会继续推完照片阶段再发 Bye。
    let client_result = itm_sync::replica::client_sync_with_photos(
        &mut b, &mut conn, None, &b_root.join("photos"), &blobs_b,
    );
    drop(conn);
    server.join().unwrap().unwrap();
    client_result.unwrap();

    assert!(b_root.join("photos").join(p1_rel).is_file(), "P1 已从本地对象库补齐落盘");
    assert_eq!(std::fs::read(b_root.join("photos").join(p1_rel)).unwrap(), bytes);
    assert!(b_root.join("photos").join(p2_rel).is_file(), "P2 原文件保留");
    // 索引也已写入
    let idx_text = std::fs::read_to_string(b_root.join("photos/项目/2026-12/1号楼/.photo-index.json")).unwrap();
    assert!(idx_text.contains(&format!("\"图.jpg\":\"{hash_hex}\"")), "{idx_text}");
}

#[test]
fn tombstoned_old_photo_overwrite_updates_index_and_purges_thumb() {
    // 直接测 materialize_blob 的「旧 hash 已被墓碑作废 -> 覆盖替换」分支。
    let dir = tmp("photo-overwrite-idx-");
    let photos = dir.path().join("photos");
    let dir_in = photos.join("项目/2026-12/1号楼");
    fs_create_all(&dir_in);
    let rel = "项目/2026-12/1号楼/旋转.jpg";
    let old_bytes = b"pixels-before-manual-rotation";
    let new_bytes = b"pixels-after-manual-rotation-90deg";
    std::fs::write(dir_in.join("旋转.jpg"), old_bytes).unwrap();
    let old_hash = hash_of(old_bytes);
    let new_hash = hash_of(new_bytes);

    // 初始索引为 photo_store::PhotoIndex::save 的 pretty 格式，含中文文件名与另一条记录。
    let keep_hash = hash_of(b"keep-other-photo");
    std::fs::write(
        dir_in.join(".photo-index.json"),
        format!(
            "{{\n  \"files\": {{\n    \"另一张照.jpg\": \"{keep_hash}\",\n    \"旋转.jpg\": \"{old_hash}\"\n  }}\n}}"
        ),
    )
    .unwrap();

    let thumbs = dir_in.join(".thumbs");
    fs_create_all(&thumbs);
    std::fs::write(thumbs.join("旋转_w450.jpg"), b"old-thumb-1").unwrap();
    std::fs::write(thumbs.join("旋转_w900rpt_999_1.jpg"), b"old-thumb-2").unwrap();
    std::fs::write(thumbs.join("另一张照_w450.jpg"), b"keep-thumb").unwrap();

    let blobs = BlobStore::new(&dir.path().join("blobs")).unwrap();
    blobs.put_bytes(new_bytes).unwrap();
    let mut tombs = PhotoTombstones::new();
    tombs.insert((rel.to_string(), old_hash.clone()));

    let entry = PhotoEntry {
        path: rel.into(),
        size: new_bytes.len() as u64,
        hash: sha256_file_bytes(new_bytes),
    };
    let wrote = materialize_blob(&blobs, &photos, &entry, &tombs).unwrap();
    assert!(wrote, "旧内容有位置墓碑时应覆盖替换并返回 true");
    assert_eq!(std::fs::read(dir_in.join("旋转.jpg")).unwrap(), new_bytes);

    let idx = std::fs::read_to_string(dir_in.join(".photo-index.json")).unwrap();
    assert!(idx.contains(&format!("\"旋转.jpg\":\"{new_hash}\"")), "索引应更新为新 hash：{idx}");
    assert!(idx.contains(&format!("\"另一张照.jpg\":\"{keep_hash}\"")), "其它文件索引不能丢：{idx}");

    assert!(!thumbs.join("旋转_w450.jpg").exists(), "旧缩略图缓存必须清除");
    assert!(!thumbs.join("旋转_w900rpt_999_1.jpg").exists(), "报告缩略图旧缓存也必须清除");
    assert!(thumbs.join("另一张照_w450.jpg").exists(), "其它照片的缩略图不能被误删");
}

#[test]
fn end_to_end_rotation_updates_disk_index_and_thumbs() {
    let dir = tmp("photo-rotate-e2e-");
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let root_a = dir.path().join("a");
    let root_b = dir.path().join("b");
    let rel = "项目/2026-12/1号楼/x.jpg";
    let old_bytes = b"old-pixels";
    let new_bytes = b"new-pixels-rotated";
    for root in [&root_a, &root_b] {
        std::fs::create_dir_all(root.join("photos/项目/2026-12/1号楼/.thumbs")).unwrap();
        std::fs::write(root.join("photos").join(rel), old_bytes).unwrap();
    }
    let old_hash = hash_of(old_bytes);
    let new_hash = hash_of(new_bytes);
    // B 上预置 pretty 格式索引与旧缩略图缓存。
    std::fs::write(
        root_b.join("photos/项目/2026-12/1号楼/.photo-index.json"),
        format!("{{\n  \"files\": {{\n    \"x.jpg\": \"{old_hash}\"\n  }}\n}}"),
    )
    .unwrap();
    std::fs::write(root_b.join("photos/项目/2026-12/1号楼/.thumbs/x_w450.jpg"), b"cached-old-thumb").unwrap();

    let a = open_node(&root_a, &id_a);
    let b = open_node(&root_b, &id_b);
    // 先同步一次让两边一致，再旋转替换。
    let (a1, b, _, _) = sync_pair_with_photos(a, b, &id_a, &id_b, &root_a, &root_b);
    let mut a = a1;

    std::fs::write(root_a.join("photos").join(rel), new_bytes).unwrap();
    a.tombstone_photo_at(rel, &old_hash).unwrap();
    a.revive_photo_at(rel, &new_hash).unwrap();

    let (a, b, _, _) = sync_pair_with_photos(a, b, &id_a, &id_b, &root_a, &root_b);
    assert_eq!(std::fs::read(root_b.join("photos").join(rel)).unwrap(), new_bytes);
    let idx_b = std::fs::read_to_string(root_b.join("photos/项目/2026-12/1号楼/.photo-index.json")).unwrap();
    assert!(idx_b.contains(&format!("\"x.jpg\":\"{new_hash}\"")), "B 索引必须指向新 hash：{idx_b}");
    assert!(
        !root_b.join("photos/项目/2026-12/1号楼/.thumbs/x_w450.jpg").exists(),
        "B 的旧缩略图缓存文件必须已不存在"
    );

    // 反向同步一轮不回退、不复活旧图。
    let (_b, _a, _, _) = sync_pair_with_photos(b, a, &id_b, &id_a, &root_b, &root_a);
    assert_eq!(std::fs::read(root_a.join("photos").join(rel)).unwrap(), new_bytes);
}

#[test]
fn materialize_same_hash_self_heals_missing_or_stale_index() {
    let dir = tmp("photo-idx-heal-");
    let photos = dir.path().join("photos");
    let sub = photos.join("项目/2026-12/1号楼");
    fs_create_all(&sub);
    let bytes = b"same-hash-content";
    std::fs::write(sub.join("x.jpg"), bytes).unwrap();
    // 故意写一份错误的旧索引。
    std::fs::write(sub.join(".photo-index.json"), "{\"files\":{\"x.jpg\":\"deadbeef\"}}").unwrap();

    let blobs = BlobStore::new(&dir.path().join("blobs")).unwrap();
    let meta = blobs.put_bytes(bytes).unwrap();
    let entry = PhotoEntry {
        path: "项目/2026-12/1号楼/x.jpg".into(),
        size: bytes.len() as u64,
        hash: sha256_file_bytes(bytes),
    };
    let wrote = materialize_blob(&blobs, &photos, &entry, &BTreeSet::new()).unwrap();
    assert!(!wrote, "同 hash 文件未重写");
    let idx = std::fs::read_to_string(sub.join(".photo-index.json")).unwrap();
    assert!(idx.contains(&format!("\"x.jpg\":\"{}\"", meta.hash)), "同 hash 分支应顺带校准索引：{idx}");
}

#[test]
fn tombstone_deletion_removes_index_entry_and_thumbs() {
    let dir = tmp("photo-tomb-idx-");
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let root_a = dir.path().join("a");
    let root_b = dir.path().join("b");
    let rel = "项目/2026-12/1号楼/del.jpg";
    let bytes = b"to-be-deleted-photo";
    for root in [&root_a, &root_b] {
        std::fs::create_dir_all(root.join("photos/项目/2026-12/1号楼/.thumbs")).unwrap();
        std::fs::write(root.join("photos").join(rel), bytes).unwrap();
    }
    let h = hash_of(bytes);
    for root in [&root_a, &root_b] {
        std::fs::write(
            root.join("photos/项目/2026-12/1号楼/.photo-index.json"),
            format!("{{\"files\":{{\"del.jpg\":\"{h}\",\"keep.jpg\":\"{h}\"}}}}"),
        )
        .unwrap();
        std::fs::write(root.join("photos/项目/2026-12/1号楼/.thumbs/del_w450.jpg"), b"thumb").unwrap();
    }
    // A 上删掉磁盘文件并打位置墓碑；B 保留磁盘文件验证墓碑删除与索引/缩略图清理。
    std::fs::write(
        root_b.join("photos/项目/2026-12/1号楼/.photo-index.json"),
        format!("{{\"files\":{{\"del.jpg\":\"{h}\",\"other.jpg\":\"{h}\"}}}}"),
    )
    .unwrap();
    std::fs::remove_file(root_a.join("photos").join(rel)).unwrap();

    let mut a = open_node(&root_a, &id_a);
    let b = open_node(&root_b, &id_b);
    a.tombstone_photo_at(rel, &h).unwrap();

    let (_b, _a, _, _) = sync_pair_with_photos(b, a, &id_b, &id_a, &root_b, &root_a);
    assert!(!root_b.join("photos").join(rel).exists(), "墓碑同步后 B 的照片文件必须删除");
    let idx_b = std::fs::read_to_string(root_b.join("photos/项目/2026-12/1号楼/.photo-index.json")).unwrap();
    assert!(!idx_b.contains("\"del.jpg\""), "删除照片后索引里的 del.jpg 键必须移除：{idx_b}");
    assert!(idx_b.contains("\"other.jpg\""), "无关索引键必须保留：{idx_b}");
    assert!(!root_b.join("photos/项目/2026-12/1号楼/.thumbs/del_w450.jpg").exists(), "缩略图缓存必须清除");
}

fn fs_create_all(p: &Path) {
    std::fs::create_dir_all(p).unwrap();
}
