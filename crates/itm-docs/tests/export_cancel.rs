//! 导出取消检查点回归测试：取消时立即返回 Err("导出已取消") 且不留下目标半成品文件；
//! 未取消时正常产出完整文件，保证原功能不受新增取消参数影响。

use itm_docs::legacy_report::{
    write_fire_report_sections_cancel, write_tenant_report_cancel, ReportBuilding, ReportMeta,
    ReportSections, ReportSystem, ReportTenant, TenantReportOptions,
};
use itm_docs::{write_tenant_ledger_docx_cancel, write_tenant_ledger_xlsx_cancel, TenantLedgerRow, TenantPhotoGroup};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

fn tmpdir(tag: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    let root = base.join(format!("export-cancel-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn make_photo(dir: &Path, name: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let mut img = image::RgbImage::new(60, 40);
    for px in img.pixels_mut() {
        *px = image::Rgb([180, 90, 40]);
    }
    img.save(dir.join(name)).unwrap();
}

fn meta() -> ReportMeta {
    ReportMeta {
        title: "测试报告".into(),
        month_label: "2026年12月".into(),
        subtitle: String::new(),
        cover_rows: vec![("项目名称".into(), "测试项目".into())],
    }
}

fn fire_buildings(root: &Path) -> Vec<ReportBuilding> {
    (0..4)
        .map(|i| {
            let pdir = root.join(format!("b{i}"));
            for k in 0..3 {
                make_photo(&pdir, &format!("p{k}.jpg"));
            }
            ReportBuilding {
                name: format!("{}号楼", i + 1),
                date: "2026-12-20".into(),
                date_note: String::new(),
                systems: vec![ReportSystem {
                    name: "消火栓系统".into(),
                    ok: false,
                    findings: vec!["箱门损坏".into()],
                }],
                handling: "已联系维修".into(),
                photo_dir: pdir,
            }
        })
        .collect()
}

#[test]
fn fire_report_cancel_stops_before_writing_output() {
    let root = tmpdir("fire");
    let buildings = fire_buildings(&root);
    let out = root.join("out.docx");
    let calls = AtomicUsize::new(0);
    let mut progress = |_p: &str, _d: usize, _t: usize| {
        calls.fetch_add(1, Ordering::SeqCst);
    };
    // 第 2 次进度回调后请求取消（封面已报 1 次，照片压缩第 1 张时报第 2 次）。
    let cancel_flag = AtomicUsize::new(0);
    let cancelled = || cancel_flag.load(Ordering::SeqCst) >= 2;
    let c2 = || {
        // 闭包内通过 progress 计数同步推进取消阈值。
        cancel_flag.store(calls.load(Ordering::SeqCst), Ordering::SeqCst);
        cancel_flag.load(Ordering::SeqCst) >= 2
    };
    let _ = cancelled;
    let err = write_fire_report_sections_cancel(
        &out, &meta(), &buildings, ReportSections::All, &mut progress, &c2,
    )
    .expect_err("取消必须返回 Err");
    assert!(err.contains("已取消"), "错误文案应说明已取消：{err}");
    assert!(!out.exists(), "取消后绝不能留下目标半成品文件");
}

#[test]
fn fire_report_uncancelled_produces_file() {
    let root = tmpdir("fire-ok");
    let buildings = fire_buildings(&root);
    let out = root.join("ok.docx");
    let mut progress = |_: &str, _: usize, _: usize| {};
    write_fire_report_sections_cancel(
        &out, &meta(), &buildings, ReportSections::All, &mut progress, &|| false,
    )
    .expect("未取消应正常导出成功");
    assert!(out.is_file() && std::fs::metadata(&out).unwrap().len() > 1000);
}

#[test]
fn tenant_report_and_ledger_exports_cancel_cleanly() {
    let root = tmpdir("tenant");
    let pdir = root.join("t1");
    for k in 0..4 {
        make_photo(&pdir, &format!("p{k}.jpg"));
    }
    let tenants = vec![ReportTenant {
        name: "一号食堂".into(),
        date: "2026-12-20".into(),
        status: "异常".into(),
        problems: vec!["灭火器过期".into()],
        advice: "限期整改".into(),
        photo_dir: pdir.clone(),
        removed: false,
    }];
    let out_doc = root.join("tenant.docx");
    let mut progress = |_: &str, _: usize, _: usize| {};
    let err = write_tenant_report_cancel(
        &out_doc, &meta(), &tenants, &TenantReportOptions::default(), &mut progress, &|| true,
    )
    .expect_err("立即取消应返回 Err");
    assert!(err.contains("已取消"));
    assert!(!out_doc.exists(), "承租报告取消后不得留下目标文件");

    let rows = vec![TenantLedgerRow {
        seq: 1,
        tenant: "一号食堂".into(),
        dept: String::new(),
        date: "2026-12-20".into(),
        item: "消防安全".into(),
        hazard: "一号食堂：灭火器过期".into(),
        level: "中".into(),
        measure: "整改".into(),
        deadline: "7日".into(),
        owner: String::new(),
        result: String::new(),
        close_date: String::new(),
        remark: String::new(),
    }];
    let groups = vec![TenantPhotoGroup { tenant: "一号食堂".into(), dir: pdir }];
    let lx = root.join("ledger.xlsx");
    let ld = root.join("ledger.docx");
    assert!(write_tenant_ledger_xlsx_cancel(&lx, &rows, &groups, &mut progress, &|| true).is_err());
    assert!(write_tenant_ledger_docx_cancel(&ld, "标题", "副标题", &rows, &groups, &mut progress, &|| true).is_err());
    assert!(!lx.exists() && !ld.exists(), "台账导出取消后不得留下半成品");
}
