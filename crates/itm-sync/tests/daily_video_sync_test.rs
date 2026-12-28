//! 同步协议 v9：每日巡检本页视频同步与「非每日巡检目录视频绝不同步」边界回归测试。

use itm_store::Store;
use itm_sync::blob::BlobStore;
use itm_sync::identity::DeviceIdentity;
use itm_sync::photosync::{collect_manifest, is_daily_video_rel_path};
use itm_sync::protocol::PROTOCOL_VERSION;
use itm_sync::replica::{client_sync_with_progress, serve_once_with_progress};
use itm_sync::transport::Connection;
use std::net::TcpListener;
use std::path::{Path, PathBuf};

fn tmp() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new().prefix("daily-video-sync-").tempdir_in(base).unwrap()
}

fn open_node(root: &Path, identity: &DeviceIdentity) -> Store {
    std::fs::create_dir_all(root).unwrap();
    let mut store = Store::open(&root.join("itm.db")).unwrap();
    store.enable_sync(Box::new(identity.keys.clone())).unwrap();
    store
}

fn write_media(photos_root: &Path, rel: &str, bytes: &[u8]) -> PathBuf {
    let p = photos_root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, bytes).unwrap();
    p
}

#[test]
fn protocol_is_v9_and_rel_path_rule_enforced() {
    assert_eq!(PROTOCOL_VERSION, 9, "支持视频后同步协议必须升 v9");
    assert!(is_daily_video_rel_path("a78c2e25-d16c-5d1c-ace3-5591ad9faf0d/2026-12/daily-2026-12-20/现场1.mp4"));
    assert!(is_daily_video_rel_path("proj/2026-08/daily-2026-08-02/v.MOV"));
    // 楼栋目录、承租目录、非合法日期目录、深层路径全部拒绝
    assert!(!is_daily_video_rel_path("proj/2026-08/b8157dd1-cba3-5f64-8803-9e2e99865352/v.mp4"));
    assert!(!is_daily_video_rel_path("proj/2026-08/daily-2026-13-40/v.mp4"));
    assert!(!is_daily_video_rel_path("proj/2026-08/daily-2026-08-02/sub/v.mp4"));
    assert!(!is_daily_video_rel_path("../daily-2026-08-02/v.mp4"));
}

#[test]
fn daily_videos_sync_but_non_daily_videos_never_leave_or_arrive() {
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

    let video_bytes = make_video_like_bytes(200_123);
    write_media(&photos_a, "pid/2026-12/daily-2026-12-20/巡检视频.mp4", &video_bytes);
    write_media(&photos_a, "pid/2026-12/bldg-uuid-001/外部拷贝进楼栋的.mp4", b"foreign-building-video");

    // B 也放一段自己的本页视频（双向视频互传）
    let video_b_bytes = make_video_like_bytes(88_777);
    write_media(&photos_b, "pid/2026-12/daily-2026-12-21/对端视频.mov", &video_b_bytes);

    // 同步一轮
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let b_keys = id_b.keys.clone();
    let a_id = id_a.device_id();
    let pb = blobs_b.root().to_path_buf();
    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &b_keys, Some(a_id)).unwrap();
        let mut cb = |_p: &itm_sync::replica::SyncProgress| {};
        let blobs_b2 = BlobStore::new(&pb).unwrap();
        serve_once_with_progress(&mut b, Some(&blobs_b2), &mut conn, 0, "", None, Some(&mut cb)).unwrap();
        b
    });
    let mut conn = Connection::connect(&addr, &id_a.keys, Some(id_b.device_id())).unwrap();
    let mut cb = |_p: &itm_sync::replica::SyncProgress| {};
    client_sync_with_progress(&mut a, &mut conn, None, &photos_a, &blobs_a, &mut cb).unwrap();
    drop(conn);
    let _b = server.join().unwrap();

    // A 的本页视频到达 B 的本页目录，字节逐字节一致
    let dst_v = photos_b.join("pid/2026-12/daily-2026-12-20/巡检视频.mp4");
    assert!(dst_v.is_file(), "B 应收到每日巡检视频: {dst_v:?}");
    assert_eq!(std::fs::read(&dst_v).unwrap(), video_bytes, "视频原字节必须完全一致");

    // B 的本页视频也到达 A
    let dst_bv = photos_a.join("pid/2026-12/daily-2026-12-21/对端视频.mov");
    assert!(dst_bv.is_file(), "A 应收到 B 的每日巡检视频");
    assert_eq!(std::fs::read(&dst_bv).unwrap(), video_b_bytes);

    // 楼栋目录下的手工 mp4 绝不离开本机，也绝不在对端出现
    assert!(!photos_b.join("pid/2026-12/bldg-uuid-001/外部拷贝进楼栋的.mp4").exists(), "非本页目录视频绝不能同步到对端楼栋目录");
    assert!(photos_a.join("pid/2026-12/bldg-uuid-001/外部拷贝进楼栋的.mp4").is_file(), "原机外部文件不应被程序删除");

    // 收集清单确认 B 的扫描结果只含本页 daily 视频
    let scan_b = collect_manifest(&photos_b, &blobs_b, &Default::default()).unwrap();
    assert!(scan_b.entries.iter().any(|e| e.path == "pid/2026-12/daily-2026-12-20/巡检视频.mp4"));
}

fn make_video_like_bytes(len: usize) -> Vec<u8> {
    let mut out = b"\x00\x00\x00\x18ftypmp42".to_vec();
    while out.len() < len {
        out.push(((out.len() * 17) % 251) as u8);
    }
    out
}
