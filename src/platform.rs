//! 平台小门面：系统版本串 / 系统信息 / 打开链接 / 剪贴板 / 原生栈文案（设置视图消费）。
//! 每个函数按平台给出实现，调用方不感知差异；UI 层不 import 任何平台 crate。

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

/// 操作系统版本串（设置页「系统」行）：进程生命周期内版本不变，读取一次后缓存
#[cfg(target_os = "macos")]
pub fn os_version_string() -> String {
    use std::sync::OnceLock;
    static OS_VERSION: OnceLock<String> = OnceLock::new();
    OS_VERSION
        .get_or_init(|| {
            objc2_foundation::NSProcessInfo::processInfo()
                .operatingSystemVersionString()
                .to_string()
        })
        .clone()
}

/// 操作系统版本串（Windows：sysinfo 读真实版本号，避免 cmd 里 ver 的兼容口径）
#[cfg(target_os = "windows")]
pub fn os_version_string() -> String {
    use std::sync::OnceLock;
    static OS_VERSION: OnceLock<String> = OnceLock::new();
    OS_VERSION
        .get_or_init(|| sysinfo::System::os_version().unwrap_or_else(|| "Windows".to_string()))
        .clone()
}

/// CPU 型号串（设置页「处理器」行）；读不到或为空返回 `None`（界面显示占位符，不编造）。
///
/// macOS 走 `sysctl machdep.cpu.brand_string`（单次系统调用，Apple Silicon 为
/// "Apple M…"、Intel 为完整品牌串）。设置页会缓存结果，不在渲染循环里反复调用。
#[cfg(target_os = "macos")]
#[allow(dead_code)]
pub fn cpu_model() -> Option<String> {
    let key = b"machdep.cpu.brand_string\0";
    // 先取长度再取内容：两步 sysctlbyname，避免对缓冲区大小做硬编码假设
    let mut len: libc::size_t = 0;
    // SAFETY: key 以 NUL 结尾；只查询长度（oldp 为空），不写内存
    let rc = unsafe {
        libc::sysctlbyname(
            key.as_ptr().cast(),
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len == 0 {
        return None;
    }
    let mut buf = vec![0u8; len];
    // SAFETY: buf 长度为刚查询到的 len；newp 仍为空（只读）
    let rc = unsafe {
        libc::sysctlbyname(
            key.as_ptr().cast(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    buf.truncate(len);
    let text = String::from_utf8_lossy(&buf);
    let text = text.trim_matches('\0').trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// CPU 型号串（Windows：读注册表 `HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\0`
/// 的 `ProcessorNameString` 值）；读不到或为空返回 `None`。
///
/// 不用 sysinfo 的 CPU 刷新：其 Windows 实现会创建 PDH 查询（perflib 计数器库在部分
/// 机器上损坏），且查询失败时拿不到 CPU 列表；注册表读取是一次只读内核调用，稳定可靠。
#[cfg(target_os = "windows")]
#[allow(dead_code)]
pub fn cpu_model() -> Option<String> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE,
        REG_SZ, REG_VALUE_TYPE,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let subkey = wide(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0");
    let value = wide("ProcessorNameString");
    let mut key = HKEY::default();
    // SAFETY: 两个宽字符串都以 NUL 结尾；key 成功打开后由本函数关闭
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE,
            &mut key,
        )
    };
    if rc != ERROR_SUCCESS {
        return None;
    }
    // 先查数据长度（字节），再读 UTF-16 文本
    let mut bytes: u32 = 0;
    // SAFETY: 查询长度时 lpdata 为空；key 有效
    let rc = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR(value.as_ptr()),
            None,
            None,
            None,
            Some(&mut bytes),
        )
    };
    if rc != ERROR_SUCCESS || bytes == 0 {
        // SAFETY: key 由 RegOpenKeyExW 成功返回，未重复关闭
        unsafe {
            let _ = RegCloseKey(key);
        };
        return None;
    }
    let mut buf = vec![0u8; bytes as usize];
    let mut ty = REG_VALUE_TYPE::default();
    let mut cb = bytes;
    // SAFETY: buf / cb 长度为刚才查询到的字节数；key 有效
    let rc = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR(value.as_ptr()),
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr()),
            Some(&mut cb),
        )
    };
    // SAFETY: key 尚未关闭，此处关闭一次
    unsafe {
        let _ = RegCloseKey(key);
    };
    if rc != ERROR_SUCCESS || ty != REG_SZ {
        return None;
    }
    let used = (cb as usize).min(buf.len());
    let mut units: Vec<u16> = Vec::with_capacity(used / 2);
    for pair in buf[..used].chunks(2) {
        if let [lo, hi] = pair {
            units.push(u16::from_le_bytes([*lo, *hi]));
        }
    }
    let text = String::from_utf16_lossy(&units);
    let text = text.trim_matches('\0').trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// 逻辑核心数（设置页「核心」行）；`available_parallelism` 取不到时返回 0（不编造）。
#[allow(dead_code)]
pub fn logical_cores() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(0)
}

/// 物理内存总量（字节）；读不到返回 `None`。
///
/// 用 sysinfo 只刷新物理内存一项（不枚举进程、不采集 CPU）：跨平台单实现，
/// sysinfo 0.33 的 `total_memory()` 单位即字节。
#[allow(dead_code)]
pub fn mem_total_bytes() -> Option<u64> {
    let sys = sysinfo::System::new_with_specifics(
        sysinfo::RefreshKind::nothing()
            .with_memory(sysinfo::MemoryRefreshKind::nothing().with_ram()),
    );
    let bytes = sys.total_memory();
    (bytes > 0).then_some(bytes)
}

/// 系统已运行时长（秒）；读不到返回 `None`（0 秒视为读不到）。
///
/// sysinfo 0.33 的 `System::uptime()` 是关联函数：macOS 读 boottime、Windows 用
/// `GetTickCount64`，均为轻量系统调用，不启动子进程。
#[allow(dead_code)]
pub fn uptime_secs() -> Option<u64> {
    let secs = sysinfo::System::uptime();
    (secs > 0).then_some(secs)
}

/// 用系统默认浏览器打开链接
#[cfg(target_os = "macos")]
pub fn open_url(url: &str) {
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::{NSString, NSURL};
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

// ---------- 剪贴板写入（诊断快照复制） ----------

/// 剪贴板写入子进程的最长等待（秒）：正常 pbcopy / PowerShell 为几十至数百毫秒，
/// 超出即处决，绝不挂住 UI 线程
const CLIPBOARD_TIMEOUT_SECS: u64 = 3;

/// 拉起子进程时不弹控制台窗口（CREATE_NO_WINDOW）
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 把字节写入子进程 stdin（写完立即关闭，子进程读到 EOF 才会收尾），有界等待退出；
/// 超时则 kill + wait。退出码为 0 返回 `Ok(())`，启动失败 / 非零退出 / 超时返回 `Err`。
/// 仅由剪贴板写入调用（用户点按钮时的一次性短命子进程，空闲零常驻）。
fn pipe_to_child(
    mut cmd: std::process::Command,
    input: &[u8],
    timeout_secs: u64,
) -> Result<(), String> {
    use std::io::Write;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    // 写完即 drop，关闭写端（EOF）
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input);
        let _ = stdin.flush();
    }
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return if status.success() {
                    Ok(())
                } else {
                    Err(format!("{:?}", status.code()))
                };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("timeout".to_string());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// 把文本写入系统剪贴板（仅用户点击「复制诊断」时调用一次）；成功返回 `Ok(())`，
/// 找不到可用工具 / 写入失败 / 超时返回 `Err(原因)`。调用返回前子进程已退出或被处决，
/// 不留下任何常驻进程。
#[cfg(target_os = "macos")]
#[allow(dead_code)]
pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    let mut cmd = std::process::Command::new("/usr/bin/pbcopy");
    // 显式指定 UTF-8：应用若以 C/POSIX locale 启动，pbcopy 会按 ASCII 处理非 ASCII 文本
    cmd.env("LC_CTYPE", "en_US.UTF-8");
    pipe_to_child(cmd, text.as_bytes(), CLIPBOARD_TIMEOUT_SECS).map_err(|e| {
        format!(
            "{}: pbcopy {e}",
            crate::i18n::tr("无法写入剪贴板", "Cannot write clipboard")
        )
    })
}

/// 把文本写入系统剪贴板（仅用户点击「复制诊断」时调用一次）。
///
/// Windows 方案：优先 `powershell.exe` 的 `Set-Clipboard`（Windows 10/11 自带，
/// 启动约数百毫秒，仅点击时一次）。控制台程序 stdin 的默认代码页随系统变化
/// （中文系统 CP936、英文系统 CP437），直接写 UTF-8 会让非 ASCII 文本乱码；
/// 因此正文先按 Base64（纯 ASCII）经 stdin 传入，再由 PowerShell 解码回 UTF-8
/// 字符串交给 Set-Clipboard，全程绕开代码页。失败（PowerShell 不可用 / 超时 /
/// 非零退出）时回退系统自带 `clip.exe`（经 `cmd /C chcp 65001` 切到 UTF-8 代码页）。
#[cfg(target_os = "windows")]
#[allow(dead_code)]
pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    // 首选：PowerShell Set-Clipboard（Base64 传 UTF-8，避免代码页乱码）
    let script = "$b=[Console]::In.ReadToEnd().Trim(); Set-Clipboard -Value ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($b)))";
    let mut ps = std::process::Command::new("powershell.exe");
    ps.args(["-NoProfile", "-NonInteractive", "-Command", script]);
    let encoded = base64_encode(text.as_bytes());
    let ps_res = pipe_to_child(ps, encoded.as_bytes(), CLIPBOARD_TIMEOUT_SECS);

    // 回退：clip.exe，经 cmd 先切 UTF-8 代码页再管道写入
    let clip = clip_exe();
    let script = format!("chcp 65001>nul & \"{}\"", clip.to_string_lossy());
    let mut cmd = std::process::Command::new("cmd.exe");
    cmd.arg("/C").arg(&script);
    let clip_res = pipe_to_child(cmd, text.as_bytes(), CLIPBOARD_TIMEOUT_SECS);

    match (ps_res, clip_res) {
        (Ok(()), _) => Ok(()),
        (Err(ps_err), Ok(())) => {
            eprintln!("[statbar] PowerShell Set-Clipboard 失败（{ps_err}），已回退 clip.exe");
            Ok(())
        }
        (Err(ps_err), Err(clip_err)) => Err(format!(
            "{}: PowerShell {ps_err}; clip.exe {clip_err}",
            crate::i18n::tr("无法写入剪贴板", "Cannot write clipboard")
        )),
    }
}

/// 系统自带 `clip.exe` 的路径：优先 `%SystemRoot%\System32\clip.exe`，缺失时回退 PATH
#[cfg(target_os = "windows")]
fn clip_exe() -> std::ffi::OsString {
    if let Some(root) = std::env::var_os("SystemRoot") {
        let p = std::path::PathBuf::from(root)
            .join("System32")
            .join("clip.exe");
        if p.is_file() {
            return p.into_os_string();
        }
    }
    std::ffi::OsString::from("clip.exe")
}

/// 其他平台：无剪贴板实现，直接返回 `Err`
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
#[allow(dead_code)]
pub fn copy_to_clipboard(_text: &str) -> Result<(), String> {
    Err(crate::i18n::tr(
        "当前平台不支持复制到剪贴板",
        "Clipboard is not supported on this platform",
    )
    .to_string())
}

/// 标准 Base64 编码（Windows 剪贴板以纯 ASCII 传 UTF-8 正文用，免额外依赖）。
/// 单元测试在 macOS 上也会编译验证（Windows 实机不能在此运行）。
#[cfg(any(target_os = "windows", test))]
fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).map_or(0, |&b| u32::from(b));
        let b2 = chunk.get(2).map_or(0, |&b| u32::from(b));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_version_is_non_empty_and_cached() {
        let first = super::os_version_string();
        let second = super::os_version_string();
        assert!(!first.is_empty());
        assert_eq!(first, second);
    }

    #[test]
    fn ui_stack_info_has_no_placeholder_text() {
        let (bindings, backend) = super::ui_stack_info();
        assert!(!bindings.is_empty());
        assert!(!backend.is_empty());
    }

    #[test]
    fn logical_cores_is_positive() {
        let n = logical_cores();
        assert!(n > 0, "available_parallelism 应大于 0");
        assert!(n <= 4096, "核心数异常: {n}");
    }

    #[test]
    fn cpu_model_is_readable() {
        match cpu_model() {
            Some(m) => {
                assert!(!m.trim().is_empty(), "CPU 型号串不应为空");
                assert!(!m.contains('\0'), "CPU 型号串不应含 NUL: {m:?}");
                eprintln!("CPU: {m}");
            }
            // 读不到时语义为 None（不编造）；macOS 上 machdep.cpu.brand_string 始终存在
            #[cfg(target_os = "macos")]
            None => panic!("macOS 应能读到 CPU 型号串"),
            #[cfg(not(target_os = "macos"))]
            None => {}
        }
    }

    #[test]
    fn mem_total_is_plausible() {
        let bytes = mem_total_bytes().expect("应能读到物理内存总量");
        // 合理区间：64 MB ~ 1 PiB（防单位/移位错误）
        assert!(bytes >= 64 * 1024 * 1024, "内存总量过小: {bytes}");
        assert!(bytes < 1 << 50, "内存总量过大: {bytes}");
    }

    #[test]
    fn uptime_is_plausible() {
        let secs = uptime_secs().expect("应能读到系统运行时长");
        // 合理区间：> 0 秒且 < 10 年
        assert!(secs > 0);
        assert!(secs < 10 * 365 * 24 * 3600, "运行时长异常: {secs}");
    }

    #[test]
    fn base64_encodes_padding_and_utf8() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        // UTF-8 中文：编码的是原始 UTF-8 字节，不含依赖代码页的假设
        assert_eq!(base64_encode("中".as_bytes()), "5Lit");
    }
}
