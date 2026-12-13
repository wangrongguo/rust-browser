//! MV3 扩展权限的语义层（M4.3）。
//!
//! 三件事：
//! 1. **解析**：`permissions` 与 `host_permissions` 都进记录（此前只读前者）；
//! 2. **描述**：每个权限给中文语义 + 风险分级，弹窗与 CLI 用同一份文案；
//! 3. **授权语义**：含高风险权限的扩展，在任何空间启用都必须由用户显式确认
//!    （`granted_by_user = true`）；无痕空间则对**所有**扩展要求逐次授权
//!    （ADR-003 / D9）。
//!
//! 边界：cef-rs 158 没有 `CefExtensionHandler`（源码里连 extension 字符串都
//! 没有），加载只能走启动命令行 `--load-extension`，所以权限提示挂在
//! **启用/安装登记时**——与 Chrome"安装时权限提示"是同一个位置，不承诺
//! 运行时弹窗。

/// 权限风险分级（决定要不要弹确认窗）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PermissionRisk {
    /// 只影响自身行为，可直接启用。
    Low,
    /// 读数据 / 常驻，值得展示但不强制确认。
    Medium,
    /// 跨空间可见 / 可读浏览数据：启用必须显式确认（报告 §10.2）。
    High,
}

/// 一个权限的展示条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionLine {
    /// manifest 里的原始 key（`tabs` / `<all_urls>` / `*://*.example.com/*`）。
    pub key: String,
    /// 中文语义（弹窗与 CLI 的统一文案）。
    pub description: String,
    pub risk: PermissionRisk,
}

/// 固定权限 →（中文描述，风险）。覆盖 Top-5 API（runtime/tabs/scripting/
/// storage/DNR）与常见高风险权限；没收录的 key 走兜底文案。
pub fn describe(key: &str) -> (String, PermissionRisk) {
    match key {
        // --- 高风险：跨空间可见 / 可读浏览数据 ---
        "tabs" => (
            "读取所有标签页的地址、标题与状态".into(),
            PermissionRisk::High,
        ),
        "history" => ("读取与修改完整浏览历史".into(), PermissionRisk::High),
        "cookies" => ("读取与修改任意网站的 Cookie".into(), PermissionRisk::High),
        "management" => ("查看与控制其他扩展的启停".into(), PermissionRisk::High),
        "debugger" => (
            "附加调试器，访问页面的全部数据".into(),
            PermissionRisk::High,
        ),
        "<all_urls>" | "*://*/*" | "http://*/*" | "https://*/*" => {
            ("读取与修改所有网站的数据".into(), PermissionRisk::High)
        }
        "nativeMessaging" => ("与本机其他程序交换消息".into(), PermissionRisk::High),
        "webRequest" | "webRequestBlocking" => {
            ("拦截与修改所有网络请求".into(), PermissionRisk::High)
        }
        "declarativeNetRequest" | "declarativeNetRequestWithHostAccess" => (
            "拦截、重定向或阻止网络请求（DNR）".into(),
            PermissionRisk::High,
        ),
        "webNavigation" => ("跟踪所有标签页的导航事件".into(), PermissionRisk::High),
        "bookmarks" => ("读取与修改书签".into(), PermissionRisk::High),
        "downloads" => ("管理下载任务与下载记录".into(), PermissionRisk::High),
        "browsingData" => (
            "清除浏览数据（历史 / Cookie / 缓存）".into(),
            PermissionRisk::High,
        ),

        // --- 中风险 ---
        "scripting" => ("向网站注入并执行脚本".into(), PermissionRisk::Medium),
        "activeTab" => ("在你点击时访问当前标签页".into(), PermissionRisk::Medium),
        "notifications" => ("显示系统通知".into(), PermissionRisk::Medium),
        "contextMenus" => ("添加右键菜单项".into(), PermissionRisk::Medium),
        "clipboardRead" => ("读取剪贴板内容".into(), PermissionRisk::Medium),
        "clipboardWrite" => ("写入剪贴板内容".into(), PermissionRisk::Low),
        "alarms" => ("定时触发任务".into(), PermissionRisk::Low),
        "unlimitedStorage" => ("不受限制地存储数据".into(), PermissionRisk::Medium),
        "downloads.open" => ("打开已下载的文件".into(), PermissionRisk::Medium),
        "downloads.shelf" => ("控制下载栏显示".into(), PermissionRisk::Low),
        "favicon" => ("访问网站图标".into(), PermissionRisk::Low),
        "idle" => ("检测设备空闲状态".into(), PermissionRisk::Low),
        "offscreen" => ("在后台创建离屏页面".into(), PermissionRisk::Medium),
        "sidePanel" => ("使用侧边栏面板".into(), PermissionRisk::Low),
        "tts" => ("语音合成朗读".into(), PermissionRisk::Low),
        "fontSettings" => ("读取与修改字体设置".into(), PermissionRisk::Medium),

        // --- 低风险（含 Top-5 的 runtime/storage）---
        "storage" => ("在本地存储扩展数据".into(), PermissionRisk::Low),
        "runtime" => ("使用扩展运行时基础接口".into(), PermissionRisk::Low),
        "alarms.read" | "sessions" => ("读取会话信息".into(), PermissionRisk::Low),

        _ => {
            // host_permissions 的 URL pattern：能看出"要哪个站"就够了。
            if key.contains("://") || key.starts_with('*') {
                (format!("访问 {key} 的数据"), PermissionRisk::High)
            } else {
                (format!("扩展能力：{key}"), PermissionRisk::Medium)
            }
        }
    }
}

/// 从 manifest 的权限 key 列表生成展示条目。
pub fn lines(keys: &[String]) -> Vec<PermissionLine> {
    keys.iter()
        .filter(|k| !k.trim().is_empty())
        .map(|k| {
            let (description, risk) = describe(k);
            PermissionLine {
                key: k.clone(),
                description,
                risk,
            }
        })
        .collect()
}

/// 一条扩展的权限汇总：条目 + 是否需要显式确认。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionSummary {
    pub lines: Vec<PermissionLine>,
    /// 有任何高风险权限 = 启用必须显式确认（任何空间）。
    pub consent_required: bool,
}

impl PermissionSummary {
    pub fn from(permissions: &[String], host_permissions: &[String]) -> Self {
        let mut entries = lines(permissions);
        entries.extend(lines(host_permissions));
        let consent_required = entries.iter().any(|l| l.risk == PermissionRisk::High);
        Self {
            lines: entries,
            consent_required,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn top5_runtime_apis_are_covered() {
        // Top-5：runtime / tabs / scripting / storage / DNR。
        let (d, r) = describe("runtime");
        assert!(!d.is_empty() && r == PermissionRisk::Low);
        let (d, r) = describe("tabs");
        assert!(d.contains("标签页") && r == PermissionRisk::High);
        let (d, r) = describe("scripting");
        assert!(d.contains("脚本") && r == PermissionRisk::Medium);
        let (d, r) = describe("storage");
        assert!(d.contains("存储") && r == PermissionRisk::Low);
        let (d, r) = describe("declarativeNetRequest");
        assert!(d.contains("请求") && r == PermissionRisk::High);
    }

    #[test]
    fn high_risk_permission_forces_consent() {
        let s = PermissionSummary::from(&keys(&["storage"]), &[]);
        assert!(!s.consent_required);
        let s = PermissionSummary::from(&keys(&["tabs"]), &[]);
        assert!(s.consent_required);
        let s = PermissionSummary::from(&keys(&["storage"]), &keys(&["https://example.com/*"]));
        assert!(s.consent_required, "host_permissions 是 URL 模式 = 高风险");
    }

    #[test]
    fn unknown_url_pattern_gets_host_description() {
        let s = PermissionSummary::from(&[], &keys(&["*://*.github.com/*"]));
        assert_eq!(s.lines.len(), 1);
        assert!(s.lines[0].description.contains("github.com"));
        assert!(s.consent_required);
    }

    #[test]
    fn unknown_plain_key_falls_back() {
        let s = PermissionSummary::from(&keys(&["someFutureApi"]), &[]);
        assert_eq!(s.lines[0].description, "扩展能力：someFutureApi");
        assert!(!s.consent_required);
    }
}
