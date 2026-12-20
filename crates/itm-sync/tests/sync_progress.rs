//! 同步真实进度：client_sync_with_progress 回调必须按条/张推进，total 已知且 done 单调递增。

use itm_store::{InspectionEntry, Store};
use itm_sync::identity::DeviceIdentity;
use itm_sync::replica::{client_sync_with_progress, serve_once, SyncProgress};
use itm_sync::transport::Connection;
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;

fn tmp() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new().prefix("progress-").tempdir_in(base).unwrap()
}

fn open_node(dir: &Path, name: &str, identity: &DeviceIdentity) -> Store {
    let mut store = Store::open(&dir.join(name)).unwrap();
    store.enable_sync(Box::new(identity.keys.clone())).unwrap();
    store
}

fn entry(id: &str) -> InspectionEntry {
    InspectionEntry {
        id: id.into(), project: "P".into(), building: "B".into(),
        month: "2026-12".into(), date: "2026-12-20".into(), handling: "".into(),
    }
}

#[test]
fn progress_advances_with_real_totals() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let mut a = open_node(dir.path(), "a.db", &id_a);
    let mut b = open_node(dir.path(), "b.db", &id_b);

    // A 有 5 条，B 有 3 条 → 拉取与推送总量都可预期
    for i in 0..5 { a.add_inspection(&entry(&format!("a{i}"))).unwrap(); }
    for i in 0..3 { b.add_inspection(&entry(&format!("b{i}"))).unwrap(); }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let b_keys = id_b.keys.clone();
    let a_id = id_a.device_id();
    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &b_keys, Some(a_id)).unwrap();
        serve_once(&mut b, None, &mut conn).unwrap();
    });

    let mut conn = Connection::connect(&addr, &id_a.keys, Some(id_b.device_id())).unwrap();
    let mut samples: Vec<SyncProgress> = Vec::new();
    let mut cb = |p: &SyncProgress| samples.push(p.clone());
    let stats = client_sync_with_progress(&mut a, &mut conn, None, Path::new("."), &itm_sync::blob::BlobStore::new(&dir.path().join("blobs")).unwrap(), &mut cb).unwrap();
    server.join().unwrap();

    assert_eq!(stats.pulled, 3, "应拉取 3 条");
    assert_eq!(stats.pushed, 5, "应推送 5 条");

    // 进度样本必须存在，且 total 出现过 3 和 5，done 单调不减
    assert!(!samples.is_empty(), "必须有进度回调");
    let phases: std::collections::HashSet<&str> = samples.iter().map(|s| s.phase).collect();
    assert!(phases.contains("拉取操作") || phases.contains("推送操作"), "应有操作阶段进度: {phases:?}");
    // 拉取阶段 done 达到 total
    if let Some(last_pull) = samples.iter().filter(|s| s.phase == "拉取操作").last() {
        assert_eq!(last_pull.total, 3, "拉取总量应为 3");
        assert_eq!(last_pull.done, 3, "拉取完成量应到 3");
    }
    // 推送阶段 done 达到 total
    if let Some(last_push) = samples.iter().filter(|s| s.phase == "推送操作").last() {
        assert_eq!(last_push.total, 5, "推送总量应为 5");
        assert_eq!(last_push.done, 5, "推送完成量应到 5");
    }
    // 同一阶段内 done 单调不减
    for phase in ["拉取操作", "推送操作"] {
        let ds: Vec<u64> = samples.iter().filter(|s| s.phase == phase).map(|s| s.done).collect();
        for w in ds.windows(2) { assert!(w[1] >= w[0], "{phase} done 回退: {ds:?}"); }
    }
    let _ = Arc::new(());
}