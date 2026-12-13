//! 预置 macOS 文件选择框（`NSOpenPanel`）的"记忆位置"。
//!
//! # 为什么需要这个
//!
//! `NSOpenPanel` 会把上次使用的目录记在**当前 app 的偏好域**里：
//! 键名 `NSOSPLastRootDirectory`，值是一段 **CFURL 书签数据**（`CFURLCreateBookmarkData`
//! 生成的 `book` 格式）。面板显示时读它，决定自己开在哪里、选中什么。
//!
//! 这对**自动化**是个麻烦：面板会开在"用户上次用它的地方"，
//! 同一段脚本在不同机器/不同历史下行为不同。验收脚本需要它**确定地**
//! 开在指定目录。
//!
//! 顺带记下一个坑：**别想用 `-[NSOpenPanel setURL:]` 预选文件**——
//! 显示前设了也没用（实测设完立刻读回来是 `null`，面板显示时还会用自己的
//! 记忆状态覆盖）。而为了对抗它去设 `setAutosaveName:`，会**改变面板记忆状态的
//! 归属**，反倒破坏了系统原生的"记住上次目录"行为。
//!
//! # 用法
//!
//! ```text
//! cargo xtask panel-remember <目录> [偏好域]
//! ```
//!
//! 偏好域默认 `dev.rustbrowser.RustBrowser`（与 `xtask bundle` 生成的 Info.plist 一致）。
//!
//! 例子：让下一次打开的文件选择框开在 `/tmp/sel`：
//!
//! ```text
//! cargo xtask panel-remember /tmp/sel
//! ```

use std::ffi::c_void;
use std::os::raw::c_char;
use std::path::Path;
use std::process::ExitCode;

/// CoreFoundation 里的"对象指针"（`CFTypeRef` 一律当不透明指针用）。
type Id = *mut c_void;

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFStringCreateWithCString(alloc: Id, c_str: *const c_char, encoding: u32) -> Id;
    fn CFURLCreateWithFileSystemPath(
        alloc: Id,
        file_path: Id,
        path_style: i64,
        is_directory: u8,
    ) -> Id;
    fn CFURLCreateBookmarkData(
        alloc: Id,
        url: Id,
        options: u32,
        resource_properties_to_copy: Id,
        relative_to_url: Id,
        error: *mut Id,
    ) -> Id;
    fn CFPreferencesSetAppValue(key: Id, value: Id, app_id: Id) -> u8;
    fn CFPreferencesAppSynchronize(app_id: Id) -> u8;
    fn CFRelease(cf: Id);
}

/// `CFStringEncodingUTF8`。
const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
/// `kCFURLPOSIXPathStyle`。
const CF_URL_POSIX_PATH_STYLE: i64 = 0;
/// 本产品的偏好域（= bundle id，M6.2 起正式域；与 bundle.rs::BUNDLE_ID 同步）。
const DEFAULT_DOMAIN: &str = "dev.rustbrowser.RustBrowser";

pub fn run(args: &[String]) -> ExitCode {
    let Some(dir) = args.get(1).map(String::as_str) else {
        eprintln!("用法：cargo xtask panel-remember <目录> [偏好域]");
        return ExitCode::FAILURE;
    };
    let domain = args.get(2).map(String::as_str).unwrap_or(DEFAULT_DOMAIN);
    match remember(Path::new(dir), domain) {
        Ok(()) => {
            println!("面板记忆位置已设为 {dir}（偏好域 {domain}）");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("设置失败：{e}");
            ExitCode::FAILURE
        }
    }
}

/// 把 `dir` 写进 `domain` 偏好域的 `NSOSPLastRootDirectory`。
fn remember(dir: &Path, domain: &str) -> Result<(), String> {
    if !dir.is_dir() {
        return Err(format!("{} 不是目录", dir.display()));
    }
    let dir_c = std::ffi::CString::new(dir.to_string_lossy().as_bytes())
        .map_err(|_| "目录路径里有 NUL 字节".to_string())?;
    let domain_c =
        std::ffi::CString::new(domain.as_bytes()).map_err(|_| "偏好域里有 NUL 字节".to_string())?;

    unsafe {
        let cf_str = CFStringCreateWithCString(
            std::ptr::null_mut(),
            dir_c.as_ptr(),
            CF_STRING_ENCODING_UTF8,
        );
        if cf_str.is_null() {
            return Err("CFStringCreateWithCString 失败".into());
        }
        let url = CFURLCreateWithFileSystemPath(
            std::ptr::null_mut(),
            cf_str,
            CF_URL_POSIX_PATH_STYLE,
            1, // 是目录
        );
        CFRelease(cf_str);
        if url.is_null() {
            return Err("CFURLCreateWithFileSystemPath 失败".into());
        }

        let mut err: Id = std::ptr::null_mut();
        let data = CFURLCreateBookmarkData(
            std::ptr::null_mut(),
            url,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut err,
        );
        CFRelease(url);
        if data.is_null() {
            return Err("CFURLCreateBookmarkData 失败".into());
        }

        let key = CFStringCreateWithCString(
            std::ptr::null_mut(),
            c"NSOSPLastRootDirectory".as_ptr(),
            CF_STRING_ENCODING_UTF8,
        );
        let domain_id = CFStringCreateWithCString(
            std::ptr::null_mut(),
            domain_c.as_ptr(),
            CF_STRING_ENCODING_UTF8,
        );
        let ok = CFPreferencesSetAppValue(key, data, domain_id);
        CFPreferencesAppSynchronize(domain_id);
        CFRelease(key);
        CFRelease(domain_id);
        CFRelease(data);

        if ok == 0 {
            return Err("CFPreferencesSetAppValue 失败".into());
        }
    }
    Ok(())
}
