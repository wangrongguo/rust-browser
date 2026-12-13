#!/usr/bin/env bash
# M1 DoD #4：CEF 回调路径不得出现会 panic 的 unwrap / expect / panic!。
#
# 为什么这是硬要求：CEF 的回调是从 Chromium 的 C++ 栈上回调进来的。
# Rust 里一次 panic 跨过 FFI 边界 = **未定义行为**（不是"程序退出"那么干净），
# 实际表现是 abort 或静默崩溃，而且往往不崩在 panic 点上，很难查。
#
# 判定范围：`crates/app/src`（唯一持有 CEF 回调的地方）。
# core-* crate 的 mutex expect 属于业务代码，不在 CEF 回调栈上，另行处理。
#
# 用法：scripts/m1-unwrap-audit.sh
set -uo pipefail

cd "$(dirname "$0")/.."

TARGET="crates/app/src"
PATTERN='\.unwrap\(\)|\.expect\(|panic!\(|unreachable!\(|todo!\('

FOUND=$(grep -rnE "$PATTERN" --include=*.rs "$TARGET" 2>/dev/null)

if [ -z "$FOUND" ]; then
  echo "✓ CEF 回调路径无 unwrap / expect / panic"
  exit 0
fi

echo "✗ CEF 回调路径发现会 panic 的调用："
echo "$FOUND" | sed 's/^/    /'
echo ""
echo "这些位置在 CEF 回调栈上，panic 跨 FFI 边界 = 未定义行为。"
echo "改法：用 match / if let / ok_or_else / unwrap_or 代替。"
exit 1
