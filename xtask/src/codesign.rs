//! `cargo xtask codesign`：M6.2 代码签名管线。
//!
//! **由内向外**签（顺序错误是签名失败的第一大来源）：
//! ```text
//! ① CEF framework 内 Libraries/*.dylib
//! ② Chromium Embedded Framework.framework 本体
//! ③ Contents/MacOS/rust-browser-helper（带 entitlements）
//! ④ 主程序 + 整包（带 entitlements）
//! ```
//! 每层 `--options runtime`（hardened runtime），签完立即逐层回验，
//! 最后对整包跑 `codesign --verify --deep --strict` + `spctl` 评估报告。
//!
//! 身份解析（脚本参数化，走环境变量）：
//! - `RB_CODESIGN_IDENTITY`：证书名（如 `Developer ID Application: 张三 (TEAMID)`）。
//!   **未设置时默认 ad-hoc（`-`）**——骨架阶段的正式行为，打印明确提示；
//! - `RB_CODESIGN_KEYCHAIN`：可选 keychain 路径（`--keychain`）；
//! - `--require-cert`：环境变量未设置时报「签名材料未配置」退出，
//!   不静默跳过（供证书到位后的 CI 门禁用）。
//!
//! 供 `xtask release` 复用：`sign_app()` 是公开入口。
//!
//! # entitlements（hardened runtime 下 CEF/Chromium 必需的最小集）
//!
//! 对齐 CEF 官方 cefclient 样例（sample_app.entitlements），主程序与 helper 同集：
//! - `com.apple.security.cs.allow-jit`——V8 / Blink 的 JIT 需要 MAP_JIT（render 进程跑 V8）；
//! - `com.apple.security.cs.allow-unsigned-executable-memory`——Chromium 部分代码
//!   路径依赖非 MAP_JIT 的可执行内存（W^X 例外）；
//! - `com.apple.security.cs.disable-library-validation`——CEF 要加载自带的
//!   dylib（`Libraries/` 下无 Apple 签名的 libcef_sandbox.dylib 等）。
//!
//! 真证书（Developer ID Application）到位后两份 plist 原样沿用。
//!
//! # ⚠️ 坑：entitlements 文件里不能有 XML 注释
//!
//! `codesign` 会报 `Failed to parse entitlements: AMFIUnserializeXML: syntax error`
//! ——AMFI（内核侧解析器）不认注释。所以 `xtask/entitlements/*.plist` 保持纯净，
//! 本节注释就是它们的"文档"，两边改一处要记得同步另一处。

use crate::bundle;

use std::path::Path;
use std::process::ExitCode;

const FRAMEWORK: &str = "Chromium Embedded Framework.framework";
const HELPER: &str = "rust-browser-helper";
const MAIN_BIN: &str = "rust-browser";

pub fn run(args: &[String]) -> ExitCode {
    let require_cert = args.iter().any(|a| a == "--require-cert");
    let app = bundle::workspace_root()
        .join("dist")
        .join("RustBrowser.app");
    if !app.is_dir() {
        eprintln!(
            "找不到 {}，先跑 `cargo xtask bundle --release`",
            app.display()
        );
        return ExitCode::FAILURE;
    }
    match sign_app_with(&app, require_cert) {
        Ok(identity) => {
            println!("\n签名完成（identity = {identity}）");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("签名失败：{e}");
            ExitCode::FAILURE
        }
    }
}

/// release 管线用的入口：对 `dist/RustBrowser.app` 做完整由内向外签名。
/// 身份仍按环境变量解析（未设置 → ad-hoc）。
pub fn sign_app(app: &Path) -> Result<(), String> {
    sign_app_with(app, false).map(|_| ())
}

fn sign_app_with(app: &Path, require_cert: bool) -> Result<String, String> {
    let (identity, adhoc) = resolve_identity(require_cert)?;
    let ent_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("entitlements");
    let ent_app = ent_dir.join("app.plist");
    let ent_helper = ent_dir.join("helper.plist");
    for f in [&ent_app, &ent_helper] {
        if !f.is_file() {
            return Err(format!("entitlements 不存在：{}", f.display()));
        }
    }

    // ① framework 内的 dylib（先于 framework 本体，否则整包 verify 会挂）
    let lib_dir = app
        .join("Contents/Frameworks")
        .join(FRAMEWORK)
        .join("Libraries");
    if lib_dir.is_dir() {
        let mut n = 0usize;
        for entry in std::fs::read_dir(&lib_dir)
            .map_err(|e| format!("读 {} 失败：{e}", lib_dir.display()))?
            .flatten()
        {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("dylib") {
                continue; // vk_swiftshader_icd.json 是数据文件，不签
            }
            cs(&[
                "--force",
                "--sign",
                &identity,
                "--options",
                "runtime",
                timestamp_flag(adhoc),
                p.to_str().ok_or("dylib 路径非 UTF-8")?,
            ])?;
            n += 1;
        }
        println!("✓ ① Libraries 内 {n} 个 dylib");
    }

    // ② CEF framework 本体（扁平布局：codesign 对 .framework 目录签主 dylib 并封 Resources）
    let fw = app.join("Contents/Frameworks").join(FRAMEWORK);
    cs(&[
        "--force",
        "--sign",
        &identity,
        "--options",
        "runtime",
        timestamp_flag(adhoc),
        fw.to_str().ok_or("framework 路径非 UTF-8")?,
    ])?;
    println!("✓ ② CEF framework");

    // ③ helper（CEF 子进程入口，render 跑 V8 需要 allow-jit）
    let helper = app.join("Contents/MacOS").join(HELPER);
    cs(&[
        "--force",
        "--sign",
        &identity,
        "--options",
        "runtime",
        "--entitlements",
        ent_helper.to_str().ok_or("entitlements 路径非 UTF-8")?,
        timestamp_flag(adhoc),
        helper.to_str().ok_or("helper 路径非 UTF-8")?,
    ])?;
    println!("✓ ③ helper（hardened runtime + entitlements）");

    // ④ 主程序 + 整包（entitlements 只作用于 CFBundleExecutable）
    cs(&[
        "--force",
        "--sign",
        &identity,
        "--options",
        "runtime",
        "--entitlements",
        ent_app.to_str().ok_or("entitlements 路径非 UTF-8")?,
        timestamp_flag(adhoc),
        app.to_str().ok_or("app 路径非 UTF-8")?,
    ])?;
    println!("✓ ④ 主程序 + 整包（hardened runtime + entitlements）");

    // 逐层回验
    for what in [
        fw.clone(),
        helper.clone(),
        app.join("Contents/MacOS").join(MAIN_BIN),
    ] {
        cs(&[
            "--verify",
            "--strict",
            what.to_str().ok_or("回验路径非 UTF-8")?,
        ])?;
    }
    cs(&["--verify", "--deep", "--strict", app.to_str().unwrap()])?;
    println!("✓ 逐层回验 + 整包 --deep --strict 全部通过");

    // hardened runtime 落实确认（ad-hoc 也要有 runtime 标志位）
    let dv = run_capture("codesign", &["-dv", app.to_str().unwrap()])?;
    if !dv.contains("runtime") {
        return Err("签名详情里没有 runtime 标志——hardened runtime 未生效".to_string());
    }
    println!("✓ hardened runtime 已生效");

    // spctl 评估报告（ad-hoc 必然 rejected，属预期；真证书 + 公证后才 accepted）
    let spctl = run_quiet("spctl", &["-a", "-vv", app.to_str().unwrap()]);
    if adhoc {
        println!("ℹ spctl：rejected（ad-hoc 预期，Gatekeeper 对下载包仍会拦截——解在 M6.3 公证）");
        let _ = spctl;
    } else {
        match spctl {
            Ok(out) => println!("✓ spctl：{}", out.lines().next().unwrap_or("")),
            Err(e) => {
                return Err(format!(
                    "spctl 评估未通过（真证书不该出现，先查证书/时间戳）：{e}"
                ))
            }
        }
    }

    Ok(identity)
}

/// 身份解析：环境变量 → 真证书；未设置 → ad-hoc（或按 require_cert 报错）。
fn resolve_identity(require_cert: bool) -> Result<(String, bool), String> {
    match std::env::var("RB_CODESIGN_IDENTITY") {
        Ok(name) if !name.trim().is_empty() => Ok((name.trim().to_string(), false)),
        _ => {
            if require_cert {
                return Err(
                    "签名材料未配置：RB_CODESIGN_IDENTITY 未设置（--require-cert 模式拒绝用 ad-hoc 蒙混）"
                        .to_string(),
                );
            }
            println!("ℹ RB_CODESIGN_IDENTITY 未设置，使用 ad-hoc 签名（-）");
            Ok(("-".to_string(), true))
        }
    }
}

/// 真证书必须带时间戳（公证硬要求）；ad-hoc 不能带（无 TSA 语义，会报错）。
fn timestamp_flag(adhoc: bool) -> &'static str {
    if adhoc {
        "--timestamp=none"
    } else {
        "--timestamp"
    }
}

/// 跑 codesign，失败时把 stderr 完整带回（「no identity found」之类的关键报错在里面）。
fn cs(args: &[&str]) -> Result<(), String> {
    run_capture("codesign", args).map(|_| ())
}

fn run_capture(prog: &str, args: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new(prog)
        .args(args)
        .output()
        .map_err(|e| format!("执行 {prog} 失败：{e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{prog} {} 失败（退出码 {:?}）：{}",
            args.first().unwrap_or(&""),
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    // codesign -dv / spctl -vv 这类「正常输出」走 stderr，成功路径也要并进来
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok(text.trim().to_string())
}

/// 只关心成败、不要输出。
fn run_quiet(prog: &str, args: &[&str]) -> Result<String, String> {
    run_capture(prog, args)
}
