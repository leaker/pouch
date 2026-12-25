//! What a window shows in the place of a page that does not load (macOS). On
//! Windows, WebView2 has something of its own for that.
//!
//! Most of the time the proxy notices, and answers with [`html`]. The rest, such
//! as a server on this computer that is not running, comes to [`show`].

use objc2_foundation::{
    NSError, NSString, NSURLErrorCancelled, NSURLErrorDomain, NSURLErrorFailingURLErrorKey,
    NSURLErrorUnsupportedURL, NSURLRequest, NSURL,
};
use objc2_web_kit::WKWebView;
use url::Url;

/// `reason` is for everyone, `details` for those who know the technology.
pub(crate) fn html(address: &str, reason: &str, details: &str) -> String {
    let url = Url::parse(address).ok();
    let title = url.as_ref().and_then(Url::host_str).unwrap_or(address);
    let [title, address, reason, details] = [title, address, reason, details].map(escape);
    format!(
        r#"<!doctype html>
<html lang="en">
<meta charset="utf-8">
<title>{title}</title>
<style>
  :root {{ color-scheme: light dark; }}
  body {{ max-width: 34em; margin: 20vh auto; padding: 0 2em; font: 15px/1.5 system-ui; }}
  h1 {{ font-size: 1.4em; }}
  button {{ font: inherit; }}
  small {{ opacity: 0.7; overflow-wrap: anywhere; }}
</style>
<h1>This page did not load</h1>
<p>{reason}</p>
<p><button onclick="location.reload()">Try again</button></p>
<p><small>{address}<br>{details}</small></p>
"#
    )
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `view` could not load a page. Say so, unless that was to be expected.
pub(crate) fn show(view: &WKWebView, error: &NSError) {
    let (domain, code) = (error.domain(), error.code());
    // SAFETY: constants of Foundation.
    let (urls, address) = unsafe { (NSURLErrorDomain, NSURLErrorFailingURLErrorKey) };
    let expected = if *domain == *urls {
        // Another page or a click on "stop" came in between, or the address is
        // one for another app, such as `mailto:`.
        [NSURLErrorCancelled, NSURLErrorUnsupportedURL].contains(&code)
    } else {
        // WebKit's own: such an address again, and downloads.
        [CANNOT_SHOW_URL, INTERRUPTED].contains(&code)
    };
    let address = error.userInfo().objectForKey(address);
    let Some(url) = address.filter(|_| !expected) else {
        return;
    };
    let Ok(url) = url.downcast::<NSURL>() else {
        return;
    };
    let address = url.absoluteString().unwrap_or_default().to_string();
    tracing::warn!(target: "hook", "[page] {address} did not load: {domain} {code}");
    let html = html(
        &address,
        &error.localizedDescription().to_string(),
        &format!("{domain} {code}"),
    );
    // SAFETY: a plain call on the main thread.
    unsafe {
        view.loadSimulatedRequest_responseHTMLString(
            &NSURLRequest::requestWithURL(&url),
            &NSString::from_str(&html),
        );
    }
}

/// In WebKit's error domain, `WebKitErrorDomain`.
const CANNOT_SHOW_URL: isize = 101;
const INTERRUPTED: isize = 102;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_cannot_add_to_the_page() {
        let html = html("https://a.test/?<script>&\"", "a < b", "c & d");
        assert!(html.contains("<title>a.test</title>"));
        assert!(html.contains("https://a.test/?&lt;script&gt;&amp;&quot;<br>c &amp; d"));
        assert!(html.contains("<p>a &lt; b"));
        assert!(!html.contains("<script"));
    }
}
