"""生成联齐消防工作台图标：橙红渐变圆角底 + 白色粗体「联齐 / 消防」两行。

产出：
  assets/icons/itm-workben.ico            程序图标（多尺寸）
  crates/itm-webui/assets/app.ico         网页 favicon（多尺寸）
  crates/itm-webui/assets/app.png         网页 logo（512×512）
  crates/itm-webui/assets/app-192.png     网页 logo（192×192）
  crates/itm-webui/assets/app-64.rgba     窗口图标原始 RGBA（64×64）

用法：python scripts/make_icon.py
"""

from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parent.parent
FONT = Path("C:/Windows/Fonts/msyhbd.ttc")  # 微软雅黑 Bold

# 图标取色（与既有 itm-workben.ico 一致）
TOP = (252, 120, 83)
BOTTOM = (227, 65, 31)
WHITE = (255, 255, 255, 255)
LINES = ("联齐", "消防")
SIZES = (16, 24, 32, 48, 64, 128, 256)


def font(size: int) -> ImageFont.FreeTypeFont:
    return ImageFont.truetype(str(FONT), size)


def render(n: int) -> Image.Image:
    """画一张 n×n 图标。"""
    img = Image.new("RGBA", (n, n), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)

    # 圆角底：线性垂直渐变，圆角外保持透明
    radius = round(n * 0.22)
    bg = Image.new("RGBA", (n, n), (0, 0, 0, 0))
    bd = ImageDraw.Draw(bg)
    bd.rounded_rectangle((0, 0, n - 1, n - 1), radius=radius, fill=(255, 255, 255, 255))
    grad = Image.new("RGB", (1, n))
    for y in range(n):
        t = y / max(n - 1, 1)
        grad.putpixel((0, y), tuple(round(TOP[i] + (BOTTOM[i] - TOP[i]) * t) for i in range(3)))
    grad = grad.resize((n, n))
    img.paste(grad, (0, 0), bg.getchannel("A"))

    # 两行文字，水平居中，行心在 0.33n / 0.68n
    f = font(round(n * 0.30))
    for text, cy in zip(LINES, (0.33, 0.68)):
        d.text((n / 2, n * cy), text, font=f, fill=WHITE, anchor="mm")
    return img


def main() -> None:
    if not FONT.exists():
        raise SystemExit(f"找不到字体：{FONT}")

    out_ico = ROOT / "assets" / "icons" / "itm-workben.ico"
    out_ico.parent.mkdir(parents=True, exist_ok=True)
    images = [render(n) for n in SIZES]
    images[-1].save(out_ico, format="ICO", sizes=[(n, n) for n in SIZES])

    ui = ROOT / "crates" / "itm-webui" / "assets"
    ui.mkdir(parents=True, exist_ok=True)
    images[-1].save(ui / "app.ico", format="ICO", sizes=[(n, n) for n in SIZES])
    render(512).save(ui / "app.png")
    render(192).save(ui / "app-192.png")

    # 窗口图标：tao 的 Icon::from_rgba 吃原始 RGBA
    (ui / "app-64.rgba").write_bytes(render(64).tobytes())

    for p in (out_ico, ui / "app.ico", ui / "app.png", ui / "app-192.png", ui / "app-64.rgba"):
        print(f"生成 {p.relative_to(ROOT)} ({p.stat().st_size} 字节)")


if __name__ == "__main__":
    main()
