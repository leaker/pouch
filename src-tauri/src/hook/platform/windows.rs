//! Windows: every web view gets two handlers.
//!
//! - `WebResourceRequested` runs before a request leaves. If there is a file
//!   for it, that is the answer. Otherwise the web view goes on by itself, with
//!   its own cookies, redirects and streaming.
//! - `WebResourceResponseReceived` then saves a copy of what the site sent.
//!
//! WebView2 calls both on the UI thread, and its objects can only be used
//! there. Files are read and written on other threads, and a request waits (a
//! "deferral") until its answer has come back to the UI thread.
//!
//! What WebView2 does not do (measured with runtime 159):
//!
//! - It reports no responses to requests of web workers, and has no content for
//!   the page of a frame from another site. Files answer these requests too,
//!   but the user has to put them there.
//! - It tells nothing about a frame from another site that is itself inside a
//!   frame from another site. Only the address of its page is intercepted.
//! - It does not say whether an answer came from the site or was made up by a
//!   service worker of the page. [`came_from_the_site`] finds out. As nothing
//!   that passes through one can be saved, pages get no service workers unless
//!   the user wants them (see `crate::window`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use http::{HeaderMap, HeaderName, HeaderValue, Method, Response, StatusCode};
use tauri::webview::PlatformWebview;
use tauri::{AppHandle, Manager, WebviewWindow};
use tracing::{debug, error, warn};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2, ICoreWebView2Deferral, ICoreWebView2Environment,
    ICoreWebView2HttpHeadersCollectionIterator, ICoreWebView2Profile2,
    ICoreWebView2WebResourceRequest, ICoreWebView2WebResourceRequestedEventArgs,
    ICoreWebView2WebResourceResponseReceivedEventArgs, ICoreWebView2_13, ICoreWebView2_2,
    ICoreWebView2_22, COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL, COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
};
use webview2_com::{
    take_pwstr, ClearBrowsingDataCompletedHandler, WebResourceRequestedEventHandler,
    WebResourceResponseReceivedEventHandler, WebResourceResponseViewGetContentCompletedHandler,
};
use windows::core::{w, Interface, Result, BOOL, HSTRING, PWSTR};
use windows::Win32::System::Com::IStream;
use windows::Win32::UI::Shell::SHCreateMemStream;

use crate::cache_store::Cache;
use crate::hook::{self, policy, renewal};

/// Answer `window`'s requests from `overrides/` where possible, and save what
/// it loads. A window without the handlers still shows pages, so a failure is
/// not the end.
pub(crate) fn intercept_requests(window: &WebviewWindow) {
    let app = window.app_handle().clone();
    let (told, label) = (app.clone(), window.label().to_owned());
    let dispatched = window.with_webview(move |webview| {
        // SAFETY: Tauri runs the closure on the UI thread, with the window's
        // live web view.
        match unsafe { add_handlers(&webview, app) } {
            Ok(()) => debug!(target: "hook", "{label}: requests are intercepted"),
            Err(e) => tell_disconnected(&told, &label, &e.to_string()),
        }
    });
    if let Err(e) = dispatched {
        tell_disconnected(window.app_handle(), window.label(), &e.to_string());
    }
}

/// Tell the user once: it is probably the same for every window.
fn tell_disconnected(app: &AppHandle, label: &str, error: &str) {
    static TOLD: AtomicBool = AtomicBool::new(false);
    error!(target: "hook", "{label}: requests are NOT intercepted: {error}");
    if !TOLD.swap(true, Ordering::Relaxed) {
        let (app, error) = (app.clone(), error.to_owned());
        tauri::async_runtime::spawn(async move {
            hook::tell_disconnected(&app, &error).await;
        });
    }
}

unsafe fn add_handlers(webview: &PlatformWebview, app: AppHandle) -> Result<()> {
    let core = webview.controller().CoreWebView2()?;
    add_filters(&core)?;

    let environment = webview.environment();
    let for_requests = app.clone();
    let requested = WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else { return Ok(()) };
        // Without an answer the web view loads the address by itself.
        on_request(args, &environment, &for_requests)
            .unwrap_or_else(|e| warn!(target: "hook", "a request was not looked at: {e}"));
        Ok(())
    }));
    let received = WebResourceResponseReceivedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else { return Ok(()) };
        on_response(&args, &app)
            .unwrap_or_else(|e| warn!(target: "hook", "a response was not looked at: {e}"));
        Ok(())
    }));

    let mut token = 0;
    core.add_WebResourceRequested(&requested, &mut token)?;
    core.cast::<ICoreWebView2_2>()?
        .add_WebResourceResponseReceived(&received, &mut token)
}

/// Without a filter, `WebResourceRequested` never runs.
unsafe fn add_filters(core: &ICoreWebView2) -> Result<()> {
    let newer = core.cast::<ICoreWebView2_22>();
    if newer.is_err() {
        // Before runtime 120 (end of 2023).
        warn!(target: "hook", "an old WebView2 runtime: requests of web workers are not intercepted");
    }
    for addresses in [w!("https://*"), w!("http://*")] {
        match &newer {
            Ok(newer) => newer.AddWebResourceRequestedFilterWithRequestSourceKinds(
                addresses,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
            )?,
            Err(_) => core
                .AddWebResourceRequestedFilter(addresses, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?,
        }
    }
    Ok(())
}

/// Let a request wait until it is known whether a file answers it.
unsafe fn on_request(
    args: ICoreWebView2WebResourceRequestedEventArgs,
    environment: &ICoreWebView2Environment,
    app: &AppHandle,
) -> Result<()> {
    let Some(request) = read_request(&args.Request()?)? else {
        return Ok(());
    };
    let waiting = UiThreadOnly(WaitingRequest {
        deferral: args.GetDeferral()?,
        environment: environment.clone(),
        args,
    });
    let cache = app.state::<Cache>().inner().clone();
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let answer = request.find(&cache).map(|file| request.answer(file));
        // SAFETY: the closure runs on the UI thread.
        let dispatched = app.run_on_main_thread(move || unsafe { waiting.get().finish(answer) });
        if let Err(e) = dispatched {
            // Pouch is quitting, and the web view with it.
            debug!(target: "hook", "a request stays unanswered: {e}");
        }
    });
    Ok(())
}

/// Save a copy of what the site sent.
unsafe fn on_response(
    args: &ICoreWebView2WebResourceResponseReceivedEventArgs,
    app: &AppHandle,
) -> Result<()> {
    let sent = args.Request()?;
    let Some(request) = read_request(&sent)? else {
        return Ok(());
    };
    if !came_from_the_site(&sent)? {
        debug!(target: "hook", "not saved (not from the site): {}", read_url(&sent)?);
        return Ok(());
    }
    let response = args.Response()?;
    let mut status = 0;
    response.StatusCode(&mut status)?;
    let Some(status) = u16::try_from(status)
        .ok()
        .and_then(|status| StatusCode::from_u16(status).ok())
    else {
        return Ok(());
    };
    let headers = read_headers(&response.Headers()?.GetIterator()?)?;
    if status == StatusCode::OK && policy::single_use(&headers).is_none() {
        forget_loaded_files(app);
    }
    let metadata = match request.keep(status, &headers) {
        Ok(metadata) => metadata,
        Err(reason) => {
            debug!(target: "hook", "not saved ({reason}): {}", read_url(&sent)?);
            return Ok(());
        }
    };

    let cache = app.state::<Cache>().inner().clone();
    let read = WebResourceResponseViewGetContentCompletedHandler::create(Box::new(
        move |result, content| {
            // Nothing to read: the transfer broke off, the page belongs to a
            // frame from another site, or it is larger than the 123 MB that
            // WebView2 hands out.
            let Some(content) = content.filter(|_| result.is_ok()) else {
                debug!(target: "hook", "not saved (no content, {result:?}): {}", metadata.original_url);
                return Ok(());
            };
            let body = read_all(&content)?;
            tauri::async_runtime::spawn_blocking(move || request.save(&cache, &body, metadata));
            Ok(())
        },
    ));
    response.GetContent(&read)
}

/// Whether the site sent the response to this request, as opposed to Pouch or a
/// service worker of the page. Those can make up an answer for any address, so a
/// page could leave a script of its own in the name of another site, to run
/// there later.
///
/// Only the browser's network code adds these headers, once nobody else has
/// answered, and pages cannot set them: `Host` with HTTP/1, `Sec-Fetch-Site`
/// with https.
unsafe fn came_from_the_site(request: &ICoreWebView2WebResourceRequest) -> Result<bool> {
    let headers = request.Headers()?;
    for name in [w!("Host"), w!("Sec-Fetch-Site")] {
        let mut found = BOOL::default();
        headers.Contains(name, &mut found)?;
        if found.as_bool() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Make the web views ask again for files that their pages have loaded.
///
/// They keep those in memory and use them again after a reload, without asking
/// Pouch, so an edit would not show. Nothing empties only that memory. It
/// happens as a side effect of clearing the disk cache, and with a period from
/// which there is nothing to clear, that is the only effect.
fn forget_loaded_files(app: &AppHandle) {
    /// Pages load many files at once. One time per second is enough, as nobody
    /// edits and reloads faster than that.
    static SCHEDULED: AtomicBool = AtomicBool::new(false);
    if SCHEDULED.swap(true, Ordering::Relaxed) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        SCHEDULED.store(false, Ordering::Relaxed);
        // All windows share their memory cache, so any of them will do.
        let Some(window) = app.webview_windows().into_values().next() else {
            return;
        };
        // SAFETY: Tauri runs the closure on the UI thread, with the window's
        // live web view.
        let dispatched = window.with_webview(|webview| unsafe {
            empty_memory_cache(&webview)
                .unwrap_or_else(|e| warn!(target: "hook", "edits may show only later: {e}"));
        });
        if let Err(e) = dispatched {
            debug!(target: "hook", "the window is gone: {e}");
        }
    });
}

unsafe fn empty_memory_cache(webview: &PlatformWebview) -> Result<()> {
    let core = webview.controller().CoreWebView2()?;
    let profile: ICoreWebView2Profile2 = core.cast::<ICoreWebView2_13>()?.Profile()?.cast()?;
    let (start, end) = (1.0, 2.0); // seconds since 1970
    profile.ClearBrowsingDataInTimeRange(
        COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE,
        start,
        end,
        &ClearBrowsingDataCompletedHandler::create(Box::new(|result| result)),
    )
}

/// A request that WebView2 holds back until [`Self::finish`].
struct WaitingRequest {
    args: ICoreWebView2WebResourceRequestedEventArgs,
    deferral: ICoreWebView2Deferral,
    environment: ICoreWebView2Environment,
}

impl WaitingRequest {
    unsafe fn finish(self, answer: Option<Response<Vec<u8>>>) {
        let result = match answer {
            Some(answer) => self.respond(answer),
            None => self.ask_the_site(),
        };
        // Whatever goes wrong here, the web view then loads the address itself.
        if let Err(e) = result.and_then(|()| self.deferral.Complete()) {
            warn!(target: "hook", "a request was not answered: {e}");
            let _ = self.deferral.Complete();
        }
    }

    unsafe fn respond(&self, answer: Response<Vec<u8>>) -> Result<()> {
        let headers = answer
            .headers()
            .iter()
            .filter_map(|(name, value)| Some(format!("{name}: {}", value.to_str().ok()?)))
            .collect::<Vec<_>>()
            .join("\r\n");
        // The stream copies the body. Its length has 32 bits.
        let body = answer.body();
        let content = u32::try_from(body.len())
            .ok()
            .filter(|length| *length > 0)
            .and_then(|_| SHCreateMemStream(Some(body)));
        let response = self.environment.CreateWebResourceResponse(
            content.as_ref(),
            answer.status().as_u16().into(),
            &HSTRING::from(answer.status().canonical_reason().unwrap_or_default()),
            &HSTRING::from(headers),
        )?;
        self.args.SetResponse(&response)
    }

    /// The browser cache may still hold a version from before the user deleted
    /// the file. This has the browser check with the site first, as it does for
    /// a page that is reloaded.
    unsafe fn ask_the_site(&self) -> Result<()> {
        let headers = self.args.Request()?.Headers()?;
        let mut decided = BOOL::default();
        headers.Contains(w!("Cache-Control"), &mut decided)?;
        if !decided.as_bool() {
            headers.SetHeader(w!("Cache-Control"), w!("max-age=0"))?;
        }
        Ok(())
    }
}

/// A WebView2 object on its way through other threads.
struct UiThreadOnly<T>(T);

// SAFETY: other threads only pass it on. It is used and released on the UI
// thread, unless the event loop is gone and with it the web view.
unsafe impl<T> Send for UiThreadOnly<T> {}

impl<T> UiThreadOnly<T> {
    /// Only on the UI thread. (A closure that used the field directly would
    /// take the field and leave this wrapper behind.)
    unsafe fn get(self) -> T {
        self.0
    }
}

/// The request, if Pouch has a say in it.
unsafe fn read_request(
    request: &ICoreWebView2WebResourceRequest,
) -> Result<Option<policy::Request>> {
    let mut method = PWSTR::null();
    request.Method(&mut method)?;
    let method = take_pwstr(method);
    if method != "GET" {
        return Ok(None);
    }
    let mut headers = read_headers(&request.Headers()?.GetIterator()?)?;
    renewal::complete(&mut headers);
    Ok(policy::Request::new(
        &Method::GET,
        &read_url(request)?,
        &headers,
    ))
}

unsafe fn read_url(request: &ICoreWebView2WebResourceRequest) -> Result<String> {
    let mut url = PWSTR::null();
    request.Uri(&mut url)?;
    Ok(take_pwstr(url))
}

unsafe fn read_headers(lines: &ICoreWebView2HttpHeadersCollectionIterator) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    let mut more = BOOL::default();
    lines.HasCurrentHeader(&mut more)?;
    while more.as_bool() {
        let (mut name, mut value) = (PWSTR::null(), PWSTR::null());
        lines.GetCurrentHeader(&mut name, &mut value)?;
        let (name, value) = (take_pwstr(name), take_pwstr(value));
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) {
            headers.append(name, value);
        }
        lines.MoveNext(&mut more)?;
    }
    Ok(headers)
}

unsafe fn read_all(content: &IStream) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    let mut chunk = vec![0; 256 * 1024];
    loop {
        let mut read = 0;
        content
            .Read(
                chunk.as_mut_ptr().cast(),
                chunk.len() as u32,
                Some(&mut read),
            )
            .ok()?;
        if read == 0 {
            return Ok(body);
        }
        body.extend_from_slice(&chunk[..read as usize]);
    }
}
