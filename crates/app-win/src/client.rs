//! Client：LifeSpan（退出链路）+ Display（标题同步到窗口）。
//!
//! W0 最小集：单窗口场景用原子计数代替浏览器列表（避免跨线程存
//! `Browser` 的 Send 问题）；窗口全关 → `quit_message_loop()` →
//! `run_message_loop` 返回 → `shutdown` 正常退出。

use cef::*;
use std::sync::atomic::{AtomicUsize, Ordering};

static LIVE_BROWSERS: AtomicUsize = AtomicUsize::new(0);

wrap_client! {
    // pub(crate)：app.rs 跨模块引用 crate::client::WinClient
    pub(crate) struct WinClient {}
    impl Client {
        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(WinLifeSpanHandler::new())
        }

        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(WinDisplayHandler::new())
        }
    }
}

wrap_life_span_handler! {
    struct WinLifeSpanHandler {}
    impl LifeSpanHandler {
        fn on_after_created(&self, _browser: Option<&mut Browser>) {
            let n = LIVE_BROWSERS.fetch_add(1, Ordering::SeqCst) + 1;
            println!("[rb-win] browser #{n} created");
        }

        fn do_close(&self, _browser: Option<&mut Browser>) -> i32 {
            // 0 = 允许关闭（关闭事件交回 OS / Views）
            0
        }

        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            let n = LIVE_BROWSERS.fetch_sub(1, Ordering::SeqCst) - 1;
            println!("[rb-win] browser closed, {n} left");
            if n == 0 {
                quit_message_loop();
            }
        }
    }
}

wrap_display_handler! {
    struct WinDisplayHandler {}
    impl DisplayHandler {
        fn on_title_change(&self, browser: Option<&mut Browser>, title: Option<&CefString>) {
            let Some(b) = browser else { return };
            let Some(view) = browser_view_get_for_browser(Some(b)) else { return };
            if let Some(w) = view.window() {
                w.set_title(title);
            }
        }
    }
}
