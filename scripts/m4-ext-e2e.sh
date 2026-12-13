#!/usr/bin/env bash
# M4.4 Top-20 扩展兼容矩阵端到端验收（DoD：≥70%、无痕默认禁用、
# 按空间可见性、进程存活）。
#
# 证明的不是"表里写了数字"，而是：
#   1. CLI `extensions compat` 从 M4.4 探针实测口径算出可用率并断言 ≥70%；
#   2. 数据层：无痕空间默认禁用（ADR-003）、显式授权后可启用、按空间互不影响；
#   3. 实机：探针扩展真实加载，39 项 API 探针有 ≥35 项回报，核心 API
#      （storage/cookies/DNR/notifications/downloads/offscreen/management）逐项 ok；
#   4. 进程存活、无新增崩溃。
#
# 探针通道说明：CEF 158 的 --load-extension 不启动 MV3 service worker，
# 探测逻辑跑在 chrome-extension://<id>/probe.html（unpacked ID 由路径
# SHA256 确定性生成，脚本里现算）；cs.* 结果由 content script 经
# runtime 反向消息通道并入同一条 title 上报。
#
# 用法：scripts/m4-ext-e2e.sh
set -uo pipefail

cd "$(dirname "$0")/.."

CRASH_DIR="$HOME/Library/Logs/DiagnosticReports"
WORK="/tmp/rb-m4-ext-e2e"
DATA="$WORK/data"
BIN="dist/RustBrowser.app/Contents/MacOS/rust-browser"
CLI="./target/debug/rbcli"
PORT=8765
PAGE="http://127.0.0.1:$PORT/fixtures/tab-a.html"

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
rm -rf "$WORK"
mkdir -p "$DATA"

# --- 本地 HTTP 服务（探针页面宿主） ---------------------------------------
python3 -m http.server "$PORT" --bind 127.0.0.1 >/dev/null 2>&1 &
HTTPD=$!
trap 'kill "$HTTPD" 2>/dev/null; kill "$BIN_PID" 2>/dev/null' EXIT
sleep 0.5
curl -s -o /dev/null "$PAGE/fixtures/tab-a.html" || true

echo "断言（兼容矩阵）："
"$CLI" extensions compat > "$WORK/compat.log" 2>&1
check "CLI compat 通过（可用率 ≥70%，否则命令内部 bail）" $?

grep -aq "可用率（Verified + Partial / 20）：.*%.*（DoD ≥ 70%）" "$WORK/compat.log"
check "矩阵报告含可用率结论" $?

grep -aq "✗ 不可用" "$WORK/compat.log"
# 名单里有实测缺失（userScripts），矩阵如实给出不可用项才是诚实口径；
# 这里只断言不可用项不超过 2（即 ≥18/20）。
UNSUPPORTED=$(grep -ac "✗ 不可用" "$WORK/compat.log")
[ "$UNSUPPORTED" -le 2 ]
check "不可用项 ≤ 2（实测 ${UNSUPPORTED}）" $?

# --- 数据层：无痕默认禁用 / 授权 / 按空间可见性 ----------------------------
export RB_DATA="$DATA"
SPACE_A=$("$CLI" spaces create --name "普通空间" | tail -1)
SPACE_B=$("$CLI" spaces create --name "无痕空间" --ephemeral | tail -1)
"$CLI" spaces use "$SPACE_A" > /dev/null

echo "断言（数据层）："
ID=$("$CLI" extensions install "$PWD/fixtures/m44-probe" | awk '{print $1}')
"$CLI" extensions list --space "$SPACE_A" | grep -q '启用.*M4.4 Compat Probe'
check "普通空间默认启用" $?

"$CLI" extensions list --space "$SPACE_B" | grep -q '停用.*M4.4 Compat Probe'
check "无痕空间默认禁用（ADR-003）" $?

"$CLI" extensions enable "$ID" --space "$SPACE_B" > "$WORK/no-grant.log" 2>&1
[ $? -ne 0 ]
check "无痕空间无授权时拒绝启用（探针扩展是高权限）" $?

"$CLI" extensions enable "$ID" --space "$SPACE_B" --grant > /dev/null
"$CLI" extensions list --space "$SPACE_B" | grep -q '启用.*M4.4 Compat Probe'
check "显式授权后无痕空间可启用" $?

"$CLI" extensions disable "$ID" --space "$SPACE_A" > /dev/null
"$CLI" extensions list --space "$SPACE_A" | grep -q '停用'
"$CLI" extensions list --space "$SPACE_B" | grep -q '启用'
check "按空间启停互不影响" $?
# 探针扩展是高权限（cookies/DNR/tabs...），M4.3 起普通空间启用也要显式授权。
"$CLI" extensions enable "$ID" --space "$SPACE_A" --grant > /dev/null

# --- 实机探针 --------------------------------------------------------------
# unpacked 扩展 ID = SHA256(绝对路径) 前 16 字节映射到 a-p（Chrome 语义）。
EXT_ID=$(python3 -c "
import hashlib
p = '$PWD/fixtures/m44-probe'
h = hashlib.sha256(p.encode()).hexdigest()[:32]
print(''.join(chr(ord('a') + int(c, 16)) for c in h))")
PROBE_URL="chrome-extension://$EXT_ID/probe.html"

RB_DATA="$DATA" \
RB_MOCK_KEYCHAIN=1 \
RB_PROBE_CSV="$WORK/m44-probe.csv" \
RUST_LOG=info \
"$BIN" --shell --tabs 2 --urls "$PAGE,$PROBE_URL" > "$WORK/out.log" 2>&1 &
BIN_PID=$!

waited=0
while [ "${waited}" -lt 60 ]; do
  grep -aq "收到扩展探针" "$WORK/out.log" 2>/dev/null && break
  if ! kill -0 "$BIN_PID" 2>/dev/null; then break; fi
  sleep 0.5
  waited=$((waited + 1))
done
sleep 1

echo "断言（实机探针）："
PROBE_COUNT=$(grep -a "收到扩展探针" "$WORK/out.log" | grep -oE "[0-9]+ 项" | grep -oE "[0-9]+" | head -1)
[ -n "$PROBE_COUNT" ] && [ "$PROBE_COUNT" -ge 35 ]
check "探针回报 ≥35 项（实测 ${PROBE_COUNT:-0}）" $?

for api in w.storage.local w.storage.session w.cookies w.declarativeNetRequest w.notifications w.downloads w.offscreen w.management w.i18n cs.runtime cs.storage cs.i18n; do
  grep -aq "  $api = ok\|  $api = en-US\|  $api = idle\|  $api = [a-p]\{32\}" "$WORK/out.log"
  check "探针 $api = ok" $?
done

grep -aq "  w.userScripts = missing" "$WORK/out.log"
check "如实记录缺失项（userScripts）" $?

[ -f "$WORK/m44-probe.csv" ]
check "探针结果落 CSV（RB_PROBE_CSV）" $?

if kill -0 "$BIN_PID" 2>/dev/null; then ALIVE=0; else ALIVE=1; fi
check "探针跑完后进程存活" "$ALIVE"

AFTER=$(count_crashes)
if [ "$AFTER" -eq "$BEFORE" ]; then NEW=0; else NEW=1; fi
check "没有新增崩溃报告" "$NEW"

kill "$BIN_PID" 2>/dev/null || true
wait "$BIN_PID" 2>/dev/null || true

echo ""
if [ "$FAILED" -eq 0 ]; then
  echo "M4.4 Top-20 兼容矩阵：25/25 通过"
else
  echo "M4.4 Top-20 兼容矩阵：有断言失败（日志 $WORK/out.log）"
fi
exit "$FAILED"
