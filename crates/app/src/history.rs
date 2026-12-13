//! 历史服务：**按空间落库**（ADR-002）的运行时封装。
//!
//! # 分工
//!
//! - `core-history`：落库层（一空间一库、`visits.space_id` 冗余列、聚合只读）。
//!   本模块**不含任何 SQL**，只做"空间 id ↔ 库路径"的映射与缓存。
//! - `spaces`（同目录）：空间清单，提供空间 id、名字、颜色、无痕标记。
//!
//! # 无痕空间不写历史（D8）
//!
//! 无痕空间的承诺是"不留痕"。所以这里在**写入前**就拦掉无痕空间，
//! 而不是"先写了再删"——后者会留下 SQLite 的空闲页与 WAL 痕迹。
//!
//! # 哪些网址不记
//!
//! 浏览器内部页面（`about:` / `chrome://` / `devtools://` / `chrome-error://`）
//! 不写历史：它们不是"访问过的网站"，写进去只会污染历史列表。
//! `file://` 与 `http(s)://` 都记。

use std::sync::{OnceLock, RwLock};

use bridge::SpaceId;
use core_history::{HistoryError, HistorySet, Visit};

/// 历史服务。
pub struct HistoryService {
    paths: platform::AppPaths,
    inner: RwLock<Inner>,
}

struct Inner {
    /// 已打开的空间库集合（"全部历史"的聚合源）。
    set: HistorySet,
    /// `set` 覆盖了哪些空间。
    spaces: Vec<SpaceId>,
}

impl HistoryService {
    /// 按当前空间清单打开所有历史库。
    pub fn open() -> Option<Self> {
        let paths = crate::appdata::app_paths()?;
        let spaces = crate::spaces::all_spaces();
        let set = build_set(&paths, &spaces).ok()?;
        Some(Self {
            paths,
            inner: RwLock::new(Inner { set, spaces }),
        })
    }

    /// 确保目标空间的历史库已打开（空间是运行时才有的，缓存要能扩）。
    fn ensure_spaces(&self, wanted: &[SpaceId]) -> Result<(), HistoryError> {
        let mut inner = self
            .inner
            .write()
            .ok()
            .ok_or_else(|| HistoryError::Io(std::io::Error::other("历史服务锁被毒化")))?;
        if wanted.iter().all(|s| inner.spaces.contains(s)) {
            return Ok(());
        }
        let mut all = inner.spaces.clone();
        for s in wanted {
            if !all.contains(s) {
                all.push(*s);
            }
        }
        let set = build_set(&self.paths, &all)?;
        inner.set = set;
        inner.spaces = all;
        Ok(())
    }

    /// 记录一次访问（空间必须已登记）。
    pub fn record(&self, space: SpaceId, url: &str, title: &str) -> Result<Visit, HistoryError> {
        self.ensure_spaces(&[space])?;
        let inner = self
            .inner
            .read()
            .ok()
            .ok_or_else(|| HistoryError::Io(std::io::Error::other("历史服务锁被毒化")))?;
        inner.set.record(space, url, title, core_history::now_ms())
    }

    /// 某个空间的历史。
    pub fn list(&self, space: SpaceId, limit: usize) -> Result<Vec<Visit>, HistoryError> {
        self.ensure_spaces(&[space])?;
        let inner = self
            .inner
            .read()
            .ok()
            .ok_or_else(|| HistoryError::Io(std::io::Error::other("历史服务锁被毒化")))?;
        inner.set.list(space, limit)
    }

    /// **"全部历史"聚合视图**：跨空间合并（只读，不写全局库）。
    pub fn all(&self, limit: usize) -> Result<Vec<Visit>, HistoryError> {
        let wanted = crate::spaces::all_spaces();
        self.ensure_spaces(&wanted)?;
        let inner = self
            .inner
            .read()
            .ok()
            .ok_or_else(|| HistoryError::Io(std::io::Error::other("历史服务锁被毒化")))?;
        inner.set.all(limit)
    }

    /// 只改标题（页面标题常常在加载完成后才到，不该因此新增一条访问）。
    pub fn update_title(&self, space: SpaceId, url: &str, title: &str) -> Result<(), HistoryError> {
        self.ensure_spaces(&[space])?;
        let inner = self
            .inner
            .read()
            .ok()
            .ok_or_else(|| HistoryError::Io(std::io::Error::other("历史服务锁被毒化")))?;
        let db = inner
            .set
            .db(space)
            .ok_or(HistoryError::SpaceNotFound(space))?;
        db.update_title(url, title)
    }
}

/// 按空间清单打开历史库集合。
fn build_set(paths: &platform::AppPaths, spaces: &[SpaceId]) -> Result<HistorySet, HistoryError> {
    let entries: Vec<(SpaceId, std::path::PathBuf)> = spaces
        .iter()
        .map(|s| (*s, paths.space_history_db(*s)))
        .collect();
    HistorySet::open(&entries)
}

static SERVICE: OnceLock<Option<HistoryService>> = OnceLock::new();

/// 进程内单例。拿不到数据目录时返回 `None`（历史功能退化成"没有历史"）。
pub(crate) fn service() -> Option<&'static HistoryService> {
    SERVICE.get_or_init(HistoryService::open).as_ref()
}

/// 当前时间（Unix 毫秒）。
pub(crate) fn now_ms() -> i64 {
    core_history::now_ms()
}

/// 相对时间（"刚刚" / "3 分钟前" / "2 天前"）。
///
/// 格式规则在 `core-history` 里（CLI 与 GUI 共用一份，免得两处算出不一样的说法）。
pub(crate) fn relative_time(now_ms: i64, then_ms: i64) -> String {
    core_history::format_relative_time(now_ms, then_ms)
}

/// 这个网址要不要记进历史。
///
/// 浏览器内部页面（`about:` / `chrome://` / `devtools://` / `chrome-error://`）
/// 不记：它们不是"访问过的网站"。
pub fn is_recordable(url: &str) -> bool {
    let u = url.trim().to_ascii_lowercase();
    if u.is_empty() {
        return false;
    }
    !u.starts_with("about:")
        && !u.starts_with("chrome://")
        && !u.starts_with("chrome-error:")
        && !u.starts_with("devtools://")
        && !u.starts_with("javascript:")
}

/// 记录一次访问（自动带上当前空间；无痕空间直接跳过）。
pub(crate) fn record_visit(url: &str, title: &str) {
    if !is_recordable(url) {
        return;
    }
    let Some(space) = crate::spaces::current_space() else {
        tracing::warn!("历史：拿不到当前空间，跳过记录");
        return;
    };
    if crate::spaces::current_is_ephemeral() {
        tracing::debug!("历史：无痕空间不写历史（D8）");
        return;
    }
    let Some(svc) = service() else {
        tracing::warn!("历史：拿不到历史服务，跳过记录");
        return;
    };
    match svc.record(space, url, title) {
        Ok(v) => tracing::info!("历史：已记录 {}（空间 {}）", v.url, v.space),
        Err(e) => tracing::error!("历史：记录失败：{e}"),
    }
}

/// 补写页面标题（标题常常在加载完成后才到；不新增访问记录）。
pub(crate) fn update_visit_title(url: &str, title: &str) {
    if !is_recordable(url) || title.trim().is_empty() {
        return;
    }
    let Some(space) = crate::spaces::current_space() else {
        return;
    };
    if crate::spaces::current_is_ephemeral() {
        return;
    }
    let Some(svc) = service() else {
        return;
    };
    if let Err(e) = svc.update_title(space, url, title) {
        tracing::debug!("历史：补写标题失败（忽略）：{e}");
    }
}

/// 某个空间的历史记录（UI 用）。
pub(crate) fn list_for_space(space: SpaceId, limit: usize) -> Vec<Visit> {
    match service() {
        Some(svc) => svc.list(space, limit).unwrap_or_default(),
        None => Vec::new(),
    }
}

/// "全部历史"聚合（UI 用）。
pub(crate) fn all_visits(limit: usize) -> Vec<Visit> {
    match service() {
        Some(svc) => svc.all(limit).unwrap_or_default(),
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_pages_are_not_recordable() {
        assert!(!is_recordable("about:blank"));
        assert!(!is_recordable("chrome://version"));
        assert!(!is_recordable("devtools://devtools/x"));
        assert!(!is_recordable("chrome-error://chromewebdata/"));
        assert!(!is_recordable(""));
        assert!(is_recordable("https://example.com/"));
        assert!(is_recordable("file:///tmp/a.html"));
    }
}
