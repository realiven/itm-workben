//! 旧版 Word 报告排版（实测记录与承租报告均按 1.x 的 OOXML 版式还原）。
//!
//! 以旧版 `docgen.rs` 为基准移植：
//! - A4 竖版，上 2.0cm / 下 1.8cm / 左右 1.5cm；宋体；
//! - 封面：7 行留白 + 40pt 标题 + 月份 + 红线 + 信息表；
//! - 汇总：卡片式表格（日期 | 名称 | 结论）+ 问题清单；
//! - 总览：全楼 × 系统状态矩阵（✓ / ▲ / —）；
//! - 明细：卡片 + 系统状态逐行 + 异常明细 + 处理情况 + 同表照片（4 张/行）；
//! - 页眉页脚：右上标题 + 页码 / 页数。
//!
//! 图片使用 `image` crate 生成缩略图：先按 EXIF Orientation 摆正，若摆正后宽 > 高（横图）
//! 则向左旋转 90°（`rotate270`）转竖版；只旋转/等比缩放，不裁剪、不丢画面。
//! 与 `crate::standard_portrait_rgba` / 台账缩略图保持同一方向口径。

use std::io::Write;
use std::path::{Path, PathBuf};

use zip::write::SimpleFileOptions;

/// 报告导出进度回调：(阶段说明, 已处理数, 总数)。
/// 照片压缩是导出里最慢的一段（每张都要解码、摆正、缩放、重新编码），需要逐步回报。
pub type ReportProgress<'a> = &'a mut dyn FnMut(&str, usize, usize);

// ==================== 版式常量 ====================

const PAGE_W: u32 = 11906;
const PAGE_H: u32 = 16838;
const MARGIN_TOP: u32 = 1134;
const MARGIN_BOTTOM: u32 = 1020;
const MARGIN_LEFT: u32 = 850;
const MARGIN_RIGHT: u32 = 850;
const CONTENT_W: u32 = PAGE_W - MARGIN_LEFT - MARGIN_RIGHT;
const TBL_IND: u32 = 285;
const TABLE_W: u32 = CONTENT_W - TBL_IND * 2;

const FONT: &str = "宋体";
const HEAD_BG: &str = "E8EEF6";
const INK: &str = "1F2328";
const RULE: &str = "D6DCE4";
const ACCENT: &str = "A8322D";

/// 报告里照片占位框（EMU）：每张照片在这个框内按原比例放置，不裁剪。
const IMG_W: u32 = 1_440_000;
const IMG_H: u32 = 1_920_000;
/// 缩略图按宽 900px 生成（200ppi 下清晰）。
const EMBED_THUMB_WIDTH: u32 = 450;
const EMBED_THUMB_HEIGHT: u32 = 1_200;
/// 报告内嵌缩略图专用缓存前缀：以 `.rpt-embed-` 开头且前缀内不含 `_`，
/// 绝不会命中 `photosync::purge_thumb_cache` / `photo_store::purge_thumb_cache` 的 `{stem}_w*` 通配，
/// 也不与网页端 `{stem}_w450.jpg`、`{stem}_w900.jpg` 等缩略图缓存互踩。
/// 完整缓存名为 `{EMBED_CACHE_PREFIX}{完整文件名SHA256前16hex}_{len}_{mtime}.jpg`。
const EMBED_CACHE_PREFIX: &str = ".rpt-embed-";
/// 旧版报告缓存后缀（仅用于顺手清理历史遗留的旧 `_w900rpt_` 缓存文件，新缓存不再使用该命名）。
const EMBED_LEGACY_CACHE_SUFFIX: &str = "_w900rpt";

// ==================== 数据模型 ====================

#[derive(Clone, Debug, Default)]
pub struct ReportSystem {
    pub name: String,
    pub ok: bool,
    /// 该系统的异常条目（已合并为文本）。
    pub findings: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ReportBuilding {
    pub name: String,
    pub date: String,
    pub date_note: String,
    pub systems: Vec<ReportSystem>,
    pub handling: String,
    /// 照片目录（`photos/<项目>/<月份>/<楼栋>`）。
    pub photo_dir: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct ReportTenant {
    pub name: String,
    pub date: String,
    pub status: String,
    pub problems: Vec<String>,
    pub advice: String,
    pub photo_dir: PathBuf,
    /// 已从基础信息删除、仅保留历史记录的单位。
    pub removed: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ReportMeta {
    pub title: String,
    pub month_label: String,
    pub subtitle: String,
    /// 封面信息表（标签, 值）。
    pub cover_rows: Vec<(String, String)>,
}

pub const TENANT_REPORT_DEFAULT_TITLE: &str = "承租单位消防安全月检查汇总报告";

/// 旧版承租报告模板（`data/tenant_report_template.json` 或
/// `data/tenant_report_templates/<项目名>.json`）解析后的配置。
///
/// 旧版界面早已移除模板编辑入口，但导出仍会读取这两处模板文件；新版导出保持同样口径。
#[derive(Clone, Debug)]
pub struct TenantReportOptions {
    pub title: String,
    /// 空则回落到封面信息里的检查单位。
    pub unit: String,
    /// 空则回落到封面信息里的检查人员。
    pub staff: String,
    /// 空则自动生成统计说明；支持 `{项目名称}` 等占位符。
    pub intro: String,
    /// 异常户没有可用整改建议且未发现问题时使用的默认建议。
    pub default_advice: String,
    /// 结尾说明：默认空（不输出「本报告由…自动生成」字样）；空字符串不输出该段，非空自定义文案仍正常输出。
    pub closing: String,
    pub include_photos: bool,
}

impl Default for TenantReportOptions {
    fn default() -> Self {
        Self {
            title: TENANT_REPORT_DEFAULT_TITLE.to_string(),
            unit: String::new(),
            staff: String::new(),
            intro: String::new(),
            default_advice: String::new(),
            closing: String::new(),
            include_photos: true,
        }
    }
}

// ==================== 文档构建器 ====================

struct Doc {
    body: String,
}

impl Doc {
    fn new() -> Self {
        Self { body: String::new() }
    }
}

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' | '\n' | '\r' => out.push(ch),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn run(text: &str, size: u32, bold: bool, color: &str) -> String {
    let b = if bold { "<w:b/>" } else { "" };
    let c = if color.is_empty() {
        String::new()
    } else {
        format!(r#"<w:color w:val="{color}"/>"#)
    };
    format!(
        r#"<w:r><w:rPr><w:rFonts w:ascii="{FONT}" w:eastAsia="{FONT}" w:hAnsi="{FONT}"/>{b}{c}<w:sz w:val="{size}"/><w:szCs w:val="{size}"/></w:rPr><w:t xml:space="preserve">{}</w:t></w:r>"#,
        esc(text)
    )
}

/// 卡片内的多行文本：用 `<w:br/>` 换行，而不是把 `\n` 直接塞进 `<w:t>`
/// （Word 会忽略 `<w:t>` 里的换行，把多行挤成一行）。
/// 每个 `<w:t>` 内仍不含原始换行，保持既有断言成立。
fn runs(text: &str, size: u32, bold: bool, color: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::new();
    for (i, line) in normalized.split('\n').enumerate() {
        if i > 0 {
            out.push_str(r#"<w:r><w:br/></w:r>"#);
        }
        out.push_str(&run(line, size, bold, color));
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn para(
    doc: &mut Doc,
    text: &str,
    size: u32,
    bold: bool,
    align: &str,
    color: &str,
    before: u32,
    after: u32,
) {
    let jc = if align.is_empty() {
        String::new()
    } else {
        format!(r#"<w:jc w:val="{align}"/>"#)
    };
    for (i, line) in text.split('\n').enumerate() {
        let last = text.split('\n').count().saturating_sub(1);
        doc.body.push_str(&format!(
            r#"<w:p><w:pPr><w:spacing w:before="{}" w:after="{}"/>{jc}</w:pPr>{}</w:p>"#,
            if i == 0 { before } else { 0 },
            if i == last { after } else { 0 },
            run(line, size, bold, color)
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn para_first_line(
    doc: &mut Doc,
    text: &str,
    size: u32,
    align: &str,
    first_line: u32,
    before: u32,
    after: u32,
) {
    let jc = if align.is_empty() {
        String::new()
    } else {
        format!(r#"<w:jc w:val="{align}"/>"#)
    };
    for line in text.split('\n') {
        doc.body.push_str(&format!(
            r#"<w:p><w:pPr><w:spacing w:before="{before}" w:after="{after}"/><w:ind w:firstLine="{first_line}"/>{jc}</w:pPr>{}</w:p>"#,
            run(line, size, false, "")
        ));
    }
}

fn page_break(doc: &mut Doc) {
    doc.body.push_str(
        r#"<w:p><w:pPr><w:pageBreakBefore/><w:spacing w:before="0" w:after="0" w:line="20" w:lineRule="exact"/><w:rPr><w:sz w:val="2"/><w:szCs w:val="2"/></w:rPr></w:pPr></w:p>"#,
    );
}

fn section_title(doc: &mut Doc, text: &str) {
    doc.body.push_str(&format!(
        r#"<w:p><w:pPr><w:pBdr><w:bottom w:val="single" w:sz="6" w:space="6" w:color="{RULE}"/></w:pBdr><w:spacing w:before="0" w:after="220" w:line="240" w:lineRule="auto"/><w:jc w:val="center"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="{FONT}" w:eastAsia="{FONT}" w:hAnsi="{FONT}"/><w:b/><w:color w:val="{INK}"/><w:spacing w:val="40"/><w:sz w:val="32"/><w:szCs w:val="32"/></w:rPr><w:t xml:space="preserve">{}</w:t></w:r></w:p>"#,
        esc(text)
    ));
}

fn accent_rule(doc: &mut Doc, width: u32) {
    doc.body.push_str(&format!(
        r#"<w:tbl><w:tblPr><w:tblW w:w="{width}" w:type="dxa"/><w:jc w:val="center"/><w:tblBorders><w:top w:val="single" w:sz="12" w:space="0" w:color="{ACCENT}"/><w:left w:val="nil"/><w:bottom w:val="nil"/><w:right w:val="nil"/><w:insideH w:val="nil"/><w:insideV w:val="nil"/></w:tblBorders><w:tblLayout w:type="fixed"/><w:tblCellMar><w:top w:w="0" w:type="dxa"/><w:left w:w="0" w:type="dxa"/><w:bottom w:w="0" w:type="dxa"/><w:right w:w="0" w:type="dxa"/></w:tblCellMar></w:tblPr><w:tblGrid><w:gridCol w:w="{width}"/></w:tblGrid><w:tr><w:trPr><w:cantSplit/><w:trHeight w:val="0" w:hRule="exact"/></w:trPr><w:tc><w:tcPr><w:tcW w:w="{width}" w:type="dxa"/></w:tcPr><w:p><w:pPr><w:spacing w:before="0" w:after="0" w:line="20" w:lineRule="exact"/></w:pPr></w:p></w:tc></w:tr></w:tbl>"#
    ));
}

fn card_gap(doc: &mut Doc) {
    doc.body.push_str(
        r#"<w:p><w:pPr><w:spacing w:before="0" w:after="16" w:line="20" w:lineRule="exact"/><w:rPr><w:sz w:val="2"/><w:szCs w:val="2"/></w:rPr></w:pPr></w:p>"#,
    );
}

fn row_start(doc: &mut Doc, height: u32, header: bool) {
    doc.body.push_str(&format!(
        "<w:tr><w:trPr><w:cantSplit/><w:trHeight w:val=\"{height}\" w:hRule=\"atLeast\"/>{} </w:trPr>",
        if header { "<w:tblHeader/>" } else { "" }
    ));
}

fn row_end(doc: &mut Doc) {
    doc.body.push_str("</w:tr>");
}

// ==================== 封面 ====================

fn cover_shell(doc: &mut Doc, meta: &ReportMeta) {
    for _ in 0..7 {
        para(doc, "", 21, false, "center", "", 0, 0);
    }
    para(doc, &meta.title, 40, true, "center", "", 200, 200);
    para(
        doc,
        &format!("（{}）", meta.month_label),
        30,
        false,
        "center",
        "6B7280",
        100,
        300,
    );
    accent_rule(doc, 2400);
    para(doc, "", 10, false, "center", "", 0, 420);
    para(doc, &meta.subtitle, 20, false, "center", "6B7280", 200, 400);
    const GAP_TWIPS: u32 = 6112;
    doc.body.push_str(&format!(
        r#"<w:p><w:pPr><w:spacing w:before="0" w:after="0" w:line="{GAP_TWIPS}" w:lineRule="exact"/><w:rPr><w:sz w:val="2"/><w:szCs w:val="2"/></w:rPr></w:pPr></w:p>"#
    ));
    let label_w = 2000u32;
    let value_w = 5000u32;
    let tbl_w = label_w + value_w;
    doc.body.push_str(&format!(
        r#"<w:tbl><w:tblPr><w:tblpPr w:leftFromText="0" w:rightFromText="0" w:vertAnchor="text" w:horzAnchor="margin" w:tblpXSpec="center"/><w:tblW w:w="{tbl_w}" w:type="dxa"/><w:tblBorders><w:top w:val="nil"/><w:left w:val="nil"/><w:bottom w:val="nil"/><w:right w:val="nil"/><w:insideH w:val="nil"/><w:insideV w:val="nil"/></w:tblBorders><w:tblLayout w:type="fixed"/></w:tblPr><w:tblGrid><w:gridCol w:w="{label_w}"/><w:gridCol w:w="{value_w}"/></w:tblGrid>"#
    ));
    for (k, v) in &meta.cover_rows {
        let v = if v.trim().is_empty() { "—" } else { v.as_str() };
        doc.body.push_str(&format!(
            r#"<w:tr><w:trPr><w:cantSplit/></w:trPr><w:tc><w:tcPr><w:tcW w:w="{label_w}" w:type="dxa"/><w:vAlign w:val="center"/></w:tcPr><w:p><w:pPr><w:spacing w:before="80" w:after="80" w:line="240" w:lineRule="auto"/><w:jc w:val="left"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="{FONT}" w:eastAsia="{FONT}" w:hAnsi="{FONT}"/><w:sz w:val="28"/><w:szCs w:val="28"/></w:rPr><w:t xml:space="preserve">{}：</w:t></w:r></w:p></w:tc><w:tc><w:tcPr><w:tcW w:w="{value_w}" w:type="dxa"/><w:vAlign w:val="center"/></w:tcPr><w:p><w:pPr><w:spacing w:before="80" w:after="80" w:line="240" w:lineRule="auto"/><w:jc w:val="left"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="{FONT}" w:eastAsia="{FONT}" w:hAnsi="{FONT}"/><w:sz w:val="28"/><w:szCs w:val="28"/></w:rPr><w:t xml:space="preserve">{}</w:t></w:r></w:p></w:tc></w:tr>"#,
            esc(k),
            esc(v)
        ));
    }
    doc.body.push_str("</w:tbl>");
}

// ==================== 卡片（汇总 / 明细共用） ====================

struct CardSection {
    label: String,
    body: String,
    /// 本节上方是否保留浅灰分隔线（标题下第一行、处理情况行保留）。
    top_line: bool,
}

struct SummaryRow {
    date: String,
    name: String,
    name_note: String,
    /// 日期下方的补测说明（灰色小字）；没有补测就为空串。
    date_note: String,
    verdict: String,
    verdict_color: &'static str,
    verdict_icon: &'static str,
    verdict_icon_color: &'static str,
    problems: Vec<String>,
    problems_label: &'static str,
    handle: String,
}

fn cell_para(
    text: &str,
    size: u32,
    bold: bool,
    color: &str,
    align: &str,
    before: u32,
    after: u32,
) -> String {
    format!(
        r#"<w:p><w:pPr><w:spacing w:before="{before}" w:after="{after}" w:line="240" w:lineRule="auto"/><w:jc w:val="{align}"/></w:pPr>{}</w:p>"#,
        run(text, size, bold, color)
    )
}

fn section_label_para(label: &str) -> String {
    format!(
        r#"<w:p><w:pPr><w:spacing w:before="10" w:after="12" w:line="240" w:lineRule="auto"/><w:jc w:val="left"/></w:pPr>{}</w:p>"#,
        run(label, 21, false, INK)
    )
}

fn card_plain_para(runs: &str, before: u32, after: u32) -> String {
    format!(
        r#"<w:p><w:pPr><w:spacing w:before="{before}" w:after="{after}" w:line="240" w:lineRule="auto"/><w:jc w:val="left"/></w:pPr>{runs}</w:p>"#
    )
}

/// 卡片右侧的条目段：圆点/图标在左，正文悬挂缩进，
/// 换行后正文与首行正文左对齐。全部使用段落缩进，不使用制表位。
fn card_item_para(runs: &str, before: u32, after: u32) -> String {
    format!(
        r#"<w:p><w:pPr><w:spacing w:before="{before}" w:after="{after}" w:line="240" w:lineRule="auto"/><w:ind w:left="200" w:hanging="200"/><w:jc w:val="left"/></w:pPr>{runs}</w:p>"#
    )
}

/// 汇总卡片的正文各节：发现问题 + 处理情况。
fn summary_sections(row: &SummaryRow) -> Vec<CardSection> {
    let bullet = || run("· ", 21, false, "6B7280");
    // 异常描述/处理情况可能分多行填写：用 <w:br/> 保留换行。
    let item = |s: &str| format!("{}{}", bullet(), runs(s, 21, false, INK));

    let problems_body = if row.problems.is_empty() {
        // 「无」也带圆点，与其它卡片的问题条目在同一列对齐。
        card_item_para(&item("无"), 12, 12)
    } else {
        row.problems
            .iter()
            .enumerate()
            .map(|(i, p)| card_item_para(&item(p), if i == 0 { 10 } else { 12 }, 12))
            .collect::<String>()
    };

    let mut sections = vec![CardSection {
        label: row.problems_label.to_string(),
        body: problems_body,
        top_line: true,
    }];
    if !row.handle.is_empty() {
        sections.push(CardSection {
            label: "处理情况：".to_string(),
            body: card_item_para(&item(&row.handle), 10, 20),
            top_line: true,
        });
    }
    sections
}

fn summary_table(doc: &mut Doc, rows: &[SummaryRow], media: &mut Vec<MediaItem>) {
    for (i, row) in rows.iter().enumerate() {
        if i > 0 {
            card_gap(doc);
        }
        let sections = summary_sections(row);
        card_block(doc, row, &sections, None, media);
    }
}

/// 单个卡片：外框 + 标题行（日期 | 名称 | 结论）+ 正文各节（+ 可选照片行）。
fn card_block(
    doc: &mut Doc,
    row: &SummaryRow,
    sections: &[CardSection],
    photos: Option<&Path>,
    media: &mut Vec<MediaItem>,
) {
    let col = TABLE_W / 12;
    let widths = [col; 12];
    let header_cols = [col * 4; 3];

    doc.body.push_str(&format!(
        r#"<w:tbl><w:tblPr><w:tblW w:w="{TABLE_W}" w:type="dxa"/><w:jc w:val="center"/><w:tblInd w:w="0" w:type="dxa"/><w:tblBorders><w:top w:val="single" w:sz="6" w:space="0" w:color="{RULE}"/><w:left w:val="single" w:sz="6" w:space="0" w:color="{RULE}"/><w:bottom w:val="single" w:sz="6" w:space="0" w:color="{RULE}"/><w:right w:val="single" w:sz="6" w:space="0" w:color="{RULE}"/><w:insideH w:val="single" w:sz="4" w:space="0" w:color="E9EDF2"/><w:insideV w:val="none" w:sz="0" w:space="0" w:color="auto"/></w:tblBorders><w:tblLayout w:type="fixed"/><w:tblCellMar><w:top w:w="0" w:type="dxa"/><w:left w:w="120" w:type="dxa"/><w:bottom w:w="0" w:type="dxa"/><w:right w:w="120" w:type="dxa"/></w:tblCellMar></w:tblPr><w:tblGrid>{}</w:tblGrid>"#,
        widths.iter().map(|w| format!(r#"<w:gridCol w:w="{w}"/>"#)).collect::<String>()
    ));

    // 标题行：日期 | 名称 | 结论，三栏等宽；日期左对齐，后两格居中。
    row_start(doc, 420, true);
    for (i, span) in header_cols.iter().enumerate() {
        doc.body.push_str(&format!(
            r#"<w:tc><w:tcPr><w:tcW w:w="{w}" w:type="dxa"/><w:gridSpan w:val="4"/><w:tcBorders><w:top w:val="single" w:sz="8" w:space="0" w:color="{RULE}"/></w:tcBorders><w:shd w:val="clear" w:color="auto" w:fill="{HEAD_BG}"/><w:vAlign w:val="center"/></w:tcPr>"#,
            w = span,
        ));
        let para = match i {
            0 => {
                if row.date_note.is_empty() {
                    cell_para(&row.date, 21, true, INK, "left", 40, 40)
                        .replace("<w:pPr>", "<w:pPr><w:keepNext/>")
                } else {
                    format!(
                        r#"<w:p><w:pPr><w:keepNext/><w:spacing w:before="40" w:after="0" w:line="240" w:lineRule="auto"/><w:jc w:val="left"/></w:pPr>{}</w:p><w:p><w:pPr><w:keepNext/><w:spacing w:before="0" w:after="40" w:line="240" w:lineRule="auto"/><w:jc w:val="left"/></w:pPr>{}</w:p>"#,
                        run(&row.date, 21, true, INK),
                        run(&row.date_note, 18, false, "6B7280")
                    )
                }
            }
            1 => {
                let mut name_xml = run(&row.name, 21, true, "");
                if !row.name_note.is_empty() {
                    name_xml.push_str(&run(&row.name_note, 21, false, "6B7280"));
                }
                format!(
                    r#"<w:p><w:pPr><w:keepNext/><w:spacing w:before="40" w:after="40" w:line="240" w:lineRule="auto"/><w:jc w:val="center"/></w:pPr>{name_xml}</w:p>"#
                )
            }
            _ => {
                let icon = if row.verdict_icon.is_empty() {
                    String::new()
                } else {
                    run(&format!("{} ", row.verdict_icon), 21, true, row.verdict_icon_color)
                };
                format!(
                    r#"<w:p><w:pPr><w:keepNext/><w:spacing w:before="40" w:after="40" w:line="240" w:lineRule="auto"/><w:jc w:val="center"/></w:pPr>{icon}{}</w:p>"#,
                    run(&row.verdict, 21, true, row.verdict_color)
                )
            }
        };
        doc.body.push_str(&para);
        doc.body.push_str("</w:tc>");
    }
    row_end(doc);

    // 正文各节：标签格 + 内容格；两格间没有竖线，视觉上仍是同一段。
    for section in sections {
        let top = if section.top_line {
            String::new()
        } else {
            r#"<w:tcBorders><w:top w:val="nil"/></w:tcBorders>"#.to_string()
        };
        row_start(doc, 140, false);
        doc.body.push_str(&format!(
            r#"<w:tc><w:tcPr><w:tcW w:w="{}" w:type="dxa"/><w:gridSpan w:val="2"/>{top}<w:vAlign w:val="top"/></w:tcPr>{}</w:tc>"#,
            col * 2,
            section_label_para(&section.label)
        ));
        doc.body.push_str(&format!(
            r#"<w:tc><w:tcPr><w:tcW w:w="{}" w:type="dxa"/><w:gridSpan w:val="10"/>{top}<w:vAlign w:val="top"/></w:tcPr>{}</w:tc>"#,
            col * 10,
            section.body
        ));
        row_end(doc);
    }

    // 照片（同一张表，一行 4 张；空格保持四列网格）
    let photo_w = col * 3;
    if let Some(dir) = photos {
        let files = list_images(dir);
        for row_photos in files.chunks(4) {
            row_start(doc, 3180, false);
            for i in 0..4 {
                if let Some(src) = row_photos.get(i) {
                    if let Some(thumb) = embed_thumb(src) {
                        let rid = media.len() + 1;
                        let name = format!("image{rid}.jpeg");
                        media.push(MediaItem {
                            name,
                            cache_path: thumb.path.clone(),
                            src_path: thumb.src.clone(),
                        });
                        doc.body.push_str(&photo_cell(photo_w, rid, &thumb));
                        continue;
                    }
                }
                doc.body.push_str(&format!(
                    r#"<w:tc><w:tcPr><w:tcW w:w="{photo_w}" w:type="dxa"/><w:gridSpan w:val="3"/></w:tcPr><w:p/></w:tc>"#
                ));
            }
            row_end(doc);
        }
    }
    doc.body.push_str("</w:tbl>");
}

/// 明细标题条的状态文案：只要有一个系统不是“正常”，标题就不能写“正常”。
fn detail_header_status(any_abn: bool, abn_count: usize) -> (&'static str, &'static str, String) {
    if !any_abn {
        ("✓", "067647", "正常".to_string())
    } else if abn_count > 0 {
        ("·", "B42318", format!("异常 {abn_count} 项"))
    } else {
        ("·", "B42318", "部分异常".to_string())
    }
}

/// 单个系统状态 run：图标 + 「系统：状态」。
fn detail_status_runs(name: &str, ok: bool) -> String {
    let (icon, icon_color, text_color) = if ok {
        ("✓", "067647", INK)
    } else {
        ("·", "B42318", "B42318")
    };
    format!(
        r#"<w:r><w:rPr><w:rFonts w:ascii="{FONT}" w:eastAsia="{FONT}" w:hAnsi="{FONT}"/><w:color w:val="{icon_color}"/><w:sz w:val="21"/><w:szCs w:val="21"/></w:rPr><w:t xml:space="preserve">{icon} </w:t></w:r><w:r><w:rPr><w:rFonts w:ascii="{FONT}" w:eastAsia="{FONT}" w:hAnsi="{FONT}"/><w:color w:val="{text_color}"/><w:sz w:val="21"/><w:szCs w:val="21"/></w:rPr><w:t xml:space="preserve">{name}：{status}</w:t></w:r>"#,
        name = esc(name),
        status = if ok { "正常" } else { "部分异常" }
    )
}

/// 异常明细行：灰色圆点 + 红色系统名（不加粗） + 具体描述。
fn detail_anomaly_runs(system: &str, detail: &str) -> String {
    let head = format!(
        r#"<w:r><w:rPr><w:rFonts w:ascii="{FONT}" w:eastAsia="{FONT}" w:hAnsi="{FONT}"/><w:color w:val="6B7280"/><w:sz w:val="21"/><w:szCs w:val="21"/></w:rPr><w:t xml:space="preserve">· </w:t></w:r><w:r><w:rPr><w:rFonts w:ascii="{FONT}" w:eastAsia="{FONT}" w:hAnsi="{FONT}"/><w:color w:val="{ACCENT}"/><w:sz w:val="21"/><w:szCs w:val="21"/></w:rPr><w:t xml:space="preserve">{}：</w:t></w:r>"#,
        esc(system)
    );
    // 异常描述可能分多行（例如「消火栓压力不足\n水带缺失」），用 <w:br/> 换行。
    format!("{head}{}", runs(detail, 21, false, INK))
}

/// 明细卡片正文各节：检查情况、异常明细、处理情况。
fn detail_sections(
    statuses: &[(String, bool)],
    anomalies: &[(String, String)],
    handle: &str,
) -> Vec<CardSection> {
    let status_body = if statuses.is_empty() {
        card_plain_para(&run("（本月无系统记录）", 21, false, "6B7280"), 10, 12)
    } else {
        statuses
            .iter()
            .enumerate()
            .map(|(i, (name, ok))| {
                card_item_para(
                    &detail_status_runs(name, *ok),
                    if i == 0 { 10 } else { 12 },
                    12,
                )
            })
            .collect::<String>()
    };
    let mut sections = vec![CardSection {
        label: "检查情况：".to_string(),
        body: status_body,
        top_line: true,
    }];

    if !anomalies.is_empty() {
        let body = anomalies
            .iter()
            .enumerate()
            .map(|(i, (sn, detail))| {
                card_item_para(
                    &detail_anomaly_runs(sn, detail),
                    if i == 0 { 10 } else { 12 },
                    12,
                )
            })
            .collect::<String>();
        sections.push(CardSection {
            label: "异常明细：".to_string(),
            body,
            top_line: false,
        });
    }

    if !handle.is_empty() {
        sections.push(CardSection {
            label: "处理情况：".to_string(),
            body: card_item_para(
                &format!(
                    "{}{}",
                    run("· ", 21, false, "6B7280"),
                    runs(handle, 21, false, INK)
                ),
                10,
                20,
            ),
            top_line: true,
        });
    }
    sections
}

/// 报告缩略图及其像素尺寸。
#[derive(Clone)]
struct Thumb {
    /// 磁盘缓存路径（可能被外部并发清理；打包读不到时会按 `src` 当场自愈重生成）。
    path: PathBuf,
    /// 源照片完整路径（缓存失效自愈用，保证永远不会嵌错成别的照片）。
    src: PathBuf,
    w: u32,
    h: u32,
}

/// 待写入 docx 的媒体条目：缓存路径 + 源照片路径。
/// 不长期驻留全部 JPEG 字节到内存，只在打包写 zip 时读一张写一张，缓存丢失时现场重生成。
struct MediaItem {
    name: String,
    cache_path: PathBuf,
    src_path: PathBuf,
}

/// 照片在占位框内按原比例放置（不裁剪）后的 EMU 尺寸。
fn fitted_emu(w: u32, h: u32) -> (u32, u32) {
    let s = (IMG_W as f64 / w as f64).min(IMG_H as f64 / h as f64);
    (
        ((w as f64 * s).round() as u32).max(1),
        ((h as f64 * s).round() as u32).max(1),
    )
}

/// 内嵌图片的 OOXML 片段（`cx × cy` 为 EMU 尺寸）。
fn inline_drawing(rid: usize, media_name: &str, cx: u32, cy: u32) -> String {
    format!(
        r#"<w:r><w:drawing><wp:inline distT="0" distB="0" distL="0" distR="0"><wp:extent cx="{cx}" cy="{cy}"/><wp:effectExtent l="0" t="0" r="0" b="0"/><wp:docPr id="{rid}" name="Picture {rid}"/><wp:cNvGraphicFramePr><a:graphicFrameLocks xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" noChangeAspect="1"/></wp:cNvGraphicFramePr><a:graphic xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:pic xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:nvPicPr><pic:cNvPr id="{rid}" name="{media_name}"/><pic:cNvPicPr><a:picLocks noChangeAspect="1"/></pic:cNvPicPr></pic:nvPicPr><pic:blipFill><a:blip r:embed="rIdPic{rid}"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill><pic:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="{cx}" cy="{cy}"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></pic:spPr></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r>"#
    )
}

/// 实测报告的一个照片格：照片按原比例放在统一占位框内，不裁剪。
fn photo_cell(cell_w: u32, rid: usize, thumb: &Thumb) -> String {
    let (cx, cy) = fitted_emu(thumb.w, thumb.h);
    format!(
        r#"<w:tc><w:tcPr><w:tcW w:w="{cell_w}" w:type="dxa"/><w:gridSpan w:val="3"/><w:tcMar><w:top w:w="0" w:type="dxa"/><w:left w:w="28" w:type="dxa"/><w:bottom w:w="0" w:type="dxa"/><w:right w:w="28" w:type="dxa"/></w:tcMar><w:vAlign w:val="center"/></w:tcPr><w:p><w:pPr><w:spacing w:before="71" w:after="71"/><w:jc w:val="center"/></w:pPr>{}</w:p></w:tc>"#,
        inline_drawing(rid, &format!("image{rid}.jpeg"), cx, cy)
    )
}

// ==================== 实测报告 ====================

fn record_date_parts(date: &str, extra_dates: &[String]) -> (String, String) {
    let main = date.trim().to_string();
    let mut extras: Vec<String> = Vec::new();
    for d in extra_dates {
        let d = d.trim().to_string();
        if !d.is_empty() && d != main && !extras.contains(&d) {
            extras.push(d);
        }
    }
    if extras.is_empty() {
        return (main, String::new());
    }
    let main_year = main.get(0..4).unwrap_or("");
    let same_year = main_year.len() == 4 && main_year.bytes().all(|b| b.is_ascii_digit());
    let shown: Vec<String> = extras
        .iter()
        .map(|d| {
            let same = same_year
                && d.len() == 10
                && d.as_bytes()[4] == b'-'
                && d.get(0..4) == Some(main_year)
                && d.is_ascii();
            if same { d[5..].to_string() } else { d.clone() }
        })
        .collect();
    (main, format!("补测：{}", shown.join("、")))
}

/// 生成「补测：MM-DD」备注文本（与旧版排版一致），供调用方填入 `ReportBuilding::date_note`。
pub fn format_date_note(date: &str, extra_dates: &[String]) -> String {
    record_date_parts(date, extra_dates).1
}

/// 实测记录 Word 报告的导出范围（与旧版导出一致）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportSections {
    /// 全套：汇总 + 总览 + 明细 + 照片。
    All,
    /// 仅汇总：汇总 + 全楼状态总览。
    SummaryOnly,
    /// 仅明细：逐栋明细 + 现场照片。
    DetailOnly,
}

/// 生成实测记录报告（全套）。
pub fn write_fire_report(
    path: &Path,
    meta: &ReportMeta,
    buildings: &[ReportBuilding],
) -> Result<(), String> {
    write_fire_report_sections(path, meta, buildings, ReportSections::All)
}

/// 生成实测记录报告（可指定「全套 / 仅汇总 / 仅明细」，沿用旧版模板）。
pub fn write_fire_report_sections(
    path: &Path,
    meta: &ReportMeta,
    buildings: &[ReportBuilding],
    sections: ReportSections,
) -> Result<(), String> {
    let mut skip = |_: &str, _: usize, _: usize| {};
    write_fire_report_sections_with_progress(path, meta, buildings, sections, &mut skip)
}

/// 与 `write_fire_report_sections` 相同，但回报进度（每栋楼的正文与每批照片）。
pub fn write_fire_report_sections_with_progress(
    path: &Path,
    meta: &ReportMeta,
    buildings: &[ReportBuilding],
    sections: ReportSections,
    progress: ReportProgress<'_>,
) -> Result<(), String> {
    write_fire_report_sections_cancel(path, meta, buildings, sections, progress, &|| false)
}

/// 消防实测报告导出（带取消检查点）：在每个进度节点检查 `cancelled`，取消时立即返回 Err 且不产出半成品。
pub fn write_fire_report_sections_cancel(
    path: &Path,
    meta: &ReportMeta,
    buildings: &[ReportBuilding],
    sections: ReportSections,
    progress: ReportProgress<'_>,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    let include_summary = sections != ReportSections::DetailOnly;
    let include_detail = sections != ReportSections::SummaryOnly;
    let mut doc = Doc::new();
    let mut media = Vec::new();
    if cancelled() { return Err("导出已取消".into()); }
    progress("正在排版封面", 0, 0);
    cover_shell(&mut doc, meta);
    if include_summary {
    // ---- 异常汇总 ----
    let total_abn: usize = buildings
        .iter()
        .map(|b| b.systems.iter().map(|s| s.findings.len()).sum::<usize>())
        .sum();
    let abn_sys = buildings
        .iter()
        .map(|b| b.systems.iter().filter(|s| !s.ok).count())
        .sum::<usize>();
    let affected = buildings
        .iter()
        .filter(|b| b.systems.iter().any(|s| !s.findings.is_empty()))
        .count();
    let mut top: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for b in buildings {
        for s in &b.systems {
            if !s.findings.is_empty() {
                *top.entry(s.name.clone()).or_insert(0) += s.findings.len();
            }
        }
    }
    let mut sorted: Vec<_> = top.into_iter().collect();
    sorted.sort_by_key(|a| std::cmp::Reverse(a.1));
    let top_str = sorted
        .iter()
        .take(3)
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join("、");
    let pname = meta
        .cover_rows
        .first()
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    page_break(&mut doc);
    section_title(&mut doc, "实测记录异常汇总");
    let intro = if total_abn > 0 {
        format!(
            "{}{}消防维保实测中，共发现异常问题{}项，涉及{}个部位，主要涉及{}；各楼栋实测详情及现场照片见“实测记录明细”。",
            meta.month_label, pname, total_abn, affected, top_str
        )
    } else if abn_sys > 0 {
        format!(
            "{}{}消防维保实测中，有{}个系统标记为部分异常，未填写具体异常描述；各楼栋实测详情及现场照片见“实测记录明细”。",
            meta.month_label, pname, abn_sys
        )
    } else {
        format!(
            "{}{}消防维保实测中，各项消防设施运行正常，未发现异常问题。",
            meta.month_label, pname
        )
    };
    para_first_line(&mut doc, &intro, 21, "both", 420, 60, 120);

    // 汇总卡：只列有异常或标记异常的楼栋（与旧版模板一致）
    let mut rows: Vec<SummaryRow> = Vec::new();
    for b in buildings {
        let mut items: Vec<String> = Vec::new();
        let mut abn_sys_count = 0usize;
        for s in &b.systems {
            if !s.ok {
                abn_sys_count += 1;
            }
            let mut descs: Vec<String> = Vec::new();
            for desc in &s.findings {
                if !descs.iter().any(|x| x == desc) {
                    descs.push(desc.clone());
                }
            }
            if !descs.is_empty() {
                items.push(format!("{}：{}", s.name, descs.join("；")));
            }
        }
        if items.is_empty() && abn_sys_count == 0 {
            continue;
        }
        let (date, computed_note) = record_date_parts(&b.date, &[]);
        let date_note = if b.date_note.is_empty() { computed_note } else { b.date_note.clone() };
        let header_date = if date.is_empty() {
            "—".to_string()
        } else {
            format!("实测日期：{date}")
        };
        let count_txt = if items.is_empty() {
            "部分异常".to_string()
        } else {
            // 对齐旧版：按「涉及系统数」计数（每个有异常的系统一条）。
            let system_count: usize = b.systems.iter().filter(|s| !s.findings.is_empty()).count();
            format!("异常 {} 项", system_count.max(1))
        };
        rows.push(SummaryRow {
            date: header_date,
            name: b.name.clone(),
            name_note: String::new(),
            date_note,
            verdict: count_txt,
            verdict_color: "B42318",
            verdict_icon: "·",
            verdict_icon_color: "B42318",
            problems: items,
            problems_label: "异常问题：",
            handle: b.handling.trim().to_string(),
        });
    }
    summary_table(&mut doc, &rows, &mut media);

    // ---- 全楼状态总览 ----
    page_break(&mut doc);
    section_title(&mut doc, "全楼状态总览");
    para_first_line(
        &mut doc,
        "图例：✓ 正常    ▲ 部分异常    — 未检测",
        18,
        "left",
        285,
        0,
        100,
    );
    let mut systems: Vec<String> = Vec::new();
    for b in buildings {
        for s in &b.systems {
            if !systems.contains(&s.name) {
                systems.push(s.name.clone());
            }
        }
    }
    if systems.is_empty() {
        para(&mut doc, "（本月无系统数据）", 21, false, "center", "", 100, 100);
    } else {
        let first_w = 1700u32;
        let sys_w = ((TABLE_W - first_w) / systems.len() as u32).max(1);
        let mut widths = vec![first_w];
        widths.extend(std::iter::repeat_n(sys_w, systems.len()));
        table_start(&mut doc, &widths);
        let n_bld = buildings.len().max(1) as u32;
        let row_h = (11800u32 / n_bld).clamp(320, 440);
        row_start(&mut doc, 440, true);
        cell(&mut doc, first_w, "楼栋", &CellStyle::header());
        for s in &systems {
            cell(&mut doc, sys_w, s, &CellStyle::header());
        }
        row_end(&mut doc);
        for b in buildings {
            row_start(&mut doc, row_h, false);
            cell(&mut doc, first_w, &b.name, &CellStyle::body());
            for name in &systems {
                let (txt, color) = match b.systems.iter().find(|s| &s.name == name) {
                    Some(s) if s.ok => ("✓", "067647"),
                    Some(_) => ("▲", "FF0000"),
                    None => ("—", "6B7280"),
                };
                cell(
                    &mut doc,
                    sys_w,
                    txt,
                    &CellStyle { color: color.to_string(), ..CellStyle::body() },
                );
            }
            row_end(&mut doc);
        }
        table_end(&mut doc);
    }

    }
    if include_detail {
    // ---- 明细照片预热：逐张压缩并实时回报进度，避免几十上百张照片压缩时进度长时间停住不动 ----
    if sections != ReportSections::SummaryOnly {
        let pre_photos: Vec<PathBuf> = buildings.iter()
            .filter(|b| b.photo_dir.is_dir())
            .flat_map(|b| list_images(&b.photo_dir))
            .collect();
        let pre_total = pre_photos.len();
        if pre_total > 0 {
            for (pi, p) in pre_photos.iter().enumerate() {
                if cancelled() { return Err("导出已取消".into()); }
                let fname = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                progress(&format!("正在压缩照片（{}/{}）：{fname}", pi + 1, pre_total), pi + 1, pre_total);
                let _ = embed_thumb(p);
            }
        }
    }
    if cancelled() { return Err("导出已取消".into()); }
    // ---- 明细 ----
    page_break(&mut doc);
    section_title(&mut doc, "实测记录明细");
    let mut need_gap = false;
    let total_buildings = buildings.len();
    for (bi, b) in buildings.iter().enumerate() {
        if need_gap {
            card_gap(&mut doc);
        }
        need_gap = true;
        // 每栋楼一条：楼栋多时（几十栋）这一步也要几十秒，逐步报出来。
        if cancelled() { return Err("导出已取消".into()); }
        progress(
            &format!("正在排版明细（{}/{total_buildings}）：{}", bi + 1, b.name),
            bi,
            total_buildings,
        );
        let (date, computed_note) = record_date_parts(&b.date, &[]);
        let date_note = if b.date_note.is_empty() { computed_note } else { b.date_note.clone() };
        let abn_count: usize = b.systems.iter().map(|s| s.findings.len()).sum();
        let any_bad = b.systems.iter().any(|s| !s.ok);
        let (_icon, status_color, status_text) = detail_header_status(any_bad, abn_count);
        let header = SummaryRow {
            date: if date.is_empty() {
                "—".to_string()
            } else {
                format!("实测日期：{date}")
            },
            name: b.name.clone(),
            name_note: String::new(),
            date_note,
            verdict: status_text,
            verdict_color: status_color,
            verdict_icon: if any_bad { "·" } else { "✓" },
            verdict_icon_color: if any_bad { "B42318" } else { "067647" },
            problems: Vec::new(),
            problems_label: "",
            handle: b.handling.trim().to_string(),
        };
        let statuses: Vec<(String, bool)> = b
            .systems
            .iter()
            .map(|s| (s.name.clone(), s.ok))
            .collect();
        let anomalies: Vec<(String, String)> = b
            .systems
            .iter()
            .filter(|s| !s.findings.is_empty())
            .map(|s| (s.name.clone(), s.findings.join("；")))
            .collect();
        let sections = detail_sections(&statuses, &anomalies, b.handling.trim());
        let photos = if b.photo_dir.is_dir() {
            Some(b.photo_dir.as_path())
        } else {
            None
        };
        card_block(&mut doc, &header, &sections, photos, &mut media);
    }
    card_gap(&mut doc);
    }

    if cancelled() { return Err("导出已取消".into()); }
    progress("正在打包文档", buildings.len(), buildings.len());
    let header = header_xml(&format!("消防设施维保实测记录　｜　{}", meta.month_label));
    write_package(path, &doc, &media, &header)
}

// ==================== 承租报告 ====================

pub fn write_tenant_report(
    path: &Path,
    meta: &ReportMeta,
    tenants: &[ReportTenant],
) -> Result<(), String> {
    write_tenant_report_with_options(path, meta, tenants, &TenantReportOptions::default())
}

pub fn write_tenant_report_with_options(
    path: &Path,
    meta: &ReportMeta,
    tenants: &[ReportTenant],
    options: &TenantReportOptions,
) -> Result<(), String> {
    let mut skip = |_: &str, _: usize, _: usize| {};
    write_tenant_report_with_progress(path, meta, tenants, options, &mut skip)
}

/// 与 `write_tenant_report_with_options` 相同，但回报进度（每家的正文与照片）。
pub fn write_tenant_report_with_progress(
    path: &Path,
    meta: &ReportMeta,
    tenants: &[ReportTenant],
    options: &TenantReportOptions,
    progress: ReportProgress<'_>,
) -> Result<(), String> {
    write_tenant_report_cancel(path, meta, tenants, options, progress, &|| false)
}

/// 承租月检报告导出（带取消检查点）。
pub fn write_tenant_report_cancel(
    path: &Path,
    meta: &ReportMeta,
    tenants: &[ReportTenant],
    options: &TenantReportOptions,
    progress: ReportProgress<'_>,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    let mut doc = Doc::new();
    let mut media = Vec::new();
    if cancelled() { return Err("导出已取消".into()); }
    progress("正在排版封面", 0, 0);
    let checked = tenants.iter().filter(|t| tenant_status(t) != "未检查").count();
    let normal = tenants.iter().filter(|t| tenant_status(t) == "正常").count();
    let abnormal = tenants.iter().filter(|t| tenant_status(t) == "异常").count();
    let removed = tenants.iter().filter(|t| t.removed).count();
    let problems: usize = tenants
        .iter()
        .filter(|t| tenant_status(t) == "异常")
        .map(|t| cleaned_problems(&t.problems).len())
        .sum();
    // 封面「照片数」沿用旧版口径：只统计真正能生成缩略图的照片。
    // 缩略图会缓存在 .thumbs，正文嵌入时直接复用，所以这里压缩一次不会重复浪费时间；
    // 但它是导出里最慢的一段（每张都要解码→摆正→缩放→编码），必须逐步回报进度。
    let photos: usize = if options.include_photos {
        // 只统计实际会进入明细的户：明细跳过未检查户，封面数字不能把它们的照片算进去。
        let all: Vec<PathBuf> = tenants
            .iter()
            .filter(|t| tenant_status(t) != "未检查")
            .flat_map(|t| list_images(&t.photo_dir))
            .collect();
        let total = all.len();
        let mut ok = 0usize;
        for (i, p) in all.iter().enumerate() {
            let fname = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            if cancelled() { return Err("导出已取消".into()); }
            progress(
                &format!("正在压缩照片（{}/{total}）：{fname}", i + 1),
                i + 1,
                total,
            );
            if embed_thumb(p).is_some() {
                ok += 1;
            }
        }
        ok
    } else {
        0
    };
    let subtitle = if removed > 0 {
        format!("共 {} 家承租单位（含 {} 家已移除）", tenants.len(), removed)
    } else {
        format!("共 {} 家承租单位", tenants.len())
    };
    let mut cover_meta = meta.clone();
    if !options.title.trim().is_empty() {
        cover_meta.title = options.title.trim().to_string();
    }
    cover_meta.subtitle = subtitle;
    let mut unit = options.unit.trim().to_string();
    let mut staff = options.staff.trim().to_string();
    if unit.is_empty() {
        if let Some((_, v)) = meta.cover_rows.iter().find(|(k, _)| k == "检查单位") {
            unit = v.trim().to_string();
        } else if let Some((_, v)) = meta.cover_rows.get(1) {
            unit = v.trim().to_string();
        }
    }
    if staff.is_empty() {
        if let Some((_, v)) = meta.cover_rows.iter().find(|(k, _)| k == "检查人员") {
            staff = v.trim().to_string();
        } else if let Some((_, v)) = meta.cover_rows.get(2) {
            staff = v.trim().to_string();
        }
    }
    if let Some(row) = cover_meta.cover_rows.iter_mut().find(|(k, _)| k == "检查单位") {
        row.1 = unit.clone();
    }
    if let Some(row) = cover_meta.cover_rows.iter_mut().find(|(k, _)| k == "检查人员") {
        row.1 = staff.clone();
    }
    cover_shell(&mut doc, &cover_meta);

    // ---- 检查情况汇总 ----
    page_break(&mut doc);
    section_title(&mut doc, "检查情况汇总");
    let pname = meta
        .cover_rows
        .first()
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    let checker = if unit.trim().is_empty() { "我单位" } else { unit.as_str() };
    let mut auto_intro = format!(
        "{}，{}对{}的{}家承租单位开展了消防安全月度检查。",
        meta.month_label,
        checker,
        pname,
        tenants.len()
    );
    if checked == 0 {
        auto_intro.push_str(&format!("本月尚未完成检查，共{}家未检查。", tenants.len()));
    } else {
        auto_intro.push_str(&format!(
            "本次共检查{}家，其中正常{}家，发现问题{}家、问题{}项。",
            checked, normal, abnormal, problems
        ));
        if checked < tenants.len() {
            auto_intro.push_str(&format!("另有{}家未检查。", tenants.len() - checked));
        }
    }
    if removed > 0 {
        auto_intro.push_str(&format!(
            "其中{}家已从基础信息移除，历史记录一并列出。",
            removed
        ));
    }
    if photos > 0 {
        auto_intro.push_str(&format!("现场问题照片{}张附后。", photos));
    }
    let intro = if options.intro.trim().is_empty() {
        auto_intro
    } else {
        let custom = options.intro.trim().to_string();
        let values = [
            ("项目名称", pname.to_string()),
            ("月份", meta.month_label.clone()),
            ("检查单位", unit.to_string()),
            ("承租单位数", tenants.len().to_string()),
            ("检查数", checked.to_string()),
            ("正常数", normal.to_string()),
            ("异常数", abnormal.to_string()),
            ("问题项数", problems.to_string()),
            ("照片数", photos.to_string()),
        ];
        let mut rendered = custom;
        for (key, value) in values {
            rendered = rendered.replace(&format!("{{{key}}}"), &value);
        }
        rendered
    };
    para_first_line(&mut doc, &intro, 21, "both", 420, 60, 120);

    // 逐户汇总表：与实测记录报告同款版式（卡片，3 栏标题 + 发现问题清单）。
    let rows: Vec<SummaryRow> = tenants
        .iter()
        .map(|t| {
            let status = tenant_status(t);
            let date_text = if status == "未检查" || t.date.trim().is_empty() {
                "—".to_string()
            } else {
                t.date.clone()
            };
            let header_date = if date_text == "—" {
                "—".to_string()
            } else {
                format!("检查日期：{date_text}")
            };
            let (verdict, color, icon, icon_color) = match status {
                "正常" => ("正常".to_string(), "067647", "✓", "067647"),
                "异常" => ("有异常".to_string(), "B42318", "·", "B42318"),
                _ => ("未检查".to_string(), "6B7280", "", "6B7280"),
            };
            SummaryRow {
                date: header_date,
                name: t.name.clone(),
                name_note: if t.removed {
                    "（已移除）".to_string()
                } else {
                    String::new()
                },
                date_note: String::new(),
                verdict,
                verdict_color: color,
                verdict_icon: icon,
                verdict_icon_color: icon_color,
                problems: cleaned_problems(&t.problems),
                problems_label: "发现问题：",
                handle: String::new(),
            }
        })
        .collect();
    if cancelled() { return Err("导出已取消".into()); }
    progress("正在排版汇总卡片", 0, tenants.len());
    summary_table(&mut doc, &rows, &mut media);

    // ---- 检查内容、现场照片及整改建议 ----
    // 只有至少一家已检查时才生成明细段（对齐旧版：全未检查时不输出该章节）。
    let has_checked = tenants.iter().any(|t| tenant_status(t) != "未检查");
    if has_checked {
        page_break(&mut doc);
        section_title(&mut doc, "检查内容、现场照片及整改建议");
        para_first_line(
            &mut doc,
            if options.include_photos {
                "以下按承租单位列示检查内容、现场照片及整改建议；正常户照片用于留存检查记录。"
            } else {
                "以下按承租单位列示检查结果、发现问题及整改建议。"
            },
            21,
            "left",
            285,
            0,
            100,
        );
        tenant_detail_section(&mut doc, tenants, options, &mut media, progress, cancelled);
    }
    if !options.closing.trim().is_empty() {
        para(
            &mut doc,
            options.closing.trim(),
            18,
            false,
            "center",
            "6B7280",
            360,
            0,
        );
    }
    if cancelled() { return Err("导出已取消".into()); }
    progress("正在打包文档", tenants.len(), tenants.len());
    let header = header_xml(&format!("承租单位消防安全月检查　｜　{}", meta.month_label));
    write_package(path, &doc, &media, &header)
}

/// 承租单位检查状态（空值按未检查处理）。
fn tenant_status(t: &ReportTenant) -> &str {
    if t.status.is_empty() {
        "未检查"
    } else {
        t.status.as_str()
    }
}

/// 清理问题项：合并连续分隔符（“；；”“、；”）、去掉末尾标点，避免报告里出现叠字标点。
fn clean_problem_text(s: &str) -> String {
    let is_sep = |c: char| matches!(c, '、' | '，' | ',' | '；' | ';' | '。' | '.');
    let mut out = String::new();
    let mut run = 0usize;
    for c in s.trim().chars() {
        if is_sep(c) {
            if run == 0 {
                out.push(c);
            } else if run == 1 {
                out.pop();
                out.push('；');
            }
            run += 1;
        } else {
            run = 0;
            out.push(c);
        }
    }
    out.trim_end_matches(is_sep).trim().to_string()
}

fn cleaned_problems(items: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in items {
        let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
        for line in normalized.split('\n') {
            let p = clean_problem_text(line);
            if !p.is_empty() && !out.iter().any(|q| q == &p) {
                out.push(p);
            }
        }
    }
    out
}

/// 拆分“1. 正文”形式的编号行；不是编号行时返回 None。
fn split_numbered_line(line: &str) -> Option<(&str, &str)> {
    let (num, body) = line.split_once(". ")?;
    if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
        Some((num, body))
    } else {
        None
    }
}

/// 去掉自动建议里的 “1. ” 前缀，避免和项目符号重复。
fn strip_leading_number(line: &str) -> &str {
    split_numbered_line(line)
        .map(|(_, body)| body)
        .unwrap_or(line)
}

/// “标签：正文”段，标签加粗。
fn labeled_text_paragraph(label: &str, text: &str, size: u32, color: &str, after: u32) -> String {
    format!(
        r#"<w:p><w:pPr><w:spacing w:before="0" w:after="{after}" w:line="240" w:lineRule="auto"/><w:jc w:val="left"/></w:pPr>{}{}</w:p>"#,
        run(label, size, true, color),
        run(text, size, false, color)
    )
}

/// 标签单独一行，下面每条内容各占一段，使用 · 项目符号。
fn labeled_items_section(label: &str, items: &[String], size: u32, color: &str) -> String {
    let tab = size * 70;
    let ind = size * 80;
    let hang = ind - tab;
    let label_run = run(label, size, true, color);
    if items.is_empty() {
        return format!(
            r#"<w:p><w:pPr><w:spacing w:before="30" w:after="10" w:line="240" w:lineRule="auto"/><w:jc w:val="left"/></w:pPr>{label_run}</w:p>"#
        );
    }
    let mut out = String::new();
    for (i, item) in items.iter().enumerate() {
        let bullet = run("· ", size, false, "6B7280");
        let text = run(strip_leading_number(item), size, false, color);
        if i == 0 {
            out.push_str(&format!(
                r#"<w:p><w:pPr><w:tabs><w:tab w:val="left" w:pos="{tab}"/></w:tabs><w:spacing w:before="30" w:after="20" w:line="240" w:lineRule="auto"/><w:ind w:left="{ind}" w:hanging="{ind}"/><w:jc w:val="left"/></w:pPr>{label_run}<w:r><w:tab/></w:r>{bullet}{text}</w:p>"#
            ));
        } else {
            out.push_str(&format!(
                r#"<w:p><w:pPr><w:spacing w:before="20" w:after="20" w:line="240" w:lineRule="auto"/><w:ind w:left="{ind}" w:hanging="{hang}"/><w:jc w:val="left"/></w:pPr>{bullet}{text}</w:p>"#
            ));
        }
    }
    out
}

/// 承租明细：每户一张 4 列合并表，标题「单位（问题 N 项 · 照片 N 张）」，照片按原比例嵌入。
fn tenant_detail_section(
    doc: &mut Doc,
    tenants: &[ReportTenant],
    options: &TenantReportOptions,
    media: &mut Vec<MediaItem>,
    progress: ReportProgress<'_>,
    cancelled: &dyn Fn() -> bool,
) {
    const PER_ROW: usize = 4;
    /// 照片表底层用 12 细列网格（1/2/3/4 的公倍数），保证末行 3 张也能精确三等分整行。
    const GRID_COLS: usize = 12;
    let grid_w = TABLE_W / GRID_COLS as u32;
    let widths = [grid_w; GRID_COLS];
    let mut emitted = false;
    let mut had_photo_files = false;
    let total_tenants = tenants.len();

    for (ti, t) in tenants.iter().enumerate() {
        let status = if t.status.is_empty() { "未检查" } else { t.status.as_str() };
        if status == "未检查" {
            continue;
        }
        // 每户一条：一家一家往前走，用户能看到「第几家」。
        if cancelled() { break; }
        progress(
            &format!("正在排版检查明细（{}/{total_tenants}）：{}", ti + 1, t.name),
            ti + 1,
            total_tenants,
        );
        let photos = if options.include_photos {
            list_images(&t.photo_dir)
        } else {
            Vec::new()
        };
        if !photos.is_empty() {
            had_photo_files = true;
        }
        // 异常户即使没有照片也必须出现在报告里——有问题项不能因为缺照片被漏掉。
        let keep_without_photo = status == "异常";
        let problems = cleaned_problems(&t.problems);
        let mut meta_para = String::new();
        if status == "异常" {
            if problems.is_empty() {
                meta_para.push_str(&labeled_text_paragraph(
                    "发现问题：",
                    "（未填写具体问题）",
                    21,
                    INK,
                    60,
                ));
            } else {
                meta_para.push_str(&labeled_items_section(
                    "发现问题：",
                    &problems,
                    21,
                    INK,
                ));
            }
            let mut advice_text = t.advice.clone();
            if advice_text.trim().is_empty()
                && t.problems.is_empty()
                && !options.default_advice.trim().is_empty()
            {
                advice_text = options.default_advice.clone();
            }
            let advice_items: Vec<String> = advice_text
                .lines()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .map(strip_list_prefix)
                .collect();
            if !advice_items.is_empty() {
                meta_para.push_str(&labeled_items_section(
                    "整改建议：",
                    &advice_items,
                    21,
                    INK,
                ));
            }
        } else {
            meta_para.push_str(&labeled_text_paragraph(
                "检查结果：",
                "正常",
                21,
                INK,
                60,
            ));
        }

        // 只保留能成功生成缩略图的照片，避免出现空白格。
        let mut thumbs: Vec<(String, Thumb)> = Vec::new();
        for src in &photos {
            if let Some(thumb) = embed_thumb(src) {
                let fname = src
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                thumbs.push((fname, thumb));
            }
        }
        if thumbs.is_empty() && !keep_without_photo {
            continue;
        }
        emitted = true;
        let display_name = if t.removed {
            format!("{}（已移除）", t.name)
        } else {
            t.name.clone()
        };
        let suffix = if status == "异常" {
            if !options.include_photos {
                format!("（问题 {} 项）", problems.len())
            } else if thumbs.is_empty() {
                format!("（问题 {} 项 · 未上传照片）", problems.len())
            } else {
                format!("（问题 {} 项 · 照片 {} 张）", problems.len(), thumbs.len())
            }
        } else if !options.include_photos {
            "（检查正常）".to_string()
        } else if thumbs.is_empty() {
            "（检查正常 · 未上传照片）".to_string()
        } else {
            format!("（检查正常 · 照片 {} 张）", thumbs.len())
        };
        let suffix_color = if status == "异常" { "B42318" } else { "067647" };

        table_start(doc, &widths);
        // 第一行只放标题，作为可重复表头；这样跨页时只重复“承租单位+张数”。
        row_start(doc, 520, true);
        doc.body.push_str(&format!(
            r#"<w:tc><w:tcPr><w:tcW w:w="{tw}" w:type="dxa"/><w:gridSpan w:val="{n}"/><w:shd w:val="clear" w:color="auto" w:fill="{HEAD_BG}"/><w:vAlign w:val="center"/></w:tcPr><w:p><w:pPr><w:keepNext/><w:spacing w:before="90" w:after="50" w:line="240" w:lineRule="auto"/><w:jc w:val="center"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="{FONT}" w:eastAsia="{FONT}" w:hAnsi="{FONT}"/><w:b/><w:sz w:val="21"/><w:szCs w:val="21"/></w:rPr><w:t xml:space="preserve">{}</w:t></w:r><w:r><w:rPr><w:rFonts w:ascii="{FONT}" w:eastAsia="{FONT}" w:hAnsi="{FONT}"/><w:b/><w:color w:val="{suffix_color}"/><w:sz w:val="21"/><w:szCs w:val="21"/></w:rPr><w:t xml:space="preserve">{}</w:t></w:r></w:p></w:tc>"#,
            esc(&display_name),
            esc(&suffix),
            tw = TABLE_W,
            n = GRID_COLS
        ));
        row_end(doc);
        // 第二行放发现问题/整改建议，不设为表头，跨页时不重复。
        row_start(doc, 260, false);
        doc.body.push_str(&format!(
            r#"<w:tc><w:tcPr><w:tcW w:w="{tw}" w:type="dxa"/><w:gridSpan w:val="{n}"/><w:vAlign w:val="top"/></w:tcPr>{meta_para}</w:tc>"#,
            tw = TABLE_W,
            n = GRID_COLS
        ));
        row_end(doc);
        // 照片：保持原比例、不裁剪，在统一占位框内居中；每行最多 4 张，
        // 最后一行按张数均分整行宽度（3 张时严格三等分，避免前两张挤一起、第三张跨两列偏右）。
        let total_chunks = thumbs.len().div_ceil(PER_ROW);
        for (chunk_idx, chunk) in thumbs.chunks(PER_ROW).enumerate() {
            let is_last = chunk_idx + 1 == total_chunks;
            let spans = photo_spans(chunk.len(), PER_ROW, is_last);
            row_start(doc, 3180, false);
            for (i, (_, thumb)) in chunk.iter().enumerate() {
                let span = spans[i];
                let cw = grid_w * span as u32;
                let rid = media.len() + 1;
                let media_name = format!("timage{rid}.jpeg");
                media.push(MediaItem {
                    name: media_name.clone(),
                    cache_path: thumb.path.clone(),
                    src_path: thumb.src.clone(),
                });
                let (cx, cy) = fitted_emu(thumb.w, thumb.h);
                doc.body.push_str(&format!(
                    r#"<w:tc><w:tcPr><w:tcW w:w="{cw}" w:type="dxa"/><w:gridSpan w:val="{span}"/><w:tcMar><w:top w:w="0" w:type="dxa"/><w:left w:w="28" w:type="dxa"/><w:bottom w:w="0" w:type="dxa"/><w:right w:w="28" w:type="dxa"/></w:tcMar><w:vAlign w:val="center"/></w:tcPr><w:p><w:pPr><w:spacing w:before="60" w:after="60"/><w:jc w:val="center"/></w:pPr>{}</w:p></w:tc>"#,
                    inline_drawing(rid, &media_name, cx, cy)
                ));
            }
            row_end(doc);
        }
        table_end(doc);
        // 相邻表格在 Word 中会合并，必须用空段隔开。
        para(doc, "", 6, false, "", "", 0, 0);
    }

    if !emitted {
        let msg = if !options.include_photos {
            "（本月没有需要列示的异常项）"
        } else if had_photo_files {
            "（本月现场照片无法读取，请重新上传有效的 JPG/PNG 图片）"
        } else {
            "（本月已检查的承租单位均正常，且未上传现场照片）"
        };
        para(doc, msg, 21, false, "center", "6B7280", 100, 100);
    }
}

/// 照片格的细网格跨度：底层网格固定 12 细列（可被 1/2/3/4 整除），每行最多 per_row 张。
/// 满行 4 张各跨 3 细列；末行 3 张各跨 4 细列（严格三等分）、2 张各跨 6、1 张跨 12，宽度全部精确相等。
fn photo_spans(count: usize, per_row: usize, is_last: bool) -> Vec<usize> {
    const GRID_COLS: usize = 12;
    if count == 0 {
        return Vec::new();
    }
    if !is_last {
        return vec![GRID_COLS / per_row; count];
    }
    vec![GRID_COLS / count.min(per_row); count]
}

// ==================== 表格单元格 ====================

struct CellStyle {
    size: u32,
    bold: bool,
    align: String,
    color: String,
    bg: Option<String>,
}

impl CellStyle {
    fn header() -> Self {
        Self {
            size: 21,
            bold: true,
            align: "center".to_string(),
            color: INK.to_string(),
            bg: Some(HEAD_BG.to_string()),
        }
    }
    fn body() -> Self {
        Self {
            size: 21,
            bold: false,
            align: "center".to_string(),
            color: String::new(),
            bg: None,
        }
    }
}

fn table_start(doc: &mut Doc, widths: &[u32]) {
    let total: u32 = widths.iter().sum();
    doc.body.push_str(&format!(
        r#"<w:tbl><w:tblPr><w:tblW w:w="{total}" w:type="dxa"/><w:jc w:val="center"/><w:tblInd w:w="0" w:type="dxa"/><w:tblBorders><w:top w:val="single" w:sz="4" w:space="0" w:color="{RULE}"/><w:left w:val="single" w:sz="4" w:space="0" w:color="{RULE}"/><w:bottom w:val="single" w:sz="4" w:space="0" w:color="{RULE}"/><w:right w:val="single" w:sz="4" w:space="0" w:color="{RULE}"/><w:insideH w:val="single" w:sz="4" w:space="0" w:color="{RULE}"/><w:insideV w:val="single" w:sz="4" w:space="0" w:color="{RULE}"/></w:tblBorders><w:tblLayout w:type="fixed"/><w:tblCellMar><w:top w:w="0" w:type="dxa"/><w:left w:w="105" w:type="dxa"/><w:bottom w:w="0" w:type="dxa"/><w:right w:w="105" w:type="dxa"/></w:tblCellMar></w:tblPr><w:tblGrid>{}</w:tblGrid>"#,
        widths.iter().map(|w| format!(r#"<w:gridCol w:w="{w}"/>"#)).collect::<String>()
    ));
}

fn table_end(doc: &mut Doc) {
    doc.body.push_str("</w:tbl>");
}

fn cell(doc: &mut Doc, width: u32, text: &str, style: &CellStyle) {
    doc.body.push_str(&format!(
        r#"<w:tc><w:tcPr><w:tcW w:w="{width}" w:type="dxa"/>"#
    ));
    if let Some(bg) = &style.bg {
        doc.body.push_str(&format!(
            r#"<w:shd w:val="clear" w:color="auto" w:fill="{bg}"/>"#
        ));
    }
    doc.body.push_str("<w:vAlign w:val=\"center\"/></w:tcPr>");
    doc.body.push_str(&format!(
        r#"<w:p><w:pPr><w:spacing w:before="20" w:after="20" w:line="240" w:lineRule="auto"/><w:jc w:val="{}"/></w:pPr>{}</w:p></w:tc>"#,
        if style.align.is_empty() { "left" } else { &style.align },
        run(text, style.size, style.bold, &style.color)
    ));
}

// ---- 问题清单编号清理 ----

/// 去掉行首的编号/项目符号（1. / 2、/ (1) / （1） / 一、 / - / ·）。
fn strip_list_prefix(line: &str) -> String {
    let t = line.trim();
    if t.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = t.chars().collect();
    // 阿拉伯数字 + 分隔符：1. / 1、/ 1) / 1）
    let digits = chars.iter().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 && digits <= 2 && digits < chars.len() {
        let rest: String = chars[digits..].iter().collect();
        let rest = rest.trim_start();
        // 点号后紧跟数字是小数（「1.5 米」「3.2kg」），不是编号，必须原样保留；
        // 只有点号后是空格或中文等正文才当编号剥离。
        let dot_number = rest
            .strip_prefix('.')
            .or_else(|| rest.strip_prefix('．'))
            .is_some_and(|tail| tail.starts_with(|c: char| c.is_ascii_digit()));
        if !dot_number {
            if let Some(stripped) = rest
                .strip_prefix('.')
                .or_else(|| rest.strip_prefix('、'))
                .or_else(|| rest.strip_prefix(')'))
                .or_else(|| rest.strip_prefix('）'))
                .or_else(|| rest.strip_prefix('．'))
            {
                let tail = stripped.trim_start();
                if !tail.is_empty() {
                    return tail.to_string();
                }
            }
        }
    }
    // （1） / (1)
    if chars.len() > 3 && (chars[0] == '（' || chars[0] == '(') {
        let inner_digits = chars[1..].iter().take_while(|c| c.is_ascii_digit()).count();
        if inner_digits > 0 {
            let close = chars.get(1 + inner_digits);
            if matches!(close, Some('）') | Some(')')) {
                let tail: String = chars[2 + inner_digits..].iter().collect();
                let tail = tail.trim();
                if !tail.is_empty() {
                    return tail.to_string();
                }
            }
        }
    }
    // 中文序号：一、二、三、
    if chars.len() > 2
        && matches!(chars[0], '一' | '二' | '三' | '四' | '五' | '六' | '七' | '八' | '九' | '十')
        && matches!(chars[1], '、' | '.' | '．')
    {
        let tail: String = chars[2..].iter().collect();
        let tail = tail.trim();
        if !tail.is_empty() {
            return tail.to_string();
        }
    }
    // 项目符号
    for bullet in ["- ", "· ", "• ", "* "] {
        if let Some(rest) = t.strip_prefix(bullet) {
            let rest = rest.trim();
            if !rest.is_empty() {
                return rest.to_string();
            }
        }
    }
    t.to_string()
}

// ==================== 图片 ====================

fn list_images(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                // 点开头的隐藏文件（如写入中的临时文件）不是照片。
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('.'))
                && p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| {
                        matches!(
                            e.to_ascii_lowercase().as_str(),
                            "jpg" | "jpeg" | "png" | "bmp"
                        )
                    })
                    .unwrap_or(false)
        })
        .collect();
    out.sort();
    out
}

/// 原子写 JPEG 字节到缓存：先写临时文件再改名（内容与 `display_portrait_jpeg` 输出完全一致）。
fn write_jpeg_atomic(bytes: &[u8], out: &Path) -> Option<()> {
    let parent = out.parent()?;
    std::fs::create_dir_all(parent).ok()?;
    static THUMB_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = THUMB_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = out.with_extension(format!("jpg.tmp-{}-{seq}", std::process::id()));
    let write_ok = (|| -> Result<(), String> {
        let mut f = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
        f.write_all(bytes).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())
    })()
    .is_ok();
    if !write_ok {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    let ok = std::fs::metadata(&tmp).map(|m| m.len() > 0).unwrap_or(false)
        && std::fs::rename(&tmp, out).is_ok();
    if !ok {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    Some(())
}

/// 纯 Rust SHA-256 十六进制串（不依赖 Cargo.toml 额外 crate，跨进程/跨运行确定性一致）。
/// 用于把完整文件名（含原扩展名）编码进缓存键，`a.jpg` 与 `a.png` 得到不同哈希与前缀。
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 72) & !63);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for block in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let b = &block[i * 4..i * 4 + 4];
            *word = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

/// 报告用缩略图：保持原图比例、不裁剪，宽不超过 900px、高不超过 1200px；
/// 先按 EXIF Orientation 摆正，横图再向左转 90° 成竖图（不裁剪）。
/// 结果缓存在同目录 `.thumbs`，缓存键含**完整文件名（含扩展名）SHA-256 前 16 hex** + 长度 + mtime 纳秒：
/// - 同 stem 不同扩展名（`a.jpg`/`a.png`）缓存名与清理前缀都不同，绝不互删或串图；
/// - `.rpt-embed-` 前缀不命中任何 `{stem}_w*` 外部清理通配；
/// - 缓存写盘只是加速优化（失败不返回 None），打包读不到缓存时会从 `src` 当场重生成同参数 JPEG。
fn embed_thumb(src: &Path) -> Option<Thumb> {
    let parent = src.parent()?;
    let cache_dir = parent.join(".thumbs");
    // 缓存键包含源文件大小与修改时间（纳秒）：照片被替换或旋转后不会继续嵌入旧缩略图。
    let meta = std::fs::metadata(src).ok()?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let full_name = src.file_name()?.to_string_lossy();
    let hash_hex = sha256_hex(full_name.as_bytes());
    let name_hash = &hash_hex[..16];
    let cache_name = format!("{EMBED_CACHE_PREFIX}{name_hash}_{}_{modified}.jpg", meta.len());
    let cache = cache_dir.join(&cache_name);
    if std::fs::metadata(&cache).map(|m| m.len() > 0).unwrap_or(false) {
        if let Ok((w, h)) = image::image_dimensions(&cache) {
            return Some(Thumb { path: cache, src: src.to_path_buf(), w, h });
        }
    }
    // 只清理「同一个完整文件名（同 name_hash）」旧长度/mtime 的缓存版本；顺带清理旧版 `{stem}_w900rpt_` 遗留文件。
    // 绝不删除其他源文件（尤其是同 stem 不同扩展名）的 `.rpt-embed-` 缓存，也绝不碰网页端 `{stem}_w450.jpg` 等缓存。
    if let Ok(entries) = std::fs::read_dir(&cache_dir) {
        let own_prefix = format!("{EMBED_CACHE_PREFIX}{name_hash}_");
        let legacy_prefix = format!(
            "{}{EMBED_LEGACY_CACHE_SUFFIX}_",
            src.file_stem().map(|s| s.to_string_lossy()).unwrap_or_default()
        );
        for entry in entries.flatten() {
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".jpg")
                && name != cache_name
                && (name.starts_with(&own_prefix) || name.starts_with(&legacy_prefix))
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    // 统一方向与标记规则：已带 ITM_PORTRAIT_V1 标记的像素原样尊重（含手动旋转），
    // 未带标记的先 EXIF 摆正、横图向左转 90°；等比缩进 900×1200 不放大不裁剪。
    let (bytes, tw, th) =
        crate::display_portrait_jpeg(src, EMBED_THUMB_WIDTH * 2, EMBED_THUMB_HEIGHT, 86).ok()?;
    let _ = write_jpeg_atomic(&bytes, &cache);
    Some(Thumb {
        path: cache,
        src: src.to_path_buf(),
        w: tw,
        h: th,
    })
}

/// 按 JPEG EXIF Orientation 摆正图片（1=原样；2=水平翻转；3=180°；4=垂直翻转；
/// 5/6=顺90°系列；7/8=逆90°系列）。
/// 像素变换与 `crate::process_photo_pixels_jpeg` / `crate::standard_portrait_rgba` 共用同一映射表。
pub fn open_oriented(src: &std::path::Path) -> image::ImageResult<image::DynamicImage> {
    let img = image::open(src)?;
    let orientation = exif_orientation(src).unwrap_or(1);
    Ok(crate::apply_exif_orientation(img, orientation))
}

/// 读取 EXIF Orientation 标签值；读不到返回 None。
fn exif_orientation(src: &std::path::Path) -> Option<u32> {
    let file = std::fs::File::open(src).ok()?;
    let mut buf = std::io::BufReader::new(file);
    let exif = exif::Reader::new().read_from_container(&mut buf).ok()?;
    let field = exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)?;
    field.value.get_uint(0)
}

// ==================== 打包 ====================

fn styles_xml() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:docDefaults><w:rPrDefault><w:rPr><w:rFonts w:ascii="{FONT}" w:eastAsia="{FONT}" w:hAnsi="{FONT}"/><w:sz w:val="21"/><w:szCs w:val="21"/></w:rPr></w:rPrDefault><w:pPrDefault><w:pPr><w:spacing w:line="240" w:lineRule="auto"/></w:pPr></w:pPrDefault></w:docDefaults>
<w:style w:type="paragraph" w:default="1" w:styleId="Normal"><w:name w:val="Normal"/></w:style>
</w:styles>"#
    )
}

fn header_xml(text: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:p><w:pPr><w:pBdr><w:bottom w:val="single" w:sz="4" w:space="4" w:color="{RULE}"/></w:pBdr><w:spacing w:after="0"/><w:jc w:val="right"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="{FONT}" w:eastAsia="{FONT}" w:hAnsi="{FONT}"/><w:sz w:val="18"/><w:color w:val="6B7280"/></w:rPr><w:t xml:space="preserve">{}</w:t></w:r></w:p></w:hdr>"#,
        esc(text)
    )
}

fn footer_xml() -> String {
    const RPR: &str = r#"<w:rPr><w:rFonts w:ascii="宋体" w:eastAsia="宋体" w:hAnsi="宋体"/><w:sz w:val="18"/><w:szCs w:val="18"/><w:color w:val="6B7280"/></w:rPr>"#;
    let fld = |instr: &str, placeholder: &str| {
        format!(
            r#"<w:r>{RPR}<w:fldChar w:fldCharType="begin"/></w:r><w:r>{RPR}<w:instrText xml:space="preserve"> {instr} </w:instrText></w:r><w:r>{RPR}<w:fldChar w:fldCharType="separate"/></w:r><w:r>{RPR}<w:t>{placeholder}</w:t></w:r><w:r>{RPR}<w:fldChar w:fldCharType="end"/></w:r>"#
        )
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:ftr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:p><w:pPr><w:spacing w:before="0" w:after="0"/><w:jc w:val="center"/></w:pPr><w:r>{RPR}<w:t xml:space="preserve">第 </w:t></w:r>{page}<w:r>{RPR}<w:t xml:space="preserve"> 页 / 共 </w:t></w:r>{total}<w:r>{RPR}<w:t xml:space="preserve"> 页</w:t></w:r></w:p></w:ftr>"#,
        page = fld("PAGE", "1"),
        total = fld("NUMPAGES", "1")
    )
}

fn write_package(
    out_path: &Path,
    doc: &Doc,
    media: &[MediaItem],
    header: &str,
) -> Result<(), String> {
    // 结构自检：每个 <w:tc> 必须至少有一个直接子 <w:p>。
    {
        let body = &doc.body;
        let mut pos = 0usize;
        while let Some(cell_start) = body[pos..].find("<w:tc>") {
            let cell_start = pos + cell_start;
            let cell_end = body[cell_start..]
                .find("</w:tc>")
                .map(|i| i + cell_start)
                .ok_or("未闭合的表格单元格")?;
            let cell = &body[cell_start..cell_end];
            let has_para = cell.contains("<w:p>") || cell.contains("<w:p ") || cell.contains("<w:p/>");
            if !has_para {
                return Err("生成失败：表格单元格缺少段落（Word 会判定文件损坏）".to_string());
            }
            pos = cell_end + "</w:tc>".len();
        }
    }
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    let tmp_path = out_path.with_extension("docx.tmp");
    // 与 lib.rs `atomic_write` 同一收口模式：闭包内任何一步失败（含 zip 写入中断、缓存与源图都读不出、
    // fsync 失败、目标被占用导致 rename 失败），外层统一删除 `.docx.tmp` 后返回 Err，绝不残留半截临时文件。
    let result = (|| -> Result<(), String> {
        let file = std::fs::File::create(&tmp_path).map_err(|e| format!("创建 Word 失败：{e}"))?;
        let mut zip = zip::ZipWriter::new(file);
        let opts = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .last_modified_time(zip::DateTime::default());

        let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Default Extension="xml" ContentType="application/xml"/>
<Default Extension="jpeg" ContentType="image/jpeg"/>
<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
<Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/>
<Override PartName="/word/header1.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.header+xml"/>
<Override PartName="/word/header2.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.header+xml"/>
<Override PartName="/word/footer1.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.footer+xml"/>
</Types>"#;
        zip.start_file("[Content_Types].xml", opts).map_err(|e| e.to_string())?;
        zip.write_all(content_types.as_bytes()).map_err(|e| e.to_string())?;
        zip.start_file("_rels/.rels", opts).map_err(|e| e.to_string())?;
        zip.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#).map_err(|e| e.to_string())?;
        zip.start_file("word/styles.xml", opts).map_err(|e| e.to_string())?;
        zip.write_all(styles_xml().as_bytes()).map_err(|e| e.to_string())?;
        zip.start_file("word/header1.xml", opts).map_err(|e| e.to_string())?;
        zip.write_all(header.as_bytes()).map_err(|e| e.to_string())?;
        zip.start_file("word/header2.xml", opts).map_err(|e| e.to_string())?;
        zip.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:p><w:pPr><w:spacing w:before="0" w:after="0" w:line="20" w:lineRule="exact"/></w:pPr></w:p></w:hdr>"#).map_err(|e| e.to_string())?;
        zip.start_file("word/footer1.xml", opts).map_err(|e| e.to_string())?;
        zip.write_all(footer_xml().as_bytes()).map_err(|e| e.to_string())?;

        let doc_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006"><w:body>{}<w:sectPr><w:headerReference w:type="first" r:id="rIdHeaderFirst"/><w:headerReference w:type="default" r:id="rIdHeader1"/><w:footerReference w:type="default" r:id="rIdFooter1"/><w:pgSz w:w="{PAGE_W}" w:h="{PAGE_H}"/><w:pgMar w:top="{MARGIN_TOP}" w:right="{MARGIN_RIGHT}" w:bottom="{MARGIN_BOTTOM}" w:left="{MARGIN_LEFT}" w:header="340" w:footer="340" w:gutter="0"/><w:cols w:space="425"/><w:titlePg/><w:docGrid w:linePitch="312"/></w:sectPr></w:body></w:document>"#,
            doc.body
        );
        zip.start_file("word/document.xml", opts).map_err(|e| e.to_string())?;
        zip.write_all(doc_xml.as_bytes()).map_err(|e| e.to_string())?;

        let mut rels = String::from(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rIdHeader1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/header" Target="header1.xml"/><Relationship Id="rIdHeaderFirst" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/header" Target="header2.xml"/><Relationship Id="rIdFooter1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/footer" Target="footer1.xml"/><Relationship Id="rIdStyles" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>"#,
        );
        for (i, item) in media.iter().enumerate() {
            rels.push_str(&format!(
                r#"<Relationship Id="rIdPic{}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/{}"/>"#,
                i + 1,
                item.name
            ));
        }
        rels.push_str("</Relationships>");
        zip.start_file("word/_rels/document.xml.rels", opts).map_err(|e| e.to_string())?;
        zip.write_all(rels.as_bytes()).map_err(|e| e.to_string())?;

        for item in media {
            // 缓存路径只是派生加速文件，可能被并发清理/外部 purge 删除或截断：
            // 读不到或不是合法 JPEG 头时，当场从源照片用同参数重新生成嵌入 JPEG 字节并顺手补写缓存。
            // 绝不盲信缓存路径一定在而整单失败，也绝不塞 1×1 白图或别的照片蒙混过关。
            let cached = std::fs::read(&item.cache_path)
                .ok()
                .filter(|b| b.len() > 2 && b[0] == 0xFF && b[1] == 0xD8);
            let data = match cached {
                Some(bytes) => bytes,
                None => {
                    let (bytes, _, _) = crate::display_portrait_jpeg(
                        &item.src_path,
                        EMBED_THUMB_WIDTH * 2,
                        EMBED_THUMB_HEIGHT,
                        86,
                    )
                    .map_err(|e| format!("读取照片失败 {}：{e}", item.src_path.display()))?;
                    let _ = write_jpeg_atomic(&bytes, &item.cache_path);
                    bytes
                }
            };
            zip.start_file(format!("word/media/{}", item.name), opts).map_err(|e| e.to_string())?;
            zip.write_all(&data).map_err(|e| e.to_string())?;
        }
        zip.finish().map_err(|e| format!("完成 Word 失败：{e}"))?;
        // 先 fsync 再改名：断电时最多留下 .docx.tmp（失败分支也会被下方清理），不会留下半个正式报告。
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&tmp_path)
            .map_err(|e| format!("落盘失败：{e}"))?;
        file.sync_all().map_err(|e| format!("落盘失败：{e}"))?;
        drop(file);
        std::fs::rename(&tmp_path, out_path).map_err(|e| format!("落盘失败：{e}"))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> PathBuf {
        let d = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join("legacy-report");
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn meta() -> ReportMeta {
        ReportMeta {
            title: "消 防 设 施 维 保 实 测 记 录".into(),
            month_label: "2026年12月".into(),
            subtitle: "建筑消防设施月度检查".into(),
            cover_rows: vec![
                ("项目名称".into(), "亳州学院南湖校区".into()),
                ("维保单位".into(), "联齐消防".into()),
                ("维保人员".into(), "张帅旗".into()),
                ("项目负责人".into(), "闫启飞".into()),
            ],
        }
    }

    fn buildings() -> Vec<ReportBuilding> {
        vec![
            ReportBuilding {
                name: "3#公寓".into(),
                date: "2026-12-13".into(),
                date_note: "补测：12-20".into(),
                systems: vec![
                    ReportSystem { name: "消火栓系统".into(), ok: true, findings: vec![] },
                    ReportSystem {
                        name: "防烟排烟系统".into(),
                        ok: false,
                        findings: vec!["风机测试启动未动作".into()],
                    },
                ],
                handling: "已修复".into(),
                photo_dir: PathBuf::new(),
            },
            ReportBuilding {
                name: "10#公寓".into(),
                date: "2026-12-07".into(),
                date_note: String::new(),
                systems: vec![ReportSystem {
                    name: "消火栓系统".into(),
                    ok: true,
                    findings: vec![],
                }],
                handling: String::new(),
                photo_dir: PathBuf::new(),
            },
        ]
    }

    #[test]
    fn fire_report_has_cover_summary_overview_detail() {
        let d = dir();
        let path = d.join(format!("fire-{}.docx", std::process::id()));
        write_fire_report(&path, &meta(), &buildings()).unwrap();
        let mut xml = String::new();
        use std::io::Read;
        zip::ZipArchive::new(std::fs::File::open(&path).unwrap())
            .unwrap()
            .by_name("word/document.xml")
            .unwrap()
            .read_to_string(&mut xml)
            .unwrap();
        assert!(xml.contains("消 防 设 施 维 保 实 测 记 录"));
        assert!(xml.contains("实测记录异常汇总"));
        assert!(xml.contains("全楼状态总览"));
        assert!(xml.contains("实测记录明细"));
        assert!(xml.contains("风机测试启动未动作"));
        assert!(xml.contains("已修复"));
        // 补测日期（与旧版模板一致）
        assert!(xml.contains("补测：12-20"));
        // 总览矩阵图标
        assert!(xml.contains("✓"));
        assert!(xml.contains("▲"));
        // 封面内嵌信息表
        assert!(xml.contains("亳州学院南湖校区"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn tenant_report_and_byte_stable() {
        let d = dir();
        let tenants = vec![ReportTenant {
            name: "新食堂".into(),
            date: "2026-11-27".into(),
            status: "异常".into(),
            problems: vec!["灭火器过期".into(), "安全出口灯具缺失".into()],
            advice: "1. 立即更换灭火器\n2. 补装安全出口灯具".into(),
            photo_dir: PathBuf::new(),
            removed: false,
        }];
        let a = d.join(format!("tenant-a-{}.docx", std::process::id()));
        let b = d.join(format!("tenant-b-{}.docx", std::process::id()));
        write_tenant_report(&a, &meta(), &tenants).unwrap();
        write_tenant_report(&b, &meta(), &tenants).unwrap();
        assert_eq!(std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap(), "同数据必须逐字节一致");
        let mut xml = String::new();
        use std::io::Read;
        zip::ZipArchive::new(std::fs::File::open(&a).unwrap())
            .unwrap()
            .by_name("word/document.xml")
            .unwrap()
            .read_to_string(&mut xml)
            .unwrap();
        assert!(xml.contains("检查情况汇总"));
        assert!(xml.contains("检查内容、现场照片及整改建议"));
        assert!(xml.contains("新食堂"));
        assert!(xml.contains("整改建议"));
        assert!(xml.contains("灭火器过期"));
        assert!(xml.contains("共 1 家承租单位"));
        assert!(xml.contains("承租单位消防安全月检查汇总报告"));
        assert!(!xml.contains("本报告由联齐消防工作台自动生成"), "默认报告不应再附加自动生成字样");
        let mut footer = String::new();
        zip::ZipArchive::new(std::fs::File::open(&a).unwrap())
            .unwrap()
            .by_name("word/footer1.xml")
            .unwrap()
            .read_to_string(&mut footer)
            .unwrap();
        assert!(footer.contains("第 "), "页脚应含页码");
        assert!(footer.contains("NUMPAGES"));
        let _ = std::fs::remove_file(&a);
        let _ = std::fs::remove_file(&b);
    }

    #[test]
    fn tenant_report_splits_multiline_advice_and_labels_normal() {
        let d = dir();
        // 正常户带一张照片才会进明细段（旧版：正常且无照片的户不进明细）。
        let normal_photo_dir = d.join(format!("normal-photo-{}", std::process::id()));
        std::fs::create_dir_all(&normal_photo_dir).unwrap();
        let _ = image::RgbImage::from_pixel(30, 40, image::Rgb([200, 210, 220]))
            .save(normal_photo_dir.join("normal.jpg"));
        let tenants = vec![
            ReportTenant {
                name: "新食堂".into(),
                date: "2026-11-27".into(),
                status: "异常".into(),
                problems: vec!["问题甲".into(), "问题乙\n问题甲".into()],
                advice: "1. 建议甲\n2. 建议乙\n（3）建议丙".into(),
                photo_dir: PathBuf::new(),
                removed: false,
            },
            ReportTenant {
                name: "图书馆".into(),
                date: "2026-11-28".into(),
                status: "正常".into(),
                problems: vec![],
                advice: "1. 这条建议不应出现在正常户".into(),
                photo_dir: normal_photo_dir,
                removed: false,
            },
            ReportTenant {
                name: "实验楼".into(),
                date: "2026-11-29".into(),
                status: "异常".into(),
                problems: vec![],
                advice: String::new(),
                photo_dir: PathBuf::new(),
                removed: false,
            },
        ];
        let a = d.join(format!("tenant-split-{}.docx", std::process::id()));
        write_tenant_report(&a, &meta(), &tenants).unwrap();
        let mut xml = String::new();
        use std::io::Read;
        zip::ZipArchive::new(std::fs::File::open(&a).unwrap())
            .unwrap()
            .by_name("word/document.xml")
            .unwrap()
            .read_to_string(&mut xml)
            .unwrap();
        // 每条建议各自成段，且已去掉编号。
        for item in ["建议甲", "建议乙", "建议丙"] {
            assert!(xml.contains(&format!(">{item}</w:t>")), "应包含独立段落：{item}");
        }
        assert!(!xml.contains("1. 建议甲"));
        // 「问题甲」在汇总表和明细卡各出现一次（旧版模板本来两处都列问题清单），不能更多。
        assert_eq!(xml.matches(">问题甲</w:t>").count(), 2, "汇总/明细各一次，不应重复");
        assert!(xml.contains(">问题乙</w:t>"));
        // 正常户写「检查结果：正常」且不写建议。
        assert!(xml.contains("检查结果："));
        assert!(xml.contains(">正常</w:t>"));
        assert!(!xml.contains("这条建议不应出现在正常户"));
        // 异常但没填问题时有占位文字。
        assert!(xml.contains("（未填写具体问题）"));
        let _ = std::fs::remove_file(&a);
    }

    #[test]
    fn tenant_report_applies_template_options_and_placeholders() {
        let d = dir();
        let meta = ReportMeta {
            title: "旧标题".into(),
            month_label: "2026年12月".into(),
            subtitle: String::new(),
            cover_rows: vec![
                ("项目名称".into(), "亳州学院南湖校区".into()),
                ("检查单位".into(), "数据单位".into()),
                ("检查人员".into(), "数据人员".into()),
                ("检查月份".into(), "2026年12月".into()),
            ],
        };
        let tenants = vec![
            ReportTenant {
                name: "异常户".into(),
                date: "2026-12-01".into(),
                status: "异常".into(),
                problems: vec![],
                advice: String::new(),
                photo_dir: PathBuf::new(),
                removed: false,
            },
            ReportTenant {
                name: "正常户".into(),
                date: "2026-12-02".into(),
                status: "正常".into(),
                problems: vec![],
                advice: String::new(),
                photo_dir: PathBuf::new(),
                removed: false,
            },
            ReportTenant {
                name: "未检查户".into(),
                date: String::new(),
                status: "未检查".into(),
                problems: vec![],
                advice: String::new(),
                photo_dir: PathBuf::new(),
                removed: false,
            },
        ];
        let options = TenantReportOptions {
            title: "自定义标题".into(),
            unit: "模板单位".into(),
            staff: "模板人员".into(),
            intro: "{项目名称}|{月份}|{检查单位}|{承租单位数}|{检查数}|{正常数}|{异常数}|{问题项数}|{照片数}".into(),
            default_advice: "模板默认整改建议".into(),
            closing: "模板结尾说明".into(),
            include_photos: false,
        };
        let a = d.join(format!("tenant-options-{}.docx", std::process::id()));
        write_tenant_report_with_options(&a, &meta, &tenants, &options).unwrap();
        let mut xml = String::new();
        use std::io::Read;
        zip::ZipArchive::new(std::fs::File::open(&a).unwrap())
            .unwrap()
            .by_name("word/document.xml")
            .unwrap()
            .read_to_string(&mut xml)
            .unwrap();
        assert!(xml.contains("自定义标题"));
        assert!(xml.contains("模板单位"));
        assert!(xml.contains("模板人员"));
        assert!(
            xml.contains("亳州学院南湖校区|2026年12月|模板单位|3|2|1|1|0|0"),
            "说明中的占位符应全部替换"
        );
        assert!(xml.contains("模板默认整改建议"));
        assert!(xml.contains("模板结尾说明"));
        assert!(xml.contains("以下按承租单位列示检查结果、发现问题及整改建议。"));
        assert!(!xml.contains("正常户照片用于留存检查记录"));
        let _ = std::fs::remove_file(&a);
    }

    #[test]
    fn photo_thumb_is_always_portrait() {
        // 独立子目录，避免复用上次留下的 .thumbs 缓存导致缩略图没真正生成。
        let d = dir().join(format!(
            "thumb-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|t| t.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&d).unwrap();
        let src = d.join("photo.png");
        let img = image::RgbImage::from_fn(640, 480, |x, y| image::Rgb([(x % 256) as u8, (y % 256) as u8, 128]));
        img.save(&src).unwrap();
        // 横图 640×480 旋转 90° → 480×640 竖版，不裁剪、不放大。
        let thumb = embed_thumb(&src).expect("缩略图应生成");
        assert!(thumb.path.is_file());
        assert_eq!((thumb.w, thumb.h), (480, 640), "横图应旋转成竖版，不裁剪");
        assert!(thumb.h > thumb.w, "报告里的照片必须是竖图");
        assert_eq!(fitted_emu(thumb.w, thumb.h), (1_440_000, 1_920_000));
        // 瘦长竖图：受框高限制，宽按比例收窄。
        assert_eq!(fitted_emu(554, 1200), (886_400, 1_920_000));
        // 同名替换新图：缓存必须失效并重新生成，而不是继续用旧缩略图。
        // 方图 800×800 不是横图，保持原样不旋转。
        let img2 = image::RgbImage::from_fn(800, 800, |x, y| image::Rgb([(x % 256) as u8, 40, (y % 256) as u8]));
        img2.save(&src).unwrap();
        let thumb2 = embed_thumb(&src).expect("新图缩略图应生成");
        assert!(thumb2.path.is_file());
        assert_eq!((thumb2.w, thumb2.h), (800, 800), "方图保持原样");
        assert_ne!(thumb.path, thumb2.path, "源文件变化后缓存路径应变化");
        assert!(!thumb.path.exists(), "旧缓存应被清理");
        // 命中缓存时不重新生成。
        let again = embed_thumb(&src).expect("应命中缓存");
        assert_eq!(again.path, thumb2.path);
        assert_eq!((again.w, again.h), (800, 800));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn large_photo_thumb_is_always_portrait() {
        // 大横图裁成 3:4 竖版后按上限缩放；大竖图保持比例。这条守着「报告里全是竖图」。
        let d = dir().join(format!(
            "thumb-large-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|t| t.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&d).unwrap();
        // 1280×960 横图 → 旋转成 960×1280 竖版（不裁剪）。
        // 1000×2000 瘦长竖图 → 不旋转 → 按高 1200 缩放 → 600×1200。
        for (name, w, h, expect) in [
            ("wide.png", 1280u32, 960u32, (900u32, 1200u32)),
            ("tall.png", 1000, 2000, (600, 1200)),
        ] {
            let src = d.join(name);
            image::RgbImage::from_fn(w, h, |x, y| {
                image::Rgb([(x % 256) as u8, (y % 256) as u8, 128])
            })
            .save(&src)
            .unwrap();
            let thumb = embed_thumb(&src).expect("缩略图应生成");
            assert_eq!((thumb.w, thumb.h), expect, "{name} 应旋转成竖版并按上限缩放");
            assert!(thumb.h > thumb.w, "{name} 必须是竖图");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    fn wt_texts(xml: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut rest = xml;
        while let Some(i) = rest.find("<w:t") {
            let after = &rest[i + 4..];
            if after.starts_with('>') || after.starts_with(' ') {
                if let Some(gt) = after.find('>') {
                    let content = &after[gt + 1..];
                    if let Some(end) = content.find("</w:t>") {
                        out.push(content[..end].to_string());
                        rest = &content[end + 6..];
                        continue;
                    }
                }
            }
            rest = &rest[i + 4..];
        }
        out
    }

    fn paragraph_texts(xml: &str) -> Vec<String> {
        xml.split("<w:p>")
            .skip(1)
            .filter_map(|p| p.split("</w:p>").next())
            .map(|p| wt_texts(p).join(""))
            .collect()
    }

    #[test]
    fn fire_report_detail_uses_legacy_status_and_card_layout() {
        let d = dir();
        let path = d.join(format!("fire-layout-{}.docx", std::process::id()));
        write_fire_report(&path, &meta(), &buildings()).unwrap();
        let mut xml = String::new();
        {
            use std::io::Read;
            zip::ZipArchive::new(std::fs::File::open(&path).unwrap())
                .unwrap()
                .by_name("word/document.xml")
                .unwrap()
                .read_to_string(&mut xml)
                .unwrap();
        }
        let texts = paragraph_texts(&xml);
        // 状态行：正常 "✓ 系统：正常"、异常 "· 系统：部分异常"，不能多出前置圆点。
        assert!(texts.iter().any(|t| t == "✓ 消火栓系统：正常"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "· 防烟排烟系统：部分异常"), "{texts:?}");
        assert!(!texts.iter().any(|t| t.starts_with("· ✓")), "正常行不能有双标记");
        assert!(!texts.iter().any(|t| t.starts_with("· ·")), "异常行不能有双圆点");
        // 标题结论带图标（汇总与明细均有）。
        assert!(texts.iter().any(|t| t == "· 异常 1 项"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "✓ 正常"), "{texts:?}");
        // 异常明细里系统名用红色 ACCENT。
        assert!(xml.contains("A8322D"));
        assert!(texts.iter().any(|t| t == "· 防烟排烟系统：风机测试启动未动作"), "{texts:?}");
        // 补测日期单独一段（金色小字 18pt 灰），不在 w:t 里塞换行。
        assert!(texts.iter().any(|t| t == "补测：12-20"), "{texts:?}");
        let idx = xml.find(">补测：12-20</w:t>").unwrap();
        let pre = &xml[idx.saturating_sub(500)..idx];
        assert!(pre.contains("w:color w:val=\"6B7280\""), "补测说明应为灰色小字");
        assert!(pre.contains("w:sz w:val=\"18\""), "补测说明应为 18 号小字");
        for t in &wt_texts(&xml) {
            assert!(!t.contains('\n'), "w:t 内不应出现原始换行：{t:?}");
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn tenant_report_uses_legacy_card_summary_and_detail() {
        let d = dir();
        let photo_dir = d.join(format!("tenant-card-photo-{}", std::process::id()));
        std::fs::create_dir_all(&photo_dir).unwrap();
        let _ = image::RgbImage::from_pixel(30, 40, image::Rgb([20, 30, 40]))
            .save(photo_dir.join("p.jpg"));
        let tenants = vec![
            ReportTenant {
                name: "异常户".into(),
                date: "2026-11-27".into(),
                status: "异常".into(),
                problems: vec!["问题甲".into(), "问题乙".into()],
                advice: "1. 建议甲".into(),
                photo_dir: PathBuf::new(),
                removed: false,
            },
            ReportTenant {
                name: "正常带图".into(),
                date: "2026-11-27".into(),
                status: "正常".into(),
                problems: vec![],
                advice: String::new(),
                photo_dir,
                removed: false,
            },
            ReportTenant {
                name: "正常无图".into(),
                date: "2026-11-27".into(),
                status: "正常".into(),
                problems: vec![],
                advice: String::new(),
                photo_dir: PathBuf::new(),
                removed: false,
            },
        ];
        let path = d.join(format!("tenant-layout-{}.docx", std::process::id()));
        write_tenant_report(&path, &meta(), &tenants).unwrap();
        let mut xml = String::new();
        {
            use std::io::Read;
            zip::ZipArchive::new(std::fs::File::open(&path).unwrap())
                .unwrap()
                .by_name("word/document.xml")
                .unwrap()
                .read_to_string(&mut xml)
                .unwrap();
        }
        let texts = paragraph_texts(&xml);
        // 汇总表恢复卡片式：3 栏标题 + 结论图标 + 「发现问题：」清单；不再是 4 列平表。
        assert!(texts.iter().any(|t| t == "检查日期：2026-11-27"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "· 有异常"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "✓ 正常"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "发现问题："), "{texts:?}");
        assert!(!xml.contains("检查结论"), "不应再有 4 列平表的「检查结论」表头");
        // 明细恢复旧版：单位名 + 后缀，且正常无照片户不进明细。
        assert!(texts.iter().any(|t| t == "异常户（问题 2 项 · 未上传照片）"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "正常带图（检查正常 · 照片 1 张）"), "{texts:?}");
        assert!(!texts.iter().any(|t| t.contains("正常无图（")), "正常无照片不应进明细");
        for t in &wt_texts(&xml) {
            assert!(!t.contains('\n'), "w:t 内不应出现原始换行：{t:?}");
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn strip_list_prefix_keeps_decimal_numbers() {
        assert_eq!(strip_list_prefix("1. 立即更换"), "立即更换");
        assert_eq!(strip_list_prefix("2、补装灯具"), "补装灯具");
        assert_eq!(strip_list_prefix("（3）建议丙"), "建议丙");
        // 小数开头不能被截掉：旧实现把「1.5 米」变成「5 米」。
        assert_eq!(strip_list_prefix("1.5 米范围内不得堆放杂物"), "1.5 米范围内不得堆放杂物");
        assert_eq!(strip_list_prefix("3.2kg 灭火器"), "3.2kg 灭火器");
        assert_eq!(strip_list_prefix("10.5cm"), "10.5cm");
    }

    #[test]
    fn multiline_handling_and_detail_keep_line_breaks() {
        let d = dir();
        let path = d.join(format!("fire-multiline-{}.docx", std::process::id()));
        let mut buildings = buildings();
        buildings[0].handling = "第一步：已更换\n第二步：已复测".into();
        buildings[0].systems[1].findings = vec!["压力不足\\n水带缺失".into()];
        write_fire_report(&path, &meta(), &buildings).unwrap();
        let mut xml = String::new();
        {
            use std::io::Read;
            zip::ZipArchive::new(std::fs::File::open(&path).unwrap())
                .unwrap()
                .by_name("word/document.xml")
                .unwrap()
                .read_to_string(&mut xml)
                .unwrap();
        }
        // 换行用 <w:br/> 表示，w:t 内不出现原始换行（既有断言成立）。
        assert!(xml.contains("<w:br/>"), "多行文本应有 <w:br/>：{xml}");
        for t in &wt_texts(&xml) {
            assert!(!t.contains('\n'), "w:t 内不应出现原始换行：{t:?}");
        }
        assert!(xml.contains("第一步：已更换"));
        assert!(xml.contains("第二步：已复测"));
        assert!(xml.contains("水带缺失"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn tenant_photo_thumb_is_portrait() {
        let d = dir().join(format!(
            "tenant-thumb-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|t| t.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&d).unwrap();
        // 小横图 300×200 旋转 90° → 200×300 竖版，不裁剪。
        let src = d.join("landscape.jpg");
        let _ = image::RgbImage::from_pixel(300, 200, image::Rgb([9, 9, 9])).save(&src);
        let thumb = embed_thumb(&src).expect("承租缩略图应生成");
        assert_eq!((thumb.w, thumb.h), (200, 300), "报告照片应旋转成竖版");
        let t = image::open(&thumb.path).unwrap();
        assert_eq!((t.width(), t.height()), (200, 300));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn embed_thumb_cache_cleanup_never_deletes_web_thumbs() {
        let d = dir().join(format!(
            "cache-guard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|t| t.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&d).unwrap();
        let src = d.join("guard.jpg");
        image::RgbImage::from_pixel(320, 200, image::Rgb([10, 120, 200]))
            .save(&src)
            .unwrap();
        let cache_dir = d.join(".thumbs");
        std::fs::create_dir_all(&cache_dir).unwrap();
        // 网页端缩略图缓存与台账 `_fit2400` 缓存：报告缓存清理绝不能碰它们。
        let web_files = [
            cache_dir.join("guard_w450.jpg"),
            cache_dir.join("guard_w900.jpg"),
            cache_dir.join("guard_fit2400v2.jpg"),
            cache_dir.join("guard_w450r10-123-456.jpg"),
        ];
        for p in &web_files {
            std::fs::write(p, b"web-cache").unwrap();
        }
        // 预置一个本报告旧版本的 rpt 缓存，应被清理。
        let stale = cache_dir.join("guard_w900rpt_1_1.jpg");
        std::fs::write(&stale, b"stale-rpt").unwrap();

        let t1 = embed_thumb(&src).expect("第一次生成报告缩略图");
        assert!(t1.path.file_name().unwrap().to_string_lossy().starts_with(EMBED_CACHE_PREFIX));
        assert!(!stale.exists(), "旧的报告 rpt 缓存应被清理");
        for p in &web_files {
            assert!(p.exists(), "网页端缓存不应被报告清理删除：{}", p.display());
        }

        // 源文件更新后重新生成，旧 rpt 缓存被清、网页缓存仍保留。
        std::thread::sleep(std::time::Duration::from_millis(5));
        image::RgbImage::from_pixel(400, 240, image::Rgb([200, 30, 40]))
            .save(&src)
            .unwrap();
        let t2 = embed_thumb(&src).expect("第二次生成报告缩略图");
        assert_ne!(t1.path, t2.path, "源文件变更后缓存键必须变化");
        assert!(!t1.path.exists(), "上一份 rpt 缓存应被清理");
        assert!(t2.path.exists());
        for p in &web_files {
            assert!(p.exists(), "源文件更新后网页端缓存仍应保留：{}", p.display());
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn tenant_photo_last_row_evenly_distributed_and_no_default_closing() {
        // 纯函数层：底层 12 细列网格下所有张数都精确等分、无除不尽余数。
        assert_eq!(photo_spans(4, 4, false), vec![3, 3, 3, 3]);
        assert_eq!(photo_spans(3, 4, true), vec![4, 4, 4]);
        assert_eq!(photo_spans(4, 4, true), vec![3, 3, 3, 3]);
        assert_eq!(photo_spans(2, 4, true), vec![6, 6]);
        assert_eq!(photo_spans(1, 4, true), vec![12]);
        assert!(photo_spans(0, 4, true).is_empty());

        // 端到端层：真实生成含 3 张（新食堂）、7 张（4+3 末行）、2 张、1 张照片的 Word 报告并解析表格 XML。
        let d = dir();
        let mut tenants = Vec::new();
        for (name, count) in [("新食堂", 3usize), ("多层末行户", 7usize), ("两图户", 2usize), ("单图户", 1usize)] {
            let pdir = d.join(format!("even-photo-{}-{}-{}", name, std::process::id(), count));
            let _ = std::fs::remove_dir_all(&pdir);
            std::fs::create_dir_all(&pdir).unwrap();
            for i in 0..count {
                image::RgbImage::from_pixel(300, 400, image::Rgb([(i * 50 + 40) as u8, 90, 150]))
                    .save(pdir.join(format!("p{i}.jpg")))
                    .unwrap();
            }
            tenants.push(ReportTenant {
                name: name.into(),
                date: "2026-12-23".into(),
                status: "异常".into(),
                problems: vec!["2F 大厅桌椅遮挡消火栓箱门".into(), "疏散指示灯具不亮".into()],
                advice: "清理消火栓箱门及箱内违规存放物品，确保箱门可正常开启、器材可取用。".into(),
                photo_dir: pdir.clone(),
                removed: false,
            });
        }
        let out = d.join(format!("tenant-even-photo-{}.docx", std::process::id()));
        write_tenant_report(&out, &meta(), &tenants).unwrap();
        let mut xml = String::new();
        use std::io::Read;
        zip::ZipArchive::new(std::fs::File::open(&out).unwrap())
            .unwrap()
            .by_name("word/document.xml")
            .unwrap()
            .read_to_string(&mut xml)
            .unwrap();

        assert!(!xml.contains("本报告由联齐消防工作台自动生成"), "报告不得再出现默认自动生成字样");

        // 收集所有含照片 drawing 的表格行，逐行解析每格 tcW 与 gridSpan。
        let mut photo_rows: Vec<Vec<(u32, u32)>> = Vec::new();
        for tr in xml.split("<w:tr>").skip(1) {
            let tr_end = tr.find("</w:tr>").unwrap_or(tr.len());
            let tr_slice = &tr[..tr_end];
            if !tr_slice.contains("<w:drawing>") {
                continue;
            }
            let mut cells = Vec::new();
            for tc in tr_slice.split("<w:tc>").skip(1) {
                let span = tc.split("<w:gridSpan w:val=\"").nth(1)
                    .and_then(|s| s.split('"').next())
                    .and_then(|s| s.parse::<u32>().ok()).unwrap_or(1);
                let w = tc.split("<w:tcW w:w=\"").nth(1)
                    .and_then(|s| s.split('"').next())
                    .and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
                cells.push((w, span));
            }
            photo_rows.push(cells);
        }

        // 期望的照片行依次是：3 张行、7 张户的满 4 张行、7 张户的末 3 张行、2 张行、1 张行。
        assert_eq!(photo_rows.len(), 5, "应有 5 个照片行，实得 {photo_rows:?}");
        let expect_rows: Vec<Vec<(u32, u32)>> = vec![
            vec![(3212, 4), (3212, 4), (3212, 4)],       // 新食堂 3 张：三等分，无空格
            vec![(2409, 3), (2409, 3), (2409, 3), (2409, 3)], // 7 张户首行 4 张：保持原 1/4 宽
            vec![(3212, 4), (3212, 4), (3212, 4)],       // 7 张户末行 3 张：三等分
            vec![(4818, 6), (4818, 6)],                  // 2 张：二等分
            vec![(9636, 12)],                            // 1 张：整行
        ];
        assert_eq!(photo_rows, expect_rows);
        for row in &photo_rows {
            assert_eq!(row.iter().map(|c| c.0).sum::<u32>(), TABLE_W, "每个照片行总宽必须精确等于 TABLE_W");
        }
        // 照片所在明细卡的 tblGrid 应为 12 细列且总和等于 TABLE_W（取含嵌入图片 rIdPic 的那张表）。
        let photo_tbl = xml.split("<w:tbl>").skip(1).find(|t| t.contains("rIdPic")).expect("应存在照片明细表");
        let grid_block = photo_tbl.split("<w:tblGrid>").nth(1).unwrap().split("</w:tblGrid>").next().unwrap();
        let cols: Vec<u32> = grid_block.split("<w:gridCol w:w=\"").skip(1)
            .filter_map(|s| s.split('"').next().and_then(|v| v.parse::<u32>().ok())).collect();
        assert_eq!(cols.len(), 12);
        assert_eq!(cols.iter().sum::<u32>(), TABLE_W);

        // 导出确定性：同数据再导出一次必须逐字节一致。
        let out2 = d.join(format!("tenant-even-photo-b-{}.docx", std::process::id()));
        write_tenant_report(&out2, &meta(), &tenants).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), std::fs::read(&out2).unwrap(), "同数据两次导出必须逐字节一致");

        // 审片钩子：显式设置环境变量时额外保留一份样张供后台渲染，正常测试不留固定路径文件。
        if let Ok(keep_dir) = std::env::var("ITM_KEEP_SAMPLE_DOCX") {
            let kd = PathBuf::from(keep_dir);
            std::fs::create_dir_all(&kd).unwrap();
            std::fs::copy(&out, kd.join("tenant-3photo-layout.docx")).unwrap();
        }

        for t in &tenants {
            let _ = std::fs::remove_dir_all(&t.photo_dir);
        }
        let _ = std::fs::remove_file(&out);
        let _ = std::fs::remove_file(&out2);
    }

    fn unique_subdir(tag: &str) -> PathBuf {
        let d = dir().join(format!(
            "{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|t| t.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn avg_rgb(bytes: &[u8]) -> (f64, f64, f64) {
        let rgb = image::load_from_memory(bytes).unwrap().to_rgb8();
        let (mut r, mut g, mut b) = (0u64, 0u64, 0u64);
        for p in rgb.pixels() {
            r += u64::from(p[0]);
            g += u64::from(p[1]);
            b += u64::from(p[2]);
        }
        let n = f64::from(rgb.width()) * f64::from(rgb.height());
        (r as f64 / n, g as f64 / n, b as f64 / n)
    }

    #[test]
    fn sha256_hex_matches_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(
            sha256_hex(
                b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"
            ),
            "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1"
        );
    }

    #[test]
    fn same_stem_cache_isolated_immune_to_purge_and_self_heals_on_pack() {
        use std::io::Read;

        let d = unique_subdir("same-stem-heal");
        let src_jpg = d.join("a.jpg");
        let src_png = d.join("a.png");
        image::RgbImage::from_pixel(1200, 900, image::Rgb([235, 12, 18]))
            .save(&src_jpg)
            .unwrap();
        image::RgbImage::from_pixel(900, 1200, image::Rgb([14, 22, 232]))
            .save(&src_png)
            .unwrap();

        let t1 = embed_thumb(&src_jpg).expect("a.jpg 缩略图");
        let t2 = embed_thumb(&src_png).expect("a.png 缩略图");
        assert_ne!(t1.path, t2.path, "同 stem 不同扩展名缓存路径必须不同");
        assert!(t1.path.is_file() && t2.path.is_file(), "后处理的照片绝不能删掉先处理照片的缓存");
        // 再访问一次触发缓存命中，也不得互删。
        let t1_again = embed_thumb(&src_jpg).expect("命中 a.jpg 缓存");
        assert_eq!(t1_again.path, t1.path);
        assert!(t1.path.is_file() && t2.path.is_file());

        // 模拟 photosync / photo_store 的 purge_thumb_cache：删除 `{stem}_w*.jpg`（及 `.tmp`）。
        for stem in ["a"] {
            if let Ok(entries) = std::fs::read_dir(d.join(".thumbs")) {
                for e in entries.flatten() {
                    let name = e.file_name().to_string_lossy().to_string();
                    let lower = name.to_lowercase();
                    if name.starts_with(&format!("{stem}_w")) && (lower.ends_with(".jpg") || lower.ends_with(".tmp")) {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
        }
        assert!(t1.path.is_file() && t2.path.is_file(), "报告缓存命名不得命中外部 {{stem}}_w* 清理通配");

        // 模拟排版后打包前缓存被外部删除（t1 删掉、t2 写成损坏的非 JPEG 内容）：打包必须自愈且嵌对图。
        std::fs::remove_file(&t1.path).unwrap();
        std::fs::write(&t2.path, b"corrupted-cache-not-jpeg").unwrap();
        let doc = Doc::new();
        let media = vec![
            MediaItem { name: "image1.jpeg".into(), cache_path: t1.path.clone(), src_path: src_jpg.clone() },
            MediaItem { name: "image2.jpeg".into(), cache_path: t2.path.clone(), src_path: src_png.clone() },
        ];
        let out = d.join("healed.docx");
        write_package(&out, &doc, &media, &header_xml("测试")).expect("缓存被删/损坏时打包仍应成功");
        let expected1 = crate::display_portrait_jpeg(&src_jpg, EMBED_THUMB_WIDTH * 2, EMBED_THUMB_HEIGHT, 86).unwrap().0;
        let expected2 = crate::display_portrait_jpeg(&src_png, EMBED_THUMB_WIDTH * 2, EMBED_THUMB_HEIGHT, 86).unwrap().0;
        let mut z = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
        let mut b1 = Vec::new();
        let mut b2 = Vec::new();
        z.by_name("word/media/image1.jpeg").unwrap().read_to_end(&mut b1).unwrap();
        z.by_name("word/media/image2.jpeg").unwrap().read_to_end(&mut b2).unwrap();
        assert_eq!(b1, expected1, "自愈重生成的 image1 必须与源图直接压缩字节完全一致");
        assert_eq!(b2, expected2, "自愈重生成的 image2 必须与源图直接压缩字节完全一致");
        drop(z);
        let (r1, _, b1c) = avg_rgb(&b1);
        let (r2, _, b2c) = avg_rgb(&b2);
        assert!(r1 > 180.0 && b1c < 60.0, "第 1 张应是 a.jpg 红色调，实际均值 ({r1:.1},{b1c:.1})");
        assert!(b2c > 180.0 && r2 < 60.0, "第 2 张应是 a.png 蓝色调，实际均值 ({r2:.1},{b2c:.1})");

        // 缓存目录 `.thumbs` 被同名普通文件占住（缓存写盘必然失败）：报告导出也必须正常成功、不丢图。
        let d2 = unique_subdir("unwritable-cache-dir");
        std::fs::copy(&src_jpg, d2.join("a.jpg")).unwrap();
        std::fs::copy(&src_png, d2.join("a.png")).unwrap();
        std::fs::write(d2.join(".thumbs"), b"block thumbs dir").unwrap();
        let out2 = d2.join("report.docx");
        write_fire_report(&out2, &meta(), &[ReportBuilding {
            name: "1#楼".into(),
            date: "2026-12-20".into(),
            date_note: String::new(),
            systems: vec![ReportSystem { name: "消火栓系统".into(), ok: false, findings: vec!["箱门损坏".into()] }],
            handling: "已报修".into(),
            photo_dir: d2.clone(),
        }])
        .expect("缓存目录不可写时报告仍应正常导出");
        let mut z2 = zip::ZipArchive::new(std::fs::File::open(&out2).unwrap()).unwrap();
        let mut m1 = Vec::new();
        let mut m2 = Vec::new();
        z2.by_name("word/media/image1.jpeg").unwrap().read_to_end(&mut m1).unwrap();
        z2.by_name("word/media/image2.jpeg").unwrap().read_to_end(&mut m2).unwrap();
        assert_eq!(m1, expected1);
        assert_eq!(m2, expected2);

        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&d2);
    }

    #[test]
    fn write_package_failure_leaves_no_tmp_files() {
        use std::io::Read;

        let d = unique_subdir("tmp-cleanup");
        let src = d.join("ok.jpg");
        image::RgbImage::from_pixel(200, 300, image::Rgb([100, 150, 50]))
            .save(&src)
            .unwrap();
        let t = embed_thumb(&src).unwrap();
        let doc = Doc::new();
        let header = header_xml("清理测试");

        // 1) zip 写到第二张媒体时源图与缓存同时缺失 -> 闭包中途 Err，已写入大量内容的 .docx.tmp 必须被清掉。
        let media_bad = vec![
            MediaItem { name: "image1.jpeg".into(), cache_path: t.path.clone(), src_path: src.clone() },
            MediaItem {
                name: "image2.jpeg".into(),
                cache_path: d.join(".thumbs/nonexistent-cache.jpg"),
                src_path: d.join("nonexistent-src.jpg"),
            },
        ];
        let out_mid = d.join("midfail.docx");
        assert!(write_package(&out_mid, &doc, &media_bad, &header).is_err(), "源图与缓存都读不到时必须报错");
        assert!(!out_mid.with_extension("docx.tmp").exists(), "中途失败不得残留 .docx.tmp");
        assert!(!out_mid.exists(), "失败时不得生成正式报告");

        // 2) 目标路径预置为同名非空目录使 rename 失败 -> 返回 Err 且清理 .docx.tmp。
        let blocked = d.join("blocked.docx");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::write(blocked.join("keep.txt"), b"keep").unwrap();
        assert!(write_package(&blocked, &doc, &[], &header).is_err(), "目标是目录时 rename 必须失败");
        assert!(!d.join("blocked.docx.tmp").exists(), "rename 失败不得残留 .docx.tmp");
        assert!(blocked.is_dir(), "预置目标目录本身不应被破坏");

        // 目录下任何非目录文件都不允许带 .tmp 后缀残留。
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_file() {
                assert!(!p.extension().map(|x| x == "tmp").unwrap_or(false), "残留临时文件：{}", p.display());
            }
        }
        // 顺便确认正常成功路径也不留 .tmp。
        let ok_out = d.join("ok.docx");
        write_package(
            &ok_out,
            &doc,
            &[MediaItem { name: "image1.jpeg".into(), cache_path: t.path.clone(), src_path: src }],
            &header,
        )
        .unwrap();
        assert!(!ok_out.with_extension("docx.tmp").exists());
        let mut z = zip::ZipArchive::new(std::fs::File::open(&ok_out).unwrap()).unwrap();
        let mut xml = String::new();
        z.by_name("word/document.xml").unwrap().read_to_string(&mut xml).unwrap();
        assert!(!xml.is_empty());

        let _ = std::fs::remove_dir_all(&d);
    }
}
