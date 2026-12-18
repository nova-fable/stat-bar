//! 开机自启（仅当前用户）。
//! - macOS：写入 `~/Library/LaunchAgents/com.statbar.app.plist`（RunAtLoad）。
//!   未采用 SMAppService：其 Objective-C 绑定不在当前依赖内，LaunchAgent 同样受系统支持。
//! - Windows：写入 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 的 `StatBar` 值。
//!
//! 公开接口跨平台一致；路径与内容的生成为纯函数，便于单测。

/// 启动项标识（plist Label / Run 值名）
pub const LABEL: &str = "com.statbar.app";

/// 转义 XML 文本节点中的特殊字符
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// macOS LaunchAgent 内容：登录时以当前可执行文件启动一次，不随崩溃循环重启（KeepAlive 未设置）
pub fn launch_agent_plist(exe: &str) -> String {
    format!(
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
            "<plist version=\"1.0\">\n",
            "<dict>\n",
            "    <key>Label</key>\n    <string>{}</string>\n",
            "    <key>ProgramArguments</key>\n    <array>\n        <string>{}</string>\n    </array>\n",
            "    <key>RunAtLoad</key>\n    <true/>\n",
            "    <key>ProcessType</key>\n    <string>Interactive</string>\n",
            "</dict>\n",
            "</plist>\n"
        ),
        LABEL,
        xml_escape(exe)
    )
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
/// Windows Run 键的值：可执行路径加引号（路径含空格时必须）
pub fn run_value(exe: &str) -> String {
    format!("\"{exe}\"")
}

/// 开机自启状态缓存：设置页每 2s 重绘会查询，Windows 上是一次注册表访问，
/// 缓存避免高频查询；`set_enabled` 成功后自动更新，外部手动改动可用 `refresh_cache` 刷新
static ENABLED_CACHE: std::sync::Mutex<Option<bool>> = std::sync::Mutex::new(None);

/// 当前是否已设置开机自启（带缓存；外部改动后用 `refresh_cache` 同步）
pub fn is_enabled() -> bool {
    let cached = *ENABLED_CACHE.lock().unwrap();
    if let Some(v) = cached {
        return v;
    }
    let v = imp::is_enabled();
    *ENABLED_CACHE.lock().unwrap() = Some(v);
    v
}

/// 重新探测并刷新缓存（用户可能在应用外手动改过注册表 / LaunchAgent 文件）
pub fn refresh_cache() -> bool {
    let v = imp::is_enabled();
    *ENABLED_CACHE.lock().unwrap() = Some(v);
    v
}

/// 设置或取消开机自启（指向当前可执行文件）
pub fn set_enabled(on: bool) -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .to_string_lossy()
        .into_owned();
    imp::set_enabled(on, &exe)?;
    *ENABLED_CACHE.lock().unwrap() = Some(on);
    Ok(())
}

#[cfg(target_os = "macos")]
mod imp {
    use std::path::PathBuf;

    fn plist_path() -> Option<PathBuf> {
        std::env::var_os("HOME").map(|h| {
            PathBuf::from(h)
                .join("Library/LaunchAgents")
                .join(format!("{}.plist", super::LABEL))
        })
    }

    pub fn is_enabled() -> bool {
        plist_path().is_some_and(|p| p.exists())
    }

    pub fn set_enabled(on: bool, exe: &str) -> Result<(), String> {
        let path = plist_path().ok_or("HOME 未设置")?;
        if on {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            std::fs::write(&path, super::launch_agent_plist(exe)).map_err(|e| e.to_string())
        } else {
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                _ => Ok(()),
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
        HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
    };

    const RUN_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
    const VALUE: PCWSTR = w!("StatBar");

    fn open(access: windows::Win32::System::Registry::REG_SAM_FLAGS) -> Option<HKEY> {
        let mut key = HKEY::default();
        let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, Some(0), access, &mut key) };
        (rc == ERROR_SUCCESS).then_some(key)
    }

    pub fn is_enabled() -> bool {
        let Some(key) = open(KEY_QUERY_VALUE) else {
            return false;
        };
        let rc = unsafe { RegQueryValueExW(key, VALUE, None, None, None, None) };
        unsafe { RegCloseKey(key) };
        rc == ERROR_SUCCESS
    }

    pub fn set_enabled(on: bool, exe: &str) -> Result<(), String> {
        let key = open(KEY_SET_VALUE).ok_or_else(|| {
            crate::i18n::tr(
                "无法打开 Run 注册表项",
                "Failed to open the Run registry key",
            )
            .to_string()
        })?;
        let result = if on {
            let wide: Vec<u16> = super::run_value(exe)
                .encode_utf16()
                .chain(Some(0))
                .collect();
            let bytes =
                unsafe { std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * 2) };
            let rc = unsafe { RegSetValueExW(key, VALUE, Some(0), REG_SZ, Some(bytes)) };
            (rc == ERROR_SUCCESS).then_some(()).ok_or_else(|| {
                format!(
                    "{}{}",
                    crate::i18n::tr("写入注册表失败：", "Failed to write registry value: "),
                    rc.0
                )
            })
        } else {
            let rc = unsafe { RegDeleteValueW(key, VALUE) };
            if rc == ERROR_SUCCESS || rc == ERROR_FILE_NOT_FOUND {
                Ok(())
            } else {
                Err(format!(
                    "{}{}",
                    crate::i18n::tr("删除注册表值失败：", "Failed to delete registry value: "),
                    rc.0
                ))
            }
        };
        unsafe { RegCloseKey(key) };
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_points_at_executable_and_escapes_xml() {
        let p = launch_agent_plist("/Applications/Stat & Bar <x>.app/Contents/MacOS/statbar");
        assert!(p.contains("<string>com.statbar.app</string>"));
        assert!(p.contains(
            "<string>/Applications/Stat &amp; Bar &lt;x&gt;.app/Contents/MacOS/statbar</string>"
        ));
        assert!(p.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(!p.contains("KeepAlive"));
    }

    #[test]
    fn run_value_quotes_paths_with_spaces() {
        assert_eq!(
            run_value(r"C:\Program Files\StatBar\statbar.exe"),
            r#""C:\Program Files\StatBar\statbar.exe""#
        );
    }
}
