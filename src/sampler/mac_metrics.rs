//! macOS 专属数据源（自 sampler.rs 原样迁入，逻辑不变）：
//! - host_statistics64：CPU tick 差分 + VM 分类内存（联动/活跃/已压缩/可用）
//! - IOKit 块设备驱动注册表：全盘累计读写字节（差分出速率）
//! - proc_pid_rusage：每进程累计磁盘 IO（差分出速率）
//! - nettop 子进程：每进程网络速率（后台监视线程）

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::CStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use objc2_core_foundation::{CFDictionary, CFNumber, CFNumberType, CFString};

use super::{MemExtra, NetStat, VmMemory, ACTIVE, NET_STATS};
use crate::fmt::fmt_speed;

/// 上一轮 CPU tick 基线（user / system / idle / nice），差分出用户态与系统态占比
thread_local! {
    static CPU_TICKS_PREV: RefCell<Option<[u64; 4]>> = const { RefCell::new(None) };
    /// 上一轮磁盘读写累计基线（自启动以来的总字节数 + 采样时刻），差分出读写速率
    static DISK_IO_PREV: RefCell<Option<(u64, u64, Instant)>> = const { RefCell::new(None) };
}

/// host_statistics64 取 CPU tick，与上一轮差分出 (用户态%, 系统态%)。
/// nice 属用户发起的低优先级时间，并入用户态（与系统活动监视器口径一致）。
/// 首轮无基线返回 (0.0, 0.0)，与进程明细的热身逻辑一致。
#[allow(deprecated)] // libc 的 mach_host_self 标记废弃，项目既有采样同样如此
pub(crate) fn cpu_usage_split() -> (f32, f32) {
    unsafe {
        let port = libc::mach_host_self();
        let mut count: u32 = libc::HOST_CPU_LOAD_INFO_COUNT;
        let mut stat = std::mem::zeroed::<libc::host_cpu_load_info>();
        if libc::host_statistics64(
            port,
            libc::HOST_CPU_LOAD_INFO,
            &mut stat as *mut libc::host_cpu_load_info as *mut _,
            &mut count,
        ) != libc::KERN_SUCCESS
        {
            return (0.0, 0.0);
        }
        let ticks: [u64; 4] = stat.cpu_ticks.map(|t| t as u64);
        let Some(prev) = CPU_TICKS_PREV.with(|c| c.borrow_mut().replace(ticks)) else {
            return (0.0, 0.0);
        };
        let d = |i: usize| ticks[i].saturating_sub(prev[i]);
        let (user, sys, idle, nice) = (d(0), d(1), d(2), d(3));
        super::cpu_split_pct(user + nice, sys, idle)
    }
}

/// macOS VM 分类内存（字节）：联动 / 活跃 / 已压缩 / 实际可用
#[allow(deprecated)]
pub(crate) fn vm_memory(total_bytes: u64) -> VmMemory {
    let mut m = VmMemory::default();
    unsafe {
        let port = libc::mach_host_self();
        let mut count: u32 = libc::HOST_VM_INFO64_COUNT as _;
        let mut stat = std::mem::zeroed::<libc::vm_statistics64>();
        if libc::host_statistics64(
            port,
            libc::HOST_VM_INFO64,
            &mut stat as *mut libc::vm_statistics64 as *mut _,
            &mut count,
        ) == libc::KERN_SUCCESS
        {
            let page = libc::sysconf(libc::_SC_PAGESIZE) as u64;
            m.wired = stat.wire_count as u64 * page;
            m.active = stat.active_count as u64 * page;
            m.compressed = stat.compressor_page_count as u64 * page;
            // 可用 = 总量 − 前三类（剩余量；sysinfo 的 available 公式在重压缩时饱和为 0，不适合分段展示）
            m.avail = total_bytes
                .saturating_sub(m.wired)
                .saturating_sub(m.active)
                .saturating_sub(m.compressed);
        }
    }
    m
}

// ---------- 磁盘读写：IOKit 块设备驱动注册表统计 ----------

// IOKit 的 C 接口不在 objc2 绑定内（同 CGBitmapContextCreate 的处理），extern shim 声明
#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOServiceMatching(className: *const std::os::raw::c_char) -> *mut std::os::raw::c_void;
    fn IOServiceGetMatchingServices(
        main_port: libc::mach_port_t,
        matching: *mut std::os::raw::c_void,
        existing: *mut libc::mach_port_t,
    ) -> libc::kern_return_t;
    fn IOIteratorNext(iterator: libc::mach_port_t) -> libc::mach_port_t;
    fn IORegistryEntryCreateCFProperties(
        entry: libc::mach_port_t,
        properties: *mut *mut std::os::raw::c_void,
        allocator: *mut std::os::raw::c_void,
        options: libc::c_uint,
    ) -> libc::kern_return_t;
    fn IOObjectRelease(object: libc::mach_port_t) -> libc::kern_return_t;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *mut std::os::raw::c_void);
}

/// 聚合一类块设备驱动的累计读写字节数（自系统启动以来）；无匹配设备返回 None
unsafe fn disk_io_bytes_for(class: &CStr) -> Option<(u64, u64)> {
    let matching = IOServiceMatching(class.as_ptr());
    if matching.is_null() {
        return None;
    }
    let mut iter: libc::mach_port_t = 0;
    if IOServiceGetMatchingServices(0, matching, &mut iter) != libc::KERN_SUCCESS {
        return None;
    }
    let (mut read, mut write) = (0u64, 0u64);
    let mut found = false;
    loop {
        let obj = IOIteratorNext(iter);
        if obj == 0 {
            break;
        }
        found = true;
        let mut props: *mut std::os::raw::c_void = std::ptr::null_mut();
        if IORegistryEntryCreateCFProperties(obj, &mut props, std::ptr::null_mut(), 0)
            == libc::KERN_SUCCESS
            && !props.is_null()
        {
            let dict = &*(props as *const CFDictionary);
            let stats_key = CFString::from_str("Statistics");
            let stats = dict.value(&*stats_key as *const CFString as *const _);
            if !stats.is_null() {
                let stats = &*(stats as *const CFDictionary);
                for (key, total) in [("Bytes (Read)", &mut read), ("Bytes (Write)", &mut write)] {
                    let k = CFString::from_str(key);
                    let num = stats.value(&*k as *const CFString as *const _);
                    if !num.is_null() {
                        let mut v: u64 = 0;
                        let num = &*(num as *const CFNumber);
                        if num.value(CFNumberType::SInt64Type, &mut v as *mut u64 as *mut _) {
                            *total += v;
                        }
                    }
                }
            }
            CFRelease(props);
        }
        IOObjectRelease(obj);
    }
    IOObjectRelease(iter);
    found.then_some((read, write))
}

/// 磁盘读写字节数：先查传统块设备驱动，找不到再查 NVMe 驱动
/// （两类分开查询避免同一块盘被继承匹配重复统计）
fn disk_io_bytes() -> Option<(u64, u64)> {
    unsafe {
        disk_io_bytes_for(c"IOBlockStorageDriver")
            .or_else(|| disk_io_bytes_for(c"IONVMeBlockStorageDriver"))
    }
}

/// 磁盘读 / 写速率（B/s）：注册表累计字节差分 / 采样间隔；首轮无基线为 0
pub(crate) fn disk_rates() -> (f64, f64) {
    static MISSED: AtomicBool = AtomicBool::new(false);
    let now = Instant::now();
    let Some((read, write)) = disk_io_bytes() else {
        DISK_IO_PREV.with(|c| *c.borrow_mut() = None);
        if !MISSED.swap(true, Ordering::SeqCst) {
            eprintln!("[statbar] IOKit 未找到块设备驱动读写统计，磁盘速率显示为 0");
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

/// 每进程累计磁盘 IO（字节）：proc_pid_rusage 的 RUSAGE_INFO_V2 口径（仅磁盘，不含网络）
///
/// SAFETY: 仅在主线程调用（与采样定时器同线程），pid 由 sysinfo 进程表提供
pub(crate) unsafe fn proc_disk_io(pid: u32) -> Option<(u64, u64)> {
    let mut info: libc::rusage_info_v2 = std::mem::zeroed();
    if libc::proc_pid_rusage(
        pid as libc::c_int,
        libc::RUSAGE_INFO_V2,
        &mut info as *mut libc::rusage_info_v2 as *mut libc::rusage_info_t,
    ) == 0
    {
        Some((info.ri_diskio_bytesread, info.ri_diskio_byteswritten))
    } else {
        None
    }
}

// ---------- 网络详情：nettop 后台监视线程 ----------

/// nettop 上一轮快照（进程键 → 累计收发字节）
static NET_PREV: Mutex<Option<(Instant, HashMap<String, (u64, u64)>)>> = Mutex::new(None);

/// 网络详情打开时确保监视线程在跑（nettop 子进程轮询 + 差分出每进程速率）
pub(crate) fn ensure_net_monitor() {
    if super::NET_MON_ON.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        loop {
            if !super::NET_MON_ON.load(Ordering::SeqCst)
                || ACTIVE.lock().unwrap().unwrap_or(255) != 2
            {
                break;
            }
            let out = std::process::Command::new("nettop")
                .args(["-P", "-L", "1", "-n", "-J", "bytes_in,bytes_out"])
                .output();
            let Ok(out) = out else { break };

            // 解析 CSV：进程.pid, bytes_in, bytes_out
            let text = String::from_utf8_lossy(&out.stdout);
            let mut cur: HashMap<String, (u64, u64)> = HashMap::new();
            for line in text.lines() {
                let parts: Vec<&str> = line.split(',').collect();
                if parts.len() >= 3 && !parts[0].is_empty() {
                    let bin: u64 = parts[1].parse().unwrap_or(0);
                    let bout: u64 = parts[2].parse().unwrap_or(0);
                    cur.insert(parts[0].to_string(), (bin, bout));
                }
            }

            let now = Instant::now();
            let prev = std::mem::take(&mut *NET_PREV.lock().unwrap());
            let mut rows: Vec<(String, u32, String, f64)> = Vec::new();
            if let Some((t0, prev_map)) = prev {
                let dt = t0.elapsed().as_secs_f64().max(0.001);
                for (key, (bin, bout)) in &cur {
                    let Some((pin, pout)) = prev_map.get(key) else {
                        continue;
                    };
                    let rin = bin.saturating_sub(*pin);
                    let rout = bout.saturating_sub(*pout);
                    if rin == 0 && rout == 0 {
                        continue;
                    }
                    let (name, pid) = split_key(key);
                    if name == "statbar" {
                        continue;
                    }
                    rows.push((
                        truncate_name(name, 30),
                        pid,
                        format!(
                            "↓{} ↑{}",
                            fmt_speed(rin as f64 / dt),
                            fmt_speed(rout as f64 / dt)
                        ),
                        rin as f64 + rout as f64,
                    ));
                }
                rows.sort_by(|a, b| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal));
            }
            // 本轮快照成为下一轮基线；速率发布到 NET_STATS（图标由主线程 tick 挂载）
            *NET_PREV.lock().unwrap() = Some((now, cur));
            *NET_STATS.lock().unwrap() = rows
                .into_iter()
                .take(50)
                .map(|(name, pid, text, _)| NetStat { name, pid, text })
                .collect();

            std::thread::sleep(Duration::from_secs(2));
        }
        super::NET_MON_ON.store(false, Ordering::SeqCst);
    });
}

/// nettop 进程键 "name.pid" → (name, pid)
fn split_key(key: &str) -> (String, u32) {
    match key.rsplit_once('.') {
        Some((n, p)) => (n.to_string(), p.parse().unwrap_or(0)),
        None => (key.to_string(), 0),
    }
}

/// 长名称截断（超出宽度限制时省略号收尾）
fn truncate_name(name: String, max: usize) -> String {
    if name.chars().count() > max {
        format!("{}…", name.chars().take(max - 1).collect::<String>())
    } else {
        name
    }
}

// ---------- 交换空间 / 内存压力 / 热压力 / 每核利用率 ----------

// 每核上一轮 tick 基线（user / system / idle / nice），差分出每核忙碌占比
thread_local! {
    static CORE_TICKS_PREV: RefCell<Option<Vec<[u32; 4]>>> = const { RefCell::new(None) };
}

/// 读取 sysctl 整数值（kern.* 等），失败返回 None
fn sysctl_i32(name: &CStr) -> Option<i32> {
    let mut v: i32 = 0;
    let mut len = std::mem::size_of::<i32>();
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            &mut v as *mut i32 as *mut _,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0).then_some(v)
}

/// 交换空间（vm.swapusage）与内核内存压力（kern.memorystatus_vm_pressure_level）
pub(crate) fn mem_extra() -> MemExtra {
    let mut m = MemExtra {
        pressure: sysctl_i32(c"kern.memorystatus_vm_pressure_level")
            .and_then(super::pressure_from_kernel_level),
        ..Default::default()
    };
    let mut xsw: libc::xsw_usage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::xsw_usage>();
    let rc = unsafe {
        libc::sysctlbyname(
            c"vm.swapusage".as_ptr(),
            &mut xsw as *mut libc::xsw_usage as *mut _,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 {
        m.swap_total = Some(xsw.xsu_total);
        m.swap_used = Some(xsw.xsu_used);
    }
    m
}

/// 热压力等级（NSProcessInfo.thermalState，免权限，一次调用）
pub(crate) fn thermal_state() -> Option<super::ThermalState> {
    use super::ThermalState;
    use objc2_foundation::NSProcessInfo;
    // NSProcessInfoThermalState: 0 Nominal / 1 Fair / 2 Serious / 3 Critical
    Some(match NSProcessInfo::processInfo().thermalState().0 {
        0 => ThermalState::Nominal,
        1 => ThermalState::Fair,
        2 => ThermalState::Serious,
        3 => ThermalState::Critical,
        _ => return None,
    })
}

/// 每核忙碌占比（%）：host_processor_info(PROCESSOR_CPU_LOAD_INFO) 的累计 tick 差分。
/// 与总使用率同为内核 tick 计数器，口径一致。首轮无基线返回空。
///
/// SAFETY: 返回的数组由内核分配，读完即 vm_deallocate 归还
#[allow(deprecated)]
pub(crate) fn per_core_split() -> Vec<f32> {
    unsafe {
        let mut cpu_count: u32 = 0;
        let mut info: *mut i32 = std::ptr::null_mut();
        let mut info_cnt: u32 = 0;
        if libc::host_processor_info(
            libc::mach_host_self(),
            libc::PROCESSOR_CPU_LOAD_INFO,
            &mut cpu_count,
            &mut info as *mut *mut i32 as *mut _,
            &mut info_cnt,
        ) != libc::KERN_SUCCESS
        {
            return Vec::new();
        }
        let raw = std::slice::from_raw_parts(info, info_cnt as usize);
        let ticks: Vec<[u32; 4]> = raw
            .chunks_exact(4)
            .map(|c| [c[0] as u32, c[1] as u32, c[2] as u32, c[3] as u32])
            .collect();
        libc::vm_deallocate(
            libc::mach_task_self(),
            info as libc::vm_address_t,
            info_cnt as usize * std::mem::size_of::<i32>(),
        );

        let prev = CORE_TICKS_PREV.with(|c| c.borrow_mut().replace(ticks.clone()));
        let Some(prev) = prev.filter(|p| p.len() == ticks.len()) else {
            return Vec::new();
        };
        ticks
            .iter()
            .zip(prev.iter())
            .map(|(t, p)| {
                // CPU_STATE_USER=0 / SYSTEM=1 / IDLE=2 / NICE=3；计数器为 u32 可回绕，用 wrapping 差分
                let d = |i: usize| t[i].wrapping_sub(p[i]) as u64;
                let busy = d(0) + d(1) + d(3);
                super::busy_pct(busy, busy + d(2))
            })
            .collect()
    }
}
