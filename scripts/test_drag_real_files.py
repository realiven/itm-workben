#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""真实磁盘文件拖拽/上传端到端验收（修复 WebView2 自定义协议 xhr.send(File) 丢字节的防回归测试）。

与旧的合成 `new File([bytes], name)` 拖拽测试不同：本脚本通过 WebView2 调试协议（CDP）
`Input.dispatchDragEvent` 注入磁盘上的真实 .jpg / .mp4 / .mov / .zip 文件路径，
走浏览器真实的 OS 文件句柄 DataTransfer、webkitGetAsEntry 与 XHR 上传管线。

依赖：debug 构建的 target/debug/itm-workben.exe（需包含 ITM_CDP_DEBUG_PORT 调试钩子，
      release 构建不编译该钩子）与 Python Pillow。
安全约定：
  - 复制 exe/dll 到 target/test-tmp/ 独立目录运行，绝不跑原件、绝不碰在用数据；
  - ITM_OFFSCREEN=1 窗口在 -6000,-6000 屏幕外（每次操作核对窗口矩形 < -1000）；
  - 不动系统鼠标/键盘/剪贴板；确认弹窗仅通过页内 DOM click 点击；
  - 按自己记录的 PID 树与 Windows Job Object（KILL_ON_JOB_CLOSE）收尾。

用法：
  python scripts/test_drag_real_files.py
退出码 0 = 全部通过；非 0 = 存在失败。
"""
from __future__ import annotations

import ctypes
from ctypes import wintypes
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import time
import urllib.request
from PIL import Image

ROOT = Path(__file__).resolve().parents[1]
user32 = ctypes.windll.user32
kernel32 = ctypes.windll.kernel32

CDP_RUNNER_JS = r"""
import fs from 'node:fs';
const [wsUrl, cmdFile, outFile] = process.argv.slice(2);
const cmds = JSON.parse(fs.readFileSync(cmdFile, 'utf8'));
const results = [];
const consoleEvents = [];
const ws = new WebSocket(wsUrl);
let nextId = 1;
const pending = new Map();
function send(method, params = {}) {
  return new Promise((resolve, reject) => {
    const id = nextId++;
    pending.set(id, { resolve, reject, method });
    ws.send(JSON.stringify({ id, method, params }));
  });
}
ws.addEventListener('message', (ev) => {
  let msg;
  try { msg = JSON.parse(String(ev.data)); } catch { return; }
  if (msg.id && pending.has(msg.id)) {
    const p = pending.get(msg.id);
    pending.delete(msg.id);
    if (msg.error) p.reject(new Error(p.method + ': ' + JSON.stringify(msg.error)));
    else p.resolve(msg.result || {});
  } else if (msg.method === 'Runtime.consoleAPICalled' || msg.method === 'Runtime.exceptionThrown') {
    consoleEvents.push(msg);
  }
});
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
ws.addEventListener('open', async () => {
  try {
    await send('Runtime.enable');
    for (const c of cmds) {
      try {
        const res = await send(c.method, c.params || {});
        results.push({ id: c.id, ok: true, result: res });
      } catch (e) {
        results.push({ id: c.id, ok: false, error: String((e && e.message) || e) });
      }
      if (c.sleepAfterMs) await sleep(c.sleepAfterMs);
    }
    fs.writeFileSync(outFile, JSON.stringify({ results, consoleEvents }, null, 2), 'utf8');
    ws.close();
    process.exit(0);
  } catch (e) {
    try { fs.writeFileSync(outFile, JSON.stringify({ fatal: String((e && e.stack) || e), results }, null, 2), 'utf8'); } catch {}
    process.exit(1);
  }
});
setTimeout(() => { try { fs.writeFileSync(outFile, JSON.stringify({ fatal: 'timeout' })); } catch {} process.exit(3); }, 150000);
"""


def find_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class IsolatedOffscreenApp:
    """在 target/test-tmp 下复制运行一个完全隔离的离屏实例。"""

    def __init__(self, cdp_port: int, src_exe: Path):
        self.cdp_port = cdp_port
        self.run_root = ROOT / "target" / "test-tmp" / f"real-drag-e2e-{os.getpid()}-{int(time.time())}"
        self.app_dir = self.run_root / "app"
        self.data_dir = self.run_root / "data"
        self.fake_desktop = self.run_root / "fake-desktop"
        for d in (self.app_dir, self.data_dir, self.fake_desktop, self.app_dir / "backups"):
            d.mkdir(parents=True, exist_ok=True)

        shutil.copy2(src_exe, self.app_dir / "itm-workben.exe")
        dll_candidates = [
            ROOT / ".runtime" / "cache" / "tray-test" / "WebView2Loader.dll",
            src_exe.parent / "WebView2Loader.dll",
            ROOT / "target" / "release" / "WebView2Loader.dll",
        ]
        for dll in dll_candidates:
            if dll.is_file():
                shutil.copy2(dll, self.app_dir / "WebView2Loader.dll")
                break
        if not (self.app_dir / "WebView2Loader.dll").is_file():
            raise RuntimeError("找不到 WebView2Loader.dll 供隔离测试使用")

        self.js_file = self.run_root / "step.js"
        self.out_file = self.run_root / "selftest_out.json"
        self.trace_file = self.run_root / "trace.log"
        self.js_file.write_text("window.__bootGuard = true;", encoding="utf-8")

        env = {k: v for k, v in os.environ.items() if k.lower() not in ("https_proxy", "http_proxy", "all_proxy")}
        env.update({
            "ITM_OFFSCREEN": "1",
            "ITM_SELFTEST_MS": "1",
            "ITM_SELFTEST_JS": str(self.js_file),
            "ITM_SELFTEST_OUT": str(self.out_file),
            "ITM_SELFTEST_MAX_MS": "900000",
            "ITM_TRACE_OUT": str(self.trace_file),
            "ITM_DATA_DIR": str(self.data_dir),
            "ITM_NO_AUTODISCOVER": "1",
            "ITM_SYNC_PORT": str(find_free_port()),
            "ITM_DISCOVERY_PORT": str(find_free_port()),
            "ITM_SHORTCUT_DESKTOP": str(self.fake_desktop),
            "ITM_UPDATE_URL": "http://127.0.0.1:9/drag-e2e-offline",
            "ITM_NO_DESKTOP_SHORTCUT": "1",
            "ITM_CDP_DEBUG_PORT": str(cdp_port),
        })
        self.proc = subprocess.Popen([str(self.app_dir / "itm-workben.exe")], cwd=str(self.app_dir), env=env)
        self._job = self._assign_job(self.proc.pid)
        self.hwnd = None
        self.cdp_seq = 0

        deadline = time.time() + 50
        while time.time() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError(f"隔离实例提前退出 code={self.proc.returncode}")
            self.hwnd = self._find_hwnd(self.proc.pid)
            if self.hwnd:
                rect = self.get_rect()
                if rect[0] < -1000 and rect[1] < -1000:
                    try:
                        ws = self.get_page_ws(timeout_s=5)
                        return
                    except Exception:
                        pass
            time.sleep(0.3)
        self.finish()
        raise RuntimeError("等待离屏窗口与 CDP 就绪超时")

    def _assign_job(self, pid: int):
        kernel32.CreateJobObjectW.argtypes = [ctypes.c_void_p, wintypes.LPCWSTR]
        kernel32.CreateJobObjectW.restype = wintypes.HANDLE
        kernel32.SetInformationJobObject.argtypes = [wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD]
        kernel32.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
        kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
        kernel32.OpenProcess.restype = wintypes.HANDLE

        class JOBOBJECT_BASIC_LIMIT_INFORMATION(ctypes.Structure):
            _fields_ = [
                ("PerProcessUserTimeLimit", ctypes.c_longlong), ("PerJobUserTimeLimit", ctypes.c_longlong),
                ("LimitFlags", wintypes.DWORD), ("MinimumWorkingSetSize", ctypes.c_size_t),
                ("MaximumWorkingSetSize", ctypes.c_size_t), ("ActiveProcessLimit", wintypes.DWORD),
                ("Affinity", ctypes.c_size_t), ("PriorityClass", wintypes.DWORD), ("SchedulingClass", wintypes.DWORD),
            ]

        class IO_COUNTERS(ctypes.Structure):
            _fields_ = [(n, ctypes.c_ulonglong) for n in (
                "ReadOperationCount", "WriteOperationCount", "OtherOperationCount",
                "ReadTransferCount", "WriteTransferCount", "OtherTransferCount")]

        class JOBOBJECT_EXTENDED_LIMIT_INFORMATION(ctypes.Structure):
            _fields_ = [("BasicLimitInformation", JOBOBJECT_BASIC_LIMIT_INFORMATION), ("IoInfo", IO_COUNTERS),
                        ("ProcessMemoryLimit", ctypes.c_size_t), ("JobMemoryLimit", ctypes.c_size_t),
                        ("PeakProcessMemoryUsed", ctypes.c_size_t), ("PeakJobMemoryUsed", ctypes.c_size_t)]

        job = kernel32.CreateJobObjectW(None, None)
        info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION()
        info.BasicLimitInformation.LimitFlags = 0x2000  # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        kernel32.SetInformationJobObject(job, 9, ctypes.byref(info), ctypes.sizeof(info))
        h_proc = kernel32.OpenProcess(0x1F0FFF, False, pid)
        kernel32.AssignProcessToJobObject(job, h_proc)
        kernel32.CloseHandle(h_proc)
        return job

    @staticmethod
    def _find_hwnd(pid: int):
        found = []
        cb_type = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)

        def cb(hwnd, lparam):
            p = wintypes.DWORD(0)
            user32.GetWindowThreadProcessId(hwnd, ctypes.byref(p))
            if p.value == pid and user32.IsWindowVisible(hwnd):
                buf = ctypes.create_unicode_buffer(128)
                user32.GetWindowTextW(hwnd, buf, 128)
                if "联齐消防工作台" in buf.value:
                    found.append(hwnd)
            return True

        user32.EnumWindows(cb_type(cb), 0)
        return found[0] if found else None

    def get_rect(self):
        rc = wintypes.RECT()
        user32.GetWindowRect(self.hwnd, ctypes.byref(rc))
        return (rc.left, rc.top, rc.right, rc.bottom)

    def assert_offscreen(self):
        r = self.get_rect()
        if r[0] > -1000 or r[1] > -1000:
            user32.SetWindowPos(self.hwnd, None, -6000, -6000, r[2] - r[0], r[3] - r[1], 0x0010 | 0x0040)
            r = self.get_rect()
            assert r[0] < -1000 and r[1] < -1000, f"窗口未保持在屏外: {r}"

    def get_page_ws(self, timeout_s: int = 30) -> str:
        self._cdp_ws_cache = getattr(self, "_cdp_ws_cache", None)
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        t0 = time.time()
        while time.time() - t0 < timeout_s:
            try:
                with opener.open(f"http://127.0.0.1:{self.cdp_port}/json/list", timeout=2) as r:
                    targets = json.loads(r.read().decode("utf-8"))
                for t in targets:
                    if t.get("type") == "page" and ("itm.localhost" in str(t.get("url")) or "itm://" in str(t.get("url"))):
                        self._cdp_ws_cache = t["webSocketDebuggerUrl"]
                        return self._cdp_ws_cache
            except Exception:
                pass
            time.sleep(0.3)
        raise RuntimeError("未找到 CDP 页面目标")

    def cdp(self, cmds: list[dict]):
        self.assert_offscreen()
        ws = self._cdp_ws_cache or self.get_page_ws()
        self.cdp_seq += 1
        tag = f"cdp_{self.cdp_seq}"
        cmd_file = self.run_root / f"{tag}_cmds.json"
        out_file = self.run_root / f"{tag}_out.json"
        cmd_file.write_text(json.dumps(cmds, ensure_ascii=False, indent=2), encoding="utf-8")
        runner = self.run_root / "cdp_runner.mjs"
        if not runner.exists():
            runner.write_text(CDP_RUNNER_JS, encoding="utf-8")
        subprocess.run(["node", str(runner), ws, str(cmd_file), str(out_file)], check=True, timeout=180)
        return json.loads(out_file.read_text(encoding="utf-8"))

    def eval_js(self, expr: str, await_promise: bool = True):
        out = self.cdp([{"id": "e", "method": "Runtime.evaluate", "params": {
            "expression": expr, "awaitPromise": await_promise, "returnByValue": True,
        }}])["results"][0]["result"]
        if "exceptionDetails" in out:
            raise RuntimeError("页内脚本异常: " + json.dumps(out["exceptionDetails"], ensure_ascii=False)[:500])
        return out.get("result", {}).get("value")

    def real_drop(self, selector_js: str, file_paths: list, wait_cond_js: str, timeout_ms: int = 30000) -> dict:
        xy = self.eval_js(f"""(() => {{
          const el = {selector_js};
          if (!el) return null;
          const r = el.getBoundingClientRect();
          return {{ x: r.left + Math.min(r.width / 2, 120), y: r.top + Math.min(r.height / 2, 30) }};
        }})()""")
        assert xy, f"找不到落点元素: {selector_js}"
        d = {"items": [], "files": [str(Path(p).resolve()) for p in file_paths], "dragOperationsMask": 1}
        x, y = float(xy["x"]), float(xy["y"])
        self.cdp([
            {"method": "Input.dispatchDragEvent", "params": {"type": "dragEnter", "x": x, "y": y, "data": d}, "sleepAfterMs": 60},
            {"method": "Input.dispatchDragEvent", "params": {"type": "dragOver", "x": x, "y": y, "data": d}, "sleepAfterMs": 60},
            {"method": "Input.dispatchDragEvent", "params": {"type": "drop", "x": x, "y": y, "data": d}, "sleepAfterMs": 250},
        ])
        return self.eval_js(f"""(async () => {{
          const deadline = Date.now() + {timeout_ms};
          while (Date.now() < deadline) {{
            if ({wait_cond_js}) {{
              await new Promise(res => setTimeout(res, 500));
              return {{ ok: true, toasts: window.__toastLog.slice(), prevented: window.__lastDropPrevented === true }};
            }}
            await new Promise(res => setTimeout(res, 200));
          }}
          return {{ ok: false, toasts: window.__toastLog.slice(), prevented: window.__lastDropPrevented === true }};
        }})()""")

    def finish(self):
        try:
            self.js_file.write_text("window.__probeResult = { done: true, ts: Date.now() };", encoding="utf-8")
            t0 = time.time()
            while time.time() - t0 < 6 and self.proc.poll() is None:
                time.sleep(0.2)
        except Exception:
            pass
        if self.proc.poll() is None:
            subprocess.run(["taskkill", "/PID", str(self.proc.pid), "/T", "/F"], capture_output=True)
        try:
            if getattr(self, "_job", None):
                kernel32.CloseHandle(self._job)
        except Exception:
            pass


def count_media(data_dir: Path):
    root = data_dir / "photos"
    imgs = vids_daily = vids_outside = 0
    if root.exists():
        for f in root.rglob("*"):
            if not f.is_file() or ".thumbs" in f.parts or f.name.startswith("."):
                continue
            s = f.suffix.lower()
            if s in (".jpg", ".jpeg", ".png", ".bmp"):
                imgs += 1
            elif s in (".mp4", ".mov"):
                if any(p.startswith("daily-") for p in f.parts):
                    vids_daily += 1
                else:
                    vids_outside += 1
    return {"imgs": imgs, "vids_daily": vids_daily, "vids_outside": vids_outside}


def main() -> int:
    exe = ROOT / "target" / "debug" / "itm-workben.exe"
    if not exe.is_file():
        print("FAIL: 找不到 target/debug/itm-workben.exe，请先 cargo build -p itm-webui", file=sys.stderr)
        return 2

    results = []

    def check(name: str, ok: bool, detail=""):
        results.append({"name": name, "ok": bool(ok)})
        print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" :: {json.dumps(detail, ensure_ascii=False)[:600]}" if detail else ""), flush=True)

    work = ROOT / "target" / "test-tmp" / f"real-drag-media-{os.getpid()}"
    work.mkdir(parents=True, exist_ok=True)

    def jpg(name: str, rgb):
        p = work / name
        Image.new("RGB", (480, 640), rgb).save(p, "JPEG", quality=90)
        return p

    def vid(name: str, seed: int):
        p = work / name
        b = bytearray(((i * 29 + seed) % 251) for i in range(2_800_000))
        b[4:8] = b"ftyp"; b[8:12] = b"isom"
        p.write_bytes(bytes(b))
        return p, hashlib.sha256(bytes(b)).hexdigest()

    app = IsolatedOffscreenApp(find_free_port(), exe)
    try:
        boot = app.eval_js(r"""
(async () => {
  const pName = '真实拖拽测试校区';
  const c = await window.api('/api/project/create', { name: pName });
  if (!c.ok) throw new Error('建项目失败 ' + JSON.stringify(c));
  await window.api('/api/building/save', { project: pName, name: '1号楼', systems: ['消火栓系统'] });
  await window.api('/api/tenant/base/save', { project: pName, data: { '承租单位': ['食堂甲'] } });
  await reloadProjects();
  S.project = pName; S.month = '2026-12'; S.dailyDate = '2026-12-31'; S.tenantMonth = '2026-12';
  saveState();
  await go('daily');
  for (let i = 0; i < 60; i++) {
    if (document.getElementById('dhUploadCard') && typeof D !== 'undefined' && D && D.loaded) break;
    await new Promise(r => setTimeout(r, 100));
  }
  window.__toastLog = [];
  const origToast = window.toast;
  window.toast = function(text, isErr, opts) {
    window.__toastLog.push({ t: String(text), err: !!isErr });
    return origToast.apply(this, arguments);
  };
  window.addEventListener('drop', (e) => { window.__lastDropPrevented = e.defaultPrevented; }, false);
  return { norm: typeof window.normalizeBinaryBody === 'function' };
})()
""")
        check("离屏环境启动、窗口在屏外、File->Blob 归一函数已挂载", app.get_rect()[0] < -1000 and boot.get("norm"), app.get_rect())

        # 1. 每日页混合拖 2 图 + 1 mp4（原用户 bug 场景）
        fa, fb = jpg("照片甲.jpg", (190, 40, 40)), jpg("照片乙.jpg", (40, 80, 190))
        v1, hv1 = vid("录像一.mp4", 3)
        b0 = count_media(app.data_dir)
        res1 = app.real_drop("document.getElementById('dhUploadCard').querySelector('.card-title')", [fa, v1, fb],
                            "window.__toastLog.some(x => x.t.includes('已加入') || x.t.includes('本次未新增'))")
        time.sleep(1.0)
        a1 = count_media(app.data_dir)
        sha_match = any(hashlib.sha256(f.read_bytes()).hexdigest() == hv1 for f in (app.data_dir / "photos").rglob("*.mp4"))
        check("每日页混合拖入 2 图+1 视频：2 照片+1 视频入库、0 失败、视频 SHA-256 一致",
              res1["ok"] and res1["prevented"] and a1["imgs"] - b0["imgs"] == 2 and a1["vids_daily"] - b0["vids_daily"] == 1
              and sha_match and not any("未成功" in t["t"] or "缺少批次号" in t["t"] for t in res1["toasts"]),
              res1["toasts"][-1:] if res1["toasts"] else "no toast")

        # 2. 每日页纯图片拖拽
        fc = jpg("照片丙.jpg", (40, 170, 90))
        app.eval_js("window.__toastLog = []", False)
        b0 = count_media(app.data_dir)
        res2 = app.real_drop("document.getElementById('dhUploadCard').querySelector('.card-title')", [fc],
                            "window.__toastLog.some(x => x.t.includes('已加入') || x.t.includes('本次未新增'))")
        time.sleep(0.6)
        a2 = count_media(app.data_dir)
        check("每日页纯照片拖入：1 张入库、0 失败",
              a2["imgs"] - b0["imgs"] == 1 and not any("未成功" in t["t"] for t in res2["toasts"]), res2["toasts"][-1:])

        # 3. 实测编辑页混拖：收照片拒视频、草稿不丢
        app.eval_js(r"""
(async () => {
  await go('fire'); S.month = '2026-12';
  S.editing = { building: '1号楼', draft: null, isNew: true };
  await render();
  for (let i = 0; i < 50; i++) { if (document.getElementById('firePhotoDrop')) break; await new Promise(r => setTimeout(r, 100)); }
  const di = document.getElementById('dateInput');
  if (di) { di.value = '2026-12-28'; di.dispatchEvent(new Event('input', { bubbles: true })); }
  window.__toastLog = [];
  return true;
})()
""")
        b0 = count_media(app.data_dir)
        res3 = app.real_drop("document.getElementById('firePhotoDrop')", [fa, v1],
                            "window.__toastLog.some(x => x.t.includes('已加入') || x.t.includes('本次未新增'))")
        time.sleep(0.6)
        a3 = count_media(app.data_dir)
        d3 = app.eval_js("(document.getElementById('dateInput')||{}).value || ''", False)
        check("实测编辑页混拖图+视频：照片入库、视频拒收引导每日、非 daily 目录 0 视频、日期草稿不丢",
              a3["imgs"] - b0["imgs"] == 1 and a3["vids_outside"] == 0 and d3 == "2026-12-28"
              and any("每日消防巡检" in t["t"] and "视频" in t["t"] for t in res3["toasts"]),
              {"added": a3["imgs"] - b0["imgs"], "date": d3})

        # 4. 承租弹窗混拖：收照片拒视频、建议草稿不丢
        app.eval_js(r"""
(async () => {
  S.editing = null; S.tenantMonth = '2026-12';
  await go('tenant');
  for (let i = 0; i < 50; i++) { if (document.querySelector('[data-edittenant]')) break; await new Promise(r => setTimeout(r, 100)); }
  (document.querySelector('[data-edittenant]')).click();
  for (let i = 0; i < 40; i++) { if (document.getElementById('teDrop')) break; await new Promise(r => setTimeout(r, 100)); }
  const adv = document.getElementById('teAdvice');
  if (adv) { adv.value = '建议草稿不丢'; adv.dispatchEvent(new Event('input', { bubbles: true })); }
  window.__toastLog = [];
  return true;
})()
""")
        b0 = count_media(app.data_dir)
        res4 = app.real_drop("document.getElementById('teDrop')", [fb],
                            "window.__toastLog.some(x => x.t.includes('已加入') || x.t.includes('本次未新增'))")
        time.sleep(0.6)
        a4 = count_media(app.data_dir)
        adv4 = app.eval_js("(document.getElementById('teAdvice')||{}).value || ''", False)
        check("承租弹窗拖入照片：照片入库、未保存建议草稿不丢",
              a4["imgs"] - b0["imgs"] == 1 and adv4 == "建议草稿不丢" and not any("缺少批次号" in t["t"] for t in res4["toasts"]),
              {"added": a4["imgs"] - b0["imgs"], "adv": adv4})

        # 5. 备份 zip 拖拽恢复闭环
        ob = app.eval_js(f"""
(async () => {{
  closeModal();
  const bDir = {json.dumps(str(app.app_dir / "backups"))};
  const bk = await window.api('/api/backup/save-to', {{ dir: bDir, name: 'before_marker.zip' }});
  if (!bk.ok) return {{ err: JSON.stringify(bk) }};
  await window.api('/api/ledger/save', {{ project: S.project, record: {{ '发现日期': '2026-12-31', '楼宇名称': '1号楼', '问题描述': '恢复后应消失的临时记录', '销号日期': '', '维修人员': '', '备注': '' }} }});
  await go('data');
  for (let i = 0; i < 50; i++) {{ if (document.getElementById('dataRestoreDrop')) break; await new Promise(r => setTimeout(r, 100)); }}
  window.__toastLog = [];
  window.__cfTimer = setInterval(() => {{
    const b = Array.from(document.querySelectorAll('.confirm-mask button')).find(x => x.textContent.trim() === '恢复');
    if (b) b.click();
  }}, 150);
  return {{ zip: {json.dumps(str(app.app_dir / "backups" / "before_marker.zip"))} }};
}})()
""")
        res5 = app.real_drop("document.getElementById('dataRestoreDrop')", [ob["zip"]],
                            "window.__toastLog.some(x => x.t.includes('备份已恢复') || x.t.includes('恢复失败') || x.t.includes('恢复备份未完成'))",
                            timeout_ms=60000)
        sc5 = app.eval_js(r"""
(async () => {
  if (window.__cfTimer) clearInterval(window.__cfTimer);
  await new Promise(r => setTimeout(r, 1500));
  const l = await window.api('/api/ledger', {});
  const rows = (l.data && l.data['记录']) || [];
  return { marker: rows.filter(x => (x['问题描述'] || '').includes('恢复后应消失')).length, toasts: window.__toastLog.slice() };
})()
""")
        check("备份 zip 拖拽上传恢复闭环：真实字节送达、恢复成功、备份后临时记录已还原",
              any("备份已恢复" in t["t"] for t in sc5["toasts"]) and sc5["marker"] == 0
              and not any("备份文件为空" in t["t"] for t in (res5["toasts"] + sc5["toasts"])),
              sc5["toasts"][-2:])

    finally:
        app.finish()

    passed = sum(1 for r in results if r["ok"])
    print(f"\nRESULT: {passed}/{len(results)} passed")
    return 0 if passed == len(results) else 1


if __name__ == "__main__":
    sys.exit(main())
