//! Windows 构建脚本：嵌入 application manifest。
//!
//! 依据（tauri-runtime-cef 实测结论）：**Windows 侧 application manifest
//! 是硬性要求**——DPI 感知、兼容性声明都从这里来，缺了会有渲染与
//! 输入异常。非 Windows 宿主为空实现（保证 mac 上 `cargo xtask ci` 照常跑）。

#[cfg(target_os = "windows")]
fn main() {
    winres::WindowsResource::new()
        .set_manifest(include_str!("src/app.manifest"))
        .compile()
        .expect("嵌入 Windows manifest 失败");
}

#[cfg(not(target_os = "windows"))]
fn main() {}
