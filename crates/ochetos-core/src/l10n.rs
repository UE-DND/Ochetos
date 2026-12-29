use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{LazyLock, PoisonError, RwLock};

const EN_JSON: &str = include_str!("../../../assets/locales/en.json");
const ZH_HANS_JSON: &str = include_str!("../../../assets/locales/zh-Hans.json");

/// User-selectable application display language.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AppLanguage {
    #[default]
    #[serde(rename = "system")]
    System,
    #[serde(rename = "zh-Hans")]
    ZhHans,
    #[serde(rename = "en")]
    English,
}

impl AppLanguage {
    /// Resolves to either `"en"` or `"zh-Hans"`.
    #[must_use]
    pub fn resolved_code(self) -> &'static str {
        match self {
            Self::ZhHans => "zh-Hans",
            Self::English => "en",
            Self::System => {
                let sys = sys_locale::get_locale().unwrap_or_default();
                Self::resolve_from_tag(&sys)
            }
        }
    }

    fn resolve_from_tag(tag: &str) -> &'static str {
        let mut parts = tag.split(['-', '_', '.', '@']);
        if !parts
            .next()
            .is_some_and(|language| language.eq_ignore_ascii_case("zh"))
        {
            return "en";
        }
        for part in parts {
            if part.len() == 1 {
                break;
            }
            match part.to_ascii_lowercase().as_str() {
                "hans" => return "zh-Hans",
                "hant" | "tw" | "hk" | "mo" => return "en",
                _ => {}
            }
        }
        "zh-Hans"
    }
}

struct Catalogs {
    en: HashMap<String, String>,
    zh_hans: HashMap<String, String>,
}

static CATALOGS: LazyLock<Catalogs> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "en.json is embedded and validated at test time"
    )]
    let en: HashMap<String, String> =
        serde_json::from_str(EN_JSON).expect("valid embedded en.json locale");
    #[expect(
        clippy::expect_used,
        reason = "zh-Hans.json is embedded and validated at test time"
    )]
    let zh_hans: HashMap<String, String> =
        serde_json::from_str(ZH_HANS_JSON).expect("valid embedded zh-Hans.json locale");
    Catalogs { en, zh_hans }
});

static CURRENT_LANGUAGE: RwLock<AppLanguage> = RwLock::new(AppLanguage::System);

/// Returns the active runtime language override.
#[must_use]
pub fn language() -> AppLanguage {
    *CURRENT_LANGUAGE
        .read()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Updates the active runtime language override.
pub fn set_language(lang: AppLanguage) {
    *CURRENT_LANGUAGE
        .write()
        .unwrap_or_else(PoisonError::into_inner) = lang;
}

/// Translates `key` using the current active language and resolves platform tokens.
#[must_use]
pub fn tr(key: &str) -> String {
    tr_with_lang(key, language())
}

/// Translates `key` for a specific [`AppLanguage`] and resolves platform tokens.
#[must_use]
pub fn tr_with_lang(key: &str, lang: AppLanguage) -> String {
    #[cfg(target_os = "macos")]
    let key = match key {
        "settings.cli.notInstalled" => "settings.cli.notInstalled.macOS",
        "settings.updates.error.incompatible" => "settings.updates.error.incompatible.macOS",
        _ => key,
    };
    let code = lang.resolved_code();
    let template = lookup_raw(key, code).unwrap_or(key);
    resolve_platform_tokens(template, code)
}

/// Translates `key` with positional `{0}`, `{1}`, ... arguments.
#[must_use]
pub fn tr_args(key: &str, args: &[&str]) -> String {
    tr_args_with_lang(key, args, language())
}

/// Translates `key` for `lang` with positional `{0}`, `{1}`, ... arguments.
#[must_use]
pub fn tr_args_with_lang(key: &str, args: &[&str], lang: AppLanguage) -> String {
    // Only expand tokens in the template. File names and tool output can
    // themselves contain literal braces or the text of another placeholder.
    let template = tr_with_lang(key, lang);
    let mut text = String::with_capacity(template.len());
    let mut rest = template.as_str();
    while let Some((prefix, tail)) = rest.split_once('{') {
        text.push_str(prefix);
        if let Some((number, after)) = tail.split_once('}')
            && let Ok(index) = number.parse::<usize>()
            && let Some(value) = args.get(index)
        {
            text.push_str(value);
            rest = after;
        } else {
            text.push('{');
            rest = tail;
        }
    }
    text.push_str(rest);
    text
}

/// Formats a byte count in binary units for the workbench and CLI.
#[must_use]
pub fn byte_count(bytes: usize) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KiB", bytes as f64 / 1024.),
        _ => format!("{:.1} MiB", bytes as f64 / 1_048_576.),
    }
}

/// Translates a plural key (`key.one` / `key.other`) for `count` and replaces `{0}`.
#[must_use]
pub fn tr_plural(key: &str, count: usize) -> String {
    let suffix = if count == 1 { "one" } else { "other" };
    let full_key = format!("{key}.{suffix}");
    let count_str = count.to_string();
    tr_args(&full_key, &[&count_str])
}

fn lookup_raw<'a>(key: &str, code: &str) -> Option<&'a str> {
    let map = if code == "zh-Hans" {
        &CATALOGS.zh_hans
    } else {
        &CATALOGS.en
    };
    map.get(key)
        .or_else(|| CATALOGS.en.get(key))
        .map(String::as_str)
}

fn resolve_platform_tokens(template: &str, code: &str) -> String {
    let file_manager = match (cfg!(target_os = "macos"), code == "zh-Hans") {
        (true, true) => "访达",
        (true, false) => "Finder",
        (false, true) => "文件资源管理器",
        (false, false) => "File Explorer",
    };
    let (mod_key, shift_mod, mod_alt) = if cfg!(target_os = "macos") {
        ("⌘", "⇧⌘", "⌘⌥")
    } else {
        ("Ctrl+", "Ctrl+Shift+", "Ctrl+Alt+")
    };
    if !template.contains('{') {
        return template.to_owned();
    }
    template
        .replace("{fileManager}", file_manager)
        .replace("{shiftMod}", shift_mod)
        .replace("{modAlt}", mod_alt)
        .replace("{mod}", mod_key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn en_and_zh_hans_have_identical_keys_and_placeholders() {
        let en_keys: BTreeSet<&String> = CATALOGS.en.keys().collect();
        let zh_keys: BTreeSet<&String> = CATALOGS.zh_hans.keys().collect();
        assert_eq!(en_keys, zh_keys);

        for key in en_keys {
            let en_ph = extract_placeholders(&CATALOGS.en[key]);
            let zh_ph = extract_placeholders(&CATALOGS.zh_hans[key]);
            assert_eq!(
                en_ph, zh_ph,
                "Placeholder mismatch for {key}: en={en_ph:?}, zh={zh_ph:?}"
            );
        }
    }

    fn extract_placeholders(s: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let mut rest = s;
        while let Some(start) = rest.find('{') {
            if let Some(end) = rest[start + 1..].find('}') {
                out.insert(rest[start..=start + 1 + end].to_string());
                rest = &rest[start + 2 + end..];
            } else {
                break;
            }
        }
        out
    }

    #[test]
    fn file_names_and_tool_output_are_not_reinterpreted_as_placeholders() {
        let text = tr_args_with_lang(
            "error.configLoad",
            &["folder/{1}.json", "bad {0}"],
            AppLanguage::English,
        );
        assert_eq!(text, "Could not load settings at folder/{1}.json. bad {0}");
    }

    #[test]
    fn script_precedes_region_and_locale_extensions_do_not_override_it() {
        for tag in ["zh-Hans-HK", "zh_CN.UTF-8", "zh-CN-u-co-stroke-x-mo"] {
            assert_eq!(AppLanguage::resolve_from_tag(tag), "zh-Hans");
        }
        for tag in ["zh-Hant-CN", "zh_TW", "zhx", "en-US"] {
            assert_eq!(AppLanguage::resolve_from_tag(tag), "en");
        }
    }

    #[test]
    fn formats_positional_and_plural_messages_in_both_languages() {
        assert_eq!(
            tr_args_with_lang("core.cmake.opBuild", &["app"], AppLanguage::English),
            "Building app"
        );
        assert_eq!(
            tr_args_with_lang("core.cmake.opBuild", &["app"], AppLanguage::ZhHans),
            "构建 app"
        );
        set_language(AppLanguage::English);
        assert_eq!(tr_plural("devices.subtitle.probeCount", 1), "1 probe");
        assert_eq!(tr_plural("devices.subtitle.probeCount", 5), "5 probes");
        assert_eq!(
            tr_plural("devices.subtitle.serialCount", 1),
            "1 serial port"
        );
        assert_eq!(
            tr_plural("devices.subtitle.serialCount", 0),
            "0 serial ports"
        );
        assert_eq!(tr_plural("devices.subtitle.dfuCount", 2), "2 DFU");
        set_language(AppLanguage::ZhHans);
        assert_eq!(tr_plural("devices.subtitle.probeCount", 1), "1 个探针");
        assert_eq!(tr_plural("devices.subtitle.serialCount", 2), "2 个串口");
        assert_eq!(tr_plural("devices.subtitle.dfuCount", 1), "1 个 DFU");
        set_language(AppLanguage::System);
    }
}
