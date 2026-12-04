//! 网速测试的非 macOS 空实现（与 `nettest.rs` 同名同 API）。
//!
//! 测速依赖 macOS 专有能力：`networkQuality` 子进程与 `sysctl(NET_RT_IFLIST2)`
//! 实时网卡计数。其他平台挂载本桩，UI 层代码原样编译、无需 cfg；
//! `SUPPORTED == false` 时界面不显示测速入口。

use std::time::Instant;

/// 本平台是否支持测速（UI 据此决定是否显示入口）
pub const SUPPORTED: bool = false;

/// 当前在跑的测试种类
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Bandwidth,
    Targets,
}

/// 失败原因（与 macOS 实现同形，供界面统一渲染）
#[derive(Clone, Copy, Debug)]
pub enum Fail {
    Timeout,
    Dns,
    Connect,
    Tls,
    Reset,
    Http(u16),
    Parse,
    Tool,
    Other(i32),
}

/// 单目标测量结果
#[derive(Clone, Copy, Debug)]
pub struct Metric {
    pub ttfb_ms: f64,
    pub bps: f64,
}

/// 单目标行状态
#[derive(Clone, Copy, Debug)]
pub enum RowState {
    Pending,
    Running,
    Done(Metric),
    Failed(Fail),
}

/// 整机测速结果
#[derive(Clone, Copy, Debug)]
pub struct BandResult {
    pub down_bps: f64,
    pub up_bps: f64,
    pub rtt_ms: f64,
    pub rpm: f64,
}

/// 测速期间的实时速率
#[derive(Clone, Copy, Debug, Default)]
pub struct Live {
    pub down_bps: f64,
    pub up_bps: f64,
    pub peak_down: f64,
}

/// 测速目标（界面按中英文名展示）
pub struct Target {
    pub zh: &'static str,
    pub en: &'static str,
    pub url: &'static str,
}

/// 目标列表：与 macOS 实现保持同样的条目，界面布局不变
pub const TARGETS: [Target; 5] = [
    Target {
        zh: "GitHub",
        en: "GitHub",
        url: "",
    },
    Target {
        zh: "GitHub Raw",
        en: "GitHub Raw",
        url: "",
    },
    Target {
        zh: "npm 官方源",
        en: "npm registry",
        url: "",
    },
    Target {
        zh: "npmmirror 镜像",
        en: "npmmirror",
        url: "",
    },
    Target {
        zh: "crates.io",
        en: "crates.io",
        url: "",
    },
];

/// 状态快照
#[derive(Clone)]
pub struct State {
    pub running: Option<Kind>,
    pub band: Option<BandResult>,
    pub band_fail: Option<Fail>,
    pub rows: Vec<RowState>,
    pub started: Option<Instant>,
}

static STATE: std::sync::Mutex<State> = std::sync::Mutex::new(State {
    running: None,
    band: None,
    band_fail: None,
    rows: Vec::new(),
    started: None,
});

/// 当前状态快照
pub fn state() -> State {
    STATE.lock().unwrap().clone()
}

/// 是否有测试在跑（本平台恒为 false）
pub fn is_running() -> bool {
    false
}

/// 当前实时速率（本平台恒为零）
pub fn live() -> Live {
    Live::default()
}

/// 开始测速：本平台不支持，空实现
pub fn start(_kind: Kind) {}

/// 中止测速：本平台无测试在跑，空实现
pub fn abort() {}
