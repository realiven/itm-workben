//! 文档导出：隐患台账 Excel / Word、承租台账 Word / Excel 与旧版报告排版（legacy_report）。

pub mod advice;
pub mod legacy_report;

use std::io::Write;
use std::path::Path;

use rust_xlsxwriter::{Color, DocProperties, ExcelDateTime, Format, Workbook};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

#[derive(Clone, Debug, Default)]
pub struct LedgerExportRow {
    pub building: String,
    pub month: String,
    pub system: String,
    pub desc: String,
    pub found_date: String,
    pub remark: String,
    pub repairer: String,
    pub close_date: String,
    pub source: String,
}

fn atomic_write(path: &Path, write: impl FnOnce(&Path) -> Result<(), String>) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension().and_then(|s| s.to_str()).unwrap_or("out")
    ));
    // 所有失败路径都在这里统一收口，保证不留 .tmp。
    let result = (|| -> Result<(), String> {
        write(&tmp)?;
        {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(&tmp)
                .map_err(|e| format!("打开临时文件失败：{e}"))?;
            file.sync_all().map_err(|e| format!("同步临时文件失败：{e}"))?;
        }
        // Windows 上 rename 会原子替换已存在的目标文件：先删旧文件再改名会出现
        // 「旧文件已删、新文件没就位」的窗口，导出失败时用户连旧报告都拿不到。
        std::fs::rename(&tmp, path).map_err(|e| {
            format!("落盘失败（目标文件可能正被其他程序打开）：{e}")
        })
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// 写出隐患台账 xlsx：首行冻结、自动筛选、按内容设列宽。
pub fn write_ledger_xlsx(path: &Path, rows: &[LedgerExportRow]) -> Result<(), String> {
    let mut workbook = Workbook::new();
    // 固定文档属性，保证同数据同模板输出字节一致（不受导出时刻影响）。
    let created = ExcelDateTime::from_ymd(2026, 1, 1)
        .map_err(|e| e.to_string())?
        .and_hms(0, 0, 0)
        .map_err(|e| e.to_string())?;
    let properties = DocProperties::new()
        .set_title("隐患台账")
        .set_author("联齐消防工作台")
        .set_company("联齐消防")
        .set_creation_datetime(&created);
    workbook.set_properties(&properties);
    let mut sheet = workbook.add_worksheet();
    sheet.set_name("隐患台账").map_err(|e| e.to_string())?;

    let header = Format::new()
        .set_bold()
        .set_background_color(Color::RGB(0xF4F5F7))
        .set_border(rust_xlsxwriter::FormatBorder::Thin)
        .set_border_color(Color::RGB(0xE6E8EC));

    let headers = [
        "楼栋",
        "月份",
        "系统",
        "问题描述",
        "发现日期",
        "备注",
        "维修人员",
        "销号日期",
        "来源",
    ];
    let widths = [14.0, 10.0, 20.0, 52.0, 12.0, 24.0, 16.0, 12.0, 12.0];
    for (col, title) in headers.iter().enumerate() {
        let col = col as u16;
        sheet
            .write_string_with_format(0, col, *title, &header)
            .map_err(|e| e.to_string())?;
        sheet.set_column_width(col, widths[col as usize]).map_err(|e| e.to_string())?;
    }
    for (index, row) in rows.iter().enumerate() {
        let r = (index + 1) as u32;
        let cells = [
            &row.building,
            &row.month,
            &row.system,
            &row.desc,
            &row.found_date,
            &row.remark,
            &row.repairer,
            &row.close_date,
            &row.source,
        ];
        for (col, value) in cells.iter().enumerate() {
            sheet
                .write_string(r, col as u16, (*value).as_str())
                .map_err(|e| e.to_string())?;
        }
    }
    if !rows.is_empty() {
        sheet
            .autofilter(0, 0, rows.len() as u32, (headers.len() - 1) as u16)
            .map_err(|e| e.to_string())?;
    }
    sheet.set_freeze_panes(1, 0).map_err(|e| e.to_string())?;
    atomic_write(path, |tmp| {
        workbook.save(tmp).map_err(|e| format!("保存 Excel 失败：{e}"))
    })
}

const CONTENT_TYPES: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Default Extension="xml" ContentType="application/xml"/>
<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
<Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/>
</Types>"#;

const ROOT_RELS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#;

const DOC_RELS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>"#;

const STYLES: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:docDefaults><w:rPrDefault><w:rPr><w:rFonts w:ascii="宋体" w:eastAsia="宋体" w:hAnsi="宋体"/><w:sz w:val="18"/></w:rPr></w:rPrDefault>
<w:pPrDefault><w:pPr><w:spacing w:before="0" w:after="0" w:line="240" w:lineRule="auto"/></w:pPr></w:pPrDefault></w:docDefaults>
</w:styles>"#;

/// 与 legacy_report 的 `esc` 保持同一口径：XML 1.0 不允许 0x00-0x1F 里的控制字符
/// （换页符、响铃等），Word 会判文档损坏、Excel 会报错。换行/回车/制表是合法空白，
/// 予以保留；其余控制字符直接丢弃。
fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(ch),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn paragraph(text: &str, size: u32, bold: bool, center: bool, color: Option<&str>) -> String {
    let jc = if center { r#"<w:jc w:val="center"/>"# } else { "" };
    let b = if bold { "<w:b/>" } else { "" };
    let color = color
        .map(|c| format!(r#"<w:color w:val="{c}"/>"#))
        .unwrap_or_default();
    format!(
        r#"<w:p><w:pPr>{jc}<w:spacing w:before="60" w:after="60"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="宋体" w:eastAsia="宋体" w:hAnsi="宋体"/><w:sz w:val="{size}"/>{b}{color}</w:rPr><w:t xml:space="preserve">{}</w:t></w:r></w:p>"#,
        xml_escape(text)
    )
}

fn cell(text: &str, width: u32, bold: bool) -> String {
    let shade = if bold { r#"<w:shd w:val="clear" w:color="auto" w:fill="F4F5F7"/>"# } else { "" };
    let b = if bold { "<w:b/>" } else { "" };
    format!(
        r#"<w:tc><w:tcPr><w:tcW w:w="{width}" w:type="dxa"/>{shade}<w:vAlign w:val="center"/></w:tcPr><w:p><w:pPr><w:spacing w:before="40" w:after="40"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="宋体" w:eastAsia="宋体" w:hAnsi="宋体"/><w:sz w:val="17"/>{b}</w:rPr><w:t xml:space="preserve">{}</w:t></w:r></w:p></w:tc>"#,
        xml_escape(text)
    )
}

fn build_document(title: &str, subtitle: &str, rows: &[LedgerExportRow]) -> String {
    let widths = [520u32, 1000, 700, 1300, 2200, 1000, 1200, 800, 700];
    let headers = [
        "序号", "楼栋", "月份", "系统", "问题描述", "发现日期", "备注", "维修人员", "销号日期",
    ];

    let mut body = String::new();
    body.push_str(&paragraph(title, 32, true, true, None));
    if !subtitle.is_empty() {
        body.push_str(&paragraph(subtitle, 20, false, true, Some("6B7280")));
    }
    body.push_str(&paragraph("", 18, false, false, None));

    let borders = r#"<w:tblBorders><w:top w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/><w:left w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/><w:bottom w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/><w:right w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/><w:insideH w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/><w:insideV w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/></w:tblBorders>"#;
    body.push_str(&format!(
        r#"<w:tbl><w:tblPr><w:tblW w:w="0" w:type="auto"/>{borders}<w:tblLayout w:type="fixed"/></w:tblPr><w:tblGrid>"#
    ));
    for w in widths {
        body.push_str(&format!(r#"<w:gridCol w:w="{w}"/>"#));
    }
    body.push_str("</w:tblGrid>");

    body.push_str(r#"<w:tr><w:trPr><w:tblHeader/></w:trPr>"#);
    for (i, h) in headers.iter().enumerate() {
        body.push_str(&cell(h, widths[i], true));
    }
    body.push_str("</w:tr>");

    for (index, row) in rows.iter().enumerate() {
        body.push_str("<w:tr>");
        let cells = [
            (index + 1).to_string(),
            row.building.clone(),
            row.month.clone(),
            row.system.clone(),
            row.desc.clone(),
            row.found_date.clone(),
            row.remark.clone(),
            row.repairer.clone(),
            row.close_date.clone(),
        ];
        for (i, value) in cells.iter().enumerate() {
            body.push_str(&cell(value, widths[i], false));
        }
        body.push_str("</w:tr>");
    }
    body.push_str("</w:tbl>");
    body.push_str(&paragraph("", 18, false, false, None));
    body.push_str(r#"<w:sectPr><w:pgSz w:w="11906" w:h="16838"/><w:pgMar w:top="1134" w:right="1134" w:bottom="1134" w:left="1134" w:header="720" w:footer="720" w:gutter="0"/></w:sectPr>"#);

    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{body}</w:body></w:document>"#
    )
}

/// 写出隐患台账 Word（.docx）：A4 纵向表、表头重复、宋体。
///
/// 这是新版 9 列全量台账，旧版没有对应文档；旧版那份 12 列「校园安全隐患排查整改台账」
/// 是横版，已由 `write_tenant_ledger_docx` 原样复刻。本文件保持纵向，不套用横版。
pub fn write_ledger_docx(
    path: &Path,
    title: &str,
    subtitle: &str,
    rows: &[LedgerExportRow],
) -> Result<(), String> {
    atomic_write(path, |tmp| {
        let file = std::fs::File::create(tmp).map_err(|e| format!("创建 Word 失败：{e}"))?;
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .last_modified_time(zip::DateTime::default());
        let mut add = |name: &str, data: &str| -> Result<(), String> {
            zip.start_file(name, options)
                .map_err(|e| format!("写入条目失败：{e}"))?;
            zip.write_all(data.as_bytes())
                .map_err(|e| format!("写入条目失败：{e}"))
        };
        add("[Content_Types].xml", CONTENT_TYPES)?;
        add("_rels/.rels", ROOT_RELS)?;
        add("word/_rels/document.xml.rels", DOC_RELS)?;
        add("word/styles.xml", STYLES)?;
        add("word/document.xml", &build_document(title, subtitle, rows))?;
        zip.finish().map_err(|e| format!("完成 Word 失败：{e}"))?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_rows() -> Vec<LedgerExportRow> {
        vec![
            LedgerExportRow {
                building: "1#公寓".into(),
                month: "2026-12".into(),
                system: "消火栓系统".into(),
                desc: "栓门被遮挡 & 水带缺失".into(),
                found_date: "2026-12-15".into(),
                remark: "已整改".into(),
                repairer: "张三".into(),
                close_date: "2026-12-16".into(),
                source: "楼栋实测".into(),
            },
            LedgerExportRow {
                building: "图书馆".into(),
                month: "2026-11".into(),
                system: "火灾自动报警系统".into(),
                desc: "2# 探测器离线".into(),
                found_date: "2026-11-20".into(),
                remark: String::new(),
                repairer: String::new(),
                close_date: String::new(),
                source: "承租单位".into(),
            },
        ]
    }

    fn tmp_dir() -> std::path::PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join("docs-golden");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn ledger_xlsx_is_byte_stable() {
        let dir = tmp_dir();
        let a = dir.join(format!("ledger-a-{}.xlsx", std::process::id()));
        let b = dir.join(format!("ledger-b-{}.xlsx", std::process::id()));
        write_ledger_xlsx(&a, &sample_rows()).unwrap();
        write_ledger_xlsx(&b, &sample_rows()).unwrap();
        let ab = std::fs::read(&a).unwrap();
        let bb = std::fs::read(&b).unwrap();
        assert!(ab.len() > 1000, "xlsx 太小：{}", ab.len());
        assert_eq!(ab, bb, "同数据同模板的 xlsx 必须逐字节一致");
        let _ = std::fs::remove_file(&a);
        let _ = std::fs::remove_file(&b);
    }

    #[test]
    fn ledger_docx_is_byte_stable() {
        let dir = tmp_dir();
        let a = dir.join(format!("ledger-a-{}.docx", std::process::id()));
        let b = dir.join(format!("ledger-b-{}.docx", std::process::id()));
        write_ledger_docx(&a, "隐患台账", "2026-12-15", &sample_rows()).unwrap();
        write_ledger_docx(&b, "隐患台账", "2026-12-15", &sample_rows()).unwrap();
        let ab = std::fs::read(&a).unwrap();
        let bb = std::fs::read(&b).unwrap();
        assert_eq!(ab, bb, "同数据同模板的 docx 必须逐字节一致");
        {
            let file = std::fs::File::open(&a).unwrap();
            let mut archive = zip::ZipArchive::new(file).unwrap();
            let mut doc = String::new();
            use std::io::Read;
            archive
                .by_name("word/document.xml")
                .unwrap()
                .read_to_string(&mut doc)
                .unwrap();
            assert!(doc.contains("隐患台账"));
            assert!(doc.contains("栓门被遮挡 &amp; 水带缺失"));
        }
        let _ = std::fs::remove_file(&a);
        let _ = std::fs::remove_file(&b);
    }


    #[test]
    fn xml_escape_drops_illegal_control_chars() {
        let escaped = xml_escape("a\u{000c}b\u{0001}c\n\r\t<&>\"'");
        assert!(!escaped.contains('\u{000c}'), "换页符必须丢弃");
        assert!(!escaped.contains('\u{0001}'), "控制字符必须丢弃");
        assert!(escaped.contains('\n'), "换行是合法空白，要保留");
        assert!(escaped.contains('\r'));
        assert!(escaped.contains('\t'));
        assert!(escaped.contains("&lt;&amp;&gt;&quot;&apos;"));
    }

    #[test]
    fn atomic_write_replaces_existing_file_without_delete_window() {
        let dir = tmp_dir();
        let path = dir.join(format!("replace-{}.bin", std::process::id()));
        atomic_write(&path, |p| std::fs::write(p, b"old").map_err(|e| e.to_string())).unwrap();
        atomic_write(&path, |p| std::fs::write(p, b"new").map_err(|e| e.to_string())).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new", "直接 rename 覆盖旧文件");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn atomic_write_cleans_tmp_on_success() {
        let dir = tmp_dir();
        let path = dir.join(format!("atomic-{}.bin", std::process::id()));
        atomic_write(&path, |tmp| {
            std::fs::write(tmp, b"hello").map_err(|e| e.to_string())
        })
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");
        let tmp = path.with_extension("bin.tmp");
        assert!(!tmp.exists(), "成功后不应残留 .tmp");
        let _ = std::fs::remove_file(&path);
    }
}

// ==================== 旧版业务导出模板（实测记录 / 承租月检查 / 台账） ====================

/// 台账导出（旧版 6 列模板）：发现日期、楼宇名称、问题描述、销号日期、整改人、备注。
#[derive(Clone, Debug, Default)]
pub struct Ledger6Row {
    pub found_date: String,
    pub building: String,
    pub desc: String,
    pub close_date: String,
    pub repairer: String,
    pub remark: String,
}

pub fn write_ledger_xlsx_6col(path: &Path, rows: &[Ledger6Row]) -> Result<(), String> {
    let mut workbook = Workbook::new();
    let created = ExcelDateTime::from_ymd(2026, 1, 1)
        .map_err(|e| e.to_string())?
        .and_hms(0, 0, 0)
        .map_err(|e| e.to_string())?;
    let properties = DocProperties::new()
        .set_title("隐患台账")
        .set_author("联齐消防工作台")
        .set_company("联齐消防")
        .set_creation_datetime(&created);
    workbook.set_properties(&properties);
    let mut sheet = workbook.add_worksheet();
    sheet.set_name("隐患台账").map_err(|e| e.to_string())?;
    let header = Format::new()
        .set_bold()
        .set_background_color(Color::RGB(0xD9E2F3))
        .set_border(rust_xlsxwriter::FormatBorder::Thin)
        .set_border_color(Color::RGB(0xE6E8EC));
    let date_fmt = Format::new().set_num_format("yyyy-mm-dd");
    let wrap_fmt = Format::new().set_text_wrap();
    let headers = ["发现日期", "楼宇名称", "问题描述", "销号日期", "整改人", "备注"];
    let widths = [12.0, 16.0, 52.0, 12.0, 16.0, 26.0];
    for (col, title) in headers.iter().enumerate() {
        let col = col as u16;
        sheet
            .write_string_with_format(0, col, *title, &header)
            .map_err(|e| e.to_string())?;
        sheet.set_column_width(col, widths[col as usize]).map_err(|e| e.to_string())?;
    }
    let write_date = |sheet: &mut rust_xlsxwriter::Worksheet, r: u32, col: u16, v: &str| -> Result<(), String> {
        let v = v.trim();
        let p: Vec<&str> = v.split('-').collect();
        if p.len() == 3 {
            if let (Ok(y), Ok(m), Ok(d)) = (p[0].parse::<u16>(), p[1].parse::<u8>(), p[2].parse::<u8>()) {
                if let Ok(dt) = ExcelDateTime::from_ymd(y, m, d) {
                    sheet.write_datetime_with_format(r, col, &dt, &date_fmt).map_err(|e| e.to_string())?;
                    return Ok(());
                }
            }
        }
        sheet.write_string_with_format(r, col, v, &date_fmt).map_err(|e| e.to_string())?;
        Ok(())
    };
    for (index, row) in rows.iter().enumerate() {
        let r = (index + 1) as u32;
        // 发现日期(0) 与 销号日期(3) 写成 Excel 日期类型（与旧版一致）
        write_date(&mut sheet, r, 0, &row.found_date)?;
        sheet.write_string(r, 1, &row.building).map_err(|e| e.to_string())?;
        sheet.write_string_with_format(r, 2, &row.desc, &wrap_fmt).map_err(|e| e.to_string())?;
        write_date(&mut sheet, r, 3, &row.close_date)?;
        sheet.write_string(r, 4, &row.repairer).map_err(|e| e.to_string())?;
        sheet.write_string_with_format(r, 5, &row.remark, &wrap_fmt).map_err(|e| e.to_string())?;
    }
    if !rows.is_empty() {
        sheet
            .autofilter(0, 0, rows.len() as u32, (headers.len() - 1) as u16)
            .map_err(|e| e.to_string())?;
    }
    sheet.set_freeze_panes(1, 0).map_err(|e| e.to_string())?;
    atomic_write(path, |tmp| workbook.save(tmp).map_err(|e| format!("保存 Excel 失败：{e}")))
}

/// 承租单位隐患台账（旧版 12 列，横版 A4）。
#[derive(Clone, Debug, Default)]
pub struct TenantLedgerRow {
    pub seq: usize,
    /// 所属承租单位（第二页按此分组连排、配照片）。
    pub tenant: String,
    pub dept: String,
    pub date: String,
    pub item: String,
    pub hazard: String,
    pub level: String,
    pub measure: String,
    pub deadline: String,
    pub owner: String,
    pub result: String,
    pub close_date: String,
    pub remark: String,
}

pub fn write_tenant_ledger_xlsx(path: &Path, rows: &[TenantLedgerRow]) -> Result<(), String> {
    let mut skip = |_: &str, _: usize, _: usize| {};
    write_tenant_ledger_xlsx_impl(path, rows, &[], &mut skip)
}

/// 承租台账 Excel（含 Sheet2「隐患内容与现场照片」：单位连排隐患 + 照片每行 3 张）。
pub fn write_tenant_ledger_xlsx_with_photos(
    path: &Path,
    rows: &[TenantLedgerRow],
    photo_groups: &[TenantPhotoGroup],
) -> Result<(), String> {
    let mut skip = |_: &str, _: usize, _: usize| {};
    write_tenant_ledger_xlsx_with_progress(path, rows, photo_groups, &mut skip)
}

/// 与 `write_tenant_ledger_xlsx_with_photos` 相同，但回报进度（逐家处理照片）。
pub fn write_tenant_ledger_xlsx_with_progress(
    path: &Path,
    rows: &[TenantLedgerRow],
    photo_groups: &[TenantPhotoGroup],
    progress: DocProgress<'_>,
) -> Result<(), String> {
    write_tenant_ledger_xlsx_impl(path, rows, photo_groups, progress)
}

fn write_tenant_ledger_xlsx_impl(
    path: &Path,
    rows: &[TenantLedgerRow],
    photo_groups: &[TenantPhotoGroup],
    progress: DocProgress<'_>,
) -> Result<(), String> {
    progress("正在生成台账工作表", 0, photo_groups.len());
    let mut workbook = Workbook::new();
    let created = ExcelDateTime::from_ymd(2026, 1, 1)
        .map_err(|e| e.to_string())?
        .and_hms(0, 0, 0)
        .map_err(|e| e.to_string())?;
    let properties = DocProperties::new()
        .set_title("承租单位隐患台账")
        .set_author("联齐消防工作台")
        .set_company("联齐消防")
        .set_creation_datetime(&created);
    workbook.set_properties(&properties);
    let sheet = workbook.add_worksheet();
    sheet.set_name("隐患排查整改台账").map_err(|e| e.to_string())?;
    sheet.set_landscape();
    sheet.set_paper_size(9);
    let header = Format::new()
        .set_bold()
        .set_align(rust_xlsxwriter::FormatAlign::Center)
        .set_border(rust_xlsxwriter::FormatBorder::Thin)
        .set_border_color(Color::RGB(0xD0D4DA));
    let body = Format::new()
        .set_align(rust_xlsxwriter::FormatAlign::Center)
        .set_border(rust_xlsxwriter::FormatBorder::Thin)
        .set_border_color(Color::RGB(0xD0D4DA));
    let headers = [
        "序号", "部门/院系", "排查时间", "排查项目", "存在的安全隐患", "隐患等级",
        "整改措施", "整改时限", "责任人", "整改处理结果", "销号时间", "备注",
    ];
    let widths = [6.0, 16.0, 12.0, 16.0, 46.0, 8.0, 46.0, 10.0, 10.0, 18.0, 12.0, 18.0];
    for (col, title) in headers.iter().enumerate() {
        let col = col as u16;
        sheet
            .write_string_with_format(0, col, *title, &header)
            .map_err(|e| e.to_string())?;
        sheet.set_column_width(col, widths[col as usize]).map_err(|e| e.to_string())?;
    }
    for (index, row) in rows.iter().enumerate() {
        let r = (index + 1) as u32;
        let cells = [
            row.seq.to_string(),
            row.dept.clone(),
            row.date.clone(),
            row.item.clone(),
            row.hazard.clone(),
            row.level.clone(),
            row.measure.clone(),
            row.deadline.clone(),
            row.owner.clone(),
            row.result.clone(),
            row.close_date.clone(),
            row.remark.clone(),
        ];
        for (col, value) in cells.iter().enumerate() {
            sheet
                .write_string_with_format(r, col as u16, value.as_str(), &body)
                .map_err(|e| e.to_string())?;
        }
    }

    // ---- Sheet2：隐患内容与现场照片（单位连排隐患 + 照片每行 3 张）----
    if !photo_groups.is_empty() {
        use std::collections::BTreeMap;
        let mut thumbs: BTreeMap<String, Vec<(Vec<u8>, u32, u32)>> = BTreeMap::new();
        let per_group: Vec<usize> = photo_groups
            .iter()
            .map(|g| {
                std::fs::read_dir(&g.dir)
                    .map(|entries| {
                        entries
                            .flatten()
                            .filter(|e| {
                                let p = e.path();
                                p.is_file()
                                    && p.extension()
                                        .map(|x| {
                                            matches!(
                                                x.to_string_lossy().to_ascii_lowercase().as_str(),
                                                "jpg" | "jpeg" | "png" | "bmp"
                                            )
                                        })
                                        .unwrap_or(false)
                            })
                            .count()
                    })
                    .unwrap_or(0)
            })
            .collect();
        let total_photos: usize = per_group.iter().sum();
        let total = photo_groups.len();
        let mut done_photos = 0usize;
        for (gi, g) in photo_groups.iter().enumerate() {
            let list: Vec<(Vec<u8>, u32, u32)> =
                collect_ledger_thumbs_with_progress(&g.dir, done_photos, total_photos, progress)
                    .into_iter()
                    .map(|(_, data, w, h)| (data, w, h))
                    .collect();
            done_photos += per_group.get(gi).copied().unwrap_or(0);
            if !list.is_empty() {
                thumbs.entry(g.tenant.clone()).or_default().extend(list);
            }
        }
        progress("正在写入台账工作表", total, total);
        let has_content = !thumbs.is_empty() || rows.iter().any(|r| !r.tenant.is_empty());
        if has_content {
            let s2 = workbook.add_worksheet();
            s2.set_name("隐患内容与现场照片").map_err(|e| e.to_string())?;
            let h2 = Format::new().set_bold().set_align(rust_xlsxwriter::FormatAlign::Center)
                .set_border(rust_xlsxwriter::FormatBorder::Thin);
            let c2 = Format::new().set_align(rust_xlsxwriter::FormatAlign::Left)
                .set_text_wrap().set_border(rust_xlsxwriter::FormatBorder::Thin);
            s2.write_string_with_format(0, 0, "部门/院系", &h2).map_err(|e| e.to_string())?;
            s2.write_string_with_format(0, 1, "存在的安全隐患", &h2).map_err(|e| e.to_string())?;
            s2.merge_range(0, 2, 0, 4, "现场照片", &h2).map_err(|e| e.to_string())?;
            s2.set_column_width(0, 18.0).map_err(|e| e.to_string())?;
            s2.set_column_width(1, 52.0).map_err(|e| e.to_string())?;
            for col in 2..5 { s2.set_column_width(col, 24.0).map_err(|e| e.to_string())?; }

            // 按单位连排隐患
            let mut order: Vec<String> = Vec::new();
            let mut by_tenant: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for row in rows {
                if row.tenant.is_empty() { continue; }
                let e = by_tenant.entry(row.tenant.clone()).or_default();
                if e.is_empty() { order.push(row.tenant.clone()); }
                e.push(row.hazard.clone());
            }
            let mut r = 1u32;
            for tenant in &order {
                let hazards = &by_tenant[tenant];
                let photos = thumbs.get(tenant);
                // 单位名 + 每条隐患连排，用 ｜ 分隔（放在合并的隐患单元格里）
                let text = format!("{}： {}", tenant, hazards.iter().enumerate()
                    .map(|(i, h)| format!("{}.{}", i + 1, h)).collect::<Vec<_>>().join(" ｜ "));
                s2.write_string_with_format(r, 0, tenant, &c2).map_err(|e| e.to_string())?;
                s2.write_string_with_format(r, 1, &text, &c2).map_err(|e| e.to_string())?;
                let row_span = match photos {
                    Some(p) => ((p.len() as u32).div_ceil(3)).max(1) * 2 + 1,
                    None => 1,
                };
                if let Some(p) = photos {
                    let mut i = 0usize;
                    let mut pr = r;
                    while i < p.len() {
                        let chunk = &p[i..(i + 3).min(p.len())];
                        for (k, (bytes, _, _)) in chunk.iter().enumerate() {
                            let img = rust_xlsxwriter::Image::new_from_buffer(bytes)
                                .map_err(|e| e.to_string())?
                                .set_scale_width(150.0 / 96.0 * 0.75)
                                .set_scale_height(200.0 / 96.0 * 0.75);
                            s2.insert_image(pr, 2 + k as u16, &img).map_err(|e| e.to_string())?;
                        }
                        i += 3;
                        pr += 2;
                    }
                }
                r += row_span;
            }
        }
    }

    atomic_write(path, |tmp| workbook.save(tmp).map_err(|e| format!("保存 Excel 失败：{e}")))
}

fn cell_size(text: &str, width: u32, bold: bool, size: u32) -> String {
    let b = if bold { "<w:b/>" } else { "" };
    format!(
        r#"<w:tc><w:tcPr><w:tcW w:w="{width}" w:type="dxa"/><w:vAlign w:val="center"/></w:tcPr><w:p><w:pPr><w:jc w:val="center"/><w:spacing w:before="40" w:after="40"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="仿宋" w:eastAsia="仿宋" w:hAnsi="仿宋"/><w:sz w:val="{size}"/>{b}</w:rPr><w:t xml:space="preserve">{}</w:t></w:r></w:p></w:tc>"#,
        xml_escape(text)
    )
}

fn build_tenant_ledger_document_full(
    title: &str,
    subtitle: &str,
    rows: &[TenantLedgerRow],
    thumbs: &std::collections::BTreeMap<String, Vec<(String, Vec<u8>, u32, u32)>>,
) -> (String, Vec<(String, Vec<u8>)>) {
    use std::collections::BTreeMap;
    // 字号对齐旧版：标题三号(32)、副标题小四(24)、表体五号(21)、表头五号(21)。
    let header_font = 21u32;
    let body_font = 21u32;
    let mut body = String::new();
    let mut media: Vec<(String, Vec<u8>)> = Vec::new();
    body.push_str(&paragraph(title, 32, true, true, None));
    if !subtitle.is_empty() {
        body.push_str(&paragraph(subtitle, 24, false, true, None));
    }
    body.push_str(&paragraph("", 21, false, false, None));
    let borders = r#"<w:tblBorders><w:top w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/><w:left w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/><w:bottom w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/><w:right w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/><w:insideH w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/><w:insideV w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/></w:tblBorders>"#;
    let widths = [340u32, 800, 600, 800, 2300, 400, 2300, 500, 500, 900, 600, 900];
    body.push_str(r#"<w:tbl><w:tblPr><w:tblW w:w="0" w:type="auto"/>"#);
    body.push_str(borders);
    body.push_str(r#"<w:tblLayout w:type="fixed"/></w:tblPr><w:tblGrid>"#);
    for w in widths { body.push_str(&format!(r#"<w:gridCol w:w="{w}"/>"#)); }
    body.push_str("</w:tblGrid>");
    body.push_str(r#"<w:tr><w:trPr><w:tblHeader/></w:trPr>"#);
    let headers = [
        "序号", "部门/院系", "排查时间", "排查项目", "存在的安全隐患", "隐患等级",
        "整改措施", "整改时限", "责任人", "整改处理结果", "销号时间", "备注",
    ];
    for (i, h) in headers.iter().enumerate() { body.push_str(&cell_size(h, widths[i], true, header_font)); }
    body.push_str("</w:tr>");
    for row in rows {
        body.push_str("<w:tr>");
        let cells = [
            row.seq.to_string(), row.dept.clone(), row.date.clone(), row.item.clone(),
            row.hazard.clone(), row.level.clone(), row.measure.clone(), row.deadline.clone(),
            row.owner.clone(), row.result.clone(), row.close_date.clone(), row.remark.clone(),
        ];
        for (i, value) in cells.iter().enumerate() { body.push_str(&cell_size(value, widths[i], false, body_font)); }
        body.push_str("</w:tr>");
    }
    body.push_str("</w:tbl>");
    body.push_str(&paragraph("", 18, false, false, None));

    // ---- 第二页：按单位连排隐患 + 照片（每行 3 张）----
    body.push_str(r#"<w:p><w:r><w:br w:type="page"/></w:r></w:p>"#);
    body.push_str(&paragraph(title, 32, true, true, None));
    // 先按单位聚合成有序分组（首次出现顺序），与 Excel 侧同口径：
    // 调用方不保证按单位排序，若按相邻行切段会把同一单位拆成多段、照片重复输出。
    let mut order: Vec<String> = Vec::new();
    let mut by_tenant: BTreeMap<String, Vec<&TenantLedgerRow>> = BTreeMap::new();
    for row in rows {
        if row.tenant.is_empty() { continue; }
        let e = by_tenant.entry(row.tenant.clone()).or_default();
        if e.is_empty() { order.push(row.tenant.clone()); }
        e.push(row);
    }
    for (gi, tenant) in order.iter().enumerate() {
        let group = &by_tenant[tenant];
        if gi > 0 { body.push_str(&paragraph("", 6, false, false, None)); }
        // 单位行：名称： 1.隐患 ｜ 2.隐患 …
        let mut line = format!("{}： ", tenant);
        for (k, row) in group.iter().enumerate() {
            if k > 0 { line.push_str(" ｜ "); }
            line.push_str(&format!("{}. {}", row.seq, row.hazard));
        }
        body.push_str(&paragraph_indent(&line, 24, 4 * 240));
        if let Some(list) = thumbs.get(tenant) {
            body.push_str(&ledger_photo_table(list, &mut media));
        }
    }
    // 被忽略的单位（有照片但无隐患行）也补上？旧版只列有隐患的，跳过。

    let sect = r#"<w:sectPr><w:pgSz w:w="16838" w:h="11906" w:orient="landscape"/><w:pgMar w:top="1134" w:right="1134" w:bottom="1134" w:left="1134" w:header="720" w:footer="720" w:gutter="0"/></w:sectPr>"#;
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><w:body>{body}{sect}</w:body></w:document>"#
    );
    (xml, media)
}

/// 带左缩进的段落（单位行空 4 格用）。
fn paragraph_indent(text: &str, size: u32, indent: u32) -> String {
    format!(
        r#"<w:p><w:pPr><w:spacing w:before="0" w:after="120" w:line="240" w:lineRule="auto"/><w:ind w:left="{indent}"/><w:jc w:val="left"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="宋体" w:eastAsia="宋体" w:hAnsi="宋体"/><w:sz w:val="{size}"/></w:rPr><w:t xml:space="preserve">{}</w:t></w:r></w:p>"#,
        xml_escape(text)
    )
}

/// 照片表：无边框，每行 3 张，末行 2 张并排靠左。
fn ledger_photo_table(list: &[(String, Vec<u8>, u32, u32)], media: &mut Vec<(String, Vec<u8>)>) -> String {
    const PER_ROW: usize = 3;
    const CONTENT_W: u32 = 14570; // 横版 A4 内容宽度（twips，约）
    let mut out = String::new();
    out.push_str(r#"<w:tbl><w:tblPr><w:tblW w:w="14570" w:type="dxa"/><w:jc w:val="center"/><w:tblInd w:w="0" w:type="dxa"/><w:tblBorders>"#);
    for side in ["top","left","bottom","right","insideH","insideV"] {
        out.push_str(&format!(r#"<w:{side} w:val="nil"/>"#));
    }
    out.push_str(r#"</w:tblBorders><w:tblLayout w:type="fixed"/></w:tblPr><w:tblGrid>"#);
    let base = CONTENT_W / PER_ROW as u32;
    for _ in 0..PER_ROW { out.push_str(&format!(r#"<w:gridCol w:w="{base}"/>"#)); }
    out.push_str("</w:tblGrid>");
    for chunk in list.chunks(PER_ROW) {
        out.push_str("<w:tr>");
        for (_, bytes, iw, ih) in chunk {
            let rid = media.len() + 1;
            media.push((format!("limage{rid}.jpeg"), bytes.clone()));
            // 最大 2380000 EMU（约 6.2cm），等比。
            let cap = 2_380_000f64;
            let (cw, ch) = (*iw as f64 * 9525.0, *ih as f64 * 9525.0);
            let s = (cap / cw).min(cap / ch).min(1.0);
            let (ex, ey) = ((cw * s) as u64, (ch * s) as u64);
            out.push_str(&format!(
                r#"<w:tc><w:tcPr><w:tcW w:w="{base}" w:type="dxa"/><w:tcMar><w:top w:w="0" w:type="dxa"/><w:left w:w="60" w:type="dxa"/><w:bottom w:w="0" w:type="dxa"/><w:right w:w="60" w:type="dxa"/></w:tcMar><w:vAlign w:val="center"/></w:tcPr><w:p><w:pPr><w:spacing w:before="60" w:after="60"/><w:jc w:val="center"/></w:pPr><w:r><w:drawing><wp:inline distT="0" distB="0" distL="0" distR="0"><wp:extent cx="{ex}" cy="{ey}"/><wp:docPr id="{rid}" name="Picture {rid}"/><a:graphic xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:pic xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:nvPicPr><pic:cNvPr id="{rid}" name="limage{rid}.jpeg"/><pic:cNvPicPr/></pic:nvPicPr><pic:blipFill><a:blip r:embed="rIdPic{rid}"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill><pic:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="{ex}" cy="{ey}"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></pic:spPr></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p></w:tc>"#
            ));
        }
        // 补满空格保持网格完整
        for _ in chunk.len()..PER_ROW {
            out.push_str(&format!(r#"<w:tc><w:tcPr><w:tcW w:w="{base}" w:type="dxa"/></w:tcPr><w:p/></w:tc>"#));
        }
        out.push_str("</w:tr>");
    }
    out.push_str("</w:tbl>");
    out
}

fn build_tenant_ledger_document(title: &str, subtitle: &str, rows: &[TenantLedgerRow]) -> String {
    let header_font = 20u32;
    let body_font = 18u32;
    let mut body = String::new();
    body.push_str(&paragraph(title, 36, true, true, None));
    if !subtitle.is_empty() {
        body.push_str(&paragraph(subtitle, 20, false, true, Some("6B7280")));
    }
    body.push_str(&paragraph("", 18, false, false, None));
    let borders = r#"<w:tblBorders><w:top w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/><w:left w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/><w:bottom w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/><w:right w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/><w:insideH w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/><w:insideV w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/></w:tblBorders>"#;
    let widths = [340u32, 800, 600, 800, 2300, 400, 2300, 500, 500, 900, 600, 900];
    body.push_str(&format!(
        r#"<w:tbl><w:tblPr><w:tblW w:w="0" w:type="auto"/>{borders}<w:tblLayout w:type="fixed"/></w:tblPr><w:tblGrid>"#
    ));
    for w in widths {
        body.push_str(&format!(r#"<w:gridCol w:w="{w}"/>"#));
    }
    body.push_str("</w:tblGrid>");
    body.push_str(r#"<w:tr><w:trPr><w:tblHeader/></w:trPr>"#);
    let headers = [
        "序号", "部门/院系", "排查时间", "排查项目", "存在的安全隐患", "隐患等级",
        "整改措施", "整改时限", "责任人", "整改处理结果", "销号时间", "备注",
    ];
    for (i, h) in headers.iter().enumerate() {
        body.push_str(&cell_size(h, widths[i], true, header_font));
    }
    body.push_str("</w:tr>");
    for row in rows {
        body.push_str("<w:tr>");
        let cells = [
            row.seq.to_string(),
            row.dept.clone(),
            row.date.clone(),
            row.item.clone(),
            row.hazard.clone(),
            row.level.clone(),
            row.measure.clone(),
            row.deadline.clone(),
            row.owner.clone(),
            row.result.clone(),
            row.close_date.clone(),
            row.remark.clone(),
        ];
        for (i, value) in cells.iter().enumerate() {
            body.push_str(&cell_size(value, widths[i], false, body_font));
        }
        body.push_str("</w:tr>");
    }
    body.push_str("</w:tbl>");
    body.push_str(&paragraph("", 18, false, false, None));
    body.push_str(r#"<w:sectPr><w:pgSz w:w="16838" w:h="11906" w:orient="landscape"/><w:pgMar w:top="1134" w:right="1134" w:bottom="1134" w:left="1134" w:header="720" w:footer="720" w:gutter="0"/></w:sectPr>"#);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{body}</w:body></w:document>"#
    )
}

/// 一个承租单位的现场照片目录（第二页连排 + 照片表用）。
#[derive(Clone, Debug)]
pub struct TenantPhotoGroup {
    pub tenant: String,
    pub dir: std::path::PathBuf,
}

/// 导出进度回调：(阶段说明, 已处理数, 总数)。照片解码/缩放/编码是主要耗时点。
pub type DocProgress<'a> = &'a mut dyn FnMut(&str, usize, usize);

/// 承租台账 Word（含第二页：按单位连排隐患 + 照片每行 3 张）。
pub fn write_tenant_ledger_docx_with_photos(
    path: &Path,
    title: &str,
    subtitle: &str,
    rows: &[TenantLedgerRow],
    photo_groups: &[TenantPhotoGroup],
) -> Result<(), String> {
    let mut skip = |_: &str, _: usize, _: usize| {};
    write_tenant_ledger_docx_with_progress(path, title, subtitle, rows, photo_groups, &mut skip)
}

/// 与 `write_tenant_ledger_docx_with_photos` 相同，但回报进度（逐家处理照片）。
pub fn write_tenant_ledger_docx_with_progress(
    path: &Path,
    title: &str,
    subtitle: &str,
    rows: &[TenantLedgerRow],
    photo_groups: &[TenantPhotoGroup],
    progress: DocProgress<'_>,
) -> Result<(), String> {
    // 先把各单位的照片缩略成 JPEG（竖版），供内嵌。
    use std::collections::BTreeMap;
    let mut thumbs: BTreeMap<String, Vec<(String, Vec<u8>, u32, u32)>> = BTreeMap::new();
    // 先数清总照片数，进度才有真实分母（按"第几张照片"推进比按"第几家"细得多）。
    let per_group: Vec<usize> = photo_groups
        .iter()
        .map(|g| {
            std::fs::read_dir(&g.dir)
                .map(|entries| {
                    entries
                        .flatten()
                        .filter(|e| {
                            let p = e.path();
                            p.is_file()
                                && p.extension()
                                    .map(|x| {
                                        matches!(
                                            x.to_string_lossy().to_ascii_lowercase().as_str(),
                                            "jpg" | "jpeg" | "png" | "bmp"
                                        )
                                    })
                                    .unwrap_or(false)
                        })
                        .count()
                })
                .unwrap_or(0)
        })
        .collect();
    let total_photos: usize = per_group.iter().sum();
    let total = photo_groups.len();
    let mut done_photos = 0usize;
    for (gi, g) in photo_groups.iter().enumerate() {
        let mut list = Vec::new();
        for (name, data, w, h) in
            collect_ledger_thumbs_with_progress(&g.dir, done_photos, total_photos, progress)
        {
            list.push((name, data, w, h));
        }
        done_photos += per_group.get(gi).copied().unwrap_or(0);
        if !list.is_empty() {
            thumbs.entry(g.tenant.clone()).or_default().extend(list);
        }
    }
    progress("正在生成台账文档", total, total);
    let (document_xml, media) = build_tenant_ledger_document_full(title, subtitle, rows, &thumbs);
    let content_types = content_types_with_jpeg();
    let doc_rels = doc_rels_with_images(media.len());
    atomic_write(path, |tmp| {
        let file = std::fs::File::create(tmp).map_err(|e| format!("创建 Word 失败：{e}"))?;
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .last_modified_time(zip::DateTime::default());
        let stored = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .last_modified_time(zip::DateTime::default());
        {
            let mut add = |name: &str, data: &str| -> Result<(), String> {
                zip.start_file(name, options).map_err(|e| format!("写入条目失败：{e}"))?;
                zip.write_all(data.as_bytes()).map_err(|e| format!("写入条目失败：{e}"))
            };
            add("[Content_Types].xml", &content_types)?;
            add("_rels/.rels", ROOT_RELS)?;
            add("word/_rels/document.xml.rels", &doc_rels)?;
            add("word/styles.xml", STYLES)?;
            add("word/document.xml", &document_xml)?;
        }
        for (i, (_, bytes)) in media.iter().enumerate() {
            zip.start_file(format!("word/media/limage{}.jpeg", i + 1), stored)
                .map_err(|e| format!("写入图片失败：{e}"))?;
            zip.write_all(bytes).map_err(|e| format!("写入图片失败：{e}"))?;
        }
        zip.finish().map_err(|e| format!("完成 Word 失败：{e}"))?;
        Ok(())
    })
}

/// 收集台账照片缩略图：按文件名自然序，转竖版 JPEG，最大边 2400 等比。
fn collect_ledger_thumbs(dir: &Path) -> Vec<(String, Vec<u8>, u32, u32)> {
    let mut skip = |_: &str, _: usize, _: usize| {};
    collect_ledger_thumbs_with_progress(dir, 0, 1, &mut skip)
}

/// 收集并压缩台账照片，逐张回报进度。
/// `base`/`total` 用于把多家的进度拼成全局进度（photo i of N overall）。
fn collect_ledger_thumbs_with_progress(
    dir: &Path,
    done_base: usize,
    total_all: usize,
    progress: DocProgress<'_>,
) -> Vec<(String, Vec<u8>, u32, u32)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else { return out };
    let mut names: Vec<String> = entries.flatten().filter_map(|e| {
        let p = e.path();
        if !p.is_file() { return None; }
        let ext = p.extension()?.to_string_lossy().to_ascii_lowercase();
        if !matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "bmp") { return None; }
        Some(p.file_name()?.to_string_lossy().into_owned())
    }).collect();
    names.sort_by(|a, b| natural_cmp(a, b));
    let here = names.len();
    for (i, name) in names.iter().enumerate() {
        // 每张照片都报：一家几十张照片时，进度才会持续往前走而不是一跳一大格。
        if total_all > 1 {
            progress(
                &format!("正在压缩照片（{} / {}）：{}", done_base + i + 1, total_all, name),
                done_base + i + 1,
                total_all,
            );
        }
        let src = dir.join(name);
        let Ok(mut img) = image::open(&src) else { continue };
        // 竖版：横图向左旋转 90°（对齐旧版 portrait），不裁剪
        if img.width() > img.height() { img = img.rotate270(); }
        let (w, h) = (img.width(), img.height());
        let scale = (2380f64 / w as f64).min(2380f64 / h as f64).min(1.0);
        let (tw, th) = (((w as f64 * scale).round().max(1.0)) as u32, ((h as f64 * scale).round().max(1.0)) as u32);
        if (tw, th) != (w, h) { img = img.resize_exact(tw, th, image::imageops::FilterType::Triangle); }
        let mut buf = std::io::Cursor::new(Vec::new());
        if img.write_to(&mut buf, image::ImageFormat::Jpeg).is_err() { continue; }
        out.push((name.clone(), buf.into_inner(), tw, th));
    }
    let _ = here;
    out
}

fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    // 简单自然序：按数字段比较，2 在 10 前。
    let seg = |s: &str| -> Vec<(u8, String)> {
        let mut v = Vec::new();
        let mut cur = String::new();
        let mut digit = false;
        for ch in s.chars() {
            let d = ch.is_ascii_digit();
            if d != digit && !cur.is_empty() { v.push((if digit { 1 } else { 0 }, std::mem::take(&mut cur))); }
            digit = d;
            cur.push(ch);
        }
        if !cur.is_empty() { v.push((if digit { 1 } else { 0 }, cur)); }
        v
    };
    let (sa, sb) = (seg(a), seg(b));
    for (x, y) in sa.iter().zip(sb.iter()) {
        let ord = match (x.0, y.0) {
            (1, 1) => x.1.trim_start_matches('0').len().cmp(&y.1.trim_start_matches('0').len())
                .then_with(|| x.1.trim_start_matches('0').cmp(y.1.trim_start_matches('0'))),
            _ => x.1.cmp(&y.1),
        };
        if ord != std::cmp::Ordering::Equal { return ord; }
    }
    sa.len().cmp(&sb.len())
}

fn content_types_with_jpeg() -> String {
    r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Default Extension="xml" ContentType="application/xml"/>
<Default Extension="jpeg" ContentType="image/jpeg"/>
<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
<Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/>
</Types>"#.to_string()
}

fn doc_rels_with_images(count: usize) -> String {
    let mut rels = String::from(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>"#);
    for i in 1..=count {
        rels.push_str(&format!(r#"<Relationship Id="rIdPic{i}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/limage{i}.jpeg"/>"#));
    }
    rels.push_str("</Relationships>");
    rels
}

pub fn write_tenant_ledger_docx(
    path: &Path,
    title: &str,
    subtitle: &str,
    rows: &[TenantLedgerRow],
) -> Result<(), String> {
    atomic_write(path, |tmp| {
        let file = std::fs::File::create(tmp).map_err(|e| format!("创建 Word 失败：{e}"))?;
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .last_modified_time(zip::DateTime::default());
        let mut add = |name: &str, data: &str| -> Result<(), String> {
            zip.start_file(name, options)
                .map_err(|e| format!("写入条目失败：{e}"))?;
            zip.write_all(data.as_bytes())
                .map_err(|e| format!("写入条目失败：{e}"))
        };
        add("[Content_Types].xml", CONTENT_TYPES)?;
        add("_rels/.rels", ROOT_RELS)?;
        add("word/_rels/document.xml.rels", DOC_RELS)?;
        add("word/styles.xml", STYLES)?;
        add("word/document.xml", &build_tenant_ledger_document(title, subtitle, rows))?;
        zip.finish().map_err(|e| format!("完成 Word 失败：{e}"))?;
        Ok(())
    })
}

/// 实测记录报告：汇总 + 每栋楼明细。
#[derive(Clone, Debug, Default)]
pub struct InspectionDocRow {
    pub building: String,
    pub date: String,
    pub extra_dates: Vec<String>,
    pub systems: Vec<String>,
    pub findings: Vec<(String, String)>,
    pub photos: usize,
    pub handling: String,
}

fn build_inspection_document(title: &str, subtitle: &str, rows: &[InspectionDocRow]) -> String {
    let mut body = String::new();
    body.push_str(&paragraph(title, 36, true, true, None));
    if !subtitle.is_empty() {
        body.push_str(&paragraph(subtitle, 20, false, true, Some("6B7280")));
    }
    body.push_str(&paragraph(
        &format!("共 {} 栋楼，{} 项异常", rows.len(), rows.iter().map(|r| r.findings.len()).sum::<usize>()),
        20,
        false,
        true,
        Some("6B7280"),
    ));
    body.push_str(&paragraph("", 18, false, false, None));
    for row in rows {
        let mut head = format!("{}　{}", row.building, row.date);
        if !row.extra_dates.is_empty() {
            head.push_str(&format!("（补测：{}）", row.extra_dates.join("、")));
        }
        body.push_str(&paragraph(&head, 24, true, false, None));
        let status = if row.findings.is_empty() {
            "系统状态：全部正常".to_string()
        } else {
            format!(
                "系统状态：{} 项异常（共 {} 个系统）",
                row.findings.len(),
                row.systems.len()
            )
        };
        body.push_str(&paragraph(&format!("{status}　现场照片：{} 张", row.photos), 18, false, false, Some("6B7280")));
        if row.findings.is_empty() {
            body.push_str(&paragraph("　无异常。", 20, false, false, None));
        } else {
            for (i, (system, desc)) in row.findings.iter().enumerate() {
                body.push_str(&paragraph(&format!("　{}. [{}] {}", i + 1, system, desc), 20, false, false, None));
            }
        }
        if !row.handling.trim().is_empty() {
            body.push_str(&paragraph(&format!("　处理情况：{}", row.handling), 18, false, false, Some("6B7280")));
        }
        body.push_str(&paragraph("", 18, false, false, None));
    }
    body.push_str(r#"<w:sectPr><w:pgSz w:w="11906" w:h="16838"/><w:pgMar w:top="1134" w:right="1134" w:bottom="1134" w:left="1134" w:header="720" w:footer="720" w:gutter="0"/></w:sectPr>"#);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{body}</w:body></w:document>"#
    )
}

pub fn write_inspection_docx(
    path: &Path,
    title: &str,
    subtitle: &str,
    rows: &[InspectionDocRow],
) -> Result<(), String> {
    atomic_write(path, |tmp| {
        let file = std::fs::File::create(tmp).map_err(|e| format!("创建 Word 失败：{e}"))?;
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .last_modified_time(zip::DateTime::default());
        let mut add = |name: &str, data: &str| -> Result<(), String> {
            zip.start_file(name, options)
                .map_err(|e| format!("写入条目失败：{e}"))?;
            zip.write_all(data.as_bytes())
                .map_err(|e| format!("写入条目失败：{e}"))
        };
        add("[Content_Types].xml", CONTENT_TYPES)?;
        add("_rels/.rels", ROOT_RELS)?;
        add("word/_rels/document.xml.rels", DOC_RELS)?;
        add("word/styles.xml", STYLES)?;
        add("word/document.xml", &build_inspection_document(title, subtitle, rows))?;
        zip.finish().map_err(|e| format!("完成 Word 失败：{e}"))?;
        Ok(())
    })
}

/// 承租单位月检查报告：逐户状态、问题与整改建议。
#[derive(Clone, Debug, Default)]
pub struct TenantReportRow {
    pub tenant: String,
    pub date: String,
    pub status: String,
    pub problems: Vec<String>,
    pub advice: String,
    pub photos: usize,
}

fn build_tenant_report_document(title: &str, subtitle: &str, rows: &[TenantReportRow]) -> String {
    let mut body = String::new();
    body.push_str(&paragraph(title, 36, true, true, None));
    if !subtitle.is_empty() {
        body.push_str(&paragraph(subtitle, 20, false, true, Some("6B7280")));
    }
    let abnormal = rows.iter().filter(|r| r.status == "异常").count();
    body.push_str(&paragraph(
        &format!("共 {} 家单位，异常 {} 家", rows.len(), abnormal),
        20,
        false,
        true,
        Some("6B7280"),
    ));
    body.push_str(&paragraph("", 18, false, false, None));
    for (index, row) in rows.iter().enumerate() {
        let status = if row.status.is_empty() { "未检查" } else { row.status.as_str() };
        body.push_str(&paragraph(
            &format!("{}. {}　{}　{}", index + 1, row.tenant, row.date, status),
            24,
            true,
            false,
            None,
        ));
        if row.problems.is_empty() {
            body.push_str(&paragraph("　问题项：无", 20, false, false, None));
        } else {
            for (i, problem) in row.problems.iter().enumerate() {
                body.push_str(&paragraph(&format!("　问题{}：{}", i + 1, problem), 20, false, false, None));
            }
        }
        if !row.advice.trim().is_empty() {
            body.push_str(&paragraph(&format!("　整改建议：{}", row.advice), 20, false, false, None));
        }
        body.push_str(&paragraph(&format!("　现场照片：{} 张", row.photos), 18, false, false, Some("6B7280")));
        body.push_str(&paragraph("", 18, false, false, None));
    }
    body.push_str(r#"<w:sectPr><w:pgSz w:w="11906" w:h="16838"/><w:pgMar w:top="1134" w:right="1134" w:bottom="1134" w:left="1134" w:header="720" w:footer="720" w:gutter="0"/></w:sectPr>"#);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{body}</w:body></w:document>"#
    )
}

pub fn write_tenant_report_docx(
    path: &Path,
    title: &str,
    subtitle: &str,
    rows: &[TenantReportRow],
) -> Result<(), String> {
    atomic_write(path, |tmp| {
        let file = std::fs::File::create(tmp).map_err(|e| format!("创建 Word 失败：{e}"))?;
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .last_modified_time(zip::DateTime::default());
        let mut add = |name: &str, data: &str| -> Result<(), String> {
            zip.start_file(name, options)
                .map_err(|e| format!("写入条目失败：{e}"))?;
            zip.write_all(data.as_bytes())
                .map_err(|e| format!("写入条目失败：{e}"))
        };
        add("[Content_Types].xml", CONTENT_TYPES)?;
        add("_rels/.rels", ROOT_RELS)?;
        add("word/_rels/document.xml.rels", DOC_RELS)?;
        add("word/styles.xml", STYLES)?;
        add("word/document.xml", &build_tenant_report_document(title, subtitle, rows))?;
        zip.finish().map_err(|e| format!("完成 Word 失败：{e}"))?;
        Ok(())
    })
}

#[cfg(test)]
mod legacy_templates_tests {
    use super::*;
    use std::io::Read;
    use std::path::Path;

    fn dir() -> std::path::PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join("docs-legacy");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ledger6() -> Vec<Ledger6Row> {
        vec![
            Ledger6Row {
                found_date: "2026-12-01".into(),
                building: "3#公寓".into(),
                desc: "风机测试启动未动作".into(),
                close_date: "2026-12-03".into(),
                repairer: "谢赛赛 刘通".into(),
                remark: "已修复".into(),
            },
            Ledger6Row {
                found_date: "2026-12-05".into(),
                building: "新食堂".into(),
                desc: "灭火器过期".into(),
                close_date: String::new(),
                repairer: String::new(),
                remark: String::new(),
            },
        ]
    }

    fn tenant_rows() -> Vec<TenantLedgerRow> {
        vec![TenantLedgerRow {
            seq: 1,
            tenant: "新食堂".into(),
            dept: "新食堂".into(),
            date: "2026-11-27".into(),
            item: "承租单位月检查".into(),
            hazard: "新食堂：灭火器过期".into(),
            level: "中".into(),
            measure: "立即更换灭火器".into(),
            deadline: "7日".into(),
            owner: "张帅旗".into(),
            result: "已整改".into(),
            close_date: "2026-12-02".into(),
            remark: String::new(),
        }]
    }

    fn inspection_rows() -> Vec<InspectionDocRow> {
        vec![InspectionDocRow {
            building: "3#公寓".into(),
            date: "2026-10-23".into(),
            extra_dates: vec!["2026-10-25".into()],
            systems: vec!["防烟排烟系统".into(), "消火栓系统".into()],
            findings: vec![("防烟排烟系统".into(), "风机测试启动未动作".into())],
            photos: 12,
            handling: String::new(),
        }]
    }

    fn report_rows() -> Vec<TenantReportRow> {
        vec![TenantReportRow {
            tenant: "新食堂".into(),
            date: "2026-11-27".into(),
            status: "异常".into(),
            problems: vec!["灭火器过期".into()],
            advice: "1. 立即更换灭火器".into(),
            photos: 3,
        }]
    }

    #[test]
    fn ledger_6col_is_byte_stable() {
        let d = dir();
        let a = d.join(format!("l6-a-{}.xlsx", std::process::id()));
        let b = d.join(format!("l6-b-{}.xlsx", std::process::id()));
        write_ledger_xlsx_6col(&a, &ledger6()).unwrap();
        write_ledger_xlsx_6col(&b, &ledger6()).unwrap();
        let ab = std::fs::read(&a).unwrap();
        assert!(ab.len() > 1000);
        assert_eq!(ab, std::fs::read(&b).unwrap());
        let _ = std::fs::remove_file(&a);
        let _ = std::fs::remove_file(&b);
    }

    #[test]
    fn tenant_ledger_docx_and_xlsx_render() {
        let d = dir();
        let docx = d.join(format!("tl-{}.docx", std::process::id()));
        write_tenant_ledger_docx(&docx, "亳州学院南湖校区校园安全隐患排查整改台账", "单位：亳州学院", &tenant_rows()).unwrap();
        let file = std::fs::File::open(&docx).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        let mut xml = String::new();
        archive.by_name("word/document.xml").unwrap().read_to_string(&mut xml).unwrap();
        assert!(xml.contains("存在的安全隐患"));
        assert!(xml.contains("新食堂：灭火器过期"));
        assert!(xml.contains("w:orient=\"landscape\""));
        let xlsx = d.join(format!("tl-{}.xlsx", std::process::id()));
        write_tenant_ledger_xlsx(&xlsx, &tenant_rows()).unwrap();
        assert!(std::fs::metadata(&xlsx).unwrap().len() > 1000);
        let _ = std::fs::remove_file(&docx);
        let _ = std::fs::remove_file(&xlsx);
    }

    #[test]
    fn inspection_and_tenant_reports_render() {
        let d = dir();
        let ins = d.join(format!("ins-{}.docx", std::process::id()));
        write_inspection_docx(&ins, "消防维保实测记录", "2026-12", &inspection_rows()).unwrap();
        let mut xml = String::new();
        zip::ZipArchive::new(std::fs::File::open(&ins).unwrap())
            .unwrap()
            .by_name("word/document.xml")
            .unwrap()
            .read_to_string(&mut xml)
            .unwrap();
        assert!(xml.contains("补测：2026-10-25"));
        assert!(xml.contains("风机测试启动未动作"));
        let rep = d.join(format!("rep-{}.docx", std::process::id()));
        write_tenant_report_docx(&rep, "承租单位月检查报告", "2026-11", &report_rows()).unwrap();
        let mut xml = String::new();
        zip::ZipArchive::new(std::fs::File::open(&rep).unwrap())
            .unwrap()
            .by_name("word/document.xml")
            .unwrap()
            .read_to_string(&mut xml)
            .unwrap();
        assert!(xml.contains("共 1 家单位，异常 1 家"));
        assert!(xml.contains("立即更换灭火器"));
        let _ = std::fs::remove_file(&ins);
        let _ = std::fs::remove_file(&rep);
    }
}
