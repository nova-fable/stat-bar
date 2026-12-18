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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use sysinfo::{Networks, Pid, ProcessesToUpdate, System};

use crate::fmt::fmt_speed;
use crate::i18n::tr;

/// 采样间隔（秒）
pub const TICK_SECS: f64 = 2.0;

pub(crate) struct Samples {
    sys: System,
    nets: Networks,
    /// 上一轮 tick 的时刻：速率换算用实测 dt（主线程卡顿后不低估平均速率）
    last_tick: Option<Instant>,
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
    /// 本次运行累计接收 / 发送字节（启动为 0，按采样计数增量累加）
    pub rx_total: u64,
    pub tx_total: u64,
    /// 磁盘读 / 写速率（B/s，整盘汇总）
    pub disk_read: f64,
    pub disk_write: f64,
    /// 交换空间已用 / 总量（GB）；读不到为 None，未启用交换空间时总量为 0
    pub swap_used_gb: Option<f64>,
    pub swap_total_gb: Option<f64>,
    /// 内存压力等级；读不到为 None
    pub mem_pressure: Option<MemPressure>,
    /// 热压力等级（仅 macOS 有 NSProcessInfo.thermalState；其他平台为 None）
    pub thermal: Option<ThermalState>,
    /// 电池 / 电源状态；无电池（台式机）或读不到为 None
    pub power: Option<PowerStatus>,
    /// 是否已完成过至少一轮完整采样（首个 tick 完成前为 false，初始快照为 false）
    pub sampled: bool,
}

/// 电池 / 电源状态（无电池设备为 None，绝不显示 0%）
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PowerStatus {
    /// 电量百分比 0..=100；读不到为 None（不编造 0）
    pub percent: Option<f32>,
    /// 是否正在充电
    pub charging: bool,
    /// 是否接外部电源（AC）
    pub on_ac: bool,
}

/// 内存压力等级（macOS 取内核 kern.memorystatus_vm_pressure_level；Windows 由提交余量判定）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemPressure {
    Normal,
    Warn,
    Critical,
}

/// 热压力等级（与 NSProcessInfo.ThermalState 一一对应）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThermalState {
    Nominal,
    Fair,
    Serious,
    Critical,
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
    rx_total: 0,
    tx_total: 0,
    disk_read: 0.0,
    disk_write: 0.0,
    swap_used_gb: None,
    swap_total_gb: None,
    mem_pressure: None,
    thermal: None,
    power: None,
    sampled: false,
});

/// 每核使用率（%），与总使用率同源（平台 tick 差分）；首轮无基线时为空，界面显示 —
static CORES: Mutex<Vec<f32>> = Mutex::new(Vec::new());

/// 每核使用率最近一轮的值（逻辑核顺序）
pub fn core_usage() -> Vec<f32> {
    CORES.lock().unwrap().clone()
}

/// 磁盘卷容量（按需枚举，不进入常驻采样）
#[derive(Clone, Debug, PartialEq)]
pub struct Volume {
    pub mount: String,
    pub total: u64,
    pub avail: u64,
}

/// 按需枚举磁盘卷容量：去掉 macOS 系统卷的内部挂载点（只保留用户可见的卷）与零容量设备。
/// 仅在用户主动查看磁盘容量时调用，不进入 2s 采样循环。
pub fn volumes() -> Vec<Volume> {
    let disks = sysinfo::Disks::new_with_refreshed_list();
    let mut out: Vec<Volume> = disks
        .iter()
        .filter(|d| d.total_space() > 0)
        .map(|d| Volume {
            mount: d.mount_point().to_string_lossy().into_owned(),
            total: d.total_space(),
            avail: d.available_space(),
        })
        .filter(|v| !is_internal_mount(&v.mount))
        .collect();
    out.sort_by(|a, b| a.mount.cmp(&b.mount));
    out.dedup_by(|a, b| a.mount == b.mount);
    out
}

/// macOS APFS 的系统内部挂载点（/System/Volumes/*、/private/var/vm 等）不对用户展示
fn is_internal_mount(mount: &str) -> bool {
    mount.starts_with("/System/Volumes/")
        || mount.starts_with("/private/")
        || mount == "/dev"
        || mount.starts_with("/dev/")
}

/// 容量使用率（%）：总量为 0 时返回 None
pub fn capacity_used_pct(total: u64, avail: u64) -> Option<f64> {
    (total > 0).then(|| total.saturating_sub(avail) as f64 / total as f64 * 100.0)
}

/// 内核 kern.memorystatus_vm_pressure_level（1 正常 / 2 警告 / 4 严重）→ 压力等级；其他值视为未知
pub(crate) fn pressure_from_kernel_level(level: i32) -> Option<MemPressure> {
    match level {
        1 => Some(MemPressure::Normal),
        2 => Some(MemPressure::Warn),
        4 => Some(MemPressure::Critical),
        _ => None,
    }
}

/// Windows 提交余量判定：已提交 / 提交上限。
/// 阈值为经验划分（75% / 90%），尚未经真机压测校准，写在此处便于调整。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn pressure_from_commit(total: u64, limit: u64) -> Option<MemPressure> {
    if limit == 0 {
        return None;
    }
    let ratio = total as f64 / limit as f64;
    Some(if ratio < 0.75 {
        MemPressure::Normal
    } else if ratio < 0.90 {
        MemPressure::Warn
    } else {
        MemPressure::Critical
    })
}

/// 忙碌占比（%）：忙碌 tick 差分 / 总 tick 差分；总量为 0 时为 0
pub(crate) fn busy_pct(busy: u64, total: u64) -> f32 {
    if total == 0 {
        0.0
    } else {
        (busy as f64 / total as f64 * 100.0) as f32
    }
}

/// 平台交换空间与内存压力读取结果（字段语义同 Snapshot）
#[derive(Clone, Copy, Default)]
pub(crate) struct MemExtra {
    pub swap_used: Option<u64>,
    pub swap_total: Option<u64>,
    pub pressure: Option<MemPressure>,
}

/// 当前快照（克隆）
pub fn snapshot() -> Snapshot {
    *SNAPSHOT.lock().unwrap()
}

/// 趋势历史窗口可选点数，与设置页的 2 / 10 / 30 分钟一一对应。
/// 采样间隔 `TICK_SECS` = 2s，点数 = 窗口秒数 / 2：120s → 60，600s → 300，1800s → 900。
pub const HIST_WINDOWS: [usize; 3] = [60, 300, 900];

/// 当前历史窗口点数（默认两分钟）
static HIST_MAX: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(HIST_WINDOWS[0]);

/// 当前历史窗口点数
pub fn hist_max() -> usize {
    HIST_MAX.load(std::sync::atomic::Ordering::Relaxed)
}

/// 当前历史窗口在 `HIST_WINDOWS` 中的下标（设置页分段控件用）
pub fn hist_window_index() -> usize {
    HIST_WINDOWS
        .iter()
        .position(|w| *w == hist_max())
        .unwrap_or(0)
}

/// 切换历史窗口（下标见 `HIST_WINDOWS`）：立即按新窗口裁剪已有历史，曲线不清空
pub fn set_hist_window(index: usize) {
    let max = HIST_WINDOWS[index.min(HIST_WINDOWS.len() - 1)];
    HIST_MAX.store(max, std::sync::atomic::Ordering::Relaxed);
    trim_hist(&mut HIST.lock().unwrap(), max);
}

/// 把每条序列裁剪到窗口点数（丢弃最旧点）
fn trim_hist(h: &mut Hist, max: usize) {
    for q in [
        &mut h.cpu,
        &mut h.cpu_user,
        &mut h.cpu_sys,
        &mut h.mem,
        &mut h.disk_read,
        &mut h.disk_write,
    ] {
        while q.len() > max {
            q.pop_front();
        }
    }
}

/// 趋势历史（每指标最多 `hist_max()` 个点）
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

/// 只克隆历史 CPU 总使用率序列（菜单栏迷你趋势图等只需单条序列的调用方用）
#[allow(dead_code)] // 跨 worker 接口，UI 下一波接入
pub fn hist_cpu() -> Vec<f32> {
    HIST.lock().unwrap().cpu.iter().copied().collect()
}

/// 把一轮快照追加进历史，超出窗口则丢弃最旧点（纯函数，便于单测）
pub(crate) fn record_hist(h: &mut Hist, snap: &Snapshot, max: usize) {
    h.cpu.push_back(snap.cpu);
    h.cpu_user.push_back(snap.cpu_user);
    h.cpu_sys.push_back(snap.cpu_sys);
    h.mem.push_back(snap.mem_pct as f32);
    h.disk_read.push_back(snap.disk_read as f32);
    h.disk_write.push_back(snap.disk_write as f32);
    trim_hist(h, max);
}

/// 序列峰值：返回 (最大值, 在队列中的下标)；空队列返回 None。
/// 同值取最早出现的位置（与趋势图「峰值发生时刻」一致）。
pub fn peak_of(q: &VecDeque<f32>) -> Option<(f32, usize)> {
    q.iter().enumerate().fold(None, |best, (i, &v)| match best {
        Some((bv, _)) if bv >= v => best,
        _ => Some((v, i)),
    })
}

/// 由用户态 / 系统态 / 空闲 tick 差分换算占比（平台 CPU 采样共用）
pub(crate) fn cpu_split_pct(user: u64, sys: u64, idle: u64) -> (f32, f32) {
    let total = user + sys + idle;
    if total == 0 {
        return (0.0, 0.0);
    }
    (
        user as f32 / total as f32 * 100.0,
        sys as f32 / total as f32 * 100.0,
    )
}

/// 调试出口 `--dump-json`：快照 / 历史 / 每核 / 卷容量序列化为 JSON 文本（手写，不引依赖）。
/// 读不到的数值输出 null，绝不输出编造的 0。
pub fn dump_json(snap: &Snapshot, h: &Hist, cores: &[f32], volumes: &[Volume]) -> String {
    fn num(v: f64) -> String {
        if v.is_finite() {
            format!("{v}")
        } else {
            "null".into()
        }
    }
    fn opt(v: Option<f64>) -> String {
        v.map_or("null".into(), num)
    }
    fn arr<T: Copy + Into<f64>>(items: impl IntoIterator<Item = T>) -> String {
        items
            .into_iter()
            .map(|v| num(v.into()))
            .collect::<Vec<_>>()
            .join(",")
    }
    fn text<T: std::fmt::Debug>(v: Option<T>) -> String {
        v.map_or("null".into(), |v| {
            json_string(&format!("{v:?}").to_lowercase())
        })
    }
    let power = match snap.power {
        None => "null".to_string(),
        Some(p) => format!(
            "{{\"percent\":{},\"charging\":{},\"on_ac\":{}}}",
            opt(p.percent.map(|v| v as f64)),
            p.charging,
            p.on_ac
        ),
    };
    let snapshot = format!(
        "{{\"cpu\":{},\"cpu_user\":{},\"cpu_sys\":{},\"mem_pct\":{},\"mem_used_gb\":{},\"mem_total_gb\":{},\"wired_gb\":{},\"active_gb\":{},\"compressed_gb\":{},\"avail_gb\":{},\"rx\":{},\"tx\":{},\"rx_total\":{},\"tx_total\":{},\"power\":{},\"disk_read\":{},\"disk_write\":{},\"swap_used_gb\":{},\"swap_total_gb\":{},\"mem_pressure\":{},\"thermal\":{},\"sampled\":{}}}",
        num(snap.cpu as f64),
        num(snap.cpu_user as f64),
        num(snap.cpu_sys as f64),
        num(snap.mem_pct),
        num(snap.mem_used_gb),
        num(snap.mem_total_gb),
        num(snap.wired_gb),
        num(snap.active_gb),
        num(snap.compressed_gb),
        num(snap.avail_gb),
        num(snap.rx),
        num(snap.tx),
        snap.rx_total,
        snap.tx_total,
        power,
        num(snap.disk_read),
        num(snap.disk_write),
        opt(snap.swap_used_gb),
        opt(snap.swap_total_gb),
        text(snap.mem_pressure),
        text(snap.thermal),
        snap.sampled,
    );
    let history = format!(
        "{{\"window_points\":{},\"cpu\":[{}],\"cpu_user\":[{}],\"cpu_sys\":[{}],\"mem\":[{}],\"disk_read\":[{}],\"disk_write\":[{}],\"cpu_peak\":{}}}",
        hist_max(),
        arr(h.cpu.iter().copied()),
        arr(h.cpu_user.iter().copied()),
        arr(h.cpu_sys.iter().copied()),
        arr(h.mem.iter().copied()),
        arr(h.disk_read.iter().copied()),
        arr(h.disk_write.iter().copied()),
        peak_of(&h.cpu).map_or("null".into(), |(v, i)| format!("{{\"value\":{},\"index\":{i}}}", num(v as f64))),
    );
    let vols = volumes
        .iter()
        .map(|v| {
            format!(
                "{{\"mount\":{},\"total\":{},\"avail\":{},\"used_pct\":{}}}",
                json_string(&v.mount),
                v.total,
                v.avail,
                opt(capacity_used_pct(v.total, v.avail))
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{{\"snapshot\":{snapshot},\"cores\":[{}],\"history\":{history},\"volumes\":[{vols}]}}",
        arr(cores.iter().copied())
    )
}

/// JSON 字符串字面量（RFC 8259）：转义 `"`、`\` 与所有控制字符（< 0x20，
/// 常见字符用短转义 `\b \f \n \r \t`，其余用 `\u00XX`）；非 ASCII 按 UTF-8 原样输出。
fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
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
            MemSegment {
                label: tr("联动", "Wired"),
                gb: s.wired_gb,
                color: 0x3ea6ff,
            },
            MemSegment {
                label: tr("活跃", "Active"),
                gb: s.active_gb,
                color: 0xff5c5c,
            },
            MemSegment {
                label: tr("已压缩", "Compressed"),
                gb: s.compressed_gb,
                color: 0xa865db,
            },
            MemSegment {
                label: tr("实际可用", "Available"),
                gb: s.avail_gb,
                color: 0x98989d,
            },
        ]
    }
    #[cfg(target_os = "windows")]
    {
        [
            MemSegment {
                label: tr("内核（非分页）", "Kernel (non-paged)"),
                gb: s.wired_gb,
                color: 0x3ea6ff,
            },
            MemSegment {
                label: tr("提交", "Commit"),
                gb: s.active_gb,
                color: 0xff5c5c,
            },
            MemSegment {
                label: tr("分页池", "Paged pool"),
                gb: s.compressed_gb,
                color: 0xa865db,
            },
            MemSegment {
                label: tr("实际可用", "Available"),
                gb: s.avail_gb,
                color: 0x98989d,
            },
        ]
    }
}

/// 详情视图行（图标在渲染时按 pid+exe 惰性提取并缓存）
#[derive(Clone)]
pub struct DetailRow {
    /// 显示名（超长截断）
    pub name: String,
    /// 完整进程名：关注名单匹配、结束确认用，不截断
    pub full_name: String,
    pub value: String,
    pub pid: Option<u32>,
    pub exe: Option<PathBuf>,
    /// 排序用的主指标：CPU % / 内存字节 / 磁盘字节每秒（网卡行为收发字节每秒）
    pub metric: f64,
    /// 进程是否属于当前用户（结束进程的前置条件；网卡行无进程，恒为 false）
    pub mine: bool,
    /// 进程已运行秒数（平台读不到启动时间时为 None，不编造；网卡行恒为 None）
    pub uptime: Option<u64>,
}

/// 明细行缓存：以 `Arc<[DetailRow]>` 发布，`detail_rows_arc()` 零拷贝取用
static DETAIL_ROWS: Mutex<Option<Arc<[DetailRow]>>> = Mutex::new(None);

/// 明细加载状态位：bit0=CPU(0) / bit1=内存(1) / bit2=网络(2) / bit3=磁盘(3)
/// （与 `set_active` / `Resource::kind()` 同一编码）
static DETAIL_LOADED: AtomicU8 = AtomicU8::new(0);

/// 进程明细上限（列表是虚拟滚动，只渲染可见行，上限只限制内存与排序开销）
const PROC_LIST_MAX: usize = 500;

/// 进程明细第一遍收集的轻量元组（不提前构造字符串 / 路径）
type ProcLite<'a> = (u32, f32, u64, Option<&'a Path>, bool, Option<u64>);

/// 磁盘卷容量缓存：磁盘详情页与告警共用，按 `DISK_CHECK_TICKS` 节拍刷新
static VOLUMES: Mutex<Vec<Volume>> = Mutex::new(Vec::new());

/// 当前缓存的磁盘卷容量（磁盘详情页读取）
pub fn volume_list() -> Vec<Volume> {
    VOLUMES.lock().unwrap().clone()
}

/// 每网卡实时速率（仅网络详情打开期间发布，离开网络视图 / ACTIVE 变化时清空）
#[derive(Clone, Debug, PartialEq)]
pub struct NetAdapterRow {
    /// 接口名（如 en0 / utun3 / 以太网）
    pub name: String,
    /// 接收速率（B/s）
    pub rx: f64,
    /// 发送速率（B/s）
    pub tx: f64,
}

static NET_ADAPTERS: Mutex<Vec<NetAdapterRow>> = Mutex::new(Vec::new());

/// 当前每网卡速率列表（按 rx + tx 降序；非网络详情视图期间为空）
#[allow(dead_code)] // 跨 worker 接口，UI 下一波接入
pub fn net_adapters() -> Vec<NetAdapterRow> {
    NET_ADAPTERS.lock().unwrap().clone()
}

/// 累计流量增量（饱和加法，纯函数便于单测）
pub(crate) fn accumulate_total(prev: u64, delta: u64) -> u64 {
    prev.saturating_add(delta)
}

/// 由上一轮 / 本轮累计计数差分出每网卡速率（B/s，纯函数便于单测）；
/// 上一轮没有基线的接口本轮跳过（避免把累计值误当增量）。
pub(crate) fn adapter_rates(
    prev: &HashMap<String, (u64, u64)>,
    cur: &[(String, u64, u64)],
    dt: f64,
) -> Vec<NetAdapterRow> {
    let dt = if dt.is_finite() && dt > 0.0 {
        dt
    } else {
        TICK_SECS
    };
    let mut out: Vec<NetAdapterRow> = Vec::new();
    for (name, crx, ctx) in cur {
        let Some(&(prx, ptx)) = prev.get(name) else {
            continue;
        };
        out.push(NetAdapterRow {
            name: name.clone(),
            rx: crx.saturating_sub(prx) as f64 / dt,
            tx: ctx.saturating_sub(ptx) as f64 / dt,
        });
    }
    out.sort_by(|a, b| {
        (b.rx + b.tx)
            .partial_cmp(&(a.rx + a.tx))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.name.cmp(&b.name))
    });
    out
}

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

/// 磁盘明细上一轮基线（pid → 累计读写字节），差分出每进程速率
static DISK_PROC_PREV: Mutex<Option<HashMap<u32, (u64, u64)>>> = Mutex::new(None);

#[allow(dead_code)] // 跨 worker 公开接口，保留兼容（UI 当前使用 detail_rows_arc）
pub fn detail_rows() -> Vec<DetailRow> {
    DETAIL_ROWS
        .lock()
        .unwrap()
        .as_deref()
        .map_or_else(Vec::new, |rows| rows.to_vec())
}

/// 当前明细行（共享只读切片，避免调用方每帧整表克隆）
#[allow(dead_code)] // 跨 worker 接口，UI 下一波接入
pub fn detail_rows_arc() -> Arc<[DetailRow]> {
    DETAIL_ROWS
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| Arc::from(Vec::new()))
}

/// 对应明细视图是否已发布过至少一轮明细。
/// `kind` 与 `set_active` / `Resource::kind()` 同一编码：
/// 0 = CPU 进程、1 = 内存进程、2 = 网络、3 = 磁盘。
/// 对应视图首次发布明细后为 true；`set_active` 离开该视图（或 ACTIVE 变化 / 复位为 None）时
/// 全部重置为 false；初始为 false。
#[allow(dead_code)] // 跨 worker 接口，UI 下一波接入
pub fn detail_loaded(kind: u8) -> bool {
    kind < 4 && (DETAIL_LOADED.load(Ordering::Relaxed) & (1 << kind)) != 0
}

/// 标记对应视图已发布过明细
fn mark_detail_loaded(kind: u8) {
    if kind < 4 {
        DETAIL_LOADED.fetch_or(1 << kind, Ordering::Relaxed);
    }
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
        last_tick: None,
    });
}

/// 长名称截断（超出宽度限制时省略号收尾）；按借用输入生成新串，调用方可继续保留原名
pub(crate) fn truncate(name: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if name.chars().count() > max {
        format!("{}…", name.chars().take(max - 1).collect::<String>())
    } else {
        name.to_string()
    }
}

/// 进程是否属于当前用户：macOS 比对 uid；Windows 不在此判定（结束时由 OpenProcess 权限拒绝）
#[cfg(target_os = "macos")]
fn owned_by_me(p: &sysinfo::Process) -> bool {
    // SAFETY: getuid 只读取当前进程的 uid，无副作用
    p.user_id()
        .is_some_and(|u| **u == unsafe { libc::getuid() })
}

#[cfg(target_os = "windows")]
fn owned_by_me(_: &sysinfo::Process) -> bool {
    true
}

/// 当前 unix 秒（进程运行时长的时间基准）
fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// 运行时长：启动时间为 0 视为平台读不到（sysinfo 失败时的占位值），返回 None
fn uptime_secs(start: u64, now: u64) -> Option<u64> {
    (start != 0).then(|| now.saturating_sub(start))
}

fn proc_uptime(p: &sysinfo::Process, now: u64) -> Option<u64> {
    uptime_secs(p.start_time(), now)
}

/// 每核平均与总使用率的同源校核容差（百分点）：二者取自同一批 tick 计数器，
/// 采样时刻相差仅微秒级，偏差超过此值说明口径有误
/// 每核平均值与总使用率的偏差（百分点）；无每核数据时 None
/// （仅单测校核用：tick 内不做断言，避免虚拟化 / 第三方工具干扰下误伤）
#[cfg(test)]
pub(crate) const CORE_MEAN_TOLERANCE: f32 = 5.0;

#[cfg(test)]
pub(crate) fn core_mean_gap(cores: &[f32], total: f32) -> Option<f32> {
    if cores.is_empty() {
        return None;
    }
    let mean = cores.iter().sum::<f32>() / cores.len() as f32;
    Some((mean - total).abs())
}

/// 切换详情资源：清空上一视图的缓存行 + 重置热身计数 + 管理网络监视线程
pub fn set_active(kind: Option<u8>) {
    let prev = {
        let mut active = ACTIVE.lock().unwrap();
        if *active == kind {
            return;
        }
        std::mem::replace(&mut *active, kind)
    };
    // 离开网络视图：停掉 nettop 监视线程并清空旧行，避免重进时短暂显示过期数据
    #[cfg(target_os = "macos")]
    if prev == Some(2) && kind != Some(2) {
        metrics::stop_net_monitor();
        NET_STATS.lock().unwrap().clear();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = prev;
    // 切换后旧列表属于上一个视图，立即清空避免「缓存」误导
    *DETAIL_ROWS.lock().unwrap() = None;
    NET_ADAPTERS.lock().unwrap().clear();
    *ACTIVE_TICKS.lock().unwrap() = 0;
    *DISK_PROC_PREV.lock().unwrap() = None;
    DETAIL_LOADED.store(0, Ordering::Relaxed);
    if kind == Some(2) {
        metrics::ensure_net_monitor();
    }
    // 进入磁盘详情时立即取一次卷容量，不等下一个检查节拍
    if kind == Some(3) {
        *VOLUMES.lock().unwrap() = volumes();
    }
}

/// 采样一轮：更新快照 / 历史 / 明细列表。
/// 主线程定时器（macOS NSTimer / Windows gpui spawn+timer）每 2s 调用一次。
pub fn tick() {
    let n = TICK_NO.fetch_add(1, Ordering::Relaxed);
    let power = {
        let mut cache = POWER_CACHE.lock().unwrap();
        let last = cache.as_ref().map(|(tick, _)| *tick);
        if power_refresh_due(last, n) {
            let p = metrics::power_status();
            *cache = Some((n, p));
            p
        } else {
            cache.as_ref().and_then(|(_, p)| *p)
        }
    };
    let snap = SAMPLES.with(|cell| {
        let st = &mut *cell.borrow_mut();

        // 速率换算用实测 dt：主线程偶发卡顿（如一次耗时的 UI 操作）后不低估该轮平均速率
        let now_i = Instant::now();
        let dt = st.last_tick.map_or(TICK_SECS, |t| {
            now_i.duration_since(t).as_secs_f64().max(0.001)
        });
        st.last_tick = Some(now_i);

        st.sys.refresh_memory();
        st.nets.refresh(true);

        // CPU 使用率走平台 tick 差分（用户态/系统态拆分；
        // 总量 = 两者之和，菜单栏图标与面板折线同源）
        let (cpu_user, cpu_sys) = metrics::cpu_usage_split();
        let cpu = cpu_user + cpu_sys;
        let total_mem = st.sys.total_memory();
        let used_mem = st.sys.used_memory();
        // 总内存读不到（0）时占比记 0，避免 0/0 得到 NaN 污染历史与图表
        let mem_pct = if total_mem == 0 {
            0.0
        } else {
            used_mem as f64 / total_mem as f64 * 100.0
        };

        // 平台内存分类统计 + 交换空间 / 内存压力（Windows 合并为一次 GetPerformanceInfo）
        let (vm, extra) = metrics::vm_and_extra(total_mem);

        // received()/transmitted() 是自上次刷新以来的差分字节，除以实测间隔即速率
        let (mut rx, mut tx) = (0u64, 0u64);
        for (name, data) in st.nets.iter() {
            if name.starts_with("lo") {
                continue; // 排除回环接口
            }
            rx += data.received();
            tx += data.transmitted();
        }

        let rx_total = accumulate_total(RX_TOTAL.load(Ordering::Relaxed), rx);
        let tx_total = accumulate_total(TX_TOTAL.load(Ordering::Relaxed), tx);
        RX_TOTAL.store(rx_total, Ordering::Relaxed);
        TX_TOTAL.store(tx_total, Ordering::Relaxed);

        // 磁盘读写速率：平台累计字节差分（macOS IOKit 注册表 / Windows 进程 IO 汇总）
        let (disk_read, disk_write) = metrics::disk_rates();

        // 每核利用率：一次系统调用级别的读取，不枚举进程
        let cores = metrics::per_core_split();
        *CORES.lock().unwrap() = cores;
        let gb = |b: u64| b as f64 / 1024.0 / 1024.0 / 1024.0;
        let now = now_secs();
        let self_pid = std::process::id();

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
                // 第一遍只收集轻量元组（不分配字符串 / 路径，exe 仅借用），
                // 排序截断到上限后再构造 DetailRow 与字符串
                let mut rows: Vec<ProcLite> = st
                    .sys
                    .processes()
                    .values()
                    .filter(|p| p.pid().as_u32() != self_pid)
                    .map(|p| {
                        (
                            p.pid().as_u32(),
                            p.cpu_usage(),
                            p.memory(),
                            p.exe(),
                            owned_by_me(p),
                            proc_uptime(p, now),
                        )
                    })
                    .collect();
                if kind == 0 {
                    rows.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
                } else {
                    rows.sort_by_key(|a| std::cmp::Reverse(a.2));
                }
                rows.truncate(PROC_LIST_MAX);
                let list: Vec<DetailRow> = rows
                    .into_iter()
                    .filter_map(|(pid, cpu, mem, exe, mine, uptime)| {
                        let p = st.sys.process(Pid::from_u32(pid))?;
                        // 每进程至多一次 to_string_lossy
                        let full_name = p.name().to_string_lossy().into_owned();
                        let value = if kind == 0 {
                            if warmed {
                                format!("{:.1}%", cpu)
                            } else {
                                "—".into()
                            }
                        } else {
                            format!("{:.2} GB", mem as f64 / 1024.0 / 1024.0 / 1024.0)
                        };
                        Some(DetailRow {
                            metric: if kind == 0 { cpu as f64 } else { mem as f64 },
                            name: truncate(&full_name, 30),
                            full_name,
                            value,
                            pid: Some(pid),
                            exe: exe.map(Path::to_path_buf),
                            mine,
                            uptime,
                        })
                    })
                    .collect();
                *DETAIL_ROWS.lock().unwrap() = Some(list.into());
                mark_detail_loaded(kind);
            }
            3 => {
                // 磁盘明细：平台每进程累计字节差分（首轮仅记基线，不发布行）
                st.sys.refresh_processes(ProcessesToUpdate::All, true);
                // Windows：一次 NtQuerySystemInformation 解析同时得到全盘汇总与每进程 IO
                #[cfg(target_os = "windows")]
                let win_io = metrics::process_io();
                let mut guard = DISK_PROC_PREV.lock().unwrap();
                let prev = guard.get_or_insert_with(HashMap::new);
                let mut cur: HashMap<u32, (u64, u64)> = HashMap::new();
                // 第一遍只收集 (pid, 读速率, 写速率)，排序截断后再构造 DetailRow
                let mut rows_disk: Vec<(u32, f64, f64)> = Vec::new();
                for p in st.sys.processes().values() {
                    let pid = p.pid().as_u32();
                    if pid == self_pid {
                        continue;
                    }
                    #[cfg(target_os = "macos")]
                    // SAFETY: 主线程调用，pid 来自 sysinfo 进程表
                    let io = unsafe { metrics::proc_disk_io(pid) };
                    #[cfg(target_os = "windows")]
                    let io = win_io.as_ref().and_then(|m| m.per_pid.get(&pid).copied());
                    if let Some((r, w)) = io {
                        if let Some((pr, pw)) = prev.get(&pid) {
                            let dr = r.saturating_sub(*pr) as f64 / dt;
                            let dw = w.saturating_sub(*pw) as f64 / dt;
                            if dr > 0.0 || dw > 0.0 {
                                rows_disk.push((pid, dr, dw));
                            }
                        }
                        cur.insert(pid, (r, w));
                    }
                }
                *prev = cur;
                drop(guard);
                rows_disk.sort_by(|a, b| {
                    (b.1 + b.2)
                        .partial_cmp(&(a.1 + a.2))
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                rows_disk.truncate(PROC_LIST_MAX);
                let list: Vec<DetailRow> = rows_disk
                    .into_iter()
                    .filter_map(|(pid, dr, dw)| {
                        let p = st.sys.process(Pid::from_u32(pid))?;
                        let full_name = p.name().to_string_lossy().into_owned();
                        Some(DetailRow {
                            metric: dr + dw,
                            name: truncate(&full_name, 30),
                            full_name,
                            value: format!("↓{} ↑{}", fmt_speed(dr), fmt_speed(dw)),
                            pid: Some(pid),
                            exe: p.exe().map(Path::to_path_buf),
                            mine: owned_by_me(p),
                            uptime: proc_uptime(p, now),
                        })
                    })
                    .collect();
                *DETAIL_ROWS.lock().unwrap() = Some(list.into());
                mark_detail_loaded(3);
            }
            #[cfg(target_os = "windows")]
            2 => {
                // 网络明细：每网卡速率（sysinfo received/transmitted 是上次刷新以来的差分字节）
                // 无每进程口径（需 ETW，常驻开销过大），不枚举进程，保持零额外开销
                let mut adapters: Vec<NetAdapterRow> = Vec::new();
                let mut list: Vec<DetailRow> = Vec::new();
                for (name, data) in st.nets.iter().filter(|(name, _)| !name.starts_with("lo")) {
                    let rx = data.received() as f64 / dt;
                    let tx = data.transmitted() as f64 / dt;
                    adapters.push(NetAdapterRow {
                        name: name.clone(),
                        rx,
                        tx,
                    });
                    let full_name = name.clone();
                    list.push(DetailRow {
                        name: truncate(&full_name, 30),
                        full_name,
                        value: format!("↓{} ↑{}", fmt_speed(rx), fmt_speed(tx)),
                        pid: None,
                        exe: None,
                        metric: (data.received() + data.transmitted()) as f64,
                        mine: false,
                        uptime: None,
                    });
                }
                adapters.sort_by(|a, b| {
                    (b.rx + b.tx)
                        .partial_cmp(&(a.rx + a.tx))
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| a.name.cmp(&b.name))
                });
                *NET_ADAPTERS.lock().unwrap() = adapters;
                *DETAIL_ROWS.lock().unwrap() = Some(list.into());
                mark_detail_loaded(2);
            }
            #[cfg(target_os = "macos")]
            2 => {
                // 每网卡速率：sysctl(NET_RT_IFLIST2) 64 位计数差分（与 netstat 同源）
                *NET_ADAPTERS.lock().unwrap() = metrics::net_adapter_rates();
                // 网络明细：NET_STATS（后台 nettop 发布）→ 补 exe / uptime
                st.sys.refresh_processes(ProcessesToUpdate::All, true);
                let stats = NET_STATS.lock().unwrap().clone();
                let list: Vec<DetailRow> = stats
                    .into_iter()
                    .map(|st_net| {
                        let proc = st.sys.process(Pid::from_u32(st_net.pid));
                        let display = truncate(&st_net.name, 30);
                        let exe = proc.and_then(|p| p.exe().map(Path::to_path_buf));
                        let mine = proc.is_some_and(owned_by_me);
                        let uptime = proc.and_then(|p| proc_uptime(p, now));
                        // 图标在渲染时经 icons::app_icon 惰性提取
                        DetailRow {
                            name: display,
                            full_name: st_net.name,
                            value: st_net.text,
                            pid: Some(st_net.pid),
                            exe,
                            metric: 0.0,
                            mine,
                            uptime,
                        }
                    })
                    .collect();
                *DETAIL_ROWS.lock().unwrap() = Some(list.into());
                mark_detail_loaded(2);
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
            mem_used_gb: used_mem as f64 / 1024.0 / 1024.0 / 1024.0,
            mem_total_gb: total_mem as f64 / 1024.0 / 1024.0 / 1024.0,
            wired_gb: vm.wired as f64 / 1024.0 / 1024.0 / 1024.0,
            active_gb: vm.active as f64 / 1024.0 / 1024.0 / 1024.0,
            compressed_gb: vm.compressed as f64 / 1024.0 / 1024.0 / 1024.0,
            avail_gb: vm.avail as f64 / 1024.0 / 1024.0 / 1024.0,
            rx: rx as f64 / dt,
            tx: tx as f64 / dt,
            rx_total,
            tx_total,
            disk_read,
            disk_write,
            swap_used_gb: extra.swap_used.map(gb),
            swap_total_gb: extra.swap_total.map(gb),
            mem_pressure: extra.pressure,
            thermal: metrics::thermal_state(),
            power,
            sampled: true,
        }
    });

    *SNAPSHOT.lock().unwrap() = snap;

    let mut guard = HIST.lock().unwrap();
    record_hist(&mut guard, &snap, hist_max());
    drop(guard);

    // 阈值告警：磁盘容量每 DISK_CHECK_TICKS 轮读一次（卷枚举很轻，但不进 2s 高频路径）
    if n % crate::alert::DISK_CHECK_TICKS == 0 {
        let vols = volumes();
        *DISK_FREE.lock().unwrap() = crate::alert::worst_free_pct(&vols);
        *VOLUMES.lock().unwrap() = vols;
    }
    let disk_free_pct = *DISK_FREE.lock().unwrap();
    crate::alert::observe_tick(
        n,
        &crate::alert::Readings {
            cpu: snap.cpu,
            mem_pressure: snap.mem_pressure,
            disk_free_pct,
        },
    );
}

/// 采样轮次计数（告警静默期 / 磁盘检查间隔的时间基准）
static TICK_NO: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// 最近一次检查得到的最低剩余空间百分比（None = 尚未检查或无卷）
static DISK_FREE: Mutex<Option<f64>> = Mutex::new(None);

/// 本次运行累计流量计数基线（字节）
static RX_TOTAL: AtomicU64 = AtomicU64::new(0);
static TX_TOTAL: AtomicU64 = AtomicU64::new(0);

/// 电池状态刷新间隔（tick）：5 × 2s = 10s；期间复用缓存
const POWER_REFRESH_TICKS: u64 = 5;
/// 缓存：(上次读取的 tick, 电池状态)
static POWER_CACHE: Mutex<Option<(u64, Option<PowerStatus>)>> = Mutex::new(None);

/// 是否到了重新读取电池状态的 tick（纯函数便于单测）
fn power_refresh_due(last: Option<u64>, now: u64) -> bool {
    last.is_none_or(|l| now.saturating_sub(l) >= POWER_REFRESH_TICKS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_split_is_share_of_total_ticks() {
        let (u, s) = cpu_split_pct(30, 10, 60);
        assert!((u - 30.0).abs() < 1e-4 && (s - 10.0).abs() < 1e-4);
        assert_eq!(cpu_split_pct(0, 0, 0), (0.0, 0.0));
    }

    #[test]
    fn core_mean_matches_total_when_both_come_from_the_same_ticks() {
        // 4 核各自的 (忙碌 tick, 总 tick) 差分；总使用率由同一批 tick 求和得到
        let deltas = [(30u64, 100u64), (70, 100), (0, 100), (100, 100)];
        let cores: Vec<f32> = deltas.iter().map(|&(b, t)| busy_pct(b, t)).collect();
        let (busy, total) = deltas.iter().fold((0, 0), |(a, c), &(b, t)| (a + b, c + t));
        let (u, s) = cpu_split_pct(busy, 0, total - busy);
        let gap = core_mean_gap(&cores, u + s).expect("有每核数据");
        assert!(gap < 1e-3, "同源口径下偏差应为 0，实得 {gap}");
        // 口径不一致（总量偏离每核平均超过容差）必须被识别
        assert!(core_mean_gap(&[10.0, 10.0], 60.0).is_some_and(|g| g > CORE_MEAN_TOLERANCE));
        assert_eq!(core_mean_gap(&[], 50.0), None);
    }

    #[test]
    fn uptime_is_unknown_when_start_time_is_missing() {
        assert_eq!(uptime_secs(0, 1_000), None);
        assert_eq!(uptime_secs(400, 1_000), Some(600));
        // 启动时间晚于当前时刻（时钟回拨）时饱和为 0，不下溢
        assert_eq!(uptime_secs(2_000, 1_000), Some(0));
    }

    #[test]
    fn hist_keeps_only_window_points() {
        let mut h = Hist::default();
        let mut s = Snapshot::default();
        for i in 0..10 {
            s.cpu = i as f32;
            record_hist(&mut h, &s, 4);
        }
        assert_eq!(
            h.cpu.iter().copied().collect::<Vec<_>>(),
            vec![6.0, 7.0, 8.0, 9.0]
        );
        assert_eq!(h.mem.len(), 4);
    }

    #[test]
    fn peak_reports_first_maximum_position() {
        let q: VecDeque<f32> = [3.0, 9.0, 1.0, 9.0, 2.0].into_iter().collect();
        assert_eq!(peak_of(&q), Some((9.0, 1)));
        assert_eq!(peak_of(&VecDeque::new()), None);
    }

    #[test]
    fn dump_json_is_well_formed_and_nan_free() {
        let mut h = Hist::default();
        h.cpu.push_back(12.5);
        h.mem.push_back(f32::NAN);
        let s = Snapshot {
            cpu: 12.5,
            ..Default::default()
        };
        let json = dump_json(&s, &h, &[], &[]);
        assert!(json.starts_with("{\"snapshot\":{\"cpu\":12.5"));
        assert!(json.contains("\"cpu\":[12.5]"));
        assert!(json.contains("\"mem\":[null]"));
        assert_eq!(json.matches('{').count(), json.matches('}').count());
    }

    #[test]
    fn kernel_pressure_levels_map_and_unknown_is_none() {
        assert_eq!(pressure_from_kernel_level(1), Some(MemPressure::Normal));
        assert_eq!(pressure_from_kernel_level(2), Some(MemPressure::Warn));
        assert_eq!(pressure_from_kernel_level(4), Some(MemPressure::Critical));
        assert_eq!(pressure_from_kernel_level(3), None);
    }

    #[test]
    fn commit_ratio_drives_windows_pressure() {
        assert_eq!(pressure_from_commit(50, 100), Some(MemPressure::Normal));
        assert_eq!(pressure_from_commit(80, 100), Some(MemPressure::Warn));
        assert_eq!(pressure_from_commit(95, 100), Some(MemPressure::Critical));
        assert_eq!(pressure_from_commit(1, 0), None);
    }

    #[test]
    fn busy_and_capacity_guard_zero_totals() {
        assert_eq!(busy_pct(0, 0), 0.0);
        assert!((busy_pct(25, 100) - 25.0).abs() < 1e-4);
        assert_eq!(capacity_used_pct(0, 0), None);
        assert!((capacity_used_pct(200, 50).unwrap() - 75.0).abs() < 1e-9);
    }

    #[test]
    fn internal_apfs_mounts_are_hidden() {
        assert!(is_internal_mount("/System/Volumes/Data"));
        assert!(is_internal_mount("/dev"));
        assert!(!is_internal_mount("/"));
        assert!(!is_internal_mount("/Volumes/External"));
    }

    #[test]
    fn totals_saturate_and_accumulate() {
        assert_eq!(accumulate_total(0, 100), 100);
        assert_eq!(accumulate_total(100, 250), 350);
        assert_eq!(accumulate_total(u64::MAX, 1), u64::MAX);
    }

    #[test]
    fn power_cache_refreshes_every_five_ticks() {
        assert!(power_refresh_due(None, 0));
        assert!(!power_refresh_due(Some(0), 4));
        assert!(power_refresh_due(Some(0), 5));
        assert!(!power_refresh_due(Some(5), 9));
        assert!(power_refresh_due(Some(5), 10));
        // 时钟回拨 / tick 重置不触发下溢
        assert!(!power_refresh_due(Some(100), 50));
    }

    #[test]
    fn adapter_rates_diff_fake_counters_and_sort_by_total() {
        let mut prev = HashMap::new();
        prev.insert("en0".to_string(), (1_000u64, 2_000u64));
        prev.insert("utun0".to_string(), (500u64, 0u64));
        let cur = vec![
            ("en0".to_string(), 3_000u64, 2_500u64),
            ("utun0".to_string(), 500u64, 4_500u64),
            ("newif".to_string(), 100u64, 100u64), // 无基线：跳过
        ];
        let rows = adapter_rates(&prev, &cur, 2.0);
        assert_eq!(rows.len(), 2);
        // utun0 总速率 (0 + 2250) 大于 en0 (1000 + 250)
        assert_eq!(rows[0].name, "utun0");
        assert_eq!(rows[0].rx, 0.0);
        assert_eq!(rows[0].tx, 2250.0);
        assert_eq!(rows[1].name, "en0");
        assert_eq!(rows[1].rx, 1000.0);
        assert_eq!(rows[1].tx, 250.0);
        // 计数回绕 / 重置时饱和为 0 而不是负数或巨值
        let prev2 = HashMap::from([("en0".to_string(), (5_000u64, 5_000u64))]);
        let cur2 = vec![("en0".to_string(), 10u64, 10u64)];
        let rows2 = adapter_rates(&prev2, &cur2, 0.0);
        assert_eq!((rows2[0].rx, rows2[0].tx), (0.0, 0.0));
    }

    #[test]
    fn dump_json_outputs_totals_and_power() {
        let s = Snapshot {
            rx_total: 123,
            tx_total: 456,
            power: Some(PowerStatus {
                percent: Some(87.5),
                charging: true,
                on_ac: true,
            }),
            ..Default::default()
        };
        let json = dump_json(&s, &Hist::default(), &[], &[]);
        assert!(json.contains("\"rx_total\":123"));
        assert!(json.contains("\"tx_total\":456"));
        assert!(json.contains("\"power\":{\"percent\":87.5,\"charging\":true,\"on_ac\":true}"));
        // 无电池 → null
        let none = dump_json(&Snapshot::default(), &Hist::default(), &[], &[]);
        assert!(none.contains("\"power\":null"));
    }

    #[test]
    fn json_string_escapes_quotes_backslashes_and_control_chars() {
        assert_eq!(json_string("plain"), "\"plain\"");
        assert_eq!(json_string("a\"b"), r#""a\"b""#);
        assert_eq!(json_string("a\\b"), r#""a\\b""#);
        assert_eq!(
            json_string("line\n\ttab\r\u{1}\u{1f}"),
            r#""line\n\ttab\r\u0001\u001f""#
        );
        // 非 ASCII 字符（中文 / emoji）保持 UTF-8 原样，无需转义
        assert_eq!(json_string("磁盘"), "\"磁盘\"");
    }

    #[test]
    fn dump_json_escapes_volume_mounts_as_valid_json() {
        let json = dump_json(
            &Snapshot {
                mem_pressure: Some(MemPressure::Normal),
                ..Default::default()
            },
            &Hist::default(),
            &[],
            &[Volume {
                mount: "/Volumes/a\"b\\c\n\t\u{1}".into(),
                total: 100,
                avail: 25,
            }],
        );
        assert!(json.contains(r#""mount":"/Volumes/a\"b\\c\n\t\u0001""#));
        assert!(json.contains("\"mem_pressure\":\"normal\""));
        // 结构仍然完整：对象括号配对，无裸换行/裸控制字符
        assert_eq!(json.matches('{').count(), json.matches('}').count());
        assert!(json.chars().all(|c| c >= ' '));
    }

    #[test]
    fn dump_json_reports_unknown_pressure_as_null() {
        let json = dump_json(
            &Snapshot::default(),
            &Hist::default(),
            &[12.0],
            &[Volume {
                mount: "/".into(),
                total: 100,
                avail: 25,
            }],
        );
        assert!(json.contains("\"mem_pressure\":null"));
        assert!(json.contains("\"swap_used_gb\":null"));
        assert!(json.contains("\"cores\":[12]"));
        assert!(json.contains("\"used_pct\":75"));
    }
}
