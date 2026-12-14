//! 隐患台账：数据、去重合并、源记录到台账的单向同步、历史回填。
//!
//! 设计要点：
//! - 台账按项目独立存放：data/ledger/<项目>.json
//! - 7 列与用户提供的 Excel 表头一致；来源、系统、照片等放在隐藏字段里，
//!   不污染导出列。
//! - **严格单向**：楼栋实测 / 承租单位记录是「当时检查的事实快照」，台账只能
//!   读取、不能回写或删除它们。源记录保存/删除后自动同步到台账；台账里对
//!   来源条目只允许改「销号日期 / 维修人员 / 备注」三个整改闭环字段。
//! - 源 → 台账用「来源ID」（源异常项/问题项的稳定 id）定位；早期数据没有 id
//!   时退回「来源键」或原始描述匹配。
//! - 楼层已移除：位置信息只写在「问题描述」文本里（如“4F 东过道…”），
//!   不再有独立列。extract_floor 仍保留，用于读取旧数据时把残留楼层字段并入描述。
//! - 删除台账条目只做软删除（已删除=true），永远不碰源记录。

use crate::store::AppState;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

pub const LEDGER_VERSION: u64 = 1;
pub const FIELDS: [&str; 6] = [
    "发现日期",
    "楼宇名称",
    "问题描述",
    "销号日期",
    "维修人员",
    "备注",
];

const OTHER_SYSTEM: &str = "其他";
const TENANT_META_PREFIXES: [&str; 3] =
    ["上月检查的异常项未整改", "上月检查未整改", "上次检查未整改"];

static SEQ: AtomicU64 = AtomicU64::new(1);

// ==================== 路径与读写 ====================

pub fn ledger_path(st: &AppState, project: &str) -> PathBuf {
    st.data_dir()
        .join("ledger")
        .join(format!("{}.json", AppState::safe(project)))
}

pub fn load(st: &AppState, project: &str) -> Result<Value, String> {
    let p = ledger_path(st, project);
    let text = match std::fs::read_to_string(&p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({"版本": LEDGER_VERSION, "记录": []}));
        }
        Err(e) => return Err(format!("读取隐患台账失败：{e}")),
    };
    let mut v: Value = serde_json::from_str(&text)
        .map_err(|e| format!("隐患台账数据损坏（{}）：{e}", p.display()))?;
    if !v.is_object() {
        return Err("隐患台账数据格式不正确（应为对象）".into());
    }
    if v.get("记录").and_then(|x| x.as_array()).is_none() {
        v["记录"] = json!([]);
    }
    if v.get("版本").is_none() {
        v["版本"] = json!(LEDGER_VERSION);
    }
    // 老版本/早期回填可能没有 id：读取时补一个并落盘，保证编辑、删除、批量操作可用。
    // 同时修复 v1.1.0 同步合并留下的「4F…；5F…」：手工录入的两条不同楼层隐患
    // 被拼进同一条时，按分号拆回两条，并给旧 id 写墓碑让另一台也删掉合并行。
    let mut repaired = false;
    let mut removed_ids: Vec<String> = Vec::new();
    if let Some(arr) = v.get_mut("记录").and_then(|x| x.as_array_mut()) {
        let mut out: Vec<Value> = Vec::new();
        for mut e in std::mem::take(arr) {
            if e.get("id")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .is_empty()
            {
                e["id"] = json!(new_id());
                repaired = true;
            }
            // 楼层列已删除：同步可能从旧版本电脑带回楼层键，读取时兜底清掉
            // （描述里没写楼层时先并入描述开头，保证信息不丢）。
            if e.get("楼层").is_some() {
                let floor = e["楼层"].as_str().unwrap_or("").trim().to_string();
                let desc = e["问题描述"].as_str().unwrap_or("").trim().to_string();
                if !floor.is_empty()
                    && !floor.eq_ignore_ascii_case("f0")
                    && floor != "0F"
                    && extract_floor(&desc).is_empty()
                {
                    if let Some(prefix) = {
                        let p = display_floor(&floor);
                        if p.is_empty() {
                            None
                        } else {
                            Some(p)
                        }
                    } {
                        e["问题描述"] = json!(format!("{prefix}{desc}"));
                    }
                }
                e.as_object_mut().unwrap().remove("楼层");
                repaired = true;
            }
            if let Some(parts) = split_manual_merged(&e) {
                let old_id = e
                    .get("id")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                if !old_id.is_empty() {
                    removed_ids.push(old_id);
                }
                let now = crate::sync2::now_secs();
                for part in parts {
                    let mut n = e.clone();
                    n["id"] = json!(new_id());
                    n["问题描述"] = json!(part);
                    n["更新时间"] = json!(now_stamp());
                    n[crate::sync2::ITEM_TS] = json!(now);
                    out.push(n);
                }
                repaired = true;
            } else {
                out.push(e);
            }
        }
        *arr = out;
    }
    if repaired {
        let _ = AppState::write_json_atomic(&p, &v);
    }
    if !removed_ids.is_empty() {
        let file = format!("ledger/{}.json", AppState::safe(project));
        crate::sync2::mark_item_deleted(&st.root, &file, &removed_ids, "拆分误合并的隐患");
    }
    Ok(v)
}

/// 只修「手工录入、被同步拼成一条」的记录：来源必须是手工，
/// 且分号分隔的每一段都带楼层，且楼层不止一个。
/// 这样不会误伤正常的「A；B」补充说明，也不会动实测/承租来源记录。
fn split_manual_merged(e: &Value) -> Option<Vec<String>> {
    let src = e.get("来源").and_then(|v| v.as_str()).unwrap_or("");
    if src != "手工" {
        return None;
    }
    if e.get("来源ID")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
    {
        return None;
    }
    let desc = e
        .get("问题描述")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if !desc.contains('；') && !desc.contains(';') && !desc.contains('\n') {
        return None;
    }
    let parts: Vec<String> = desc
        .split(['；', ';', '\n'])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() < 2 {
        return None;
    }
    let floors: Vec<String> = parts
        .iter()
        .map(|s| extract_floor(s))
        .filter(|s| !s.is_empty())
        .collect();
    let unique: HashSet<&str> = floors.iter().map(|s| s.as_str()).collect();
    if floors.len() < 2 || unique.len() < 2 {
        return None;
    }
    Some(parts)
}

pub fn save(st: &AppState, project: &str, value: &Value) -> Result<(), String> {
    let p = ledger_path(st, project);
    let old = std::fs::read_to_string(&p)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let file = format!("ledger/{}.json", AppState::safe(project));
    let ids = |v: &Value| -> Vec<String> {
        v.get("记录")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|e| e.get("id").and_then(|x| x.as_str()).map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default()
    };
    // 台账条目被删掉时写条目墓碑，否则按条目合并时又被对方带回来。
    if let Some(ov) = &old {
        let old_ids = ids(ov);
        let new_ids = ids(value);
        let removed: Vec<String> = old_ids
            .into_iter()
            .filter(|id| !new_ids.contains(id))
            .collect();
        if !removed.is_empty() {
            crate::sync2::mark_item_deleted(&st.root, &file, &removed, "删除隐患台账");
        }
    }
    // 每条记录自己的修改时间。两边都改同一条台账时，合并用它判断
    // 销号日期/备注/人员哪些字段各自改过，而不是整份覆盖。
    let mut out = value.clone();
    let now = crate::sync2::now_secs();
    if let Some(arr) = out.get_mut("记录").and_then(|v| v.as_array_mut()) {
        for e in arr.iter_mut() {
            let id = e
                .get("id")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let old_e = old
                .as_ref()
                .and_then(|v| v.get("记录"))
                .and_then(|x| x.as_array())
                .and_then(|a| {
                    a.iter()
                        .find(|x| x.get("id").and_then(|y| y.as_str()) == Some(id.as_str()))
                });
            let same = match old_e {
                Some(ov) => {
                    let mut a = ov.clone();
                    let mut b = e.clone();
                    if let Some(o) = a.as_object_mut() {
                        o.remove(crate::sync2::ITEM_TS);
                        o.remove(crate::sync2::FIELD_TS);
                        o.remove(crate::sync2::LEGACY_SYNCED);
                    }
                    if let Some(o) = b.as_object_mut() {
                        o.remove(crate::sync2::ITEM_TS);
                        o.remove(crate::sync2::FIELD_TS);
                        o.remove(crate::sync2::LEGACY_SYNCED);
                    }
                    a == b
                }
                None => false,
            };
            let ts = if same {
                old_e
                    .and_then(|o| o.get(crate::sync2::ITEM_TS))
                    .and_then(|x| x.as_u64())
                    .unwrap_or(now)
            } else {
                now
            };
            // 每个业务字段各自记「最后一次修改时间」：只给真正变了的字段
            // 打时间。同步合并靠它判断哪个字段是本机改的，未改的字段保留
            // 对方的值不被本机覆盖。
            let old_fts = old_e
                .and_then(|o| o.get(crate::sync2::FIELD_TS))
                .and_then(|x| x.as_object())
                .cloned();
            let mut fts = serde_json::Map::new();
            for k in crate::sync2::LEDGER_FIELDS {
                let changed = match old_e {
                    Some(ov) => ov.get(k) != e.get(k),
                    None => true,
                };
                let old_t = old_fts
                    .as_ref()
                    .and_then(|m| m.get(k))
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
                let t = if changed { now } else { old_t };
                if t > 0 {
                    fts.insert(k.to_string(), json!(t));
                }
            }
            if let Some(o) = e.as_object_mut() {
                o.insert(crate::sync2::ITEM_TS.into(), json!(ts));
                o.remove(crate::sync2::LEGACY_SYNCED);
                if fts.is_empty() {
                    o.remove(crate::sync2::FIELD_TS);
                } else {
                    o.insert(crate::sync2::FIELD_TS.into(), Value::Object(fts));
                }
            }
        }
    }
    AppState::write_json_atomic(&p, &out).map_err(|e| format!("保存隐患台账失败：{e}"))
}

fn entries_mut(v: &mut Value) -> &mut Vec<Value> {
    if v.get("记录").and_then(|x| x.as_array()).is_none() {
        v["记录"] = json!([]);
    }
    v.get_mut("记录")
        .and_then(|x| x.as_array_mut())
        .expect("记录 已确保是数组")
}

pub fn entries(v: &Value) -> Vec<Value> {
    v.get("记录")
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|e| !is_deleted(e))
        .collect()
}

fn is_deleted(e: &Value) -> bool {
    e.get("已删除").and_then(|v| v.as_bool()).unwrap_or(false)
}

// ==================== 文本与日期工具 ====================

fn now_stamp() -> String {
    crate::api_now_stamp()
}

fn today() -> String {
    let s = crate::api_now_stamp();
    format!("{}-{}-{}", &s[0..4], &s[4..6], &s[6..8])
}

pub fn valid_date(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    if !b[0..4].iter().all(u8::is_ascii_digit)
        || !b[5..7].iter().all(u8::is_ascii_digit)
        || !b[8..10].iter().all(u8::is_ascii_digit)
    {
        return false;
    }
    let y: i32 = s[0..4].parse().unwrap_or(0);
    let m: u32 = s[5..7].parse().unwrap_or(0);
    let d: u32 = s[8..10].parse().unwrap_or(0);
    if !(1900..=2100).contains(&y) || !(1..=12).contains(&m) || d == 0 {
        return false;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        _ => 0,
    };
    d <= days
}

pub fn month_of(date: &str) -> String {
    if date.len() >= 7 {
        date[0..7].to_string()
    } else {
        String::new()
    }
}

fn date_days(date: &str) -> Option<i64> {
    crate::xlsx::date_serial(date)
}

fn date_diff(a: &str, b: &str) -> i64 {
    match (date_days(a), date_days(b)) {
        (Some(x), Some(y)) => (x - y).abs(),
        _ => 9999,
    }
}

pub fn new_id() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let ms = now.as_millis();
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    // 两台电脑在同一毫秒各自新增时，只用「毫秒 + 序号」会生成相同 id，
    // 同步时被当成同一条记录合并。补上进程号和时间纳秒，保证跨机器唯一。
    let pid = std::process::id();
    let nanos = now.subsec_nanos();
    format!("lg_{ms:x}_{pid:x}{nanos:x}_{n:x}")
}

/// 源条目（实测异常项 / 承租单位问题项）的稳定 id，台账用「来源ID」引用它。
pub fn new_source_id() -> String {
    format!("an_{}", &new_id()[3..])
}

fn clean_text(s: &str, max: usize) -> String {
    s.chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect::<String>()
        .trim()
        .chars()
        .take(max)
        .collect()
}

fn cn_num(s: &str) -> Option<u32> {
    if let Ok(n) = s.parse::<u32>() {
        return Some(n);
    }
    let d = |c: char| match c {
        '一' => Some(1),
        '二' | '两' => Some(2),
        '三' => Some(3),
        '四' => Some(4),
        '五' => Some(5),
        '六' => Some(6),
        '七' => Some(7),
        '八' => Some(8),
        '九' => Some(9),
        _ => None,
    };
    if s == "十" {
        return Some(10);
    }
    if let Some(rest) = s.strip_prefix('十') {
        return Some(10 + d(rest.chars().next()?)?);
    }
    if let Some((a, b)) = s.split_once('十') {
        let a = d(a.chars().next()?)?;
        let b = if b.is_empty() {
            0
        } else {
            d(b.chars().next()?)?
        };
        return Some(a * 10 + b);
    }
    d(s.chars().next()?)
}

fn floor_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"(?:地下室|地下|负)\s*第?([一二三四五六七八九十两\d]+)\s*层|首层|第?([一二三四五六七八九十两\d]+)\s*层")
            .expect("楼层正则必须有效")
    })
}

/// 把“一层/1层/首层/地下一层”统一成 1F/B1；用于匹配，不改原值。
fn normalize_floor_words(s: &str) -> String {
    let out = floor_re()
        .replace_all(s, |cap: &regex::Captures| {
            if cap.get(0).map(|m| m.as_str()) == Some("首层") {
                return "1F".to_string();
            }
            if let Some(n) = cap.get(1) {
                return cn_num(n.as_str())
                    .map(|x| format!("B{x}"))
                    .unwrap_or_default();
            }
            if let Some(n) = cap.get(2) {
                return cn_num(n.as_str())
                    .map(|x| format!("{x}F"))
                    .unwrap_or_default();
            }
            cap.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
        })
        .to_string();
    out.replace("顶楼", "楼顶")
}

fn cn_paren_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"[（(][^）)]*[）)]").expect("括号正则必须有效"))
}

fn punct_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r#"[，,。；;、\.\-—–_/\\:：()（）\[\]【】“”"\'‘’]"#)
            .expect("标点正则必须有效")
    })
}

/// 匹配用文本：去括号、空白、标点，统一楼层写法，去掉完成词，统一同义词。
pub fn norm_text(s: &str) -> String {
    let mut t = cn_paren_re()
        .replace_all(&s.replace('\u{3000}', " "), "")
        .to_string();
    t = t.chars().filter(|c| !c.is_whitespace()).collect();
    t = normalize_floor_words(&t);
    t = punct_re().replace_all(&t, "").to_string();
    t = t.to_lowercase();
    // 楼层已经在独立列里比较，匹配文本里去掉开头的 2F/3f/B1，避免“2F2027室”和“2027房间”对不上。
    if let Ok(re) = regex::Regex::new(r"^(?:b\d+|\d+)f") {
        if let Some(m) = re.find(&t) {
            if m.end() < t.len() {
                t = t[m.end()..].to_string();
            }
        }
    }
    t = t.replace("房间", "室");
    for w in [
        "已现场修复",
        "已现场处理",
        "已修复",
        "已更换",
        "已处理",
        "已补",
        "已恢复",
        "已加固",
        "已完成",
        "已整改",
    ] {
        t = t.replace(w, "");
    }
    t = t.replace("无接头", "接口缺失");
    t = t.replace("最西头", "最西侧");
    t = t.replace("最东头", "最东侧");
    t = t.replace("损坏", "破损");
    t = t.replace("破碎", "破损");
    t = t.replace("缺少", "缺失");
    t = t.replace("丢失", "缺失");
    t = t.replace("排烟机", "排烟风机");
    t = t.replace("软连接", "连接");
    t = t.replace("连接处", "连接");
    t.replace("裸漏", "裸露")
}

fn norm_building(s: &str) -> String {
    let re = regex::Regex::new(r"(\d+)\s*(?:#|号|栋)\s*(公寓|宿舍楼|宿舍|楼)").unwrap();
    let replaced = s.replace('\u{3000}', " ");
    let t = re.replace_all(&replaced, "$1号$2");
    t.chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_lowercase()
}

fn strip_building_prefix(building: &str, text: &str) -> String {
    let t = text.trim();
    let mut candidates = vec![building.trim().to_string()];
    // 4#公寓 ↔ 4栋公寓 / 4号公寓；9#公寓 ↔ 9#宿舍楼 / 9栋宿舍楼
    if let Some(n) = building.chars().next().filter(|c| c.is_ascii_digit()) {
        let rest: String = building.chars().skip(1).collect();
        let rest = rest.trim_start_matches(['#', '号', '栋', '楼']).trim();
        for sep in ["#", "号", "栋"] {
            candidates.push(format!("{n}{sep}{rest}"));
        }
    }
    for c in &candidates {
        if c.is_empty() {
            continue;
        }
        if let Some(rest) = t.strip_prefix(c) {
            // 只去掉楼名，保留后面的 A栋/B栋/C区 等栋段信息，供位置冲突判断使用。
            return rest.trim().to_string();
        }
    }
    t.to_string()
}

fn levenshtein(a: &[char], b: &[char]) -> usize {
    let (a, b) = if a.len() > b.len() { (b, a) } else { (a, b) };
    if a.is_empty() {
        return b.len();
    }
    let mut prev: Vec<usize> = (0..=a.len()).collect();
    let mut cur = vec![0usize; a.len() + 1];
    for (j, bc) in b.iter().enumerate() {
        cur[0] = j + 1;
        for (i, ac) in a.iter().enumerate() {
            let cost = if ac == bc { 0 } else { 1 };
            cur[i + 1] = (prev[i + 1] + 1).min(cur[i] + 1).min(prev[i] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[a.len()]
}

fn similarity(a: &str, b: &str) -> f64 {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    if ac.is_empty() && bc.is_empty() {
        return 1.0;
    }
    let max = ac.len().max(bc.len());
    if max == 0 {
        return 1.0;
    }
    1.0 - levenshtein(&ac, &bc) as f64 / max as f64
}

const HAZARD_NOUNS: [&str; 30] = [
    "灭火器",
    "消火栓",
    "消防栓",
    "水带",
    "水枪",
    "手报",
    "消报",
    "报警",
    "疏散",
    "应急",
    "出口",
    "防火门",
    "闭门器",
    "顺序器",
    "卷帘",
    "探测器",
    "烟感",
    "广播",
    "风机",
    "排烟",
    "送风",
    "电梯",
    "水泵",
    "水箱",
    "水池",
    "稳压",
    "电源",
    "电气",
    "线路",
    "燃气",
];

fn share_hazard_noun(a: &str, b: &str) -> bool {
    HAZARD_NOUNS.iter().any(|n| a.contains(n) && b.contains(n))
}

fn direction_tokens(s: &str) -> HashSet<String> {
    let re = regex::Regex::new(r"(东南|西南|东北|西北|东|南|西|北)").unwrap();
    re.find_iter(s).map(|m| m.as_str().to_string()).collect()
}

fn room_tokens(s: &str) -> HashSet<String> {
    let re = regex::Regex::new(
        r"[\u4e00-\u9fa5A-Za-z0-9]{1,8}(?:室|间|厅|门口|窗口|档口|仓库|厨房|后厨|配电间|泵房|风机房|厕所|洗手间|楼梯间|连廊|报告厅)",
    )
    .unwrap();
    re.find_iter(s).map(|m| m.as_str().to_string()).collect()
}

fn quantity_tokens(s: &str) -> HashSet<String> {
    let re = regex::Regex::new(r"(\d+)\s*(具|个|处|条|块|张|只|瓶|件|套|组|根)").unwrap();
    re.captures_iter(s)
        .filter_map(|c| {
            let n = c.get(1)?.as_str();
            let unit = c.get(2)?.as_str();
            Some(format!("{n}{unit}"))
        })
        .collect()
}

fn share_digit_run(a: &str, b: &str) -> bool {
    let re = regex::Regex::new(r"\d+").unwrap();
    let da: HashSet<String> = re.find_iter(a).map(|m| m.as_str().to_string()).collect();
    let db: HashSet<String> = re.find_iter(b).map(|m| m.as_str().to_string()).collect();
    da.iter().any(|x| db.contains(x))
}

fn set_subset(a: &HashSet<String>, b: &HashSet<String>) -> bool {
    a.iter().all(|x| b.contains(x))
}

fn section_tokens(s: &str) -> HashSet<String> {
    // A栋 / B栋 / C区 / B西楼梯 / C东防火门 等“栋段”信息
    let re =
        regex::Regex::new(r"([A-Za-z])\d*\s*(?:栋|幢|区|座|楼|西|东|南|北|侧|门|连廊|楼梯|走道)")
            .unwrap();
    re.captures_iter(s)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_uppercase()))
        .collect()
}

fn position_tokens(s: &str) -> HashSet<String> {
    let re = regex::Regex::new(
        r"(南墙|北墙|东墙|西墙|门口|窗口|旁边|对面|上方|下方|左侧|右侧|中间|转角|内|外)",
    )
    .unwrap();
    re.find_iter(s).map(|m| m.as_str().to_string()).collect()
}

/// 不同位置/不同数量的描述不能因为“看起来像”就合并。
/// 例：1F 南门 vs 1F 西门、2 具灭火器 vs 1 具灭火器。
fn location_conflict(a: &str, b: &str) -> bool {
    // 楼层列已删除：从描述文本开头提取楼层记号比较，3F 与 2F 不合并。
    let fa = extract_floor(a);
    let fb = extract_floor(b);
    if !fa.is_empty() && !fb.is_empty() && fa != fb && !fa.contains("全楼") && !fb.contains("全楼")
    {
        return true;
    }
    let da = direction_tokens(a);
    let db = direction_tokens(b);
    if da.is_empty() != db.is_empty() {
        // 一边写明了东/西/南/北，另一边没有：多半是汇总和明细，不能硬合并。
        return true;
    }
    if !da.is_empty()
        && !db.is_empty()
        && da != db
        && !set_subset(&da, &db)
        && !set_subset(&db, &da)
    {
        return true;
    }
    let sa = section_tokens(a);
    let sb = section_tokens(b);
    if !sa.is_empty() && !sb.is_empty() && sa != sb {
        return true;
    }
    let pa = position_tokens(a);
    let pb = position_tokens(b);
    if pa.is_empty() != pb.is_empty() {
        return true;
    }
    if !pa.is_empty() && !pb.is_empty() && pa != pb {
        return true;
    }
    let ra = room_tokens(a);
    let rb = room_tokens(b);
    if !ra.is_empty() || !rb.is_empty() {
        // 一边有具体房间/部位、另一边没有：说明一条更具体，不能硬合并。
        if ra.is_empty() || rb.is_empty() {
            return true;
        }
        // 2F2027室 vs 2027房间 这类同一房间的不同写法，视为兼容。
        let compatible = ra.iter().any(|x| {
            rb.iter().any(|y| {
                x == y || x.contains(y.as_str()) || y.contains(x.as_str()) || share_digit_run(x, y)
            })
        });
        if !compatible {
            return true;
        }
    }
    let qa = quantity_tokens(a);
    let qb = quantity_tokens(b);
    !qa.is_empty() && !qb.is_empty() && qa != qb
}

pub(crate) fn extract_floor(text: &str) -> String {
    let re = regex::Regex::new(r"^\s*(B\d+|\d+\s*F|\d+\s*[-~—–至]\s*\d+\s*层|第?\d+层|第?[一二三四五六七八九十两]+层|楼顶|顶楼|各层|全楼|设备层|地下室)")
        .unwrap();
    let Some(cap) = re.captures(text) else {
        return String::new();
    };
    let raw = cap.get(1).map(|m| m.as_str()).unwrap_or("").trim();
    let n = normalize_floor_words(raw);
    n.trim_end_matches('层').to_string()
}

pub(crate) fn display_floor(s: &str) -> String {
    let t = s.trim();
    if t.is_empty() {
        return String::new();
    }
    // 已经是楼层写法（含“层”、楼顶/各层/全楼）就原样保留，
    // 避免“5-9层”被 normalize_floor_words 拆成“5-9F”。
    if t.ends_with('层') || matches!(t, "楼顶" | "顶楼" | "各层" | "全楼" | "设备层" | "地下室")
    {
        return t.to_string();
    }
    if t.chars().all(|c| c.is_ascii_digit()) {
        return format!("{t}F");
    }
    normalize_floor_words(t)
}

fn strip_meta_prefix(s: &str) -> Option<&'static str> {
    let t = s.trim();
    TENANT_META_PREFIXES
        .iter()
        .copied()
        .find(|p| t.starts_with(*p))
}

// ==================== 条目规范化与合并 ====================

pub fn normalize_entry(input: &Value, is_import: bool) -> Result<Value, String> {
    if !input.is_object() {
        return Err("台账记录格式不正确".into());
    }
    let get = |k: &str| {
        input
            .get(k)
            .and_then(|v| v.as_str())
            .map(|s| {
                clean_text(
                    s,
                    if k == "问题描述" || k == "备注" {
                        1000
                    } else {
                        120
                    },
                )
            })
            .unwrap_or_default()
    };
    let mut e = json!({
        "发现日期": get("发现日期"),
        "楼宇名称": get("楼宇名称"),
        "问题描述": get("问题描述"),
        "销号日期": get("销号日期"),
        "维修人员": get("维修人员"),
        "备注": get("备注"),
    });
    if e["发现日期"].as_str().unwrap_or("").is_empty() {
        return Err("发现日期不能为空".into());
    }
    if !valid_date(e["发现日期"].as_str().unwrap_or("")) {
        return Err("发现日期格式不正确（应为 YYYY-MM-DD）".into());
    }
    if e["楼宇名称"].as_str().unwrap_or("").is_empty() {
        return Err("楼宇名称不能为空".into());
    }
    if e["问题描述"].as_str().unwrap_or("").is_empty() {
        return Err("问题描述不能为空".into());
    }
    let close = e["销号日期"].as_str().unwrap_or("").to_string();
    if !close.is_empty() && !valid_date(&close) {
        return Err("销号日期格式不正确（应为 YYYY-MM-DD）".into());
    }
    if !close.is_empty() && !is_import && close.as_str() < e["发现日期"].as_str().unwrap_or("")
    {
        return Err("销号日期不能早于发现日期".into());
    }
    // 维修人员 "/" 视为未指派
    if e["维修人员"].as_str() == Some("/") {
        e["维修人员"] = json!("");
    }
    for k in [
        "id",
        "来源",
        "来源ID",
        "来源键",
        "来源月份",
        "来源系统",
        "来源记录",
        "原始数据",
        "已删除",
        "源已删除",
        "手工修改",
        "创建时间",
        "更新时间",
        "删除时间",
    ] {
        if let Some(v) = input.get(k) {
            e[k] = v.clone();
        }
    }
    if e.get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .is_empty()
    {
        e["id"] = json!(new_id());
    }
    if e.get("来源")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .is_empty()
    {
        e["来源"] = json!("手工");
    }
    if e.get("创建时间").is_none() {
        e["创建时间"] = json!(now_stamp());
    }
    e["更新时间"] = json!(now_stamp());
    Ok(e)
}

fn merge_entry(mut existing: Value, incoming: &Value) -> Value {
    if existing
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .is_empty()
    {
        existing["id"] = json!(new_id());
    }
    let old_date = existing["发现日期"].as_str().unwrap_or("");
    let new_date = incoming["发现日期"].as_str().unwrap_or("");
    if !new_date.is_empty() && (old_date.is_empty() || new_date < old_date) {
        existing["发现日期"] = json!(new_date);
    }
    if existing["销号日期"].as_str().unwrap_or("").is_empty() {
        if let Some(v) = incoming
            .get("销号日期")
            .filter(|v| !v.as_str().unwrap_or("").is_empty())
        {
            existing["销号日期"] = v.clone();
        }
    }
    let staff = existing["维修人员"].as_str().unwrap_or("");
    if staff.is_empty() || staff == "/" {
        if let Some(v) = incoming
            .get("维修人员")
            .filter(|v| !v.as_str().unwrap_or("").is_empty())
        {
            existing["维修人员"] = v.clone();
        }
    }
    let old_note = existing["备注"].as_str().unwrap_or("");
    let new_note = incoming["备注"].as_str().unwrap_or("");
    if old_note.is_empty() {
        if !new_note.is_empty() {
            existing["备注"] = json!(new_note);
        }
    } else if !new_note.is_empty() && !old_note.contains(new_note) && !new_note.contains(old_note) {
        existing["备注"] = json!(format!("{old_note}；{new_note}"));
    }
    // 来源：源记录优先于 Excel 导入；已有源键的不覆盖
    let src = existing["来源"].as_str().unwrap_or("");
    let inc_src = incoming["来源"].as_str().unwrap_or("");
    let has_key = !existing["来源键"].as_str().unwrap_or("").is_empty();
    if !has_key && !incoming["来源键"].as_str().unwrap_or("").is_empty() {
        for k in [
            "来源",
            "来源ID",
            "来源键",
            "来源月份",
            "来源系统",
            "来源记录",
        ] {
            if let Some(v) = incoming.get(k) {
                existing[k] = v.clone();
            }
        }
    } else if (src.is_empty() || src == "Excel导入")
        && !inc_src.is_empty()
        && inc_src != "Excel导入"
    {
        existing["来源"] = json!(inc_src);
    }
    if existing.get("原始数据").is_none() {
        if let Some(v) = incoming.get("原始数据") {
            existing["原始数据"] = v.clone();
        }
    }
    existing["更新时间"] = json!(now_stamp());
    existing
}

fn find_duplicate(entries: &[Value], incoming: &Value) -> Option<usize> {
    let inc_b = norm_building(incoming["楼宇名称"].as_str().unwrap_or(""));
    let inc_date = incoming["发现日期"].as_str().unwrap_or("");
    let inc_desc_raw = strip_building_prefix(
        incoming["楼宇名称"].as_str().unwrap_or(""),
        incoming["问题描述"].as_str().unwrap_or(""),
    );
    let inc_desc = norm_text(&inc_desc_raw);
    let inc_close = incoming["销号日期"].as_str().unwrap_or("");
    let inc_staff = incoming["维修人员"].as_str().unwrap_or("");
    let inc_note = incoming["备注"].as_str().unwrap_or("");

    let mut best: Option<(usize, f64)> = None;
    for (i, e) in entries.iter().enumerate() {
        if is_deleted(e) {
            continue;
        }
        let b = norm_building(e["楼宇名称"].as_str().unwrap_or(""));
        if b != inc_b {
            continue;
        }
        let d = e["发现日期"].as_str().unwrap_or("");
        let dd = date_diff(d, inc_date);
        if dd > 7 {
            continue;
        }
        let e_desc_raw = strip_building_prefix(
            e["楼宇名称"].as_str().unwrap_or(""),
            e["问题描述"].as_str().unwrap_or(""),
        );
        let e_desc = norm_text(&e_desc_raw);
        let exact = !e_desc.is_empty() && e_desc == inc_desc;
        let contain = !e_desc.is_empty()
            && !inc_desc.is_empty()
            && (e_desc.contains(&inc_desc) || inc_desc.contains(&e_desc))
            && e_desc.chars().count().min(inc_desc.chars().count()) >= 6;
        let sim = similarity(&e_desc, &inc_desc);
        let same_event = dd == 0 || (dd <= 1 && sim >= 0.75);
        let exact_repeat = exact
            && dd <= 7
            && e["销号日期"].as_str().unwrap_or("") == inc_close
            && e["维修人员"].as_str().unwrap_or("") == inc_staff
            && e["备注"].as_str().unwrap_or("") == inc_note;
        if !same_event && !exact_repeat {
            continue;
        }
        // 西门/南门、2 具/1 具、3F/2F 这类不同位置或数量，即使文字很像也不能合并。
        // contain 时 norm_text 已剔除楼层前缀，所以一律用原文再查一次位置冲突。
        if location_conflict(&e_desc_raw, &inc_desc_raw) {
            continue;
        }
        let ok = exact || contain || (sim >= 0.55 && share_hazard_noun(&e_desc, &inc_desc));
        if !ok {
            continue;
        }
        let score = if exact {
            1.0
        } else if contain {
            0.95
        } else {
            sim
        };
        // 优先合并到有来源的记录，避免 Excel 导入把已有源记录旁边再放一条
        let bonus = if !e["来源键"].as_str().unwrap_or("").is_empty() {
            0.05
        } else {
            0.0
        };
        let score = score + bonus;
        if best.map(|(_, s)| score > s).unwrap_or(true) {
            best = Some((i, score));
        }
    }
    best.map(|(i, _)| i)
}

/// 台账里引用源条目的稳定 id。源里一条描述拆成多条台账时，第 2 条起加 #n。
fn source_ref(id: &str, part_index: usize) -> String {
    if part_index == 0 {
        id.to_string()
    } else {
        format!("{id}#{}", part_index + 1)
    }
}

/// 来源键只用来做旧数据兜底和前端展示，真正的定位靠「来源ID」。
fn source_key(kind: &str, building: &str, month: &str, system: &str, source_id: &str) -> String {
    format!(
        "{kind}|{}|{}|{}|{}",
        AppState::safe(building),
        month,
        AppState::safe(system),
        source_id
    )
}

/// 旧源记录没有 id 时，用内容生成一个确定性的 id，保证多次同步稳定。
///
/// 必须带上月份和楼栋/单位：早期迁移只哈希「系统+日期+描述」，
/// 不同楼栋写同一句话时会算出同一个 id，台账按 id 找行就会串到别的楼栋。
fn legacy_source_id(
    kind: &str,
    month: &str,
    building: &str,
    system: &str,
    date: &str,
    desc: &str,
) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    let text = format!(
        "{kind}|{month}|{building}|{system}|{date}|{}",
        norm_text(desc)
    );
    for b in text.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("legacy_{h:016x}")
}

/// 一条待同步的源事实。台账只从它读取，永远不反向写回源记录。
struct SourceItem {
    source_id: String,
    date: String,
    building: String,
    desc: String,
    system: String,
    original: String,
}

impl SourceItem {
    fn to_entry(&self, source: &str, kind: &str, month: &str) -> Value {
        let mut e = json!({
            "发现日期": self.date,
            "楼宇名称": self.building,
            "问题描述": self.desc,
            "销号日期": "",
            "维修人员": "",
            "备注": "",
            "来源": source,
            "来源ID": self.source_id,
            "来源月份": month,
            "来源系统": self.system,
            "原始数据": {"源描述": self.original, "源日期": self.date},
            "源已删除": false,
        });
        e["来源键"] = json!(source_key(
            kind,
            &self.building,
            month,
            &self.system,
            &self.source_id
        ));
        e["来源记录"] = if kind == "fire" {
            json!({"月份": month, "楼栋": self.building, "系统": self.system})
        } else {
            json!({"月份": month, "承租单位": self.building})
        };
        e
    }
}

/// 把一次源记录保存后的全部事实同步进台账。
/// - 先按「来源ID」原地更新，保留销号日期/维修人员/备注；
/// - 旧数据没有 id 时按来源键、原始描述兜底并补绑；
/// - 本次源里不存在的老条目标「源已删除」，行本身保留；
/// - 台账里的手工 / Excel 条目不受影响。
fn upsert_source_items(
    ledger: &mut Value,
    source: &str,
    kind: &str,
    month: &str,
    scope_building: &str,
    items: &[SourceItem],
    mark_deleted: bool,
) -> usize {
    let entries = entries_mut(ledger);
    let mut seen: HashSet<String> = HashSet::new();
    let mut changed = 0usize;

    for item in items {
        let mut incoming = item.to_entry(source, kind, month);
        if incoming
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .is_empty()
        {
            incoming["id"] = json!(new_id());
        }
        incoming["源已删除"] = json!(false);
        let key = incoming["来源键"].as_str().unwrap_or("").to_string();
        seen.insert(item.source_id.clone());

        // 1) 稳定 id 命中：源里改了描述，也更新同一行。
        // 旧迁移可能给不同楼栋/单位生成了同一个 id，所以这里必须同时比
        // 月份和楼栋/单位；只看 id 会把甲单位的销号、备注改到乙单位身上。
        let by_id = entries.iter().position(|e| {
            !is_deleted(e)
                && e["来源"].as_str() == Some(source)
                && e["来源月份"].as_str() == Some(month)
                && e["楼宇名称"].as_str() == Some(item.building.as_str())
                && e["来源ID"].as_str() == Some(item.source_id.as_str())
        });
        // 2) 旧台账没有 来源ID：按来源键兜底。
        let by_key = entries.iter().position(|e| {
            !is_deleted(e)
                && e["来源"].as_str() == Some(source)
                && e["来源键"].as_str() == Some(key.as_str())
        });
        // 3) 更老的数据：按同月同楼（同系统）的原始描述兜底。
        let by_desc = entries.iter().position(|e| {
            if is_deleted(e) || e["来源"].as_str() != Some(source) {
                return false;
            }
            if e["来源ID"].as_str().map(|s| !s.is_empty()).unwrap_or(false) {
                return false;
            }
            if e["来源月份"].as_str() != Some(month)
                || e["楼宇名称"].as_str() != Some(item.building.as_str())
            {
                return false;
            }
            if kind == "fire" && e["来源系统"].as_str() != Some(item.system.as_str()) {
                return false;
            }
            e["原始数据"]["源描述"].as_str() == Some(item.original.as_str())
                || e["问题描述"].as_str() == Some(item.desc.as_str())
        });

        let found = by_id.or(by_key).or(by_desc);
        match found {
            Some(i) => {
                let mut e = entries[i].clone();
                // 源掌握的事实字段：每次同步都以源为准。
                for k in ["发现日期", "楼宇名称", "问题描述"] {
                    e[k] = incoming[k].clone();
                }
                for k in [
                    "来源",
                    "来源ID",
                    "来源键",
                    "来源月份",
                    "来源系统",
                    "来源记录",
                    "原始数据",
                ] {
                    e[k] = incoming[k].clone();
                }
                e["源已删除"] = json!(false);
                e["更新时间"] = json!(now_stamp());
                entries[i] = e;
            }
            None => {
                entries.push(incoming);
                changed += 1;
            }
        }
    }

    if mark_deleted {
        for e in entries.iter_mut() {
            if is_deleted(e) || e["来源"].as_str() != Some(source) {
                continue;
            }
            if e["来源月份"].as_str() != Some(month)
                || e["楼宇名称"].as_str() != Some(scope_building)
            {
                continue;
            }
            // 来源ID 为空 = 老数据且这次没匹配上，也视为源里已不存在。
            let gone = e["来源ID"]
                .as_str()
                .map(|s| s.is_empty() || !seen.contains(s))
                .unwrap_or(true);
            if gone && e["源已删除"].as_bool() != Some(true) {
                e["源已删除"] = json!(true);
                e["更新时间"] = json!(now_stamp());
                changed += 1;
            }
        }
    }
    changed
}

/// 源描述可能一条里写了多个问题（用；。换行分隔），拆成单条。
fn split_source_issue(text: &str) -> Vec<String> {
    let raw = text.trim();
    if raw.is_empty() {
        return Vec::new();
    }
    let parts: Vec<String> = raw
        .split(['；', ';', '。', '\n', '\r'])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() <= 1 {
        return vec![raw.to_string()];
    }
    // 太短的片段（如“未配置”）并回上一条，避免拆出残句
    let mut out: Vec<String> = Vec::new();
    for p in parts {
        if p.chars().count() < 4 && !out.is_empty() {
            let last = out.last_mut().unwrap();
            last.push('；');
            last.push_str(&p);
        } else {
            out.push(p);
        }
    }
    if out.is_empty() {
        vec![raw.to_string()]
    } else {
        out
    }
}

// ==================== 源记录 → 台账 ====================

fn fire_record_date(record: &Value) -> String {
    record
        .get("日期")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| valid_date(s))
        .unwrap_or_else(today)
}

pub fn sync_fire_saved(
    st: &AppState,
    project: &str,
    month: &str,
    building: &str,
    record: &Value,
) -> Result<usize, String> {
    let mut ledger = load(st, project)?;
    let n = sync_fire_into(&mut ledger, month, building, record, true);
    save(st, project, &ledger)?;
    Ok(n)
}

/// 批量录入多栋楼后的台账同步：整份台账只加载、保存一次，避免逐栋重复读写。
pub fn sync_fire_batch_saved(
    st: &AppState,
    project: &str,
    month: &str,
    records: &[(String, Value)],
) -> Result<usize, String> {
    let mut ledger = load(st, project)?;
    let mut n = 0;
    for (building, record) in records {
        n += sync_fire_into(&mut ledger, month, building, record, true);
    }
    save(st, project, &ledger)?;
    Ok(n)
}

/// 把一条楼栋记录展开成待同步的源事实。异常自带的 id 是稳定引用；
/// 老数据没有 id 时用内容生成确定性 id，保证多次同步不漂移。
fn fire_source_items(record: &Value, month: &str, building: &str) -> Vec<SourceItem> {
    let rec_date = fire_record_date(record);
    let mut items = Vec::new();
    let systems = record
        .get("系统")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    for sys in systems {
        let sys_name = sys
            .get("名称")
            .and_then(|v| v.as_str())
            .unwrap_or(OTHER_SYSTEM)
            .to_string();
        let anomalies = sys
            .get("异常")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        for a in anomalies {
            let desc = a
                .get("描述")
                .and_then(|v| v.as_str())
                .or_else(|| a.get("类型").and_then(|v| v.as_str()))
                .unwrap_or("")
                .trim()
                .to_string();
            if desc.is_empty() {
                continue;
            }
            let date = a
                .get("日期")
                .and_then(|v| v.as_str())
                .filter(|s| valid_date(s))
                .unwrap_or(&rec_date)
                .to_string();
            let id = a
                .get("id")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    legacy_source_id("fire", month, building, &sys_name, &date, &desc)
                });
            for (i, part) in split_source_issue(&desc).into_iter().enumerate() {
                items.push(SourceItem {
                    source_id: source_ref(&id, i),
                    date: date.clone(),
                    building: building.to_string(),
                    desc: part,
                    system: sys_name.clone(),
                    original: desc.clone(),
                });
            }
        }
    }
    items
}

fn sync_fire_into(
    ledger: &mut Value,
    month: &str,
    building: &str,
    record: &Value,
    mark_deleted: bool,
) -> usize {
    let items = fire_source_items(record, month, building);
    upsert_source_items(
        ledger,
        "楼栋实测",
        "fire",
        month,
        building,
        &items,
        mark_deleted,
    )
}

pub fn sync_tenant_saved(
    st: &AppState,
    project: &str,
    month: &str,
    tenant: &str,
    record: &Value,
) -> Result<usize, String> {
    let mut ledger = load(st, project)?;
    let n = sync_tenant_into(&mut ledger, month, tenant, record, true);
    save(st, project, &ledger)?;
    Ok(n)
}

/// 承租单位改名：台账里对应行的楼宇名称、来源键、来源记录一起改。
/// 改名后、重新同步新名字的记录之前调用；否则按「楼栋+月份」匹配
/// 会认不出旧行，看起来像旧单位被删除、新单位全是新增。
pub fn rename_tenant_entries(
    st: &AppState,
    project: &str,
    old: &str,
    new: &str,
) -> Result<usize, String> {
    move_source_building(st, project, "承租单位", old, new, None)
}

/// 合并楼栋：把源楼栋的台账来源行改到目标楼栋名下，销号日期/整改人/备注保留。
/// `months` 为空表示整个楼栋合并；否则只改指定月份，和合并楼栋的范围一致。
pub fn merge_building_entries(
    st: &AppState,
    project: &str,
    src: &str,
    dst: &str,
    months: Option<&[String]>,
) -> Result<usize, String> {
    move_source_building(st, project, "楼栋实测", src, dst, months)
}

fn move_source_building(
    st: &AppState,
    project: &str,
    source: &str,
    old: &str,
    new: &str,
    months: Option<&[String]>,
) -> Result<usize, String> {
    if old == new {
        return Ok(0);
    }
    let mut ledger = load(st, project)?;
    let mut n = 0;
    for e in entries_mut(&mut ledger).iter_mut() {
        if is_deleted(e)
            || e["来源"].as_str() != Some(source)
            || e["楼宇名称"].as_str() != Some(old)
        {
            continue;
        }
        let month = e["来源月份"].as_str().unwrap_or("").to_string();
        if let Some(ms) = months {
            if !ms.iter().any(|m| m == &month) {
                continue;
            }
        }
        e["楼宇名称"] = json!(new);
        let system = e["来源系统"].as_str().unwrap_or("").to_string();
        let source_id = e["来源ID"].as_str().unwrap_or("").to_string();
        e["来源键"] = json!(source_key(
            if source == "楼栋实测" {
                "fire"
            } else {
                "tenant"
            },
            new,
            &month,
            &system,
            &source_id
        ));
        if let Some(rec) = e.get_mut("来源记录").and_then(|v| v.as_object_mut()) {
            let key = if source == "楼栋实测" {
                "楼栋"
            } else {
                "承租单位"
            };
            rec.insert(key.into(), json!(new));
        }
        e["更新时间"] = json!(now_stamp());
        n += 1;
    }
    if n > 0 {
        save(st, project, &ledger)?;
    }
    Ok(n)
}

/// 把一条承租单位记录展开成待同步的源事实。问题项是字符串数组，
/// 稳定 id 存在与它等长的「问题项ID」数组里（保存时由后端维护）。
fn tenant_source_items(record: &Value, month: &str, tenant: &str) -> Vec<SourceItem> {
    let date = record
        .get("日期")
        .and_then(|v| v.as_str())
        .filter(|s| valid_date(s))
        .map(|s| s.to_string())
        .unwrap_or_else(today);
    let problems = record
        .get("问题项")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let ids = record
        .get("问题项ID")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut items = Vec::new();
    for (idx, p) in problems.iter().enumerate() {
        let Some(text) = p.as_str() else { continue };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        // “上月检查未整改”是状态，不是一条实体隐患；不单独建台账行。
        if strip_meta_prefix(text).is_some() {
            continue;
        }
        let id = ids
            .get(idx)
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| legacy_source_id("tenant", month, tenant, "", &date, text));
        for (i, part) in split_source_issue(text).into_iter().enumerate() {
            items.push(SourceItem {
                source_id: source_ref(&id, i),
                date: date.clone(),
                building: tenant.to_string(),
                desc: part,
                system: String::new(),
                original: text.to_string(),
            });
        }
    }
    items
}

fn sync_tenant_into(
    ledger: &mut Value,
    month: &str,
    tenant: &str,
    record: &Value,
    mark_deleted: bool,
) -> usize {
    let items = tenant_source_items(record, month, tenant);
    upsert_source_items(
        ledger,
        "承租单位",
        "tenant",
        month,
        tenant,
        &items,
        mark_deleted,
    )
}

// ==================== 台账 → 源记录 ====================

fn project_buildings(st: &AppState, project: &str) -> Vec<String> {
    st.load_project(project)
        .ok()
        .and_then(|p| p.get("楼栋").and_then(|v| v.as_array()).cloned())
        .map(|arr| {
            arr.iter()
                .filter_map(|b| {
                    b.get("名称")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

fn project_tenant_units(st: &AppState, project: &str) -> Vec<String> {
    st.load_tenant_base(project)
        .ok()
        .and_then(|p| p.get("承租单位").and_then(|v| v.as_array()).cloned())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

// ==================== 对外操作 ====================

/// 是否来自检查记录（这类条目的问题事实只读）。
fn is_source_kind(src: &str) -> bool {
    src == "楼栋实测" || src == "承租单位"
}

/// 修复历史同步冲突留下的「实测记录还停在旧文本、台账已是新文本」。
///
/// 为什么以台账为准：来源条目的问题描述只能从实测记录保存进入台账，台账里
/// 保存成功的那一次（带 `_字段时间`）就是用户最后一次改描述的时间。旧版本
/// 同步合并「谁长信谁」，用户把描述改短后旧文本被写回实测记录，台账却保住
/// 了新文本。这里按台账把实测记录回填一次，避免用户升级后还要再改一遍。
///
/// 只处理：异常条目还没有修改时间（升级前的老数据）、台账字段时间更晚、
/// 且该异常在台账里唯一对应（没有拆成多条）、描述本身只写了一个问题。
/// 升级后保存过的异常都会带时间，不会再被这里覆盖。
pub fn repair_records_from_ledger(st: &AppState) -> usize {
    let mut fixed = 0;
    for project in st.list_projects() {
        let Ok(ledger) = load(st, &project) else {
            continue;
        };
        let mut by_id: HashMap<String, (String, u64)> = HashMap::new();
        let mut duplicated: HashSet<String> = HashSet::new();
        for e in entries(&ledger) {
            if is_deleted(&e) || e["来源"].as_str() != Some("楼栋实测") {
                continue;
            }
            let Some(id) = e["来源ID"]
                .as_str()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let desc = e["问题描述"].as_str().unwrap_or("").trim().to_string();
            if desc.is_empty() {
                continue;
            }
            let ts = e
                .get(crate::sync2::FIELD_TS)
                .and_then(|m| m.get("问题描述"))
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            if ts == 0 {
                continue;
            }
            if by_id.contains_key(&id) {
                duplicated.insert(id);
            } else {
                by_id.insert(id, (desc, ts));
            }
        }
        if by_id.is_empty() {
            continue;
        }
        for month in st.record_months(&project) {
            let Ok(mut recs) = st.load_record(&project, &month) else {
                continue;
            };
            let mut changed = false;
            for rec in recs.values_mut() {
                let Some(systems) = rec.get_mut("系统").and_then(|x| x.as_array_mut()) else {
                    continue;
                };
                for sys in systems.iter_mut() {
                    let Some(anoms) = sys.get_mut("异常").and_then(|x| x.as_array_mut()) else {
                        continue;
                    };
                    for a in anoms.iter_mut() {
                        let Some(id) = a
                            .get("id")
                            .and_then(|x| x.as_str())
                            .map(|s| s.to_string())
                        else {
                            continue;
                        };
                        if duplicated.contains(&id) {
                            continue;
                        }
                        let Some((desc, ts)) = by_id.get(&id) else {
                            continue;
                        };
                        let cur_ts = a
                            .get(crate::sync2::ITEM_TS)
                            .and_then(|x| x.as_u64())
                            .unwrap_or(0);
                        if cur_ts >= *ts {
                            continue;
                        }
                        let cur = a.get("描述").and_then(|x| x.as_str()).unwrap_or("").trim();
                        if cur.is_empty() || cur == desc {
                            continue;
                        }
                        // 一条异常里写了多个问题时，台账里的描述只是其中一段，
                        // 不能拿它把整句换掉。
                        if split_source_issue(cur).len() != 1 {
                            continue;
                        }
                        a["描述"] = json!(desc);
                        if let Some(o) = a.as_object_mut() {
                            o.insert(crate::sync2::ITEM_TS.into(), json!(*ts));
                        }
                        fixed += 1;
                        changed = true;
                    }
                }
            }
            if changed {
                let _ = st.save_record(&project, &month, &recs);
            }
        }
    }
    fixed
}

/// 台账来源绑定修复结果。启动时只处理确有变化的项目，报告写进
/// `backups/ledger_repair_<时间>/`，方便回查和回滚。
#[derive(Default, Debug, Clone)]
pub struct SourceLinkRepairReport {
    pub projects: usize,
    pub rebound: usize,
    pub merged: usize,
    pub recovered: usize,
    pub details: Vec<String>,
}

impl SourceLinkRepairReport {
    pub fn changed(&self) -> bool {
        self.rebound > 0 || self.merged > 0 || self.recovered > 0
    }

    pub fn summary(&self) -> String {
        format!(
            "台账来源修复：{} 个项目，重绑 {} 条，合并重复 {} 行，补回 {} 条",
            self.projects, self.rebound, self.merged, self.recovered
        )
    }
}

/// 一条源事实在台账里的“标准答案”。修复时按「类型+月份+楼栋/单位」
/// 先认行，再核对来源ID；重复ID只作为辅助线索，不再单独决定归属。
struct RepairOccurrence {
    source: &'static str,
    kind: &'static str,
    month: String,
    building: String,
    item: SourceItem,
}

fn row_stamp(e: &Value) -> &str {
    e.get("更新时间").and_then(|v| v.as_str()).unwrap_or("")
}

/// 某个字段最后一次改动的排序键：优先用「字段时间」，老数据退回更新时间。
fn field_rank(e: &Value, field: &str) -> (u64, String) {
    let ts = e
        .get(crate::sync2::FIELD_TS)
        .and_then(|m| m.get(field))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    (ts, row_stamp(e).to_string())
}

/// 合并重复行时的保留顺序：更新时间晚的优先；同一秒优先已绑来源ID的行。
fn row_rank(e: &Value) -> (String, bool, String) {
    let has_id = e
        .get("来源ID")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    (
        row_stamp(e).to_string(),
        has_id,
        e.get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    )
}

fn apply_occurrence(e: &mut Value, occ: &RepairOccurrence) {
    let item = &occ.item;
    e["发现日期"] = json!(item.date);
    e["楼宇名称"] = json!(item.building);
    e["问题描述"] = json!(item.desc);
    e["来源"] = json!(occ.source);
    e["来源ID"] = json!(item.source_id);
    e["来源月份"] = json!(occ.month);
    e["来源系统"] = json!(item.system);
    e["来源键"] = json!(source_key(
        occ.kind,
        &item.building,
        &occ.month,
        &item.system,
        &item.source_id
    ));
    e["来源记录"] = if occ.kind == "fire" {
        json!({"月份": occ.month, "楼栋": item.building, "系统": item.system})
    } else {
        json!({"月份": occ.month, "承租单位": item.building})
    };
    e["原始数据"] = json!({"源描述": item.original, "源日期": item.date});
    e["源已删除"] = json!(false);
}

/// 合并同一来源条目的多行台账：先按字段挑最近一次非空值，再删掉重复行。
fn merge_duplicate_rows(
    rows: &[Value],
    primary_idx: usize,
    occ: &RepairOccurrence,
    report: &mut SourceLinkRepairReport,
) -> Value {
    let mut primary = rows[primary_idx].clone();
    let before = primary.clone();
    for field in ["销号日期", "维修人员", "备注"] {
        let mut best = String::new();
        let mut best_rank = (0u64, String::new());
        let mut distinct_notes: Vec<String> = Vec::new();
        for e in rows {
            let v = e.get(field).and_then(|x| x.as_str()).unwrap_or("").trim();
            if field == "备注" && !v.is_empty() && !distinct_notes.iter().any(|x| x == v) {
                distinct_notes.push(v.to_string());
            }
            if v.is_empty() {
                continue;
            }
            let rank = field_rank(e, field);
            if best.is_empty() || rank > best_rank {
                best = v.to_string();
                best_rank = rank;
            }
        }
        if !best.is_empty() {
            primary[field] = json!(best);
        }
        if field == "备注" && distinct_notes.len() > 1 {
            let kept = primary[field].as_str().unwrap_or("");
            let others: Vec<&str> = distinct_notes
                .iter()
                .map(|s| s.as_str())
                .filter(|s| *s != kept)
                .collect();
            if !others.is_empty() {
                report.details.push(format!(
                    "合并备注：{} / {} / {}，保留「{}」，未选中的「{}」仍在修复前备份里",
                    occ.source,
                    occ.month,
                    occ.building,
                    kept,
                    others.join("」「")
                ));
            }
        }
    }
    // 创建时间取最早的一条；不把修复时间写成“新创建”。
    let created = rows
        .iter()
        .filter_map(|e| e.get("创建时间").and_then(|v| v.as_str()))
        .filter(|s| !s.is_empty())
        .min()
        .map(|s| s.to_string());
    if let Some(c) = created {
        primary["创建时间"] = json!(c);
    }
    // 字段时间和同步时间取各行的最大值，避免修复把“最后修改”改早。
    let mut fts: serde_json::Map<String, Value> = primary
        .get(crate::sync2::FIELD_TS)
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let mut sync_ts = primary
        .get(crate::sync2::ITEM_TS)
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    for e in rows {
        if let Some(m) = e.get(crate::sync2::FIELD_TS).and_then(|v| v.as_object()) {
            for (k, v) in m {
                let t = v.as_u64().unwrap_or(0);
                let old = fts.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
                if t > old {
                    fts.insert(k.clone(), json!(t));
                }
            }
        }
        sync_ts = sync_ts.max(
            e.get(crate::sync2::ITEM_TS)
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
        );
    }
    if !fts.is_empty() {
        primary[crate::sync2::FIELD_TS] = json!(fts);
    }
    if sync_ts > 0 {
        primary[crate::sync2::ITEM_TS] = json!(sync_ts);
    }
    apply_occurrence(&mut primary, occ);
    if primary != before {
        // 只更新来源/事实字段也算一次修复，但不重复计“合并”。
        primary["更新时间"] = json!(now_stamp());
    }
    primary
}

fn repair_project_source_links(
    st: &AppState,
    project: &str,
    ledger: &mut Value,
    report: &mut SourceLinkRepairReport,
) -> bool {
    let before = ledger.clone();
    // 1) 收集当前实测/承租源记录里的全部“事实”，包括一条描述拆出的多段。
    let mut occs: Vec<RepairOccurrence> = Vec::new();
    for month in st.record_months(project) {
        let Ok(recs) = st.load_record(project, &month) else {
            continue;
        };
        for (building, rec) in recs {
            for item in fire_source_items(&rec, &month, &building) {
                occs.push(RepairOccurrence {
                    source: "楼栋实测",
                    kind: "fire",
                    month: month.clone(),
                    building: building.clone(),
                    item,
                });
            }
        }
    }
    for month in st.tenant_record_months(project) {
        let Ok(recs) = st.load_tenant_record(project, &month) else {
            continue;
        };
        for (tenant, rec) in recs {
            for item in tenant_source_items(&rec, &month, &tenant) {
                occs.push(RepairOccurrence {
                    source: "承租单位",
                    kind: "tenant",
                    month: month.clone(),
                    building: tenant.clone(),
                    item,
                });
            }
        }
    }
    if occs.is_empty() {
        return false;
    }

    let entries = entries_mut(ledger);
    // 已删除的台账行是用户主动删的，修复不能把它们复活；补行前先记下来。
    let deleted_sources: Vec<Value> = entries
        .iter()
        .filter(|e| is_deleted(e) && is_source_kind(e["来源"].as_str().unwrap_or("")))
        .cloned()
        .collect();

    // 2) 把现有台账行对到源事实上。来源ID只在一个楼栋/单位内有效，
    //    因此先按「类型+月份+楼栋+ID」找，再看描述；重复行都落到同一条事实上。
    let mut occ_rows: Vec<Vec<usize>> = vec![Vec::new(); occs.len()];
    for (ri, e) in entries.iter().enumerate() {
        if is_deleted(e) {
            continue;
        }
        let source = e["来源"].as_str().unwrap_or("");
        if !is_source_kind(source) {
            continue;
        }
        let kind = if source == "楼栋实测" {
            "fire"
        } else {
            "tenant"
        };
        let month = e["来源月份"].as_str().unwrap_or("");
        let building = e["楼宇名称"].as_str().unwrap_or("");
        let sid = e["来源ID"].as_str().unwrap_or("").trim();
        let desc = e["问题描述"].as_str().unwrap_or("").trim();
        let original = e["原始数据"]["源描述"].as_str().unwrap_or("").trim();
        let mut pick: Option<usize> = None;
        if !sid.is_empty() {
            let mut cands: Vec<usize> = occs
                .iter()
                .enumerate()
                .filter(|(_, o)| {
                    o.kind == kind
                        && o.month == month
                        && o.building == building
                        && o.item.source_id == sid
                })
                .map(|(i, _)| i)
                .collect();
            cands.sort_by_key(|i| occ_rows[*i].len());
            pick = cands
                .iter()
                .copied()
                .find(|i| occs[*i].item.desc == desc)
                .or_else(|| cands.first().copied());
        }
        if pick.is_none() {
            // 老台账没有来源ID，或旧迁移把ID算到了别的单位；按同月同楼同描述补绑。
            let mut cands: Vec<usize> = occs
                .iter()
                .enumerate()
                .filter(|(_, o)| {
                    o.kind == kind
                        && o.month == month
                        && o.building == building
                        && (o.item.desc == desc
                            || o.item.original == desc
                            || (!original.is_empty() && o.item.original == original))
                })
                .map(|(i, _)| i)
                .collect();
            cands.sort_by_key(|i| occ_rows[*i].len());
            pick = cands.first().copied();
        }
        if let Some(oi) = pick {
            occ_rows[oi].push(ri);
        }
    }

    // 3) 有行：核对/补绑来源信息；重复行合并。没行：补一条来源行。
    let mut remove: HashSet<usize> = HashSet::new();
    let mut used_ids: HashSet<String> = entries
        .iter()
        .filter_map(|e| e.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .collect();
    for (oi, rows) in occ_rows.iter().enumerate() {
        let occ = &occs[oi];
        if rows.is_empty() {
            // 用户主动删过这条，尊重删除，不补回来。
            let already_deleted = deleted_sources.iter().any(|e| {
                e["来源"].as_str() == Some(occ.source)
                    && e["来源月份"].as_str() == Some(occ.month.as_str())
                    && e["楼宇名称"].as_str() == Some(occ.building.as_str())
                    && (e["来源ID"].as_str() == Some(occ.item.source_id.as_str())
                        || e["问题描述"].as_str() == Some(occ.item.desc.as_str()))
            });
            if already_deleted {
                continue;
            }
            let mut entry = occ.item.to_entry(occ.source, occ.kind, &occ.month);
            let mut h: u64 = 0xcbf29ce484222325;
            let key = format!(
                "{}|{}|{}|{}|{}",
                occ.kind, occ.month, occ.building, occ.item.source_id, occ.item.desc
            );
            for b in key.as_bytes() {
                h ^= *b as u64;
                h = h.wrapping_mul(0x100000001b3);
            }
            let mut id = format!("lg_fix_{h:016x}");
            let mut n = 2;
            while used_ids.contains(&id) {
                id = format!("lg_fix_{h:016x}_{n}");
                n += 1;
            }
            used_ids.insert(id.clone());
            entry["id"] = json!(id);
            entry["创建时间"] = json!(now_stamp());
            entry["更新时间"] = json!(now_stamp());
            entries.push(entry);
            report.recovered += 1;
            report.details.push(format!(
                "补回台账：{} / {} / {} / {}",
                occ.source, occ.month, occ.building, occ.item.desc
            ));
            continue;
        }

        let primary_idx = rows
            .iter()
            .copied()
            .max_by_key(|ri| row_rank(&entries[*ri]))
            .unwrap_or(rows[0]);
        let old = entries[primary_idx].clone();
        let merged = merge_duplicate_rows(
            &rows
                .iter()
                .map(|ri| entries[*ri].clone())
                .collect::<Vec<_>>(),
            rows.iter().position(|ri| *ri == primary_idx).unwrap_or(0),
            occ,
            report,
        );
        let rebind_changed = old["来源ID"].as_str() != Some(occ.item.source_id.as_str())
            || old["来源月份"].as_str() != Some(occ.month.as_str())
            || old["楼宇名称"].as_str() != Some(occ.building.as_str())
            || old["来源键"].as_str() != merged["来源键"].as_str();
        entries[primary_idx] = merged;
        if rebind_changed {
            report.rebound += 1;
        }
        for ri in rows {
            if *ri != primary_idx {
                remove.insert(*ri);
                report.merged += 1;
            }
        }
    }

    if !remove.is_empty() {
        let mut out = Vec::with_capacity(entries.len().saturating_sub(remove.len()));
        for (i, e) in std::mem::take(entries).into_iter().enumerate() {
            if !remove.contains(&i) {
                out.push(e);
            }
        }
        *entries = out;
    }

    let changed = *ledger != before;
    if changed {
        report.projects += 1;
    }
    changed
}

/// 启动时修复旧版遗留的台账来源绑定：
/// - 来源ID 是旧“内容哈希”时，不同楼栋/单位可能撞车；
/// - 老台账没有来源ID，或同一来源被建成了多行；
/// - 源记录有、台账却缺行。
///
/// 只改台账，不动实测/承租源记录；先备份到 `backups/ledger_repair_<时间>/`。
/// 可重复执行：修好后再跑不会产生新变化。
pub fn repair_source_links(st: &AppState) -> SourceLinkRepairReport {
    let mut report = SourceLinkRepairReport::default();
    let mut backup_dir: Option<PathBuf> = None;
    let stamp = now_stamp();
    for project in st.list_projects() {
        let path = ledger_path(st, &project);
        if !path.exists() {
            continue;
        }
        let Ok(mut ledger) = load(st, &project) else {
            report
                .details
                .push(format!("项目「{project}」台账读取失败，跳过"));
            continue;
        };
        if !repair_project_source_links(st, &project, &mut ledger, &mut report) {
            continue;
        }
        let dir = backup_dir.get_or_insert_with(|| {
            let base = st.root.join("backups");
            let mut dir = base.join(format!("ledger_repair_{stamp}"));
            let mut n = 2;
            while dir.exists() {
                dir = base.join(format!("ledger_repair_{stamp}_{n}"));
                n += 1;
            }
            dir
        });
        let _ = std::fs::create_dir_all(&*dir);
        let _ = std::fs::copy(
            &path,
            dir.join(format!("{}.json", AppState::safe(&project))),
        );
        if let Err(e) = save(st, &project, &ledger) {
            report
                .details
                .push(format!("项目「{project}」保存失败：{e}"));
        }
    }
    if let Some(dir) = backup_dir {
        let mut text = format!("{}\n\n", report.summary());
        if report.details.is_empty() {
            text.push_str("没有需要逐条说明的改动。\n");
        } else {
            for d in &report.details {
                text.push_str(d);
                text.push('\n');
            }
        }
        let _ = std::fs::write(dir.join("report.txt"), text);
    }
    report
}

/// 保存一条台账条目。
///
/// 来源条目的「发现日期 / 楼宇名称 / 楼层 / 问题描述」由源记录决定，这里强制沿用
/// 旧值，只允许修改「销号日期 / 维修人员 / 备注」——台账永远不会改写检查时的原始
/// 记录。手工 / Excel 条目没有源记录，字段仍可自由编辑。
pub fn save_entry(st: &AppState, project: &str, input: &Value) -> Result<Value, String> {
    st.load_project(project)?;
    let mut ledger = load(st, project)?;
    let id = input
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let old = if id.is_empty() {
        None
    } else {
        entries(&ledger)
            .into_iter()
            .find(|e| e["id"].as_str() == Some(id.as_str()))
    };
    let mut entry = normalize_entry(input, false)?;
    if let Some(o) = &old {
        // 保留创建时间
        if let Some(v) = o.get("创建时间") {
            entry["创建时间"] = v.clone();
        }
        let src = o["来源"].as_str().unwrap_or("");
        if is_source_kind(src) {
            // 来源事实字段 + 来源标记全部沿用旧值，客户端改什么都不生效。
            for k in [
                "发现日期",
                "楼宇名称",
                "问题描述",
                "来源",
                "来源ID",
                "来源键",
                "来源月份",
                "来源系统",
                "来源记录",
                "原始数据",
                "源已删除",
            ] {
                entry[k] = o.get(k).cloned().unwrap_or(json!(""));
            }
        } else if entry["来源"].as_str().unwrap_or("").is_empty() {
            entry["来源"] = o["来源"].clone();
        }
    } else {
        // 新建条目只能落成手工 / Excel 导入；不允许凭空伪造「来源条目」。
        if is_source_kind(entry["来源"].as_str().unwrap_or("")) {
            entry["来源"] = json!("手工");
        }
        for k in [
            "来源ID",
            "来源键",
            "来源月份",
            "来源系统",
            "来源记录",
            "原始数据",
        ] {
            entry[k] = json!("");
        }
        entry["源已删除"] = json!(false);
    }
    // 字段锁定后重新校验一次销号日期，避免用客户端传来的假日期绕过校验。
    let date = entry["发现日期"].as_str().unwrap_or("");
    let close = entry["销号日期"].as_str().unwrap_or("");
    if !close.is_empty() && close < date {
        return Err("销号日期不能早于发现日期".into());
    }
    let entries = entries_mut(&mut ledger);
    if let Some(i) = entries.iter().position(|e| e["id"] == entry["id"]) {
        let created = entries[i].get("创建时间").cloned();
        entries[i] = entry.clone();
        if let Some(c) = created {
            entries[i]["创建时间"] = c;
        }
    } else {
        entries.push(entry.clone());
    }
    save(st, project, &ledger)?;
    Ok(entry)
}

/// 删除台账条目：只做软删除（已删除=true），永远不碰源记录。
pub fn delete_entries(st: &AppState, project: &str, ids: &[String]) -> Result<usize, String> {
    let mut ledger = load(st, project)?;
    let mut n = 0;
    for e in entries_mut(&mut ledger).iter_mut() {
        if ids.iter().any(|id| e["id"].as_str() == Some(id.as_str())) && !is_deleted(e) {
            e["已删除"] = json!(true);
            e["删除时间"] = json!(now_stamp());
            e["更新时间"] = json!(now_stamp());
            n += 1;
        }
    }
    save(st, project, &ledger)?;
    Ok(n)
}

pub fn batch_patch(
    st: &AppState,
    project: &str,
    ids: &[String],
    patch: &Value,
) -> Result<usize, String> {
    let mut ledger = load(st, project)?;
    let mut n = 0;
    for e in entries_mut(&mut ledger).iter_mut() {
        if is_deleted(e) || !ids.iter().any(|id| e["id"].as_str() == Some(id.as_str())) {
            continue;
        }
        for k in ["销号日期", "维修人员", "备注"] {
            if let Some(v) = patch.get(k).and_then(|v| v.as_str()) {
                let v = clean_text(v, if k == "备注" { 1000 } else { 120 });
                if k == "销号日期" && !v.is_empty() && !valid_date(&v) {
                    return Err("销号日期格式不正确（应为 YYYY-MM-DD）".into());
                }
                e[k] = json!(v);
            }
        }
        e["手工修改"] = json!(true);
        e["更新时间"] = json!(now_stamp());
        n += 1;
    }
    save(st, project, &ledger)?;
    Ok(n)
}

pub fn import_rows(st: &AppState, project: &str, rows: &[Value]) -> Result<Value, String> {
    st.load_project(project)?;
    let mut ledger = load(st, project)?;
    let mut added = 0;
    let mut merged = 0;
    let mut skipped = 0;
    let mut errors: Vec<String> = Vec::new();
    for (i, raw) in rows.iter().enumerate() {
        let row_no = raw
            .get("_行号")
            .and_then(|v| v.as_u64())
            .unwrap_or((i + 1) as u64);
        let mut input = raw.clone();
        if input
            .get("来源")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .is_empty()
        {
            input["来源"] = json!("Excel导入");
        }
        if input.get("原始数据").is_none() {
            input["原始数据"] = json!({"Excel行号": row_no, "原始描述": raw.get("问题描述").cloned().unwrap_or(json!(""))});
        }
        // 楼层列已废弃：旧导入表若还带「楼层」列且描述里没写楼层，
        // 先并进描述开头，保证位置信息不丢。
        let raw_floor = input
            .get("楼层")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let desc = input
            .get("问题描述")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if !raw_floor.is_empty() && extract_floor(&desc).is_empty() {
            let prefix = display_floor(&raw_floor);
            if !prefix.is_empty() {
                input["问题描述"] = json!(format!("{prefix}{desc}"));
            }
        }
        input.as_object_mut().map(|o| o.remove("楼层"));
        let entry = match normalize_entry(&input, true) {
            Ok(e) => e,
            Err(e) => {
                skipped += 1;
                if errors.len() < 20 {
                    errors.push(format!("第 {row_no} 行：{e}"));
                }
                continue;
            }
        };
        let entries = entries_mut(&mut ledger);
        if let Some(idx) = find_duplicate(entries, &entry) {
            let old = entries[idx].clone();
            entries[idx] = merge_entry(old, &entry);
            merged += 1;
        } else {
            entries.push(entry);
            added += 1;
        }
    }
    save(st, project, &ledger)?;
    Ok(json!({
        "新增": added,
        "合并": merged,
        "跳过": skipped,
        "总行数": rows.len(),
        "错误": errors,
    }))
}

pub fn mark_fire_source_deleted(
    st: &AppState,
    project: &str,
    month: &str,
    building: &str,
) -> Result<usize, String> {
    let mut ledger = load(st, project)?;
    let mut n = 0;
    for e in entries_mut(&mut ledger).iter_mut() {
        if is_deleted(e) || e["来源"].as_str() != Some("楼栋实测") {
            continue;
        }
        if e["来源月份"].as_str() == Some(month)
            && e["楼宇名称"].as_str() == Some(building)
            && e["源已删除"].as_bool() != Some(true)
        {
            e["源已删除"] = json!(true);
            e["更新时间"] = json!(now_stamp());
            n += 1;
        }
    }
    save(st, project, &ledger)?;
    Ok(n)
}

pub fn mark_tenant_source_deleted(
    st: &AppState,
    project: &str,
    month: &str,
    tenant: &str,
) -> Result<usize, String> {
    let mut ledger = load(st, project)?;
    let mut n = 0;
    for e in entries_mut(&mut ledger).iter_mut() {
        if is_deleted(e) || e["来源"].as_str() != Some("承租单位") {
            continue;
        }
        if e["来源月份"].as_str() == Some(month)
            && e["楼宇名称"].as_str() == Some(tenant)
            && e["源已删除"].as_bool() != Some(true)
        {
            e["源已删除"] = json!(true);
            e["更新时间"] = json!(now_stamp());
            n += 1;
        }
    }
    save(st, project, &ledger)?;
    Ok(n)
}

pub fn export_xlsx(
    st: &AppState,
    project: &str,
    ids: &[String],
    task: Option<&str>,
) -> Result<Value, String> {
    let _export_guard = st.lock_exports();
    st.export_task_report(task, 10, "正在读取台账数据");
    let rows = export_rows(st, project, ids)?;
    if rows.is_empty() {
        return Err("当前筛选没有可导出的数据".into());
    }
    let proj = st.load_project(project).unwrap_or_else(|_| json!({}));
    let pname = proj
        .get("项目名称")
        .and_then(|v| v.as_str())
        .unwrap_or(project);
    let out_dir = st.outputs_dir();
    let out_path = out_dir.join(format!(
        "{}隐患台账_{}.xlsx",
        AppState::safe(pname),
        crate::api_now_stamp()
    ));
    st.export_task_report(task, 45, &format!("正在写入 Excel（{} 条）", rows.len()));
    crate::xlsx::write_ledger(&out_path, &rows)?;
    st.export_task_report(task, 92, "正在完成文件");
    Ok(json!({
        "filename": out_path.file_name().map(|n| n.to_string_lossy().to_string()),
        "path": crate::docgen::download_url(&out_path, &st.root),
        "size": std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0),
    }))
}

pub fn export_rows(st: &AppState, project: &str, ids: &[String]) -> Result<Vec<Value>, String> {
    let ledger = load(st, project)?;
    let all = entries(&ledger);
    let map: HashMap<&str, &Value> = all
        .iter()
        .filter_map(|e| e["id"].as_str().map(|id| (id, e)))
        .collect();
    let mut out = Vec::new();
    for id in ids {
        if let Some(e) = map.get(id.as_str()) {
            let mut row = json!({});
            for f in FIELDS {
                row[f] = e.get(f).cloned().unwrap_or(json!(""));
            }
            out.push(row);
        }
    }
    Ok(out)
}

/// 项目里的销号人员名单。优先用人库数组；老项目没有时从「维保人员」文本拆分。
pub fn staff_library(st: &AppState, project: &str) -> Vec<String> {
    let Ok(p) = st.load_project(project) else {
        return Vec::new();
    };
    if let Some(arr) = p.get("人员库").and_then(|v| v.as_array()) {
        let list: Vec<String> = arr
            .iter()
            .filter_map(|x| x.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !list.is_empty() {
            return list;
        }
    }
    p.get("维保人员")
        .and_then(|v| v.as_str())
        .map(|s| {
            s.split(|c: char| c.is_whitespace() || matches!(c, '、' | ',' | '，' | '/'))
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

pub fn meta(st: &AppState, project: &str, ledger: &Value) -> Value {
    let buildings = project_buildings(st, project);
    let tenants = project_tenant_units(st, project);
    let staff = staff_library(st, project);
    let mut systems: Vec<String> = Vec::new();
    for e in entries(ledger) {
        if let Some(s) = e["来源系统"].as_str().filter(|s| !s.is_empty()) {
            if !systems.iter().any(|x| x == s) {
                systems.push(s.to_string());
            }
        }
    }
    json!({
        "楼栋": buildings,
        "承租单位": tenants,
        // 人员库 = 可多选的销号人员名单；维修人员 保留给旧前端兼容。
        "人员库": staff,
        "维修人员": staff,
        "系统": systems,
    })
}

/// 给前端用的完整台账：记录 + 元数据 + 统计。
pub fn payload(st: &AppState, project: &str) -> Result<Value, String> {
    let ledger = load(st, project)?;
    let rows = entries(&ledger);
    let meta = meta(st, project, &ledger);
    let total = rows.len();
    let closed = rows
        .iter()
        .filter(|e| !e["销号日期"].as_str().unwrap_or("").is_empty())
        .count();
    let source_deleted = rows
        .iter()
        .filter(|e| e["源已删除"].as_bool() == Some(true))
        .count();
    let month = month_of(&today());
    let this_month = rows
        .iter()
        .filter(|e| {
            e["发现日期"]
                .as_str()
                .map(|d| d.starts_with(&month))
                .unwrap_or(false)
        })
        .count();
    Ok(json!({
        "记录": rows,
        "元数据": meta,
        "统计": {
            "总数": total,
            "已销号": closed,
            "未销号": total.saturating_sub(closed),
            "本月新增": this_month,
            "源记录已删除": source_deleted,
        }
    }))
}

// ==================== 测试 ====================

#[cfg(test)]
mod tests {
    use super::*;

    /// 台账保存只给真正变化的字段记修改时间；同步靠它判断某个字段是哪台改的。
    /// 存量条目（没有字段时间）第一次改备注时，只有备注得到时间，别的字段不补。
    #[test]
    fn save_records_field_times_only_for_changed_fields() {
        let dir = crate::testutil::temp_dir("ledger-mark");
        let st = crate::store::AppState::new(dir.clone());
        let project = "字段时间测试";
        let v = json!({"版本": 1, "记录": [{
            "id":"a","发现日期":"2026-12-01","楼宇名称":"1号楼",
            "问题描述":"灭火器过期","销号日期":"","维修人员":"","备注":"v1",
            "更新时间":"20261205_100000"
        }]});
        // 模拟升级前的存量文件：没有 _字段时间
        AppState::write_json_atomic(&ledger_path(&st, project), &v).unwrap();
        let legacy = load(&st, project).unwrap();
        save(&st, project, &legacy).unwrap();
        let same = load(&st, project).unwrap();
        assert!(
            same["记录"][0].get(crate::sync2::FIELD_TS).is_none(),
            "内容没变时不能凭空补字段时间"
        );

        // 只改备注：只有备注得到修改时间
        let mut changed = same.clone();
        changed["记录"][0]["备注"] = json!("v2");
        save(&st, project, &changed).unwrap();
        let after = load(&st, project).unwrap();
        let fts = after["记录"][0][crate::sync2::FIELD_TS]
            .as_object()
            .expect("改过备注后应有字段时间");
        assert!(fts.contains_key("备注"));
        assert!(!fts.contains_key("问题描述"), "没改的字段不应打时间");
        let note_t = fts["备注"].as_u64().unwrap();
        assert!(note_t > 0);

        // 原样再保存：字段时间不变
        save(&st, project, &after).unwrap();
        let again = load(&st, project).unwrap();
        assert_eq!(
            again["记录"][0][crate::sync2::FIELD_TS],
            after["记录"][0][crate::sync2::FIELD_TS]
        );

        // 清空备注：值变空，修改时间刷新（清空也要算一次修改）
        let mut cleared = again.clone();
        cleared["记录"][0]["备注"] = json!("");
        save(&st, project, &cleared).unwrap();
        let cleared = load(&st, project).unwrap();
        assert_eq!(cleared["记录"][0]["备注"], "");
        assert!(
            cleared["记录"][0][crate::sync2::FIELD_TS]["备注"]
                .as_u64()
                .unwrap()
                >= note_t
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn floor_and_similarity_helpers() {
        assert_eq!(
            norm_text("一层西门安全出口灯具故障"),
            "西门安全出口灯具故障"
        );
        assert_eq!(norm_text("地下一层阀组间"), "b1阀组间");
        assert!(similarity("试验消火栓静水压力不足", "试验消火栓静水压力不足") > 0.99);
        assert_eq!(extract_floor("1F西门安全出口灯具脱落"), "1F");
        assert_eq!(extract_floor("一层西门安全出口灯具脱落"), "1F");
    }

    #[test]
    fn exact_duplicate_is_merged() {
        let mut entries = vec![json!({
            "id":"a","发现日期":"2026-08-08","楼宇名称":"创新楼",
            "问题描述":"全楼灭火器过期","销号日期":"2026-09-19","维修人员":"采购中标方","备注":"已更换",
            "来源":"Excel导入"
        })];
        let incoming = json!({
            "发现日期":"2026-08-10","楼宇名称":"创新楼",
            "问题描述":"全楼灭火器过期","销号日期":"2026-09-19","维修人员":"采购中标方","备注":"已更换",
            "来源":"Excel导入"
        });
        assert!(find_duplicate(&entries, &incoming).is_some());
        let idx = find_duplicate(&entries, &incoming).unwrap();
        entries[idx] = merge_entry(entries[idx].clone(), &incoming);
        assert_eq!(entries[idx]["发现日期"], "2026-08-08");
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn different_floor_in_desc_is_not_merged() {
        let entries = vec![json!({
            "id":"a","发现日期":"2026-08-03","楼宇名称":"博学楼",
            "问题描述":"3F应急照明灯具工作异常","来源":"Excel导入"
        })];
        let incoming = json!({
            "发现日期":"2026-08-03","楼宇名称":"博学楼",
            "问题描述":"2F西连廊应急照明灯具工作异常","来源":"Excel导入"
        });
        // 描述位置不同（3F vs 2F西连廊）→ 不合并
        assert!(find_duplicate(&entries, &incoming).is_none());
    }

    #[test]
    fn same_inspection_cross_source_merges() {
        let entries = vec![json!({
            "id":"a","发现日期":"2026-10-19","楼宇名称":"4#公寓",
            "问题描述":"风机测试有反馈但风机未启动","来源":"楼栋实测","来源键":"fire|x"
        })];
        let incoming = json!({
            "发现日期":"2026-10-19","楼宇名称":"4#公寓",
            "问题描述":"排烟风机测试有反馈但风机未启动","来源":"Excel导入"
        });
        assert!(find_duplicate(&entries, &incoming).is_some());
    }

    #[test]
    fn recurring_different_date_is_not_merged() {
        let entries = vec![json!({
            "id":"a","发现日期":"2026-09-21","楼宇名称":"西看台",
            "问题描述":"大厅疏散指示灯脱落","来源":"Excel导入"
        })];
        let incoming = json!({
            "发现日期":"2026-10-24","楼宇名称":"西看台",
            "问题描述":"大厅疏散指示灯具脱落","来源":"Excel导入"
        });
        assert!(find_duplicate(&entries, &incoming).is_none());
    }

    #[test]
    fn tenant_floor_prefix_and_meta() {
        assert!(strip_meta_prefix("上月检查的异常项未整改").is_some());
    }

    #[test]
    fn location_and_quantity_conflicts_are_not_merged() {
        let base = json!({
            "id":"a","发现日期":"2026-11-27","楼宇名称":"新食堂",
            "问题描述":"1F南门缺少安全出口灯具","来源":"承租单位","来源键":"tenant|x"
        });
        let incoming = json!({
            "发现日期":"2026-11-27","楼宇名称":"新食堂",
            "问题描述":"1F西门安全出口灯具脱落","来源":"承租单位"
        });
        assert!(find_duplicate(&[base], &incoming).is_none());

        let base2 = json!({
            "id":"b","发现日期":"2026-11-27","楼宇名称":"新食堂",
            "问题描述":"1F冷藏室门口消火栓内2具灭火器","来源":"承租单位"
        });
        let incoming2 = json!({
            "发现日期":"2026-11-27","楼宇名称":"新食堂",
            "问题描述":"1F东北角消火栓内2具灭火器","来源":"承租单位"
        });
        assert!(find_duplicate(&[base2], &incoming2).is_none());

        let base3 = json!({
            "id":"c","发现日期":"2026-11-27","楼宇名称":"老食堂",
            "问题描述":"2F北走道消火栓内2具灭火器","来源":"承租单位"
        });
        let incoming3 = json!({
            "发现日期":"2026-11-27","楼宇名称":"老食堂",
            "问题描述":"2F北走道中间消火栓内1具灭火器","来源":"承租单位"
        });
        assert!(find_duplicate(&[base3], &incoming3).is_none());
    }

    #[test]
    fn roof_test_hydrant_merges_with_top_floor() {
        let base = json!({
            "id":"a","发现日期":"2026-11-14","楼宇名称":"3#公寓",
            "问题描述":"楼顶试验消火栓无接头已修复","来源":"楼栋实测","来源键":"fire|x"
        });
        let incoming = json!({
            "发现日期":"2026-11-14","楼宇名称":"3#公寓",
            "问题描述":"楼顶试验消火栓接口缺失","来源":"Excel导入"
        });
        // 楼层列已删除，位置语义写在描述里；描述足够接近仍合并
        assert!(find_duplicate(&[base], &incoming).is_some());
    }

    #[test]
    fn stricter_location_guards_keep_distinct_items() {
        let a = json!({
            "id":"a","发现日期":"2026-08-03","楼宇名称":"博学楼",
            "问题描述":"博学楼A栋2F西连廊一具应急照明灯具工作异常","来源":"Excel导入"
        });
        let b = json!({
            "发现日期":"2026-08-03","楼宇名称":"博学楼",
            "问题描述":"博学楼B栋2F西连廊一具应急照明灯具工作异常","来源":"Excel导入"
        });
        assert!(find_duplicate(&[a], &b).is_none());

        let c = json!({
            "id":"c","发现日期":"2026-11-29","楼宇名称":"求是楼",
            "问题描述":"北楼2F报告厅内疏散指示灯脱落","来源":"Excel导入"
        });
        let d = json!({
            "发现日期":"2026-11-29","楼宇名称":"求是楼",
            "问题描述":"北楼2F报告厅南墙疏散指示灯脱落导致线路断开","来源":"Excel导入"
        });
        assert!(find_duplicate(&[c], &d).is_none());

        let e = json!({
            "id":"e","发现日期":"2026-08-26","楼宇名称":"创新楼",
            "问题描述":"工会驿站 楼梯口处消火栓箱内消防水带、消防水枪头缺失","来源":"Excel导入"
        });
        let f = json!({
            "发现日期":"2026-08-26","楼宇名称":"创新楼",
            "问题描述":"工会驿站 东楼梯口处消火栓箱内消防水带、消防水枪头缺失","来源":"Excel导入"
        });
        assert!(find_duplicate(&[e], &f).is_none());
    }

    #[test]
    fn fan_synonym_merges_same_event() {
        let base = json!({
            "id":"a","发现日期":"2026-10-20","楼宇名称":"博学楼",
            "问题描述":"博学楼C西侧风机手动测试未启动","来源":"楼栋实测","来源键":"fire|x"
        });
        let incoming = json!({
            "发现日期":"2026-10-20","楼宇名称":"博学楼",
            "问题描述":"C西侧排烟风机手动测试未启动","来源":"Excel导入"
        });
        assert!(find_duplicate(&[base], &incoming).is_some());
    }

    #[test]
    fn floor_two_and_two_f_merge_same_event() {
        let base = json!({
            "id":"a","发现日期":"2026-11-15","楼宇名称":"新风雨操场",
            "问题描述":"2F2027室排烟口连接处损坏","来源":"楼栋实测","来源键":"fire|x"
        });
        let incoming = json!({
            "发现日期":"2026-11-15","楼宇名称":"新风雨操场",
            "问题描述":"2027房间排烟机排烟口软连接破损","来源":"Excel导入"
        });
        assert!(find_duplicate(&[base], &incoming).is_some());
    }

    #[test]
    fn damage_synonyms_merge_same_event() {
        let base = json!({
            "id":"a","发现日期":"2026-10-21","楼宇名称":"11#公寓",
            "问题描述":"部分消火栓箱玻璃损坏","来源":"楼栋实测","来源键":"fire|x"
        });
        let incoming = json!({
            "发现日期":"2026-10-21","楼宇名称":"11#公寓",
            "问题描述":"消火栓箱小玻璃破碎","来源":"Excel导入"
        });
        assert!(find_duplicate(&[base], &incoming).is_some());
    }

    #[test]
    fn source_records_are_read_only_from_ledger() {
        use std::collections::BTreeMap;
        let root = crate::testutil::temp_dir("ledger-it");
        let st = AppState::new(root.clone());
        st.save_project(
            "测试项目",
            &json!({
                "项目名称":"测试项目",
                "维保人员":"张三 李四",
                "人员库":["谢赛赛","刘通"],
                "楼栋":[{"名称":"1#楼","系统":[{"名称":"消火栓系统"}]}]
            }),
        )
        .unwrap();
        st.save_tenant_base("测试项目", &json!({"承租单位":["老食堂"], "检查问题项":[]}))
            .unwrap();

        // 1) 实测记录保存 → 台账自动出现，带来源ID
        let mut recs: BTreeMap<String, Value> = BTreeMap::new();
        recs.insert(
            "1#楼".to_string(),
            json!({
                "日期":"2026-12-01","照片":[],
                "系统":[{"名称":"消火栓系统","状态":"部分异常","异常":[
                    {"id":"an_a","描述":"2F灭火器过期","楼层":"2F"}
                ]}]
            }),
        );
        st.save_record("测试项目", "2026-12", &recs).unwrap();
        sync_fire_saved(&st, "测试项目", "2026-12", "1#楼", &recs["1#楼"]).unwrap();
        let row = entries(&load(&st, "测试项目").unwrap())
            .into_iter()
            .find(|e| e["问题描述"] == "2F灭火器过期")
            .expect("实测记录应同步出台账行");
        assert_eq!(row["来源"], "楼栋实测");
        assert_eq!(row["来源ID"], "an_a");
        let row_id = row["id"].as_str().unwrap().to_string();

        // 2) 台账只改销号三字段，同时试图篡改描述 → 事实字段一律不生效
        let saved = save_entry(
            &st,
            "测试项目",
            &json!({
                "id": row_id,
                "发现日期":"2026-12-01","楼宇名称":"1#楼",
                "问题描述":"被篡改的描述",
                "销号日期":"2026-12-02","维修人员":"谢赛赛、刘通","备注":"已更换"
            }),
        )
        .unwrap();
        assert_eq!(saved["问题描述"], "2F灭火器过期");
        assert_eq!(saved["销号日期"], "2026-12-02");
        assert_eq!(saved["维修人员"], "谢赛赛、刘通");

        // 3) 台账编辑绝未写回源记录
        let recs2 = st.load_record("测试项目", "2026-12").unwrap();
        assert_eq!(recs2["1#楼"]["系统"][0]["异常"][0]["描述"], "2F灭火器过期");

        // 4) 源里改描述（同 id）→ 台账同一行更新，销号信息保留
        let mut recs3 = recs2.clone();
        recs3.get_mut("1#楼").unwrap().get_mut("系统").unwrap()[0]["异常"][0]["描述"] =
            json!("2F灭火器过期已收走");
        st.save_record("测试项目", "2026-12", &recs3).unwrap();
        sync_fire_saved(&st, "测试项目", "2026-12", "1#楼", &recs3["1#楼"]).unwrap();
        let rows = entries(&load(&st, "测试项目").unwrap());
        let row2 = rows
            .iter()
            .find(|e| e["id"].as_str() == Some(row_id.as_str()))
            .expect("应按来源ID原地更新同一行");
        assert_eq!(row2["问题描述"], "2F灭火器过期已收走");
        assert_eq!(row2["销号日期"], "2026-12-02");
        assert_eq!(row2["维修人员"], "谢赛赛、刘通");
        assert_eq!(
            rows.iter().filter(|e| e["来源"] == "楼栋实测").count(),
            1,
            "源里改描述不应复制成两行"
        );

        // 5) 删除台账条目 → 源记录原样保留
        delete_entries(&st, "测试项目", std::slice::from_ref(&row_id)).unwrap();
        let recs4 = st.load_record("测试项目", "2026-12").unwrap();
        assert_eq!(
            recs4["1#楼"]["系统"][0]["异常"][0]["描述"],
            "2F灭火器过期已收走"
        );

        // 6) 承租单位：异常保存后同步；改成正常清空问题项 → 台账标源已删除
        let mut trs: BTreeMap<String, Value> = BTreeMap::new();
        trs.insert(
            "老食堂".to_string(),
            json!({
                "日期":"2026-12-02","状态":"异常","问题项":["1F灭火器过期"],
                "问题项ID":["q1"],"整改建议":"","整改建议来源":"auto","照片":[]
            }),
        );
        st.save_tenant_record("测试项目", "2026-12", &trs).unwrap();
        sync_tenant_saved(&st, "测试项目", "2026-12", "老食堂", &trs["老食堂"]).unwrap();
        let trow = entries(&load(&st, "测试项目").unwrap())
            .into_iter()
            .find(|e| e["来源"] == "承租单位")
            .unwrap();
        assert_eq!(trow["来源ID"], "q1");

        let mut trs2 = trs.clone();
        {
            let rec = trs2.get_mut("老食堂").unwrap();
            rec["状态"] = json!("正常");
            rec["问题项"] = json!([]);
            rec["问题项ID"] = json!([]);
        }
        st.save_tenant_record("测试项目", "2026-12", &trs2).unwrap();
        sync_tenant_saved(&st, "测试项目", "2026-12", "老食堂", &trs2["老食堂"]).unwrap();
        let trow = entries(&load(&st, "测试项目").unwrap())
            .into_iter()
            .find(|e| e["来源"] == "承租单位")
            .unwrap();
        assert_eq!(trow["源已删除"], true);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn duplicate_source_id_does_not_cross_buildings() {
        use std::collections::BTreeMap;
        let root = crate::testutil::temp_dir("ledger-dup-id");
        let st = AppState::new(root.clone());
        let project = "来源ID撞车测试";
        st.save_project(
            project,
            &json!({
                "项目名称":project,
                "人员库":["谢赛赛"],
                "楼栋":[
                    {"名称":"1#楼","系统":[{"名称":"防烟排烟系统"}]},
                    {"名称":"2#楼","系统":[{"名称":"防烟排烟系统"}]}
                ]
            }),
        )
        .unwrap();
        st.save_tenant_base(project, &json!({"承租单位":["A店","B店"], "检查问题项":[]}))
            .unwrap();

        // 两个楼栋共用同一个旧版内容哈希 ID，且描述完全一样。
        let mut recs: BTreeMap<String, Value> = BTreeMap::new();
        for b in ["1#楼", "2#楼"] {
            recs.insert(
                b.to_string(),
                json!({
                    "日期":"2026-12-01","照片":[],
                    "系统":[{"名称":"防烟排烟系统","状态":"部分异常","异常":[
                        {"id":"an_same_hash","描述":"风机测试未启动"}
                    ]}]
                }),
            );
        }
        st.save_record(project, "2026-12", &recs).unwrap();
        for (b, rec) in &recs {
            sync_fire_saved(&st, project, "2026-12", b, rec).unwrap();
        }
        let rows = entries(&load(&st, project).unwrap());
        let fire: Vec<&Value> = rows.iter().filter(|e| e["来源"] == "楼栋实测").collect();
        assert_eq!(fire.len(), 2, "不同楼栋必须各有一行，不能按重复 ID 合并");
        assert!(fire.iter().any(|e| e["楼宇名称"] == "1#楼"));
        assert!(fire.iter().any(|e| e["楼宇名称"] == "2#楼"));

        // 在 1#楼那行登记备注，再保存 2#楼源记录：备注不能被带到 2#楼。
        let one = fire
            .iter()
            .find(|e| e["楼宇名称"] == "1#楼")
            .copied()
            .unwrap()
            .clone();
        save_entry(
            &st,
            project,
            &json!({
                "id": one["id"], "发现日期": one["发现日期"], "楼宇名称": one["楼宇名称"],
                "问题描述": one["问题描述"], "销号日期": "", "维修人员": "", "备注": "1#楼已处理"
            }),
        )
        .unwrap();
        sync_fire_saved(&st, project, "2026-12", "2#楼", &recs["2#楼"]).unwrap();
        let rows = entries(&load(&st, project).unwrap());
        let one = rows
            .iter()
            .find(|e| e["楼宇名称"] == "1#楼")
            .expect("1#楼台账行应保留");
        let two = rows
            .iter()
            .find(|e| e["楼宇名称"] == "2#楼")
            .expect("2#楼台账行应保留");
        assert_eq!(one["备注"], "1#楼已处理");
        assert_eq!(two["备注"], "");
        assert_ne!(one["id"], two["id"]);

        // 承租单位也一样：不同单位同一句问题、同一个旧 ID，各建各的行。
        let mut trs: BTreeMap<String, Value> = BTreeMap::new();
        for t in ["A店", "B店"] {
            trs.insert(
                t.to_string(),
                json!({
                    "日期":"2026-12-02","状态":"异常","问题项":["灭火器过期或压力不足"],
                    "问题项ID":["an_tenant_same"],"整改建议":"","整改建议来源":"auto","照片":[]
                }),
            );
        }
        st.save_tenant_record(project, "2026-12", &trs).unwrap();
        for (t, rec) in &trs {
            sync_tenant_saved(&st, project, "2026-12", t, rec).unwrap();
        }
        let rows = entries(&load(&st, project).unwrap());
        let tenant: Vec<&Value> = rows.iter().filter(|e| e["来源"] == "承租单位").collect();
        assert_eq!(tenant.len(), 2, "不同承租单位必须各有一行");
        assert!(tenant.iter().any(|e| e["楼宇名称"] == "A店"));
        assert!(tenant.iter().any(|e| e["楼宇名称"] == "B店"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn repair_source_links_merges_duplicates_and_recovers_missing() {
        use std::collections::BTreeMap;
        let root = crate::testutil::temp_dir("ledger-repair-links");
        let st = AppState::new(root.clone());
        let project = "来源修复测试";
        st.save_project(
            project,
            &json!({
                "项目名称":project,
                "人员库":[],
                "楼栋":[
                    {"名称":"1#楼","系统":[{"名称":"防烟排烟系统"}]},
                    {"名称":"2#楼","系统":[{"名称":"防烟排烟系统"}]}
                ]
            }),
        )
        .unwrap();

        // 源记录：两个楼栋同描述、同 ID（模拟旧迁移撞车），2#楼台账行缺失。
        let mut recs: BTreeMap<String, Value> = BTreeMap::new();
        for b in ["1#楼", "2#楼"] {
            recs.insert(
                b.to_string(),
                json!({
                    "日期":"2026-10-20","照片":[],
                    "系统":[{"名称":"防烟排烟系统","状态":"部分异常","异常":[
                        {"id":"an_old_hash","描述":"风机测试未启动"}
                    ]}]
                }),
            );
        }
        st.save_record(project, "2026-10", &recs).unwrap();
        let record_file = root.join("data/records").join(project).join("2026-10.json");
        let record_before = std::fs::read(&record_file).unwrap();

        // 旧台账：1#楼被建成两行（一行绑 ID、一行没绑），2#楼完全没有。
        let old = json!({"版本": 1, "记录": [
            {
                "id":"lg_a","发现日期":"2026-10-20","楼宇名称":"1#楼",
                "问题描述":"风机测试未启动","销号日期":"","维修人员":"","备注":"已修复",
                "来源":"楼栋实测","来源ID":"an_old_hash","来源月份":"2026-10",
                "来源系统":"防烟排烟系统","来源键":"fire|1#楼|2026-10|防烟排烟系统|an_old_hash",
                "原始数据":{"源描述":"风机测试未启动","源日期":"2026-10-20"},
                "源已删除":false,"更新时间":"20261201_100000"
            },
            {
                "id":"lg_b","发现日期":"2026-10-20","楼宇名称":"1#楼",
                "问题描述":"风机测试未启动","销号日期":"2026-10-21","维修人员":"谢赛赛","备注":"已修复并复查",
                "来源":"楼栋实测","来源ID":"","来源月份":"2026-10",
                "来源系统":"防烟排烟系统","来源键":"fire|1#楼|2026-10|防烟排烟系统|2026-10-20|old",
                "原始数据":{"源描述":"风机测试未启动","源日期":"2026-10-20"},
                "源已删除":false,"更新时间":"20261202_100000"
            }
        ]});
        AppState::write_json_atomic(&ledger_path(&st, project), &old).unwrap();

        let report = repair_source_links(&st);
        assert!(report.changed(), "旧台账应被修复");
        assert_eq!(report.merged, 1, "1#楼重复行应合并掉一行");
        assert_eq!(report.recovered, 1, "2#楼缺失行应补回");

        let rows = entries(&load(&st, project).unwrap());
        let one = rows
            .iter()
            .find(|e| e["楼宇名称"] == "1#楼")
            .expect("1#楼应保留一行");
        let two = rows
            .iter()
            .find(|e| e["楼宇名称"] == "2#楼")
            .expect("2#楼应补回一行");
        assert_eq!(one["备注"], "已修复并复查", "备注取更新的一次");
        assert_eq!(one["销号日期"], "2026-10-21");
        assert_eq!(one["维修人员"], "谢赛赛");
        assert_eq!(one["来源ID"], "an_old_hash");
        assert_eq!(two["来源ID"], "an_old_hash");
        assert_eq!(two["备注"], "");
        assert_eq!(
            rows.iter().filter(|e| e["来源"] == "楼栋实测").count(),
            2,
            "修复后应正好两行"
        );

        // 源记录不能被台账修复碰过。
        assert_eq!(
            std::fs::read(&record_file).unwrap(),
            record_before,
            "修复台账不能改动实测记录"
        );

        // 再跑一次：没有新变化，不能反复改写。
        let ledger_after = std::fs::read(ledger_path(&st, project)).unwrap();
        let again = repair_source_links(&st);
        let ledger_again = std::fs::read(ledger_path(&st, project)).unwrap();
        assert!(!again.changed(), "修复应可重复执行且第二次无变化");
        assert_eq!(ledger_again, ledger_after, "第二次修复不应改写台账文件");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rename_tenant_keeps_ledger_source_link() {
        let root = crate::testutil::temp_dir("ledger-rename-tenant");
        let st = AppState::new(root.clone());
        let project = "改名前绑测试";
        st.save_project(project, &json!({"项目名称":project,"人员库":[],"楼栋":[]}))
            .unwrap();
        let mut rows = json!({"版本":1,"记录":[{
            "id":"lg_a","发现日期":"2026-11-01","楼宇名称":"老食堂",
            "问题描述":"灭火器过期","销号日期":"","维修人员":"","备注":"已更换",
            "来源":"承租单位","来源ID":"q1","来源月份":"2026-11",
            "来源系统":"","来源键":"tenant|老食堂|2026-11||q1",
            "来源记录":{"月份":"2026-11","承租单位":"老食堂"},
            "原始数据":{"源描述":"灭火器过期","源日期":"2026-11-01"},
            "源已删除":false
        }]});
        AppState::write_json_atomic(&ledger_path(&st, project), &rows).unwrap();
        let n = rename_tenant_entries(&st, project, "老食堂", "新食堂").unwrap();
        assert_eq!(n, 1);
        rows = load(&st, project).unwrap();
        assert_eq!(rows["记录"][0]["楼宇名称"], "新食堂");
        assert_eq!(rows["记录"][0]["来源ID"], "q1");
        assert_eq!(rows["记录"][0]["备注"], "已更换");
        assert!(rows["记录"][0]["来源键"]
            .as_str()
            .unwrap()
            .contains("新食堂"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn merge_building_moves_only_scoped_ledger_rows() {
        let root = crate::testutil::temp_dir("ledger-merge-building");
        let st = AppState::new(root.clone());
        let project = "合并楼栋台账测试";
        st.save_project(project, &json!({"项目名称":project,"人员库":[],"楼栋":[]}))
            .unwrap();
        let rows = json!({"版本":1,"记录":[
            {
                "id":"lg_a","发现日期":"2026-11-01","楼宇名称":"源楼栋",
                "问题描述":"灭火器过期","销号日期":"2026-11-02","维修人员":"谢赛赛","备注":"已更换",
                "来源":"楼栋实测","来源ID":"a1","来源月份":"2026-11",
                "来源系统":"消火栓系统","来源键":"fire|源楼栋|2026-11|消火栓系统|a1",
                "来源记录":{"月份":"2026-11","楼栋":"源楼栋","系统":"消火栓系统"},
                "原始数据":{"源描述":"灭火器过期","源日期":"2026-11-01"},
                "源已删除":false
            },
            {
                "id":"lg_b","发现日期":"2026-12-01","楼宇名称":"源楼栋",
                "问题描述":"应急灯不亮","销号日期":"","维修人员":"","备注":"待处理",
                "来源":"楼栋实测","来源ID":"b1","来源月份":"2026-12",
                "来源系统":"消防应急照明和疏散指示系统","来源键":"fire|源楼栋|2026-12|消防应急照明和疏散指示系统|b1",
                "来源记录":{"月份":"2026-12","楼栋":"源楼栋","系统":"消防应急照明和疏散指示系统"},
                "原始数据":{"源描述":"应急灯不亮","源日期":"2026-12-01"},
                "源已删除":false
            }
        ]});
        AppState::write_json_atomic(&ledger_path(&st, project), &rows).unwrap();

        // 只合并 2026-11：11 月那行跟到目标楼栋，12 月保持原样。
        let n = merge_building_entries(
            &st,
            project,
            "源楼栋",
            "目标楼栋",
            Some(&["2026-11".into()]),
        )
        .unwrap();
        assert_eq!(n, 1);
        let got = load(&st, project).unwrap();
        let a = got["记录"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["id"] == "lg_a")
            .unwrap();
        let b = got["记录"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["id"] == "lg_b")
            .unwrap();
        assert_eq!(a["楼宇名称"], "目标楼栋");
        assert_eq!(a["备注"], "已更换");
        assert_eq!(a["来源ID"], "a1");
        assert_eq!(a["来源记录"]["楼栋"], "目标楼栋");
        assert_eq!(b["楼宇名称"], "源楼栋");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn merge_fills_repair_fields_without_losing_source() {
        let existing = json!({
            "id":"a","发现日期":"2026-10-23","楼宇名称":"1#公寓",
            "问题描述":"部分应急灯具脱落","销号日期":"","维修人员":"","备注":"",
            "来源":"楼栋实测","来源键":"fire|x"
        });
        let incoming = json!({
            "发现日期":"2026-10-23","楼宇名称":"1#公寓",
            "问题描述":"部分应急灯具脱落","销号日期":"2026-10-23","维修人员":"谢赛赛、刘通","备注":"已现场紧固恢复",
            "来源":"Excel导入"
        });
        let m = merge_entry(existing, &incoming);
        assert_eq!(m["销号日期"], "2026-10-23");
        assert_eq!(m["维修人员"], "谢赛赛、刘通");
        assert_eq!(m["来源"], "楼栋实测");
        assert_eq!(m["来源键"], "fire|x");
    }

    #[test]
    fn manual_merged_entry_splits_by_floor() {
        let e = json!({
            "来源": "手工",
            "问题描述": "4F东南角应急灯脱落；5F东南角应急灯脱落"
        });
        let parts = split_manual_merged(&e).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0], "4F东南角应急灯脱落");
        assert_eq!(parts[1], "5F东南角应急灯脱落");
    }

    #[test]
    fn normal_semicolon_sentence_is_not_split() {
        let e = json!({
            "来源": "手工",
            "问题描述": "消火栓箱玻璃损坏；已通知物业"
        });
        assert!(split_manual_merged(&e).is_none());
        let src = json!({
            "来源": "楼栋实测",
            "问题描述": "4F应急灯脱落；5F应急灯脱落"
        });
        assert!(split_manual_merged(&src).is_none());
    }
}
