//! 落盘保险库（M5.1）：[`FileVault`] 实现 [`Vault`] 契约。
//!
//! # 落盘格式（`global/vault.json`）
//!
//! 加密信封（envelope），不是明文 JSON：
//!
//! ```text
//! { "version": 1, "kdf": {...}, "nonce": b64, "ciphertext": b64 }
//! ```
//!
//! - 密文 = AES-256-GCM(payload, key, nonce)；认证标签失败 = 密钥不对或文件被改；
//! - payload 是完整 vault 状态（凭据行 + never_save 行）的 JSON，整体加解密；
//! - 主密钥 = PBKDF2-HMAC-SHA256(主密令, salt, 210_000) 派生 32 字节；
//! - salt 在首次解锁时生成并写进信封；nonce 每次写回随机生成（GCM 重用 nonce 是灾难）。
//!
//! # 主密令来源（[`UnlockMode`] 的运行时解释）
//!
//! - [`UnlockMode::MasterPassword`]：用户输入，原样使用；
//! - [`UnlockMode::OsKeychain`]：解析 `RB_VAULT_KEY` 环境变量；未设置且
//!   `RB_MOCK_KEYCHAIN=1` 时退到固定开发密钥（只限开发/演示）；
//!   真正的钥匙串 SecItem 读写是后续加固项（见 M5.1 笔记「未尽事项」）。
//!
//! # 为什么不用 SQLCipher
//!
//! 路线图原文提过 SQLCipher，但那需要引入 C 依赖与构建链。当前凭据量级
//! （个人密码库，几十条）整体加解密的开销可以忽略，AES-256-GCM 信封 +
//! Zeroizing 已经覆盖 S1~S10 红线；换成真正的数据库属于优化而非安全修复。

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes_gcm::aead::Aead;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use bridge::{CredentialId, Origin, SpaceId};
use pbkdf2::pbkdf2_hmac;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::{CredentialMeta, NewCredential, Secret, UnlockMode, Vault, VaultError};

/// PBKDF2 迭代次数。OWASP 2023 对 PBKDF2-HMAC-SHA256 的推荐值（60 万）
/// 对「解锁一次读整个库」的场景太重，取 21 万并留升级空间：
/// 信封里带参数，未来换 stronger 参数不需要迁移旧文件（重加密一次即可）。
const PBKDF2_ITERATIONS: u32 = 210_000;

/// KDF 盐长度（字节）。
const SALT_LEN: usize = 32;
/// GCM nonce 长度（字节）。96 bit 是标准值，绝不能重用。
const NONCE_LEN: usize = 12;

/// 固定开发密钥：只在 `RB_MOCK_KEYCHAIN=1` 且未设置 `RB_VAULT_KEY` 时使用。
const DEV_FALLBACK_KEY: &str = "rust-browser-dev-vault-key-v1";

/// 信封当前版本。
const ENVELOPE_VERSION: u32 = 1;

/// `UnlockMode::OsKeychain` 的运行时解析结果。
///
/// 拿到后必须立刻用于派生并丢弃；`Zeroizing` 保证 Drop 时清零。
fn resolve_os_keychain_secret() -> Result<Zeroizing<String>, VaultError> {
    if let Ok(key) = std::env::var("RB_VAULT_KEY") {
        if !key.is_empty() {
            return Ok(Zeroizing::new(key));
        }
    }
    if std::env::var("RB_MOCK_KEYCHAIN").ok().as_deref() == Some("1") {
        return Ok(Zeroizing::new(DEV_FALLBACK_KEY.to_string()));
    }
    Err(VaultError::UnlockFailed(
        "未配置主密令来源：设置 RB_VAULT_KEY，或开发环境用 RB_MOCK_KEYCHAIN=1".into(),
    ))
}

/// 由主密令派生 AES-256 密钥。返回值 `Zeroizing`，用完即清。
fn derive_key(secret: &str, salt: &[u8]) -> Zeroizing<[u8; 32]> {
    let mut key = Zeroizing::new([0u8; 32]);
    pbkdf2_hmac::<Sha256>(secret.as_bytes(), salt, PBKDF2_ITERATIONS, &mut *key);
    key
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs() as i64
}

/// 信封：落盘文件的完整内容。
#[derive(Debug, Serialize, Deserialize)]
struct Envelope {
    version: u32,
    kdf: KdfParams,
    /// base64(GCM nonce)。
    nonce: String,
    /// base64(AES-256-GCM 密文，含认证标签)。
    ciphertext: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct KdfParams {
    algo: String,
    /// base64(salt)。
    salt: String,
    iterations: u32,
}

/// 明文 payload：整个库的状态。只在解锁后的内存里存在。
#[derive(Debug, Default, Serialize, Deserialize)]
struct Payload {
    creds: Vec<CredRow>,
    never_save: Vec<NeverSaveRow>,
}

/// 一条凭据的持久化行。`password` 是明文（在信封密文内部）。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CredRow {
    id: String,
    space: String,
    origin: String,
    username: String,
    password: String,
    note: Option<String>,
    created_at: i64,
    used_at: i64,
    use_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NeverSaveRow {
    space: String,
    origin: String,
}

impl CredRow {
    fn meta(&self) -> CredentialMeta {
        // site = origin 去掉 scheme://，作为展示用短名（eTLD+1 解析留待 UI 层）。
        let site = self
            .origin
            .split_once("://")
            .map(|(_, rest)| rest.to_string())
            .unwrap_or_else(|| self.origin.clone());
        CredentialMeta {
            id: CredentialId::from_uuid(
                uuid::Uuid::parse_str(&self.id).unwrap_or_else(|_| uuid::Uuid::nil()),
            ),
            space: SpaceId::from_uuid(
                uuid::Uuid::parse_str(&self.space).unwrap_or_else(|_| uuid::Uuid::nil()),
            ),
            site,
            origin: Origin::parse(&self.origin).unwrap_or_else(|_| {
                // 落盘前已校验过；这里防御解析失败的历史数据。
                Origin::parse("https://invalid.invalid").expect("常量解析必成功")
            }),
            username: self.username.clone(),
            created_at: self.created_at,
            used_at: self.used_at,
            use_count: self.use_count,
        }
    }
}

/// 内部可变状态。
struct Inner {
    unlocked: bool,
    payload: Option<Payload>,
    /// 解锁时从信封读出的盐（文件不存在时是新生成的）。
    salt: Option<Vec<u8>>,
    /// 解锁后缓存的派生密钥（不是密令本身）。写回信封时复用，
    /// 避免每次保存都跑一遍 21 万次 PBKDF2；`lock()` 时清零。
    cached_key: Option<Zeroizing<[u8; 32]>>,
}

/// 落盘保险库。
pub struct FileVault {
    path: PathBuf,
    inner: Mutex<Inner>,
}

impl FileVault {
    /// 指定信封路径创建。解锁前不读盘、不产生任何 IO。
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            inner: Mutex::new(Inner {
                unlocked: false,
                payload: None,
                salt: None,
                cached_key: None,
            }),
        }
    }

    /// 解密信封为 payload（需要已解锁且盐已知）。
    fn decrypt_with(&self, key_bytes: &[u8; 32], env: &Envelope) -> Result<Payload, VaultError> {
        let gcm = Aes256Gcm::new_from_slice(key_bytes)
            .map_err(|_| VaultError::UnlockFailed("派生密钥长度异常".into()))?;
        let nonce_bytes = B64
            .decode(&env.nonce)
            .map_err(|_| VaultError::UnlockFailed("信封 nonce 损坏".into()))?;
        if nonce_bytes.len() != NONCE_LEN {
            return Err(VaultError::UnlockFailed(format!(
                "nonce 长度 {0} != {NONCE_LEN}",
                nonce_bytes.len()
            )));
        }
        let ct = B64
            .decode(&env.ciphertext)
            .map_err(|_| VaultError::UnlockFailed("信封密文损坏".into()))?;
        let plain = gcm
            .decrypt(Nonce::from_slice(&nonce_bytes), ct.as_ref())
            .map_err(|_| VaultError::UnlockFailed("解密失败：主密令不匹配或信封被篡改".into()))?;
        serde_json::from_slice(&plain)
            .map_err(|_| VaultError::UnlockFailed("信封内容不是合法的 vault 结构".into()))
    }

    /// 把当前 payload 加密写回信封。必须持锁调用；复用解锁时缓存的派生密钥，
    /// 但每次都换新 nonce（GCM 重用 nonce 是灾难）。
    fn persist_locked(&self, st: &Inner) -> Result<(), VaultError> {
        let payload = st
            .payload
            .as_ref()
            .ok_or(VaultError::UnlockFailed("内部状态缺失（未解锁）".into()))?;
        let salt = st
            .salt
            .as_ref()
            .ok_or(VaultError::UnlockFailed("KDF 盐缺失（未解锁）".into()))?;
        let key = st
            .cached_key
            .as_ref()
            .ok_or(VaultError::UnlockFailed("派生密钥缺失（未解锁）".into()))?;

        let plain = serde_json::to_vec(payload)
            .map_err(|_| VaultError::UnlockFailed("payload 序列化失败".into()))?;
        let gcm = Aes256Gcm::new_from_slice(&**key)
            .map_err(|_| VaultError::UnlockFailed("派生密钥长度异常".into()))?;
        let mut nonce_bytes = [0u8; NONCE_LEN];
        // rand OsRng：getrandom 不可用属于系统级故障，直接报错而不是静默复用 nonce。
        getrandom::getrandom(&mut nonce_bytes)
            .map_err(|_| VaultError::UnlockFailed("系统熵源不可用，拒绝写盘".into()))?;
        let ct = gcm
            .encrypt(Nonce::from_slice(&nonce_bytes), plain.as_ref())
            .map_err(|_| VaultError::UnlockFailed("加密失败".into()))?;

        let env = Envelope {
            version: ENVELOPE_VERSION,
            kdf: KdfParams {
                algo: "pbkdf2-hmac-sha256".into(),
                salt: B64.encode(salt),
                iterations: PBKDF2_ITERATIONS,
            },
            nonce: B64.encode(nonce_bytes),
            ciphertext: B64.encode(ct),
        };
        let text = serde_json::to_string_pretty(&env)
            .map_err(|_| VaultError::UnlockFailed("信封序列化失败".into()))?;

        // 原子写：先写临时文件再 rename，进程被杀不会留下半截信封。
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| VaultError::UnlockFailed(format!("建目录失败：{e}")))?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, text.as_bytes())
            .and_then(|_| std::fs::rename(&tmp, &self.path))
            .map_err(|e| VaultError::UnlockFailed(format!("写盘失败：{e}")))?;
        Ok(())
    }

    /// 只读当前（已解锁的）payload。供 save/delete 等写路径复用。
    fn payload_locked<'a>(&self, st: &'a Inner) -> Result<&'a Payload, VaultError> {
        if !st.unlocked {
            return Err(VaultError::Locked);
        }
        st.payload
            .as_ref()
            .ok_or(VaultError::UnlockFailed("内部状态缺失".into()))
    }

    /// 可变 payload；写完由调用方 persist。
    fn payload_mut<'a>(&self, st: &'a mut Inner) -> Result<&'a mut Payload, VaultError> {
        if !st.unlocked {
            return Err(VaultError::Locked);
        }
        st.payload
            .as_mut()
            .ok_or(VaultError::UnlockFailed("内部状态缺失".into()))
    }

    /// 运维/设置页视图：列出某空间的全部凭据元信息（**不含明文**）。
    ///
    /// 不放进 `Vault` trait：契约面保持「查询必须带 origin」的严格形状
    /// （S10），这是 CLI/设置页专用入口，仍受空间约束。
    pub fn list_all(&self, space: SpaceId) -> Result<Vec<CredentialMeta>, VaultError> {
        let st = self.inner.lock().expect("vault mutex poisoned");
        let p = self.payload_locked(&st)?;
        Ok(p.creds
            .iter()
            .filter(|r| r.space == space.as_uuid().to_string())
            .map(CredRow::meta)
            .collect())
    }

    /// 运维/设置页视图：列出某空间的全部「从不保存」origin。
    pub fn list_never_save(&self, space: SpaceId) -> Result<Vec<String>, VaultError> {
        let st = self.inner.lock().expect("vault mutex poisoned");
        let p = self.payload_locked(&st)?;
        Ok(p.never_save
            .iter()
            .filter(|n| n.space == space.as_uuid().to_string())
            .map(|n| n.origin.clone())
            .collect())
    }
}

impl Vault for FileVault {
    fn unlock(&self, mode: UnlockMode) -> Result<(), VaultError> {
        let secret: Zeroizing<String> = match mode {
            UnlockMode::MasterPassword(s) => {
                if s.is_empty() {
                    return Err(VaultError::UnlockFailed("主密码为空".into()));
                }
                Zeroizing::new(s.expose().to_string())
            }
            UnlockMode::OsKeychain => resolve_os_keychain_secret()?,
            UnlockMode::Biometric => {
                return Err(VaultError::UnlockFailed("生物识别解锁暂未实现".into()));
            }
        };

        let mut st = self.inner.lock().expect("vault mutex poisoned");

        // 读信封（不存在 = 全新库，生成新盐）。
        let (salt, envelope) = match std::fs::read(&self.path) {
            Ok(bytes) => {
                let env: Envelope = serde_json::from_slice(&bytes).map_err(|_| {
                    VaultError::UnlockFailed("信封不是合法 JSON，文件可能已损坏".into())
                })?;
                if env.version != ENVELOPE_VERSION {
                    return Err(VaultError::UnlockFailed(format!(
                        "信封版本 {} 与本程序支持的 {ENVELOPE_VERSION} 不符",
                        env.version
                    )));
                }
                if env.kdf.algo != "pbkdf2-hmac-sha256" {
                    return Err(VaultError::UnlockFailed(format!(
                        "不支持的 KDF：{}",
                        env.kdf.algo
                    )));
                }
                let salt = B64
                    .decode(&env.kdf.salt)
                    .map_err(|_| VaultError::UnlockFailed("KDF 盐损坏".into()))?;
                (salt, Some(env))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut salt = vec![0u8; SALT_LEN];
                getrandom::getrandom(&mut salt)
                    .map_err(|_| VaultError::UnlockFailed("系统熵源不可用".into()))?;
                (salt, None)
            }
            Err(e) => {
                return Err(VaultError::UnlockFailed(format!("读信封失败：{e}")));
            }
        };

        let key = derive_key(&secret, &salt);
        let payload = match &envelope {
            Some(env) => self.decrypt_with(&key, env)?,
            None => Payload::default(),
        };

        st.salt = Some(salt);
        st.payload = Some(payload);
        st.unlocked = true;
        st.cached_key = Some(key);
        Ok(())
    }

    fn lock(&self) {
        let mut st = self.inner.lock().expect("vault mutex poisoned");
        st.unlocked = false;
        st.payload = None;
        st.salt = None;
        st.cached_key = None;
    }

    fn is_locked(&self) -> bool {
        !self.inner.lock().expect("vault mutex poisoned").unlocked
    }

    fn find(&self, space: SpaceId, origin: &Origin) -> Result<Vec<CredentialMeta>, VaultError> {
        let st = self.inner.lock().expect("vault mutex poisoned");
        let p = self.payload_locked(&st)?;
        Ok(p.creds
            .iter()
            .filter(|r| {
                r.space == space.as_uuid().to_string()
                    && Origin::parse(&r.origin)
                        .map(|o| o.matches(origin))
                        .unwrap_or(false)
            })
            .map(CredRow::meta)
            .collect())
    }

    fn reveal(&self, space: SpaceId, id: CredentialId) -> Result<Secret, VaultError> {
        let st = self.inner.lock().expect("vault mutex poisoned");
        let p = self.payload_locked(&st)?;
        let row = p
            .creds
            .iter()
            .find(|r| r.id == id.as_uuid().to_string() && r.space == space.as_uuid().to_string())
            .ok_or(VaultError::NotFound(id))?;
        Ok(Secret::new(row.password.clone()))
    }

    fn save(&self, cred: NewCredential) -> Result<CredentialId, VaultError> {
        let mut st = self.inner.lock().expect("vault mutex poisoned");
        // 无痕空间不允许保存凭据的判定需要知道空间类型，那是调用方
        // （autofill 引擎 / CLI 注册表）的职责——这里只做库内部的不变式。
        // never_save 命中判定：space 相等且 origin 严格匹配。
        {
            let p = self.payload_locked(&st)?;
            let hit = p.never_save.iter().any(|n| {
                n.space == cred.space.as_uuid().to_string()
                    && Origin::parse(&n.origin)
                        .map(|o| o.matches(&cred.origin))
                        .unwrap_or(false)
            });
            if hit {
                return Err(VaultError::NeverSave);
            }
        }

        let now = now_unix();
        let origin_str = cred.origin.as_str().to_string();
        let updated = {
            let p = self.payload_mut(&mut st)?;
            // 同 (space, origin, username) 视为更新（对齐 MemoryVault 语义）。
            if let Some(row) = p.creds.iter_mut().find(|r| {
                r.space == cred.space.as_uuid().to_string()
                    && Origin::parse(&r.origin)
                        .map(|o| o.matches(&cred.origin))
                        .unwrap_or(false)
                    && r.username == cred.username
            }) {
                row.password = cred.secret.expose().to_string();
                row.use_count += 1;
                row.used_at = now;
                Some(CredentialId::from_uuid(
                    uuid::Uuid::parse_str(&row.id).unwrap_or_else(|_| uuid::Uuid::nil()),
                ))
            } else {
                let id = CredentialId::new();
                p.creds.push(CredRow {
                    id: id.as_uuid().to_string(),
                    space: cred.space.as_uuid().to_string(),
                    origin: origin_str,
                    username: cred.username.clone(),
                    password: cred.secret.expose().to_string(),
                    note: cred.note,
                    created_at: now,
                    used_at: now,
                    use_count: 0,
                });
                Some(id)
            }
        };
        self.persist_locked(&st)?;
        Ok(updated.expect("两个分支都会产生 id"))
    }

    fn delete(&self, space: SpaceId, id: CredentialId) -> Result<(), VaultError> {
        let mut st = self.inner.lock().expect("vault mutex poisoned");
        let before = {
            let p = self.payload_locked(&st)?;
            p.creds.len()
        };
        {
            let p = self.payload_mut(&mut st)?;
            p.creds.retain(|r| {
                !(r.id == id.as_uuid().to_string() && r.space == space.as_uuid().to_string())
            });
        }
        let after = self.payload_locked(&st)?.creds.len();
        if after == before {
            return Err(VaultError::NotFound(id));
        }
        self.persist_locked(&st)?;
        Ok(())
    }

    fn is_never_save(&self, space: SpaceId, origin: &Origin) -> Result<bool, VaultError> {
        let st = self.inner.lock().expect("vault mutex poisoned");
        let p = self.payload_locked(&st)?;
        Ok(p.never_save.iter().any(|n| {
            n.space == space.as_uuid().to_string()
                && Origin::parse(&n.origin)
                    .map(|o| o.matches(origin))
                    .unwrap_or(false)
        }))
    }

    fn mark_never_save(&self, space: SpaceId, origin: Origin) -> Result<(), VaultError> {
        let mut st = self.inner.lock().expect("vault mutex poisoned");
        let p = self.payload_mut(&mut st)?;
        let row = NeverSaveRow {
            space: space.as_uuid().to_string(),
            origin: origin.as_str().to_string(),
        };
        if !p
            .never_save
            .iter()
            .any(|n| n.space == row.space && n.origin == row.origin)
        {
            p.never_save.push(row);
        }
        self.persist_locked(&st)?;
        Ok(())
    }
}

impl Inner {
    // cached_key 的清零由 lock() 处理；Zeroizing<[u8;32]> Drop 时自动清零。
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::VaultError;

    fn origin(s: &str) -> Origin {
        Origin::parse(s).unwrap()
    }

    fn fresh(path: &std::path::Path) -> FileVault {
        let _ = std::fs::remove_file(path);
        FileVault::at(path)
    }

    fn unlock(v: &FileVault, pw: &str) {
        v.unlock(UnlockMode::MasterPassword(Secret::new(pw)))
            .unwrap();
    }

    fn add(v: &FileVault, space: SpaceId, origin: &Origin, user: &str, pw: &str) -> CredentialId {
        v.save(NewCredential {
            space,
            origin: origin.clone(),
            username: user.into(),
            secret: Secret::new(pw),
            note: None,
        })
        .unwrap()
    }

    #[test]
    fn 持久化往返_重开同密令可读() {
        let dir = std::env::temp_dir().join(format!("rb-vault-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("vault.json");
        let a = SpaceId::new();

        {
            let v = fresh(&path);
            unlock(&v, "master-pw");
            add(&v, a, &origin("https://example.com"), "alice", "s3cret");
        }
        {
            let v = FileVault::at(&path);
            unlock(&v, "master-pw");
            let found = v.find(a, &origin("https://example.com")).unwrap();
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].username, "alice");
            assert_eq!(v.reveal(a, found[0].id).unwrap().expose(), "s3cret");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 错误主密令必须解锁失败而不是出乱码() {
        let dir = std::env::temp_dir().join(format!("rb-vault-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("vault.json");

        let v = fresh(&path);
        unlock(&v, "right");
        add(&v, SpaceId::new(), &origin("https://example.com"), "u", "p");
        drop(v);

        let v2 = FileVault::at(&path);
        match v2.unlock(UnlockMode::MasterPassword(Secret::new("wrong"))) {
            Err(VaultError::UnlockFailed(msg)) => assert!(msg.contains("主密令不匹配")),
            other => panic!("期望解锁失败，得到 {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 信封落盘后不含任何明文字段() {
        let dir = std::env::temp_dir().join(format!("rb-vault-plain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("vault.json");

        let v = fresh(&path);
        unlock(&v, "pw");
        add(
            &v,
            SpaceId::new(),
            &origin("https://example.com"),
            "alice",
            "top-secret-pw",
        );
        drop(v);

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("top-secret-pw"));
        assert!(!text.contains("alice"));
        assert!(text.contains("\"ciphertext\""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn never_save_跨重启生效() {
        let dir = std::env::temp_dir().join(format!("rb-vault-ns-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("vault.json");
        let a = SpaceId::new();

        {
            let v = fresh(&path);
            unlock(&v, "pw");
            v.mark_never_save(a, origin("https://example.com")).unwrap();
        }
        {
            let v = FileVault::at(&path);
            unlock(&v, "pw");
            assert!(v.is_never_save(a, &origin("https://example.com")).unwrap());
            assert!(matches!(
                v.save(NewCredential {
                    space: a,
                    origin: origin("https://example.com"),
                    username: "u".into(),
                    secret: Secret::new("p"),
                    note: None,
                }),
                Err(VaultError::NeverSave)
            ));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 同用户更新而非新增_跨重启保持() {
        let dir = std::env::temp_dir().join(format!("rb-vault-upd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("vault.json");
        let a = SpaceId::new();

        let v = fresh(&path);
        unlock(&v, "pw");
        add(&v, a, &origin("https://example.com"), "alice", "first");
        add(&v, a, &origin("https://example.com"), "alice", "second");
        drop(v);

        let v2 = FileVault::at(&path);
        unlock(&v2, "pw");
        let found = v2.find(a, &origin("https://example.com")).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].use_count, 1);
        assert_eq!(v2.reveal(a, found[0].id).unwrap().expose(), "second");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 锁定后丢弃全部状态() {
        let dir = std::env::temp_dir().join(format!("rb-vault-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("vault.json");

        let v = fresh(&path);
        unlock(&v, "pw");
        let a = SpaceId::new();
        let id = add(&v, a, &origin("https://example.com"), "alice", "p");
        v.lock();
        assert!(v.is_locked());
        assert!(matches!(
            v.find(a, &origin("https://example.com")),
            Err(VaultError::Locked)
        ));
        assert!(matches!(v.reveal(a, id), Err(VaultError::Locked)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
