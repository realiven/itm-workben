//! BUG-017：Excel Sheet2 照片等比不变形、行高充足、批次/照片之间不叠盖。
//! 直接解包解析 `xl/worksheets/sheet2.xml` 行高 `ht` 与 `xl/drawings/drawing1.xml` 锚点。

use itm_docs::{write_tenant_ledger_xlsx_with_photos, TenantLedgerRow, TenantPhotoGroup};
use regex::Regex;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

fn tmpdir(tag: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    let root = base.join(format!(
        "sheet2img-{}-{}-{}",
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

fn write_jpg(path: &Path, w: u32, h: u32, seed: u8) {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).unwrap();
    }
    image::RgbImage::from_fn(w, h, |x, y| {
        image::Rgb([((x + u32::from(seed)) % 250) as u8, (y % 250) as u8, 120])
    })
    .save(path)
    .unwrap();
}

fn attr_f64(tag_or_xml: &str, attr: &str) -> f64 {
    let re = Regex::new(&format!(r#"{attr}="([^"]+)""#)).unwrap();
    let c = re.captures(tag_or_xml).unwrap_or_else(|| panic!("缺少属性 {attr}: {tag_or_xml}"));
    c[1].parse::<f64>().unwrap_or_else(|_| panic!("属性 {attr} 非数字: {}", &c[1]))
}

fn inner_u32(block: &str, tag: &str) -> u32 {
    let re = Regex::new(&format!(r"<{tag}>(\d+)</{tag}>")).unwrap();
    let c = re.captures(block).unwrap_or_else(|| panic!("缺少标签 <{tag}>: {block}"));
    c[1].parse::<u32>().unwrap()
}

struct Anchor {
    from_row: u32,
    from_col: u32,
    to_row: u32,
    from_row_off_px: f64,
    from_col_off_px: f64,
    off_y_px: f64,
    w_px: f64,
    h_px: f64,
}

fn parse_anchors(drawing_xml: &str) -> Vec<Anchor> {
    let mut out = Vec::new();
    for piece in drawing_xml.split("<xdr:twoCellAnchor").skip(1) {
        let block = piece.split("</xdr:twoCellAnchor>").next().unwrap();
        let from_sec = block.split("<xdr:from>").nth(1).unwrap().split("</xdr:from>").next().unwrap();
        let to_sec = block.split("<xdr:to>").nth(1).unwrap().split("</xdr:to>").next().unwrap();
        let from_row_off_emu = inner_u32(from_sec, "xdr:rowOff") as f64;
        let from_col_off_emu = inner_u32(from_sec, "xdr:colOff") as f64;
        let off_tag = block.split("<a:off").nth(1).unwrap().split('>').next().unwrap();
        let ext_tag = block.split("<a:ext").nth(1).unwrap().split('>').next().unwrap();
        out.push(Anchor {
            from_row: inner_u32(from_sec, "xdr:row"),
            from_col: inner_u32(from_sec, "xdr:col"),
            to_row: inner_u32(to_sec, "xdr:row"),
            from_row_off_px: from_row_off_emu / 9525.0,
            from_col_off_px: from_col_off_emu / 9525.0,
            off_y_px: attr_f64(off_tag, "y") / 9525.0,
            w_px: attr_f64(ext_tag, "cx") / 9525.0,
            h_px: attr_f64(ext_tag, "cy") / 9525.0,
        });
    }
    out
}

#[test]
fn sheet2_photos_keep_aspect_and_do_not_overlap_batches() {
    let dir = tmpdir("layout");
    // 三个单位、每家 2~4 张不同宽高比照片（均为未标记像素，遵循横图向左转竖规则）。
    // (宽, 高) → 期望正立像素尺寸：
    let specs: Vec<(&str, Vec<(&str, u32, u32, u32, u32)>)> = vec![
        ("一号食堂", vec![
            ("1.jpg", 160, 80, 80, 160),   // 横图 → 向左转竖 80×160 (0.5)
            ("2.jpg", 90, 150, 90, 150),   // 竖图原样 90×150 (0.6)
            ("3.jpg", 120, 120, 120, 120), // 方图原样 120×120 (1.0)
            ("4.jpg", 140, 60, 60, 140),   // 横图 → 60×140 (0.4286)
        ]),
        ("二号超市", vec![
            ("1.jpg", 180, 90, 90, 180),   // 横图 → 90×180
            ("2.jpg", 40, 200, 40, 200),   // 细长竖图 40×200 (0.2)
            ("3.jpg", 200, 150, 150, 200), // 横图 → 150×200
        ]),
        ("三号书店", vec![
            ("1.jpg", 70, 140, 70, 140),   // 竖图 70×140
            ("2.jpg", 160, 160, 160, 160), // 方图 160×160
        ]),
    ];

    let mut rows = Vec::new();
    let mut groups = Vec::new();
    let mut expected_portrait_dims: Vec<(u32, u32)> = Vec::new();
    let mut seq = 0usize;
    for (tenant, photos) in &specs {
        let pdir = dir.join(format!("photos/{tenant}"));
        for (i, (fname, w, h, ew, eh)) in photos.iter().enumerate() {
            write_jpg(&pdir.join(fname), *w, *h, (i as u8).wrapping_mul(37));
            expected_portrait_dims.push((*ew, *eh));
            seq += 1;
            rows.push(TenantLedgerRow {
                seq,
                tenant: (*tenant).to_string(),
                dept: String::new(),
                date: "2026-12-20".into(),
                item: "消防安全".into(),
                hazard: format!("{tenant}：问题{seq}"),
                level: "中".into(),
                measure: "整改".into(),
                deadline: "7日".into(),
                owner: String::new(),
                result: String::new(),
                close_date: String::new(),
                remark: String::new(),
            });
        }
        groups.push(TenantPhotoGroup { tenant: (*tenant).to_string(), dir: pdir });
    }

    let out = dir.join("ledger.xlsx");
    write_tenant_ledger_xlsx_with_photos(&out, &rows, &groups).unwrap();

    // 确认 sheet2 的 drawing 关联到 drawing1.xml
    let rels = read_zip_str(&out, "xl/worksheets/_rels/sheet2.xml.rels");
    assert!(rels.contains("../drawings/drawing1.xml"), "sheet2 应关联 drawing1.xml: {rels}");

    let sheet2 = read_zip_str(&out, "xl/worksheets/sheet2.xml");
    // 解析所有显式行高 ht（磅）并换算为像素（与 rust_xlsxwriter row_pixel_height 一致：(ht*4/3) as u32）
    let row_re = Regex::new(r#"<row\b[^>]*>"#).unwrap();
    let mut row_ht_pt: HashMap<u32, f64> = HashMap::new();
    for tag_m in row_re.find_iter(&sheet2) {
        let tag = tag_m.as_str();
        let r_xml = attr_f64(tag, "r") as u32;
        // 注意口径：sheet XML 的 <row r="..."> 是 1 起始，而 drawing 的 <xdr:row> 是 0 起始索引。
        if r_xml >= 1 && tag.contains("ht=") {
            row_ht_pt.insert(r_xml - 1, attr_f64(tag, "ht"));
        }
    }
    assert!(!row_ht_pt.is_empty(), "sheet2.xml 必须包含行高 ht 属性");

    let drawing = read_zip_str(&out, "xl/drawings/drawing1.xml");
    let mut anchors = parse_anchors(&drawing);
    assert_eq!(anchors.len(), 9, "9 张照片应全部嵌入 Sheet2: {drawing}");
    // 按行号、列号排序后与预期照片顺序一一对应（同批内列号 2,3,4 递增）
    anchors.sort_by_key(|a| (a.from_row, a.from_col));

    let row_px = |r: u32| -> f64 {
        match row_ht_pt.get(&r) {
            Some(ht) => (ht * 4.0 / 3.0).trunc().max(0.0),
            None => 20.0,
        }
    };
    let cum_row_top_px = |r: u32| -> f64 { (0..r).map(row_px).sum() };

    let mut distinct_photo_rows = std::collections::BTreeSet::new();
    for (idx, a) in anchors.iter().enumerate() {
        let (ew, eh) = expected_portrait_dims[idx];
        let exp_ratio = ew as f64 / eh as f64;
        let disp_ratio = a.w_px / a.h_px;
        let rel_err = (disp_ratio - exp_ratio).abs() / exp_ratio;
        assert!(
            rel_err < 0.03,
            "第 {idx} 张图宽高比失真：显示 {:.1}×{:.1} (比 {:.4})，期望 {:.4}（误差 {:.4}）",
            a.w_px, a.h_px, disp_ratio, exp_ratio, rel_err
        );
        assert!(a.w_px <= 250.5 && a.h_px <= 250.5 && a.w_px >= 1.0 && a.h_px >= 1.0,
            "第 {idx} 张图应等比缩进最大 250×250 框（对齐 Word 约 6.6cm）：{:.1}×{:.1}", a.w_px, a.h_px);

        // 行高充足：本图跨越的所有行累计像素高必须 ≥ 图片显示高度
        assert!(row_ht_pt.contains_key(&a.from_row), "图片所在行 {} 必须显式设置 ht", a.from_row);
        let span_px: f64 = (a.from_row..=a.to_row).map(row_px).sum();
        assert!(span_px + 1.0 >= a.h_px, "行跨度像素 {:.1} 小于图片高 {:.1}", span_px, a.h_px);
        // 单批照片不跨行压下一行：to.row 必须等于 from.row（图片完整落在自己的照片行内）
        assert_eq!(a.to_row, a.from_row, "照片不得跨到下一行造成叠盖风险（行 {}）", a.from_row);
        assert!(a.from_col <= 2, "照片应放在整版宽 3 列网格的 0..=2 列（不再有右侧三列留白表）");
        distinct_photo_rows.insert(a.from_row);

        // 用 from.row 累加行高得到的纵向起点应与 <a:off y> 一致（交叉验证锚点与行高口径）
        let y_from_rows = cum_row_top_px(a.from_row) + a.from_row_off_px;
        assert!((y_from_rows - a.off_y_px).abs() < 2.0,
            "from.row 累加行高起点 {:.1} 应与 a:off y {:.1} 一致", y_from_rows, a.off_y_px);
    }
    // 4 个照片批次必须落在 4 个不同的行上（旧 BUG 固定 pr+=2 且行高不足，这里直接验证批次分行）
    assert_eq!(distinct_photo_rows.len(), 4, "四个照片批次必须各占独立行，不能压在一起");

    // 三列网格宽度（与 Sheet2 S2_COL_PX 一致）：验证每张图在所在列内居中、且二维绝对坐标互不重叠。
    const COL_W: [f64; 3] = [324.0, 324.0, 323.0];
    let col_left = |c: u32| -> f64 { COL_W[..(c as usize).min(3)].iter().sum() };
    for (i, a) in anchors.iter().enumerate() {
        let exp_off = (COL_W[a.from_col as usize] - a.w_px).max(0.0) / 2.0;
        assert!((a.from_col_off_px - exp_off).abs() <= 2.0,
            "第 {i} 张图应在 {w} 列内水平居中（期望偏移 {exp_off:.1}px，实际 {off:.1}px）",
            w = a.from_col, exp_off = exp_off, off = a.from_col_off_px);
    }
    for i in 0..anchors.len() {
        for j in (i + 1)..anchors.len() {
            let a = &anchors[i];
            let b = &anchors[j];
            let ax1 = col_left(a.from_col) + a.from_col_off_px;
            let ax2 = ax1 + a.w_px;
            let bx1 = col_left(b.from_col) + b.from_col_off_px;
            let bx2 = bx1 + b.w_px;
            let ay1 = cum_row_top_px(a.from_row) + a.from_row_off_px;
            let ay2 = ay1 + a.h_px;
            let by1 = cum_row_top_px(b.from_row) + b.from_row_off_px;
            let by2 = by1 + b.h_px;
            let x_overlap = ax1 < bx2 - 0.5 && bx1 < ax2 - 0.5;
            let y_overlap = ay1 < by2 - 0.5 && by1 < ay2 - 0.5;
            assert!(
                !(x_overlap && y_overlap),
                "照片 {i} 与 {j} 发生重叠！A=({ax1:.1},{ay1:.1})~({ax2:.1},{ay2:.1})，B=({bx1:.1},{by1:.1})~({bx2:.1},{by2:.1})"
            );
            // 同一列垂直相邻的两张图，纵向区间端点不得交叉（按行高累加严格检查）
            if a.from_row != b.from_row && a.from_col == b.from_col {
                if a.from_row < b.from_row {
                    assert!(ay2 <= by1 + 0.5,
                        "垂直相邻图片纵向重叠（按行高累加）：图{i}底 {ay2:.1} > 图{j}顶 {by1:.1}");
                } else {
                    assert!(by2 <= ay1 + 0.5,
                        "垂直相邻图片反向重叠：图{j}底 {by2:.1} > 图{i}顶 {ay1:.1}");
                }
            }
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}
