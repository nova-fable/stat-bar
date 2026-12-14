//! 面板窗口管理：打开/关闭、定位、按视图联动高度。
//!
//! 平台差异：
//! - macOS：状态栏按钮为锚点（AppKit 左下原点坐标系），毛玻璃层是
//!   NSVisualEffectView，透明度经视图树遍历设置
//! - Windows：托盘图标矩形为锚点（Win32 左上原点），毛玻璃是 gpui 的
//!   Blurred（DWM Acrylic），强度经 SetWindowCompositionAttribute 的渐变
//!   tint alpha 同步

use std::cell::RefCell;
use std::time::Duration;

#[cfg(target_os = "macos")]
use objc2::ClassType;
#[cfg(target_os = "macos")]
use objc2::MainThreadMarker;
#[cfg(target_os = "macos")]
use objc2_app_kit::{NSView, NSScreen, NSVisualEffectView};
#[cfg(target_os = "macos")]
use objc2_foundation::{NSRect, NSObjectProtocol};
#[cfg(target_os = "windows")]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
#[cfg(target_os = "macos")]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use gpui_kit::{
    AnyWindowHandle, App, AppContext, Bounds, Entity, Pixels, Styled, Window, WindowBounds,
    WindowKind, WindowOptions, point, px, size,
};

#[cfg(target_os = "macos")]
use crate::status_item;
#[cfg(target_os = "windows")]
use crate::tray;
use crate::ui::{self, PanelView, Resource, View};

/// 状态栏/托盘 → GPUI 主线程的指令（经 async_channel 桥接，空闲时零唤醒）
pub enum PanelCmd {
    /// 左键点击：面板开着就关，关着就开
    Toggle,
    /// 托盘菜单「退出」
    Quit,
}

/// 面板宽度
pub const PANEL_W: f32 = 360.0;
/// 各视图高度（切换视图时联动窗口高度）
pub const VIEW_HOME_H: f32 = 686.0;
pub const VIEW_SETTINGS_H: f32 = 986.0;
/// 内存详情：压力 / swap / 进程明细（实测内容高度，含操作条槽位）
pub const VIEW_MEM_DETAIL_H: f32 = 910.0;
/// 网络详情：实时速率 + 进程明细（含操作条槽位）
pub const VIEW_NET_DETAIL_H: f32 = 683.0;
/// CPU 详情：比其他详情多两行用户态/系统态图例，趋势图也更高
pub const VIEW_CPU_DETAIL_H: f32 = 973.0;
/// 磁盘详情：蝶形 IO 曲线 + 读/写图例 + 温度徽标 + 进程列表
pub const VIEW_DISK_DETAIL_H: f32 = 885.0;
/// 测速视图：总网速卡（半圆仪表盘 + 上行条 + 2 行 + 按钮 + 状态行）
/// + 站点测速卡（5 行 + 按钮 + 状态行）；高度为实测内容高度
pub const VIEW_SPEEDTEST_H: f32 = 713.0;

pub fn view_h(view: &View) -> f32 {
    match view {
        View::Home => VIEW_HOME_H,
        View::Settings => VIEW_SETTINGS_H,
        View::SpeedTest => VIEW_SPEEDTEST_H,
        View::Detail(r) => match r {
            Resource::Cpu => VIEW_CPU_DETAIL_H,
            Resource::Memory => VIEW_MEM_DETAIL_H,
            Resource::Network => VIEW_NET_DETAIL_H,
            Resource::Disk => VIEW_DISK_DETAIL_H,
        },
    }
}

thread_local! {
    static PANEL_HANDLE: RefCell<Option<AnyWindowHandle>> = const { RefCell::new(None) };
    static PANEL_VIEW: RefCell<Option<Entity<PanelView>>> = const { RefCell::new(None) };
}

/// 面板打开时的初始视图：测速在后台跑着就回到测速视图，否则回主页。
/// 打开前只取一次，同时用于初始窗口高度，避免两者不一致。
pub fn initial_view() -> View {
    if crate::nettest::is_running() {
        View::SpeedTest
    } else {
        View::Home
    }
}

pub fn panel_handle() -> Option<AnyWindowHandle> {
    PANEL_HANDLE.with(|c| c.borrow().clone())
}

pub fn panel_view() -> Option<Entity<PanelView>> {
    PANEL_VIEW.with(|c| c.borrow().clone())
}

/// 点击状态栏/托盘：面板开着就关，关着就开（位置锚在图标旁）
pub fn toggle_panel(cx: &mut App) {
    #[cfg(target_os = "windows")]
    {
        // 托盘点击会先让面板失焦收起（dismiss_on_deactivate 已记录时刻），
        // 刚收起就收到 Toggle 说明这就是刚才那次点击 → 视为关闭指令，不再重开
        if tray::recent_deactivation() {
            return;
        }
    }
    // 单次取值：初始视图与其高度必须来自同一次判断
    let target = initial_view();
    let bounds = panel_bounds(cx, view_h(&target));
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        kind: WindowKind::PopUp,
        titlebar: None, // HUD 无边框（macOS Default 会带红绿灯标题栏）
        // HUD：窗口底层铺原生毛玻璃（macOS NSVisualEffectView / Windows DWM Acrylic），
        // 内容层再叠半透明底色
        window_background: gpui_kit::WindowBackgroundAppearance::Blurred,
        // HUD 固定锚在图标旁：禁止拖拽移动与手动调整大小（程序化 resize 不受影响）
        is_movable: false,
        is_resizable: false,
        ..Default::default()
    };

    PANEL_HANDLE.with(|cell| {
        let mut slot = cell.borrow_mut();
        let should_open = match slot.take() {
            Some(handle) => {
                // 窗口若已被系统自动关闭，update 会报错 → 走重新打开
                let gone = handle
                    .update(cx, |_root, window, _cx| window.remove_window())
                    .is_err();
                if !gone {
                    ui::release_view_resources();
                }
                gone
            }
            None => true,
        };
        if should_open {
            // 根视图背景透明：gpui-component 的根插件会把整窗铺满不透明主题底色，
            // 盖住毛玻璃层与面板底色，透明度因此不可见；这里用 Root 自身的样式覆盖它
            let mut built = None;
            match cx.open_window(options, |window, cx| {
                let view = cx.new(|cx| PanelView::new(window, cx, target));
                built = Some(view.clone());
                cx.new(|cx| {
                    let mut root = gpui_kit::base::Root::new(view, window, cx);
                    *root.style() = gpui_kit::StyleRefinement::default().bg(gpui_kit::transparent_black());
                    root
                })
            }) {
                Ok(handle) => {
                    *slot = Some(handle.into());
                    PANEL_VIEW.with(|c| *c.borrow_mut() = built);
                }
                Err(e) => eprintln!("[statbar] 打开面板失败: {e}"),
            }
        }
    });
}

/// 关闭面板（后续通过窗口失焦或 Esc 实现）
#[allow(dead_code)]
pub fn close_panel(cx: &mut App) {
    if let Some(handle) = panel_handle() {
        let _ = handle.update(cx, |_, window, _| window.remove_window());
        PANEL_HANDLE.with(|c| *c.borrow_mut() = None);
        PANEL_VIEW.with(|c| *c.borrow_mut() = None);
        ui::release_view_resources();
    }
}

/// 面板失焦即收起（点面板外任何位置、切换应用）。
/// 点击状态栏/托盘图标时由图标的 toggle 负责收起，这里跳过，避免先关掉又被重新打开
pub fn dismiss_on_deactivate(window: &mut Window) {
    #[cfg(target_os = "macos")]
    {
        if window.is_window_active() || status_item::pointer_on_button() {
            return;
        }
    }
    #[cfg(target_os = "windows")]
    {
        if window.is_window_active() {
            return;
        }
        // 记录失焦时刻：托盘点击会先让面板失焦，随后的 Toggle 据此豁免重开
        tray::note_deactivation();
    }
    window.remove_window();
    PANEL_HANDLE.with(|c| *c.borrow_mut() = None);
    ui::release_view_resources();
}

/// 调整面板窗口高度。
/// macOS：resize 锚定左上角，顶边保持在菜单栏下方，直接 resize 即可；
/// Windows：面板锚在任务栏上方，resize 锚定左上会让底边扎进任务栏——
/// 底边保持原位（向上生长），经 HWND 用 SetWindowPos 同时设位置与尺寸。
pub fn set_panel_frame(window: &mut Window, h: f32) {
    #[cfg(target_os = "macos")]
    {
        window.resize(size(px(PANEL_W), px(h)));
    }
    #[cfg(target_os = "windows")]
    {
        set_panel_frame_win(window, h);
    }
}

/// Windows 高度联动：底边保持原位，窗口向上生长。
/// 不能调 window.resize——它是异步 SetWindowPos 且锚定旧原点，会与我们
/// 的移动互相覆盖。这里一次性 SetWindowPos 设 (x, y, w, h)，gpui 经
/// WM_WINDOWPOSCHANGED / WM_SIZE 感知变化并同步内部状态。
///
/// 关键补偿：gpui 窗口客户区比外层窗口矩形小一圈（不可见 resize 边框，
/// 见 gpui 的 WindowBorderOffset / calculate_window_rect）。目标必须换算成
/// **外层矩形**：先量出当前「客户区屏幕矩形 − 外层矩形」的边框宽度再外扩，
/// 否则客户区会比目标矮十几像素，视图底部被裁（实测踩过）。
#[cfg(target_os = "windows")]
fn set_panel_frame_win(window: &mut Window, h: f32) {
    use windows::Win32::Foundation::{HWND, POINT, RECT};
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClientRect, GetWindowRect, SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER,
    };

    let cur = window.bounds();
    // 新顶边 = 原底边 − 新高度（底边不动）
    let y = cur.origin.y.as_f32() + cur.size.height.as_f32() - h;
    let x = cur.origin.x.as_f32();
    let scale = window.scale_factor();
    let scale = if scale > 0.0 { scale } else { 1.0 };

    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(h32) = handle.as_raw() else {
        return;
    };
    let hwnd = HWND(h32.hwnd.get() as *mut core::ffi::c_void);
    // SAFETY: hwnd 来自 gpui 的合法 Win32 窗口句柄；RECT/POINT 均为栈上出参
    unsafe {
        let mut outer = RECT::default();
        let _ = GetWindowRect(hwnd, &mut outer);
        let mut client = RECT::default();
        let _ = GetClientRect(hwnd, &mut client);
        let mut client_screen = POINT::default();
        let _ = ClientToScreen(hwnd, &mut client_screen);

        // 当前边框宽度（外层矩形 − 客户区屏幕矩形，物理像素）
        let border_l = client_screen.x - outer.left;
        let border_t = client_screen.y - outer.top;
        let border_r = outer.right - (client_screen.x + client.right);
        let border_b = outer.bottom - (client_screen.y + client.bottom);

        // 目标客户区（逻辑 → 物理像素）
        let client_l = (x * scale).round() as i32;
        let client_t = (y * scale).round() as i32;
        let client_w = (PANEL_W * scale).round() as i32;
        let client_h = (h * scale).round() as i32;

        let _ = SetWindowPos(
            hwnd,
            None,
            client_l - border_l,
            client_t - border_t,
            client_w + border_l + border_r,
            client_h + border_t + border_b,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// 同步毛玻璃层透明度（macOS：模糊层是 NSVisualEffectView，按视图树查找并设 alphaValue；
/// Windows：DWM Acrylic 的渐变 tint alpha）
pub fn sync_glass_alpha(window: &mut Window, alpha: f32) {
    #[cfg(target_os = "macos")]
    {
        sync_glass_alpha_mac(window, alpha);
    }
    #[cfg(target_os = "windows")]
    {
        sync_glass_alpha_win(window, alpha);
    }
}

/// macOS：gpui 的 Blurred 窗口背景会在 content view 底层插入
/// NSVisualEffectView（UnderWindowBackground 材质），该模糊层自身 alphaValue 恒为 1、
/// 近乎不透明——只调内容层 alpha 只是换色调、透不过去。这里把滑条透明度映射为
/// 模糊层 alphaValue：滑条 30%（下限）时模糊层完全透明、桌面清晰透出，
/// 100% 时全强度毛玻璃；内容层 tint 仍按 alpha 混色，整体透明度随滑条线性可感。
#[cfg(target_os = "macos")]
fn sync_glass_alpha_mac(window: &mut Window, alpha: f32) {
    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::AppKit(h) = handle.as_raw() else {
        return;
    };
    // 磨砂强度：alpha 下限 0.3 → 0（无磨砂），1.0 → 1（全磨砂）
    let frost = ((alpha - 0.3) / 0.7).clamp(0.0, 1.0) as f64;
    // SAFETY: 主线程访问 AppKit 视图树；ns_view 是 gpui 的渲染视图（VIEW_CLASS），
    // 毛玻璃视图是它的同层兄弟节点——必须从父视图（窗口 contentView）开始向下找
    unsafe {
        let native_view: &NSView = &*(h.ns_view.as_ptr().cast::<NSView>());
        // Retained 先绑定再借用（临时值不能跨语句存活）
        let parent = native_view.superview();
        let start: &NSView = parent.as_deref().unwrap_or(native_view);
        set_effect_alpha(start, frost);
    }
}

/// 递归查找毛玻璃视图（NSVisualEffectView 及 gpui 的 BlurredView 子类）并设置透明度
#[cfg(target_os = "macos")]
unsafe fn set_effect_alpha(view: &NSView, alpha: f64) {
    if view.isKindOfClass(NSVisualEffectView::class()) {
        // 仅在数值变化时写入并记日志（render 每 2s 调用一次，避免刷屏）
        if (view.alphaValue() - alpha).abs() > 0.001 {
            view.setAlphaValue(alpha);
            eprintln!("[statbar] 毛玻璃层磨砂强度 → {:.2}", alpha);
        }
        return;
    }
    for sub in view.subviews().iter() {
        set_effect_alpha(&sub, alpha);
    }
}

/// Windows：gpui 的 Blurred 在窗口创建时已启用 Acrylic（AccentPolicy state=4），
/// 这里把滑条透明度映射为 acrylic 渐变 tint 的 alpha——与 macOS 相同的 frost 公式
/// （滑条 30% 下限 = 无磨砂全透明，100% = 全强度毛玻璃）。仅数值变化时写入。
#[cfg(target_os = "windows")]
fn sync_glass_alpha_win(window: &mut Window, alpha: f32) {
    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(h) = handle.as_raw() else {
        return;
    };
    let hwnd = h.hwnd.get() as isize as *mut core::ffi::c_void;

    // 磨砂强度：alpha 下限 0.3 → 0（无磨砂），1.0 → 1（全磨砂）
    let frost = ((alpha - 0.3) / 0.7).clamp(0.0, 1.0) as f64;
    // render 每 2s 调用一次，仅在数值变化时写入
    static LAST_FROST: std::sync::Mutex<Option<f64>> = std::sync::Mutex::new(None);
    {
        let mut last = LAST_FROST.lock().unwrap();
        if *last == Some(frost) {
            return;
        }
        *last = Some(frost);
    }
    let ok = unsafe { set_acrylic_gradient(hwnd, frost) };
    if !ok {
        // 系统策略拒绝等场景：毛玻璃退化为 gpui 创建时的默认 Acrylic，只提示一次
        use std::sync::atomic::{AtomicBool, Ordering};
        static WARNED: AtomicBool = AtomicBool::new(false);
        if !WARNED.swap(true, Ordering::SeqCst) {
            eprintln!("[statbar] SetWindowCompositionAttribute 设置失败，毛玻璃强度不可调");
        }
    }
}

/// SetWindowCompositionAttribute 未收录进 windows crate 绑定（undocumented API），
/// extern shim 声明——同 CGBitmapContextCreate 的处理
#[cfg(target_os = "windows")]
#[repr(C)]
struct AccentPolicy {
    accent_state: u32,
    accent_flags: u32,
    gradient_color: u32,
    animation_id: u32,
}

#[cfg(target_os = "windows")]
#[repr(C)]
struct WindowCompositionAttribData {
    attrib: u32, // WCA_ACCENT_POLICY
    data: *mut AccentPolicy,
    size_of_data: usize,
}

/// SetWindowCompositionAttribute 是未文档化 API，不在 user32.lib 导入库内——
/// 运行时 LoadLibrary + GetProcAddress 动态解析（与 macOS 侧 IOKit shim 同类处理）
#[cfg(target_os = "windows")]
type SetWindowCompositionAttributeFn = unsafe extern "system" fn(
    hwnd: *mut core::ffi::c_void,
    data: *mut WindowCompositionAttribData,
) -> i32;

/// 动态解析 SetWindowCompositionAttribute（结果缓存，失败返回 None）
#[cfg(target_os = "windows")]
fn resolve_set_window_composition_attribute() -> Option<SetWindowCompositionAttributeFn> {
    use std::sync::OnceLock;

    use windows::core::{PCSTR, w};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    static RESOLVED: OnceLock<Option<SetWindowCompositionAttributeFn>> = OnceLock::new();
    *RESOLVED.get_or_init(|| unsafe {
        let user32 = LoadLibraryW(w!("user32.dll")).unwrap_or_default();
        if user32.is_invalid() {
            return None;
        }
        let name = PCSTR::from_raw(c"SetWindowCompositionAttribute".as_ptr().cast());
        GetProcAddress(user32, name).map(|p| std::mem::transmute::<_, SetWindowCompositionAttributeFn>(p))
    })
}

/// 重设 Acrylic：渐变 tint = 中性深灰 + alpha=frost（ARGB 打包）
/// SAFETY: hwnd 来自 gpui 的合法 Win32 窗口句柄；policy 在栈上存活到调用结束
#[cfg(target_os = "windows")]
unsafe fn set_acrylic_gradient(hwnd: *mut core::ffi::c_void, frost: f64) -> bool {
    let Some(set_attr) = resolve_set_window_composition_attribute() else {
        return false;
    };
    let tint_alpha = (frost * 255.0).round() as u32;
    let mut policy = AccentPolicy {
        accent_state: 4, // ACCENT_ENABLE_ACRYLICBLURBEHIND
        accent_flags: 2,
        gradient_color: (tint_alpha << 24) | 0x202020,
        animation_id: 0,
    };
    let mut data = WindowCompositionAttribData {
        attrib: 19, // WCA_ACCENT_POLICY
        data: &mut policy as *mut AccentPolicy,
        size_of_data: std::mem::size_of::<AccentPolicy>(),
    };
    set_attr(hwnd, &mut data) != 0
}

/// macOS：以状态栏按钮为锚点计算面板位置（gpui 坐标系原点在左上）
#[cfg(target_os = "macos")]
fn panel_bounds(_cx: &mut App, target_h: f32) -> Bounds<Pixels> {
    let mtm = MainThreadMarker::new().expect("main thread");

    status_item::with_status_button(|button| {
        let Some(button) = button else {
            return fallback_bounds(mtm, target_h);
        };
        let Some(window) = button.window() else {
            return fallback_bounds(mtm, target_h);
        };
        // 按钮所在屏幕的全局 frame（AppKit 左下原点）
        let Some(screen_frame) = window.screen().map(|s| s.frame()) else {
            return fallback_bounds(mtm, target_h);
        };
        let f: NSRect = window.frame();

        // 状态栏窗口在布局完成前会报告退化 frame（如 122x0）——此时退回屏幕右上角
        if f.size.height < 4.0 {
            eprintln!("[statbar] 状态栏窗口 frame 退化（{f:?}），使用右上角回退");
            return fallback_bounds(mtm, target_h);
        }

        // x：多屏时屏幕本地坐标 ≠ 全局坐标，x 限制在按钮所在屏幕的全局水平范围内
        let x = ((f.origin.x + f.size.width) as f32 - PANEL_W)
            .max((screen_frame.origin.x + 8.0) as f32)
            .min((screen_frame.origin.x + screen_frame.size.width - PANEL_W as f64 - 8.0) as f32);
        // y：AppKit（左下原点）→ CG/gpui（左上原点）换算，参照主屏高度（坐标系原点所在屏）
        let primary_h = primary_screen_height(mtm).unwrap_or(screen_frame.size.height);
        let y_top = primary_h - f.origin.y - f.size.height;
        eprintln!(
            "[statbar] 按钮窗口 frame=({:.0},{:.0},{:.0}x{:.0}) 屏=({:.0},{:.0} {:.0}x{:.0}) → 面板 ({:.0},{:.0})",
            f.origin.x, f.origin.y, f.size.width, f.size.height,
            screen_frame.origin.x, screen_frame.origin.y,
            screen_frame.size.width, screen_frame.size.height, x, y_top
        );
        Bounds {
            origin: point(px(x), px(y_top as f32 + 4.0)),
            size: size(px(PANEL_W), px(target_h)),
        }
    })
}

/// Windows：以托盘图标矩形为锚点计算面板位置。
/// 托盘事件携带的矩形是屏幕物理像素，而 gpui 的显示器边界是逻辑像素——
/// 用图标所在监视器的 DPI 换算成逻辑像素后再定位；Win32 全局屏幕坐标
/// 原点已在左上，无需坐标系换算。
#[cfg(target_os = "windows")]
fn panel_bounds(cx: &mut App, target_h: f32) -> Bounds<Pixels> {
    let Some((px_x, px_y, px_w, px_h)) = tray::last_icon_rect() else {
        return fallback_bounds_win(cx, target_h);
    };
    let center = (px_x + px_w / 2.0, px_y + px_h / 2.0);
    let scale = dpi_scale_at(center.0, center.1);
    // 物理 → 逻辑像素
    let (ix, iy, iw, ih) = (
        (px_x / scale) as f32,
        (px_y / scale) as f32,
        (px_w / scale) as f32,
        (px_h / scale) as f32,
    );
    // 图标中心落在哪块显示器（逻辑坐标）；找不到回退主显示器
    let (cx_l, cy_l) = (ix + iw / 2.0, iy + ih / 2.0);
    let disp = cx
        .displays()
        .into_iter()
        .find(|d| {
            let b = d.bounds();
            let (bx, by) = (b.origin.x.as_f32(), b.origin.y.as_f32());
            let (bw, bh) = (b.size.width.as_f32(), b.size.height.as_f32());
            cx_l >= bx && cx_l < bx + bw && cy_l >= by && cy_l < by + bh
        })
        .or_else(|| cx.primary_display());
    let Some(disp) = disp else {
        return fallback_bounds_win(cx, target_h);
    };
    // 工作区（排除任务栏）
    let vis = disp.visible_bounds();
    let (vx, vy) = (vis.origin.x.as_f32(), vis.origin.y.as_f32());
    let (vw, vh) = (vis.size.width.as_f32(), vis.size.height.as_f32());
    let x = (cx_l - PANEL_W / 2.0)
        .max(vx + 8.0)
        .min((vx + vw - PANEL_W - 8.0).max(vx + 8.0));
    // 任务栏在顶部（图标贴工作区上缘）→ 面板往下排；常见底部任务栏 → 面板往上排
    let y = if iy <= vy + 2.0 {
        vy + ih + 6.0
    } else {
        vy + vh - target_h - 6.0
    };
    eprintln!(
        "[statbar] 托盘图标 rect=({ix:.0},{iy:.0} {iw:.0}x{ih:.0}) 缩放={scale:.2} 工作区=({vx:.0},{vy:.0} {vw:.0}x{vh:.0}) → 面板 ({x:.0},{y:.0})"
    );
    Bounds {
        origin: point(px(x), px(y)),
        size: size(px(PANEL_W), px(target_h)),
    }
}

/// 某屏幕物理坐标处的 DPI 缩放比（物理 px / 逻辑 px）。
/// gpui 的 PlatformDisplay 不暴露缩放比，这里直接查 Win32：
/// MonitorFromPoint + GetDpiForMonitor（有效 DPI / 96）。
#[cfg(target_os = "windows")]
fn dpi_scale_at(phys_x: f64, phys_y: f64) -> f64 {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONEAREST};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    unsafe {
        let pt = POINT {
            x: phys_x.round() as i32,
            y: phys_y.round() as i32,
        };
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let (mut dpi_x, mut dpi_y) = (0u32, 0u32);
        if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok() && dpi_x > 0 {
            dpi_x as f64 / 96.0
        } else {
            1.0
        }
    }
}

/// Windows 回退位置：主显示器工作区右下角（常见底部任务栏的正上方）
#[cfg(target_os = "windows")]
fn fallback_bounds_win(cx: &mut App, target_h: f32) -> Bounds<Pixels> {
    let Some(disp) = cx.primary_display() else {
        return Bounds {
            origin: point(px(0.0), px(0.0)),
            size: size(px(PANEL_W), px(target_h)),
        };
    };
    let vis = disp.visible_bounds();
    let x = vis.origin.x.as_f32() + vis.size.width.as_f32() - PANEL_W - 8.0;
    let y = vis.origin.y.as_f32() + vis.size.height.as_f32() - target_h - 8.0;
    Bounds {
        origin: point(px(x), px(y)),
        size: size(px(PANEL_W), px(target_h)),
    }
}

/// 主屏高度：AppKit 全局坐标系的原点所在屏（frame 原点为 (0,0)）
#[cfg(target_os = "macos")]
fn primary_screen_height(mtm: MainThreadMarker) -> Option<f64> {
    NSScreen::screens(mtm)
        .iter()
        .find(|s| s.frame().origin.x == 0.0 && s.frame().origin.y == 0.0)
        .map(|s| s.frame().size.height)
}

/// 回退位置：主屏右上角、紧贴状态栏下方
#[cfg(target_os = "macos")]
fn fallback_bounds(mtm: MainThreadMarker, target_h: f32) -> Bounds<Pixels> {
    let frame = primary_screen_frame(mtm)
        .or_else(|| NSScreen::mainScreen(mtm).map(|s| s.frame()));
    let (scr_x, scr_w) = frame
        .map(|f| (f.origin.x, f.size.width))
        .unwrap_or((0.0, 1440.0));
    Bounds {
        origin: point(px((scr_x + scr_w - PANEL_W as f64 - 8.0) as f32), px(4.0)),
        size: size(px(PANEL_W), px(target_h)),
    }
}

/// 主屏 frame（AppKit 全局坐标系的原点所在屏）
#[cfg(target_os = "macos")]
fn primary_screen_frame(mtm: MainThreadMarker) -> Option<NSRect> {
    NSScreen::screens(mtm)
        .iter()
        .find(|s| s.frame().origin.x == 0.0 && s.frame().origin.y == 0.0)
        .map(|s| s.frame())
}

/// 调试/测试：延迟打开面板并可选切换到指定视图
pub fn debug_open(cx: &mut App, view: Option<View>) {
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(Duration::from_millis(500))
            .await;
        let _ = cx.update(|app| {
            toggle_panel(app);
            if let Some(target) = view {
                if let Some(handle) = panel_handle() {
                    let _ = handle.update(app, |_, window, _| {
                        set_panel_frame(window, view_h(&target));
                    });
                }
                if let Some(v) = panel_view() {
                    v.update(app, |vv, _cx| vv.apply_view(target));
                }
            }
        });
    })
    .detach();
}
