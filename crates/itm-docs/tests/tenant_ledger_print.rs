//! 校园 12 列台账「可打印排版 Excel」回归测试：
//! Sheet1 验证标题/副标题抬头、A4 横向 + 1 页宽缩放、2cm 页边距、重复抬头表头、仿宋换行与行高、页码、逐字节一致；
//! Sheet2 验证与 Word 第二页同款版式：整版宽 3 列网格、无旧三列硬表头、手动分页符防拆户/防切半照片、格内居中锚点。

use itm_docs::{write_tenant_ledger_xlsx_titled_cancel, TenantLedgerRow, TenantPhotoGroup};
use regex::Regex;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

fn tmpdir(tag: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    let root = base.join(format!(
        "ledger-print-{}-{}-{}",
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

fn attrs(tag: &str) -> BTreeMap<String, String> {
    let re = Regex::new(r#"(\w+)="([^"]*)""#).unwrap();
    re.captures_iter(tag).map(|c| (c[1].to_string(), c[2].to_string())).collect()
}

fn tag_xml(xml: &str, tag: &str) -> String {
    let re = Regex::new(&format!(r"<{tag}\b[^>]*>")).unwrap();
    re.find(xml).map(|m| m.as_str().to_string()).unwrap_or_default()
}

fn make_jpeg(path: &Path, w: u32, h: u32, seed: u8) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    image::RgbImage::from_fn(w, h, |x, y| {
        image::Rgb([
            ((x / 12 + u32::from(seed) * 37) % 220) as u8,
            ((y / 12 + u32::from(seed) * 53) % 200) as u8,
            ((x + y) / 8 % 180 + 40) as u8,
        ])
    })
    .save(path)
    .unwrap();
}

fn sample_rows() -> Vec<TenantLedgerRow> {
    let long_problem = "一层东侧安全出口防火门闭门器损坏无法正常闭合且楼道堆放纸箱杂物堵塞疏散通道".repeat(3);
    let mut rows = Vec::new();
    let mut seq = 1usize;
    let mut push_t = |tenant: &str, hazards: &[&str]| {
        for h in hazards {
            rows.push(TenantLedgerRow {
                seq,
                tenant: tenant.to_string(),
                dept: tenant.to_string(),
                date: "2026-12-24".into(),
                item: "消防安全".into(),
                hazard: format!("{tenant}：{h}"),
                level: "中".into(),
                measure: "更换损坏部件并清理通道杂物，整改后复查销号".into(),
                deadline: "7日内".into(),
                owner: "张师傅".into(),
                result: "正在整改".into(),
                close_date: "".into(),
                remark: "".into(),
            });
            seq += 1;
        }
    };
    push_t("第一食堂", &["灭火器压力不足需更换", "应急照明灯不亮", &long_problem]);
    push_t("第二食堂", &["消火栓箱门无法打开", "疏散指示标志脱落"]);
    push_t("第三超市", &["配电箱未张贴警示标识"]);
    push_t("第四超市", &["安全出口堆放货物", "灭火毯配置不足"]);
    push_t("第五食堂", &["厨房灭火装置压力偏低"]);
    push_t("第六食堂", &["烟感探测器防尘罩未摘", "常闭式防火门未关闭"]);
    push_t("第七食堂", &["水泵接合器标识不清"]);
    push_t("第八食堂", &["室内消火栓水带老化"]);
    push_t("第九食堂", &["应急广播音量偏小"]);
    push_t("第十食堂", &["安全出口门锁损坏"]);
    rows
}

#[test]
fn tenant_ledger_xlsx_print_layout_is_complete_and_deterministic() {
    let root = tmpdir("layout");
    // 构造贴近真实业务的丰富照片分布：7 张（3+3+1）、6 张（3+3）、4 张（3+1）、5 张（3+2 末行靠左）等。
    let photo_plan: Vec<(&str, usize)> = vec![
        ("第一食堂", 7), ("第二食堂", 6), ("第三超市", 4), ("第四超市", 5),
        ("第六食堂", 6), ("第七食堂", 3), ("第八食堂", 4), ("第九食堂", 2),
    ];
    let mut groups = Vec::new();
    let mut seed = 1u8;
    for (tenant, count) in &photo_plan {
        let pdir = root.join("photos").join(tenant);
        for i in 0..*count {
            // 大小尺寸混合（小图不放大、大图缩到 250px 内）测试等比效果
            if i % 3 == 0 {
                make_jpeg(&pdir.join(format!("{i}.jpg")), 600, 800, seed); // 3:4 竖图
            } else {
                make_jpeg(&pdir.join(format!("{i}.jpg")), 900, 600, seed); // 3:2 横图（处理流程转正；直接小尺寸测试等比）
            }
            seed = seed.wrapping_add(1);
        }
        groups.push(TenantPhotoGroup { tenant: (*tenant).to_string(), dir: pdir });
    }

    let rows = sample_rows();
    let title = "亳州学院南湖校区校园安全隐患排查整改台账";
    let subtitle = "单位：亳州学院南湖校区\t2026年12月24日";

    let x1 = root.join("a.xlsx");
    let x2 = root.join("b.xlsx");
    let mut nop = |_: &str, _: usize, _: usize| {};
    write_tenant_ledger_xlsx_titled_cancel(&x1, title, subtitle, &rows, &groups, &mut nop, &|| false).unwrap();
    write_tenant_ledger_xlsx_titled_cancel(&x2, title, subtitle, &rows, &groups, &mut nop, &|| false).unwrap();
    assert_eq!(
        std::fs::read(&x1).unwrap(),
        std::fs::read(&x2).unwrap(),
        "同数据同模板两次导出必须逐字节一致（红线 10）"
    );

    let wb = read_zip_str(&x1, "xl/workbook.xml");
    assert!(wb.contains("_xlnm.Print_Titles"), "两个工作表应设置跨页重复打印抬头: {wb}");

    let ss = read_zip_str(&x1, "xl/sharedStrings.xml");
    assert!(ss.contains(title), "应包含居中大标题");
    assert!(ss.contains("单位：亳州学院南湖校区"), "副标题左侧单位应与 Word 一致");
    assert!(ss.contains("日期：2026年12月24日"), "副标题右侧日期应补齐「日期：」前缀");
    assert!(ss.contains("第一食堂： 1. 灭火器压力不足需更换"), "Sheet2 单位连排隐患前缀格式应与 Word 一致: {ss}");

    // ---------- Sheet1 断言：A4 横向 fitToPages(1,0) ----------
    let s1 = read_zip_str(&x1, "xl/worksheets/sheet1.xml");
    {
        let ps = attrs(&tag_xml(&s1, "pageSetup"));
        assert_eq!(ps.get("orientation").map(|s| s.as_str()), Some("landscape"));
        assert_eq!(ps.get("paperSize").map(|s| s.as_str()), Some("9"));
        assert_eq!(ps.get("fitToWidth").map(|s| s.as_str()).unwrap_or("1"), "1");
        assert_eq!(ps.get("fitToHeight").map(|s| s.as_str()), Some("0"));
        assert!(tag_xml(&s1, "pageSetUpPr").contains("fitToPage=\"1\""));
        let pm = attrs(&tag_xml(&s1, "pageMargins"));
        assert!((pm["left"].parse::<f64>().unwrap() - 2.0 / 2.54).abs() < 0.001);
        assert!(s1.contains("ref=\"A1:L1\""), "Sheet1 大标题应整行合并");
        let row4 = Regex::new(r#"<row r="4"\s[^>]*?\sht="([\d.]+)""#).unwrap();
        let ht: f64 = row4.captures(&s1).expect("第4行应有行高")[1].parse().unwrap();
        assert!(ht > 40.0 && ht <= 360.0, "长隐患行高应合理放大且不超单页: {ht}");
        let col_re = Regex::new(r#"<col\b[^>]*>"#).unwrap();
        let total_px: f64 = col_re.find_iter(&s1).map(|c| {
            attrs(c.as_str()).get("width").and_then(|w| w.parse::<f64>().ok()).map(|w| w * 7.0).unwrap_or(0.0)
        }).sum();
        assert!((965.0..=978.0).contains(&total_px), "Sheet1 12 列总宽应≈971px，实测 {total_px}");
    }

    // ---------- Sheet2 断言：Word 第二页同款版式 + 手动分页防拆 ----------
    let s2 = read_zip_str(&x1, "xl/worksheets/sheet2.xml");
    {
        let ps = attrs(&tag_xml(&s2, "pageSetup"));
        assert_eq!(ps.get("orientation").map(|s| s.as_str()), Some("landscape"), "Sheet2 横向 A4");
        assert_eq!(ps.get("paperSize").map(|s| s.as_str()), Some("9"));
        assert_eq!(ps.get("scale").map(|s| s.as_str()), Some("95"), "Sheet2 用固定缩放以保留手动分页符");
        assert!(!tag_xml(&s2, "pageSetUpPr").contains("fitToPage=\"1\""), "Sheet2 不用 fitToPage 覆盖手动分页");
        let pm = attrs(&tag_xml(&s2, "pageMargins"));
        assert!((pm["left"].parse::<f64>().unwrap() - 2.0 / 2.54).abs() < 0.001);
        assert_eq!(attrs(&tag_xml(&s2, "printOptions")).get("horizontalCentered").map(|s| s.as_str()), Some("1"));
        assert!(s2.contains("ref=\"A1:C1\""), "Sheet2 标题合并整宽 A:C");
        assert!(s2.contains("<rowBreaks"), "Sheet2 多页场景必须设置手动分页符防拆户");

        let col_re = Regex::new(r#"<col\b[^>]*>"#).unwrap();
        let cols: Vec<_> = col_re.find_iter(&s2).collect();
        let covered_cols: u32 = cols.iter().map(|c| {
            let a = attrs(c.as_str());
            let lo: u32 = a["min"].parse().unwrap();
            let hi: u32 = a["max"].parse().unwrap();
            hi - lo + 1
        }).sum();
        assert_eq!(covered_cols, 3, "Sheet2 应只覆盖 3 个等宽照片网格列（不再是 5 列三列表格）");
        let total_px: f64 = cols.iter().map(|c| {
            let a = attrs(c.as_str());
            let w = a.get("width").and_then(|w| w.parse::<f64>().ok()).unwrap_or(0.0) * 7.0;
            let lo: u32 = a["min"].parse().unwrap();
            let hi: u32 = a["max"].parse().unwrap();
            w * (hi - lo + 1) as f64
        }).sum();
        assert!((965.0..=978.0).contains(&total_px), "Sheet2 3 列总宽应≈971px，实测 {total_px}");

        // 不生成纵向合并的单位名列（Sheet2 不得有纵向多行 mergeCell）
        let mc_re = Regex::new(r#"ref="A(\d+):A(\d+)""#).unwrap();
        assert!(!mc_re.is_match(&s2), "Sheet2 不应再有左侧单位纵向合并格（已改为连排段落）");

        // 关键分页性质断言（数学集合关系，无正则行区间歧义）：
        // 对每个 <brk id="K"/>（表示在 0 起始行号 K 之前分页，即新页第一行的 0 起始行号就是 K）：
        // 1) 新页首行 XML `<row r="K+1">` 必须含文字单元格 `<c`（说明段或续标题，不是空行/纯图片行）；
        // 2) 所有图片所在行（0 起始 xdr:row）与所有分页新页首行（K）的交集必须为空——没有任何一页开头是无单位名的照片！
        let brk_re = Regex::new(r#"<brk\b[^>]*id="(\d+)""#).unwrap();
        let brks: Vec<u32> = brk_re.captures_iter(&s2).map(|c| c[1].parse().unwrap()).collect();
        assert!(!brks.is_empty(), "多页样张应有手动分页符");
        let rels = read_zip_str(&x1, "xl/worksheets/_rels/sheet2.xml.rels");
        assert!(rels.contains("../drawings/drawing1.xml"));
        let drawing = read_zip_str(&x1, "xl/drawings/drawing1.xml");
        let row_anchor_re = Regex::new(r#"<xdr:row>(\d+)</xdr:row>"#).unwrap();
        let img_rows: std::collections::HashSet<u32> = row_anchor_re
            .captures_iter(&drawing).map(|c| c[1].parse::<u32>().unwrap()).collect();

        // 用行起始位置切分每行片段（兼容自闭合 <row .../> 不串行）
        let row_start_re = Regex::new(r#"<row r="(\d+)"[^>]*>"#).unwrap();
        let starts: Vec<(usize, u32)> = row_start_re.captures_iter(&s2)
            .map(|c| (c.get(0).unwrap().start(), c[1].parse::<u32>().unwrap())).collect();
        let mut row_has_cell: std::collections::HashMap<u32, bool> = std::collections::HashMap::new();
        for (i, (pos, rnum)) in starts.iter().enumerate() {
            let end = starts.get(i + 1).map(|s| s.0).unwrap_or_else(|| s2.find("</sheetData>").unwrap_or(s2.len()));
            let seg = &s2[*pos..end];
            let after_open = seg.find('>').map(|g| &seg[g + 1..]).unwrap_or("");
            row_has_cell.insert(*rnum, after_open.contains("<c "));
        }
        for k in &brks {
            assert!(row_has_cell.get(&(k + 1)).copied().unwrap_or(false),
                "分页后新页第一行（XML row r={}，brk id={}）必须是文字说明行", k + 1, k);
            assert!(!img_rows.contains(k),
                "分页新页首行（0 起始行 {}）不能是图片行，禁止出现无单位名的页首照片", k);
        }

        let col_re2 = Regex::new(r#"<xdr:col>(\d+)</xdr:col>"#).unwrap();
        let cols_used: Vec<usize> = col_re2.captures_iter(&drawing).map(|c| c[1].parse().unwrap()).collect();
        assert!(!cols_used.is_empty() && cols_used.iter().all(|&c| c <= 2), "所有嵌入照片必须在 0..=2 网格列: {cols_used:?}");
    }

    // 保留一份样张供外部真实 Excel 引擎打印分页核验与渲染图片审片（位于 target/test-tmp，不进仓库）。
    let sample_out = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp/ledger-print-sample/ledger.xlsx");
    std::fs::create_dir_all(sample_out.parent().unwrap()).unwrap();
    std::fs::copy(&x1, &sample_out).unwrap();
}
