//! 系统采样：CPU / 内存（含平台内存分类统计）/ 网络 / 进程与网卡明细。
//!
//! 编排与数据模型在本文件，平台数据源在子模块：
//! - `mac_metrics`：host_statistics64 / IOKit / proc_pid_rusage / nettop
//! - `win_metrics`：GetSystemTimes / GetPerformanceInfo / PDH / IO_COUNTERS
//!
//! 所有状态只在主线程读写（平台定时器回调与 GPUI 渲染都在主线程），
//! 唯一例外：网络详情的后台监视线程（仅 macOS，见 `mac_metrics::ensure_net_monitor`）。
//! 采样频率 2s；进程/网卡明细仅在详情视图打开时才枚举，守住常驻占用。

#[cfg(target_os = "macos")]
mod mac_metrics;
#[cfg(target_os = "windows")]
mod win_metrics;

#[cfg(target_os = "macos")]
use mac_metrics as metrics;
#[cfg(target_os = "windows")]
use win_metrics as metrics;

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Mutex;

use sysinfo::{Networks, ProcessesToUpdate, System};
#[cfg(target_os = "macos")]
use sysinfo::Pid;

use crate::fmt::fmt_speed;
use crate::i18n::tr;

/// 采样间隔（秒）
pub const TICK_SECS: f64 = 2.0;

pub(crate) struct Samples {
    sys: System,
    nets: Networks,
}

/// 平台内存分类四段（字节），字段语义随平台（见 mem_segments 的文案口径）
#[derive(Clone, Copy, Default)]
pub(crate) struct VmMemory {
    /// macOS = 联动（wired）；Windows = 内核非分页池
    pub wired: u64,
    /// macOS = 活跃（active）；Windows = 提交总量 − 内核分页池
    pub active: u64,
    /// macOS = 已压缩（compressor）；Windows = 内核分页池
    pub compressed: u64,
    /// 实际可用物理内存
    pub avail: u64,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Snapshot {
    /// CPU 总使用率（用户态 + 系统态）
    pub cpu: f32,
    /// CPU 用户态 / 系统态占比（面板双折线拆分用）
    pub cpu_user: f32,
    pub cpu_sys: f32,
    pub mem_pct: f64,
    pub mem_used_gb: f64,
    pub mem_total_gb: f64,
    /// 平台内存分类四段，单位 GB（菜单栏/托盘堆叠条 + 内存详情用）
    pub wired_gb: f64,
    pub active_gb: f64,
    pub compressed_gb: f64,
    pub avail_gb: f64,
    pub rx: f64,
    pub tx: f64,
    /// 磁盘读 / 写速率（B/s，整盘汇总）
    pub disk_read: f64,
    pub disk_write: f64,
}

/// 主线程（采样定时器回调）写入，GPUI 渲染线程/主线程读取
static SNAPSHOT: Mutex<Snapshot> = Mutex::new(Snapshot {
    cpu: 0.0,
    cpu_user: 0.0,
    cpu_sys: 0.0,
    mem_pct: 0.0,
    mem_used_gb: 0.0,
    mem_total_gb: 0.0,
    wired_gb: 0.0,
    active_gb: 0.0,
    compressed_gb: 0.0,
    avail_gb: 0.0,
    rx: 0.0,
    tx: 0.0,
    disk_read: 0.0,
    disk_write: 0.0,
});

/// 当前快照（克隆）
pub fn snapshot() -> Snapshot {
    *SNAPSHOT.lock().unwrap()
}

/// 趋势历史（每指标最多 60 个点 ≈ 2 分钟）
#[derive(Clone, Default)]
pub struct Hist {
    /// CPU 总使用率（菜单栏迷你趋势图用）
    pub cpu: VecDeque<f32>,
    /// CPU 用户态 / 系统态占比（面板双折线用）
    pub cpu_user: VecDeque<f32>,
    pub cpu_sys: VecDeque<f32>,
    pub mem: VecDeque<f32>,
    /// 磁盘读 / 写速率（B/s，磁盘详情蝶形图用）
    pub disk_read: VecDeque<f32>,
    pub disk_write: VecDeque<f32>,
}

static HIST: Mutex<Hist> = Mutex::new(Hist {
    cpu: VecDeque::new(),
    cpu_user: VecDeque::new(),
    cpu_sys: VecDeque::new(),
    mem: VecDeque::new(),
    disk_read: VecDeque::new(),
    disk_write: VecDeque::new(),
});

pub fn hist() -> Hist {
    HIST.lock().unwrap().clone()
}

/// 内存分类明细段（标签 / 数值 / 数据色），内存详情页的分段条与图例消费
pub struct MemSegment {
    pub label: &'static str,
    pub gb: f64,
    pub color: u32,
}

/// 内存分类段（顺序即分段条与图例的展示顺序）。
/// macOS = 联动/活跃/已压缩/可用（活动监视器口径）；
/// Windows = 内核非分页/提交/分页池/可用（GetPerformanceInfo 口径）。
pub fn mem_segments(s: &Snapshot) -> [MemSegment; 4] {
    #[cfg(target_os = "macos")]
    {
        [
            MemSegment { label: tr("联动", "Wired"), gb: s.wired_gb, color: 0x3ea6ff },
            MemSegment { label: tr("活跃", "Active"), gb: s.active_gb, color: 0xff5c5c },
            MemSegment { label: tr("已压缩", "Compressed"), gb: s.compressed_gb, color: 0xa865db },
            MemSegment { label: tr("实际可用", "Available"), gb: s.avail_gb, color: 0x98989d },
        ]
    }
    #[cfg(target_os = "windows")]
    {
        [
            MemSegment { label: tr("内核（非分页）", "Kernel (non-paged)"), gb: s.wired_gb, color: 0x3ea6ff },
            MemSegment { label: tr("提交", "Commit"), gb: s.active_gb, color: 0xff5c5c },
            MemSegment { label: tr("分页池", "Paged pool"), gb: s.compressed_gb, color: 0xa865db },
            MemSegment { label: tr("实际可用", "Available"), gb: s.avail_gb, color: 0x98989d },
        ]
    }
}

/// 详情视图行（图标在渲染时按 pid+exe 惰性提取并缓存）
#[derive(Clone)]
pub struct DetailRow {
    pub name: String,
    pub value: String,
    pub pid: Option<u32>,
    pub exe: Option<PathBuf>,
}

static DETAIL_ROWS: Mutex<Vec<DetailRow>> = Mutex::new(Vec::new());

/// 网络明细的每行速率（macOS：后台 nettop 线程发布每进程速率；
/// Windows：主线程 tick 直接用 sysinfo 网卡速率填充，不走此结构）
#[cfg(target_os = "macos")]
#[derive(Clone)]
pub(crate) struct NetStat {
    pub name: String,
    pub pid: u32,
    pub text: String,
}
#[cfg(target_os = "macos")]
static NET_STATS: Mutex<Vec<NetStat>> = Mutex::new(Vec::new());

/// 网络监视线程的运行开关（仅 macOS nettop 使用）
#[cfg(target_os = "macos")]
static NET_MON_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 磁盘明细上一轮基线（pid → 累计读写字节），差分出每进程速率
static DISK_PROC_PREV: Mutex<Option<HashMap<u32, (u64, u64)>>> = Mutex::new(None);

pub fn detail_rows() -> Vec<DetailRow> {
    DETAIL_ROWS.lock().unwrap().clone()
}

/// 当前详情资源：Some(0)=CPU、Some(1)=内存、Some(2)=网络；None=不在详情页（不枚举明细）
static ACTIVE: Mutex<Option<u8>> = Mutex::new(None);

/// 详情打开后的采样轮数：进程 CPU 使用率是两次刷新的差分，第一轮全为 0
static ACTIVE_TICKS: Mutex<u32> = Mutex::new(0);

thread_local! {
    /// System::new() 而非 new_all()：后者会枚举全部进程，常驻内存翻倍，而本应用用不到
    static SAMPLES: RefCell<Samples> = RefCell::new(Samples {
        sys: System::new(),
        nets: Networks::new_with_refreshed_list(),
    });
}

/// 长名称截断（超出宽度限制时省略号收尾）
fn truncate(name: String, max: usize) -> String {
    if name.chars().count() > max {
        format!("{}…", name.chars().take(max - 1).collect::<String>())
    } else {
        name
    }
}

/// 切换详情资源：清空上一视图的缓存行 + 重置热身计数 + 管理网络监视线程
pub fn set_active(kind: Option<u8>) {
    {
        let mut active = ACTIVE.lock().unwrap();
        if *active == kind {
            return;
        }
        *active = kind;
    }
    // 切换后旧列表属于上一个视图，立即清空避免「缓存」误导
    *DETAIL_ROWS.lock().unwrap() = Vec::new();
    *ACTIVE_TICKS.lock().unwrap() = 0;
    *DISK_PROC_PREV.lock().unwrap() = None;
    if kind == Some(2) {
        metrics::ensure_net_monitor();
    }
}

/// 采样一轮：更新快照 / 历史 / 明细列表。
/// 主线程定时器（macOS NSTimer / Windows gpui spawn+timer）每 2s 调用一次。
pub fn tick() {
    let snap = SAMPLES.with(|cell| {
        let st = &mut *cell.borrow_mut();

        st.sys.refresh_memory();
        st.nets.refresh(true);

        // CPU 使用率走平台 tick 差分（用户态/系统态拆分；
        // 总量 = 两者之和，菜单栏图标与面板折线同源）
        let (cpu_user, cpu_sys) = metrics::cpu_usage_split();
        let cpu = cpu_user + cpu_sys;
        let mem_pct = st.sys.used_memory() as f64 / st.sys.total_memory() as f64 * 100.0;

        // 平台内存分类统计（macOS：联动/活跃/已压缩；Windows：内核池/提交）
        let vm = metrics::vm_memory(st.sys.total_memory());

        // received()/transmitted() 是自上次刷新以来的差分字节，除以间隔即速率
        let (mut rx, mut tx) = (0u64, 0u64);
        for (name, data) in st.nets.iter() {
            if name.starts_with("lo") {
                continue; // 排除回环接口
            }
            rx += data.received();
            tx += data.transmitted();
        }

        // 磁盘读写速率：平台累计字节差分（macOS IOKit 注册表 / Windows PDH 计数器）
        let (disk_read, disk_write) = metrics::disk_rates();

        // 明细列表：仅在对应详情视图打开时枚举（进程枚举开销远大于基础采样）
        // 先取值再 match：scrutinee 的 guard 会活到整个 match 结束，分支内再锁 = 自死锁
        let kind = ACTIVE.lock().unwrap().unwrap_or(255);
        match kind {
            0 | 1 => {
                st.sys.refresh_processes(ProcessesToUpdate::All, true);
                // CPU 使用率是两次刷新的差分：首轮无基线，数值显示 —，第二轮起为真实值
                let mut ticks = ACTIVE_TICKS.lock().unwrap();
                let warmed = *ticks >= 1;
                *ticks += 1;
                drop(ticks);
                let mut rows: Vec<(String, u32, Option<PathBuf>, f32, u64)> = st
                    .sys
                    .processes()
                    .values()
                    .filter(|p| p.name().to_string_lossy() != "statbar")
                    .map(|p| {
                        (
                            p.name().to_string_lossy().into_owned(),
                            p.pid().as_u32(),
                            p.exe().map(|e| e.to_path_buf()),
                            p.cpu_usage(),
                            p.memory(),
                        )
                    })
                    .collect();
                if kind == 0 {
                    rows.sort_by(|a, b| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal));
                } else {
                    rows.sort_by(|a, b| b.4.cmp(&a.4));
                }
                let list: Vec<DetailRow> = rows
                    .into_iter()
                    .take(200)
                    .map(|(name, pid, exe, cpu, mem)| {
                        let value = if kind == 0 {
                            if warmed {
                                format!("{:.1}%", cpu)
                            } else {
                                "—".into()
                            }
                        } else {
                            format!("{:.2} GB", mem as f64 / 1024.0 / 1024.0 / 1024.0)
                        };
                        DetailRow {
                            name: truncate(name, 30),
                            value,
                            pid: Some(pid),
                            exe,
                        }
                    })
                    .collect();
                *DETAIL_ROWS.lock().unwrap() = list;
            }
            3 => {
                // 磁盘明细：平台每进程累计字节差分（首轮仅记基线，不发布行）
                st.sys.refresh_processes(ProcessesToUpdate::All, true);
                let mut guard = DISK_PROC_PREV.lock().unwrap();
                let prev = guard.get_or_insert_with(HashMap::new);
                let mut cur: HashMap<u32, (u64, u64)> = HashMap::new();
                let mut rows_disk: Vec<(String, u32, Option<PathBuf>, f64, f64)> = Vec::new();
                for p in st.sys.processes().values() {
                    if p.name().to_string_lossy() == "statbar" {
                        continue;
                    }
                    let pid = p.pid().as_u32();
                    // SAFETY: 主线程调用，pid 来自 sysinfo 进程表
                    if let Some((r, w)) = unsafe { metrics::proc_disk_io(pid) } {
                        if let Some((pr, pw)) = prev.get(&pid) {
                            let dr = r.saturating_sub(*pr) as f64 / TICK_SECS;
                            let dw = w.saturating_sub(*pw) as f64 / TICK_SECS;
                            if dr > 0.0 || dw > 0.0 {
                                rows_disk.push((
                                    truncate(p.name().to_string_lossy().into_owned(), 30),
                                    pid,
                                    p.exe().map(|e| e.to_path_buf()),
                                    dr,
                                    dw,
                                ));
                            }
                        }
                        cur.insert(pid, (r, w));
                    }
                }
                *prev = cur;
                rows_disk.sort_by(|a, b| {
                    (b.3 + b.4)
                        .partial_cmp(&(a.3 + a.4))
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                let list: Vec<DetailRow> = rows_disk
                    .into_iter()
                    .take(50)
                    .map(|(name, pid, exe, dr, dw)| DetailRow {
                        name,
                        value: format!("↓{} ↑{}", fmt_speed(dr), fmt_speed(dw)),
                        pid: Some(pid),
                        exe,
                    })
                    .collect();
                *DETAIL_ROWS.lock().unwrap() = list;
            }
            #[cfg(target_os = "windows")]
            2 => {
                // 网络明细：每网卡速率（sysinfo received/transmitted 是上次刷新以来的差分字节）
                // 无每进程口径（需 ETW，常驻开销过大），不枚举进程，保持零额外开销
                let list: Vec<DetailRow> = st
                    .nets
                    .iter()
                    .filter(|(name, _)| !name.starts_with("lo"))
                    .map(|(name, data)| DetailRow {
                        name: truncate(name.clone(), 30),
                        value: format!(
                            "↓{} ↑{}",
                            fmt_speed(data.received() as f64 / TICK_SECS),
                            fmt_speed(data.transmitted() as f64 / TICK_SECS)
                        ),
                        pid: None,
                        exe: None,
                    })
                    .collect();
                *DETAIL_ROWS.lock().unwrap() = list;
            }
            #[cfg(target_os = "macos")]
            2 => {
                // 网络明细：NET_STATS（后台 nettop 发布）→ 补 exe → 提取图标
                st.sys.refresh_processes(ProcessesToUpdate::All, true);
                let stats = NET_STATS.lock().unwrap().clone();
                let list: Vec<DetailRow> = stats
                    .iter()
                    .map(|st_net| {
                        let exe = st
                            .sys
                            .process(Pid::from_u32(st_net.pid))
                            .and_then(|p| p.exe().map(|e| e.to_path_buf()));
                        // 图标在渲染时经 icons::app_icon 惰性提取
                        DetailRow {
                            name: truncate(st_net.name.clone(), 30),
                            value: st_net.text.clone(),
                            pid: Some(st_net.pid),
                            exe,
                        }
                    })
                    .collect();
                *DETAIL_ROWS.lock().unwrap() = list;
            }
            _ => {
                *ACTIVE_TICKS.lock().unwrap() = 0;
            }
        }
        Snapshot {
            cpu,
            cpu_user,
            cpu_sys,
            mem_pct,
            mem_used_gb: st.sys.used_memory() as f64 / 1024.0 / 1024.0 / 1024.0,
            mem_total_gb: st.sys.total_memory() as f64 / 1024.0 / 1024.0 / 1024.0,
            wired_gb: vm.wired as f64 / 1024.0 / 1024.0 / 1024.0,
            active_gb: vm.active as f64 / 1024.0 / 1024.0 / 1024.0,
            compressed_gb: vm.compressed as f64 / 1024.0 / 1024.0 / 1024.0,
            avail_gb: vm.avail as f64 / 1024.0 / 1024.0 / 1024.0,
            rx: rx as f64 / TICK_SECS,
            tx: tx as f64 / TICK_SECS,
            disk_read,
            disk_write,
        }
    });

    *SNAPSHOT.lock().unwrap() = snap;

    {
        let mut h = HIST.lock().unwrap();
        h.cpu.push_back(snap.cpu);
        h.cpu_user.push_back(snap.cpu_user);
        h.cpu_sys.push_back(snap.cpu_sys);
        h.mem.push_back(snap.mem_pct as f32);
        h.disk_read.push_back(snap.disk_read as f32);
        h.disk_write.push_back(snap.disk_write as f32);
        if h.cpu.len() > 60 {
            h.cpu.pop_front();
            h.cpu_user.pop_front();
            h.cpu_sys.pop_front();
            h.mem.pop_front();
            h.disk_read.pop_front();
            h.disk_write.pop_front();
        }
    }
}
