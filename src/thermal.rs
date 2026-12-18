//! 温度读取：Apple Silicon 的温度传感器以 HID 事件服务暴露，经 `IOHIDEventSystemClient`
//! 读取（无需 root），用于 CPU / 磁盘详情页展示。
//!
//! 说明：
//! - 这些 IOKit 符号未公开文档，但属系统稳定导出的 C 接口，读取温度不需要任何权限；
//!   读取失败时一律返回 `None`，界面据此不显示温度（绝不编造数值）
//! - 一次完整枚举实测约 60ms（逐个服务同步取事件），因此放在后台线程按 `SAMPLE_SECS`
//!   采样、发布到静态状态，渲染只读缓存；面板关闭后线程立即退出
//! - 传感器分类按服务名：`PMU tdie*` 为芯片 die 温度（CPU 取其中最高值），
//!   `NAND *` 为内置 SSD 的 NAND 温度；`tcal` 是校准参考值（恒定）、`tdev*` 非芯片温度，
//!   均不参与计算

use std::collections::VecDeque;
use std::ffi::{c_char, c_void, CStr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// 后台采样间隔（秒）：温度变化慢，3 秒足够，且把 60ms 的枚举成本摊薄
const SAMPLE_SECS: u64 = 3;
/// 温度历史环形缓冲容量：3 秒一个点，120 点约覆盖最近 6 分钟
const HISTORY_CAP: usize = 120;
/// 合理的摄氏温度范围：超出视为无效读数
const PLAUSIBLE_C: std::ops::RangeInclusive<f64> = 0.0..=150.0;

// IOKit 的 HID 事件系统接口（无 objc2 绑定，extern 声明同 IOKit 的其他用法）
#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOHIDEventSystemClientCreate(allocator: *const c_void) -> *mut c_void;
    fn IOHIDEventSystemClientCopyServices(client: *mut c_void) -> *mut c_void;
    fn IOHIDServiceClientCopyProperty(service: *mut c_void, key: *mut c_void) -> *mut c_void;
    fn IOHIDServiceClientCopyEvent(
        service: *mut c_void,
        event_type: i64,
        matching: *mut c_void,
        options: i64,
    ) -> *mut c_void;
    fn IOHIDEventGetFloatValue(event: *mut c_void, field: i32) -> f64;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFArrayGetCount(array: *mut c_void) -> isize;
    fn CFArrayGetValueAtIndex(array: *mut c_void, index: isize) -> *mut c_void;
    fn CFStringCreateWithCString(alloc: *mut c_void, s: *const c_char, enc: u32) -> *mut c_void;
    fn CFStringGetCString(s: *mut c_void, buf: *mut c_char, size: isize, enc: u32) -> bool;
    fn CFRelease(cf: *mut c_void);
}

/// kCFStringEncodingUTF8
const UTF8: u32 = 0x0800_0100;
/// kIOHIDEventTypeTemperature
const EVENT_TYPE_TEMPERATURE: i64 = 15;
/// IOHIDEventFieldBase(kIOHIDEventTypeTemperature)
const FIELD_TEMPERATURE: i32 = 15 << 16;

/// 一次采样得到的温度（摄氏度）；读不到的项为 `None`
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Temps {
    /// CPU（芯片 die 传感器中的最高值）
    pub cpu: Option<f64>,
    /// 内置 SSD（NAND 传感器最高值）
    pub disk: Option<f64>,
}

static TEMPS: Mutex<Temps> = Mutex::new(Temps {
    cpu: None,
    disk: None,
});

/// 当前温度快照（后台线程写、渲染线程读）
pub fn temps() -> Temps {
    *TEMPS.lock().unwrap()
}

/// CPU 温度历史序列（摄氏度）：按时间顺序从旧到新，最多 `HISTORY_CAP`（120）个点，
/// 每 3 秒一个点；**只记录读到的有效读数**，读不到的轮次不补点（绝不编造数值）。
/// 关闭采样或重新开启时清空。
#[allow(dead_code)] // 跨 worker 接口，UI 下一波接入
pub fn temps_history() -> Vec<f32> {
    TEMP_HISTORY.lock().unwrap().iter().copied().collect()
}

/// CPU 温度环形缓冲（只在 cpu 读数有效时写入）
static TEMP_HISTORY: Mutex<VecDeque<f32>> = Mutex::new(VecDeque::new());

/// 采样线程是否在跑（幂等开关的状态）
static ENABLED: AtomicBool = AtomicBool::new(false);

/// 采样线程的生成号：每次启停递增，旧线程据此退出
static GEN: AtomicU64 = AtomicU64::new(0);

/// 等待条件变量：采样线程用它按周期休眠，关闭时 notify 立即唤醒（不再分片 sleep）
static WAIT_LOCK: Mutex<()> = Mutex::new(());
static WAKE: Condvar = Condvar::new();

/// 启停温度采样线程（由视图生命周期调用：仅在 CPU / 磁盘详情页打开时运行）。
/// 幂等：已开启时再次 `true` 直接返回（不清读数、不重启线程）；已关闭时再次 `false` 直接返回。
pub fn set_enabled(on: bool) {
    if on {
        if ENABLED.swap(true, Ordering::SeqCst) {
            return; // 已在采样
        }
        // 新会话从干净状态开始
        *TEMPS.lock().unwrap() = Temps::default();
        TEMP_HISTORY.lock().unwrap().clear();
        let gen = GEN.fetch_add(1, Ordering::SeqCst) + 1;
        std::thread::spawn(move || monitor(gen));
    } else {
        if !ENABLED.swap(false, Ordering::SeqCst) {
            return; // 本来就关着
        }
        // 持等待锁递增生成号再唤醒，避免与采样线程进入 wait 的瞬间丢唤醒
        {
            let _guard = WAIT_LOCK.lock().unwrap();
            GEN.fetch_add(1, Ordering::SeqCst);
            WAKE.notify_all();
        }
        // 关闭后清掉旧读数与历史，避免下次打开时闪一帧过期温度
        *TEMPS.lock().unwrap() = Temps::default();
        TEMP_HISTORY.lock().unwrap().clear();
    }
}

fn monitor(gen: u64) {
    loop {
        if GEN.load(Ordering::SeqCst) != gen {
            return;
        }
        let t = read();
        // 发布前在锁内复核生成号：与 set_enabled(false) 的清空操作串行，
        // 旧线程绝不会在关闭后写回过期读数 / 历史
        let mut slot = TEMPS.lock().unwrap();
        if GEN.load(Ordering::SeqCst) != gen {
            return;
        }
        *slot = t;
        drop(slot);
        // 历史只记录有效的 CPU 温度点；读不到的轮次不补点
        if let Some(cpu) = t.cpu.filter(|v| v.is_finite()) {
            let mut hist = TEMP_HISTORY.lock().unwrap();
            if GEN.load(Ordering::SeqCst) != gen {
                return;
            }
            if hist.len() >= HISTORY_CAP {
                hist.pop_front();
            }
            hist.push_back(cpu as f32);
        }
        // 等待下一个采样周期；关闭时生成号变化 + notify 立即返回
        let guard = WAIT_LOCK.lock().unwrap();
        let (guard, _) = WAKE
            .wait_timeout_while(guard, Duration::from_secs(SAMPLE_SECS), |_| {
                GEN.load(Ordering::SeqCst) == gen
            })
            .unwrap();
        drop(guard);
        if GEN.load(Ordering::SeqCst) != gen {
            return;
        }
    }
}

/// 枚举一次 HID 温度传感器，返回 CPU / 磁盘温度
fn read() -> Temps {
    // SAFETY: 标准 IOHIDEventSystemClient 用法——创建客户端、取服务数组、逐服务读
    // 温度事件与 Product 名；每个 CF 对象用后即释放，未跨线程保存裸指针
    unsafe {
        let client = IOHIDEventSystemClientCreate(std::ptr::null());
        if client.is_null() {
            return Temps::default();
        }
        let services = IOHIDEventSystemClientCopyServices(client);
        if services.is_null() {
            CFRelease(client);
            return Temps::default();
        }
        let count = CFArrayGetCount(services);
        let product_key =
            CFStringCreateWithCString(std::ptr::null_mut(), c"Product".as_ptr(), UTF8);

        let mut cpu: Option<f64> = None;
        let mut disk: Option<f64> = None;
        for i in 0..count {
            let service = CFArrayGetValueAtIndex(services, i);
            if service.is_null() {
                continue;
            }
            // 只有温度传感器会返回温度事件；其余服务直接跳过
            let event = IOHIDServiceClientCopyEvent(
                service,
                EVENT_TYPE_TEMPERATURE,
                std::ptr::null_mut(),
                0,
            );
            if event.is_null() {
                continue;
            }
            let value = IOHIDEventGetFloatValue(event, FIELD_TEMPERATURE);
            CFRelease(event);
            if !value.is_finite() || !PLAUSIBLE_C.contains(&value) {
                continue;
            }
            let name = product_name(service, product_key);
            if name.is_empty() {
                continue;
            }
            // 分类：NAND → 磁盘；tdie → 芯片 die；其余（tcal 校准 / tdev 器件）忽略
            let lower = name.to_ascii_lowercase();
            if lower.contains("nand") {
                disk = Some(disk.map_or(value, |d: f64| d.max(value)));
            } else if lower.contains("tdie") {
                cpu = Some(cpu.map_or(value, |c: f64| c.max(value)));
            }
        }

        if !product_key.is_null() {
            CFRelease(product_key);
        }
        CFRelease(services);
        CFRelease(client);
        Temps { cpu, disk }
    }
}

/// 读服务属性 `Product`（传感器标识，如 "PMU tdie3" / "NAND CH0 temp"）
unsafe fn product_name(service: *mut c_void, product_key: *mut c_void) -> String {
    if product_key.is_null() {
        return String::new();
    }
    let prop = IOHIDServiceClientCopyProperty(service, product_key);
    if prop.is_null() {
        return String::new();
    }
    let mut buf = [0 as c_char; 256];
    let name = if CFStringGetCString(prop, buf.as_mut_ptr(), buf.len() as isize, UTF8) {
        CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
    } else {
        String::new()
    };
    CFRelease(prop);
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 传感器读取路径可跑通：不崩溃，读到的值落在合理范围内。
    /// （不同机型暴露的传感器不同，因此不断言"一定有值"）
    /// 依赖本机 HID 温度传感器（虚拟机 / CI 上可能不存在），CI 默认跳过
    #[test]
    #[ignore = "依赖本机 HID 温度传感器"]
    fn reads_plausible_temperatures() {
        let t = read();
        for v in [t.cpu, t.disk].into_iter().flatten() {
            assert!(
                (0.0..=150.0).contains(&v),
                "温度超出合理范围: {v}"
            );
        }
        // 本机（Apple Silicon）实测可读到 CPU die 温度；读不到说明接口或分类失效
        assert!(t.cpu.is_some(), "未读到 CPU 温度，检查 HID 传感器分类");
    }

    /// 采样线程的生命周期：开启后发布读数，关闭后立即清空（不留过期值）。
    /// 需要本机 HID 温度传感器（虚拟机 / CI 上可能读不到），CI 默认跳过
    #[test]
    #[ignore = "依赖本机 HID 温度传感器"]
    fn sampling_thread_publishes_then_stops() {
        set_enabled(true);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while temps().cpu.is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(temps().cpu.is_some(), "采样线程未在 5 秒内发布读数");
        set_enabled(false);
        assert_eq!(temps(), Temps::default(), "关闭后应清空读数");
        assert!(temps_history().is_empty(), "关闭后应清空历史");
    }

    /// 关闭操作幂等且不依赖硬件
    #[test]
    fn disable_is_idempotent_and_clears_state() {
        set_enabled(false);
        assert_eq!(temps(), Temps::default());
        assert!(temps_history().is_empty());
        // 再次关闭直接返回，不 panic、不改变状态
        set_enabled(false);
        assert_eq!(temps(), Temps::default());
    }
}
