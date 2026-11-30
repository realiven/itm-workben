"""把 ICO 里的各个尺寸放大 10 倍拼成一张图，用于人工检查小尺寸细节。

用法：python scripts/icon_zoom_check.py
输出：weibao-rs/icon-small-zoom.png

直接读 app.ico，不依赖单独导出的 PNG 文件
（那些 PNG 只保留实际用到的 192/512，其余不入库）。
"""
import os

from PIL import Image

here = os.path.dirname(os.path.abspath(__file__))
assets = os.path.join(os.path.dirname(here), "assets")

ZOOM = 10
PAD = 16

ico = Image.open(os.path.join(assets, "app.ico"))
# Pillow 的 ICO 只在 ico.info["sizes"] 里声明尺寸，逐个 seek 才能取到图像
sizes = sorted(ico.info.get("sizes", []))
frames = []
for size in sizes:
    if size[0] > 64:      # 只关心小尺寸的清晰度
        continue
    ico.size = size       # 触发按尺寸解码
    frames.append((size[0], ico.copy().convert("RGBA")))

if not frames:
    raise SystemExit("ICO 里没有 64px 及以下的帧")

width = sum(w * ZOOM + PAD for w, _ in frames) + PAD
height = max(w for w, _ in frames) * ZOOM + PAD * 2

sheet = Image.new("RGBA", (width, height), (241, 245, 249, 255))
x = PAD
for w, img in frames:
    big = img.resize((w * ZOOM, w * ZOOM), Image.NEAREST)
    sheet.paste(big, (x, PAD), big)
    x += w * ZOOM + PAD

out = os.path.join(os.path.dirname(here), "icon-small-zoom.png")
sheet.save(out)
print("saved", out, "尺寸:", [w for w, _ in frames])