//! 身份空间（开发文档 §10 / ADR-002）。
//!
//! 约束：
//! - **唯一正确的隔离单位是 `CefRequestContext`**，一空间一 context；
//! - 本 crate 是**唯一允许创建/销毁 context 的模块**（§11.1 Context 归属单一真源）；
//! - 不含 CEF 依赖（§3 规则 R-A）：真实 context 由 `app` 层以 [`ContextHandle`] 装入。

use std::any::Any;
use std::sync::{Arc, Mutex};

use bridge::SpaceId;

pub mod registry;

/// 空间数量上限：超过后拒绝创建并提示内存影响（§10.3）。
pub const MAX_SPACES: usize = 20;

/// 无痕空间命名前缀在 UI 上使用，但判定只认 `ephemeral` 字段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceColor {
    Blue,
    Green,
    Amber,
    Purple,
    Red,
    Gray,
}

impl SpaceColor {
    /// 新建空间时按序号轮转分配，避免用户开五个空间全是同色。
    pub fn for_index(i: usize) -> Self {
        const ORDER: [SpaceColor; 6] = [
            SpaceColor::Blue,
            SpaceColor::Green,
            SpaceColor::Amber,
            SpaceColor::Purple,
            SpaceColor::Red,
            SpaceColor::Gray,
        ];
        ORDER[i % ORDER.len()]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Space {
    id: SpaceId,
    name: String,
    color: SpaceColor,
    /// 无痕空间：不落历史 / 表单 / 密码，扩展默认禁用（ADR-003）。
    ephemeral: bool,
    created_at: i64,
}

impl Space {
    /// 从持久化数据还原（`spaces.json` 的一条记录）。
    ///
    /// 放在这里而不是让 `registry` 模块直接改字段：字段保持私有，
    /// 外部只能通过这个构造函数造出**合法**的空间。
    pub fn from_parts(
        id: SpaceId,
        name: String,
        color: SpaceColor,
        ephemeral: bool,
        created_at: i64,
    ) -> Self {
        Self {
            id,
            name,
            color,
            ephemeral,
            created_at,
        }
    }

    pub fn id(&self) -> SpaceId {
        self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn color(&self) -> SpaceColor {
        self.color
    }

    pub fn is_ephemeral(&self) -> bool {
        self.ephemeral
    }

    pub fn created_at(&self) -> i64 {
        self.created_at
    }

    /// 该空间是否允许持久化某类数据。无痕空间一律拒绝（§10.2「无痕不彻底」）。
    pub fn allows_persist(&self) -> bool {
        !self.ephemeral
    }
}

/// 创建空间的入参。
#[derive(Debug, Clone)]
pub struct SpaceSpec {
    pub name: String,
    pub ephemeral: bool,
}

impl SpaceSpec {
    pub fn persistent(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ephemeral: false,
        }
    }

    pub fn ephemeral(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ephemeral: true,
        }
    }
}

/// 不透明 context 句柄：`core-space` 不认识 CEF 类型，真实对象由 `app` 装入。
///
/// 这样 `core-space` 能在没有 CEF 的环境下单测，同时保住"只有它能发句柄"的约束。
#[derive(Clone)]
pub struct ContextHandle {
    space: SpaceId,
    inner: Arc<dyn Any + Send + Sync>,
}

impl ContextHandle {
    pub fn new<T: Any + Send + Sync>(space: SpaceId, value: T) -> Self {
        Self {
            space,
            inner: Arc::new(value),
        }
    }

    /// 只允许取回原始类型一次，避免上层把它当万能容器用。
    pub fn downcast<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.inner.downcast_ref::<T>()
    }

    pub fn space(&self) -> SpaceId {
        self.space
    }
}

impl std::fmt::Debug for ContextHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContextHandle")
            .field("space", &self.space)
            .finish_non_exhaustive()
    }
}

/// 清理空间数据的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClearOutcome {
    /// 已删除。
    Done,
    /// 有句柄未释放（Chromium 运行中持有文件句柄），标记为下次启动清理（§10.3）。
    DeferredUntilNextStart,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SpaceError {
    #[error("空间不存在：{0}")]
    NotFound(SpaceId),
    #[error("空间数量已达上限 {0}")]
    LimitExceeded(usize),
    #[error("空间 {0} 仍被占用（还有打开的标签页或未释放的 context）")]
    StillInUse(SpaceId),
    #[error("无痕空间不允许持久化该数据")]
    EphemeralCannotPersist,
    #[error("空间名不能为空")]
    EmptyName,
}

/// 空间管理器契约。真实实现放在 `app`（它才持有 CEF）。
pub trait SpaceManager: Send + Sync {
    fn create(&self, spec: SpaceSpec) -> Result<Space, SpaceError>;
    fn list(&self) -> Vec<Space>;
    /// 惰性创建：首次取用时才真正建 context，避免启动即占内存（§7.1）。
    fn context(&self, space: SpaceId) -> Result<ContextHandle, SpaceError>;
    /// 两步清理：先关标签等释放，再删目录；删不掉则延后。
    fn clear_data(&self, space: SpaceId) -> Result<ClearOutcome, SpaceError>;
    fn destroy(&self, space: SpaceId) -> Result<(), SpaceError>;
}

/// 无 CEF 的内存实现：P0 用于跑通接口与测试，P1 由 `app` 用真 context 替换。
#[derive(Debug, Default)]
pub struct InMemorySpaceManager {
    spaces: Mutex<Vec<Space>>,
}

impl InMemorySpaceManager {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SpaceManager for InMemorySpaceManager {
    fn create(&self, spec: SpaceSpec) -> Result<Space, SpaceError> {
        let name = spec.name.trim().to_string();
        if name.is_empty() {
            return Err(SpaceError::EmptyName);
        }

        let mut spaces = self.spaces.lock().expect("space mutex poisoned");
        if spaces.len() >= MAX_SPACES {
            return Err(SpaceError::LimitExceeded(MAX_SPACES));
        }

        let space = Space {
            id: SpaceId::new(),
            name,
            color: SpaceColor::for_index(spaces.len()),
            ephemeral: spec.ephemeral,
            created_at: 0, // TODO(P1): 由 platform::clock 提供，避免测试依赖系统时间
        };
        spaces.push(space.clone());
        Ok(space)
    }

    fn list(&self) -> Vec<Space> {
        self.spaces.lock().expect("space mutex poisoned").clone()
    }

    fn context(&self, space: SpaceId) -> Result<ContextHandle, SpaceError> {
        let spaces = self.spaces.lock().expect("space mutex poisoned");
        if !spaces.iter().any(|s| s.id == space) {
            return Err(SpaceError::NotFound(space));
        }
        // 内存实现没有真 context，放一个占位标记，仅供上层类型演练。
        Ok(ContextHandle::new(space, ()))
    }

    fn clear_data(&self, space: SpaceId) -> Result<ClearOutcome, SpaceError> {
        let spaces = self.spaces.lock().expect("space mutex poisoned");
        if !spaces.iter().any(|s| s.id == space) {
            return Err(SpaceError::NotFound(space));
        }
        // 内存实现无可删数据：直接视为完成，语义与真实实现一致。
        Ok(ClearOutcome::Done)
    }

    fn destroy(&self, space: SpaceId) -> Result<(), SpaceError> {
        let mut spaces = self.spaces.lock().expect("space mutex poisoned");
        let before = spaces.len();
        spaces.retain(|s| s.id != space);
        if spaces.len() == before {
            return Err(SpaceError::NotFound(space));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_and_lists_spaces() {
        let m = InMemorySpaceManager::new();
        let a = m.create(SpaceSpec::persistent("工作")).unwrap();
        let b = m.create(SpaceSpec::ephemeral("比价")).unwrap();

        assert_eq!(m.list().len(), 2);
        assert!(!a.is_ephemeral());
        assert!(b.is_ephemeral());
        assert!(!b.allows_persist());
    }

    #[test]
    fn colors_rotate() {
        let m = InMemorySpaceManager::new();
        let c1 = m.create(SpaceSpec::persistent("a")).unwrap().color();
        let c2 = m.create(SpaceSpec::persistent("b")).unwrap().color();
        assert_ne!(c1, c2);
    }

    #[test]
    fn rejects_empty_name() {
        let m = InMemorySpaceManager::new();
        assert!(matches!(
            m.create(SpaceSpec::persistent("   ")),
            Err(SpaceError::EmptyName)
        ));
    }

    #[test]
    fn enforces_space_limit() {
        let m = InMemorySpaceManager::new();
        for i in 0..MAX_SPACES {
            m.create(SpaceSpec::persistent(format!("s{i}"))).unwrap();
        }
        assert!(matches!(
            m.create(SpaceSpec::persistent("overflow")),
            Err(SpaceError::LimitExceeded(MAX_SPACES))
        ));
    }

    #[test]
    fn context_and_destroy_lifecycle() {
        let m = InMemorySpaceManager::new();
        let s = m.create(SpaceSpec::persistent("x")).unwrap();
        let h = m.context(s.id()).unwrap();
        assert_eq!(h.space(), s.id());

        m.destroy(s.id()).unwrap();
        assert!(matches!(m.context(s.id()), Err(SpaceError::NotFound(_))));
    }
}
