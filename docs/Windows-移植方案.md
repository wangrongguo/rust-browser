# Windows 移植方案（2026-12-14，方案先行）

> 状态：**方案待评审，未动工**。
> 触发：用户提出「打包成 win 可安装文件」。结论先行：**这不是打包，是移植工程**——
> 壳层全是 macOS 专属实现，需要按里程碑重写；core-* 层免费跨平台。
> 推荐路径：CI（GitHub Actions windows-latest）构建 + Inno Setup 出 `setup.exe`。

---

## 0. 一句话结论

Windows 版 = **CEF Rust 绑定换平台（官方支持，免费）+ 壳层五条平台链路重写（主要工作量）+ CI Windows 构建（硬前提）+ 安装器**。

| 层 | 现状 | Windows 侧工作 |
|---|---|---|
| core-*（书签/历史/空间/扩展/密码/vault） | 纯 Rust，零平台依赖 | ✅ **零改动**，直接复用 |
| CEF 绑定（cef-rs 158） | macOS arm64 在用 | ✅ 官方支持 Windows x64/ARM64，CEF Windows 二进制有官方分发 |
| 壳层（窗口/顶栏/气泡/事件循环） | AppKit + NSWindow + SetAsChild | ❌ 重写（主要工作量，见 §2） |
| 平台链路（helper/崩溃/更新/单实例/路径） | macOS 专属实现 | ❌ 五条链路各自分叉 |
| 打包签名 | `xtask release` 出 .app/.dmg，未签名 | ❌ 新增 win 布局 + Inno Setup + Authenticode |
| 构建环境 | 本机 mac | ❌ **交叉编译不可行**，必须 Windows 环境（CI 或实机） |

---

## 1. 依赖前提核查（2026-12-14 实查）

- ✅ cef-rs（github.com/tauri-apps/cef-rs）README 明确支持矩阵：
  **Linux / macOS / Windows 的 x86_64 与 ARM64 全 ✅**。
  `cef-dll-sys` build.rs 会自动下载对应平台的 CEF 分发包（Windows 约 300MB）。
- ✅ 本仓库 `cef = "=158.1.1"` 与 cef-dll-sys 158.1.x 同族，Windows 目标可用。
- ⚠️ 待 W0 实测项：CEF 158 **Windows 版 crashpad 是否可用**（macOS 上实测不可用是已知坑，
  Windows 是 crashpad 的主场，但不能想当然）；`windows64` 分发包内带 cmake 需要的文件齐全度。
- ⚠️ 交叉编译**不可行**：CEF Windows 构建要 MSVC 链接器 + Windows CEF 二进制里的
  `libcef.dll` 导入库，build.rs 在 mac 上无法完成 Windows 侧链接。
  结论：构建必须发生在 Windows 环境（CI runner 或实机）。

---

## 2. 壳层技术选型（核心决策，一个待评审项）

现有结构：NSWindow（红黄绿）→ 自绘顶栏（CEF Views）→ `SetAsChild` 挂子浏览器（ADR-006）。

| 方案 | 做法 | 与现状的距离 | 评估 |
|---|---|---|---|
| **A. Win32 窗口 + SetAsChild** | 自建 Win32 主窗口，CEF 子浏览器 `SetAsChild` 嵌入 | 结构与 macOS 侧**同构**，ADR-006 不变；顶栏 Views 代码理论上平移 | ✅ **推荐**。改动最小、架构对齐；代价是窗口创建/缩放/拖动自己写（现有 macOS 侧也是这么过来的，经验可迁移） |
| B. 纯 CEF Views（`CefWindow` 作顶层） | 用 CEF 自带顶层窗口能力，免写 Win32 | 顶栏/气泡同链；但窗口行为（DPI、最大化、任务栏）受 CEF 封装限制，踩过 mac 上 Views 无鼠标回调的坑 | ◐ 备选；cef-rs windows example 走的是类似路线，可先跑 W0 试验 |

**推荐 A**，理由：红黄绿窗口、单实例、受控重启、窗口缩放重排这些已有语义全部绑定「宿主窗口 + SetAsChild」模型，A 是平移，B 是二次适配。

## 3. 平台链路分叉清单（逐条列净）

| # | 链路 | macOS 现状 | Windows 侧方案 | 风险 |
|---|---|---|---|---|
| L1 | **子进程模型** | 独立 bin `rust-browser-helper`（CEF 以 helper 拉起） | Windows CEF 常规做法是**单 exe + `--type=` 子进程参数**；沿用独立 helper exe 也可（多 exe 需自己拼 CEF 命令行） | 中；建议随大流单 exe，`bin` 目标裁掉 |
| L2 | **事件循环** | `CefAppKit` / NSApplication | Win32 消息循环（cef-rs 有 Windows example 可抄） | 低 |
| L3 | **崩溃上报** | 系统 ReportCrash（.ips）扫描上传 | 首选 **CEF crashpad（Windows 默认路径，待实测）**；fallback WER LocalDumps（.dmp）+ 上报器换 dump 格式解析 | 中；上报端 `crash-upload-server.py` 要加 .dmp/.new.json 签名解析 |
| L4 | **更新替换** | .app rename + 备份 + 正规退出重启 | **运行中的 exe 不能覆盖，但可以 rename**——先 `rust-browser.exe → .old`，新 exe 落位，重启后删 `.old`；锁文件/备份目录同步改 | 中；`RB_UPDATE_RELAUNCH_PENDING` 语义可复用 |
| L5 | **单实例锁** | `flock` | `CreateMutexW` 命名互斥体 | 低 |
| L6 | **数据/日志路径** | `~/Library/...`、DiagnosticReports | `%APPDATA%/RustBrowser/`、WER 目录 | 低 |
| L7 | **文件选择框** | NSOpenPanel（模态坑 M2.1.1） | `IFileOpenDialog`（COM）；模态时机坑要重新排查一遍 | 中 |
| L8 | **空间受控重启** | `/bin/sh -c` 排队 spawn | Windows 侧换 `cmd /c` 或直接 `CreateProcess` 排队 | 低 |

## 4. 构建与打包

- **构建**：GitHub Actions `windows-latest`（自带 MSVC；cmake 有、ninja 用 choco/ cargo-bininstall 补），
  `cargo build --release -p app --bins`。本地实机开发可选，但 CI 是发布刚需。
- **win 布局**（`xtask bundle-win` 新增）：平铺目录——
  `rust-browser.exe` + `libcef.dll` + `*.dll`（CEF 附带）+ `icudtl.dat` + `resources/` + `locales/`，
  对齐 CEF windows64 分发包的 release 布局。
- **安装器**：**Inno Setup**（推荐：脚本化、单文件 `setup.exe`、免安装依赖）；
  备选 NSIS；`.msi`（WiX）如需企业部署再上。
- **签名**：Windows 侧是 **Authenticode**（`signtool` + 代码签名证书，OV 约几百 USD/年，
  EV 可免 SmartScreen 冷启动警告但贵）；macOS 公证的对应物是 SmartScreen 信誉积累，无强制步骤。
  可先出未签名 `setup.exe`（自用/内测），与 macOS M6.2「先 ad-hoc 后真证书」同节奏。

## 5. 里程碑拆分（W 序列，按依赖排序）

```
W0 环境与最小壳    ████░░░░░░  CI Windows 构建通 + CEF 窗口加载网页（M0 复刻）
W1 壳层平移        █████░░░░░  Win32 主窗 + SetAsChild + 顶栏 Views 平移
W2 平台链路 L1-L8  ██████░░░░  单实例/崩溃/更新/路径逐条落地
W3 功能回归        ████████░░  书签/历史/扩展/密码在 Windows 实机过 e2e
W4 打包安装器      █████████░  bundle-win + Inno Setup setup.exe + 未签名分发
W5 签名（可选）    ░░░░░░░░░░  Authenticode（等证书，与 M6.2 同节奏）
```

**各里程碑 DoD**：

- **W0**：CI 上一条命令出 `rust-browser.exe`，实机/CI 内启动加载 https 页面存活 60s；
  crashpad Windows 可用性实测出结论（记进 P1 踩坑记录）。
- **W1**：窗口/缩放/全屏、多标签、空间切换受控重启可用；`SetAsChild` 下键盘焦点正确。
- **W2**：L1–L8 每条有实机验收脚本；更新替换-重启链路在 Windows 实机走通（exe rename 语义验证）。
- **W3**：core-* 的 e2e（书签导入/历史/扩展/密码/无痕取证）在 Windows 出绿；
  预期主要踩坑点：路径分隔符、`/bin/sh`、扩展注入参数格式。
- **W4**：`setup.exe` 安装 → 启动 → 卸载无残留（对照 macOS M6.6 checklist 出 Windows 版）。

## 6. 已知风险

| # | 风险 | 对策 |
|---|---|---|
| R1 | Windows crashpad 状态未知（mac 上实测不可用的前科） | W0 第一件事实测；不可用则 WER LocalDumps 兜底 |
| R2 | 自绘顶栏 Views 在 Windows 的 DPI/缩放表现 | W1 专测 125%/150% DPI |
| R3 | 模态会话坑（M2.1.1 的 macOS 版）在 Windows COM 对话框重现 | 文件对话框一律推迟到 run loop 回合，沿用 mac 侧教训 |
| R4 | CEF 158 Windows 与 macOS 行为差异（扩展注入、无痕 content script） | 不假设「同版本同行为」，M4/M5 结论逐条在 Windows 复验 |
| R5 | CI 上 300MB CEF 下载 + 250MB framework 拷贝拖慢构建 | 缓存 cef-dll-sys OUT_DIR / 共享 CEF 目录（cef-rs 支持 export-cef-dir） |
| R6 | 无 Windows 实机时验证断层 | CI 跑冒烟（spawn + 截图 + 日志断言）；终验借一台真机，同 M6.6 口径 |

## 7. 推进顺序建议

1. **M6 先收官**（macOS 签名公证/差分/终验）——Windows 移植排在 M6 之后，
   避免两条发布链同时半成品。
2. W0 可提前独立验证（只动 CI + 一个示例 target，不碰主工程），
   想降低不确定性可以在 M6.2 骨架期间并行跑。
3. 材料清单（Windows 侧）：GitHub 仓库开 Actions + 一台 Windows 10/11 实机（终验用）；
   代码签名证书看发布口径再定。

---

## 8. 一页速查

```
依赖层        ✅ 免费跨平台（core-* + cef-rs 官方支持 Windows）
壳层          ❌ Win32 主窗 + SetAsChild（推荐方案 A）
平台链路      ❌ L1-L8 八条逐条分叉（helper 模型/事件循环/崩溃/更新/锁/路径/对话框/重启）
构建          ❌ 交叉编译不可行 → GitHub Actions windows-latest
安装器        Inno Setup 出 setup.exe；签名 Authenticode 可后置
排期          M6 收官之后；W0 可提前并行
```
