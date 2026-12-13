//! CEF 子进程入口（renderer / gpu / utility / zygote）。
//!
//! CEF 用 `--type=xxx` 重启主程序；**任何 CEF 程序都必须先调用
//! `execute_process` 并按其返回值退出**，否则 renderer 进程会去跑主程序逻辑。

fn main() {
    // M6.4 测试钩子：RB_CRASH_SELF_ABORT=1 时，`--type=renderer` 的子进程在
    // 3 秒后自崩（abort → 系统级 ReportCrash 落 .ips）。崩溃上报 e2e 用它
    // 代替 DevTools Page.crash——那走的是 Chromium 受控终止，**不产生 .ips**
    // （M1.9 实测崩溃报告计数不变），而真 abort 才走系统报告链路。
    // 仅显式传 env 才生效，正式构建无此路径。
    if std::env::var("RB_CRASH_SELF_ABORT").ok().as_deref() == Some("1")
        && std::env::args().any(|a| a.contains("--type=renderer"))
    {
        std::thread::Builder::new()
            .name("crash-self-abort".into())
            .spawn(|| {
                std::thread::sleep(std::time::Duration::from_secs(3));
                eprintln!("[helper] RB_CRASH_SELF_ABORT：渲染进程自我崩溃（测试钩子）");
                std::process::abort();
            })
            .ok();
    }

    #[cfg(target_os = "macos")]
    load_framework();

    // 子进程同样需要先声明 API 版本（与主进程一致）
    let hash = cef::api_hash(cef::sys::CEF_API_VERSION_LAST, 0);
    if hash.is_null() {
        eprintln!("[helper] api_hash 失败");
        std::process::exit(1);
    }

    let args = cef::args::Args::new();
    let code = cef::execute_process(Some(args.as_main_args()), None, std::ptr::null_mut());

    // 非子进程场景（手工直接运行）返回负数，正常退出即可。
    std::process::exit(if code >= 0 { code } else { 0 });
}

#[cfg(target_os = "macos")]
fn load_framework() {
    use cef::sys;
    let Some(cef_dir) = sys::get_cef_dir() else {
        eprintln!("[helper] 找不到 CEF 目录");
        return;
    };
    let Ok(framework) = cef_dir.join(sys::FRAMEWORK_PATH).canonicalize() else {
        eprintln!("[helper] framework 路径无效：{}", cef_dir.display());
        return;
    };
    let Ok(path) = std::ffi::CString::new(framework.to_string_lossy().as_bytes()) else {
        return;
    };
    unsafe {
        sys::cef_load_library(path.as_ptr().cast());
    }
}
