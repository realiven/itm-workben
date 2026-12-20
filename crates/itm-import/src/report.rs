//! 导入产物与对账报告。输出不含时间戳，重复运行逐字节一致。

use std::fs;
use std::path::Path;

use itm_core::entity::Entity;
use itm_core::ledger::LedgerSource;
use itm_core::value::Value;
use serde_json::{Map, Value as J, json};

use crate::legacy::Importer;

pub fn write_all(out: &Path, imp: &Importer) -> Result<(), String> {
    fs::create_dir_all(out).map_err(|e| format!("创建输出目录失败 {}: {e}", out.display()))?;

    let mut entities: Vec<&Entity> = imp.entities.iter().collect();
    entities.sort_by(|a, b| (a.kind.tag(), a.id).cmp(&(b.kind.tag(), b.id)));
    let mut nd = String::new();
    for entity in entities {
        nd.push_str(&serde_json::to_string(&entity_json(entity)).map_err(|e| e.to_string())?);
        nd.push('\n');
    }
    write(out, "entities.ndjson", &nd)?;

    let mut sources: Vec<&LedgerSource> = imp.sources.iter().collect();
    sources.sort_by(|a, b| a.source_key.cmp(&b.source_key));
    let mut nd = String::new();
    for source in sources {
        nd.push_str(&serde_json::to_string(&source_json(source)).map_err(|e| e.to_string())?);
        nd.push('\n');
    }
    write(out, "ledger_sources.ndjson", &nd)?;

    let mut manual: Vec<&LedgerSource> = imp.manual.iter().collect();
    manual.sort_by(|a, b| a.source_key.cmp(&b.source_key));
    let mut nd = String::new();
    for source in manual {
        nd.push_str(&serde_json::to_string(&source_json(source)).map_err(|e| e.to_string())?);
        nd.push('\n');
    }
    write(out, "ledger_manual.ndjson", &nd)?;

    let mut overrides = Map::new();
    for (key, value) in &imp.overrides {
        overrides.insert(
            key.clone(),
            json!({
                "remark": value.remark,
                "repairer": value.repairer,
                "close_date": value.close_date,
            }),
        );
    }
    write(
        out,
        "ledger_overrides.json",
        &serde_json::to_string_pretty(&J::Object(overrides)).map_err(|e| e.to_string())?,
    )?;

    let mut quarantined = String::new();
    let mut quarantine_counts = std::collections::BTreeMap::new();
    let mut seen_q: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for item in &imp.quarantine {
        *quarantine_counts.entry(item.kind).or_insert(0usize) += 1;
        // 稳定 ID：由内容决定，重复导入/确认记录后不变；完全相同的多行用 -2、-3 区分。
        let row_json = serde_json::to_string(&item.row).map_err(|e| e.to_string())?;
        let base = itm_core::Id128::derive(
            "quarantine",
            &[item.kind, &item.project, &row_json],
        )
        .to_hex();
        let n = seen_q.entry(base.clone()).or_insert(0);
        *n += 1;
        let id = if *n == 1 { base } else { format!("{base}-{n}") };
        quarantined.push_str(
            &serde_json::to_string(&json!({
                "id": id,
                "kind": item.kind,
                "reason": item.reason,
                "project": item.project,
                "row": item.row,
            }))
            .map_err(|e| e.to_string())?,
        );
        quarantined.push('\n');
    }
    write(out, "quarantine.ndjson", &quarantined)?;
    let quarantine_json = json!(quarantine_counts);

    let mut photos: Vec<&crate::legacy::PhotoFile> = imp.photos.iter().collect();
    photos.sort_by(|a, b| a.rel.cmp(&b.rel));
    let files: Vec<J> = photos
        .iter()
        .map(|p| {
            json!({
                "rel": p.rel,
                "owner_type": p.owner_type,
                "project": p.project,
                "month": p.month,
                "owner": p.owner,
                "sha256": p.sha256,
                "bytes": p.bytes,
            })
        })
        .collect();
    let mut deleted = String::new();
    for key in &imp.deleted_sources {
        deleted.push_str(
            &serde_json::to_string(&json!({"source_key": key})).map_err(|e| e.to_string())?,
        );
        deleted.push('\n');
    }
    write(out, "deleted_sources.ndjson", &deleted)?;
    let mut lib = String::new();
    for (phrase, advice) in &imp.problem_library {
        lib.push_str(
            &serde_json::to_string(&json!({"phrase": phrase, "advice": advice}))
                .map_err(|e| e.to_string())?,
        );
        lib.push('\n');
    }
    write(out, "problem_library.ndjson", &lib)?;
    let mut notes = String::new();
    for note in &imp.note_library {
        notes.push_str(
            &serde_json::to_string(&json!({"text": note})).map_err(|e| e.to_string())?,
        );
        notes.push('\n');
    }
    write(out, "note_library.ndjson", &notes)?;
    write(
        out,
        "photos.json",
        &serde_json::to_string_pretty(&json!({
            "files": files,
            "unique": imp.counts.photo_unique,
            "bytes": imp.counts.photo_bytes,
            "duplicate_bytes": imp.counts.photo_duplicate_bytes,
        }))
        .map_err(|e| e.to_string())?,
    )?;

    let report = json!({
        "data": imp
            .data
            .file_name()
            .map(|n| n.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default(),
        "counts": {
            "projects": imp.counts.projects,
            "buildings": imp.counts.buildings,
            "systems": imp.counts.systems,
            "inspections": imp.counts.inspections,
            "inspection_systems": imp.counts.inspection_systems,
            "findings": imp.counts.findings,
            "tenants": imp.counts.tenants,
            "visits": imp.counts.visits,
            "issues": imp.counts.issues,
            "ledger_rows": imp.counts.ledger_rows,
            "ledger_matched": imp.counts.ledger_matched,
            "ledger_unmatched": imp.counts.ledger_unmatched,
            "ledger_manual": imp.counts.ledger_manual,
            "ledger_quarantined": imp.counts.ledger_quarantined,
            "quarantine": quarantine_json,
            "photos": imp.counts.photos,
            "photo_bytes": imp.counts.photo_bytes,
            "photo_unique": imp.counts.photo_unique,
            "photo_duplicate_bytes": imp.counts.photo_duplicate_bytes,
            "missing_photo_refs": imp.counts.missing_photo_refs,
            "entities": imp.entities.len(),
            "ledger_sources": imp.sources.len(),
            "problem_library": imp.problem_library.len(),
            "note_library": imp.note_library.len(),
        },
        "problems": imp.problems,
    });
    write(
        out,
        "report.json",
        &serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?,
    )?;
    write(out, "report.txt", &format_line(imp))?;
    Ok(())
}

pub fn summary(imp: &Importer) -> String {
    format_line(imp)
}

fn format_line(imp: &Importer) -> String {
    let c = &imp.counts;
    let mut out = String::new();
    out.push_str("=== 导入完成 ===\n");
    out.push_str(&format!(
        "项目 {} · 楼栋 {} · 系统 {}\n",
        c.projects, c.buildings, c.systems
    ));
    out.push_str(&format!(
        "巡检 {} · 巡检系统 {} · 隐患 {}\n",
        c.inspections, c.inspection_systems, c.findings
    ));
    out.push_str(&format!(
        "承租单位 {} · 走访 {} · 问题 {}\n",
        c.tenants, c.visits, c.issues
    ));
    out.push_str(&format!(
        "台账 {} 行（对上来源 {} · 手工 {} · 未匹配 {} · 隔离保留 {} · 明细见 quarantine.ndjson）\n",
        c.ledger_rows, c.ledger_matched, c.ledger_manual, c.ledger_unmatched, c.ledger_quarantined
    ));
    out.push_str(&format!(
        "照片 {} 个 / {:.1} MB · 唯一 {} · 可去重 {:.1} MB · 缺失引用 {}\n",
        c.photos,
        c.photo_bytes as f64 / 1048576.0,
        c.photo_unique,
        c.photo_duplicate_bytes as f64 / 1048576.0,
        c.missing_photo_refs
    ));
    out.push_str(&format!(
        "实体 {} 个 · 台账来源 {} 条 · 待确认问题 {} 条\n",
        imp.entities.len(),
        imp.sources.len(),
        imp.problems.len()
    ));
    out
}

fn write(out: &Path, name: &str, content: &str) -> Result<(), String> {
    let path = out.join(name);
    let tmp = out.join(format!(".{name}.tmp"));
    fs::write(&tmp, content).map_err(|e| format!("写入失败 {}: {e}", tmp.display()))?;
    let synced = (|| -> Result<(), String> {
        let file = fs::OpenOptions::new()
            .write(true)
            .open(&tmp)
            .map_err(|e| format!("打开临时文件失败 {}: {e}", tmp.display()))?;
        file.sync_all()
            .map_err(|e| format!("同步临时文件失败 {}: {e}", tmp.display()))
    })();
    if let Err(e) = synced {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, &path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("替换文件失败 {}: {e}", path.display())
    })
}

fn entity_json(entity: &Entity) -> J {
    let mut fields = Map::new();
    for (name, state) in &entity.fields {
        fields.insert(name.clone(), value_json(&state.value));
    }
    json!({
        "kind": entity.kind.tag(),
        "id": entity.id.to_hex(),
        "deleted": entity.is_deleted(),
        "fields": fields,
    })
}

fn source_json(source: &LedgerSource) -> J {
    json!({
        "source_key": source.source_key,
        "kind": source.kind.tag(),
        "project": source.project,
        "building": source.building,
        "month": source.month,
        "system": source.system,
        "desc": source.desc,
        "found_date": source.found_date,
    })
}

fn value_json(value: &Value) -> J {
    match value {
        Value::Null => J::Null,
        Value::Bool(b) => J::Bool(*b),
        Value::Int(i) => J::Number((*i).into()),
        Value::Text(s) => J::String(s.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn quarantine_entries_get_stable_unique_ids() {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("import-report-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let mut imp = Importer::new(PathBuf::new());
        imp.quarantine.push(crate::legacy::Quarantine {
            kind: "ambiguous_source",
            reason: "重复来源".into(),
            project: "P".into(),
            row: json!({"楼宇名称":"1号楼","问题描述":"问题A","来源ID":"X"}),
        });
        imp.quarantine.push(crate::legacy::Quarantine {
            kind: "ambiguous_source",
            reason: "重复来源".into(),
            project: "P".into(),
            row: json!({"楼宇名称":"1号楼","问题描述":"问题A","来源ID":"X"}),
        });
        imp.quarantine.push(crate::legacy::Quarantine {
            kind: "unmatched_source",
            reason: "无法匹配".into(),
            project: "P".into(),
            row: json!({"楼宇名称":"2号楼","问题描述":"问题B","来源ID":"Y"}),
        });
        write_all(&base, &imp).unwrap();
        let first = fs::read_to_string(base.join("quarantine.ndjson")).unwrap();
        let lines: Vec<serde_json::Value> = first
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        let id0 = lines[0]["id"].as_str().unwrap().to_string();
        let id1 = lines[1]["id"].as_str().unwrap().to_string();
        let id2 = lines[2]["id"].as_str().unwrap().to_string();
        assert!(!id0.is_empty() && !id2.is_empty());
        assert_ne!(id0, id1, "完全相同的多行也必须区分");
        assert!(id1.starts_with(&id0));
        assert_ne!(id0, id2);
        // 重复写出逐字节一致，且 ID 不随顺序/次数变化。
        write_all(&base, &imp).unwrap();
        let second = fs::read_to_string(base.join("quarantine.ndjson")).unwrap();
        assert_eq!(first, second);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn all_eleven_artifacts_are_byte_identical_across_runs() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("import-determinism-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let src = root.join("src");
        std::fs::create_dir_all(src.join("projects")).unwrap();
        std::fs::write(
            src.join("projects").join("测试项目.json"),
            r#"{"项目名称":"测试项目","人员库":["张三"],"楼栋":[{"名称":"1号楼","系统":[{"名称":"消火栓系统"}]}]}"#,
        )
        .unwrap();
        // 两个独立导入器实例，各自从头扫描同一份源数据。
        let mut first_imp = Importer::new(src.clone());
        first_imp.scan().unwrap();
        let first = root.join("out1");
        write_all(&first, &first_imp).unwrap();
        let mut second_imp = Importer::new(src);
        second_imp.scan().unwrap();
        let second = root.join("out2");
        write_all(&second, &second_imp).unwrap();

        let expected = [
            "entities.ndjson",
            "ledger_sources.ndjson",
            "ledger_manual.ndjson",
            "ledger_overrides.json",
            "quarantine.ndjson",
            "deleted_sources.ndjson",
            "problem_library.ndjson",
            "note_library.ndjson",
            "photos.json",
            "report.json",
            "report.txt",
        ];
        for name in expected {
            let a = fs::read(first.join(name)).unwrap_or_else(|_| panic!("缺少产物 {name}"));
            let b = fs::read(second.join(name)).unwrap();
            assert_eq!(a, b, "产物 {name} 两次导入必须逐字节一致");
        }
        // report.json 不应含本机绝对路径（只保留源目录名）。
        let report = fs::read_to_string(first.join("report.json")).unwrap();
        assert!(!report.contains(":\\"), "report.json 不应写盘符绝对路径：{report}");
        let _ = fs::remove_dir_all(&root);
    }
}
