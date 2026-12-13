//! 最小 AppKit 胶水：只做 CEF 没暴露、但标签切换必须的那几个 NSView 操作。
//!
//! # 为什么需要这一层
//!
//! ADR-006 的落地形态是「一个顶层窗口 + 多个子浏览器」。CEF 用
//! `cef_window_info_t::SetAsChild` 可以把浏览器挂成父视图的子视图，
//! 但之后**没有任何 C API 能再次调整这个子视图的可见性或 frame**：
//! `CefBrowserHost::WasHidden` 只通知渲染层（省 CPU），不会把原生视图藏起来。
//! 于是"切换标签"必须直接操作 NSView——这就是本文存在的全部理由。
//!
//! # 为什么手写 `objc_msgSend` 而不引 objc2
//!
//! 只需要 7 个 selector（`setHidden:` / `isHidden` / `isFlipped` / `frame` /
//! `superview` / `subviews` / `hitTest:`）。为这点需求引入 `objc2` + `objc2-app-kit`
//! （数百 KB、几十个 feature）不划算，而且这一层刻意保持"一眼能看完全部 unsafe"——
//! 它处理的是窗口生命周期，出错就是闪退，不该藏在依赖里。
//!
//! 约束：所有函数都必须在 **CEF UI 线程（主线程）** 调用。AppKit 不是线程安全的。

#![cfg(target_os = "macos")]

use std::ffi::{c_char, c_void};

/// Objective-C 对象指针（`id`）。
pub type Id = *mut c_void;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CGPoint {
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CGSize {
    pub width: f64,
    pub height: f64,
}

/// `NSRect` / `CGRect`。
///
/// 四个 `f64` 构成同质浮点聚合（HFA），按 aarch64 ABI 走 v0–v3 寄存器传递/返回，
/// 与 Objective-C 的 `-frame` 完全一致，不需要结构体返回指针。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Rect {
    pub origin: CGPoint,
    pub size: CGSize,
}

extern "C" {
    fn objc_msgSend();
    fn sel_registerName(name: *const c_char) -> Id;
    fn object_getClassName(obj: Id) -> *const c_char;
    fn objc_getClass(name: *const c_char) -> Id;
    fn class_addMethod(cls: Id, name: Id, imp: *const c_void, types: *const c_char) -> u8;
    fn objc_getProtocol(name: *const c_char) -> Id;
    fn class_addProtocol(cls: Id, protocol: Id) -> u8;
    fn class_getInstanceMethod(cls: Id, name: Id) -> *mut c_void;
    fn method_getImplementation(method: *mut c_void) -> *mut c_void;
    fn method_setImplementation(method: *mut c_void, imp: *const c_void) -> *mut c_void;
    fn class_respondsToSelector(cls: Id, sel: Id) -> u8;
    fn object_getClass(obj: Id) -> Id;
}

// --- CoreFoundation：只为了把 C 路径转成 CFURL ----------------------------
//
// 为什么不用 NSString：现代 macOS SDK 上 `+[NSString stringWithUTF8String:]`
// 已被移除，发过去会抛 `unrecognized selector` 直接崩（M2.1 实机踩过）。
// CoreFoundation 这一套全是 C 函数，签名稳定，不会被 SDK 删掉。

extern "C" {
    fn CFStringCreateWithCString(alloc: Id, c_str: *const c_char, encoding: u32) -> Id;
    fn CFURLCreateWithFileSystemPath(
        alloc: Id,
        file_path: Id,
        path_style: i64,
        is_directory: u8,
    ) -> Id;
    fn CFRelease(cf: *const c_void);

    // --- 取值用的 CF 函数（M2.1.1）---
    //
    // NSArray / NSURL 与 CFArray / CFURL 是 **toll-free bridged**：
    // 同一个指针两边都能用。走 CF 函数取值的意义是——
    // **CF 函数不查 selector**，所以绝不会抛 ObjC 异常。
    // （M2.1 实机踩过：`objectAtIndex:` 发给一个状态不一致的面板内部数组，
    //  抛 `unrecognized selector` → 未捕获异常 → SIGTRAP 闪退。）
    fn CFGetTypeID(cf: Id) -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(arr: Id) -> isize;
    fn CFArrayGetValueAtIndex(arr: Id, idx: isize) -> Id;
    fn CFURLGetTypeID() -> usize;
    fn CFURLCopyFileSystemPath(url: Id, path_style: i64) -> Id;
    fn CFStringGetCStringPtr(the_str: Id, encoding: u32) -> *const c_char;
    fn CFStringGetCString(the_str: Id, buffer: *mut c_char, buf_size: isize, encoding: u32) -> u8;
}

/// `CFStringEncodingUTF8`。
const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
/// `kCFURLPOSIXPathStyle`（POSIX 风格路径，即 `/a/b`）。
const CF_URL_POSIX_PATH_STYLE: i64 = 0;
/// `NSModalResponseOK`（用户在模态面板上点了"确定"）。
const NS_MODAL_RESPONSE_OK: i64 = 1;

/// 取 selector。名字都是编译期常量。
fn sel(name: &'static [u8]) -> Id {
    debug_assert!(name.ends_with(b"\0"), "selector 必须以 NUL 结尾");
    unsafe { sel_registerName(name.as_ptr().cast()) }
}

/// 对象是否响应该 selector（调用前先问一句）。
///
/// # 为什么需要
///
/// Objective-C 里给一个**没有**该方法的实例发消息，抛出
/// `NSInvalidArgumentException: unrecognized selector` —— 这是**未捕获的
/// Objective-C 异常**，Rust 侧完全拦不住，进程直接 `SIGTRAP` 崩掉。
///
/// M2.1 实机验收就踩过这个：`NSOpenPanel` 没有 `setTitle:`（那是 `NSWindow`
/// 的方法），一调就崩。既然我们手写 `objc_msgSend` 而不是用 objc2，
/// 就必须自己补上这层检查。
fn responds(obj: Id, name: &'static [u8]) -> bool {
    if obj.is_null() {
        return false;
    }
    unsafe {
        let cls = object_getClass(obj);
        if cls.is_null() {
            return false;
        }
        class_respondsToSelector(cls, sel(name)) != 0
    }
}

/// 把 `objc_msgSend` 当指定签名调用。
///
/// 这是 Objective-C 运行时的标准做法：`objc_msgSend` 是可变参数函数，
/// 必须按目标 selector 的真实签名强转后再调，否则参数会错位。
macro_rules! send {
    ($sig:ty, $obj:expr, $name:expr $(, $arg:expr)*) => {{
        let f: $sig = unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { f($obj, sel($name) $(, $arg)*) }
    }};
}

// --- CEF 宿主协议：`CrAppControlProtocol` --------------------------------------------
//
// **这是 CEF 文档化的宿主集成要求，不补就会崩。**
//
// CEF 158 的公开头文件 `include/cef_application_mac.h` 声明了：
//
// ```objc
// @protocol CrAppControlProtocol
// - (void)setHandlingSendEvent:(BOOL)handlingSendEvent;
// @end               // 并继承 - (BOOL)isHandlingSendEvent
// ```
//
// Chromium 的 `base/mac/scoped_sending_event.h` 用它做嵌套事件循环的守卫：
// 发事件前先问宿主"现在是不是正在处理事件"，是的话就把脚本触发的
// 标签关闭**推迟到最外层事件循环**再执行（否则会在嵌套循环里释放对象）。
//
// **不实现的后果**（本项目真踩过）：`[NSApp isHandlingSendEvent]` 发到一个
// 没有该方法的 `NSApplication` 上 → `doesNotRecognizeSelector:` → 抛 ObjC 异常
// → `EXC_BREAKPOINT`/SIGTRAP → 整个浏览器闪退。崩在 CEF/Chromium 内部，
// 栈里一行我们的 Rust 代码都没有。
//
// **复现条件比想象的低**：不是"点了下拉框才崩"这种边角路径，而是
// **加载任意外站**就会崩——实测 `https://www.baidu.com/` 页面加载到一半即崩。
// cefpython / wxWidgets / Electron 都踩过同一个坑，修复方式也一样：
// 给宿主 App 的 `NSApplication` 补上这两个方法。
//
// 实现上直接给 `NSApplication` 类**动态加方法**（等价于写一个 category），
// 而不是新建子类 + 改 Info.plist 的 `NSPrincipalClass`：后者要求"必须在
// `+[NSApplication sharedApplication]` 被调用之前"就配好，容易漏；
// 前者无论如何都生效。协议一致性也一并补上，Chromium 会检查
// `[app conformsToProtocol:@protocol(CrAppControlProtocol)]`。

/// "当前是否正在处理事件"。语义与 Chromium 的 `BrowserCrApplication` 一致：
/// 由 CEF 在发事件期间置位、退出时恢复原值。
static HANDLING_SEND_EVENT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 原始 `-[NSApplication sendEvent:]` 的实现，装补丁时记下来。
static ORIGINAL_SEND_EVENT: std::sync::atomic::AtomicPtr<c_void> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// 是否已经接管过 `sendEvent:`（只用于打一条日志证明接管成功）。
static SEND_EVENT_TAKEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn rb_is_handling_send_event(_this: *mut c_void, _cmd: *mut c_void) -> u8 {
    if HANDLING_SEND_EVENT.load(std::sync::atomic::Ordering::Relaxed) {
        1
    } else {
        0
    }
}

extern "C" fn rb_set_handling_send_event(_this: *mut c_void, _cmd: *mut c_void, value: u8) {
    HANDLING_SEND_EVENT.store(value != 0, std::sync::atomic::Ordering::Relaxed);
}

/// 接管 `-[NSApplication sendEvent:]`：进入时置位、出来时恢复原值。
///
/// CEF 头文件的要求是"**`-[NSApplication sendEvent:]` 当前在栈上时返回 true**"，
/// 所以光跟着 CEF 的 `setHandlingSendEvent:` 走是不够的——那只能覆盖
/// "CEF 正在发事件"这一小段。这里把整个 AppKit 事件派发都算进去，
/// 与 Chromium 自己的 `BrowserCrApplication` 行为一致。
///
/// 存/恢复而不是直接置 false：CEF 的 `CefScopedSendingEvent` 也会
/// 读写同一个标志（它保存旧值、退出时还原），两边必须能叠加。
extern "C" fn rb_send_event(this: Id, _cmd: Id, event: Id) {
    use std::sync::atomic::Ordering;
    if !SEND_EVENT_TAKEN.swap(true, Ordering::AcqRel) {
        tracing::info!("sendEvent: 已接管（isHandlingSendEvent 按 sendEvent: 在栈上追踪）");
    }
    let prev = HANDLING_SEND_EVENT.swap(true, Ordering::AcqRel);
    let orig = ORIGINAL_SEND_EVENT.load(Ordering::Acquire);
    if !orig.is_null() {
        let f: extern "C" fn(Id, Id, Id) = unsafe { std::mem::transmute(orig) };
        f(this, _cmd, event);
    }
    HANDLING_SEND_EVENT.store(prev, Ordering::Release);
}

/// `BOOL` 的类型编码：arm64 上是 `bool`（`B`），x86_64 上是 `signed char`（`c`）。
#[cfg(target_arch = "aarch64")]
const BOOL_ENC: &str = "B";
#[cfg(not(target_arch = "aarch64"))]
const BOOL_ENC: &str = "c";

/// 把 Rust 字符串转成 C 字符串（泄漏一份，进程生命周期内只用一两次）。
///
/// 编码串都是常量、不含 NUL；万一失败就返回空指针——`class_addMethod`
/// 允许 `types` 为 NULL，只是拿不到方法签名元信息，不影响功能。
fn cstr(s: &str) -> *const c_char {
    match std::ffi::CString::new(s) {
        Ok(c) => c.into_raw(),
        Err(_) => std::ptr::null(),
    }
}

/// 给 `NSApplication` 补上 CEF 要求的 `CrAppControlProtocol`。
///
/// **必须在 CEF framework 装载之后调用**：协议对象（`CrAppControlProtocol` /
/// `CrAppProtocol`）定义在 framework 的 ObjC 元数据里，framework 没加载时
/// `objc_getProtocol` 找不到它，只能补方法、补不了协议一致性。
///
/// 返回值：是否成功补上方法（false 表示连 `NSApplication` 都没拿到）。
pub fn install_cef_app_control_protocol() -> bool {
    let cls = unsafe { objc_getClass(c"NSApplication".as_ptr()) };
    if cls.is_null() {
        tracing::error!("CrAppControlProtocol 补丁失败：拿不到 NSApplication 类");
        return false;
    }

    unsafe {
        // - (BOOL)isHandlingSendEvent
        class_addMethod(
            cls,
            sel(b"isHandlingSendEvent\0"),
            rb_is_handling_send_event as *const c_void,
            cstr(&format!("{BOOL_ENC}@:")),
        );
        // - (void)setHandlingSendEvent:(BOOL)
        class_addMethod(
            cls,
            sel(b"setHandlingSendEvent:\0"),
            rb_set_handling_send_event as *const c_void,
            cstr(&format!("v@:{BOOL_ENC}")),
        );

        // 协议一致性：Chromium 会问 `[app conformsToProtocol:@protocol(...)]`。
        let mut conformed = Vec::new();
        for name in [
            c"CrAppControlProtocol".as_ptr(),
            c"CrAppProtocol".as_ptr(),
            // CEF 头文件里的 `CefAppProtocol`（空协议，继承 CrAppControlProtocol）：
            // "All CEF client applications must subclass NSApplication and implement this protocol."
            // 它是空协议、CEF 二进制没在运行时注册 → `objc_getProtocol` 返回空、自动跳过。
            c"CefAppProtocol".as_ptr(),
        ] {
            let p = objc_getProtocol(name);
            if p.is_null() {
                continue;
            }
            class_addProtocol(cls, p);
            conformed.push(
                std::ffi::CStr::from_ptr(name)
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        // 接管 `-[NSApplication sendEvent:]`，让 isHandlingSendEvent 的语义
        // 符合 CEF 头文件的要求（"sendEvent: 在栈上时返回 true"）。
        let m = class_getInstanceMethod(cls, sel(b"sendEvent:\0"));
        if m.is_null() {
            tracing::warn!(
                "CrAppControlProtocol 补丁：找不到 -[NSApplication sendEvent:]，标志只能跟随 CEF"
            );
        } else {
            let orig = method_getImplementation(m);
            ORIGINAL_SEND_EVENT.store(orig, std::sync::atomic::Ordering::Release);
            method_setImplementation(m, rb_send_event as *const c_void);
        }
        tracing::info!("CrAppControlProtocol 补丁已装：方法 ✓，协议一致性={conformed:?}");
    }
    true
}
/// 隐藏/显示一个视图。
///
/// `BOOL` 在 arm64 macOS 上是 1 字节，用 `u8` 传低位即可。
pub fn set_hidden(view: Id, hidden: bool) {
    if view.is_null() {
        return;
    }
    send!(
        unsafe extern "C" fn(Id, Id, u8),
        view,
        b"setHidden:\0",
        u8::from(hidden)
    );
}

/// 读回隐藏状态。空指针返回 `None`，用于把"视图还没建好"和"已隐藏"区分开。
pub fn is_hidden(view: Id) -> Option<bool> {
    if view.is_null() {
        return None;
    }
    let v: u8 = send!(unsafe extern "C" fn(Id, Id) -> u8, view, b"isHidden\0");
    Some(v != 0)
}

/// 视图坐标系是否上下翻转。
///
/// 关键：CEF 的 `SetAsChild` 用父视图坐标系给 bounds。AppKit 默认原点在**左下**，
/// 而 Chromium 习惯的原点在**左上**。不知道这一点就没法算标签栏下方的可用区域，
/// 所以把判定结果打进日志，别靠猜。
pub fn is_flipped(view: Id) -> Option<bool> {
    if view.is_null() {
        return None;
    }
    let v: u8 = send!(unsafe extern "C" fn(Id, Id) -> u8, view, b"isFlipped\0");
    Some(v != 0)
}

/// 读 frame（父视图坐标系）。
pub fn frame(view: Id) -> Option<Rect> {
    if view.is_null() {
        return None;
    }
    Some(send!(
        unsafe extern "C" fn(Id, Id) -> Rect,
        view,
        b"frame\0"
    ))
}

/// 设 frame（父视图坐标系）。窗口缩放时用。
pub fn set_frame(view: Id, r: Rect) {
    if view.is_null() {
        return;
    }
    send!(
        unsafe extern "C" fn(Id, Id, f64, f64, f64, f64),
        view,
        b"setFrame:\0",
        r.origin.x,
        r.origin.y,
        r.size.width,
        r.size.height
    );
}

/// 父视图。
pub fn superview(view: Id) -> Id {
    if view.is_null() {
        return std::ptr::null_mut();
    }
    send!(unsafe extern "C" fn(Id, Id) -> Id, view, b"superview\0")
}

/// 直接子视图列表（数组顺序 = z 序：**后者在上层**）。
fn subviews(view: Id) -> Vec<Id> {
    if view.is_null() {
        return Vec::new();
    }
    let arr: Id = send!(unsafe extern "C" fn(Id, Id) -> Id, view, b"subviews\0");
    if arr.is_null() {
        return Vec::new();
    }
    let n: u64 = send!(unsafe extern "C" fn(Id, Id) -> u64, arr, b"count\0");
    (0..n)
        .map(|i| {
            send!(
                unsafe extern "C" fn(Id, Id, u64) -> Id,
                arr,
                b"objectAtIndex:\0",
                i
            )
        })
        .collect()
}

/// 命中测试：给定**接收者父视图坐标系**中的点，返回会收到该点击的视图。
///
/// 注意这个坐标约定很容易搞错：`NSView.hitTest:` 的点属于 superview 坐标系，
/// 不是接收者自己的坐标系。
pub fn hit_test(view: Id, x: f64, y: f64) -> Id {
    if view.is_null() {
        return std::ptr::null_mut();
    }
    // NSPoint 是两个 f64 的同质聚合，按 v0/v1 传递。
    send!(
        unsafe extern "C" fn(Id, Id, f64, f64) -> Id,
        view,
        b"hitTest:\0",
        x,
        y
    )
}

/// 递归打印视图树（带相对父视图的 frame），用于定位"谁盖住了谁"。
pub fn dump_tree(view: Id, depth: usize) -> Vec<String> {
    let mut out = Vec::new();
    dump_into(view, depth, 0, &mut out);
    out
}

fn dump_into(view: Id, max_depth: usize, level: usize, out: &mut Vec<String>) {
    if view.is_null() || level > max_depth {
        return;
    }
    let indent = "  ".repeat(level);
    let f = frame(view).unwrap_or_default();
    let hidden = is_hidden(view).unwrap_or(false);
    out.push(format!(
        "{indent}{} frame=({:.0},{:.0},{:.0},{:.0}){}",
        class_name(view),
        f.origin.x,
        f.origin.y,
        f.size.width,
        f.size.height,
        if hidden { " [hidden]" } else { "" }
    ));
    for child in subviews(view) {
        dump_into(child, max_depth, level + 1, out);
    }
}

/// 本进程是否被授予「辅助功能」权限（合成事件的前提）。
///
/// 没有这个权限时 `CGEventPost` 会静默丢弃事件——点击探针会"注入成功但毫无反应"，
/// 所以必须先把权限状态打出来，否则会误判成"标签条点不到"。
pub fn is_process_trusted() -> bool {
    extern "C" {
        fn AXIsProcessTrusted() -> u8;
    }
    unsafe { AXIsProcessTrusted() != 0 }
}

/// 在全局屏幕坐标（原点 = 主屏左上）注入一次左键点击。
///
/// 用途：端到端验证"标签条真的能点"。`hitTest:` 在 Chromium 覆写的 NSView 上
/// 返回值不可靠（空白区域会报成父视图），只有真实事件才能证明点击被路由到了
/// Views 层。**前提**：`is_process_trusted()` 为真。
///
/// **必须走全局投递（`CGEventPost`），不能按 PID 投递**：顶栏上的 CEF Views
/// 按钮由 Chromium 合成器绘制、不是原生子视图，鼠标命中要靠窗口服务器的正常
/// 路由才会生效。实测：按 PID 投递时页面里的链接点得开，顶栏的 ☆ 却点了没反应。
/// 代价是事件投给**前台应用**——所以点之前要先 `activate_app()` 把本进程拉到前台。
pub fn click(x: f64, y: f64) -> bool {
    const KCG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
    const KCG_EVENT_LEFT_MOUSE_UP: u32 = 2;
    const KCG_MOUSE_BUTTON_LEFT: u32 = 0;
    const KCG_HID_EVENT_TAP: u32 = 0;

    extern "C" {
        fn CGEventCreateMouseEvent(
            source: *const c_void,
            event_type: u32,
            x: f64,
            y: f64,
            button: u32,
        ) -> *mut c_void;
        fn CGEventPost(tap: u32, event: *mut c_void);
    }

    unsafe {
        for event_type in [KCG_EVENT_LEFT_MOUSE_DOWN, KCG_EVENT_LEFT_MOUSE_UP] {
            let ev =
                CGEventCreateMouseEvent(std::ptr::null(), event_type, x, y, KCG_MOUSE_BUTTON_LEFT);
            if ev.is_null() {
                return false;
            }
            CGEventPost(KCG_HID_EVENT_TAP, ev);
            CFRelease(ev.cast());
        }
    }
    true
}

/// 关掉自动缩放（`NSViewNotSizable = 0`）。
///
/// 必须关：CEF 会给子浏览器视图设上 `NSViewWidthSizable|NSViewHeightSizable`，
/// 窗口缩放时它自己按增量调整一次，我们的 `setFrame` 再调整一次 ⇒ **减两遍**。
/// 实测：窗口从 1280 缩到 1040（−240），页面宽度变成 800（=1040−240）。
pub fn set_autoresizing_none(view: Id) {
    if view.is_null() {
        return;
    }
    send!(
        unsafe extern "C" fn(Id, Id, u64),
        view,
        b"setAutoresizingMask:\0",
        0u64
    );
}
/// 取窗口所属的 NSWindow。
pub fn ns_window_of(view: Id) -> Id {
    if view.is_null() {
        return std::ptr::null_mut();
    }
    send!(unsafe extern "C" fn(Id, Id) -> Id, view, b"window\0")
}

/// 读 NSWindow 的 frame（**AppKit 屏幕坐标，原点在左下**）。
///
/// 与 `cef::View::bounds_in_screen`（原点在主屏**左上**）是两套坐标。
/// M1.3 的缩放探针曾把后者的值直接喂给 `setFrame:`，结果窗口整体上移，
/// 随后按旧矩形换算的点击全部落到窗口外——看起来像"标签条点不到"。
/// 需要改窗口几何时一律先读这里，再在原值上做增量。
pub fn window_frame(win: Id) -> Option<Rect> {
    if win.is_null() {
        return None;
    }
    Some(send!(unsafe extern "C" fn(Id, Id) -> Rect, win, b"frame\0"))
}

/// 改窗口尺寸（`setFrame:display:`），用于验证缩放重排。
pub fn set_window_frame(win: Id, r: Rect) {
    if win.is_null() {
        return;
    }
    send!(
        unsafe extern "C" fn(Id, Id, Rect, u8),
        win,
        b"setFrame:display:\0",
        r,
        1u8
    );
}

// --- 无边框窗口（自绘红黄绿）---------------------------------------------
//
// CEF 的顶层窗口默认带系统标题栏。要在**第一行左端**放自己的红黄绿，就必须
// 去掉 `NSWindowStyleMaskTitled`，否则会同时出现系统三键和自绘三键。
//
// 去掉 titled 之后系统不再提供：拖动、最小化、缩放、关闭。四件事都得自己补，
// 所以下面每个函数都对应一个真实的窗口行为，不是"顺手封装"。

/// 读窗口样式掩码（`[win styleMask]`）。
pub fn style_mask(win: Id) -> Option<u64> {
    if win.is_null() {
        return None;
    }
    Some(send!(
        unsafe extern "C" fn(Id, Id) -> u64,
        win,
        b"styleMask\0"
    ))
}

/// 写窗口样式掩码（`[win setStyleMask:]`）。
pub fn set_style_mask(win: Id, mask: u64) {
    if win.is_null() {
        return;
    }
    send!(
        unsafe extern "C" fn(Id, Id, u64),
        win,
        b"setStyleMask:\0",
        mask
    );
}

/// 背景可拖动（`[win setMovableByWindowBackground:YES]`）。
///
/// 没有标题栏之后，这是"按住第一行空白处能把窗口拖走"的唯一低风险实现：
/// 不需要拿到 `NSEvent` 去调 `performWindowDragWithEvent:`，也不会和 Views
/// 的事件派发抢指针。
pub fn set_movable_by_background(win: Id, on: bool) {
    if win.is_null() {
        return;
    }
    send!(
        unsafe extern "C" fn(Id, Id, u8),
        win,
        b"setMovableByWindowBackground:\0",
        u8::from(on)
    );
}

/// 最小化（`[win miniaturize:]`）。
pub fn miniaturize(win: Id) {
    if win.is_null() {
        return;
    }
    send!(unsafe extern "C" fn(Id, Id), win, b"miniaturize:\0");
}

/// 缩放/还原（`[win zoom:]`）。黄绿键里的"放大缩小"就是这个。
pub fn zoom(win: Id) {
    if win.is_null() {
        return;
    }
    send!(unsafe extern "C" fn(Id, Id), win, b"zoom:\0");
}

/// 关闭（`[win performClose:]`）。走这条而不是 `close`：会经过"可否关闭"的判定，
/// 与点系统红点行为一致。
/// NSWindow 层的关闭（`[win performClose:]`）。
///
/// **当前没有调用点**：实测这条 AppKit 路径走完（关闭动画 + `windowWillClose:`）
/// 之后**消息循环没有退出**，进程会一直挂着。所以关窗改走 CEF 的
/// `CefWindow::Close()`（见 `cef_shell::cef_window_close`）。
///
/// 保留这个函数是因为它仍是"程序化关闭 NSWindow"的标准手段，
/// 后面做"关窗前确认气泡"时需要它来暂停关闭流程。
#[allow(dead_code)]
pub fn perform_close(win: Id) {
    if win.is_null() {
        return;
    }
    send!(unsafe extern "C" fn(Id, Id), win, b"performClose:\0");
}

/// 是否已最小化——验证"黄键真的生效"要读它，而不是看日志。
pub fn is_miniaturized(win: Id) -> Option<bool> {
    if win.is_null() {
        return None;
    }
    let v: u8 = send!(unsafe extern "C" fn(Id, Id) -> u8, win, b"isMiniaturized\0");
    Some(v != 0)
}

/// 是否处于缩放态。
pub fn is_zoomed(win: Id) -> Option<bool> {
    if win.is_null() {
        return None;
    }
    let v: u8 = send!(unsafe extern "C" fn(Id, Id) -> u8, win, b"isZoomed\0");
    Some(v != 0)
}

// --- 全高内容区（保留窗口可成为 key 的能力）-------------------------------
//
// 第一版试的是直接去掉 `Titled`。结果窗口能显示、但**点不动任何按钮**：
// 无边框窗口的 `canBecomeKeyWindow` 默认是 NO，窗口永远拿不到 key 状态，
// AppKit 于是把每次点击都当成"首次点击"（只激活窗口、不投递给视图），
// 日志里连一个回调都没有——看起来像"按钮坏了"，其实是窗口不是 key。
//
// 正解：保留 `Titled`（保住 key 能力），另加
// `FullSizeContentView` 让内容区铺满整窗，再把标题栏设透明、标题隐藏、
// 系统三键藏起来——视觉效果与无边框一致，但窗口仍是正常窗口。

/// `NSWindowStyleMaskFullSizeContentView`。
const STYLE_FULL_SIZE_CONTENT: u64 = 1 << 15;
/// `NSWindowStyleMaskResizable`。少了它 `zoom:` 不会改尺寸（绿键看上去没反应）。
const STYLE_RESIZABLE: u64 = 1 << 3;

/// 让内容区铺满整窗（含标题栏区域），并隐藏标题栏的视觉痕迹。
///
/// 返回 `(旧 mask, 新 mask)`。系统红黄绿不会自动消失，用
/// [`hide_standard_buttons`] 一起处理。
pub fn set_full_size_content(win: Id) -> Option<(u64, u64)> {
    let old = style_mask(win)?;
    let new = old | STYLE_FULL_SIZE_CONTENT | STYLE_RESIZABLE;
    set_titlebar_transparent(win, true);
    set_title_visibility(win, 1); // NSWindowTitleHidden
    set_style_mask(win, new);
    Some((old, new))
}

/// 标题栏透明（`[win setTitlebarAppearsTransparent:YES]`）。
pub fn set_titlebar_transparent(win: Id, on: bool) {
    if win.is_null() {
        return;
    }
    send!(
        unsafe extern "C" fn(Id, Id, u8),
        win,
        b"setTitlebarAppearsTransparent:\0",
        u8::from(on)
    );
}

/// 标题可见性：0 = 可见，1 = 隐藏。
pub fn set_title_visibility(win: Id, v: u64) {
    if win.is_null() {
        return;
    }
    send!(
        unsafe extern "C" fn(Id, Id, u64),
        win,
        b"setTitleVisibility:\0",
        v
    );
}

/// 取系统窗口按钮：0 = 关闭，1 = 最小化，2 = 缩放。
pub fn standard_window_button(win: Id, kind: u64) -> Id {
    if win.is_null() {
        return std::ptr::null_mut();
    }
    send!(
        unsafe extern "C" fn(Id, Id, u64) -> Id,
        win,
        b"standardWindowButton:\0",
        kind
    )
}

/// 藏掉系统红黄绿（我们自己在第一行画）。
pub fn hide_standard_buttons(win: Id) {
    for kind in 0..3u64 {
        let b = standard_window_button(win, kind);
        set_hidden(b, true);
    }
}

/// 把整个 App 提到前台（`[NSApp activateIgnoringOtherApps:YES]`）。
///
/// 为什么 `Window::activate()` 不够：它只让窗口成为 key window，**不改变 App 的
/// 激活状态**。从终端/脚本直接跑二进制时进程从未被 LaunchServices 激活，窗口会
/// 老实创建在屏幕 (0,33) 上，却被当前前台应用（浏览器/编辑器）压在底下——
/// 日志一切正常，人却看不到窗口，很容易误判成"启动失败"。
///
/// 双击 `.app` 由 Finder 启动时系统会自动激活，这条路无害；命令行启动则靠这里补齐。
pub fn activate_app() {
    let cls = unsafe { objc_getClass(c"NSApplication".as_ptr()) };
    if cls.is_null() {
        return;
    }
    let app = send!(
        unsafe extern "C" fn(Id, Id) -> Id,
        cls,
        b"sharedApplication\0"
    );
    if app.is_null() {
        return;
    }
    send!(
        unsafe extern "C" fn(Id, Id, u8),
        app,
        b"activateIgnoringOtherApps:\0",
        1u8
    );
}

/// 类名，仅用于诊断日志。
pub fn class_name(view: Id) -> String {
    if view.is_null() {
        return "(null)".into();
    }
    let p = unsafe { object_getClassName(view) };
    if p.is_null() {
        return "(?)".into();
    }
    unsafe { std::ffi::CStr::from_ptr(p) }
        .to_string_lossy()
        .into_owned()
}

/// 注入一次回车键（按下 + 抬起）。
///
/// 用途：地址栏的 Enter 提交只能靠真实键盘事件验证——`TextfieldDelegate`
/// 的 `on_key_event` 是 AppKit 事件链的一环，直接调函数证明不了"用户按回车有效"。
/// keyCode 36 是 macOS 的 Return；`CGEventCreateKeyboardEvent` 不需要辅助功能
/// 权限也能投递给**当前 key window**，所以点过地址栏（拿到焦点）之后必须调这个。
pub fn press_return() -> bool {
    press_keycode(36)
}

/// 注入一次 Esc 键（按下 + 抬起）。
///
/// 用途：关掉 macOS 的**钥匙串授权对话框**。
/// 那个对话框是 CEF 索取 "Chromium Safe Storage" 密钥时弹的（系统级，
/// 不属于我们的进程），它会挡住整个界面；Esc 等于点"拒绝"——**不授予任何权限**。
pub fn press_escape() -> bool {
    press_keycode(53)
}

/// 注入一个按键（按下 + 抬起），按 macOS 虚拟键码。
fn press_keycode(keycode: u16) -> bool {
    const KCG_HID_EVENT_TAP: u32 = 0;

    extern "C" {
        fn CGEventCreateKeyboardEvent(
            source: *const c_void,
            virtual_key: u16,
            key_down: bool,
        ) -> *mut c_void;
        fn CGEventPost(tap: u32, event: *mut c_void);
    }

    unsafe {
        for key_down in [true, false] {
            let ev = CGEventCreateKeyboardEvent(std::ptr::null(), keycode, key_down);
            if ev.is_null() {
                return false;
            }
            CGEventPost(KCG_HID_EVENT_TAP, ev);
            CFRelease(ev.cast());
        }
    }
    true
}

/// 屏幕上是否有 macOS **钥匙串授权对话框**（SecurityAgent 的窗口）。
///
/// 用途：CEF 启动时索取 "Chromium Safe Storage" 密钥会弹这个系统对话框，
/// 它属于**另一个进程**，会盖在我们的文件选择框上面。
/// 自动化脚本靠它判断"现在该不该按 Esc"——只针对这个对话框按 Esc，
/// 不会误伤我们自己的面板。
pub fn keychain_prompt_visible() -> bool {
    const KCG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1;
    const KCG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 16;

    extern "C" {
        fn CGWindowListCopyWindowInfo(options: u32, relative_to_window: u32) -> Id;
        fn CFDictionaryGetValue(dict: Id, key: Id) -> Id;
    }

    unsafe {
        let list = CGWindowListCopyWindowInfo(
            KCG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | KCG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
            0,
        );
        if list.is_null() {
            return false;
        }
        let owner_key = CFStringCreateWithCString(
            std::ptr::null_mut(),
            c"kCGWindowOwnerName".as_ptr(),
            CF_STRING_ENCODING_UTF8,
        );
        let mut found = false;
        let n = CFArrayGetCount(list);
        for i in 0..n {
            let d = CFArrayGetValueAtIndex(list, i);
            if d.is_null() {
                continue;
            }
            let owner = CFDictionaryGetValue(d, owner_key);
            if owner.is_null() {
                continue;
            }
            let p = CFStringGetCStringPtr(owner, CF_STRING_ENCODING_UTF8);
            if p.is_null() {
                continue;
            }
            let s = std::ffi::CStr::from_ptr(p).to_string_lossy();
            if s.contains("SecurityAgent") {
                found = true;
                break;
            }
        }
        CFRelease(owner_key.cast());
        CFRelease(list.cast());
        found
    }
}

/// 用真实键盘事件逐字符输入一段文本。
///
/// 用途：地址栏的"正在编辑"状态只能靠**真实用户输入**触发——
/// `TextfieldDelegate::on_after_user_action` 是 AppKit 动作链的一环，
/// 而程序 `set_text()` 不会触发它（CEF 内部走的是 `setStringValue:`，
/// 不发 `NSControlTextDidEndEditing` / action）。所以要验证"用户正在打字时
/// 地址栏不被回填覆盖"，必须真的敲键盘。
///
/// 实现走 `CGEventKeyboardSetUnicodeString`：直接带上 Unicode 码点，
/// 不依赖美式键位映射，因此中文/符号也能打进去。
///
/// **投递目标用 `CGEventPostToPid`（本进程 PID），不用 `CGEventPost`（HID 全局）**：
/// 后者投给"当前前台应用"。从命令行启动时本进程往往不是前台应用
/// （`NSApplication.keyWindow` 为 nil），键盘事件会全部丢失——实测过。
/// 定向投递给自己的 PID 就绕开了前台这一环。
///
/// 前提是**地址栏已经有焦点**（`CefView::RequestFocus()` 或真实点击）。
pub fn type_text(text: &str) -> bool {
    type_text_impl(text)
}

/// `type_text` 的实现（投递到本进程 PID）。
fn type_text_impl(text: &str) -> bool {
    const KCG_EVENT_KEY_DOWN: u32 = 10;
    const KCG_EVENT_KEY_UP: u32 = 11;

    extern "C" {
        fn CGEventCreateKeyboardEvent(
            source: *const c_void,
            virtual_key: u16,
            key_down: bool,
        ) -> *mut c_void;
        fn CGEventKeyboardSetUnicodeString(
            event: *mut c_void,
            string_length: usize,
            unicode_string: *const u16,
        );
        fn CGEventPostToPid(pid: i32, event: *mut c_void);
    }

    let units: Vec<u16> = text.encode_utf16().collect();
    if units.is_empty() {
        return true;
    }
    let pid = std::process::id() as i32;

    unsafe {
        for &unit in &units {
            // 虚拟键码给 0：靠 Unicode 字符串决定实际字符。
            // 键码错了某些 AppKit 快捷键会误触发，但文本框只关心 unicode。
            //
            // **每个事件只带一个字符**：长度参数是 UniCharCount（UTF-16 码点数），
            // 早先版本把整串塞进每个事件，结果 25 个按键各插入整串，
            // 地址栏里出现了 16 遍同样的文本（实测）。
            for key_down in [true, false] {
                let ev = CGEventCreateKeyboardEvent(std::ptr::null(), 0, key_down);
                if ev.is_null() {
                    return false;
                }
                CGEventKeyboardSetUnicodeString(ev, 1, &unit);
                CGEventPostToPid(pid, ev);
                CFRelease(ev.cast());
                let _ = (KCG_EVENT_KEY_DOWN, KCG_EVENT_KEY_UP);
            }
        }
    }
    true
}

/// 当前 key window 是否存在（诊断用：判断焦点是否真的落在我们的窗口里）。
///
/// 走的是 `NSApplication.sharedApplication.keyWindow`，只在 UI 线程安全。
pub fn key_window_title() -> Option<String> {
    let cls = unsafe { objc_getClass(c"NSApplication".as_ptr()) };
    if cls.is_null() {
        return None;
    }
    let app = send!(
        unsafe extern "C" fn(Id, Id) -> Id,
        cls,
        b"sharedApplication\0"
    );
    if app.is_null() {
        return None;
    }
    let win = send!(unsafe extern "C" fn(Id, Id) -> Id, app, b"keyWindow\0");
    if win.is_null() {
        return None;
    }
    let title = send!(unsafe extern "C" fn(Id, Id) -> Id, win, b"title\0");
    if title.is_null() {
        return None;
    }
    let cstr = send!(
        unsafe extern "C" fn(Id, Id) -> *const c_char,
        title,
        b"UTF8String\0"
    );
    if cstr.is_null() {
        return None;
    }
    Some(
        unsafe { std::ffi::CStr::from_ptr(cstr) }
            .to_string_lossy()
            .into_owned(),
    )
}

/// 当前 key window 的**类名**（诊断用）。
///
/// 用来判断"系统文件选择框有没有弹出来"——
/// `NSOpenPanel` 弹出时 key window 会变成 `NSOpenPanel`，而不是我们的 `Rust Browser`。
pub fn key_window_class() -> Option<String> {
    let cls = unsafe { objc_getClass(c"NSApplication".as_ptr()) };
    if cls.is_null() {
        return None;
    }
    let app = send!(
        unsafe extern "C" fn(Id, Id) -> Id,
        cls,
        b"sharedApplication\0"
    );
    if app.is_null() {
        return None;
    }
    let win = send!(unsafe extern "C" fn(Id, Id) -> Id, app, b"keyWindow\0");
    if win.is_null() {
        return None;
    }
    let p = unsafe { object_getClassName(win) };
    if p.is_null() {
        return None;
    }
    Some(
        unsafe { std::ffi::CStr::from_ptr(p) }
            .to_string_lossy()
            .into_owned(),
    )
}

// --- NSOpenPanel：选一个文件（M2.1 书签导入向导）--------------------------

/// 弹出系统文件选择框，让用户选一个 Chrome 书签文件。
///
/// 返回用户选中的路径；用户取消则返回 `None`。
///
/// # 为什么用 AppKit 而不是 CEF
///
/// CEF Views 没有文件选择对话框；而 `NSOpenPanel` 是系统原生的，
/// macOS 上沙盒、权限、最近访问位置全都自动正确。
///
/// # 线程
///
/// 必须在 **CEF UI 线程（主线程）** 调用——`NSOpenPanel` 会跑自己的模态循环，
/// 在别的线程调用会出问题。
///
/// # 绝不能在事件派发栈内调用（M2.1.1 实机踩坑，SIGTRAP）
///
/// CEF 的按钮动作发生在 AppKit **鼠标抬起的路由过程中**
/// （栈：`-[NSApplication sendEvent:]` → `_routeMouseUpEvent` → CEF → 按钮动作）。
/// 在这个栈里启动 `NSOpenPanel` 的模态会话，AppKit 会**立刻让 `runModal` 返回
/// `NSModalResponseOK`**，而面板其实还显示着、模态会话根本没跑起来。
/// 随后从一个状态不一致的面板读 `URLs`，拿到的是尚未初始化好的内部可变数组，
/// 再对它发 `objectAtIndex:` → 抛 `NSInvalidArgumentException`
/// → **未捕获的 ObjC 异常 → SIGTRAP 闪退**。
///
/// 证据（M2.1.1 崩溃日志）：点击发生在 `09:43:54.978`，验收探针在 `09:43:56.275`
/// 就读到了 `key window = NSOpenPanel`——**1.3 秒内 `runModal` 就返回了**。
///
/// 因此调用方必须把"开面板"推迟到**下一个 run loop 回合**再执行
/// （见 `cef_shell::import_bookmarks_from_chrome`）。
pub fn open_file_panel(initial_dir: Option<&std::path::Path>) -> Option<std::path::PathBuf> {
    open_panel(
        true,
        false,
        true,
        c"选择 Chrome 的 Bookmarks 文件（可多选）",
        c"导入",
        initial_dir,
    )
}

/// 弹一个"只选目录"的系统面板，用于安装未打包扩展。
///
/// 与 `open_file_panel` 共用同一套防崩流程：**必须由调用方排到下一个
/// run loop 回合**，不能在 CEF 按钮的事件派发栈内跑模态会话。
pub fn open_directory_panel(initial_dir: Option<&std::path::Path>) -> Option<std::path::PathBuf> {
    open_panel(
        false,
        true,
        false,
        c"选择未打包扩展目录（含 manifest.json）",
        c"安装",
        initial_dir,
    )
}

/// 弹一个"只选单个 .crx 文件"的系统面板，用于安装 CRX3 扩展包（M4.2）。
///
/// 防崩约束同上：调用方必须排到下一个 run loop 回合。
pub fn open_crx_panel(initial_dir: Option<&std::path::Path>) -> Option<std::path::PathBuf> {
    open_panel(
        true,
        false,
        false,
        c"选择扩展安装包（.crx / .crx3，签名校验通过才会安装）",
        c"安装",
        initial_dir,
    )
}

fn open_panel(
    choose_files: bool,
    choose_dirs: bool,
    multiple: bool,
    message: &std::ffi::CStr,
    prompt: &std::ffi::CStr,
    initial_dir: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    let cls = unsafe { objc_getClass(c"NSOpenPanel".as_ptr()) };
    if cls.is_null() {
        return None;
    }
    let panel = send!(unsafe extern "C" fn(Id, Id) -> Id, cls, b"openPanel\0");
    if panel.is_null() {
        return None;
    }
    // 面板是 **autoreleased** 的：`runModal` 的嵌套事件循环会排干自己的
    // autorelease pool，之后 `panel` 可能已经没了。自己 `retain` 一次，
    // 由 `ObjcStrong` 在函数退出时归还。
    send!(unsafe extern "C" fn(Id, Id) -> Id, panel, b"retain\0");
    let _strong = ObjcStrong(panel);

    // 文件 / 目录的可选组合由调用方决定（书签=文件，扩展=目录）。
    if responds(panel, b"canChooseFiles\0") {
        send!(
            unsafe extern "C" fn(Id, Id, u8),
            panel,
            b"canChooseFiles\0",
            choose_files as u8
        );
    }
    if responds(panel, b"canChooseDirectories\0") {
        send!(
            unsafe extern "C" fn(Id, Id, u8),
            panel,
            b"canChooseDirectories\0",
            choose_dirs as u8
        );
    }
    if responds(panel, b"allowsMultipleSelection\0") {
        send!(
            unsafe extern "C" fn(Id, Id, u8),
            panel,
            b"allowsMultipleSelection\0",
            multiple as u8
        );
    }

    // 提示文字与按钮标题。
    //
    // **不要调 `setTitle:`**：`NSOpenPanel` 不是 `NSWindow`，没有 `setTitle:`
    // 方法（那是 NSWindow 的）。调它会抛 `NSInvalidArgumentException` 直接崩——
    // M2.1 实机验收踩到过：`-[NSOpenPanel setTitle]: unrecognized selector`。
    // NSOpenPanel 自己有的文字接口是 `setMessage:`（面板里的说明）
    // 和 `setPrompt:`（默认按钮上的字）。
    //
    // 所有可选方法都先 `responds` 检查一遍：Objective-C 的"未识别 selector"
    // 是未捕获异常，Rust 拦不住，只能在调用前自己挡住。
    if responds(panel, b"setMessage\0") {
        send!(
            unsafe extern "C" fn(Id, Id, *const c_char),
            panel,
            b"setMessage\0",
            message.as_ptr()
        );
    }
    if responds(panel, b"setPrompt\0") {
        send!(
            unsafe extern "C" fn(Id, Id, *const c_char),
            panel,
            b"setPrompt\0",
            prompt.as_ptr()
        );
    }

    // 初始目录：优先 Chrome 默认书签所在目录。
    //
    // **不走 NSString**：`+[NSString stringWithUTF8String:]` 在现代 macOS SDK 上
    // 已被移除（发过去会抛 `unrecognized selector` 直接崩——M2.1 实机踩过）。
    // 改用 CoreFoundation 的 `CFURLCreateWithFileSystemPath`，
    // 它吃的是 `CFStringRef`，而 `CFStringRef` 可以由
    // `CFStringCreateWithCString` 直接从 C 字符串造，全程不碰 NSString。
    if let Some(dir) = initial_dir {
        if let Some(url) = cf_url_for_path(dir, true) {
            if responds(panel, b"setDirectoryURL\0") {
                send!(
                    unsafe extern "C" fn(Id, Id, Id),
                    panel,
                    b"setDirectoryURL\0",
                    url
                );
            }
            // CFURLCreate… 传的是 +1 所有权，用完要释放。
            unsafe {
                CFRelease(url.cast());
            }
        }
    }

    // 注：**不做"预选文件"**。
    //
    // 试过 `-[NSOpenPanel setURL:]`（公开 API，显示前设"当前选中项"）——
    // 实测**无效**：设完立刻读回来是 `null`，面板显示时也会用自己那份
    // "记忆位置"覆盖掉。更糟的是，为了对抗它而设的 `setAutosaveName:`
    // 会**改变面板记忆状态的归属**，反而破坏了系统原生的"记住上次目录"。
    //
    // 面板的"记忆位置"存在**本 app 的偏好域**里（键 `NSOSPLastRootDirectory`，
    // 值是一段 CFURL 书签数据），由 AppKit 自己维护；要预置它，
    // 用 `cargo xtask panel-remember <目录>`（见 xtask/src/panel.rs）。

    // 跑模态：阻塞到用户点"确定"或"取消"。
    //
    // **这里必须真的阻塞**——之前在事件派发栈内调用时它会立刻返回 OK，
    // 面板状态不一致，后续取值直接 SIGTRAP（见函数文档）。
    let response = send!(unsafe extern "C" fn(Id, Id) -> i64, panel, b"runModal\0");
    if response != NS_MODAL_RESPONSE_OK {
        return None;
    }

    // ---- 取值：全部走 CoreFoundation 的 C 函数，不发 ObjC 消息 ----
    //
    // NSArray / NSURL 与 CFArray / CFURL 是 toll-free bridged，
    // 但 CF 函数**不查 selector**，所以不会抛 ObjC 异常。
    if !responds(panel, b"URLs\0") {
        return None;
    }
    let urls = send!(unsafe extern "C" fn(Id, Id) -> Id, panel, b"URLs\0");
    if urls.is_null() || unsafe { CFGetTypeID(urls) } != unsafe { CFArrayGetTypeID() } {
        return None;
    }
    let count = unsafe { CFArrayGetCount(urls) };
    if count <= 0 {
        return None;
    }
    // `CFArrayGetValueAtIndex` 返回**非持有**引用，不要 release。
    let first = unsafe { CFArrayGetValueAtIndex(urls, 0) };
    if first.is_null() || unsafe { CFGetTypeID(first) } != unsafe { CFURLGetTypeID() } {
        return None;
    }
    // `CFURLCopyFileSystemPath` 是 +1 所有权，用完必须释放。
    let path_cf = unsafe { CFURLCopyFileSystemPath(first, CF_URL_POSIX_PATH_STYLE) };
    if path_cf.is_null() {
        return None;
    }
    let cstr = unsafe { CFStringGetCStringPtr(path_cf, CF_STRING_ENCODING_UTF8) };
    let bytes: Vec<u8> = if !cstr.is_null() {
        unsafe { std::ffi::CStr::from_ptr(cstr) }
            .to_bytes()
            .to_vec()
    } else {
        // 罕见的编码不兼容路径：退回带缓冲区的版本。
        let mut buf = [0i8; 1024];
        let ok = unsafe {
            CFStringGetCString(
                path_cf,
                buf.as_mut_ptr(),
                buf.len() as isize,
                CF_STRING_ENCODING_UTF8,
            )
        };
        if ok == 0 {
            unsafe { CFRelease(path_cf.cast()) };
            return None;
        }
        unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
            .to_bytes()
            .to_vec()
    };
    let s = String::from_utf8_lossy(&bytes).into_owned();
    unsafe { CFRelease(path_cf.cast()) };
    if s.is_empty() {
        None
    } else {
        Some(std::path::PathBuf::from(s))
    }
}

/// 持有 ObjC 对象的强引用，离开作用域自动 `release`。
///
/// 用途：`+[NSOpenPanel openPanel]` 返回的是 **autoreleased** 对象，
/// 而 `runModal` 会跑一个**嵌套事件循环**，嵌套循环结束时会排干自己的
/// autorelease pool——面板就可能已经被释放，后面再给它发消息等于给野指针
/// 发消息（实测直接 SIGTRAP）。
struct ObjcStrong(Id);

impl Drop for ObjcStrong {
    fn drop(&mut self) {
        if !self.0.is_null() {
            send!(unsafe extern "C" fn(Id, Id), self.0, b"release\0");
        }
    }
}

/// 造一个指向本地路径的 `CFURL`（**+1 所有权，调用方负责 `CFRelease`**）。
///
/// 全程只用 CoreFoundation 的 C 函数，不碰 `NSString`
/// （`+[NSString stringWithUTF8String:]` 在现代 SDK 上已被移除）。
fn cf_url_for_path(path: &std::path::Path, is_dir: bool) -> Option<Id> {
    let c = std::ffi::CString::new(path.to_string_lossy().as_bytes()).ok()?;
    unsafe {
        let s =
            CFStringCreateWithCString(std::ptr::null_mut(), c.as_ptr(), CF_STRING_ENCODING_UTF8);
        if s.is_null() {
            return None;
        }
        let u = CFURLCreateWithFileSystemPath(
            std::ptr::null_mut(),
            s,
            CF_URL_POSIX_PATH_STYLE,
            is_dir as u8,
        );
        CFRelease(s.cast());
        if u.is_null() {
            None
        } else {
            Some(u)
        }
    }
}
