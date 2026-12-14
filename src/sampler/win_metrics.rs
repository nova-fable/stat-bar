//! Windows 专属数据源：
//! - GetSystemTimes：CPU tick 差分（内核时间含空闲，系统态 = 内核 − 空闲）
//! - GlobalMemoryStatusEx + GetPerformanceInfo：内存分类（内核非分页/提交/分页池/可用）
//! - PDH 物理磁盘计数器：全盘累计读写字节（差分出速率）
//! - GetProcessIoCounters：每进程累计 IO（差分出速率；含网络收发字节，口径比
//!   macOS 的纯磁盘略宽）
//! - 每进程网速无轻量来源（需 ETW，常驻开销过大）→ 网络明细由 sampler 用
//!   sysinfo 网卡速率填充

use std::cell::RefCell;
use std::time::Instant;

use windows::Wdk::System::SystemInformation::{
    NtQuerySystemInformation, SystemProcessInformation, SystemProcessorPerformanceInformation,
};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, NTSTATUS};
use windows::Win32::System::ProcessStatus::{GetPerformanceInfo, PERFORMANCE_INFORMATION};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{
    GetProcessIoCounters, GetSystemTimes, OpenProcess, IO_COUNTERS,
    PROCESS_QUERY_LIMITED_INFORMATION,
};

use super::{MemExtra, VmMemory};

thread_local! {
    /// 上一轮 CPU tick 基线（user / kernel / idle），差分出用户态与系统态占比
    static CPU_TICKS_PREV: RefCell<Option<[u64; 3]>> = const { RefCell::new(None) };
    /// 上一轮磁盘读写累计基线（累计字节数 + 采样时刻），差分出读写速率
    static DISK_IO_PREV: RefCell<Option<(u64, u64, Instant)>> = const { RefCell::new(None) };
}

/// GetSystemTimes 取 CPU tick，与上一轮差分出 (用户态%, 系统态%)。
/// Windows 的 KernelTime 含 IdleTime，系统态 = 内核 − 空闲。
/// 首轮无基线返回 (0.0, 0.0)，与进程明细的热身逻辑一致。
pub(crate) fn cpu_usage_split() -> (f32, f32) {
    unsafe {
        let (mut idle, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        if GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).is_err() {
            return (0.0, 0.0);
        }
        let ticks = [
            filetime_ticks(&user),
            filetime_ticks(&kernel),
            filetime_ticks(&idle),
        ];
        let Some(prev) = CPU_TICKS_PREV.with(|c| c.borrow_mut().replace(ticks)) else {
            return (0.0, 0.0);
        };
        let d = |i: usize| ticks[i].saturating_sub(prev[i]);
        let (user, kernel, idle) = (d(0), d(1), d(2));
        let sys = kernel.saturating_sub(idle);
        super::cpu_split_pct(user, sys, idle)
    }
}

/// FILETIME（100ns 计数）→ u64 tick
fn filetime_ticks(ft: &FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64
}

/// Windows 内存分类（字节），与 macOS 四段对齐：
/// - wired ← 内核非分页池（不可换出的常驻内核内存）
/// - active ← 提交总量 − 内核分页池（全部进程承诺的虚拟内存）
/// - compressed ← 内核分页池（可换出的内核内存）
/// - avail ← 实际可用物理内存
pub(crate) fn vm_memory(_total_bytes: u64) -> VmMemory {
    let mut m = VmMemory::default();
    unsafe {
        let mut ms = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        if GlobalMemoryStatusEx(&mut ms).is_err() {
            return m;
        }
        m.avail = ms.ullAvailPhys as u64;

        let mut pi = PERFORMANCE_INFORMATION {
            cb: std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32,
            ..Default::default()
        };
        if GetPerformanceInfo(&mut pi, pi.cb).is_err() {
            return m;
        }
        let page = pi.PageSize as u64;
        m.wired = pi.KernelNonpaged as u64 * page;
        m.compressed = pi.KernelPaged as u64 * page;
        m.active = pi.CommitTotal.saturating_sub(pi.KernelPaged) as u64 * page;
    }
    m
}

/// 系统全盘累计 IO（字节）：NtQuerySystemInformation(SystemProcessInformation)
/// 遍历进程链表累加 IO_COUNTERS。单次内核调用（数百进程约百 KB 拷贝，微秒级），
/// 与每进程磁盘明细同一口径（IO_COUNTERS 含网络收发字节）。
///
/// 不用 PDH：其 perflib 性能计数器数据库在部分机器上损坏（PdhOpenQueryW 直接失败）。
///
/// 固定头部布局为现代内核（Win10/11，8 字节指针平台）的字段偏移；
/// IO 计数位于 0xD0/0xD8（详见 SYSTEM_PROCESS_INFORMATION 的 winternl 布局）。
unsafe fn system_io_counters() -> Option<(u64, u64)> {
    const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004u32 as i32;
    const OFF_READ: usize = 0xD0;
    const OFF_WRITE: usize = 0xD8;

    let mut len: u32 = 1 << 20; // 首次尝试 1 MB，不够按需扩容
    loop {
        let mut buf = vec![0u8; len as usize];
        let mut ret: u32 = 0;
        let status: NTSTATUS = NtQuerySystemInformation(
            SystemProcessInformation,
            buf.as_mut_ptr().cast(),
            len,
            &mut ret,
        );
        if status.0 == 0 {
            let base = buf.as_ptr();
            let mut off = 0usize;
            let (mut read, mut write) = (0u64, 0u64);
            loop {
                // SAFETY: base..base+len 由内核填充；条目按 8 字节对齐，
                // NextEntryOffset 在偏移 0，IO 计数在固定偏移处
                let next = unsafe { (base.add(off) as *const u32).read_unaligned() };
                let r = unsafe { (base.add(off + OFF_READ) as *const i64).read_unaligned() };
                let w = unsafe { (base.add(off + OFF_WRITE) as *const i64).read_unaligned() };
                read += r.max(0) as u64;
                write += w.max(0) as u64;
                if next == 0 {
                    break;
                }
                off += next as usize;
                if off >= len as usize {
                    return None; // 防御：链表越过缓冲区说明布局异常
                }
            }
            return Some((read, write));
        }
        if status.0 != STATUS_INFO_LENGTH_MISMATCH {
            return None;
        }
        if len > (1 << 24) {
            return None;
        }
        len = ret.max(len * 2);
    }
}

/// 磁盘读写字节数：全盘 IO_COUNTERS 累计；查询失败返回 None（速率显示 0）
fn disk_io_bytes() -> Option<(u64, u64)> {
    unsafe { system_io_counters() }
}

/// 磁盘读 / 写速率（B/s）：累计字节差分 / 采样间隔；首轮无基线为 0
pub(crate) fn disk_rates() -> (f64, f64) {
    use std::sync::atomic::{AtomicBool, Ordering};

    let now = Instant::now();
    let Some((read, write)) = disk_io_bytes() else {
        DISK_IO_PREV.with(|c| *c.borrow_mut() = None);
        // 只提示一次（与 macOS IOKit 失败提示同一策略）
        static MISSED: AtomicBool = AtomicBool::new(false);
        if !MISSED.swap(true, Ordering::SeqCst) {
            eprintln!("[statbar] 全盘 IO 统计（NtQuerySystemInformation）失败，磁盘速率显示为 0");
        }
        return (0.0, 0.0);
    };
    let prev = DISK_IO_PREV.with(|c| c.borrow_mut().replace((read, write, now)));
    let Some((pr, pw, t0)) = prev else {
        return (0.0, 0.0);
    };
    let dt = now.duration_since(t0).as_secs_f64().max(0.001);
    (
        read.saturating_sub(pr) as f64 / dt,
        write.saturating_sub(pw) as f64 / dt,
    )
}

/// 每进程累计 IO（字节）：GetProcessIoCounters 的 IO_COUNTERS 口径
/// （ReadTransferCount/WriteTransferCount 含网络收发字节，比 macOS 纯磁盘口径略宽）
///
/// SAFETY: 仅在主线程调用（与采样定时器同线程），pid 由 sysinfo 进程表提供
pub(crate) unsafe fn proc_disk_io(pid: u32) -> Option<(u64, u64)> {
    let handle: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
    let mut io = IO_COUNTERS::default();
    let ok = GetProcessIoCounters(handle, &mut io).is_ok();
    let _ = CloseHandle(handle);
    ok.then(|| (io.ReadTransferCount as u64, io.WriteTransferCount as u64))
}

/// Windows 无每进程网速的轻量来源（需 ETW），网络明细由 sampler 直接用网卡速率填充
pub(crate) fn ensure_net_monitor() {}

thread_local! {
    /// 每核上一轮基线（busy 累计 / total 累计），差分出每核忙碌占比
    static CORE_TICKS_PREV: RefCell<Option<Vec<(u64, u64)>>> = const { RefCell::new(None) };
}

/// 交换空间：Windows 的页面文件口径与 macOS 不等价且难以准确拆分，本版不显示（None）。
/// 内存压力：GetPerformanceInfo 的提交余量（CommitTotal / CommitLimit）。
pub(crate) fn mem_extra() -> MemExtra {
    let mut pi = PERFORMANCE_INFORMATION {
        cb: std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32,
        ..Default::default()
    };
    let pressure = unsafe { GetPerformanceInfo(&mut pi, pi.cb) }
        .ok()
        .and_then(|_| {
            let page = pi.PageSize as u64;
            super::pressure_from_commit(pi.CommitTotal as u64 * page, pi.CommitLimit as u64 * page)
        });
    MemExtra {
        pressure,
        ..Default::default()
    }
}

/// Windows 无 NSProcessInfo 热压力等价物，不显示
pub(crate) fn thermal_state() -> Option<super::ThermalState> {
    None
}

/// 每核忙碌占比（%）：NtQuerySystemInformation(SystemProcessorPerformanceInformation)。
/// 每核条目 48 字节：IdleTime / KernelTime（含空闲）/ UserTime，偏移 0 / 8 / 16。
/// 首轮无基线返回空。
pub(crate) fn per_core_split() -> Vec<f32> {
    const ENTRY: usize = 48;
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let mut buf = vec![0u8; cores * ENTRY];
    let mut ret: u32 = 0;
    let status = unsafe {
        NtQuerySystemInformation(
            SystemProcessorPerformanceInformation,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
            &mut ret,
        )
    };
    if status.0 != 0 {
        return Vec::new();
    }
    let cur: Vec<(u64, u64)> = buf
        .chunks_exact(ENTRY)
        .map(|e| {
            let rd = |off: usize| u64::from_le_bytes(e[off..off + 8].try_into().unwrap());
            let (idle, kernel, user) = (rd(0), rd(8), rd(16));
            // 内核时间含空闲：忙碌 = 内核 + 用户 − 空闲
            (user + kernel - idle, user + kernel)
        })
        .collect();
    let prev = CORE_TICKS_PREV.with(|c| c.borrow_mut().replace(cur.clone()));
    let Some(prev) = prev.filter(|p| p.len() == cur.len()) else {
        return Vec::new();
    };
    cur.iter()
        .zip(prev.iter())
        .map(|(c, p)| super::busy_pct(c.0.saturating_sub(p.0), c.1.saturating_sub(p.1)))
        .collect()
}
