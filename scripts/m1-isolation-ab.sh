#!/usr/bin/env bash
# M1.9 崩溃隔离 A/B 验收（对应《路线图-未完成项清单》乙档「子浏览器崩溃隔离」）。
#
# 要证明两件事：
#   ① 隔离：不同 request context 的浏览器**不会被托管到同一渲染进程**
#      （CEF 官方语义，见 cef_request_context.h）。
#      证据 = 同站多标签时，Chromium 实际起的 renderer 进程数。
#   ② 没破坏共享：派生用的是 CreateContextShared，**存储仍共享**，
#      cookie 应在标签间互通（保持 Chrome 语义）。
#      证据 = 服务端看到的 Cookie 请求头。
#
# 用法：bash scripts/m1-isolation-ab.sh [端口]
set -uo pipefail

cd "$(dirname "$0")/.."

PORT="${1:-8766}"
BIN="dist/RustBrowser.app/Contents/MacOS/rust-browser"
SERVER="scripts/cookie-server.py"
LOG="/tmp/rb-isolation-ab"

if [ ! -x "$BIN" ]; then
  echo "找不到 ${BIN}，先跑：cargo build -p app && cargo run -p xtask -- bundle" >&2
  exit 2
fi

cleanup() {
  pkill -x rust-browser 2>/dev/null
  pkill -f "rust-browser-helper" 2>/dev/null
  pkill -f "cookie-server.py" 2>/dev/null
}
trap cleanup EXIT

rm -rf "$LOG"
mkdir -p "$LOG"

count_renderers() {
  pgrep -f "rust-browser-helper --type=renderer" 2>/dev/null | wc -l | tr -d ' '
}

# 跑一轮：$1 = 模式标签（isolated/shared），$2 = 额外环境变量
run_round() {
  local mode="$1"; shift
  local work="$LOG/$mode"
  mkdir -p "$work"

  pkill -x rust-browser 2>/dev/null
  pkill -f "rust-browser-helper" 2>/dev/null
  sleep 1

  : > "$LOG/server-$mode.log"
  python3 "$SERVER" "$PORT" > "$LOG/server-$mode.log" 2>&1 &
  local srv_pid=$!
  sleep 1.5

  env "$@" RB_DATA="$work" RB_MOCK_KEYCHAIN=1 \
    "$BIN" --shell --tabs 3 \
    --urls "http://127.0.0.1:$PORT/set,http://127.0.0.1:$PORT/set,http://127.0.0.1:$PORT/echo" \
    > "$work/run.log" 2>&1 &
  local app_pid=$!

  sleep 12

  local renderers
  renderers="$(count_renderers)"
  echo "── 模式：$mode"
  echo "   renderer 进程数：$renderers"
  grep -a "上下文隔离自检" "$work/run.log" | tail -1 | sed 's/^.*cef_shell: /   隔离自检：/'
  echo "   服务端看到的 Cookie："
  grep -a "^\[" "$LOG/server-$mode.log" | sed 's/^/     /'

  pkill -x rust-browser 2>/dev/null
  pkill -f "rust-browser-helper" 2>/dev/null
  kill "$srv_pid" 2>/dev/null
  wait "$app_pid" 2>/dev/null
  sleep 1
}

echo "=== M1.9 崩溃隔离 A/B 验收 ==="
run_round isolated RB_X=1
run_round shared RB_SHARED_CONTEXT=1

echo
echo "=== 结论 ==="
echo "isolated 的 renderer 数应 > shared（同站标签不再共用渲染进程）；"
echo "两种模式下服务端都应看到 Cookie 互通（存储共享没被破坏）。"
echo "日志目录：$LOG"
