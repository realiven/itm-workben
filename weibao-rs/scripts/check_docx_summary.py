"""直接读 docx 的 document.xml，核验两份报告汇总表的版式是否一致。

比“渲染成图片肉眼看”更精确：能逐项对比列宽、跨列、对齐、底纹、序号等硬指标。

当前模板（v1.2.1 起）：
- 汇总表是单层 12 列主表（不是嵌套表，Word 对嵌套表格敏感）
- 标题行三格各跨 4 列：日期 | 名称 | 结论；日期左对齐并与正文标签同起点，
  名称/结论在各自栏内居中
- 正文每节：左侧标签格跨 2 列 + 右侧内容格跨 10 列
- 全表白底，仅外框 + 横向浅灰分隔线

同时兼容旧版 6 列模板（标题行 2+2+2、正文 1+5），历史报告也能核验。

用法：python scripts/check_docx_summary.py <实测记录.docx> <承租报告.docx>
"""
import re
import sys
import zipfile

# Windows 控制台默认 GBK，遇到 ✓ ▲ 之类会 UnicodeEncodeError 把脚本打断
try:
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
except Exception:
    pass


def read_doc_xml(path):
    with zipfile.ZipFile(path) as z:
        return z.read("word/document.xml").decode("utf-8")


def all_tables(xml):
    return re.findall(r"<w:tbl>.*?</w:tbl>", xml, re.S)


def table_props(tbl):
    """提取表格的列宽、每行单元格宽度与对齐方式。"""
    grid = re.search(r"<w:tblGrid>(.*?)</w:tblGrid>", tbl, re.S)
    cols = [int(x) for x in re.findall(r'w:w="(\d+)"', grid.group(1))] if grid else []
    rows = []
    for tr in re.findall(r"<w:tr>.*?</w:tr>", tbl, re.S):
        cells = []
        for tc in re.findall(r"<w:tc>.*?</w:tc>", tr, re.S):
            w = re.search(r'<w:tcW w:w="(\d+)"', tc)
            span = re.search(r'<w:gridSpan w:val="(\d+)"', tc)
            jc = re.findall(r'<w:jc w:val="(\w+)"', tc)
            shd = re.search(r'<w:shd[^>]*w:fill="([0-9A-Fa-f]{6})"', tc)
            text = "".join(re.findall(r"<w:t[^>]*>([^<]*)</w:t>", tc))
            cells.append({
                "w": int(w.group(1)) if w else None,
                "span": int(span.group(1)) if span else 1,
                "jc": jc[0] if jc else None,
                "fill": shd.group(1) if shd else None,
                "text": text.strip(),
            })
        rows.append(cells)
    return cols, rows


def summary_kind(cols, rows):
    """汇总表指纹：6 列旧模板或 12 列新模板；首行 3 格且居中规则一致。"""
    if not rows or not cols or len(set(cols)) != 1:
        return None
    r0 = rows[0]
    if (
        len(cols) == 12
        and len(r0) == 3
        and all(c["span"] == 4 for c in r0)
        and r0[0]["jc"] == "left"
        and r0[1]["jc"] == "center"
        and r0[2]["jc"] == "center"
    ):
        return 12
    if (
        len(cols) == 6
        and len(r0) == 3
        and all(c["span"] == 2 for c in r0)
        and r0[0]["jc"] == "left"
        and r0[1]["jc"] == "center"
        and r0[2]["jc"] == "center"
    ):
        return 6
    return None


def is_summary_table(cols, rows):
    return summary_kind(cols, rows) is not None


def find_table(tables, predicate):
    for i, tbl in enumerate(tables):
        cols, rows = table_props(tbl)
        if predicate(cols, rows):
            return i, cols, rows, tbl
    return None, None, None, None


def fill_values(rows):
    return sorted({c["fill"] for r in rows for c in r if c["fill"]})


def row_patterns(rows):
    return sorted({tuple(c["span"] for c in r) for r in rows})


def alignment_by_pattern(rows):
    out = {}
    for r in rows:
        pat = tuple(c["span"] for c in r)
        out.setdefault(pat, set()).update(c["jc"] for c in r)
    return out


def signature(cols, rows):
    return {
        "cols": cols,
        "patterns": row_patterns(rows),
        "align": alignment_by_pattern(rows),
        "fills": fill_values(rows),
    }


def describe(label, path):
    xml = read_doc_xml(path)
    tables = all_tables(xml)
    print(f"\n=== {label} ===")
    print(f"文件: {path}")
    print(f"表格总数: {len(tables)}")
    idx, cols, rows, _ = find_table(tables, is_summary_table)
    if idx is None:
        print("未找到 6/12 列主表结构的汇总表 [FAIL]")
        for i, tbl in enumerate(tables[:8]):
            c, r = table_props(tbl)
            print(f"  表{i+1}: 列宽={c} 行数={len(r)}")
        return xml, tables, None, None, None
    kind = summary_kind(cols, rows)
    print(f"汇总表（{kind} 列）: 第 {idx+1} 张 | 列宽={cols} | 行数={len(rows)}")
    for ri, cells in enumerate(rows[:4]):
        desc = " | ".join(
            f"[{c['w'] or '-'}{'span' + str(c['span']) if c['span'] > 1 else ''}"
            f"{'/' + c['jc'] if c['jc'] else ''}"
            f"{'/fill=' + c['fill'] if c['fill'] else ''}] {c['text'][:28]}"
            for c in cells
        )
        print(f"   行{ri+1}: {desc}")
    return xml, tables, cols, rows, _


def check_template(label, cols, rows):
    """逐行校验汇总表是否符合定稿模板（12 列新模板 / 6 列旧模板）。"""
    if len(cols) == 12:
        allowed = {(4, 4, 4), (2, 10), (12,)}
        expected_align = {
            (4, 4, 4): {"left", "center"},
            (2, 10): {"left"},
            (12,): {"left"},
        }
        header_pat = (4, 4, 4)
    else:
        allowed = {(2, 2, 2), (1, 5), (6,), (3, 3)}
        expected_align = {
            (2, 2, 2): {"left", "center"},
            (1, 5): {"left"},
            (6,): {"left"},
            (3, 3): {"left"},
        }
        header_pat = (2, 2, 2)
    bad_patterns = []
    bad_aligns = []
    for ri, r in enumerate(rows):
        pat = tuple(c["span"] for c in r)
        if pat not in allowed:
            bad_patterns.append((ri + 1, pat))
            continue
        jcs = {c["jc"] for c in r}
        if not jcs <= expected_align[pat]:
            bad_aligns.append((ri + 1, pat, sorted(jcs)))
    header_rows = [r for r in rows if tuple(c["span"] for c in r) == header_pat]
    other_rows = [r for r in rows if tuple(c["span"] for c in r) != header_pat]
    header_fills = fill_values(header_rows)
    other_fills = fill_values(other_rows)
    print(f"  {label} 汇总表行型合法: {'OK' if not bad_patterns else 'FAIL'} "
          f"(行型 {sorted(set(row_patterns(rows)))})")
    if bad_patterns:
        print(f"    非法行型: {bad_patterns[:8]}")
    print(f"  {label} 汇总表对齐合法: {'OK' if not bad_aligns else 'FAIL'}")
    if bad_aligns:
        print(f"    非法对齐: {bad_aligns[:8]}")
    # 用户要求：首栏日期与下一行标签左对齐；名称、结论保持居中。
    bad_header = [
        (ri + 1, [c["jc"] for c in r])
        for ri, r in enumerate(rows)
        if tuple(c["span"] for c in r) == header_pat
        and (r[0]["jc"] != "left" or r[1]["jc"] != "center" or r[2]["jc"] != "center")
    ]
    print(f"  {label} 标题行日期左对齐/名称结论居中: {'OK' if not bad_header else 'FAIL'}")
    if bad_header:
        print(f"    非法标题对齐: {bad_header[:8]}")
    print(f"  {label} 标题行填充: {'OK' if all(f == 'E8EEF6' for f in header_fills) else 'FAIL'} (fills={header_fills})")
    print(f"  {label} 非标题行无底纹: {'OK' if not other_fills else 'FAIL'} (fills={other_fills})")
    return (not bad_patterns and not bad_aligns and not bad_header
            and all(f == 'E8EEF6' for f in header_fills) and not other_fills)


def check_date_first(label, cols, rows):
    header_pat = (4, 4, 4) if len(cols) == 12 else (2, 2, 2)
    headers = [r for r in rows if tuple(c["span"] for c in r) == header_pat]
    ok = headers and all(
        r[0]["text"].startswith(("检查日期：", "实测日期：", "—"))
        for r in headers
    )
    print(f"  {label} 日期在第一栏: {'OK' if ok else 'FAIL'} ({len(headers)} 组)")
    return bool(ok)


def triangle_audit(label, xml, tables):
    """▲ 只允许出现在全楼状态总览表（和它的图例段落）里。"""
    overview_idx = None
    for i, tbl in enumerate(tables):
        cols, rows = table_props(tbl)
        if rows and any(c["text"] == "楼栋" for c in rows[0]):
            overview_idx = i
            break
    in_overview = tables[overview_idx].count("\u25b2") if overview_idx is not None else 0
    other = 0
    for i, tbl in enumerate(tables):
        if i != overview_idx:
            other += tbl.count("\u25b2")
    # 正文段落（表格之外）里的内联 ▲ 也不允许；图例段落例外
    stripped = xml
    for tbl in tables:
        stripped = stripped.replace(tbl, "")
    body_inline = 0
    for m in re.finditer(r"<w:t[^>]*>([^<]*)</w:t>", stripped):
        t = m.group(1)
        # 图例段落允许 ▲（“图例：✓ 正常 ▲ 部分异常 — 未检测”）
        if "\u25b2" in t and "例" not in t and "未检测" not in t:
            body_inline += 1
    ok = other == 0 and body_inline == 0
    print(f"  {label} ▲ 仅限总览: {'OK' if ok else 'FAIL'} "
          f"(总览 {in_overview} | 其它表格 {other} | 正文 {body_inline})")
    return ok


def main():
    if len(sys.argv) < 3:
        print("用法: python check_docx_summary.py <实测记录.docx> <承租报告.docx>")
        sys.exit(1)
    xml_a, tables_a, cols_a, rows_a, _ = describe("实测记录", sys.argv[1])
    xml_b, tables_b, cols_b, rows_b, _ = describe("承租报告", sys.argv[2])

    ok = True
    print("\n=== 一致性对比 ===")
    if cols_a is None or cols_b is None:
        print("  汇总表: 至少一份缺失 [FAIL]")
        sys.exit(1)

    same_cols = cols_a == cols_b
    print(f"  cols: {'一致 [OK]' if same_cols else '不一致 [FAIL]'} ({cols_a[0]}x{len(cols_a)})")
    if not same_cols:
        print(f"    实测={cols_a}")
        print(f"    承租={cols_b}")
    ok &= same_cols

    sa, sb = signature(cols_a, rows_a), signature(cols_b, rows_b)
    for key, label in (("patterns", "spans"), ("align", "jc"), ("fills", "fills")):
        same = sa[key] == sb[key]
        print(f"  {label}: {'一致 [OK]' if same else '不一致 [FAIL]'}")
        if not same:
            print(f"    实测={sa[key]}")
            print(f"    承租={sb[key]}")
        ok &= same

    ok &= check_template("实测记录", cols_a, rows_a)
    ok &= check_template("承租报告", cols_b, rows_b)
    ok &= check_date_first("实测记录", cols_a, rows_a)
    ok &= check_date_first("承租报告", cols_b, rows_b)

    # 序号检查：承租报告汇总表不该有 01/02/03 这类独立序号
    summary_b = find_table(tables_b, is_summary_table)[3]
    has_numbering = bool(summary_b and re.search(r"<w:t[^>]*>0[1-9]</w:t>", summary_b))
    print(f"  承租报告含 01-09 序号: {'是 [FAIL]' if has_numbering else '否 [OK]'}")
    ok &= not has_numbering

    ok &= triangle_audit("实测记录", xml_a, tables_a)
    ok &= triangle_audit("承租报告", xml_b, tables_b)

    if not ok:
        print("\nRESULT FAIL")
        sys.exit(1)
    print("\nRESULT OK")


if __name__ == "__main__":
    main()
