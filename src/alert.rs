//! 阈值告警：状态机为纯逻辑（持续时长 / 去重 / 静默期），以采样轮次计时，不做任何 IO。
//! 系统通知由 `deliver` 派发（macOS：osascript 通知；Windows：托盘气泡）。
//!
//! 去重语义：同一次异常只提醒一次；恢复正常后再次越线，仍受静默期约束。

use std::sync::Mutex;

use crate::i18n::tr;
use crate::sampler::MemPressure;

/// CPU 总使用率高负载阈值（%）
pub const CPU_HIGH_PCT: f32 = 90.0;
/// CPU 需持续越线的轮数：2 分钟（采样间隔 2s）
pub const CPU_SUSTAIN_TICKS: u32 = 60;
/// 内存压力为 critical 需持续的轮数：内核压力等级已平滑，4 秒确认即可
pub const MEM_SUSTAIN_TICKS: u32 = 2;
/// 磁盘剩余空间低于该百分比时告警
pub const DISK_FREE_LOW_PCT: f64 = 10.0;
/// 磁盘容量检查间隔（轮数）：60 秒读一次卷容量，不进入 2s 高频路径
pub const DISK_CHECK_TICKS: u64 = 30;
/// 同一类告警的静默期（轮数）：5 分钟
pub const COOLDOWN_TICKS: u64 = 150;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlertKind {
    Cpu,
    MemPressure,
    DiskLow,
}

const KINDS: usize = 3;

/// 一次需要提醒的越线事件；`value` 为触发时的读数（CPU %、剩余空间 %）
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AlertEvent {
    pub kind: AlertKind,
    pub value: f64,
}

#[derive(Clone, Copy, Default)]
struct Track {
    /// 连续越线轮数
    streak: u32,
    /// 本次异常已提醒过（去重：未恢复前不再提醒）
    active: bool,
    /// 上次提醒所在轮次（静默期计时）
    last_fired: Option<u64>,
}

#[derive(Default)]
pub struct Engine {
    tracks: [Track; KINDS],
}

impl Engine {
    /// 喂入一轮判定结果。越线连续达到 `sustain` 轮且未在提醒中、且不在静默期内才返回事件。
    pub fn observe(
        &mut self,
        tick: u64,
        kind: AlertKind,
        breached: bool,
        sustain: u32,
        value: f64,
    ) -> Option<AlertEvent> {
        let t = &mut self.tracks[kind as usize];
        if !breached {
            *t = Track {
                last_fired: t.last_fired,
                ..Track::default()
            };
            return None;
        }
        t.streak = t.streak.saturating_add(1);
        if t.active || t.streak < sustain {
            return None;
        }
        t.active = true;
        if t.last_fired
            .is_some_and(|last| tick.saturating_sub(last) < COOLDOWN_TICKS)
        {
            return None;
        }
        t.last_fired = Some(tick);
        Some(AlertEvent { kind, value })
    }
}

/// 一轮采样的判定输入。`disk_free_pct` 为 None 表示本轮未检查磁盘（不是 0）。
pub struct Readings {
    pub cpu: f32,
    pub mem_pressure: Option<MemPressure>,
    pub disk_free_pct: Option<f64>,
}

/// 纯函数：一轮读数 → 本轮需要提醒的事件（不含去重状态，便于单测直接构造输入）
pub fn evaluate(engine: &mut Engine, tick: u64, r: &Readings) -> Vec<AlertEvent> {
    let mut out = Vec::new();
    let cpu = engine.observe(
        tick,
        AlertKind::Cpu,
        r.cpu >= CPU_HIGH_PCT,
        CPU_SUSTAIN_TICKS,
        r.cpu as f64,
    );
    out.extend(cpu);
    let mem_breached = r.mem_pressure == Some(MemPressure::Critical);
    out.extend(engine.observe(
        tick,
        AlertKind::MemPressure,
        mem_breached,
        MEM_SUSTAIN_TICKS,
        0.0,
    ));
    if let Some(free) = r.disk_free_pct {
        out.extend(engine.observe(tick, AlertKind::DiskLow, free < DISK_FREE_LOW_PCT, 1, free));
    }
    out
}

static ENGINE: Mutex<Option<Engine>> = Mutex::new(None);

/// 采样轮末调用：判定并派发通知。返回本轮事件（供调试与测试）。
pub fn observe_tick(tick: u64, r: &Readings) -> Vec<AlertEvent> {
    let events = {
        let mut guard = ENGINE.lock().unwrap();
        evaluate(guard.get_or_insert_with(Engine::default), tick, r)
    };
    // 无越线事件时直接返回，不碰 prefs 锁（高频路径上的微优化）
    if events.is_empty() {
        return events;
    }
    // 关闭通知时仍然判定（去重 / 静默期状态照常推进），只是不派发
    if crate::prefs::alerts_on() {
        events.iter().for_each(deliver);
    }
    events
}

/// 告警标题与正文（双语）
pub fn message(ev: &AlertEvent) -> (&'static str, String) {
    match ev.kind {
        AlertKind::Cpu => (
            tr("CPU 持续高负载", "Sustained high CPU"),
            format!("{} {:.0}%", tr("CPU 使用率", "CPU usage"), ev.value),
        ),
        AlertKind::MemPressure => (
            tr("内存压力过高", "Memory pressure critical"),
            tr(
                "系统内存压力处于严重等级，可能出现卡顿",
                "Kernel reports critical memory pressure; the system may stutter",
            )
            .into(),
        ),
        AlertKind::DiskLow => (
            tr("磁盘空间不足", "Low disk space"),
            format!("{} {:.0}%", tr("剩余空间", "Free space"), ev.value),
        ),
    }
}

/// 系统通知派发是否可用（macOS / Windows；UI 据此决定是否展示通知相关设置）
pub const DELIVERY_SUPPORTED: bool = cfg!(any(target_os = "macos", target_os = "windows"));

/// 派发系统通知（macOS：osascript 显示通知，子进程由独立线程回收，只在越线事件时发生）
#[cfg(target_os = "macos")]
fn deliver(ev: &AlertEvent) {
    let (title, body) = message(ev);
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        "display notification \"{}\" with title \"{}\"",
        esc(&body),
        esc(title)
    );
    if let Ok(mut child) = std::process::Command::new("osascript")
        .args(["-e", &script])
        .spawn()
    {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

/// Windows：托盘气泡通知（采样轮末在主线程派发，与托盘句柄同线程）
#[cfg(target_os = "windows")]
fn deliver(ev: &AlertEvent) {
    let (title, body) = message(ev);
    crate::tray::notify(title, &body);
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn deliver(_ev: &AlertEvent) {}

/// 磁盘卷中剩余空间百分比最低的一个（越小越危险）；无卷时 None
pub fn worst_free_pct(vols: &[crate::sampler::Volume]) -> Option<f64> {
    vols.iter()
        .filter(|v| v.total > 0)
        .map(|v| v.avail as f64 / v.total as f64 * 100.0)
        .fold(None, |m, p| Some(m.map_or(p, |m: f64| m.min(p))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn readings(cpu: f32, pressure: Option<MemPressure>, disk: Option<f64>) -> Readings {
        Readings {
            cpu,
            mem_pressure: pressure,
            disk_free_pct: disk,
        }
    }

    #[test]
    fn cpu_needs_sustained_breach_before_firing() {
        let mut e = Engine::default();
        for t in 0..CPU_SUSTAIN_TICKS as u64 - 1 {
            assert!(evaluate(&mut e, t, &readings(95.0, None, None)).is_empty());
        }
        let fired = evaluate(
            &mut e,
            CPU_SUSTAIN_TICKS as u64,
            &readings(95.0, None, None),
        );
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].kind, AlertKind::Cpu);
    }

    #[test]
    fn single_spike_does_not_fire() {
        let mut e = Engine::default();
        evaluate(&mut e, 0, &readings(99.0, None, None));
        assert!(evaluate(&mut e, 1, &readings(10.0, None, None)).is_empty());
        for t in 2..(2 + CPU_SUSTAIN_TICKS as u64 - 1) {
            assert!(evaluate(&mut e, t, &readings(10.0, None, None)).is_empty());
        }
    }

    #[test]
    fn same_incident_fires_once_until_recovery() {
        let mut e = Engine::default();
        let mut count = 0;
        for t in 0..(CPU_SUSTAIN_TICKS as u64 * 3) {
            count += evaluate(&mut e, t, &readings(95.0, None, None)).len();
        }
        assert_eq!(count, 1);
    }

    #[test]
    fn re_breach_inside_cooldown_is_silenced_and_outside_fires_again() {
        let mut e = Engine::default();
        let sustain = CPU_SUSTAIN_TICKS as u64;
        let mut t = 0;
        for _ in 0..sustain {
            evaluate(&mut e, t, &readings(95.0, None, None));
            t += 1;
        }
        // 恢复一轮后立即再次越线：处于静默期，不提醒
        evaluate(&mut e, t, &readings(10.0, None, None));
        t += 1;
        let mut silenced = 0;
        for _ in 0..sustain {
            silenced += evaluate(&mut e, t, &readings(95.0, None, None)).len();
            t += 1;
        }
        assert_eq!(silenced, 0);
        // 恢复并等过静默期后再次越线：再次提醒
        evaluate(&mut e, t, &readings(10.0, None, None));
        t += COOLDOWN_TICKS;
        let mut again = 0;
        for _ in 0..sustain {
            again += evaluate(&mut e, t, &readings(95.0, None, None)).len();
            t += 1;
        }
        assert_eq!(again, 1);
    }

    #[test]
    fn memory_critical_fires_after_short_confirmation() {
        let mut e = Engine::default();
        assert!(evaluate(&mut e, 0, &readings(0.0, Some(MemPressure::Critical), None)).is_empty());
        let fired = evaluate(&mut e, 1, &readings(0.0, Some(MemPressure::Critical), None));
        assert_eq!(
            fired.iter().map(|a| a.kind).collect::<Vec<_>>(),
            vec![AlertKind::MemPressure]
        );
        assert!(evaluate(&mut e, 2, &readings(0.0, Some(MemPressure::Warn), None)).is_empty());
    }

    #[test]
    fn unknown_pressure_and_unchecked_disk_never_fire() {
        let mut e = Engine::default();
        for t in 0..10 {
            assert!(evaluate(&mut e, t, &readings(0.0, None, None)).is_empty());
        }
    }

    #[test]
    fn disk_low_threshold_is_strict_below_ten_percent() {
        let mut e = Engine::default();
        assert!(evaluate(&mut e, 0, &readings(0.0, None, Some(10.0))).is_empty());
        let fired = evaluate(&mut e, 1, &readings(0.0, None, Some(9.5)));
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].kind, AlertKind::DiskLow);
    }

    #[test]
    fn worst_volume_is_the_least_free() {
        use crate::sampler::Volume;
        let vols = vec![
            Volume {
                mount: "/".into(),
                total: 100,
                avail: 50,
            },
            Volume {
                mount: "/Volumes/X".into(),
                total: 200,
                avail: 10,
            },
            Volume {
                mount: "/empty".into(),
                total: 0,
                avail: 0,
            },
        ];
        assert_eq!(worst_free_pct(&vols), Some(5.0));
        assert_eq!(worst_free_pct(&[]), None);
    }
}
