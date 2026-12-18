//! macOS 专属数据源：
//! - host_statistics64：CPU tick 差分 + VM 分类内存（联动/活跃/已压缩/可用）
//! - IOKit 块设备驱动注册表：全盘累计读写字节（差分出速率）
//! - proc_pid_rusage：每进程累计磁盘 IO（差分出速率）
//! - nettop 长生命周期子进程：每进程网络速率（后台监视线程，流式差分）

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::CStr;
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use objc2_core_foundation::{CFDictionary, CFNumber, CFNumberType, CFRetained, CFString};

use super::{MemExtra, NetAdapterRow, NetStat, PowerStatus, VmMemory, NET_STATS};
use crate::fmt::fmt_speed;

// mach_port_deallocate 不在 libc 绑定里，按 extern shim 声明（同 IOKit 的其他用法）
extern "C" {
    fn mach_port_deallocate(
        task: libc::mach_port_t,
        name: libc::mach_port_t,
    ) -> libc::kern_return_t;
}

/// 本线程缓存的 host port（`mach_host_self()` 每次调用都会新增一个 send right，
/// 以前每轮 tick 调 3 次且从不释放 = 持续泄漏）。缓存后在采样线程结束时 deallocate。
struct HostPort(libc::mach_port_t);

impl HostPort {
    fn new() -> Self {
        #[allow(deprecated)] // libc 的 mach_host_self 标记废弃，但仍是在用的系统接口
        let port = unsafe { libc::mach_host_self() };
        Self(port)
    }
}

impl Drop for HostPort {
    fn drop(&mut self) {
        if self.0 != 0 {
            #[allow(deprecated)]
            // SAFETY: 释放本线程持有的 host send right；mach_task_self 是特殊端口不可释放
            unsafe {
                mach_port_deallocate(libc::mach_task_self(), self.0);
            }
        }
    }
}

thread_local! {
    static HOST_PORT: HostPort = HostPort::new();
    /// 上一轮 CPU tick 基线（user / system / idle / nice），差分出用户态与系统态占比
    static CPU_TICKS_PREV: RefCell<Option<[u64; 4]>> = const { RefCell::new(None) };
    /// 上一轮磁盘读写累计基线（自启动以来的总字节数 + 采样时刻），差分出读写速率
    static DISK_IO_PREV: RefCell<Option<(u64, u64, Instant)>> = const { RefCell::new(None) };
    /// 缓存的磁盘属性 CFString 键（避免每轮每个设备反复创建 / 释放）
    static DISK_KEYS: RefCell<Option<DiskKeys>> = const { RefCell::new(None) };
    /// 每核采样双缓冲（原地交替复用，避免每轮 Vec 分配 + clone）
    static CORE_BUF: RefCell<CoreBuf> = RefCell::new(CoreBuf::default());
    /// 每网卡累计收发字节上一轮基线（接口名 → (rx, tx)）+ 采样时刻
    static NET_ADAPTER_PREV: RefCell<Option<(Instant, HashMap<String, (u64, u64)>)>> =
        const { RefCell::new(None) };
}

/// 当前线程的 host port（整轮采样共用同一个 send right）
fn host_port() -> libc::mach_port_t {
    HOST_PORT.with(|p| p.0)
}

/// 内存分页大小（进程生命周期内不变，只查一次）
fn page_size() -> u64 {
    static PAGE_SIZE: OnceLock<u64> = OnceLock::new();
    *PAGE_SIZE.get_or_init(|| {
        // SAFETY: sysconf(_SC_PAGESIZE) 只读系统常量
        unsafe { libc::sysconf(libc::_SC_PAGESIZE) as u64 }
    })
}

/// host_statistics64 取 CPU tick，与上一轮差分出 (用户态%, 系统态%)。
/// nice 属用户发起的低优先级时间，并入用户态（与系统活动监视器口径一致）。
/// 首轮无基线返回 (0.0, 0.0)，与进程明细的热身逻辑一致。
pub(crate) fn cpu_usage_split() -> (f32, f32) {
    unsafe {
        let mut count: u32 = libc::HOST_CPU_LOAD_INFO_COUNT;
        let mut stat = std::mem::zeroed::<libc::host_cpu_load_info>();
        if libc::host_statistics64(
            host_port(),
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
pub(crate) fn vm_memory(total_bytes: u64) -> VmMemory {
    let mut m = VmMemory::default();
    unsafe {
        let mut count: u32 = libc::HOST_VM_INFO64_COUNT as _;
        let mut stat = std::mem::zeroed::<libc::vm_statistics64>();
        if libc::host_statistics64(
            host_port(),
            libc::HOST_VM_INFO64,
            &mut stat as *mut libc::vm_statistics64 as *mut _,
            &mut count,
        ) == libc::KERN_SUCCESS
        {
            let page = page_size();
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

/// 内存分类 + 交换空间 / 内存压力（macOS 两者数据源不同，各自读取一次）
pub(crate) fn vm_and_extra(total_bytes: u64) -> (VmMemory, MemExtra) {
    (vm_memory(total_bytes), mem_extra())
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
    fn IORegistryEntryCreateCFProperty(
        entry: libc::mach_port_t,
        key: *const std::os::raw::c_void,
        allocator: *mut std::os::raw::c_void,
        options: libc::c_uint,
    ) -> *mut std::os::raw::c_void;
    fn IOObjectRelease(object: libc::mach_port_t) -> libc::kern_return_t;
    // 电池 / 电源状态（IOPowerSources，免权限；Copy 前缀返回对象需调用方 CFRelease）
    fn IOPSCopyPowerSourcesInfo() -> *mut std::os::raw::c_void;
    fn IOPSCopyPowerSourcesList(blob: *mut std::os::raw::c_void) -> *mut std::os::raw::c_void;
    fn IOPSGetPowerSourceDescription(
        blob: *mut std::os::raw::c_void,
        ps: *mut std::os::raw::c_void,
    ) -> *mut std::os::raw::c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *mut std::os::raw::c_void);
    fn CFGetTypeID(cf: *const std::os::raw::c_void) -> usize;
    // 与 thermal.rs 同一 CoreFoundation 函数签名（*mut c_void），避免跨模块 extern 声明冲突
    fn CFArrayGetCount(array: *mut std::os::raw::c_void) -> isize;
    fn CFArrayGetValueAtIndex(
        array: *mut std::os::raw::c_void,
        idx: isize,
    ) -> *mut std::os::raw::c_void;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(boolean: *const std::os::raw::c_void) -> u8;
    fn CFNumberGetTypeID() -> usize;
    fn CFStringGetTypeID() -> usize;
}

/// 磁盘统计用到的 CFString 键（每线程只创建一次，随线程退出释放）
struct DiskKeys {
    stats: CFRetained<CFString>,
    read: CFRetained<CFString>,
    write: CFRetained<CFString>,
}

fn with_disk_keys<R>(f: impl FnOnce(&DiskKeys) -> R) -> R {
    DISK_KEYS.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(DiskKeys {
                stats: CFString::from_str("Statistics"),
                read: CFString::from_str("Bytes (Read)"),
                write: CFString::from_str("Bytes (Write)"),
            });
        }
        f(slot.as_ref().expect("刚刚填充"))
    })
}

/// 命中的块设备驱动类：0 = 尚未确定 / 1 = IOBlockStorageDriver / 2 = IONVMeBlockStorageDriver。
/// 缓存匹配结果后，后续只优先查询已命中的类，不再每轮先试一个不存在的类。
static DISK_CLASS: AtomicU8 = AtomicU8::new(0);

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
        // 只取所需的 Statistics 属性字典，不再拷贝整个属性表（旧实现 CreateCFProperties 开销大）
        let stats_ptr = with_disk_keys(|keys| {
            IORegistryEntryCreateCFProperty(
                obj,
                &*keys.stats as *const CFString as *const std::os::raw::c_void,
                std::ptr::null_mut(),
                0,
            )
        });
        if !stats_ptr.is_null() {
            let dict = &*(stats_ptr as *const CFDictionary);
            with_disk_keys(|keys| {
                for (key, total) in [(&*keys.read, &mut read), (&*keys.write, &mut write)] {
                    let num = dict.value(key as *const CFString as *const _);
                    if !num.is_null() {
                        let mut v: u64 = 0;
                        let num = &*(num as *const CFNumber);
                        if num.value(CFNumberType::SInt64Type, &mut v as *mut u64 as *mut _) {
                            *total += v;
                        }
                    }
                }
            });
            CFRelease(stats_ptr);
        }
        IOObjectRelease(obj);
    }
    IOObjectRelease(iter);
    found.then_some((read, write))
}

/// 磁盘读写字节数：先查传统块设备驱动，找不到再查 NVMe 驱动
/// （两类分开查询避免同一块盘被继承匹配重复统计；命中类缓存于 `DISK_CLASS`）
fn disk_io_bytes() -> Option<(u64, u64)> {
    let prefer_nvme = DISK_CLASS.load(Ordering::Relaxed) == 2;
    let order: [(&CStr, u8); 2] = if prefer_nvme {
        [
            (c"IONVMeBlockStorageDriver", 2),
            (c"IOBlockStorageDriver", 1),
        ]
    } else {
        [
            (c"IOBlockStorageDriver", 1),
            (c"IONVMeBlockStorageDriver", 2),
        ]
    };
    for (class, tag) in order {
        // SAFETY: 仅传递类名常量与 CF 对象，按 IOKit 约定释放
        if let Some(v) = unsafe { disk_io_bytes_for(class) } {
            if DISK_CLASS.load(Ordering::Relaxed) != tag {
                DISK_CLASS.store(tag, Ordering::Relaxed);
            }
            return Some(v);
        }
    }
    None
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

// ---------- 网络详情：nettop 长生命周期子进程 + 流式差分 ----------

/// nettop 参数：长生命周期流式输出，每 2 秒一批 CSV（`-L 0` = 无限样例）
const NETTOP_ARGS: [&str; 8] = ["-P", "-L", "0", "-s", "2", "-n", "-J", "bytes_in,bytes_out"];
/// poll 超时（毫秒）：决定停止信号与看门狗的响应粒度
const NET_POLL_MS: i32 = 200;
/// 一批输出静默多久视为本批结束（毫秒）：nettop 每 2s 一次性吐完一批后空闲
const NET_BATCH_IDLE_MS: u64 = 400;
/// nettop 看门狗（秒）：超过该时长没有任何输出视为卡死，杀掉子进程后按退避重启
const NETTOP_STALL_SECS: u64 = 8;
/// 子进程失败后的重启退避（毫秒）
const NET_RESTART_MIN_MS: u64 = 500;
const NET_RESTART_MAX_MS: u64 = 30_000;

/// nettop 监视线程的共享控制块：停止信号 + 受管子进程（停止时立即处决）
struct NetMon {
    stop: Mutex<bool>,
    cv: Condvar,
    child: Mutex<Option<Child>>,
}

impl NetMon {
    fn new() -> Self {
        Self {
            stop: Mutex::new(false),
            cv: Condvar::new(),
            child: Mutex::new(None),
        }
    }

    fn stopped(&self) -> bool {
        *self.stop.lock().unwrap()
    }

    /// 等待最多 `dur`；期间收到停止信号立即返回 true
    fn wait_stopped(&self, dur: Duration) -> bool {
        let guard = self.stop.lock().unwrap();
        let (guard, _) = self
            .cv
            .wait_timeout_while(guard, dur, |stopped| !*stopped)
            .unwrap();
        *guard
    }

    /// 停止：置位信号、唤醒等待、杀掉并回收子进程（幂等）
    fn stop(&self) {
        *self.stop.lock().unwrap() = true;
        self.cv.notify_all();
        // 先取出子进程再 kill/wait，不持锁等待
        let child = self.child.lock().unwrap().take();
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// 当前在跑的监视线程（None = 未开启）；用状态机（锁 + Option）替代 swap 启停竞态
static NET_MON: Mutex<Option<(Arc<NetMon>, std::thread::JoinHandle<()>)>> = Mutex::new(None);

/// 网络详情打开时确保监视线程在跑（已开启则幂等返回，不重复启动）
pub(crate) fn ensure_net_monitor() {
    let mut slot = NET_MON.lock().unwrap();
    if slot.is_some() {
        return;
    }
    let mon = Arc::new(NetMon::new());
    let worker = Arc::clone(&mon);
    let handle = std::thread::spawn(move || monitor_loop(worker));
    *slot = Some((mon, handle));
}

/// 离开网络视图时停止监视线程：杀掉 nettop、回收线程，不留孤儿与残留数据
pub(crate) fn stop_net_monitor() {
    let entry = NET_MON.lock().unwrap().take();
    if let Some((mon, handle)) = entry {
        mon.stop();
        // 子进程已 kill + wait；线程在 poll / Condvar 上立即返回并退出，join 只等极短时间
        let _ = handle.join();
    }
}

/// 监视线程主体：按退避重启长生命周期 nettop 流，直到收到停止信号
fn monitor_loop(mon: Arc<NetMon>) {
    let mut backoff = NET_RESTART_MIN_MS;
    while !mon.stopped() {
        let produced = run_net_stream(&mon);
        if mon.stopped() {
            break;
        }
        if produced {
            backoff = NET_RESTART_MIN_MS;
        }
        if mon.wait_stopped(Duration::from_millis(backoff)) {
            break;
        }
        backoff = (backoff * 2).min(NET_RESTART_MAX_MS);
    }
}

/// 一批 nettop 输出里的单个进程累计字节
struct NetEntry {
    name: String,
    bytes_in: u64,
    bytes_out: u64,
}

/// 打开 pty 对并启动 nettop：输出走伪终端才能拿到行缓冲。
/// 实测直接写管道时 nettop 是 4KB 全缓冲（约 10 秒才吐一批），挂 pty 后每 2 秒一批。
fn spawn_nettop() -> Option<(std::fs::File, Child)> {
    let (mut master, mut slave) = (0 as libc::c_int, 0 as libc::c_int);
    // SAFETY: 标准 openpty 调用；termp / winp 为 NULL 表示使用默认终端属性
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        return None;
    }
    // stderr 也接到从端（避免任何诊断输出走管道阻塞），stdin 关闭
    let slave_err = unsafe { libc::dup(slave) };
    if slave_err < 0 {
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
        return None;
    }
    // SAFETY: 两个 fd 分别由 Stdio 接管并在 spawn 后关闭父进程副本
    let stdout = unsafe { Stdio::from_raw_fd(slave) };
    let stderr = unsafe { Stdio::from_raw_fd(slave_err) };
    let child = Command::new("nettop")
        .args(NETTOP_ARGS)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .spawn();
    let child = match child {
        Ok(c) => c,
        Err(_) => {
            // SAFETY: 关闭尚未移交的 master
            unsafe { libc::close(master) };
            return None;
        }
    };
    // SAFETY: master 所有权移交 File，Drop 时关闭
    let master = unsafe { std::fs::File::from_raw_fd(master) };
    Some((master, child))
}

/// 跑一轮 nettop 流直到子进程退出 / 卡死 / 收到停止信号。
/// 返回本次流期间是否发布过至少一批速率（用于重置重启退避）。
fn run_net_stream(mon: &Arc<NetMon>) -> bool {
    let Some((master, child)) = spawn_nettop() else {
        return false;
    };
    // 登记子进程供 stop() 处决；若停止信号已先到，立即处决本进程
    {
        let mut slot = mon.child.lock().unwrap();
        if mon.stopped() {
            drop(slot);
            let mut child = child;
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
        *slot = Some(child);
    }

    let fd = master.as_raw_fd();
    let mut pending: Vec<u8> = Vec::new();
    let mut prev: Option<(Instant, HashMap<u32, NetEntry>)> = None;
    let mut cur: HashMap<u32, NetEntry> = HashMap::new();
    let mut cur_start: Option<Instant> = None;
    let mut last_data = Instant::now();
    let mut produced = false;

    loop {
        if mon.stopped() {
            break;
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll 只读写本栈上的单个 pollfd
        let prc = unsafe { libc::poll(&mut pfd, 1, NET_POLL_MS) };
        if prc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        if prc == 0 {
            // 本批输出已静默：结算当前批（下次表头到来前也能按 2s 节拍发布）
            if !cur.is_empty() && last_data.elapsed() >= Duration::from_millis(NET_BATCH_IDLE_MS) {
                if let Some(start) = cur_start.take() {
                    if let Some(stats) = finalize_batch(&mut prev, &mut cur, start) {
                        if mon.stopped() {
                            break;
                        }
                        *NET_STATS.lock().unwrap() = stats;
                        produced = true;
                    }
                }
                cur.clear();
            }
            if last_data.elapsed().as_secs() >= NETTOP_STALL_SECS {
                eprintln!("[statbar] nettop 输出超时，重启监视线程");
                break;
            }
            continue;
        }
        let mut buf = [0u8; 8192];
        // SAFETY: buf 为本栈缓冲区；fd 来自 pty master，poll 已指示可读
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break; // EOF / EIO：子进程退出
        }
        last_data = Instant::now();
        pending.extend_from_slice(&buf[..n as usize]);
        if pending.len() > (1 << 20) {
            pending.clear(); // 防御：异常输出不无限堆积
        }
        let mut scan = 0usize;
        let mut drained = 0usize;
        let mut stop_now = false;
        while let Some(rel) = pending[scan..].iter().position(|&b| b == b'\n') {
            let end = scan + rel;
            let raw = &pending[scan..end];
            scan = end + 1;
            drained = scan;
            // nettop 输出为 ASCII；非法 UTF-8 行直接跳过（不分配字符串）
            let Ok(line) = std::str::from_utf8(raw) else {
                continue;
            };
            let line = line.trim_end_matches('\r');
            if line.is_empty() {
                continue;
            }
            // split(',') 迭代取前三个字段，避免每行构造 Vec
            let mut fields = line.split(',');
            let key = fields.next().unwrap_or("");
            if key.is_empty() {
                // 空首列 = 新一批样例的表头：结算上一批并开始计时
                if !cur.is_empty() {
                    if let Some(start) = cur_start.take() {
                        if let Some(stats) = finalize_batch(&mut prev, &mut cur, start) {
                            if mon.stopped() {
                                stop_now = true;
                                break;
                            }
                            *NET_STATS.lock().unwrap() = stats;
                            produced = true;
                        }
                    }
                    cur.clear();
                }
                cur_start = Some(Instant::now());
                continue;
            }
            let bin: u64 = fields
                .next()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0);
            let bout: u64 = fields
                .next()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0);
            let (name, pid) = split_key(key);
            if pid != 0 {
                cur.insert(
                    pid,
                    NetEntry {
                        name: name.to_string(),
                        bytes_in: bin,
                        bytes_out: bout,
                    },
                );
            }
        }
        if stop_now {
            break;
        }
        if drained > 0 {
            pending.drain(..drained);
        }
    }

    // 确保子进程不残留（正常退出 / 被 stop 取走时为 None）
    let leftover = mon.child.lock().unwrap().take();
    if let Some(mut child) = leftover {
        let _ = child.kill();
        let _ = child.wait();
    }
    drop(master);
    produced
}

/// 结算一批采样：用上一批基线差分出每进程速率并返回待发布的 NetStat 列表。
/// 首批（无基线）返回 None（仅建立基线）；之后即使无流量也返回 Some(空列表) 以清掉旧行。
fn finalize_batch(
    prev: &mut Option<(Instant, HashMap<u32, NetEntry>)>,
    cur: &mut HashMap<u32, NetEntry>,
    sample_at: Instant,
) -> Option<Vec<NetStat>> {
    let mut rows: Vec<(String, u32, String, f64)> = Vec::new();
    let has_baseline = prev.is_some();
    if let Some((t0, prev_map)) = prev.as_ref() {
        let dt = sample_at.duration_since(*t0).as_secs_f64().max(0.001);
        for (pid, e) in cur.iter() {
            let Some(p) = prev_map.get(pid) else {
                continue;
            };
            let rin = e.bytes_in.saturating_sub(p.bytes_in);
            let rout = e.bytes_out.saturating_sub(p.bytes_out);
            if rin == 0 && rout == 0 {
                continue;
            }
            if e.name == "statbar" {
                continue;
            }
            rows.push((
                super::truncate(&e.name, 30),
                *pid,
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
    let stats: Vec<NetStat> = rows
        .into_iter()
        .take(50)
        .map(|(name, pid, text, _)| NetStat { name, pid, text })
        .collect();
    let batch = std::mem::take(cur);
    *prev = Some((sample_at, batch));
    has_baseline.then_some(stats)
}

/// nettop 进程键 "name.pid" → (名称借用, pid)
fn split_key(key: &str) -> (&str, u32) {
    match key.rsplit_once('.') {
        Some((n, p)) => (n, p.parse().unwrap_or(0)),
        None => (key, 0),
    }
}

// ---------- 每网卡实时速率（sysctl NET_RT_IFLIST2，仅网络详情打开时调用） ----------

/// 接口是否值得在每网卡明细中展示（排除回环与系统虚拟/低功耗接口噪声）
fn is_display_iface(name: &str) -> bool {
    const NOISE_PREFIXES: [&str; 8] = [
        "awdl", "llw", "bridge", "anpi", "gif", "stf", "pktap", "XHC",
    ];
    !name.starts_with("lo")
        && !name.starts_with("ap")
        && !NOISE_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// 读取全部接口累计收发字节（64 位计数，与 netstat 同源：sysctl NET_RT_IFLIST2）。
/// 不用 sysinfo 的 Networks：macOS 上读到的计数明显滞后（实测只有 netstat 的 0.1~0.5 倍）。
///
/// SAFETY: 标准 sysctl 两步调用；路由消息按 ifm_msglen 逐条前进，
/// 用 read_unaligned 读取（消息体 4 字节对齐，结构体 packed(4)）。
unsafe fn iface_counters() -> Option<Vec<(String, u64, u64)>> {
    let mut mib = [libc::CTL_NET, libc::PF_ROUTE, 0, 0, libc::NET_RT_IFLIST2, 0];
    let mut len: libc::size_t = 0;
    if libc::sysctl(
        mib.as_mut_ptr(),
        6,
        std::ptr::null_mut(),
        &mut len,
        std::ptr::null_mut(),
        0,
    ) != 0
    {
        return None;
    }
    let mut buf = vec![0u8; len];
    if libc::sysctl(
        mib.as_mut_ptr(),
        6,
        buf.as_mut_ptr().cast(),
        &mut len,
        std::ptr::null_mut(),
        0,
    ) != 0
    {
        return None;
    }
    buf.truncate(len);

    let mut out: Vec<(String, u64, u64)> = Vec::new();
    let mut off = 0usize;
    let hdr_len = std::mem::size_of::<libc::if_msghdr>();
    while off + hdr_len <= buf.len() {
        let hdr: libc::if_msghdr = std::ptr::read_unaligned(buf.as_ptr().add(off).cast());
        let msglen = hdr.ifm_msglen as usize;
        if msglen == 0 {
            break;
        }
        if u16::from(hdr.ifm_type) == libc::RTM_IFINFO2 as u16
            && off + std::mem::size_of::<libc::if_msghdr2>() <= buf.len()
        {
            let msg: libc::if_msghdr2 = std::ptr::read_unaligned(buf.as_ptr().add(off).cast());
            let mut name = [0 as libc::c_char; 16];
            if !libc::if_indextoname(msg.ifm_index.into(), name.as_mut_ptr()).is_null() {
                let name = std::ffi::CStr::from_ptr(name.as_ptr())
                    .to_string_lossy()
                    .into_owned();
                out.push((name, msg.ifm_data.ifi_ibytes, msg.ifm_data.ifi_obytes));
            }
        }
        off += msglen;
    }
    Some(out)
}

/// 每网卡实时速率（B/s）：上一次调用为基线做差分。仅在网络详情打开期间每 tick 调用一次。
/// 物理网卡（en/eth/wl）即使空闲也保留，隧道 / 虚拟接口仅在本次有流量时展示。
pub(crate) fn net_adapter_rates() -> Vec<NetAdapterRow> {
    // SAFETY: 只读 sysctl，无副作用
    let Some(all) = (unsafe { iface_counters() }) else {
        NET_ADAPTER_PREV.with(|c| *c.borrow_mut() = None);
        return Vec::new();
    };
    let cur: Vec<(String, u64, u64)> = all
        .into_iter()
        .filter(|(name, _, _)| is_display_iface(name))
        .collect();
    let cur_map: HashMap<String, (u64, u64)> = cur
        .iter()
        .map(|(name, rx, tx)| (name.clone(), (*rx, *tx)))
        .collect();
    let now = Instant::now();
    let prev = NET_ADAPTER_PREV.with(|c| c.borrow_mut().replace((now, cur_map.clone())));
    let Some((t0, prev_map)) = prev else {
        return Vec::new();
    };
    let dt = now.duration_since(t0).as_secs_f64().max(0.001);
    let mut rows = super::adapter_rates(&prev_map, &cur, dt);
    rows.retain(|r| {
        r.rx > 0.0
            || r.tx > 0.0
            || r.name.starts_with("en")
            || r.name.starts_with("eth")
            || r.name.starts_with("wl")
    });
    rows.truncate(16);
    rows
}

// ---------- 电池 / 电源状态（IOKit IOPowerSources，每 10s 采样一次由 sampler 缓存） ----------

/// 读取 CF 数字为 i64；不是数字或读取失败返回 None
unsafe fn cf_number_i64(v: *const std::os::raw::c_void) -> Option<i64> {
    if v.is_null() || CFGetTypeID(v) != CFNumberGetTypeID() {
        return None;
    }
    let mut out: i64 = 0;
    let num = &*(v as *const CFNumber);
    num.value(CFNumberType::SInt64Type, &mut out as *mut i64 as *mut _)
        .then_some(out)
}

/// 读取 CF 布尔（兼容部分系统返回 0/1 数字的情况）
unsafe fn cf_bool(v: *const std::os::raw::c_void) -> Option<bool> {
    if v.is_null() {
        return None;
    }
    let tid = CFGetTypeID(v);
    if tid == CFBooleanGetTypeID() {
        Some(CFBooleanGetValue(v) != 0)
    } else if tid == CFNumberGetTypeID() {
        cf_number_i64(v).map(|n| n != 0)
    } else {
        None
    }
}

/// 读取 CF 字符串
unsafe fn cf_string(v: *const std::os::raw::c_void) -> Option<String> {
    if v.is_null() || CFGetTypeID(v) != CFStringGetTypeID() {
        return None;
    }
    Some((&*(v as *const CFString)).to_string())
}

unsafe fn dict_value(dict: &CFDictionary, key: &str) -> *const std::os::raw::c_void {
    let key = CFString::from_str(key);
    dict.value(&*key as *const CFString as *const _)
}

/// 电池 / 电源状态：无电池（Mac mini / Studio 等）或读取失败返回 None。
/// 使用 IOKit IOPowerSources（免权限，无子进程），调用方按 10s 缓存。
pub(crate) fn power_status() -> Option<PowerStatus> {
    // SAFETY: IOPSCopy* 返回的 CF 对象由本函数 CFRelease；IOPSGetPowerSourceDescription
    // 返回的字典由 blob 持有（Get 规则不额外释放）。
    unsafe {
        let blob = IOPSCopyPowerSourcesInfo();
        if blob.is_null() {
            return None;
        }
        let list = IOPSCopyPowerSourcesList(blob);
        if list.is_null() {
            CFRelease(blob);
            return None;
        }
        let count = CFArrayGetCount(list);
        let mut result = None;
        for i in 0..count.max(0) {
            let ps = CFArrayGetValueAtIndex(list, i);
            if ps.is_null() {
                continue;
            }
            let desc = IOPSGetPowerSourceDescription(blob, ps);
            if desc.is_null() {
                continue;
            }
            let dict = &*(desc as *const CFDictionary);
            let ty = cf_string(dict_value(dict, "Type"));
            let present = cf_bool(dict_value(dict, "Is Present")).unwrap_or(true);
            if !present {
                continue;
            }
            let cur = cf_number_i64(dict_value(dict, "Current Capacity"));
            let max = cf_number_i64(dict_value(dict, "Max Capacity"));
            // 只取内置电池（跳过 UPS / 仅 AC 的电源描述；无 Type 时必须带容量信息）
            match ty.as_deref() {
                Some("InternalBattery") => {}
                Some(_) => continue,
                None if max.unwrap_or(0) <= 0 => continue,
                None => {}
            }
            let state = cf_string(dict_value(dict, "Power Source State"));
            let on_ac = state.as_deref() == Some("AC Power");
            let charging = cf_bool(dict_value(dict, "Is Charging")).unwrap_or(false);
            let percent = match (cur, max) {
                (Some(c), Some(m)) if m > 0 => {
                    Some(((c as f64 / m as f64 * 100.0).clamp(0.0, 100.0)) as f32)
                }
                _ => None,
            };
            result = Some(PowerStatus {
                percent,
                charging,
                on_ac,
            });
            break;
        }
        CFRelease(list);
        CFRelease(blob);
        result
    }
}

// ---------- 交换空间 / 内存压力 / 热压力 / 每核利用率 ----------

/// 每核 tick 采样双缓冲：cur 填新值，计算后与 prev 交换复用
#[derive(Default)]
struct CoreBuf {
    prev: Vec<[u32; 4]>,
    cur: Vec<[u32; 4]>,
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
#[allow(deprecated)] // host_processor_info / vm_deallocate 在 libc 中标记废弃
pub(crate) fn per_core_split() -> Vec<f32> {
    unsafe {
        let mut cpu_count: u32 = 0;
        let mut info: *mut i32 = std::ptr::null_mut();
        let mut info_cnt: u32 = 0;
        if libc::host_processor_info(
            host_port(),
            libc::PROCESSOR_CPU_LOAD_INFO,
            &mut cpu_count,
            &mut info as *mut *mut i32 as *mut _,
            &mut info_cnt,
        ) != libc::KERN_SUCCESS
        {
            return Vec::new();
        }
        let raw = std::slice::from_raw_parts(info, info_cnt as usize);
        let result = CORE_BUF.with(|cell| {
            let mut cell = cell.borrow_mut();
            let CoreBuf { prev, cur } = &mut *cell;
            cur.clear();
            // CPU_STATE_USER=0 / SYSTEM=1 / IDLE=2 / NICE=3
            cur.extend(
                raw.chunks_exact(4)
                    .map(|c| [c[0] as u32, c[1] as u32, c[2] as u32, c[3] as u32]),
            );
            if prev.len() != cur.len() || prev.is_empty() {
                // 首轮无基线（或核数变化）：本轮仅作基线，双缓冲交换后返回空
                std::mem::swap(prev, cur);
                return Vec::new();
            }
            let out: Vec<f32> = cur
                .iter()
                .zip(prev.iter())
                .map(|(t, p)| {
                    // 计数器为 u32 可回绕，用 wrapping 差分
                    let d = |i: usize| t[i].wrapping_sub(p[i]) as u64;
                    let busy = d(0) + d(1) + d(3);
                    super::busy_pct(busy, busy + d(2))
                })
                .collect();
            // 新值成为下一轮基线，旧基线缓冲区留给下一轮填充（不重新分配）
            std::mem::swap(prev, cur);
            out
        });
        libc::vm_deallocate(
            libc::mach_task_self(),
            info as libc::vm_address_t,
            info_cnt as usize * std::mem::size_of::<i32>(),
        );
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_iface_filters_loopback_and_noise_but_keeps_physical_and_tunnels() {
        assert!(is_display_iface("en0"));
        assert!(is_display_iface("utun3"));
        assert!(is_display_iface("ppp0"));
        assert!(!is_display_iface("lo0"));
        assert!(!is_display_iface("awdl0"));
        assert!(!is_display_iface("llw0"));
        assert!(!is_display_iface("bridge0"));
        assert!(!is_display_iface("anpi0"));
        assert!(!is_display_iface("ap1"));
    }

    #[test]
    fn power_status_call_does_not_panic_on_any_hardware() {
        // 台式机返回 None；笔记本返回 Some；只验证调用链与 CF 释放不崩溃
        let _ = power_status();
    }
}
