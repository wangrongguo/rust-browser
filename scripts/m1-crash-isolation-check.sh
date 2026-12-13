#!/usr/bin/env bash
# M1 DoD-3 自动化验收：「单 Tab 崩溃不影响其余标签、主进程存活」。
#
# 三个标签**全部在同一个站点**（127.0.0.1:8767）——只有同站标签才可能
# 共用渲染进程，跨站标签本来就不可能互相影响，测了等于没测。
#
#   标签1  /alive?tag=A   ← 每秒 fetch('/ping')，心跳
#   标签2  /alive?tag=B   ← 同上
#   标签3  /alive?tag=C   ← 同上
#
# 崩溃由**浏览器发起**（DevTools 的 `Page.crash`），标签停留在原站点，
# 被杀的正是承载该站点页面的那个渲染进程。
# （网页里跳 `chrome://kill` 会被 Chromium 拦截；浏览器发起的 `chrome://kill`
#   导航会把标签换到别的渲染进程，测不到"同站兄弟标签会不会被带走"。）
#
# 判据（全部自动判定）：
#   ① 应用日志里"渲染进程终止"恰好 1 次（崩溃确实发生了）
#   ② 被崩标签（tag=A）的心跳**停止**，另外两个（tag=B/C）**继续**
#      ⇒ 崩溃没有波及其它标签；A 停 B/C 不停也说明不是"全体假死"
#   ③ 主进程在整轮结束时仍然存活
#   ④ 没有标签被连带销毁（渲染进程崩溃不触发 on_before_close）
#
# 用法：bash scripts/m1-crash-isolation-check.sh [端口] [轮次秒数]
set -uo pipefail

cd "$(dirname "$0")/.."

PORT="${1:-8767}"
DURATION="${2:-22}"
BIN="dist/RustBrowser.app/Contents/MacOS/rust-browser"
LOG="/tmp/rb-crash-iso"

if [ ! -x "$BIN" ]; then
  echo "找不到 $BIN，先跑：cargo build -p app && cargo run -p xtask -- bundle" >&2
  exit 2
fi

cleanup() {
  pkill -x rust-browser 2>/dev/null
  pkill -f "rust-browser-helper" 2>/dev/null
  pkill -f "crash-probe-server.py" 2>/dev/null
}
trap cleanup EXIT

rm -rf "$LOG"
mkdir -p "$LOG"

pkill -x rust-browser 2>/dev/null
pkill -f "rust-browser-helper" 2>/dev/null
sleep 2

python3 scripts/crash-probe-server.py "$PORT" > "$LOG/server.log" 2>&1 &
SRV=$!
sleep 1.5

RB_DATA="$LOG/data" RB_MOCK_KEYCHAIN=1 \
  RB_CRASH_TAG_TEST=1 RB_CRASH_TAG_INDEX=0 \
  "$BIN" --shell --tabs 3 \
  --urls "http://127.0.0.1:$PORT/alive?tag=A,http://127.0.0.1:$PORT/alive?tag=B,http://127.0.0.1:$PORT/alive?tag=C" \
  > "$LOG/app.log" 2>&1 &
APP=$!

sleep "$DURATION"

FAILED=0

# ① 崩溃确实发生了，且只发生一次
CRASHES=$(grep -ac "渲染进程终止" "$LOG/app.log" 2>/dev/null)
if [ "$CRASHES" = "1" ]; then
  echo "✓ 渲染进程终止恰好 1 次：$(grep -a '渲染进程终止' "$LOG/app.log" | tail -1 | sed 's/^.*cef_shell: //')"
else
  echo "✗ 渲染进程终止次数 = ${CRASHES}（期望 1）"
  FAILED=1
fi

# ② 被崩标签心跳停止 + 兄弟标签心跳继续
LAST_PINGS=$(grep -a "^\[t+" "$LOG/server.log" | tail -8)
if echo "$LAST_PINGS" | grep -q "tag=B" && echo "$LAST_PINGS" | grep -q "tag=C"; then
  echo "✓ 兄弟标签（B/C）在崩溃后仍在心跳："
  echo "$LAST_PINGS" | sed 's/^/    /'
else
  echo "✗ 崩溃后未见 B/C 继续心跳："
  echo "$LAST_PINGS" | sed 's/^/    /'
  FAILED=1
fi
if echo "$LAST_PINGS" | grep -q "tag=A"; then
  echo "✗ 被崩标签（A）心跳仍在——崩溃没真正打掉它的渲染进程，判据不可信"
  FAILED=1
else
  echo "✓ 被崩标签（A）心跳已停止（渲染进程确实被杀）"
fi

# ③ 主进程存活
if kill -0 "$APP" 2>/dev/null; then
  echo "✓ 主进程存活（pid=${APP}）"
else
  echo "✗ 主进程已退出"
  FAILED=1
fi

# ④ 崩溃不应导致标签被销毁
UNEXPECTED=$(grep -ac "意外销毁" "$LOG/app.log" 2>/dev/null)
if [ "$UNEXPECTED" = "0" ]; then
  echo "✓ 没有标签被连带销毁（渲染进程崩溃不触发 on_before_close）"
else
  echo "✗ 有 ${UNEXPECTED} 个标签被连带销毁"
  FAILED=1
fi

pkill -x rust-browser 2>/dev/null
pkill -f "rust-browser-helper" 2>/dev/null
kill "$SRV" 2>/dev/null
sleep 1

echo
echo "日志目录：$LOG"
if [ "$FAILED" = "0" ]; then
  echo "DoD-3 崩溃隔离：通过"
  exit 0
fi
echo "DoD-3 崩溃隔离：未通过"
exit 1
