//! 设置视图：外观（主题模式 / 底色预设 / 透明度）/ 框架信息 / 关于（版本 / 开发者 / 仓库 / 协议）。

use gpui_kit::{
    App, Context, Div, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::slider::{Slider, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::TabBar;
use gpui_kit::component::theme::Theme;

use super::{PanelSkin, PanelView, SKIN_DARK_END, SKIN_PRESETS, ThemeChoice, View};
use crate::app;
use crate::i18n::{self, LangChoice, tr};
use crate::prefs::{self, StatusKind};
use crate::{alert, autostart, platform, sampler};

/// 开发者署名、项目仓库与开源协议（关于卡片展示），以及点击后跳转的页面
const AUTHOR: &str = "dsjerry";
const AUTHOR_URL: &str = "https://github.com/dsjerry";
const REPO_URL: &str = "https://github.com/nova-fable/stat-bar";
const LICENSE: &str = "MIT";
const LICENSE_URL: &str = "https://github.com/nova-fable/stat-bar/blob/main/LICENSE";

pub fn render(
    cx: &mut Context<PanelView>,
    theme: &Theme,
    slider: &gpui_kit::Entity<SliderState>,
) -> Div {
    let os = crate::platform::os_version_string();
    let (bindings, renderer) = crate::platform::ui_stack_info();
    let skin = super::panel_skin();
    let choice = super::theme_choice();
    // 底色预设按当前外观极性分组显示：暗色主题给深色组，亮色主题给亮色组
    let light_mode = !theme.mode.is_dark();
    let hover_bg = theme.muted;

    div()
        .flex()
        .flex_col()
        .gap_3()
        // 头部：返回 + 标题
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
                            div()
                                .id("back-btn")
                                .flex()
                                .items_center()
                                .p_1()
                                .rounded(px(6.))
                                .text_color(theme.muted_foreground)
                                .hover(move |s| s.bg(hover_bg))
                                .child(Icon::new(IconName::ChevronLeft).size(px(13.)))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.apply_view(View::Home);
                                    app::set_panel_frame(window, app::VIEW_HOME_H);
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .child(tr("设置", "Settings")),
                        ),
                ),
        )
        // 外观：主题模式 + 底色预设 + 透明度
        .child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .bg(super::card_bg(theme))
                .border_1()
                .border_color(theme.border)
                .rounded(px(12.))
                .child(section_title(theme, tr("外观", "Appearance")))
                // 主题：跟随系统 / 亮色 / 暗色（gpui-kit 分段控件）
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .items_center()
                        .child(div().text_color(theme.foreground).child(tr("主题", "Theme")))
                        .child(
                            TabBar::new("theme-choice")
                                .segmented()
                                .children(ThemeChoice::ALL.iter().map(|c| c.label()))
                                .selected_index(choice.index())
                                .on_click(cx.listener(|_, ix, window, cx| {
                                    super::set_theme_choice(
                                        ThemeChoice::from_index(*ix),
                                        Some(window),
                                        cx,
                                    );
                                    cx.notify();
                                })),
                        ),
                )
                // 语言：跟随系统 / 中文 / English（分段控件，切换后整个面板即时重绘）
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .items_center()
                        .child(div().text_color(theme.foreground).child(tr("语言", "Language")))
                        .child(
                            TabBar::new("lang-choice")
                                .segmented()
                                .children(LangChoice::ALL.iter().map(|c| c.label()))
                                .selected_index(i18n::choice().index())
                                .on_click(cx.listener(|_, ix, _, cx| {
                                    i18n::set_choice(LangChoice::from_index(*ix));
                                    cx.notify();
                                })),
                        ),
                )
                // 底色：只展示与当前外观同组的预设，保证文字始终可读
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .items_center()
                        .child(div().text_color(theme.foreground).child(tr("底色", "Base color")))
                        .child(div().flex().gap_1().items_center().children(
                            SKIN_PRESETS
                                .iter()
                                .enumerate()
                                .filter(|(ix, _)| (*ix >= SKIN_DARK_END) == light_mode)
                                .map(|(ix, base)| swatch(cx, ix, base, &skin, theme)),
                        )),
                )
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .items_center()
                        .child(div().text_color(theme.foreground).child(tr("透明度", "Opacity")))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    Slider::new(slider).w(px(140.)),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(theme.muted_foreground)
                                        .child(SharedString::from(format!(
                                            "{:.0}%",
                                            skin.alpha * 100.0
                                        ))),
                                ),
                        ),
                ),
        )
        // 监控与提醒：状态栏显示项 / 趋势窗口 / 告警通知 / 开机自启
        .child(monitoring_card(cx, theme))
        // 框架信息
        .child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .bg(super::card_bg(theme))
                .border_1()
                .border_color(theme.border)
                .rounded(px(12.))
                .child(section_title(theme, tr("框架信息", "Frameworks")))
                .child(kv_row(theme, tr("界面框架", "UI framework"), "GPUI · gpui-kit 0.10".into()))
                .child(kv_row(theme, tr("系统采样", "Sampling"), "sysinfo 0.33".into()))
                .child(kv_row(theme, tr("原生绑定", "Bindings"), bindings.into()))
                .child(kv_row(theme, tr("渲染后端", "Renderer"), renderer.into()))
                .child(kv_row(theme, tr("系统", "OS"), os)),
        )
        // 关于：应用 / 版本 / 开发者 / 仓库 / 协议（开发者、仓库、协议可点击跳转）
        .child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .bg(super::card_bg(theme))
                .border_1()
                .border_color(theme.border)
                .rounded(px(12.))
                .child(section_title(theme, tr("关于", "About")))
                .child(kv_row(theme, tr("应用", "App"), "StatBar".into()))
                .child(kv_row(
                    theme,
                    tr("版本", "Version"),
                    format!("v{}", env!("CARGO_PKG_VERSION")),
                ))
                .child(kv_link_row(theme, "author", tr("开发者", "Developer"), AUTHOR, AUTHOR_URL))
                .child(kv_link_row(theme, "repo", tr("仓库", "Repository"), REPO_URL, REPO_URL))
                .child(kv_link_row(theme, "license", tr("协议", "License"), LICENSE, LICENSE_URL)),
        )
}

/// 颜色预设色块：选中用主题前景色描边，点击切换面板底色并持久化
fn swatch(
    cx: &mut Context<PanelView>,
    ix: usize,
    base: &[f32; 3],
    skin: &PanelSkin,
    theme: &Theme,
) -> impl IntoElement {
    // 拷贝为拥有的数组再进闭包（listener 回调要求 'static，局部引用不能逃逸）
    let base = *base;
    let packed = ((base[0] * 255.0) as u32) << 16
        | ((base[1] * 255.0) as u32) << 8
        | ((base[2] * 255.0) as u32);
    let color = gpui_kit::rgb(packed);
    let selected = panel_skin_base_eq(skin, &base);
    let border_color = if selected {
        theme.foreground
    } else {
        theme.border
    };
    div()
        .id(SharedString::from(format!("swatch-{ix}")))
        .on_click(cx.listener(move |_, _, _, cx| {
            crate::ui::set_panel_base(base);
            cx.notify();
        }))
        .flex()
        .justify_center()
        .items_center()
        .size(px(20.))
        .rounded(px(5.))
        .bg(color)
        .border_1()
        .border_color(border_color)
}

/// 面板底色预设是否匹配当前皮肤
fn panel_skin_base_eq(skin: &PanelSkin, base: &[f32; 3]) -> bool {
    skin.base
        .iter()
        .zip(base.iter())
        .all(|(a, b)| (a - b).abs() < 0.004)
}

fn section_title(theme: &Theme, title: &'static str) -> impl IntoElement {
    div()
        .text_size(px(11.))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(theme.muted_foreground)
        .child(title)
}

fn kv_row(theme: &Theme, label: &'static str, value: String) -> impl IntoElement {
    div()
        .flex()
        .justify_between()
        .child(div().text_color(theme.muted_foreground).child(label))
        .child(
            div()
                .text_size(px(12.))
                .text_color(theme.foreground)
                .child(SharedString::from(value)),
        )
}

/// 键值行，右侧数值为链接色，点击用默认浏览器打开 url
fn kv_link_row(
    theme: &Theme,
    id: &'static str,
    label: &'static str,
    value: &'static str,
    url: &'static str,
) -> impl IntoElement {
    let hover = theme.link_hover;
    div()
        .flex()
        .justify_between()
        .child(div().text_color(theme.muted_foreground).child(label))
        .child(
            div()
                .id(id)
                .text_size(px(12.))
                .text_color(theme.link)
                .underline()
                .cursor_pointer()
                .hover(move |s| s.text_color(hover))
                .on_click(move |_, _, _| crate::platform::open_url(url))
                .child(value),
        )
}

/// 趋势窗口分段选项（与 `sampler::HIST_WINDOWS` 下标一一对应）
fn hist_labels() -> [&'static str; 3] {
    [tr("2 分钟", "2 min"), tr("10 分钟", "10 min"), tr("30 分钟", "30 min")]
}

/// 监控与提醒卡片：状态栏显示项 / 趋势窗口 / 阈值告警通知 / 开机自启
fn monitoring_card(cx: &mut Context<PanelView>, theme: &Theme) -> impl IntoElement {
    let items = prefs::status_items();
    let mut card = div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .bg(super::card_bg(theme))
        .border_1()
        .border_color(theme.border)
        .rounded(px(12.))
        .child(section_title(theme, tr("监控与提醒", "Monitoring & alerts")))
        .child(super::detail::caption(
            theme,
            tr("状态栏显示项（至少保留一项）", "Status bar items (keep at least one)"),
        ));
    for kind in StatusKind::ALL {
        card = card.child(switch_row(
            theme,
            SharedString::from(format!("status-{kind:?}")),
            kind.label(),
            items.has(kind),
            cx.listener(move |_, on: &bool, _, cx| {
                // 拒绝取消最后一项：Switch 由下一轮渲染回弹到勾选状态
                if let Some(next) = items.with(kind, *on) {
                    prefs::set_status_items(next);
                    platform::redraw_status();
                }
                cx.notify();
            }),
        ));
    }
    card = card.child(
        div()
            .flex()
            .justify_between()
            .items_center()
            .child(div().text_color(theme.foreground).child(tr("趋势窗口", "Trend window")))
            .child(
                TabBar::new("hist-window")
                    .segmented()
                    .children(hist_labels())
                    .selected_index(sampler::hist_window_index())
                    .on_click(cx.listener(|_, ix: &usize, _, cx| {
                        sampler::set_hist_window(*ix);
                        prefs::save_hist_window(*ix);
                        cx.notify();
                    })),
            ),
    );
    if alert::DELIVERY_SUPPORTED {
        let cpu_min = alert::CPU_SUSTAIN_TICKS as f64 * sampler::TICK_SECS / 60.0;
        card = card
            .child(switch_row(
                theme,
                SharedString::from("alerts"),
                tr("阈值告警通知", "Threshold alerts"),
                prefs::alerts_on(),
                cx.listener(|_, on: &bool, _, cx| {
                    prefs::set_alerts_on(*on);
                    cx.notify();
                }),
            ))
            .child(kv_row(
                theme,
                tr("触发条件", "Triggers"),
                format!(
                    "CPU ≥ {:.0}% {} {:.0} {} · {} · {} < {:.0}%",
                    alert::CPU_HIGH_PCT,
                    tr("持续", "for"),
                    cpu_min,
                    tr("分钟", "min"),
                    tr("内存压力严重", "memory critical"),
                    tr("磁盘剩余", "disk free"),
                    alert::DISK_FREE_LOW_PCT
                ),
            ));
    }
    card.child(switch_row(
        theme,
        SharedString::from("autostart"),
        tr("开机自启", "Launch at login"),
        autostart::is_enabled(),
        cx.listener(|_, on: &bool, _, cx| {
            if let Err(e) = autostart::set_enabled(*on) {
                eprintln!("[statbar] 开机自启设置失败: {e}");
            }
            cx.notify();
        }),
    ))
}

/// 开关行：左侧标签，右侧 gpui-kit 开关
fn switch_row(
    theme: &Theme,
    id: SharedString,
    label: &'static str,
    checked: bool,
    on_change: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .flex()
        .justify_between()
        .items_center()
        .child(div().text_color(theme.foreground).child(label))
        .child(Switch::new(id).checked(checked).on_click(on_change))
}
