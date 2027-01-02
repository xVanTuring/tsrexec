#!/usr/bin/env bash
# tsrexec 一键安装与节点初始化脚本
#
# 仅安装二进制：
#   curl -fsSL https://raw.githubusercontent.com/xVanTuring/tsrexec/main/install.sh | bash
#
# 安装并交互式配置节点名（推荐，多台机器防重名，支持自动写 run.sh 与 supervisor）：
#   curl -fsSL https://raw.githubusercontent.com/xVanTuring/tsrexec/main/install.sh | bash -s -- --setup
#
# 非交互指定节点名与参数（如国内 GPU 容器）：
#   curl -fsSL https://raw.githubusercontent.com/xVanTuring/tsrexec/main/install.sh | bash -s -- \
#     --setup --hostname gpu-4090-01 --state-dir /data/tsrexec --supervisor
#
# 常用选项：
#   --version vX.Y.Z         安装指定版本（默认取最新 release）
#   --prefix DIR             二进制安装目录（默认 ~/.local/bin；--setup 且为 root 时默认 /usr/local/bin）
#   --target TRIPLE          强制指定 Rust target triple（覆盖自动探测）
#   --mirror URL             GitHub 下载加速前缀（如 https://hk.gh-proxy.com/）
#   --from-source            跳过预编译产物，用 cargo 从源码构建安装
#   --repo owner/name        指定 GitHub 仓库（用于 fork）
#   --setup                  安装后交互/按参数生成节点配置（state-dir、run.sh、可选 supervisor）
#   --hostname NAME          Tailscale 节点名（如 gpu-4090-01；--setup 未传时会交互提示填写）
#   --state-dir DIR          状态目录（存放节点密钥、主机密钥、run.sh）
#   --auth-key KEY           Tailscale Auth Key（安全写入 0600 权限的 auth.env）
#   --authorized-keys PATH   authorized_keys 路径（默认 <state-dir>/authorized_keys）
#   --pubkey "ssh-..."       追加一条 SSH 公钥到 authorized_keys（自动去重）
#   --allow-peer PATTERN     允许访问的 peer 通配模式（可重复或逗号分隔）
#   --port PORT              SSH 监听端口（默认 22）
#   --tcp-forward MODE       端口转发策略：all / loopback / none（默认 all）
#   --tag TAG                申请的 tailnet tag（可重复，如 tag:gpu）
#   --supervisor             写入 /etc/supervisor/conf.d/tsrexec.conf 并重载 supervisorctl
#   --no-supervisor          跳过 supervisor 配置
#   -y, --non-interactive    非交互模式（不从 /dev/tty 提问，适合自动化脚本）
set -euo pipefail

REPO="${TSREXEC_REPO:-xVanTuring/tsrexec}"
VERSION="${TSREXEC_INSTALL_VERSION:-}"
PREFIX="${TSREXEC_INSTALL_PREFIX:-}"
MIRROR="${TSREXEC_MIRROR:-}"
TARGET=""
FROM_SOURCE=0

DO_SETUP=0
NON_INTERACTIVE=0
NODE_HOSTNAME="${TS_HOSTNAME:-}"
STATE_DIR="${TSREXEC_STATE_DIR:-}"
AUTH_KEY="${TS_AUTH_KEY:-}"
AUTH_KEYS_PATH="${TSREXEC_AUTHORIZED_KEYS:-}"
PUBKEY=""
ALLOW_PEERS="${TSREXEC_ALLOW_PEERS:-}"
SSH_PORT="${TSREXEC_PORT:-22}"
TCP_FORWARD="${TSREXEC_TCP_FORWARD:-all}"
TAGS=()
USE_SUPERVISOR="auto" # auto | yes | no

log() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m警告:\033[0m %s\n' "$*" >&2; }
die() { printf '\033[1;31m错误:\033[0m %s\n' "$*" >&2; exit 1; }

usage() {
  if [ -f "$0" ] && head -1 "$0" | grep -q '^#!'; then
    sed -n '2,35p' "$0" | sed 's/^# \{0,1\}//'
  else
    printf '用法: bash install.sh [--setup] [--hostname NAME] [--state-dir DIR] [--auth-key KEY] [--pubkey KEY] [--supervisor] [--mirror URL] [--version vX.Y.Z] [--prefix DIR]\n'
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
    --mirror) MIRROR="${2:?--mirror 需要参数}"; shift 2 ;;
    --mirror=*) MIRROR="${1#*=}"; shift ;;
    --repo) REPO="${2:?--repo 需要参数}"; shift 2 ;;
    --repo=*) REPO="${1#*=}"; shift ;;
    --from-source) FROM_SOURCE=1; shift ;;
    --setup) DO_SETUP=1; shift ;;
    --hostname) NODE_HOSTNAME="${2:?--hostname 需要参数}"; shift 2 ;;
    --hostname=*) NODE_HOSTNAME="${1#*=}"; shift ;;
    --state-dir) STATE_DIR="${2:?--state-dir 需要参数}"; shift 2 ;;
    --state-dir=*) STATE_DIR="${1#*=}"; shift ;;
    --auth-key) AUTH_KEY="${2:?--auth-key 需要参数}"; shift 2 ;;
    --auth-key=*) AUTH_KEY="${1#*=}"; shift ;;
    --authorized-keys) AUTH_KEYS_PATH="${2:?--authorized-keys 需要参数}"; shift 2 ;;
    --authorized-keys=*) AUTH_KEYS_PATH="${1#*=}"; shift ;;
    --pubkey) PUBKEY="${2:?--pubkey 需要参数}"; shift 2 ;;
    --pubkey=*) PUBKEY="${1#*=}"; shift ;;
    --allow-peer)
      if [ -n "$ALLOW_PEERS" ]; then
        ALLOW_PEERS="${ALLOW_PEERS},${2:?--allow-peer 需要参数}"
      else
        ALLOW_PEERS="${2:?--allow-peer 需要参数}"
      fi
      shift 2
      ;;
    --allow-peer=*)
      if [ -n "$ALLOW_PEERS" ]; then
        ALLOW_PEERS="${ALLOW_PEERS},${1#*=}"
      else
        ALLOW_PEERS="${1#*=}"
      fi
      shift
      ;;
    --port) SSH_PORT="${2:?--port 需要参数}"; shift 2 ;;
    --port=*) SSH_PORT="${1#*=}"; shift ;;
    --tcp-forward) TCP_FORWARD="${2:?--tcp-forward 需要参数}"; shift 2 ;;
    --tcp-forward=*) TCP_FORWARD="${1#*=}"; shift ;;
    --tag) TAGS+=("${2:?--tag 需要参数}"); shift 2 ;;
    --tag=*) TAGS+=("${1#*=}"); shift ;;
    --supervisor) USE_SUPERVISOR="yes"; shift ;;
    --no-supervisor) USE_SUPERVISOR="no"; shift ;;
    -y | --non-interactive) NON_INTERACTIVE=1; shift ;;
    -h | --help) usage ;;
    *) die "未知参数：$1（--help 看用法）" ;;
  esac
done

have() { command -v "$1" >/dev/null 2>&1; }

can_prompt() {
  [ "$NON_INTERACTIVE" -eq 0 ] && [ -r /dev/tty ] && [ -w /dev/tty ]
}

prompt_line() { # prompt_line <prompt_text> <default_value>
  local text="$1" def="${2:-}" ans=""
  if [ -n "$def" ]; then
    printf '%s [%s]: ' "$text" "$def" >/dev/tty
  else
    printf '%s: ' "$text" >/dev/tty
  fi
  IFS= read -r ans </dev/tty || true
  if [ -z "$ans" ]; then
    printf '%s' "$def"
  else
    printf '%s' "$ans"
  fi
}

prompt_secret() { # prompt_secret <prompt_text>
  local text="$1" ans=""
  printf '%s: ' "$text" >/dev/tty
  IFS= read -r -s ans </dev/tty || true
  printf '\n' >/dev/tty
  printf '%s' "$ans"
}

validate_hostname() {
  local name="$1"
  [ -n "$name" ] || return 1
  [ "${#name}" -le 63 ] || return 1
  printf '%s' "$name" | grep -Eq '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$'
}

normalize_hostname() {
  printf '%s' "$1" | tr '[:upper:]' '[:lower:]' | sed 's/^[[:space:]]*//; s/[[:space:]]*$//'
}

# 推测一个有意义的默认主机名；如果当前是 12 位十六进制容器 ID 则不作为默认值，避免无意义命名
suggest_hostname() {
  local raw
  raw="$(hostname -s 2>/dev/null || uname -n 2>/dev/null || true)"
  raw="$(normalize_hostname "$raw")"
  if [ -z "$raw" ] || [ "$raw" = "localhost" ]; then
    return 0
  fi
  if printf '%s' "$raw" | grep -Eq '^[0-9a-f]{12}$'; then
    return 0
  fi
  if validate_hostname "$raw"; then
    printf '%s' "$raw"
  fi
}

resolve_download_url() { # resolve_download_url <raw_url>
  local url="$1"
  if [ -n "$MIRROR" ]; then
    printf '%s/%s' "${MIRROR%/}" "$url"
  else
    printf '%s' "$url"
  fi
}

fetch() { # fetch <url> <dest> [progress]
  local url="$1" dest="$2" progress="${3:-0}"
  if have curl; then
    if [ "$progress" -eq 1 ] && [ -t 2 ]; then
      curl -fL --progress-bar --retry 2 --connect-timeout 10 --location -o "$dest" "$url"
    else
      curl -fsSL --retry 2 --connect-timeout 10 --location -o "$dest" "$url"
    fi
  elif have wget; then
    wget -q --timeout=15 -O "$dest" "$url"
  else
    die "需要 curl 或 wget 用于下载"
  fi
}

fetch_github() { # fetch_github <github_url> <dest> [progress]
  local raw_url="$1" dest="$2" progress="${3:-0}"
  local primary
  primary="$(resolve_download_url "$raw_url")"
  if fetch "$primary" "$dest" "$progress" 2>/dev/null; then
    return 0
  fi
  return 1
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
  # 若已指定 --mirror，直接通过镜像解析 latest 跳转，避免直连 api.github.com 等待超时
  if [ -n "$MIRROR" ] && have curl; then
    local latest_url
    latest_url="$(resolve_download_url "https://github.com/${REPO}/releases/latest")"
    VERSION="$(curl -fsSLI --connect-timeout 10 -o /dev/null -w '%{url_effective}' "$latest_url" 2>/dev/null | sed -n 's#.*/tag/\([^/?]*\).*#\1#p')"
    if [ -n "$VERSION" ]; then return; fi
  fi
  local api="https://api.github.com/repos/${REPO}/releases/latest" tmp
  tmp="$(mktemp)"
  if ! fetch "$api" "$tmp" 2>/dev/null; then
    local latest_url
    latest_url="$(resolve_download_url "https://github.com/${REPO}/releases/latest")"
    if have curl; then
      VERSION="$(curl -fsSLI --connect-timeout 10 -o /dev/null -w '%{url_effective}' "$latest_url" 2>/dev/null | sed -n 's#.*/tag/\([^/?]*\).*#\1#p')"
    fi
    rm -f "$tmp"
    [ -n "$VERSION" ] && return
    die "无法访问 GitHub API（$api）；国内网络请传 --version v0.2.0 --mirror https://cdn.gh-proxy.com/，或 --from-source 从源码安装"
  fi
  VERSION="$(sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' "$tmp" | head -1)"
  rm -f "$tmp"
  [ -n "$VERSION" ] || die "解析最新 release 版本失败，请用 --version 指定"
}

# ---- 从源码安装 ------------------------------------------------------------
install_from_source() {
  have cargo || die "未找到 cargo；请先安装 Rust（https://rustup.rs），或去掉 --from-source 使用预编译产物"
  local dest="$1" sudo_cmd="$2"
  log "从源码构建 ${REPO}（release，可能需要几分钟）"
  local root
  root="$(mktemp -d)"
  cargo install --git "https://github.com/${REPO}.git" --locked --root "$root" tsrexec
  $sudo_cmd mkdir -p "$dest"
  $sudo_cmd install -m 0755 "$root/bin/tsrexec" "${dest}/tsrexec"
  rm -rf "$root"
  log "已安装到 ${dest}/tsrexec"
}

# ---- 节点配置与守护初始化（--setup）----------------------------------------
shell_quote() {
  printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"
}

setup_node() {
  local bin_path="$1" sudo_cmd="$2"

  # 1. 节点名（hostname）：允许用户显式填写，避免多台机器撞名
  if [ -n "$NODE_HOSTNAME" ]; then
    NODE_HOSTNAME="$(normalize_hostname "$NODE_HOSTNAME")"
    validate_hostname "$NODE_HOSTNAME" \
      || die "无效的节点名 '${NODE_HOSTNAME}'：仅允许小写字母、数字和连字符（不能以 - 开头或结尾，最多 63 字符）"
  else
    local suggested
    suggested="$(suggest_hostname)"
    if can_prompt; then
      while true; do
        NODE_HOSTNAME="$(prompt_line "请输入 Tailscale 节点名（用于区分机器，如 gpu-4090-01）" "$suggested")"
        NODE_HOSTNAME="$(normalize_hostname "$NODE_HOSTNAME")"
        if validate_hostname "$NODE_HOSTNAME"; then
          break
        fi
        warn "节点名无效：仅允许小写字母、数字和连字符（不能以 - 开头或结尾，不能为空）"
      done
    elif [ -n "$suggested" ]; then
      NODE_HOSTNAME="$suggested"
      log "未指定 --hostname，自动采用主机名：${NODE_HOSTNAME}"
    else
      die "非交互模式下必须通过 --hostname 指定节点名（例如 --hostname gpu-4090-01）"
    fi
  fi

  # 2. 状态目录
  if [ -z "$STATE_DIR" ]; then
    local default_state
    if [ -d /root/sj-tmp ] && [ -w /root/sj-tmp ]; then
      default_state="/root/sj-tmp/tsrexec"
    else
      default_state="${HOME}/.local/share/tsrexec"
    fi
    if can_prompt; then
      STATE_DIR="$(prompt_line "状态目录（存放节点密钥、主机密钥和日志）" "$default_state")"
    else
      STATE_DIR="$default_state"
    fi
  fi

  install -d -m 700 "$STATE_DIR"
  log "节点名：${NODE_HOSTNAME}，状态目录：${STATE_DIR}"

  # 3. Auth Key（可选，写入 0600 auth.env，不暴露到 run.sh / supervisor 配置）
  local auth_env="${STATE_DIR}/auth.env"
  if [ -z "$AUTH_KEY" ] && [ ! -f "${STATE_DIR}/tailscale_keys.json" ] && [ ! -f "$auth_env" ] && can_prompt; then
    AUTH_KEY="$(prompt_secret "Tailscale Auth Key（留空则首次启动时打印浏览器授权链接）")"
  fi
  if [ -n "$AUTH_KEY" ]; then
    (umask 077 && printf 'export TS_AUTH_KEY=%s\n' "$(shell_quote "$AUTH_KEY")" > "$auth_env")
    chmod 600 "$auth_env"
    log "已写入 ${auth_env}（权限 0600）"
  fi

  # 4. authorized_keys
  if [ -z "$AUTH_KEYS_PATH" ]; then
    AUTH_KEYS_PATH="${STATE_DIR}/authorized_keys"
  fi
  if [ ! -f "$AUTH_KEYS_PATH" ]; then
    if [ -f "${HOME}/.ssh/authorized_keys" ] && [ "${AUTH_KEYS_PATH}" != "${HOME}/.ssh/authorized_keys" ]; then
      cp "${HOME}/.ssh/authorized_keys" "$AUTH_KEYS_PATH"
      chmod 600 "$AUTH_KEYS_PATH"
      log "已从 ${HOME}/.ssh/authorized_keys 复制公钥到 ${AUTH_KEYS_PATH}"
    else
      (umask 077 && : > "$AUTH_KEYS_PATH")
    fi
  fi
  if [ -n "$PUBKEY" ]; then
    if ! grep -Fqx "$PUBKEY" "$AUTH_KEYS_PATH" 2>/dev/null; then
      printf '%s\n' "$PUBKEY" >> "$AUTH_KEYS_PATH"
      chmod 600 "$AUTH_KEYS_PATH"
      log "已追加 SSH 公钥到 ${AUTH_KEYS_PATH}"
    fi
  elif [ ! -s "$AUTH_KEYS_PATH" ] && can_prompt; then
    local input_key
    input_key="$(prompt_line "粘贴允许登录的 SSH 公钥（ssh-ed25519 ...，可留空稍后写入）" "")"
    if [ -n "$input_key" ]; then
      printf '%s\n' "$input_key" >> "$AUTH_KEYS_PATH"
      chmod 600 "$AUTH_KEYS_PATH"
      log "已写入 SSH 公钥到 ${AUTH_KEYS_PATH}"
    fi
  fi

  # 5. 生成 run.sh
  local run_sh="${STATE_DIR}/run.sh"
  {
    printf '#!/usr/bin/env bash\n'
    printf 'set -euo pipefail\n'
    printf '[ -f %s ] && source %s\n' "$(shell_quote "$auth_env")" "$(shell_quote "$auth_env")"
    printf 'export RUST_LOG="${RUST_LOG:-info,ts_=warn,rumqttc=warn}"\n'
    printf 'exec %s \\\n' "$(shell_quote "$bin_path")"
    printf '  --state-dir %s \\\n' "$(shell_quote "$STATE_DIR")"
    printf '  --hostname %s \\\n' "$(shell_quote "$NODE_HOSTNAME")"
    printf '  --port %s \\\n' "$(shell_quote "$SSH_PORT")"
    printf '  --tcp-forward %s \\\n' "$(shell_quote "$TCP_FORWARD")"
    printf '  --authorized-keys %s' "$(shell_quote "$AUTH_KEYS_PATH")"
    if [ -n "$ALLOW_PEERS" ]; then
      printf ' \\\n  --allow-peer %s' "$(shell_quote "$ALLOW_PEERS")"
    fi
    if [ "${#TAGS[@]}" -gt 0 ]; then
      local t
      for t in "${TAGS[@]}"; do
        printf ' \\\n  --tag %s' "$(shell_quote "$t")"
      done
    fi
    printf '\n'
  } > "$run_sh"
  chmod 755 "$run_sh"
  log "已生成启动脚本：${run_sh}"

  # 6. 可选：配置 supervisor 守护
  local setup_sup=0
  if [ "$USE_SUPERVISOR" = "yes" ]; then
    setup_sup=1
  elif [ "$USE_SUPERVISOR" = "auto" ] && have supervisorctl && [ -d /etc/supervisor/conf.d ]; then
    if can_prompt; then
      local yn
      yn="$(prompt_line "检测到 supervisor，是否自动写入 /etc/supervisor/conf.d/tsrexec.conf 并启动？(y/n)" "y")"
      case "$yn" in
        y | Y | yes | YES) setup_sup=1 ;;
      esac
    fi
  fi

  if [ "$setup_sup" -eq 1 ]; then
    if [ ! -d /etc/supervisor/conf.d ]; then
      warn "未检测到 /etc/supervisor/conf.d（本机未安装 supervisor），已跳过 supervisor 配置，run.sh 与密钥已就绪。"
      warn "如需用 supervisor 托管：apt-get update && apt-get install -y supervisor && service supervisor start，再重跑本命令即可。"
      setup_sup=0
    else
      local conf="/etc/supervisor/conf.d/tsrexec.conf"
      $sudo_cmd tee "$conf" >/dev/null <<EOF
[program:tsrexec]
command=/usr/bin/env bash ${run_sh}
autostart=true
autorestart=true
stdout_logfile=${STATE_DIR}/tsrexec.log
stderr_logfile=${STATE_DIR}/tsrexec.err.log
EOF
      log "已写入 ${conf}"
      if have supervisorctl; then
        if $sudo_cmd supervisorctl reread && $sudo_cmd supervisorctl update; then
          $sudo_cmd supervisorctl restart tsrexec || true
          log "已通过 supervisor 启动 tsrexec（节点名：${NODE_HOSTNAME}）"
        else
          warn "supervisorctl 重载失败（可能 supervisord 未启动），请检查：service supervisor start && supervisorctl reread && supervisorctl update"
        fi
      fi
    fi
  fi

  cat <<EOF

配置完成（节点名：${NODE_HOSTNAME}）：
  启动脚本：${run_sh}
  状态目录：${STATE_DIR}
  公钥文件：${AUTH_KEYS_PATH}（支持热加载，增删公钥无需重启）
EOF
  if [ "$setup_sup" -eq 0 ]; then
    printf '\n直接后台运行：\n  nohup %s >%s/tsrexec.log 2>%s/tsrexec.err.log &\n' "$run_sh" "$STATE_DIR" "$STATE_DIR"
    printf '或前台调试：\n  %s\n' "$run_sh"
  else
    printf '\n查看状态与日志：\n  supervisorctl status tsrexec\n  tail -n 30 %s/tsrexec.log\n' "$STATE_DIR"
  fi
}

# ---- 主流程 ----------------------------------------------------------------
main() {
  # 若命令行/环境变量已传 --hostname，下载前先做合法性校验（fail-fast）
  if [ -n "$NODE_HOSTNAME" ]; then
    NODE_HOSTNAME="$(normalize_hostname "$NODE_HOSTNAME")"
    validate_hostname "$NODE_HOSTNAME" \
      || die "无效的节点名 '${NODE_HOSTNAME}'：仅允许小写字母、数字和连字符（不能以 - 开头或结尾，最多 63 字符）"
  fi

  local dest
  if [ -n "$PREFIX" ]; then
    dest="${PREFIX%/}"
  elif [ "$DO_SETUP" -eq 1 ] && [ "$(id -u)" -eq 0 ]; then
    dest="/usr/local/bin"
  else
    dest="${HOME}/.local/bin"
  fi

  local sudo_cmd=""
  if [ ! -w "$dest" ] && [ ! -e "$dest" ]; then
    case "$dest" in
      /usr/local/bin | /usr/bin | /opt/*)
        [ "$(id -u)" -ne 0 ] && have sudo && sudo_cmd="sudo" ;;
    esac
  elif [ -e "$dest" ] && [ ! -w "$dest" ]; then
    [ "$(id -u)" -ne 0 ] && have sudo && sudo_cmd="sudo"
  fi

  if [ "$FROM_SOURCE" -eq 1 ]; then
    install_from_source "$dest" "$sudo_cmd"
  else
    if [ -z "$TARGET" ]; then
      if ! TARGET="$(detect_target)"; then
        warn "回退到从源码安装"
        install_from_source "$dest" "$sudo_cmd"
        TARGET=""
      fi
    fi

    if [ -n "$TARGET" ]; then
      resolve_version
      log "目标：${TARGET}，版本：${VERSION}，仓库：${REPO}"

      local asset="tsrexec-${VERSION}-${TARGET}.tar.gz"
      local base="https://github.com/${REPO}/releases/download/${VERSION}"
      local work
      work="$(mktemp -d)"
      # shellcheck disable=SC2064
      trap "rm -rf '$work'" EXIT

      if ! fetch_github "${base}/${asset}" "${work}/${asset}" 1; then
        warn "下载 ${asset} 失败（该版本/平台可能没有预编译产物，或直连 GitHub 受限）"
        if [ "${TARGET##*-}" = "musl" ]; then
          local gnu="${TARGET%-musl}-gnu"
          warn "尝试 glibc 动态构建：${gnu}"
          asset="tsrexec-${VERSION}-${gnu}.tar.gz"
          fetch_github "${base}/${asset}" "${work}/${asset}" \
            || { warn "回退到从源码安装"; install_from_source "$dest" "$sudo_cmd"; }
        else
          warn "回退到从源码安装"
          install_from_source "$dest" "$sudo_cmd"
        fi
      fi

      if [ -f "${work}/${asset}" ]; then
        local sums="${work}/SHA256SUMS.txt"
        if fetch_github "${base}/SHA256SUMS.txt" "$sums"; then
          local want got
          want="$(awk -v f="$asset" '$2 == f || $2 == "*"f {print $1; exit}' "$sums")"
          if [ -z "$want" ]; then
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

        $sudo_cmd mkdir -p "$dest"
        $sudo_cmd install -m 0755 "${work}/tsrexec" "${dest}/tsrexec"
        log "已安装到 ${dest}/tsrexec"
      fi
    fi
  fi

  case ":$PATH:" in
    *":${dest}:"*) ;;
    *)
      warn "${dest} 不在 PATH 中，请追加到 shell 配置："
      printf '    export PATH="%s:$PATH"\n' "$dest" ;;
  esac

  if [ "$DO_SETUP" -eq 1 ]; then
    setup_node "${dest}/tsrexec" "$sudo_cmd"
    return
  fi

  local example_host="${NODE_HOSTNAME:-my-node-01}"
  cat <<EOF

下一步（或直接带 --setup 运行本脚本交互式填写节点名并生成配置）：

  install -d -m 700 ./data
  tsrexec --state-dir ./data --hostname ${example_host} --authorized-keys ~/.ssh/authorized_keys

日志会打印 tailnet IP 与 ssh 连接示例。首次加入 tailnet 会输出授权链接（或传 --auth-key）。
EOF
}

main
