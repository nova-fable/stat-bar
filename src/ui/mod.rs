//! 面板 UI：视图切换（主页 / 设置 / 资源详情）+ 共享部件。

mod detail;
mod home;
mod procs;
mod settings;
mod speedtest;

use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::slider::{SliderEvent, SliderState, SliderValue};
use gpui_kit::{
    canvas, div, point, px, rgb, App, AppContext, Context, Div, Entity, FocusHandle, FontWeight,
    Hsla, InteractiveElement, IntoElement, KeyDownEvent, ParentElement, PathBuilder, Pixels, Point,
    Render, SharedString, Styled, Subscription, Window,
};

use gpui_kit::assets::IconName;
use gpui_kit::component::chart::AreaChart;
use gpui_kit::component::theme::{ActiveTheme, Theme, ThemeMode};
use gpui_kit::component::Icon;

use crate::app;
use crate::i18n::tr;
use crate::sampler;
use crate::sampler::Hist;

/// 面板视图
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum View {
    Home,
    Settings,
    Detail(Resource),
    SpeedTest,
}

/// 资源种类（与采样模块的 ACTIVE 编号一一对应）
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Resource {
    Cpu,
    Memory,
    Network,
    Disk,
}

impl Resource {
    pub fn kind(self) -> u8 {
        match self {
            Self::Cpu => 0,
            Self::Memory => 1,
            Self::Network => 2,
            Self::Disk => 3,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Cpu => "CPU",
            Self::Memory => tr("内存", "Memory"),
            Self::Network => tr("网络", "Network"),
            Self::Disk => tr("磁盘", "Disk"),
        }
    }

    pub fn icon(self) -> IconName {
        match self {
            Self::Cpu => IconName::Cpu,
            Self::Memory => IconName::MemoryStick,
            Self::Network => IconName::Wifi,
            Self::Disk => IconName::HardDrive,
        }
    }

    /// 主页卡片强调色
    pub fn color(self) -> Hsla {
        match self {
            Self::Cpu => rgb(0x0a84ff).into(),
            Self::Memory => rgb(0x30d158).into(),
            Self::Network => rgb(0x64d2ff).into(),
            Self::Disk => rgb(0xbf5af2).into(),
        }
    }
}

/// 面板皮肤：底色（RGB 0..1）+ 透明度（0..1），设置视图可调
#[derive(Clone, Copy, PartialEq)]
pub struct PanelSkin {
    pub base: [f32; 3],
    pub alpha: f32,
}

/// 底色预设：前 4 个深色组（石墨 / 曜石 / 深蓝 / 暖棕，暗色主题显示），
/// 后 4 个亮色组（雾白 / 云灰 / 浅蓝 / 米杏，亮色主题显示）
pub(crate) const SKIN_PRESETS: [[f32; 3]; 8] = [
    [0.063, 0.063, 0.078],
    [0.0, 0.0, 0.0],
    [0.039, 0.055, 0.11],
    [0.102, 0.078, 0.063],
    [0.937, 0.941, 0.957],
    [0.855, 0.863, 0.878],
    [0.835, 0.886, 0.945],
    [0.961, 0.925, 0.863],
];

/// 深色 / 亮色两组预设的分界下标（[0, SKIN_DARK_END) 深色组，其余亮色组）
pub(crate) const SKIN_DARK_END: usize = 4;

static PANEL_SKIN: std::sync::Mutex<PanelSkin> = std::sync::Mutex::new(PanelSkin {
    base: SKIN_PRESETS[0],
    alpha: 0.82,
});

/// 暗 / 亮两组底色各记一个槽（[暗色组, 亮色组]）：切换主题只切槽，不丢失各组上次选择。
/// 两槽分别持久化到 prefs（skinBaseDark / skinBaseLight），旧单槽 skinBase 按极性迁移。
static SKIN_SLOTS: std::sync::Mutex<[[f32; 3]; 2]> =
    std::sync::Mutex::new([SKIN_PRESETS[0], SKIN_PRESETS[SKIN_DARK_END]]);

pub(crate) fn panel_skin() -> PanelSkin {
    *PANEL_SKIN.lock().unwrap()
}

pub(crate) fn set_panel_base(base: [f32; 3]) {
    let light = skin_slot_index(&base) == 1;
    {
        let mut slots = SKIN_SLOTS.lock().unwrap();
        slots[usize::from(light)] = base;
        PANEL_SKIN.lock().unwrap().base = base;
    }
    // 只写当前极性的槽，不覆盖另一极性槽
    crate::prefs::save_skin_base(base);
}

pub(crate) fn set_panel_alpha(alpha: f32) {
    let alpha = alpha.clamp(0.3, 1.0);
    PANEL_SKIN.lock().unwrap().alpha = alpha;
    crate::prefs::save_skin_alpha(alpha);
}

/// 底色亮度（Rec.709 加权）：区分亮 / 深色两组预设的极性
fn skin_is_light(base: &[f32; 3]) -> bool {
    0.2126 * base[0] + 0.7152 * base[1] + 0.0722 * base[2] > 0.5
}

/// 底色所属记忆槽：0 = 暗色组，1 = 亮色组
fn skin_slot_index(base: &[f32; 3]) -> usize {
    usize::from(skin_is_light(base))
}

/// 底色与主题极性对齐：主题亮暗切换后，底色若属于另一组则切到该组上次记住的底色
/// （从未选过时用该组默认预设；只切当前生效槽，不覆盖原极性槽的保存值，
/// 避免亮色主题配深色底色导致边缘文字不可读）
fn reconcile_skin(cx: &App) {
    let want_light = !cx.theme().mode.is_dark();
    let skin = panel_skin();
    if skin_is_light(&skin.base) != want_light {
        let slot = usize::from(want_light);
        let remembered = SKIN_SLOTS.lock().unwrap()[slot];
        PANEL_SKIN.lock().unwrap().base = remembered;
    }
}

/// 主题外观选择：跟随系统 / 亮色 / 暗色
/// （gpui-kit 的 ThemeMode 只有亮暗两态，"跟随系统"由本层三态 + 外观监听实现）
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ThemeChoice {
    System,
    Light,
    Dark,
}

impl ThemeChoice {
    /// 段选控件的展示顺序
    pub const ALL: [ThemeChoice; 3] = [Self::System, Self::Light, Self::Dark];

    pub fn label(self) -> &'static str {
        match self {
            Self::System => tr("跟随系统", "System"),
            Self::Light => tr("亮色", "Light"),
            Self::Dark => tr("暗色", "Dark"),
        }
    }

    pub(crate) fn index(self) -> usize {
        Self::ALL.iter().position(|c| *c == self).unwrap()
    }

    pub(crate) fn from_index(ix: usize) -> Self {
        Self::ALL.get(ix).copied().unwrap_or(Self::System)
    }
}

static THEME_CHOICE: std::sync::Mutex<ThemeChoice> = std::sync::Mutex::new(ThemeChoice::System);

pub(crate) fn theme_choice() -> ThemeChoice {
    *THEME_CHOICE.lock().unwrap()
}

/// 切换主题外观：跟随系统走系统外观同步，亮 / 暗直接切换；随后底色极性自动对齐
pub(crate) fn set_theme_choice(choice: ThemeChoice, window: Option<&mut Window>, cx: &mut App) {
    *THEME_CHOICE.lock().unwrap() = choice;
    crate::prefs::save_theme_choice(choice);
    apply_theme(choice, window, cx);
}

/// 应用主题外观并让底色极性对齐（亮色主题配亮色底色组）
fn apply_theme(choice: ThemeChoice, window: Option<&mut Window>, cx: &mut App) {
    match choice {
        ThemeChoice::System => Theme::sync_system_appearance(window, cx),
        ThemeChoice::Light => Theme::change(ThemeMode::Light, None, cx),
        ThemeChoice::Dark => Theme::change(ThemeMode::Dark, None, cx),
    }
    reconcile_skin(cx);
}

/// 启动装配：恢复持久化的设置并应用主题（未持久化过默认跟随系统）
pub(crate) fn init_theme(cx: &mut App) {
    if let Some(choice) = crate::prefs::load_theme_choice() {
        *THEME_CHOICE.lock().unwrap() = choice;
    }
    let prefs = crate::prefs::load_skin_prefs();
    let active_base = {
        let mut slots = SKIN_SLOTS.lock().unwrap();
        // 未选过的极性槽保留默认预设；已保存的槽各自恢复（互不覆盖）
        if let Some(base) = prefs.light_base {
            slots[1] = base;
        }
        if let Some(base) = prefs.dark_base {
            slots[0] = base;
        }
        slots[0]
    };
    {
        let mut skin = PANEL_SKIN.lock().unwrap();
        // 当前底色先取暗色槽，随后 apply_theme → reconcile_skin 按主题极性切到目标槽
        skin.base = active_base;
        if let Some(alpha) = prefs.alpha {
            skin.alpha = alpha;
        }
    }
    apply_theme(theme_choice(), None, cx);
}

/// 视图对后台资源的需求：明细枚举（进程 / 网卡）按资源种类开启，
/// 温度采样只在会显示温度的详情页（CPU / 磁盘）开启
fn bind_view_resources(view: View) {
    crate::sampler::set_active(match view {
        View::Detail(r) => Some(r.kind()),
        _ => None,
    });
    crate::thermal::set_enabled(matches!(
        view,
        View::Detail(Resource::Cpu) | View::Detail(Resource::Disk)
    ));
}

/// 面板收起 / 关闭：释放只在视图可见时才需要的后台资源
/// （明细枚举与温度采样线程），以及按需查询的端口 / 目录扫描状态，
/// 守住常驻应用的占用约束
pub(crate) fn release_view_resources() {
    crate::sampler::set_active(None);
    crate::thermal::set_enabled(false);
    // 丢弃挂起的监听端口查询结果（代数号失效）与已展示结果
    detail::clear_ports();
    // 取消并清空目录占用扫描（避免面板收起后后台线程 / 结果残留）
    crate::disk_scan::cancel();
    crate::disk_scan::clear();
    detail::clear_scan_target();
}

pub struct PanelView {
    focus: FocusHandle,
    view: View,
    slider_state: Entity<SliderState>,
    /// 系统外观变化监听（Subscription 被 drop 即失效，必须随视图持有）
    _appearance_sub: Subscription,
    /// 窗口激活变化监听：失焦即收起
    _activation_sub: Subscription,
    /// 进程搜索框文本变化监听
    _search_sub: Subscription,
    /// 进程明细交互状态（搜索 / 排序 / 选中 / 结束确认）
    procs: procs::ProcUi,
}

impl PanelView {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>, view: View) -> Self {
        // 聚焦根视图，键盘事件（Esc）才能路由进来
        let focus = cx.focus_handle();
        focus.focus(window, cx);

        // 面板窗口可能在上次外观同步之后才创建：选了"跟随系统"先对齐当前系统外观
        if theme_choice() == ThemeChoice::System {
            Theme::sync_system_appearance(Some(window), cx);
            reconcile_skin(cx);
        }
        // 系统外观变化时实时跟随（仅"跟随系统"模式生效；固定亮 / 暗时忽略）
        let _appearance_sub = window.observe_window_appearance(|window, cx| {
            if theme_choice() == ThemeChoice::System {
                Theme::sync_system_appearance(Some(window), cx);
                reconcile_skin(cx);
            }
        });

        let _activation_sub =
            cx.observe_window_activation(window, |_, window, _| app::dismiss_on_deactivate(window));
        // 每 2s 通知重绘；测速进行中加快到 0.5s（倒计时 / 进度即时刷新）。
        // 设置视图没有实时数据，不参与周期重绘（完全靠交互事件触发）；
        // 窗口关闭（update 失败）时退出循环
        cx.spawn(async move |this, cx| loop {
            let fast = this
                .update(cx, |v, _| {
                    v.view == View::SpeedTest && crate::nettest::is_running()
                })
                .unwrap_or(false);
            let secs = if fast { 0.5 } else { sampler::TICK_SECS };
            cx.background_executor()
                .timer(Duration::from_secs_f64(secs))
                .await;
            let alive = this.update(cx, |v, cx| {
                if v.view != View::Settings {
                    cx.notify();
                }
            });
            if alive.is_err() {
                break;
            }
        })
        .detach();
        // 透明度滑动条状态（设置视图使用；初始值取当前皮肤，拖动即时生效并持久化）
        let slider_state = cx.new(|_| {
            SliderState::new()
                .min(30.0)
                .max(100.0)
                .step(5.0)
                .default_value(panel_skin().alpha * 100.0)
        });
        cx.subscribe(&slider_state, move |_, _, event, cx| {
            if let SliderEvent::Change(SliderValue::Single(x))
            | SliderEvent::Release(SliderValue::Single(x)) = event
            {
                set_panel_alpha(x / 100.0);
                cx.notify();
            }
        })
        .detach();
        // 进程搜索框：输入变化即刷新列表（只过滤已采样明细，不触发额外枚举）
        let search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr("搜索进程名 / PID", "Search name / PID"))
        });
        let _search_sub = cx.subscribe(&search, |_, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        });
        // 初始视图的资源绑定（new 不经过 apply_view）
        bind_view_resources(view);
        Self {
            focus,
            // 由 app::toggle_panel 决定：后台测速进行中时直接回到测速视图
            view,
            slider_state,
            _appearance_sub,
            _activation_sub,
            _search_sub,
            procs: procs::ProcUi::new(search),
        }
    }

    /// 切换视图：同步采样的明细资源与窗口高度。
    /// 测速不随视图切换中止——后台跑完即可，只有界面上的「停止」才中止（见 `nettest`）。
    pub(crate) fn apply_view(&mut self, view: View) {
        let prev = self.view;
        if prev != view {
            // 切换视图 / 资源：清空选中与结束流程（搜索文本与排序偏好保留）
            self.procs.reset_interaction();
            // 离开网络详情 / 切到其它视图：清空监听端口结果并让挂起查询失效
            if view != View::Detail(Resource::Network) {
                detail::clear_ports();
            }
            // 离开磁盘详情：取消并清空目录占用扫描，避免后台线程 / 结果残留
            if prev == View::Detail(Resource::Disk) && view != View::Detail(Resource::Disk) {
                crate::disk_scan::cancel();
                crate::disk_scan::clear();
                detail::clear_scan_target();
            }
        }
        self.view = view;
        bind_view_resources(view);
    }

    fn view_h(&self) -> f32 {
        app::view_h(&self.view)
    }
}

impl Render for PanelView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let skin = panel_skin();
        // 透明度同步到窗口毛玻璃层（模糊层 alphaValue，见 app::sync_glass_alpha）
        crate::app::sync_glass_alpha(window, skin.alpha);
        let packed = ((skin.base[0] * 255.0) as u32) << 16
            | ((skin.base[1] * 255.0) as u32) << 8
            | ((skin.base[2] * 255.0) as u32);
        let mut panel_bg: Hsla = rgb(packed).into();
        panel_bg.a = skin.alpha;

        // 搜索框占位符随资源（Windows 网络详情为网卡列表）与当前语言同步
        if let View::Detail(r) = self.view {
            let placeholder = procs::search_placeholder(r);
            self.procs.sync_placeholder(placeholder, window, cx);
        }

        let root = div()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    // 结束进程流程进行中时 Esc 先取消流程，不直接退回主页
                    if this.procs.cancel_kill() {
                        cx.notify();
                    } else if this.view == View::Home {
                        // 主页 Esc = 关闭面板（统一关闭入口，清理句柄 / 视图 / 后台资源）
                        app::close_panel(cx);
                    } else {
                        // 子视图先返回主页
                        this.apply_view(View::Home);
                        app::set_panel_frame(window, app::VIEW_HOME_H);
                        cx.notify();
                    }
                }
            }))
            .flex()
            .flex_col()
            .w(px(app::PANEL_W))
            .h(px(self.view_h()))
            .bg(panel_bg)
            .rounded(px(14.))
            .overflow_hidden()
            .text_color(theme.foreground)
            .text_size(px(13.));

        let content = match self.view {
            View::Home => home::render(cx, &theme, &sampler::snapshot()),
            View::Settings => settings::render(cx, &theme, &self.slider_state),
            View::Detail(r) => detail::render(cx, &theme, r, &sampler::snapshot(), &mut self.procs),
            View::SpeedTest => speedtest::render(cx, &theme),
        };
        // 内容区纵向滚动（gpui-kit ScrollableElement：滚动条 / 惯性滚动 / 主题外观走库实现）：
        // view_h 仍是窗口基础高度，小屏或英文长文案放不下的部分可滚动访问，不再裁切丢失。
        let body = div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .child(content)
            .overflow_y_scrollbar()
            .id("panel-scroll");
        root.child(body)
    }
}

// ---------- 共享部件 ----------

/// 卡片外壳：圆角 + 描边 + 主题底色 × 面板透明度（home / detail / speedtest 共用）。
///
/// 不使用 gpui-kit `GroupBox`：其内置底色直接取 `theme.group_box`，不乘面板透明度，
/// 会在半透明面板上露出一块不透明卡片；这里保留共享外壳统一各视图。
pub(crate) fn card_shell(theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .bg(card_bg(theme))
        .border_1()
        .border_color(theme.border)
        .rounded(px(12.))
}

/// 图标按钮（gpui-kit Button：ghost + compact + icon）：统一点击热区、悬停与焦点反馈、
/// tooltip 与无障碍名称
pub(crate) fn icon_button(
    id: &'static str,
    icon: IconName,
    tip: &'static str,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
) -> Button {
    Button::new(id)
        .ghost()
        .compact()
        .icon(icon)
        .tooltip(tip)
        .accessibility_label(tip)
        .on_click(on_click)
}

/// 返回按钮（子视图头部统一入口）
pub(crate) fn back_button(
    tip: &'static str,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
) -> Button {
    icon_button("back-btn", IconName::ChevronLeft, tip, on_click)
}

/// 图例行：色点 + 标签 + 右对齐数值（两端文本可截断，避免英文长文案撑破卡片）
pub(crate) fn legend_row(
    theme: &Theme,
    color: Hsla,
    label: &'static str,
    value: String,
) -> impl IntoElement {
    div()
        .flex()
        .justify_between()
        .items_center()
        .gap_2()
        .w_full()
        .child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .items_center()
                .child(
                    div()
                        .flex_shrink_0()
                        .w(px(7.))
                        .h(px(7.))
                        .rounded(px(3.5))
                        .bg(color),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .child(label),
                ),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_right()
                .text_color(theme.foreground)
                .child(SharedString::from(value)),
        )
}

/// 网络行：彩色图标 + 标签 + 右对齐数值（两端文本可截断）
pub(crate) fn net_row(
    theme: &Theme,
    icon: IconName,
    color: Hsla,
    label: &'static str,
    value: String,
) -> impl IntoElement {
    div()
        .flex()
        .justify_between()
        .items_center()
        .gap_2()
        .w_full()
        .child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .items_center()
                .child(
                    Icon::new(icon)
                        .size(px(13.))
                        .flex_shrink_0()
                        .text_color(color),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .child(label),
                ),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_right()
                .text_color(theme.foreground)
                .child(SharedString::from(value)),
        )
}

/// 「N 秒前 / N 分钟前」统一时间语义（趋势图悬停提示与峰值标注共用同一模板）
pub(crate) fn ago_secs_text(secs: u64) -> String {
    if secs < 60 {
        format!("{secs} {}", tr("秒前", "s ago"))
    } else {
        format!("{} {}", secs / 60, tr("分钟前", "min ago"))
    }
}

/// 字节量格式化（累计流量 / 目录占用）：按 1024 进制自适应 B / KB / MB / GB / TB，
/// 数值沿用统一缩写规则（≥100 取整、否则一位小数）
pub(crate) fn fmt_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let b = bytes as f64;
    let (value, symbol) = if b >= TB {
        (b / TB, "TB")
    } else if b >= GB {
        (b / GB, "GB")
    } else if b >= MB {
        (b / MB, "MB")
    } else if b >= KB {
        (b / KB, "KB")
    } else {
        (b, "B")
    };
    format!("{} {symbol}", crate::fmt::fmt_quantity(value))
}

/// 温度历史采样间隔（秒）：与 thermal 后台采样节拍一致
const TEMP_STEP_SECS: f64 = 3.0;

/// 温度历史 → 趋势图数据点（x = 几秒前，按 3 秒一点倒推）
pub(crate) fn temp_points(history: &[f32]) -> Vec<(usize, f32)> {
    let len = history.len();
    history
        .iter()
        .enumerate()
        .map(|(i, v)| (((len - 1 - i) as f64 * TEMP_STEP_SECS) as usize, *v))
        .collect()
}

/// 温度趋势图：浅色填充 + 橙色描边，量程由调用方按窗口内温度自适应（单位 °C）
pub(crate) fn temp_chart(
    points: Vec<(usize, f32)>,
    lo: f32,
    hi: f32,
    height: f32,
) -> impl IntoElement {
    // 品牌数据色：温度橙（与收发速率的橙色同族）
    let color: Hsla = rgb(0xff9f0a).into();
    div().h(px(height)).child(
        AreaChart::<(usize, f32), String, f32>::new(points)
            .x(|p| p.0.to_string())
            .y(|p| p.1)
            .fill(lighten(color, 0.6))
            .stroke(color)
            .name(tr("温度", "Temperature"))
            .tooltip_title(|p| SharedString::from(ago_secs_text(p.0 as u64)))
            .tooltip_value(|_, _, v| SharedString::from(format!("{v:.1}°C")))
            .y_domain(lo, hi)
            .x_axis(false)
            .grid(false)
            .linear(),
    )
}

/// 趋势图：浅色填充 + 原色描边（与 CPU 堆叠色带同风格），统一悬停格式（几秒前 / 一位小数）
pub(crate) fn trend_chart(
    data: Vec<(usize, f32)>,
    color: gpui_kit::Hsla,
    label: &'static str,
    height: f32,
) -> impl IntoElement {
    div().h(px(height)).child(
        AreaChart::<(usize, f32), String, f32>::new(data)
            .x(|p| p.0.to_string())
            .y(|p| p.1)
            .fill(lighten(color, 0.6))
            .stroke(color)
            .name(label)
            .tooltip_title(|p| SharedString::from(ago_secs_text(p.0 as u64)))
            .tooltip_value(|_, _, v| SharedString::from(format!("{:.1}%", v)))
            .y_domain(0.0, 100.0)
            .x_axis(false)
            .grid(false)
            .linear(),
    )
}

/// 大数字（主题前景色，亮 / 暗主题下都保持可读）
pub(crate) fn big_value(theme: &Theme, value: String) -> impl IntoElement {
    div()
        .text_size(px(26.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.foreground)
        .child(SharedString::from(value))
}

/// 内存趋势数据点（只构造当前资源需要的序列，不再每次构造整组三条）
pub(crate) fn mem_points(hist: &Hist) -> Vec<(usize, f32)> {
    series_points(&hist.mem)
}

/// 磁盘读 / 写速率序列（蝶形图不需要时间轴 x，直接取数值避免二次拷贝）
pub(crate) fn disk_values(hist: &Hist) -> (Vec<f32>, Vec<f32>) {
    (values_only(&hist.disk_read), values_only(&hist.disk_write))
}

/// 历史队列 → 等距数据点（x = 几秒前）
fn series_points(q: &std::collections::VecDeque<f32>) -> Vec<(usize, f32)> {
    let ago = |i: usize, len: usize| ((len - 1 - i) as f64 * sampler::TICK_SECS) as usize;
    q.iter()
        .enumerate()
        .map(|(i, v)| (ago(i, q.len()), *v))
        .collect()
}

fn values_only(q: &std::collections::VecDeque<f32>) -> Vec<f32> {
    q.iter().copied().collect()
}

/// CPU 堆叠趋势图数据点：几秒前 + 用户态/系统态占比
#[derive(Clone, Copy)]
pub(crate) struct CpuPoint {
    pub ago: usize,
    pub user: f32,
    pub sys: f32,
}

/// 由历史直接构造 CPU 数据点（只取 cpu_user / cpu_sys，一次构造到位不再二次拷贝）
pub(crate) fn cpu_points(hist: &Hist) -> Vec<CpuPoint> {
    let len = hist.cpu_user.len().min(hist.cpu_sys.len());
    let ago = |i: usize| ((len - 1 - i) as f64 * sampler::TICK_SECS) as usize;
    hist.cpu_user
        .iter()
        .zip(hist.cpu_sys.iter())
        .enumerate()
        .map(|(i, (user, sys))| CpuPoint {
            ago: ago(i),
            user: *user,
            sys: *sys,
        })
        .collect()
}

/// 数据色向白色靠拢（保持不透明）：面积填充用浅色、描边保持原色。
/// 注意不能用半透明——堆叠依赖后画的色带完全盖住下层，半透明会在重叠区混色。
fn lighten(c: Hsla, amount: f32) -> Hsla {
    Hsla {
        l: c.l + (1.0 - c.l) * amount,
        ..c
    }
}

/// CPU 趋势图：系统活动监视器式堆叠色带——系统态（红）在底部、用户态（蓝）叠于其上，
/// 两条带永远不重叠。AreaChart 多序列按添加顺序绘制（各自从 0 叠画）：
/// 先画「用户+系统」总占用带（蓝），再画「系统」带（红）覆盖其底部 0..sys 区间，
/// 即得到红底蓝顶的堆叠；色带为浅色填充、描边保持原色；悬停按序列分两行显示。
pub(crate) fn cpu_trend_chart(points: Vec<CpuPoint>, height: f32) -> impl IntoElement {
    // 品牌数据色：用户态蓝 / 系统态红（描边原色，填充向白变浅 60%）
    let user_color: Hsla = rgb(0x0a84ff).into();
    let sys_color: Hsla = rgb(0xff453a).into();
    let user_fill = lighten(user_color, 0.6);
    let sys_fill = lighten(sys_color, 0.6);
    div().h(px(height)).child(
        AreaChart::<CpuPoint, String, f32>::new(points)
            .x(|p| p.ago.to_string())
            // 第一层：总占用（用户 + 系统），浅蓝填充
            .y(|p| p.user + p.sys)
            .fill(user_fill)
            .stroke(user_color)
            .name(tr("用户", "User"))
            .linear()
            // 第二层：系统占用，浅红填充覆盖底部，露出上方蓝色用户带
            .y(|p| p.sys)
            .fill(sys_fill)
            .stroke(sys_color)
            .name(tr("系统", "System"))
            .linear()
            .tooltip_title(|p| SharedString::from(ago_secs_text(p.ago as u64)))
            .tooltip_value(|p, ix, _| {
                SharedString::from(if ix == 0 {
                    format!("{} {:.1}%", tr("用户", "User"), p.user)
                } else {
                    format!("{} {:.1}%", tr("系统", "System"), p.sys)
                })
            })
            .y_domain(0.0, 100.0)
            .x_axis(false)
            .grid(false),
    )
}

/// 磁盘 IO 蝶形图（参考系统活动监视器）：读取带自中线向上、写入带自中线向下，
/// 纵向按窗口内峰值速率自动缩放（速率无固定上限，与活动监视器口径一致）。
/// 图表组件的面积图基线固定在图底、div 无垂直翻转，画不出中线镜像——用 canvas 手绘，
/// 浅填充 + 深描边，与 CPU 堆叠色带同风格。
pub(crate) fn disk_io_chart(read: Vec<f32>, write: Vec<f32>, height: f32) -> impl IntoElement {
    let reads = read;
    let writes = write;
    let read_color: Hsla = rgb(0xbf5af2).into();
    let write_color: Hsla = rgb(0xff375f).into();
    let read_fill = lighten(read_color, 0.6);
    let write_fill = lighten(write_color, 0.6);
    div().h(px(height)).child(
        // canvas 默认布局尺寸为 0，必须显式撑满容器
        canvas(
            |_, _, _| (),
            move |bounds, (), window, _| {
                let n = reads.len().min(writes.len());
                if n < 2 {
                    return;
                }
                let w = bounds.size.width.as_f32();
                let h = bounds.size.height.as_f32();
                let left = bounds.origin.x.as_f32();
                let mid = bounds.origin.y.as_f32() + h / 2.0;
                let half = h / 2.0;
                let peak = reads
                    .iter()
                    .chain(writes.iter())
                    .copied()
                    .fold(0.0f32, f32::max)
                    .max(1.0);
                let x_at = |i: usize| left + w * i as f32 / (n - 1) as f32;
                let draw_band =
                    |values: &[f32], up: bool, fill: Hsla, stroke: Hsla, window: &mut Window| {
                        let pts: Vec<Point<Pixels>> = values[..n]
                            .iter()
                            .enumerate()
                            .map(|(i, v)| {
                                let y = if up {
                                    mid - v / peak * half
                                } else {
                                    mid + v / peak * half
                                };
                                point(px(x_at(i)), px(y))
                            })
                            .collect();
                        // 填充：中线两端与曲线围合
                        let mut fill_builder = PathBuilder::fill();
                        fill_builder.move_to(point(px(x_at(0)), px(mid)));
                        for p in &pts {
                            fill_builder.line_to(*p);
                        }
                        fill_builder.line_to(point(px(x_at(n - 1)), px(mid)));
                        if let Ok(path) = fill_builder.build() {
                            window.paint_path(path, fill);
                        }
                        // 描边：曲线本身
                        let mut stroke_builder = PathBuilder::stroke(px(1.5));
                        for (i, p) in pts.iter().enumerate() {
                            if i == 0 {
                                stroke_builder.move_to(*p);
                            } else {
                                stroke_builder.line_to(*p);
                            }
                        }
                        if let Ok(path) = stroke_builder.build() {
                            window.paint_path(path, stroke);
                        }
                    };
                draw_band(&reads, true, read_fill, read_color, window);
                draw_band(&writes, false, write_fill, write_color, window);
            },
        )
        .w_full()
        .h_full(),
    )
}

/// 令牌色按面板透明度调整（卡片与根底色保持同一透明度联动）
pub(crate) fn panel_color(c: Hsla) -> Hsla {
    let mut c = c;
    c.a *= panel_skin().alpha;
    c
}

/// 卡片底色：主题 group_box 令牌 × 面板透明度
pub(crate) fn card_bg(theme: &Theme) -> Hsla {
    panel_color(theme.group_box)
}
