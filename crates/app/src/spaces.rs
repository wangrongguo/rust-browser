//! 运行时的空间上下文：当前窗口属于哪个空间、空间叫什么、什么颜色。
//!
//! # 分工
//!
//! - `core_space::registry`：空间清单的**落盘与模型**（`spaces.json`）。
//! - 本模块：进程内的**单例**与**当前空间解析**（含 `RB_SPACE` 覆盖）。
//!
//! # 当前空间怎么定
//!
//! 优先级：`RB_SPACE` 环境变量 → 清单里的 `current` → 清单里第一个空间 → 自动建"默认"。
//! `RB_SPACE` 是给验收脚本用的开关（`RB_DATA` 指临时目录 + `RB_SPACE` 指空间），
//! 指到一个清单里没有的空间时**补登记**一条，而不是报错——脚本不该因为
//! "空间还没建过"就跑不起来。

use std::sync::{OnceLock, RwLock};

use bridge::SpaceId;
use core_space::registry::{ProxyConfig, SpaceRegistry};

/// 进程内的空间清单单例。
static REGISTRY: OnceLock<RwLock<SpaceRegistry>> = OnceLock::new();

/// 拿到清单。
pub(crate) fn registry() -> &'static RwLock<SpaceRegistry> {
    REGISTRY.get_or_init(|| {
        let path = crate::appdata::app_paths().map(|p| p.spaces_index());
        RwLock::new(SpaceRegistry::load(path))
    })
}

/// 拿到清单并执行一段逻辑。
fn with_registry<T>(f: impl FnOnce(&mut SpaceRegistry) -> T) -> Option<T> {
    let reg = registry();
    let mut guard = reg.write().ok()?;
    Some(f(&mut guard))
}

/// `RB_SPACE` 指定的空间（没设或格式不对就是 `None`）。
fn requested_space() -> Option<SpaceId> {
    std::env::var("RB_SPACE")
        .ok()
        .and_then(|v| SpaceId::parse(&v))
}

/// 当前窗口所属的空间。
pub(crate) fn current_space() -> Option<SpaceId> {
    with_registry(|reg| reg.resolve_current(requested_space()))
}

/// 当前空间的领域模型（`core-ext` 的按空间状态 API 需要它）。
pub(crate) fn current_space_object() -> Option<core_space::Space> {
    with_registry(|reg| {
        let id = reg.resolve_current(requested_space());
        reg.get(id).and_then(|r| r.to_space())
    })
    .flatten()
}

/// 当前空间是不是无痕的（D8：无痕不写历史/表单/密码）。
pub(crate) fn current_is_ephemeral() -> bool {
    with_registry(|reg| {
        let space = reg.resolve_current(requested_space());
        reg.is_ephemeral(space)
    })
    .unwrap_or(false)
}

/// 全部空间 id（聚合视图用）。
pub(crate) fn all_spaces() -> Vec<SpaceId> {
    with_registry(|reg| reg.space_ids()).unwrap_or_default()
}

/// 空间的显示名（找不到就退回 id 前 8 位）。
pub(crate) fn space_name(space: SpaceId) -> String {
    with_registry(|reg| reg.name_of(space)).unwrap_or_else(|| space.to_string()[..8].to_string())
}

/// 空间的 ARGB 颜色（聚合视图里的色标）。
pub(crate) fn space_color(space: SpaceId) -> u32 {
    with_registry(|reg| reg.color_of(space)).unwrap_or(0xFF9A_A0A6)
}

/// 当前空间的代理配置（CEF 命令线注入用）。
pub(crate) fn current_proxy() -> Option<ProxyConfig> {
    with_registry(|reg| {
        let space = reg.resolve_current(requested_space());
        Some(reg.proxy_of(space))
    })
    .flatten()
}

/// 把某空间设为当前并**落盘**。
///
/// 空间切换走"受控重启"：CEF 的缓存/Cookie/代理都在启动时绑定，
/// 所以这里只负责改清单，真正的重建由 `cef_shell::switch_space` 完成。
pub(crate) fn set_current_space(space: SpaceId) -> Result<(), String> {
    let reg = registry();
    let mut guard = reg.write().map_err(|_| "空间清单锁被毒化".to_string())?;
    if guard.get(space).is_none() {
        return Err(format!("空间不存在：{space}"));
    }
    guard.set_current(space);
    guard.save()
}

/// 空间窗口的一行（纯数据，不含 CEF 对象）。
#[derive(Debug, Clone)]
pub struct SpaceRow {
    pub id: SpaceId,
    pub name: String,
    pub color: u32,
    pub ephemeral: bool,
    pub proxy: String,
    pub is_current: bool,
}

/// 给空间窗口的快照；第一行恒为当前空间，方便自动化断言。
pub(crate) fn rows() -> Vec<SpaceRow> {
    let current = current_space();
    let reg = registry();
    let Some(guard) = reg.read().ok() else {
        return Vec::new();
    };
    let mut out: Vec<SpaceRow> = guard
        .records()
        .iter()
        .filter_map(|r| {
            let id = r.space_id()?;
            Some(SpaceRow {
                id,
                name: r.name.clone(),
                color: r.color_argb(),
                ephemeral: r.ephemeral,
                proxy: r
                    .proxy
                    .server_value()
                    .unwrap_or_else(|| r.proxy.mode.clone()),
                is_current: Some(id) == current,
            })
        })
        .collect();
    if let Some(cur) = current {
        out.sort_by_key(|r| if r.id == cur { 0 } else { 1 });
    }
    out
}

/// 新建空间并落盘；颜色按现有数量轮转（`core-space` 的规则）。
pub(crate) fn create_space(name: &str, ephemeral: bool) -> Result<SpaceId, String> {
    let reg = registry();
    let mut guard = reg.write().map_err(|_| "空间清单锁被毒化".to_string())?;
    let rec = guard.create(name, ephemeral);
    guard.save()?;
    rec.space_id()
        .ok_or_else(|| "新建空间的 id 不合法".to_string())
}

/// 删除空间并落盘；当前空间不能被删（要先切到别的空间）。
pub(crate) fn remove_space(space: SpaceId) -> Result<(), String> {
    if current_space() == Some(space) {
        return Err("不能删除当前空间，请先切到别的空间".to_string());
    }
    let reg = registry();
    let mut guard = reg.write().map_err(|_| "空间清单锁被毒化".to_string())?;
    guard.remove(space)?;
    guard.save()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requested_space_parsing() {
        // 没设 RB_SPACE 时不该报错。
        let _ = requested_space();
    }
}
