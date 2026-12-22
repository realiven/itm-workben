//! 无 UI 的同步服务编排：把 itm-sync 的单次会话函数组织成常驻服务。
//!
//! 安全内核（对齐新版 ADR-0003 / 0006 / 0007）：
//! - Noise XX 握手 + Ed25519 公钥固定（已配对设备密钥变化即拒绝）。
//! - 首次配对必须前端显式确认 SAS 校验码，不静默信任（治旧版"发现即可信"）。
//! - 局域网发现只填地址、不授权；发现到设备后自动发起配对/同步流程。
//! - 唯一监听端口是同步端口，且先完成加密握手才交换数据。
//! - 连接分两条路径：局域网自动发现 + 远程虚拟 IP（手动填一次），局域网优先。

use itm_sync::discover::{bind_responder, respond_loop_with, DiscoveredPeer};
use itm_sync::identity::DeviceIdentity;
use itm_sync::replica::{client_sync_with_photos, serve_once};
use itm_sync::transport::Connection;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const SYNC_PORT: u16 = 7837;
pub const DISCOVERY_PORT: u16 = 7838;

/// 实际监听端口：默认 7837，测试可用 ITM_SYNC_PORT 指定空闲端口避免与在用版冲突。
pub fn sync_port() -> u16 {
    std::env::var("ITM_SYNC_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .filter(|p| *p != 0)
        .unwrap_or(SYNC_PORT)
}

/// 发现端口：默认 7838，测试可用 ITM_DISCOVERY_PORT 隔离，绝不碰到在用版。
pub fn discovery_port() -> u16 {
    std::env::var("ITM_DISCOVERY_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .filter(|p| *p != 0)
        .unwrap_or(DISCOVERY_PORT)
}

fn default_auto_discover() -> bool { true }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SyncConfig {
    pub enabled: bool,
    #[serde(default = "default_auto_discover")]
    pub auto_discover: bool,
    pub sync_photos: bool,
    #[serde(default)]
    pub manual_peers: Vec<String>,
}

impl Default for SyncConfig {
    fn default() -> Self {
        // 用户要求：默认后台同步 + 局域网自动发现开启。关窗只释放界面，同步在进程内继续。
        Self { enabled: true, auto_discover: true, sync_photos: true, manual_peers: Vec::new() }
    }
}

/// 已配对设备的双路径地址簿：局域网优先，远程虚拟 IP 作为备用。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PeerAddrInfo {
    #[serde(default)]
    pub lan: String,
    #[serde(default)]
    pub remote: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub kind: String,
}

/// 待确认的配对（SAS 校验码 + 一次性 token）。
#[derive(Clone, Debug)]
struct PendingPairing {
    code: String,
    token: String,
    addr: String,
    created: Instant,
}

#[derive(Clone, Debug, Default)]
pub struct SyncStatsSnapshot {
    pub last_result: String,
    pub last_error: String,
    pub last_sync_secs: u64,
    pub last_check_secs: u64,
    pub pulled: usize,
    pub pushed: usize,
    pub photos_pulled: usize,
    pub phase: String,
    pub running: bool,
    pub failed: bool,
    /// 本次同步开始时间戳（秒），供前端进度条动态显示。
    pub started_at: u64,
    /// 真实进度总量（操作条数 / 照片张数）。
    pub total: u64,
    /// 真实进度已完成量。
    pub done: u64,
    /// 照片阶段字节总量。
    pub bytes_total: u64,
    /// 照片阶段已完成字节。
    pub bytes_done: u64,
}

pub struct SyncService {
    /// 数据根目录（含 itm.db / sync / photos / blobs）。
    root: PathBuf,
    pub config: Mutex<SyncConfig>,
    pub state: Mutex<SyncStatsSnapshot>,
    pub discovered: Mutex<Vec<DiscoveredPeer>>,
    pending: Mutex<Option<PendingPairing>>,
    /// 本次已确认的配对 token（按 token 精确放行，不能用全局布尔）。
    approved: Mutex<Option<String>>,
    /// 已配对设备的最后通信地址（device_hex -> addr），供同步中心列表展示。
    peer_addrs: Mutex<HashMap<String, String>>,
    /// 双路径地址簿（device_hex -> {lan, remote}），持久化到 sync/peers.json。
    peer_routes: Mutex<HashMap<String, PeerAddrInfo>>,
    /// 最近一次端口探测结果（addr -> (online, 时间戳秒)），1 秒内复用。
    probe_cache: Mutex<HashMap<String, (bool, u64)>>,
    /// 本机业务数据变更序号：写盘后 +1，用于 150ms 去抖自动推送。
    change_seq: AtomicU64,
    /// 本机机器名（识别同一台电脑上的多个实例，避免开发版连到在用版）。
    local_machine: String,
    /// 实际同步端口（默认 7837，测试可用独立端口隔离）。
    sync_port: u16,
    /// 实际发现端口（默认 7838，测试可用独立端口隔离）。
    discover_port: u16,
    paused: AtomicBool,
    server_status: Mutex<String>,
    server_failure: Mutex<String>,
    history: Mutex<Vec<serde_json::Value>>,
    local_device_hex: String,
    local_name: String,
    started: AtomicBool,
    /// 每次同步成功拉取/推送后 +1；AppState 据此判断是否需要 reload 内存视图。
    data_version: AtomicU64,
}

impl SyncService {
    /// 当前数据版本号（同步成功后递增）。供界面层判断是否需要 reload。
    pub fn data_version(&self) -> u64 { self.data_version.load(Ordering::SeqCst) }

    pub fn new(root: PathBuf) -> Result<Arc<Self>, String> {
        Self::with_ports(root, sync_port(), discovery_port())
    }

    /// 指定端口构造（测试用独立端口，绝不占用在用版的 7837/7838）。
    pub fn with_ports(root: PathBuf, port: u16, discover_port: u16) -> Result<Arc<Self>, String> {
        let identity = DeviceIdentity::load_or_create(&root.join("sync"))?;
        let local_device = identity.keys.device_id();
        let device_hex = hex16(&local_device);
        let config = load_config(&root.join("sync").join("config.json"));
        let name = hostname();
        let peer_routes = load_routes(&root.join("sync").join("peers.json"));
        Ok(Arc::new(Self {
            root,
            config: Mutex::new(config),
            state: Mutex::new(SyncStatsSnapshot::default()),
            discovered: Mutex::new(Vec::new()),
            pending: Mutex::new(None),
            approved: Mutex::new(None),
            peer_addrs: Mutex::new(HashMap::new()),
            peer_routes: Mutex::new(peer_routes),
            probe_cache: Mutex::new(HashMap::new()),
            change_seq: AtomicU64::new(0),
            local_machine: name.clone(),
            sync_port: port,
            discover_port,
            paused: AtomicBool::new(false),
            server_status: Mutex::new(String::new()),
            server_failure: Mutex::new(String::new()),
            history: Mutex::new(Vec::new()),
            local_device_hex: device_hex,
            local_name: name,
            started: AtomicBool::new(false),
            data_version: AtomicU64::new(0),
        }))
    }

    /// 启动常驻服务（TCP accept + UDP 发现响应 + 启动一次自动发现）。幂等；失败后可再次调用重试。
    pub fn start(self: &Arc<Self>) -> Result<(), String> {
        if self.started.load(Ordering::SeqCst) {
            return Ok(());
        }
        let cfg = self.config.lock().unwrap().clone();
        if !cfg.enabled {
            *self.server_status.lock().unwrap() = "同步未启用".into();
            return Ok(());
        }
        // 测试/自动化可用 ITM_NO_AUTODISCOVER=1 关掉局域网广播，绝不打扰真实环境。
        let no_autodiscover = std::env::var("ITM_NO_AUTODISCOVER")
            .map(|v| v == "1").unwrap_or(false);
        let auto_discover = cfg.auto_discover && !no_autodiscover;
        if self.started.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        // TCP 监听
        let listener = match TcpListener::bind(("0.0.0.0", self.sync_port)) {
            Ok(l) => l,
            Err(e) => {
                self.started.store(false, Ordering::SeqCst);
                return Err(format!("同步端口 {} 监听失败：{e}", self.sync_port));
            }
        };
        *self.server_status.lock().unwrap() = format!("同步服务已监听 0.0.0.0:{}", self.sync_port);

        // UDP 发现响应线程（空闲阻塞在 recv_from，不占 CPU）
        let port = self.discover_port;
        let my_sync_port = self.sync_port;
        if let Ok(sock) = bind_responder(port) {
            let id = parse_hex16(&self.local_device_hex).unwrap_or([0; 16]);
            let name = self.local_name.clone();
            let machine = self.local_machine.clone();
            std::thread::spawn(move || {
                respond_loop_with(sock, id, my_sync_port, name, machine, auto_discover);
            });
        }

        // TCP accept 线程
        let svc = self.clone();
        std::thread::spawn(move || svc.accept_loop(listener));

        // 启动时自动发现一次：后开机的电脑广播 PROBE，先开机的常驻 responder 回 RESP，
        // 两边都能凭发现结果自动发起配对/同步（无需常驻周期轮询）。
        if auto_discover {
            let svc = self.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                if let Err(e) = svc.discover() {
                    *svc.server_failure.lock().unwrap() = e;
                }
                svc.auto_discover_once();
            });
        }
        Ok(())
    }

    /// 关闭同步监听：置回未启动状态并用自连唤醒阻塞在 accept 的线程。
    pub fn stop(&self) {
        if !self.started.swap(false, Ordering::SeqCst) {
            return;
        }
        *self.server_status.lock().unwrap() = "同步已关闭".into();
        *self.server_failure.lock().unwrap() = String::new();
        let _ = TcpStream::connect(("127.0.0.1", self.sync_port));
    }

    fn accept_loop(self: Arc<Self>, listener: TcpListener) {
        let mut backoff = Duration::from_millis(200);
        loop {
            if !self.config.lock().unwrap().enabled || !self.started.load(Ordering::SeqCst) {
                break;
            }
            let identity = match DeviceIdentity::load_or_create(&self.root.join("sync")) {
                Ok(i) => i,
                Err(e) => { *self.server_failure.lock().unwrap() = e; std::thread::sleep(Duration::from_secs(1)); continue; }
            };
            let conn = match Connection::accept(&listener, &identity.keys, None) {
                Ok(c) => c,
                Err(_) => {
                    if !self.config.lock().unwrap().enabled || !self.started.load(Ordering::SeqCst) {
                        break;
                    }
                    std::thread::sleep(backoff); backoff = (backoff * 2).min(Duration::from_secs(5)); continue;
                }
            };
            if !self.config.lock().unwrap().enabled || !self.started.load(Ordering::SeqCst) {
                break;
            }
            backoff = Duration::from_millis(200);
            if hex16(&conn.peer.device_id) == self.local_device_hex { continue; }

            let result = self.handle_incoming(&identity, conn);
            match result {
                Ok(msg) => {
                    self.push_history("接收", &msg);
                    self.state.lock().unwrap().last_result = msg;
                    self.data_version.fetch_add(1, Ordering::SeqCst); // 通知界面 reload
                }
                Err(e) => {
                    *self.server_failure.lock().unwrap() = e.clone();
                    self.state.lock().unwrap().failed = true;
                    self.push_history("接收失败", &e);
                }
            }
        }
    }

    fn handle_incoming(&self, identity: &DeviceIdentity, mut conn: Connection) -> Result<String, String> {
        let device_hex = hex16(&conn.peer.device_id);
        let mut store = self.open_store(&identity)?;
        // 公钥固定：已配对设备密钥变化即拒绝。
        if let Some(existing) = store.peer_by_id(&conn.peer.device_id)? {
            if existing.ed25519_pub != conn.peer.ed25519_public {
                return Err("对端身份密钥发生变化，请重新配对".into());
            }
        } else {
            // 首次配对：生成 SAS 待确认，阻塞等待前端显式确认。
            let token = self.begin_pairing(&conn)?;
            self.wait_pairing_approval(&token)?;
        }
        let blobs = itm_sync::blob::BlobStore::new(&self.root.join("blobs"))?;
        let stats = serve_once(&mut store, Some(&blobs), &mut conn)?;
        store.save_peer(
            &conn.peer.device_id,
            &conn.peer.ed25519_public,
            &conn.peer.x25519_public,
            &conn.remote_addr,
        )?;
        self.record_peer_addr(&device_hex, &conn.remote_addr, "");
        Ok(format!("接收完成：拉取 {} 条，照片 {} 张", stats.pulled, stats.photos_pulled))
    }

    /// 客户端主动同步到指定地址（首次配对会等待 SAS 校验码确认）。
    pub fn sync_now(self: &Arc<Self>, addr: &str) -> Result<String, String> {
        {
            // 检查与置位必须在同一把锁内，避免两个并发请求同时通过检查。
            let mut st = self.state.lock().unwrap();
            if st.running { return Err("正在同步中".into()); }
            st.running = true;
            st.phase = "连接中".into();
            st.started_at = now_secs();
        }
        if self.paused.load(Ordering::SeqCst) {
            let mut st = self.state.lock().unwrap();
            st.running = false;
            st.phase.clear();
            return Err("同步已暂停".into());
        }
        let result = self.do_sync(addr);
        {
            let mut st = self.state.lock().unwrap();
            st.running = false;
            st.phase.clear();
            match &result {
                Ok(m) => { st.last_result = m.clone(); st.failed = false; st.last_sync_secs = now_secs(); self.data_version.fetch_add(1, Ordering::SeqCst); }
                Err(e) => { st.last_error = e.clone(); st.failed = true; }
            }
        }
        let _ = result.as_ref().map(|m| self.push_history("发送", m)).map_err(|e| self.push_history("发送失败", e));
        result
    }

    fn do_sync(&self, addr: &str) -> Result<String, String> {
        let identity = DeviceIdentity::load_or_create(&self.root.join("sync"))?;
        let mut store = self.open_store(&identity)?;
        let mut conn = Connection::connect(addr, &identity.keys, None)?;
        if let Some(existing) = store.peer_by_id(&conn.peer.device_id)? {
            if existing.ed25519_pub != conn.peer.ed25519_public {
                return Err("对端身份密钥发生变化，请重新配对".into());
            }
        } else {
            let token = self.begin_pairing(&conn)?;
            self.wait_pairing_approval(&token)?;
        }
        { let mut st = self.state.lock().unwrap(); st.phase = "同步中".into();
          st.total = 0; st.done = 0; st.bytes_total = 0; st.bytes_done = 0; }
        let blobs = itm_sync::blob::BlobStore::new(&self.root.join("blobs"))?;
        let photos_root = self.root.join("photos");
        let stats = {
            let state = &self.state;
            let mut cb = |p: &itm_sync::replica::SyncProgress| {
                let mut st = state.lock().unwrap();
                st.phase = p.phase.to_string();
                st.total = p.total;
                st.done = p.done;
                st.bytes_total = p.bytes_total;
                st.bytes_done = p.bytes_done;
            };
            itm_sync::replica::client_sync_with_progress(
                &mut store, &mut conn, Some(&self.root.join("import")), &photos_root, &blobs, &mut cb,
            ).map_err(|e| e.to_string())?
        };
        let device_hex = hex16(&conn.peer.device_id);
        let forced_remote = self.config.lock().unwrap().manual_peers.iter().any(|p| p == addr);
        store.save_peer(
            &conn.peer.device_id,
            &conn.peer.ed25519_public,
            &conn.peer.x25519_public,
            &conn.remote_addr,
        )?;
        self.record_peer_addr_with_kind(&device_hex, &conn.remote_addr, "", forced_remote);
        let mut st = self.state.lock().unwrap();
        st.pulled = stats.pulled;
        st.pushed = stats.pushed;
        st.photos_pulled = stats.photos_pulled;
        Ok(format!("同步完成：拉取 {} / 推送 {} 条，照片 {} 张", stats.pulled, stats.pushed, stats.photos_pulled))
    }

    fn open_store(&self, identity: &DeviceIdentity) -> Result<itm_store::Store, String> {
        let mut store = itm_store::Store::open(&self.root.join("itm.db"))?;
        store.enable_sync(Box::new(identity.keys.clone()))?;
        store.ensure_initial_ops()?;
        Ok(store)
    }

    fn is_paired(&self, device_id: &[u8; 16]) -> bool {
        let Ok(identity) = DeviceIdentity::load_or_create(&self.root.join("sync")) else { return false };
        let Ok(mut store) = itm_store::Store::open(&self.root.join("itm.db")) else { return false };
        if store.enable_sync(Box::new(identity.keys.clone())).is_err() { return false; }
        store.peer_by_id(device_id).ok().flatten().is_some()
    }

    // ---- 配对确认 ----
    fn begin_pairing(&self, conn: &Connection) -> Result<String, String> {
        let token = format!("{:016x}", rand_u64());
        *self.pending.lock().unwrap() = Some(PendingPairing {
            code: conn.pairing_code.clone(),
            token: token.clone(),
            addr: conn.remote_addr.clone(),
            created: Instant::now(),
        });
        *self.approved.lock().unwrap() = None;
        Ok(token)
    }

    fn wait_pairing_approval(&self, token: &str) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(180);
        while Instant::now() < deadline {
            // 锁顺序与 confirm_pairing 保持一致：先 pending 后 approved，避免互锁。
            let approved = {
                let pending = self.pending.lock().unwrap();
                match pending.as_ref() {
                    Some(p) if p.token == token => {}
                    _ => return Err("配对请求已被新的对端替换，请重新确认".into()),
                }
                self.approved.lock().unwrap().as_deref() == Some(token)
            };
            if approved {
                *self.pending.lock().unwrap() = None;
                *self.approved.lock().unwrap() = None;
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.pending.lock().unwrap().take();
        Err("配对超时：未在 180 秒内确认校验码".into())
    }

    /// 前端提交配对确认。token 必须与当前待确认一致（防误触/重放）。
    pub fn confirm_pairing(&self, token: &str) -> Result<(), String> {
        let pending = self.pending.lock().unwrap();
        match pending.as_ref() {
            Some(p) if p.token == token && p.created.elapsed() < Duration::from_secs(180) => {
                *self.approved.lock().unwrap() = Some(token.to_string());
                Ok(())
            }
            _ => Err("没有待确认的配对，或校验码已过期".into()),
        }
    }

    pub fn pending_pairing_json(&self) -> Option<serde_json::Value> {
        self.pending.lock().unwrap().as_ref().map(|p| json!({
            "code": p.code, "token": p.token, "addr": p.addr,
            "expires_in": 180u64.saturating_sub(p.created.elapsed().as_secs())
        }))
    }

    // ---- 双路径地址簿：局域网优先，远程虚拟 IP 兜底 ----
    fn record_peer_addr(&self, device_hex: &str, addr: &str, name: &str) {
        self.record_peer_addr_with_kind(device_hex, addr, name, false);
    }

    /// `force_remote` 用于手动填写的远程虚拟 IP：即使与本机同在私网段也按远程记，
    /// 与局域网发现的地址分开保存，保证「局域网优先、远程兜底」。
    fn record_peer_addr_with_kind(&self, device_hex: &str, addr: &str, name: &str, force_remote: bool) {
        let Some(_) = split_host_port(addr) else { return };
        let is_lan = !force_remote && is_lan_addr(addr);
        let mut routes = self.peer_routes.lock().unwrap().clone();
        let entry = routes.entry(device_hex.to_string()).or_default();
        if is_lan {
            entry.lan = addr.to_string();
            entry.kind = "lan".into();
        } else {
            entry.remote = addr.to_string();
            if entry.lan.is_empty() { entry.kind = "remote".into(); }
        }
        if !name.is_empty() { entry.name = name.to_string(); }
        let _ = save_routes(&self.root.join("sync").join("peers.json"), &routes);
        *self.peer_routes.lock().unwrap() = routes;
        self.peer_addrs.lock().unwrap().insert(device_hex.to_string(), addr.to_string());
    }

    /// 本机机器标识（供同机多实例识别）。
    pub fn local_machine(&self) -> &str { &self.local_machine }

    /// 设置某台已配对设备的双路径地址（局域网优先，供配置与测试用）。
    pub fn set_peer_routes(&self, device_hex: &str, lan: &str, remote: &str) {
        let mut routes = self.peer_routes.lock().unwrap().clone();
        let entry = routes.entry(device_hex.to_string()).or_default();
        entry.lan = lan.to_string();
        entry.remote = remote.to_string();
        entry.kind = if lan.is_empty() { "remote".into() } else { "lan".into() };
        let _ = save_routes(&self.root.join("sync").join("peers.json"), &routes);
        *self.peer_routes.lock().unwrap() = routes;
    }

    /// 最近一次实际通信成功的地址。
    pub fn last_peer_addr(&self, device_hex: &str) -> Option<String> {
        self.peer_addrs.lock().unwrap().get(device_hex).cloned()
    }

    fn peer_candidates(&self, device_hex: &str) -> Vec<String> {
        let routes = self.peer_routes.lock().unwrap().clone();
        let mut out: Vec<String> = Vec::new();
        let mut push = |a: &str| {
            if !a.is_empty() && !out.iter().any(|x| x == a) { out.push(a.to_string()); }
        };
        if let Some(r) = routes.get(device_hex) {
            push(&r.lan); // 局域网优先
            push(&r.remote);
        }
        if let Some(a) = self.peer_addrs.lock().unwrap().get(device_hex).cloned() {
            push(&a);
        }
        out
    }

    /// 按「局域网优先、远程回退」同步一台已配对设备。
    pub fn sync_with_peer(self: &Arc<Self>, device_hex: &str) -> Result<String, String> {
        let candidates = self.peer_candidates(device_hex);
        if candidates.is_empty() {
            return Err("没有该设备的连接地址，请重新查找或填写远程 IP".into());
        }
        let mut last_err = String::new();
        for addr in candidates {
            match self.sync_now(&addr) {
                Ok(msg) => return Ok(msg),
                Err(e) => {
                    last_err = format!("{addr}：{e}");
                    self.push_history("发送失败", &last_err);
                }
            }
        }
        Err(format!("局域网与远程地址均连接失败；{last_err}"))
    }

    /// 向所有已配对设备按局域网优先同步一轮（本地变更事件驱动）。
    pub fn sync_all_paired(self: &Arc<Self>) -> usize {
        let Ok(peers) = self.list_peers() else { return 0 };
        let mut ok = 0;
        for p in peers {
            let Some(dev) = p.get("device").and_then(|v| v.as_str()) else { continue };
            if self.sync_with_peer(dev).is_ok() { ok += 1; }
        }
        ok
    }

    /// 本机业务数据写盘成功后调用：150ms 去抖，只合并连续写入，空闲时零开销。
    pub fn notify_local_change(self: &Arc<Self>) {
        if self.paused.load(Ordering::SeqCst) || !self.config.lock().unwrap().enabled { return; }
        if self.list_peers().map(|p| p.is_empty()).unwrap_or(true) { return; }
        let seq = self.change_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let svc = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            if svc.change_seq.load(Ordering::SeqCst) != seq { return; }
            let _ = svc.sync_all_paired();
        });
    }

    // ---- 发现 / 配置 / 状态 ----
    pub fn discover(&self) -> Result<Vec<DiscoveredPeer>, String> {
        let id = parse_hex16(&self.local_device_hex).unwrap_or([0; 16]);
        let peers = itm_sync::discover::discover_with_port(id, Duration::from_millis(1800), self.discover_port, &[])?;
        *self.discovered.lock().unwrap() = peers.clone();
        self.state.lock().unwrap().last_check_secs = now_secs();
        Ok(peers)
    }

    /// 用户点「重新查找设备」：广播一次并对发现结果自动发起配对/同步。
    pub fn rediscover(self: &Arc<Self>) -> Result<Vec<DiscoveredPeer>, String> {
        let peers = self.discover()?;
        let svc = self.clone();
        std::thread::spawn(move || svc.auto_discover_once());
        Ok(peers)
    }

    /// 处理已发现的设备：已配对直接同步，未配对自动发起 SAS 确认流程。
    /// 同机多实例按 machine 标识跳过，绝不自动跟自己配对；旧格式无 machine 时再按本机 IP 兜底。
    pub fn auto_discover_once(self: &Arc<Self>) {
        let peers = self.discovered.lock().unwrap().clone();
        for p in peers {
            if !p.machine.is_empty() && p.machine == self.local_machine { continue; }
            let Some((host, _)) = split_host_port(&p.addr) else { continue };
            if p.machine.is_empty() && host.parse::<IpAddr>().is_ok_and(|ip| is_self_ip(&ip)) { continue; }
            let device_id = p.device_id;
            let paired = self.is_paired(&device_id);
            if !paired && !p.auto_pair { continue; }
            let dev = hex16(&device_id);
            self.record_peer_addr(&dev, &p.addr, &p.name);
            if paired {
                let _ = self.sync_with_peer(&dev);
            } else {
                let svc = self.clone();
                let addr = p.addr.clone();
                std::thread::spawn(move || { let _ = svc.sync_now(&addr); });
            }
        }
    }

    /// 手动填多个远程 IP（逗号/空格/分号/换行分隔），逐个快速探测并发起配对/同步。
    pub fn connect_manual_addrs(self: &Arc<Self>, input: &str) -> serde_json::Value {
        let mut results: Vec<serde_json::Value> = Vec::new();
        let mut saved: Vec<String> = Vec::new();
        let mut ok_count = 0usize;
        let mut self_count = 0usize;
        for raw in input.split(|c: char| matches!(c, '，' | ',' | '；' | ';') || c.is_whitespace()) {
            let raw = raw.trim();
            if raw.is_empty() || saved.len() >= 32 { continue; }
            let (host, port) = split_host_port(raw).unwrap_or_else(|| (raw.to_string(), self.sync_port));
            let addr = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
            if !saved.iter().any(|x| x == &addr) { saved.push(addr.clone()); }
            if host.split('%').next().and_then(|h| h.parse::<IpAddr>().ok()).is_some_and(|ip| is_self_ip(&ip)) {
                self_count += 1;
                results.push(json!({"addr": addr, "ok": true, "self": true, "note": "本机，已跳过"}));
                continue;
            }
            let Ok(sock) = addr.parse::<SocketAddr>() else {
                results.push(json!({"addr": addr, "ok": false, "error": "地址格式不正确"}));
                continue;
            };
            if TcpStream::connect_timeout(&sock, Duration::from_secs(2)).is_err() {
                results.push(json!({"addr": addr, "ok": false, "error": "连接失败，请确认对方已打开工作台"}));
                continue;
            }
            // 先落 manual_peers 再发起后台连接，确保连接成功时按「远程」归类，不被局域网推断覆盖。
            {
                let mut cfg = self.config.lock().unwrap().clone();
                if !cfg.manual_peers.contains(&addr) { cfg.manual_peers.push(addr.clone()); }
                let _ = self.save_config(cfg);
            }
            let svc = self.clone();
            let a = addr.clone();
            std::thread::spawn(move || { let _ = svc.sync_now(&a); });
            ok_count += 1;
            results.push(json!({
                "addr": addr, "ok": true,
                "note": "已发起连接；首次配对请在同步中心确认校验码"
            }));
        }
        let mut cfg = self.config.lock().unwrap().clone();
        cfg.manual_peers = saved.clone();
        let _ = self.save_config(cfg);
        json!({
            "results": results, "manual_peers": saved,
            "ok_count": ok_count, "self_count": self_count
        })
    }

    /// 快速探测所有已知路径的在线状态（端口可达，不传业务数据）。
    pub fn probe_addrs(&self) -> Vec<serde_json::Value> {
        let mut addrs: Vec<(String, &str)> = Vec::new();
        let routes = self.peer_routes.lock().unwrap().clone();
        for r in routes.values() {
            if !r.lan.is_empty() { addrs.push((r.lan.clone(), "lan")); }
            if !r.remote.is_empty() { addrs.push((r.remote.clone(), "remote")); }
        }
        for a in &self.config.lock().unwrap().manual_peers {
            if !addrs.iter().any(|(x, _)| x == a) { addrs.push((a.clone(), "remote")); }
        }
        let now = now_secs();
        let mut cache = self.probe_cache.lock().unwrap();
        addrs.into_iter().map(|(addr, kind)| {
            let online = if let Some(&(v, ts)) = cache.get(&addr) {
                if now.saturating_sub(ts) < 2 { v }
                else { probe_tcp(&addr, cache.get(&addr).map(|(v, _)| *v)) }
            } else {
                probe_tcp(&addr, None)
            };
            cache.insert(addr.clone(), (online, now));
            json!({"addr": addr, "kind": kind, "online": online})
        }).collect()
    }

    pub fn save_config(&self, cfg: SyncConfig) -> Result<(), String> {
        let path = self.root.join("sync").join("config.json");
        let tmp = path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
        *self.config.lock().unwrap() = cfg;
        Ok(())
    }

    pub fn set_paused(&self, paused: bool) { self.paused.store(paused, Ordering::SeqCst); }

    pub fn remove_peer(&self, addr: &str) -> Result<(), String> {
        let identity = DeviceIdentity::load_or_create(&self.root.join("sync"))?;
        let mut store = self.open_store(&identity)?;
        // 既接受纯 32 位设备 ID，也接受同步中心传来的 IP/地址。
        let dev = if let Ok(dev) = hex16_to_bytes(addr) {
            dev
        } else {
            let found = self.list_peers().ok().and_then(|rows| {
                rows.into_iter().find(|p| {
                    p.get("addr").and_then(|v| v.as_str()) == Some(addr)
                        || p.get("name").and_then(|v| v.as_str()) == Some(addr)
                }).and_then(|p| p.get("device").and_then(|v| v.as_str()).and_then(parse_hex16))
            });
            match found {
                Some(d) => d,
                None => return Err("未找到该配对设备，请用设备 ID 或同步中心显示的地址解绑".into()),
            }
        };
        store.remove_peer(&dev)?;
        let dev_hex = hex16(&dev);
        self.peer_addrs.lock().unwrap().remove(&dev_hex);
        let mut routes = self.peer_routes.lock().unwrap().clone();
        routes.remove(&dev_hex);
        let _ = save_routes(&self.root.join("sync").join("peers.json"), &routes);
        *self.peer_routes.lock().unwrap() = routes;
        Ok(())
    }

    fn push_history(&self, action: &str, detail: &str) {
        let mut h = self.history.lock().unwrap();
        // 前端同步弹窗读 {ts,time,kind,peer,note,items}；把 action/detail 映射到可显示字段。
        h.push(json!({
            "ts": now_secs(), "time": now_secs(), "kind": action,
            "peer": "", "note": detail, "items": [],
            "action": action, "detail": detail
        }));
        if h.len() > 100 { h.remove(0); }
    }

    /// 前端 /api/sync2/status 的完整状态对象。
    pub fn status_json(&self) -> serde_json::Value {
        let cfg = self.config.lock().unwrap().clone();
        let st = self.state.lock().unwrap().clone();
        let peers_raw = self.list_peers().unwrap_or_default();
        let discovered: Vec<serde_json::Value> = self.discovered.lock().unwrap().iter().map(|p| json!({
            "name": p.name, "addr": p.addr, "device_id": hex16(&p.device_id),
            "tcp_port": p.tcp_port, "machine": p.machine, "auto_pair": p.auto_pair
        })).collect();
        let routes = self.peer_routes.lock().unwrap().clone();
        let probes = self.probe_addrs();
        let probe_of = |addr: &str| -> bool {
            probes.iter().find(|p| p["addr"] == addr)
                .and_then(|p| p["online"].as_bool()).unwrap_or(false)
        };
        // 前端同步弹窗期望的 computers 结构：self 条目 + 已配对设备的局域网/远程两条路径。
        // 字段 isSelf/online/lanOnline/remoteOnline/addr/extraAddrs/remoteAddr/lanAddr。
        let self_lan = local_ipv4s().first().map(|ip| ip.to_string()).unwrap_or_default();
        let mut computers: Vec<serde_json::Value> = vec![json!({
            "isSelf": true, "name": self.local_name, "addr": "本机",
            "online": true, "lanOnline": true, "remoteOnline": false,
            "lan": self_lan, "remote": "",
            "lanAddr": self_lan, "remoteAddr": "", "extraAddrs": [], "kind": "self"
        })];
        let mut online_devices = 0usize;
        for p in &peers_raw {
            let dev = p.get("device").and_then(|v| v.as_str()).unwrap_or("");
            let name = p.get("name").cloned().unwrap_or(json!(""));
            let r = routes.get(dev).cloned().unwrap_or_default();
            let addr = p.get("addr").and_then(|v| v.as_str()).unwrap_or("");
            let lan = if r.lan.is_empty() && is_lan_addr(addr) { addr.to_string() } else { r.lan };
            let remote = r.remote;
            let lan_online = !lan.is_empty() && probe_of(&lan);
            let remote_online = !remote.is_empty() && probe_of(&remote);
            if lan_online || remote_online { online_devices += 1; }
            if !lan.is_empty() {
                computers.push(json!({
                    "isSelf": false, "name": name, "addr": lan,
                    "online": lan_online, "lanOnline": lan_online, "remoteOnline": false,
                    "lan": host_of(&lan), "remote": "",
                    "lanAddr": lan, "remoteAddr": "", "extraAddrs": [], "kind": "lan",
                    "device": dev
                }));
            }
            if !remote.is_empty() {
                computers.push(json!({
                    "isSelf": false, "name": name, "addr": remote,
                    "online": remote_online, "lanOnline": false, "remoteOnline": remote_online,
                    "lan": "", "remote": host_of(&remote),
                    "lanAddr": "", "remoteAddr": remote, "extraAddrs": [], "kind": "remote",
                    "device": dev
                }));
            }
            if lan.is_empty() && remote.is_empty() && !addr.is_empty() {
                computers.push(json!({
                    "isSelf": false, "name": name, "addr": addr,
                    "online": false, "lanOnline": false, "remoteOnline": false,
                    "lan": "", "remote": host_of(addr),
                    "lanAddr": "", "remoteAddr": addr, "extraAddrs": [], "kind": "remote",
                    "device": dev
                }));
            }
        }
        let peer_count = peers_raw.len();
        let last_check_text = if st.last_check_secs > 0 { format_ago(st.last_check_secs) } else { String::new() };
        let last_sync_text = if st.last_sync_secs > 0 { format_ago(st.last_sync_secs) } else { String::new() };
        let pending = self.pending_pairing_json();
        json!({
            "enabled": cfg.enabled,
            "port": self.sync_port,
            "peer": "",
            "peer_list": cfg.manual_peers,
            "manual_peers": cfg.manual_peers,
            "peers": peers_raw,
            "peer_count": peer_count,
            "computers": computers,
            "connected_count": online_devices,
            "offline_count": peer_count.saturating_sub(online_devices),
            "online_count": online_devices,
            "auto_discover": cfg.auto_discover,
            "sync_photos": cfg.sync_photos,
            "clock_skew": 0,
            "conflict_files": 0,
            "manifest_files": 0,
            "manifest_truncated": false,
            "manifest_limit": 120000,
            "machine": self.local_name,
            "name": self.local_name,
            "local_ips": local_ips(),
            "running": st.running,
            "elapsed_secs": if st.running && st.started_at > 0 { now_secs().saturating_sub(st.started_at) } else { 0 },
            "progress_percent": if st.running {
                let real = if st.bytes_total > 0 { (st.bytes_done * 100 / st.bytes_total) as u32 }
                           else if st.total > 0 { (st.done * 100 / st.total) as u32 }
                           else { 0 };
                if real > 0 { real.min(99) } else {
                    let el = now_secs().saturating_sub(st.started_at);
                    ((el * 12) + 5).min(95) as u32
                }
            } else if st.failed { 0 } else { 100 },
            "paused": self.paused.load(Ordering::SeqCst),
            "peer_online": online_devices > 0,
            "last_sync": st.last_sync_secs,
            "last_check": st.last_check_secs,
            "last_sync_text": last_sync_text,
            "last_check_text": last_check_text,
            "last_result": st.last_result,
            "last_error": st.last_error,
            "sync_failed": st.failed,
            "phase": st.phase,
            "total": if st.total > 0 { st.total } else { (st.pulled + st.pushed) as u64 },
            "done": if st.total > 0 { st.done } else { (st.pulled + st.pushed) as u64 },
            "bytes_total": st.bytes_total,
            "bytes_done": st.bytes_done,
            "pulled": st.pulled,
            "pushed": st.pushed,
            "photos_pulled": st.photos_pulled,
            "deleted": 0,
            "conflicts": 0,
            "server_status": self.server_status.lock().unwrap().clone(),
            "server_failure": self.server_failure.lock().unwrap().clone(),
            "discovered": discovered,
            "pending_pairing": pending
        })
    }

    pub fn history_json(&self) -> serde_json::Value {
        json!(self.history.lock().unwrap().clone())
    }

    pub fn list_peers(&self) -> Result<Vec<serde_json::Value>, String> {
        let identity = DeviceIdentity::load_or_create(&self.root.join("sync"))?;
        let mut store = itm_store::Store::open(&self.root.join("itm.db"))?;
        let addrs = self.peer_addrs.lock().unwrap().clone();
        let rows = store.peers()?;
        Ok(rows.into_iter().map(|p| {
            let dev = hex16(&p.device);
            // 优先用本次会话记录的地址；重启后回退到历史 name（save_peer 曾把地址写进 name）。
            let addr = addrs.get(&dev).cloned()
                .unwrap_or_else(|| p.name.clone());
            json!({
                "name": p.name,
                "device": dev,
                "addr": addr,
                "status": "已配对",
                "last_seen_at": p.last_seen_at
            })
        }).collect())
    }
}

fn load_config(path: &Path) -> SyncConfig {
    std::fs::read_to_string(path).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn load_routes(path: &Path) -> HashMap<String, PeerAddrInfo> {
    std::fs::read_to_string(path).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_routes(path: &Path, routes: &HashMap<String, PeerAddrInfo>) -> Result<(), String> {
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(routes).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

pub fn hex16(bytes: &[u8; 16]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn parse_hex16(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 { return None; }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&s[i*2..i*2 + 2], 16).ok()?;
    }
    Some(out)
}

fn hex16_to_bytes(_addr: &str) -> Result<[u8; 16], String> {
    // 地址形如 device_id@ip:port 或纯 device_id；这里只接受纯 32 位 hex。
    if _addr.len() == 32 { parse_hex16(_addr).ok_or("非法设备 ID".into()) }
    else { Err("请用设备 ID 解绑".into()) }
}

fn rand_u64() -> u64 {
    use std::hash::{BuildHasher, Hash, Hasher};
    // 用标准库 RandomState 的 OS 随机种子，混合进程号、时间与序号；
    // 不再用栈地址异或（同一调用点地址固定，等于只由纳秒决定）。
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    std::process::id().hash(&mut h);
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0).hash(&mut h);
    static SEQ: AtomicU64 = AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed).hash(&mut h);
    h.finish()
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "本机".into())
}

fn local_ips() -> Vec<String> {
    let mut out = local_ipv4s().iter().map(|ip| ip.to_string()).collect::<Vec<_>>();
    out.push("127.0.0.1".into());
    out
}

/// 枚举本机所有 IPv4 网卡地址（出口 + 各定向广播网卡），不启外部进程。
fn local_ipv4s() -> Vec<Ipv4Addr> {
    let mut out: Vec<Ipv4Addr> = vec![Ipv4Addr::LOCALHOST];
    let mut push = |ip: Ipv4Addr| {
        if !ip.is_unspecified() && !ip.is_link_local() && !out.contains(&ip) { out.push(ip); }
    };
    if let Ok(s) = UdpSocket::bind("0.0.0.0:0") {
        if s.connect("8.8.8.8:80").is_ok() {
            if let Ok(a) = s.local_addr() { if let IpAddr::V4(v4) = a.ip() { push(v4); } }
        }
    }
    out
}

fn is_self_ip(ip: &IpAddr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() { return true; }
    match ip {
        IpAddr::V4(v4) => local_ipv4s().contains(v4),
        IpAddr::V6(_) => false,
    }
}

fn host_of(addr: &str) -> String {
    split_host_port(addr).map(|(h, _)| h).unwrap_or_default()
}

fn split_host_port(addr: &str) -> Option<(String, u16)> {
    let addr = addr.trim();
    if let Ok(sa) = addr.parse::<SocketAddr>() {
        return Some((sa.ip().to_string(), sa.port()));
    }
    if let Some(rest) = addr.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = tail.strip_prefix(':')?.parse().ok()?;
        return Some((host.to_string(), port));
    }
    if let Some((host, port)) = addr.rsplit_once(':') {
        if !host.contains(':') {
            return Some((host.to_string(), port.parse().ok()?));
        }
    }
    if addr.parse::<IpAddr>().is_ok() {
        return Some((addr.to_string(), sync_port()));
    }
    None
}

/// 是否属于本机所在局域网（同 /24 或同常见私网段；手动填写的远程 IP 由调用方强制归为 remote）。
/// 本机可能有多块网卡（物理 + 蒲公英等虚拟网），出口 IP 未必是物理网卡，
/// 所以同属 RFC1918 私网时按局域网处理，避免把真实局域网对端错判成远程。
fn is_lan_addr(addr: &str) -> bool {
    let Some((host, _)) = split_host_port(addr) else { return false };
    let Ok(ip) = host.parse::<IpAddr>() else { return false };
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_loopback() || v4.is_link_local() { return true; }
            let locals = local_ipv4s();
            let prefix = |a: Ipv4Addr| u32::from(a) & 0xffff_ff00;
            if locals.iter().any(|&l| prefix(l) == prefix(v4)) { return true; }
            v4.is_private() && locals.iter().any(|&l| l.is_private())
        }
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unicast_link_local(),
    }
}

fn probe_tcp(addr: &str, previous: Option<bool>) -> bool {
    let Some(sock) = addr.parse::<SocketAddr>().ok() else { return false };
    // 上次在线时多给一点时间，离线时用短超时，避免状态弹窗卡住。
    let timeout = if previous.unwrap_or(false) { Duration::from_millis(400) } else { Duration::from_millis(180) };
    TcpStream::connect_timeout(&sock, timeout).is_ok()
}

/// 把 Unix 秒转成"刚刚 / N 分钟前 / N 小时前 / 日期"文案。
fn format_ago(secs: u64) -> String {
    if secs == 0 { return String::new(); }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let d = now.saturating_sub(secs);
    if d < 60 { "刚刚".into() }
    else if d < 3600 { format!("{} 分钟前", d / 60) }
    else if d < 86400 { format!("{} 小时前", d / 3600) }
    else { format!("{} 天前", d / 86400) }
}
