//! 命令行工具：把数据层的活干在 GUI 之外（开发文档 §11.1「数据层与 UI 解耦」）。
//!
//! 目前提供 `bookmarks diff`：对比两个 Chrome `Bookmarks` 文件，
//! 用于 M2 的导入/导出验收——"结构一致"这句话得能被机器检查。
//!
//! M2.1 起还提供 `bookmarks import` 与 `bookmarks verify`：
//! 导入向导的数据层在这里也能独立跑（CI 不必拉起浏览器就能验导入）。

mod chrome_vault;
mod extensions;
mod history;
mod vault;

use anyhow::{Context, Result};
use core_bookmarks::import::import_from_chrome;
use core_bookmarks::{
    verify_checksum, BookmarkStore, FileBookmarkStore, ImportOptions, ImportStrategy,
};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("chrome-vault") => match args.get(1).map(String::as_str) {
            Some("scan") => {
                let Some(db) = args.get(2) else {
                    anyhow::bail!("用法：rbcli chrome-vault scan <Login Data>");
                };
                chrome_vault::scan(db)
            }
            Some("list") => {
                let Some(db) = args.get(2) else {
                    anyhow::bail!("用法：rbcli chrome-vault list <Login Data>");
                };
                chrome_vault::list(db)
            }
            Some("verify") => {
                let (Some(db), Some(origin)) = (args.get(2), args.get(3)) else {
                    anyhow::bail!("用法：rbcli chrome-vault verify <Login Data> <origin>");
                };
                chrome_vault::verify(db, origin)
            }
            Some("reveal") => {
                let (Some(db), Some(origin)) = (args.get(2), args.get(3)) else {
                    anyhow::bail!("用法：rbcli chrome-vault reveal <Login Data> <origin>");
                };
                chrome_vault::reveal(db, origin)
            }
            _ => anyhow::bail!("用法：rbcli chrome-vault <scan|list|verify|reveal> ..."),
        },
        Some("bookmarks") => match args.get(1).map(String::as_str) {
            Some("diff") => {
                let (Some(a), Some(b)) = (args.get(2), args.get(3)) else {
                    anyhow::bail!("用法：rbcli bookmarks diff <a.json> <b.json>");
                };
                bookmarks_diff(a, b)
            }
            Some("count") => {
                let Some(path) = args.get(2) else {
                    anyhow::bail!("用法：rbcli bookmarks count <file.json>");
                };
                let f = FileBookmarkStore::new(path).load()?;
                println!("{}", f.url_count());
                Ok(())
            }
            Some("import") => {
                let Some(src) = args.get(2) else {
                    anyhow::bail!("用法：rbcli bookmarks import <Chrome Bookmarks> [目标.json] [--replace] [--folder <名>]");
                };
                let rest: Vec<String> = args[3..].to_vec();
                // 位置参数里的第一个非选项参数是目标文件。
                let mut dst: Option<String> = None;
                let mut strategy = ImportStrategy::Merge;
                let mut folder: Option<String> = None;
                let mut i = 0usize;
                while i < rest.len() {
                    match rest[i].as_str() {
                        "--replace" => strategy = ImportStrategy::Replace,
                        "--folder" => {
                            i += 1;
                            let Some(name) = rest.get(i) else {
                                anyhow::bail!("--folder 后面要跟文件夹名");
                            };
                            folder = Some(name.clone());
                        }
                        other if other.starts_with("--") => {
                            anyhow::bail!("未知选项：{other}")
                        }
                        other => dst = Some(other.to_string()),
                    }
                    i += 1;
                }
                let dst = match dst {
                    Some(d) => std::path::PathBuf::from(d),
                    None => default_target_path(),
                };
                let opts = ImportOptions {
                    strategy,
                    folder_name: folder,
                };
                bookmarks_import(std::path::Path::new(src), &dst, &opts)
            }
            Some("verify") => {
                let Some(path) = args.get(2) else {
                    anyhow::bail!("用法：rbcli bookmarks verify <file.json>");
                };
                bookmarks_verify(path)
            }
            _ => anyhow::bail!("用法：rbcli bookmarks <diff|count|import|verify> ..."),
        },
        Some("spaces") => history::spaces(&args[1..]),
        Some("history") => history::history(&args[1..]),
        Some("extensions") => extensions::extensions(&args[1..]),
        Some("vault") => vault::vault(&args[1..]),
        Some("--help") | Some("-h") | None => {
            println!(
                "rbcli —— Rust 浏览器数据工具\n\
                 \n\
                 命令：\n\
                   bookmarks diff <a.json> <b.json>   比对两个 Bookmarks 文件的 URL 集合\n\
                   bookmarks count <file.json>        统计 URL 节点数\n\
                   bookmarks verify <file.json>       校验 checksum 是否与内容一致\n\
                   bookmarks import <Chrome Bookmarks> [目标.json] [--replace] [--folder <名>]\n\
                                        导入 Chrome 书签（默认合并去重；目标省略时用本产品数据目录）\n\
                   chrome-vault scan  <Login Data>    报告加密方案分布（不读钥匙串）\n\
                   chrome-vault list  <Login Data>    列出 origin/用户名（不解密）\n\
                   chrome-vault verify <Login Data> <origin>  校验解密（只报特征，不出明文）\n\
                   chrome-vault reveal <Login Data> <origin>  解一条并打印（会弹钥匙串授权）\n\
                   spaces list                       列出空间清单\n\
                   spaces create [--name 名称] [--ephemeral]   新建空间（打印 id）\n\
                   spaces current                    打印当前空间\n\
                   spaces use <空间 id>               设为当前空间\n\
                   spaces rename <id> <名字>          重命名空间\n\
                   spaces color <id> <颜色>           改色 blue|green|amber|purple|red|gray\n\
                   spaces proxy <id> [--mode M] [--host H] [--port N] [--bypass a,b]\n\
                                        设空间代理（启动时生效；CEF 158 无热切换 API）\n\
                   spaces remove <id>                从清单移除（不删数据目录）\n\
                   spaces paths                      打印每个空间的历史库路径\n\
                   history list [--space ID | --all] [--limit N] [--query 关键字]\n\
                                        列历史（--all 是跨空间聚合查询，只读）\n\
                   history record <url> [--space ID] [--title 标题]\n\
                                        写一条历史（用于造数据与验证隔离）\n\
                   extensions list [--space ID | --all]     列扩展（按空间显示启停状态）\n\
                   extensions install <目录>                登记未打包扩展（含 manifest.json）\n\
                   extensions install-crx <安装包.crx>      校验 CRX3 签名并解包安装\n\
                   extensions verify <安装包.crx>           只校验 CRX3，不安装\n\
                   extensions permissions <扩展 ID | 名字>  展示权限中文语义与风险分级\n\
                   extensions enable|disable <扩展 ID> [--space ID] [--grant]\n\
                                        按空间启停；高权限或无痕空间启用必须带 --grant\n\
                   extensions uninstall <扩展 ID>           卸载（所有空间一起移除）\n\
                   extensions paths                       打印扩展清单路径\n\
                   vault add <origin> <用户名> <密码> [--space ID]   存一条凭据\n\
                   vault list [--space ID]                列凭据（不含明文）\n\
                   vault reveal <凭据 ID> [--space ID]    解一条明文\n\
                   vault remove <凭据 ID> [--space ID]    删除一条\n\
                   vault never-save <origin> [--space ID] 标记「从不保存」\n\
                   vault never-list|is-never-save         查「从不保存」清单/单点\n\
                   vault paths                            打印信封文件路径\n\
                 \n\
                 注：导入结果写入本产品保险库的批量路径（M3）走 GUI，CLI 不提供批量导出。"
            );
            Ok(())
        }
        Some(other) => anyhow::bail!("未知命令：{other}（--help 查看用法）"),
    }
}

fn bookmarks_diff(a: &str, b: &str) -> Result<()> {
    let fa = FileBookmarkStore::new(a)
        .load()
        .with_context(|| format!("读取失败：{a}"))?;
    let fb = FileBookmarkStore::new(b)
        .load()
        .with_context(|| format!("读取失败：{b}"))?;

    let ua: std::collections::BTreeSet<String> = fa.flatten().into_iter().map(|x| x.url).collect();
    let ub: std::collections::BTreeSet<String> = fb.flatten().into_iter().map(|x| x.url).collect();

    let only_a: Vec<_> = ua.difference(&ub).collect();
    let only_b: Vec<_> = ub.difference(&ua).collect();

    println!("A（{}）：{} 条 URL", a, ua.len());
    println!("B（{}）：{} 条 URL", b, ub.len());
    println!("交集：{} 条", ua.intersection(&ub).count());

    if !only_a.is_empty() {
        println!("\n仅存在于 A：");
        for u in &only_a {
            println!("  - {u}");
        }
    }
    if !only_b.is_empty() {
        println!("\n仅存在于 B：");
        for u in &only_b {
            println!("  + {u}");
        }
    }
    if only_a.is_empty() && only_b.is_empty() {
        println!("\nURL 集合完全一致");
    }
    Ok(())
}

/// 本产品全局书签库的默认路径。
///
/// 规则与 `app` 侧一致：`RB_DATA` 优先，否则用系统数据目录。
/// CLI 与 GUI 指向同一个单库，才谈得上"从 GUI 里也能看到 CLI 导入的结果"。
fn default_target_path() -> std::path::PathBuf {
    let root = match std::env::var("RB_DATA") {
        Ok(r) => std::path::PathBuf::from(r),
        Err(_) => match platform::AppPaths::discover("RustBrowser") {
            Ok(p) => p.root().to_path_buf(),
            Err(_) => std::path::PathBuf::from("."),
        },
    };
    root.join("global").join("bookmarks.json")
}

/// `bookmarks import`：把 Chrome 书签导入本产品单库。
fn bookmarks_import(
    src: &std::path::Path,
    dst: &std::path::Path,
    opts: &ImportOptions,
) -> Result<()> {
    let report = import_from_chrome(src, dst, opts)
        .with_context(|| format!("导入失败：{}", src.display()))?;

    println!("源文件：{}", src.display());
    println!("目标文件：{}", dst.display());
    match report.source_checksum_ok {
        Some(true) => println!("源文件 checksum：校验通过"),
        Some(false) => println!("源文件 checksum：校验不通过（文件可能被外部改过，仍按原样导入）"),
        None => println!("源文件 checksum：文件里没有这个字段"),
    }
    println!(
        "策略：{}",
        match opts.strategy {
            ImportStrategy::Merge => "合并（按 URL 去重）",
            ImportStrategy::Replace => "替换（清空书签栏）",
        }
    );
    println!("导入网址：{} 条", report.imported_urls);
    println!("导入文件夹：{} 个", report.imported_folders);
    println!("跳过重复：{} 条", report.skipped_duplicates);
    if report.skipped_invalid > 0 {
        println!("跳过无效节点：{} 个", report.skipped_invalid);
    }

    // 落盘后再校验一次：这是 DoD「导入后结构一致、checksum 可校验」的机器判据。
    let after = FileBookmarkStore::new(dst)
        .load()
        .with_context(|| format!("读回目标失败：{}", dst.display()))?;
    verify_checksum(&after).context("目标文件 checksum 校验失败")?;
    println!("\n目标文件 checksum：校验通过（{}）", after.checksum);
    println!("目标文件 URL 总数：{}", after.url_count());
    Ok(())
}

/// `bookmarks verify`：校验一个 Bookmarks 文件的 checksum。
fn bookmarks_verify(path: &str) -> Result<()> {
    let f = FileBookmarkStore::new(path)
        .load()
        .with_context(|| format!("读取失败：{path}"))?;
    println!("文件：{path}");
    println!("URL 节点数：{}", f.url_count());
    match verify_checksum(&f) {
        Ok(()) => {
            println!("checksum：校验通过（{}）", f.checksum);
            Ok(())
        }
        Err(e) => {
            println!("checksum：校验失败");
            println!("  {e}");
            // 校验失败不是"命令跑不起来"，但也不该返回成功——退出码要能区分。
            std::process::exit(2);
        }
    }
}
