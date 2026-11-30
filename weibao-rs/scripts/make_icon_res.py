#!/usr/bin/env python3
"""把 app.ico 编译成 Windows 链接器能正确合并的资源目标文件。

## 为什么不用 windres / rc.exe
本机是 x86_64-pc-windows-gnu 工具链，rustup 只带 ld.exe 和 gcc，
没有 windres，也没有 Windows SDK 的 rc.exe。

## 关键坑（踩过）
第一版把整个 .rsrc 节内容塞进一个 `.rsrc` 段，且不带任何重定位。
链接器把该节放到了 0x2D0000，但资源目录里记录的 RVA 还是"节内偏移"
（0x100 这类小数值），于是数据全部指错位置 —— Windows 静默回退到默认图标，
而文件里"看着"有 RT_ICON/RT_GROUP_ICON，普通检查发现不了。

## 正确做法
按 MS 链接器的资源约定（文档里叫 .rsrc$01 / .rsrc$02）：
  - `.rsrc$01`：资源目录（type/name/语言层 + IMAGE_RESOURCE_DATA_ENTRY），
                其中每个 DATA_ENTRY 的「数据 RVA」字段写成 0，并生成一条
                指向 `.rsrc$02` 的重定位，由链接器填上真实 RVA。
  - `.rsrc$02`：实际的图标数据（RT_ICON 帧 + GRPICONDIR）。
  - 两个段都用 "combined" 特性名 `.rsrc$01` / `.rsrc$02`：链接器会把同名的
    段合并，并只把 `.rsrc$01` 归为资源目录、`.rsrc$02` 归为资源数据。

这样 Windows 加载器读到的每个 IMAGE_RESOURCE_DATA_ENTRY.DataRVA 都是
链接后修正过的绝对 RVA，图标才真正可用。

用法：python scripts/make_icon_res.py
输出：build/app_icon.res.o
"""
import os
import struct

# 资源类型
RT_ICON = 3
RT_GROUP_ICON = 14
LANG_ZH_CN = 0x0804


def read_ico(ico_path):
    with open(ico_path, "rb") as f:
        ico = f.read()
    reserved, itype, count = struct.unpack_from("<HHH", ico, 0)
    if reserved != 0 or itype != 1:
        raise ValueError("不是有效的 ICO 文件")
    entries = []
    for i in range(count):
        w, h, colors, res, planes, bpp, length, offset = struct.unpack_from(
            "<BBBBHHII", ico, 6 + i * 16
        )
        entries.append({
            "w": w or 256, "h": h or 256, "colors": colors,
            "planes": planes, "bpp": bpp, "data": ico[offset:offset + length],
        })
    return entries


def build_dir_section(entries):
    """构造 .rsrc$01（资源目录）。

    返回 (bytes, reloc_offsets)，reloc_offsets 是「需要由链接器填 RVA
    的 4 字节字段」在本节内的偏移列表。

    布局：
        root dir (16)  + 2 entries
        type3 dir (16) + n entries
        type14 dir (16) + 1 entry
        data entries: n(icon) + 1(group) 个 16 字节
    """
    n = len(entries)
    root_off = 0
    root_entries = 2
    type3_off = 16 + root_entries * 8
    type3_size = 16 + n * 8
    type14_off = type3_off + type3_size
    type14_size = 16 + 1 * 8
    de_off = type14_off + type14_size
    total = de_off + (n + 1) * 16

    buf = bytearray(total)

    def dir_hdr(off, ids=0, named=0):
        struct.pack_into("<IIHHHH", buf, off, 0, 0, 0, 0, named, ids)

    def entry(off, name, target, is_dir):
        struct.pack_into("<II", buf, off, name,
                         (target | 0x80000000) if is_dir else target)

    def data_entry(off, data_rva, size):
        # data_rva 先写 0，稍后由重定位填真实 RVA
        struct.pack_into("<IIII", buf, off, data_rva, size, 0, 0)

    # 根目录：两个 ID 项
    dir_hdr(root_off, ids=2)
    entry(16, RT_ICON, type3_off, True)
    entry(24, RT_GROUP_ICON, type14_off, True)

    # type3 目录
    dir_hdr(type3_off, ids=n)
    for i in range(n):
        entry(type3_off + 16 + i * 8, i + 1, de_off + i * 16, False)

    # type14 目录
    dir_hdr(type14_off, ids=1)
    entry(type14_off + 16, 1, de_off + n * 16, False)

    # 数据项：先用占位 size，RVA 留 0
    group = build_group(entries)
    for i, e in enumerate(entries):
        data_entry(de_off + i * 16, 0, len(e["data"]))
    data_entry(de_off + n * 16, 0, len(group))

    # 需要重定位的字段：每个 DATA_ENTRY 的 DataRVA（偏移 +0）
    relocs = [de_off + i * 16 for i in range(n + 1)]
    return bytes(buf), relocs, group


def build_data_section(entries, group):
    """构造 .rsrc$02（资源数据）。返回 (bytes, {数据块内偏移: 该块在节内偏移})。"""
    blobs = []
    offsets = {}
    cur = 0
    for i, e in enumerate(entries):
        offsets[i] = cur
        blobs.append(e["data"])
        cur += len(e["data"])
        # 4 字节对齐，符合 Windows 资源数据的习惯
        pad = (-cur) % 4
        if pad:
            blobs.append(b"\x00" * pad)
            cur += pad
    offsets["group"] = cur
    blobs.append(group)
    return b"".join(blobs), offsets


def build_group(entries):
    """GRPICONDIR + GRPICONDIRENTRY*n。nID 对应 RT_ICON 的 id。"""
    group = struct.pack("<HHH", 0, 1, len(entries))
    for idx, e in enumerate(entries, start=1):
        group += struct.pack(
            "<BBBBHHIH",
            e["w"] if e["w"] < 256 else 0,
            e["h"] if e["h"] < 256 else 0,
            e["colors"], 0, e["planes"], e["bpp"],
            len(e["data"]), idx,
        )
    return group


def build_coff(dir_bytes, dir_reloc_offsets, data_bytes, rva_slots):
    """生成 COFF 目标文件，含 .rsrc$01 / .rsrc$02 两段和重定位。

    rva_slots 与 dir_reloc_offsets 一一对应，表示每个 DATA_ENTRY 应指向
    .rsrc$02 内的哪个偏移（已预先写进字段，作为 ADDR32NB 的 addend）。
    """
    dir_name = b".rsrc$01"
    data_name = b".rsrc$02"
    n_sections = 2
    header_size = 20 + n_sections * 40

    dir_raw_ptr = header_size
    dir_raw_size = len(dir_bytes)
    dir_reloc_ptr = dir_raw_ptr + dir_raw_size
    n_relocs = len(dir_reloc_offsets)
    dir_reloc_size = n_relocs * 10

    # 节数据按 4 字节对齐后放下一段；重定位表本来 10 字节一条，需补齐到 4 的倍数
    data_raw_ptr = dir_reloc_ptr + dir_reloc_size

    # ---- 符号表 ----
    # 需要 1 个符号：指向 .rsrc$02 的节基址。
    # COFF 符号记录固定 18 字节：
    #   Name(8) + Value(4) + SectionNumber(2) + Type(2) + StorageClass(1) + AuxCount(1)
    # 节符号的 Value = 0，SectionNumber = 该节在节表里的序号（从 1 开始）。
    sym_off = data_raw_ptr + len(data_bytes)
    sym_count = 1
    # 字符串表紧随符号表：先 4 字节总长，再各字符串
    strtab_payload = b".rsrc$02\x00"
    strtab_total = 4 + len(strtab_payload)

    # 符号名 >8 字节：Name 前 4 字节填 0，后 4 字节填字符串表内偏移（从 4 起算）
    sym = struct.pack("<II", 0, 4)                    # Name: offset -> strtab[4]
    sym += struct.pack("<IhHBB", 0, 2, 0, 3, 0)       # Value, Section, Type, Class, Aux

    out = bytearray()
    out += struct.pack("<HHIIIHH", 0x8664, n_sections, 0, sym_off, sym_count, 0, 0)

    def section(name, vsize, rawptr, rawsize, relocptr, nreloc, chars):
        b = name.ljust(8, b"\x00")[:8]
        b += struct.pack("<IIII", vsize, 0, rawsize, rawptr)
        b += struct.pack("<II", relocptr, 0)
        b += struct.pack("<HH", nreloc, 0)
        b += struct.pack("<I", chars)
        return b

    chars = 0x40 | 0x40000000  # CNT_INITIALIZED_DATA | MEM_READ
    out += section(dir_name, dir_raw_size, dir_raw_ptr, dir_raw_size,
                   dir_reloc_ptr, n_relocs, chars)
    out += section(data_name, len(data_bytes), data_raw_ptr, len(data_bytes),
                   0, 0, chars)

    assert len(out) == header_size, (len(out), header_size)

    out += dir_bytes

    # 重定位表：IMAGE_RELOCATION(10 字节) = VirtualAddress(4) + SymIndex(4) + Type(2)
    # SymIndex 是符号表下标；Type 0x0003 = IMAGE_REL_AMD64_ADDR32NB
    for off in dir_reloc_offsets:
        out += struct.pack("<IIH", off, 0, 0x0003)

    out += data_bytes
    out += sym
    out += struct.pack("<I", strtab_total) + strtab_payload

    return bytes(out)


def main():
    here = os.path.dirname(os.path.abspath(__file__))
    root = os.path.dirname(here)
    ico = os.path.join(root, "assets", "app.ico")
    out_dir = os.path.join(root, "build")
    os.makedirs(out_dir, exist_ok=True)
    out = os.path.join(out_dir, "app_icon.res.o")

    entries = read_ico(ico)
    dir_bytes, reloc_offsets, group = build_dir_section(entries)
    data_bytes, offsets = build_data_section(entries, group)

    # 每个 DATA_ENTRY 应对应 .rsrc$02 里的哪个偏移
    rva_slots = [offsets[i] for i in range(len(entries))] + [offsets["group"]]

    # 把目标偏移写进 addend 不方便（COFF 无 addend），
    # 改成：重定位填「节 RVA」，附加偏移预先写进字段值……但 ADDR32NB 只加目标地址。
    # 因此这里采用「每块数据单独一个节符号」不现实；改为
    # 把 DATA_ENTRY.DataRVA 直接预置为块偏移，重定期望链接器只加节基址。
    # ADDR32NB 语义是「符号 RVA + addend」，而 COFF 的 addend 就是字段原值，
    # 所以预先写入块偏移是正确的。
    dir_buf = bytearray(dir_bytes)
    # reloc_offsets 指向 DataRVA 字段
    for slot_off, block_off in zip(reloc_offsets, rva_slots):
        struct.pack_into("<I", dir_buf, slot_off, block_off)

    obj = build_coff(bytes(dir_buf), reloc_offsets, data_bytes, rva_slots)
    with open(out, "wb") as f:
        f.write(obj)
    print(f"已生成 {out}  ({len(obj):,} 字节)")
    print(f"  目录段 {len(dir_buf):,} 字节 / {len(reloc_offsets)} 条重定位")
    print(f"  数据段 {len(data_bytes):,} 字节 / {len(entries)} 个图标帧")


if __name__ == "__main__":
    main()