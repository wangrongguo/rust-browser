//! W0：Windows 最小壳入口（CI 线上构建，产物 `rust-browser-win.exe`）。
//!
//! 平台说明：
//! - **仅 Windows 有实现**；macOS 上编译本 crate 得到占位 main（保证
//!   `cargo xtask ci` 在开发机照常跑通），正式 macOS 版在 `crates/app`；
//! - W0 走 **no-sandbox**（见 Cargo.toml 注释）；
//! - 保留控制台子系统（不加 `windows_subsystem = "windows"`）：
//!   CI 冒烟能直接读 `--version` 与运行日志；
//! - 对应里程碑与验收：W0 = CI Windows 构建通 + CEF 窗口加载网页
//!   （docs/Windows-移植方案.md §里程碑）。

#[cfg(target_os = "windows")]
mod app;
#[cfg(target_os = "windows")]
mod client;
#[cfg(target_os = "windows")]
mod win;

#[cfg(target_os = "windows")]
fn main() -> Result<(), &'static str> {
    win::run()
}

#[cfg(not(target_os = "windows"))]
fn main() {
    println!(
        "rust-browser-win 仅支持 Windows 构建（当前宿主非 Windows；正式 macOS 版在 crates/app）"
    );
}
