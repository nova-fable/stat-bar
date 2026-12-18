//! 设置持久化：底色 / 透明度 / 主题外观选择 / 语言选择，重启后恢复。
//! 后端按平台：macOS 走 NSUserDefaults；Windows 走 %APPDATA% 下的键值文本文件。
//! 公开接口在两个平台上完全一致。

#[cfg(any(target_os = "windows", test))]
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use crate::alert::AlertConfig;
use crate::fmt::SpeedUnit;
use crate::i18n::{tr, LangChoice};
use crate::ui::ThemeChoice;

use imp::{
    raw_alerts, raw_hist_window, raw_lang_choice, raw_pinned, raw_skin_fields, raw_speed_unit,
    raw_status_items, raw_theme_choice,
};

/// 底色（旧版单槽，0xRRGGBB 打包整数；保留读取兼容，并同步写入当前生效色）
const KEY_SKIN_BASE: &str = "skinBase";
/// 暗色组底色槽（0xRRGGBB 打包整数）
const KEY_SKIN_BASE_DARK: &str = "skinBaseDark";
/// 亮色组底色槽（0xRRGGBB 打包整数）
const KEY_SKIN_BASE_LIGHT: &str = "skinBaseLight";
/// 透明度（0.3..1.0）
const KEY_SKIN_ALPHA: &str = "skinAlpha";
/// 主题外观选择（0 跟随系统 / 1 亮色 / 2 暗色）
const KEY_THEME_CHOICE: &str = "themeChoice";
/// 语言选择（0 跟随系统 / 1 中文 / 2 English）
const KEY_LANG_CHOICE: &str = "langChoice";
/// 速率单位（0 字节每秒 / 1 比特每秒）
const KEY_SPEED_UNIT: &str = "speedUnit";
/// 菜单栏 / 托盘显示项位掩码（见 `StatusItems`）
const KEY_STATUS_ITEMS: &str = "statusItems";
/// 趋势历史窗口（0 两分钟 / 1 十分钟 / 2 三十分钟）
const KEY_HIST_WINDOW: &str = "histWindow";
/// 阈值告警通知开关（0 关 / 1 开）
const KEY_ALERTS: &str = "alertsOn";
/// 关注名单（进程名关键词，逗号分隔）
const KEY_PINNED: &str = "pinnedProcs";
/// 告警：CPU 阈值（%）
const KEY_ALERT_CPU_PCT: &str = "alertCpuPct";
/// 告警：CPU 持续秒数
const KEY_ALERT_CPU_SUSTAIN: &str = "alertCpuSustainSecs";
/// 告警：内存 critical 持续秒数
const KEY_ALERT_MEM_SUSTAIN: &str = "alertMemSustainSecs";
/// 告警：磁盘剩余低阈值（%）
const KEY_ALERT_DISK_FREE: &str = "alertDiskFreeLowPct";
/// 告警：静默期（秒）
const KEY_ALERT_COOLDOWN: &str = "alertCooldownSecs";
/// 告警：CPU 开关
const KEY_ALERT_CPU_ENABLED: &str = "alertCpuEnabled";
/// 告警：内存开关
const KEY_ALERT_MEM_ENABLED: &str = "alertMemEnabled";
/// 告警：磁盘开关
const KEY_ALERT_DISK_ENABLED: &str = "alertDiskEnabled";

/// 持久化层读出的底色原始字段（缺失为 None）
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SkinRaw {
    pub skin_base: Option<i64>,
    pub skin_base_dark: Option<i64>,
    pub skin_base_light: Option<i64>,
    pub skin_alpha: Option<f64>,
}

/// 亮暗双槽底色设置：两个极性各自保存用户选过的底色（None = 使用该极性默认预设）
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SkinPrefs {
    pub dark_base: Option<[f32; 3]>,
    pub light_base: Option<[f32; 3]>,
    pub alpha: Option<f32>,
}

/// 底色亮度（Rec.709 加权）判极性：true = 亮色组
fn base_is_light(base: &[f32; 3]) -> bool {
    0.2126 * base[0] + 0.7152 * base[1] + 0.0722 * base[2] > 0.5
}

/// 原始字段 → 亮暗双槽设置：
/// - 优先读双槽键 `skinBaseDark` / `skinBaseLight`
/// - 旧版单槽 `skinBase` 按底色极性归入对应槽（只在该槽缺失时生效，不覆盖新键）
fn skin_prefs_from_raw(raw: SkinRaw) -> SkinPrefs {
    let mut dark = raw.skin_base_dark.map(unpack_base);
    let mut light = raw.skin_base_light.map(unpack_base);
    if let Some(legacy) = raw.skin_base {
        let base = unpack_base(legacy);
        if base_is_light(&base) {
            if light.is_none() {
                light = Some(base);
            }
        } else if dark.is_none() {
            dark = Some(base);
        }
    }
    SkinPrefs {
        dark_base: dark,
        light_base: light,
        alpha: raw.skin_alpha.map(|a| (a as f32).clamp(0.3, 1.0)),
    }
}

/// 持久化层读出的告警原始字段（缺失 / 解析失败为 None，由解析函数回退默认值）
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct AlertRaw {
    pub cpu_pct: Option<f64>,
    pub cpu_sustain_secs: Option<i64>,
    pub mem_sustain_secs: Option<i64>,
    pub disk_free_low_pct: Option<f64>,
    pub cooldown_secs: Option<i64>,
    pub cpu_enabled: Option<i64>,
    pub mem_enabled: Option<i64>,
    pub disk_enabled: Option<i64>,
}

fn nonneg_i64_to_u32(v: Option<i64>, default: u32) -> u32 {
    match v {
        Some(x) if x >= 0 => x.min(u32::MAX as i64) as u32,
        _ => default,
    }
}

fn nonneg_i64_to_u64(v: Option<i64>, default: u64) -> u64 {
    match v {
        Some(x) if x >= 0 => x as u64,
        _ => default,
    }
}

/// 原始字段 → `AlertConfig`：缺失/非法值回退默认，越界值由 `clamped()` 夹紧
fn alert_config_from_raw(raw: AlertRaw) -> AlertConfig {
    let d = AlertConfig::default();
    AlertConfig {
        cpu_pct: raw.cpu_pct.map_or(d.cpu_pct, |v| v as f32),
        cpu_sustain_secs: nonneg_i64_to_u32(raw.cpu_sustain_secs, d.cpu_sustain_secs),
        mem_sustain_secs: nonneg_i64_to_u32(raw.mem_sustain_secs, d.mem_sustain_secs),
        disk_free_low_pct: raw.disk_free_low_pct.unwrap_or(d.disk_free_low_pct),
        cooldown_secs: nonneg_i64_to_u64(raw.cooldown_secs, d.cooldown_secs),
        cpu_enabled: raw.cpu_enabled.map_or(d.cpu_enabled, |v| v != 0),
        mem_enabled: raw.mem_enabled.map_or(d.mem_enabled, |v| v != 0),
        disk_enabled: raw.disk_enabled.map_or(d.disk_enabled, |v| v != 0),
    }
    .clamped()
}

/// macOS 后端：NSUserDefaults（原实现，逻辑不变）
#[cfg(target_os = "macos")]
mod imp {
    use super::{
        AlertRaw, SkinRaw, KEY_ALERTS, KEY_ALERT_COOLDOWN, KEY_ALERT_CPU_ENABLED,
        KEY_ALERT_CPU_PCT, KEY_ALERT_CPU_SUSTAIN, KEY_ALERT_DISK_ENABLED, KEY_ALERT_DISK_FREE,
        KEY_ALERT_MEM_ENABLED, KEY_ALERT_MEM_SUSTAIN, KEY_HIST_WINDOW, KEY_LANG_CHOICE, KEY_PINNED,
        KEY_SKIN_ALPHA, KEY_SKIN_BASE, KEY_SKIN_BASE_DARK, KEY_SKIN_BASE_LIGHT, KEY_SPEED_UNIT,
        KEY_STATUS_ITEMS, KEY_THEME_CHOICE,
    };
    use crate::alert::AlertConfig;
    use objc2_foundation::{NSString, NSUserDefaults};

    /// objc2 0.6 的 NSInteger 是 isize（64 位平台为 8 字节）
    type NSInteger = isize;

    /// 键是否存在
    fn has(key: &str) -> bool {
        NSUserDefaults::standardUserDefaults()
            .objectForKey(&NSString::from_str(key))
            .is_some()
    }

    fn int(key: &str) -> NSInteger {
        NSUserDefaults::standardUserDefaults().integerForKey(&NSString::from_str(key))
    }

    fn double(key: &str) -> f64 {
        NSUserDefaults::standardUserDefaults().doubleForKey(&NSString::from_str(key))
    }

    fn set_int(key: &str, v: NSInteger) {
        NSUserDefaults::standardUserDefaults().setInteger_forKey(v, &NSString::from_str(key));
    }

    fn set_double(key: &str, v: f64) {
        NSUserDefaults::standardUserDefaults().setDouble_forKey(v, &NSString::from_str(key));
    }

    pub(super) fn raw_skin_fields() -> SkinRaw {
        SkinRaw {
            skin_base: has(KEY_SKIN_BASE).then(|| int(KEY_SKIN_BASE) as i64),
            skin_base_dark: has(KEY_SKIN_BASE_DARK).then(|| int(KEY_SKIN_BASE_DARK) as i64),
            skin_base_light: has(KEY_SKIN_BASE_LIGHT).then(|| int(KEY_SKIN_BASE_LIGHT) as i64),
            skin_alpha: has(KEY_SKIN_ALPHA).then(|| double(KEY_SKIN_ALPHA)),
        }
    }

    pub(super) fn raw_theme_choice() -> Option<i64> {
        has(KEY_THEME_CHOICE).then(|| int(KEY_THEME_CHOICE) as i64)
    }

    pub(super) fn raw_lang_choice() -> Option<i64> {
        has(KEY_LANG_CHOICE).then(|| int(KEY_LANG_CHOICE) as i64)
    }

    pub(super) fn raw_speed_unit() -> Option<i64> {
        has(KEY_SPEED_UNIT).then(|| int(KEY_SPEED_UNIT) as i64)
    }

    pub(super) fn raw_status_items() -> Option<i64> {
        has(KEY_STATUS_ITEMS).then(|| int(KEY_STATUS_ITEMS) as i64)
    }

    pub(super) fn raw_hist_window() -> Option<i64> {
        has(KEY_HIST_WINDOW).then(|| int(KEY_HIST_WINDOW) as i64)
    }

    pub(super) fn raw_alerts() -> Option<i64> {
        has(KEY_ALERTS).then(|| int(KEY_ALERTS) as i64)
    }

    pub(super) fn raw_pinned() -> Option<String> {
        NSUserDefaults::standardUserDefaults()
            .stringForKey(&NSString::from_str(KEY_PINNED))
            .map(|s| s.to_string())
    }

    pub(super) fn raw_alert_fields() -> AlertRaw {
        AlertRaw {
            cpu_pct: has(KEY_ALERT_CPU_PCT).then(|| double(KEY_ALERT_CPU_PCT)),
            cpu_sustain_secs: has(KEY_ALERT_CPU_SUSTAIN).then(|| int(KEY_ALERT_CPU_SUSTAIN) as i64),
            mem_sustain_secs: has(KEY_ALERT_MEM_SUSTAIN).then(|| int(KEY_ALERT_MEM_SUSTAIN) as i64),
            disk_free_low_pct: has(KEY_ALERT_DISK_FREE).then(|| double(KEY_ALERT_DISK_FREE)),
            cooldown_secs: has(KEY_ALERT_COOLDOWN).then(|| int(KEY_ALERT_COOLDOWN) as i64),
            cpu_enabled: has(KEY_ALERT_CPU_ENABLED).then(|| int(KEY_ALERT_CPU_ENABLED) as i64),
            mem_enabled: has(KEY_ALERT_MEM_ENABLED).then(|| int(KEY_ALERT_MEM_ENABLED) as i64),
            disk_enabled: has(KEY_ALERT_DISK_ENABLED).then(|| int(KEY_ALERT_DISK_ENABLED) as i64),
        }
    }

    #[allow(dead_code)]
    pub(super) fn save_alert_config(cfg: &AlertConfig) {
        set_double(KEY_ALERT_CPU_PCT, cfg.cpu_pct as f64);
        set_int(KEY_ALERT_CPU_SUSTAIN, cfg.cpu_sustain_secs as NSInteger);
        set_int(KEY_ALERT_MEM_SUSTAIN, cfg.mem_sustain_secs as NSInteger);
        set_double(KEY_ALERT_DISK_FREE, cfg.disk_free_low_pct);
        set_int(KEY_ALERT_COOLDOWN, cfg.cooldown_secs as NSInteger);
        set_int(KEY_ALERT_CPU_ENABLED, cfg.cpu_enabled as NSInteger);
        set_int(KEY_ALERT_MEM_ENABLED, cfg.mem_enabled as NSInteger);
        set_int(KEY_ALERT_DISK_ENABLED, cfg.disk_enabled as NSInteger);
    }

    pub(super) fn save_status_items(mask: i64) {
        set_int(KEY_STATUS_ITEMS, mask as NSInteger);
    }

    pub(super) fn save_hist_window(index: i64) {
        set_int(KEY_HIST_WINDOW, index as NSInteger);
    }

    pub(super) fn save_alerts(on: bool) {
        set_int(KEY_ALERTS, on as NSInteger);
    }

    pub(super) fn save_pinned(list: &str) {
        // SAFETY: 参数均为有效的 NSString，NSUserDefaults 在主线程之外同样可安全写入
        unsafe {
            NSUserDefaults::standardUserDefaults().setObject_forKey(
                Some(&NSString::from_str(list)),
                &NSString::from_str(KEY_PINNED),
            );
        }
    }

    pub(super) fn save_skin_base(base: i64, light: bool) {
        // 同步写旧单槽键（向下兼容旧版本）与当前极性槽
        set_int(KEY_SKIN_BASE, base as NSInteger);
        let key = if light {
            KEY_SKIN_BASE_LIGHT
        } else {
            KEY_SKIN_BASE_DARK
        };
        set_int(key, base as NSInteger);
    }

    pub(super) fn save_skin_alpha(alpha: f64) {
        set_double(KEY_SKIN_ALPHA, alpha);
    }

    pub(super) fn save_theme_choice(index: i64) {
        set_int(KEY_THEME_CHOICE, index as NSInteger);
    }

    pub(super) fn save_lang_choice(index: i64) {
        set_int(KEY_LANG_CHOICE, index as NSInteger);
    }

    pub(super) fn save_speed_unit(index: i64) {
        set_int(KEY_SPEED_UNIT, index as NSInteger);
    }
}

/// 解析键值文本：每行 `key=value`，忽略不含 `=` 的行，键与值两端去空白；
/// 重复键由后出现的覆盖先出现的（与 Windows 持久化文件格式兼容）
#[cfg(any(target_os = "windows", test))]
fn parse_kv_text(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter_map(|line| line.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

/// 从键值映射解析告警配置的原始字段（非法值 → None，由上层回退默认/clamp）
#[cfg(any(target_os = "windows", test))]
fn alert_raw_from_kv_map(map: &HashMap<String, String>) -> AlertRaw {
    let f64_of = |k: &str| map.get(k).and_then(|v| v.trim().parse::<f64>().ok());
    let i64_of = |k: &str| map.get(k).and_then(|v| v.trim().parse::<i64>().ok());
    AlertRaw {
        cpu_pct: f64_of(KEY_ALERT_CPU_PCT),
        cpu_sustain_secs: i64_of(KEY_ALERT_CPU_SUSTAIN),
        mem_sustain_secs: i64_of(KEY_ALERT_MEM_SUSTAIN),
        disk_free_low_pct: f64_of(KEY_ALERT_DISK_FREE),
        cooldown_secs: i64_of(KEY_ALERT_COOLDOWN),
        cpu_enabled: i64_of(KEY_ALERT_CPU_ENABLED),
        mem_enabled: i64_of(KEY_ALERT_MEM_ENABLED),
        disk_enabled: i64_of(KEY_ALERT_DISK_ENABLED),
    }
}

/// 从键值文本直接解析出 `AlertConfig`（单测覆盖 kv 非法值回退）
#[cfg(any(target_os = "windows", test))]
fn alert_config_from_kv_text(text: &str) -> AlertConfig {
    alert_config_from_raw(alert_raw_from_kv_map(&parse_kv_text(text)))
}

/// 序列化键值对：按键名排序、每行 `key=value`、无尾随换行
#[cfg(any(target_os = "windows", test))]
fn serialize_kv_map(map: &HashMap<String, String>) -> String {
    let mut keys: Vec<&String> = map.keys().collect();
    keys.sort();
    keys.iter()
        .map(|k| format!("{}={}", k, map[*k]))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Windows 后端：%APPDATA%\StatBar\prefs.txt 键值文本（每行 key=value），
/// 全量读改写，值量极少（4 个键）无需引入序列化依赖
#[cfg(target_os = "windows")]
mod imp {
    use std::collections::HashMap;
    use std::path::PathBuf;

    /// 配置文件路径（%APPDATA% 不可用时返回 None，所有读写退化为空操作）
    fn path() -> Option<PathBuf> {
        std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("StatBar").join("prefs.txt"))
    }

    /// 读取全部键值对；文件不存在或无法解析视为空
    fn read_map() -> HashMap<String, String> {
        let Some(p) = path() else {
            return HashMap::new();
        };
        let Ok(text) = std::fs::read_to_string(p) else {
            return HashMap::new();
        };
        super::parse_kv_text(&text)
    }

    /// 写回全部键值对：先写同目录临时文件再 rename 原子替换，
    /// 写到一半崩溃 / 断电不会把旧配置截断成空文件
    fn write_map(map: &HashMap<String, String>) {
        let Some(p) = path() else {
            return;
        };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let text = super::serialize_kv_map(map);
        // 同目录临时文件（rename 跨卷会退化，放同目录最稳）；pid 后缀避免并发实例互踩
        let tmp = p.with_extension(format!("tmp{}", std::process::id()));
        if std::fs::write(&tmp, text).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return;
        }
        if std::fs::rename(&tmp, &p).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    fn get(key: &str) -> Option<String> {
        read_map().get(key).cloned()
    }

    fn set(key: &str, value: String) {
        let mut map = read_map();
        map.insert(key.to_string(), value);
        write_map(&map);
    }

    pub(super) fn raw_skin_fields() -> super::SkinRaw {
        let map = read_map();
        let i64_of = |k: &str| map.get(k).and_then(|v| v.parse::<i64>().ok());
        super::SkinRaw {
            skin_base: i64_of(super::KEY_SKIN_BASE),
            skin_base_dark: i64_of(super::KEY_SKIN_BASE_DARK),
            skin_base_light: i64_of(super::KEY_SKIN_BASE_LIGHT),
            skin_alpha: map.get(super::KEY_SKIN_ALPHA).and_then(|v| v.parse().ok()),
        }
    }

    pub(super) fn raw_theme_choice() -> Option<i64> {
        get(super::KEY_THEME_CHOICE).and_then(|v| v.parse().ok())
    }

    pub(super) fn raw_lang_choice() -> Option<i64> {
        get(super::KEY_LANG_CHOICE).and_then(|v| v.parse().ok())
    }

    pub(super) fn raw_speed_unit() -> Option<i64> {
        get(super::KEY_SPEED_UNIT).and_then(|v| v.parse().ok())
    }

    pub(super) fn raw_status_items() -> Option<i64> {
        get(super::KEY_STATUS_ITEMS).and_then(|v| v.parse().ok())
    }

    pub(super) fn raw_hist_window() -> Option<i64> {
        get(super::KEY_HIST_WINDOW).and_then(|v| v.parse().ok())
    }

    pub(super) fn raw_alerts() -> Option<i64> {
        get(super::KEY_ALERTS).and_then(|v| v.parse().ok())
    }

    pub(super) fn raw_pinned() -> Option<String> {
        get(super::KEY_PINNED)
    }

    pub(super) fn raw_alert_fields() -> super::AlertRaw {
        let map = read_map();
        super::alert_raw_from_kv_map(&map)
    }

    pub(super) fn save_alert_config(cfg: &crate::alert::AlertConfig) {
        let mut map = read_map();
        map.insert(
            super::KEY_ALERT_CPU_PCT.to_string(),
            format!("{}", cfg.cpu_pct),
        );
        map.insert(
            super::KEY_ALERT_CPU_SUSTAIN.to_string(),
            cfg.cpu_sustain_secs.to_string(),
        );
        map.insert(
            super::KEY_ALERT_MEM_SUSTAIN.to_string(),
            cfg.mem_sustain_secs.to_string(),
        );
        map.insert(
            super::KEY_ALERT_DISK_FREE.to_string(),
            format!("{}", cfg.disk_free_low_pct),
        );
        map.insert(
            super::KEY_ALERT_COOLDOWN.to_string(),
            cfg.cooldown_secs.to_string(),
        );
        map.insert(
            super::KEY_ALERT_CPU_ENABLED.to_string(),
            (cfg.cpu_enabled as i64).to_string(),
        );
        map.insert(
            super::KEY_ALERT_MEM_ENABLED.to_string(),
            (cfg.mem_enabled as i64).to_string(),
        );
        map.insert(
            super::KEY_ALERT_DISK_ENABLED.to_string(),
            (cfg.disk_enabled as i64).to_string(),
        );
        write_map(&map);
    }

    pub(super) fn save_status_items(mask: i64) {
        set(super::KEY_STATUS_ITEMS, mask.to_string());
    }

    pub(super) fn save_hist_window(index: i64) {
        set(super::KEY_HIST_WINDOW, index.to_string());
    }

    pub(super) fn save_alerts(on: bool) {
        set(super::KEY_ALERTS, (on as i64).to_string());
    }

    pub(super) fn save_pinned(list: &str) {
        set(super::KEY_PINNED, list.to_string());
    }

    pub(super) fn save_skin_base(base: i64, light: bool) {
        // 单次读改写：旧单槽键（向下兼容）+ 当前极性槽一起落盘
        let mut map = read_map();
        map.insert(super::KEY_SKIN_BASE.to_string(), base.to_string());
        let key = if light {
            super::KEY_SKIN_BASE_LIGHT
        } else {
            super::KEY_SKIN_BASE_DARK
        };
        map.insert(key.to_string(), base.to_string());
        write_map(&map);
    }

    pub(super) fn save_skin_alpha(alpha: f64) {
        let mut map = read_map();
        map.insert(super::KEY_SKIN_ALPHA.to_string(), format!("{alpha:.4}"));
        write_map(&map);
    }

    pub(super) fn save_theme_choice(index: i64) {
        set(super::KEY_THEME_CHOICE, index.to_string());
    }

    pub(super) fn save_lang_choice(index: i64) {
        set(super::KEY_LANG_CHOICE, index.to_string());
    }

    pub(super) fn save_speed_unit(index: i64) {
        set(super::KEY_SPEED_UNIT, index.to_string());
    }
}

/// 菜单栏（macOS）/ 托盘提示（Windows）的显示项
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusKind {
    Cpu,
    Mem,
    Net,
    Disk,
    /// 菜单栏 CPU 百分比文字
    CpuText,
    /// 菜单栏内存百分比文字
    MemText,
}

impl StatusKind {
    /// 设置页开关的展示顺序（也是菜单栏从左到右的绘制顺序）：
    /// 先图形项（趋势 / 内存条 / 网速 / 磁盘 IO），后文字项（CPU / 内存百分比）
    pub const ALL: [StatusKind; 6] = [
        Self::Cpu,
        Self::Mem,
        Self::Net,
        Self::Disk,
        Self::CpuText,
        Self::MemText,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Cpu => tr("CPU 趋势", "CPU trend"),
            Self::Mem => tr("内存条", "Memory bar"),
            Self::Net => tr("网速", "Network"),
            Self::Disk => tr("磁盘 IO", "Disk I/O"),
            Self::CpuText => tr("CPU 百分比文字", "CPU percent text"),
            Self::MemText => tr("内存百分比文字", "Memory percent text"),
        }
    }

    fn bit(self) -> u8 {
        1 << (self as u8)
    }
}

/// 显示项集合（位掩码）：至少保留一项，全部取消时不接受
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatusItems(u8);

impl StatusItems {
    /// 默认：CPU 趋势 + 内存条 + 网速（磁盘 IO 与文字项需要用户主动开启）
    pub const DEFAULT: StatusItems = StatusItems(0b000111);

    /// 所有合法位的并集（读取持久化掩码时用于拒绝未知位，保持旧值兼容）
    pub const VALID_MASK: u8 = 0b11_1111;

    pub fn has(self, kind: StatusKind) -> bool {
        self.0 & kind.bit() != 0
    }

    /// 切换一项；会导致全部取消的操作返回 None（拒绝而非静默回退）
    pub fn with(self, kind: StatusKind, on: bool) -> Option<Self> {
        let mask = if on {
            self.0 | kind.bit()
        } else {
            self.0 & !kind.bit()
        };
        (mask != 0).then_some(StatusItems(mask))
    }

    /// 按展示顺序列出已开启的项
    pub fn enabled(self) -> impl Iterator<Item = StatusKind> {
        StatusKind::ALL.into_iter().filter(move |k| self.has(*k))
    }
}

static STATUS_ITEMS: Mutex<StatusItems> = Mutex::new(StatusItems::DEFAULT);
static ALERTS_ON: Mutex<bool> = Mutex::new(true);
static ALERT_CONFIG: Mutex<Option<AlertConfig>> = Mutex::new(None);
static PINNED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// 当前的状态栏 / 托盘显示项
pub fn status_items() -> StatusItems {
    *STATUS_ITEMS.lock().unwrap()
}

/// 设置并持久化显示项
pub fn set_status_items(items: StatusItems) {
    *STATUS_ITEMS.lock().unwrap() = items;
    imp::save_status_items(items.0 as i64);
}

/// CLI 采样模式（--dump-json）下抑制系统通知派发：设置照常读取、告警照常判定，
/// 但不弹出系统通知（投递开关在 `alert::observe_tick` 经 `alerts_on` 检查）
static ALERT_DELIVERY_SUPPRESSED: AtomicBool = AtomicBool::new(false);

/// 抑制告警系统通知派发（仅 CLI 进程调用，不落盘、不改变用户设置）
pub(crate) fn suppress_alert_delivery() {
    ALERT_DELIVERY_SUPPRESSED.store(true, Ordering::Relaxed);
}

/// 阈值告警通知是否开启（CLI 模式下恒为 false，仅影响派发不影响判定）
pub fn alerts_on() -> bool {
    !ALERT_DELIVERY_SUPPRESSED.load(Ordering::Relaxed) && *ALERTS_ON.lock().unwrap()
}

/// 设置并持久化告警通知开关（全局派发闸门；按 kind 的启用开关见 `AlertConfig`）
pub fn set_alerts_on(on: bool) {
    *ALERTS_ON.lock().unwrap() = on;
    imp::save_alerts(on);
}

/// 当前告警规则配置（首次调用时从持久化读取并缓存）
pub fn alert_config() -> AlertConfig {
    let mut guard = ALERT_CONFIG.lock().unwrap();
    if let Some(cfg) = *guard {
        return cfg;
    }
    let cfg = alert_config_from_raw(imp::raw_alert_fields());
    *guard = Some(cfg);
    cfg
}

/// 设置并持久化告警规则配置（自动 clamp 到合理范围）
#[allow(dead_code)] // 跨 worker 接口，UI 下一波接入
pub fn set_alert_config(cfg: AlertConfig) {
    let cfg = cfg.clamped();
    *ALERT_CONFIG.lock().unwrap() = Some(cfg);
    imp::save_alert_config(&cfg);
}

/// 关注名单（进程名关键词，小写）
pub fn pinned() -> Vec<String> {
    PINNED.lock().unwrap().clone()
}

/// 设置并持久化关注名单（关键词小写、去空白与重复，用逗号分隔存储）
pub fn set_pinned(list: Vec<String>) {
    let mut out: Vec<String> = Vec::new();
    for k in list.iter().map(|k| k.trim().to_lowercase()) {
        if !k.is_empty() && !out.contains(&k) {
            out.push(k);
        }
    }
    imp::save_pinned(&out.join(","));
    *PINNED.lock().unwrap() = out;
}

/// 启动装配：恢复显示项、告警开关与关注名单（历史窗口由 sampler 在其自身启动时读取）
pub(crate) fn init_runtime() {
    if let Some(mask) = raw_status_items().and_then(|m| u8::try_from(m).ok()) {
        if mask != 0 && (mask & !StatusItems::VALID_MASK) == 0 {
            *STATUS_ITEMS.lock().unwrap() = StatusItems(mask);
        }
    }
    if let Some(v) = raw_alerts() {
        *ALERTS_ON.lock().unwrap() = v != 0;
    }
    *ALERT_CONFIG.lock().unwrap() = Some(alert_config_from_raw(imp::raw_alert_fields()));
    if let Some(s) = raw_pinned() {
        let list = s
            .split(',')
            .map(|k| k.trim().to_lowercase())
            .filter(|k| !k.is_empty())
            .collect();
        *PINNED.lock().unwrap() = list;
    }
}

/// 历史窗口下标校验：范围基于 `sampler::HIST_WINDOWS` 长度，避免硬编码数字
fn valid_hist_window_index(v: i64) -> Option<usize> {
    usize::try_from(v)
        .ok()
        .filter(|i| *i < crate::sampler::HIST_WINDOWS.len())
}

/// 历史窗口选项的下标（0 两分钟 / 1 十分钟 / 2 三十分钟）；未设置或非法返回 None
pub(crate) fn load_hist_window() -> Option<usize> {
    raw_hist_window().and_then(valid_hist_window_index)
}

/// 保存历史窗口选项下标
pub(crate) fn save_hist_window(index: usize) {
    imp::save_hist_window(index as i64);
}

/// 启动时读回亮暗双槽底色与透明度；未设置 / 缺失项为 None（由 UI 用默认预设补齐）
pub(crate) fn load_skin_prefs() -> SkinPrefs {
    skin_prefs_from_raw(raw_skin_fields())
}

/// 启动时读回主题外观选择；键缺失或值非法返回 None
pub(crate) fn load_theme_choice() -> Option<ThemeChoice> {
    match raw_theme_choice()? {
        0 => Some(ThemeChoice::System),
        1 => Some(ThemeChoice::Light),
        2 => Some(ThemeChoice::Dark),
        _ => None,
    }
}

/// 启动时读回语言选择；键缺失或值非法返回 None
pub(crate) fn load_lang_choice() -> Option<LangChoice> {
    match raw_lang_choice()? {
        0 => Some(LangChoice::System),
        1 => Some(LangChoice::Zh),
        2 => Some(LangChoice::En),
        _ => None,
    }
}

/// 启动时读回速率单位；键缺失或值非法返回 None
pub(crate) fn load_speed_unit() -> Option<SpeedUnit> {
    match raw_speed_unit()? {
        0 => Some(SpeedUnit::Bytes),
        1 => Some(SpeedUnit::Bits),
        _ => None,
    }
}

/// 保存速率单位（测速视图切换时调用）
pub(crate) fn save_speed_unit(unit: SpeedUnit) {
    let index: i64 = match unit {
        SpeedUnit::Bytes => 0,
        SpeedUnit::Bits => 1,
    };
    imp::save_speed_unit(index);
}

/// 保存语言选择（设置切换时调用）
pub(crate) fn save_lang_choice(choice: LangChoice) {
    let index: i64 = match choice {
        LangChoice::System => 0,
        LangChoice::Zh => 1,
        LangChoice::En => 2,
    };
    imp::save_lang_choice(index);
}

/// 保存底色到当前极性槽（色块点击时调用；不覆盖另一极性槽）
pub(crate) fn save_skin_base(base: [f32; 3]) {
    imp::save_skin_base(pack_base(base), base_is_light(&base));
}

/// 保存透明度（滑条拖动时调用；不改变任何底色槽）
pub(crate) fn save_skin_alpha(alpha: f32) {
    imp::save_skin_alpha(alpha.clamp(0.3, 1.0) as f64);
}

/// 保存主题外观选择（设置切换时调用）
pub(crate) fn save_theme_choice(choice: ThemeChoice) {
    let index: i64 = match choice {
        ThemeChoice::System => 0,
        ThemeChoice::Light => 1,
        ThemeChoice::Dark => 2,
    };
    imp::save_theme_choice(index);
}

/// 底色 RGB 0..1 → 0xRRGGBB
fn pack_base(base: [f32; 3]) -> i64 {
    let ch = |v: f32| ((v * 255.0).round().clamp(0.0, 255.0)) as i64;
    (ch(base[0]) << 16) | (ch(base[1]) << 8) | ch(base[2])
}

/// 0xRRGGBB → 底色 RGB 0..1
fn unpack_base(v: i64) -> [f32; 3] {
    [
        ((v >> 16) & 0xff) as f32 / 255.0,
        ((v >> 8) & 0xff) as f32 / 255.0,
        (v & 0xff) as f32 / 255.0,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kv_text_parsing_trims_and_ignores_garbage_lines() {
        let m = parse_kv_text(" skinBase = 0x112233 \n\nnot-a-pair\nskinAlpha=0.8200\nskinBase=42");
        assert_eq!(m.get("skinBase").map(String::as_str), Some("42"));
        assert_eq!(m.get("skinAlpha").map(String::as_str), Some("0.8200"));
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn kv_text_serialization_is_sorted_and_round_trips() {
        let mut m = HashMap::new();
        m.insert("b".to_string(), "2".to_string());
        m.insert("a".to_string(), "1".to_string());
        assert_eq!(serialize_kv_map(&m), "a=1\nb=2");
        assert_eq!(parse_kv_text(&serialize_kv_map(&m)), m);
        assert_eq!(serialize_kv_map(&HashMap::new()), "");
    }

    #[test]
    fn alert_config_from_raw_defaults_when_missing() {
        assert_eq!(
            alert_config_from_raw(AlertRaw::default()),
            AlertConfig::default()
        );
    }

    #[test]
    fn alert_config_kv_parses_values_and_falls_back_on_invalid() {
        let text = "alertCpuPct=75.5\nalertCpuSustainSecs=30\nalertMemSustainSecs=bad\n\
alertDiskFreeLowPct=15\nalertCooldownSecs=600\nalertCpuEnabled=1\n\
alertMemEnabled=0\nalertDiskEnabled=1\n";
        let cfg = alert_config_from_kv_text(text);
        assert_eq!(cfg.cpu_pct, 75.5);
        assert_eq!(cfg.cpu_sustain_secs, 30);
        assert_eq!(
            cfg.mem_sustain_secs,
            AlertConfig::default().mem_sustain_secs
        );
        assert_eq!(cfg.disk_free_low_pct, 15.0);
        assert_eq!(cfg.cooldown_secs, 600);
        assert!(cfg.cpu_enabled);
        assert!(!cfg.mem_enabled);
        assert!(cfg.disk_enabled);

        // 越界 / 负值 / NaN：clamp 或回退默认，绝不产生非法配置
        let bad = "alertCpuPct=999\nalertCpuSustainSecs=-5\nalertDiskFreeLowPct=NaN\n\
alertCooldownSecs=-1\nalertCpuEnabled=0\n";
        let cfg = alert_config_from_kv_text(bad);
        assert_eq!(cfg.cpu_pct, 100.0);
        assert_eq!(
            cfg.cpu_sustain_secs,
            AlertConfig::default().cpu_sustain_secs
        );
        assert_eq!(
            cfg.disk_free_low_pct,
            AlertConfig::default().disk_free_low_pct
        );
        assert_eq!(cfg.cooldown_secs, AlertConfig::default().cooldown_secs);
        assert!(!cfg.cpu_enabled);
    }

    #[test]
    fn hist_window_index_bound_tracks_hist_windows_len() {
        let n = crate::sampler::HIST_WINDOWS.len() as i64;
        assert_eq!(valid_hist_window_index(0), Some(0));
        assert_eq!(valid_hist_window_index(n - 1), Some((n - 1) as usize));
        assert_eq!(valid_hist_window_index(n), None);
        assert_eq!(valid_hist_window_index(-1), None);
    }

    #[test]
    fn status_items_never_allow_empty_mask() {
        let all_off = StatusItems::DEFAULT;
        let mut left = all_off;
        for k in StatusKind::ALL {
            if let Some(next) = left.with(k, false) {
                left = next;
            }
        }
        assert!(left.enabled().next().is_some());
        assert_eq!(StatusItems::DEFAULT.enabled().count(), 3);
    }

    #[test]
    fn status_items_new_text_items_default_off_and_toggle() {
        assert!(!StatusItems::DEFAULT.has(StatusKind::CpuText));
        assert!(!StatusItems::DEFAULT.has(StatusKind::MemText));
        let items = StatusItems::DEFAULT
            .with(StatusKind::CpuText, true)
            .and_then(|i| i.with(StatusKind::MemText, true))
            .unwrap();
        assert!(items.has(StatusKind::CpuText));
        assert!(items.has(StatusKind::MemText));
        assert_eq!(items.enabled().count(), 5);
        // 合法位掩码覆盖全部显示项（新增项纳入持久化校验）
        let all_bits = StatusKind::ALL.iter().fold(0u8, |m, k| m | k.bit());
        assert_eq!(StatusItems::VALID_MASK, all_bits);
        assert!(StatusKind::ALL.iter().all(|k| !k.label().is_empty()));
    }

    #[test]
    fn skin_prefs_reads_two_slots_independently() {
        let dark = pack_base([0.0, 0.0, 0.0]);
        let light = pack_base([0.937, 0.941, 0.957]);
        let p = skin_prefs_from_raw(SkinRaw {
            skin_base: Some(dark),
            skin_base_dark: Some(dark),
            skin_base_light: Some(light),
            skin_alpha: Some(0.5),
        });
        assert_eq!(p.dark_base, Some(unpack_base(dark)));
        assert_eq!(p.light_base, Some(unpack_base(light)));
        assert_eq!(p.alpha, Some(0.5));
        assert_ne!(p.dark_base, p.light_base);
        // 透明度越界夹紧，缺失时为 None
        let clamped = skin_prefs_from_raw(SkinRaw {
            skin_alpha: Some(5.0),
            ..Default::default()
        });
        assert_eq!(clamped.alpha, Some(1.0));
        assert!(clamped.dark_base.is_none() && clamped.light_base.is_none());
    }

    #[test]
    fn skin_prefs_migrates_legacy_single_slot_by_polarity() {
        let light = pack_base([0.937, 0.941, 0.957]);
        let p = skin_prefs_from_raw(SkinRaw {
            skin_base: Some(light),
            ..Default::default()
        });
        assert!(base_is_light(
            &p.light_base.expect("旧亮色底色应迁入亮色槽")
        ));
        assert!(p.dark_base.is_none());

        let dark = pack_base([0.0, 0.0, 0.0]);
        let p2 = skin_prefs_from_raw(SkinRaw {
            skin_base: Some(light),
            skin_base_dark: Some(dark),
            ..Default::default()
        });
        assert_eq!(p2.dark_base, Some(unpack_base(dark)));
        assert_eq!(p2.light_base, Some(unpack_base(light)));
        // 新键优先于旧单槽同极性值
        let dark2 = pack_base([0.102, 0.078, 0.063]);
        let p3 = skin_prefs_from_raw(SkinRaw {
            skin_base: Some(dark),
            skin_base_dark: Some(dark2),
            ..Default::default()
        });
        assert_eq!(p3.dark_base, Some(unpack_base(dark2)));
    }
}
