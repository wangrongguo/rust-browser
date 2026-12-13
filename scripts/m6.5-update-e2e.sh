#!/usr/bin/env bash
# M6.5 更新检查器端到端验收。
#
# DoD（docs/M6-发布工程方案.md §M6.5）：
#   本地起 manifest 服务，改版本号 → app 角标出现更新提示；
#   下载-替换-重启链路实机走通。
#
# 两轮实机：
#   负向轮：manifest 的 sha256 与包不符 → 下载后校验拒绝，**不替换不重启**；
#   正向轮：manifest 版本 99.0.0 + 正确 sha256 → 角标点亮（⬆ v99.0.0）→
#           e2e 剧本模拟点击 → 下载 → 校验 → 备份旧 .app → 替换 → 重启，
#           重启实例落 phase=relaunched 并跳过检查（防安装死循环）。
#
# 语义红线（方案里钉死的）：
#   1. 检查自动、安装手动——不点角标不下载不安装（AUTO_APPLY 只是剧本模拟点击）；
#   2. manifest 不带 sha256 / 哈希不符 → 拒绝安装；
#   3. 重启实例跳过检查。
#
# 用法：scripts/m6.5-update-e2e.sh（先 cargo build + xtask bundle）
set -uo pipefail

cd "$(dirname "$0")/.."

CRASH_DIR="$HOME/Library/Logs/DiagnosticReports"
WORK="/tmp/rb-m65-update-e2e"
BIN="dist/RustBrowser.app/Contents/MacOS/rust-browser"
PORT=8791

count_crashes() {
  ls -1 "$CRASH_DIR" 2>/dev/null | grep -ci 'rust-browser'
}

FAILED=0
check() {
  if [ "$2" = "0" ]; then
    echo "  ✓ $1"
  else
    echo "  ✗ $1"
    FAILED=1
  fi
}

wait_state() { # $1=phase $2=timeout(秒) → 0 匹配
  local n=0
  while [ "$n" -lt "$2" ]; do
    grep -q "\"phase\": \"$1\"" "$WORK/data/updates/state.json" 2>/dev/null && return 0
    sleep 1
    n=$((n + 1))
  done
  return 1
}

wait_log() { # $1=模式 $2=timeout(秒)
  local n=0
  while [ "$n" -lt "$2" ]; do
    grep -aq "$1" "$WORK/app.log" 2>/dev/null && return 0
    sleep 1
    n=$((n + 1))
  done
  return 1
}

if [ ! -x "$BIN" ]; then
  echo "先跑：cargo build -p app --bins && cargo run -p xtask -- bundle" >&2
  exit 2
fi

pkill -x rust-browser 2>/dev/null
sleep 1

BEFORE=$(count_crashes)
rm -rf "$WORK"
mkdir -p "$WORK/data" "$WORK/srv"

# 更新包：把当前 dist .app 打成 zip（与 M6.1 发布产物同一打包方式：
# ditto --keepParent 保留 .app 目录名，symlink 保留不解引用；真实发布走
# release zip，同一结构）。zip 小是因为 CEF framework 是 symlink。
ditto -c -k --sequesterRsrc --keepParent dist/RustBrowser.app "$WORK/srv/RustBrowser.zip"
SHA_GOOD=$(shasum -a 256 "$WORK/srv/RustBrowser.zip" | awk '{print $1}')
SHA_BAD="0000000000000000000000000000000000000000000000000000000000000000"

start_server() { # $1=sha256
  cat > "$WORK/srv/manifest.json" <<JSON
{"version": "99.0.0", "url": "http://127.0.0.1:${PORT}/RustBrowser.zip", "sha256": "$1", "notes": "M6.5 e2e"}
JSON
  python3 -m http.server "$PORT" --bind 127.0.0.1 --directory "$WORK/srv" >> "$WORK/srv.log" 2>&1 &
  SRV_PID=$!
  sleep 1
}

stop_server() {
  kill "$SRV_PID" 2>/dev/null
  wait "$SRV_PID" 2>/dev/null
}

# ── 负向轮：sha256 不符 → 校验拒绝，不替换不重启 ─────────────────────────
echo "── 负向轮：SHA-256 不符拒绝安装"
start_server "$SHA_BAD"

RB_DATA="$WORK/data" \
RB_UPDATE_MANIFEST_URL="http://127.0.0.1:${PORT}/manifest.json" \
RB_UPDATE_AUTO_APPLY=1 \
RB_MOCK_KEYCHAIN=1 \
RUST_LOG=info \
"$BIN" --shell about:blank > "$WORK/app.log" 2>&1 &
PID=$!

wait_log "发现新版本 99.0.0" 30
check "检查器拉到 manifest 并识别新版本 99.0.0" $?
wait_log "更新角标已显示" 15
check "角标点亮（UI 线程）" $?

wait_state "apply_failed" 45
check "SHA-256 不符 → 安装被拒绝（state=apply_failed）" $?
grep -aq "SHA-256 不匹配" "$WORK/app.log"
check "日志明确报哈希不匹配（期望 ${SHA_BAD:0:8}…）" $?

if [ -d "dist/RustBrowser.app.rb-bak" ]; then R=1; else R=0; fi
check "负向轮没有替换 .app（无备份目录）" $R

kill "$PID" 2>/dev/null
wait "$PID" 2>/dev/null
sleep 1
stop_server

# 负向轮 state 复位，给正向轮一个干净起点。
rm -f "$WORK/data/updates/state.json"

# ── 正向轮：正确 sha256 → 全链（角标 → 下载校验 → 备份替换 → 重启）───────
echo "── 正向轮：发现新版本 → 替换 → 重启"
start_server "$SHA_GOOD"

RB_DATA="$WORK/data" \
RB_UPDATE_MANIFEST_URL="http://127.0.0.1:${PORT}/manifest.json" \
RB_UPDATE_AUTO_APPLY=1 \
RB_MOCK_KEYCHAIN=1 \
RUST_LOG=info \
"$BIN" --shell about:blank > "$WORK/app.log" 2>&1 &
PID=$!

wait_log "发现新版本 99.0.0" 30
check "检查器识别新版本" $?
wait_log "更新角标已显示：⬆ v99.0.0" 15
check "角标显示新版本号 v99.0.0" $?

wait_log "更新包校验通过" 45
check "下载完成且 SHA-256 校验通过（staged 窗口极短，用日志断言）" $?

wait_state "applied" 60
check "替换 .app 完成（state=applied）" $?

# 旧进程受控退出
waited=0
while [ "$waited" -lt 30 ]; do
  kill -0 "$PID" 2>/dev/null || break
  sleep 1
  waited=$((waited + 1))
done
if kill -0 "$PID" 2>/dev/null; then E=1; else E=0; fi
check "旧进程受控退出" $E

# 旧进程的退出码拿一下（受控退出应为 0）。
wait "$PID" 2>/dev/null
check "旧进程退出码 0（受控 exit，非崩溃）" $?

if [ -d "dist/RustBrowser.app.rb-bak" ]; then E=0; else E=1; fi
check "旧 .app 已备份为 RustBrowser.app.rb-bak" $E
[ -x "dist/RustBrowser.app/Contents/MacOS/rust-browser" ]
check "新 .app 已就位且可执行" $?

wait_log "更新重启完成" 30
check "重启实例启动并声明 relaunch" $?

wait_state "relaunched" 15
check "重启实例落 state=relaunched（跳过检查）" $?
grep -aq "本次跳过更新检查" "$WORK/app.log"
check "重启实例未再触发安装（防死循环语义）" $?

# 重启实例真正能用：跑一次 --version（读新 .app）
"$BIN" --version | grep -q "rust-browser"
check "新 .app 的 --version 可用" $?

# 重启实例收尾退出
pkill -x rust-browser 2>/dev/null
sleep 1

AFTER=$(count_crashes)
if [ "$AFTER" -eq "$BEFORE" ]; then E=0; else E=1; fi
check "没有新增崩溃报告" $E

stop_server
pkill -f "http.server ${PORT}" 2>/dev/null

# 恢复 dist 为未备份状态（备份保留给人工复查，交接信息打出来）。
echo "（备份保留在 dist/RustBrowser.app.rb-bak，确认后可手动删除；"
echo " dist/RustBrowser.app 已被更新包替换——内容与原构建一致。）"

if [ "$FAILED" = "0" ]; then
  echo "M6.5 e2e：全部通过 ✓"
  exit 0
else
  echo "M6.5 e2e：存在失败项 ✗"
  exit 1
fi
