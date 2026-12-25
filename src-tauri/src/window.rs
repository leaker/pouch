//! Every Pouch window is built here, so that all of them behave the same.
//!
//! [`open`] shows an address the user chose: at startup and with Cmd+N.
//! [`open_for_page`] answers a page that asks for a window.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use objc2::rc::Retained;
#[cfg(target_os = "macos")]
use objc2_app_kit::{NSApplication, NSWindow};
#[cfg(target_os = "macos")]
use objc2_foundation::MainThreadMarker;
#[cfg(target_os = "macos")]
use objc2_web_kit::WKWebView;
use tauri::webview::{NewWindowFeatures, NewWindowResponse, PageLoadEvent, PageLoadPayload};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, Wry};
use url::Url;

use crate::config::{Config, WindowDimensions};
use crate::geometry::{self, Placement};
use crate::inject::Scripts;

/// Title of a window that has nothing to show yet. A page that finishes
/// loading under this title has none of its own.
const LOADING_TITLE: &str = "\u{23f3} Loading...";
/// Title of a window whose page has neither a title nor a host name.
const FALLBACK_TITLE: &str = "Pouch";

/// Takes service workers away from pages. One that answers from copies of its
/// own hides what the user changed in `overrides/`, and on Windows nothing that
/// passes through one can be saved or replaced. Those that a page has from
/// before are gone when it loads the next time.
const NO_SERVICE_WORKERS: &str = "\
try {
  navigator.serviceWorker.getRegistrations()
    .then((workers) => workers.forEach((worker) => worker.unregister()))
    .catch(() => {});
} catch {}
delete Navigator.prototype.serviceWorker;";

/// Labels of windows that are placed the usual way start with this.
const WINDOW: &str = "window-";
/// Labels of windows whose page chose their size or place start with this.
const POPUP: &str = "popup-";

pub(crate) type Builder<'a> = WebviewWindowBuilder<'a, Wry, AppHandle>;

/// What every window is built with. Managed as Tauri state.
pub(crate) struct Settings {
    dimensions: WindowDimensions,
    /// Whether pages may use service workers.
    service_workers: bool,
    /// The user's own scripts; see [`crate::inject`].
    scripts: Mutex<Scripts>,
    popups: Mutex<PopupLimiter>,
}

impl Settings {
    pub(crate) fn new(config: &Config, scripts: Scripts) -> Self {
        Self {
            dimensions: config.window_dimensions,
            service_workers: config.service_workers,
            scripts: Mutex::new(scripts),
            popups: Mutex::default(),
        }
    }

    /// What runs at the start of every document, in this order.
    fn page_scripts(&self) -> Vec<String> {
        let mut all = Vec::new();
        if !self.service_workers {
            all.push(NO_SERVICE_WORKERS.to_owned());
        }
        if let Ok(scripts) = self.scripts.lock() {
            #[cfg(target_os = "windows")]
            if !scripts.sources.is_empty() {
                all.push(crate::inject::NEXT_DOCUMENT.to_owned());
            }
            all.extend_from_slice(&scripts.sources);
        }
        all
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
    let builder = new_builder(app, WINDOW, first, LOADING_TITLE);
    let builder = Placement::usual(app, app.state::<Settings>().dimensions).apply(builder);
    #[cfg(target_os = "macos")]
    let builder = crate::mitm::apply_proxy_to_builder(builder);
    let window = builder.build()?;
    tracing::debug!(target: "hook", "[window] {} opens {url}", window.label());

    #[cfg(target_os = "macos")]
    add_macos_parts(&window, true);
    #[cfg(target_os = "windows")]
    {
        crate::hook::platform::intercept_requests(&window);
        crate::webview2::close_with_page(&window);
        crate::webview2::follow_links_to_apps(&window);
        crate::webview2::watch_for_reloads(&window);
        crate::webview2::watch_for_crashes(&window);
        window.navigate(url)?;
    }
    geometry::remember(&window);
    Ok(window)
}

/// A page asks for a window: `window.open()`, or a link or form with
/// `target="_blank"`. The web engine gets an empty window and loads the address
/// into it itself. That is what makes `window.opener` work, and what sends a
/// form the way the page wrote it.
fn open_for_page(app: &AppHandle, url: Url, features: NewWindowFeatures) -> NewWindowResponse<Wry> {
    if !matches!(url.scheme(), "http" | "https" | "about" | "blob") {
        tracing::warn!(target: "hook", "[window] no window for a {}: address", url.scheme());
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
    // A page that names a size or a place gets it, but only for this window.
    let (size, position) = (features.size(), features.position());
    let is_popup = size.is_some() || position.is_some();
    let (label, placement) = if is_popup {
        (POPUP, Placement::asked(app, size, position))
    } else {
        (WINDOW, Placement::usual(app, settings.dimensions))
    };
    // The features also say which web view the new one belongs to.
    let builder = new_builder(app, label, blank_page(), title).window_features(features);
    let window = match placement.apply(builder).build() {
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
        crate::webview2::close_with_page(&window);
        crate::webview2::follow_links_to_apps(&window);
        crate::webview2::watch_for_reloads(&window);
        crate::webview2::watch_for_crashes(&window);
        // WebView2 wants the handler added after it has been given the window.
        // That happens on this thread once this function has returned; from
        // another thread, the handler has to queue up behind it.
        let window = window.clone();
        tauri::async_runtime::spawn(async move {
            crate::hook::platform::intercept_requests(&window);
            crate::webview2::fit_popup(&window);
        });
    }
    if !is_popup {
        geometry::remember(&window);
    }
    NewWindowResponse::Create { window }
}

fn blank_page() -> Url {
    Url::parse("about:blank").expect("a valid address")
}

/// The number in the label of a window that is placed the usual way.
pub(crate) fn number(label: &str) -> Option<usize> {
    label.strip_prefix(WINDOW)?.parse().ok()
}

/// What all windows have in common.
fn new_builder<'a>(app: &'a AppHandle, label: &str, url: Url, title: &str) -> Builder<'a> {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    let label = format!("{label}{}", NEXT.fetch_add(1, Ordering::Relaxed));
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
    #[cfg(target_os = "macos")]
    if let Some(name) = crate::webkit::user_agent() {
        builder = builder.user_agent(&name);
    }
    #[cfg(target_os = "windows")]
    {
        builder = builder.zoom_hotkeys_enabled(true);
    }
    #[cfg(target_os = "windows")]
    for script in app.state::<Settings>().page_scripts() {
        builder = builder.initialization_script_for_all_frames(script);
    }
    builder
}

/// Read `inject/` again, so that the next page of every window gets the scripts
/// as they are now. On Windows, scripts cannot be taken back; that needs a
/// restart.
#[cfg(target_os = "macos")]
pub(crate) fn refresh_scripts(app: &AppHandle) {
    let settings = app.state::<Settings>();
    let new = crate::inject::load();
    match settings.scripts.lock() {
        Ok(mut scripts) if *scripts != new => {
            new.log();
            let unused = new.mistakes();
            tauri::async_runtime::spawn(crate::show_unused_scripts(app.clone(), unused));
            *scripts = new;
        }
        _ => return,
    }
    for window in app.webview_windows().values() {
        crate::webkit::set_scripts(window, settings.page_scripts());
    }
}

/// The window in front. That is the one a menu command or a message is meant
/// for, whether or not Pouch is the active app.
#[cfg(target_os = "macos")]
pub(crate) fn front(app: &AppHandle) -> Option<WebviewWindow> {
    let windows = app.webview_windows();
    let in_front = MainThreadMarker::new().and_then(|mtm| {
        let ordered = NSApplication::sharedApplication(mtm).orderedWindows();
        ordered.iter().find_map(|front| {
            let mut windows = windows.values();
            windows.find(|window| ns_window(window).is_ok_and(|window| window == front))
        })
    });
    // Minimised windows are not in the list.
    in_front.or_else(|| windows.values().next()).cloned()
}

#[cfg(target_os = "macos")]
pub(crate) fn ns_window(window: &WebviewWindow) -> tauri::Result<Retained<NSWindow>> {
    let window = window.ns_window()?.cast();
    // SAFETY: Tauri returns the live NSWindow of its window.
    unsafe { Retained::retain(window) }.ok_or(tauri::Error::WindowNotFound)
}

/// The window that `view` is in.
#[cfg(target_os = "macos")]
pub(crate) fn of(app: &AppHandle, view: &WKWebView) -> Option<WebviewWindow> {
    let ns_window = view.window()?;
    let mut windows = app.webview_windows().into_values();
    windows.find(|window| self::ns_window(window).is_ok_and(|window| window == ns_window))
}

/// What `view` was to show is a download. Close its window if it has shown
/// nothing so far, as browsers do, unless there is no other.
#[cfg(target_os = "macos")]
pub(crate) fn close_if_empty(app: &AppHandle, view: &WKWebView) {
    // SAFETY: plain getters of live objects.
    let has_page = unsafe { view.backForwardList().currentItem() }.is_some();
    // WebKit gives the page up, before or after it reports the download.
    let gave_up = crate::webkit::address(view).is_empty();
    let is_empty = |window: &WebviewWindow| !has_page && (gave_up || is_waiting(window));
    let Some(window) = of(app, view).filter(is_empty) else {
        return;
    };
    if app.webview_windows().len() == 1 {
        show_loading(&window, false);
    } else if let Err(e) = window.close() {
        tracing::warn!(target: "hook", "[window] {} stays open: {e}", window.label());
    }
}

/// Whether a window has nothing to show yet.
fn is_waiting(window: &WebviewWindow) -> bool {
    window.title().is_ok_and(|title| title == LOADING_TITLE)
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
    let settings = window.state::<Settings>();
    crate::webkit::set_scripts(window, settings.page_scripts());
}

/// Show `document.title`, now and whenever it changes.
fn show_page_title(window: WebviewWindow, title: String) {
    if !title.trim().is_empty() {
        set_title(&window, &title);
    }
}

/// Show in the titlebar whether a page is on its way.
#[cfg(target_os = "macos")]
pub(crate) fn show_loading(window: &WebviewWindow, loading: bool) {
    crate::titlebar::set_loading(window.label(), loading);
    if !loading && is_waiting(window) {
        set_title(window, FALLBACK_TITLE);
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
        #[cfg(target_os = "macos")]
        crate::browse::restore_zoom(&window, page.url());
        set_title(&window, LOADING_TITLE);
        return;
    }
    crate::hook::renewal::end(window.label());
    if is_waiting(&window) {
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
