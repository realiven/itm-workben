//! 每日消防巡检（按天）照片汇总与内容去重支撑。
//!
//! 物理布局（严格三层目录，与现有同步/备份/GC/缩略图完全兼容）：
//! - 本页直传照片：`data/photos/<项目ID>/<YYYY-MM>/daily-YYYY-MM-DD/`（目录名自带日期，自描述无映射表）。
//! - 当天实测/月检照片：直接读源记录对应的真实目录（`r.month` + `building_id` / `tenant_id`），
//!   绝不复制文件到每日目录；跨月补测（如记录在 06 月、补测日期在 07 月某日）也能精确定位真实目录。
//!
//! 去重口径：
//! - 汇总卡片按内容哈希（处理后 JPEG 字节的 SHA-256）合并：同一哈希在多处存在只显示一张卡并标齐来源。
//! - 上传本页时与「当天全部来源目录里的实际图片文件哈希」比对（不只看 `.photo-index.json`，
//!   索引缺失时按磁盘文件内容兜底，避免恢复备份后重图漏判）。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use itm_view::Dataset;

use crate::photo_store::PhotoIndex;

pub const DAILY_DIR_PREFIX: &str = "daily-";
/// 内存哈希缓存条目硬上限（红线 7：缓存必须有上限）。
pub const HASH_CACHE_LIMIT: usize = 20_000;

/// 目录内容哈希缓存：键为完整路径，值为 (文件字节数, 修改时间纳秒, 内容哈希)。
/// 文件大小与 mtime 未变直接复用哈希，避免每次切日期重读几百张原图；超上限整体清空防无限增长。
#[derive(Default)]
pub struct HashCache {
    map: HashMap<String, (u64, u128, String)>,
}

impl HashCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// 计算/复用磁盘文件的内容哈希；通过 `blobs.put_file` 流式分块计算并顺带预热对象库（与同步路径一致）。
    pub fn file_hash(
        &mut self,
        blobs: &itm_sync::blob::BlobStore,
        path: &Path,
    ) -> Option<String> {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        let len = meta.len();
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let key = path.to_string_lossy().replace('\\', "/");
        if let Some((l, m, h)) = self.map.get(&key) {
            if *l == len && *m == mtime_ns {
                return Some(h.clone());
            }
        }
        let hash = blobs.put_file(path).ok()?.hash;
        if self.map.len() >= HASH_CACHE_LIMIT {
            self.map.clear();
        }
        self.map.insert(key, (len, mtime_ns, hash.clone()));
        Some(hash)
    }

    /// 文件被旋转/覆盖/删除后主动失效缓存（不传文件全路径时可整目录按前缀清理）。
    pub fn invalidate_dir(&mut self, dir: &Path) {
        let prefix = dir.to_string_lossy().replace('\\', "/");
        self.map.retain(|k, _| !k.starts_with(&prefix));
    }
}

pub fn is_daily_owner_dir(name: &str) -> bool {
    name.strip_prefix(DAILY_DIR_PREFIX)
        .map(|d| crate::adapter::valid_date(d))
        .unwrap_or(false)
}

pub fn daily_owner_name(date: &str) -> String {
    format!("{DAILY_DIR_PREFIX}{date}")
}

/// 本页直传目录：复用 `tenant_photo_dir_for` 的三段稳定拼接（`safe_name` 处理项目/月份/目录段）。
pub fn daily_photo_dir(ds: &Dataset, date: &str) -> PathBuf {
    ds.tenant_photo_dir_for(&ds.project_key, &date[..7], &daily_owner_name(date))
}

/// 一个照片来源目录（本页直传、某次实测记录或某户承租月检）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhotoOrigin {
    pub kind: &'static str, // "local" | "fire" | "tenant"
    pub target: String,     // 楼栋名 / 单位名 / 本页为 ""
    pub dir: PathBuf,
    pub dir_month: String,  // 目录第二段真实月份（源记录自身的 month）
    pub owner_dir: String,  // 目录第三段（楼栋 UUID / 单位 UUID / daily-YYYY-MM-DD）
}

impl PhotoOrigin {
    pub fn source_label(&self) -> &'static str {
        match self.kind {
            "local" => "本页上传",
            "fire" => "实测记录",
            _ => "承租月检",
        }
    }

    /// 上传去重时向用户说明「这张照片已经在哪儿」。
    pub fn place_label(&self) -> String {
        match self.kind {
            "local" => "今日已传到每日巡检本页".to_string(),
            "fire" => format!("今日实测记录（{}）", self.target),
            _ => format!("今日承租月检（{}）", self.target),
        }
    }

    /// 相对 data/photos 的目录路径（`/` 分隔），用于拼缩略图与原图 URL 及写删除墓碑。
    pub fn rel_dir(&self, photos_root: &Path) -> String {
        self.dir
            .strip_prefix(photos_root)
            .unwrap_or(&self.dir)
            .to_string_lossy()
            .replace('\\', "/")
    }
}

/// 收集某一天涉及的全部来源目录（本页在前，其次实测、月检；按真实目录路径去重）。
pub fn collect_day_origins(ds: &Dataset, date: &str) -> Vec<PhotoOrigin> {
    let mut out: Vec<PhotoOrigin> = Vec::new();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();

    let local_dir = daily_photo_dir(ds, date);
    if seen.insert(local_dir.clone()) {
        out.push(PhotoOrigin {
            kind: "local",
            target: String::new(),
            dir: local_dir,
            dir_month: date[..7].to_string(),
            owner_dir: daily_owner_name(date),
        });
    }

    for r in &ds.inspections {
        let hit = r.date == date || r.extra_dates.iter().any(|d| d.trim() == date);
        if !hit {
            continue;
        }
        let dir = ds.inspection_photo_dir(r);
        if !seen.insert(dir.clone()) {
            continue;
        }
        out.push(PhotoOrigin {
            kind: "fire",
            target: r.building.clone(),
            dir,
            dir_month: r.month.clone(),
            owner_dir: r.building_id.clone(),
        });
    }

    for v in &ds.visits {
        if v.date != date {
            continue;
        }
        let dir = ds.tenant_photo_dir(v);
        if !seen.insert(dir.clone()) {
            continue;
        }
        out.push(PhotoOrigin {
            kind: "tenant",
            target: v.tenant.clone(),
            dir,
            dir_month: v.month.clone(),
            owner_dir: v.tenant_id.clone(),
        });
    }

    out
}

pub fn is_image_filename(name: &str) -> bool {
    if name.starts_with('.') {
        return false;
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "bmp")
}

/// 列出某来源目录第一层所有实际图片文件及其内容哈希（自然排序）。
/// 哈希优先取目录索引（快），索引缺项时按磁盘实际文件内容计算并走缓存兜底。
pub fn list_origin_files(
    origin: &PhotoOrigin,
    blobs: &itm_sync::blob::BlobStore,
    cache: &mut HashCache,
) -> Vec<(String, String)> {
    let Ok(rd) = std::fs::read_dir(&origin.dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = Vec::new();
    for entry in rd.flatten() {
        let ft = entry.file_type();
        if !ft.map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if is_image_filename(&name) {
            names.push(name);
        }
    }
    names.sort_by(|a, b| itm_view::sort::natural(a).cmp(&itm_view::sort::natural(b)));

    let idx = PhotoIndex::load(&origin.dir);
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let hash = match idx.files.get(&name) {
            Some(h) if !h.is_empty() => Some(h.clone()),
            _ => cache.file_hash(blobs, &origin.dir.join(&name)),
        };
        if let Some(h) = hash {
            out.push((name, h));
        }
    }
    out
}

pub struct DayItem {
    pub hash: String,
    /// 该内容在当天各来源目录中的出现位置：(来源, 文件名)。已按来源顺序（本页→实测→月检）排列。
    pub occurrences: Vec<(PhotoOrigin, String)>,
}

pub struct DayBundle {
    pub origins: Vec<PhotoOrigin>,
    pub items: Vec<DayItem>,
    pub local_file_count: usize,
    /// 额外去重表：`hash -> 已存在位置说明`，供上传时跨当天全部来源去重。
    pub known_hashes: BTreeMap<String, String>,
}

pub fn build_day_bundle(
    ds: &Dataset,
    date: &str,
    blobs: &itm_sync::blob::BlobStore,
    cache: &mut HashCache,
) -> DayBundle {
    let origins = collect_day_origins(ds, date);
    let mut by_hash: BTreeMap<String, Vec<(PhotoOrigin, String)>> = BTreeMap::new();
    let mut known_hashes: BTreeMap<String, String> = BTreeMap::new();
    let mut local_file_count = 0usize;

    for origin in &origins {
        let files = list_origin_files(origin, blobs, cache);
        if origin.kind == "local" {
            local_file_count = files.len();
        }
        let place = origin.place_label();
        for (name, hash) in files {
            known_hashes.entry(hash.clone()).or_insert_with(|| place.clone());
            by_hash
                .entry(hash)
                .or_default()
                .push((origin.clone(), name));
        }
    }

    let mut items: Vec<DayItem> = by_hash
        .into_iter()
        .map(|(hash, occurrences)| DayItem { hash, occurrences })
        .collect();
    // 卡片排序：按主文件名自然排序（与原照片列表一致），同文件名按哈希稳定排序。
    items.sort_by(|a, b| {
        let an = &a.occurrences[0].1;
        let bn = &b.occurrences[0].1;
        itm_view::sort::natural(an)
            .cmp(&itm_view::sort::natural(bn))
            .then_with(|| a.hash.cmp(&b.hash))
    });

    DayBundle { origins, items, local_file_count, known_hashes }
}

impl DayBundle {
    /// 来源计数（口径 = 点击该来源筛选胶囊后实际显示的卡片数）。
    pub fn count_kind(&self, kind: &str) -> usize {
        if kind.is_empty() || kind == "all" {
            return self.items.len();
        }
        self.items
            .iter()
            .filter(|it| it.occurrences.iter().any(|(o, _)| o.kind == kind))
            .count()
    }

    pub fn matches_kind(item: &DayItem, kind: &str) -> bool {
        kind.is_empty() || kind == "all" || item.occurrences.iter().any(|(o, _)| o.kind == kind)
    }
}

/// 当月每日照片速览：只扫描本月有照片来源的日期（本页目录 + 实测/补测/月检落在本月的日期），
/// 返回 `(date, 去重后照片数, 本页目录照片数)` 按日期倒序。不新增任何定时任务，按需调用。
pub fn month_day_summaries(
    ds: &Dataset,
    month: &str,
    blobs: &itm_sync::blob::BlobStore,
    cache: &mut HashCache,
) -> Vec<(String, usize, usize)> {
    let mut dates: BTreeSet<String> = BTreeSet::new();
    let month_dir = ds.tenant_photo_dir_for(&ds.project_key, month, "placeholder");
    if let Some(parent) = month_dir.parent() {
        if let Ok(rd) = std::fs::read_dir(parent) {
            for e in rd.flatten() {
                let ft = e.file_type();
                if !ft.map(|t| t.is_dir()).unwrap_or(false) {
                    continue;
                }
                let name = e.file_name().to_string_lossy().to_string();
                if is_daily_owner_dir(&name) {
                    if let Some(d) = name.strip_prefix(DAILY_DIR_PREFIX) {
                        if d.starts_with(month) {
                            dates.insert(d.to_string());
                        }
                    }
                }
            }
        }
    }
    for r in &ds.inspections {
        if r.date.starts_with(month) && crate::adapter::valid_date(&r.date) {
            dates.insert(r.date.clone());
        }
        for d in &r.extra_dates {
            let d = d.trim();
            if d.starts_with(month) && crate::adapter::valid_date(d) {
                dates.insert(d.to_string());
            }
        }
    }
    for v in &ds.visits {
        if v.date.starts_with(month) && crate::adapter::valid_date(&v.date) {
            dates.insert(v.date.clone());
        }
    }

    let mut out = Vec::new();
    for d in dates.into_iter().rev() {
        let bundle = build_day_bundle(ds, &d, blobs, cache);
        out.push((d, bundle.items.len(), bundle.local_file_count));
    }
    out
}
