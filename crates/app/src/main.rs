//! 应用入口：进程模式分发 + 装配（开发文档 §3 规则 R-E：只有本 crate 能初始化 CEF）。
//!
//! P0 阶段只做两件事：打印启动基线、跑一遍不依赖 CEF 的自检。
//! P1 会把 `--shell` 分支换成真正的 `CefInitialize` + BrowserView。

use anyhow::Result;
use shell::{Milestone, ShellConfig};

mod appdata;
mod bookmarks;
mod cef_shell;
mod chrome_ui;
mod crash_report;
mod extensions;
mod history;
mod macos_ns;
mod passwords;
mod selftest;
mod spaces;
mod tab_strip;
mod update_check;

const APP_NAME: &str = "RustBrowser";
const TARGET_CEF: &str = "158.1.1 (Chromium 158)";

fn main() -> Result<()> {
    // 冷启动计时起点：必须在任何初始化之前打点（M1 DoD：冷启动 < 2 s）。
    cef_shell::mark_start();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("--help");

    match cmd {
        "--version" | "-V" => {
            println!(
                "rust-browser {} (CEF 目标 {})",
                env!("CARGO_PKG_VERSION"),
                TARGET_CEF
            );
            Ok(())
        }
        "--paths" => show_paths(),
        "--selftest" => selftest::run(),
        "--shell" => {
            // 单实例：同一个数据目录只允许一个进程在跑。
            //
            // 锁必须在**建 CEF 之前**拿到——两个实例共用一个 CEF profile 会互相踩，
            // 而且后启动的窗口会盖在前一个上面，验收脚本里"点击没反应"就是这么来的。
            // 存进全局：M6.5 更新安装要在重启前主动释放（见 appdata::release_instance_lock）。
            let lock = appdata::acquire_instance_lock().map_err(|e| anyhow::anyhow!("{e}"))?;
            appdata::store_instance_lock(lock);
            // M6.4：崩溃 dump 上传（opt-in，后台线程，不阻塞启动）
            crash_report::spawn_startup_upload();
            // M6.5 的 update_check::start() 在 cef_shell::run 里 CefInitialize 之后调用
            // （检查线程的角标任务要 post UI 队列，CEF 没 ready 时 post 会段错误）。
            // 用法：--shell [url] [--tabs N] [--ext PATH]
            parse_shell_args(&args[1..]).and_then(cef_shell::run)?;
            // M6.5：更新替换完成 → run() 返回意味着 CEF 已正规 shutdown，
            // 此刻重启才不会撞 ProcessSingleton 锁（e2e 实测踩过）。
            if update_check::take_relaunch_pending() {
                appdata::release_instance_lock();
                update_check::spawn_relaunch().map_err(|e| anyhow::anyhow!("更新重启失败：{e}"))?;
                std::process::exit(0);
            }
            Ok(())
        }
        "--help" | "-h" => {
            print_help();
            Ok(())
        }
        other => {
            eprintln!("未知参数：{other}\n");
            print_help();
            std::process::exit(2);
        }
    }
}

/// 解析 `--shell` 之后的参数。
///
/// M0 需要能开 N 个标签（V1）和挂载扩展（V2），所以这里先支持两个开关；
/// M1 起改由 `clap` 接管（届时参数会多到手工解析不划算）。
fn parse_shell_args(args: &[String]) -> Result<cef_shell::ShellOptions> {
    let mut url = String::from("about:blank");
    let mut urls: Vec<String> = Vec::new();
    let mut tabs = 1usize;
    let mut ext = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--tabs" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| anyhow::anyhow!("--tabs 需要一个数字"))?;
                tabs = v
                    .parse()
                    .map_err(|_| anyhow::anyhow!("--tabs 不是合法数字：{v}"))?;
                i += 2;
            }
            "--urls" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| anyhow::anyhow!("--urls 需要逗号分隔的 URL 列表"))?;
                urls = v
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect();
                i += 2;
            }
            "--ext" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| anyhow::anyhow!("--ext 需要一个目录路径"))?;
                ext = Some(std::path::PathBuf::from(v));
                i += 2;
            }
            other if other.starts_with("--") => {
                return Err(anyhow::anyhow!("--shell 不认识参数：{other}"));
            }
            other => {
                url = other.to_string();
                i += 1;
            }
        }
    }

    Ok(cef_shell::ShellOptions {
        url,
        urls,
        tabs,
        ext,
    })
}

fn print_help() {
    let cfg = ShellConfig::for_milestone(Milestone::M1);
    println!(
        "rust-browser {}（M1 外壳：一窗多标签 + 标题同步 + 关/开标签）\n\
         \n\
         用法：rust-browser <命令>\n\
         \n\
           --version     打印版本与 CEF 目标版本\n\
           --paths       打印应用数据目录布局（不创建）\n\
           --selftest    跑无 CEF 依赖的领域自检\n\
           --shell [url] [--tabs N] [--urls a,b,c] [--ext PATH]\n\
                         启动 CEF 窗口；--tabs 开 N 个标签（V1），\n\
                         --urls 给每个标签指定不同页面，\n\
                         --ext 挂载解包扩展（V2）\n\
           --help        本帮助\n\
         \n\
         当前 UI 形态：{}（{}）\n\
         {}",
        env!("CARGO_PKG_VERSION"),
        cfg.ui_mode.adr(),
        cfg.ui_mode.describe(),
        if cfg!(target_os = "macos") {
            "目标平台：macOS（M0 只做 macOS，Windows/Linux 后续补）"
        } else {
            "目标平台：非 macOS —— M0 阶段功能未接入"
        }
    );
}

fn show_paths() -> Result<()> {
    // 路径解析规则必须和运行时一致（`appdata::app_paths`），
    // 否则 `RB_DATA` 指向临时目录时，这里打印的还是真实用户目录。
    let paths = match std::env::var("RB_DATA") {
        Ok(root) => platform::AppPaths::at(root),
        Err(_) => platform::AppPaths::discover(APP_NAME)?,
    };
    println!("应用数据根目录：{}", paths.root().display());
    println!("  spaces.json         {}", paths.spaces_index().display());
    println!(
        "  bookmarks.json      {}（全局唯一，ADR-001）",
        paths.bookmarks_file().display()
    );
    println!("  vault.db            {}", paths.vault_db().display());
    println!(
        "  space_ext_state.db  {}",
        paths.space_ext_state_db().display()
    );
    println!("  extensions/         {}", paths.extensions_dir().display());
    println!(
        "  extensions.json     {}",
        paths.extensions_index().display()
    );
    println!("  tmp/                {}", paths.tmp_dir().display());
    println!("\n（P0 不创建目录；首次真正启动时由 --init 创建）");
    Ok(())
}
