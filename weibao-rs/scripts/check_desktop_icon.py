"""用 Shell API 取桌面快捷方式的实际图标，模拟资源管理器显示的效果。

用法：python scripts/check_desktop_icon.py
输出：%TEMP%\\desktop_icon_check.png（多尺寸拼图）

为什么不用 System.Drawing.Icon：那个只读 .ico 文件；
资源管理器对 .lnk 是先取 IconLocation 再走 shell 缓存，
用 SHGetFileInfo 才能看到「用户真正看到的那个图标」。
"""
import ctypes
import ctypes.wintypes as wt
import os
import sys

try:
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
except Exception:
    pass

from PIL import Image

SHGFI_ICON = 0x000000100
SHGFI_LARGEICON = 0x000000000
SHGFI_SMALLICON = 0x000000001
SHGFI_USEFILEATTRIBUTES = 0x000000010

shell32 = ctypes.WinDLL("shell32", use_last_error=True)
user32 = ctypes.WinDLL("user32", use_last_error=True)
gdi32 = ctypes.WinDLL("gdi32", use_last_error=True)

# 必须声明 argtypes：64 位下 HICON/HBITMAP 是 void*，
# 不声明时 ctypes 默认按 C int 传参，句柄会被截断成 "int too long to convert"。
HANDLE = ctypes.c_void_p

shell32.SHGetFileInfoW.argtypes = [
    wt.LPCWSTR, wt.DWORD, ctypes.c_void_p, wt.UINT, wt.UINT,
]
shell32.SHGetFileInfoW.restype = ctypes.c_void_p

user32.GetIconInfo.argtypes = [HANDLE, ctypes.c_void_p]
user32.GetIconInfo.restype = wt.BOOL
user32.GetDC.argtypes = [HANDLE]
user32.GetDC.restype = HANDLE
user32.ReleaseDC.argtypes = [HANDLE, HANDLE]
user32.DestroyIcon.argtypes = [HANDLE]
user32.DestroyIcon.restype = wt.BOOL

gdi32.GetObjectW.argtypes = [HANDLE, ctypes.c_int, ctypes.c_void_p]
gdi32.GetObjectW.restype = ctypes.c_int
gdi32.CreateCompatibleDC.argtypes = [HANDLE]
gdi32.CreateCompatibleDC.restype = HANDLE
gdi32.SelectObject.argtypes = [HANDLE, HANDLE]
gdi32.SelectObject.restype = HANDLE
gdi32.GetDIBits.argtypes = [
    HANDLE, HANDLE, wt.UINT, wt.UINT, ctypes.c_void_p, ctypes.c_void_p, wt.UINT
]
gdi32.GetDIBits.restype = ctypes.c_int
gdi32.DeleteDC.argtypes = [HANDLE]
gdi32.DeleteObject.argtypes = [HANDLE]


class SHFILEINFO(ctypes.Structure):
    _fields_ = [
        ("hIcon", wt.HICON),
        ("iIcon", ctypes.c_int),
        ("dwAttributes", wt.DWORD),
        ("szDisplayName", wt.WCHAR * 260),
        ("szTypeName", wt.WCHAR * 80),
    ]


class ICONINFO(ctypes.Structure):
    _fields_ = [
        ("fIcon", wt.BOOL),
        ("xHotspot", wt.DWORD),
        ("yHotspot", wt.DWORD),
        ("hbmMask", wt.HBITMAP),
        ("hbmColor", wt.HBITMAP),
    ]


class BITMAP(ctypes.Structure):
    _fields_ = [
        ("bmType", wt.LONG),
        ("bmWidth", wt.LONG),
        ("bmHeight", wt.LONG),
        ("bmWidthBytes", wt.LONG),
        ("bmPlanes", wt.WORD),
        ("bmBitsPixel", wt.WORD),
        ("bmBits", ctypes.c_void_p),
    ]


class BITMAPINFOHEADER(ctypes.Structure):
    _fields_ = [
        ("biSize", wt.DWORD),
        ("biWidth", wt.LONG),
        ("biHeight", wt.LONG),
        ("biPlanes", wt.WORD),
        ("biBitCount", wt.WORD),
        ("biCompression", wt.DWORD),
        ("biSizeImage", wt.DWORD),
        ("biXPelsPerMeter", wt.LONG),
        ("biYPelsPerMeter", wt.LONG),
        ("biClrUsed", wt.DWORD),
        ("biClrImportant", wt.DWORD),
    ]


class BITMAPINFO(ctypes.Structure):
    _fields_ = [("bmiHeader", BITMAPINFOHEADER), ("bmiColors", wt.DWORD * 3)]


def icon_to_image(hicon):
    """把 HICON 转成 PIL Image（BGRA 自下而上 → RGBA）。"""
    info = ICONINFO()
    if not user32.GetIconInfo(hicon, ctypes.byref(info)):
        raise RuntimeError("GetIconInfo 失败")

    bm = BITMAP()
    gdi32.GetObjectW(info.hbmColor, ctypes.sizeof(bm), ctypes.byref(bm))
    w, h = bm.bmWidth, bm.bmHeight

    hdc = user32.GetDC(None)
    memdc = gdi32.CreateCompatibleDC(hdc)
    bi = BITMAPINFO()
    bi.bmiHeader.biSize = ctypes.sizeof(BITMAPINFOHEADER)
    bi.bmiHeader.biWidth = w
    bi.bmiHeader.biHeight = -h          # 负数 = 自上而下
    bi.bmiHeader.biPlanes = 1
    bi.bmiHeader.biBitCount = 32
    bi.bmiHeader.biCompression = 0

    buf = ctypes.create_string_buffer(w * h * 4)
    gdi32.SelectObject(memdc, info.hbmColor)
    gdi32.GetDIBits(memdc, info.hbmColor, 0, h, buf, ctypes.byref(bi), 0)
    gdi32.DeleteDC(memdc)
    user32.ReleaseDC(None, hdc)

    img = Image.frombuffer("RGBA", (w, h), buf, "raw", "BGRA", 0, 1)
    gdi32.DeleteObject(info.hbmColor)
    gdi32.DeleteObject(info.hbmMask)
    return img


def get_icon(path, large=True):
    flags = SHGFI_ICON | (SHGFI_LARGEICON if large else SHGFI_SMALLICON)
    info = SHFILEINFO()
    # 对已存在的文件不要加 USEFILEATTRIBUTES，否则会按扩展名给通用图标
    r = shell32.SHGetFileInfoW(
        ctypes.c_wchar_p(path), 0, ctypes.byref(info),
        ctypes.sizeof(info), flags
    )
    if not r or not info.hIcon:
        return None
    try:
        return icon_to_image(info.hIcon)
    finally:
        user32.DestroyIcon(info.hIcon)


def main():
    desktop = os.path.join(os.environ["USERPROFILE"], "Desktop")
    lnk = os.path.join(desktop, "联齐消防工作台.lnk")

    targets = []
    if os.path.exists(lnk):
        targets.append(("桌面快捷方式 (lnk)", lnk))
    here = os.path.dirname(os.path.abspath(__file__))
    exe = os.path.join(os.path.dirname(here), "target", "release", "itm-workben.exe")
    if os.path.exists(exe):
        targets.append(("target/release exe", exe))
    rt_exe = os.path.join(os.path.dirname(os.path.dirname(here)),
                          "itm-workben", "itm-workben.exe")
    if os.path.exists(rt_exe):
        targets.append(("运行目录 exe", rt_exe))
    ico = os.path.join(os.path.dirname(here), "assets", "app.ico")
    if os.path.exists(ico):
        targets.append(("assets/app.ico", ico))

    if not targets:
        print("没有可检查的目标")
        sys.exit(1)

    tiles = []
    for label, path in targets:
        for large in (True, False):
            img = get_icon(path, large)
            if img is None:
                print(f"[FAIL] {label} {'大' if large else '小'}图标取不到")
                continue
            size = "大(32)" if large else "小(16)"
            print(f"[OK] {label} {size}: {img.size}")
            tiles.append((f"{label} {size}", img))

    if not tiles:
        sys.exit(1)

    # 放大拼图便于肉眼看
    zoom = 8
    pad = 14
    width = sum(t[1].width * zoom + pad for t in tiles) + pad
    height = max(t[1].height for t in tiles) * zoom + pad * 2
    sheet = Image.new("RGBA", (width, height), (241, 245, 249, 255))
    x = pad
    for _label, img in tiles:
        big = img.resize((img.width * zoom, img.height * zoom), Image.NEAREST)
        sheet.paste(big, (x, pad), big)
        x += img.width * zoom + pad

    out = os.path.join(os.environ["TEMP"], "desktop_icon_check.png")
    sheet.save(out)
    print(f"\n拼图已保存：{out}")
    print("顺序：" + " | ".join(t[0] for t in tiles))


if __name__ == "__main__":
    main()