//! 字段级因果合并。
//!
//! 规则只有三条：
//! 1. 因果更晚的一方胜出（依赖向量能证明「我看到过你的修改」）。
//! 2. 双方并发（谁也看不到谁）时，按 `(HLC, 设备 ID)` 定一个确定赢家。
//! 3. 并发落败的一方绝不丢弃——交给调用方放入冲突收件箱。
//!
//! 于是：应用顺序无关、重复应用幂等、所有副本最终一致。

use crate::ids::DeviceId;
use crate::op::{Deps, Stamp};
use crate::value::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldState {
    pub value: Value,
    pub stamp: Stamp,
    /// 写这个值的操作在创建时看到的依赖（用来判断它是否「已经知道」对方的修改）。
    pub deps: Deps,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LostValue {
    pub field: String,
    pub value: Value,
    pub stamp: Stamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Applied,
    Ignored,
    Conflict,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Merge {
    /// `None` 表示当前状态不变（忽略或落败）。
    pub state: Option<FieldState>,
    /// 并发落败的一方；调用方必须存档，不能丢。
    pub lost: Option<LostValue>,
    pub outcome: Outcome,
}

/// `a` 是否因果上晚于 `b`。
fn causally_after(a: &Stamp, a_deps: &Deps, b: &Stamp) -> bool {
    if a.device == b.device {
        a.seq > b.seq
    } else {
        a_deps.knows(&b.device, b.seq)
    }
}

fn tie_break_winner(incoming: &Stamp, current: &Stamp) -> bool {
    (incoming.hlc, incoming.device) > (current.hlc, current.device)
}

pub fn merge_field(
    field: &str,
    current: Option<&FieldState>,
    incoming: &Value,
    stamp: &Stamp,
    deps: &Deps,
) -> Merge {
    let incoming_state = || FieldState {
        value: incoming.clone(),
        stamp: *stamp,
        deps: deps.clone(),
    };

    let Some(cur) = current else {
        return Merge {
            state: Some(incoming_state()),
            lost: None,
            outcome: Outcome::Applied,
        };
    };

    // 同一条 Op（同设备同序号）重复应用必须幂等忽略，不得落入并发分支把自身报为 Conflict。
    if stamp.device == cur.stamp.device && stamp.seq == cur.stamp.seq {
        return Merge {
            state: None,
            lost: None,
            outcome: Outcome::Ignored,
        };
    }

    let incoming_after = causally_after(stamp, deps, &cur.stamp);
    let current_after = causally_after(&cur.stamp, &cur.deps, stamp);

    if incoming_after && !current_after {
        return Merge {
            state: Some(incoming_state()),
            lost: None,
            outcome: Outcome::Applied,
        };
    }
    if current_after && !incoming_after {
        return Merge {
            state: None,
            lost: None,
            outcome: Outcome::Ignored,
        };
    }

    // 并发（或极端情况下互相可见——按并发保守处理）。
    if tie_break_winner(stamp, &cur.stamp) {
        Merge {
            state: Some(incoming_state()),
            lost: Some(LostValue {
                field: field.to_string(),
                value: cur.value.clone(),
                stamp: cur.stamp,
            }),
            outcome: Outcome::Conflict,
        }
    } else {
        Merge {
            state: None,
            lost: Some(LostValue {
                field: field.to_string(),
                value: incoming.clone(),
                stamp: *stamp,
            }),
            outcome: Outcome::Conflict,
        }
    }
}

/// 便捷构造：给定设备、序号、时钟，产出字段状态（测试与导入器使用）。
pub fn state(device: DeviceId, seq: u64, hlc: crate::clock::Hlc, value: Value) -> FieldState {
    FieldState {
        value,
        stamp: Stamp { device, seq, hlc },
        deps: Deps::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::Hlc;
    use crate::ids::Id128;

    fn dev(name: &str) -> DeviceId {
        Id128::derive("device", &[name])
    }

    fn hlc(ms: u64, c: u16) -> Hlc {
        Hlc::new(ms, c)
    }

    #[test]
    fn identical_stamp_apply_is_ignored_idempotent() {
        let a = dev("A");
        let cur = FieldState {
            value: Value::text("同值"),
            stamp: Stamp { device: a, seq: 3, hlc: hlc(100, 1) },
            deps: Deps::new(),
        };
        let m = merge_field(
            "remark",
            Some(&cur),
            &Value::text("同值"),
            &Stamp { device: a, seq: 3, hlc: hlc(100, 1) },
            &Deps::new(),
        );
        assert_eq!(m.outcome, Outcome::Ignored, "完全相同的 Op 重复应用必须幂等忽略");
        assert!(m.lost.is_none(), "重复应用同一条 Op 不得把自己报为冲突落败值");
    }

    #[test]
    fn causal_write_wins_without_conflict() {
        let a = dev("A");
        let b = dev("B");
        let mut deps = Deps::new();
        deps.observe(a, 1);
        let cur = FieldState {
            value: Value::text("旧"),
            stamp: Stamp {
                device: a,
                seq: 1,
                hlc: hlc(1, 0),
            },
            deps: Deps::new(),
        };
        let m = merge_field(
            "name",
            Some(&cur),
            &Value::text("新"),
            &Stamp {
                device: b,
                seq: 1,
                hlc: hlc(2, 0),
            },
            &deps,
        );
        assert_eq!(m.outcome, Outcome::Applied);
        assert_eq!(m.state.unwrap().value, Value::text("新"));
        assert!(m.lost.is_none());
    }

    #[test]
    fn concurrent_older_hlc_loses_but_is_archived() {
        let a = dev("A");
        let b = dev("B");
        let mut deps = Deps::new();
        deps.observe(a, 1);
        let cur = FieldState {
            value: Value::text("新"),
            stamp: Stamp {
                device: a,
                seq: 1,
                hlc: hlc(5, 0),
            },
            deps,
        };
        let m = merge_field(
            "name",
            Some(&cur),
            &Value::text("旧"),
            &Stamp {
                device: b,
                seq: 1,
                hlc: hlc(1, 0),
            },
            &Deps::new(),
        );
        // 双方互相没看见：不是「过期」，是并发。HLC 旧的一方落败，但必须存档。
        assert_eq!(m.outcome, Outcome::Conflict);
        assert!(m.state.is_none());
        assert_eq!(m.lost.unwrap().value, Value::text("旧"));
    }

    #[test]
    fn concurrent_conflict_is_deterministic_and_archived() {
        let a = dev("A");
        let b = dev("B");
        let cur = FieldState {
            value: Value::text("A值"),
            stamp: Stamp {
                device: a,
                seq: 1,
                hlc: hlc(10, 0),
            },
            deps: Deps::new(),
        };
        let m = merge_field(
            "name",
            Some(&cur),
            &Value::text("B值"),
            &Stamp {
                device: b,
                seq: 1,
                hlc: hlc(10, 0),
            },
            &Deps::new(),
        );
        assert_eq!(m.outcome, Outcome::Conflict);
        // HLC 相同，设备 ID 大的赢：结果必须与到达顺序无关。
        if b > a {
            assert_eq!(
                m.state.as_ref().map(|s| s.value.clone()),
                Some(Value::text("B值"))
            );
            assert_eq!(m.lost.unwrap().value, Value::text("A值"));
        } else {
            assert!(m.state.is_none());
            assert_eq!(m.lost.unwrap().value, Value::text("B值"));
        }
    }

    #[test]
    fn same_device_later_seq_always_wins() {
        let a = dev("A");
        let cur = FieldState {
            value: Value::text("1"),
            stamp: Stamp {
                device: a,
                seq: 1,
                hlc: hlc(100, 0),
            },
            deps: Deps::new(),
        };
        let m = merge_field(
            "name",
            Some(&cur),
            &Value::text("2"),
            &Stamp {
                device: a,
                seq: 2,
                hlc: hlc(50, 0),
            },
            &Deps::new(),
        );
        assert_eq!(m.outcome, Outcome::Applied);
        assert_eq!(m.state.unwrap().value, Value::text("2"));
    }
}
