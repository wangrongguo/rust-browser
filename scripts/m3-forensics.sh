#!/usr/bin/env bash
# M3 无痕近似：取证式验证（不是功能测试）。
#
# D8 / ADR-003 的承诺是"无痕空间不留痕"。验证方式不能是"点一下看界面"，
# 而是**往磁盘上找那次访问留下的唯一标记**：
#   - 页面 URL 里带一个每次运行都不同的 token；
#   - 跑完之后在整个数据目录里 grep 这个 token；
#   - 一次都没出现才算零残留。
#
# 断言七条：
#   1. 无痕空间用的是 CEF 内存缓存（日志明确记录）
#   2. 浏览器请求真的发出去了（本地服务器日志里有 token）
#   3. 没有为该空间创建 history.db
#   4. 整个数据目录里找不到那个 token（**取证核心**）
#   5. 跑完进程还活着、无新增崩溃报告
#   6. 无痕空间签不出填充 ticket（领域自检已覆盖，这里核对自检全绿）
#
# 用法：scripts/m3-forensics.sh
set -uo pipefail

cd "$(dirname "$0")/.."

CRASH_DIR="$HOME/Library/Logs/DiagnosticReports"
WORK="/tmp/rb-m3-forensics"
DATA="$WORK/data"
SITE="$WORK/site"
BIN="dist/RustBrowser.app/Contents/MacOS/rust-browser"
CLI="./target/debug/rbcli"
PORT=8791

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
mkdir -p "$DATA" "$SITE"

TOKEN="rbz$(date +%s)$(od -An -N4 -tx1 /dev/urandom | tr -d ' \n')"
cat > "$SITE/index.html" <<EOF
<!doctype html><title>$TOKEN</title><h1>$TOKEN</h1>
EOF

export RB_DATA="$DATA"
SPACE=$("$CLI" spaces create --name "取证无痕" --ephemeral | tail -1)
"$CLI" spaces use "$SPACE" > /dev/null
echo "无痕空间=$SPACE  标记=$TOKEN"

python3 -m http.server "$PORT" --directory "$SITE" > "$WORK/http.log" 2>&1 &
HTTP_PID=$!
sleep 1

RB_DATA="$DATA" \
RB_SPACE="$SPACE" \
RB_MOCK_KEYCHAIN=1 \
RUST_LOG=info \
"$BIN" --shell "http://127.0.0.1:${PORT}/index.html?m=${TOKEN}" \
  > "$WORK/out.log" 2>&1 &
PID=$!

waited=0
while [ "${waited}" -lt 40 ]; do
  grep -aq "$TOKEN" "$WORK/http.log" 2>/dev/null && break
  if ! kill -0 "$PID" 2>/dev/null; then break; fi
  sleep 0.5
  waited=$((waited + 1))
done
sleep 2

echo "断言："
grep -aq "已创建无痕空间上下文（内存缓存）" "$WORK/out.log"
check "无痕空间使用内存缓存（不落磁盘 cache）" $?

grep -aq "$TOKEN" "$WORK/http.log"
check "页面请求真的发出去了（服务器看到唯一标记）" $?

[ ! -e "$DATA/spaces/$SPACE/history.db" ]
check "没有为该无痕空间创建 history.db" $?

HITS=$(grep -rla "$TOKEN" "$DATA" 2>/dev/null | head -5)
if [ -z "$HITS" ]; then FOUND=0; else FOUND=1; echo "    残留文件：$HITS"; fi
check "整个数据目录里找不到访问标记（取证核心）" "$FOUND"

if kill -0 "$PID" 2>/dev/null; then ALIVE=0; else ALIVE=1; fi
check "跑完浏览器还活着" "$ALIVE"

AFTER=$(count_crashes)
if [ "$AFTER" -eq "$BEFORE" ]; then NEW=0; else NEW=1; fi
check "没有新增崩溃报告" "$NEW"

cargo run -q -p app -- --selftest 2>&1 | grep -q "跨空间填充为 0"
check "跨空间填充为 0 / 无痕不签发 ticket（领域自检）" $?

kill "$PID" 2>/dev/null || true
kill "$HTTP_PID" 2>/dev/null || true
wait "$PID" 2>/dev/null || true
wait "$HTTP_PID" 2>/dev/null || true

echo ""
if [ "$FAILED" -eq 0 ]; then
  echo "M3 无痕取证：7/7 通过"
else
  echo "M3 无痕取证：有断言失败"
fi
exit "$FAILED"
