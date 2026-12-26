//! 验证 SyncService 编排：开箱即用全自动同步（自动配对 + 双向收敛 + 真实进度）。
//! 内核同步本身由 itm-sync 的 two_nodes / sync_progress 测试覆盖。

use itm_webui::sync_service::{hex16, SyncConfig, SyncService};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

fn tmp_root(tag: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp").join(format!("webui-sync-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for sub in ["sync", "import", "photos", "blobs"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    root
}

fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

fn free_udp_port() -> u16 {
    let s = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    s.local_addr().unwrap().port()
}

fn make_service(tag: &str) -> (Arc<SyncService>, PathBuf, u16) {
    unsafe { std::env::set_var("ITM_NO_AUTODISCOVER", "1"); }
    let port = free_port();
    let root = tmp_root(tag);
    let svc = SyncService::with_ports(root.clone(), port, free_udp_port()).unwrap();
    let mut cfg = SyncConfig::default();
    cfg.enabled = true;
    cfg.auto_discover = false;
    svc.save_config(cfg).unwrap();
    svc.start().unwrap();
    (svc, root, port)
}

fn add_inspection(root: &PathBuf, id: &str) {
    let identity = itm_sync::identity::DeviceIdentity::load_or_create(&root.join("sync")).unwrap();
    let mut store = itm_store::Store::open(&root.join("itm.db")).unwrap();
    store.enable_sync(Box::new(identity.keys.clone())).unwrap();
    store.add_inspection(&itm_store::InspectionEntry {
        id: id.into(), project: "亳州学院".into(), building: "图书馆".into(),
        month: "2026-12".into(), date: "2026-12-20".into(), handling: "正常".into(),
    }).unwrap();
    store.ensure_initial_ops().unwrap();
}

fn has_inspection(root: &PathBuf, id: &str) -> bool {
    let identity = itm_sync::identity::DeviceIdentity::load_or_create(&root.join("sync")).unwrap();
    let mut store = itm_store::Store::open(&root.join("itm.db")).unwrap();
    store.enable_sync(Box::new(identity.keys.clone())).unwrap();
    store.all_inspections_extra().unwrap().iter().any(|e| e.id == id)
}

fn wait_until<F: Fn() -> bool>(timeout: Duration, cond: F) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if cond() { return true; }
        std::thread::sleep(Duration::from_millis(40));
    }
    cond()
}

/// 一次连接自动完成配对 + 双向同步；对端记录真实监听端口，反向也能主动同步。
#[test]
fn auto_pair_bidirectional_sync_and_real_listen_port() {
    let (a, root_a, port_a) = make_service("a");
    let (b, root_b, port_b) = make_service("b");
    add_inspection(&root_a, "a-i1");
    add_inspection(&root_b, "b-i1");
    let identity_b = itm_sync::identity::DeviceIdentity::load_or_create(&root_b.join("sync")).unwrap();
    let identity_a = itm_sync::identity::DeviceIdentity::load_or_create(&root_a.join("sync")).unwrap();
    let dev_b = hex16(&identity_b.keys.device_id());
    let dev_a = hex16(&identity_a.keys.device_id());

    // 无需任何确认/勾选：直接同步即自动配对并双向交换数据。
    let res = a.sync_now(&format!("127.0.0.1:{port_b}"));
    assert!(res.is_ok(), "自动同步应成功: {:?}", res.err());
    let msg = res.unwrap();
    assert!(msg.contains("同步完成"), "应返回同步完成: {msg}");
    assert!(wait_until(Duration::from_secs(5), || has_inspection(&root_a, "b-i1")),
        "A 应拉到 B 的记录");
    assert!(wait_until(Duration::from_secs(5), || has_inspection(&root_b, "a-i1")),
        "B 应收到 A 的记录");
    assert!(a.list_peers().unwrap().iter().any(|p| p["device"] == dev_b), "A 应自动记住 B");
    assert!(b.list_peers().unwrap().iter().any(|p| p["device"] == dev_a), "B 应自动记住 A");

    // A 作为发起方的状态：完整进度字段与结果。
    let st_out = a.status_json();
    assert_eq!(st_out["direction"], "out");
    assert_eq!(st_out["percent"], 100);
    assert_eq!(st_out["step"], 4);
    assert_eq!(st_out["phase"], "完成");
    assert!(st_out["last_result"].as_str().unwrap_or("").contains("同步完成"));
    assert!(st_out["details"].as_array().map(|v| !v.is_empty()).unwrap_or(false), "应有进度明细: {st_out}");
    assert!(st_out["elapsed_ms"].as_u64().unwrap_or(0) > 0, "应记录耗时: {st_out}");
    assert!(st_out["eta_secs"].is_u64(), "应提供剩余时间字段: {st_out}");

    // B 记录的必须是 A 的同步监听端口（不是 A 连过来时的临时端口），否则反向永远连不上。
    let routes_b = std::fs::read_to_string(root_b.join("sync").join("peers.json")).unwrap();
    let routes_b: serde_json::Value = serde_json::from_str(&routes_b).unwrap();
    assert_eq!(routes_b[&dev_a]["lan"], format!("127.0.0.1:{port_a}"),
        "B 应记录 A 的真实监听端口: {routes_b}");
    // B 主动同步回 A 也必须成功（验证地址簿修复）。
    let back = b.sync_with_peer(&dev_a);
    assert!(back.is_ok(), "B 应能主动回连 A 同步: {:?}", back.err());
    let st = a.status_json();
    assert_eq!(st["running"], false);
    assert_eq!(st["direction"], "in", "A 此时作为接收方");
    assert!(st["last_result"].as_str().unwrap_or("").contains("同步完成"));
    assert!(a.data_version() > 0, "同步后数据版本应变化以触发界面刷新");
    assert!(b.data_version() > 0, "接收端数据版本也应变化");

    a.stop();
    b.stop();
    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
}

/// 进度阶段必须按固定顺序出现：拉取记录 → 推送记录，且百分比单调递增。
#[test]
fn progress_is_ordered_and_monotonic() {
    let (a, root_a, _) = make_service("prog-a");
    let (b, root_b, port_b) = make_service("prog-b");
    // 预置空导入基线文件，使两端同步直接走增量 op（而非每次快照接管），再完成初始配对与各写增量，专测「先拉后推」。
    std::fs::write(root_a.join("import/entities.ndjson"), b"").unwrap();
    std::fs::write(root_b.join("import/entities.ndjson"), b"").unwrap();
    assert!(a.sync_now(&format!("127.0.0.1:{port_b}")).is_ok());
    std::thread::sleep(Duration::from_millis(200));
    for i in 0..60 { add_inspection(&root_a, &format!("pa-{i}")); }
    for i in 0..40 { add_inspection(&root_b, &format!("pb-{i}")); }

    let a_sync = a.clone();
    let addr = format!("127.0.0.1:{port_b}");
    let t = std::thread::spawn(move || a_sync.sync_now(&addr));
    let mut percents = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline && !t.is_finished() {
        let st = a.status_json();
        if st["running"] == true {
            percents.push(st["percent"].as_u64().unwrap_or(0));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(t.join().unwrap().is_ok(), "同步应成功");
    for w in percents.windows(2) {
        assert!(w[1] >= w[0], "进度百分比不能回退: {percents:?}");
    }
    let st = a.status_json();
    let details = st["details"].as_array().unwrap();
    let text = details.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join("\n");
    let pull_at = text.find("开始拉取记录").unwrap_or_else(|| panic!("应有拉取阶段明细，实际 details: {text}"));
    let push_at = text.find("开始推送记录").expect("应有推送阶段明细");
    assert!(pull_at < push_at, "必须先拉取记录再推送记录:\n{text}");
    assert_eq!(st["percent"], 100);
    assert_eq!(st["phase"], "完成");

    a.stop();
    b.stop();
    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
}

/// 开关关闭后立即停止同步（拒绝新会话/对方连入），重新打开立即恢复自动同步。
#[test]
fn disable_stops_sync_and_enable_resumes() {
    let (a, root_a, _port_a) = make_service("tog-a");
    let (b, root_b, port_b) = make_service("tog-b");
    add_inspection(&root_b, "tog-b1");
    let addr_b = format!("127.0.0.1:{port_b}");
    assert!(a.sync_now(&addr_b).is_ok());
    assert!(wait_until(Duration::from_secs(5), || has_inspection(&root_a, "tog-b1")));

    // 关闭开关：状态立即变为关闭，本机不再发起同步，也拒绝对方连入。
    let mut cfg = a.config.lock().unwrap().clone();
    cfg.enabled = false;
    a.apply_config(cfg).unwrap();
    assert_eq!(a.status_json()["enabled"], false);
    let err = a.sync_now(&addr_b).unwrap_err();
    assert!(err.contains("未开启"), "关闭后本机不应再发起同步: {err}");
    let identity_a = itm_sync::identity::DeviceIdentity::load_or_create(&root_a.join("sync")).unwrap();
    let dev_a = hex16(&identity_a.keys.device_id());
    let back = b.sync_with_peer(&dev_a);
    assert!(back.is_err(), "关闭后应拒绝对方同步: {back:?}");

    // 重新打开：自动恢复同步，新数据继续收敛。
    add_inspection(&root_b, "tog-b2");
    let mut cfg = a.config.lock().unwrap().clone();
    cfg.enabled = true;
    a.apply_config(cfg).unwrap();
    assert_eq!(a.status_json()["enabled"], true);
    assert!(wait_until(Duration::from_secs(8), || has_inspection(&root_a, "tog-b2")),
        "重新打开后应自动恢复同步");

    a.stop();
    b.stop();
    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
}

/// 照片原图也随同一会话同步，并落盘到对端 data/photos 对应路径。
#[test]
fn photos_sync_in_auto_session() {
    let (a, root_a, _) = make_service("ph-a");
    let (b, root_b, port_b) = make_service("ph-b");
    let rel = "测试项目/2026-12/1号楼/现场照片.jpg";
    let src = root_a.join("photos").join(rel);
    std::fs::create_dir_all(src.parent().unwrap()).unwrap();
    let bytes: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&src, &bytes).unwrap();

    assert!(a.sync_now(&format!("127.0.0.1:{port_b}")).is_ok(), "同步应成功");
    let dst = root_b.join("photos").join(rel);
    assert!(wait_until(Duration::from_secs(8), || dst.is_file()),
        "B 应收到照片原图: {}", dst.display());
    assert_eq!(std::fs::read(&dst).unwrap(), bytes, "照片内容应逐字节一致");
    // 照片由服务端 B 从客户端 A 拉取，因此 B 的统计里应记录收到照片。
    assert!(wait_until(Duration::from_secs(5), || {
        b.status_json()["photos_pulled"].as_u64().unwrap_or(0) >= 1
    }), "接收端状态应记录照片数: {}", b.status_json());
    let st = a.status_json();
    assert!(st["details"].as_array().unwrap().iter()
        .any(|v| v.as_str().unwrap_or("").contains("同步照片")), "明细应包含照片阶段");

    a.stop();
    b.stop();
    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
}

/// 两端同时发起同步也不能互相等待/丢数据：至多一个报「正在同步」，最终双向收敛。
#[test]
fn simultaneous_sync_from_both_sides_still_converges() {
    let (a, root_a, port_a) = make_service("both-a");
    let (b, root_b, port_b) = make_service("both-b");
    add_inspection(&root_a, "both-a-i1");
    add_inspection(&root_b, "both-b-i1");

    let a_sync = a.clone();
    let b_sync = b.clone();
    let addr_b = format!("127.0.0.1:{port_b}");
    let addr_a = format!("127.0.0.1:{port_a}");
    let ta = std::thread::spawn(move || a_sync.sync_now(&addr_b));
    let tb = std::thread::spawn(move || b_sync.sync_now(&addr_a));
    let ra = ta.join().unwrap();
    let rb = tb.join().unwrap();
    assert!(ra.is_ok() || rb.is_ok(), "至少一端应成功: A={ra:?} B={rb:?}");
    assert!(wait_until(Duration::from_secs(8), || {
        has_inspection(&root_a, "both-b-i1") && has_inspection(&root_b, "both-a-i1")
    }), "两端应最终双向收敛");

    a.stop();
    b.stop();
    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
}

/// 无更新空同步 has_work/data_changed 均为 false（前端据此完全不弹进度）；紧接的重复自动空连被合并；
/// 本地确有新数据写入时立即推送不受合并窗口延迟。
#[test]
fn quiet_sync_no_work_and_repeat_auto_round_merged_but_local_write_pushes_now() {
    let (a, root_a, port_a) = make_service("quiet-a");
    let (b, root_b, _port_b) = make_service("quiet-b");
    let b_addr = format!("127.0.0.1:{_port_b}");
    let a_addr = format!("127.0.0.1:{port_a}");

    // 1) 首轮有真实增量数据同步：接收方 has_work 应为 true。
    add_inspection(&root_a, "quiet-first");
    a.sync_now(&b_addr).expect("首轮同步应成功");
    assert!(wait_until(Duration::from_secs(5), || has_inspection(&root_b, "quiet-first")));
    let b_after_first = b.status_json();
    assert_eq!(b_after_first["has_work"], true, "本轮拉到了真实增量记录，has_work 必须为 true: {b_after_first}");

    assert!(wait_until(Duration::from_secs(5), || !a.status_json()["running"].as_bool().unwrap_or(false)
        && !b.status_json()["running"].as_bool().unwrap_or(false)));
    std::thread::sleep(Duration::from_millis(200));

    // 2) 无数据更新时的空同步：两端已一致，b 主动连 a 空跑一轮，双方 has_work / data_changed 必须都是 false。
    let b_empty = b.sync_now(&a_addr).expect("空同步本身应正常完成");
    assert!(b_empty.contains("同步完成"), "{b_empty}");
    let b_st = b.status_json();
    assert_eq!(b_st["has_work"], false, "无增量记录无照片差集时空同步 has_work 必须为 false: {b_st}");
    assert_eq!(b_st["data_changed"], false, "空同步不应报 data_changed: {b_st}");
    let a_st = a.status_json();
    if a_st["direction"] == "in" {
        assert_eq!(a_st["has_work"], false, "入站空同步 has_work 必须为 false: {a_st}");
        assert_eq!(a_st["data_changed"], false, "入站空同步 data_changed 必须为 false: {a_st}");
    }

    // 3) 紧接成功后的重复自动空连合并：立刻以自动模式（user_initiated=false）再次同步全部已配对设备，
    //    距上次成功仅零点几秒（远小于 4 秒合并窗口），应直接跳过返回 0，不产生新连接与接收历史。
    let a_hist_before = a.history_json().as_array().map(|v| v.len()).unwrap_or(0);
    let merged_count = b.sync_all_paired();
    assert_eq!(merged_count, 0, "刚成功同步完的设备紧接自动轮重复连接必须被合并跳过");
    let a_hist_after = a.history_json().as_array().map(|v| v.len()).unwrap_or(0);
    assert_eq!(a_hist_before, a_hist_after, "被合并的重复自动空连不应在接收方产生新同步记录");

    // 4) 本地确有新数据写入时：notify_local_change 应立即推送，不被合并窗口卡住。
    add_inspection(&root_a, "quiet-local-new");
    a.notify_local_change();
    assert!(wait_until(Duration::from_secs(6), || has_inspection(&root_b, "quiet-local-new")),
        "本地新写入数据应立即自动推送到对端，不能被重复连接合并窗口延迟");

    a.stop();
    b.stop();
    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
}

fn count_files(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir).map(|rd| rd.filter_map(|e| e.ok()).count()).unwrap_or(0)
}

/// 回归（同步漏推根因）：A 第一轮同步进行期间落盘第二批照片并触发 notify_local_change，
/// 本轮结束释放锁后必须自动补推收齐第二批，绝不因本轮成功清 retry_seq 而静默停滞。
#[test]
fn local_write_during_active_sync_is_auto_repushed_without_manual_retry() {
    let (a, root_a, _port_a) = make_service("repush-a");
    let (b, root_b, port_b) = make_service("repush-b");
    a.sync_now(&format!("127.0.0.1:{port_b}")).expect("初始配对成功");
    assert!(wait_until(Duration::from_secs(5), || !a.is_running() && !b.is_running()));
    std::thread::sleep(Duration::from_millis(300));

    let rel_dir = std::path::Path::new("proj-1").join("2026-12").join("daily-2026-12-26");
    let adir = root_a.join("photos").join(&rel_dir);
    let bdir = root_b.join("photos").join(&rel_dir);
    std::fs::create_dir_all(&adir).unwrap();
    // 第一批 20 张 × 2.5MB = 50MB，确保照片阶段持续远超 150ms 去抖窗口
    for i in 0..20 {
        let mut data = vec![(i % 251) as u8; 2560 * 1024];
        data[0] = i as u8;
        std::fs::write(adir.join(format!("batch1-{i:02}.jpg")), &data).unwrap();
    }
    a.notify_local_change();

    // 等进入「同步照片」且已传字节 >2MB（本地清单早已收集完，第二批绝不在本轮清单内）
    assert!(wait_until(Duration::from_secs(20), || {
        let st = a.status_json();
        st["running"].as_bool().unwrap_or(false)
            && st["phase"] == "同步照片"
            && st["bytes_done"].as_u64().unwrap_or(0) >= 2 * 1024 * 1024
    }), "A 应进入照片传输阶段: {:?}", a.status_json()["phase"]);

    for i in 0..6 {
        let mut data = vec![200u8 + i as u8; 512 * 1024];
        data[0] = (i + 1) as u8;
        std::fs::write(adir.join(format!("batch2-{i:02}.jpg")), &data).unwrap();
    }
    a.notify_local_change();
    std::thread::sleep(Duration::from_millis(160));
    let still_running_at_debounce = a.is_running();

    // 不做任何手动同步、不重启，只等自动补推把第二批补齐
    assert!(wait_until(Duration::from_secs(10), || {
        (0..6).all(|i| bdir.join(format!("batch2-{i:02}.jpg")).is_file())
    }), "第一轮进行中写入的第二批照片必须由自动补推收齐（160ms 时仍在跑={still_running_at_debounce}）: bFiles={}", count_files(&bdir));
    assert!(still_running_at_debounce, "测试需确认写入去抖时本轮确实仍在进行，确保命中了原 bug 的触发窗口");

    a.stop();
    b.stop();
}
