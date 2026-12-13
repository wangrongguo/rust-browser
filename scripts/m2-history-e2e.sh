#!/usr/bin/env bash
# M2.2 历史按空间（ADR-002）端到端验收。
#
# **这个脚本要证明的是"隔离"，不是"有历史"**：
# 开发文档 ADR-002 的原话是「A 空间访问的 URL 不出现在 B 空间历史列表；
# "全部历史"视图能显示且带空间色标」，§10 的用例还补了一条
# 「禁止无 space_id 的写入路径」。
#
# 断言九条（任一不满足即失败）：
#   数据层（CLI 驱动）
#   1. 空间 A 写入的 URL 不出现在空间 B 的列表里
#   2. 空间 B 的列表里也只有自己的那条
#   3. "全部历史"聚合视图能同时看到两条，且带空间归属
#   4. 历史库落在 spaces/<space_id>/history.db（不是全局单库）
#   5. 把 A 的库文件放到 B 的目录里 → 用 B 的身份打开被**拒绝**
#   实机（真实浏览器）
#   6. 浏览器访问的页面真的进了当前空间的历史库
#   7. 历史窗口真的打开了，列表里有那条记录
#   8. 跑完浏览器还活着、且没有新增 macOS 崩溃报告
#   9. 无痕空间不写历史（D8）
#
# 用法：scripts/m2-history-e2e.sh
set -uo pipefail

cd "$(dirname "$0")/.."

CRASH_DIR="$HOME/Library/Logs/DiagnosticReports"
WORK="/tmp/rb-m2-history-e2e"
DATA="$WORK/data"
BIN="dist/RustBrowser.app/Contents/MacOS/rust-browser"
CLI="./target/debug/rbcli"
URL_A="https://space-a.example/page"
URL_B="https://space-b.example/page"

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

if [ ! -x "$CLI" ]; then
  echo "找不到 ${CLI}，先跑：cargo build -p cli" >&2
  exit 2
fi
if [ ! -x "$BIN" ]; then
  echo "找不到 ${BIN}，先跑：cargo build -p app && cargo run -p xtask -- bundle" >&2
  exit 2
fi

BEFORE=$(count_crashes)
echo "崩溃报告基线：${BEFORE}"

rm -rf "$WORK"
mkdir -p "$DATA"

export RB_DATA="$DATA"

# --- 准备两个空间 -------------------------------------------------------
SPACE_A=$("$CLI" spaces create --name "空间甲" | tail -1)
SPACE_B=$("$CLI" spaces create --name "空间乙" | tail -1)
SPACE_E=$("$CLI" spaces create --name "无痕丙" --ephemeral | tail -1)
echo "空间甲=${SPACE_A} 空间乙=${SPACE_B} 无痕丙=${SPACE_E}"

# --- 数据层 -------------------------------------------------------------
"$CLI" history record "$URL_A" --space "$SPACE_A" --title "甲的页面" > /dev/null
"$CLI" history record "$URL_B" --space "$SPACE_B" --title "乙的页面" > /dev/null

LIST_A=$("$CLI" history list --space "$SPACE_A")
LIST_B=$("$CLI" history list --space "$SPACE_B")
LIST_ALL=$("$CLI" history list --all)

echo "断言（数据层）："

echo "$LIST_A" | grep -q "$URL_A"
check "空间甲的列表里有甲的 URL" $?

echo "$LIST_A" | grep -q "$URL_B"
if [ $? -ne 0 ]; then MIS=0; else MIS=1; fi
check "空间甲的列表里**没有**乙的 URL（隔离）" "$MIS"

echo "$LIST_B" | grep -q "$URL_B"
check "空间乙的列表里有乙的 URL" $?

echo "$LIST_B" | grep -q "$URL_A"
if [ $? -ne 0 ]; then MIS=0; else MIS=1; fi
check "空间乙的列表里**没有**甲的 URL（隔离）" "$MIS"

echo "$LIST_ALL" | grep -q "$URL_A" && echo "$LIST_ALL" | grep -q "$URL_B"
check "聚合视图能同时看到两条（全部历史）" $?

echo "$LIST_ALL" | grep -q "空间甲" && echo "$LIST_ALL" | grep -q "空间乙"
check "聚合视图带空间归属（色标对应的名字）" $?

DB_A="$DATA/spaces/$SPACE_A/history.db"
DB_B="$DATA/spaces/$SPACE_B/history.db"
[ -f "$DB_A" ] && [ -f "$DB_B" ]
check "历史库落在 spaces/<space_id>/history.db" $?

# 库与空间绑定：把 A 的库文件放到 B 的目录里，用 B 的身份打开必须被拒。
cp "$DB_B" "$WORK/db_b.bak"
cp "$DB_A" "$DB_B"
"$CLI" history list --space "$SPACE_B" > "$WORK/bind.log" 2>&1
if [ $? -ne 0 ] && grep -q "已绑定空间" "$WORK/bind.log"; then BOUND=0; else BOUND=1; fi
check "库文件放错目录会被拒绝（禁止无 space_id 的写入路径）" "$BOUND"
cp "$WORK/db_b.bak" "$DB_B"

# --- 实机 ---------------------------------------------------------------
echo ""
echo "启动浏览器（历史验收剧本）…"
FIXTURE="file://$PWD/fixtures/tab-a.html"
RB_DATA="$DATA" \
RB_SPACE="$SPACE_A" \
RB_HISTORY_TEST=1 \
RUST_LOG=info \
"$BIN" --shell "$FIXTURE" > "$WORK/out.log" 2>&1 &
PID=$!

waited=0
while [ "${waited}" -lt 40 ]; do
  grep -aq "历史窗口：" "$WORK/out.log" 2>/dev/null && break
  if ! kill -0 "$PID" 2>/dev/null; then
    break
  fi
  sleep 0.5
  waited=$((waited + 1))
done
sleep 1

echo "断言（实机）："

grep -aq "历史：已记录 .*tab-a.html" "$WORK/out.log"
check "浏览器访问的页面写进了当前空间的历史库" $?

grep -aq "历史窗口：[0-9]* 条" "$WORK/out.log"
check "历史窗口真的打开了（列表有条目）" $?

"$CLI" history list --space "$SPACE_A" | grep -q "tab-a.html"
check "落盘的历史库里能查到那条访问" $?

if kill -0 "$PID" 2>/dev/null; then
  ALIVE=0
else
  ALIVE=1
fi
check "跑完浏览器还活着" "$ALIVE"

AFTER=$(count_crashes)
if [ "$AFTER" -eq "$BEFORE" ]; then
  NEW=0
else
  NEW=1
fi
check "没有新增 macOS 崩溃报告（${BEFORE} → ${AFTER}）" "$NEW"

kill "$PID" 2>/dev/null
wait "$PID" 2>/dev/null

# 无痕空间不写历史（D8）。
RB_SPACE="$SPACE_E" \
RUST_LOG=info \
"$BIN" --shell "$FIXTURE" > "$WORK/out-ephemeral.log" 2>&1 &
PID2=$!
sleep 12
kill "$PID2" 2>/dev/null
wait "$PID2" 2>/dev/null

EPHEMERAL_COUNT=$("$CLI" history list --space "$SPACE_E" | grep -c "tab-a.html" || true)
if [ "${EPHEMERAL_COUNT:-0}" = "0" ]; then EPH=0; else EPH=1; fi
check "无痕空间不写历史（D8）" "$EPH"

if [ "$FAILED" = "0" ]; then
  echo ""
  echo "M2.2 历史按空间端到端验收：全部通过 ✓"
  rm -rf "$WORK"
  exit 0
fi

echo ""
echo "M2.2 历史按空间端到端验收：失败 ✗（日志见 ${WORK}/out.log）"
exit 1
