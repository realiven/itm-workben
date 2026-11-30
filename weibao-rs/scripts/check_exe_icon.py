"""深度校验 exe 里的图标资源：不只查类型存在，还要把数据取出来解码验证。

用法：python scripts/check_exe_icon.py [exe路径]

之前只检查「资源类型 3 和 14 存在」，但资源目录结构如果有问题
（比如数据项 RVA 没修正），Windows 会静默回退到默认图标，
文件里却"看着"有资源。这里直接把 RT_GROUP_ICON 和每个 RT_ICON
的字节抽出来喂给 Pillow，能解码才算真的可用。
"""
import io
import os
import struct
import sys

try:
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
except Exception:
    pass


def load_pe(path):
    with open(path, "rb") as f:
        data = f.read()

    if data[:2] != b"MZ":
        raise ValueError("不是 PE 文件")
    e_lfanew = struct.unpack_from("<I", data, 0x3C)[0]
    if data[e_lfanew:e_lfanew + 4] != b"PE\x00\x00":
        raise ValueError("缺少 PE 签名")

    coff = e_lfanew + 4
    n_sections = struct.unpack_from("<H", data, coff + 2)[0]
    opt_size = struct.unpack_from("<H", data, coff + 16)[0]
    opt = coff + 20
    magic = struct.unpack_from("<H", data, opt)[0]
    dd_off = opt + (112 if magic == 0x20B else 96)
    res_rva, res_size = struct.unpack_from("<II", data, dd_off + 2 * 8)

    sec_off = opt + opt_size
    sections = []
    for i in range(n_sections):
        base = sec_off + i * 40
        name = data[base:base + 8].rstrip(b"\x00").decode(errors="replace")
        vsize, vaddr, rawsize, rawptr = struct.unpack_from("<IIII", data, base + 8)
        sections.append({"name": name, "vaddr": vaddr, "vsize": vsize,
                         "rawptr": rawptr, "rawsize": rawsize})

    def rva_to_off(rva):
        for s in sections:
            span = max(s["vsize"], s["rawsize"])
            if s["vaddr"] <= rva < s["vaddr"] + span:
                return s["rawptr"] + (rva - s["vaddr"])
        return None

    return data, sections, res_rva, res_size, rva_to_off


def walk_dir(data, base, off, depth=0, path="root"):
    """递归遍历资源目录，返回 [(类型名, id, 数据字节)]。"""
    if off is None:
        return []
    named, ids = struct.unpack_from("<HH", data, base + off + 12)
    out = []
    for i in range(named + ids):
        ent = base + off + 16 + i * 8
        name_field, off_field = struct.unpack_from("<II", data, ent)
        is_named = bool(name_field & 0x80000000)
        is_subdir = bool(off_field & 0x80000000)
        target = off_field & 0x7FFFFFFF
        key = name_field if not is_named else f"#{name_field & 0x7FFFFFFF}"
        if is_subdir:
            out += walk_dir(data, base, target, depth + 1, f"{path}/{key}")
        else:
            # 叶子：IMAGE_RESOURCE_DATA_ENTRY
            rva, size, codepage, _res = struct.unpack_from("<IIII", data, base + target)
            out.append((path, key, rva, size))
    return out


def main():
    here = os.path.dirname(os.path.abspath(__file__))
    root = os.path.dirname(here)
    target = sys.argv[1] if len(sys.argv) > 1 else os.path.join(
        root, "target", "release", "itm-workben.exe"
    )
    if not os.path.exists(target):
        print(f"找不到文件：{target}")
        sys.exit(1)

    data, sections, res_rva, res_size, rva_to_off = load_pe(target)
    print(f"文件：{target}")
    print(f"大小：{os.path.getsize(target):,} 字节")
    print("节：" + ", ".join(s["name"] for s in sections))
    print(f"资源目录 RVA=0x{res_rva:X} size={res_size}")

    if res_rva == 0:
        print("结果：没有资源段 [FAIL]")
        sys.exit(1)

    base = rva_to_off(res_rva)
    if base is None:
        print("结果：资源 RVA 无法映射到文件偏移 [FAIL]")
        sys.exit(1)

    leaves = walk_dir(data, base, 0)
    print(f"资源叶子节点数：{len(leaves)}")
    for p, key, rva, size in leaves:
        print(f"  {p}/{key}  rva=0x{rva:X} size={size}")

    # 关键：把数据取出来解码
    try:
        from PIL import Image
    except ImportError:
        print("（未安装 Pillow，跳过内容解码）")
        Image = None

    icons_ok = 0
    icons_bad = 0
    for p, key, rva, size in leaves:
        if "/3" not in p:      # RT_ICON
            continue
        off = rva_to_off(rva)
        if off is None:
            print(f"  [BAD] RT_ICON {key}: RVA 无法映射")
            icons_bad += 1
            continue
        blob = data[off:off + size]
        if Image is None:
            continue
        try:
            # RT_ICON 里的数据是裸 DIB（无 BITMAPFILEHEADER）或 PNG
            if blob[:4] == b"\x89PNG":
                im = Image.open(io.BytesIO(blob))
                im.load()
            else:
                # RT_ICON 里存的是「裸 DIB」：从 BITMAPINFOHEADER 开始，
                # 没有 BITMAPFILEHEADER。要喂给 Pillow 得补一个 14 字节文件头，
                # 并且 biHeight 是实际高度的 2 倍（含 AND 掩码），
                # 转成 BMP 时需要把它改回单倍，否则 Pillow 会读不满 → truncated。
                bi_size = struct.unpack_from("<I", blob, 0)[0]
                dib = bytearray(blob)
                bi_width = struct.unpack_from("<i", dib, 4)[0]
                bi_height = struct.unpack_from("<i", dib, 8)[0]
                real_h = abs(bi_height) // 2
                struct.pack_into("<i", dib, 8, real_h)
                bpp = struct.unpack_from("<H", dib, 14)[0]
                # 图像数据大小 = 每行字节（4 字节对齐）* 高
                row_bytes = ((bi_width * bpp + 31) // 32) * 4
                struct.pack_into("<I", dib, 20, row_bytes * real_h)
                # 裁掉尾部 AND 掩码，只留像素
                pixel_len = row_bytes * real_h
                body = bytes(dib[:bi_size]) + bytes(dib[bi_size:bi_size + pixel_len])
                file_hdr = b"BM" + struct.pack(
                    "<IHHI", 14 + len(body), 0, 0, 14 + bi_size
                )
                im = Image.open(io.BytesIO(file_hdr + body))
                im.load()
            print(f"  [OK] RT_ICON {key}: 解码成功 {im.size} {im.mode}")
            icons_ok += 1
        except Exception as e:
            print(f"  [BAD] RT_ICON {key}: 解码失败 {e}")
            icons_bad += 1

    groups = [l for l in leaves if "/14" in l[0]]
    print(f"RT_GROUP_ICON 数量：{len(groups)}")
    for p, key, rva, size in groups:
        off = rva_to_off(rva)
        if off is None:
            print(f"  [BAD] GROUP {key}: RVA 无法映射")
            continue
        blob = data[off:off + size]
        reserved, itype, count = struct.unpack_from("<HHH", blob, 0)
        print(f"  [OK] GROUP {key}: {count} 帧, type={itype}")

    # 还要确认数据目录里声明的 size 和实际一致
    print()
    if icons_ok > 0 and icons_bad == 0 and groups:
        print(f"结果：{icons_ok} 个图标帧全部可解码 + {len(groups)} 个图标组 -> 图标有效 [OK]")
        sys.exit(0)
    print("结果：图标资源无效，Windows 会回退到默认图标 [FAIL]")
    sys.exit(1)


if __name__ == "__main__":
    main()