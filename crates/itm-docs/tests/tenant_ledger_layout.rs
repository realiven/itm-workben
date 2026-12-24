//! 校园 12 列台账版式与旧版 ledger_docgen.rs 对齐 + BUG-015 单位名不重复回归。

use itm_docs::{
    write_tenant_ledger_docx, write_tenant_ledger_docx_with_photos,
    write_tenant_ledger_xlsx_with_photos, TenantLedgerRow, TenantPhotoGroup,
};
use regex::Regex;
use std::io::Read;
use std::path::{Path, PathBuf};

const EXPECTED_WIDTHS: [u32; 12] = [700, 1300, 1300, 1200, 2115, 660, 2115, 1300, 940, 940, 1300, 700];

fn tmpdir(tag: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    let root = base.join(format!(
        "tlayout-{}-{}-{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn read_zip_str(path: &Path, name: &str) -> String {
    let f = std::fs::File::open(path).unwrap();
    let mut z = zip::ZipArchive::new(f).unwrap();
    let mut s = String::new();
    z.by_name(name).unwrap().read_to_string(&mut s).unwrap();
    s
}

fn make_jpeg(path: &Path, w: u32, h: u32) {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).unwrap();
    }
    image::RgbImage::from_fn(w, h, |x, y| image::Rgb([(x % 200) as u8, (y % 200) as u8, 90]))
        .save(path)
        .unwrap();
}

fn row(seq: usize, tenant: &str, problem: &str) -> TenantLedgerRow {
    TenantLedgerRow {
        seq,
        tenant: tenant.into(),
        dept: String::new(),
        date: "2026-12-20".into(),
        item: "消防安全".into(),
        hazard: format!("{tenant}：{problem}"),
        level: "中".into(),
        measure: "立即整改".into(),
        deadline: "7日".into(),
        owner: String::new(),
        result: String::new(),
        close_date: String::new(),
        remark: String::new(),
    }
}

fn extract_numbers(xml: &str, pattern: &str) -> Vec<u32> {
    let re = Regex::new(pattern).unwrap();
    re.captures_iter(xml)
        .map(|c| c[1].parse::<u32>().unwrap())
        .collect()
}

fn assert_main_table_layout(xml: &str, data_row_count: usize) {
    let start = xml.find("<w:tbl>").expect("应有表格");
    let end = xml.find("</w:tbl>").expect("表格应闭合");
    let t1 = &xml[start..end];

    assert!(t1.contains(r#"<w:tblW w:w="14570" w:type="dxa"/>"#), "tblW 应为 14570 dxa：{t1}");
    assert!(t1.contains(r#"<w:tblLayout w:type="fixed"/>"#));

    let grid: Vec<u32> = extract_numbers(t1, r#"<w:gridCol w:w="(\d+)"/>"#);
    assert_eq!(grid.len(), 12, "主表应有 12 个 gridCol");
    assert_eq!(grid, EXPECTED_WIDTHS, "12 列宽度应与旧版 ledger_docgen 一致");
    assert_eq!(grid.iter().sum::<u32>(), 14570, "列宽总和必须等于版心 14570");

    let tcw = extract_numbers(t1, r#"<w:tcW w:w="(\d+)" w:type="dxa"/>"#);
    assert_eq!(tcw.len(), 12 * (data_row_count + 1), "每行 12 个 tcW");
    for (ri, chunk) in tcw.chunks(12).enumerate() {
        assert_eq!(chunk, EXPECTED_WIDTHS, "第 {ri} 行 tcW 必须与 tblGrid 一致");
    }

    // 表头小四（24）加粗，正文五号（21）
    let tr_end = t1.find("</w:tr>").unwrap();
    let header_tr = &t1[..tr_end];
    assert!(header_tr.contains("<w:tblHeader/>"), "表头跨页重复");
    assert!(header_tr.contains(r#"<w:sz w:val="24"/>"#), "表头字号应为小四 24");
    assert!(header_tr.contains("<w:b/>"), "表头应加粗");
    assert_eq!(header_tr.matches(r#"<w:sz w:val="24"/>"#).count(), 12);
    if data_row_count > 0 {
        assert!(t1.contains(r#"<w:sz w:val="21"/>"#), "表体字号应为五号 21");
    }
}

#[test]
fn campus_ledger_word_matches_legacy_layout_and_single_prefix() {
    let dir = tmpdir("word-layout");
    let rows = vec![
        row(1, "一号食堂", "灭火器过期"),
        row(2, "一号食堂", "消火栓无水"),
        row(3, "二号超市", "疏散通道堆放杂物"),
    ];
    let pdir = dir.join("photos");
    make_jpeg(&pdir.join("1.jpg"), 90, 120);
    let groups = vec![
        TenantPhotoGroup { tenant: "一号食堂".into(), dir: pdir },
        TenantPhotoGroup { tenant: "二号超市".into(), dir: dir.join("no_such_dir") },
    ];

    let out = dir.join("full.docx");
    write_tenant_ledger_docx_with_photos(
        &out,
        "亳州学院南湖校区校园安全隐患排查整改台账",
        "单位：亳州学院南湖校区\t2026年12月20日",
        &rows,
        &groups,
    )
    .unwrap();

    let xml = read_zip_str(&out, "word/document.xml");
    let styles = read_zip_str(&out, "word/styles.xml");

    // 字体：document.xml 与 styles.xml 全文仿宋、无宋体（对齐旧版断言）
    assert!(xml.contains(r#"w:eastAsia="仿宋""#));
    assert!(styles.contains(r#"w:eastAsia="仿宋""#));
    assert!(!xml.contains("宋体"), "校园台账 document.xml 不应出现宋体");
    assert!(!styles.contains("宋体"), "校园台账 styles.xml 不应出现宋体");

    // 标题三号 32 加粗居中，且全文与第二页各出现一次
    assert_eq!(
        xml.matches("亳州学院南湖校区校园安全隐患排查整改台账").count(),
        2,
        "首页与第二页各有一个标题"
    );
    assert!(xml.contains(r#"<w:sz w:val="32"/>"#));

    // 副标题右对齐 tab：tab pos = 14570 - 960 = 13610，左右各缩进 960（4 格）
    assert!(xml.contains(r#"<w:tab w:val="right" w:pos="13610"/>"#), "副标题应有右对齐制表位: {xml}");
    assert!(xml.contains(r#"<w:ind w:left="960" w:right="960"/>"#), "副标题左右各空 4 格");
    assert!(xml.contains("单位：亳州学院南湖校区"));
    assert!(xml.contains("日期：2026年12月20日"));

    assert_main_table_layout(&xml, rows.len());
    assert!(xml.contains(r#"w:pgSz w:w="16838" w:h="11906" w:orient="landscape""#));

    // 第一页第 5 列保留「单位：问题」，第二页只加一次单位前缀
    assert!(xml.contains("一号食堂：灭火器过期"), "第一页第 5 列格式不变");
    let page2 = xml.split(r#"w:type="page""#).nth(1).expect("应有第二页分页");
    assert!(page2.contains("一号食堂： 1. 灭火器过期 ｜ 2. 消火栓无水"), "第二页单次前缀连排: {page2}");
    assert!(page2.contains("二号超市： 3. 疏散通道堆放杂物"), "无照片单位也按序号列出");
    assert!(!xml.contains("一号食堂： 1. 一号食堂"), "第二页不得重复单位名（BUG-015）");
    assert!(!page2.contains("二号超市： 3. 二号超市"), "第二页不得出现重复单位前缀");

    // 无照片版 write_tenant_ledger_docx 同样遵循仿宋与列宽
    let plain_out = dir.join("plain.docx");
    write_tenant_ledger_docx(
        &plain_out,
        "测试项目校园安全隐患排查整改台账",
        "单位：测试项目　　日期：2026年12月20日",
        &rows,
    )
    .unwrap();
    let pxml = read_zip_str(&plain_out, "word/document.xml");
    let pstyles = read_zip_str(&plain_out, "word/styles.xml");
    assert!(!pxml.contains("宋体") && !pstyles.contains("宋体"));
    assert_main_table_layout(&pxml, rows.len());
    assert!(pxml.contains(r#"<w:tab w:val="right" w:pos="13610"/>"#));
    assert!(pxml.contains("单位：测试项目"));
    assert!(pxml.contains("日期：2026年12月20日"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn campus_ledger_unfilled_problem_and_interleaved_rows_dedup_tenant() {
    let dir = tmpdir("interleaved");
    // 同一单位行不相邻 + 异常未填具体问题：聚合后按单位只出一段，且不重复前缀。
    let mut r3 = row(3, "一号食堂", "（未填写具体问题）");
    r3.hazard = "一号食堂：（未填写具体问题）".into();
    r3.level = "—".into();
    r3.deadline = "—".into();
    let rows = vec![
        row(1, "一号食堂", "灭火器过期"),
        row(2, "二号食堂", "应急照明不亮"),
        r3,
    ];
    let out = dir.join("ledger.docx");
    write_tenant_ledger_docx_with_photos(&out, "测试台账", "单位：测试项目", &rows, &[]).unwrap();
    let xml = read_zip_str(&out, "word/document.xml");
    assert!(xml.contains("一号食堂： 1. 灭火器过期 ｜ 3. （未填写具体问题）"), "同一单位连排: {xml}");
    assert!(!xml.contains("一号食堂： 3. 一号食堂"), "不得拼出重复单位前缀");
    assert!(xml.contains("单位：测试项目"));
    assert!(xml.contains("日期：—"), "无日期时右侧显示日期：—");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tenant_ledger_docx_and_xlsx_with_photos_are_byte_stable() {
    let dir = tmpdir("byte-stable");
    let pdir = dir.join("photos");
    make_jpeg(&pdir.join("1.jpg"), 80, 120);
    make_jpeg(&pdir.join("2.jpg"), 100, 60);
    make_jpeg(&pdir.join("3.jpg"), 95, 95);
    let rows = vec![row(1, "食堂甲", "灭火器过期")];
    let groups = vec![TenantPhotoGroup { tenant: "食堂甲".into(), dir: pdir }];

    let d1 = dir.join("a.docx");
    let d2 = dir.join("b.docx");
    write_tenant_ledger_docx_with_photos(&d1, "台账标题", "单位：某校\t2026年12月20日", &rows, &groups).unwrap();
    write_tenant_ledger_docx_with_photos(&d2, "台账标题", "单位：某校\t2026年12月20日", &rows, &groups).unwrap();
    assert_eq!(std::fs::read(&d1).unwrap(), std::fs::read(&d2).unwrap(), "带照片台账 Word 两次导出必须逐字节一致");

    let x1 = dir.join("a.xlsx");
    let x2 = dir.join("b.xlsx");
    write_tenant_ledger_xlsx_with_photos(&x1, &rows, &groups).unwrap();
    write_tenant_ledger_xlsx_with_photos(&x2, &rows, &groups).unwrap();
    assert_eq!(std::fs::read(&x1).unwrap(), std::fs::read(&x2).unwrap(), "带照片台账 Excel 两次导出必须逐字节一致");
    let _ = std::fs::remove_dir_all(&dir);
}
