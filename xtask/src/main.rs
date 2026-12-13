//! 构建任务入口：`cargo xtask <cmd>`。
//!
//! 存在的意义：把"CI 到底跑什么"写进仓库，而不是散落在各人的终端历史里。
//! 目前只有 `ci` / `build` / `selftest` / `ext` / `info`，打包签名在 M6 补齐。

use std::process::{Command, ExitCode};

mod bundle;
mod codesign;
mod panel;
mod release;

fn main() -> ExitCode {
    ensure_tools_on_path();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("ci") => run_all(vec![
            vec!["fmt", "--all", "--check"],
            vec![
                "clippy",
                "--workspace",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ],
            vec!["test", "--workspace"],
        ]),
        Some("build") => run_all(vec![vec!["build", "-p", "app", "--bins"]]),
        Some("bundle") => bundle::run(&args[1..]),
        Some("release") => release::run(&args[1..]),
        Some("codesign") => codesign::run(&args[1..]),
        Some("panel-remember") => panel::run(&args),
        Some("selftest") => run_all(vec![vec!["run", "-q", "-p", "app", "--", "--selftest"]]),
        Some("ext") => {
            println!("扩展目前是免构建的原生 JS（ext-password/manifest.json）。");
            println!("若后续引入 TS，此命令将改为调用 esbuild，产物输出到 ext-password/dist。");
            ExitCode::SUCCESS
        }
        Some("info") => {
            println!("工作区      rust-browser");
            println!("CEF 目标    158.1.1 (Chromium 158)");
            println!("UI 形态     A1（M1）→ A2（M2），见 ADR-004");
            println!("平台        macOS 先行（arm64）");
            println!("工具链      {}", env!("CARGO_PKG_RUST_VERSION"));
            ExitCode::SUCCESS
        }
        _ => {
            println!(
                "用法：cargo xtask <命令>\n\n\
                   ci          fmt --check + clippy -D warnings + 全量测试\n\
                   build      构建 rust-browser 主程序与 helper\n\
                   bundle     组装 dist/RustBrowser.app（macOS 下必须走这个才能启动）\n\
                   bundle --release   同上，取 target/release + framework 实体拷贝\n\
                   release    M6.1 发布管线：release 构建 → bundle → 签名 → zip/DMG/SHA256SUMS/MANIFEST → 自检\n\
                   codesign   M6.2 由内向外签名（dylib→framework→helper→整包，hardened runtime + entitlements）\n\
                              身份走 RB_CODESIGN_IDENTITY（未设置 = ad-hoc）；--require-cert 拒绝 ad-hoc\n\
                   panel-remember <目录>   预置文件选择框的记忆位置（验收脚本用）\n\
                   selftest   跑领域自检（无 CEF）\n\
                   ext        扩展构建（当前为免构建 JS）\n\
                   info       打印当前基线"
            );
            ExitCode::SUCCESS
        }
    }
}

/// M6.1：把仓库自带的 cmake/ninja（`.tools/bin`）补上 PATH。
///
/// `.cargo/config.toml` 只固化了 `CMAKE` 变量；但 cmake 二进制找 ninja 靠
/// **PATH**（`CMAKE_MAKE_PROGRAM is not set` 的报错就是这么来的）。此前每次
/// 构建都要手动 `export PATH=$PWD/.tools/bin:$PATH`，发布管线要求
/// 「干净目录一条命令」，所以在 xtask 入口统一补（已存在则不重复加）。
fn ensure_tools_on_path() {
    let tools = bundle::workspace_root().join(".tools").join("bin");
    if !tools.is_dir() {
        return;
    }
    let path = std::env::var("PATH").unwrap_or_default();
    if !path.split(':').any(|p| std::path::Path::new(p) == tools) {
        std::env::set_var("PATH", format!("{}:{}", tools.display(), path));
    }
}

fn run_all(cmds: Vec<Vec<&str>>) -> ExitCode {
    for argv in cmds {
        let rendered = format!("cargo {}", argv.join(" "));
        println!("\n$ {rendered}");
        let status = match Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
            .args(&argv)
            .status()
        {
            Ok(s) => s,
            Err(e) => {
                eprintln!("无法执行 {rendered}：{e}");
                return ExitCode::FAILURE;
            }
        };
        if !status.success() {
            eprintln!("\n失败：{rendered}");
            return ExitCode::from(status.code().unwrap_or(1) as u8);
        }
    }
    println!("\n全部通过");
    ExitCode::SUCCESS
}
