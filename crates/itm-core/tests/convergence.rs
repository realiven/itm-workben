//! 收敛性测试：同一批操作，无论以什么顺序、重复多少次到达，
//! 所有副本最终必须得到完全相同的字段状态。

use std::collections::BTreeMap;

use itm_core::{
    clock::Hlc,
    entity::Entity,
    ids::{DeviceId, EntityId, Id128},
    op::{Deps, EntityKind, Op, OpLog, ZERO_HASH},
    value::Value,
};

fn dev(name: &str) -> DeviceId {
    Id128::derive("device", &[name])
}

fn entity_id() -> EntityId {
    Id128::derive("building", &["亳州学院", "1#公寓"])
}

fn make_op(
    device: DeviceId,
    seq: u64,
    ms: u64,
    deps: &[(DeviceId, u64)],
    fields: &[(&str, &str)],
) -> Op {
    let mut d = Deps::new();
    for (device, seq) in deps {
        d.observe(*device, *seq);
    }
    let mut f = BTreeMap::new();
    for (k, v) in fields {
        f.insert((*k).to_string(), Value::text(*v));
    }
    Op::new(
        device,
        seq,
        Hlc::new(ms, 0),
        d,
        EntityKind::Building,
        entity_id(),
        f,
        ZERO_HASH,
    )
}

/// 把一个操作集合按给定顺序喂给副本。
fn feed(order: &[&Op]) -> BTreeMap<String, Value> {
    let mut e = Entity::new(EntityKind::Building, entity_id());
    for op in order {
        e.apply(op);
    }
    e.snapshot()
}

#[test]
fn all_permutations_converge() {
    let a = dev("A");
    let b = dev("B");
    let c = dev("C");

    // A、B 并发改同一个字段；A 随后改日期；C 看到 A 全部之后改备注。
    let a1 = make_op(a, 1, 100, &[], &[("name", "A 的名"), ("note", "A 备注")]);
    let b1 = make_op(b, 1, 100, &[], &[("name", "B 的名")]);
    let a2 = make_op(a, 2, 200, &[(a, 1)], &[("date", "2026-10-23")]);
    let c1 = make_op(
        c,
        1,
        300,
        &[(a, 2), (b, 1)],
        &[("note", "C 看到全部后改的")],
    );

    let ops: Vec<&Op> = vec![&a1, &b1, &a2, &c1];
    let mut perms = 0usize;
    // 4 个操作全排列（24 种），每一种都必须收敛到同一结果。
    for p0 in 0..4 {
        for p1 in 0..4 {
            if p1 == p0 {
                continue;
            }
            for p2 in 0..4 {
                if p2 == p0 || p2 == p1 {
                    continue;
                }
                for p3 in 0..4 {
                    if p3 == p0 || p3 == p1 || p3 == p2 {
                        continue;
                    }
                    let order = vec![ops[p0], ops[p1], ops[p2], ops[p3]];
                    let snap = feed(&order);
                    // 用第一次的结果做基准。
                    if perms == 0 {
                        assert_eq!(
                            snap.get("date").and_then(|v| v.as_text()),
                            Some("2026-10-23")
                        );
                        assert_eq!(
                            snap.get("note").and_then(|v| v.as_text()),
                            Some("C 看到全部后改的")
                        );
                    } else {
                        assert_eq!(
                            snap,
                            feed(&[ops[0], ops[1], ops[2], ops[3]]),
                            "顺序 {order:?} 不收敛"
                        );
                    }
                    perms += 1;
                }
            }
        }
    }
    assert_eq!(perms, 24);
}

#[test]
fn replay_is_idempotent() {
    let a = dev("A");
    let op = make_op(a, 1, 1, &[], &[("name", "一号公寓")]);
    let once = feed(&[&op]);
    let twice = feed(&[&op, &op, &op]);
    assert_eq!(once, twice);
}

#[test]
fn causal_order_beats_wall_clock_skew() {
    let a = dev("A");
    let b = dev("B");
    // B 的物理时钟更晚，但它没看到 A 的修改：这属于并发，不是「后改」。
    let a1 = make_op(a, 1, 100, &[], &[("name", "A")]);
    let b1 = make_op(b, 1, 900, &[], &[("name", "B")]);

    // A 看到 B 之后又改：必须赢，即使物理时钟比 B 更早（因果优先于墙钟）。
    // 若改成与 b1 相同的 900ms，测试也可能靠设备 ID 决胜通过，测不出因果。
    let a2 = make_op(a, 2, 500, &[(b, 1)], &[("name", "A 最终")]);

    let mut e = Entity::new(EntityKind::Building, entity_id());
    e.apply(&a1);
    e.apply(&b1);
    e.apply(&a2);
    assert_eq!(e.text("name"), Some("A 最终"));
}

#[test]
fn oplog_rejects_conflicting_duplicate() {
    let a = dev("A");
    let op = make_op(a, 1, 1, &[], &[("name", "X")]);
    let mut log = OpLog::new();
    log.insert(op.clone()).unwrap();
    assert!(!log.insert(op.clone()).unwrap());
    let mut altered = op;
    altered.fields.insert("name".into(), Value::text("Y"));
    assert!(log.insert(altered).is_err());
}

#[test]
fn oplog_chain_verifies_in_sequence() {
    let a = dev("A");
    let mut first = make_op(a, 1, 1, &[], &[("name", "一")]);
    first.prev = ZERO_HASH;
    let mut second = make_op(a, 2, 2, &[(a, 1)], &[("name", "二")]);
    second.prev = first.hash();
    let mut log = OpLog::new();
    log.insert(first).unwrap();
    log.insert(second).unwrap();
    log.verify().unwrap();
    assert_eq!(log.head(&a), 2);
}
