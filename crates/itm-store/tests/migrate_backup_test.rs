//! 迁移前自动一致性留底测试：旧版库升级到当前 SCHEMA_VERSION 前必须先写出可独立打开的旧版本快照。

use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn list_pre_migrate_dbs(data_dir: &Path) -> Vec<PathBuf> {
    let dir = data_dir.join("backups").join("pre-migrate");
    let mut out: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && p.file_name()
                            .map(|n| {
                                let s = n.to_string_lossy();
                                s.starts_with("pre_migrate_v")
                                    && s.contains("_to_v")
                                    && s.ends_with(".db")
                            })
                            .unwrap_or(false)
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by_key(|p| {
        p.metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH)
    });
    out
}

/// 构造一个 user_version = old_version 的最小旧库（finding_extra 无 deleted 列，含一行真实数据）。
fn make_old_db(db_path: &Path, old_version: i64, tag: &str) -> String {
    let id = format!("f-old-{tag}");
    let conn = Connection::open(db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE finding_extra(
            id            TEXT PRIMARY KEY,
            inspection_id TEXT NOT NULL,
            system        TEXT NOT NULL DEFAULT '',
            desc          TEXT NOT NULL,
            created_at    INTEGER NOT NULL
         );",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO finding_extra(id, inspection_id, system, desc, created_at)
         VALUES(?1, 'insp-old', '消火栓', '箱门损坏', 1700000000000)",
        rusqlite::params![id],
    )
    .unwrap();
    conn.execute_batch(&format!("PRAGMA user_version = {old_version};"))
        .unwrap();
    drop(conn);
    id
}

#[test]
fn v21_migrates_to_current_with_v21_snapshot_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let db = data_dir.join("itm.db");
    let row_id = make_old_db(&db, 21, "main");

    // 放一个无关文件，验证清理绝不会误删目录外/非 pre_migrate 文件。
    let unrelated = data_dir.join("backups").join("pre-migrate").join("keep-me.txt");
    std::fs::create_dir_all(unrelated.parent().unwrap()).unwrap();
    std::fs::write(&unrelated, b"not a snapshot").unwrap();

    {
        let store = itm_store::Store::open(&db).expect("v21 库应能自动迁移打开");
        assert_eq!(store.db_path(), db.as_path());
    }

    // 1. 原库已升级到当前版本，且旧行还在。
    let conn = Connection::open(&db).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, itm_store::SCHEMA_VERSION);
    let desc: String = conn
        .query_row("SELECT desc FROM finding_extra WHERE id = ?1", [&row_id], |r| r.get(0))
        .unwrap();
    assert_eq!(desc, "箱门损坏");
    drop(conn);

    // 2. 在 data/backups/pre-migrate/ 下生成了 1 个迁移前备份，版本仍是 21、无 deleted 列、数据行还在。
    let backups = list_pre_migrate_dbs(&data_dir);
    assert_eq!(backups.len(), 1, "应生成且只生成 1 份迁移前备份");
    let backup = &backups[0];
    assert_eq!(
        backup.parent().unwrap(),
        data_dir.join("backups").join("pre-migrate").as_path()
    );
    let bconn = Connection::open(backup).expect("备份应是可独立打开的一致性 SQLite 库");
    let bver: i64 = bconn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(bver, 21, "备份必须保留迁移前的 user_version=21");
    let has_deleted: bool = bconn
        .prepare("PRAGMA table_info(finding_extra)")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(1))
        .unwrap()
        .filter_map(|c| c.ok())
        .any(|c| c == "deleted");
    assert!(!has_deleted, "备份里 finding_extra 不应有迁移新增的 deleted 列");
    let bdesc: String = bconn
        .query_row("SELECT desc FROM finding_extra WHERE id = ?1", [&row_id], |r| r.get(0))
        .unwrap();
    assert_eq!(bdesc, "箱门损坏");
    assert!(unrelated.is_file(), "非备份清单内文件不得被清理");
}

#[test]
fn pre_migrate_backup_keeps_only_latest_three() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let db = data_dir.join("itm.db");

    // 连续造 4 次旧版本库升级（每次压回 v21 再重开），触发 4 次迁移前留底。
    for i in 0..4 {
        if i > 0 {
            // 把主库压回无 deleted 列的 v21 结构再打开，确保每次确实发生迁移。
            if db.exists() {
                std::fs::remove_file(&db).unwrap();
            }
            for suffix in ["-wal", "-shm"] {
                let side = PathBuf::from(format!("{}{suffix}", db.display()));
                if side.exists() {
                    std::fs::remove_file(&side).unwrap();
                }
            }
            make_old_db(&db, 21, &format!("round{i}"));
        } else {
            make_old_db(&db, 21, "round0");
        }
        std::thread::sleep(Duration::from_millis(15));
        let store = itm_store::Store::open(&db).unwrap();
        drop(store);
        let files = list_pre_migrate_dbs(&data_dir);
        assert_eq!(files.len(), (i + 1).min(3), "第 {i} 轮后备份保留数应为 min(n, 3)");
    }
}

#[test]
fn fresh_database_and_already_current_database_do_not_create_pre_migrate_backup() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("data").join("itm.db");
    {
        let s = itm_store::Store::open(&db).unwrap();
        assert_eq!(s.db_path(), db.as_path());
    }
    // 全新建库（user_version 从 0 起）不做迁移前备份。
    assert!(list_pre_migrate_dbs(db.parent().unwrap()).is_empty());
    // 已是当前版本再打开也不做迁移前备份。
    {
        let _s = itm_store::Store::open(&db).unwrap();
    }
    assert!(list_pre_migrate_dbs(db.parent().unwrap()).is_empty());
}
