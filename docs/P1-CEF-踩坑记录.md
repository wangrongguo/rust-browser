# P1 踩坑记录：CEF 158 + macOS + Rust

记录 P1（可运行的 CEF 外壳）落地过程中实际撞到的每一个坑，以及**为什么**会撞到。
后续 M1/M2 会遇到同样的边界，先记下来省时间。

结论先行：**CEF 的失败几乎都是静默的**——返回空指针、不打日志、不 panic。
所以下面的每一条都配了"如何观测"，而不是只写"怎么改"。

---

## 1. `browser_view_create` 返回空：`settings` 不能传 null

**现象**：`CefInitialize` 成功、窗口创建成功、全局 RequestContext 就绪、UI 线程判断为真，
但 `browser_view_create` 稳定返回空，且 `chrome_debug.log` 里没有任何报错。

**原因**：`CefBrowserView::CreateBrowserView` 的头注释里，`optional_param` 列表是：

```
/*--cef(optional_param=client,optional_param=url,
        optional_param=request_context,optional_param=delegate,
        optional_param=extra_info)--*/
```

**没有 `settings`**。也就是说 `settings` 是必填参数，C 层拿到 `NULL` 直接返回空。
而 cef-rs 把它生成为 `Option<&BrowserSettings>`，看起来像是可选的。

**修法**：

```rust
let browser_settings = BrowserSettings::default();   // 必须构造一个真的
browser_view_create(
    Some(&mut client),
    Some(&CefString::from(url)),
    Some(&browser_settings),   // ← 不能写 None
    None, None,
    Some(&mut view_delegate),
)
```

**如何观测**：先怀疑参数封装而不是环境。本次定位方式是做变量对照：
`settings=None` → 空；`settings=Some(default)` → 立刻成功。

---

## 2. 空间 profile 必须是 `root_cache_path` 的**直接**子目录

**现象**：`chrome_debug.log` 出现

```
ERROR:cef/libcef/browser/chrome/chrome_browser_context.cc:116]
  Cannot create profile at path /…/cef-cache/profiles/space-1
```

随后该上下文退化成 OffTheRecord profile。

**原因**：`ChromeBrowserContext::InitializeAsync` 只有三条路：

| 关系 | 行为 |
| --- | --- |
| `cache_path == root_cache_path` | 用默认磁盘 profile |
| `cache_path.DirName() == root_cache_path` | 建/载入独立磁盘 profile ✅ |
| 其他 | `LOG(ERROR) "Cannot create profile at path"`，退化 OffTheRecord |

多套一层 `profiles/` 就掉进第三条。

**修法**：布局固定为 `<root_cache_path>/space-<N>`，只允许一层。

**对架构的影响（重要）**：开发文档 §8 里写的"每空间一个 profile 目录"必须按这个约束落地，
不能再按"分类目录"习惯分层。D2（每空间一个 RequestContext）本身没错，错的是目录层级。

---

## 3. 不能在 `on_context_initialized` 里建窗口

**现象**：把 `browser_view_create` 放进 `BrowserProcessHandler::on_context_initialized`，
仍然返回空。

**原因**：这个回调是在 `CefInitialize` **内部**触发的。日志顺序可以证明：

```
on_context_initialized
CEF 已初始化，投递启动任务        ← initialize() 才刚返回
```

此时 `CefRequestContextImpl::VerifyBrowserContext()` 里的
`browser_context()->IsInitialized()` 还不成立，于是 `CefBrowserViewImpl::Create`
走 `return nullptr`。

**修法**（两条都要）：

1. 用 `post_task(ThreadId::UI, …)` 把启动流程投递到 UI 队列，让它在消息循环里执行；
2. 在 `RequestContextHandler::on_request_context_initialized` 里创建窗口——
   这是 CEF 给出的"上下文确实初始化完成"的确定性信号。

```rust
// run()：initialize 返回之后
let mut boot = BootTask::new();
post_task(ThreadId::UI, Some(&mut boot));
run_message_loop();

// BootTask::execute → create_space_context()
//   → 回调 on_request_context_initialized → create_window()
```

**如何观测**：加一行 `currently_on(ThreadId::UI)`。注意
`VerifyBrowserContext()` 在线程不对时**只 DCHECK 不打日志**，Release 下完全静默。

---

## 4. `cef_api_hash` 与 `execute_process` 的调用顺序

缺 `api_hash(CEF_API_VERSION_LAST, 0)` 时，CEF 的 C++↔C 转换层会以 `version=-1` 调用并 FATAL：

```
FATAL: app_ctocpp.cc:118 CefApp_0_CToCpp called with invalid version -1
```

顺序固定为：

```
cef_load_library → api_hash(CEF_API_VERSION_LAST, 0)
  → execute_process（子进程在此退出）
  → initialize → run_message_loop → shutdown
```

`api_hash` 返回非空同时**验证了二进制与头文件版本一致**，可以当版本自检用。

---

## 5. macOS 上 CEF 只从 `.app` 包里读 ICU

裸二进制启动必然失败，即使显式设了 `resources_dir_path` / `locales_dir_path`：

```
[ERROR] icudtl.dat not found in bundle
Invalid file descriptor to ICU data
```

必须打成 `.app`，并且 `Contents/Resources` 指向 framework 的 Resources。
这件事已固化为 `cargo xtask bundle`（`dist/RustBrowser.app`），不要手工拷。

另外 `root_cache_path` 必须显式设置，否则 CEF 用"当前目录"，
多实例会命中同一个 process singleton。

---

## 6. cef-rs 宏的两个硬性要求

- `wrap_*!` 系列要求**空花括号结构体**（`struct X {}`），写成 `struct X;` 会报 `no rules expected ';'`；
- 子类型 delegate 必须把继承链上的 impl 都写上：
  `WindowDelegate` 需要 `impl ViewDelegate {}` + `impl PanelDelegate {} {}`。

## 7. 其他

- `Frame::url()` 返回 `CefStringUserfreeUtf16`，没有到 `String` 的转换；
  需要打印 URL 时走 `CefStringUtf8::from(&…)` 或换别的接口。
- `wrap_task!` 不允许在宏里写文档注释（`///`），要写在宏外面。
- `cargo run -p app` 会因为有两个 bin 报错，已在 `crates/app/Cargo.toml` 设
  `default-run = "rust-browser"`。

---

## P1 验收结论

```
INFO  CEF API version=15800 api_hash 已登记
INFO  root_cache_path=…/cef-cache
INFO  已创建空间上下文：…/cef-cache
INFO  创建窗口（runtime=chrome）
INFO  CEF 浏览器实例已创建 id=1
INFO  窗口已显示，浏览器 id=1
INFO  主框架加载完成 (HTTP 0)
```

判定标准不是"窗口出现了"，而是**这三条同时成立**：
浏览器实例有 id、`BrowserView::GetBrowser()` 非空、主框架 `on_load_end` 被调用。
只有"窗口已显示"而三者皆无，说明拿到的是个空壳。

---

## M6.4 补充：macOS crash_reporter.cfg 不可用（CEF 158，2026-12-13）

把 `crash_reporter.cfg` 放进 `.app/Contents/Resources/`（CEF 官方启 crash reporting
的唯一方式，`include/cef_crash_util.h`）→ 进程内 crashpad 启用后：

- `network service` / `GPU process` 立刻崩溃重启循环（`exit_code=5`），
  反复 6 次后 `GPU process isn't usable. Goodbye.` FATAL——**浏览器瘫痪、页面无法加载**；
- 每秒 ~5 个垃圾 dump 落 `<root_cache_path>/pending/`（8 秒 35 个，全 exc=6）；
- SIGTERM 退出码 0 → 133（SIGTRAP）。

`--disable-hang-monitor` 无效。**结论：CEF 158 macOS 不要启用 crashpad**，
崩溃捕获走系统 ReportCrash（DiagnosticReports 的 .ips）。
另注：`--enable-crash-reporter` / `--crash-dumps-dir` 命令行开关在 framework
二进制里根本不存在（strings 查过），属 cefclient 应用层开关。
证据链与上报链路见 `docs/M6.4-崩溃上报笔记.md`。

## bundle 未整包重签 → 双击打不开（2026-12-14，M6.1 实测）

`xtask release` 组装 bundle 时会写入/修改 Info.plist 与资源，但主程序只带
**链接器自动签名**——签名与 bundle 资源不匹配。后果极其隐蔽：

- **直接 exec binary 一切正常**（窗口、渲染全通）；
- **Finder 双击 / `open` 秒退**：LaunchServices 在 spawn 前校验签名，
  `code has no resources but signature indicates they must be present` →
  进程根本没起来——**无 .ips、无 stdout/stderr、统一日志沙箱读不到**。
- 修复：`codesign --force --deep -s - <app>`（已固化进 `xtask release`
  步骤 2.5，自检 4/4 加 `--verify --deep --strict`）。

**附加坑：lsd 负缓存**。签名修复后同一路径反复启动失败会被 lsd 负缓存，
此后怎么改（换 id / 删了重装新 inode）都失败——二分实验一度被误导。
同一 bundle 拷到**全新路径立即可启动**即实锤。清缓存只能**重启机器**
（lsregister -kill 已被 macOS 移除；killall lsd 不够）。
教训：排查「双击打不开」时先 `codesign -v --deep --strict`，再换路径对照，
别在同一路径上反复试。

## macOS 26 内核级拦截 /Applications 里的 ad-hoc app（2026-12-14 实测）

排「装到 /Applications 双击完全无反应」两天，最终定位：

- **直接 exec binary 一切正常**（窗口/渲染/落库全通），但 Finder 双击 / `open`
  被内核级拒绝——**无弹窗、无日志、无 .ips，进程根本不 spawn**；
- 系统对 `/Applications` 里的 **ad-hoc 签名 bundle** 专门拦截；同一 bundle 放
  用户级 `~/Applications` 或任意测试目录**不受拦截**（豁免路径）；
- macOS 26 移除了「右键 → 打开」豁免通道；给 app 手动打 quarantine 想逼出
  Gatekeeper 弹窗也无效（静默拒绝发生在弹窗流程之前）；
- 排查中被两个假象误导过：① 签名修好后 lsd 对同一路径有**负缓存**
  （换新路径立即成功可实锤；清缓存只能重启）；② 本会话沙箱环境里 `open`
  对真 Mach-O 主程序的 app 一律失败（`/bin/echo` 都被拒），**沙箱内
  open 实验全部不可信**，真伪只能靠用户 Finder 实测；
- 教训：`spctl` rejected 对 ad-hoc 属预期不能当结论；判「双击问题」要
  `codesign -v --deep --strict` 先排除签名失配（见上一条），再用
  「同 bundle 换全新路径」对照，最后让用户在 Finder 实测收口。
- 推论：**外发用户「下载→拖进 /Applications→双击」必须 Developer ID 签名
  + 公证**——M6.2/M6.3 是发版硬前提，不是可选优化。

## entitlements 文件不能含 XML 注释（2026-12-14，M6.2）

`codesign --entitlements x.plist` 报
`Failed to parse entitlements: AMFIUnserializeXML: syntax error`——
内核侧 AMFI 解析器不认 XML 注释，plist 必须纯净。文档写在
`xtask/src/codesign.rs` 模块注释里，别写进 plist。

顺带：`codesign -dv` 的输出走 **stderr**（stdout 为空），程序化读取
签名详情要并 stderr；`--deep` 只建议用于校验，正规签名按依赖序显式签。
