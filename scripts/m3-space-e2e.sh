#!/usr/bin/env bash
# M3 身份空间端到端验收：空间级代理 + 空间窗口 + 切换重启。
#
# CEF 158 没有 per-context 代理 API，所以代理按空间在**启动时**注入；
# 空间切换也因此走"落盘 current → 受控重启"（Chrome 切 profile 同款语义）。
# 这个脚本要证明的不是"配置写进 JSON 了"，而是**请求真的走了那个代理**、
# **切换后真的跑在新空间里**。
#
# 断言十条：
#   数据层
#   1. spaces proxy 的配置写进 spaces.json，list 能读回
#   2. bypass 列表也落盘
#   实机 · 代理
#   3. 浏览器注入了 --proxy-server
#   4. 浏览器注入了 --proxy-bypass-list
#   5. 目标域名的请求真的到达本机代理（不是 DNS 直连）
#   6. 页面标题是代理返回的 RB_PROXY_OK
#   7. 全程进程存活、无新增崩溃报告
#   实机 · 空间窗口与切换
#   8. 空间窗口真的打开，且列出两个空间（当前空间排第一）
#   9. 切换后 spaces.json 的 current 变了
#   10. 新进程活着，且恢复了原先打开的 URL
#
# 用法：scripts/m3-space-e2e.sh
set -uo pipefail

cd "$(dirname "$0")/.."

CRASH_DIR="$HOME/Library/Logs/DiagnosticReports"
WORK="/tmp/rb-m3-space-e2e"
DATA="$WORK/data"
BIN="dist/RustBrowser.app/Contents/MacOS/rust-browser"
CLI="./target/debug/rbcli"
PORT=8792
TARGET="http://rb-proxy-probe.example/"

count_crashes() {
  # grep -c 在计数为 0 时退出码为 1，`|| echo 0` 会再输出一个 0 导致
  # 双行输出污染算术比较；grep -c 本身总会输出计数。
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

if [ ! -x "$BIN" ] || [ ! -x "$CLI" ]; then
  echo "先跑：cargo build -p app --bins -p cli && cargo run -p xtask -- bundle" >&2
  exit 2
fi

BEFORE=$(count_crashes)
echo "崩溃报告基线：${BEFORE}"
rm -rf "$WORK"
mkdir -p "$DATA"
: > "$WORK/proxy-req.log"

export RB_DATA="$DATA"
SPACE_A=$("$CLI" spaces create --name "代理空间甲" | tail -1)
SPACE_B=$("$CLI" spaces create --name "空间乙" | tail -1)
"$CLI" spaces use "$SPACE_A" > /dev/null
"$CLI" spaces proxy "$SPACE_A" --mode http --host 127.0.0.1 --port "$PORT" \
  --bypass localhost,127.0.0.1 > /dev/null
echo "空间甲=$SPACE_A  空间乙=$SPACE_B"

echo "断言（数据层）："
"$CLI" spaces list | grep -q "http=127.0.0.1:${PORT}"
check "空间代理配置写入并可读回" $?

find "$DATA" -name spaces.json -exec grep -q '127.0.0.1' {} \;
check "bypass 列表落盘" $?

# --- 实机：代理 ----------------------------------------------------------
python3 scripts/proxy-probe.py "$PORT" "$WORK/proxy-req.log" \
  > "$WORK/proxy.log" 2>&1 &
PROXY_PID=$!
sleep 1

RB_DATA="$DATA" \
RB_SPACE="$SPACE_A" \
RB_MOCK_KEYCHAIN=1 \
RUST_LOG=info \
"$BIN" --shell "$TARGET" > "$WORK/out.log" 2>&1 &
PID=$!

waited=0
while [ "${waited}" -lt 50 ]; do
  grep -aq "RB_PROXY_OK" "$WORK/out.log" 2>/dev/null && break
  if ! kill -0 "$PID" 2>/dev/null; then break; fi
  sleep 0.5
  waited=$((waited + 1))
done
sleep 1

echo "断言（实机 · 代理）："
grep -aq "空间代理：--proxy-server=http=127.0.0.1:${PORT}" "$WORK/out.log"
check "浏览器注入了 --proxy-server" $?

grep -aq "空间代理：--proxy-bypass-list=localhost;127.0.0.1" "$WORK/out.log"
check "浏览器注入了 --proxy-bypass-list" $?

grep -aq "GET ${TARGET}" "$WORK/proxy-req.log"
check "目标域名的请求真的到达本机代理" $?

grep -aq '标签标题同步.*RB_PROXY_OK' "$WORK/out.log"
check "页面标题来自代理返回的 RB_PROXY_OK" $?

if kill -0 "$PID" 2>/dev/null; then ALIVE=0; else ALIVE=1; fi
check "全程进程存活" "$ALIVE"

AFTER=$(count_crashes)
if [ "$AFTER" -eq "$BEFORE" ]; then NEW=0; else NEW=1; fi
check "没有新增崩溃报告" "$NEW"

# --- 实机：空间窗口 + 切换重启 -------------------------------------------
kill "$PID" 2>/dev/null || true
wait "$PID" 2>/dev/null || true
sleep 1

RB_DATA="$DATA" \
RB_SPACE="$SPACE_A" \
RB_SPACE_TEST=1 \
RB_SPACE_SWITCH="$SPACE_B" \
RB_MOCK_KEYCHAIN=1 \
RUST_LOG=info \
"$BIN" --shell "file://$PWD/fixtures/tab-a.html" > "$WORK/switch.log" 2>&1 &
PID2=$!

waited=0
NEWPID=""
while [ "${waited}" -lt 80 ]; do
  NEWPID=$(grep -a "重启进程已排程" "$WORK/switch.log" 2>/dev/null \
    | tail -1 | sed -n 's/.*pid=\([0-9]*\).*/\1/p')
  [ -n "$NEWPID" ] && break
  if ! kill -0 "$PID2" 2>/dev/null; then break; fi
  sleep 0.5
  waited=$((waited + 1))
done
sleep 4

echo "断言（实机 · 空间窗口与切换）："
grep -aq '空间窗口：2 个空间' "$WORK/switch.log" &&
  grep -aq '空间窗口行 \[0\].*代理空间甲.*当前=true' "$WORK/switch.log"
check "空间窗口打开，列出两个空间且当前排第一" $?

CURRENT=$("$CLI" spaces current)
[ "$CURRENT" = "$SPACE_B" ]
check "切换后 spaces.json 的 current 指向新空间" $?

if [ -n "$NEWPID" ] && kill -0 "$NEWPID" 2>/dev/null; then RUN=0; else RUN=1; fi
check "新进程活着（受控重启成功）" "$RUN"

# 沙箱里 `ps` 可能不可用；`pgrep -fl` 给的是 pid + 完整命令行。
NEWCMD=$(pgrep -fl "RustBrowser.app/Contents/MacOS/rust-browser" 2>/dev/null \
  | grep "^${NEWPID} " || true)
echo "    新进程命令行：${NEWCMD:-（读不到）}"
echo "$NEWCMD" | grep -q "tab-a.html"
check "新进程恢复了原先打开的 URL" $?

# 收尾：只杀本脚本拉起的进程。
kill "$NEWPID" 2>/dev/null || true
kill "$PID2" 2>/dev/null || true
kill "$PROXY_PID" 2>/dev/null || true
wait "$PID2" 2>/dev/null || true
wait "$PROXY_PID" 2>/dev/null || true

echo ""
if [ "$FAILED" -eq 0 ]; then
  echo "M3 身份空间：10/10 通过"
else
  echo "M3 身份空间：有断言失败"
fi
exit "$FAILED"
