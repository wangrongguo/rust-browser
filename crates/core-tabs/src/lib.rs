//! 标签页状态机。
//!
//! 约束（开发文档 §4.3 单一真源）：**本模块持有权威状态**，
//! CEF 回调只负责上报 [`bridge::Event`]，不得直接改写 Tab 列表。
//!
//! 不含任何 CEF 依赖（§3 规则 R-A），因此可以纯单测。

use bridge::{SpaceId, TabId, TabState};

/// 一个标签页。`space` 创建即确定，**终生不可变**（跨 context 迁移等于换身份）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tab {
    id: TabId,
    space: SpaceId,
    url: String,
    title: String,
    state: TabState,
    pinned: bool,
    history_index: i32,
}

impl Tab {
    pub fn id(&self) -> TabId {
        self.id
    }

    pub fn space(&self) -> SpaceId {
        self.space
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn state(&self) -> TabState {
        self.state
    }

    pub fn is_pinned(&self) -> bool {
        self.pinned
    }

    pub fn history_index(&self) -> i32 {
        self.history_index
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TabError {
    #[error("标签页不存在：{0}")]
    NotFound(TabId),
    #[error("标签页 {tab} 属于空间 {owner}，不属于 {asked}（拒绝跨空间操作）")]
    SpaceMismatch {
        tab: TabId,
        owner: SpaceId,
        asked: SpaceId,
    },
    #[error("空间 {0} 的标签页已达上限 {1}")]
    TooManyTabs(SpaceId, usize),
}

/// 标签管理器：唯一权威状态持有者。
#[derive(Debug, Default)]
pub struct TabManager {
    tabs: Vec<Tab>,
    max_tabs_per_space: usize,
}

impl TabManager {
    /// 默认上限取 200：足以覆盖正常使用，又能在误开循环时及时失败。
    pub fn new() -> Self {
        Self {
            tabs: Vec::new(),
            max_tabs_per_space: 200,
        }
    }

    pub fn with_limit(max_tabs_per_space: usize) -> Self {
        Self {
            tabs: Vec::new(),
            max_tabs_per_space,
        }
    }

    /// 打开标签页。以 `Discarded` 入列，由调用方决定是否立即加载（§7.1 会话恢复）。
    pub fn open(&mut self, space: SpaceId, url: impl Into<String>) -> Result<TabId, TabError> {
        let count = self.tabs.iter().filter(|t| t.space == space).count();
        if count >= self.max_tabs_per_space {
            return Err(TabError::TooManyTabs(space, self.max_tabs_per_space));
        }

        let tab = Tab {
            id: TabId::new(),
            space,
            url: url.into(),
            title: String::new(),
            state: TabState::Discarded,
            pinned: false,
            history_index: 0,
        };
        let id = tab.id;
        self.tabs.push(tab);
        Ok(id)
    }

    /// 关闭标签页。必须带上所属空间，跨空间关闭一律拒绝。
    pub fn close(&mut self, space: SpaceId, tab: TabId) -> Result<(), TabError> {
        let idx = self.index_checked(space, tab)?;
        self.tabs.remove(idx);
        Ok(())
    }

    /// 由浏览器事件回调上报状态变更（唯一合法的状态写入入口）。
    pub fn set_state(
        &mut self,
        space: SpaceId,
        tab: TabId,
        state: TabState,
    ) -> Result<(), TabError> {
        let idx = self.index_checked(space, tab)?;
        self.tabs[idx].state = state;
        Ok(())
    }

    /// 会话恢复用：按空间取全部标签，保持插入顺序。
    pub fn list_in_space(&self, space: SpaceId) -> impl Iterator<Item = &Tab> {
        self.tabs.iter().filter(move |t| t.space == space)
    }

    pub fn get(&self, space: SpaceId, tab: TabId) -> Result<&Tab, TabError> {
        let idx = self.index_checked(space, tab)?;
        Ok(&self.tabs[idx])
    }

    pub fn len(&self) -> usize {
        self.tabs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    /// 关闭某空间的全部标签（清理空间数据的前置步骤，§10.3）。
    pub fn close_all_in_space(&mut self, space: SpaceId) -> usize {
        let before = self.tabs.len();
        self.tabs.retain(|t| t.space != space);
        before - self.tabs.len()
    }

    fn index_checked(&self, space: SpaceId, tab: TabId) -> Result<usize, TabError> {
        let idx = self.tabs.iter().position(|t| t.id == tab);
        let idx = idx.ok_or(TabError::NotFound(tab))?;
        if self.tabs[idx].space != space {
            return Err(TabError::SpaceMismatch {
                tab,
                owner: self.tabs[idx].space,
                asked: space,
            });
        }
        Ok(idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spaces() -> (SpaceId, SpaceId) {
        (SpaceId::new(), SpaceId::new())
    }

    #[test]
    fn opens_tabs_per_space() {
        let (a, b) = spaces();
        let mut m = TabManager::new();
        m.open(a, "https://a.example").unwrap();
        m.open(a, "https://b.example").unwrap();
        m.open(b, "https://c.example").unwrap();

        assert_eq!(m.list_in_space(a).count(), 2);
        assert_eq!(m.list_in_space(b).count(), 1);
        assert_eq!(m.len(), 3);
    }

    #[test]
    fn new_tab_starts_discarded() {
        let (a, _) = spaces();
        let mut m = TabManager::new();
        let id = m.open(a, "https://a.example").unwrap();
        assert_eq!(m.get(a, id).unwrap().state(), TabState::Discarded);
    }

    #[test]
    fn rejects_cross_space_mutation() {
        let (a, b) = spaces();
        let mut m = TabManager::new();
        let id = m.open(a, "https://a.example").unwrap();

        assert!(matches!(
            m.close(b, id),
            Err(TabError::SpaceMismatch { .. })
        ));
        assert!(matches!(
            m.set_state(b, id, TabState::Ready),
            Err(TabError::SpaceMismatch { .. })
        ));
        // 拒绝后状态未被污染
        assert_eq!(m.get(a, id).unwrap().state(), TabState::Discarded);
    }

    #[test]
    fn enforces_per_space_limit() {
        let (a, _) = spaces();
        let mut m = TabManager::with_limit(2);
        m.open(a, "u1").unwrap();
        m.open(a, "u2").unwrap();
        assert!(matches!(m.open(a, "u3"), Err(TabError::TooManyTabs(..))));
    }

    #[test]
    fn close_all_in_space_keeps_others() {
        let (a, b) = spaces();
        let mut m = TabManager::new();
        m.open(a, "u1").unwrap();
        m.open(a, "u2").unwrap();
        m.open(b, "u3").unwrap();

        assert_eq!(m.close_all_in_space(a), 2);
        assert_eq!(m.len(), 1);
        assert_eq!(m.list_in_space(b).count(), 1);
    }
}
