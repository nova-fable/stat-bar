//! 进程明细交互：搜索、排序、关注（置顶）、结束进程的二次确认与按应用聚合视图。
//! 数据来自 sampler 的明细行（只在详情页打开时枚举），这里只做过滤 / 排序 / 交互，不额外采样。
//! 按应用聚合是纯 UI 重组（纯函数 + 按需展开），不新增系统调用、不改变 ACTIVE 行为。

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::collapsible::Collapsible;
use gpui_kit::component::empty::{Empty, EmptyHeader, EmptyTitle};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::theme::Theme;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::Icon;
use gpui_kit::{
    div, px, uniform_list, Context, Div, Entity, Hsla, InteractiveElement, IntoElement,
    ParentElement, Role, SharedString, Stateful, StatefulInteractiveElement, Styled, Window,
};

use super::{detail, PanelView, Resource};
use crate::fmt::{fmt_speed, fmt_uptime};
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

/// 明细列表模式：逐进程 / 按应用（进程组）聚合
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ListMode {
    /// 逐进程（默认，保持原有行为）
    Procs,
    /// 按应用 / 进程组聚合
    Apps,
}

impl ListMode {
    pub const ALL: [ListMode; 2] = [Self::Procs, Self::Apps];

    pub fn label(self) -> &'static str {
        match self {
            Self::Procs => tr("进程", "Processes"),
            Self::Apps => tr("应用", "Apps"),
        }
    }

    pub fn index(self) -> usize {
        match self {
            Self::Procs => 0,
            Self::Apps => 1,
        }
    }

    pub fn from_index(ix: usize) -> Self {
        if ix == 1 {
            Self::Apps
        } else {
            Self::Procs
        }
    }
}

/// 进程明细的交互状态（PanelView 持有）
pub struct ProcUi {
    pub search: Entity<InputState>,
    pub sort: SortState,
    pub selected: Option<Selected>,
    pub kill: KillStage,
    /// 列表模式：逐进程 / 按应用聚合（默认逐进程）
    pub mode: ListMode,
    /// 聚合模式中已展开的组（键 = 分组键；折叠后保留展开状态记录可清）
    pub expanded: HashSet<String>,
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
            mode: ListMode::Procs,
            expanded: HashSet::new(),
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
        self.search.update(cx, |state, cx| {
            state.set_placeholder(placeholder, window, cx)
        });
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

/// 分组规则平台：拆成显式入参，纯函数单测可在任一平台覆盖两套规则
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GroupPlatform {
    MacOs,
    Windows,
}

/// 当前平台的分组规则（UI 唯一读 `cfg!` 的位置）
pub fn current_group_platform() -> GroupPlatform {
    if cfg!(target_os = "windows") {
        GroupPlatform::Windows
    } else {
        GroupPlatform::MacOs
    }
}

/// 取路径中最外层 `.app` bundle 名（大小写不敏感）
/// 例："/Applications/Google Chrome.app/Contents/MacOS/Google Chrome Helper"
/// → Some("Google Chrome.app")
fn outermost_app_bundle(path: &str) -> Option<String> {
    path.split(['/', '\\'])
        .find(|c| !c.is_empty() && c.to_lowercase().ends_with(".app"))
        .map(str::to_string)
}

/// 去掉 `.app` 后缀（大小写不敏感；去掉后作为展示名更简洁）
fn strip_app_suffix(name: &str) -> &str {
    if name.len() >= 4 && name.as_bytes()[name.len() - 4..].eq_ignore_ascii_case(b".app") {
        &name[..name.len() - 4]
    } else {
        name
    }
}

/// 计算一行的聚合分组（key 归一化小写用于合并，label 用于展示）；
/// None = 无可用分组信息（按单进程展示，不伪造分组）。
///
/// 规则：
/// - macOS：优先取 `exe` / `full_name` 中最外层 `.app` bundle（如 Chrome 的各 Helper）；
///   无 `.app` 且可拿到 `exe` 时按可执行文件名归组（如多个 node）；
///   `exe` 读不到（权限不足）时保持单进程。
/// - Windows：按 `exe` 完整路径归组（同目录同可执行名合并）；
///   `exe` 为 None 时不伪造分组，回退单行。
fn group_identity(row: &DetailRow, platform: GroupPlatform) -> Option<(String, String)> {
    match platform {
        GroupPlatform::MacOs => {
            let bundle = row
                .exe
                .as_ref()
                .and_then(|p| outermost_app_bundle(&p.to_string_lossy()))
                .or_else(|| outermost_app_bundle(&row.full_name));
            if let Some(bundle) = bundle {
                return Some((
                    format!("app:{}", bundle.to_lowercase()),
                    strip_app_suffix(&bundle).to_string(),
                ));
            }
            let name = row
                .exe
                .as_ref()?
                .file_name()?
                .to_string_lossy()
                .into_owned();
            if name.is_empty() {
                return None;
            }
            Some((format!("exe:{}", name.to_lowercase()), name))
        }
        GroupPlatform::Windows => {
            // 手动按 / \\ 拆路径：跨平台单测（macOS 主机）下 Path 语义看不到 Windows 分隔符
            let exe = row.exe.as_ref()?;
            let raw = exe.to_string_lossy().replace('\\', "/");
            let name = raw.rsplit('/').next().unwrap_or("").to_string();
            if name.is_empty() {
                return None;
            }
            // 路径统一分隔符并小写：Windows 路径大小写不敏感
            Some((format!("win-exe:{}", raw.to_lowercase()), name))
        }
    }
}

/// 聚合行：一个应用 / 进程组（grouped = true），或无法归组的单进程回退（grouped = false）
#[derive(Clone, Debug)]
pub struct ProcGroup {
    /// 分组键（已归一化；单进程回退时带独立后缀）
    pub key: String,
    /// 展示名（应用名 / 可执行名 / 单进程名）
    pub label: String,
    /// 小写展示名（排序与搜索预计算）
    label_lc: String,
    /// 是否真正的聚合组（false = 单进程回退，按普通进程行渲染）
    pub grouped: bool,
    /// 组内成员在源表中的下标（已按当前排序键排序）
    pub members: Vec<usize>,
    /// 代表 pid / exe（图标取首个有 pid 的成员）
    pub rep_pid: Option<u32>,
    pub rep_exe: Option<PathBuf>,
    /// 指标合计（CPU % / 内存字节 / IO 字节每秒 / 流量）
    pub metric_sum: f64,
    /// 聚合行指标文本（按资源口径格式化）
    pub value: String,
    /// 组成员最大运行时长（排序用；读不到为 None）
    pub uptime: Option<u64>,
    /// 组名或任一子进程名命中关注关键词
    pub pinned: bool,
}

/// 聚合行指标文本：按资源口径把指标合计格式化（与单进程行展示口径一致）
fn group_value(resource: Resource, metric_sum: f64) -> String {
    match resource {
        Resource::Cpu => format!("{metric_sum:.1}%"),
        // 内存指标单位为字节（与 sampler 的 DetailRow.metric 一致）
        Resource::Memory => format!("{:.2} GB", metric_sum / 1024.0 / 1024.0 / 1024.0),
        Resource::Disk => fmt_speed(metric_sum),
        // nettop 行未发布原始数值指标（metric 恒 0），不编造合计速率
        Resource::Network => {
            if metric_sum > 0.0 {
                fmt_speed(metric_sum)
            } else {
                "—".into()
            }
        }
    }
}

/// 单行比较器（组内子进程排序用）
fn cmp_detail(sort: SortState, a: &DetailRow, b: &DetailRow) -> Ordering {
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

/// 按分组规则聚合（纯函数）：同键合并，指标求和；组内成员按当前排序键排序。
/// 组本身不排序 / 不过滤（由 `visible_groups` 完成）。
pub fn aggregate_groups(
    rows: &[DetailRow],
    resource: Resource,
    platform: GroupPlatform,
    sort: SortState,
) -> Vec<ProcGroup> {
    // 保留首次出现的顺序（HashMap + 顺序表，避免引入额外依赖）
    let mut order: Vec<String> = Vec::new();
    let mut map: HashMap<String, (String, bool, Vec<usize>)> = HashMap::new();
    for (ix, row) in rows.iter().enumerate() {
        let (key, label, grouped) = match group_identity(row, platform) {
            Some((key, label)) => (key, label, true),
            // 无分组信息：每行独立成组（带下标保证唯一），不伪造分组
            None => (format!("single:{ix}"), row.name.clone(), false),
        };
        match map.get_mut(&key) {
            Some(entry) => entry.2.push(ix),
            None => {
                order.push(key.clone());
                map.insert(key, (label, grouped, vec![ix]));
            }
        }
    }
    order
        .into_iter()
        .filter_map(|key| {
            let (label, grouped, mut members) = map.remove(&key)?;
            members.sort_by(|&a, &b| cmp_detail(sort, &rows[a], &rows[b]));
            let metric_sum = members
                .iter()
                .map(|&i| rows[i].metric)
                .filter(|m| m.is_finite())
                .sum::<f64>();
            let rep = members
                .iter()
                .find_map(|&i| rows[i].pid.map(|pid| (pid, rows[i].exe.clone())));
            let (rep_pid, rep_exe) = match rep {
                Some((pid, exe)) => (Some(pid), exe),
                None => (None, None),
            };
            let uptime = members.iter().filter_map(|&i| rows[i].uptime).max();
            // 未归组的单进程沿用逐进程模式的口径：按完整名排序 / 搜索（展示名可能已截断）
            let label_lc = if grouped {
                label.to_lowercase()
            } else {
                rows[members[0]].full_name.to_lowercase()
            };
            Some(ProcGroup {
                key,
                label,
                label_lc,
                grouped,
                members,
                rep_pid,
                rep_exe,
                metric_sum,
                value: group_value(resource, metric_sum),
                uptime,
                pinned: false,
            })
        })
        .collect()
}

/// 聚合组是否命中关注关键词：组名或任一子进程名包含关键词
fn group_pinned(group: &ProcGroup, rows: &[DetailRow], pinned: &[String]) -> bool {
    if pinned.is_empty() {
        return false;
    }
    if is_pinned_lc(&group.label_lc, pinned) {
        return true;
    }
    group.members.iter().any(|&i| {
        let r = &rows[i];
        is_pinned_lc(&r.full_name.to_lowercase(), pinned)
    })
}

/// 聚合组搜索匹配：组名或任一子进程名（不区分大小写）/ PID 子串
fn group_matches(group: &ProcGroup, rows: &[DetailRow], q: &str) -> bool {
    if q.is_empty() || group.label_lc.contains(q) {
        return true;
    }
    group.members.iter().any(|&i| {
        let r = &rows[i];
        r.full_name.to_lowercase().contains(q) || r.pid.is_some_and(|p| p.to_string().contains(q))
    })
}

fn cmp_groups(sort: SortState, a: &ProcGroup, b: &ProcGroup) -> Ordering {
    let ord = match sort.key {
        SortKey::Metric => a
            .metric_sum
            .partial_cmp(&b.metric_sum)
            .unwrap_or(Ordering::Equal),
        SortKey::Name => a.label_lc.cmp(&b.label_lc),
        SortKey::Pid => a.rep_pid.unwrap_or(0).cmp(&b.rep_pid.unwrap_or(0)),
        SortKey::Uptime => a.uptime.unwrap_or(0).cmp(&b.uptime.unwrap_or(0)),
    };
    if sort.desc {
        ord.reverse()
    } else {
        ord
    }
}

/// 聚合模式的过滤 + 排序（纯函数，便于单测）：
/// - 搜索匹配组名或任一子进程名 / PID；
/// - 关注命中组名或任一子进程 → 整组置顶；
/// - 其余按当前排序键（指标用合计值、名称用组名、PID 用代表 pid、时长用组内最大时长）。
pub fn visible_groups(
    rows: &[DetailRow],
    resource: Resource,
    platform: GroupPlatform,
    sort: SortState,
    pinned: &[String],
    query: &str,
) -> Vec<ProcGroup> {
    let q = query.trim().to_lowercase();
    let mut groups: Vec<ProcGroup> = aggregate_groups(rows, resource, platform, sort)
        .into_iter()
        .filter(|g| group_matches(g, rows, &q))
        .map(|mut g| {
            g.pinned = group_pinned(&g, rows, pinned);
            g
        })
        .collect();
    groups.sort_by(|a, b| b.pinned.cmp(&a.pinned).then_with(|| cmp_groups(sort, a, b)));
    groups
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

    /// 切换列表模式（逐进程 / 按应用聚合）：保留搜索与排序，清空选中与结束流程
    pub(super) fn set_list_mode(&mut self, mode: ListMode, cx: &mut Context<Self>) {
        if self.procs.mode == mode {
            return;
        }
        self.procs.mode = mode;
        self.procs.reset_interaction();
        cx.notify();
    }

    /// 展开 / 折叠聚合组（仅影响展开状态，不改变选中与结束流程）
    pub(super) fn toggle_group(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.procs.expanded.remove(&key) {
            self.procs.expanded.insert(key);
        }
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
    // 网卡级明细（Windows 网络）没有进程分组语义：不提供「进程 / 应用」切换
    let mode = if is_adapter_list {
        ListMode::Procs
    } else {
        ui.mode
    };

    let mut card = detail::card_shell(theme)
        .child(
            div()
                .flex()
                .justify_between()
                .items_center()
                .child(detail::caption(theme, title))
                .children((!is_adapter_list).then(|| {
                    TabBar::new("proc-list-mode")
                        .segmented()
                        .children(
                            ListMode::ALL
                                .iter()
                                .map(|m| Tab::new().label(m.label()).aria_label(m.label())),
                        )
                        .selected_index(mode.index())
                        .on_click(cx.listener(|this, ix: &usize, _, cx| {
                            this.set_list_mode(ListMode::from_index(*ix), cx);
                        }))
                })),
        )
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
    } else if mode == ListMode::Apps {
        // 应用聚合模式：纯 UI 重组（不新增系统调用），组行可展开查看子进程
        let groups = visible_groups(
            rows.as_ref(),
            resource,
            current_group_platform(),
            sort,
            &pinned_list,
            &query,
        );
        // 选中项在当前模式下有效：必须属于某个可见组的成员
        let selected_visible = ui.selected.as_ref().is_some_and(|s| {
            groups
                .iter()
                .any(|g| g.members.iter().any(|&i| rows[i].pid == Some(s.pid)))
        });
        if ui.selected.is_some() && !selected_visible {
            ui.clear_selection();
        }
        let selected_pid = ui.selected.as_ref().map(|s| s.pid);
        if groups.is_empty() {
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
            let star_color = theme.warning;
            let row_icon = row_icon_for(resource);
            let uptime_mode = sort.key == SortKey::Uptime;
            let view = cx.entity();
            let rows_owned = Arc::clone(rows);
            // 聚合列表行高不定（展开子行）：用普通纵向滚动容器代替定高 uniform_list
            let mut list = div()
                .id("detail-groups")
                .flex()
                .flex_col()
                .h(px(list_h))
                .overflow_y_scrollbar();
            for (gi, group) in groups.iter().enumerate() {
                if !group.grouped {
                    // 无法归组的单进程：与逐进程模式一致（可选中 / 置顶 / 结束）
                    let row = &rows_owned[group.members[0]];
                    let selected = row.pid.is_some() && row.pid == selected_pid;
                    list = list.child(proc_row(
                        fg,
                        muted,
                        sel_bg,
                        hover_bg,
                        star_color,
                        &view,
                        row,
                        SharedString::from(format!("proc-row-{gi}")),
                        selected,
                        group.pinned,
                        uptime_mode,
                        row_icon,
                    ));
                } else {
                    let open = ui.expanded.contains(&group.key);
                    list = list.child(group_row(
                        fg,
                        muted,
                        sel_bg,
                        hover_bg,
                        star_color,
                        &view,
                        &rows_owned,
                        &pinned_list,
                        group,
                        gi,
                        open,
                        selected_pid,
                        uptime_mode,
                        row_icon,
                    ));
                }
            }
            card = card.child(list);
        }
    } else {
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
        if visible.is_empty() {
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
            let row_icon = row_icon_for(resource);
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
                                SharedString::from(format!("proc-row-{}", start + i)),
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
    }

    card.child(action_bar(cx, theme, ui, rows.as_ref(), &pinned_list))
}

/// 列表行图标：pid 为空的行（网卡明细）用资源语义图标，进程行用应用图标
fn row_icon_for(resource: Resource) -> IconName {
    match resource {
        Resource::Network => IconName::Wifi,
        Resource::Disk => IconName::HardDrive,
        Resource::Memory => IconName::MemoryStick,
        Resource::Cpu => IconName::AppWindow,
    }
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
        Empty::new()
            .p_3()
            .header(EmptyHeader::new().title(EmptyTitle::new().child(SharedString::from(text)))),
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
    row_id: SharedString,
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
        .id(row_id)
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

/// 聚合组行：折叠标题行（chevron + 图标 + 组名 + ×进程数 + 指标合计）+
/// `Collapsible` 展开的子进程行（展开后保留单个进程的选中 / 置顶 / 结束能力）。
/// 组行本身只负责展开 / 折叠，不提供「结束进程」。
#[allow(clippy::too_many_arguments)]
fn group_row(
    fg: Hsla,
    muted: Hsla,
    sel_bg: Hsla,
    hover_bg: Hsla,
    star_color: Hsla,
    view: &Entity<PanelView>,
    rows: &Arc<[DetailRow]>,
    pinned_list: &[String],
    group: &ProcGroup,
    gi: usize,
    open: bool,
    selected_pid: Option<u32>,
    uptime_mode: bool,
    row_icon: IconName,
) -> Collapsible {
    // 图标取代表 pid（首个有 pid 的成员）的现有缓存，惰性提取复用
    let icon_el: Div = match group
        .rep_pid
        .and_then(|pid| icons::app_icon(pid, group.rep_exe.as_ref()))
    {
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
    };
    let count = group.members.len();
    let display_value = if uptime_mode {
        group.uptime.map_or_else(|| "—".to_string(), fmt_uptime)
    } else {
        group.value.clone()
    };
    let tip = SharedString::from(format!(
        "{} · ×{count} · {} · {}",
        group.label,
        display_value,
        tr(
            "点击展开 / 折叠子进程",
            "Click to expand / collapse processes"
        )
    ));
    let aria = SharedString::from(format!("{} ×{count} {}", group.label, display_value));
    let key = group.key.clone();
    let trigger_view = view.clone();
    let trigger = div()
        .id(SharedString::from(format!("group-row-{gi}")))
        .flex()
        .justify_between()
        .gap_2()
        .items_center()
        .h(px(24.))
        .px_1()
        .rounded(px(4.))
        .role(Role::Button)
        .aria_label(aria)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .on_click(move |_, _, cx| {
            let key = key.clone();
            trigger_view.update(cx, |v, cx| v.toggle_group(key, cx));
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .flex_1()
                .min_w_0()
                .child(
                    Icon::new(if open {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size(px(12.))
                    .text_color(muted),
                )
                .child(icon_el)
                .children(group.pinned.then(|| {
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
                        .child(SharedString::from(group.label.clone())),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(11.))
                        .text_color(muted)
                        .child(SharedString::from(format!("×{count}"))),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(12.))
                .text_color(fg)
                .child(SharedString::from(display_value)),
        );
    let children = div()
        .flex()
        .flex_col()
        .children(group.members.iter().enumerate().map(|(ci, &row_ix)| {
            let row = &rows[row_ix];
            let selected = row.pid.is_some() && row.pid == selected_pid;
            let member_pinned =
                !pinned_list.is_empty() && is_pinned_lc(&row.full_name.to_lowercase(), pinned_list);
            div().pl(px(14.)).child(proc_row(
                fg,
                muted,
                sel_bg,
                hover_bg,
                star_color,
                view,
                row,
                SharedString::from(format!("proc-row-g{gi}-{ci}")),
                selected,
                member_pinned,
                uptime_mode,
                row_icon,
            ))
        }));
    Collapsible::new()
        .open(open)
        .motion_id(SharedString::from(format!("group-reveal-{}", group.key)))
        .flex()
        .flex_col()
        .child(trigger)
        .content(children)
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

    fn row_with_exe(name: &str, pid: u32, exe: Option<&str>, metric: f64) -> DetailRow {
        DetailRow {
            name: name.into(),
            full_name: name.into(),
            value: String::new(),
            pid: Some(pid),
            exe: exe.map(PathBuf::from),
            metric,
            mine: true,
            uptime: None,
        }
    }

    const GB: f64 = 1024.0 * 1024.0 * 1024.0;

    #[test]
    fn mac_app_bundle_groups_helpers_by_outermost_app() {
        let rows = vec![
            row_with_exe(
                "Google Chrome",
                1,
                Some("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
                10.0,
            ),
            row_with_exe(
                "Google Chrome Helper",
                2,
                Some("/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Helpers/Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper"),
                45.5,
            ),
            row_with_exe(
                "Finder",
                3,
                Some("/System/Library/CoreServices/Finder.app/Contents/MacOS/Finder"),
                2.0,
            ),
        ];
        let groups = visible_groups(
            &rows,
            Resource::Cpu,
            GroupPlatform::MacOs,
            SortState::default(),
            &[],
            "",
        );
        assert_eq!(groups.len(), 2);
        // 指标合计降序：Chrome 组（含 Helper 子 bundle）在前
        let chrome = &groups[0];
        assert_eq!(chrome.label, "Google Chrome");
        assert!(chrome.grouped);
        assert_eq!(chrome.members.len(), 2);
        assert_eq!(chrome.metric_sum, 55.5);
        assert_eq!(chrome.value, "55.5%");
        // 组内成员按指标降序：Helper 45.5 在 Chrome 10.0 前
        assert_eq!(chrome.members, vec![1, 0]);
        assert_eq!(groups[1].label, "Finder");
    }

    #[test]
    fn mac_without_bundle_groups_by_exe_name_and_none_stays_single() {
        let rows = vec![
            row_with_exe("node", 1, Some("/usr/local/bin/node"), 5.0),
            row_with_exe("node", 2, Some("/opt/homebrew/bin/node"), 1.0),
            row_with_exe("mystery", 3, None, 2.0),
        ];
        let groups = visible_groups(
            &rows,
            Resource::Cpu,
            GroupPlatform::MacOs,
            SortState::default(),
            &[],
            "",
        );
        assert_eq!(groups.len(), 2);
        let node = groups.iter().find(|g| g.label == "node").unwrap();
        assert!(node.grouped);
        assert_eq!(node.members.len(), 2);
        assert_eq!(node.metric_sum, 6.0);
        // exe 读不到：不伪造分组，独立单行（grouped = false）
        let mystery = groups.iter().find(|g| g.label == "mystery").unwrap();
        assert!(!mystery.grouped);
        assert_eq!(mystery.members.len(), 1);
    }

    #[test]
    fn windows_groups_by_exe_path_and_none_falls_back_to_single() {
        let rows = vec![
            row_with_exe(
                "chrome",
                1,
                Some("C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe"),
                3.0,
            ),
            row_with_exe(
                "chrome",
                2,
                Some("c:\\program files\\google\\chrome\\application\\chrome.exe"),
                7.0,
            ),
            row_with_exe("svchost", 3, None, 1.0),
            row_with_exe("svchost", 4, None, 1.0),
        ];
        let groups = visible_groups(
            &rows,
            Resource::Cpu,
            GroupPlatform::Windows,
            SortState::default(),
            &[],
            "",
        );
        // exe 路径（大小写不敏感）合并为 1 组；exe 为 None 的两行各自独立
        assert_eq!(groups.len(), 3);
        let chrome = groups.iter().find(|g| g.grouped).unwrap();
        assert_eq!(chrome.label, "chrome.exe");
        assert_eq!(chrome.members.len(), 2);
        assert_eq!(chrome.metric_sum, 10.0);
        assert!(groups
            .iter()
            .filter(|g| !g.grouped)
            .all(|g| g.members.len() == 1));
    }

    #[test]
    fn aggregate_sums_memory_and_formats_value() {
        let rows = vec![
            row_with_exe(
                "app",
                1,
                Some("/Applications/App.app/Contents/MacOS/App"),
                2.0 * GB,
            ),
            row_with_exe(
                "app",
                2,
                Some("/Applications/App.app/Contents/MacOS/App"),
                0.5 * GB,
            ),
        ];
        let groups = visible_groups(
            &rows,
            Resource::Memory,
            GroupPlatform::MacOs,
            SortState::default(),
            &[],
            "",
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].metric_sum, 2.5 * GB);
        assert_eq!(groups[0].value, "2.50 GB");
    }

    #[test]
    fn aggregate_search_matches_group_name_child_name_or_pid() {
        let rows = vec![
            row_with_exe("Google Chrome", 10, Some("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"), 10.0),
            row_with_exe("Google Chrome Helper", 22, Some("/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper"), 5.0),
            row_with_exe("node", 30, Some("/usr/local/bin/node"), 50.0),
        ];
        let find = |q: &str| {
            visible_groups(
                &rows,
                Resource::Cpu,
                GroupPlatform::MacOs,
                SortState::default(),
                &[],
                q,
            )
        };
        // 组名匹配
        assert_eq!(find("google").len(), 1);
        // 子进程名匹配
        assert_eq!(find("helper")[0].label, "Google Chrome");
        // 子进程 PID 匹配
        assert_eq!(find("22")[0].label, "Google Chrome");
        // 不匹配任一组
        assert!(find("zzz").is_empty());
    }

    #[test]
    fn aggregate_pin_matches_group_name_or_child_and_floats_to_top() {
        let rows = vec![
            row_with_exe("node", 1, Some("/usr/local/bin/node"), 90.0),
            row_with_exe("Google Chrome", 2, Some("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"), 2.0),
            row_with_exe("Google Chrome Helper", 3, Some("/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper"), 1.0),
        ];
        // 关键词命中子进程名：整组置顶（即使组指标低于 node）
        let by_child = visible_groups(
            &rows,
            Resource::Cpu,
            GroupPlatform::MacOs,
            SortState::default(),
            &["helper".into()],
            "",
        );
        assert_eq!(by_child[0].label, "Google Chrome");
        assert!(by_child[0].pinned);
        assert_eq!(by_child[1].label, "node");
        assert!(!by_child[1].pinned);
        // 关键词命中组名
        let by_group = visible_groups(
            &rows,
            Resource::Cpu,
            GroupPlatform::MacOs,
            SortState::default(),
            &["google chrome".into()],
            "",
        );
        assert_eq!(by_group[0].label, "Google Chrome");
        assert!(by_group[0].pinned);
    }

    #[test]
    fn aggregate_sort_by_name_and_metric() {
        let rows = vec![
            row_with_exe("b", 1, Some("/Applications/B.app/Contents/MacOS/b"), 5.0),
            row_with_exe("a", 2, Some("/Applications/A.app/Contents/MacOS/a"), 9.0),
        ];
        let by_metric = visible_groups(
            &rows,
            Resource::Cpu,
            GroupPlatform::MacOs,
            SortState::default(),
            &[],
            "",
        );
        assert_eq!(by_metric[0].label, "A");
        let by_name = visible_groups(
            &rows,
            Resource::Cpu,
            GroupPlatform::MacOs,
            SortState {
                key: SortKey::Name,
                desc: false,
            },
            &[],
            "",
        );
        assert_eq!(
            by_name.iter().map(|g| g.label.as_str()).collect::<Vec<_>>(),
            vec!["A", "B"]
        );
    }
}
