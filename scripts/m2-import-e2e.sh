#!/usr/bin/env bash
# M2.1.1 导入向导端到端验收：点「导入」→ 面板里选中一个 Chrome 书签文件 →
# 真的导入 → 书签栏出现导入的条目。
#
# **这个脚本要防的是一次真崩溃**：M2.1 的验收过程中，开文件选择框会让进程
# 以 SIGTRAP（退出码 133）崩掉——原因是在 AppKit **鼠标抬起的路由栈内**
# 启动 `NSOpenPanel` 的模态会话，`runModal` 会立刻返回 OK（面板却还显示着），
# 随后从一个状态不一致的面板读 `URLs`，对它发 `objectAtIndex:` →
# `NSInvalidArgumentException` → 未捕获的 ObjC 异常 → SIGTRAP。
#
# 断言五条（任一不满足即失败）：
#   1. 日志出现"导入书签：<文件> → 网址 N 条"——说明真的导入了
#   2. 日志出现"导入后书签栏条目数=2"——说明导入结果上了界面
#   3. 跑完浏览器**还活着**（崩了会被这条抓住）
#   4. 全程**没有新增** macOS 崩溃报告
#   5. 落盘的书签库 checksum 自洽（`rbcli bookmarks verify` 通过）
#
# 怎么让脚本可重复：面板会记住"上次打开的位置"（存在 app 的偏好域里），
# 那个位置由用户的历史决定，自动化就没法稳定复现。所以用
# `cargo xtask panel-remember <目录>` 把它预置成一个**只含一个文件**的目录——
# 面板打开时必然选中那唯一的文件。
#
# 用法：scripts/m2-import-e2e.sh
set -uo pipefail

cd "$(dirname "$0")/.."

CRASH_DIR="$HOME/Library/Logs/DiagnosticReports"
WORK="/tmp/rb-m2-e2e"
BIN="dist/RustBrowser.app/Contents/MacOS/rust-browser"
SEL="$WORK/sel"

count_crashes() {
  # grep -c 在计数为 0 时退出码为 1，`|| echo 0` 会再输出一个 0 导致
  # 双行输出污染算术比较；grep -c 本身总会输出计数。
  ls -1 "$CRASH_DIR" 2>/dev/null | grep -ci 'rust-browser'
}

if [ ! -x "$BIN" ]; then
  echo "找不到 ${BIN}，先跑：cargo build -p app && cargo run -p xtask -- bundle" >&2
  exit 2
fi

BEFORE=$(count_crashes)
echo "崩溃报告基线：${BEFORE}"

rm -rf "$WORK"
mkdir -p "$SEL" "$WORK/data"

# 一个最小的 Chrome Bookmarks 文件（1 个文件夹 + 1 个网址）。
python3 - "$SEL/test_chrome.json" <<'PY'
import json, sys
b = {"checksum": "", "roots": {
  "bookmark_bar": {"children": [
      {"children": [], "date_added": "13300000000000000", "guid": "gf1",
       "id": "1", "name": "导入组A", "type": "folder"},
      {"date_added": "13300000000000000", "guid": "g2", "id": "2",
       "name": "站点甲", "type": "url", "url": "https://jia.example/"}],
   "date_added": "0", "date_modified": "0", "guid": "bookmark_bar",
   "id": "1", "name": "书签栏", "type": "folder"},
  "other": {"children": [], "date_added": "0", "date_modified": "0",
            "guid": "other", "id": "2", "name": "其他书签", "type": "folder"},
  "synced": {"children": [], "date_added": "0", "date_modified": "0",
             "guid": "synced", "id": "3", "name": "移动设备书签", "type": "folder"}},
  "version": 1}
json.dump(b, open(sys.argv[1], "w", encoding="utf-8"), ensure_ascii=False, indent=2)
PY

# 让文件选择框确定地开在这个只含一个文件的目录里。
cargo run -q -p xtask -- panel-remember "$SEL" || exit 2

echo "启动浏览器（导入验收剧本）…"
RB_DATA="$WORK/data" \
RB_IMPORT_TEST=1 \
RB_IMPORT_PATH="$SEL/test_chrome.json" \
RUST_LOG=info \
"$BIN" --shell about:blank > "$WORK/out.log" 2>&1 &
PID=$!

# 等导入完成（或超时）。
waited=0
while [ "${waited}" -lt 150 ]; do
  grep -aq "导入后书签栏条目数" "$WORK/out.log" 2>/dev/null && break
  if ! kill -0 "$PID" 2>/dev/null; then
    break
  fi
  sleep 0.5
  waited=$((waited + 1))
done

# 再等一会儿，让可能迟到的日志落盘。
sleep 1

FAILED=0
check() {
  if [ "$2" = "0" ]; then
    echo "  ✓ $1"
  else
    echo "  ✗ $1"
    FAILED=1
  fi
}

echo "断言："
grep -aq "导入书签：.*→ 网址 1 条、文件夹 1 个" "$WORK/out.log"
check "导入真的执行了（网址 1 条、文件夹 1 个）" $?

grep -aq "导入后书签栏条目数=2" "$WORK/out.log"
check "导入结果上了书签栏（2 个条目）" $?

if kill -0 "$PID" 2>/dev/null; then
  ALIVE=0
else
  ALIVE=1
fi
check "跑完浏览器还活着（没 SIGTRAP）" "$ALIVE"

AFTER=$(count_crashes)
if [ "$AFTER" -eq "$BEFORE" ]; then
  NEW=0
else
  NEW=1
fi
check "没有新增 macOS 崩溃报告（${BEFORE} → ${AFTER}）" "$NEW"

./target/debug/rbcli bookmarks verify "$WORK/data/global/bookmarks.json" > "$WORK/verify.log" 2>&1
check "落盘书签库 checksum 自洽" $?

# 收尾：关掉浏览器，清掉临时目录。
kill "$PID" 2>/dev/null
wait "$PID" 2>/dev/null

if [ "$FAILED" = "0" ]; then
  echo ""
  echo "M2.1.1 导入向导端到端验收：全部通过 ✓"
  rm -rf "$WORK"
  exit 0
fi

echo ""
echo "M2.1.1 导入向导端到端验收：失败 ✗（日志见 ${WORK}/out.log）"
exit 1
