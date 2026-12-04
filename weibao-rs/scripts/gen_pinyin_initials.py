#!/usr/bin/env python3
"""生成 assets/pinyin.js：汉字 -> 拼音首字母表。

只依赖 pypinyin（生成时用，运行时不依赖）。输出两个等长字符串，按码点排序：
  CHARS  = "一丁七..."
  INITS  = "ydq..."
app.js 启动时建立 Map，用于「电信 -> dx」这种首字母搜索。

用法：python scripts/gen_pinyin_initials.py
"""
from __future__ import annotations

import re
import sys
from pathlib import Path

try:
    from pypinyin import Style, pinyin
except ImportError:
    sys.exit("需要 pypinyin：pip install pypinyin")

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "assets" / "pinyin.js"

# CJK 基本区 + 扩展 A；覆盖常见人名、地名和业务用字。
RANGES = [(0x3400, 0x4DBF), (0x4E00, 0x9FFF)]


def main() -> None:
    chars: list[str] = []
    inits: list[str] = []
    for start, end in RANGES:
        for cp in range(start, end + 1):
            ch = chr(cp)
            try:
                got = pinyin(ch, style=Style.FIRST_LETTER, heteronym=False, errors="ignore")
            except Exception:
                continue
            if not got or not got[0] or not got[0][0]:
                continue
            letter = got[0][0].lower()
            if not re.fullmatch(r"[a-z]", letter):
                continue
            chars.append(ch)
            inits.append(letter)

    body = (
        "/* 自动生成，勿手改：scripts/gen_pinyin_initials.py（pypinyin）\n"
        "   汉字 -> 拼音首字母，供全局搜索/筛选支持首字母匹配。 */\n"
        "(function () {\n"
        "  var CHARS = \"%s\";\n"
        "  var INITS = \"%s\";\n"
        "  var map = new Map();\n"
        "  for (var i = 0; i < CHARS.length; i++) map.set(CHARS.charAt(i), INITS.charAt(i));\n"
        "  window.__PY_INITIALS__ = map;\n"
        "})();\n"
    ) % ("".join(chars), "".join(inits))
    OUT.write_text(body, encoding="utf-8", newline="\n")
    print(f"wrote {OUT} ({len(chars)} chars, {OUT.stat().st_size} bytes)")


if __name__ == "__main__":
    main()