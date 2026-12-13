#!/bin/bash
# M4.2 CRX3 签名校验端到端验收。
#
# 用 openssl 生成 Ed25519 密钥对，按 Chromium 的 CRX3 格式手工打包三个包：
#   good.crx           签名、身份、摘要全部正确 → 安装成功
#   tampered-sig.crx   签名翻转一字节             → 拒绝
#   swapped-body.crx   包体换成另一份 zip         → 摘要不一致拒绝
# 然后：
#   1. rbcli extensions verify  好/坏包
#   2. rbcli extensions install-crx 好包（两次，验证幂等）
#   3. rbcli extensions list    来源=CRX3
#   4. rbcli extensions install-crx 坏包 → 拒绝且不登记
#   5. 实机启动浏览器，确认扩展窗口显示 CRX3 行且 --load-extension 注入解包目录
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WORK=/tmp/rb-m4-crx3-e2e
DATA="$WORK/data"
APP="$ROOT/dist/RustBrowser.app/Contents/MacOS/rust-browser"
CLI="$ROOT/target/debug/rbcli"
PASS=0; FAIL=0

ok()   { PASS=$((PASS+1)); echo "  ✅ $1"; }
fail() { FAIL=$((FAIL+1)); echo "  ❌ $1"; }
check() { # check <说明> <命令...>
    local desc="$1"; shift
    if "$@" >/dev/null 2>&1; then ok "$desc"; else fail "$desc"; fi
}
check_fail() { # 期望命令失败
    local desc="$1"; shift
    if "$@" >/dev/null 2>&1; then fail "$desc（居然成功了）"; else ok "$desc"; fi
}
rm -rf "$WORK"; mkdir -p "$DATA"

echo "=== 造 CRX3 包（openssl Ed25519 + Python 组装）==="
python3 - "$WORK" <<'PY'
import os, subprocess, sys, zipfile, hashlib, struct

work = sys.argv[1]
os.makedirs(work, exist_ok=True)

def run(*a):
    subprocess.run(a, check=True, capture_output=True)

run("openssl", "genpkey", "-algorithm", "ed25519", "-out", f"{work}/key.pem")
run("openssl", "pkey", "-in", f"{work}/key.pem", "-pubout", "-outform", "DER", "-out", f"{work}/pub.der")
pub_der = open(f"{work}/pub.der", "rb").read()
pubkey = pub_der[-32:]  # Ed25519 SPKI 固定 12 字节前缀

def field(num, payload: bytes) -> bytes:
    tag = (num << 3) | 2
    out = bytearray()
    v = tag
    while v >= 0x80: out.append((v & 0x7f) | 0x80); v >>= 7
    out.append(v)
    v = len(payload)
    while v >= 0x80: out.append((v & 0x7f) | 0x80); v >>= 7
    out.append(v)
    out += payload
    return bytes(out)

def make_zip(manifest: str) -> bytes:
    import io
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("manifest.json", manifest)
    return buf.getvalue()

def build(zip_body: bytes, *, corrupt_sig=False, signed_zip_sha=None, header_crx_id=None) -> bytes:
    crx_id = hashlib.sha256(pubkey).digest()[:16]
    signed_zip = signed_zip_sha if signed_zip_sha is not None else hashlib.sha256(zip_body).digest()
    signed_data = field(1, crx_id) + field(2, signed_zip)
    full_signed = field(4, signed_data)
    # 签名对象 = field 4 的完整字节（tag+长度+内容），与 Chromium SignedData 一致
    open(f"{work}/signed-data.bin", "wb").write(full_signed)
    run("openssl", "pkeyutl", "-sign", "-inkey", f"{work}/key.pem", "-rawin",
        "-in", f"{work}/signed-data.bin", "-out", f"{work}/sig.bin")
    sig = bytearray(open(f"{work}/sig.bin", "rb").read())
    assert len(sig) == 64, f"Ed25519 签名应 64 字节，得到 {len(sig)}"
    if corrupt_sig:
        sig[10] ^= 0x40
    proof = field(1, pubkey) + field(2, bytes(sig))
    header = field(2, header_crx_id if header_crx_id else crx_id) + full_signed + field(5, proof)
    return b"Cr24" + struct.pack("<II", 3, len(header)) + header + zip_body

MANIFEST = '{"manifest_version":3,"name":"CRX3 验收包","version":"1.0.0","permissions":["storage"]}'
EVIL     = '{"manifest_version":3,"name":"evil","version":"9.9"}'

real_zip = make_zip(MANIFEST)
evil_zip = make_zip(EVIL)

open(f"{work}/good.crx", "wb").write(build(real_zip))
open(f"{work}/tampered-sig.crx", "wb").write(build(real_zip, corrupt_sig=True))
open(f"{work}/swapped-body.crx", "wb").write(
    build(evil_zip, signed_zip_sha=hashlib.sha256(real_zip).digest()))
print("三个包已生成")
PY

echo "=== 准备：构建打包产物 ==="
cargo run --manifest-path "$ROOT/Cargo.toml" -p xtask -- bundle > "$WORK/bundle.log" 2>&1 || {
    echo "  ❌ 打包失败"; tail -5 "$WORK/bundle.log"; exit 2; }
echo "  ✅ bundle 完成"

echo "=== 1. rbcli verify：好包通过 ==="
if out=$(RB_DATA="$DATA" "$CLI" extensions verify "$WORK/good.crx" 2>&1) \
   && echo "$out" | grep -q "CRX3 校验通过"; then
    ok "verify good.crx 通过"
    echo "$out" | sed 's/^/      /'
else
    fail "verify good.crx 应通过：$out"
fi

echo "=== 2. rbcli verify：坏包被拒 ==="
check_fail "verify tampered-sig.crx 被拒" env RB_DATA="$DATA" "$CLI" extensions verify "$WORK/tampered-sig.crx"
check_fail "verify swapped-body.crx 被拒" env RB_DATA="$DATA" "$CLI" extensions verify "$WORK/swapped-body.crx"

echo "=== 3. install-crx：好包安装成功 ==="
if out=$(RB_DATA="$DATA" "$CLI" extensions install-crx "$WORK/good.crx" 2>&1) \
   && echo "$out" | grep -q "安装成功（签名校验通过）"; then
    ok "install-crx good.crx 成功"
    echo "$out" | sed 's/^/      /'
else
    fail "install-crx good.crx 应成功：$out"
fi

echo "=== 4. install-crx：幂等（重复安装不产生第二条）==="
RB_DATA="$DATA" "$CLI" extensions install-crx "$WORK/good.crx" >/dev/null 2>&1
if [ "$(RB_DATA="$DATA" "$CLI" extensions list 2>/dev/null | grep -c "CRX3 验收包")" = "1" ]; then
    ok "重复安装幂等"
else
    fail "重复安装应只有一条记录"
fi

echo "=== 5. list：来源=CRX3 ==="
if out=$(RB_DATA="$DATA" "$CLI" extensions list 2>&1) && echo "$out" | grep -q "CRX3"; then
    ok "list 显示 CRX3 来源"
    echo "$out" | sed 's/^/      /'
else
    fail "list 应显示 CRX3"
fi

echo "=== 6. install-crx：坏包拒绝且不登记 ==="
check_fail "install-crx tampered-sig.crx 被拒" env RB_DATA="$DATA" "$CLI" extensions install-crx "$WORK/tampered-sig.crx"
check_fail "install-crx swapped-body.crx 被拒" env RB_DATA="$DATA" "$CLI" extensions install-crx "$WORK/swapped-body.crx"
if [ "$(RB_DATA="$DATA" "$CLI" extensions list 2>/dev/null | grep -c "CRX3 验收包")" = "1" ]; then
    ok "坏包没有进清单"
else
    fail "坏包不应进清单"
fi

echo "=== 7. 实机：启动注入解包目录 + 扩展窗口显示 CRX3 ==="
rm -rf "$WORK/probe"; cp -R "$DATA" "$WORK/data-before-app" 2>/dev/null
RB_DATA="$DATA" RB_MOCK_KEYCHAIN=1 RB_EXT_TEST=1 RUST_LOG=info \
    "$APP" --shell "file://$ROOT/fixtures/tab-a.html" > "$WORK/out.log" 2>&1 &
APP_PID=$!
for i in $(seq 1 60); do
    grep -aq "扩展窗口：" "$WORK/out.log" 2>/dev/null && break
    kill -0 "$APP_PID" 2>/dev/null || break
    sleep 0.5
done
sleep 1

if grep -aq "CRX3 验收包" "$WORK/out.log"; then
    ok "扩展窗口显示 CRX3 扩展"
    grep -a "扩展窗口行" "$WORK/out.log" | head -1 | sed 's/^/      /'
else
    fail "扩展窗口没有显示 CRX3 扩展"
fi
if grep -aq "load-extension" "$WORK/out.log" && grep -aq "extensions/" "$WORK/out.log"; then
    ok "--load-extension 注入了 extensions/ 解包目录"
    grep -a "load-extension" "$WORK/out.log" | head -1 | sed 's/^/      /'
else
    fail "启动没有注入解包目录"
fi
if grep -aq "PANIC\|SIGTRAP\|Segmentation" "$WORK/out.log"; then
    fail "出现崩溃痕迹"
else
    ok "无崩溃"
fi

echo
echo "=== 结果：$PASS 通过 / $FAIL 失败 ==="
[ "$FAIL" = "0" ]
