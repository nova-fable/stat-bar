//! 菜单栏状态项：组合图标绘制（CoreGraphics + CoreText）、点击桥接、采样定时器。

use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Mutex;
use std::time::Instant;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, Sel};
use objc2::{define_class, msg_send, sel, AnyThread, MainThreadMarker};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSCellImagePosition, NSEvent, NSEventMask,
    NSEventModifierFlags, NSEventType, NSFont, NSFontWeightRegular, NSImage, NSMenu, NSMenuItem,
    NSStatusBar, NSStatusBarButton, NSStatusItem,
};
use objc2_core_foundation::{CFAttributedString, CFRetained};
use objc2_core_graphics::{CGBitmapContextCreateImage, CGColorSpace, CGContext, CGLineCap};
use objc2_core_text::CTLine;
use objc2_foundation::{
    NSMutableAttributedString, NSPoint, NSRange, NSRect, NSSize, NSString, NSTimer,
};

use crate::app::PanelCmd;
use crate::fmt::fmt_speed;
use crate::i18n::tr;
use crate::prefs::{self, StatusItems, StatusKind};
use crate::sampler;
use crate::ui::{Resource, View};

/// NSVariableStatusItemLength：宽度随内容自适应
const VARIABLE_STATUS_ITEM_LENGTH: f64 = -1.0;

thread_local! {
    static STATUS_BUTTON: RefCell<Option<Retained<NSStatusBarButton>>> = const { RefCell::new(None) };
    /// NSStatusBar 不保留 status item 的强引用——必须自己长期持有，否则 item 立即从菜单栏消失
    static STATUS_ITEM: RefCell<Option<Retained<NSStatusItem>>> = const { RefCell::new(None) };
    /// 按钮 target 是 AppKit 的弱引用，需与状态栏同生命周期持有（替代 mem::forget 泄漏）
    static CLICK_TARGET: RefCell<Option<Retained<ClickTarget>>> = const { RefCell::new(None) };
    /// 菜单栏文字字体缓存（等宽数字 8.5pt @2x → 17px）
    static STATUS_FONT: RefCell<Option<Retained<NSFont>>> = const { RefCell::new(None) };
    /// 位图上下文色彩空间缓存
    static BITMAP_SPACE: RefCell<Option<CFRetained<CGColorSpace>>> = const { RefCell::new(None) };
    /// 位图像素缓冲复用（按最大宽度增长、每 tick 只清零可见区域）
    static BITMAP_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// 上次设置的 tooltip 文案（相同则跳过 setToolTip）
    static LAST_TOOLTIP: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// 取缓存的菜单栏字体（首次创建后复用，避免每 2s 重建字体对象）
fn cached_font() -> Retained<NSFont> {
    STATUS_FONT.with(|cell| {
        let mut slot = cell.borrow_mut();
        slot.get_or_insert_with(|| unsafe {
            NSFont::monospacedDigitSystemFontOfSize_weight(17.0, NSFontWeightRegular)
        })
        .clone()
    })
}

/// 取缓存的 DeviceRGB 色彩空间
fn cached_bitmap_space() -> Option<CFRetained<CGColorSpace>> {
    BITMAP_SPACE.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = CGColorSpace::new_device_rgb();
        }
        slot.clone()
    })
}

/// 点击事件通道：AppKit 回调发、GPUI 前台任务收。空闲时零唤醒。
static CLICK_TX: Mutex<Option<async_channel::Sender<PanelCmd>>> = Mutex::new(None);

/// 注册点击事件通道（main 装配时调用一次）
pub fn set_click_channel(tx: async_channel::Sender<PanelCmd>) {
    *CLICK_TX.lock().unwrap() = Some(tx);
}

/// 访问状态栏按钮（app 定位面板用）
pub(crate) fn with_status_button<R>(f: impl FnOnce(Option<&NSStatusBarButton>) -> R) -> R {
    STATUS_BUTTON.with(|cell| f(cell.borrow().as_deref()))
}

/// 鼠标是否位于状态栏按钮的屏幕范围内
pub(crate) fn pointer_on_button() -> bool {
    with_status_button(|button| {
        let Some(button) = button else { return false };
        let Some(window) = button.window() else {
            return false;
        };
        let r = window.convertRectToScreen(button.convertRect_toView(button.bounds(), None));
        let p = NSEvent::mouseLocation();
        p.x >= r.origin.x
            && p.x <= r.origin.x + r.size.width
            && p.y >= r.origin.y
            && p.y <= r.origin.y + r.size.height
    })
}

fn send_cmd(cmd: PanelCmd) {
    if let Some(tx) = CLICK_TX.lock().unwrap().as_ref() {
        let _ = tx.try_send(cmd);
    }
}

define_class!(
    /// 接收状态栏按钮 action 的空 ObjC 对象：左键发 toggle，右键 / control-click 弹菜单。
    #[unsafe(super(NSObject))]
    #[name = "StatBarClickTarget"]
    struct ClickTarget;

    impl ClickTarget {
        #[unsafe(method(toggle))]
        fn toggle(&self) {
            if is_context_click() {
                show_context_menu();
            } else {
                send_cmd(PanelCmd::Toggle);
            }
        }

        #[unsafe(method(menuTogglePanel))]
        fn menu_toggle_panel(&self) {
            send_cmd(PanelCmd::Toggle);
        }

        #[unsafe(method(menuOpenCpu))]
        fn menu_open_cpu(&self) {
            send_cmd(PanelCmd::Open(View::Detail(Resource::Cpu)));
        }

        #[unsafe(method(menuOpenMem))]
        fn menu_open_mem(&self) {
            send_cmd(PanelCmd::Open(View::Detail(Resource::Memory)));
        }

        #[unsafe(method(menuOpenNet))]
        fn menu_open_net(&self) {
            send_cmd(PanelCmd::Open(View::Detail(Resource::Network)));
        }

        #[unsafe(method(menuOpenDisk))]
        fn menu_open_disk(&self) {
            send_cmd(PanelCmd::Open(View::Detail(Resource::Disk)));
        }

        #[unsafe(method(menuOpenSettings))]
        fn menu_open_settings(&self) {
            send_cmd(PanelCmd::Open(View::Settings));
        }

        #[unsafe(method(menuQuit))]
        fn menu_quit(&self) {
            send_cmd(PanelCmd::Quit);
        }
    }
);

impl ClickTarget {
    fn new() -> Retained<Self> {
        unsafe { msg_send![Self::alloc(), init] }
    }
}

/// 当前 action 是否由右键或 control-click 触发（左键保持 toggle 面板）
fn is_context_click() -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    let Some(event) = NSApplication::sharedApplication(mtm).currentEvent() else {
        return false;
    };
    let ty = event.r#type();
    ty == NSEventType::RightMouseUp
        || ty == NSEventType::RightMouseDown
        || (ty == NSEventType::LeftMouseUp
            && event
                .modifierFlags()
                .contains(NSEventModifierFlags::Control))
}

/// 右键菜单：每次弹出前按当前语言重建（切换语言后即时生效）
fn show_context_menu() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some(target) = CLICK_TARGET.with(|cell| cell.borrow().clone()) else {
        return;
    };
    let menu = NSMenu::new(mtm);
    menu.setAutoenablesItems(false);
    let add = |title: &str, action: Sel| {
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str(title),
                Some(action),
                &NSString::from_str(""),
            )
        };
        item.setEnabled(true);
        // SAFETY: target 由 thread_local CLICK_TARGET 长期持有，菜单期间存活
        unsafe { item.setTarget(Some(&*target)) };
        menu.addItem(&item);
    };
    add(
        tr("显示/隐藏面板", "Show / Hide Panel"),
        sel!(menuTogglePanel),
    );
    add(tr("CPU 详情", "CPU details"), sel!(menuOpenCpu));
    add(tr("内存详情", "Memory details"), sel!(menuOpenMem));
    add(tr("网络详情", "Network details"), sel!(menuOpenNet));
    add(tr("磁盘详情", "Disk details"), sel!(menuOpenDisk));
    add(tr("设置", "Settings"), sel!(menuOpenSettings));
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    add(tr("退出", "Quit"), sel!(menuQuit));
    // inView = nil 时 location 为屏幕坐标（左下原点），鼠标位置就是当前点击处
    let location = NSEvent::mouseLocation();
    menu.popUpMenuPositioningItem_atLocation_inView(None, location, None);
}

/// 经典 CGBitmapContextCreate 不在这版 objc2 绑定里（只有 Adaptive 变体），
/// 直接声明 C 符号——CoreGraphics 一直导出它。
pub(crate) mod cg_shim {
    use std::ffi::c_void;
    extern "C" {
        pub fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: *const c_void,
            bitmap_info: u32,
        ) -> *mut c_void;
    }
}

/// 菜单栏整条图标：按设置勾选的显示项从左到右拼装（CPU 趋势 / 内存条 / 网速 / 磁盘 IO）。
/// 全部黑色绘制 + setTemplate(true)，由系统按菜单栏深浅色着色。
fn status_item_image(
    cpu: &[f32],
    snap: &sampler::Snapshot,
    items: StatusItems,
) -> Option<Retained<NSImage>> {
    const H: usize = 44; // 22pt @2x
    const CPU_W: f64 = 48.0; // 24pt @2x
    const BAR_W: f64 = 10.0; // 内存条宽 5pt
    const GAP: f64 = 8.0; // 段间距 4pt
    const PAD: f64 = 2.0;

    unsafe {
        // 文本项：等宽数字 8.5pt @2x → 17px（字体与色彩空间缓存复用）
        let font = cached_font();
        let font_any: &AnyObject = &*(Retained::as_ptr(&font) as *const AnyObject);
        let font_key = NSString::from_str("NSFont");
        let make_line = |text: &str| {
            let a = NSMutableAttributedString::initWithString(
                NSMutableAttributedString::alloc(),
                &NSString::from_str(text),
            );
            a.addAttribute_value_range(
                &font_key,
                font_any,
                NSRange {
                    location: 0,
                    // NSRange 用 UTF-16 编码单元计数（中文/emoji 下也正确）
                    length: text.encode_utf16().count(),
                },
            );
            // NSAttributedString → CFAttributedString（toll-free 桥接）
            let cf = &*(Retained::as_ptr(&a) as *const CFAttributedString);
            let line = CTLine::with_attributed_string(cf);
            // typographic_bounds 返回行宽（macOS 27 无 CTLineGetWidth）
            let w = line.typographic_bounds(
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            (line, w, a)
        };
        // 两行堆叠：上行 / 下行各自一条 CTLine（属性串随之保活）。
        // 只有对应显示项启用时才构造属性串与 CTLine，避免每 tick 无谓的 4 条文本排版
        let stacked = |top: &str, bottom: &str| {
            let t = make_line(top);
            let b = make_line(bottom);
            (t, b)
        };
        // 顺序约定：网速上行(tx)/下行(rx) 在上→下；磁盘读(read)/写(write) 在上→下
        let net = items
            .has(StatusKind::Net)
            .then(|| stacked(&fmt_speed(snap.tx), &fmt_speed(snap.rx)));
        let disk = items
            .has(StatusKind::Disk)
            .then(|| stacked(&fmt_speed(snap.disk_read), &fmt_speed(snap.disk_write)));
        let net_w = net.as_ref().map_or(0.0, |n| n.0 .1.max(n.1 .1).ceil());
        let disk_w = disk.as_ref().map_or(0.0, |d| d.0 .1.max(d.1 .1).ceil());
        // 百分比文字项：与图形项同一字体，宽度按实际文本排版结果测量
        let cpu_text = items
            .has(StatusKind::CpuText)
            .then(|| make_line(&format!("CPU {:.0}%", snap.cpu)));
        let mem_text = items
            .has(StatusKind::MemText)
            .then(|| make_line(&format!("{} {:.0}%", tr("内存", "MEM"), snap.mem_pct)));
        let cpu_text_w = cpu_text.as_ref().map_or(0.0, |t| t.1.ceil());
        let mem_text_w = mem_text.as_ref().map_or(0.0, |t| t.1.ceil());
        let width_of = |k: StatusKind| match k {
            StatusKind::Cpu => CPU_W,
            StatusKind::Mem => BAR_W,
            StatusKind::Net => net_w,
            StatusKind::Disk => disk_w,
            StatusKind::CpuText => cpu_text_w,
            StatusKind::MemText => mem_text_w,
        };

        let mut placed = Vec::new();
        let mut x = PAD;
        for k in items.enabled() {
            placed.push((k, x));
            x += width_of(k) + GAP;
        }
        let total_w = (x - GAP + PAD).ceil() as usize;
        let need = total_w * H * 4;

        let space = cached_bitmap_space()?;
        // 位图缓冲复用：长度不足才扩容，其余情况只清零本帧用到的区域
        BITMAP_BUF.with(|cell| {
            let mut buf = cell.borrow_mut();
            if buf.len() < need {
                buf.resize(need, 0);
            } else {
                buf[..need].fill(0);
            }
            let ctx_ptr = cg_shim::CGBitmapContextCreate(
                buf.as_mut_ptr() as *mut c_void,
                total_w,
                H,
                8,
                total_w * 4,
                &*space as *const CGColorSpace as *const c_void,
                1, // kCGImageAlphaPremultipliedLast
            );
            let ctx_ptr = NonNull::new(ctx_ptr.cast::<CGContext>())?;
            // SAFETY: CGBitmapContextCreate 返回 +1 引用；CFRetained 接管所有权，
            // 所有返回路径（含 ?）都在 Drop 时释放上下文，避免每 tick 泄漏
            let ctx_owned = CFRetained::from_raw(ctx_ptr);
            let ctx = &*ctx_owned;
            CGContext::set_line_cap(Some(ctx), CGLineCap::Round);

            for (k, x) in placed {
                match k {
                    StatusKind::Cpu => draw_cpu_trend(ctx, cpu, x, CPU_W),
                    StatusKind::Mem => draw_mem_bar(ctx, snap, x, BAR_W),
                    StatusKind::Net => {
                        if let Some(net) = &net {
                            draw_stacked(
                                ctx,
                                (&*net.0 .0, net.0 .1),
                                (&*net.1 .0, net.1 .1),
                                x,
                                net_w,
                            );
                        }
                    }
                    StatusKind::Disk => {
                        if let Some(disk) = &disk {
                            draw_stacked(
                                ctx,
                                (&*disk.0 .0, disk.0 .1),
                                (&*disk.1 .0, disk.1 .1),
                                x,
                                disk_w,
                            );
                        }
                    }
                    StatusKind::CpuText => {
                        if let Some(t) = &cpu_text {
                            draw_single(ctx, (&*t.0, t.1), x, cpu_text_w);
                        }
                    }
                    StatusKind::MemText => {
                        if let Some(t) = &mem_text {
                            draw_single(ctx, (&*t.0, t.1), x, mem_text_w);
                        }
                    }
                }
            }

            // CGBitmapContextCreateImage 返回 +1 引用的 CGImage，由 CFRetained 独立持有
            // （与上下文所有权互不影响，避免 double free）
            let img_retained = CGBitmapContextCreateImage(Some(ctx))?;
            let cg_img = &*img_retained;
            let image = NSImage::initWithCGImage_size(
                NSImage::alloc(),
                cg_img,
                NSSize {
                    width: total_w as f64 / 2.0,
                    height: H as f64 / 2.0,
                },
            );
            image.setTemplate(true);
            // 上下文先于缓冲借用结束释放
            drop(ctx_owned);
            drop(img_retained);
            Some(image)
        })
    }
}

/// CPU 迷你趋势：外框 + 1pt 细线（与内存条/网速视觉对齐）
fn draw_cpu_trend(ctx: &CGContext, cpu: &[f32], x0: f64, w: f64) {
    let (top, bottom) = (36.0, 8.0);
    let n = cpu.len() as f64;
    let step = (w - 4.0) / (n - 1.0).max(1.0);
    let y_of = |v: f32| bottom + (v as f64 / 100.0).clamp(0.0, 1.0) * (top - bottom);
    {
        CGContext::set_rgb_stroke_color(Some(ctx), 0.0, 0.0, 0.0, 0.4);
        CGContext::set_line_width(Some(ctx), 2.0);
        CGContext::add_rect(
            Some(ctx),
            NSRect {
                origin: NSPoint { x: x0, y: bottom },
                size: NSSize {
                    width: w - 2.0,
                    height: top - bottom,
                },
            },
        );
        CGContext::stroke_path(Some(ctx));
        CGContext::set_rgb_stroke_color(Some(ctx), 0.0, 0.0, 0.0, 1.0);
        for (i, v) in cpu.iter().enumerate() {
            let x = x0 + step * i as f64;
            if i == 0 {
                CGContext::move_to_point(Some(ctx), x, y_of(*v));
            } else {
                CGContext::add_line_to_point(Some(ctx), x, y_of(*v));
            }
        }
        CGContext::stroke_path(Some(ctx));
    }
}

/// 内存纵向比例堆叠条（自下而上 可用/联动/活跃/已压缩），段间 2px 留缝
fn draw_mem_bar(ctx: &CGContext, snap: &sampler::Snapshot, x: f64, w: f64) {
    let bar_y = 6.0;
    let bar_h = 32.0;
    let usable = bar_h - 3.0 * 2.0;
    let total = snap.mem_total_gb.max(0.001);
    let segs = [
        (snap.avail_gb / total, 0.30),      // 实际可用（最浅）
        (snap.wired_gb / total, 0.95),      // 联动
        (snap.active_gb / total, 0.95),     // 活跃
        (snap.compressed_gb / total, 0.95), // 已压缩
    ];
    let mut y = bar_y;
    for (frac, alpha) in segs {
        let h = ((frac as f64).clamp(0.0, 1.0) * usable).max(1.5);
        CGContext::set_rgb_fill_color(Some(ctx), 0.0, 0.0, 0.0, alpha);
        CGContext::fill_rect(
            Some(ctx),
            NSRect {
                origin: NSPoint { x, y },
                size: NSSize {
                    width: w,
                    height: h,
                },
            },
        );
        y += h + 2.0;
    }
}

/// 两行堆叠文本：上行 `top`、下行 `bottom`，右对齐到 `x + w`
fn draw_stacked(ctx: &CGContext, top: (&CTLine, f64), bottom: (&CTLine, f64), x: f64, w: f64) {
    CGContext::set_rgb_fill_color(Some(ctx), 0.0, 0.0, 0.0, 1.0);
    CGContext::set_text_position(Some(ctx), x + w - top.1, 30.0);
    // SAFETY: ctx 是本函数调用方创建的有效位图上下文，CTLine 由同一线程的 CoreText 创建
    unsafe { top.0.draw(ctx) };
    CGContext::set_text_position(Some(ctx), x + w - bottom.1, 10.0);
    unsafe { bottom.0.draw(ctx) };
}

/// 单行文本（百分比文字项）：垂直居中基线 22，右对齐到 `x + w`
fn draw_single(ctx: &CGContext, line: (&CTLine, f64), x: f64, w: f64) {
    CGContext::set_rgb_fill_color(Some(ctx), 0.0, 0.0, 0.0, 1.0);
    CGContext::set_text_position(Some(ctx), x + w - line.1, 22.0);
    // SAFETY: ctx 是本函数调用方创建的有效位图上下文，CTLine 由同一线程的 CoreText 创建
    unsafe { line.0.draw(ctx) };
}

/// 状态栏按钮 tooltip：当前快照摘要（按显示项拼装，文字项与图形项去重；
/// 温度仅在 CPU / 磁盘详情页采样到读数时显示，读不到不显示）
fn tooltip_text(snap: &sampler::Snapshot, items: StatusItems) -> String {
    let mut parts: Vec<String> = Vec::new();
    if items.has(StatusKind::Cpu) || items.has(StatusKind::CpuText) {
        parts.push(format!("CPU {:.0}%", snap.cpu));
    }
    if items.has(StatusKind::Mem) || items.has(StatusKind::MemText) {
        parts.push(format!("{} {:.0}%", tr("内存", "Memory"), snap.mem_pct));
    }
    if items.has(StatusKind::Net) {
        // 读数顺序跨平台统一：上行(tx)在前、下行(rx)在后；磁盘读在前、写在后
        parts.push(format!("↑{} ↓{}", fmt_speed(snap.tx), fmt_speed(snap.rx)));
    }
    if items.has(StatusKind::Disk) {
        parts.push(format!(
            "{} {} {} {} {}",
            tr("磁盘", "Disk"),
            tr("读", "R"),
            fmt_speed(snap.disk_read),
            tr("写", "W"),
            fmt_speed(snap.disk_write)
        ));
    }
    let temps = crate::thermal::temps();
    if let Some(cpu) = temps.cpu {
        parts.push(format!("{} {:.0}°C", tr("CPU 温度", "CPU temp"), cpu));
    }
    if let Some(disk) = temps.disk {
        parts.push(format!("{} {:.0}°C", tr("SSD 温度", "SSD temp"), disk));
    }
    format!("StatBar  {}", parts.join(" · "))
}

/// 采样一轮后刷新菜单栏图标（采样定时器调用）
fn refresh(button: &NSStatusBarButton) {
    sampler::tick();
    paint(button);
}

/// 按当前快照与显示项重绘图标与 tooltip（不采样）
fn paint(button: &NSStatusBarButton) {
    let snap = sampler::snapshot();
    let items = prefs::status_items();
    let cpu_hist: Vec<f32> = sampler::hist().cpu.iter().copied().collect();
    if let Some(img) = status_item_image(&cpu_hist, &snap, items) {
        button.setImage(Some(&img));
        button.setImagePosition(NSCellImagePosition::ImageOnly);
    }
    let tip = tooltip_text(&snap, items);
    let changed = LAST_TOOLTIP.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.as_deref() == Some(tip.as_str()) {
            false
        } else {
            *slot = Some(tip.clone());
            true
        }
    });
    if changed {
        button.setToolTip(Some(&NSString::from_str(&tip)));
    }
}

/// 设置变更后立即重绘菜单栏（不触发采样，避免速率差分口径被打乱）
pub fn redraw() {
    with_status_button(|button| {
        if let Some(button) = button {
            paint(button);
        }
    });
}

/// 创建状态栏 item + 点击桥接 + 采样定时器（主装配调用一次）
pub fn setup(_t0: Instant) {
    let mtm = MainThreadMarker::new().expect("StatBar 必须在主线程启动");

    let app = NSApplication::sharedApplication(mtm);
    // Accessory：不在 Dock 显示图标
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let status_item: Retained<NSStatusItem> =
        NSStatusBar::systemStatusBar().statusItemWithLength(VARIABLE_STATUS_ITEM_LENGTH);
    STATUS_ITEM.with(|slot| *slot.borrow_mut() = Some(status_item.clone()));

    let button = status_item
        .button(mtm)
        .expect("状态栏 item 没有内置 button");
    // 首帧图标生成前的占位文本，ImageOnly 生效后不再显示
    button.setTitle(&NSString::from_str(" StatBar"));

    // 点击桥接：AppKit action → channel → GPUI 前台任务。
    // sendActionOn 加入 RightMouseUp，右键 / control-click 由 action 内分流弹菜单
    let target = ClickTarget::new();
    unsafe {
        button.setTarget(Some(&target));
        button.setAction(Some(sel!(toggle)));
    }
    let _ = button.sendActionOn(NSEventMask::LeftMouseUp | NSEventMask::RightMouseUp);

    // 桥接对象与按钮需长期存活（thread_local 持有，随进程/主线程释放）
    STATUS_BUTTON.with(|slot| *slot.borrow_mut() = Some(button));
    CLICK_TARGET.with(|slot| *slot.borrow_mut() = Some(target));

    // 主 runloop 定时器驱动采样（gpui 的事件循环同样泵主 runloop，NSTimer 照常触发）
    let button_for_tick = STATUS_BUTTON.with(|slot| slot.borrow().as_ref().unwrap().clone());
    // 立即采样一次：图标开门就有数据
    refresh(&button_for_tick);
    let tick = RcBlock::new(move |_timer: NonNull<NSTimer>| {
        refresh(&button_for_tick);
    });
    unsafe {
        NSTimer::scheduledTimerWithTimeInterval_repeats_block(sampler::TICK_SECS, true, &tick)
    };
}
