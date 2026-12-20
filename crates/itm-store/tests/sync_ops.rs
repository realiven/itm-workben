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
