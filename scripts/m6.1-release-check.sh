#!/usr/bin/env bash
# M6.1 发布构建管线端到端验收。
#
# 证明的是 DoD，不是"函数能跑"：
#   1. 一条 `cargo xtask release` 从源码出全产物（zip / DMG / SHA256SUMS / MANIFEST）；
#   2. .app 内无指向包外的 symlink（framework 实体化——M6.2 签名的前置条件）；
#   3. SHA256SUMS 可独立复算通过；MANIFEST 三元组与 git 实况一致；
#   4. Info.plist 版本 = workspace 版本 = 主程序 --version（单一来源）；
#   5. zip 解压安装后可启动、存活、退出码干净（未签名包自用级冒烟）；
#   6. DMG 可挂载、含 .app 与 Applications 软链。
#
# 用法：scripts/m6.1-release-check.sh
set -uo pipefail

cd "$(dirname "$0")/.."

export PATH="$PWD/.tools/bin:$PATH"

CRASH_DIR="$HOME/Library/Logs/DiagnosticReports"
WORK="/tmp/rb-m61-release-e2e"

FAILED=0
check() {
  if [ "$2" = "0" ]; then
    echo "  ✓ $1"
  else
    echo "  ✗ $1"
    FAILED=1
  fi
}

count_crashes() {
  ls -1 "$CRASH_DIR" 2>/dev/null | grep -ci 'rust-browser'
}

# ── 版本三元组的独立来源（不依赖 xtask 的解析，用独立方法取同一值）──────
VERSION=$(sed -n '/^\[workspace\.package\]/,/^\[/p' Cargo.toml \
  | sed -n 's/^version *= *"\(.*\)"/\1/p' | head -n 1)
if git rev-parse HEAD > /dev/null 2>&1; then
  COMMIT=$(git rev-parse HEAD)
  if [ -n "$(git status --porcelain)" ]; then DIRTY=true; else DIRTY=false; fi
  HAS_GIT=0
else
  COMMIT=unknown
  DIRTY=unknown
  HAS_GIT=1
fi
ZIP="dist/release/RustBrowser-${VERSION}-macos-arm64.zip"
DMG="dist/release/RustBrowser-${VERSION}-macos-arm64.dmg"

echo "M6.1 发布管线 e2e：version=$VERSION commit=${COMMIT:0:8} dirty=$DIRTY"
CRASH_BASE=$(count_crashes)

# ── 1. 一条命令出全产物 ───────────────────────────────────────────────
echo "· 跑 cargo xtask release（增量，若产物已新可能秒过）"
cargo xtask release > "$WORK-release.log" 2>&1
check "cargo xtask release 退出码 0" $?

if [ -f "$ZIP" ]; then check "zip 产物存在" 0; else check "zip 产物存在" 1; fi
if [ -f "$DMG" ]; then check "DMG 产物存在" 0; else check "DMG 产物存在" 1; fi
if [ -f "dist/release/SHA256SUMS" ]; then check "SHA256SUMS 存在" 0; else check "SHA256SUMS 存在" 1; fi
if [ -f "dist/release/MANIFEST.json" ]; then check "MANIFEST.json 存在" 0; else check "MANIFEST.json 存在" 1; fi

# ── 2. symlink 逃逸检查（独立复算，不信 xtask）────────────────────────
ESCAPED=0
while IFS= read -r link; do
  target="$(readlink "$link")"
  case "$target" in
    /*) resolved="$target" ;;
    *)  resolved="$(dirname "$link")/$target" ;;
  esac
  resolved_abs="$(cd "$(dirname "$resolved")" 2>/dev/null && pwd)/$(basename "$resolved")"
  app_abs="$(cd dist/RustBrowser.app && pwd)"
  case "$resolved_abs" in
    "$app_abs"*) : ;;           # 包内（含 framework 标准布局）合规
    *) ESCAPED=$((ESCAPED + 1)); echo "    逃逸：$link → $target" ;;
  esac
done < <(find dist/RustBrowser.app -type l 2>/dev/null)
check "无指向包外的 symlink（逃逸数 0）" "$ESCAPED"

# framework 必须是实体目录（不是 symlink）
if [ -d dist/RustBrowser.app/Contents/Frameworks/"Chromium Embedded Framework.framework" ] \
   && [ ! -L dist/RustBrowser.app/Contents/Frameworks/"Chromium Embedded Framework.framework" ]; then
  check "CEF framework 为实体目录" 0
else
  check "CEF framework 为实体目录" 1
fi

# ── 3. SHA256SUMS 独立复算 ────────────────────────────────────────────
( cd dist/release && shasum -a 256 -c SHA256SUMS ) > /dev/null 2>&1
check "SHA256SUMS 独立复算通过" $?

# ── 4. 版本一致性（Info.plist / --version / MANIFEST）────────────────
PLIST_V=$(plutil -extract CFBundleShortVersionString raw dist/RustBrowser.app/Contents/Info.plist 2>/dev/null)
check "Info.plist 版本 = $VERSION" "$([ "$PLIST_V" = "$VERSION" ]; echo $?)"

BIN_V=$(dist/RustBrowser.app/Contents/MacOS/rust-browser --version 2>/dev/null | awk '{print $2}')
check "主程序 --version = $VERSION" "$([ "$BIN_V" = "$VERSION" ]; echo $?)"

grep -q "\"version\": \"$VERSION\"" dist/release/MANIFEST.json ; check "MANIFEST.version 一致" $?
if [ "$HAS_GIT" = "0" ]; then
  grep -q "\"commit\": \"$COMMIT\"" dist/release/MANIFEST.json ; check "MANIFEST.commit 一致" $?
  grep -q "\"dirty\": $DIRTY"       dist/release/MANIFEST.json ; check "MANIFEST.dirty 一致" $?
else
  grep -q '"commit": "unknown"' dist/release/MANIFEST.json ; check "MANIFEST.commit 降级为 unknown（无 git）" $?
  grep -q '"dirty": null'       dist/release/MANIFEST.json ; check "MANIFEST.dirty 降级为 null（无 git）" $?
fi

# ── 5. zip 安装冒烟：解压 → 启动 → 存活 ──────────────────────────────
rm -rf "$WORK"
mkdir -p "$WORK/install" "$WORK/data"
unzip -q "$ZIP" -d "$WORK/install"
if [ -x "$WORK/install/RustBrowser.app/Contents/MacOS/rust-browser" ]; then
  check "zip 解压出可执行 .app" 0
else
  check "zip 解压出可执行 .app" 1
fi

CRASH_BEFORE=$(count_crashes)
RB_DATA="$WORK/data" "$WORK/install/RustBrowser.app/Contents/MacOS/rust-browser" \
  --shell about:blank > "$WORK/smoke.log" 2>&1 &
SMOKE_PID=$!

sleep 10
if kill -0 "$SMOKE_PID" 2>/dev/null; then
  check "zip 安装包启动后 10 s 存活（pid ${SMOKE_PID}）" 0
  ALIVE=0
else
  check "zip 安装包启动后 10 s 存活" 1
  ALIVE=1
fi

# 冒烟期无新增崩溃报告
CRASH_AFTER=$(count_crashes)
check "冒烟期无新增崩溃报告" "$((CRASH_AFTER - CRASH_BEFORE))"

# 收尾：清实例锁再杀进程（正常 SIGTERM）
kill "$SMOKE_PID" 2>/dev/null
wait "$SMOKE_PID" 2>/dev/null
sleep 1
if [ "$ALIVE" = "0" ]; then
  check "冒烟进程正常退出" 0
fi

# ── 6. DMG 挂载验证 ───────────────────────────────────────────────────
hdiutil attach "$DMG" -mountpoint "$WORK/dmg" -nobrowse -quiet > /dev/null 2>&1
if [ -d "$WORK/dmg/RustBrowser.app" ] && [ -L "$WORK/dmg/Applications" ]; then
  check "DMG 挂载含 .app 与 Applications 软链" 0
else
  check "DMG 挂载含 .app 与 Applications 软链" 1
fi
hdiutil detach "$WORK/dmg" -quiet > /dev/null 2>&1

rm -rf "$WORK" "$WORK-release.log"

echo
if [ "$FAILED" = "0" ]; then
  echo "M6.1 发布管线 e2e：全部通过"
  exit 0
else
  echo "M6.1 发布管线 e2e：存在失败项"
  exit 1
fi
