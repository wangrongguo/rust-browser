//! 进程分发 + CEF 初始化 + 消息循环（对齐 cefsimple 的 main + run_main）。
//!
//! 多进程模型：CEF 启动子进程时带 `--type=<renderer|gpu|utility|...>`，
//! 带 `--type=` 的走 `execute_process` 后立即返回；浏览器主进程
//! `execute_process` 返回 -1，继续 `initialize` + `run_message_loop`。

use cef::*;
use std::ptr;

use crate::app::BrowserApp;

pub fn run() -> Result<(), &'static str> {
    // --version：不碰 CEF，直接返回（CI 冒烟用）
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!(
            "rust-browser-win {} (CEF 158.1.1 / Chromium 158, W0)",
            env!("CARGO_PKG_VERSION")
        );
        return Ok(());
    }

    // cef-rs 约定：任何 CEF 调用前必须登记 API 版本，
    // 否则二进制与 crate 版本不匹配时在第一个入口点崩。
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);

    let args = args::Args::new();
    let Some(cmd_line) = args.as_cmd_line() else {
        return Err("解析命令行参数失败");
    };

    let switch = CefString::from("type");
    let is_browser_process = cmd_line.has_switch(Some(&switch)) != 1;
    let child_code = execute_process(Some(args.as_main_args()), None, ptr::null_mut());
    if !is_browser_process {
        assert!(child_code >= 0, "CEF 子进程执行失败（退出码 {child_code}）");
        return Ok(());
    }
    assert_eq!(child_code, -1, "浏览器主进程 execute_process 应返回 -1");

    let mut app = BrowserApp::new();
    let settings = Settings {
        // W0 走 no-sandbox（与 crate 的 feature 配置一致）
        no_sandbox: 1,
        ..Default::default()
    };
    let ok = initialize(
        Some(args.as_main_args()),
        Some(&settings),
        Some(&mut app),
        ptr::null_mut(),
    );
    assert_eq!(ok, 1, "CefInitialize 失败");

    run_message_loop();
    shutdown();
    Ok(())
}
