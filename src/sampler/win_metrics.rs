//! Windows 专属数据源：
//! - GetSystemTimes：CPU tick 差分（内核时间含空闲，系统态 = 内核 − 空闲）
//! - GlobalMemoryStatusEx + GetPerformanceInfo：内存分类（内核非分页/提交/分页池/可用）
//!   与提交余量内存压力（同一次 GetPerformanceInfo 调用）
//! - NtQuerySystemInformation(SystemProcessInformation)：单次内核查询同时汇总全盘
//!   累计 IO 字节与每进程累计 IO 字节（差分出速率；含网络收发字节，口径比 macOS 的
//!   纯磁盘略宽）
//! - 每进程网速无轻量来源（需 ETW，常驻开销过大）→ 网络明细由 sampler 用
//!   sysinfo 网卡速率填充

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use windows::Wdk::System::SystemInformation::{
    NtQuerySystemInformation, SystemProcessInformation, SystemProcessorPerformanceInformation,
};
use windows::Win32::Foundation::{FILETIME, NTSTATUS};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::ProcessStatus::{GetPerformanceInfo, PERFORMANCE_INFORMATION};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{
    GetActiveProcessorCount, GetSystemTimes, ALL_PROCESSOR_GROUPS,
};

use super::{MemExtra, VmMemory};

const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004u32 as i32;
/// SYSTEM_PROCESS_INFORMATION 的系统进程查询缓冲区初始大小 / 上限
const IO_BUF_INIT: usize = 1 << 20;
const IO_BUF_MAX: usize = 1 << 24;
/// 同一次采样 tick 内共享 IO 查询结果的缓存有效期（tick 间隔 2s，两次读取间隔微秒级）
const PROC_IO_TTL: Duration = Duration::from_millis(500);
/// SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION 单条大小（x64）
const PERF_ENTRY: usize = 48;

thread_local! {
    /// 上一轮 CPU tick 基线（user / kernel / idle），差分出用户态与系统态占比
    static CPU_TICKS_PREV: RefCell<Option<[u64; 3]>> = const { RefCell::new(None) };
    /// 上一轮磁盘读写累计基线（累计字节数 + 采样时刻），差分出读写速率
    static DISK_IO_PREV: RefCell<Option<(u64, u64, Instant)>> = const { RefCell::new(None) };
    /// 复用的 SystemProcessInformation 查询缓冲区（保留容量，首次按需扩容，不每轮分配）
    static PROC_IO_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// 同 tick 共享的 IO 查询结果缓存（全盘汇总 + 每进程 IO 只查一次内核）
    static PROC_IO_CACHE: RefCell<Option<(Instant, Rc<ProcessIo>)>> = const { RefCell::new(None) };
    /// 复用的每核性能查询缓冲区
    static CORE_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// 每核上一轮基线（忙碌累计 / 总累计），差分出每核忙碌占比
    static CORE_TICKS_PREV: RefCell<Option<Vec<(u64, u64)>>> = const { RefCell::new(None) };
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
///
/// 同时用同一次 `GetPerformanceInfo` 的提交总量/上限算出内存压力，合并两次系统调用为一次。
pub(crate) fn vm_and_extra(_total_bytes: u64) -> (VmMemory, MemExtra) {
    let mut m = VmMemory::default();
    let mut extra = MemExtra::default();
    unsafe {
        let mut ms = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        if GlobalMemoryStatusEx(&mut ms).is_ok() {
            m.avail = ms.ullAvailPhys as u64;
        }

        let mut pi = PERFORMANCE_INFORMATION {
            cb: std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32,
            ..Default::default()
        };
        if GetPerformanceInfo(&mut pi, pi.cb).is_err() {
            return (m, extra);
        }
        let page = pi.PageSize as u64;
        m.wired = pi.KernelNonpaged as u64 * page;
        m.compressed = pi.KernelPaged as u64 * page;
        m.active = pi.CommitTotal.saturating_sub(pi.KernelPaged) as u64 * page;
        // 交换空间：Windows 页面文件口径与 macOS 不等价且难以准确拆分，不显示（None）
        extra.pressure =
            super::pressure_from_commit(pi.CommitTotal as u64 * page, pi.CommitLimit as u64 * page);
    }
    (m, extra)
}

// ---------- 全盘 + 每进程累计 IO：单次 NtQuerySystemInformation 解析 ----------

/// x64 `SYSTEM_PROCESS_INFORMATION` 的镜像布局（仅用于编译期偏移断言）。
/// 内核结构的真实字段顺序与 ntddk / phnt 的 x64 布局一致；windows crate 未导出该结构，
/// 因此用镜像结构 + `offset_of!` 静态断言锁定偏移，防止再次写错字段。
#[repr(C)]
struct UnicodeStringLayout {
    length: u16,
    maximum_length: u16,
    buffer: *const u16,
}

#[repr(C)]
struct SystemProcessInfoLayout {
    next_entry_offset: u32,
    number_of_threads: u32,
    working_set_private_size: i64,
    hard_fault_count: u32,
    number_of_threads_high_watermark: u32,
    cycle_time: u64,
    create_time: i64,
    user_time: i64,
    kernel_time: i64,
    image_name: UnicodeStringLayout,
    base_priority: i32,
    unique_process_id: usize,
    inherited_from_unique_process_id: usize,
    handle_count: u32,
    session_id: u32,
    unique_process_key: usize,
    peak_virtual_size: usize,
    virtual_size: usize,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
    private_page_count: usize,
    read_operation_count: i64,
    write_operation_count: i64,
    other_operation_count: i64,
    read_transfer_count: i64,
    write_transfer_count: i64,
    other_transfer_count: i64,
}

// 编译期检查：x64 Win10/11 固定偏移（操作次数在 0xD0/0xD8，字节数在 0xE8/0xF0）
const _: () = {
    assert!(
        std::mem::size_of::<usize>() == 8,
        "SYSTEM_PROCESS_INFORMATION 偏移断言仅适用于 64 位 Windows"
    );
    assert!(std::mem::offset_of!(SystemProcessInfoLayout, unique_process_id) == 0x50);
    assert!(std::mem::offset_of!(SystemProcessInfoLayout, read_operation_count) == 0xD0);
    assert!(std::mem::offset_of!(SystemProcessInfoLayout, write_operation_count) == 0xD8);
    assert!(std::mem::offset_of!(SystemProcessInfoLayout, other_operation_count) == 0xE0);
    assert!(std::mem::offset_of!(SystemProcessInfoLayout, read_transfer_count) == 0xE8);
    assert!(std::mem::offset_of!(SystemProcessInfoLayout, write_transfer_count) == 0xF0);
    assert!(std::mem::offset_of!(SystemProcessInfoLayout, other_transfer_count) == 0xF8);
    assert!(std::mem::size_of::<SystemProcessInfoLayout>() == 0x100);
};

/// 单条记录固定头部长度（到 OtherTransferCount 结束）
const ENTRY_HEAD: usize = std::mem::size_of::<SystemProcessInfoLayout>();
/// 进程 pid（HANDLE）偏移
const OFF_PID: usize = std::mem::offset_of!(SystemProcessInfoLayout, unique_process_id);
/// 累计读取字节数（ReadTransferCount）偏移
const OFF_READ: usize = std::mem::offset_of!(SystemProcessInfoLayout, read_transfer_count);
/// 累计写入字节数（WriteTransferCount）偏移
const OFF_WRITE: usize = std::mem::offset_of!(SystemProcessInfoLayout, write_transfer_count);

/// 一次查询解析出的全盘汇总与每进程累计 IO（单位：字节）
pub(crate) struct ProcessIo {
    /// 全盘累计（所有进程读写字节之和）
    pub total: (u64, u64),
    /// pid → (累计读取字节, 累计写入字节)
    pub per_pid: HashMap<u32, (u64, u64)>,
}

/// 解析一次 `SystemProcessInformation` 缓冲区，同时产出全盘汇总与每进程 IO。
/// 链表或布局异常（偏移越界 / 越界偏移）时返回 None，绝不越界读。
fn parse_process_io(buf: &[u8]) -> Option<ProcessIo> {
    let len = buf.len();
    let mut off = 0usize;
    let (mut read, mut write) = (0u64, 0u64);
    let mut per_pid: HashMap<u32, (u64, u64)> = HashMap::new();
    loop {
        // 边界校验：每条记录至少要能容下固定头部（0x100 字节）
        if off.checked_add(ENTRY_HEAD)? > len {
            return None;
        }
        let u32_at = |at: usize| -> u32 {
            u32::from_le_bytes(buf[at..at + 4].try_into().expect("已校验边界"))
        };
        let u64_at = |at: usize| -> u64 {
            u64::from_le_bytes(buf[at..at + 8].try_into().expect("已校验边界"))
        };
        let i64_at = |at: usize| -> i64 {
            i64::from_le_bytes(buf[at..at + 8].try_into().expect("已校验边界"))
        };
        let next = u32_at(off) as usize;
        // HANDLE 是 8 字节指针值，Windows PID 只占低 32 位
        let pid = u64_at(off + OFF_PID) as u32;
        // 字节数取 ReadTransferCount / WriteTransferCount（不是 0xD0/0xD8 的操作次数）
        let r = i64_at(off + OFF_READ).max(0) as u64;
        let w = i64_at(off + OFF_WRITE).max(0) as u64;
        read = read.saturating_add(r);
        write = write.saturating_add(w);
        per_pid.insert(pid, (r, w));
        if next == 0 {
            break;
        }
        off = off.checked_add(next)?;
        if off >= len {
            return None; // 链表越过缓冲区：布局异常
        }
    }
    Some(ProcessIo {
        total: (read, write),
        per_pid,
    })
}

/// 查询一次 SystemProcessInformation 并复用线程本地缓冲区（不每轮分配）
fn query_process_io() -> Option<ProcessIo> {
    PROC_IO_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        if buf.len() < IO_BUF_INIT {
            buf.resize(IO_BUF_INIT, 0);
        }
        loop {
            let mut ret: u32 = 0;
            // SAFETY: buf 可写且其长度作为查询上限传入；内核最多写入 buf.len() 字节
            let status: NTSTATUS = unsafe {
                NtQuerySystemInformation(
                    SystemProcessInformation,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut ret,
                )
            };
            if status.0 == 0 {
                return parse_process_io(&buf);
            }
            if status.0 != STATUS_INFO_LENGTH_MISMATCH {
                return None;
            }
            let want = (ret as usize).max(buf.len().saturating_mul(2));
            if want > IO_BUF_MAX || want <= buf.len() {
                return None;
            }
            buf.resize(want, 0); // 保留容量按需扩容，后续轮次不再分配
        }
    })
}

/// 当前 tick 共享的全盘 + 每进程 IO 快照（一次内核查询同时服务磁盘速率与磁盘明细）
pub(crate) fn process_io() -> Option<Rc<ProcessIo>> {
    PROC_IO_CACHE.with(|cell| {
        let mut slot = cell.borrow_mut();
        if let Some((at, io)) = slot.as_ref() {
            if at.elapsed() < PROC_IO_TTL {
                return Some(Rc::clone(io));
            }
        }
        let io = Rc::new(query_process_io()?);
        *slot = Some((Instant::now(), Rc::clone(&io)));
        Some(io)
    })
}

/// 磁盘读写字节数：全盘 IO 累计（ReadTransferCount / WriteTransferCount 之和）
fn disk_io_bytes() -> Option<(u64, u64)> {
    process_io().map(|io| io.total)
}

/// 磁盘读 / 写速率（B/s）：累计字节差分 / 实测采样间隔；首轮无基线为 0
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

/// Windows 无每进程网速的轻量来源（需 ETW），网络明细由 sampler 直接用网卡速率填充
pub(crate) fn ensure_net_monitor() {}

/// Windows 无 NSProcessInfo 热压力等价物，不显示
pub(crate) fn thermal_state() -> Option<super::ThermalState> {
    None
}

/// 由 `SYSTEM_POWER_STATUS` 原始字段换算电源状态（纯函数，便于单测）：
/// BatteryFlag 128（无系统电池）/ 255（未知）→ None；BatteryLifePercent 255 → percent None。
fn power_from_raw(ac_line: u8, battery_flag: u8, life_percent: u8) -> Option<super::PowerStatus> {
    if battery_flag == 128 || battery_flag == 255 {
        return None;
    }
    let percent = if life_percent <= 100 {
        Some(life_percent as f32)
    } else {
        None
    };
    Some(super::PowerStatus {
        percent,
        charging: battery_flag & 8 != 0,
        on_ac: ac_line == 1,
    })
}

/// 电池 / 电源状态（GetSystemPowerStatus，一次系统调用，调用方按 10s 缓存）
pub(crate) fn power_status() -> Option<super::PowerStatus> {
    let mut st = SYSTEM_POWER_STATUS::default();
    // SAFETY: 传入有效的输出结构指针
    unsafe { GetSystemPowerStatus(&mut st) }.ok()?;
    power_from_raw(st.ACLineStatus, st.BatteryFlag, st.BatteryLifePercent)
}

/// 每核忙碌占比（%）：NtQuerySystemInformation(SystemProcessorPerformanceInformation)。
/// 每核条目 48 字节：IdleTime / KernelTime（含空闲）/ UserTime，偏移 0 / 8 / 16。
/// 核数用 GetActiveProcessorCount(ALL_PROCESSOR_GROUPS)（覆盖 >64 核的全部处理器组，
/// 不受当前进程亲和性限制）；遇 STATUS_INFO_LENGTH_MISMATCH 扩容重试。首轮无基线返回空。
pub(crate) fn per_core_split() -> Vec<f32> {
    // SAFETY: 只查询系统处理器数量；返回 0 时回退到可用并行度
    let active = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) } as usize;
    let cores = if active == 0 {
        std::thread::available_parallelism().map_or(1, |n| n.get())
    } else {
        active
    };
    let cur: Vec<(u64, u64)> = CORE_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        let want = cores.saturating_mul(PERF_ENTRY).max(PERF_ENTRY);
        if buf.len() != want {
            buf.resize(want, 0); // 缩小时保留容量，不释放
        }
        loop {
            let mut ret: u32 = 0;
            // SAFETY: buf 可写且长度作为上限传入
            let status = unsafe {
                NtQuerySystemInformation(
                    SystemProcessorPerformanceInformation,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut ret,
                )
            };
            if status.0 == 0 {
                let count = if (ret as usize) >= PERF_ENTRY {
                    (ret as usize / PERF_ENTRY).min(buf.len() / PERF_ENTRY)
                } else {
                    buf.len() / PERF_ENTRY
                };
                return buf[..count * PERF_ENTRY]
                    .chunks_exact(PERF_ENTRY)
                    .map(|e| {
                        let rd =
                            |off: usize| u64::from_le_bytes(e[off..off + 8].try_into().unwrap());
                        let (idle, kernel, user) = (rd(0), rd(8), rd(16));
                        // 内核时间含空闲：忙碌 = 用户 + (内核 − 空闲)，饱和减法避免异常读数下溢
                        (
                            user.saturating_add(kernel.saturating_sub(idle)),
                            user.saturating_add(kernel),
                        )
                    })
                    .collect();
            }
            if status.0 != STATUS_INFO_LENGTH_MISMATCH {
                return Vec::new();
            }
            let grown = (ret as usize).max(buf.len().saturating_mul(2));
            if grown > (1 << 20) || grown <= buf.len() {
                return Vec::new();
            }
            buf.resize(grown, 0);
        }
    });
    // 取出上一轮基线（不 clone），算完后再把本轮放回
    let prev = CORE_TICKS_PREV.with(|c| c.borrow_mut().take());
    let out = match prev.filter(|p| p.len() == cur.len()) {
        Some(prev) => cur
            .iter()
            .zip(prev.iter())
            .map(|(c, p)| super::busy_pct(c.0.saturating_sub(p.0), c.1.saturating_sub(p.1)))
            .collect(),
        None => Vec::new(),
    };
    CORE_TICKS_PREV.with(|c| *c.borrow_mut() = Some(cur));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造一条 x64 SYSTEM_PROCESS_INFORMATION 记录（只填偏移断言涉及的字段）
    fn record(next: u32, pid: u32, read: i64, write: i64) -> Vec<u8> {
        let mut rec = vec![0u8; ENTRY_HEAD];
        rec[0..4].copy_from_slice(&next.to_le_bytes());
        rec[OFF_PID..OFF_PID + 8].copy_from_slice(&(pid as u64).to_le_bytes());
        rec[OFF_READ..OFF_READ + 8].copy_from_slice(&read.to_le_bytes());
        rec[OFF_WRITE..OFF_WRITE + 8].copy_from_slice(&write.to_le_bytes());
        // 操作次数故意填极大值：确认字节数读的不是 0xD0/0xD8 处的操作次数
        let op = std::mem::offset_of!(SystemProcessInfoLayout, read_operation_count);
        rec[op..op + 8].copy_from_slice(&i64::MAX.to_le_bytes());
        let op = std::mem::offset_of!(SystemProcessInfoLayout, write_operation_count);
        rec[op..op + 8].copy_from_slice(&i64::MAX.to_le_bytes());
        rec
    }

    #[test]
    fn parse_process_io_reads_transfer_counts_not_operation_counts() {
        let mut buf = record(ENTRY_HEAD as u32, 42, 100, 200);
        buf.extend(record(0, 43, 1, 2));
        let io = parse_process_io(&buf).expect("合法链表应能解析");
        assert_eq!(io.total, (101, 202));
        assert_eq!(io.per_pid.get(&42), Some(&(100, 200)));
        assert_eq!(io.per_pid.get(&43), Some(&(1, 2)));
    }

    #[test]
    fn power_status_maps_battery_and_ac_fields() {
        let p = power_from_raw(1, 8, 80).expect("有电池应返回 Some");
        assert!(p.on_ac);
        assert!(p.charging);
        assert_eq!(p.percent, Some(80.0));

        let p = power_from_raw(0, 0, 55).expect("有电池应返回 Some");
        assert!(!p.on_ac);
        assert!(!p.charging);
        assert_eq!(p.percent, Some(55.0));

        // BatteryLifePercent 255（未知）不编造 0
        let p = power_from_raw(1, 0, 255).unwrap();
        assert_eq!(p.percent, None);

        // 无电池 / 未知状态 → None
        assert!(power_from_raw(1, 128, 100).is_none());
        assert!(power_from_raw(1, 255, 100).is_none());
    }

    #[test]
    fn parse_process_io_rejects_truncated_or_out_of_bounds_chain() {
        let one = record(0, 1, 5, 6);
        assert!(parse_process_io(&one[..ENTRY_HEAD - 1]).is_none());
        // NextEntryOffset 越过缓冲区长度：防御性拒绝，不越界读
        let bad = record(ENTRY_HEAD as u32, 1, 5, 6);
        assert!(parse_process_io(&bad).is_none());
    }
}
