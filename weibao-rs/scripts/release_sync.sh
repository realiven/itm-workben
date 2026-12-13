#!/usr/bin/env bash
# 把开发工作区的发布内容同步到仓库根布局的发布镜像，然后提交/打 tag/推送。
#
# 为什么需要它：工作区是 dev/{weibao-rs,README.md,...}，仓库根是 {weibao-rs,README.md,...}。
# 直接给工作区加 remote push 会把 dev/、dist/、.runtime/ 推上去，CI 找不到
# weibao-rs/Cargo.toml 就会失败。这里只复制发布需要的文件，映射关系固定下来，
# 不再靠临时手工操作。
#
# 用法（Git Bash）：
#   bash dev/weibao-rs/scripts/release_sync.sh --check          # 只校验不推送
#   bash dev/weibao-rs/scripts/release_sync.sh --push v1.5.4    # 同步+提交+打 tag+推送
#
# 镜像默认放在工作区外：D:\Backup\Documents\agent-workspace\.release-mirror\itm-workben
set -euo pipefail

WS="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
MIRROR="${ITM_RELEASE_MIRROR:-$(cd "$WS/.." && pwd)/.release-mirror/itm-workben}"
REPO_URL="https://github.com/realiven/itm-workben.git"

# 本机 ~/.gitconfig 里配了 http.https://github.com.proxy=127.0.0.1:7877，
# 那个代理没开时 git 会直接失败。这里显式清空该项，直连 GitHub。
# 同时固定提交身份：镜像目录在工作区外，不继承本工作区的 user.name/email。
GIT_ID=(-c user.name=realiven -c user.email=349211804+realiven@users.noreply.github.com)
# 默认直连。若本机 github.com 域名解析被污染、但官方 IP 可通，可先起一个本地
# CONNECT 隧道，再设置 ITM_GITHUB_PROXY=http://127.0.0.1:端口 走隧道推送。
if [ -n "${ITM_GITHUB_PROXY:-}" ]; then
  GIT_NET=(
    -c "http.proxy=$ITM_GITHUB_PROXY"
    -c "http.https://github.com.proxy=$ITM_GITHUB_PROXY"
  )
else
  GIT_NET=(-c 'http.https://github.com.proxy=')
fi
git_direct() {
  git "${GIT_NET[@]}" "${GIT_ID[@]}" "$@"
}

push=0
tag=""
for arg in "$@"; do
  case "$arg" in
    --check) push=0 ;;
    --push)
      push=1
      ;;
    v[0-9]*)
      tag="$arg"
      ;;
  esac
done

# ---------- 版本一致性 ----------
ver="$(grep -m1 '^version' "$WS/dev/weibao-rs/Cargo.toml" | sed -E 's/.*"([^"]+)".*/\1/')"
echo "Cargo.toml 版本：$ver"
if [ "$push" = 1 ]; then
  if [ -z "$tag" ]; then
    echo "错误：--push 必须带 tag，例如 --push v$ver" >&2
    exit 2
  fi
  if [ "$tag" != "v$ver" ]; then
    echo "错误：tag $tag 与 Cargo.toml 版本 $ver 不一致" >&2
    exit 2
  fi
  if ! grep -qE "^## ${tag#v}\b|^## v${tag#v}\b" "$WS/dev/CHANGELOG.md"; then
    echo "错误：dev/CHANGELOG.md 里没有 ${tag#v} 版本的段落" >&2
    exit 2
  fi
fi

# ---------- 准备镜像 ----------
if [ ! -d "$MIRROR/.git" ]; then
  echo "初始化发布镜像：$MIRROR"
  mkdir -p "$(dirname "$MIRROR")"
  # 优先用本地仓库克隆（快、不受网络抖动影响），再把 origin 指回 GitHub。
  if git clone --quiet --no-hardlinks "$WS" "$MIRROR"; then
    git_direct -C "$MIRROR" remote set-url origin "$REPO_URL"
    echo "已从本地仓库克隆镜像。"
  else
    echo "从本地克隆失败，改为从 GitHub 克隆。"
    git_direct clone --quiet "$REPO_URL" "$MIRROR"
  fi
fi
# 已存在时对齐远端；网络暂时不通就沿用镜像现有内容，只做本地比对。
echo "更新发布镜像：$MIRROR"
if git_direct -C "$MIRROR" fetch --quiet --tags origin 2>/dev/null; then
  git_direct -C "$MIRROR" checkout --quiet main
  git_direct -C "$MIRROR" reset --quiet --hard origin/main
else
  echo "警告：无法连 GitHub，跳过远端对齐（只做本地差异检查）。"
fi

# ---------- 复制发布内容（映射关系唯一来源）----------
sync_dir() {
  local src="$1" dst="$2"
  rm -rf "$MIRROR/$dst"
  mkdir -p "$MIRROR/$dst"
  cp -a "$src/." "$MIRROR/$dst/"
}

sync_dir "$WS/dev/weibao-rs/src" "weibao-rs/src"
sync_dir "$WS/dev/weibao-rs/assets" "weibao-rs/assets"
sync_dir "$WS/dev/weibao-rs/scripts" "weibao-rs/scripts"
for f in Cargo.toml Cargo.lock build.rs; do
  cp -a "$WS/dev/weibao-rs/$f" "$MIRROR/weibao-rs/$f"
done
for f in README.md USER-GUIDE.md CHANGELOG.md; do
  cp -a "$WS/dev/$f" "$MIRROR/$f"
done

echo "已同步到镜像，差异如下："
git_direct -C "$MIRROR" status --short || true

if [ "$push" != 1 ]; then
  echo "仅校验模式，未提交、未推送。"
  exit 0
fi

# 推送前先探一次连通性：本机到 github.com:443 时通时断，先确认再动镜像，
# 避免“提交了却推不上去”留下分叉。
if ! git_direct -C "$MIRROR" ls-remote --exit-code origin main >/dev/null 2>&1; then
  echo "错误：现在连不上 github.com（本机该线路不稳定）。" >&2
  echo "镜像已同步好，等网络恢复后重跑：bash $0 --push $tag" >&2
  exit 3
fi

if git_direct -C "$MIRROR" diff --quiet && git_direct -C "$MIRROR" diff --cached --quiet && [ -z "$(git_direct -C "$MIRROR" status --porcelain)" ]; then
  echo "镜像与远端一致，无需提交。"
else
  git_direct -C "$MIRROR" add -A
  git_direct -C "$MIRROR" commit --quiet -m "$(printf 'v%s：见 CHANGELOG' "${tag#v}")"
  git_direct -C "$MIRROR" push --quiet origin main
  echo "已推送 main。"
fi

if git_direct -C "$MIRROR" rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
  echo "tag $tag 已存在，跳过打 tag（CI 按 tag 触发构建）。"
else
  git_direct -C "$MIRROR" tag -a "$tag" -m "itm-workben $tag"
  git_direct -C "$MIRROR" push --quiet origin "$tag"
  echo "已打并推送 tag $tag，CI 将自动构建发布。"
fi