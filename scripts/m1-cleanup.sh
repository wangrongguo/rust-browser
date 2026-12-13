#!/usr/bin/env bash
# 清场：把残留的浏览器进程全部干掉，并确认它们真的退出了。
#
# **为什么需要这个脚本**：验收脚本里的"点击没反应"，有一半是被**残留实例**
# 偷走了——CEF（Chrome 运行时）不像 Chrome 那样自带 singleton 锁，两个实例
# 可以同时跑，后启动的窗口会盖在前一个上面，注入的点击就落到了看不见的那个窗口。
#
# 还有一个坑：`pkill` 发的是 SIGTERM，进程**不会立刻死**。如果不等它真的退出，
# 下一轮就会跟上一轮抢 profile、抢前台、抢日志文件。
#
# 用法：scripts/m1-cleanup.sh [等待秒数，默认 10]
set -uo pipefail

WAIT="${1:-10}"
DEADLINE=$(( $(date +%s) + WAIT ))

kill_all() {
  pkill -x rust-browser 2>/dev/null
  pkill -f "rust-browser-helper" 2>/dev/null
  return 0
}

remaining() {
  local n
  n=$(pgrep -x rust-browser 2>/dev/null | wc -l | tr -d ' ')
  n=$((n + $(pgrep -f "rust-browser-helper" 2>/dev/null | wc -l | tr -d ' ') ))
  echo "$n"
}

kill_all

while [ "$(date +%s)" -lt "$DEADLINE" ]; do
  left=$(remaining)
  [ "$left" -eq 0 ] && break
  sleep 0.3
done

left=$(remaining)
if [ "$left" -eq 0 ]; then
  echo "清场完成：没有残留的浏览器进程"
  exit 0
fi

echo "清场未完成：仍有 $left 个进程在跑，再强杀一次"
kill_all
sleep 1
left=$(remaining)
if [ "$left" -eq 0 ]; then
  echo "清场完成（强杀后）"
  exit 0
fi
echo "清场失败：还有 $left 个进程"
pgrep -fl "rust-browser" | head -5
exit 1
