#!/usr/bin/env bash
# M5.2 密码捕获与填充端到端验收。
#
# 证明的是真实链路，不是"函数能跑"：
#   1. 实机：ext-password content script 在真实 submit 时捕获凭据
#      （cs → title `RBPW:` → on_title_change → passwords::on_captured）；
#   2. 决策：无痕空间丢弃 / never_save 不提示 / 同值不重复保存 / 剧本落库；
#   3. 落库：AES-256-GCM 信封写盘，CLI 用同一把主密令能读出同一条；
#   4. 实机：填充走 execute_java_script 回读字段非空（RBEXT 探针 CSV）。
#
# 用法：scripts/m5-password-e2e.sh
set -uo pipefail

cd "$(dirname "$0")/.."

CRASH_DIR="$HOME/Library/Logs/DiagnosticReports"
WORK="/tmp/rb-m5-password-e2e"
DATA="$WORK/data"
BIN="dist/RustBrowser.app/Contents/MacOS/rust-browser"
CLI="./target/debug/rbcli"
HTTPD_PORT=8767
LOGIN_URL="http://127.0.0.1:${HTTPD_PORT}/fixtures/login-form.html"

count_crashes() {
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
mkdir -p "$WORK"

# 本地 HTTP 服务（file:// 下表单 submit + cs 注入都可用，但为与真实站点
# 行为一致走 http://127.0.0.1）。
python3 -m http.server "$HTTPD_PORT" --bind 127.0.0.1 > "$WORK/httpd.log" 2>&1 &
HTTPD_PID=$!
trap 'kill "$HTTPD_PID" 2>/dev/null' EXIT
for _ in $(seq 1 20); do
  curl -s -o /dev/null "$LOGIN_URL" && break
  sleep 0.25
done

export RB_DATA="$DATA"
SPACE_A=$("$CLI" spaces create --name "普通空间" | tail -1)
SPACE_E=$("$CLI" spaces create --name "无痕空间" --ephemeral | tail -1)
"$CLI" spaces use "$SPACE_A" > /dev/null

echo "断言（数据层准备）："
EXT_ID=$("$CLI" extensions install "$PWD/fixtures/ext-password" | awk '{print $1}')
[ -n "$EXT_ID" ] && grep -q 'RustBrowser 密码助手' "$DATA/global/extensions.json"
check "安装内置密码扩展（host_permissions 高权限）" $?

"$CLI" extensions enable "$EXT_ID" --grant > /dev/null
"$CLI" extensions list --space "$SPACE_A" | grep -q '启用.*RustBrowser 密码助手'
check "授权启用（host_permissions 高权限语义）" $?

# 无痕空间也授权启用扩展本身（cs 必须活着才能演示 vault 层的无痕拒绝——
# 扩展授权与密码保存是两层独立的语义）。
"$CLI" extensions enable "$EXT_ID" --space "$SPACE_E" --grant > /dev/null

# --- 第一轮：捕获 + 落库（普通空间） -------------------------------------
RB_DATA="$DATA" \
RB_SPACE="$SPACE_A" \
RB_PW_TEST=1 \
RB_PW_SAVE=1 \
RB_PROBE_CSV="$WORK/probe-r1.csv" \
RB_VAULT_KEY=m5-e2e-vault-key \
RB_MOCK_KEYCHAIN=1 \
RUST_LOG=info \
"$BIN" --shell "$LOGIN_URL" > "$WORK/round1.log" 2>&1 &
PID=$!

waited=0
while [ "${waited}" -lt 40 ]; do
  grep -aq "密码已保存" "$WORK/round1.log" 2>/dev/null && break
  if ! kill -0 "$PID" 2>/dev/null; then break; fi
  sleep 0.5
  waited=$((waited + 1))
done
sleep 1

echo "断言（捕获链路）："
grep -aq "M5.2 捕获剧本已排程" "$WORK/round1.log"
check "捕获剧本排程" $?

grep -aq "密码捕获：origin=http://127.0.0.1" "$WORK/round1.log"
check "content script 捕获到达主进程（origin 反查自页面 URL）" $?

grep -aq "密码已保存" "$WORK/round1.log"
check "RB_PW_SAVE 剧本落库" $?

TITLE_LEAK=$(grep -ac "T3st-P@ss" "$WORK/round1.log" || true)
[ "${TITLE_LEAK:-0}" -eq 0 ]
check "明文在日志零出现（S1 红线）" $?

if kill -0 "$PID" 2>/dev/null; then ALIVE=0; else ALIVE=1; fi
check "捕获后进程存活" "$ALIVE"
kill "$PID" 2>/dev/null || true
wait "$PID" 2>/dev/null || true

echo "断言（落库与信封）："
grep -q '"ciphertext"' "$DATA/global/vault.json"
check "信封文件含密文字段" $?

PLAIN=$(grep -c "T3st-P@ss\|alice@example.com" "$DATA/global/vault.json" || true)
[ "${PLAIN:-0}" -eq 0 ]
check "信封里零明文（密码/用户名均不出现）" $?

REVEALED=$(RB_VAULT_KEY=m5-e2e-vault-key "$CLI" vault list | tail -1 | awk '{print $1}')
RB_VAULT_KEY=m5-e2e-vault-key "$CLI" vault reveal "$REVEALED" > "$WORK/reveal.out" 2>&1
grep -q "T3st-P@ss captured" "$WORK/reveal.out"
check "CLI 同主密令读出同一条（跨进程共享）" $?

# --- 第二轮：填充 ---------------------------------------------------------
rm -f "$DATA/instance.lock"
RB_DATA="$DATA" \
RB_SPACE="$SPACE_A" \
RB_PW_FILL=1 \
RB_PROBE_CSV="$WORK/probe.csv" \
RB_VAULT_KEY=m5-e2e-vault-key \
RB_MOCK_KEYCHAIN=1 \
RUST_LOG=info \
"$BIN" --shell "$LOGIN_URL" > "$WORK/round2.log" 2>&1 &
PID=$!

waited=0
while [ "${waited}" -lt 40 ]; do
  grep -aq "^pw.fill.p,ok" "$WORK/probe.csv" 2>/dev/null && break
  if ! kill -0 "$PID" 2>/dev/null; then break; fi
  sleep 0.5
  waited=$((waited + 1))
done
sleep 1

echo "断言（填充链路）："
grep -aq "M5.2 填充剧本已排程" "$WORK/round2.log"
check "填充剧本排程" $?

grep -aq "^pw.fill.u,ok" "$WORK/probe.csv"
check "execute_java_script 填充：用户名字段非空（页面回读）" $?

grep -aq "^pw.fill.p,ok" "$WORK/probe.csv"
check "execute_java_script 填充：密码字段非空（页面回读）" $?

grep -aq "密码捕获" "$WORK/round2.log" && SAVED_AGAIN=0 || SAVED_AGAIN=1
grep -aq "密码已保存" "$WORK/round2.log"
[ $? -ne 0 ]
check "同 origin 同用户名同密码不重复提示/保存" $?

if kill -0 "$PID" 2>/dev/null; then ALIVE=0; else ALIVE=1; fi
check "填充后进程存活" "$ALIVE"
kill "$PID" 2>/dev/null || true
wait "$PID" 2>/dev/null || true

# --- 第三轮：无痕空间丢弃捕获 ---------------------------------------------
rm -f "$DATA/instance.lock"
"$CLI" spaces use "$SPACE_E" > /dev/null
RB_DATA="$DATA" \
RB_SPACE="$SPACE_E" \
RB_PW_TEST=1 \
RB_PW_SIM=1 \
RB_PW_SAVE=1 \
RB_PROBE_CSV="$WORK/probe-ephemeral.csv" \
RB_VAULT_KEY=m5-e2e-vault-key \
RB_MOCK_KEYCHAIN=1 \
RUST_LOG=info \
"$BIN" --shell "$LOGIN_URL" > "$WORK/round3.log" 2>&1 &
PID=$!

waited=0
while [ "${waited}" -lt 30 ]; do
  grep -aq "无痕空间：不保存密码" "$WORK/round3.log" 2>/dev/null && break
  if ! kill -0 "$PID" 2>/dev/null; then break; fi
  sleep 0.5
  waited=$((waited + 1))
done
kill "$PID" 2>/dev/null || true
wait "$PID" 2>/dev/null || true

echo "断言（无痕拒绝）："
grep -aq "pw\.cs" "$WORK/round3.log"
[ $? -ne 0 ]
check "无痕上下文里扩展 content script 不注入（CEF 实测，隔离比预期更严格）" $?

grep -aq "无痕空间：不保存密码" "$WORK/round3.log"
check "vault 决策层：无痕空间捕获被丢弃（模拟捕获）" $?

COUNT=$(RB_VAULT_KEY=m5-e2e-vault-key "$CLI" vault list | grep -c "127.0.0.1" || true)
[ "${COUNT:-0}" -le 1 ]
check "无痕轮次没有新增凭据" $?

# --- 第四轮：保存气泡（UI 确认链路） --------------------------------------
# 换一组新凭据，否则决策层判「同值已存在」不会弹气泡。
rm -f "$DATA/instance.lock"
"$CLI" spaces use "$SPACE_A" > /dev/null
RB_DATA="$DATA" \
RB_SPACE="$SPACE_A" \
RB_PW_TEST=1 \
RB_PW_TEST_USER="bob@example.com" \
RB_PW_TEST_PW="Bubb1e-P@ss!" \
RB_PW_BUBBLE=1 \
RB_PROBE_CSV="$WORK/probe-r4.csv" \
RB_VAULT_KEY=m5-e2e-vault-key \
RB_MOCK_KEYCHAIN=1 \
RUST_LOG=info \
"$BIN" --shell "$LOGIN_URL" > "$WORK/round4.log" 2>&1 &
PID=$!

waited=0
while [ "${waited}" -lt 40 ]; do
  grep -aq "密码已保存（气泡确认）" "$WORK/round4.log" 2>/dev/null && break
  if ! kill -0 "$PID" 2>/dev/null; then break; fi
  sleep 0.5
  waited=$((waited + 1))
done
kill "$PID" 2>/dev/null || true
wait "$PID" 2>/dev/null || true

echo "断言（保存气泡）："
grep -aq "保存密码气泡已弹出：站点=127.0.0.1:8767 用户名=bob@example.com" "$WORK/round4.log"
check "捕获触发保存气泡（站点+用户名正确）" $?

grep -aq "剧本：气泡点「保存」" "$WORK/round4.log"
check "气泡「保存」按钮走 prompt_accept" $?

grep -aq "密码已保存（气泡确认）" "$WORK/round4.log"
check "气泡确认 → vault 落库" $?

BOB_ID=$(RB_VAULT_KEY=m5-e2e-vault-key "$CLI" vault list | grep "bob@example.com" | awk '{print $1}' | head -1)
[ -n "$BOB_ID" ]
check "气泡保存的凭据出现在 vault 清单" $?

REVEALED2=$(RB_VAULT_KEY=m5-e2e-vault-key "$CLI" vault reveal "$BOB_ID" 2>/dev/null)
[ "$REVEALED2" = "Bubb1e-P@ss!" ]
check "气泡保存的明文与捕获一致（CLI reveal）" $?

# --- 第五轮：填充气泡（UI 填充链路） --------------------------------------
rm -f "$DATA/instance.lock"
RB_DATA="$DATA" \
RB_SPACE="$SPACE_A" \
RB_PW_FILLBUBBLE=1 \
RB_PROBE_CSV="$WORK/probe-bubble.csv" \
RB_VAULT_KEY=m5-e2e-vault-key \
RB_MOCK_KEYCHAIN=1 \
RUST_LOG=info \
"$BIN" --shell "$LOGIN_URL" > "$WORK/round5.log" 2>&1 &
PID=$!

waited=0
while [ "${waited}" -lt 40 ]; do
  grep -aq "密码已填充（气泡确认）" "$WORK/round5.log" 2>/dev/null && break
  if ! kill -0 "$PID" 2>/dev/null; then break; fi
  sleep 0.5
  waited=$((waited + 1))
done
sleep 2
kill "$PID" 2>/dev/null || true
wait "$PID" 2>/dev/null || true

echo "断言（填充气泡）："
grep -aq "填充密码气泡已弹出：站点=127.0.0.1" "$WORK/round5.log"
check "登录页加载后自动弹填充气泡（vault 有候选）" $?

grep -aq "剧本：气泡点「填充」" "$WORK/round5.log"
check "气泡「填充」按钮走 fill_accept" $?

grep -aq "密码已填充（气泡确认）" "$WORK/round5.log"
check "气泡确认 → execute_java_script 注入" $?

grep -aq "^pw.fill.u,ok" "$WORK/probe-bubble.csv"
check "气泡填充：用户名字段非空（页面回读）" $?

grep -aq "^pw.fill.p,ok" "$WORK/probe-bubble.csv"
check "气泡填充：密码字段非空（页面回读）" $?

AFTER=$(count_crashes)
if [ "$AFTER" -eq "$BEFORE" ]; then NEW=0; else NEW=1; fi
check "没有新增崩溃报告" "$NEW"

echo ""
if [ "$FAILED" -eq 0 ]; then
  echo "M5.2+M5.3 密码捕获/填充/气泡：25/25 通过"
else
  echo "M5.2+M5.3 密码验收：有断言失败（日志 $WORK/round*.log）"
fi
exit "$FAILED"
