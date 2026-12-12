#!/bin/bash
# AIClaw · macOS 一键安装
#
# 一条命令装最新版（不需要任何凭据，包在 GitHub Releases 上公开）：
#
#   curl -fsSL https://raw.githubusercontent.com/chowyu12/aiclaw/master/scripts/install-mac.sh | bash
#
# 也可以下下来再跑：
#
#   ./install-mac.sh                     下载最新 Release 并安装
#   ./install-mac.sh -l                  用 ~/Downloads 里已经下好的包
#   ./install-mac.sh ~/某处/AIClaw.zip    指定安装包（给 .app 所在目录也行）
#
# 在这个仓库里的话，`make install-mac` 会本机构建再装。
#
# 脚本做的事：找包 → 退掉正在跑的 → 解压 → 装进应用程序 → 去掉隔离标记 → 打开。
#
# **去隔离标记这一步不能省。** 包没有 Apple 开发者签名，带着「从网上下载的」这个
# 标记时 Gatekeeper 会判定签名结构不合法，弹出来的框只有【完成】【移到废纸篓】
# 两个按钮，连「仍要打开」都没有——看起来像中毒了。去掉标记之后 Gatekeeper 根本
# 不参与，双击就能开。
#
# 标识符一律用 ASCII：macOS 自带的是 bash 3.2，**变量名不接受非 ASCII**。
# 中文只出现在给人看的文案里。
set -euo pipefail

APP_NAME="AIClaw"
APP_ID="com.github.chowyu12.aiclaw"
REPO="chowyu12/aiclaw"
RELEASES_URL="https://github.com/${REPO}/releases"
MIRROR_URL="https://zhouyimo.cn/downloads"
API_LATEST="https://api.github.com/repos/${REPO}/releases/latest"

# 全部写到 stderr。函数里既打日志又用 $(...) 取返回值，日志走 stdout 的话
# 会被一起抓进返回值里。
say_err() { printf '\033[31m%s\033[0m\n' "$*" >&2; }
say_ok() { printf '\033[32m%s\033[0m\n' "$*" >&2; }
say() { printf '\033[90m%s\033[0m\n' "$*" >&2; }
die() { say_err "✗ $*"; exit 1; }

# 内联而不是 sed 读 $0：`curl … | bash` 时 $0 是 bash，读不到脚本自己。
usage() {
  cat <<'USAGE'
AIClaw · macOS installer

  curl -fsSL https://raw.githubusercontent.com/chowyu12/aiclaw/master/scripts/install-mac.sh | bash

Or download the script and run it locally:

  ./install-mac.sh                     Download and install the latest release
  ./install-mac.sh -l                  Use a package already in ~/Downloads
  ./install-mac.sh ~/path/AIClaw.zip    Use a ZIP file or a directory containing the .app
  ./install-mac.sh -h                  Show this help

Environment variables:
  AICLAW_INSTALL_DIR   Installation directory (default: /Applications; falls back to ~/Applications if not writable)
  AICLAW_NO_OPEN=1     Do not launch the app after installation

After installation, open AIClaw from the installation directory.
USAGE
}

# ---------- 环境检查 ----------

[ "$(uname -s)" = "Darwin" ] || die "This installer only supports macOS."

# 包按 CPU 架构分两个。Rosetta 下的终端会把 Apple Silicon 报成 x86_64，
# 那样装到的是 Intel 版——能跑，但慢；这里认出来并纠正。
arch=$(uname -m)
if [ "$arch" = "x86_64" ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = "1" ]; then
  arch="arm64"
fi
case "$arch" in
  arm64) pkg_arch="arm64" ;;
  x86_64) pkg_arch="x64" ;;
  *) die "No package is available for architecture: ${arch}." ;;
esac

# ---------- 找安装包 ----------

# 查最新版本号。
#
# 官网优先。备用源先看 GitHub 网页跳转，最后才用有匿名限额的 API。
latest_tag() {
  local location tag
  tag=$(curl -fsSL --max-time 10 "${MIRROR_URL}/latest.json" 2>/dev/null |
    /usr/bin/plutil -extract tag_name raw -o - -- - 2>/dev/null) || tag=""
  if [[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then printf '%s' "$tag"; return 0; fi
  location=$(curl -fsSIL --max-time 20 -o /dev/null -w '%{url_effective}' "${RELEASES_URL}/latest" 2>/dev/null || true)
  tag=${location##*/releases/tag/}
  if [ -n "$tag" ] && [ "$tag" != "$location" ]; then printf '%s' "$tag"; return 0; fi
  # 不用贪婪的 sed：整个 JSON 在一行里，`.*` 会匹配到最后一个引号。
  curl -fsSL --max-time 20 -H 'Accept: application/vnd.github+json' "$API_LATEST" 2>/dev/null \
    | grep -o '"tag_name": *"[^"]*"' | head -1 | sed 's/.*"\([^"]*\)"$/\1/'
}

# 下载某个版本的 mac 包，回显落地路径。文件名与 .github/workflows/release.yml 一致。
download_zip() {
  local tag="$1"
  local file="${APP_NAME}-${tag}-mac-${pkg_arch}.zip"
  local out="${TMPDIR:-/tmp}/${file}"
  local url="${MIRROR_URL}/${tag}/${file}"
  local fallback="${RELEASES_URL}/download/${tag}/${file}"
  say "Downloading ${file} (over 100 MB; this may take a while)..."
  # 到 GitHub 的下载在国内网络上常常中途断掉：断了就续传（-C -），最多重试 8 次。
  # 没有 --retry-all-errors 的话 curl 只重试少数几种错误，连接被重置不在其中。
  curl -fL --progress-bar --connect-timeout 10 --max-time 1800 -C - -o "$out" "$url" ||
  curl -fL --progress-bar --max-time 1800 -C - --retry 8 --retry-delay 3 --retry-all-errors \
    -o "$out" "$fallback" \
    || die "Download failed: ${url}
If your connection to GitHub is unstable, download this file to ~/Downloads in your browser, then run: $0 -l
The mac-${pkg_arch} package may not be available for this release yet. Check ${RELEASES_URL}."
  # 没下完的文件解压时才报错，那时已经走了半天。这里立刻校验。
  unzip -tq "$out" >/dev/null 2>&1 || die "The downloaded ZIP file is incomplete or invalid. Please try again."
  printf '%s' "$out"
}

fetch_release() {
  say "Checking for the latest release..."
  local tag
  tag=$(latest_tag)
  [ -n "$tag" ] || die "Could not find the latest release. Check your network connection or GitHub API rate limit. Use -l to install a downloaded package."
  say_ok "Latest release: ${tag}"
  download_zip "$tag"
}

find_local() {
  # 按修改时间取最新的一个。装过好几版的人 ~/Downloads 里会有一堆。
  local newest=""
  local f
  for f in "$HOME/Downloads/${APP_NAME}"-*-mac-"${pkg_arch}".zip; do
    [ -e "$f" ] || continue
    if [ -z "$newest" ] || [ "$f" -nt "$newest" ]; then newest="$f"; fi
  done
  printf '%s' "$newest"
}

zip_path=""
case "${1:-}" in
  -d|--download|"") zip_path=$(fetch_release) ;;
  -l|--local) zip_path=$(find_local) ;;
  -h|--help) usage; exit 0 ;;
  *) zip_path="$1" ;;
esac

if [ -z "$zip_path" ]; then
  say_err "No installation package found."
  cat >&2 <<TIPS

Open the page below in your browser and download ${APP_NAME}-<version>-mac-${pkg_arch}.zip
to ~/Downloads, then run this script again with -l:

  ${RELEASES_URL}
TIPS
  exit 1
fi

# ---------- 取出 .app ----------
#
# 可传 ZIP、构建目录或 .app。构建产物保留在原地。
work=$(mktemp -d)
stage=""
dest=""
cleanup() {
  if [ -n "$stage" ]; then
    if { [ -e "$stage/previous.app" ] || [ -L "$stage/previous.app" ]; } &&
       [ ! -e "$dest" ] && [ ! -L "$dest" ]; then
      if ! mv "$stage/previous.app" "$dest"; then
        say_err "The previous app is still available at $stage/previous.app."
        rm -rf "$work"
        return
      fi
    fi
    rm -rf "$stage"
  fi
  rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

bundle_executable() {
  local name identifier
  identifier=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$1/Contents/Info.plist" 2>/dev/null) || return 1
  [ "$identifier" = "$APP_ID" ] || return 1
  name=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$1/Contents/Info.plist" 2>/dev/null) || return 1
  case "$name" in
    ""|.*|*/*) return 1 ;;
  esac
  [ -f "$1/Contents/MacOS/$name" ] && [ -x "$1/Contents/MacOS/$name" ] || return 1
  printf '%s' "$name"
}
find_app() {
  local candidate
  while IFS= read -r -d '' candidate; do
    if bundle_executable "$candidate" >/dev/null; then
      printf '%s' "$candidate"
      return 0
    fi
  done < <(find "$1" -maxdepth 3 -name '*.app' -type d -prune -print0)
  return 1
}

if [ -d "$zip_path" ]; then
  say_ok "Source directory: $zip_path"
  app_src=$(find_app "$zip_path") || die "No valid AIClaw bundle found in $zip_path."
else
  [ -f "$zip_path" ] || die "File not found: $zip_path"
  say_ok "Installation package: $zip_path"
  say "Extracting..."
  # ditto 保留 .app 里的符号链接与资源分叉；unzip 也行，但 ditto 是系统自带里最稳的。
  ditto -x -k "$zip_path" "$work" || die "Extraction failed. The download may be incomplete."
  app_src=$(find_app "$work") || die "No valid AIClaw bundle found in the archive."
fi


# 用 PlistBuddy 而不是 defaults：defaults 只认绝对路径，给相对路径会说「域不存在」。
version=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$app_src/Contents/Info.plist" 2>/dev/null || echo "unknown")
say_ok "Version: ${version}"

# ---------- 装 ----------

dest_dir="${AICLAW_INSTALL_DIR:-/Applications}"
if [ ! -w "$dest_dir" ]; then
  if [ -n "${AICLAW_INSTALL_DIR:-}" ]; then
    mkdir -p "$dest_dir" || die "Could not create ${dest_dir}."
  else
    dest_dir="$HOME/Applications"
    mkdir -p "$dest_dir"
    say "/Applications is not writable. Installing to ${dest_dir} instead."
  fi
fi
dest_dir=$(cd "$dest_dir" && pwd -P)
dest="${dest_dir}/${APP_NAME}.app"

# Stage on the destination filesystem before replacing the existing app.
stage=$(mktemp -d "$dest_dir/.aiclaw-install.XXXXXXXX")
staged_app="$stage/${APP_NAME}.app"
if ! /bin/cp -ac "$app_src" "$staged_app" 2>/dev/null; then
  # A mounted DMG or a separate filesystem cannot always clone files.
  staged_app="$stage/copied.app"
  /usr/bin/ditto "$app_src" "$staged_app"
fi
bundle_executable "$staged_app" >/dev/null || die "The staged application is incomplete."

installed_processes() {
  local executable="$1" pid command directory
  for pid in $(pgrep -x "$executable" 2>/dev/null || true); do
    command=$(ps -ww -p "$pid" -o comm= 2>/dev/null | sed 's/^[[:blank:]]*//') || continue
    [ "${command##*/}" = "$executable" ] || continue
    directory=$(cd "${command%/*}" 2>/dev/null && pwd -P) || continue
    if [ "$directory" = "$dest/Contents/MacOS" ]; then
      printf '%s\n' "$pid"
    fi
  done
}

quit_running() {
  local executable pid attempt
  executable=$(bundle_executable "$dest") || return 0
  for pid in $(installed_processes "$executable"); do
    kill "$pid" 2>/dev/null || true
  done
  for attempt in 1 2 3 4 5; do
    [ -n "$(installed_processes "$executable")" ] || return 0
    sleep 1
  done
  [ -z "$(installed_processes "$executable")" ] || die "Please close the running app at $dest and retry."
}

quit_running

say "Installing to ${dest}..."
if [ -e "$dest" ] || [ -L "$dest" ]; then
  mv "$dest" "$stage/previous.app"
fi
mv "$staged_app" "$dest"

# 用 /usr/bin/xattr 而不是 xattr：装过 Homebrew 的机器上 xattr 可能指向一个
# 跟着旧 Python 一起坏掉的版本，写全路径省得排查。
/usr/bin/xattr -dr com.apple.quarantine "$dest" 2>/dev/null || true
if /usr/bin/xattr -p com.apple.quarantine "$dest" >/dev/null 2>&1; then
  say_err "Could not remove the quarantine attribute. Gatekeeper may block the app. Run this command manually:"
  echo "  /usr/bin/xattr -dr com.apple.quarantine \"$dest\"" >&2
fi

say_ok "✓ Installed: ${dest}"
if [ -z "${AICLAW_NO_OPEN:-}" ]; then
  open "$dest"
  say "AIClaw has been launched. To get started, add an endpoint, API key, and model name on the Model Services page."
fi
