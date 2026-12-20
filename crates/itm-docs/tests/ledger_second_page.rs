//! 台账第二页/Sheet2 验证：Word 含分页+按单位连排+照片；Excel 含 Sheet2。

use itm_docs::{write_tenant_ledger_docx_with_photos, write_tenant_ledger_xlsx_with_photos, TenantLedgerRow, TenantPhotoGroup};
use std::io::Read;
use std::path::{Path, PathBuf};

fn tmpdir(tag: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    let root = base.join(format!("ledger2-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn make_photo(dir: &Path, name: &str) {
    let mut img = image::RgbImage::new(40, 30);
    for px in img.pixels_mut() { *px = image::Rgb([200, 100, 50]); }
    img.save(dir.join(name)).unwrap();
}

fn read_entry(path: &Path, name: &str) -> String {
    let f = std::fs::File::open(path).unwrap();
    let mut z = zip::ZipArchive::new(f).unwrap();
    let mut s = String::new();
    z.by_name(name).unwrap().read_to_string(&mut s).unwrap();
    s
}

fn entries(path: &Path) -> Vec<String> {
    let f = std::fs::File::open(path).unwrap();
    let mut z = zip::ZipArchive::new(f).unwrap();
    (0..z.len()).map(|i| z.by_index(i).unwrap().name().to_string()).collect()
}

fn row(seq: usize, tenant: &str, hazard: &str, level: &str, deadline: &str) -> TenantLedgerRow {
    TenantLedgerRow {
        seq, tenant: tenant.into(), dept: String::new(), date: "2026-12-19".into(),
        item: "消防安全".into(), hazard: hazard.into(), level: level.into(),
        measure: "整改".into(), deadline: deadline.into(), owner: String::new(),
        result: String::new(), close_date: String::new(), remark: String::new(),
    }
}

#[test]
fn word_has_second_page_with_photos() {
    let root = tmpdir("docx");
    let pdir = root.join("photos");
    std::fs::create_dir_all(&pdir).unwrap();
    for i in 1..=4 { make_photo(&pdir, &format!("{i}.jpg")); }
    let rows = vec![
        row(1, "一号食堂", "一号食堂：灭火器过期", "中", "7日"),
        row(2, "一号食堂", "一号食堂：消火栓无水", "高", "30日"),
    ];
    let groups = vec![TenantPhotoGroup { tenant: "一号食堂".into(), dir: pdir }];
    let out = root.join("ledger.docx");
    write_tenant_ledger_docx_with_photos(&out, "测试项目校园安全隐患排查整改台账", "单位：测试项目", &rows, &groups).unwrap();

    let es = entries(&out);
    assert!(es.iter().any(|n| n == "word/media/limage1.jpeg"), "应嵌入照片: {es:?}");
    assert!(es.iter().any(|n| n == "word/media/limage4.jpeg"), "应嵌入全部 4 张: {es:?}");
    let xml = read_entry(&out, "word/document.xml");
    assert!(xml.contains(r#"w:type="page""#), "应有分页符（第二页）");
    assert!(xml.contains("一号食堂： 1. 一号食堂：灭火器过期"), "第二页应连排隐患");
    assert!(xml.contains("rIdPic1"), "应有图片引用");
    assert!(xml.contains(r#"w:ascii="仿宋""#), "表格单元格应用仿宋");
}

#[test]
fn excel_has_second_sheet() {
    let root = tmpdir("xlsx");
    let pdir = root.join("photos");
    std::fs::create_dir_all(&pdir).unwrap();
    make_photo(&pdir, "1.jpg");
    let rows = vec![row(1, "二号食堂", "二号食堂：灭火器过期", "中", "7日")];
    let groups = vec![TenantPhotoGroup { tenant: "二号食堂".into(), dir: pdir }];
    let out = root.join("ledger.xlsx");
    write_tenant_ledger_xlsx_with_photos(&out, &rows, &groups).unwrap();

    let wb = read_entry(&out, "xl/workbook.xml");
    assert!(wb.contains("隐患排查整改台账"), "Sheet1 名称应对齐旧版: {wb}");
    assert!(wb.contains("隐患内容与现场照片"), "应有 Sheet2: {wb}");
    let has_img = entries(&out).iter().any(|n| n.starts_with("xl/media/"));
    assert!(has_img, "Sheet2 应嵌入照片");
}