//! 密码捕获与填充（M5.2）：ext-password 扩展 ↔ 主进程的桥。
//!
//! # 捕获（页面 → 主进程）
//!
//! ext-password 的 content script 在 submit 时把凭据写进 `document.title`
//! （前缀 `RBPW:`），`on_title_change` 拦截后调 [`on_captured`]。
//! 这是 CEF 158 无 `CefExtensionHandler` 下唯一可用的「页面 → 主进程」通道；
//! 前缀 payload 不进标签标题、不进日志（明文红线 S1）。
//!
//! # 填充（主进程 → 页面）
//!
//! 不需要扩展配合：`Browser::main_frame().execute_java_script()` 直接注入
//! 填表脚本（值经 JSON 转义成字符串字面量）。明文只在调用瞬间存在。
//!
//! # 决策（core-autofill / core-vault 的接线）
//!
//! - 空间是**页面真实所在空间**（`spaces::current_space()`），绝不信任
//!   扩展上报的任何字段（origin 从 `LAST_URL` 反查，S10）；
//! - 无痕空间：捕获直接丢弃（`EphemeralForbidden`）；
//! - `never_save`：不提示；
//! - 同 origin 同用户名同密码已存在：不提示；
//! - 其余：进入「待保存」状态，等 M5.3 的气泡 UI 确认；
//!   `RB_PW_SAVE=1`（e2e 剧本）跳过 UI 直接落库。

use std::sync::{Mutex, OnceLock};

use bridge::{Origin, SpaceId};
use core_vault::{store::FileVault, NewCredential, Secret, UnlockMode, Vault};

// `execute_java_script` 在 `ImplFrame` trait 上，glob 引入。
use cef::*;

/// vault 全局单例。`FileVault::unlock` 幂等（重复 unlock 会重读信封，
/// 写回时用最新 payload），加 `Mutex` 防并发写。
static VAULT: OnceLock<Mutex<FileVault>> = OnceLock::new();

/// 待保存的捕获（M5.3 气泡 UI 从这里取）。**明文字段**——只放内存，
/// 不实现 Debug，不进日志。M5.2 阶段 UI 未接，字段先处于只写状态。
#[allow(dead_code)] // M5.3 气泡接线后消失
struct PendingCapture {
    origin: Origin,
    username: String,
    password: String,
}

static PENDING: Mutex<Option<PendingCapture>> = Mutex::new(None);

/// 全局 vault。首次调用时解锁（OsKeychain 模式 = `RB_VAULT_KEY` /
/// mock 开发密钥）。解锁失败返回 None（vault 不可用时功能整体降级，
/// 不影响浏览）。
pub(crate) fn vault() -> Option<&'static Mutex<FileVault>> {
    let v = VAULT.get_or_init(|| {
        let path = crate::appdata::app_paths()
            .map(|p| p.global_dir().join("vault.json"))
            .unwrap_or_else(|| std::path::PathBuf::from("vault.json"));
        Mutex::new(FileVault::at(path))
    });
    {
        let guard = v.lock().expect("vault mutex poisoned");
        if !guard.is_locked() {
            return Some(v);
        }
    }
    let guard = v.lock().expect("vault mutex poisoned");
    match guard.unlock(UnlockMode::OsKeychain) {
        Ok(()) => Some(v),
        Err(e) => {
            // 只记原因，不记内容。
            tracing::warn!("保险库解锁失败，密码功能降级：{e}");
            None
        }
    }
}

/// 捕获结果：主进程下一步该干什么。
pub(crate) enum CaptureDecision {
    /// 已入库（同密码已存在或剧本模式直接保存）。
    Saved,
    /// 等用户确认（M5.3 气泡）；此时 PENDING 已就位。
    NeedsPrompt,
    /// 不动作（无痕 / never_save / vault 不可用）。
    Ignored,
}

/// 从完整页面 URL 提取 origin（`scheme://host[:port]`）。
///
/// [`Origin::parse`] 刻意拒绝带路径的输入（bridge 的严格语义），
/// 页面 URL 必须先在这里剥掉路径/查询。非 http(s) 的内部页返回 None。
pub(crate) fn origin_of(page_url: &str) -> Option<Origin> {
    let (scheme, rest) = page_url.split_once("://")?;
    if scheme != "https" && scheme != "http" {
        return None;
    }
    let host = rest.split(['/', '?', '#']).next()?;
    if host.is_empty() {
        return None;
    }
    Origin::parse(&format!("{scheme}://{host}")).ok()
}

/// `on_title_change` 拦截到 `RBPW:` 前缀后的入口。
///
/// `page_url` 是主进程从 LAST_URL 反查的页面真实地址——**不信任扩展**。
/// 返回 true 表示已识别并处理，调用方不应把该标题显示出去。
pub(crate) fn on_captured(payload: &str, page_url: &str) -> bool {
    let Some(origin) = origin_of(page_url) else {
        return true; // 前缀对但 URL 不可信（chrome:// 等内部页）——丢弃
    };
    // payload 形如 `u=<b64url>;p=<b64url>`
    let (u_part, p_part) = match payload.split_once(';') {
        Some(x) => x,
        None => return true,
    };
    if !u_part.starts_with("u=") || !p_part.starts_with("p=") {
        return true;
    }
    let username = b64url_decode(&u_part[2..]);
    let password = b64url_decode(&p_part[2..]);
    if password.is_empty() {
        return true;
    }
    tracing::info!(
        "密码捕获：origin={origin} 用户名长度={}",
        username.chars().count()
    );

    let decision = decide(&origin, username.clone(), password.clone());
    match decision {
        CaptureDecision::Saved => {}
        CaptureDecision::NeedsPrompt => {
            // 已在 UI 线程（on_title_change），直接存 PENDING + 弹气泡。
            let site = site_label(&origin);
            *PENDING.lock().expect("pending mutex poisoned") = Some(PendingCapture {
                origin: origin.clone(),
                username: username.clone(),
                password,
            });
            crate::cef_shell::request_save_prompt(&site, &username);
        }
        CaptureDecision::Ignored => {}
    }
    true
}

/// 展示用短名：origin 去掉 scheme://。
fn site_label(origin: &Origin) -> String {
    origin
        .as_str()
        .split_once("://")
        .map(|(_, rest)| rest.to_string())
        .unwrap_or_else(|| origin.as_str().to_string())
}

/// 待填充候选的元信息（**不含明文**；填充时再 reveal）。
static FILL_PENDING: Mutex<Option<core_vault::CredentialMeta>> = Mutex::new(None);

/// 登录页加载完成时的填充提示决策：vault 里有该 origin 的候选且空间
/// 允许（非无痕）时返回 `(站点, 用户名)` 并把候选放进 FILL_PENDING，
/// 由 cef_shell 弹填充气泡。已弹过（FILL_PENDING 非空）则不重复弹。
pub(crate) fn maybe_prompt_fill(page_url: &str) -> Option<(String, String)> {
    // 已有待填充候选：页面还没被填充，不叠加第二个气泡。
    if FILL_PENDING.lock().expect("fill mutex poisoned").is_some() {
        return None;
    }
    let space_obj = crate::spaces::current_space_object()?;
    if space_obj.is_ephemeral() {
        return None; // 无痕空间不填充
    }
    let origin = origin_of(page_url)?;
    let space = space_obj.id();
    let meta = find_first(space, &origin)?;
    let site = site_label(&origin);
    let user = meta.username.clone();
    *FILL_PENDING.lock().expect("fill mutex poisoned") = Some(meta);
    Some((site, user))
}

/// 取走待填充候选（气泡「填充」按钮用）。
pub(crate) fn take_fill_pending() -> Option<core_vault::CredentialMeta> {
    FILL_PENDING.lock().expect("fill mutex poisoned").take()
}

/// 保存决策。与 UI 解耦：返回枚举让调用方（标题处理 / 气泡确认）各自行动。
pub(crate) fn decide(origin: &Origin, username: String, password: String) -> CaptureDecision {
    let Some(space_obj) = crate::spaces::current_space_object() else {
        return CaptureDecision::Ignored;
    };
    if space_obj.is_ephemeral() {
        tracing::info!("无痕空间：不保存密码");
        return CaptureDecision::Ignored;
    }
    let space = space_obj.id();
    let Some(v) = vault() else {
        return CaptureDecision::Ignored;
    };
    let mut guard = v.lock().expect("vault mutex poisoned");

    if matches!(guard.is_never_save(space, origin), Ok(true)) {
        tracing::info!("never_save：不提示保存");
        return CaptureDecision::Ignored;
    }

    // 已有同 origin + 同用户名 + 同密码：无需再存。
    if let Ok(exist) = guard.find(space, origin) {
        if let Some(meta) = exist.iter().find(|m| m.username == username) {
            if let Ok(secret) = guard.reveal(space, meta.id) {
                if secret.expose() == password {
                    return CaptureDecision::Saved;
                }
            }
        }
    }

    // e2e 剧本：跳过 UI 直接落库。
    if std::env::var("RB_PW_SAVE").ok().as_deref() == Some("1") {
        return save_locked(&mut guard, space, origin.clone(), username, password);
    }
    CaptureDecision::NeedsPrompt
}

/// 落库（vault 锁必须已持有）。供剧本模式与 M5.3 气泡确认按钮共用。
/// M5.2 阶段由 decide 的剧本模式间接触发；气泡接线后成为独立入口。
#[allow(dead_code)] // M5.3 接线后消失
pub(crate) fn save_confirmed(origin: Origin, username: String, password: String) -> bool {
    let Some(space_obj) = crate::spaces::current_space_object() else {
        return false;
    };
    if space_obj.is_ephemeral() {
        return false;
    }
    let space = space_obj.id();
    let Some(v) = vault() else { return false };
    let mut guard = v.lock().expect("vault mutex poisoned");
    matches!(
        save_locked(&mut guard, space, origin, username, password),
        CaptureDecision::Saved
    )
}

fn save_locked(
    guard: &mut FileVault,
    space: SpaceId,
    origin: Origin,
    username: String,
    password: String,
) -> CaptureDecision {
    match guard.save(NewCredential {
        space,
        origin,
        username: username.clone(),
        secret: Secret::new(password),
        note: None,
    }) {
        Ok(id) => {
            tracing::info!(
                "密码已保存（空间 {space}，凭据 {}，用户名长度 {}）",
                id.as_uuid(),
                username.chars().count()
            );
            CaptureDecision::Saved
        }
        Err(e) => {
            tracing::warn!("密码保存失败：{e}");
            CaptureDecision::Ignored
        }
    }
}

/// 取走待保存捕获（气泡确认按钮用）。M5.3 接线。
#[allow(dead_code)] // M5.3 接线后消失
pub(crate) fn take_pending() -> Option<(Origin, String, String)> {
    PENDING
        .lock()
        .expect("pending mutex poisoned")
        .take()
        .map(|p| (p.origin, p.username, p.password))
}

/// 当前空间下该 origin 的第一条凭据元信息（填充入口用；M5 不做候选选择）。
#[allow(dead_code)] // M5.3 气泡接线后成为正式入口，当前供剧本用
pub(crate) fn find_first(space: SpaceId, origin: &Origin) -> Option<core_vault::CredentialMeta> {
    let v = vault()?;
    let guard = v.lock().expect("vault mutex poisoned");
    guard.find(space, origin).ok()?.into_iter().next()
}

/// 构造填表 JS 并注入主框架。明文只在这一次 format 调用里存在。
///
/// 返回 false 表示框架不可用或未注入。M5.3 由「填充」按钮调用。
#[allow(dead_code)] // M5.3 气泡接线后消失
pub(crate) fn fill_into(frame: &cef::Frame, meta: &core_vault::CredentialMeta) -> bool {
    let space = crate::spaces::current_space().unwrap_or_else(SpaceId::new);
    let Some(v) = vault() else { return false };
    let guard = v.lock().expect("vault mutex poisoned");
    let Ok(secret) = guard.reveal(space, meta.id) else {
        tracing::warn!("填充失败：凭据不可读");
        return false;
    };
    let username = &meta.username;
    let password = secret.expose();

    // JSON 风格的字符串字面量在 JS 里同样合法（U+2028/2029 除外——凭据里
    // 出现行分隔符的概率可以忽略，且 value 赋值不会因此中断）。
    let user_js = js_string(username);
    let pass_js = js_string(password);
    let js = format!(
        "(() => {{ \
const p = document.querySelector('input[type=password]'); \
const u = document.querySelector('input[type=email], input[name*=user i], input[name*=email i], input[name*=login i], input[type=text]'); \
if (p) {{ p.value = {pass_js}; p.dispatchEvent(new Event('input', {{bubbles: true}})); p.dispatchEvent(new Event('change', {{bubbles: true}})); }} \
if (u) {{ u.value = {user_js}; u.dispatchEvent(new Event('input', {{bubbles: true}})); u.dispatchEvent(new Event('change', {{bubbles: true}})); }} \
}})()"
    );
    let code = CefString::from(js.as_str());
    let url =
        CefString::from(format!("rb-internal://password-fill/{}", meta.id.as_uuid()).as_str());
    frame.execute_java_script(Some(&code), Some(&url), 0);
    true
}

/// 把任意字符串转成 JS 字符串字面量（比 JSON 序列化更保守地处理引号）。
/// 供填充注入与捕获剧本共用。
pub(crate) fn js_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '<' => out.push_str("\\u003c"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// base64url（无 padding）解码为 UTF-8 字符串；失败返回空串。
fn b64url_decode(s: &str) -> String {
    let padded = match s.len() % 4 {
        2 => format!("{s}=="),
        3 => format!("{s}="),
        _ => s.to_string(),
    }
    .replace('-', "+")
    .replace('_', "/");
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(padded.as_bytes())
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_string_转义() {
        assert_eq!(js_string("a\"b"), "\"a\\\"b\"");
        assert_eq!(js_string("plain"), "\"plain\"");
        assert_eq!(js_string("x<y"), "\"x\\u003cy\"");
    }

    #[test]
    fn b64url_往返() {
        for s in ["alice@example.com", "p@ss w0rd", "中文密码", ""] {
            let encoded = {
                let bytes = s.as_bytes();
                use base64::Engine;
                base64::engine::general_purpose::STANDARD
                    .encode(bytes)
                    .replace('+', "-")
                    .replace('/', "_")
                    .trim_end_matches('=')
                    .to_string()
            };
            assert_eq!(b64url_decode(&encoded), s);
        }
    }

    #[test]
    fn on_captured_拒绝坏载荷() {
        // URL 合法但载荷格式错：返回 true（吞掉标题）但不 panic。
        assert!(on_captured("garbage", "https://example.com"));
        assert!(on_captured("u=xxx;notp=yyy", "https://example.com"));
        // 内部页 / 带路径 URL 的处理都走 origin_of 归一化。
        assert!(on_captured("u=x;p=y", "chrome://version"));
    }

    #[test]
    fn origin_of_剥路径与拒绝内部页() {
        assert_eq!(
            origin_of("http://127.0.0.1:8767/fixtures/login-form.html")
                .unwrap()
                .as_str(),
            "http://127.0.0.1:8767"
        );
        assert_eq!(
            origin_of("https://accounts.example.com/login?next=/x")
                .unwrap()
                .as_str(),
            "https://accounts.example.com"
        );
        assert!(origin_of("chrome://version").is_none());
        assert!(origin_of("about:blank").is_none());
        assert!(origin_of("").is_none());
    }
}
