#!/usr/bin/env python3
"""生成「联齐消防」应用图标——ITM 字标。

为什么是字标：
    这个软件只在内部几台机器上跑，用户认得「ITM」三个字母。
    图形化（盾牌/水滴/火焰）试过两轮，反而丢了辨识度——远看像个通用安全软件。
    字标最直接：一眼知道是哪个程序。所以这里只做「把三个字母排好看」。

设计细节：
    - 绿青对角渐变圆角底（沿用原来的品牌色，不换）
    - 白色 Segoe UI Bold 的 ITM，手工调字距（tracking），不用默认间距
    - 字形按视觉中线对齐：字母 T/M 的横画比 I 宽，纯几何居中会显得偏左
    - M 稍微收一点字距，避免右侧过重
    - 小尺寸（<=32px）单独排版：加大字号、加粗、减少留白，避免糊成一团

用法：
    python scripts/make_icon.py            # 生成 assets/app.ico 与各尺寸 PNG
    python scripts/make_icon.py --preview  # 额外输出预览图

依赖：Pillow（仅生成图标用，程序运行不依赖 Python）。
"""
import argparse
import io
import os

from PIL import Image, ImageChops, ImageDraw, ImageFont

# ---------- 品牌色（水墨） ----------
# 深墨底 + 宣纸白字 + 朱砂印，和软件界面的水墨主题一致。
BG_TOP_LEFT = (58, 52, 44)      # 淡墨
BG_BOTTOM_RIGHT = (20, 17, 14)  # 浓墨
TEXT_COLOR = (247, 240, 226)    # 宣纸白
SEAL_COLOR = (151, 53, 43)      # 朱砂

ICO_SIZES = [(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)]
PNG_SIZES = [16, 20, 24, 32, 40, 48, 64, 96, 128, 192, 256, 512]

SS = 2048          # 超采样画布
CORNER = 0.222     # 圆角半径占边长比例
SMALL_MAX = 32     # 小于等于这个尺寸用简化排版

FONT_CANDIDATES = [
    r"C:\Windows\Fonts\segoeuib.ttf",  # Segoe UI Bold：Windows 上最清晰
    r"C:\Windows\Fonts\arialbd.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
]


def load_font(size):
    for path in FONT_CANDIDATES:
        if os.path.exists(path):
            return ImageFont.truetype(path, size)
    raise RuntimeError(
        "找不到粗体字体，请安装 Segoe UI 或在 FONT_CANDIDATES 里补一个路径"
    )


def lerp(a, b, t):
    return a + (b - a) * t


def diagonal_gradient(size, c1, c2):
    """左上→右下线性渐变。"""
    small = 256
    img = Image.new("RGB", (small, small))
    px = img.load()
    for y in range(small):
        for x in range(small):
            t = (x + y) / (2.0 * (small - 1))
            px[x, y] = (
                round(lerp(c1[0], c2[0], t)),
                round(lerp(c1[1], c2[1], t)),
                round(lerp(c1[2], c2[2], t)),
            )
    return img.resize((size, size), Image.LANCZOS)


def refine_ink_bbox(mask, bbox, threshold=40):
    """按亮度阈值收紧墨迹边界。

    getbbox() 把抗锯齿产生的极淡像素也算进边界，结果左右上下各虚胖几像素，
    用这种边界居中会让字形看起来偏上/偏左。这里只统计明显着墨的区域。
    """
    x0, y0, x1, y1 = bbox
    px = mask.load()
    left, top, right, bottom = x1, y1, x0, y0
    for y in range(y0, y1):
        for x in range(x0, x1):
            if px[x, y] >= threshold:
                if x < left:
                    left = x
                if x > right:
                    right = x
                if y < top:
                    top = y
                if y > bottom:
                    bottom = y
    if left > right or top > bottom:
        return bbox
    return (left, top, right + 1, bottom + 1)


def draw_tracked_text(draw, text, font, center_x, center_y, tracking, fill=TEXT_COLOR):
    """按字距逐字绘制并整体居中。

    Pillow 没有 letter-spacing 参数，只能逐字推进。
    先量出含字距的总宽，再算起点，保证真正居中（而不是按最后一字对齐）。
    """
    widths = []
    for ch in text:
        box = font.getbbox(ch)
        widths.append(box[2] - box[0])
    total = sum(widths) + tracking * (len(text) - 1)

    x = center_x - total / 2.0
    for ch, w in zip(text, widths):
        box = font.getbbox(ch)
        # anchor="lm" 以字形墨迹左中为基准；box[0] 是左侧负偏移
        draw.text((x - box[0], center_y), ch, font=font, fill=fill, anchor="lm")
        x += w + tracking


def render(size_ss=SS, small=False):
    """渲染图标。

    small=True 时用「小尺寸排版」：字号更大、字距更紧、留白更少。
    32px 以下如果沿用大图比例，三个字母会细得像糊了灰边。
    """
    s = size_ss
    canvas = Image.new("RGBA", (s, s), (0, 0, 0, 0))

    # 1) 圆角方形渐变底
    bg_mask = Image.new("L", (s, s), 0)
    ImageDraw.Draw(bg_mask).rounded_rectangle(
        [0, 0, s - 1, s - 1], radius=int(CORNER * s), fill=255
    )
    bg = diagonal_gradient(s, BG_TOP_LEFT, BG_BOTTOM_RIGHT).convert("RGBA")
    canvas.paste(bg, (0, 0), bg_mask)

    # 2) 顶部柔光（整幅竖直渐隐，不能用椭圆——方形底上会露出弧线边）
    glow_strip = Image.new("L", (1, 256))
    gp = glow_strip.load()
    for y in range(256):
        gp[0, y] = int(24 * max(0.0, 1.0 - y / 255.0) ** 1.5)
    glow_alpha = glow_strip.resize((s, s), Image.BILINEAR)
    glow_alpha = Image.composite(glow_alpha, Image.new("L", (s, s), 0), bg_mask)
    glow_layer = Image.new("RGBA", (s, s), (255, 255, 255, 0))
    glow_layer.putalpha(glow_alpha)
    canvas = Image.alpha_composite(canvas, glow_layer)

    # 2.5) 淡墨圆环：像宣纸上晕开的一圈水痕，给纯色底一点层次。
    ring = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    rd = ImageDraw.Draw(ring)
    cx, cy = s * 0.86, s * 0.90
    radius = s * 0.62
    for width, alpha in ((int(s * 0.012), 16), (int(s * 0.006), 12), (int(s * 0.004), 9)):
        rd.ellipse(
            [cx - radius, cy - radius, cx + radius, cy + radius],
            outline=(247, 240, 226, alpha),
            width=max(1, width),
        )
        radius -= s * 0.10
    ring.putalpha(ImageChops.multiply(ring.getchannel("A"), bg_mask))
    canvas = Image.alpha_composite(canvas, ring)

    # 2.6) 宣纸细边：深色壁纸上也能看出图标轮廓。
    border = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    ImageDraw.Draw(border).rounded_rectangle(
        [int(s * 0.006), int(s * 0.006), s - 1 - int(s * 0.006), s - 1 - int(s * 0.006)],
        radius=int(CORNER * s * 0.96),
        outline=(247, 240, 226, 34 if not small else 56),
        width=max(1, int(s * 0.005)),
    )
    canvas = Image.alpha_composite(canvas, border)

    # 3) ITM 字标
    if small:
        # 小尺寸：字撑满宽度，字距紧
        font_size = int(s * 0.470)
        tracking = -s * 0.008
    else:
        font_size = int(s * 0.385)
        tracking = s * 0.004

    font = load_font(font_size)
    draw = ImageDraw.Draw(canvas)

    # 视觉居中：先用一次临时绘制量出实际墨迹范围，再微调。
    # 直接按 (0.5s, 0.5s) 放，因为 "ITM" 里 I 比较窄，肉眼看会偏右。
    tmp = Image.new("L", (s, s), 0)
    tdraw = ImageDraw.Draw(tmp)
    draw_tracked_text(tdraw, "ITM", font, s / 2.0, s / 2.0, tracking, fill=255)
    bbox = tmp.getbbox()
    if bbox:
        bbox = refine_ink_bbox(tmp, bbox)
        ink_cx = (bbox[0] + bbox[2]) / 2.0
        ink_cy = (bbox[1] + bbox[3]) / 2.0
        shift_x = s / 2.0 - ink_cx
        shift_y = s / 2.0 - ink_cy
        draw_tracked_text(
            draw, "ITM", font, s / 2.0 + shift_x, s / 2.0 + shift_y, tracking
        )

    # 4) 朱砂短横：字下的一道印章式落款，呼应界面里的朱砂点缀。
    if bbox:
        bottom = bbox[3] + (shift_y if bbox else 0)
        line_w = s * (0.30 if not small else 0.36)
        line_h = max(2, int(s * 0.016))
        y = min(s * 0.80, bottom + s * 0.055)
        draw.rounded_rectangle(
            [s / 2.0 - line_w / 2.0, y, s / 2.0 + line_w / 2.0, y + line_h],
            radius=line_h / 2.0,
            fill=(SEAL_COLOR[0], SEAL_COLOR[1], SEAL_COLOR[2], 235),
        )

    # 5) 右下角小印章（只在大尺寸画，16~32px 下会糊成红点）。
    if not small:
        x0, y0 = s * 0.735, s * 0.735
        w = s * 0.165
        draw.rounded_rectangle(
            [x0, y0, x0 + w, y0 + w],
            radius=s * 0.018,
            fill=(SEAL_COLOR[0], SEAL_COLOR[1], SEAL_COLOR[2], 240),
        )
        inset = s * 0.022
        draw.rounded_rectangle(
            [x0 + inset, y0 + inset, x0 + w - inset, y0 + w - inset],
            radius=s * 0.010,
            outline=(247, 240, 226, 190),
            width=max(1, int(s * 0.005)),
        )
        # 印章里一道极简的横线，缩小后仍像一枚小印，而不是一个色块。
        draw.line(
            [x0 + w * 0.28, y0 + w * 0.52, x0 + w * 0.72, y0 + w * 0.52],
            fill=(247, 240, 226, 210),
            width=max(1, int(s * 0.007)),
        )

    return canvas


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--preview", action="store_true", help="输出预览图")
    ap.add_argument("--out", default=None, help="输出目录（默认 weibao-rs/assets）")
    args = ap.parse_args()

    here = os.path.dirname(os.path.abspath(__file__))
    root = os.path.dirname(here)
    assets = args.out or os.path.join(root, "assets")
    os.makedirs(assets, exist_ok=True)

    master = render(SS, small=False)
    small_master = render(SS, small=True)

    frames = {}
    for w, _ in ICO_SIZES:
        if w <= SMALL_MAX:
            frames[w] = small_master.resize((w, w), Image.LANCZOS)
        else:
            frames[w] = master.resize((w, w), Image.LANCZOS)

    ico_path = os.path.join(assets, "app.ico")
    frames[256].save(ico_path, format="ICO", sizes=ICO_SIZES)
    _patch_ico_frames(ico_path, frames, ICO_SIZES)
    print(f"已生成 {ico_path}  ({os.path.getsize(ico_path):,} 字节)")

    for size in PNG_SIZES:
        img = frames.get(size)
        if img is None:
            img = (small_master if size <= SMALL_MAX else master).resize(
                (size, size), Image.LANCZOS
            )
        img.save(os.path.join(assets, f"app-{size}.png"))
    frames.get(512) or master.resize((512, 512), Image.LANCZOS)
    master.resize((512, 512), Image.LANCZOS).save(os.path.join(assets, "app.png"))
    print(f"已生成 {len(PNG_SIZES)} 个 PNG + app.png")

    if args.preview:
        make_preview(frames, master, small_master, root)


def _patch_ico_frames(ico_path, frames, sizes):
    """按 Windows 的真实要求重写 ICO。

    **关键**：ICO 里 16~128px 必须是 BMP(DIB) 帧，只有 256px 允许用 PNG。
    早期版本全用 PNG 压缩，结果 Windows 资源管理器和 System.Drawing
    解析出一片彩色噪点（文件在 Pillow 里读着正常，系统里却是坏的）。
    """
    import struct

    with open(ico_path, "rb") as f:
        data = bytearray(f.read())

    reserved, itype, count = struct.unpack_from("<HHH", data, 0)
    if reserved != 0 or itype != 1:
        return

    entries = []
    off = 6
    for i in range(count):
        w, h, colors, res, planes, bpp, length, offset = struct.unpack_from(
            "<BBBBHHII", data, off + i * 16
        )
        entries.append((w or 256, h or 256))

    blobs = []
    for w, h in entries:
        img = frames.get(w)
        if img is None:
            raise SystemExit(f"缺少 {w}px 帧")
        img = img.convert("RGBA")
        if w >= 256:
            # 256px 用 PNG：体积小，且 Windows Vista 起支持
            buf = io.BytesIO()
            img.save(buf, format="PNG")
            blobs.append(buf.getvalue())
        else:
            blobs.append(bmp_frame(img))

    out = bytearray()
    out += struct.pack("<HHH", reserved, itype, count)
    cur = 6 + 16 * count
    for (w, h), blob in zip(entries, blobs):
        out += struct.pack(
            "<BBBBHHII",
            0 if w >= 256 else w,
            0 if h >= 256 else h,
            0, 0, 1, 32, len(blob), cur,
        )
        cur += len(blob)
    for blob in blobs:
        out += blob

    with open(ico_path, "wb") as f:
        f.write(out)


def bmp_frame(img):
    """把 RGBA 图像编码成 ICO 内嵌的 BMP(DIB) 帧。

    ICO 的 DIB 与普通 .bmp 不同：
      - 无 BITMAPFILEHEADER（直接从 BITMAPINFOHEADER 开始）
      - height 要写成实际高度的 2 倍（含 AND 掩码区）
      - 像素是自下而上的 BGRA
      - 末尾附 1bpp 的 AND 掩码（老系统靠它做透明，现代系统看 alpha）
    """
    import struct

    w, h = img.size
    px = img.load()

    # BITMAPINFOHEADER：40 字节
    header = struct.pack(
        "<IiiHHIIiiII",
        40,          # biSize
        w,           # biWidth
        h * 2,       # biHeight（图像 + 掩码）
        1,           # biPlanes
        32,          # biBitCount
        0,           # biCompression = BI_RGB
        w * h * 4,   # biSizeImage
        0, 0, 0, 0,
    )

    # 像素自下而上，BGRA
    rows = []
    for y in range(h - 1, -1, -1):
        row = bytearray()
        for x in range(w):
            r, g, b, a = px[x, y]
            row += bytes((b, g, r, a))
        rows.append(bytes(row))
    pixels = b"".join(rows)

    # AND 掩码：每行按 4 字节对齐，全 0 表示"不透明"（alpha 已由 BGRA 提供）
    mask_row_len = ((w + 31) // 32) * 4
    mask = b"\x00" * (mask_row_len * h)

    return header + pixels + mask


def make_preview(frames, master, small_master, root):
    sheet = Image.new("RGB", (1240, 640), (241, 245, 249))
    d = ImageDraw.Draw(sheet)
    d.text((24, 14), "浅色背景（资源管理器 / 桌面）", fill=(30, 41, 59))

    x = 26
    for size in [16, 20, 24, 32, 48, 64, 96, 128]:
        img = frames.get(size) or master.resize((size, size), Image.LANCZOS)
        sheet.paste(img, (x, 42), img)
        d.text((x, 42 + size + 6), str(size), fill=(100, 116, 139))
        x += max(size, 56) + 24

    big = master.resize((248, 248), Image.LANCZOS)
    sheet.paste(big, (1240 - 290, 40), big)

    d.rectangle([20, 350, 1220, 620], fill=(17, 24, 39))
    d.text((30, 360), "深色背景（任务栏 / 托盘 / 开始菜单）", fill=(148, 163, 184))
    x = 40
    for size in [16, 20, 24, 32, 48, 64]:
        img = frames.get(size) or master.resize((size, size), Image.LANCZOS)
        sheet.paste(img, (x, 392), img)
        d.text((x, 392 + size + 6), str(size), fill=(148, 163, 184))
        x += max(size, 56) + 26

    out = os.path.join(root, "icon-preview.png")
    sheet.save(out)
    print(f"预览图：{out}")


if __name__ == "__main__":
    main()