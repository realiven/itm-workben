//! D06 回归：12 列台账 Excel 第 5 列长隐患在 360pt 行高上限内拆续行，保证任何长度文字完整不截断。

use itm_docs::{write_tenant_ledger_xlsx_titled_cancel, TenantLedgerRow};
use regex::Regex;
use std::io::Read;
use std::path::{Path, PathBuf};

fn tmpdir(tag: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    let root = base.join(format!(
        "d06-xlsx-{}-{}-{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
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

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn shared_strings(xml: &str) -> Vec<String> {
    let si_re = Regex::new(r"(?s)<si>(.*?)</si>").unwrap();
    let t_re = Regex::new(r"(?s)<t[^>]*>(.*?)</t>").unwrap();
    si_re
        .captures_iter(xml)
        .map(|c| {
            let inner = &c[1];
            let mut txt = String::new();
            for t in t_re.captures_iter(inner) {
                txt.push_str(&xml_unescape(&t[1]));
            }
            txt
        })
        .collect()
}

fn sample_row(seq: usize, hazard: &str) -> TenantLedgerRow {
    TenantLedgerRow {
        seq,
        tenant: "第一食堂".into(),
        dept: "第一食堂".into(),
        date: "2026-12-26".into(),
        item: "消防维保".into(),
        hazard: hazard.to_string(),
        level: "一般".into(),
        measure: "已现场整改".into(),
        deadline: "2026-12-30".into(),
        owner: "张三".into(),
        result: "已完成".into(),
        close_date: "2026-12-26".into(),
        remark: "".into(),
    }
}

#[test]
fn d06_long_hazard_never_truncated_and_within_360pt() {
    let dir = tmpdir("long");
    // 350 字中文长隐患 + 900 字含 ASCII 数字字母混合超长隐患
    let mut long1 = "第一食堂：一层东侧安全出口防火门闭门器损坏无法正常闭合且楼道堆放纸箱杂物堵塞疏散通道，灭火器压力表指针在红区且巡检记录缺失需立即整改并建立台账。".to_string();
    while long1.chars().count() < 350 {
        long1.push_str("灭火器箱前堆放货物影响取用需清理并巡查记录；");
    }
    let mut long2 = String::from("2号食堂：");
    for i in 0..60 {
        long2.push_str(&format!("配电箱回路编号PD-{}绝缘电阻值偏低{}", i, i * 3));
        long2.push_str("需停电检查线路接头是否氧化松动并做好绝缘包扎处理措施；");
    }
    assert!(long1.chars().count() >= 350);
    assert!(long2.chars().count() > 900, "第二条超长文本应 >900 字，实际 {}", long2.chars().count());

    let rows = vec![sample_row(1, &long1), sample_row(2, &long2), sample_row(3, "短隐患直接放行")];
    let x1 = dir.join("a.xlsx");
    let x2 = dir.join("b.xlsx");
    let mut nop = |_: &str, _: usize, _: usize| {};
    write_tenant_ledger_xlsx_titled_cancel(&x1, "测试台账", "单位：测试\t日期：2026年12月26日", &rows, &[], &mut nop, &|| false).unwrap();
    write_tenant_ledger_xlsx_titled_cancel(&x2, "测试台账", "单位：测试\t日期：2026年12月26日", &rows, &[], &mut nop, &|| false).unwrap();
    assert_eq!(std::fs::read(&x1).unwrap(), std::fs::read(&x2).unwrap(), "导出确定性：同数据两次导出逐字节一致");

    let ss = shared_strings(&read_zip_str(&x1, "xl/sharedStrings.xml"));
    let s1 = read_zip_str(&x1, "xl/worksheets/sheet1.xml");

    let row_re = Regex::new(r#"(?s)<row\b([^>]*)>(.*?)</row>"#).unwrap();
    let attr_ht = Regex::new(r#"ht="([\d.]+)""#).unwrap();
    // 支持自闭合空样式单元格 <c r=".." s=".."/>（续行短列为空时写成自闭合，不能跨标签吞到下一个 </c>）。
    let c_re = Regex::new(r#"(?s)<c\b([^>]*?)(?:/>|>(.*?)</c>)"#).unwrap();
    let r_re = Regex::new(r#"r="([A-Z]+)(\d+)""#).unwrap();
    let v_re = Regex::new(r#"<v>(\d+)</v>"#).unwrap();

    let mut max_ht: f64 = 0.0;
    let mut row4_ht: f64 = 0.0;
    let mut col_e_parts: Vec<String> = Vec::new();
    let mut data_row_count = 0usize;
    let mut total_px: f64 = 0.0;
    let col_re = Regex::new(r#"<col\b[^>]*>"#).unwrap();
    for c in col_re.captures_iter(&s1) {
        let tag = c.get(0).unwrap().as_str();
        let w = Regex::new(r#"width="([\d.]+)""#).unwrap().captures(tag).unwrap()[1].parse::<f64>().unwrap();
        let min_c = Regex::new(r#"min="(\d+)""#).unwrap().captures(tag).unwrap()[1].parse::<f64>().unwrap();
        let max_c = Regex::new(r#"max="(\d+)""#).unwrap().captures(tag).unwrap()[1].parse::<f64>().unwrap();
        total_px += w * 7.0 * (max_c - min_c + 1.0);
    }
    assert!((965.0..=978.0).contains(&total_px), "12 列总宽必须仍约 971px: {total_px}");

    for cap in row_re.captures_iter(&s1) {
        let rnum: u32 = Regex::new(r#"r="(\d+)""#).unwrap().captures(cap[1].as_ref()).unwrap()[1].parse().unwrap();
        let mut ht = 0.0;
        if let Some(m) = attr_ht.captures(&cap[1]) {
            ht = m[1].parse().unwrap();
        }
        if rnum >= 4 {
            assert!(ht > 0.0 && ht <= 360.0, "数据行 {rnum} 行高必须 >0 且 <=360pt（拍板上限）: {ht}");
            max_ht = max_ht.max(ht);
            if rnum == 4 { row4_ht = ht; }
            data_row_count += 1;
            for cc in c_re.captures_iter(&cap[2]) {
                let col_letter = r_re.captures(&cc[1]).unwrap()[1].to_string();
                if col_letter == "E" {
                    if let Some(v) = cc.get(2).and_then(|body| v_re.captures(body.as_str())) {
                        let idx: usize = v[1].parse().unwrap();
                        col_e_parts.push(ss[idx].clone());
                    }
                }
            }
        }
    }
    assert!(row4_ht > 40.0 && row4_ht <= 360.0, "首条长隐患首行高度应合理放大且 <=360: {row4_ht}");
    assert!(data_row_count > rows.len(), "超长隐患必须拆成多个续行，data_row_count={}", data_row_count);

    // 按行顺序拼接 E 列所有非空文本块（主行 + 续行 + 第 3 行短隐患）必须与 3 条原文顺序拼接完全一致（一字不差、顺序不变）
    let joined = col_e_parts.concat();
    let expected = format!("{long1}{long2}{}", "短隐患直接放行");
    assert_eq!(joined, expected, "D06：拼接后的隐患全文必须与原文逐字符一致（不得截掉后半截、不得丢字符、不得乱序）");
    eprintln!("D06 OK: max_ht={max_ht:.2}pt, data_rows={data_row_count}, h1_chars={}, h2_chars={}", long1.chars().count(), long2.chars().count());
}
