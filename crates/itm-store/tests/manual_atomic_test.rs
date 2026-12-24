//! 手工台账原子写入测试：add_manual_ledger_atomic 一次事务写入台账行与销号/维修人/备注三字段，
//! 重新打开数据库后三字段仍齐全（验证 manual:<id> 关联键与持久化）。

use itm_store::{LedgerEdit, ManualLedger, Store};
use std::path::PathBuf;

fn temp_db(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(format!("manual-atomic-{tag}-{}.db", std::process::id()))
}

#[test]
fn manual_ledger_atomic_persists_edit_fields_across_reopen() {
    let db = temp_db("reopen");
    let _ = std::fs::remove_file(&db);
    let pid = "018e0000-0000-7000-8000-000000000099";

    {
        let mut store = Store::open(&db).unwrap();
        let entry = ManualLedger {
            id: "manual-test-atomic-001".to_string(),
            project: pid.to_string(),
            building: "一号楼".to_string(),
            month: "2026-12".to_string(),
            system: "消火栓系统".to_string(),
            desc: "箱门损坏原子测试".to_string(),
            found_date: "2026-12-10".to_string(),
        };
        let edit = LedgerEdit {
            remark: "备注必须持久保存".to_string(),
            repairer: "王维修".to_string(),
            close_date: "2026-12-12".to_string(),
        };
        store.add_manual_ledger_atomic(&entry, pid, &edit).expect("原子写入失败");
    }

    // 关闭重开模拟重启
    {
        let store = Store::open(&db).unwrap();
        let e = store
            .ledger_edit("manual:manual-test-atomic-001")
            .unwrap()
            .expect("manual:<id> 三字段覆盖记录必须存在");
        assert_eq!(e.remark, "备注必须持久保存");
        assert_eq!(e.repairer, "王维修");
        assert_eq!(e.close_date, "2026-12-12");
    }
    let _ = std::fs::remove_file(&db);
}
