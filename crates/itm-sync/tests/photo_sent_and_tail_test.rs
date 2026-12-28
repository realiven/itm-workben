//! 回归测试：照片同步「双向发送统计」与「本地核对落盘收尾进度回调」。
//! - 本机把照片发给对方时，统计里必须记录发出张数与字节（修复发 1754 张却报 0 张的问题）；
//! - 对象库已有字节但目录缺文件时，本地核对落盘走「照片收尾」阶段回调并真实落盘文件。

use itm_store::Store;
use itm_sync::blob::BlobStore;
use itm_sync::identity::DeviceIdentity;
use itm_sync::replica::{client_sync_with_progress, serve_once_with_progress, SyncProgress};
use itm_sync::transport::Connection;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

fn tmp() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new().prefix("photo-sent-tail-").tempdir_in(base).unwrap()
}

fn open_node(root: &Path, identity: &DeviceIdentity) -> Store {
    std::fs::create_dir_all(root).unwrap();
    let mut store = Store::open(&root.join("itm.db")).unwrap();
    store.enable_sync(Box::new(identity.keys.clone())).unwrap();
    store
}

fn write_photo(photos_root: &Path, rel: &str, bytes: &[u8]) -> PathBuf {
    let p = photos_root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, bytes).unwrap();
    p
}

fn run_sync_round(
    mut a: Store, mut b: Store,
    id_a: &DeviceIdentity, id_b: &DeviceIdentity,
    photos_a: &Path, blobs_a: &BlobStore,
    _photos_b: &Path, blobs_b: &BlobStore,
) -> (Store, Store, Vec<SyncProgress>, Vec<SyncProgress>, itm_sync::replica::SyncStats, itm_sync::replica::SyncStats) {
    let samples_a: Arc<Mutex<Vec<SyncProgress>>> = Arc::new(Mutex::new(Vec::new()));
    let samples_b: Arc<Mutex<Vec<SyncProgress>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let b_keys = id_b.keys.clone();
    let a_id = id_a.device_id();
    let sb = Arc::clone(&samples_b);
    let pb_owned = blobs_b.root().to_path_buf();
    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &b_keys, Some(a_id)).unwrap();
        let mut cb = move |p: &SyncProgress| sb.lock().unwrap().push(p.clone());
        let blobs_b = BlobStore::new(&pb_owned).unwrap();
        let st = serve_once_with_progress(&mut b, Some(&blobs_b), &mut conn, 0, "", None, Some(&mut cb)).unwrap();
        (b, st)
    });
    let mut conn = Connection::connect(&addr, &id_a.keys, Some(id_b.device_id())).unwrap();
    let sa_a = samples_a.clone();
    let st_a = {
        let mut cb = move |p: &SyncProgress| sa_a.lock().unwrap().push(p.clone());
        client_sync_with_progress(&mut a, &mut conn, None, photos_a, blobs_a, &mut cb).unwrap()
    };
    drop(conn);
    let (b_back, st_b) = server.join().unwrap();
    let va = samples_a.lock().unwrap().clone();
    let vb = samples_b.lock().unwrap().clone();
    (a, b_back, va, vb, st_a, st_b)
}

#[test]
fn sent_photo_counts_and_bytes_are_reported_both_directions() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let root_a = dir.path().join("a");
    let root_b = dir.path().join("b");
    let photos_a = root_a.join("photos");
    let photos_b = root_b.join("photos");
    let blobs_a = BlobStore::new(&root_a.join("blobs")).unwrap();
    let blobs_b = BlobStore::new(&root_b.join("blobs")).unwrap();
    let a = open_node(&root_a, &id_a);
    let b = open_node(&root_b, &id_b);

    // A 独有 3 张照片，B 独有 2 张，双向互推
    for i in 0..3 {
        write_photo(&photos_a, &format!("pid/2026-12/daily-2026-12-01/a{i}.jpg"), format!("from-a-{i}-").repeat(100).as_bytes());
    }
    for i in 0..2 {
        write_photo(&photos_b, &format!("pid/2026-12/daily-2026-12-0{}/b{i}.jpg", i + 1), format!("from-b-{i}-").repeat(120).as_bytes());
    }

    let (_a, _b, sa, sb, sta, stb) = run_sync_round(a, b, &id_a, &id_b, &photos_a, &blobs_a, &photos_b, &blobs_b);
    assert_eq!(sta.photos_sent, 3, "A 应记录发给 B 的 3 张照片，实际: {}", sta.photos_sent);
    assert_eq!(sta.photos_pulled, 2, "A 应拉到 B 的 2 张照片，实际: {}", sta.photos_pulled);
    assert!(sta.bytes_sent > 0, "A 发给 B 的字节数必须大于 0（修复发送字节漏记）");
    assert!(sta.bytes_received > 0, "A 收到的字节数必须大于 0");

    // B 作为服务端：发给 A 的 2 张（客户端 BlobWant 分支）+ 从 A 拉到的 3 张
    assert_eq!(stb.photos_sent, 2, "服务端 B 应记录发给客户端 A 的 2 张照片，实际: {}", stb.photos_sent);
    assert_eq!(stb.photos_pulled, 3, "服务端 B 应记录从 A 拉到的 3 张照片，实际: {}", stb.photos_pulled);
    assert!(stb.bytes_sent > 0, "服务端 B 发送字节数也必须统计");
    assert!(stb.bytes_received > 0);

    for root in [&photos_a, &photos_b] {
        for i in 0..3 {
            assert!(root.join(format!("pid/2026-12/daily-2026-12-01/a{i}.jpg")).is_file());
        }
        for i in 0..2 {
            assert!(root.join(format!("pid/2026-12/daily-2026-12-0{}/b{i}.jpg", i + 1)).is_file());
        }
    }
    assert!(sa.iter().any(|s| s.phase == "同步照片"), "客户端应有同步照片回调");
    assert!(sb.iter().any(|s| s.phase == "同步照片"), "服务端应有同步照片回调");
}

#[test]
fn local_materialize_only_emits_tail_progress_and_writes_files() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let root_a = dir.path().join("a");
    let root_b = dir.path().join("b");
    let photos_a = root_a.join("photos");
    let photos_b = root_b.join("photos");
    let blobs_a = BlobStore::new(&root_a.join("blobs")).unwrap();
    let blobs_b = BlobStore::new(&root_b.join("blobs")).unwrap();
    let a = open_node(&root_a, &id_a);
    let b = open_node(&root_b, &id_b);

    // 场景：A 有文件 x.jpg，B 的 blobs 对象库里已有同 hash 字节，但 B 的 photos 目录里没有 x.jpg 文件。
    // 这样 B 拉取差集 bytes_total=0，不会走网络，但需要在本地补齐文件 → 必须回调「照片收尾」。
    let content = b"shared-blob-bytes-for-local-tail-materialize";
    write_photo(&photos_a, "pid/2026-12/daily-2026-12-05/local_tail.jpg", content);
    blobs_b.put_bytes(content).unwrap();

    let (_a, _b, _sa, sb, _sta, stb) = run_sync_round(a, b, &id_a, &id_b, &photos_a, &blobs_a, &photos_b, &blobs_b);
    let tail_samples: Vec<&SyncProgress> = sb.iter().filter(|s| s.phase == "照片收尾").collect();
    assert!(!tail_samples.is_empty(), "本地补落盘必须发出「照片收尾」进度回调，实际样本: {sb:?}");
    let last_tail = tail_samples.last().unwrap();
    assert_eq!(last_tail.total, 1);
    assert_eq!(last_tail.done, 1);
    assert_eq!(last_tail.bytes_total, 0, "本地核对落盘不应伪造网络字节分母");
    assert_eq!(std::fs::read(photos_b.join("pid/2026-12/daily-2026-12-05/local_tail.jpg")).unwrap(), content);
    assert!(stb.photos_pulled >= 1, "本地补齐落盘计入本地补齐张数");
}
