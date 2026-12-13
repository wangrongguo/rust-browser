//! 跨层命令与事件类型。
//!
//! 约束（开发文档 §3 规则 R-C）：本 crate **只放类型，不放业务逻辑**，
//! 不得依赖任何 `core-*` / `shell` / `cef`。
//!
//! 所有上下文相关类型刻意**不实现 `Default`**（开发文档 §4.1 / D3），
//! 避免"没传就落默认空间"这类跨空间串数据的缺陷。

use std::fmt;
use std::path::PathBuf;

use uuid::Uuid;

/// 生成强类型 ID：可比较、可哈希、可打印，但**没有 `Default`**。
macro_rules! define_id {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(Uuid);

        impl $name {
            /// 新建随机 ID。
            // 刻意不实现 Default（开发文档 D3）：调用方必须显式持有上下文。
            #[allow(clippy::new_without_default)]
            pub fn new() -> Self {
                Self(Uuid::new_v4())
            }

            /// 从已有 UUID 还原（读盘、导入时使用）。
            pub fn from_uuid(u: Uuid) -> Self {
                Self(u)
            }

            /// 从字符串还原（`spaces.json`、命令行参数、数据库里的冗余列）。
            ///
            /// 解析不了返回 `None`——**不返回默认值**：
            /// 空间 id 猜错等于把数据写到别的空间去。
            pub fn parse(s: &str) -> Option<Self> {
                Uuid::parse_str(s.trim()).ok().map(Self::from_uuid)
            }

            /// 取出内部 UUID，仅用于持久化边界。
            pub fn as_uuid(&self) -> Uuid {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }
    };
}

define_id!(
    SpaceId,
    "身份空间 ID：隔离体系的唯一单位（开发文档 §4.1）。"
);
define_id!(TabId, "标签页 ID。");
define_id!(FolderId, "书签文件夹 ID（全局书签树内）。");
define_id!(ExtId, "扩展 ID（Chrome 扩展的 32 位字母 ID 转成强类型）。");
define_id!(CredentialId, "凭据 ID。");

/// 标签页状态。放在 bridge 是因为事件层要传它，而 bridge 不能依赖 core-tabs。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabState {
    Loading,
    Ready,
    /// 已休眠：保留标题与 favicon，不占渲染进程（开发文档 §5.3 内存治理）。
    Discarded,
    Crashed,
    Closed,
}

/// 完整 origin，用于凭据的**严格**匹配（开发文档 §5.2 铁律②）。
///
/// 只接受 `scheme://host[:port]`，不接受路径、查询串与子域放宽。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Origin(String);

#[derive(Debug, thiserror::Error)]
pub enum OriginError {
    #[error("origin 缺少 scheme：{0}")]
    MissingScheme(String),
    #[error("origin 含路径或查询串，必须只给 scheme://host[:port]：{0}")]
    HasPathOrQuery(String),
    #[error("origin 的 scheme 不受支持：{0}")]
    UnsupportedScheme(String),
    #[error("origin 的 host 为空：{0}")]
    EmptyHost(String),
}

impl Origin {
    /// 解析并归一化 origin（scheme 转小写、去掉默认端口）。
    pub fn parse(raw: &str) -> Result<Self, OriginError> {
        let (scheme, rest) = raw
            .split_once("://")
            .ok_or_else(|| OriginError::MissingScheme(raw.to_string()))?;

        let scheme = scheme.to_ascii_lowercase();
        if scheme != "https" && scheme != "http" {
            return Err(OriginError::UnsupportedScheme(scheme));
        }
        if rest.contains('/') || rest.contains('?') || rest.contains('#') {
            return Err(OriginError::HasPathOrQuery(raw.to_string()));
        }

        // 去掉默认端口，保证 https://a.com 与 https://a.com:443 视为同一 origin。
        let host = match rest.rsplit_once(':') {
            Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => {
                let default = if scheme == "https" { "443" } else { "80" };
                if port == default {
                    h.to_string()
                } else {
                    rest.to_string()
                }
            }
            _ => rest.to_string(),
        };

        if host.is_empty() {
            return Err(OriginError::EmptyHost(raw.to_string()));
        }
        Ok(Self(format!("{scheme}://{host}")))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 严格相等：不做子域放宽（`a.example.com` ≠ `b.example.com`）。
    pub fn matches(&self, other: &Origin) -> bool {
        self.0.eq_ignore_ascii_case(&other.0)
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 拒绝填充的原因：必须可审计、可解释（开发文档 §5.2 铁律③）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalReason {
    /// 上报的 space 与页面实际 context 不一致。
    SpaceMismatch,
    /// origin 不严格相等。
    OriginMismatch,
    /// 一次性 ticket 过期或被复用。
    TicketInvalid,
    /// 该空间为无痕空间，策略禁止。
    EphemeralPolicy,
}

/// 命令方向：UI → 业务。长任务同步返回句柄，结果通过 [`Event`] 回传。
#[derive(Debug, Clone)]
pub enum Command {
    TabOpen {
        space: SpaceId,
        url: String,
        background: bool,
    },
    TabClose {
        space: SpaceId,
        tab: TabId,
    },
    TabActivate {
        space: SpaceId,
        tab: TabId,
    },
    SpaceCreate {
        name: String,
        ephemeral: bool,
    },
    SpaceClearData {
        space: SpaceId,
    },
    /// 书签全局：刻意不带 `space`（ADR-001）。
    BookmarkAdd {
        url: String,
        folder: Option<FolderId>,
    },
    ExtInstall {
        path: PathBuf,
        expected_id: Option<String>,
    },
    /// 扩展启用状态按空间（ADR-003 / D9）。
    ExtSetSpaceEnabled {
        space: SpaceId,
        ext: ExtId,
        enabled: bool,
    },
}

/// 事件方向：业务 → UI。**UI 只渲染，不改权威状态**（开发文档 §4.3）。
#[derive(Debug, Clone)]
pub enum Event {
    TabStateChanged {
        space: SpaceId,
        tab: TabId,
        state: TabState,
    },
    SpaceCreated(SpaceId),
    VaultLocked,
    SavePromptRequested {
        space: SpaceId,
        origin: Origin,
        username: String,
    },
    FillRefused {
        space: SpaceId,
        origin: Origin,
        reason: RefusalReason,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_normalizes_default_port() {
        let a = Origin::parse("https://example.com:443").unwrap();
        let b = Origin::parse("https://example.com").unwrap();
        assert_eq!(a, b);
        assert!(a.matches(&b));
    }

    #[test]
    fn origin_keeps_non_default_port() {
        let a = Origin::parse("https://example.com:8443").unwrap();
        assert_eq!(a.as_str(), "https://example.com:8443");
        assert!(!a.matches(&Origin::parse("https://example.com").unwrap()));
    }

    #[test]
    fn origin_is_case_insensitive_on_host() {
        let a = Origin::parse("https://Example.COM").unwrap();
        let b = Origin::parse("https://example.com").unwrap();
        assert!(a.matches(&b));
    }

    #[test]
    fn origin_rejects_subdomain_relaxation() {
        let a = Origin::parse("https://a.example.com").unwrap();
        let b = Origin::parse("https://b.example.com").unwrap();
        assert!(!a.matches(&b));
    }

    #[test]
    fn origin_rejects_path_and_query() {
        assert!(Origin::parse("https://example.com/login?next=/x").is_err());
        assert!(Origin::parse("example.com").is_err());
        assert!(Origin::parse("chrome://settings").is_err());
    }
}
