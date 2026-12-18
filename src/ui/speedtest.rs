//! 测速视图：总带宽（networkQuality 子进程）与多目标站点延迟 / 吞吐（curl 子进程）。
//!
//! 两个测试均按需触发、互斥运行（带宽测试占满链路时测站点速度没有意义）；
//! 测试在后台进行——切走视图、关闭面板都不影响，只有显式「停止」才中止（见 `nettest`）。
//! 带宽测试期间总网速卡切换为半圆仪表盘，显示测试过程中的实时速率。
//! 状态由后台线程发布，本视图每次渲染克隆读取；测速进行中面板以更细粒度重绘。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::empty::{
    Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::theme::Theme;
use gpui_kit::component::{Disableable, Icon, Sizable};
use gpui_kit::{
    canvas, div, point, px, rgb, Context, Div, Hsla, ParentElement, PathBuilder, Point,
    SharedString, Styled,
};

use super::detail::{caption, card_shell};
use super::{PanelView, Resource, View};
use crate::app;
use crate::fmt::{self, SpeedUnit};
use crate::i18n::tr;
use crate::nettest::{self, Fail, Kind, RowState, TARGETS};

/// 仪表盘画布高度（像素）：半圆弧顶留边距，半径由宽度与高度共同决定
const GAUGE_H: f32 = 118.0;
/// 仪表盘主刻度数量（含两端，0..=MAX 均分）
const GAUGE_TICKS: usize = 9;
/// 空状态量程（字节族）：常见 100 MB/s 上限，避免刻度显示 0..1
const IDLE_MAX_BYTES: f64 = 100.0 * 1024.0 * 1024.0;
/// 空状态量程（比特族）：常见 100 Mbps 上限（与字节族同为干净的三位数刻度）
const IDLE_MAX_BPS: f64 = 100.0 * 1e6 / 8.0;

pub fn render(cx: &mut Context<PanelView>, theme: &Theme) -> Div {
    // 非 macOS 平台 nettest 是空实现（SUPPORTED == false）：
    // 不显示可点击的测速按钮（点了也不会发生任何事），改为空状态说明
    if !nettest::SUPPORTED {
        return div()
            .flex()
            .flex_col()
            .gap_3()
            .child(header(cx, theme))
            .child(unsupported_state(theme));
    }
    let st = nettest::state();
    let bw_running = st.running == Some(Kind::Bandwidth);
    let tg_running = st.running == Some(Kind::Targets);
    // Windows 等平台只支持站点测速（BANDWIDTH_SUPPORTED == false）：
    // 隐藏总带宽仪表盘卡（不显示不可用的空仪表盘），只保留站点测速流程
    let band_supported = nettest::BANDWIDTH_SUPPORTED;

    div()
        .flex()
        .flex_col()
        .gap_3()
        .child(header(cx, theme))
        .children(
            show_band_card(band_supported)
                .then(|| band_card(cx, theme, &st, bw_running, tg_running)),
        )
        .child(targets_card(cx, theme, &st, tg_running, bw_running))
}

/// 总带宽卡是否显示（纯函数便于单测）：仅平台支持整机总带宽测试时显示
fn show_band_card(bandwidth_supported: bool) -> bool {
    bandwidth_supported
}

/// 页面标题：仅站点测速平台用「站点测速」，支持总带宽的平台用「测速」
fn page_title(bandwidth_supported: bool) -> &'static str {
    if bandwidth_supported {
        tr("测速", "Speed test")
    } else {
        tr("站点测速", "Site speed test")
    }
}

/// 该类型测速在当前能力下是否可用（仅站点测速平台不启动总带宽测试）
fn kind_supported(kind: Kind, bandwidth_supported: bool) -> bool {
    match kind {
        Kind::Bandwidth => bandwidth_supported,
        Kind::Targets => true,
    }
}

/// 平台不支持测速时的空状态（gpui-kit `Empty`）
fn unsupported_state(theme: &Theme) -> Div {
    div().flex().flex_col().child(
        Empty::new().header(
            EmptyHeader::new()
                .media(
                    EmptyMedia::new()
                        .with_variant(EmptyMediaVariant::Icon)
                        .child(
                            Icon::new(IconName::Gauge)
                                .size(px(18.))
                                .text_color(theme.muted_foreground),
                        ),
                )
                .title(EmptyTitle::new().child(tr(
                    "当前平台暂不支持测速",
                    "Speed test is unavailable on this platform",
                )))
                .description(EmptyDescription::new().child(tr(
                    "测速依赖系统自带的网络质量工具与实时网卡计数，仅在 macOS 可用。",
                    "Speed test relies on the system network-quality tool and live interface counters, so it is only available on macOS.",
                ))),
        ),
    )
}

/// 头部：返回（回网络详情）+ 标题；右侧为速率单位切换（测速前后随时可切）
fn header(cx: &mut Context<PanelView>, theme: &Theme) -> Div {
    let unit_tabs = SpeedUnit::ALL
        .into_iter()
        .map(|u| Tab::new().label(u.label()).aria_label(u.option_label()));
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
                .child(
                    Button::new("back-btn")
                        .ghost()
                        .compact()
                        .icon(IconName::ChevronLeft)
                        .tooltip(tr("返回", "Back"))
                        .accessibility_label(tr("返回网络详情", "Back to network details"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.apply_view(View::Detail(Resource::Network));
                            app::set_panel_frame(
                                window,
                                app::view_h(&View::Detail(Resource::Network)),
                            );
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .items_center()
                        .child(
                            Icon::new(IconName::Gauge)
                                .size(px(13.))
                                .text_color(theme.primary),
                        )
                        .child(
                            div()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .child(page_title(nettest::BANDWIDTH_SUPPORTED)),
                        ),
                ),
        )
        // 速率单位：字节每秒 / 比特每秒（与设置页共用同一持久化状态，切换后即时换算）
        .child(
            TabBar::new("speed-unit")
                .segmented()
                .children(unit_tabs)
                .selected_index(fmt::speed_unit().index())
                .on_click(cx.listener(|_, ix, _, cx| {
                    fmt::set_speed_unit(SpeedUnit::from_index(*ix));
                    cx.notify();
                })),
        )
}

/// 总网速卡：仪表盘显示下行实时 / 实测速率，下方为上行、延迟、响应性
fn band_card(
    cx: &mut Context<PanelView>,
    theme: &Theme,
    st: &nettest::State,
    running: bool,
    other_running: bool,
) -> Div {
    // 仪表盘取当前下行速率：测速中读实时采样，结束后读实测结果；
    // 峰值只用于量程与峰值标记，测速中才有意义
    let live = nettest::live();
    let down_bytes = if running {
        live.down_bps
    } else {
        st.band.map(|b| b.down_bps / 8.0).unwrap_or(0.0)
    };
    let up_bytes = if running {
        live.up_bps
    } else {
        st.band.map(|b| b.up_bps / 8.0).unwrap_or(0.0)
    };
    let peak_bytes = if running { live.peak_down } else { 0.0 };

    // 整块表盘必须共用一个量纲：先由峰值定出符号与除数，再把当前值、上行值都
    // 换算到同一量纲——否则「值按 KB/s、量程按 MB/s」会让指针位置完全错位
    let unit = fmt::speed_unit();
    let has_data = running || st.band.is_some();
    // 空状态给一个常见上限，避免刻度显示 0..1
    let scale_source = if has_data {
        peak_bytes.max(down_bytes)
    } else {
        idle_scale_bytes(unit)
    };
    let (scale_base, symbol, divisor) = fmt::rate_parts(scale_source, unit);
    let scale = match fmt::nice_max(scale_base) {
        0.0 => scale_base.max(1.0),
        m => m,
    };
    let down_disp = down_bytes / divisor;
    let up_disp = up_bytes / divisor;
    let peak_disp = peak_bytes / divisor;
    let up_pct = (up_disp / scale * 100.0).clamp(0.0, 100.0) as f32;

    let caption_text = if running {
        tr("实时速率", "Live rate")
    } else if st.band.is_some() {
        tr("实测速率", "Measured")
    } else {
        tr("总网速", "Bandwidth")
    };

    card_shell(theme)
        .child(caption(theme, caption_text))
        .child(gauge(theme, down_disp, symbol, scale, has_data, peak_disp))
        // 上行：数值 + 细进度条（与仪表盘同一量程，直观对比上下行）
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(super::net_row(
                    theme,
                    IconName::ArrowUp,
                    // 收发色属品牌数据色，按 AGENTS 例外保留固定色
                    rgb(0xff9f0a).into(),
                    tr("上传", "Upload"),
                    if has_data {
                        fmt::fmt_rate(up_bytes)
                    } else {
                        "—".into()
                    },
                ))
                .child(
                    Progress::new("bw-up")
                        .xsmall()
                        .value(up_pct)
                        .color(<Hsla as From<gpui_kit::Rgba>>::from(rgb(0xff9f0a))),
                ),
        )
        // 延迟 / 响应性图标用主题令牌（warning / info），不手写近似色
        .child(super::net_row(
            theme,
            IconName::Timer,
            theme.warning,
            tr("延迟", "Latency"),
            match st.band {
                Some(b) if b.rtt_ms > 0.0 => fmt::fmt_delay(b.rtt_ms),
                _ => "—".into(),
            },
        ))
        .child(super::net_row(
            theme,
            IconName::Activity,
            theme.info,
            tr("响应性", "Responsiveness"),
            match st.band {
                Some(b) if b.rpm > 0.0 => format!("{:.0} rpm", b.rpm),
                _ => "—".into(),
            },
        ))
        .child(action_button(
            cx,
            "bw-action",
            Kind::Bandwidth,
            running,
            other_running,
        ))
        .child(status_line(theme, "bw-status", band_status(st, running)))
}

/// 半圆仪表盘：轨道弧 + 当前值弧 + 刻度 + 指针 + 峰值标记。
///
/// 手绘而非用 gpui-kit 组件：`ProgressCircle` 是固定 360° 的 0–100 环，
/// 没有刻度、指针与峰值标记，也表达不了按峰值自适应的量程——
/// 与磁盘蝶形图同样用 canvas + PathBuilder 绘制（曲线用折线逼近，半径 100px 下误差 < 0.1px）。
fn gauge(
    theme: &Theme,
    value_disp: f64,
    symbol: &'static str,
    scale: f64,
    has_data: bool,
    peak_disp: f64,
) -> Div {
    let track = theme.muted;
    // 当前值弧用网络品牌色（与主页 / 详情页网络卡一致）
    let value_color: Hsla = Resource::Network.color();
    let needle_color = theme.foreground;
    let peak_color = theme.muted_foreground;
    let frac = if scale > 0.0 {
        (value_disp / scale).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    let peak_frac = if scale > 0.0 && peak_disp > 0.0 {
        (peak_disp / scale).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };

    let number = if has_data {
        fmt::fmt_quantity(value_disp)
    } else {
        "—".to_string()
    };
    let max_label = format!("{} {symbol}", fmt::fmt_quantity(scale));

    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .relative()
                .w_full()
                .h(px(GAUGE_H))
                // 画布：弧、刻度、指针
                .child(
                    canvas(
                        |_, _, _| (),
                        move |bounds, (), window, _| {
                            let w = bounds.size.width.as_f32();
                            let h = bounds.size.height.as_f32();
                            let left = bounds.origin.x.as_f32();
                            let top = bounds.origin.y.as_f32();
                            // 圆心贴画布底边略上抬，留出指针根部
                            let cx = left + w / 2.0;
                            let cy = top + h - 4.0;
                            let radius = (w / 2.0 - 14.0).min(h - 18.0);
                            if radius <= 8.0 {
                                return;
                            }
                            // 角度：π（左端）→ 2π（右端），上半圆
                            let angle = |frac: f32| std::f32::consts::PI * (1.0 + frac);
                            let at = |f: f32, r: f32| {
                                let a = angle(f);
                                point(px(cx + a.cos() * r), px(cy + a.sin() * r))
                            };
                            // 折线逼近圆弧（每 2% 一段，足够平滑）
                            let arc = |f0: f32, f1: f32, r: f32| {
                                let mut b = PathBuilder::stroke(px(8.));
                                let steps = (((f1 - f0) * 50.0).ceil() as usize).max(1);
                                b.move_to(at(f0, r));
                                for i in 1..=steps {
                                    let f = f0 + (f1 - f0) * i as f32 / steps as f32;
                                    b.line_to(at(f, r));
                                }
                                b
                            };
                            // 轨道（整条弧）+ 当前值弧
                            if let Ok(p) = arc(0.0, 1.0, radius).build() {
                                window.paint_path(p, track);
                            }
                            if frac > 0.001 {
                                if let Ok(p) = arc(0.0, frac, radius).build() {
                                    window.paint_path(p, value_color);
                                }
                            }
                            // 刻度：外圈短刻线，端点与中点加长
                            for i in 0..GAUGE_TICKS {
                                let f = i as f32 / (GAUGE_TICKS - 1) as f32;
                                let major = i == 0 || i == GAUGE_TICKS - 1 || i == GAUGE_TICKS / 2;
                                let (r0, r1) = if major {
                                    (radius + 4.0, radius + 10.0)
                                } else {
                                    (radius + 5.0, radius + 8.0)
                                };
                                let mut b = PathBuilder::stroke(px(if major { 1.5 } else { 1.0 }));
                                b.move_to(at(f, r0));
                                b.line_to(at(f, r1));
                                if let Ok(p) = b.build() {
                                    window.paint_path(p, peak_color);
                                }
                            }
                            // 峰值标记：轨道上的一道短线
                            if peak_frac > 0.001 {
                                let mut b = PathBuilder::stroke(px(2.5));
                                b.move_to(at(peak_frac, radius - 6.0));
                                b.line_to(at(peak_frac, radius + 4.0));
                                if let Ok(p) = b.build() {
                                    window.paint_path(p, peak_color);
                                }
                            }
                            // 指针：从圆心底边指到当前值
                            if has_data {
                                let mut b = PathBuilder::stroke(px(2.0));
                                b.move_to(point(px(cx), px(cy)));
                                b.line_to(at(frac, radius - 10.0));
                                if let Ok(p) = b.build() {
                                    window.paint_path(p, needle_color);
                                }
                            }
                            // 圆心轴帽（小实心圆，多边形逼近）
                            let mut b = PathBuilder::fill();
                            let rr = 4.0;
                            for i in 0..=12 {
                                let a = std::f32::consts::TAU * i as f32 / 12.0;
                                let p: Point<gpui_kit::Pixels> =
                                    point(px(cx + a.cos() * rr), px(cy + a.sin() * rr));
                                if i == 0 {
                                    b.move_to(p);
                                } else {
                                    b.line_to(p);
                                }
                            }
                            b.close();
                            if let Ok(p) = b.build() {
                                window.paint_path(p, needle_color);
                            }
                        },
                    )
                    .absolute()
                    .size_full(),
                )
                // 叠加读数：大数字 + 单位（放在表盘中部偏下，不遮指针扫过的上半区）
                .child(
                    div()
                        .absolute()
                        .size_full()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .pt(px(18.))
                        .child(
                            div()
                                .text_size(px(28.))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(SharedString::from(number)),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme.muted_foreground)
                                .child(symbol),
                        ),
                ),
        )
        // 量程两端刻度数值
        .child(
            div()
                .flex()
                .justify_between()
                .text_size(px(11.))
                .text_color(theme.muted_foreground)
                .child("0")
                .child(SharedString::from(max_label)),
        )
}

/// 空状态量程（字节/秒）：按单位族给一个常见上限
/// （字节族 100 MB/s · 比特族 100 Mbps，换算后量程显示始终是干净的三位数）
fn idle_scale_bytes(unit: SpeedUnit) -> f64 {
    match unit {
        SpeedUnit::Bytes => IDLE_MAX_BYTES,
        SpeedUnit::Bits => IDLE_MAX_BPS,
    }
}

/// 站点测速卡：逐目标首字节延迟与下载吞吐 + 启停按钮
fn targets_card(
    cx: &mut Context<PanelView>,
    theme: &Theme,
    st: &nettest::State,
    running: bool,
    other_running: bool,
) -> Div {
    let mut card = card_shell(theme).child(caption(theme, tr("站点测速", "Site speed")));

    for (i, t) in TARGETS.iter().enumerate() {
        let row = st.rows.get(i).copied().unwrap_or(RowState::Pending);
        card = card.child(target_row(theme, t.zh, t.en, row));
    }

    card.child(action_button(
        cx,
        "tg-action",
        Kind::Targets,
        running,
        other_running,
    ))
    .child(status_line(theme, "tg-status", targets_status(st, running)))
}

/// 单目标行：左名称、右「延迟 · 吞吐」或失败原因（固定行高，布局不随状态跳动）
fn target_row(theme: &Theme, zh: &'static str, en: &'static str, state: RowState) -> Div {
    let (value, color) = match state {
        RowState::Pending => (tr("等待", "Waiting").to_string(), theme.muted_foreground),
        RowState::Running => (
            tr("测速中…", "Testing…").to_string(),
            theme.muted_foreground,
        ),
        RowState::Done(m) => (
            format!("{} · {}", fmt::fmt_delay(m.ttfb_ms), fmt::fmt_rate(m.bps)),
            theme.foreground,
        ),
        RowState::Failed(f) => (fail_text(f), theme.danger),
    };
    div()
        .flex()
        .justify_between()
        .items_center()
        .h(px(24.))
        .child(
            div()
                .text_size(px(12.))
                .text_color(theme.foreground)
                .child(SharedString::from(tr(zh, en))),
        )
        .child(
            div()
                .text_size(px(12.))
                .text_color(color)
                .child(SharedString::from(value)),
        )
}

/// 启停按钮三态：空闲可开始 / 本测试运行中可停止 / 另一测试运行中禁用
fn action_button(
    cx: &mut Context<PanelView>,
    id: &'static str,
    kind: Kind,
    running: bool,
    other_running: bool,
) -> Div {
    let (label, tip) = if running {
        (
            tr("停止", "Stop"),
            tr("停止当前测速", "Stop the running test"),
        )
    } else {
        (
            tr("开始测速", "Start test"),
            tr(
                "开始测速（关掉面板仍在后台进行）",
                "Start the test (keeps running if the panel closes)",
            ),
        )
    };
    let button = if running {
        Button::new(id)
            .label(label)
            .danger()
            .w_full()
            .tooltip(tip)
            .accessibility_label(tip)
            .on_click(cx.listener(|_, _, _, cx| {
                nettest::abort();
                cx.notify();
            }))
    } else {
        Button::new(id)
            .label(label)
            .primary()
            .w_full()
            .tooltip(tip)
            .accessibility_label(tip)
            .disabled(other_running)
            .on_click(cx.listener(move |_, _, _, cx| {
                // 能力守卫：不支持总带宽的平台不发起 Kind::Bandwidth（避免无意义失败）
                if kind_supported(kind, nettest::BANDWIDTH_SUPPORTED) {
                    nettest::start(kind);
                }
                cx.notify();
            }))
    };
    div().child(button)
}

/// 状态行：固定高度，运行中带加载条，失败显示原因，否则显示提示
fn status_line(theme: &Theme, id: &'static str, status: Status) -> Div {
    let Status {
        text,
        danger,
        progress,
    } = status;
    div()
        .flex()
        .gap_2()
        .items_center()
        .h(px(16.))
        .children(progress.then(|| {
            Progress::new(SharedString::from(format!("{id}-prog")))
                .loading(true)
                .w(px(40.))
        }))
        .child(
            div()
                .text_size(px(12.))
                .text_color(if danger {
                    theme.danger
                } else {
                    theme.muted_foreground
                })
                .child(SharedString::from(text)),
        )
}

struct Status {
    text: String,
    danger: bool,
    progress: bool,
}

fn band_status(st: &nettest::State, running: bool) -> Status {
    if running {
        let secs = st.started.map(|t| t.elapsed().as_secs()).unwrap_or(0);
        // 明确告知后台语义：关掉面板不会中断，只有点「停止」才中止
        Status {
            text: format!(
                "{} · {}s · {}",
                tr("测速中", "Testing"),
                secs,
                tr("后台继续", "runs in background")
            ),
            danger: false,
            progress: true,
        }
    } else if let Some(f) = st.band_fail {
        Status {
            text: format!("{} · {}", tr("测速失败", "Test failed"), fail_text(f)),
            danger: true,
            progress: false,
        }
    } else {
        Status {
            text: tr("约 30 秒 · 占满带宽", "~30 s · saturates link").to_string(),
            danger: false,
            progress: false,
        }
    }
}

fn targets_status(st: &nettest::State, running: bool) -> Status {
    if running {
        let done = st
            .rows
            .iter()
            .filter(|r| matches!(r, RowState::Done(_) | RowState::Failed(_)))
            .count();
        Status {
            text: format!(
                "{} · {}/{} · {}",
                tr("测速中", "Testing"),
                done,
                TARGETS.len(),
                tr("后台继续", "runs in background")
            ),
            danger: false,
            progress: true,
        }
    } else {
        // 站点数量跟随目标表动态生成，避免写死数字与 TARGETS 脱节
        let text = tr("依次测试 {n} 个站点", "Tests {n} sites sequentially")
            .replace("{n}", &TARGETS.len().to_string());
        Status {
            text,
            danger: false,
            progress: false,
        }
    }
}

/// 失败原因 → 当前语言文案
fn fail_text(f: Fail) -> String {
    match f {
        Fail::Timeout => tr("超时", "Timed out").to_string(),
        Fail::Dns => tr("DNS 解析失败", "DNS failed").to_string(),
        Fail::Connect => tr("连接失败", "Connection failed").to_string(),
        Fail::Tls => tr("TLS 错误", "TLS error").to_string(),
        Fail::Reset => tr("连接被重置", "Connection reset").to_string(),
        Fail::Http(c) => format!("HTTP {}", c),
        Fail::Parse => tr("输出解析失败", "Bad output").to_string(),
        Fail::Tool => tr("无法启动测速工具", "Cannot start tool").to_string(),
        Fail::Other(c) => format!("{} ({})", tr("错误", "Error"), c),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 空状态量程必须与单位族一致且刻度干净（字节族 100 MB/s · 比特族 100 Mbps），
    /// 不能因为进制/量级换算出现 1.0 Gbps 之类与常量意图不符的刻度
    #[test]
    fn idle_gauge_scale_is_readable() {
        for unit in SpeedUnit::ALL {
            let (base, symbol, _) = fmt::rate_parts(idle_scale_bytes(unit), unit);
            let scale = fmt::nice_max(base);
            match unit {
                SpeedUnit::Bytes => {
                    assert_eq!(symbol, "MB/s");
                    assert_eq!(scale, 100.0);
                    assert_eq!(fmt::fmt_quantity(scale), "100");
                }
                SpeedUnit::Bits => {
                    assert_eq!(symbol, "Mbps");
                    assert_eq!(scale, 100.0);
                    assert_eq!(fmt::fmt_quantity(scale), "100");
                }
            }
        }
    }

    /// 站点数量文案跟随 TARGETS 长度，不写死数字
    #[test]
    fn idle_targets_text_uses_target_count() {
        let st = nettest::state();
        let text = targets_status(&st, false).text;
        assert!(
            text.contains(&TARGETS.len().to_string()),
            "expected count in {text}"
        );
    }

    /// 总带宽卡只在平台支持总带宽测试时显示（Windows 隐藏，不显示空仪表盘）
    #[test]
    fn band_card_only_when_bandwidth_supported() {
        assert!(!show_band_card(false));
        assert!(show_band_card(true));
        // 当前平台能力与 cfg 一致：macOS 支持总带宽，其他平台（Windows 桩）只支持站点测速
        assert_eq!(
            show_band_card(nettest::BANDWIDTH_SUPPORTED),
            cfg!(target_os = "macos")
        );
    }

    /// 仅站点测速平台：标题使用站点测速，且不允许启动总带宽测试
    #[test]
    fn site_only_platform_title_and_start_guard() {
        assert_eq!(page_title(false), tr("站点测速", "Site speed test"));
        assert_eq!(page_title(true), tr("测速", "Speed test"));
        assert!(!kind_supported(Kind::Bandwidth, false));
        assert!(kind_supported(Kind::Targets, false));
        assert!(kind_supported(Kind::Bandwidth, true));
        assert!(kind_supported(Kind::Targets, true));
    }
}
