//! 阈值告警：状态机为纯逻辑（持续时长 / 去重 / 静默期），以采样轮次计时，不做任何 IO。
//! 系统通知由 `deliver` 派发（macOS：osascript 通知；Windows：托盘气泡）。
//!
//! 去重语义：同一次异常只提醒一次；恢复正常后再次越线，仍受静默期约束。
//!
//! 可配置规则见 [`AlertConfig`]（持久化由 `prefs::alert_config` / `prefs::set_alert_config` 负责）；
//! 总通知开关仍由 `prefs::alerts_on()` 控制派发，与按 kind 的启用开关相互独立：
//! - `AlertConfig::{cpu,mem,disk}_enabled` 决定该 kind 是否参与判定与记录；
//! - `prefs::alerts_on()` 是全局派发闸门（关闭时仍判定并记录最近告警，只是不弹通知）。

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::i18n::tr;
use crate::sampler::{MemPressure, TICK_SECS};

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
/// 最近告警记录保留条数（环形缓冲）
pub const RECENT_ALERT_MAX: usize = 20;

/// 配置值合理范围（越界一律 clamp）
pub const CPU_PCT_MIN: f32 = 10.0;
pub const CPU_PCT_MAX: f32 = 100.0;
pub const CPU_SUSTAIN_SECS_MAX: u32 = 3600;
pub const MEM_SUSTAIN_SECS_MAX: u32 = 600;
pub const DISK_FREE_LOW_PCT_MIN: f64 = 0.0;
pub const DISK_FREE_LOW_PCT_MAX: f64 = 100.0;
pub const COOLDOWN_SECS_MAX: u64 = 3600;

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

/// 最近告警记录（环形缓冲条目；`recent_alerts()` 返回旧 → 新）
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AlertRecord {
    /// 触发时的采样轮次（与 `alert::observe_tick` 的 tick 同基准）
    pub tick: u64,
    /// 触发时的 Unix 时间戳（秒）
    pub timestamp_secs: u64,
    pub kind: AlertKind,
    /// 触发时的读数（同 `AlertEvent::value`）
    pub value: f64,
}

/// 告警规则配置：秒级时长在评估时按 `TICK_SECS` 换算为 tick（向上取整、至少 1 tick）。
///
/// 默认值严格等于旧版硬编码行为：
/// CPU ≥ 90% 持续 120s（60 tick）、内存 critical 持续 4s（2 tick）、
/// 磁盘剩余 < 10%、同 kind 静默 300s（150 tick）、三类告警均启用。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AlertConfig {
    /// CPU 使用率高负载阈值（%）
    pub cpu_pct: f32,
    /// CPU 持续越线多少秒后告警
    pub cpu_sustain_secs: u32,
    /// 内存 critical 持续多少秒后告警
    pub mem_sustain_secs: u32,
    /// 磁盘剩余空间低于该百分比（%）时告警
    pub disk_free_low_pct: f64,
    /// 同一类告警的静默期（秒）
    pub cooldown_secs: u64,
    /// CPU 告警启用开关
    pub cpu_enabled: bool,
    /// 内存告警启用开关
    pub mem_enabled: bool,
    /// 磁盘告警启用开关
    pub disk_enabled: bool,
}

fn secs_from_ticks_u32(ticks: u32) -> u32 {
    (ticks as f64 * TICK_SECS).round() as u32
}

fn secs_from_ticks_u64(ticks: u64) -> u64 {
    (ticks as f64 * TICK_SECS).round() as u64
}

/// 秒 → tick：向上取整，至少 1 tick
pub fn ticks_from_secs(secs: u32) -> u32 {
    ((secs as f64 / TICK_SECS).ceil() as u32).max(1)
}

impl Default for AlertConfig {
    fn default() -> Self {
        Self {
            cpu_pct: CPU_HIGH_PCT,
            cpu_sustain_secs: secs_from_ticks_u32(CPU_SUSTAIN_TICKS),
            mem_sustain_secs: secs_from_ticks_u32(MEM_SUSTAIN_TICKS),
            disk_free_low_pct: DISK_FREE_LOW_PCT,
            cooldown_secs: secs_from_ticks_u64(COOLDOWN_TICKS),
            cpu_enabled: true,
            mem_enabled: true,
            disk_enabled: true,
        }
    }
}

impl AlertConfig {
    /// 校验并夹紧到合理范围；非有限数值回退默认值
    pub fn clamped(self) -> Self {
        let d = Self::default();
        let cpu_pct = if self.cpu_pct.is_finite() {
            self.cpu_pct.clamp(CPU_PCT_MIN, CPU_PCT_MAX)
        } else {
            d.cpu_pct
        };
        let disk_free_low_pct = if self.disk_free_low_pct.is_finite() {
            self.disk_free_low_pct
                .clamp(DISK_FREE_LOW_PCT_MIN, DISK_FREE_LOW_PCT_MAX)
        } else {
            d.disk_free_low_pct
        };
        Self {
            cpu_pct,
            cpu_sustain_secs: self.cpu_sustain_secs.min(CPU_SUSTAIN_SECS_MAX),
            mem_sustain_secs: self.mem_sustain_secs.min(MEM_SUSTAIN_SECS_MAX),
            disk_free_low_pct,
            cooldown_secs: self.cooldown_secs.min(COOLDOWN_SECS_MAX),
            cpu_enabled: self.cpu_enabled,
            mem_enabled: self.mem_enabled,
            disk_enabled: self.disk_enabled,
        }
    }

    /// CPU 持续时长换算后的 tick 数
    pub fn cpu_sustain_ticks(&self) -> u32 {
        ticks_from_secs(self.cpu_sustain_secs)
    }

    /// 内存 critical 持续时长换算后的 tick 数
    pub fn mem_sustain_ticks(&self) -> u32 {
        ticks_from_secs(self.mem_sustain_secs)
    }

    /// 静默期换算后的 tick 数
    pub fn cooldown_ticks(&self) -> u64 {
        (self.cooldown_secs as f64 / TICK_SECS).ceil() as u64
    }

    /// 配置指纹：用于检测配置变化并重置内部 streak 状态
    fn fingerprint(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |v: u64| {
            h ^= v;
            h = h.wrapping_mul(0x1000_0000_01b3);
        };
        mix(self.cpu_pct.to_bits() as u64);
        mix(self.cpu_sustain_secs as u64);
        mix(self.mem_sustain_secs as u64);
        mix(self.disk_free_low_pct.to_bits());
        mix(self.cooldown_secs);
        mix((self.cpu_enabled as u64)
            | ((self.mem_enabled as u64) << 1)
            | ((self.disk_enabled as u64) << 2));
        h
    }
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
    /// 上次评估使用的配置指纹（变化时重置 streak / active，保留静默期计时）
    config_fp: Option<u64>,
}

impl Engine {
    /// 配置变化时重置各 kind 的连续计数与去重标记，避免旧 streak 在新阈值下误触发
    fn sync_config(&mut self, fp: u64) {
        if self.config_fp == Some(fp) {
            return;
        }
        if self.config_fp.is_some() {
            for t in self.tracks.iter_mut() {
                *t = Track {
                    last_fired: t.last_fired,
                    ..Track::default()
                };
            }
        }
        self.config_fp = Some(fp);
    }

    /// 喂入一轮判定结果（使用默认静默期 `COOLDOWN_TICKS`）。
    /// 越线连续达到 `sustain` 轮且未在提醒中、且不在静默期内才返回事件。
    #[allow(dead_code)] // 兼容旧接口（单测/下一波 UI 可能复用）
    pub fn observe(
        &mut self,
        tick: u64,
        kind: AlertKind,
        breached: bool,
        sustain: u32,
        value: f64,
    ) -> Option<AlertEvent> {
        self.observe_with(tick, kind, breached, sustain, COOLDOWN_TICKS, value)
    }

    /// 喂入一轮判定结果（显式静默期 tick 数）
    pub fn observe_with(
        &mut self,
        tick: u64,
        kind: AlertKind,
        breached: bool,
        sustain: u32,
        cooldown_ticks: u64,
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
        if t.active || t.streak < sustain.max(1) {
            return None;
        }
        t.active = true;
        if t.last_fired
            .is_some_and(|last| tick.saturating_sub(last) < cooldown_ticks)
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

/// 纯函数：按默认配置判定一轮读数（兼容旧测试）
#[allow(dead_code)]
pub fn evaluate(engine: &mut Engine, tick: u64, r: &Readings) -> Vec<AlertEvent> {
    evaluate_with_config(engine, tick, r, &AlertConfig::default())
}

/// 纯函数：按指定配置判定一轮读数 → 本轮需要提醒的事件
pub fn evaluate_with_config(
    engine: &mut Engine,
    tick: u64,
    r: &Readings,
    cfg: &AlertConfig,
) -> Vec<AlertEvent> {
    let cfg = cfg.clamped();
    engine.sync_config(cfg.fingerprint());
    let cooldown = cfg.cooldown_ticks();
    let mut out = Vec::new();

    let cpu_breached = cfg.cpu_enabled && r.cpu >= cfg.cpu_pct;
    out.extend(engine.observe_with(
        tick,
        AlertKind::Cpu,
        cpu_breached,
        cfg.cpu_sustain_ticks(),
        cooldown,
        r.cpu as f64,
    ));

    let mem_breached = cfg.mem_enabled && r.mem_pressure == Some(MemPressure::Critical);
    out.extend(engine.observe_with(
        tick,
        AlertKind::MemPressure,
        mem_breached,
        cfg.mem_sustain_ticks(),
        cooldown,
        0.0,
    ));

    if let Some(free) = r.disk_free_pct {
        let disk_breached = cfg.disk_enabled && free < cfg.disk_free_low_pct;
        out.extend(engine.observe_with(tick, AlertKind::DiskLow, disk_breached, 1, cooldown, free));
    }
    out
}

static ENGINE: Mutex<Option<Engine>> = Mutex::new(None);
static RECENT_ALERTS: Mutex<VecDeque<AlertRecord>> = Mutex::new(VecDeque::new());

/// 最近告警记录：按时间 **旧 → 新** 排列（最多 [`RECENT_ALERT_MAX`] 条）。
///
/// 记录发生在事件生成时：即使总通知开关 `prefs::alerts_on()` 关闭或 CLI 模式
/// 抑制了派发，事件仍照常判定并写入记录。
#[allow(dead_code)] // 跨 worker 接口，UI 下一波接入
pub fn recent_alerts() -> Vec<AlertRecord> {
    RECENT_ALERTS.lock().unwrap().iter().copied().collect()
}

/// 把本轮事件追加进环形缓冲（纯逻辑，便于单测）
fn push_records(
    buf: &mut VecDeque<AlertRecord>,
    tick: u64,
    timestamp_secs: u64,
    events: &[AlertEvent],
    max: usize,
) {
    if max == 0 {
        return;
    }
    for ev in events {
        buf.push_back(AlertRecord {
            tick,
            timestamp_secs,
            kind: ev.kind,
            value: ev.value,
        });
        while buf.len() > max {
            buf.pop_front();
        }
    }
}

fn record_events(tick: u64, events: &[AlertEvent]) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut buf = RECENT_ALERTS.lock().unwrap();
    push_records(&mut buf, tick, now, events, RECENT_ALERT_MAX);
}

/// 采样轮末调用：从 `prefs::alert_config()` 读取当前配置，判定、记录并按总开关派发。
pub fn observe_tick(tick: u64, r: &Readings) -> Vec<AlertEvent> {
    let cfg = crate::prefs::alert_config();
    observe_tick_with_config(tick, r, &cfg)
}

/// 指定配置版本的采样轮末判定（供测试与内部复用）；语义同 [`observe_tick`]。
pub fn observe_tick_with_config(tick: u64, r: &Readings, cfg: &AlertConfig) -> Vec<AlertEvent> {
    let events = {
        let mut guard = ENGINE.lock().unwrap();
        evaluate_with_config(guard.get_or_insert_with(Engine::default), tick, r, cfg)
    };
    if !events.is_empty() {
        record_events(tick, &events);
    }
    // 关闭通知时仍然判定并记录（去重 / 静默期状态照常推进），只是不派发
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

/// 最近告警记录对应的通知标题与正文（复用 `message`）
#[allow(dead_code)] // 跨 worker 接口，UI 下一波接入
pub fn record_message(rec: &AlertRecord) -> (&'static str, String) {
    message(&AlertEvent {
        kind: rec.kind,
        value: rec.value,
    })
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

    #[test]
    fn default_config_matches_legacy_hardcoded_behavior() {
        let cfg = AlertConfig::default();
        assert_eq!(cfg.cpu_pct, CPU_HIGH_PCT);
        assert_eq!(cfg.cpu_sustain_ticks(), CPU_SUSTAIN_TICKS);
        assert_eq!(cfg.mem_sustain_ticks(), MEM_SUSTAIN_TICKS);
        assert_eq!(cfg.disk_free_low_pct, DISK_FREE_LOW_PCT);
        assert_eq!(cfg.cooldown_ticks(), COOLDOWN_TICKS);
        assert!(cfg.cpu_enabled && cfg.mem_enabled && cfg.disk_enabled);
        assert_eq!(cfg.cpu_sustain_secs, 120);
        assert_eq!(cfg.mem_sustain_secs, 4);
        assert_eq!(cfg.cooldown_secs, 300);
    }

    #[test]
    fn config_clamps_invalid_ranges_and_non_finite() {
        let cfg = AlertConfig {
            cpu_pct: f32::NAN,
            cpu_sustain_secs: u32::MAX,
            mem_sustain_secs: u32::MAX,
            disk_free_low_pct: -5.0,
            cooldown_secs: u64::MAX,
            ..Default::default()
        }
        .clamped();
        assert_eq!(cfg.cpu_pct, CPU_HIGH_PCT);
        assert_eq!(cfg.cpu_sustain_secs, CPU_SUSTAIN_SECS_MAX);
        assert_eq!(cfg.mem_sustain_secs, MEM_SUSTAIN_SECS_MAX);
        assert_eq!(cfg.disk_free_low_pct, DISK_FREE_LOW_PCT_MIN);
        assert_eq!(cfg.cooldown_secs, COOLDOWN_SECS_MAX);

        let high = AlertConfig {
            cpu_pct: 500.0,
            disk_free_low_pct: 500.0,
            ..Default::default()
        }
        .clamped();
        assert_eq!(high.cpu_pct, CPU_PCT_MAX);
        assert_eq!(high.disk_free_low_pct, DISK_FREE_LOW_PCT_MAX);
    }

    #[test]
    fn sustain_seconds_convert_to_ticks_rounding_up_and_at_least_one() {
        assert_eq!(ticks_from_secs(0), 1);
        assert_eq!(ticks_from_secs(1), 1);
        assert_eq!(ticks_from_secs(2), 1);
        assert_eq!(ticks_from_secs(3), 2);
        assert_eq!(ticks_from_secs(120), 60);
    }

    #[test]
    fn custom_threshold_and_sustain_take_effect() {
        let cfg = AlertConfig {
            cpu_pct: 50.0,
            cpu_sustain_secs: 4, // 2 tick
            ..Default::default()
        };
        let mut e = Engine::default();
        // 低于自定义阈值不越线
        for t in 0..5 {
            assert!(evaluate_with_config(&mut e, t, &readings(40.0, None, None), &cfg).is_empty());
        }
        // 阈值边界：等于阈值即越线
        assert!(evaluate_with_config(&mut e, 5, &readings(50.0, None, None), &cfg).is_empty());
        let fired = evaluate_with_config(&mut e, 6, &readings(50.0, None, None), &cfg);
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].kind, AlertKind::Cpu);
        assert_eq!(fired[0].value, 50.0);
    }

    #[test]
    fn disabled_kinds_never_fire_or_accumulate_streak() {
        let cfg = AlertConfig {
            cpu_enabled: false,
            mem_enabled: false,
            disk_enabled: false,
            ..Default::default()
        };
        let mut e = Engine::default();
        for t in 0..200 {
            let r = readings(99.0, Some(MemPressure::Critical), Some(50.0));
            assert!(evaluate_with_config(&mut e, t, &r, &cfg).is_empty());
        }
        // 重新启用后仍需重新累积满持续时长，不能凭旧 streak 立刻触发
        let enabled = AlertConfig::default();
        assert!(evaluate_with_config(
            &mut e,
            200,
            &readings(99.0, Some(MemPressure::Critical), Some(50.0)),
            &enabled
        )
        .is_empty());
    }

    #[test]
    fn config_change_resets_streak_to_avoid_stale_fire() {
        let a = AlertConfig {
            cpu_pct: 50.0,
            cpu_sustain_secs: 4, // 2 tick
            ..Default::default()
        };
        let b = AlertConfig {
            cooldown_secs: 600, // 只改静默期：指纹变化，旧 streak 重置
            ..a
        };
        let mut e = Engine::default();
        assert!(evaluate_with_config(&mut e, 0, &readings(80.0, None, None), &a).is_empty());
        // 本来第 2 轮就该触发，但配置变化后 streak 归零
        assert!(evaluate_with_config(&mut e, 1, &readings(80.0, None, None), &b).is_empty());
        // 新一轮需重新连续 2 轮才触发
        let fired = evaluate_with_config(&mut e, 2, &readings(80.0, None, None), &b);
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].kind, AlertKind::Cpu);
    }

    #[test]
    fn custom_disk_threshold_and_zero_cooldown() {
        let cfg = AlertConfig {
            disk_free_low_pct: 25.0,
            cooldown_secs: 0,
            ..Default::default()
        };
        let mut e = Engine::default();
        assert!(evaluate_with_config(&mut e, 0, &readings(0.0, None, Some(25.0)), &cfg).is_empty());
        let fired = evaluate_with_config(&mut e, 1, &readings(0.0, None, Some(24.9)), &cfg);
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].kind, AlertKind::DiskLow);
        // 静默期为 0：恢复后再次越线立即再次提醒
        assert!(evaluate_with_config(&mut e, 2, &readings(0.0, None, Some(50.0)), &cfg).is_empty());
        let again = evaluate_with_config(&mut e, 3, &readings(0.0, None, Some(10.0)), &cfg);
        assert_eq!(again.len(), 1);
    }

    #[test]
    fn recent_alerts_ring_keeps_latest_oldest_first() {
        let mut buf = VecDeque::new();
        for t in 0..25u64 {
            push_records(
                &mut buf,
                t,
                1000 + t,
                &[AlertEvent {
                    kind: AlertKind::Cpu,
                    value: 95.0,
                }],
                RECENT_ALERT_MAX,
            );
        }
        let got: Vec<AlertRecord> = buf.iter().copied().collect();
        assert_eq!(got.len(), RECENT_ALERT_MAX);
        assert_eq!(got.first().unwrap().tick, 5);
        assert_eq!(got.last().unwrap().tick, 24);
        assert_eq!(got.last().unwrap().timestamp_secs, 1024);

        // 同一轮多事件都记录且保持顺序
        let mut buf2 = VecDeque::new();
        push_records(
            &mut buf2,
            7,
            42,
            &[
                AlertEvent {
                    kind: AlertKind::Cpu,
                    value: 95.0,
                },
                AlertEvent {
                    kind: AlertKind::DiskLow,
                    value: 5.0,
                },
            ],
            RECENT_ALERT_MAX,
        );
        assert_eq!(buf2.len(), 2);
        assert_eq!(buf2[0].kind, AlertKind::Cpu);
        assert_eq!(buf2[1].kind, AlertKind::DiskLow);
        let text = record_message(&buf2[1]);
        assert!(text.1.contains("5%"));
    }
}
