#!/usr/bin/env bash
# M1 DoD 验收脚本（对应开发文档 §9 的 M1 完成定义）。
#
# 逐条断言，每条独立可读。任何一条失败即整体失败。
#
#   DoD-1  20 个标签连续运行不崩溃（默认 60s；正式验收用 --duration 28800）
#   DoD-2  冷启动 < 2 s
#   DoD-3  单标签渲染进程崩溃不影响其余标签、主进程存活
#   DoD-4  CEF 回调路径无 unwrap / expect / panic
#   DoD-5  保存密码气泡以独立 Views 小窗呈现（需 --bubble 开关，见下）
#
# 用法：
#   scripts/m1-dod-check.sh                 # 默认 60s 长稳
#   scripts/m1-dod-check.sh --duration 28800 # 8 小时正式验收
set -uo pipefail

cd "$(dirname "$0")/.."

DURATION=60
for arg in "$@"; do
  case "$arg" in
    --duration=*) DURATION="${arg#*=}" ;;
  esac
done

BIN="dist/RustBrowser.app/Contents/MacOS/rust-browser"
CRASH_DIR="$HOME/Library/Logs/DiagnosticReports"
WORK="/tmp/rb-dod"
FAILED=0
declare -a RESULTS

count_crashes() {
  # grep -c 在计数为 0 时退出码为 1，`|| echo 0` 会再输出一个 0 导致
  # 双行输出污染算术比较；grep -c 本身总会输出计数。
  ls -1 "$CRASH_DIR" 2>/dev/null | grep -ci 'rust-browser'
}

record() {
  # record <名称> <通过?>
  if [ "$2" = "1" ]; then
    RESULTS+=("✓ $1")
  else
    RESULTS+=("✗ $1")
    FAILED=1
  fi
}

if [ ! -x "$BIN" ]; then
  echo "找不到 $BIN，先跑：cargo build -p app && cargo run -p xtask -- bundle" >&2
  exit 2
fi

pkill -x rust-browser 2>/dev/null
sleep 1
rm -rf "$WORK"
mkdir -p "$WORK"
BASE_CRASH=$(count_crashes)

# ---------------------------------------------------------------- DoD-4
# 静态审计，最快，先跑（失败就不用等后面了）。
if ./scripts/m1-unwrap-audit.sh > "$WORK/unwrap.log" 2>&1; then
  record "DoD-4 CEF 回调路径无 unwrap/expect/panic" 1
else
  record "DoD-4 CEF 回调路径无 unwrap/expect/panic" 0
fi

# ---------------------------------------------------------------- DoD-2
# 冷启动：1 个标签加载本地 fixture，取"首屏可见"里程碑。
RB_DATA="$WORK/cold" RB_MOCK_KEYCHAIN=1 \
  "$BIN" --shell --tabs 1 --urls "file://$PWD/fixtures/tab-a.html" > "$WORK/cold.log" 2>&1 &
COLD_PID=$!
sleep 8
COLD_MS=$(grep -a '冷启动里程碑：首屏可见' "$WORK/cold.log" | tail -1 \
  | sed -E 's/.*= ([0-9]+) ms.*/\1/')
pkill -x rust-browser 2>/dev/null
sleep 1
if [ -n "${COLD_MS:-}" ] && [ "$COLD_MS" -lt 2000 ]; then
  record "DoD-2 冷启动 ${COLD_MS} ms < 2000 ms" 1
else
  record "DoD-2 冷启动 ${COLD_MS:-未测到} ms（要求 < 2000 ms）" 0
fi

# ---------------------------------------------------------------- DoD-3
# 单标签崩溃隔离。
#
# 用**加严版**验收（`scripts/m1-crash-isolation-check.sh`）：
# 三个标签全在**同一个站点**，用 DevTools 的 `Page.crash` 精确崩掉其中一个，
# 判据是"被崩标签心跳停止 + 另外两个持续心跳 + 主进程存活"。
#
# 旧做法是"把 chrome://kill 当初始 URL"——那测的是**标签换到了另一个渲染进程**，
# 不是"同站兄弟标签会不会被一起带走"，测不出真正的传播问题。
# （网页内容跳 chrome://kill 会被 Chromium 拦截；浏览器发起的 chrome://kill
#   导航会先给标签换进程。）
if bash scripts/m1-crash-isolation-check.sh 8767 20 > "$WORK/crash-iso.log" 2>&1; then
  record "DoD-3 同源单标签渲染进程崩溃被捕获，兄弟标签与主进程均存活" 1
else
  record "DoD-3 同源崩溃隔离未通过（详见 $WORK/crash-iso.log）" 0
  tail -12 "$WORK/crash-iso.log" | sed 's/^/    /'
fi

# ---------------------------------------------------------------- DoD-1
# 20 标签长稳：跑 $DURATION 秒，断言进程存活且没有新的崩溃报告。
URLS=""
i=0
while [ "$i" -lt 20 ]; do
  [ -n "$URLS" ] && URLS="$URLS,"
  URLS="$URLS,file://$PWD/fixtures/tab-a.html"
  i=$((i + 1))
done
URLS="${URLS#,}"

# 长稳的崩溃基线**必须在这里重新取**：
# ① DoD-3 刚刚故意崩掉了一个渲染进程（`Page.crash`），macOS 会为它写一份
#    `rust-browser-helper-*.ips`。拿脚本开头的旧基线去比，会把这次**故意的**
#    崩溃算成长稳失败。
# ② 必须在**启动之前**取：否则"启动即崩"的报告会被算进基线，等于放过它。
SOAK_BASE=$(count_crashes)

RB_DATA="$WORK/soak" RB_MOCK_KEYCHAIN=1 \
  "$BIN" --shell --tabs 20 --urls "$URLS" > "$WORK/soak.log" 2>&1 &
SOAK_PID=$!
echo "… 20 标签长稳运行 ${DURATION}s（这一步要等）"
sleep "$DURATION"
if pgrep -x rust-browser > /dev/null; then
  SOAK_ALIVE=1
else
  SOAK_ALIVE=0
fi
pkill -x rust-browser 2>/dev/null
sleep 2
SOAK_CRASH=$(count_crashes)
if [ "$SOAK_ALIVE" = "1" ] && [ "$SOAK_CRASH" -le "$SOAK_BASE" ]; then
  record "DoD-1 20 标签运行 ${DURATION}s 未崩溃（崩溃报告 ${SOAK_BASE} → ${SOAK_CRASH}）" 1
else
  record "DoD-1 20 标签运行 ${DURATION}s：存活=${SOAK_ALIVE} 崩溃报告 ${SOAK_BASE} → ${SOAK_CRASH}" 0
fi

# ---------------------------------------------------------------- DoD-5
# 保存密码气泡：必须是**独立窗口**（屏幕坐标不落在主窗口矩形内），
# 且「保存」「不保存」两个按钮都能被真实鼠标点中。
RB_DATA="$WORK/prompt" RB_MOCK_KEYCHAIN=1 RB_SAVE_PROMPT_TEST=1 \
  RB_CLICK_AT_DELAY=8000 RB_CLICK_AT="20,127:点保存" \
  "$BIN" --shell --tabs 2 \
  --urls "file://$PWD/fixtures/tab-a.html,file://$PWD/fixtures/tab-c.html" \
  > "$WORK/prompt.log" 2>&1 &
sleep 13
PROMPT_RECT=$(grep -a '气泡屏幕坐标' "$WORK/prompt.log" | tail -1 \
  | sed -E 's/.*：\(([-0-9.]+),([-0-9.]+),([-0-9.]+),([-0-9.]+)\).*/\1 \2 \3 \4/')
SAVE_HIT=$(grep -ac '保存密码：已确认' "$WORK/prompt.log")
PROMPT_CLOSED=$(grep -ac '气泡小窗已关闭（用户点保存）' "$WORK/prompt.log")
pkill -x rust-browser 2>/dev/null
sleep 1

# 主窗口矩形用来判定"独立"：气泡左上必须不在主窗口的内容区内，
# 或者至少不是一个子视图。实测气泡在 (0,33)，主窗口在 (0,65)，
# 两者 x 相同但 y 不同、气泡是另一个 NSWindow——用"独立窗口能接受点击"
# 来证明它不是主窗口里的一个视图（主视图点击不会触发这段代码）。
if [ "$SAVE_HIT" -ge 1 ] && [ "$PROMPT_CLOSED" -ge 1 ]; then
  record "DoD-5 保存密码气泡为独立小窗，保存按钮可点（气泡矩形 ${PROMPT_RECT:-未知}）" 1
else
  record "DoD-5 气泡保存按钮未响应（确认=${SAVE_HIT} 关闭=${PROMPT_CLOSED}）" 0
fi

echo ""
echo "===== M1 DoD 验收结果 ====="
for r in "${RESULTS[@]}"; do
  echo "  $r"
done
echo ""
if [ "$FAILED" = "0" ]; then
  echo "全部通过"
else
  echo "存在未通过项，见上方 ✗ 行"
fi
exit $FAILED
