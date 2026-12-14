//! 进程明细交互：搜索、排序、关注（置顶）与结束进程的二次确认。
//! 数据来自 sampler 的明细行（只在详情页打开时枚举），这里只做过滤 / 排序 / 交互，不额外采样。

use std::cmp::Ordering;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::theme::Theme;
use gpui_kit::component::Icon;
use gpui_kit::{
    div, px, rgb, uniform_list, Context, Div, Entity, Hsla, InteractiveElement, IntoElement,
    ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled,
};

use super::{detail, PanelView, Resource};
use crate::fmt::fmt_uptime;
use crate::i18n::tr;
use crate::icons;
use crate::prefs;
use crate::process_ctl::{self, Deny, Failure};
use crate::sampler::DetailRow;

/// 进程明细列表可视高度（显式像素，确定性布局；各资源不同）
pub const LIST_H_CPU: f32 = 200.0;
pub const LIST_H_MEM: f32 = 180.0;
pub const LIST_H_NET: f32 = 280.0;
pub const LIST_H_DISK: f32 = 200.0;

/// 结束进程前等待温和退出的时长（秒），之后询问是否强制结束
const SETTLE_SECS: u64 = 3;
/// 操作条槽位高度（常驻占位：选中与否不改变布局高度，窗口高度因此固定）
pub const ACTION_H: f32 = 72.0;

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
}

impl ProcUi {
    pub fn new(search: Entity<InputState>) -> Self {
        Self {
            search,
            sort: SortState::default(),
            selected: None,
            kill: KillStage::Idle,
        }
    }
}

fn is_pinned(row: &DetailRow, pinned: &[String]) -> bool {
    let name = row.full_name.to_lowercase();
    pinned.iter().any(|k| name.contains(k.as_str()))
}

fn cmp_rows(sort: SortState, a: &DetailRow, b: &DetailRow) -> Ordering {
    let ord = match sort.key {
        SortKey::Metric => a.metric.partial_cmp(&b.metric).unwrap_or(Ordering::Equal),
        SortKey::Name => a.full_name.to_lowercase().cmp(&b.full_name.to_lowercase()),
        SortKey::Pid => a.pid.unwrap_or(0).cmp(&b.pid.unwrap_or(0)),
        SortKey::Uptime => a.uptime.unwrap_or(0).cmp(&b.uptime.unwrap_or(0)),
    };
    if sort.desc {
        ord.reverse()
    } else {
        ord
    }
}

/// 过滤 + 排序（纯函数，便于单测）：关注命中的行固定在前，其余按排序键；
/// 搜索匹配进程名（不区分大小写）或 PID 的子串
pub fn visible_rows(
    rows: &[DetailRow],
    sort: SortState,
    pinned: &[String],
    query: &str,
) -> Vec<DetailRow> {
    let q = query.trim().to_lowercase();
    let mut list: Vec<DetailRow> = rows
        .iter()
        .filter(|r| {
            q.is_empty()
                || r.full_name.to_lowercase().contains(&q)
                || r.pid.is_some_and(|p| p.to_string().contains(&q))
        })
        .cloned()
        .collect();
    list.sort_by(|a, b| {
        is_pinned(b, pinned)
            .cmp(&is_pinned(a, pinned))
            .then_with(|| cmp_rows(sort, a, b))
    });
    list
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
    rows: Vec<DetailRow>,
    ui: &ProcUi,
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
    // 搜索文本在渲染时直接读取输入框（输入事件订阅只负责触发重绘）
    let query = ui.search.read(cx).value().to_string();
    // 运行时长平台读不到时（如网卡行）不提供该排序；残留的该排序键回落到默认排序
    let has_uptime = rows.iter().any(|r| r.uptime.is_some());
    let sort = if ui.sort.key == SortKey::Uptime && !has_uptime {
        SortState::default()
    } else {
        ui.sort
    };
    let mut visible = visible_rows(&rows, sort, &prefs::pinned(), &query);
    // 按运行时长排序时，数值列改显示运行时长（读不到显示 —，不编造）
    if sort.key == SortKey::Uptime {
        for r in &mut visible {
            r.value = r.uptime.map_or("—".into(), fmt_uptime);
        }
    }
    let selected_pid = ui.selected.as_ref().map(|s| s.pid);

    let mut card = detail::card_shell(theme)
        .child(detail::caption(theme, title))
        .child(Input::new(&ui.search).cleanable(true))
        .child(
            div()
                .flex()
                .justify_between()
                .child(sort_button(
                    cx,
                    ui,
                    SortKey::Name,
                    tr("名称", "Name"),
                    "sort-name",
                ))
                .child(sort_button(cx, ui, SortKey::Pid, "PID", "sort-pid"))
                .child(sort_button(
                    cx,
                    ui,
                    SortKey::Metric,
                    metric_label,
                    "sort-metric",
                ))
                .children(has_uptime.then(|| {
                    sort_button(
                        cx,
                        ui,
                        SortKey::Uptime,
                        tr("启动时长", "Uptime"),
                        "sort-uptime",
                    )
                })),
        );

    if rows.is_empty() {
        // gpui-kit Progress：loading 模式 = 无限循环加载动画
        card = card.child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_1()
                .py_2()
                .child(gpui_kit::component::progress::Progress::new("detail-loading").loading(true))
                .child(detail::caption(theme, tr("正在统计…", "Collecting…"))),
        );
    } else if visible.is_empty() {
        card = card.child(div().py_2().flex().justify_center().child(detail::caption(
            theme,
            tr("没有匹配的进程", "No matching processes"),
        )));
    } else {
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let sel_bg = theme.muted;
        let view = cx.entity();
        let pinned = prefs::pinned();
        card = card.child(
            uniform_list("detail-rows", visible.len(), move |range, _window, _cx| {
                let start = range.start;
                visible[range]
                    .iter()
                    .enumerate()
                    .map(|(i, row)| {
                        let selected = row.pid.is_some() && row.pid == selected_pid;
                        let pin = is_pinned(row, &pinned);
                        proc_row(fg, muted, sel_bg, &view, row, start + i, selected, pin)
                    })
                    .collect::<Vec<_>>()
            })
            .h(px(list_h)),
        );
    }

    card.child(action_bar(cx, theme, ui, &rows))
}

/// 表头排序按钮：当前排序列显示方向箭头
fn sort_button(
    cx: &mut Context<PanelView>,
    ui: &ProcUi,
    key: SortKey,
    label: &'static str,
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
        .on_click(cx.listener(move |this, _, _, cx| this.set_sort(key, cx)))
}

/// 单行：图标 + （关注星标）+ 名称 + 右对齐数值。uniform_list 要求行高一致；
/// 有 PID 的行可点击选中
#[allow(clippy::too_many_arguments)]
fn proc_row(
    fg: Hsla,
    muted: Hsla,
    sel_bg: Hsla,
    view: &Entity<PanelView>,
    row: &DetailRow,
    ix: usize,
    selected: bool,
    pinned: bool,
) -> Stateful<Div> {
    // 图标按 pid 缓存、渲染时惰性提取（主线程，NSWorkspace 要求）
    let icon = row
        .pid
        .and_then(|pid| icons::app_icon(pid, row.exe.as_ref()));
    let icon_el: Div = match icon {
        Some(image) => div().child(
            gpui_kit::img(gpui_kit::ImageSource::Render(std::sync::Arc::clone(&image)))
                .size(px(14.))
                .rounded(px(3.)),
        ),
        None => div().child(
            Icon::new(IconName::AppWindow)
                .size(px(12.))
                .text_color(muted),
        ),
    };
    let pid = row.pid;
    let name = row.full_name.clone();
    let view = view.clone();
    let mut el = div()
        .id(SharedString::from(format!("proc-row-{ix}")))
        .flex()
        .justify_between()
        .gap_2()
        .items_center()
        .h(px(24.))
        .px_1()
        .rounded(px(4.))
        .on_click(move |_, _, cx| {
            if let Some(pid) = pid {
                let name = name.clone();
                view.update(cx, |v, cx| v.select_row(pid, name, cx));
            }
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(icon_el)
                .children(pinned.then(|| {
                    Icon::new(IconName::Star)
                        .size(px(10.))
                        .text_color(rgb(0xffd60a))
                }))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(fg)
                        .child(SharedString::from(row.name.clone())),
                ),
        )
        .child(
            div()
                .text_size(px(12.))
                .text_color(fg)
                .child(SharedString::from(row.value.clone())),
        );
    if selected {
        el = el.bg(sel_bg);
    }
    el
}

/// 选中行的操作条：关注 / 结束进程（二次确认 → 温和结束 → 3 秒后可选强制结束）。
/// 未选中时槽位显示提示，高度恒为 `ACTION_H`
fn action_bar(cx: &mut Context<PanelView>, theme: &Theme, ui: &ProcUi, rows: &[DetailRow]) -> Div {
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
    let pinned = prefs::pinned().contains(&name.to_lowercase());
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
        .on_click(cx.listener(move |this, _, _, cx| this.toggle_pin(&pin_name, cx)));
    let title = SharedString::from(format!("{name} · PID {pid}"));

    let body = match ui.kill.clone() {
        KillStage::Idle => {
            let verdict = process_ctl::check(pid, std::process::id(), &name, mine);
            let end: gpui_kit::AnyElement = match verdict {
                Ok(()) => Button::new("proc-end")
                    .danger()
                    .compact()
                    .icon(IconName::Ban)
                    .label(tr("结束进程", "End process"))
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
                                .on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.kill_set(KillStage::Idle, cx)
                                    }),
                                ),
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
        KillStage::Waiting(_) => div().child(detail::caption(
            theme,
            tr(
                "已发送结束信号，等待退出…",
                "Sent end signal, waiting to exit…",
            ),
        )),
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
                    .text_size(px(11.))
                    .text_color(rgb(0xff453a))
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
            out.iter().map(|r| r.full_name.as_str()).collect::<Vec<_>>(),
            ["b", "a", "c"]
        );
    }

    #[test]
    fn search_matches_name_or_pid_case_insensitively() {
        let rows = vec![row("Node", 120, 1.0), row("cargo", 345, 2.0)];
        let by_name = visible_rows(&rows, SortState::default(), &[], "  NOD ");
        assert_eq!(by_name.len(), 1);
        assert_eq!(by_name[0].pid, Some(120));
        let by_pid = visible_rows(&rows, SortState::default(), &[], "345");
        assert_eq!(by_pid[0].full_name, "cargo");
        assert!(visible_rows(&rows, SortState::default(), &[], "zzz").is_empty());
    }

    #[test]
    fn pinned_rows_float_above_higher_metric() {
        let rows = vec![row("bigproc", 1, 90.0), row("node", 2, 1.0)];
        let out = visible_rows(&rows, SortState::default(), &["node".into()], "");
        assert_eq!(out[0].full_name, "node");
        assert_eq!(out[1].full_name, "bigproc");
    }

    #[test]
    fn sort_by_metric_desc_then_name_asc() {
        let rows = vec![row("b", 1, 5.0), row("a", 2, 9.0), row("c", 3, 5.0)];
        let by_metric = visible_rows(&rows, SortState::default(), &[], "");
        assert_eq!(by_metric[0].full_name, "a");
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
                .map(|r| r.full_name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
    }

    #[test]
    fn first_sample_with_no_values_does_not_panic() {
        let rows = vec![row("x", 1, f64::NAN), row("y", 2, 0.0)];
        assert_eq!(visible_rows(&rows, SortState::default(), &[], "").len(), 2);
    }
}
