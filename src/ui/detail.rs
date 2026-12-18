//! 资源详情视图：CPU / 内存 / 网络 / 磁盘四套布局，含趋势图、峰值标注、每核 / 热压力 /
//! 内存压力 / 交换空间 / 磁盘卷容量，以及可排序搜索的进程明细。

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::theme::Theme;
use gpui_kit::component::{Disableable, Icon, Sizable};
use gpui_kit::{
    Context, Div, Hsla, IntoElement, ParentElement, SharedString, Styled, div, px, relative, rgb,
};

use super::procs::{self, ProcUi};
use super::{PanelView, Resource, View};
use crate::alert;
use crate::app;
use crate::disk_scan::{self, DirUsage, ScanState};
use crate::fmt::fmt_speed;
use crate::i18n::tr;
use crate::nettest;
use crate::ports::{self, Listener};
use crate::sampler::{self, MemPressure, Snapshot, ThermalState};
use crate::thermal;

/// 磁盘卷容量最多展示的卷数（超出的卷汇总为「另有 N 个卷」一行，避免面板过高）
const VOLUME_ROWS: usize = 4;
/// 监听端口列表最多展示条数（其余汇总为「还有 N 条」，避免撑破详情页）
const PORTS_SHOW_MAX: usize = 10;
/// 每网卡明细最多展示条数（多余网卡汇总提示）
const ADAPTER_SHOW_MAX: usize = 6;
/// 目录占用扫描结果最多展示条数（后端最多 Top 20，其余汇总提示）
const SCAN_SHOW_MAX: usize = 8;
/// 温度历史采样间隔（秒，与 thermal 后台采样节拍一致）
const TEMP_SAMPLE_SECS: f64 = 3.0;
/// 温度趋势图高度（像素）
const TEMP_CHART_H: f32 = 64.0;

/// 监听端口查询状态（默认 Idle，用户点击后才发起后台查询）
#[derive(Clone)]
enum PortsState {
    Idle,
    Loading,
    Ready(Vec<Listener>),
    Failed(String),
}

static PORTS_STATE: Mutex<PortsState> = Mutex::new(PortsState::Idle);
/// 查询代数号：发起 / 清理时递增，旧线程的结果据此丢弃（不写回过期数据）
static PORTS_GEN: AtomicU64 = AtomicU64::new(0);

/// 当前读取端口状态（克隆后立即释放锁，渲染链中不持锁构建 UI）
fn ports_snapshot() -> PortsState {
    PORTS_STATE.lock().unwrap().clone()
}

/// 发起一次监听端口查询：lsof / Windows API 在后台线程执行，绝不阻塞渲染主线程
fn request_ports() {
    let gen = PORTS_GEN.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
    *PORTS_STATE.lock().unwrap() = PortsState::Loading;
    std::thread::spawn(move || {
        let result = ports::list();
        if PORTS_GEN.load(Ordering::SeqCst) != gen {
            return;
        }
        let mut state = PORTS_STATE.lock().unwrap();
        // 持锁后再校验一次：清理 / 新请求可能发生在两次校验之间
        if PORTS_GEN.load(Ordering::SeqCst) != gen {
            return;
        }
        *state = match result {
            Ok(items) => PortsState::Ready(items),
            Err(msg) => PortsState::Failed(msg),
        };
    });
}

/// 清空监听端口状态并使挂起查询失效（离开网络详情 / 切换视图 / 面板收起时调用）
pub(super) fn clear_ports() {
    PORTS_GEN.fetch_add(1, Ordering::SeqCst);
    *PORTS_STATE.lock().unwrap() = PortsState::Idle;
}

/// 目录占用扫描的目标卷（disk_scan 状态是全局单任务，Running / Failed 不含路径，
/// 由 UI 记录所点卷以便与卷行对应）
static SCAN_TARGET: Mutex<Option<String>> = Mutex::new(None);

fn scan_target() -> Option<String> {
    SCAN_TARGET.lock().unwrap().clone()
}

/// 清空目录扫描目标卷记录（离开磁盘详情 / 面板收起时调用）
pub(super) fn clear_scan_target() {
    *SCAN_TARGET.lock().unwrap() = None;
}

/// 路径是否指向同一个卷（忽略末尾分隔符差异，根路径保持原样比较）
fn same_mount(a: &str, b: &str) -> bool {
    fn norm(s: &str) -> &str {
        if s == "/" {
            s
        } else {
            s.trim_end_matches(['/', '\\'])
        }
    }
    norm(a) == norm(b)
}

/// 共享卡片外壳（定义在 ui/mod.rs；speedtest 视图经本模块复用）
pub(super) use super::card_shell;

pub fn render(
    cx: &mut Context<PanelView>,
    theme: &Theme,
    resource: Resource,
    s: &Snapshot,
    ui: &mut ProcUi,
) -> Div {
    // 明细行以 Arc 共享只读切片取用，避免每帧整表克隆
    let rows = sampler::detail_rows_arc();
    let sampled = s.sampled;

    let mut root = div()
        .flex()
        .flex_col()
        .gap_3()
        // 头部：返回 + 资源名
        .child(
            div()
                .flex()
                .justify_between()
                .items_center()
                .mb_2()
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .items_center()
                        .child(super::back_button(
                            tr("返回主页", "Back to home"),
                            cx.listener(|this, _, window, cx| {
                                this.apply_view(View::Home);
                                app::set_panel_frame(window, app::VIEW_HOME_H);
                                cx.notify();
                            }),
                        ))
                        .child(
                            div()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .child(resource.title()),
                        ),
                )
                // 网络详情头部右侧：测速入口（测速是 macOS 能力，其他平台由
                // nettest::SUPPORTED 关闭，UI 层不写平台 cfg）
                .children((resource == Resource::Network && nettest::SUPPORTED).then(|| {
                    Button::new("speedtest-btn")
                        .ghost()
                        .compact()
                        .icon(IconName::Gauge)
                        .label(tr("测速", "Speed test"))
                        .tooltip(tr("打开网络测速", "Open speed test"))
                        .accessibility_label(tr("打开网络测速", "Open speed test"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.apply_view(View::SpeedTest);
                            app::set_panel_frame(window, app::view_h(&View::SpeedTest));
                            cx.notify();
                        }))
                })),
        );

    match resource {
        Resource::Cpu => {
            // 只为当前资源取历史（网络详情没有任何趋势图，不读历史）
            let hist = sampler::hist();
            let temps = thermal::temps();
            let temp_hist = thermal::temps_history();
            let mut usage = card_shell(theme)
                .child(caption_row(theme, tr("使用率", "Usage"), temps.cpu))
                .child(super::big_value(
                    theme,
                    if sampled {
                        format!("{:.0}%", s.cpu)
                    } else {
                        "—".into()
                    },
                ))
                // 用户态 / 系统态图例（配色与折线一致，参考系统活动监视器）
                .child(super::legend_row(
                    theme,
                    rgb(0x0a84ff).into(),
                    tr("用户", "User"),
                    if sampled {
                        format!("{:.1}%", s.cpu_user)
                    } else {
                        "—".into()
                    },
                ))
                .child(super::legend_row(
                    theme,
                    rgb(0xff453a).into(),
                    tr("系统", "System"),
                    if sampled {
                        format!("{:.1}%", s.cpu_sys)
                    } else {
                        "—".into()
                    },
                ));
            // 热压力等级：仅 macOS 有（NSProcessInfo.thermalState），读不到不显示
            if let Some(t) = s.thermal {
                let (color, label) = thermal_style(theme, t);
                usage = usage.child(super::legend_row(
                    theme,
                    color,
                    tr("热压力", "Thermal"),
                    label.into(),
                ));
            }
            usage = usage
                .child(super::cpu_trend_chart(super::cpu_points(&hist), 160.0))
                .child(peak_caption(
                    theme,
                    &hist.cpu,
                    |v| format!("{v:.0}%"),
                    tr("峰值", "Peak"),
                ));
            // 温度趋势：仅在传感器有历史有效点时展示，读不到绝不编造
            if !temp_hist.is_empty() {
                usage = usage.child(temp_section(theme, &temp_hist, temps.cpu));
            }
            root = root
                .child(usage)
                .child(cores_card(theme, &sampler::core_usage()))
                .child(procs::list_card(
                    cx,
                    theme,
                    tr("进程 Top · CPU 占用", "Top processes · CPU"),
                    Resource::Cpu,
                    &rows,
                    ui,
                ));
        }
        Resource::Memory => {
            let hist = sampler::hist();
            let total_gb = s.mem_total_gb.max(0.001);
            let mem_segs = sampler::mem_segments(s);
            let mut usage = card_shell(theme)
                .child(caption(theme, tr("使用率", "Usage")))
                .child(super::big_value(
                    theme,
                    if sampled {
                        format!("{:.0}%", s.mem_pct)
                    } else {
                        "—".into()
                    },
                ));
            // 内存压力等级（macOS 内核压力、Windows 提交余量）：读不到不显示
            if let Some(p) = s.mem_pressure {
                let (color, label) = pressure_style(theme, p);
                usage = usage.child(super::legend_row(
                    theme,
                    color,
                    tr("内存压力", "Memory pressure"),
                    label.into(),
                ));
            }
            // 分段堆叠条（分段口径随平台，见 sampler::mem_segments）
            let mut seg_bar = div()
                .flex()
                .w_full()
                .h(px(10.))
                .rounded(px(5.))
                .overflow_hidden()
                .bg(theme.muted);
            if sampled {
                seg_bar = seg_bar.children(mem_segs.iter().map(|m| {
                    div()
                        .h(px(10.))
                        .w(relative(((m.gb / total_gb).clamp(0.0, 1.0)) as f32))
                        .bg(rgb(m.color))
                }));
            }
            usage = usage
                .child(seg_bar)
                .children(mem_segs.iter().map(|m| {
                    super::legend_row(
                        theme,
                        rgb(m.color).into(),
                        m.label,
                        if sampled {
                            format!("{:.2} GB", m.gb)
                        } else {
                            "—".into()
                        },
                    )
                }));
            // 交换空间：读不到不显示；总量为 0 表示未启用
            if let Some(total) = s.swap_total_gb {
                let value = match s.swap_used_gb {
                    _ if total <= 0.0 => tr("未启用", "Not in use").into(),
                    Some(used) => format!("{used:.2} / {total:.2} GB"),
                    None => "—".into(),
                };
                usage = usage.child(super::legend_row(
                    theme,
                    theme.muted_foreground,
                    tr("交换空间", "Swap"),
                    value,
                ));
            }
            usage = usage
                .child(super::trend_chart(
                    super::mem_points(&hist),
                    rgb(0x30d158).into(),
                    tr("内存", "Memory"),
                    120.0,
                ))
                .child(peak_caption(
                    theme,
                    &hist.mem,
                    |v| format!("{v:.0}%"),
                    tr("峰值", "Peak"),
                ));
            root = root.child(usage).child(procs::list_card(
                cx,
                theme,
                tr("进程 Top · 内存占用", "Top processes · Memory"),
                Resource::Memory,
                &rows,
                ui,
            ));
        }
        Resource::Network => {
            // Windows：无每进程速率的轻量来源，明细为网卡级速率；macOS：每进程速率（nettop）
            let is_adapter_list = procs::is_adapter_list(resource);
            let net_list_title = if is_adapter_list {
                tr("网卡速率", "Network adapters")
            } else {
                tr("应用网络占用", "Per-app network")
            };
            // 本次运行累计收发（顺序约定：上行 tx 在前、下行 rx 在后）
            let live = card_shell(theme)
                .child(caption(theme, tr("实时速率", "Live rate")))
                .child(super::net_row(
                    theme,
                    IconName::ArrowUp,
                    rgb(0xff9f0a).into(),
                    tr("发送", "Upload"),
                    if sampled {
                        fmt_speed(s.tx)
                    } else {
                        "—".into()
                    },
                ))
                .child(super::net_row(
                    theme,
                    IconName::ArrowDown,
                    rgb(0x64d2ff).into(),
                    tr("接收", "Download"),
                    if sampled {
                        fmt_speed(s.rx)
                    } else {
                        "—".into()
                    },
                ))
                .child(caption(theme, tr("本次运行累计", "Since launch")))
                .child(super::net_row(
                    theme,
                    IconName::ArrowUp,
                    rgb(0xff9f0a).into(),
                    tr("累计发送", "Uploaded"),
                    if sampled {
                        super::fmt_bytes(s.tx_total)
                    } else {
                        "—".into()
                    },
                ))
                .child(super::net_row(
                    theme,
                    IconName::ArrowDown,
                    rgb(0x64d2ff).into(),
                    tr("累计接收", "Downloaded"),
                    if sampled {
                        super::fmt_bytes(s.rx_total)
                    } else {
                        "—".into()
                    },
                ));
            root = root
                .child(live)
                .child(adapters_card(theme))
                .child(ports_card(cx, theme))
                .child(procs::list_card(
                    cx,
                    theme,
                    net_list_title,
                    Resource::Network,
                    &rows,
                    ui,
                ));
        }
        Resource::Disk => {
            let hist = sampler::hist();
            let (disk_read, disk_write) = super::disk_values(&hist);
            let temps = thermal::temps();
            root = root
                .child(
                    card_shell(theme)
                        .child(caption_row(theme, tr("IO 速率", "I/O rate"), temps.disk))
                        .child(super::disk_io_chart(disk_read, disk_write, 140.0))
                        .child(super::legend_row(
                            theme,
                            rgb(0xbf5af2).into(),
                            tr("读取", "Read"),
                            if sampled {
                                fmt_speed(s.disk_read)
                            } else {
                                "—".into()
                            },
                        ))
                        .child(super::legend_row(
                            theme,
                            rgb(0xff375f).into(),
                            tr("写入", "Write"),
                            if sampled {
                                fmt_speed(s.disk_write)
                            } else {
                                "—".into()
                            },
                        ))
                        .child(peak_caption(
                            theme,
                            &hist.disk_read,
                            |v| fmt_speed(v as f64),
                            tr("读取峰值", "Read peak"),
                        ))
                        .child(peak_caption(
                            theme,
                            &hist.disk_write,
                            |v| fmt_speed(v as f64),
                            tr("写入峰值", "Write peak"),
                        )),
                )
                .child(volumes_card(cx, theme, &sampler::volume_list()))
                .child(procs::list_card(
                    cx,
                    theme,
                    tr("进程 Top · 磁盘 IO", "Top processes · Disk I/O"),
                    Resource::Disk,
                    &rows,
                    ui,
                ));
        }
    }

    root
}

/// 说明行：左侧标题，右侧温度徽标。
/// 无传感器 / 尚未采样到时不显示徽标——不编造数值，也不占位误导
fn caption_row(theme: &Theme, text: &'static str, temp: Option<f64>) -> Div {
    div()
        .flex()
        .justify_between()
        .items_center()
        .child(caption(theme, text))
        .children(temp.map(|c| {
            div()
                .flex()
                .gap_1()
                .items_center()
                .child(
                    Icon::new(IconName::Thermometer)
                        .size(px(12.))
                        .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme.foreground)
                        .child(SharedString::from(format!("{c:.0}°C"))),
                )
        }))
}

/// 说明文字（speedtest 视图复用；11–12px 层级）
pub(super) fn caption(theme: &Theme, text: &'static str) -> impl IntoElement {
    div()
        .text_size(px(12.))
        .text_color(theme.muted_foreground)
        .child(text)
}

/// 峰值标注：窗口内最大值 + 发生在多久之前（窗口为空时显示 —）
fn peak_caption(
    theme: &Theme,
    q: &VecDeque<f32>,
    fmt: impl Fn(f32) -> String,
    label: &'static str,
) -> impl IntoElement {
    let text = sampler::peak_of(q)
        .map(|(v, ix)| format!("{label} {} · {}", fmt(v), ago_text(q.len() - 1 - ix)))
        .unwrap_or_else(|| "—".into());
    div()
        .text_size(px(12.))
        .text_color(theme.muted_foreground)
        .child(SharedString::from(text))
}

/// 「N 秒前 / N 分钟前」（steps 为采样轮数，间隔 TICK_SECS；与趋势图提示共用模板）
fn ago_text(steps: usize) -> String {
    let secs = (steps as f64 * sampler::TICK_SECS).round() as u64;
    super::ago_secs_text(secs)
}

/// 内存压力等级 → (主题状态色, 文案)
fn pressure_style(theme: &Theme, p: MemPressure) -> (Hsla, &'static str) {
    match p {
        MemPressure::Normal => (theme.success, tr("正常", "Normal")),
        MemPressure::Warn => (theme.warning, tr("警告", "Warning")),
        MemPressure::Critical => (theme.danger, tr("严重", "Critical")),
    }
}

/// 热压力等级 → (主题状态色, 文案)：与系统降频口径一致，严重以上代表已被限速
fn thermal_style(theme: &Theme, t: ThermalState) -> (Hsla, &'static str) {
    match t {
        ThermalState::Nominal => (theme.success, tr("正常", "Nominal")),
        ThermalState::Fair => (theme.info, tr("轻度", "Fair")),
        ThermalState::Serious => (theme.warning, tr("严重", "Serious")),
        ThermalState::Critical => (theme.danger, tr("危急", "Critical")),
    }
}

/// 每核利用率：核数 ≤ 16 用竖条，更多用热力方块（颜色深浅随利用率）。
/// 首轮无基线时为空，显示采样中，不显示 0
fn cores_card(theme: &Theme, cores: &[f32]) -> Div {
    let card = card_shell(theme).child(
        div()
            .flex()
            .justify_between()
            .items_center()
            .child(caption(theme, tr("每核利用率", "Per-core usage")))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(if cores.is_empty() {
                        String::new()
                    } else {
                        format!("{} {}", cores.len(), tr("核", "cores"))
                    })),
            ),
    );
    if cores.is_empty() {
        return card.child(
            div()
                .text_size(px(12.))
                .text_color(theme.muted_foreground)
                .child(tr("采样中…", "Sampling…")),
        );
    }
    let frac = |v: f32| (v / 100.0).clamp(0.0, 1.0);
    // 品牌数据色：CPU 蓝（按负载调透明度）
    let blue: Hsla = rgb(0x0a84ff).into();
    if cores.len() <= 16 {
        card.child(
            div()
                .flex()
                .gap_1()
                .h(px(44.))
                .children(cores.iter().map(|v| {
                    div()
                        .flex_1()
                        .h_full()
                        .flex()
                        .flex_col()
                        .justify_end()
                        .rounded(px(2.))
                        .bg(theme.muted)
                        .child(
                            div()
                                .w_full()
                                .h(px(44. * frac(*v)))
                                .rounded(px(2.))
                                .bg(blue),
                        )
                })),
        )
    } else {
        card.child(div().flex().flex_wrap().gap_1().children(cores.iter().map(|v| {
            let mut c = blue;
            c.a = 0.12 + 0.88 * frac(*v);
            div().size(px(14.)).rounded(px(3.)).bg(c)
        })))
    }
}

/// 磁盘卷容量：已用比例条（gpui-kit Progress）+ 可用空间；
/// 剩余低于告警阈值时用主题 danger 色着色；每个卷行提供目录占用分析入口
fn volumes_card(cx: &mut Context<PanelView>, theme: &Theme, vols: &[sampler::Volume]) -> Div {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let mut card = card_shell(theme).child(caption(theme, tr("磁盘卷容量", "Volume capacity")));
    if vols.is_empty() {
        return card.child(
            div()
                .text_size(px(12.))
                .text_color(theme.muted_foreground)
                .child(tr("未读取到磁盘卷", "No volumes found")),
        );
    }
    // 每次渲染只取一次扫描状态（克隆后释放锁，构建 UI 期间不持锁）
    let scan_state = disk_scan::state();
    let target = scan_target();
    for (ix, v) in vols.iter().take(VOLUME_ROWS).enumerate() {
        let used = sampler::capacity_used_pct(v.total, v.avail).unwrap_or(0.0);
        let free = 100.0 - used;
        let low = free < alert::DISK_FREE_LOW_PCT;
        let (name_color, bar_color): (Hsla, Hsla) = if low {
            (theme.danger, theme.danger)
        } else {
            // 品牌数据色：磁盘紫（与主页 / 详情折线同色系）
            (theme.foreground, rgb(0xbf5af2).into())
        };
        let mut row = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    // 挂载点超长时截断，右侧容量文本保持完整不被挤掉
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(name_color)
                            .child(SharedString::from(v.mount.clone())),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(format!(
                                "{} {:.1} GB / {:.0} GB",
                                tr("可用", "Free"),
                                v.avail as f64 / GB,
                                v.total as f64 / GB
                            ))),
                    ),
            )
            .child(
                Progress::new(SharedString::from(format!("vol-bar-{ix}")))
                    .small()
                    .value(used.clamp(0.0, 100.0) as f32)
                    .color(bar_color)
                    .accessibility_label(SharedString::from(format!(
                        "{} {:.0}%",
                        v.mount,
                        used.clamp(0.0, 100.0)
                    ))),
            );

        // 当前卷对应的扫描状态（全局单任务，按路径与卷行匹配）
        let running_here = matches!(scan_state, ScanState::Running)
            && target
                .as_deref()
                .is_some_and(|p| same_mount(p, &v.mount));
        let ready_here = matches!(&scan_state, ScanState::Ready { path, .. } if same_mount(path, &v.mount));
        let failed_here = matches!(scan_state, ScanState::Failed(_))
            && target
                .as_deref()
                .is_some_and(|p| same_mount(p, &v.mount));

        if running_here {
            let path = target.as_deref().unwrap_or(&v.mount);
            row = row.child(scan_running_block(cx, theme, path));
        } else {
            let mount = v.mount.clone();
            let mount_label = v.mount.clone();
            let analyze = Button::new(SharedString::from(format!("scan-btn-{ix}")))
                .ghost()
                .compact()
                .icon(IconName::FolderOpen)
                .label(tr("分析占用", "Analyze usage"))
                .tooltip(tr(
                    "分析该卷一级子目录占用",
                    "Analyze top-level folder usage on this volume",
                ))
                .accessibility_label(SharedString::from(format!(
                    "{} {mount_label}",
                    tr("分析占用", "Analyze usage")
                )))
                .on_click(cx.listener(move |_, _, _, cx| {
                    *SCAN_TARGET.lock().unwrap() = Some(mount.clone());
                    disk_scan::start(mount.clone());
                    cx.notify();
                }));
            row = row.child(div().flex().justify_end().child(analyze));
        }
        if ready_here {
            if let ScanState::Ready {
                path,
                entries,
                partial,
            } = &scan_state
            {
                row = row.child(scan_result_block(cx, theme, path, entries, *partial));
            }
        }
        if failed_here {
            if let ScanState::Failed(msg) = &scan_state {
                let text = format!("{}: {msg}", tr("扫描失败", "Scan failed"));
                row = row.child(
                    div()
                        .min_w_0()
                        .text_size(px(11.))
                        .text_color(theme.danger)
                        .child(SharedString::from(text)),
                );
            }
        }
        card = card.child(row);
    }
    // 超出展示上限的卷用一行摘要提示，不静默丢失信息
    if vols.len() > VOLUME_ROWS {
        let more = vols.len() - VOLUME_ROWS;
        let text = tr("另有 {n} 个卷", "{n} more volumes").replace("{n}", &more.to_string());
        card = card.child(
            div()
                .text_size(px(12.))
                .text_color(theme.muted_foreground)
                .child(SharedString::from(text)),
        );
    }
    card
}

/// 目录扫描进行中：Progress loading + 当前路径 + 取消按钮
fn scan_running_block(cx: &mut Context<PanelView>, theme: &Theme, path: &str) -> Div {
    let path_text = format!("{}: {path}", tr("正在扫描", "Scanning"));
    div()
        .flex()
        .flex_col()
        .gap_1()
        .w_full()
        .pt_1()
        .child(
            Progress::new("scan-progress")
                .loading(true)
                .xsmall()
                .w_full()
                .accessibility_label(tr("正在分析目录占用", "Analyzing folder usage")),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(11.))
                .text_color(theme.muted_foreground)
                .child(SharedString::from(path_text)),
        )
        .child(
            div().flex().justify_end().child(
                Button::new("scan-cancel")
                    .ghost()
                    .compact()
                    .label(tr("取消", "Cancel"))
                    .tooltip(tr("取消目录扫描", "Cancel the folder scan"))
                    .accessibility_label(tr("取消目录扫描", "Cancel the folder scan"))
                    .on_click(cx.listener(|_, _, _, cx| {
                        disk_scan::cancel();
                        clear_scan_target();
                        cx.notify();
                    })),
            ),
        )
}

/// 目录扫描结果：路径 + Top 目录（名称 / 大小 / 占比条）+ 部分不可读警告 + 清除按钮
fn scan_result_block(
    cx: &mut Context<PanelView>,
    theme: &Theme,
    path: &str,
    entries: &[DirUsage],
    partial: bool,
) -> Div {
    let total_bytes: u64 = entries.iter().map(|e| e.bytes).sum();
    let mut block = div().flex().flex_col().gap_1().w_full().pt_1().child(
        div()
            .flex()
            .justify_between()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(11.))
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(format!(
                        "{}: {path}",
                        tr("分析结果", "Scan result")
                    ))),
            )
            .child(
                Button::new("scan-clear")
                    .ghost()
                    .compact()
                    .icon(IconName::X)
                    .tooltip(tr("清除扫描结果", "Clear scan results"))
                    .accessibility_label(tr("清除扫描结果", "Clear scan results"))
                    .on_click(cx.listener(|_, _, _, cx| {
                        disk_scan::clear();
                        clear_scan_target();
                        cx.notify();
                    })),
            ),
    );
    if partial {
        block = block.child(
            div()
                .text_size(px(11.))
                .text_color(theme.warning)
                .child(tr("部分目录不可读", "Some folders unreadable")),
        );
    }
    if entries.is_empty() {
        return block.child(
            div()
                .text_size(px(11.))
                .text_color(theme.muted_foreground)
                .child(tr("未发现子目录", "No subfolders found")),
        );
    }
    for (ix, e) in entries.iter().take(SCAN_SHOW_MAX).enumerate() {
        let share = if total_bytes > 0 {
            (e.bytes as f64 / total_bytes as f64 * 100.0) as f32
        } else {
            0.0
        }
        .clamp(0.0, 100.0);
        let size_text = format!("{} · {share:.0}%", super::fmt_bytes(e.bytes));
        block = block.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .w_full()
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme.foreground)
                                .child(SharedString::from(e.name.clone())),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(11.))
                                .text_color(theme.muted_foreground)
                                .child(SharedString::from(size_text)),
                        ),
                )
                .child(
                    Progress::new(SharedString::from(format!("scan-bar-{ix}")))
                        .xsmall()
                        .value(share)
                        // 品牌数据色：磁盘紫
                        .color(rgb(0xbf5af2))
                        .accessibility_label(SharedString::from(format!(
                            "{} {share:.0}%",
                            e.name
                        ))),
                ),
        );
    }
    if entries.len() > SCAN_SHOW_MAX {
        let more = entries.len() - SCAN_SHOW_MAX;
        let text = tr("还有 {n} 项", "{n} more").replace("{n}", &more.to_string());
        block = block.child(
            div()
                .text_size(px(11.))
                .text_color(theme.muted_foreground)
                .child(SharedString::from(text)),
        );
    }
    block
}

/// 每网卡实时速率卡：网卡名 + ↑tx（前）+ ↓rx（后），逐行按当前速率单位格式化；
/// 空态区分加载中与已加载无数据
fn adapters_card(theme: &Theme) -> Div {
    let adapters = sampler::net_adapters();
    let loaded = sampler::detail_loaded(Resource::Network.kind());
    let mut card =
        card_shell(theme).child(caption(theme, tr("每网卡速率", "Per-adapter rates")));
    if adapters.is_empty() {
        if loaded {
            return card.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.muted_foreground)
                    .child(tr("暂无网卡数据", "No adapter data")),
            );
        }
        return card.child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_1()
                .py_2()
                .child(
                    Progress::new("adapters-loading")
                        .loading(true)
                        .w(px(80.))
                        .accessibility_label(tr("正在采集", "Collecting")),
                )
                .child(caption(theme, tr("正在采集…", "Collecting…"))),
        );
    }
    let up_color: Hsla = rgb(0xff9f0a).into();
    let down_color: Hsla = rgb(0x64d2ff).into();
    for a in adapters.iter().take(ADAPTER_SHOW_MAX) {
        let tx = fmt_speed(a.tx);
        let rx = fmt_speed(a.rx);
        card = card.child(
            div()
                .flex()
                .justify_between()
                .items_center()
                .gap_2()
                .w_full()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.))
                        .text_color(theme.foreground)
                        .child(SharedString::from(a.name.clone())),
                )
                .child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap_2()
                        .text_size(px(12.))
                        // 约定：上行 tx 在前、下行 rx 在后
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    Icon::new(IconName::ArrowUp)
                                        .size(px(11.))
                                        .text_color(up_color),
                                )
                                .child(
                                    div()
                                        .text_color(theme.foreground)
                                        .child(SharedString::from(tx)),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    Icon::new(IconName::ArrowDown)
                                        .size(px(11.))
                                        .text_color(down_color),
                                )
                                .child(
                                    div()
                                        .text_color(theme.foreground)
                                        .child(SharedString::from(rx)),
                                ),
                        ),
                ),
        );
    }
    if adapters.len() > ADAPTER_SHOW_MAX {
        let more = adapters.len() - ADAPTER_SHOW_MAX;
        let text = tr("还有 {n} 个网卡", "{n} more adapters").replace("{n}", &more.to_string());
        card = card.child(
            div()
                .text_size(px(11.))
                .text_color(theme.muted_foreground)
                .child(SharedString::from(text)),
        );
    }
    card
}

/// 监听端口卡：默认不查询，点击后在后台线程枚举；结果列表最多展示 PORTS_SHOW_MAX 条
fn ports_card(cx: &mut Context<PanelView>, theme: &Theme) -> Div {
    let state = ports_snapshot();
    let mut header = div()
        .flex()
        .justify_between()
        .items_center()
        .gap_2()
        .w_full()
        .child(caption(theme, tr("监听端口", "Listening ports")));
    header = match state {
        PortsState::Idle => header.child(
            Button::new("ports-show")
                .ghost()
                .compact()
                .icon(IconName::Search)
                .label(tr("查看监听端口", "Show listeners"))
                .tooltip(tr(
                    "查询本机 TCP 监听端口",
                    "List local TCP listening ports",
                ))
                .accessibility_label(tr("查看监听端口", "Show listeners"))
                .on_click(cx.listener(|_, _, _, cx| {
                    request_ports();
                    cx.notify();
                })),
        ),
        PortsState::Loading => header.child(
            Button::new("ports-loading-btn")
                .ghost()
                .compact()
                .label(tr("正在查询…", "Querying…"))
                .disabled(true),
        ),
        _ => header.child(
            Button::new("ports-refresh")
                .ghost()
                .compact()
                .icon(IconName::RefreshCw)
                .label(tr("刷新", "Refresh"))
                .tooltip(tr("重新查询监听端口", "Refresh listening ports"))
                .accessibility_label(tr("刷新监听端口", "Refresh listening ports"))
                .on_click(cx.listener(|_, _, _, cx| {
                    request_ports();
                    cx.notify();
                })),
        ),
    };
    let mut card = card_shell(theme).child(header);
    if cfg!(target_os = "macos") {
        card = card.child(caption(
            theme,
            tr(
                "仅显示当前用户可见端口",
                "Current user's ports only",
            ),
        ));
    }
    match state {
        PortsState::Idle => card,
        PortsState::Loading => card.child(
            div().flex().flex_col().items_center().py_2().child(
                Progress::new("ports-loading")
                    .loading(true)
                    .w(px(80.))
                    .accessibility_label(tr("正在查询监听端口", "Querying listening ports")),
            ),
        ),
        PortsState::Ready(items) => {
            if items.is_empty() {
                return card.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme.muted_foreground)
                        .child(tr("未发现监听端口", "No listening ports found")),
                );
            }
            let total = items.len();
            for l in items.iter().take(PORTS_SHOW_MAX) {
                card = card.child(listener_row(theme, l));
            }
            if total > PORTS_SHOW_MAX {
                let more = total - PORTS_SHOW_MAX;
                let text =
                    tr("还有 {n} 条", "{n} more").replace("{n}", &more.to_string());
                card = card.child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(text)),
                );
            }
            card
        }
        PortsState::Failed(msg) => card.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme.danger)
                        .child(tr("查询失败", "Query failed")),
                )
                .child(
                    div()
                        .min_w_0()
                        .text_size(px(11.))
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(msg)),
                ),
        ),
    }
}

/// 单条监听端口行：进程名 + PID + 协议 / 地址:端口（超长截断）
fn listener_row(theme: &Theme, l: &Listener) -> Div {
    let process = if l.process.trim().is_empty() {
        tr("未知进程", "unknown").to_string()
    } else {
        l.process.clone()
    };
    let endpoint = format!("{} {}:{}", l.proto, l.addr, l.port);
    let pid = l
        .pid
        .map(|p| format!("PID {p}"))
        .unwrap_or_else(|| "PID —".into());
    div()
        .flex()
        .flex_col()
        .gap_1()
        .w_full()
        .child(
            div()
                .flex()
                .justify_between()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.))
                        .text_color(theme.foreground)
                        .child(SharedString::from(process)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(11.))
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(pid)),
                ),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(11.))
                .text_color(theme.muted_foreground)
                .child(SharedString::from(endpoint)),
        )
}

/// 温度趋势区段：当前值 + 曲线 + 峰值（仅在历史非空时由调用方添加）
fn temp_section(theme: &Theme, history: &[f32], current: Option<f64>) -> Div {
    let min = history.iter().copied().fold(f32::INFINITY, f32::min);
    let max = history.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let lo = (min - 2.0).floor().max(0.0);
    let hi = (max + 2.0).ceil().max(lo + 4.0);
    let cur = current
        .map(|c| format!("{c:.1}°C"))
        .unwrap_or_else(|| "—".into());
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .justify_between()
                .items_center()
                .child(caption(theme, tr("温度趋势", "Temperature trend")))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme.foreground)
                        .child(SharedString::from(cur)),
                ),
        )
        .child(super::temp_chart(
            super::temp_points(history),
            lo,
            hi,
            TEMP_CHART_H,
        ))
        .child(temp_peak_caption(
            theme,
            history,
            tr("温度峰值", "Temp peak"),
        ))
}

/// 温度峰值标注：复用 sampler::peak_of 取最大值与位置，时间按 3s 采样间隔换算
fn temp_peak_caption(theme: &Theme, history: &[f32], label: &'static str) -> impl IntoElement {
    let q: VecDeque<f32> = history.iter().copied().collect();
    let text = sampler::peak_of(&q)
        .map(|(v, ix)| {
            let secs = ((q.len() - 1 - ix) as f64 * TEMP_SAMPLE_SECS).round() as u64;
            format!("{label} {v:.1}°C · {}", super::ago_secs_text(secs))
        })
        .unwrap_or_else(|| "—".into());
    div()
        .text_size(px(12.))
        .text_color(theme.muted_foreground)
        .child(SharedString::from(text))
}
