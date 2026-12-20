//! 台账投影。
//!
//! 台账行不是一条独立存储的事实：它由「来源实体 + 人工覆盖」实时算出来。
//! 这样重建一万次结果都一样，源记录改名、合并、删除都不会留下孤儿行。

use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LedgerKind {
    Fire,
    Tenant,
    Manual,
}

impl LedgerKind {
    pub fn tag(self) -> &'static str {
        match self {
            Self::Fire => "fire",
            Self::Tenant => "tenant",
            Self::Manual => "manual",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Fire => "楼栋实测",
            Self::Tenant => "承租单位",
            Self::Manual => "手工录入",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LedgerSource {
    pub source_key: String,
    pub kind: LedgerKind,
    pub project: String,
    pub building: String,
    pub month: String,
    pub system: String,
    pub desc: String,
    pub found_date: String,
}

impl LedgerSource {
    pub fn fire(
        project: impl Into<String>,
        building: impl Into<String>,
        month: impl Into<String>,
        system: impl Into<String>,
        source_id: &str,
        desc: impl Into<String>,
        found_date: impl Into<String>,
    ) -> Self {
        Self {
            source_key: format!("anomaly:{source_id}"),
            kind: LedgerKind::Fire,
            project: project.into(),
            building: building.into(),
            month: month.into(),
            system: system.into(),
            desc: desc.into(),
            found_date: found_date.into(),
        }
    }

    pub fn tenant(
        project: impl Into<String>,
        tenant: impl Into<String>,
        month: impl Into<String>,
        source_id: &str,
        desc: impl Into<String>,
        found_date: impl Into<String>,
    ) -> Self {
        Self {
            source_key: format!("tenant_issue:{source_id}"),
            kind: LedgerKind::Tenant,
            project: project.into(),
            building: tenant.into(),
            month: month.into(),
            system: String::new(),
            desc: desc.into(),
            found_date: found_date.into(),
        }
    }

    pub fn manual(
        project: impl Into<String>,
        building: impl Into<String>,
        month: impl Into<String>,
        system: impl Into<String>,
        manual_id: &str,
        desc: impl Into<String>,
        found_date: impl Into<String>,
    ) -> Self {
        Self {
            source_key: format!("manual:{manual_id}"),
            kind: LedgerKind::Manual,
            project: project.into(),
            building: building.into(),
            month: month.into(),
            system: system.into(),
            desc: desc.into(),
            found_date: found_date.into(),
        }
    }
}

/// 源描述可能一条里写了多个问题（用；。换行分隔），拆成单条台账行。
/// 太短的片段（如「未配置」）并回上一条，避免拆出残句；拆分规则与旧版一致。
pub fn split_source_issue(text: &str) -> Vec<String> {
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

/// 拆分后的台账来源键：第一段沿用原键，其余追加 `#N`（与旧版来源 ID 一致）。
pub fn split_source_key(source_key: &str, index: usize) -> String {
    if index == 0 {
        source_key.to_string()
    } else {
        format!("{source_key}#{}", index + 1)
    }
}

/// 人工字段：唯一写进同步日志的台账内容。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LedgerOverride {
    pub remark: String,
    pub repairer: String,
    pub close_date: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LedgerRow {
    pub source_key: String,
    pub kind: LedgerKind,
    pub project: String,
    pub building: String,
    pub month: String,
    pub system: String,
    pub desc: String,
    pub found_date: String,
    pub remark: String,
    pub repairer: String,
    pub close_date: String,
    pub source_deleted: bool,
}

/// 确定性投影：同一组输入永远得到逐字段相同的行（含顺序）。
pub fn build_rows(
    sources: &[LedgerSource],
    overrides: &BTreeMap<String, LedgerOverride>,
    deleted: &BTreeSet<String>,
) -> Vec<LedgerRow> {
    // 先按 source_key 去重（同一来源只留第一条），保证重复输入不会产生重复行。
    let mut by_key: BTreeMap<&str, &LedgerSource> = BTreeMap::new();
    for s in sources {
        by_key.entry(s.source_key.as_str()).or_insert(s);
    }

    let mut rows: Vec<LedgerRow> = by_key
        .into_values()
        .map(|s| {
            let o = overrides.get(&s.source_key).cloned().unwrap_or_default();
            LedgerRow {
                source_key: s.source_key.clone(),
                kind: s.kind,
                project: s.project.clone(),
                building: s.building.clone(),
                month: s.month.clone(),
                system: s.system.clone(),
                desc: s.desc.clone(),
                found_date: s.found_date.clone(),
                remark: o.remark,
                repairer: o.repairer,
                close_date: o.close_date,
                source_deleted: deleted.contains(&s.source_key),
            }
        })
        .collect();

    rows.sort_by(|a, b| {
        (
            &a.project,
            &a.month,
            &a.building,
            &a.system,
            &a.found_date,
            &a.source_key,
        )
            .cmp(&(
                &b.project,
                &b.month,
                &b.building,
                &b.system,
                &b.found_date,
                &b.source_key,
            ))
    });
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(id: &str, building: &str) -> LedgerSource {
        LedgerSource::fire(
            "亳州学院",
            building,
            "2026-10",
            "防烟排烟系统",
            id,
            "风机未动作",
            "2026-10-23",
        )
    }

    #[test]
    fn projection_is_idempotent_and_sorted() {
        let sources = vec![source("b", "2#公寓"), source("a", "1#公寓")];
        let overrides = BTreeMap::new();
        let deleted = BTreeSet::new();
        let first = build_rows(&sources, &overrides, &deleted);
        let mut shuffled = sources.clone();
        shuffled.reverse();
        let second = build_rows(&shuffled, &overrides, &deleted);
        assert_eq!(first, second);
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].building, "1#公寓");
    }

    #[test]
    fn overrides_apply_and_deleted_is_derived() {
        let sources = vec![source("a", "1#公寓")];
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "anomaly:a".to_string(),
            LedgerOverride {
                remark: "已换风机".into(),
                repairer: "张三".into(),
                close_date: "2026-11-01".into(),
            },
        );
        let mut deleted = BTreeSet::new();
        deleted.insert("anomaly:a".to_string());
        let rows = build_rows(&sources, &overrides, &deleted);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].remark, "已换风机");
        assert_eq!(rows[0].repairer, "张三");
        assert!(rows[0].source_deleted);
    }

    #[test]
    fn duplicate_sources_collapse_to_one_row() {
        let sources = vec![source("a", "1#公寓"), source("a", "1#公寓")];
        let rows = build_rows(&sources, &BTreeMap::new(), &BTreeSet::new());
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn source_issue_split_matches_legacy_rules() {
        assert_eq!(split_source_issue(""), Vec::<String>::new());
        assert_eq!(split_source_issue("单个问题"), vec!["单个问题"]);
        assert_eq!(
            split_source_issue("试验消火栓静水压力不足；部分消火栓箱玻璃损坏"),
            vec!["试验消火栓静水压力不足", "部分消火栓箱玻璃损坏"]
        );
        assert_eq!(
            split_source_issue("灭火器过期；未配置"),
            vec!["灭火器过期；未配置"],
            "过短片段并回上一条"
        );
        assert_eq!(
            split_source_issue("应急灯不亮。安全出口堵塞"),
            vec!["应急灯不亮", "安全出口堵塞"]
        );
        assert_eq!(split_source_key("anomaly:x", 0), "anomaly:x");
        assert_eq!(split_source_key("anomaly:x", 1), "anomaly:x#2");
        assert_eq!(split_source_key("anomaly:x", 2), "anomaly:x#3");
    }

    #[test]
    fn manual_rows_are_facts_not_derived() {
        let sources = vec![LedgerSource::manual(
            "亳州学院",
            "图书馆",
            "2026-10",
            "",
            "m1",
            "应急灯不亮",
            "2026-10-20",
        )];
        let rows = build_rows(&sources, &BTreeMap::new(), &BTreeSet::new());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, LedgerKind::Manual);
    }
}
