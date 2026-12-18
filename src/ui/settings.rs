//! 设置视图：外观（主题模式 / 语言 / 底色预设 / 透明度 / 速率单位）/ 监控与提醒 / 框架信息 / 关于。

use std::cell::RefCell;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::slider::{Slider, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::theme::Theme;
use gpui_kit::{
    App, Context, Div, InteractiveElement, IntoElement, ParentElement, Role, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px, rgb,
};

use super::{PanelSkin, PanelView, SKIN_DARK_END, SKIN_PRESETS, ThemeChoice, View};
use crate::app;
use crate::fmt::{self, SpeedUnit};
use crate::i18n::{self, Lang, LangChoice, tr};
use crate::prefs::{self, StatusKind};
use crate::{alert, autostart, platform, sampler};

/// 开发者署名、项目仓库与开源协议（关于卡片展示），以及点击后跳转的页面
const AUTHOR: &str = "dsjerry";
const AUTHOR_URL: &str = "https://github.com/dsjerry";
const REPO_URL: &str = "https://github.com/nova-fable/stat-bar";
const LICENSE: &str = "MIT";
const LICENSE_URL: &str = "https://github.com/nova-fable/stat-bar/blob/main/LICENSE";

/// 设置页缓存新鲜期：面板每 2s 通知重绘，超过该间隔未渲染视为「重新进入设置页」，
/// 此时让开机自启状态缓存失效并重读一次（外部改动也能同步）
const CACHE_FRESH: Duration = Duration::from_secs(4);

/// 设置页渲染缓存：设置视图没有独立状态结构，用线程局部缓存避免每 2s 重绘都做
/// 系统调用（读系统版本串 / 读开机自启 plist 或注册表）
#[derive(Default)]
struct SettingsCache {
    /// 系统版本串（运行期不变，首次计算后常驻）
    os_version: Option<String>,
    /// 开机自启当前状态（首次进入设置页读取，开关操作后本地更新）
    autostart: Option<bool>,
    /// 最近一次开机自启设置失败的标记（文案按当前语言渲染，故只存标记）
    autostart_failed: bool,
    /// 上次渲染设置页的时刻（用于识别重新进入设置页）
    last_render: Option<Instant>,
}

thread_local! {
    static CACHE: RefCell<SettingsCache> = RefCell::new(SettingsCache::default());
}

/// 每次渲染设置页先调用：长时间未渲染（= 重新进入设置页）时让开机自启缓存失效
fn tick_entry() {
    let now = Instant::now();
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        let stale = c
            .last_render
            .is_none_or(|t| now.duration_since(t) > CACHE_FRESH);
        if stale {
            c.autostart = None;
            c.autostart_failed = false;
        }
        c.last_render = Some(now);
    });
}

/// 缓存的系统版本串（`platform::os_version_string` 只在首次渲染设置页时调用一次）
fn cached_os_version() -> String {
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        c.os_version
            .get_or_insert_with(platform::os_version_string)
            .clone()
    })
}

/// 缓存的开机自启状态（首次进入设置页读取一次）+ 最近一次失败标记
fn cached_autostart() -> (bool, bool) {
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        let enabled = *c.autostart.get_or_insert_with(autostart::is_enabled);
        (enabled, c.autostart_failed)
    })
}

pub fn render(
    cx: &mut Context<PanelView>,
    theme: &Theme,
    slider: &gpui_kit::Entity<SliderState>,
) -> Div {
    tick_entry();
    let os = cached_os_version();
    let (bindings, renderer) = platform::ui_stack_info();
    let skin = super::panel_skin();
    let choice = super::theme_choice();
    // 底色预设按当前外观极性分组显示：暗色主题给深色组，亮色主题给亮色组
    let light_mode = !theme.mode.is_dark();
    // 速率单位：字节每秒 / 比特每秒（与测速页分段控件共用同一持久化状态）
    let speed_unit = fmt::speed_unit();

    div()
        .flex()
        .flex_col()
        .gap_3()
        // 头部：返回 + 标题
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .mb_2()
                .child(
                    Button::new("back-btn")
                        .ghost()
                        .compact()
                        .icon(IconName::ChevronLeft)
                        .tooltip(tr("返回", "Back"))
                        .accessibility_label(tr("返回", "Back"))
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
        )
        // 外观：主题模式 + 语言 + 底色预设 + 透明度 + 速率单位
        .child(
            card(theme)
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
                                .children(labeled_tabs(
                                    ThemeChoice::ALL.iter().map(|c| c.label()),
                                ))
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
                                .children(labeled_tabs(
                                    LangChoice::ALL.iter().map(|c| c.label()),
                                ))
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
                                    Slider::new(slider)
                                        .w(px(140.))
                                        .accessibility_label(tr("面板透明度", "Panel opacity")),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(theme.muted_foreground)
                                        .child(SharedString::from(format!(
                                            "{:.0}%",
                                            skin.alpha * 100.0
                                        ))),
                                ),
                        ),
                )
                // 速率单位：字节每秒 / 比特每秒（切换后主视图 / 详情页 / 测速页即时换算并持久化）
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .items_center()
                        .child(
                            div()
                                .text_color(theme.foreground)
                                .child(tr("速率单位", "Speed unit")),
                        )
                        .child(
                            TabBar::new("speed-unit-setting")
                                .segmented()
                                .children(labeled_tabs(
                                    SpeedUnit::ALL.iter().map(|u| u.option_label()),
                                ))
                                .selected_index(speed_unit.index())
                                .on_click(cx.listener(|_, ix: &usize, _, cx| {
                                    fmt::set_speed_unit(SpeedUnit::from_index(*ix));
                                    cx.notify();
                                })),
                        ),
                ),
        )
        // 监控与提醒：显示项 / 趋势窗口 / 告警通知 / 开机自启
        .child(monitoring_card(cx, theme))
        // 框架信息
        .child(
            card(theme)
                .child(section_title(theme, tr("框架信息", "Frameworks")))
                .child(kv_row(theme, tr("界面框架", "UI framework"), "GPUI · gpui-kit 0.10".into()))
                .child(kv_row(theme, tr("系统采样", "Sampling"), "sysinfo 0.33".into()))
                .child(kv_row(theme, tr("原生绑定", "Bindings"), bindings.into()))
                .child(kv_row(theme, tr("渲染后端", "Renderer"), renderer.into()))
                .child(kv_row(theme, tr("系统", "OS"), os)),
        )
        // 关于：应用 / 版本 / 开发者 / 仓库 / 协议（开发者、仓库、协议可点击跳转）
        .child(
            card(theme)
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

/// 卡片外壳：圆角 + 描边 + 主题底色 × 面板透明度。
/// 不用 gpui-kit `GroupBox`：其内置底色直接取 `theme.group_box`，不乘面板透明度，
/// 会在半透明面板上露出不透明卡片；待 ui/mod.rs 抽出共享 card_shell 后统一替换。
fn card(theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .bg(super::card_bg(theme))
        .border_1()
        .border_color(theme.border)
        .rounded(px(12.))
}

/// 给分段控件生成带无障碍名称的 Tab（可见标签即无障碍名）
fn labeled_tabs(labels: impl Iterator<Item = &'static str>) -> Vec<Tab> {
    labels
        .map(|l| Tab::new().label(l).aria_label(l))
        .collect()
}

/// 颜色预设色块：选中用主题前景色描边 + 对勾标记，点击切换面板底色并持久化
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
    // 对勾颜色按底色亮度取黑 / 白，保证与任意预设色都有足够对比（对比色而非主题色）
    let luminance = 0.299 * base[0] + 0.587 * base[1] + 0.114 * base[2];
    let check_color = if luminance > 0.55 {
        gpui_kit::Hsla::from(rgb(0x000000))
    } else {
        gpui_kit::Hsla::from(rgb(0xffffff))
    };
    let label = format!("{} {}", tr("底色预设", "Base color preset"), ix + 1);
    let sw = div()
        .id(SharedString::from(format!("swatch-{ix}")))
        .role(Role::Button)
        .aria_label(SharedString::from(label))
        .cursor_pointer()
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
        .border_color(border_color)
        .children(
            selected.then(|| {
                Icon::new(IconName::Check)
                    .size(px(12.))
                    .text_color(check_color)
            }),
        );
    if selected {
        sw.border_2()
    } else {
        sw.border_1()
    }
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
        .text_size(px(12.))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(theme.muted_foreground)
        .child(title)
}

/// 卡片内的说明文字（12px，略小于正文 13px）
fn card_caption(theme: &Theme, text: &'static str) -> impl IntoElement {
    div()
        .text_size(px(12.))
        .text_color(theme.muted_foreground)
        .child(text)
}

/// 键值行：左标签固定不换行，右数值可收缩（超长英文以省略号截断，不撑破卡片）
fn kv_row(theme: &Theme, label: &'static str, value: String) -> impl IntoElement {
    div()
        .flex()
        .justify_between()
        .items_center()
        .gap_2()
        .child(
            div()
                .flex_shrink_0()
                .text_color(theme.muted_foreground)
                .child(label),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(12.))
                .text_color(theme.foreground)
                .child(SharedString::from(value)),
        )
}

/// 两行键值块：标题在上、内容在下可换行（触发条件等长文案用）
fn kv_block(theme: &Theme, label: &'static str, value: String) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().text_color(theme.muted_foreground).child(label))
        .child(
            div()
                .min_w_0()
                .text_size(px(12.))
                .text_color(theme.foreground)
                .child(SharedString::from(value)),
        )
}

/// 键值行，右侧数值为 gpui-kit 链接按钮（点击用默认浏览器打开 url）
fn kv_link_row(
    theme: &Theme,
    id: &'static str,
    label: &'static str,
    value: &'static str,
    url: &'static str,
) -> impl IntoElement {
    let accessibility = format!("{label}: {value}");
    div()
        .flex()
        .justify_between()
        .items_center()
        .gap_2()
        .child(
            div()
                .flex_shrink_0()
                .text_color(theme.muted_foreground)
                .child(label),
        )
        .child(
            Button::new(id)
                .link()
                .compact()
                .label(value)
                .text_size(px(12.))
                .tooltip(url)
                .accessibility_label(SharedString::from(accessibility))
                .on_click(move |_, _, _| platform::open_url(url)),
        )
}

/// 趋势窗口分段标签：由 `sampler::HIST_WINDOWS`（tick 数）与 `sampler::TICK_SECS`
/// 推导，窗口数量变化时自动跟随，不再与常量隐式耦合
fn hist_labels() -> Vec<String> {
    sampler::HIST_WINDOWS
        .iter()
        .map(|ticks| {
            let secs = *ticks as f64 * sampler::TICK_SECS;
            match i18n::lang() {
                Lang::Zh => {
                    if secs >= 60.0 {
                        format!("{:.0} 分钟", secs / 60.0)
                    } else {
                        format!("{:.0} 秒", secs)
                    }
                }
                Lang::En => {
                    if secs >= 60.0 {
                        format!("{:.0} min", secs / 60.0)
                    } else {
                        format!("{:.0} s", secs)
                    }
                }
            }
        })
        .collect()
}

/// 监控与提醒卡片：显示项 / 趋势窗口 / 阈值告警通知 / 开机自启
fn monitoring_card(cx: &mut Context<PanelView>, theme: &Theme) -> impl IntoElement {
    let items = prefs::status_items();
    let (autostart_on, autostart_failed) = cached_autostart();
    let mut card = card(theme)
        .child(section_title(theme, tr("监控与提醒", "Monitoring & alerts")))
        .child(card_caption(
            theme,
            tr(
                "菜单栏 / 托盘显示项（至少保留一项）",
                "Menu bar / tray items (keep at least one)",
            ),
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
                    .children(
                        hist_labels()
                            .into_iter()
                            .map(|l| Tab::new().label(l.clone()).aria_label(l)),
                    )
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
        // 触发条件整句按语言取模板，再填入数值（不做中英文片段拼接）
        let trigger_text = tr(
            "CPU ≥ {cpu}% 持续 {min} 分钟 · 内存压力严重 · 磁盘剩余 < {disk}%",
            "CPU ≥ {cpu}% for {min} min · Memory critical · Disk free < {disk}%",
        )
        .replace("{cpu}", &format!("{:.0}", alert::CPU_HIGH_PCT))
        .replace("{min}", &format!("{cpu_min:.0}"))
        .replace("{disk}", &format!("{:.0}", alert::DISK_FREE_LOW_PCT));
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
            .child(kv_block(theme, tr("触发条件", "Triggers"), trigger_text));
    }
    card = card.child(switch_row(
        theme,
        SharedString::from("autostart"),
        tr("开机自启", "Launch at login"),
        autostart_on,
        cx.listener(|_, on: &bool, _, cx| {
            match autostart::set_enabled(*on) {
                Ok(()) => {
                    CACHE.with(|c| {
                        let mut c = c.borrow_mut();
                        c.autostart = Some(*on);
                        c.autostart_failed = false;
                    });
                }
                Err(e) => {
                    // 保留错误详情到标准错误，界面显示通用双语提示（不依赖底层错误文案语言）
                    eprintln!("[statbar] 开机自启设置失败: {e}");
                    let actual = autostart::is_enabled();
                    CACHE.with(|c| {
                        let mut c = c.borrow_mut();
                        c.autostart = Some(actual);
                        c.autostart_failed = true;
                    });
                }
            }
            cx.notify();
        }),
    ));
    if autostart_failed {
        card = card.child(
            div()
                .text_size(px(11.))
                .text_color(theme.danger)
                .child(tr("设置失败，请检查权限", "Failed — check permissions")),
        );
    }
    card
}

/// 开关行：左侧标签，右侧 gpui-kit 开关（可见标签同时作为无障碍名称与 tooltip）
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
        .child(
            Switch::new(id)
                .checked(checked)
                .accessibility_label(label)
                .tooltip(label)
                .on_click(on_change),
        )
}
