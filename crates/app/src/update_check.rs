//! M6.5 更新检查器（检查先行；安装 = 全量 zip 替换，差分等签名后再做）。
//!
//! 职责与边界（`docs/M6-发布工程方案.md` §M6.5）：
//! - **检查自动、安装手动**：启动后台 GET `RB_UPDATE_MANIFEST_URL` 指向的
//!   manifest.json（version/url/sha256/notes），远端版本更新 → toolbar 角标
//!   「⬆ v<新版>」高亮 + 状态文件落盘；**不自动下载、不静默装**。
//! - **安装**：用户点击角标（e2e 用 `RB_UPDATE_AUTO_APPLY=1` 模拟点击）→
//!   下载 zip → SHA-256 校验（manifest 不带 sha256 就拒绝装，红线）→
//!   暂存 → 备份旧 .app（`.rb-bak`）→ 替换 → spawn 新进程 → 受控 exit(0)。
//! - **重启实例**带 `RB_UPDATE_RELUNCHED=1`：只记日志 + 落状态，**跳过检查**
//!   （zip 里是新版本，但不检查不应用，防"检查→安装→重启"死循环）。
//!
//! 实现风格沿 `crash_report`：零新依赖——sha2 算哈希、手写最小 HTTP/1.1
//! GET（复用 crash_report 的 URL 解析）、解压调系统 `ditto`（打包侧 xtask
//! 已在用）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::appdata::app_paths;

/// 上游 manifest.json 的形状（M6.5 方案定义的四个字段）。
#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    pub version: String,
    pub url: String,
    /// 缺省 = 拒绝安装（哈希兜底是 zip 通道的安全底线）。
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub notes: String,
}

/// 检查端点地址（`badge_clicked` → 安装时要用，存全局）。
static UPDATE_URL: OnceLock<String> = OnceLock::new();
/// 检查发现的待装清单（角标点击时消费）。
static UPDATE_PENDING: Mutex<Option<Manifest>> = Mutex::new(None);
/// 角标要显示的新版本号（检查线程写入，UI task 消费）。
static BADGE_VERSION: Mutex<Option<String>> = Mutex::new(None);
/// 应用流程进行中（防重复触发）。
static APPLYING: AtomicBool = AtomicBool::new(false);

/// 启动入口：`main.rs` 的 `--shell` 分支调用（与 crash_report 并列）。
pub fn start() {
    // 重启实例：只记日志/落状态，跳过检查（防安装死循环）。
    if std::env::var("RB_UPDATE_RELUNCHED").ok().as_deref() == Some("1") {
        write_state("relaunched", "");
        tracing::info!(
            "更新重启完成：当前版本 {}，本次跳过更新检查",
            env!("CARGO_PKG_VERSION")
        );
        return;
    }
    let Ok(url) = std::env::var("RB_UPDATE_MANIFEST_URL") else {
        return; // 未配置检查端点 = 功能关闭，安静返回
    };
    if url.is_empty() {
        return;
    }
    let _ = UPDATE_URL.set(url.clone());
    let spawned = std::thread::Builder::new()
        .name("update-check".into())
        .spawn(move || check_once(&url));
    if spawned.is_err() {
        tracing::warn!("更新检查线程启动失败");
    }
}

/// 一次检查：GET manifest → 版本比较 → 角标任务（+ 可选自动应用）。
fn check_once(url: &str) {
    let manifest = match fetch_manifest(url) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!("更新检查失败：{e}");
            return;
        }
    };
    let local = env!("CARGO_PKG_VERSION");
    if !is_newer(&manifest.version, local) {
        write_state("up_to_date", &manifest.version);
        tracing::info!(
            "更新检查：已是最新（远端 {} = 本地 {local}）",
            manifest.version
        );
        return;
    }
    tracing::info!(
        "更新检查：发现新版本 {}（当前 {local}）{}",
        manifest.version,
        if manifest.notes.is_empty() {
            String::new()
        } else {
            format!("—— {}", manifest.notes)
        }
    );
    write_state("available", &manifest.version);
    *UPDATE_PENDING.lock().unwrap() = Some(manifest.clone());
    *BADGE_VERSION.lock().unwrap() = Some(manifest.version.clone());

    // 角标点亮必须在 UI 线程（CEF Views 只允许 UI 线程操作）。
    // task 类型在 cef_shell（要访问 TABS 里的 toolbar），这里只发请求。
    crate::cef_shell::post_update_badge();

    // e2e 剧本：模拟用户点击（真实语义是"用户点了角标才装"）。
    if std::env::var("RB_UPDATE_AUTO_APPLY").ok().as_deref() == Some("1") {
        crate::cef_shell::post_update_apply();
    }
}

/// 角标点击入口（Toolbar 委托 / e2e 的 ApplyTask 都走这里）。
pub fn badge_clicked() {
    let Some(manifest) = UPDATE_PENDING.lock().unwrap().clone() else {
        tracing::info!("更新角标点击：当前无可安装更新");
        return;
    };
    if APPLYING.swap(true, Ordering::SeqCst) {
        tracing::warn!("更新安装已在进行，忽略重复点击");
        return;
    }
    tracing::info!(
        "更新角标点击：开始安装 v{}（下载 → SHA-256 校验 → 替换 → 重启）",
        manifest.version
    );
    let spawned = std::thread::Builder::new()
        .name("update-apply".into())
        .spawn(move || {
            let result = apply_now(&manifest);
            // 无论成败都重置：失败后允许用户再点一次重试。
            APPLYING.store(false, Ordering::SeqCst);
            if let Err(e) = result {
                tracing::error!("更新安装失败：{e}");
                write_state("apply_failed", "");
            }
        });
    if spawned.is_err() {
        tracing::error!("更新安装线程启动失败");
        APPLYING.store(false, Ordering::SeqCst);
    }
}

/// UI task 取角标版本号（取走即清）。
pub fn take_badge_version() -> Option<String> {
    BADGE_VERSION.lock().unwrap().take()
}

/// 安装主体（后台线程）：下载 → 校验 → 暂存 → 备份替换 → 重启。
fn apply_now(manifest: &Manifest) -> Result<(), String> {
    // 1. 下载更新包
    let zip = http_get(&manifest.url)?;

    // 2. SHA-256 校验：manifest 不带哈希直接拒绝（安全底线）。
    if manifest.sha256.trim().is_empty() {
        return Err("manifest 未提供 sha256，拒绝安装".to_string());
    }
    let mut hasher = Sha256::new();
    hasher.update(&zip);
    let got = hex(&hasher.finalize());
    let want = manifest.sha256.trim().to_lowercase();
    if got != want {
        return Err(format!("SHA-256 不匹配：期望 {want}，实际 {got}"));
    }
    tracing::info!("更新包校验通过（{got}，{} 字节）", zip.len());
    write_state("staged", &manifest.version);

    // 3. 暂存 + 解压（unpack 放 .app 同目录保证 rename 同卷）
    let root = app_paths()
        .map(|p| p.root().to_path_buf())
        .ok_or_else(|| "拿不到应用数据目录".to_string())?;
    let upd_dir = root.join("updates");
    std::fs::create_dir_all(&upd_dir).map_err(|e| format!("建 updates 目录失败：{e}"))?;
    let staged = upd_dir.join("staged.zip");
    std::fs::write(&staged, &zip).map_err(|e| format!("写暂存包失败：{e}"))?;

    let exe = std::env::current_exe().map_err(|e| format!("拿不到当前可执行文件：{e}"))?;
    let app_root = find_app_root(&exe)?;
    let app_parent = app_root
        .parent()
        .ok_or_else(|| ".app 没有父目录".to_string())?
        .to_path_buf();
    let unpack = app_parent.join(".rb-update-unpack");
    let _ = std::fs::remove_dir_all(&unpack);
    run_ditto(&staged, &unpack)?;

    // 4. 解压产物里应恰好有一个 .app
    let new_app = find_unpacked_app(&unpack)?;

    // 5. 备份旧版 → 替换（实例锁的释放挪到 main() 的重启点：
    //    中途失败时本进程还能继续活着用）。
    crate::appdata::release_instance_lock();
    let bak = app_parent.join(format!(
        "{}.rb-bak",
        app_root.file_name().unwrap_or_default().to_string_lossy()
    ));
    let _ = std::fs::remove_dir_all(&bak);
    std::fs::rename(&app_root, &bak).map_err(|e| format!("备份旧 .app 失败：{e}"))?;
    std::fs::rename(&new_app, &app_root).map_err(|e| format!("替换 .app 失败：{e}"))?;
    let _ = std::fs::remove_dir_all(&unpack);
    let _ = std::fs::remove_file(&staged);
    write_state("applied", &manifest.version);

    // 6. 重启的"准备"到此为止——**不能在这里 spawn + exit**：直接 exit 跳过
    //    CEF teardown，helper 子进程残留持有 user-data-dir 的 ProcessSingleton
    //    锁，新进程 CefInitialize 会被 Chromium 拒绝（"Opening in existing
    //    browser session."，e2e 实测踩过）。正确姿势：置重启标记 → 投递退出
    //    任务走正规 shutdown → main() 在 run() 返回（CEF 完全关闭）后重启。
    RELAUNCH_PENDING.store(true, Ordering::SeqCst);
    tracing::info!(
        "更新应用完成：已替换 .app，走正规退出后重启（旧版备份 {}）",
        bak.display()
    );
    crate::cef_shell::post_update_quit();
    Ok(())
}

/// 更新替换已完成、等 CEF 正规退出后由 main() 重启。
static RELAUNCH_PENDING: AtomicBool = AtomicBool::new(false);

/// main() 在 `cef_shell::run` 返回后检查（取走即清）。
pub fn take_relaunch_pending() -> bool {
    RELAUNCH_PENDING.swap(false, Ordering::SeqCst)
}

/// 重启：同参数 + relaunch 标记（stdout/stderr 继承，e2e 日志连读）。
/// 在 CEF 完全 shutdown、实例锁释放之后调用。
pub fn spawn_relaunch() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("拿不到当前可执行文件：{e}"))?;
    let mut cmd = std::process::Command::new(exe);
    cmd.env("RB_UPDATE_RELUNCHED", "1");
    cmd.args(std::env::args().skip(1));
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("重启失败：{e}"))
}

/// 从可执行文件路径定位 .app 根（`…/X.app/Contents/MacOS/<exe>`）。
fn find_app_root(exe: &Path) -> Result<PathBuf, String> {
    let mut cur = exe;
    let mut seen_macos = false;
    for a in exe.ancestors().skip(1) {
        if a.file_name().is_some_and(|n| n == "MacOS") {
            seen_macos = true;
        } else if seen_macos && a.extension().is_some_and(|e| e == "app") {
            return Ok(a.to_path_buf());
        }
        cur = a;
    }
    let _ = cur;
    Err(format!("路径不在 .app 里：{}", exe.display()))
}

/// 解压目录下找唯一的 .app（`ditto -x -k` 顶层还原打包时的 .app 目录名）。
fn find_unpacked_app(unpack: &Path) -> Result<PathBuf, String> {
    let mut found = Vec::new();
    let entries = std::fs::read_dir(unpack).map_err(|e| format!("读解压目录失败：{e}"))?;
    for e in entries.flatten() {
        if e.path().extension().is_some_and(|x| x == "app") {
            found.push(e.path());
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err("更新包解压后没有 .app".to_string()),
        _ => Err("更新包解压后有多个 .app，拒绝安装".to_string()),
    }
}

fn run_ditto(zip: &Path, dest: &Path) -> Result<(), String> {
    let out = std::process::Command::new("/usr/bin/ditto")
        .arg("-x")
        .arg("-k")
        .arg(zip)
        .arg(dest)
        .output()
        .map_err(|e| format!("ditto 启动失败：{e}"))?;
    if !out.status.success() {
        return Err(format!(
            "ditto 解压失败：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

/// GET manifest.json 并解析。
fn fetch_manifest(url: &str) -> Result<Manifest, String> {
    let body = http_get(url)?;
    serde_json::from_slice(&body).map_err(|e| format!("manifest 解析失败：{e}"))
}

/// 手写最小 HTTP/1.1 GET（仅 http://，读至连接关闭）。
fn http_get(url: &str) -> Result<Vec<u8>, String> {
    let (host, port, uri) = crate::crash_report::parse_url(url)?;
    let req = format!(
        "GET {uri} HTTP/1.1\r\n\
         Host: {host}:{port}\r\n\
         Connection: close\r\n\
         \r\n"
    );
    let mut stream = std::net::TcpStream::connect((host.as_str(), port))
        .map_err(|e| format!("连不上 {host}:{port}：{e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(120)))
        .map_err(|e| format!("设超时失败：{e}"))?;
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("发送失败：{e}"))?;
    let mut resp = Vec::new();
    stream
        .take(1024 * 1024 * 1024)
        .read_to_end(&mut resp)
        .map_err(|e| format!("读响应失败：{e}"))?;
    // 拆状态行/头部与正文（\r\n\r分隔）。
    let split = find_header_end(&resp).ok_or_else(|| "响应缺头分隔符".to_string())?;
    let head = String::from_utf8_lossy(&resp[..split.0]);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("状态行无法解析：{}", head.lines().next().unwrap_or("")))?;
    if status != 200 {
        return Err(format!("HTTP {status}（{url}）"));
    }
    Ok(resp[split.1..].to_vec())
}

/// 找 `\r\n\r\n`（返回 (头结束含最后 \n, 正文开始)）。
fn find_header_end(resp: &[u8]) -> Option<(usize, usize)> {
    resp.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| (i + 4, i + 4))
}

/// 语义化三段版本比较：`a` 比 `b` 新返回 true；非数字段按 0。
fn is_newer(remote: &str, local: &str) -> bool {
    let r = ver_parts(remote);
    let l = ver_parts(local);
    let n = r.len().max(l.len());
    for i in 0..n {
        let a = r.get(i).copied().unwrap_or(0);
        let b = l.get(i).copied().unwrap_or(0);
        if a != b {
            return a > b;
        }
    }
    false
}

fn ver_parts(v: &str) -> Vec<u64> {
    v.split('.')
        .map(|s| s.trim().parse().unwrap_or(0))
        .collect()
}

/// 更新状态文件 `<数据目录>/updates/state.json`（e2e 断言用）。
fn write_state(phase: &str, remote: &str) {
    let Some(paths) = app_paths() else {
        return;
    };
    let dir = paths.root().join("updates");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let doc = serde_json::json!({
        "phase": phase,
        "remote": remote,
        "local": env!("CARGO_PKG_VERSION"),
        "time": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    });
    let _ = std::fs::write(
        dir.join("state.json"),
        serde_json::to_string_pretty(&doc).unwrap_or_default(),
    );
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

use std::io::{Read, Write};

// M6.5 单测：版本比较是纯函数，语义要在明面上钉死。
#[cfg(test)]
mod tests {
    use super::is_newer;

    #[test]
    fn 同版本不算新() {
        assert!(!is_newer("0.2.1", "0.2.1"));
    }

    #[test]
    fn 逐段比较() {
        assert!(is_newer("0.3.0", "0.2.9"));
        assert!(is_newer("1.0.0", "0.99.99"));
        assert!(!is_newer("0.2.1", "0.2.2"));
    }

    #[test]
    fn 段数不齐补零() {
        assert!(is_newer("0.3", "0.2.9"));
        assert!(!is_newer("0.2", "0.2.0"));
    }
}
