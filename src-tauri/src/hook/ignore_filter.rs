//! The `ignore_urls` of `hook.conf.toml`: addresses that Pouch leaves alone.
//! Their files neither answer nor get saved.
//!
//! The name of the field says how an entry is compared:
//!
//! | Field          | Compared with     | `*` stands for           |
//! |----------------|-------------------|--------------------------|
//! | `suffix`       | host              | (it covers all subdomains) |
//! | `wildcard`     | host              | anything without a dot   |
//! | `url_wildcard` | the whole address | anything                 |
//! | `url_regex`    | any part of the address | (a regular expression) |
//!
//! Addresses are compared in their normal form: the host in lower case, no
//! default port and no `#fragment`.

use std::sync::RwLock;

use regex::Regex;
use serde::Deserialize;
use tracing::warn;
use url::Url;

/// On-disk schema for a single entry in `hook.conf.toml`'s `ignore_urls`
/// array. Untagged: the present field name selects the variant. Each variant
/// uses `deny_unknown_fields` so an entry that mixes variant keys (e.g.
/// `{ "suffix": "...", "wildcard": "..." }`) fails to match any single variant
/// and the whole `ignore_urls` value falls through to the loader's warn-and-
/// drop path. `comment` is schema-only and never consulted at runtime.
#[derive(Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum IgnoreEntry {
    /// Host suffix, includes the apex (`gstatic.com` matches `gstatic.com`
    /// **and** `fonts.gstatic.com`).
    Suffix {
        suffix: String,
        #[serde(default)]
        #[allow(dead_code)] // schema-only legacy field (TOML uses `#` comments instead)
        comment: Option<String>,
    },
    /// Host glob; `*` matches a single label segment and does **not** cross `.`.
    Wildcard {
        wildcard: String,
        #[serde(default)]
        #[allow(dead_code)]
        comment: Option<String>,
    },
    /// URL glob; `*` matches anything, `/` included. Auto-anchored.
    UrlWildcard {
        url_wildcard: String,
        #[serde(default)]
        #[allow(dead_code)]
        comment: Option<String>,
    },
    /// Full-URL `regex::Regex`. **Not** auto-anchored.
    UrlRegex {
        url_regex: String,
        #[serde(default)]
        #[allow(dead_code)]
        comment: Option<String>,
    },
}

/// Compiled runtime form of a single ignore rule. Built once at startup via
/// [`compile_entries`].
#[derive(Debug)]
pub enum IgnoreMatcher {
    /// `suffix` — host equals the suffix, or ends with `.<suffix>` (apex
    /// included). Stored as the lowercased host string; cheaper than a regex.
    HostSuffix(String),
    /// `wildcard` — host glob compiled to a host-level regex (`*` = `[^.]*`).
    HostRegex(Regex),
    /// `url_wildcard` (auto-anchored, `*` = `.*`) and `url_regex` (raw, no
    /// auto-anchor) both flatten into a full-URL regex.
    UrlRegex(Regex),
}

/// Process-wide compiled matchers, populated by [`set_matchers`]. Wrapped in a
/// `RwLock` so the Reload path can atomically replace the rule set at runtime
/// (`std::sync::RwLock` keeps zero new dependencies; readers hit the hot path
/// — `is_ignored` — and writers run only on startup / explicit reload, so
/// reader contention is essentially nil).
///
/// Stays empty (`Vec::new()`) until the first [`set_matchers`] call; readers
/// short-circuit on the empty vec.
static IGNORE_MATCHERS: RwLock<Vec<IgnoreMatcher>> = RwLock::new(Vec::new());

/// Convert a host glob (`*.google.com`, `ads.*.com`) into an anchored regex
/// where `*` only matches a single label segment (no `.`).
fn host_glob_to_regex(glob: &str) -> String {
    let mut out = String::with_capacity(glob.len() + 8);
    out.push('^');
    for ch in glob.chars() {
        match ch {
            '*' => out.push_str("[^.]*"),
            '.' | '\\' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '^' | '$' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out.push('$');
    out
}

/// Convert a URL glob (`https://example.com/api/*`) into an anchored regex
/// where `*` matches any characters (including `/`). All other regex meta is
/// escaped.
fn url_glob_to_regex(glob: &str) -> String {
    let mut out = String::with_capacity(glob.len() + 8);
    out.push('^');
    for ch in glob.chars() {
        match ch {
            '*' => out.push_str(".*"),
            '.' | '\\' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '^' | '$' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out.push('$');
    out
}

/// Compile a list of [`IgnoreEntry`] into runtime matchers, logging and
/// skipping any individual entry that fails (empty pattern, invalid regex).
/// Always returns the successfully compiled subset; never errors out.
pub fn compile_entries(entries: &[IgnoreEntry]) -> Vec<IgnoreMatcher> {
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry {
            IgnoreEntry::Suffix { suffix, .. } => {
                let trimmed = suffix.trim();
                if trimmed.is_empty() {
                    warn!(
                        target: "hook",
                        "[ignore_filter] skipping ignore_urls entry with empty `suffix`"
                    );
                    continue;
                }
                out.push(IgnoreMatcher::HostSuffix(trimmed.to_ascii_lowercase()));
            }
            IgnoreEntry::Wildcard { wildcard, .. } => {
                let trimmed = wildcard.trim();
                if trimmed.is_empty() {
                    warn!(
                        target: "hook",
                        "[ignore_filter] skipping ignore_urls entry with empty `wildcard`"
                    );
                    continue;
                }
                let re_src = host_glob_to_regex(&trimmed.to_ascii_lowercase());
                match Regex::new(&re_src) {
                    Ok(re) => out.push(IgnoreMatcher::HostRegex(re)),
                    Err(e) => warn!(
                        target: "hook",
                        "[ignore_filter] skipping invalid host wildcard {:?}: {}",
                        trimmed, e
                    ),
                }
            }
            IgnoreEntry::UrlWildcard { url_wildcard, .. } => {
                let trimmed = url_wildcard.trim();
                if trimmed.is_empty() {
                    warn!(
                        target: "hook",
                        "[ignore_filter] skipping ignore_urls entry with empty `url_wildcard`"
                    );
                    continue;
                }
                let re_src = url_glob_to_regex(trimmed);
                match Regex::new(&re_src) {
                    Ok(re) => out.push(IgnoreMatcher::UrlRegex(re)),
                    Err(e) => warn!(
                        target: "hook",
                        "[ignore_filter] skipping invalid url_wildcard {:?}: {}",
                        trimmed, e
                    ),
                }
            }
            IgnoreEntry::UrlRegex { url_regex, .. } => {
                let trimmed = url_regex.trim();
                if trimmed.is_empty() {
                    warn!(
                        target: "hook",
                        "[ignore_filter] skipping ignore_urls entry with empty `url_regex`"
                    );
                    continue;
                }
                match Regex::new(trimmed) {
                    Ok(re) => out.push(IgnoreMatcher::UrlRegex(re)),
                    Err(e) => warn!(
                        target: "hook",
                        "[ignore_filter] skipping invalid url_regex {:?}: {}",
                        trimmed, e
                    ),
                }
            }
        }
    }
    out
}

/// Install (or replace) the compiled matcher set process-wide. Used both at
/// startup and by the runtime Reload path — calling twice atomically swaps in
/// the freshly-compiled rule set under a short write-lock window. A poisoned
/// lock (panic in another thread while holding the write guard, which the
/// reader never does) is logged and dropped — `is_ignored` already treats a
/// poisoned read as "no rules", so a one-off poison never escalates into a
/// process kill.
pub fn set_matchers(entries: &[IgnoreEntry]) {
    let compiled = compile_entries(entries);
    match IGNORE_MATCHERS.write() {
        Ok(mut guard) => {
            *guard = compiled;
        }
        Err(e) => warn!(
            target: "hook",
            "[ignore_filter] set_matchers: write lock poisoned: {e}"
        ),
    }
}

impl IgnoreMatcher {
    fn matches(&self, url: &Url) -> bool {
        let host = url.host_str().unwrap_or_default();
        match self {
            IgnoreMatcher::HostSuffix(suffix) => host
                .strip_suffix(suffix.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('.')),
            IgnoreMatcher::HostRegex(re) => re.is_match(host),
            IgnoreMatcher::UrlRegex(re) => re.is_match(url.as_str()),
        }
    }
}

/// Whether the user listed this address. Without a list, or if the lock is
/// poisoned, none is.
pub fn is_ignored(url: &Url) -> bool {
    IGNORE_MATCHERS
        .read()
        .is_ok_and(|matchers| matchers.iter().any(|matcher| matcher.matches(url)))
}

/// The current rules as a text that changes when they do.
#[cfg(target_os = "macos")]
pub fn fingerprint() -> String {
    IGNORE_MATCHERS
        .read()
        .map(|matchers| format!("{matchers:?}"))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Compile a single-entry JSON snippet to its sole matcher; panics on
    /// parse / compile failure so the test name surfaces the error directly.
    fn matcher(json: &str) -> IgnoreMatcher {
        let entries: Vec<IgnoreEntry> =
            serde_json::from_str(&format!("[{}]", json)).expect("parse entry");
        compile_entries(&entries)
            .into_iter()
            .next()
            .expect("compile produced no matcher")
    }

    fn hits(matcher: &IgnoreMatcher, url: &str) -> bool {
        matcher.matches(&Url::parse(url).unwrap())
    }

    // --- suffix --------------------------------------------------------------

    #[test]
    fn suffix_matches_apex() {
        assert!(hits(
            &matcher(r#"{"suffix":"gstatic.com"}"#),
            "https://gstatic.com/x"
        ));
    }

    #[test]
    fn suffix_matches_subdomain() {
        assert!(hits(
            &matcher(r#"{"suffix":"gstatic.com"}"#),
            "https://fonts.gstatic.com/x"
        ));
    }

    #[test]
    fn suffix_rejects_substring_prefix() {
        assert!(!hits(
            &matcher(r#"{"suffix":"gstatic.com"}"#),
            "https://notgstatic.com/x"
        ));
    }

    #[test]
    fn suffix_rejects_evil_suffix() {
        assert!(!hits(
            &matcher(r#"{"suffix":"gstatic.com"}"#),
            "https://gstatic.com.evil/x"
        ));
    }

    #[test]
    fn suffix_matches_with_port() {
        assert!(hits(
            &matcher(r#"{"suffix":"gstatic.com"}"#),
            "https://gstatic.com:443/x"
        ));
    }

    // --- wildcard ------------------------------------------------------------

    #[test]
    fn wildcard_matches_subdomain() {
        assert!(hits(
            &matcher(r#"{"wildcard":"*.google.com"}"#),
            "https://x.google.com/y"
        ));
    }

    #[test]
    fn wildcard_strict_excludes_apex() {
        assert!(!hits(
            &matcher(r#"{"wildcard":"*.google.com"}"#),
            "https://google.com/y"
        ));
    }

    #[test]
    fn wildcard_middle_label() {
        assert!(hits(
            &matcher(r#"{"wildcard":"ads.*.com"}"#),
            "https://ads.foo.com/x"
        ));
    }

    #[test]
    fn wildcard_does_not_cross_dot() {
        assert!(!hits(
            &matcher(r#"{"wildcard":"ads.*.com"}"#),
            "https://ads.foo.bar.com/x"
        ));
    }

    // --- url_wildcard --------------------------------------------------------

    #[test]
    fn url_wildcard_matches_path_segment() {
        assert!(hits(
            &matcher(r#"{"url_wildcard":"https://example.com/api/*"}"#),
            "https://example.com/api/foo"
        ));
    }

    #[test]
    fn url_wildcard_crosses_slash() {
        assert!(hits(
            &matcher(r#"{"url_wildcard":"https://example.com/api/*"}"#),
            "https://example.com/api/foo/bar"
        ));
    }

    #[test]
    fn url_wildcard_matches_deep_path() {
        assert!(hits(
            &matcher(r#"{"url_wildcard":"https://ipecho.io/*"}"#),
            "https://ipecho.io/tools/q-data.json"
        ));
    }

    #[test]
    fn url_wildcard_covers_the_whole_address() {
        let site = matcher(r#"{"url_wildcard":"https://ipecho.io/*"}"#);
        assert!(hits(&site, "https://ipecho.io"));
        assert!(!hits(&site, "http://ipecho.io/"));
        let folder = matcher(r#"{"url_wildcard":"https://ipecho.io/tools/*"}"#);
        assert!(hits(&folder, "https://ipecho.io/tools/"));
        assert!(!hits(&folder, "https://ipecho.io/tools"));
        assert!(!hits(&folder, "https://ipecho.io/old/tools/a"));
    }

    /// The proxy sees every address with its port.
    #[test]
    fn url_rules_do_not_see_the_usual_port() {
        let rule = matcher(r#"{"url_regex":"^https://example\\.com/$"}"#);
        assert!(hits(&rule, "https://example.com:443/"));
        assert!(!hits(&rule, "https://example.com:8443/"));
    }

    // --- url_regex -----------------------------------------------------------

    #[test]
    fn url_regex_matches_user_pattern() {
        assert!(hits(
            &matcher(r#"{"url_regex":"^https://example\\.com/track/.*"}"#),
            "https://example.com/track/abc"
        ));
    }
}
