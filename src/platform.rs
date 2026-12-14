//! 平台小门面：系统版本串 / 打开链接 / 原生栈文案（设置视图消费）。
//! 每个函数按平台给出实现，调用方不感知差异。

/// 显示项变更后重绘状态栏 / 托盘图标（不采样，采样口径保持 2s 节拍）
#[cfg(target_os = "macos")]
pub fn redraw_status() {
    crate::status_item::redraw();
}

/// 显示项变更后重绘托盘（tray::refresh 只读快照，不触发采样）
#[cfg(target_os = "windows")]
pub fn redraw_status() {
    crate::tray::refresh();
}

/// 操作系统版本串（设置页「系统」行）
#[cfg(target_os = "macos")]
pub fn os_version_string() -> String {
    objc2_foundation::NSProcessInfo::processInfo()
        .operatingSystemVersionString()
        .to_string()
}

/// 操作系统版本串（Windows：sysinfo 读真实版本号，避免 cmd 里 ver 的兼容口径）
#[cfg(target_os = "windows")]
pub fn os_version_string() -> String {
    sysinfo::System::os_version().unwrap_or_else(|| "Windows".to_string())
}

/// 用系统默认浏览器打开链接
#[cfg(target_os = "macos")]
pub fn open_url(url: &str) {
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::{NSURL, NSString};
    if let Some(nsurl) = NSURL::URLWithString(&NSString::from_str(url)) {
        NSWorkspace::sharedWorkspace().openURL(&nsurl);
    }
}

/// 用系统默认浏览器打开链接（Windows：cmd start，首参占位标题防空格截断）
#[cfg(target_os = "windows")]
pub fn open_url(url: &str) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", "", url])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW：不闪黑框
        .spawn();
}

/// 设置页框架信息（原生绑定 / 渲染后端），取值均为技术名词不翻译
#[cfg(target_os = "macos")]
pub fn ui_stack_info() -> (&'static str, &'static str) {
    ("objc2 0.6", "Metal")
}

/// 设置页框架信息（原生绑定 / 渲染后端）
#[cfg(target_os = "windows")]
pub fn ui_stack_info() -> (&'static str, &'static str) {
    ("Win32 API", "DirectX 11")
}
