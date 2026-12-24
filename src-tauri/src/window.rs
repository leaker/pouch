//! Every Pouch window is built here, so that all of them behave the same.
//!
//! [`open`] shows an address the user chose: at startup and with Cmd+N.
//! [`open_for_page`] answers a page that asks for a window.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::webview::{NewWindowFeatures, NewWindowResponse, PageLoadEvent, PageLoadPayload};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, Wry};
use url::Url;

use crate::config::{WindowDimensions, WindowDimensionsMode};
use crate::util::{DEFAULT_WINDOW_HEIGHT, DEFAULT_WINDOW_WIDTH};

/// Title of a window that has nothing to show yet. A page that finishes
/// loading under this title has none of its own.
const LOADING_TITLE: &str = "\u{23f3} Loading...";
/// Title of a window whose page has neither a title nor a host name.
const FALLBACK_TITLE: &str = "Pouch";

type Builder<'a> = WebviewWindowBuilder<'a, Wry, AppHandle>;

/// What every window is built with. Managed as Tauri state.
pub(crate) struct Settings {
    dimensions: WindowDimensions,
    /// The `inject/` rules as one script; `None` without rules.
    inject_script: Option<String>,
    popups: Mutex<PopupLimiter>,
}

impl Settings {
    pub(crate) fn new(dimensions: WindowDimensions, inject_script: Option<String>) -> Self {
        Self {
            dimensions,
            inject_script,
            popups: Mutex::default(),
        }
    }
}

/// Open a window that shows `url`.
pub(crate) fn open(app: &AppHandle, url: Url) -> tauri::Result<WebviewWindow> {
    // On Windows a handler intercepts the requests, and it can only be added
    // to a finished web view. Starting out empty lets it see the first one.
    let first = if cfg!(target_os = "windows") {
        blank_page()
    } else {
        url.clone()
    };
    let builder = new_builder(app, first, LOADING_TITLE);
    let builder = apply_dimensions(builder, app.state::<Settings>().dimensions);
    #[cfg(target_os = "macos")]
    let builder = crate::mitm::apply_proxy_to_builder(builder);
    let window = builder.build()?;
    tracing::debug!(target: "hook", "[window] {} opens {url}", window.label());

    #[cfg(target_os = "macos")]
    add_macos_parts(&window, true);
    #[cfg(target_os = "windows")]
    {
        crate::hook::platform::intercept_requests(&window);
        window.navigate(url)?;
    }
    crate::install_window_state_listener(&window);
    Ok(window)
}

/// A page asks for a window: `window.open()`, or a link or form with
/// `target="_blank"`. The web engine gets an empty window and loads the address
/// into it itself. That is what makes `window.opener` work, and what sends a
/// form the way the page wrote it.
fn open_for_page(app: &AppHandle, url: Url, features: NewWindowFeatures) -> NewWindowResponse<Wry> {
    if !matches!(url.scheme(), "http" | "https" | "about" | "blob") {
        tracing::warn!(target: "hook", "[window] a page may not open {url}");
        return NewWindowResponse::Deny;
    }
    let settings = app.state::<Settings>();
    let allowed = settings
        .popups
        .lock()
        .is_ok_and(|mut popups| popups.allow(Instant::now()));
    if !allowed {
        tracing::warn!(target: "hook", "[window] a page opens too many windows; refused {url}");
        return NewWindowResponse::Deny;
    }

    let loading = url.scheme() != "about";
    let title = if loading {
        LOADING_TITLE
    } else {
        FALLBACK_TITLE
    };
    // A page that names a size gets it, and leaves the user's own alone.
    let has_size = features.size().is_some();
    let mut builder = new_builder(app, blank_page(), title);
    if !has_size {
        builder = apply_dimensions(builder, settings.dimensions);
    }
    let window = match builder.window_features(features).build() {
        Ok(window) => window,
        Err(e) => {
            tracing::warn!(target: "hook", "[window] opening {url} for a page failed: {e}");
            return NewWindowResponse::Deny;
        }
    };
    tracing::debug!(target: "hook", "[window] {} opens {url} for a page", window.label());

    #[cfg(target_os = "macos")]
    add_macos_parts(&window, loading);
    #[cfg(target_os = "windows")]
    {
        // WebView2 wants the handler added after it has been given the window.
        // That happens on this thread once this function has returned; from
        // another thread, the handler has to queue up behind it.
        let window = window.clone();
        tauri::async_runtime::spawn(async move {
            crate::hook::platform::intercept_requests(&window);
        });
    }
    if !has_size {
        crate::install_window_state_listener(&window);
    }
    NewWindowResponse::Create { window }
}

fn blank_page() -> Url {
    Url::parse("about:blank").expect("a valid address")
}

/// What all windows have in common.
fn new_builder<'a>(app: &'a AppHandle, url: Url, title: &str) -> Builder<'a> {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    let label = format!("window-{}", NEXT.fetch_add(1, Ordering::Relaxed));
    let app_for_popups = app.clone();
    let mut builder = WebviewWindowBuilder::new(app, label, WebviewUrl::External(url))
        .title(title)
        // Pouch is a debugging tool: release builds have the inspector too.
        .devtools(true)
        // Tauri's own drag-drop handler is on by default and claims every
        // drag, so pages never see `dragenter` / `drop` and file inputs ignore
        // dropped files. Pouch doesn't use its events.
        .disable_drag_drop_handler()
        .on_document_title_changed(show_page_title)
        .on_page_load(show_progress)
        .on_new_window(move |url, features| open_for_page(&app_for_popups, url, features));
    if let Some(script) = &app.state::<Settings>().inject_script {
        builder = builder.initialization_script_for_all_frames(script);
    }
    builder
}

/// Apply `window_dimensions` from `hook.conf.toml`. Every mode starts from a
/// size, so that leaving fullscreen or un-maximising never ends at Tauri's
/// cramped 800x600.
fn apply_dimensions(builder: Builder<'_>, dimensions: WindowDimensions) -> Builder<'_> {
    let builder = builder.inner_size(DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT);
    match dimensions {
        WindowDimensions::Mode(WindowDimensionsMode::Default) => builder,
        WindowDimensions::Mode(WindowDimensionsMode::Inherit) => crate::apply_inherit_mode(builder),
        WindowDimensions::Mode(WindowDimensionsMode::Maximized) => builder.maximized(true),
        WindowDimensions::Mode(WindowDimensionsMode::Fullscreen) => builder.fullscreen(true),
        WindowDimensions::Size { width, height } if width > 0 && height > 0 => {
            builder.inner_size(f64::from(width), f64::from(height))
        }
        WindowDimensions::Size { width, height } => {
            tracing::warn!(
                target: "hook",
                "[window] window_dimensions {width}x{height} is no size; opening maximised"
            );
            builder.maximized(true)
        }
    }
}

/// The titlebar buttons, and what wry leaves out of its web view.
#[cfg(target_os = "macos")]
fn add_macos_parts(window: &WebviewWindow, loading: bool) {
    let label = window.label();
    if let Err(e) = crate::titlebar::install_titlebar_accessory(window, loading) {
        tracing::warn!(target: "hook", "[window] {label}: no titlebar buttons: {e}");
    }
    if let Err(e) = crate::webkit::complete(window) {
        tracing::warn!(target: "hook", "[window] {label}: completing the web view failed: {e}");
    }
}

/// Show `document.title`, now and whenever it changes.
fn show_page_title(window: WebviewWindow, title: String) {
    if !title.trim().is_empty() {
        set_title(&window, &title);
    }
}

/// Show in the titlebar that a page is on its way.
fn show_progress(window: WebviewWindow, page: PageLoadPayload<'_>) {
    // Every popup starts out empty; that is no page the user is waiting for.
    if page.url().as_str() == "about:blank" {
        return;
    }
    let loading = matches!(page.event(), PageLoadEvent::Started);
    #[cfg(target_os = "macos")]
    crate::titlebar::set_loading(window.label(), loading);
    if loading {
        set_title(&window, LOADING_TITLE);
    } else if window.title().is_ok_and(|title| title == LOADING_TITLE) {
        set_title(&window, page.url().host_str().unwrap_or(FALLBACK_TITLE));
    }
}

fn set_title(window: &WebviewWindow, title: &str) {
    if let Err(e) = window.set_title(title) {
        tracing::warn!(target: "hook", "[window] {}: no title {title:?}: {e}", window.label());
    }
}

/// Keeps a page from filling the screen with windows. It counts what pages ask
/// for, refused or not, so a page in a loop stays refused until it stops.
#[derive(Default)]
struct PopupLimiter {
    recent: VecDeque<Instant>,
}

impl PopupLimiter {
    const LIMIT: usize = 10;
    const PERIOD: Duration = Duration::from_secs(10);

    fn allow(&mut self, now: Instant) -> bool {
        self.recent.push_back(now);
        if self.recent.len() <= Self::LIMIT {
            return true;
        }
        let first = self.recent.pop_front().unwrap_or(now);
        now.duration_since(first) >= Self::PERIOD
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_in_a_loop_gets_ten_windows() {
        let mut popups = PopupLimiter::default();
        let start = Instant::now();
        let opened = (0..100_u64)
            .filter(|i| popups.allow(start + Duration::from_millis(i * 200)))
            .count();
        assert_eq!(opened, PopupLimiter::LIMIT);

        let later = start + Duration::from_secs(20) + PopupLimiter::PERIOD;
        assert!(
            popups.allow(later),
            "it may open windows again after a rest"
        );
    }

    #[test]
    fn a_person_never_reaches_the_limit() {
        let mut popups = PopupLimiter::default();
        let start = Instant::now();
        assert!((0..100_u64).all(|i| popups.allow(start + Duration::from_millis(i * 1100))));
    }
}
