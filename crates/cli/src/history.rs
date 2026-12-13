//! `rbcli spaces` / `rbcli history`：空间清单与按空间历史的数据层入口。
//!
//! 为什么要 CLI 版本：GUI 里的历史窗口只能看到"当前这个数据目录"，
//! 而 ADR-002 的断言需要**同时**看到两个空间并比较——那是脚本的活。
//!
//! 所有命令都认 `RB_DATA`（与 GUI 指向同一个数据目录）。

use anyhow::{bail, Context, Result};
use bridge::SpaceId;
use core_history::{HistoryDb, HistorySet, Visit};
use core_space::registry::SpaceRegistry;

/// 本产品的数据目录（与 `app` 侧解析规则一致）。
pub(crate) fn app_paths() -> platform::AppPaths {
    match std::env::var("RB_DATA") {
        Ok(root) => platform::AppPaths::at(root),
        Err(_) => platform::AppPaths::discover("RustBrowser")
            .unwrap_or_else(|_| platform::AppPaths::at(".")),
    }
}

/// 读空间清单。
pub(crate) fn registry() -> SpaceRegistry {
    let paths = app_paths();
    SpaceRegistry::load(Some(paths.spaces_index()))
}

/// `rbcli spaces <子命令>`
pub(crate) fn spaces(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("list") => {
            let reg = registry();
            if reg.records().is_empty() {
                println!("（还没有空间，用 `rbcli spaces create` 建一个）");
                return Ok(());
            }
            println!(
                "{:<38} {:<8} {:<6} {:<10} 名称",
                "ID", "颜色", "无痕", "代理"
            );
            for r in reg.records() {
                let proxy = if r.proxy.needs_switch() {
                    r.proxy.server_value().unwrap_or_default()
                } else {
                    r.proxy.mode.clone()
                };
                println!(
                    "{:<38} {:<8} {:<6} {:<10} {}",
                    r.id,
                    r.color,
                    if r.ephemeral { "是" } else { "否" },
                    proxy,
                    r.name
                );
            }
            Ok(())
        }
        Some("create") => {
            let mut name = "新空间".to_string();
            let mut ephemeral = false;
            let mut i = 1usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--name" => {
                        i += 1;
                        let Some(v) = args.get(i) else {
                            bail!("--name 后面要跟名字");
                        };
                        name = v.clone();
                    }
                    "--ephemeral" => ephemeral = true,
                    other => bail!("未知选项：{other}"),
                }
                i += 1;
            }
            let paths = app_paths();
            let mut reg = SpaceRegistry::load(Some(paths.spaces_index()));
            let rec = reg.create(&name, ephemeral);
            reg.save().map_err(anyhow::Error::msg)?;
            println!("{}", rec.id);
            Ok(())
        }
        Some("current") => {
            let paths = app_paths();
            let mut reg = SpaceRegistry::load(Some(paths.spaces_index()));
            let requested = std::env::var("RB_SPACE")
                .ok()
                .and_then(|v| SpaceId::parse(&v));
            let id = reg.resolve_current(requested);
            println!("{id}");
            Ok(())
        }
        Some("use") => {
            let Some(raw) = args.get(1) else {
                bail!("用法：rbcli spaces use <空间 id>");
            };
            let Some(id) = SpaceId::parse(raw) else {
                bail!("不是合法的空间 id：{raw}");
            };
            let paths = app_paths();
            let mut reg = SpaceRegistry::load(Some(paths.spaces_index()));
            if reg.get(id).is_none() {
                bail!("空间不存在：{id}");
            }
            reg.set_current(id);
            reg.save().map_err(anyhow::Error::msg)?;
            println!("当前空间：{id}");
            Ok(())
        }
        Some("rename") => {
            let (id, name) = (
                args.get(1)
                    .ok_or_else(|| anyhow::anyhow!("用法：rbcli spaces rename <id> <名字>"))?,
                args.get(2)
                    .ok_or_else(|| anyhow::anyhow!("用法：rbcli spaces rename <id> <名字>"))?,
            );
            let id = parse_space(id)?;
            let mut reg = registry();
            reg.set_name(id, name).map_err(anyhow::Error::msg)?;
            reg.save().map_err(anyhow::Error::msg)?;
            println!("空间 {id} 已改名为 {name}");
            Ok(())
        }
        Some("color") => {
            let (id, color) = (
                args.get(1).ok_or_else(|| {
                    anyhow::anyhow!(
                        "用法：rbcli spaces color <id> <blue|green|amber|purple|red|gray>"
                    )
                })?,
                args.get(2).ok_or_else(|| {
                    anyhow::anyhow!(
                        "用法：rbcli spaces color <id> <blue|green|amber|purple|red|gray>"
                    )
                })?,
            );
            let id = parse_space(id)?;
            let mut reg = registry();
            reg.set_color(id, color).map_err(anyhow::Error::msg)?;
            reg.save().map_err(anyhow::Error::msg)?;
            println!("空间 {id} 的颜色已改为 {color}");
            Ok(())
        }
        Some("proxy") => spaces_proxy(&args[1..]),
        Some("remove") => {
            let raw = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("用法：rbcli spaces remove <id>"))?;
            let id = parse_space(raw)?;
            let mut reg = registry();
            reg.remove(id).map_err(anyhow::Error::msg)?;
            reg.save().map_err(anyhow::Error::msg)?;
            println!("空间 {id} 已从清单移除（数据目录未删除）");
            Ok(())
        }
        Some("paths") => {
            let paths = app_paths();
            let reg = registry();
            for id in reg.space_ids() {
                println!("{}  {}", id, paths.space_history_db(id).display());
            }
            Ok(())
        }
        _ => bail!(
            "用法：rbcli spaces <list|create|current|use|rename|color|proxy|remove|paths> ..."
        ),
    }
}

/// 解析空间 id 的共用小工具（CLI 里每个子命令都要用）。
fn parse_space(raw: &str) -> Result<SpaceId> {
    SpaceId::parse(raw).ok_or_else(|| anyhow::anyhow!("不是合法的空间 id：{raw}"))
}

/// `rbcli spaces proxy <id> [--mode M] [--host H] [--port N] [--bypass a,b]`
fn spaces_proxy(args: &[String]) -> Result<()> {
    let Some(raw) = args.first() else {
        bail!("用法：rbcli spaces proxy <id> [--mode direct|system|http|https|socks5] [--host H] [--port N] [--bypass a,b]");
    };
    let id = parse_space(raw)?;
    let mut reg = registry();
    // 以现有配置为底，只改显式给出的字段——这样改 bypass 不会把 host/port 抹掉。
    let mut proxy = reg.proxy_of(id);
    let mut i = 1usize;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" => {
                i += 1;
                proxy.mode = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("--mode 后面要跟模式"))?
                    .clone();
            }
            "--host" => {
                i += 1;
                proxy.host = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("--host 后面要跟主机"))?
                    .clone();
            }
            "--port" => {
                i += 1;
                proxy.port = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("--port 后面要跟端口"))?
                    .parse()
                    .context("--port 不是数字")?;
            }
            "--bypass" => {
                i += 1;
                proxy.bypass = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("--bypass 后面要跟列表"))?
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect();
            }
            other => bail!("未知选项：{other}"),
        }
        i += 1;
    }
    proxy.validate().map_err(anyhow::Error::msg)?;
    reg.set_proxy(id, proxy.clone())
        .map_err(anyhow::Error::msg)?;
    reg.save().map_err(anyhow::Error::msg)?;
    println!(
        "空间 {id} 的代理：{}",
        proxy.server_value().unwrap_or_else(|| proxy.mode.clone())
    );
    Ok(())
}

/// `rbcli history <子命令>`
pub(crate) fn history(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("list") => history_list(&args[1..]),
        Some("record") => history_record(&args[1..]),
        Some("paths") => {
            let paths = app_paths();
            let reg = registry();
            for id in reg.space_ids() {
                println!("{}  {}", id, paths.space_history_db(id).display());
            }
            Ok(())
        }
        _ => bail!("用法：rbcli history <list|record|paths> ..."),
    }
}

/// `rbcli history list [--space ID | --all] [--limit N] [--query Q]`
fn history_list(args: &[String]) -> Result<()> {
    let mut space: Option<SpaceId> = None;
    let mut all = false;
    let mut limit = 20usize;
    let mut query: Option<String> = None;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--space" => {
                i += 1;
                let Some(raw) = args.get(i) else {
                    bail!("--space 后面要跟空间 id");
                };
                let Some(id) = SpaceId::parse(raw) else {
                    bail!("不是合法的空间 id：{raw}");
                };
                space = Some(id);
            }
            "--all" => all = true,
            "--limit" => {
                i += 1;
                let Some(raw) = args.get(i) else {
                    bail!("--limit 后面要跟数字");
                };
                limit = raw.parse().context("--limit 不是数字")?;
            }
            "--query" => {
                i += 1;
                let Some(raw) = args.get(i) else {
                    bail!("--query 后面要跟关键字");
                };
                query = Some(raw.clone());
            }
            other => bail!("未知选项：{other}"),
        }
        i += 1;
    }

    let paths = app_paths();
    let mut reg = registry();
    let now = core_history::now_ms();

    let visits: Vec<Visit> = if all {
        // "全部历史"：**聚合查询**，跨空间读出来合并，不写任何全局库。
        let spaces = reg.space_ids();
        let entries: Vec<(SpaceId, std::path::PathBuf)> = spaces
            .iter()
            .map(|s| (*s, paths.space_history_db(*s)))
            .collect();
        let set = HistorySet::open(&entries).context("打开历史库失败")?;
        set.all(limit).context("聚合历史失败")?
    } else {
        let id = match space {
            Some(id) => id,
            None => {
                let requested = std::env::var("RB_SPACE")
                    .ok()
                    .and_then(|v| SpaceId::parse(&v));
                reg.resolve_current(requested)
            }
        };
        let db = HistoryDb::open(paths.space_history_db(id), id)
            .with_context(|| format!("打开空间 {id} 的历史库失败"))?;
        match query.as_deref() {
            Some(q) if !q.trim().is_empty() => db.search(q, limit).context("搜索历史失败")?,
            _ => db.list(limit).context("读历史失败")?,
        }
    };

    if visits.is_empty() {
        println!("（没有历史记录）");
        return Ok(());
    }
    println!("{:<12} {:<10} {:<6} 标题", "时间", "空间", "次数");
    for v in &visits {
        let title = if v.title.trim().is_empty() {
            "（无标题）".to_string()
        } else {
            v.title.clone()
        };
        println!(
            "{:<12} {:<10} {:<6} {}",
            core_history::format_relative_time(now, v.visit_time),
            reg.name_of(v.space),
            v.visit_count,
            title
        );
        // 网址单独一行：标题经常是空的或者重复的，脚本要按网址断言。
        println!("{:<12} {:<10} {:<6}   {}", "", "", "", v.url);
    }
    Ok(())
}

/// `rbcli history record <url> [--space ID] [--title T]`
fn history_record(args: &[String]) -> Result<()> {
    let Some(url) = args.first() else {
        bail!("用法：rbcli history record <url> [--space ID] [--title T]");
    };
    let mut space: Option<SpaceId> = None;
    let mut title = String::new();
    let mut i = 1usize;
    while i < args.len() {
        match args[i].as_str() {
            "--space" => {
                i += 1;
                let Some(raw) = args.get(i) else {
                    bail!("--space 后面要跟空间 id");
                };
                let Some(id) = SpaceId::parse(raw) else {
                    bail!("不是合法的空间 id：{raw}");
                };
                space = Some(id);
            }
            "--title" => {
                i += 1;
                let Some(raw) = args.get(i) else {
                    bail!("--title 后面要跟标题");
                };
                title = raw.clone();
            }
            other => bail!("未知选项：{other}"),
        }
        i += 1;
    }

    let paths = app_paths();
    let id = match space {
        Some(id) => id,
        None => {
            let mut reg = registry();
            let requested = std::env::var("RB_SPACE")
                .ok()
                .and_then(|v| SpaceId::parse(&v));
            reg.resolve_current(requested)
        }
    };
    let db = HistoryDb::open(paths.space_history_db(id), id)
        .with_context(|| format!("打开空间 {id} 的历史库失败"))?;
    let visit = db
        .record(url, &title, core_history::now_ms())
        .context("写历史失败")?;
    println!(
        "已记录：{}（空间 {}，第 {} 次）",
        visit.url, visit.space, visit.visit_count
    );
    Ok(())
}
