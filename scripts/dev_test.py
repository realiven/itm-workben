#!/usr/bin/env python3
"""ITM 标准测试入口：透传运行 cargo test，结束后（无论成败）自动回收磁盘残留。

用法：
  python scripts/dev_test.py                        # 等价 cargo test --offline --workspace，结束自动回收
  python scripts/dev_test.py -p itm-webui           # 透传包过滤等参数，自动补 --offline
  python scripts/dev_test.py --no-gc ...            # 跳过结束时的自动回收（特殊调试用）
  python scripts/dev_test.py --release -p itm-sync --test blob_sync -- --nocapture
"""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))
import dev_gc  # noqa: E402


def main() -> int:
    extra = list(sys.argv[1:])
    do_gc = True
    if extra and extra[0] == "--no-gc":
        do_gc = False
        extra.pop(0)
    cmd = ["cargo", "test"]
    if "--offline" not in extra:
        cmd.append("--offline")
    if not extra:
        cmd.append("--workspace")
    cmd.extend(extra)

    env = dict(os.environ)
    mingw = r"D:\tools\mingw\mingw64\bin"
    rust_bin = str(Path.home() / ".rustup" / "toolchains" / "stable-x86_64-pc-windows-gnu" / "lib" / "rustlib" / "x86_64-pc-windows-gnu" / "bin")
    prepend = [p for p in (mingw, rust_bin) if Path(p).is_dir()]
    if prepend:
        env["PATH"] = os.pathsep.join(prepend) + os.pathsep + env.get("PATH", "")

    print("[dev_test] 执行:", " ".join(cmd), flush=True)
    rc = 1
    try:
        rc = subprocess.run(cmd, cwd=str(ROOT), env=env).returncode
    except KeyboardInterrupt:
        rc = 130
    finally:
        if do_gc:
            try:
                stats = dev_gc.run_gc(ROOT)
                freed = stats["build_freed"] + stats["test_tmp_freed"] + stats["runtime_freed"]
                print(f"[dev_test] 测试结束自动回收约 {freed / 1024**3:.2f} GB", flush=True)
            except Exception as exc:  # 回收失败绝不影响测试退出码
                print(f"[dev_test] 自动回收跳过（{exc}）", flush=True)
    return rc


if __name__ == "__main__":
    sys.exit(main())
