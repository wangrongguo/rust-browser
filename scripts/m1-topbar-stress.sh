#!/usr/bin/env bash
# 顶栏点击压测：反复跑 M1.10 的真实点击剧本，看顶栏交互是否稳定、有没有崩溃。
#
# **为什么要有这个脚本**：M1.10 第一轮验收里，浏览器崩过一次——CEF 框架内部抛
# ObjC 异常（`-[NSApplication isHandlingSendEvent]: unrecognized selector`
# → SIGTRAP）。追下去才发现真因是**宿主 App 没实现 CEF 要求的
# `CrAppControlProtocol`**：加载任意外站就会崩（详见 M1.11 笔记）。
# 这个脚本就是把"外站加载 + 顶栏点击"反复压，确认不再复发。
#
# 断言四条（任一不满足即失败）：
#   1. 每轮日志出现"点书签导航成功"（说明点 ☆、点书签都真的生效了）
#   2. 每轮跑完浏览器**还活着**（崩了会被这条抓住）
#   3. 全程**没有新增** macOS 崩溃报告
#   4. 单实例锁生效：第二个实例用同一个数据目录启动会**被拒绝**
#
# 注意：M1.10 的验收剧本**跑完不会自己退出**（它只是往窗口里注入点击），
# 所以每轮必须后台跑、等里程碑出现后主动收尾——否则脚本会永远等下去。
#
# 用法：scripts/m1-topbar-stress.sh [轮数，默认 3]
set -uo pipefail

cd "$(dirname "$0")/.."

ROUNDS="${1:-3}"
CRASH_DIR="$HOME/Library/Logs/DiagnosticReports"
WORK="/tmp/rb-topbar-stress"
BIN="dist/RustBrowser.app/Contents/MacOS/rust-browser"
CLEAN="scripts/m1-cleanup.sh"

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

FAILED=0
PASSED=0

# 等日志里出现某个标记，最多等 $2 个半秒。
wait_for_marker() {
  local log="$1" marker="$2" limit="$3" waited=0
  while [ "${waited}" -lt "${limit}" ]; do
    grep -aq "${marker}" "${log}" 2>/dev/null && return 0
    sleep 0.5
    waited=$((waited + 1))
  done
  return 1
}

for i in $(seq 1 "${ROUNDS}"); do
  echo ""
  echo "─── 第 ${i}/${ROUNDS} 轮 ───"
  bash "${CLEAN}" 10 || { echo "✗ 清场失败"; FAILED=1; break; }

  ROUND_DIR="${WORK}/round-${i}"
  rm -rf "${ROUND_DIR}"
  mkdir -p "${ROUND_DIR}"

  RB_DATA="${ROUND_DIR}" RB_MOCK_KEYCHAIN=1 RB_BOOKMARK_TEST=1 \
    RB_BOOKMARK_NAV_URL="file://${PWD}/fixtures/tab-b.html" \
    "${BIN}" --shell --tabs 1 --urls "file://${PWD}/fixtures/tab-a.html" \
    > "${ROUND_DIR}/run.log" 2>&1 &
  PID=$!

  if wait_for_marker "${ROUND_DIR}/run.log" "点书签导航成功" 120; then
    echo "✓ 点 ☆ → 落盘 → 点书签 → 导航回原地址，全链路通"
    PASSED=$((PASSED + 1))
  else
    echo "✗ 这轮没看到「点书签导航成功」"
    grep -aE '书签验收：|收藏：' "${ROUND_DIR}/run.log" | tail -8
    FAILED=1
  fi

  # 还活着 = 没崩。崩了的话 PID 已经没了（而且会多一份 .ips）。
  if kill -0 "${PID}" 2>/dev/null; then
    echo "✓ 浏览器仍存活（没崩）"
  else
    echo "✗ 浏览器中途退出了（崩了？）"
    FAILED=1
  fi
  kill "${PID}" 2>/dev/null
  wait "${PID}" 2>/dev/null
  bash "${CLEAN}" 10 >/dev/null 2>&1
done

# --- 顺带验外站加载不再崩（M1.11 的核心回归） ---
echo ""
echo "─── 外站加载回归 ───"
EXT_DIR="${WORK}/external"
rm -rf "${EXT_DIR}"
mkdir -p "${EXT_DIR}"
RB_DATA="${EXT_DIR}" RB_MOCK_KEYCHAIN=1 \
  "${BIN}" --shell --tabs 1 --urls "https://www.baidu.com/" \
  > "${EXT_DIR}/run.log" 2>&1 &
EXT_PID=$!
sleep 20
if kill -0 "${EXT_PID}" 2>/dev/null; then
  echo "✓ 加载外站 20 秒仍存活（修复前这里必崩）"
else
  echo "✗ 加载外站时崩了"
  tail -5 "${EXT_DIR}/run.log"
  FAILED=1
fi
kill "${EXT_PID}" 2>/dev/null
wait "${EXT_PID}" 2>/dev/null
bash "${CLEAN}" 10 >/dev/null 2>&1

# --- 单实例锁：同一个数据目录，第二个实例必须被拒 ---
echo ""
echo "─── 单实例锁 ───"
LOCK_DIR="${WORK}/lock"
rm -rf "${LOCK_DIR}"
mkdir -p "${LOCK_DIR}"
RB_DATA="${LOCK_DIR}" RB_MOCK_KEYCHAIN=1 \
  "${BIN}" --shell --tabs 1 --urls "file://${PWD}/fixtures/tab-a.html" \
  > "${LOCK_DIR}/first.log" 2>&1 &
FIRST_PID=$!
sleep 4

RB_DATA="${LOCK_DIR}" RB_MOCK_KEYCHAIN=1 \
  "${BIN}" --shell --tabs 1 --urls "file://${PWD}/fixtures/tab-a.html" \
  > "${LOCK_DIR}/second.log" 2>&1 &
SECOND_PID=$!
# 第二个实例应该在几秒内自己退出（报错退出）；给它 30 个半秒
wait_for_marker "${LOCK_DIR}/second.log" "已经被另一个实例占用" 30
if kill -0 "${SECOND_PID}" 2>/dev/null; then
  echo "✗ 第二个实例没被拒绝（还在跑）"
  kill "${SECOND_PID}" 2>/dev/null
  FAILED=1
elif grep -aq '已经被另一个实例占用' "${LOCK_DIR}/second.log"; then
  echo "✓ 第二个实例被正确拒绝（错误信息见日志）"
else
  echo "✗ 第二个实例退出了，但错误信息不对"
  tail -3 "${LOCK_DIR}/second.log"
  FAILED=1
fi
wait "${SECOND_PID}" 2>/dev/null

kill "${FIRST_PID}" 2>/dev/null
wait "${FIRST_PID}" 2>/dev/null
bash "${CLEAN}" 10 >/dev/null 2>&1

sleep 3
AFTER=$(count_crashes)
echo ""
echo "崩溃报告：${BEFORE} → ${AFTER}"
if [ "${AFTER}" -gt "${BEFORE}" ]; then
  echo "✗ 新增 $((AFTER - BEFORE)) 份崩溃报告"
  ls -1t "${CRASH_DIR}" 2>/dev/null | grep -i 'rust-browser' | head -3
  FAILED=1
else
  echo "✓ 没有新增崩溃报告"
fi

echo ""
if [ "${FAILED}" -eq 0 ]; then
  echo "顶栏压测通过：${PASSED}/${ROUNDS} 轮全链路通，外站加载不崩，单实例锁生效，无新增崩溃报告"
  exit 0
fi
echo "顶栏压测失败"
exit 1
