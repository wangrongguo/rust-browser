//! 顶栏书签栏的数据源：全局唯一书签库（ADR-001）。
//!
//! # 为什么单独一个模块
//!
//! M1.10 之前，顶栏的书签是 `chrome_ui.rs` 里一个**内存数组**（`ITEMS`）：
//! 点 ☆ 会往里 push 一项，关掉进程就没了。这跟"书签全局单库"（ADR-001）
//! 的命题完全没关系——`core-bookmarks` 的落盘实现一行都没被 UI 用上。
//!
//! 这里把两者接起来：
//!
//! - 数据落盘：`global/bookmarks.json`（Chrome 的 `Bookmarks` schema，可双向兼容）；
//! - 原子写：`tmp → rename`，不会写出半截文件；
//! - 进程内单例 + 内存缓存：顶栏每次刷新栏都要读书签，缓存一下免得每次都碰磁盘。
//!
//! # 边界
//!
//! 本模块**只管数据**，不碰任何 CEF 对象。UI 的渲染在 `chrome_ui`，
//! 动作触发在 `cef_shell`。

use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use core_bookmarks::{
    BarItem, BookmarkError, BookmarkStore, BookmarksFile, FileBookmarkStore, ImportOptions,
    ImportReport,
};

/// 书签库服务。
pub struct BookmarkService {
    store: FileBookmarkStore,
    /// 内存缓存：顶栏刷新栏、地址变化查星标都会读书签，没必要每次都走磁盘。
    cache: RwLock<Option<BookmarksFile>>,
}

impl BookmarkService {
    /// 绑定到指定书签文件。
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            store: FileBookmarkStore::new(path),
            cache: RwLock::new(None),
        }
    }

    /// 打开全局书签库（`<数据目录>/global/bookmarks.json`）。
    pub fn open() -> Option<Self> {
        let paths = crate::appdata::app_paths()?;
        let svc = Self::new(paths.bookmarks_file());
        tracing::info!("书签库：{}", svc.path().display());
        Some(svc)
    }

    /// 书签文件路径（诊断/验收用）。
    pub fn path(&self) -> &Path {
        self.store.path()
    }

    /// 读整棵书签树（带缓存）。
    ///
    /// 文件不存在或坏了都退化成**空书签库**而不是报错：
    /// 书签坏了不该让浏览器打不开。
    fn file(&self) -> BookmarksFile {
        if let Some(f) = self.cache.read().ok().and_then(|c| c.clone()) {
            return f;
        }
        let file = match self.store.load() {
            Ok(f) => f,
            Err(e) => {
                tracing::error!("读取书签库失败（按空库处理）：{e}");
                BookmarksFile::empty()
            }
        };
        if let Ok(mut c) = self.cache.write() {
            *c = Some(file.clone());
        }
        file
    }

    /// 书签栏上要显示的项（`bookmark_bar` 根下的顶层节点）。
    pub fn bar_items(&self) -> Vec<BarItem> {
        self.file().bar_items()
    }

    /// 这个网址是否已收藏（任意层级）。
    pub fn has_url(&self, url: &str) -> bool {
        self.file().find_by_url(url).is_some()
    }

    /// 收藏：写到书签栏根下，返回新节点 id。
    pub fn add(&self, name: &str, url: &str) -> Result<String, BookmarkError> {
        let id = self.store.add(name, url)?;
        // `store.add` 自己读写了一遍文件，缓存得作废。
        self.invalidate();
        Ok(id)
    }

    /// 取消收藏：按节点 id 删除，返回是否真的删掉了。
    pub fn remove(&self, id: &str) -> Result<bool, BookmarkError> {
        let removed = self.store.remove(id)?;
        self.invalidate();
        Ok(removed)
    }

    /// 某个网址对应的节点 id（取消收藏时用它定位）。
    pub fn id_of_url(&self, url: &str) -> Option<String> {
        self.file().find_by_url(url).map(|n| n.id.clone())
    }

    /// 从 Chrome 书签文件导入（M2.1 导入向导）。
    ///
    /// 走 `core-bookmarks` 的导入器：解析 → 校验 → 重新编号 → 写入 → 重算 checksum。
    /// 导入完必须作废缓存，否则顶栏还显示旧数据。
    pub fn import_from_chrome(
        &self,
        source: &Path,
        options: &ImportOptions,
    ) -> Result<ImportReport, BookmarkError> {
        let report = core_bookmarks::import_from_chrome(source, self.path(), options)
            .map_err(|e| BookmarkError::Io(std::io::Error::other(e.to_string())))?;
        self.invalidate();
        Ok(report)
    }

    /// 校验落盘书签文件的 checksum 是否与内容一致。
    ///
    /// 返回 `Err` 时给出双方的值（文件里存的 vs 重算的）。
    pub fn verify_checksum(&self) -> Result<(), String> {
        let file = self.store.load().map_err(|e| e.to_string())?;
        core_bookmarks::verify_checksum(&file).map_err(|e| e.to_string())
    }

    /// 作废缓存（落盘后调用）。
    fn invalidate(&self) {
        if let Ok(mut c) = self.cache.write() {
            *c = None;
        }
    }
}

static SERVICE: OnceLock<Option<BookmarkService>> = OnceLock::new();

/// 进程内单例。拿不到数据目录时返回 `None`（顶栏退化成空书签栏）。
pub(crate) fn service() -> Option<&'static BookmarkService> {
    SERVICE.get_or_init(BookmarkService::open).as_ref()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_store(tag: &str) -> (BookmarkService, PathBuf) {
        let dir = std::env::temp_dir().join(format!("rb-bm-{tag}-{}", std::process::id()));
        let path = dir.join("global").join("bookmarks.json");
        (BookmarkService::new(&path), dir)
    }

    // 测试也遵守"app crate 内不出现 unwrap"的规矩（`scripts/m1-unwrap-audit.sh`
    // 扫的是整个 `crates/app/src`），所以这里用 `?` 提前返回而不是 unwrap。
    #[test]
    fn add_then_list_then_remove() -> Result<(), Box<dyn std::error::Error>> {
        let (svc, dir) = tmp_store("cycle");
        assert!(svc.bar_items().is_empty());
        assert!(!svc.has_url("https://example.com/"));

        let id = svc.add("示例", "https://example.com/")?;
        assert!(svc.has_url("https://example.com/"));
        assert_eq!(svc.bar_items().len(), 1);
        assert_eq!(svc.bar_items()[0].id, id);

        // 落盘了：重新开一个服务（走磁盘，不走缓存）也能读到。
        let reopened = BookmarkService::new(svc.path());
        assert_eq!(reopened.bar_items().len(), 1);
        assert!(reopened.has_url("https://example.com/"));

        assert!(svc.remove(&id)?);
        assert!(!svc.has_url("https://example.com/"));
        assert!(svc.bar_items().is_empty());

        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }

    #[test]
    fn survives_missing_file() {
        // 书签文件不存在时按空库处理，不能报错。
        let (svc, dir) = tmp_store("missing");
        assert!(svc.bar_items().is_empty());
        assert!(svc.id_of_url("https://x.example/").is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn cache_is_invalidated_after_add() -> Result<(), Box<dyn std::error::Error>> {
        let (svc, dir) = tmp_store("cache");
        svc.add("A", "https://a.example/")?;
        // 缓存不能是 add 之前那份空库。
        assert_eq!(svc.bar_items().len(), 1);
        assert_eq!(svc.bar_items()[0].name, "A");
        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }
}
