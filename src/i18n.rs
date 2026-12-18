//! 界面国际化：中文 / 英文。默认跟随系统首选语言（非中文一律回退英文），设置视图可手动切换。
//! 文案直接写成 `tr("中文", "English")`，运行时按当前语言返回对应字符串。

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

use crate::prefs;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    Zh,
    En,
}

/// 语言选择：跟随系统 / 中文 / English（设置视图可切换）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LangChoice {
    System,
    Zh,
    En,
}

impl LangChoice {
    /// 段选控件的展示顺序
    pub const ALL: [LangChoice; 3] = [Self::System, Self::Zh, Self::En];

    pub fn label(self) -> &'static str {
        match self {
            Self::System => tr("跟随系统", "System"),
            Self::Zh => "中文",
            Self::En => "English",
        }
    }

    /// 显式 match 而非 position().unwrap()：将来追加枚举值时不会 panic
    pub fn index(self) -> usize {
        match self {
            Self::System => 0,
            Self::Zh => 1,
            Self::En => 2,
        }
    }

    pub fn from_index(ix: usize) -> Self {
        match ix {
            1 => Self::Zh,
            2 => Self::En,
            _ => Self::System,
        }
    }
}

/// 当前语言选择（0 跟随系统 / 1 中文 / 2 English）：原子读写，
/// 渲染路径每次取语言不再争用互斥锁
static CHOICE: AtomicU8 = AtomicU8::new(0);

/// 当前生效语言的缓存（`UNSET` 表示需要按 choice / 系统语言重算）。
/// `set_choice` / `init` 会立即置为 `UNSET`，保证切换后下一次 `tr` 立即生效
const LANG_UNSET: u8 = 0xFF;
const LANG_ZH: u8 = 0;
const LANG_EN: u8 = 1;
static CURRENT_LANG: AtomicU8 = AtomicU8::new(LANG_UNSET);

pub fn choice() -> LangChoice {
    LangChoice::from_index(CHOICE.load(Ordering::Relaxed) as usize)
}

/// 切换语言并持久化（设置视图调用）
pub fn set_choice(choice: LangChoice) {
    CHOICE.store(choice.index() as u8, Ordering::Relaxed);
    CURRENT_LANG.store(LANG_UNSET, Ordering::Relaxed);
    prefs::save_lang_choice(choice);
}

/// 启动装配：恢复持久化的语言选择（未持久化过默认跟随系统）
pub fn init() {
    if let Some(choice) = prefs::load_lang_choice() {
        CHOICE.store(choice.index() as u8, Ordering::Relaxed);
        CURRENT_LANG.store(LANG_UNSET, Ordering::Relaxed);
    }
}

/// 把语言选择解析为生效语言（跟随系统时取系统首选语言，已用 OnceLock 缓存）
fn resolve_lang(choice: LangChoice) -> Lang {
    match choice {
        LangChoice::Zh => Lang::Zh,
        LangChoice::En => Lang::En,
        LangChoice::System => system_lang(),
    }
}

/// 当前生效的语言（命中缓存时只做一次原子读）
pub fn lang() -> Lang {
    let cached = CURRENT_LANG.load(Ordering::Relaxed);
    if cached == LANG_ZH {
        return Lang::Zh;
    }
    if cached == LANG_EN {
        return Lang::En;
    }
    let resolved = resolve_lang(choice());
    CURRENT_LANG.store(
        match resolved {
            Lang::Zh => LANG_ZH,
            Lang::En => LANG_EN,
        },
        Ordering::Relaxed,
    );
    resolved
}

/// 系统首选语言只在首次取用时读取一次
/// macOS：NSLocale（调用不便频繁进行）
#[cfg(target_os = "macos")]
fn system_lang() -> Lang {
    static SYSTEM: OnceLock<Lang> = OnceLock::new();
    *SYSTEM.get_or_init(|| {
        let first = objc2_foundation::NSLocale::preferredLanguages()
            .firstObject()
            .map(|s| s.to_string())
            .unwrap_or_default();
        if first.starts_with("zh") {
            Lang::Zh
        } else {
            Lang::En
        }
    })
}

/// Windows：sys-locale 读 UI 语言（如 zh-CN / en-US）
#[cfg(target_os = "windows")]
fn system_lang() -> Lang {
    static SYSTEM: OnceLock<Lang> = OnceLock::new();
    *SYSTEM.get_or_init(|| {
        match sys_locale::get_locale() {
            Some(locale) if locale.to_lowercase().starts_with("zh") => Lang::Zh,
            _ => Lang::En,
        }
    })
}

/// 按当前语言选取文案（热路径：原子读缓存，不取锁）
pub fn tr(zh: &'static str, en: &'static str) -> &'static str {
    match lang() {
        Lang::Zh => zh,
        Lang::En => en,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choice_index_roundtrip() {
        for c in LangChoice::ALL {
            assert_eq!(LangChoice::from_index(c.index()), c);
        }
        // 越界下标回退到跟随系统
        assert_eq!(LangChoice::from_index(99), LangChoice::System);
    }

    #[test]
    fn resolve_fixed_choices() {
        assert_eq!(resolve_lang(LangChoice::Zh), Lang::Zh);
        assert_eq!(resolve_lang(LangChoice::En), Lang::En);
    }
}
