//! 应用数据目录。
//!
//! 抽出来是因为现在有**两个**模块要用它：`cef_shell`（CEF 缓存根）与
//! `bookmarks`（全局书签库）。两处都必须认 `RB_DATA`——验收脚本靠它把
//! 真实用户数据隔离开。

use std::path::PathBuf;

/// 应用数据目录。`RB_DATA` 可指向临时目录，便于验证脚本不污染真实用户数据。
pub(crate) fn app_paths() -> Option<platform::AppPaths> {
    let paths = match std::env::var("RB_DATA") {
        Ok(root) => platform::AppPaths::at(root),
        Err(_) => platform::AppPaths::discover("RustBrowser").ok()?,
    };
    let _ = paths.ensure_dirs();
    Some(paths)
}

/// 缓存根目录（`root_cache_path`）。
///
/// CEF（Chrome 运行时）对上下文缓存路径有硬约束，见
/// `chrome_browser_context.cc` 的 `InitializeAsync`：
/// - `cache_path == root_cache_path` → 用默认磁盘 profile
/// - `cache_path.DirName() == root_cache_path` → 建/载入一个独立磁盘 profile ✅
/// - 其他 → `LOG(ERROR) "Cannot create profile at path"`，退化成 OffTheRecord，
///   随后创建浏览器会失败。
///
/// 结论（对 D2 影响很大）：**空间 profile 必须是 `root_cache_path` 的直接子目录**，
/// 不能再套一层 `profiles/`。布局固定为 `<root_cache_path>/space-<N>`。
pub(crate) fn cache_root() -> PathBuf {
    app_paths()
        .map(|p| p.tmp_dir().join("cef-cache"))
        .unwrap_or_else(|| std::env::temp_dir().join("rust-browser-cache"))
}

/// 拿到"这个数据目录只能有一个实例"的排他锁。
///
/// **为什么需要**：CEF（Chrome 运行时）**不像 Chrome 那样自带 singleton 锁**，
/// 两个实例共用同一个 profile 目录会互相踩缓存、书签与 CEF 的 singleton 文件；
/// 更要命的是**后启动的窗口会盖在前一个上面**——验收脚本里"点了没反应"，
/// 有一半是被**残留实例**偷走了点击（实测踩过：点击落点全对、页面链接点得开，
/// 顶栏 ☆ 就是不动，而此时另有一个旧实例还活着）。
///
/// **为什么用文件锁而不是 pid 文件**：pid 会被系统复用；`flock` 随进程退出
/// 自动释放，不会留下"以为还锁着"的假象。锁文件放在数据目录里，
/// 所以 `RB_DATA` 不同的两个实例互不干扰（验收脚本正是靠这一点并行的）。
///
/// **为什么自己写 `flock` 而不用 `File::try_lock()`**：后者是 Rust 1.89 才稳定的，
/// 而本 workspace 的 MSRV 是 1.80（clippy 的 `incompatible_msrv` 会拦）。
/// `flock` 的语义与 `File::try_lock` 完全一致（`LOCK_EX | LOCK_NB`），
/// 直接声明 FFI 比为此抬高 MSRV 划算——也和本仓库"能用 FFI 就不引依赖"的风格一致。
///
/// 返回 `Err` 表示**已经有实例在用这个数据目录**。
pub(crate) fn acquire_instance_lock() -> Result<std::fs::File, String> {
    let Some(paths) = app_paths() else {
        return Err("拿不到应用数据目录，无法加实例锁".to_string());
    };
    let path = paths.root().join("instance.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("打不开实例锁 {}：{e}", path.display()))?;
    match try_lock_exclusive(&file) {
        Ok(()) => Ok(file),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Err(format!(
            "数据目录 {} 已经被另一个实例占用了",
            paths.root().display()
        )),
        Err(e) => Err(format!("获取实例锁失败：{e}")),
    }
}

/// 实例锁的全局存放：M6.5 更新安装要在 spawn 新进程**之前**主动释放
/// （新进程要拿同一把锁，旧进程若还攥着就是"新实例拿锁失败退出"的竞态）。
static INSTANCE_LOCK: std::sync::Mutex<Option<std::fs::File>> = std::sync::Mutex::new(None);

/// 把 main.rs 拿到的锁存进全局（此后 `release_instance_lock` 可主动释放）。
pub(crate) fn store_instance_lock(file: std::fs::File) {
    *INSTANCE_LOCK.lock().unwrap() = Some(file);
}

/// 主动释放实例锁（更新安装的替换-重启链路专用；其余场景锁随进程退出释放）。
pub(crate) fn release_instance_lock() {
    *INSTANCE_LOCK.lock().unwrap() = None;
}

/// 排他锁 + 不阻塞：抢不到立刻返回 `WouldBlock`。
#[cfg(unix)]
fn try_lock_exclusive(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    extern "C" {
        fn flock(fd: std::os::raw::c_int, operation: std::os::raw::c_int) -> std::os::raw::c_int;
    }
    const LOCK_EX: std::os::raw::c_int = 2;
    const LOCK_NB: std::os::raw::c_int = 4;
    let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// 非 unix 平台没有 `flock`：退化成"只建锁文件、不互斥"（会打警告）。
#[cfg(not(unix))]
fn try_lock_exclusive(_file: &std::fs::File) -> std::io::Result<()> {
    tracing::warn!("当前平台没有 flock，单实例锁退化为空操作");
    Ok(())
}
