//! store 同步日志测试：链、幂等、乱序拒绝、字段级 LWW 收敛、删除复活。

use itm_core::op::ZERO_HASH;
use itm_core::{Deps, DeviceId, EntityKind, Hlc, Id128, Op, Value};
use std::collections::BTreeMap;
use itm_store::{
    FindingSave, InspectionEntry, IssueSave, LedgerEdit, ManualLedger, OpSigner, Store,
    TenantVisitEntry,
};

struct FakeSigner {
    device: DeviceId,
}

impl OpSigner for FakeSigner {
    fn device(&self) -> DeviceId {
        self.device
    }

    fn sign(&self, bytes: &[u8]) -> [u8; 64] {
        // 测试签名器：内容参与运算即可，不提供密码学保证。
        let mut sig = [0u8; 64];
        for (i, b) in bytes.iter().enumerate() {
            sig[i % 64] = sig[i % 64].wrapping_mul(31).wrapping_add(*b);
        }
        sig[63] = 1;
        sig
    }

    fn ed25519_public(&self) -> [u8; 32] {
        [0u8; 32]
    }
}

fn open(dir: &std::path::Path, name: &str, device: u8) -> Store {
    let mut store = Store::open(&dir.join(name)).unwrap();
    store
        .enable_sync(Box::new(FakeSigner {
            device: DeviceId::from_bytes([device; 16]),
        }))
        .unwrap();
    store
}

/// 临时目录放在 target/test-tmp 下，符合项目约定。
fn tmp() -> tempfile::TempDir {
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix("sync-ops-")
        .tempdir_in(base)
        .unwrap()
}

fn inspection(id: &str) -> InspectionEntry {
    InspectionEntry {
        id: id.into(),
        project: "亳州学院".into(),
        building: "图书馆".into(),
        month: "2026-12".into(),
        date: "2026-12-20".into(),
        handling: "正常".into(),
    }
}

fn visit(id: &str) -> TenantVisitEntry {
    TenantVisitEntry {
        id: id.into(),
        project: "亳州学院".into(),
        tenant: "一号食堂".into(),
        month: "2026-12".into(),
        date: "2026-12-21".into(),
        status: "正常".into(),
        advice: "保持".into(),
    }
}

#[test]
fn local_writes_create_chained_signed_ops() {
    let dir = tmp();
    let mut a = open(dir.path(), "a.db", 1);

    a.add_inspection(&inspection("i1")).unwrap();
    a.save_inspection_edit("i1", "2026-12-21", "已处理").unwrap();

    let dev = a.device_id();
    let heads = a.heads().unwrap();
    assert_eq!(heads.len(), 1);
    assert_eq!(heads[0].seq, 2);

    let ops = a.ops_after(dev, 0, 10).unwrap();
    assert_eq!(ops.len(), 2);
    assert!(ops[0].is_signed() && ops[1].is_signed());
    assert_eq!(ops[0].seq, 1);
    assert_eq!(ops[1].seq, 2);
    assert_eq!(ops[0].deps.get(&dev), 0);
    assert_eq!(ops[1].deps.get(&dev), 1);
    assert_eq!(ops[1].prev, ops[0].hash());
    assert_eq!(ops[0].entity, ops[1].entity);
    assert_eq!(heads[0].hash, ops[1].hash());
}

#[test]
fn two_stores_converge_for_concurrent_edits() {
    let dir = tmp();
    let mut a = open(dir.path(), "a.db", 1);
    let mut b = open(dir.path(), "b.db", 2);

    a.add_inspection(&inspection("i1")).unwrap();
    b.add_tenant_visit(&visit("v1")).unwrap();
    a.save_ledger_edit(
        "fire:1",
        &LedgerEdit {
            remark: "A 的备注".into(),
            repairer: "甲".into(),
            close_date: "".into(),
        },
    )
    .unwrap();
    b.save_ledger_edit(
        "fire:1",
        &LedgerEdit {
            remark: "B 的备注".into(),
            repairer: "乙".into(),
            close_date: "2026-12-22".into(),
        },
    )
    .unwrap();

    let dev_a = a.device_id();
    let dev_b = b.device_id();
    let a_ops = a.ops_after(dev_a, 0, 1000).unwrap();
    let b_ops = b.ops_after(dev_b, 0, 1000).unwrap();
    for op in &b_ops {
        a.apply_remote_op(op).unwrap();
    }
    for op in &a_ops {
        b.apply_remote_op(op).unwrap();
    }

    assert_eq!(a.heads().unwrap(), b.heads().unwrap());
    assert_eq!(a.op_count().unwrap(), b.op_count().unwrap());
    assert_eq!(a.all_ledger_edits().unwrap(), b.all_ledger_edits().unwrap());
    assert_eq!(
        a.all_inspections_extra().unwrap(),
        b.all_inspections_extra().unwrap()
    );
    assert_eq!(
        a.all_tenant_visits_extra().unwrap(),
        b.all_tenant_visits_extra().unwrap()
    );

    // 并发同字段：HLC 更晚者胜；两端结果必须一致。
    let edit = a.all_ledger_edits().unwrap();
    let winner = edit.get("fire:1").unwrap();
    assert!(winner.remark == "A 的备注" || winner.remark == "B 的备注");
}

#[test]
fn replay_is_idempotent_and_gaps_are_rejected() {
    let dir = tmp();
    let mut a = open(dir.path(), "a.db", 1);
    let mut b = open(dir.path(), "b.db", 2);

    a.add_manual_ledger(&ManualLedger {
        id: "m1".into(),
        project: "P".into(),
        building: "B".into(),
        month: "2026-12".into(),
        system: "消防水".into(),
        desc: "问题".into(),
        found_date: "2026-12-20".into(),
    })
    .unwrap();
    a.save_ledger_edit(
        "manual:m1",
        &LedgerEdit {
            remark: "补".into(),
            repairer: "".into(),
            close_date: "".into(),
        },
    )
    .unwrap();

    let dev = a.device_id();
    let ops = a.ops_after(dev, 0, 10).unwrap();
    assert_eq!(ops.len(), 2);

    assert!(b.apply_remote_op(&ops[1]).is_err(), "不能跳过 seq=1");
    assert!(b.apply_remote_op(&ops[0]).unwrap());
    assert!(!b.apply_remote_op(&ops[0]).unwrap(), "重复操作必须幂等");
    assert!(b.apply_remote_op(&ops[1]).unwrap());
    assert_eq!(b.all_ledger_edits().unwrap(), a.all_ledger_edits().unwrap());
}

#[test]
fn same_seq_different_content_is_rejected() {
    let dir = tmp();
    let mut a = open(dir.path(), "a.db", 1);
    let mut b = open(dir.path(), "b.db", 2);
    a.add_inspection(&inspection("i1")).unwrap();
    let op = a.ops_after(a.device_id(), 0, 10).unwrap().remove(0);

    assert!(b.apply_remote_op(&op).unwrap());
    let mut forged = op.clone();
    forged
        .fields
        .insert("handling".into(), Value::text("伪造内容"));
    assert!(b.apply_remote_op(&forged).is_err());
}

fn sync_all(a: &mut Store, b: &mut Store) {
    let dev_a = a.device_id();
    let dev_b = b.device_id();
    let a_ops = a.ops_after(dev_a, 0, 10_000).unwrap();
    let b_ops = b.ops_after(dev_b, 0, 10_000).unwrap();
    for op in &b_ops {
        a.apply_remote_op(op).unwrap();
    }
    for op in &a_ops {
        b.apply_remote_op(op).unwrap();
    }
}

#[test]
fn random_concurrent_operations_converge() {
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }

    let dir = tmp();
    let mut a = open(dir.path(), "a.db", 0x11);
    let mut b = open(dir.path(), "b.db", 0x22);
    let mut rng = Lcg(20261216);

    let building = ["图书馆", "食堂", "宿舍", "实验楼"];
    let system = ["消防水", "喷淋", "报警", "应急照明"];

    for round in 0..120u64 {
        let target = if rng.next() % 2 == 0 { &mut a } else { &mut b };
        let id = format!("r{}", rng.next() % 12);
        match rng.next() % 8 {
            0 => {
                let mut entry = inspection(&id);
                entry.building = building[(rng.next() as usize) % 4].into();
                let _ = target.add_inspection(&entry);
            }
            1 => {
                let _ = target.save_inspection_edit(
                    &id,
                    &format!("2026-12-{:02}", rng.next() % 28 + 1),
                    &format!("处理-{round}"),
                );
            }
            2 => {
                let _ = target.delete_inspection(&id);
            }
            3 => {
                let mut v = visit(&id);
                v.tenant = building[(rng.next() as usize) % 4].into();
                let _ = target.add_tenant_visit(&v);
            }
            4 => {
                let _ = target.save_tenant_visit_edit(
                    &id,
                    "2026-12-25",
                    &format!("状态-{}", rng.next() % 3),
                    &format!("建议-{round}"),
                );
            }
            5 => {
                let _ = target.add_tenant_issue(&format!("{id}-q{}", rng.next() % 5), &id, "问题");
            }
            6 => {
                let _ = target.add_manual_ledger(&ManualLedger {
                    id: id.clone(),
                    project: "亳州学院".into(),
                    building: building[(rng.next() as usize) % 4].into(),
                    month: "2026-12".into(),
                    system: system[(rng.next() as usize) % 4].into(),
                    desc: format!("手工-{round}"),
                    found_date: "2026-12-20".into(),
                });
            }
            _ => {
                let _ = target.save_ledger_edit(
                    &format!("fire:{id}"),
                    &LedgerEdit {
                        remark: format!("备注-{round}"),
                        repairer: format!("人-{}", rng.next() % 4),
                        close_date: "2026-12-26".into(),
                    },
                );
            }
        }
    }

    sync_all(&mut a, &mut b);

    assert_eq!(a.heads().unwrap(), b.heads().unwrap());
    assert_eq!(a.op_count().unwrap(), b.op_count().unwrap());
    assert_eq!(
        a.all_inspections_extra().unwrap(),
        b.all_inspections_extra().unwrap()
    );
    assert_eq!(
        a.all_inspection_edits().unwrap(),
        b.all_inspection_edits().unwrap()
    );
    assert_eq!(
        a.all_tenant_visits_extra().unwrap(),
        b.all_tenant_visits_extra().unwrap()
    );
    assert_eq!(
        a.all_tenant_visit_edits().unwrap(),
        b.all_tenant_visit_edits().unwrap()
    );
    assert_eq!(
        a.all_findings_extra().unwrap(),
        b.all_findings_extra().unwrap()
    );
    assert_eq!(a.all_manual_ledger().unwrap(), b.all_manual_ledger().unwrap());
    assert_eq!(a.all_ledger_edits().unwrap(), b.all_ledger_edits().unwrap());
    assert_eq!(
        a.all_tenant_issues_extra().unwrap(),
        b.all_tenant_issues_extra().unwrap()
    );
}

#[test]
fn delete_then_readd_converges() {
    let dir = tmp();
    let mut a = open(dir.path(), "a.db", 1);
    let mut b = open(dir.path(), "b.db", 2);

    a.add_inspection(&inspection("i1")).unwrap();
    sync_all(&mut a, &mut b);
    assert_eq!(b.all_inspections_extra().unwrap().len(), 1);

    a.delete_inspection("i1").unwrap();
    sync_all(&mut a, &mut b);
    assert!(b.all_inspections_extra().unwrap().is_empty());

    b.add_inspection(&inspection("i1")).unwrap();
    sync_all(&mut a, &mut b);
    assert_eq!(a.all_inspections_extra().unwrap().len(), 1);
    assert_eq!(
        a.all_inspections_extra().unwrap(),
        b.all_inspections_extra().unwrap()
    );
    assert_eq!(a.heads().unwrap(), b.heads().unwrap());
}

#[test]
fn bootstrap_turns_existing_rows_into_ops_once() {
    let dir = tmp();
    let path = dir.path().join("a.db");
    {
        let mut store = Store::open(&path).unwrap();
        store
            .save_ledger_edit(
                "fire:x",
                &LedgerEdit {
                    remark: "旧数据".into(),
                    repairer: "".into(),
                    close_date: "".into(),
                },
            )
            .unwrap();
        store
            .add_inspection(&inspection("i-old"))
            .unwrap();
    }
    let mut store = Store::open(&path).unwrap();
    store
        .enable_sync(Box::new(FakeSigner {
            device: DeviceId::from_bytes([7; 16]),
        }))
        .unwrap();
    assert_eq!(store.ensure_initial_ops().unwrap(), 2);
    assert_eq!(store.op_count().unwrap(), 2);
    assert_eq!(store.ensure_initial_ops().unwrap(), 0);
    assert_eq!(store.op_count().unwrap(), 2);
    assert_eq!(
        store.all_ledger_edits().unwrap().get("fire:x").unwrap().remark,
        "旧数据"
    );
    assert_eq!(store.all_inspections_extra().unwrap().len(), 1);
}

#[test]
fn two_connections_writing_same_database_do_not_lock() {
    let dir = tmp();
    let path = dir.path().join("shared.db");
    let mut a = {
        let mut seed = Store::open(&path).unwrap();
        seed.enable_sync(Box::new(FakeSigner {
            device: DeviceId::from_bytes([1; 16]),
        }))
        .unwrap();
        seed
    };
    let mut b = {
        let mut store = Store::open(&path).unwrap();
        store
            .enable_sync(Box::new(FakeSigner {
                device: DeviceId::from_bytes([2; 16]),
            }))
            .unwrap();
        store
    };
    let ta = std::thread::spawn(move || {
        for i in 0..30 {
            a.add_inspection(&inspection(&format!("ia{i}"))).unwrap();
        }
        a
    });
    let tb = std::thread::spawn(move || {
        for i in 0..30 {
            b.add_inspection(&inspection(&format!("ib{i}"))).unwrap();
        }
        b
    });
    let a = ta.join().unwrap();
    let b = tb.join().unwrap();
    assert_eq!(a.op_count().unwrap(), 60);
    let heads = a.heads().unwrap();
    assert_eq!(heads.len(), 2);
    assert!(heads.iter().all(|h| h.seq == 30));
    assert_eq!(a.all_inspections_extra().unwrap().len(), 60);
    drop(b);
}

#[test]
fn add_inspection_with_new_building_is_atomic_and_persisted() {
    let dir = tmp();
    let mut a = open(dir.path(), "a.db", 1);
    let mut entry = inspection("i-new-building");
    entry.building = "新建实训楼".into();
    a.add_inspection_with_building(&entry, "亳州学院", Some("新建实训楼"))
        .unwrap();
    drop(a);
    let reopened = Store::open(&dir.path().join("a.db")).unwrap();
    assert_eq!(reopened.all_inspections_extra().unwrap().len(), 1);
    let buildings = reopened.all_building_edits().unwrap();
    let project_id = itm_core::ids::Id128::derive("project", &["亳州学院"]).to_hex();
    assert!(
        buildings
            .iter()
            .any(|(pid, name, _, deleted)| pid == &project_id && name == "新建实训楼" && !deleted),
        "新楼栋必须和巡检一起落库，并归到项目稳定 UUID 下"
    );
    let refs = reopened.all_inspections_extra_refs().unwrap();
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].project_id, project_id);
    assert_eq!(
        refs[0].building_id,
        itm_core::ids::Id128::derive("building", &["亳州学院", "新建实训楼"]).to_hex()
    );
}

#[test]
fn batch_ledger_edits_write_all_rows_in_one_call() {
    let dir = tmp();
    let mut a = open(dir.path(), "a.db", 1);
    a.save_ledger_edits_batch(&[
        (
            "fire:1".into(),
            LedgerEdit { remark: "一齐销".into(), repairer: "张三".into(), close_date: "2026-12-22".into() },
        ),
        (
            "fire:2".into(),
            LedgerEdit { remark: "二齐销".into(), repairer: "李四".into(), close_date: "2026-12-23".into() },
        ),
    ])
    .unwrap();
    let edits = a.all_ledger_edits().unwrap();
    assert_eq!(edits.len(), 2);
    assert_eq!(edits.get("fire:1").unwrap().remark, "一齐销");
    assert_eq!(edits.get("fire:2").unwrap().close_date, "2026-12-23");
    assert_eq!(a.heads().unwrap()[0].seq, 2);
}

#[test]
fn initial_ops_cover_building_tenant_and_project_edits() {
    let dir = tmp();
    let path = dir.path().join("legacy.db");
    {
        let mut store = Store::open(&path).unwrap();
        store.save_building("P", "旧楼", &["消火栓系统".into()], false).unwrap();
        store.save_tenant("P", "旧食堂", false).unwrap();
        store
            .save_project_meta("P", "新项目名", "联齐消防", "张三", "李四", "张三、李四")
            .unwrap();
    }
    let mut store = Store::open(&path).unwrap();
    store
        .enable_sync(Box::new(FakeSigner { device: DeviceId::from_bytes([9; 16]) }))
        .unwrap();
    assert_eq!(store.ensure_initial_ops().unwrap(), 3);
    assert_eq!(store.all_building_edits().unwrap().len(), 1);
    assert_eq!(store.all_tenant_edits().unwrap().len(), 1);
    assert_eq!(store.all_project_edits().unwrap().len(), 1);
    let mut b = open(dir.path(), "b.db", 10);
    for op in store.ops_after(store.device_id(), 0, 100).unwrap() {
        b.apply_remote_op(&op).unwrap();
    }
    assert_eq!(store.all_building_edits().unwrap(), b.all_building_edits().unwrap());
    assert_eq!(store.all_tenant_edits().unwrap(), b.all_tenant_edits().unwrap());
    assert_eq!(store.all_project_edits().unwrap(), b.all_project_edits().unwrap());
}

#[test]
fn concurrent_edits_land_in_conflict_inbox_and_both_sides_agree() {
    let dir = tmp();
    let mut a = open(dir.path(), "a.db", 1);
    let mut b = open(dir.path(), "b.db", 2);
    let edit = |remark: &str| LedgerEdit {
        remark: remark.into(),
        repairer: "同一人".into(),
        close_date: "".into(),
    };
    a.save_ledger_edit("fire:c1", &edit("甲的备注")).unwrap();
    b.save_ledger_edit("fire:c1", &edit("乙的备注")).unwrap();
    sync_all(&mut a, &mut b);

    assert_eq!(a.all_ledger_edits().unwrap(), b.all_ledger_edits().unwrap());
    let ca = a.conflicts().unwrap();
    let cb = b.conflicts().unwrap();
    assert_eq!(ca, cb, "两端冲突收件箱必须一致");
    let remark = ca
        .iter()
        .find(|c| c.field == "remark")
        .expect("并发修改备注必须进入冲突收件箱");
    assert_eq!(remark.entity_key, "fire:c1");
    assert_eq!(remark.kind, "ledger_override");
    assert!(remark.winner_value == "甲的备注" || remark.winner_value == "乙的备注");
    assert_ne!(remark.winner_value, remark.loser_value);
    // 相同值的字段（repairer）不算冲突
    assert!(ca.iter().all(|c| !(c.field == "repairer")));
}

#[test]
fn causal_edit_after_sync_is_not_a_conflict() {
    let dir = tmp();
    let mut a = open(dir.path(), "a.db", 1);
    let mut b = open(dir.path(), "b.db", 2);
    let edit = |remark: &str| LedgerEdit {
        remark: remark.into(),
        repairer: "".into(),
        close_date: "".into(),
    };
    a.save_ledger_edit("fire:seq", &edit("第一版")).unwrap();
    sync_all(&mut a, &mut b);
    b.save_ledger_edit("fire:seq", &edit("第二版")).unwrap();
    sync_all(&mut a, &mut b);
    assert_eq!(
        a.all_ledger_edits().unwrap().get("fire:seq").unwrap().remark,
        "第二版"
    );
    assert!(a.conflicts().unwrap().is_empty());
    assert!(b.conflicts().unwrap().is_empty());
}

#[test]
fn resolving_conflict_by_adopting_loser_converges_both_sides() {
    let dir = tmp();
    let mut a = open(dir.path(), "a.db", 1);
    let mut b = open(dir.path(), "b.db", 2);
    let edit = |remark: &str| LedgerEdit {
        remark: remark.into(),
        repairer: "".into(),
        close_date: "".into(),
    };
    a.save_ledger_edit("fire:c2", &edit("甲")).unwrap();
    b.save_ledger_edit("fire:c2", &edit("乙")).unwrap();
    sync_all(&mut a, &mut b);
    let c = a
        .conflicts()
        .unwrap()
        .into_iter()
        .find(|c| c.field == "remark")
        .unwrap();
    let loser = c.loser_value.clone();
    a.resolve_conflict(&c.entity_id, "remark", &c.loser_device, c.loser_seq, true)
        .unwrap();
    assert_eq!(
        a.all_ledger_edits().unwrap().get("fire:c2").unwrap().remark,
        loser
    );
    assert!(a.conflicts().unwrap().iter().all(|x| x.field != "remark"));
    sync_all(&mut a, &mut b);
    assert_eq!(a.all_ledger_edits().unwrap(), b.all_ledger_edits().unwrap());
    assert_eq!(
        b.all_ledger_edits().unwrap().get("fire:c2").unwrap().remark,
        loser
    );
}

#[test]
fn resolving_conflict_by_keeping_winner_hides_it_locally() {
    let dir = tmp();
    let mut a = open(dir.path(), "a.db", 1);
    let mut b = open(dir.path(), "b.db", 2);
    let edit = |remark: &str| LedgerEdit {
        remark: remark.into(),
        repairer: "".into(),
        close_date: "".into(),
    };
    a.save_ledger_edit("fire:c3", &edit("甲")).unwrap();
    b.save_ledger_edit("fire:c3", &edit("乙")).unwrap();
    sync_all(&mut a, &mut b);
    let before = a.conflict_count().unwrap();
    let c = a.conflicts().unwrap().remove(0);
    a.resolve_conflict(&c.entity_id, &c.field, &c.loser_device, c.loser_seq, false)
        .unwrap();
    assert_eq!(a.conflict_count().unwrap(), before - 1);
    // 保留当前值不改投影
    assert_eq!(
        a.all_ledger_edits().unwrap().get("fire:c3").unwrap().remark,
        c.winner_value
    );
}


#[test]
fn rename_and_delete_keep_stable_ids_and_converge() {
    let dir = tmp();
    let mut a = open(dir.path(), "a.db", 1);
    let mut b = open(dir.path(), "b.db", 2);
    let pid = Id128::derive("project", &["项目甲"]).to_hex();
    let bid = itm_store::new_entity_id();
    let tid = itm_store::new_entity_id();
    a.save_project_meta(&pid, "旧项目名", "联齐", "张三", "李四", "张三")
        .unwrap();
    a.save_building_entity(&bid, &pid, "1号楼", &["消火栓系统".into()], false)
        .unwrap();
    a.save_tenant_entity(&tid, &pid, "旧单位", false).unwrap();
    let mut entry = inspection("i-rename");
    entry.building = "1号楼".into();
    a.add_inspection_with_refs(&entry, &pid, &bid, None)
        .unwrap();
    sync_all(&mut a, &mut b);
    assert_eq!(b.all_building_entities().unwrap().len(), 1);
    assert_eq!(b.all_building_entities().unwrap()[0].id, bid);

    a.save_building_entity(
        &bid,
        &pid,
        "1号楼新名",
        &["消火栓系统".into(), "应急照明".into()],
        false,
    )
    .unwrap();
    a.save_tenant_entity(&tid, &pid, "新单位", false).unwrap();
    a.save_project_meta(&pid, "新项目名", "联齐", "张三", "李四", "张三")
        .unwrap();
    sync_all(&mut a, &mut b);
    for store in [&a, &b] {
        let buildings = store.all_building_entities().unwrap();
        assert_eq!(buildings.len(), 1);
        assert_eq!(buildings[0].id, bid, "改名后楼栋 ID 必须保持不变");
        assert_eq!(buildings[0].name, "1号楼新名");
        assert!(buildings[0].systems.contains("应急照明"));
        let tenants = store.all_tenant_entities().unwrap();
        assert_eq!(tenants.len(), 1);
        assert_eq!(tenants[0].id, tid, "改名后承租单位 ID 必须保持不变");
        assert_eq!(tenants[0].name, "新单位");
        let projects = store.all_project_edits().unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].key, pid, "改名后项目 ID 必须保持不变");
        assert_eq!(projects[0].name, "新项目名");
        let refs = store.all_inspections_extra_refs().unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].project_id, pid);
        assert_eq!(refs[0].building_id, bid);
    }
    assert_eq!(a.all_building_entities().unwrap(), b.all_building_entities().unwrap());
    assert_eq!(a.all_tenant_entities().unwrap(), b.all_tenant_entities().unwrap());
    assert_eq!(a.all_project_edits().unwrap(), b.all_project_edits().unwrap());

    b.save_building_entity(
        &bid,
        &pid,
        "1号楼新名",
        &["消火栓系统".into(), "应急照明".into()],
        true,
    )
    .unwrap();
    b.save_tenant_entity(&tid, &pid, "新单位", true).unwrap();
    sync_all(&mut a, &mut b);
    for store in [&a, &b] {
        assert!(store.all_building_entities().unwrap()[0].deleted);
        assert!(store.all_tenant_entities().unwrap()[0].deleted);
        let refs = store.all_inspections_extra_refs().unwrap();
        assert_eq!(refs.len(), 1, "历史巡检不能随楼栋删除消失");
        assert_eq!(refs[0].building_id, bid);
    }
}

#[test]
fn legacy_building_op_without_id_aliases_to_canonical_entity_across_devices() {
    let dir = tmp();
    let mut a = open(dir.path(), "a.db", 1);
    let legacy_project = "旧项目";
    let legacy_key = format!("{legacy_project}|图书馆");
    let legacy_entity = Id128::derive("building", &[&legacy_key]);
    let mut fields = BTreeMap::new();
    fields.insert("project_id".into(), Value::text(legacy_project));
    fields.insert("name".into(), Value::text("图书馆"));
    fields.insert("systems".into(), Value::text("消火栓系统"));
    fields.insert("deleted".into(), Value::Bool(false));
    let old_op = Op::new(
        DeviceId::from_bytes([7; 16]),
        1,
        Hlc::new(5000, 0),
        Deps::new(),
        EntityKind::Building,
        legacy_entity,
        fields,
        ZERO_HASH,
    );
    a.apply_remote_op(&old_op).unwrap();
    let pid = itm_store::canonical_project_id(legacy_project);
    let bid = itm_store::legacy_building_id(legacy_project, "图书馆");
    let rows = a.all_building_entities().unwrap();
    assert_eq!(rows.len(), 1, "旧操作实体应归并到稳定 UUID 楼栋");
    assert_eq!(rows[0].id, bid);
    assert_eq!(rows[0].project_id, pid);
    assert_eq!(rows[0].name, "图书馆");

    a.save_building_entity(
        &bid,
        &pid,
        "图书馆改名",
        &["消火栓系统".into(), "应急照明".into()],
        false,
    )
    .unwrap();
    let rows = a.all_building_entities().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, bid);
    assert_eq!(rows[0].name, "图书馆改名");

    let mut c = open(dir.path(), "c.db", 3);
    c.apply_remote_op(&old_op).unwrap();
    for op in a.ops_after(a.device_id(), 0, 100).unwrap() {
        c.apply_remote_op(&op).unwrap();
    }
    assert_eq!(a.all_building_entities().unwrap(), c.all_building_entities().unwrap());
    let rows = c.all_building_entities().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, bid);
    assert_eq!(rows[0].name, "图书馆改名");
}

#[test]
fn apply_remote_op_persists_advanced_hlc_across_restart() {
    let dir = tmp();
    let db = dir.path().join("a.db");
    let dev_a = DeviceId::from_bytes([0x41; 16]);
    let dev_remote = DeviceId::from_bytes([0x42; 16]);
    let future_ms: u64 = 4_000_000_000_000;

    {
        let mut a = open(dir.path(), "a.db", 0x41);
        let mut fields = BTreeMap::new();
        fields.insert("source_key".into(), Value::text("fire:future"));
        fields.insert("remark".into(), Value::text("来自超前时钟设备"));
        fields.insert("repairer".into(), Value::text(""));
        fields.insert("close_date".into(), Value::text(""));
        let remote_op = Op::new(
            dev_remote,
            1,
            Hlc::new(future_ms, 7),
            Deps::new(),
            EntityKind::LedgerOverride,
            Id128::derive(EntityKind::LedgerOverride.tag(), &["fire:future"]),
            fields,
            ZERO_HASH,
        );
        assert!(a.apply_remote_op(&remote_op).unwrap());
    }

    // 重启并重新启用同步：持久化在 sync_meta('hlc') 的时钟必须已推进，新写 Op 的 HLC 严格大于远端。
    let mut reopened = Store::open(&db).unwrap();
    reopened.enable_sync(Box::new(FakeSigner { device: dev_a })).unwrap();
    reopened
        .save_ledger_edit(
            "fire:after-restart",
            &LedgerEdit {
                remark: "重启后写入".into(),
                repairer: "".into(),
                close_date: "".into(),
            },
        )
        .unwrap();
    let ops = reopened.ops_after(dev_a, 0, 10).unwrap();
    assert_eq!(ops.len(), 1);
    assert!(
        ops[0].hlc > Hlc::new(future_ms, 7),
        "重启后本机 HLC ({:?}) 必须严格大于已应用的远端超前 HLC",
        ops[0].hlc
    );
}

#[test]
fn soft_deleted_project_not_revived_by_unrelated_edits_but_revives_on_explicit_restore() {
    let dir = tmp();
    let mut a = open(dir.path(), "a.db", 0x51);
    let mut b = open(dir.path(), "b.db", 0x52);
    let pid = Id128::derive("project", &["软删除项目"]).to_hex();

    a.create_project(&pid, "软删除项目", "联齐", "张三", "李四", "张三")
        .unwrap();
    sync_all(&mut a, &mut b);

    // 场景 1：A 删除项目，B 离线改排序、忽略名单与维保元信息（不写 deleted 字段）。
    a.set_project_deleted(&pid, true).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    b.save_tenant_order(&pid, "t2\nt1").unwrap();
    b.save_project_ignored_both(&pid, r#"{"2026-12":["1#"]}"#, "")
        .unwrap();
    b.save_project_meta(&pid, "软删除项目改名", "联齐新", "王五", "李四", "王五")
        .unwrap();
    sync_all(&mut a, &mut b);

    for store in [&a, &b] {
        let proj = store
            .all_project_edits()
            .unwrap()
            .into_iter()
            .find(|r| r.key == pid)
            .unwrap();
        assert!(
            proj.deleted,
            "无关字段更新绝不能让回收站里的项目复活"
        );
        assert_eq!(proj.tenant_order, "t2\nt1", "其他字段的合法更新仍应合并保留");
        assert_eq!(proj.name, "软删除项目改名");
    }

    // 场景 2：显式恢复（deleted = false）或重建同名实体后，同步正常取消删除。
    b.set_project_deleted(&pid, false).unwrap();
    sync_all(&mut a, &mut b);
    for store in [&a, &b] {
        let proj = store
            .all_project_edits()
            .unwrap()
            .into_iter()
            .find(|r| r.key == pid)
            .unwrap();
        assert!(!proj.deleted, "显式 deleted=false 恢复后应退出回收站");
    }

    // 场景 3：A 删项目，B 离线按 create_project 重建同一项目 ID，同步后正常恢复。
    a.set_project_deleted(&pid, true).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    b.create_project(&pid, "重建项目", "联齐", "赵六", "李四", "赵六")
        .unwrap();
    sync_all(&mut a, &mut b);
    for store in [&a, &b] {
        let proj = store
            .all_project_edits()
            .unwrap()
            .into_iter()
            .find(|r| r.key == pid)
            .unwrap();
        assert!(!proj.deleted, "显式重建项目后应恢复为非删除状态");
        assert_eq!(proj.name, "重建项目");
    }
}

#[test]
fn ensure_initial_ops_backfills_local_rows_even_after_remote_sync_without_rebroadcasting() {
    let dir = tmp();
    let db_b = dir.path().join("b.db");
    let mut a = open(dir.path(), "a.db", 0x61);

    // 1. B 在未启用同步前通过导入/离线方式写入了本地数据 local-1。
    {
        let mut b_nosync = Store::open(&db_b).unwrap();
        b_nosync
            .save_ledger_edit(
                "fire:local-1",
                &LedgerEdit {
                    remark: "本机历史数据".into(),
                    repairer: "".into(),
                    close_date: "".into(),
                },
            )
            .unwrap();
    }

    // 2. A 写入远端数据 remote-1。
    a.save_ledger_edit(
        "fire:remote-1",
        &LedgerEdit {
            remark: "对端同步数据".into(),
            repairer: "".into(),
            close_date: "".into(),
        },
    )
    .unwrap();

    // 3. B 开启同步并先拉取 A 的操作，此时全局 op_count() > 0，但 local-1 仍未进入 op_log。
    let mut b = Store::open(&db_b).unwrap();
    b.enable_sync(Box::new(FakeSigner {
        device: DeviceId::from_bytes([0x62; 16]),
    }))
    .unwrap();
    let dev_a = a.device_id();
    for op in a.ops_after(dev_a, 0, 100).unwrap() {
        b.apply_remote_op(&op).unwrap();
    }
    assert!(b.op_count().unwrap() > 0);

    // 4. ensure_initial_ops 必须只补推尚未入日志的 local-1，不能把对端的 remote-1 重复签发。
    let pushed = b.ensure_initial_ops().unwrap();
    assert_eq!(pushed, 1, "应仅补写尚未进入 op_log 的本机数据 local-1");
    assert_eq!(b.ensure_initial_ops().unwrap(), 0, "重复调用不得再次写入");

    sync_all(&mut a, &mut b);
    for store in [&a, &b] {
        let edits = store.all_ledger_edits().unwrap();
        assert_eq!(edits.get("fire:remote-1").unwrap().remark, "对端同步数据");
        assert_eq!(edits.get("fire:local-1").unwrap().remark, "本机历史数据");
    }
    assert_eq!(a.heads().unwrap(), b.heads().unwrap());
}

fn apply_ops(target: &mut Store, ops: &[&Op]) {
    for op in ops {
        target.apply_remote_op(op).unwrap();
    }
}

#[test]
fn concurrent_delete_inspection_and_add_finding_converges_in_both_orders() {
    for delete_first in [true, false] {
        let dir = tmp();
        let mut a = open(dir.path(), "a.db", 0x71);
        let mut b = open(dir.path(), "b.db", 0x72);

        a.add_inspection(&inspection("i-conc")).unwrap();
        a.add_tenant_visit(&visit("v-conc")).unwrap();
        sync_all(&mut a, &mut b);

        // 离线并发：A 删除巡检与走访；B 给同一巡检加异常/覆盖/系统清单、给同一走访加问题/覆盖
        a.delete_inspection("i-conc").unwrap();
        a.delete_tenant_visit("v-conc").unwrap();
        b.add_finding("f-conc", "i-conc", "消火栓", "离线新增异常").unwrap();
        b.save_inspection_full(
            "i-conc",
            "2026-12-20",
            "正常",
            "",
            Some(r#"["消火栓"]"#),
            &[FindingSave {
                id: "f-ov-conc".into(),
                system: "喷淋".into(),
                desc: "离线覆盖异常".into(),
                deleted: false,
                overlay: true,
            }],
        )
        .unwrap();
        b.add_tenant_issue("q-conc", "v-conc", "离线新增问题").unwrap();
        b.save_tenant_visit_full(
            "v-conc",
            "2026-12-21",
            "正常",
            "保持",
            "",
            &[IssueSave {
                id: "q-ov-conc".into(),
                desc: "离线覆盖问题".into(),
                deleted: false,
                overlay: true,
            }],
        )
        .unwrap();

        let a_new = a.ops_after(a.device_id(), 2, 100).unwrap();
        let b_new = b.ops_after(b.device_id(), 0, 100).unwrap();

        // 两种到达顺序：顺序 1 先删后加子项，顺序 2 先加子项后删
        if delete_first {
            let mut c = open(dir.path(), "c.db", 0x73);
            let base_a = a.ops_after(a.device_id(), 0, 2).unwrap();
            apply_ops(&mut c, &base_a.iter().collect::<Vec<_>>());
            apply_ops(&mut c, &a_new.iter().collect::<Vec<_>>());
            apply_ops(&mut c, &b_new.iter().collect::<Vec<_>>());
            assert_converged_parent_tombstones(&[&c]);
        } else {
            let mut d = open(dir.path(), "d.db", 0x74);
            let base_a = a.ops_after(a.device_id(), 0, 2).unwrap();
            apply_ops(&mut d, &base_a.iter().collect::<Vec<_>>());
            apply_ops(&mut d, &b_new.iter().collect::<Vec<_>>());
            apply_ops(&mut d, &a_new.iter().collect::<Vec<_>>());
            assert_converged_parent_tombstones(&[&d]);
        }
        apply_ops(&mut a, &b_new.iter().collect::<Vec<_>>());
        apply_ops(&mut b, &a_new.iter().collect::<Vec<_>>());
        assert_converged_parent_tombstones(&[&a, &b]);
        assert!(a.all_inspections_extra().unwrap().is_empty());
        assert!(a.all_findings_extra_full().unwrap().is_empty());
        assert!(a.all_finding_overlays().unwrap().is_empty());
        assert!(a.all_inspection_systems_edits().unwrap().is_empty());
        assert!(a.all_tenant_visits_extra().unwrap().is_empty());
        assert!(a.all_tenant_issues_extra_full().unwrap().is_empty());
        assert!(a.all_tenant_issue_overlays().unwrap().is_empty());
    }
}

fn assert_converged_parent_tombstones(stores: &[&Store]) {
    let first = stores[0];
    for s in stores.iter().skip(1) {
        assert_eq!(s.all_inspections_extra().unwrap(), first.all_inspections_extra().unwrap());
        assert_eq!(s.all_findings_extra().unwrap(), first.all_findings_extra().unwrap());
        assert_eq!(s.all_findings_extra_full().unwrap(), first.all_findings_extra_full().unwrap());
        assert_eq!(s.all_finding_overlays().unwrap(), first.all_finding_overlays().unwrap());
        assert_eq!(
            s.all_inspection_systems_edits().unwrap(),
            first.all_inspection_systems_edits().unwrap()
        );
        assert_eq!(s.all_inspection_tombstones().unwrap(), first.all_inspection_tombstones().unwrap());
        assert_eq!(s.all_tenant_visits_extra().unwrap(), first.all_tenant_visits_extra().unwrap());
        assert_eq!(s.all_tenant_issues_extra().unwrap(), first.all_tenant_issues_extra().unwrap());
        assert_eq!(
            s.all_tenant_issues_extra_full().unwrap(),
            first.all_tenant_issues_extra_full().unwrap()
        );
        assert_eq!(
            s.all_tenant_issue_overlays().unwrap(),
            first.all_tenant_issue_overlays().unwrap()
        );
        assert_eq!(
            s.all_tenant_visit_tombstones().unwrap(),
            first.all_tenant_visit_tombstones().unwrap()
        );
    }
}

#[test]
fn three_devices_concurrent_delete_and_child_ops_converge_in_all_orders() {
    let orders: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    for order in orders {
        let dir = tmp();
        let mut a = open(dir.path(), "a.db", 0x81);
        let mut b = open(dir.path(), "b.db", 0x82);
        let mut c = open(dir.path(), "c.db", 0x83);

        a.add_inspection(&inspection("i-3way")).unwrap();
        a.add_tenant_visit(&visit("v-3way")).unwrap();
        sync_all(&mut a, &mut b);
        sync_all(&mut a, &mut c);

        // 离线并发：A 删父，B 加新增子项+系统清单，C 加覆盖子项
        a.delete_inspection("i-3way").unwrap();
        a.delete_tenant_visit("v-3way").unwrap();
        b.add_finding("f-b", "i-3way", "水", "B 新增异常").unwrap();
        b.add_tenant_issue("q-b", "v-3way", "B 新增问题").unwrap();
        c.save_inspection_full(
            "i-3way",
            "2026-12-20",
            "正常",
            "",
            Some(r#"["水","电"]"#),
            &[FindingSave {
                id: "f-c".into(),
                system: "电".into(),
                desc: "C 覆盖异常".into(),
                deleted: false,
                overlay: true,
            }],
        )
        .unwrap();
        c.save_tenant_visit_full(
            "v-3way",
            "2026-12-21",
            "正常",
            "保持",
            "",
            &[IssueSave {
                id: "q-c".into(),
                desc: "C 覆盖问题".into(),
                deleted: false,
                overlay: true,
            }],
        )
        .unwrap();

        // 收集三端在初始基线之后的增量 Op（A 本机已写 2 条，B/C 本机均为 0 条）
        let deltas = [
            a.ops_after(a.device_id(), 2, 100).unwrap(),
            b.ops_after(b.device_id(), 0, 100).unwrap(),
            c.ops_after(c.device_id(), 0, 100).unwrap(),
        ];
        let mut nodes = [&mut a, &mut b, &mut c];
        for &src_idx in &order {
            for (dst_idx, node) in nodes.iter_mut().enumerate() {
                if dst_idx != src_idx {
                    apply_ops(node, &deltas[src_idx].iter().collect::<Vec<_>>());
                }
            }
        }
        assert_converged_parent_tombstones(&[&a, &b, &c]);
        assert!(a.all_inspections_extra().unwrap().is_empty());
        assert!(a.all_findings_extra_full().unwrap().is_empty());
        assert!(a.all_finding_overlays().unwrap().is_empty());
        assert!(a.all_inspection_systems_edits().unwrap().is_empty());
        assert!(a.all_tenant_visits_extra().unwrap().is_empty());
        assert!(a.all_tenant_issues_extra_full().unwrap().is_empty());
        assert!(a.all_tenant_issue_overlays().unwrap().is_empty());
    }
}

#[test]
fn restore_deleted_inspection_and_visit_brings_back_children() {
    let dir = tmp();
    let mut a = open(dir.path(), "a.db", 0x91);
    let mut b = open(dir.path(), "b.db", 0x92);

    let ins = inspection("i-rev");
    let vis = visit("v-rev");
    a.add_inspection(&ins).unwrap();
    a.add_finding("f-rev-1", "i-rev", "消火栓", "原新增异常").unwrap();
    a.save_inspection_full(
        "i-rev",
        "2026-12-20",
        "正常",
        "",
        Some(r#"["消火栓","喷淋"]"#),
        &[FindingSave {
            id: "f-rev-ov".into(),
            system: "喷淋".into(),
            desc: "原覆盖异常".into(),
            deleted: false,
            overlay: true,
        }],
    )
    .unwrap();
    a.add_tenant_visit(&vis).unwrap();
    a.add_tenant_issue("q-rev-1", "v-rev", "原新增问题").unwrap();
    a.save_tenant_visit_full(
        "v-rev",
        "2026-12-21",
        "正常",
        "保持",
        "",
        &[IssueSave {
            id: "q-rev-ov".into(),
            desc: "原覆盖问题".into(),
            deleted: false,
            overlay: true,
        }],
    )
    .unwrap();
    sync_all(&mut a, &mut b);

    // 删除并同步：两端父与子项全部不可见
    a.delete_inspection("i-rev").unwrap();
    a.delete_tenant_visit("v-rev").unwrap();
    sync_all(&mut a, &mut b);
    assert!(b.all_inspections_extra().unwrap().is_empty());
    assert!(b.all_findings_extra_full().unwrap().is_empty());
    assert!(b.all_finding_overlays().unwrap().is_empty());
    assert!(b.all_inspection_systems_edits().unwrap().is_empty());
    assert!(b.all_tenant_visits_extra().unwrap().is_empty());
    assert!(b.all_tenant_issues_extra_full().unwrap().is_empty());
    assert!(b.all_tenant_issue_overlays().unwrap().is_empty());

    // 恢复父巡检与父走访并同步：原异常项、覆盖项、系统清单与走访问题必须全部重新可见
    a.add_inspection(&ins).unwrap();
    a.add_tenant_visit(&vis).unwrap();
    sync_all(&mut a, &mut b);
    assert_converged_parent_tombstones(&[&a, &b]);
    for s in [&a, &b] {
        assert_eq!(s.all_inspections_extra().unwrap().len(), 1);
        assert_eq!(s.all_findings_extra().unwrap().len(), 1);
        assert_eq!(s.all_findings_extra_full().unwrap().len(), 1);
        assert_eq!(s.all_finding_overlays().unwrap().len(), 1);
        assert_eq!(s.all_inspection_systems_edits().unwrap().len(), 1);
        assert_eq!(s.all_tenant_visits_extra().unwrap().len(), 1);
        assert_eq!(s.all_tenant_issues_extra().unwrap().len(), 1);
        assert_eq!(s.all_tenant_issues_extra_full().unwrap().len(), 1);
        assert_eq!(s.all_tenant_issue_overlays().unwrap().len(), 1);
    }
}

struct NamedTmp(std::path::PathBuf);
impl std::ops::Deref for NamedTmp {
    type Target = std::path::Path;
    fn deref(&self) -> &std::path::Path {
        &self.0
    }
}
impl Drop for NamedTmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 临时目录放在 target/test-tmp/<测试名-进程号>/ 下，测试结束自动清理。
fn named_tmp(tag: &str) -> NamedTmp {
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    let path = base.join(format!("{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    NamedTmp(path)
}

fn active_finding_ids(store: &Store) -> std::collections::BTreeSet<String> {
    store
        .all_findings_extra_full()
        .unwrap()
        .into_iter()
        .map(|(id, ..)| id)
        .collect()
}

fn active_issue_ids(store: &Store) -> std::collections::BTreeSet<String> {
    store
        .all_tenant_issues_extra_full()
        .unwrap()
        .into_iter()
        .map(|(id, ..)| id)
        .collect()
}

#[test]
fn removed_single_finding_and_issue_leave_ledger_trace_and_can_restore() {
    let dir = named_tmp("removed-single-finding-trace");
    let mut a = open(&dir, "a.db", 0x31);
    let mut b = open(&dir, "b.db", 0x32);

    a.add_inspection(&inspection("i-f1")).unwrap();
    a.add_tenant_visit(&visit("v-q1")).unwrap();
    a.add_finding("f-a", "i-f1", "消火栓", "异常A").unwrap();
    a.add_finding("f-b", "i-f1", "消火栓", "异常B").unwrap();
    a.add_tenant_issue("q-a", "v-q1", "问题A").unwrap();
    a.add_tenant_issue("q-b", "v-q1", "问题B").unwrap();
    sync_all(&mut a, &mut b);

    a.save_ledger_edit(
        "anomaly:f-a",
        &LedgerEdit {
            remark: "已联系维保".into(),
            repairer: "张三".into(),
            close_date: "2026-12-22".into(),
        },
    )
    .unwrap();
    a.save_ledger_edit(
        "tenant_issue:q-a",
        &LedgerEdit {
            remark: "已清理通道".into(),
            repairer: "李四".into(),
            close_date: "2026-12-23".into(),
        },
    )
    .unwrap();

    // 模拟编辑移除：新增异常 system 传空串、deleted=true、overlay=false；基线覆盖项走 overlay=true。
    a.save_inspection_full(
        "i-f1",
        "2026-12-20",
        "处理中",
        "",
        Some(r#"["消火栓"]"#),
        &[
            FindingSave {
                id: "f-a".into(),
                system: String::new(),
                desc: "异常A".into(),
                deleted: true,
                overlay: false,
            },
            FindingSave {
                id: "f-b".into(),
                system: "消火栓".into(),
                desc: "异常B".into(),
                deleted: false,
                overlay: false,
            },
            FindingSave {
                id: "f-ov-del".into(),
                system: String::new(),
                desc: "基线被删描述".into(),
                deleted: true,
                overlay: true,
            },
            FindingSave {
                id: "f-ov-live".into(),
                system: "喷淋".into(),
                desc: "基线保留描述".into(),
                deleted: false,
                overlay: true,
            },
        ],
    )
    .unwrap();
    a.save_tenant_visit_full(
        "v-q1",
        "2026-12-21",
        "异常",
        "整改",
        "",
        &[
            IssueSave {
                id: "q-a".into(),
                desc: "问题A".into(),
                deleted: true,
                overlay: false,
            },
            IssueSave {
                id: "q-b".into(),
                desc: "问题B".into(),
                deleted: false,
                overlay: false,
            },
        ],
    )
    .unwrap();
    sync_all(&mut a, &mut b);
    // 已删项保留在投影中但不出现在活跃查询，ensure_initial_ops 也不能把它当存活项补发。
    assert_eq!(b.ensure_initial_ops().unwrap(), 0);
    sync_all(&mut a, &mut b);

    for s in [&a, &b] {
        assert_eq!(
            active_finding_ids(s),
            std::collections::BTreeSet::from(["f-b".to_string()])
        );
        assert_eq!(
            active_issue_ids(s),
            std::collections::BTreeSet::from(["q-b".to_string()])
        );
        let df = s.deleted_findings_for_ledger().unwrap();
        let fa = df.iter().find(|r| r.0 == "f-a").expect("f-a 删除追溯行存在");
        assert_eq!(fa.1, "i-f1");
        assert_eq!(fa.2, "消火栓", "删除 Op 的 system 为空串时不能抹掉原系统名");
        assert_eq!(fa.3, "异常A");
        assert!(df.iter().any(|r| r.0 == "f-ov-del"), "overlay 已删项也要进追溯查询");
        assert!(!df.iter().any(|r| r.0 == "f-b" || r.0 == "f-ov-live"));

        let di = s.deleted_issues_for_ledger().unwrap();
        let qa = di.iter().find(|r| r.0 == "q-a").expect("q-a 删除追溯行存在");
        assert_eq!(qa.1, "v-q1");
        assert_eq!(qa.2, "问题A");
        assert!(!di.iter().any(|r| r.0 == "q-b"));

        let le = s.ledger_edit("anomaly:f-a").unwrap().unwrap();
        assert_eq!(le.remark, "已联系维保");
        assert_eq!(le.repairer, "张三");
        assert_eq!(le.close_date, "2026-12-22");
        assert_eq!(
            s.ledger_edit("tenant_issue:q-a").unwrap().unwrap().close_date,
            "2026-12-23"
        );
    }
    assert_eq!(
        a.deleted_findings_for_ledger().unwrap(),
        b.deleted_findings_for_ledger().unwrap(),
        "同步后两端删除追溯结果一致"
    );

    // 显式恢复 deleted=false：追溯表清掉该行，活跃子表恢复，人工字段仍在。
    a.save_inspection_full(
        "i-f1",
        "2026-12-20",
        "处理中",
        "",
        Some(r#"["消火栓"]"#),
        &[FindingSave {
            id: "f-a".into(),
            system: "消火栓".into(),
            desc: "异常A".into(),
            deleted: false,
            overlay: false,
        }],
    )
    .unwrap();
    a.save_tenant_visit_full(
        "v-q1",
        "2026-12-21",
        "异常",
        "整改",
        "",
        &[IssueSave {
            id: "q-a".into(),
            desc: "问题A".into(),
            deleted: false,
            overlay: false,
        }],
    )
    .unwrap();
    sync_all(&mut a, &mut b);
    for s in [&a, &b] {
        assert!(s.all_findings_extra_full().unwrap().iter().any(|r| r.0 == "f-a"));
        assert!(s.all_tenant_issues_extra_full().unwrap().iter().any(|r| r.0 == "q-a"));
        assert!(!s.deleted_findings_for_ledger().unwrap().iter().any(|r| r.0 == "f-a"));
        assert!(!s.deleted_issues_for_ledger().unwrap().iter().any(|r| r.0 == "q-a"));
        assert_eq!(
            s.ledger_edit("anomaly:f-a").unwrap().unwrap().remark,
            "已联系维保"
        );
    }

    // 父巡检整单软删时：活跃子表全部不可见，未单删的子项仍作为源已删除追溯行返回。
    a.delete_inspection("i-f1").unwrap();
    sync_all(&mut a, &mut b);
    assert!(a.all_findings_extra_full().unwrap().is_empty());
    let df_after_parent_del = b.deleted_findings_for_ledger().unwrap();
    assert!(df_after_parent_del.iter().any(|r| r.0 == "f-a"));
    assert!(df_after_parent_del.iter().any(|r| r.0 == "f-b"));
}

#[test]
fn manual_ledger_delete_keeps_human_fields_across_restore_and_concurrent_merge() {
    let dir = named_tmp("manual-ledger-keep-human");
    let mut a = open(&dir, "a.db", 0x35);
    let mut b = open(&dir, "b.db", 0x36);
    let pid = Id128::derive("project", &["手工保留项目"]).to_hex();
    let entry = ManualLedger {
        id: "m-keep".into(),
        project: "手工保留项目".into(),
        building: "1号楼".into(),
        month: "2026-12".into(),
        system: "消火栓".into(),
        desc: "手工隐患".into(),
        found_date: "2026-12-01".into(),
    };
    a.add_manual_ledger_refs(&entry, &pid).unwrap();
    a.save_ledger_edit(
        "manual:m-keep",
        &LedgerEdit {
            remark: "原始人工备注".into(),
            repairer: "王师傅".into(),
            close_date: "2026-12-10".into(),
        },
    )
    .unwrap();
    sync_all(&mut a, &mut b);

    // 并发：A 删手工台账，B 改人工备注（不同实体，修改不能丢，人工字段不能被删除连带清掉）。
    a.delete_manual_ledger("m-keep").unwrap();
    b.save_ledger_edit(
        "manual:m-keep",
        &LedgerEdit {
            remark: "B 并发更新备注".into(),
            repairer: "王师傅".into(),
            close_date: "2026-12-10".into(),
        },
    )
    .unwrap();
    sync_all(&mut a, &mut b);
    for s in [&a, &b] {
        assert!(s.all_manual_ledger().unwrap().is_empty());
        assert!(s.all_manual_ledger_tombstones().unwrap().contains(&"m-keep".to_string()));
        let edit = s.ledger_edit("manual:m-keep").unwrap().expect("删除后人工字段仍在");
        assert_eq!(edit.remark, "B 并发更新备注");
        assert_eq!(edit.repairer, "王师傅");
        assert_eq!(edit.close_date, "2026-12-10");
    }

    // 并发 deleted 翻转：A 恢复、B 删除，随后显式恢复收敛到 deleted=false，人工字段仍在。
    a.add_manual_ledger_refs(&entry, &pid).unwrap();
    b.delete_manual_ledger("m-keep").unwrap();
    sync_all(&mut a, &mut b);
    a.add_manual_ledger_refs(&entry, &pid).unwrap();
    sync_all(&mut a, &mut b);
    for s in [&a, &b] {
        assert_eq!(s.all_manual_ledger().unwrap().len(), 1, "恢复后手工行复活");
        assert!(s.all_manual_ledger_tombstones().unwrap().is_empty());
        let edit = s.ledger_edit("manual:m-keep").unwrap().expect("恢复后人工字段不丢");
        assert_eq!(edit.remark, "B 并发更新备注");
        assert_eq!(edit.repairer, "王师傅");
        assert_eq!(edit.close_date, "2026-12-10");
    }

    // 无签名本地模式（apply_op_projection 路径）同样保留 ledger_edit。
    let mut u = Store::open(&dir.join("unsigned.db")).unwrap();
    u.add_manual_ledger(&entry).unwrap();
    u.save_ledger_edit(
        "manual:m-keep",
        &LedgerEdit {
            remark: "离线人工备注".into(),
            repairer: "赵".into(),
            close_date: "2026-12-11".into(),
        },
    )
    .unwrap();
    u.delete_manual_ledger("m-keep").unwrap();
    assert!(u.all_manual_ledger().unwrap().is_empty());
    assert_eq!(
        u.ledger_edit("manual:m-keep").unwrap().unwrap().remark,
        "离线人工备注"
    );
    u.add_manual_ledger(&entry).unwrap();
    assert_eq!(u.all_manual_ledger().unwrap().len(), 1);
    assert_eq!(
        u.ledger_edit("manual:m-keep").unwrap().unwrap().close_date,
        "2026-12-11"
    );
}

#[test]
fn concurrent_delete_and_business_edit_records_conflict_and_resolves_cleanly() {
    // adopt=true：恢复实体并保留并发业务修改，两端冲突清零，重放/再编辑不复活。
    {
        let dir = named_tmp("del-edit-adopt");
        let mut a = open(&dir, "a.db", 0x41);
        let mut b = open(&dir, "b.db", 0x42);
        a.add_inspection(&inspection("i-dc")).unwrap();
        a.save_inspection_edit("i-dc", "2026-12-20", "原处理").unwrap();
        sync_all(&mut a, &mut b);

        a.delete_inspection("i-dc").unwrap();
        b.save_inspection_edit("i-dc", "2026-12-21", "B 第一次离线修改").unwrap();
        b.save_inspection_edit("i-dc", "2026-12-22", "B 离线终稿处理").unwrap();
        sync_all(&mut a, &mut b);

        assert_eq!(a.all_inspection_tombstones().unwrap(), b.all_inspection_tombstones().unwrap());
        assert_eq!(a.all_inspection_tombstones().unwrap(), vec!["i-dc".to_string()]);
        assert_eq!(a.all_inspections_extra(), b.all_inspections_extra());
        let ca = a.conflicts().unwrap();
        let cb = b.conflicts().unwrap();
        assert!(!ca.is_empty(), "并发删除与修改必须进冲突收件箱");
        assert_eq!(ca, cb, "两端冲突列表完全一致");
        assert_eq!(ca.len(), 1, "同一字段多次离线修改合并为一条对删除的冲突");
        let c = &ca[0];
        assert_eq!(c.field, "deleted");
        assert_eq!(c.kind, "inspection");
        assert_eq!(c.winner_value, "是");
        assert_eq!(c.loser_value, "否");

        a.resolve_conflict(&c.entity_id, &c.field, &c.loser_device, c.loser_seq, true)
            .unwrap();
        assert!(a.conflicts().unwrap().is_empty());
        sync_all(&mut a, &mut b);
        assert!(b.conflicts().unwrap().is_empty(), "采纳结果同步后两端冲突均清零");
        assert!(a.all_inspection_tombstones().unwrap().is_empty());
        assert!(b.all_inspection_tombstones().unwrap().is_empty());
        assert_eq!(
            a.all_inspection_edits_full().unwrap().get("i-dc").unwrap().1,
            "B 离线终稿处理",
            "采纳恢复后，被压在软删下的并发修改立即生效"
        );
        assert_eq!(
            a.all_inspection_edits_full().unwrap(),
            b.all_inspection_edits_full().unwrap()
        );

        // 触发一次后续重放重建：旧的并发删除/修改 Op 重放不得复活已处理冲突。
        a.save_inspection_edit("i-dc", "2026-12-23", "恢复后再改").unwrap();
        sync_all(&mut a, &mut b);
        assert!(a.conflicts().unwrap().is_empty());
        assert!(b.conflicts().unwrap().is_empty());
    }

    // adopt=false：本机保留删除胜者，conflict_resolution 落库且重放后本机不复活提示。
    {
        let dir = named_tmp("del-edit-keep");
        let mut a = open(&dir, "a.db", 0x43);
        let mut b = open(&dir, "b.db", 0x44);
        a.add_inspection(&inspection("i-dk")).unwrap();
        sync_all(&mut a, &mut b);
        a.delete_inspection("i-dk").unwrap();
        b.save_inspection_edit("i-dk", "2026-12-22", "B 离线处理").unwrap();
        sync_all(&mut a, &mut b);
        let c = a.conflicts().unwrap().into_iter().next().expect("有冲突");
        a.resolve_conflict(&c.entity_id, &c.field, &c.loser_device, c.loser_seq, false)
            .unwrap();
        assert!(a.conflicts().unwrap().is_empty());
        assert_eq!(a.all_inspection_tombstones().unwrap(), vec!["i-dk".to_string()]);

        // 触发同实体投影重建（B 基于已看到的删除做因果后续编辑），本机 keep 决议继续生效。
        b.save_inspection_edit("i-dk", "2026-12-23", "B 后续再改").unwrap();
        sync_all(&mut a, &mut b);
        assert!(a.conflicts().unwrap().is_empty(), "重放/重建不复活已 keep 的冲突");
        let conn = rusqlite::Connection::open(dir.join("a.db")).unwrap();
        let choice: String = conn
            .query_row(
                "SELECT choice FROM conflict_resolution WHERE field = 'deleted'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(choice, "keep");
    }
}

#[test]
fn causal_delete_edit_sequences_and_unchanged_echoes_are_not_conflicts() {
    let dir = named_tmp("del-edit-causal-no-conflict");
    // 场景 1：先改后删（删除方 deps 已看到修改）。
    let mut a = open(&dir, "a1.db", 0x45);
    let mut b = open(&dir, "b1.db", 0x46);
    a.add_inspection(&inspection("i-c1")).unwrap();
    sync_all(&mut a, &mut b);
    b.save_inspection_edit("i-c1", "2026-12-21", "先改").unwrap();
    sync_all(&mut a, &mut b);
    a.delete_inspection("i-c1").unwrap();
    sync_all(&mut a, &mut b);
    assert!(a.conflicts().unwrap().is_empty());
    assert!(b.conflicts().unwrap().is_empty());

    // 场景 2：先删后改（修改方 deps 已看到删除）。
    a.add_inspection(&inspection("i-c2")).unwrap();
    sync_all(&mut a, &mut b);
    a.delete_inspection("i-c2").unwrap();
    sync_all(&mut a, &mut b);
    b.save_inspection_edit("i-c2", "2026-12-22", "删后改").unwrap();
    sync_all(&mut a, &mut b);
    assert!(a.conflicts().unwrap().is_empty(), "已看到删除后的编辑不算并发冲突");
    assert!(b.conflicts().unwrap().is_empty());

    // 场景 3：并发但业务值与共同基线完全相同（表单原样回传），不算实质修改。
    a.add_inspection(&inspection("i-c3")).unwrap();
    a.save_inspection_edit("i-c3", "2026-12-20", "正常").unwrap();
    sync_all(&mut a, &mut b);
    a.delete_inspection("i-c3").unwrap();
    b.save_inspection_edit("i-c3", "2026-12-20", "正常").unwrap();
    sync_all(&mut a, &mut b);
    assert_eq!(a.all_inspection_tombstones().unwrap(), b.all_inspection_tombstones().unwrap());
    assert!(a.conflicts().unwrap().is_empty(), "并发原值回传不产生误报冲突");
    assert!(b.conflicts().unwrap().is_empty());
}

#[test]
fn atomic_new_record_saves_commit_once_or_roll_back_completely() {
    let dir = named_tmp("atomic-new-record-tx");
    let mut a = open(&dir, "a.db", 0x51);
    let mut b = open(&dir, "b.db", 0x52);
    let pid = Id128::derive("project", &["原子项目"]).to_hex();
    let bid = Id128::derive("building", &[&pid, "原子楼"]).to_hex();
    let tid = Id128::derive("tenant", &[&pid, "原子食堂"]).to_hex();

    // 正常路径：巡检 refs + full + 异常同一事务落库并可同步。
    let ins_entry = InspectionEntry {
        id: "i-atomic-ok".into(),
        project: "原子项目".into(),
        building: "原子楼".into(),
        month: "2026-12".into(),
        date: "2026-12-20".into(),
        handling: "处理正常".into(),
    };
    a.save_new_inspection_atomic(
        &ins_entry,
        &pid,
        &bid,
        None,
        "2026-12-21",
        Some(r#"["消火栓"]"#),
        &[FindingSave {
            id: "f-atomic-ok".into(),
            system: "消火栓".into(),
            desc: "水压不足".into(),
            deleted: false,
            overlay: false,
        }],
    )
    .unwrap();
    assert_eq!(a.all_inspections_extra().unwrap().len(), 1);
    assert_eq!(
        a.all_inspection_edits_full().unwrap().get("i-atomic-ok").unwrap().2,
        "2026-12-21"
    );
    assert_eq!(a.all_findings_extra_full().unwrap().len(), 1);

    // 正常路径：走访 refs + full（含 advice_src）+ 问题项同一事务落库。
    let visit_entry = TenantVisitEntry {
        id: "v-atomic-ok".into(),
        project: "原子项目".into(),
        tenant: "原子食堂".into(),
        month: "2026-12".into(),
        date: "2026-12-20".into(),
        status: "异常".into(),
        advice: "限期整改".into(),
    };
    a.save_new_tenant_visit_atomic(
        &visit_entry,
        &pid,
        &tid,
        "人工录入",
        &[IssueSave {
            id: "q-atomic-ok".into(),
            desc: "灭火器缺失".into(),
            deleted: false,
            overlay: false,
        }],
    )
    .unwrap();
    assert_eq!(
        a.all_tenant_visit_edits_full().unwrap().get("v-atomic-ok").unwrap().3,
        "人工录入"
    );
    sync_all(&mut a, &mut b);
    assert_eq!(b.all_inspections_extra().unwrap().len(), 1);
    assert_eq!(b.all_tenant_visits_extra().unwrap().len(), 1);
    assert_eq!(b.all_findings_extra_full().unwrap().len(), 1);
    assert_eq!(b.all_tenant_issues_extra_full().unwrap().len(), 1);

    // 回滚场景 1：refs 之后的新楼栋 hex 非法失败，整笔（含已执行的 refs op）回滚。
    let ops_before = a.op_count().unwrap();
    let bad_ins = InspectionEntry {
        id: "i-atomic-bad-bid".into(),
        ..ins_entry.clone()
    };
    let err = a.save_new_inspection_atomic(
        &bad_ins,
        &pid,
        &bid,
        Some(("not-hex-uuid", "坏楼栋")),
        "",
        Some(r#"["消火栓"]"#),
        &[],
    )
    .unwrap_err();
    assert!(err.contains("楼栋 ID 无效"), "{err}");
    assert_eq!(a.op_count().unwrap(), ops_before, "失败事务不得留下 op_log");
    assert!(a.all_inspections_extra().unwrap().iter().all(|e| e.id != "i-atomic-bad-bid"));

    // 回滚场景 2：第二阶段（full / findings）写库失败，第一阶段 refs 也不留空壳。
    {
        let conn = rusqlite::Connection::open(dir.join("a.db")).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_atomic_finding BEFORE INSERT ON finding_extra
             WHEN NEW.id = 'f-boom' BEGIN SELECT RAISE(FAIL, 'forced finding failure'); END;
             CREATE TRIGGER fail_atomic_issue BEFORE INSERT ON tenant_issue_extra
             WHEN NEW.id = 'q-boom' BEGIN SELECT RAISE(FAIL, 'forced issue failure'); END;",
        )
        .unwrap();
    }
    let boom_ins = InspectionEntry {
        id: "i-atomic-fail-full".into(),
        ..ins_entry
    };
    assert!(a
        .save_new_inspection_atomic(
            &boom_ins,
            &pid,
            &bid,
            None,
            "",
            Some(r#"["消火栓"]"#),
            &[FindingSave {
                id: "f-boom".into(),
                system: "消火栓".into(),
                desc: "触发回滚".into(),
                deleted: false,
                overlay: false,
            }],
        )
        .is_err());
    assert_eq!(a.op_count().unwrap(), ops_before);
    assert!(a.all_inspections_extra().unwrap().iter().all(|e| e.id != "i-atomic-fail-full"));
    assert!(!a.all_inspection_edits_full().unwrap().contains_key("i-atomic-fail-full"));
    assert!(active_finding_ids(&a).iter().all(|id| id != "f-boom"));

    let boom_visit = TenantVisitEntry {
        id: "v-atomic-fail-full".into(),
        ..visit_entry
    };
    assert!(a
        .save_new_tenant_visit_atomic(
            &boom_visit,
            &pid,
            &tid,
            "不应落库",
            &[IssueSave {
                id: "q-boom".into(),
                desc: "触发回滚".into(),
                deleted: false,
                overlay: false,
            }],
        )
        .is_err());
    assert_eq!(a.op_count().unwrap(), ops_before);
    assert!(a.all_tenant_visits_extra().unwrap().iter().all(|e| e.id != "v-atomic-fail-full"));
    assert!(!a.all_tenant_visit_edits_full().unwrap().contains_key("v-atomic-fail-full"));
    assert!(active_issue_ids(&a).iter().all(|id| id != "q-boom"));
    // 回滚后本机链头未前进，后续正常写操作序号仍连续可用。
    a.save_inspection_edit("i-atomic-ok", "2026-12-22", "回滚后正常编辑").unwrap();
    sync_all(&mut a, &mut b);
    assert_eq!(a.heads().unwrap(), b.heads().unwrap());
}

#[test]
fn unsigned_local_soft_delete_is_backfilled_as_deleted_op_on_initial_sync() {
    let dir = named_tmp("unsigned-soft-delete-backfill");
    let db_a = dir.join("a.db");
    {
        let mut u = Store::open(&db_a).unwrap();
        u.add_inspection(&inspection("i-unsigned")).unwrap();
        u.add_finding("f-u-del", "i-unsigned", "消火栓", "离线删除异常").unwrap();
        u.add_finding("f-u-live", "i-unsigned", "消火栓", "离线保留异常").unwrap();
        u.save_inspection_full(
            "i-unsigned",
            "2026-12-20",
            "正常",
            "",
            None,
            &[FindingSave {
                id: "f-u-del".into(),
                system: String::new(),
                desc: "离线删除异常".into(),
                deleted: true,
                overlay: false,
            }],
        )
        .unwrap();
        u.add_tenant_visit(&visit("v-u")).unwrap();
        u.add_tenant_issue("q-u-del", "v-u", "离线删除问题").unwrap();
        // 走 visit full 删除 q-u-del
        u.save_tenant_visit_full(
            "v-u",
            "2026-12-21",
            "异常",
            "整改",
            "",
            &[IssueSave {
                id: "q-u-del".into(),
                desc: "离线删除问题".into(),
                deleted: true,
                overlay: false,
            }],
        )
        .unwrap();
        assert_eq!(u.op_count().unwrap(), 0, "无签名模式不写 op_log");
        assert_eq!(active_finding_ids(&u).len(), 1);
        assert_eq!(active_issue_ids(&u).len(), 0);
        assert!(u.deleted_findings_for_ledger().unwrap().iter().any(|r| r.0 == "f-u-del"));
        assert!(u.deleted_issues_for_ledger().unwrap().iter().any(|r| r.0 == "q-u-del"));
    }

    let mut a = Store::open(&db_a).unwrap();
    a.enable_sync(Box::new(FakeSigner {
        device: DeviceId::from_bytes([0x63; 16]),
    }))
    .unwrap();
    assert!(a.ensure_initial_ops().unwrap() >= 5);
    // 重复执行幂等：不重复签发已覆盖实体（含已删子项）。
    assert_eq!(a.ensure_initial_ops().unwrap(), 0);

    let mut b = open(&dir, "b.db", 0x64);
    for op in a.ops_after(a.device_id(), 0, 1000).unwrap() {
        b.apply_remote_op(&op).unwrap();
    }
    assert_eq!(
        active_finding_ids(&b),
        std::collections::BTreeSet::from(["f-u-live".to_string()])
    );
    assert!(active_issue_ids(&b).is_empty());
    assert!(b.deleted_findings_for_ledger().unwrap().iter().any(|r| r.0 == "f-u-del"));
    assert!(b.deleted_issues_for_ledger().unwrap().iter().any(|r| r.0 == "q-u-del"));
    assert_eq!(a.deleted_findings_for_ledger().unwrap(), b.deleted_findings_for_ledger().unwrap());
}

#[test]
fn manual_ledger_fact_edit_syncs_and_converges_between_peers() {
    let dir = tmp();
    let mut a = open(dir.path(), "manual-a.db", 11);
    let mut b = open(dir.path(), "manual-b.db", 12);

    let entry = ManualLedger {
        id: "m-sync-edit-1".into(),
        project: "P1".into(),
        building: "1#公寓".into(),
        month: "2026-12".into(),
        system: "".into(),
        desc: "初始隐患描述".into(),
        found_date: "2026-12-20".into(),
    };
    let e1 = LedgerEdit { remark: "原备注".into(), repairer: "原整改人".into(), close_date: "".into() };
    a.add_manual_ledger_atomic(&entry, "P1", &e1).unwrap();

    let dev_a = a.device_id();
    for op in a.ops_after(dev_a, 0, 100).unwrap() {
        b.apply_remote_op(&op).unwrap();
    }
    assert_eq!(b.all_manual_ledger().unwrap().len(), 1);
    assert_eq!(b.all_manual_ledger().unwrap()[0].desc, "初始隐患描述");

    // A 端修改手工隐患的事实字段与三字段（每日巡检页与隐患台账共用此原子更新）。
    let entry2 = ManualLedger {
        building: "2#公寓".into(),
        desc: "修正后隐患描述".into(),
        found_date: "2026-12-21".into(),
        ..entry.clone()
    };
    let e2 = LedgerEdit { remark: "新备注".into(), repairer: "新整改人".into(), close_date: "2026-12-22".into() };
    a.update_manual_ledger_atomic(&entry2, "P1", &e2).unwrap();

    let last_a_seq = a.ops_after(dev_a, 0, 100).unwrap().last().unwrap().seq;
    for op in a.ops_after(dev_a, last_a_seq - 2, 100).unwrap() {
        b.apply_remote_op(&op).unwrap();
    }

    let la = a.all_manual_ledger().unwrap();
    let lb = b.all_manual_ledger().unwrap();
    assert_eq!(la.len(), 1);
    assert_eq!(lb.len(), 1, "同步后不能多出重复手工台账行");
    assert_eq!(la[0].building, "2#公寓");
    assert_eq!(la[0].desc, "修正后隐患描述");
    assert_eq!(la[0].found_date, "2026-12-21");
    assert_eq!(lb[0].building, la[0].building);
    assert_eq!(lb[0].desc, la[0].desc);
    assert_eq!(lb[0].found_date, la[0].found_date);
    assert_eq!(lb[0].month, la[0].month);
    let eb = b.all_ledger_edits().unwrap();
    assert_eq!(eb.get("manual:m-sync-edit-1").map(|e| e.close_date.as_str()), Some("2026-12-22"));
    assert_eq!(eb.get("manual:m-sync-edit-1").map(|e| e.remark.as_str()), Some("新备注"));
}


fn push_ops_from(src: &Store, dst: &mut Store) {
    let dev = src.device_id();
    let ops = src.ops_after(dev, 0, 100_000).unwrap();
    for op in &ops {
        dst.apply_remote_op(op).unwrap();
    }
}

#[test]
fn chain_overwritten_early_loser_still_conflicts_with_concurrent_winner() {
    let dir = tmp();
    let mut a = open(dir.path(), "ca.db", 1);
    let mut b = open(dir.path(), "cb.db", 2);
    let mut c = open(dir.path(), "cc.db", 3);
    let edit = |remark: &str| LedgerEdit {
        remark: remark.into(),
        repairer: "".into(),
        close_date: "".into(),
    };
    // 1) A 写「甲」；2) B 先同步见过 A 再写「乙」（B 因果覆盖 A）；3) C 离线写「丙」且 HLC 更大。
    a.save_ledger_edit("fire:chain", &edit("甲方案")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    push_ops_from(&a, &mut b);
    b.save_ledger_edit("fire:chain", &edit("乙方案")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(10));
    c.save_ledger_edit("fire:chain", &edit("丙方案")).unwrap();

    // B 收到并发的 C：C(HLC 更大) 胜出；对 C 而言 A 的「甲」从未见过（并发落败），B 的「乙」也落败。
    push_ops_from(&c, &mut b);

    assert_eq!(
        b.all_ledger_edits().unwrap().get("fire:chain").unwrap().remark,
        "丙方案",
        "HLC 最大的丙应成为最终胜者"
    );
    let conflicts = b.conflicts().unwrap();
    let losers: Vec<&str> = conflicts.iter()
        .filter(|c| c.field == "remark")
        .map(|c| c.loser_value.as_str())
        .collect();
    assert!(losers.contains(&"乙方案"), "B 的乙方案应进冲突收件箱，实际 losers={losers:?}");
    assert!(
        losers.contains(&"甲方案"),
        "A 的甲方案与最终胜者丙并发且落败，必须进冲突收件箱而不得被中间因果覆盖静默丢弃；实际 losers={losers:?}"
    );
}

#[test]
fn causal_chain_overwritten_by_winner_not_reported_and_peer_only_loser_reported() {
    // 对照 1：纯因果链 A→B（无第三方并发）不产生任何冲突。
    let dir = tmp();
    let mut a = open(dir.path(), "da.db", 11);
    let mut b = open(dir.path(), "db.db", 12);
    let edit = |remark: &str| LedgerEdit {
        remark: remark.into(),
        repairer: "".into(),
        close_date: "".into(),
    };
    a.save_ledger_edit("fire:pure", &edit("初稿")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    push_ops_from(&a, &mut b);
    b.save_ledger_edit("fire:pure", &edit("定稿")).unwrap();
    assert!(b.conflicts().unwrap().is_empty(), "纯因果覆盖不是冲突，不得误报");

    // 对照 2：C 并发写低 HLC（先写），A 写甲（中间），B 见过 A 写乙（后写，最终胜者）：
    // 最终胜者 B 已因果覆盖 A 的「甲」→ 甲不应报冲突；B 未见过 C，C 并发落败 → 只报 C。
    let mut a2 = open(dir.path(), "ea.db", 21);
    let mut b2 = open(dir.path(), "eb.db", 22);
    let mut c2 = open(dir.path(), "ec.db", 23);
    c2.save_ledger_edit("fire:mix", &edit("丙并发")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(10));
    a2.save_ledger_edit("fire:mix", &edit("甲中间")).unwrap();
    push_ops_from(&a2, &mut b2);
    std::thread::sleep(std::time::Duration::from_millis(10));
    b2.save_ledger_edit("fire:mix", &edit("乙胜者")).unwrap();
    push_ops_from(&c2, &mut b2);

    assert_eq!(b2.all_ledger_edits().unwrap().get("fire:mix").unwrap().remark, "乙胜者");
    let losers: Vec<String> = b2.conflicts().unwrap().into_iter()
        .filter(|c| c.field == "remark")
        .map(|c| c.loser_value)
        .collect();
    assert_eq!(losers, vec!["丙并发".to_string()], "胜者已因果覆盖的甲不报冲突、只报并发落败的丙，实际 {losers:?}");
}

