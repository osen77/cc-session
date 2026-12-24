//! Interface language: Chinese by default, English on request.
//!
//! Order: `CCS_LANG`, then `language` in config.toml, then Chinese. The system locale is
//! deliberately not consulted, so the same command reads the same on every device.

use std::sync::atomic::{AtomicU8, Ordering};

pub mod help;

/// One-off override, for a single command or a script that parses the output.
pub const LANG_ENV: &str = "CCS_LANG";

/// A language the interface can be shown in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    Zh,
    En,
}

impl Language {
    /// Accepts the short code and the usual locale spellings (`zh_CN.UTF-8`, `en-US`).
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim().to_ascii_lowercase();
        match value.split(['-', '_', '.']).next()? {
            "zh" => Some(Self::Zh),
            "en" => Some(Self::En),
            _ => None,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Zh => "zh",
            Self::En => "en",
        }
    }
}

const UNSET: u8 = 0;
static CURRENT: AtomicU8 = AtomicU8::new(UNSET);

/// The language in effect. Resolved once per process.
pub fn current() -> Language {
    match CURRENT.load(Ordering::Relaxed) {
        1 => Language::Zh,
        2 => Language::En,
        _ => {
            let language = resolve(std::env::var(LANG_ENV).ok(), configured());
            set(language);
            language
        }
    }
}

/// Switch the language for the rest of this process.
pub fn set(language: Language) {
    let value = match language {
        Language::Zh => 1,
        Language::En => 2,
    };
    CURRENT.store(value, Ordering::Relaxed);
}

pub fn is_zh() -> bool {
    current() == Language::Zh
}

fn resolve(env: Option<String>, configured: Option<String>) -> Language {
    [env, configured]
        .into_iter()
        .flatten()
        .find_map(|value| Language::parse(&value))
        .unwrap_or(Language::Zh)
}

/// Reads only the one key: help must work even when the rest of the file is broken.
fn configured() -> Option<String> {
    let path = crate::config::ConfigManager::filter_config_path().ok()?;
    let table: toml::Table = std::fs::read_to_string(path).ok()?.parse().ok()?;
    Some(table.get("language")?.as_str()?.to_string())
}

/// Format a message in the current language: `tr!("已保存 {n} 项", "Saved {n} items")`.
/// Arguments after the two texts apply to both.
#[macro_export]
macro_rules! tr {
    ($zh:literal, $en:literal $(, $($arg:tt)*)?) => {
        if $crate::i18n::is_zh() {
            format!($zh $(, $($arg)*)?)
        } else {
            format!($en $(, $($arg)*)?)
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_chinese_and_env_wins_over_config() {
        let some = |value: &str| Some(value.to_string());
        assert_eq!(resolve(None, None), Language::Zh);
        assert_eq!(resolve(None, some("en")), Language::En);
        assert_eq!(resolve(some("zh"), some("en")), Language::Zh);
        assert_eq!(resolve(some("en_US.UTF-8"), None), Language::En);
        // An unusable value falls through instead of failing the command.
        assert_eq!(resolve(some("fr"), some("en")), Language::En);
        assert_eq!(resolve(some(""), some("fr")), Language::Zh);
    }
}
