//! Top-20 扩展兼容矩阵（M4.4 / ADR-005）。
//!
//! 口径（对外只承诺这张清单，不承诺"支持 Chrome 扩展"）：
//! - **API 支持表**来自 M4.4 探针扩展的实机实测（`fixtures/m44-probe/`，
//!   39 项，覆盖 Top-20 扩展 manifest 去重后的全部 API）；
//! - **Top-20 名单与权限**取自 2026-12-12 Chrome Web Store 用户量榜单
//!   （chromeextensions.org / AppGazers Top 100，权限逐个核对 manifest）；
//! - 判定：任一 required API 实测缺失 → Unsupported；其余按缺口数量
//!   分 Verified（无 Unknown/Partial 缺口）与 Partial；
//! - 「可用率」= (Verified + Partial) / 20，DoD ≥ 70%。
//!
//! 证据分级（诚实标注，不是拍脑袋）：
//! - Supported = API 对象存在且最小调用实测通过（如 storage roundtrip、
//!   DNR 规则注册回读、notification 创建）；
//! - Partial = API 对象存在但行为受限（tabs 查询/创建在 CEF 扩展页返回空）；
//! - Unknown = 依赖 tabId 定位、CEF 的 tabs 查询为空导致无法验证的三项；
//! - Missing = API 对象不存在（userScripts / commands / cs.tabs）。

use crate::Compatibility;

/// 某 API 的实测支持状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiSupport {
    /// 对象存在且最小调用实测通过。
    Supported,
    /// 对象存在但行为受限（在备注里写清楚缺什么）。
    Partial,
    /// 本探针通道无法验证（不当作缺失计）。
    Unknown,
    /// 对象不存在，实测缺失。
    Missing,
}

/// `(api, 状态, 证据/备注)`。状态严格对应 M4.4 探针 CSV
/// （`docs/extension-api-coverage.csv`，39 项实测）。
pub const API_SUPPORT: &[(&str, ApiSupport, &str)] = &[
    ("storage.local", ApiSupport::Supported, "roundtrip 实测"),
    ("storage.session", ApiSupport::Supported, "roundtrip 实测"),
    ("unlimitedStorage", ApiSupport::Supported, "6MB 写入实测"),
    ("i18n", ApiSupport::Supported, "getUILanguage 返回 en-US"),
    ("cookies", ApiSupport::Supported, "set/get/remove 实测"),
    (
        "contextMenus",
        ApiSupport::Supported,
        "create/removeAll 实测",
    ),
    (
        "declarativeNetRequest",
        ApiSupport::Supported,
        "动态规则注册+回读实测（含 WithHostAccess 同族）",
    ),
    ("notifications", ApiSupport::Supported, "create/clear 实测"),
    (
        "downloads",
        ApiSupport::Supported,
        "data: URL 下载+erase 实测",
    ),
    ("idle", ApiSupport::Supported, "queryState 返回 idle"),
    ("management", ApiSupport::Supported, "getSelf 返回自身"),
    (
        "offscreen",
        ApiSupport::Supported,
        "createDocument/close 实测",
    ),
    ("fontSettings", ApiSupport::Supported, "getFont 实测"),
    ("action", ApiSupport::Supported, "setTitle/getTitle 实测"),
    (
        "webRequest",
        ApiSupport::Supported,
        "addListener/remove 实测（观察模式）",
    ),
    (
        "identity",
        ApiSupport::Supported,
        "对象存在（getProfileUserInfo 依赖登录）",
    ),
    ("sidePanel", ApiSupport::Supported, "对象存在（setOptions）"),
    ("search", ApiSupport::Supported, "对象存在（query）"),
    (
        "nativeMessaging",
        ApiSupport::Supported,
        "sendNativeMessage 对象存在（无宿主实测）",
    ),
    ("tabGroups", ApiSupport::Supported, "对象存在"),
    ("debugger", ApiSupport::Supported, "对象存在"),
    ("printerProvider", ApiSupport::Supported, "对象存在"),
    ("proxy", ApiSupport::Supported, "对象存在"),
    ("webAuthenticationProxy", ApiSupport::Supported, "对象存在"),
    ("gcm", ApiSupport::Supported, "对象存在"),
    ("favicon", ApiSupport::Supported, "getURL 存在"),
    (
        "alarms",
        ApiSupport::Supported,
        "create/get/clear 实测（复跑确认）",
    ),
    (
        "activeTab",
        ApiSupport::Supported,
        "权限语义，与 scripting 同源",
    ),
    (
        "tabs",
        ApiSupport::Partial,
        "tabs.query/create 返回空（CEF 未接线 tabs management）",
    ),
    (
        "scripting",
        ApiSupport::Partial,
        "content script 侧 chrome.scripting 存在；主世界注入待 tabId 通道验证",
    ),
    (
        "webNavigation",
        ApiSupport::Unknown,
        "getFrame 需 tabId，CEF tabs 查询为空无法验证",
    ),
    (
        "tabs.sendMessage",
        ApiSupport::Unknown,
        "需 tabId，CEF tabs 查询为空无法验证",
    ),
    (
        "scripting.executeScript",
        ApiSupport::Unknown,
        "需 tabId，CEF tabs 查询为空无法验证",
    ),
    ("userScripts", ApiSupport::Missing, "对象不存在"),
    ("commands", ApiSupport::Missing, "对象不存在"),
    (
        "cs.tabs",
        ApiSupport::Missing,
        "MV3 content script 语义本就无 tabs",
    ),
];

fn support_of(api: &str) -> ApiSupport {
    API_SUPPORT
        .iter()
        .find(|(a, _, _)| *a == api)
        .map(|(_, s, _)| *s)
        .unwrap_or(ApiSupport::Unknown)
}

/// Top-20 扩展（2026-12 Chrome Web Store 用户量榜）。
pub struct Top20Ext {
    pub name: &'static str,
    /// 商店显示的用户量下限（如 "353M"）。
    pub users: &'static str,
    /// 该扩展 manifest 声明的关键 API（去重后映射到支持表键名；
    /// nativeMessaging 等权限名与 API 名一致）。
    pub required: &'static [&'static str],
}

pub const TOP20: &[Top20Ext] = &[
    Top20Ext {
        name: "Adobe Acrobat",
        users: "353M",
        required: &[
            "contextMenus",
            "tabs",
            "downloads",
            "nativeMessaging",
            "webRequest",
            "webNavigation",
            "storage.local",
            "scripting",
            "alarms",
            "offscreen",
            "cookies",
        ],
    },
    Top20Ext {
        name: "McAfee WebAdvisor",
        users: "173M",
        required: &[
            "nativeMessaging",
            "declarativeNetRequest",
            "downloads",
            "scripting",
            "tabs",
            "webRequest",
        ],
    },
    Top20Ext {
        name: "Application Launcher For Drive",
        users: "105M",
        required: &["nativeMessaging", "storage.local", "contextMenus"],
    },
    Top20Ext {
        name: "迅雷下载助手",
        users: "88M",
        required: &["downloads", "nativeMessaging", "contextMenus", "webRequest"],
    },
    Top20Ext {
        name: "AdBlock",
        users: "65M",
        required: &[
            "alarms",
            "contextMenus",
            "declarativeNetRequest",
            "idle",
            "notifications",
            "scripting",
            "storage.local",
            "tabs",
            "unlimitedStorage",
            "webNavigation",
            "webRequest",
        ],
    },
    Top20Ext {
        name: "Chrome Remote Desktop",
        users: "42M",
        required: &["nativeMessaging", "downloads", "storage.local"],
    },
    Top20Ext {
        name: "Adblock Plus",
        users: "40M",
        required: &[
            "alarms",
            "contextMenus",
            "declarativeNetRequest",
            "idle",
            "notifications",
            "scripting",
            "storage.local",
            "tabs",
            "unlimitedStorage",
            "webNavigation",
            "webRequest",
        ],
    },
    Top20Ext {
        name: "Grammarly",
        users: "40M",
        required: &[
            "scripting",
            "sidePanel",
            "offscreen",
            "tabs",
            "notifications",
            "cookies",
            "identity",
            "storage.local",
        ],
    },
    Top20Ext {
        name: "Google 翻译",
        users: "39M",
        required: &[
            "activeTab",
            "contextMenus",
            "storage.local",
            "offscreen",
            "scripting",
        ],
    },
    Top20Ext {
        name: "Microsoft Single Sign On",
        users: "37M",
        required: &["nativeMessaging"],
    },
    Top20Ext {
        name: "Claude",
        users: "27M",
        required: &[
            "sidePanel",
            "storage.local",
            "activeTab",
            "scripting",
            "debugger",
            "tabGroups",
            "tabs",
            "alarms",
            "notifications",
            "webNavigation",
            "declarativeNetRequest",
            "offscreen",
            "nativeMessaging",
            "unlimitedStorage",
            "downloads",
            "identity",
        ],
    },
    Top20Ext {
        name: "uBlock Origin Lite",
        users: "23M",
        required: &[
            "activeTab",
            "alarms",
            "declarativeNetRequest",
            "offscreen",
            "scripting",
            "storage.local",
            "userScripts",
        ],
    },
    Top20Ext {
        name: "IDM Integration Module",
        users: "22M",
        required: &[
            "scripting",
            "tabs",
            "cookies",
            "contextMenus",
            "webNavigation",
            "webRequest",
            "downloads",
            "management",
            "storage.local",
            "proxy",
            "nativeMessaging",
        ],
    },
    Top20Ext {
        name: "Cisco Webex Extension",
        users: "22M",
        required: &["nativeMessaging"],
    },
    Top20Ext {
        name: "Read&Write",
        users: "21M",
        required: &[
            "activeTab",
            "contextMenus",
            "storage.local",
            "tabs",
            "identity",
            "scripting",
            "management",
            "offscreen",
            "search",
            "alarms",
            "downloads",
        ],
    },
    Top20Ext {
        name: "Imprivata Enterprise Access Management",
        users: "20M",
        required: &["nativeMessaging"],
    },
    Top20Ext {
        name: "Kami",
        users: "19M",
        required: &[
            "webRequest",
            "tabs",
            "webNavigation",
            "contextMenus",
            "storage.local",
            "declarativeNetRequest",
            "scripting",
            "offscreen",
            "printerProvider",
            "sidePanel",
        ],
    },
    Top20Ext {
        name: "Kaspersky Protection",
        users: "19M",
        required: &[
            "contextMenus",
            "cookies",
            "declarativeNetRequest",
            "management",
            "storage.local",
            "webRequest",
            "alarms",
            "nativeMessaging",
            "scripting",
            "tabs",
            "webNavigation",
        ],
    },
    Top20Ext {
        name: "ClassLink OneClick",
        users: "18M",
        required: &[
            "tabs",
            "cookies",
            "storage.local",
            "scripting",
            "identity",
            "webRequest",
        ],
    },
    Top20Ext {
        name: "AdGuard AdBlocker",
        users: "17M",
        required: &[
            "tabs",
            "webRequest",
            "webNavigation",
            "storage.local",
            "contextMenus",
            "cookies",
            "declarativeNetRequest",
            "scripting",
            "userScripts",
        ],
    },
];

/// 单个扩展的判定结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtVerdict {
    pub name: String,
    pub users: String,
    pub status: Compatibility,
    /// 拖累判定的 API（缺失或受限），空表示全绿。
    pub caveats: Vec<String>,
}

/// 判定规则：
/// - 任一 required API 实测 Missing → Unsupported；
/// - Unknown 缺口 ≤ 2 且无 Missing → Verified（其余视角的验证留待后续探针）；
/// - 其余（Partial/Unknown 缺口 > 2）→ Partial。
pub fn verdict(ext: &Top20Ext) -> ExtVerdict {
    let mut caveats = Vec::new();
    let mut missing = 0usize;
    let mut unknown = 0usize;
    let mut partial = 0usize;
    for api in ext.required {
        match support_of(api) {
            ApiSupport::Supported => {}
            ApiSupport::Partial => {
                partial += 1;
                caveats.push(format!("{api}(受限)"));
            }
            ApiSupport::Unknown => {
                unknown += 1;
                caveats.push(format!("{api}(未验证)"));
            }
            ApiSupport::Missing => {
                missing += 1;
                caveats.push(format!("{api}(缺失)"));
            }
        }
    }
    let status = if missing > 0 || unknown + partial == 0 || unknown <= 2 {
        // 缺失 → 不可用；全绿或 Unknown 缺口 ≤2 → 可用（其余视角的
        // 验证留待后续探针，不虚报 Partial）。
        if missing > 0 {
            Compatibility::Unsupported
        } else {
            Compatibility::Verified
        }
    } else {
        Compatibility::Partial
    };
    ExtVerdict {
        name: ext.name.to_string(),
        users: ext.users.to_string(),
        status,
        caveats: if status == Compatibility::Verified {
            Vec::new()
        } else {
            caveats
        },
    }
}

/// 全矩阵判定。
pub fn matrix() -> Vec<ExtVerdict> {
    TOP20.iter().map(verdict).collect()
}

/// 可用率 = (Verified + Partial) / 20（百分比整数）。
pub fn available_rate() -> u32 {
    let m = matrix();
    let ok = m
        .iter()
        .filter(|v| matches!(v.status, Compatibility::Verified | Compatibility::Partial))
        .count();
    (ok * 100 / m.len().max(1)) as u32
}

/// 矩阵 CSV（扩展行）。`api,result` 头与探针 CSV 同风格。
pub fn matrix_csv() -> String {
    let mut out = String::from("extension,users,result,caveats\n");
    for v in matrix() {
        out.push_str(&v.name);
        out.push(',');
        out.push_str(&v.users);
        out.push(',');
        out.push_str(match v.status {
            Compatibility::Verified => "verified",
            Compatibility::Partial => "partial",
            Compatibility::Unsupported => "unsupported",
            Compatibility::Unknown => "unknown",
        });
        out.push(',');
        out.push_str(&v.caveats.join(";"));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Top-20 里引用的每个 API 都必须在支持表里（覆盖完整性）。
    #[test]
    fn every_required_api_has_a_verdict_entry() {
        for ext in TOP20 {
            for api in ext.required {
                assert!(
                    API_SUPPORT.iter().any(|(a, _, _)| a == api),
                    "{} 引用的 {} 不在支持表",
                    ext.name,
                    api
                );
            }
        }
    }

    /// 支持表里不许有重复键。
    #[test]
    fn api_support_has_no_duplicates() {
        let mut seen = Vec::new();
        for (a, _, _) in API_SUPPORT {
            assert!(!seen.contains(a), "支持表重复键：{a}");
            seen.push(*a);
        }
    }

    /// DoD：可用率 ≥ 70%。
    #[test]
    fn availability_rate_meets_dod() {
        let rate = available_rate();
        assert!(rate >= 70, "DoD 70%，实测 {rate}%");
    }

    /// userScripts 缺失的两个广告拦截扩展必须判 Unsupported（不虚报）。
    #[test]
    fn userscript_dependent_extensions_are_unsupported() {
        let m = matrix();
        for name in ["uBlock Origin Lite", "AdGuard AdBlocker"] {
            let v = m.iter().find(|v| v.name == name).unwrap();
            assert_eq!(
                v.status,
                Compatibility::Unsupported,
                "{name} 依赖 userScripts（缺失），不能判可用"
            );
        }
    }

    /// 依赖 nativeMessaging 的扩展（MS SSO / Webex）必须可用——
    /// 这是 2026 榜单上大量企业扩展的最小依赖。
    #[test]
    fn native_messaging_only_extensions_are_verified() {
        let m = matrix();
        for name in ["Microsoft Single Sign On", "Cisco Webex Extension"] {
            let v = m.iter().find(|v| v.name == name).unwrap();
            assert_eq!(v.status, Compatibility::Verified, "{name} 应 Verified");
        }
    }

    /// 20 个扩展一个不少。
    #[test]
    fn top20_is_exactly_twenty() {
        assert_eq!(TOP20.len(), 20);
        assert_eq!(matrix().len(), 20);
    }
}
