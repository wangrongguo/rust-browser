#!/usr/bin/env bash
# M1 退出路径验收：关窗 + 退出必须干净，不能崩。
#
# 断言三条（任一不满足即失败）：
#   1. 进程退出码 = 0（消息循环正常退出，不是被杀）
#   2. macOS 崩溃报告数量**没有增加**（use-after-free 的直接证据）
#   3. 日志里出现释放链：子浏览器 → TabSet（子视图 → 窗口）
#
# 用法：scripts/m1-exit-check.sh [标签数]
set -uo pipefail

cd "$(dirname "$0")/.."

TABS="${1:-3}"
CRASH_DIR="$HOME/Library/Logs/DiagnosticReports"
WORK="/tmp/rb-exit-check"
BIN="dist/RustBrowser.app/Contents/MacOS/rust-browser"

count_crashes() {
  # grep -c 在计数为 0 时退出码为 1，`|| echo 0` 会再输出一个 0 导致
  # 双行输出污染算术比较；grep -c 本身总会输出计数。
  ls -1 "$CRASH_DIR" 2>/dev/null | grep -ci 'rust-browser'
}

if [ ! -x "$BIN" ]; then
  echo "找不到 $BIN，先跑：cargo build -p app && cargo run -p xtask -- bundle" >&2
  exit 2
fi

BEFORE=$(count_crashes)
echo "崩溃报告基线：$BEFORE"

pkill -x rust-browser 2>/dev/null
sleep 1
rm -rf "$WORK"
mkdir -p "$WORK"

URLS=""
i=0
while [ "$i" -lt "$TABS" ]; do
  [ -n "$URLS" ] && URLS="$URLS,"
  URLS="$URLS,file://$PWD/fixtures/tab-a.html"
  i=$((i + 1))
done
URLS="${URLS#,}"

RB_DATA="$WORK" RB_MOCK_KEYCHAIN=1 RB_CLOSE_TEST=1 \
  "$BIN" --shell --tabs "$TABS" --urls "$URLS" > "$WORK/run.log" 2>&1
CODE=$?

sleep 3
AFTER=$(count_crashes)

FAILED=0

if [ "$CODE" -ne 0 ]; then
  echo "✗ 退出码 = $CODE（期望 0）"
  FAILED=1
else
  echo "✓ 退出码 = 0"
fi

if [ "$AFTER" -gt "$BEFORE" ]; then
  echo "✗ 崩溃报告 $BEFORE → ${AFTER}（新增 $((AFTER - BEFORE)) 份）"
  ls -1t "$CRASH_DIR" 2>/dev/null | grep -i 'rust-browser' | head -3
  FAILED=1
else
  echo "✓ 崩溃报告未增加（$BEFORE → ${AFTER}）"
fi

if grep -aq 'TabSet 已释放' "$WORK/run.log"; then
  echo "✓ 释放链完整："
  grep -a '释放：\|TabSet 已释放\|浏览器关闭前' "$WORK/run.log" | sed 's/^/    /'
else
  echo "✗ 日志里没有释放链（TabSet 已释放）"
  FAILED=1
fi

if [ "$FAILED" -eq 0 ]; then
  echo ""
  echo "退出路径验收通过"
else
  echo ""
  echo "退出路径验收失败，日志：$WORK/run.log"
fi
exit $FAILED
