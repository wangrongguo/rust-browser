#!/usr/bin/env bash
# M2.3 A2 UI 迁移"重评"的可执行结论（不是迁移脚本）。
#
# 开发文档 ADR-004 写的是「A1（复用 Chrome UI）→ A2（CefBrowserView + 自有
# Views 窗口 + 自绘边框）」。但本项目实际走的是 ADR-006 的
# 「一窗一 BrowserView + 子浏览器」：顶栏从 M1.6 起就是自绘 Views，
# 浏览器以 `SetAsChild` 挂进同一窗口。所以"重评"要回答的不是
# 「A2 还没做，赶紧做」，而是「按今天的约束，迁移还能带来什么」。
#
# 本脚本把结论钉成六条断言（任一不满足即失败）：
#   静态（宿主结构）
#   1. 顶栏是自绘 Views（不是复用 CEF 自带 Chrome 工具栏）
#   2. Chrome runtime 开关仍在（扩展能力的前提，D1）
#   3. 浏览器以 SetAsChild 挂成子视图（ADR-006 的形态）
#   4. 没有往一个窗口塞第二个 BrowserView（ADR-006 的硬约束）
#   实机（扩展回归：ADR-004 的 DoD「Top-5 扩展仍全量可用」）
#   5. Top-5 扩展 API 探针全 ok（runtime / tabs / scripting / storage / DNR）
#   6. 跑完进程还活着，且没有新增崩溃报告
#
# 用法：scripts/m2-a2-recheck.sh
set -uo pipefail

cd "$(dirname "$0")/.."

CRASH_DIR="$HOME/Library/Logs/DiagnosticReports"
WORK="/tmp/rb-m2-a2-recheck"
DATA="$WORK/data"
BIN="dist/RustBrowser.app/Contents/MacOS/rust-browser"
PORT=8765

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

if [ ! -x "$BIN" ]; then
  echo "找不到 ${BIN}，先跑：cargo build -p app && cargo run -p xtask -- bundle" >&2
  exit 2
fi

BEFORE=$(count_crashes)
echo "崩溃报告基线：${BEFORE}"
rm -rf "$WORK"
mkdir -p "$DATA"

echo "断言（宿主结构）："

# 1. 自绘顶栏：工具条是自己 panel + label_button 拼的。
grep -q "struct Toolbar" crates/app/src/chrome_ui.rs &&
  grep -q "label_button_create" crates/app/src/chrome_ui.rs
check "顶栏是自绘 Views（不是复用 Chrome 工具栏）" $?

# 2. Chrome runtime：扩展 API 的前提。
grep -q 'append_switch(Some(&CefString::from("enable-chrome-runtime")))' crates/app/src/cef_shell.rs
check "Chrome runtime 开关仍在（D1）" $?

# 3. ADR-006 的子浏览器形态。
grep -q "set_as_child" crates/app/src/cef_shell.rs
check "浏览器以 SetAsChild 挂成子视图（ADR-006）" $?

# 4. 不塞第二个 BrowserView：源码里只有 browser_host_create_browser。
#    注释里提到这个函数不算（有三处讲"为什么不能在这里调"的注释），
#    所以要先把注释行滤掉再查真实调用。
grep -vE '^[[:space:]]*//' crates/app/src/cef_shell.rs | grep -q 'browser_view_create('
if [ $? -ne 0 ]; then VIEWS=0; else VIEWS=1; fi
check "没有第二个 BrowserView（ADR-006 硬约束）" "$VIEWS"

# --- 实机：扩展探针 ------------------------------------------------------
echo ""
echo "启动浏览器（扩展 API 探针）…"
python3 -m http.server "$PORT" --directory fixtures > "$WORK/http.log" 2>&1 &
HTTP_PID=$!
sleep 1

RB_DATA="$DATA" \
RB_PROBE_CSV="$WORK/cov.csv" \
RB_MOCK_KEYCHAIN=1 \
RUST_LOG=info \
"$BIN" --shell "http://127.0.0.1:${PORT}/login.html" --ext "$PWD/ext-password" \
  > "$WORK/out.log" 2>&1 &
PID=$!

waited=0
while [ "${waited}" -lt 60 ]; do
  [ -s "$WORK/cov.csv" ] && break
  if ! kill -0 "$PID" 2>/dev/null; then
    break
  fi
  sleep 0.5
  waited=$((waited + 1))
done
sleep 1

echo "断言（扩展回归）："

TOP5="w.runtime.id w.tabs.query w.scripting.executeScript w.storage.local w.declarativeNetRequest"
ALL_OK=0
for api in $TOP5; do
  # runtime.id 的值是扩展 id 而不是字符串 "ok"；其余四项必须是 ok。
  val=$(grep "^${api}," "$WORK/cov.csv" 2>/dev/null | head -1 | cut -d, -f2-)
  if [ -z "$val" ] || echo "$val" | grep -qiE 'missing|undefined|error'; then
    ALL_OK=1
  elif [ "$api" != "w.runtime.id" ] && [ "$val" != "ok" ]; then
    ALL_OK=1
  fi
done
check "Top-5 扩展 API 全可用（runtime/tabs/scripting/storage/DNR）" "$ALL_OK"

if [ -s "$WORK/cov.csv" ]; then
  echo "  探针明细（节选）："
  grep -E "^(w\.(runtime\.id|tabs\.query|scripting\.executeScript|storage\.local|declarativeNetRequest)|cs\.worker)," \
    "$WORK/cov.csv" | sed 's/^/    /'
fi

if kill -0 "$PID" 2>/dev/null; then
  ALIVE=0
else
  ALIVE=1
fi
check "跑完浏览器还活着" "$ALIVE"

AFTER=$(count_crashes)
if [ "$AFTER" -eq "$BEFORE" ]; then NEW=0; else NEW=1; fi
check "没有新增崩溃报告" "$NEW"

# 收尾：只杀本脚本拉起的两个进程。
kill "$PID" 2>/dev/null || true
kill "$HTTP_PID" 2>/dev/null || true
wait "$PID" 2>/dev/null || true
wait "$HTTP_PID" 2>/dev/null || true

echo ""
if [ "$FAILED" -eq 0 ]; then
  echo "M2.3 A2 重评：6/6 通过"
else
  echo "M2.3 A2 重评：有断言失败"
fi
exit "$FAILED"
