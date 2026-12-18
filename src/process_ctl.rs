//! 结束进程后端（破坏性操作，仅由界面的二次确认流程调用）。
//! 安全边界（纯函数 `check`，两平台共用）：自身、系统关键进程、他人进程一律拒绝；不做批量结束。
//! - macOS：优雅 = SIGTERM，强制 = SIGKILL；他人进程由内核 EPERM 拒绝并映射为 NoPermission。
//! - Windows：优雅 = 向进程顶层窗口投递 WM_CLOSE，强制 = TerminateProcess；拒绝访问映射为 NoPermission。

/// 拒绝结束的原因
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Deny {
    /// 本应用自身
    SelfProcess,
    /// 系统关键进程（pid 0/1 或名单内）
    System,
    /// 不属于当前用户（macOS 按 uid 判定）
    NotOwned,
}

/// 结束操作失败原因
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// 无权限（EPERM / ACCESS_DENIED）
    NoPermission,
    /// 进程已不存在
    Gone,
    Other,
}

/// 系统关键进程名单（小写比较）。名单外的进程仍受 uid / 权限约束。
const CRITICAL_NAMES: &[&str] = &[
    // macOS
    "launchd",
    "kernel_task",
    "loginwindow",
    "windowserver",
    // Windows
    "system",
    "registry",
    "memory compression",
    "smss.exe",
    "csrss.exe",
    "wininit.exe",
    "winlogon.exe",
    "services.exe",
    "lsass.exe",
    "dwm.exe",
];

/// 能否结束该进程（纯判定）。`owned_by_me` 在 Windows 上恒为 true：归属由 OpenProcess 权限判定。
pub fn check(pid: u32, self_pid: u32, name: &str, owned_by_me: bool) -> Result<(), Deny> {
    let lower = name.to_ascii_lowercase();
    if pid == self_pid {
        Err(Deny::SelfProcess)
    } else if pid <= 1 || CRITICAL_NAMES.contains(&lower.as_str()) {
        Err(Deny::System)
    } else if !owned_by_me {
        Err(Deny::NotOwned)
    } else {
        Ok(())
    }
}

/// 优雅结束（SIGTERM / WM_CLOSE）。调用方应在约 3 秒后用 `is_alive` 检查，未退出再询问是否强制。
/// Windows 下若目标进程没有任何顶层窗口（如纯控制台/后台进程），返回 `Err(Failure::Other)`
/// （不再静默 Ok），由调用方提示并引导用户改用强制结束。
pub fn request_exit(pid: u32) -> Result<(), Failure> {
    imp::request_exit(pid)
}

/// 强制结束（SIGKILL / TerminateProcess）
pub fn force_exit(pid: u32) -> Result<(), Failure> {
    imp::force_exit(pid)
}

/// 进程是否仍然存在。
/// Windows 下若 OpenProcess 因权限被拒（ACCESS_DENIED，如系统/其他用户进程），
/// 无法确认是否存活，保守返回 `true`（不误报为已退出）。
pub fn is_alive(pid: u32) -> bool {
    imp::is_alive(pid)
}

#[cfg(target_os = "macos")]
mod imp {
    use super::Failure;

    fn send(pid: u32, sig: libc::c_int) -> Result<(), Failure> {
        // SAFETY: kill 只接收整数参数，无内存访问
        if unsafe { libc::kill(pid as libc::pid_t, sig) } == 0 {
            return Ok(());
        }
        Err(match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EPERM) => Failure::NoPermission,
            Some(libc::ESRCH) => Failure::Gone,
            _ => Failure::Other,
        })
    }

    pub fn request_exit(pid: u32) -> Result<(), Failure> {
        send(pid, libc::SIGTERM)
    }

    pub fn force_exit(pid: u32) -> Result<(), Failure> {
        send(pid, libc::SIGKILL)
    }

    pub fn is_alive(pid: u32) -> bool {
        // kill(pid, 0) 只做存在性与权限检查，不发送信号；EPERM 说明进程存在但属于他人
        // SAFETY: 信号 0 不投递任何信号
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use super::Failure;
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, LPARAM, WAIT_TIMEOUT, WPARAM,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
    };

    fn map_err(e: windows::core::Error) -> Failure {
        if e.code() == ERROR_ACCESS_DENIED.to_hresult() {
            Failure::NoPermission
        } else {
            Failure::Other
        }
    }

    /// 向目标进程的每个顶层窗口投递 WM_CLOSE（让应用自行保存并退出）。
    /// 无匹配窗口时返回 `Err(Failure::Other)`（显式失败，不再静默 Ok）。
    pub fn request_exit(pid: u32) -> Result<(), Failure> {
        struct CloseCtx {
            pid: u32,
            matched: u32,
        }
        unsafe extern "system" fn close_if_owned(
            hwnd: windows::Win32::Foundation::HWND,
            lparam: LPARAM,
        ) -> windows::core::BOOL {
            // SAFETY: lparam 指向 EnumWindows 调用栈上的 CloseCtx，回调在本次调用内同步执行
            let ctx = unsafe { &mut *(lparam.0 as *mut CloseCtx) };
            let mut owner = 0u32;
            unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner)) };
            if owner == ctx.pid {
                ctx.matched += 1;
                let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            }
            true.into()
        }
        let mut ctx = CloseCtx { pid, matched: 0 };
        unsafe {
            EnumWindows(
                Some(close_if_owned),
                LPARAM(&mut ctx as *mut CloseCtx as isize),
            )
        }
        .map_err(map_err)?;
        if ctx.matched == 0 {
            // 无顶层窗口可投递 WM_CLOSE：显式报错（界面提示结束失败，可由用户选用强制结束）
            return Err(Failure::Other);
        }
        Ok(())
    }

    pub fn force_exit(pid: u32) -> Result<(), Failure> {
        let h = unsafe { OpenProcess(PROCESS_TERMINATE, false, pid) }.map_err(map_err)?;
        let r = unsafe { TerminateProcess(h, 1) }.map_err(map_err);
        let _ = unsafe { CloseHandle(h) };
        r
    }

    pub fn is_alive(pid: u32) -> bool {
        let h = match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
            Ok(h) => h,
            // 权限不足（系统进程 / 其他用户进程）：无法确认是否存活，保守认为仍在运行，
            // 不误报为已退出（调用方只拿到 bool，没有「未知」态）
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => return true,
            Err(_) => return false, // 进程不存在（ERROR_INVALID_PARAMETER）等
        };
        let alive = unsafe { WaitForSingleObject(h, 0) } == WAIT_TIMEOUT;
        let _ = unsafe { CloseHandle(h) };
        alive
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_self_and_pid_one() {
        assert_eq!(check(42, 42, "app", true), Err(Deny::SelfProcess));
        assert_eq!(check(1, 42, "init", true), Err(Deny::System));
    }

    #[test]
    fn refuses_critical_names_case_insensitively() {
        assert_eq!(check(300, 42, "WindowServer", true), Err(Deny::System));
        assert_eq!(check(301, 42, "LSASS.EXE", true), Err(Deny::System));
    }

    #[test]
    fn refuses_processes_owned_by_others() {
        assert_eq!(check(500, 42, "helper", false), Err(Deny::NotOwned));
    }

    #[test]
    fn allows_ordinary_own_process() {
        assert_eq!(check(500, 42, "node", true), Ok(()));
    }

    #[test]
    fn self_check_wins_over_name_rules() {
        assert_eq!(check(42, 42, "launchd", true), Err(Deny::SelfProcess));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn terminates_a_real_child_process() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        assert!(is_alive(pid));
        assert_eq!(request_exit(pid), Ok(()));
        let status = child.wait().unwrap();
        assert!(!status.success());
        assert!(!is_alive(pid));
    }
}
