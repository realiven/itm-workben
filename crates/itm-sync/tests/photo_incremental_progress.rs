//! 照片同步「真实增量 + 真实进度口径」回归测试（针对只改一条记录却显示同步几百 MB 照片的问题）：
//! - 双方照片一致、只改文字记录时：不推送任何「同步照片」假进度；
//! - 只新增 1 张照片时：进度分母 total / bytes_total 只算这 1 张（不是全部照片总量），
//!   done 在一整张完整传完后才 +1，结束样本 bytes_done == bytes_total；
//! - 哈希缓存生效后改文件内容能自动失效重算，不会用旧哈希漏同步。

use itm_store::{InspectionEntry, Store};
use itm_sync::blob::BlobStore;
use itm_sync::identity::DeviceIdentity;
use itm_sync::photosync::collect_manifest;
use itm_sync::replica::{client_sync_with_progress, serve_once_with_progress, SyncProgress};
use itm_sync::transport::Connection;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

fn tmp() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new().prefix("photo-incr-").tempdir_in(base).unwrap()
}

fn open_node(root: &Path, identity: &DeviceIdentity) -> Store {
    std::fs::create_dir_all(root).unwrap();
    let mut store = Store::open(&root.join("itm.db")).unwrap();
    store.enable_sync(Box::new(identity.keys.clone())).unwrap();
    store
}

fn add_rec(store: &mut Store, id: &str) {
    store.add_inspection(&InspectionEntry {
        id: id.into(), project: "P".into(), building: "B".into(),
        month: "2026-12".into(), date: "2026-12-23".into(), handling: "".into(),
    }).unwrap();
}

fn write_photo(root: &Path, rel: &str, bytes: &[u8]) -> PathBuf {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, bytes).unwrap();
    p
}

fn run_sync_round(
    mut a: Store, mut b: Store,
    id_a: &DeviceIdentity, id_b: &DeviceIdentity,
    photos_a: &Path, blobs_a: &BlobStore,
    blobs_b: &BlobStore,
) -> (Store, Store, Vec<SyncProgress>, Vec<SyncProgress>) {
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
        serve_once_with_progress(&mut b, Some(&blobs_b), &mut conn, 0, "", None, Some(&mut cb)).unwrap();
        b
    });
    let mut conn = Connection::connect(&addr, &id_a.keys, Some(id_b.device_id())).unwrap();
    {
        let mut cb = |p: &SyncProgress| samples_a.lock().unwrap().push(p.clone());
        client_sync_with_progress(&mut a, &mut conn, None, photos_a, blobs_a, &mut cb).unwrap();
    }
    let b_back = server.join().unwrap();
    let va = samples_a.lock().unwrap().clone();
    let vb = samples_b.lock().unwrap().clone();
    (a, b_back, va, vb)
}

#[test]
fn only_photo_deltas_report_progress_with_exact_totals() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let root_a = dir.path().join("a");
    let root_b = dir.path().join("b");
    let photos_a = root_a.join("photos");
    let photos_b = root_b.join("photos");
    let blobs_a = BlobStore::new(&root_a.join("blobs")).unwrap();
    let blobs_b = BlobStore::new(&root_b.join("blobs")).unwrap();
    let mut a = open_node(&root_a, &id_a);
    let mut b = open_node(&root_b, &id_b);

    // 初始 5 张照片，完成首轮同步让两端照片完全一致。
    for i in 0..5 {
        let bytes = format!("existing-photo-{i}-payload").into_bytes();
        write_photo(&photos_a, &format!("proj/2026-12/t{i}/p{i}.jpg"), &bytes);
    }
    let (ra, rb, _, _) = run_sync_round(a, b, &id_a, &id_b, &photos_a, &blobs_a, &blobs_b);
    a = ra; b = rb;
    assert!(photos_a.join(".photo-hash-cache").is_file(), "首轮扫描后应生成哈希缓存加速文件");

    // 第 2 轮：只改一条文字检查记录（不增删照片）——两端都不应出现「同步照片」进度回调。
    add_rec(&mut a, "text-change-only");
    let (ra, rb, sa2, sb2) = run_sync_round(a, b, &id_a, &id_b, &photos_a, &blobs_a, &blobs_b);
    a = ra; b = rb;
    assert!(sa2.iter().any(|s| s.phase == "推送记录"), "第 2 轮应有记录推送进度");
    assert!(sa2.iter().all(|s| s.phase != "同步照片"),
        "只改文字记录、照片无变化时不应推送任何「同步照片」进度: {sa2:?}");
    assert!(sb2.iter().all(|s| s.phase != "同步照片"),
        "只改文字记录时服务端也不应推送「同步照片」假进度: {sb2:?}");

    // 第 3 轮：客户端只新增 1 张照片（2.5 个 chunk，跨分块），发送进度分母只能是这 1 张而非全部 6 张。
    let new_bytes: Vec<u8> = (0..(itm_sync::blob::CHUNK_SIZE * 2 + 123))
        .map(|i| (i % 239) as u8).collect();
    write_photo(&photos_a, "proj/2026-12/t9/new_only.jpg", &new_bytes);
    let (ra, rb, sa3, sb3) = run_sync_round(a, b, &id_a, &id_b, &photos_a, &blobs_a, &blobs_b);
    a = ra; b = rb;
    let photo_samples_a: Vec<&SyncProgress> = sa3.iter().filter(|s| s.phase == "同步照片").collect();
    assert!(!photo_samples_a.is_empty(), "有 1 张新照片待传时客户端应有照片发送进度");
    let last_a = photo_samples_a.last().unwrap();
    assert_eq!(last_a.total, 1, "对方只索要 1 张照片时分母必须是 1 张，不是本地全部 6 张: {last_a:?}");
    assert_eq!(last_a.done, 1, "整张照片全部块发完后 done 应为 1: {last_a:?}");
    assert_eq!(last_a.bytes_total, new_bytes.len() as u64, "字节分母只能是这张新照片的大小");
    assert_eq!(last_a.bytes_done, new_bytes.len() as u64, "传完后字节分子等于分母");
    // 服务端只拉这 1 张，服务端拉取进度同样分母为 1、字节精确。
    let pull_samples_b: Vec<&SyncProgress> = sb3.iter().filter(|s| s.phase == "同步照片").collect();
    assert!(!pull_samples_b.is_empty(), "服务端应报告本次拉取 1 张照片的进度");
    let last_b = pull_samples_b.last().unwrap();
    assert_eq!(last_b.total, 1, "服务端本次只差 1 张照片，分母应为 1: {last_b:?}");
    assert_eq!(last_b.bytes_total, new_bytes.len() as u64);
    assert_eq!(last_b.bytes_done, new_bytes.len() as u64);
    assert_eq!(std::fs::read(photos_b.join("proj/2026-12/t9/new_only.jpg")).unwrap(), new_bytes);

    // 第 4 轮：服务端新增 1 张照片，客户端拉取时字节分母只含这一张，不是全部 7 张的总量。
    let server_new = vec![77u8; itm_sync::blob::CHUNK_SIZE + 4321]; // 1.2 MB 跨 2 个分块
    write_photo(&photos_b, "proj/2026-12/t0/from_server.jpg", &server_new);
    let (_ra, _rb, sa4, _sb4) = run_sync_round(a, b, &id_a, &id_b, &photos_a, &blobs_a, &blobs_b);
    let photo_samples_a4: Vec<&SyncProgress> = sa4.iter().filter(|s| s.phase == "同步照片").collect();
    assert!(!photo_samples_a4.is_empty(), "客户端拉新照片应有照片进度");
    let last4 = photo_samples_a4.last().unwrap();
    assert_eq!(last4.total, 1, "客户端本次只差 1 张照片，total 必须等于 1（不是全部照片数）");
    assert_eq!(last4.done, 1);
    assert_eq!(last4.bytes_total, server_new.len() as u64, "字节分母只能是本次要拉的那张照片大小");
    assert_eq!(last4.bytes_done, server_new.len() as u64);
    // 跨 2 个分块时：收到第 1 块尚未传完整张时，done 不能提前 +1（修复原先 chunk==0 就计 1 张的问题）。
    for s in &photo_samples_a4 {
        if s.bytes_done < s.bytes_total {
            assert_eq!(s.done, 0, "第 1 张照片还没拉完所有块前 done 不应提前加 1: {s:?}");
        }
    }
    assert_eq!(std::fs::read(photos_a.join("proj/2026-12/t0/from_server.jpg")).unwrap(), server_new);
}

#[test]
fn hash_cache_invalidates_when_photo_file_changes() {
    let dir = tmp();
    let photos = dir.path().join("photos");
    let blobs = BlobStore::new(&dir.path().join("blobs")).unwrap();
    let p1 = write_photo(&photos, "p/2026-12/t/a.jpg", b"version-one-content");
    write_photo(&photos, "p/2026-12/t/b.jpg", b"other-photo-content");

    let s1 = collect_manifest(&photos, &blobs, &Default::default()).unwrap();
    assert_eq!(s1.entries.len(), 2);
    let s2 = collect_manifest(&photos, &blobs, &Default::default()).unwrap();
    assert_eq!(s1.entries, s2.entries, "缓存命中时两次清单（含哈希与大小）必须完全一致");

    // 直接改文件内容（长度变化必然触发 size 不匹配失效），重新扫描必须得到新哈希而不是旧缓存哈希。
    std::fs::write(&p1, b"version-two-content-changed-and-longer").unwrap();
    let s3 = collect_manifest(&photos, &blobs, &Default::default()).unwrap();
    assert_eq!(s3.entries.len(), 2);
    let old_a = s1.entries.iter().find(|e| e.path.ends_with("/a.jpg")).unwrap();
    let new_a = s3.entries.iter().find(|e| e.path.ends_with("/a.jpg")).unwrap();
    assert_ne!(old_a.hash, new_a.hash, "文件内容修改后哈希缓存必须失效并重新计算");
    assert_eq!(new_a.size, b"version-two-content-changed-and-longer".len() as u64);
}
