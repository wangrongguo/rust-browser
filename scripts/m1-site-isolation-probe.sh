#!/usr/bin/env bash
# 量化 Chromium 的**站点隔离**粒度：同站标签 vs 异站标签各起几个渲染进程。
#
# 为什么必须测这个：清单里"子浏览器崩溃隔离"那条的隐含假设是
# "N 个子浏览器共用一个 BrowserContext，单页崩溃可能带走全部"。
# 要判断这个假设成不成立，得先知道**渲染进程是怎么分的**：
#   - 按站点分（Chromium 的 site isolation）→ 同站标签共享渲染进程，
#     同站崩溃会传播；跨站不会。
#   - 按标签分 → 每个标签一个渲染进程，崩溃天然隔离。
#
# 两个对照组：
#   同站：6 个标签全在 http://127.0.0.1:8767
#   异站：6 个标签分别在 127.0.0.1 … 127.0.0.6（端口相同、主机不同 = 不同站点）
#
# 用法：bash scripts/m1-site-isolation-probe.sh [端口]
set -uo pipefail

cd "$(dirname "$0")/.."

PORT="${1:-8767}"
BIN="dist/RustBrowser.app/Contents/MacOS/rust-browser"
LOG="/tmp/rb-site-iso"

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

# 只数"标签渲染进程"：扩展进程（--extension-process）与 gpu/utility 都要排除。
count_tab_renderers() {
  pgrep -fl "rust-browser-helper" 2>/dev/null \
    | grep "type=renderer" | grep -vc "extension-process"
}

run_case() {
  local label="$1"; shift
  local urls="$1"; shift
  local work="$LOG/$label"
  mkdir -p "$work"

  pkill -x rust-browser 2>/dev/null
  pkill -f "rust-browser-helper" 2>/dev/null
  sleep 2

  RB_DATA="$work" RB_MOCK_KEYCHAIN=1 "$@" \
    "$BIN" --shell --tabs 6 --urls "$urls" > "$work/run.log" 2>&1 &

  sleep 14
  local n
  n="$(count_tab_renderers)"
  echo "$label: 6 个标签 → ${n} 个标签渲染进程"
  pkill -x rust-browser 2>/dev/null
  pkill -f "rust-browser-helper" 2>/dev/null
  sleep 2
}

python3 scripts/crash-probe-server.py "$PORT" > "$LOG/server.log" 2>&1 &
SRV=$!
sleep 1.5

SAME=""
for i in 1 2 3 4 5 6; do
  SAME="${SAME}${SAME:+,}http://127.0.0.1:${PORT}/alive?tag=T${i}"
done

DIFF=""
for i in 1 2 3 4 5 6; do
  DIFF="${DIFF}${DIFF:+,}http://127.0.0.${i}:${PORT}/alive?tag=T${i}"
done

echo "=== 站点隔离粒度实测 ==="
run_case same-site "$SAME"
run_case cross-site "$DIFF"

kill "$SRV" 2>/dev/null
echo
echo "解读：同站渲染进程数 ≈ 1 ⇒ 同站标签共享渲染进程（同站崩溃会传播，"
echo "      与 Chrome 自身行为一致）；异站渲染进程数 ≈ 6 ⇒ 跨站崩溃不传播。"
