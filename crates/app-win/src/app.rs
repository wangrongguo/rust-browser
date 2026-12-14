//! 浏览器主进程侧：App + 开窗流程 + 窗口/视图 delegate。
//!
//! 架构对齐 cefsimple（方案 B：纯 CEF Views 顶层窗）——W0 用它验证
//! 「Windows CI 构建 + CEF 窗口加载网页」；W1 若转 Win32 主窗
//! （方案 A），delegate 里的几何约定可平移。

use cef::*;
use std::cell::RefCell;

// ---------------------------------------------------------------------------
// App：命令行开关 + BrowserProcessHandler
// ---------------------------------------------------------------------------

wrap_app! {
    // pub(crate)：win.rs 跨模块 `use crate::app::BrowserApp` 需要可见性
    // （mac 侧 BrowserApp 与调用点同模块所以没这个问题）
    pub(crate) struct BrowserApp {}
    impl App {
        fn on_before_command_line_processing(
            &self,
            process_type: Option<&CefString>,
            command_line: Option<&mut CommandLine>,
        ) {
            // 只在浏览器主进程加开关；子进程不该重复加（crates/app 同约定）
            if process_type.is_some() {
                return;
            }
            let Some(cmd) = command_line else { return };
            // Chrome 运行时（158 上 Chrome style 的前提开关，mac 侧同款）
            cmd.append_switch(Some(&CefString::from("enable-chrome-runtime")));
        }

        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(BootHandler::new())
        }
    }
}

wrap_browser_process_handler! {
    struct BootHandler {}
    impl BrowserProcessHandler {
        fn on_context_initialized(&self) {
            // ⚠ 本版本实测（crates/app 踩过的坑）：on_context_initialized 是在
            // CefInitialize **内部**触发的，此刻 profile / Views 还没就位，
            // 直接 browser_view_create 会**静默返回空**——必须 post_task 稍后建窗。
            let mut task = BootTask::new();
            post_task(ThreadId::UI, Some(&mut task));
        }
    }
}

wrap_task! {
    struct BootTask {}
    impl Task {
        fn execute(&self) {
            debug_assert_ne!(currently_on(ThreadId::UI), 0);
            create_main_window();
        }
    }
}

/// 主窗口尺寸（逻辑像素）。
const WIN_W: i32 = 1120;
const WIN_H: i32 = 760;

fn create_main_window() {
    // URL：`--url=https://...` 或默认 example.com（W0 冒烟能断言加载完成即可）
    let url = std::env::args()
        .skip(1)
        .find(|a| a.starts_with("--url="))
        .map(|a| a.trim_start_matches("--url=").to_string())
        .unwrap_or_else(|| "https://example.com/".to_string());
    println!("[rb-win] loading {url}");

    let url = CefString::from(url.as_str());
    let settings = BrowserSettings::default();
    let mut client = crate::client::WinClient::new();
    let mut view_delegate = MainBrowserViewDelegate::new();
    let browser_view = browser_view_create(
        Some(&mut client),
        Some(&url),
        Some(&settings),
        None,
        None,
        Some(&mut view_delegate),
    );
    let Some(browser_view) = browser_view else {
        eprintln!("FATAL: browser_view_create 返回空（Views / Chrome 运行时未就绪？）");
        quit_message_loop();
        return;
    };

    let mut window_delegate = MainWindowDelegate::new(RefCell::new(Some(browser_view)));
    window_create_top_level(Some(&mut window_delegate));
}

// ---------------------------------------------------------------------------
// 主窗口 delegate
// ---------------------------------------------------------------------------

wrap_window_delegate! {
    struct MainWindowDelegate {
        browser_view: RefCell<Option<BrowserView>>,
    }
    impl ViewDelegate {
        fn preferred_size(&self, _view: Option<&mut View>) -> Size {
            Size { width: WIN_W, height: WIN_H }
        }
    }
    impl PanelDelegate {}
    impl WindowDelegate {
        fn initial_bounds(&self, _window: Option<&mut Window>) -> Rect {
            Rect { x: 0, y: 0, width: WIN_W, height: WIN_H }
        }

        fn initial_show_state(&self, _window: Option<&mut Window>) -> ShowState {
            ShowState::NORMAL
        }

        fn window_runtime_style(&self) -> RuntimeStyle {
            RuntimeStyle::DEFAULT
        }

        fn on_window_created(&self, window: Option<&mut Window>) {
            // 窗口一就位：挂浏览器视图 → 居中 → 显示
            //
            // ⚠ 借用守卫必须先绑定到变量：写成
            // `let Some(bv) = self.browser_view.borrow().as_ref() else ...`
            // 的话，`borrow()` 产生的临时 Ref 在该 let 语句结束就被销毁，
            // bv 指向已释放的临时值 → E0716（CI 上踩过的坑）。
            let Some(w) = window else { return };
            let bv_guard = self.browser_view.borrow();
            let Some(bv) = bv_guard.as_ref() else { return };
            let mut view = View::from(bv);
            w.add_child_view(Some(&mut view));
            w.center_window(None);
            w.show();
        }

        fn on_window_destroyed(&self, _window: Option<&mut Window>) {
            *self.browser_view.borrow_mut() = None;
        }

        fn can_close(&self, _window: Option<&mut Window>) -> i32 {
            // 交给浏览器决定（还有下载/popup 未收尾时会拦）
            let bv = self.browser_view.borrow();
            let Some(bv) = bv.as_ref() else { return 1 };
            let Some(browser) = bv.browser() else { return 1 };
            let Some(host) = browser.host() else { return 1 };
            host.try_close_browser()
        }
    }
}

// ---------------------------------------------------------------------------
// 浏览器视图 delegate：popup（含 DevTools 窗）自开顶层窗
// ---------------------------------------------------------------------------

wrap_browser_view_delegate! {
    struct MainBrowserViewDelegate {}
    impl ViewDelegate {}
    impl BrowserViewDelegate {
        fn on_popup_browser_view_created(
            &self,
            _browser_view: Option<&mut BrowserView>,
            popup_browser_view: Option<&mut BrowserView>,
            _is_devtools: i32,
        ) -> i32 {
            let mut delegate = MainWindowDelegate::new(RefCell::new(popup_browser_view.cloned()));
            window_create_top_level(Some(&mut delegate));
            1 // 已创建窗口
        }

        fn browser_runtime_style(&self) -> RuntimeStyle {
            RuntimeStyle::DEFAULT
        }
    }
}
