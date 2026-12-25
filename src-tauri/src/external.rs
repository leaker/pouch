//! Links to other apps, such as `mailto:` and `zoommtg:`. WebKit leaves them to
//! the app around it, which has to ask first: otherwise every page could start
//! other programs. WebView2 does all of that itself, but only for a page that
//! goes to such a link, not for one that wants a new window for it.

use url::Url;

/// Links that belong to a page, and `file:`, which pages have no access to.
const IN_PAGE: [&str; 7] = [
    "http",
    "https",
    "about",
    "blob",
    "data",
    "javascript",
    "file",
];

/// Whether `url` is for another app.
pub(crate) fn is_for_an_app(url: &Url) -> bool {
    !IN_PAGE.contains(&url.scheme())
}

/// The page in `window` wants a new window for `url`, which is for another app.
/// Let it go there itself.
#[cfg(target_os = "windows")]
pub(crate) fn follow(window: &tauri::WebviewWindow, url: &Url) {
    let code = format!("location.href = {}", serde_json::json!(url.as_str()));
    if let Err(e) = window.eval(code) {
        tracing::warn!(target: "hook", "[external] {}: {e}", window.label());
    }
}

#[cfg(target_os = "macos")]
pub(crate) use macos::offer;

#[cfg(target_os = "macos")]
mod macos {
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    use objc2::MainThreadOnly;
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::{NSFileManager, NSString, NSURL};
    use objc2_web_kit::WKWebView;
    use url::Url;

    use crate::{alert, webkit};

    /// They could mount a disk or a folder of somebody else.
    const REFUSED: [&str; 4] = ["afp", "disk", "disks", "smb"];

    /// How long a page has no say after the user has refused it.
    const PAUSE: Duration = Duration::from_secs(60);

    thread_local! {
        /// Whether a question is on the screen.
        static ASKING: Cell<bool> = const { Cell::new(false) };
        /// When the user has last said no.
        static REFUSED_AT: Cell<Option<Instant>> = const { Cell::new(None) };
    }

    /// The page in `view` goes to `url`, which is for another app. Ask the user
    /// whether to open it there. `clicked` says whether the user has done
    /// something for it; a page may also do it by itself, as those that start a
    /// meeting do.
    pub(crate) fn offer(view: &WKWebView, url: &Url, clicked: bool) {
        let refused = REFUSED_AT.get().is_some_and(|at| at.elapsed() < PAUSE);
        if REFUSED.contains(&url.scheme()) || ASKING.get() || (refused && !clicked) {
            tracing::warn!(target: "hook", "[external] not opened: a {}: link", url.scheme());
            return;
        }
        let (Some(window), Some(link)) = (
            view.window(),
            NSURL::URLWithString(&NSString::from_str(url.as_str())),
        ) else {
            return;
        };

        let workspace = NSWorkspace::sharedWorkspace();
        let app = workspace.URLForApplicationToOpenURL(&link);
        let Some(app) = app.and_then(|app| app.path()) else {
            tracing::warn!(target: "hook", "[external] no app for {}: links", url.scheme());
            if clicked {
                let message = format!("This Mac has no app for links with “{}:”.", url.scheme());
                let alert = alert::new(view.mtm(), "No app can open this link", &message, &["OK"]);
                alert::show_on(&alert, &window, |_| {});
            }
            return;
        };
        let app = NSFileManager::defaultManager().displayNameAtPath(&app);
        let app = app.to_string();
        let app = app.strip_suffix(".app").unwrap_or(&app).to_owned();

        // Nothing is sent before the user has seen the mail.
        if clicked && url.scheme() == "mailto" {
            open(&link, &app);
            return;
        }
        let page = Url::parse(&webkit::address(view)).ok();
        let title = format!("Open this link in {app}?");
        let message = question(page.as_ref().and_then(Url::host_str), url);
        let buttons = ["Open", "Cancel"];
        let alert = if clicked {
            alert::new(view.mtm(), &title, &message, &buttons)
        } else {
            // The user may be typing.
            alert::without_default(view.mtm(), &title, &message, &buttons)
        };
        ASKING.set(true);
        alert::show_on(&alert, &window, move |yes| {
            ASKING.set(false);
            if yes {
                open(&link, &app);
            } else {
                REFUSED_AT.set(Some(Instant::now()));
            }
        });
    }

    fn open(link: &NSURL, app: &str) {
        if NSWorkspace::sharedWorkspace().openURL(link) {
            tracing::info!(target: "hook", "[external] opened a link in {app}");
        } else {
            tracing::warn!(target: "hook", "[external] {app} did not open the link");
        }
    }

    /// Who asks, and for what.
    fn question(site: Option<&str>, url: &Url) -> String {
        const MAX_CHARS: usize = 200;
        let url = url.as_str();
        let (shown, more) = match url.char_indices().nth(MAX_CHARS) {
            Some((end, _)) => (&url[..end], "\u{2026}"),
            None => (url, ""),
        };
        let site = site.unwrap_or("The page");
        format!("{site} wants to open:\n{shown}{more}")
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_question_names_the_site_and_a_short_link() {
            let url = Url::parse("zoommtg://example.com/join?confno=1").expect("a URL");
            assert_eq!(
                question(Some("example.com"), &url),
                "example.com wants to open:\nzoommtg://example.com/join?confno=1"
            );
            let url = Url::parse(&format!("foo:{}", "é".repeat(300))).expect("a URL");
            let question = question(None, &url);
            assert!(question.starts_with("The page wants to open:\nfoo:"));
            assert!(question.ends_with('\u{2026}') && question.chars().count() < 260);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_keep_their_own_links() {
        let check = |url| is_for_an_app(&Url::parse(url).expect("a URL"));
        for url in ["mailto:a@example.com", "zoommtg://x", "MAILTO:b", "tel:1"] {
            assert!(check(url), "{url}");
        }
        for url in [
            "HTTP://example.com",
            "about:blank",
            "blob:https://example.com/1",
            "javascript:1",
            "data:,1",
            "file:///x",
        ] {
            assert!(!check(url), "{url}");
        }
    }
}
