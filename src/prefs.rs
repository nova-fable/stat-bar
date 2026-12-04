//! 设置持久化：底色 / 透明度 / 主题外观选择 / 语言选择，重启后恢复。
//! 后端按平台：macOS 走 NSUserDefaults；Windows 走 %APPDATA% 下的键值文本文件。
//! 公开接口在两个平台上完全一致。

use crate::fmt::SpeedUnit;
use crate::i18n::LangChoice;
use crate::ui::{PanelSkin, ThemeChoice};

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

/// macOS 后端：NSUserDefaults（原实现，逻辑不变）
#[cfg(target_os = "macos")]
mod imp {
    use super::{KEY_LANG_CHOICE, KEY_SKIN_ALPHA, KEY_SKIN_BASE, KEY_SPEED_UNIT, KEY_THEME_CHOICE};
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

use imp::{raw_lang_choice, raw_skin_alpha, raw_skin_base, raw_speed_unit, raw_theme_choice};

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
