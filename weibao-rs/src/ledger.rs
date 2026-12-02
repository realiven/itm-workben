//! 隐患台账：数据、去重合并、与楼栋实测/承租单位的双向同步、历史回填。
//!
//! 设计要点：
//! - 台账按项目独立存放：data/ledger/<项目>.json
//! - 7 列与用户提供的 Excel 表头一致；来源、系统、照片等放在隐藏字段里，
//!   不污染导出列。
//! - 来源同步用「来源键」定位一条源隐患；源记录保存后自动补台账，
//!   台账里手工新增/编辑时再回写源记录。两边都靠楼栋名区分归属：
//!   楼栋名在项目楼栋清单里 → 楼栋实测；在承租单位清单里 → 承租单位；
//!   两边都不在 → 只存台账，不同步。
//! - 删除台账条目默认只做软删除（已删除=true），源记录是否一起删由调用方决定。

use crate::store::AppState;
use crate::tenant_docgen;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

pub const LEDGER_VERSION: u64 = 1;
pub const FIELDS: [&str; 7] = [
    "发现日期",
    "楼宇名称",
    "楼层",
    "问题描述",
    "销号日期",
    "维修人员",
    "备注",
];

const OTHER_SYSTEM: &str = "其他";
const TENANT_META_PREFIXES: [&str; 3] = [
    "上月检查的异常项未整改",
    "上月检查未整改",
    "上次检查未整改",
];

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
    let mut repaired = false;
    if let Some(arr) = v.get_mut("记录").and_then(|x| x.as_array_mut()) {
        for e in arr.iter_mut() {
            if e.get("id").and_then(|x| x.as_str()).unwrap_or("").is_empty() {
                e["id"] = json!(new_id());
                repaired = true;
            }
        }
    }
    if repaired {
        let _ = AppState::write_json_atomic(&p, &v);
    }
    Ok(v)
}

pub fn save(st: &AppState, project: &str, value: &Value) -> Result<(), String> {
    let p = ledger_path(st, project);
    AppState::write_json_atomic(&p, value).map_err(|e| format!("保存隐患台账失败：{e}"))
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

pub fn active_count(v: &Value) -> usize {
    v.get("记录")
        .and_then(|x| x.as_array())
        .map(|a| a.iter().filter(|e| !is_deleted(e)).count())
        .unwrap_or(0)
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
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("lg_{ms:x}_{n:x}")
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
        let b = if b.is_empty() { 0 } else { d(b.chars().next()?)? };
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
                return cn_num(n.as_str()).map(|x| format!("B{x}")).unwrap_or_default();
            }
            if let Some(n) = cap.get(2) {
                return cn_num(n.as_str()).map(|x| format!("{x}F")).unwrap_or_default();
            }
            cap.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
        })
        .to_string();
    out.replace("楼顶", "楼顶").replace("顶楼", "楼顶")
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
    let mut t = cn_paren_re().replace_all(&s.replace('\u{3000}', " "), "").to_string();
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
    "灭火器", "消火栓", "消防栓", "水带", "水枪", "手报", "消报", "报警", "疏散", "应急",
    "出口", "防火门", "闭门器", "顺序器", "卷帘", "探测器", "烟感", "广播", "风机", "排烟",
    "送风", "电梯", "水泵", "水箱", "水池", "稳压", "电源", "电气", "线路", "燃气",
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
    let re = regex::Regex::new(r"([A-Za-z])\d*\s*(?:栋|幢|区|座|楼|西|东|南|北|侧|门|连廊|楼梯|走道)").unwrap();
    re.captures_iter(s)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_uppercase()))
        .collect()
}

fn position_tokens(s: &str) -> HashSet<String> {
    let re = regex::Regex::new(r"(南墙|北墙|东墙|西墙|门口|窗口|旁边|对面|上方|下方|左侧|右侧|中间|转角|内|外)").unwrap();
    re.find_iter(s).map(|m| m.as_str().to_string()).collect()
}

/// 不同位置/不同数量的描述不能因为“看起来像”就合并。
/// 例：1F 南门 vs 1F 西门、2 具灭火器 vs 1 具灭火器。
fn location_conflict(a: &str, b: &str) -> bool {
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
                x == y
                    || x.contains(y.as_str())
                    || y.contains(x.as_str())
                    || share_digit_run(x, y)
            })
        });
        if !compatible {
            return true;
        }
    }
    let qa = quantity_tokens(a);
    let qb = quantity_tokens(b);
    if !qa.is_empty() && !qb.is_empty() && qa != qb {
        return true;
    }
    false
}

fn floor_set(s: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let raw = s
        .replace('、', ",")
        .replace('，', ",")
        .replace('；', ",")
        .replace(';', ",")
        .replace('/', ",");
    for part in raw.split(|c: char| c == ',' || c == '.' || c == '-' || c == '~' || c == '至' || c.is_whitespace()) {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let n = normalize_floor_words(p).to_uppercase();
        if n.is_empty() {
            continue;
        }
        if n == "楼顶" || n == "顶楼" {
            out.insert("楼顶".to_string());
        } else if n.contains("各层") || n.contains("全楼") {
            out.insert("全楼".to_string());
        } else if n.chars().all(|c| c.is_ascii_digit()) {
            out.insert(format!("{n}F"));
        } else {
            out.insert(n);
        }
    }
    out
}

fn floor_compatible(a: &str, b: &str) -> bool {
    let fa = floor_set(a);
    let fb = floor_set(b);
    if fa.is_empty() || fb.is_empty() {
        return true;
    }
    if fa.contains("全楼") || fb.contains("全楼") {
        return true;
    }
    !fa.is_disjoint(&fb)
}

fn extract_floor(text: &str) -> String {
    let re = regex::Regex::new(r"^\s*(B\d+|\d+\s*F|第?\d+层|第?[一二三四五六七八九十两]+层|楼顶|顶楼|各层|全楼|设备层|地下室)")
        .unwrap();
    let Some(cap) = re.captures(text) else {
        return String::new();
    };
    let raw = cap.get(1).map(|m| m.as_str()).unwrap_or("").trim();
    let n = normalize_floor_words(raw);
    n.trim_end_matches('层').to_string()
}

fn display_floor(s: &str) -> String {
    let t = s.trim();
    if t.is_empty() {
        return String::new();
    }
    if t.chars().all(|c| c.is_ascii_digit()) {
        return format!("{t}F");
    }
    normalize_floor_words(t)
}

fn strip_floor_prefix(s: &str) -> String {
    let re = regex::Regex::new(
        r"^\s*(?:B\d+|\d+\s*F|第?\d+层|第?[一二三四五六七八九十两]+层|楼顶|顶楼)\s*",
    )
    .unwrap();
    re.replace(s, "").to_string()
}

/// 承租单位的问题项可能带“1F/一层”前缀，也可能不带；比较时两边都去掉前缀。
fn tenant_problem_matches(a: &str, b: &str) -> bool {
    let na = norm_text(a);
    let nb = norm_text(b);
    if na == nb {
        return true;
    }
    norm_text(&strip_floor_prefix(a)) == norm_text(&strip_floor_prefix(b))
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
            .map(|s| clean_text(s, if k == "问题描述" || k == "备注" { 1000 } else { 120 }))
            .unwrap_or_default()
    };
    let mut e = json!({
        "发现日期": get("发现日期"),
        "楼宇名称": get("楼宇名称"),
        "楼层": get("楼层"),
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
    if !close.is_empty()
        && !is_import
        && close.as_str() < e["发现日期"].as_str().unwrap_or("")
    {
        return Err("销号日期不能早于发现日期".into());
    }
    // 维修人员 "/" 视为未指派
    if e["维修人员"].as_str() == Some("/") {
        e["维修人员"] = json!("");
    }
    for k in [
        "id", "来源", "来源键", "来源月份", "来源系统", "来源记录", "原始数据",
        "已删除", "源已删除", "手工修改", "创建时间", "更新时间", "删除时间",
    ] {
        if let Some(v) = input.get(k) {
            e[k] = v.clone();
        }
    }
    if e.get("id").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
        e["id"] = json!(new_id());
    }
    if e.get("来源").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
        e["来源"] = json!("手工");
    }
    if e.get("创建时间").is_none() {
        e["创建时间"] = json!(now_stamp());
    }
    e["更新时间"] = json!(now_stamp());
    Ok(e)
}

fn merge_entry(mut existing: Value, incoming: &Value) -> Value {
    if existing.get("id").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
        existing["id"] = json!(new_id());
    }
    let old_date = existing["发现日期"].as_str().unwrap_or("");
    let new_date = incoming["发现日期"].as_str().unwrap_or("");
    if !new_date.is_empty() && (old_date.is_empty() || new_date < old_date) {
        existing["发现日期"] = json!(new_date);
    }
    if existing["楼层"].as_str().unwrap_or("").is_empty() {
        if let Some(v) = incoming.get("楼层").filter(|v| !v.as_str().unwrap_or("").is_empty()) {
            existing["楼层"] = v.clone();
        }
    }
    if existing["销号日期"].as_str().unwrap_or("").is_empty() {
        if let Some(v) = incoming.get("销号日期").filter(|v| !v.as_str().unwrap_or("").is_empty()) {
            existing["销号日期"] = v.clone();
        }
    }
    let staff = existing["维修人员"].as_str().unwrap_or("");
    if staff.is_empty() || staff == "/" {
        if let Some(v) = incoming.get("维修人员").filter(|v| !v.as_str().unwrap_or("").is_empty()) {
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
        for k in ["来源", "来源键", "来源月份", "来源系统", "来源记录"] {
            if let Some(v) = incoming.get(k) {
                existing[k] = v.clone();
            }
        }
    } else if (src.is_empty() || src == "Excel导入") && !inc_src.is_empty() && inc_src != "Excel导入" {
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

fn roof_equivalent(a_floor: &str, b_floor: &str, a_desc: &str, b_desc: &str) -> bool {
    let roof = |f: &str| f.contains("楼顶") || f.contains("顶楼");
    if !roof(a_floor) && !roof(b_floor) {
        return false;
    }
    let text = format!("{a_desc}{b_desc}");
    text.contains("试验消火栓") || text.contains("高位消防水箱") || text.contains("屋顶")
}

fn find_duplicate(entries: &[Value], incoming: &Value) -> Option<usize> {
    let inc_b = norm_building(incoming["楼宇名称"].as_str().unwrap_or(""));
    let inc_date = incoming["发现日期"].as_str().unwrap_or("");
    let inc_desc_raw = strip_building_prefix(
        incoming["楼宇名称"].as_str().unwrap_or(""),
        incoming["问题描述"].as_str().unwrap_or(""),
    );
    let inc_desc = norm_text(&inc_desc_raw);
    let inc_floor = incoming["楼层"].as_str().unwrap_or("");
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
        if !floor_compatible(e["楼层"].as_str().unwrap_or(""), inc_floor)
            && !roof_equivalent(
                e["楼层"].as_str().unwrap_or(""),
                inc_floor,
                e["问题描述"].as_str().unwrap_or(""),
                incoming["问题描述"].as_str().unwrap_or(""),
            )
        {
            continue;
        }
        // 西门/南门、2 具/1 具这类不同位置或数量，即使文字很像也不能合并。
        if !exact && !contain && location_conflict(&e_desc_raw, &inc_desc_raw) {
            continue;
        }
        let ok = exact
            || contain
            || (sim >= 0.55 && share_hazard_noun(&e_desc, &inc_desc));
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

fn source_key_base(
    kind: &str,
    month: &str,
    building: &str,
    system: &str,
    date: &str,
    desc: &str,
) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    let text = format!(
        "{}|{}|{}|{}|{}",
        norm_text(desc),
        date,
        norm_building(building),
        month,
        system
    );
    for b in text.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!(
        "{kind}|{}|{}|{}|{date}|{h:016x}",
        AppState::safe(building),
        month,
        AppState::safe(system)
    )
}

fn next_key(entries: &[Value], base: &str) -> String {
    let n = entries
        .iter()
        .filter(|e| {
            e["来源键"]
                .as_str()
                .map(|k| k == base || k.starts_with(&format!("{base}#")))
                .unwrap_or(false)
        })
        .count();
    if n == 0 {
        base.to_string()
    } else {
        format!("{base}#{}", n + 1)
    }
}

/// 同步源记录时选键：如果台账里已有同一来源、同月、同楼、同描述的条目，
/// 继续用它的 base 键，避免每次保存都把同一条隐患复制成 #2、#3……
fn pick_source_key(
    entries: &[Value],
    base: &str,
    source: &str,
    month: &str,
    building: &str,
    desc: &str,
) -> String {
    let target = norm_text(desc);
    let same = entries.iter().any(|e| {
        !is_deleted(e)
            && e["来源键"].as_str() == Some(base)
            && e["来源"].as_str() == Some(source)
            && e["来源月份"].as_str() == Some(month)
            && e["楼宇名称"].as_str() == Some(building)
            && norm_text(e["问题描述"].as_str().unwrap_or("")) == target
    });
    if same {
        base.to_string()
    } else {
        next_key(entries, base)
    }
}

fn upsert_source_entry(entries: &mut Vec<Value>, mut incoming: Value, key: &str) -> (bool, String) {
    if incoming.get("id").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
        incoming["id"] = json!(new_id());
    }
    // 先按来源键找
    if let Some(i) = entries
        .iter()
        .position(|e| e["来源键"].as_str() == Some(key) && !is_deleted(e))
    {
        let old = entries[i].clone();
        let mut merged = merge_entry(old, &incoming);
        merged["来源"] = incoming["来源"].clone();
        merged["来源键"] = json!(key);
        for k in ["来源月份", "来源系统", "来源记录"] {
            if let Some(v) = incoming.get(k) {
                merged[k] = v.clone();
            }
        }
        merged["源已删除"] = json!(false);
        entries[i] = merged;
        return (false, key.to_string());
    }
    // 再按同一次检查的去重规则找 Excel 导入/手工条目
    if let Some(i) = find_duplicate(entries, &incoming) {
        let old = entries[i].clone();
        let mut merged = merge_entry(old, &incoming);
        merged["来源"] = incoming["来源"].clone();
        merged["来源键"] = json!(key);
        for k in ["来源月份", "来源系统", "来源记录"] {
            if let Some(v) = incoming.get(k) {
                merged[k] = v.clone();
            }
        }
        merged["源已删除"] = json!(false);
        entries[i] = merged;
        return (false, key.to_string());
    }
    incoming["来源键"] = json!(key);
    incoming["源已删除"] = json!(false);
    entries.push(incoming);
    (true, key.to_string())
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

fn sync_fire_into(
    ledger: &mut Value,
    month: &str,
    building: &str,
    record: &Value,
    mark_deleted: bool,
) -> usize {
    let rec_date = fire_record_date(record);
    let entries = entries_mut(ledger);
    let mut keys: HashSet<String> = HashSet::new();
    let mut changed = 0;
    let mut systems = record
        .get("系统")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    for sys in systems.iter_mut() {
        let sys_name = sys.get("名称").and_then(|v| v.as_str()).unwrap_or(OTHER_SYSTEM).to_string();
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
            let floor = a
                .get("楼层")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| extract_floor(&desc));
            for part in split_source_issue(&desc) {
                let base = source_key_base("fire", month, building, &sys_name, &date, &part);
                let key = pick_source_key(entries, &base, "楼栋实测", month, building, &part);
                keys.insert(key.clone());
                let incoming = json!({
                    "发现日期": date,
                    "楼宇名称": building,
                    "楼层": floor,
                    "问题描述": part,
                    "销号日期": "",
                    "维修人员": "",
                    "备注": "",
                    "来源": "楼栋实测",
                    "来源月份": month,
                    "来源系统": sys_name,
                    "来源记录": {"月份": month, "楼栋": building, "系统": sys_name},
                    "原始数据": {"源描述": desc, "源日期": date},
                });
                let (added, _) = upsert_source_entry(entries, incoming, &key);
                if added {
                    changed += 1;
                }
            }
        }
    }
    if mark_deleted {
        for e in entries.iter_mut() {
            if is_deleted(e) {
                continue;
            }
            if e["来源"].as_str() != Some("楼栋实测") {
                continue;
            }
            if e["来源月份"].as_str() != Some(month) || e["楼宇名称"].as_str() != Some(building) {
                continue;
            }
            let key = e["来源键"].as_str().unwrap_or("");
            if !key.is_empty() && !keys.contains(key) {
                if e["源已删除"].as_bool() != Some(true) {
                    e["源已删除"] = json!(true);
                    e["更新时间"] = json!(now_stamp());
                    changed += 1;
                }
            }
        }
    }
    changed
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

fn sync_tenant_into(
    ledger: &mut Value,
    month: &str,
    tenant: &str,
    record: &Value,
    mark_deleted: bool,
) -> usize {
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
    let entries = entries_mut(ledger);
    let mut keys: HashSet<String> = HashSet::new();
    let mut changed = 0;
    for p in problems {
        let Some(text) = p.as_str() else { continue };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        // “上月检查未整改”是状态，不是一条实体隐患；不单独建台账行。
        if strip_meta_prefix(text).is_some() {
            continue;
        }
        let floor = extract_floor(text);
        for part in split_source_issue(text) {
            let base = source_key_base("tenant", month, tenant, "", &date, &part);
            let key = pick_source_key(entries, &base, "承租单位", month, tenant, &part);
            keys.insert(key.clone());
            let incoming = json!({
                "发现日期": date,
                "楼宇名称": tenant,
                "楼层": floor,
                "问题描述": part,
                "销号日期": "",
                "维修人员": "",
                "备注": "",
                "来源": "承租单位",
                "来源月份": month,
                "来源系统": "",
                "来源记录": {"月份": month, "承租单位": tenant},
                "原始数据": {"源描述": text, "源日期": date},
            });
            let (added, _) = upsert_source_entry(entries, incoming, &key);
            if added {
                changed += 1;
            }
        }
    }
    if mark_deleted {
        for e in entries.iter_mut() {
            if is_deleted(e) {
                continue;
            }
            if e["来源"].as_str() != Some("承租单位") {
                continue;
            }
            if e["来源月份"].as_str() != Some(month) || e["楼宇名称"].as_str() != Some(tenant) {
                continue;
            }
            let key = e["来源键"].as_str().unwrap_or("");
            if !key.is_empty() && !keys.contains(key) && e["源已删除"].as_bool() != Some(true) {
                e["源已删除"] = json!(true);
                e["更新时间"] = json!(now_stamp());
                changed += 1;
            }
        }
    }
    changed
}

// ==================== 台账 → 源记录 ====================

fn project_buildings(st: &AppState, project: &str) -> Vec<String> {
    st.load_project(project)
        .ok()
        .and_then(|p| p.get("楼栋").and_then(|v| v.as_array()).cloned())
        .map(|arr| {
            arr.iter()
                .filter_map(|b| b.get("名称").and_then(|v| v.as_str()).map(|s| s.to_string()))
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

fn find_building<'a>(list: &'a [String], name: &str) -> Option<&'a String> {
    let n = norm_building(name);
    list.iter().find(|b| norm_building(b) == n)
}

fn ensure_fire_record(
    st: &AppState,
    project: &str,
    month: &str,
    building: &str,
    date: &str,
) -> Result<BTreeMap<String, Value>, String> {
    let mut recs = st.load_record(project, month)?;
    if !recs.contains_key(building) {
        let proj = st.load_project(project).ok().unwrap_or_else(|| json!({}));
        let systems: Vec<Value> = proj
            .get("楼栋")
            .and_then(|v| v.as_array())
            .and_then(|arr| {
                arr.iter()
                    .find(|b| b.get("名称").and_then(|v| v.as_str()) == Some(building))
                    .and_then(|b| b.get("系统").and_then(|v| v.as_array()))
            })
            .map(|arr| {
                arr.iter()
                    .filter_map(|s| s.get("名称").and_then(|v| v.as_str()))
                    .map(|n| json!({"名称": n, "状态": "正常", "异常": []}))
                    .collect()
            })
            .unwrap_or_default();
        let mut systems = systems;
        if !systems.iter().any(|s| s["名称"].as_str() == Some(OTHER_SYSTEM)) {
            systems.push(json!({"名称": OTHER_SYSTEM, "状态": "正常", "异常": []}));
        }
        recs.insert(
            building.to_string(),
            json!({"日期": date, "照片": [], "系统": systems}),
        );
    }
    Ok(recs)
}

fn fire_upsert(
    st: &AppState,
    project: &str,
    date: &str,
    building: &str,
    system_hint: &str,
    desc: &str,
    floor: &str,
    old_desc: &str,
) -> Result<(String, String), String> {
    let month = month_of(date);
    if !crate::docgen::valid_month(&month) {
        return Err("发现日期对应的月份不正确".into());
    }
    let mut recs = ensure_fire_record(st, project, &month, building, date)?;
    let rec = recs.get_mut(building).expect("记录已创建");
    if rec.get("日期").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
        rec["日期"] = json!(date);
    }
    let mut systems = rec
        .get("系统")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let want = if system_hint.trim().is_empty() {
        OTHER_SYSTEM.to_string()
    } else {
        system_hint.trim().to_string()
    };
    // 先在所有系统里找旧条目（编辑时描述可能已变）
    let mut found: Option<(usize, usize)> = None;
    if !old_desc.trim().is_empty() {
        let old_norm = norm_text(old_desc);
        for (si, s) in systems.iter().enumerate() {
            if let Some(arr) = s.get("异常").and_then(|v| v.as_array()) {
                for (ai, a) in arr.iter().enumerate() {
                    let t = a.get("描述").and_then(|v| v.as_str()).unwrap_or("");
                    if norm_text(t) == old_norm {
                        found = Some((si, ai));
                        break;
                    }
                }
            }
            if found.is_some() {
                break;
            }
        }
    }
    if found.is_none() {
        let new_norm = norm_text(desc);
        for (si, s) in systems.iter().enumerate() {
            if let Some(arr) = s.get("异常").and_then(|v| v.as_array()) {
                for (ai, a) in arr.iter().enumerate() {
                    let t = a.get("描述").and_then(|v| v.as_str()).unwrap_or("");
                    if norm_text(t) == new_norm {
                        found = Some((si, ai));
                        break;
                    }
                }
            }
            if found.is_some() {
                break;
            }
        }
    }
    let mut anomaly = json!({"描述": desc});
    if !floor.trim().is_empty() {
        anomaly["楼层"] = json!(floor.trim());
    }
    anomaly["日期"] = json!(date);
    match found {
        Some((si, ai)) => {
            let old_system = systems[si]["名称"].as_str().unwrap_or("").to_string();
            if old_system == want {
                systems[si]["异常"][ai] = anomaly;
                systems[si]["状态"] = json!("部分异常");
            } else {
                if let Some(arr) = systems[si].get_mut("异常").and_then(|v| v.as_array_mut()) {
                    arr.remove(ai);
                }
                systems[si]["状态"] = json!(if systems[si]["异常"].as_array().map(|a| a.is_empty()).unwrap_or(true) {"正常"} else {"部分异常"});
                push_anomaly(&mut systems, &want, anomaly);
            }
        }
        None => push_anomaly(&mut systems, &want, anomaly),
    }
    rec["系统"] = json!(systems);
    st.save_record(project, &month, &recs)
        .map_err(|e| format!("写回楼栋实测失败：{e}"))?;
    // 来源键按「同一描述在记录里出现的第几条」编号，不依赖台账里已有的旧键，
    // 避免每次保存键值往后漂移、把同一条隐患越复制越多。
    let target = norm_text(desc);
    let count = recs
        .get(building)
        .and_then(|r| r.get("系统").and_then(|v| v.as_array()))
        .map(|systems| {
            systems
                .iter()
                .flat_map(|s| s.get("异常").and_then(|v| v.as_array()).into_iter().flatten())
                .filter(|a| norm_text(a.get("描述").and_then(|v| v.as_str()).unwrap_or("")) == target)
                .count()
        })
        .unwrap_or(1)
        .max(1);
    let base = source_key_base("fire", &month, building, &want, date, desc);
    let key = if count <= 1 {
        base
    } else {
        format!("{base}#{count}")
    };
    Ok((want, key))
}

fn push_anomaly(systems: &mut Vec<Value>, system: &str, anomaly: Value) {
    if let Some(s) = systems.iter_mut().find(|s| s["名称"].as_str() == Some(system)) {
        if let Some(arr) = s.get_mut("异常").and_then(|v| v.as_array_mut()) {
            arr.push(anomaly);
        } else {
            s["异常"] = json!([anomaly]);
        }
        s["状态"] = json!("部分异常");
        return;
    }
    systems.push(json!({"名称": system, "状态": "部分异常", "异常": [anomaly]}));
}

fn fire_remove(
    st: &AppState,
    project: &str,
    month: &str,
    building: &str,
    system: &str,
    desc: &str,
) -> Result<(), String> {
    let mut recs = st.load_record(project, month)?;
    let Some(rec) = recs.get_mut(building) else {
        return Ok(());
    };
    let Some(systems) = rec.get_mut("系统").and_then(|v| v.as_array_mut()) else {
        return Ok(());
    };
    let target = norm_text(desc);
    let mut changed = false;
    for s in systems.iter_mut() {
        if !system.is_empty() && s["名称"].as_str() != Some(system) {
            continue;
        }
        if let Some(arr) = s.get_mut("异常").and_then(|v| v.as_array_mut()) {
            let before = arr.len();
            arr.retain(|a| norm_text(a.get("描述").and_then(|v| v.as_str()).unwrap_or("")) != target);
            if arr.len() != before {
                changed = true;
                s["状态"] = json!(if arr.is_empty() { "正常" } else { "部分异常" });
            }
        }
    }
    if changed {
        st.save_record(project, month, &recs)
            .map_err(|e| format!("写回楼栋实测失败：{e}"))?;
    }
    Ok(())
}

fn tenant_upsert(
    st: &AppState,
    project: &str,
    date: &str,
    tenant: &str,
    desc: &str,
    floor: &str,
    old_desc: &str,
) -> Result<(String, String), String> {
    let month = month_of(date);
    if !crate::docgen::valid_month(&month) {
        return Err("发现日期对应的月份不正确".into());
    }
    let mut recs = st.load_tenant_record(project, &month)?;
    let rec = recs
        .entry(tenant.to_string())
        .or_insert_with(|| json!({"日期": date, "状态": "异常", "问题项": [], "整改建议": "", "整改建议来源": "auto", "照片": []}));
    if rec.get("日期").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
        rec["日期"] = json!(date);
    }
    let mut problems: Vec<String> = rec
        .get("问题项")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let prefix = display_floor(floor);
    let mut text = desc.trim().to_string();
    if !prefix.is_empty() {
        let pn = norm_text(&prefix);
        if !norm_text(&text).starts_with(&pn) {
            text = format!("{prefix}{text}");
        }
    }
    let text_for_key = text.clone();
    let mut replaced = false;
    for p in problems.iter_mut() {
        if (!old_desc.trim().is_empty() && tenant_problem_matches(p, old_desc))
            || tenant_problem_matches(p, &text)
        {
            *p = text.clone();
            replaced = true;
            break;
        }
    }
    if !replaced {
        problems.push(text);
    }
    {
        let mut seen = HashSet::new();
        problems.retain(|p| seen.insert(norm_text(p)));
    }
    rec["状态"] = json!("异常");
    rec["问题项"] = json!(problems);
    // 自动补整改建议（只在原来没有或来源为 auto 时）
    let advice_src = rec.get("整改建议来源").and_then(|v| v.as_str()).unwrap_or("auto");
    let advice_empty = rec.get("整改建议").and_then(|v| v.as_str()).unwrap_or("").trim().is_empty();
    if advice_empty || advice_src == "auto" {
        let library = tenant_docgen::load_problem_library(st);
        let advice = tenant_docgen::recommend_advice(&problems, &library);
        if !advice.is_empty() {
            rec["整改建议"] = json!(advice);
            rec["整改建议来源"] = json!("auto");
        }
    }
    st.save_tenant_record(project, &month, &recs)
        .map_err(|e| format!("写回承租单位检查失败：{e}"))?;
    let target = norm_text(&text_for_key);
    let count = recs
        .get(tenant)
        .and_then(|r| r.get("问题项").and_then(|v| v.as_array()))
        .map(|arr| {
            arr.iter()
                .filter(|x| norm_text(x.as_str().unwrap_or("")) == target)
                .count()
        })
        .unwrap_or(1)
        .max(1);
    let base = source_key_base("tenant", &month, tenant, "", date, &text_for_key);
    let key = if count <= 1 {
        base
    } else {
        format!("{base}#{count}")
    };
    Ok((String::new(), key))
}

fn tenant_remove(
    st: &AppState,
    project: &str,
    month: &str,
    tenant: &str,
    desc: &str,
) -> Result<(), String> {
    let mut recs = st.load_tenant_record(project, &month)?;
    let Some(rec) = recs.get_mut(tenant) else {
        return Ok(());
    };
    let target = norm_text(desc);
    if let Some(arr) = rec.get_mut("问题项").and_then(|v| v.as_array_mut()) {
        arr.retain(|x| norm_text(x.as_str().unwrap_or("")) != target);
        if arr.is_empty() {
            rec["状态"] = json!("正常");
            rec["整改建议"] = json!("");
        }
    }
    st.save_tenant_record(project, &month, &recs)
        .map_err(|e| format!("写回承租单位检查失败：{e}"))?;
    Ok(())
}

fn write_ledger_source(
    st: &AppState,
    project: &str,
    old: Option<&Value>,
    new: &mut Value,
    allow_create: bool,
) -> Result<(), String> {
    let building = new["楼宇名称"].as_str().unwrap_or("").to_string();
    let date = new["发现日期"].as_str().unwrap_or("").to_string();
    let desc = new["问题描述"].as_str().unwrap_or("").to_string();
    let floor = new["楼层"].as_str().unwrap_or("").to_string();
    let buildings = project_buildings(st, project);
    let tenants = project_tenant_units(st, project);
    let target_fire = find_building(&buildings, &building).cloned();
    let target_tenant = find_building(&tenants, &building).cloned();

    let old_src = old
        .and_then(|e| e.get("来源"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let old_key = old
        .and_then(|e| e.get("来源键"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let old_month = old
        .and_then(|e| e.get("来源月份"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let old_building = old
        .and_then(|e| e.get("楼宇名称"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let old_desc = old
        .and_then(|e| e.get("问题描述"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let old_system = old
        .and_then(|e| e.get("来源系统"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // 旧来源先移除（换了楼栋/类型，或描述变了）
    let same_fire = old_src == "楼栋实测"
        && target_fire.as_deref() == Some(old_building.as_str())
        && old_month == month_of(&date);
    let same_tenant = old_src == "承租单位"
        && target_tenant.as_deref() == Some(old_building.as_str())
        && old_month == month_of(&date);
    if old_src == "楼栋实测" && (!same_fire || norm_text(&old_desc) != norm_text(&desc)) {
        fire_remove(st, project, &old_month, &old_building, &old_system, &old_desc)?;
    }
    if old_src == "承租单位" && (!same_tenant || norm_text(&old_desc) != norm_text(&desc)) {
        tenant_remove(st, project, &old_month, &old_building, &old_desc)?;
    }

    // 新来源写入
    let can_push = old_src == "楼栋实测" || old_src == "承租单位" || allow_create;
    if can_push {
        if let Some(b) = target_fire {
            let system_hint = if old_src == "楼栋实测" { old_system.as_str() } else { "" };
            let (system, key) = fire_upsert(st, project, &date, &b, system_hint, &desc, &floor, &old_desc)?;
            new["来源"] = json!("楼栋实测");
            new["来源键"] = json!(key);
            new["来源月份"] = json!(month_of(&date));
            new["来源系统"] = json!(system);
            new["来源记录"] = json!({"月份": month_of(&date), "楼栋": b});
            return Ok(());
        }
        if let Some(t) = target_tenant {
            let (_, key) = tenant_upsert(st, project, &date, &t, &desc, &floor, &old_desc)?;
            new["来源"] = json!("承租单位");
            new["来源键"] = json!(key);
            new["来源月份"] = json!(month_of(&date));
            new["来源系统"] = json!("");
            new["来源记录"] = json!({"月份": month_of(&date), "承租单位": t});
            return Ok(());
        }
    }
    // 不在两类来源里：如果是手工条目，保留“手工”；如果是旧来源但目标没了，清掉来源键
    if target_fire.is_none() && target_tenant.is_none() {
        if old_src == "楼栋实测" || old_src == "承租单位" {
            new["来源"] = json!("手工");
            new["来源键"] = json!("");
            new["来源月份"] = json!("");
            new["来源系统"] = json!("");
        }
    }
    let _ = old_key;
    Ok(())
}

fn remove_source_of_entry(st: &AppState, project: &str, entry: &Value) -> Result<(), String> {
    let src = entry["来源"].as_str().unwrap_or("");
    let month = entry["来源月份"].as_str().unwrap_or("");
    let building = entry["楼宇名称"].as_str().unwrap_or("");
    let desc = entry["问题描述"].as_str().unwrap_or("");
    let system = entry["来源系统"].as_str().unwrap_or("");
    if !crate::docgen::valid_month(month) {
        return Ok(());
    }
    match src {
        "楼栋实测" => fire_remove(st, project, month, building, system, desc),
        "承租单位" => tenant_remove(st, project, month, building, desc),
        _ => Ok(()),
    }
}

// ==================== 对外操作 ====================

pub fn save_entry(
    st: &AppState,
    project: &str,
    input: &Value,
    push_source: bool,
) -> Result<Value, String> {
    if let Err(e) = st.load_project(project) {
        return Err(e);
    }
    let mut ledger = load(st, project)?;
    let id = input.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let old = if id.is_empty() {
        None
    } else {
        entries(&ledger).into_iter().find(|e| e["id"].as_str() == Some(id.as_str()))
    };
    let mut entry = normalize_entry(input, false)?;
    if let Some(o) = &old {
        // 保留创建时间和来源信息
        if let Some(v) = o.get("创建时间") {
            entry["创建时间"] = v.clone();
        }
        if entry["来源"].as_str().unwrap_or("").is_empty() {
            entry["来源"] = o["来源"].clone();
        }
    }
    let allow_create = old.is_none() && entry["来源"].as_str() != Some("Excel导入");
    if push_source {
        write_ledger_source(st, project, old.as_ref(), &mut entry, allow_create)?;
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

pub fn delete_entries(
    st: &AppState,
    project: &str,
    ids: &[String],
    sync_source: bool,
) -> Result<usize, String> {
    let mut ledger = load(st, project)?;
    let mut n = 0;
    let targets: Vec<Value> = entries(&ledger)
        .into_iter()
        .filter(|e| ids.iter().any(|id| e["id"].as_str() == Some(id.as_str())))
        .collect();
    if sync_source {
        for e in &targets {
            let _ = remove_source_of_entry(st, project, e);
        }
    }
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

pub fn import_rows(
    st: &AppState,
    project: &str,
    rows: &[Value],
    push_source: bool,
) -> Result<Value, String> {
    if let Err(e) = st.load_project(project) {
        return Err(e);
    }
    let mut ledger = load(st, project)?;
    let mut added = 0;
    let mut merged = 0;
    let mut skipped = 0;
    let mut errors: Vec<String> = Vec::new();
    for (i, raw) in rows.iter().enumerate() {
        let row_no = raw.get("_行号").and_then(|v| v.as_u64()).unwrap_or((i + 1) as u64);
        let mut input = raw.clone();
        if input.get("来源").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
            input["来源"] = json!("Excel导入");
        }
        if input.get("原始数据").is_none() {
            input["原始数据"] = json!({"Excel行号": row_no, "原始楼层": raw.get("楼层").cloned().unwrap_or(json!("")), "原始描述": raw.get("问题描述").cloned().unwrap_or(json!(""))});
        }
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
            if push_source {
                // 导入时默认不写源；用户显式勾选才写
                let mut e = entries[idx].clone();
                if write_ledger_source(st, project, None, &mut e, true).is_ok() {
                    entries[idx] = e;
                }
            }
        } else {
            let mut e = entry;
            if push_source {
                write_ledger_source(st, project, None, &mut e, true)?;
            }
            entries.push(e);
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

pub fn backfill(st: &AppState, project: &str) -> Result<Value, String> {
    let mut ledger = load(st, project)?;
    let mut months = st.record_months(project);
    months.sort();
    let mut fire_records = 0;
    for m in &months {
        let recs = st.load_record(project, m)?;
        for (building, rec) in recs {
            sync_fire_into(&mut ledger, m, &building, &rec, false);
            fire_records += 1;
        }
    }
    let mut tenant_months = st.tenant_record_months(project);
    tenant_months.sort();
    let mut tenant_records = 0;
    for m in &tenant_months {
        let recs = st.load_tenant_record(project, m)?;
        for (tenant, rec) in recs {
            if rec.get("状态").and_then(|v| v.as_str()) == Some("异常")
                || rec.get("问题项").and_then(|v| v.as_array()).map(|a| !a.is_empty()).unwrap_or(false)
            {
                sync_tenant_into(&mut ledger, m, &tenant, &rec, false);
                tenant_records += 1;
            }
        }
    }
    save(st, project, &ledger)?;
    Ok(json!({
        "楼栋记录": fire_records,
        "承租记录": tenant_records,
        "台账总数": active_count(&ledger),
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
        if e["来源月份"].as_str() == Some(month) && e["楼宇名称"].as_str() == Some(building) {
            if e["源已删除"].as_bool() != Some(true) {
                e["源已删除"] = json!(true);
                e["更新时间"] = json!(now_stamp());
                n += 1;
            }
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
        if e["来源月份"].as_str() == Some(month) && e["楼宇名称"].as_str() == Some(tenant) {
            if e["源已删除"].as_bool() != Some(true) {
                e["源已删除"] = json!(true);
                e["更新时间"] = json!(now_stamp());
                n += 1;
            }
        }
    }
    save(st, project, &ledger)?;
    Ok(n)
}

pub fn export_xlsx(
    st: &AppState,
    project: &str,
    ids: &[String],
) -> Result<Value, String> {
    let _export_guard = st.lock_exports();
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
    crate::xlsx::write_ledger(&out_path, &rows)?;
    Ok(json!({
        "filename": out_path.file_name().map(|n| n.to_string_lossy().to_string()),
        "path": crate::docgen::download_url(&out_path, &st.root),
        "size": std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0),
    }))
}

pub fn export_rows(
    st: &AppState,
    project: &str,
    ids: &[String],
) -> Result<Vec<Value>, String> {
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

pub fn meta(st: &AppState, project: &str, ledger: &Value) -> Value {
    let buildings = project_buildings(st, project);
    let tenants = project_tenant_units(st, project);
    let staff = st
        .load_project(project)
        .ok()
        .and_then(|p| p.get("维保人员").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .unwrap_or_default();
    let staff: Vec<String> = regex::Regex::new(r"[\s、,，/]+")
        .unwrap()
        .split(&staff)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let mut floors: Vec<String> = Vec::new();
    let mut systems: Vec<String> = Vec::new();
    for e in entries(ledger) {
        if let Some(f) = e["楼层"].as_str().filter(|s| !s.is_empty()) {
            if !floors.iter().any(|x| x == f) {
                floors.push(f.to_string());
            }
        }
        if let Some(s) = e["来源系统"].as_str().filter(|s| !s.is_empty()) {
            if !systems.iter().any(|x| x == s) {
                systems.push(s.to_string());
            }
        }
    }
    floors.sort_by(|a, b| crate::store::name_cmp(a, b));
    json!({
        "楼栋": buildings,
        "承租单位": tenants,
        "维修人员": staff,
        "楼层": floors,
        "系统": systems,
    })
}

/// 给前端用的完整台账：记录 + 元数据 + 统计。
pub fn payload(st: &AppState, project: &str) -> Result<Value, String> {
    let ledger = load(st, project)?;
    let rows = entries(&ledger);
    let meta = meta(st, project, &ledger);
    let total = rows.len();
    let closed = rows.iter().filter(|e| !e["销号日期"].as_str().unwrap_or("").is_empty()).count();
    let source_deleted = rows.iter().filter(|e| e["源已删除"].as_bool() == Some(true)).count();
    let month = month_of(&today());
    let this_month = rows
        .iter()
        .filter(|e| e["发现日期"].as_str().map(|d| d.starts_with(&month)).unwrap_or(false))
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

    #[test]
    fn floor_and_similarity_helpers() {
        assert_eq!(norm_text("一层西门安全出口灯具故障"), "西门安全出口灯具故障");
        assert_eq!(norm_text("地下一层阀组间"), "b1阀组间");
        assert!(similarity("试验消火栓静水压力不足", "试验消火栓静水压力不足") > 0.99);
        assert!(floor_compatible("各层", "2"));
        assert!(floor_compatible("2F", "2"));
        assert!(!floor_compatible("1", "2"));
    }

    #[test]
    fn exact_duplicate_is_merged() {
        let mut entries = vec![json!({
            "id":"a","发现日期":"2026-08-08","楼宇名称":"创新楼","楼层":"全楼",
            "问题描述":"灭火器过期","销号日期":"2026-09-19","维修人员":"采购中标方","备注":"已更换",
            "来源":"Excel导入"
        })];
        let incoming = json!({
            "发现日期":"2026-08-10","楼宇名称":"创新楼","楼层":"全楼",
            "问题描述":"灭火器过期","销号日期":"2026-09-19","维修人员":"采购中标方","备注":"已更换",
            "来源":"Excel导入"
        });
        assert!(find_duplicate(&entries, &incoming).is_some());
        let idx = find_duplicate(&entries, &incoming).unwrap();
        entries[idx] = merge_entry(entries[idx].clone(), &incoming);
        assert_eq!(entries[idx]["发现日期"], "2026-08-08");
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn different_floor_is_not_merged() {
        let entries = vec![json!({
            "id":"a","发现日期":"2026-08-03","楼宇名称":"博学楼","楼层":"3",
            "问题描述":"应急照明灯具工作异常","来源":"Excel导入"
        })];
        let incoming = json!({
            "发现日期":"2026-08-03","楼宇名称":"博学楼","楼层":"2",
            "问题描述":"应急照明灯具工作异常","来源":"Excel导入"
        });
        assert!(find_duplicate(&entries, &incoming).is_none());
    }

    #[test]
    fn same_inspection_cross_source_merges() {
        let entries = vec![json!({
            "id":"a","发现日期":"2026-10-19","楼宇名称":"4#公寓","楼层":"",
            "问题描述":"风机测试有反馈但风机未启动","来源":"楼栋实测","来源键":"fire|x"
        })];
        let incoming = json!({
            "发现日期":"2026-10-19","楼宇名称":"4#公寓","楼层":"顶楼",
            "问题描述":"排烟风机测试有反馈但风机未启动","来源":"Excel导入"
        });
        assert!(find_duplicate(&entries, &incoming).is_some());
    }

    #[test]
    fn recurring_different_date_is_not_merged() {
        let entries = vec![json!({
            "id":"a","发现日期":"2026-09-21","楼宇名称":"西看台","楼层":"1",
            "问题描述":"大厅疏散指示灯脱落","来源":"Excel导入"
        })];
        let incoming = json!({
            "发现日期":"2026-10-24","楼宇名称":"西看台","楼层":"1",
            "问题描述":"大厅疏散指示灯具脱落","来源":"Excel导入"
        });
        assert!(find_duplicate(&entries, &incoming).is_none());
    }

    #[test]
    fn tenant_floor_prefix_and_meta() {
        assert_eq!(extract_floor("1F西门安全出口灯具脱落"), "1F");
        assert_eq!(extract_floor("一层西门安全出口灯具脱落"), "1F");
        assert!(strip_meta_prefix("上月检查的异常项未整改").is_some());
    }

    #[test]
    fn location_and_quantity_conflicts_are_not_merged() {
        let base = json!({
            "id":"a","发现日期":"2026-11-27","楼宇名称":"新食堂","楼层":"1F",
            "问题描述":"1F南门缺少安全出口灯具","来源":"承租单位","来源键":"tenant|x"
        });
        let incoming = json!({
            "发现日期":"2026-11-27","楼宇名称":"新食堂","楼层":"1F",
            "问题描述":"1F西门安全出口灯具脱落","来源":"承租单位"
        });
        assert!(find_duplicate(&[base.clone()], &incoming).is_none());

        let base2 = json!({
            "id":"b","发现日期":"2026-11-27","楼宇名称":"新食堂","楼层":"1F",
            "问题描述":"1F冷藏室门口消火栓内2具灭火器","来源":"承租单位"
        });
        let incoming2 = json!({
            "发现日期":"2026-11-27","楼宇名称":"新食堂","楼层":"1F",
            "问题描述":"1F东北角消火栓内2具灭火器","来源":"承租单位"
        });
        assert!(find_duplicate(&[base2], &incoming2).is_none());

        let base3 = json!({
            "id":"c","发现日期":"2026-11-27","楼宇名称":"老食堂","楼层":"2F",
            "问题描述":"2F北走道消火栓内2具灭火器","来源":"承租单位"
        });
        let incoming3 = json!({
            "发现日期":"2026-11-27","楼宇名称":"老食堂","楼层":"2F",
            "问题描述":"2F北走道中间消火栓内1具灭火器","来源":"承租单位"
        });
        assert!(find_duplicate(&[base3], &incoming3).is_none());
    }

    #[test]
    fn roof_test_hydrant_merges_with_top_floor() {
        let base = json!({
            "id":"a","发现日期":"2026-11-14","楼宇名称":"3#公寓","楼层":"楼顶",
            "问题描述":"楼顶试验消火栓无接头已修复","来源":"楼栋实测","来源键":"fire|x"
        });
        let incoming = json!({
            "发现日期":"2026-11-14","楼宇名称":"3#公寓","楼层":"7",
            "问题描述":"试验消火栓接口缺失","来源":"Excel导入"
        });
        assert!(find_duplicate(&[base], &incoming).is_some());
    }

    #[test]
    fn stricter_location_guards_keep_distinct_items() {
        assert!(!floor_compatible("1", "4.9.10.11"));
        assert!(!floor_compatible("楼顶", "4"));

        let a = json!({
            "id":"a","发现日期":"2026-08-03","楼宇名称":"博学楼","楼层":"2",
            "问题描述":"博学楼A栋2F西连廊一具应急照明灯具工作异常","来源":"Excel导入"
        });
        let b = json!({
            "发现日期":"2026-08-03","楼宇名称":"博学楼","楼层":"2",
            "问题描述":"博学楼B栋2F西连廊一具应急照明灯具工作异常","来源":"Excel导入"
        });
        assert!(find_duplicate(&[a], &b).is_none());

        let c = json!({
            "id":"c","发现日期":"2026-11-29","楼宇名称":"求是楼","楼层":"2",
            "问题描述":"北楼2F报告厅内疏散指示灯脱落","来源":"Excel导入"
        });
        let d = json!({
            "发现日期":"2026-11-29","楼宇名称":"求是楼","楼层":"2",
            "问题描述":"北楼2F报告厅南墙疏散指示灯脱落导致线路断开","来源":"Excel导入"
        });
        assert!(find_duplicate(&[c], &d).is_none());

        let e = json!({
            "id":"e","发现日期":"2026-08-26","楼宇名称":"创新楼","楼层":"1",
            "问题描述":"工会驿站 楼梯口处消火栓箱内消防水带、消防水枪头缺失","来源":"Excel导入"
        });
        let f = json!({
            "发现日期":"2026-08-26","楼宇名称":"创新楼","楼层":"1",
            "问题描述":"工会驿站 东楼梯口处消火栓箱内消防水带、消防水枪头缺失","来源":"Excel导入"
        });
        assert!(find_duplicate(&[e], &f).is_none());
    }

    #[test]
    fn fan_synonym_merges_same_event() {
        let base = json!({
            "id":"a","发现日期":"2026-10-20","楼宇名称":"博学楼","楼层":"",
            "问题描述":"博学楼C西侧风机手动测试未启动","来源":"楼栋实测","来源键":"fire|x"
        });
        let incoming = json!({
            "发现日期":"2026-10-20","楼宇名称":"博学楼","楼层":"顶楼",
            "问题描述":"C西侧排烟风机手动测试未启动","来源":"Excel导入"
        });
        assert!(find_duplicate(&[base], &incoming).is_some());
    }

    #[test]
    fn floor_two_and_two_f_merge_same_event() {
        let base = json!({
            "id":"a","发现日期":"2026-11-15","楼宇名称":"新风雨操场","楼层":"2F",
            "问题描述":"2F2027室排烟口连接处损坏","来源":"楼栋实测","来源键":"fire|x"
        });
        let incoming = json!({
            "发现日期":"2026-11-15","楼宇名称":"新风雨操场","楼层":"2",
            "问题描述":"2027房间排烟机排烟口软连接破损","来源":"Excel导入"
        });
        assert!(find_duplicate(&[base], &incoming).is_some());
    }

    #[test]
    fn damage_synonyms_merge_same_event() {
        let base = json!({
            "id":"a","发现日期":"2026-10-21","楼宇名称":"11#公寓","楼层":"",
            "问题描述":"部分消火栓箱玻璃损坏","来源":"楼栋实测","来源键":"fire|x"
        });
        let incoming = json!({
            "发现日期":"2026-10-21","楼宇名称":"11#公寓","楼层":"5",
            "问题描述":"消火栓箱小玻璃破碎","来源":"Excel导入"
        });
        assert!(find_duplicate(&[base], &incoming).is_some());
    }

    #[test]
    fn sync_round_trip_between_ledger_and_sources() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("itm_ledger_it_{stamp}"));
        let st = AppState::new(root.clone());
        st.save_project(
            "测试项目",
            &json!({
                "项目名称":"测试项目",
                "维保人员":"张三 李四",
                "楼栋":[{"名称":"1#楼","系统":[{"名称":"消火栓系统"}]}]
            }),
        )
        .unwrap();
        st.save_tenant_base("测试项目", &json!({"承租单位":["老食堂"], "检查问题项":[]}))
            .unwrap();

        // 台账新增 → 写入楼栋实测
        let fire = save_entry(
            &st,
            "测试项目",
            &json!({
                "发现日期":"2026-12-01","楼宇名称":"1#楼","楼层":"2",
                "问题描述":"灭火器过期","销号日期":"","维修人员":"","备注":""
            }),
            true,
        )
        .unwrap();
        assert_eq!(fire["来源"], "楼栋实测");
        let recs = st.load_record("测试项目", "2026-12").unwrap();
        let anomalies: Vec<String> = recs["1#楼"]["系统"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|s| s["异常"].as_array().cloned().unwrap_or_default())
            .filter_map(|a| a["描述"].as_str().map(|s| s.to_string()))
            .collect();
        assert!(anomalies.iter().any(|x| x == "灭火器过期"));

        // 源记录新增异常 → 自动补台账
        let mut rec = recs.get("1#楼").cloned().unwrap();
        rec["系统"].as_array_mut().unwrap().push(json!({
            "名称":"其他","状态":"部分异常","异常":[{"描述":"疏散指示不亮","楼层":"3"}]
        }));
        let mut recs2 = recs.clone();
        recs2.insert("1#楼".to_string(), rec.clone());
        st.save_record("测试项目", "2026-12", &recs2).unwrap();
        sync_fire_saved(&st, "测试项目", "2026-12", "1#楼", &rec).unwrap();
        let ledger = load(&st, "测试项目").unwrap();
        assert!(entries(&ledger)
            .iter()
            .any(|e| e["问题描述"] == "疏散指示不亮"));
        assert!(entries(&ledger)
            .iter()
            .all(|e| !e["id"].as_str().unwrap_or("").is_empty()));

        // 台账新增 → 写入承租单位检查
        let tenant = save_entry(
            &st,
            "测试项目",
            &json!({
                "发现日期":"2026-12-02","楼宇名称":"老食堂","楼层":"1F",
                "问题描述":"灭火器过期","销号日期":"","维修人员":"","备注":""
            }),
            true,
        )
        .unwrap();
        assert_eq!(tenant["来源"], "承租单位");
        let trs = st.load_tenant_record("测试项目", "2026-12").unwrap();
        let problems: Vec<String> = trs["老食堂"]["问题项"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|x| x.as_str().map(|s| s.to_string()))
            .collect();
        assert!(problems.iter().any(|x| x == "1F灭火器过期"));

        // 源记录新增问题项 → 自动补台账；重复同步不复制
        let mut trec = trs.get("老食堂").cloned().unwrap();
        trec["问题项"].as_array_mut().unwrap().push(json!("2F疏散指示不亮"));
        let mut all = trs.clone();
        all.insert("老食堂".to_string(), trec.clone());
        st.save_tenant_record("测试项目", "2026-12", &all).unwrap();
        sync_tenant_saved(&st, "测试项目", "2026-12", "老食堂", &trec).unwrap();
        let before = entries(&load(&st, "测试项目").unwrap()).len();
        sync_tenant_saved(&st, "测试项目", "2026-12", "老食堂", &trec).unwrap();
        let after = entries(&load(&st, "测试项目").unwrap()).len();
        assert_eq!(before, after);
        assert!(entries(&load(&st, "测试项目").unwrap())
            .iter()
            .any(|e| e["问题描述"] == "2F疏散指示不亮"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn merge_fills_repair_fields_without_losing_source() {
        let existing = json!({
            "id":"a","发现日期":"2026-10-23","楼宇名称":"1#公寓","楼层":"各层",
            "问题描述":"部分应急灯具脱落","销号日期":"","维修人员":"","备注":"",
            "来源":"楼栋实测","来源键":"fire|x"
        });
        let incoming = json!({
            "发现日期":"2026-10-23","楼宇名称":"1#公寓","楼层":"各层",
            "问题描述":"部分应急灯具脱落","销号日期":"2026-10-23","维修人员":"谢赛赛、刘通","备注":"已现场紧固恢复",
            "来源":"Excel导入"
        });
        let m = merge_entry(existing, &incoming);
        assert_eq!(m["销号日期"], "2026-10-23");
        assert_eq!(m["维修人员"], "谢赛赛、刘通");
        assert_eq!(m["来源"], "楼栋实测");
        assert_eq!(m["来源键"], "fire|x");
    }
}
