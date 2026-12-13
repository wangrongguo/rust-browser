//! M6.4 崩溃上报器（.ips 方案）。
//!
//! **为什么不是 CEF crashpad**：crash_reporter.cfg 一旦放进 .app，CEF 158
//! macOS 的进程内 crashpad 在本环境实测把 network/GPU 子进程打成崩溃重启
//! 循环直至 FATAL，浏览器瘫痪（证据链见 M6.4 笔记）——落盘侧改道
//! **系统级 ReportCrash**（`~/Library/Logs/DiagnosticReports/rust-browser*.ips`，
//! M1.9 以来一直在用这套做崩溃计数）。
//!
//! 职责：把系统落盘的 `.ips` 崩溃报告上传到自建上报端；成功后在
//! `<数据目录>/crashes/uploaded/` 留归档副本与已传清单（uploaded.log）；
//! 失败静默——下次启动重试。
//!
//! **opt-in**：`RB_CRASH_UPLOAD=1` 才启用（隐私红线：不问用户不发一个字节）；
//! 上报端地址 `RB_CRASH_URL`（如 `http://127.0.0.1:8779/upload`）。
//!
//! 实现风格：零新依赖——SHA-256 走 workspace 已有的 `sha2`，HTTP POST 用
//! `std::net::TcpStream` 手写最小 HTTP/1.1（本仓库"能用 FFI/std 就不引依赖"）。

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

const KEEP_UPLOADED_DAYS: u64 = 30;

/// 启动时的上传入口：opt-in 检查 + 后台线程（不阻塞 CEF 启动）。
pub fn spawn_startup_upload() {
    if std::env::var("RB_CRASH_UPLOAD").ok().as_deref() != Some("1") {
        return; // 默认不上传（opt-in）
    }
    let Some(url) = std::env::var("RB_CRASH_URL").ok() else {
        tracing::info!("RB_CRASH_UPLOAD=1 但未设 RB_CRASH_URL，跳过崩溃上传");
        return;
    };
    std::thread::Builder::new()
        .name("crash-upload".into())
        .spawn(move || match upload_all(&url) {
            Ok((n, total)) if n == total => {
                tracing::info!("崩溃上报完成：{n}/{total} 已上传归档");
            }
            Ok((n, total)) => {
                tracing::warn!("崩溃上报部分完成：{n}/{total}，余下下次启动重试");
            }
            Err(e) => {
                // 静默降级：上报是尽力而为，绝不能影响浏览器本身
                tracing::warn!("崩溃上报失败（留待下次启动重试）：{e}");
            }
        })
        .ok(); // 线程建不出来也无所谓，下次启动再传
}

/// 归档目录：`<数据目录>/crashes/uploaded/`。
fn archive_dir() -> Option<PathBuf> {
    crate::appdata::app_paths().map(|p| p.root().join("crashes").join("uploaded"))
}

/// 系统崩溃报告目录（+ `Retired/` 子目录——ReportCrash 会把旧报告挪进去）。
fn diagnostic_reports_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let base = home.join("Library").join("Logs").join("DiagnosticReports");
        dirs.push(base.clone());
        dirs.push(base.join("Retired"));
    }
    dirs
}

/// 返回 (成功数, 总数)。
fn upload_all(url: &str) -> Result<(usize, usize), String> {
    let archive = archive_dir().ok_or("拿不到应用数据目录")?;
    let already = read_uploaded_hashes(&archive);
    let mut reports = Vec::new();
    collect_reports(&already, &mut reports);
    let total = reports.len();
    let mut ok = 0usize;
    for path in reports {
        match upload_one(url, &path, &archive) {
            Ok(()) => ok += 1,
            Err(e) => tracing::warn!("上传 {} 失败：{e}", path.display()),
        }
    }
    prune_uploaded(&archive);
    Ok((ok, total))
}

/// 已上传清单：`uploaded/uploaded.log`，每行一个报告 SHA-256。
/// 归档的是**副本**——DiagnosticReports 是系统的目录，不删原文件。
fn read_uploaded_hashes(archive: &Path) -> std::collections::HashSet<String> {
    fs::read_to_string(archive.join("uploaded.log"))
        .map(|s| {
            s.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// 收集本应用的 `.ips` 崩溃报告（文件名 rust-browser*.ips）。
fn collect_reports(already: &std::collections::HashSet<String>, out: &mut Vec<PathBuf>) {
    for dir in diagnostic_reports_dirs() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("rust-browser") || !name.ends_with(".ips") {
                continue;
            }
            let hash = hash_of(&p);
            if !hash.is_empty() && !already.contains(&hash) {
                out.push(p);
            }
        }
    }
}

fn hash_of(path: &Path) -> String {
    match fs::read(path) {
        Ok(body) => {
            let mut hasher = Sha256::new();
            hasher.update(&body);
            hex(&hasher.finalize())
        }
        Err(_) => String::new(),
    }
}

fn upload_one(url: &str, path: &Path, archive: &Path) -> Result<(), String> {
    let body = fs::read(path).map_err(|e| format!("读报告失败：{e}"))?;
    if body.is_empty() {
        return Err("报告为空".into());
    }
    let mut hasher = Sha256::new();
    hasher.update(&body);
    let hash = hex(&hasher.finalize());
    let version = env!("CARGO_PKG_VERSION");

    let status = http_post(url, &body, version, &hash)?;
    if status != 200 {
        return Err(format!("上报端返回 {status}"));
    }

    // 归档副本 + uploaded.log 追加 hash（系统目录原文件不动）。
    fs::create_dir_all(archive).map_err(|e| format!("建归档目录失败：{e}"))?;
    let dst = archive.join(format!("{hash}.ips"));
    if !dst.exists() {
        fs::write(&dst, &body).map_err(|e| format!("归档写 {} 失败：{e}", dst.display()))?;
    }
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(archive.join("uploaded.log"))
        .map_err(|e| format!("打开已传清单失败：{e}"))?;
    writeln!(log, "{hash}").map_err(|e| format!("写已传清单失败：{e}"))?;
    tracing::info!("崩溃报告已上传并归档：{}（{hash}）", path.display());
    Ok(())
}

/// 最小 HTTP/1.1 POST（仅 http://）。返回响应状态码。
fn http_post(url: &str, body: &[u8], version: &str, hash: &str) -> Result<u16, String> {
    let (host, port, uri) = parse_url(url)?;
    let req = format!(
        "POST {uri} HTTP/1.1\r\n\
         Host: {host}:{port}\r\n\
         Content-Type: application/octet-stream\r\n\
         Content-Length: {}\r\n\
         X-RB-Version: {version}\r\n\
         X-RB-Dump-Hash: {hash}\r\n\
         Connection: close\r\n\
         \r\n",
        body.len()
    );
    let mut stream =
        TcpStream::connect((host.as_str(), port)).map_err(|e| format!("连不上上报端：{e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| format!("设超时失败：{e}"))?;
    stream
        .write_all(req.as_bytes())
        .and_then(|_| stream.write_all(body))
        .map_err(|e| format!("发送失败：{e}"))?;

    let mut resp = Vec::new();
    stream.take(4096).read_to_end(&mut resp).unwrap_or_default();
    let head = String::from_utf8_lossy(&resp);
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("响应无法解析：{}", head.lines().next().unwrap_or("")))?;
    Ok(status)
}

/// 只解析 `http://host[:port][/path]`（上报端是自建的，https 等签名后再说）。
/// M6.5 的更新检查器（`update_check::http_get`）也用它。
pub(crate) fn parse_url(url: &str) -> Result<(String, u16, String), String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("仅支持 http:// 上报端：{url}"))?;
    let (authority, uri) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (
            h.to_string(),
            p.parse::<u16>().map_err(|e| format!("端口非法：{e}"))?,
        ),
        None => (authority.to_string(), 80),
    };
    Ok((host, port, uri.to_string()))
}

/// 归档目录保留 30 天，超期删除副本。
fn prune_uploaded(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let cutoff = std::time::SystemTime::now() - Duration::from_secs(KEEP_UPLOADED_DAYS * 86400);
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().is_some_and(|e| e == "ips") {
            if let Ok(meta) = fs::symlink_metadata(&p) {
                if let Ok(modified) = meta.modified() {
                    if modified < cutoff {
                        let _ = fs::remove_file(&p);
                    }
                }
            }
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
