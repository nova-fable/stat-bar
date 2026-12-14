//! 设置持久化：底色 / 透明度 / 主题外观选择 / 语言选择，重启后恢复。
//! 后端按平台：macOS 走 NSUserDefaults；Windows 走 %APPDATA% 下的键值文本文件。
//! 公开接口在两个平台上完全一致。

use std::sync::Mutex;

use crate::fmt::SpeedUnit;
use crate::i18n::{LangChoice, tr};
use crate::ui::{PanelSkin, ThemeChoice};

use imp::{
    raw_alerts, raw_hist_window, raw_lang_choice, raw_pinned, raw_skin_alpha, raw_skin_base,
    raw_speed_unit, raw_status_items, raw_theme_choice,
};

/// 底色（0xRRGGBB 打包整数）
const KEY_SKIN_BASE: &str = "skinBase";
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

/// macOS 后端：NSUserDefaults（原实现，逻辑不变）
#[cfg(target_os = "macos")]
mod imp {
    use super::{
        KEY_ALERTS, KEY_HIST_WINDOW, KEY_LANG_CHOICE, KEY_PINNED, KEY_SKIN_ALPHA, KEY_SKIN_BASE,
        KEY_SPEED_UNIT, KEY_STATUS_ITEMS, KEY_THEME_CHOICE,
    };
    use objc2_foundation::{NSUserDefaults, NSString};

    /// objc2 0.6 的 NSInteger 是 isize（64 位平台为 8 字节）
    type NSInteger = isize;

    /// 键是否存在
    fn has(key: &str) -> bool {
        NSUserDefaults::standardUserDefaults()
            .objectForKey(&NSString::from_str(key))
            .is_some()
    }

    fn int(key: &str) -> NSInteger {
        NSUserDefaults::standardUserDefaults()
            .integerForKey(&NSString::from_str(key))
    }

    fn double(key: &str) -> f64 {
        NSUserDefaults::standardUserDefaults()
            .doubleForKey(&NSString::from_str(key))
    }

    fn set_int(key: &str, v: NSInteger) {
        NSUserDefaults::standardUserDefaults()
            .setInteger_forKey(v, &NSString::from_str(key));
    }

    fn set_double(key: &str, v: f64) {
        NSUserDefaults::standardUserDefaults()
            .setDouble_forKey(v, &NSString::from_str(key));
    }

    pub(super) fn raw_skin_base() -> Option<i64> {
        has(KEY_SKIN_BASE).then(|| int(KEY_SKIN_BASE) as i64)
    }

    pub(super) fn raw_skin_alpha() -> Option<f64> {
        has(KEY_SKIN_ALPHA).then(|| double(KEY_SKIN_ALPHA))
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

    pub(super) fn save_skin(base: i64, alpha: f64) {
        set_int(KEY_SKIN_BASE, base as NSInteger);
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

/// Windows 后端：%APPDATA%\StatBar\prefs.txt 键值文本（每行 key=value），
/// 全量读改写，值量极少（4 个键）无需引入序列化依赖
#[cfg(target_os = "windows")]
mod imp {
    use std::collections::HashMap;
    use std::path::PathBuf;

    /// 配置文件路径（%APPDATA% 不可用时返回 None，所有读写退化为空操作）
    fn path() -> Option<PathBuf> {
        std::env::var_os("APPDATA")
            .map(|d| PathBuf::from(d).join("StatBar").join("prefs.txt"))
    }

    /// 读取全部键值对；文件不存在或无法解析视为空
    fn read_map() -> HashMap<String, String> {
        let Some(p) = path() else {
            return HashMap::new();
        };
        let Ok(text) = std::fs::read_to_string(p) else {
            return HashMap::new();
        };
        text.lines()
            .filter_map(|line| line.split_once('='))
            .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
            .collect()
    }

    /// 写回全部键值对
    fn write_map(map: &HashMap<String, String>) {
        let Some(p) = path() else {
            return;
        };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let mut keys: Vec<&String> = map.keys().collect();
        keys.sort();
        let text = keys
            .iter()
            .map(|k| format!("{}={}", k, map[*k]))
            .collect::<Vec<_>>()
            .join("\n");
        let _ = std::fs::write(p, text);
    }

    fn get(key: &str) -> Option<String> {
        read_map().get(key).cloned()
    }

    fn set(key: &str, value: String) {
        let mut map = read_map();
        map.insert(key.to_string(), value);
        write_map(&map);
    }

    pub(super) fn raw_skin_base() -> Option<i64> {
        get(super::KEY_SKIN_BASE).and_then(|v| v.parse().ok())
    }

    pub(super) fn raw_skin_alpha() -> Option<f64> {
        get(super::KEY_SKIN_ALPHA).and_then(|v| v.parse().ok())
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

    pub(super) fn save_skin(base: i64, alpha: f64) {
        set(super::KEY_SKIN_BASE, base.to_string());
        set(super::KEY_SKIN_ALPHA, format!("{alpha:.4}"));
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
}

impl StatusKind {
    /// 设置页开关的展示顺序（也是菜单栏从左到右的绘制顺序）
    pub const ALL: [StatusKind; 4] = [Self::Cpu, Self::Mem, Self::Net, Self::Disk];

    pub fn label(self) -> &'static str {
        match self {
            Self::Cpu => tr("CPU 趋势", "CPU trend"),
            Self::Mem => tr("内存条", "Memory bar"),
            Self::Net => tr("网速", "Network"),
            Self::Disk => tr("磁盘 IO", "Disk I/O"),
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
    /// 默认：CPU 趋势 + 内存条 + 网速（磁盘 IO 需要用户主动开启）
    pub const DEFAULT: StatusItems = StatusItems(0b0111);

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

/// 阈值告警通知是否开启
pub fn alerts_on() -> bool {
    *ALERTS_ON.lock().unwrap()
}

/// 设置并持久化告警通知开关
pub fn set_alerts_on(on: bool) {
    *ALERTS_ON.lock().unwrap() = on;
    imp::save_alerts(on);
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
        if mask != 0 && mask < 0b1_0000 {
            *STATUS_ITEMS.lock().unwrap() = StatusItems(mask);
        }
    }
    if let Some(v) = raw_alerts() {
        *ALERTS_ON.lock().unwrap() = v != 0;
    }
    if let Some(s) = raw_pinned() {
        let list = s
            .split(',')
            .map(|k| k.trim().to_lowercase())
            .filter(|k| !k.is_empty())
            .collect();
        *PINNED.lock().unwrap() = list;
    }
}

/// 历史窗口选项的下标（0 两分钟 / 1 十分钟 / 2 三十分钟）；未设置或非法返回 None
pub(crate) fn load_hist_window() -> Option<usize> {
    raw_hist_window().and_then(|v| usize::try_from(v).ok()).filter(|v| *v < 3)
}

/// 保存历史窗口选项下标
pub(crate) fn save_hist_window(index: usize) {
    imp::save_hist_window(index as i64);
}

/// 启动时读回底色与透明度；键缺失时返回 None（保持内置默认）
pub(crate) fn load_skin() -> Option<PanelSkin> {
    Some(PanelSkin {
        base: unpack_base(raw_skin_base()?),
        alpha: (raw_skin_alpha()? as f32).clamp(0.3, 1.0),
    })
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

/// 保存底色与透明度（色块点击 / 滑条拖动时调用）
pub(crate) fn save_skin(skin: PanelSkin) {
    imp::save_skin(pack_base(skin.base), skin.alpha as f64);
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
