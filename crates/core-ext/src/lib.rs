//! 扩展管理（开发文档 §7 / D7 / D9 / ADR-003）。
//!
//! 三条硬约束：
//! - 安装通道只有两条：预置 `--load-extension`、运行时 CDP `Extensions.loadUnpacked`（D7）；
//! - **不连接 Chrome 应用商店**，也不抓取 CRX 内置分发；
//! - 扩展本体全局唯一，**启用状态按空间**；无痕空间默认禁用（ADR-003 / D9）。

pub mod compat;
pub mod crx3;
pub mod permissions;
pub mod store;

pub use permissions::{PermissionLine, PermissionRisk, PermissionSummary};
pub use store::ExtensionRow;

use std::path::PathBuf;

use bridge::{ExtId, SpaceId};
use core_space::Space;

/// 扩展来源。决定了它是怎么被装进来的（D7）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtSource {
    /// 启动时通过 `--load-extension` 预置。
    Preload,
    /// 运行时通过 CDP `Extensions.loadUnpacked` 安装的未打包目录。
    Unpacked,
    /// 本地 CRX3 文件，**签名必须校验**。
    Crx3,
}

/// 已安装扩展的元信息（全局唯一记录）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionRecord {
    pub id: ExtId,
    pub name: String,
    pub version: String,
    pub path: PathBuf,
    pub source: ExtSource,
    /// MV3 `permissions`（含 API 权限与 `<all_urls>` 这类模式）。
    pub permissions: Vec<String>,
    /// MV3 `host_permissions`（URL 匹配模式，M4.3 起单独解析）。
    pub host_permissions: Vec<String>,
    /// CRX3 / unpacked 的结构校验是否通过；未通过不得启用。
    pub verified: bool,
}

impl ExtensionRecord {
    /// 高权限扩展需要在权限弹窗中明确告知（报告 §10.2「扩展跨空间可见」）。
    ///
    /// M4.3 起与权限语义层共用同一份分级：permissions 与 host_permissions
    /// 里出现任何高风险条目即为高权限。
    pub fn is_high_privilege(&self) -> bool {
        PermissionSummary::from(&self.permissions, &self.host_permissions).consent_required
    }

    /// 权限展示条目（弹窗与 CLI 共用）。
    pub fn permission_lines(&self) -> Vec<PermissionLine> {
        PermissionSummary::from(&self.permissions, &self.host_permissions).lines
    }
}

/// 某扩展在某空间的启用状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpaceExtState {
    pub space: SpaceId,
    pub ext: ExtId,
    pub enabled: bool,
    /// 是否由用户在本空间显式授权（用于 UI 区分"默认"与"用户选择"）。
    pub granted_by_user: bool,
}

impl SpaceExtState {
    /// ADR-003 / D9：无痕空间**默认禁用**；普通空间跟随全局默认启用。
    pub fn initial(space: &Space, ext: ExtId) -> Self {
        Self {
            space: space.id(),
            ext,
            enabled: !space.is_ephemeral(),
            granted_by_user: false,
        }
    }
}

/// 兼容性结论：对外只承诺清单，不承诺"支持 Chrome 扩展"（ADR-005）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compatibility {
    /// 实测可用。
    Verified,
    /// 能装能开，关键功能有缺失（需在清单里注明）。
    Partial,
    /// 实测不可用，明确不支持。
    Unsupported,
    /// 尚未验证。
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompatEntry {
    pub id: ExtId,
    pub name: String,
    pub status: Compatibility,
    pub notes: String,
}

impl CompatEntry {
    /// 对外文案必须能逐条落到这张表上（ADR-005）。
    pub fn is_promisable(&self) -> bool {
        matches!(
            self.status,
            Compatibility::Verified | Compatibility::Partial
        )
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ExtError {
    #[error("扩展不存在：{0}")]
    NotFound(ExtId),
    #[error("扩展未通过签名/结构校验，拒绝加载：{0}")]
    Unverified(ExtId),
    #[error("该来源不被允许（不连接 Chrome 应用商店）")]
    SourceNotAllowed,
    #[error("该扩展需要用户显式授权（高权限或无痕空间）")]
    RequiresExplicitGrant,
    #[error("扩展清单 IO 错误：{0}")]
    Io(String),
    #[error("扩展清单格式错误：{0}")]
    InvalidManifest(String),
    #[error("无效的未打包扩展目录：{0}")]
    InvalidUnpacked(String),
    #[error("扩展 ID 不匹配：{0}")]
    IdMismatch(ExtId),
    #[error("CRX3 文件无效：{0}")]
    InvalidCrx3(String),
    #[error("CRX3 签名校验未通过：{0}")]
    SignatureInvalid(String),
}

/// 扩展管理器契约。真实加载动作由 `app`（持有 CEF）完成。
pub trait ExtensionManager: Send + Sync {
    fn list(&self) -> Vec<ExtensionRecord>;
    /// 安装只看本地路径；`expected_id` 用于防止装错包。
    fn install(
        &self,
        path: PathBuf,
        source: ExtSource,
        expected_id: Option<ExtId>,
    ) -> Result<ExtensionRecord, ExtError>;
    fn uninstall(&self, id: ExtId) -> Result<(), ExtError>;

    /// 无痕空间默认禁用；开启需 `granted_by_user = true`。
    fn set_space_enabled(
        &self,
        space: &Space,
        id: ExtId,
        enabled: bool,
        granted_by_user: bool,
    ) -> Result<(), ExtError>;
    fn space_state(&self, space: &Space, id: ExtId) -> SpaceExtState;
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_space::{SpaceManager, SpaceSpec};

    fn make_space(ephemeral: bool) -> Space {
        let m = core_space::InMemorySpaceManager::new();
        let spec = if ephemeral {
            SpaceSpec::ephemeral("无痕")
        } else {
            SpaceSpec::persistent("工作")
        };
        m.create(spec).unwrap()
    }

    #[test]
    fn ephemeral_space_disables_extensions_by_default() {
        let sp = make_space(true);
        let st = SpaceExtState::initial(&sp, ExtId::new());
        assert!(!st.enabled, "ADR-003：无痕空间扩展默认必须关闭");
        assert!(!st.granted_by_user);
    }

    #[test]
    fn normal_space_enables_extensions_by_default() {
        let sp = make_space(false);
        let st = SpaceExtState::initial(&sp, ExtId::new());
        assert!(st.enabled);
    }

    #[test]
    fn tabs_permission_is_high_privilege() {
        let rec = ExtensionRecord {
            id: ExtId::new(),
            name: "tab manager".into(),
            version: "1.0".into(),
            path: PathBuf::from("/tmp/x"),
            source: ExtSource::Unpacked,
            permissions: vec!["tabs".into()],
            host_permissions: Vec::new(),
            verified: true,
        };
        assert!(rec.is_high_privilege());
    }

    #[test]
    fn unsupported_extensions_are_not_promisable() {
        let e = CompatEntry {
            id: ExtId::new(),
            name: "x".into(),
            status: Compatibility::Unsupported,
            notes: "service worker 不工作".into(),
        };
        assert!(!e.is_promisable());
    }
}
