//! 自动同步（跨网络，可配合 Tailscale / ZeroTier 使用）。
//!
//! 和旧的「局域网临时通道」不同：这里每台电脑常驻一个同步端口，双方各自
//! 定时拉取对方的变更，不需要谁先点「开启通道」，也没有 15 分钟时效。
//!
//! 核心不是传输通道，而是「变更历史 + 删除墓碑」：
//! - 每个文件记录 size / mtime / 指纹；
//! - 删除文件时写一条墓碑（路径 + 删除时间 + 哪台机器删的）；
//! - 同步时比较双方状态：删除时间较新就删，修改时间较新就覆盖。
//!
//! 所以 A 删掉一张照片，B 下一次拉取时会看到墓碑，把本地那张也删掉，
//! 而不是因为「B 还有」又把照片传回 A。同步记录里会写明删了哪个文件。
//!
//! 只同步 `data/` 下的业务数据；账号、日志、本机配置、缩略图缓存不参与。
//! 对端地址可以是局域网 IP、Tailscale 的 100.x 地址或 MagicDNS 域名。

use crate::store::AppState;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DEFAULT_PORT: u16 = 17878;
/// 墓碑保留 180 天：足够覆盖“两台电脑几个月没同时开机”的情况，
/// 又不会让墓碑表无限增长。
const TOMB_KEEP_SECS: u64 = 180 * 24 * 3600;
const MAX_ENTRIES: usize = 30_000;
const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;

pub(crate) const ITEM_TS: &str = "_同步时间";

pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn data_dir(root: &Path) -> PathBuf {
    root.join("data")
}

fn sync_dir(root: &Path) -> PathBuf {
    root.join("data").join(".sync")
}

fn random_hex(n: usize) -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    while out.len() < n {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        );
        h.write_u32(std::process::id());
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out.truncate(n);
    out
}

fn hash_bytes(data: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", h)
}

// ---------- 配置 ----------

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Config {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_port")]
    pub port: u16,
    /// 本机自己的同步密钥：配对时交给对方，对方据此认我们这台机器。
    #[serde(default)]
    pub key: String,
    /// 旧版单对端字段，只用于读取老配置；新配置统一写 peers。
    #[serde(default)]
    pub peer: String,
    /// 对端地址列表（host:port）。自动发现会自动往里加，用户不用手填。
    #[serde(default)]
    pub peers: Vec<String>,
    /// 已配对设备的密钥。配对时自动交换，之后双方互相认这台机器。
    #[serde(default)]
    pub trusted: Vec<String>,
    /// 自动发现同 Tailscale 网络里的其它本软件（默认开）。
    #[serde(default = "default_true")]
    pub auto_discover: bool,
    #[serde(default = "default_true")]
    pub sync_photos: bool,
}

fn default_port() -> u16 {
    DEFAULT_PORT
}
fn default_true() -> bool {
    true
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_PORT,
            key: random_hex(20),
            peer: String::new(),
            peers: Vec::new(),
            trusted: Vec::new(),
            auto_discover: true,
            sync_photos: true,
        }
    }
}

/// 老配置里的单个 peer 合并进 peers，去重后返回所有对端。
pub fn peer_list(cfg: &Config) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |s: &str| {
        let s = s.trim();
        if !s.is_empty() && !out.iter().any(|x| x == s) {
            out.push(s.to_string());
        }
    };
    for p in &cfg.peers {
        push(p);
    }
    if !cfg.peer.trim().is_empty() {
        push(&cfg.peer);
    }
    out
}

fn config_path(root: &Path) -> PathBuf {
    sync_dir(root).join("config.json")
}

pub fn load_config(root: &Path) -> Config {
    let _ = fs::create_dir_all(sync_dir(root));
    let p = config_path(root);
    match fs::read_to_string(&p)
        .ok()
        .and_then(|t| serde_json::from_str::<Config>(&t).ok())
    {
        Some(mut c) => {
            if c.port == 0 {
                c.port = DEFAULT_PORT;
            }
            if c.key.is_empty() {
                c.key = random_hex(20);
                let _ = save_config(root, &c);
            }
            c
        }
        None => {
            let c = Config::default();
            let _ = save_config(root, &c);
            c
        }
    }
}

pub fn save_config(root: &Path, c: &Config) -> Result<(), String> {
    let _ = fs::create_dir_all(sync_dir(root));
    let text = serde_json::to_string_pretty(c).map_err(|e| e.to_string())?;
    let tmp = sync_dir(root).join("config.json.tmp");
    fs::write(&tmp, text).map_err(|e| format!("保存同步配置失败：{e}"))?;
    // Windows 上 rename 不能覆盖已存在的目标，必须先删。
    let _ = fs::remove_file(config_path(root));
    fs::rename(&tmp, config_path(root)).map_err(|e| format!("保存同步配置失败：{e}"))
}

pub fn reset_key(root: &Path) -> Config {
    let mut c = load_config(root);
    c.key = random_hex(20);
    // 旧密钥作废；保留对端地址，自动发现会在下一轮用 401 探测到并重新配对。
    c.trusted.clear();
    let _ = save_config(root, &c);
    c
}

// ---------- 机器标识 ----------

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Machine {
    id: String,
    name: String,
}

fn machine_path(root: &Path) -> PathBuf {
    sync_dir(root).join("machine.json")
}

fn machine(root: &Path) -> Machine {
    let _ = fs::create_dir_all(sync_dir(root));
    if let Some(m) = fs::read_to_string(machine_path(root))
        .ok()
        .and_then(|t| serde_json::from_str::<Machine>(&t).ok())
    {
        if !m.id.is_empty() {
            return m;
        }
    }
    let name = std::env::var("COMPUTERNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "本机".to_string());
    let m = Machine {
        id: random_hex(16),
        name,
    };
    let _ = fs::write(
        machine_path(root),
        serde_json::to_string_pretty(&m).unwrap_or_default(),
    );
    m
}

// ---------- 墓碑 ----------

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Tomb {
    at: u64,
    by: String,
    #[serde(default)]
    note: String,
}

fn tombs_path(root: &Path) -> PathBuf {
    sync_dir(root).join("tombstones.json")
}

fn load_tombs(root: &Path) -> BTreeMap<String, Tomb> {
    fs::read_to_string(tombs_path(root))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_tombs(root: &Path, m: &BTreeMap<String, Tomb>) {
    let _ = fs::create_dir_all(sync_dir(root));
    if let Ok(text) = serde_json::to_string(m) {
        let tmp = sync_dir(root).join("tombstones.json.tmp");
        if fs::write(&tmp, text).is_ok() {
            let _ = fs::remove_file(tombs_path(root));
            let _ = fs::rename(&tmp, tombs_path(root));
        }
    }
}

fn tomb_lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(()))
}

// ---------- 条目级墓碑 ----------
//
// 文件级墓碑解决“删了一张照片”；这里解决“删了某个月记录里的一个楼栋/一个承租单位”。
// 否则按条目合并时，对方旧文件里的那条会被当成“对方独有”又合并回来。

#[derive(Serialize, Deserialize, Clone, Debug)]
struct ItemTomb {
    at: u64,
    by: String,
    #[serde(default)]
    note: String,
}

type ItemTombs = BTreeMap<String, ItemTomb>;

fn item_tombs_path(root: &Path) -> PathBuf {
    sync_dir(root).join("item_tombstones.json")
}

fn item_key(file: &str, key: &str) -> String {
    // 用不可见分隔符，避免单位名/楼栋名里本身带 # 或 / 时撞车。
    format!("{file}\u{1f}{key}")
}

fn load_item_tombs(root: &Path) -> ItemTombs {
    let now = now_secs();
    let mut m: ItemTombs = fs::read_to_string(item_tombs_path(root))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    m.retain(|_, t| now.saturating_sub(t.at) <= TOMB_KEEP_SECS);
    m
}

fn save_item_tombs(root: &Path, m: &ItemTombs) {
    let _ = fs::create_dir_all(sync_dir(root));
    if let Ok(text) = serde_json::to_string(m) {
        let tmp = sync_dir(root).join("item_tombstones.json.tmp");
        if fs::write(&tmp, text).is_ok() {
            let target = item_tombs_path(root);
            let _ = fs::remove_file(&target);
            let _ = fs::rename(&tmp, &target);
        }
    }
}

pub fn mark_item_deleted(root: &Path, file: &str, keys: &[String], note: &str) {
    if keys.is_empty() {
        return;
    }
    let _g = tomb_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut tombs = load_item_tombs(root);
    let by = machine(root).id;
    let at = now_secs();
    for k in keys {
        tombs.insert(
            item_key(file, k),
            ItemTomb {
                at,
                by: by.clone(),
                note: note.to_string(),
            },
        );
    }
    save_item_tombs(root, &tombs);
}

pub(crate) fn item_key_text(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    // 台账/异常条目用稳定 id；系统用名称。
    if let Some(s) = v.get("id").and_then(|x| x.as_str()) {
        if !s.trim().is_empty() {
            return s.to_string();
        }
    }
    if let Some(s) = v.get("名称").and_then(|x| x.as_str()) {
        return s.to_string();
    }
    serde_json::to_string(v).unwrap_or_default()
}

/// 业务层删除文件后调用：把路径变成墓碑，下一次同步时对方才会删。
/// `note` 是给人看的说明（如「删除承租单位照片 2026-12/某某 家」）。
pub fn mark_deleted(root: &Path, items: &[(String, String)]) {
    if items.is_empty() {
        return;
    }
    let _g = tomb_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut tombs = load_tombs(root);
    let by = machine(root).id;
    let at = now_secs();
    for (path, note) in items {
        tombs.insert(
            path.clone(),
            Tomb {
                at,
                by: by.clone(),
                note: note.clone(),
            },
        );
    }
    save_tombs(root, &tombs);
}

// ---------- 同步历史（给用户看“删了哪一个”） ----------

#[derive(Serialize, Deserialize, Clone, Debug)]
struct HistItem {
    ts: u64,
    kind: String,
    path: String,
    note: String,
}

fn history_path(root: &Path) -> PathBuf {
    sync_dir(root).join("history.jsonl")
}

fn history_lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(()))
}

fn add_history(root: &Path, kind: &str, path: &str, note: &str) {
    let _g = history_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _ = fs::create_dir_all(sync_dir(root));
    let p = history_path(root);
    if let Ok(meta) = fs::metadata(&p) {
        if meta.len() > 1024 * 1024 {
            // 保留最近 500 行，避免长期同步把文件撑大
            if let Ok(text) = fs::read_to_string(&p) {
                let keep: Vec<&str> = text.lines().rev().take(500).collect();
                let rebuilt: Vec<&str> = keep.into_iter().rev().collect();
                let _ = fs::write(&p, rebuilt.join("\n") + "\n");
            }
        }
    }
    let line = serde_json::to_string(&HistItem {
        ts: now_secs(),
        kind: kind.to_string(),
        path: path.to_string(),
        note: note.to_string(),
    })
    .unwrap_or_default();
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&p) {
        use std::io::Write;
        let _ = writeln!(f, "{line}");
    }
}

pub fn read_history(root: &Path, limit: usize) -> Vec<Value> {
    let text = fs::read_to_string(history_path(root)).unwrap_or_default();
    let items: Vec<Value> = text
        .lines()
        .rev()
        .take(limit)
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect();
    items
        .into_iter()
        .map(|v| {
            json!({
                "ts": v.get("ts").and_then(|x| x.as_u64()).unwrap_or(0),
                "time": fmt_time(v.get("ts").and_then(|x| x.as_u64()).unwrap_or(0)),
                "kind": v.get("kind").and_then(|x| x.as_str()).unwrap_or(""),
                "path": v.get("path").and_then(|x| x.as_str()).unwrap_or(""),
                "note": v.get("note").and_then(|x| x.as_str()).unwrap_or(""),
            })
        })
        .collect()
}

fn fmt_time(ts: u64) -> String {
    if ts == 0 {
        return "—".to_string();
    }
    let secs = ts + 8 * 3600;
    let days = secs / 86400;
    let rem = secs % 86400;
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, mo, d) = civil_from_days(days as i64);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 + doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// ---------- 文件清单 ----------

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct CacheEntry {
    size: u64,
    mtime: u64,
    hash: String,
}

type Index = BTreeMap<String, CacheEntry>;

fn index_path(root: &Path) -> PathBuf {
    sync_dir(root).join("index.json")
}

fn load_index(root: &Path) -> Index {
    fs::read_to_string(index_path(root))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_index(root: &Path, idx: &Index) -> bool {
    if load_index(root) == *idx {
        return false;
    }
    let _ = fs::create_dir_all(sync_dir(root));
    if let Ok(text) = serde_json::to_string(idx) {
        let tmp = sync_dir(root).join("index.json.tmp");
        if fs::write(&tmp, text).is_ok() {
            let _ = fs::remove_file(index_path(root));
            return fs::rename(&tmp, index_path(root)).is_ok();
        }
    }
    false
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Entry {
    path: String,
    size: u64,
    mtime: u64,
    hash: String,
    /// 0 = 文件存在；>0 = 该时间点被删除。
    deleted_at: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Manifest {
    machine: String,
    name: String,
    version: String,
    entries: Vec<Entry>,
    /// 条目级删除墓碑（文件内删掉的楼栋/承租单位）。
    /// 必须随清单传给对端，否则对端只知道“我这里还有这一条”，
    /// 无法区分“对方从来没有”还是“对方刚删掉”。
    #[serde(default)]
    item_tombs: BTreeMap<String, ItemTomb>,
}

fn is_local_only_name(name: &str) -> bool {
    matches!(
        name,
        "accounts.json"
            | "login_sessions.json"
            | "schema.json"
            | "update.log"
            | "apply_update.ps1"
            | ".shortcut-version"
    ) || name.contains(".bak-")
        || name.starts_with(".backup_")
        || name.starts_with(".restore_upload_")
        || name.ends_with(".tmp")
}

fn is_skip_dir(name: &str) -> bool {
    matches!(name, ".sync" | ".thumbs" | ".browser-profile" | "logs")
}

fn is_photo_path(rel: &str) -> bool {
    rel.starts_with("photos/") || rel.starts_with("tenant_photos/")
}

fn fingerprint(path: &Path, size: u64, mtime: u64) -> String {
    // 照片动辄几百 KB 到几 MB，2000 多张全量读一遍要几十秒。
    // 照片文件名本身已经带序号/时间，内容被原地替换的概率极低，
    // 用 size+mtime 做指纹足够；文本 JSON 则读内容算真哈希。
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let is_img = matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "bmp");
    if is_img || size > 4 * 1024 * 1024 {
        // 不能把 mtime 放进指纹：从对方下载后本机 mtime 会变成“现在”，
        // 两边指纹永远不同，下一次同步又会当成冲突。照片文件名本身唯一，
        // 用大小做跨机稳定的指纹即可。
        return format!("s{size}");
    }
    fs::read(path)
        .map(|b| hash_bytes(&b))
        .unwrap_or_else(|_| format!("u{size}-{mtime}"))
}

fn walk(
    dir: &Path,
    data: &Path,
    out: &mut Vec<(String, u64, u64)>,
    sync_photos: bool,
) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else { continue };
        if is_local_only_name(name) {
            continue;
        }
        let Ok(rel) = p.strip_prefix(data) else { continue };
        let rel = rel.to_string_lossy().replace('\\', "/");
        if p.is_dir() {
            if is_skip_dir(name) {
                continue;
            }
            if !sync_photos && is_photo_path(&rel) {
                continue;
            }
            walk(&p, data, out, sync_photos);
        } else if p.is_file() {
            let Ok(meta) = fs::metadata(&p) else { continue };
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            out.push((rel, meta.len(), mtime));
        }
    }
}

fn build_manifest(root: &Path, sync_photos: bool) -> Manifest {
    let data = data_dir(root);
    let m = machine(root);
    let old_index = load_index(root);
    let mut files = Vec::new();
    if data.exists() {
        walk(&data, &data, &mut files, sync_photos);
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    if files.len() > MAX_ENTRIES {
        files.truncate(MAX_ENTRIES);
    }

    let mut entries: BTreeMap<String, Entry> = BTreeMap::new();
    let mut next_index = Index::new();
    for (rel, size, mtime) in files {
        let hash = match old_index.get(&rel) {
            Some(c) if c.size == size && c.mtime == mtime => c.hash.clone(),
            _ => fingerprint(&data.join(&rel), size, mtime),
        };
        next_index.insert(
            rel.clone(),
            CacheEntry {
                size,
                mtime,
                hash: hash.clone(),
            },
        );
        entries.insert(
            rel.clone(),
            Entry {
                path: rel,
                size,
                mtime,
                hash,
                deleted_at: 0,
            },
        );
    }

    // 兜底：上次索引里有、这次磁盘上消失的文件，自动补墓碑。
    // 正常删除路径都会调 mark_deleted；这一层防的是异常退出、手工删文件
    // 等没走到业务代码的情况。
    let now = now_secs();
    let mut tombs = load_tombs(root);
    let mut new_tombs: Vec<(String, String)> = Vec::new();
    for old_path in old_index.keys() {
        if sync_photos || !is_photo_path(old_path) {
            if !entries.contains_key(old_path) && !tombs.contains_key(old_path) {
                new_tombs.push((old_path.clone(), "文件已不在本机".to_string()));
            }
        }
    }
    if !new_tombs.is_empty() {
        let by = m.id.clone();
        for (path, note) in &new_tombs {
            tombs.insert(
                path.clone(),
                Tomb {
                    at: now,
                    by: by.clone(),
                    note: note.clone(),
                },
            );
        }
        save_tombs(root, &tombs);
    }

    for (path, t) in &tombs {
        if now.saturating_sub(t.at) > TOMB_KEEP_SECS {
            continue;
        }
        if !sync_photos && is_photo_path(path) {
            continue;
        }
        if entries.contains_key(path) {
            continue;
        }
        entries.insert(
            path.clone(),
            Entry {
                path: path.clone(),
                size: 0,
                mtime: 0,
                hash: String::new(),
                deleted_at: t.at,
            },
        );
    }

    save_index(root, &next_index);
    Manifest {
        machine: m.id,
        name: m.name,
        version: env!("CARGO_PKG_VERSION").to_string(),
        entries: entries.into_values().collect(),
        item_tombs: load_item_tombs(root),
    }
}

// ---------- 对比与应用 ----------

#[derive(Debug)]
enum Action {
    Pull(Entry),
    Delete(Entry),
    Conflict(Entry),
    /// 两边都改过同一个 JSON 文件：按楼栋/单位/系统/字段合并，而不是整文件覆盖。
    Merge(Entry),
}

fn is_map_file(path: &str) -> bool {
    (path.starts_with("records/") || path.starts_with("tenant_records/"))
        && path.ends_with(".json")
}

fn is_merge_file(path: &str) -> bool {
    if is_map_file(path) {
        return true;
    }
    (path.starts_with("projects/")
        || path.starts_with("tenant_base/")
        || path.starts_with("ledger/"))
        && path.ends_with(".json")
}

/// 取较晚的日期。ISO 日期字符串可以直接按字典序比较。
fn later_date(l: &str, r: &str) -> String {
    let lt = l.trim();
    let rt = r.trim();
    if lt.is_empty() {
        return rt.to_string();
    }
    if rt.is_empty() {
        return lt.to_string();
    }
    if rt > lt {
        rt.to_string()
    } else {
        lt.to_string()
    }
}

fn status_rank(s: &str) -> u8 {
    match s {
        "异常" | "有问题" => 4,
        "部分异常" => 3,
        "正常" => 2,
        "未检查" => 1,
        _ => 0,
    }
}

fn worse_status(l: &str, r: &str) -> String {
    // 安全检查宁可多报：两边不一致时保留更严重的状态，避免漏掉隐患。
    if status_rank(r) > status_rank(l) {
        r.to_string()
    } else {
        l.to_string()
    }
}

fn union_array(l: &Value, r: &Value) -> Value {
    let mut out: Vec<Value> = l.as_array().cloned().unwrap_or_default();
    let mut seen: Vec<String> = out.iter().map(item_key_text).collect();
    for item in r.as_array().cloned().unwrap_or_default() {
        let k = item_key_text(&item);
        if !seen.contains(&k) {
            seen.push(k);
            out.push(item);
        }
    }
    Value::Array(out)
}

/// 合并两段文本：一方为空取另一方；一方包含另一方取更完整的；
/// 两边都改且互不包含时保留两段（去重后拼接），绝不静默丢掉一边。
fn merge_text(l: &str, r: &str) -> (String, bool) {
    let lt = l.trim();
    let rt = r.trim();
    if lt.is_empty() {
        return (r.to_string(), !rt.is_empty());
    }
    if rt.is_empty() {
        return (l.to_string(), false);
    }
    if lt == rt {
        return (l.to_string(), false);
    }
    if lt.contains(rt) {
        return (l.to_string(), true);
    }
    if rt.contains(lt) {
        return (r.to_string(), true);
    }
    let sep = if lt.contains('\n') || rt.contains('\n') {
        "\n"
    } else {
        "；"
    };
    let mut parts: Vec<&str> = Vec::new();
    for s in [lt, rt] {
        for line in s.split(['\n', '；', ';']) {
            let t = line.trim();
            if !t.is_empty() && !parts.contains(&t) {
                parts.push(t);
            }
        }
    }
    (parts.join(sep), true)
}

fn merge_string(l: &str, r: &str, key: &str, remote_newer: bool) -> (Value, usize) {
    if key == "状态" {
        let s = worse_status(l, r);
        let changed = s != l;
        return (json!(s), if changed { 1 } else { 0 });
    }
    if key.contains("日期") {
        let s = later_date(l, r);
        let changed = s != l && s != r;
        return (json!(s), if changed { 1 } else { 0 });
    }
    // 销号人员可能是多人，两个人都填过时保留双方名字。
    if key.contains("维修人员") || key.contains("销号人员") {
        let (s, c) = merge_text(l, r);
        return (json!(s), if c { 1 } else { 0 });
    }
    let is_text = ["建议", "描述", "内容", "情况", "备注", "措施", "处理"]
        .iter()
        .any(|k| key.contains(k));
    if is_text {
        let (s, c) = merge_text(l, r);
        return (json!(s), if c { 1 } else { 0 });
    }
    // 名称/人员/单位这类字段不能拼接，取修改文件较新的一方；
    // 两边确实不同就记一次冲突，至少同步记录里能看见。
    let pick_r = remote_newer;
    let v = if pick_r { r } else { l };
    (json!(v), if l != r { 1 } else { 0 })
}

fn merge_value(l: &Value, r: &Value, key: &str, remote_newer: bool) -> (Value, usize) {
    if l == r {
        return (l.clone(), 0);
    }
    if key == "源已删除" {
        // 一边认为来源已删、一边还没删：保留“已删”更安全，避免把
        // 已经清理掉的隐患又当成在办项。
        let lb = l.as_bool().unwrap_or(false);
        let rb = r.as_bool().unwrap_or(false);
        return (json!(lb || rb), if lb != rb { 1 } else { 0 });
    }
    match (l, r) {
        (Value::Object(lo), Value::Object(ro)) => {
            let mut out = lo.clone();
            let mut c = 0;
            for (k, rv) in ro {
                match lo.get(k) {
                    Some(lv) => {
                        let (v, n) = merge_value(lv, rv, k, remote_newer);
                        out.insert(k.clone(), v);
                        c += n;
                    }
                    None => {
                        out.insert(k.clone(), rv.clone());
                    }
                }
            }
            (Value::Object(out), c)
        }
        (Value::Array(la), Value::Array(ra)) => {
            let mut out = la.clone();
            let mut c = 0;
            for rv in ra {
                let rk = item_key_text(rv);
                if let Some(pos) = out.iter().position(|x| item_key_text(x) == rk) {
                    let (v, n) = merge_value(&out[pos], rv, key, remote_newer);
                    out[pos] = v;
                    c += n;
                } else {
                    out.push(rv.clone());
                }
            }
            (Value::Array(out), c)
        }
        (Value::String(ls), Value::String(rs)) => merge_string(ls, rs, key, remote_newer),
        (Value::Null, _) => (r.clone(), 0),
        (_, Value::Null) => (l.clone(), 0),
        _ => {
            let v = if remote_newer { r.clone() } else { l.clone() };
            (v, 1)
        }
    }
}

/// 系统的异常按 id 合并，状态由异常数量重新推导，避免一边“正常”一边“异常”时
/// 把隐患漏掉。
fn merge_system(l: &Value, r: &Value, remote_newer: bool) -> (Value, usize) {
    let mut out = l.clone();
    let la = l.get("异常").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let ra = r.get("异常").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let mut arr: Vec<Value> = la;
    let mut c = 0;
    for rv in ra {
        let rk = item_key_text(&rv);
        if let Some(pos) = arr.iter().position(|x| item_key_text(x) == rk) {
            let (v, n) = merge_value(&arr[pos], &rv, "异常", remote_newer);
            arr[pos] = v;
            c += n;
        } else {
            arr.push(rv);
        }
    }
    let has = !arr.is_empty();
    if let Some(o) = out.as_object_mut() {
        o.insert("异常".into(), Value::Array(arr));
        o.insert(
            "状态".into(),
            json!(if has { "部分异常" } else { "正常" }),
        );
    }
    (out, c)
}

fn merge_systems(l: &Value, r: &Value, remote_newer: bool) -> (Value, usize) {
    let mut out: Vec<Value> = l.as_array().cloned().unwrap_or_default();
    let mut c = 0;
    for rv in r.as_array().cloned().unwrap_or_default() {
        let name = rv.get("名称").and_then(|x| x.as_str()).unwrap_or("");
        if let Some(pos) = out.iter().position(|x| {
            x.get("名称").and_then(|n| n.as_str()).unwrap_or("") == name
        }) {
            let (v, n) = merge_system(&out[pos], &rv, remote_newer);
            out[pos] = v;
            c += n;
        } else {
            out.push(rv);
        }
    }
    (Value::Array(out), c)
}

/// 楼栋实测记录：日期取较晚、照片/补测日期取并集、系统按名称和异常 id 合并。
fn merge_fire_record(l: &Value, r: &Value, remote_newer: bool) -> (Value, usize) {
    let (Value::Object(lo), Value::Object(ro)) = (l, r) else {
        return (if remote_newer { r.clone() } else { l.clone() }, 1);
    };
    let mut out = lo.clone();
    let mut c = 0;
    for (k, rv) in ro {
        let Some(lv) = lo.get(k) else {
            out.insert(k.clone(), rv.clone());
            continue;
        };
        if lv == rv {
            continue;
        }
        match k.as_str() {
            "日期" => {
                out.insert(k.clone(), json!(later_date(
                    lv.as_str().unwrap_or(""),
                    rv.as_str().unwrap_or("")
                )));
                c += 1;
            }
            "照片" | "补测日期" => {
                out.insert(k.clone(), union_array(lv, rv));
            }
            "系统" => {
                let (v, n) = merge_systems(lv, rv, remote_newer);
                out.insert(k.clone(), v);
                c += n;
            }
            _ => {
                let (v, n) = merge_value(lv, rv, k, remote_newer);
                out.insert(k.clone(), v);
                c += n;
            }
        }
    }
    (Value::Object(out), c)
}

/// 承租单位记录的问题项和问题项ID 必须一一对应，不能像普通数组那样直接并集。
fn merge_problem_pairs(l: &Value, r: &Value) -> (Vec<Value>, Vec<Value>) {
    let lp: Vec<String> = l
        .get("问题项")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    let li: Vec<String> = l
        .get("问题项ID")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    let rp: Vec<String> = r
        .get("问题项")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    let ri: Vec<String> = r
        .get("问题项ID")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();

    let mut texts: Vec<String> = Vec::new();
    let mut ids: Vec<String> = Vec::new();
    let mut used_ids: Vec<String> = Vec::new();
    let push = |text: &str, id: &str, texts: &mut Vec<String>, ids: &mut Vec<String>, used: &mut Vec<String>| {
        let t = text.trim();
        if t.is_empty() || texts.iter().any(|x| x == t) {
            return;
        }
        let id = id.trim();
        let final_id = if !id.is_empty() && !used.iter().any(|x| x == id) {
            id.to_string()
        } else {
            crate::ledger::new_source_id()
        };
        if !used.iter().any(|x| x == &final_id) {
            used.push(final_id.clone());
        }
        texts.push(t.to_string());
        ids.push(final_id);
    };
    for i in 0..lp.len() {
        push(
            &lp[i],
            li.get(i).map(|s| s.as_str()).unwrap_or(""),
            &mut texts,
            &mut ids,
            &mut used_ids,
        );
    }
    for i in 0..rp.len() {
        push(
            &rp[i],
            ri.get(i).map(|s| s.as_str()).unwrap_or(""),
            &mut texts,
            &mut ids,
            &mut used_ids,
        );
    }
    (
        texts.into_iter().map(Value::String).collect(),
        ids.into_iter().map(Value::String).collect(),
    )
}

fn merge_tenant_record(l: &Value, r: &Value, remote_newer: bool) -> (Value, usize) {
    let (Value::Object(lo), Value::Object(ro)) = (l, r) else {
        return (if remote_newer { r.clone() } else { l.clone() }, 1);
    };
    let mut out = lo.clone();
    let mut c = 0;
    let (texts, ids) = merge_problem_pairs(l, r);
    let local_problems = lo.get("问题项").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
    let remote_problems = ro.get("问题项").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
    out.insert("问题项".into(), Value::Array(texts));
    out.insert("问题项ID".into(), Value::Array(ids));
    if local_problems != remote_problems {
        c += 1;
    }

    for (k, rv) in ro {
        let Some(lv) = lo.get(k) else {
            out.insert(k.clone(), rv.clone());
            continue;
        };
        if lv == rv {
            continue;
        }
        match k.as_str() {
            "问题项" | "问题项ID" => {} // 上面已单独处理
            "日期" => {
                out.insert(k.clone(), json!(later_date(
                    lv.as_str().unwrap_or(""),
                    rv.as_str().unwrap_or("")
                )));
                c += 1;
            }
            "状态" => {
                out.insert(k.clone(), json!(worse_status(
                    lv.as_str().unwrap_or(""),
                    rv.as_str().unwrap_or("")
                )));
                c += 1;
            }
            "照片" => {
                out.insert(k.clone(), union_array(lv, rv));
            }
            "整改建议" => {
                let (s, ch) = merge_text(lv.as_str().unwrap_or(""), rv.as_str().unwrap_or(""));
                out.insert(k.clone(), json!(s));
                // 合并过两边的文字就不再算“自动生成”，避免下次又覆盖掉
                out.insert("整改建议来源".into(), json!("manual"));
                if ch {
                    c += 1;
                }
            }
            _ => {
                let (v, n) = merge_value(lv, rv, k, remote_newer);
                out.insert(k.clone(), v);
                c += n;
            }
        }
    }
    (Value::Object(out), c)
}

fn merge_map_file(
    file: &str,
    l: &Value,
    r: &Value,
    remote_newer: bool,
    tombs: &ItemTombs,
    local_mtime: u64,
    remote_mtime: u64,
) -> (Value, usize, Vec<Value>) {
    let (Value::Object(lo), Value::Object(ro)) = (l, r) else {
        return (if remote_newer { r.clone() } else { l.clone() }, 0, vec![]);
    };
    let mut out = lo.clone();
    let mut c = 0;
    let mut details = Vec::new();
    for (k, rv) in ro {
        let tkey = item_key(file, k);
        match lo.get(k) {
            Some(lv) => {
                let (merged, n) = if file.starts_with("tenant_records/") {
                    merge_tenant_record(lv, rv, remote_newer)
                } else {
                    merge_fire_record(lv, rv, remote_newer)
                };
                if n > 0 {
                    details.push(json!({
                        "key": k,
                        "local": lv,
                        "remote": rv,
                        "merged": merged,
                    }));
                }
                c += n;
                out.insert(k.clone(), merged);
            }
            None => {
                // 只有对方有：如果本机在这之后删过它，就不要加回来。
                // 用条目自己的更新时间判断，避免“对方只是改了同文件的另一条”
                // 导致整个文件的 mtime 变新、删掉的条目被误判为“后来改过”。
                if let Some(t) = tombs.get(&tkey) {
                    let item_time = rv
                        .get(ITEM_TS)
                        .and_then(|x| x.as_u64())
                        .unwrap_or(remote_mtime);
                    if t.at >= item_time {
                        continue;
                    }
                }
                out.insert(k.clone(), rv.clone());
            }
        }
    }
    // 本地独有的条目：如果对方发来了“已删除”墓碑，且本地这一条在删除之后
    // 没再改过，就从合并结果里移除。否则 B 只要改同文件的另一条，
    // 文件就变新了，A 删掉的条目会被当成“B 独有”又合并回来。
    let local_keys: Vec<String> = lo.keys().cloned().collect();
    for k in local_keys {
        if ro.contains_key(&k) {
            continue;
        }
        if let Some(t) = tombs.get(&item_key(file, &k)) {
            let ts = lo
                .get(&k)
                .and_then(|v| v.get(ITEM_TS))
                .and_then(|x| x.as_u64())
                .unwrap_or(local_mtime);
            if t.at >= ts {
                out.remove(&k);
            }
        }
    }
    (Value::Object(out), c, details)
}

fn merge_doc_file(
    file: &str,
    l: &Value,
    r: &Value,
    remote_newer: bool,
    tombs: &ItemTombs,
    local_mtime: u64,
    remote_mtime: u64,
) -> (Value, usize, Vec<Value>) {
    let (mut merged, c) = merge_value(l, r, "", remote_newer);
    // 楼栋/承租单位/问题项是集合：并集之后再过滤“确实已经删掉”的条目。
    if let Some(obj) = merged.as_object_mut() {
        for field in ["楼栋", "承租单位", "检查问题项", "记录"] {
            if let Some(arr) = obj.get_mut(field).and_then(|v| v.as_array_mut()) {
                let r_arr: Vec<Value> = r
                    .get(field)
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let l_arr: Vec<Value> = l
                    .get(field)
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                arr.retain(|item| {
                    let k = item_key_text(item);
                    match tombs.get(&item_key(file, &k)) {
                        Some(t) => {
                            // 优先用条目自己的 _同步时间（台账/记录条目）；
                            // 字符串清单没有条目时间，退回顶层 map 或文件时间。
                            let item_time = if let Some(re) =
                                r_arr.iter().find(|x| item_key_text(x) == k)
                            {
                                re.get(ITEM_TS)
                                    .and_then(|x| x.as_u64())
                                    .or_else(|| {
                                        r.get(ITEM_TS)
                                            .and_then(|m| m.get(field))
                                            .and_then(|m| m.get(&k))
                                            .and_then(|x| x.as_u64())
                                    })
                                    .unwrap_or(remote_mtime)
                            } else if let Some(le) =
                                l_arr.iter().find(|x| item_key_text(x) == k)
                            {
                                le.get(ITEM_TS)
                                    .and_then(|x| x.as_u64())
                                    .or_else(|| {
                                        l.get(ITEM_TS)
                                            .and_then(|m| m.get(field))
                                            .and_then(|m| m.get(&k))
                                            .and_then(|x| x.as_u64())
                                    })
                                    .unwrap_or(local_mtime)
                            } else {
                                remote_mtime
                            };
                            // 删除之后这一项没再被改过，才算真删除
                            !(t.at >= item_time)
                        }
                        None => true,
                    }
                });
            }
        }
    }
    (merged, c, vec![])
}

fn save_merge_conflicts(root: &Path, file: &str, details: &[Value]) {
    if details.is_empty() {
        return;
    }
    let dir = sync_dir(root).join("conflicts");
    let _ = fs::create_dir_all(&dir);
    let name = format!(
        "{}-{}.json",
        fmt_time(now_secs()).replace([':', ' '], "-"),
        file.replace('/', "_")
    );
    let _ = fs::write(
        dir.join(name),
        serde_json::to_string_pretty(&json!({"file": file, "details": details}))
            .unwrap_or_default(),
    );
}

fn plan(remote: &Manifest, local: &Manifest, sync_photos: bool) -> Vec<Action> {
    let lm: BTreeMap<&str, &Entry> = local
        .entries
        .iter()
        .map(|e| (e.path.as_str(), e))
        .collect();
    let mut out = Vec::new();
    for r in &remote.entries {
        if !sync_photos && is_photo_path(&r.path) {
            continue;
        }
        match lm.get(r.path.as_str()) {
            None => {
                if r.deleted_at > 0 {
                    // 双方都没有文件，只需要把墓碑落到本机，防止将来复活。
                    out.push(Action::Delete(r.clone()));
                } else {
                    out.push(Action::Pull(r.clone()));
                }
            }
            Some(l) => {
                if r.deleted_at > 0 {
                    if l.deleted_at > 0 {
                        continue;
                    }
                    if r.deleted_at > l.mtime {
                        out.push(Action::Delete(r.clone()));
                    }
                } else if l.deleted_at > 0 {
                    // 本地删过；对方文件比删除时间新，说明对方后来又建了同名文件。
                    if r.mtime > l.deleted_at {
                        out.push(Action::Pull(r.clone()));
                    }
                } else if l.hash != r.hash {
                    if is_merge_file(&r.path) {
                        // 两边都改过同一个记录文件：按楼栋/单位/字段合并，
                        // 不能因为文件时间谁新就整份覆盖掉另一边的修改。
                        out.push(Action::Merge(r.clone()));
                    } else if r.mtime > l.mtime {
                        out.push(Action::Conflict(r.clone()));
                    }
                    // 本地较新且不支持条目合并：等对方来拉，不覆盖本机
                }
            }
        }
    }
    out
}

fn safe_rel(p: &str) -> Option<PathBuf> {
    let norm = p.replace('\\', "/");
    let path = Path::new(&norm);
    if path.is_absolute() {
        return None;
    }
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::Normal(s) => out.push(s),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    let tmp = path.with_file_name(format!(
        ".sync-tmp-{}-{}",
        std::process::id(),
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
    ));
    fs::write(&tmp, bytes).map_err(|e| format!("写入失败：{e}"))?;
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&tmp, path).map_err(|e| format!("替换失败：{e}"))
}

fn backup_conflict(root: &Path, rel: &str) -> Option<String> {
    let src = data_dir(root).join(safe_rel(rel)?);
    if !src.is_file() {
        return None;
    }
    let dir = sync_dir(root).join("conflicts");
    let _ = fs::create_dir_all(&dir);
    let name = format!(
        "{}-{}",
        fmt_time(now_secs()).replace([':', ' '], "-"),
        rel.replace('/', "_")
    );
    fs::copy(&src, dir.join(&name)).ok()?;
    Some(name)
}

fn remove_thumbs_for(root: &Path, rel: &str) {
    // 照片被覆盖/删除后，缩略图缓存必须一起失效，否则界面还显示旧图。
    let p = data_dir(root).join(rel);
    if let Some(parent) = p.parent() {
        let _ = fs::remove_dir_all(parent.join(".thumbs"));
    }
}

fn describe_path(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        ["projects", f] => format!("项目基础信息「{}」", f.trim_end_matches(".json")),
        ["records", name, f] => format!("{} 的 {} 月实测记录", name, f.trim_end_matches(".json")),
        ["photos", name, month, building, f] => format!(
            "{} {} {} 的现场照片 {}",
            name,
            month,
            building,
            f
        ),
        ["tenant_base", f] => format!("承租单位基础信息「{}」", f.trim_end_matches(".json")),
        ["tenant_records", name, f] => {
            format!("{} 的 {} 月承租检查记录", name, f.trim_end_matches(".json"))
        }
        ["tenant_photos", name, month, tenant, f] => format!(
            "{} {} {} 的问题照片 {}",
            name,
            month,
            tenant,
            f
        ),
        ["ledger", f] => format!("隐患台账「{}」", f.trim_end_matches(".json")),
        _ => path.to_string(),
    }
}

// ---------- HTTP 客户端 ----------

fn split_peer(peer: &str, default_port: u16) -> Result<(String, u16), String> {
    let peer = peer
        .trim()
        .trim_start_matches("http://")
        .trim_start_matches("https://")
        .trim_end_matches('/');
    if peer.is_empty() {
        return Err("还没有填写对端地址".into());
    }
    // 支持 host:port；IPv6 暂不支持（Tailscale 用 IPv4 或域名）。
    if let Some((host, port)) = peer.rsplit_once(':') {
        if !host.is_empty() && !host.contains(':') {
            if let Ok(p) = port.parse::<u16>() {
                return Ok((host.to_string(), p));
            }
        }
    }
    Ok((peer.to_string(), default_port))
}

fn http_get(
    host: &str,
    port: u16,
    path: &str,
    key: &str,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), String> {
    let addr = format!("{host}:{port}");
    let sock = addr
        .to_socket_addrs()
        .map_err(|e| format!("无法解析对端地址：{e}"))?
        .find(|a| a.is_ipv4())
        .ok_or_else(|| "对端地址没有可用的 IPv4".to_string())?;
    let mut stream =
        TcpStream::connect_timeout(&sock, Duration::from_secs(6))
            .map_err(|e| format!("连接对端失败：{e}（检查地址、端口和防火墙）"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nX-Sync-Key: {key}\r\nConnection: close\r\n\r\n"
    );
    use std::io::Write;
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("发送请求失败：{e}"))?;

    let mut buf = Vec::with_capacity(8192);
    let mut tmp = [0u8; 16384];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream
            .read(&mut tmp)
            .map_err(|e| format!("读取响应失败：{e}"))?;
        if n == 0 {
            return Err("对端提前关闭连接".into());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 64 * 1024 {
            return Err("响应头过大".into());
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let len: u64 = head
        .lines()
        .find_map(|l| {
            let low = l.to_ascii_lowercase();
            low.strip_prefix("content-length:")
                .and_then(|v| v.trim().parse().ok())
        })
        .unwrap_or(0);
    if len > MAX_FILE_BYTES {
        return Err("对端文件过大".into());
    }
    let mut body = buf[header_end..].to_vec();
    while (body.len() as u64) < len {
        let n = stream
            .read(&mut tmp)
            .map_err(|e| format!("读取数据失败：{e}"))?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    Ok((status, body))
}

fn get_file(
    cfg: &Config,
    peer: &str,
    path: &str,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let (host, port) = split_peer(peer, cfg.port)?;
    let encoded = url_encode(path);
    let (status, body) = http_get(
        &host,
        port,
        &format!("/sync2/file?path={encoded}"),
        &cfg.key,
        timeout,
    )?;
    if status != 200 {
        return Err(format!(
            "对端返回 {status}：{}",
            String::from_utf8_lossy(&body).chars().take(120).collect::<String>()
        ));
    }
    Ok(body)
}

/// 预留的 POST JSON 客户端。配对当前走 GET 参数（更稳），这里保留给
/// 后续需要传大 body 的接口。
#[allow(dead_code)]
fn http_post_json(
    host: &str,
    port: u16,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> Result<(u16, Vec<u8>), String> {
    let addr = format!("{host}:{port}");
    let sock = addr
        .to_socket_addrs()
        .map_err(|e| format!("无法解析地址：{e}"))?
        .find(|a| a.is_ipv4())
        .ok_or_else(|| "地址没有可用的 IPv4".to_string())?;
    let mut stream = TcpStream::connect_timeout(&sock, Duration::from_secs(6))
        .map_err(|e| format!("连接失败：{e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    use std::io::Write;
    stream
        .write_all(head.as_bytes())
        .map_err(|e| format!("发送请求失败：{e}"))?;
    stream
        .write_all(body)
        .map_err(|e| format!("发送数据失败：{e}"))?;
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 16384];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream
            .read(&mut tmp)
            .map_err(|e| format!("读取响应失败：{e}"))?;
        if n == 0 {
            return Err("对方提前关闭连接".into());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 64 * 1024 {
            return Err("响应头过大".into());
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let len: u64 = head
        .lines()
        .find_map(|l| {
            let low = l.to_ascii_lowercase();
            low.strip_prefix("content-length:")
                .and_then(|v| v.trim().parse().ok())
        })
        .unwrap_or(0);
    let mut resp = buf[header_end..].to_vec();
    while (resp.len() as u64) < len {
        let n = stream
            .read(&mut tmp)
            .map_err(|e| format!("读取数据失败：{e}"))?;
        if n == 0 {
            break;
        }
        resp.extend_from_slice(&tmp[..n]);
    }
    Ok((status, resp))
}

fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

// ---------- 同步状态 ----------

/// 每台对端各自的状态。三台以上时，一台离线不影响其它台的显示。
#[derive(Clone, Default)]
struct PeerStat {
    addr: String,
    name: String,
    online: bool,
    last_sync: u64,
    last_error: String,
    pulled: usize,
    deleted: usize,
    conflicts: usize,
}

#[derive(Clone, Default)]
struct Status {
    running: bool,
    peer_online: bool,
    last_sync: u64,
    /// 上次「尝试」同步的时间。失败时 last_sync 不会更新，
    /// 用它做节流，否则从未成功过时会每 2 秒重试一次。
    last_attempt: u64,
    last_result: String,
    last_error: String,
    phase: String,
    total: usize,
    done: usize,
    pulled: usize,
    deleted: usize,
    conflicts: usize,
    /// 按对端分开的明细（自动发现配对后逐台显示）。
    peers: Vec<PeerStat>,
}

fn status_slot() -> &'static Mutex<Status> {
    static S: OnceLock<Mutex<Status>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Status::default()))
}

fn with_status<F: FnOnce(&mut Status)>(f: F) {
    let mut s = status_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    f(&mut s);
}

pub fn status_json(root: &Path) -> Value {
    let cfg = load_config(root);
    let m = machine(root);
    let s = status_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let peers: Vec<Value> = s
        .peers
        .iter()
        .map(|p| {
            json!({
                "addr": p.addr,
                "name": p.name,
                "online": p.online,
                "last_sync": p.last_sync,
                "last_sync_text": if p.last_sync == 0 { "尚未同步".to_string() } else { fmt_time(p.last_sync) },
                "last_error": p.last_error,
                "pulled": p.pulled,
                "deleted": p.deleted,
                "conflicts": p.conflicts,
            })
        })
        .collect();
    json!({
        "enabled": cfg.enabled,
        "port": cfg.port,
        "peer": cfg.peers.first().cloned().unwrap_or_else(|| cfg.peer.clone()),
        "peer_list": peer_list(&cfg),
        "peers": peers,
        "peer_count": peer_list(&cfg).len(),
        "online_count": s.peers.iter().filter(|p| p.online).count(),
        "auto_discover": cfg.auto_discover,
        "sync_photos": cfg.sync_photos,
        "machine": m.id,
        "name": m.name,
        "local_ips": local_ips(),
        "running": s.running,
        "peer_online": s.peer_online,
        "last_sync": s.last_sync,
        "last_sync_text": if s.last_sync == 0 { "尚未同步".to_string() } else { fmt_time(s.last_sync) },
        "last_result": s.last_result,
        "last_error": s.last_error,
        "phase": s.phase,
        "total": s.total,
        "done": s.done,
        "pulled": s.pulled,
        "deleted": s.deleted,
        "conflicts": s.conflicts,
    })
}

fn local_ips() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(s) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if s.connect("8.8.8.8:80").is_ok() {
            if let Ok(a) = s.local_addr() {
                let ip = a.ip().to_string();
                if !out.contains(&ip) {
                    out.push(ip);
                }
            }
        }
    }
    out
}

// ---------- 同步执行 ----------

pub fn test_peer(root: &Path, peer_override: Option<&str>, key_override: Option<&str>) -> Value {
    let mut cfg = load_config(root);
    let peer = match peer_override {
        Some(p) if !p.trim().is_empty() => p.trim().to_string(),
        _ => peer_list(&cfg).into_iter().next().unwrap_or_default(),
    };
    if peer.is_empty() {
        return json!({"ok": false, "error": "还没有可连接的电脑，请先开启异地同步"});
    }
    if let Some(k) = key_override {
        cfg.key = k.to_string();
    }
    match split_peer(&peer, cfg.port) {
        Ok((host, port)) => {
            match http_get(&host, port, "/sync2/ping", &cfg.key, Duration::from_secs(8)) {
                Ok((200, body)) => match serde_json::from_slice::<Value>(&body) {
                    Ok(v) => json!({"ok": true, "data": v}),
                    Err(_) => json!({"ok": false, "error": "对端返回的不是同步数据，端口可能填错了"}),
                },
                Ok((code, body)) => json!({
                    "ok": false,
                    "error": if code == 401 { "密钥不正确".to_string() } else { format!("对端返回 {code}：{}", String::from_utf8_lossy(&body).chars().take(100).collect::<String>()) }
                }),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        Err(e) => json!({"ok": false, "error": e}),
    }
}

static KICK: AtomicBool = AtomicBool::new(false);

/// 保存/删除后调用，让后台尽快跑一次，而不是等下一个轮询周期。
pub fn kick() {
    KICK.store(true, Ordering::Relaxed);
}

/// 对一台对端跑一次同步。多台时由 run_once 逐个调用，单台失败不影响其它台。
fn run_peer(st: &AppState, cfg: &Config, peer: &str) -> Result<Value, String> {
    let root = st.root.as_path();
    let (host, port) = split_peer(peer, cfg.port)?;
    let me = machine(root);

    with_status(|s| {
        s.phase = "连接对端".into();
        s.total = 0;
        s.done = 0;
        s.pulled = 0;
        s.deleted = 0;
        s.conflicts = 0;
    });

    let result = (|| -> Result<Value, String> {
        let (status, body) = http_get(
            &host,
            port,
            "/sync2/manifest",
            &cfg.key,
            Duration::from_secs(120),
        )?;
        if status == 401 {
            return Err("密钥不正确，请确认两台电脑填的是同一个同步密钥".into());
        }
        if status != 200 {
            return Err(format!("对端返回 {status}"));
        }
        let remote: Manifest =
            serde_json::from_slice(&body).map_err(|e| format!("对端清单格式不正确：{e}"))?;
        if remote.machine == me.id {
            return Err("对端地址填成了本机，请填写另一台电脑的地址".into());
        }

        // 不在整个同步过程持写锁：首次同步几百兆照片可能要几十分钟，
        // 一直锁着会让用户点保存一直转圈。只在真正写/删单个文件时短暂加锁。
        let local = build_manifest(root, cfg.sync_photos);
        let mut idx = load_index(root);
        let actions = plan(&remote, &local, cfg.sync_photos);
        with_status(|s| {
            s.total = actions.len();
            s.phase = if actions.is_empty() {
                "已是最新".to_string()
            } else {
                "正在同步".to_string()
            };
        });

        let mut pulled = 0usize;
        let mut deleted = 0usize;
        let mut conflicts = 0usize;
        // 墓碑/索引都先在内存里改，循环结束各写一次盘：
        // 首次全量同步可能有 2000 多个文件，逐个重写大 JSON 会把同步拖到不可用。
        let mut pending_tombs: Vec<(String, Tomb)> = Vec::new();
        for (i, action) in actions.iter().enumerate() {
            match action {
                Action::Delete(r) => {
                    let rel = match safe_rel(&r.path) {
                        Some(p) => p,
                        None => continue,
                    };
                    let target = data_dir(root).join(&rel);
                    {
                        let _g = st.lock_writes();
                        if target.is_file() {
                            let _ = fs::remove_file(&target);
                            remove_thumbs_for(root, &r.path);
                        }
                    }
                    pending_tombs.push((
                        r.path.clone(),
                        Tomb {
                            at: r.deleted_at,
                            by: remote.machine.clone(),
                            note: "对方已删除".to_string(),
                        },
                    ));
                    deleted += 1;
                    add_history(
                        root,
                        "删除",
                        &r.path,
                        &format!("对方删除：{}", describe_path(&r.path)),
                    );
                    crate::api::log_op(
                        st,
                        &format!("自动同步收到删除：{}", describe_path(&r.path)),
                    );
                }
                Action::Merge(entry) => {
                    let rel = match safe_rel(&entry.path) {
                        Some(p) => p,
                        None => continue,
                    };
                    let local_path = data_dir(root).join(&rel);
                    with_status(|s| s.phase = format!("合并 {}", describe_path(&entry.path)));
                    let bytes = match get_file(cfg, peer, &entry.path, Duration::from_secs(300)) {
                        Ok(b) => b,
                        Err(e) => {
                            add_history(root, "失败", &entry.path, &format!("下载失败：{e}"));
                            continue;
                        }
                    };
                    let local_bytes = fs::read(&local_path).unwrap_or_default();
                    let local_mtime = fs::metadata(&local_path)
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let lv = serde_json::from_slice::<Value>(&local_bytes).ok();
                    let rv = serde_json::from_slice::<Value>(&bytes).ok();
                    let mut tombs = load_item_tombs(root);
                    // 对端的条目删除墓碑也要落到本机，并按它删掉本地还留着的条目。
                    if !remote.item_tombs.is_empty() {
                        let mut merged_tombs = tombs.clone();
                        for (k, v) in &remote.item_tombs {
                            merged_tombs.insert(k.clone(), v.clone());
                        }
                        save_item_tombs(root, &merged_tombs);
                        tombs = merged_tombs;
                    }
                    let _g = st.lock_writes();
                    if let (Some(lv), Some(rv)) = (lv, rv) {
                        let remote_newer = entry.mtime >= local_mtime;
                        let (merged, c, details) = if is_map_file(&entry.path) {
                            merge_map_file(
                                &entry.path,
                                &lv,
                                &rv,
                                remote_newer,
                                &tombs,
                                local_mtime,
                                entry.mtime,
                            )
                        } else {
                            merge_doc_file(
                                &entry.path,
                                &lv,
                                &rv,
                                remote_newer,
                                &tombs,
                                local_mtime,
                                entry.mtime,
                            )
                        };
                        if !details.is_empty() {
                            save_merge_conflicts(root, &entry.path, &details);
                        }
                        let merged_bytes = serde_json::to_vec(&merged).unwrap_or_default();
                        if merged_bytes != local_bytes {
                            if let Err(e) = write_atomic(&local_path, &merged_bytes) {
                                add_history(
                                    root,
                                    "失败",
                                    &entry.path,
                                    &format!("写入合并结果失败：{e}"),
                                );
                                continue;
                            }
                            let size = merged_bytes.len() as u64;
                            let mtime = fs::metadata(&local_path)
                                .ok()
                                .and_then(|m| m.modified().ok())
                                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                .map(|d| d.as_secs())
                                .unwrap_or(local_mtime);
                            let hash = fingerprint(&local_path, size, mtime);
                            idx.insert(
                                entry.path.clone(),
                                CacheEntry { size, mtime, hash },
                            );
                            pulled += 1;
                        }
                        if c > 0 {
                            conflicts += c;
                            add_history(
                                root,
                                "合并",
                                &entry.path,
                                &format!(
                                    "两边都改过，已按条目自动合并；{c} 处同一项两边不同，已保留双方内容"
                                ),
                            );
                        } else {
                            add_history(
                                root,
                                "合并",
                                &entry.path,
                                "两边都改过，已按条目自动合并（不同楼栋/单位互不覆盖）",
                            );
                        }
                    } else if entry.mtime > local_mtime {
                        // 老数据/损坏文件无法解析：退回整文件，保留旧副本。
                        if let Some(name) = backup_conflict(root, &entry.path) {
                            add_history(
                                root,
                                "冲突",
                                &entry.path,
                                &format!("文件无法解析，保留旧副本 {name}，采用对方较新版本"),
                            );
                            conflicts += 1;
                        }
                        if write_atomic(&local_path, &bytes).is_ok() {
                            pulled += 1;
                        }
                    }
                }
                Action::Pull(entry) | Action::Conflict(entry) => {
                    let is_conflict = matches!(action, Action::Conflict(_));
                    let rel = match safe_rel(&entry.path) {
                        Some(p) => p,
                        None => continue,
                    };
                    with_status(|s| s.phase = format!("下载 {}", describe_path(&entry.path)));
                    let bytes = match get_file(cfg, peer, &entry.path, Duration::from_secs(300)) {
                        Ok(b) => b,
                        Err(e) => {
                            add_history(root, "失败", &entry.path, &format!("下载失败：{e}"));
                            continue;
                        }
                    };
                    let _g = st.lock_writes();
                    if is_conflict {
                        if let Some(name) = backup_conflict(root, &entry.path) {
                            add_history(
                                root,
                                "冲突",
                                &entry.path,
                                &format!("两边都改过，保留旧副本 {name}，采用对方较新版本"),
                            );
                            conflicts += 1;
                        }
                    }
                    if let Err(e) = write_atomic(&data_dir(root).join(&rel), &bytes) {
                        add_history(root, "失败", &entry.path, &format!("写入失败：{e}"));
                        continue;
                    }
                    remove_thumbs_for(root, &entry.path);
                    // 更新指纹缓存，避免下一次又当成“本地缺失”补墓碑
                    let mtime = fs::metadata(data_dir(root).join(&rel))
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(entry.mtime);
                    idx.insert(
                        entry.path.clone(),
                        CacheEntry {
                            size: bytes.len() as u64,
                            mtime,
                            hash: entry.hash.clone(),
                        },
                    );
                    pulled += 1;
                }
            }
            with_status(|s| s.done = i + 1);
        }
        if !pending_tombs.is_empty() {
            let mut tombs = load_tombs(root);
            for (path, t) in pending_tombs {
                tombs.insert(path, t);
            }
            save_tombs(root, &tombs);
        }
        if pulled > 0 {
            save_index(root, &idx);
        }

        let summary = format!(
            "拉取 {pulled} 项，删除 {deleted} 项{}",
            if conflicts > 0 {
                format!("，冲突 {conflicts} 项")
            } else {
                String::new()
            }
        );
        if pulled > 0 {
            add_history(
                root,
                "更新",
                "",
                &format!("同步更新 {pulled} 项{}", if deleted > 0 { format!("，删除 {deleted} 项") } else { String::new() }),
            );
        }
        if pulled + deleted + conflicts > 0 {
            crate::api::log_op(st, &format!("自动同步完成：{summary}"));
        }
        let now = now_secs();
        let peer_name = remote.name.clone();
        with_peer_stat(peer, |p| {
            p.name = peer_name;
            p.online = true;
            p.last_sync = now;
            p.last_error.clear();
            p.pulled = pulled;
            p.deleted = deleted;
            p.conflicts = conflicts;
        });
        with_status(|s| {
            s.peer_online = true;
            s.last_sync = now;
            s.last_result = summary.clone();
            s.last_error.clear();
            s.phase = "完成".into();
            s.pulled = pulled;
            s.deleted = deleted;
            s.conflicts = conflicts;
        });
        Ok(json!({
            "pulled": pulled,
            "deleted": deleted,
            "conflicts": conflicts,
            "summary": summary,
            "peer": remote.name,
        }))
    })();

    if let Err(e) = &result {
        let msg = e.clone();
        // 对端离线时每 20 秒重试一次；错误没变化就不重复写日志，
        // 否则一晚上能刷出几千条“连接失败”，把真正的操作记录埋掉。
        let changed = {
            let s = status_slot()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            s.last_error != msg
        };
        with_peer_stat(peer, |p| {
            p.online = !msg.contains("连接对端失败");
            p.last_error = msg.clone();
        });
        with_status(|s| {
            s.peer_online = !msg.contains("连接对端失败");
            s.last_error = msg.clone();
            s.phase = "失败".into();
        });
        if changed {
            crate::api::log_warn(st, &format!("自动同步失败：{msg}"));
        }
    }
    result
}

fn with_peer_stat(addr: &str, f: impl FnOnce(&mut PeerStat)) {
    with_status(|s| {
        if let Some(p) = s.peers.iter_mut().find(|p| p.addr == addr) {
            f(p);
            return;
        }
        let mut p = PeerStat {
            addr: addr.to_string(),
            ..Default::default()
        };
        f(&mut p);
        s.peers.push(p);
    });
}

/// 汇总：逐台同步。任一台在线就算成功，避免一台离线把整体状态变成失败。
pub fn run_once(st: &AppState) -> Result<Value, String> {
    let cfg = load_config(&st.root);
    let peers = peer_list(&cfg);
    if peers.is_empty() {
        return Err("还没有可同步的电脑，请先在两台电脑上开启异地同步".into());
    }
    with_status(|s| {
        s.running = true;
        s.last_attempt = now_secs();
        s.phase = "连接对端".into();
    });
    let mut ok = 0usize;
    let mut errs: Vec<String> = Vec::new();
    for peer in &peers {
        match run_peer(st, &cfg, peer) {
            Ok(_) => ok += 1,
            Err(e) => errs.push(format!("{peer}：{e}")),
        }
    }
    // 已经从对端列表里移除的旧状态一并清掉，界面不会留着“幽灵设备”。
    with_status(|s| {
        s.peers.retain(|p| peers.iter().any(|x| x == &p.addr));
        s.running = false;
        s.peer_online = ok > 0;
        if ok == 0 {
            s.last_error = errs.join("；");
            s.phase = "失败".into();
        }
    });
    if ok == 0 {
        return Err(errs.join("；"));
    }
    Ok(json!({"ok": ok, "total": peers.len(), "errors": errs}))
}

// ---------- 自动发现与配对 ----------

/// 探测某个地址是不是本软件（只读 hello，不带密钥）。
fn probe_app(host: &str, port: u16) -> Option<Value> {
    match http_get(host, port, "/sync2/hello", "", Duration::from_secs(4)) {
        Ok((200, body)) => serde_json::from_slice::<Value>(&body)
            .ok()
            .filter(|v| v.get("app").and_then(|x| x.as_str()) == Some("itm-workben")),
        _ => None,
    }
}

/// 与一台新设备交换密钥。双方各自记下对方密钥，之后互相信任，不用手填。
fn pair_with(root: &Path, host: &str, port: u16) -> Result<(), String> {
    let cfg = load_config(root);
    let m = machine(root);
    let query = format!(
        "/sync2/pair?key={}&name={}&machine={}&port={}",
        url_encode(&cfg.key),
        url_encode(&m.name),
        url_encode(&m.id),
        cfg.port
    );
    let (status, resp) = http_get(host, port, &query, "", Duration::from_secs(8))?;
    if status != 200 {
        return Err(format!("对方拒绝配对（{status}）"));
    }
    let v: Value = serde_json::from_slice(&resp).unwrap_or(json!({}));
    let their_key = v
        .get("key")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if their_key.chars().count() < 6 {
        return Err("对方没有返回密钥".into());
    }
    let mut cfg = load_config(root);
    let addr = format!("{host}:{port}");
    if !cfg.peers.iter().any(|p| p == &addr) {
        if cfg.peers.len() >= 32 {
            cfg.peers.remove(0);
        }
        cfg.peers.push(addr);
    }
    if !cfg.trusted.iter().any(|k| constant_eq(k, &their_key)) {
        if cfg.trusted.len() >= 32 {
            cfg.trusted.remove(0);
        }
        cfg.trusted.push(their_key);
    }
    cfg.enabled = true;
    save_config(root, &cfg)
}

/// 在同 Tailscale 网络里找运行本软件的设备，自动配对并开始同步。
pub fn discover(st: &AppState) -> Value {
    let root = st.root.as_path();
    let cfg = load_config(root);
    if !cfg.auto_discover {
        return json!({"ok": true, "found": 0, "scanned": 0, "note": "自动发现已关闭"});
    }
    let ips = crate::net::tailscale_peer_ips();
    let me = machine(root);
    let mut names: Vec<String> = Vec::new();
    for ip in &ips {
        let already = {
            let c = load_config(root);
            c.peers.iter().any(|p| {
                p == ip
                    || p.strip_prefix(ip.as_str())
                        .map(|rest| rest.starts_with(':'))
                        .unwrap_or(false)
            })
        };
        if already {
            // 密钥被「重新生成」过时，对方已经不认我们了。这里主动探一下：
            // 能连上但返回 401，就自动重新交换一次密钥，用户不用管。
            if let Ok((code, _)) =
                http_get(ip, cfg.port, "/sync2/ping", &cfg.key, Duration::from_secs(3))
            {
                if code == 401 && pair_with(root, ip, cfg.port).is_ok() {
                    crate::api::log_op(st, &format!("自动同步：{ip} 密钥已更新，重新配对成功"));
                    names.push(ip.clone());
                }
            }
            continue;
        }
        let Some(hello) = probe_app(ip, cfg.port) else {
            continue;
        };
        if hello.get("machine").and_then(|x| x.as_str()) == Some(me.id.as_str()) {
            continue;
        }
        let name = hello
            .get("name")
            .and_then(|x| x.as_str())
            .unwrap_or("另一台电脑")
            .to_string();
        match pair_with(root, ip, cfg.port) {
            Ok(()) => {
                crate::api::log_op(
                    st,
                    &format!("自动同步：发现「{name}」（{ip}），已自动配对"),
                );
                names.push(name);
            }
            Err(e) => crate::api::log_warn(
                st,
                &format!("自动同步：与 {ip} 配对失败：{e}"),
            ),
        }
    }
    if !names.is_empty() {
        kick();
    }
    json!({"ok": true, "found": names.len(), "names": names, "scanned": ips.len()})
}

// ---------- 常驻服务 ----------

fn constant_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.as_bytes().iter().zip(b.as_bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn sync_key_header(req: &tiny_http::Request) -> Option<String> {
    req.headers()
        .iter()
        .find(|h| h.field.equiv("X-Sync-Key"))
        .map(|h| h.value.as_str().to_string())
}

fn respond_json(req: tiny_http::Request, code: u16, v: Value) {
    let body = serde_json::to_string(&v).unwrap_or_else(|_| "{}".to_string());
    let mut resp = tiny_http::Response::from_string(body);
    resp = resp.with_status_code(tiny_http::StatusCode(code));
    let _ = req.respond(resp);
}

/// 只接受局域网 / Tailscale 网段来的自动配对，公网 IP 一律拒绝。
fn is_private_ip(ip: &std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            // 100.64.0.0/10 是 Tailscale 使用的运营商级 NAT 网段。
            v4.is_private() || v4.is_loopback() || (o[0] == 100 && (64..=127).contains(&o[1]))
        }
        std::net::IpAddr::V6(v6) => v6.is_loopback(),
    }
}

fn serve(st: Arc<AppState>, port: u16) {
    let server = match tiny_http::Server::http(("0.0.0.0", port)) {
        Ok(s) => s,
        Err(e) => {
            crate::api::log_warn(
                &st,
                &format!("自动同步端口 {port} 启动失败：{e}（端口可能被占用）"),
            );
            return;
        }
    };
    crate::api::log(&st, &format!("自动同步服务已监听 0.0.0.0:{port}"));
    for mut req in server.incoming_requests() {
        let url = req.url().to_string();
        let (path, query) = match url.split_once('?') {
            Some((p, q)) => (p, q),
            None => (url.as_str(), ""),
        };
        if !path.starts_with("/sync2/") {
            respond_json(req, 404, json!({"ok": false, "error": "not found"}));
            continue;
        }

        // 自动配对：这两条必须放在密钥校验之前。
        // hello 只回显“我是本软件”，pair 只接受私有网段来的密钥交换，
        // 同一 Tailscale 账号本身就是信任边界，所以配对后两台不用再手填密钥。
        if path == "/sync2/hello" {
            let m = machine(&st.root);
            respond_json(
                req,
                200,
                json!({
                    "ok": true,
                    "app": "itm-workben",
                    "name": m.name,
                    "machine": m.id,
                    "version": env!("CARGO_PKG_VERSION"),
                    "port": load_config(&st.root).port,
                }),
            );
            continue;
        }
        if path == "/sync2/pair" {
            let Some(remote) = req.remote_addr().copied() else {
                respond_json(req, 400, json!({"ok": false, "error": "无法识别来源地址"}));
                continue;
            };
            if !is_private_ip(&remote.ip()) {
                respond_json(
                    req,
                    403,
                    json!({"ok": false, "error": "只接受局域网或 Tailscale 内的配对"}),
                );
                continue;
            }
            let mut buf = Vec::new();
            let _ = req.as_reader().read_to_end(&mut buf);
            let body: Value = serde_json::from_slice(&buf).unwrap_or(json!({}));
            // 正常走 POST JSON；兼容 GET 查询参数，方便排障和老版本调用。
            let key = body
                .get("key")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| query_param(query, "key"))
                .unwrap_or_default()
                .trim()
                .to_string();
            if key.chars().count() < 6 || key.chars().count() > 64 {
                respond_json(req, 400, json!({"ok": false, "error": "密钥长度不正确"}));
                continue;
            }
            let mut cfg = load_config(&st.root);
            // 用对端地址的“源 IP + 本机端口”登记。对方端口与本机不同时，
            // 对方会在自己的 pair 请求里带上它自己的端口。
            let peer_port = body
                .get("port")
                .and_then(|v| v.as_u64())
                .or_else(|| query_param(query, "port").and_then(|p| p.parse().ok()))
                .filter(|p| (1024..=65535).contains(p))
                .unwrap_or(cfg.port as u64) as u16;
            let addr = format!("{}:{}", remote.ip(), peer_port);
            if !cfg.peers.iter().any(|p| p == &addr) {
                if cfg.peers.len() >= 32 {
                    cfg.peers.remove(0);
                }
                cfg.peers.push(addr.clone());
            }
            if !cfg.trusted.iter().any(|k| constant_eq(k, &key)) {
                if cfg.trusted.len() >= 32 {
                    cfg.trusted.remove(0);
                }
                cfg.trusted.push(key);
            }
            cfg.enabled = true;
            if let Err(e) = save_config(&st.root, &cfg) {
                respond_json(req, 500, json!({"ok": false, "error": e}));
                continue;
            }
            let peer_name = body
                .get("name")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| query_param(query, "name"))
                .unwrap_or_else(|| "另一台电脑".to_string());
            crate::api::log_op(
                &st,
                &format!("自动同步：已与「{peer_name}」（{addr}）自动配对"),
            );
            kick();
            let m = machine(&st.root);
            respond_json(
                req,
                200,
                json!({
                    "ok": true,
                    "key": cfg.key,
                    "name": m.name,
                    "machine": m.id,
                    "port": cfg.port,
                }),
            );
            continue;
        }

        let cfg = load_config(&st.root);
        let key = sync_key_header(&req)
            .or_else(|| query_param(query, "key"))
            .unwrap_or_default();
        let authed = constant_eq(&key, &cfg.key)
            || cfg.trusted.iter().any(|k| constant_eq(k, &key));
        if !authed {
            respond_json(req, 401, json!({"ok": false, "error": "密钥不正确"}));
            continue;
        }
        match path {
            "/sync2/ping" => {
                let m = machine(&st.root);
                respond_json(
                    req,
                    200,
                    json!({
                        "ok": true,
                        "app": "itm-workben",
                        "name": m.name,
                        "machine": m.id,
                        "version": env!("CARGO_PKG_VERSION"),
                    }),
                );
            }
            "/sync2/manifest" => {
                let manifest = build_manifest(&st.root, cfg.sync_photos);
                respond_json(req, 200, json!(manifest));
            }
            "/sync2/file" => {
                let rel = query_param(query, "path").unwrap_or_default();
                let Some(safe) = safe_rel(&rel) else {
                    respond_json(req, 400, json!({"ok": false, "error": "路径不合法"}));
                    continue;
                };
                let p = data_dir(&st.root).join(safe);
                if !p.is_file() {
                    respond_json(req, 404, json!({"ok": false, "error": "文件不存在"}));
                    continue;
                }
                match fs::File::open(&p) {
                    Ok(f) => {
                        let mut resp = tiny_http::Response::from_file(f);
                        let _ = resp.add_header(
                            tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/octet-stream"[..])
                                .unwrap(),
                        );
                        let _ = req.respond(resp);
                    }
                    Err(e) => respond_json(
                        req,
                        500,
                        json!({"ok": false, "error": format!("读取失败：{e}")}),
                    ),
                }
            }
            _ => respond_json(req, 404, json!({"ok": false, "error": "unknown"})),
        }
    }
}

fn query_param(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        if k == name {
            Some(url_decode(v))
        } else {
            None
        }
    })
}

/// 启动常驻服务 + 后台同步循环。
pub fn start(st: Arc<AppState>) {
    let cfg = load_config(&st.root);
    let port = cfg.port;
    let peers = peer_list(&cfg);
    crate::api::log(
        &st,
        &format!(
            "自动同步{}：端口 {port}，已配对 {} 台{}",
            if cfg.enabled { "已启用" } else { "未启用" },
            peers.len(),
            if peers.is_empty() {
                String::new()
            } else {
                format!("（{}）", peers.join("、"))
            }
        ),
    );
    {
        let st = st.clone();
        std::thread::spawn(move || serve(st, port));
    }
    std::thread::spawn(move || {
        let mut last_discover = 0u64;
        loop {
            let cfg = load_config(&st.root);
            let kicked = KICK.swap(false, Ordering::Relaxed);
            // 已开启自动同步时，主动在同账号里找运行本软件的设备；
            // 新电脑第一次登录后最迟一分钟就能被自动接进来。
            if cfg.enabled && cfg.auto_discover
                && (last_discover == 0 || now_secs().saturating_sub(last_discover) >= 60)
            {
                last_discover = now_secs();
                let _ = discover(&st);
            }
            let peers = peer_list(&cfg);
            if cfg.enabled && !peers.is_empty() {
                let due = {
                    let s = status_slot()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    // 对端在线时 20 秒一轮，保存后立即触发；对端离线时降到 60 秒，
                    // 避免一整天没人开机时每 20 秒无意义地连一次。
                    let interval = if s.peer_online { 20 } else { 60 };
                    s.last_attempt == 0
                        || now_secs().saturating_sub(s.last_attempt) >= interval
                };
                if kicked || due {
                    let _ = run_once(&st);
                }
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, hash: &str, mtime: u64, deleted: u64) -> Entry {
        Entry {
            path: path.into(),
            size: 1,
            mtime,
            hash: hash.into(),
            deleted_at: deleted,
        }
    }

    fn manifest(entries: Vec<Entry>) -> Manifest {
        Manifest {
            machine: "m".into(),
            name: "n".into(),
            version: "1".into(),
            entries,
            item_tombs: BTreeMap::new(),
        }
    }

    #[test]
    fn delete_remote_wins_over_older_local_file() {
        let remote = manifest(vec![entry("photos/p/2026-12/b/x.jpg", "", 0, 200)]);
        let local = manifest(vec![entry("photos/p/2026-12/b/x.jpg", "h", 100, 0)]);
        let actions = plan(&remote, &local, true);
        assert!(matches!(actions[0], Action::Delete(_)));
    }

    #[test]
    fn local_file_newer_than_remote_delete_is_kept() {
        let remote = manifest(vec![entry("photos/p/2026-12/b/x.jpg", "", 0, 100)]);
        let local = manifest(vec![entry("photos/p/2026-12/b/x.jpg", "h", 200, 0)]);
        assert!(plan(&remote, &local, true).is_empty());
    }

    #[test]
    fn newer_remote_record_file_is_merged_by_item() {
        let remote = manifest(vec![entry("records/p/2026-12.json", "b", 200, 0)]);
        let local = manifest(vec![entry("records/p/2026-12.json", "a", 100, 0)]);
        // 记录文件不能整份覆盖：即使对方较新，也要按楼栋/字段合并。
        assert!(matches!(plan(&remote, &local, true)[0], Action::Merge(_)));
    }

    #[test]
    fn older_remote_record_file_is_still_merged() {
        let remote = manifest(vec![entry("records/p/2026-12.json", "a", 100, 0)]);
        let local = manifest(vec![entry("records/p/2026-12.json", "b", 200, 0)]);
        // 对方文件较旧也可能有本机没有的楼栋，仍需合并后取并集。
        assert!(matches!(plan(&remote, &local, true)[0], Action::Merge(_)));
    }

    #[test]
    fn photos_can_be_excluded() {
        let remote = manifest(vec![entry("photos/p/2026-12/b/x.jpg", "a", 200, 0)]);
        let local = manifest(vec![]);
        assert!(plan(&remote, &local, false).is_empty());
    }

    #[test]
    fn path_traversal_is_rejected() {
        assert!(safe_rel("../x").is_none());
        assert!(safe_rel("C:/x").is_none());
        assert!(safe_rel("photos/../../x").is_none());
        assert!(safe_rel("photos/p/x.jpg").is_some());
    }

    #[test]
    fn merge_different_buildings_keeps_both() {
        let l = json!({"1号楼": {"日期": "2026-12-01", "系统": [], "照片": []}});
        let r = json!({"2号楼": {"日期": "2026-12-02", "系统": [], "照片": []}});
        let (m, c, _) = merge_map_file(
            "records/p/2026-12.json",
            &l,
            &r,
            true,
            &ItemTombs::new(),
            100,
            200,
        );
        assert!(m.get("1号楼").is_some());
        assert!(m.get("2号楼").is_some());
        assert_eq!(c, 0);
    }

    #[test]
    fn merge_same_building_different_fields() {
        let l = json!({"1号楼": {"日期": "2026-12-01", "处理情况": "已处理", "系统": []}});
        let r = json!({"1号楼": {"日期": "2026-12-03", "处理情况": "", "系统": []}});
        let (m, _, _) = merge_map_file(
            "records/p/2026-12.json",
            &l,
            &r,
            true,
            &ItemTombs::new(),
            100,
            200,
        );
        assert_eq!(m["1号楼"]["日期"], "2026-12-03");
        assert_eq!(m["1号楼"]["处理情况"], "已处理");
    }

    #[test]
    fn merge_same_field_keeps_both_texts() {
        let l = json!({"1号楼": {"处理情况": "已更换灭火器"}});
        let r = json!({"1号楼": {"处理情况": "已补装安全出口标识"}});
        let (m, c, _) = merge_map_file(
            "records/p/2026-12.json",
            &l,
            &r,
            true,
            &ItemTombs::new(),
            100,
            200,
        );
        let text = m["1号楼"]["处理情况"].as_str().unwrap();
        assert!(text.contains("灭火器"));
        assert!(text.contains("安全出口"));
        assert!(c > 0);
    }

    #[test]
    fn merge_abnormal_state_beats_normal() {
        let l = json!({"1号楼": {"系统": [{"名称": "消火栓系统", "异常": [], "状态": "正常"}]}});
        let r = json!({"1号楼": {"系统": [{"名称": "消火栓系统", "异常": [{"id": "a1", "描述": "漏水"}], "状态": "部分异常"}]}});
        let (m, _, _) = merge_map_file(
            "records/p/2026-12.json",
            &l,
            &r,
            true,
            &ItemTombs::new(),
            100,
            200,
        );
        assert_eq!(m["1号楼"]["系统"][0]["状态"], "部分异常");
        assert_eq!(
            m["1号楼"]["系统"][0]["异常"].as_array().unwrap().len(),
            1
        );
    }

    #[test]
    fn merge_tenant_deleted_item_does_not_come_back() {
        let file = "tenant_records/p/2026-12.json";
        let l = json!({});
        let r = json!({"平价超市": {"状态": "正常"}});
        let mut t = ItemTombs::new();
        t.insert(
            item_key(file, "平价超市"),
            ItemTomb {
                at: 300,
                by: "x".into(),
                note: String::new(),
            },
        );
        // 对方文件比删除时间旧：真删除，不能带回
        let (m, _, _) = merge_map_file(file, &l, &r, true, &t, 100, 200);
        assert!(m.get("平价超市").is_none());
        // 对方在删除之后又改过这一项：保留对方的修改
        let (m2, _, _) = merge_map_file(file, &l, &r, true, &t, 100, 400);
        assert!(m2.get("平价超市").is_some());
    }

    #[test]
    fn merge_tenant_problem_ids_stay_aligned() {
        let l = json!({"问题项": ["灭火器过期"], "问题项ID": ["idA"], "照片": []});
        let r = json!({"问题项": ["安全出口堵塞"], "问题项ID": ["idB"], "照片": []});
        let (m, _, _) = merge_map_file(
            "tenant_records/p/2026-12.json",
            &json!({"超市": l}),
            &json!({"超市": r}),
            true,
            &ItemTombs::new(),
            100,
            200,
        );
        let rec = &m["超市"];
        let ps = rec["问题项"].as_array().unwrap();
        let ids = rec["问题项ID"].as_array().unwrap();
        assert_eq!(ps.len(), 2);
        assert_eq!(ids.len(), 2);
        assert!(ids.iter().any(|x| x == "idA"));
        assert!(ids.iter().any(|x| x == "idB"));
    }

    #[test]
    fn merge_local_only_item_removed_by_remote_tomb() {
        // A 删了 2 号楼，B 只改了同文件的 1 号楼。B 的文件整体更新，
        // 但 2 号楼这一条自己的时间还是旧的，必须按条目墓碑删掉。
        let file = "records/p/2026-12.json";
        let l = json!({
            "1号楼": {"_同步时间": 100},
            "2号楼": {"_同步时间": 100},
        });
        let r = json!({"1号楼": {"_同步时间": 200}});
        let mut t = ItemTombs::new();
        t.insert(
            item_key(file, "2号楼"),
            ItemTomb {
                at: 300,
                by: "a".into(),
                note: String::new(),
            },
        );
        let (m, _, _) = merge_map_file(file, &l, &r, true, &t, 250, 200);
        assert!(m.get("1号楼").is_some());
        assert!(m.get("2号楼").is_none());
    }

    #[test]
    fn merge_ledger_fields_from_both_sides() {
        let file = "ledger/p.json";
        let l = json!({"版本": 1, "记录": [
            {"id": "a", "销号日期": "2026-12-01", "维修人员": "", "备注": ""}
        ]});
        let r = json!({"版本": 1, "记录": [
            {"id": "a", "销号日期": "", "维修人员": "张三", "备注": "已整改"},
            {"id": "b", "销号日期": ""}
        ]});
        let (m, _, _) = merge_doc_file(
            file,
            &l,
            &r,
            true,
            &ItemTombs::new(),
            100,
            200,
        );
        let rows = m["记录"].as_array().unwrap();
        let a = rows.iter().find(|x| x["id"] == "a").unwrap();
        assert_eq!(a["销号日期"], "2026-12-01");
        assert_eq!(a["维修人员"], "张三");
        assert_eq!(a["备注"], "已整改");
        assert!(rows.iter().any(|x| x["id"] == "b"));
    }

    #[test]
    fn merge_ledger_deleted_entry_does_not_come_back() {
        let file = "ledger/p.json";
        let l = json!({"记录": []});
        let r = json!({"记录": [{"id": "a", "_同步时间": 100}]});
        let mut t = ItemTombs::new();
        t.insert(
            item_key(file, "a"),
            ItemTomb {
                at: 300,
                by: "x".into(),
                note: String::new(),
            },
        );
        let (m, _, _) = merge_doc_file(file, &l, &r, true, &t, 250, 200);
        assert!(m["记录"].as_array().unwrap().is_empty());
    }
}
