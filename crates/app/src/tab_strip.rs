//! 标签条（M1.2 骨架 → M1.3 标题同步 + 关闭 + 新建）。
//!
//! # 职责边界
//!
//! 本模块只做**纯 UI**：画按钮、把点击翻译成"请求"。真正的标签增删、
//! 浏览器创建/销毁、可见性同步都在 `cef_shell::TabSet` 里。这样 `TABS`
//! 可以保持私有，标签条不可能在错误的时机直接碰浏览器对象。
//!
//! # 为什么用视图 id 而不是把索引塞进委托
//!
//! 委托对象一旦被 CEF 持有，就无法再改它的字段（`&self`）。而关闭标签后
//! 后面所有标签的索引都会前移——写死的索引会让"点第 3 个却切到第 4 个"。
//! 所以索引改为存放在**按钮自身的视图 id** 里（`View::set_id`），
//! 关闭后统一重编号（`reindex`），委托因此可以完全无状态。
//!
//! # 局限（如实标注）
//!
//! - 没有拖动重排、没有溢出滚动：标签多了会一路压缩到最小宽度，超出后被裁切。
//! - 活动态靠文字颜色区分。`CefLabelButton::set_background_color` 在 cef-rs 里
//!   未暴露；若当前平台主题忽略文字颜色，则只剩窗口标题能反映活动标签。
//! - 关闭按钮是标签右侧的独立小按钮（不是 Chrome 那种"悬停才出现的 ×"），
//!   因为 Views 没有暴露"鼠标进入某个按钮"的事件。

use anyhow::{anyhow, Result};
use cef::*;

use crate::cef_shell::{
    request_close, request_new, request_switch, window_close, window_minimize, window_zoom,
    STRIP_HEIGHT,
};

/// 标签文字最多显示的字符数（按 Unicode 标量计，一个汉字算一个）。
const MAX_LABEL_CHARS: usize = 16;

/// 活动/非活动标签的文字颜色（ARGB）。CEF 里 0xFF 开头即不透明。
const COLOR_ACTIVE: u32 = 0xFF20_2124;
const COLOR_INACTIVE: u32 = 0xFF9A_A0A6;

/// 活动标签的背景色（浅灰白，与工具栏底色区分）。
/// 不用蓝色系：蓝色是"链接色"，会让人误以为能点。
const BG_TAB_ACTIVE: u32 = 0xFFFF_FFFF;
/// 非活动标签的背景色（与标签条面板同色 = 看起来"没有底"）。
const BG_TAB_IDLE: u32 = 0xFFF3_F4F6;

/// 自绘红黄绿（窗口已去掉系统标题栏，见 `cef_shell` 的 chromeless 说明）。
const COLOR_CLOSE: u32 = 0xFFEC_6A5E;
const COLOR_MIN: u32 = 0xFFF4_BF4F;
const COLOR_ZOOM: u32 = 0xFF61_C554;
/// 三键的点击区宽度。字形是 `●`，字号由系统给，这里只管命中面积。
const LIGHT_W: i32 = 16;

/// 各按钮在横向箱式布局里的伸缩权重。标签占大头，× 固定窄，＋ 稍宽。
const FLEX_TAB: i32 = 4;
const FLEX_CLOSE: i32 = 1;
const FLEX_NEW: i32 = 2;

// 行高靠委托的 `preferred_size`：窗口的 FillLayout 会把直接子视图拉满，
// 而根面板的纵向箱式布局对 `flex = 0` 的子视图取 preferred size。
// 给多少就多高，这是"固定行高"唯一可靠的入口。
wrap_panel_delegate! {
    struct StripDelegate {}
    impl ViewDelegate {
        fn preferred_size(&self, view: Option<&mut View>) -> Size {
            let w = view.map(|v| v.bounds().width).unwrap_or(0);
            Size { width: w, height: STRIP_HEIGHT }
        }
    }
    impl PanelDelegate {}
}

// --- 三个无状态委托：索引一律从按钮的视图 id 读 -------------------------

wrap_button_delegate! {
    struct SwitchDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, button: Option<&mut Button>) {
            let Some(b) = button else { return };
            let idx = View::from(&*b).id().max(0) as usize;
            tracing::info!("标签条：点击第 {} 个", idx + 1);
            request_switch(idx);
        }
    }
}

wrap_button_delegate! {
    struct CloseDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, button: Option<&mut Button>) {
            let Some(b) = button else { return };
            let idx = View::from(&*b).id().max(0) as usize;
            tracing::info!("标签条：关闭第 {} 个", idx + 1);
            request_close(idx);
        }
    }
}

wrap_button_delegate! {
    struct NewDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _button: Option<&mut Button>) {
            tracing::info!("标签条：点击新建");
            request_new();
        }
    }
}

// --- 红黄绿（自绘）--------------------------------------------------------

wrap_button_delegate! {
    struct CloseWindowDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            tracing::info!("红键：关闭窗口");
            window_close();
        }
    }
}

wrap_button_delegate! {
    struct MinWindowDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            tracing::info!("黄键：最小化");
            window_minimize();
        }
    }
}

wrap_button_delegate! {
    struct ZoomWindowDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            tracing::info!("绿键：缩放");
            window_zoom();
        }
    }
}

/// 一个标签对应的一对按钮（标题 + 关闭）及其委托。
///
/// 委托必须由我们持有：CEF 视图对委托只有裸指针语义，委托一旦 drop，
/// 点击回调就静默失效（表现为"点了没反应且无日志"）。
struct TabEntry {
    /// 页面给的原始标题（未截断），窗口标题用它。
    title: String,
    button: LabelButton,
    close: LabelButton,
    _switch_delegate: ButtonDelegate,
    _close_delegate: ButtonDelegate,
}

/// 标签条整体。由 `cef_shell::TabSet` 持有，生命周期与窗口一致。
pub struct TabStrip {
    panel: Panel,
    layout: BoxLayout,
    tabs: Vec<TabEntry>,
    /// **延迟回收区**（坟场）。见 `remove_tab` 的注释——不能就地 drop。
    closed: Vec<TabEntry>,
    new_button: LabelButton,
    _new_delegate: ButtonDelegate,
    /// 自绘红黄绿（关闭 / 最小化 / 缩放），按此顺序排在最左。
    lights: Vec<LabelButton>,
    _light_delegates: Vec<ButtonDelegate>,
    /// 容器委托同样要持有，否则 CEF 回收后布局与事件一起失效。
    _panel_delegate: PanelDelegate,
}

/// 坟场上限。超过就丢最老的（那些早就过了危险窗口）。
///
/// 有上限而不是无限攒：万一 `on_before_close` 那条路没跑到，
/// 这里最多也就泄漏 32 个按钮的句柄，不会随关标签次数无限增长。
const CLOSED_CAP: usize = 32;

impl TabStrip {
    /// 建标签条并挂到窗口顶部。`titles` 是初始标签，末尾自动补一个「＋」。
    pub fn create(parent: &mut Panel, titles: &[String]) -> Result<Self> {
        let mut panel_delegate = StripDelegate::new();
        let panel = panel_create(Some(&mut panel_delegate))
            .ok_or_else(|| anyhow!("panel_create 返回空（标签条容器）"))?;

        // 横向箱式布局；间距 2px 给相邻按钮留出可辨认的边界。
        let settings = BoxLayoutSettings {
            horizontal: 1,
            between_child_spacing: 2,
            default_flex: 1,
            // 左边留 8px：红黄绿贴死窗口边缘会显得像被切掉一半。
            inside_border_insets: Insets {
                left: 8,
                ..Default::default()
            },
            ..Default::default()
        };
        let layout = panel
            .set_to_box_layout(Some(&settings))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（标签条无法布局）"))?;

        let mut new_delegate = NewDelegate::new();
        let new_button = label_button_create(Some(&mut new_delegate), Some(&CefString::from("＋")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（新建按钮）"))?;
        new_button.set_minimum_size(Some(&Size {
            width: 28,
            height: STRIP_HEIGHT - 10,
        }));

        // 红黄绿：窗口已去掉系统标题栏，这三个圆点是唯一的窗口控制。
        // 颜色靠文字颜色实现（Views 没有圆角/圆形控件），字形统一用 `●`。
        let mut lights = Vec::new();
        let mut light_delegates = Vec::new();
        let mut close_d = CloseWindowDelegate::new();
        let close_light = label_button_create(Some(&mut close_d), Some(&CefString::from("●")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（红键）"))?;
        close_light.set_text_color(ButtonState::NORMAL, COLOR_CLOSE);
        let mut min_d = MinWindowDelegate::new();
        let min_light = label_button_create(Some(&mut min_d), Some(&CefString::from("●")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（黄键）"))?;
        min_light.set_text_color(ButtonState::NORMAL, COLOR_MIN);
        let mut zoom_d = ZoomWindowDelegate::new();
        let zoom_light = label_button_create(Some(&mut zoom_d), Some(&CefString::from("●")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（绿键）"))?;
        zoom_light.set_text_color(ButtonState::NORMAL, COLOR_ZOOM);
        for b in [&close_light, &min_light, &zoom_light] {
            b.set_minimum_size(Some(&Size {
                width: LIGHT_W,
                height: STRIP_HEIGHT - 16,
            }));
            lights.push(b.clone());
        }
        light_delegates.extend([close_d, min_d, zoom_d]);

        let mut strip = Self {
            panel,
            layout,
            tabs: Vec::new(),
            closed: Vec::new(),
            new_button,
            _new_delegate: new_delegate,
            lights,
            _light_delegates: light_delegates,
            _panel_delegate: panel_delegate,
        };

        // 入列顺序 = 视觉顺序：红黄绿 → 「＋」→（稍后插在中间的标签对）。
        // 「＋」和三个圆点都是 flex 0（固定宽），标签对才是可伸缩的那些。
        for b in &strip.lights {
            let mut v = View::from(b);
            strip.panel.add_child_view(Some(&mut v));
            strip.layout.set_flex_for_view(Some(&mut v), 0);
        }
        {
            let mut nv = View::from(&strip.new_button);
            strip.panel.add_child_view(Some(&mut nv));
            strip.layout.set_flex_for_view(Some(&mut nv), FLEX_NEW);
        }
        for t in titles {
            strip.add_tab(t);
        }

        // 行高与位置由根面板的纵向箱式布局决定，这里既不能设 bounds（会被布局覆盖），
        // 也不该自己挂到窗口上（三层必须是同一个根的子视图）。
        let mut pv = View::from(&strip.panel);
        parent.add_child_view(Some(&mut pv));
        strip.panel.layout();

        // 证据：窗口若用 FillLayout 拉伸子视图，这里会读到整窗高度而不是 34。
        let got = View::from(&strip.panel).bounds();
        tracing::info!(
            "标签条已挂载：{} 个标签 + 新建按钮，实际 ({},{},{},{})",
            strip.tabs.len(),
            got.x,
            got.y,
            got.width,
            got.height
        );
        if got.height != STRIP_HEIGHT {
            tracing::warn!(
                "标签条高度被窗口布局覆盖为 {}：需要改成「根面板 + 最小尺寸」方案",
                got.height
            );
        }

        Ok(strip)
    }

    /// 标签的完整标题（未截断），供窗口标题使用。
    pub fn title_of(&self, idx: usize) -> String {
        self.tabs
            .get(idx)
            .map(|e| e.title.clone())
            .unwrap_or_default()
    }

    /// 按钮上**实际显示**的文字。
    ///
    /// 与 `title_of` 分开：一个是我们记的原值，一个是 CEF 里真实的控件文本。
    /// 验收要证明的是后者——`set_text` 静默失败时前者照样对。
    pub fn label_at(&self, idx: usize) -> String {
        match self.tabs.get(idx) {
            Some(e) => {
                let raw = e.button.text();
                CefString::from(&raw).to_string()
            }
            None => String::new(),
        }
    }

    /// 各子视图在标签条内的位置（Views 坐标，原点左上）。
    ///
    /// 用途只有一个：自动化点击要坐标。CEF 不会把 Views 的布局结果写进日志，
    /// 而"按 flex 比例自己算"一旦和 CEF 的取整方式差几个像素就点空——
    /// 所以直接问 CEF 要。
    pub fn child_bounds(&self) -> Vec<(i32, i32, i32, i32)> {
        let n = self.panel.child_view_count();
        (0..n)
            .filter_map(|i| {
                let v = self.panel.child_view_at(i as ::std::os::raw::c_int)?;
                let b = v.bounds();
                Some((b.x, b.y, b.width, b.height))
            })
            .collect()
    }

    /// 追加一个标签（插在「＋」按钮之前）。
    pub fn add_tab(&mut self, title: &str) {
        let idx = self.tabs.len();
        let label = label_text(title);

        let mut switch_delegate = SwitchDelegate::new();
        let ok_switch = label_button_create(
            Some(&mut switch_delegate),
            Some(&CefString::from(label.as_str())),
        );
        let Some(button) = ok_switch else {
            tracing::error!("label_button_create 返回空，放弃追加第 {} 个标签", idx + 1);
            return;
        };
        button.set_minimum_size(Some(&Size {
            width: 48,
            height: STRIP_HEIGHT - 10,
        }));
        button.set_text_color(ButtonState::NORMAL, COLOR_INACTIVE);

        let mut close_delegate = CloseDelegate::new();
        let ok_close = label_button_create(Some(&mut close_delegate), Some(&CefString::from("×")));
        let Some(close) = ok_close else {
            tracing::error!("label_button_create 返回空，放弃关闭按钮");
            return;
        };
        close.set_minimum_size(Some(&Size {
            width: 18,
            height: STRIP_HEIGHT - 10,
        }));

        // 索引写进视图 id：关闭后统一重编号，见模块文档。
        let mut bv = View::from(&button);
        bv.set_id(idx as ::std::os::raw::c_int);
        let mut cv = View::from(&close);
        cv.set_id(idx as ::std::os::raw::c_int);

        self.panel.add_child_view(Some(&mut bv));
        self.panel.add_child_view(Some(&mut cv));
        self.layout.set_flex_for_view(Some(&mut bv), FLEX_TAB);
        self.layout.set_flex_for_view(Some(&mut cv), FLEX_CLOSE);

        // 把「＋」推回末尾。
        let mut nv = View::from(&self.new_button);
        let last = (self.panel.child_view_count() as ::std::os::raw::c_int - 1).max(0);
        self.panel.reorder_child_view(Some(&mut nv), last);

        self.tabs.push(TabEntry {
            title: title.to_string(),
            button,
            close,
            _switch_delegate: switch_delegate,
            _close_delegate: close_delegate,
        });
        self.panel.layout();
    }

    /// 移除第 `idx` 个标签的一对按钮（不碰浏览器，那是 `cef_shell` 的事）。
    ///
    /// **不就地 drop**：`TabEntry` 里的 `ButtonDelegate` 是 CEF 视图持有的裸指针，
    /// 而调用本函数的那一刻我们正在按钮自己的 `on_button_pressed` 里——AppKit 还在
    /// 派发这次事件，后续的 mouseUp/mouseMoved 仍会路由到这两个按钮。
    /// 就地释放委托 ⇒ CEF 回调一个已释放对象 ⇒ `EXC_BAD_ACCESS`，
    /// 崩溃地址是 `0xefefefefefeff00f`（Chromium PartitionAlloc 给释放内存填的
    /// `0xEF` 标记）。实测：点一次「×」，3 秒后浏览器进程段错误、窗口消失。
    ///
    /// 所以先把条目挪进 `closed`，由 `drop_closed()` 在**事件派发之外**释放。
    pub fn remove_tab(&mut self, idx: usize) {
        if idx >= self.tabs.len() {
            return;
        }
        let entry = self.tabs.remove(idx);
        {
            let mut bv = View::from(&entry.button);
            let mut cv = View::from(&entry.close);
            self.panel.remove_child_view(Some(&mut bv));
            self.panel.remove_child_view(Some(&mut cv));
        }
        if self.closed.len() >= CLOSED_CAP {
            // 最老的那个早已过了危险窗口，丢掉以维持上限。
            self.closed.remove(0);
        }
        self.closed.push(entry);
        self.reindex();
        self.panel.layout();
        tracing::info!("标签条：已移除第 {} 个，剩 {} 个", idx + 1, self.tabs.len());
    }

    /// 释放坟场里的条目。**只能由 post 到 UI 线程的任务调用**——
    /// 那一刻不在事件派发中，CEF 视图与委托可以安全销毁。
    pub fn drop_closed(&mut self) {
        if self.closed.is_empty() {
            return;
        }
        let n = self.closed.len();
        self.closed.clear();
        tracing::info!("延迟回收：释放 {n} 个已关闭标签的视图与委托");
    }

    /// 按当前位置重写所有按钮的视图 id。少一次就点串，所以单独成函数。
    fn reindex(&mut self) {
        for (i, e) in self.tabs.iter().enumerate() {
            let id = i as ::std::os::raw::c_int;
            View::from(&e.button).set_id(id);
            View::from(&e.close).set_id(id);
        }
    }

    /// 同步某个标签的标题。返回是否真的变了（没变就不必动 UI 和窗口标题）。
    pub fn set_tab_title(&mut self, idx: usize, title: &str) -> bool {
        let Some(e) = self.tabs.get_mut(idx) else {
            return false;
        };
        if e.title == title {
            return false;
        }
        e.title = title.to_string();
        e.button
            .set_text(Some(&CefString::from(label_text(title).as_str())));
        self.panel.layout();
        true
    }

    /// 高亮活动标签：活动色深、其余灰，**并给活动标签加背景色**。
    ///
    /// 为什么不能只靠文字颜色（M1 笔记 §4 记的缺口）：
    /// 文字颜色在"高对比度 / 反色"等主题下可能被系统忽略，用户就完全分不出
    /// 当前在哪个标签。背景色是第二重信号，与主题无关。
    ///
    /// 用 `View::from(&button).set_background_color(...)`：cef-rs 的
    /// `LabelButton` 本身没有背景色方法，但 `CefButton` 继承 `CefView`，
    /// `CefView::set_background_color` 是有的（M1 笔记说"未暴露"是查错了层）。
    pub fn set_active(&mut self, idx: usize) {
        for (i, e) in self.tabs.iter().enumerate() {
            let active = i == idx;
            let color = if active { COLOR_ACTIVE } else { COLOR_INACTIVE };
            e.button.set_text_color(ButtonState::NORMAL, color);
            e.button.set_text_color(ButtonState::HOVERED, color);
            // 活动标签给浅底色，非活动给透明（用面板底色覆盖）。
            View::from(&e.button).set_background_color(if active {
                BG_TAB_ACTIVE
            } else {
                BG_TAB_IDLE
            });
        }
        self.panel.layout();
    }

    /// 供 `cef_shell` 交给根面板钉高度用（`Panel` 是引用计数句柄，clone 安全）。
    pub fn panel_ref(&self) -> Panel {
        self.panel.clone()
    }

    /// 标签条自身的 bounds（供诊断打印；`set_bounds` 是否被父布局改写只有这里能看出来）。
    pub fn panel_bounds(&self) -> (i32, i32, i32, i32) {
        let b = View::from(&self.panel).bounds();
        (b.x, b.y, b.width, b.height)
    }

    /// 窗口宽度变化后同步标签条宽度。
    /// 宽度随窗口变化时只需重排内部按钮；自身尺寸由根面板的布局给。
    pub fn relayout(&self, _width: i32) {
        self.panel.layout();
    }
}

/// 标签上显示的文字：去空白、超长截断。
fn label_text(title: &str) -> String {
    let t = title.trim();
    if t.is_empty() {
        return "无标题".to_string();
    }
    let mut chars = t.chars();
    let head: String = chars.by_ref().take(MAX_LABEL_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

#[cfg(test)]
mod tests {
    use super::label_text;

    #[test]
    fn empty_title_falls_back() {
        assert_eq!(label_text("   "), "无标题");
    }

    #[test]
    fn short_title_untouched() {
        assert_eq!(label_text(" 示例页面 "), "示例页面");
    }

    #[test]
    fn long_title_is_ellipsized() {
        let s = "一".repeat(40);
        let out = label_text(&s);
        assert_eq!(out.chars().count(), super::MAX_LABEL_CHARS + 1);
        assert!(out.ends_with('…'));
    }

    #[test]
    fn chinese_counts_by_char_not_bytes() {
        // 16 个汉字 = 48 字节，若按字节截断会切坏 UTF-8。
        let s = "中文标题测试中文标题测试中文标题";
        let out = label_text(s);
        assert_eq!(out.chars().count(), super::MAX_LABEL_CHARS);
        assert!(!out.contains('…'));
    }
}
