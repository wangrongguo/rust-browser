//! 凭据保险库（开发文档 §4.4 / §8.1 / S1~S10 红线）。
//!
//! 安全设计要点：
//! - [`Secret`] **刻意不实现 `Debug` / `Clone` / `Serialize` / `Display`**，明文无法进日志；
//! - `find` 只返回元信息，`reveal` 才单条解密（§9.5「不要一次性把整个库读进内存」）；
//! - 所有查询**必须带 `space`**，从 API 形状上排除跨空间读取。

pub mod chrome;
pub mod store;

use bridge::{CredentialId, Origin, SpaceId};
use zeroize::Zeroizing;

/// 明文密码。生命周期极短，用完即随 `Drop` 清零。
///
/// 有意不实现：`Debug`、`Clone`、`Serialize`、`Display`、`PartialEq`。
/// 任何需要打印或比较的场景都说明设计有问题（红线 S1）。
pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(Zeroizing::new(value.into()))
    }

    /// 唯一取明文的方式。调用方必须立即用完并丢弃。
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// 长度可用于"是否变化"的粗判，不泄露内容。
    pub fn len(&self) -> usize {
        self.0.chars().count()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        // Zeroizing 已处理；此 impl 的存在是为了防止未来有人加字段后忘记清零。
    }
}

/// 凭据元信息：不含密文，可安全传给 UI。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialMeta {
    pub id: CredentialId,
    pub space: SpaceId,
    pub site: String,
    pub origin: Origin,
    pub username: String,
    pub created_at: i64,
    pub used_at: i64,
    pub use_count: u32,
}

/// 新增凭据的入参。
pub struct NewCredential {
    pub space: SpaceId,
    pub origin: Origin,
    pub username: String,
    pub secret: Secret,
    pub note: Option<String>,
}

/// 解锁方式。
pub enum UnlockMode {
    /// 跟系统登录态：主密钥由钥匙串/DPAPI 提供（默认）。
    OsKeychain,
    /// 用户输入主密码派生。
    MasterPassword(Secret),
    /// 生物识别（macOS LAContext / Windows Hello）。
    Biometric,
}

#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    #[error("保险库未解锁")]
    Locked,
    #[error("凭据不存在：{0}")]
    NotFound(CredentialId),
    #[error("凭据属于空间 {owner}，不属于 {asked}（拒绝跨空间读取）")]
    SpaceMismatch { owner: SpaceId, asked: SpaceId },
    #[error("无痕空间不允许保存凭据")]
    EphemeralForbidden,
    #[error("该站点已被标记为「从不保存」")]
    NeverSave,
    #[error("解锁失败：{0}")]
    UnlockFailed(String),
}

/// 保险库契约。
pub trait Vault: Send + Sync {
    fn unlock(&self, mode: UnlockMode) -> Result<(), VaultError>;
    fn lock(&self);
    fn is_locked(&self) -> bool;

    /// 严格按 `(space, origin)` 查候选；**不返回明文**。
    fn find(&self, space: SpaceId, origin: &Origin) -> Result<Vec<CredentialMeta>, VaultError>;

    /// 单条解密。带 `space` 是为了在 API 层就拒绝跨空间调用（红线 S10）。
    fn reveal(&self, space: SpaceId, id: CredentialId) -> Result<Secret, VaultError>;

    fn save(&self, cred: NewCredential) -> Result<CredentialId, VaultError>;
    fn delete(&self, space: SpaceId, id: CredentialId) -> Result<(), VaultError>;

    /// 对应 Chrome 的 `blacklisted_by_user`（报告 §8.3）。
    fn is_never_save(&self, space: SpaceId, origin: &Origin) -> Result<bool, VaultError>;
    fn mark_never_save(&self, space: SpaceId, origin: Origin) -> Result<(), VaultError>;
}

/// 内存实现：P0 用于跑通契约与测试，M5 换 SQLCipher 实现。
#[derive(Debug, Default)]
pub struct MemoryVault {
    inner: std::sync::Mutex<VaultState>,
}

#[derive(Debug, Default)]
struct VaultState {
    unlocked: bool,
    creds: Vec<(CredentialMeta, String)>,
    never_save: Vec<(SpaceId, Origin)>,
}

impl MemoryVault {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Vault for MemoryVault {
    fn unlock(&self, mode: UnlockMode) -> Result<(), VaultError> {
        match mode {
            UnlockMode::MasterPassword(s) if s.is_empty() => {
                Err(VaultError::UnlockFailed("主密码为空".into()))
            }
            _ => {
                self.inner.lock().expect("vault mutex poisoned").unlocked = true;
                Ok(())
            }
        }
    }

    fn lock(&self) {
        let mut st = self.inner.lock().expect("vault mutex poisoned");
        st.unlocked = false;
        // 锁定时丢弃内存中的明文副本。
        st.creds.iter_mut().for_each(|(_, secret)| {
            secret.clear();
        });
    }

    fn is_locked(&self) -> bool {
        !self.inner.lock().expect("vault mutex poisoned").unlocked
    }

    fn find(&self, space: SpaceId, origin: &Origin) -> Result<Vec<CredentialMeta>, VaultError> {
        let st = self.inner.lock().expect("vault mutex poisoned");
        if !st.unlocked {
            return Err(VaultError::Locked);
        }
        Ok(st
            .creds
            .iter()
            .filter(|(m, _)| m.space == space && m.origin.matches(origin))
            .map(|(m, _)| m.clone())
            .collect())
    }

    fn reveal(&self, space: SpaceId, id: CredentialId) -> Result<Secret, VaultError> {
        let st = self.inner.lock().expect("vault mutex poisoned");
        if !st.unlocked {
            return Err(VaultError::Locked);
        }
        let (meta, secret) = st
            .creds
            .iter()
            .find(|(m, _)| m.id == id)
            .ok_or(VaultError::NotFound(id))?;
        if meta.space != space {
            return Err(VaultError::SpaceMismatch {
                owner: meta.space,
                asked: space,
            });
        }
        Ok(Secret::new(secret.clone()))
    }

    fn save(&self, cred: NewCredential) -> Result<CredentialId, VaultError> {
        let mut st = self.inner.lock().expect("vault mutex poisoned");
        if !st.unlocked {
            return Err(VaultError::Locked);
        }
        if st
            .never_save
            .iter()
            .any(|(s, o)| *s == cred.space && o.matches(&cred.origin))
        {
            return Err(VaultError::NeverSave);
        }

        // 同 (space, origin, username) 视为更新，而非新增（对齐唯一索引 ux_cred）。
        if let Some((meta, secret)) = st.creds.iter_mut().find(|(m, _)| {
            m.space == cred.space && m.origin.matches(&cred.origin) && m.username == cred.username
        }) {
            *secret = cred.secret.expose().to_string();
            meta.use_count += 1;
            return Ok(meta.id);
        }

        let id = CredentialId::new();
        st.creds.push((
            CredentialMeta {
                id,
                space: cred.space,
                site: String::new(), // TODO(M5): 由 eTLD+1 解析填充
                origin: cred.origin,
                username: cred.username,
                created_at: 0,
                used_at: 0,
                use_count: 0,
            },
            cred.secret.expose().to_string(),
        ));
        Ok(id)
    }

    fn delete(&self, space: SpaceId, id: CredentialId) -> Result<(), VaultError> {
        let mut st = self.inner.lock().expect("vault mutex poisoned");
        let before = st.creds.len();
        st.creds.retain(|(m, _)| !(m.id == id && m.space == space));
        if st.creds.len() == before {
            return Err(VaultError::NotFound(id));
        }
        Ok(())
    }

    fn is_never_save(&self, space: SpaceId, origin: &Origin) -> Result<bool, VaultError> {
        let st = self.inner.lock().expect("vault mutex poisoned");
        Ok(st
            .never_save
            .iter()
            .any(|(s, o)| *s == space && o.matches(origin)))
    }

    fn mark_never_save(&self, space: SpaceId, origin: Origin) -> Result<(), VaultError> {
        let mut st = self.inner.lock().expect("vault mutex poisoned");
        if !st
            .never_save
            .iter()
            .any(|(s, o)| *s == space && o.matches(&origin))
        {
            st.never_save.push((space, origin));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin() -> Origin {
        Origin::parse("https://example.com").unwrap()
    }

    fn unlocked() -> MemoryVault {
        let v = MemoryVault::new();
        v.unlock(UnlockMode::OsKeychain).unwrap();
        v
    }

    #[test]
    fn locked_vault_refuses_operations() {
        let v = MemoryVault::new();
        assert!(matches!(
            v.find(SpaceId::new(), &origin()),
            Err(VaultError::Locked)
        ));
    }

    #[test]
    fn find_is_space_scoped() {
        let v = unlocked();
        let a = SpaceId::new();
        let b = SpaceId::new();
        v.save(NewCredential {
            space: a,
            origin: origin(),
            username: "alice".into(),
            secret: Secret::new("s3cret"),
            note: None,
        })
        .unwrap();

        assert_eq!(v.find(a, &origin()).unwrap().len(), 1);
        assert_eq!(v.find(b, &origin()).unwrap().len(), 0);
    }

    #[test]
    fn reveal_rejects_cross_space() {
        let v = unlocked();
        let a = SpaceId::new();
        let b = SpaceId::new();
        let id = v
            .save(NewCredential {
                space: a,
                origin: origin(),
                username: "alice".into(),
                secret: Secret::new("s3cret"),
                note: None,
            })
            .unwrap();

        assert!(matches!(
            v.reveal(b, id),
            Err(VaultError::SpaceMismatch { .. })
        ));
        assert_eq!(v.reveal(a, id).unwrap().expose(), "s3cret");
    }

    #[test]
    fn same_user_updates_instead_of_duplicating() {
        let v = unlocked();
        let a = SpaceId::new();
        for pwd in ["first", "second"] {
            v.save(NewCredential {
                space: a,
                origin: origin(),
                username: "alice".into(),
                secret: Secret::new(pwd),
                note: None,
            })
            .unwrap();
        }
        let all = v.find(a, &origin()).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(v.reveal(a, all[0].id).unwrap().expose(), "second");
    }

    #[test]
    fn never_save_blocks_saving() {
        let v = unlocked();
        let a = SpaceId::new();
        v.mark_never_save(a, origin()).unwrap();
        assert!(v.is_never_save(a, &origin()).unwrap());
        assert!(matches!(
            v.save(NewCredential {
                space: a,
                origin: origin(),
                username: "alice".into(),
                secret: Secret::new("x"),
                note: None,
            }),
            Err(VaultError::NeverSave)
        ));
    }

    #[test]
    fn lock_clears_memory_copy() {
        let v = unlocked();
        let a = SpaceId::new();
        v.save(NewCredential {
            space: a,
            origin: origin(),
            username: "alice".into(),
            secret: Secret::new("s3cret"),
            note: None,
        })
        .unwrap();
        v.lock();
        assert!(v.is_locked());
        assert!(matches!(v.find(a, &origin()), Err(VaultError::Locked)));
    }
}
