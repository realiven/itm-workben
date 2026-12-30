#!/usr/bin/env python3
"""把已签名的 ITM 发布产物同步到 Gitee 发行版（可选国内镜像源），并自动回收旧版本二进制附件防止撑爆 1GB 配额。

设计要点（与 docs/design/在线更新多通道加速方案.md 一致）：
- 纯标准库、直连 Gitee（忽略环境变量代理，避免残留代理把国内请求导到死端口）。
- 令牌只从环境变量 GITEE_TOKEN 读取（或用 --token-file 指定的本地离线文件读取），绝不写日志、绝不放 URL query。
- 上传完成后做「不带令牌的匿名公网下载」并核对 manifest 与 zip 字节/SHA-256，确认用户真能下到再算成功。
- 配额保护：Gitee 免费仓附件总量上限 1GB（单文件 100MB）。默认保留最新 --keep 个 Release 的自定义附件（默认 10 个），
  更早的 Release 只通过 GET/DELETE attach_files 删除二进制附件，保留 Release 页面与 Git tag 不动。
  若上传时遇到配额超限（HTTP 400 附件配额），先回收更老附件再重试失败文件一次。
- 本脚本绝不执行任何 git 命令，不改动本地代码仓库，不触碰 GitHub Release。

用法示例：
  set GITEE_TOKEN=你的私人令牌（需要 projects 权限）
  python scripts/sync_gitee_release.py --repo <owner>/<repo> --version 1.0.27 ^
      --pkg-dir build/release/updates/itm-update-1.0.27 ^
      --zip build/release/itm-workben-portable-1.0.27.zip --keep 10

仅查看计划不上传（--dry-run 可不填令牌）：
  python scripts/sync_gitee_release.py --repo <owner>/<repo> --version 1.0.27 ^
      --pkg-dir build/release/updates/itm-update-1.0.27 ^
      --zip build/release/itm-workben-portable-1.0.27.zip --dry-run
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from pathlib import Path

# Windows 控制台/管道默认编码常为 GBK：统一按 UTF-8 输出，避免特殊符号导致 UnicodeEncodeError 中断同步。
for _stream in (sys.stdout, sys.stderr):
    if hasattr(_stream, "reconfigure"):
        _stream.reconfigure(encoding="utf-8", errors="replace")

API_ROOT = "https://gitee.com/api/v5"
UA = "itm-workben-gitee-release/1.0"
# Gitee API 一律直连（忽略环境变量代理，防止代理没开时 Gitee 请求也被导到死端口）。
OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))


class GiteeError(RuntimeError):
    def __init__(self, status: int, message: str, path: str):
        super().__init__(f"Gitee API HTTP {status}（{path}）：{message}")
        self.status = status
        self.message = message
        self.path = path


def http_json(method: str, path: str, token: str | None = None, fields: dict | None = None, timeout: int = 30):
    url = f"{API_ROOT}{path}"
    body = None
    headers = {"User-Agent": UA}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if fields is not None:
        body = urllib.parse.urlencode(fields).encode("utf-8")
        headers["Content-Type"] = "application/x-www-form-urlencoded"
    req = urllib.request.Request(url, data=body, headers=headers, method=method)
    try:
        with OPENER.open(req, timeout=timeout) as resp:
            raw = resp.read()
            if not raw:
                return None
            return json.loads(raw.decode("utf-8"))
    except urllib.error.HTTPError as e:
        raw = e.read(8192)
        msg = raw.decode("utf-8", errors="replace")[:300]
        try:
            j = json.loads(raw.decode("utf-8"))
            if isinstance(j, dict) and j.get("message"):
                msg = str(j["message"])[:300]
        except Exception:
            pass
        raise GiteeError(e.code, msg, path) from None
    except urllib.error.URLError as e:
        raise RuntimeError(f"无法连接 Gitee（{e.reason}），请检查本机网络") from None


def upload_multipart(path: str, token: str, file_path: Path, timeout: int = 600) -> dict:
    """上传附件：POST /releases/{id}/attach_files，multipart 字段 access_token + file（令牌只在请求体，不进 URL）。"""
    boundary = f"----itmgitee{uuid.uuid4().hex}"
    file_name = file_path.name.encode("utf-8")
    # 文件名里的非 ASCII 用 RFC5987 兼容回退：Gitee 支持 UTF-8 filename，直接用原始 UTF-8 字节
    head = (
        f"--{boundary}\r\n"
        f'Content-Disposition: form-data; name="access_token"\r\n\r\n'
        f"{token}\r\n"
        f"--{boundary}\r\n"
        f'Content-Disposition: form-data; name="file"; filename="'
    ).encode("ascii")
    name_bytes = file_name + b'"\r\nContent-Type: application/octet-stream\r\n\r\n'
    tail = f"\r\n--{boundary}--\r\n".encode("ascii")

    # 单文件最大 100MB 由 Gitee 限制；这里先读入内存拼 multipart（更新 zip 约 7MB、exe 约 15MB，体积很小且有界）。
    content = file_path.read_bytes()
    payload = head + name_bytes + content + tail

    # 注意：urllib 抛错时 URL 只含 release_id 不含令牌；multipart body 绝不写入异常文本。
    url = f"{API_ROOT}{path}"
    req = urllib.request.Request(
        url,
        data=payload,
        headers={
            "User-Agent": UA,
            "Authorization": f"Bearer {token}",
            "Content-Type": f"multipart/form-data; boundary={boundary}",
            "Content-Length": str(len(payload)),
        },
        method="POST",
    )
    try:
        with OPENER.open(req, timeout=timeout) as resp:
            return json.loads(resp.read().decode("utf-8") or "{}")
    except urllib.error.HTTPError as e:
        raw = e.read(8192)
        msg = raw.decode("utf-8", errors="replace")[:300]
        try:
            j = json.loads(raw.decode("utf-8"))
            if isinstance(j, dict) and j.get("message"):
                msg = str(j["message"])[:300]
        except Exception:
            pass
        raise GiteeError(e.code, msg, path) from None


def _stream_download_once(url: str, dest: Path, stall_secs: int = 30, total_secs: int = 240) -> tuple[int, str]:
    """单次流式下载到本地临时文件：边读边算 SHA-256 不整包驻留内存；单段 stall_secs 无新字节判停滞，总长受 total_secs 限制。"""
    req = urllib.request.Request(url, headers={"User-Agent": UA}, method="GET")
    hasher = hashlib.sha256()
    total = 0
    started = time.monotonic()
    max_bytes = 256 * 1024 * 1024
    with OPENER.open(req, timeout=stall_secs) as resp:
        if resp.status != 200:
            raise RuntimeError(f"匿名下载返回 HTTP {resp.status}")
        with open(dest, "wb") as out:
            while True:
                if time.monotonic() - started > total_secs:
                    raise TimeoutError(f"匿名下载超过总时限 {total_secs}s（已收 {total} B）")
                chunk = resp.read(256 * 1024)
                if not chunk:
                    break
                total += len(chunk)
                if total > max_bytes:
                    raise RuntimeError(f"匿名下载文件超过 256MB 安全上限：{url}")
                hasher.update(chunk)
                out.write(chunk)
            out.flush()
            os.fsync(out.fileno())
    return total, hasher.hexdigest()


def anon_download_verify(url: str, expected_sha: str, retries: int = 3, total_secs: int = 240) -> tuple[int, str]:
    """不带令牌的公网匿名下载核验：流式落盘算哈希，失败自动重试（默认共 3 次），不整包读入内存。"""
    work_dir = Path(__file__).resolve().parent.parent / "target" / ".gitee-verify"
    work_dir.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix="anon-", suffix=".part", dir=str(work_dir))
    os.close(fd)
    tmp = Path(tmp_name)
    last_err: Exception | None = None
    try:
        for attempt in range(1, retries + 1):
            try:
                tmp.unlink(missing_ok=True)
                total, sha = _stream_download_once(url, tmp, stall_secs=30, total_secs=total_secs)
                if sha != expected_sha:
                    raise RuntimeError(f"内容哈希不一致（本地 {expected_sha[:16]}… vs 线上 {sha[:16]}…）")
                return total, sha
            except Exception as e:  # noqa: BLE001 - 统一给原因并有限重试
                last_err = e
                print(f"  [重试] 匿名下载核验第 {attempt}/{retries} 次未过：{type(e).__name__}: {e}", flush=True)
                if attempt < retries:
                    time.sleep(1.5 * attempt)
        raise RuntimeError(f"匿名公网下载核验连续 {retries} 次失败：{url}；最后错误：{last_err}")
    finally:
        tmp.unlink(missing_ok=True)


def sha256_bytes(b: bytes) -> str:
    return hashlib.sha256(b).hexdigest()


def is_quota_error(err: Exception) -> bool:
    s = str(err)
    return ("配额" in s and "附件" in s) or ("文件大小已超出" in s) or ("100M" in s and "限制" in s)


def list_attachments(repo: str, release_id: int, token: str) -> list[dict]:
    out = http_json("GET", f"/repos/{repo}/releases/{release_id}/attach_files?per_page=100", token)
    return out if isinstance(out, list) else []


def list_releases(repo: str, token: str) -> list[dict]:
    all_items: list[dict] = []
    for page in range(1, 11):
        out = http_json("GET", f"/repos/{repo}/releases?per_page=100&page={page}", token)
        items = out if isinstance(out, list) else []
        all_items.extend(items)
        if len(items) < 100:
            break
    # 按创建时间倒序（最新在前），其次按 id 倒序保证确定性。
    all_items.sort(key=lambda r: (str(r.get("created_at") or ""), int(r.get("id") or 0)), reverse=True)
    return all_items


def prune_old_attachments(
    repo: str,
    token: str,
    keep: int,
    protect_release_id: int,
    dry_run: bool = False,
    extra_aggressive: bool = False,
) -> int:
    """只删自定义二进制附件（attach_files），绝不删 Release 页面、绝不删 Git tag。返回删除的附件数。"""
    if keep <= 0:
        return 0
    releases = [r for r in list_releases(repo, token) if not r.get("prerelease")]
    removed = 0
    # keep 语义：保留最新 keep 个非预览 Release 的附件；extra_aggressive 时（配额报错救急）只额外保住当前新 Release。
    protected_ids = {protect_release_id}
    if not extra_aggressive:
        for r in releases[:keep]:
            protected_ids.add(int(r["id"]))
    for r in releases:
        rid = int(r["id"])
        if rid in protected_ids:
            continue
        attachments = list_attachments(repo, rid, token)
        for a in attachments:
            aid = int(a["id"])
            name = a.get("name") or f"attachment-{aid}"
            if dry_run:
                print(f"  [dry-run] 将删除老版本附件：release #{rid} 的 {name}")
                removed += 1
                continue
            try:
                http_json(
                    "DELETE",
                    f"/repos/{repo}/releases/{rid}/attach_files/{aid}",
                    token,
                    timeout=30,
                )
                print(f"  已回收老附件以释放配额：{r.get('tag_name', rid)} / {name}")
                removed += 1
            except GiteeError as e:
                # 404 说明已被删或并发清理过，忽略；其余错误如实提示但不中断新版本已上传的成果。
                if e.status != 404:
                    print(f"  [警告] 删除旧附件 {name} 失败（可稍后重跑清理）：{e}", file=sys.stderr)
    return removed


def find_or_create_release(
    repo: str,
    tag: str,
    version: str,
    body_text: str,
    target_branch: str,
    token: str,
    dry_run: bool,
) -> tuple[int, bool]:
    """返回 (release_id, is_new)。dry_run 且尚不存在时返回 (-1, False)。"""
    try:
        rel = http_json("GET", f"/repos/{repo}/releases/tags/{urllib.parse.quote(tag)}", token)
        if rel and rel.get("id"):
            return int(rel["id"]), False
    except GiteeError as e:
        if e.status != 404:
            raise
    if dry_run:
        return -1, True
    payload = {
        "tag_name": tag,
        "name": f"itm-workben v{version}",
        "body": body_text or f"联齐消防工作台 v{version}",
        "target_commitish": target_branch,
    }
    try:
        rel = http_json("POST", f"/repos/{repo}/releases", token, fields=payload, timeout=60)
    except GiteeError as e:
        # 并发或远端已有同名 tag Release 时，幂等重查一次
        if e.status in (400, 422):
            try:
                rel = http_json("GET", f"/repos/{repo}/releases/tags/{urllib.parse.quote(tag)}", token)
            except GiteeError:
                raise e from None
            if rel and rel.get("id"):
                return int(rel["id"]), False
        raise
    if not rel or not rel.get("id"):
        raise RuntimeError(f"Gitee 创建发行版未返回有效 id：{rel}")
    return int(rel["id"]), True


def main() -> int:
    ap = argparse.ArgumentParser(description="同步 ITM 已签名更新产物到 Gitee 发行版")
    ap.add_argument("--repo", required=True, help="Gitee 仓库 owner/name，例如 realiven/itm-workben")
    ap.add_argument("--version", required=True, help="版本号（不带 v），例如 1.0.27")
    ap.add_argument("--pkg-dir", required=True, help="本地签名更新包目录（含 manifest.txt / manifest.sig）")
    ap.add_argument("--zip", required=True, help="便携 zip 文件路径（itm-workben-portable-<ver>.zip）")
    ap.add_argument("--tag", default="", help="Gitee tag 名（默认 v<version>）")
    ap.add_argument("--notes", default="", help="可选的发行说明文本文件路径（UTF-8）")
    ap.add_argument("--token-file", default="", help="可选：从指定本地文件读取 Gitee 私人令牌（默认读环境变量 GITEE_TOKEN）")
    ap.add_argument("--keep", type=int, default=10, help="保留最新多少个 Gitee 发行版携带二进制附件（默认 10，0 表示不清理）")
    ap.add_argument("--include-loose", action="store_true", help="除 zip 与 manifest 外，额外上传清单内散文件（便于老更新器兜底）")
    ap.add_argument("--dry-run", action="store_true", help="只打印将执行的计划与本地文件校验，不联网上传/不删任何附件")
    args = ap.parse_args()

    if "/" not in args.repo or args.repo.count("/") != 1 or ".." in args.repo:
        print("错误：--repo 必须是 owner/name 格式", file=sys.stderr)
        return 2
    if not args.version or not all(c.isalnum() or c in ".-_" for c in args.version):
        print("错误：--version 版本号格式非法", file=sys.stderr)
        return 2

    pkg_dir = Path(args.pkg_dir).resolve()
    zip_path = Path(args.zip).resolve()
    manifest_path = pkg_dir / "manifest.txt"
    sig_path = pkg_dir / "manifest.sig"
    for p in (manifest_path, sig_path, zip_path):
        if not p.is_file():
            print(f"错误：找不到文件 {p}", file=sys.stderr)
            return 2
    if not zip_path.name.endswith(f"{args.version}.zip"):
        print(f"警告：zip 文件名 {zip_path.name} 与版本 {args.version} 不常规，请确认传的是便携 zip", file=sys.stderr)
    # 确认 manifest 版本与传入版本一致（红线 11）
    manifest_text = manifest_path.read_text(encoding="utf-8")
    if f"\nversion {args.version}\n" not in "\n" + manifest_text:
        print(f"错误：manifest.txt 里的 version 与 --version {args.version} 不一致", file=sys.stderr)
        return 2

    token = ""
    if args.token_file:
        token = Path(args.token_file).read_text(encoding="utf-8-sig").strip()
    elif os.environ.get("GITEE_TOKEN"):
        token = os.environ["GITEE_TOKEN"].strip()
    if not token and not args.dry_run:
        print(
            "错误：缺少 GITEE_TOKEN 环境变量（私人令牌在 https://gitee.com/profile/personal_access_tokens 创建，勾选 projects 权限；令牌不入命令行参数防泄漏）",
            file=sys.stderr,
        )
        return 2

    tag = args.tag.strip() or f"v{args.version}"
    loose_files: list[Path] = []
    if args.include_loose:
        # manifest 中 file 行的路径即需要额外上传的散文件
        for line in manifest_text.splitlines():
            if line.startswith("file "):
                rel = line.split(" ", 3)[-1].strip().replace("/", "\\")
                p = (pkg_dir / rel).resolve()
                if p.is_file() and p != zip_path and p not in loose_files:
                    loose_files.append(p)
    # 先数据后指针：先传 zip 与全部散文件，再传 manifest.sig，最后传 manifest.txt 作为生效开关。
    # 避免发版窗口内客户端拉到「新版清单 + 旧签名」或「新清单已上线但 zip 仍 404」的半成品状态。
    upload_files = [zip_path] + loose_files + [sig_path, manifest_path]

    print(f"目标 Gitee 仓库：{args.repo}，tag：{tag}，版本：v{args.version}，keep={args.keep}")
    for f in upload_files:
        print(f"  准备上传：{f.name}（{f.stat().st_size:,} B，SHA-256 {sha256_bytes(f.read_bytes())[:16]}…）")

    if args.dry_run:
        print("[dry-run] 仅计划展示结束，未执行任何网络写入。")
        return 0

    # 1) 检查仓库存在且公开（私有仓外部电脑无法匿名下载更新包！）
    repo_info = http_json("GET", f"/repos/{args.repo}", token)
    if not isinstance(repo_info, dict) or not repo_info.get("full_name"):
        print(f"错误：找不到 Gitee 仓库 {args.repo}", file=sys.stderr)
        return 1
    if repo_info.get("private") is True:
        print(
            "错误：该 Gitee 仓库当前是【私有】！外部电脑匿名下载更新包会失败。\n"
            "请先在 Gitee 网页「管理 → 仓库设置」把仓库转为【公开】（需绑定手机号并通过实名/开源审核）后再运行。",
            file=sys.stderr,
        )
        return 3
    default_branch = str(repo_info.get("default_branch") or "master")

    # 2) 配额预防性回收（在新版本占位前先看是否太满；保护本次新 release 稍后另保）
    print("检查旧版本附件配额占用…")
    prune_old_attachments(args.repo, token, args.keep, protect_release_id=-1, dry_run=False)

    # 3) 幂等查找或创建 Release
    release_id, is_new = find_or_create_release(
        args.repo,
        tag,
        args.version,
        Path(args.notes).read_text(encoding="utf-8") if args.notes else "",
        default_branch,
        token,
        dry_run=False,
    )
    print(f"{'已创建' if is_new else '复用已有'} Gitee 发行版：id={release_id}（{tag}）")

    # 4) 逐个上传：先传新附件成功，再只删「上传前快照到的旧附件 id」——上传失败绝不先删唯一旧副本。
    for f in upload_files:
        local_bytes = f.read_bytes()
        local_sha = sha256_bytes(local_bytes)
        existing = list_attachments(args.repo, release_id, token)
        old_ids = [
            int(a["id"]) for a in existing
            if a.get("name") == f.name and a.get("id") is not None
        ]
        attempt = 0
        while True:
            attempt += 1
            try:
                print(f"正在上传到 Gitee：{f.name}（第 {attempt} 次尝试）…", flush=True)
                upload_multipart(
                    f"/repos/{args.repo}/releases/{release_id}/attach_files",
                    token,
                    f,
                )
                break
            except GiteeError as e:
                if is_quota_error(e) and attempt <= 3:
                    print("遇到 Gitee 附件配额限制，自动回收更老版本二进制附件后重试…")
                    prune_old_attachments(
                        args.repo, token, args.keep, protect_release_id=release_id,
                        dry_run=False, extra_aggressive=True,
                    )
                    time.sleep(2)
                    continue
                st = e.status if isinstance(e.status, int) else 0
                if (st in (408, 429) or st >= 500) and attempt < 4:
                    time.sleep(2 * attempt)
                    continue
                raise
            except (urllib.error.URLError, TimeoutError, ConnectionError) as e:
                if attempt < 4:
                    print(f"上传网络波动（{type(e).__name__}），{2 * attempt} 秒后重试（第 {attempt + 1} 次）…", flush=True)
                    time.sleep(2 * attempt)
                    continue
                raise
        # 新附件已上传成功：只删本次上传前快照的旧 id（绝不在 old_ids 里含刚上传的新附件）。
        for old_id in old_ids:
            http_json(
                "DELETE",
                f"/repos/{args.repo}/releases/{release_id}/attach_files/{old_id}",
                token,
                timeout=60,
            )
        # 5) 匿名下载核验（此时同名旧附件已清，公开固定链接只对应刚传的新附件，证明公网可下到且字节一致）
        pub_url = (
            f"https://gitee.com/{args.repo}/releases/download/"
            f"{urllib.parse.quote(tag)}/{urllib.parse.quote(f.name)}"
        )
        dl_len, _ = anon_download_verify(pub_url, local_sha, retries=3, total_secs=240)
        print(f"  [OK] 匿名公网下载核验通过：{f.name}（{dl_len:,} B，SHA-256 一致）")

    # 6) 收尾配额整理（确保只保留最新 keep 个发行版的附件）
    if args.keep > 0:
        removed = prune_old_attachments(args.repo, token, args.keep, protect_release_id=release_id)
        if removed:
            print(f"已清理 {removed} 个超保留数量的历史附件（Release 页面与 Git tag 均保留未动）。")

    print(
        f"\nGitee 镜像同步完成："
        f"https://gitee.com/{args.repo}/releases/tag/{urllib.parse.quote(tag)}\n"
        f"客户端可用环境变量 ITM_GITEE_URL=https://gitee.com/{args.repo} 或配置 DEFAULT_GITEE_REPO_URL 启用该镜像。"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
