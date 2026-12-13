//! 浏览器外壳（窗口 / 标签栏 / 菜单）。
//!
//! P0 只固化 **UI 路径决策（ADR-004）**：M1 用 A1（复用 CEF 自带 Chrome UI），
//! M2 迁 A2（`CefBrowserView` + 自绘边框）。此处先把模式显式化，
//! 避免后续有人"顺手"走成全自绘（A3）——那条路会让扩展 API 全部失效。

/// UI 形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiMode {
    /// A1：CEF 自带 Chrome 工具栏/标签栏/地址栏。最快落地，扩展能力完整。
    ReuseChromeUi,
    /// A2：`CefBrowserView` 嵌入自有 Views 窗口，自绘边框与工具栏。扩展能力仍完整。
    CustomFrame,
}

impl UiMode {
    /// 当前里程碑应使用的形态。
    pub fn for_milestone(m: Milestone) -> Self {
        match m {
            Milestone::M1 => UiMode::ReuseChromeUi,
            Milestone::M2AndLater => UiMode::CustomFrame,
        }
    }

    pub fn adr(self) -> &'static str {
        match self {
            UiMode::ReuseChromeUi => "ADR-004 A1",
            UiMode::CustomFrame => "ADR-004 A2",
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            UiMode::ReuseChromeUi => "复用 CEF 自带 Chrome UI（扩展能力完整，视觉接近 Chrome）",
            UiMode::CustomFrame => "CefBrowserView + 自绘边框（扩展能力完整，UI 可定制 60~80%）",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Milestone {
    M1,
    M2AndLater,
}

/// 外壳配置。
#[derive(Debug, Clone, Copy)]
pub struct ShellConfig {
    pub ui_mode: UiMode,
}

impl ShellConfig {
    pub fn for_milestone(m: Milestone) -> Self {
        Self {
            ui_mode: UiMode::for_milestone(m),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m1_starts_with_a1_then_a2() {
        assert_eq!(UiMode::for_milestone(Milestone::M1), UiMode::ReuseChromeUi);
        assert_eq!(
            UiMode::for_milestone(Milestone::M2AndLater),
            UiMode::CustomFrame
        );
    }
}
