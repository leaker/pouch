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

use std::sync::OnceLock;

use regex::Regex;
use toml::de::DeValue;
use url::{Host, Url};

/// The list, once the config file has been read.
static RULES: OnceLock<Vec<Rule>> = OnceLock::new();

/// Use this list from now on.
pub(crate) fn set(rules: Vec<Rule>) {
    let _ = RULES.set(rules);
}

/// Whether the user listed this address.
pub(crate) fn is_ignored(url: &Url) -> bool {
    RULES
        .get()
        .is_some_and(|rules| rules.iter().any(|rule| rule.matches(url)))
}

/// The list as a text that changes when the list does.
#[cfg(target_os = "macos")]
pub(crate) fn fingerprint() -> String {
    format!("{:?}", RULES.get().map_or(&[][..], Vec::as_slice))
}

/// An entry of the list.
#[derive(Debug)]
pub(crate) enum Rule {
    /// A host and everything below it.
    Below(String),
    Host(Regex),
    Address(Regex),
}

impl Rule {
    /// Understand an entry such as `{ suffix = "example.com" }`, or say what
    /// the user has to change. A rule that could never apply is a mistake too.
    pub(crate) fn new(entry: &DeValue) -> Result<Self, String> {
        let fields: Vec<_> = entry
            .as_table()
            .into_iter()
            .flat_map(|table| table.iter())
            .map(|(name, value)| (name.get_ref().as_ref(), value.get_ref().as_str()))
            // Files converted from the JSON of version 1 can have comments.
            .filter(|(name, _)| *name != "comment")
            .collect();
        let [(field, Some(pattern))] = fields[..] else {
            return Err(FORM.into());
        };
        let pattern = pattern.trim();
        let no_host = || format!("\u{201c}{pattern}\u{201d} is not a host, such as example.com.");
        match field {
            _ if pattern.is_empty() => Err(FORM.into()),
            // Often written with a dot or a star in front.
            "suffix" => Host::parse(pattern.trim_start_matches(['*', '.']))
                .map(|host| Self::Below(host.to_string()))
                .map_err(|_| no_host()),
            "wildcard" if pattern.contains(['/', ':']) => Err(no_host()),
            "wildcard" => glob(&pattern.to_lowercase(), "[^.]*").map(Self::Host),
            "url_wildcard" if !could_begin_an_address(pattern) => Err(format!(
                "\u{201c}{pattern}\u{201d} never applies, because addresses begin with https:// or http://."
            )),
            "url_wildcard" => glob(pattern, ".*").map(Self::Address),
            "url_regex" => regex(pattern).map(Self::Address),
            _ => Err(FORM.into()),
        }
    }

    fn matches(&self, url: &Url) -> bool {
        let host = url.host_str().unwrap_or_default();
        match self {
            Self::Below(top) => host
                .strip_suffix(top.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('.')),
            Self::Host(regex) => regex.is_match(host),
            Self::Address(regex) => regex.is_match(url.as_str()),
        }
    }
}

/// What an entry looks like.
const FORM: &str = "Give each entry one of suffix, wildcard, url_wildcard and url_regex, \
                    such as { suffix = \"example.com\" }.";

fn could_begin_an_address(pattern: &str) -> bool {
    let start = pattern.split('*').next().unwrap_or_default();
    ["https://", "http://"]
        .iter()
        .any(|scheme| scheme.starts_with(start) || start.starts_with(scheme))
}

/// Compares the whole text with `pattern`, in which `*` stands for `star`.
fn glob(pattern: &str, star: &str) -> Result<Regex, String> {
    let parts: Vec<_> = pattern.split('*').map(regex::escape).collect();
    regex(&format!("^{}$", parts.join(star)))
}

fn regex(pattern: &str) -> Result<Regex, String> {
    Regex::new(pattern).map_err(|e| {
        // The message repeats the pattern and names the reason at the end.
        let e = e.to_string();
        let reason = e.lines().last().unwrap_or_default();
        let reason = reason.trim_start_matches("error: ");
        format!("\u{201c}{pattern}\u{201d} is not a regular expression: {reason}.")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(entry: &str) -> Result<Rule, String> {
        Rule::new(DeValue::parse(entry).unwrap().get_ref())
    }

    fn hits(entry: &str, url: &str) -> bool {
        read(entry).unwrap().matches(&Url::parse(url).unwrap())
    }

    #[test]
    fn a_suffix_covers_the_host_and_its_subdomains() {
        let rule = r#"{ suffix = "gstatic.com" }"#;
        assert!(hits(rule, "https://gstatic.com/x"));
        assert!(hits(rule, "https://fonts.gstatic.com/x"));
        assert!(hits(rule, "http://a.b.gstatic.com:8080/x"));
        assert!(!hits(rule, "https://notgstatic.com/x"));
        assert!(!hits(rule, "https://gstatic.com.evil/x"));
        assert!(!hits(rule, "https://example.com/gstatic.com"));
    }

    #[test]
    fn a_suffix_is_understood_however_it_is_written() {
        for written in [
            "GStatic.com",
            ".gstatic.com",
            "*.gstatic.com",
            " gstatic.com ",
        ] {
            let rule = format!("{{ suffix = \"{written}\" }}");
            assert!(hits(&rule, "https://gstatic.com/"), "{written}");
            assert!(hits(&rule, "https://fonts.gstatic.com/"), "{written}");
        }
        assert!(hits(r#"{ suffix = "例え.jp" }"#, "https://www.例え.jp/"));
        assert!(hits(r#"{ suffix = "192.168.0.1" }"#, "http://192.168.0.1/"));
        assert!(hits(
            r#"{ suffix = "[2001:db8::1]" }"#,
            "http://[2001:db8::1]/"
        ));
    }

    #[test]
    fn a_wildcard_replaces_one_part_of_a_host() {
        let below = r#"{ wildcard = "*.Google.com" }"#;
        assert!(hits(below, "https://x.google.com/y"));
        assert!(!hits(below, "https://google.com/y"));
        assert!(!hits(below, "https://x.y.google.com/"));
        let middle = r#"{ wildcard = "ads.*.com" }"#;
        assert!(hits(middle, "https://ads.foo.com/x"));
        assert!(!hits(middle, "https://ads.foo.bar.com/x"));
        assert!(!hits(middle, "https://adsxfoo.com/"));
        assert!(hits(
            r#"{ wildcard = "192.168.*.1" }"#,
            "http://192.168.7.1/"
        ));
    }

    #[test]
    fn an_address_pattern_covers_the_whole_address() {
        let site = r#"{ url_wildcard = "https://ipecho.io/*" }"#;
        assert!(hits(site, "https://ipecho.io"));
        assert!(hits(site, "https://ipecho.io/tools/q-data.json?a=b"));
        assert!(!hits(site, "http://ipecho.io/"));
        let folder = r#"{ url_wildcard = "https://ipecho.io/tools/*" }"#;
        assert!(hits(folder, "https://ipecho.io/tools/"));
        assert!(!hits(folder, "https://ipecho.io/tools"));
        assert!(!hits(folder, "https://ipecho.io/old/tools/a"));
        let query = r#"{ url_wildcard = "*/count?id=*" }"#;
        assert!(hits(query, "http://example.com/count?id=1"));
        assert!(!hits(query, "http://example.com/coun?id=1"));
        assert!(hits(
            r#"{ url_wildcard = "http*://a.example/" }"#,
            "https://a.example/"
        ));
    }

    #[test]
    fn a_regular_expression_may_match_anywhere() {
        let rule = r#"{ url_regex = '/track/\d+$' }"#;
        assert!(hits(rule, "https://example.com/track/12"));
        assert!(!hits(rule, "https://example.com/track/12/more"));
    }

    /// The proxy sees every address with its port.
    #[test]
    fn rules_do_not_see_the_usual_port() {
        let rule = r#"{ url_regex = '^https://example\.com/$' }"#;
        assert!(hits(rule, "https://example.com:443/"));
        assert!(!hits(rule, "https://example.com:8443/"));
    }

    #[test]
    fn a_comment_does_not_count() {
        let rule = r#"{ suffix = "example.com", comment = "ads" }"#;
        assert!(hits(rule, "https://example.com/"));
    }

    #[test]
    fn an_entry_has_exactly_one_field_that_pouch_knows() {
        for entry in [
            r#""example.com""#,
            "{}",
            "5",
            r#"{ sufix = "example.com" }"#,
            r#"{ suffix = "" }"#,
            "{ suffix = 5 }",
            r#"{ comment = "ads" }"#,
            r#"{ suffix = "a.example", wildcard = "*.b.example" }"#,
        ] {
            assert_eq!(read(entry).unwrap_err(), FORM, "{entry}");
        }
    }

    #[test]
    fn a_rule_that_can_never_apply_is_a_mistake() {
        for (entry, reason) in [
            (r#"{ suffix = "https://a.example" }"#, "is not a host"),
            (r#"{ suffix = "a.example/path" }"#, "is not a host"),
            (r#"{ suffix = "a.example:8080" }"#, "is not a host"),
            (r#"{ suffix = "*" }"#, "is not a host"),
            (r#"{ wildcard = "https://*.a.example" }"#, "is not a host"),
            (r#"{ wildcard = "*.a.example/x" }"#, "is not a host"),
            (r#"{ url_wildcard = "a.example/*" }"#, "never applies"),
            (r#"{ url_wildcard = "ftp://a.example/*" }"#, "never applies"),
            (
                r#"{ url_regex = "(a" }"#,
                "\u{201c}(a\u{201d} is not a regular expression: unclosed group.",
            ),
        ] {
            let error = read(entry).unwrap_err();
            assert!(error.contains(reason), "{entry}: {error}");
        }
    }
}
