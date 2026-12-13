//! 扩展清单与按空间启用状态的落盘实现（ADR-003 / D9 / D7）。
//!
//! 这一层只管**记录**扩展，不加载扩展——真正的 `--load-extension` 注入由
//! `app` 在启动命令行阶段完成（CEF 158 没有热加载 API，见 `docs/P1-CEF-踩坑记录.md`）。
//!
//! 为什么先做 JSON 而不是 `space_ext_state.db`：M4.1 的命题是"管理窗口 + 按空间启停"，
//! 清单很小（几十条），原子写 JSON 已足够；后续 M4.3 的权限/签名审计要事务时
//! 再迁 SQLite，数据结构不用改。

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use bridge::ExtId;
use core_space::Space;
use serde::{Deserialize, Serialize};

use crate::permissions::PermissionLine;
use crate::{ExtError, ExtSource, ExtensionManager, ExtensionRecord, SpaceExtState};

const STORE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedExtension {
    id: String,
    name: String,
    version: String,
    path: String,
    source: String,
    permissions: Vec<String>,
    /// M4.3 起落盘；旧文件没有这个字段时当空表（serde default）。
    #[serde(default)]
    host_permissions: Vec<String>,
    verified: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedState {
    space: String,
    ext: String,
    enabled: bool,
    granted_by_user: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StoreFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    extensions: Vec<PersistedExtension>,
    #[serde(default)]
    space_states: Vec<PersistedState>,
}

/// 扩展清单的落盘存储。
///
/// 全局一份（`global/extensions.json`）：扩展**本体**只有一份；
/// 每条 `space_states` 才决定某个空间是否启用（ADR-003）。
pub struct FileExtensionStore {
    path: PathBuf,
    data: Mutex<StoreFile>,
}

impl FileExtensionStore {
    /// 载入清单；不存在就当空清单（`--paths` 允许在真正启动前读）。
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let data = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<StoreFile>(&text).ok())
            .unwrap_or_default();
        Self {
            path,
            data: Mutex::new(data),
        }
    }

    /// 清单文件路径（诊断用）。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 已安装扩展（稳定顺序 = 落盘顺序）。
    pub fn list(&self) -> Vec<ExtensionRecord> {
        let guard = lock(&self.data);
        guard
            .extensions
            .iter()
            .filter_map(|p| record_from(p).ok())
            .collect()
    }

    /// 按下标取一条（UI 的按钮委托只带下标）。
    pub fn at(&self, idx: usize) -> Option<ExtensionRecord> {
        let guard = lock(&self.data);
        guard.extensions.get(idx).and_then(|p| record_from(p).ok())
    }

    /// 当前空间真正会被 `--load-extension` 加载的路径。
    ///
    /// 未通过结构校验的扩展、未启用的扩展都不进这个列表。
    pub fn enabled_paths(&self, space: &Space) -> Vec<PathBuf> {
        let guard = lock(&self.data);
        let space_key = space.id().to_string();
        guard
            .extensions
            .iter()
            .filter(|p| p.verified)
            .filter(|p| {
                // 没有显式记录时按 ADR-003 的默认态：普通空间启用、无痕禁用。
                match guard
                    .space_states
                    .iter()
                    .find(|s| s.ext == p.id && s.space == space_key)
                {
                    Some(s) => s.enabled,
                    None => !space.is_ephemeral(),
                }
            })
            .map(|p| PathBuf::from(&p.path))
            .collect()
    }

    /// 安装一个未打包扩展目录：读 `manifest.json`、登记、**不加载**。
    ///
    /// 重复安装同一路径是幂等的（返回已有记录），不会生成第二条。
    pub fn install_unpacked(&self, dir: &Path) -> Result<ExtensionRecord, ExtError> {
        let canonical = dir
            .canonicalize()
            .map_err(|e| ExtError::InvalidUnpacked(format!("{}：{e}", dir.display())))?;
        if !canonical.is_dir() {
            return Err(ExtError::InvalidUnpacked(format!(
                "{} 不是目录",
                canonical.display()
            )));
        }

        // 幂等：已经登记过的目录直接返回旧记录，保留用户的启用状态。
        {
            let guard = lock(&self.data);
            let path = canonical.to_string_lossy();
            if let Some(p) = guard.extensions.iter().find(|p| p.path == path) {
                return record_from(p);
            }
        }

        let rec = read_manifest(&canonical)?;
        let p = record_to(&rec);
        let mut guard = lock(&self.data);
        guard.extensions.push(p);
        drop(guard);
        self.save()?;
        Ok(rec)
    }

    /// 安装一个 CRX3 安装包：校验签名 → 解包 → 登记（M4.2）。
    ///
    /// 流程：`crx3::verify` 全链校验通过后，zip 解包到
    /// `<dest_root>/<chrome_id>/`（Chrome 风格 ID，同一包永远同一目录），
    /// 再按清单登记。扩展 ID 是**内容派生**的（crx_id → UUID），
    /// 不是随机生成。
    ///
    /// `verified` 只有在签名、身份自洽、摘要三关全过才为 true——
    /// 任何一关失败都不登记、不落盘。
    pub fn install_crx(
        &self,
        crx_path: &Path,
        dest_root: &Path,
    ) -> Result<ExtensionRecord, ExtError> {
        let bytes = std::fs::read(crx_path)
            .map_err(|e| ExtError::InvalidCrx3(format!("读 {} 失败：{e}", crx_path.display())))?;
        let info = crate::crx3::verify(&bytes)?;

        // 幂等：同一个包（crx_id 相同）重复安装直接返回已有记录。
        {
            let guard = lock(&self.data);
            let id_key = info.ext_id.to_string();
            if let Some(p) = guard.extensions.iter().find(|p| p.id == id_key) {
                return record_from(p);
            }
        }

        let dest = dest_root.join(&info.chrome_id);
        crate::crx3::extract_into(&bytes, &info, &dest)?;

        let rec = read_manifest_as(&dest, info.ext_id, ExtSource::Crx3)?;
        let p = record_to(&rec);
        let mut guard = lock(&self.data);
        guard.extensions.push(p);
        drop(guard);
        self.save()?;
        Ok(rec)
    }

    /// 删除扩展本体及其所有空间状态。
    pub fn remove(&self, id: ExtId) -> Result<(), ExtError> {
        let mut guard = lock(&self.data);
        let before = guard.extensions.len();
        guard.extensions.retain(|p| p.id != id.to_string());
        guard.space_states.retain(|s| s.ext != id.to_string());
        if guard.extensions.len() == before {
            return Err(ExtError::NotFound(id));
        }
        drop(guard);
        self.save()
    }

    /// 某空间下的扩展行（窗口列表数据源）。
    pub fn rows(&self, space: &Space) -> Vec<ExtensionRow> {
        self.list()
            .into_iter()
            .map(|rec| {
                let state = self.space_state(space, rec.id);
                ExtensionRow {
                    id: rec.id,
                    name: rec.name.clone(),
                    version: rec.version.clone(),
                    source: rec.source,
                    verified: rec.verified,
                    enabled: state.enabled,
                    granted_by_user: state.granted_by_user,
                    high_privilege: rec.is_high_privilege(),
                    consent_required: rec.is_high_privilege(),
                    permission_lines: rec.permission_lines(),
                }
            })
            .collect()
    }

    fn save(&self) -> Result<(), ExtError> {
        let guard = lock(&self.data);
        let mut file = (*guard).clone();
        file.version = STORE_VERSION;
        let text = serde_json::to_string_pretty(&file)
            .map_err(|e| ExtError::Io(format!("序列化扩展清单失败：{e}")))?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| ExtError::Io(format!("建目录失败：{e}")))?;
        }
        // 与书签库同款原子写：tmp → rename，崩溃不会留下半截清单。
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, text)
            .map_err(|e| ExtError::Io(format!("写 {} 失败：{e}", tmp.display())))?;
        std::fs::rename(&tmp, &self.path)
            .map_err(|e| ExtError::Io(format!("替换 {} 失败：{e}", self.path.display())))?;
        Ok(())
    }
}

/// 扩展窗口的一行（纯数据，不含 CEF 对象）。
#[derive(Debug, Clone)]
pub struct ExtensionRow {
    pub id: ExtId,
    pub name: String,
    pub version: String,
    pub source: ExtSource,
    pub verified: bool,
    pub enabled: bool,
    pub granted_by_user: bool,
    pub high_privilege: bool,
    /// M4.3：启用此扩展是否需要显式确认（高权限 = 任何空间；无痕 = 所有扩展）。
    /// 注意这是"记录本身的属性"；无痕空间的逐次授权由空间决定，不在这
    /// 个字段里。
    pub consent_required: bool,
    /// 权限展示条目（弹窗与 CLI 共用同一份中文文案）。
    pub permission_lines: Vec<PermissionLine>,
}

impl ExtensionManager for FileExtensionStore {
    fn list(&self) -> Vec<ExtensionRecord> {
        FileExtensionStore::list(self)
    }

    fn install(
        &self,
        path: PathBuf,
        source: ExtSource,
        expected_id: Option<ExtId>,
    ) -> Result<ExtensionRecord, ExtError> {
        // CRX3 要解包，必须有解包目标目录，走 `install_crx`；
        // 这里拿到的一定是未打包目录。
        if source == ExtSource::Crx3 {
            return Err(ExtError::InvalidCrx3(
                "CRX3 安装请走 install_crx（需要解包目标目录）".into(),
            ));
        }
        let rec = self.install_unpacked(&path)?;
        if let Some(want) = expected_id {
            if want != rec.id {
                return Err(ExtError::IdMismatch(rec.id));
            }
        }
        Ok(rec)
    }

    fn uninstall(&self, id: ExtId) -> Result<(), ExtError> {
        self.remove(id)
    }

    fn set_space_enabled(
        &self,
        space: &Space,
        id: ExtId,
        enabled: bool,
        granted_by_user: bool,
    ) -> Result<(), ExtError> {
        // M4.3 授权语义（ADR-003 / D9 / 报告 §10.2）：
        // - 无痕空间：任何扩展启用都要用户逐次授权；
        // - 任何空间：高权限扩展（有高风险权限条目）启用都要显式确认。
        // 默认态（没有显式记录时普通空间默认启用）不走这条——那是
        // 首次安装的默认行为，用户随时可以在窗口里停用。
        if enabled && !granted_by_user {
            let high = guard_high_privilege(&self.data, id);
            if space.is_ephemeral() || high {
                return Err(ExtError::RequiresExplicitGrant);
            }
        }
        let mut guard = lock(&self.data);
        let Some(ext) = guard.extensions.iter().find(|p| p.id == id.to_string()) else {
            return Err(ExtError::NotFound(id));
        };
        if !ext.verified {
            return Err(ExtError::Unverified(id));
        }
        let space_key = space.id().to_string();
        let Some(state) = guard
            .space_states
            .iter_mut()
            .find(|s| s.space == space_key && s.ext == id.to_string())
        else {
            guard.space_states.push(PersistedState {
                space: space_key,
                ext: id.to_string(),
                enabled,
                granted_by_user,
            });
            drop(guard);
            return self.save();
        };
        state.enabled = enabled;
        state.granted_by_user = granted_by_user;
        drop(guard);
        self.save()
    }

    fn space_state(&self, space: &Space, id: ExtId) -> SpaceExtState {
        let guard = lock(&self.data);
        let saved = guard
            .space_states
            .iter()
            .find(|s| s.space == space.id().to_string() && s.ext == id.to_string());
        match saved {
            Some(s) => SpaceExtState {
                space: space.id(),
                ext: id,
                enabled: s.enabled,
                granted_by_user: s.granted_by_user,
            },
            // ADR-003：无痕空间没有记录 = 默认禁用；普通空间默认启用。
            None => SpaceExtState::initial(space, id),
        }
    }
}

fn lock(data: &Mutex<StoreFile>) -> std::sync::MutexGuard<'_, StoreFile> {
    // 存储只在进程内使用；锁中毒说明上一个线程在持锁时 panic，
    // 这里恢复数据继续跑——最坏情况是丢一次内存态写，磁盘文件仍是完整的。
    data.lock().unwrap_or_else(|e| e.into_inner())
}

/// 该扩展是否含高风险权限（给 `set_space_enabled` 的授权判断用）。
fn guard_high_privilege(data: &Mutex<StoreFile>, id: ExtId) -> bool {
    let guard = lock(data);
    guard
        .extensions
        .iter()
        .find(|p| p.id == id.to_string())
        .and_then(|p| record_from(p).ok())
        .is_some_and(|rec| rec.is_high_privilege())
}

fn record_from(p: &PersistedExtension) -> Result<ExtensionRecord, ExtError> {
    let Some(id) = ExtId::parse(&p.id) else {
        return Err(ExtError::InvalidManifest(format!("非法扩展 id：{}", p.id)));
    };
    let source = match p.source.as_str() {
        "preload" => ExtSource::Preload,
        "unpacked" => ExtSource::Unpacked,
        "crx3" => ExtSource::Crx3,
        other => return Err(ExtError::InvalidManifest(format!("未知来源：{other}"))),
    };
    Ok(ExtensionRecord {
        id,
        name: p.name.clone(),
        version: p.version.clone(),
        path: PathBuf::from(&p.path),
        source,
        permissions: p.permissions.clone(),
        host_permissions: p.host_permissions.clone(),
        verified: p.verified,
    })
}

fn record_to(rec: &ExtensionRecord) -> PersistedExtension {
    PersistedExtension {
        id: rec.id.to_string(),
        name: rec.name.clone(),
        version: rec.version.clone(),
        path: rec.path.to_string_lossy().into_owned(),
        source: match rec.source {
            ExtSource::Preload => "preload",
            ExtSource::Unpacked => "unpacked",
            ExtSource::Crx3 => "crx3",
        }
        .to_string(),
        permissions: rec.permissions.clone(),
        host_permissions: rec.host_permissions.clone(),
        verified: rec.verified,
    }
}

/// 从 `manifest.json` 读元信息并做最小结构校验。
///
/// `id` / `source` 由调用方决定：未打包安装随机生成 ID（路径幂等），
/// CRX3 安装用 crx_id 派生（内容幂等）。
fn read_manifest(dir: &Path) -> Result<ExtensionRecord, ExtError> {
    read_manifest_as(dir, ExtId::new(), ExtSource::Unpacked)
}

fn read_manifest_as(dir: &Path, id: ExtId, source: ExtSource) -> Result<ExtensionRecord, ExtError> {
    let manifest = dir.join("manifest.json");
    let text = std::fs::read_to_string(&manifest)
        .map_err(|e| ExtError::InvalidUnpacked(format!("读 {} 失败：{e}", manifest.display())))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| ExtError::InvalidManifest(format!("{}：{e}", manifest.display())))?;
    let mv = value.get("manifest_version").and_then(|v| v.as_u64());
    if !matches!(mv, Some(2) | Some(3)) {
        return Err(ExtError::InvalidManifest(format!(
            "{}：manifest_version 必须是 2 或 3",
            manifest.display()
        )));
    }
    let fallback_name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "未命名扩展".to_string());
    let name = value
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&fallback_name)
        .to_string();
    let version = value
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("0")
        .to_string();
    let permissions = value
        .get("permissions")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    // MV3：host_permissions 是独立字段（URL 匹配模式）；MV2 没有这个
    // 字段，host 模式直接写在 permissions 里，两种都要进语义层。
    let host_permissions = value
        .get("host_permissions")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    Ok(ExtensionRecord {
        id,
        name,
        version,
        path: dir.to_path_buf(),
        source,
        permissions,
        host_permissions,
        verified: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_space::{SpaceManager, SpaceSpec};

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "core-ext-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&d);
        d
    }

    fn make_ext(root: &Path, name: &str) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("manifest.json"),
            format!(
                "{{\"manifest_version\":3,\"name\":\"{name}\",\"version\":\"1.2\",\"permissions\":[\"tabs\"]}}"
            ),
        )
        .unwrap();
        dir
    }

    fn spaces() -> (Space, Space) {
        let m = core_space::InMemorySpaceManager::new();
        (
            m.create(SpaceSpec::persistent("工作")).unwrap(),
            m.create(SpaceSpec::ephemeral("无痕")).unwrap(),
        )
    }

    #[test]
    fn install_reads_manifest_and_persists() {
        let root = temp_dir("install");
        let dir = make_ext(&root, "demo");
        let file = root.join("extensions.json");
        let store = FileExtensionStore::load(&file);
        let rec = store.install_unpacked(&dir).unwrap();
        assert_eq!(rec.name, "demo");
        assert_eq!(rec.version, "1.2");
        assert!(rec.verified);
        assert!(rec.is_high_privilege());

        let again = FileExtensionStore::load(&file);
        assert_eq!(again.list().len(), 1);
        assert_eq!(again.list()[0].id, rec.id);
        // 同一路径重复安装不应产生第二条。
        again.install_unpacked(&dir).unwrap();
        assert_eq!(again.list().len(), 1);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn ephemeral_space_requires_explicit_grant() {
        let root = temp_dir("grant");
        let dir = make_ext(&root, "demo");
        let store = FileExtensionStore::load(root.join("extensions.json"));
        let rec = store.install_unpacked(&dir).unwrap();
        let (normal, ephemeral) = spaces();

        assert!(store.space_state(&normal, rec.id).enabled);
        assert!(!store.space_state(&ephemeral, rec.id).enabled);
        // 首次安装没有显式状态记录时，普通空间也应该真的进启动开关。
        assert_eq!(
            store.enabled_paths(&normal),
            vec![dir.canonicalize().unwrap()]
        );
        assert!(store.enabled_paths(&ephemeral).is_empty());
        assert_eq!(
            store.set_space_enabled(&ephemeral, rec.id, true, false),
            Err(ExtError::RequiresExplicitGrant)
        );
        store
            .set_space_enabled(&ephemeral, rec.id, true, true)
            .unwrap();
        let state = store.space_state(&ephemeral, rec.id);
        assert!(state.enabled && state.granted_by_user);
        assert_eq!(
            store.enabled_paths(&ephemeral),
            vec![dir.canonicalize().unwrap()]
        );

        store
            .set_space_enabled(&normal, rec.id, false, false)
            .unwrap();
        assert!(store.enabled_paths(&normal).is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn state_survives_reload_and_uninstall_clears_it() {
        let root = temp_dir("reload");
        let dir = make_ext(&root, "demo");
        let file = root.join("extensions.json");
        let store = FileExtensionStore::load(&file);
        let rec = store.install_unpacked(&dir).unwrap();
        let (normal, _) = spaces();
        store
            .set_space_enabled(&normal, rec.id, false, false)
            .unwrap();

        let again = FileExtensionStore::load(&file);
        assert!(!again.space_state(&normal, rec.id).enabled);
        assert!(again.enabled_paths(&normal).is_empty());
        again.remove(rec.id).unwrap();
        assert!(again.list().is_empty());
        assert!(FileExtensionStore::load(&file).list().is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn high_privilege_requires_consent_in_any_space() {
        let root = temp_dir("consent");
        // tabs = 高风险权限：普通空间也不能"静默"启用。
        let dir = make_ext(&root, "demo");
        let store = FileExtensionStore::load(root.join("extensions.json"));
        let rec = store.install_unpacked(&dir).unwrap();
        let (normal, ephemeral) = spaces();

        // 默认态仍然生效（首次安装普通空间默认进启动开关）。
        assert!(store.space_state(&normal, rec.id).enabled);
        // 但"停用 → 手动启用"必须显式确认，两个空间都一样。
        store
            .set_space_enabled(&normal, rec.id, false, false)
            .unwrap();
        assert_eq!(
            store.set_space_enabled(&normal, rec.id, true, false),
            Err(ExtError::RequiresExplicitGrant)
        );
        assert_eq!(
            store.set_space_enabled(&ephemeral, rec.id, true, false),
            Err(ExtError::RequiresExplicitGrant)
        );
        store
            .set_space_enabled(&normal, rec.id, true, true)
            .unwrap();
        assert!(store.space_state(&normal, rec.id).enabled);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn low_permission_enables_without_consent() {
        let root = temp_dir("consent-low");
        let dir = root.join("low");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("manifest.json"),
            r#"{"manifest_version":3,"name":"low","version":"1.0","permissions":["storage"]}"#,
        )
        .unwrap();
        let store = FileExtensionStore::load(root.join("extensions.json"));
        let rec = store.install_unpacked(&dir).unwrap();
        assert!(!rec.is_high_privilege());
        let (normal, _) = spaces();
        store
            .set_space_enabled(&normal, rec.id, false, false)
            .unwrap();
        // 低权限扩展：不需要确认就能再启用。
        store
            .set_space_enabled(&normal, rec.id, true, false)
            .unwrap();
        assert!(store.space_state(&normal, rec.id).enabled);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn host_permissions_are_parsed_and_persisted() {
        let root = temp_dir("host-perms");
        let dir = root.join("host");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("manifest.json"),
            r#"{"manifest_version":3,"name":"hosty","version":"1.0",
                "permissions":["storage"],
                "host_permissions":["*://*.github.com/*"]}"#,
        )
        .unwrap();
        let file = root.join("extensions.json");
        let store = FileExtensionStore::load(&file);
        let rec = store.install_unpacked(&dir).unwrap();
        assert_eq!(rec.host_permissions, vec!["*://*.github.com/*".to_string()]);
        assert!(rec.is_high_privilege(), "URL 模式 = 高风险");
        assert!(rec
            .permission_lines()
            .iter()
            .any(|l| l.description.contains("github.com")));

        // 落盘往返保留（旧文件没有该字段也不崩）。
        let again = FileExtensionStore::load(&file);
        let r2 = again.list()[0].clone();
        assert_eq!(r2.host_permissions, rec.host_permissions);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn crx3_install_verifies_extracts_and_registers() {
        use crate::crx3::{chrome_style_id, Crx3Fixture};
        use ed25519_dalek::SigningKey;
        use sha2::{Digest, Sha256};

        let root = temp_dir("crx3");
        let store = FileExtensionStore::load(root.join("extensions.json"));

        let signing = SigningKey::from_bytes(&[42u8; 32]);
        let zip = crate::crx3::make_zip(&[(
            "manifest.json",
            r#"{"manifest_version":3,"name":"signed pkg","version":"3.1","permissions":["tabs"]}"#,
        )]);
        let bytes = Crx3Fixture::good(&signing, zip).build();
        let crx_file = root.join("signed.crx");
        std::fs::write(&crx_file, &bytes).unwrap();

        let rec = store
            .install_crx(&crx_file, &root.join("installed"))
            .unwrap();
        assert_eq!(rec.name, "signed pkg");
        assert_eq!(rec.version, "3.1");
        assert!(rec.verified);
        assert!(rec.is_high_privilege());
        // ID 是内容派生的：crx_id → UUID，重复安装同一包得到同一个 ID。
        let expect_ext = crate::crx3::verify(&bytes).unwrap().ext_id;
        assert_eq!(rec.id, expect_ext);
        // 解包目录用 Chrome 风格 ID 命名，manifest 已就位。
        let chrome_id = chrome_style_id(
            &Sha256::digest(signing.verifying_key().to_bytes())[..16]
                .try_into()
                .unwrap(),
        );
        let dest = root.join("installed").join(&chrome_id);
        assert!(dest.join("manifest.json").is_file());
        // 再次安装同一包：幂等，不会登记第二条。
        let again = store
            .install_crx(&crx_file, &root.join("installed"))
            .unwrap();
        assert_eq!(again.id, rec.id);
        assert_eq!(store.list().len(), 1);
        // CRX3 安装的扩展默认进普通空间的启动开关。
        let m = core_space::InMemorySpaceManager::new();
        let normal = m.create(SpaceSpec::persistent("工作")).unwrap();
        assert_eq!(
            store
                .enabled_paths(&normal)
                .iter()
                .map(|p| p.canonicalize().unwrap())
                .collect::<Vec<_>>(),
            vec![dest.canonicalize().unwrap()]
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn crx3_install_rejects_tampered_package() {
        use crate::crx3::{make_zip, Crx3Fixture};
        use ed25519_dalek::SigningKey;

        let root = temp_dir("crx3-bad");
        let store = FileExtensionStore::load(root.join("extensions.json"));
        let signing = SigningKey::from_bytes(&[99u8; 32]);
        // 签名被改：不登记、不落盘。
        let mut bad = Crx3Fixture::good(&signing, make_zip(&[("manifest.json", "{}")]));
        bad.corrupt_sig = true;
        let crx_file = root.join("bad.crx");
        std::fs::write(&crx_file, bad.build()).unwrap();
        assert!(matches!(
            store.install_crx(&crx_file, &root.join("installed")),
            Err(ExtError::SignatureInvalid(_))
        ));
        assert!(store.list().is_empty());
        // 普通 install 通道依旧不收 CRX3（要解包目录）。
        assert!(store.install(crx_file, ExtSource::Crx3, None).is_err());
        std::fs::remove_dir_all(&root).ok();
    }
}
