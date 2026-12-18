//! 进程应用图标提取：macOS 经 NSWorkspace（.app 包图标），Windows 经
//! SHGetFileInfo（exe 关联图标 → HICON → GetDIBits 解出 RGBA）。
//! 按可执行文件路径缓存，仅在主线程调用。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gpui_kit::RenderImage;

#[cfg(target_os = "macos")]
use std::ffi::c_void;
#[cfg(target_os = "macos")]
use std::ptr::NonNull;
#[cfg(target_os = "macos")]
use objc2::rc::Retained;
#[cfg(target_os = "macos")]
use objc2_app_kit::{NSImage, NSWorkspace};
#[cfg(target_os = "macos")]
use objc2_core_foundation::CFRetained;
#[cfg(target_os = "macos")]
use objc2_core_graphics::{CGColorSpace, CGLineCap, CGContext};
#[cfg(target_os = "macos")]
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

#[cfg(target_os = "macos")]
use crate::status_item::cg_shim;

use image::{Frame as ImageFrame, RgbaImage};
use smallvec::smallvec;

/// 图标缓存上限：进程列表滚动时按 LRU 淘汰最久未用项，避免无限增长
const ICON_CACHE_MAX: usize = 256;

#[derive(Clone)]
struct CacheEntry {
    icon: Option<Arc<RenderImage>>,
    last_used: u64,
}

#[derive(Default)]
struct IconCache {
    entries: HashMap<String, CacheEntry>,
    tick: u64,
}

/// 图标缓存：exe 路径串 → 图标（None 表示提取失败，避免反复尝试）。
/// 以路径为键：同一应用多个进程共享图标，pid 复用不会串图标；无 exe 时退回 pid 键。
static ICON_CACHE: std::sync::LazyLock<Mutex<IconCache>> =
    std::sync::LazyLock::new(|| Mutex::new(IconCache::default()));

#[cfg(target_os = "macos")]
const ICON_PX: usize = 64; // 32pt @2x（Windows 侧按实际提取尺寸入库）

/// 缓存键：优先可执行文件路径，缺失时退回 pid
fn cache_key(pid: u32, exe: Option<&PathBuf>) -> String {
    match exe {
        Some(p) => p.to_string_lossy().into_owned(),
        None => format!("pid:{pid}"),
    }
}

/// 取进程图标（缓存命中直接返回；缓存满按最久未用淘汰）
pub fn app_icon(pid: u32, exe: Option<&PathBuf>) -> Option<Arc<RenderImage>> {
    let key = cache_key(pid, exe);
    let hit = {
        let mut cache = ICON_CACHE.lock().unwrap();
        cache.tick += 1;
        let tick = cache.tick;
        cache.entries.get_mut(&key).map(|e| {
            e.last_used = tick;
            e.icon.clone()
        })
    };
    if let Some(icon) = hit {
        return icon;
    }
    let icon = extract(pid, exe);
    let mut cache = ICON_CACHE.lock().unwrap();
    cache.tick += 1;
    let tick = cache.tick;
    if cache.entries.len() >= ICON_CACHE_MAX && !cache.entries.contains_key(&key) {
        if let Some(oldest) = cache
            .entries
            .iter()
            .min_by_key(|(_, e)| e.last_used)
            .map(|(k, _)| k.clone())
        {
            cache.entries.remove(&oldest);
        }
    }
    cache.entries.insert(
        key,
        CacheEntry {
            icon: icon.clone(),
            last_used: tick,
        },
    );
    icon
}

/// RGBA 缓冲 → RenderImage
fn to_render_image(w: u32, h: u32, buf: Vec<u8>) -> Option<Arc<RenderImage>> {
    let rgba = RgbaImage::from_raw(w, h, buf)?;
    Some(Arc::new(RenderImage::new(smallvec![ImageFrame::new(rgba)])))
}

// ---------- macOS：NSWorkspace 图标 → CGImage → RGBA ----------

#[cfg(target_os = "macos")]
fn path_str(p: &std::path::Path) -> String {
    p.to_string_lossy().into_owned()
}

#[cfg(target_os = "macos")]
fn extract(pid: u32, exe: Option<&PathBuf>) -> Option<Arc<RenderImage>> {
    let _ = pid;
    let _mtm = objc2::MainThreadMarker::new()?;
    unsafe {
        let ws = NSWorkspace::sharedWorkspace();
        // 优先用 .app 包图标（用户认识的应用 logo），CLI 进程回退到可执行文件图标
        let icon_source = match exe {
            Some(exe_path) => app_bundle_of(exe_path).unwrap_or_else(|| exe_path.clone()),
            None => return None,
        };
        let ns_img: Retained<NSImage> = ws.iconForFile(&NSString::from_str(&path_str(&icon_source)));

        // NSImage → CGImage（32pt 见方）
        let mut proposed = ns_rect_default();
        let cg_retained = ns_img.CGImageForProposedRect_context_hints(
            &mut proposed,
            None,
            None,
        );
        let cg_retained = cg_retained?;
        let cg = &*cg_retained;

        // 画进位图上下文（翻转 Y 使图标正立）
        let (w, h) = (ICON_PX, ICON_PX);
        let space = CGColorSpace::new_device_rgb()?;
        let mut buf = vec![0u8; w * h * 4];
        let ctx_ptr = cg_shim::CGBitmapContextCreate(
            buf.as_mut_ptr() as *mut c_void,
            w,
            h,
            8,
            w * 4,
            &*space as *const _ as *const c_void,
            1, // kCGImageAlphaPremultipliedLast
        );
        let ctx_ptr = NonNull::new(ctx_ptr.cast::<CGContext>())?;
        // SAFETY: CGBitmapContextCreate 返回 +1 引用的上下文；
        // CFRetained 接管所有权，任何返回路径（含 ?）都会经 Drop 释放
        let ctx_owned = CFRetained::from_raw(ctx_ptr);
        let ctx = &*ctx_owned;
        CGContext::set_line_cap(Some(ctx), CGLineCap::Round);
        CGContext::translate_ctm(Some(ctx), 0.0, h as f64);
        CGContext::scale_ctm(Some(ctx), 1.0, -1.0);
        let rect = NSRect {
            origin: NSPoint { x: 2.0, y: 2.0 },
            size: NSSize {
                width: (w - 4) as f64,
                height: (h - 4) as f64,
            },
        };
        CGContext::draw_image(Some(ctx), rect, Some(cg));
        // 先释放位图上下文再做像素后处理（buf 由 Vec 持有，生命周期不受影响）
        drop(ctx_owned);

        // 预乘 alpha → 直通 alpha（image crate 需要）
        for px in buf.chunks_exact_mut(4) {
            let a = px[3] as u32;
            if a > 0 {
                px[0] = ((px[0] as u32 * 255) / a) as u8;
                px[1] = ((px[1] as u32 * 255) / a) as u8;
                px[2] = ((px[2] as u32 * 255) / a) as u8;
            }
        }

        to_render_image(w as u32, h as u32, buf)
    }
}

/// 从可执行文件路径向上找最外层 .app 包
/// （Electron 应用的 helper 嵌在嵌套 .app 里，取外层主应用包才是用户认识的彩色 logo）
#[cfg(target_os = "macos")]
fn app_bundle_of(exe: &PathBuf) -> Option<PathBuf> {
    let mut found: Option<PathBuf> = None;
    for anc in exe.ancestors() {
        if anc
            .to_string_lossy()
            .to_lowercase()
            .ends_with(".app")
        {
            found = Some(anc.to_path_buf()); // 持续覆盖 → 最外层
        }
    }
    found
}

#[cfg(target_os = "macos")]
fn ns_rect_default() -> NSRect {
    NSRect {
        origin: NSPoint { x: 0.0, y: 0.0 },
        size: NSSize {
            width: 0.0,
            height: 0.0,
        },
    }
}

// ---------- Windows：SHGetFileInfo → HICON → GetDIBits → RGBA ----------

#[cfg(target_os = "windows")]
fn extract(pid: u32, exe: Option<&PathBuf>) -> Option<Arc<RenderImage>> {
    use std::os::windows::ffi::OsStrExt;

    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    };
    use windows::Win32::UI::Shell::{
        SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON,
    };
    use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, ICONINFO};

    let _ = pid;
    let exe = exe?;
    let wide: Vec<u16> = exe
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    // SAFETY: 主线程调用；缓冲区与路径指针在调用期间存活
    let (hicon, ok) = unsafe {
        let mut shfi = SHFILEINFOW::default();
        let ok = SHGetFileInfoW(
            PCWSTR::from_raw(wide.as_ptr()),
            Default::default(),
            Some(&mut shfi),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        );
        (shfi.hIcon, ok)
    };
    if ok == 0 || hicon.is_invalid() {
        return None;
    }

    let result = (|| {
        // SAFETY: hicon 刚由 SHGetFileInfo 返回；句柄在闭包内存活
        unsafe {
            let mut ii = std::mem::zeroed::<ICONINFO>();
            if GetIconInfo(hicon, &mut ii).is_err() {
                return None;
            }
            let (hbm_color, hbm_mask) = (ii.hbmColor, ii.hbmMask);

            // 位图尺寸与位深
            let mut bmp = std::mem::zeroed::<BITMAP>();
            let mut w = 0i32;
            let mut h = 0i32;
            let mut bpp = 0u16;
            if GetObjectW(
                hbm_color.into(),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut bmp as *mut BITMAP as *mut core::ffi::c_void),
            ) != 0
            {
                w = bmp.bmWidth;
                h = bmp.bmHeight;
                bpp = bmp.bmBitsPixel;
            }
            if w <= 0 || h <= 0 {
                let _ = DeleteObject(hbm_color.into());
                let _ = DeleteObject(hbm_mask.into());
                return None;
            }

            // GetDIBits 需要一个兼容 DC（取屏幕 DC 亦可）
            let hdc = CreateCompatibleDC(None);
            let mut bi = BITMAPINFO::default();
            bi.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                // 负高度 = 自顶向下行序，免去翻转
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            };
            let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
            let lines = if bpp == 32 {
                GetDIBits(
                    hdc,
                    hbm_color,
                    0,
                    h as u32,
                    Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
                    &mut bi,
                    DIB_RGB_COLORS,
                )
            } else {
                0
            };
            let _ = DeleteDC(hdc);
            let _ = DeleteObject(hbm_color.into());
            let _ = DeleteObject(hbm_mask.into());
            if lines == 0 {
                return None;
            }

            // BGRA → RGBA；无 alpha 通道的旧图标（全 0）回退为不透明
            let opaque = buf.iter().skip(3).step_by(4).all(|&a| a == 0);
            for px in buf.chunks_exact_mut(4) {
                px.swap(0, 2);
                if opaque {
                    px[3] = 255;
                }
            }
            to_render_image(w as u32, h as u32, buf)
        }
    })();

    // SAFETY: 提取结束，销毁图标句柄
    unsafe {
        let _ = DestroyIcon(hicon);
    }
    result
}
