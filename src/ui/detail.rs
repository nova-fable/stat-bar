//! 资源详情视图：CPU / 内存 / 网络 / 磁盘四套布局，含趋势图、峰值标注、每核 / 热压力 /
//! 内存压力 / 交换空间 / 磁盘卷容量，以及可排序搜索的进程明细。

use std::collections::VecDeque;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::theme::Theme;
use gpui_kit::component::{Icon, Sizable};
use gpui_kit::{
    Context, Div, Hsla, IntoElement, ParentElement, SharedString, Styled, div, px, relative, rgb,
};

use super::procs::{self, ProcUi};
use super::{PanelView, Resource, View};
use crate::alert;
use crate::app;
use crate::fmt::fmt_speed;
use crate::i18n::tr;
use crate::nettest;
use crate::sampler::{self, MemPressure, Snapshot, ThermalState};
use crate::thermal;

/// 磁盘卷容量最多展示的卷数（超出的卷汇总为「另有 N 个卷」一行，避免面板过高）
const VOLUME_ROWS: usize = 4;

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
            root = root
                .child(
                    card_shell(theme)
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
                        )),
                )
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
                .child(volumes_card(theme, &sampler::volume_list()))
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
/// 剩余低于告警阈值时用主题 danger 色着色
fn volumes_card(theme: &Theme, vols: &[sampler::Volume]) -> Div {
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
        card = card.child(
            div()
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
                ),
        );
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
