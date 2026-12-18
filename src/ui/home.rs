//! 主视图：三张资源卡（点击进入对应详情视图）+ 底部操作行。

use gpui_kit::assets::IconName;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::theme::Theme;
use gpui_kit::component::Icon;
use gpui_kit::{
    Context, Div, InteractiveElement, ParentElement, Role, SharedString, Stateful,
    StatefulInteractiveElement, Styled, div, px, relative, rgb,
};

use super::{PanelView, Resource, View};
use crate::app;
use crate::fmt::fmt_speed;
use crate::i18n::tr;
use crate::sampler::{self, Snapshot};

pub fn render(cx: &mut Context<PanelView>, theme: &Theme, s: &Snapshot) -> Div {
    // 只构造主视图实际用到的曲线序列（CPU 用户/系统 + 内存）；磁盘与网络卡没有趋势图
    let hist = sampler::hist();
    let cpu_points = super::cpu_points(&hist);
    let mem_points = super::mem_points(&hist);
    let sampled = s.sampled;
    let total_gb = s.mem_total_gb.max(0.001);
    let mem_segs = sampler::mem_segments(s);

    // 首帧未采样：数值 / 分段条 / 速率显示「—」占位，不展示虚假的 0%
    let mem_caption = if sampled {
        format!(
            "{} {:.1} / {} {:.1} GB",
            tr("已用", "Used"),
            s.mem_used_gb,
            tr("共", "Total"),
            s.mem_total_gb
        )
    } else {
        "—".to_string()
    };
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

    div()
        .flex()
        .flex_col()
        .gap_3()
        // 头部：应用名
        .child(
            div()
                .flex()
                .justify_between()
                .mb_2()
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .items_center()
                        .child(
                            Icon::new(IconName::Activity)
                                .size(px(15.))
                                .text_color(theme.primary),
                        )
                        .child(
                            div()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .child("StatBar"),
                        ),
                ),
        )
        // CPU 卡 → CPU 详情
        .child(
            card(cx, theme, "card-cpu", Resource::Cpu, tr("使用率", "Usage"))
                .child(super::big_value(
                    theme,
                    if sampled {
                        format!("{:.0}%", s.cpu)
                    } else {
                        "—".into()
                    },
                ))
                .child(super::cpu_trend_chart(cpu_points, 56.0)),
        )
        // 内存卡 → 内存详情
        .child(
            card(cx, theme, "card-mem", Resource::Memory, &mem_caption)
                .child(super::big_value(
                    theme,
                    if sampled {
                        format!("{:.0}%", s.mem_pct)
                    } else {
                        "—".into()
                    },
                ))
                // 分段堆叠条（口径随平台，见 sampler::mem_segments）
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
                }))
                .child(super::trend_chart(
                    mem_points,
                    rgb(0x30d158).into(),
                    tr("内存", "Memory"),
                    56.0,
                )),
        )
        // 底部：网络（点击进详情）与磁盘读写并列
        .child(
            div()
                .flex()
                .gap_2()
                .child(
                    card(cx, theme, "card-net", Resource::Network, tr("实时速率", "Live rate"))
                        .flex_1()
                        .min_w_0()
                        // 底部两卡只有半宽：行内字号收到 12px + 两端截断，英文长数值不换行撑破
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .min_w_0()
                                .text_size(px(12.))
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
                        ),
                )
                .child(
                    card(cx, theme, "card-disk", Resource::Disk, tr("读写", "I/O"))
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .min_w_0()
                                .text_size(px(12.))
                                // 约定：磁盘读在前（向上，与折线图读取带一致）、写在后
                                .child(super::net_row(
                                    theme,
                                    IconName::ArrowUp,
                                    rgb(0xbf5af2).into(),
                                    tr("读取", "Read"),
                                    if sampled {
                                        fmt_speed(s.disk_read)
                                    } else {
                                        "—".into()
                                    },
                                ))
                                .child(super::net_row(
                                    theme,
                                    IconName::ArrowDown,
                                    rgb(0xff375f).into(),
                                    tr("写入", "Write"),
                                    if sampled {
                                        fmt_speed(s.disk_write)
                                    } else {
                                        "—".into()
                                    },
                                )),
                        ),
                ),
        )
        // 底部操作行：设置入口 + 退出
        .child(
            div()
                .flex()
                .justify_between()
                .items_center()
                .child(super::icon_button(
                    "settings-btn",
                    IconName::Settings,
                    tr("设置", "Settings"),
                    cx.listener(|this, _, window, cx| {
                        this.apply_view(View::Settings);
                        app::set_panel_frame(window, app::view_h(&View::Settings));
                        cx.notify();
                    }),
                ))
                .child(super::icon_button(
                    "quit-btn",
                    IconName::Power,
                    tr("退出应用", "Quit"),
                    |_, _, cx| {
                        // 退出前统一清理运行时资源（中止测速子进程 + 释放视图资源）
                        app::shutdown_runtime();
                        cx.quit();
                    },
                )),
        )
}

/// 资源卡外壳：共享 card_shell + 图标 / 标题 / 说明 + 右箭头，点击进入详情视图
fn card(
    cx: &mut Context<PanelView>,
    theme: &Theme,
    id: &'static str,
    resource: Resource,
    caption: &str,
) -> Stateful<Div> {
    // 卡片底色 / 悬停底色都随面板透明度联动，避免悬停时透明度突变
    let hover_bg = super::panel_color(theme.list_hover);
    let tip: &'static str = match resource {
        Resource::Cpu => tr("查看 CPU 详情", "Open CPU details"),
        Resource::Memory => tr("查看内存详情", "Open memory details"),
        Resource::Network => tr("查看网络详情", "Open network details"),
        Resource::Disk => tr("查看磁盘详情", "Open disk details"),
    };
    let tooltip_text = SharedString::from(tip);
    let aria_label = SharedString::from(format!("{tip} · {caption}"));
    super::card_shell(theme)
        .id(id)
        .role(Role::Button)
        .aria_label(aria_label)
        .cursor_pointer()
        .tooltip({
            let tooltip_text = tooltip_text.clone();
            move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx)
        })
        .hover(move |s| s.bg(hover_bg))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.apply_view(View::Detail(resource));
            app::set_panel_frame(window, app::view_h(&View::Detail(resource)));
            cx.notify();
        }))
        .child(
            div()
                .flex()
                .justify_between()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .items_center()
                        .min_w_0()
                        .child(
                            Icon::new(resource.icon())
                                .size(px(14.))
                                .flex_shrink_0()
                                .text_color(resource.color()),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(theme.muted_foreground)
                                .child(resource.title()),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .min_w_0()
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme.muted_foreground)
                                .child(SharedString::from(caption.to_string())),
                        )
                        .child(
                            Icon::new(IconName::ChevronRight)
                                .size(px(12.))
                                .flex_shrink_0()
                                .text_color(theme.muted_foreground),
                        ),
                ),
        )
}
