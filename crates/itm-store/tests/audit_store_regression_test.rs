//! 审计回归测试（itm-store）：
//! - P1-5：本地写 Op 超过 `MAX_OP_RECORD_BYTES` 时拒绝写入 `op_log`，事务回滚、不写半条、不占 seq；
//! - `library_replace` 在写入前估算词库编码体积，超限给出用户可读提示且不动词库投影。

use itm_core::DeviceId;
use itm_store::{LedgerEdit, MAX_OP_RECORD_BYTES, OpSigner, Store};

struct FakeSigner {
    device: DeviceId,
}

impl OpSigner for FakeSigner {
    fn device(&self) -> DeviceId {
        self.device
    }

    fn sign(&self, bytes: &[u8]) -> [u8; 64] {
        let mut sig = [0u8; 64];
        for (i, b) in bytes.iter().enumerate() {
            sig[i % 64] = sig[i % 64].wrapping_mul(31).wrapping_add(*b);
        }
        sig
    }

    fn ed25519_public(&self) -> [u8; 32] {
        [7u8; 32]
    }
}

fn tmp() -> tempfile::TempDir {
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix("audit-store-")
        .tempdir_in(base)
        .unwrap()
}

fn open_synced(dir: &std::path::Path, name: &str, dev: u8) -> Store {
    let mut s = Store::open(&dir.join(name)).unwrap();
    s.enable_sync(Box::new(FakeSigner {
        device: DeviceId::from_bytes([dev; 16]),
    }))
    .unwrap();
    s
}

fn edit(remark: &str) -> LedgerEdit {
    LedgerEdit {
        remark: remark.to_string(),
        repairer: "甲".into(),
        close_date: "".into(),
    }
}

fn head_seq(s: &Store) -> u64 {
    s.heads().unwrap().into_iter().map(|h| h.seq).max().unwrap_or(0)
}

#[test]
fn op_record_over_max_bytes_is_rejected_without_op_log_or_seq_growth() {
    // 常量契约：1.8 MB，且严格小于 itm-sync 单帧最大负载（2 MiB - 14 帧头 - 16 tag = 2_097_122）。
    assert_eq!(MAX_OP_RECORD_BYTES, 1_800_000);
    assert!(MAX_OP_RECORD_BYTES < 2 * 1024 * 1024 - 30);

    let dir = tmp();
    let mut s = open_synced(dir.path(), "a.db", 1);
    s.save_ledger_edit("fire:base", &edit("初始正常备注")).unwrap();
    assert_eq!(s.op_count().unwrap(), 1);
    assert_eq!(head_seq(&s), 1);
    let head_hash_before = s.heads().unwrap()[0].hash;

    // 1) 单条 Op 超过 MAX_OP_RECORD_BYTES：明确中文报错，op_log 不增长、seq 不占、投影不写。
    let oversize_text = "x".repeat(MAX_OP_RECORD_BYTES);
    let err = s
        .save_ledger_edit("fire:oversize", &edit(&oversize_text))
        .unwrap_err();
    assert!(err.contains("单条修改内容过大"), "错误提示应明确超限：{err}");
    assert_eq!(s.op_count().unwrap(), 1, "超限拒绝后 op_log 行数不得增长");
    assert_eq!(head_seq(&s), 1, "超限拒绝后 seq 不得被占用");
    assert_eq!(s.heads().unwrap()[0].hash, head_hash_before, "链头哈希不得改变");
    assert!(s.ledger_edit("fire:oversize").unwrap().is_none(), "失败 Op 投影不得落库");

    // 2) 批量写中间夹一条超限：整批事务回滚，前面的正常条也不能写半条。
    let batch = vec![
        ("fire:batch-1".to_string(), edit("批量第一条")),
        ("fire:batch-2".to_string(), edit(&oversize_text)),
        ("fire:batch-3".to_string(), edit("批量第三条")),
    ];
    assert!(s.save_ledger_edits_batch(&batch).is_err(), "含超限条的批量写必须失败");
    assert_eq!(s.op_count().unwrap(), 1, "批量中途失败必须整批回滚 op_log");
    assert_eq!(head_seq(&s), 1);
    assert!(s.ledger_edit("fire:batch-1").unwrap().is_none(), "同批前序正常项也不得部分写入");

    // 3) 紧邻上限以内的正常大 Op（约 1.798 MB）仍可正常写入并拿到 seq=2（未被前面失败占用）。
    let near_limit_text = "y".repeat(MAX_OP_RECORD_BYTES - 2048);
    s.save_ledger_edit("fire:ok-big", &edit(&near_limit_text))
        .expect("低于 MAX_OP_RECORD_BYTES 的正常大 Op 应允许写入");
    assert_eq!(s.op_count().unwrap(), 2);
    assert_eq!(head_seq(&s), 2, "被拒绝的超限写不能占掉 seq=2");
    assert_eq!(
        s.ledger_edit("fire:ok-big").unwrap().unwrap().remark.len(),
        near_limit_text.len()
    );

    // 4) 后续普通小写入 seq 继续 +1。
    s.save_ledger_edit("fire:normal-after", &edit("恢复正常写入")).unwrap();
    assert_eq!(s.op_count().unwrap(), 3);
    assert_eq!(head_seq(&s), 3, "后续正常写入 seq 应连续为 3");
}

#[test]
fn library_replace_over_limit_rejected_with_readable_error_and_projection_unchanged() {
    let dir = tmp();
    let mut s = open_synced(dir.path(), "lib.db", 2);

    let initial = vec![("保持通道畅通".to_string(), "立即清理杂物".to_string())];
    s.library_replace("note", &initial).unwrap();
    assert_eq!(s.library_get("note").unwrap(), initial);
    let count_before = s.op_count().unwrap();
    let seq_before = head_seq(&s);

    // 情形 A：编码体积超过 library_replace 预留估算余量（MAX - 1024，本身还略小于 MAX_OP_RECORD_BYTES），
    // 专门验证 library_replace 的前置估算拦截与专属可读提示。
    let p_len = 900_000usize;
    let a_len = MAX_OP_RECORD_BYTES - 1024 - p_len - 2; // encode_library_items 单行 = phrase + '\t' + advice + '\n'
    let items_near = vec![("q".repeat(p_len), "a".repeat(a_len))];
    let err_near = s.library_replace("note", &items_near).unwrap_err();
    assert!(err_near.contains("词库内容过大"), "应有词库过大提示：{err_near}");
    assert!(
        err_near.contains("请分批减少词条或缩短建议文字"),
        "应给出可操作精简建议：{err_near}"
    );
    assert_eq!(s.op_count().unwrap(), count_before, "词库超限不得写 op_log");
    assert_eq!(head_seq(&s), seq_before, "词库超限不得占 seq");
    assert_eq!(s.library_get("note").unwrap(), initial, "词库投影不得被部分改动");

    // 情形 B：编码体积直接超过 MAX_OP_RECORD_BYTES。
    let items_huge = vec![("h".repeat(950_000), "g".repeat(950_000))];
    let err_huge = s.library_replace("problem", &items_huge).unwrap_err();
    assert!(err_huge.contains("词库") && err_huge.contains("过大"), "提示应可读：{err_huge}");
    assert_eq!(s.op_count().unwrap(), count_before);

    // 未启用同步的本地库（直接投影路径）同样被 library_replace 前置检查拦截。
    let plain = Store::open(&dir.path().join("plain.db")).unwrap();
    drop(plain);
    let mut plain = Store::open(&dir.path().join("plain.db")).unwrap();
    assert!(plain.library_replace("note", &items_huge).is_err());
    assert!(plain.library_get("note").unwrap().is_empty());

    // 后续正常词库写入不受之前失败影响。
    let smaller = vec![("整改完成".to_string(), "复查确认".to_string())];
    s.library_replace("note", &smaller).unwrap();
    assert_eq!(s.library_get("note").unwrap(), smaller);
    assert_eq!(s.op_count().unwrap(), count_before + 1);
    assert_eq!(head_seq(&s), seq_before + 1);
}
