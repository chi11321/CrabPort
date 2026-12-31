//! Lightweight, process-wide internationalization (i18n) shared across every
//! CrabPort crate (`crabport-ui`, `crabport-agent`, etc.).
//!
//! Why not `rust-i18n`?
//! `rust-i18n` generates a crate-local proc-macro backend that expands all
//! `N_locales × N_keys` (~7,300) entries into inline map-insertion code inside
//! every crate that invokes `i18n!`. With both `crabport-ui` and
//! `crabport-agent` invoking it, that produced two identical 1.17 MB machine-
//! code functions plus duplicate string tables (~3 MB total).
//!
//! Instead, `crabport-core/build.rs` compresses each `crabport-ui/i18n/*.toml`
//! with raw DEFLATE (~103 KB total across all 9 locales). At runtime:
//! - Only `"en"` (fallback) and the active locale are lazily decompressed and
//!   parsed on first use (sub-millisecond).
//! - Each loaded locale is cached once in a lock-free [`OnceLock`] so `t!(key)`
//!   performs a single atomic load + hash lookup and returns
//!   `Cow::Borrowed(&'static str)` with zero heap allocations on hot UI render
//!   frames.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::{Display, Write as _};
use std::io::Read;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use flate2::read::DeflateDecoder;

include!(concat!(env!("OUT_DIR"), "/i18n_blobs.rs"));

type LocaleTable = HashMap<Box<str>, &'static str>;

static ACTIVE_LOCALE_IDX: AtomicUsize = AtomicUsize::new(FALLBACK_IDX);
static LOADED_TABLES: OnceLock<Vec<OnceLock<LocaleTable>>> = OnceLock::new();

fn table_slots() -> &'static [OnceLock<LocaleTable>] {
    LOADED_TABLES.get_or_init(|| (0..LOCALES.len()).map(|_| OnceLock::new()).collect())
}

fn load_locale_table(idx: usize) -> &'static LocaleTable {
    let slots = table_slots();
    slots[idx].get_or_init(|| {
        let (code, compressed) = LOCALES[idx];
        let mut decoder = DeflateDecoder::new(compressed);
        let mut raw = String::new();
        if let Err(err) = decoder.read_to_string(&mut raw) {
            tracing::error!("i18n: failed to decompress locale '{code}': {err}");
            return HashMap::new();
        }
        parse_locale_toml(&raw, code)
    })
}

fn parse_locale_toml(src: &str, code: &str) -> LocaleTable {
    let value: toml::Value = match toml::from_str(src) {
        Ok(v) => v,
        Err(err) => {
            tracing::error!("i18n: failed to parse locale '{code}' TOML: {err}");
            return HashMap::new();
        }
    };
    let mut map = HashMap::new();
    let mut prefix = String::new();
    flatten_toml(&value, &mut prefix, &mut map);
    map
}

fn flatten_toml(value: &toml::Value, prefix: &mut String, out: &mut LocaleTable) {
    match value {
        toml::Value::Table(table) => {
            let saved_len = prefix.len();
            for (k, v) in table {
                if saved_len > 0 {
                    prefix.push('.');
                }
                prefix.push_str(k);
                flatten_toml(v, prefix, out);
                prefix.truncate(saved_len);
            }
        }
        toml::Value::String(s) => {
            let leaked: &'static str = Box::leak(s.clone().into_boxed_str());
            out.insert(prefix.clone().into_boxed_str(), leaked);
        }
        _ => {}
    }
}

/// Resolve a user/OS locale tag (e.g. `"zh-CN"`, `"zh_cn"`, `"en-US"`, `"ja"`)
/// to an index in [`LOCALES`], falling back to English (`FALLBACK_IDX`).
fn resolve_locale_index(tag: &str) -> usize {
    let trimmed = tag.trim();
    if trimmed.is_empty() {
        return FALLBACK_IDX;
    }
    // 1. Exact match (fast path for configured tags like "zh-CN", "en", "ja").
    if let Some(i) = LOCALES.iter().position(|(code, _)| *code == trimmed) {
        return i;
    }
    // 2. Case-insensitive match with `_` normalized to `-`.
    let norm = trimmed.replace('_', "-");
    if let Some(i) = LOCALES
        .iter()
        .position(|(code, _)| code.eq_ignore_ascii_case(&norm))
    {
        return i;
    }
    // 3. Language-prefix match (e.g. "en-US" → "en", "ja-JP" → "ja").
    if let Some(lang) = norm.split('-').next() {
        if let Some(i) = LOCALES
            .iter()
            .position(|(code, _)| code.eq_ignore_ascii_case(lang))
        {
            return i;
        }
    }
    FALLBACK_IDX
}

/// Set the process-wide active locale. Unknown locales fall back to `"en"`.
pub fn set_locale(locale: &str) {
    let idx = resolve_locale_index(locale);
    ACTIVE_LOCALE_IDX.store(idx, Ordering::Relaxed);
    // Warm up the selected locale immediately so the first frame after a
    // language switch doesn't pay decompression latency mid-paint.
    let _ = load_locale_table(idx);
}

/// Return the currently active locale tag (e.g. `"en"`, `"zh-CN"`).
pub fn locale() -> &'static str {
    let idx = ACTIVE_LOCALE_IDX.load(Ordering::Relaxed);
    LOCALES.get(idx).map_or("en", |(code, _)| *code)
}

/// Return all bundled locale tags in deterministic sorted order.
pub fn available_locales() -> Vec<&'static str> {
    LOCALES.iter().map(|(code, _)| *code).collect()
}

/// Look up `key` in the active locale, falling back to `"en"`, and finally to
/// `key` itself when missing. Zero heap allocations for any existing key.
pub fn translate(key: &str) -> Cow<'static, str> {
    let idx = ACTIVE_LOCALE_IDX.load(Ordering::Relaxed);
    if let Some(&val) = load_locale_table(idx).get(key) {
        return Cow::Borrowed(val);
    }
    if idx != FALLBACK_IDX {
        if let Some(&val) = load_locale_table(FALLBACK_IDX).get(key) {
            return Cow::Borrowed(val);
        }
    }
    Cow::Owned(key.to_owned())
}

/// Look up `key` and substitute `%{name}` placeholders using `args`.
pub fn translate_with(key: &str, args: &[(&str, &dyn Display)]) -> Cow<'static, str> {
    let template = translate(key);
    if args.is_empty() || !template.contains("%{") {
        return template;
    }
    let mut out = String::with_capacity(template.len() + 16);
    let mut rest = template.as_ref();
    while let Some(open) = rest.find("%{") {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 2..];
        if let Some(close) = after_open.find('}') {
            let placeholder = &after_open[..close];
            if let Some((_, val)) = args.iter().find(|(name, _)| *name == placeholder) {
                let _ = write!(&mut out, "{val}");
            } else {
                out.push_str("%{");
                out.push_str(placeholder);
                out.push('}');
            }
            rest = &after_open[close + 1..];
        } else {
            out.push_str(&rest[open..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// Translate a dot-separated key in the active locale, with optional `%{name}`
/// placeholder interpolation.
///
/// ```ignore
/// use crabport_core::t;
/// let title = t!("sidebar.sessions");
/// let msg = t!("ai_panel.tool_unknown", name = tool_name);
/// ```
#[macro_export]
macro_rules! t {
    ($key:expr $(,)?) => {
        $crate::i18n::translate($key)
    };
    ($key:expr, $($name:ident = $val:expr),+ $(,)?) => {
        $crate::i18n::translate_with(
            $key,
            &[$((stringify!($name), &$val as &dyn ::std::fmt::Display)),+],
        )
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn extract_placeholders(s: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let mut rest = s;
        while let Some(open) = rest.find("%{") {
            let after = &rest[open + 2..];
            if let Some(close) = after.find('}') {
                out.insert(after[..close].to_string());
                rest = &after[close + 1..];
            } else {
                break;
            }
        }
        out
    }

    #[test]
    fn all_bundled_locales_decompress_and_match_en_keys_and_placeholders() {
        assert!(LOCALES.len() >= 9, "expected all 9 bundled locales");
        let en = load_locale_table(FALLBACK_IDX);
        assert!(!en.is_empty(), "en locale must not be empty");
        let en_keys: BTreeSet<&str> = en.keys().map(|k| k.as_ref()).collect();

        for (idx, (code, _)) in LOCALES.iter().enumerate() {
            let table = load_locale_table(idx);
            let keys: BTreeSet<&str> = table.keys().map(|k| k.as_ref()).collect();
            let missing: Vec<&&str> = en_keys.difference(&keys).collect();
            let extra: Vec<&&str> = keys.difference(&en_keys).collect();
            assert!(
                missing.is_empty() && extra.is_empty(),
                "locale '{code}' key mismatch: missing={missing:?}, extra={extra:?}"
            );
            for (k, &en_val) in en {
                let val = table[k];
                assert_eq!(
                    extract_placeholders(en_val),
                    extract_placeholders(val),
                    "locale '{code}' placeholder mismatch on key '{k}'"
                );
            }
        }
    }

    #[test]
    fn translate_interpolates_placeholders_and_falls_back_cleanly() {
        assert_eq!(
            translate_with("ai_panel.tool_unknown", &[("name", &"foo_tool")]),
            // Works regardless of whichever locale a parallel test set.
            translate("ai_panel.tool_unknown").replace("%{name}", "foo_tool")
        );
        assert_eq!(
            translate("nonexistent.missing.key.xyz"),
            "nonexistent.missing.key.xyz"
        );
    }

    #[test]
    fn locale_resolution_handles_case_underscore_and_prefix() {
        assert_eq!(LOCALES[resolve_locale_index("zh-CN")].0, "zh-CN");
        assert_eq!(LOCALES[resolve_locale_index("zh_cn")].0, "zh-CN");
        assert_eq!(LOCALES[resolve_locale_index("en-US")].0, "en");
        assert_eq!(LOCALES[resolve_locale_index("ja-JP")].0, "ja");
        assert_eq!(LOCALES[resolve_locale_index("unknown-XX")].0, "en");
    }
}
