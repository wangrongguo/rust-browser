//! 浏览器顶部 UI：工具栏（← → ⟳ ⌂ + 地址栏）与书签栏，以及三层的根面板。
//!
//! # 与 `tab_strip` 的分工
//!
//! 三个模块都是"纯 UI"，都只把用户动作翻译成 `cef_shell` 的请求函数。
//! 它们从不持有浏览器对象，`TABS` 也只有 `cef_shell` 能碰。
//!
//! # 布局为什么是"根面板 + 纵向箱式布局"
//!
//! 实测（三块面板 `bounds` 全是 `(0,0,1280,805)`，三层完全重叠、只剩最后一层可见）：
//! **窗口对直接子视图用 FillLayout，会把每个子视图拉伸成整个内容区**，`set_bounds`
//! 一定会被改掉。所以三层不能分别挂窗口。
//!
//! 正确形状：窗口只挂**一个根面板**（被拉伸成整窗、透明），根面板内部用
//! `BoxLayout(vertical)` 排三层。行高也不能靠 `set_bounds`（布局会覆盖），要靠
//! **行的委托返回 `preferred_size`**——箱式布局对 `flex = 0` 的子视图取 preferred
//! size，这就是"固定行高"的官方入口。
//!
//! 根面板占满整窗不会抢走页面点击：原生视图树里 `CefBrowserHostView` 在
//! `ViewsCompositorSuperview` **之上**（`窗口视图树` 日志顺序为下→上），而浏览器
//! 只占页面区（高度已扣掉 `CHROME_H`），顶部 116px 没有任何浏览器视图遮挡。
//!
//! # 图标为什么是文字
//!
//! `Button::set_image` 需要自己生成 `CefImage`（`add_bitmap` 传 BGRA），手上没有
//! 图标资源。先用几何符号 `← → ⟳ ⌂`：系统字体都有，语义也够。将来换图标只改
//! `set_image` 那几行，布局与回调不用动。

use std::cell::RefCell;

use anyhow::{anyhow, Result};
use bridge::SpaceId;
use cef::*;
use core_ext::ExtensionRow;

use crate::cef_shell::{
    nav_back, nav_forward, nav_home, nav_reload, navigate_active, toggle_bookmark,
    toggle_bookmark_bar, BOOKMARK_H, CHROME_H, TOOLBAR_H,
};

/// 工具栏按钮宽度（方形）。
const NAV_BTN_W: i32 = 36;

/// 背景色（ARGB，0xFF 开头即不透明）。
const BG_TOOLBAR: u32 = 0xFFF3_F4F6;
const BG_BOOKMARK: u32 = 0xFFFA_FBFD;
const BG_ADDRESS: u32 = 0xFFFF_FFFF;
const COLOR_NAV_ON: u32 = 0xFF3C_4043;
const COLOR_NAV_OFF: u32 = 0xFFC4_C8CC;
const COLOR_BOOKMARK: u32 = 0xFF44_4A50;
/// 书签栏里的提示文字（弱化显示）。
const COLOR_BOOKMARK_DIM: u32 = 0xFF9A_A0A6;
/// 已收藏时星标的颜色（金）。
const COLOR_STAR_ON: u32 = 0xFFE8_A020;
/// 更新角标点亮色（Chrome 蓝）。
const COLOR_UPDATE_ON: u32 = 0xFF1A_73E8;

// --- 行面板委托：唯一能钉住行高的地方 --------------------------------------

// 返回值即该行在纵向布局里的高度。
// 箱式布局对 `flex = 0` 的子视图调用 `GetPreferredSize()`，给多少就多高。
// 宽度返回视图当前宽度即可——纵向布局的交叉轴由布局拉伸，不用我们算。
wrap_panel_delegate! {
    struct RowDelegate {
        h: i32,
    }
    impl ViewDelegate {
        fn preferred_size(&self, view: Option<&mut View>) -> Size {
            let w = view.map(|v| v.bounds().width).unwrap_or(0);
            Size { width: w, height: self.h }
        }
    }
    impl PanelDelegate {}
}

// --- 工具栏 ---------------------------------------------------------------

wrap_button_delegate! {
    struct BackDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            tracing::info!("工具栏：后退");
            nav_back();
        }
    }
}

wrap_button_delegate! {
    struct ForwardDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            tracing::info!("工具栏：前进");
            nav_forward();
        }
    }
}

wrap_button_delegate! {
    struct ReloadDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            // 同一个按钮有两种语义：空闲时刷新，加载中停止。
            // Chrome 就是这么做的（⟳ ↔ ✕），避免用户想中止时无处可点。
            if crate::cef_shell::is_loading() {
                tracing::info!("工具栏：停止加载");
                crate::cef_shell::nav_stop();
            } else {
                tracing::info!("工具栏：刷新");
                nav_reload();
            }
        }
    }
}

wrap_button_delegate! {
    struct HomeDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            tracing::info!("工具栏：主页");
            nav_home();
        }
    }
}

// 收藏本网站（地址栏右侧的 ☆）。
wrap_button_delegate! {
    struct StarDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            toggle_bookmark();
        }
    }
}

// 书签栏显隐开关。Chrome 里这是 Cmd+Shift+B / 菜单项；我们没有菜单栏，
// 所以在收藏键右边放一个常驻开关——否则"默认不显示"的书签栏就没有入口。
wrap_button_delegate! {
    struct BookmarkBarDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            toggle_bookmark_bar();
        }
    }
}

// 历史入口。Chrome 在工具栏右侧的「⋮」菜单里；我们没有菜单，
// 所以在书签栏开关右边放一个常驻按钮。
wrap_button_delegate! {
    struct HistoryDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::cef_shell::show_history_window();
        }
    }
}

// 身份空间入口。ADR-002 的空间切换 UI 在 M3 补上：
// 顶栏常驻按钮 → 独立空间窗口（列表 / 切换 / 新建 / 删除）。
wrap_button_delegate! {
    struct SpaceDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::cef_shell::show_space_window();
        }
    }
}

// 扩展管理入口：顶栏常驻「🧩」→ 独立扩展窗口（安装 / 启停 / 卸载 / 按空间）。
wrap_button_delegate! {
    struct ExtensionDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::cef_shell::show_extension_window();
        }
    }
}

// 更新角标：默认灰色「⬆」占位；发现新版本时变「⬆ v<新版>」高亮，
// 点击 = 下载 → SHA-256 校验 → 备份替换 → 重启（M6.5；检查自动、安装手动）。
wrap_button_delegate! {
    struct UpdateDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::update_check::badge_clicked();
        }
    }
}

// 地址栏回车提交。
//
// 为什么自己判键而没有用"提交回调"：CEF 的 `Textfield` 没有 on_submit 语义
// （`on_after_user_action` 只在失焦/编辑结束时触发，回车不保证）。这里判
// VK_RETURN(13) 并**返回 1 吃掉事件**，否则回车会继续冒泡给浏览器视图。
wrap_textfield_delegate! {
    struct AddressDelegate {}
    // 焦点进出 = 用户开始/结束编辑地址栏。
    //
    // 编辑期间**不回填**地址（见 `cef_shell::on_address_changed`）：
    // 否则页面一跳转就把用户正在打的字冲掉——这是地址栏最烦人的一类 bug。
    //
    // `TextfieldDelegate` 没有 on_focus/on_blur，但 `CefTextfield` 继承
    // `CefView`，而 `ViewDelegate` 有这两个回调，所以实现在 `impl ViewDelegate` 段里。
    impl ViewDelegate {
        fn on_focus(&self, _view: Option<&mut View>) {
            crate::cef_shell::handle_address_focus();
            // 用户又回来了 → 之前排的"宽限期放弃编辑"不再成立。
            crate::cef_shell::cancel_address_grace();
        }

        fn on_blur(&self, _view: Option<&mut View>) {
            crate::cef_shell::handle_address_blur();
        }
    }
    impl TextfieldDelegate {
        /// 用户改动了文本 → 进入"正在输入"状态。
        ///
        /// 这是**唯一**由真实键盘动作触发的信号（程序回填不会触发它），
        /// 因此它才是"用户正在打字"的权威判据，见 `cef_shell::on_address_changed`。
        fn on_after_user_action(&self, _textfield: Option<&mut Textfield>) {
            crate::cef_shell::handle_address_user_action();
        }

        fn on_key_event(
            &self,
            textfield: Option<&mut Textfield>,
            event: Option<&KeyEvent>,
        ) -> ::std::os::raw::c_int {
            let (Some(tf), Some(ev)) = (textfield, event) else {
                return 0;
            };
            const VK_RETURN: ::std::os::raw::c_int = 13;
            const VK_ESCAPE: ::std::os::raw::c_int = 27;
            if ev.windows_key_code == VK_ESCAPE {
                // Esc = 取消编辑（Chrome 的行为）：丢掉半截输入，地址栏恢复成真实 URL。
                crate::cef_shell::cancel_address_editing();
                return 1;
            }
            if ev.windows_key_code != VK_RETURN {
                return 0;
            }
            let raw = tf.text();
            let text = CefString::from(&raw).to_string();
            tracing::info!("地址栏提交：{text:?}");
            navigate_active(&text);
            // 提交完就不再是"正在编辑"——之后的地址变化应该正常回填。
            crate::cef_shell::set_address_editing(false);
            crate::cef_shell::set_address_dirty(false);
            1
        }
    }

}

/// 工具栏：四个导航按钮 + 地址栏 + 收藏 + 书签栏开关。
pub struct Toolbar {
    panel: Panel,
    /// 保留：M1.5 要找地址栏做"聚焦/选中全部"。
    #[allow(dead_code)]
    layout: BoxLayout,
    back: LabelButton,
    forward: LabelButton,
    /// M1.6 要在加载中把 ⟳ 换成 ✕（停止加载）。
    #[allow(dead_code)]
    reload: LabelButton,
    /// 主页按钮：M3 接书签/设置后才是配置项。
    #[allow(dead_code)]
    home: LabelButton,
    /// 收藏本网站（☆）。已收藏时显示 ★。
    star: LabelButton,
    /// 书签栏显隐开关。
    #[allow(dead_code)]
    bookmark_bar: LabelButton,
    /// 历史入口。
    #[allow(dead_code)]
    history: LabelButton,
    /// 身份空间入口。
    #[allow(dead_code)]
    space: LabelButton,
    /// 扩展管理入口（🧩）。
    #[allow(dead_code)]
    extension: LabelButton,
    /// 更新角标（⬆）：发现新版本时高亮（M6.5）。
    #[allow(dead_code)]
    update: LabelButton,
    address: Textfield,
    _delegates: Vec<ButtonDelegate>,
    _address_delegate: TextfieldDelegate,
    _row_delegate: PanelDelegate,
}

impl Toolbar {
    /// 建工具栏并把自身挂进根面板。行高由 `RowDelegate(TOOLBAR_H)` 钉住。
    pub fn create(parent: &mut Panel) -> Result<Self> {
        let mut rd = RowDelegate::new(TOOLBAR_H);
        let panel =
            panel_create(Some(&mut rd)).ok_or_else(|| anyhow!("panel_create 返回空（工具栏）"))?;
        let settings = BoxLayoutSettings {
            horizontal: 1,
            between_child_spacing: 6,
            default_flex: 0,
            ..Default::default()
        };
        let layout = panel
            .set_to_box_layout(Some(&settings))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（工具栏）"))?;

        let mut back_d = BackDelegate::new();
        let back = label_button_create(Some(&mut back_d), Some(&CefString::from("←")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（后退）"))?;
        let mut forward_d = ForwardDelegate::new();
        let forward = label_button_create(Some(&mut forward_d), Some(&CefString::from("→")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（前进）"))?;
        let mut reload_d = ReloadDelegate::new();
        let reload = label_button_create(Some(&mut reload_d), Some(&CefString::from("⟳")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（刷新）"))?;
        let mut home_d = HomeDelegate::new();
        let home = label_button_create(Some(&mut home_d), Some(&CefString::from("⌂")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（主页）"))?;
        let mut star_d = StarDelegate::new();
        let star = label_button_create(Some(&mut star_d), Some(&CefString::from("☆")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（收藏）"))?;
        let mut bmb_d = BookmarkBarDelegate::new();
        let bmb = label_button_create(Some(&mut bmb_d), Some(&CefString::from("▤")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（书签栏开关）"))?;
        let mut his_d = HistoryDelegate::new();
        let history = label_button_create(Some(&mut his_d), Some(&CefString::from("🕘")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（历史）"))?;
        let mut sp_d = SpaceDelegate::new();
        let space = label_button_create(Some(&mut sp_d), Some(&CefString::from("◉")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（身份空间）"))?;
        let mut ext_d = ExtensionDelegate::new();
        let extension = label_button_create(Some(&mut ext_d), Some(&CefString::from("🧩")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（扩展管理）"))?;
        let mut upd_d = UpdateDelegate::new();
        let update = label_button_create(Some(&mut upd_d), Some(&CefString::from("⬆")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（更新角标）"))?;
        let delegates: Vec<ButtonDelegate> = vec![
            back_d, forward_d, reload_d, home_d, star_d, bmb_d, his_d, sp_d, ext_d, upd_d,
        ];

        let mut addr_d = AddressDelegate::new();
        let address = textfield_create(Some(&mut addr_d))
            .ok_or_else(|| anyhow!("textfield_create 返回空"))?;
        // **不要调 `set_font_list`**：CEF 158 的 Textfield 走这条路会撞 Chromium 的
        // DCHECK，进程直接 EXC_BREAKPOINT（栈落在 cef_textfield_create 附近，
        // 看着像"创建失败"，其实是设字体时死的）。默认字体即可。

        // 顺序 = 视觉顺序：← → ⟳ ⌂ | [地址栏] | ☆ 收藏 | ▤ 书签栏 | 🕘 历史 | ◉ 空间 | 🧩 扩展。
        // 地址栏必须在收藏键**之前**入列：箱式布局按子视图顺序排，
        // 先加收藏键就会跑到地址栏左边（第一版就是这样，看着像"收藏键跑到前面了"）。
        for b in [&back, &forward, &reload, &home] {
            b.set_minimum_size(Some(&Size {
                width: NAV_BTN_W,
                height: TOOLBAR_H - 14,
            }));
            let mut v = View::from(b);
            panel.add_child_view(Some(&mut v));
            layout.set_flex_for_view(Some(&mut v), 0);
        }
        let mut av = View::from(&address);
        panel.add_child_view(Some(&mut av));
        layout.set_flex_for_view(Some(&mut av), 1);
        View::from(&address).set_background_color(BG_ADDRESS);
        for b in [&star, &bmb, &history, &space, &extension, &update] {
            b.set_minimum_size(Some(&Size {
                width: NAV_BTN_W,
                height: TOOLBAR_H - 14,
            }));
            let mut v = View::from(b);
            panel.add_child_view(Some(&mut v));
            layout.set_flex_for_view(Some(&mut v), 0);
        }

        View::from(&panel).set_background_color(BG_TOOLBAR);
        let mut pv = View::from(&panel);
        parent.add_child_view(Some(&mut pv));
        panel.layout();

        Ok(Self {
            panel,
            layout,
            back,
            forward,
            reload,
            home,
            star,
            bookmark_bar: bmb,
            history,
            space,
            extension,
            update,
            address,
            _delegates: delegates,
            _address_delegate: addr_d,
            _row_delegate: rd,
        })
    }

    /// 地址栏显示当前 URL。
    ///
    /// "不覆盖正在编辑的文本"是刻意省略的：判断用户是否在输入要查光标/焦点状态，
    /// 先按 Chrome 的简单策略——地址一变就覆盖。
    pub fn set_address(&self, url: &str) {
        self.address.set_text(Some(&CefString::from(url)));
    }

    /// 读回地址栏里的真实文本（诊断用：区分"写入错了"还是"读取错了"）。
    pub fn address_text(&self) -> String {
        let raw = self.address.text();
        CefString::from(&raw).to_string()
    }

    /// 地址栏此刻是否持有键盘焦点。
    ///
    /// 这是"用户正在编辑地址栏"的**可靠判据**：
    /// `ViewDelegate::on_focus` 在 Textfield 上实测不触发（macOS 上焦点
    /// 直接落在 native view 上，没走 CEF 的视图焦点回调），
    /// 而 `CefView::HasFocus()` 直接问视图状态，可用。
    pub fn address_has_focus(&self) -> bool {
        View::from(&self.address).has_focus() != 0
    }

    /// 让地址栏拿到键盘焦点。
    ///
    /// 走 CEF 的 `CefView::RequestFocus()`（macOS 下让 native view 成为
    /// first responder）。真实用户点击地址栏时走的是同一条 AppKit 路径，
    /// 但那是**事件驱动**的：窗口不在前台时第一次点击只会激活窗口，
    /// 事件被系统吞掉，自动化环境里没法稳定复现。所以对"聚焦"这件事
    /// 用 CEF 官方 API 是更确定的手段。
    pub fn focus_address(&self) {
        View::from(&self.address).request_focus();
    }

    /// 地址栏是否可聚焦（未 disable 时应恒为真）。
    pub fn address_is_focusable(&self) -> bool {
        View::from(&self.address).is_focusable() != 0
    }

    /// 切换「刷新 ⟳」与「停止 ✕」。加载中显示 ✕。
    pub fn set_loading(&self, loading: bool) {
        let (text, color) = if loading {
            ("✕", COLOR_NAV_ON)
        } else {
            ("⟳", COLOR_NAV_ON)
        };
        self.reload.set_text(Some(&CefString::from(text)));
        self.reload.set_text_color(ButtonState::NORMAL, color);
        self.panel.layout();
    }

    /// 刷新按钮当前显示的字符（"⟳" 或 "✕"），验收用。
    pub fn reload_button_text(&self) -> String {
        let raw = self.reload.text();
        CefString::from(&raw).to_string()
    }

    /// 后退/前进按钮的可用态。
    pub fn set_nav_state(&self, can_back: bool, can_forward: bool) {
        View::from(&self.back).set_enabled(if can_back { 1 } else { 0 });
        View::from(&self.forward).set_enabled(if can_forward { 1 } else { 0 });
        // 未启用时置灰，否则看起来像"能点但没反应"。
        self.back.set_text_color(
            ButtonState::NORMAL,
            if can_back {
                COLOR_NAV_ON
            } else {
                COLOR_NAV_OFF
            },
        );
        self.forward.set_text_color(
            ButtonState::NORMAL,
            if can_forward {
                COLOR_NAV_ON
            } else {
                COLOR_NAV_OFF
            },
        );
    }

    /// 切换「☆ 未收藏」与「★ 已收藏」。
    ///
    /// 判据是**活动标签当前的网址**是否在全局书签库里——
    /// 切标签、跳转页面都要跟着变，否则星标会骗人。
    pub fn set_star(&self, bookmarked: bool) {
        let (text, color) = if bookmarked {
            ("★", COLOR_STAR_ON)
        } else {
            ("☆", COLOR_NAV_ON)
        };
        // 状态没变就别重排：每次导航都会调一次。
        if self.star_text() == text {
            return;
        }
        self.star.set_text(Some(&CefString::from(text)));
        self.star.set_text_color(ButtonState::NORMAL, color);
        self.panel.layout();
    }

    /// 星标按钮当前显示的字符（"☆" 或 "★"），验收用。
    pub fn star_text(&self) -> String {
        let raw = self.star.text();
        CefString::from(&raw).to_string()
    }

    /// 更新角标点亮：灰色占位「⬆」变高亮「⬆ v<新版>」（M6.5）。
    /// 必须在 UI 线程调用（由 update_check 的 BadgeTask 保证）。
    pub fn set_update_available(&self, version: &str) {
        let text = format!("⬆ v{version}");
        self.update.set_text(Some(&CefString::from(text.as_str())));
        self.update
            .set_text_color(ButtonState::NORMAL, COLOR_UPDATE_ON);
    }

    /// 更新角标当前文本（验收用）。
    #[allow(dead_code)]
    pub fn update_text(&self) -> String {
        let raw = self.update.text();
        CefString::from(&raw).to_string()
    }

    /// 供 `cef_shell` 交给根面板钉高度用（`Panel` 是引用计数句柄，clone 安全）。
    pub fn panel_ref(&self) -> Panel {
        self.panel.clone()
    }

    /// 自身 bounds，仅用于诊断（行高是否真的被布局兑现）。
    pub fn panel_bounds(&self) -> (i32, i32, i32, i32) {
        let b = View::from(&self.panel).bounds();
        (b.x, b.y, b.width, b.height)
    }

    /// 子视图在**工具栏内**的坐标（原点左上）。自动化点击靠它，不靠按 flex 手算。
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

    pub fn relayout(&self) {
        self.panel.layout();
    }
}

// --- 书签栏 ---------------------------------------------------------------

/// 书签栏上的一项（来自**全局书签库** `core-bookmarks`）。
///
/// 数据不是写死的样例：`Bookmarks::refresh()` 每次都从
/// `<数据目录>/global/bookmarks.json` 重读，收藏/取消收藏后重建。
#[derive(Clone)]
struct BarEntry {
    /// 显示名。
    name: String,
    /// 网址；文件夹为 `None`。
    url: Option<String>,
    /// 是不是文件夹（文件夹在栏上显示成 `▸ 名字`）。
    is_folder: bool,
}

thread_local! {
    /// 书签栏的数据源（顺序＝按钮顺序）。
    ///
    /// 委托是**无状态**的：它只从视图 id 拿到下标，再回来查这张表。
    /// 这样 CEF 持有委托之后，书签增删都不用改委托（CEF 持有委托后字段改不了）。
    static BAR: RefCell<Vec<BarEntry>> = const { RefCell::new(Vec::new()) };
}

wrap_button_delegate! {
    struct BookmarkDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, button: Option<&mut Button>) {
            let Some(b) = button else { return };
            let idx = View::from(&*b).id().max(0) as usize;
            bookmark_pressed(idx);
        }
    }
}

// 空书签栏时的提示按钮：点了什么也不做。
wrap_button_delegate! {
    struct BookmarkHintDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            tracing::info!("书签栏：提示项（书签栏还是空的）");
        }
    }
}

// 书签栏尾部的「导入书签」按钮。
//
// Chrome 的导入入口在书签管理器里；我们没有独立的书签管理器窗口，
// 所以把入口放在**书签栏末尾**——这是用户想到"导入书签"时最容易找的位置
// （跟 Chrome「书签栏 → 右键 → 导入」同位置）。
wrap_button_delegate! {
    struct BookmarkImportDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::cef_shell::import_bookmarks_from_chrome();
        }
    }
}

/// 点击书签栏某一项：网址直接导航，文件夹暂时只记日志（M3 做展开）。
fn bookmark_pressed(idx: usize) {
    let entry = BAR.with(|s| s.borrow().get(idx).cloned());
    let Some(e) = entry else {
        tracing::warn!("书签栏：第 {idx} 项不存在");
        return;
    };
    match e.url {
        Some(u) => {
            tracing::info!("书签栏：打开 {} → {u}", e.name);
            navigate_active(&u);
        }
        None => tracing::info!("书签栏：{}（文件夹，展开待 M3 实现）", e.name),
    }
}

/// 从全局书签库读出书签栏要显示的项。
fn load_bar_entries() -> Vec<BarEntry> {
    let Some(svc) = crate::bookmarks::service() else {
        tracing::warn!("书签栏：拿不到书签库（数据目录不可用），书签栏为空");
        return Vec::new();
    };
    svc.bar_items()
        .into_iter()
        .map(|i| BarEntry {
            name: i.name,
            url: i.url,
            is_folder: i.is_folder,
        })
        .collect()
}

/// 从 URL 造一个书签标题。
///
/// 收藏时手上只有 URL（页面标题在 `TabStrip` 里，取出来还要跨模块反查）。
/// 先按"域名 + 路径末段"给个能认出来的短标签，M3 接书签存储时再换成真实标题。
pub fn label_for_url(url: &str) -> String {
    let no_hash = url.split('#').next().unwrap_or(url);
    let no_query = no_hash.split('?').next().unwrap_or(no_hash);
    let body = no_query
        .strip_prefix("https://")
        .or_else(|| no_query.strip_prefix("http://"))
        .or_else(|| no_query.strip_prefix("file://"))
        .unwrap_or(no_query);
    let tail = body.rsplit('/').find(|s| !s.is_empty()).unwrap_or(body);
    let host = body.split('/').next().unwrap_or(body);
    // `file:///a/b/tab-a.html` 的 host 是空串：此时用"上两级路径"当标签，
    // 只留文件名会把一排书签全变成同名（`/tab-a.html` 就是这样来的）。
    let label = if host.is_empty() {
        let segs: Vec<&str> = body.split('/').filter(|s| !s.is_empty()).collect();
        match segs.len() {
            0 => body.to_string(),
            1 => segs[0].to_string(),
            n => format!("{}/{}", segs[n - 2], segs[n - 1]),
        }
    } else if tail.is_empty() || tail == host {
        host.to_string()
    } else {
        format!("{host}/{tail}")
    };
    let mut chars = label.chars();
    let head: String = chars.by_ref().take(18).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

pub struct Bookmarks {
    panel: Panel,
    /// 书签增删后要重算宽度。
    #[allow(dead_code)]
    layout: BoxLayout,
    /// 当前的按钮（刷新时整排重建）。
    buttons: Vec<LabelButton>,
    /// 按钮委托：必须与按钮同寿命，否则 CEF 回调会打到已释放的委托上。
    delegates: Vec<ButtonDelegate>,
    _row_delegate: PanelDelegate,
}

impl Bookmarks {
    /// 建书签栏，但**不挂任何父面板**。
    ///
    /// 默认是隐藏的（顶栏只留两行），由 `cef_shell::TabSet` 在用户点开关时
    /// 把它加进/移出根面板。所以这里不能像另外两行那样自己 `add_child_view`。
    pub fn create() -> Result<Self> {
        let mut rd = RowDelegate::new(BOOKMARK_H);
        let panel =
            panel_create(Some(&mut rd)).ok_or_else(|| anyhow!("panel_create 返回空（书签栏）"))?;
        let settings = BoxLayoutSettings {
            horizontal: 1,
            between_child_spacing: 10,
            default_flex: 0,
            ..Default::default()
        };
        let layout = panel
            .set_to_box_layout(Some(&settings))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（书签栏）"))?;

        View::from(&panel).set_background_color(BG_BOOKMARK);

        let mut bm = Self {
            panel,
            layout,
            buttons: Vec::new(),
            delegates: Vec::new(),
            _row_delegate: rd,
        };
        bm.refresh();
        Ok(bm)
    }

    /// 按**当前书签库**重建整排按钮。
    ///
    /// 收藏/取消收藏之后必须重画：条目数量、名字都会变。
    /// CEF 的 `Panel` 不会自动清空子视图，所以先摘掉旧的再放新的。
    pub fn refresh(&mut self) {
        let old = std::mem::take(&mut self.buttons);
        for b in old {
            let mut v = View::from(&b);
            self.panel.remove_child_view(Some(&mut v));
        }
        self.delegates.clear();

        let entries = load_bar_entries();
        BAR.with(|c| *c.borrow_mut() = entries.clone());
        tracing::info!("书签栏：重建，共 {} 项", entries.len());

        if entries.is_empty() {
            // Chrome 是干脆不显示空书签栏；这里给一句引导，免得用户以为功能坏了。
            let mut d = BookmarkHintDelegate::new();
            if let Some(b) = label_button_create(
                Some(&mut d),
                Some(&CefString::from("（书签栏为空 · 点工具栏的 ☆ 收藏本页）")),
            ) {
                b.set_minimum_size(Some(&Size {
                    width: 260,
                    height: BOOKMARK_H - 10,
                }));
                b.set_text_color(ButtonState::NORMAL, COLOR_BOOKMARK_DIM);
                b.set_enabled(0);
                let mut v = View::from(&b);
                v.set_id(-1);
                self.panel.add_child_view(Some(&mut v));
                self.layout.set_flex_for_view(Some(&mut v), 0);
                self.buttons.push(b);
                self.delegates.push(d);
            }
            self.add_import_button();
            self.panel.layout();
            return;
        }

        for (i, e) in entries.iter().enumerate() {
            let label = if e.is_folder {
                format!("▸ {}", e.name)
            } else {
                e.name.clone()
            };
            let mut d = BookmarkDelegate::new();
            let Some(b) = label_button_create(Some(&mut d), Some(&CefString::from(label.as_str())))
            else {
                tracing::warn!("书签按钮创建失败：{label}");
                continue;
            };
            b.set_minimum_size(Some(&Size {
                width: 96,
                height: BOOKMARK_H - 10,
            }));
            b.set_text_color(ButtonState::NORMAL, COLOR_BOOKMARK);
            let mut v = View::from(&b);
            // 视图 id 用**下标**：书签节点 id 未必是数字，用下标最稳，
            // 点击时再用下标回 `BAR` 里查条目。
            v.set_id(i as ::std::os::raw::c_int);
            self.panel.add_child_view(Some(&mut v));
            self.layout.set_flex_for_view(Some(&mut v), 0);
            self.buttons.push(b);
            self.delegates.push(d);
        }
        self.add_import_button();
        self.panel.layout();
    }

    /// 在书签栏末尾挂上「导入书签」按钮。
    ///
    /// 常驻在末尾（空栏时也在），因为"导入"是**入口**——
    /// 用户第一次用的时候书签栏正是空的，那时最需要这个按钮。
    fn add_import_button(&mut self) {
        let mut d = BookmarkImportDelegate::new();
        let Some(b) = label_button_create(Some(&mut d), Some(&CefString::from("⇩ 导入")))
        else {
            tracing::warn!("书签栏：导入按钮创建失败");
            return;
        };
        b.set_minimum_size(Some(&Size {
            width: 72,
            height: BOOKMARK_H - 10,
        }));
        b.set_text_color(ButtonState::NORMAL, COLOR_BOOKMARK_DIM);
        let mut v = View::from(&b);
        v.set_id(-2);
        self.panel.add_child_view(Some(&mut v));
        self.layout.set_flex_for_view(Some(&mut v), 0);
        self.buttons.push(b);
        self.delegates.push(d);
    }

    pub fn panel_ref(&self) -> Panel {
        self.panel.clone()
    }

    pub fn panel_bounds(&self) -> (i32, i32, i32, i32) {
        let b = View::from(&self.panel).bounds();
        (b.x, b.y, b.width, b.height)
    }

    /// 子视图在**书签栏内**的坐标（原点左上）。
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

    /// 「导入书签」按钮的显示文本（验收用：确认按钮真的建出来了）。
    pub fn import_button_text(&self) -> Option<String> {
        self.buttons.last().map(|b| {
            let raw = b.text();
            CefString::from(&raw).to_string()
        })
    }

    pub fn relayout(&self) {
        self.panel.layout();
    }
}

// --- 根面板 ---------------------------------------------------------------

/// 顶部三层的根面板：窗口的**唯一直接子视图**，内部纵向箱式布局。
///
/// 行高顺序与 flex 都在这里定，避免三个模块各自猜"我在第几行"。
pub struct ChromeRoot {
    panel: Panel,
    layout: BoxLayout,
    _delegate: PanelDelegate,
}

impl ChromeRoot {
    pub fn create() -> Result<Self> {
        let mut d = RowDelegate::new(CHROME_H);
        let panel =
            panel_create(Some(&mut d)).ok_or_else(|| anyhow!("panel_create 返回空（顶栏根）"))?;
        let settings = BoxLayoutSettings {
            horizontal: 0, // 纵向
            between_child_spacing: 0,
            default_flex: 0,
            // **交叉轴必须显式拉伸**：默认是"按 preferred 宽度"排，
            // 实测三行宽度变成 259/189/732（各自内容的宽度），而不是窗口宽 1280。
            cross_axis_alignment: AxisAlignment::STRETCH,
            ..Default::default()
        };
        let layout = panel
            .set_to_box_layout(Some(&settings))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（顶栏根）"))?;
        Ok(Self {
            panel,
            layout,
            _delegate: d,
        })
    }

    /// 作为三行的父面板。三个模块的 `create(parent)` 都要它。
    pub fn as_parent(&self) -> Panel {
        self.panel.clone()
    }

    /// 挂到窗口。**必须最后调用**：后加者在上层，否则三行会被页面盖住。
    pub fn attach(&mut self, window: &mut Window) {
        let mut v = View::from(&self.panel);
        window.add_child_view(Some(&mut v));
        self.panel.layout();
    }

    /// 把一行的 flex 钉成 0（固定高度，高度取该行委托的 `preferred_size`）。
    ///
    /// **只设 flex，不再 `add_child_view`**：三个模块的 `create(parent)` 已经把自己
    /// 挂进根面板了，这里再挂一次会变成同一视图的两个父亲。
    pub fn pin_row(&self, row: &mut View) {
        self.layout.set_flex_for_view(Some(row), 0);
    }

    /// 把一行挂回根面板（书签栏展开）。
    ///
    /// 收起时用 `remove_row` 摘掉——箱式布局会跳过不在子视图列表里的视图，
    /// 这是"真正少一行"的唯一做法（`set_visible(0)` 仍会占高度）。
    pub fn add_row(&self, row: &mut View) {
        self.panel.add_child_view(Some(row));
        self.layout.set_flex_for_view(Some(row), 0);
    }

    /// 从根面板摘掉一行（书签栏收起）。
    pub fn remove_row(&self, row: &mut View) {
        self.panel.remove_child_view(Some(row));
    }

    pub fn layout(&self) {
        self.panel.layout();
    }

    /// 诊断用：根面板被窗口拉伸后的真实 bounds。
    #[allow(dead_code)]
    pub fn panel_bounds(&self) -> (i32, i32, i32, i32) {
        let b = View::from(&self.panel).bounds();
        (b.x, b.y, b.width, b.height)
    }
}

// --- 保存密码气泡（独立 Views 小窗）----------------------------------------

/// 气泡小窗尺寸。
const PROMPT_W: i32 = 360;
const PROMPT_H: i32 = 190;

/// 气泡的背景与文字色。
const BG_PROMPT: u32 = 0xFFFF_FFFF;
const COLOR_PROMPT_TITLE: u32 = 0xFF20_2124;
const COLOR_PROMPT_BODY: u32 = 0xFF5F_6368;

// 气泡小窗的窗口委托：只管尺寸与居中。
//
// **不能复用主窗口的 `SimpleWindowDelegate`**：那个的
// `on_window_bounds_changed` 会去调 `relayout()`（重排主窗口的顶栏与子浏览器），
// 气泡窗口尺寸一变就会把主界面重排一遍。
wrap_window_delegate! {
    struct PromptWindowDelegate {}
    impl ViewDelegate {}
    impl PanelDelegate {}
    impl WindowDelegate {
        fn initial_bounds(&self, _window: Option<&mut Window>) -> Rect {
            Rect {
                x: 0,
                y: 0,
                width: PROMPT_W,
                height: PROMPT_H,
            }
        }

        fn on_window_created(&self, window: Option<&mut Window>) {
            if let Some(w) = window {
                w.center_window(None);
            }
        }
    }
}

// 两个动作按钮的委托。
wrap_button_delegate! {
    struct PromptSaveDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::cef_shell::prompt_accept();
        }
    }
}

wrap_button_delegate! {
    struct PromptDismissDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::cef_shell::prompt_dismiss();
        }
    }
}

// 填充气泡的两个动作按钮（M5.3）。
wrap_button_delegate! {
    struct PromptFillDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::cef_shell::fill_accept();
        }
    }
}

wrap_button_delegate! {
    struct PromptFillDismissDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::cef_shell::fill_dismiss();
        }
    }
}

/// 气泡种类：决定标题、按钮文案与按钮回调。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BubbleKind {
    /// 保存密码（捕获后确认）。
    Save,
    /// 填充密码（登录页加载且有候选）。
    Fill,
}

impl BubbleKind {
    fn title(self) -> &'static str {
        match self {
            BubbleKind::Save => "保存密码？",
            BubbleKind::Fill => "填充密码？",
        }
    }

    fn accept_label(self) -> &'static str {
        match self {
            BubbleKind::Save => "保存",
            BubbleKind::Fill => "填充",
        }
    }

    fn dismiss_label(self) -> &'static str {
        match self {
            BubbleKind::Save => "不保存",
            BubbleKind::Fill => "忽略",
        }
    }
}

/// 保存密码气泡：**独立的顶层窗口**，不是主窗口里的一个视图。
///
/// 为什么要独立窗口：DoD 明确要求"以独立 Views 小窗呈现"。
/// 放在主窗口里会挡住页面，而且主窗口最小化/移动时气泡会跟着跑；
/// 独立窗口可以被系统正常地置顶、聚焦、关掉。
///
/// 生命周期：`cef_shell` 的 `PROMPT` thread_local 持有它，
/// 关掉时把 `Option` 置 `None` 即可释放视图。
pub struct SavePromptWindow {
    /// 顶层窗口。必须持有：CEF 的窗口是引用计数的，
    /// 不持有的话创建完立刻就被回收，窗口一闪就没。
    window: Window,
    /// 窗口委托（裸指针语义，必须活到窗口销毁）。
    _delegate: WindowDelegate,
    /// 气泡面板。
    _panel: Panel,
    /// 按钮与它们的委托。
    _buttons: Vec<LabelButton>,
    _button_delegates: Vec<ButtonDelegate>,
    /// 气泡在屏幕上的位置（左上 x/y + 宽/高）。
    ///
    /// 为什么要记：气泡是独立窗口，不在主窗口坐标系里。
    /// 要用真实鼠标点它的按钮，必须知道它的**绝对屏幕坐标**。
    screen: (f64, f64, f64, f64),
}

impl SavePromptWindow {
    /// 建一个保存密码气泡（M1 DoD 入口，等价于 `create_bubble(Save, ..)`）。
    pub fn create(site: &str, user: &str) -> Result<Self> {
        Self::create_bubble(BubbleKind::Save, site, user)
    }

    /// 建一个填充密码气泡（M5.3）。
    pub fn create_fill(site: &str, user: &str) -> Result<Self> {
        Self::create_bubble(BubbleKind::Fill, site, user)
    }

    /// 建一个气泡小窗。`site` 是站点显示名，`user` 是用户名。
    fn create_bubble(kind: BubbleKind, site: &str, user: &str) -> Result<Self> {
        let mut wd = PromptWindowDelegate::new();
        let window = window_create_top_level(Some(&mut wd))
            .ok_or_else(|| anyhow!("window_create_top_level 返回空（气泡小窗）"))?;

        // 面板：纵向排 标题 / 站点 / 用户名 / 按钮行。
        let mut rd = RowDelegate::new(PROMPT_H);
        let panel =
            panel_create(Some(&mut rd)).ok_or_else(|| anyhow!("panel_create 返回空（气泡）"))?;
        let settings = BoxLayoutSettings {
            horizontal: 0, // 纵向
            between_child_spacing: 8,
            default_flex: 0,
            ..Default::default()
        };
        let layout = panel
            .set_to_box_layout(Some(&settings))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（气泡）"))?;

        let mut buttons: Vec<LabelButton> = Vec::new();
        let mut delegates: Vec<ButtonDelegate> = Vec::new();

        // 三行文字。用 LabelButton 当纯文字标签——cef-rs 158 **没有** Label 控件，
        // 只有 LabelButton（Button 的子类）。把按钮设为不可用即可去掉按钮外观。
        let lines = [
            (kind.title().to_string(), COLOR_PROMPT_TITLE),
            (format!("网站：{site}"), COLOR_PROMPT_BODY),
            (format!("用户名：{user}"), COLOR_PROMPT_BODY),
        ];
        for (text, color) in lines {
            let mut d = TextOnlyDelegate::new();
            let Some(b) = label_button_create(Some(&mut d), Some(&CefString::from(&text[..])))
            else {
                tracing::warn!("气泡文字行创建失败：{text}");
                continue;
            };
            b.set_text_color(ButtonState::NORMAL, color);
            b.set_text_color(ButtonState::HOVERED, color);
            b.set_text_color(ButtonState::DISABLED, color);
            b.set_enabled(0);
            let mut v = View::from(&b);
            panel.add_child_view(Some(&mut v));
            layout.set_flex_for_view(Some(&mut v), 0);
            buttons.push(b);
            delegates.push(d);
        }

        // 按钮行：横向排两个按钮。
        let mut row_delegate = RowDelegate::new(32);
        let row = panel_create(Some(&mut row_delegate))
            .ok_or_else(|| anyhow!("panel_create 返回空（气泡按钮行）"))?;
        let row_settings = BoxLayoutSettings {
            horizontal: 1,
            between_child_spacing: 8,
            default_flex: 0,
            ..Default::default()
        };
        let row_layout = row
            .set_to_box_layout(Some(&row_settings))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（气泡按钮行）"))?;

        // 按钮委托按气泡种类接到不同回调（保存 → vault；填充 → 注入表单）。
        let (mut save_d, mut dismiss_delegate) = match kind {
            BubbleKind::Save => (PromptSaveDelegate::new(), PromptDismissDelegate::new()),
            BubbleKind::Fill => (PromptFillDelegate::new(), PromptFillDismissDelegate::new()),
        };
        let save = label_button_create(
            Some(&mut save_d),
            Some(&CefString::from(kind.accept_label())),
        )
        .ok_or_else(|| anyhow!("label_button_create 返回空（气泡保存）"))?;
        save.set_text_color(ButtonState::NORMAL, COLOR_PROMPT_TITLE);
        save.set_minimum_size(Some(&Size {
            width: 80,
            height: 28,
        }));
        let mut sv = View::from(&save);
        row.add_child_view(Some(&mut sv));
        row_layout.set_flex_for_view(Some(&mut sv), 1);

        let dismiss = label_button_create(
            Some(&mut dismiss_delegate),
            Some(&CefString::from(kind.dismiss_label())),
        )
        .ok_or_else(|| anyhow!("label_button_create 返回空（气泡不保存）"))?;
        dismiss.set_text_color(ButtonState::NORMAL, COLOR_PROMPT_BODY);
        dismiss.set_minimum_size(Some(&Size {
            width: 80,
            height: 28,
        }));
        let mut dv = View::from(&dismiss);
        row.add_child_view(Some(&mut dv));
        row_layout.set_flex_for_view(Some(&mut dv), 1);

        buttons.push(save);
        buttons.push(dismiss);
        delegates.push(save_d);
        delegates.push(dismiss_delegate);

        let mut rv = View::from(&row);
        panel.add_child_view(Some(&mut rv));
        layout.set_flex_for_view(Some(&mut rv), 0);
        row.layout();

        View::from(&panel).set_background_color(BG_PROMPT);
        panel.layout();

        // 挂到窗口并显示。
        let mut pv = View::from(&panel);
        window.add_child_view(Some(&mut pv));
        window.show();

        // 记下屏幕坐标（Views 的原点在左上，与 CGEvent 全局坐标一致）。
        let sb = View::from(&window).bounds_in_screen();
        let screen = (sb.x as f64, sb.y as f64, sb.width as f64, sb.height as f64);

        Ok(Self {
            window,
            _delegate: wd,
            _panel: panel,
            _buttons: buttons,
            _button_delegates: delegates,
            screen,
        })
    }

    /// 气泡在屏幕上的位置（绝对坐标）。
    pub fn screen_rect(&self) -> (f64, f64, f64, f64) {
        self.screen
    }

    /// 关闭气泡小窗。
    ///
    /// 用 **AppKit 的 `performClose:`** 而不是 `CefWindow::Close()`：
    /// 后者会走到 `quit_message_loop` 那条路（主窗口关窗时正是靠它退出），
    /// 气泡误关掉整个应用就太难查了。AppKit 这条路只关这一个 NSWindow。
    pub fn dismiss(&self, reason: &str) {
        #[cfg(target_os = "macos")]
        {
            let handle = self.window.window_handle();
            if !handle.is_null() {
                let win = crate::macos_ns::ns_window_of(handle);
                if !win.is_null() {
                    crate::macos_ns::perform_close(win);
                }
            }
        }
        tracing::info!("气泡小窗已关闭（{reason}）");
    }
}

wrap_button_delegate! {
    struct TextOnlyDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {}
}

// --- 历史窗口（独立顶层窗口）---------------------------------------------

/// 历史窗口尺寸。
const HISTORY_W: i32 = 560;
const HISTORY_H: i32 = 460;

/// 历史窗口的配色。
const BG_HISTORY: u32 = 0xFFFF_FFFF;
const COLOR_HISTORY_TITLE: u32 = 0xFF20_2124;
const COLOR_HISTORY_BODY: u32 = 0xFF5F_6368;
const COLOR_HISTORY_URL: u32 = 0xFF1A_73E8;

/// 历史视图的范围。
///
/// ADR-002 的两条要求在这里落地：
/// - `Current`：**只看当前空间**——A 空间访问的网址不会出现在这里；
/// - `All`：**聚合视图**——跨空间合并读取，每行带**空间色标**。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryScope {
    Current,
    All,
}

/// 历史列表里的一行。
#[derive(Clone)]
struct HistoryEntry {
    /// 网址（点击时导航过去）。
    url: String,
    /// 显示标题（没有标题就用网址生成的短标签）。
    title: String,
    /// 相对时间（"3 分钟前"）。
    time_text: String,
    /// 归属空间（聚合视图里上色用）。
    space: SpaceId,
}

thread_local! {
    /// 历史列表的数据源（顺序＝行顺序）。
    ///
    /// 委托是**无状态**的：它只从视图 id 拿到下标，再回来查这张表——
    /// 与书签栏 `BAR` 同一套路（CEF 持有委托之后字段就改不了了）。
    static HISTORY_ENTRIES: RefCell<Vec<HistoryEntry>> = const { RefCell::new(Vec::new()) };
}

/// 取第 `idx` 条历史的网址（点击条目时用）。
pub(crate) fn history_entry_url(idx: usize) -> Option<String> {
    HISTORY_ENTRIES.with(|c| c.borrow().get(idx).map(|e| e.url.clone()))
}

// 切到"本空间"。
wrap_button_delegate! {
    struct HistoryScopeCurrentDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::cef_shell::history_set_scope(HistoryScope::Current);
        }
    }
}

// 切到"全部历史"（聚合视图）。
wrap_button_delegate! {
    struct HistoryScopeAllDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::cef_shell::history_set_scope(HistoryScope::All);
        }
    }
}

// 关闭历史窗口。
wrap_button_delegate! {
    struct HistoryCloseDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::cef_shell::close_history_window();
        }
    }
}

// 点某一条历史：在当前标签打开它，然后关掉历史窗口。
wrap_button_delegate! {
    struct HistoryEntryDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, button: Option<&mut Button>) {
            let Some(b) = button else { return };
            let idx = View::from(&*b).id().max(0) as usize;
            crate::cef_shell::history_entry_pressed(idx);
        }
    }
}

// 历史窗口的窗口委托：只管尺寸与居中。
//
// 不复用主窗口的 `SimpleWindowDelegate`：那个的 `on_window_bounds_changed`
// 会去重排主界面（见 `SavePromptWindow` 的同款说明）。
wrap_window_delegate! {
    struct HistoryWindowDelegate {}
    impl ViewDelegate {}
    impl PanelDelegate {}
    impl WindowDelegate {
        fn initial_bounds(&self, _window: Option<&mut Window>) -> Rect {
            Rect {
                x: 0,
                y: 0,
                width: HISTORY_W,
                height: HISTORY_H,
            }
        }

        fn on_window_created(&self, window: Option<&mut Window>) {
            if let Some(w) = window {
                w.center_window(None);
            }
        }
    }
}

/// 历史窗口：**独立的顶层窗口**。
///
/// 与保存密码气泡同款：独立窗口能被系统正常置顶/聚焦/关掉，
/// 放在主窗口里会挡住页面。
///
/// 生命周期：`cef_shell` 的 `HISTORY` thread_local 持有它，置 `None` 即释放。
pub struct HistoryWindow {
    /// 顶层窗口（必须持有，否则会被立刻回收）。
    window: Window,
    /// 窗口委托（必须活到窗口销毁）。
    _delegate: WindowDelegate,
    /// 根面板。
    _panel: Panel,
    /// 根布局。
    _layout: BoxLayout,
    /// 列表容器（换范围时整批重建里面的行）。
    body: Panel,
    /// 列表布局。
    _body_layout: BoxLayout,
    /// 当前范围。
    scope: HistoryScope,
    /// 列表里的行视图（重建时整批摘掉）。
    rows: Vec<View>,
    /// 行内控件（色块 / 标题 / 时间）。
    _controls: Vec<LabelButton>,
    /// 行内按钮的委托（必须与控件同寿命）。
    _row_button_delegates: Vec<ButtonDelegate>,
    /// 行面板的委托（钉住行高）。
    _row_panel_delegates: Vec<PanelDelegate>,
    /// 表头按钮：当前范围 / 全部历史。
    scope_current: LabelButton,
    scope_all: LabelButton,
    /// 表头按钮的委托。
    _header_delegates: Vec<ButtonDelegate>,
}

impl HistoryWindow {
    /// 建历史窗口并填好内容。
    pub fn create(scope: HistoryScope) -> Result<Self> {
        let mut wd = HistoryWindowDelegate::new();
        let window = window_create_top_level(Some(&mut wd))
            .ok_or_else(|| anyhow!("window_create_top_level 返回空（历史窗口）"))?;

        let mut rd = RowDelegate::new(HISTORY_H);
        let panel = panel_create(Some(&mut rd))
            .ok_or_else(|| anyhow!("panel_create 返回空（历史窗口）"))?;
        let settings = BoxLayoutSettings {
            horizontal: 0, // 纵向
            between_child_spacing: 6,
            default_flex: 0,
            ..Default::default()
        };
        let layout = panel
            .set_to_box_layout(Some(&settings))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（历史窗口）"))?;

        // --- 表头：标题 + 两个范围按钮 + 关闭 ---
        let mut header_delegate = RowDelegate::new(32);
        let header = panel_create(Some(&mut header_delegate))
            .ok_or_else(|| anyhow!("panel_create 返回空（历史表头）"))?;
        let header_settings = BoxLayoutSettings {
            horizontal: 1,
            between_child_spacing: 8,
            default_flex: 0,
            ..Default::default()
        };
        let header_layout = header
            .set_to_box_layout(Some(&header_settings))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（历史表头）"))?;

        let mut title_d = TextOnlyDelegate::new();
        let title = label_button_create(Some(&mut title_d), Some(&CefString::from("历史")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（历史标题）"))?;
        // 三个状态都要设：禁用态的按钮会用 DISABLED 颜色画，
        // 只设 NORMAL 的话标题会**看不见**（第一版就是这样：标题凭空消失）。
        title.set_text_color(ButtonState::NORMAL, COLOR_HISTORY_TITLE);
        title.set_text_color(ButtonState::HOVERED, COLOR_HISTORY_TITLE);
        title.set_text_color(ButtonState::DISABLED, COLOR_HISTORY_TITLE);
        title.set_enabled(0);
        // 固定宽度：flex=1 的标题按钮在横向箱式布局里被压成了 0 宽
        // （文字被省略成"…"），固定最小宽度才看得见。
        title.set_minimum_size(Some(&Size {
            width: 64,
            height: 26,
        }));
        let mut tv = View::from(&title);
        header.add_child_view(Some(&mut tv));
        header_layout.set_flex_for_view(Some(&mut tv), 0);

        let mut cur_d = HistoryScopeCurrentDelegate::new();
        let scope_current = label_button_create(Some(&mut cur_d), Some(&CefString::from("本空间")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（本空间）"))?;
        scope_current.set_minimum_size(Some(&Size {
            width: 76,
            height: 26,
        }));
        let mut cv = View::from(&scope_current);
        header.add_child_view(Some(&mut cv));
        header_layout.set_flex_for_view(Some(&mut cv), 0);

        let mut all_d = HistoryScopeAllDelegate::new();
        let scope_all = label_button_create(Some(&mut all_d), Some(&CefString::from("全部历史")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（全部历史）"))?;
        scope_all.set_minimum_size(Some(&Size {
            width: 76,
            height: 26,
        }));
        let mut av = View::from(&scope_all);
        header.add_child_view(Some(&mut av));
        header_layout.set_flex_for_view(Some(&mut av), 0);

        let mut close_d = HistoryCloseDelegate::new();
        let close = label_button_create(Some(&mut close_d), Some(&CefString::from("关闭")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（关闭历史）"))?;
        close.set_minimum_size(Some(&Size {
            width: 60,
            height: 26,
        }));
        let mut clv = View::from(&close);
        header.add_child_view(Some(&mut clv));
        header_layout.set_flex_for_view(Some(&mut clv), 0);

        let mut hv = View::from(&header);
        panel.add_child_view(Some(&mut hv));
        layout.set_flex_for_view(Some(&mut hv), 0);

        // --- 列表容器 ---
        let mut body_delegate = RowDelegate::new(HISTORY_H - 60);
        let body = panel_create(Some(&mut body_delegate))
            .ok_or_else(|| anyhow!("panel_create 返回空（历史列表）"))?;
        let body_settings = BoxLayoutSettings {
            horizontal: 0,
            between_child_spacing: 2,
            default_flex: 0,
            ..Default::default()
        };
        let body_layout = body
            .set_to_box_layout(Some(&body_settings))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（历史列表）"))?;
        let mut bv = View::from(&body);
        panel.add_child_view(Some(&mut bv));
        layout.set_flex_for_view(Some(&mut bv), 1);

        View::from(&panel).set_background_color(BG_HISTORY);
        panel.layout();

        // 挂到窗口并显示。
        //
        // **少了这一步窗口就是"存在但看不见"**：内容面板没挂上去时，
        // 窗口是一个没有内容的空壳（第一版就漏了这里，窗口建出来了但屏幕上什么都没有）。
        let mut pv = View::from(&panel);
        window.add_child_view(Some(&mut pv));
        window.show();
        // 居中要**在 show 之后**做：`initial_bounds` 给的是 (0,0)，
        // 窗口创建回调里的居中会被随后的 bounds 设置盖掉（实测停在屏幕左上角）。
        window.center_window(None);
        center_over_main_window(&window, HISTORY_W, HISTORY_H);
        let sb = View::from(&window).bounds_in_screen();
        tracing::info!(
            "历史窗口：已显示，屏幕坐标=({:.0},{:.0},{:.0}×{:.0})",
            sb.x,
            sb.y,
            sb.width,
            sb.height
        );

        let mut win = Self {
            window,
            _delegate: wd,
            _panel: panel,
            _layout: layout,
            body,
            _body_layout: body_layout,
            scope,
            rows: Vec::new(),
            _controls: Vec::new(),
            _row_button_delegates: Vec::new(),
            _row_panel_delegates: Vec::new(),
            scope_current,
            scope_all,
            _header_delegates: vec![cur_d, all_d, close_d],
        };
        win.refresh();
        Ok(win)
    }

    /// 切换范围（本空间 / 全部历史）并重画列表。
    pub fn set_scope(&mut self, scope: HistoryScope) {
        if self.scope == scope {
            return;
        }
        self.scope = scope;
        self.refresh();
    }

    /// 当前范围。
    #[allow(dead_code)]
    pub fn scope(&self) -> HistoryScope {
        self.scope
    }

    /// 按当前范围重画列表。
    fn refresh(&mut self) {
        // 旧行整批摘掉（`Panel` 不会自动清空子视图）。
        for row in std::mem::take(&mut self.rows) {
            let mut v = row;
            self.body.remove_child_view(Some(&mut v));
        }
        self._controls.clear();
        self._row_button_delegates.clear();
        self._row_panel_delegates.clear();

        let entries = load_history_entries(self.scope);
        HISTORY_ENTRIES.with(|c| *c.borrow_mut() = entries.clone());
        tracing::info!("历史窗口：{} 条（范围 {:?}）", entries.len(), self.scope);

        // 当前范围高亮（另一个置灰），一眼看出在看哪一份。
        let (cur_color, all_color) = match self.scope {
            HistoryScope::Current => (COLOR_HISTORY_URL, COLOR_HISTORY_BODY),
            HistoryScope::All => (COLOR_HISTORY_BODY, COLOR_HISTORY_URL),
        };
        self.scope_current
            .set_text_color(ButtonState::NORMAL, cur_color);
        self.scope_all
            .set_text_color(ButtonState::NORMAL, all_color);

        for (i, e) in entries.iter().enumerate() {
            // 每行：色块（空间色标）+ 标题 + 相对时间。
            let mut row_delegate = RowDelegate::new(26);
            let Some(row) = panel_create(Some(&mut row_delegate)) else {
                tracing::warn!("历史窗口：第 {i} 行的面板创建失败");
                continue;
            };
            let row_settings = BoxLayoutSettings {
                horizontal: 1,
                between_child_spacing: 6,
                default_flex: 0,
                ..Default::default()
            };
            let Some(row_layout) = row.set_to_box_layout(Some(&row_settings)) else {
                tracing::warn!("历史窗口：第 {i} 行的布局创建失败");
                continue;
            };

            // 色块：聚合视图里标出这条记录来自哪个空间。
            //
            // **三个状态都要设颜色**：控件是禁用的（不可点），
            // 而禁用的按钮用 DISABLED 颜色画——只设 NORMAL 的话色块会画成灰色，
            // 空间色标就白设了（第一版就是这样：所有色块都是灰的）。
            let mut swatch_d = TextOnlyDelegate::new();
            let Some(swatch) =
                label_button_create(Some(&mut swatch_d), Some(&CefString::from("■")))
            else {
                continue;
            };
            let swatch_color = crate::spaces::space_color(e.space);
            swatch.set_text_color(ButtonState::NORMAL, swatch_color);
            swatch.set_text_color(ButtonState::HOVERED, swatch_color);
            swatch.set_text_color(ButtonState::DISABLED, swatch_color);
            swatch.set_enabled(0);
            swatch.set_minimum_size(Some(&Size {
                width: 16,
                height: 22,
            }));
            let mut swv = View::from(&swatch);
            row.add_child_view(Some(&mut swv));
            row_layout.set_flex_for_view(Some(&mut swv), 0);

            // 聚合视图里标出这条记录来自**哪个空间**（色块旁边写名字）。
            // 本空间视图里这列没意义，不占地方。
            if self.scope == HistoryScope::All {
                let mut name_d = TextOnlyDelegate::new();
                let space_name = crate::spaces::space_name(e.space);
                let Some(name) = label_button_create(
                    Some(&mut name_d),
                    Some(&CefString::from(space_name.as_str())),
                ) else {
                    continue;
                };
                name.set_text_color(ButtonState::NORMAL, COLOR_HISTORY_BODY);
                name.set_text_color(ButtonState::HOVERED, COLOR_HISTORY_BODY);
                name.set_text_color(ButtonState::DISABLED, COLOR_HISTORY_BODY);
                name.set_enabled(0);
                name.set_minimum_size(Some(&Size {
                    width: 64,
                    height: 22,
                }));
                let mut nv = View::from(&name);
                row.add_child_view(Some(&mut nv));
                row_layout.set_flex_for_view(Some(&mut nv), 0);
                self._controls.push(name);
            }

            // 标题（可点）：点了就在当前标签打开这个网址。
            let mut entry_d = HistoryEntryDelegate::new();
            let Some(entry) =
                label_button_create(Some(&mut entry_d), Some(&CefString::from(e.title.as_str())))
            else {
                continue;
            };
            entry.set_text_color(ButtonState::NORMAL, COLOR_HISTORY_TITLE);
            entry.set_minimum_size(Some(&Size {
                width: 380,
                height: 22,
            }));
            let mut ev = View::from(&entry);
            ev.set_id(i as ::std::os::raw::c_int);
            row.add_child_view(Some(&mut ev));
            row_layout.set_flex_for_view(Some(&mut ev), 1);

            // 相对时间。
            let mut time_d = TextOnlyDelegate::new();
            let Some(time) = label_button_create(
                Some(&mut time_d),
                Some(&CefString::from(e.time_text.as_str())),
            ) else {
                continue;
            };
            time.set_text_color(ButtonState::NORMAL, COLOR_HISTORY_BODY);
            time.set_text_color(ButtonState::HOVERED, COLOR_HISTORY_BODY);
            time.set_text_color(ButtonState::DISABLED, COLOR_HISTORY_BODY);
            time.set_enabled(0);
            time.set_minimum_size(Some(&Size {
                width: 90,
                height: 22,
            }));
            let mut tv = View::from(&time);
            row.add_child_view(Some(&mut tv));
            row_layout.set_flex_for_view(Some(&mut tv), 0);

            let mut rv = View::from(&row);
            self.body.add_child_view(Some(&mut rv));
            self._body_layout.set_flex_for_view(Some(&mut rv), 0);

            self.rows.push(rv);
            self._controls.push(swatch);
            self._controls.push(entry);
            self._controls.push(time);
            self._row_button_delegates.push(entry_d);
            self._row_panel_delegates.push(row_delegate);
        }
        self.body.layout();
    }

    /// 把窗口提到最前（已经开着时再点入口用）。
    pub fn bring_to_front(&self) {
        self.window.bring_to_top();
    }

    /// 关掉历史窗口。
    ///
    /// 用 AppKit 的 `performClose:` 而不是 `CefWindow::Close()`：
    /// 后者会走到 `quit_message_loop` 那条路（主窗口关窗时正是靠它退出），
    /// 误关掉整个应用就太难查了。
    pub fn close(&self) {
        #[cfg(target_os = "macos")]
        {
            let handle = self.window.window_handle();
            if !handle.is_null() {
                let win = crate::macos_ns::ns_window_of(handle);
                if !win.is_null() {
                    crate::macos_ns::perform_close(win);
                }
            }
        }
        tracing::info!("历史窗口已关闭");
    }
}

/// 把窗口摆到**主窗口中间**。
///
/// 为什么不用 `CefWindow::center_window`：它的居中依赖窗口创建回调，
/// 而 `initial_bounds` 给的 (0,0) 会在那之后覆盖掉（实测窗口停在屏幕左上角，
/// 正好压住主窗口的标签条）。这里直接走 AppKit 改 frame，确定性更高。
#[cfg(target_os = "macos")]
fn center_over_main_window(window: &Window, w: i32, h: i32) {
    use crate::macos_ns::{CGPoint, CGSize, Rect};

    let handle = window.window_handle();
    if handle.is_null() {
        return;
    }
    let win = crate::macos_ns::ns_window_of(handle);
    if win.is_null() {
        return;
    }
    let Some((mx, my, mw, mh)) = crate::cef_shell::main_window_screen_rect() else {
        return;
    };
    let x = mx + (mw - w as f64) / 2.0;
    let y = my + (mh - h as f64) / 2.0;
    crate::macos_ns::set_window_frame(
        win,
        Rect {
            origin: CGPoint { x, y },
            size: CGSize {
                width: w as f64,
                height: h as f64,
            },
        },
    );
}

/// 非 macOS 没有窗口搬运，先不做。
#[cfg(not(target_os = "macos"))]
fn center_over_main_window(_window: &Window, _w: i32, _h: i32) {}

/// 按范围取历史条目。
fn load_history_entries(scope: HistoryScope) -> Vec<HistoryEntry> {
    let now = crate::history::now_ms();
    let visits = match scope {
        HistoryScope::Current => match crate::spaces::current_space() {
            Some(space) => crate::history::list_for_space(space, 100),
            None => Vec::new(),
        },
        HistoryScope::All => crate::history::all_visits(100),
    };
    visits
        .into_iter()
        .map(|v| {
            let title = if v.title.trim().is_empty() {
                label_for_url(&v.url)
            } else {
                v.title.clone()
            };
            HistoryEntry {
                url: v.url.clone(),
                title,
                time_text: crate::history::relative_time(now, v.visit_time),
                space: v.space,
            }
        })
        .collect()
}

// --- 身份空间窗口（独立顶层窗口）----------------------------------------

const SPACE_W: i32 = 560;
const SPACE_H: i32 = 460;
const BG_SPACE: u32 = 0xFFFF_FFFF;
const COLOR_SPACE_TITLE: u32 = 0xFF20_2124;
const COLOR_SPACE_BODY: u32 = 0xFF5F_6368;

thread_local! {
    /// 空间窗口的行数据（顺序 = 视图顺序）。
    static SPACE_ROWS: RefCell<Vec<crate::spaces::SpaceRow>> = const { RefCell::new(Vec::new()) };
    /// 新建空间的名字输入框。委托是无状态的，只能从这里读。
    static SPACE_NAME_FIELD: RefCell<Option<Textfield>> = const { RefCell::new(None) };
}

/// 取空间窗口第 `idx` 行的空间 id（按钮委托只带下标）。
pub(crate) fn space_row_id(idx: usize) -> Option<SpaceId> {
    SPACE_ROWS.with(|r| r.borrow().get(idx).map(|row| row.id))
}

/// 新建空间名字输入框里的文本（CLI 风格的名称，空则给默认名）。
pub(crate) fn space_name_input() -> String {
    SPACE_NAME_FIELD.with(|f| {
        let guard = f.borrow();
        let Some(field) = guard.as_ref() else {
            return String::new();
        };
        let raw = field.text();
        CefString::from(&raw).to_string()
    })
}

// 切换空间（按钮 id = 行下标）。
wrap_button_delegate! {
    struct SpaceSwitchDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, button: Option<&mut Button>) {
            let Some(b) = button else { return };
            let idx = View::from(&*b).id().max(0) as usize;
            crate::cef_shell::space_switch(idx);
        }
    }
}

// 删除空间（按钮 id = 行下标；委托与切换不同，不需要编码区分）。
wrap_button_delegate! {
    struct SpaceDeleteDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, button: Option<&mut Button>) {
            let Some(b) = button else { return };
            let idx = View::from(&*b).id().max(0) as usize;
            crate::cef_shell::space_delete(idx);
        }
    }
}

wrap_button_delegate! {
    struct SpaceCreateDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::cef_shell::space_create(false);
        }
    }
}

wrap_button_delegate! {
    struct SpaceCreateEphemeralDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::cef_shell::space_create(true);
        }
    }
}

wrap_button_delegate! {
    struct SpaceCloseDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::cef_shell::close_space_window();
        }
    }
}

// Textfield 没有 `set_minimum_size`（那是 LabelButton 的方法），
// 要固定宽度只能从 ViewDelegate 的 `minimum_size` 返回——
// 和行高靠 `preferred_size` 钉住是同一套机制。
wrap_textfield_delegate! {
    struct SpaceNameFieldDelegate {}
    impl ViewDelegate {
        fn preferred_size(&self, _view: Option<&mut View>) -> Size {
            Size { width: 300, height: 28 }
        }
        fn minimum_size(&self, _view: Option<&mut View>) -> Size {
            Size { width: 300, height: 28 }
        }
    }
    impl TextfieldDelegate {}
}

wrap_window_delegate! {
    struct SpaceWindowDelegate {}
    impl ViewDelegate {}
    impl PanelDelegate {}
    impl WindowDelegate {
        fn initial_bounds(&self, _window: Option<&mut Window>) -> Rect {
            Rect { x: 0, y: 0, width: SPACE_W, height: SPACE_H }
        }
    }
}

/// 身份空间窗口：列出所有空间，支持切换 / 新建 / 删除。
///
/// 生命周期：`cef_shell` 的 `SPACE_WINDOW` thread_local 持有它。
pub struct SpaceWindow {
    window: Window,
    _delegate: WindowDelegate,
    _panel: Panel,
    _layout: BoxLayout,
    body: Panel,
    _body_layout: BoxLayout,
    rows: Vec<View>,
    _controls: Vec<LabelButton>,
    _row_delegates: Vec<ButtonDelegate>,
    _row_panel_delegates: Vec<PanelDelegate>,
    _name_field: Textfield,
    _name_delegate: TextfieldDelegate,
    _footer_delegates: Vec<ButtonDelegate>,
}

impl SpaceWindow {
    pub fn create() -> Result<Self> {
        let mut wd = SpaceWindowDelegate::new();
        let window = window_create_top_level(Some(&mut wd))
            .ok_or_else(|| anyhow!("window_create_top_level 返回空（空间窗口）"))?;

        let mut root_d = RowDelegate::new(SPACE_H);
        let panel = panel_create(Some(&mut root_d))
            .ok_or_else(|| anyhow!("panel_create 返回空（空间窗口）"))?;
        let layout = panel
            .set_to_box_layout(Some(&BoxLayoutSettings {
                horizontal: 0,
                between_child_spacing: 6,
                default_flex: 0,
                ..Default::default()
            }))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（空间窗口）"))?;

        // 表头
        let mut header_d = RowDelegate::new(32);
        let header = panel_create(Some(&mut header_d))
            .ok_or_else(|| anyhow!("panel_create 返回空（空间表头）"))?;
        let header_layout = header
            .set_to_box_layout(Some(&BoxLayoutSettings {
                horizontal: 1,
                between_child_spacing: 8,
                default_flex: 0,
                ..Default::default()
            }))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（空间表头）"))?;

        let mut title_d = TextOnlyDelegate::new();
        let title = label_button_create(Some(&mut title_d), Some(&CefString::from("身份空间")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（空间标题）"))?;
        for st in [
            ButtonState::NORMAL,
            ButtonState::HOVERED,
            ButtonState::DISABLED,
        ] {
            title.set_text_color(st, COLOR_SPACE_TITLE);
        }
        title.set_enabled(0);
        title.set_minimum_size(Some(&Size {
            width: 160,
            height: 26,
        }));
        let mut tv = View::from(&title);
        header.add_child_view(Some(&mut tv));
        header_layout.set_flex_for_view(Some(&mut tv), 1);

        let mut close_d = SpaceCloseDelegate::new();
        let close = label_button_create(Some(&mut close_d), Some(&CefString::from("关闭")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（关闭空间窗口）"))?;
        close.set_minimum_size(Some(&Size {
            width: 60,
            height: 26,
        }));
        let mut cv = View::from(&close);
        header.add_child_view(Some(&mut cv));
        header_layout.set_flex_for_view(Some(&mut cv), 0);

        let mut hv = View::from(&header);
        panel.add_child_view(Some(&mut hv));
        layout.set_flex_for_view(Some(&mut hv), 0);

        // 列表
        let mut body_d = RowDelegate::new(SPACE_H - 110);
        let body = panel_create(Some(&mut body_d))
            .ok_or_else(|| anyhow!("panel_create 返回空（空间列表）"))?;
        let body_layout = body
            .set_to_box_layout(Some(&BoxLayoutSettings {
                horizontal: 0,
                between_child_spacing: 2,
                default_flex: 0,
                ..Default::default()
            }))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（空间列表）"))?;
        let mut bv = View::from(&body);
        panel.add_child_view(Some(&mut bv));
        layout.set_flex_for_view(Some(&mut bv), 1);

        // 底部：名字输入 + 新建（普通 / 无痕）
        let mut footer_d = RowDelegate::new(40);
        let footer = panel_create(Some(&mut footer_d))
            .ok_or_else(|| anyhow!("panel_create 返回空（空间底栏）"))?;
        let footer_layout = footer
            .set_to_box_layout(Some(&BoxLayoutSettings {
                horizontal: 1,
                between_child_spacing: 8,
                default_flex: 0,
                ..Default::default()
            }))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（空间底栏）"))?;

        // 横向箱式布局里 flex=1 的控件会被压成 0 宽（M2.2 踩过），
        // 输入框必须靠委托返回固定 minimum_size，否则只剩一条细缝。
        let mut name_d = SpaceNameFieldDelegate::new();
        let name_field = textfield_create(Some(&mut name_d))
            .ok_or_else(|| anyhow!("textfield_create 返回空（空间名）"))?;
        let mut nv = View::from(&name_field);
        footer.add_child_view(Some(&mut nv));
        // flex=1 会把 Textfield 压成 0 宽（实测）；改 flex=0 + 委托的
        // preferred_size 才是箱式布局里固定宽度的可靠写法。
        footer_layout.set_flex_for_view(Some(&mut nv), 0);

        let mut create_d = SpaceCreateDelegate::new();
        let create = label_button_create(Some(&mut create_d), Some(&CefString::from("新建")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（新建空间）"))?;
        create.set_minimum_size(Some(&Size {
            width: 78,
            height: 28,
        }));
        let mut crv = View::from(&create);
        footer.add_child_view(Some(&mut crv));
        footer_layout.set_flex_for_view(Some(&mut crv), 0);

        let mut eph_d = SpaceCreateEphemeralDelegate::new();
        let create_eph = label_button_create(Some(&mut eph_d), Some(&CefString::from("新建无痕")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（新建无痕空间）"))?;
        create_eph.set_minimum_size(Some(&Size {
            width: 100,
            height: 28,
        }));
        let mut ephv = View::from(&create_eph);
        footer.add_child_view(Some(&mut ephv));
        footer_layout.set_flex_for_view(Some(&mut ephv), 0);

        let mut fv = View::from(&footer);
        panel.add_child_view(Some(&mut fv));
        layout.set_flex_for_view(Some(&mut fv), 0);

        View::from(&panel).set_background_color(BG_SPACE);
        panel.layout();
        let mut pv = View::from(&panel);
        window.add_child_view(Some(&mut pv));
        window.show();
        window.center_window(None);
        center_over_main_window(&window, SPACE_W, SPACE_H);

        SPACE_NAME_FIELD.with(|f| *f.borrow_mut() = Some(name_field.clone()));
        let mut win = Self {
            window,
            _delegate: wd,
            _panel: panel,
            _layout: layout,
            body,
            _body_layout: body_layout,
            rows: Vec::new(),
            _controls: Vec::new(),
            _row_delegates: Vec::new(),
            _row_panel_delegates: Vec::new(),
            _name_field: name_field,
            _name_delegate: name_d,
            _footer_delegates: vec![create_d, eph_d, close_d],
        };
        win.refresh();
        Ok(win)
    }

    fn refresh(&mut self) {
        for row in std::mem::take(&mut self.rows) {
            let mut v = row;
            self.body.remove_child_view(Some(&mut v));
        }
        self._controls.clear();
        self._row_delegates.clear();
        self._row_panel_delegates.clear();

        let rows = crate::spaces::rows();
        SPACE_ROWS.with(|r| *r.borrow_mut() = rows.clone());
        tracing::info!("空间窗口：{} 个空间", rows.len());

        for (i, rec) in rows.iter().enumerate() {
            tracing::info!(
                "空间窗口行 [{i}] {}（{}，当前={}，代理={}）",
                rec.name,
                if rec.ephemeral { "无痕" } else { "持久" },
                rec.is_current,
                rec.proxy
            );
            let mut row_d = RowDelegate::new(30);
            let Some(row) = panel_create(Some(&mut row_d)) else {
                continue;
            };
            let Some(row_layout) = row.set_to_box_layout(Some(&BoxLayoutSettings {
                horizontal: 1,
                between_child_spacing: 8,
                default_flex: 0,
                ..Default::default()
            })) else {
                continue;
            };

            // 色块：三个状态都要设，禁用态按钮用的是 DISABLED 颜色。
            let mut sw_d = TextOnlyDelegate::new();
            let Some(swatch) = label_button_create(Some(&mut sw_d), Some(&CefString::from("■")))
            else {
                continue;
            };
            for st in [
                ButtonState::NORMAL,
                ButtonState::HOVERED,
                ButtonState::DISABLED,
            ] {
                swatch.set_text_color(st, rec.color);
            }
            swatch.set_enabled(0);
            swatch.set_minimum_size(Some(&Size {
                width: 18,
                height: 22,
            }));
            let mut sv = View::from(&swatch);
            row.add_child_view(Some(&mut sv));
            row_layout.set_flex_for_view(Some(&mut sv), 0);

            let label = format!(
                "{}{}",
                rec.name,
                if rec.ephemeral { "（无痕）" } else { "" }
            );
            let mut name_d = TextOnlyDelegate::new();
            let Some(name) =
                label_button_create(Some(&mut name_d), Some(&CefString::from(label.as_str())))
            else {
                continue;
            };
            for st in [
                ButtonState::NORMAL,
                ButtonState::HOVERED,
                ButtonState::DISABLED,
            ] {
                name.set_text_color(st, COLOR_SPACE_TITLE);
            }
            name.set_enabled(0);
            name.set_minimum_size(Some(&Size {
                width: 150,
                height: 22,
            }));
            let mut nmv = View::from(&name);
            row.add_child_view(Some(&mut nmv));
            row_layout.set_flex_for_view(Some(&mut nmv), 1);

            let marker = if rec.is_current {
                "当前".to_string()
            } else if rec.proxy != "direct" {
                rec.proxy.clone()
            } else {
                String::new()
            };
            let mut mark_d = TextOnlyDelegate::new();
            let Some(mark) =
                label_button_create(Some(&mut mark_d), Some(&CefString::from(marker.as_str())))
            else {
                continue;
            };
            for st in [
                ButtonState::NORMAL,
                ButtonState::HOVERED,
                ButtonState::DISABLED,
            ] {
                mark.set_text_color(st, COLOR_SPACE_BODY);
            }
            mark.set_enabled(0);
            mark.set_minimum_size(Some(&Size {
                width: 130,
                height: 22,
            }));
            let mut mv = View::from(&mark);
            row.add_child_view(Some(&mut mv));
            row_layout.set_flex_for_view(Some(&mut mv), 0);

            if !rec.is_current {
                let mut sw_d = SpaceSwitchDelegate::new();
                let Some(switch) =
                    label_button_create(Some(&mut sw_d), Some(&CefString::from("切换")))
                else {
                    continue;
                };
                let mut swv = View::from(&switch);
                swv.set_id(i as ::std::os::raw::c_int);
                row.add_child_view(Some(&mut swv));
                row_layout.set_flex_for_view(Some(&mut swv), 0);

                let mut del_d = SpaceDeleteDelegate::new();
                let Some(del) =
                    label_button_create(Some(&mut del_d), Some(&CefString::from("删除")))
                else {
                    continue;
                };
                let mut dv = View::from(&del);
                dv.set_id(i as ::std::os::raw::c_int);
                row.add_child_view(Some(&mut dv));
                row_layout.set_flex_for_view(Some(&mut dv), 0);

                self._controls.push(switch);
                self._controls.push(del);
                self._row_delegates.push(sw_d);
                self._row_delegates.push(del_d);
            }
            self._controls.push(swatch);
            self._controls.push(name);
            self._controls.push(mark);
            self._row_delegates.push(sw_d);
            self._row_delegates.push(name_d);
            self._row_delegates.push(mark_d);

            let mut rv = View::from(&row);
            self.body.add_child_view(Some(&mut rv));
            self._body_layout.set_flex_for_view(Some(&mut rv), 0);
            self.rows.push(rv);
            self._row_panel_delegates.push(row_d);
        }
        self.body.layout();
    }

    pub fn bring_to_front(&self) {
        self.window.bring_to_top();
    }

    /// 关掉空间窗口（走 `performClose:`，避免误退出应用）。
    pub fn close(&self) {
        #[cfg(target_os = "macos")]
        {
            let handle = self.window.window_handle();
            if !handle.is_null() {
                let win = crate::macos_ns::ns_window_of(handle);
                if !win.is_null() {
                    crate::macos_ns::perform_close(win);
                }
            }
        }
        tracing::info!("空间窗口已关闭");
    }
}

// --- 扩展管理窗口（独立顶层窗口，M4.1）----------------------------------

const EXT_W: i32 = 640;
const EXT_H: i32 = 460;
const BG_EXT: u32 = 0xFFFF_FFFF;
const COLOR_EXT_TITLE: u32 = 0xFF20_2124;
const COLOR_EXT_BODY: u32 = 0xFF5F_6368;
const COLOR_EXT_ON: u32 = 0xFF1A_73E8;
const COLOR_EXT_WARN: u32 = 0xFFD8_7706;

thread_local! {
    /// 扩展窗口的行数据（顺序 = 视图顺序）。委托无状态，只按 id 取下标。
    static EXT_ROWS: RefCell<Vec<ExtensionRow>> = const { RefCell::new(Vec::new()) };
}

/// 取扩展窗口第 `idx` 行的名字（诊断/验收用）。
#[allow(dead_code)]
pub(crate) fn extension_row_name(idx: usize) -> Option<String> {
    EXT_ROWS.with(|r| r.borrow().get(idx).map(|row| row.name.clone()))
}

wrap_button_delegate! {
    struct ExtensionToggleDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, button: Option<&mut Button>) {
            let Some(b) = button else { return };
            let idx = View::from(&*b).id().max(0) as usize;
            crate::cef_shell::extension_toggle(idx);
        }
    }
}

wrap_button_delegate! {
    struct ExtensionUninstallDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, button: Option<&mut Button>) {
            let Some(b) = button else { return };
            let idx = View::from(&*b).id().max(0) as usize;
            crate::cef_shell::extension_uninstall(idx);
        }
    }
}

wrap_button_delegate! {
    struct ExtensionInstallDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::cef_shell::extension_install();
        }
    }
}

wrap_button_delegate! {
    struct ExtensionInstallCrxDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::cef_shell::extension_install_crx();
        }
    }
}

wrap_button_delegate! {
    struct ExtensionRefreshDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::cef_shell::extension_refresh();
        }
    }
}

wrap_button_delegate! {
    struct ExtensionCloseDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::cef_shell::close_extension_window();
        }
    }
}

wrap_window_delegate! {
    struct ExtensionWindowDelegate {}
    impl ViewDelegate {}
    impl PanelDelegate {}
    impl WindowDelegate {
        fn initial_bounds(&self, _window: Option<&mut Window>) -> Rect {
            Rect { x: 0, y: 0, width: EXT_W, height: EXT_H }
        }
    }
}

/// 扩展窗口：**独立顶层 CefWindow**。
///
/// 生命周期：`cef_shell` 的 `EXT_WINDOW` thread_local 持有它。
/// CEF 158 不支持运行时加载扩展，所以这里改的是**清单**，真正生效在下次启动；
/// 窗口底部有明确提示，避免"点了启停却没反应"的错觉。
pub struct ExtensionWindow {
    window: Window,
    _delegate: WindowDelegate,
    _panel: Panel,
    _layout: BoxLayout,
    body: Panel,
    _body_layout: BoxLayout,
    rows: Vec<View>,
    _controls: Vec<LabelButton>,
    _row_delegates: Vec<ButtonDelegate>,
    _row_panel_delegates: Vec<PanelDelegate>,
    _footer_delegates: Vec<ButtonDelegate>,
}

impl ExtensionWindow {
    pub fn create() -> Result<Self> {
        let mut wd = ExtensionWindowDelegate::new();
        let window = window_create_top_level(Some(&mut wd))
            .ok_or_else(|| anyhow!("window_create_top_level 返回空（扩展窗口）"))?;

        let mut root_d = RowDelegate::new(EXT_H);
        let panel = panel_create(Some(&mut root_d))
            .ok_or_else(|| anyhow!("panel_create 返回空（扩展窗口）"))?;
        let layout = panel
            .set_to_box_layout(Some(&BoxLayoutSettings {
                horizontal: 0,
                between_child_spacing: 6,
                default_flex: 0,
                ..Default::default()
            }))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（扩展窗口）"))?;

        // 表头：标题 + 关闭。
        let mut header_d = RowDelegate::new(32);
        let header = panel_create(Some(&mut header_d))
            .ok_or_else(|| anyhow!("panel_create 返回空（扩展表头）"))?;
        let header_layout = header
            .set_to_box_layout(Some(&BoxLayoutSettings {
                horizontal: 1,
                between_child_spacing: 8,
                default_flex: 0,
                ..Default::default()
            }))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（扩展表头）"))?;
        let mut title_d = TextOnlyDelegate::new();
        let title = label_button_create(Some(&mut title_d), Some(&CefString::from("扩展管理")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（扩展标题）"))?;
        for st in [
            ButtonState::NORMAL,
            ButtonState::HOVERED,
            ButtonState::DISABLED,
        ] {
            title.set_text_color(st, COLOR_EXT_TITLE);
        }
        title.set_enabled(0);
        title.set_minimum_size(Some(&Size {
            width: 200,
            height: 26,
        }));
        let mut tv = View::from(&title);
        header.add_child_view(Some(&mut tv));
        header_layout.set_flex_for_view(Some(&mut tv), 1);
        let mut close_d = ExtensionCloseDelegate::new();
        let close = label_button_create(Some(&mut close_d), Some(&CefString::from("关闭")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（关闭扩展窗口）"))?;
        close.set_minimum_size(Some(&Size {
            width: 60,
            height: 26,
        }));
        let mut cv = View::from(&close);
        header.add_child_view(Some(&mut cv));
        header_layout.set_flex_for_view(Some(&mut cv), 0);
        let mut hv = View::from(&header);
        panel.add_child_view(Some(&mut hv));
        layout.set_flex_for_view(Some(&mut hv), 0);

        // 列表。
        let mut body_d = RowDelegate::new(EXT_H - 90);
        let body = panel_create(Some(&mut body_d))
            .ok_or_else(|| anyhow!("panel_create 返回空（扩展列表）"))?;
        let body_layout = body
            .set_to_box_layout(Some(&BoxLayoutSettings {
                horizontal: 0,
                between_child_spacing: 2,
                default_flex: 0,
                ..Default::default()
            }))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（扩展列表）"))?;
        let mut bv = View::from(&body);
        panel.add_child_view(Some(&mut bv));
        layout.set_flex_for_view(Some(&mut bv), 1);

        // 底栏：提示 + 安装 + 刷新。
        let mut footer_d = RowDelegate::new(40);
        let footer = panel_create(Some(&mut footer_d))
            .ok_or_else(|| anyhow!("panel_create 返回空（扩展底栏）"))?;
        let footer_layout = footer
            .set_to_box_layout(Some(&BoxLayoutSettings {
                horizontal: 1,
                between_child_spacing: 8,
                default_flex: 0,
                ..Default::default()
            }))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（扩展底栏）"))?;
        let mut hint_d = TextOnlyDelegate::new();
        let hint = label_button_create(
            Some(&mut hint_d),
            Some(&CefString::from(
                "无热加载，下次启动生效；.crx 需签名校验通过",
            )),
        )
        .ok_or_else(|| anyhow!("label_button_create 返回空（扩展提示）"))?;
        for st in [
            ButtonState::NORMAL,
            ButtonState::HOVERED,
            ButtonState::DISABLED,
        ] {
            hint.set_text_color(st, COLOR_EXT_BODY);
        }
        hint.set_enabled(0);
        hint.set_minimum_size(Some(&Size {
            width: 280,
            height: 28,
        }));
        let mut hint_v = View::from(&hint);
        footer.add_child_view(Some(&mut hint_v));
        footer_layout.set_flex_for_view(Some(&mut hint_v), 1);

        let mut install_d = ExtensionInstallDelegate::new();
        let install =
            label_button_create(Some(&mut install_d), Some(&CefString::from("安装目录…")))
                .ok_or_else(|| anyhow!("label_button_create 返回空（安装扩展）"))?;
        install.set_minimum_size(Some(&Size {
            width: 92,
            height: 28,
        }));
        let mut iv = View::from(&install);
        footer.add_child_view(Some(&mut iv));
        footer_layout.set_flex_for_view(Some(&mut iv), 0);

        let mut install_crx_d = ExtensionInstallCrxDelegate::new();
        let install_crx = label_button_create(
            Some(&mut install_crx_d),
            Some(&CefString::from("安装 .crx…")),
        )
        .ok_or_else(|| anyhow!("label_button_create 返回空（安装 CRX3）"))?;
        install_crx.set_minimum_size(Some(&Size {
            width: 92,
            height: 28,
        }));
        let mut xv = View::from(&install_crx);
        footer.add_child_view(Some(&mut xv));
        footer_layout.set_flex_for_view(Some(&mut xv), 0);

        let mut refresh_d = ExtensionRefreshDelegate::new();
        let refresh = label_button_create(Some(&mut refresh_d), Some(&CefString::from("刷新")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（刷新扩展）"))?;
        refresh.set_minimum_size(Some(&Size {
            width: 60,
            height: 28,
        }));
        let mut rv = View::from(&refresh);
        footer.add_child_view(Some(&mut rv));
        footer_layout.set_flex_for_view(Some(&mut rv), 0);
        let mut fv = View::from(&footer);
        panel.add_child_view(Some(&mut fv));
        layout.set_flex_for_view(Some(&mut fv), 0);

        View::from(&panel).set_background_color(BG_EXT);
        panel.layout();
        let mut pv = View::from(&panel);
        window.add_child_view(Some(&mut pv));
        window.show();
        window.center_window(None);
        center_over_main_window(&window, EXT_W, EXT_H);

        let mut win = Self {
            window,
            _delegate: wd,
            _panel: panel,
            _layout: layout,
            body,
            _body_layout: body_layout,
            rows: Vec::new(),
            _controls: vec![title, hint],
            _row_delegates: vec![
                title_d,
                hint_d,
                install_d,
                install_crx_d,
                refresh_d,
                close_d,
            ],
            _row_panel_delegates: vec![header_d, body_d, footer_d],
            _footer_delegates: Vec::new(),
        };
        win.refresh();
        Ok(win)
    }

    fn refresh(&mut self) {
        for row in std::mem::take(&mut self.rows) {
            let mut v = row;
            self.body.remove_child_view(Some(&mut v));
        }
        self._controls.truncate(2); // 标题 + 提示常驻
        self._row_delegates.truncate(6); // 表头/底栏的委托常驻（含两个安装入口）
        self._row_panel_delegates.truncate(3);

        let rows = crate::extensions::rows();
        EXT_ROWS.with(|r| *r.borrow_mut() = rows.clone());
        tracing::info!("扩展窗口：{} 个扩展", rows.len());

        if rows.is_empty() {
            let mut empty_d = TextOnlyDelegate::new();
            let Some(empty) = label_button_create(
                Some(&mut empty_d),
                Some(&CefString::from(
                    "（还没有扩展：点「安装目录…」选含 manifest.json 的目录，或「安装 .crx…」装签名包）",
                )),
            ) else {
                return;
            };
            for st in [
                ButtonState::NORMAL,
                ButtonState::HOVERED,
                ButtonState::DISABLED,
            ] {
                empty.set_text_color(st, COLOR_EXT_BODY);
            }
            empty.set_enabled(0);
            empty.set_minimum_size(Some(&Size {
                width: 560,
                height: 28,
            }));
            let mut ev = View::from(&empty);
            self.body.add_child_view(Some(&mut ev));
            self._body_layout.set_flex_for_view(Some(&mut ev), 0);
            self.rows.push(ev);
            self._controls.push(empty);
            self._row_delegates.push(empty_d);
            self.body.layout();
            return;
        }

        for (i, rec) in rows.iter().enumerate() {
            tracing::info!(
                "扩展窗口行 [{i}] {} v{}（状态={}，granted={}，高权限={}）",
                rec.name,
                rec.version,
                if rec.enabled { "启用" } else { "停用" },
                rec.granted_by_user,
                rec.high_privilege
            );
            let mut row_d = RowDelegate::new(30);
            let Some(row) = panel_create(Some(&mut row_d)) else {
                continue;
            };
            let Some(row_layout) = row.set_to_box_layout(Some(&BoxLayoutSettings {
                horizontal: 1,
                between_child_spacing: 8,
                default_flex: 0,
                ..Default::default()
            })) else {
                continue;
            };

            // 状态：无痕空间未授权时用琥珀色，提醒"默认禁用"。
            let state = if rec.enabled {
                "已启用"
            } else if rec.granted_by_user {
                "已停用"
            } else {
                "默认关闭"
            };
            let mut state_d = TextOnlyDelegate::new();
            let Some(state_btn) =
                label_button_create(Some(&mut state_d), Some(&CefString::from(state)))
            else {
                continue;
            };
            for st in [
                ButtonState::NORMAL,
                ButtonState::HOVERED,
                ButtonState::DISABLED,
            ] {
                state_btn.set_text_color(
                    st,
                    if rec.enabled {
                        COLOR_EXT_ON
                    } else {
                        COLOR_EXT_WARN
                    },
                );
            }
            state_btn.set_enabled(0);
            state_btn.set_minimum_size(Some(&Size {
                width: 80,
                height: 22,
            }));
            let mut sv = View::from(&state_btn);
            row.add_child_view(Some(&mut sv));
            row_layout.set_flex_for_view(Some(&mut sv), 0);

            let label = format!(
                "{}  v{}{}",
                rec.name,
                rec.version,
                if rec.high_privilege {
                    "  ⚠高权限"
                } else {
                    ""
                }
            );
            let mut name_d = TextOnlyDelegate::new();
            let Some(name) =
                label_button_create(Some(&mut name_d), Some(&CefString::from(label.as_str())))
            else {
                continue;
            };
            for st in [
                ButtonState::NORMAL,
                ButtonState::HOVERED,
                ButtonState::DISABLED,
            ] {
                name.set_text_color(st, COLOR_EXT_TITLE);
            }
            name.set_enabled(0);
            name.set_minimum_size(Some(&Size {
                width: 200,
                height: 22,
            }));
            let mut nv = View::from(&name);
            row.add_child_view(Some(&mut nv));
            row_layout.set_flex_for_view(Some(&mut nv), 1);

            let source = match rec.source {
                core_ext::ExtSource::Preload => "预置",
                core_ext::ExtSource::Unpacked => "未打包",
                core_ext::ExtSource::Crx3 => "CRX3",
            };
            let mut src_d = TextOnlyDelegate::new();
            let Some(src) = label_button_create(Some(&mut src_d), Some(&CefString::from(source)))
            else {
                continue;
            };
            for st in [
                ButtonState::NORMAL,
                ButtonState::HOVERED,
                ButtonState::DISABLED,
            ] {
                src.set_text_color(st, COLOR_EXT_BODY);
            }
            src.set_enabled(0);
            src.set_minimum_size(Some(&Size {
                width: 64,
                height: 22,
            }));
            let mut srcv = View::from(&src);
            row.add_child_view(Some(&mut srcv));
            row_layout.set_flex_for_view(Some(&mut srcv), 0);

            let mut toggle_d = ExtensionToggleDelegate::new();
            let toggle_label = if rec.enabled {
                "停用"
            } else if rec.granted_by_user {
                "撤销"
            } else {
                "授权启用"
            };
            let Some(toggle) =
                label_button_create(Some(&mut toggle_d), Some(&CefString::from(toggle_label)))
            else {
                continue;
            };
            let mut togv = View::from(&toggle);
            togv.set_id(i as ::std::os::raw::c_int);
            row.add_child_view(Some(&mut togv));
            row_layout.set_flex_for_view(Some(&mut togv), 0);

            let mut del_d = ExtensionUninstallDelegate::new();
            let Some(del) = label_button_create(Some(&mut del_d), Some(&CefString::from("卸载")))
            else {
                continue;
            };
            let mut dv = View::from(&del);
            dv.set_id(i as ::std::os::raw::c_int);
            row.add_child_view(Some(&mut dv));
            row_layout.set_flex_for_view(Some(&mut dv), 0);

            // M4.3：只读权限详情入口。
            let mut perms_d = ExtensionPermsDelegate::new();
            let Some(perms) =
                label_button_create(Some(&mut perms_d), Some(&CefString::from("权限")))
            else {
                continue;
            };
            let mut pv = View::from(&perms);
            pv.set_id(i as ::std::os::raw::c_int);
            row.add_child_view(Some(&mut pv));
            row_layout.set_flex_for_view(Some(&mut pv), 0);

            let mut rv = View::from(&row);
            self.body.add_child_view(Some(&mut rv));
            self._body_layout.set_flex_for_view(Some(&mut rv), 0);
            self.rows.push(rv);
            self._controls.push(state_btn);
            self._controls.push(name);
            self._controls.push(src);
            self._controls.push(toggle);
            self._controls.push(del);
            self._controls.push(perms);
            self._row_delegates.push(state_d);
            self._row_delegates.push(name_d);
            self._row_delegates.push(src_d);
            self._row_delegates.push(toggle_d);
            self._row_delegates.push(del_d);
            self._row_delegates.push(perms_d);
            self._row_panel_delegates.push(row_d);
        }
        self.body.layout();
    }

    pub fn bring_to_front(&self) {
        self.window.bring_to_top();
    }

    /// 关掉扩展窗口（走 `performClose:`，避免误退出应用）。
    pub fn close(&self) {
        #[cfg(target_os = "macos")]
        {
            let handle = self.window.window_handle();
            if !handle.is_null() {
                let win = crate::macos_ns::ns_window_of(handle);
                if !win.is_null() {
                    crate::macos_ns::perform_close(win);
                }
            }
        }
        tracing::info!("扩展窗口已关闭");
    }
}

// --- 权限确认/详情窗（独立顶层窗口，M4.3）---------------------------------
//
// 形态与扩展窗口一致（独立 CefWindow + Views 布局），两种模式：
// - `consent = true`：确认启用窗——列权限 + 「确认启用」「取消」，
//   只有确认才会带 `granted_by_user = true` 落盘；
// - `consent = false`：只读权限详情（行内「权限」按钮打开）。
//
// 为什么挂在启用/登记时而不是运行时回调：cef-rs 158 没有
// `CefExtensionHandler`，加载只能走启动命令行 `--load-extension`；
// 启用时的确认窗与 Chrome"安装时权限提示"是同一个位置。

const PERM_W: i32 = 480;
const PERM_H: i32 = 400;

wrap_button_delegate! {
    struct PermissionConfirmDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::cef_shell::extension_grant();
        }
    }
}

wrap_button_delegate! {
    struct PermissionCancelDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, _b: Option<&mut Button>) {
            crate::cef_shell::close_permission_window();
        }
    }
}

wrap_button_delegate! {
    struct ExtensionPermsDelegate {}
    impl ViewDelegate {}
    impl ButtonDelegate {
        fn on_button_pressed(&self, button: Option<&mut Button>) {
            let Some(b) = button else { return };
            let idx = View::from(&*b).id().max(0) as usize;
            crate::cef_shell::extension_show_permissions(idx);
        }
    }
}

wrap_window_delegate! {
    struct PermissionWindowDelegate {}
    impl ViewDelegate {}
    impl PanelDelegate {}
    impl WindowDelegate {
        fn initial_bounds(&self, _window: Option<&mut Window>) -> Rect {
            Rect { x: 0, y: 0, width: PERM_W, height: PERM_H }
        }
    }
}

/// 权限确认/详情窗。数据来自 `cef_shell` 的待确认扩展（`pending_permission_info`）。
pub struct PermissionWindow {
    window: Window,
    _delegate: WindowDelegate,
    _panel: Panel,
    _layout: BoxLayout,
    _controls: Vec<LabelButton>,
    _delegates: Vec<ButtonDelegate>,
    _panel_delegates: Vec<PanelDelegate>,
}

impl PermissionWindow {
    /// `consent = true` 是确认启用窗（带确认/取消按钮），`false` 是只读详情。
    pub fn create(consent: bool) -> Result<Self> {
        let Some((ext_name, ext_ver, lines, consent_required)) =
            crate::cef_shell::pending_permission_info()
        else {
            anyhow::bail!("没有待展示权限的扩展");
        };

        let mut wd = PermissionWindowDelegate::new();
        let window = window_create_top_level(Some(&mut wd))
            .ok_or_else(|| anyhow!("window_create_top_level 返回空（权限窗）"))?;

        let mut root_d = RowDelegate::new(PERM_H);
        let panel = panel_create(Some(&mut root_d))
            .ok_or_else(|| anyhow!("panel_create 返回空（权限窗）"))?;
        let layout = panel
            .set_to_box_layout(Some(&BoxLayoutSettings {
                horizontal: 0,
                between_child_spacing: 8,
                default_flex: 0,
                ..Default::default()
            }))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（权限窗）"))?;

        // 标题行：标题 + 关闭（关闭 = 取消确认）。
        let mut header_d = RowDelegate::new(32);
        let header = panel_create(Some(&mut header_d))
            .ok_or_else(|| anyhow!("panel_create 返回空（权限窗表头）"))?;
        let header_layout = header
            .set_to_box_layout(Some(&BoxLayoutSettings {
                horizontal: 1,
                between_child_spacing: 8,
                default_flex: 0,
                ..Default::default()
            }))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（权限窗表头）"))?;
        let title_text = if consent {
            if consent_required {
                "⚠ 需要确认权限"
            } else {
                "确认启用"
            }
        } else {
            "扩展权限"
        };
        let mut title_d = TextOnlyDelegate::new();
        let Some(title) =
            label_button_create(Some(&mut title_d), Some(&CefString::from(title_text)))
        else {
            anyhow::bail!("label_button_create 返回空（权限窗标题）");
        };
        for st in [
            ButtonState::NORMAL,
            ButtonState::HOVERED,
            ButtonState::DISABLED,
        ] {
            title.set_text_color(st, COLOR_EXT_TITLE);
        }
        title.set_enabled(0);
        title.set_minimum_size(Some(&Size {
            width: 220,
            height: 26,
        }));
        let mut tv = View::from(&title);
        header.add_child_view(Some(&mut tv));
        header_layout.set_flex_for_view(Some(&mut tv), 1);
        let mut close_d = PermissionCancelDelegate::new();
        let close = label_button_create(Some(&mut close_d), Some(&CefString::from("关闭")))
            .ok_or_else(|| anyhow!("label_button_create 返回空（权限窗关闭）"))?;
        close.set_minimum_size(Some(&Size {
            width: 60,
            height: 26,
        }));
        let mut cv = View::from(&close);
        header.add_child_view(Some(&mut cv));
        header_layout.set_flex_for_view(Some(&mut cv), 0);
        let mut hv = View::from(&header);
        panel.add_child_view(Some(&mut hv));
        layout.set_flex_for_view(Some(&mut hv), 0);

        // 说明行：哪个扩展、要什么。
        let explain = if consent {
            format!(
                "「{ext_name} v{ext_ver}」申请以下权限；确认后将在当前空间启用（下次启动生效）。"
            )
        } else {
            format!("「{ext_name} v{ext_ver}」申请的权限如下。")
        };
        let mut expl_d = TextOnlyDelegate::new();
        let Some(expl) =
            label_button_create(Some(&mut expl_d), Some(&CefString::from(explain.as_str())))
        else {
            anyhow::bail!("label_button_create 返回空（权限窗说明）");
        };
        for st in [
            ButtonState::NORMAL,
            ButtonState::HOVERED,
            ButtonState::DISABLED,
        ] {
            expl.set_text_color(st, COLOR_EXT_BODY);
        }
        expl.set_enabled(0);
        expl.set_minimum_size(Some(&Size {
            width: PERM_W - 32,
            height: 24,
        }));
        let mut ev = View::from(&expl);
        panel.add_child_view(Some(&mut ev));
        layout.set_flex_for_view(Some(&mut ev), 0);

        // 权限列表：每行「风险标  中文描述 [key]」。
        let mut body_d = RowDelegate::new(PERM_H - 150);
        let body = panel_create(Some(&mut body_d))
            .ok_or_else(|| anyhow!("panel_create 返回空（权限列表）"))?;
        let body_layout = body
            .set_to_box_layout(Some(&BoxLayoutSettings {
                horizontal: 0,
                between_child_spacing: 4,
                default_flex: 0,
                ..Default::default()
            }))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（权限列表）"))?;
        let mut controls: Vec<LabelButton> = vec![title, expl, close];
        let mut delegates: Vec<ButtonDelegate> = vec![title_d, expl_d, close_d];

        if lines.is_empty() {
            let mut none_d = TextOnlyDelegate::new();
            let Some(none) = label_button_create(
                Some(&mut none_d),
                Some(&CefString::from("（没有申请任何权限）")),
            ) else {
                anyhow::bail!("label_button_create 返回空（无权限占位）");
            };
            for st in [
                ButtonState::NORMAL,
                ButtonState::HOVERED,
                ButtonState::DISABLED,
            ] {
                none.set_text_color(st, COLOR_EXT_BODY);
            }
            none.set_enabled(0);
            none.set_minimum_size(Some(&Size {
                width: PERM_W - 32,
                height: 24,
            }));
            let mut nv = View::from(&none);
            body.add_child_view(Some(&mut nv));
            body_layout.set_flex_for_view(Some(&mut nv), 0);
            controls.push(none);
            delegates.push(none_d);
        } else {
            for l in &lines {
                let (tag, color) = match l.risk {
                    core_ext::PermissionRisk::High => ("⚠ 高", COLOR_EXT_WARN),
                    core_ext::PermissionRisk::Medium => ("• 中", COLOR_EXT_TITLE),
                    core_ext::PermissionRisk::Low => ("· 低", COLOR_EXT_BODY),
                };
                let text = format!("{tag}  {}  [{}]", l.description, l.key);
                let mut row_d = TextOnlyDelegate::new();
                let Some(btn) =
                    label_button_create(Some(&mut row_d), Some(&CefString::from(text.as_str())))
                else {
                    continue;
                };
                for st in [
                    ButtonState::NORMAL,
                    ButtonState::HOVERED,
                    ButtonState::DISABLED,
                ] {
                    btn.set_text_color(st, color);
                }
                btn.set_enabled(0);
                btn.set_minimum_size(Some(&Size {
                    width: PERM_W - 32,
                    height: 22,
                }));
                let mut bv = View::from(&btn);
                body.add_child_view(Some(&mut bv));
                body_layout.set_flex_for_view(Some(&mut bv), 0);
                controls.push(btn);
                delegates.push(row_d);
            }
        }
        let mut bv_root = View::from(&body);
        panel.add_child_view(Some(&mut bv_root));
        layout.set_flex_for_view(Some(&mut bv_root), 1);

        // 底栏：只有确认模式有按钮；详情模式只有提示。
        let mut footer_d = RowDelegate::new(44);
        let footer = panel_create(Some(&mut footer_d))
            .ok_or_else(|| anyhow!("panel_create 返回空（权限窗底栏）"))?;
        let footer_layout = footer
            .set_to_box_layout(Some(&BoxLayoutSettings {
                horizontal: 1,
                between_child_spacing: 8,
                default_flex: 0,
                ..Default::default()
            }))
            .ok_or_else(|| anyhow!("set_to_box_layout 返回空（权限窗底栏）"))?;
        let mut hint_d = TextOnlyDelegate::new();
        let hint_text = if consent {
            if consent_required {
                "含高风险权限：可读取所有标签页/网站数据"
            } else {
                "无痕空间启用将保留到关闭为止"
            }
        } else {
            "启停/卸载请回扩展窗口操作"
        };
        let Some(hint) = label_button_create(Some(&mut hint_d), Some(&CefString::from(hint_text)))
        else {
            anyhow::bail!("label_button_create 返回空（权限窗底栏提示）");
        };
        for st in [
            ButtonState::NORMAL,
            ButtonState::HOVERED,
            ButtonState::DISABLED,
        ] {
            hint.set_text_color(st, COLOR_EXT_BODY);
        }
        hint.set_enabled(0);
        hint.set_minimum_size(Some(&Size {
            width: 240,
            height: 28,
        }));
        let mut hint_v = View::from(&hint);
        footer.add_child_view(Some(&mut hint_v));
        footer_layout.set_flex_for_view(Some(&mut hint_v), 1);
        controls.push(hint);
        delegates.push(hint_d);

        if consent {
            let mut cancel_d = PermissionCancelDelegate::new();
            let cancel = label_button_create(Some(&mut cancel_d), Some(&CefString::from("取消")))
                .ok_or_else(|| anyhow!("label_button_create 返回空（取消授权）"))?;
            cancel.set_minimum_size(Some(&Size {
                width: 72,
                height: 28,
            }));
            let mut cav = View::from(&cancel);
            footer.add_child_view(Some(&mut cav));
            footer_layout.set_flex_for_view(Some(&mut cav), 0);
            controls.push(cancel);
            delegates.push(cancel_d);

            let mut ok_d = PermissionConfirmDelegate::new();
            let ok = label_button_create(Some(&mut ok_d), Some(&CefString::from("确认启用")))
                .ok_or_else(|| anyhow!("label_button_create 返回空（确认授权）"))?;
            ok.set_minimum_size(Some(&Size {
                width: 92,
                height: 28,
            }));
            let mut okv = View::from(&ok);
            footer.add_child_view(Some(&mut okv));
            footer_layout.set_flex_for_view(Some(&mut okv), 0);
            controls.push(ok);
            delegates.push(ok_d);
        }
        let mut fv = View::from(&footer);
        panel.add_child_view(Some(&mut fv));
        layout.set_flex_for_view(Some(&mut fv), 0);

        View::from(&panel).set_background_color(BG_EXT);
        panel.layout();
        let mut pv = View::from(&panel);
        window.add_child_view(Some(&mut pv));
        window.show();
        // 扩展窗口可能已经开着且 z 序更高；权限窗（尤其确认窗）必须压在最上。
        window.bring_to_top();
        center_over_main_window(&window, PERM_W, PERM_H);
        if consent {
            tracing::info!(
                "权限确认窗已显示：{ext_name} v{ext_ver}（{} 条权限，需确认={consent_required}）",
                lines.len()
            );
        } else {
            tracing::info!(
                "权限详情窗已显示：{ext_name} v{ext_ver}（{} 条权限）",
                lines.len()
            );
        }

        Ok(Self {
            window,
            _delegate: wd,
            _panel: panel,
            _layout: layout,
            _controls: controls,
            _delegates: delegates,
            _panel_delegates: vec![root_d, header_d, body_d, footer_d],
        })
    }

    /// 关窗（走 `performClose:`，与扩展窗口同款）。
    pub fn close(&self) {
        #[cfg(target_os = "macos")]
        {
            let handle = self.window.window_handle();
            if !handle.is_null() {
                let win = crate::macos_ns::ns_window_of(handle);
                if !win.is_null() {
                    crate::macos_ns::perform_close(win);
                }
            }
        }
        tracing::info!("权限窗已关闭");
    }
}
