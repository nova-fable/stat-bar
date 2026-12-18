//! 进程明细交互：搜索、排序、关注（置顶）与结束进程的二次确认。
//! 数据来自 sampler 的明细行（只在详情页打开时枚举），这里只做过滤 / 排序 / 交互，不额外采样。

use std::cmp::Ordering;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::empty::{Empty, EmptyHeader, EmptyTitle};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::theme::Theme;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::Icon;
use gpui_kit::{
    div, px, uniform_list, Context, Div, Entity, Hsla, InteractiveElement, IntoElement, ParentElement,
    Role, SharedString, Stateful, StatefulInteractiveElement, Styled, Window,
};

use super::{detail, PanelView, Resource};
use crate::fmt::fmt_uptime;
use crate::i18n::tr;
use crate::icons;
use crate::prefs;
use crate::process_ctl::{self, Deny, Failure};
use crate::sampler::{self, DetailRow};

/// 进程明细列表可视高度（显式像素，确定性布局；各资源不同）
pub const LIST_H_CPU: f32 = 200.0;
pub const LIST_H_MEM: f32 = 180.0;
pub const LIST_H_NET: f32 = 280.0;
pub const LIST_H_DISK: f32 = 200.0;

/// 结束进程前等待温和退出的时长（秒），之后询问是否强制结束
const SETTLE_SECS: u64 = 3;
/// 操作条槽位高度（常驻占位：选中与否不改变布局高度，窗口高度因此固定）
pub const ACTION_H: f32 = 72.0;
/// 操作条标题里展示的进程名最大字符数（超出截断，完整名在选中行 tooltip 中可见）
const TITLE_NAME_MAX: usize = 24;

/// 排序键：主指标（CPU / 内存 / IO 速率）、进程名、PID、运行时长
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Metric,
    Name,
    Pid,
    Uptime,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SortState {
    pub key: SortKey,
    pub desc: bool,
}

impl Default for SortState {
    fn default() -> Self {
        Self {
            key: SortKey::Metric,
            desc: true,
        }
    }
}

/// 结束进程的确认流程阶段
#[derive(Clone, PartialEq, Eq)]
pub enum KillStage {
    /// 未发起
    Idle,
    /// 等待用户二次确认
    Confirm,
    /// 已发送温和结束信号（SIGTERM / WM_CLOSE），等待 `SETTLE_SECS` 秒
    Waiting(u32),
    /// 等待后仍在运行，询问是否强制结束（SIGKILL / TerminateProcess）
    Stuck(u32),
    /// 操作失败的提示，点确认后回到 Idle
    Message(String),
}

/// 当前选中的进程：点击行选中，结束流程只作用于它（不做批量结束）
#[derive(Clone, PartialEq, Eq)]
pub struct Selected {
    pub pid: u32,
    pub name: String,
}

/// 进程明细的交互状态（PanelView 持有）
pub struct ProcUi {
    pub search: Entity<InputState>,
    pub sort: SortState,
    pub selected: Option<Selected>,
    pub kill: KillStage,
    /// 搜索框当前占位符记录（用于按视图 / 语言变化时同步 InputState 占位符）
    placeholder: String,
}

impl ProcUi {
    pub fn new(search: Entity<InputState>) -> Self {
        Self {
            search,
            sort: SortState::default(),
            selected: None,
            kill: KillStage::Idle,
            placeholder: tr("搜索进程名 / PID", "Search name / PID").to_string(),
        }
    }

    /// 按当前资源视图同步搜索框占位符（仅在文本变化时才更新输入框状态）
    pub(super) fn sync_placeholder(
        &mut self,
        placeholder: &'static str,
        window: &mut Window,
        cx: &mut Context<PanelView>,
    ) {
        if self.placeholder == placeholder {
            return;
        }
        self.placeholder = placeholder.to_string();
        self.search
            .update(cx, |state, cx| state.set_placeholder(placeholder, window, cx));
    }

    /// 切换视图 / 资源时清空选中与结束流程（搜索文本与排序保留）
    pub(super) fn reset_interaction(&mut self) {
        self.selected = None;
        self.kill = KillStage::Idle;
    }

    /// 取消进行中的结束流程（Esc 优先取消流程而非退出视图）；没有流程时返回 false
    pub(super) fn cancel_kill(&mut self) -> bool {
        if self.kill == KillStage::Idle {
            false
        } else {
            self.kill = KillStage::Idle;
            true
        }
    }

    /// 选中项失效（被过滤隐藏 / 进程已退出）时清空选中并复位结束流程
    fn clear_selection(&mut self) {
        self.selected = None;
        self.kill = KillStage::Idle;
    }
}

/// 当前资源是否为「网卡级」明细列表（Windows 网络详情：无每进程速率的轻量来源，
/// 明细改为网卡级速率；其余平台 / 资源均为进程列表）。
/// 平台判断统一收在这一个 `cfg!` 表达式里，UI 其余位置不写平台 cfg。
pub(super) fn is_adapter_list(resource: Resource) -> bool {
    cfg!(target_os = "windows") && resource == Resource::Network
}

/// 搜索框占位符：网卡级列表搜索网卡名，进程列表搜索进程名 / PID
pub(super) fn search_placeholder(resource: Resource) -> &'static str {
    if is_adapter_list(resource) {
        tr("搜索网卡名", "Search adapters")
    } else {
        tr("搜索进程名 / PID", "Search name / PID")
    }
}

/// 已预计算过滤 / 排序键的行索引
struct KeyedRow {
    index: usize,
    pinned: bool,
    /// 预计算小写完整名（仅过滤 / 按名称排序 / 关注匹配需要时计算一次）
    lc: String,
}

/// 可见行（借用源表，不克隆整行）
pub struct VisibleRow<'a> {
    pub row: &'a DetailRow,
    pub pinned: bool,
    pub index: usize,
}

fn is_pinned_lc(lc: &str, pinned: &[String]) -> bool {
    pinned.iter().any(|k| lc.contains(k.as_str()))
}

fn cmp_key(sort: SortState, rows: &[DetailRow], a: &KeyedRow, b: &KeyedRow) -> Ordering {
    let (ra, rb) = (&rows[a.index], &rows[b.index]);
    let ord = match sort.key {
        SortKey::Metric => ra.metric.partial_cmp(&rb.metric).unwrap_or(Ordering::Equal),
        SortKey::Name => a.lc.cmp(&b.lc),
        SortKey::Pid => ra.pid.unwrap_or(0).cmp(&rb.pid.unwrap_or(0)),
        SortKey::Uptime => ra.uptime.unwrap_or(0).cmp(&rb.uptime.unwrap_or(0)),
    };
    if sort.desc {
        ord.reverse()
    } else {
        ord
    }
}

/// 过滤 + 排序（纯函数，便于单测）：关注命中的行固定在前，其余按排序键；
/// 搜索匹配进程名（不区分大小写）或 PID 的子串。
/// 返回借用行引用 + 预计算的 pinned 布尔，不克隆整行数据。
pub fn visible_rows<'a>(
    rows: &'a [DetailRow],
    sort: SortState,
    pinned: &[String],
    query: &str,
) -> Vec<VisibleRow<'a>> {
    let q = query.trim().to_lowercase();
    // 预计算小写名 / pinned 布尔：过滤与排序都不再逐行反复 to_lowercase
    let need_lc = !q.is_empty() || sort.key == SortKey::Name || !pinned.is_empty();
    let mut list: Vec<KeyedRow> = rows
        .iter()
        .enumerate()
        .filter_map(|(index, r)| {
            let lc = if need_lc {
                r.full_name.to_lowercase()
            } else {
                String::new()
            };
            if !q.is_empty()
                && !lc.contains(&q)
                && !r.pid.is_some_and(|p| p.to_string().contains(&q))
            {
                return None;
            }
            let hit = !pinned.is_empty() && is_pinned_lc(&lc, pinned);
            Some(KeyedRow {
                index,
                pinned: hit,
                lc,
            })
        })
        .collect();
    list.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| cmp_key(sort, rows, a, b))
    });
    list.into_iter()
        .map(|k| VisibleRow {
            row: &rows[k.index],
            pinned: k.pinned,
            index: k.index,
        })
        .collect()
}

/// 结束操作失败的提示文案（无权限 / 其他错误；进程已不存在视为成功，不提示）
fn failure_stage(f: Failure) -> KillStage {
    match f {
        Failure::NoPermission => {
            KillStage::Message(tr("无权限结束该进程", "No permission to end this process").into())
        }
        Failure::Gone => KillStage::Idle,
        Failure::Other => KillStage::Message(tr("结束失败", "Failed to end the process").into()),
    }
}

impl PanelView {
    /// 表头点击：同一列切换方向，换列时用该列的默认方向（指标 / 运行时长降序，名称 / PID 升序）
    pub(super) fn set_sort(&mut self, key: SortKey, cx: &mut Context<Self>) {
        self.procs.sort = if self.procs.sort.key == key {
            SortState {
                desc: !self.procs.sort.desc,
                ..self.procs.sort
            }
        } else {
            SortState {
                key,
                desc: matches!(key, SortKey::Metric | SortKey::Uptime),
            }
        };
        cx.notify();
    }

    /// 行点击：选中（再点同一行取消）；切换选中会重置结束流程
    pub(super) fn select_row(&mut self, pid: u32, name: String, cx: &mut Context<Self>) {
        let same = self.procs.selected.as_ref().is_some_and(|s| s.pid == pid);
        self.procs.selected = (!same).then_some(Selected { pid, name });
        self.procs.kill = KillStage::Idle;
        cx.notify();
    }

    /// 关注 / 取消关注：以完整进程名为关键词（大小写不敏感）
    fn toggle_pin(&mut self, name: &str, cx: &mut Context<Self>) {
        let key = name.to_lowercase();
        let mut list = prefs::pinned();
        match list.iter().position(|k| *k == key) {
            Some(ix) => {
                list.remove(ix);
            }
            None => list.push(key),
        }
        prefs::set_pinned(list);
        cx.notify();
    }

    fn kill_set(&mut self, stage: KillStage, cx: &mut Context<Self>) {
        self.procs.kill = stage;
        cx.notify();
    }

    /// 发送温和结束信号，并在 SETTLE_SECS 秒后检查是否仍在运行
    fn kill_send(&mut self, pid: u32, cx: &mut Context<Self>) {
        self.procs.kill = match process_ctl::request_exit(pid) {
            Ok(()) => {
                cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_secs(SETTLE_SECS))
                        .await;
                    let _ = this.update(cx, |v, cx| v.kill_settle(pid, cx));
                })
                .detach();
                KillStage::Waiting(pid)
            }
            Err(f) => failure_stage(f),
        };
        cx.notify();
    }

    fn kill_settle(&mut self, pid: u32, cx: &mut Context<Self>) {
        // 只处理仍对应本次发送的那个等待（用户已改选或已取消则忽略）
        if self.procs.kill != KillStage::Waiting(pid) {
            return;
        }
        self.procs.kill = if process_ctl::is_alive(pid) {
            KillStage::Stuck(pid)
        } else {
            self.procs.selected = None;
            KillStage::Idle
        };
        cx.notify();
    }

    /// 强制结束（用户在等待后明确确认）
    fn kill_force(&mut self, pid: u32, cx: &mut Context<Self>) {
        self.procs.kill = match process_ctl::force_exit(pid) {
            Ok(()) => {
                self.procs.selected = None;
                KillStage::Idle
            }
            Err(f) => failure_stage(f),
        };
        cx.notify();
    }
}

/// 明细列表卡：标题 + 搜索框 + 表头排序 + 虚拟化列表 + 选中行的操作条
pub(super) fn list_card(
    cx: &mut Context<PanelView>,
    theme: &Theme,
    title: &'static str,
    resource: Resource,
    rows: &Arc<[DetailRow]>,
    ui: &mut ProcUi,
) -> Div {
    let list_h = match resource {
        Resource::Cpu => LIST_H_CPU,
        Resource::Memory => LIST_H_MEM,
        Resource::Network => LIST_H_NET,
        Resource::Disk => LIST_H_DISK,
    };
    let metric_label = match resource {
        Resource::Cpu => tr("CPU", "CPU"),
        Resource::Memory => tr("内存", "Memory"),
        Resource::Disk => tr("IO", "I/O"),
        Resource::Network => tr("流量", "Traffic"),
    };
    // Windows 网络明细是网卡级列表：隐藏 PID 排序，占位符改为网卡名
    let is_adapter_list = is_adapter_list(resource);
    // 搜索文本在渲染时直接读取输入框（输入事件订阅只负责触发重绘）
    let query = ui.search.read(cx).value().to_string();
    // 运行时长平台读不到时（如网卡行）不提供该排序；残留的该排序键回落到默认排序
    let has_uptime = rows.iter().any(|r| r.uptime.is_some());
    let sort = if (ui.sort.key == SortKey::Uptime && !has_uptime)
        || (ui.sort.key == SortKey::Pid && is_adapter_list)
    {
        SortState::default()
    } else {
        ui.sort
    };
    // 关注名单每次渲染只读一次，供过滤 / 行星标 / 操作条复用
    let pinned_list = prefs::pinned();
    let visible = visible_rows(rows.as_ref(), sort, &pinned_list, &query);

    // 选中项只在当前可见行中有效：被搜索 / 过滤隐藏后清空选中并复位结束流程
    let selected_visible = ui
        .selected
        .as_ref()
        .is_some_and(|s| visible.iter().any(|v| v.row.pid == Some(s.pid)));
    if ui.selected.is_some() && !selected_visible {
        ui.clear_selection();
    }
    let selected_pid = ui.selected.as_ref().map(|s| s.pid);

    let mut card = detail::card_shell(theme)
        .child(detail::caption(theme, title))
        .child(
            Input::new(&ui.search)
                .cleanable(true)
                .aria_label(search_placeholder(resource)),
        )
        .child(
            div()
                .flex()
                .justify_between()
                .items_center()
                .child(sort_button(
                    cx,
                    ui,
                    SortKey::Name,
                    tr("名称", "Name"),
                    tr("按名称排序", "Sort by name"),
                    "sort-name",
                ))
                .children((!is_adapter_list).then(|| {
                    sort_button(
                        cx,
                        ui,
                        SortKey::Pid,
                        "PID",
                        tr("按 PID 排序", "Sort by PID"),
                        "sort-pid",
                    )
                }))
                .child(sort_button(
                    cx,
                    ui,
                    SortKey::Metric,
                    metric_label,
                    tr("按指标排序", "Sort by metric"),
                    "sort-metric",
                ))
                .children(has_uptime.then(|| {
                    sort_button(
                        cx,
                        ui,
                        SortKey::Uptime,
                        tr("启动时长", "Uptime"),
                        tr("按运行时长排序", "Sort by uptime"),
                        "sort-uptime",
                    )
                })),
        );

    let loaded = sampler::detail_loaded(resource.kind());
    if rows.is_empty() {
        // 三态空态：未加载显示加载动画；已加载但确实为空显示静态空态（不再常驻动画）
        if loaded {
            card = card.child(empty_state(resource, is_adapter_list));
        } else {
            card = card.child(loading_state(theme));
        }
    } else if visible.is_empty() {
        let no_match = if is_adapter_list {
            tr("没有匹配的网卡", "No matching adapters")
        } else {
            tr("没有匹配的进程", "No matching processes")
        };
        card = card.child(
            div()
                .py_2()
                .flex()
                .justify_center()
                .child(detail::caption(theme, no_match)),
        );
    } else {
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let sel_bg = theme.muted;
        let hover_bg = super::panel_color(theme.list_hover);
        // 状态语义色取主题令牌（亮 / 暗主题都可读），不手写硬编码色值
        let star_color = theme.warning;
        // pid 为空的行（Windows 网卡明细）用资源语义图标，不用通用应用窗口图标
        let row_icon = match resource {
            Resource::Network => IconName::Wifi,
            Resource::Disk => IconName::HardDrive,
            Resource::Memory => IconName::MemoryStick,
            Resource::Cpu => IconName::AppWindow,
        };
        let uptime_mode = sort.key == SortKey::Uptime;
        let view = cx.entity();
        let rows_owned = Arc::clone(rows);
        let entries: Vec<(usize, bool)> = visible.iter().map(|v| (v.index, v.pinned)).collect();
        let count = entries.len();
        card = card.child(
            uniform_list("detail-rows", count, move |range, _window, _cx| {
                let start = range.start;
                entries[range]
                    .iter()
                    .enumerate()
                    .map(|(i, &(row_ix, pinned))| {
                        let row = &rows_owned[row_ix];
                        let selected = row.pid.is_some() && row.pid == selected_pid;
                        proc_row(
                            fg,
                            muted,
                            sel_bg,
                            hover_bg,
                            star_color,
                            &view,
                            row,
                            start + i,
                            selected,
                            pinned,
                            uptime_mode,
                            row_icon,
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .h(px(list_h)),
        );
    }

    card.child(action_bar(
        cx,
        theme,
        ui,
        rows.as_ref(),
        &pinned_list,
    ))
}

/// 未加载态：gpui-kit Progress loading + 文案（加载完成后不再渲染，动画随之停止）
fn loading_state(theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .items_center()
        .gap_1()
        .py_2()
        .child(
            Progress::new("detail-loading")
                .loading(true)
                .w(px(80.))
                .accessibility_label(tr("正在统计", "Collecting")),
        )
        .child(detail::caption(theme, tr("正在统计…", "Collecting…")))
}

/// 已加载但无数据：gpui-kit Empty 静态空态（不驱动重绘）
fn empty_state(resource: Resource, is_adapter_list: bool) -> Div {
    let text = if is_adapter_list {
        tr("未检测到网卡", "No network adapters found")
    } else {
        match resource {
            Resource::Network => tr("暂无网络数据", "No network data"),
            Resource::Disk => tr("暂无磁盘 IO 数据", "No disk I/O data"),
            _ => tr("暂无进程数据", "No process data"),
        }
    };
    div().py_3().child(
        Empty::new().p_3().header(
            EmptyHeader::new().title(EmptyTitle::new().child(SharedString::from(text))),
        ),
    )
}

/// 表头排序按钮：当前排序列显示方向箭头
fn sort_button(
    cx: &mut Context<PanelView>,
    ui: &ProcUi,
    key: SortKey,
    label: &'static str,
    tip: &'static str,
    id: &'static str,
) -> Button {
    let active = ui.sort.key == key;
    let arrow = match (active, ui.sort.desc) {
        (false, _) => "",
        (true, true) => " ↓",
        (true, false) => " ↑",
    };
    Button::new(id)
        .ghost()
        .compact()
        .label(SharedString::from(format!("{label}{arrow}")))
        .tooltip(tip)
        .on_click(cx.listener(move |this, _, _, cx| this.set_sort(key, cx)))
}

/// 单行：图标 + （关注星标）+ 名称 + 右对齐数值。uniform_list 要求行高一致；
/// 有 PID 的行可点击选中（带 hover 背景 / tooltip / 无障碍名称），pid 为空的行只读展示
#[allow(clippy::too_many_arguments)]
fn proc_row(
    fg: Hsla,
    muted: Hsla,
    sel_bg: Hsla,
    hover_bg: Hsla,
    star_color: Hsla,
    view: &Entity<PanelView>,
    row: &DetailRow,
    ix: usize,
    selected: bool,
    pinned: bool,
    uptime_mode: bool,
    row_icon: IconName,
) -> Stateful<Div> {
    let pid = row.pid;
    // pid 为空的行（网卡明细）使用资源语义图标；进程行按 pid 缓存惰性提取应用图标
    let icon_el: Div = match pid {
        None => div().child(Icon::new(row_icon).size(px(12.)).text_color(muted)),
        Some(pid) => match icons::app_icon(pid, row.exe.as_ref()) {
            Some(image) => div().child(
                gpui_kit::img(gpui_kit::ImageSource::Render(Arc::clone(&image)))
                    .size(px(14.))
                    .rounded(px(3.)),
            ),
            None => div().child(
                Icon::new(IconName::AppWindow)
                    .size(px(12.))
                    .text_color(muted),
            ),
        },
    };
    // 按运行时长排序时数值列显示运行时长（读不到显示 —，不编造）
    let display_value = if uptime_mode {
        row.uptime.map_or_else(|| "—".to_string(), fmt_uptime)
    } else {
        row.value.clone()
    };
    let tip = if let Some(pid) = pid {
        SharedString::from(format!("{} · PID {pid}", row.full_name))
    } else {
        SharedString::from(row.full_name.clone())
    };
    let aria = SharedString::from(format!("{} {}", row.name, display_value));

    let mut el = div()
        .id(SharedString::from(format!("proc-row-{ix}")))
        .flex()
        .justify_between()
        .gap_2()
        .items_center()
        .h(px(24.))
        .px_1()
        .rounded(px(4.))
        .aria_label(aria)
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .flex_1()
                .min_w_0()
                .child(icon_el)
                .children(pinned.then(|| {
                    Icon::new(IconName::Star)
                        .size(px(10.))
                        .text_color(star_color)
                }))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.))
                        .text_color(fg)
                        .child(SharedString::from(row.name.clone())),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(12.))
                .text_color(fg)
                .child(SharedString::from(display_value)),
        );
    if selected {
        el = el.bg(sel_bg);
    }
    if let Some(pid) = pid {
        el = el
            .role(Role::Button)
            .cursor_pointer()
            .hover(move |s| s.bg(if selected { sel_bg } else { hover_bg }))
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            .on_click({
                let name = row.full_name.clone();
                let view = view.clone();
                move |_, _, cx| {
                    let name = name.clone();
                    view.update(cx, |v, cx| v.select_row(pid, name, cx));
                }
            });
    } else {
        // 静态行（网卡明细）：仅提供完整名称 tooltip 与无障碍标签，不可点击
        el = el.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx));
    }
    el
}

/// 选中行的操作条：关注 / 结束进程（二次确认 → 温和结束 → 3 秒后可选强制结束）。
/// 未选中时槽位显示提示，高度恒为 `ACTION_H`
fn action_bar(
    cx: &mut Context<PanelView>,
    theme: &Theme,
    ui: &ProcUi,
    rows: &[DetailRow],
    pinned_list: &[String],
) -> Div {
    let slot = div().h(px(ACTION_H)).overflow_hidden();
    // 选中的进程已退出（不在明细中）时回到占位提示，不保留过期选中
    let selected = ui
        .selected
        .clone()
        .filter(|s| rows.iter().any(|r| r.pid == Some(s.pid)));
    let Some(sel) = selected else {
        return slot.flex().items_center().child(detail::caption(
            theme,
            tr("点击进程可置顶或结束", "Click a process to pin or end it"),
        ));
    };
    let pid = sel.pid;
    let name = sel.name.clone();
    let mine = rows
        .iter()
        .find(|r| r.pid == Some(pid))
        .is_some_and(|r| r.mine);
    let pinned = pinned_list.contains(&name.to_lowercase());
    let pin_label = if pinned {
        tr("取消关注", "Unpin")
    } else {
        tr("关注置顶", "Pin to top")
    };
    let pin_name = name.clone();
    let pin_btn = Button::new("proc-pin")
        .ghost()
        .compact()
        .icon(IconName::Star)
        .label(pin_label)
        .tooltip(tr(
            "关注后该进程始终排在列表最前",
            "Pinned processes always float to the top",
        ))
        .on_click(cx.listener(move |this, _, _, cx| this.toggle_pin(&pin_name, cx)));
    // 操作条标题用截断后的名字，避免长进程名撑破固定高度槽位
    let shown_name = sampler::truncate(&name, TITLE_NAME_MAX);
    let title = SharedString::from(format!("{shown_name} · PID {pid}"));

    let body = match ui.kill.clone() {
        KillStage::Idle => {
            let verdict = process_ctl::check(pid, std::process::id(), &name, mine);
            let end: gpui_kit::AnyElement = match verdict {
                Ok(()) => Button::new("proc-end")
                    .danger()
                    .compact()
                    .icon(IconName::Ban)
                    .label(tr("结束进程", "End process"))
                    .tooltip(tr("发送结束信号", "Send the end signal"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        let next = KillStage::Confirm;
                        this.kill_set(next, cx)
                    }))
                    .into_any_element(),
                Err(reason) => detail::caption(theme, deny_text(reason)).into_any_element(),
            };
            div()
                .flex()
                .justify_between()
                .items_center()
                .gap_2()
                .child(pin_btn)
                .child(end)
        }
        KillStage::Confirm => {
            let confirm_pid = pid;
            div()
                .flex()
                .justify_between()
                .items_center()
                .gap_2()
                .child(detail::caption(
                    theme,
                    tr("确认结束？不可撤销", "End it? Cannot be undone"),
                ))
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .child(
                            Button::new("proc-cancel")
                                .ghost()
                                .compact()
                                .label(tr("取消", "Cancel"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.kill_set(KillStage::Idle, cx)
                                })),
                        )
                        .child(
                            Button::new("proc-confirm")
                                .danger()
                                .compact()
                                .label(tr("结束", "End"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.kill_send(confirm_pid, cx)
                                })),
                        ),
                )
        }
        KillStage::Waiting(_) => div()
            .flex()
            .justify_between()
            .items_center()
            .gap_2()
            .child(detail::caption(
                theme,
                tr(
                    "已发送结束信号，等待退出…",
                    "Sent end signal, waiting to exit…",
                ),
            ))
            // Waiting 阶段也允许取消（取消后计时结束不再弹出强制确认）
            .child(
                Button::new("proc-cancel")
                    .ghost()
                    .compact()
                    .label(tr("取消", "Cancel"))
                    .on_click(cx.listener(|this, _, _, cx| this.kill_set(KillStage::Idle, cx))),
            ),
        KillStage::Stuck(force_pid) => div()
            .flex()
            .justify_between()
            .items_center()
            .gap_2()
            .child(detail::caption(
                theme,
                tr("仍在运行，强制结束？", "Still running. Force end?"),
            ))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("proc-cancel")
                            .ghost()
                            .compact()
                            .label(tr("取消", "Cancel"))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.kill_set(KillStage::Idle, cx)),
                            ),
                    )
                    .child(
                        Button::new("proc-force")
                            .danger()
                            .compact()
                            .label(tr("强制结束", "Force end"))
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.kill_force(force_pid, cx)),
                            ),
                    ),
            ),
        KillStage::Message(msg) => div()
            .flex()
            .justify_between()
            .items_center()
            .gap_2()
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.))
                    // 状态语义色取主题令牌（亮 / 暗主题下都可读）
                    .text_color(theme.danger)
                    .child(SharedString::from(msg)),
            )
            .child(
                Button::new("proc-dismiss")
                    .ghost()
                    .compact()
                    .label(tr("知道了", "OK"))
                    .on_click(cx.listener(|this, _, _, cx| this.kill_set(KillStage::Idle, cx))),
            ),
    };

    slot.child(
        div()
            .flex()
            .flex_col()
            .gap_1()
            .pt_1()
            .child(detail::caption(theme, tr("选中进程", "Selected")))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.))
                    .text_color(theme.foreground)
                    .child(title),
            )
            .child(body),
    )
}

/// 不可结束的原因文案（双语）
fn deny_text(reason: Deny) -> &'static str {
    match reason {
        Deny::SelfProcess => tr("本应用自身，不可结束", "This app itself, cannot end"),
        Deny::System => tr("系统关键进程，禁止结束", "System process, cannot end"),
        Deny::NotOwned => tr("不属于当前用户，无法结束", "Not owned by you, cannot end"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, pid: u32, metric: f64) -> DetailRow {
        DetailRow {
            name: name.into(),
            full_name: name.into(),
            value: String::new(),
            pid: Some(pid),
            exe: None,
            metric,
            mine: true,
            uptime: None,
        }
    }

    #[test]
    fn sort_by_uptime_puts_longest_running_first_and_unknown_last() {
        let mut a = row("a", 1, 0.0);
        a.uptime = Some(30);
        let mut b = row("b", 2, 0.0);
        b.uptime = Some(7_200);
        let c = row("c", 3, 0.0);
        let rows = vec![a, b, c];
        let desc = SortState {
            key: SortKey::Uptime,
            desc: true,
        };
        let out = visible_rows(&rows, desc, &[], "");
        assert_eq!(
            out.iter()
                .map(|r| r.row.full_name.as_str())
                .collect::<Vec<_>>(),
            ["b", "a", "c"]
        );
    }

    #[test]
    fn search_matches_name_or_pid_case_insensitively() {
        let rows = vec![row("Node", 120, 1.0), row("cargo", 345, 2.0)];
        let by_name = visible_rows(&rows, SortState::default(), &[], "  NOD ");
        assert_eq!(by_name.len(), 1);
        assert_eq!(by_name[0].row.pid, Some(120));
        let by_pid = visible_rows(&rows, SortState::default(), &[], "345");
        assert_eq!(by_pid[0].row.full_name, "cargo");
        assert!(visible_rows(&rows, SortState::default(), &[], "zzz").is_empty());
    }

    #[test]
    fn pinned_rows_float_above_higher_metric() {
        let rows = vec![row("bigproc", 1, 90.0), row("node", 2, 1.0)];
        let out = visible_rows(&rows, SortState::default(), &["node".into()], "");
        assert_eq!(out[0].row.full_name, "node");
        assert!(out[0].pinned);
        assert_eq!(out[1].row.full_name, "bigproc");
        assert!(!out[1].pinned);
    }

    #[test]
    fn sort_by_metric_desc_then_name_asc() {
        let rows = vec![row("b", 1, 5.0), row("a", 2, 9.0), row("c", 3, 5.0)];
        let by_metric = visible_rows(&rows, SortState::default(), &[], "");
        assert_eq!(by_metric[0].row.full_name, "a");
        let by_name = visible_rows(
            &rows,
            SortState {
                key: SortKey::Name,
                desc: false,
            },
            &[],
            "",
        );
        assert_eq!(
            by_name
                .iter()
                .map(|r| r.row.full_name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
    }

    #[test]
    fn first_sample_with_no_values_does_not_panic() {
        let rows = vec![row("x", 1, f64::NAN), row("y", 2, 0.0)];
        assert_eq!(visible_rows(&rows, SortState::default(), &[], "").len(), 2);
    }

    #[test]
    fn visible_rows_keep_source_indices_stable() {
        let rows = vec![row("b", 1, 5.0), row("a", 2, 9.0), row("c", 3, 5.0)];
        let out = visible_rows(&rows, SortState::default(), &[], "");
        assert_eq!(out[0].index, 1);
        assert_eq!(out[1].index, 0);
        assert_eq!(out[2].index, 2);
    }
}
