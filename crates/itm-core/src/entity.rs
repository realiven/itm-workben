//! 实体：一组字段状态。身份稳定，字段各自带因果时间戳。
//!
//! 删除是保留字段 `deleted = true`（同样参与合并），所以「删了又被恢复」
//! 和「并发删除/修改」都有确定结果，旧墓碑不会重新杀死新数据。

use std::collections::BTreeMap;

use crate::ids::EntityId;
use crate::merge::{FieldState, merge_field};
use crate::op::{EntityKind, Op};
use crate::value::Value;

pub use crate::merge::LostValue;

/// 保留字段：整个实体的逻辑删除。
pub const DELETED: &str = "deleted";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entity {
    pub kind: EntityKind,
    pub id: EntityId,
    pub fields: BTreeMap<String, FieldState>,
}

impl Entity {
    pub fn new(kind: EntityKind, id: EntityId) -> Self {
        Self {
            kind,
            id,
            fields: BTreeMap::new(),
        }
    }

    /// 应用一条操作，返回所有并发落败的值（调用方写入冲突收件箱）。
    pub fn apply(&mut self, op: &Op) -> Vec<LostValue> {
        let mut lost = Vec::new();
        if op.kind != self.kind || op.entity != self.id {
            return lost;
        }
        let stamp = op.stamp();
        for (field, value) in &op.fields {
            let merged = merge_field(field, self.fields.get(field), value, &stamp, &op.deps);
            if let Some(next) = merged.state {
                self.fields.insert(field.clone(), next);
            }
            if let Some(l) = merged.lost {
                lost.push(l);
            }
        }
        lost
    }

    pub fn field(&self, name: &str) -> Option<&FieldState> {
        self.fields.get(name)
    }

    pub fn value(&self, name: &str) -> Option<&Value> {
        self.fields.get(name).map(|f| &f.value)
    }

    /// 去空文本：界面与投影里「空」和「没有」等价。
    pub fn text(&self, name: &str) -> Option<&str> {
        self.fields
            .get(name)
            .and_then(|f| f.value.as_text())
            .filter(|s| !s.is_empty())
    }

    pub fn is_deleted(&self) -> bool {
        self.fields
            .get(DELETED)
            .and_then(|f| f.value.as_bool())
            .unwrap_or(false)
    }

    /// 当前字段快照（不含时间戳），用于投影、导出、测试比较。
    pub fn snapshot(&self) -> BTreeMap<String, Value> {
        self.fields
            .iter()
            .map(|(k, v)| (k.clone(), v.value.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::Hlc;
    use crate::ids::{DeviceId, Id128};
    use crate::op::{Deps, Op, ZERO_HASH};

    fn dev(name: &str) -> DeviceId {
        Id128::derive("device", &[name])
    }

    fn op(
        device: DeviceId,
        seq: u64,
        ms: u64,
        deps: Deps,
        id: EntityId,
        fields: &[(&str, Value)],
    ) -> Op {
        let mut map = BTreeMap::new();
        for (k, v) in fields {
            map.insert((*k).to_string(), v.clone());
        }
        Op::new(
            device,
            seq,
            Hlc::new(ms, 0),
            deps,
            EntityKind::Building,
            id,
            map,
            ZERO_HASH,
        )
    }

    #[test]
    fn rename_keeps_identity() {
        let a = dev("A");
        let id = Id128::derive("building", &["1#公寓"]);
        let mut e = Entity::new(EntityKind::Building, id);
        e.apply(&op(
            a,
            1,
            1,
            Deps::new(),
            id,
            &[("name", Value::text("1#公寓"))],
        ));
        let id_before = e.id;
        e.apply(&op(
            a,
            2,
            2,
            Deps::new(),
            id,
            &[("name", Value::text("一号公寓"))],
        ));
        assert_eq!(e.id, id_before);
        assert_eq!(e.text("name"), Some("一号公寓"));
    }

    #[test]
    fn delete_and_revive_are_ordered() {
        let a = dev("A");
        let id = Id128::derive("building", &["x"]);
        let mut e = Entity::new(EntityKind::Building, id);
        e.apply(&op(
            a,
            1,
            1,
            Deps::new(),
            id,
            &[(DELETED, Value::Bool(true))],
        ));
        assert!(e.is_deleted());
        e.apply(&op(
            a,
            2,
            2,
            Deps::new(),
            id,
            &[(DELETED, Value::Bool(false))],
        ));
        assert!(!e.is_deleted());
    }

    #[test]
    fn concurrent_field_writes_keep_loser() {
        let a = dev("A");
        let b = dev("B");
        let id = Id128::derive("building", &["x"]);
        let mut e = Entity::new(EntityKind::Building, id);
        let lost_a = e.apply(&op(
            a,
            1,
            10,
            Deps::new(),
            id,
            &[("name", Value::text("甲"))],
        ));
        let lost_b = e.apply(&op(
            b,
            1,
            10,
            Deps::new(),
            id,
            &[("name", Value::text("乙"))],
        ));
        let total = lost_a.len() + lost_b.len();
        assert_eq!(total, 1, "并发必须有且仅有一个落败值被存档");
    }
}
