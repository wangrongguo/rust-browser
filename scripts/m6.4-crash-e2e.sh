#!/usr/bin/env bash
# M6.4 崩溃上报端到端验收（.ips 方案）。
#
# 证明的是 DoD 全链，不是"函数能跑"：
#   1. 渲染进程真崩溃（RB_CRASH_SELF_ABORT：3 秒后 abort，走系统 ReportCrash）
#      → DiagnosticReports 出现新的 rust-browser*.ips；
#   2. 重启 app（opt-in：RB_CRASH_UPLOAD=1）→ 启动扫描 → POST 到自建上报端；
#   3. 上报端解析崩溃签名（procName | exception | signal | termination）
#      并按 (version, sha256) **去重落盘**；重复上传计数不涨；
#   4. 上传成功后本地归档副本 crashes/uploaded/（hash 命名 + uploaded.log 清单）；
#   5. 日报（GET /summary）列出 Top 崩溃签名。
#
# 背景：CEF 158 macOS 的 crash_reporter.cfg 方案实测会把浏览器打瘫
# （network/GPU 崩溃重启循环），故走系统级 ReportCrash，证据见 M6.4 笔记。
#
# 用法：bash scripts/m6.4-crash-e2e.sh
set -uo pipefail

cd "$(dirname "$0")/.."

BIN="dist/RustBrowser.app/Contents/MacOS/rust-browser"
WORK="/tmp/rb-m64-crash-e2e"
CRASH_DIR="$HOME/Library/Logs/DiagnosticReports"
CRASH_PORT=8779

FAILED=0
check() {
  if [ "$2" = "0" ]; then
    echo "  ✓ $1"
  else
    echo "  ✗ $1"
    FAILED=1
  fi
}

count_report_files() {
  ls -1 "$CRASH_DIR" 2>/dev/null | grep -ci "^rust-browser.*\.ips$"
}

cleanup() {
  pkill -x rust-browser 2>/dev/null
  pkill -f "rust-browser-helper" 2>/dev/null
  pkill -f "crash-upload-server.py" 2>/dev/null
}
trap cleanup EXIT

if [ ! -x "$BIN" ]; then
  echo "找不到 $BIN，先跑：cargo build -p app --bins && cargo run -p xtask -- bundle" >&2
  exit 2
fi

cleanup
rm -rf "$WORK"
mkdir -p "$WORK/store" "$WORK/data" "$WORK/data2"
sleep 1

# 上报端
python3 scripts/crash-upload-server.py "$CRASH_PORT" "$WORK/store" > "$WORK/server.log" 2>&1 &
SRV=$!
sleep 1.5

# ── 第 1 轮：渲染进程 3 秒后自崩（abort → 系统 ReportCrash）────────────
echo "· 第 1 轮：触发渲染进程崩溃"
BEFORE_IPS=$(count_report_files)
RB_DATA="$WORK/data" RB_MOCK_KEYCHAIN=1 \
RB_CRASH_SELF_ABORT=1 \
  "$BIN" --shell --tabs 1 --urls "http://127.0.0.1:8123/alive" \
  > "$WORK/app1.log" 2>&1 &
APP1=$!
sleep 15
pkill -x rust-browser 2>/dev/null
pkill -f "rust-browser-helper" 2>/dev/null
wait "$APP1" 2>/dev/null
sleep 2

AFTER_IPS=$(count_report_files)
check "DiagnosticReports 新增 rust-browser*.ips（before=${BEFORE_IPS} after=${AFTER_IPS}）" \
  "$([ "$AFTER_IPS" -gt "$BEFORE_IPS" ]; echo $?)"

# ── 第 2 轮：重启 app → 启动扫描 → 上传 .ips ─────────────────────────
echo "· 第 2 轮：重启触发上传"
RB_DATA="$WORK/data" RB_MOCK_KEYCHAIN=1 \
RB_CRASH_UPLOAD=1 RB_CRASH_URL="http://127.0.0.1:${CRASH_PORT}/upload" \
  "$BIN" --shell --tabs 1 --urls "about:blank" \
  > "$WORK/app2.log" 2>&1 &
APP2=$!
sleep 10
pkill -x rust-browser 2>/dev/null
pkill -f "rust-browser-helper" 2>/dev/null
wait "$APP2" 2>/dev/null
sleep 1

RECEIVED=$(grep -c '"duplicate": false' "$WORK/store/received.log" 2>/dev/null || true)
RECEIVED=${RECEIVED:-0}
check "上报端收到首次上报（≥1）" "$([ "$RECEIVED" -ge 1 ]; echo $?)"

UPLOADED=$(find "$WORK/data/crashes/uploaded" -name "*.ips" 2>/dev/null | wc -l | tr -d ' ')
check "报告已本地归档 crashes/uploaded/（≥1）" "$([ "${UPLOADED:-0}" -ge 1 ]; echo $?)"

grep -q '"signature": "rust-browser' "$WORK/store/received.log" 2>/dev/null
check "received.log 记录了解析出的崩溃签名" $?
grep -q '"version": "0\.' "$WORK/store/received.log" 2>/dev/null
check "received.log 记录了版本号" $?

# ── 去重：同一份报告再传两次，落盘不涨、日报计数涨 ──────────────────
echo "· 去重验证：同一报告重传两次"
DUP_FILE=$(find "$WORK/data/crashes/uploaded" -name "*.ips" 2>/dev/null | head -1)
BEFORE_TOTAL=$(grep -c '"hash"' "$WORK/store/received.log" 2>/dev/null || echo 0)
if [ -n "$DUP_FILE" ] && [ -f "$DUP_FILE" ]; then
  HASH=$(shasum -a 256 "$DUP_FILE" | awk '{print $1}')
  curl -s -X POST --data-binary @"$DUP_FILE" \
    -H "Content-Type: application/octet-stream" \
    -H "X-RB-Version: 0.1.0" -H "X-RB-Dump-Hash: $HASH" \
    "http://127.0.0.1:${CRASH_PORT}/upload" > /dev/null
  curl -s -X POST --data-binary @"$DUP_FILE" \
    -H "Content-Type: application/octet-stream" \
    -H "X-RB-Version: 0.1.0" -H "X-RB-Dump-Hash: $HASH" \
    "http://127.0.0.1:${CRASH_PORT}/upload" > /dev/null
  sleep 0.5
  AFTER_TOTAL=$(grep -c '"hash"' "$WORK/store/received.log" 2>/dev/null || echo 0)
  check "两次重传都被接收并记日志（+2 条）" "$([ "$AFTER_TOTAL" -eq $((BEFORE_TOTAL + 2)) ]; echo $?)"
  DUP_MARKED=$(grep -c '"duplicate": true' "$WORK/store/received.log" 2>/dev/null || echo 0)
  check "重传被标记 duplicate（≥2）" "$([ "$DUP_MARKED" -ge 2 ]; echo $?)"
  STORE_COUNT=$(find "$WORK/store" -name "${HASH}.ips" 2>/dev/null | wc -l | tr -d ' ')
  check "落盘去重：同一 hash 只存一份（=1）" "$([ "$STORE_COUNT" = "1" ]; echo $?)"
  SUMMARY=$(curl -s "http://127.0.0.1:${CRASH_PORT}/summary")
  echo "$SUMMARY" | grep -q "Top 崩溃签名"
  check "日报含 Top 崩溃签名段" $?
  echo "$SUMMARY" | sed 's/^/    /' | head -12
else
  check "有归档报告可用于去重测试" 1
fi

kill "$SRV" 2>/dev/null
rm -rf "$WORK"

echo
if [ "$FAILED" = "0" ]; then
  echo "M6.4 崩溃上报 e2e：全部通过"
  exit 0
fi
echo "M6.4 崩溃上报 e2e：存在失败项"
exit 1
