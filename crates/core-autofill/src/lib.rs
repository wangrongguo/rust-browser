//! 自动填充的**决策层**（开发文档 §5.2 / §7.2 / §7.3）。
//!
//! 本 crate 不含任何页面脚本：真正的 DOM 操作在内置 MV3 扩展（`ext-password`）里，
//! 两者只通过受限消息通道交互。这里负责三件事：
//! 1. 签发/校验**一次性 ticket**（明文只在 ticket 有效期内流动）；
//! 2. 严格校验 `(space, origin)`，拒绝跨空间与跨站；
//! 3. 决定是否提示保存。
//!
//! 红线：**绝不信任扩展上报的 space/origin**，一律用页面真实 context 反查后比对。

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bridge::{Origin, SpaceId, TabId};
use core_space::Space;

/// 默认 ticket 有效期（开发文档 §5.2：默认 5 s，过期即废）。
pub const DEFAULT_TICKET_TTL: Duration = Duration::from_secs(5);

/// 页面表单的指纹：用于把候选与具体表单对齐，不承载用户数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormSig {
    pub form_index: u32,
    pub has_password_field: bool,
    pub username_field_hint: Option<String>,
}

/// 保存提示。
#[derive(Debug, Clone)]
pub struct SavePrompt {
    pub space: SpaceId,
    pub origin: Origin,
    pub username: String,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AutofillError {
    #[error("ticket 已过期（签发超过 {0:?}）")]
    Expired(Duration),
    #[error("ticket 已被使用")]
    Reused,
    #[error("ticket 的 space 与请求不一致")]
    SpaceMismatch,
    #[error("ticket 的 origin 与请求不一致")]
    OriginMismatch,
    #[error("无痕空间不允许自动填充")]
    EphemeralForbidden,
}

/// 一次性授权凭证：签发给扩展后，扩展用它换一条明文。
#[derive(Debug)]
pub struct FillTicket {
    space: SpaceId,
    origin: Origin,
    issued_at: Instant,
    ttl: Duration,
    consumed: AtomicBool,
}

impl FillTicket {
    pub fn space(&self) -> SpaceId {
        self.space
    }

    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    /// 校验并**消费** ticket。任一项不符即拒绝，且不消耗（便于审计原因）。
    pub fn verify(&self, space: SpaceId, origin: &Origin) -> Result<(), AutofillError> {
        if self.consumed.load(Ordering::SeqCst) {
            return Err(AutofillError::Reused);
        }
        if self.issued_at.elapsed() > self.ttl {
            return Err(AutofillError::Expired(self.ttl));
        }
        if self.space != space {
            return Err(AutofillError::SpaceMismatch);
        }
        if !self.origin.matches(origin) {
            return Err(AutofillError::OriginMismatch);
        }
        self.consumed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

/// ticket 签发器。TTL 可调，便于测试与慢设备。
#[derive(Debug, Clone)]
pub struct TicketIssuer {
    ttl: Duration,
}

impl Default for TicketIssuer {
    fn default() -> Self {
        Self {
            ttl: DEFAULT_TICKET_TTL,
        }
    }
}

impl TicketIssuer {
    pub fn with_ttl(ttl: Duration) -> Self {
        Self { ttl }
    }

    /// 签发前必须确认该空间允许填充（无痕空间按策略拒绝）。
    pub fn issue(&self, space: &Space, origin: Origin) -> Result<FillTicket, AutofillError> {
        if space.is_ephemeral() {
            return Err(AutofillError::EphemeralForbidden);
        }
        Ok(FillTicket {
            space: space.id(),
            origin,
            issued_at: Instant::now(),
            ttl: self.ttl,
            consumed: AtomicBool::new(false),
        })
    }
}

/// 填充决策引擎契约。
pub trait AutofillEngine: Send + Sync {
    /// 页面报告表单出现；用于更新候选缓存（不含明文）。
    fn on_forms(&self, space: SpaceId, tab: TabId, forms: Vec<FormSig>);

    /// 页面报告登录已提交；返回 `None` 表示不提示（已存在同值或标记了"从不"）。
    fn on_submit(&self, space: SpaceId, tab: TabId, form: FormSig) -> Option<SavePrompt>;

    /// 授权一次填充：校验空间/站点后签发 ticket。
    fn authorize_fill(
        &self,
        space: &Space,
        page_space: SpaceId,
        tab: TabId,
        origin: &Origin,
    ) -> Result<FillTicket, AutofillError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_space::{SpaceManager, SpaceSpec};

    fn space(ephemeral: bool) -> Space {
        // 用内存管理器造一个 Space 实例，避免直接暴露构造器。
        let m = core_space::InMemorySpaceManager::new();
        let spec = if ephemeral {
            SpaceSpec::ephemeral("无痕")
        } else {
            SpaceSpec::persistent("工作")
        };
        m.create(spec).unwrap()
    }

    fn origin() -> Origin {
        Origin::parse("https://example.com").unwrap()
    }

    #[test]
    fn ticket_is_single_use() {
        let s = space(false);
        let issuer = TicketIssuer::default();
        let t = issuer.issue(&s, origin()).unwrap();

        assert!(t.verify(s.id(), &origin()).is_ok());
        assert_eq!(t.verify(s.id(), &origin()), Err(AutofillError::Reused));
    }

    #[test]
    fn ticket_rejects_wrong_space() {
        let s = space(false);
        let issuer = TicketIssuer::default();
        let t = issuer.issue(&s, origin()).unwrap();
        let other = SpaceId::new();
        assert_eq!(
            t.verify(other, &origin()),
            Err(AutofillError::SpaceMismatch)
        );
    }

    #[test]
    fn ticket_rejects_wrong_origin() {
        let s = space(false);
        let issuer = TicketIssuer::default();
        let t = issuer.issue(&s, origin()).unwrap();
        let evil = Origin::parse("https://evil.example.com").unwrap();
        assert_eq!(t.verify(s.id(), &evil), Err(AutofillError::OriginMismatch));
    }

    #[test]
    fn ticket_expires() {
        let s = space(false);
        // 用 0 TTL 模拟过期，避免测试 sleep。
        let issuer = TicketIssuer::with_ttl(Duration::from_millis(0));
        let t = issuer.issue(&s, origin()).unwrap();
        std::thread::sleep(Duration::from_millis(2));
        assert!(matches!(
            t.verify(s.id(), &origin()),
            Err(AutofillError::Expired(_))
        ));
    }

    #[test]
    fn ephemeral_space_refuses_fill() {
        let s = space(true);
        let issuer = TicketIssuer::default();
        assert_eq!(
            issuer.issue(&s, origin()).unwrap_err(),
            AutofillError::EphemeralForbidden
        );
    }
}
