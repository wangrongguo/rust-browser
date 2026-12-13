//! `rbcli vault`：本产品保险库的 CLI 入口（M5.1）。
//!
//! 与 GUI 共用同一个信封文件（`RB_DATA/global/vault.json`）与同一把主密令
//! （`RB_VAULT_KEY`，或开发环境的 `RB_MOCK_KEYCHAIN=1` 固定密钥）。
//! e2e 用它做「数据层可独立验收」——GUI 气泡保存的结果，CLI 必须能读出来，
//! 反之亦然。

use anyhow::{bail, Result};
use bridge::{CredentialId, Origin, SpaceId};
use core_vault::{store::FileVault, NewCredential, Secret, UnlockMode, Vault};

use crate::history::{app_paths, registry};

/// 打开共享保险库并解锁。失败即终止（CLI 不做静默降级）。
fn open_vault() -> Result<FileVault> {
    let paths = app_paths();
    let vault = FileVault::at(paths.global_dir().join("vault.json"));
    vault
        .unlock(UnlockMode::OsKeychain)
        .map_err(|e| anyhow::anyhow!("解锁失败：{e}"))?;
    Ok(vault)
}

/// 解析 `--space <id>`；缺省用当前空间。
fn resolve_space(args: &[String]) -> Result<SpaceId> {
    if let Some(pos) = args.iter().position(|a| a == "--space") {
        let Some(id) = args.get(pos + 1) else {
            bail!("--space 后面要跟空间 id");
        };
        SpaceId::parse(id)
            .map(Ok)
            .unwrap_or_else(|| bail!("空间 id 无法解析：{id}"))
    } else {
        let reg = registry();
        match reg.current() {
            Some(id) => Ok(id),
            None => bail!("没有当前空间：先 `rbcli spaces use <id>` 或用 --space 指定"),
        }
    }
}

/// 去掉 `--space <id>` 两个位置的参数，剩下的是位置参数。
fn positional(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
            continue;
        }
        if a == "--space" {
            skip = true;
            continue;
        }
        out.push(a.clone());
    }
    out
}

fn parse_cred_id(raw: &str) -> Result<CredentialId> {
    CredentialId::parse(raw)
        .map(Ok)
        .unwrap_or_else(|| bail!("凭据 ID 无法解析：{raw}"))
}

/// `rbcli vault <子命令>`
pub(crate) fn vault(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("add") => {
            // 用法：vault add <origin> <username> <password> [--space ID]
            let rest = positional(&args[1..]);
            let space = resolve_space(args)?;
            let (Some(origin), Some(username), Some(password)) =
                (rest.first(), rest.get(1), rest.get(2))
            else {
                bail!("用法：rbcli vault add <origin> <username> <password> [--space ID]");
            };
            let origin = Origin::parse(origin).map_err(|e| anyhow::anyhow!("{e}"))?;
            let vault = open_vault()?;
            let id = vault.save(NewCredential {
                space,
                origin,
                username: username.clone(),
                secret: Secret::new(password.clone()),
                note: None,
            })?;
            println!("{id}");
        }
        Some("list") => {
            let space = resolve_space(args)?;
            let vault = open_vault()?;
            let all = vault.list_all(space)?;
            if all.is_empty() {
                println!("（该空间还没有凭据）");
                return Ok(());
            }
            println!("{:<38} {:<28} 用户名", "ID", "站点");
            for m in all {
                println!("{:<38} {:<28} {}", m.id.as_uuid(), m.site, m.username);
            }
        }
        Some("reveal") => {
            let rest = positional(args);
            let Some(id) = rest.get(1) else {
                bail!("用法：rbcli vault reveal <凭据 ID> [--space ID]");
            };
            let space = resolve_space(args)?;
            let vault = open_vault()?;
            let secret = vault.reveal(space, parse_cred_id(id)?)?;
            // CLI 的语义就是「把这条打出来」——这是 reveal 的唯一出口。
            println!("{}", secret.expose());
        }
        Some("remove") => {
            let rest = positional(args);
            let Some(id) = rest.get(1) else {
                bail!("用法：rbcli vault remove <凭据 ID> [--space ID]");
            };
            let space = resolve_space(args)?;
            let vault = open_vault()?;
            vault.delete(space, parse_cred_id(id)?)?;
            println!("已删除");
        }
        Some("never-save") => {
            let rest = positional(args);
            let Some(origin) = rest.get(1) else {
                bail!("用法：rbcli vault never-save <origin> [--space ID]");
            };
            let origin = Origin::parse(origin).map_err(|e| anyhow::anyhow!("{e}"))?;
            let space = resolve_space(args)?;
            let vault = open_vault()?;
            vault.mark_never_save(space, origin)?;
            println!("已标记「从不保存」");
        }
        Some("never-list") => {
            let space = resolve_space(args)?;
            let vault = open_vault()?;
            let list = vault.list_never_save(space)?;
            if list.is_empty() {
                println!("（该空间没有「从不保存」的站点）");
            }
            for o in list {
                println!("{o}");
            }
        }
        Some("is-never-save") => {
            let rest = positional(args);
            let Some(origin) = rest.get(1) else {
                bail!("用法：rbcli vault is-never-save <origin> [--space ID]");
            };
            let origin = Origin::parse(origin).map_err(|e| anyhow::anyhow!("{e}"))?;
            let space = resolve_space(args)?;
            let vault = open_vault()?;
            println!(
                "{}",
                if vault.is_never_save(space, &origin)? {
                    "yes"
                } else {
                    "no"
                }
            );
        }
        Some("paths") => {
            let paths = app_paths();
            println!("{}", paths.global_dir().join("vault.json").display());
        }
        _ => bail!(
            "用法：rbcli vault <add|list|reveal|remove|never-save|never-list|is-never-save|paths> ..."
        ),
    }
    Ok(())
}
