//! 平台适配层：应用目录布局 + 系统密钥链（开发文档 §8 / 红线 S9）。
//!
//! 这一层是唯一允许出现 `cfg(target_os)` 分支的地方，上层只看到 trait。

use std::path::{Path, PathBuf};

use bridge::SpaceId;
use zeroize::Zeroizing;

#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    #[error("当前平台不支持该能力：{0}")]
    Unsupported(&'static str),
    #[error("系统密钥链命令失败（exit={code}）：{stderr}")]
    Command { code: i32, stderr: String },
    #[error("密钥链中找不到条目：{0}")]
    NotFound(String),
    #[error("IO 错误：{0}")]
    Io(#[from] std::io::Error),
}

/// 应用目录布局。与开发文档 §8 的文件树一一对应。
///
/// ```text
/// <root>/
/// ├─ app.json
/// ├─ spaces.json
/// ├─ spaces/<uuid>/profile/  + history.db
/// ├─ global/bookmarks.json  space_ext_state.db  vault.db  extensions/<id>/  logs/
/// └─ tmp/
/// ```
#[derive(Debug, Clone)]
pub struct AppPaths {
    root: PathBuf,
}

impl AppPaths {
    /// 绑定到指定根目录（测试与便携模式用）。
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// 按平台惯例发现用户数据目录。
    pub fn discover(app_name: &str) -> Result<Self, PlatformError> {
        let base = if cfg!(target_os = "macos") {
            home()?.join("Library").join("Application Support")
        } else if cfg!(target_os = "windows") {
            PathBuf::from(
                std::env::var("APPDATA")
                    .map_err(|_| PlatformError::Unsupported("APPDATA 未设置"))?,
            )
        } else {
            std::env::var("XDG_DATA_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|_| {
                    home()
                        .unwrap_or_else(|_| PathBuf::from("."))
                        .join(".local/share")
                })
        };
        Ok(Self::at(base.join(app_name)))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn app_config(&self) -> PathBuf {
        self.root.join("app.json")
    }

    /// 空间清单（不含任何凭据）。
    pub fn spaces_index(&self) -> PathBuf {
        self.root.join("spaces.json")
    }

    pub fn space_dir(&self, space: SpaceId) -> PathBuf {
        self.root.join("spaces").join(space.to_string())
    }

    /// CEF 的 `cache_path`：每空间独立，绝不共用（§11.2）。
    pub fn space_profile_dir(&self, space: SpaceId) -> PathBuf {
        self.space_dir(space).join("profile")
    }

    /// 历史按空间落库（ADR-002）。
    pub fn space_history_db(&self, space: SpaceId) -> PathBuf {
        self.space_dir(space).join("history.db")
    }

    pub fn global_dir(&self) -> PathBuf {
        self.root.join("global")
    }

    /// 权威书签，全局唯一（ADR-001）。`spaces/<id>/` 下**不应**存在书签文件。
    pub fn bookmarks_file(&self) -> PathBuf {
        self.global_dir().join("bookmarks.json")
    }

    /// 扩展启用状态（按空间，ADR-003）。
    pub fn space_ext_state_db(&self) -> PathBuf {
        self.global_dir().join("space_ext_state.db")
    }

    pub fn vault_db(&self) -> PathBuf {
        self.global_dir().join("vault.db")
    }

    pub fn extensions_dir(&self) -> PathBuf {
        self.global_dir().join("extensions")
    }

    /// 扩展清单（全局唯一；启用状态按空间存在同一份文件里，ADR-003）。
    pub fn extensions_index(&self) -> PathBuf {
        self.global_dir().join("extensions.json")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.global_dir().join("logs")
    }

    /// 导入中转目录：用完即删（§8.2 第 6 步）。
    pub fn tmp_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }

    pub fn ensure_dirs(&self) -> Result<(), PlatformError> {
        for dir in [
            self.root.clone(),
            self.global_dir(),
            self.global_dir().join("extensions"),
            self.logs_dir(),
            self.tmp_dir(),
            self.root.join("spaces"),
        ] {
            std::fs::create_dir_all(dir)?;
        }
        Ok(())
    }
}

fn home() -> Result<PathBuf, PlatformError> {
    std::env::var("HOME")
        .map(PathBuf::from)
        .map_err(|_| PlatformError::Unsupported("HOME 未设置"))
}

/// 系统密钥链/凭据管理器抽象。
///
/// 用途：取 Chrome `Safe Storage` 口令（§8.3）、存放本产品保险库主密钥。
pub trait SecretStore: Send + Sync {
    fn get(&self, service: &str, account: &str) -> Result<Zeroizing<String>, PlatformError>;
    fn set(&self, service: &str, account: &str, value: &str) -> Result<(), PlatformError>;
}

/// macOS 实现：调用 `security` 读取通用密码项。
///
/// **警告**：首次读取会弹出系统授权对话框，必须由用户在真实会话中点击"允许"，
/// 无法静默完成（M0 V3 的验收需要人工介入）。
#[cfg(target_os = "macos")]
#[derive(Debug, Default, Clone, Copy)]
pub struct MacKeychain;

#[cfg(target_os = "macos")]
impl SecretStore for MacKeychain {
    fn get(&self, service: &str, account: &str) -> Result<Zeroizing<String>, PlatformError> {
        let out = std::process::Command::new("security")
            .args(["find-generic-password", "-s", service, "-a", account, "-w"])
            .output()
            .map_err(PlatformError::Io)?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if stderr.contains("could not be found") {
                return Err(PlatformError::NotFound(format!("{service}/{account}")));
            }
            return Err(PlatformError::Command {
                code: out.status.code().unwrap_or(-1),
                stderr,
            });
        }

        let value = String::from_utf8_lossy(&out.stdout)
            .trim_end_matches('\n')
            .to_string();
        Ok(Zeroizing::new(value))
    }

    fn set(&self, service: &str, account: &str, value: &str) -> Result<(), PlatformError> {
        let out = std::process::Command::new("security")
            .args([
                "add-generic-password",
                "-U",
                "-s",
                service,
                "-a",
                account,
                "-w",
                value,
            ])
            .output()
            .map_err(PlatformError::Io)?;
        if !out.status.success() {
            return Err(PlatformError::Command {
                code: out.status.code().unwrap_or(-1),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(())
    }
}

/// 非 macOS 的占位实现：M0 只做 macOS，Windows/Linux 在 M6 前补齐。
#[cfg(not(target_os = "macos"))]
#[derive(Debug, Default, Clone, Copy)]
pub struct MacKeychain;

#[cfg(not(target_os = "macos"))]
impl SecretStore for MacKeychain {
    fn get(&self, _: &str, _: &str) -> Result<Zeroizing<String>, PlatformError> {
        Err(PlatformError::Unsupported("该系统密钥链实现尚未接入"))
    }

    fn set(&self, _: &str, _: &str, _: &str) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("该系统密钥链实现尚未接入"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_matches_doc_section_8() {
        let p = AppPaths::at("/tmp/app");
        let space = SpaceId::new();

        assert_eq!(p.spaces_index(), Path::new("/tmp/app/spaces.json"));
        assert_eq!(
            p.bookmarks_file(),
            Path::new("/tmp/app/global/bookmarks.json")
        );
        assert_eq!(p.vault_db(), Path::new("/tmp/app/global/vault.db"));
        assert_eq!(
            p.space_ext_state_db(),
            Path::new("/tmp/app/global/space_ext_state.db")
        );
        assert_eq!(
            p.extensions_index(),
            Path::new("/tmp/app/global/extensions.json")
        );
        assert_eq!(
            p.space_profile_dir(space),
            Path::new(&format!("/tmp/app/spaces/{space}/profile"))
        );
        assert_eq!(
            p.space_history_db(space),
            Path::new(&format!("/tmp/app/spaces/{space}/history.db"))
        );
    }

    #[test]
    fn no_bookmarks_under_space_dir() {
        // ADR-001：书签全局唯一，空间目录里不应出现 bookmarks.json
        let p = AppPaths::at("/tmp/app");
        let space = SpaceId::new();
        assert!(!p.space_dir(space).join("bookmarks.json").exists());
    }

    #[test]
    fn ensure_dirs_creates_layout() {
        let root = std::env::temp_dir().join(format!("paths-{}", std::process::id()));
        let p = AppPaths::at(&root);
        p.ensure_dirs().unwrap();
        assert!(p.global_dir().is_dir());
        assert!(p.tmp_dir().is_dir());
        assert!(p.extensions_dir().is_dir());
        std::fs::remove_dir_all(&root).ok();
    }
}
