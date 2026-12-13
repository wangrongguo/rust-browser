#!/usr/bin/env bash
# M4.1 扩展管理窗口端到端验收。
#
# 证明的不是"JSON 里写了字段"，而是：
#   1. 数据层：安装 / 按空间启停 / 无痕默认禁用且需显式授权 / 卸载；
#   2. 实机：按当前空间的启用状态注入 --load-extension；
#   3. 实机：顶栏入口能真的打开扩展窗口，列表里看得到刚装的扩展。
#
# CEF 158 没有热加载 API，所以启停的语义是"改清单，下次启动生效"；
# 这条约束在窗口底部明示，验收脚本只断言启动时的注入与窗口内容。
#
# 用法：scripts/m4-ext-window-e2e.sh
set -uo pipefail

cd "$(dirname "$0")/.."

CRASH_DIR="$HOME/Library/Logs/DiagnosticReports"
WORK="/tmp/rb-m4-ext-window-e2e"
DATA="$WORK/data"
BIN="dist/RustBrowser.app/Contents/MacOS/rust-browser"
CLI="./target/debug/rbcli"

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
mkdir -p "$DATA/ext-demo" "$DATA/ext-temp" "$DATA/ext-ui"
# M4.3 起高权限扩展在普通空间启用也要显式授权；这个剧本测的是"普通空间
# 直接启停"的原语义，所以用低风险权限（storage）。
cat > "$DATA/ext-demo/manifest.json" <<'JSON'
{"manifest_version":3,"name":"M4 Test Extension","version":"1.2.3","permissions":["storage"]}
JSON
cat > "$DATA/ext-temp/manifest.json" <<'JSON'
{"manifest_version":3,"name":"Temp Extension","version":"0.1","permissions":[]}
JSON
# UI「安装目录…」按钮验收用的目录：走 UI 链路（按钮 → 面板 → install_unpacked）。
cat > "$DATA/ext-ui/manifest.json" <<'JSON'
{"manifest_version":3,"name":"UI Dir Extension","version":"2.0","permissions":["storage"]}
JSON

export RB_DATA="$DATA"
SPACE_A=$("$CLI" spaces create --name "普通空间" | tail -1)
SPACE_B=$("$CLI" spaces create --name "无痕空间" --ephemeral | tail -1)
"$CLI" spaces use "$SPACE_A" > /dev/null

echo "断言（数据层）："
ID=$("$CLI" extensions install "$DATA/ext-demo" | awk '{print $1}')
[ -n "$ID" ] && grep -q 'M4 Test Extension' "$DATA/global/extensions.json"
check "安装未打包扩展并落盘到 extensions.json" $?

"$CLI" extensions list --space "$SPACE_A" | grep -q '启用.*M4 Test Extension'
check "普通空间默认启用" $?

"$CLI" extensions list --space "$SPACE_B" | grep -q '停用.*M4 Test Extension'
check "无痕空间默认禁用（ADR-003）" $?

"$CLI" extensions enable "$ID" --space "$SPACE_B" > "$WORK/no-grant.log" 2>&1
[ $? -ne 0 ]
check "无痕空间无授权时拒绝启用" $?

"$CLI" extensions enable "$ID" --space "$SPACE_B" --grant > /dev/null
"$CLI" extensions list --space "$SPACE_B" | grep -q '启用.*M4 Test Extension'
check "显式授权后无痕空间可启用" $?

"$CLI" extensions disable "$ID" --space "$SPACE_A" > /dev/null
"$CLI" extensions list --space "$SPACE_A" | grep -q '停用.*M4 Test Extension'
check "普通空间可停用（按空间状态互不影响）" $?
"$CLI" extensions enable "$ID" --space "$SPACE_A" > /dev/null

TEMP_ID=$("$CLI" extensions install "$DATA/ext-temp" | awk '{print $1}')
"$CLI" extensions uninstall "$TEMP_ID" > /dev/null
"$CLI" extensions list --all | grep -q 'Temp Extension'
[ $? -ne 0 ]
check "卸载后所有空间都看不到" $?

# --- 实机 ---------------------------------------------------------------
RB_DATA="$DATA" \
RB_SPACE="$SPACE_A" \
RB_EXT_TEST=1 \
RB_EXT_INSTALL_DIR="$DATA/ext-ui" \
RB_MOCK_KEYCHAIN=1 \
RUST_LOG=info \
"$BIN" --shell "file://$PWD/fixtures/tab-a.html" > "$WORK/out.log" 2>&1 &
PID=$!

waited=0
while [ "${waited}" -lt 60 ]; do
  grep -aq "扩展窗口：" "$WORK/out.log" 2>/dev/null && break
  if ! kill -0 "$PID" 2>/dev/null; then break; fi
  sleep 0.5
  waited=$((waited + 1))
done
sleep 1

echo "断言（实机）："
grep -aq "已按空间注入 --load-extension=.*ext-demo" "$WORK/out.log"
check "按当前空间注入 --load-extension" $?

grep -aq "扩展窗口：1 个扩展" "$WORK/out.log"
check "扩展窗口真实打开且列出 1 个扩展" $?

grep -aq "扩展窗口行 \[0\] M4 Test Extension v1.2.3" "$WORK/out.log"
check "窗口行显示名称 / 版本 / 状态" $?

RE=$(grep -a "已按空间注入 --load-extension" "$WORK/out.log" | tail -1)
echo "$RE" | grep -q 'ext-demo' && ! echo "$RE" | grep -q 'ext-temp'
check "已卸载的扩展不会注入" $?

# UI「安装目录…」按钮链路（6.5s 剧本触发，面板选中结果由 RB_EXT_INSTALL_DIR 模拟）：
grep -aq "M4.1 目录安装剧本已排程" "$WORK/out.log"
check "目录安装剧本排程" $?

# 剧本 6.5s 才执行安装，等登记与窗口重开日志落盘。
ui_wait=0
while [ "${ui_wait}" -lt 20 ]; do
  grep -aq "扩展窗口：2 个扩展" "$WORK/out.log" 2>/dev/null && break
  if ! kill -0 "$PID" 2>/dev/null; then break; fi
  sleep 0.5
  ui_wait=$((ui_wait + 1))
done

grep -aq "扩展已登记：UI Dir Extension" "$WORK/out.log"
check "UI「安装目录…」真实安装目录扩展" $?

grep -aq "扩展窗口：2 个扩展" "$WORK/out.log"
check "安装后窗口刷新显示 2 个扩展" $?

echo "$RE" | grep -q 'ext-ui'
[ $? -ne 0 ]
check "刚装的目录扩展本次启动不注入（无热加载语义）" $?

if kill -0 "$PID" 2>/dev/null; then ALIVE=0; else ALIVE=1; fi
check "打开扩展窗口后进程存活" "$ALIVE"

AFTER=$(count_crashes)
if [ "$AFTER" -eq "$BEFORE" ]; then NEW=0; else NEW=1; fi
check "没有新增崩溃报告" "$NEW"

kill "$PID" 2>/dev/null || true
wait "$PID" 2>/dev/null || true

echo ""
if [ "$FAILED" -eq 0 ]; then
  echo "M4.1 扩展管理窗口：17/17 通过"
else
  echo "M4.1 扩展管理窗口：有断言失败（日志 $WORK/out.log）"
fi
exit "$FAILED"
