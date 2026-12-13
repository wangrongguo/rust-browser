//! `cargo xtask release`：M6.1 发布构建管线。
//!
//! 一条命令从源码到可分发产物（未签名，签名/公证是 M6.2/M6.3）：
//! ```text
//! cargo build --release → xtask bundle --release
//!   → zip / DMG / SHA256SUMS / MANIFEST.json → 自检
//! ```
//! 产物落在 `dist/release/`：
//! - `RustBrowser-<v>-macos-arm64.zip`（ditto 打包，保留 .app 元数据）
//! - `RustBrowser-<v>-macos-arm64.dmg`（卷名 `RustBrowser <v>`，含 /Applications 软链）
//! - `SHA256SUMS`
//! - `MANIFEST.json`（version / commit / dirty / 时间戳 / 产物清单）
//!
//! 自检三条（DoD）：
//! 1. .app 内**没有指向包外**的 symlink（framework 已实体拷贝；framework
//!    内部相对 symlink 属标准布局，不算违规）；
//! 2. 主程序 `--version` 输出的版本与 workspace 版本一致；
//! 3. MANIFEST.json 的三元组与 git 实况一致。

use std::fs;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

use crate::bundle;

pub fn run(args: &[String]) -> ExitCode {
    match release(args) {
        Ok(out_dir) => {
            println!("\n产物目录：{}", out_dir.display());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("发布失败：{e}");
            ExitCode::FAILURE
        }
    }
}

fn release(_args: &[String]) -> Result<PathBuf, String> {
    let root = bundle::workspace_root();
    let version = bundle::workspace_version(&root)?;
    println!("版本 {version}（来源：workspace Cargo.toml）");

    // 1. release 构建
    cargo(&["build", "-p", "app", "--bins", "--release"])?;

    // 2. 打 .app（release 模式：framework 实体拷贝 + 版本注入）
    let app = bundle::bundle_with(true)?;

    // 2.5 整包签名（M6.2 起走正规由内向外管线，替代此前的 `--force --deep -s -`）。
    // 必要性（2026-12-14 实测）：bundle 组装会写入/修改 Info.plist 与资源，
    // 而主程序只带链接器自动签名——签名与 bundle 资源不再匹配，
    // `codesign --verify --deep --strict` 报
    //   "code has no resources but signature indicates they must be present"，
    // 后果是**直接 exec 能跑、但 Finder 双击 / open 被 LaunchServices 拒绝**
    // （进程未 spawn 即被杀，无 .ips、无输出，极难排查）。
    // `--deep` 是"重签所有嵌套代码"的粗工具，不保证由内向外顺序，
    // 正规做法是显式按 dylib → framework → helper → 整包的依赖序签
    // （见 codesign.rs，身份走 RB_CODESIGN_IDENTITY，未设置 = ad-hoc）。
    // ad-hoc 签名不解决 Gatekeeper 对下载包的拦截（macOS 26 甚至在内核层
    // 拒绝 /Applications 里的 ad-hoc app），彻底解在 M6.3 公证。
    crate::codesign::sign_app(&app)?;
    println!("✓ 整包签名（由内向外 + hardened runtime）");

    // 3. 产物目录（先清空旧的）
    let out_dir = root.join("dist").join("release");
    if out_dir.exists() {
        fs::remove_dir_all(&out_dir)
            .map_err(|e| format!("清空 {} 失败：{e}", out_dir.display()))?;
    }
    fs::create_dir_all(&out_dir).map_err(|e| format!("创建 {} 失败：{e}", out_dir.display()))?;

    let zip_name = format!("RustBrowser-{version}-macos-arm64.zip");
    let dmg_name = format!("RustBrowser-{version}-macos-arm64.dmg");
    let zip_path = out_dir.join(&zip_name);
    let dmg_path = out_dir.join(&dmg_name);

    // 4. zip：ditto 保留 .app 的 Finder/签名元数据，比 zip -r 更稳
    run_cmd(
        "ditto",
        &[
            "-c",
            "-k",
            "--sequesterRsrc",
            "--keepParent",
            app.to_str().ok_or("app 路径非 UTF-8")?,
            zip_path.to_str().ok_or("产物路径非 UTF-8")?,
        ],
        "打 zip",
    )?;
    println!("✓ {zip_name}");

    // 5. DMG：暂存目录里放「app 的拷贝 + /Applications 软链」；
    //    dist/RustBrowser.app 本体不动（后续冒烟还要用）。
    let stage = out_dir.join("dmg-stage");
    let stage_app = stage.join("RustBrowser.app");
    fs::create_dir_all(&stage_app).map_err(|e| format!("建暂存目录失败：{e}"))?;
    copy_tree(&app, &stage_app)?;
    std::os::unix::fs::symlink("/Applications", stage.join("Applications"))
        .map_err(|e| format!("建 Applications 软链失败：{e}"))?;
    run_cmd(
        "hdiutil",
        &[
            "create",
            "-volname",
            &format!("RustBrowser {version}"),
            "-srcfolder",
            stage.to_str().ok_or("暂存路径非 UTF-8")?,
            "-ov",
            "-format",
            "UDZO",
            dmg_path.to_str().ok_or("DMG 路径非 UTF-8")?,
        ],
        "做 DMG",
    )?;
    fs::remove_dir_all(&stage).map_err(|e| format!("清暂存目录失败：{e}"))?;
    println!("✓ {dmg_name}");

    // 6. SHA256SUMS
    let mut sums = String::new();
    for p in [&zip_path, &dmg_path] {
        let digest = sha256(p)?;
        sums.push_str(&format!(
            "{digest}  {}\n",
            p.file_name().unwrap().to_string_lossy()
        ));
    }
    fs::write(out_dir.join("SHA256SUMS"), &sums).map_err(|e| format!("写 SHA256SUMS 失败：{e}"))?;
    println!("✓ SHA256SUMS");

    // 7. MANIFEST.json
    // git 缺席（仓库未初始化）时降级为 null，校验相应跳过；
    // 等仓库初始化后自动恢复严格校验。
    let (commit, dirty, has_git) = match git_info() {
        Some((c, d)) => (c, d, true),
        None => ("unknown".to_string(), false, false),
    };
    let ts = run_capture("date", &["-u", "+%Y-%m-%dT%H:%M:%SZ"])?;
    // JSON 合法性：true/false 裸写，null 也裸写（unknown 不能裸写，不是合法字面量）
    let dirty_str = if !has_git {
        "null".to_string()
    } else if dirty {
        "true".to_string()
    } else {
        "false".to_string()
    };
    let manifest = format!(
        r#"{{
  "version": "{version}",
  "commit": "{commit}",
  "dirty": {dirty_str},
  "built_at": "{ts}",
  "platform": "macos-arm64",
  "artifacts": {{
    "zip": "{zip_name}",
    "dmg": "{dmg_name}"
  }}
}}
"#
    );
    fs::write(out_dir.join("MANIFEST.json"), &manifest)
        .map_err(|e| format!("写 MANIFEST.json 失败：{e}"))?;
    println!("✓ MANIFEST.json");

    // 8. 自检（DoD）
    verify(&root, &version, &commit, dirty_str, has_git)?;

    Ok(out_dir)
}

/// 递归拷贝（与 bundle 的拷贝同语义：symlink 原样重建，文件/目录实体拷贝）。
fn copy_tree(src: &std::path::Path, dst: &std::path::Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("创建 {} 失败：{e}", dst.display()))?;
    for entry in fs::read_dir(src)
        .map_err(|e| format!("读 {} 失败：{e}", src.display()))?
        .flatten()
    {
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

/// DoD 自检：
/// 1. .app 内无指向包外的 symlink；
/// 2. 主程序 --version 与 workspace 版本一致；
/// 3. MANIFEST 三元组与 git 实况一致（git 缺席时跳过 commit/dirty 两项）。
fn verify(
    root: &std::path::Path,
    version: &str,
    commit: &str,
    dirty_str: String,
    has_git: bool,
) -> Result<(), String> {
    let app = root.join("dist").join("RustBrowser.app");

    // 1. symlink 逃逸检查
    let mut escaped = Vec::new();
    scan_escaped_symlinks(&app, &app, &mut escaped)?;
    if !escaped.is_empty() {
        return Err(format!(
            "自检失败：.app 内有指向包外的 symlink（签名会挂）——\n  {}",
            escaped.join("\n  ")
        ));
    }
    println!("✓ 自检 1/4：无指向包外的 symlink");

    // 2. --version 一致
    let bin = app.join("Contents/MacOS/rust-browser");
    let out = run_capture(bin.to_str().ok_or("二进制路径非 UTF-8")?, &["--version"])
        .map_err(|e| format!("跑 --version 失败：{e}"))?;
    let bin_version = out
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| format!("--version 输出无法解析：{out}"))?
        .to_string();
    if bin_version != version {
        return Err(format!(
            "自检失败：主程序版本 {bin_version} ≠ workspace 版本 {version}"
        ));
    }
    println!("✓ 自检 2/4：主程序 --version = {bin_version}");

    // 3. MANIFEST 与 git 实况一致
    let text = fs::read_to_string(root.join("dist/release/MANIFEST.json"))
        .map_err(|e| format!("读 MANIFEST.json 失败：{e}"))?;
    for (needle, what) in [
        (format!("\"version\": \"{version}\""), "version"),
        (format!("\"commit\": \"{commit}\""), "commit"),
        (format!("\"dirty\": {dirty_str}"), "dirty"),
    ] {
        if !text.contains(&needle) {
            return Err(format!("自检失败：MANIFEST.json 的 {what} 与 git 实况不符"));
        }
    }
    if !has_git {
        println!("  (git 仓库未初始化，commit/dirty 按 unknown 记录)");
    }
    println!("✓ 自检 3/4：MANIFEST 三元组与 git 实况一致");

    // 4. 签名深度校验（防"双击打不开"回归，见步骤 2.5 注释）
    run_cmd(
        "codesign",
        &[
            "--verify",
            "--deep",
            "--strict",
            app.to_str().ok_or("app 路径非 UTF-8")?,
        ],
        "签名深度校验",
    )?;
    println!("✓ 自检 4/4：codesign --verify --deep --strict 通过");

    Ok(())
}

/// 收集 `base` 树内、解析后落在 `base` 之外的 symlink。
/// framework 内部的相对 symlink（Versions/Current → A 等）都在包内，不违规。
fn scan_escaped_symlinks(
    base: &std::path::Path,
    dir: &std::path::Path,
    out: &mut Vec<String>,
) -> Result<(), String> {
    for entry in fs::read_dir(dir)
        .map_err(|e| format!("读 {} 失败：{e}", dir.display()))?
        .flatten()
    {
        let p = entry.path();
        let meta =
            fs::symlink_metadata(&p).map_err(|e| format!("读元数据 {} 失败：{e}", p.display()))?;
        if meta.file_type().is_symlink() {
            let target =
                fs::read_link(&p).map_err(|e| format!("读链接 {} 失败：{e}", p.display()))?;
            let resolved = if target.is_absolute() {
                target.clone()
            } else {
                p.parent().ok_or("symlink 无父目录")?.join(&target)
            };
            // 目标都真实存在，canonicalize 可用；不存在时按字面路径判（保守）
            let canon = resolved.canonicalize().unwrap_or(resolved.clone());
            let base_canon = base.canonicalize().unwrap_or_else(|_| base.to_path_buf());
            if !canon.starts_with(&base_canon) {
                out.push(format!(
                    "{} → {}",
                    p.strip_prefix(base).unwrap_or(&p).display(),
                    target.display()
                ));
            }
        } else if meta.is_dir() {
            scan_escaped_symlinks(base, &p, out)?;
        }
    }
    Ok(())
}

fn sha256(path: &std::path::Path) -> Result<String, String> {
    run_capture(
        "shasum",
        &["-a", "256", path.to_str().ok_or("路径非 UTF-8")?],
    )
    .map(|out| {
        out.split_whitespace()
            .next()
            .unwrap_or_default()
            .to_string()
    })
}

fn git(args: &[&str]) -> Result<String, String> {
    run_capture("git", args).map(|s| s.trim().to_string())
}

/// 取 (commit, dirty)；git 不可用 / 不是仓库时返回 None（降级记 unknown）。
fn git_info() -> Option<(String, bool)> {
    let commit = git(&["rev-parse", "HEAD"]).ok()?;
    let dirty = !git(&["status", "--porcelain"])
        .unwrap_or_default()
        .trim()
        .is_empty();
    Some((commit, dirty))
}

fn cargo(args: &[&str]) -> Result<(), String> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let rendered = format!("cargo {}", args.join(" "));
    println!("\n$ {rendered}");
    let status = Command::new(&cargo)
        .args(args)
        .status()
        .map_err(|e| format!("cargo 启动失败：{e}"))?;
    if !status.success() {
        return Err(format!("失败：{rendered}（退出码 {:?}）", status.code()));
    }
    Ok(())
}

fn run_cmd(prog: &str, args: &[&str], what: &str) -> Result<(), String> {
    let status = Command::new(prog)
        .args(args)
        .status()
        .map_err(|e| format!("{what}（{prog}）启动失败：{e}"))?;
    if !status.success() {
        return Err(format!("{what}（{prog}）失败：退出码 {:?}", status.code()));
    }
    Ok(())
}

fn run_capture(prog: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(prog)
        .args(args)
        .output()
        .map_err(|e| format!("执行 {prog} 失败：{e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{prog} 失败：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}
