#!/bin/bash
# M4.3 扩展权限弹窗语义端到端验收。
#
# 覆盖三层：
#   1. CLI 语义层：`extensions permissions` 的中文描述 / 风险分级 / 结论行；
#   2. 授权语义（store）：高权限扩展任何空间启用都要 --grant；
#      无痕空间所有扩展都要 --grant；低权限普通空间直接启用；
#   3. 实机（RB_PERM_TEST=1 剧本）：扩展窗口行带高权限标记 → 权限详情窗
#      （中文权限行）→ 高权限「授权启用」弹确认窗（不直接落盘）→
#      「确认启用」带授权落盘（granted=true）。
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WORK=/tmp/rb-m4-perm-e2e
DATA="$WORK/data"
APP="$ROOT/dist/RustBrowser.app/Contents/MacOS/rust-browser"
CLI="$ROOT/target/debug/rbcli"
PASS=0; FAIL=0

ok()   { PASS=$((PASS+1)); echo "  ✅ $1"; }
fail() { FAIL=$((FAIL+1)); echo "  ❌ $1"; }
expect_in() { # expect_in <说明> <文件> <关键字>
    if grep -aq "$3" "$2" 2>/dev/null; then ok "$1"; else fail "$1（没找到：$3）"; fi
}
check() { # check <说明> <命令...>
    local desc="$1"; shift
    if "$@" >/dev/null 2>&1; then ok "$desc"; else fail "$desc"; fi
}
check_fail() { # 期望命令失败
    local desc="$1"; shift
    if "$@" >/dev/null 2>&1; then fail "$desc（居然成功了）"; else ok "$desc"; fi
}
rm -rf "$WORK"; mkdir -p "$DATA"

echo "=== 0. 构建 + 打包（CLI 与实机同源）==="
export PATH="$ROOT/.tools/bin:$PATH"
cargo build --manifest-path "$ROOT/Cargo.toml" --workspace > "$WORK/build.log" 2>&1 || {
    echo "  ❌ 构建失败"; tail -5 "$WORK/build.log"; exit 2; }
ok "workspace 构建完成"
cargo run --manifest-path "$ROOT/Cargo.toml" -p xtask -- bundle > "$WORK/bundle.log" 2>&1 || {
    echo "  ❌ 打包失败"; tail -5 "$WORK/bundle.log"; exit 2; }
ok "bundle 完成"

echo "=== 1. 造测试扩展（高权限 / 低权限 / host_permissions）==="
HIGH="$WORK/highext"
LOW="$WORK/lowext"
HOST="$WORK/hostext"
mkdir -p "$HIGH" "$LOW" "$HOST"
cat > "$HIGH/manifest.json" <<'EOF'
{"manifest_version":3,"name":"权限验收·高","version":"1.0","permissions":["tabs"]}
EOF
cat > "$LOW/manifest.json" <<'EOF'
{"manifest_version":3,"name":"权限验收·低","version":"1.0","permissions":["storage"]}
EOF
cat > "$HOST/manifest.json" <<'EOF'
{"manifest_version":3,"name":"权限验收·站点","version":"1.0","permissions":["storage"],"host_permissions":["*://*.github.com/*"]}
EOF
ok "三个测试扩展已就位（行 0 = 高权限）"

echo "=== 2. CLI：登记 + permissions 语义展示 ==="
check "登记高权限扩展"  env RB_DATA="$DATA" "$CLI" extensions install "$HIGH"
check "登记低权限扩展"  env RB_DATA="$DATA" "$CLI" extensions install "$LOW"
check "登记 host_permissions 扩展" env RB_DATA="$DATA" "$CLI" extensions install "$HOST"

OUT=$(env RB_DATA="$DATA" "$CLI" extensions permissions 权限验收·高 2>&1)
echo "$OUT" > "$WORK/perm-high.log"
expect_in "高权限：tabs 描述成中文" "$WORK/perm-high.log" "读取所有标签页"
expect_in "高权限：⚠ 高风险标记" "$WORK/perm-high.log" "⚠ 高"
expect_in "高权限：结论要求显式确认" "$WORK/perm-high.log" "含高风险权限"

OUT=$(env RB_DATA="$DATA" "$CLI" extensions permissions 权限验收·低 2>&1)
echo "$OUT" > "$WORK/perm-low.log"
expect_in "低权限：storage 描述成中文" "$WORK/perm-low.log" "在本地存储扩展数据"
expect_in "低权限：结论无高风险" "$WORK/perm-low.log" "无高风险权限"

OUT=$(env RB_DATA="$DATA" "$CLI" extensions permissions 权限验收·站点 2>&1)
echo "$OUT" > "$WORK/perm-host.log"
expect_in "host_permissions：URL 模式带进描述" "$WORK/perm-host.log" "github.com"
expect_in "host_permissions：也判为高风险" "$WORK/perm-host.log" "含高风险权限"

echo "=== 3. 授权语义（store 层，走 CLI enable）==="
SPACE=$(env RB_DATA="$DATA" "$CLI" spaces current | awk '{print $NF}' | head -1)
HIGH_ID=$(env RB_DATA="$DATA" "$CLI" extensions list --all | grep "权限验收·高" | awk '{print $1}' | head -1)
LOW_ID=$(env RB_DATA="$DATA" "$CLI" extensions list --all | grep "权限验收·低" | awk '{print $1}' | head -1)
# 先停用高权限扩展（停用不需要授权），之后实机剧本的 toggle 才是"启用"路径。
check "停用高权限扩展（为实机剧本准备）" env RB_DATA="$DATA" "$CLI" extensions disable "$HIGH_ID"

ERR=$(env RB_DATA="$DATA" "$CLI" extensions enable "$HIGH_ID" 2>&1); RC=$?
if [ $RC -ne 0 ] && echo "$ERR" | grep -aq "显式授权"; then
    ok "高权限扩展无 --grant 启用被拒（文案：显式授权）"
else
    fail "高权限扩展无 --grant 启用应被拒 (rc=$RC) err=$ERR"
fi
check_fail "无痕空间启用低权限扩展也被拒" env RB_DATA="$DATA" "$CLI" \
    extensions enable "$LOW_ID" --space "$(env RB_DATA="$DATA" "$CLI" spaces list | grep 无痕 | awk '{print $1}' | head -1)"
check "高权限扩展带 --grant 启用成功" env RB_DATA="$DATA" "$CLI" extensions enable "$HIGH_ID" --grant
check "低权限扩展普通空间无需 --grant 直接启用" env RB_DATA="$DATA" "$CLI" extensions enable "$LOW_ID"

echo "=== 4. 实机：权限弹窗剧本（RB_PERM_TEST=1）==="
# 实机前把高权限扩展停回"待确认"状态，让 toggle 走启用路径。
env RB_DATA="$DATA" "$CLI" extensions disable "$HIGH_ID" >/dev/null 2>&1
ok "bundle 已在步骤 0 完成（dist/RustBrowser.app 为最新构建）"

RB_DATA="$DATA" RB_MOCK_KEYCHAIN=1 RB_PERM_TEST=1 RUST_LOG=info \
    "$APP" --shell "file://$ROOT/fixtures/tab-a.html" > "$WORK/out.log" 2>&1 &
APP_PID=$!
for i in $(seq 1 40); do
    grep -aq "剧本：权限确认窗点" "$WORK/out.log" 2>/dev/null && break
    kill -0 "$APP_PID" 2>/dev/null || break
    sleep 0.5
done
sleep 2.5
kill "$APP_PID" 2>/dev/null; wait "$APP_PID" 2>/dev/null

expect_in "扩展窗口已打开且行 0 是高权限" "$WORK/out.log" "高权限=true"
expect_in "权限详情窗已显示（中文权限行）" "$WORK/out.log" "权限详情窗已显示：权限验收·高"
expect_in "高权限「授权启用」先弹确认不落盘" "$WORK/out.log" "启用需先确认权限"
expect_in "权限确认窗已显示" "$WORK/out.log" "权限确认窗已显示：权限验收·高"
expect_in "确认后带授权落盘（granted=true）" "$WORK/out.log" "授权=true"
if grep -aq "PANIC\|SIGTRAP\|Segmentation" "$WORK/out.log"; then
    fail "进程出现崩溃信号"
else
    ok "全程无崩溃"
fi
echo "  —— 剧本日志摘录 ——"
grep -aE "剧本：|权限窗|权限详情窗|权限确认窗|授权=" "$WORK/out.log" | head -8 | sed 's/^/      /'

echo
echo "=========================================="
echo "M4.3 验收：$PASS 通过 / $FAIL 失败"
[ $FAIL -eq 0 ] || exit 1
