//! 组装可运行的 macOS `.app`。
//!
//! 为什么要打包：CEF 在 macOS 上**只从 .app 包结构里读 ICU 数据**
//! （`Contents/Resources/icudtl.dat`）。裸二进制启动会报
//! `Invalid file descriptor to ICU data`，与代码无关。
//!
//! M6.1 起支持 `--release`：
//! - 二进制取 `target/release/`；
//! - CEF framework 与 Resources 改为**实体拷贝**——symlink 指向
//!   `target/<profile>/build/` 包外路径，过不了 codesign 校验（M6.2 R1），
//!   dev 模式仍走 symlink 省空间；
//! - Info.plist 的 `CFBundleShortVersionString` 从 workspace
//!   `Cargo.toml` 的 `[workspace.package] version` 注入（版本单一来源）。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const APP_NAME: &str = "RustBrowser";
/// M6.2 一次性定稿（2026-12-14）：从临时域 `dev.rustbrowser.shell` 换正式域。
/// 此后不再改——LaunchServices 身份、偏好域、更新器状态都绑这个 id。
/// 偏好域的镜像常量在 `panel.rs::DEFAULT_DOMAIN`，两边必须同步。
const BUNDLE_ID: &str = "dev.rustbrowser.RustBrowser";
const FRAMEWORK: &str = "Chromium Embedded Framework.framework";
const HELPER: &str = "rust-browser-helper";
const MAIN_BIN: &str = "rust-browser";

pub fn run(args: &[String]) -> ExitCode {
    let release = args.iter().any(|a| a == "--release");
    match bundle_with(release) {
        Ok(path) => {
            println!("\n已生成：{}", path.display());
            println!(
                "启动：{}/Contents/MacOS/{} --shell about:blank",
                path.display(),
                MAIN_BIN
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("打包失败：{e}");
            ExitCode::FAILURE
        }
    }
}

/// 组装 .app。`release = true` 时二进制取 target/release、
/// framework 实体拷贝；供 `xtask release` 复用。
pub fn bundle_with(release: bool) -> Result<PathBuf, String> {
    bundle(release)
}

fn bundle(release: bool) -> Result<PathBuf, String> {
    let root = workspace_root();
    let profile = if release { "release" } else { "debug" };
    let profile_dir = root.join("target").join(profile);

    let main_src = profile_dir.join(MAIN_BIN);
    let helper_src = profile_dir.join(HELPER);
    for src in [&main_src, &helper_src] {
        if !src.exists() {
            return Err(format!(
                "缺少 {}，先跑 `cargo build -p app --bins{}`",
                src.display(),
                if release { " --release" } else { "" }
            ));
        }
    }

    let cef_dir = find_cef_dir(&root, profile).ok_or_else(|| {
        "找不到 CEF 目录：需先成功编译一次（cef-dll-sys 的 build script 会下载并解压）".to_string()
    })?;
    let framework = cef_dir.join(FRAMEWORK);
    if !framework.is_dir() {
        return Err(format!("framework 不存在：{}", framework.display()));
    }

    let version = workspace_version(&root)?;

    let app = root.join("dist").join(format!("{APP_NAME}.app"));
    let contents = app.join("Contents");
    let macos = contents.join("MacOS");
    let frameworks = contents.join("Frameworks");
    let _ = fs::remove_dir_all(&app);
    for dir in [&macos, &frameworks] {
        fs::create_dir_all(dir).map_err(|e| format!("创建 {} 失败：{e}", dir.display()))?;
    }

    // 二进制用硬链接：改动后沿同一 inode 更新，无需每次重拷 25 MB。
    // 若跨文件系统失败（硬链接不允许），退化为拷贝。
    link_or_copy(&main_src, &macos.join(MAIN_BIN))?;
    link_or_copy(&helper_src, &macos.join(HELPER))?;

    if release {
        // 发布包必须自包含：framework 与 Resources 实体拷贝进包内。
        // framework 内部自己的 symlink（Versions/Current 等）原样保留——
        // 那是标准 .framework 布局，指向包内相对路径，不影响签名。
        copy_tree(&framework, &frameworks.join(FRAMEWORK))?;
        copy_tree(&framework.join("Resources"), &contents.join("Resources"))?;
        println!("release 模式：CEF framework 已实体拷贝进包（约 250 MB，稍等）");
    } else {
        symlink(&framework, &frameworks.join(FRAMEWORK))?;
        symlink(&framework.join("Resources"), &contents.join("Resources"))?;
    }

    fs::write(contents.join("Info.plist"), info_plist(&version))
        .map_err(|e| format!("写 Info.plist 失败：{e}"))?;

    // M6.4 结论：**不打 crash_reporter.cfg**。CEF 158 macOS 的进程内 crashpad
    // 在本环境实测不可用（2026-12-13）：cfg 一旦存在，network service 与
    // GPU 进程立刻陷入崩溃重启循环（exit_code=5，每秒 ~5 个垃圾 dump），
    // 最终 "GPU process isn't usable. Goodbye." FATAL——浏览器完全瘫痪，
    // 页面无法加载。改道：崩溃捕获走**系统级 ReportCrash**（
    // ~/Library/Logs/DiagnosticReports 的 rust-browser*.ips），上报器在
    // crates/app/src/crash_report.rs。完整证据链见 M6.4 笔记。

    Ok(app)
}

fn info_plist(version: &str) -> String {
    // CFBundleExecutable 必须与 Contents/MacOS 下的文件名一致，
    // 否则 Finder 双击会说"应用已损坏"。
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>{APP_NAME}</string>
    <key>CFBundleDisplayName</key><string>Rust Browser</string>
    <key>CFBundleIdentifier</key><string>{BUNDLE_ID}</string>
    <key>CFBundleExecutable</key><string>{MAIN_BIN}</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleSignature</key><string>????</string>
    <key>CFBundleShortVersionString</key><string>{version}</string>
    <key>CFBundleVersion</key><string>{version}</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
</dict>
</plist>
"#
    )
}

/// 递归拷贝目录。目录内部的 symlink **原样重建**（保留相对指向），
/// 只把真实文件/目录实体拷贝——这是签名友好的拷贝方式。
fn copy_tree(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("创建 {} 失败：{e}", dst.display()))?;
    let entries = fs::read_dir(src).map_err(|e| format!("读 {} 失败：{e}", src.display()))?;
    for entry in entries.flatten() {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&from)
            .map_err(|e| format!("读元数据 {} 失败：{e}", from.display()))?;
        if meta.file_type().is_symlink() {
            let target =
                fs::read_link(&from).map_err(|e| format!("读链接 {} 失败：{e}", from.display()))?;
            let _ = fs::remove_file(&to);
            std::os::unix::fs::symlink(&target, &to)
                .map_err(|e| format!("重建链接 {} 失败：{e}", to.display()))?;
        } else if meta.is_dir() {
            copy_tree(&from, &to)?;
        } else {
            fs::copy(&from, &to).map_err(|e| format!("拷贝 {} 失败：{e}", from.display()))?;
        }
    }
    Ok(())
}

/// CEF 解压目录。布局随 cargo 版本而异，两种都要认：
/// - `target/<profile>/build/cef-dll-sys-<hash>/out/cef_macos_<arch>`
/// - `target/<profile>/build/cef-dll-sys/<hash>/out/cef_macos_<arch>`
fn find_cef_dir(root: &Path, profile: &str) -> Option<PathBuf> {
    let build = root.join("target").join(profile).join("build");
    let entries = fs::read_dir(&build).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("cef-dll-sys") {
            continue;
        }
        let base = entry.path();
        // 第一层：要么直接有 out/，要么下面还有一层 hash 目录。
        if let Some(found) = scan_out(&base.join("out")) {
            return Some(found);
        }
        if let Ok(inner) = fs::read_dir(&base) {
            for sub in inner.flatten() {
                if let Some(found) = scan_out(&sub.path().join("out")) {
                    return Some(found);
                }
            }
        }
    }
    None
}

/// 在 `out/` 下找带 framework 的那一层（`cef_macos_aarch64` 之类）。
fn scan_out(out: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(out).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.join(FRAMEWORK).is_dir() {
            return Some(p);
        }
    }
    None
}

/// 版本单一来源：workspace `Cargo.toml` 的 `[workspace.package] version`。
/// 主程序 `--version` 用 `env!("CARGO_PKG_VERSION")` 读的是同一个值
/// （app crate 声明了 `version.workspace = true`），两处天然一致。
pub fn workspace_version(root: &Path) -> Result<String, String> {
    let text = fs::read_to_string(root.join("Cargo.toml"))
        .map_err(|e| format!("读 workspace Cargo.toml 失败：{e}"))?;
    let mut in_ws_package = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_ws_package = trimmed == "[workspace.package]";
            continue;
        }
        if in_ws_package {
            if let Some(rest) = trimmed.strip_prefix("version") {
                let rest = rest.trim_start();
                if let Some(rest) = rest.strip_prefix('=') {
                    let v = rest.trim().trim_matches('"');
                    if !v.is_empty() {
                        return Ok(v.to_string());
                    }
                }
            }
        }
    }
    Err("workspace Cargo.toml 的 [workspace.package] 里没有 version".to_string())
}

fn link_or_copy(src: &Path, dst: &Path) -> Result<(), String> {
    let _ = fs::remove_file(dst);
    if fs::hard_link(src, dst).is_ok() {
        return Ok(());
    }
    fs::copy(src, dst).map_err(|e| format!("拷贝 {} 失败：{e}", src.display()))?;
    Ok(())
}

fn symlink(target: &Path, link: &Path) -> Result<(), String> {
    let _ = fs::remove_file(link);
    std::os::unix::fs::symlink(target, link)
        .map_err(|e| format!("建符号链接 {} 失败：{e}", link.display()))
}

pub fn workspace_root() -> PathBuf {
    // xtask 的 CARGO_MANIFEST_DIR 是 <root>/xtask
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask 必须在工作区子目录")
        .to_path_buf()
}
