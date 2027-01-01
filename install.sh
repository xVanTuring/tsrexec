#!/usr/bin/env bash
# tsrexec 一键安装脚本
#
#   curl -fsSL https://raw.githubusercontent.com/xVanTuring/tsrexec/main/install.sh | bash
#
# 更稳妥的做法是先下载再检查内容：
#   curl -fsSL -o install.sh https://raw.githubusercontent.com/xVanTuring/tsrexec/main/install.sh
#   less install.sh && bash install.sh
#
# 常用选项：
#   --version vX.Y.Z     安装指定版本（默认取最新 release）
#   --prefix DIR         安装到 DIR（默认 ~/.local/bin；传入 /usr 等则自动尝试 sudo）
#   --target TRIPLE      强制指定 Rust target triple（覆盖自动探测）
#   --from-source        跳过预编译产物，用 cargo 从源码构建安装
#   --repo owner/name    指定 GitHub 仓库（用于 fork）
set -euo pipefail

REPO="${TSREXEC_REPO:-xVanTuring/tsrexec}"
VERSION="${TSREXEC_INSTALL_VERSION:-}"
PREFIX="${TSREXEC_INSTALL_PREFIX:-}"
TARGET=""
FROM_SOURCE=0

log() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m警告:\033[0m %s\n' "$*" >&2; }
die() { printf '\033[1;31m错误:\033[0m %s\n' "$*" >&2; exit 1; }

usage() {
  # curl | bash 时 $0 不是脚本文件，只能给一行简版用法
  if [ -f "$0" ] && head -1 "$0" | grep -q '^#!'; then
    sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'
  else
    printf '用法: bash install.sh [--version vX.Y.Z] [--prefix DIR] [--target TRIPLE] [--repo owner/name] [--from-source]\n'
  fi
  exit "${1:-0}"
}

while [ $# -gt 0 ]; do
  case "$1" in
    --version) VERSION="${2:?--version 需要参数}"; shift 2 ;;
    --version=*) VERSION="${1#*=}"; shift ;;
    --prefix) PREFIX="${2:?--prefix 需要参数}"; shift 2 ;;
    --prefix=*) PREFIX="${1#*=}"; shift ;;
    --target) TARGET="${2:?--target 需要参数}"; shift 2 ;;
    --target=*) TARGET="${1#*=}"; shift ;;
    --repo) REPO="${2:?--repo 需要参数}"; shift 2 ;;
    --repo=*) REPO="${1#*=}"; shift ;;
    --from-source) FROM_SOURCE=1; shift ;;
    -h | --help) usage ;;
    *) die "未知参数：$1（--help 看用法）" ;;
  esac
done

have() { command -v "$1" >/dev/null 2>&1; }

fetch() { # fetch <url> <dest>
  if have curl; then
    curl -fsSL --retry 3 --location -o "$2" "$1"
  elif have wget; then
    wget -q -O "$2" "$1"
  else
    die "需要 curl 或 wget 用于下载"
  fi
}

# ---- 目标平台探测 ----------------------------------------------------------
detect_target() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os" in
    Linux) ;;
    *) warn "未测试的操作系统 $os，预编译产物可能不适用"; return 1 ;;
  esac
  case "$arch" in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) warn "未提供 $arch 的预编译产物"; return 1 ;;
  esac
  # 优先静态 musl：与 libc 无关，glibc / musl 发行版都能跑。
  printf '%s-unknown-linux-musl\n' "$arch"
}

# ---- 解析版本（未指定则取最新 release）------------------------------------
resolve_version() {
  if [ -n "$VERSION" ]; then return; fi
  local api="https://api.github.com/repos/${REPO}/releases/latest" tmp
  tmp="$(mktemp)"
  if ! fetch "$api" "$tmp" 2>/dev/null; then
    rm -f "$tmp"
    die "无法访问 GitHub API（$api）；可用 --version 指定版本，或 --from-source 从源码安装"
  fi
  VERSION="$(sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' "$tmp" | head -1)"
  rm -f "$tmp"
  [ -n "$VERSION" ] || die "解析最新 release 版本失败，请用 --version 指定"
}

# ---- 从源码安装 ------------------------------------------------------------
install_from_source() {
  have cargo || die "未找到 cargo；请先安装 Rust（https://rustup.rs），或去掉 --from-source 使用预编译产物"
  local dest="$1"
  log "从源码构建 ${REPO}（release，可能需要几分钟）"
  # 先装到临时 root，再把二进制放进 dest 本身；
  # 直接 --root "$dest" 会多嵌套一层 bin/（如 ~/.local/bin/bin/tsrexec），不在 PATH 里。
  local root
  root="$(mktemp -d)"
  cargo install --git "https://github.com/${REPO}.git" --locked --root "$root" tsrexec
  $sudo mkdir -p "$dest"
  $sudo install -m 0755 "$root/bin/tsrexec" "${dest}/tsrexec"
  rm -rf "$root"
  log "已安装到 ${dest}/tsrexec"
}

# ---- 主流程 ----------------------------------------------------------------
main() {
  local dest
  dest="${PREFIX:-$HOME/.local/bin}"

  local sudo=""
  if [ ! -w "$dest" ] && [ ! -e "$dest" ]; then
    case "$dest" in
      /usr/local/bin | /usr/bin | /opt/*)
        have sudo && sudo="sudo" ;;
    esac
  fi

  if [ "$FROM_SOURCE" -eq 1 ]; then
    install_from_source "${dest%/}"
    return
  fi

  if [ -z "$TARGET" ]; then
    if ! TARGET="$(detect_target)"; then
      warn "回退到从源码安装"
      install_from_source "${dest%/}"
      return
    fi
  fi

  resolve_version
  log "目标：${TARGET}，版本：${VERSION}，仓库：${REPO}"

  local asset="tsrexec-${VERSION}-${TARGET}.tar.gz"
  local base="https://github.com/${REPO}/releases/download/${VERSION}"
  local work
  work="$(mktemp -d)"
  # shellcheck disable=SC2064
  trap "rm -rf '$work'" EXIT

  if ! fetch "${base}/${asset}" "${work}/${asset}" 2>/dev/null; then
    warn "下载 ${asset} 失败（该版本/平台可能没有预编译产物）"
    if [ "${TARGET##*-}" = "musl" ]; then
      local gnu="${TARGET%-musl}-gnu"
      warn "尝试 glibc 动态构建：${gnu}"
      asset="tsrexec-${VERSION}-${gnu}.tar.gz"
      fetch "${base}/${asset}" "${work}/${asset}" \
        || { warn "回退到从源码安装"; install_from_source "${dest%/}"; return; }
    else
      warn "回退到从源码安装"
      install_from_source "${dest%/}"
      return
    fi
  fi

  # 校验 sha256（完整性检查；防传输损坏与截断，不等同于来源签名）
  local sums="${work}/SHA256SUMS.txt"
  if fetch "${base}/SHA256SUMS.txt" "$sums" 2>/dev/null; then
    local want got
    want="$(awk -v f="$asset" '$2 == f || $2 == "*"f {print $1; exit}' "$sums")"
    if [ -z "$want" ]; then
      # 某些平台 awk 输出带 * 前缀（二进制模式）
      want="$(grep -F "$asset" "$sums" | head -1 | cut -d' ' -f1)"
    fi
    if have sha256sum; then
      got="$(sha256sum "${work}/${asset}" | cut -d' ' -f1)"
    elif have shasum; then
      got="$(shasum -a 256 "${work}/${asset}" | cut -d' ' -f1)"
    else
      die "缺少 sha256sum / shasum，无法校验产物；请安装 coreutils 或改用 --from-source"
    fi
    [ "$want" = "$got" ] || die "sha256 校验失败：期望 ${want:-未找到}，实际 ${got}"
    log "sha256 校验通过"
  else
    warn "未取得 SHA256SUMS.txt，跳过校验"
  fi

  tar -xzf "${work}/${asset}" -C "$work"
  [ -x "${work}/tsrexec" ] || die "产物里没找到可执行文件 tsrexec"

  local ver_installed
  ver_installed="$("${work}/tsrexec" --version 2>/dev/null || echo unknown)"
  log "产物自检：${ver_installed}"

  $sudo mkdir -p "$dest"
  $sudo install -m 0755 "${work}/tsrexec" "${dest%/}/tsrexec"
  log "已安装到 ${dest%/}/tsrexec"

  case ":$PATH:" in
    *":${dest%/}:"*) ;;
    *)
      warn "${dest%/} 不在 PATH 中，请追加到 shell 配置："
      printf '    export PATH="%s:$PATH"\n' "${dest%/}" ;;
  esac

  cat <<EOF

下一步：

  install -d -m 700 ./data
  tsrexec --state-dir ./data --hostname my-box --authorized-keys ~/.ssh/authorized_keys

日志会打印 tailnet IP 与 ssh 连接示例。首次加入 tailnet 会输出授权链接（或传 --auth-key）。
EOF
}

main
