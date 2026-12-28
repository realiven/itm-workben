//! 无 UI 的同步服务编排：开箱即用的全自动局域网同步。
//!
//! 设计目标（2026-12-24 用户要求「开箱即用、全自动、简单高效」）：
//! - 启动即监听并自动发现附近电脑；发现后自动完成 Noise XX 握手、首次信任（TOFU）
//!   并直接双向同步，不再需要人工发现/连接/核对配对码/勾选/开启。
//! - 已配对设备公钥固定：对端密钥变化一律拒绝，防止中间人替换身份。
//! - 固定顺序同步：连接 → 核对身份 → 初始数据 → 拉取记录 → 推送记录 → 照片。
//! - 全程实时进度：阶段、百分比、条数/字节、速度、已用时间、预计剩余时间、明细日志。
//! - 同一时刻只允许一个同步会话（本机发起或接收都算），并发请求明确报「正在同步中」，
//!   避免两端同时发起造成互相等待或数据竞争。
//! - 局域网优先，远程虚拟 IP 兜底；本地写入 150ms 去抖后自动推送。

use itm_sync::discover::{
    bind_responder, discover_with_port_full, machine_token, respond_step_peer, DiscoveredPeer,
};
use itm_sync::identity::DeviceIdentity;
use itm_sync::protocol::Message;
use itm_sync::replica::{
    client_sync_full_opts, serve_once_with_progress_opts, PeerIdentityGuard, SyncProgress,
};
use itm_sync::transport::Connection;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const SYNC_PORT: u16 = 7837;
pub const DISCOVERY_PORT: u16 = 7838;
const DISCOVER_TIMEOUT: Duration = Duration::from_millis(1800);
const MAX_DETAIL_LINES: usize = 40;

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

fn default_true() -> bool { true }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SyncConfig {
    /// 自动同步总开关（默认开启）。
    pub enabled: bool,
    /// 是否参与局域网发现与自动同步。
    #[serde(default = "default_true")]
    pub auto_discover: bool,
    #[serde(default = "default_true")]
    pub sync_photos: bool,
    #[serde(default)]
    pub manual_peers: Vec<String>,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self { enabled: true, auto_discover: true, sync_photos: true, manual_peers: Vec::new() }
    }
}

/// 已配对设备的双路径地址簿。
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
    /// 兼容旧配置保留；新版本所有已配对设备都自动同步（始终视为 true）。
    #[serde(default)]
    pub sync: Option<bool>,
}

/// 同步状态快照（界面 300ms 轮询读取）。
#[derive(Clone, Debug, Default)]
pub struct SyncStatsSnapshot {
    pub last_result: String,
    pub last_error: String,
    pub last_sync_secs: u64,
    pub last_check_secs: u64,
    pub pulled: usize,
    pub pushed: usize,
    pub photos_pulled: usize,
    pub photos_sent: usize,
    pub bytes_received: u64,
    pub bytes_sent: u64,
    pub photos_skipped: usize,
    pub photos_notice: String,
    /// 当前阶段（连接对端 / 核对身份 / 拉取初始数据 / 拉取记录 / 推送记录 / 同步照片 / 完成）。
    pub phase: String,
    pub running: bool,
    /// 本次会话是否已完成加密连接握手（false 表示还在 TCP 连接/握手中，尚未真正连上）。
    pub connected: bool,
    pub failed: bool,
    /// 失败类别："" 普通同步错误 / "connect" 未连上或对端忙、未开启 / "security" 密钥或身份安全拒绝。
    pub error_kind: String,
    /// 用户关闭自动同步/暂停时中止当前会话（不是失败）。
    pub cancelled: bool,
    pub started_at: u64,
    pub started_ms: u64,
    pub finished_ms: u64,
    pub total: u64,
    pub done: u64,
    pub bytes_total: u64,
    pub bytes_done: u64,
    /// 当前阶段开始时间（毫秒），用于按本阶段真实网络字节计算传输速度而非全会话均值。
    pub phase_started_ms: u64,
    pub peer_name: String,
    pub peer_addr: String,
    pub peer_device: String,
    /// "out" 本机发起；"in" 对方发起。
    pub direction: String,
    /// 0–100 的总体进度（单调递增，完成时 100）。
    pub percent: f64,
    /// 界面步骤序号：1 连接、2 记录、3 照片、4 完成。
    pub step: u8,
    /// 当前是否处于不定进度态（被动向对方发送照片，分母取决于对方实时索要，不显示假分母百分比）。
    pub indeterminate: bool,
    /// 当前照片子阶段标记（"" / "passive-send" / "active-pull"）。
    pub stage_hint: String,
    /// 本次会话是否由用户手动触发（用于决定失败/完成是否弹提示）。
    pub user_initiated: bool,
    /// 本次会话是否真的收到了对端的新数据（决定是否需要刷新页面）。
    pub data_changed: bool,
    /// 本轮是否确有业务数据传输（有增量记录或需走网络的差集照片）。
    /// 空核对（只握手、比对哈希但零增量）始终为 false，前端据此完全静默、不弹进度卡。
    pub has_work: bool,
    /// 最近 40 条进度明细（带时间）。
    pub details: Vec<String>,
}

impl SyncStatsSnapshot {
    fn reset_session(&mut self, direction: &str, peer_name: &str, peer_addr: &str, user_initiated: bool) {
        let now_ms = now_millis();
        self.running = true;
        self.connected = false;
        self.failed = false;
        self.error_kind.clear();
        self.cancelled = false;
        self.phase = "连接对端".into();
        self.step = 1;
        self.started_at = now_secs();
        self.started_ms = now_ms;
        self.finished_ms = 0;
        self.total = 0;
        self.done = 0;
        self.bytes_total = 0;
        self.bytes_done = 0;
        self.phase_started_ms = now_ms;
        self.pulled = 0;
        self.pushed = 0;
        self.photos_pulled = 0;
        self.photos_sent = 0;
        self.bytes_received = 0;
        self.bytes_sent = 0;
        self.photos_skipped = 0;
        self.photos_notice.clear();
        self.percent = 2.0;
        self.indeterminate = false;
        self.stage_hint.clear();
        self.direction = direction.into();
        self.peer_name = peer_name.into();
        self.peer_addr = peer_addr.into();
        self.peer_device.clear();
        self.user_initiated = user_initiated;
        self.data_changed = false;
        self.has_work = false;
        self.details.clear();
    }

    fn push_detail(&mut self, text: &str) {
        self.details.push(format!("{} {}", format_clock(now_secs()), text));
        if self.details.len() > MAX_DETAIL_LINES {
            let drain = self.details.len() - MAX_DETAIL_LINES;
            self.details.drain(0..drain);
        }
    }
}

/// 一次同步会话的守卫：无论正常返回、出错还是 panic，都会释放互斥并复位运行状态。
struct SessionGuard<'a> {
    svc: &'a SyncService,
    active: bool,
}

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        let mut had_failed = false;
        if self.active {
            {
                let mut st = self.svc.state.lock().unwrap();
                had_failed = st.failed;
                st.running = false;
                st.connected = false;
                st.indeterminate = false;
                st.finished_ms = now_millis();
                if st.phase.is_empty() {
                    st.phase = "完成".into();
                }
                if !st.failed && !st.cancelled {
                    st.step = 4;
                    st.percent = 100.0;
                }
            }
            self.svc.invalidate_peers_cache();
            self.svc.refresh_conflicts_count();
            self.svc.sync_gate.store(false, Ordering::SeqCst);
        }
        // 会话释放总锁后的事件驱动接力：成功且本地还有未覆盖新写入时 150ms 内接力；
        // 失败（超时/对端忙/网络中断）时不再 150ms 立即重连互撞，至少退避 1.5s 再补推，由有界退避序列继续接管。
        self.svc.kick_unpushed_push_after_session(had_failed);
    }
}

pub struct SyncService {
    root: PathBuf,
    pub config: Mutex<SyncConfig>,
    pub state: Mutex<SyncStatsSnapshot>,
    /// 最近一次局域网发现的设备（只用于展示；发现后自动连接同步）。
    pub discovered: Mutex<Vec<DiscoveredPeer>>,
    peer_addrs: Mutex<HashMap<String, String>>,
    peer_routes: Mutex<HashMap<String, PeerAddrInfo>>,
    /// 在线状态缓存（探测或成功同步后更新），status_json 只读缓存，绝不在状态接口里做网络探测。
    online_cache: Mutex<HashMap<String, (bool, u64)>>,
    /// 连不上的设备自动重试冷却表：device_hex -> (连续失败次数, 冷却截止 unix 秒)。
    /// 防止对方广播/本地保存反复触发对同一不可达地址的高频握手；手动同步与用户开启开关不受限。
    peer_cooldown: Mutex<HashMap<String, (u32, u64)>>,
    /// 每台设备最近一次成功完成双向同步的时刻（毫秒）：用于合并 4 秒内由双向同时启动互连、
    /// 对端忙短退避重试引起的紧接重复空连接；打开开关、恢复暂停、本地新数据写入与用户手动同步
    /// 都会清空本窗口立即真连，保证该同步时绝不被延迟。
    peer_last_ok_ms: Mutex<HashMap<String, u64>>,
    change_seq: AtomicU64,
    /// 最近一次「完整成功的出站同步」在会话开始时刻覆盖到的本地 `change_seq` 水位。
    /// 只要 `change_seq > covered_change_seq`，说明本地仍有新写入没被出站同步确认带走，必须补推。
    covered_change_seq: AtomicU64,
    /// 逐对端覆盖水位：device_hex（或 manual 地址键 `addr:<addr>`）→ 已被该对端完整出站同步覆盖的 `change_seq`。
    /// 防止「给在线的 B 同步成功就推满全局 covered_change_seq，离线 C 被误判已推送而停止补推」。
    peer_covered_seq: Mutex<HashMap<String, u64>>,
    /// 本地写入补推专用的排程序号：只被「新补推排程接管」推进，任何同步成功都不会碰它，
    /// 杜绝原先借用 `retry_seq` 导致「本轮成功把本轮期间新写入的补推任务误杀」的根因。
    push_seq: AtomicU64,
    /// 连续补推未成功时的退避截止时间（毫秒），会话结束钩子接力时尊重该下限，防止把退避压成 150ms 自旋。
    push_not_before_ms: AtomicU64,
    push_retry_attempt: AtomicU64,
    retry_seq: AtomicU64,
    self_weak: OnceLock<Weak<SyncService>>,
    local_machine: String,
    sync_port: u16,
    discover_port: u16,
    paused: AtomicBool,
    server_status: Mutex<String>,
    server_failure: Mutex<String>,
    history: Mutex<Vec<serde_json::Value>>,
    local_device_hex: String,
    local_name: String,
    started: AtomicBool,
    /// 同一时刻只允许一个同步会话（本机发起或接收）。
    sync_gate: AtomicBool,
    /// 关闭自动同步/暂停时置位，正在进行的同步会话在下一个检查点立即中止。
    cancel_flag: AtomicBool,
    data_version: AtomicU64,
    /// peer 表数据库查询缓存（只缓存 `store.peers()` 的返回行，地址簿/在线态仍实时拼装），
    /// 避免每次状态轮询都 `Store::open` + `quick_check`。
    peers_cache: Mutex<Option<Vec<itm_store::PeerRow>>>,
    /// 未处理冲突条数缓存：仅启动加载、同步会话结束或外部调用 `refresh_conflicts_count` 时开库刷新，
    /// `status_json` 只读内存值。
    conflict_count_cache: AtomicU64,
    /// TOFU 持久绑定表：key（`name:<小写电脑名>` 或匿名时的 `key:<公钥hex>`） -> Ed25519 公钥 hex。
    trusted_keys: Arc<Mutex<BTreeMap<String, String>>>,
}

impl SyncService {
    pub fn data_version(&self) -> u64 { self.data_version.load(Ordering::SeqCst) }

    /// 是否有同步会话正在进行（界面锁定与后端拒绝写操作共用）。
    pub fn is_running(&self) -> bool {
        self.sync_gate.load(Ordering::SeqCst) || self.state.lock().unwrap().running
    }

    pub fn new(root: PathBuf) -> Result<Arc<Self>, String> {
        Self::with_ports(root, sync_port(), discovery_port())
    }

    pub fn with_ports(root: PathBuf, port: u16, discover_port: u16) -> Result<Arc<Self>, String> {
        let identity = DeviceIdentity::load_or_create(&root.join("sync"))?;
        let local_device = identity.keys.device_id();
        let device_hex = hex16(&local_device);
        let config = load_config(&root.join("sync").join("config.json"));
        let initial_cancel = !config.enabled;
        let name = hostname();
        let peer_routes = load_routes(&root.join("sync").join("peers.json"));
        let conflict_count_init = itm_store::Store::open(&root.join("itm.db"))
            .ok()
            .and_then(|s| s.conflict_count().ok())
            .unwrap_or(0) as u64;
        let trusted_keys_init: BTreeMap<String, String> =
            std::fs::read_to_string(root.join("sync").join("trusted_keys.json"))
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
        let history_init = load_persisted_history(&root.join("sync").join("sync_history.json"));
        let svc = Arc::new(Self {
            root,
            config: Mutex::new(config),
            state: Mutex::new(SyncStatsSnapshot::default()),
            discovered: Mutex::new(Vec::new()),
            peer_addrs: Mutex::new(HashMap::new()),
            peer_routes: Mutex::new(peer_routes),
            online_cache: Mutex::new(HashMap::new()),
            peer_cooldown: Mutex::new(HashMap::new()),
            peer_last_ok_ms: Mutex::new(HashMap::new()),
            change_seq: AtomicU64::new(0),
            covered_change_seq: AtomicU64::new(0),
            peer_covered_seq: Mutex::new(HashMap::new()),
            push_seq: AtomicU64::new(0),
            push_not_before_ms: AtomicU64::new(0),
            push_retry_attempt: AtomicU64::new(0),
            retry_seq: AtomicU64::new(0),
            self_weak: OnceLock::new(),
            local_machine: name.clone(),
            sync_port: port,
            discover_port,
            paused: AtomicBool::new(false),
            server_status: Mutex::new(String::new()),
            server_failure: Mutex::new(String::new()),
            history: Mutex::new(history_init),
            local_device_hex: device_hex,
            local_name: name,
            started: AtomicBool::new(false),
            sync_gate: AtomicBool::new(false),
            cancel_flag: AtomicBool::new(initial_cancel),
            data_version: AtomicU64::new(0),
            peers_cache: Mutex::new(None),
            conflict_count_cache: AtomicU64::new(conflict_count_init),
            trusted_keys: Arc::new(Mutex::new(trusted_keys_init)),
        });
        let _ = svc.self_weak.set(Arc::downgrade(&svc));
        Ok(svc)
    }

    fn invalidate_peers_cache(&self) {
        *self.peers_cache.lock().unwrap() = None;
    }

    /// 刷新未处理冲突数缓存：开一次库查完即关；供启动、同步会话结束及主控处理冲突后调用。
    pub fn refresh_conflicts_count(&self) {
        if let Ok(store) = itm_store::Store::open(&self.root.join("itm.db")) {
            if let Ok(n) = store.conflict_count() {
                self.conflict_count_cache.store(n as u64, Ordering::Relaxed);
            }
        }
    }

    fn sync_photos_enabled(&self) -> bool {
        self.config.lock().unwrap().sync_photos
    }

    /// 构造 TOFU 身份守卫闭包：在交换任何业务数据前校验「电脑名 -> Ed25519 公钥」绑定。
    /// 首次见到该名字时写入 `data/sync/trusted_keys.json`；同名不同密钥立即拒绝并记日志/历史。
    fn make_identity_guard<'a>(&'a self) -> impl Fn(&str, &[u8; 32]) -> Result<(), String> + 'a {
        move |peer_name: &str, pubkey: &[u8; 32]| -> Result<(), String> {
            let trimmed = peer_name.trim();
            let pub_hex = itm_sync::blob::hex(pubkey);
            // 对端未自报电脑名时按公钥本身作 key，避免不同匿名电脑共用 "anon" 互相误伤。
            let key = if !trimmed.is_empty() {
                format!("name:{}", trimmed.to_lowercase())
            } else {
                format!("key:{pub_hex}")
            };
            let mut map = self.trusted_keys.lock().unwrap();
            if let Some(bound_hex) = map.get(&key) {
                if bound_hex != &pub_hex {
                    drop(map);
                    let msg = format!(
                        "安全拒绝：电脑「{trimmed}」的身份密钥与此前配对绑定的不一致。为防止假冒设备篡改数据已拒绝同步。若对方确实重装了系统或更换电脑，请先在同步设备列表解绑原设备后再重新同步。"
                    );
                    crate::trace(&format!("TOFU 身份绑定拒绝：{key} 公钥与已绑定记录不一致"));
                    self.push_history("安全拒绝", &msg);
                    return Err(msg);
                }
                return Ok(());
            }
            map.insert(key, pub_hex);
            let dir = self.root.join("sync");
            let path = dir.join("trusted_keys.json");
            let write_res = (|| -> Result<(), String> {
                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let text = serde_json::to_string_pretty(&*map).map_err(|e| e.to_string())?;
                let tmp = dir.join("trusted_keys.json.tmp");
                std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
                if std::fs::rename(&tmp, &path).is_err() {
                    // Windows 上目标已存在时 rename 可能失败，先删旧文件再改名。
                    let _ = std::fs::remove_file(&path);
                    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
                }
                Ok(())
            })();
            drop(map);
            if let Err(e) = write_res {
                crate::trace(&format!("写入 trusted_keys.json 失败（不阻塞首次同步）：{e}"));
            }
            Ok(())
        }
    }

    /// 启动常驻服务：TCP 监听 + UDP 发现应答 + 启动后自动发现并同步一轮。
    /// 幂等；失败可再调用重试。
    pub fn start(self: &Arc<Self>) -> Result<(), String> {
        if self.started.load(Ordering::SeqCst) {
            return Ok(());
        }
        if self.started.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let cfg = self.config.lock().unwrap().clone();
        self.refresh_cancel_flag();
        let listener = match TcpListener::bind(("0.0.0.0", self.sync_port)) {
            Ok(l) => l,
            Err(e) => {
                self.started.store(false, Ordering::SeqCst);
                let msg = format!("同步端口 {} 监听失败：{e}", self.sync_port);
                *self.server_failure.lock().unwrap() = msg.clone();
                return Err(msg);
            }
        };
        *self.server_status.lock().unwrap() = format!("同步服务已监听 0.0.0.0:{}", self.sync_port);

        // UDP 发现应答：旧 responder 退出需要一点时间，短暂重试；失败如实上报。
        let mut sock = None;
        let mut bind_err = String::new();
        for _ in 0..10 {
            match bind_responder(self.discover_port) {
                Ok(s) => { sock = Some(s); break; }
                Err(e) => {
                    bind_err = e;
                    if !self.started.load(Ordering::SeqCst) { break; }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
        if let Some(sock) = sock {
            let svc = self.clone();
            std::thread::spawn(move || svc.respond_loop(sock));
        } else {
            *self.server_failure.lock().unwrap() = bind_err.clone();
            *self.server_status.lock().unwrap() =
                format!("同步服务已监听 TCP {}（局域网发现不可用：{bind_err}）", self.sync_port);
        }

        // TCP accept 线程（每个连接独立处理，避免一个卡住的握手阻塞其他设备）。
        let svc = self.clone();
        std::thread::spawn(move || svc.accept_loop(listener));

        // 启动后自动发现并同步一轮（用户不需要点任何按钮）。
        if cfg.enabled && cfg.auto_discover && !no_autodiscover() {
            let svc = self.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                if svc.started.load(Ordering::SeqCst) {
                    svc.auto_sync_now();
                }
            });
        }
        Ok(())
    }

    /// 关闭同步监听：置回未启动、停止 UDP 应答、唤醒 accept 线程。
    pub fn stop(&self) {
        if !self.started.swap(false, Ordering::SeqCst) {
            return;
        }
        self.retry_seq.fetch_add(1, Ordering::SeqCst);
        *self.server_status.lock().unwrap() = "同步已关闭".into();
        *self.server_failure.lock().unwrap() = String::new();
        let _ = TcpStream::connect(("127.0.0.1", self.sync_port));
    }

    /// 配置变更后立即生效：开启时自动发现并同步；关闭时立即中止当前同步并停止业务数据交换。
    pub fn apply_config(self: &Arc<Self>, cfg: SyncConfig) -> Result<(), String> {
        self.save_config(cfg.clone())?;
        self.refresh_cancel_flag();
        if cfg.enabled {
            *self.server_failure.lock().unwrap() = String::new();
            self.peer_last_ok_ms.lock().unwrap().clear();
            self.start()?;
            let svc = self.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(120));
                svc.peer_last_ok_ms.lock().unwrap().clear();
                svc.auto_sync_now();
            });
        } else {
            self.retry_seq.fetch_add(1, Ordering::SeqCst);
            *self.server_failure.lock().unwrap() = String::new();
            *self.server_status.lock().unwrap() =
                format!("自动同步已关闭（发现与连接仍可用）0.0.0.0:{}", self.sync_port);
        }
        Ok(())
    }

    fn refresh_cancel_flag(&self) {
        let cancel = self.paused.load(Ordering::SeqCst) || !self.config.lock().unwrap().enabled;
        self.cancel_flag.store(cancel, Ordering::SeqCst);
    }

    /// 自动同步一轮：广播发现 → 同步所有已知设备；失败则按退避策略重试。
    pub fn auto_sync_now(self: &Arc<Self>) {
        self.sync_round(false);
    }

    /// 用户点「立即同步」：广播发现 + 同步，失败/完成会给出明确提示。
    pub fn user_sync_now(self: &Arc<Self>) {
        self.sync_round(true);
    }

    fn sync_round(self: &Arc<Self>, user: bool) {
        if self.paused.load(Ordering::SeqCst) || !self.config.lock().unwrap().enabled {
            return;
        }
        if !self.started.load(Ordering::SeqCst) {
            return;
        }
        if self.config.lock().unwrap().auto_discover && !no_autodiscover() {
            let _ = self.discover();
        }
        let ok = self.sync_all_paired_inner(user);
        if ok == 0 && self.has_known_peers() {
            self.schedule_retry(1);
        }
    }

    fn has_known_peers(&self) -> bool {
        if self.peer_routes.lock().unwrap().values()
            .any(|r| !r.lan.is_empty() || !r.remote.is_empty()) {
            return true;
        }
        !self.config.lock().unwrap().manual_peers.is_empty()
    }

    /// 所有已知设备：已配对设备 + 已发现/已记录的地址（新设备首次连接会自动配对）。
    fn known_device_ids(&self) -> Vec<String> {
        let mut set: HashSet<String> = HashSet::new();
        if let Ok(peers) = self.list_peers() {
            for p in peers {
                if let Some(d) = p.get("device").and_then(|v| v.as_str()) {
                    if parse_hex16(d).is_some() { set.insert(d.to_string()); }
                }
            }
        }
        for k in self.peer_routes.lock().unwrap().keys() {
            if parse_hex16(k).is_some() { set.insert(k.clone()); }
        }
        let mut v: Vec<String> = set.into_iter().collect();
        v.sort();
        v
    }

    fn respond_loop(self: Arc<Self>, mut sock: UdpSocket) {
        let _ = sock.set_read_timeout(Some(Duration::from_millis(500)));
        let id = parse_hex16(&self.local_device_hex).unwrap_or([0; 16]);
        let my_sync_port = self.sync_port;
        let name = self.local_name.clone();
        let machine = machine_token(&self.local_machine);
        let mut failures: u32 = 0;
        while self.started.load(Ordering::SeqCst) {
            let auto_pair = self.config.lock().unwrap().auto_discover && !no_autodiscover();
            match respond_step_peer(&sock, id, my_sync_port, &name, &machine, auto_pair) {
                Ok(Some(probe)) => {
                    failures = 0;
                    // 同一台电脑的多个实例不互相连接。
                    if !probe.machine.is_empty() && probe.machine == machine {
                        continue;
                    }
                    let peer = DiscoveredPeer {
                        device_id: probe.device_id,
                        addr: probe.addr.clone(),
                        name: if probe.name.is_empty() { "附近电脑".into() } else { probe.name },
                        tcp_port: probe.tcp_port,
                        machine: probe.machine,
                        auto_pair: true,
                    };
                    self.remember_discovered(&peer);
                    let svc = self.clone();
                    let dev = hex16(&peer.device_id);
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(60));
                        if svc.config.lock().unwrap().enabled && !svc.paused.load(Ordering::SeqCst) {
                            // 被动回连失败不在此叠加 schedule_retry：失败冷却表已接管后续重试间隔，
                            // 对端持续在线广播时冷却到期会自然再连，避免广播风暴变成握手风暴。
                            if let Err(e) = svc.sync_with_peer(&dev) {
                                if e != "正在同步中" && e != "cooldown" {
                                    svc.push_history("发送失败", &e);
                                }
                            }
                        }
                    });
                }
                Ok(None) => { failures = 0; }
                Err(e) => {
                    failures += 1;
                    *self.server_failure.lock().unwrap() = e;
                    std::thread::sleep(Duration::from_millis(50));
                    if failures >= 5 {
                        failures = 0;
                        if let Ok(fresh) = bind_responder(self.discover_port) {
                            let _ = fresh.set_read_timeout(Some(Duration::from_millis(500)));
                            sock = fresh;
                        }
                    }
                }
            }
        }
    }

    fn accept_loop(self: Arc<Self>, listener: TcpListener) {
        // accept 主循环只负责取出原始 TCP socket，立即交给独立线程做 banner/Noise 握手：
        // 在线端口探测（连上即断）、扫描器或慢连接握手失败都在各自线程内独立结束，
        // 绝不触发全局 sleep backoff（原先失败最高睡 5 秒导致真实同步连接 3 秒超时撞车循环）。
        let mut backoff = Duration::from_millis(100);
        let handshaking = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        const MAX_HANDSHAKING: usize = 32;
        loop {
            if !self.started.load(Ordering::SeqCst) {
                break;
            }
            let (stream, _) = match listener.accept() {
                Ok(s) => s,
                Err(_) => {
                    if !self.started.load(Ordering::SeqCst) {
                        break;
                    }
                    std::thread::sleep(backoff);
                    backoff = (backoff * 2).min(Duration::from_millis(1500));
                    continue;
                }
            };
            if !self.started.load(Ordering::SeqCst) {
                break;
            }
            backoff = Duration::from_millis(100);
            if handshaking.load(Ordering::SeqCst) >= MAX_HANDSHAKING {
                drop(stream);
                continue;
            }
            handshaking.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let svc = self.clone();
            let hs_count = std::sync::Arc::clone(&handshaking);
            std::thread::spawn(move || {
                struct HsCountGuard(std::sync::Arc<std::sync::atomic::AtomicUsize>);
                impl Drop for HsCountGuard {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    }
                }
                let _guard = HsCountGuard(hs_count);
                let identity = match DeviceIdentity::load_or_create(&svc.root.join("sync")) {
                    Ok(i) => i,
                    Err(_) => return,
                };
                match Connection::accept_stream(stream, &identity.keys, None) {
                    Ok(conn) => {
                        if !svc.started.load(Ordering::SeqCst) {
                            return;
                        }
                        if let Err(e) = svc.handle_incoming(identity, conn) {
                            *svc.server_failure.lock().unwrap() = e.clone();
                            svc.push_history("接收失败", &e);
                        }
                    }
                    Err(_) => {
                        // 探测空连接 / 非本软件握手 / 12 秒握手超时：静默关闭即可，不记历史、不触发退避。
                    }
                }
            });
        }
    }

    /// 入站同步：首次连接自动信任并配对，随后直接在同一连接内完成双向同步。
    fn handle_incoming(&self, identity: DeviceIdentity, mut conn: Connection) -> Result<(), String> {
        let device_hex = hex16(&conn.peer.device_id);
        if device_hex == self.local_device_hex {
            return Err("忽略本机连接".into());
        }
        let mut store = self.open_store(&identity)?;
        let paired = if let Some(existing) = store.peer_by_id(&conn.peer.device_id)? {
            if existing.ed25519_pub != conn.peer.ed25519_public {
                let msg = "对端身份密钥发生变化，已拒绝同步（请确认是否更换了电脑/重装系统）";
                let _ = conn.send(&Message::Error { code: 1, text: msg.into() });
                return Err(msg.into());
            }
            true
        } else {
            false
        };
        if !self.config.lock().unwrap().enabled {
            let _ = conn.send(&Message::Error { code: 1, text: "对方电脑未开启同步".into() });
            return Ok(());
        }
        if self.paused.load(Ordering::SeqCst) {
            let _ = conn.send(&Message::Error { code: 1, text: "对方电脑同步已暂停".into() });
            return Ok(());
        }
        if self.sync_gate.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            let _ = conn.send(&Message::Error { code: 9, text: "对方电脑正在同步，请稍后重试".into() });
            return Ok(());
        }
        let guard = SessionGuard { svc: self, active: true };
        let peer_name = {
            let n = self.discovered_name(&conn.peer.device_id);
            if n.is_empty() { "附近电脑".to_string() } else { n }
        };
        let remote_ip = host_of(&conn.remote_addr);
        let peer_addr_display = if remote_ip.is_empty() { conn.remote_addr.clone() } else { remote_ip.clone() };
        {
            let mut st = self.state.lock().unwrap();
            st.reset_session("in", &peer_name, &peer_addr_display, false);
            // 入站连接在 accept 阶段已完成 Noise 加密握手，进入会话即代表已连上。
            st.connected = true;
            st.peer_device = device_hex.clone();
            st.phase = "核对身份".into();
            st.step = 1;
            st.percent = 6.0;
            st.push_detail(&format!("对方发起同步：{}（{}）", peer_name, peer_addr_display));
            if paired {
                st.push_detail("已配对设备，身份校验通过");
            } else {
                st.push_detail("首次连接：自动信任并记住该设备");
            }
        }
        // 安全时序（BUG-019 补强）：绝不在同步会话与 TOFU 密钥守卫通过之前写 `peer` 表！
        // 否则换密钥的冒充设备即使被守卫拒绝，也会留下同名僵尸 peer 条目；
        // 首次信任的设备在下方同步成功分支（serve_once 返回 Ok）统一 save_peer 落库。
        // 先记住这次连上的地址：即使同步中途被用户暂停/取消，下次自动同步也能找到对端。
        let early_addr = {
            let ip = host_of(&conn.remote_addr);
            if ip.is_empty() { conn.remote_addr.clone() } else { format!("{ip}:{}", self.sync_port) }
        };
        let early_forced = self.config.lock().unwrap().manual_peers.iter().any(|p| p == &early_addr);
        self.record_peer_addr_with_kind(&device_hex, &early_addr, &peer_name, early_forced);
        let blobs = itm_sync::blob::BlobStore::new(&self.root.join("blobs"))?;
        let state = &self.state;
        let mut cb = |p: &SyncProgress| {
            apply_progress(state, p);
        };
        let include_photos = self.sync_photos_enabled();
        let identity_guard = self.make_identity_guard();
        let result = serve_once_with_progress_opts(
            &mut store,
            Some(&blobs),
            &mut conn,
            self.sync_port,
            &self.local_name,
            Some(&self.cancel_flag),
            Some(&mut cb),
            include_photos,
            Some(&identity_guard as &PeerIdentityGuard<'_>),
        );
        match result {
            Ok(stats) => {
                // 记录对端真实监听地址（握手 HelloInfo 带来的端口，而不是临时源端口），
                // 这样本机稍后也能主动回连对端，双向同步才真正可用。
                let listen_port = stats.peer_listen_port.unwrap_or(self.sync_port);
                let peer_addr = if remote_ip.is_empty() {
                    conn.remote_addr.clone()
                } else {
                    format!("{remote_ip}:{listen_port}")
                };
                let peer_name = if stats.peer_name.is_empty() { peer_name.clone() } else { stats.peer_name.clone() };
                let forced_remote = self.config.lock().unwrap().manual_peers.iter().any(|p| p == &peer_addr);
                self.record_peer_addr_with_kind(&device_hex, &peer_addr, &peer_name, forced_remote);
                self.mark_online(&peer_addr, true);
                self.clear_peer_cooldown(&device_hex);
                store.save_peer(
                    &conn.peer.device_id,
                    &conn.peer.ed25519_public,
                    &conn.peer.x25519_public,
                    if peer_name.is_empty() { &peer_addr } else { &peer_name },
                )?;
                self.invalidate_peers_cache();
                let msg: String;
                {
                    let mut st = self.state.lock().unwrap();
                    st.pulled = stats.pulled;
                    st.pushed = stats.pushed;
                    st.photos_pulled = stats.photos_pulled;
                    st.photos_sent = stats.photos_sent;
                    st.bytes_received = stats.bytes_received;
                    st.bytes_sent = stats.bytes_sent;
                    st.photos_skipped = stats.photos_skipped;
                    st.photos_notice = stats.photos_notice.clone().unwrap_or_default();
                    st.phase = "完成".into();
                    st.step = 4;
                    st.percent = 100.0;
                    msg = session_summary_from_state(&st);
                    st.last_result = msg.clone();
                    st.last_error.clear();
                    st.failed = false;
                    st.error_kind.clear();
                    st.last_sync_secs = now_secs();
                    if stats.pulled > 0 || stats.photos_pulled > 0 {
                        st.data_changed = true;
                    }
                    let elapsed = elapsed_secs_of(st.started_ms, now_millis());
                    st.push_detail(&format!(
                        "同步完成：本机收到记录 {} 条、照片 {} 张；发出记录 {} 条、照片 {} 张，用时 {:.1} 秒",
                        stats.pulled, stats.photos_pulled, stats.pushed, stats.photos_sent, elapsed
                    ));
                    if let Some(notice) = &stats.photos_notice {
                        st.push_detail(notice);
                    }
                }
                self.peer_last_ok_ms.lock().unwrap().insert(device_hex.clone(), now_millis());
                if stats.pulled > 0 || stats.photos_pulled > 0 {
                    self.data_version.fetch_add(1, Ordering::SeqCst);
                }
                *self.server_failure.lock().unwrap() = String::new();
                self.push_history("接收", &msg);
                drop(guard);
                Ok(())
            }
            Err(e) => {
                let cancelled = e == "同步已取消" || self.cancel_flag.load(Ordering::SeqCst);
                {
                    let mut st = self.state.lock().unwrap();
                    if cancelled {
                        st.cancelled = true;
                        st.failed = false;
                        st.last_error.clear();
                        st.phase = "已暂停".into();
                        st.last_result = "自动同步已暂停".into();
                        st.push_detail("同步已暂停");
                    } else {
                        st.failed = true;
                        st.error_kind = sync_error_kind(&e).to_string();
                        let friendly = friendly_sync_error(&e);
                        st.last_error = friendly.clone();
                        st.push_detail(&format!("同步失败：{friendly}"));
                    }
                }
                drop(guard);
                if cancelled { Ok(()) } else { Err(e) }
            }
        }
    }

    /// 兼容旧接口：连接一台设备并同步（自动配对，不传业务数据的「仅连接」模式已取消）。
    pub fn connect_peer(self: &Arc<Self>, addr: &str) -> Result<String, String> {
        self.sync_now(addr)
    }

    /// 客户端主动同步到指定地址；若两端同时发起导致对端忙，随机退避后自动重试。
    pub fn sync_now(self: &Arc<Self>, addr: &str) -> Result<String, String> {
        for attempt in 0..4u32 {
            match self.sync_addr_mode(addr, true) {
                Ok(msg) => return Ok(msg),
                Err(e) if e.contains("正在同步") && attempt < 3 => {
                    let delay = 150 + (rand_u64() % 350) * (attempt as u64 + 1);
                    std::thread::sleep(Duration::from_millis(delay));
                }
                Err(e) => return Err(e),
            }
        }
        Err("正在同步中".into())
    }

    fn sync_addr_mode(self: &Arc<Self>, addr: &str, user_initiated: bool) -> Result<String, String> {
        if !self.config.lock().unwrap().enabled {
            return Err("同步未开启，请先开启自动同步".into());
        }
        if self.paused.load(Ordering::SeqCst) {
            return Err("同步已暂停".into());
        }
        if !self.started.load(Ordering::SeqCst) {
            return Err("同步服务未启动".into());
        }
        if self.sync_gate.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return Err("正在同步中".into());
        }
        // 拿到同步总锁即记下水位：本轮成功结束后只把该水位之前的本地写入记为已覆盖；
        // 会话进行期间新落盘的照片/新写入的记录 `change_seq` 会超过它，由会话结束钩子自动补推。
        let start_change_seq = self.change_seq.load(Ordering::SeqCst);
        let guard = SessionGuard { svc: self, active: true };
        let identity = match DeviceIdentity::load_or_create(&self.root.join("sync")) {
            Ok(i) => i,
            Err(e) => return Err(e),
        };
        let known_name = self.name_for_addr(addr);
        {
            let mut st = self.state.lock().unwrap();
            st.reset_session("out", &known_name, addr, user_initiated);
            st.push_detail(&format!("开始同步：{}（{}）", if known_name.is_empty() { "对端电脑" } else { &known_name }, addr));
        }
        let result = self.do_sync(&identity, addr);
        match &result {
            Ok(msg) => {
                {
                    let mut st = self.state.lock().unwrap();
                    st.phase = "完成".into();
                    st.step = 4;
                    st.percent = 100.0;
                    st.last_result = session_summary_from_state(&st);
                    st.last_error.clear();
                    st.failed = false;
                    st.error_kind.clear();
                    st.last_sync_secs = now_secs();
                    if st.pulled > 0 || st.photos_pulled > 0 {
                        st.data_changed = true;
                    }
                    let elapsed = elapsed_secs_of(st.started_ms, now_millis());
                    st.push_detail(&format!("同步完成，用时 {elapsed:.1} 秒"));
                    if !st.photos_notice.is_empty() {
                        let notice = st.photos_notice.clone();
                        st.push_detail(&notice);
                    }
                }
                // 只推进本次实际同步成功的那个对端的水位（其它离线对端水位不动，避免假覆盖）。
                self.push_not_before_ms.store(0, Ordering::SeqCst);
                let done_dev = self.state.lock().unwrap().peer_device.clone();
                self.mark_session_covered(start_change_seq, &done_dev, addr);
                if !done_dev.is_empty() {
                    self.peer_last_ok_ms.lock().unwrap().insert(done_dev, now_millis());
                }
                self.retry_seq.fetch_add(1, Ordering::SeqCst);
                *self.server_failure.lock().unwrap() = String::new();
                self.push_history("发送", msg);
            }
            Err(e) => {
                let busy = e.contains("正在同步");
                let peer_off = e.contains("未开启同步") || e.contains("同步已暂停");
                let cancelled = e == "同步已取消" || self.cancel_flag.load(Ordering::SeqCst);
                self.mark_online(addr, false);
                {
                    let mut st = self.state.lock().unwrap();
                    if cancelled {
                        st.cancelled = true;
                        st.failed = false;
                        st.error_kind.clear();
                        st.last_error.clear();
                        st.phase = "已暂停".into();
                        st.last_result = "自动同步已暂停".into();
                        st.push_detail("同步已暂停");
                    } else if busy || peer_off {
                        // 对端忙/未开启同步不是「用户取消」：如实记为连接未成功，手动触发时界面才能说明原因。
                        st.cancelled = false;
                        st.failed = true;
                        st.error_kind = "connect".into();
                        st.last_error = if peer_off {
                            "对方未开启自动同步".into()
                        } else {
                            "对方正在同步数据，稍后会自动重试".into()
                        };
                        st.phase = "等待对端".into();
                        st.last_result = if peer_off {
                            "对方未开启同步，稍后自动重试".into()
                        } else {
                            "对方正在同步，稍后自动重试".into()
                        };
                        let line = st.last_result.clone();
                        st.push_detail(&line);
                    } else {
                        st.failed = true;
                        st.error_kind = sync_error_kind(&e).to_string();
                        let friendly = friendly_sync_error(&e);
                        st.last_error = friendly.clone();
                        st.push_detail(&format!("同步失败：{friendly}"));
                    }
                }
                if !cancelled && !busy && !peer_off {
                    self.push_history("发送失败", e);
                }
            }
        }
        drop(guard);
        result
    }

    fn do_sync(&self, identity: &DeviceIdentity, addr: &str) -> Result<String, String> {
        let mut store = self.open_store(identity)?;
        {
            let mut st = self.state.lock().unwrap();
            st.phase = "连接对端".into();
            st.step = 1;
            st.percent = 4.0;
        }
        let mut conn = Connection::connect(addr, &identity.keys, None)?;
        self.mark_online(addr, true);
        let device_hex = hex16(&conn.peer.device_id);
        if device_hex == self.local_device_hex {
            return Err("这是本机地址，已跳过".into());
        }
        {
            let mut st = self.state.lock().unwrap();
            st.connected = true;
            st.peer_device = device_hex.clone();
            if st.peer_name.is_empty() {
                let n = self.discovered_name(&conn.peer.device_id);
                if !n.is_empty() { st.peer_name = n; }
            }
        }
        let paired = if let Some(existing) = store.peer_by_id(&conn.peer.device_id)? {
            if existing.ed25519_pub != conn.peer.ed25519_public {
                return Err("对端身份密钥发生变化，已拒绝同步（请确认是否更换了电脑/重装系统）".into());
            }
            true
        } else {
            false
        };
        {
            let mut st = self.state.lock().unwrap();
            st.phase = "核对身份".into();
            st.step = 1;
            st.percent = 8.0;
            if paired {
                st.push_detail("设备身份校验通过");
            } else {
                st.push_detail("首次连接：自动信任并记住该设备");
            }
        }
        // 同上（出站）：不在 client_sync_full_opts 的 TOFU 守卫执行前预写 peer 行，
        // 防止换密钥被拒绝后数据库残留僵尸配对设备；成功连接后由下方统一 save_peer。
        let forced_remote = self.config.lock().unwrap().manual_peers.iter().any(|p| p == addr)
            || !is_lan_addr(addr);
        // 连上就记住地址：即使首次同步中途暂停，下次自动同步也能凭地址簿继续完成。
        let early_host = host_of(addr);
        let early_port = split_host_port(addr).map(|(_, p)| p).unwrap_or(self.sync_port);
        let early_addr = if early_host.is_empty() { addr.to_string() } else { format!("{early_host}:{early_port}") };
        let early_name = self.name_for_addr(addr);
        self.record_peer_addr_with_kind(&device_hex, &early_addr, &early_name, forced_remote);
        let blobs = itm_sync::blob::BlobStore::new(&self.root.join("blobs"))?;
        let photos_root = self.root.join("photos");
        let state = &self.state;
        let mut cb = |p: &SyncProgress| {
            apply_progress(state, p);
        };
        let include_photos = self.sync_photos_enabled();
        let identity_guard = self.make_identity_guard();
        let stats = client_sync_full_opts(
            &mut store,
            &mut conn,
            Some(&self.root.join("import")),
            &photos_root,
            &blobs,
            self.sync_port,
            &self.local_name,
            Some(&self.cancel_flag),
            &mut cb,
            include_photos,
            Some(&identity_guard as &PeerIdentityGuard<'_>),
        )
        .map_err(|e| e.to_string())?;
        let peer_name = if stats.peer_name.is_empty() {
            self.name_for_addr(addr)
        } else {
            stats.peer_name.clone()
        };
        {
            let mut st = self.state.lock().unwrap();
            st.peer_device = device_hex.clone();
        }
        let listen_port = stats.peer_listen_port.unwrap_or_else(|| split_host_port(addr).map(|(_, p)| p).unwrap_or(self.sync_port));
        let host = host_of(addr);
        let peer_addr = if host.is_empty() { addr.to_string() } else { format!("{host}:{listen_port}") };
        store.save_peer(
            &conn.peer.device_id,
            &conn.peer.ed25519_public,
            &conn.peer.x25519_public,
            if peer_name.is_empty() { &peer_addr } else { &peer_name },
        )?;
        self.invalidate_peers_cache();
        self.record_peer_addr_with_kind(&device_hex, &peer_addr, &peer_name, forced_remote);
        let msg: String;
        {
            let mut st = self.state.lock().unwrap();
            st.pulled = stats.pulled;
            st.pushed = stats.pushed;
            st.photos_pulled = stats.photos_pulled;
            st.photos_sent = stats.photos_sent;
            st.bytes_received = stats.bytes_received;
            st.bytes_sent = stats.bytes_sent;
            st.photos_skipped = stats.photos_skipped;
            st.photos_notice = stats.photos_notice.clone().unwrap_or_default();
            st.peer_name = peer_name;
            st.peer_addr = peer_addr;
            msg = session_summary_from_state(&st);
            if stats.pulled == 0 && stats.pushed == 0 && stats.photos_pulled == 0 && stats.photos_sent == 0 {
                st.push_detail("双向核对完成：无增量记录与增量照片需要传输");
            } else {
                st.push_detail(&msg);
            }
        }
        if stats.pulled > 0 || stats.photos_pulled > 0 {
            self.data_version.fetch_add(1, Ordering::SeqCst);
        }
        Ok(msg)
    }

    fn open_store(&self, identity: &DeviceIdentity) -> Result<itm_store::Store, String> {
        // 多台设备同时连接时可能并发打开同一个 SQLite 库；忙锁时短重试即可。
        let mut last_err = String::new();
        for _ in 0..20 {
            let opened = itm_store::Store::open(&self.root.join("itm.db"))
                .and_then(|mut s| { s.enable_sync(Box::new(identity.keys.clone()))?; Ok(s) });
            match opened {
                Ok(mut store) => {
                    if let Err(e) = store.ensure_initial_ops() {
                        if is_db_busy(&e) { last_err = e; std::thread::sleep(Duration::from_millis(50)); continue; }
                        return Err(e);
                    }
                    return Ok(store);
                }
                Err(e) => {
                    if !is_db_busy(&e) { return Err(e); }
                    last_err = e;
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        Err(last_err)
    }

    pub fn is_paired(&self, device_id: &[u8; 16]) -> bool {
        let Ok(identity) = DeviceIdentity::load_or_create(&self.root.join("sync")) else { return false };
        let Ok(mut store) = itm_store::Store::open(&self.root.join("itm.db")) else { return false };
        if store.enable_sync(Box::new(identity.keys.clone())).is_err() { return false; }
        store.peer_by_id(device_id).ok().flatten().is_some()
    }

    // ---- 兼容旧接口：自动配对后不再需要人工确认 ----
    pub fn confirm_pairing(&self, _token: &str) -> Result<(), String> { Ok(()) }
    pub fn pending_pairing_json(&self) -> Option<serde_json::Value> { None }
    pub fn pending_pairings_json(&self) -> Vec<serde_json::Value> { Vec::new() }

    // ---- 地址簿与发现 ----
    fn discovered_name(&self, device_id: &[u8; 16]) -> String {
        self.discovered.lock().unwrap().iter()
            .find(|p| p.device_id == *device_id)
            .map(|p| p.name.clone())
            .unwrap_or_default()
    }

    fn name_for_addr(&self, addr: &str) -> String {
        let routes = self.peer_routes.lock().unwrap();
        for r in routes.values() {
            if r.lan == addr || r.remote == addr {
                return r.name.clone();
            }
        }
        String::new()
    }

    /// 把发现到的设备合并进列表并记住地址（不自动配对/同步，由调用方决定）。
    fn remember_discovered(&self, peer: &DiscoveredPeer) {
        {
            let mut list = self.discovered.lock().unwrap();
            if let Some(existing) = list.iter_mut().find(|p| p.device_id == peer.device_id) {
                *existing = peer.clone();
            } else {
                list.push(peer.clone());
            }
        }
        let dev_hex = hex16(&peer.device_id);
        let kind_remote = !is_lan_addr(&peer.addr);
        let mut routes = self.peer_routes.lock().unwrap();
        let entry = routes.entry(dev_hex.clone()).or_insert_with(|| PeerAddrInfo {
            sync: Some(true),
            ..Default::default()
        });
        entry.sync = Some(true);
        if kind_remote {
            entry.remote = peer.addr.clone();
            if entry.lan.is_empty() { entry.kind = "remote".into(); }
        } else {
            entry.lan = peer.addr.clone();
            entry.kind = "lan".into();
        }
        if !peer.name.is_empty() { entry.name = peer.name.clone(); }
        let _ = save_routes(&self.root.join("sync").join("peers.json"), &routes);
        drop(routes);
        self.peer_addrs.lock().unwrap().insert(dev_hex, peer.addr.clone());
    }

    fn record_peer_addr_with_kind(&self, device_hex: &str, addr: &str, name: &str, force_remote: bool) {
        let Some(_) = split_host_port(addr) else { return };
        let is_lan = !force_remote && is_lan_addr(addr);
        let mut routes = self.peer_routes.lock().unwrap();
        let entry = routes.entry(device_hex.to_string()).or_insert_with(|| PeerAddrInfo {
            sync: Some(true),
            ..Default::default()
        });
        entry.sync = Some(true);
        if is_lan {
            entry.lan = addr.to_string();
            entry.kind = "lan".into();
        } else {
            entry.remote = addr.to_string();
            if entry.lan.is_empty() { entry.kind = "remote".into(); }
        }
        if !name.is_empty() { entry.name = name.to_string(); }
        let _ = save_routes(&self.root.join("sync").join("peers.json"), &routes);
        drop(routes);
        self.peer_addrs.lock().unwrap().insert(device_hex.to_string(), addr.to_string());
    }

    pub fn local_machine(&self) -> &str { &self.local_machine }

    pub fn set_peer_routes(&self, device_hex: &str, lan: &str, remote: &str) {
        let mut routes = self.peer_routes.lock().unwrap();
        let entry = routes.entry(device_hex.to_string()).or_default();
        entry.lan = lan.to_string();
        entry.remote = remote.to_string();
        entry.kind = if lan.is_empty() { "remote".into() } else { "lan".into() };
        entry.sync = Some(true);
        let _ = save_routes(&self.root.join("sync").join("peers.json"), &routes);
    }

    /// 兼容旧接口：所有已配对设备都自动同步，勾选开关已取消。
    pub fn set_peer_sync(&self, _device_hex: &str, _sync: bool) -> Result<(), String> { Ok(()) }

    pub fn peer_sync_enabled(&self, _device_hex: &str) -> bool { true }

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

    pub fn sync_with_peer(self: &Arc<Self>, device_hex: &str) -> Result<String, String> {
        self.sync_with_peer_mode(device_hex, false)
    }

    fn sync_with_peer_mode(self: &Arc<Self>, device_hex: &str, user_initiated: bool) -> Result<String, String> {
        if !user_initiated && self.peer_in_cooldown(device_hex) {
            return Err("cooldown".into());
        }
        let candidates = self.peer_candidates(device_hex);
        if candidates.is_empty() {
            return Err("没有该设备的连接地址，请稍后重试或填写对方虚拟 IP".into());
        }
        let mut last_err = String::new();
        let mut real_attempt = false;
        // 两端同时发起时，服务端会因「本机正在同步」拒绝；用随机退避重试几次，
        // 让其中一端先完成双向同步，避免两边同时报失败。
        for attempt in 0..4u32 {
            let mut busy = false;
            for addr in &candidates {
                match self.sync_addr_mode(addr, user_initiated) {
                    Ok(msg) => {
                        self.clear_peer_cooldown(device_hex);
                        return Ok(msg);
                    }
                    Err(e) => {
                        real_attempt = true;
                        if e == "同步已暂停"
                            || e == "同步已取消"
                            || e == "同步未开启，请先开启自动同步"
                            || e == "同步服务未启动"
                            || e.contains("未开启同步")
                        {
                            return Err(e);
                        }
                        if e.contains("正在同步") {
                            busy = true;
                            last_err = e;
                            continue;
                        }
                        last_err = format!("{addr}：{e}");
                        self.mark_online(addr, false);
                    }
                }
            }
            if !busy {
                break;
            }
            if attempt < 3 {
                let delay = 150 + (rand_u64() % 350) * (attempt as u64 + 1);
                std::thread::sleep(Duration::from_millis(delay));
            }
        }
        // 「对方正在同步（busy）」说明网络通、设备在线，只是正忙：不记入不可达失败冷却表，
        // 否则 4 次快重试撞上对方正常传照片就会误拉黑 15~120 秒，后续自动推送全被冷却挡掉。
        if !user_initiated && real_attempt
            && last_err != "cooldown"
            && !last_err.contains("正在同步")
            && last_err != "同步已取消"
            && !last_err.contains("同步已暂停")
            && !last_err.contains("同步未开启，请先开启自动同步")
        {
            self.note_peer_fail(device_hex);
        }
        if last_err.contains("正在同步") {
            Err("正在同步中".into())
        } else {
            Err(format!("连接失败（可能对方未开机或不在同一网络）；{last_err}"))
        }
    }

    /// 自动连接冷却判断：连续失败按 15s → 30s → 60s → 120s 拉长冷却，避免同一不可达设备被反复握手。
    fn peer_in_cooldown(&self, device_hex: &str) -> bool {
        let map = self.peer_cooldown.lock().unwrap();
        map.get(device_hex).map(|(_, until)| *until > now_secs()).unwrap_or(false)
    }

    fn note_peer_fail(&self, device_hex: &str) {
        let mut map = self.peer_cooldown.lock().unwrap();
        let count = map.get(device_hex).map(|(c, _)| *c).unwrap_or(0).saturating_add(1);
        let secs = match count {
            0 | 1 => 15,
            2 => 30,
            3 => 60,
            _ => 120,
        };
        map.insert(device_hex.to_string(), (count, now_secs() + secs));
    }

    fn clear_peer_cooldown(&self, device_hex: &str) {
        self.peer_cooldown.lock().unwrap().remove(device_hex);
    }

    /// 同步所有已知设备（已配对 + 已发现待自动配对，按设备 ID 固定顺序）。
    pub fn sync_all_paired(self: &Arc<Self>) -> usize {
        self.sync_all_paired_inner(false)
    }

    fn sync_all_paired_inner(self: &Arc<Self>, user_initiated: bool) -> usize {
        if self.paused.load(Ordering::SeqCst) || !self.config.lock().unwrap().enabled {
            return 0;
        }
        if !self.started.load(Ordering::SeqCst) {
            return 0;
        }
        let devs = self.known_device_ids();
        let mut ok = 0;
        for dev in &devs {
            if self.sync_gate.load(Ordering::SeqCst)
                || self.paused.load(Ordering::SeqCst)
                || !self.config.lock().unwrap().enabled
            {
                break;
            }
            if !user_initiated {
                let last_ok = self.peer_last_ok_ms.lock().unwrap().get(dev).copied().unwrap_or(0);
                if now_millis().saturating_sub(last_ok) < 4_000 {
                    // 4 秒内刚与该设备成功双向同步过（同一波启动互连/忙退避紧接重连）：
                    // 跳过这次重复自动空连接；本地有改动、开关重开或手动同步均已清窗口不受此限。
                    continue;
                }
            }
            if self.sync_with_peer_mode(dev, user_initiated).is_ok() {
                ok += 1;
            }
        }
        // 手动填写的远程地址（尚未成功配对过、地址簿里没有设备 ID 的）也逐个尝试。
        let manual = self.config.lock().unwrap().manual_peers.clone();
        let route_addrs: HashSet<String> = self.peer_routes.lock().unwrap().iter()
            .filter(|(k, _)| parse_hex16(k).is_some())
            .flat_map(|(_, r)| [r.lan.clone(), r.remote.clone()])
            .filter(|a| !a.is_empty())
            .collect();
        for addr in manual {
            if self.sync_gate.load(Ordering::SeqCst)
                || self.paused.load(Ordering::SeqCst)
                || !self.config.lock().unwrap().enabled
            {
                break;
            }
            if route_addrs.contains(&addr) {
                continue;
            }
            if self.sync_addr_mode(&addr, user_initiated).is_ok() {
                ok += 1;
            }
        }
        ok
    }

    /// 本机业务数据写盘成功后调用：150ms 去抖后自动推送已配对设备，空闲时零开销。
    /// 补推是否完成以「`change_seq` 是否被完整出站同步覆盖」为准，绝不借用失败重试计数器判活。
    pub fn notify_local_change(self: &Arc<Self>) {
        if self.paused.load(Ordering::SeqCst)
            || !self.config.lock().unwrap().enabled
            || !self.started.load(Ordering::SeqCst)
        { return; }
        self.change_seq.fetch_add(1, Ordering::SeqCst);
        self.request_unpushed_push(150, true);
    }

    fn kick_unpushed_push_after_session(&self, had_failed: bool) {
        if !self.has_unpushed_local_changes() {
            return;
        }
        if let Some(svc) = self.self_weak.get().and_then(|w| w.upgrade()) {
            svc.request_unpushed_push(if had_failed { 1500 } else { 150 }, false);
        }
    }

    /// 记录一次对 `addr`（设备 ID 为 `done_dev`）在 `start_change_seq` 水位上的完整出站同步成功：
    /// 只单调推进该对端自身的水位，并把全局兼容字段 `covered_change_seq` 同步为目标 peer 水位的最小值。
    fn mark_session_covered(&self, start_change_seq: u64, done_dev: &str, addr: &str) {
        let devs = self.known_device_ids();
        {
            let mut covered = self.peer_covered_seq.lock().unwrap_or_else(|e| e.into_inner());
            if !done_dev.is_empty() {
                let e = covered.entry(done_dev.to_string()).or_insert(0);
                *e = (*e).max(start_change_seq);
            }
            if !addr.is_empty() {
                let e = covered.entry(format!("addr:{addr}")).or_insert(0);
                *e = (*e).max(start_change_seq);
            }
            if devs.is_empty() {
                let cur_global = self.covered_change_seq.load(Ordering::SeqCst);
                self.covered_change_seq.store(cur_global.max(start_change_seq), Ordering::SeqCst);
            } else {
                let mut min_w = u64::MAX;
                for d in &devs {
                    let v = covered.get(d).copied().unwrap_or(0);
                    if v < min_w { min_w = v; }
                }
                if min_w != u64::MAX {
                    self.covered_change_seq.store(min_w, Ordering::SeqCst);
                }
            }
        }
    }

    fn has_unpushed_local_changes(&self) -> bool {
        let cur = self.change_seq.load(Ordering::SeqCst);
        if cur == 0 {
            return false;
        }
        // 先在 peer_covered_seq 锁外收集目标 peer 集合（known_device_ids 可能开库读 peers 表，绝不持 map 锁做慢操作）。
        let devs = self.known_device_ids();
        let manual = self.config.lock().unwrap_or_else(|e| e.into_inner()).manual_peers.clone();
        let route_addrs: HashSet<String> = self.peer_routes.lock().unwrap_or_else(|e| e.into_inner()).iter()
            .filter(|(k, _)| parse_hex16(k).is_some())
            .flat_map(|(_, r)| [r.lan.clone(), r.remote.clone()])
            .filter(|a| !a.is_empty())
            .collect();
        let manual_only: Vec<String> = manual.into_iter().filter(|a| !route_addrs.contains(a)).collect();

        let covered = self.peer_covered_seq.lock().unwrap_or_else(|e| e.into_inner());
        if devs.is_empty() && manual_only.is_empty() {
            return cur > self.covered_change_seq.load(Ordering::SeqCst);
        }
        for dev in &devs {
            if covered.get(dev).copied().unwrap_or(0) < cur {
                return true;
            }
        }
        for addr in &manual_only {
            if covered.get(&format!("addr:{addr}")).copied().unwrap_or(0) < cur {
                return true;
            }
        }
        false
    }

    /// 排一轮本地未推送数据的补推：`push_seq` 只用于「更新的排程接管旧排程」（防抖合并），
    /// 同步成功只更新 `covered_change_seq`，绝不 bump `push_seq` 杀补推任务。
    fn request_unpushed_push(self: &Arc<Self>, delay_ms: u64, reset_backoff: bool) {
        if self.paused.load(Ordering::SeqCst)
            || !self.config.lock().unwrap().enabled
            || !self.started.load(Ordering::SeqCst)
        {
            return;
        }
        if !self.has_unpushed_local_changes() {
            self.push_retry_attempt.store(0, Ordering::SeqCst);
            self.push_not_before_ms.store(0, Ordering::SeqCst);
            return;
        }
        if reset_backoff {
            // 本地又有新写入是新的推动力：清掉旧失败退避立即尝试（真不可达仍由对端连接冷却限流）。
            self.push_retry_attempt.store(0, Ordering::SeqCst);
            self.push_not_before_ms.store(0, Ordering::SeqCst);
        }
        let floor_wait = self.push_not_before_ms.load(Ordering::SeqCst).saturating_sub(now_millis());
        let effective_delay = delay_ms.max(floor_wait);
        let token = self.push_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let svc = self.clone();
        std::thread::spawn(move || {
            if effective_delay > 0 {
                std::thread::sleep(Duration::from_millis(effective_delay));
            }
            svc.run_unpushed_push_once(token);
        });
    }

    fn run_unpushed_push_once(self: &Arc<Self>, token: u64) {
        if self.paused.load(Ordering::SeqCst)
            || !self.config.lock().unwrap().enabled
            || !self.started.load(Ordering::SeqCst)
        {
            return;
        }
        if !self.has_unpushed_local_changes() {
            self.push_retry_attempt.store(0, Ordering::SeqCst);
            self.push_not_before_ms.store(0, Ordering::SeqCst);
            return;
        }
        if self.push_seq.load(Ordering::SeqCst) != token {
            // 已有更新的补推排程接管本次推送责任，本线程直接退出，新排程会核对未覆盖水位不漏推。
            return;
        }
        if self.sync_gate.load(Ordering::SeqCst) {
            // 本机正忙：不 sleep 空转也不耗重试次数；当前会话释放锁时 SessionGuard 钩子会立即接力。
            return;
        }
        self.push_not_before_ms.store(0, Ordering::SeqCst);
        let peers = self.list_peers().map(|p| p.len()).unwrap_or(0);
        if peers == 0 && !self.has_known_peers() {
            // 尚无任何已知对端：不自排无限等待，交给后续发现/新写入事件触发。
            if self.config.lock().unwrap().auto_discover && !no_autodiscover() {
                self.auto_sync_now();
            }
            return;
        }
        // 本地确有未覆盖写入：只对尚未覆盖到当前 change_seq 的 peer 清掉 4 秒合并窗口（已覆盖的对端不陪跑重连）。
        let uncovered_devs: Vec<String> = {
            let cur = self.change_seq.load(Ordering::SeqCst);
            let devs = self.known_device_ids();
            let covered = self.peer_covered_seq.lock().unwrap_or_else(|e| e.into_inner());
            devs.into_iter().filter(|d| covered.get(d).copied().unwrap_or(0) < cur).collect()
        };
        {
            let mut last_ok = self.peer_last_ok_ms.lock().unwrap_or_else(|e| e.into_inner());
            for d in uncovered_devs {
                last_ok.remove(&d);
            }
        }
        let _ = self.sync_all_paired_inner(false);
        if self.has_unpushed_local_changes() {
            // 仍未覆盖（对端忙/暂时连不上）：按有界退避继续补推直到覆盖或暂停关闭，绝不设 5 次硬上限抛弃数据。
            let attempt = self.push_retry_attempt.fetch_add(1, Ordering::SeqCst) + 1;
            let delay = match attempt {
                0 | 1 => 1500u64,
                2 => 3000,
                3 => 6000,
                4 => 12_000,
                _ => 30_000,
            };
            self.push_not_before_ms.store(now_millis() + delay, Ordering::SeqCst);
            self.request_unpushed_push(delay, false);
        } else {
            self.push_retry_attempt.store(0, Ordering::SeqCst);
            self.push_not_before_ms.store(0, Ordering::SeqCst);
        }
    }

    /// 自动同步轮（广播发现/手动立即同步）失败后的退避重试（1.5s → 4s → 10s → 30s 封顶，最多 5 轮），
    /// 只服务 `sync_round`，不再承担本地业务写入补推；本机正忙时不消耗失败次数。
    fn schedule_retry(self: &Arc<Self>, attempt: u32) {
        if attempt > 5 || self.paused.load(Ordering::SeqCst) || !self.config.lock().unwrap().enabled {
            return;
        }
        let base = match attempt {
            0 | 1 => 1500u64,
            2 => 4000,
            3 => 10_000,
            _ => 30_000,
        };
        let jitter = rand_u64() % 500;
        let seq = self.retry_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let svc = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(base + jitter));
            if svc.retry_seq.load(Ordering::SeqCst) != seq { return; }
            if !svc.config.lock().unwrap().enabled || svc.paused.load(Ordering::SeqCst) {
                return;
            }
            if svc.sync_gate.load(Ordering::SeqCst) {
                svc.schedule_retry(attempt);
                return;
            }
            let ok = svc.sync_all_paired();
            if ok == 0 && svc.has_known_peers() {
                svc.schedule_retry(attempt + 1);
            }
        });
    }

    // ---- 局域网发现（只列设备；发现后由自动流程连接并同步） ----
    pub fn discover(&self) -> Result<Vec<DiscoveredPeer>, String> {
        let id = parse_hex16(&self.local_device_hex).unwrap_or([0; 16]);
        let machine = machine_token(&self.local_machine);
        let raw = discover_with_port_full(
            id,
            self.sync_port,
            &self.local_name,
            &machine,
            DISCOVER_TIMEOUT,
            self.discover_port,
            &[],
        )?;
        let peers: Vec<DiscoveredPeer> = raw.into_iter().filter(|p| {
            if !p.machine.is_empty() && p.machine == machine { return false; }
            if let Some((host, _)) = split_host_port(&p.addr) {
                if host.parse::<IpAddr>().is_ok_and(|ip| is_self_ip(&ip))
                    && (p.machine.is_empty() || p.machine == machine)
                {
                    return false;
                }
            }
            true
        }).collect();
        for p in &peers {
            self.remember_discovered(p);
        }
        *self.discovered.lock().unwrap() = peers.clone();
        self.state.lock().unwrap().last_check_secs = now_secs();
        Ok(peers)
    }

    /// 用户点「立即同步」/打开弹窗：重新广播发现并同步一轮。
    pub fn rediscover(self: &Arc<Self>) -> Result<Vec<DiscoveredPeer>, String> {
        let peers = self.discover()?;
        let svc = self.clone();
        std::thread::spawn(move || {
            if svc.sync_all_paired() == 0 && svc.has_known_peers() {
                svc.schedule_retry(1);
            }
        });
        Ok(peers)
    }

    /// 兼容旧调用：发现后自动连接并同步附近设备。
    pub fn auto_discover_once(self: &Arc<Self>) {
        let peers = self.discovered.lock().unwrap().clone();
        let my_machine = machine_token(&self.local_machine);
        for p in peers {
            if !p.machine.is_empty() && p.machine == my_machine { continue; }
            self.remember_discovered(&p);
        }
        let _ = self.sync_all_paired();
    }

    /// 手动填多个远程 IP（逗号/空格/分号/换行分隔）：保存地址并逐个自动同步。
    pub fn connect_manual_addrs(self: &Arc<Self>, input: &str) -> serde_json::Value {
        let mut results: Vec<serde_json::Value> = Vec::new();
        let mut saved: Vec<String> = Vec::new();
        let mut ok_addrs: Vec<String> = Vec::new();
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
            if addr.parse::<SocketAddr>().is_err() {
                results.push(json!({"addr": addr, "ok": false, "error": "地址格式不正确"}));
                continue;
            }
            if !ok_addrs.contains(&addr) { ok_addrs.push(addr.clone()); }
            results.push(json!({"addr": addr, "ok": true, "note": "已加入自动同步列表"}));
        }
        {
            let mut cfg = self.config.lock().unwrap().clone();
            cfg.manual_peers = saved.clone();
            let _ = self.save_config(cfg);
        }
        for addr in &ok_addrs {
            self.record_manual_addr(addr);
        }
        if !ok_addrs.is_empty() {
            let svc = self.clone();
            let addrs = ok_addrs.clone();
            std::thread::spawn(move || {
                for addr in addrs {
                    let _ = svc.sync_addr_mode(&addr, true);
                }
            });
        }
        json!({
            "results": results, "manual_peers": saved,
            "ok_count": ok_addrs.len(), "self_count": self_count
        })
    }

    fn record_manual_addr(&self, addr: &str) {
        if let Ok(sock) = addr.parse::<SocketAddr>() {
            // 记录到地址簿：设备 ID 未知时先放一个临时键，真正连上后按真实设备 ID 覆盖。
            let _ = sock;
        }
        let mut routes = self.peer_routes.lock().unwrap();
        let entry = routes.entry(format!("manual:{addr}")).or_default();
        entry.remote = addr.to_string();
        entry.kind = "remote".into();
        entry.sync = Some(true);
        let _ = save_routes(&self.root.join("sync").join("peers.json"), &routes);
    }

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
        let mut cache = self.online_cache.lock().unwrap();
        addrs.into_iter().map(|(addr, kind)| {
            let online = if let Some(&(v, ts)) = cache.get(&addr) {
                if now.saturating_sub(ts) < 2 { v }
                else { probe_tcp(&addr, Some(v)) }
            } else {
                probe_tcp(&addr, None)
            };
            cache.insert(addr.clone(), (online, now));
            json!({"addr": addr, "kind": kind, "online": online})
        }).collect()
    }

    fn mark_online(&self, addr: &str, online: bool) {
        self.online_cache.lock().unwrap().insert(addr.to_string(), (online, now_secs()));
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

    pub fn set_paused(self: &Arc<Self>, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
        self.refresh_cancel_flag();
        if !paused {
            self.peer_last_ok_ms.lock().unwrap().clear();
            let svc = self.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                svc.peer_last_ok_ms.lock().unwrap().clear();
                svc.auto_sync_now();
            });
        } else {
            self.retry_seq.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub fn remove_peer(&self, addr: &str) -> Result<(), String> {
        let identity = DeviceIdentity::load_or_create(&self.root.join("sync"))?;
        let mut store = self.open_store(&identity)?;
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
        // 解除配对前先记住该设备的电脑名，用于同步清除对应的 TOFU 密钥绑定：
        // 这样「用户主动解绑设备」后对方若确实重装换了密钥可重新配对；
        // 而用户未解绑时对方私下换密钥仍会被 TOFU 一律拒绝。
        let removed_peer_name = store.peers().ok().and_then(|rows| {
            rows.into_iter().find(|r| r.device == dev).map(|r| r.name)
        }).unwrap_or_default();
        store.remove_peer(&dev)?;
        self.invalidate_peers_cache();
        if !removed_peer_name.trim().is_empty() {
            let tkey = format!("name:{}", removed_peer_name.trim().to_lowercase());
            let mut map = self.trusted_keys.lock().unwrap();
            if map.remove(&tkey).is_some() {
                let dir = self.root.join("sync");
                let path = dir.join("trusted_keys.json");
                if let Ok(text) = serde_json::to_string_pretty(&*map) {
                    let tmp = dir.join("trusted_keys.json.tmp");
                    if std::fs::write(&tmp, text).is_ok() {
                        if std::fs::rename(&tmp, &path).is_err() {
                            let _ = std::fs::remove_file(&path);
                            let _ = std::fs::rename(&tmp, &path);
                        }
                    }
                }
                crate::trace(&format!("已随解除配对清除 TOFU 密钥绑定：{tkey}"));
            }
        }
        let dev_hex = hex16(&dev);
        self.peer_addrs.lock().unwrap().remove(&dev_hex);
        let mut routes = self.peer_routes.lock().unwrap();
        routes.remove(&dev_hex);
        let _ = save_routes(&self.root.join("sync").join("peers.json"), &routes);
        Ok(())
    }

    pub fn push_history_text(&self, action: &str, detail: &str) {
        self.push_history(action, detail);
    }

    fn push_history(&self, action: &str, detail: &str) {
        // 只对失败/错误/安全拒绝类条目做系统错误清洗与连续去重；正常同步完成或主动暂停提示保留原文。
        let is_error = action.contains("失败") || action.contains("错误") || action == "安全拒绝";
        let status = if action == "安全拒绝" {
            "security"
        } else if is_error {
            "error"
        } else if detail.contains("已暂停") || detail.contains("已取消") {
            "cancelled"
        } else {
            "ok"
        };
        let cleaned;
        let text: &str = if is_error {
            if detail.contains("取消") || detail.contains("已暂停") || detail.contains("已停止") {
                detail
            } else {
                cleaned = friendly_sync_error(detail);
                cleaned.as_str()
            }
        } else {
            detail
        };
        let now = now_secs();
        // 抓当前会话统计与时间线快照（调用点均未持有 state 锁）。失败时若 st 已被后续状态覆盖，也以最近信息辅助定位。
        let st = self.state.lock().unwrap().clone();
        // 自动触发的纯空核对（零记录收发、零照片收发）不占历史列表，避免「已是最新」刷屏挤掉真实传输记录；
        // 手动点「立即同步」即使无增量也如实记录一条，给用户明确反馈。
        if (action == "发送" || action == "接收")
            && st.pulled == 0 && st.pushed == 0 && st.photos_pulled == 0 && st.photos_sent == 0
            && !st.user_initiated
        {
            return;
        }
        let duration_ms = if st.finished_ms >= st.started_ms && st.started_ms > 0 {
            st.finished_ms - st.started_ms
        } else if st.started_ms > 0 {
            now_millis().saturating_sub(st.started_ms)
        } else { 0 };
        let items: Vec<String> = vec![
            format!("收到记录 {} 条 / 发出记录 {} 条", st.pulled, st.pushed),
            format!("收到照片 {} 张 / 发出照片 {} 张", st.photos_pulled, st.photos_sent),
            format!("流量：下行 {} / 上行 {}", format_byte_size(st.bytes_received), format_byte_size(st.bytes_sent)),
        ];
        let peer_label = if !st.peer_name.is_empty() { st.peer_name.clone() } else { st.peer_addr.clone() };
        let note_text = if !is_error && (action == "发送" || action == "接收") && st.last_result.starts_with("同步完成") {
            st.last_result.clone()
        } else {
            text.to_string()
        };
        let entry = json!({
            "id": format!("{}-{}", now_millis(), now % 1000),
            "ts": now,
            "time": format_clock(now),
            "date_time": format_md_hms(now),
            "kind": action,
            "action": action,
            "status": status,
            "peer": peer_label,
            "peer_name": st.peer_name,
            "peer_addr": st.peer_addr,
            "direction": st.direction,
            "user_initiated": st.user_initiated,
            "duration_ms": duration_ms,
            "note": note_text,
            "detail": note_text,
            "error": if is_error { text } else { "" },
            "notice": st.photos_notice,
            "items": items,
            "stats": {
                "records_in": st.pulled, "records_out": st.pushed,
                "photos_in": st.photos_pulled, "photos_out": st.photos_sent,
                "bytes_in": st.bytes_received, "bytes_out": st.bytes_sent,
                "photos_skipped": st.photos_skipped,
            },
            "details": st.details,
        });
        let mut h = self.history.lock().unwrap();
        if is_error {
            if let Some(last) = h.last() {
                let last_kind = last.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                let last_detail = last.get("detail").and_then(|v| v.as_str()).unwrap_or("");
                if last_kind == action && last_detail == note_text {
                    // 连续完全相同的失败不重复入列，防止对端离线时刷屏挤爆 100 条历史上限。
                    return;
                }
            }
        }
        h.push(entry);
        if h.len() > 100 { h.remove(0); }
        save_persisted_history(&self.root.join("sync").join("sync_history.json"), &h);
    }

    /// 前端 /api/sync2/status 的完整状态对象（纯内存读取，不做网络探测/不开数据库）。
    pub fn status_json(&self) -> serde_json::Value {
        let cfg = self.config.lock().unwrap().clone();
        let st = self.state.lock().unwrap().clone();
        let peers_raw = self.list_peers().unwrap_or_default();
        let routes = self.peer_routes.lock().unwrap().clone();
        let online_cache = self.online_cache.lock().unwrap().clone();
        let now = now_secs();
        let probe_of = |addr: &str| -> bool {
            if addr.is_empty() { return false; }
            // 只有已经握手连上的会话才算在线；正在连接中（可能永远连不上）绝不能冒充「已连接」。
            if st.running && st.connected && (st.peer_addr == addr || st.peer_addr.starts_with(&format!("{}:", host_of(addr)))) {
                return true;
            }
            online_cache.get(addr).map(|(v, ts)| *v && now.saturating_sub(*ts) < 300).unwrap_or(false)
        };
        let paired_ids: HashSet<String> = peers_raw.iter()
            .filter_map(|p| p.get("device").and_then(|v| v.as_str()).map(|s| s.to_string()))
            .collect();
        let discovered: Vec<serde_json::Value> = self.discovered.lock().unwrap().iter().map(|p| {
            let dev = hex16(&p.device_id);
            let paired = paired_ids.contains(&dev);
            json!({
                "name": p.name, "addr": p.addr, "device_id": dev,
                "tcp_port": p.tcp_port, "machine": p.machine, "auto_pair": p.auto_pair,
                "paired": paired,
                "connected": paired && probe_of(&p.addr)
            })
        }).collect();
        // 每台已配对设备合并为一条记录（双路径在一行内展示）。
        let self_lan = local_ipv4s().first().map(|ip| ip.to_string()).unwrap_or_default();
        let mut computers: Vec<serde_json::Value> = vec![json!({
            "isSelf": true, "name": self.local_name, "addr": "本机", "device": self.local_device_hex,
            "online": true, "lanOnline": true, "remoteOnline": false,
            "lan": self_lan, "remote": "",
            "lanAddr": self_lan, "remoteAddr": "", "extraAddrs": [], "kind": "self", "sync": true
        })];
        let mut online_devices = 0usize;
        for p in &peers_raw {
            let dev = p.get("device").and_then(|v| v.as_str()).unwrap_or("");
            let r = routes.get(dev).cloned().unwrap_or_default();
            let name = if !r.name.is_empty() { json!(r.name) } else { p.get("name").cloned().unwrap_or(json!("")) };
            let addr = p.get("addr").and_then(|v| v.as_str()).unwrap_or("");
            let lan = if r.lan.is_empty() && is_lan_addr(addr) { addr.to_string() } else { r.lan };
            let remote = r.remote;
            let lan_online = probe_of(&lan);
            let remote_online = probe_of(&remote);
            let active = st.running && st.direction == "out" && dev == st.peer_device;
            let online = lan_online || remote_online || active;
            if online { online_devices += 1; }
            computers.push(json!({
                "isSelf": false,
                "name": name,
                "device": dev,
                "addr": if lan_online { &lan } else if remote_online { &remote } else if !lan.is_empty() { &lan } else { &remote },
                "online": online,
                "lanOnline": lan_online,
                "remoteOnline": remote_online,
                "lan": host_of(&lan),
                "remote": host_of(&remote),
                "lanAddr": lan,
                "remoteAddr": remote,
                "extraAddrs": [],
                "kind": if lan_online { "lan" } else if remote_online { "remote" } else if !lan.is_empty() { "lan" } else { "remote" },
                "sync": true,
                "syncing": active
            }));
        }
        let peer_count = peers_raw.len();
        let last_check_text = if st.last_check_secs > 0 { format_ago(st.last_check_secs) } else { String::new() };
        let last_sync_text = if st.last_sync_secs > 0 { format_ago(st.last_sync_secs) } else { String::new() };
        let now_ms = now_millis();
        let elapsed_ms = if st.running {
            now_ms.saturating_sub(st.started_ms)
        } else if st.started_ms > 0 && st.finished_ms >= st.started_ms {
            st.finished_ms.saturating_sub(st.started_ms)
        } else { 0 };
        let elapsed_secs = elapsed_ms / 1000;
        // 速度只在照片阶段按「本阶段已耗时 + 真实网络传输字节」计算：
        // bytes_done 不含本地跳过字节，分母不含连设备与记录同步耗时，不再出现虚高的 88 MB/s。
        let phase_elapsed_ms = now_ms.saturating_sub(st.phase_started_ms);
        let speed_bps = if st.running && st.phase == "同步照片" && st.bytes_total > 0
            && phase_elapsed_ms > 200 && st.bytes_done > 0
        {
            st.bytes_done.saturating_mul(1000) / phase_elapsed_ms.max(1)
        } else { 0 };
        let eta_secs = if !st.running || !st.connected || st.step < 2 {
            // 还没连上或仍在核对身份阶段不估算剩余时间，杜绝拿 4% 线性外推出「剩余 48 秒」。
            0
        } else if speed_bps > 0 && st.bytes_total > st.bytes_done {
            (st.bytes_total - st.bytes_done).div_ceil(speed_bps.max(1)).max(1)
        } else if st.bytes_total == 0 && st.total > st.done && st.done > 0 && phase_elapsed_ms > 100 {
            // 纯条数阶段（记录同步）：按本阶段条数速率估算，不做总百分比线性外推。
            let remaining = st.total - st.done;
            let est_ms = (remaining as u128 * phase_elapsed_ms as u128 / st.done as u128).min(u64::MAX as u128) as u64;
            est_ms.div_ceil(1000).max(1)
        } else {
            0
        };
        let progress_percent = if st.running {
            st.percent.round().clamp(0.0, 99.0) as u32
        } else if st.failed {
            0
        } else {
            100
        };
        json!({
            "enabled": cfg.enabled,
            "port": self.sync_port,
            "discovery_port": self.discover_port,
            "peer": st.peer_name,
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
            "machine": self.local_name,
            "name": self.local_name,
            "local_ips": local_ips(),
            "running": st.running,
            "connected": st.running && st.connected,
            "error_kind": st.error_kind,
            "elapsed_secs": elapsed_secs,
            "elapsed_ms": elapsed_ms,
            "eta_secs": eta_secs,
            "speed_bps": speed_bps,
            "progress_percent": progress_percent,
            "percent": st.percent.round().clamp(0.0, 100.0) as u32,
            "indeterminate": st.indeterminate,
            "stage_hint": st.stage_hint,
            "step": st.step,
            "phase": st.phase,
            "peer_name": st.peer_name,
            "peer_addr": st.peer_addr,
            "direction": st.direction,
            "details": st.details,
            "paused": self.paused.load(Ordering::SeqCst),
            "peer_online": online_devices > 0,
            "last_sync": st.last_sync_secs,
            "last_check": st.last_check_secs,
            "last_sync_text": last_sync_text,
            "last_check_text": last_check_text,
            "photos_sent": st.photos_sent,
            "bytes_received": st.bytes_received,
            "bytes_sent": st.bytes_sent,
            "last_result": st.last_result,
            "last_error": st.last_error,
            "sync_failed": st.failed,
            "cancelled": st.cancelled,
            "user_initiated": st.user_initiated,
            "data_changed": st.data_changed,
            "has_work": st.has_work,
            "total": st.total,
            "done": st.done,
            "bytes_total": st.bytes_total,
            "bytes_done": st.bytes_done,
            "pulled": st.pulled,
            "pushed": st.pushed,
            "photos_pulled": st.photos_pulled,
            "photos_skipped": st.photos_skipped,
            "photos_notice": st.photos_notice,
            "deleted": 0,
            "conflicts": self.conflict_count_cache.load(Ordering::Relaxed),
            "data_version": self.data_version.load(Ordering::SeqCst),
            "clock_skew": 0,
            "conflict_files": 0,
            "manifest_files": 0,
            "manifest_truncated": false,
            "manifest_limit": 120000,
            "server_status": self.server_status.lock().unwrap().clone(),
            "server_failure": self.server_failure.lock().unwrap().clone(),
            "discovered": discovered,
            "pending_pairing": serde_json::Value::Null,
            "pending_pairings": Vec::<serde_json::Value>::new()
        })
    }

    pub fn history_json(&self) -> serde_json::Value {
        let h = self.history.lock().unwrap();
        json!(h.iter().rev().cloned().collect::<Vec<_>>())
    }

    pub fn list_peers(&self) -> Result<Vec<serde_json::Value>, String> {
        // 只缓存数据库查询返回的 `Vec<PeerRow>`；地址簿/在线/进度状态每次仍实时拼装。
        let rows: Vec<itm_store::PeerRow> = {
            let cached = self.peers_cache.lock().unwrap();
            if let Some(hit) = cached.as_ref() {
                hit.clone()
            } else {
                drop(cached);
                let store = itm_store::Store::open(&self.root.join("itm.db"))?;
                let fetched = store.peers()?;
                *self.peers_cache.lock().unwrap() = Some(fetched.clone());
                fetched
            }
        };
        let addrs = self.peer_addrs.lock().unwrap().clone();
        let routes = self.peer_routes.lock().unwrap().clone();
        Ok(rows.into_iter().map(|p| {
            let dev = hex16(&p.device);
            let route = routes.get(&dev);
            let addr = addrs.get(&dev).cloned()
                .or_else(|| route.map(|r| if !r.lan.is_empty() { r.lan.clone() } else { r.remote.clone() }))
                .filter(|a| !a.is_empty())
                .unwrap_or_else(|| p.name.clone());
            let route_name = route.map(|r| r.name.clone()).filter(|n| !n.is_empty());
            let name = if let Some(rn) = route_name {
                rn
            } else if p.name.contains(':') {
                // 旧库曾把地址串（IP:端口）写进 name（save_peer 的 ON CONFLICT 不更新 name）：
                // 优先用发现到的电脑名或当前会话对端名展示，不改 device 主键与数据库语义。
                let from_disc = parse_hex16(&dev)
                    .map(|d| self.discovered_name(&d))
                    .filter(|n| !n.is_empty() && !n.contains(':'));
                match from_disc {
                    Some(n) => n,
                    None => {
                        let st = self.state.lock().unwrap();
                        if st.peer_device == dev && !st.peer_name.is_empty() && !st.peer_name.contains(':') {
                            st.peer_name.clone()
                        } else {
                            p.name.clone()
                        }
                    }
                }
            } else {
                p.name.clone()
            };
            json!({
                "name": name,
                "device": dev,
                "addr": addr,
                "status": "已配对",
                "last_seen_at": p.last_seen_at
            })
        }).collect())
    }
}

fn apply_progress(state: &Mutex<SyncStatsSnapshot>, p: &SyncProgress) {
    let mut st = state.lock().unwrap();
    if !st.running {
        return;
    }
    // 照片网络差集为空时（含旧版对端发来的空照片阶段回调）不进入「同步照片」假阶段，
    // 让步骤从「同步记录」直接进入「完成」，不闪现「同步照片 95%」。
    if p.phase == "同步照片" && p.bytes_total == 0 && p.bytes_done == 0 && p.total == 0 {
        return;
    }
    // 本地收尾核对项为 0 时不进入假阶段。
    if p.phase == "照片收尾" && p.total == 0 {
        return;
    }
    // 记录是否有真实业务传输：拉取/推送按待传总量，接收/发送按已处理条数（空回调已在源头剔除），
    // 照片按网络字节或差集张数判断。只握手/哈希比对而无增量时 has_work 保持 false。
    let work_here = match p.phase {
        "拉取记录" | "推送记录" => p.total > 0 || p.done > 0,
        "接收记录" | "发送记录" => p.done > 0 || p.total > 0,
        // 快照/初始数据按合并条数（最终回调 done=merged）判断是否真有数据：空库互连拉空快照 merged=0 不算有工作。
        "拉取初始数据" => p.total > 0 || p.done > 0,
        "同步照片" => p.bytes_total > 0 || p.bytes_done > 0 || p.total > 0,
        // 「照片收尾」只是本地目录核对补齐（不产生网络增量数据），不置 has_work，保证空同步静默。
        "照片收尾" => false,
        _ => false,
    };
    if work_here {
        st.has_work = true;
    }
    let step = phase_step(p.phase);
    let hint_changed = st.phase != p.phase || st.stage_hint != p.stage_hint;
    if hint_changed {
        let prev_phase = st.phase.clone();
        st.phase = p.phase.to_string();
        st.stage_hint = p.stage_hint.to_string();
        st.phase_started_ms = now_millis();
        st.step = step;
        match p.phase {
            "拉取记录" => st.push_detail(&format!("开始拉取记录，共 {} 条", p.total)),
            "推送记录" => st.push_detail(&format!("开始推送记录，共 {} 条", p.total)),
            "拉取初始数据" => st.push_detail("正在拉取初始数据…"),
            "同步照片" if p.stage_hint == "passive-send" => st.push_detail("开始同步照片：向对方发送本机照片（由对方按需拉取）…"),
            "同步照片" => st.push_detail("开始同步照片：从对方拉取照片…"),
            "照片收尾" => st.push_detail(&format!("同步照片网络传输完成，开始本地目录收尾核对（{} 项）…", p.total)),
            "接收记录" => st.push_detail("正在接收对方记录…"),
            "发送记录" => st.push_detail("正在发送本机记录…"),
            _ => {}
        }
        if prev_phase == "拉取初始数据" && p.phase == "拉取记录" {
            st.push_detail("初始数据已拉取完成");
        }
        if prev_phase == "拉取记录" && p.phase == "推送记录" && st.pulled > 0 {
            let pulled = st.pulled;
            st.push_detail(&format!("拉取记录完成：{pulled} 条"));
        }
    }
    st.step = st.step.max(step);
    if p.phase == "同步照片" && p.stage_hint == "passive-send" {
        // 被动发送：对方一张一张索要，分母不是全量待传总量——不显示 N/N 假满格，改用不定进度动画 + 已发送量展示。
        st.indeterminate = true;
        st.total = 0;
        st.done = p.done;
        st.bytes_total = 0;
        st.bytes_done = p.bytes_done;
        if p.done > 0 || p.bytes_done > 0 {
            st.has_work = true;
        }
        // 进度条只在后台按比例缓步推进但绝不超过 88%（UI 用不定动画条不展示此百分比），把 95→99 留给收尾阶段。
        let smooth = 50.0 + 35.0 * (p.bytes_done as f64 / (p.bytes_done as f64 + 256.0 * 1024.0 * 1024.0));
        if !hint_changed && smooth > st.percent && st.percent < 88.0 {
            st.percent = smooth.min(88.0);
        } else if hint_changed {
            st.percent = st.percent.min(85.0).max(50.0);
        }
        return;
    }
    st.indeterminate = false;
    st.total = p.total;
    st.done = p.done;
    st.bytes_total = p.bytes_total;
    st.bytes_done = p.bytes_done;
    let candidate = phase_percent(p.phase, p.total, p.done, p.bytes_total, p.bytes_done, st.percent);
    if candidate > st.percent {
        st.percent = candidate.min(99.0);
    }
}

fn phase_step(phase: &str) -> u8 {
    match phase {
        "连接对端" | "核对身份" => 1,
        "拉取初始数据" | "拉取记录" | "推送记录" | "接收记录" | "发送记录" => 2,
        "同步照片" | "照片收尾" => 3,
        "完成" => 4,
        _ => 1,
    }
}

fn phase_percent(phase: &str, total: u64, done: u64, bytes_total: u64, bytes_done: u64, prev: f64) -> f64 {
    let frac = if bytes_total > 0 {
        bytes_done as f64 / bytes_total as f64
    } else if total > 0 {
        done as f64 / total as f64
    } else if done > 0 {
        done as f64 / (done as f64 + 20.0)
    } else {
        0.1
    };
    let (base, span) = match phase {
        "连接对端" => (2.0, 4.0),
        "核对身份" => (6.0, 4.0),
        "拉取初始数据" => (10.0, 35.0),
        "拉取记录" => (15.0, 15.0),
        "推送记录" => (30.0, 20.0),
        "接收记录" => (15.0, 15.0),
        "发送记录" => (30.0, 20.0),
        "同步照片" => (50.0, 45.0),
        // 网络字节传完后进入本地核对落盘阶段，从 95% 平滑推进到 99%，会话成功返回后由外层置 100%。
        "照片收尾" => (95.0, 4.0),
        "完成" => (100.0, 0.0),
        _ => (prev, 0.0),
    };
    let f = if total == 0 && bytes_total == 0 && done == 0 {
        // 阶段刚开始、总量未知：先推进一点点，避免进度条长时间不动。
        if phase == "同步照片" { 0.1 } else { 0.05 }
    } else {
        frac.clamp(0.0, 1.0)
    };
    (base + span * f).max(prev)
}

fn elapsed_secs_of(started_ms: u64, end_ms: u64) -> f64 {
    end_ms.saturating_sub(started_ms) as f64 / 1000.0
}


fn is_db_busy(e: &str) -> bool {
    let low = e.to_ascii_lowercase();
    low.contains("被占用") || low.contains("locked") || low.contains("busy")
}

fn no_autodiscover() -> bool {
    std::env::var("ITM_NO_AUTODISCOVER").map(|v| v == "1").unwrap_or(false)
}

fn load_config(path: &Path) -> SyncConfig {
    std::fs::read_to_string(path).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn load_routes(path: &Path) -> HashMap<String, PeerAddrInfo> {
    let mut map: HashMap<String, PeerAddrInfo> = std::fs::read_to_string(path).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    // 旧版本可能有未勾选的设备；新版本全自动同步，全部迁移为已启用。
    for r in map.values_mut() {
        r.sync = Some(true);
    }
    map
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
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn hex16_to_bytes(addr: &str) -> Result<[u8; 16], String> {
    if addr.len() == 32 { parse_hex16(addr).ok_or("非法设备 ID".into()) }
    else { Err("请用设备 ID 解绑".into()) }
}

fn rand_u64() -> u64 {
    use std::hash::{BuildHasher, Hash, Hasher};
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

fn now_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn format_clock(secs: u64) -> String {
    // 中国标准时间固定 UTC+8（无夏令时）；此前直接用 UTC 秒数格式化，比北京时间慢 8 小时。
    let local_secs = secs.saturating_add(8 * 3600);
    let t = local_secs % 86400;
    format!("{:02}:{:02}:{:02}", t / 3600, (t % 3600) / 60, t % 60)
}

fn format_md_hms(secs: u64) -> String {
    let local_secs = secs.saturating_add(8 * 3600);
    let days = (local_secs / 86400) as i64;
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let _y = if m <= 2 { y + 1 } else { y };
    format!("{:02}-{:02} {}", m, d, format_clock(secs))
}

fn format_byte_size(b: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const KB: f64 = 1024.0;
    let v = b as f64;
    if v >= GB { format!("{:.2} GB", v / GB) }
    else if v >= MB { format!("{:.1} MB", v / MB) }
    else if v >= KB { format!("{:.0} KB", v / KB) }
    else { format!("{b} B") }
}

/// 双向收发总结文案：把「本机收到」与「本机发出」的记录数、照片数、字节量都写明白，
/// 杜绝把照片发给对方后因为本机拉取 0 张而误报「数据已是最新」。
fn session_summary_from_state(st: &SyncStatsSnapshot) -> String {
    if st.pulled == 0 && st.pushed == 0 && st.photos_pulled == 0 && st.photos_sent == 0 {
        return "同步完成，数据已是最新（双端记录与照片核对一致，本次无需传输）".to_string();
    }
    let mut s = format!(
        "同步完成：本机收到记录 {} 条、照片 {} 张；发出记录 {} 条、照片 {} 张",
        st.pulled, st.photos_pulled, st.pushed, st.photos_sent
    );
    if st.bytes_received > 0 || st.bytes_sent > 0 {
        s.push_str(&format!("（下行 {} / 上行 {}）", format_byte_size(st.bytes_received), format_byte_size(st.bytes_sent)));
    }
    if !st.photos_notice.is_empty() {
        s.push_str(&format!("；提示：{}", st.photos_notice));
    }
    s
}

fn load_persisted_history(path: &Path) -> Vec<serde_json::Value> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    let Ok(mut arr) = serde_json::from_str::<Vec<serde_json::Value>>(&text) else { return Vec::new() };
    if arr.len() > 100 {
        arr = arr.split_off(arr.len() - 100);
    }
    arr
}

fn save_persisted_history(path: &Path, h: &[serde_json::Value]) {
    let Some(parent) = path.parent() else { return };
    if std::fs::create_dir_all(parent).is_err() { return; }
    let Ok(bytes) = serde_json::to_vec(h) else { return };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, &bytes).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// 把底层网络/系统错误（含 `os error NNNN`）翻译成中文人话，保留必要上下文。
/// 失败类别：安全拒绝（换密钥/身份不符）单独标记，不与普通网络未连上混为一谈。
fn sync_error_kind(raw: &str) -> &'static str {
    if raw.contains("密钥") || raw.contains("身份") || raw.contains("冒充") || raw.contains("信任") {
        return "security";
    }
    if raw.contains("会话接收超时") || raw.contains("传输中断：会话") {
        return "";
    }
    if raw.contains("连接") || raw.contains("超时") || raw.contains("网络") || raw.contains("未开启同步")
        || raw.contains("正在同步") || raw.contains("TimedOut") || raw.contains("timed out")
        || raw.contains("ConnectionRefused") || raw.contains("ConnectionReset") || raw.contains("os error 100")
        || raw.contains("banner") || raw.contains("握手") || raw.contains("handshake")
        || raw.contains("failed to fill whole buffer") || raw.contains("UnexpectedEof") || raw.contains("unexpected eof")
    {
        return "connect";
    }
    ""
}

fn friendly_sync_error(raw: &str) -> String {
    let s = raw.trim();
    if s.contains("取消") || s.contains("已暂停") || s.contains("已停止") {
        return s.to_string();
    }
    if s.contains("10061") || s.contains("ConnectionRefused") || s.contains("连接被拒绝") {
        return "对方未开机或同步未开启（连接被拒绝）".to_string();
    }
    if s.contains("会话接收超时") || (s.contains("传输中断") && (s.contains("10060") || s.contains("timed out") || s.contains("TimedOut"))) {
        return "传输中途超时（对方响应较慢或网络波动，已传部分已保留，会自动重试继续）".to_string();
    }
    if s.contains("10060") || s.contains("TimedOut") || s.contains("timed out") {
        return "连接对方超时（对方端口繁忙或网络响应慢，正在自动重试）".to_string();
    }
    if s.contains("10054") || s.contains("ConnectionReset") {
        return "连接被对方关闭".to_string();
    }
    if s.contains("banner") || s.contains("握手") || s.contains("handshake") || s.contains("failed to fill whole buffer") {
        return "对方未正常完成同步握手（可能端口被其它程序占用或对方未开启同步）".to_string();
    }
    if s.contains("10051") || s.contains("10065") {
        return "无法连接到对方电脑（网络不通）".to_string();
    }
    if s.contains("os error") {
        // 去掉所有「(os error NNNN)」英文系统错误码段，保留其前后的中文/地址上下文。
        let mut out = String::with_capacity(s.len());
        let mut rest = s;
        while let Some(start) = rest.find("(os error") {
            out.push_str(&rest[..start]);
            if let Some(close) = rest[start..].find(')') {
                rest = &rest[start + close + 1..];
            } else {
                rest = "";
                break;
            }
        }
        out.push_str(rest);
        let trimmed = out
            .trim()
            .trim_end_matches(&[' ', '(', '（', '：', ':'][..])
            .to_string();
        return if trimmed.is_empty() {
            "同步连接失败，请稍后重试".to_string()
        } else {
            trimmed
        };
    }
    s.to_string()
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "本机".into())
}

fn local_ips() -> Vec<String> {
    let mut out = local_ipv4s().iter().map(|ip| ip.to_string()).collect::<Vec<_>>();
    if !out.contains(&"127.0.0.1".into()) { out.push("127.0.0.1".into()); }
    out
}

/// 本机所有网卡 IPv4（含蒲公英/ZeroTier 虚拟网卡），不再只拿默认出口 IP。
fn local_ipv4s() -> Vec<Ipv4Addr> {
    let mut out: Vec<Ipv4Addr> = itm_sync::discover::local_ipv4s();
    if out.is_empty() {
        if let Ok(s) = UdpSocket::bind("0.0.0.0:0") {
            if s.connect("8.8.8.8:80").is_ok() {
                if let Ok(a) = s.local_addr() {
                    if let IpAddr::V4(v4) = a.ip() {
                        if !v4.is_unspecified() && !v4.is_link_local() { out.push(v4); }
                    }
                }
            }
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
    let timeout = if previous.unwrap_or(false) { Duration::from_millis(400) } else { Duration::from_millis(180) };
    TcpStream::connect_timeout(&sock, timeout).is_ok()
}

fn format_ago(secs: u64) -> String {
    if secs == 0 { return String::new(); }
    let now = now_secs();
    let d = now.saturating_sub(secs);
    if d < 60 { "刚刚".into() }
    else if d < 3600 { format!("{} 分钟前", d / 60) }
    else if d < 86400 { format!("{} 小时前", d / 3600) }
    else { format!("{} 天前", d / 86400) }
}


#[cfg(test)]
mod progress_tail_unit_tests {
    use super::*;

    #[test]
    fn photo_tail_phase_maps_to_95_to_99_and_step_3() {
        assert_eq!(phase_step("照片收尾"), 3);
        let p0 = phase_percent("照片收尾", 20, 0, 0, 0, 95.0);
        let p10 = phase_percent("照片收尾", 20, 10, 0, 0, p0);
        let p20 = phase_percent("照片收尾", 20, 20, 0, 0, p10);
        assert!(p0 >= 95.0 && p0 < p10 && p10 < p20 && p20 <= 99.0, "收尾阶段进度应从95单调推进到99: {p0} {p10} {p20}");

        let state = Mutex::new(SyncStatsSnapshot { running: true, percent: 95.0, phase: "同步照片".into(), has_work: true, ..Default::default() });
        apply_progress(&state, &SyncProgress { phase: "照片收尾", stage_hint: "", total: 10, done: 5, bytes_total: 0, bytes_done: 0 });
        let st = state.lock().unwrap();
        assert_eq!(st.phase, "照片收尾");
        assert_eq!(st.step, 3);
        assert_eq!(st.done, 5);
        assert_eq!(st.total, 10);
        assert!(st.percent > 95.0 && st.percent <= 99.0);

        // 0 项收尾假阶段忽略不进入
        drop(st);
        let state2 = Mutex::new(SyncStatsSnapshot { running: true, percent: 95.0, phase: "同步照片".into(), ..Default::default() });
        apply_progress(&state2, &SyncProgress { phase: "照片收尾", stage_hint: "", total: 0, done: 0, bytes_total: 0, bytes_done: 0 });
        assert_eq!(state2.lock().unwrap().phase, "同步照片");
    }

    #[test]
    fn passive_send_marks_indeterminate_without_fake_total_then_active_pull_is_exact() {
        let state = Mutex::new(SyncStatsSnapshot { running: true, percent: 52.0, phase: "核对身份".into(), step: 2, ..Default::default() });
        // 被动发送（对方边要边传，total 动态累加）：应标记不定态、清掉假分母、进度不超过 95
        apply_progress(&state, &SyncProgress { phase: "同步照片", stage_hint: "passive-send", total: 1754, done: 1754, bytes_total: 1024, bytes_done: 1024 });
        {
            let st = state.lock().unwrap();
            assert!(st.indeterminate, "被动发送必须标记为不定进度");
            assert_eq!(st.total, 0, "不定态不应暴露误导性的动态分母");
            assert_eq!(st.done, 1754, "已发送张数应保留供界面展示");
            assert!(st.percent < 90.0, "被动发送不得跳到 95% 假满格，实际 {}", st.percent);
            assert!(st.has_work);
        }
        // 转主动拉取（本机拉对方清单差集，分母固定）：恢复确定进度，按固定分母推进
        apply_progress(&state, &SyncProgress { phase: "同步照片", stage_hint: "active-pull", total: 4740, done: 2370, bytes_total: 4_740_000, bytes_done: 2_370_000 });
        {
            let st = state.lock().unwrap();
            assert!(!st.indeterminate, "主动拉取阶段必须恢复确定进度");
            assert_eq!(st.total, 4740);
            assert_eq!(st.done, 2370);
            assert!(st.percent >= 72.0 && st.percent <= 95.0, "主动拉取一半时进度应在 50~95 中段，实际 {}", st.percent);
        }
        // 超时错误翻译：会话中途超时不归类为 connect，不再误导「未开机/不在同一网络」
        let mid = "连接中断：会话接收超时（对端长时间未响应，os error 10060 timed out）";
        assert_eq!(sync_error_kind(mid), "");
        assert!(friendly_sync_error(mid).contains("传输中途超时"));
        assert!(!friendly_sync_error(mid).contains("未开机"));
        let conn_to = "连接 192.168.1.9:7837 失败：由于连接方在一段时间后没有正确答复 (os error 10060)";
        assert_eq!(sync_error_kind(conn_to), "connect");
        assert!(friendly_sync_error(conn_to).contains("自动重试"));
    }

    #[test]
    fn per_peer_covered_watermark_does_not_mask_offline_peer_c() {
        unsafe { std::env::set_var("ITM_NO_AUTODISCOVER", "1"); }
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("per-peer-watermark-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let svc = SyncService::with_ports(root.clone(), 0, 0).expect("创建测试 SyncService");

        // 两台目标对端 B、C（用合法 32 位 hex device_hex 写入路由表，known_device_ids 即可识别）
        let dev_b = "11111111111111111111111111111111".to_string();
        let dev_c = "22222222222222222222222222222222".to_string();
        svc.set_peer_routes(&dev_b, "127.0.0.1:39101", "");
        svc.set_peer_routes(&dev_c, "127.0.0.1:39102", "");

        svc.change_seq.store(5, Ordering::SeqCst);
        assert!(svc.has_unpushed_local_changes(), "初始两台都未覆盖，应有未推送变更");

        // B 成功同步到 seq=5：只覆盖 B，不能掩盖离线的 C！
        svc.mark_session_covered(5, &dev_b, "127.0.0.1:39101");
        assert!(svc.has_unpushed_local_changes(), "B 成功但 C 离线未覆盖时，仍须保留未推送状态继续补推");
        assert_eq!(svc.covered_change_seq.load(Ordering::SeqCst), 0, "全局兼容水位也应反映最落后的目标 peer 而非最大值");

        // C 随后也成功同步到 seq=5 → 两台都覆盖，停止补推。
        svc.mark_session_covered(5, &dev_c, "127.0.0.1:39102");
        assert!(!svc.has_unpushed_local_changes(), "B、C 均覆盖到当前 change_seq 后才算全部推完");
        assert_eq!(svc.covered_change_seq.load(Ordering::SeqCst), 5);

        // 会话进行中又发生本地写入（seq 5→6）：B 按旧水位 5 成功不能掩盖 seq=6 的新写入。
        svc.change_seq.store(6, Ordering::SeqCst);
        svc.mark_session_covered(5, &dev_b, "127.0.0.1:39101");
        assert!(svc.has_unpushed_local_changes(), "会话开始后新写入 seq=6 未被覆盖，必须继续补推");
        svc.mark_session_covered(6, &dev_b, "127.0.0.1:39101");
        assert!(svc.has_unpushed_local_changes(), "B 覆盖到 6 但 C 仍在 5，仍未全推完");
        svc.mark_session_covered(6, &dev_c, "127.0.0.1:39102");
        assert!(!svc.has_unpushed_local_changes(), "B、C 都覆盖到 6 后停止补推");

        // 单调性：迟到的小水位回写不得降低已覆盖水位。
        svc.mark_session_covered(3, &dev_b, "127.0.0.1:39101");
        assert!(!svc.has_unpushed_local_changes(), "旧会话迟到回写不得把水位倒退");

        drop(svc);
        let _ = std::fs::remove_dir_all(&root);
    }
}
