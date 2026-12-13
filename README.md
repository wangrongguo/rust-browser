# RustBrowser

基于 **CEF 158.1.1（Chromium 158）+ Rust** 的 macOS 浏览器，从零实现：自绘 Chrome 风格 UI、空间隔离、扩展管理、密码管理器与完整的发布工程链路。

> **平台**：macOS（arm64）先行。Windows 移植方案见 [`docs/Windows-移植方案.md`](docs/Windows-移植方案.md)（cef-rs 官方支持 Windows，壳层待平移）。

## 功能总览

| 里程碑 | 内容 | 状态 |
|---|---|---|
| M1 | 多标签 + 自绘顶栏/工具栏/书签栏（AppKit + CEF Views 混合架构，ADR-004/006） | ✅ |
| M2 | 书签/历史/下载：完整数据层 + GUI 与 CLI 双入口 | ✅ |
| M3 | **空间隔离**：多空间（独立 cookie/session/缓存/历史/扩展），切换受控重启 | ✅ |
| M4 | **扩展管理**：管理窗口、CRX3 签名校验安装、MV3 权限语义、Top-20 扩展兼容矩阵（实测 90%） | ✅ |
| M5 | **密码管理器**：Chrome Safe Storage 迁移解密、落盘 vault、自动填充（MV3 扩展 + 气泡 UI） | ✅ |
| M6 | **发布工程**：构建管线 ✅ / 签名骨架 ✅ / 崩溃上报 ✅ / 更新检查 ✅ / 公证 ⏸ 等证书 | 75% |

## 快速开始

### 依赖

- Rust（版本见 `rust-toolchain.toml`）
- macOS 11+（arm64）；CEF 二进制由 `cef-dll-sys` 构建脚本自动下载解压
- 仓库自带 cmake/ninja（`.tools/bin`，xtask 会自动补 PATH），无需 Homebrew

### 构建与运行

```bash
cargo xtask build            # 构建主程序 + helper
cargo xtask bundle           # 组装 dist/RustBrowser.app（CEF 只从 .app 结构读 ICU 数据，必须走 bundle）
open dist/RustBrowser.app    # 或直接跑 Contents/MacOS/rust-browser --shell --urls https://example.com/
```

### 发布产物

```bash
cargo xtask release          # 一条命令：release 构建 → bundle → 签名 → zip/DMG/SHA256SUMS/MANIFEST
```

产物在 `dist/release/`，自检 4/4（symlink 逃逸 / 版本一致 / MANIFEST 与 git 实况 / 签名深度校验）。

### 代码签名

```bash
cargo xtask codesign                # 由内向外：dylib → CEF framework → helper → 整包
RB_CODESIGN_IDENTITY="Developer ID Application: 姓名 (TEAMID)" cargo xtask codesign --require-cert
```

- 未设置 `RB_CODESIGN_IDENTITY` 时走 **ad-hoc** 签名（本机开发/内测可用）；
- hardened runtime + entitlements（`xtask/entitlements/`，CEF JIT/库校验最小集）已固化；
- ⚠️ macOS 26 在内核层拒绝 `/Applications` 里的 ad-hoc app（无弹窗无日志）——外发分发必须 Developer ID 签名 + 公证（M6.3）。

### 质量门禁

```bash
cargo xtask ci               # fmt --check + clippy -D warnings + 全量测试
cargo xtask selftest         # 领域自检（无 CEF 依赖）
scripts/m6.1-release-check.sh   # 发布管线 e2e（18 项）
```

## 仓库结构

```
crates/
  app/         主程序（cef_shell、chrome_ui、update_check、crash_report）+ helper 入口
  bridge/      Rust ↔ CEF 桥接
  cli/         命令行入口（书签/历史/扩展/密码等运维操作）
  platform/    平台隔离层
  shell/       进程/单实例锁/进程间协议
  core-tabs / core-bookmarks / core-history / core-space
               领域层：标签、书签、历史、空间（纯 Rust，跨平台可复用）
  core-ext/    扩展：FileExtensionStore、CRX3 解析验签、MV3 权限、兼容探针
  core-vault/  密码 vault（Chrome Safe Storage 解密）
  core-autofill/ 表单自动填充
ext-password/ 密码自动填充 MV3 扩展（免构建原生 JS）
xtask/        构建编排：build / bundle / release / codesign / panel-remember / ci
scripts/      各里程碑 e2e 验收脚本
docs/         方案、ADR、里程碑笔记、踩坑记录（P1-CEF-踩坑记录.md 值得一读）
fixtures/     e2e 测试夹具
tests/        集成测试
```

## 文档

- [`docs/M6-发布工程方案.md`](docs/M6-发布工程方案.md) — M6 拆解与当前状态
- [`docs/路线图-未完成项清单.md`](docs/路线图-未完成项清单.md) — 剩余工作与推进顺序
- [`docs/P1-CEF-踩坑记录.md`](docs/P1-CEF-踩坑记录.md) — CEF/macOS 实战坑（crashpad 不可用、LaunchServices 拒签 bundle、macOS 26 内核拦截 ad-hoc 等）
- `docs/M*.md` — 各里程碑实现笔记（含 ADR 编号引用）；`docs/screenshots/` 验收截图
