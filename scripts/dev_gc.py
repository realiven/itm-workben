#!/usr/bin/env python3
"""ITM 开发磁盘自动回收器（零第三方依赖，仅 Python 标准库）。

背景（2026-12-25 实测核实）：
- Cargo 1.100 默认把每个编译单元放在 target/<profile>/build/<crate>/<metadata>/ 下，
  <metadata> 包含包版本号（PackageId）与 profile 等编译参数；版本号 bump 或参数变化
  都会生成一套全新的哈希目录，而 Cargo stable 从不回收旧哈希目录（-Z gc 仍为 nightly 专属）。
- 测试临时目录 target/test-tmp 下大量目录按进程号 PID 命名，测试只在上次重跑前删同名目录，
  带新 PID 的旧目录永不清理；.runtime 下部分一次性验证批次也残留整套 exe + data 副本。

安全原则：
1. 只在 cargo / rustc 未运行时回收编译缓存；有编译进程在跑时直接跳过 build 目录。
2. 最终可执行文件（如 target/debug/itm-workben.exe）与 build 目录内文件是硬链接，
   删除旧 build/<hash> 目录不会删掉最终 exe；预算 LRU 保证当前活跃配置（最新 mtime）最后淘汰。
3. .runtime 只清理显式前缀白名单中的超期验证副本，测试种子目录（webui-write-test、
   webui-test-data、baseline 等）与资料目录永久不动。
4. 删除失败（文件被占用等）只跳过、不抛异常中断主流程。
"""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

PROJECT_ROOT = Path(__file__).resolve().parent.parent

# 默认预算（字节）：够同时缓存多套版本号 / 测试与 check 配置，来回切换依然 Fresh 不重编
DEFAULT_BUDGETS = {
    "debug": 20 * 1024**3,            # target/debug/build 上限 20 GB，超了降到 16 GB
    "release": 8 * 1024**3,           # target/release/build 上限 8 GB，超了降到 6.4 GB
    "debug_incremental": 8 * 1024**3, # target/debug/incremental 上限 8 GB，超了降到 6.4 GB
}
LOW_WATER_RATIO = 0.8
MAX_HASH_AGE_SEC = 14 * 86400      # 超过 14 天未改动的 build/<hash> 目录视为冷缓存
TEST_TMP_MAX_AGE_SEC = 24 * 3600   # test-tmp 顶层项超过 24 小时未改动即清理
RUNTIME_COPY_MAX_AGE_SEC = 3 * 86400  # .runtime 验证副本超过 3 天未改动即清理

# test-tmp 中需要长期保留的样张目录（其余超期即删）
TEST_TMP_KEEP_NAMES = {"ledger-print-sample"}

# .runtime 下允许按年龄回收的「一次性验证副本目录」前缀白名单
RUNTIME_PRUNE_PREFIXES = (
    "verify-",
    "fix-verify-",
    "full-audit-",
    "popup-ux-verify",
    "ui-polish-audit",
    "qa4-verify",
    "release-verify-",
    "release-smoke",
    "release-smoke-",
    "portable-verify",
    "portable-test",
)


def _now() -> float:
    return time.time()


def _entry_mtime(path: Path) -> float:
    """取目录内文件的最新 mtime（限深遍历，避免极端耗时；失败退回目录自身 mtime）。"""
    latest = 0.0
    stack = [path]
    visited = 0
    while stack and visited < 20000:
        cur = stack.pop()
        try:
            with os.scandir(cur) as it:
                for entry in it:
                    visited += 1
                    try:
                        st = entry.stat(follow_symlinks=False)
                        if st.st_mtime > latest:
                            latest = st.st_mtime
                        if entry.is_dir(follow_symlinks=False):
                            stack.append(Path(entry.path))
                    except OSError:
                        continue
        except OSError:
            continue
    try:
        own = path.stat().st_mtime
        if own > latest:
            latest = own
    except OSError:
        pass
    return latest or 0.0


def _safe_remove(path: Path, dry_run: bool = False) -> int:
    """删除文件或目录，返回释放字节数；失败返回 0 不抛错。"""
    freed = 0
    try:
        if path.is_symlink() or path.is_file():
            try:
                freed = path.stat().st_size
            except OSError:
                freed = 0
            if not dry_run:
                path.unlink(missing_ok=True)
            return freed
        if not path.is_dir():
            return 0
        # 先统计大小（限制遍历量，避免超大目录统计本身卡死）
        stack = [path]
        count = 0
        while stack and count < 100000:
            d = stack.pop()
            try:
                with os.scandir(d) as it:
                    for e in it:
                        count += 1
                        try:
                            if e.is_dir(follow_symlinks=False):
                                stack.append(Path(e.path))
                            elif e.is_file(follow_symlinks=False):
                                freed += e.stat(follow_symlinks=False).st_size
                        except OSError:
                            pass
            except OSError:
                pass
        if not dry_run:
            shutil.rmtree(path, ignore_errors=True)
        # 返回估算值即可（被占用删不掉的差额极小）
        return freed if (dry_run or not path.exists()) else max(0, freed)
    except OSError:
        return 0


def _dir_size(path: Path) -> int:
    total = 0
    stack = [path]
    while stack:
        d = stack.pop()
        try:
            with os.scandir(d) as it:
                for e in it:
                    try:
                        if e.is_dir(follow_symlinks=False):
                            stack.append(Path(e.path))
                        elif e.is_file(follow_symlinks=False):
                            total += e.stat(follow_symlinks=False).st_size
                    except OSError:
                        pass
        except OSError:
            pass
    return total


def is_compiler_running() -> bool:
    """只读检查是否有 cargo/rustc 进程在运行（带超时，绝不挂起）。

    注意：中文 Windows 的 tasklist 输出是 GBK，必须按原始 bytes 做 ASCII 匹配，
    不能用 text=True（UTF-8）解码，否则 reader 线程会抛 UnicodeDecodeError。
    """
    try:
        out = subprocess.run(
            ["tasklist", "/FI", "IMAGENAME eq cargo.exe", "/NH"],
            capture_output=True, timeout=8,
        ).stdout
        if b"cargo.exe" in out.lower():
            return True
        out = subprocess.run(
            ["tasklist", "/FI", "IMAGENAME eq rustc.exe", "/NH"],
            capture_output=True, timeout=8,
        ).stdout
        return b"rustc.exe" in out.lower()
    except Exception:
        # 查不到时保守视为「有编译在跑」，宁可少清一次也不误删正在编译的目录
        return True


def prune_build_dir(
    build_root: Path,
    budget_bytes: int,
    now: float,
    dry_run: bool = False,
    verbose: bool = False,
    two_level: bool = True,
) -> tuple[int, int]:
    """按容量预算 + 超龄规则回收编译缓存目录。返回 (释放字节, 删除目录数)。

    two_level=True 对应 target/<profile>/build/<pkg>/<hash> 两层结构；
    two_level=False 对应 target/<profile>/incremental/<crate>-<hash> 单层结构。
    """
    if not build_root.is_dir():
        return 0, 0

    low_water = int(budget_bytes * LOW_WATER_RATIO)
    dirs: list[tuple[float, int, Path]] = []  # (mtime, size, path)
    hash_dirs: list[Path] = []
    if two_level:
        for pkg in sorted(build_root.iterdir()):
            if pkg.is_dir():
                hash_dirs.extend(h for h in pkg.iterdir() if h.is_dir())
    else:
        hash_dirs = [h for h in sorted(build_root.iterdir()) if h.is_dir()]

    for hdir in hash_dirs:
        mt = _entry_mtime(hdir)
        sz = _dir_size(hdir)
        dirs.append((mt, sz, hdir))

    removed_bytes = 0
    removed_count = 0

    def do_remove(item: tuple[float, int, Path]) -> None:
        nonlocal removed_bytes, removed_count
        mt, sz, p = item
        got = _safe_remove(p, dry_run=dry_run)
        removed_bytes += got if got else sz
        removed_count += 1
        if verbose:
            try:
                rel = p.relative_to(PROJECT_ROOT)
            except ValueError:
                rel = p
            print(f"  [cache] 回收 {rel} ({sz / 1024**2:.0f} MB)")

    # 1) 先清超过 MAX_HASH_AGE_SEC 未修改的冷目录
    dirs.sort(key=lambda x: x[0])
    remaining = []
    for item in dirs:
        if now - item[0] > MAX_HASH_AGE_SEC:
            do_remove(item)
        else:
            remaining.append(item)
    dirs = remaining

    # 2) 若总占用仍超预算，按 mtime 从旧到新 LRU 淘汰到低水位
    current_est = sum(x[1] for x in dirs)
    for item in dirs:
        if current_est <= low_water:
            break
        do_remove(item)
        current_est -= item[1]

    return removed_bytes, removed_count


def prune_test_tmp(
    test_tmp: Path,
    now: float,
    max_age_sec: float = TEST_TMP_MAX_AGE_SEC,
    dry_run: bool = False,
    verbose: bool = False,
) -> int:
    if not test_tmp.is_dir():
        return 0
    freed = 0
    for item in sorted(test_tmp.iterdir()):
        if item.name in TEST_TMP_KEEP_NAMES:
            continue
        try:
            mt = item.stat().st_mtime
        except OSError:
            continue
        if now - mt > max_age_sec:
            got = _safe_remove(item, dry_run=dry_run)
            freed += got
            if verbose and got:
                print(f"  [test-tmp] 回收 {item.name} ({got / 1024**2:.1f} MB)")
    return freed


def prune_runtime_copies(
    runtime_dir: Path,
    now: float,
    max_age_sec: float = RUNTIME_COPY_MAX_AGE_SEC,
    dry_run: bool = False,
    verbose: bool = False,
) -> int:
    if not runtime_dir.is_dir():
        return 0
    freed = 0
    for item in sorted(runtime_dir.iterdir()):
        if not item.is_dir():
            continue
        if not any(item.name.startswith(pfx) for pfx in RUNTIME_PRUNE_PREFIXES):
            continue
        # 目录内最新文件时间作为活跃度依据，避免外层空目录时间新但里面全是旧副本
        mt = max(item.stat().st_mtime, _entry_mtime(item))
        if now - mt > max_age_sec:
            got = _safe_remove(item, dry_run=dry_run)
            freed += got
            if verbose and got:
                print(f"  [.runtime] 回收 {item.name} ({got / 1024**3:.2f} GB)")
    return freed


def run_gc(
    root: Path = PROJECT_ROOT,
    debug_budget: int = DEFAULT_BUDGETS["debug"],
    release_budget: int = DEFAULT_BUDGETS["release"],
    debug_inc_budget: int = DEFAULT_BUDGETS["debug_incremental"],
    dry_run: bool = False,
    verbose: bool = False,
    force_build: bool = False,
) -> dict:
    """执行一次完整回收，返回统计字典。force_build 仅供明确手动指定使用。"""
    root = Path(root)
    now = _now()
    stats = {"build_freed": 0, "test_tmp_freed": 0, "runtime_freed": 0, "build_dirs_removed": 0, "skipped_build": False}

    if force_build or not is_compiler_running():
        targets = [
            (root / "target" / "debug" / "build", debug_budget, True),
            (root / "target" / "release" / "build", release_budget, True),
            (root / "target" / "debug" / "incremental", debug_inc_budget, False),
        ]
        for bdir, budget, two_level in targets:
            freed, cnt = prune_build_dir(bdir, budget, now, dry_run=dry_run, verbose=verbose, two_level=two_level)
            stats["build_freed"] += freed
            stats["build_dirs_removed"] += cnt
    else:
        stats["skipped_build"] = True

    stats["test_tmp_freed"] = prune_test_tmp(root / "target" / "test-tmp", now, dry_run=dry_run, verbose=verbose)
    stats["runtime_freed"] = prune_runtime_copies(root / ".runtime", now, dry_run=dry_run, verbose=verbose)
    return stats


def main() -> int:
    ap = argparse.ArgumentParser(description="ITM 开发磁盘自动回收（只清旧编译哈希与超期测试残留）")
    ap.add_argument("--dry-run", action="store_true", help="只统计将回收多少，不实际删除")
    ap.add_argument("-v", "--verbose", action="store_true", help="打印逐项回收明细")
    ap.add_argument("--debug-budget-gb", type=float, default=DEFAULT_BUDGETS["debug"] / 1024**3)
    ap.add_argument("--release-budget-gb", type=float, default=DEFAULT_BUDGETS["release"] / 1024**3)
    args = ap.parse_args()

    stats = run_gc(
        debug_budget=int(args.debug_budget_gb * 1024**3),
        release_budget=int(args.release_budget_gb * 1024**3),
        dry_run=args.dry_run,
        verbose=args.verbose,
    )
    total = stats["build_freed"] + stats["test_tmp_freed"] + stats["runtime_freed"]
    tag = "[dry-run] " if args.dry_run else ""
    print(
        f"{tag}磁盘自动回收：合计释放约 {total / 1024**3:.2f} GB "
        f"（编译哈希缓存 {stats['build_freed'] / 1024**3:.2f} GB / {stats['build_dirs_removed']} 个旧目录，"
        f"test-tmp {stats['test_tmp_freed'] / 1024**2:.0f} MB，.runtime 验证副本 {stats['runtime_freed'] / 1024**3:.2f} GB）"
    )
    if stats["skipped_build"]:
        print("提示：检测到 cargo/rustc 正在运行，本次已安全跳过 build 目录清理。")
    return 0


if __name__ == "__main__":
    sys.exit(main())
