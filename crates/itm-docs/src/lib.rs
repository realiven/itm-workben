//! 文档导出：隐患台账 Excel / Word、承租台账 Word / Excel 与旧版报告排版（legacy_report）。

pub mod advice;
pub mod legacy_report;

pub use legacy_report::open_oriented;

use std::io::Write;
use std::path::Path;

use rust_xlsxwriter::{Color, DocProperties, ExcelDateTime, Format, Workbook};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

// ==================== 统一图片方向与像素处理（录入 / 展示 / 报告 / 照片包共用） ====================

/// 已处理照片写入 JPEG 的自定义 COM 标记 payload：标识像素已按用户口径处理（或手动旋转定型），
/// 后续所有展示/导出渠道见到此标记必须尊重像素原方向，绝不自动再旋转。
const PORTRAIT_COM_MARKER: &[u8] = b"ITM_PORTRAIT_V1";
/// 解码前最大允许像素总数（1 亿），防止解压炸弹撑爆内存。
const MAX_DECODE_PIXELS: u64 = 100_000_000;
/// 录入处理后的最大边长上限：超出才等比缩小，正常照片不缩放不裁剪。
const MAX_PROCESSED_EDGE: u32 = 6000;

/// 精确检查 JPEG SOI 后的 COM 段是否含本工作台的 `ITM_PORTRAIT_V1` 标记。
/// 只扫描 SOS 之前的合法 marker 段，不会把压缩数据里的偶然字节误判成标记。
pub fn has_itm_portrait_marker(bytes: &[u8]) -> bool {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return false;
    }
    let mut pos = 2usize;
    while pos < bytes.len() {
        if bytes[pos] != 0xFF {
            return false;
        }
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        if pos >= bytes.len() {
            return false;
        }
        let marker = bytes[pos];
        pos += 1;
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if marker == 0xDA || marker == 0xD9 {
            return false;
        }
        if pos + 2 > bytes.len() {
            return false;
        }
        let seg_len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > bytes.len() {
            return false;
        }
        if marker == 0xFE && &bytes[pos + 2..pos + seg_len] == PORTRAIT_COM_MARKER {
            return true;
        }
        pos += seg_len;
    }
    false
}

/// 剥离 JPEG 头段中已有的 `ITM_PORTRAIT_V1` COM 段（SOS 之后的压缩数据原样保留）。
fn strip_portrait_com_markers(jpeg: &[u8]) -> Vec<u8> {
    if jpeg.len() < 4 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return jpeg.to_vec();
    }
    let mut out = vec![0xFF, 0xD8];
    let mut pos = 2usize;
    while pos < jpeg.len() {
        let seg_start = pos;
        if jpeg[pos] != 0xFF {
            out.extend_from_slice(&jpeg[pos..]);
            return out;
        }
        let mut mpos = pos;
        while mpos < jpeg.len() && jpeg[mpos] == 0xFF {
            mpos += 1;
        }
        if mpos >= jpeg.len() {
            out.extend_from_slice(&jpeg[pos..]);
            return out;
        }
        let marker = jpeg[mpos];
        if marker == 0xDA || marker == 0xD9 {
            out.extend_from_slice(&jpeg[pos..]);
            return out;
        }
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            out.extend_from_slice(&jpeg[seg_start..mpos + 1]);
            pos = mpos + 1;
            continue;
        }
        if mpos + 3 > jpeg.len() {
            out.extend_from_slice(&jpeg[pos..]);
            return out;
        }
        let seg_len = u16::from_be_bytes([jpeg[mpos + 1], jpeg[mpos + 2]]) as usize;
        if seg_len < 2 || mpos + 1 + seg_len > jpeg.len() {
            out.extend_from_slice(&jpeg[pos..]);
            return out;
        }
        let end = mpos + 1 + seg_len;
        let is_ours = marker == 0xFE && &jpeg[mpos + 3..end] == PORTRAIT_COM_MARKER;
        if !is_ours {
            out.extend_from_slice(&jpeg[seg_start..end]);
        }
        pos = end;
    }
    out
}

/// 在 JPEG SOI（FF D8）之后插入 `ITM_PORTRAIT_V1` COM 标记段（解码器忽略 COM 段不影响显示）。
/// 供主控在「用户手动旋转像素并重新编码 JPEG」后盖章调用：盖章后的像素在后续展示/导出时会被原样尊重。
/// 若输入已是带标记的 JPEG，会先剥离旧 COM 标记再插入新段，避免重复叠加。
pub fn insert_portrait_com_marker(jpeg: &[u8]) -> Result<Vec<u8>, String> {
    if jpeg.len() < 2 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return Err("编码结果不是合法 JPEG".into());
    }
    let clean = strip_portrait_com_markers(jpeg);
    let seg_len = u16::try_from(PORTRAIT_COM_MARKER.len() + 2).map_err(|_| "标记长度溢出".to_string())?;
    let mut out = Vec::with_capacity(clean.len() + PORTRAIT_COM_MARKER.len() + 4);
    out.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xFE]);
    out.extend_from_slice(&seg_len.to_be_bytes());
    out.extend_from_slice(PORTRAIT_COM_MARKER);
    out.extend_from_slice(&clean[2..]);
    Ok(out)
}

/// 唯一 EXIF Orientation → 像素变换映射表（`legacy_report::open_oriented` 与字节解码共用）。
pub(crate) fn apply_exif_orientation(
    img: image::DynamicImage,
    orientation: u32,
) -> image::DynamicImage {
    match orientation {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate90().flipv(),
        8 => img.rotate270(),
        _ => img,
    }
}

fn exif_orientation_from_bytes(bytes: &[u8]) -> Option<u32> {
    let exif = exif::Reader::new()
        .read_from_container(&mut std::io::Cursor::new(bytes))
        .ok()?;
    let field = exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)?;
    field.value.get_uint(0)
}

/// 全像素解码前先读文件头尺寸，拦截非图片字节与超大像素解压炸弹。
fn check_decode_dimensions(bytes: &[u8]) -> Result<(), String> {
    if bytes.is_empty() {
        return Err("文件内容为空，不是图片".into());
    }
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("无法识别图片格式：{e}"))?;
    let (w, h) = reader
        .into_dimensions()
        .map_err(|e| format!("图片损坏或不是有效图片：{e}"))?;
    if w == 0 || h == 0 {
        return Err("图片尺寸无效（宽或高为 0）".into());
    }
    if u64::from(w).saturating_mul(u64::from(h)) > MAX_DECODE_PIXELS {
        return Err(format!("图片像素过大（{w}×{h}），超过 1 亿像素安全上限"));
    }
    Ok(())
}

fn decode_oriented_bytes(bytes: &[u8]) -> Result<image::DynamicImage, String> {
    check_decode_dimensions(bytes)?;
    let img = image::load_from_memory(bytes).map_err(|e| format!("图片解码失败：{e}"))?;
    let orientation = exif_orientation_from_bytes(bytes).unwrap_or(1);
    Ok(apply_exif_orientation(img, orientation))
}

/// 等比缩进 `max_w × max_h` 框内，不放大、不裁剪，返回目标 (宽, 高)。
fn fit_in_box_dims(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if w == 0 || h == 0 || max_w == 0 || max_h == 0 {
        return (0, 0);
    }
    let scale = (f64::from(max_w) / f64::from(w))
        .min(f64::from(max_h) / f64::from(h))
        .min(1.0);
    let tw = (f64::from(w) * scale).round().max(1.0) as u32;
    let th = (f64::from(h) * scale).round().max(1.0) as u32;
    (tw, th)
}

fn resize_fit(img: image::DynamicImage, max_w: u32, max_h: u32) -> (image::DynamicImage, u32, u32) {
    let (w, h) = (img.width(), img.height());
    let (tw, th) = fit_in_box_dims(w, h, max_w, max_h);
    let out = if tw > 0 && th > 0 && (tw, th) != (w, h) {
        img.resize_exact(tw, th, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let (ow, oh) = (out.width(), out.height());
    (out, ow, oh)
}

/// 固定参数 JPEG 编码（纯函数：同像素同质量输出字节完全一致，不带旧 EXIF 方向）。
fn encode_jpeg_fixed(img: &image::DynamicImage, quality: u8) -> Result<Vec<u8>, String> {
    let rgb = img.to_rgb8();
    let mut buf = std::io::Cursor::new(Vec::new());
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
    enc.encode(
        &rgb,
        rgb.width(),
        rgb.height(),
        image::ExtendedColorType::Rgb8,
    )
    .map_err(|e| format!("JPEG 编码失败：{e}"))?;
    Ok(buf.into_inner())
}

/// 录入时一次性处理照片像素并打 `ITM_PORTRAIT_V1` 标记：
/// EXIF 摆正 → 横图向左转 90°（`rotate270`）→ 不裁剪（仅最大边超 6000 时等比限到 6000）
/// → 固定质量编码 JPEG（不携带旧 EXIF 方向）→ 插入 COM 标记。
/// 已带标记的 JPEG 直接原字节返回（幂等，不重复重编码）。
pub fn process_photo_pixels_jpeg(bytes: &[u8], quality: u8) -> Result<Vec<u8>, String> {
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xD8 && has_itm_portrait_marker(bytes) {
        check_decode_dimensions(bytes)?;
        return Ok(bytes.to_vec());
    }
    let mut img = decode_oriented_bytes(bytes)?;
    if img.width() > img.height() {
        img = img.rotate270();
    }
    let max_edge = img.width().max(img.height());
    if max_edge > MAX_PROCESSED_EDGE {
        let scale = f64::from(MAX_PROCESSED_EDGE) / f64::from(max_edge);
        let tw = (f64::from(img.width()) * scale).round().max(1.0) as u32;
        let th = (f64::from(img.height()) * scale).round().max(1.0) as u32;
        img = img.resize_exact(tw, th, image::imageops::FilterType::Triangle);
    }
    let jpeg = encode_jpeg_fixed(&img, quality)?;
    insert_portrait_com_marker(&jpeg)
}

/// 展示/嵌入统一出口（字节版）：
/// - 含 `ITM_PORTRAIT_V1` 标记 → 按像素原样使用，绝不旋转（尊重手动旋转后的横/竖图）；
/// - 不含标记（历史未处理原图/外部拷入）→ EXIF 摆正 → 横图向左转 90°；
/// 随后等比缩进 `max_w × max_h` 框内（不放大不裁剪），固定 `quality` 编码 JPEG，返回字节与宽高。
pub fn display_portrait_jpeg_from_bytes(
    bytes: &[u8],
    max_w: u32,
    max_h: u32,
    quality: u8,
) -> Result<(Vec<u8>, u32, u32), String> {
    if max_w == 0 || max_h == 0 {
        return Err("缩放目标尺寸必须大于 0".into());
    }
    check_decode_dimensions(bytes)?;
    let marked = has_itm_portrait_marker(bytes);
    let raw = image::load_from_memory(bytes).map_err(|e| format!("图片解码失败：{e}"))?;
    let oriented = if marked {
        raw
    } else {
        let orientation = exif_orientation_from_bytes(bytes).unwrap_or(1);
        let upright = apply_exif_orientation(raw, orientation);
        if upright.width() > upright.height() {
            upright.rotate270()
        } else {
            upright
        }
    };
    let (out, ow, oh) = resize_fit(oriented, max_w, max_h);
    let jpeg = encode_jpeg_fixed(&out, quality)?;
    Ok((jpeg, ow, oh))
}

/// 展示/嵌入统一出口（路径版），规则与 `display_portrait_jpeg_from_bytes` 完全一致。
pub fn display_portrait_jpeg(
    src: &Path,
    max_w: u32,
    max_h: u32,
    quality: u8,
) -> Result<(Vec<u8>, u32, u32), String> {
    let bytes = std::fs::read(src).map_err(|e| format!("读取照片失败 {}：{e}", src.display()))?;
    display_portrait_jpeg_from_bytes(&bytes, max_w, max_h, quality)
}

/// 标准正立竖图（不考虑处理标记）：EXIF 摆正 → 若宽 > 高（横图）则向左转 90°（`rotate270`）→
/// 已是竖图或正方形不再旋转；只旋转不裁剪。
pub fn standard_portrait_rgba(src: &Path) -> Result<image::DynamicImage, String> {
    let bytes = std::fs::read(src).map_err(|e| format!("读取照片失败 {}：{e}", src.display()))?;
    let img = decode_oriented_bytes(&bytes)?;
    Ok(if img.width() > img.height() {
        img.rotate270()
    } else {
        img
    })
}

/// 在 `standard_portrait_rgba` 基础上等比缩进 `max_w × max_h`（不放大不裁剪），
/// 固定 `quality` 编码确定性 JPEG 并返回 `(jpeg_bytes, out_w, out_h)`。
pub fn standard_portrait_jpeg(
    src: &Path,
    max_w: u32,
    max_h: u32,
    quality: u8,
) -> Result<(Vec<u8>, u32, u32), String> {
    if max_w == 0 || max_h == 0 {
        return Err("缩放目标尺寸必须大于 0".into());
    }
    let img = standard_portrait_rgba(src)?;
    let (out, ow, oh) = resize_fit(img, max_w, max_h);
    let jpeg = encode_jpeg_fixed(&out, quality)?;
    Ok((jpeg, ow, oh))
}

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
    let sheet = workbook.add_worksheet();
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

    #[test]
    fn natural_cmp_is_strict_total_order_and_preserves_numeric_order() {
        use std::cmp::Ordering;
        let cases = [
            "", "0", "00", "000", "01", "1", "1.jpg", "01.jpg", "001.jpg", "2.jpg", "10.jpg",
            "1a", "01a", "1b", "01b", "a0", "a00", "a-1", "a", "a1", "a01", "IMG_2.jpg", "IMG_02.png",
        ];
        for &a in &cases {
            assert_eq!(natural_cmp(a, a), Ordering::Equal);
            for &b in &cases {
                if a != b {
                    assert_ne!(natural_cmp(a, b), Ordering::Equal, "不同字符串不得判 Equal: {a:?} vs {b:?}");
                    assert_eq!(natural_cmp(a, b), natural_cmp(b, a).reverse(), "反对称性: {a:?} vs {b:?}");
                }
            }
        }
        let mut sorted: Vec<&str> = cases.to_vec();
        sorted.sort_by(|a, b| natural_cmp(a, b));
        for i in 0..sorted.len() {
            for j in (i + 1)..sorted.len() {
                assert_eq!(natural_cmp(sorted[i], sorted[j]), Ordering::Less, "传递性: {:?} < {:?}", sorted[i], sorted[j]);
            }
        }
        let mut nums = vec!["10.jpg", "2.jpg", "1.jpg"];
        nums.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(nums, vec!["1.jpg", "2.jpg", "10.jpg"], "常规自然排序顺序必须保持不变");
        assert_eq!(natural_cmp("01.jpg", "1.jpg"), Ordering::Less);
        assert_eq!(natural_cmp("IMG_2.jpg", "IMG_02.png"), Ordering::Less);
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
    /// 第 5 列「存在的安全隐患」，通常为「单位：问题」格式；
    /// 第二页/Sheet2 用 `bare_problem` 剥离单位前缀后只加一次前缀。
    pub hazard: String,
    pub level: String,
    pub measure: String,
    pub deadline: String,
    pub owner: String,
    pub result: String,
    pub close_date: String,
    pub remark: String,
}

/// 取不含单位前缀的纯问题文本（BUG-015：防止第二页/Sheet2 拼成「食堂： 1. 食堂：问题」）。
/// 不新增 `TenantLedgerRow` 字段，避免破坏 `itm-ui` 等外部 crate 的字段全量字面量构造；
/// 对 `hazard = "{tenant}：{problem}"` 精确剥离前缀，若调用方未带前缀也原样兼容。
fn bare_problem(row: &TenantLedgerRow) -> String {
    let h = row.hazard.trim_start();
    let prefix_fw = format!("{}：", row.tenant);
    if let Some(rest) = h.strip_prefix(&prefix_fw) {
        return rest.trim_start().to_string();
    }
    let prefix_hw = format!("{}:", row.tenant);
    if let Some(rest) = h.strip_prefix(&prefix_hw) {
        return rest.trim_start().to_string();
    }
    h.to_string()
}

pub fn write_tenant_ledger_xlsx(path: &Path, rows: &[TenantLedgerRow]) -> Result<(), String> {
    let mut skip = |_: &str, _: usize, _: usize| {};
    write_tenant_ledger_xlsx_impl(path, "", "", rows, &[], &mut skip, &|| false)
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
    write_tenant_ledger_xlsx_impl(path, "", "", rows, photo_groups, progress, &|| false)
}

/// 校园隐患台账 Excel 导出（带取消检查点）。
pub fn write_tenant_ledger_xlsx_cancel(
    path: &Path,
    rows: &[TenantLedgerRow],
    photo_groups: &[TenantPhotoGroup],
    progress: DocProgress<'_>,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    write_tenant_ledger_xlsx_impl(path, "", "", rows, photo_groups, progress, cancelled)
}

/// 可打印排版的校园隐患台账 Excel（与 Word 版同一抬头、同一 A4 横向版心、同套仿宋字号）。
/// `title`/`subtitle` 传空时退化为无标题行纯表格（供底层纯表格测试使用）。
/// 排版要点：A4 横向 + 强制缩放为 1 页宽（高度按内容自动分页）+ 与 Word 相同的左右 2cm 版心、
/// 每页重复打印抬头与表头、全表仿宋自动换行、按列像素宽与文本长度计算行高（不截断、不超单页），
/// 页脚「第 X 页 / 共 Y 页」，打开打印预览即可直接打印，不会把 12 列横向切成两三页。
pub fn write_tenant_ledger_xlsx_titled_cancel(
    path: &Path,
    title: &str,
    subtitle: &str,
    rows: &[TenantLedgerRow],
    photo_groups: &[TenantPhotoGroup],
    progress: DocProgress<'_>,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    write_tenant_ledger_xlsx_impl(path, title, subtitle, rows, photo_groups, progress, cancelled)
}

/// Excel 打印版 12 列列宽（像素）：按 Word 版 `tenant_ledger_widths()` 的版心比例微调窄列，
/// 总宽严格 971px（≈14570 twips = 25.7cm），正好等于 A4 横向减去左右各 2cm 页边距后的版心宽。
const TENANT_LEDGER_XLSX_COL_PX: [u16; 12] =
    // D06：总宽仍精确 971px；从宽裕窄列匀出 39px 给第 5 列「存在的安全隐患」（117→156px），减少长隐患折行。
    [46, 84, 80, 76, 156, 56, 112, 78, 64, 62, 80, 77];

/// 估算一段文本在指定像素宽度内的折行数（中文/全角按全宽，ASCII 按半宽，保守略放大避免截断）。
fn excel_text_lines(text: &str, avail_px: f64, font_pt: f64) -> usize {
    let full_px = font_pt * 96.0 / 72.0 * 1.05;
    let half_px = full_px * 0.55;
    let mut max_lines = 1usize;
    for seg in text.split('\n') {
        let mut w = 0.0;
        for ch in seg.chars() {
            w += if ch.is_ascii() { half_px } else { full_px };
        }
        let lines = if avail_px <= 1.0 { 1 } else { (w / avail_px).ceil().max(1.0) as usize };
        max_lines = max_lines.max(lines);
    }
    max_lines
}

/// 按行内各单元格内容估算行高（磅）：上下各留 4 磅余量，最小 `min_h`，上限 360 磅
/// （A4 横向可打印高度扣掉重复标题表头后仍放得下，防止单行超一页被 Excel 裁掉打不出）。
fn excel_est_row_height(values: &[&str], col_px: &[u16], font_pt: f64, min_h: f64) -> f64 {
    let mut lines = 1usize;
    for (i, v) in values.iter().enumerate() {
        let w = col_px.get(i).copied().unwrap_or(80) as f64 - 12.0;
        lines = lines.max(excel_text_lines(v, w, font_pt));
    }
    (lines as f64 * (font_pt * 1.45) + 8.0).clamp(min_h, 360.0)
}

/// 把超长单元格文本按列可用像素宽度拆成多块，保证每一块估算行数 <= max_lines
/// （从而估算行高 <= max_lines * font_pt * 1.45 + 8，严格低于 360pt 上限、绝不被 customHeight 截字）。
/// 二分查找在当前列宽估算下恰好不超过 max_lines 的最大字符数切点，按 UTF-8 字符边界切分，不丢任何字符。
fn split_text_for_height(text: &str, avail_px: f64, font_pt: f64, max_lines: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }
    let mut rest = text;
    let mut out = Vec::new();
    while !rest.is_empty() {
        if excel_text_lines(rest, avail_px, font_pt) <= max_lines {
            out.push(rest.to_string());
            break;
        }
        let char_starts: Vec<usize> = rest.char_indices().map(|(b, _)| b).collect();
        let n_chars = char_starts.len();
        if n_chars <= 1 {
            out.push(rest.to_string());
            break;
        }
        let mut lo = 1usize;
        let mut hi = n_chars - 1;
        let mut best = 1usize;
        while lo <= hi {
            let mid = (lo + hi) / 2;
            let byte_end = char_starts[mid];
            if excel_text_lines(&rest[..byte_end], avail_px, font_pt) <= max_lines {
                best = mid;
                lo = mid + 1;
            } else {
                hi = mid - 1;
            }
        }
        let cut_byte = char_starts[best];
        out.push(rest[..cut_byte].to_string());
        rest = &rest[cut_byte..];
    }
    out
}

/// 统一的 A4 横向可打印页面设置：1 页宽、水平居中、左右 2cm（与 Word 一致）、重复打印抬头与表头、页脚页码。
fn setup_printable_sheet(sheet: &mut rust_xlsxwriter::Worksheet, hdr_row: u32) -> Result<(), String> {
    sheet.set_landscape();
    sheet.set_paper_size(9); // A4
    sheet.set_print_fit_to_pages(1, 0);
    sheet.set_print_center_horizontally(true);
    let cm = |v: f64| v / 2.54;
    sheet.set_margins(cm(2.0), cm(2.0), cm(1.8), cm(1.8), cm(0.8), cm(0.9));
    sheet.set_footer(r#"&C&"仿宋"第 &P 页 / 共 &N 页"#);
    sheet.set_repeat_rows(0, hdr_row).map_err(|e| e.to_string())?;
    Ok(())
}

/// 写入与 Word 版一致的抬头（16pt 加粗居中大标题 + 左单位右日期副标题）与表头行，返回表头所在行号。
fn write_ledger_title_header(
    sheet: &mut rust_xlsxwriter::Worksheet,
    title: &str,
    subtitle: &str,
    headers: &[&str],
    title_fmt: &Format,
    sub_left_fmt: &Format,
    sub_right_fmt: &Format,
    header_fmt: &Format,
) -> Result<u32, String> {
    if title.trim().is_empty() {
        for (col, h) in headers.iter().enumerate() {
            sheet.write_string_with_format(0, col as u16, *h, header_fmt).map_err(|e| e.to_string())?;
        }
        sheet.set_row_height(0, 36.0).map_err(|e| e.to_string())?;
        return Ok(0);
    }
    sheet.merge_range(0, 0, 0, (headers.len() - 1) as u16, title, title_fmt).map_err(|e| e.to_string())?;
    sheet.set_row_height(0, 36.0).map_err(|e| e.to_string())?;
    let s = subtitle.trim();
    if let Some((l, r)) = s.split_once('\t') {
        let right = if r.trim().is_empty() || r.trim() == "—" {
            "日期：—".to_string()
        } else if r.trim().starts_with("日期：") {
            r.trim().to_string()
        } else {
            format!("日期：{}", r.trim())
        };
        sheet.merge_range(1, 0, 1, 7, l.trim(), sub_left_fmt).map_err(|e| e.to_string())?;
        sheet.merge_range(1, 8, 1, 11, &right, sub_right_fmt).map_err(|e| e.to_string())?;
    } else if !s.is_empty() {
        sheet.merge_range(1, 0, 1, 11, s, sub_left_fmt).map_err(|e| e.to_string())?;
    }
    sheet.set_row_height(1, 28.0).map_err(|e| e.to_string())?;
    for (col, h) in headers.iter().enumerate() {
        sheet.write_string_with_format(2, col as u16, *h, header_fmt).map_err(|e| e.to_string())?;
    }
    sheet.set_row_height(2, 38.0).map_err(|e| e.to_string())?;
    Ok(2)
}

fn write_tenant_ledger_xlsx_impl(
    path: &Path,
    title: &str,
    subtitle: &str,
    rows: &[TenantLedgerRow],
    photo_groups: &[TenantPhotoGroup],
    progress: DocProgress<'_>,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    if cancelled() { return Err("导出已取消".into()); }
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

    // 字体字号严格对齐 Word 版台账：大标题 16pt（三号）加粗、副标题与表头 12pt（小四）、正文 10.5pt（五号）仿宋，
    // 边框色与 Word 一致 D0D4DA，全表垂直居中并自动换行。
    let title_fmt = Format::new().set_font_name("仿宋").set_font_size(16.0).set_bold()
        .set_align(rust_xlsxwriter::FormatAlign::Center)
        .set_align(rust_xlsxwriter::FormatAlign::VerticalCenter);
    let sub_left_fmt = Format::new().set_font_name("仿宋").set_font_size(12.0)
        .set_align(rust_xlsxwriter::FormatAlign::Left)
        .set_align(rust_xlsxwriter::FormatAlign::VerticalCenter);
    let sub_right_fmt = Format::new().set_font_name("仿宋").set_font_size(12.0)
        .set_align(rust_xlsxwriter::FormatAlign::Right)
        .set_align(rust_xlsxwriter::FormatAlign::VerticalCenter);
    let header = Format::new()
        .set_font_name("仿宋").set_font_size(12.0)
        .set_bold()
        .set_align(rust_xlsxwriter::FormatAlign::Center)
        .set_align(rust_xlsxwriter::FormatAlign::VerticalCenter)
        .set_text_wrap()
        .set_border(rust_xlsxwriter::FormatBorder::Thin)
        .set_border_color(Color::RGB(0xD0D4DA));
    let body = Format::new()
        .set_font_name("仿宋").set_font_size(10.5)
        .set_align(rust_xlsxwriter::FormatAlign::Center)
        .set_align(rust_xlsxwriter::FormatAlign::VerticalCenter)
        .set_text_wrap()
        .set_border(rust_xlsxwriter::FormatBorder::Thin)
        .set_border_color(Color::RGB(0xD0D4DA));

    let sheet = workbook.add_worksheet();
    sheet.set_name("隐患排查整改台账").map_err(|e| e.to_string())?;
    setup_printable_sheet(sheet, if title.trim().is_empty() { 0 } else { 2 })?;
    let headers = [
        "序号", "部门/院系", "排查时间", "排查项目", "存在的安全隐患", "隐患等级",
        "整改措施", "整改时限", "责任人", "整改处理结果", "销号时间", "备注",
    ];
    for (col, w) in TENANT_LEDGER_XLSX_COL_PX.iter().enumerate() {
        sheet.set_column_width_pixels(col as u16, *w).map_err(|e| e.to_string())?;
    }
    let hdr_row = write_ledger_title_header(
        sheet, title, subtitle, &headers, &title_fmt, &sub_left_fmt, &sub_right_fmt, &header,
    )?;
    // D06：每行数据按各列宽度把长文本拆成若干「主行 + 续行」，所有物理行高都 <= 360pt 上限（不截后半截、
    // 也不超出 Excel 物理行高上限）；续行只在原本超长的列写后续片段，序号等短列留空并照常画边框。
    const BODY_FONT_PT: f64 = 10.5;
    // 22 行 * (10.5*1.45) + 8pt = 342.95pt，距 360pt 拍板上限留有 17pt 余量。
    let max_lines_per_part = (((360.0 - 8.0 - 17.0) / (BODY_FONT_PT * 1.45)).floor() as usize).max(1);
    let mut r_cursor: u32 = hdr_row + 1;
    for row in rows.iter() {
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
        let mut col_chunks: Vec<Vec<String>> = Vec::with_capacity(12);
        let mut num_parts = 1usize;
        for (col, value) in cells.iter().enumerate() {
            let avail = (TENANT_LEDGER_XLSX_COL_PX[col] as f64 - 12.0).max(10.0);
            let parts = split_text_for_height(value, avail, BODY_FONT_PT, max_lines_per_part);
            num_parts = num_parts.max(parts.len());
            col_chunks.push(parts);
        }
        for part_idx in 0..num_parts {
            let part_vals: Vec<String> = (0..12)
                .map(|col| {
                    if part_idx == 0 && col == 0 {
                        cells[0].clone()
                    } else {
                        col_chunks[col].get(part_idx).cloned().unwrap_or_default()
                    }
                })
                .collect();
            for (col, value) in part_vals.iter().enumerate() {
                sheet
                    .write_string_with_format(r_cursor, col as u16, value.as_str(), &body)
                    .map_err(|e| e.to_string())?;
            }
            let refs: Vec<&str> = part_vals.iter().map(|s| s.as_str()).collect();
            sheet.set_row_height(r_cursor, excel_est_row_height(&refs, &TENANT_LEDGER_XLSX_COL_PX, BODY_FONT_PT, 24.0))
                .map_err(|e| e.to_string())?;
            r_cursor += 1;
        }
    }
    sheet.set_freeze_panes(hdr_row + 1, 0).map_err(|e| e.to_string())?;

    // ---- Sheet2：隐患内容与现场照片（与 Word 版第二页同版式）----
    // 结构对齐用户认可的 Word 版第二页：居中大标题（+副标题） → 每户一段「单位名： 序号. 问题 ｜ …」说明
    // + 下面整版宽无边框 3 列照片表（每行 3 张、末行靠左、图片等比最大约 250px、格内居中、单位间留小间距）。
    // 不再有旧「部门/院系 | 存在的安全隐患 | 现场照片」三列硬表格（旧结构右侧大片空白、照片行无框、跨页拆户）。
    let has_tenant_rows = rows.iter().any(|r| !r.tenant.is_empty());
    if !photo_groups.is_empty() || has_tenant_rows {
        use std::collections::BTreeMap;
        let mut thumbs: BTreeMap<String, Vec<(Vec<u8>, u32, u32)>> = BTreeMap::new();
        if !photo_groups.is_empty() {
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
                    collect_ledger_thumbs_with_progress(&g.dir, done_photos, total_photos, progress, cancelled)
                        .into_iter()
                        .map(|(_, data, w, h)| (data, w, h))
                        .collect();
                done_photos += per_group.get(gi).copied().unwrap_or(0);
                if !list.is_empty() {
                    thumbs.entry(g.tenant.clone()).or_default().extend(list);
                }
            }
            if cancelled() { return Err("导出已取消".into()); }
            progress("正在写入台账工作表", total, total);
        }

        // 3 个等宽照片网格列，总宽精确 971px（=Word 版心 14570 twips ≈ 25.7cm，左右各 324/324/323）。
        const S2_COL_PX: [u16; 3] = [324, 324, 323];
        // 对齐 Word `ledger_photo_table` cap = 2_380_000 EMU（约 250 像素、约 6.6cm）：大图缩小、小图不放大。
        const PHOTO_MAX_PX: f64 = 250.0;

        let s2 = workbook.add_worksheet();
        s2.set_name("隐患内容与现场照片").map_err(|e| e.to_string())?;
        // 固定 95% 打印缩放（不用 fitToPage，确保手动分页符 100% 生效）；列宽 971px*0.95 仍远小于版心，横向绝不跨页。
        s2.set_landscape();
        s2.set_paper_size(9);
        s2.set_print_scale(95);
        s2.set_print_center_horizontally(true);
        let cm = |v: f64| v / 2.54;
        s2.set_margins(cm(2.0), cm(2.0), cm(1.8), cm(1.8), cm(0.8), cm(0.9));
        s2.set_footer(r#"&C&"仿宋"第 &P 页 / 共 &N 页"#);

        for (col, w) in S2_COL_PX.iter().enumerate() {
            s2.set_column_width_pixels(col as u16, *w).map_err(|e| e.to_string())?;
        }

        // 每页重复的抬头：大标题 + 副标题（无三列表头行），占高 64pt；无标题时不写抬头。
        let has_hdr = !title.trim().is_empty();
        let mut r: u32 = 0;
        if has_hdr {
            s2.merge_range(0, 0, 0, 2, title, &title_fmt).map_err(|e| e.to_string())?;
            s2.set_row_height(0, 36.0).map_err(|e| e.to_string())?;
            let s = subtitle.trim();
            if let Some((l, rr)) = s.split_once('\t') {
                let right = if rr.trim().is_empty() || rr.trim() == "—" {
                    "日期：—".to_string()
                } else if rr.trim().starts_with("日期：") {
                    rr.trim().to_string()
                } else {
                    format!("日期：{}", rr.trim())
                };
                s2.merge_range(1, 0, 1, 1, l.trim(), &sub_left_fmt).map_err(|e| e.to_string())?;
                s2.write_string_with_format(1, 2, &right, &sub_right_fmt).map_err(|e| e.to_string())?;
            } else if !s.is_empty() {
                s2.merge_range(1, 0, 1, 2, s, &sub_left_fmt).map_err(|e| e.to_string())?;
            }
            s2.set_row_height(1, 28.0).map_err(|e| e.to_string())?;
            s2.set_repeat_rows(0, 1).map_err(|e| e.to_string())?;
            r = 2;
        }

        let para_fmt = Format::new().set_font_name("仿宋").set_font_size(12.0)
            .set_align(rust_xlsxwriter::FormatAlign::Left)
            .set_align(rust_xlsxwriter::FormatAlign::VerticalCenter)
            .set_text_wrap()
            .set_indent(1);

        let cont_fmt = Format::new().set_font_name("仿宋").set_font_size(12.0).set_bold()
            .set_align(rust_xlsxwriter::FormatAlign::Left)
            .set_align(rust_xlsxwriter::FormatAlign::VerticalCenter)
            .set_indent(1);

        // 一页高度预算精确核算：A4 横向纸面高 595.3pt - 上下各 1.8cm 边距（共 102pt）= 493.2pt 纸面净高；
        // 固定 95% 缩放时可容纳未缩放原始行高 493.2/0.95 = 519.2pt；减去每页重复抬头 64pt = 455.2pt；
        // 取 450pt 安全预算（纸面实际占用 450*0.95+64*0.95 = 488.3pt < 493.2pt），确保 Excel 绝不提前自动插页。
        const PAGE_BUDGET_PT: f64 = 450.0;
        const CONT_TITLE_H: f64 = 22.0;

        // 按单位聚合（保持首次出现顺序，编号用全局 row.seq 与 Word 完全一致）。
        let mut order: Vec<String> = Vec::new();
        let mut by_tenant: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for row in rows {
            if row.tenant.is_empty() { continue; }
            let e = by_tenant.entry(row.tenant.clone()).or_default();
            if e.is_empty() { order.push(row.tenant.clone()); }
            e.push(format!("{}. {}", row.seq, bare_problem(row)));
        }

        #[derive(Clone, Copy)]
        struct ScaledImg<'a> { bytes: &'a [u8], w_px: f64, h_px: f64 }
        enum FlowItem<'a> {
            Para { text: String, h: f64, keep_with_first: bool },
            Photos { tenant: String, h: f64, imgs: Vec<ScaledImg<'a>>, is_first: bool },
        }
        impl<'a> FlowItem<'a> {
            fn h(&self) -> f64 {
                match self { Self::Para { h, .. } | Self::Photos { h, .. } => *h }
            }
        }

        // 与 Word 第二页相同的「行级流式排布 + 说明段与首行照片不分离（keepNext）」：
        // 连续把各户说明与照片行往下排满当前页；后续照片行若翻页，在新页先补一行加粗「单位名（续）」再排照片。
        // 不锁整户，杜绝跨页孤行独页或「续页只 1 张照片就留白」的浪费。
        let mut items: Vec<FlowItem<'_>> = Vec::new();
        for tenant in &order {
            let hazards = &by_tenant[tenant];
            let text = format!("{}： {}", tenant, hazards.join(" ｜ "));
            let est_lines = excel_text_lines(&text, 880.0, 12.0) as f64;
            let para_h = (est_lines * 17.5 + 10.0).clamp(32.0, 220.0);

            let mut photo_rows: Vec<(f64, Vec<ScaledImg<'_>>)> = Vec::new();
            if let Some(list) = thumbs.get(tenant) {
                for chunk in list.chunks(3) {
                    let mut imgs = Vec::new();
                    let mut max_h = 0.0f64;
                    for (bytes, w, h) in chunk.iter() {
                        // 压缩时已返回编码后 JPEG 的精确像素宽高（与 JPEG SOF / Image 探测结果一致），
                        // 直接复用，避免仅为读尺寸调用 Image::new_from_buffer 把整张 JPEG 再深拷一份。
                        let iw = f64::from(*w).max(1.0);
                        let ih = f64::from(*h).max(1.0);
                        let s = (PHOTO_MAX_PX / iw).min(PHOTO_MAX_PX / ih).min(1.0);
                        let w_px = iw * s;
                        let h_px = ih * s;
                        max_h = max_h.max(h_px);
                        imgs.push(ScaledImg { bytes: bytes.as_slice(), w_px, h_px });
                    }
                    // 上下各 3px 边距（y_off=3，行像素高=max_h+6），图片完整落在自己行内不跨行。
                    let row_h_pt = ((max_h + 6.0) * 0.75).max(24.0);
                    photo_rows.push((row_h_pt, imgs));
                }
            }

            let has_photos = !photo_rows.is_empty();
            items.push(FlowItem::Para { text, h: para_h, keep_with_first: has_photos });
            for (i, (h, imgs)) in photo_rows.into_iter().enumerate() {
                items.push(FlowItem::Photos { tenant: tenant.clone(), h, imgs, is_first: i == 0 });
            }
        }

        let mut page_used_pt = 0.0;
        let mut page_breaks: Vec<u32> = Vec::new();

        for (i, item) in items.iter().enumerate() {
            match item {
                FlowItem::Para { text: t, h, keep_with_first } => {
                    // keepNext 预检：把「说明段 + 首行照片」作为一体判断当前页能否放下，放不下一起换页。
                    let need_h = if *keep_with_first {
                        *h + items.get(i + 1).map(|n| n.h()).unwrap_or(0.0)
                    } else { *h };
                    if page_used_pt > 0.0 && page_used_pt + need_h > PAGE_BUDGET_PT {
                        page_breaks.push(r);
                        page_used_pt = 0.0;
                    }
                    s2.merge_range(r, 0, r, 2, t, &para_fmt).map_err(|e| e.to_string())?;
                    s2.set_row_height(r, *h).map_err(|e| e.to_string())?;
                    page_used_pt += *h;
                    r += 1;
                }
                FlowItem::Photos { tenant, h, imgs, is_first } => {
                    if *is_first {
                        // 首行照片已随上一行说明段做过同页预检，必定同页写出。
                        if page_used_pt + *h > PAGE_BUDGET_PT {
                            // 极端兜底（正常不会进入）：换页同时补「（续）」归属标题。
                            page_breaks.push(r);
                            page_used_pt = 0.0;
                            let cont = format!("{tenant}（续）");
                            s2.merge_range(r, 0, r, 2, &cont, &cont_fmt).map_err(|e| e.to_string())?;
                            s2.set_row_height(r, CONT_TITLE_H).map_err(|e| e.to_string())?;
                            page_used_pt += CONT_TITLE_H;
                            r += 1;
                        }
                    } else if page_used_pt > 0.0 && page_used_pt + *h > PAGE_BUDGET_PT {
                        // 后续照片行跨页：在新页顶部先写「单位名（续）」标题，再写这一整行照片。
                        page_breaks.push(r);
                        page_used_pt = 0.0;
                        let cont = format!("{tenant}（续）");
                        s2.merge_range(r, 0, r, 2, &cont, &cont_fmt).map_err(|e| e.to_string())?;
                        s2.set_row_height(r, CONT_TITLE_H).map_err(|e| e.to_string())?;
                        page_used_pt += CONT_TITLE_H;
                        r += 1;
                    }
                    s2.set_row_height(r, *h).map_err(|e| e.to_string())?;
                    for (k, si) in imgs.iter().enumerate() {
                        let x_off = ((S2_COL_PX[k] as f64 - si.w_px) / 2.0).round().max(0.0) as u32;
                        let img = rust_xlsxwriter::Image::new_from_buffer(si.bytes).map_err(|e| e.to_string())?;
                        let scale_w = (si.w_px / img.width().max(1.0)) * img.width_dpi() / 96.0;
                        let scale_h = (si.h_px / img.height().max(1.0)) * img.height_dpi() / 96.0;
                        let img = img.set_scale_width(scale_w).set_scale_height(scale_h);
                        s2.insert_image_with_offset(r, k as u16, &img, x_off, 3).map_err(|e| e.to_string())?;
                    }
                    page_used_pt += *h;
                    r += 1;
                }
            }
        }

        if !page_breaks.is_empty() {
            s2.set_page_breaks(&page_breaks).map_err(|e| e.to_string())?;
        }
        s2.set_freeze_panes(if has_hdr { 2 } else { 0 }, 0).map_err(|e| e.to_string())?;
    }

    if cancelled() { return Err("导出已取消".into()); }
    atomic_write(path, |tmp| workbook.save(tmp).map_err(|e| format!("保存 Excel 失败：{e}")))
}

const FS_FONT: &str = "仿宋";
/// 校园 12 列横版 A4 版心宽：16838 - 2cm(1134) × 2 = 14570 twips（对齐旧版 ledger_docgen.rs）。
const TENANT_LEDGER_CONTENT_W: u32 = 14570;

/// 旧版 `ledger_docgen.rs` `column_widths()` 的 12 列宽度：固定列按旧版留白，
/// 「存在的安全隐患」与「整改措施」平分剩余宽度，总和严格 = 14570。
fn tenant_ledger_widths() -> [u32; 12] {
    const FIXED: u32 = 700 + 1300 + 1300 + 1200 + 660 + 1300 + 940 + 940 + 1300 + 700;
    let main = (TENANT_LEDGER_CONTENT_W - FIXED) / 2;
    [700, 1300, 1300, 1200, main, 660, main, 1300, 940, 940, 1300, 700]
}

/// 校园 12 列台账专用样式表：全文默认仿宋，不含宋体（不影响 9 列台账与其他报告）。
const FS_STYLES: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:docDefaults><w:rPrDefault><w:rPr><w:rFonts w:ascii="仿宋" w:eastAsia="仿宋" w:hAnsi="仿宋"/><w:sz w:val="21"/><w:szCs w:val="21"/></w:rPr></w:rPrDefault>
<w:pPrDefault><w:pPr><w:spacing w:line="240" w:lineRule="auto"/></w:pPr></w:pPrDefault></w:docDefaults>
<w:style w:type="paragraph" w:default="1" w:styleId="Normal"><w:name w:val="Normal"/></w:style>
</w:styles>"#;

fn fs_rpr(size: u32, bold: bool) -> String {
    let b = if bold { "<w:b/>" } else { "" };
    format!(
        r#"<w:rPr><w:rFonts w:ascii="{FS_FONT}" w:eastAsia="{FS_FONT}" w:hAnsi="{FS_FONT}"/>{b}<w:sz w:val="{size}"/><w:szCs w:val="{size}"/></w:rPr>"#
    )
}

fn fs_run_xml(text: &str, size: u32, bold: bool) -> String {
    format!(
        r#"<w:r>{}<w:t xml:space="preserve">{}</w:t></w:r>"#,
        fs_rpr(size, bold),
        xml_escape(text)
    )
}

/// 仿宋段落（仅校园 12 列台账使用；pPr 子元素顺序符合 CT_PPr：spacing → jc）。
fn fs_para(text: &str, size: u32, bold: bool, align: &str, before: u32, after: u32) -> String {
    let jc = if align.is_empty() { String::new() } else { format!(r#"<w:jc w:val="{align}"/>"#) };
    format!(
        r#"<w:p><w:pPr><w:spacing w:before="{before}" w:after="{after}" w:line="240" w:lineRule="auto"/>{jc}</w:pPr>{}</w:p>"#,
        fs_run_xml(text, size, bold)
    )
}

/// 副标题：小四仿宋，左空 4 格「单位：项目」，右对齐制表位落「日期：...」，行尾再空 4 格。
/// 支持 `单位：X\t2026年12月1日`（export.rs 传入格式）、`单位：X\t日期：...`，以及无 tab 的旧文本。
fn fs_subtitle_para(subtitle: &str) -> String {
    let s = subtitle.trim();
    if s.is_empty() {
        return String::new();
    }
    let (left, right) = if let Some((l, r)) = s.split_once('\t') {
        let l = l.trim();
        let r = r.trim();
        let right = if r.is_empty() || r == "—" {
            "日期：—".to_string()
        } else if r.starts_with("日期：") {
            r.to_string()
        } else {
            format!("日期：{r}")
        };
        (l.to_string(), right)
    } else if let Some(idx) = s.find("日期：") {
        let l = s[..idx].trim_end_matches([' ', '\u{3000}']);
        (l.to_string(), s[idx..].to_string())
    } else {
        (s.to_string(), "日期：—".to_string())
    };
    let ind = 4 * 240;
    let tab_pos = TENANT_LEDGER_CONTENT_W - ind;
    format!(
        r#"<w:p><w:pPr><w:tabs><w:tab w:val="right" w:pos="{tab_pos}"/></w:tabs><w:spacing w:before="120" w:after="240" w:line="240" w:lineRule="auto"/><w:ind w:left="{ind}" w:right="{ind}"/><w:jc w:val="left"/></w:pPr>{left}<w:r>{rpr}<w:tab/></w:r>{right}</w:p>"#,
        left = fs_run_xml(&left, 24, false),
        right = fs_run_xml(&right, 24, false),
        rpr = fs_rpr(24, false),
    )
}

fn cell_size(text: &str, width: u32, bold: bool, size: u32) -> String {
    let b = if bold { "<w:b/>" } else { "" };
    format!(
        r#"<w:tc><w:tcPr><w:tcW w:w="{width}" w:type="dxa"/><w:vAlign w:val="center"/></w:tcPr><w:p><w:pPr><w:spacing w:before="40" w:after="40" w:line="240" w:lineRule="auto"/><w:jc w:val="center"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="仿宋" w:eastAsia="仿宋" w:hAnsi="仿宋"/><w:sz w:val="{size}"/><w:szCs w:val="{size}"/>{b}</w:rPr><w:t xml:space="preserve">{}</w:t></w:r></w:p></w:tc>"#,
        xml_escape(text)
    )
}

/// 12 列台账表格（首页与无照片版共用）：tblW / tblGrid / tcW 全部使用新列宽，总和 14570。
fn tenant_ledger_table(rows: &[TenantLedgerRow], header_font: u32, body_font: u32) -> String {
    let widths = tenant_ledger_widths();
    let total_w: u32 = widths.iter().sum();
    let headers = [
        "序号", "部门/院系", "排查时间", "排查项目", "存在的安全隐患", "隐患等级",
        "整改措施", "整改时限", "责任人", "整改处理结果", "销号时间", "备注",
    ];
    let borders = r#"<w:tblBorders><w:top w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/><w:left w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/><w:bottom w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/><w:right w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/><w:insideH w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/><w:insideV w:val="single" w:sz="4" w:space="0" w:color="D0D4DA"/></w:tblBorders>"#;
    let mut out = String::new();
    out.push_str(&format!(
        r#"<w:tbl><w:tblPr><w:tblW w:w="{total_w}" w:type="dxa"/><w:jc w:val="center"/><w:tblInd w:w="0" w:type="dxa"/>{borders}<w:tblLayout w:type="fixed"/><w:tblCellMar><w:top w:w="0" w:type="dxa"/><w:left w:w="105" w:type="dxa"/><w:bottom w:w="0" w:type="dxa"/><w:right w:w="105" w:type="dxa"/></w:tblCellMar></w:tblPr><w:tblGrid>"#
    ));
    for w in widths {
        out.push_str(&format!(r#"<w:gridCol w:w="{w}"/>"#));
    }
    out.push_str("</w:tblGrid>");
    out.push_str(r#"<w:tr><w:trPr><w:cantSplit/><w:trHeight w:val="760" w:hRule="atLeast"/><w:tblHeader/></w:trPr>"#);
    for (i, h) in headers.iter().enumerate() {
        out.push_str(&cell_size(h, widths[i], true, header_font));
    }
    out.push_str("</w:tr>");
    for row in rows {
        out.push_str(r#"<w:tr><w:trPr><w:cantSplit/><w:trHeight w:val="460" w:hRule="atLeast"/></w:trPr>"#);
        let cells = [
            row.seq.to_string(), row.dept.clone(), row.date.clone(), row.item.clone(),
            row.hazard.clone(), row.level.clone(), row.measure.clone(), row.deadline.clone(),
            row.owner.clone(), row.result.clone(), row.close_date.clone(), row.remark.clone(),
        ];
        for (i, value) in cells.iter().enumerate() {
            out.push_str(&cell_size(value, widths[i], false, body_font));
        }
        out.push_str("</w:tr>");
    }
    out.push_str("</w:tbl>");
    out
}

fn build_tenant_ledger_document_full(
    title: &str,
    subtitle: &str,
    rows: &[TenantLedgerRow],
    thumbs: &mut std::collections::BTreeMap<String, Vec<(String, Vec<u8>, u32, u32)>>,
) -> (String, Vec<(String, Vec<u8>)>) {
    use std::collections::BTreeMap;
    // 字号对齐旧版 ledger_docgen.rs：标题三号(32)、副标题/表头小四(24)、表体五号(21)，全文仿宋。
    let header_font = 24u32;
    let body_font = 21u32;
    let mut body = String::new();
    let mut media: Vec<(String, Vec<u8>)> = Vec::new();
    body.push_str(&fs_para(title, 32, true, "center", 0, 180));
    body.push_str(&fs_subtitle_para(subtitle));
    body.push_str(&tenant_ledger_table(rows, header_font, body_font));

    // ---- 第二页：按单位连排隐患 + 照片（每行 3 张）----
    body.push_str(r#"<w:p><w:r><w:br w:type="page"/></w:r></w:p>"#);
    body.push_str(&fs_para(title, 32, true, "center", 0, 240));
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
        if gi > 0 { body.push_str(&fs_para("", 6, false, "", 0, 0)); }
        // 单位行：名称： 1.问题 ｜ 2.问题 …（只加一次单位前缀，BUG-015）
        let mut line = format!("{}： ", tenant);
        for (k, row) in group.iter().enumerate() {
            if k > 0 { line.push_str(" ｜ "); }
            line.push_str(&format!("{}. {}", row.seq, bare_problem(row)));
        }
        let keep_next = thumbs.get(tenant).map(|l| !l.is_empty()).unwrap_or(false);
        body.push_str(&fs_paragraph_indent(&line, 24, 4 * 240, keep_next));
        if let Some(list) = thumbs.get_mut(tenant) {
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

/// 带左缩进的仿宋段落（第二页单位行空 4 格用；keepNext 保证单位行与照片表同页）。
fn fs_paragraph_indent(text: &str, size: u32, indent: u32, keep_next: bool) -> String {
    let kn = if keep_next { "<w:keepNext/>" } else { "" };
    format!(
        r#"<w:p><w:pPr>{kn}<w:spacing w:before="0" w:after="120" w:line="240" w:lineRule="auto"/><w:ind w:left="{indent}"/><w:jc w:val="left"/></w:pPr>{}</w:p>"#,
        fs_run_xml(text, size, false)
    )
}

/// 照片表：无边框，每行 3 张，末行 2 张并排靠左。
fn ledger_photo_table(list: &mut [(String, Vec<u8>, u32, u32)], media: &mut Vec<(String, Vec<u8>)>) -> String {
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
    for chunk in list.chunks_mut(PER_ROW) {
        out.push_str("<w:tr>");
        for (_, bytes, iw, ih) in chunk.iter_mut() {
            let rid = media.len() + 1;
            // 所有权转移（mem::take）而非 bytes.clone()：JPEG 缓冲在 thumbs 与 media 之间只保留一份，
            // XML 片段与 media 条目顺序/命名完全不变，保证 docx 输出字节一致。
            media.push((format!("limage{rid}.jpeg"), std::mem::take(bytes)));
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
    let mut body = String::new();
    body.push_str(&fs_para(title, 32, true, "center", 0, 180));
    body.push_str(&fs_subtitle_para(subtitle));
    body.push_str(&tenant_ledger_table(rows, 24, 21));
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
    write_tenant_ledger_docx_cancel(path, title, subtitle, rows, photo_groups, progress, &|| false)
}

/// 校园隐患台账 Word 导出（带取消检查点）。
pub fn write_tenant_ledger_docx_cancel(
    path: &Path,
    title: &str,
    subtitle: &str,
    rows: &[TenantLedgerRow],
    photo_groups: &[TenantPhotoGroup],
    progress: DocProgress<'_>,
    cancelled: &dyn Fn() -> bool,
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
            collect_ledger_thumbs_with_progress(&g.dir, done_photos, total_photos, progress, cancelled)
        {
            list.push((name, data, w, h));
        }
        if cancelled() { return Err("导出已取消".into()); }
        done_photos += per_group.get(gi).copied().unwrap_or(0);
        if !list.is_empty() {
            thumbs.entry(g.tenant.clone()).or_default().extend(list);
        }
    }
    if cancelled() { return Err("导出已取消".into()); }
    progress("正在生成台账文档", total, total);
    let (document_xml, media) = build_tenant_ledger_document_full(title, subtitle, rows, &mut thumbs);
    // thumbs 中的 JPEG 字节已全部移入 media，立即释放剩余元数据外壳，打包阶段只驻留一份图片字节。
    drop(thumbs);
    let content_types = content_types_with_jpeg();
    let doc_rels = doc_rels_with_images(media.len());
    if cancelled() { return Err("导出已取消".into()); }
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
            add("word/styles.xml", FS_STYLES)?;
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

/// 收集并压缩台账照片，逐张回报进度。
/// `base`/`total` 用于把多家的进度拼成全局进度（photo i of N overall）。
fn collect_ledger_thumbs_with_progress(
    dir: &Path,
    done_base: usize,
    total_all: usize,
    progress: DocProgress<'_>,
    cancelled: &dyn Fn() -> bool,
) -> Vec<(String, Vec<u8>, u32, u32)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else { return out };
    let mut names: Vec<String> = entries.flatten().filter_map(|e| {
        let p = e.path();
        if !p.is_file() { return None; }
        let ext = p.extension()?.to_string_lossy().to_ascii_lowercase();
        if !matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "bmp") { return None; }
        let name = p.file_name()?.to_string_lossy().into_owned();
        if name.starts_with('.') { return None; }
        Some(name)
    }).collect();
    // read_dir 顺序由文件系统决定、跨目录创建顺序不稳定：先按字典序预排，再用严格全序自然序排序，
    // 保证 1.jpg / 01.jpg 等自然键并列的文件名也有唯一确定顺序（导出 zip 逐字节可复现）。
    names.sort();
    names.sort_by(|a, b| natural_cmp(a, b));
    for (i, name) in names.iter().enumerate() {
        // 每张照片都报：一家几十张照片时，进度才会持续往前走而不是一跳一大格。
        if total_all > 1 {
            if cancelled() { break; }
            progress(
                &format!("正在压缩照片（{} / {}）：{}", done_base + i + 1, total_all, name),
                done_base + i + 1,
                total_all,
            );
        }
        let src = dir.join(name);
        // BUG-016 修复：统一走 display_portrait_jpeg（含 EXIF 摆正 + 向左转竖 + 标记判断），
        // 与消防/承租 Word 报告、网页缩略图方向完全一致。
        if let Ok((bytes, tw, th)) = display_portrait_jpeg(&src, 2380, 2380, 86) {
            out.push((name.clone(), bytes, tw, th));
        }
    }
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
    // 数字段去前导零后相等（如 01.jpg 与 1.jpg、0 与 00）时用原串字典序决胜：
    // 对任意 a != b 绝不返回 Equal，构成严格全序，消除 sort_by 并列元素的不确定性。
    sa.len().cmp(&sb.len()).then_with(|| a.cmp(b))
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
        add("word/styles.xml", FS_STYLES)?;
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
