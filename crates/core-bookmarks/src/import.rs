//! Chrome 书签导入向导（开发文档 §9 M2）。
//!
//! # 做什么
//!
//! 把 Chrome 的 `Bookmarks` 文件（`~/Library/Application Support/Google/Chrome/
//! Default/Bookmarks` 等）导入本产品的**全局单库**（ADR-001）。
//!
//! # 为什么要"向导"而不是"直接拷文件"
//!
//! 因为 Chrome 的书签文件里有本产品**不认的字段**（`date_last_used`、
//! `meta_info`、同步相关节点），而且 `guid` 是 Chrome 生成的 UUID 风格、
//! `id` 是 Chrome 自己的编号体系。直接拷过去会带来两个问题：
//!
//! 1. **id 撞车**：Chrome 的 id 与本产品已分配的可能重复（两边都从 1 开始数）。
//! 2. **checksum 对不上**：拷过来的是 Chrome 的 checksum，而本产品一旦增删
//!    书签就必须重算——不重算的话 Chrome 打开会报"文件已损坏"。
//!
//! 所以导入是"**读 → 校验 → 重新编号 → 写入 → 重算 checksum**"五步，
//! 产出的文件既满足本产品的一致性要求，也满足 Chrome 的校验要求。
//!
//! # 导入策略
//!
//! - [`ImportStrategy::Merge`]：按 URL 去重，**只补**本产品没有的条目，
//!   已有的保持不动（用户自己收藏的不被覆盖）。默认。
//! - [`ImportStrategy::Replace`]：清空现有书签栏，整份替换。
//!
//! # 不做什么
//!
//! - 不同步 `guid`：重新生成本产品风格的 guid（Chrome 的 guid 只在它自己的
//!   同步体系里有意义）。
//! - 不保留 `date_added`：Chrome 用的是 WebKit 微秒时间戳，本产品目前不消费
//!   这个字段（显示为 "0"）。保留它反而会让"重算 checksum"以外的东西出错。
//!
//! # 与 M1.10 的关系
//!
//! M1.10 把顶栏书签栏换成了真实单库；本模块是那套单库的**入口**：
//! 之前书签只能由用户手点 ☆ 产生，现在可以把 Chrome 里的存量搬进来。

use std::collections::HashSet;
use std::path::Path;

use crate::checksum::{apply_checksum, verify_checksum};
use crate::{BookmarksFile, Node, NodeKind};

/// 导入策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportStrategy {
    /// 合并：只补本产品没有的 URL，已有的保留用户自己的版本。
    Merge,
    /// 替换：清空书签栏后整份导入。
    Replace,
}

/// 导入结果统计。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// 导入的 URL 条数。
    pub imported_urls: usize,
    /// 导入的文件夹数。
    pub imported_folders: usize,
    /// 因 URL 已存在而跳过的条数（合并策略）。
    pub skipped_duplicates: usize,
    /// 源文件里被跳过的非法节点（无 URL 的 url 节点等）。
    pub skipped_invalid: usize,
    /// 源文件的 checksum 是否校验通过（`None` 表示源文件没有 checksum 字段）。
    pub source_checksum_ok: Option<bool>,
}

impl ImportReport {
    /// 有没有真的导入东西。
    pub fn imported_any(&self) -> bool {
        self.imported_urls > 0 || self.imported_folders > 0
    }
}

/// 导入错误。
#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("读取书签文件失败：{0}")]
    Io(#[from] std::io::Error),
    #[error("书签 JSON 结构无效：{0}")]
    Json(#[from] serde_json::Error),
    #[error("源文件不是有效的 Chrome 书签文件：{0}")]
    Invalid(String),
}

/// 导入器的配置。
#[derive(Debug, Clone)]
pub struct ImportOptions {
    /// 导入策略。
    pub strategy: ImportStrategy,
    /// 导入到哪个文件夹下（`bookmark_bar` 根）。
    ///
    /// `None` 表示直接放在书签栏根下（Chrome 的行为）。
    /// `Some(name)` 会在书签栏下建一个同名文件夹再放进去。
    pub folder_name: Option<String>,
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            strategy: ImportStrategy::Merge,
            folder_name: None,
        }
    }
}

/// 从 Chrome 书签文件导入到本产品单库。
///
/// `source` 是 Chrome 的 `Bookmarks` 文件路径，`target` 是本产品的单库。
/// 导入完成后 `target` 里的 checksum 已被重算并写对。
pub fn import_from_chrome(
    source: &Path,
    target: &Path,
    options: &ImportOptions,
) -> Result<ImportReport, ImportError> {
    let raw = std::fs::read_to_string(source)?;
    let src: BookmarksFile = serde_json::from_str(&raw)?;

    // 源文件 checksum 先校验一遍：不一致说明文件被外部改过，
    // 导入的内容可能已经"半损坏"，但**不阻断**导入——用户要的是把书签捞回来。
    let source_checksum_ok = if src.checksum.is_empty() {
        None
    } else {
        Some(verify_checksum(&src).is_ok())
    };

    let mut dst = read_or_empty(target)?;
    let mut report = ImportReport {
        source_checksum_ok,
        ..Default::default()
    };

    // 目标里已有的 URL（合并策略用来去重）。
    let mut existing: HashSet<String> = dst.flatten().into_iter().map(|f| f.url).collect();

    // 替换策略：目标会被清空，"重复"这个概念不成立。
    if options.strategy == ImportStrategy::Replace {
        report.skipped_duplicates = 0;
    }

    // 新节点的 id 从目标树的下一个可用 id 开始算。
    let mut next_id = next_node_id(&dst);

    // 目标容器：书签栏根，或者它下面的一个新文件夹。
    //
    // 先把导入结果攒在一个临时 Vec 里，最后再挂到目标位置上——
    // 这样 Replace 策略（要先清空书签栏）与 Merge 策略走同一条路径，
    // 不用在借用规则上绕。
    let mut imported: Vec<Node> = Vec::new();

    // 源里要导入的树：书签栏 + 其他书签（移动设备书签通常为空，也一并带上）。
    let sources = [&src.roots.bookmark_bar, &src.roots.other, &src.roots.synced];
    for src_root in sources {
        for child in &src_root.children {
            import_node(
                child,
                &mut imported,
                &mut next_id,
                &mut existing,
                &mut report,
                options.strategy,
            );
        }
    }

    match &options.folder_name {
        Some(name) => {
            // 建一个文件夹，把导入的东西全放进去。
            let folder = Node {
                id: next_id.clone(),
                guid: new_guid(),
                name: name.clone(),
                kind: NodeKind::Folder,
                url: None,
                date_added: "0".to_string(),
                date_modified: "0".to_string(),
                children: imported,
            };
            if options.strategy == ImportStrategy::Replace {
                dst.roots.bookmark_bar.children.clear();
            }
            dst.roots.bookmark_bar.children.push(folder);
        }
        None => {
            if options.strategy == ImportStrategy::Replace {
                // 替换：清空书签栏（保留 other/synced），再放导入的东西。
                dst.roots.bookmark_bar.children.clear();
            }
            dst.roots.bookmark_bar.children.extend(imported);
        }
    }

    // 重算 checksum：落盘前必须与内容一致（Chrome 侧无告警的前提）。
    apply_checksum(&mut dst);
    write_atomic(target, &dst)?;
    Ok(report)
}

/// 递归导入一个节点。
fn import_node(
    node: &Node,
    out: &mut Vec<Node>,
    next_id: &mut String,
    existing: &mut HashSet<String>,
    report: &mut ImportReport,
    strategy: ImportStrategy,
) {
    if node.is_folder() {
        let mut folder = Node {
            id: next_id.clone(),
            guid: new_guid(),
            name: node.name.clone(),
            kind: NodeKind::Folder,
            url: None,
            date_added: "0".to_string(),
            date_modified: "0".to_string(),
            children: Vec::new(),
        };
        *next_id = bump_id(next_id);
        for child in &node.children {
            import_node(
                child,
                &mut folder.children,
                next_id,
                existing,
                report,
                strategy,
            );
        }
        report.imported_folders += 1;
        out.push(folder);
        return;
    }

    // URL 节点：没有 URL 的直接跳过（Chrome 的 schema 允许这种残缺节点）。
    let Some(url) = node.url.as_deref().filter(|u| !u.trim().is_empty()) else {
        report.skipped_invalid += 1;
        return;
    };
    if strategy == ImportStrategy::Merge && existing.contains(url) {
        report.skipped_duplicates += 1;
        return;
    }
    existing.insert(url.to_string());
    out.push(Node {
        id: next_id.clone(),
        guid: new_guid(),
        name: node.name.clone(),
        kind: NodeKind::Url,
        url: Some(url.to_string()),
        date_added: "0".to_string(),
        date_modified: "0".to_string(),
        children: Vec::new(),
    });
    *next_id = bump_id(next_id);
    report.imported_urls += 1;
}

/// 目标文件不存在 → 按空库处理；存在但坏了 → 备份后按空库处理。
fn read_or_empty(path: &Path) -> Result<BookmarksFile, ImportError> {
    if !path.exists() {
        return Ok(BookmarksFile::empty());
    }
    let raw = std::fs::read_to_string(path)?;
    match serde_json::from_str(&raw) {
        Ok(f) => Ok(f),
        // 坏文件不当致命错误：备份它，按空库处理。
        // 用户要的是"把书签捞回来"，为一份坏 JSON 直接失败是最差的选择。
        Err(e) => {
            let backup = path.with_extension("json.corrupt");
            let _ = std::fs::rename(path, &backup);
            eprintln!(
                "目标书签文件损坏（{e}），已备份为 {}，按空库导入",
                backup.display()
            );
            Ok(BookmarksFile::empty())
        }
    }
}

/// 原子写：先写临时文件再 rename。
fn write_atomic(path: &Path, file: &BookmarksFile) -> Result<(), ImportError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(file)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// 新节点 id：整棵树里最大的数字 id + 1。
///
/// 与 `crate::lib` 里的同名逻辑一致（删过书签后计数会倒退，不能用计数法）。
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

/// id 加一（保持数字 id 连续）。
fn bump_id(id: &str) -> String {
    match id.parse::<u64>() {
        Ok(n) => (n + 1).to_string(),
        Err(_) => id.to_string(),
    }
}

/// 新节点 guid：32 位十六进制，与本产品既有格式一致。
fn new_guid() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!("{:016x}{:016x}", nanos, std::process::id() as u64)
}

/// 本机 Chrome 书签文件的常见位置（macOS / Windows / Linux）。
///
/// 只给"最可能的那个"：默认 profile 的 `Bookmarks`。
/// Chrome 的多 profile 布局下每个 profile 目录里各有一份。
pub fn default_chrome_bookmarks_path() -> Option<std::path::PathBuf> {
    let home = std::env::var("HOME").ok()?;
    let path = std::path::PathBuf::from(home)
        .join("Library/Application Support/Google/Chrome/Default/Bookmarks");
    if path.is_file() {
        Some(path)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BookmarkStore;

    const CHROME_SAMPLE: &str = r#"{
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
        "other": {"children":[],"date_added":"0","date_modified":"0","guid":"other","id":"2","name":"其他书签","type":"folder"},
        "synced": {"children":[],"date_added":"0","date_modified":"0","guid":"synced","id":"3","name":"移动设备书签","type":"folder"}
      },
      "version": 1
    }"#;

    struct Fixture {
        dir: std::path::PathBuf,
        src: std::path::PathBuf,
        dst: std::path::PathBuf,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("rb-import-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("建临时目录");
            let src = dir.join("chrome_bookmarks.json");
            let dst = dir.join("global").join("bookmarks.json");
            std::fs::write(&src, CHROME_SAMPLE).expect("写源文件");
            Self { dir, src, dst }
        }

        fn target(&self) -> BookmarksFile {
            let raw = std::fs::read_to_string(&self.dst).expect("读目标文件");
            serde_json::from_str(&raw).expect("目标文件应是合法 JSON")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn merges_chrome_bookmarks_into_store() -> Result<(), Box<dyn std::error::Error>> {
        let f = Fixture::new("merge");
        let report = import_from_chrome(&f.src, &f.dst, &ImportOptions::default())?;

        assert_eq!(report.imported_urls, 2);
        assert_eq!(report.imported_folders, 1);
        assert_eq!(report.skipped_duplicates, 0);

        let target = f.target();
        assert_eq!(target.url_count(), 2);
        // 文件夹结构保留。
        assert_eq!(target.bar_items().len(), 2);
        assert!(target.bar_items()[1].is_folder);
        Ok(())
    }

    #[test]
    fn imported_file_has_correct_checksum() -> Result<(), Box<dyn std::error::Error>> {
        let f = Fixture::new("checksum");
        import_from_chrome(&f.src, &f.dst, &ImportOptions::default())?;
        // 落盘文件的 checksum 必须与内容一致——这是 Chrome 侧无告警的前提。
        let target = f.target();
        verify_checksum(&target)?;
        Ok(())
    }

    #[test]
    fn merge_skips_existing_urls() -> Result<(), Box<dyn std::error::Error>> {
        let f = Fixture::new("dup");
        // 先导入一次。
        import_from_chrome(&f.src, &f.dst, &ImportOptions::default())?;
        // 再导入一次：全部重复。
        let report = import_from_chrome(&f.src, &f.dst, &ImportOptions::default())?;

        assert_eq!(report.imported_urls, 0);
        assert_eq!(report.skipped_duplicates, 2);
        assert_eq!(f.target().url_count(), 2, "重复导入不该翻倍");
        Ok(())
    }

    #[test]
    fn replace_clears_previous_bookmarks() -> Result<(), Box<dyn std::error::Error>> {
        let f = Fixture::new("replace");
        // 先放一条本产品自己的书签。
        let store = crate::FileBookmarkStore::new(&f.dst);
        store.add("本产品", "https://ours.example/")?;

        let opts = ImportOptions {
            strategy: ImportStrategy::Replace,
            folder_name: None,
        };
        import_from_chrome(&f.src, &f.dst, &opts)?;

        let target = f.target();
        assert_eq!(target.url_count(), 2, "替换后只剩 Chrome 的两条");
        assert!(target.find_by_url("https://ours.example/").is_none());
        Ok(())
    }

    #[test]
    fn import_into_named_folder() -> Result<(), Box<dyn std::error::Error>> {
        let f = Fixture::new("folder");
        let opts = ImportOptions {
            strategy: ImportStrategy::Merge,
            folder_name: Some("从 Chrome 导入".to_string()),
        };
        import_from_chrome(&f.src, &f.dst, &opts)?;

        let target = f.target();
        let bar = target.bar_items();
        assert_eq!(bar.len(), 1);
        assert_eq!(bar[0].name, "从 Chrome 导入");
        assert!(bar[0].is_folder);
        Ok(())
    }

    #[test]
    fn ids_do_not_collide_with_existing() -> Result<(), Box<dyn std::error::Error>> {
        let f = Fixture::new("ids");
        // 目标里先有一条 id=5 的书签（跟 Chrome 源里的 id 一样）。
        let store = crate::FileBookmarkStore::new(&f.dst);
        store.add("已有", "https://ours.example/")?;
        let raw = std::fs::read_to_string(&f.dst)?;
        let mut t: BookmarksFile = serde_json::from_str(&raw)?;
        t.roots.bookmark_bar.children[0].id = "5".to_string();
        std::fs::write(&f.dst, serde_json::to_string_pretty(&t)?)?;

        import_from_chrome(&f.src, &f.dst, &ImportOptions::default())?;

        let target = f.target();
        // 收集全部 id（递归）确认唯一。
        let mut all = Vec::new();
        fn collect(node: &Node, out: &mut Vec<String>) {
            out.push(node.id.clone());
            for c in &node.children {
                collect(c, out);
            }
        }
        for root in [
            &target.roots.bookmark_bar,
            &target.roots.other,
            &target.roots.synced,
        ] {
            collect(root, &mut all);
        }
        let mut uniq = all.clone();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(all.len(), uniq.len(), "导入后 id 必须唯一：{all:?}");
        Ok(())
    }

    #[test]
    fn reports_source_checksum_mismatch() -> Result<(), Box<dyn std::error::Error>> {
        let f = Fixture::new("badsum");
        // 把源文件的 checksum 改坏。
        let raw = std::fs::read_to_string(&f.src)?;
        std::fs::write(
            &f.src,
            raw.replace("\"checksum\": \"abc\"", "\"checksum\": \"dead\""),
        )?;

        let report = import_from_chrome(&f.src, &f.dst, &ImportOptions::default())?;
        assert_eq!(report.source_checksum_ok, Some(false));
        // 即便源 checksum 不对，也要能把书签捞回来。
        assert_eq!(report.imported_urls, 2);
        Ok(())
    }

    #[test]
    fn imports_two_thousand_entries() -> Result<(), Box<dyn std::error::Error>> {
        // M2 DoD：导入 2000 条。
        let f = Fixture::new("bulk");
        let mut children = Vec::new();
        for i in 0..2000 {
            children.push(format!(
                r#"{{"date_added":"13300000000000000","guid":"g{i}","id":"{i}","name":"站点{i}","type":"url","url":"https://site{i}.example/"}}"#
            ));
        }
        let src = format!(
            r#"{{"checksum":"","roots":{{"bookmark_bar":{{"children":[{}],"date_added":"0","date_modified":"0","guid":"bookmark_bar","id":"1","name":"书签栏","type":"folder"}},"other":{{"children":[],"date_added":"0","date_modified":"0","guid":"other","id":"2","name":"其他书签","type":"folder"}},"synced":{{"children":[],"date_added":"0","date_modified":"0","guid":"synced","id":"3","name":"移动设备书签","type":"folder"}}}},"version":1}}"#,
            children.join(",")
        );
        std::fs::write(&f.src, src)?;

        let report = import_from_chrome(&f.src, &f.dst, &ImportOptions::default())?;
        assert_eq!(report.imported_urls, 2000);
        assert_eq!(f.target().url_count(), 2000);
        // 落盘后 checksum 必须自洽。
        verify_checksum(&f.target())?;
        Ok(())
    }
}
