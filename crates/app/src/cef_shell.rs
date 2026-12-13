//! CEF 运行时引导 + 顶层窗口 + 标签页（P1 / M0-V1 / M0-V2）。
//!
//! 这一层是**唯一允许出现 CEF 类型的地方**（开发文档 §3 规则 R-E / §11.1）。
//! 领域逻辑仍在 `core-*` 里，本文件只负责把 CEF 对象接起来。
//!
//! 关键约束（D1）：必须走 **Chrome 运行时 + Views**，否则拿不到扩展能力；
//! 反过来也意味着**不能做全自绘（A3）**。CEF 158 的 `Settings` 已无 `chrome_runtime`
//! 字段，开关改由 `--enable-chrome-runtime` 注入。

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use cef::*;

use crate::appdata::{app_paths, cache_root};
use crate::chrome_ui::{Bookmarks, ChromeRoot, Toolbar};
use crate::tab_strip::TabStrip;

#[cfg(target_os = "macos")]
use crate::macos_ns;

/// 窗口标题的后缀。M1.3 起真正的标题由活动标签驱动（见 `TabSet::update_window_title`），
/// 这里只留一个产品名，避免和标签标题混在一起分不清谁是谁。
const WINDOW_TITLE: &str = "Rust Browser";

/// 窗口初始尺寸，与 `SimpleWindowDelegate::initial_bounds` 保持一致。
/// 窗口 bounds 拿不到时（早期回调）用它兜底做标签布局。
const WINDOW_WIDTH: i32 = 1280;
const WINDOW_HEIGHT: i32 = 860;

/// 扩展探针结果的标题前缀。content script 把结果写进 `document.title`，
/// 主进程通过 `DisplayHandler::on_title_change` 接收——比 V8 求值简单得多，
/// 也不需要额外的 native messaging 通道（那是 M2 的事）。
const PROBE_PREFIX: &str = "RBEXT:";
/// M5.2 凭据捕获前缀（ext-password content script → 主进程）。见 `app::passwords`。
const PW_PREFIX: &str = "RBPW:";

pub struct ShellOptions {
    pub url: String,
    /// 显式给每个标签指定 URL（`--urls a,b,c`）。空表示所有标签用 `url`。
    /// 加入它的直接动机是 M1.3 验收：只有各标签加载**标题不同**的页面，
    /// 「标题是否各自同步」才是可观测的。
    pub urls: Vec<String>,
    pub tabs: usize,
    pub ext: Option<PathBuf>,
}

/// 启动参数：CEF 在 `CefInitialize` 内部的回调里需要读它，所以放在进程级。
static OPTIONS: OnceLock<ShellOptions> = OnceLock::new();

/// 是否已收到扩展探针（用于在超时后给出"扩展没加载"的明确结论）。
static PROBE_SEEN: AtomicBool = AtomicBool::new(false);

/// 标签切换进度计数：每执行一次切换任务 +1。
static SWITCH_STEP: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// 标题栏高度（窗口高度 − 内容视图高度）。
    ///
    /// 这个差值必须在启动时量一次存下来：`on_window_bounds_changed` 触发时
    /// AppKit 还没把新尺寸应用到内容视图，此时读 `frame()` 拿到的是**旧值**
    /// （实测窗口缩到 717 后仍读到 805），算出来的页面区域会是错的。
    static TITLEBAR_H: RefCell<i32> = const { RefCell::new(32) };
}

thread_local! {
    /// 窗口在屏幕上的矩形（CEF 的 `bounds_in_screen`，原点在主屏左上），
    /// 供点击探针换算全局坐标。
    static WINDOW_RECT: RefCell<Option<(f64, f64, f64, f64)>> = const { RefCell::new(None) };

    /// 窗口内容视图与尺寸：延迟诊断任务需要。
    /// 放 thread_local 而不是 static：裸指针不满足 Send/Sync，
    /// 而这一层本来就只在 UI 线程访问（与 `TABS` 同理）。
    static WINDOW_VIEW: RefCell<Option<(NsView, i32, i32)>> = const { RefCell::new(None) };
}

// 当前窗口的标签集合。
//
// 必须放在 thread_local：CEF 的 refcounted 对象不实现 Send/Sync，
// 而这些对象只可能在 CEF UI 线程上被访问（所有回调都在该线程）。
thread_local! {
    static TABS: RefCell<Option<TabSet>> = const { RefCell::new(None) };
}
thread_local! {
    /// 待关闭的标签索引队列。标签条的按钮回调只往这里塞，真正的拆除在
    /// `CloseTabTask` 里做——理由见 `request_close`。
    static PENDING_CLOSE: RefCell<std::collections::VecDeque<usize>> =
        const { RefCell::new(std::collections::VecDeque::new()) };
}

/// CEF 运行时形态。Chrome 运行时才能拿到扩展能力（D1），
/// alloy 仅用于 M0 V2 的对照测量，由 `RB_RUNTIME=alloy` 触发。
#[derive(Clone, Copy, PartialEq, Eq)]
enum RuntimeMode {
    Chrome,
    Alloy,
}

fn runtime_mode() -> RuntimeMode {
    match std::env::var("RB_RUNTIME").ok().as_deref() {
        Some("alloy") => RuntimeMode::Alloy,
        _ => RuntimeMode::Chrome,
    }
}

wrap_app! {
    struct BrowserApp {}
    impl App {
        fn on_before_command_line_processing(
            &self,
            process_type: Option<&CefString>,
            command_line: Option<&mut CommandLine>,
        ) {
            // 只在 browser 进程加开关；renderer/utility 子进程不需要也不该重复加。
            if process_type.is_some() {
                return;
            }
            let Some(cmd) = command_line else { return };

            // Chrome 运行时 = 扩展能力的前提（文档 §2、§6 D1）。
            // 保留 alloy 通道仅用于 M0 V2 的对照，正式版本恒为 chrome。
            if runtime_mode() == RuntimeMode::Chrome {
                cmd.append_switch(Some(&CefString::from("enable-chrome-runtime")));
            }
            // 允许运行时安装未打包扩展（M0 V2 的第二条通道，也是 CDP loadUnpacked 的前提）
            cmd.append_switch(Some(&CefString::from("enable-unsafe-extension-debugging")));

            // 开发/演示用：CEF 的 Chrome 运行时会从钥匙串取 `Chromium Safe Storage`
            // 来加密 profile（cookie、本地存储、自动填充）。未签名的本地构建每次启动
            // 都会弹「想使用您储存在钥匙串中的机密信息」，挡住界面——演示和自动化
            // 验证时很碍事。`--use-mock-keychain` 改用一个固定密钥的假钥匙串，不再碰
            // 真钥匙串。
            //
            // **默认关闭**：它会让 profile 加密形同虚设，绝不能在正式构建里悄悄打开。
            // 真要用（首次点一次"始终允许"即可永久生效），显式给 RB_MOCK_KEYCHAIN=1。
            if std::env::var("RB_MOCK_KEYCHAIN").ok().as_deref() == Some("1") {
                cmd.append_switch(Some(&CefString::from("use-mock-keychain")));
                tracing::warn!("已启用 --use-mock-keychain：profile 加密降级，仅限开发/演示");
            }

            // M3 空间级代理：按**当前空间**的清单位置注入。
            //
            // 为什么走命令行而不是 `CefRequestContext::SetProxyConfiguration`：
            // CEF 158 根本没有这个 API（头文件里查过），也没有 per-request 代理回调。
            // 空间上下文本来就是启动时按空间建的，所以代理也按启动配置走，
            // 切空间走"受控重启"——两条状态天然一致，不会出现"缓存是 A、代理是 B"。
            if let Some(proxy) = crate::spaces::current_proxy() {
                if let Some(server) = proxy.server_value() {
                    cmd.append_switch_with_value(
                        Some(&CefString::from("proxy-server")),
                        Some(&CefString::from(server.as_str())),
                    );
                    tracing::info!("空间代理：--proxy-server={server}");
                }
                let bypass = proxy.bypass_value();
                if !bypass.is_empty() {
                    cmd.append_switch_with_value(
                        Some(&CefString::from("proxy-bypass-list")),
                        Some(&CefString::from(bypass.as_str())),
                    );
                    tracing::info!("空间代理：--proxy-bypass-list={bypass}");
                }
            }

            // M6.4 结论：CEF crash reporting（crash_reporter.cfg）在本环境不可用
            // ——cfg 存在即启用进程内 crashpad，实测 network/GPU 子进程立刻陷入
            // 崩溃重启循环直至 FATAL，浏览器瘫痪（证据链见 M6.4 笔记）。
            // 所以这里**不注入任何 crash 开关**；崩溃捕获走系统 ReportCrash，
            // 上传在 `crash_report`（扫描 ~/Library/Logs/DiagnosticReports，opt-in）。

            // M4.1：按**当前空间**的启用状态注入 `--load-extension`。
            //
            // 注意：`CefRequestContext::LoadExtension` 在 CEF 158 里已被移除
            // （见 docs/P1-CEF-踩坑记录.md 的"扩展 API 已消失"一节），所以命令行开关是
            // 仅剩的加载路径。无痕空间默认一条都不注入（ADR-003）。
            // 多个扩展路径用逗号分隔，这是 Chromium 的约定。
            let injected = crate::extensions::enabled_switch_value();
            if let Some(value) = injected {
                cmd.append_switch_with_value(
                    Some(&CefString::from("load-extension")),
                    Some(&CefString::from(value.as_str())),
                );
                tracing::info!("已按空间注入 --load-extension={value}");
            } else if let Some(ext) = OPTIONS.get().and_then(|o| o.ext.as_ref()) {
                // 清单尚未就绪时的兜底：仍是老 PoC 通道，不至于比 M0 更差。
                let path = ext
                    .canonicalize()
                    .unwrap_or_else(|_| ext.clone())
                    .to_string_lossy()
                    .into_owned();
                cmd.append_switch_with_value(
                    Some(&CefString::from("load-extension")),
                    Some(&CefString::from(path.as_str())),
                );
                tracing::info!("已注入 --load-extension={path}（清单兜底）");
            } else {
                tracing::info!("当前空间没有启用的扩展，不注入 --load-extension");
            }
        }

        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(SimpleBrowserProcessHandler::new())
        }
    }
}

wrap_browser_process_handler! {
    struct SimpleBrowserProcessHandler {}
    impl BrowserProcessHandler {
        // 注意：浏览器创建不能在这个回调里做。
        // 它是在 CefInitialize **内部**触发的，此时 profile / Views 都还没到位，
        // browser_view_create 会静默返回空。见 run() 里的 post_task。
        fn on_context_initialized(&self) {
            tracing::info!("on_context_initialized（此处不建窗口）");
        }
    }
}

// 在 CEF UI 线程上执行一次启动流程：建空间上下文 → 等上下文就绪 → 开窗。
wrap_task! {
    struct BootTask {}
    impl Task {
        fn execute(&self) {
            if let Err(e) = create_space_context() {
                tracing::error!("创建空间上下文失败：{e:#}");
                quit_message_loop();
            }
        }
    }
}

// M6.5：更新角标点亮（UI 线程）——update_check 的检查线程 post 过来的。
wrap_task! {
    struct UpdateBadgeTask {}
    impl Task {
        fn execute(&self) {
            let Some(version) = crate::update_check::take_badge_version() else {
                return;
            };
            TABS.with(|cell| {
                if let Some(tb) = cell.borrow().as_ref().and_then(|s| s.toolbar.as_ref()) {
                    tb.set_update_available(&version);
                }
            });
            tracing::info!("更新角标已显示：⬆ v{version}（点击安装）");
        }
    }
}

// M6.5：e2e 剧本模拟"用户点击更新角标"（真实点击由 Toolbar 的 UpdateDelegate 走
// update_check::badge_clicked，两者汇合同一入口，保证按钮链路与 e2e 同一条路）。
wrap_task! {
    struct UpdateApplyTask {}
    impl Task {
        fn execute(&self) {
            crate::update_check::badge_clicked();
        }
    }
}

/// update_check 的检查线程调用：把角标点亮任务投递到 UI 线程。
pub fn post_update_badge() {
    let mut t = UpdateBadgeTask::new();
    post_delayed_task(ThreadId::UI, Some(&mut t), 0);
}

/// e2e 剧本调用：延 2.5s 模拟用户点击更新角标（给窗口起来留时间）。
pub fn post_update_apply() {
    let mut t = UpdateApplyTask::new();
    post_delayed_task(ThreadId::UI, Some(&mut t), 2500);
}

/// M6.5：更新替换完成后投递退出任务——走 run_message_loop 正常返回 →
/// release_cef_objects → CefShutdown 的正规收尾，helper 干净退场，
/// 新实例才不会被 ProcessSingleton 锁挡在 CefInitialize 门外。
pub fn post_update_quit() {
    let mut t = UpdateQuitTask::new();
    post_task(ThreadId::UI, Some(&mut t));
}

wrap_task! {
    struct UpdateQuitTask {}
    impl Task {
        fn execute(&self) {
            quit_message_loop();
        }
    }
}

// M0 V1：定时切换活动标签，验证"一个窗口多个 BrowserView + 共享上下文"是否成立。
wrap_task! {
    struct SwitchTabTask {}
    impl Task {
        fn execute(&self) {
            let target = SWITCH_STEP.fetch_add(1, Ordering::SeqCst);
            TABS.with(|cell| {
                if let Some(set) = cell.borrow_mut().as_mut() {
                    set.switch_to(target);
                }
            });
        }
    }
}

/// 标题栏高度（已 chromeless 时为 0）。点击探针的 dy 一律从**内容区顶部**算，
/// 这样去/不去标题栏都不用改坐标。
fn content_top() -> f64 {
    TITLEBAR_H.with(|c| *c.borrow()) as f64
}

// 点击探针：向标签条中部注入一次真实鼠标点击，验证点击路由。
wrap_task! {
    struct ClickTestTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            {
                let Some((x, y, w, h)) = WINDOW_RECT.with(|c| *c.borrow()) else {
                    tracing::warn!("点击探针：没有窗口屏幕矩形，跳过");
                    return;
                };
                // 三个标签等分宽度。实测：窗口屏幕矩形 y=33 且**含标题栏**，
                // 内容区顶在 y+32，标签条占 y+32..y+66，所以要 +50 才落在按钮上
                // （+20 会点进标题栏——第一版探针就栽在这）。
                tracing::info!(
                    "点击探针：窗口屏幕矩形=({x:.0},{y:.0},{w:.0}×{h:.0})，辅助功能权限={}",
                    macos_ns::is_process_trusted()
                );
                for (label, frac) in [("第 3 个", 5.0 / 6.0), ("第 1 个", 1.0 / 6.0)] {
                    let cx = x + w * frac;
                    let cy = y + content_top() + 20.0;
                    tracing::info!("点击探针：向 ({cx:.0},{cy:.0}) 注入点击，目标 {label}");
                    macos_ns::click(cx, cy);
                    std::thread::sleep(std::time::Duration::from_millis(300));
                }
            }
        }
    }
}

// 定点点击探针：读 `RB_CLICK_AT="dx,dy:备注;dx,dy:备注"`（相对窗口左上，含标题栏）。
//
// **每次点击各自投递一个延迟任务**，而不是在一个任务里 sleep 着连点。
// 这是一个真踩过的坑：任务跑在 CEF 的 UI 线程上，任务里 sleep 会挡住消息循环，
// 期间注入的 CGEvent 全部排在系统队列里，等任务结束才一起被处理——于是
// "主页 → 后退 → 再后退" 三次点击只有一个生效，看起来像按钮坏了。
wrap_task! {
    struct ClickAtTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            {
                let spec = std::env::var("RB_CLICK_AT").unwrap_or_default();
                let items: Vec<String> = spec
                    .split(';')
                    .filter(|s| !s.trim().is_empty())
                    .map(String::from)
                    .collect();
                if items.is_empty() {
                    return;
                }
                let n = items.len() as i64;
                CLICK_QUEUE.with(|q| {
                    let mut q = q.borrow_mut();
                    q.clear();
                    q.extend(items);
                });
                // 间隔 1.6s：一次导航（含标题/地址栏刷新）通常 300~800ms，
                // 留一倍余量，避免"页面还没加载完就点下一个"导致按钮仍禁用。
                for i in 0..n {
                    let mut t = ClickOneTask::new();
                    post_delayed_task(ThreadId::UI, Some(&mut t), i * 1600);
                }
                let mut dump = StateDumpTask::new();
                post_delayed_task(ThreadId::UI, Some(&mut dump), n * 1600 + 1500);
            }
        }
    }
}

thread_local! {
    /// 待执行的点击（按顺序消费）。用队列而不是捕获参数：`wrap_task!` 生成的
    /// 任务只能用 `new()` 构造，塞不进字段。
    static CLICK_QUEUE: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

// 单次点击：从队列取一个，注入后立刻返回，把消息循环让出来。
wrap_task! {
    struct ClickOneTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            {
                let Some(item) = CLICK_QUEUE.with(|q| {
                    let mut q = q.borrow_mut();
                    if q.is_empty() {
                        None
                    } else {
                        Some(q.remove(0))
                    }
                }) else {
                    return;
                };
                let Some((wx, wy, _, _)) = WINDOW_RECT.with(|c| *c.borrow()) else {
                    tracing::warn!("定点点击：没有窗口屏幕矩形，跳过");
                    return;
                };
                let (coords, note) = match item.split_once(':') {
                    Some((c, n)) => (c, n),
                    None => (item.as_str(), ""),
                };
                let mut it = coords.split(',');
                let (Some(dx), Some(dy)) = (it.next(), it.next()) else {
                    return;
                };
                let (Ok(dx), Ok(dy)) = (dx.trim().parse::<f64>(), dy.trim().parse::<f64>()) else {
                    tracing::warn!("定点点击：坐标无法解析 {item:?}");
                    return;
                };
                tracing::info!(
                    "定点点击 {note}：窗口左上 + ({dx:.0},{dy:.0})，辅助功能权限={}",
                    macos_ns::is_process_trusted()
                );
                macos_ns::click(wx + dx, wy + dy);
            }
        }
    }
}

// 加载结束后**延迟**刷新前进/后退可用态。
//
// 为什么不能就地刷：实测同一次导航，`on_load_end` 里 `can_go_back()` 还是 0，
// 2.5 秒后的探针已经是 1 —— Chrome 运行时把历史项提交得比 load_end 晚。
// 就地在 load_end 刷会让后退按钮一直禁用，用户点了没反应（实测踩到）。
wrap_task! {
    struct NavStateTask {}
    impl Task {
        fn execute(&self) {
            let active = TABS.with(|c| c.borrow().as_ref().map(|s| s.active));
            let Some(active) = active else { return };
            let b = CREATED.with(|c| c.borrow().get(active).and_then(|x| x.host.browser()));
            if let Some(b) = b {
                on_nav_state(b.can_go_back() == 1, b.can_go_forward() == 1);
            }
        }
    }
}

// 地址栏回车验证：先点地址栏拿焦点 → 填文本 → 注入回车。
//
// 三步必须分开投递：填文本与回车放在同一个任务里，焦点还没切换过去，
// 回车会落到浏览器视图上（踩过）。
wrap_task! {
    struct AddrFocusTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            {
                let Some((wx, wy, _, _)) = WINDOW_RECT.with(|c| *c.borrow()) else {
                    return;
                };
                // 地址栏在工具栏中部：x=700 一定在输入框内（四个导航键只占 168px）。
                // y 取工具栏中线：标签行 40 + 工具栏 22。
                macos_ns::click(wx + 700.0, wy + content_top() + 62.0);
                tracing::info!("地址栏验证：已点击地址栏取焦点");
            }
        }
    }
}

wrap_task! {
    struct AddrFillTask {}
    impl Task {
        fn execute(&self) {
            let url = std::env::var("RB_ADDR_TEST").unwrap_or_default();
            if url.is_empty() {
                return;
            }
            TABS.with(|cell| {
                if let Some(tb) = cell.borrow().as_ref().and_then(|s| s.toolbar.as_ref()) {
                    tb.set_address(&url);
                }
            });
            let got = TABS.with(|cell| {
                cell.borrow()
                    .as_ref()
                    .and_then(|s| s.toolbar.as_ref())
                    .map(|t| t.address_text())
                    .unwrap_or_default()
            });
            tracing::info!("地址栏验证：已填入 {url}，回读为 {got:?}，准备回车");
        }
    }
}

wrap_task! {
    struct AddrEnterTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            {
                tracing::info!("地址栏验证：注入回车");
                macos_ns::press_return();
            }
        }
    }
}

// 纯代码路径的导航验证：不注入鼠标，直接调 `navigate_active`。
// 鼠标注入会被窗口是否有焦点、按钮是否禁用等外部因素干扰，
// 这个开关只回答"导航链路本身通不通"。
wrap_task! {
    struct NavTestTask {}
    impl Task {
        fn execute(&self) {
            let url = std::env::var("RB_NAV_TEST").unwrap_or_default();
            navigate_active(&url);
            let mut p = NavProbeTask::new();
            post_delayed_task(ThreadId::UI, Some(&mut p), 2500);
        }
    }
}

// 导航态探针：延迟到导航彻底结束后再问一次能不能前进/后退。
// 用来区分"接口永远是 0"和"on_load_end 那一刻还没提交历史项"。
wrap_task! {
    struct NavProbeTask {}
    impl Task {
        fn execute(&self) {
            let active = TABS.with(|c| c.borrow().as_ref().map(|s| s.active));
            let Some(active) = active else { return };
            let b = CREATED.with(|c| c.borrow().get(active).and_then(|x| x.host.browser()));
            match b {
                Some(b) => tracing::info!(
                    "导航态探针：can_go_back={} can_go_forward={} is_loading={}",
                    b.can_go_back(),
                    b.can_go_forward(),
                    b.is_loading()
                ),
                None => tracing::warn!("导航态探针：活动标签没有浏览器"),
            }
        }
    }
}

// 缩放探针：把窗口缩小，验证标签条与子浏览器是否跟着重排。
wrap_task! {
    struct ResizeTestTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            {
                let Some((x, y, w, h)) = WINDOW_RECT.with(|c| *c.borrow()) else {
                    return;
                };
                let Some((parent, _, _)) = WINDOW_VIEW.with(|c| *c.borrow()) else {
                    return;
                };
                let win = macos_ns::ns_window_of(parent);
                // 必须读 AppKit 的真实 frame 再算：CEF 的 bounds_in_screen 原点在左上，
                // 直接喂给 setFrame: 会把窗口整体上移，之后按旧矩形算的点击全落空。
                let Some(f) = macos_ns::window_frame(win) else {
                    tracing::warn!("缩放探针：读不到窗口 frame，跳过");
                    return;
                };
                let new_w = (f.size.width - 240.0).max(400.0);
                let new_h = (f.size.height - 120.0).max(240.0);
                // AppKit 原点在左下：要让窗口**顶部**不动（左上角位置不变，
                // 这样 WINDOW_RECT 仍然可用），y 需要加上高度差。
                let shrunk = macos_ns::Rect {
                    origin: macos_ns::CGPoint {
                        x: f.origin.x,
                        y: f.origin.y + (f.size.height - new_h),
                    },
                    size: macos_ns::CGSize {
                        width: new_w,
                        height: new_h,
                    },
                };
                tracing::info!(
                    "缩放探针：AppKit frame ({:.0},{:.0}) {:.0}×{:.0} → {:.0}×{:.0}（保持顶部不动）",
                    f.origin.x,
                    f.origin.y,
                    f.size.width,
                    f.size.height,
                    new_w,
                    new_h
                );
                let _ = (x, y, w, h);
                macos_ns::set_window_frame(win, shrunk);
                // 800ms 后再 dump 一次视图树，用于确认子浏览器 frame 真的跟着变了。
                let mut diag = DiagnoseTask::new();
                post_delayed_task(ThreadId::UI, Some(&mut diag), 800);
            }
        }
    }
}

// chromeless 之后的内容区重排。
//
// 去掉系统标题栏会让内容视图从"窗口高 − 32"变成整窗高，而窗口创建时的
// `h` 是旧值。这里重新问 AppKit 要一次真实内容区尺寸，再按"顶栏两行（或三行）"
// 重算页面区——否则页面底部会留下一条 32px 的空白。
wrap_task! {
    struct ReflowTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            {
                let Some((parent, _, _)) = WINDOW_VIEW.with(|c| *c.borrow()) else {
                    return;
                };
                let Some(f) = macos_ns::frame(parent) else { return };
                let (w, h) = (f.size.width as i32, f.size.height as i32);
                if w <= 0 || h <= 0 {
                    tracing::warn!("重排：内容区尺寸异常 {w}x{h}，跳过");
                    return;
                }
                WINDOW_VIEW.with(|c| *c.borrow_mut() = Some((parent, w, h)));
                // 窗口矩形必须在这里重新取：去掉标题栏会让 AppKit 调整窗口 frame，
                // 创建时记下的 y 就不再是"内容区顶部"，之后所有定点点击都会偏。
                TABS.with(|cell| {
                    let sr = cell
                        .borrow()
                        .as_ref()
                        .map(|s| View::from(&s.window.clone()).bounds_in_screen());
                    if let Some(sr) = sr {
                        WINDOW_RECT.with(|c| {
                            *c.borrow_mut() = Some((
                                sr.x as f64,
                                sr.y as f64,
                                sr.width as f64,
                                sr.height as f64,
                            ))
                        });
                        tracing::info!(
                            "chromeless 后窗口屏幕矩形：({},{},{},{})",
                            sr.x,
                            sr.y,
                            sr.width,
                            sr.height
                        );
                    }
                });
                TABS.with(|cell| {
                    let mut b = cell.borrow_mut();
                    let Some(set) = b.as_mut() else { return };
                    set.content_h = h;
                    set.page_w = w;
                    set.page_h = (h - chrome_h(set.bookmarks_shown)).max(1);
                    set.apply_page_bounds();
                    if let Some(s) = set.strip.as_ref() {
                        s.relayout(w);
                    }
                    if let Some(t) = set.toolbar.as_ref() {
                        t.relayout();
                    }
                    if let Some(r) = set.root.as_ref() {
                        r.layout();
                    }
                    tracing::info!(
                        "内容区重排：{w}x{h}，顶栏 {}（书签栏{}），页面区高 {}",
                        chrome_h(set.bookmarks_shown),
                        if set.bookmarks_shown { "展开" } else { "隐藏" },
                        set.page_h
                    );
                });
            }
        }
    }
}

// M1 布局诊断：等所有视图挂好之后，把窗口视图树打出来。
wrap_task! {
    struct DiagnoseTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            {
                let Some((parent, w, h)) = WINDOW_VIEW.with(|c| *c.borrow()) else {
                    return;
                };
                let parent = &parent;
                tracing::info!("=== 窗口视图树（下→上）===");
                for line in macos_ns::dump_tree(*parent, 3) {
                    tracing::info!("  {line}");
                }
                // `hitTest:` 接收的是**接收者父视图**坐标系里的点，
                // 所以要对内容视图的父视图发起，点坐标仍用内容视图坐标
                // （内容视图自身 origin 为 0,0，两者重合）。
                // 标签条在顶部：AppKit 原点在左下，故 y 取 h - 17。
                let host = macos_ns::superview(*parent);
                let hit_strip = macos_ns::hit_test(host, (w / 2) as f64, (h - STRIP_HEIGHT / 2) as f64);
                let hit_page = macos_ns::hit_test(host, (w / 2) as f64, (h / 2) as f64);
                tracing::info!(
                    "命中测试：标签条区 → {}；页面区 → {}",
                    macos_ns::class_name(hit_strip),
                    macos_ns::class_name(hit_page)
                );
                // 三块顶栏的真实 bounds：Views 的布局是"父布局决定子 bounds"，
                // `set_bounds` 之后父布局可能改写它，只有 show 之后读到的才是真的。
                TABS.with(|c| {
                    let cell = c.borrow();
                    let Some(set) = cell.as_ref() else { return };
                    for (name, b) in [
                        ("标签条", set.strip.as_ref().map(|s| s.panel_bounds())),
                        ("工具栏", set.toolbar.as_ref().map(|t| t.panel_bounds())),
                        ("书签栏", set.bookmarks.as_ref().map(|b| b.panel_bounds())),
                    ] {
                        match b {
                            Some((x, y, w, h)) => {
                                tracing::info!("  {name} bounds=({x},{y},{w},{h})")
                            }
                            None => tracing::info!("  {name} 未创建"),
                        }
                    }
                    if let Some(tb) = set.toolbar.as_ref() {
                        for (i, (x, y, w, h)) in tb.child_bounds().iter().enumerate() {
                            tracing::info!("    工具栏[{i}] ({x},{y},{w},{h})");
                        }
                    }
                    // 标签行的子视图：0..2 是红黄绿，随后 tab/× 交替，末位 ＋。
                    // 定点点击的坐标只能从这里取（硬编码一律会偏）。
                    if let Some(s) = set.strip.as_ref() {
                        for (i, (x, y, w, h)) in s.child_bounds().iter().enumerate() {
                            tracing::info!("    标签行[{i}] ({x},{y},{w},{h})");
                        }
                    }
                    if let Some(bm) = set.bookmarks.as_ref() {
                        for (i, (x, y, w, h)) in bm.child_bounds().iter().enumerate() {
                            tracing::info!("    书签栏[{i}] ({x},{y},{w},{h})");
                        }
                    }
                });
            }
        }
    }
}

// 扩展探针超时：给 content script 足够时间注入并回传，仍未收到就下结论。
wrap_task! {
    struct ProbeTimeoutTask {}
    impl Task {
        fn execute(&self) {
            if PROBE_SEEN.load(Ordering::SeqCst) {
                return;
            }
            tracing::warn!(
                "超时未收到扩展探针：扩展未被加载，或 content script 未注入（M0 V2 为否定结论）"
            );
        }
    }
}

// --- M1.3 验收用任务 ----------------------------------------------------
//
// 这里直接调 `request_*` 而不注入鼠标点击，是刻意的分工：
// 「点击能路由到正确的按钮」由 M1.2 的 ClickTestTask 证过一次；
// M1.3 要证的是**增删后的索引不变量**——这件事必须在 TabSet 这一层触发，
// 从外部点击反而会混入"点歪了"这种无关噪音。

wrap_task! {
    struct StateDumpTask {}
    impl Task {
        fn execute(&self) {
            TABS.with(|cell| {
                if let Some(set) = cell.borrow().as_ref() {
                    set.dump_state("定时");
                }
            });
        }
    }
}

wrap_task! {
    struct NewTabTask {}
    impl Task {
        fn execute(&self) {
            request_new();
        }
    }
}

// 固定关第 1 个：「关前面的标签导致活动索引前移」是最容易写错的分支。
wrap_task! {
    struct CloseFirstTabTask {}
    impl Task {
        fn execute(&self) {
            request_close(0);
        }
    }
}

/// M1.3 的自动化剧本。时间轴（毫秒，相对窗口创建）：
///
/// ```text
/// 2500  状态快照（应有 3 个标签，active=1）
/// 4000  新建标签            → 4 个，active=4
/// 6000  状态快照
/// 7500  关闭第 1 个          → 3 个，active 前移到 3
/// 9000  状态快照
/// 10500 关闭第 1 个          → 2 个，active 前移到 2
/// 12000 状态快照
/// 13500 关闭第 1 个          → 1 个，active=1
/// 15000 状态快照
/// 16500 再关第 1 个          → 应被拒绝（M1 约定：不自动关窗）
/// ```
fn schedule_m13_test() {
    let steps: [(i64, &str); 10] = [
        (2500, "dump"),
        (4000, "new"),
        (6000, "dump"),
        (7500, "close"),
        (9000, "dump"),
        (10500, "close"),
        (12000, "dump"),
        (13500, "close"),
        (15000, "dump"),
        (16500, "close"),
    ];
    for (delay, kind) in steps {
        match kind {
            "new" => {
                let mut t = NewTabTask::new();
                post_delayed_task(ThreadId::UI, Some(&mut t), delay);
            }
            "close" => {
                let mut t = CloseFirstTabTask::new();
                post_delayed_task(ThreadId::UI, Some(&mut t), delay);
            }
            _ => {
                let mut t = StateDumpTask::new();
                post_delayed_task(ThreadId::UI, Some(&mut t), delay);
            }
        }
    }
}

// --- M1.10 验收用任务（书签落盘）---------------------------------------

/// 工具栏子视图的顺序（`Toolbar::create` 里的入列顺序）。
///
/// `← → ⟳ ⌂` 是 0..=3，地址栏是 4（flex=1，最宽），`☆` 是 5，`▤` 是 6。
const TOOLBAR_STAR_IDX: usize = 5;
/// 工具栏子视图里 ▤（书签栏显隐开关）的下标。
const TOOLBAR_BAR_TOGGLE_IDX: usize = 6;

/// 取工具栏子视图的实时 bounds。
fn toolbar_child_bounds() -> Vec<(i32, i32, i32, i32)> {
    TABS.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|s| s.toolbar.as_ref())
            .map(|t| t.child_bounds())
            .unwrap_or_default()
    })
}

/// 取书签栏子视图的实时 bounds。
fn bookmark_child_bounds() -> Vec<(i32, i32, i32, i32)> {
    TABS.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|s| s.bookmarks.as_ref())
            .map(|b| b.child_bounds())
            .unwrap_or_default()
    })
}

// 点工具栏的 ☆（收藏）按钮。
//
// 坐标由**实时子视图 bounds** 算出来，不写死像素——窗口尺寸、缩放、
// 标签数变了都不用改这里。
//
// 分两步（激活 → 等一拍 → 点）是有原因的：macOS 上"窗口不是 key 窗口"
// 时的那次点击只会被用来激活窗口，**不会**送到控件上。实测踩过：
// activate_app() 之后立刻点，☆ 没反应；隔半秒再点就正常了。
wrap_task! {
    struct BookmarkProbeClickStarTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            {
                macos_ns::activate_app();
                let mut t = BookmarkProbeDoClickStarTask::new();
                post_delayed_task(ThreadId::UI, Some(&mut t), 700);
            }
        }
    }
}

// 真正落点的那一下（延后 700ms，避开"首次点击只激活窗口"）。
wrap_task! {
    struct BookmarkProbeDoClickStarTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            {
                let Some((cx, cy)) = star_screen_point() else {
                    tracing::warn!("书签验收：算不出 ☆ 的位置");
                    return;
                };
                tracing::info!("书签验收：向 ({cx:.0},{cy:.0}) 注入点击（☆ 收藏按钮）");
                macos_ns::click(cx, cy);
                // 没生效就再来一次（激活竞争、布局未稳都可能吃掉第一下）。
                let mut v = BookmarkProbeVerifyStarTask::new();
                post_delayed_task(ThreadId::UI, Some(&mut v), 900);
            }
        }
    }
}

// 检查 ☆ 有没有变成 ★；没有就重试一次点击。
wrap_task! {
    struct BookmarkProbeVerifyStarTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            {
                let star = TABS.with(|cell| {
                    cell.borrow()
                        .as_ref()
                        .and_then(|s| s.toolbar.as_ref())
                        .map(|t| t.star_text())
                });
                tracing::info!("书签验收：点击后星标={star:?}");
                if star.as_deref() == Some("★") {
                    return;
                }
                let tries = PROBE_STAR_TRIES.with(|c| {
                    let mut c = c.borrow_mut();
                    *c += 1;
                    *c
                });
                if tries > 2 {
                    tracing::error!("书签验收：点了 {tries} 次 ☆ 都没生效");
                    return;
                }
                tracing::warn!("书签验收：☆ 没生效，重试第 {tries} 次");
                macos_ns::activate_app();
                let mut t = BookmarkProbeDoClickStarTask::new();
                post_delayed_task(ThreadId::UI, Some(&mut t), 700);
            }
        }
    }
}

thread_local! {
    /// ☆ 点击的重试次数（验收探针用）。
    static PROBE_STAR_TRIES: RefCell<u32> = const { RefCell::new(0) };
    /// 点书签的重试次数（验收探针用）。
    static PROBE_NAV_TRIES: RefCell<u32> = const { RefCell::new(0) };
}

/// 按钮内取点用的横向偏移（像素）。
///
/// **不要点按钮框的中心**：CEF 的 `LabelButton` 在 macOS 上是"文字 + 点击热区"，
/// 文字左对齐、左侧留 ~7px 内边距，框中心落在文字右侧的空白上——点中心等于
/// 点空气。实测：☆ 按钮框是 x=1202..1238，字形却在 1209..1220，
/// 点 1220（框中心）没反应，点 1214（框左 +12，落在字形上）才触发。
const LABEL_CLICK_DX: f64 = 12.0;

/// 工具栏 ☆ 按钮的屏幕坐标（取在字形上）。
fn star_screen_point() -> Option<(f64, f64)> {
    let (wx, wy, _, _) = WINDOW_RECT.with(|c| *c.borrow())?;
    let bounds = toolbar_child_bounds();
    let &(x, y, _w, h) = bounds.get(TOOLBAR_STAR_IDX)?;
    // 工具栏是第 2 行：窗口顶 + 标签行高 + 工具栏内坐标。
    Some((
        wx + x as f64 + LABEL_CLICK_DX,
        wy + TAB_H as f64 + y as f64 + h as f64 / 2.0,
    ))
}

/// 书签栏第 1 项的屏幕坐标（取在文字上）。
fn bookmark_first_screen_point() -> Option<(f64, f64)> {
    let (wx, wy, _, _) = WINDOW_RECT.with(|c| *c.borrow())?;
    let bounds = bookmark_child_bounds();
    let &(x, y, _w, h) = bounds.first()?;
    // 书签栏是第 3 行：窗口顶 + 标签行高 + 工具栏高 + 书签栏内坐标。
    Some((
        wx + x as f64 + LABEL_CLICK_DX,
        wy + (TAB_H + TOOLBAR_H) as f64 + y as f64 + h as f64 / 2.0,
    ))
}

// 点工具栏的 ▤（书签栏显隐开关）：用来验"重启后书签栏能显示已存的书签"。
wrap_task! {
    struct BookmarkProbeExpandBarTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            {
                macos_ns::activate_app();
                let mut t = BookmarkProbeDoExpandBarTask::new();
                post_delayed_task(ThreadId::UI, Some(&mut t), 700);
            }
        }
    }
}

// 真正落点的那一下。
wrap_task! {
    struct BookmarkProbeDoExpandBarTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            {
                let Some((wx, wy, _, _)) = WINDOW_RECT.with(|c| *c.borrow()) else {
                    return;
                };
                let bounds = toolbar_child_bounds();
                let Some(&(x, y, _w, h)) = bounds.get(TOOLBAR_BAR_TOGGLE_IDX) else {
                    tracing::warn!("书签验收：找不到 ▤");
                    return;
                };
                let cx = wx + x as f64 + LABEL_CLICK_DX;
                let cy = wy + TAB_H as f64 + y as f64 + h as f64 / 2.0;
                tracing::info!("书签验收：向 ({cx:.0},{cy:.0}) 注入点击（▤ 书签栏开关）");
                macos_ns::click(cx, cy);
            }
        }
    }
}

// --- M2.1 验收用任务（书签导入向导）-------------------------------------

// 探查书签栏末尾的「导入」按钮：它在不在、文本是什么、坐标在哪。
wrap_task! {
    struct ImportProbeTask {}
    impl Task {
        fn execute(&self) {
            let text = TABS.with(|cell| {
                cell.borrow()
                    .as_ref()
                    .and_then(|s| s.bookmarks.as_ref())
                    .and_then(|b| b.import_button_text())
            });
            tracing::info!("M2.1 验收：导入按钮文本={text:?}");
            tracing::info!("M2.1 验收：书签栏子视图={:?}", bookmark_child_bounds());
            let shown = TABS.with(|c| c.borrow().as_ref().is_some_and(|s| s.bookmarks_shown));
            tracing::info!("M2.1 验收：书签栏可见={shown}");
        }
    }
}

// 真实点击「导入」按钮。
//
// 分两步（激活 → 等一拍 → 点）的原因与 M1.10 相同：
// macOS 上窗口不是 key 窗口时，第一次点击只负责激活窗口，事件被系统吞掉。
wrap_task! {
    struct ImportProbeActivateTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            {
                macos_ns::activate_app();
                let mut t = ImportProbeClickTask::new();
                post_delayed_task(ThreadId::UI, Some(&mut t), 700);
            }
        }
    }
}

// 真正落点的那一下：点书签栏最后一个子视图（导入按钮）。
wrap_task! {
    struct ImportProbeClickTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            {
                let Some((wx, wy, _, _)) = WINDOW_RECT.with(|c| *c.borrow()) else {
                    tracing::warn!("M2.1 验收：拿不到窗口坐标");
                    return;
                };
                let bounds = bookmark_child_bounds();
                let Some(&(x, y, _w, h)) = bounds.last() else {
                    tracing::warn!("M2.1 验收：书签栏里没有按钮");
                    return;
                };
                // 点击落在文字左侧（LABEL_CLICK_DX），不是框中心——
                // LabelButton 的框中心不一定是文字所在处（M1.10 踩过）。
                let cx = wx + x as f64 + LABEL_CLICK_DX;
                let cy = wy
                    + (TAB_H + TOOLBAR_H) as f64
                    + y as f64
                    + h as f64 / 2.0;
                tracing::info!(
                    "M2.1 验收：向 ({cx:.0},{cy:.0}) 注入点击（书签栏末尾 = 导入按钮）"
                );
                // 命中测试：确认那个点上真的有东西（否则点击会被系统当空白吃掉）。
                if let Some((parent, _, _)) = WINDOW_VIEW.with(|c| *c.borrow()) {
                    if let Some(f) = macos_ns::frame(parent) {
                        let px = cx - wx;
                        let py = f.size.height - (cy - wy);
                        let hit = macos_ns::hit_test(parent, px, py);
                        tracing::info!(
                            "M2.1 验收 命中测试[导入按钮]：屏幕({cx:.0},{cy:.0}) → 内容视图({px:.0},{py:.0}) → {}",
                            macos_ns::class_name(hit)
                        );
                    }
                }
                macos_ns::click(cx, cy);
            }
        }
    }
}

// 点完之后的收尾探针：看文件选择框有没有弹出来。
wrap_task! {
    struct ImportProbeAfterTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            {
                // NSOpenPanel 是系统模态窗：它出现时，key window 会变成它自己。
                let title = macos_ns::key_window_title();
                tracing::info!("M2.1 验收：点击后 key window 标题={title:?}");
                tracing::info!(
                    "M2.1 验收：key window class={:?}",
                    macos_ns::key_window_class()
                );
            }
        }
    }
}

// 驱动文件选择框完成一次**真实选择**（M2.1.1 回归用）。
//
// # 为什么必须放到独立线程
//
// `NSOpenPanel.runModal` 会跑一个**嵌套事件循环**，把 CEF 的 UI 线程整个
// 阻塞住——在面板关闭之前，CEF 排程的任务**一个都不会执行**。
// 所以"往面板里敲路径、敲回车"这件事，只能由**面板外面**的线程来做：
// 事件投递进本进程的事件队列，嵌套模态循环会照常派发它们。
//
// 投递用 `CGEventPostToPid(本进程 PID)`（`macos_ns::type_text` /
// `press_return` 内部就是这么做），不依赖进程是否前台。
wrap_task! {
    struct ImportDriveTask {}
    impl Task {
        fn execute(&self) {
            let expected = std::env::var("RB_IMPORT_PATH")
                .ok()
                .filter(|p| !p.is_empty());
            std::thread::spawn(move || {
                // 等面板真的弹出来（点击 → 120ms 排程 → 面板出现）。
                std::thread::sleep(std::time::Duration::from_millis(2500));

                // 第一步：清掉可能盖在面板上的**钥匙串授权对话框**。
                //
                // 它是 CEF 索取 "Chromium Safe Storage" 时弹的系统对话框，
                // 属于另一个进程，会挡住整个界面。Esc 等于点"拒绝"——
                // **不授予任何权限**，只是把它关掉。
                //
                // 只在这个对话框出现时才按 Esc，不会误伤我们自己的面板。
                for _ in 0..20 {
                    if macos_ns::keychain_prompt_visible() {
                        tracing::info!("M2.1 验收：检测到钥匙串授权对话框，按 Esc 拒绝");
                        macos_ns::press_escape();
                        std::thread::sleep(std::time::Duration::from_millis(600));
                    } else {
                        break;
                    }
                }

                // 第二步：确认面板。
                //
                // 面板打开时会自动选中列表里的某一项（目标目录里只放一个文件时，
                // 必然选中它），所以只要回车确认即可。
                //
                // 试过用 `/`（前往文件夹）+ 敲路径的方式驱动面板，**不靠谱**：
                // 实测按 `/` 会让模态会话**提前返回**，面板状态不一致。
                // 现在改成：用 CoreFoundation 生成书签数据写进 app 的 defaults
                // （`NSOSPLastRootDirectory`），让面板直接开在目标目录。
                tracing::info!("M2.1 验收：回车（确认面板里选中的文件，期望 {expected:?}）");
                macos_ns::press_return();
                std::thread::sleep(std::time::Duration::from_millis(1500));
                tracing::info!("M2.1 验收：回车（兜底再确认一次）");
                macos_ns::press_return();
            });
        }
    }
}

// 导入跑完之后的收尾核验：书签库里应当多出导入的条目。
wrap_task! {
    struct ImportVerifyTask {}
    impl Task {
        fn execute(&self) {
            let Some(svc) = crate::bookmarks::service() else {
                tracing::error!("M2.1 验收：拿不到书签库");
                return;
            };
            let items = svc.bar_items();
            tracing::info!("M2.1 验收：导入后书签栏条目数={}", items.len());
            for it in items.iter().take(8) {
                tracing::info!(
                    "M2.1 验收：书签栏项「{}」{}", it.name,
                    it.url.clone().unwrap_or_else(|| "(文件夹)".into())
                );
            }
        }
    }
}

// 点书签栏的第 1 项（收藏后书签栏会自动展开）。
//
// 分两步（激活 → 等一拍 → 点）：macOS 上窗口不是 key 窗口时，
// 第一次点击只负责激活窗口，事件会被系统吞掉。
wrap_task! {
    struct BookmarkProbeClickBarTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            {
                macos_ns::activate_app();
                let mut t = BookmarkProbeDoClickBarTask::new();
                post_delayed_task(ThreadId::UI, Some(&mut t), 700);
            }
        }
    }
}

// 真正落点的那一下。
wrap_task! {
    struct BookmarkProbeDoClickBarTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            {
                let Some((cx, cy)) = bookmark_first_screen_point() else {
                    tracing::warn!("书签验收：书签栏里没有按钮");
                    return;
                };
                tracing::info!("书签验收：向 ({cx:.0},{cy:.0}) 注入点击（书签栏第 1 项）");
                macos_ns::click(cx, cy);
            }
        }
    }
}

// 打印书签相关状态（文件、书库内容、星标、书签栏）。
wrap_task! {
    struct BookmarkProbeDumpTask {}
    impl Task {
        fn execute(&self) {
            let Some(svc) = crate::bookmarks::service() else {
                tracing::warn!("书签验收：拿不到书签库");
                return;
            };
            tracing::info!("书签验收：书签文件={}", svc.path().display());
            let items = svc.bar_items();
            tracing::info!("书签验收：书库共 {} 项", items.len());
            for (i, it) in items.iter().enumerate() {
                tracing::info!(
                    "  [{i}] id={} name={:?} url={:?} 文件夹={}",
                    it.id,
                    it.name,
                    it.url,
                    it.is_folder
                );
            }
            if let Ok(raw) = std::fs::read_to_string(svc.path()) {
                let head: String = raw.chars().take(500).collect();
                tracing::info!("书签验收：文件内容（截断）：{head}");
            } else {
                tracing::info!("书签验收：书签文件不存在（还没收藏过？）");
            }
            let star = TABS.with(|cell| {
                cell.borrow()
                    .as_ref()
                    .and_then(|s| s.toolbar.as_ref())
                    .map(|t| t.star_text())
            });
            tracing::info!("书签验收：星标={star:?}");
            let shown = TABS.with(|c| c.borrow().as_ref().is_some_and(|s| s.bookmarks_shown));
            tracing::info!(
                "书签验收：书签栏可见={shown}，子视图={:?}",
                bookmark_child_bounds()
            );

            // 命中测试：把"打算点的位置"换算成内容视图坐标，看那里到底是哪个视图。
            #[cfg(target_os = "macos")]
            {
                if let Some((parent, _, _)) = WINDOW_VIEW.with(|c| *c.borrow()) {
                    if let Some(f) = macos_ns::frame(parent) {
                        let (wx, wy, _, _) = WINDOW_RECT.with(|c| *c.borrow()).unwrap_or((0.0, 0.0, 0.0, 0.0));
                        for (label, pt) in [
                            ("☆ 收藏", star_screen_point()),
                            ("书签栏第 1 项", bookmark_first_screen_point()),
                        ] {
                            let Some((cx, cy)) = pt else { continue };
                            // 屏幕坐标（左上原点）→ 内容视图坐标（左下原点）。
                            let px = cx - wx;
                            let py = f.size.height - (cy - wy);
                            let hit = macos_ns::hit_test(parent, px, py);
                            tracing::info!(
                                "书签验收 命中测试[{label}]：屏幕({cx:.0},{cy:.0}) → 内容视图({px:.0},{py:.0}) → {}",
                                macos_ns::class_name(hit)
                            );
                        }
                    }
                    for line in macos_ns::dump_tree(parent, 3) {
                        tracing::info!("书签验收 视图树：{line}");
                    }
                }
            }
        }
    }
}

// 打印活动标签当前 URL（验证"点书签能导航"）。
wrap_task! {
    struct BookmarkProbeUrlTask {}
    impl Task {
        fn execute(&self) {
            tracing::info!("书签验收：活动标签 URL={:?}", active_url());
        }
    }
}

// 验证"点书签"有没有真的导航：当前 URL 应该等于被点的那个书签地址。
wrap_task! {
    struct BookmarkProbeVerifyNavTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            {
                let Some(svc) = crate::bookmarks::service() else { return };
                let Some(target) = svc.bar_items().first().and_then(|i| i.url.clone()) else {
                    tracing::warn!("书签验收：书库是空的，没法验证导航");
                    return;
                };
                let current = active_url().unwrap_or_default();
                tracing::info!("书签验收：当前 URL={current:?}，期望={target:?}");
                if current == target {
                    tracing::info!("书签验收：点书签导航成功");
                    return;
                }
                let tries = PROBE_NAV_TRIES.with(|c| {
                    let mut c = c.borrow_mut();
                    *c += 1;
                    *c
                });
                if tries > 2 {
                    tracing::error!("书签验收：点了 {tries} 次书签都没导航过去");
                    return;
                }
                tracing::warn!("书签验收：没导航过去，重试第 {tries} 次");
                macos_ns::activate_app();
                let mut t = BookmarkProbeDoClickBarTask::new();
                post_delayed_task(ThreadId::UI, Some(&mut t), 700);
            }
        }
    }
}

// 把活动标签导航到别处（证明"点书签"真的能导航，而不是停在原地）。
wrap_task! {
    struct BookmarkProbeNavigateTask {}
    impl Task {
        fn execute(&self) {
            let url = std::env::var("RB_BOOKMARK_NAV_URL").unwrap_or_default();
            if url.is_empty() {
                tracing::warn!("书签验收：没有 RB_BOOKMARK_NAV_URL，跳过导航");
                return;
            }
            tracing::info!("书签验收：导航到 {url}");
            navigate_active(&url);
        }
    }
}

/// M1.10 的自动化剧本（毫秒，相对窗口创建）。
///
/// ```text
/// 3000  状态快照（书签库应为空，☆ 未收藏）
/// 4500  点 ☆（收藏）
/// 7000  状态快照（书库应有 1 项，☆ 变 ★，书签栏展开）
/// 8000  导航到别的页面（不然"点书签"看不出有没有导航）
/// 10000 活动 URL（应是"别的页面"）
/// 11000 点书签栏第 1 项（应触发导航）
/// 14000 活动 URL（应变回被收藏的那个地址）
/// ```
fn schedule_bookmark_test() {
    let steps: [(i64, u8); 8] = [
        (3000, 0),
        (4500, 1),
        (7000, 0),
        (8000, 4),
        (10000, 3),
        (11000, 2),
        (13000, 5),
        (14000, 3),
    ];
    for (delay, kind) in steps {
        match kind {
            1 => {
                let mut t = BookmarkProbeClickStarTask::new();
                post_delayed_task(ThreadId::UI, Some(&mut t), delay);
            }
            2 => {
                let mut t = BookmarkProbeClickBarTask::new();
                post_delayed_task(ThreadId::UI, Some(&mut t), delay);
            }
            3 => {
                let mut t = BookmarkProbeUrlTask::new();
                post_delayed_task(ThreadId::UI, Some(&mut t), delay);
            }
            4 => {
                let mut t = BookmarkProbeNavigateTask::new();
                post_delayed_task(ThreadId::UI, Some(&mut t), delay);
            }
            5 => {
                let mut t = BookmarkProbeVerifyNavTask::new();
                post_delayed_task(ThreadId::UI, Some(&mut t), delay);
            }
            _ => {
                let mut t = BookmarkProbeDumpTask::new();
                post_delayed_task(ThreadId::UI, Some(&mut t), delay);
            }
        }
    }
}

wrap_request_context_handler! {
    struct SpaceContextHandler {}
    impl RequestContextHandler {
        // 上下文初始化完成 = BrowserView 可以安全创建的信号（D2 每空间一个上下文）。
        fn on_request_context_initialized(&self, request_context: Option<&mut RequestContext>) {
            let url = OPTIONS
                .get()
                .map(|o| o.url.as_str())
                .unwrap_or("about:blank");
            // VerifyBrowserContext() 遇到非 UI 线程时只 DCHECK、不打日志，Release 下静默失败，
            // 表现为 browser_view_create 返回空。所以这里必须显式确认线程。
            let on_ui = currently_on(ThreadId::UI) == 1;
            tracing::info!("空间上下文已初始化（UI 线程={on_ui}），开始创建窗口");
            if !on_ui {
                tracing::error!("不在 CEF UI 线程上，放弃创建窗口");
                return;
            }
            if let Err(e) = create_window(url, request_context) {
                tracing::error!("创建窗口失败：{e:#}");
                quit_message_loop();
            }
        }
    }
}

wrap_life_span_handler! {
    struct SimpleLifeSpanHandler {}
    impl LifeSpanHandler {
        fn on_after_created(&self, browser: Option<&mut Browser>) {
            if let Some(b) = browser {
                tracing::info!("CEF 浏览器实例已创建 id={}", b.identifier());
                register_child_browser(b);
                verify_tab_contexts();
            }
            // 浏览器是异步就绪的：新建标签后 `switch_to` 可能先跑，
            // 那时它还没进 CREATED，页面会停在"隐藏"。这里补一次同步。
            TABS.with(|cell| {
                if let Some(set) = cell.borrow_mut().as_mut() {
                    set.on_child_ready();
                }
            });
        }

        /// 浏览器即将被销毁。这是**唯一可靠**知道"某个子浏览器死了"的时机：
        /// 关标签是我们主动触发的（`close_tab` 已经把 CREATED 里的条目摘了），
        /// 但页面崩溃、被扩展关闭等**非主动**路径只有这里能观测到。
        ///
        /// 所以这里只做两件事：记一笔日志（区分主动关 / 非主动死），
        /// 以及清掉该 id 的 URL 缓存。**不动 CREATED 的顺序**——
        /// 索引是标签条与浏览器的对应关系，浏览器自己没了不代表标签没了，
        /// 在这里重排会把标签点串（M1.3 已经踩过这个坑）。
        fn on_before_close(&self, browser: Option<&mut Browser>) {
            let Some(b) = browser else { return };
            let id = b.identifier();
            // 三态判定，顺序不能换：
            // ① 查"主动关闭登记表"：登记过 = 用户关掉了这个标签；
            // ② 应用正在退出 = 窗口关闭连带关掉的；
            // ③ 都不是 → **意外销毁**（渲染进程崩溃、被扩展关闭），
            //    这是崩溃隔离要抓的信号，也是 M1 DoD 的验收对象。
            let closed_by_user = CLOSING.with(|c| c.borrow_mut().remove(&id));
            let quitting = QUITTING.get();
            let reason = if closed_by_user {
                "用户关闭标签"
            } else if quitting {
                "应用退出中"
            } else {
                "意外销毁（崩溃或被外部关闭）"
            };
            tracing::info!("浏览器关闭前：id={id}（{reason}）");
            LAST_URL.with(|m| {
                m.borrow_mut().remove(&id);
            });
            LAST_TITLE.with(|m| {
                m.borrow_mut().remove(&id);
            });
        }
    }
}

wrap_load_handler! {
    struct SimpleLoadHandler {}
    impl LoadHandler {
        /// 加载状态变化：驱动工具栏「刷新 ⟳ ↔ 停止 ✕」的切换。
        ///
        /// 只跟**活动标签**走——后台标签在加载时不该把工具栏变成"停止"，
        /// 否则用户会点到一个跟当前页面无关的按钮。
        fn on_loading_state_change(
            &self,
            browser: Option<&mut Browser>,
            is_loading: ::std::os::raw::c_int,
            can_go_back: ::std::os::raw::c_int,
            can_go_forward: ::std::os::raw::c_int,
        ) {
            let Some(b) = browser else { return };
            let is_active = TABS.with(|c| {
                let cell = c.borrow();
                let Some(set) = cell.as_ref() else { return false };
                CREATED.with(|cc| {
                    cc.borrow()
                        .iter()
                        .position(|x| x.id == b.identifier())
                        .map(|idx| idx == set.active)
                        .unwrap_or(false)
                })
            });
            if !is_active {
                return;
            }
            set_loading_state(is_loading != 0);
        }

        fn on_load_end(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            http_status_code: ::std::os::raw::c_int,
        ) {
            let Some(f) = frame else { return };
            if f.is_main() != 1 {
                return;
            }
            // 只报主框架，子框架噪音太多。
            // 注意：Frame::url() 返回 CefStringUserfreeUtf16，没有 String 转换。
            let id = browser.as_ref().map(|b| b.identifier()).unwrap_or(-1);
            tracing::info!("主框架加载完成 (HTTP {http_status_code}) browser={id}");
            // 记录访问（ADR-002：历史按空间落库）。
            //
            // URL 取 `LAST_URL`（`on_address_change` 记下的主框架地址），
            // 而不是 `Frame::url()`：后者返回 `CefStringUserfreeUtf16`，
            // 转成 String 麻烦，而 `LAST_URL` 记的就是同一个主框架地址。
            if let Some(url) = LAST_URL.with(|m| m.borrow().get(&id).cloned()) {
                let title = LAST_TITLE.with(|m| m.borrow().get(&id).cloned());
                crate::history::record_visit(&url, title.as_deref().unwrap_or(""));
                // M5.3：登录页加载完成且有候选凭据时弹填充气泡。
                if let Some((site, user)) = crate::passwords::maybe_prompt_fill(&url) {
                    request_fill_prompt(&site, &user);
                }
            }
            // 冷启动的"首屏可见"里程碑：第一个加载完成的页面。
            // 只报一次——后续标签的加载不算冷启动。
            if FIRST_PAINT
                .compare_exchange(
                    false,
                    true,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_ok()
            {
                report_startup("首屏可见（首个页面加载完成）");
            }
            // 只对**活动标签**刷新导航态——后台标签加载完成不该改按钮状态。
            if let Some(b) = browser {
                let is_active = TABS.with(|c| {
                    let cell = c.borrow();
                    let Some(set) = cell.as_ref() else {
                        return false;
                    };
                    // CREATED 的顺序即标签顺序，用 id 反查索引。
                    let idx = CREATED.with(|cc| {
                        cc.borrow()
                            .iter()
                            .position(|x| x.id == b.identifier())
                            .unwrap_or(usize::MAX)
                    });
                    idx == set.active
                });
                if is_active {
                    // 见 NavStateTask：历史项提交晚于 load_end，必须延迟问。
                    let mut n = NavStateTask::new();
                    post_delayed_task(ThreadId::UI, Some(&mut n), 800);
                }
            }
        }

        fn on_load_error(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            error_code: Errorcode,
            error_text: Option<&CefString>,
            failed_url: Option<&CefString>,
        ) {
            let Some(f) = frame else { return };
            if f.is_main() == 1 {
                tracing::warn!(
                    "主框架加载失败：{error_code:?} {} {}",
                    error_text.map(|s| s.to_string()).unwrap_or_default(),
                    failed_url.map(|s| s.to_string()).unwrap_or_default()
                );
            }
        }
    }
}

wrap_display_handler! {
    struct SimpleDisplayHandler {}
    impl DisplayHandler {
        // 两个用途共用一条通道：
        // 1. M0 V2 的能力探针——content script 把结果写进 document.title，
        //    前缀 `RBEXT:`，这里落盘成 CSV（不引入 native messaging）。
        // 2. M1.3 的标题同步——其余标题交给标签条与窗口标题。
        fn on_title_change(&self, browser: Option<&mut Browser>, title: Option<&CefString>) {
            let (Some(b), Some(t)) = (browser, title) else {
                return;
            };
            let s = t.to_string();
            if let Some(payload) = s.strip_prefix(PROBE_PREFIX) {
                record_probe(payload);
                return;
            }
            // M5.2：ext-password 的凭据捕获走 `RBPW:` 前缀——绝不能当成标签
            // 标题显示出去。origin 从页面真实 URL 反查（S10：不信任扩展上报）。
            if let Some(payload) = s.strip_prefix(PW_PREFIX) {
                let id = b.identifier();
                let page_url = LAST_URL.with(|m| {
                    m.borrow().get(&id).cloned().unwrap_or_default()
                });
                // LAST_URL 没有记录（理论上不该发生：地址变化先于标题变化）
                // 时按不可信处理——on_captured 会丢弃。
                crate::passwords::on_captured(payload, &page_url);
                return;
            }
            let id = b.identifier();
            sync_title(id, &s);
        }

        /// 地址栏跟随主框架的 URL 变化。
        ///
        /// 只认主框架：子 iframe 的地址变化会把地址栏刷成广告链接。
        /// 也只在**活动标签**上生效——后台标签（比如自己跳转的推广页）
        /// 不该改写你正在看的地址栏。
        fn on_address_change(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            url: Option<&CefString>,
        ) {
            let (Some(b), Some(f), Some(u)) = (browser, frame, url) else {
                return;
            };
            if f.is_main() != 1 {
                return;
            }
            let id = b.identifier();
            // 每个标签的当前 URL 都记下来：收藏本网站要的是"活动标签现在在哪"，
            // 而地址栏在用户手动编辑时并不可信。
            let ustr = u.to_string();
            LAST_URL.with(|m| {
                m.borrow_mut().insert(id, ustr.clone());
            });
            let is_active = TABS.with(|c| {
                let cell = c.borrow();
                let Some(set) = cell.as_ref() else { return false };
                let idx = CREATED.with(|cc| {
                    cc.borrow()
                        .iter()
                        .position(|x| x.id == id)
                        .unwrap_or(usize::MAX)
                });
                idx == set.active
            });
            if is_active {
                on_address_changed(&ustr);
            }
        }
    }
}

wrap_client! {
    struct BrowserClient {}
    impl Client {
        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(SimpleLifeSpanHandler::new())
        }

        fn load_handler(&self) -> Option<LoadHandler> {
            Some(SimpleLoadHandler::new())
        }

        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(SimpleDisplayHandler::new())
        }

        fn request_handler(&self) -> Option<RequestHandler> {
            Some(SimpleRequestHandler::new())
        }
    }
}

/// 渲染进程异常退出的记录。
///
/// M1 DoD 要求"单 Tab 崩溃不影响其余"。要证明这一点，得先能**观测**到崩溃：
/// 渲染进程崩了之后 CEF 不会销毁 browser（Chromium 会自动重启渲染进程重载页面），
/// 所以 `on_before_close` 不会触发——必须用 `on_render_process_terminated`。
static RENDER_CRASHES: AtomicUsize = AtomicUsize::new(0);

// 渲染进程崩溃的回调。
//
// 这条回调是"某个标签的页面炸了"的第一手证据。处理原则：
// **只记一笔，不做任何恢复动作**——自动刷新会让崩溃变成"崩溃循环"，
// 而且会掩盖真实原因。恢复（显示"页面崩溃"占位页 + 手动刷新按钮）属 M2。
wrap_request_handler! {
    struct SimpleRequestHandler {}
    impl RequestHandler {
        fn on_render_process_terminated(
            &self,
            browser: Option<&mut Browser>,
            status: TerminationStatus,
            error_code: ::std::os::raw::c_int,
            error_string: Option<&CefString>,
        ) {
            let id = browser.as_ref().map(|b| b.identifier()).unwrap_or(-1);
            let n = RENDER_CRASHES.fetch_add(1, Ordering::SeqCst) + 1;
            let reason = match status.get_raw() {
                x if x == TerminationStatus::PROCESS_CRASHED.get_raw() => "崩溃",
                x if x == TerminationStatus::PROCESS_WAS_KILLED.get_raw() => "被强杀",
                x if x == TerminationStatus::PROCESS_OOM.get_raw() => "内存不足",
                x if x == TerminationStatus::EVICTED_FOR_MEMORY.get_raw() => "内存不足被驱逐",
                x if x == TerminationStatus::LAUNCH_FAILED.get_raw() => "启动失败",
                x if x == TerminationStatus::INTEGRITY_FAILURE.get_raw() => "完整性校验失败",
                x if x == TerminationStatus::ABNORMAL_TERMINATION.get_raw() => "异常终止",
                _ => "未知",
            };
            let msg = error_string
                .as_ref()
                .map(|s| s.to_string())
                .unwrap_or_default();
            tracing::error!(
                "渲染进程终止：browser={id} 原因={reason} code={error_code} msg={msg:?} \
                 （累计 {n} 次；主进程与其余标签不受影响）"
            );
        }
    }
}

wrap_window_delegate! {
    struct SimpleWindowDelegate {}
    // Window 继承 View 与 Panel，宏要求三段 impl 都在。
    impl ViewDelegate {}
    impl PanelDelegate {}
    impl WindowDelegate {
        fn initial_bounds(&self, _window: Option<&mut Window>) -> Rect {
            Rect {
                x: 0,
                y: 0,
                width: WINDOW_WIDTH,
                height: WINDOW_HEIGHT,
            }
        }

        fn on_window_created(&self, window: Option<&mut Window>) {
            if let Some(w) = window {
                w.center_window(None);
            }
        }

        // 子浏览器是原生 NSView，CEF 不会替我们跟随窗口尺寸——必须自己重排，
        // 否则拉大窗口后页面停在旧尺寸、标签条也停在旧宽度。
        fn on_window_bounds_changed(&self, window: Option<&mut Window>, new_bounds: Option<&Rect>) {
            let (Some(w), Some(b)) = (window, new_bounds) else {
                return;
            };
            relayout(w, b.width, b.height);
        }
    }
}

wrap_browser_view_delegate! {
    struct SimpleBrowserViewDelegate {}
    impl ViewDelegate {}
    impl BrowserViewDelegate {}
}

/// 标签条高度（逻辑像素）。M1.1 先把这块区域空出来，M1.2 放真正的标签条。
// 顶部三层的高度。参考图的口径：标签条 40、工具栏 44、书签栏 32。
//
// 这三个数**必须与 chrome_ui / tab_strip 里的几何约定一致**：
// 页面区高度 = 内容区高度 − CHROME_H，而子浏览器在 AppKit 里贴 y=0（原点左下），
// 顶部三层在 Views 里贴 y=0（原点左上），靠"高度相加等于总高"对上。
pub const TAB_H: i32 = 40;
pub const TOOLBAR_H: i32 = 44;
pub const BOOKMARK_H: i32 = 32;

/// 默认顶栏高度：**两行**（标签行 + 工具栏）。书签栏默认不显示，不计入。
pub const CHROME_H: i32 = TAB_H + TOOLBAR_H;

/// 顶栏实际高度。书签栏是可选第三行，展开时才多占 `BOOKMARK_H`。
pub const fn chrome_h(with_bookmarks: bool) -> i32 {
    if with_bookmarks {
        CHROME_H + BOOKMARK_H
    } else {
        CHROME_H
    }
}

/// 兼容旧名（`tab_strip` 与诊断日志仍引用）。
pub const STRIP_HEIGHT: i32 = TAB_H;

/// `NSView*`。单独起别名的原因：这一层的类型在非 macOS 上也要能编译，
/// 直接用 `macos_ns::Id` 会引入 cfg 分叉。
type NsView = *mut std::ffi::c_void;

/// 已创建的子浏览器。
///
/// `host` 必须持有：CEF 的对象是引用计数的，不持有的话回调会失效；
/// 而且切换标签要用它调 `was_hidden` 通知渲染层省 CPU。
///
/// `context` 是这个标签**专属**的 `CefRequestContext`（从空间基座派生，
/// 共享存储但对象不同）。它必须活到浏览器关闭之后——所以字段声明在
/// `host` **之后**：Rust 按声明顺序析构，`host` 先释放（浏览器先关），
/// `context` 后释放。
struct ChildBrowser {
    id: i32,
    host: BrowserHost,
    ns_view: NsView,
    /// 该标签的请求上下文。`None` 表示浏览器自己没给（理论上不该发生）。
    context: Option<RequestContext>,
}

/// 进程启动时刻（`main` 的第一行就打点）。
///
/// 用于测冷启动耗时（M1 DoD：冷启动 < 2 s）。必须打在 `main` 入口而不是
/// `run()` 开头——`CefInitialize` 本身就要几百毫秒，把它算进去才是真实体验。
static START_TIME: OnceLock<Instant> = OnceLock::new();

/// 首屏是否已经出现过（冷启动里程碑只报一次）。
static FIRST_PAINT: AtomicBool = AtomicBool::new(false);

/// 独立 profile 模式下给每个标签分配的序号（决定它的 cache_path）。
static TAB_CTX_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 在 `main` 的第一行调用，记录冷启动起点。
pub(crate) fn mark_start() {
    let _ = START_TIME.set(Instant::now());
}

/// 报告某个里程碑相对进程启动的耗时（毫秒）。
fn report_startup(stage: &str) {
    let Some(t0) = START_TIME.get() else {
        return;
    };
    tracing::info!(
        "冷启动里程碑：{stage} = {:.0} ms（自进程入口起算）",
        t0.elapsed().as_secs_f64() * 1000.0
    );
}

thread_local! {
    /// `on_after_created` 里登记。顺序即创建顺序（identifier 递增），
    /// 切换时按此顺序与标签索引对应。
    static CREATED: RefCell<Vec<ChildBrowser>> = const { RefCell::new(Vec::new()) };

    /// 各标签最近一次的主框架 URL（browser id → url）。收藏本网站从这里取，
    /// 而不是读地址栏：用户可能正在地址栏里改字，读到的是半截输入。
    static LAST_URL: RefCell<HashMap<i32, String>> = RefCell::new(HashMap::new());

    /// 各标签最近一次的页面标题（browser id → title）。
    ///
    /// 用途只有一个：写历史时**标题常常还没到**（`on_title_change` 往往晚于
    /// `on_load_end`），先落一条空标题的访问记录，标题到了再补写回去。
    static LAST_TITLE: RefCell<HashMap<i32, String>> = RefCell::new(HashMap::new());

    /// 空间基座上下文（`CefRequestContext`）。
    ///
    /// 每个标签的上下文都从这里**派生**（`CreateContextShared`）：
    /// - 共享存储 → cookie / localStorage 在标签间互通（保持 Chrome 语义）；
    /// - 对象不同 → CEF 保证"不同 request context 的浏览器绝不会被托管到
    ///   同一渲染进程"（`cef_request_context.h` 原文），这才是**崩溃隔离**
    ///   的结构性保证，而不是碰巧没崩。
    ///
    /// 必须持有到进程退出：CEF 不替我们保留外部创建的上下文引用。
    static BASE_CONTEXT: RefCell<Option<RequestContext>> = const { RefCell::new(None) };

    /// 已派生的标签专属上下文（每个标签一个）。
    ///
    /// 双重持有的理由：CEF 侧浏览器自己也持有一份引用，但我们不能假设
    /// "浏览器一定持有"——显式保活最省心。这个 Vec 在 `release_cef_objects()`
    /// 里、**`CefShutdown()` 之前**清空。
    static TAB_CONTEXTS: RefCell<Vec<RequestContext>> = const { RefCell::new(Vec::new()) };

    /// 保存密码气泡小窗（独立顶层窗口）。
    ///
    /// 必须持有：CefWindow 是引用计数的，不持有会被立刻回收。
    /// 用 `Option`：置 `None` 就是"关掉并释放"。
    static PROMPT: RefCell<Option<crate::chrome_ui::SavePromptWindow>> =
        const { RefCell::new(None) };

    /// 填充密码气泡小窗（M5.3）。生命周期语义同 PROMPT。
    static FILL_PROMPT: RefCell<Option<crate::chrome_ui::SavePromptWindow>> =
        const { RefCell::new(None) };

    /// 历史窗口（独立顶层窗口）。
    ///
    /// 同样必须持有：`CefWindow` 引用计数，不持有会被立刻回收。
    /// 用 `Option`：置 `None` 就是"关掉并释放"。
    static HISTORY: RefCell<Option<crate::chrome_ui::HistoryWindow>> =
        const { RefCell::new(None) };

    /// 身份空间窗口（独立顶层窗口）。
    static SPACE_WINDOW: RefCell<Option<crate::chrome_ui::SpaceWindow>> =
        const { RefCell::new(None) };

    /// 扩展管理窗口（独立顶层窗口）。
    static EXT_WINDOW: RefCell<Option<crate::chrome_ui::ExtensionWindow>> =
        const { RefCell::new(None) };

    /// 权限确认/详情窗（M4.3，独立顶层窗口）。
    static PERMISSION_WINDOW: RefCell<Option<crate::chrome_ui::PermissionWindow>> =
        const { RefCell::new(None) };

    /// 权限窗当前对应的扩展窗口行号（确认 / 详情共用）。
    static PENDING_EXT: Cell<usize> = const { Cell::new(0) };

    /// 正在被主动关闭的浏览器 id。
    ///
    /// 为什么需要它：关标签的流程是「先从 `CREATED` 摘掉，再 `close_browser`」，
    /// 所以等 `on_before_close` 回调到达时，那个 id **已经不在 CREATED 里了**。
    /// 只看 CREATED 会把主动关闭误判成"非主动销毁"——而"非主动销毁"正是
    /// 单标签崩溃的信号，这个误判会让崩溃隔离的检测彻底失效。
    ///
    /// 做法：主动关闭前登记 id，回调时查表并销号。
    static CLOSING: RefCell<HashSet<i32>> = RefCell::new(HashSet::new());

    /// 用户是否正在地址栏里编辑（聚焦状态）。
    ///
    /// 编辑期间**不回填**地址栏：页面一跳转就把用户正在打的字冲掉。
    static ADDRESS_EDITING: Cell<bool> = const { Cell::new(false) };

    /// 用户**动过**地址栏里的字（"正在输入"的权威信号）。
    ///
    /// 为什么不能只看焦点：实测 macOS 下地址栏会在**页面加载时**被
    /// Chromium 的子视图抢走 first responder（`on_blur` 触发，而
    /// `加载中=false`）——焦点不是"用户还在不在打字"的可靠代理。
    /// 用户输入（`on_after_user_action`）才是：它只由真实键盘动作触发。
    ///
    /// 生命周期：用户动字 → true；回车提交 / Esc 取消 → false；
    /// 失焦后经过宽限期仍无输入 → false（放弃编辑并回填真实 URL）。
    static ADDRESS_DIRTY: Cell<bool> = const { Cell::new(false) };

    /// 宽限期任务是否还有效（令牌）。
    ///
    /// CEF 没有"撤销已投递延迟任务"的 API，只能用令牌让旧任务醒来后自行作废。
    static ADDRESS_GRACE_ARMED: Cell<bool> = const { Cell::new(false) };
    static ADDRESS_GRACE_TOKEN: Cell<u64> = const { Cell::new(0) };

    /// 当前活动标签是否正在加载。
    static LOADING: Cell<bool> = const { Cell::new(false) };

    /// 应用是否正在整体退出。
    ///
    /// 关窗时 CEF 会连带关闭所有子浏览器——那不是"崩溃"，但也不是
    /// "用户关掉了某个标签"。没有这个标志，`on_before_close` 只能二选一地
    /// 误报。三态必须分开，否则崩溃统计会被退出流程污染：
    ///
    /// - `CLOSING` 里有 → 用户关掉了这个标签
    /// - `QUITTING` 为真 → 应用整体退出
    /// - 都不是 → **意外销毁**（渲染进程崩溃 / 被扩展关闭）= 要报警的那一类
    static QUITTING: Cell<bool> = const { Cell::new(false) };

    /// 窗口是否已去掉系统标题栏。
    ///
    /// 去掉之后内容区就是整窗，"窗口高 − 内容高" 不再等于标题栏高度；
    /// 必须记住这件事，否则后面那一步量出来的 0 会被当成"没量到"。
    static CHROMELESS: Cell<bool> = const { Cell::new(false) };
}

/// 一个窗口里的标签集合（ADR-006：一窗一 BrowserView + N 个子浏览器）。
///
/// 这里刻意**不再**保留"一窗多 BrowserView"和"一标签一窗口"两条老路径：
/// 前者在 Chrome 风格下被 CEF 静默拒绝（M0 V1 实测），后者会让窗口管理失控。
/// 只留一条正确路径，避免后来人误用。
///
/// # 索引不变量（M1.3 起最关键的一条）
///
/// `active`、`tabs[i]`、`CREATED[i]` 三者必须是同一个标签。所有增删都必须
/// 在**同一次 borrow_mut 里**同步完成，否则"点一个标签切到另一个"——
/// 这类错位不会崩，只会悄悄错，所以关闭流程把"移出 CREATED"放在最前面、
/// 把"移除标签条按钮"放在紧随其后，最后才重算活动索引。
struct TabSet {
    /// CEF 要求 client 活到浏览器销毁，否则回调失效。
    _clients: Vec<Client>,
    /// 标签条与它的按钮/委托必须由我们持有，否则视图被回收后点击无回调。
    strip: Option<TabStrip>,
    /// 顶栏根面板：窗口的唯一直接子视图，内部纵向排三行。
    root: Option<ChromeRoot>,
    /// 工具栏（导航按钮 + 地址栏）。同样必须持有：委托是裸指针语义。
    toolbar: Option<Toolbar>,
    /// 书签栏。默认**不挂进根面板**（见 `bookmarks_shown`）。
    bookmarks: Option<Bookmarks>,
    /// 书签栏当前是否展开。展开＝挂在根面板第三行，收起＝从根面板摘掉。
    ///
    /// 为什么用"摘掉/挂回"而不是 `set_visible(0)`：视角上看后者更轻，
    /// 但箱式布局仍会给不可见子视图算高度，收起时页面区会留下一条 32px 的空洞。
    /// 摘掉子视图是唯一能让布局真正少一行的做法。
    bookmarks_shown: bool,
    /// 窗口内容视图（子浏览器都挂在它上面），新建标签时复用。
    parent: NsView,
    /// 页面区域尺寸，新建标签时用来给新浏览器定初始 frame。
    page_w: i32,
    page_h: i32,
    /// 窗口内容区高度（不含标题栏）。书签栏显隐后要按它重算 `page_h`。
    content_h: i32,
    total: usize,
    active: usize,
    /// 顶层窗口。**必须放在最后一个字段**。
    ///
    /// Rust 的析构顺序是**字段声明顺序**：先声明的先析构。而 `strip` /
    /// `root` / `toolbar` / `bookmarks` 全都是这个窗口的**子视图**，
    /// 窗口先死、子视图后死 = 典型的 use-after-free。
    /// 关标签那次段错误（`0xefefefef…` = PartitionAlloc 的释放填充）就是
    /// 这类顺序错误的典型症状，只是当时是从"就地 drop 按钮"那条路炸的。
    ///
    /// 放在最后 = 窗口最后析构，天然满足"子视图先于父窗口"。
    /// 另外 `Drop` 实现里会先主动 `take()` 掉各视图，顺序更明确。
    window: Window,
}

impl Drop for TabSet {
    /// 显式规定析构顺序：**子视图 → 窗口 → 客户端**。
    ///
    /// 为什么要手写：`Drop::drop` 在字段自动析构**之前**执行，所以这里
    /// `take()` 掉的视图是真正先释放的；等字段自动析构时它们已经是 `None`，
    /// 不会二次释放。窗口仍由字段析构（它在最后声明）。
    fn drop(&mut self) {
        // 顺序有讲究：书签栏是根面板的第三行，必须先于根面板拆；
        // 标签条/工具栏是根面板的行，也先于根面板拆。
        self.bookmarks.take();
        self.strip.take();
        self.toolbar.take();
        self.root.take();
        tracing::info!("TabSet 已释放：子视图 → 窗口（顺序由 Drop 保证）");
    }
}

impl TabSet {
    /// 切换活动标签：改原生视图可见性 + 通知渲染层。
    fn switch_to(&mut self, idx: usize) {
        if self.total == 0 {
            return;
        }
        let idx = idx % self.total;
        self.active = idx;

        self.apply_visibility();
        if let Some(s) = self.strip.as_mut() {
            s.set_active(idx);
        }
        self.update_window_title();
        // 地址栏必须跟着切：它显示的是"活动标签现在在哪"。
        // 不跟的话，切过去看到的是上一个标签的地址（实测过）。
        //
        // 但**不能在这里直接同步**：`switch_to` 是在持有 `TABS` 可变借用时
        // 被调用的（所有调用点都包在 `cell.borrow_mut()` 里），此时再读
        // `TABS` 会撞 `RefCell already mutably borrowed`——实测直接 abort。
        // 排成延迟任务，等借用释放后再做。
        let mut sync = SyncAddressTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut sync), 0);
        tracing::info!("切换到标签 {}/{}", idx + 1, self.total);
    }

    /// 只同步可见性，不动 `active`。
    ///
    /// 单独拆出来的理由：子浏览器是**异步**创建的，`switch_to` 可能在
    /// `on_after_created` 跑齐之前就被调用（新建标签必然如此）。那时跳过
    /// 一切等于什么都不做，新标签的页面就永远是隐藏的。所以每次浏览器就绪
    /// 都要再同步一遍。
    fn apply_visibility(&self) {
        let active = self.active;
        let total = self.total;
        CREATED.with(|cell| {
            let list = cell.borrow();
            for (i, b) in list.iter().enumerate() {
                let show = i == active;
                #[cfg(target_os = "macos")]
                {
                    macos_ns::set_hidden(b.ns_view, !show);
                    // 只改 NSView 不够：渲染进程不知道页面已被遮挡，会继续合成/跑动画。
                    // WasHidden 才是省 CPU 的正确开关；两者必须一起用。
                    b.host.was_hidden(c_int_from(!show));
                }
                #[cfg(not(target_os = "macos"))]
                {
                    let _ = (show, b);
                }
            }
            tracing::info!(
                "可见性同步：显示第 {}/{} 个标签（已就绪子浏览器 {} 个）",
                active + 1,
                total,
                list.len()
            );
        });
    }

    /// 按节流后的顶栏高度重排页面区。
    ///
    /// 顶栏行数变了（书签栏展开/收起）只影响页面**高度**：子浏览器在 AppKit 里
    /// 贴 y=0（原点左下），所以改高度就够了，不用动 y。
    fn apply_page_bounds(&self) {
        #[cfg(target_os = "macos")]
        {
            let rect = macos_ns::Rect {
                origin: macos_ns::CGPoint { x: 0.0, y: 0.0 },
                size: macos_ns::CGSize {
                    width: self.page_w as f64,
                    height: self.page_h as f64,
                },
            };
            CREATED.with(|cell| {
                for b in cell.borrow().iter() {
                    macos_ns::set_frame(b.ns_view, rect);
                    // 只改 NSView 不够：渲染层仍按旧视口合成，页面会停在旧尺寸。
                    b.host.was_resized();
                }
            });
        }
    }

    /// 展开/收起书签栏。
    ///
    /// 用"挂上/摘下第三行"而不是 `set_visible(0)`：箱式布局会给不可见子视图
    /// 照样算 preferred 高度，收起时会留一条 32px 的空洞。
    fn toggle_bookmarks(&mut self) {
        let Some(panel) = self.bookmarks.as_ref().map(|b| b.panel_ref()) else {
            return;
        };
        let Some(root) = self.root.as_ref() else {
            return;
        };
        let shown = !self.bookmarks_shown;
        let mut v = View::from(&panel);
        if shown {
            root.add_row(&mut v);
        } else {
            root.remove_row(&mut v);
        }
        root.layout();

        self.bookmarks_shown = shown;
        self.page_h = (self.content_h - chrome_h(shown)).max(1);
        self.apply_page_bounds();
        tracing::info!(
            "书签栏 → {}（顶栏高 {}，页面区高 {}）",
            if shown { "显示" } else { "隐藏" },
            chrome_h(shown),
            self.page_h
        );
    }

    /// 窗口标题 = 活动标签的真实标题。这是"标题同步"能一眼看出来的证据。
    fn update_window_title(&self) {
        let title = self
            .strip
            .as_ref()
            .map(|s| s.title_of(self.active))
            .unwrap_or_default();
        let text = if title.trim().is_empty() {
            format!("{WINDOW_TITLE} — 标签 {}/{}", self.active + 1, self.total)
        } else {
            format!("{title} — {WINDOW_TITLE}")
        };
        self.window.set_title(Some(&CefString::from(text.as_str())));
        tracing::info!("窗口标题 → {text:?}");
    }

    /// 把当前标签状态打进日志。M1.3 验收的证据都从这里来。
    fn dump_state(&self, label: &str) {
        let ready = CREATED.with(|c| c.borrow().len());
        tracing::info!(
            "标签状态[{label}]：total={} active={} 已就绪子浏览器={ready}",
            self.total,
            self.active + 1
        );
        let Some(s) = self.strip.as_ref() else {
            tracing::warn!("  标签条不存在，无法列出标签");
            return;
        };
        for i in 0..self.total {
            tracing::info!(
                "  #{} 按钮文字={:?} 原始标题={:?}",
                i + 1,
                s.label_at(i),
                s.title_of(i)
            );
        }
        // 顺序与 add_tab 一致：tab0, ×0, tab1, ×1, … , ＋
        tracing::info!("  子视图布局（自上到下 = tab/×交替，末位是＋）：");
        for (i, (x, y, w, h)) in s.child_bounds().into_iter().enumerate() {
            tracing::info!("    [{i}] ({x},{y},{w}×{h})");
        }
    }

    /// 页面标题变化 → 更新标签文字；若正好是活动标签，再同步窗口标题。
    fn on_title(&mut self, idx: usize, title: &str) {
        let changed = self
            .strip
            .as_mut()
            .map(|s| s.set_tab_title(idx, title))
            .unwrap_or(false);
        if !changed {
            return;
        }
        tracing::info!(
            "标签标题同步：第 {}/{} 个 → {:?}",
            idx + 1,
            self.total,
            title
        );
        if idx == self.active {
            self.update_window_title();
        }
    }

    /// 新建标签：给标签派一个**专属**请求上下文（从空间基座派生），
    /// 浏览器挂在同一个窗口内容视图上，尺寸与当前页面区域一致。
    fn new_tab(&mut self) {
        // 专属上下文 → 崩溃隔离（见 `derive_tab_context`）。
        // 派生失败就退回第一个浏览器的上下文：隔离退化，但不崩、不白屏。
        let mut tab_ctx = derive_tab_context();
        if tab_ctx.is_none() {
            tracing::warn!("新建标签：派生上下文失败，退回基座（崩溃隔离退化）");
        }
        let mut fallback =
            CREATED.with(|c| c.borrow().first().and_then(|b| b.host.request_context()));
        let mut ctx = match tab_ctx.take() {
            Some(c) => c,
            None => match fallback.take() {
                Some(c) => c,
                None => {
                    tracing::warn!("新建标签失败：拿不到请求上下文（子浏览器尚未就绪）");
                    return;
                }
            },
        };

        let bounds = Rect {
            x: 0,
            y: 0,
            width: self.page_w.max(1),
            height: self.page_h.max(1),
        };
        let info = WindowInfo::default().set_as_child(self.parent, &bounds);
        let mut client = BrowserClient::new();
        let settings = BrowserSettings::default();

        let ok = browser_host_create_browser(
            Some(&info),
            Some(&mut client),
            Some(&CefString::from("about:blank")),
            Some(&settings),
            None,
            Some(&mut ctx),
        );
        if ok != 1 {
            tracing::error!("新建标签失败：browser_host_create_browser 返回 {ok}");
            return;
        }
        TAB_CONTEXTS.with(|cell| cell.borrow_mut().push(ctx));

        self._clients.push(client);
        self.total += 1;
        let idx = self.total - 1;
        if let Some(s) = self.strip.as_mut() {
            s.add_tab(&format!("标签 {}", idx + 1));
        }
        tracing::info!("新建标签：第 {}/{} 个", idx + 1, self.total);
        self.switch_to(idx);
    }

    /// 关闭第 `idx` 个标签。只剩 1 个时拒绝——M1 阶段窗口不自我销毁。
    fn close_tab(&mut self, idx: usize) {
        if self.total <= 1 {
            tracing::info!("只剩 1 个标签，拒绝关闭（M1 约定：不自动关窗）");
            return;
        }
        if idx >= self.total {
            return;
        }

        // 顺序是刻意设计的：先把浏览器移出登记表，再关它。
        // 这样即便 close_browser 同步触发回调，CREATED 与标签条也已经是同一个形状。
        let child = CREATED.with(|c| {
            let mut list = c.borrow_mut();
            if idx < list.len() {
                Some(list.remove(idx))
            } else {
                None
            }
        });
        match child {
            Some(b) => {
                #[cfg(target_os = "macos")]
                macos_ns::set_hidden(b.ns_view, true);
                b.host.was_hidden(1);
                // 登记"主动关闭"，让 `on_before_close` 能区分主动关与崩溃。
                // 必须在 close_browser **之前**登记：回调是同步触发的。
                CLOSING.with(|c| {
                    c.borrow_mut().insert(b.id);
                });
                tracing::info!(
                    "关闭标签 {}/{}：browser={}（force=1，跳过 beforeunload）",
                    idx + 1,
                    self.total,
                    b.id
                );
                b.host.close_browser(1);
            }
            None => tracing::warn!(
                "关闭标签 {}/{}：子浏览器尚未就绪，只清理 UI",
                idx + 1,
                self.total
            ),
        }

        if let Some(s) = self.strip.as_mut() {
            s.remove_tab(idx);
        }
        // 1.2s 后再释放这一对按钮与委托：保证本次点击引发的
        // mouseUp / mouseMoved / 重绘都派发完毕。见 `TabStrip::remove_tab`。
        let mut sweep = SweepClosedTabsTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut sweep), 1200);

        self.total -= 1;
        // 三种情况：关的在活动标签前面（活动索引前移）、关的就是活动标签
        // （顺延到原位置，越界则取最后一个）、关的在后面（活动不变）。
        let target = if idx < self.active {
            self.active - 1
        } else if idx == self.active {
            idx.min(self.total - 1)
        } else {
            self.active
        };
        tracing::info!(
            "关闭后剩 {} 个标签，活动标签 → 第 {} 个",
            self.total,
            target + 1
        );
        self.switch_to(target);
    }

    /// 子浏览器就绪时补一次可见性同步（新建标签依赖这一步）。
    fn on_child_ready(&mut self) {
        self.apply_visibility();
    }
}

/// 供标签条点击回调调用。放在这里是为了让 `TABS` 保持私有——
/// 标签条模块只能"请求切换/关闭/新建"，不能直接碰标签集合。
pub(crate) fn request_switch(idx: usize) {
    TABS.with(|cell| {
        if let Some(set) = cell.borrow_mut().as_mut() {
            set.switch_to(idx);
        }
    });
}

pub(crate) fn request_close(idx: usize) {
    // **不在这里直接关**：本函数是从 `ButtonDelegate::on_button_pressed` 里调的，
    // 此刻 AppKit 正在派发这次点击事件。若就地把按钮视图移出布局、把委托 drop，
    // 后续 mouseUp / mouseMoved 仍会路由到已释放的 CEF 对象 → 段错误
    // （实测：点「×」3 秒后进程 SIGSEGV，地址 `0xefef…` = PartitionAlloc 释放填充）。
    //
    // 改为一律 post 到 UI 线程：当前事件派发结束后才真正拆。
    PENDING_CLOSE.with(|q| q.borrow_mut().push_back(idx));
    let mut t = CloseTabTask::new();
    post_task(ThreadId::UI, Some(&mut t));
}

pub(crate) fn request_new() {
    TABS.with(|cell| {
        if let Some(set) = cell.borrow_mut().as_mut() {
            set.new_tab();
        }
    });
}

// 真正执行关闭。由 `request_close` 投递，因此跑在**事件派发之外**。
wrap_task! {
    struct CloseTabTask {}
    impl Task {
        fn execute(&self) {
            let Some(idx) = PENDING_CLOSE.with(|q| q.borrow_mut().pop_front()) else {
                return;
            };
            TABS.with(|cell| {
                if let Some(set) = cell.borrow_mut().as_mut() {
                    set.close_tab(idx);
                }
            });
        }
    }
}

// 延迟回收已关闭标签的视图与委托。见 `TabStrip::remove_tab` 的注释：
// 关闭当刻不能释放，要等鼠标事件彻底派发完。
wrap_task! {
    struct SweepClosedTabsTask {}
    impl Task {
        fn execute(&self) {
            TABS.with(|cell| {
                if let Some(set) = cell.borrow_mut().as_mut() {
                    if let Some(s) = set.strip.as_mut() {
                        s.drop_closed();
                    }
                }
            });
        }
    }
}

// --- 工具栏 / 地址栏的请求入口（同样只暴露"请求"，不暴露浏览器） --------

/// 把用户输入变成可加载的 URL。
///
/// 判断顺序是刻意的：`about:`/`file:`/`http(s)://`/`data:` 一律原样；
/// 其余含 `.` 的当域名补 `https://`；剩下的当搜索词。M1 阶段没有搜索引擎
/// 配置，搜索词先落到 `about:blank` 并如实打日志，避免"输入了但没反应"。
fn normalize_input(text: &str) -> Option<String> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    for scheme in [
        "about:",
        "file:",
        "http://",
        "https://",
        "data:",
        "chrome://",
    ] {
        if lower.starts_with(scheme) {
            return Some(t.to_string());
        }
    }
    if t.contains('.') && !t.contains(' ') {
        return Some(format!("https://{t}"));
    }
    tracing::warn!("地址栏输入 {t:?} 不像 URL，搜索功能待 M1.5 接入");
    None
}

/// 在**活动标签**的 `Browser` 上执行动作。
///
/// 为什么从 `host` 再取 `browser()`：`BrowserHost` 只提供 host 级操作
/// （缩放、隐藏、关闭、发输入事件），`load_url` / `go_back` / `reload`
/// 都在 `Browser` 上（`ImplBrowser`）。两个句柄都是引用计数，取一次不影响生命周期。
fn with_active_browser<F: FnOnce(&Browser)>(f: F) {
    let active = TABS.with(|c| c.borrow().as_ref().map(|s| s.active));
    let Some(active) = active else { return };
    let browser = CREATED.with(|c| c.borrow().get(active).and_then(|b| b.host.browser()));
    if let Some(b) = browser {
        f(&b);
    } else {
        tracing::warn!("活动标签没有可用 Browser（尚未创建完成？）");
    }
}

/// 导航入口在 `Frame` 上（`ImplBrowser` 没有 `load_url`）：先取主框架再加载。
fn load_in(b: &Browser, url: &str) {
    match b.main_frame() {
        Some(f) => f.load_url(Some(&CefString::from(url))),
        None => tracing::warn!("主框架为空，无法加载 {url}"),
    }
}

pub(crate) fn navigate_active(text: &str) {
    let Some(url) = normalize_input(text) else {
        return;
    };
    tracing::info!("导航（活动标签）：{url}");
    with_active_browser(|b| {
        load_in(b, &url);
    });
}

pub(crate) fn nav_back() {
    with_active_browser(|b| {
        b.go_back();
    });
}

pub(crate) fn nav_forward() {
    with_active_browser(|b| {
        b.go_forward();
    });
}

pub(crate) fn nav_reload() {
    with_active_browser(|b| {
        b.reload();
    });
}

pub(crate) fn nav_home() {
    // 主页 = 启动参数给的 url（M1 里就是命令行那个）。骨架阶段的"主页"没有配置项。
    let home = OPTIONS
        .get()
        .map(|o| o.url.clone())
        .unwrap_or_else(|| "about:blank".to_string());
    tracing::info!("回主页：{home}");
    with_active_browser(|b| {
        load_in(b, &home);
    });
}

// --- 窗口控制（自绘红黄绿）------------------------------------------------
//
// 窗口已去掉系统标题栏，红黄绿是 Views 里的三个圆点按钮。三个动作都必须
// **post 到事件派发之外**再执行：关闭窗口会在调用栈里销毁视图树，而我们正
// 在那个按钮自己的 `on_button_pressed` 里——就地做就是 M1.3 那次
// use-after-free（`0xefefef…`）的同一个形状。

#[cfg(target_os = "macos")]
fn ns_window() -> Option<macos_ns::Id> {
    TABS.with(|c| {
        c.borrow()
            .as_ref()
            .map(|s| macos_ns::ns_window_of(s.parent))
            .filter(|w| !w.is_null())
    })
}

wrap_task! {
    struct MinimizeTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            if let Some(w) = ns_window() {
                macos_ns::miniaturize(w);
                tracing::info!(
                    "窗口：已最小化（isMiniaturized={:?}）",
                    macos_ns::is_miniaturized(w)
                );
            }
        }
    }
}

wrap_task! {
    struct ZoomTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            if let Some(w) = ns_window() {
                macos_ns::zoom(w);
                tracing::info!("窗口：缩放切换（isZoomed={:?}）", macos_ns::is_zoomed(w));
            }
        }
    }
}

wrap_task! {
    struct CloseWindowTask {}
    impl Task {
        fn execute(&self) {
            cef_window_close();
        }
    }
}

/// 用 CEF 自己的 `CefWindow::Close()` 关窗。
///
/// **为什么不用 NSWindow 的 `performClose:`**：那是 AppKit 的路径——关闭动画
/// 走完才回调 `windowWillClose:` → `CefWindow::OnWindowClosed` → `quit_message_loop`。
/// 实测 `performClose:` 之后**消息循环没有退出**：窗口看着关了，进程却一直挂着
/// （日志里只有一行"窗口：performClose"，之后什么都没发生）。这条路径不可靠。
///
/// `CefWindow::Close()` 才是 CEF 的正规出口：它直接触发 `OnWindowClosed`，
/// 由 CEF 负责关掉子浏览器、拆掉视图、退出消息循环。
///
/// 安全性：`Window` 内部是 `RefGuard`，`into_raw()` 只是取出指针、不改变引用计数，
/// 这里调用的是 C++ 侧的函数指针，C++ 侧自己管生命周期。
pub(crate) fn cef_window_close() {
    // 从这一刻起，所有浏览器关闭都算"应用退出中"，不算意外销毁。
    QUITTING.set(true);
    let ptr = TABS.with(|c| {
        let cell = c.borrow();
        let set = cell.as_ref()?;
        // `get_raw` 只取指针，**不改变引用计数**（CEF 侧仍持有自己的引用）。
        Some(cef::ImplWindow::get_raw(&set.window))
    });
    let Some(ptr) = ptr else {
        tracing::warn!("关窗失败：拿不到 CEF 窗口指针");
        return;
    };
    // SAFETY: 指针来自活着的 `Window` 包装（此刻 TabSet 仍在 TABS 里），
    // `close` 是 CEF 自己的函数指针。
    let close = unsafe { (*ptr).close };
    match close {
        Some(f) => {
            tracing::info!("窗口：CefWindow::Close");
            unsafe { f(ptr) };
        }
        None => tracing::error!("关窗失败：CefWindow::close 函数指针为空"),
    }

    // **必须显式退出消息循环。**
    //
    // 实测两条关窗路径都只让"窗口消失"，进程照旧活着：
    //   ① NSWindow `performClose:` —— AppKit 路径，关闭动画走完才回调
    //      `windowWillClose:`，实测消息循环不退出；
    //   ② `CefWindow::Close()` —— CEF 路径，会关子浏览器、销毁 native 窗口，
    //      但**不结束消息循环**。
    //
    // 原因是本项目开了 `--enable-chrome-runtime`（Chrome 运行时下 CEF 的
    // 顶层窗口关闭不等于应用退出，进程生命周期由 Chrome 自己管）。
    // 所以关窗后要自己 `quit_message_loop()`，让 `run()` 走到
    // `release_cef_objects()` → `CefShutdown()` 那条正规收尾路径。
    quit_message_loop();
}

pub(crate) fn window_minimize() {
    let mut t = MinimizeTask::new();
    post_delayed_task(ThreadId::UI, Some(&mut t), 80);
}

pub(crate) fn window_zoom() {
    let mut t = ZoomTask::new();
    post_delayed_task(ThreadId::UI, Some(&mut t), 80);
}

pub(crate) fn window_close() {
    let mut t = CloseWindowTask::new();
    post_delayed_task(ThreadId::UI, Some(&mut t), 120);
}

// 失焦后把焦点要回地址栏。
wrap_task! {
    struct AddressRefocusTask {}
    impl Task {
        fn execute(&self) {
            address_refocus();
        }
    }
}

// 标签切换后同步地址栏。
wrap_task! {
    struct SyncAddressTask {}
    impl Task {
        fn execute(&self) {
            sync_address_to_active("标签切换");
        }
    }
}

// 失焦宽限期结束。
wrap_task! {
    struct AddressGraceTask {}
    impl Task {
        fn execute(&self) {
            address_grace_expired();
        }
    }
}

// 地址栏编辑态保护验收的三个任务。
//
// 为什么必须用**真实鼠标 + 真实键盘**：
// - 真实点击才让 CEF 的 Textfield 拿到原生 first responder，
//   `View::has_focus()` 才可能为真；
// - 真实键盘输入才会触发 `TextfieldDelegate::on_after_user_action`，
//   程序 `set_text()` 不会触发（它走 `setStringValue:`，不发 action）。
// 所以这三条链路是生产环境真实发生的路径，不是测试专用后门。

/// 验收时真实敲进去的目标串。
const EDIT_PROTECT_TARGET: &str = "example.com/typing";
wrap_task! {
    struct EditProtectFocusTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            {
                // 先把 App 激活：窗口没在前台时，第一次点击只会激活窗口，
                // 事件被系统吞掉（关窗验收里踩过同一个坑）。
                macos_ns::activate_app();
                let Some((wx, wy, _, _)) = WINDOW_RECT.with(|c| *c.borrow()) else {
                    return;
                };
                // 地址栏在窗口内的位置：标签行(TAB_H) 之下、工具栏(TOOLBAR_H) 之中。
                // 之前用 wy+94 点到了**页面区**（顶栏总高只有 TAB_H+TOOLBAR_H=84），
                // 焦点当然拿不到——这是第一版验收失败的真正原因，不是判据写错。
                let x = wx + 400.0;
                let y = wy + (TAB_H as f64 + TOOLBAR_H as f64 / 2.0);
                let ok = macos_ns::click(x, y);
                tracing::info!(
                    "编辑态验收：已点击地址栏（屏幕 {x:.0},{y:.0}，注入={ok}，辅助功能权限={}）",
                    macos_ns::is_process_trusted()
                );
            }
            // 合成点击是**事件驱动**的：窗口不在前台时会被系统吞掉。
            // 补一条 CEF 官方的 `RequestFocus()`——真实用户点击走的是同一条
            // AppKit 路径，只是自动化环境里复现不稳定。
            let focusable = focus_address();
            tracing::info!("编辑态验收：已请求地址栏焦点（可聚焦={focusable}）");
        }
    }
}

// 点击后 250ms 再查一次焦点：焦点是异步落位的，立刻查会得到 false。
wrap_task! {
    struct EditProtectFocusCheckTask {}
    impl Task {
        fn execute(&self) {
            let focus = address_has_focus();
            let editing = address_editing();
            let key_win = {
                #[cfg(target_os = "macos")]
                {
                    macos_ns::key_window_title()
                }
                #[cfg(not(target_os = "macos"))]
                {
                    None
                }
            };
            tracing::info!(
                "编辑态验收：点击后 250ms → 焦点={focus} 编辑态={editing} keyWindow={key_win:?}"
            );
        }
    }
}

wrap_task! {
    struct EditProtectFillTask {}
    impl Task {
        fn execute(&self) {
            const TEXT: &str = "example.com/typing";
            #[cfg(target_os = "macos")]
            {
                // 真实键盘事件：这才走 AppKit action 链，
                // 才能点亮 `on_after_user_action` → 编辑态。
                let ok = macos_ns::type_text(TEXT);
                tracing::info!("编辑态验收：已注入真实键盘输入（注入={ok}）");
            }
            let got = TABS.with(|cell| {
                cell.borrow()
                    .as_ref()
                    .and_then(|s| s.toolbar.as_ref())
                    .map(|t| t.address_text())
                    .unwrap_or_default()
            });
            tracing::info!(
                "编辑态验收：输入后回读 {got:?}（焦点={} 编辑态={} 有输入={}）",
                address_has_focus(),
                address_editing(),
                address_dirty()
            );
        }
    }
}

wrap_task! {
    struct EditProtectReadTask {}
    impl Task {
        fn execute(&self) {
            let got = TABS.with(|cell| {
                cell.borrow()
                    .as_ref()
                    .and_then(|s| s.toolbar.as_ref())
                    .map(|t| t.address_text())
                    .unwrap_or_default()
            });
            tracing::info!(
                "编辑态验收：8s 后回读地址栏 = {got:?}（含目标串={} 焦点={} 编辑态={} 有输入={}）",
                got.contains(EDIT_PROTECT_TARGET),
                address_has_focus(),
                address_editing(),
                address_dirty()
            );
        }
    }
}

// 输入后 800ms 回读：键盘事件是异步投递的，紧接着读会读到旧文本。
wrap_task! {
    struct EditProtectReadAfterTypeTask {}
    impl Task {
        fn execute(&self) {
            let got = TABS.with(|cell| {
                cell.borrow()
                    .as_ref()
                    .and_then(|s| s.toolbar.as_ref())
                    .map(|t| t.address_text())
                    .unwrap_or_default()
            });
            // 判定用"包含"而不是"相等"：点击落在地址栏中间，
            // 真实输入是插在原有 URL 里的，不是替换。
            tracing::info!(
                "编辑态验收：输入后 800ms 回读地址栏 = {got:?}（含目标串={} 焦点={} 有输入={}）",
                got.contains(EDIT_PROTECT_TARGET),
                address_has_focus(),
                address_dirty()
            );
        }
    }
}

// 弹出保存密码气泡的验收任务。
wrap_task! {
    struct SavePromptTestTask {}
    impl Task {
        fn execute(&self) {
            let site = std::env::var("RB_SAVE_PROMPT_SITE")
                .unwrap_or_else(|_| "example.com".to_string());
            let user = std::env::var("RB_SAVE_PROMPT_USER")
                .unwrap_or_else(|_| "alice@example.com".to_string());
            request_save_prompt(&site, &user);
        }
    }
}

// 退出路径验收任务：和 `CloseWindowTask` 走同一条路，只是延迟更长，
// 给页面足够时间加载完（要验证的是"带着子浏览器关窗"这条最难的路径）。
wrap_task! {
    struct CloseTestTask {}
    impl Task {
        fn execute(&self) {
            tracing::info!("退出路径验收：触发关窗");
            window_close();
        }
    }
}

// 崩溃隔离验收任务：对指定标签的渲染进程发 `Page.crash`。
//
// 要测的问题是 DoD-3 的原话："单 Tab 崩溃不影响其余标签、主进程存活"。
// 关键是**其余标签必须在同一个站点**——只有同站标签才可能共用渲染进程，
// 跨站标签本来就不可能互相影响，测了等于没测。
//
// `Page.crash` 走 DevTools 协议，由浏览器发起，标签**停留在原站点**，
// 被杀的正是那个站点页面所在的渲染进程。
wrap_task! {
    struct CrashTagTestTask {}
    impl Task {
        fn execute(&self) {
            let idx = std::env::var("RB_CRASH_TAG_INDEX")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
            let result = CREATED.with(|cell| {
                let list = cell.borrow();
                let b = list.get(idx)?;
                let id = b.id;
                let ok = b.host.execute_dev_tools_method(
                    1,
                    Some(&CefString::from("Page.crash")),
                    None,
                );
                Some((id, ok))
            });
            match result {
                Some((id, ok)) => {
                    tracing::info!("崩溃隔离验收：已对标签 {} (browser={id}) 发 Page.crash（返回 {ok}）", idx + 1);
                }
                None => tracing::warn!("崩溃隔离验收：标签 {} 不存在，没能触发崩溃", idx + 1),
            }
        }
    }
}

// --- 收藏本网站 + 书签栏显隐 ---------------------------------------------

/// 活动标签当前所在的 URL。读的是 `on_address_change` 记下的值，不是地址栏文本
/// （用户可能正在地址栏里改字，读到半截输入会把错的东西收藏进去）。
fn active_url() -> Option<String> {
    let active = TABS.with(|c| c.borrow().as_ref().map(|s| s.active))?;
    let id = CREATED.with(|c| c.borrow().get(active).map(|b| b.id))?;
    LAST_URL.with(|m| m.borrow().get(&id).cloned())
}

/// 收藏/取消收藏当前页。
///
/// Chrome 的 ☆ 是**开关**：已收藏时再点一次就是取消收藏。
/// 数据落到全局书签库（`global/bookmarks.json`，ADR-001），重启还在。
pub(crate) fn toggle_bookmark() {
    let Some(url) = active_url() else {
        tracing::warn!("收藏：拿不到活动标签的 URL（页面还没导航过？）");
        return;
    };
    let Some(svc) = crate::bookmarks::service() else {
        tracing::error!("收藏：拿不到书签库（数据目录不可用）");
        return;
    };

    // 已收藏 → 取消收藏。
    if let Some(node_id) = svc.id_of_url(&url) {
        match svc.remove(&node_id) {
            Ok(true) => {
                tracing::info!("收藏：已取消收藏 {url}（节点 {node_id}）");
                refresh_bookmark_bar();
                set_star_for(&url);
                return;
            }
            Ok(false) => {
                tracing::warn!("收藏：节点 {node_id} 没能从书签库删除");
                return;
            }
            Err(e) => {
                tracing::error!("收藏：取消收藏失败：{e}");
                return;
            }
        }
    }

    let label = crate::chrome_ui::label_for_url(&url);
    match svc.add(&label, &url) {
        Ok(id) => {
            tracing::info!("收藏：{label} → {url}（节点 {id}）");
            refresh_bookmark_bar();
            set_star_for(&url);
            // 收藏完要看得见：书签栏默认收起，这时展开它。
            TABS.with(|cell| {
                let mut b = cell.borrow_mut();
                let Some(set) = b.as_mut() else { return };
                if !set.bookmarks_shown {
                    set.toggle_bookmarks();
                }
            });
        }
        Err(e) => tracing::error!("收藏失败：{e}"),
    }
}

/// 重建书签栏（收藏/取消收藏之后调用）。
fn refresh_bookmark_bar() {
    TABS.with(|cell| {
        let mut b = cell.borrow_mut();
        let Some(set) = b.as_mut() else { return };
        if let Some(bm) = set.bookmarks.as_mut() {
            bm.refresh();
        }
    });
}

/// 从 Chrome 导入书签（M2.1 导入向导）。
///
/// 流程：弹系统文件选择框 → 选一个或多个 Chrome `Bookmarks` 文件 →
/// 逐个导入到全局单库 → 重建书签栏。
///
/// **合并而非替换**：用户自己的收藏不能被一次导入冲掉。
/// 重复的 URL 按地址去重（`ImportStrategy::Merge`）。
///
/// 取消选择就什么都不做——这是向导该有的行为，不是错误。
///
/// # 为什么这里只排程、不直接开面板（M2.1.1 实机踩坑，SIGTRAP）
///
/// 按钮动作发生在 AppKit **鼠标抬起的路由栈内**。在这个栈里启动
/// `NSOpenPanel` 的模态会话，AppKit 会让 `runModal` **立刻返回 OK**
/// （面板却还显示着、会话根本没跑起来），随后从状态不一致的面板读 `URLs`
/// → 拿到未初始化好的内部数组 → `objectAtIndex:` 抛 ObjC 异常 →
/// **未捕获异常 → SIGTRAP 闪退**。
///
/// 所以这里只**排一个任务**，让"开面板"发生在下一个 run loop 回合——
/// 那时鼠标抬起已经派发完毕，AppKit 处于正常状态，`runModal` 会真的阻塞
/// 到用户做出选择。详见 `macos_ns::open_file_panel` 的函数文档。
pub fn import_bookmarks_from_chrome() {
    tracing::info!("导入书签：已排程（下一回合打开文件选择框）");
    let mut task = ImportBookmarksTask::new();
    post_delayed_task(ThreadId::UI, Some(&mut task), 120);
}

// 真正打开文件选择框并执行导入的那一步。
//
// 排程到下一个 run loop 回合执行——理由见 `import_bookmarks_from_chrome`。
wrap_task! {
    struct ImportBookmarksTask {}
    impl Task {
        fn execute(&self) {
            do_import_bookmarks();
        }
    }
}

/// 导入书签的实际流程（开面板 → 选文件 → 落盘 → 刷新书签栏）。
fn do_import_bookmarks() {
    let Some(svc) = crate::bookmarks::service() else {
        tracing::error!("导入书签：拿不到书签库（数据目录不可用）");
        return;
    };

    // 初始目录指向 Chrome 默认书签所在处，用户少点一次。
    let initial = core_bookmarks::default_chrome_bookmarks_path()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));

    #[cfg(target_os = "macos")]
    let picked = macos_ns::open_file_panel(initial.as_deref());
    #[cfg(not(target_os = "macos"))]
    let picked: Option<std::path::PathBuf> = {
        tracing::warn!("导入书签：当前平台还没有文件选择框实现");
        None
    };

    let Some(src) = picked else {
        tracing::info!("导入书签：用户取消选择");
        return;
    };

    let options = core_bookmarks::ImportOptions {
        strategy: core_bookmarks::ImportStrategy::Merge,
        folder_name: None,
    };
    match svc.import_from_chrome(&src, &options) {
        Ok(report) => {
            tracing::info!(
                "导入书签：{} → 网址 {} 条、文件夹 {} 个、跳过重复 {} 条（源 checksum 校验：{:?}）",
                src.display(),
                report.imported_urls,
                report.imported_folders,
                report.skipped_duplicates,
                report.source_checksum_ok
            );
            // 导入后校验一次 checksum——这是"Chrome 侧无告警"的机器判据。
            if let Err(e) = svc.verify_checksum() {
                tracing::error!("导入书签：落盘后 checksum 校验失败：{e}");
            }
            refresh_bookmark_bar();
            // 导入完要看得见：书签栏默认收起，这时展开它。
            TABS.with(|cell| {
                let mut b = cell.borrow_mut();
                let Some(set) = b.as_mut() else { return };
                if !set.bookmarks_shown {
                    set.toggle_bookmarks();
                }
            });
        }
        Err(e) => tracing::error!("导入书签失败（{}）：{e}", src.display()),
    }
}

// --- 历史窗口 -------------------------------------------------------------

/// 打开历史窗口（已开着就提到最前）。
///
/// 走**下一个 run loop 回合**再创建窗口：CEF 的窗口创建会进 AppKit 的
/// 事件栈，直接在按钮回调里建窗口容易和当前事件派发栈打架
/// （M2.1.1 的导入向导就是这样崩过一次）。
pub(crate) fn show_history_window() {
    let mut t = ShowHistoryTask::new();
    post_task(ThreadId::UI, Some(&mut t));
}

/// 主窗口在屏幕上的矩形（左上 x/y + 宽/高）。
///
/// 历史窗口要**盖在主窗口中间**而不是屏幕左上角（默认 bounds 是 (0,0)，
/// 窗口创建回调里的居中会被随后的 bounds 设置盖掉）。
pub(crate) fn main_window_screen_rect() -> Option<(f64, f64, f64, f64)> {
    WINDOW_RECT.with(|c| *c.borrow())
}

/// 切换历史窗口的范围（本空间 / 全部历史）。
pub(crate) fn history_set_scope(scope: crate::chrome_ui::HistoryScope) {
    HISTORY.with(|h| {
        if let Some(w) = h.borrow_mut().as_mut() {
            w.set_scope(scope);
        }
    });
}

/// 关掉历史窗口。
pub(crate) fn close_history_window() {
    HISTORY.with(|h| {
        if let Some(w) = h.borrow_mut().take() {
            w.close();
        }
    });
}

/// 点某一条历史：在当前标签打开它，然后关掉历史窗口。
pub(crate) fn history_entry_pressed(idx: usize) {
    let Some(url) = crate::chrome_ui::history_entry_url(idx) else {
        tracing::warn!("历史：第 {idx} 项不存在");
        return;
    };
    tracing::info!("历史：打开 {url}");
    navigate_active(&url);
    close_history_window();
}

// 建历史窗口的任务（推迟到下一个 run loop 回合执行）。
wrap_task! {
    struct ShowHistoryTask {}
    impl Task {
        fn execute(&self) {
            HISTORY.with(|h| {
                let mut slot = h.borrow_mut();
                match slot.as_mut() {
                    Some(w) => w.bring_to_front(),
                    None => {
                        // 验收时可以用 RB_HISTORY_SCOPE=all 打开"全部历史"聚合视图。
                        let scope = match std::env::var("RB_HISTORY_SCOPE").ok().as_deref() {
                            Some("all") => crate::chrome_ui::HistoryScope::All,
                            _ => crate::chrome_ui::HistoryScope::Current,
                        };
                        match crate::chrome_ui::HistoryWindow::create(scope) {
                            Ok(w) => *slot = Some(w),
                            Err(e) => tracing::error!("历史窗口创建失败：{e}"),
                        }
                    }
                }
            });
        }
    }
}

// --- 身份空间窗口 ---------------------------------------------------------

/// 打开空间窗口（已开着就提到最前）。
pub(crate) fn show_space_window() {
    let mut t = ShowSpaceWindowTask::new();
    post_task(ThreadId::UI, Some(&mut t));
}

/// 关掉空间窗口。
pub(crate) fn close_space_window() {
    SPACE_WINDOW.with(|h| {
        if let Some(w) = h.borrow_mut().take() {
            w.close();
        }
    });
}

/// 当前选中的行 → 空间 id（行顺序与窗口里的一致）。
fn space_at(idx: usize) -> Option<bridge::SpaceId> {
    crate::chrome_ui::space_row_id(idx)
}

/// 切换空间：把 `current` 落盘，然后**受控重启**。
///
/// 为什么重启而不是原地换：`CefRequestContext` 的缓存 / Cookie / 代理都是
/// **建 context 时**按空间绑定的（M3 还查到 CEF 158 没有 `SetProxyConfiguration`）。
/// 原地换会出现"缓存是 A、代理是 B"的半切换状态。Chrome 切 profile 也是重启。
pub(crate) fn space_switch(idx: usize) {
    let Some(id) = space_at(idx) else {
        tracing::warn!("空间切换：第 {idx} 行不存在");
        return;
    };
    switch_space_by_id(id);
}

/// 按空间 id 切换（验收脚本用，GUI 走下标版本）。
pub(crate) fn switch_space_by_id(id: bridge::SpaceId) {
    let mut t = SwitchSpaceTask::new(id);
    post_task(ThreadId::UI, Some(&mut t));
}

/// 新建空间（名字取自窗口底部的输入框；空则用"空间 N"）。
pub(crate) fn space_create(ephemeral: bool) {
    let name = {
        let raw = crate::chrome_ui::space_name_input();
        let trimmed = raw.trim().to_string();
        if trimmed.is_empty() {
            format!("空间 {}", crate::spaces::rows().len() + 1)
        } else {
            trimmed
        }
    };
    match crate::spaces::create_space(&name, ephemeral) {
        Ok(id) => tracing::info!("新空间已创建：{id}（{name}，无痕={ephemeral}）"),
        Err(e) => tracing::error!("新建空间失败：{e}"),
    }
    post_task(ThreadId::UI, Some(&mut ReopenSpaceWindowTask::new()));
}

/// 删除空间（当前空间不能删）。
pub(crate) fn space_delete(idx: usize) {
    let Some(id) = space_at(idx) else {
        return;
    };
    match crate::spaces::remove_space(id) {
        Ok(()) => tracing::info!("空间已删除：{id}"),
        Err(e) => tracing::error!("删除空间失败：{e}"),
    }
    post_task(ThreadId::UI, Some(&mut ReopenSpaceWindowTask::new()));
}

// 建空间窗口的任务（下一 run loop 回合，理由同历史窗口）。
wrap_task! {
    struct ShowSpaceWindowTask {}
    impl Task {
        fn execute(&self) {
            SPACE_WINDOW.with(|slot| {
                let mut slot = slot.borrow_mut();
                match slot.as_mut() {
                    Some(w) => w.bring_to_front(),
                    None => match crate::chrome_ui::SpaceWindow::create() {
                        Ok(w) => *slot = Some(w),
                        Err(e) => tracing::error!("空间窗口创建失败：{e}"),
                    },
                }
            });
        }
    }
}

// 新建/删除后重建窗口，让列表立刻反映清单。
wrap_task! {
    struct ReopenSpaceWindowTask {}
    impl Task {
        fn execute(&self) {
            SPACE_WINDOW.with(|slot| {
                if let Some(w) = slot.borrow_mut().take() {
                    w.close();
                }
            });
            let mut t = ShowSpaceWindowTask::new();
            post_task(ThreadId::UI, Some(&mut t));
        }
    }
}

// --- 扩展管理窗口 ---------------------------------------------------------

/// 打开扩展窗口（已开着就提到最前）。
///
/// 和历史/空间窗口一样排到下一 run loop 回合：按钮回调在 AppKit 的鼠标
/// 派发栈里，直接建顶层窗口容易和事件栈打架（M2.1.1 的 SIGTRAP 教训）。
pub(crate) fn show_extension_window() {
    let mut t = ShowExtensionWindowTask::new();
    post_task(ThreadId::UI, Some(&mut t));
}

/// 关掉扩展窗口。
pub(crate) fn close_extension_window() {
    EXT_WINDOW.with(|h| {
        if let Some(w) = h.borrow_mut().take() {
            w.close();
        }
    });
}

/// 启停：低权限普通空间的启停直接落盘；需要授权的（高权限 / 无痕空间）
/// 先弹权限确认窗，用户确认后才带授权落盘（M4.3）。
///
/// 注意 CEF 158 不能在运行时加载扩展，真正生效在下次启动；窗口底部有明确提示。
pub(crate) fn extension_toggle(idx: usize) {
    if crate::extensions::toggle(idx) {
        // 需要确认：不落盘，弹权限确认窗。
        PENDING_EXT.with(|c| c.set(idx));
        let mut t = ShowPermissionConsentTask::new();
        post_task(ThreadId::UI, Some(&mut t));
        return;
    }
    let mut t = ReopenExtensionWindowTask::new();
    post_task(ThreadId::UI, Some(&mut t));
}

/// 行内「权限」按钮：只读权限详情窗。
pub(crate) fn extension_show_permissions(idx: usize) {
    PENDING_EXT.with(|c| c.set(idx));
    let mut t = ShowPermissionInfoTask::new();
    post_task(ThreadId::UI, Some(&mut t));
}

/// 权限确认窗里点了「确认启用」：带授权落盘 → 关窗 → 刷新扩展窗口。
pub(crate) fn extension_grant() {
    let idx = PENDING_EXT.with(|c| c.get());
    crate::extensions::grant(idx);
    close_permission_window();
    let mut t = ReopenExtensionWindowTask::new();
    post_task(ThreadId::UI, Some(&mut t));
}

/// 关权限窗。
pub(crate) fn close_permission_window() {
    PERMISSION_WINDOW.with(|h| {
        if let Some(w) = h.borrow_mut().take() {
            w.close();
        }
    });
}

/// 权限窗的数据源（chrome_ui 的 `PermissionWindow::create` 调用）。
pub(crate) fn pending_permission_info(
) -> Option<(String, String, Vec<core_ext::PermissionLine>, bool)> {
    let idx = PENDING_EXT.with(|c| c.get());
    crate::extensions::permission_info(idx)
}

/// 卸载：同上。
pub(crate) fn extension_uninstall(idx: usize) {
    crate::extensions::uninstall(idx);
    let mut t = ReopenExtensionWindowTask::new();
    post_task(ThreadId::UI, Some(&mut t));
}

/// 手动刷新列表（CLI 改过清单时用）。
pub(crate) fn extension_refresh() {
    let mut t = ReopenExtensionWindowTask::new();
    post_task(ThreadId::UI, Some(&mut t));
}

/// 安装未打包扩展：延迟打开目录选择框（绝不在鼠标事件栈内跑模态面板）。
pub(crate) fn extension_install() {
    let mut t = InstallExtensionPanelTask::new();
    post_delayed_task(ThreadId::UI, Some(&mut t), 120);
}

/// 安装 CRX3 扩展包：延迟打开文件选择框，校验通过才登记（M4.2）。
pub(crate) fn extension_install_crx() {
    let mut t = InstallCrxPanelTask::new();
    post_delayed_task(ThreadId::UI, Some(&mut t), 120);
}

wrap_task! {
    struct ShowExtensionWindowTask {}
    impl Task {
        fn execute(&self) {
            EXT_WINDOW.with(|slot| {
                let mut slot = slot.borrow_mut();
                match slot.as_mut() {
                    Some(w) => w.bring_to_front(),
                    None => match crate::chrome_ui::ExtensionWindow::create() {
                        Ok(w) => *slot = Some(w),
                        Err(e) => tracing::error!("扩展窗口创建失败：{e}"),
                    },
                }
            });
        }
    }
}

wrap_task! {
    struct ReopenExtensionWindowTask {}
    impl Task {
        fn execute(&self) {
            EXT_WINDOW.with(|slot| {
                if let Some(w) = slot.borrow_mut().take() {
                    w.close();
                }
            });
            let mut t = ShowExtensionWindowTask::new();
            post_task(ThreadId::UI, Some(&mut t));
        }
    }
}

wrap_task! {
    struct InstallExtensionPanelTask {}
    impl Task {
        fn execute(&self) {
            // e2e 剧本模式：面板无法自动化，用环境变量模拟"用户在面板里
            // 选中了某个目录"，走同一条安装 + 刷新链路。
            let picked = std::env::var("RB_EXT_INSTALL_DIR").ok().map(PathBuf::from);
            #[cfg(target_os = "macos")]
            let picked = picked.or_else(|| macos_ns::open_directory_panel(None));
            #[cfg(not(target_os = "macos"))]
            let picked = picked.or_else(|| {
                tracing::warn!("安装扩展：当前平台还没有目录选择框实现");
                None
            });
            let Some(dir) = picked else {
                tracing::info!("安装扩展：用户取消选择");
                return;
            };
            crate::extensions::install_unpacked(&dir);
            let mut t = ReopenExtensionWindowTask::new();
            post_task(ThreadId::UI, Some(&mut t));
        }
    }
}

wrap_task! {
    struct ShowPermissionConsentTask {}
    impl Task {
        fn execute(&self) {
            PERMISSION_WINDOW.with(|slot| {
                let mut slot = slot.borrow_mut();
                // 详情窗/上一轮确认窗还开着就让位：确认窗优先级更高，
                // 否则用户从详情窗直接点「授权启用」会永远弹不出确认窗。
                if let Some(old) = slot.take() {
                    old.close();
                }
                match crate::chrome_ui::PermissionWindow::create(true) {
                    Ok(w) => *slot = Some(w),
                    Err(e) => tracing::error!("权限确认窗创建失败：{e}"),
                }
            });
        }
    }
}

wrap_task! {
    struct ShowPermissionInfoTask {}
    impl Task {
        fn execute(&self) {
            PERMISSION_WINDOW.with(|slot| {
                if slot.borrow().is_some() {
                    return;
                }
                match crate::chrome_ui::PermissionWindow::create(false) {
                    Ok(w) => *slot.borrow_mut() = Some(w),
                    Err(e) => tracing::error!("权限详情窗创建失败：{e}"),
                }
            });
        }
    }
}

// M4.3 实机验收剧本（`RB_PERM_TEST=1` 时排程，无鼠标驱动弹窗语义）。
wrap_task! {
    struct PermScriptDetailTask {}
    impl Task {
        fn execute(&self) {
            tracing::info!("剧本：打开权限详情窗（行 0）");
            extension_show_permissions(0);
        }
    }
}

wrap_task! {
    struct PermScriptToggleTask {}
    impl Task {
        fn execute(&self) {
            tracing::info!("剧本：高权限扩展点「授权启用」");
            // 详情窗还开着，先关掉再 toggle（真实用户路径）。
            close_permission_window();
            extension_toggle(0);
        }
    }
}

wrap_task! {
    struct PermScriptGrantTask {}
    impl Task {
        fn execute(&self) {
            tracing::info!("剧本：权限确认窗点「确认启用」");
            extension_grant();
        }
    }
}

// M5.2 捕获剧本：向登录测试页注入测试凭据并提交。
//
// 注入用的是与填充同一通道（`execute_java_script`）——这模拟的是
// 「用户真实键入」这一步，而**捕获**由真实 ext-password 扩展完成，
// 所以整条链（cs 捕获 → title → on_captured → 决策 → 落库）都是真链路。
wrap_task! {
    struct PwCaptureTestTask {}
    impl Task {
        fn execute(&self) {
            tracing::info!("剧本：捕获注入任务已触发");
            with_active_browser(|b| {
                tracing::info!("剧本：活动标签可用，开始注入");
                let Some(f) = b.main_frame() else {
                    tracing::warn!("捕获剧本：主框架为空");
                    return;
                };
                // RB_PW_SIM=1：剧本直接模拟 cs 的捕获上报（`RBPW:` title）。
                // 用途：CEF 无痕上下文实测不跑 --load-extension 的 content
                // script（见 M5.2 笔记），vault 决策层的无痕拒绝改由这条
                // 通道验证——决策层仍然是真链路，只有"cs 捕获"这一步被模拟。
                let sim = if std::env::var("RB_PW_SIM").ok().as_deref() == Some("1") {
                    let enc = |s: &str| {
                        use base64::Engine;
                        base64::engine::general_purpose::STANDARD
                            .encode(s.as_bytes())
                            .replace('+', "-")
                            .replace('/', "_")
                            .trim_end_matches('=')
                            .to_string()
                    };
                    format!(
                        "document.title = 'RBPW:u={u};p={p}';",
                        u = enc("alice@example.com"),
                        p = enc("T3st-P@ss captured"),
                    )
                } else {
                    String::new()
                };
                // 测试凭据可由环境变量覆盖：气泡轮次要换一组新凭据，
                // 否则决策层判「同值已存在」就不会弹气泡了。
                let user = std::env::var("RB_PW_TEST_USER")
                    .unwrap_or_else(|_| "alice@example.com".into());
                let pw = std::env::var("RB_PW_TEST_PW")
                    .unwrap_or_else(|_| "T3st-P@ss captured".into());
                let js = format!(
                    "(() => {{ \
const u = document.getElementById('user'); \
const p = document.getElementById('pass'); \
if (!u || !p) {{ document.title = 'RBEXT:pw.cap=err:nofield'; return; }} \
u.value = {u_js}; \
p.value = {p_js}; \
u.dispatchEvent(new Event('input', {{bubbles: true}})); \
p.dispatchEvent(new Event('input', {{bubbles: true}})); \
document.title = 'RBEXT:pw.cap=fired'; \
const f = document.getElementById('f'); \
if (f.requestSubmit) {{ f.requestSubmit(); }} else {{ f.dispatchEvent(new Event('submit', {{bubbles: true, cancelable: true}})); }} \
{sim} \
}})()",
                    u_js = crate::passwords::js_string(&user),
                    p_js = crate::passwords::js_string(&pw),
                );
                let code = CefString::from(js.as_str());
                let src = CefString::from("rb://pw-capture-test");
                f.execute_java_script(Some(&code), Some(&src), 0);
            });
        }
    }
}

// M5.2 填充剧本：vault 第一条凭据 → `passwords::fill_into` → 800ms 后
// 回读字段值写 RBEXT 探针（`pw.fill=u=ok;p=ok`），e2e 从 CSV 断言。
wrap_task! {
    struct PwFillTestTask {}
    impl Task {
        fn execute(&self) {
            let Some(space) = crate::spaces::current_space() else {
                tracing::warn!("填充剧本：没有当前空间");
                return;
            };
            with_active_browser(|b| {
                let Some(f) = b.main_frame() else {
                    tracing::warn!("填充剧本：主框架为空");
                    return;
                };
                let url = LAST_URL.with(|m| {
                    m.borrow().get(&b.identifier()).cloned().unwrap_or_default()
                });
                // 页面 URL 带路径，Origin 只收 scheme://host——归一化在 passwords 里。
                match crate::passwords::origin_of(&url) {
                    Some(origin) => {
                        fill_round(&f, space, &origin);
                    }
                    None => tracing::warn!("填充剧本：页面 URL 无法归一化为 origin（{url}）"),
                }
            });
        }
    }
}

/// 填充剧本的第二段：找凭据 → fill_into → 排程回读校验。
fn fill_round(f: &cef::Frame, space: bridge::SpaceId, origin: &bridge::Origin) {
    let Some(meta) = crate::passwords::find_first(space, origin) else {
        tracing::warn!("填充剧本：vault 里没有 {origin} 的凭据");
        return;
    };
    if !crate::passwords::fill_into(f, &meta) {
        tracing::warn!("填充剧本：fill_into 返回失败");
    }
    // 回读校验（延迟 800ms 等 JS 执行完）。
    let mut t = PwFillVerifyTask::new();
    post_delayed_task(ThreadId::UI, Some(&mut t), 800);
}

wrap_task! {
    struct PwFillVerifyTask {}
    impl Task {
        fn execute(&self) {
            with_active_browser(|b| {
                let Some(f) = b.main_frame() else { return };
                let js = "(() => { \
const u = document.getElementById('user'); \
const p = document.getElementById('pass'); \
document.title = 'RBEXT:pw.fill.u=' + (u && u.value ? 'ok' : 'empty') + ';pw.fill.p=' + (p && p.value ? 'ok' : 'empty'); \
})()";
                let code = CefString::from(js);
                let src = CefString::from("rb://pw-fill-verify");
                f.execute_java_script(Some(&code), Some(&src), 0);
            });
        }
    }
}

// M5.3 气泡保存剧本：点保存气泡上的「保存」（走 prompt_accept 的
// 真链路：take_pending → save_confirmed → vault 落盘）。
wrap_task! {
    struct PwBubbleAcceptTask {}
    impl Task {
        fn execute(&self) {
            tracing::info!("剧本：气泡点「保存」");
            prompt_accept();
        }
    }
}

// M5.3 填充气泡剧本：点填充气泡上的「填充」（fill_accept 真链路）。
wrap_task! {
    struct PwBubbleFillTask {}
    impl Task {
        fn execute(&self) {
            tracing::info!("剧本：气泡点「填充」");
            fill_accept();
        }
    }
}

wrap_task! {
    struct InstallCrxPanelTask {}
    impl Task {
        fn execute(&self) {
            #[cfg(target_os = "macos")]
            let picked = macos_ns::open_crx_panel(None);
            #[cfg(not(target_os = "macos"))]
            let picked: Option<PathBuf> = {
                tracing::warn!("安装 CRX3：当前平台还没有文件选择框实现");
                None
            };
            let Some(file) = picked else {
                tracing::info!("安装 CRX3：用户取消选择");
                return;
            };
            crate::extensions::install_crx(&file);
            let mut t = ReopenExtensionWindowTask::new();
            post_task(ThreadId::UI, Some(&mut t));
        }
    }
}

/// shell 单引号转义（拼给 `/bin/sh -c` 的参数）。
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// 收集当前打开的页面 URL（重启后恢复标签用）。
fn open_urls() -> Vec<String> {
    CREATED.with(|c| {
        c.borrow()
            .iter()
            .filter_map(|b| LAST_URL.with(|m| m.borrow().get(&b.id).cloned()))
            .filter(|u| crate::history::is_recordable(u))
            .collect()
    })
}

// 切换空间的重启任务。
wrap_task! {
    struct SwitchSpaceTask {
        space: bridge::SpaceId,
    }
    impl Task {
        fn execute(&self) {
            let id = self.space;
            if let Err(e) = crate::spaces::set_current_space(id) {
                tracing::error!("切换空间失败：{e}");
                return;
            }
            tracing::info!("空间切换：已把当前空间设为 {id}，准备重启");

            let Ok(bin) = std::env::current_exe() else {
                tracing::error!("切换空间失败：拿不到可执行文件");
                return;
            };
            let urls = open_urls();
            let mut script = String::from(
                "unset RB_SPACE RB_SPACE_SWITCH RB_HISTORY_TEST RB_IMPORT_TEST RB_SPACE_TEST\n",
            );
            script.push_str(&format!(
                "while kill -0 {} 2>/dev/null; do sleep 0.1; done\n",
                std::process::id()
            ));
            script.push_str(&format!("exec {} --shell", sh_quote(&bin.to_string_lossy())));
            if !urls.is_empty() {
                script.push_str(&format!(" --urls {}", sh_quote(&urls.join(","))));
            }
            if let Some(ext) = OPTIONS.get().and_then(|o| o.ext.as_ref()) {
                script.push_str(&format!(" --ext {}", sh_quote(&ext.to_string_lossy())));
            }
            script.push('\n');

            match std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .spawn()
            {
                Ok(child) => tracing::info!("重启进程已排程（pid={}）", child.id()),
                Err(e) => {
                    tracing::error!("排程重启失败：{e}");
                    return;
                }
            }
            cef_window_close();
        }
    }
}

/// 按网址更新工具栏的 ☆ / ★ 状态。
fn set_star_for(url: &str) {
    let marked = crate::bookmarks::service()
        .map(|s| s.has_url(url))
        .unwrap_or(false);
    TABS.with(|cell| {
        if let Some(tb) = cell.borrow().as_ref().and_then(|s| s.toolbar.as_ref()) {
            tb.set_star(marked);
        }
    });
}

/// 显示/隐藏书签栏（工具栏最右的 ▤）。
pub(crate) fn toggle_bookmark_bar() {
    TABS.with(|cell| {
        let mut b = cell.borrow_mut();
        if let Some(set) = b.as_mut() {
            set.toggle_bookmarks();
        }
    });
}

// --- 地址栏编辑态 + 加载态 -----------------------------------------------

/// 失焦后的宽限期（毫秒）：这段时间内仍算"用户还在编辑"。
///
/// 为什么要宽限：macOS 下地址栏会在页面加载时被 Chromium 的子视图抢走
/// first responder（实测 `on_blur` 触发时 `加载中=false`，是焦点自己跳走的，
/// 不是用户离开）。用户正在打字时遇到这种情况，直接判"编辑结束"会把
/// 用户的半截输入冲掉——正是这条需求要消灭的 bug。
const ADDRESS_GRACE_MS: i64 = 2500;

/// 失焦后把焦点要回来的延迟（毫秒）。
///
/// 不在 `on_blur` 里同步要：那是 AppKit 焦点切换的过程中，重入 `RequestFocus`
/// 可能被忽略或造成反复。延后一拍更稳。
const ADDRESS_REFOCUS_MS: i64 = 120;

/// 设置"用户正在地址栏里编辑"。
///
/// 只在**状态变化**时记日志：`on_after_user_action` 每敲一个字符就调一次，
/// 无脑打印会把日志淹掉（实测一次输入刷出 26 行）。
pub(crate) fn set_address_editing(editing: bool) {
    if ADDRESS_EDITING.get() == editing {
        return;
    }
    ADDRESS_EDITING.set(editing);
    tracing::info!("地址栏编辑态：{}", if editing { "开始" } else { "结束" });
}

/// 用户是否动过地址栏里的字（"正在输入"的权威信号）。
pub(crate) fn address_dirty() -> bool {
    ADDRESS_DIRTY.get()
}

/// 标记/清除"用户动过字"。
pub(crate) fn set_address_dirty(dirty: bool) {
    if ADDRESS_DIRTY.get() == dirty {
        return;
    }
    ADDRESS_DIRTY.set(dirty);
    tracing::info!(
        "地址栏输入态：{}",
        if dirty {
            "有未提交输入"
        } else {
            "无未提交输入"
        }
    );
}

/// 记录一次地址栏焦点/编辑状态快照（诊断用）。
pub(crate) fn log_address_state(what: &str) {
    tracing::info!(
        "地址栏状态[{what}]：焦点={} 编辑态={} 有输入={} 加载中={}",
        address_has_focus(),
        ADDRESS_EDITING.get(),
        ADDRESS_DIRTY.get(),
        LOADING.get()
    );
}

/// 地址栏获得焦点（`ViewDelegate::on_focus`）。
pub(crate) fn handle_address_focus() {
    set_address_editing(true);
    log_address_state("获得焦点");
}

/// 用户动了地址栏里的字（`TextfieldDelegate::on_after_user_action`）。
///
/// 这是**唯一**由真实键盘动作触发的信号，比焦点可靠得多。
pub(crate) fn handle_address_user_action() {
    set_address_editing(true);
    set_address_dirty(true);
    // 用户又动了字 → 之前排的"放弃编辑"不再成立。
    cancel_address_grace();
}

/// 地址栏失去焦点（`ViewDelegate::on_blur`）。
///
/// 分两种情况：
/// - 用户**没动过字** → 只是焦点走了，结束编辑会话即可。
/// - 用户**动过字** → 不能立刻判"编辑结束"：页面加载会把焦点抢走，
///   此时用户的半截输入正等着被保护。走宽限期，期间仍不回填。
pub(crate) fn handle_address_blur() {
    if !ADDRESS_DIRTY.get() {
        log_address_state("失去焦点");
        set_address_editing(false);
        return;
    }
    log_address_state("失去焦点（有未提交输入，进入宽限期）");
    // 把键盘输入还给地址栏：否则用户接着敲的字会打进网页里去。
    let mut refocus = AddressRefocusTask::new();
    post_delayed_task(ThreadId::UI, Some(&mut refocus), ADDRESS_REFOCUS_MS);
    // 武装宽限令牌：用户再动字 → `cancel_address_grace` 令它失效。
    ADDRESS_GRACE_TOKEN.with(|c| c.set(c.get().wrapping_add(1)));
    ADDRESS_GRACE_ARMED.set(true);
    let mut grace = AddressGraceTask::new();
    post_delayed_task(ThreadId::UI, Some(&mut grace), ADDRESS_GRACE_MS);
}

/// 撤销宽限期任务（用户又回来编辑了）。
///
/// CEF 没有"取消已投递的延迟任务"的 API，所以用**令牌**代替：
/// 令牌失效后，宽限任务醒来发现令牌不对就直接什么都不做。
pub(crate) fn cancel_address_grace() {
    ADDRESS_GRACE_TOKEN.with(|c| c.set(c.get().wrapping_add(1)));
    ADDRESS_GRACE_ARMED.with(|c| c.set(false));
}

/// 放弃地址栏编辑（Esc）：丢掉未提交输入，地址栏恢复成真实 URL。
pub(crate) fn cancel_address_editing() {
    tracing::info!("地址栏：Esc 取消编辑");
    cancel_address_grace();
    set_address_dirty(false);
    set_address_editing(false);
    restore_address_from_active();
}

/// 宽限期结束：如果用户一直没再动字，就放弃编辑并把地址栏恢复成真实 URL。
///
/// 这条对应 Chrome 的行为：用户在地址栏打了半截字然后点到网页上，
/// Chrome 会把地址栏还原成当前页面的 URL。我们没有"点击网页"这个事件
/// （Views 层拿不到鼠标事件），只能用"焦点离开且不再输入"来近似。
fn address_grace_expired() {
    if !ADDRESS_GRACE_ARMED.get() {
        return;
    }
    ADDRESS_GRACE_ARMED.set(false);
    if ADDRESS_DIRTY.get() && !address_has_focus() {
        tracing::info!("地址栏：宽限期结束且无新输入，放弃编辑并恢复真实 URL");
        set_address_dirty(false);
        set_address_editing(false);
        restore_address_from_active();
    }
}

/// 把地址栏恢复成活动标签的真实 URL（放弃编辑时用）。
fn restore_address_from_active() {
    let Some(url) = active_url() else { return };
    TABS.with(|cell| {
        if let Some(tb) = cell.borrow().as_ref().and_then(|s| s.toolbar.as_ref()) {
            tb.set_address(&url);
        }
    });
    tracing::info!("地址栏：已恢复为 {url}");
}

/// 失焦后把焦点要回地址栏（用户还在打字，键盘输入不能丢给网页）。
fn address_refocus() {
    if !ADDRESS_DIRTY.get() {
        return;
    }
    if address_has_focus() {
        return;
    }
    focus_address();
    tracing::info!("地址栏：已把焦点要回来（用户仍在输入）");
}

/// 当前"正在编辑地址栏"标志（诊断用）。
pub(crate) fn address_editing() -> bool {
    ADDRESS_EDITING.get()
}

/// 地址栏此刻是否持有键盘焦点（诊断用）。
///
/// 与 `Toolbar::address_has_focus` 同源，但这里直接返回 bool 便于日志。
pub(crate) fn address_has_focus() -> bool {
    TABS.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|s| s.toolbar.as_ref())
            .map(|t| t.address_has_focus())
            .unwrap_or(false)
    })
}

/// 让地址栏拿到键盘焦点（走 CEF `RequestFocus`，比合成鼠标点击确定）。
pub(crate) fn focus_address() -> bool {
    TABS.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|s| s.toolbar.as_ref())
            .map(|t| {
                t.focus_address();
                t.address_is_focusable()
            })
            .unwrap_or(false)
    })
}

/// 当前是否正在加载（活动标签）。
pub(crate) fn is_loading() -> bool {
    LOADING.get()
}

/// 停止当前活动标签的加载。
pub(crate) fn nav_stop() {
    let stopped = CREATED.with(|c| {
        let active = TABS.with(|t| t.borrow().as_ref().map(|s| s.active));
        let Some(idx) = active else { return false };
        let list = c.borrow();
        let Some(child) = list.get(idx) else {
            return false;
        };
        // `stop_load` 在 `Browser` 上，不在 `BrowserHost` 上：
        // `BrowserHost::browser()` 拿到当前 Browser 句柄再调。
        if let Some(b) = child.host.browser() {
            b.stop_load();
        }
        true
    });
    if stopped {
        LOADING.set(false);
    }
}

/// 刷新工具栏的「刷新 / 停止」按钮状态。
fn set_loading_state(loading: bool) {
    LOADING.set(loading);
    let btn = TABS.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|s| s.toolbar.as_ref())
            .map(|t| {
                t.set_loading(loading);
                t.reload_button_text()
            })
    });
    if let Some(text) = btn {
        tracing::info!(
            "加载态：{}（刷新按钮显示 {text:?}）",
            if loading { "加载中" } else { "已结束" }
        );
    }
}

// --- 保存密码气泡 ---------------------------------------------------------

/// 弹出一个保存密码气泡（独立 Views 小窗）。
///
/// M1 DoD：「保存密码气泡以独立 Views 小窗可正常呈现」。
///
/// **检测通道为什么不在这里**：cef-rs 158 **没有** `CefFrame::ExecuteJavaScript`
/// （C API 里根本没导出），也没有 `CefDOMNode` / `CefDOMVisitor` 的封装，
/// 所以浏览器侧无法自己看到"页面上有个 password 输入框"。真正的检测要走
/// MV3 扩展的 content script（`ext-password`，属 M4/M5）经 native messaging 回报。
/// 这里先把**呈现**这一半做完整，并留出 `request_save_prompt` 这个接入口。
pub(crate) fn request_save_prompt(site: &str, user: &str) {
    PROMPT.with(|cell| {
        // 已有气泡在显示时，先把旧的收掉，避免叠一堆。
        if let Some(old) = cell.borrow_mut().take() {
            old.dismiss("重建气泡时收旧的");
        }
    });
    match crate::chrome_ui::SavePromptWindow::create(site, user) {
        Ok(w) => {
            tracing::info!("保存密码气泡已弹出：站点={site} 用户名={user}");
            PROMPT.with(|cell| *cell.borrow_mut() = Some(w));
            // 记坐标要在放进 PROMPT 之后——之前取不到（还没存进去）。
            PROMPT.with(|cell| {
                if let Some(p) = cell.borrow().as_ref() {
                    let (x, y, wd, ht) = p.screen_rect();
                    tracing::info!("气泡屏幕坐标：({x:.0},{y:.0},{wd:.0},{ht:.0})");
                }
            });
        }
        Err(e) => tracing::error!("保存密码气泡创建失败：{e:#}"),
    }
}

/// 气泡上点「保存」。M5.3 接真：取走待保存捕获 → 落库 vault。
pub(crate) fn prompt_accept() {
    PROMPT.with(|cell| {
        if let Some(w) = cell.borrow_mut().take() {
            w.dismiss("用户点保存");
        }
    });
    match crate::passwords::take_pending() {
        Some((origin, username, password)) => {
            if crate::passwords::save_confirmed(origin, username, password) {
                tracing::info!("密码已保存（气泡确认）");
            } else {
                tracing::warn!("气泡确认保存失败（空间或 vault 不可用）");
            }
        }
        None => {
            tracing::warn!("气泡确认保存：没有待保存的捕获");
        }
    }
}

/// 气泡上点「不保存」。
pub(crate) fn prompt_dismiss() {
    PROMPT.with(|cell| {
        if let Some(w) = cell.borrow_mut().take() {
            w.dismiss("用户点不保存");
        }
    });
    // 丢弃待保存捕获（不落库；「从不保存」走 CLI/GUI 设置，见 M5.3 笔记）。
    let _ = crate::passwords::take_pending();
    tracing::info!("保存密码：已忽略");
}

// --- 填充密码气泡（M5.3）---------------------------------------------------

/// 弹出填充密码气泡。登录页加载完成且 vault 里有该站候选时由
/// `on_load_end` → `passwords::maybe_prompt_fill` 触发。
pub(crate) fn request_fill_prompt(site: &str, user: &str) {
    FILL_PROMPT.with(|cell| {
        if let Some(old) = cell.borrow_mut().take() {
            old.dismiss("重建填充气泡时收旧的");
        }
    });
    match crate::chrome_ui::SavePromptWindow::create_fill(site, user) {
        Ok(w) => {
            tracing::info!("填充密码气泡已弹出：站点={site} 用户名={user}");
            FILL_PROMPT.with(|cell| *cell.borrow_mut() = Some(w));
        }
        Err(e) => tracing::error!("填充密码气泡创建失败：{e:#}"),
    }
}

/// 填充气泡上点「填充」：取回候选凭据 → `fill_into` 注入活动标签。
pub(crate) fn fill_accept() {
    FILL_PROMPT.with(|cell| {
        if let Some(w) = cell.borrow_mut().take() {
            w.dismiss("用户点填充");
        }
    });
    let Some(meta) = crate::passwords::take_fill_pending() else {
        tracing::warn!("填充气泡确认：没有待填充的候选");
        return;
    };
    with_active_browser(|b| match b.main_frame() {
        Some(f) => {
            if crate::passwords::fill_into(&f, &meta) {
                tracing::info!("密码已填充（气泡确认）");
                // 回读校验（与直接填充剧本共用），e2e 从 RBEXT 探针断言。
                let mut t = PwFillVerifyTask::new();
                post_delayed_task(ThreadId::UI, Some(&mut t), 800);
            } else {
                tracing::warn!("密码填充失败（vault 不可读或凭据不属于当前空间）");
            }
        }
        None => tracing::warn!("密码填充失败：主框架为空"),
    });
}

/// 填充气泡上点「忽略」。
pub(crate) fn fill_dismiss() {
    FILL_PROMPT.with(|cell| {
        if let Some(w) = cell.borrow_mut().take() {
            w.dismiss("用户点忽略");
        }
    });
    let _ = crate::passwords::take_fill_pending();
    tracing::info!("填充密码：已忽略");
}

/// 地址栏同步。由 `DisplayHandler::on_address_change` 调用（仅主框架）。
pub(crate) fn on_address_changed(url: &str) {
    apply_address(url, "地址变化回调");
}

/// 把地址栏同步成 `url`。
///
/// `reason` 只进日志，用来区分这次同步的来源（页面跳转 / 标签切换）。
///
/// 保护规则（用户正在编辑就不回填）见 `ADDRESS_DIRTY` 的注释。
fn apply_address(url: &str, reason: &str) {
    // "用户正在编辑地址栏"的判定 = **地址栏此刻有焦点** 或 **用户动过字**。
    //
    // 为什么焦点不能单独当判据：macOS 下页面加载会把 first responder 从
    // 地址栏抢走（实测 `on_blur` 触发时 `加载中=false`，是焦点自己跳走的）。
    // 只看焦点，用户正在打字时页面一跳转，输入框就被冲掉——正是要消灭的 bug。
    //
    // 为什么"动过字"是可靠判据：`on_after_user_action` 只由真实键盘动作触发，
    // 程序回填（`set_text`）不会触发它。
    let has_focus = address_has_focus();
    let dirty = ADDRESS_DIRTY.get();
    let editing = ADDRESS_EDITING.get();
    tracing::info!("{reason}：{url}（焦点={has_focus} 编辑态={editing} 有输入={dirty}）");
    // 用户正在地址栏里编辑时**不覆盖**输入框——
    // 否则页面一跳转就把用户正在打的字冲掉。
    if has_focus || dirty || editing {
        tracing::info!("地址栏正在编辑，暂不回填（{url}）");
        return;
    }
    set_address_editing(false);
    TABS.with(|cell| {
        if let Some(tb) = cell.borrow().as_ref().and_then(|s| s.toolbar.as_ref()) {
            tb.set_address(url);
        }
    });
    // 星标跟着地址走：这个页面收藏了没有。
    set_star_for(url);
}

/// 地址栏同步到活动标签当前所在的 URL。
///
/// 切换标签时必须调用：地址栏显示的是"**活动标签**现在在哪"，
/// 不跟着切的话就会停在上一个标签的地址上（实测过：切到标签 2，
/// 页面已经是标签 2 的内容，地址栏却还是标签 1 的 URL）。
fn sync_address_to_active(reason: &str) {
    let Some(active) = TABS.with(|t| t.borrow().as_ref().map(|s| s.active)) else {
        return;
    };
    let Some(id) = CREATED.with(|c| c.borrow().get(active).map(|b| b.id)) else {
        return;
    };
    let Some(url) = LAST_URL.with(|m| m.borrow().get(&id).cloned()) else {
        return;
    };
    apply_address(&url, reason);
    // 地址栏正在编辑时 `apply_address` 会提前返回（不回填），但星标仍要跟着标签切。
    set_star_for(&url);
}

/// 后退/前进按钮可用态。由加载结束时刷新。
pub(crate) fn on_nav_state(can_back: bool, can_forward: bool) {
    tracing::info!("导航态刷新：后退={can_back} 前进={can_forward}");
    TABS.with(|cell| {
        if let Some(tb) = cell.borrow().as_ref().and_then(|s| s.toolbar.as_ref()) {
            tb.set_nav_state(can_back, can_forward);
        }
    });
}

fn c_int_from(b: bool) -> ::std::os::raw::c_int {
    if b {
        1
    } else {
        0
    }
}

/// 窗口客户区尺寸：Views 里子视图的 bounds 相对客户区，
/// 拿不到窗口 bounds 时退回 `initial_bounds` 的默认值。
fn content_size_of(window: &Window) -> (i32, i32) {
    let b = View::from(window).bounds();
    if b.width > 0 && b.height > 0 {
        (b.width, b.height)
    } else {
        (WINDOW_WIDTH, WINDOW_HEIGHT)
    }
}

/// 建一个顶层窗口。标题只放产品名：真正的标题在标签就绪后由
/// `TabSet::update_window_title` 用活动标签的页面标题替换。
fn new_top_level_window() -> Result<Window> {
    let mut delegate = SimpleWindowDelegate::new();
    let window = window_create_top_level(Some(&mut delegate))
        .ok_or_else(|| anyhow!("cef_window_create_top_level 返回空"))?;

    window.set_title(Some(&CefString::from(WINDOW_TITLE)));
    Ok(window)
}

/// 建窗口 + N 个子浏览器（ADR-006 主线）。
///
/// 顺序很重要：**先建浏览器、后挂标签条**。子浏览器是直接 `addSubview` 到窗口视图上的，
/// 最后添加的视图在最上层；标签条必须最后加，否则会被页面盖住。
fn create_window(url: &str, mut request_context: Option<&mut RequestContext>) -> Result<()> {
    let runtime = match runtime_mode() {
        RuntimeMode::Chrome => "chrome",
        RuntimeMode::Alloy => "alloy",
    };
    let count = OPTIONS.get().map(|o| o.tabs).unwrap_or(1).max(1);

    let window = new_top_level_window()?;
    let parent = window.window_handle();

    // 高度必须按**真实内容视图**取，不能用 Views 的 bounds：
    // 实测两者差 32px（Views 报 837，BridgedContentView 实际 805）。
    // 差这一点就会让页面矩形压进标签条区域，表现为"标签条被页面盖住"。
    let (mut w, mut h) = content_size_of(&window);
    #[cfg(target_os = "macos")]
    {
        if let Some(f) = macos_ns::frame(parent) {
            if f.size.width > 0.0 && f.size.height > 0.0 {
                w = f.size.width as i32;
                h = f.size.height as i32;
            }
        }
    }

    // 坐标系朝向决定"标签条下方的可用区域"怎么算。AppKit 默认原点在左下，
    // Chromium 习惯左上——不确认就必然算反，所以把判定结果打进日志。
    #[cfg(target_os = "macos")]
    tracing::info!(
        "窗口视图 class={} flipped={:?} 内容区 {w}x{h}",
        macos_ns::class_name(parent),
        macos_ns::is_flipped(parent)
    );

    // 实测结论：窗口内容视图 `BridgedContentView` 的 `isFlipped` 为 false，
    // 即 AppKit 坐标系原点在**左下**；而 CEF Views 的原点在**左上**。
    // 所以页面贴底(y=0)、高度扣掉标签条，标签条在 Views 坐标里贴顶(y=0)——
    // 两个坐标系各自取 0 反而对得上，不要在这里做 y 偏移换算。
    let bounds = Rect {
        x: 0,
        y: 0,
        width: w,
        height: (h - CHROME_H).max(1),
    };
    tracing::info!(
        "创建窗口（runtime={runtime}, 标签数={count}, 页面区域 y={} h={}）",
        bounds.y,
        bounds.height
    );

    let mut clients = Vec::with_capacity(count);
    let urls = OPTIONS.get().map(|o| o.urls.as_slice()).unwrap_or(&[]);
    for i in 0..count {
        let tab_url = tab_url_for(urls, url, i, count);
        let info = WindowInfo::default().set_as_child(parent, &bounds);
        let mut client = BrowserClient::new();
        let settings = BrowserSettings::default();

        // **每个标签一个专属上下文**：从空间基座派生（共享存储、对象不同）。
        // 这是崩溃隔离的结构性保证——见 `derive_tab_context` 的注释。
        // 派生失败就退回基座：隔离退化，但不崩、不白屏。
        let mut tab_ctx = derive_tab_context();
        if tab_ctx.is_none() {
            tracing::warn!(
                "第 {} 个标签派生上下文失败，退回空间基座（崩溃隔离退化）",
                i + 1
            );
        }
        let ctx_ref: Option<&mut RequestContext> = match tab_ctx.as_mut() {
            Some(c) => Some(c),
            None => request_context.as_deref_mut(),
        };

        let ok = browser_host_create_browser(
            Some(&info),
            Some(&mut client),
            Some(&CefString::from(tab_url.as_str())),
            Some(&settings),
            None,
            ctx_ref,
        );
        if ok != 1 {
            bail!("browser_host_create_browser 返回 {ok}（url={tab_url}）");
        }
        if let Some(c) = tab_ctx {
            TAB_CONTEXTS.with(|cell| cell.borrow_mut().push(c));
        }
        clients.push(client);
    }

    window.show();
    // 必须激活：非前台窗口的第一次点击只会激活窗口，不会投递给视图，
    // 表现为"点了没反应"（点击探针踩过）。
    window.activate();
    // 上面只让窗口成为 key window，不动 App 激活状态；命令行直接跑二进制时
    // 进程没被 LaunchServices 激活，窗口会创建成功却被前台应用压住。
    #[cfg(target_os = "macos")]
    macos_ns::activate_app();

    // 让内容区铺满整窗，第一行自己画红黄绿。
    //
    // **不要直接去掉 `Titled`**：无边框窗口默认 `canBecomeKeyWindow` 为 NO，
    // 窗口拿不到 key 状态，AppKit 把每次点击都当"首次点击"（只激活、不投递），
    // 于是所有按钮全都点不动——实测连标签、书签开关都毫无回调。
    // 正解是保留 Titled（保住 key 能力）+ FullSizeContentView（内容铺满）
    // + 标题栏透明 + 藏掉系统三键。
    #[cfg(target_os = "macos")]
    {
        let win = macos_ns::ns_window_of(parent);
        match macos_ns::set_full_size_content(win) {
            Some((old, new)) => {
                macos_ns::hide_standard_buttons(win);
                // 背景拖动先关：开着会让 AppKit 把 mouseDown 当成拖窗口消费掉。
                macos_ns::set_movable_by_background(win, false);
                CHROMELESS.set(true);
                TITLEBAR_H.with(|c| *c.borrow_mut() = 0);
                tracing::info!(
                    "顶栏铺满窗口：styleMask {old:#x} → {new:#x}，系统三键已隐藏（自绘红黄绿在标签行最左）"
                );
            }
            None => tracing::warn!("顶栏铺满失败：拿不到 NSWindow，退回系统标题栏"),
        }
    }

    let set = TabSet {
        window: window.clone(),
        _clients: clients,
        strip: None,
        root: None,
        toolbar: None,
        bookmarks: None,
        bookmarks_shown: false,
        parent,
        page_w: bounds.width,
        page_h: bounds.height,
        content_h: h,
        total: count,
        active: 0,
    };
    TABS.with(|cell| *cell.borrow_mut() = Some(set));

    // 顶栏的装配顺序是本轮最关键的一处：
    // 1. 建根面板（纵向箱式布局），它是窗口的**唯一**直接子视图；
    // 2. 三行挂进根面板，行高由各自委托的 preferred_size 决定；
    // 3. 根面板最后挂窗口——后加者在上层，否则会被页面盖住。
    //
    // 之所以不能"三行各自挂窗口"：窗口对直接子视图用 FillLayout，会把每个子视图
    // 拉伸成整个内容区（实测三块 bounds 全是 (0,0,1280,805)，三层完全重叠）。
    let mut root = match ChromeRoot::create() {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("顶栏根面板创建失败（页面仍可浏览）：{e:#}");
            // 没有顶栏也要能跑：直接返回，页面区高度仍按 CHROME_H 预留会更糟，
            // 所以这里把整个内容区让给页面。
            return Ok(());
        }
    };

    let titles: Vec<String> = (1..=count).map(|i| format!("标签 {i}")).collect();
    let mut parent_panel = root.as_parent();
    match TabStrip::create(&mut parent_panel, &titles) {
        Ok(strip) => {
            let p = strip.panel_ref();
            let mut v = View::from(&p);
            root.pin_row(&mut v);
            TABS.with(|cell| {
                if let Some(set) = cell.borrow_mut().as_mut() {
                    set.strip = Some(strip);
                    // 初始活动标签：高亮 + 可见性。CREATED 此时通常还空着，
                    // 真正的显示由每个浏览器的 on_after_created 补上。
                    if let Some(s) = set.strip.as_mut() {
                        s.set_active(0);
                    }
                    set.apply_visibility();
                }
            });
        }
        Err(e) => tracing::error!("标签条创建失败（页面仍可用）：{e:#}"),
    }

    match Toolbar::create(&mut parent_panel) {
        Ok(tb) => {
            let p = tb.panel_ref();
            let mut v = View::from(&p);
            root.pin_row(&mut v);
            TABS.with(|cell| {
                if let Some(set) = cell.borrow_mut().as_mut() {
                    set.toolbar = Some(tb);
                }
            });
        }
        Err(e) => tracing::error!("工具栏创建失败（页面仍可用）：{e:#}"),
    }

    match Bookmarks::create() {
        Ok(bm) => {
            // **不挂进根面板**：书签栏默认不显示，顶栏只有两行。
            // 用户在工具栏点 ▤ 时才由 `TabSet::toggle_bookmarks` 挂上第三行。
            TABS.with(|cell| {
                if let Some(set) = cell.borrow_mut().as_mut() {
                    set.bookmarks = Some(bm);
                }
            });
        }
        Err(e) => tracing::error!("书签栏创建失败（页面仍可用）：{e:#}"),
    }

    root.attach(&mut window.clone());
    TABS.with(|cell| {
        if let Some(set) = cell.borrow_mut().as_mut() {
            set.root = Some(root);
        }
    });
    tracing::info!(
        "顶部 UI 已挂载（根面板 + 纵向两行）：标签行 h={TAB_H}（含自绘红黄绿），\
         工具栏 h={TOOLBAR_H}，书签栏 h={BOOKMARK_H} 默认隐藏，页面区高 {}",
        h - CHROME_H
    );
    report_startup("窗口就绪（顶栏与页面区已就位）");

    // 视图树诊断放到 2s 后：此刻浏览器与标签条都挂好了，
    // 才能看出真实的层级顺序（AppKit 子视图数组后者在上层）。
    WINDOW_VIEW.with(|c| *c.borrow_mut() = Some((parent, w, h)));
    // CEF 的 bounds_in_screen 原点在主屏左上，与 CGEvent 的全局坐标一致，无需翻转。
    let sr = View::from(&window.clone()).bounds_in_screen();
    WINDOW_RECT.with(|c| {
        *c.borrow_mut() = Some((sr.x as f64, sr.y as f64, sr.width as f64, sr.height as f64))
    });
    // 量一次标题栏高度：窗口总高 − 内容视图高。
    //
    // chromeless 之后这个差值恒为 0，不能当成"没量到"——否则 TITLEBAR_H 会被
    // 旧的 h（去标题栏之前的内容高）污染成 32，后续每次缩放都会少算 32px。
    #[cfg(target_os = "macos")]
    {
        let total = sr.height as i32;
        let offset = (total - h).max(0);
        if CHROMELESS.get() {
            TITLEBAR_H.with(|c| *c.borrow_mut() = 0);
            tracing::info!("标题栏高度=0（已无系统标题栏，窗口 {total}）");
        } else {
            if offset > 0 && offset < 200 {
                TITLEBAR_H.with(|c| *c.borrow_mut() = offset);
            }
            tracing::info!("标题栏高度={}（窗口 {} − 内容 {}）", offset, total, h);
        }
    }
    tracing::info!(
        "窗口屏幕矩形：({},{},{},{})",
        sr.x,
        sr.y,
        sr.width,
        sr.height
    );
    if CHROMELESS.get() {
        // 去标题栏之后内容区变高（805 → 837 这种量级），AppKit 的重排可能比
        // 我们的日志晚一拍。投两次：300ms 抓常态，900ms 兜住慢一拍的情况。
        for delay in [300, 900] {
            let mut r = ReflowTask::new();
            post_delayed_task(ThreadId::UI, Some(&mut r), delay);
        }
        tracing::info!("chromeless：已排程两次内容区重排（300ms / 900ms）");
    }
    if std::env::var("RB_RESIZE_TEST").ok().as_deref() == Some("1") {
        let mut resize = ResizeTestTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut resize), 4000);
    }
    if std::env::var("RB_CLICK_TEST").ok().as_deref() == Some("1") {
        let mut click = ClickTestTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut click), 3500);
    }
    if std::env::var("RB_M13_TEST").ok().as_deref() == Some("1") {
        tracing::info!("M1.3 验收剧本已排程（新建 / 关闭 / 状态快照）");
        schedule_m13_test();
    }
    if std::env::var("RB_BOOKMARK_TEST").ok().as_deref() == Some("1") {
        tracing::info!("M1.10 验收剧本已排程（收藏 / 落盘 / 点书签导航）");
        schedule_bookmark_test();
    }
    if std::env::var("RB_BOOKMARK_EXPAND_TEST").ok().as_deref() == Some("1") {
        tracing::info!("M1.10 验收剧本已排程（展开书签栏 / 状态快照）");
        let mut a = BookmarkProbeExpandBarTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut a), 3000);
        let mut b = BookmarkProbeDumpTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut b), 5000);
        let mut c = BookmarkProbeDumpTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut c), 6000);
    }
    if std::env::var("RB_IMPORT_TEST").ok().as_deref() == Some("1") {
        // M2.1 验收：展开书签栏 → 探查导入按钮 → 真实点击 → 看选择框有没有弹出来。
        //
        // M2.1.1 追加：**驱动文件选择框完成一次真实选择**（`RB_IMPORT_PATH`），
        // 验证「点开面板 → 选中文件 → 真的导入」整条链路，
        // 并确认导入向导不再把进程带崩。
        tracing::info!("M2.1 验收剧本已排程（展开书签栏 / 探查导入按钮 / 点击 / 驱动选择）");
        let mut a = BookmarkProbeExpandBarTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut a), 3000);
        let mut b = ImportProbeTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut b), 5000);
        let mut c = ImportProbeActivateTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut c), 6500);
        // 点击那一拍（约 7200ms）就把驱动线程放出去——它独立于 CEF 的
        // 任务循环，不受模态会话阻塞影响。
        let mut d = ImportDriveTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut d), 7000);
        // 收尾探针排在驱动之后：面板关掉、导入跑完，这里才轮到它执行。
        let mut e = ImportProbeAfterTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut e), 16000);
        let mut f = ImportVerifyTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut f), 18000);
    }
    if std::env::var("RB_HISTORY_TEST").ok().as_deref() == Some("1") {
        // M2.2 验收：真实打开历史窗口，看列表里有没有刚访问过的页面。
        //
        // 排 6 秒是为了等 on_load_end 把访问写进历史库（页面先加载完）。
        // `RB_HISTORY_SCOPE=all` 打开"全部历史"聚合视图（验收色标用）。
        tracing::info!("M2.2 验收剧本已排程（6s 后打开历史窗口）");
        let mut t = ShowHistoryTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut t), 6000);
    }
    if std::env::var("RB_SPACE_TEST").ok().as_deref() == Some("1") {
        // M3 验收：真实打开空间窗口，列表里有几个空间、当前是谁都记在日志里。
        tracing::info!("M3 验收剧本已排程（4s 后打开空间窗口）");
        let mut t = ShowSpaceWindowTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut t), 4000);
    }
    if std::env::var("RB_EXT_TEST").ok().as_deref() == Some("1") {
        // M4.1 验收：真实打开扩展窗口，日志会记下扩展条数与每条的启停状态。
        tracing::info!("M4.1 验收剧本已排程（4s 后打开扩展窗口）");
        let mut t = ShowExtensionWindowTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut t), 4000);
        // 目录安装验收：6.5s 时走 UI「安装目录…」按钮的同一入口
        // （extension_install → 面板任务；RB_EXT_INSTALL_DIR 模拟选中结果）。
        if std::env::var("RB_EXT_INSTALL_DIR").is_ok() {
            tracing::info!("M4.1 目录安装剧本已排程（6.5s 点「安装目录…」）");
            let mut t2 = InstallExtensionPanelTask::new();
            post_delayed_task(ThreadId::UI, Some(&mut t2), 6500);
        }
    }
    if std::env::var("RB_PERM_TEST").ok().as_deref() == Some("1") {
        // M4.3 验收剧本（行 0 = 高权限扩展，由 e2e 先装好）：
        // 4s 开扩展窗口 → 5.5s 打开权限详情窗 → 8s 点"授权启用"（高权限
        // 应弹确认窗而不是直接落盘）→ 10.5s 点"确认启用"（带授权落盘）。
        tracing::info!("M4.3 验收剧本已排程");
        let mut t0 = ShowExtensionWindowTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut t0), 4000);
        let mut t1 = PermScriptDetailTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut t1), 5500);
        let mut t2 = PermScriptToggleTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut t2), 8000);
        let mut t3 = PermScriptGrantTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut t3), 10500);
    }
    if std::env::var("RB_PW_TEST").ok().as_deref() == Some("1") {
        // M5.2 捕获剧本：向登录页注入测试凭据并 requestSubmit（模拟真实键入
        // + 回车）。捕获本身由真实 ext-password 扩展完成；6s 等扩展注入。
        tracing::info!("M5.2 捕获剧本已排程（6s 后注入表单并提交）");
        let mut t = PwCaptureTestTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut t), 6000);
    }
    if std::env::var("RB_PW_FILL").ok().as_deref() == Some("1") {
        // M5.2 填充剧本：从 vault 取凭据 → fill_into 注入 → 回读字段写
        // RBEXT 探针（pw.fill=u=ok;p=ok），e2e 从 CSV 断言。
        tracing::info!("M5.2 填充剧本已排程（5s 后填充）");
        let mut t = PwFillTestTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut t), 5000);
    }
    if std::env::var("RB_PW_BUBBLE").ok().as_deref() == Some("1") {
        // M5.3 气泡保存剧本：6s 捕获触发保存气泡，9s 点「保存」落库。
        tracing::info!("M5.3 气泡保存剧本已排程（9s 点「保存」）");
        let mut t = PwBubbleAcceptTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut t), 9000);
    }
    if std::env::var("RB_PW_FILLBUBBLE").ok().as_deref() == Some("1") {
        // M5.3 填充气泡剧本：气泡由 on_load_end 自动弹出，6s 点「填充」。
        tracing::info!("M5.3 填充气泡剧本已排程（6s 点「填充」）");
        let mut t = PwBubbleFillTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut t), 6000);
    }
    if let Ok(raw) = std::env::var("RB_SPACE_SWITCH") {
        if let Some(id) = bridge::SpaceId::parse(&raw) {
            tracing::info!("M3 验收剧本已排程（6s 后切换空间 {id}）");
            let mut t = SwitchSpaceTask::new(id);
            post_delayed_task(ThreadId::UI, Some(&mut t), 6000);
        }
    }
    if let Ok(u) = std::env::var("RB_ADDR_TEST") {
        if !u.is_empty() {
            let mut a = AddrFocusTask::new();
            post_delayed_task(ThreadId::UI, Some(&mut a), 4000);
            let mut b = AddrFillTask::new();
            post_delayed_task(ThreadId::UI, Some(&mut b), 4600);
            let mut c = AddrEnterTask::new();
            post_delayed_task(ThreadId::UI, Some(&mut c), 5200);
            tracing::info!("地址栏验证已排程（4.0 聚焦 / 4.6 填词 / 5.2 回车）");
        }
    }
    if let Ok(u) = std::env::var("RB_NAV_TEST") {
        if !u.is_empty() {
            let mut t = NavTestTask::new();
            post_delayed_task(ThreadId::UI, Some(&mut t), 4000);
            tracing::info!("导航验证：4s 后打开 {u}");
        }
    }
    if std::env::var("RB_NAV_PROBE").is_ok() {
        let mut p = NavProbeTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut p), 4000);
        let mut p2 = NavProbeTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut p2), 8000);
    }
    if std::env::var("RB_CLICK_AT").is_ok() {
        // 起始时间可配：默认 5s。点独立小窗（气泡）时要晚于小窗弹出的时刻，
        // 所以开放 `RB_CLICK_AT_DELAY`（毫秒）。
        let delay: i64 = std::env::var("RB_CLICK_AT_DELAY")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(5000);
        let mut click = ClickAtTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut click), delay);
        tracing::info!("定点点击探针已排程（{delay}ms 后开始）");
    }
    // 保存密码气泡验收：直接弹一个气泡小窗。
    //
    // 为什么用开关而不是真检测：cef-rs 158 没有 `CefFrame::ExecuteJavaScript`
    // （C API 未导出），也没有 `CefDOMNode` 封装——浏览器侧看不到页面里的
    // password 输入框。真正的检测必须走 MV3 扩展（`ext-password`，属 M4/M5）。
    // M1 DoD 要验的是"气泡以独立 Views 小窗可正常呈现"，那一半在这里验。
    // 地址栏编辑态保护验收：聚焦 → 填半截 → **不回车**，等页面自己跳转，
    // 然后回读地址栏文本。页面跳转会产生一次 on_address_changed，
    // 如果没有编辑态保护，这半截字就会被冲掉。
    if std::env::var("RB_EDIT_PROTECT_TEST").ok().as_deref() == Some("1") {
        let mut a = EditProtectFocusTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut a), 3000);
        let mut chk = EditProtectFocusCheckTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut chk), 3250);
        let mut b = EditProtectFillTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut b), 3600);
        let mut r1 = EditProtectReadAfterTypeTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut r1), 4400);
        let mut c = EditProtectReadTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut c), 8000);
        tracing::info!("地址栏编辑态保护验收已排程（3.0 聚焦 / 3.25 查焦点 / 3.6 真实输入 / 4.4 回读 / 8.0 回读）");
    }
    if std::env::var("RB_SAVE_PROMPT_TEST").ok().as_deref() == Some("1") {
        let mut t = SavePromptTestTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut t), 6000);
        tracing::info!("保存密码气泡验收：6s 后弹出");
    }
    // 退出路径验收：直接调 `window_close()`，不依赖鼠标焦点。
    //
    // 为什么不能只用鼠标注入：点红键要求窗口在前台，否则第一次点击
    // 只激活窗口、事件被吞掉（实测过：日志里连"定点点击"都没有）。
    // 退出/关窗是最高危的路径，必须有一个**不依赖外部条件**的验收入口。
    if std::env::var("RB_CLOSE_TEST").ok().as_deref() == Some("1") {
        let mut c = CloseTestTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut c), 5000);
        tracing::info!("退出路径验收：5s 后触发关窗");
    }
    // 崩溃隔离验收：按标签**精确**触发渲染进程崩溃。
    //
    // 为什么用 DevTools 的 `Page.crash` 而不是网页里跳 `chrome://kill`：
    // ① 网页内容导航到 `chrome://` 会被 Chromium 拦截（实测无效）；
    // ② 浏览器发起的 `chrome://kill` 导航会把标签**换到另一个渲染进程**，
    //    那样测的是"标签换进程"，不是"同站标签会不会被一起带走"；
    // ③ `Page.crash` 由浏览器发起，标签**停留在原站点**，
    //    正好是 DoD-3 要问的那个问题。
    if std::env::var("RB_CRASH_TAG_TEST").ok().as_deref() == Some("1") {
        let mut t = CrashTagTestTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut t), 6000);
        tracing::info!("崩溃隔离验收：6s 后对指定标签触发 Page.crash");
    }
    let mut diag = DiagnoseTask::new();
    post_delayed_task(ThreadId::UI, Some(&mut diag), 2000);

    // 首个切换推迟到 on_after_created 跑齐之后（浏览器是异步创建的）。
    // 仅用于 M1 的自动化验证；正常交互由标签条点击驱动。
    let mut first = SwitchTabTask::new();
    post_delayed_task(ThreadId::UI, Some(&mut first), 1200);
    if std::env::var("RB_AUTO_SWITCH").ok().as_deref() == Some("1") {
        for i in 2..=count {
            let mut task = SwitchTabTask::new();
            post_delayed_task(ThreadId::UI, Some(&mut task), 1200 + 1500 * (i as i64 - 1));
        }
    }
    Ok(())
}

/// 启动一个 CEF 窗口并加载 `url`，阻塞到消息循环退出。
pub fn run(opts: ShellOptions) -> Result<()> {
    #[cfg(target_os = "macos")]
    load_framework()?;

    // CEF 要求宿主 App 的 NSApplication 实现 `CrAppControlProtocol`
    // （`isHandlingSendEvent` / `setHandlingSendEvent:`）。不补就在加载外站时崩：
    // `[NSApp isHandlingSendEvent]` 发到没有该方法的 NSApplication 上 →
    // `doesNotRecognizeSelector:` → ObjC 异常 → SIGTRAP。
    // 必须在 framework 装载之后装：协议对象在 framework 的 ObjC 元数据里。
    #[cfg(target_os = "macos")]
    macos_ns::install_cef_app_control_protocol();

    // 必须在创建 App / 调 initialize 之前声明 API 版本，
    // 否则 CEF 的 CToCpp 包装会以 version=-1 调用并 FATAL。
    init_api_hash()?;

    let _ = OPTIONS.set(opts);
    // 不用 `expect`：M1 DoD 明确要求 CEF 路径上不出现会 panic 的 unwrap/expect。
    // 这里用 `ok_or_else` 把"配置读不到"变成正常的错误返回。
    let opts = OPTIONS
        .get()
        .ok_or_else(|| anyhow!("OPTIONS 尚未初始化（内部错误）"))?;

    // 扩展清单必须在 CefInitialize 之前就绪：`on_before_command_line_processing`
    // 会在 initialize 内部回调，晚一步就只能走兜底通道。
    if let Err(e) = crate::extensions::init(opts.ext.as_deref()) {
        tracing::warn!("扩展清单初始化失败（管理窗口将显示空列表）：{e}");
    }

    let args = args::Args::new();

    // 子进程分流：CEF 会以 `--type=renderer|gpu|utility` 重启本程序，
    // 这类进程必须交给 execute_process 处理并立即退出。
    let child_code = execute_process(Some(args.as_main_args()), None, std::ptr::null_mut());
    if child_code >= 0 {
        std::process::exit(child_code);
    }

    let mut app = BrowserApp::new();

    let mut settings = Settings {
        no_sandbox: 0,                  // 沙箱必须开（红线 S5）
        multi_threaded_message_loop: 0, // 主线程跑消息循环，与 Views 一致
        log_severity: LogSeverity::INFO,
        ..Default::default()
    };
    if let Some(helper) = helper_path() {
        settings.browser_subprocess_path = CefString::from(helper.to_string_lossy().as_ref());
    }
    // 不设 root_cache_path 时 CEF 会用"当前目录"，多实例会命中同一个 process singleton
    // 并把浏览器进程锁死。这里绑到应用数据目录下（文档 §8 的缓存位置）。
    if let Some(paths) = app_paths() {
        let cache = paths.tmp_dir().join("cef-cache");
        let _ = std::fs::create_dir_all(&cache);
        settings.root_cache_path = CefString::from(cache.to_string_lossy().as_ref());
        tracing::info!("root_cache_path={}", cache.display());
    }
    // 裸二进制启动时 CEF 找不到 ICU/资源包（它按 .app 包结构去找），
    // 必须显式指向 framework 的 Resources；打包成 .app 后这两行可以去掉。
    if let Some(resources) = resource_dir() {
        let res = resources.to_string_lossy().into_owned();
        settings.resources_dir_path = CefString::from(res.as_str());
        settings.locales_dir_path = CefString::from(res.as_str());
    }

    let ok = initialize(
        Some(args.as_main_args()),
        Some(&settings),
        Some(&mut app),
        std::ptr::null_mut(),
    );
    if ok != 1 {
        bail!("CefInitialize 失败（返回 {ok}）。常见原因：framework 未加载、子进程路径错误、CEF 版本与 API hash 不匹配。");
    }

    tracing::info!(
        "CEF 已初始化，投递启动任务：url={} tabs={} ext={:?}",
        opts.url,
        opts.tabs,
        opts.ext
    );
    report_startup("CefInitialize 返回");

    // M6.5：更新检查在 **CefInitialize 之后**启动——它的角标任务要 post 到
    // UI 队列，CEF 没 ready 时 post 会段错误（e2e 首轮实测）。
    crate::update_check::start();

    // 必须投递到 UI 队列：initialize 返回时 CEF 的 profile/Views 初始化仍在收尾，
    // 直接调用 browser_view_create 会静默返回空。
    let mut boot = BootTask::new();
    post_task(ThreadId::UI, Some(&mut boot));

    // 扩展探针超时兜底（只对带扩展的启动有意义）
    if opts.ext.is_some() {
        let mut probe_timeout = ProbeTimeoutTask::new();
        post_delayed_task(ThreadId::UI, Some(&mut probe_timeout), 15_000);
    }

    run_message_loop();

    // 关键顺序：释放我们的 CEF 对象 **必须在** `CefShutdown()` 之前。
    //
    // CEF 的契约（cefclient 也是这个顺序）：消息循环结束 → 释放窗口引用
    // → `CefShutdown()`。反过来做就是 use-after-free——`CefShutdown` 会销毁
    // 全部 CEF 对象，我们的 wrapper（Panel / Button / Window）之后再 Release
    // 就是访问野指针。
    release_cef_objects();

    shutdown();
    Ok(())
}

/// 释放我们持有的全部 CEF 对象。**必须在 `CefShutdown()` 之前调用。**
///
/// 释放顺序（外层→内层）：
/// 1. 子浏览器：逐个 `close_browser(1)`，然后放掉我们的 `BrowserHost` 引用。
/// 2. 顶栏视图 + 顶层窗口：`TabSet::drop` 内部保证「子视图 → 窗口」。
/// 3. 杂项状态（URL 缓存、待关队列）。
///
/// 为什么第 1 步要先 close 再放引用：`close_browser` 是异步的，CEF 收到后
/// 才开始销毁浏览器。放掉引用不等于浏览器已死，但 CEF 自己持有引用，
/// shutdown 时会把它们收干净；反过来（不 close 直接丢）浏览器会带着
/// 仍在渲染的状态被窗口销毁连带撕掉，更容易炸。
fn release_cef_objects() {
    QUITTING.set(true);
    // 1) 子浏览器
    let n = CREATED.with(|c| c.borrow().len());
    CREATED.with(|c| {
        let mut list = c.borrow_mut();
        for b in list.drain(..) {
            tracing::info!("释放：关闭子浏览器 id={}", b.id);
            b.host.close_browser(1);
        }
    });
    tracing::info!("释放：已关闭 {n} 个子浏览器");

    // 2) 顶栏视图 + 顶层窗口
    let had = TABS.with(|c| c.borrow().is_some());
    TABS.with(|c| *c.borrow_mut() = None);
    tracing::info!("释放：TabSet 已释放（存在={had}）");

    // 3) 杂项
    LAST_URL.with(|m| m.borrow_mut().clear());
    PENDING_CLOSE.with(|q| q.borrow_mut().clear());
    // 气泡小窗也是顶层窗口，必须在 shutdown 之前拆掉。
    PROMPT.with(|cell| {
        if let Some(w) = cell.borrow_mut().take() {
            w.dismiss("退出前清理");
        }
    });
    // 历史/空间窗口也是顶层 CefWindow，必须在 CefShutdown 之前释放。
    HISTORY.with(|cell| *cell.borrow_mut() = None);
    SPACE_WINDOW.with(|cell| *cell.borrow_mut() = None);
    EXT_WINDOW.with(|cell| *cell.borrow_mut() = None);
    PERMISSION_WINDOW.with(|cell| *cell.borrow_mut() = None);

    // 4) 请求上下文
    //
    // 顺序有讲究：**必须晚于子浏览器关闭、早于 `CefShutdown()`**。
    // CEF 的契约是"所有 CEF 对象释放完之后才能调 `CefShutdown()`"，
    // 上下文也是 CEF 对象。之前这里用 `Box::leak` 规避（永不释放），
    // 现在改成显式持有 + 显式释放，才能真正守住契约。
    let tabs_ctx = TAB_CONTEXTS.with(|c| c.borrow_mut().len());
    TAB_CONTEXTS.with(|c| c.borrow_mut().clear());
    let had_base = BASE_CONTEXT.with(|c| c.borrow_mut().take().is_some());
    tracing::info!("释放：已释放 {tabs_ctx} 个标签上下文（基座存在={had_base}）");
}

/// 建一个空间上下文交给 CEF，窗口在它的初始化回调里创建。
///
/// D2 要求每空间一个独立上下文。CEF 的约束是：空间目录必须是
/// `root_cache_path` 的**直接子目录**，所以目录名用 `space-<SpaceId>`
/// （M2 起换成真实空间 id：目录跟着空间走，换空间才是真的换了一套
/// 缓存/身份，而不是"名字不同但内容相同"）。
fn create_space_context() -> Result<()> {
    let space = crate::spaces::current_space().unwrap_or_else(bridge::SpaceId::new);
    let ephemeral = crate::spaces::current_is_ephemeral();

    // 无痕空间：**空 cache_path = CEF 的内存缓存**（`cef_request_context.h` 原文：
    // "If empty an 'incognito mode' in-memory cache is being used"）。
    // 这是 D8 的落地方式——不是"写完再删"，而是从源头就没有磁盘缓存/Cookie 文件。
    let rc_settings = if ephemeral {
        tracing::info!("空间 {space} 是无痕空间：使用内存缓存，不创建磁盘目录");
        RequestContextSettings::default()
    } else {
        let cache = cache_root().join(format!("space-{space}"));
        std::fs::create_dir_all(&cache)
            .with_context(|| format!("创建缓存目录失败：{}", cache.display()))?;
        RequestContextSettings {
            cache_path: CefString::from(cache.to_string_lossy().as_ref()),
            ..Default::default()
        }
    };

    // 每空间一个上下文：缓存/Cookie/存储天然隔离，这是 D2 的落地方式。
    let mut handler = SpaceContextHandler::new();
    let context = request_context_create_context(Some(&rc_settings), Some(&mut handler))
        .ok_or_else(|| anyhow!("request_context_create_context 返回空"))?;

    // 上下文要活到进程退出：CEF 不替我们持有外部创建的上下文引用。
    // 存在 thread_local 里（而不是 `Box::leak`）：`release_cef_objects()`
    // 会在 `CefShutdown()` **之前**显式清空它，守住"所有 CEF 对象释放完
    // 才能 Shutdown"的契约。
    BASE_CONTEXT.with(|cell| {
        *cell.borrow_mut() = Some(context);
    });
    if !ephemeral {
        tracing::info!(
            "已创建空间上下文：{}",
            cache_root().join(format!("space-{space}")).display()
        );
    } else {
        tracing::info!("已创建无痕空间上下文（内存缓存）");
    }
    Ok(())
}

/// 校验各标签的请求上下文**互不相同**。
///
/// 这条自检只证明"context 对象互不相同"这一件事实，**不**等于"渲染进程不共用"。
///
/// 实测结论（M1.9，2026-12-13）：
/// - Chrome runtime 下，**共用同一个 context 的标签同样不会被崩溃波及**
///   （`scripts/m1-crash-isolation-check.sh` 的对照组通过）；
/// - 6 个同站标签实测起 **7 个**渲染进程，异站同样 7 个——
///   即 **CEF 每个 `CefBrowserHost` 各自一个渲染进程**，隔离的真正来源是它，
///   不是 request context。
/// - 因此"派生独立 context"的价值在于**存储/身份边界显式化**
///   （以及为将来切 Alloy runtime 做准备：Alloy 下不同 context = 不同进程），
///   **不是**当前 Chrome runtime 下的隔离手段。
///
/// 判据用**原始指针身份**（同一个 C++ 对象 → 同一个指针），等价于 CEF 的
/// `IsSame()`，但不需要 `&mut`，可以一次性扫描全表。
fn verify_tab_contexts() {
    CREATED.with(|cell| {
        let list = cell.borrow();
        let mut ptrs: Vec<usize> = list
            .iter()
            .filter_map(|b| {
                b.context
                    .as_ref()
                    .map(|c| cef::ImplRequestContext::get_raw(c) as usize)
            })
            .collect();
        let total = ptrs.len();
        ptrs.sort_unstable();
        ptrs.dedup();
        let unique = ptrs.len();
        if total == 0 {
            return;
        }
        if unique == total {
            tracing::info!("上下文自检：{total} 个标签 → {unique} 个不同 context 对象");
        } else {
            tracing::warn!(
                "上下文自检：{total} 个标签只有 {unique} 个不同 context 对象（存储/身份边界退化）"
            );
        }
    });
}

/// 从空间基座**派生**一个标签专属的请求上下文。
///
/// CEF 官方语义（`cef_request_context.h` 原文）：
/// *"Browser objects with different request contexts will never be hosted in
/// the same render process."*
///
/// **但实测（M1.9）这条在 Chrome runtime 下并不决定进程分配**：派生出来的
/// context 与直接共用基座，渲染进程数完全一样（4 vs 4）；反过来，
/// 6 个**同站**标签实测起 **7 个**渲染进程（异站同样 7 个）——
/// 真正让崩溃不波及其它标签的是 **CEF 每个 `CefBrowserHost` 各自一个
/// 渲染进程**，不是 context。
///
/// 那为什么还要派生：
/// ① 把"每个标签的存储/身份边界"显式化，不再依赖"全局唯一 context"这个隐含前提；
/// ② 共享存储（`CreateContextShared`）→ cookie / localStorage 仍跨标签互通，
///    保持 Chrome 语义（实测：标签1 种的 cookie，标签2/3 能带上）；
/// ③ 为将来切 **Alloy runtime** 做准备——Alloy 下不同 context = 不同浏览器进程，
///    那时"派生"才真的等于"进程隔离"。
///
/// 为什么用 `CreateContextShared` 而不是 `CreateContext`：
/// 后者每个标签一份独立存储（登录态无法跨标签，反而不如 Chrome）。
///
/// 代价：一个标签多一个 context 对象，内存开销很小（context 本身很轻）。
fn derive_tab_context() -> Option<RequestContext> {
    // A/B 对照开关：`RB_SHARED_CONTEXT=1` 强制所有标签共用基座上下文，
    // 用来做**对照实验**——同样的页面、同样的标签数，对比两种模式下
    // Chromium 实际起了几个渲染进程。诊断用，生产路径永远走派生。
    if std::env::var("RB_SHARED_CONTEXT").ok().as_deref() == Some("1") {
        tracing::info!("RB_SHARED_CONTEXT=1：跳过派生，所有标签共用基座上下文（对照模式）");
        return None;
    }
    // A/B 对照开关：`RB_ISOLATED_PROFILE=1` 改成**每个标签一个独立 profile**
    // （独立的 cache_path → 独立的底层 BrowserContext），用来验证
    // "同源标签能不能被拆到不同渲染进程"这个根本问题。
    if std::env::var("RB_ISOLATED_PROFILE").ok().as_deref() == Some("1") {
        let seq = TAB_CTX_SEQ.fetch_add(1, Ordering::SeqCst);
        let cache = cache_root().join(format!("tab-{seq}"));
        let _ = std::fs::create_dir_all(&cache);
        let rc_settings = RequestContextSettings {
            cache_path: CefString::from(cache.to_string_lossy().as_ref()),
            ..Default::default()
        };
        let ctx = request_context_create_context(Some(&rc_settings), None);
        tracing::info!(
            "RB_ISOLATED_PROFILE=1：标签 {} 使用独立 profile {}（创建={}）",
            seq + 1,
            cache.display(),
            ctx.is_some()
        );
        return ctx;
    }
    let ctx = BASE_CONTEXT.with(|cell| {
        let mut slot = cell.borrow_mut();
        let base = slot.as_mut()?;
        request_context_cef_create_context_shared(Some(base), None)
    })?;
    tracing::info!("已派生标签专属请求上下文");
    Some(ctx)
}

/// 窗口尺寸变化后重排标签条与所有子浏览器。
///
/// 高度以**真实内容视图**为准（`new_bounds` 含标题栏，直接减标签条高度会多出
/// 那 32px 标题栏，页面就会压到标签条上——M1 踩过的坑）。
pub fn relayout(window: &mut Window, width: i32, height: i32) {
    let parent = window.window_handle();
    // 窗口每次变动都要重记屏幕矩形：拖动/缩放之后旧值会让所有定点点击整体偏移
    // （实测：绿键缩放把窗口挪了 12px，后面三下点击全落空）。
    let sr = View::from(&window.clone()).bounds_in_screen();
    WINDOW_RECT.with(|c| {
        *c.borrow_mut() = Some((sr.x as f64, sr.y as f64, sr.width as f64, sr.height as f64))
    });
    // new_bounds 是**整窗**尺寸（含标题栏），必须扣掉标题栏才是页面可用高度。
    let titlebar = TITLEBAR_H.with(|c| *c.borrow());
    let mut h = (height - titlebar).max(1);
    // 书签栏是否展开决定了顶栏是两行还是三行。
    let shown = TABS.with(|c| c.borrow().as_ref().is_some_and(|s| s.bookmarks_shown));
    let chrome = chrome_h(shown);

    #[cfg(target_os = "macos")]
    {
        // 拿不到实测值时仍可用上面的换算；这里只在明显异常时回退。
        if h < 100 {
            if let Some(f) = macos_ns::frame(parent) {
                if f.size.height > 0.0 {
                    h = f.size.height as i32;
                }
            }
        }
        let page = macos_ns::Rect {
            origin: macos_ns::CGPoint { x: 0.0, y: 0.0 },
            size: macos_ns::CGSize {
                width: width as f64,
                height: (h - chrome) as f64,
            },
        };
        let count = CREATED.with(|c| {
            let list = c.borrow();
            for b in list.iter() {
                macos_ns::set_frame(b.ns_view, page);
                // 通知渲染层按新尺寸重绘；只改 NSView 不够。
                b.host.was_resized();
            }
            list.len()
        });
        tracing::info!("窗口缩放到 {width}x{h}：已重排 {count} 个子浏览器与标签条");
    }

    // 标签条宽度跟着窗口走；同时记下新的页面区域，
    // 供"新建标签"给新浏览器定 frame（否则新页面会停在旧尺寸）。
    TABS.with(|cell| {
        if let Some(set) = cell.borrow_mut().as_mut() {
            set.page_w = width;
            set.page_h = (h - chrome).max(1);
            set.content_h = h;
            if let Some(strip) = set.strip.as_ref() {
                strip.relayout(width);
            }
            if let Some(tb) = set.toolbar.as_ref() {
                tb.relayout();
            }
            if let Some(bm) = set.bookmarks.as_ref() {
                bm.relayout();
            }
            // 根面板本身被窗口拉伸成整窗，重排一次让三行拿到新宽度下的高度/位置。
            if let Some(r) = set.root.as_ref() {
                r.layout();
            }
        }
    });
}

/// 子浏览器创建完成时的登记（含原生视图与 frame 诊断）。
fn register_child_browser(browser: &Browser) {
    let id = browser.identifier();
    let Some(host) = browser.host() else {
        tracing::warn!("浏览器 {id} 拿不到 host，后续无法切换");
        return;
    };
    let ns_view = host.window_handle();

    // 关掉 CEF 设的自动缩放，否则窗口缩放会被"应用两次"（见 macos_ns 注释）。
    #[cfg(target_os = "macos")]
    macos_ns::set_autoresizing_none(ns_view);

    #[cfg(target_os = "macos")]
    {
        // 这一段是布局正确性的唯一证据来源：CEF 把子视图放在哪、尺寸是否等于我们给的。
        // 没有它，一旦标签条和页面重叠，只能靠肉眼猜。
        match macos_ns::frame(ns_view) {
            Some(f) => tracing::info!(
                "子浏览器 browser={id} 视图 class={} frame=({:.0},{:.0},{:.0},{:.0})",
                macos_ns::class_name(ns_view),
                f.origin.x,
                f.origin.y,
                f.size.width,
                f.size.height
            ),
            None => tracing::warn!("子浏览器 browser={id} 没有原生视图句柄"),
        }
    }

    // 从浏览器上取回它实际使用的上下文：CEF 侧浏览器自己持有一份引用，
    // 我们这边再持有一份，保证上下文活得比浏览器久（`ChildBrowser` 的字段
    // 声明顺序保证 `host` 先于 `context` 析构）。
    let context = host.request_context();
    CREATED.with(|cell| {
        cell.borrow_mut().push(ChildBrowser {
            id,
            host,
            ns_view,
            context,
        })
    });
}

/// 页面标题 → 标签索引 → 标签条 + 窗口标题。
///
/// browser id 是唯一可靠的"我是哪个标签"凭证：`on_title_change` 只给 browser，
/// 而 `CREATED` 的下标才是标签索引。两者靠 id 对齐，不靠调用顺序猜。
fn sync_title(browser_id: i32, title: &str) {
    // 页面标题常常**晚于**加载完成才到：历史记录里先落了一条空标题的访问，
    // 这里把标题补写回去（只改标题，不新增访问记录）。
    LAST_TITLE.with(|m| {
        m.borrow_mut().insert(browser_id, title.to_string());
    });
    if let Some(url) = LAST_URL.with(|m| m.borrow().get(&browser_id).cloned()) {
        crate::history::update_visit_title(&url, title);
    }
    let idx = CREATED.with(|c| c.borrow().iter().position(|x| x.id == browser_id));
    let Some(idx) = idx else {
        // 已关闭的浏览器仍可能补发一次标题，属正常，不当错误。
        tracing::debug!("浏览器 {browser_id} 已不在登记表，忽略标题 {title:?}");
        return;
    };
    TABS.with(|cell| {
        if let Some(set) = cell.borrow_mut().as_mut() {
            set.on_title(idx, title);
        }
    });
}

/// 给第 `i` 个标签生成 URL。
///
/// - 给了 `--urls` 就按顺序取（取完循环）。每个标签追加 `#tab-N` 是刻意的：
///   fragment 让多标签即使同源也各自持有一份历史记录，又不会影响页面标题。
/// - 只有一个标签、且没指定 `--urls` 时原样使用——`about:blank` 这类
///   "无宿主 URL"带 fragment 会变成 `about:blank#tab-1`，加载行为不确定。
fn tab_url_for(urls: &[String], fallback: &str, i: usize, count: usize) -> String {
    let base = match urls.get(i % urls.len().max(1)) {
        Some(u) => u.as_str(),
        None => fallback,
    };
    if count == 1 && urls.is_empty() {
        return base.to_string();
    }
    let can_fragment =
        base.starts_with("http://") || base.starts_with("https://") || base.starts_with("file://");
    if base.contains('#') || !can_fragment {
        return base.to_string();
    }
    format!("{base}#tab-{}", i + 1)
}

/// 解析并落盘扩展探针结果。
///
/// 入参形如 `v1;w.tabs.query=ok;w.storage.local=ok;...`（content script 拼的，
/// 刻意不用 JSON——主进程这边就不必引入 serde）。
fn record_probe(payload: &str) {
    // M5.2 起改为**追加**语义：不同剧本/扩展各自写各自的探针键，
    // 同键重复以 CSV 里最新的一行为准（追加行后者胜，读的时候取最后一行）。
    let mut rows: Vec<(&str, &str)> = Vec::new();
    for kv in payload.split(';') {
        let Some((k, v)) = kv.split_once('=') else {
            continue;
        };
        if k.is_empty() || k == "v1" {
            continue;
        }
        rows.push((k.trim(), v.trim()));
    }
    if rows.is_empty() {
        return;
    }

    let ok = rows
        .iter()
        .filter(|(_, v)| *v == "ok" || (!v.is_empty() && !v.starts_with("missing")))
        .count();
    tracing::info!("收到扩展探针：{} 项（可用 {ok} 项）。明细：", rows.len());
    for (k, v) in &rows {
        tracing::info!("  {k} = {v}");
    }

    let path = std::env::var("RB_PROBE_CSV")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("extension-api-coverage.csv"));
    let fresh = !path.exists();
    let mut out = String::new();
    if fresh {
        out.push_str("api,result\n");
    }
    for (k, v) in &rows {
        out.push_str(k);
        out.push(',');
        out.push_str(v);
        out.push('\n');
    }
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, out.as_bytes()))
    {
        Ok(()) => tracing::info!("探针已追加到 {}", path.display()),
        Err(e) => tracing::error!("写入 {} 失败：{e}", path.display()),
    }
}

/// 声明本程序编译时使用的 CEF API 版本。
///
/// CEF 会按这个 hash 选择 C++↔C 转换层；不调用或版本不匹配时，
/// 所有结构体回调都会以 `invalid version -1` 崩掉（P1 踩过的坑）。
fn init_api_hash() -> Result<()> {
    let hash = api_hash(sys::CEF_API_VERSION_LAST, 0);
    if hash.is_null() {
        bail!("cef_api_hash 返回空：CEF 二进制与 cef crate 版本不匹配");
    }
    tracing::info!(
        "CEF API version={} api_hash 已登记",
        sys::CEF_API_VERSION_LAST
    );
    Ok(())
}

/// macOS 必须显式装载 framework（libcef 是动态库，不在系统搜索路径里）。
#[cfg(target_os = "macos")]
fn load_framework() -> Result<()> {
    let cef_dir = sys::get_cef_dir()
        .ok_or_else(|| anyhow!("找不到 CEF 目录：构建时未写入 CEF_DIR，也没设 CEF_PATH"))?;
    let framework = cef_dir
        .join(sys::FRAMEWORK_PATH)
        .canonicalize()
        .with_context(|| format!("framework 路径无效：{}", cef_dir.display()))?;

    let path = std::ffi::CString::new(framework.to_string_lossy().as_bytes())
        .context("framework 路径含 NUL")?;
    let ok = unsafe { sys::cef_load_library(path.as_ptr().cast()) };
    if ok != 1 {
        bail!("cef_load_library 失败：{}", framework.display());
    }
    tracing::info!("已装载 framework：{}", framework.display());
    Ok(())
}

/// 子进程可执行文件：与本程序同目录的 `rust-browser-helper`。
///
/// macOS 的官方做法是打成 .app 并把 helper 放进 Frameworks（M6 处理）；
/// 现在先用同目录二进制跑通，避免把打包问题混进"能不能启动"这件事里。
#[cfg(target_os = "macos")]
fn helper_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let helper = dir.join("rust-browser-helper");
    helper.exists().then_some(helper)
}

#[cfg(not(target_os = "macos"))]
fn helper_path() -> Option<PathBuf> {
    None
}

/// CEF 资源目录（framework 内的 Resources）。
#[cfg(target_os = "macos")]
fn resource_dir() -> Option<PathBuf> {
    let cef_dir = sys::get_cef_dir()?;
    let resources = cef_dir
        .join(sys::FRAMEWORK_PATH)
        .parent()?
        .join("Resources");
    resources.is_dir().then_some(resources)
}

#[cfg(not(target_os = "macos"))]
fn resource_dir() -> Option<PathBuf> {
    None
}
