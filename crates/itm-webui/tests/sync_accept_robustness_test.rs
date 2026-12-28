//! 回归测试：accept 循环线程化抗「端口探测空连接轰炸」。
//! 场景：局域网探测每几秒连一次同步端口后立即断开（不做握手）；旧版单线程 accept + 失败 sleep 退避
//! 会被空连接卡住并睡 backoff（最高 5 秒），导致真实同步连接频繁 3 秒超时。
//! 本测试用每 25ms 一次「连上即断」的极端轰炸，验证真实客户端握手连接连续多次都能快速成功。

use itm_sync::identity::DeviceIdentity;
use itm_sync::transport::Connection;
use itm_webui::sync_service::{SyncConfig, SyncService};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

fn free_udp_port() -> u16 {
    let s = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    s.local_addr().unwrap().port()
}

#[test]
fn handshake_survives_connection_probe_flood() {
    unsafe { std::env::set_var("ITM_NO_AUTODISCOVER", "1"); }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp")
        .join(format!("accept-robust-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("sync")).unwrap();

    let port_b = free_port();
    let svc_b = SyncService::with_ports(root.clone(), port_b, free_udp_port()).unwrap();
    let mut cfg = SyncConfig::default();
    cfg.enabled = true;
    cfg.auto_discover = false;
    svc_b.save_config(cfg).unwrap();
    svc_b.start().unwrap();

    // 确认服务已监听
    std::thread::sleep(Duration::from_millis(150));
    let addr = format!("127.0.0.1:{port_b}");
    assert!(TcpStream::connect_timeout(&addr.parse().unwrap(), Duration::from_secs(1)).is_ok());

    // 启动极端空连接轰炸：每 25ms 连上 B 的同步端口后立刻关闭（不发送任何字节）
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let addr_thread = addr.clone();
    let flood = std::thread::spawn(move || {
        while !stop_thread.load(Ordering::SeqCst) {
            if let Ok(s) = TcpStream::connect_timeout(&addr_thread.parse().unwrap(), Duration::from_millis(200)) {
                drop(s);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    });

    // 在轰炸过程中连续做 15 次真实 Noise 握手连接，每次都必须快速完成
    let identity_a = DeviceIdentity::generate().unwrap();
    let mut ok_count = 0usize;
    for i in 0..15 {
        let t0 = Instant::now();
        let r = Connection::connect(&addr, &identity_a.keys, None);
        let dt = t0.elapsed();
        match r {
            Ok(conn) => {
                ok_count += 1;
                drop(conn);
                assert!(dt < Duration::from_secs(3), "第 {i} 次握手耗时过长 {dt:?}，说明 accept 仍被空连接阻塞");
            }
            Err(e) => {
                stop.store(true, Ordering::SeqCst);
                let _ = flood.join();
                svc_b.stop();
                panic!("第 {i} 次握手在空连接轰炸下失败: {e}");
            }
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    stop.store(true, Ordering::SeqCst);
    flood.join().unwrap();
    assert_eq!(ok_count, 15);
    svc_b.stop();
    let _ = std::fs::remove_dir_all(&root);
}
