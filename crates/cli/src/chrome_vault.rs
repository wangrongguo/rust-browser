//! Chrome `Login Data` 导入的读取端：只负责 SQLite 与钥匙串 I/O，
//! 加解密全部在 `core_vault::chrome` 里（红线：密码逻辑不散落在 I/O 层）。
//!
//! 用法：
//! ```text
//! rbcli chrome-vault scan   <Login Data>           只报方案分布，不读钥匙串、不解密
//! rbcli chrome-vault list   <Login Data>           列出 origin/用户名，不碰密码
//! rbcli chrome-vault reveal <Login Data> <origin>  解一条（会弹钥匙串授权）
//! ```

use anyhow::{bail, Context, Result};
use core_vault::chrome::{self, ChromeKey, ChromeScheme};
use platform::{MacKeychain, SecretStore};

/// macOS 上「Chrome Safe Storage」钥匙串项的定位参数。
const SAFE_STORAGE_SERVICE: &str = "Chrome Safe Storage";
const SAFE_STORAGE_ACCOUNT: &str = "Chrome";

/// 一条待导入记录的概要（不含密码）。
struct Row {
    origin: String,
    username: String,
    blob: Vec<u8>,
}

/// 以只读 + immutable 打开：不复制文件、不写临时明文、不受 Chrome 写入锁影响。
fn open_ro(path: &str) -> Result<rusqlite::Connection> {
    let uri = format!("file:{path}?mode=ro&immutable=1");
    let con = rusqlite::Connection::open_with_flags(
        &uri,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(|| {
        format!("打不开 {path}\n提示：Chrome 正在运行时该文件可能被独占，先退出 Chrome 再试")
    })?;
    Ok(con)
}

fn read_rows(path: &str) -> Result<Vec<Row>> {
    let con = open_ro(path)?;
    let mut stmt = con
        .prepare(
            "SELECT origin_url, username_value, password_value FROM logins ORDER BY origin_url",
        )
        .context("该文件不是 Chrome 的 Login Data（缺 logins 表）")?;
    let rows = stmt
        .query_map([], |r| {
            let origin: String = r.get(0)?;
            let username: String = r.get(1)?;
            let blob: Option<Vec<u8>> = r.get(2)?;
            Ok(Row {
                origin,
                username,
                blob: blob.unwrap_or_default(),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// 只读扫描：报告加密方案分布。**不读钥匙串**，所以不会弹窗。
pub fn scan(path: &str) -> Result<()> {
    let rows = read_rows(path)?;
    let mut v10 = 0usize;
    let mut v20 = 0usize;
    let mut empty = 0usize;
    let mut unknown = 0usize;

    for r in &rows {
        match chrome::scheme_of(&r.blob) {
            Some(ChromeScheme::V10) => v10 += 1,
            Some(ChromeScheme::V20) => v20 += 1,
            None if r.blob.is_empty() => empty += 1,
            None => unknown += 1,
        }
    }

    println!("文件：{path}");
    println!("记录总数：{}", rows.len());
    println!("  v10（可解）：{v10}");
    println!("  v20（App-Bound Encryption，不可解）：{v20}");
    println!("  无密码（空）：{empty}");
    println!("  未知前缀：{unknown}");
    if v20 > 0 {
        println!("\n⚠️  存在 v20 记录，这部分无法通过 AES 直解，需要 Chrome 自身导出通道。");
    }
    if unknown > 0 {
        println!("\n⚠️  存在未知前缀，Chrome 可能已更换方案，需重新采样分析。");
    }
    Ok(())
}

/// 列元数据：绝不触碰密码字段。
pub fn list(path: &str) -> Result<()> {
    let rows = read_rows(path)?;
    println!(
        "{} 条记录（密码未解密；用 reveal 单独取一条）\n",
        rows.len()
    );
    for r in &rows {
        let scheme = match chrome::scheme_of(&r.blob) {
            Some(ChromeScheme::V10) => "v10",
            Some(ChromeScheme::V20) => "v20",
            None if r.blob.is_empty() => "-",
            None => "?",
        };
        println!(
            "  [{scheme}] {:<44} {}",
            r.origin,
            if r.username.is_empty() {
                "(无用户名)"
            } else {
                &r.username
            }
        );
    }
    Ok(())
}

/// 校验一条能否正确解密，**只报告结构特征，不输出明文**。
///
/// 存在的理由：验收需要"解出来是对的"这个结论，但把明文打进终端/日志
/// 本身就违反红线。这里用可观测特征（长度、字符类别、是否可打印）
/// 代替明文——错误密钥几乎必然产出不可打印字节或错乱长度。
pub fn verify(path: &str, origin: &str) -> Result<()> {
    let rows = read_rows(path)?;
    let hit: Vec<&Row> = rows.iter().filter(|r| r.origin == origin).collect();
    if hit.len() != 1 {
        bail!(
            "origin {origin} 匹配到 {} 条，verify 要求唯一匹配",
            hit.len()
        );
    }
    let row = hit[0];

    let pw = MacKeychain
        .get(SAFE_STORAGE_SERVICE, SAFE_STORAGE_ACCOUNT)
        .context("读取钥匙串失败")?;
    let key = ChromeKey::from_safe_storage_password(pw.as_str());
    let secret = chrome::decrypt_password(&row.blob, &key)?;

    let s = secret.expose();
    let chars: Vec<char> = s.chars().collect();
    let printable = chars.iter().all(|c| !c.is_control());
    let has_upper = chars.iter().any(|c| c.is_ascii_uppercase());
    let has_lower = chars.iter().any(|c| c.is_ascii_lowercase());
    let has_digit = chars.iter().any(|c| c.is_ascii_digit());
    let has_symbol = chars
        .iter()
        .any(|c| !c.is_alphanumeric() && !c.is_whitespace());

    println!("origin   ：{}", row.origin);
    println!("username ：{}", row.username);
    println!(
        "密文长度 ：{} 字节（{} 前缀 + {} 密文）",
        row.blob.len(),
        3,
        row.blob.len() - 3
    );
    println!("明文长度 ：{} 字符", chars.len());
    println!(
        "可打印性 ：{}",
        if printable {
            "全部可打印（不像乱码）"
        } else {
            "含控制字符 → 密钥不对或方案已变"
        }
    );
    println!(
        "字符类别 ：大写 {}／小写 {}／数字 {}／符号 {}",
        yes_no(has_upper),
        yes_no(has_lower),
        yes_no(has_digit),
        yes_no(has_symbol)
    );
    // 明文绝不打印；如需人工确认，请在浏览器里用该密码登录验证。
    println!(
        "\n结论：{}",
        if printable && !chars.is_empty() {
            "解密成功，明文结构与真实口令一致"
        } else {
            "解密结果异常，需重新采样密钥来源"
        }
    );
    Ok(())
}

fn yes_no(b: bool) -> &'static str {
    if b {
        "有"
    } else {
        "无"
    }
}

/// 解一条。红线：不做批量导出，必须显式指定 origin。
pub fn reveal(path: &str, origin: &str) -> Result<()> {
    let rows = read_rows(path)?;
    let hit: Vec<&Row> = rows.iter().filter(|r| r.origin == origin).collect();
    if hit.is_empty() {
        // 给出近似候选，避免用户反复猜 URL 形态
        let near: Vec<&str> = rows
            .iter()
            .filter(|r| r.origin.contains(origin) || origin.contains(&r.origin))
            .map(|r| r.origin.as_str())
            .take(5)
            .collect();
        if near.is_empty() {
            bail!("没有 origin 为 {origin} 的记录（先跑 list 看全部 origin）");
        }
        bail!("没有精确匹配。相近的候选：\n  {}", near.join("\n  "));
    }
    if hit.len() > 1 {
        bail!(
            "origin {origin} 有 {} 条记录，无法判定取哪一条（按用户名区分：{}）",
            hit.len(),
            hit.iter()
                .map(|r| r.username.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let row = hit[0];
    if row.blob.is_empty() {
        bail!("{origin} 的记录没有密码内容（Chrome 存的是空密码）");
    }

    // 只有走到这里才会碰钥匙串：可能弹出系统授权框。
    println!("需要读取钥匙串项「{SAFE_STORAGE_SERVICE}」，可能弹出授权对话框…");
    let pw = MacKeychain
        .get(SAFE_STORAGE_SERVICE, SAFE_STORAGE_ACCOUNT)
        .context("读取钥匙串失败（若刚才点了\"拒绝\"，重跑即可再弹一次）")?;

    let key = ChromeKey::from_safe_storage_password(pw.as_str());
    let secret = chrome::decrypt_password(&row.blob, &key)?;

    // 只打印到 stdout，不写文件、不进日志。
    println!("\norigin   ：{}", row.origin);
    println!("username ：{}", row.username);
    println!("password ：{}", secret.expose());
    println!("\n（本条为单记录解密；本工具不提供批量导出）");
    Ok(())
}
