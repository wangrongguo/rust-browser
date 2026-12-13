//! 空间清单的持久化：`spaces.json`（开发文档 §8 目录布局）。
//!
//! # 为什么清单要落盘
//!
//! ADR-002 要求历史**按空间落库**。这件事要有意义，空间得有**稳定身份**：
//! - 历史库路径是 `spaces/<space_id>/history.db`；
//! - "全部历史"聚合视图要标出每条记录来自哪个空间（要有名字和颜色）；
//! - CEF 的缓存目录也按空间分开（一空间一 context，D2）。
//!
//! 空间**切换 UI** 属于 M3；这里只落"清单 + 当前空间"这一层最小实现。
//!
//! # 清单里放什么、不放什么
//!
//! 只放身份与展示信息：**id / 名字 / 颜色 / 是否无痕 / 创建时间**。
//! 凭据、Cookie、历史正文都**不在**这里（凭据在 `global/vault.db`，
//! 按空间存但主键含 `space_id`，见开发文档 §8.1）。
//!
//! # 落盘格式
//!
//! ```json
//! {
//!   "version": 1,
//!   "current": "6f1c…",
//!   "spaces": [
//!     {"id": "6f1c…", "name": "工作", "color": "blue", "ephemeral": false, "created_at": 1765600000}
//!   ]
//! }
//! ```

use std::path::PathBuf;

use bridge::SpaceId;
use serde::{Deserialize, Serialize};

use crate::{Space, SpaceColor};

/// 空间清单文件格式版本。
pub const SPACES_SCHEMA_VERSION: u32 = 1;

/// 空间级代理配置（M3）。
///
/// # 为什么是"启动时生效"
///
/// CEF 158 的 `CefRequestContext` **没有** `SetProxyConfiguration`（查过
/// `cef_request_context.h` 与 capi 头文件，不存在这个 API），也没有 per-request
/// 代理回调。所以空间级代理只能在**建 context 之前**通过命令行开关注入，
/// 即"切换空间 → 受控重启 → 新空间的代理生效"。这与空间切换本身的语义一致：
/// CEF 的缓存/Cookie 上下文也是在启动时按空间绑定的。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProxyConfig {
    /// `direct`（直连）/ `system`（跟随系统）/ `http` / `https` / `socks5`。
    pub mode: String,
    /// 代理主机（mode 需要代理时必填）。
    pub host: String,
    /// 代理端口。
    pub port: u16,
    /// 不走代理的地址模式，分号分隔（Chromium 的 bypass list 语法）。
    pub bypass: Vec<String>,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            mode: "direct".to_string(),
            host: String::new(),
            port: 0,
            bypass: Vec::new(),
        }
    }
}

impl ProxyConfig {
    /// 配置是否合法（CLI 与 GUI 写入前共用同一套校验）。
    pub fn validate(&self) -> Result<(), String> {
        match self.mode.as_str() {
            "direct" | "system" => Ok(()),
            "http" | "https" | "socks5" => {
                if self.host.trim().is_empty() {
                    return Err("代理模式需要填写主机".to_string());
                }
                if self.port == 0 {
                    return Err("代理模式需要填写端口（1~65535）".to_string());
                }
                Ok(())
            }
            other => Err(format!("不支持的代理模式：{other}")),
        }
    }

    /// 直连/跟随系统时不需要注入开关。
    pub fn needs_switch(&self) -> bool {
        matches!(self.mode.as_str(), "http" | "https" | "socks5")
    }

    /// `--proxy-server` 的值，例如 `http=127.0.0.1:8080`。
    pub fn server_value(&self) -> Option<String> {
        if !self.needs_switch() {
            return None;
        }
        Some(format!("{}={}:{}", self.mode, self.host.trim(), self.port))
    }

    /// `--proxy-bypass-list` 的值；没有绕过项时返回空串（不注入开关）。
    pub fn bypass_value(&self) -> String {
        self.bypass
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(";")
    }
}

/// 清单里的一条空间记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpaceRecord {
    /// 空间 id（UUID 字符串）。
    pub id: String,
    /// 显示名。
    pub name: String,
    /// 颜色名（`blue`/`green`/`amber`/`purple`/`red`/`gray`）。
    pub color: String,
    /// 无痕空间：不写历史/表单/密码，扩展默认禁用（ADR-003 / D8）。
    #[serde(default)]
    pub ephemeral: bool,
    /// 创建时间（Unix 秒）。
    #[serde(default)]
    pub created_at: i64,
    /// 空间级代理（旧清单没这一项，反序列化时走 `Default` = 直连）。
    #[serde(default)]
    pub proxy: ProxyConfig,
}

impl SpaceRecord {
    /// 还原成强类型空间 id。
    pub fn space_id(&self) -> Option<SpaceId> {
        SpaceId::parse(&self.id)
    }

    /// 空间的 ARGB 颜色（UI 上色用）。
    pub fn color_argb(&self) -> u32 {
        color_argb(&self.color)
    }

    /// 颜色名 → `SpaceColor`。
    pub fn space_color(&self) -> SpaceColor {
        color_from_name(&self.color)
    }

    /// 还原成领域模型 [`Space`]。
    pub fn to_space(&self) -> Option<Space> {
        Some(Space::from_parts(
            self.space_id()?,
            self.name.clone(),
            self.space_color(),
            self.ephemeral,
            self.created_at,
        ))
    }
}

/// 颜色名 → ARGB。
///
/// 取 Chrome 的品牌色，和浏览器本身的配色是一套的。
pub fn color_argb(name: &str) -> u32 {
    match name {
        "green" => 0xFF34_A853,
        "amber" => 0xFFFB_BC04,
        "purple" => 0xFF93_34E6,
        "red" => 0xFFEA_4335,
        "gray" => 0xFF9A_A0A6,
        // blue 是默认色，也是"未知颜色名"的兜底。
        _ => 0xFF1A_73E8,
    }
}

/// 颜色名 → `SpaceColor`。
pub fn color_from_name(name: &str) -> SpaceColor {
    match name {
        "green" => SpaceColor::Green,
        "amber" => SpaceColor::Amber,
        "purple" => SpaceColor::Purple,
        "red" => SpaceColor::Red,
        "gray" => SpaceColor::Gray,
        _ => SpaceColor::Blue,
    }
}

/// 颜色名（`SpaceColor` → 落盘用的短名字）。
pub fn color_name(c: SpaceColor) -> &'static str {
    match c {
        SpaceColor::Blue => "blue",
        SpaceColor::Green => "green",
        SpaceColor::Amber => "amber",
        SpaceColor::Purple => "purple",
        SpaceColor::Red => "red",
        SpaceColor::Gray => "gray",
    }
}

/// 按下标轮转分配颜色（新建空间时用，避免全是同色）。
pub fn color_for_index(i: usize) -> &'static str {
    color_name(SpaceColor::for_index(i))
}

/// 落盘格式。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct SpacesFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    current: Option<String>,
    #[serde(default)]
    spaces: Vec<SpaceRecord>,
}

/// 空间清单（内存 + 落盘）。
#[derive(Debug, Default)]
pub struct SpaceRegistry {
    /// 清单文件路径；`None` 表示没有落盘位置（只在内存里用）。
    path: Option<PathBuf>,
    spaces: Vec<SpaceRecord>,
    current: Option<SpaceId>,
    /// 读盘时遇到的问题（文件坏了 / 有记录解析不出 id）。
    ///
    /// `core-*` 不引日志库，所以把问题**存起来**交给上层记日志。
    load_warning: Option<String>,
}

impl SpaceRegistry {
    /// 从磁盘读清单。文件不存在或坏了都按**空清单**处理——空间清单坏了
    /// 不该让浏览器打不开。
    pub fn load(path: Option<PathBuf>) -> Self {
        let Some(p) = path.clone() else {
            return Self::default();
        };
        let mut warning: Option<String> = None;
        let mut spaces: Vec<SpaceRecord> = Vec::new();
        let mut current: Option<SpaceId> = None;

        if let Ok(text) = std::fs::read_to_string(&p) {
            match serde_json::from_str::<SpacesFile>(&text) {
                Ok(mut file) => {
                    // 丢掉解析不出 id 的记录：它们指向不了任何目录，留着只会污染聚合视图。
                    let before = file.spaces.len();
                    file.spaces.retain(|r| r.space_id().is_some());
                    let dropped = before - file.spaces.len();
                    if dropped > 0 {
                        warning = Some(format!("空间清单里有 {dropped} 条记录解析不出 id，已丢弃"));
                    }
                    spaces = file.spaces;
                    current = file.current.as_deref().and_then(SpaceId::parse);
                }
                Err(_) => {
                    warning = Some(format!("空间清单解析失败（按空清单处理）：{}", p.display()));
                }
            }
        }

        Self {
            path,
            spaces,
            current,
            load_warning: warning,
        }
    }

    /// 读盘时遇到的问题（上层负责记日志）。
    pub fn load_warning(&self) -> Option<&str> {
        self.load_warning.as_deref()
    }

    /// 落盘（原子写：tmp → rename）。
    pub fn save(&self) -> Result<(), String> {
        let Some(path) = self.path.as_ref() else {
            return Err("没有数据目录，空间清单无法落盘".to_string());
        };
        let file = SpacesFile {
            version: SPACES_SCHEMA_VERSION,
            current: self.current.map(|c| c.to_string()),
            spaces: self.spaces.clone(),
        };
        let text = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("建目录失败：{e}"))?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text).map_err(|e| format!("写 {} 失败：{e}", tmp.display()))?;
        std::fs::rename(&tmp, path).map_err(|e| format!("替换 {} 失败：{e}", path.display()))?;
        Ok(())
    }

    /// 清单文件路径（诊断用）。
    pub fn path(&self) -> Option<&PathBuf> {
        self.path.as_ref()
    }

    /// 全部空间记录。
    pub fn records(&self) -> &[SpaceRecord] {
        &self.spaces
    }

    /// 某个空间的记录。
    pub fn get(&self, space: SpaceId) -> Option<&SpaceRecord> {
        self.spaces.iter().find(|r| r.space_id() == Some(space))
    }

    /// 全部空间 id。
    pub fn space_ids(&self) -> Vec<SpaceId> {
        self.spaces.iter().filter_map(|r| r.space_id()).collect()
    }

    /// 当前空间（清单里显式记录的）。
    pub fn current(&self) -> Option<SpaceId> {
        self.current
    }

    /// 设定当前空间。
    pub fn set_current(&mut self, space: SpaceId) {
        self.current = Some(space);
    }

    /// 新建一个空间并登记（不落盘，调用方决定要不要 `save`）。
    pub fn create(&mut self, name: &str, ephemeral: bool) -> SpaceRecord {
        let id = SpaceId::new();
        let rec = SpaceRecord {
            id: id.to_string(),
            name: name.trim().to_string(),
            color: color_for_index(self.spaces.len()).to_string(),
            ephemeral,
            created_at: now_secs(),
            proxy: ProxyConfig::default(),
        };
        self.spaces.push(rec.clone());
        rec
    }

    /// 登记一个**已存在**的空间（`RB_SPACE` 指向清单里没有的空间时用）。
    pub fn adopt(&mut self, space: SpaceId, name: &str) -> SpaceRecord {
        let rec = SpaceRecord {
            id: space.to_string(),
            name: name.to_string(),
            color: color_for_index(self.spaces.len()).to_string(),
            ephemeral: false,
            created_at: now_secs(),
            proxy: ProxyConfig::default(),
        };
        self.spaces.push(rec.clone());
        rec
    }

    /// 空间是不是无痕的。
    pub fn is_ephemeral(&self, space: SpaceId) -> bool {
        self.get(space).map(|r| r.ephemeral).unwrap_or(false)
    }

    /// 空间的显示名（找不到就退回 id 前 8 位）。
    pub fn name_of(&self, space: SpaceId) -> String {
        match self.get(space) {
            Some(r) => r.name.clone(),
            None => space.to_string()[..8].to_string(),
        }
    }

    /// 空间的 ARGB 颜色。
    pub fn color_of(&self, space: SpaceId) -> u32 {
        self.get(space)
            .map(|r| r.color_argb())
            .unwrap_or(0xFF9A_A0A6)
    }

    /// 空间的代理配置（找不到就直连）。
    pub fn proxy_of(&self, space: SpaceId) -> ProxyConfig {
        self.get(space).map(|r| r.proxy.clone()).unwrap_or_default()
    }

    /// 改空间名（不落盘，调用方决定何时 `save`）。
    pub fn set_name(&mut self, space: SpaceId, name: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("空间名不能为空".to_string());
        }
        self.record_mut(space)?.name = name.to_string();
        Ok(())
    }

    /// 改空间颜色；颜色名必须在六色调色板里。
    pub fn set_color(&mut self, space: SpaceId, color: &str) -> Result<(), String> {
        if !matches!(
            color,
            "blue" | "green" | "amber" | "purple" | "red" | "gray"
        ) {
            return Err(format!("不支持的颜色：{color}"));
        }
        self.record_mut(space)?.color = color.to_string();
        Ok(())
    }

    /// 改空间代理；写入前按 [`ProxyConfig::validate`] 校验。
    pub fn set_proxy(&mut self, space: SpaceId, proxy: ProxyConfig) -> Result<(), String> {
        proxy.validate()?;
        self.record_mut(space)?.proxy = proxy;
        Ok(())
    }

    /// 删除空间；如果删的是当前空间，把 `current` 置空（下次解析会挑第一个）。
    pub fn remove(&mut self, space: SpaceId) -> Result<(), String> {
        let before = self.spaces.len();
        self.spaces.retain(|r| r.space_id() != Some(space));
        if self.spaces.len() == before {
            return Err(format!("空间不存在：{space}"));
        }
        if self.current == Some(space) {
            self.current = None;
        }
        Ok(())
    }

    /// 取可变记录的内部入口（所有写操作都从这里走，保证 id 合法）。
    fn record_mut(&mut self, space: SpaceId) -> Result<&mut SpaceRecord, String> {
        self.spaces
            .iter_mut()
            .find(|r| r.space_id() == Some(space))
            .ok_or_else(|| format!("空间不存在：{space}"))
    }

    /// 解析当前空间，并保证清单里**至少有一个**空间。
    ///
    /// 顺序：显式指定（`RB_SPACE` / `--space`）→ 清单 `current` → 第一个空间 → 自动建"默认"。
    ///
    /// 显式指定的空间如果还没登记，会**补登记**一条——脚本不该因为
    /// "空间还没建过"就跑不起来。
    pub fn resolve_current(&mut self, requested: Option<SpaceId>) -> SpaceId {
        if let Some(id) = requested {
            if self.get(id).is_none() {
                self.adopt(id, "外部指定");
            }
            self.current = Some(id);
            return id;
        }
        if let Some(c) = self.current {
            if self.get(c).is_some() {
                return c;
            }
        }
        if let Some(first) = self.spaces.first().and_then(|r| r.space_id()) {
            self.current = Some(first);
            return first;
        }
        let rec = self.create("默认", false);
        match rec.space_id() {
            Some(id) => {
                self.current = Some(id);
                let _ = self.save();
                id
            }
            None => SpaceId::new(),
        }
    }
}

/// 当前 Unix 秒。
fn now_secs() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_registry(tag: &str) -> (SpaceRegistry, PathBuf) {
        let dir = std::env::temp_dir().join(format!("rb-spaces-{tag}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let path = dir.join("spaces.json");
        (SpaceRegistry::load(Some(path.clone())), dir)
    }

    #[test]
    fn empty_registry_creates_default() -> Result<(), Box<dyn std::error::Error>> {
        let (mut reg, dir) = tmp_registry("default");
        let id = reg.resolve_current(None);
        assert_eq!(reg.records().len(), 1);
        assert_eq!(reg.current(), Some(id));
        assert!(!reg.is_ephemeral(id));
        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }

    #[test]
    fn save_and_load_round_trip() -> Result<(), Box<dyn std::error::Error>> {
        let (mut reg, dir) = tmp_registry("rt");
        let a = reg.create("工作", false);
        let b = reg.create("比价", true);
        let aid = a.space_id().ok_or("空间 id 解析失败")?;
        let bid = b.space_id().ok_or("空间 id 解析失败")?;
        reg.set_current(bid);
        reg.save()?;

        let again = SpaceRegistry::load(Some(dir.join("spaces.json")));
        assert_eq!(again.records().len(), 2);
        assert_eq!(again.current(), Some(bid));
        assert!(again.is_ephemeral(bid));
        assert!(!again.is_ephemeral(aid));
        assert_eq!(again.name_of(aid), "工作");
        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }

    #[test]
    fn broken_file_falls_back_to_empty() -> Result<(), Box<dyn std::error::Error>> {
        let (_reg, dir) = tmp_registry("broken");
        let path = dir.join("spaces.json");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(&path, "{ 这不是 json")?;
        let loaded = SpaceRegistry::load(Some(path));
        assert!(loaded.records().is_empty());
        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }

    #[test]
    fn requested_space_is_adopted_when_missing() -> Result<(), Box<dyn std::error::Error>> {
        let (mut reg, dir) = tmp_registry("adopt");
        let want = SpaceId::new();
        let got = reg.resolve_current(Some(want));
        assert_eq!(got, want);
        assert_eq!(reg.records().len(), 1);
        assert!(reg.get(want).is_some());
        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }

    #[test]
    fn colors_rotate_and_map() -> Result<(), Box<dyn std::error::Error>> {
        let (mut reg, dir) = tmp_registry("color");
        let a = reg.create("a", false);
        let b = reg.create("b", false);
        assert_ne!(a.color, b.color);
        assert_eq!(color_argb("green"), 0xFF34_A853);
        assert_eq!(color_argb("不存在"), color_argb("blue"));
        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }

    #[test]
    fn proxy_config_validates_and_formats() {
        let direct = ProxyConfig::default();
        assert!(!direct.needs_switch());
        assert_eq!(direct.server_value(), None);
        assert!(direct.validate().is_ok());

        let mut p = ProxyConfig {
            mode: "http".to_string(),
            host: "127.0.0.1".to_string(),
            port: 8080,
            bypass: vec!["localhost".to_string(), " *.internal".to_string()],
        };
        assert!(p.validate().is_ok());
        assert_eq!(p.server_value().as_deref(), Some("http=127.0.0.1:8080"));
        assert_eq!(p.bypass_value(), "localhost;*.internal");

        p.host.clear();
        assert!(p.validate().is_err());
        p.mode = "socks5".to_string();
        p.host = "proxy.example".to_string();
        assert_eq!(
            p.server_value().as_deref(),
            Some("socks5=proxy.example:8080")
        );

        let system = ProxyConfig {
            mode: "system".to_string(),
            ..Default::default()
        };
        assert!(!system.needs_switch());
        assert!(ProxyConfig {
            mode: "bogus".to_string(),
            ..Default::default()
        }
        .validate()
        .is_err());
    }

    #[test]
    fn rename_recolor_proxy_and_remove_round_trip() -> Result<(), Box<dyn std::error::Error>> {
        let (mut reg, dir) = tmp_registry("mutate");
        let a = reg.create("工作", false);
        let id = a.space_id().ok_or("id 解析失败")?;
        reg.set_current(id);

        reg.set_name(id, " 新名字 ")?;
        reg.set_color(id, "purple")?;
        reg.set_proxy(
            id,
            ProxyConfig {
                mode: "http".to_string(),
                host: "127.0.0.1".to_string(),
                port: 3128,
                bypass: vec!["127.0.0.1".to_string()],
            },
        )?;
        reg.save()?;

        let again = SpaceRegistry::load(Some(dir.join("spaces.json")));
        assert_eq!(again.name_of(id), "新名字");
        assert_eq!(again.get(id).map(|r| r.color.as_str()), Some("purple"));
        assert_eq!(
            again.proxy_of(id).server_value().as_deref(),
            Some("http=127.0.0.1:3128")
        );

        assert!(reg.set_color(id, "彩虹色").is_err());
        assert!(reg.set_name(id, "  ").is_err());
        reg.remove(id)?;
        assert_eq!(reg.current(), None);
        assert!(reg.remove(id).is_err());
        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }

    #[test]
    fn old_spaces_json_without_proxy_loads_as_direct() -> Result<(), Box<dyn std::error::Error>> {
        let (_reg, dir) = tmp_registry("legacy");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("spaces.json"),
            r#"{"version":1,"spaces":[{"id":"6f1c1e9e-2b3a-4c4d-8e5f-0a1b2c3d4e5f","name":"老空间","color":"blue"}]}"#,
        )?;
        let loaded = SpaceRegistry::load(Some(dir.join("spaces.json")));
        assert_eq!(loaded.records().len(), 1);
        assert!(!loaded.proxy_of(loaded.space_ids()[0]).needs_switch());
        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }
}
