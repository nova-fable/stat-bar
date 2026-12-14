//! Windows 托盘：组合图标软件渲染（image crate）、点击/菜单桥接、失焦竞态记录。
//!
//! gpui 生态没有托盘能力，tray-icon crate（Win32 原生实现）是该能力的现成选择。
//! 图标语义与 macOS 菜单栏一致：上半 CPU 迷你趋势线 + 下半内存堆叠条；
//! 网速放 tooltip（Windows 托盘 16pt 见方，塞不下两行数字）。
//!
//! 线程模型：托盘在主线程创建；事件回调在托盘内部线程触发，
//! 统一经 async_channel 转发 GPUI 主线程（同 macOS 的 AppKit action 桥接）。

use std::cell::RefCell;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use image::{Rgba, RgbaImage};
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::core::GUID;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_GUID, NIF_INFO, NIIF_INFO, NIM_MODIFY, NOTIFYICONDATAW,
};

use crate::app::PanelCmd;
use crate::fmt::fmt_speed;
use crate::i18n::tr;
use crate::prefs::{self, StatusKind};
use crate::sampler;

/// 托盘图标缓冲边长（32pt @2x，由系统按 DPI 缩到托盘位图尺寸）
const ICON_PX: u32 = 64;

/// 托盘图标的固定 GUID：气泡通知按 GUID 定位图标（不依赖 tray-icon 内部的自增 uID）
const TRAY_GUID: u128 = 0x6b1e_0c4a_93d2_4f7e_8a51_c2d9_0e37_b8f4;

thread_local! {
    /// 托盘句柄长期持有：Windows 上 drop TrayIcon 会立即移除托盘图标
    /// （与 macOS 的「NSStatusBar 不保留 status item 强引用」同款陷阱）。
    /// TrayIcon 在 Windows 上非 Send（内部 Rc），只在主线程访问（setup/refresh 均在主线程）。
    static TRAY: RefCell<Option<TrayIcon>> = const { RefCell::new(None) };
}

/// 指令通道：托盘事件发、GPUI 前台任务收
static CMD_TX: Mutex<Option<async_channel::Sender<PanelCmd>>> = Mutex::new(None);

/// 最近一次托盘事件的图标矩形（屏幕物理像素 x/y/w/h），面板定位锚点
static LAST_ICON_RECT: Mutex<Option<(f64, f64, f64, f64)>> = Mutex::new(None);

/// 面板最近失焦时刻（app::dismiss_on_deactivate 记录）
static LAST_DEACTIVATE: Mutex<Option<Instant>> = Mutex::new(None);

/// 注册指令通道（main 装配时调用一次）
pub fn set_cmd_channel(tx: async_channel::Sender<PanelCmd>) {
    *CMD_TX.lock().unwrap() = Some(tx);
}

/// 面板失焦时刻记录
pub fn note_deactivation() {
    *LAST_DEACTIVATE.lock().unwrap() = Some(Instant::now());
}

/// 300ms 内刚发生失焦：本次托盘点击就是引发失焦的那次点击
/// （点托盘关面板时 Windows 会先让面板失焦、随后才送达点击事件，
/// 不豁免的话面板会先被关掉又被 Toggle 重开，语义变成「永远关不上」）
pub fn recent_deactivation() -> bool {
    LAST_DEACTIVATE
        .lock()
        .unwrap()
        .map(|t| t.elapsed() < Duration::from_millis(300))
        .unwrap_or(false)
}

/// 最近一次托盘事件的图标矩形（物理像素）
pub fn last_icon_rect() -> Option<(f64, f64, f64, f64)> {
    *LAST_ICON_RECT.lock().unwrap()
}

/// 创建托盘 + 注册点击/菜单桥接（主装配调用一次，必须在主线程）
pub fn setup(t0: Instant) {
    let menu = Menu::new();
    let show_item = MenuItem::with_id("show-panel", tr("显示面板", "Show Panel"), true, None);
    let quit_item = MenuItem::with_id("quit", tr("退出", "Quit"), true, None);
    if let Err(e) = menu.append_items(&[&show_item, &quit_item]) {
        eprintln!("[statbar] 托盘菜单创建失败: {e}");
    }

    // 菜单事件 → 指令通道（muda 的 handler 是 Arc<dyn Fn + Send + Sync>）
    MenuEvent::set_event_handler(Some(Arc::new(move |ev: MenuEvent| {
        let cmd = match ev.id.0.as_str() {
            "show-panel" => Some(PanelCmd::Toggle),
            "quit" => Some(PanelCmd::Quit),
            _ => None,
        };
        if let (Some(cmd), Some(tx)) = (cmd, CMD_TX.lock().unwrap().as_ref()) {
            let _ = tx.try_send(cmd);
        }
    })));

    // 托盘事件：记录图标矩形（定位锚点）+ 左键抬起发切换指令
    TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
        if let TrayIconEvent::Click {
            rect,
            button,
            button_state,
            ..
        } = ev
        {
            *LAST_ICON_RECT.lock().unwrap() = Some((
                rect.position.x,
                rect.position.y,
                rect.size.width as f64,
                rect.size.height as f64,
            ));
            if button == MouseButton::Left && button_state == MouseButtonState::Up {
                if let Some(tx) = CMD_TX.lock().unwrap().as_ref() {
                    let _ = tx.try_send(PanelCmd::Toggle);
                }
            }
        }
    }));

    let snap = sampler::snapshot();
    let tooltip = tooltip_text(&snap);
    let mut builder = TrayIconBuilder::new()
        // 左键发 Click 事件（由上方 handler 转 Toggle），右键才弹菜单
        .with_menu_on_left_click(false)
        .with_menu(Box::new(menu))
        .with_guid(TRAY_GUID)
        .with_tooltip(tooltip);
    // 首帧占位图标（空趋势 + 空内存条），采样循环启动后立即被真实数据覆盖
    if let Some(icon) = tray_icon_image(&Vec::new(), &snap) {
        builder = builder.with_icon(icon);
    }
    let tray = match builder.build() {
        Ok(tray) => tray,
        Err(e) => {
            eprintln!("[statbar] 托盘创建失败: {e}");
            return;
        }
    };
    TRAY.with(|cell| *cell.borrow_mut() = Some(tray));
    eprintln!("[statbar] 托盘就绪: {:?}", t0.elapsed());
}

/// 采样一轮后刷新托盘图标与 tooltip（主线程采样循环调用）
pub fn refresh() {
    let snap = sampler::snapshot();
    let hist = sampler::hist();
    let cpu: Vec<f32> = hist.cpu.iter().copied().collect();
    TRAY.with(|cell| {
        // 借用守卫先绑定，临时值不能在借用期间释放
        let guard = cell.borrow();
        let Some(tray) = guard.as_ref() else {
            return;
        };
        if let Some(icon) = tray_icon_image(&cpu, &snap) {
            if let Err(e) = tray.set_icon(Some(icon)) {
                eprintln!("[statbar] 托盘图标更新失败: {e}");
            }
        }
        if let Err(e) = tray.set_tooltip(Some(tooltip_text(&snap))) {
            eprintln!("[statbar] 托盘 tooltip 更新失败: {e}");
        }
    });
}

/// 托盘气泡通知（Shell_NotifyIconW + NIF_INFO）。须在主线程调用（与 TRAY 同线程）；
/// 托盘未就绪时静默忽略。以 NIF_GUID 按 TRAY_GUID 定位图标（uID 不参与定位，保持 0）。
pub fn notify(title: &str, body: &str) {
    TRAY.with(|cell| {
        let guard = cell.borrow();
        let Some(tray) = guard.as_ref() else {
            return;
        };
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: HWND(tray.window_handle().cast()),
            uFlags: NIF_INFO | NIF_GUID,
            guidItem: GUID::from_u128(TRAY_GUID),
            dwInfoFlags: NIIF_INFO,
            ..Default::default()
        };
        copy_utf16(&mut nid.szInfoTitle, title);
        copy_utf16(&mut nid.szInfo, body);
        // SAFETY: nid 在调用期间有效；字段均为定长缓冲内的 UTF-16，hWnd 来自仍存活的托盘窗口
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
    });
}

/// 按定长 UTF-16 缓冲写入字符串：超长截断，末尾保留 NUL（缓冲初始即全零）
fn copy_utf16(dst: &mut [u16], s: &str) {
    for (d, u) in dst.iter_mut().zip(s.encode_utf16().take(dst.len() - 1)) {
        *d = u;
    }
}

/// tooltip：按设置勾选的显示项拼接（单行，Windows 托盘 tooltip 有长度上限）
fn tooltip_text(snap: &sampler::Snapshot) -> String {
    let parts: Vec<String> = prefs::status_items()
        .enabled()
        .map(|k| match k {
            StatusKind::Cpu => format!("CPU {:.0}%", snap.cpu),
            StatusKind::Mem => format!("{} {:.0}%", tr("内存", "Memory"), snap.mem_pct),
            StatusKind::Net => format!("↓{} ↑{}", fmt_speed(snap.rx), fmt_speed(snap.tx)),
            StatusKind::Disk => format!(
                "{} ↓{} ↑{}",
                tr("磁盘", "Disk"),
                fmt_speed(snap.disk_read),
                fmt_speed(snap.disk_write)
            ),
        })
        .collect();
    format!("StatBar  {}", parts.join(" · "))
}

// ---------- 图标软件渲染 ----------

/// 托盘位图：上半 CPU 迷你趋势（框线 + 蓝色折线），下半内存横向堆叠条（四段分类）。
/// 托盘图标没有 macOS 的模板着色概念，直接用品牌数据色实色绘制。
fn tray_icon_image(cpu: &[f32], snap: &sampler::Snapshot) -> Option<tray_icon::Icon> {
    let mut img = RgbaImage::new(ICON_PX, ICON_PX);

    // 品牌数据色（与面板图表一致）
    const CPU_LINE: Rgba<u8> = Rgba([0x0a, 0x84, 0xff, 0xff]);
    const FRAME: Rgba<u8> = Rgba([0x80, 0x80, 0x80, 0xd0]);
    const WIRED: Rgba<u8> = Rgba([0x3e, 0xa6, 0xff, 0xff]);
    const ACTIVE: Rgba<u8> = Rgba([0xff, 0x5c, 0x5c, 0xff]);
    const COMPRESSED: Rgba<u8> = Rgba([0xa8, 0x65, 0xdb, 0xff]);
    const AVAIL: Rgba<u8> = Rgba([0x98, 0x98, 0x9d, 0xff]);

    // ---- 上半：CPU 迷你趋势框 + 折线 ----
    let (top, bottom, left, right) = (6, 34, 2, ICON_PX as i32 - 3);
    rect_frame(&mut img, left, top, right, bottom, FRAME);
    polyline(
        &mut img,
        cpu,
        left + 2,
        right - 2,
        top + 2,
        bottom - 2,
        CPU_LINE,
    );

    // ---- 下半：内存横向堆叠条（自左向右 内核/提交/分页池/可用）----
    let (bar_top, bar_bottom) = (42, 58);
    rect_frame(&mut img, left, bar_top, right, bar_bottom, FRAME);
    let total = snap.mem_total_gb.max(0.001);
    let inner_w = (right - 2) - (left + 2); // 内宽
    let segs = [
        (snap.wired_gb / total, WIRED),
        (snap.active_gb / total, ACTIVE),
        (snap.compressed_gb / total, COMPRESSED),
        (snap.avail_gb / total, AVAIL),
    ];
    let mut x = left + 2;
    for (frac, color) in segs {
        let w = ((frac as f64).clamp(0.0, 1.0) * inner_w as f64).round() as i32;
        if w > 0 {
            fill_rect(&mut img, x, bar_top + 2, x + w, bar_bottom - 2, color);
        }
        x += w;
    }

    tray_icon::Icon::from_rgba(img.into_raw(), ICON_PX, ICON_PX)
        .map_err(|e| eprintln!("[statbar] 托盘图标编码失败: {e}"))
        .ok()
}

/// 写一个像素（越界忽略）
fn put(img: &mut RgbaImage, x: i32, y: i32, c: Rgba<u8>) {
    if x >= 0 && y >= 0 && x < img.width() as i32 && y < img.height() as i32 {
        img.put_pixel(x as u32, y as u32, c);
    }
}

/// 实心矩形（x1/y1 为排他下界）
fn fill_rect(img: &mut RgbaImage, x0: i32, y0: i32, x1: i32, y1: i32, c: Rgba<u8>) {
    for y in y0..y1 {
        for x in x0..x1 {
            put(img, x, y, c);
        }
    }
}

/// 矩形描边
fn rect_frame(img: &mut RgbaImage, x0: i32, y0: i32, x1: i32, y1: i32, c: Rgba<u8>) {
    for x in x0..x1 {
        put(img, x, y0, c);
        put(img, x, y1 - 1, c);
    }
    for y in y0..y1 {
        put(img, x0, y, c);
        put(img, x1 - 1, y, c);
    }
}

/// 折线（Bresenham，2px 粗）：数据值 0..100 映射到 [ytop, ybot]
fn polyline(
    img: &mut RgbaImage,
    data: &[f32],
    x0: i32,
    x1: i32,
    ytop: i32,
    ybot: i32,
    c: Rgba<u8>,
) {
    let n = data.len();
    if n < 2 {
        return;
    }
    let span = (x1 - x0) as f64;
    let height = (ybot - ytop) as f64;
    let y_of = |v: f32| ybot as f64 - (v as f64 / 100.0).clamp(0.0, 1.0) * height;
    let mut prev = (x0 as f64, y_of(data[0]));
    for (i, v) in data.iter().enumerate().skip(1) {
        let cur = (x0 as f64 + span * i as f64 / (n - 1) as f64, y_of(*v));
        draw_line(img, prev, cur, c);
        // 2px 视觉厚度：向下补一行
        draw_line(img, (prev.0, prev.1 + 1.0), (cur.0, cur.1 + 1.0), c);
        prev = cur;
    }
}

/// Bresenham 直线
fn draw_line(img: &mut RgbaImage, a: (f64, f64), b: (f64, f64), c: Rgba<u8>) {
    let (mut x0, mut y0) = (a.0.round() as i32, a.1.round() as i32);
    let (x1, y1) = (b.0.round() as i32, b.1.round() as i32);
    let dx = (x1 - x0).abs();
    let dy = -(y1 - y0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    loop {
        put(img, x0, y0, c);
        if x0 == x1 && y0 == y1 {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x0 += sx;
        }
        if e2 <= dx {
            err += dx;
            y0 += sy;
        }
    }
}
