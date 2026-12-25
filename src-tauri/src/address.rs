//! Addresses the user types, in a prompt or in `hook.conf.toml`.

use thiserror::Error;
use url::{Host, Url};

/// Why an address cannot be opened, in words for the user.
#[derive(Debug, Error, PartialEq)]
pub(crate) enum AddressError {
    #[error("Enter an address, such as example.com.")]
    Empty,
    #[error("Pouch opens only http and https addresses, not \u{201c}{0}:\u{201d}.")]
    Scheme(String),
    #[error("\u{201c}{0}\u{201d} is not a web address.")]
    Invalid(String),
}

/// Turn what the user typed into an address. "https://" may be left out; like
/// Chrome, Pouch then uses http for a development server or a device on the
/// local network, which rarely have a certificate.
pub(crate) fn parse(typed: &str) -> Result<Url, AddressError> {
    let typed = typed.trim();
    if typed.is_empty() {
        return Err(AddressError::Empty);
    }
    let invalid = || AddressError::Invalid(typed.to_owned());
    match scheme(typed) {
        Some(scheme) if is_web(scheme) => Url::parse(typed).map_err(|_| invalid()),
        Some(scheme) => Err(AddressError::Scheme(scheme.to_owned())),
        // The parser takes the first folder of a file path for a host.
        None if typed.starts_with(['/', '.', '~']) => Err(invalid()),
        None => {
            // The colon got lost.
            for scheme in ["http", "https"] {
                let rest = typed.strip_prefix(scheme);
                if let Some(rest) = rest.filter(|rest| rest.starts_with("//")) {
                    return Url::parse(&format!("{scheme}:{rest}")).map_err(|_| invalid());
                }
            }
            let mut url = Url::parse(&format!("http://{typed}")).map_err(|_| invalid())?;
            if !is_local(&url) {
                url.set_scheme("https").map_err(|()| invalid())?;
            }
            Ok(url)
        }
    }
}

fn is_web(scheme: &str) -> bool {
    scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
}

/// What stands before a colon, unless that is a host with a port number, as in
/// "localhost:3000".
fn scheme(typed: &str) -> Option<&str> {
    let (scheme, rest) = typed.split_once(':')?;
    let is_name = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    let port = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let is_port = !rest.starts_with('/') && port.chars().all(|c| c.is_ascii_digit());
    (is_name && !is_port).then_some(scheme)
}

/// An IP address, a name without a dot, or a port of its own.
fn is_local(url: &Url) -> bool {
    let local_host = match url.host() {
        Some(Host::Domain(name)) => !name.contains('.') || name.ends_with(".localhost"),
        Some(Host::Ipv4(_) | Host::Ipv6(_)) => true,
        None => false,
    };
    match url.port() {
        Some(port) => port != 443,
        None => local_host,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opens(typed: &str) -> String {
        parse(typed).map_or_else(|e| format!("{e:?}"), |url| url.to_string())
    }

    #[test]
    fn a_complete_address_is_taken_as_it_is() {
        assert_eq!(
            opens("https://example.com/a?b=c#d"),
            "https://example.com/a?b=c#d"
        );
        assert_eq!(opens("http://example.com"), "http://example.com/");
        assert_eq!(opens("  HTTPS://Example.com \n"), "https://example.com/");
        assert_eq!(opens("https//example.com/a"), "https://example.com/a");
        assert_eq!(opens("http//example.com"), "http://example.com/");
        assert_eq!(opens("https.example.com"), "https://https.example.com/");
    }

    #[test]
    fn a_site_opens_with_https() {
        assert_eq!(opens("example.com"), "https://example.com/");
        assert_eq!(opens("example.com/a b?c"), "https://example.com/a%20b?c");
        assert_eq!(opens("example.com:443/x"), "https://example.com/x");
        assert_eq!(opens("例え.jp"), "https://xn--r8jz45g.jp/");
    }

    #[test]
    fn development_servers_and_devices_open_with_http() {
        assert_eq!(opens("localhost:3000"), "http://localhost:3000/");
        assert_eq!(opens("localhost/app"), "http://localhost/app");
        assert_eq!(opens("app.localhost"), "http://app.localhost/");
        assert_eq!(opens("nas"), "http://nas/");
        assert_eq!(opens("192.168.0.1"), "http://192.168.0.1/");
        assert_eq!(opens("[::1]:8080/x"), "http://[::1]:8080/x");
        assert_eq!(opens("example.com:8080/?a"), "http://example.com:8080/?a");
    }

    #[test]
    fn anything_else_is_refused_with_a_reason() {
        assert_eq!(parse(" \t"), Err(AddressError::Empty));
        for (typed, scheme) in [
            ("file:///etc/hosts", "file"),
            ("javascript:alert(1)", "javascript"),
            ("about:blank", "about"),
            ("mailto:someone@example.com", "mailto"),
            ("ftp://example.com", "ftp"),
        ] {
            assert_eq!(parse(typed), Err(AddressError::Scheme(scheme.into())));
        }
        for typed in ["https://", "hello world", "/etc/hosts", "~/index.html"] {
            assert_eq!(
                parse(typed),
                Err(AddressError::Invalid(typed.into())),
                "{typed}"
            );
        }
        assert_eq!(
            parse("ftp://x").unwrap_err().to_string(),
            "Pouch opens only http and https addresses, not \u{201c}ftp:\u{201d}."
        );
    }
}
