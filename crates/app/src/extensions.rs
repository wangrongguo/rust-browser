//! 扩展清单的进程内单例：把 `core-ext` 的落盘存储接到 GUI / 启动命令行。
//!
//! 约束（开发文档 §3 规则 R-E）：这里**不碰 CEF 对象**，只提供纯数据；
//! 真正的窗口在 `chrome_ui`，真正注入 `--load-extension` 的在 `cef_shell`。

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use core_ext::store::FileExtensionStore;
use core_ext::{ExtensionManager, ExtensionRow, PermissionLine};
use core_space::Space;

use bridge::ExtId;

static STORE: OnceLock<Mutex<FileExtensionStore>> = OnceLock::new();

/// 启动时初始化：读 `global/extensions.json`，并把 `--ext PATH` 登记为预置扩展。
///
/// `--ext` 是 M0 留下的 PoC 通道；登记成一条 `Preload` 记录后，
/// 重启时它和 GUI 安装的扩展走同一条 `--load-extension` 注入路径。
pub(crate) fn init(preloaded: Option<&Path>) -> Result<(), String> {
    let path = crate::appdata::app_paths()
        .map(|p| p.extensions_index())
        .ok_or_else(|| "拿不到应用数据目录，无法读扩展清单".to_string())?;
    let store = STORE.get_or_init(|| Mutex::new(FileExtensionStore::load(path)));
    if let Some(dir) = preloaded {
        let guard = store.lock().map_err(|_| "扩展清单锁被毒化".to_string())?;
        if let Err(e) = guard.install_unpacked(dir) {
            tracing::warn!("登记 --ext 预置扩展失败：{e}");
        }
    }
    Ok(())
}

fn with_store<T>(f: impl FnOnce(&FileExtensionStore) -> T) -> Option<T> {
    let guard = STORE.get()?.lock().ok()?;
    Some(f(&guard))
}

/// 扩展窗口的行数据（当前空间）。
pub(crate) fn rows() -> Vec<ExtensionRow> {
    let Some(space) = crate::spaces::current_space_object() else {
        return Vec::new();
    };
    with_store(|s| s.rows(&space)).unwrap_or_default()
}

/// 当前空间需要在启动时加载的扩展路径。
pub(crate) fn enabled_paths() -> Vec<PathBuf> {
    let Some(space) = crate::spaces::current_space_object() else {
        return Vec::new();
    };
    with_store(|s| s.enabled_paths(&space)).unwrap_or_default()
}

/// `--load-extension` 的开关值（多个路径用逗号分隔，Chromium 的约定）。
pub(crate) fn enabled_switch_value() -> Option<String> {
    let paths = enabled_paths();
    if paths.is_empty() {
        return None;
    }
    Some(
        paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(","),
    )
}

/// 点"启用 / 停用"（M4.3 授权语义）。
///
/// 返回 `true` = 这次启用**需要先过权限确认窗**，调用方（GUI）应该弹窗，
/// 确认后再走 `grant`；停用 / 无需确认的启用在这里直接落盘。
pub(crate) fn toggle(idx: usize) -> bool {
    let Some(space) = crate::spaces::current_space_object() else {
        tracing::warn!("扩展启停：拿不到当前空间");
        return false;
    };
    let Some(row) = rows().get(idx).cloned() else {
        tracing::warn!("扩展启停：第 {idx} 行不存在");
        return false;
    };
    let enabling = !row.enabled;
    if !enabling {
        // 停用一律直接写；授权同时清掉，下次启用要重新确认（无痕逐次授权）。
        set_enabled(&space, row.id, false, false);
        return false;
    }
    // 启用：高权限扩展（任何空间）或无痕空间的所有扩展 → 先过确认窗。
    if row.consent_required || space.is_ephemeral() {
        tracing::info!(
            "扩展 {} 启用需先确认权限（高权限={}，无痕={}）",
            row.name,
            row.consent_required,
            space.is_ephemeral()
        );
        return true;
    }
    set_enabled(&space, row.id, true, false);
    false
}

/// 用户在权限确认窗点了"确认启用"：这才带授权落盘。
pub(crate) fn grant(idx: usize) {
    let Some(space) = crate::spaces::current_space_object() else {
        tracing::warn!("扩展授权：拿不到当前空间");
        return;
    };
    let Some(row) = rows().get(idx).cloned() else {
        tracing::warn!("扩展授权：第 {idx} 行不存在");
        return;
    };
    set_enabled(&space, row.id, true, true);
}

/// 权限确认窗 / 详情窗的数据源。
pub(crate) fn permission_info(idx: usize) -> Option<(String, String, Vec<PermissionLine>, bool)> {
    let row = rows().get(idx).cloned()?;
    Some((
        row.name,
        row.version,
        row.permission_lines,
        row.consent_required,
    ))
}

fn set_enabled(space: &Space, id: ExtId, enabled: bool, granted: bool) {
    // 顺序有讲究：名字要在**拿锁之前**取好（rows_name 内部也读 STORE），
    // 结果要在**放锁之后**再打日志——否则 info! 参数里再 rows() 会同线程
    // 重入同一把 Mutex，直接死锁（UI 线程整个卡住，且没有任何日志）。
    let name = rows_name(id);
    let Some(store) = STORE.get().and_then(|s| s.lock().ok()) else {
        tracing::error!("扩展启停：清单不可用");
        return;
    };
    let result = store.set_space_enabled(space, id, enabled, granted);
    drop(store);
    match result {
        Ok(()) => tracing::info!(
            "扩展 {name}：空间 {} 已{}（下次启动生效，授权={granted}）",
            space.id(),
            if enabled { "启用" } else { "停用" }
        ),
        Err(e) => tracing::error!("扩展启停失败：{e}"),
    }
}

/// 只为日志拿名字；拿不到就用 ID。
fn rows_name(id: ExtId) -> String {
    rows()
        .into_iter()
        .find(|r| r.id == id)
        .map(|r| r.name)
        .unwrap_or_else(|| id.to_string())
}

/// 点"卸载"：删的是全局记录，所有空间一起看不到（本体全局唯一）。
pub(crate) fn uninstall(idx: usize) {
    let Some(row) = rows().get(idx).cloned() else {
        return;
    };
    let Some(store) = STORE.get().and_then(|s| s.lock().ok()) else {
        return;
    };
    match store.uninstall(row.id) {
        Ok(()) => tracing::info!("扩展已卸载：{}（下次启动生效）", row.name),
        Err(e) => tracing::error!("卸载扩展失败：{e}"),
    }
}

/// 安装一个未打包扩展目录（由文件选择框回调传入）。
pub(crate) fn install_unpacked(dir: &Path) {
    let Some(store) = STORE.get().and_then(|s| s.lock().ok()) else {
        tracing::error!("安装扩展：清单不可用");
        return;
    };
    match store.install_unpacked(dir) {
        Ok(rec) => tracing::info!(
            "扩展已登记：{}（{}，下次启动生效）",
            rec.name,
            rec.path.display()
        ),
        Err(e) => tracing::error!("安装扩展失败：{e}"),
    }
}

/// 安装一个 CRX3 安装包：签名校验 + 解包 + 登记（M4.2）。
///
/// 解包目标目录 = `global/extensions/<chrome_id>/`，与 CLI 共用同一套存储。
pub(crate) fn install_crx(crx_file: &Path) {
    let Some(paths) = crate::appdata::app_paths() else {
        tracing::error!("安装 CRX3：拿不到应用数据目录");
        return;
    };
    let Some(store) = STORE.get().and_then(|s| s.lock().ok()) else {
        tracing::error!("安装 CRX3：清单不可用");
        return;
    };
    match store.install_crx(crx_file, &paths.extensions_dir()) {
        Ok(rec) => tracing::info!(
            "CRX3 安装成功（签名校验通过）：{} v{} → {}（下次启动生效）",
            rec.name,
            rec.version,
            rec.path.display()
        ),
        Err(e) => tracing::error!("CRX3 安装失败（未登记）：{e}"),
    }
}
