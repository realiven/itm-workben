//! 同步「正在连接 vs 已连上同步」状态真实性回归：
//! 没握手连上时 connected=false、eta_secs=0、不被误报为在线；连不上的设备自动重试受冷却保护。

use itm_webui::sync_service::{SyncConfig, SyncService};
use std::io::Read;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn tmp_root(tag: &str) -> PathBuf {
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp")
        .join(format!("sync-conn-{tag}-{}-{ts}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for sub in ["sync", "import", "photos", "blobs"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    root
}

fn make_service(tag: &str) -> (Arc<SyncService>, PathBuf) {
    unsafe { std::env::set_var("ITM_NO_AUTODISCOVER", "1"); }
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    drop(l);
    let u = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let uport = u.local_addr().unwrap().port();
    drop(u);
    let root = tmp_root(tag);
    let svc = SyncService::with_ports(root.clone(), port, uport).unwrap();
    let mut cfg = SyncConfig::default();
    cfg.enabled = true;
    cfg.auto_discover = false;
    svc.save_config(cfg).unwrap();
    svc.start().unwrap();
    (svc, root)
}

#[test]
fn connecting_phase_is_not_reported_as_connected_or_eta() {
    let (svc, root) = make_service("hang");
    // 起一个「只 accept TCP、永远不回应握手」的假对端，模拟端口通但握手卡住的现场。
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_t = stop.clone();
    let server = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            stream.set_read_timeout(Some(Duration::from_millis(200))).ok();
            let mut buf = [0u8; 64];
            while !stop_t.load(std::sync::atomic::Ordering::SeqCst) {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => { /* 故意不回握手响应 */ }
                    Err(_) => {
                        if stop_t.load(std::sync::atomic::Ordering::SeqCst) { break; }
                    }
                }
            }
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    });

    let svc_c = svc.clone();
    let addr_c = addr.clone();
    let client = std::thread::spawn(move || svc_c.sync_now(&addr_c));

    std::thread::sleep(Duration::from_millis(600));
    let st = svc.status_json();
    assert_eq!(st["running"], true, "应处于连接会话中: {st}");
    assert_eq!(st["connected"], false, "未完成 Noise 握手不能标为已连接: {st}");
    assert_eq!(st["eta_secs"], 0, "连接阶段严禁估算出剩余秒数: {st}");
    assert_eq!(st["online_count"], 0, "尚未连上时 online_count 不能算它在线: {st}");

    // 定向收尾：关闭假连接让客户端立即报错返回，不等 30s 握手超时。
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = std::net::TcpStream::connect(&addr); // 唤醒可能的阻塞点（此处主循环是 read 超时轮询）
    drop(client.join());
    let _ = server.join();

    let after = svc.status_json();
    assert_eq!(after["running"], false);
    assert_eq!(after["connected"], false);
    assert_eq!(after["sync_failed"], true, "未连上应如实记为未成功: {after}");
    assert_eq!(after["cancelled"], false, "连接失败不是用户取消: {after}");
    assert_eq!(after["error_kind"], "connect", "网络未连上归类为 connect: {after}");

    svc.stop();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn auto_retry_cools_down_but_manual_sync_bypasses_it() {
    let (svc, root) = make_service("cooldown");
    // 找一个确定无人监听的本地端口（连接立即被拒绝）。
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = l.local_addr().unwrap().port();
    drop(l);
    let dead_addr = format!("127.0.0.1:{dead_port}");
    let dev_hex = "00112233445566778899aabbccddeeff";
    svc.set_peer_routes(dev_hex, &dead_addr, "");

    // 第一次自动同步真实尝试并失败（连接拒绝）。
    let r1 = svc.sync_with_peer(dev_hex);
    assert!(r1.is_err(), "连死端口应失败");
    let st1 = svc.status_json();
    assert_eq!(st1["sync_failed"], true);
    assert_eq!(st1["cancelled"], false);
    assert_eq!(st1["error_kind"], "connect");
    assert_eq!(st1["online_count"], 0);
    let details1_len = st1["details"].as_array().map(|a| a.len()).unwrap_or(0);

    // 紧接着第二次后台自动同步命中冷却：立即返回 Err("cooldown") 且不产生新的会话明细。
    let r2 = svc.sync_with_peer(dev_hex);
    assert_eq!(r2.unwrap_err(), "cooldown", "自动重试应受冷却拦截");
    let st2 = svc.status_json();
    assert_eq!(st2["details"].as_array().map(|a| a.len()).unwrap_or(0), details1_len, "冷却拦截不应发起新连接");

    // 用户手动触发不受冷却限制：仍然立即真实尝试。
    let r3 = svc.sync_now(&dead_addr);
    assert!(r3.is_err(), "手动同步应真实尝试并返回失败原因");
    let st3 = svc.status_json();
    assert_eq!(st3["error_kind"], "connect");
    assert_eq!(st3["sync_failed"], true);
    assert_eq!(st3["cancelled"], false);

    svc.stop();
    let _ = std::fs::remove_dir_all(&root);
}
