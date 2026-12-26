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
    let mut out = origin_files_unsorted(origin, blobs, cache);
    out.sort_by(|a, b| itm_view::sort::natural_cmp(&a.0, &b.0));
    out
}

/// 不排序版本：供月速览计数、哈希去重集合、单哈希定位等不需要文件名顺序的场景，省掉每次比较分配。
pub fn origin_files_unsorted(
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

    let idx = PhotoIndex::load_arc(&origin.dir);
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
        itm_view::sort::natural_cmp(an, bn).then_with(|| a.hash.cmp(&b.hash))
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

/// 当月每日照片速览：返回 `(date, 去重后照片数, 本页目录照片数)` 按日期倒序。
/// 性能优化：原来对当月每个日期各调一次 `build_day_bundle`（每次扫全量 inspections/visits 筛选日期，
/// 再做卡片 BTreeMap 分组与文件名自然排序），月内 20 天就是几十倍冗余开销。
/// 现改为一次扫描当月记录按天分桶来源目录（目录去重），每天用 HashSet 只做哈希计数（不排序、不建卡片结构）。
/// 结果数值与原口径逐项一致：count = 当天跨来源去重哈希数；local = 本页目录实际图片文件数。
pub fn month_day_summaries(
    ds: &Dataset,
    month: &str,
    blobs: &itm_sync::blob::BlobStore,
    cache: &mut HashCache,
) -> Vec<(String, usize, usize)> {
    // date -> 当天来源目录列表（本页目录放最前，其余按路径去重）
    let mut day_dirs: BTreeMap<String, Vec<(PathBuf, &'static str)>> = BTreeMap::new();
    let mut dates: BTreeSet<String> = BTreeSet::new();

    let local_owner = |d: &str| -> PathBuf { daily_photo_dir(ds, d) };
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

    // 一次扫描实测记录，直接归入匹配日期桶（不在日期循环里重复扫全表）
    let mut insp_by_date: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for r in &ds.inspections {
        if r.date.starts_with(month) && crate::adapter::valid_date(&r.date) {
            dates.insert(r.date.clone());
            insp_by_date.entry(r.date.clone()).or_default().push(ds.inspection_photo_dir(r));
        }
        for d in &r.extra_dates {
            let d = d.trim();
            if d.starts_with(month) && crate::adapter::valid_date(d) {
                dates.insert(d.to_string());
                insp_by_date.entry(d.to_string()).or_default().push(ds.inspection_photo_dir(r));
            }
        }
    }
    let mut visit_by_date: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for v in &ds.visits {
        if v.date.starts_with(month) && crate::adapter::valid_date(&v.date) {
            dates.insert(v.date.clone());
            visit_by_date.entry(v.date.clone()).or_default().push(ds.tenant_photo_dir(v));
        }
    }

    for d in dates {
        let mut dirs: Vec<(PathBuf, &'static str)> = Vec::new();
        let mut seen_dirs: BTreeSet<PathBuf> = BTreeSet::new();
        let local_dir = local_owner(&d);
        seen_dirs.insert(local_dir.clone());
        dirs.push((local_dir, "local"));
        if let Some(fire_dirs) = insp_by_date.get(&d) {
            for p in fire_dirs {
                if seen_dirs.insert(p.clone()) {
                    dirs.push((p.clone(), "fire"));
                }
            }
        }
        if let Some(t_dirs) = visit_by_date.get(&d) {
            for p in t_dirs {
                if seen_dirs.insert(p.clone()) {
                    dirs.push((p.clone(), "tenant"));
                }
            }
        }
        day_dirs.insert(d, dirs);
    }

    let mut out = Vec::with_capacity(day_dirs.len());
    for (d, dirs) in day_dirs.into_iter().rev() {
        let mut hashes: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut local_count = 0usize;
        for (dir, kind) in dirs {
            let origin = PhotoOrigin {
                kind,
                target: String::new(),
                dir,
                dir_month: d[..7].to_string(),
                owner_dir: String::new(),
            };
            let files = origin_files_unsorted(&origin, blobs, cache);
            if kind == "local" {
                local_count = files.len();
            }
            for (_name, h) in files {
                hashes.insert(h);
            }
        }
        out.push((d, hashes.len(), local_count));
    }
    out
}
