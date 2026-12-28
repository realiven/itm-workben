//! 审计回归测试（itm-sync）：
//! ① `put_file` 单遍流式哈希与内容一致；坏 blob 隔离后可从对端重拉恢复，不永久卡死；
//! ② `.photo-index.json` 写入失败保留旧索引且清理 tmp；多线程原子读改写不丢键；
//! ③ `safe_rel_path` 拒绝保留名/尾点/空格/上标 COM¹；单条坏路径/坏落盘不连坐整批；
//! ④ junction（reparse point）扫描、墓碑删除、materialize 落盘均不越出 `photos_root`；
//! ⑤ 1.4 MiB 单条 Op 经同步送达且后续 seq+1 连续；超 `MAX_OP_RECORD_BYTES` 本地写入拒绝；
//! ⑥ 快照 `entities.ndjson` 超限/读取失败显式报错且不写 `.snapshot-applied`，纯新建库兼容。

use itm_core::DeviceId;
use itm_store::{LedgerEdit, MAX_OP_RECORD_BYTES, Store};
use itm_sync::blob::{BlobStore, CHUNK_SIZE, hex};
use itm_sync::identity::DeviceIdentity;
use itm_sync::photosync::{
    PhotoTombstones, client_sync_photos, collect_manifest, index_remove_hash, index_set_hash,
    materialize_blob, safe_rel_path, serve_manifest,
};
use itm_sync::protocol::{Message, PhotoEntry};
use itm_sync::replica::{SyncStats, client_sync, client_sync_with_photos, serve_once};
use itm_sync::transport::Connection;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

fn tmp(prefix: &str) -> tempfile::TempDir {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    // 用两次 parent() 取仓库根，既不引入字面 `..`，也不带 canonicalize 的 `\\?\` 前缀（mklink 不认）。
    let repo_root = manifest_dir.parent().and_then(Path::parent).unwrap();
    let base = repo_root.join("target").join("test-tmp");
    fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(&base)
        .unwrap()
}

fn sha256_arr(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex(&sha256_arr(bytes))
}

fn open_node(root: &Path, id: &DeviceIdentity) -> Store {
    fs::create_dir_all(root).unwrap();
    let mut s = Store::open(&root.join("itm.db")).unwrap();
    s.enable_sync(Box::new(id.keys.clone())).unwrap();
    s
}

fn ledger_edit(remark: &str) -> LedgerEdit {
    LedgerEdit {
        remark: remark.to_string(),
        repairer: "维修员".into(),
        close_date: "".into(),
    }
}

fn head_seq_for(s: &Store, dev: DeviceId) -> u64 {
    s.heads()
        .unwrap()
        .into_iter()
        .find(|h| h.device == dev)
        .map(|h| h.seq)
        .unwrap_or(0)
}

/// 真实 TCP 跑一轮 client_sync（不带照片，可指定客户端快照目录）。
fn run_op_sync(
    mut client: Store,
    mut server: Store,
    cid: &DeviceIdentity,
    sid: &DeviceIdentity,
    client_import: Option<PathBuf>,
) -> (Result<SyncStats, String>, Result<SyncStats, String>, Store, Store) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let s_keys = sid.keys.clone();
    let c_dev = cid.device_id();
    let handle = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &s_keys, Some(c_dev)).unwrap();
        let res = serve_once(&mut server, None, &mut conn);
        (res, server)
    });
    let mut conn = Connection::connect(&addr, &cid.keys, Some(sid.device_id())).unwrap();
    let c_res = client_sync(&mut client, &mut conn, client_import.as_deref());
    drop(conn);
    let (s_res, server) = handle.join().unwrap();
    (c_res, s_res, client, server)
}

/// 真实 TCP 跑一轮带照片同步：client 主动连 server。
fn run_photo_sync(
    mut client: Store,
    mut server: Store,
    cid: &DeviceIdentity,
    sid: &DeviceIdentity,
    client_root: &Path,
    server_root: &Path,
) -> (Result<SyncStats, String>, Result<SyncStats, String>, Store, Store) {
    let photos_c = client_root.join("photos");
    let blobs_c = BlobStore::new(&client_root.join("blobs")).unwrap();
    let blobs_s = BlobStore::new(&server_root.join("blobs")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let s_keys = sid.keys.clone();
    let c_dev = cid.device_id();
    let handle = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &s_keys, Some(c_dev)).unwrap();
        let res = serve_once(&mut server, Some(&blobs_s), &mut conn);
        (res, server)
    });
    let mut conn = Connection::connect(&addr, &cid.keys, Some(sid.device_id())).unwrap();
    let c_res = client_sync_with_photos(
        &mut client,
        &mut conn,
        None,
        &photos_c,
        &blobs_c,
    );
    drop(conn);
    let (s_res, server) = handle.join().unwrap();
    (c_res, s_res, client, server)
}

// ---------------------------------------------------------------------------
// ① put_file 单遍流式 & 坏 blob 隔离重拉
// ---------------------------------------------------------------------------

#[test]
fn put_file_stored_bytes_sha256_equals_filename_and_dedups() {
    let dir = tmp("audit-put-file-");
    let blobs = BlobStore::new(&dir.path().join("blobs")).unwrap();
    let src = dir.path().join("src.jpg");
    // 600 KB 跨多个 256 KB 缓冲，验证边读边算边写 tmp 的一致性。
    let bytes: Vec<u8> = (0..600_000usize).map(|i| (i % 251) as u8).collect();
    fs::write(&src, &bytes).unwrap();

    let meta = blobs.put_file(&src).unwrap();
    assert_eq!(meta.hash, sha256_hex(&bytes));
    assert_eq!(meta.size, bytes.len() as u64);
    let stored = fs::read(blobs.path_for(&meta.hash)).unwrap();
    assert_eq!(stored, bytes, "库存对象字节必须与源文件一致");
    assert_eq!(sha256_hex(&stored), meta.hash, "库存对象内容 sha256 必须等于文件名 hash");
    assert!(blobs.verify(&meta.hash).unwrap());

    // 去重分支：目标已存在时重复 put_file 不改写目标 mtime。
    let mtime1 = fs::metadata(blobs.path_for(&meta.hash)).unwrap().modified().unwrap();
    let meta2 = blobs.put_file(&src).unwrap();
    assert_eq!(meta2.hash, meta.hash);
    let mtime2 = fs::metadata(blobs.path_for(&meta.hash)).unwrap().modified().unwrap();
    assert_eq!(mtime1, mtime2, "相同内容去重不应重写已有对象");
    let tmp_left: Vec<_> = fs::read_dir(blobs.root().join(".tmp"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(tmp_left.is_empty(), "put_file 完成后不得残留 .tmp");

    // 并发覆写源文件：任何一次返回 Ok 的对象都必须满足「文件内容 sha256 == 对象 hash」。
    // 旧的「两次 open」实现会把 A 的哈希配上 B 的字节，这里会被直接抓出。
    let stop = Arc::new(AtomicBool::new(false));
    let stop_w = Arc::clone(&stop);
    let src_w = src.clone();
    let a_bytes = vec![0xAAu8; 300_000];
    let b_bytes = vec![0x55u8; 450_000];
    let writer = std::thread::spawn(move || {
        for i in 0..400 {
            if stop_w.load(Ordering::Relaxed) {
                break;
            }
            let payload = if i % 2 == 0 { &a_bytes } else { &b_bytes };
            let _ = fs::write(&src_w, payload);
        }
    });
    let mut ok_count = 0usize;
    for _ in 0..25 {
        if let Ok(m) = blobs.put_file(&src) {
            ok_count += 1;
            let content = fs::read(blobs.path_for(&m.hash)).unwrap();
            assert_eq!(
                hex(&Sha256::digest(&content)),
                m.hash,
                "并发覆写时入库对象绝不允许「文件名 hash ≠ 内容 hash」"
            );
            assert_eq!(m.size, content.len() as u64);
        }
    }
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    assert!(ok_count > 0, "并发覆写过程中应至少有若干次完整读取成功入库");
}

#[test]
fn corrupt_local_blob_is_quarantined_and_repulled_from_peer() {
    let dir = tmp("audit-corrupt-repull-");
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let root_a = dir.path().join("a");
    let root_b = dir.path().join("b");
    let rel = "项目/2026-12/1号楼/现场.jpg";
    let photo_bytes = b"real-fire-safety-photo-content-for-repull".repeat(10_000); // ~410 KB

    let pa = root_a.join("photos").join(rel);
    fs::create_dir_all(pa.parent().unwrap()).unwrap();
    fs::write(&pa, &photo_bytes).unwrap();
    let a = open_node(&root_a, &id_a);
    let b = open_node(&root_b, &id_b);

    // 第 1 轮：B 从 A 正常拉到照片。
    let (c1, s1, b, a) = run_photo_sync(b, a, &id_b, &id_a, &root_b, &root_a);
    assert!(c1.is_ok() && s1.is_ok(), "首轮同步应成功: {c1:?} {s1:?}");
    assert_eq!(fs::read(root_b.join("photos").join(rel)).unwrap(), photo_bytes);

    let hash_hex = sha256_hex(&photo_bytes);
    let blob_path_b = BlobStore::new(&root_b.join("blobs")).unwrap().path_for(&hash_hex);
    let blobs_b = BlobStore::new(&root_b.join("blobs")).unwrap();

    // 人为破坏 B 对象库：删掉 B 目录照片（迫使走本地对象库补齐路径 deferred_local），
    // 再往 `<hash>.bin` 塞入等长坏字节，使 blobs.has(hash) 仍为 true。
    fs::remove_file(root_b.join("photos").join(rel)).unwrap();
    let mut bad = photo_bytes.clone();
    for byte in bad.iter_mut().take(4096) {
        *byte ^= 0xFF;
    }
    fs::write(&blob_path_b, &bad).unwrap();
    assert!(blobs_b.has(&hash_hex), "破坏后 blob 文件仍存在（has 为 true）");

    // 第 2 轮：materialize 哈希校验失败 → 隔离坏 blob → 计入 skipped 但不拖垮整轮同步。
    let (c2, s2, b, a) = run_photo_sync(b, a, &id_b, &id_a, &root_b, &root_a);
    assert!(c2.is_ok(), "单条坏 blob 落盘失败不应让整轮同步返回 Err: {c2:?}");
    assert!(s2.is_ok(), "服务端也应正常结束本轮: {s2:?}");
    let st_c2 = c2.unwrap();
    assert!(st_c2.photos_skipped >= 1, "坏对象跳过应计入 photos_skipped: {st_c2:?}");
    assert!(st_c2.photos_notice.is_some(), "应有汇总提示原因: {st_c2:?}");
    assert!(!root_b.join("photos").join(rel).exists(), "坏内容不能落进照片目录");
    assert!(
        !blobs_b.has(&hash_hex),
        "坏 blob 必须已被隔离/移除，使后续 blobs.has 返回 false 以便重拉"
    );

    // 第 3 轮：blobs.has 已为 false → 自动从对端 A 重新拉取正确字节并落盘恢复。
    let (c3, s3, _b, _a) = run_photo_sync(b, a, &id_b, &id_a, &root_b, &root_a);
    assert!(c3.is_ok() && s3.is_ok(), "隔离后重拉轮应成功: {c3:?} {s3:?}");
    assert_eq!(
        fs::read(root_b.join("photos").join(rel)).unwrap(),
        photo_bytes,
        "下一轮必须从对端重新拉取正确字节恢复照片"
    );
    assert!(blobs_b.verify(&hash_hex).unwrap());
}

// ---------------------------------------------------------------------------
// ② .photo-index.json 写入失败保留旧索引 + PHOTO_INDEX_LOCK 多线程不丢键
// ---------------------------------------------------------------------------

#[test]
fn photo_index_write_failure_preserves_old_bytes_and_cleans_tmp() {
    let dir = tmp("audit-idx-preserve-");
    let sub = dir.path().join("photos");
    fs::create_dir_all(&sub).unwrap();
    let idx_path = sub.join(".photo-index.json");
    let old_bytes = b"{\n  \"files\": {\n    \"keep.jpg\": \"old-hash-123\"\n  }\n}";
    fs::write(&idx_path, old_bytes).unwrap();

    // Windows 下把旧索引设为只读：MoveFileEx(REPLACE_EXISTING) 对只读目标必失败，
    // 旧实现会走「先 remove_file 再 rename」或删 tmp，修复后必须原样保留旧字节。
    #[cfg(windows)]
    {
        let mut perms = fs::metadata(&idx_path).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&idx_path, perms).unwrap();

        index_set_hash(&sub, "new.jpg", "new-hash-456");

        assert_eq!(
            fs::read(&idx_path).unwrap(),
            old_bytes,
            "索引写入失败时旧 .photo-index.json 字节必须原样保留"
        );
        let tmp_files: Vec<_> = fs::read_dir(&sub)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(tmp_files.is_empty(), "索引失败不得残留自己的 .tmp: {tmp_files:?}");

        // 恢复可写后索引可正常原子更新。
        let mut perms = fs::metadata(&idx_path).unwrap().permissions();
        perms.set_readonly(false);
        fs::set_permissions(&idx_path, perms).unwrap();
        index_set_hash(&sub, "new.jpg", "new-hash-456");
        let updated = fs::read_to_string(&idx_path).unwrap();
        assert!(updated.contains("new-hash-456") && updated.contains("old-hash-123"));
    }

    // 预置同名目录技巧（跨平台确定性）：目标位置被同名目录占据时 rename 必失败，目录与内容不得被破坏。
    let sub2 = dir.path().join("photos2");
    fs::create_dir_all(sub2.join(".photo-index.json")).unwrap();
    fs::write(sub2.join(".photo-index.json").join("sentinel"), b"keep").unwrap();
    index_set_hash(&sub2, "a.jpg", "hash-a");
    index_remove_hash(&sub2, "a.jpg");
    assert_eq!(
        fs::read(sub2.join(".photo-index.json").join("sentinel")).unwrap(),
        b"keep"
    );
    let tmp_files2: Vec<_> = fs::read_dir(&sub2)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(tmp_files2.is_empty());
}

#[test]
fn concurrent_index_set_and_remove_under_lock_lose_no_keys() {
    let dir = tmp("audit-idx-concurrent-");
    let sub = dir.path().join("photos");
    fs::create_dir_all(&sub).unwrap();
    // 预置 40 个待删键（分给 8 个线程各删 5 个，删除集合互不重叠）。
    for i in 0..40 {
        index_set_hash(&sub, &format!("del-{i}.jpg"), &format!("old-{i}"));
    }

    let (tx, rx) = std::sync::mpsc::channel();
    let mut handles = Vec::new();
    for t in 0..8 {
        let sub_c = sub.clone();
        let tx_c = tx.clone();
        handles.push(std::thread::spawn(move || {
            for i in 0..25 {
                let name = format!("t{t}-k{i}.jpg");
                let hash = format!("hash-{t}-{i}");
                index_set_hash(&sub_c, &name, &hash);
            }
            for d in 0..5 {
                index_remove_hash(&sub_c, &format!("del-{}.jpg", t * 5 + d));
            }
            tx_c.send(()).unwrap();
        }));
    }
    drop(tx);
    for _ in 0..8 {
        rx.recv_timeout(Duration::from_secs(30))
            .expect("多线程索引读写发生死锁或超时");
    }
    for h in handles {
        h.join().unwrap();
    }

    let text = fs::read_to_string(sub.join(".photo-index.json")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    let files = v["files"].as_object().expect("files 对象存在");
    for t in 0..8 {
        for i in 0..25 {
            let name = format!("t{t}-k{i}.jpg");
            assert_eq!(
                files.get(&name).and_then(|x| x.as_str()),
                Some(format!("hash-{t}-{i}").as_str()),
                "并发读改写丢失键 {name}"
            );
        }
    }
    for i in 0..40 {
        assert!(
            files.get(&format!("del-{i}.jpg")).is_none(),
            "并发删除的 del-{i}.jpg 不应残留"
        );
    }
    assert_eq!(files.len(), 200, "最终应恰好剩 200 个新增键");
}

// ---------------------------------------------------------------------------
// ③ safe_rel_path 保留名/尾点/上标 + 单条坏路径/坏落盘不连坐
// ---------------------------------------------------------------------------

#[test]
fn safe_rel_path_rejects_reserved_trailing_dot_space_and_superscripts() {
    let bad = [
        "NUL/x.jpg",
        "nul.jpg",
        "a /b.jpg",
        "a./b.jpg",
        "CON.jpg",
        "CON",
        "COM¹/x.jpg",
        "LPT²/y.png",
        "com³.jpg",
        "PRN/a.jpg",
        "AUX.jpg",
        "LPT1.bmp",
        "COM9.jpg",
        "CON.foo.jpg",
        "a /sub/b.jpg",
        "sub /b.jpg",
        "a//b.jpg",
        "../a.jpg",
        "a\\b.jpg",
        "C:/a.jpg",
        ".hidden/a.jpg",
    ];
    for p in bad {
        assert!(safe_rel_path(p).is_err(), "safe_rel_path 应拒绝：{p}");
    }
    for ok in [
        "项目/2026-12/1号楼/照片_1.jpg",
        "COM10/x.jpg",
        "LPT0/x.jpg",
        "console/a.jpg",
        "normal name.jpg",
        "项目/com普通.jpg",
    ] {
        assert!(safe_rel_path(ok).is_ok(), "safe_rel_path 不应误拒：{ok}");
    }
}

#[test]
fn bad_paths_and_local_materialize_failures_do_not_abort_photo_sync() {
    let dir = tmp("audit-photo-isolate-");
    let id_c = DeviceIdentity::generate().unwrap();
    let id_s = DeviceIdentity::generate().unwrap();

    // ---- A. 服务端 serve_manifest 直接收到含坏路径的 client_entries：跳过坏条，拉好条。 ----
    let srv_root = dir.path().join("srv_a");
    let photos_s = srv_root.join("photos");
    let blobs_s = BlobStore::new(&srv_root.join("blobs")).unwrap();
    fs::create_dir_all(&photos_s).unwrap();

    let good_bytes = b"good-photo-pulled-from-client".repeat(100);
    let good_hash = sha256_arr(&good_bytes);
    let bad_only_bytes = b"never-fetch-this-bad-path-payload";
    let bad_only_hash = sha256_arr(bad_only_bytes);

    let client_entries = vec![
        PhotoEntry {
            path: "NUL/x.jpg".into(),
            size: bad_only_bytes.len() as u64,
            hash: bad_only_hash,
        },
        PhotoEntry {
            path: "a./b.jpg".into(),
            size: bad_only_bytes.len() as u64,
            hash: bad_only_hash,
        },
        PhotoEntry {
            path: "COM¹/x.jpg".into(),
            size: bad_only_bytes.len() as u64,
            hash: bad_only_hash,
        },
        PhotoEntry {
            path: "项目/good.jpg".into(),
            size: good_bytes.len() as u64,
            hash: good_hash,
        },
    ];

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let s_keys = id_s.keys.clone();
    let c_dev = id_c.device_id();
    let photos_s_clone = photos_s.clone();
    let srv_handle = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &s_keys, Some(c_dev)).unwrap();
        serve_manifest(Some(&blobs_s), &photos_s_clone, &mut conn, client_entries, &BTreeSet::new())
    });
    let mut conn = Connection::connect(&addr, &id_c.keys, Some(id_s.device_id())).unwrap();
    // 对端（客户端侧）响应协议：先收服务端清单，然后应答 BlobWant 直到服务端 PhotoPhaseDone。
    match conn.recv().unwrap() {
        Message::PhotoManifest { .. } => {}
        other => panic!("期望服务端 PhotoManifest，收到 {other:?}"),
    }
    let mut wanted_bad = false;
    loop {
        match conn.recv().unwrap() {
            Message::BlobWant { hash, chunk } => {
                if hash == bad_only_hash {
                    wanted_bad = true;
                }
                let start = chunk as usize * CHUNK_SIZE;
                let end = (start + CHUNK_SIZE).min(good_bytes.len());
                let data = good_bytes[start..end].to_vec();
                conn.send(&Message::BlobChunk { hash, chunk, data }).unwrap();
            }
            Message::PhotoPhaseDone => break,
            other => panic!("期望 BlobWant 或 PhotoPhaseDone，收到 {other:?}"),
        }
    }
    drop(conn);
    let srv_res = srv_handle.join().unwrap().expect("serve_manifest 应成功");
    assert!(!wanted_bad, "坏路径条目绝不能触发网络 BlobWant 拉取");
    assert_eq!(srv_res.skipped, 3, "3 条非法路径应计入 skipped: {srv_res:?}");
    assert_eq!(srv_res.pulled, 1, "同批唯一合法照片应正常拉取落盘: {srv_res:?}");
    assert!(srv_res.first_error.is_some());
    assert_eq!(
        fs::read(photos_s.join("项目/good.jpg")).unwrap(),
        good_bytes,
        "同批合法照片不受坏路径连坐，必须正常落盘"
    );
    assert!(!photos_s.join("NUL").exists());

    // ---- B. 真实 client_sync_with_photos 连假服务端：远端含 2 条坏路径 + 2 条本地落盘必败但协议合法的条目 ----
    let cli_root = dir.path().join("cli_b");
    let photos_c = cli_root.join("photos");
    let blobs_c = BlobStore::new(&cli_root.join("blobs")).unwrap();
    fs::create_dir_all(photos_c.join("项目")).unwrap();
    // 预置普通文件 blocker（无图片扩展名，不进清单）：让 `项目/blocker/xxx.jpg` 的父路径是文件而非目录，
    // 使 materialize_blob 确定性失败（覆盖网络段 materialize 失败 + deferred_local 段失败）。
    fs::write(photos_c.join("项目/blocker"), b"not-a-directory").unwrap();

    let net_good = b"client-pulled-good-net-photo".repeat(200);
    let local_good = b"client-local-deferred-good-photo".repeat(200);
    let local_fail = b"local-deferred-blocked-photo".repeat(100);
    blobs_c.put_bytes(&local_good).unwrap();
    blobs_c.put_bytes(&local_fail).unwrap();

    let remote_entries = vec![
        PhotoEntry {
            path: "NUL/x.jpg".into(),
            size: 10,
            hash: sha256_arr(bad_only_bytes),
        },
        PhotoEntry {
            path: "COM¹/x.jpg".into(),
            size: 10,
            hash: sha256_arr(bad_only_bytes),
        },
        PhotoEntry {
            path: "项目/blocker/blocked_net.jpg".into(),
            size: local_fail.len() as u64,
            hash: sha256_arr(&local_fail), // 已在 blobs_c → 走 deferred_local 失败分支
        },
        PhotoEntry {
            path: "项目/good_net.jpg".into(),
            size: net_good.len() as u64,
            hash: sha256_arr(&net_good), // 不在 blobs_c → 走网络拉取后 materialize
        },
        PhotoEntry {
            path: "项目/blocker/blocked_local2.jpg".into(),
            size: local_good.len() as u64,
            hash: sha256_arr(b"another-blocked-bytes"),
        },
        PhotoEntry {
            path: "项目/good_local.jpg".into(),
            size: local_good.len() as u64,
            hash: sha256_arr(&local_good),
        },
    ];
    // 让第 5 条也走「网络拉取后在 materialize 落盘时失败」（它的字节服务端有，客户端 blobs 还没有）。
    let blocked_net_bytes = b"another-blocked-bytes".to_vec();
    let remote_entries = {
        let mut r = remote_entries;
        r[4].size = blocked_net_bytes.len() as u64;
        r[4].hash = sha256_arr(&blocked_net_bytes);
        r
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let fake_s_keys = id_s.keys.clone();
    let fake_c_dev = id_c.device_id();
    let net_good_hash = sha256_arr(&net_good);
    let blocked_net_hash = sha256_arr(&blocked_net_bytes);
    let net_good_srv = net_good.clone();
    let blocked_net_srv = blocked_net_bytes.clone();
    let fake_srv = std::thread::spawn(move || -> Result<(), String> {
        let mut conn = Connection::accept(&listener, &fake_s_keys, Some(fake_c_dev)).unwrap();
        loop {
            match conn.recv()? {
                Message::PhotoManifest { .. } => {
                    conn.send(&Message::PhotoManifest {
                        entries: remote_entries.clone(),
                    })?;
                    // 服务端主动拉取阶段没有要拉的就直接发 PhotoPhaseDone。
                    conn.send(&Message::PhotoPhaseDone)?;
                }
                Message::BlobWant { hash, chunk } => {
                    let src = if hash == net_good_hash {
                        &net_good_srv
                    } else if hash == blocked_net_hash {
                        &blocked_net_srv
                    } else {
                        return Err(format!("收到意料外 BlobWant：{}", hex(&hash)));
                    };
                    let start = chunk as usize * CHUNK_SIZE;
                    let end = (start + CHUNK_SIZE).min(src.len());
                    conn.send(&Message::BlobChunk {
                        hash,
                        chunk,
                        data: src[start..end].to_vec(),
                    })?;
                }
                Message::BlobDone { .. } | Message::Ping => {}
                Message::PhotoPhaseDone => break,
                other => return Err(format!("假服务端收到意外消息：{other:?}")),
            }
        }
        Ok(())
    });

    let mut conn = Connection::connect(&addr, &id_c.keys, Some(id_s.device_id())).unwrap();
    let cli_res = client_sync_photos(&mut conn, &photos_c, &blobs_c, &BTreeSet::new());
    drop(conn);
    fake_srv.join().unwrap().expect("假服务端协议流应完整同步收尾");
    let res = cli_res.expect("存在坏路径/落盘失败条目时整轮照片同步不应 Err");
    assert_eq!(res.skipped, 4, "2 条坏路径 + 2 条单条落盘失败都应计入 skipped: {res:?}");
    assert_eq!(res.pulled, 2, "2 张正常照片应照常拉取/补齐: {res:?}");
    assert!(res.first_error.is_some());
    assert_eq!(fs::read(photos_c.join("项目/good_net.jpg")).unwrap(), net_good);
    assert_eq!(fs::read(photos_c.join("项目/good_local.jpg")).unwrap(), local_good);
    assert!(!blobs_c.has(&sha256_hex(bad_only_bytes)), "坏路径对象不应被无谓下载");
}

// ---------------------------------------------------------------------------
// ④ Windows junction / reparse point 扫描、墓碑删除、materialize 不越界
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn run_cmd_raw(raw: String) -> std::process::Output {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // raw_arg 原样拼接命令行：普通 .arg() 会把内层双引号转义成 \"，而 cmd.exe 不识别反斜杠转义引号。
    std::process::Command::new("cmd")
        .raw_arg(raw)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .expect("执行 cmd 失败")
}

#[cfg(windows)]
fn make_junction(link: &Path, target: &Path) {
    let out = run_cmd_raw(format!("/C mklink /J \"{}\" \"{}\"", link.display(), target.display()));
    assert!(
        out.status.success(),
        "创建 junction 失败：{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        decode_gbk_lossy(&out.stderr),
    );
}

#[cfg(windows)]
fn remove_junction(link: &Path) {
    let out = run_cmd_raw(format!("/C rmdir \"{}\"", link.display()));
    assert!(
        out.status.success(),
        "移除 junction 失败 {}：{}{}",
        link.display(),
        String::from_utf8_lossy(&out.stdout),
        decode_gbk_lossy(&out.stderr),
    );
}

#[cfg(windows)]
fn decode_gbk_lossy(bytes: &[u8]) -> String {
    // 诊断辅助：用系统代码页 API 把 GBK 错误输出转 UTF-8，避免中文乱码影响排障。
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MultiByteToWideChar(
            cp: u32,
            flags: u32,
            src: *const u8,
            srclen: i32,
            dst: *mut u16,
            dstlen: i32,
        ) -> i32;
    }
    if bytes.is_empty() {
        return String::new();
    }
    unsafe {
        let need = MultiByteToWideChar(936, 0, bytes.as_ptr(), bytes.len() as i32, std::ptr::null_mut(), 0);
        if need <= 0 {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        let mut wide = vec![0u16; need as usize];
        let got = MultiByteToWideChar(936, 0, bytes.as_ptr(), bytes.len() as i32, wide.as_mut_ptr(), need);
        if got <= 0 {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        wide.truncate(got as usize);
        String::from_utf16_lossy(&wide)
    }
}

#[cfg(windows)]
#[test]
fn junction_never_scanned_deleted_or_written_through() {
    let dir = tmp("audit-junction-");
    let outside = dir.path().join("outside");
    fs::create_dir_all(outside.join(".thumbs")).unwrap();
    let secret_bytes = b"external-real-file-must-survive-tombstone".repeat(50);
    fs::write(outside.join("secret.jpg"), &secret_bytes).unwrap();
    fs::write(outside.join(".thumbs/secret_w450.jpg"), b"outside-thumb").unwrap();

    let photos_root = dir.path().join("photos");
    fs::create_dir_all(&photos_root).unwrap();
    fs::write(photos_root.join("normal.jpg"), b"normal-local-photo").unwrap();
    fs::create_dir_all(photos_root.join("sub")).unwrap();

    let link1 = photos_root.join("link");
    let link2 = photos_root.join("sub/j");
    make_junction(&link1, &outside);
    make_junction(&link2, &outside);

    let blobs = BlobStore::new(&dir.path().join("blobs")).unwrap();
    let hash_hex = sha256_hex(&secret_bytes);

    // 1) collect_manifest：junction 不递归扫描；即便墓碑同时有「带 junction 位置」和「全局内容」两种写法，也绝不删外部文件。
    let mut tombs = PhotoTombstones::new();
    tombs.insert(("link/secret.jpg".to_string(), hash_hex.clone()));
    tombs.insert((String::new(), hash_hex.clone()));
    let scan = collect_manifest(&photos_root, &blobs, &tombs).unwrap();
    assert!(
        scan.entries.iter().all(|e| !e.path.contains("secret") && !e.path.starts_with("link") && !e.path.starts_with("sub/")),
        "清单绝不能包含 junction 内的外部文件：{:?}",
        scan.entries
    );
    assert!(
        scan.entries.iter().any(|e| e.path == "normal.jpg"),
        "照片根目录下的正常文件仍应正常收集"
    );
    assert_eq!(
        fs::read(outside.join("secret.jpg")).unwrap(),
        secret_bytes,
        "有对应墓碑时也不允许顺着 junction 删除外部真实文件"
    );
    assert!(
        outside.join(".thumbs/secret_w450.jpg").is_file(),
        "外部目录的缩略图也不应被越界清理"
    );

    // 2) materialize_blob：目标父路径是 junction（一层与多层嵌套）时必须拒绝且不在外部生成文件。
    let evil_bytes = b"evil-bytes-should-never-reach-outside".repeat(20);
    let evil_hash = sha256_arr(&evil_bytes);
    blobs.put_bytes(&evil_bytes).unwrap();
    for rel in ["link/evil.jpg", "sub/j/evil2.jpg"] {
        let entry = PhotoEntry {
            path: rel.to_string(),
            size: evil_bytes.len() as u64,
            hash: evil_hash,
        };
        let res = materialize_blob(&blobs, &photos_root, &entry, &BTreeSet::new());
        assert!(res.is_err(), "往 junction 子路径落盘必须被拒绝：{rel}");
    }
    assert!(!outside.join("evil.jpg").exists(), "外部目录不得出现被写穿的 evil.jpg");
    assert!(!outside.join("evil2.jpg").exists(), "嵌套 junction 外部目录不得被写穿");

    // 清理：先用 cmd rmdir 只移除 junction 本身，确认外部目标内容仍完好后，再交给 TempDir 清理临时根。
    remove_junction(&link1);
    remove_junction(&link2);
    assert_eq!(fs::read(outside.join("secret.jpg")).unwrap(), secret_bytes);
}

// ---------------------------------------------------------------------------
// ⑤ 1.4 MiB 单条 Op 双向同步送达、seq+1 跟上；超 MAX_OP_RECORD_BYTES 拒绝且后续正常
// ---------------------------------------------------------------------------

#[test]
fn op_1_4mib_syncs_both_directions_and_seq_continues_after_rejected_oversize() {
    let dir = tmp("audit-big-op-");
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let mut a = open_node(&dir.path().join("a"), &id_a);
    let b = open_node(&dir.path().join("b"), &id_b);
    let dev_a = DeviceId::from_bytes(id_a.device_id());

    // A 写 seq=1：约 1.4 MiB 单条（> MAX_BATCH_BYTES 1 MiB，< MAX_OP_RECORD_BYTES 1.8 MB）。
    let big1 = "a".repeat(1_400_000);
    assert!((1 << 20) < big1.len() && big1.len() < MAX_OP_RECORD_BYTES);
    a.save_ledger_edit("fire:big1", &ledger_edit(&big1)).unwrap();
    assert_eq!(head_seq_for(&a, dev_a), 1);

    // 第 1 轮：A 作客户端推给 B（覆盖 client PushOps batch_records → 服务端单批 1 条 1.4 MiB 接收 apply_remote_op）。
    let (c1, s1, a_store, b_store) = run_op_sync(a, b, &id_a, &id_b, None);
    assert!(c1.is_ok(), "1.4 MiB 推送客户端应成功: {c1:?}");
    assert!(s1.is_ok(), "1.4 MiB 推送服务端应成功: {s1:?}");
    let mut a = a_store;
    let b = b_store;
    assert_eq!(b.op_count().unwrap(), 1);
    assert_eq!(head_seq_for(&b, dev_a), 1, "B 应收到 A 的 seq=1");
    assert_eq!(b.heads().unwrap(), a.heads().unwrap(), "第 1 轮后两端链头一致");

    // A 本地尝试写 2 MB 超限 Op → 拒绝、op_log 不增、不占 seq。
    let too_big = "z".repeat(MAX_OP_RECORD_BYTES + 50_000);
    assert!(a.save_ledger_edit("fire:too-big", &ledger_edit(&too_big)).is_err());
    assert_eq!(a.op_count().unwrap(), 1);
    assert_eq!(head_seq_for(&a, dev_a), 1);

    // A 再写 1.4 MiB（seq 应为 2，紧接 1）与一条小 Op（seq=3），验证 seq+1 连续跟上。
    let big2 = "b".repeat(1_450_000);
    a.save_ledger_edit("fire:big2", &ledger_edit(&big2)).unwrap();
    assert_eq!(head_seq_for(&a, dev_a), 2, "被拒超限写不占 seq，下一条大 Op 应为 seq=2");
    a.save_ledger_edit("fire:small3", &ledger_edit("后续正常小备注")).unwrap();
    assert_eq!(head_seq_for(&a, dev_a), 3, "后续小 Op seq 应为 3");

    // 第 2 轮：B 作客户端从 A 拉取 seq=2、3（覆盖服务端 WantOps batch_records → OpsBatch 单批 1 条大 Op 发送与接收）。
    let (c2, s2, b_final, a_final) = run_op_sync(b, a, &id_b, &id_a, None);
    assert!(c2.is_ok(), "拉取含 1.4 MiB 单条 OpsBatch 应成功: {c2:?}");
    assert!(s2.is_ok(), "服务端发送 1.4 MiB 单条 OpsBatch 应成功: {s2:?}");
    let st_c2 = c2.unwrap();
    assert_eq!(st_c2.pulled, 2, "B 应新拉到 seq=2（1.45MB 大条）与 seq=3 共 2 条");
    assert_eq!(b_final.op_count().unwrap(), 3);
    assert_eq!(head_seq_for(&b_final, dev_a), 3);
    assert_eq!(b_final.heads().unwrap(), a_final.heads().unwrap(), "第 2 轮后两端链头完全一致");

    // 验证完整内容逐字节一致（收端确实按正常单条应用了 1.4 MiB 的 Op）。
    let got_big2 = b_final.ledger_edit("fire:big2").unwrap().unwrap();
    assert_eq!(got_big2.remark.len(), big2.len());
    assert_eq!(got_big2.remark, big2);
}

// ---------------------------------------------------------------------------
// ⑥ 快照 entities.ndjson 超大 / 读取失败显式报错且不写 .snapshot-applied；纯新库兼容
// ---------------------------------------------------------------------------

#[test]
fn snapshot_oversized_entities_fails_without_marker() {
    let dir = tmp("audit-snap-oversize-");
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let a_root = dir.path().join("a");
    let b_root = dir.path().join("b");
    fs::create_dir_all(a_root.join("import")).unwrap();
    fs::create_dir_all(b_root.join("import")).unwrap();

    // MAX_SNAPSHOT_FILE = 16 MiB，写 16 MiB + 1 KiB 超限主基线。
    let oversized = vec![b'x'; 16 * 1024 * 1024 + 1024];
    fs::write(a_root.join("import/entities.ndjson"), &oversized).unwrap();

    let mut a = open_node(&a_root, &id_a);
    a.add_inspection(&itm_store::InspectionEntry {
        id: "ins-snap-1".into(),
        project: "P".into(),
        building: "B".into(),
        month: "2026-12".into(),
        date: "2026-12-20".into(),
        handling: "正常".into(),
    })
    .unwrap();
    let b = open_node(&b_root, &id_b);

    let b_import = b_root.join("import");
    let (c_res, s_res, b_after, _a_after) = run_op_sync(b, a, &id_b, &id_a, Some(b_import.clone()));
    assert!(s_res.is_err(), "主基线超限服务端必须显式返回 Err，而非静默跳过: {s_res:?}");
    let c_err = c_res.expect_err("客户端必须收到错误并返回 Err");
    assert!(c_err.contains("entities.ndjson"), "客户端错误应指明主基线问题：{c_err}");
    assert!(!b_import.join(".snapshot-applied").exists(), "失败时绝不写 .snapshot-applied");
    assert!(!b_import.join("entities.ndjson").exists(), "失败时客户端不应落位主基线");
    assert_eq!(b_after.op_count().unwrap(), 0, "快照失败时本地库不应合并半截数据");
}

#[cfg(windows)]
#[test]
fn snapshot_unreadable_entities_io_error_fails_then_retry_succeeds() {
    use std::os::windows::fs::OpenOptionsExt;
    // const FILE_SHARE_NONE = 0：独占打开阻止任何后续读取句柄打开文件。
    const SHARE_MODE_EXCLUSIVE: u32 = 0;

    let dir = tmp("audit-snap-ioerr-");
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let a_root = dir.path().join("a");
    let b_root = dir.path().join("b");
    fs::create_dir_all(a_root.join("import")).unwrap();
    fs::create_dir_all(b_root.join("import")).unwrap();
    let baseline = b"{\"entity\":\"baseline-row\"}\n";
    fs::write(a_root.join("import/entities.ndjson"), baseline).unwrap();

    let mut a = open_node(&a_root, &id_a);
    a.add_inspection(&itm_store::InspectionEntry {
        id: "ins-snap-2".into(),
        project: "P".into(),
        building: "B".into(),
        month: "2026-12".into(),
        date: "2026-12-20".into(),
        handling: "正常".into(),
    })
    .unwrap();

    // 用独占句柄让 send_snapshot 计算 entities.ndjson 哈希时 File::open 失败（IO 错误）。
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true);
    opts.share_mode(SHARE_MODE_EXCLUSIVE);
    let lock_handle = opts.open(a_root.join("import/entities.ndjson")).unwrap();

    let b = open_node(&b_root, &id_b);
    let b_import = b_root.join("import");
    let (c_res, s_res, b_fail, a_keep) = run_op_sync(b, a, &id_b, &id_a, Some(b_import.clone()));
    assert!(s_res.is_err(), "entities.ndjson 哈希读取 IO 失败服务端必须返回 Err: {s_res:?}");
    assert!(c_res.is_err(), "客户端快照失败必须返回 Err: {c_res:?}");
    assert!(!b_import.join(".snapshot-applied").exists(), "IO 失败时绝不写 .snapshot-applied");
    assert!(!b_import.join("entities.ndjson").exists(), "IO 失败时主基线不得落位");
    assert_eq!(b_fail.op_count().unwrap(), 0);

    // 释放占用后重试：可正常拉到基线并写入 .snapshot-applied 标记。
    drop(lock_handle);
    let (c_ok, s_ok, _b_ok, _a_ok) = run_op_sync(b_fail, a_keep, &id_b, &id_a, Some(b_import.clone()));
    assert!(c_ok.is_ok() && s_ok.is_ok(), "释放占用后重试快照应成功: {c_ok:?} {s_ok:?}");
    assert_eq!(fs::read(b_import.join("entities.ndjson")).unwrap(), baseline);
    assert!(b_import.join(".snapshot-applied").is_file(), "完整落位后才写 .snapshot-applied");
}

#[test]
fn snapshot_without_entities_still_marks_applied_and_does_not_rep_pull() {
    let dir = tmp("audit-snap-no-baseline-");
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let a_root = dir.path().join("a");
    let b_root = dir.path().join("b");
    // 纯新建库：服务端根本没有 import/entities.ndjson（甚至没有 import 目录）。
    let mut a = open_node(&a_root, &id_a);
    a.add_inspection(&itm_store::InspectionEntry {
        id: "ins-new-1".into(),
        project: "P".into(),
        building: "B".into(),
        month: "2026-12".into(),
        date: "2026-12-20".into(),
        handling: "正常".into(),
    })
    .unwrap();
    let b = open_node(&b_root, &id_b);
    let b_import = b_root.join("import");

    let (c1, s1, b, a) = run_op_sync(b, a, &id_b, &id_a, Some(b_import.clone()));
    assert!(c1.is_ok() && s1.is_ok(), "纯新建库快照接管应成功: {c1:?} {s1:?}");
    assert_eq!(b.op_count().unwrap(), 1);
    assert_eq!(c1.unwrap().snapshot_merged, 1);
    assert!(
        b_import.join(".snapshot-applied").is_file(),
        "对端确实没有 entities.ndjson 时保留既有优化：写 .snapshot-applied 防每次重拉"
    );

    // 第二轮：不应重复拉快照（snapshot_merged == 0 且同步正常完成）。
    let (c2, s2, _b, _a) = run_op_sync(b, a, &id_b, &id_a, Some(b_import.clone()));
    assert!(c2.is_ok() && s2.is_ok());
    assert_eq!(c2.unwrap().snapshot_merged, 0, "有 .snapshot-applied 后不得重拉快照");
}
