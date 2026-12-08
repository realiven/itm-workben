//! 隐患台账的 Excel 读写（纯 OOXML，无第三方表格库）。
//!
//! 写：生成标准的 .xlsx，带表头样式、冻结首行、自动筛选、日期格式。
//! 读：解析 .xlsx 的共享字符串/内联字符串/日期序列号，按表头名映射列；
//!     优先找名为「隐患台账」的工作表，找不到再用第一张表。
//!
//! 只处理本工作台需要的 7 列，不追求兼容所有 Excel 特性；遇到合并单元格、
//! 条件格式等会直接忽略，不影响取值。

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Cursor, Write};
use std::path::Path;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const HEADERS: [&str; 6] = [
    "发现日期",
    "楼宇名称",
    "问题描述",
    "销号日期",
    "整改人",
    "备注",
];

/// 界面/表头显示名 -> 内部数据字段名。
/// 「整改人」是新叫法，旧数据和同步仍用「维修人员」，导入两种表头都认。
fn field_key(header: &str) -> &str {
    if header == "整改人" {
        "维修人员"
    } else {
        header
    }
}

// 列宽必须与 HEADERS 一一对应（v1.3.0 删掉「楼层」列后这里没同步收缩，
// 曾导致问题描述只有 9 字宽、销号日期反而 52）。
const COL_WIDTHS: [u32; 6] = [12, 16, 52, 12, 16, 26];

/// 写出隐患台账 .xlsx。表头用展示名，数据按内部字段取值。
pub fn write_ledger(path: &Path, rows: &[Value]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建输出目录失败：{e}"))?;
    }
    let sheet = sheet_xml(rows);
    let styles = styles_xml();
    let workbook = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="隐患台账" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
    let workbook_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/></Relationships>"#;
    let root_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#;
    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/></Types>"#;

    let file = std::fs::File::create(path).map_err(|e| format!("创建 Excel 文件失败：{e}"))?;
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let parts: [(&str, &[u8]); 6] = [
        ("[Content_Types].xml", content_types.as_bytes()),
        ("_rels/.rels", root_rels.as_bytes()),
        ("xl/workbook.xml", workbook.as_bytes()),
        ("xl/_rels/workbook.xml.rels", workbook_rels.as_bytes()),
        ("xl/styles.xml", styles.as_bytes()),
        ("xl/worksheets/sheet1.xml", sheet.as_bytes()),
    ];
    for (name, data) in parts {
        zip.start_file(name, opts)
            .map_err(|e| format!("写入 Excel 失败（{name}）：{e}"))?;
        zip.write_all(data)
            .map_err(|e| format!("写入 Excel 失败（{name}）：{e}"))?;
    }
    zip.finish()
        .map_err(|e| format!("完成 Excel 文件失败：{e}"))?;
    Ok(())
}

fn sheet_xml(rows: &[Value]) -> String {
    let last_row = rows.len() + 1;
    let mut out = String::with_capacity(rows.len() * 320 + 4096);
    out.push_str(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
    );
    out.push_str(&format!(
        r#"<dimension ref="A1:F{last_row}"/><sheetViews><sheetView tabSelected="1" workbookViewId="0"><pane ySplit="1" topLeftCell="A2" activePane="bottomLeft" state="frozen"/><selection pane="bottomLeft" activeCell="A2" sqref="A2"/></sheetView></sheetViews><sheetFormatPr defaultRowHeight="18"/>"#
    ));
    out.push_str("<cols>");
    for (i, w) in COL_WIDTHS.iter().enumerate() {
        out.push_str(&format!(
            r#"<col min="{n}" max="{n}" width="{w}" customWidth="1"/>"#,
            n = i + 1,
            w = w
        ));
    }
    out.push_str("</cols><sheetData>");

    // 表头
    out.push_str(r#"<row r="1" ht="24" customHeight="1">"#);
    for (i, h) in HEADERS.iter().enumerate() {
        out.push_str(&format!(
            r#"<c r="{col}1" s="2" t="inlineStr"><is><t xml:space="preserve">{v}</t></is></c>"#,
            col = col_name(i),
            v = xml_escape(h)
        ));
    }
    out.push_str("</row>");

    for (ri, row) in rows.iter().enumerate() {
        let r = ri + 2;
        out.push_str(&format!(r#"<row r="{r}">"#));
        for (ci, h) in HEADERS.iter().enumerate() {
            let col = col_name(ci);
            let key = field_key(h);
            let text = row.get(key).and_then(|v| v.as_str()).unwrap_or("").trim();
            let cell_ref = format!("{col}{r}");
            if (key == "发现日期" || key == "销号日期") && !text.is_empty() {
                if let Some(serial) = date_serial(text) {
                    out.push_str(&format!(r#"<c r="{cell_ref}" s="1"><v>{serial}</v></c>"#));
                    continue;
                }
            }
            if text.is_empty() {
                out.push_str(&format!(r#"<c r="{cell_ref}" s="3"/>"#));
                continue;
            }
            let style = if key == "问题描述" || key == "备注" {
                4
            } else {
                3
            };
            out.push_str(&format!(
                r#"<c r="{cell_ref}" s="{style}" t="inlineStr"><is><t xml:space="preserve">{v}</t></is></c>"#,
                v = xml_escape(text)
            ));
        }
        out.push_str("</row>");
    }
    out.push_str("</sheetData>");
    out.push_str(&format!(r#"<autoFilter ref="A1:F{last_row}"/>"#));
    out.push_str(r#"<pageMargins left="0.4" right="0.4" top="0.6" bottom="0.6" header="0.3" footer="0.3"/></worksheet>"#);
    out
}

fn styles_xml() -> String {
    r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><numFmts count="1"><numFmt numFmtId="164" formatCode="yyyy\-mm\-dd"/></numFmts><fonts count="2"><font><sz val="11"/><name val="宋体"/></font><font><b/><sz val="11"/><color rgb="FF1F2328"/><name val="宋体"/></font></fonts><fills count="3"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill><fill><patternFill patternType="solid"><fgColor rgb="FFD9E2F3"/><bgColor indexed="64"/></patternFill></fill></fills><borders count="2"><border><left/><right/><top/><bottom/><diagonal/></border><border><left style="thin"><color rgb="FFB7C0CC"/></left><right style="thin"><color rgb="FFB7C0CC"/></right><top style="thin"><color rgb="FFB7C0CC"/></top><bottom style="thin"><color rgb="FFB7C0CC"/></bottom><diagonal/></border></borders><cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs><cellXfs count="5"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/><xf numFmtId="164" fontId="0" fillId="0" borderId="1" xfId="0" applyNumberFormat="1" applyBorder="1" applyAlignment="1"><alignment horizontal="center" vertical="center"/></xf><xf numFmtId="0" fontId="1" fillId="2" borderId="1" xfId="0" applyFont="1" applyFill="1" applyBorder="1" applyAlignment="1"><alignment horizontal="center" vertical="center" wrapText="1"/></xf><xf numFmtId="0" fontId="0" fillId="0" borderId="1" xfId="0" applyBorder="1" applyAlignment="1"><alignment horizontal="center" vertical="center" wrapText="1"/></xf><xf numFmtId="0" fontId="0" fillId="0" borderId="1" xfId="0" applyBorder="1" applyAlignment="1"><alignment horizontal="left" vertical="top" wrapText="1"/></xf></cellXfs><cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles></styleSheet>"#.to_string()
}

fn col_name(i: usize) -> String {
    // 只到 G，无需通用 26 进制；保留通用写法以备扩展。
    let mut n = i + 1;
    let mut s = String::new();
    while n > 0 {
        let r = (n - 1) % 26;
        s.insert(0, (b'A' + r as u8) as char);
        n = (n - 1) / 26;
    }
    s
}

fn col_index(s: &str) -> Option<usize> {
    let mut n: usize = 0;
    for c in s.chars() {
        let c = c.to_ascii_uppercase();
        if !c.is_ascii_uppercase() {
            return None;
        }
        n = n * 26 + (c as usize - 'A' as usize + 1);
    }
    if n == 0 {
        None
    } else {
        Some(n - 1)
    }
}

/// 解析 .xlsx 字节，返回 7 列对象数组（含 `_行号`）。
pub fn parse_ledger(bytes: &[u8]) -> Result<Vec<Value>, String> {
    let mut archive =
        ZipArchive::new(Cursor::new(bytes)).map_err(|e| format!("这不是有效的 Excel 文件：{e}"))?;

    let workbook = read_zip_text(&mut archive, "xl/workbook.xml")
        .ok_or_else(|| "Excel 里没有 xl/workbook.xml，文件可能已损坏".to_string())?;
    let rels = read_zip_text(&mut archive, "xl/_rels/workbook.xml.rels").unwrap_or_default();
    let shared = read_zip_text(&mut archive, "xl/sharedStrings.xml")
        .map(|s| parse_shared_strings(&s))
        .unwrap_or_default();
    let styles = read_zip_text(&mut archive, "xl/styles.xml")
        .map(|s| parse_date_styles(&s))
        .unwrap_or_default();

    let sheet_path =
        pick_sheet(&workbook, &rels).unwrap_or_else(|| "xl/worksheets/sheet1.xml".into());
    let sheet = read_zip_text(&mut archive, &sheet_path)
        .ok_or_else(|| format!("Excel 里找不到工作表：{sheet_path}"))?;

    let rows = parse_rows(&sheet, &shared, &styles)?;
    if rows.is_empty() {
        return Err("工作表里没有可导入的数据行".into());
    }
    Ok(rows)
}

fn read_zip_text(archive: &mut ZipArchive<Cursor<&[u8]>>, name: &str) -> Option<String> {
    let mut f = archive.by_name(name).ok()?;
    let mut buf = Vec::new();
    std::io::Read::read_to_end(&mut f, &mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).to_string())
}

fn pick_sheet(workbook: &str, rels: &str) -> Option<String> {
    let re = regex::Regex::new(r"(?s)<sheet\b([^>]*)/?>").ok()?;
    let attr_name = regex::Regex::new(r#"name="([^"]*)""#).ok()?;
    let attr_id = regex::Regex::new(r#"r:id="([^"]*)""#).ok()?;
    let mut candidates: Vec<(String, String)> = Vec::new();
    for cap in re.captures_iter(workbook) {
        let attrs = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let name = attr_name
            .captures(attrs)
            .and_then(|c| c.get(1))
            .map(|m| xml_unescape(m.as_str()))
            .unwrap_or_default();
        let id = attr_id
            .captures(attrs)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();
        if !id.is_empty() {
            candidates.push((name, id));
        }
    }
    let chosen = candidates
        .iter()
        .find(|(name, _)| name.contains("隐患台账"))
        .or_else(|| candidates.first())?;
    let rel_re = regex::Regex::new(r"(?s)<Relationship\b([^>]*)/?>").ok()?;
    let id_re = regex::Regex::new(r#"Id="([^"]*)""#).ok()?;
    let target_re = regex::Regex::new(r#"Target="([^"]*)""#).ok()?;
    for cap in rel_re.captures_iter(rels) {
        let attrs = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let id = id_re
            .captures(attrs)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str())
            .unwrap_or("");
        if id != chosen.1 {
            continue;
        }
        let target = target_re
            .captures(attrs)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str())
            .unwrap_or("");
        let target = target.trim_start_matches('/');
        let path = if target.starts_with("xl/") {
            target.to_string()
        } else {
            format!("xl/{target}")
        };
        return Some(path.replace('\\', "/"));
    }
    None
}

fn parse_shared_strings(xml: &str) -> Vec<String> {
    let re = regex::Regex::new(r"(?s)<si\b[^>]*>(.*?)</si>").unwrap();
    let t_re = regex::Regex::new(r"(?s)<t\b[^>]*>(.*?)</t>").unwrap();
    re.captures_iter(xml)
        .map(|cap| {
            let inner = cap.get(1).map(|m| m.as_str()).unwrap_or("");
            let mut text = String::new();
            for t in t_re.captures_iter(inner) {
                if let Some(m) = t.get(1) {
                    text.push_str(&xml_unescape(m.as_str()));
                }
            }
            text
        })
        .collect()
}

/// 返回「日期样式下标」集合：这些样式对应的数字按 Excel 日期序列号解释。
fn parse_date_styles(xml: &str) -> Vec<bool> {
    let numfmts =
        regex::Regex::new(r#"(?s)<numFmt\b[^>]*numFmtId="(\d+)"[^>]*formatCode="([^"]*)""#)
            .unwrap();
    let mut custom_date: HashMap<u32, bool> = HashMap::new();
    for cap in numfmts.captures_iter(xml) {
        let id = cap
            .get(1)
            .and_then(|m| m.as_str().parse::<u32>().ok())
            .unwrap_or(0);
        let code = cap
            .get(2)
            .map(|m| m.as_str().to_ascii_lowercase())
            .unwrap_or_default();
        let is_date = code.contains('y') || code.contains('d');
        custom_date.insert(id, is_date);
    }
    let cellxfs = regex::Regex::new(r"(?s)<cellXfs\b[^>]*>(.*?)</cellXfs>").unwrap();
    let xf = regex::Regex::new(r"(?s)<xf\b([^>]*)/?>").unwrap();
    let id_re = regex::Regex::new(r#"numFmtId="(\d+)""#).unwrap();
    let mut out = Vec::new();
    if let Some(cap) = cellxfs.captures(xml) {
        let inner = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        for cap in xf.captures_iter(inner) {
            let attrs = cap.get(1).map(|m| m.as_str()).unwrap_or("");
            let id = id_re
                .captures(attrs)
                .and_then(|c| c.get(1))
                .and_then(|m| m.as_str().parse::<u32>().ok())
                .unwrap_or(0);
            let builtin = matches!(id, 14..=22 | 45..=47);
            out.push(builtin || *custom_date.get(&id).unwrap_or(&false));
        }
    }
    out
}

fn parse_rows(sheet: &str, shared: &[String], date_styles: &[bool]) -> Result<Vec<Value>, String> {
    let row_re = regex::Regex::new(r#"(?s)<row\b[^>]*r="(\d+)"[^>]*>(.*?)</row>"#).unwrap();
    let cell_re = regex::Regex::new(r#"(?s)<c\b([^>]*?)(?:/>|>(.*?)</c>)"#).unwrap();
    let r_re = regex::Regex::new(r#"r="([A-Z]+)(\d+)""#).unwrap();
    let t_re = regex::Regex::new(r#"t="([^"]*)""#).unwrap();
    let s_re = regex::Regex::new(r#"s="(\d+)""#).unwrap();
    let v_re = regex::Regex::new(r"(?s)<v\b[^>]*>(.*?)</v>").unwrap();
    let is_re = regex::Regex::new(r"(?s)<is\b[^>]*>(.*?)</is>").unwrap();
    let t_text_re = regex::Regex::new(r"(?s)<t\b[^>]*>(.*?)</t>").unwrap();

    let mut header: Option<HashMap<String, usize>> = None;
    let mut out: Vec<Value> = Vec::new();
    for row_cap in row_re.captures_iter(sheet) {
        let row_no: u32 = row_cap
            .get(1)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        let inner = row_cap.get(2).map(|m| m.as_str()).unwrap_or("");
        let mut cells: HashMap<usize, String> = HashMap::new();
        for cell_cap in cell_re.captures_iter(inner) {
            let attrs = cell_cap.get(1).map(|m| m.as_str()).unwrap_or("");
            let body = cell_cap.get(2).map(|m| m.as_str()).unwrap_or("");
            let Some(rm) = r_re.captures(attrs) else {
                continue;
            };
            let col = rm.get(1).and_then(|m| col_index(m.as_str()));
            let Some(col) = col else { continue };
            let typ = t_re
                .captures(attrs)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str())
                .unwrap_or("");
            let style: usize = s_re
                .captures(attrs)
                .and_then(|c| c.get(1))
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(0);
            let raw = if typ == "inlineStr" {
                is_re
                    .captures(body)
                    .map(|c| {
                        let mut text = String::new();
                        for t in t_text_re.captures_iter(c.get(1).map(|m| m.as_str()).unwrap_or(""))
                        {
                            if let Some(m) = t.get(1) {
                                text.push_str(&xml_unescape(m.as_str()));
                            }
                        }
                        text
                    })
                    .unwrap_or_default()
            } else {
                v_re.captures(body)
                    .and_then(|c| c.get(1))
                    .map(|m| xml_unescape(m.as_str()))
                    .unwrap_or_default()
            };
            let value = if typ == "s" {
                raw.parse::<usize>()
                    .ok()
                    .and_then(|i| shared.get(i).cloned())
                    .unwrap_or_default()
            } else if typ == "b" {
                if raw == "1" {
                    "是".to_string()
                } else {
                    "否".to_string()
                }
            } else if raw.is_empty() {
                String::new()
            } else if date_styles.get(style).copied().unwrap_or(false) {
                raw.parse::<i64>()
                    .ok()
                    .and_then(serial_to_date)
                    .unwrap_or(raw)
            } else {
                raw
            };
            cells.insert(col, value.trim().to_string());
        }
        if cells.is_empty() {
            continue;
        }
        // 表头行：任意单元格是「发现日期」
        if header.is_none() {
            if cells.values().any(|v| v.contains("发现日期")) {
                let mut map = HashMap::new();
                for (col, text) in &cells {
                    let clean: String = text.chars().filter(|c| !c.is_whitespace()).collect();
                    for h in HEADERS.iter() {
                        let target: String = h.chars().filter(|c| !c.is_whitespace()).collect();
                        if clean == target {
                            map.insert((*h).to_string(), *col);
                            map.insert(field_key(h).to_string(), *col);
                        } else if clean == "维修人员" {
                            // 旧模板：表头仍写「维修人员」，同样映射到内部字段。
                            map.insert("维修人员".to_string(), *col);
                        } else if clean == "楼层" {
                            // 旧模板兼容：楼层列只用于导入时并入描述，不进导出列。
                            map.insert("楼层".to_string(), *col);
                        }
                    }
                }
                // 兜底：如果表头文字有细微差异，用列顺序猜测。
                // 新模板 6 列；旧模板 7 列（第 3 列是楼层）。按列数区分。
                if map.len() < 3 {
                    let max_col = cells.keys().cloned().max().unwrap_or(0);
                    let legacy = max_col >= 6; // 0 起算的第 7 列存在 → 旧模板
                    let mut idx = 0usize;
                    for h in HEADERS.iter() {
                        if legacy && *h == "问题描述" {
                            // 旧模板第 3 列是楼层，描述顺延到第 4 列
                            map.insert("楼层".to_string(), 2);
                            map.insert((*h).to_string(), 3);
                            idx = 4;
                            continue;
                        }
                        map.insert((*h).to_string(), idx);
                        map.insert(field_key(h).to_string(), idx);
                        idx += 1;
                    }
                }
                header = Some(map);
            }
            continue;
        }
        let map = header.as_ref().unwrap();
        let get = |h: &str| -> String {
            map.get(h)
                .and_then(|i| cells.get(i))
                .cloned()
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        let mut record = json!({
            "发现日期": normalize_date_text(&get("发现日期")),
            "楼宇名称": get("楼宇名称"),
            "问题描述": get("问题描述"),
            "销号日期": normalize_date_text(&get("销号日期")),
            "维修人员": get("维修人员"),
            "备注": get("备注"),
            "_行号": row_no,
        });
        // 兼容旧模板的「楼层」列：描述里没写楼层时并入描述开头
        let raw_floor = get("楼层");
        if !raw_floor.is_empty() {
            let desc = record["问题描述"].as_str().unwrap_or("");
            if crate::ledger::extract_floor(desc).is_empty() {
                let prefix = crate::ledger::display_floor(&raw_floor);
                if !prefix.is_empty() {
                    record["问题描述"] = json!(format!("{prefix}{desc}"));
                }
            }
        }
        if record
            .get("问题描述")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .is_empty()
            && record
                .get("楼宇名称")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .is_empty()
        {
            continue;
        }
        out.push(record);
        if out.len() > 10_000 {
            return Err("Excel 数据超过 10000 行，请分批导入".into());
        }
    }
    Ok(out)
}

fn normalize_date_text(s: &str) -> String {
    let s = s.trim();
    if s.is_empty() {
        return String::new();
    }
    // 有些 Excel 的日期列没有套日期样式，读出来是 46235 这样的序列号
    if s.chars().all(|c| c.is_ascii_digit()) && s.len() >= 5 {
        if let Ok(n) = s.parse::<i64>() {
            if let Some(d) = serial_to_date(n) {
                return d;
            }
        }
    }
    if date_serial(s).is_some() {
        return s.to_string();
    }
    // 2026/8/1、2026.8.1、2026年8月1日
    let cleaned = s.replace(['年', '月', '/', '.'], "-").replace('日', "");
    let parts: Vec<&str> = cleaned.split('-').filter(|x| !x.is_empty()).collect();
    if parts.len() == 3 {
        if let (Ok(y), Ok(m), Ok(d)) = (
            parts[0].parse::<i32>(),
            parts[1].parse::<u32>(),
            parts[2].parse::<u32>(),
        ) {
            if (1900..=2100).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d) {
                return format!("{y:04}-{m:02}-{d:02}");
            }
        }
    }
    s.to_string()
}

/// Excel 日期序列号（1899-12-30 起算）。
pub fn date_serial(s: &str) -> Option<i64> {
    let v = parse_date(s)?;
    // days_from_civil 返回 1970-01-01 起算的天数；Excel 从 1899-12-30 起算。
    Some(v.days_from_civil() + 25569)
}

pub fn serial_to_date(n: i64) -> Option<String> {
    let days = n - 25569; // 1970-01-01 的 Excel 序列号
    let (y, m, d) = civil_from_days(days);
    if !(1900..=2100).contains(&y) {
        return None;
    }
    Some(format!("{y:04}-{m:02}-{d:02}"))
}

fn parse_date(s: &str) -> Option<SimpleDate> {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y: i32 = s[0..4].parse().ok()?;
    let m: u32 = s[5..7].parse().ok()?;
    let d: u32 = s[8..10].parse().ok()?;
    if !(1900..=2100).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(SimpleDate { y, m, d })
}

struct SimpleDate {
    y: i32,
    m: u32,
    d: u32,
}

impl SimpleDate {
    fn days_from_civil(&self) -> i64 {
        // Howard Hinnant 的算法
        let y = self.y as i64 - if self.m <= 2 { 1 } else { 0 };
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let mp = if self.m > 2 {
            self.m as i64 - 3
        } else {
            self.m as i64 + 9
        };
        let doy = (153 * mp + 2) / 5 + self.d as i64 - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146097 + doe - 719468
    }
}

fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((if m <= 2 { y + 1 } else { y }) as i32, m, d)
}

/// 前端把文件读成 base64 后提交，这里解码。只用于导入 Excel，不做通用大文件处理。
pub fn decode_base64(s: &str) -> Result<Vec<u8>, String> {
    let clean: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(clean.len() * 3 / 4 + 3);
    let mut buf: u32 = 0;
    let mut bits = 0u32;
    for b in clean {
        let v = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return Err("Excel 文件内容不是有效的 base64".into()),
        };
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Ok(out)
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

fn xml_unescape(s: &str) -> String {
    let mut out = s
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&");
    // 数字实体：&#123; / &#x1F;
    let re = regex::Regex::new(r"&#(x?[0-9A-Fa-f]+);").unwrap();
    out = re
        .replace_all(&out, |cap: &regex::Captures| {
            let raw = cap.get(1).map(|m| m.as_str()).unwrap_or("");
            let code = if let Some(hex) = raw.strip_prefix('x').or_else(|| raw.strip_prefix('X')) {
                u32::from_str_radix(hex, 16).ok()
            } else {
                raw.parse::<u32>().ok()
            };
            code.and_then(char::from_u32)
                .map(|c| c.to_string())
                .unwrap_or_default()
        })
        .to_string();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_serial_round_trip() {
        assert_eq!(date_serial("2026-08-01"), Some(46235));
        assert_eq!(serial_to_date(46235).as_deref(), Some("2026-08-01"));
        assert_eq!(date_serial("2026-12-02"), Some(46358));
    }

    #[test]
    fn own_styles_mark_date_style() {
        let styles = styles_xml();
        let flags = parse_date_styles(&styles);
        println!("date flags = {flags:?}");
        assert!(flags.len() > 1);
        assert!(flags[1], "style 1 should be a date style");
    }

    #[test]
    fn parses_own_export() {
        let rows = vec![
            json!({"发现日期":"2026-08-01","楼宇名称":"图书馆","问题描述":"1F测试","销号日期":"2026-08-02","维修人员":"张三","备注":"已修复"}),
            json!({"发现日期":"2026-08-03","楼宇名称":"博学楼","问题描述":"另一个问题","销号日期":"","维修人员":"","备注":""}),
        ];
        let path =
            std::env::temp_dir().join(format!("itm_ledger_test_{}.xlsx", std::process::id()));
        write_ledger(&path, &rows).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let parsed = parse_ledger(&bytes).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0]["发现日期"], "2026-08-01");
        assert_eq!(parsed[0]["楼宇名称"], "图书馆");
        assert_eq!(parsed[1]["问题描述"], "另一个问题");
    }

    #[test]
    fn xml_escape_and_unescape() {
        let s = "A&B <C> \"D\" 'E'";
        assert_eq!(xml_unescape(&xml_escape(s)), s);
    }
}
