//! 全局唯一书签库（ADR-001）。
//!
//! 关键约束：
//! - 书签**全局唯一**，`Bookmark` 结构**不带 `space` 字段**；
//! - 直接使用 Chrome 的 `Bookmarks` JSON schema，保证双向兼容（报告 §6.1）；
//! - 不依赖 CEF，可纯单测。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub mod checksum;
pub mod import;

pub use checksum::{apply_checksum, compute_checksum, verify_checksum, ChecksumMismatch};
pub use import::{
    default_chrome_bookmarks_path, import_from_chrome, ImportError, ImportOptions, ImportReport,
    ImportStrategy,
};

/// Chrome `Bookmarks` 文件的根对象。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookmarksFile {
    /// Chrome 的完整性校验值。算法需在 M2 用真实文件反推确认，当前只透传不校验。
    #[serde(default)]
    pub checksum: String,
    #[serde(default)]
    pub version: u32,
    pub roots: Roots,
}

impl BookmarksFile {
    /// 新建一个空树，结构与 Chrome 首次启动时一致。
    pub fn empty() -> Self {
        Self {
            checksum: String::new(),
            version: 1,
            roots: Roots::default(),
        }
    }

    /// 全部 URL 节点数（导入/导出验收用）。
    pub fn url_count(&self) -> usize {
        self.roots.iter_folders().map(|f| f.url_count()).sum()
    }

    /// 平坦列表：遍历顺序为 书签栏 → 其他 → 移动设备。
    pub fn flatten(&self) -> Vec<FlatBookmark> {
        let mut out = Vec::new();
        for folder in self.roots.iter_folders() {
            folder.collect(&mut Vec::new(), &mut out);
        }
        out
    }

    /// 书签栏上显示的项：**只取 `bookmark_bar` 的直接子节点**。
    ///
    /// Chrome 的书签栏就是这么显示的——栏里放的是书签栏根下的顶层项
    /// （文件夹或单个网址），文件夹内部的网址不直接出现在栏上。
    pub fn bar_items(&self) -> Vec<BarItem> {
        self.roots
            .bookmark_bar
            .children
            .iter()
            .map(|n| BarItem {
                id: n.id.clone(),
                name: n.name.clone(),
                url: n.url.clone(),
                is_folder: n.is_folder(),
            })
            .collect()
    }

    /// 找一个网址节点（任意层级，按 URL 精确匹配）。
    ///
    /// 收藏前去重、取消收藏时定位节点，都靠它。
    pub fn find_by_url(&self, url: &str) -> Option<&Node> {
        fn walk<'a>(node: &'a Node, url: &str) -> Option<&'a Node> {
            if !node.is_folder() && node.url.as_deref() == Some(url) {
                return Some(node);
            }
            node.children.iter().find_map(|c| walk(c, url))
        }
        self.roots.iter_folders().find_map(|f| walk(f, url))
    }

    /// 按节点 id 删除（返回是否真的删掉了）。
    ///
    /// 递归整棵树：文件夹里的书签也要能删。
    pub fn remove_by_id(&mut self, id: &str) -> bool {
        fn prune(node: &mut Node, id: &str) -> bool {
            let before = node.children.len();
            node.children.retain(|c| c.id != id);
            if node.children.len() != before {
                return true;
            }
            node.children.iter_mut().any(|c| prune(c, id))
        }
        let roots = &mut self.roots;
        let mut hit = false;
        for root in [&mut roots.bookmark_bar, &mut roots.other, &mut roots.synced] {
            if prune(root, id) {
                hit = true;
            }
        }
        hit
    }
}

/// 书签栏上的一项。
///
/// Chrome 的书签栏只放 `bookmark_bar` 根下的**顶层**节点：文件夹或单个网址。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarItem {
    /// 节点 id（字符串）。UI 用它做按钮的视图 id，点击时反查节点。
    pub id: String,
    /// 显示名。
    pub name: String,
    /// 网址；文件夹为 `None`。
    pub url: Option<String>,
    /// 是不是文件夹。
    pub is_folder: bool,
}

/// Chrome 的三个根文件夹。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Roots {
    /// 书签栏。Chrome 在某些版本里字段名仍是 `bookmark_bar`。
    pub bookmark_bar: Node,
    pub other: Node,
    /// 移动端书签；Chrome 早期版本无此节点，故默认空文件夹。
    #[serde(default = "Node::empty_synced")]
    pub synced: Node,
}

impl Default for Roots {
    fn default() -> Self {
        Self {
            bookmark_bar: Node::folder("1", "书签栏", "bookmark_bar"),
            other: Node::folder("2", "其他书签", "other"),
            synced: Node::empty_synced(),
        }
    }
}

impl Roots {
    fn iter_folders(&self) -> impl Iterator<Item = &Node> {
        [&self.bookmark_bar, &self.other, &self.synced].into_iter()
    }
}

/// 一个节点：URL 或文件夹。
#[derive(Debug, Clone, Deserialize)]
pub struct Node {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub guid: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: NodeKind,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub date_added: String,
    #[serde(default)]
    pub date_modified: String,
    /// 子节点列表。
    ///
    /// **文件夹节点必须始终写出**（哪怕是空数组）：Chrome 的 schema 里
    /// 文件夹节点的 `children` 是必填字段，省略它会让 Chrome 解析时认为
    /// 文件不完整（M2.1 实测：空 `other`/`synced` 根缺 `children` → 结构告警）。
    ///
    /// URL 节点则**不该**有 `children`（Chrome 自己写出来的 URL 节点就没有）。
    /// 所以序列化时要按节点类型分别处理，见本结构体的 `Serialize` 实现。
    #[serde(default)]
    pub children: Vec<Node>,
}

/// 节点的序列化：文件夹带 `children`，URL 节点不带。
///
/// 为什么不用 `skip_serializing_if`：`children` 该不该写取决于**节点类型**，
/// 不是取决于数组空不空——空的文件夹也要写 `[]`（Chrome 的 schema 如此）。
/// 所以按类型分两支手写字段。
impl Serialize for Node {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        match self.kind {
            NodeKind::Folder => {
                let mut s = serializer.serialize_struct("Node", 8)?;
                s.serialize_field("type", "folder")?;
                s.serialize_field("id", &self.id)?;
                s.serialize_field("guid", &self.guid)?;
                s.serialize_field("name", &self.name)?;
                if let Some(u) = &self.url {
                    s.serialize_field("url", u)?;
                }
                s.serialize_field("date_added", &self.date_added)?;
                s.serialize_field("date_modified", &self.date_modified)?;
                s.serialize_field("children", &self.children)?;
                s.end()
            }
            NodeKind::Url => {
                let mut s = serializer.serialize_struct("Node", 7)?;
                s.serialize_field("type", "url")?;
                s.serialize_field("id", &self.id)?;
                s.serialize_field("guid", &self.guid)?;
                s.serialize_field("name", &self.name)?;
                if let Some(u) = &self.url {
                    s.serialize_field("url", u)?;
                }
                s.serialize_field("date_added", &self.date_added)?;
                s.serialize_field("date_modified", &self.date_modified)?;
                s.end()
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeKind {
    Url,
    Folder,
}

impl Node {
    pub fn folder(id: &str, name: &str, guid: &str) -> Self {
        Self {
            id: id.to_string(),
            guid: guid.to_string(),
            name: name.to_string(),
            kind: NodeKind::Folder,
            url: None,
            date_added: "0".to_string(),
            date_modified: "0".to_string(),
            children: Vec::new(),
        }
    }

    fn empty_synced() -> Self {
        Self {
            id: "3".to_string(),
            guid: "synced".to_string(),
            name: "移动设备书签".to_string(),
            kind: NodeKind::Folder,
            url: None,
            date_added: "0".to_string(),
            date_modified: "0".to_string(),
            children: Vec::new(),
        }
    }

    pub fn is_folder(&self) -> bool {
        self.kind == NodeKind::Folder
    }

    fn url_count(&self) -> usize {
        self.children
            .iter()
            .map(|c| if c.is_folder() { c.url_count() } else { 1 })
            .sum()
    }

    fn collect(&self, path: &mut Vec<String>, out: &mut Vec<FlatBookmark>) {
        if self.is_folder() {
            path.push(self.name.clone());
            for child in &self.children {
                child.collect(path, out);
            }
            path.pop();
        } else if let Some(url) = &self.url {
            out.push(FlatBookmark {
                name: self.name.clone(),
                url: url.clone(),
                folder_path: path.clone(),
            });
        }
    }
}

/// 供 UI 使用的平坦视图（没有 space 字段，ADR-001）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatBookmark {
    pub name: String,
    pub url: String,
    pub folder_path: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum BookmarkError {
    #[error("读写书签文件失败：{0}")]
    Io(#[from] std::io::Error),
    #[error("书签 JSON 结构无效：{0}")]
    Json(#[from] serde_json::Error),
    #[error("URL 为空")]
    EmptyUrl,
}

/// 书签存储契约。真实实现是 `global/bookmarks.json` 单文件。
pub trait BookmarkStore: Send + Sync {
    fn load(&self) -> Result<BookmarksFile, BookmarkError>;
    fn save(&self, file: &BookmarksFile) -> Result<(), BookmarkError>;
    /// 新增到书签栏根下；返回新增节点的 id。
    fn add(&self, name: &str, url: &str) -> Result<String, BookmarkError>;
    /// 按节点 id 删除；返回是否真的删掉了（id 不存在返回 `false`）。
    fn remove(&self, id: &str) -> Result<bool, BookmarkError>;
}

/// 单文件实现（`global/bookmarks.json`）。
#[derive(Debug, Clone)]
pub struct FileBookmarkStore {
    path: PathBuf,
}

impl FileBookmarkStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl BookmarkStore for FileBookmarkStore {
    fn load(&self) -> Result<BookmarksFile, BookmarkError> {
        if !self.path.exists() {
            return Ok(BookmarksFile::empty());
        }
        let raw = std::fs::read_to_string(&self.path)?;
        Ok(serde_json::from_str(&raw)?)
    }

    fn save(&self, file: &BookmarksFile) -> Result<(), BookmarkError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // **落盘前重算 checksum**：Chromium 打开书签文件时会核对它，
        // 对不上就认为文件被外部改坏（Chrome 侧表现为"书签丢失"）。
        // 收藏/取消收藏都会走到这里，所以重算必须在这一层，不能靠调用方记得做。
        let mut to_write = file.clone();
        checksum::apply_checksum(&mut to_write);
        let json = serde_json::to_string_pretty(&to_write)?;
        // 先写临时文件再 rename：避免半截文件损坏唯一副本（报告 §9.2 的教训）。
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    fn add(&self, name: &str, url: &str) -> Result<String, BookmarkError> {
        if url.trim().is_empty() {
            return Err(BookmarkError::EmptyUrl);
        }
        let mut file = self.load()?;
        let next_id = next_node_id(&file);
        file.roots.bookmark_bar.children.push(Node {
            id: next_id.clone(),
            guid: new_guid(),
            name: name.to_string(),
            kind: NodeKind::Url,
            url: Some(url.to_string()),
            date_added: "0".to_string(),
            date_modified: "0".to_string(),
            children: Vec::new(),
        });
        // TODO(M2): 重算 checksum。Chrome 的算法需用真实文件反推验证，不得凭猜实现。
        self.save(&file)?;
        Ok(next_id)
    }

    fn remove(&self, id: &str) -> Result<bool, BookmarkError> {
        let mut file = self.load()?;
        let removed = file.remove_by_id(id);
        if removed {
            self.save(&file)?;
        }
        Ok(removed)
    }
}

/// 新节点 id：整棵树里最大的数字 id + 1。
///
/// 不能用 `url_count() + 1000`：删过书签之后计数会倒退，
/// 会跟已有节点的 id 撞上（撞了之后 UI 用 id 反查节点就会指错）。
fn next_node_id(file: &BookmarksFile) -> String {
    fn scan(node: &Node, max: &mut u64) {
        if let Ok(n) = node.id.parse::<u64>() {
            if n > *max {
                *max = n;
            }
        }
        for c in &node.children {
            scan(c, max);
        }
    }
    let mut max = 0u64;
    for folder in [
        &file.roots.bookmark_bar,
        &file.roots.other,
        &file.roots.synced,
    ] {
        scan(folder, &mut max);
    }
    (max + 1).to_string()
}

/// 新节点的 guid：32 位十六进制，Chrome 同形。
///
/// 不引入 uuid 依赖：这里只需要"同一批新增项之间不重复"，
/// 用纳秒时间戳 + 进程号已经足够。
fn new_guid() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!("{:016x}{:016x}", nanos, std::process::id() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
      "checksum": "abc",
      "roots": {
        "bookmark_bar": {
          "children": [
            {"date_added":"13300000000000000","guid":"g1","id":"5","name":"Rust","type":"url","url":"https://www.rust-lang.org/"},
            {"children":[
              {"date_added":"13300000000000001","guid":"g2","id":"7","name":"CEF","type":"url","url":"https://cef-builds.spotifycdn.com/"}
            ],"date_added":"13300000000000002","guid":"g3","id":"6","name":"资料","type":"folder"}
          ],
          "date_added":"0","date_modified":"0","guid":"bookmark_bar","id":"1","name":"书签栏","type":"folder"
        },
        "other": {"children":[],"date_added":"0","date_modified":"0","guid":"other","id":"2","name":"其他书签","type":"folder"}
      },
      "version": 1
    }"#;

    #[test]
    fn parses_chrome_schema() {
        let file: BookmarksFile = serde_json::from_str(SAMPLE).unwrap();
        assert_eq!(file.url_count(), 2);
        assert_eq!(file.version, 1);
        // 无 synced 节点时应补空文件夹，而不是解析失败
        assert!(file.roots.synced.is_folder());
    }

    #[test]
    fn flattens_with_folder_path() {
        let file: BookmarksFile = serde_json::from_str(SAMPLE).unwrap();
        let flat = file.flatten();
        assert_eq!(flat.len(), 2);
        assert_eq!(flat[0].folder_path, vec!["书签栏".to_string()]);
        assert_eq!(
            flat[1].folder_path,
            vec!["书签栏".to_string(), "资料".to_string()]
        );
    }

    #[test]
    fn roundtrips_through_disk() {
        let dir = std::env::temp_dir().join(format!("bm-test-{}", std::process::id()));
        let path = dir.join("bookmarks.json");
        let store = FileBookmarkStore::new(&path);

        let empty = store.load().unwrap();
        assert_eq!(empty.url_count(), 0);

        store.add("示例", "https://example.com/").unwrap();
        assert_eq!(store.load().unwrap().url_count(), 1);

        // 输入文件应仍是合法 JSON（Chrome 能读）
        let raw = std::fs::read_to_string(&path).unwrap();
        let reparsed: BookmarksFile = serde_json::from_str(&raw).unwrap();
        assert_eq!(reparsed.url_count(), 1);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rejects_empty_url() {
        let dir = std::env::temp_dir().join(format!("bm-empty-{}", std::process::id()));
        let store = FileBookmarkStore::new(dir.join("bookmarks.json"));
        assert!(matches!(store.add("x", "  "), Err(BookmarkError::EmptyUrl)));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn bar_items_are_top_level_only() {
        // Chrome 的书签栏只显示 bookmark_bar 的直接子节点。
        let file: BookmarksFile = serde_json::from_str(SAMPLE).unwrap();
        let bar = file.bar_items();
        assert_eq!(bar.len(), 2);
        assert_eq!(bar[0].name, "Rust");
        assert_eq!(bar[0].url.as_deref(), Some("https://www.rust-lang.org/"));
        assert!(!bar[0].is_folder);
        // 第二项是文件夹，url 为空。
        assert_eq!(bar[1].name, "资料");
        assert!(bar[1].is_folder);
        assert!(bar[1].url.is_none());
    }

    #[test]
    fn finds_node_by_url() {
        let file: BookmarksFile = serde_json::from_str(SAMPLE).unwrap();
        let hit = file
            .find_by_url("https://cef-builds.spotifycdn.com/")
            .unwrap();
        assert_eq!(hit.name, "CEF");
        // 文件夹里的网址也能找到（收藏去重要跨层级）。
        assert_eq!(hit.id, "7");
        assert!(file.find_by_url("https://not-there/").is_none());
    }

    #[test]
    fn removes_node_by_id() {
        let mut file: BookmarksFile = serde_json::from_str(SAMPLE).unwrap();
        // 删文件夹里的节点也要能删。
        assert!(file.remove_by_id("7"));
        assert_eq!(file.url_count(), 1);
        assert!(file
            .find_by_url("https://cef-builds.spotifycdn.com/")
            .is_none());
        // 删不存在的 id 返回 false。
        assert!(!file.remove_by_id("999"));
    }

    #[test]
    fn ids_stay_unique_after_removal() {
        // 回归：旧实现用 `url_count()+1000` 分配 id，删过书签后会撞车。
        let dir = std::env::temp_dir().join(format!("bm-ids-{}", std::process::id()));
        let store = FileBookmarkStore::new(dir.join("bookmarks.json"));

        let a = store.add("A", "https://a.example/").unwrap();
        let b = store.add("B", "https://b.example/").unwrap();
        assert_ne!(a, b);

        // 删掉中间的，再加一个：新 id 不能等于还活着的那一个。
        assert!(store.remove(&a).unwrap());
        let c = store.add("C", "https://c.example/").unwrap();
        assert_ne!(c, b);
        assert_ne!(c, a);

        let file = store.load().unwrap();
        let ids: Vec<String> = file.bar_items().into_iter().map(|i| i.id).collect();
        let mut uniq = ids.clone();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(ids.len(), uniq.len(), "书签 id 必须唯一：{ids:?}");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn remove_returns_false_for_unknown_id() {
        let dir = std::env::temp_dir().join(format!("bm-rm-{}", std::process::id()));
        let store = FileBookmarkStore::new(dir.join("bookmarks.json"));
        store.add("A", "https://a.example/").unwrap();
        assert!(!store.remove("does-not-exist").unwrap());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 回归：空文件夹也必须写出 `children`。
    ///
    /// M2.1 实测踩到的坑：`children` 之前带 `skip_serializing_if = "Vec::is_empty"`，
    /// 于是空的 `other` / `synced` 根节点序列化出来没有 `children` 字段。
    /// Chrome 的 schema 里文件夹节点的 `children` 是**必填**的，
    /// 缺了它就是"结构不完整"——这正是 M2 DoD「Chrome 侧无告警」要卡的东西。
    #[test]
    fn folders_always_serialize_children() {
        let file = BookmarksFile::empty();
        let json = serde_json::to_string(&file).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        for root in ["bookmark_bar", "other", "synced"] {
            let node = &v["roots"][root];
            assert_eq!(node["type"], "folder", "{root} 应该是 folder");
            assert!(
                node.get("children").is_some(),
                "{root} 是文件夹，必须写出 children 字段（哪怕是空数组）"
            );
            assert_eq!(
                node["children"].as_array().map(|a| a.len()),
                Some(0),
                "{root} 的 children 应该是空数组"
            );
        }
    }

    /// 回归：URL 节点**不该**有 `children`（Chrome 自己写出来的就没有）。
    #[test]
    fn url_nodes_have_no_children_field() {
        let dir = std::env::temp_dir().join(format!("bm-shape-{}", std::process::id()));
        let store = FileBookmarkStore::new(dir.join("bookmarks.json"));
        store.add("示例", "https://example.com/").unwrap();
        let raw = std::fs::read_to_string(dir.join("bookmarks.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let url_node = &v["roots"]["bookmark_bar"]["children"][0];
        assert_eq!(url_node["type"], "url");
        assert!(
            url_node.get("children").is_none(),
            "URL 节点不应有 children 字段：{url_node}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
