//! Word 文档生成（纯 OOXML，无第三方文档库）
//!
//! 生成的 .docx 是 zip 包，包含：
//!   [Content_Types].xml
//!   _rels/.rels
//!   word/document.xml          正文
//!   word/styles.xml            字体样式
//!   word/_rels/document.xml.rels  图片关系
//!   word/media/*.jpeg          嵌入图片
//!   word/header1.xml / footer1.xml  页眉页脚
//!
//! 版式：
//!   - A4 竖版，上下 1.2cm / 左右 1.5cm
//!   - 汇总/明细：每栋/每户一张独立卡片（六列主表，标题 2+2+2 跨列）
//!   - 总览表：全楼状态
//!   - 明细卡片：标题条（三段居中）+ 系统状态逐行 + 异常/处理
//!   - 明细：照片与明细在同一张表内（标题行跨页重复），4 张/行，3:4
//!   - 仅导出照片（API 自定义 sections）时：每页 3 个楼栋标题 + 4 行照片

use crate::store::{ApiResult, AppState};
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use zip::write::SimpleFileOptions;

// A4 尺寸（单位：twips，1cm = 566.93）
const PAGE_W: u32 = 11906;
const PAGE_H: u32 = 16838;
const MARGIN_TOP: u32 = 1134; // 2.0cm（再加大与页眉的间距）
const MARGIN_BOTTOM: u32 = 1020; // 1.8cm
const MARGIN_LEFT: u32 = 850; // 1.5cm
const MARGIN_RIGHT: u32 = 850;
const CONTENT_W: u32 = PAGE_W - MARGIN_LEFT - MARGIN_RIGHT; // 10206
pub(crate) const TBL_IND: u32 = 285; // 表格左右缩进 0.5cm（不顶格）
pub(crate) const TABLE_W: u32 = CONTENT_W - TBL_IND * 2; // 9636（表格实际宽度）

// ---------- 页面版式（默认竖版；隐患排查整改台账用横版） ----------
/// 一份文档的页面几何。1cm = 566.93 twips，2cm = 1134 twips。
#[derive(Clone, Copy)]
pub(crate) struct PageLayout {
    pub w: u32,
    pub h: u32,
    pub mt: u32,
    pub mr: u32,
    pub mb: u32,
    pub ml: u32,
    pub header_dist: u32,
    pub footer_dist: u32,
    pub landscape: bool,
}

impl PageLayout {
    /// 既有两份报告：A4 竖版，上 2.0cm / 下 1.8cm / 左右 1.5cm。
    pub(crate) fn portrait() -> Self {
        Self {
            w: PAGE_W,
            h: PAGE_H,
            mt: MARGIN_TOP,
            mr: MARGIN_RIGHT,
            mb: MARGIN_BOTTOM,
            ml: MARGIN_LEFT,
            header_dist: 340,
            footer_dist: 340,
            landscape: false,
        }
    }

    /// 隐患排查整改台账：A4 横版，上下左右均 2cm。
    pub(crate) fn landscape_a4_2cm() -> Self {
        const M: u32 = 1134;
        Self {
            w: 16838,
            h: 11906,
            mt: M,
            mr: M,
            mb: M,
            ml: M,
            header_dist: 340,
            footer_dist: 340,
            landscape: true,
        }
    }
}

// 全文统一字体
pub(crate) const FONT: &str = "宋体";
pub(crate) const FONT_HEI: &str = "宋体";
// 表头统一底色（汇总/明细/影像一致）
pub(crate) const HEAD_BG: &str = "E8EEF6";

// ---------- 报告内嵌照片 ----------
/// 报告里每张照片的显示宽度（EMU）。4cm ≈ 1440000 EMU。
/// 要在这 4cm 里印得清楚：按 200ppi 需约 315px 宽，300ppi 需约 472px。
/// 取 450（产出 900px）已超过 300ppi，肉眼与截图对比都清晰；再高会让 Word 膨胀。
/// 早先用 480 时实际嵌入只有 240px 宽，打印明显发糊。
pub(crate) const IMG_W: u32 = 1440000;
/// 内嵌照片宽（3:4 缓存按 width*2 生成，故实际产出 900×1200）。
pub(crate) const EMBED_THUMB_WIDTH: u32 = 450;
pub(crate) const EMBED_CACHE_SUFFIX: &str = "_w450c34v4";

// ---------- 版式令牌（两份报告共用，保证视觉一致） ----------
pub(crate) const INK: &str = "1F2328"; // 正文主色
pub(crate) const RULE: &str = "D6DCE4"; // 常规边框
pub(crate) const ACCENT: &str = "A8322D"; // 强调红

// ---------- 统一汇总表：实测记录与承租单位共用 ----------
//
// 两份报告都是「一个主体一行 + 下面挂问题清单」，形式必须完全一致
// （用户明确要求：同一个工作台导出的数据不能有两套模板）。
// 这里的常量与渲染函数是唯一实现，docgen 和 tenant_docgen 都调用它。
//
/// 统一章节标题：居中、加粗、字距略开，下方一条细横线。
pub(crate) fn section_title(doc: &mut DocBuilder, text: &str) {
    doc.body.push_str(&format!(
        r#"<w:p><w:pPr><w:pBdr><w:bottom w:val="single" w:sz="6" w:space="6" w:color="{rule}"/></w:pBdr><w:spacing w:before="0" w:after="220" w:line="240" w:lineRule="auto"/><w:jc w:val="center"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="{f}" w:eastAsia="{f}" w:hAnsi="{f}"/><w:b/><w:color w:val="{ink}"/><w:spacing w:val="40"/><w:sz w:val="32"/><w:szCs w:val="32"/></w:rPr><w:t xml:space="preserve">{text}</w:t></w:r></w:p>"#,
        f = FONT_HEI, ink = INK, rule = RULE, text = esc(text)
    ));
}

/// 封面用短红线：不依赖制表符/全角横线，宽度精确、各字体下一致。
pub(crate) fn accent_rule(doc: &mut DocBuilder, width: u32) {
    doc.body.push_str(&format!(
        r#"<w:tbl><w:tblPr><w:tblW w:w="{w}" w:type="dxa"/><w:jc w:val="center"/><w:tblBorders><w:top w:val="single" w:sz="12" w:space="0" w:color="{accent}"/><w:left w:val="nil"/><w:bottom w:val="nil"/><w:right w:val="nil"/><w:insideH w:val="nil"/><w:insideV w:val="nil"/></w:tblBorders><w:tblLayout w:type="fixed"/><w:tblCellMar><w:top w:w="0" w:type="dxa"/><w:left w:w="0" w:type="dxa"/><w:bottom w:w="0" w:type="dxa"/><w:right w:w="0" w:type="dxa"/></w:tblCellMar></w:tblPr><w:tblGrid><w:gridCol w:w="{w}"/></w:tblGrid><w:tr><w:trPr><w:cantSplit/><w:trHeight w:val="0" w:hRule="exact"/></w:trPr><w:tc><w:tcPr><w:tcW w:w="{w}" w:type="dxa"/></w:tcPr><w:p><w:pPr><w:spacing w:before="0" w:after="0" w:line="20" w:lineRule="exact"/></w:pPr></w:p></w:tc></w:tr></w:tbl>"#,
        w = width, accent = ACCENT
    ));
}

/// 导出 Word（返回 JSON 结果）
pub fn export_word(
    st: &AppState,
    project: &str,
    month: &str,
    sections: Option<&Vec<Value>>,
    task: Option<&str>,
) -> ApiResult {
    let _export_guard = st.lock_exports();
    st.export_task_report(task, 5, "正在读取项目和实测记录");
    if !valid_month(month) {
        return ApiResult::err("月份格式不正确（应为 YYYY-MM）");
    }
    let proj = match st.load_project(project) {
        Ok(p) => p,
        Err(e) => return ApiResult::err(e),
    };
    let recs = match st.load_record(project, month) {
        Ok(r) => r,
        Err(e) => return ApiResult::err(e),
    };
    if recs.is_empty() {
        return ApiResult::err("本月还没有录入记录");
    }

    // 楼栋顺序 = 名称顺序（load_project 已按资源管理器同款规则排好），末尾补记录里有的遗留楼栋。
    // 该月已忽略的楼栋整体跳过：不参与汇总、总览、明细和照片。
    let ignored = crate::store::ignored_names(&proj, crate::store::IGNORE_BUILDINGS, month);
    let order: Vec<String> = proj
        .get("楼栋")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|b| {
                    b.get("名称")
                        .and_then(|n| n.as_str())
                        .map(|s| s.to_string())
                })
                .filter(|n| !ignored.iter().any(|x| x == n))
                .collect()
        })
        .unwrap_or_default();

    let mut buildings: Vec<(String, Value)> = Vec::new();
    for name in &order {
        if let Some(r) = recs.get(name) {
            buildings.push((name.clone(), r.clone()));
        }
    }
    // 配置里已经删掉、但记录还在的楼栋：追加到末尾，同样按名称排，
    // 这样报告顺序与工作台、资源管理器里的文件夹顺序一致。
    let mut orphans: Vec<String> = recs
        .keys()
        .filter(|name| !order.contains(name) && !ignored.iter().any(|x| x == *name))
        .cloned()
        .collect();
    orphans.sort_by(|a, b| crate::store::name_cmp(a, b));
    for name in orphans {
        if let Some(r) = recs.get(&name) {
            buildings.push((name, r.clone()));
        }
    }
    if buildings.is_empty() {
        return ApiResult::err("本月需要统计的楼栋都已忽略，没有可导出的内容");
    }

    // 解析导出内容
    let secs: Vec<String> = sections
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_else(|| {
            vec![
                "summary".into(),
                "overview".into(),
                "detail".into(),
                "photos".into(),
            ]
        });

    let month_label = month_label(month);
    st.export_task_report(task, 20, "正在整理楼栋与章节");
    let out_dir = st.outputs_dir();
    let mm = month_compact(month);
    let pname = proj
        .get("项目名称")
        .and_then(|v| v.as_str())
        .unwrap_or(project);
    // 文件名安全化：项目名里若含 / \ : 等字符，不能让它改变输出路径
    let file_base = AppState::safe(pname);
    // 部分章节导出必须用不同的文件名：否则会静默覆盖同月的完整报告
    // （34MB 完整件被 5KB 汇总件替换过一次）。
    let sec_suffix = sections_suffix(&secs);
    let out_path = out_dir.join(format!("{file_base}实测记录{mm}{sec_suffix}.docx"));

    // 收集图片
    let mut media: Vec<(String, PathBuf)> = Vec::new();
    let mut doc = DocBuilder::new();
    doc.media_base = month.to_string();

    // 封面
    st.export_task_report(task, 28, "正在生成封面与汇总");
    build_cover(&mut doc, &proj, &month_label, st);

    // 汇总
    if secs.iter().any(|s| s == "summary") {
        build_summary(&mut doc, &buildings, &proj, &month_label);
    }

    // 总览
    if secs.iter().any(|s| s == "overview") {
        page_break(&mut doc);
        build_overview(&mut doc, &buildings, &order);
    }

    // 明细（含照片时，每栋楼照片直接跟在明细卡片后，与承租单位报告一致）
    let with_detail = secs.iter().any(|s| s == "detail");
    let with_photos = secs.iter().any(|s| s == "photos");
    if with_photos {
        st.export_task_report(task, 32, "正在准备现场照片（首次较慢）");
        // 关键性能步骤：先并行生成缺失的 3:4 缩略图缓存
        // （266 张原图串行解码要 3 分钟；8 线程并行 + 写缓存后，第二次导出 <2 秒）
        prepare_thumbnails(st, project, month, &buildings, task);
        if st.export_task_is_cancelled(task) {
            return ApiResult::err("导出已取消");
        }
        st.export_task_report(task, 66, "照片准备完成，正在排版");
    }
    if with_detail {
        st.export_task_report(task, 70, "正在写入实测明细");
        page_break(&mut doc);
        build_detail(
            &mut doc,
            &buildings,
            with_photos,
            st,
            project,
            month,
            &mut media,
        );
        st.export_task_report(task, 84, "实测明细排版完成");
    }

    // 仅导出照片（API 自定义 sections）时，保留独立的影像章节与精确分页。
    // 常规「全套 / 仅明细」都已把照片并进各楼栋明细，不再重复这一节。
    if with_photos && !with_detail {
        st.export_task_report(task, 70, "正在写入现场影像章节");
        page_break(&mut doc);
        build_photos(&mut doc, &buildings, st, project, month, &mut media);
        st.export_task_report(task, 86, "现场影像排版完成");
    }

    // 写出 zip
    st.export_task_report(task, 92, "正在打包 Word 文件");
    match write_docx(&out_path, &doc, &media, &month_label) {
        Ok(_) => ApiResult::data(json!({
            "filename": out_path.file_name().map(|n| n.to_string_lossy().to_string()),
            "path": download_url(&out_path, &st.root),
            "size": std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0),
        })),
        Err(e) => ApiResult::err(format!("生成失败：{e}")),
    }
}

/// 实测日期的两段式展示：主日期 + 补测日期说明。
///
/// 汇总/明细卡片的日期栏只占三分之一宽度，把
/// `2026-11-02、2026-12-04、2026-12-08（补测）` 塞进一行会折成两行、
/// 还容易断在年份中间，很难看。改成主日期占标题行，补测日期另起一行小字：
/// 主日期 `2026-11-03`，补测说明 `补测：11-07、11-12`。
/// 补测日期与主日期同年时省略年份（栏窄、更整齐），跨年时保留年份避免歧义。
/// 老记录没有「补测日期」字段，返回 (主日期, "")。
pub(crate) fn record_date_parts(rec: &Value) -> (String, String) {
    let main = rec
        .get("日期")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let mut extras: Vec<String> = Vec::new();
    if let Some(arr) = rec.get("补测日期").and_then(|v| v.as_array()) {
        for d in arr {
            if let Some(s) = d.as_str().map(|x| x.trim()).filter(|x| !x.is_empty()) {
                if s != main && !extras.iter().any(|p| p == s) {
                    extras.push(s.to_string());
                }
            }
        }
    }
    if extras.is_empty() {
        return (main, String::new());
    }
    // 同年只写 MM-DD；跨年或格式异常时保留完整日期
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
            if same {
                d[5..].to_string()
            } else {
                d.clone()
            }
        })
        .collect();
    (main, format!("补测：{}", shown.join("、")))
}

/// 部分章节导出时给文件名加后缀，避免覆盖同月的完整报告。
/// 返回空串表示导出的是完整报告，沿用原文件名。
pub(crate) fn sections_suffix(secs: &[String]) -> &'static str {
    let full = ["summary", "overview", "detail", "photos"]
        .iter()
        .all(|s| secs.iter().any(|x| x == s));
    let only =
        |allowed: &[&str]| !secs.is_empty() && secs.iter().all(|s| allowed.contains(&s.as_str()));
    if full {
        ""
    } else if only(&["summary", "overview"]) {
        "汇总"
    } else if only(&["detail", "photos"]) {
        "明细影像"
    } else {
        "部分章节"
    }
}

pub(crate) fn valid_month(month: &str) -> bool {
    let b = month.as_bytes();
    if !(b.len() == 7
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit))
    {
        return false;
    }
    matches!(month[5..7].parse::<u32>(), Ok(1..=12))
}

/// "2026-10" → "2610"（与历史导出文件名保持一致）
pub(crate) fn month_compact(month: &str) -> String {
    if valid_month(month) {
        format!("{}{}", &month[2..4], &month[5..7])
    } else {
        month.replace('-', "")
    }
}

pub(crate) fn month_label(month: &str) -> String {
    if valid_month(month) {
        let y = &month[..4];
        let m: u32 = month[5..7].parse().unwrap_or(1);
        format!("{y}年{m}月")
    } else {
        month.to_string()
    }
}

// ==================== 文档构建器 ====================

pub struct DocBuilder {
    pub body: String,
    pub media_base: String,
}

impl DocBuilder {
    pub(crate) fn new() -> Self {
        Self {
            body: String::new(),
            media_base: String::new(),
        }
    }
}

pub(crate) fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            // XML 1.0 只允许 \t \n \r 这三个 C0 控制字符；
            // 其余控制字符会让 Word 判定文档损坏（导出成功但打不开）。
            '\t' | '\n' | '\r' => out.push(ch),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}
#[allow(clippy::too_many_arguments)]
/// 段落
pub(crate) fn para(
    doc: &mut DocBuilder,
    text: &str,
    size_half_pt: u32,
    bold: bool,
    align: &str,
    font: &str,
    color: &str,
    space_before: u32,
    space_after: u32,
) {
    let jc = if align.is_empty() {
        String::new()
    } else {
        format!("<w:jc w:val=\"{align}\"/>")
    };
    let b = if bold { "<w:b/>" } else { "" };
    let col = if color.is_empty() {
        String::new()
    } else {
        format!("<w:color w:val=\"{color}\"/>")
    };
    // 模板里的多行文字（报告说明/结尾说明等）必须逐行成段，
    // 直接把 \n 塞进 <w:t> 会被 Word 当成空格，用户看到的换行会丢。
    let lines: Vec<&str> = text.split('\n').collect();
    let last = lines.len().saturating_sub(1);
    for (i, line) in lines.iter().enumerate() {
        let before = if i == 0 { space_before } else { 0 };
        let after = if i == last { space_after } else { 0 };
        doc.body.push_str(&format!(
            r#"<w:p><w:pPr><w:spacing w:before="{before}" w:after="{after}"/>{jc}</w:pPr><w:r><w:rPr><w:rFonts w:ascii="{font}" w:eastAsia="{font}" w:hAnsi="{font}"/>{b}{col}<w:sz w:val="{size_half_pt}"/><w:szCs w:val="{size_half_pt}"/></w:rPr><w:t xml:space="preserve">{}</w:t></w:r></w:p>"#,
            esc(line)
        ));
    }
}

/// 带首行缩进的段落（中文正文习惯：首行空两格）
/// 带首行缩进的段落（中文正文习惯：首行空两格）
#[allow(clippy::too_many_arguments)]
pub(crate) fn para_first_line(
    doc: &mut DocBuilder,
    text: &str,
    size_half_pt: u32,
    align: &str,
    font: &str,
    first_line: u32,
    space_before: u32,
    space_after: u32,
) {
    let jc = if align.is_empty() {
        String::new()
    } else {
        format!("<w:jc w:val=\"{align}\"/>")
    };
    let lines: Vec<&str> = text.split('\n').collect();
    let last = lines.len().saturating_sub(1);
    for (i, line) in lines.iter().enumerate() {
        let before = if i == 0 { space_before } else { 0 };
        let after = if i == last { space_after } else { 0 };
        doc.body.push_str(&format!(
            r#"<w:p><w:pPr><w:spacing w:before="{before}" w:after="{after}"/><w:ind w:firstLine="{first_line}"/>{jc}</w:pPr><w:r><w:rPr><w:rFonts w:ascii="{font}" w:eastAsia="{font}" w:hAnsi="{font}"/><w:sz w:val="{size_half_pt}"/><w:szCs w:val="{size_half_pt}"/></w:rPr><w:t xml:space="preserve">{}</w:t></w:r></w:p>"#,
            esc(line)
        ));
    }
}
pub(crate) fn page_break(doc: &mut DocBuilder) {
    doc.body.push_str(
        r#"<w:p><w:pPr><w:pageBreakBefore/><w:spacing w:before="0" w:after="0" w:line="20" w:lineRule="exact"/><w:rPr><w:sz w:val="2"/><w:szCs w:val="2"/></w:rPr></w:pPr></w:p>"#,
    );
}

/// 表格开始
/// ⚠️ CT_TblPr 子元素有严格顺序：tblW → jc → tblInd → tblBorders → tblLayout
///    顺序错误 Word 会判定文件损坏（"Word 在试图打开文件时遇到错误"）
pub(crate) fn table_start(doc: &mut DocBuilder, widths: &[u32], borders: bool) {
    let total: u32 = widths.iter().sum();
    doc.body.push_str("<w:tbl><w:tblPr>");
    doc.body
        .push_str(&format!("<w:tblW w:w=\"{total}\" w:type=\"dxa\"/>"));
    // 显式居中（jc 必须在 tblInd 之前）；表格宽度比内容区窄 2×TBL_IND，
    // 居中后左右留白相等，不再靠左缩进模拟居中。
    doc.body.push_str("<w:jc w:val=\"center\"/>");
    doc.body.push_str("<w:tblInd w:w=\"0\" w:type=\"dxa\"/>");
    if borders {
        doc.body.push_str(
            r#"<w:tblBorders>
<w:top w:val="single" w:sz="4" w:space="0" w:color="D6DCE4"/>
<w:left w:val="single" w:sz="4" w:space="0" w:color="D6DCE4"/>
<w:bottom w:val="single" w:sz="4" w:space="0" w:color="D6DCE4"/>
<w:right w:val="single" w:sz="4" w:space="0" w:color="D6DCE4"/>
<w:insideH w:val="single" w:sz="4" w:space="0" w:color="D6DCE4"/>
<w:insideV w:val="single" w:sz="4" w:space="0" w:color="D6DCE4"/>
</w:tblBorders>"#,
        );
    } else {
        doc.body.push_str("<w:tblBorders>");
        for side in ["top", "left", "bottom", "right", "insideH", "insideV"] {
            doc.body.push_str(&format!(
                "<w:{side} w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"000000\"/>"
            ));
        }
        doc.body.push_str("</w:tblBorders>");
    }
    doc.body.push_str("<w:tblLayout w:type=\"fixed\"/>");
    // 单元格上下边距归零：默认上下各 0.19cm，4 行照片会因此多占 1.5cm 导致溢出成空白页
    doc.body.push_str(
        r#"<w:tblCellMar><w:top w:w="0" w:type="dxa"/><w:left w:w="105" w:type="dxa"/><w:bottom w:w="0" w:type="dxa"/><w:right w:w="105" w:type="dxa"/></w:tblCellMar>"#,
    );
    doc.body.push_str("</w:tblPr><w:tblGrid>");
    for w in widths {
        doc.body.push_str(&format!("<w:gridCol w:w=\"{w}\"/>"));
    }
    doc.body.push_str("</w:tblGrid>");
}

pub(crate) fn table_end(doc: &mut DocBuilder) {
    doc.body.push_str("</w:tbl>");
}

/// 行（高度 atLeast，cantSplit）
pub(crate) fn row_start(doc: &mut DocBuilder, height_twips: u32, header: bool) {
    row_start_keep(doc, height_twips, header, false)
}

/// 行开始；keep_next 仅为兼容旧调用保留。
/// ⚠️ w:keepNext 不是 w:trPr 的合法子元素，写在 trPr 里 Word 会直接忽略；
///    需要“标题行跟下一行同页”时，应在单元格段落里写 <w:keepNext/>。
pub(crate) fn row_start_keep(
    doc: &mut DocBuilder,
    height_twips: u32,
    header: bool,
    _keep_next: bool,
) {
    doc.body.push_str("<w:tr><w:trPr>");
    // CT_TrPr 子元素顺序：cantSplit → trHeight → tblHeader
    doc.body.push_str(&format!(
        "<w:cantSplit/><w:trHeight w:val=\"{height_twips}\" w:hRule=\"atLeast\"/>"
    ));
    if header {
        doc.body.push_str("<w:tblHeader/>");
    }
    doc.body.push_str("</w:trPr>");
}

pub(crate) fn row_end(doc: &mut DocBuilder) {
    doc.body.push_str("</w:tr>");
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
/// 单元格（可多段落、可背景色）
pub(crate) fn cell(doc: &mut DocBuilder, width: u32, text: &str, opts: CellOpts) {
    doc.body.push_str(&format!(
        "<w:tc><w:tcPr><w:tcW w:w=\"{width}\" w:type=\"dxa\"/>"
    ));
    if let Some(bg) = opts.bg {
        doc.body.push_str(&format!(
            "<w:shd w:val=\"clear\" w:color=\"auto\" w:fill=\"{bg}\"/>"
        ));
    }
    if opts.vcenter {
        doc.body.push_str("<w:vAlign w:val=\"center\"/>");
    }
    doc.body.push_str("</w:tcPr>");
    // 多行文本拆段落；“1. 正文”这类编号行用制表位 + 悬挂缩进，
    // 保证换行后正文仍与第一行正文左对齐（10.、11. 也不会错位）。
    for line in text.split('\n') {
        let jc = if opts.align.is_empty() {
            String::new()
        } else {
            format!("<w:jc w:val=\"{}\"/>", opts.align)
        };
        let b = if opts.bold { "<w:b/>" } else { "" };
        let col = if opts.color.is_empty() {
            String::new()
        } else {
            format!("<w:color w:val=\"{}\"/>", opts.color)
        };
        let kn = if opts.keep_next { "<w:keepNext/>" } else { "" };
        let rpr = format!(
            r#"<w:rPr><w:rFonts w:ascii="{font}" w:eastAsia="{font}" w:hAnsi="{font}"/>{b}{col}<w:sz w:val="{sz}"/><w:szCs w:val="{sz}"/></w:rPr>"#,
            font = opts.font,
            sz = opts.size,
        );
        if let Some((num, body)) = split_numbered_line(line) {
            doc.body.push_str(&format!(
                r#"<w:p><w:pPr>{kn}<w:tabs><w:tab w:val="left" w:pos="420"/></w:tabs><w:spacing w:before="{sb}" w:after="{sa}" w:line="240" w:lineRule="auto"/><w:ind w:left="420" w:hanging="420"/>{jc}</w:pPr><w:r>{rpr}<w:t xml:space="preserve">{num}.</w:t></w:r><w:r>{rpr}<w:tab/><w:t xml:space="preserve">{body}</w:t></w:r></w:p>"#,
                rpr = rpr,
                num = esc(num),
                body = esc(body),
                sb = opts.space_before,
                sa = opts.space_after,
            ));
        } else {
            doc.body.push_str(&format!(
                r#"<w:p><w:pPr>{kn}<w:spacing w:before="{sb}" w:after="{sa}" w:line="240" w:lineRule="auto"/>{jc}</w:pPr><w:r>{rpr}<w:t xml:space="preserve">{text}</w:t></w:r></w:p>"#,
                rpr = rpr,
                text = esc(line),
                sb = opts.space_before,
                sa = opts.space_after,
            ));
        }
    }
    doc.body.push_str("</w:tc>");
}

#[derive(Clone)]
pub struct CellOpts {
    pub size: u32,
    pub bold: bool,
    pub align: String,
    pub font: String,
    pub color: String,
    pub bg: Option<String>,
    pub vcenter: bool,
    pub space_before: u32,
    pub space_after: u32,
    /// 段落级 keepNext：让本段与下一段同页（表格行阻止跨页的正确做法）
    pub keep_next: bool,
}

impl Default for CellOpts {
    fn default() -> Self {
        Self {
            size: 21, // 10.5pt
            bold: false,
            align: String::new(),
            font: FONT.to_string(),
            color: String::new(),
            bg: None,
            vcenter: true,
            space_before: 20,
            space_after: 20,
            keep_next: false,
        }
    }
}

// ==================== 各版块 ====================

/// 统一的封面骨架：两个报告模板都走这里，保证首页标题、月份、分隔线、信息表位置一致。
pub(crate) fn cover_shell(
    doc: &mut DocBuilder,
    title: &str,
    month_label: &str,
    note: &str,
    rows: &[(&str, &str)],
) {
    // 封面垂直节奏（固定几何，不靠试错空行）：
    // 宋体度量：ascent 220/256 + descent 36/256 + lineGap 36/256 = 292/256 = 1.140625 em
    // 单倍行高 = 字号(pt) × 1.140625 × 20 twips
    //   40 号标题   ≈ 912 twips
    //   21 号空行   ≈ 479 twips
    // 「标题上边距」= 7 个五号空行 ≈ 3353 twips（从页面上边距往下到标题文字顶部）
    // 「信息表下边距」= 页面下边距往上到信息表最后一行文字底部，取同一数值。
    const TOP_BLANK: usize = 7;

    // 1) 标题上方留白：7 行五号空段
    for _ in 0..TOP_BLANK {
        para(doc, "", 21, false, "center", FONT, "", 0, 0);
    }
    // 2) 标题块
    para(doc, title, 40, true, "center", FONT_HEI, "", 200, 200);
    para(
        doc,
        &format!("（{month_label}）"),
        30,
        false,
        "center",
        FONT,
        "6B7280",
        100,
        300,
    );
    accent_rule(doc, 2400);
    para(doc, "", 10, false, "center", FONT, "", 0, 420);
    para(doc, note, 20, false, "center", FONT, "6B7280", 200, 400);

    // 3) 标题块与信息表之间的留白（精确到 twips，保证上下留白严格相等）。
    //    可用高度 14684 = 上留白 1677 + 标题块 3300 + 间隔 + 信息表 1918 + 下留白 1677
    //    ⇒ 间隔 = 6112 twips。用一个固定高度的空段实现，避免整数空行带来的累积误差。
    const GAP_TWIPS: u32 = 6112;
    doc.body.push_str(&format!(
        r#"<w:p><w:pPr><w:spacing w:before="0" w:after="0" w:line="{gap}" w:lineRule="exact"/><w:rPr><w:sz w:val="2"/><w:szCs w:val="2"/></w:rPr></w:pPr></w:p>"#,
        gap = GAP_TWIPS
    ));
    let label_w = 2000u32;
    let value_w = 5000u32;
    let tbl_w = label_w + value_w;
    doc.body.push_str(&format!(
        "<w:tbl><w:tblPr><w:tblpPr w:leftFromText=\"0\" w:rightFromText=\"0\" w:vertAnchor=\"text\" w:horzAnchor=\"margin\" w:tblpXSpec=\"center\"/><w:tblW w:w=\"{tw}\" w:type=\"dxa\"/><w:tblBorders>",
        tw = tbl_w
    ));
    for side in ["top", "left", "bottom", "right", "insideH", "insideV"] {
        doc.body.push_str(&format!("<w:{side} w:val=\"nil\"/>"));
    }
    doc.body
        .push_str("</w:tblBorders><w:tblLayout w:type=\"fixed\"/></w:tblPr>");
    doc.body.push_str(&format!(
        "<w:tblGrid><w:gridCol w:w=\"{label_w}\"/><w:gridCol w:w=\"{value_w}\"/></w:tblGrid>"
    ));
    for (k, v) in rows {
        doc.body.push_str("<w:tr><w:trPr><w:cantSplit/></w:trPr>");
        doc.body.push_str(&format!(
            r#"<w:tc><w:tcPr><w:tcW w:w="{label_w}" w:type="dxa"/><w:vAlign w:val="center"/></w:tcPr><w:p><w:pPr><w:spacing w:before="80" w:after="80" w:line="240" w:lineRule="auto"/><w:jc w:val="left"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="{f}" w:eastAsia="{f}" w:hAnsi="{f}"/><w:sz w:val="28"/><w:szCs w:val="28"/></w:rPr><w:t xml:space="preserve">{k}：</w:t></w:r></w:p></w:tc>"#,
            label_w = label_w,
            f = FONT,
            k = esc(k)
        ));
        let v = if v.trim().is_empty() { "—" } else { v };
        doc.body.push_str(&format!(
            r#"<w:tc><w:tcPr><w:tcW w:w="{value_w}" w:type="dxa"/><w:vAlign w:val="center"/></w:tcPr><w:p><w:pPr><w:spacing w:before="80" w:after="80" w:line="240" w:lineRule="auto"/><w:jc w:val="left"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="{f}" w:eastAsia="{f}" w:hAnsi="{f}"/><w:sz w:val="28"/><w:szCs w:val="28"/></w:rPr><w:t xml:space="preserve">{v}</w:t></w:r></w:p></w:tc>"#,
            value_w = value_w,
            f = FONT,
            v = esc(v)
        ));
        doc.body.push_str("</w:tr>");
    }
    doc.body.push_str("</w:tbl>");
    // 信息表下边距已由上面的精确间隔反推为 1677 twips（= 标题上边距），无需再补空段。
}
fn build_cover(doc: &mut DocBuilder, proj: &Value, month_label: &str, st: &AppState) {
    let _ = st;
    let pname = proj.get("项目名称").and_then(|v| v.as_str()).unwrap_or("");
    let comp = proj.get("维保单位").and_then(|v| v.as_str()).unwrap_or("");
    let staff = proj.get("维保人员").and_then(|v| v.as_str()).unwrap_or("");
    // 数据键沿用旧名「技术负责人」，界面与报告统一显示为「项目负责人」
    let leader = proj
        .get("技术负责人")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    cover_shell(
        doc,
        "消 防 设 施 维 保 实 测 记 录",
        month_label,
        "建筑消防设施月度检查",
        &[
            ("项目名称", pname),
            ("维保单位", comp),
            ("维保人员", staff),
            ("项目负责人", leader),
        ],
    );
}
fn build_summary(
    doc: &mut DocBuilder,
    buildings: &[(String, Value)],
    proj: &Value,
    month_label: &str,
) {
    // 统计
    let mut total_abn = 0usize;
    // 被标成“部分异常”的系统数：可能一条描述都没填，
    // 这时汇总不能说“各项正常”（明细/总览里明明打着 ▲）。
    let mut abn_sys = 0usize;
    let mut locs = Vec::new();
    let mut top: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for (bname, rec) in buildings {
        let mut has = false;
        if let Some(sys) = rec.get("系统").and_then(|v| v.as_array()) {
            for s in sys {
                if s.get("状态").and_then(|v| v.as_str()) != Some("正常") {
                    abn_sys += 1;
                }
                if let Some(abn) = s.get("异常").and_then(|v| v.as_array()) {
                    for a in abn {
                        // 新条目必有「类型」；旧条目只有「描述」。两者有其一就算一条异常。
                        let has_type = a
                            .get("类型")
                            .and_then(|v| v.as_str())
                            .map(|x| !x.trim().is_empty())
                            .unwrap_or(false);
                        let has_desc = a
                            .get("描述")
                            .and_then(|v| v.as_str())
                            .map(|x| !x.trim().is_empty())
                            .unwrap_or(false);
                        if has_type || has_desc {
                            total_abn += 1;
                            has = true;
                            let sn = s.get("名称").and_then(|v| v.as_str()).unwrap_or("");
                            *top.entry(sn.to_string()).or_insert(0) += 1;
                        }
                    }
                }
            }
        }
        if has {
            locs.push(bname.clone());
        }
    }
    let pname = proj.get("项目名称").and_then(|v| v.as_str()).unwrap_or("");
    let mut sorted: Vec<_> = top.into_iter().collect();
    sorted.sort_by_key(|a| std::cmp::Reverse(a.1));
    let top_str = sorted
        .iter()
        .take(3)
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join("、");

    page_break(doc);
    section_title(doc, "实测记录异常汇总");
    let intro = if total_abn > 0 {
        format!(
            "{month_label}{pname}消防维保实测中，共发现异常问题{total_abn}项，涉及{}个部位，主要涉及{top_str}；各楼栋实测详情及现场照片见“实测记录明细”。",
            locs.len()
        )
    } else if abn_sys > 0 {
        format!(
            "{month_label}{pname}消防维保实测中，有{abn_sys}个系统标记为部分异常，未填写具体异常描述；各楼栋实测详情及现场照片见“实测记录明细”。"
        )
    } else {
        format!("{month_label}{pname}消防维保实测中，各项消防设施运行正常，未发现异常问题。")
    };
    para_first_line(doc, &intro, 21, "both", FONT, 420, 60, 120);

    // 统一汇总表：与承租单位报告完全同一套版式。
    // 首行三栏等宽（日期 | 楼栋 | 结论）：日期与下方标签左对齐，楼栋/结论居中。
    let mut rows: Vec<SummaryRow> = Vec::new();
    for (bname, rec) in buildings {
        let mut items: Vec<String> = Vec::new();
        let mut abn_sys_count = 0usize;
        if let Some(sys) = rec.get("系统").and_then(|v| v.as_array()) {
            for s in sys {
                let sn = s.get("名称").and_then(|v| v.as_str()).unwrap_or("");
                if s.get("状态").and_then(|v| v.as_str()) != Some("正常") {
                    abn_sys_count += 1;
                }
                let mut descs: Vec<String> = Vec::new();
                if let Some(abn) = s.get("异常").and_then(|v| v.as_array()) {
                    for a in abn {
                        if let Some(label) = anomaly_label(a) {
                            if !descs.iter().any(|x| x == &label) {
                                descs.push(label);
                            }
                        }
                    }
                }
                if !descs.is_empty() {
                    items.push(format!("{sn}：{}", descs.join("；")));
                }
            }
        }
        if items.is_empty() && abn_sys_count == 0 {
            continue;
        }

        let handle = rec
            .get("处理情况")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();

        // 结论栏：有条目写「异常 N 项」，否则写「部分异常」（标了异常但没填描述）
        let count_txt = if items.is_empty() {
            "部分异常".to_string()
        } else {
            format!("异常 {} 项", items.len())
        };

        // 标题三段：日期 | 楼栋 | 结论。日期在首栏（用户要求「日期在前」）。
        // 补测日期单独放第二行小字，避免主日期被挤得折行。
        let (date, date_note) = record_date_parts(rec);
        let header_date = if date.is_empty() {
            "—".to_string()
        } else {
            format!("实测日期：{date}")
        };
        rows.push(SummaryRow {
            // 日期优先放在第一栏；实测报告不显示序号
            date: header_date,
            name: bname.clone(),
            name_note: String::new(),
            date_note,
            verdict: count_txt,
            verdict_color: "B42318",
            // 汇总/明细正文统一用「·」表示异常条目；▲ 只保留在总览图例里
            verdict_icon: "·",
            verdict_icon_color: "B42318",
            problems: items,
            problems_label: "异常问题：",
            handle: handle.to_string(),
        });
    }
    summary_table(doc, &rows);
    let _ = month_label;
}

fn build_overview(doc: &mut DocBuilder, buildings: &[(String, Value)], order: &[String]) {
    section_title(doc, "全楼状态总览");
    // 图例放在表格上方：表格填满页面时不会把图例单独挤到下一页形成空白页
    para_first_line(
        doc,
        "图例：✓ 正常    ▲ 部分异常    — 未检测",
        18,
        "left",
        FONT,
        285,
        0,
        100,
    );
    // 系统列
    let mut systems: Vec<String> = Vec::new();
    for (_, rec) in buildings {
        if let Some(sys) = rec.get("系统").and_then(|v| v.as_array()) {
            for s in sys {
                let n = s.get("名称").and_then(|v| v.as_str()).unwrap_or("");
                if !n.is_empty() && !systems.contains(&n.to_string()) {
                    systems.push(n.to_string());
                }
            }
        }
    }
    if systems.is_empty() {
        para(
            doc,
            "（本月无系统数据）",
            21,
            false,
            "center",
            FONT,
            "",
            100,
            100,
        );
        return;
    }

    // 第一列楼栋 + 系统列
    let n_sys = systems.len();
    let first_w = 1700u32;
    // 列宽按系统数均分，必须保证总和不超过表格宽度：
    // 以前用 .max(500) 兜底，系统数超过 15 个时会把表格撑出页边距。
    let sys_w = if n_sys > 0 {
        ((TABLE_W - first_w) / n_sys as u32).max(1)
    } else {
        1000
    };
    let mut widths = vec![first_w];
    widths.extend(std::iter::repeat_n(sys_w, n_sys));

    table_start(doc, &widths, true);
    // 行高随楼栋数自适应：少楼栋保持宽松，楼栋多时自动收紧，
    // 尽量把总览放一页；再多则正常跨页，表头会重复。
    let n_bld = buildings.len().max(1) as u32;
    // 预留标题/图例/表头的空间，行高随楼栋数收紧；实测 30 栋可一页放下
    let row_h = (11800u32 / n_bld).clamp(320, 440);
    row_start(doc, 440, true);
    let o = CellOpts {
        bold: true,
        align: "center".into(),
        bg: Some(HEAD_BG.into()),
        size: 21,
        ..Default::default()
    };
    cell(doc, first_w, "楼栋", o.clone());
    for s in &systems {
        cell(doc, sys_w, s, o.clone());
    }
    row_end(doc);

    let _ = order;
    for (bname, rec) in buildings {
        row_start(doc, row_h, false);
        let o = CellOpts {
            size: 21,
            align: "center".into(),
            ..Default::default()
        };
        cell(doc, first_w, bname, o);
        for sname in &systems {
            let mut found = None;
            if let Some(sys) = rec.get("系统").and_then(|v| v.as_array()) {
                for s in sys {
                    if s.get("名称").and_then(|v| v.as_str()) == Some(sname.as_str()) {
                        let ok = s.get("状态").and_then(|v| v.as_str()) == Some("正常");
                        found = Some(ok);
                        break;
                    }
                }
            }
            let (txt, color) = match found {
                Some(true) => ("✓", "067647"),
                Some(false) => ("▲", "FF0000"),
                None => ("—", "6B7280"),
            };
            let o = CellOpts {
                size: 21,
                align: "center".into(),
                color: color.into(),
                ..Default::default()
            };
            cell(doc, sys_w, txt, o);
        }
        row_end(doc);
    }
    table_end(doc);
}

/// 下载 URL：相对路径逐段百分号编码。
/// 不编码时，项目名里的 `#` 会被浏览器当成片段（请求被截断成 404），
/// `%20` 会被解码成空格，同样找不到文件。
pub(crate) fn download_url(out_path: &std::path::Path, root: &std::path::Path) -> String {
    let rel = out_path
        .strip_prefix(root)
        .unwrap_or(out_path)
        .to_string_lossy()
        .replace('\\', "/");
    let encoded = rel
        .split('/')
        .map(crate::web::pct_encode)
        .collect::<Vec<_>>()
        .join("/");
    format!("/download/{encoded}")
}

/// 异常条目的展示文本：描述（旧记录里的设备/楼层/位置字段不再显示）。
/// 报告统一为「系统：问题」，楼层位置写在描述里即可。
pub(crate) fn anomaly_label(a: &Value) -> Option<String> {
    // 新条目：类型（点选，必填）+ 补充描述（可选）；旧条目：只有描述。
    // 正文 = 类型，补充描述非空且不同于类型时用「类型（补充）」。
    let d = a.get("描述").and_then(|v| v.as_str()).unwrap_or("").trim();
    let t = a
        .get("类型")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .unwrap_or("");
    let body_text = if t.is_empty() {
        // 旧数据或手工数据：只有描述
        if d.is_empty() {
            return None;
        }
        d.to_string()
    } else if !d.is_empty() && d != t {
        format!("{t}（{d}）")
    } else {
        t.to_string()
    };
    Some(body_text)
}

/// 明细标题条的状态文案：只要有一个系统不是“正常”，标题就不能写“正常”。
/// abn_count 只统计“有描述”的异常条数，所以系统被标成部分异常但没填描述时
/// abn_count 仍是 0——以前这里会写成“✓ 正常”，与下面“▲ 系统：部分异常”自相矛盾。
fn detail_header_status(any_abn: bool, abn_count: usize) -> (&'static str, &'static str, String) {
    // 图标位仍返回「·」，正文/汇总保持一致；▲ 只出现在总览图例里。
    if !any_abn {
        ("✓", "067647", "正常".to_string())
    } else if abn_count > 0 {
        ("·", "B42318", format!("异常 {abn_count} 项"))
    } else {
        ("·", "B42318", "部分异常".to_string())
    }
}

/// 汇总表的一行数据。
///
/// 实测记录与承租单位共用这一个渲染器。版式以承租报告「检查情况汇总」为基准：
///   标题行：三栏等宽，日期左对齐、名称/结论居中
///   问题行：左侧「发现问题：/异常问题：」标签格 + 右侧逐条问题清单
///   处理情况：单独的「标签格 + 内容格」一行（仅实测报告可能填写）
pub(crate) struct SummaryRow {
    pub date: String,
    pub name: String,
    pub name_note: String,
    /// 日期下方的补测说明（灰色小字）；没有补测就为空串。
    pub date_note: String,
    pub verdict: String,
    pub verdict_color: &'static str,
    pub verdict_icon: &'static str,
    pub verdict_icon_color: &'static str,
    pub problems: Vec<String>,
    pub problems_label: &'static str,
    pub handle: String,
}

/// 渲染统一汇总表。
///
/// 每个主体（楼栋 / 承租单位）单独一张卡片式表格：
/// - 标题行三栏等宽：日期左对齐（与正文标签同起点），名称/结论居中
/// - 问题行由「标签 1 列 + 内容 5 列」两格组成；标签与首条同排，后续每条一行
/// - 处理情况同样为「标签 1 列 + 内容 5 列」一行
///
/// 独立成表 + 行级 cantSplit 后，一个主体不会从页底断成“下一页只剩问题清单”
/// 的无标题残块；相邻卡片用小段隔开，Word 不会把两张表合并。
pub(crate) fn summary_table(doc: &mut DocBuilder, rows: &[SummaryRow]) {
    for (i, row) in rows.iter().enumerate() {
        if i > 0 {
            card_gap(doc);
        }
        let sections = summary_sections(row);
        card_block(doc, row, &sections, None);
    }
}

/// 卡片之间的分隔段。高度很小，同时阻止 Word 把相邻表格合并成一张。
fn card_gap(doc: &mut DocBuilder) {
    doc.body.push_str(
        r#"<w:p><w:pPr><w:spacing w:before="0" w:after="16" w:line="20" w:lineRule="exact"/><w:rPr><w:sz w:val="2"/><w:szCs w:val="2"/></w:rPr></w:pPr></w:p>"#,
    );
}

/// 卡片正文的一节：左侧标签 + 右侧内容。
/// 用同一行的两个真实单元格排版，不再依赖制表位/悬挂缩进，
/// 这样 Word、WPS、Office Online 的渲染结果一致，首行不会跑偏。
struct CardSection {
    label: String,
    body: String,
    /// 本节上方是否保留浅灰分隔线（标题下第一行、处理情况行保留）。
    top_line: bool,
}

/// 明细卡片附带的照片：与卡片正文同表渲染，标题行随表格跨页重复。
struct CardPhotos<'a> {
    st: &'a AppState,
    project: &'a str,
    month: &'a str,
    building: &'a str,
    media: &'a mut Vec<(String, PathBuf)>,
}

/// 单张卡片：外框 + 标题行（日期|名称|结论）+ 正文各节（+ 可选照片行）。
///
/// 表格用 12 列网格：标题三栏各跨 4 列，正文「标签 2 列 + 内容 10 列」，
/// 照片每张跨 3 列（一行 4 张）。这样照片能和明细放在**同一张表**里，
/// 标题行设成 tblHeader，照片跨页时每页顶部都会重复「日期|楼栋|结论」。
fn card_block(
    doc: &mut DocBuilder,
    row: &SummaryRow,
    sections: &[CardSection],
    photos: Option<CardPhotos<'_>>,
) {
    let col = TABLE_W / 12;
    let widths = [col; 12];
    let header_cols = [col * 4; 3];

    doc.body.push_str(&format!(
        r#"<w:tbl><w:tblPr><w:tblW w:w="{tw}" w:type="dxa"/><w:jc w:val="center"/><w:tblInd w:w="0" w:type="dxa"/><w:tblBorders><w:top w:val="single" w:sz="6" w:space="0" w:color="{rule}"/><w:left w:val="single" w:sz="6" w:space="0" w:color="{rule}"/><w:bottom w:val="single" w:sz="6" w:space="0" w:color="{rule}"/><w:right w:val="single" w:sz="6" w:space="0" w:color="{rule}"/><w:insideH w:val="single" w:sz="4" w:space="0" w:color="E9EDF2"/><w:insideV w:val="none" w:sz="0" w:space="0" w:color="auto"/></w:tblBorders><w:tblLayout w:type="fixed"/><w:tblCellMar><w:top w:w="0" w:type="dxa"/><w:left w:w="120" w:type="dxa"/><w:bottom w:w="0" w:type="dxa"/><w:right w:w="120" w:type="dxa"/></w:tblCellMar></w:tblPr><w:tblGrid>{grid}</w:tblGrid>"#,
        tw = TABLE_W,
        rule = RULE,
        grid = widths.iter().map(|w| format!(r#"<w:gridCol w:w="{w}"/>"#)).collect::<String>(),
    ));

    // ---- 标题行：日期 | 名称 | 结论，三栏等宽；日期左对齐，后两格居中 ----
    // tblHeader：照片多时表格会跨页，续页重复这一行作为“小标题”。
    row_start(doc, 420, true);
    for (i, span) in header_cols.iter().enumerate() {
        doc.body.push_str(&format!(
            r#"<w:tc><w:tcPr><w:tcW w:w="{w}" w:type="dxa"/><w:gridSpan w:val="4"/><w:tcBorders><w:top w:val="single" w:sz="8" w:space="0" w:color="{rule}"/></w:tcBorders><w:shd w:val="clear" w:color="auto" w:fill="{bg}"/><w:vAlign w:val="center"/></w:tcPr>"#,
            w = span,
            rule = RULE,
            bg = HEAD_BG
        ));
        let para = match i {
            // 左栏日期与下一行的「检查情况：/发现问题：」同一起点左对齐；
            // 名称、结论仍在各自栏内居中。
            // 有补测日期时，主日期一行、补测说明另起一行小字，避免在窄栏里折行断在年份中间。
            0 => {
                if row.date_note.is_empty() {
                    cell_para(&row.date, 21, true, INK, "left", 40, 40)
                        .replace("<w:pPr>", "<w:pPr><w:keepNext/>")
                } else {
                    format!(
                        r#"<w:p><w:pPr><w:keepNext/><w:spacing w:before="40" w:after="0" w:line="240" w:lineRule="auto"/><w:jc w:val="left"/></w:pPr>{date}</w:p><w:p><w:pPr><w:keepNext/><w:spacing w:before="0" w:after="40" w:line="240" w:lineRule="auto"/><w:jc w:val="left"/></w:pPr>{note}</w:p>"#,
                        date = run_xml_with_size(&row.date, 21, true, INK),
                        note = run_xml_with_size(&row.date_note, 18, false, "6B7280"),
                    )
                }
            }
            1 => {
                let mut name_xml = run_xml_with_size(&row.name, 21, true, "");
                if !row.name_note.is_empty() {
                    name_xml.push_str(&run_xml_with_size(&row.name_note, 21, false, "6B7280"));
                }
                format!(
                    r#"<w:p><w:pPr><w:keepNext/><w:spacing w:before="40" w:after="40" w:line="240" w:lineRule="auto"/><w:jc w:val="center"/></w:pPr>{name_xml}</w:p>"#
                )
            }
            _ => {
                let icon = if row.verdict_icon.is_empty() {
                    String::new()
                } else {
                    run_xml_with_size(
                        &format!("{} ", row.verdict_icon),
                        21,
                        true,
                        row.verdict_icon_color,
                    )
                };
                format!(
                    r#"<w:p><w:pPr><w:keepNext/><w:spacing w:before="40" w:after="40" w:line="240" w:lineRule="auto"/><w:jc w:val="center"/></w:pPr>{icon}{text}</w:p>"#,
                    text = run_xml_with_size(&row.verdict, 21, true, row.verdict_color),
                )
            }
        };
        doc.body.push_str(&para);
        doc.body.push_str("</w:tc>");
    }
    row_end(doc);

    // ---- 正文各节：标签格 + 内容格；两格间没有竖线，视觉上仍是同一段 ----
    for section in sections {
        let top = if section.top_line {
            String::new()
        } else {
            r#"<w:tcBorders><w:top w:val="nil"/></w:tcBorders>"#.to_string()
        };
        row_start(doc, 140, false);
        doc.body.push_str(&format!(
            r#"<w:tc><w:tcPr><w:tcW w:w="{w}" w:type="dxa"/><w:gridSpan w:val="2"/>{top}<w:vAlign w:val="top"/></w:tcPr>{para}</w:tc>"#,
            w = col * 2,
            top = top,
            para = section_label_para(&section.label),
        ));
        doc.body.push_str(&format!(
            r#"<w:tc><w:tcPr><w:tcW w:w="{w}" w:type="dxa"/><w:gridSpan w:val="10"/>{top}<w:vAlign w:val="top"/></w:tcPr>{body}</w:tc>"#,
            w = col * 10,
            top = top,
            body = section.body,
        ));
        row_end(doc);
    }

    // ---- 现场照片：同一张表内、紧接正文；每张跨 3 列（一行 4 张）----
    let photo_w = col * 3;
    if let Some(p) = photos {
        let files = p.st.list_photos(p.project, p.month, p.building);
        for row_photos in files.chunks(4) {
            row_start(doc, 3180, false);
            for i in 0..4 {
                if let Some(fname) = row_photos.get(i) {
                    let src = p.st.photo_abs_path(p.project, p.month, p.building, fname);
                    if src.exists() {
                        if let Some(thumb) = embed_image_path(&src) {
                            photo_cell(doc, p.media, &thumb, photo_w, 3, "image");
                            continue;
                        }
                    }
                }
                // 空格：保持四列网格
                doc.body.push_str(&format!(
                    "<w:tc><w:tcPr><w:tcW w:w=\"{photo_w}\" w:type=\"dxa\"/><w:gridSpan w:val=\"3\"/></w:tcPr><w:p/></w:tc>"
                ));
            }
            row_end(doc);
        }
    }
    table_end(doc);
}

/// 卡片左侧标签：统一不加粗（用户要求正文区不再出现粗细混排）。
fn section_label_para(label: &str) -> String {
    format!(
        r#"<w:p><w:pPr><w:spacing w:before="10" w:after="12" w:line="240" w:lineRule="auto"/><w:jc w:val="left"/></w:pPr>{run}</w:p>"#,
        run = run_xml_with_size(label, 21, false, INK)
    )
}

/// 卡片右侧的条目段：圆点/图标在左，正文悬挂缩进，
/// 换行后正文与首行正文左对齐。全部使用段落缩进，不使用制表位。
fn card_item_para(runs: &str, before: u32, after: u32) -> String {
    format!(
        r#"<w:p><w:pPr><w:spacing w:before="{before}" w:after="{after}" w:line="240" w:lineRule="auto"/><w:ind w:left="200" w:hanging="200"/><w:jc w:val="left"/></w:pPr>{runs}</w:p>"#,
        before = before,
        after = after,
        runs = runs
    )
}

fn card_plain_para(runs: &str, before: u32, after: u32) -> String {
    format!(
        r#"<w:p><w:pPr><w:spacing w:before="{before}" w:after="{after}" w:line="240" w:lineRule="auto"/><w:jc w:val="left"/></w:pPr>{runs}</w:p>"#,
        before = before,
        after = after,
        runs = runs
    )
}

/// 汇总卡片的正文各节：发现问题 + 处理情况。
fn summary_sections(row: &SummaryRow) -> Vec<CardSection> {
    let bullet = || run_xml_with_size("· ", 21, false, "6B7280");
    let item = |s: &str| format!("{}{}", bullet(), run_xml_with_size(s, 21, false, INK));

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

/// 标签单独一行，下面问题清单按两列排布。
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
        r#"<w:p><w:pPr><w:spacing w:before="{before}" w:after="{after}" w:line="240" w:lineRule="auto"/><w:jc w:val="{align}"/></w:pPr>{run}</w:p>"#,
        before = before,
        after = after,
        align = align,
        run = run_xml_with_size(text, size, bold, color),
    )
}

/// 带字号的 run（docgen 里原本只有固定字号的封装）。
fn run_xml_with_size(text: &str, size: u32, bold: bool, color: &str) -> String {
    let b = if bold { "<w:b/>" } else { "" };
    let c = if color.is_empty() {
        String::new()
    } else {
        format!(r#"<w:color w:val="{color}"/>"#)
    };
    format!(
        r#"<w:r><w:rPr><w:rFonts w:ascii="{f}" w:eastAsia="{f}" w:hAnsi="{f}"/>{b}{c}<w:sz w:val="{size}"/><w:szCs w:val="{size}"/></w:rPr><w:t xml:space="preserve">{text}</w:t></w:r>"#,
        f = FONT,
        text = esc(text)
    )
}

/// 单个系统状态 run：图标 + 「系统：状态」，供明细页两列排布使用。
///
/// 注意：不是嵌套表。状态/异常条目在右侧内容格内逐段排列，
/// 用统一的悬挂缩进保证圆点和换行正文对齐。
fn detail_status_runs(name: &str, ok: bool) -> String {
    let (icon, icon_color, text_color) = if ok {
        ("✓", "067647", "1F2328")
    } else {
        // 正文中的异常标记统一为「·」；「▲」只保留在全楼状态总览的图例/矩阵里。
        ("·", "B42318", "B42318")
    };
    format!(
        r#"<w:r><w:rPr><w:rFonts w:ascii="{f}" w:eastAsia="{f}" w:hAnsi="{f}"/><w:color w:val="{ic}"/><w:sz w:val="21"/><w:szCs w:val="21"/></w:rPr><w:t xml:space="preserve">{icon} </w:t></w:r><w:r><w:rPr><w:rFonts w:ascii="{f}" w:eastAsia="{f}" w:hAnsi="{f}"/><w:color w:val="{tc}"/><w:sz w:val="21"/><w:szCs w:val="21"/></w:rPr><w:t xml:space="preserve">{name}：{status}</w:t></w:r>"#,
        f = FONT,
        ic = icon_color,
        tc = text_color,
        icon = icon,
        name = esc(name),
        status = if ok { "正常" } else { "部分异常" }
    )
}

/// 实测记录明细：每栋楼一张卡片，与异常汇总/承租汇总共用同一套卡片版式。
///
/// 系统状态改为单列逐行显示，异常明细另起一段；避免原来两列状态
/// 与通栏异常混排后阅读顺序混乱，也避免处理情况的红色竖线破坏统一版式。
///
/// 常规导出（含照片）时，该楼现场照片表直接跟在明细卡片之后，
/// 与承租单位报告「每户检查内容 + 照片」的顺序一致；不再集中放到报告末尾。
fn build_detail(
    doc: &mut DocBuilder,
    buildings: &[(String, Value)],
    include_photos: bool,
    st: &AppState,
    project: &str,
    month: &str,
    media: &mut Vec<(String, PathBuf)>,
) {
    section_title(doc, "实测记录明细");
    let mut need_gap = false;
    for (bname, rec) in buildings {
        if need_gap {
            card_gap(doc);
        }
        let (date, date_note) = record_date_parts(rec);
        let handle = rec
            .get("处理情况")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();

        // 系统状态（保持配置顺序）+ 异常明细（按系统归并）
        let mut statuses: Vec<(String, bool)> = Vec::new();
        let mut anomalies: Vec<(String, String)> = Vec::new();
        let mut abn_count = 0usize;
        if let Some(sys) = rec.get("系统").and_then(|v| v.as_array()) {
            for s in sys {
                let sn = s.get("名称").and_then(|v| v.as_str()).unwrap_or("");
                let ok = s.get("状态").and_then(|v| v.as_str()) == Some("正常");
                statuses.push((sn.to_string(), ok));
                if !ok {
                    let mut parts: Vec<String> = Vec::new();
                    if let Some(abn) = s.get("异常").and_then(|v| v.as_array()) {
                        for a in abn {
                            if let Some(label) = anomaly_label(a) {
                                abn_count += 1;
                                parts.push(label);
                            }
                        }
                    }
                    if !parts.is_empty() {
                        anomalies.push((sn.to_string(), parts.join("；")));
                    }
                }
            }
        }

        let any_abn = statuses.iter().any(|(_, ok)| !ok);
        let (_icon, status_color, status_text) = detail_header_status(any_abn, abn_count);
        let header = SummaryRow {
            date: if date.is_empty() {
                "—".to_string()
            } else {
                format!("实测日期：{date}")
            },
            name: bname.clone(),
            name_note: String::new(),
            date_note,
            verdict: status_text,
            verdict_color: status_color,
            verdict_icon: if any_abn { "·" } else { "✓" },
            verdict_icon_color: if any_abn { "B42318" } else { "067647" },
            problems: Vec::new(),
            problems_label: "",
            handle: handle.to_string(),
        };
        let sections = detail_sections(&statuses, &anomalies, handle);
        let photos = if include_photos {
            Some(CardPhotos {
                st,
                project,
                month,
                building: bname.as_str(),
                media: &mut *media,
            })
        } else {
            None
        };
        card_block(doc, &header, &sections, photos);
        need_gap = true;
    }
    // 文档末尾留一个最小空段，避免 Word 自动补占位段导致页脚错位
    card_gap(doc);
}

/// 一个照片单元格（登记媒体、嵌入 3:4 图片，居中无图注）。
fn photo_cell(
    doc: &mut DocBuilder,
    media: &mut Vec<(String, PathBuf)>,
    thumb: &std::path::Path,
    cell_w: u32,
    span: u32,
    prefix: &str,
) {
    let rid = media.len() + 1;
    let media_name = format!("{prefix}{rid}.jpeg");
    media.push((media_name.clone(), thumb.to_path_buf()));
    const IMG_H: u32 = 1920000;
    let grid_span = if span > 1 {
        format!(r#"<w:gridSpan w:val="{span}"/>"#)
    } else {
        String::new()
    };
    doc.body.push_str(&format!(
        r#"<w:tc><w:tcPr><w:tcW w:w="{cell_w}" w:type="dxa"/>{grid_span}<w:tcMar><w:top w:w="0" w:type="dxa"/><w:left w:w="28" w:type="dxa"/><w:bottom w:w="0" w:type="dxa"/><w:right w:w="28" w:type="dxa"/></w:tcMar><w:vAlign w:val="center"/></w:tcPr><w:p><w:pPr><w:spacing w:before="71" w:after="71"/><w:jc w:val="center"/></w:pPr><w:r><w:drawing><wp:inline distT="0" distB="0" distL="0" distR="0"><wp:extent cx="{iw}" cy="{ih}"/><wp:effectExtent l="0" t="0" r="0" b="0"/><wp:docPr id="{rid}" name="Picture {rid}"/><wp:cNvGraphicFramePr><a:graphicFrameLocks xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" noChangeAspect="1"/></wp:cNvGraphicFramePr><a:graphic xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:pic xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:nvPicPr><pic:cNvPr id="{rid}" name="{media_name}"/><pic:cNvPicPr><a:picLocks noChangeAspect="1"/></pic:cNvPicPr></pic:nvPicPr><pic:blipFill><a:blip r:embed="rIdPic{rid}"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill><pic:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="{iw}" cy="{ih}"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></pic:spPr></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p></w:tc>"#,
        cell_w = cell_w,
        grid_span = grid_span,
        rid = rid,
        iw = IMG_W,
        ih = IMG_H,
        media_name = media_name
    ));
}

/// 明细卡片正文各节：检查情况、异常明细、处理情况。
/// 每节都是「左标签格 + 右内容格」，条目全部左对齐，换行用悬挂缩进。
fn detail_sections(
    statuses: &[(String, bool)],
    anomalies: &[(String, String)],
    handle: &str,
) -> Vec<CardSection> {
    let status_body = if statuses.is_empty() {
        card_plain_para(
            &run_xml_with_size("（本月无系统记录）", 21, false, "6B7280"),
            10,
            12,
        )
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
                    run_xml_with_size("· ", 21, false, "6B7280"),
                    run_xml_with_size(handle, 21, false, INK)
                ),
                10,
                20,
            ),
            top_line: true,
        });
    }
    sections
}

/// 异常明细行：灰色圆点 + 红色系统名（不加粗） + 具体描述。
fn detail_anomaly_runs(system: &str, detail: &str) -> String {
    format!(
        r#"<w:r><w:rPr><w:rFonts w:ascii="{f}" w:eastAsia="{f}" w:hAnsi="{f}"/><w:color w:val="6B7280"/><w:sz w:val="21"/><w:szCs w:val="21"/></w:rPr><w:t xml:space="preserve">· </w:t></w:r><w:r><w:rPr><w:rFonts w:ascii="{f}" w:eastAsia="{f}" w:hAnsi="{f}"/><w:color w:val="{accent}"/><w:sz w:val="21"/><w:szCs w:val="21"/></w:rPr><w:t xml:space="preserve">{system}</w:t></w:r><w:r><w:rPr><w:rFonts w:ascii="{f}" w:eastAsia="{f}" w:hAnsi="{f}"/><w:color w:val="{ink}"/><w:sz w:val="21"/><w:szCs w:val="21"/></w:rPr><w:t xml:space="preserve">：{detail}</w:t></w:r>"#,
        f = FONT,
        accent = ACCENT,
        ink = INK,
        system = esc(system),
        detail = esc(detail)
    )
}

fn build_photos(
    doc: &mut DocBuilder,
    buildings: &[(String, Value)],
    st: &AppState,
    project: &str,
    month: &str,
    media: &mut Vec<(String, PathBuf)>,
) {
    section_title(doc, "现场影像资料");

    const PER_ROW: usize = 4;
    const PAGE_TITLES: usize = 3; // 每页最多 3 个楼栋标题
    const PAGE_ROWS: usize = 4; // 每页最多 4 行照片
    let cell_w = TABLE_W / PER_ROW as u32;

    // 1) 楼栋级行切片：每楼分出若干"行组"（每行最多 4 张）
    struct Group {
        b: String,
        total: usize,
        rows: Vec<Vec<String>>,
    }
    let mut groups: Vec<Group> = Vec::new();
    for (bname, _) in buildings {
        let photos = st.list_photos(project, month, bname);
        let total = photos.len();
        if total == 0 {
            continue;
        }
        let rows = photos
            .chunks(PER_ROW)
            .map(|c| c.to_vec())
            .collect::<Vec<_>>();
        groups.push(Group {
            b: bname.clone(),
            total,
            rows,
        });
    }

    // 2) 精确分页打包：同一楼栋的行组尽量并入本页（不重复标题），
    //    本页放不下才换页（跨页标题带"（续）"）
    //
    //    去掉图注并压缩行高后，实测“3 个楼栋标题 + 4 行照片”也能装下；
    //    若后续再调大图片/边距，需重新用极限页验证，避免最后一行溢出成无标题续页。
    fn photo_rows_limit(_titles: usize) -> usize {
        PAGE_ROWS
    }
    struct PageItem {
        b: String,
        total: usize,
        rows: Vec<Vec<String>>,
        cont: bool,
    }

    // 末页均衡：如果最后一页没排满，就从上一页最后一项的尾部挪行过来。
    // - 同一楼栋（末页首项是它的续页）：直接续在首项里；
    // - 不同楼栋：在末页最前面新建一个“（续）”标题项；
    // 不改变总页数，尽量让最后一页排满。
    fn balance_last_page(pages: &mut [Vec<PageItem>]) {
        loop {
            if pages.len() < 2 {
                return;
            }
            let li = pages.len() - 1;
            let pi = li - 1;
            let last_rows: usize = pages[li].iter().map(|it| it.rows.len()).sum();
            if last_rows >= PAGE_ROWS {
                return;
            }
            let prev_len = pages[pi].len();
            if prev_len == 0 {
                return;
            }
            let prev_rows = pages[pi][prev_len - 1].rows.len();
            if prev_rows == 0 {
                return;
            }
            // 上一页只有这一项时，至少给它留一行，避免整页被搬空
            let prev_has_other = prev_len > 1
                || pages[pi]
                    .iter()
                    .take(prev_len - 1)
                    .map(|it| it.rows.len())
                    .sum::<usize>()
                    > 0;

            // 末页首项是否就是上一页最后一项的同一楼栋续页？
            let same_building = pages[li]
                .first()
                .map(|it| it.cont && it.b == pages[pi][prev_len - 1].b)
                .unwrap_or(false);

            if same_building {
                let need = PAGE_ROWS - last_rows;
                let mut move_n = need.min(prev_rows);
                if !prev_has_other && move_n == prev_rows {
                    move_n = prev_rows.saturating_sub(1);
                }
                if move_n == 0 {
                    return;
                }
                let split_at = prev_rows - move_n;
                let moved = pages[pi][prev_len - 1].rows.split_off(split_at);
                let mut new_rows = moved;
                new_rows.append(&mut pages[li][0].rows);
                pages[li][0].rows = new_rows;
                if pages[pi][prev_len - 1].rows.is_empty() {
                    // 上一页的这一项被搬空：末页首项是否还算“续”，取决于被搬走项原本是否续页
                    let prev_cont = pages[pi][prev_len - 1].cont;
                    pages[pi].pop();
                    pages[li][0].cont = prev_cont;
                }
                continue;
            }

            // 不同楼栋：末页新增一个标题位放上一页的尾行
            if pages[li].len() >= PAGE_TITLES {
                return;
            }
            if prev_rows == 1 && !prev_has_other {
                return;
            }
            let row = pages[pi][prev_len - 1].rows.pop().unwrap();
            let prev_cont = pages[pi][prev_len - 1].cont;
            let prev_total = pages[pi][prev_len - 1].total;
            let b = pages[pi][prev_len - 1].b.clone();
            let new_cont = if pages[pi][prev_len - 1].rows.is_empty() {
                prev_cont
            } else {
                true
            };
            if pages[pi][prev_len - 1].rows.is_empty() {
                pages[pi].pop();
            }
            pages[li].insert(
                0,
                PageItem {
                    b,
                    total: prev_total,
                    rows: vec![row],
                    cont: new_cont,
                },
            );
        }
    }
    let mut pages: Vec<Vec<PageItem>> = Vec::new();
    let mut cur: Vec<PageItem> = Vec::new();
    let (mut cur_t, mut cur_r) = (0usize, 0usize);

    for g in &groups {
        let mut si = 0;
        while si < g.rows.len() {
            // 本页是否已有该楼栋？（有则复用标题，不占标题名额）
            let mut need_t = if cur.iter().any(|it| it.b == g.b) {
                0
            } else {
                1
            };
            let mut limit = photo_rows_limit(cur_t + need_t);
            if cur_t + need_t > PAGE_TITLES || cur_r + 1 > limit {
                // 本页放不下 → 收页，开新页
                if !cur.is_empty() {
                    pages.push(std::mem::take(&mut cur));
                }
                cur_t = 0;
                cur_r = 0;
                // 新页必然为本楼栋新增一个标题
                need_t = 1;
                limit = photo_rows_limit(cur_t + need_t);
            }
            let take = (limit - cur_r).min(g.rows.len() - si);
            match cur.iter().position(|it| it.b == g.b) {
                Some(idx) => {
                    for row in g.rows.iter().skip(si).take(take) {
                        cur[idx].rows.push(row.clone());
                    }
                }
                None => {
                    cur.push(PageItem {
                        b: g.b.clone(),
                        total: g.total,
                        rows: g.rows[si..si + take].to_vec(),
                        cont: si > 0,
                    });
                    cur_t += 1;
                }
            }
            cur_r += take;
            si += take;
        }
    }
    if !cur.is_empty() {
        pages.push(cur);
    }
    balance_last_page(&mut pages);

    // 3) 逐页渲染（页与页之间强制分页，标题永不孤立页底）
    for (pi, page) in pages.iter().enumerate() {
        if pi > 0 {
            page_break(doc);
        }
        // 每页一个表格（4 列）
        table_start(doc, &[cell_w, cell_w, cell_w, cell_w], true);
        for it in page {
            // 标题行（跨 4 列）
            let title = if it.cont {
                format!("{}（续·共 {} 张）", it.b, it.total)
            } else {
                format!("{}（共 {} 张）", it.b, it.total)
            };
            doc.body.push_str(&format!(
                r#"<w:tr><w:trPr><w:cantSplit/><w:trHeight w:val="380" w:hRule="atLeast"/></w:trPr><w:tc><w:tcPr><w:tcW w:w="{tw}" w:type="dxa"/><w:gridSpan w:val="{n}"/><w:shd w:val="clear" w:color="auto" w:fill="{HEAD_BG}"/><w:vAlign w:val="center"/></w:tcPr><w:p><w:pPr><w:keepNext/><w:spacing w:before="20" w:after="20"/><w:jc w:val="center"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="{f}" w:eastAsia="{f}" w:hAnsi="{f}"/><w:b/><w:sz w:val="21"/><w:szCs w:val="21"/></w:rPr><w:t>{title}</w:t></w:r></w:p></w:tc></w:tr>"#,
                tw = cell_w * PER_ROW as u32,
                n = PER_ROW,
                f = FONT,
                title = esc(&title)
            ));

            // 照片行
            for row_photos in &it.rows {
                row_start(doc, 3180, false);
                for i in 0..PER_ROW {
                    if let Some(fname) = row_photos.get(i) {
                        let src = st.photo_abs_path(project, month, &it.b, fname);
                        if src.exists() {
                            if let Some(thumb) = embed_image_path(&src) {
                                photo_cell(doc, media, &thumb, cell_w, 1, "image");
                                continue;
                            }
                        }
                    }
                    // 空格
                    doc.body.push_str(&format!(
                        "<w:tc><w:tcPr><w:tcW w:w=\"{cell_w}\" w:type=\"dxa\"/></w:tcPr><w:p/></w:tc>"
                    ));
                }
                row_end(doc);
            }
        }
        table_end(doc);
    }
}

/// 并行预热缩略图缓存（8 线程）
fn prepare_thumbnails(
    st: &AppState,
    project: &str,
    month: &str,
    buildings: &[(String, Value)],
    task: Option<&str>,
) {
    let mut jobs: Vec<(std::path::PathBuf, std::path::PathBuf)> = Vec::new();
    for (bname, _) in buildings {
        for fname in st.list_photos(project, month, bname) {
            let src = st.photo_abs_path(project, month, bname, &fname);
            let stem = src
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            if let Some(parent) = src.parent() {
                let thumb = parent
                    .join(".thumbs")
                    .join(format!("{stem}{EMBED_CACHE_SUFFIX}.jpg"));
                // 原图被同名替换后 mtime 会变，缓存必须跟着重建
                if !thumb.exists() || !crate::store::thumb_fresh(&src, &thumb) {
                    jobs.push((src, thumb));
                }
            }
        }
    }
    if jobs.is_empty() {
        return;
    }
    const WORKERS: usize = 8;
    let chunk = jobs.len().div_ceil(WORKERS);
    let total = jobs.len();
    st.export_task_detail(task, &format!("需要生成 {total} 张照片缩略图"));
    let done = std::sync::atomic::AtomicUsize::new(0);
    let done_ref = &done;
    std::thread::scope(|s| {
        for part in jobs.chunks(chunk.max(1)) {
            s.spawn(move || {
                for (src, thumb) in part {
                    // 用户点了"停止生成"：做完当前这张就停，不再处理后续。
                    if st.export_task_is_cancelled(task) {
                        break;
                    }
                    let _ = make_thumb_file(src, thumb, EMBED_THUMB_WIDTH);
                    let n = done_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if n.is_multiple_of(10) || n == total {
                        // 缩略图阶段占 32% → 65%，按已完成张数推进。
                        let pct = 32 + (n * 33 / total.max(1)) as u8;
                        st.export_task_report(
                            task,
                            pct,
                            &format!("正在生成照片缩略图 {n}/{total}"),
                        );
                    }
                }
            });
        }
    });
    st.export_task_detail(task, "照片缩略图生成完成");
}

/// 生成 3:4 裁剪缩略图文件（宽 = width*2，高 = 宽*4/3）
fn make_thumb_file(src: &std::path::Path, out: &std::path::Path, width: u32) -> Option<()> {
    let img = AppState::portrait(AppState::open_oriented(src)?);
    let tw = width * 2;
    let th = (tw as f64 * 4.0 / 3.0) as u32;
    let target = tw as f64 / th as f64;
    let ratio = img.width() as f64 / img.height() as f64;
    let cropped = if ratio > target {
        let nw = (img.height() as f64 * target) as u32;
        let x0 = (img.width() - nw) / 2;
        img.crop_imm(x0, 0, nw, img.height())
    } else if ratio < target {
        let nh = (img.width() as f64 / target) as u32;
        let y0 = (img.height() - nh) / 2;
        img.crop_imm(0, y0, img.width(), nh)
    } else {
        img
    };
    let resized = cropped.resize_exact(tw, th, image::imageops::FilterType::Triangle);
    crate::store::AppState::save_jpeg_atomic(&resized, out)?;
    Some(())
}

/// 返回嵌入用的图片文件（优先用 3:4 缓存，零处理）
fn embed_image_path(src: &std::path::Path) -> Option<PathBuf> {
    let stem = src.file_stem()?.to_string_lossy().to_string();
    let cache = src
        .parent()?
        .join(".thumbs")
        .join(format!("{stem}{EMBED_CACHE_SUFFIX}.jpg"));
    if cache.exists() {
        return Some(cache);
    }
    // 兜底：解码原图生成临时文件
    let tmp = std::env::temp_dir().join(format!(
        "wb_embed_{}.jpg",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    make_thumb_file(src, &tmp, EMBED_THUMB_WIDTH)?;
    Some(tmp)
}

// ==================== 写出 docx ====================

fn write_docx(
    out_path: &std::path::Path,
    doc: &DocBuilder,
    media: &[(String, PathBuf)],
    month_label: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    write_package(
        out_path,
        doc,
        media,
        &header_xml(month_label),
        &footer_xml(),
    )
}

/// 通用 docx 打包：正文 + 图片 + 自定义页眉页脚。
/// 消防实测报告和承租单位检查报告共用同一套包结构，避免两份 OOXML 模板漂移。
pub(crate) fn write_package(
    out_path: &std::path::Path,
    doc: &DocBuilder,
    media: &[(String, PathBuf)],
    header: &str,
    footer: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    write_package_with_layout(out_path, doc, media, header, footer, PageLayout::portrait())
}

/// 同 write_package，但页面尺寸/方向/页边距可指定（横版台账专用）。
pub(crate) fn write_package_with_layout(
    out_path: &std::path::Path,
    doc: &DocBuilder,
    media: &[(String, PathBuf)],
    header: &str,
    footer: &str,
    layout: PageLayout,
) -> Result<(), Box<dyn std::error::Error>> {
    write_package_with_styles(out_path, doc, media, header, footer, layout, &styles_xml())
}

/// 同 write_package_with_layout，但可指定 styles.xml（例如整篇换默认字体）。
pub(crate) fn write_package_with_styles(
    out_path: &std::path::Path,
    doc: &DocBuilder,
    media: &[(String, PathBuf)],
    header: &str,
    footer: &str,
    layout: PageLayout,
    styles: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    // 结构自检：每个 <w:tc> 必须至少有一个直接子 <w:p>，否则 Word 会判定文件损坏。
    // 这个错误已经踩过两次（空问题格、问题标签），必须在写出前拦住。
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
            let has_para =
                cell.contains("<w:p>") || cell.contains("<w:p ") || cell.contains("<w:p/>");
            if !has_para {
                // 按字符边界截断，避免恰好切在多字节字符中间 panic
                let mut cut = cell.len().min(400);
                while cut > 0 && !cell.is_char_boundary(cut) {
                    cut -= 1;
                }
                let snippet = &cell[..cut];
                return Err(format!(
                    "生成失败：表格单元格缺少段落（Word 会判定文件损坏）\n{snippet}"
                )
                .into());
            }
            pos = cell_end + "</w:tc>".len();
        }
    }

    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // 先写临时文件再整体替换：导出中途失败不会把上一次的完好报告截断。
    let tmp_path = out_path.with_extension("docx.tmp");
    let file = std::fs::File::create(&tmp_path)?;
    let mut zip = zip::ZipWriter::new(file);
    let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

    // [Content_Types].xml
    let mut ct = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Default Extension="xml" ContentType="application/xml"/>
<Default Extension="jpeg" ContentType="image/jpeg"/>
<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
<Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/>
<Override PartName="/word/header1.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.header+xml"/>
<Override PartName="/word/header2.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.header+xml"/>
<Override PartName="/word/footer1.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.footer+xml"/>
</Types>"#,
    );
    let _ = &mut ct;
    zip.start_file("[Content_Types].xml", opts)?;
    zip.write_all(ct.as_bytes())?;

    // _rels/.rels
    zip.start_file("_rels/.rels", opts)?;
    zip.write_all(
        br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#,
    )?;

    // word/styles.xml
    zip.start_file("word/styles.xml", opts)?;
    zip.write_all(styles.as_bytes())?;

    // word/header1.xml
    zip.start_file("word/header1.xml", opts)?;
    zip.write_all(header.as_bytes())?;

    // word/header2.xml：封面页不显示页眉（titlePg + first 页眉）
    zip.start_file("word/header2.xml", opts)?;
    zip.write_all(
        br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:p><w:pPr><w:spacing w:before="0" w:after="0" w:line="20" w:lineRule="exact"/></w:pPr></w:p>
</w:hdr>"#,
    )?;

    // word/footer1.xml
    zip.start_file("word/footer1.xml", opts)?;
    zip.write_all(footer.as_bytes())?;

    // word/document.xml
    let orient = if layout.landscape {
        r#" w:orient="landscape""#
    } else {
        ""
    };
    let doc_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
 xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
 xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"
 xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
 xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"
 xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006">
<w:body>
{sect}{body}
<w:sectPr>
<w:headerReference w:type="first" r:id="rIdHeaderFirst"/>
<w:headerReference w:type="default" r:id="rIdHeader1"/>
<w:footerReference w:type="default" r:id="rIdFooter1"/>
<w:pgSz w:w="{pw}" w:h="{ph}"{orient}/>
<w:pgMar w:top="{mt}" w:right="{mr}" w:bottom="{mb}" w:left="{ml}" w:header="{hd}" w:footer="{fd}" w:gutter="0"/>
<w:cols w:space="425"/>
<w:titlePg/>
<w:docGrid w:linePitch="312"/>
</w:sectPr>
</w:body>
</w:document>"#,
        sect = "",
        body = doc.body,
        pw = layout.w,
        ph = layout.h,
        orient = orient,
        mt = layout.mt,
        mr = layout.mr,
        mb = layout.mb,
        ml = layout.ml,
        hd = layout.header_dist,
        fd = layout.footer_dist,
    );
    zip.start_file("word/document.xml", opts)?;
    zip.write_all(doc_xml.as_bytes())?;

    // word/_rels/document.xml.rels
    let mut rels = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rIdHeader1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/header" Target="header1.xml"/>
<Relationship Id="rIdHeaderFirst" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/header" Target="header2.xml"/>
<Relationship Id="rIdFooter1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/footer" Target="footer1.xml"/>
<Relationship Id="rIdStyles" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>"#,
    );
    for (i, (name, _)) in media.iter().enumerate() {
        rels.push_str(&format!(
            r#"<Relationship Id="rIdPic{}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/{}"/>"#,
            i + 1,
            name
        ));
    }
    rels.push_str("</Relationships>");
    zip.start_file("word/_rels/document.xml.rels", opts)?;
    zip.write_all(rels.as_bytes())?;

    // 图片：关系已在上面按 media 顺序全部写好，这里每张都必须真的写进包，
    // 读不到就用 1x1 占位图顶上——否则 document.xml 指向不存在的 rId，Word 会报“需修复”。
    for (name, path) in media {
        let data = std::fs::read(path).unwrap_or_else(|_| placeholder_jpeg());
        zip.start_file(format!("word/media/{name}"), opts)?;
        zip.write_all(&data)?;
        // ⚠️ 只删临时文件；.thumbs 里的缓存图必须保留（下次导出靠它提速）
        if path
            .file_name()
            .map(|n| n.to_string_lossy().starts_with("wb_embed_"))
            .unwrap_or(false)
        {
            let _ = std::fs::remove_file(path);
        }
    }

    zip.finish()?;
    // 完成后再替换正式报告；失败只会留下 .docx.tmp
    std::fs::rename(&tmp_path, out_path)?;
    Ok(())
}

/// 1x1 白色 JPEG：导出瞬间照片被删/被占用时顶上，
/// 保证 document.xml 里引用的每个 rId 都真实存在，Word 不会提示文件损坏。
fn placeholder_jpeg() -> Vec<u8> {
    use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;
    let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(1, 1, Rgb([255, 255, 255])));
    let mut buf = Cursor::new(Vec::new());
    let _ = img.write_to(&mut buf, ImageFormat::Jpeg);
    buf.into_inner()
}

fn styles_xml() -> String {
    styles_xml_with_font(FONT)
}

/// 生成 styles.xml，docDefaults 使用指定字体。
/// 台账要求全文仿宋，连空白段落/后续编辑的默认字体也必须是仿宋。
pub(crate) fn styles_xml_with_font(font: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:docDefaults><w:rPrDefault><w:rPr>
<w:rFonts w:ascii="{f}" w:eastAsia="{f}" w:hAnsi="{f}"/>
<w:sz w:val="21"/><w:szCs w:val="21"/>
</w:rPr></w:rPrDefault>
<w:pPrDefault><w:pPr><w:spacing w:line="240" w:lineRule="auto"/></w:pPr></w:pPrDefault>
</w:docDefaults>
<w:style w:type="paragraph" w:default="1" w:styleId="Normal"><w:name w:val="Normal"/></w:style>
</w:styles>"#,
        f = font
    )
}

fn header_xml(month_label: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:p><w:pPr><w:pBdr><w:bottom w:val="single" w:sz="4" w:space="4" w:color="D6DCE4"/></w:pBdr><w:spacing w:after="0"/><w:jc w:val="right"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="{f}" w:eastAsia="{f}" w:hAnsi="{f}"/><w:sz w:val="18"/><w:color w:val="6B7280"/></w:rPr><w:t xml:space="preserve">消防设施维保实测记录　｜　{month}</w:t></w:r></w:p>
</w:hdr>"#,
        f = FONT,
        month = month_label
    )
}

pub(crate) fn footer_xml() -> String {
    // 页码域（PAGE / NUMPAGES）的结果样式取自所在 run 的 rPr，
    // 每个 run 都显式给字体字号，避免数字退回默认西文字体。
    const RPR: &str = r#"<w:rPr><w:rFonts w:ascii="宋体" w:eastAsia="宋体" w:hAnsi="宋体"/><w:sz w:val="18"/><w:szCs w:val="18"/><w:color w:val="6B7280"/></w:rPr>"#;
    let fld = |instr: &str, placeholder: &str| {
        format!(
            r#"<w:r>{RPR}<w:fldChar w:fldCharType="begin"/></w:r><w:r>{RPR}<w:instrText xml:space="preserve"> {instr} </w:instrText></w:r><w:r>{RPR}<w:fldChar w:fldCharType="separate"/></w:r><w:r>{RPR}<w:t>{placeholder}</w:t></w:r><w:r>{RPR}<w:fldChar w:fldCharType="end"/></w:r>"#
        )
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:ftr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:p><w:pPr><w:spacing w:before="0" w:after="0"/><w:jc w:val="center"/></w:pPr>
<w:r>{RPR}<w:t xml:space="preserve">第 </w:t></w:r>{page}<w:r>{RPR}<w:t xml:space="preserve"> 页 / 共 </w:t></w:r>{total}<w:r>{RPR}<w:t xml:space="preserve"> 页</w:t></w:r>
</w:p>
</w:ftr>"#,
        page = fld("PAGE", "1"),
        total = fld("NUMPAGES", "1")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn month_helpers_are_safe() {
        assert!(valid_month("2026-10"));
        assert!(!valid_month("2026-13"));
        assert!(!valid_month("2026-1中"));
        assert!(!valid_month("2026-1"));
        assert_eq!(month_label("2026-10"), "2026年10月");
        assert_eq!(month_compact("2026-10"), "2610");
        // 非法输入不能被切片 panic，原样返回即可
        assert_eq!(month_label("2026-1中"), "2026-1中");
        assert_eq!(month_compact("abc"), "abc");
    }

    #[test]
    fn record_date_parts_put_extra_dates_on_their_own_line() {
        // 老记录：只有主日期，没有补测说明
        assert_eq!(
            record_date_parts(&json!({"日期": "2026-11-03"})),
            ("2026-11-03".to_string(), String::new())
        );
        // 没填日期
        assert_eq!(
            record_date_parts(&json!({})),
            (String::new(), String::new())
        );
        // 有补测日期：主日期一行，补测另起一行；同年省略年份
        assert_eq!(
            record_date_parts(
                &json!({"日期": "2026-11-03", "补测日期": ["2026-11-07", "2026-11-12"]})
            ),
            ("2026-11-03".to_string(), "补测：11-07、11-12".to_string())
        );
        // 补测与主日期相同 / 重复：不重复显示
        assert_eq!(
            record_date_parts(
                &json!({"日期": "2026-11-03", "补测日期": ["2026-11-03", "2026-11-07"]})
            ),
            ("2026-11-03".to_string(), "补测：11-07".to_string())
        );
        // 跨年补测保留年份，避免歧义
        assert_eq!(
            record_date_parts(&json!({"日期": "2026-12-30", "补测日期": ["2027-01-02"]})),
            ("2026-12-30".to_string(), "补测：2027-01-02".to_string())
        );
        // 补测数组为空 / 脏数据：忽略
        assert_eq!(
            record_date_parts(&json!({"日期": "2026-11-03", "补测日期": []})),
            ("2026-11-03".to_string(), String::new())
        );
        assert_eq!(
            record_date_parts(&json!({"日期": "2026-11-03", "补测日期": ["", "  "]})),
            ("2026-11-03".to_string(), String::new())
        );
    }

    #[test]
    fn anomaly_label_supports_typed_and_legacy_entries() {
        // 新条目：类型 + 补充描述（旧记录里的楼层/位置不再显示）
        let a =
            json!({"类型": "栓口水压不足", "描述": "测压 0.12MPa", "楼层": "B1", "位置": "泵房"});
        assert_eq!(anomaly_label(&a).unwrap(), "栓口水压不足（测压 0.12MPa）");
        // 补充为空：只输出类型
        let a = json!({"类型": "栓口水压不足", "描述": ""});
        assert_eq!(anomaly_label(&a).unwrap(), "栓口水压不足");
        // 补充与类型相同：不重复
        let a = json!({"类型": "风机故障", "描述": "风机故障"});
        assert_eq!(anomaly_label(&a).unwrap(), "风机故障");
        // 旧条目：只有描述
        let a = json!({"描述": "导轨卡阻"});
        assert_eq!(anomaly_label(&a).unwrap(), "导轨卡阻");
        // 旧记录里残留的设备字段不再显示
        let a = json!({"设备": "防火卷帘", "描述": "导轨卡阻"});
        assert_eq!(anomaly_label(&a).unwrap(), "导轨卡阻");
        // 两者都空：不算异常
        assert_eq!(anomaly_label(&json!({"设备": "x"})), None);
    }

    #[test]
    fn detail_header_status_never_contradicts_system_states() {
        // 全部正常
        assert_eq!(detail_header_status(false, 0).2, "正常");
        assert_eq!(detail_header_status(false, 0).0, "✓");
        // 有系统被标成“部分异常”但没写描述：标题不能写“正常”
        assert_eq!(detail_header_status(true, 0).2, "部分异常");
        // 正文异常标记统一用「·」（▲ 只保留在总览图例）
        assert_eq!(detail_header_status(true, 0).0, "·");
        // 有描述时显示条数
        assert_eq!(detail_header_status(true, 3).2, "异常 3 项");
        assert_eq!(detail_header_status(true, 3).0, "·");
    }

    #[test]
    fn partial_sections_do_not_overwrite_full_report() {
        let full: Vec<String> = ["summary", "overview", "detail", "photos"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(sections_suffix(&full), "", "完整导出必须沿用原文件名");
        let summary: Vec<String> = ["summary", "overview"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(sections_suffix(&summary), "汇总");
        let detail: Vec<String> = ["detail", "photos"].iter().map(|s| s.to_string()).collect();
        assert_eq!(sections_suffix(&detail), "明细影像");
        // 任何部分章节都不能返回空串，否则会静默覆盖完整报告
        // 只有 summary 时也必须有后缀（老版本会覆盖完整报告）
        let only_summary: Vec<String> = vec!["summary".to_string()];
        assert!(!sections_suffix(&only_summary).is_empty());
        let one: Vec<String> = vec!["photos".to_string()];
        assert!(!sections_suffix(&one).is_empty());
    }

    #[test]
    fn download_url_encodes_special_chars() {
        let root = std::path::Path::new(r"D:\app");
        let out = std::path::Path::new(r"D:\app\outputs\含#井%20号 项目实测记录2612.docx");
        let url = download_url(out, root);
        assert!(url.starts_with("/download/outputs/"), "url={url}");
        // 浏览器会把 # 当成片段、把 %20 解码成空格，所以必须编码
        assert!(!url.contains('#'), "url={url}");
        assert!(!url.contains(' '), "url={url}");
        // 服务端解码一次后应还原为真实相对路径
        let rel = crate::web::pct_decode(url.trim_start_matches("/download/"));
        assert_eq!(rel, "outputs/含#井%20号 项目实测记录2612.docx");
    }

    #[test]
    fn esc_drops_xml_invalid_control_chars() {
        assert_eq!(esc("a\u{1}b\u{0}c\u{7f}d"), "abcd");
        // 允许 XML 合法的换行/制表符，交给 para 拆段
        assert_eq!(esc("a\tb\nc\rd"), "a\tb\nc\rd");
        assert_eq!(esc("A&B<C>\"D\""), "A&amp;B&lt;C&gt;&quot;D&quot;");
    }

    #[test]
    fn para_and_para_first_line_split_newlines() {
        let mut d = DocBuilder::new();
        para(&mut d, "第一行\n第二行", 21, false, "left", FONT, "", 0, 0);
        assert_eq!(d.body.matches("<w:p>").count(), 2);
        assert!(!d.body.contains('\n'));

        let mut d2 = DocBuilder::new();
        para_first_line(&mut d2, "甲\n乙\n丙", 21, "left", FONT, 420, 0, 0);
        assert_eq!(d2.body.matches("<w:p>").count(), 3);
        assert!(!d2.body.contains('\n'));
    }

    fn sample_row(problems: Vec<String>) -> SummaryRow {
        SummaryRow {
            date: "实测日期：2026-10-23".to_string(),
            name: "1#公寓".to_string(),
            name_note: String::new(),
            date_note: String::new(),
            verdict: "异常 2 项".to_string(),
            verdict_color: "B42318",
            verdict_icon: "·",
            verdict_icon_color: "B42318",
            problems,
            problems_label: "异常问题：",
            handle: String::new(),
        }
    }

    /// 用户要求：照片和楼栋明细必须在同一张表里，标题行跨页重复。
    #[test]
    fn detail_card_keeps_photos_in_same_table_and_repeats_header() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("wb_docgen_photo_{}_{}", std::process::id(), stamp));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let st = AppState::new(root.clone());
        let dir = st.photo_dir("P", "2026-11", "1#楼");
        std::fs::create_dir_all(&dir).unwrap();
        image::RgbImage::new(1, 1).save(dir.join("p.png")).unwrap();

        let row = sample_row(vec!["消火栓系统：栓口漏水".to_string()]);
        let mut d = DocBuilder::new();
        let mut media = Vec::new();
        let photos = CardPhotos {
            st: &st,
            project: "P",
            month: "2026-11",
            building: "1#楼",
            media: &mut media,
        };
        card_block(&mut d, &row, &[], Some(photos));

        assert_eq!(
            d.body.matches("<w:tbl>").count(),
            1,
            "照片必须和明细在同一张表里"
        );
        assert!(
            d.body.contains("<w:tblHeader/>"),
            "标题行要作为跨页重复表头"
        );
        assert_eq!(
            d.body.matches("<w:gridCol ").count(),
            12,
            "明细卡片应为 12 列网格"
        );
        assert!(
            d.body.contains(r#"<w:gridSpan w:val="3"/>"#),
            "每张照片跨 3 列"
        );
        assert!(
            d.body.contains("<w:jc w:val=\"center\"/>"),
            "表格应显式居中"
        );
        assert_eq!(media.len(), 1, "一张照片应嵌入一次");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 用户要求：表格小标题最左边的「实测日期：」与下一行「异常问题：」左对齐。
    /// 名称、结论仍在各自栏内居中，不能一起改成左对齐。
    #[test]
    fn summary_header_date_aligns_left_while_name_and_verdict_stay_centered() {
        let row = sample_row(vec!["防烟排烟系统：风机未启动".to_string()]);
        let mut d = DocBuilder::new();
        card_block(&mut d, &row, &[], None);

        let start = d.body.find("<w:tr>").expect("header row");
        let row_xml = &d.body[start..];
        let end = row_xml.find("</w:tr>").expect("header row end");
        let header = &row_xml[..end];
        let cells: Vec<&str> = header
            .split("<w:tc>")
            .skip(1)
            .map(|c| &c[..c.find("</w:tc>").expect("cell end")])
            .collect();
        assert_eq!(cells.len(), 3, "标题行应为三格");
        assert!(cells[0].contains(r#"<w:jc w:val="left"/>"#), "日期应左对齐");
        assert!(cells[1].contains(r#"<w:jc w:val="center"/>"#), "名称应居中");
        assert!(cells[2].contains(r#"<w:jc w:val="center"/>"#), "结论应居中");
    }

    /// 用户要求：正常卡片「发现问题：无」的「无」前也要有圆点，
    /// 才能与其它卡片的问题条目上下对齐。圆点必须与正常条目同色同字号。
    #[test]
    fn empty_problems_keep_bullet_alignment() {
        let row = sample_row(Vec::new());
        let sections = summary_sections(&row);
        assert_eq!(sections.len(), 1);
        let xml = &sections[0].body;
        assert!(
            xml.contains(r#"<w:t xml:space="preserve">· </w:t>"#),
            "「无」前应有圆点：{xml}"
        );
        assert!(
            xml.contains(r#"<w:t xml:space="preserve">无</w:t>"#),
            "应保留「无」：{xml}"
        );
        // 圆点只出现一次，且不能被错误地加到标签上
        assert_eq!(
            xml.matches(r#"<w:t xml:space="preserve">· </w:t>"#).count(),
            1
        );
        assert!(
            !xml.contains("<w:tab"),
            "正文已改为两格排版，不应再用制表位"
        );
        assert!(xml.contains(r#"w:left="200" w:hanging="200""#));
    }

    /// 用户要求：明细区所有文字统一不加粗；异常项保留红色。圆点/续行统一缩进；
    /// 正文用「标签格 + 内容格」排版，不能再出现首行制表位跑偏。
    #[test]
    fn detail_sections_are_regular_weight_and_use_fixed_two_cell_layout() {
        let statuses = vec![
            ("消火栓系统".to_string(), true),
            ("防烟排烟系统".to_string(), false),
        ];
        let anomalies = vec![
            (
                "防烟排烟系统".to_string(),
                "有一台风机测试启动未动作".to_string(),
            ),
            (
                "消防应急照明和疏散指示系统".to_string(),
                "部分应急灯具脱落".to_string(),
            ),
        ];
        let sections = detail_sections(&statuses, &anomalies, "应急灯具已现场紧固恢复");
        assert_eq!(sections.len(), 3, "应有检查情况/异常明细/处理情况三节");
        assert_eq!(sections[0].label, "检查情况：");
        assert_eq!(sections[1].label, "异常明细：");
        assert_eq!(sections[2].label, "处理情况：");

        let all = sections.iter().map(|s| s.body.as_str()).collect::<String>();
        assert!(!all.contains("<w:tab"), "正文不应使用制表位：{all}");
        assert!(!all.contains("<w:b/>"), "明细正文不应加粗：{all}");
        assert!(all.contains("B42318"), "异常状态文字应保留红色");
        assert!(all.contains("A8322D"), "异常系统名应保留红色");
        // 每个条目都是同一套悬挂缩进，换行后与正文列对齐
        assert_eq!(all.matches(r#"w:left="200" w:hanging="200""#).count(), 5);
    }

    #[test]
    fn summary_sections_use_two_cell_layout_without_bold_or_tabs() {
        let mut row = sample_row(vec!["防烟排烟系统：风机未启动".to_string()]);
        row.handle = "已处理".to_string();
        let sections = summary_sections(&row);
        assert_eq!(sections.len(), 2);
        let all = sections.iter().map(|s| s.body.as_str()).collect::<String>();
        assert!(!all.contains("<w:tab"));
        assert!(!all.contains("<w:b/>"));
        assert!(all.contains(r#"w:left="200" w:hanging="200""#));
    }
}
