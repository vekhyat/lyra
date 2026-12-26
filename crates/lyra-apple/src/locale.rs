//! Storefront and catalog language (`GET /v1/storefronts/{id}`).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use crate::wire::RawStorefront;

static SYSTEM_LANGUAGE_TAG: LazyLock<Option<String>> = LazyLock::new(|| {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(raw) = std::env::var(key)
            && let Some(tag) = locale_to_bcp47(&raw)
        {
            return Some(tag);
        }
    }
    None
});

static STOREFRONT_LANGS: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn cached_storefront_language(storefront: &str) -> Option<String> {
    crate::lock(&STOREFRONT_LANGS).get(storefront).cloned()
}

pub(crate) fn remember_storefront_language(storefront: &str, tag: &str) {
    if !storefront.is_empty() && !tag.is_empty() {
        crate::lock(&STOREFRONT_LANGS).insert(storefront.to_string(), tag.to_string());
    }
}

pub(crate) struct Cache {
    pub storefront: String,
    pub tag: String,
}

pub(crate) fn resolve_storefront(
    configured: &str,
    signed_in: bool,
    account: Option<&str>,
) -> lyra_core::Result<String> {
    let configured = configured.trim();
    if !configured.is_empty() {
        return Ok(crate::encode_segment(configured));
    }
    if !signed_in {
        return Ok("us".into());
    }
    match account.map(str::trim).filter(|code| !code.is_empty()) {
        Some(code) => Ok(crate::encode_segment(code)),
        None => Err(lyra_core::Error::Other(
            "account storefront is not loaded".into(),
        )),
    }
}

/// `en_IN.UTF-8` → `en-IN`, `zh-Hans-CN` → `zh-Hans-CN`. `C` and `POSIX` are not language tags.
pub(crate) fn locale_to_bcp47(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("C") || raw.eq_ignore_ascii_case("POSIX") {
        return None;
    }
    let token = raw.split(['.', '@']).next().unwrap_or("");
    let mut parts = token.split(['_', '-']).filter(|p| !p.is_empty());
    let lang = parts.next()?.to_ascii_lowercase();
    if lang.len() < 2 || !lang.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    match parts.next() {
        Some(part) if part.len() == 4 && part.bytes().all(|b| b.is_ascii_alphabetic()) => {
            let mut chars = part.chars();
            let first = chars.next()?.to_ascii_uppercase();
            let script = format!("{first}{}", chars.as_str().to_ascii_lowercase());
            match parts.next() {
                Some(region)
                    if region.len() == 2 && region.bytes().all(|b| b.is_ascii_alphabetic()) =>
                {
                    Some(format!("{lang}-{script}-{}", region.to_ascii_uppercase()))
                }
                _ => Some(format!("{lang}-{script}")),
            }
        }
        Some(region) if region.len() == 2 && region.bytes().all(|b| b.is_ascii_alphabetic()) => {
            Some(format!("{lang}-{}", region.to_ascii_uppercase()))
        }
        _ => Some(lang),
    }
}

pub(crate) fn system_language_tag() -> Option<&'static str> {
    SYSTEM_LANGUAGE_TAG.as_deref()
}

pub(crate) fn fallback_language(storefront: &str) -> Option<&'static str> {
    Some(match storefront.trim().to_ascii_lowercase().as_str() {
        "us" => "en-US",
        "gb" | "ie" => "en-GB",
        "in" => "en-IN",
        "au" | "nz" => "en-AU",
        "ca" => "en-CA",
        "jp" => "ja-JP",
        "kr" => "ko-KR",
        "de" | "at" => "de-DE",
        "fr" => "fr-FR",
        "es" => "es-ES",
        "mx" => "es-MX",
        "br" => "pt-BR",
        "pt" => "pt-PT",
        "it" => "it-IT",
        "nl" => "nl-NL",
        "se" => "sv-SE",
        "no" => "no-NO",
        "dk" => "da-DK",
        "fi" => "fi-FI",
        "tw" => "zh-Hant-TW",
        "hk" => "zh-Hant-HK",
        "cn" => "zh-Hans-CN",
        "ru" => "ru-RU",
        "tr" => "tr-TR",
        _ => return None,
    })
}

pub(crate) fn language_from_storefront(
    system: Option<&str>,
    fallback: Option<&str>,
    sf: Option<&RawStorefront>,
) -> String {
    let default_tag = sf
        .and_then(|s| s.attributes.default_language_tag.as_deref())
        .or(fallback);
    let supported: Vec<&str> = sf
        .map(|s| {
            s.attributes
                .supported_language_tags
                .iter()
                .map(String::as_str)
                .collect()
        })
        .unwrap_or_default();
    pick_language(system, default_tag, &supported)
}

pub(crate) fn pick_language(
    system: Option<&str>,
    default_tag: Option<&str>,
    supported: &[&str],
) -> String {
    let system = system.map(str::trim).filter(|t| !t.is_empty());
    if !supported.is_empty() {
        if let Some(sys) = system {
            if let Some(&hit) = supported.iter().find(|t| same_tag(t, sys)) {
                return hit.to_string();
            }
            if let Some(&hit) = match_chinese_tag(sys, supported) {
                return hit.to_string();
            }
        }
        if let Some(def) = default_tag.map(str::trim).filter(|t| !t.is_empty()) {
            return def.to_string();
        }
    }
    if let Some(sys) = system {
        return sys.to_string();
    }
    default_tag
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or("en-US")
        .to_string()
}

fn match_chinese_tag<'a>(sys: &str, supported: &'a [&'a str]) -> Option<&'a &'a str> {
    let norm = sys.trim().replace('_', "-").to_ascii_lowercase();
    let candidates: &[&str] = match norm.as_str() {
        "zh" | "zh-cn" | "zh-sg" | "zh-hans" | "zh-hans-cn" | "zh-hans-sg" => {
            &["zh-hans-cn", "zh-hans", "zh-cn"]
        }
        "zh-tw" | "zh-hant-tw" => &["zh-hant-tw", "zh-hant-hk", "zh-hant", "zh-tw"],
        "zh-hk" | "zh-mo" | "zh-hant" | "zh-hant-hk" | "zh-hant-mo" => {
            &["zh-hant-hk", "zh-hant-tw", "zh-hant", "zh-hk"]
        }
        _ => return None,
    };
    for cand in candidates {
        if let Some(hit) = supported.iter().find(|t| same_tag(t, cand)) {
            return Some(hit);
        }
    }
    None
}

fn same_tag(left: &str, right: &str) -> bool {
    let (l, r) = (left.trim().as_bytes(), right.trim().as_bytes());
    l.len() == r.len()
        && l.iter().zip(r.iter()).all(|(&a, &b)| {
            let norm = |c: u8| {
                if c == b'_' {
                    b'-'
                } else {
                    c.to_ascii_lowercase()
                }
            };
            norm(a) == norm(b)
        })
}

pub(crate) fn catalog_pairs<'a>(
    tag: &'a str,
    query: &[(&'a str, &'a str)],
) -> Vec<(&'a str, &'a str)> {
    let mut pairs = Vec::with_capacity(query.len() + 1);
    if !tag.is_empty() {
        pairs.push(("l", tag));
    }
    pairs.extend(query.iter().copied().filter(|&(k, _)| k != "l"));
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::ApiPage;

    #[test]
    fn storefront_does_not_invent_us_for_a_signed_in_account() {
        assert_eq!(resolve_storefront("", false, None).unwrap(), "us");
        assert_eq!(resolve_storefront("  in ", true, Some("us")).unwrap(), "in");
        assert_eq!(resolve_storefront("", true, Some("gb")).unwrap(), "gb");
        let missing = resolve_storefront("", true, None).unwrap_err();
        assert!(missing.to_string().contains("storefront"));
        assert_eq!(
            resolve_storefront("", true, Some("  "))
                .unwrap_err()
                .to_string(),
            missing.to_string()
        );
    }

    #[test]
    fn locale_tags_follow_the_storefront_list() {
        assert_eq!(locale_to_bcp47("en_IN.UTF-8").as_deref(), Some("en-IN"));
        assert_eq!(locale_to_bcp47("en-us").as_deref(), Some("en-US"));
        assert_eq!(locale_to_bcp47("fr").as_deref(), Some("fr"));
        assert_eq!(locale_to_bcp47("C"), None);
        assert_eq!(locale_to_bcp47("POSIX"), None);
        assert_eq!(locale_to_bcp47(""), None);

        let supported = ["en-GB", "hi-IN"];
        assert_eq!(
            pick_language(Some("hi_IN"), Some("en-GB"), &supported),
            "hi-IN"
        );
        assert_eq!(
            pick_language(Some("fr-FR"), Some("en-GB"), &supported),
            "en-GB"
        );
        assert_eq!(pick_language(None, Some("en-GB"), &supported), "en-GB");
        assert_eq!(pick_language(Some("hi-IN"), None, &[]), "hi-IN");
        assert_eq!(pick_language(None, Some("ja-JP"), &[]), "ja-JP");
        assert_eq!(locale_to_bcp47("zh_CN.UTF-8").as_deref(), Some("zh-CN"));
        assert_eq!(locale_to_bcp47("zh-Hans-CN").as_deref(), Some("zh-Hans-CN"));
        let us_supported = ["en-US", "es-MX", "zh-Hans-CN", "zh-Hant-TW"];
        assert_eq!(
            pick_language(Some("zh-CN"), Some("en-US"), &us_supported),
            "zh-Hans-CN"
        );
        assert_eq!(
            pick_language(Some("zh-TW"), Some("en-US"), &us_supported),
            "zh-Hant-TW"
        );
        assert_eq!(
            pick_language(Some("zh-Hans-SG"), Some("en-US"), &us_supported),
            "zh-Hans-CN"
        );
        assert_eq!(
            pick_language(Some("zh-Hant-MO"), Some("en-US"), &us_supported),
            "zh-Hant-TW"
        );
        assert_eq!(fallback_language("jp"), Some("ja-JP"));
        assert_eq!(fallback_language("zz"), None);
    }

    #[test]
    fn storefront_resource_picks_a_supported_language() {
        let page: ApiPage<RawStorefront> =
            serde_json::from_str(&crate::fixture("storefront.json")).unwrap();
        let sf = page.data.first();
        assert_eq!(
            language_from_storefront(Some("hi-IN"), Some("en-US"), sf),
            "hi-IN"
        );
        assert_eq!(
            language_from_storefront(Some("fr-FR"), Some("en-US"), sf),
            "en-GB"
        );
        assert_eq!(language_from_storefront(None, Some("en-US"), sf), "en-GB");
    }

    #[test]
    fn catalog_queries_send_l_and_ignore_a_caller_language() {
        let pairs = catalog_pairs(
            "hi-IN",
            &[("term", "daft"), ("l", "en-US"), ("limit", "25")],
        );
        assert_eq!(
            pairs,
            vec![("l", "hi-IN"), ("term", "daft"), ("limit", "25")]
        );
    }
}
