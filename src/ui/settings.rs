//! 设置视图：外观（主题模式 / 语言 / 底色预设 / 透明度 / 速率单位）/ 监控与提醒
//! （状态栏显示项 / 趋势窗口 / 告警配置与最近告警 / 开机自启）/ 系统信息与诊断复制 / 框架信息 / 关于。

use std::cell::RefCell;
use std::cmp::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::slider::{Slider, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::theme::Theme;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::Icon;
use gpui_kit::component::Sizable;
use gpui_kit::{
    div, px, rgb, App, Context, Div, InteractiveElement, IntoElement, ParentElement, Role,
    SharedString, StatefulInteractiveElement, Styled, Window,
};

use super::{card_shell, PanelSkin, PanelView, ThemeChoice, View, SKIN_DARK_END, SKIN_PRESETS};
use crate::app;
use crate::fmt::{self, SpeedUnit};
use crate::i18n::{self, tr, Lang, LangChoice};
use crate::prefs::{self, StatusKind};
use crate::sampler::PowerStatus;
use crate::{alert, autostart, platform, sampler};

/// 开发者署名、项目仓库与开源协议（关于卡片展示），以及点击后跳转的页面
const AUTHOR: &str = "dsjerry";
const AUTHOR_URL: &str = "https://github.com/dsjerry";
const REPO_URL: &str = "https://github.com/nova-fable/stat-bar";
const LICENSE: &str = "MIT";
const LICENSE_URL: &str = "https://github.com/nova-fable/stat-bar/blob/main/LICENSE";

/// 设置页缓存新鲜期：面板每 2s 通知重绘，超过该间隔未渲染视为「重新进入设置页」，
/// 此时让可刷新缓存（开机自启状态 / 最近告警 / 系统信息）失效并重读一次
const CACHE_FRESH: Duration = Duration::from_secs(4);

/// 告警配置档位（CPU 阈值 %）
const CPU_PCT_OPTIONS: [f64; 4] = [70.0, 80.0, 90.0, 95.0];
/// 告警配置档位（CPU 持续秒数；默认 120s）
const CPU_SUSTAIN_OPTIONS: [f64; 4] = [30.0, 60.0, 120.0, 300.0];
/// 告警配置档位（内存 critical 持续秒数；默认 4s）
const MEM_SUSTAIN_OPTIONS: [f64; 4] = [4.0, 10.0, 30.0, 60.0];
/// 告警配置档位（磁盘低容量剩余 %；默认 10%）
const DISK_LOW_OPTIONS: [f64; 4] = [5.0, 10.0, 15.0, 20.0];
/// 告警配置档位（同类告警静默期秒数；默认 300s）
const COOLDOWN_OPTIONS: [f64; 4] = [60.0, 150.0, 300.0, 600.0];
/// 最近告警最多展示条数（最新在前）
const RECENT_SHOW_MAX: usize = 5;

/// 系统信息（首次进入设置页读取后缓存，不在每帧渲染重复查询）
#[derive(Clone, Default)]
struct SystemInfo {
    cpu_model: Option<String>,
    logical_cores: usize,
    mem_total_bytes: Option<u64>,
    uptime_secs: Option<u64>,
}

/// 复制诊断快照的结果状态（仅点击后更新）
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum CopyState {
    #[default]
    Idle,
    Copied,
    Failed,
}

/// 设置页渲染缓存：设置视图没有独立状态结构，用线程局部缓存避免每 2s 重绘都做
/// 系统调用（读系统版本串 / 开机自启 / 系统信息 / 最近告警）
#[derive(Default)]
struct SettingsCache {
    /// 系统版本串（运行期不变，首次计算后常驻）
    os_version: Option<String>,
    /// 开机自启当前状态（首次进入设置页读取，开关操作后本地更新）
    autostart: Option<bool>,
    /// 最近一次开机自启设置失败的标记（文案按当前语言渲染，故只存标记）
    autostart_failed: bool,
    /// 最近告警（None = 尚未读取；重新进入设置页 / 点刷新时重读）
    recent_alerts: Option<Vec<alert::AlertRecord>>,
    /// 系统信息（None = 尚未读取；重新进入设置页时重读）
    system_info: Option<SystemInfo>,
    /// 复制诊断快照的结果（仅点击后更新）
    copy_state: CopyState,
    /// 上次渲染设置页的时刻（用于识别重新进入设置页）
    last_render: Option<Instant>,
}

thread_local! {
    static CACHE: RefCell<SettingsCache> = RefCell::new(SettingsCache::default());
}

/// 每次渲染设置页先调用：长时间未渲染（= 重新进入设置页）时让可刷新缓存失效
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
            c.recent_alerts = None;
            c.system_info = None;
            c.copy_state = CopyState::Idle;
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

/// 缓存的系统信息（重新进入设置页时失效重读一次）
fn cached_system_info() -> SystemInfo {
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        c.system_info
            .get_or_insert_with(|| SystemInfo {
                cpu_model: platform::cpu_model(),
                logical_cores: platform::logical_cores(),
                mem_total_bytes: platform::mem_total_bytes(),
                uptime_secs: platform::uptime_secs(),
            })
            .clone()
    })
}

/// 缓存的最近告警（旧 → 新；重新进入设置页或点刷新时重读）
fn cached_recent_alerts() -> Vec<alert::AlertRecord> {
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        c.recent_alerts
            .get_or_insert_with(alert::recent_alerts)
            .clone()
    })
}

/// 重新读取最近告警（刷新按钮 / 事件驱动，不依赖 2s 自动重绘）
fn refresh_recent_alerts() {
    let list = alert::recent_alerts();
    CACHE.with(|c| {
        c.borrow_mut().recent_alerts = Some(list);
    });
}

/// 当前复制诊断状态
fn copy_state() -> CopyState {
    CACHE.with(|c| c.borrow().copy_state)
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
            card_shell(theme)
                .child(section_title(theme, tr("外观", "Appearance")))
                // 主题：跟随系统 / 亮色 / 暗色（gpui-kit 分段控件）
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .items_center()
                        .child(
                            div()
                                .text_color(theme.foreground)
                                .child(tr("主题", "Theme")),
                        )
                        .child(
                            TabBar::new("theme-choice")
                                .segmented()
                                .children(labeled_tabs(ThemeChoice::ALL.iter().map(|c| c.label())))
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
                        .child(
                            div()
                                .text_color(theme.foreground)
                                .child(tr("语言", "Language")),
                        )
                        .child(
                            TabBar::new("lang-choice")
                                .segmented()
                                .children(labeled_tabs(LangChoice::ALL.iter().map(|c| c.label())))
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
                        .child(
                            div()
                                .text_color(theme.foreground)
                                .child(tr("底色", "Base color")),
                        )
                        .child(
                            div().flex().gap_1().items_center().children(
                                SKIN_PRESETS
                                    .iter()
                                    .enumerate()
                                    .filter(|(ix, _)| (*ix >= SKIN_DARK_END) == light_mode)
                                    .map(|(ix, base)| swatch(cx, ix, base, &skin, theme)),
                            ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .items_center()
                        .child(
                            div()
                                .text_color(theme.foreground)
                                .child(tr("透明度", "Opacity")),
                        )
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
        // 监控与提醒：显示项 / 趋势窗口 / 告警配置 / 开机自启
        .child(monitoring_card(cx, theme))
        // 最近告警记录（最新在前，可手动刷新）
        .child(recent_alerts_card(cx, theme))
        // 系统信息 + 诊断快照复制（数据读取一次后缓存）
        .child(system_info_card(cx, theme, &os))
        // 框架信息
        .child(
            card_shell(theme)
                .child(section_title(theme, tr("框架信息", "Frameworks")))
                .child(kv_row(
                    theme,
                    tr("界面框架", "UI framework"),
                    "GPUI · gpui-kit 0.10".into(),
                ))
                .child(kv_row(
                    theme,
                    tr("系统采样", "Sampling"),
                    "sysinfo 0.33".into(),
                ))
                .child(kv_row(theme, tr("原生绑定", "Bindings"), bindings.into()))
                .child(kv_row(theme, tr("渲染后端", "Renderer"), renderer.into())),
        )
        // 关于：应用 / 版本 / 开发者 / 仓库 / 协议（开发者、仓库、协议可点击跳转）
        .child(
            card_shell(theme)
                .child(section_title(theme, tr("关于", "About")))
                .child(kv_row(theme, tr("应用", "App"), "StatBar".into()))
                .child(kv_row(
                    theme,
                    tr("版本", "Version"),
                    format!("v{}", env!("CARGO_PKG_VERSION")),
                ))
                .child(kv_link_row(
                    theme,
                    "author",
                    tr("开发者", "Developer"),
                    AUTHOR,
                    AUTHOR_URL,
                ))
                .child(kv_link_row(
                    theme,
                    "repo",
                    tr("仓库", "Repository"),
                    REPO_URL,
                    REPO_URL,
                ))
                .child(kv_link_row(
                    theme,
                    "license",
                    tr("协议", "License"),
                    LICENSE,
                    LICENSE_URL,
                )),
        )
}

/// 给分段控件生成带无障碍名称的 Tab（可见标签即无障碍名）
fn labeled_tabs(labels: impl Iterator<Item = &'static str>) -> Vec<Tab> {
    labels.map(|l| Tab::new().label(l).aria_label(l)).collect()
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
        .children(selected.then(|| {
            Icon::new(IconName::Check)
                .size(px(12.))
                .text_color(check_color)
        }));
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

/// 监控与提醒卡片：显示项 / 趋势窗口 / 告警配置 / 开机自启
fn monitoring_card(cx: &mut Context<PanelView>, theme: &Theme) -> impl IntoElement {
    let items = prefs::status_items();
    let (autostart_on, autostart_failed) = cached_autostart();
    let mut card = card_shell(theme)
        .child(section_title(
            theme,
            tr("监控与提醒", "Monitoring & alerts"),
        ))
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
            .child(
                div()
                    .text_color(theme.foreground)
                    .child(tr("趋势窗口", "Trend window")),
            )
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
        let cfg = prefs::alert_config();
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
            .child(card_caption(
                theme,
                tr(
                    "总开关；关闭后仍会判定并记录最近告警，只是不弹通知。下方分项开关控制各类告警是否参与判定。",
                    "Master switch; when off, alerts are still evaluated and recorded under Recent alerts, just without notifications. Per-kind switches below decide which alerts are evaluated.",
                ),
            ))
            // CPU 告警：开关 + 阈值 + 持续时长
            .child(switch_row(
                theme,
                SharedString::from("alert-cpu"),
                tr("CPU 告警", "CPU alerts"),
                cfg.cpu_enabled,
                cx.listener(|_, on: &bool, _, cx| {
                    let mut next = prefs::alert_config();
                    next.cpu_enabled = *on;
                    prefs::set_alert_config(next.clamped());
                    cx.notify();
                }),
            ))
            .child(segmented_row(
                theme,
                "alert-cpu-pct",
                tr("CPU 阈值", "CPU threshold"),
                tr(
                    "CPU 使用率达到该阈值后告警",
                    "Alert when CPU usage reaches this threshold",
                ),
                percent_labels(&CPU_PCT_OPTIONS),
                nearest_option_index(&CPU_PCT_OPTIONS, cfg.cpu_pct as f64),
                cx.listener(|_, ix: &usize, _, cx| {
                    let Some(&opt) = CPU_PCT_OPTIONS.get(*ix) else {
                        return;
                    };
                    let mut next = prefs::alert_config();
                    next.cpu_pct = opt as f32;
                    prefs::set_alert_config(next.clamped());
                    cx.notify();
                }),
            ))
            .child(segmented_row(
                theme,
                "alert-cpu-sustain",
                tr("CPU 持续时间", "CPU duration"),
                tr(
                    "CPU 超过阈值需持续的时长",
                    "How long CPU must stay above the threshold",
                ),
                secs_labels(&CPU_SUSTAIN_OPTIONS),
                nearest_option_index(&CPU_SUSTAIN_OPTIONS, cfg.cpu_sustain_secs as f64),
                cx.listener(|_, ix: &usize, _, cx| {
                    let Some(&opt) = CPU_SUSTAIN_OPTIONS.get(*ix) else {
                        return;
                    };
                    let mut next = prefs::alert_config();
                    next.cpu_sustain_secs = opt as u32;
                    prefs::set_alert_config(next.clamped());
                    cx.notify();
                }),
            ))
            // 内存告警：开关 + 持续时长
            .child(switch_row(
                theme,
                SharedString::from("alert-mem"),
                tr("内存告警（严重压力）", "Memory alerts (critical)"),
                cfg.mem_enabled,
                cx.listener(|_, on: &bool, _, cx| {
                    let mut next = prefs::alert_config();
                    next.mem_enabled = *on;
                    prefs::set_alert_config(next.clamped());
                    cx.notify();
                }),
            ))
            .child(segmented_row(
                theme,
                "alert-mem-sustain",
                tr("内存持续时间", "Memory duration"),
                tr(
                    "内存压力处于严重等级需持续的时长",
                    "How long critical memory pressure must last",
                ),
                secs_labels(&MEM_SUSTAIN_OPTIONS),
                nearest_option_index(&MEM_SUSTAIN_OPTIONS, cfg.mem_sustain_secs as f64),
                cx.listener(|_, ix: &usize, _, cx| {
                    let Some(&opt) = MEM_SUSTAIN_OPTIONS.get(*ix) else {
                        return;
                    };
                    let mut next = prefs::alert_config();
                    next.mem_sustain_secs = opt as u32;
                    prefs::set_alert_config(next.clamped());
                    cx.notify();
                }),
            ))
            // 磁盘告警：开关 + 剩余阈值
            .child(switch_row(
                theme,
                SharedString::from("alert-disk"),
                tr("磁盘空间告警", "Disk space alerts"),
                cfg.disk_enabled,
                cx.listener(|_, on: &bool, _, cx| {
                    let mut next = prefs::alert_config();
                    next.disk_enabled = *on;
                    prefs::set_alert_config(next.clamped());
                    cx.notify();
                }),
            ))
            .child(segmented_row(
                theme,
                "alert-disk-low",
                tr("剩余阈值", "Free threshold"),
                tr(
                    "磁盘剩余空间低于该百分比时告警",
                    "Alert when free disk space falls below this percentage",
                ),
                percent_labels(&DISK_LOW_OPTIONS),
                nearest_option_index(&DISK_LOW_OPTIONS, cfg.disk_free_low_pct),
                cx.listener(|_, ix: &usize, _, cx| {
                    let Some(&opt) = DISK_LOW_OPTIONS.get(*ix) else {
                        return;
                    };
                    let mut next = prefs::alert_config();
                    next.disk_free_low_pct = opt;
                    prefs::set_alert_config(next.clamped());
                    cx.notify();
                }),
            ))
            // 静默期（同类告警去重后的冷却时长）
            .child(segmented_row(
                theme,
                "alert-cooldown",
                tr("静默期", "Cooldown"),
                tr(
                    "同类告警再次触发前的最短间隔",
                    "Minimum gap before the same alert fires again",
                ),
                secs_labels(&COOLDOWN_OPTIONS),
                nearest_option_index(&COOLDOWN_OPTIONS, cfg.cooldown_secs as f64),
                cx.listener(|_, ix: &usize, _, cx| {
                    let Some(&opt) = COOLDOWN_OPTIONS.get(*ix) else {
                        return;
                    };
                    let mut next = prefs::alert_config();
                    next.cooldown_secs = opt as u64;
                    prefs::set_alert_config(next.clamped());
                    cx.notify();
                }),
            ));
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

/// 百分比档位标签（如 "70%" "80%"）
fn percent_labels(options: &[f64]) -> Vec<String> {
    options.iter().map(|v| format!("{v:.0}%")).collect()
}

/// 秒数档位标签（如 "30s" "60s"，单位符号跨语言一致，节省面板宽度）
fn secs_labels(options: &[f64]) -> Vec<String> {
    options.iter().map(|v| format!("{v:.0}s")).collect()
}

/// 在档位列表中找与当前值最接近的下标（持久化值被手动改写成非档位值时也能回显）
fn nearest_option_index(options: &[f64], value: f64) -> usize {
    options
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            let da = (**a - value).abs();
            let db = (**b - value).abs();
            da.partial_cmp(&db).unwrap_or(Ordering::Equal)
        })
        .map_or(0, |(ix, _)| ix)
}

/// 分段选项配置行：左侧标签（带 tooltip），右侧 gpui-kit TabBar（分段，每项带无障碍名）
fn segmented_row(
    theme: &Theme,
    id: &'static str,
    label: &'static str,
    tip: &'static str,
    labels: Vec<String>,
    selected: usize,
    on_click: impl Fn(&usize, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let tabs = labels.into_iter().map(|l| {
        let aria = format!("{label} {l}");
        Tab::new().label(l).aria_label(aria)
    });
    let label_id = SharedString::from(format!("{id}-label"));
    div()
        .flex()
        .justify_between()
        .items_center()
        .gap_2()
        .child(
            div()
                .id(label_id)
                .flex_shrink_0()
                .text_size(px(12.))
                .text_color(theme.muted_foreground)
                .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
                .child(label),
        )
        .child(
            TabBar::new(id)
                .segmented()
                .small()
                .children(tabs)
                .selected_index(selected)
                .on_click(on_click),
        )
}

/// 最近告警卡片：最新在前（最多 `RECENT_SHOW_MAX` 条）+ 手动刷新按钮
/// （设置页不依赖 2s 自动重绘；进入设置页时重读缓存，也可点「刷新」）
fn recent_alerts_card(cx: &mut Context<PanelView>, theme: &Theme) -> Div {
    let records = cached_recent_alerts();
    let mut card = card_shell(theme).child(
        div()
            .flex()
            .justify_between()
            .items_center()
            .child(section_title(theme, tr("最近告警", "Recent alerts")))
            .child(
                Button::new("refresh-alerts")
                    .ghost()
                    .compact()
                    .icon(IconName::RefreshCw)
                    .label(tr("刷新", "Refresh"))
                    .tooltip(tr("重新读取最近告警记录", "Reload recent alert records"))
                    .accessibility_label(tr("刷新最近告警", "Refresh recent alerts"))
                    .on_click(cx.listener(|_, _, _, cx| {
                        refresh_recent_alerts();
                        cx.notify();
                    })),
            ),
    );
    if records.is_empty() {
        card = card.child(card_caption(theme, tr("暂无告警", "No alerts")));
    } else {
        let now = unix_now_secs();
        for rec in records.iter().rev().take(RECENT_SHOW_MAX) {
            let (title, body) = alert::record_message(rec);
            let ago = relative_time_text(now, rec.timestamp_secs);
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
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.))
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(theme.danger)
                                    .child(SharedString::from(title)),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(11.))
                                    .text_color(theme.muted_foreground)
                                    .child(SharedString::from(ago)),
                            ),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(12.))
                            .text_color(theme.foreground)
                            .child(SharedString::from(body)),
                    ),
            );
        }
    }
    card
}

/// 当前 Unix 时间戳（秒）
fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// 相对时间文案（纯函数，便于单测）：刚刚 / N 秒前 / N 分钟前 / N 小时前 / N 天前
fn relative_time_text(now_secs: u64, ts_secs: u64) -> String {
    if ts_secs == 0 {
        return "—".into();
    }
    // 系统时钟回拨时 saturating_sub 归零，按「刚刚」展示
    let delta = now_secs.saturating_sub(ts_secs);
    match delta {
        0..=5 => tr("刚刚", "just now").to_string(),
        6..=59 => tr("{n} 秒前", "{n} s ago").replace("{n}", &delta.to_string()),
        60..=3599 => tr("{n} 分钟前", "{n} min ago").replace("{n}", &(delta / 60).to_string()),
        3600..=86_399 => tr("{n} 小时前", "{n} h ago").replace("{n}", &(delta / 3600).to_string()),
        _ => tr("{n} 天前", "{n} d ago").replace("{n}", &(delta / 86_400).to_string()),
    }
}

/// 逻辑核心数展示：读不到（0）显示占位符「—」，不编造
fn fmt_cores(cores: usize) -> String {
    if cores == 0 {
        "—".into()
    } else {
        cores.to_string()
    }
}

/// 物理内存总量展示：字节 → GB（一位小数）；读不到 / 0 显示「—」
fn fmt_mem_total(bytes: Option<u64>) -> String {
    match bytes {
        Some(b) if b > 0 => format!("{:.1} GB", b as f64 / 1024.0 / 1024.0 / 1024.0),
        _ => "—".into(),
    }
}

/// 电池 / 电源状态文案（百分比读不到时不编造，只显示供电状态）
fn power_text(power: PowerStatus) -> String {
    let state = if power.charging {
        tr("充电中", "Charging")
    } else if power.on_ac {
        tr("接通电源", "On AC power")
    } else {
        tr("使用电池", "On battery")
    };
    match power.percent {
        Some(p) if p.is_finite() => format!("{:.0}% · {state}", p.clamp(0.0, 100.0)),
        _ => state.to_string(),
    }
}

/// 系统信息卡片：CPU / 核心数 / 内存 / 运行时长 / 系统版本（均缓存）+ 电源行（有则显示）
/// + 复制诊断快照按钮（点击时按 main.rs dump_json 相同方式组装并写入剪贴板）
fn system_info_card(cx: &mut Context<PanelView>, theme: &Theme, os: &str) -> Div {
    let info = cached_system_info();
    let snap = sampler::snapshot();
    let copied = copy_state();
    let mut card = card_shell(theme)
        .child(section_title(theme, tr("系统信息", "System information")))
        .child(kv_row(
            theme,
            tr("处理器", "Processor"),
            info.cpu_model.clone().unwrap_or_else(|| "—".into()),
        ))
        .child(kv_row(
            theme,
            tr("逻辑核心", "Logical cores"),
            fmt_cores(info.logical_cores),
        ))
        .child(kv_row(
            theme,
            tr("物理内存", "Physical memory"),
            fmt_mem_total(info.mem_total_bytes),
        ))
        .child(kv_row(
            theme,
            tr("运行时长", "Uptime"),
            info.uptime_secs.map_or_else(|| "—".into(), fmt::fmt_uptime),
        ))
        .child(kv_row(theme, tr("系统", "OS"), os.to_string()));
    // 电池 / 电源状态：无电池（台式机）或读不到时为 None，不显示该行
    if let Some(power) = snap.power {
        card = card.child(kv_row(theme, tr("电源", "Power"), power_text(power)));
    }
    let feedback: Option<gpui_kit::AnyElement> = match copied {
        CopyState::Idle => None,
        CopyState::Copied => Some(
            div()
                .text_size(px(12.))
                .text_color(theme.success)
                .child(tr("已复制", "Copied"))
                .into_any_element(),
        ),
        CopyState::Failed => Some(
            div()
                .min_w_0()
                .text_size(px(12.))
                .text_color(theme.danger)
                .child(tr("复制失败", "Copy failed"))
                .into_any_element(),
        ),
    };
    card.child(
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                Button::new("copy-diag")
                    .ghost()
                    .compact()
                    .icon(IconName::Copy)
                    .label(tr("复制诊断快照", "Copy diagnostics"))
                    .tooltip(tr(
                        "把当前快照与历史导出为 JSON 并复制到剪贴板",
                        "Export the current snapshot and history as JSON to the clipboard",
                    ))
                    .accessibility_label(tr("复制诊断快照", "Copy diagnostics"))
                    .on_click(cx.listener(|_, _, _, cx| {
                        // 与 main.rs `--dump-json` 相同组装方式（点击时一次性执行，不驻留）
                        let json = sampler::dump_json(
                            &sampler::snapshot(),
                            &sampler::hist(),
                            &sampler::core_usage(),
                            // main.rs 使用 sampler::volumes() 现读卷容量（volume_list 是
                            // 只在磁盘详情 / 30 tick 节拍刷新的缓存，可能为空）
                            &sampler::volumes(),
                        );
                        let next = match platform::copy_to_clipboard(&json) {
                            Ok(()) => CopyState::Copied,
                            Err(e) => {
                                eprintln!("[statbar] 复制诊断快照失败: {e}");
                                CopyState::Failed
                            }
                        };
                        CACHE.with(|c| c.borrow_mut().copy_state = next);
                        cx.notify();
                    })),
            )
            .children(feedback),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_option_index_picks_closest_value() {
        assert_eq!(nearest_option_index(&CPU_PCT_OPTIONS, 90.0), 2);
        assert_eq!(nearest_option_index(&CPU_PCT_OPTIONS, 100.0), 3);
        assert_eq!(nearest_option_index(&CPU_PCT_OPTIONS, 10.0), 0);
        assert_eq!(nearest_option_index(&COOLDOWN_OPTIONS, 300.0), 2);
        // 非档位值（如手动改写持久化）回暖到最近档位
        assert_eq!(nearest_option_index(&COOLDOWN_OPTIONS, 280.0), 2);
        // 非有限值不 panic
        assert_eq!(nearest_option_index(&CPU_PCT_OPTIONS, f64::NAN), 0);
    }

    #[test]
    fn option_labels_format_percent_and_seconds() {
        assert_eq!(
            percent_labels(&CPU_PCT_OPTIONS),
            ["70%", "80%", "90%", "95%"]
        );
        assert_eq!(
            percent_labels(&DISK_LOW_OPTIONS),
            ["5%", "10%", "15%", "20%"]
        );
        assert_eq!(
            secs_labels(&CPU_SUSTAIN_OPTIONS),
            ["30s", "60s", "120s", "300s"]
        );
        assert_eq!(
            secs_labels(&MEM_SUSTAIN_OPTIONS),
            ["4s", "10s", "30s", "60s"]
        );
        assert_eq!(
            secs_labels(&COOLDOWN_OPTIONS),
            ["60s", "150s", "300s", "600s"]
        );
    }

    #[test]
    fn relative_time_text_covers_ranges() {
        let now = 1_000_000;
        assert_eq!(relative_time_text(now, 0), "—");
        assert_eq!(relative_time_text(now, now - 2), tr("刚刚", "just now"));
        assert_eq!(
            relative_time_text(now, now - 30),
            tr("{n} 秒前", "{n} s ago").replace("{n}", "30")
        );
        assert_eq!(
            relative_time_text(now, now - 180),
            tr("{n} 分钟前", "{n} min ago").replace("{n}", "3")
        );
        assert_eq!(
            relative_time_text(now, now - 7200),
            tr("{n} 小时前", "{n} h ago").replace("{n}", "2")
        );
        assert_eq!(
            relative_time_text(now, now - 172_800),
            tr("{n} 天前", "{n} d ago").replace("{n}", "2")
        );
        // 时钟回拨（未来时间戳）按刚刚处理，不 panic
        assert_eq!(relative_time_text(now, now + 100), tr("刚刚", "just now"));
    }

    #[test]
    fn system_info_formatters_do_not_fabricate() {
        assert_eq!(fmt_cores(0), "—");
        assert_eq!(fmt_cores(10), "10");
        assert_eq!(fmt_mem_total(None), "—");
        assert_eq!(fmt_mem_total(Some(0)), "—");
        assert_eq!(fmt_mem_total(Some(16 * 1024 * 1024 * 1024)), "16.0 GB");
        assert_eq!(
            power_text(PowerStatus {
                percent: None,
                charging: true,
                on_ac: true
            }),
            tr("充电中", "Charging")
        );
        assert_eq!(
            power_text(PowerStatus {
                percent: None,
                charging: false,
                on_ac: true
            }),
            tr("接通电源", "On AC power")
        );
        assert_eq!(
            power_text(PowerStatus {
                percent: None,
                charging: false,
                on_ac: false
            }),
            tr("使用电池", "On battery")
        );
        assert!(power_text(PowerStatus {
            percent: Some(87.5),
            charging: true,
            on_ac: true
        })
        .contains("88%"));
    }
}
