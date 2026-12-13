//! `rbcli extensions`：扩展清单的数据层入口（与 GUI 共用 `core-ext` 存储）。
//!
//! GUI 里的扩展窗口只展示当前空间；CLI 要验证 ADR-003 的"按空间启停"，
//! 必须能同时看/改任意空间——这条和 `history` 的理由一样。

use anyhow::{bail, Result};
use bridge::{ExtId, SpaceId};
use core_ext::store::FileExtensionStore;
use core_ext::{ExtSource, ExtensionManager};
use core_space::registry::SpaceRegistry;

use crate::history::app_paths;

fn registry() -> SpaceRegistry {
    SpaceRegistry::load(Some(app_paths().spaces_index()))
}

fn store() -> FileExtensionStore {
    FileExtensionStore::load(app_paths().extensions_index())
}

fn current_space(reg: &mut SpaceRegistry) -> SpaceId {
    let requested = std::env::var("RB_SPACE")
        .ok()
        .and_then(|v| SpaceId::parse(&v));
    reg.resolve_current(requested)
}

fn parse_ext(raw: &str) -> Result<ExtId> {
    ExtId::parse(raw).ok_or_else(|| anyhow::anyhow!("不是合法的扩展 id：{raw}"))
}

fn space_arg(args: &[String]) -> Result<Option<SpaceId>> {
    let Some(i) = args.iter().position(|a| a == "--space") else {
        return Ok(None);
    };
    let raw = args
        .get(i + 1)
        .ok_or_else(|| anyhow::anyhow!("--space 后面要跟空间 id"))?;
    SpaceId::parse(raw)
        .map(Some)
        .ok_or_else(|| anyhow::anyhow!("不是合法的空间 id：{raw}"))
}

fn source_name(s: ExtSource) -> &'static str {
    match s {
        ExtSource::Preload => "预置",
        ExtSource::Unpacked => "未打包",
        ExtSource::Crx3 => "CRX3",
    }
}

pub(crate) fn extensions(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("list") => {
            let mut reg = registry();
            let store = store();
            let all = args.iter().any(|a| a == "--all");
            let targets: Vec<(SpaceId, String)> = if all {
                reg.space_ids()
                    .into_iter()
                    .map(|id| (id, reg.name_of(id)))
                    .collect()
            } else {
                let id = space_arg(args)?.unwrap_or_else(|| current_space(&mut reg));
                vec![(id, reg.name_of(id))]
            };
            for (space, name) in targets {
                let Some(space_obj) = reg.get(space).and_then(|r| r.to_space()) else {
                    continue;
                };
                println!("空间 {space}（{name}）");
                println!(
                    "  {:<38} {:<22} {:<8} {:<8} {:<8} 名称",
                    "扩展 ID", "版本", "来源", "状态", "高权限"
                );
                for row in store.rows(&space_obj) {
                    println!(
                        "  {:<38} {:<22} {:<8} {:<8} {:<8} {}{}",
                        row.id,
                        row.version,
                        source_name(row.source),
                        if row.enabled { "启用" } else { "停用" },
                        if row.high_privilege { "是" } else { "否" },
                        row.name,
                        if !row.verified { "（未校验）" } else { "" }
                    );
                }
            }
            Ok(())
        }
        Some("install") => {
            let Some(dir) = args.get(1) else {
                bail!("用法：rbcli extensions install <未打包扩展目录>");
            };
            let rec = store().install_unpacked(std::path::Path::new(dir))?;
            println!("{} {}", rec.id, rec.name);
            Ok(())
        }
        Some("install-crx") => {
            let Some(file) = args.get(1) else {
                bail!("用法：rbcli extensions install-crx <安装包.crx>");
            };
            let rec = store().install_crx(
                std::path::Path::new(file),
                &app_paths().extensions_dir(),
            )?;
            println!("安装成功（签名校验通过）：{} {} v{}", rec.id, rec.name, rec.version);
            println!("解包目录：{}", rec.path.display());
            Ok(())
        }
        Some("verify") => {
            let Some(file) = args.get(1) else {
                bail!("用法：rbcli extensions verify <安装包.crx>（只校验，不安装）");
            };
            let bytes = std::fs::read(file)?;
            let info = core_ext::crx3::verify(&bytes)?;
            println!("CRX3 校验通过");
            println!("  扩展 ID（crx_id→UUID）：{}", info.ext_id);
            println!("  Chrome 风格 ID：{}", info.chrome_id);
            println!("  签名公钥：{}", hex(info.signer_key));
            Ok(())
        }
        Some("enable") | Some("disable") => {
            let Some(raw) = args.get(1) else {
                bail!("用法：rbcli extensions <enable|disable> <扩展 ID> [--space ID] [--grant]");
            };
            let id = parse_ext(raw)?;
            let enable = args[0] == "enable";
            let grant = args.iter().any(|a| a == "--grant");
            let mut reg = registry();
            let space = space_arg(args)?.unwrap_or_else(|| current_space(&mut reg));
            let Some(space_obj) = reg.get(space).and_then(|r| r.to_space()) else {
                bail!("空间不存在：{space}");
            };
            store().set_space_enabled(&space_obj, id, enable, grant)?;
            println!(
                "空间 {space}：扩展 {id} 已{}",
                if enable { "启用" } else { "停用" }
            );
            Ok(())
        }
        Some("permissions") => {
            // 支持按 ID 或按名字找（窗口里的扩展只有名字可读）。
            let Some(key) = args.get(1).filter(|s| !s.starts_with("--")) else {
                bail!("用法：rbcli extensions permissions <扩展 ID | 名字>");
            };
            let rec = store()
                .list()
                .into_iter()
                .find(|r| r.id.to_string() == *key || r.name == *key)
                .ok_or_else(|| anyhow::anyhow!("扩展不存在：{key}"))?;
            let summary =
                core_ext::PermissionSummary::from(&rec.permissions, &rec.host_permissions);
            println!("扩展 {} v{}", rec.name, rec.version);
            println!("  权限（permissions + host_permissions，共 {} 条）：", summary.lines.len());
            for l in &summary.lines {
                let tag = match l.risk {
                    core_ext::PermissionRisk::High => "⚠ 高",
                    core_ext::PermissionRisk::Medium => "• 中",
                    core_ext::PermissionRisk::Low => "· 低",
                };
                println!("    {tag}  {}  [{key}]", l.description);
            }
            if summary.consent_required {
                println!("  结论：含高风险权限，任何空间启用都需要显式确认（--grant / 弹窗）。");
            } else {
                println!("  结论：无高风险权限；无痕空间仍需逐次授权。");
            }
            Ok(())
        }
        Some("uninstall") | Some("remove") => {
            let Some(raw) = args.get(1) else {
                bail!("用法：rbcli extensions uninstall <扩展 ID>");
            };
            let id = parse_ext(raw)?;
            store().uninstall(id)?;
            println!("已卸载：{id}");
            Ok(())
        }
        Some("paths") => {
            println!("{}", app_paths().extensions_index().display());
            Ok(())
        }
        Some("compat") => {
            // M4.4 Top-20 兼容矩阵（ADR-005：对外文案逐条落到这张表上）。
            let rate = core_ext::compat::available_rate();
            println!(
                "Top-20 扩展兼容矩阵（2026-12 Chrome Web Store 用户量榜，M4.4 实测口径）"
            );
            println!(
                "  {:<40} {:<8} {:<12} 缺口",
                "扩展", "用户量", "判定"
            );
            for v in core_ext::compat::matrix() {
                let status = match v.status {
                    core_ext::Compatibility::Verified => "✓ 可用",
                    core_ext::Compatibility::Partial => "◐ 部分可用",
                    core_ext::Compatibility::Unsupported => "✗ 不可用",
                    core_ext::Compatibility::Unknown => "? 未验证",
                };
                println!(
                    "  {:<40} {:<8} {:<12} {}",
                    v.name,
                    v.users,
                    status,
                    v.caveats.join("; ")
                );
            }
            println!();
            println!("API 支持表（M4.4 探针实测，39 项）：");
            for (api, s, note) in core_ext::compat::API_SUPPORT {
                let tag = match s {
                    core_ext::compat::ApiSupport::Supported => "✓",
                    core_ext::compat::ApiSupport::Partial => "◐",
                    core_ext::compat::ApiSupport::Unknown => "?",
                    core_ext::compat::ApiSupport::Missing => "✗",
                };
                println!("  {tag} {api:<24} {note}");
            }
            println!();
            println!("可用率（Verified + Partial / 20）：{rate}%（DoD ≥ 70%）");
            if args.iter().any(|a| a == "--csv") {
                print!("{}", core_ext::compat::matrix_csv());
            }
            if rate < 70 {
                bail!("可用率低于 DoD 70%");
            }
            Ok(())
        }
        _ => bail!("用法：rbcli extensions <list|install|install-crx|verify|permissions|enable|disable|uninstall|paths|compat> ..."),
    }
}

/// 字节转小写十六进制（诊断输出用）。
fn hex(bytes: [u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
