/// Lowercased, underscore-separated language keys mapped to canonical codes.
const LANGUAGE_ALIASES: &[(&str, &str)] = &[
    ("chinese", "cn"),
    ("cn", "cn"),
    ("chinesesimplified", "zhhans"),
    ("chinese_simplified", "zhhans"),
    ("zhhans", "zhhans"),
    ("chinesetraditional", "zhhant"),
    ("chinese_traditional", "zhhant"),
    ("zhhant", "zhhant"),
    ("german", "de"),
    ("de", "de"),
    ("english", "en"),
    ("en", "en"),
    ("spanish", "es"),
    ("es", "es"),
    ("spanish_mexico", "esmx"),
    ("esmx", "esmx"),
    ("french", "fr"),
    ("fr", "fr"),
    ("italian", "it"),
    ("it", "it"),
    ("japanese", "ja"),
    ("ja", "ja"),
    ("korean", "ko"),
    ("ko", "ko"),
    ("polish", "pl"),
    ("pl", "pl"),
    ("portuguese_brazil", "ptbr"),
    ("ptbr", "ptbr"),
    ("russian", "ru"),
    ("ru", "ru"),
];

const LANGUAGE_DISPLAY_NAMES: &[(&str, &str)] = &[
    ("cn", "Chinese"),
    ("zhhans", "ChineseSimplified"),
    ("zhhant", "ChineseTraditional"),
    ("de", "German"),
    ("en", "English"),
    ("es", "Spanish"),
    ("esmx", "Spanish_Mexico"),
    ("fr", "French"),
    ("it", "Italian"),
    ("ja", "Japanese"),
    ("ko", "Korean"),
    ("pl", "Polish"),
    ("ptbr", "Portuguese_Brazil"),
    ("ru", "Russian"),
];

pub const LANGUAGE_DISPLAY_ORDER: [&str; 14] = [
    "Chinese",
    "ChineseSimplified",
    "ChineseTraditional",
    "German",
    "English",
    "Spanish",
    "Spanish_Mexico",
    "French",
    "Italian",
    "Japanese",
    "Korean",
    "Polish",
    "Portuguese_Brazil",
    "Russian",
];

pub const LOCALIZED_SIGNATURE_TABLE_TYPES: &[(&str, &str)] = &[
    ("DESC", "dlstrings"),
    ("ITXT", "dlstrings"),
    ("FULL", "strings"),
    ("NNAM", "strings"),
    ("SHRT", "strings"),
    ("NAM1", "ilstrings"),
    ("RNAM", "strings"),
];

/// Record-scoped overrides on top of `LOCALIZED_SIGNATURE_TABLE_TYPES`, keyed by (record, subrecord).
pub const LOCALIZED_RECORD_SIGNATURE_TABLE_TYPES: &[((&str, &str), &str)] = &[
    (("LSCR", "DESC"), "strings"),
    (("TERM", "ITXT"), "strings"),
    (("TERM", "RNAM"), "strings"),
    (("MESG", "DESC"), "strings"),
    (("MESG", "ITXT"), "strings"),
    (("BOOK", "CNAM"), "dlstrings"),
    (("QUST", "CNAM"), "dlstrings"),
];

fn normalize_language(language: Option<&str>) -> Option<String> {
    let language = language.filter(|language| !language.trim().is_empty())?;
    let key = language.trim().to_lowercase().replace(['-', ' '], "_");
    Some(
        LANGUAGE_ALIASES
            .iter()
            .find(|(alias, _)| *alias == key)
            .map_or(key.clone(), |(_, code)| code.to_string()),
    )
}

pub fn language_code(language: Option<&str>) -> String {
    normalize_language(language).unwrap_or_else(|| "en".to_string())
}

pub fn language_display_name(language: Option<&str>) -> String {
    let Some(code) = normalize_language(language) else {
        return "English".to_string();
    };
    LANGUAGE_DISPLAY_NAMES
        .iter()
        .find(|(known, _)| *known == code)
        .map_or(code.clone(), |(_, name)| name.to_string())
}

/// Exact-code lookup (no normalisation); unknown codes pass through. Used for codes already stored
/// canonical in `LocalizedStringsState`.
pub fn display_name_for_code(code: &str) -> &str {
    LANGUAGE_DISPLAY_NAMES.iter().find(|(known, _)| *known == code).map_or(code, |(_, name)| *name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_codes_follow_baseline_normalisation() {
        assert_eq!(language_code(None), "en");
        assert_eq!(language_code(Some("")), "en");
        assert_eq!(language_code(Some("Chinese")), "cn");
        assert_eq!(language_code(Some(" Chinese Simplified ")), "zhhans");
        assert_eq!(language_code(Some("Portuguese_Brazil")), "ptbr");
        assert_eq!(language_code(Some("pt-br")), "pt_br");
        assert_eq!(language_code(Some("XX")), "xx");
    }
}
