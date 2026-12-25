//! Reloading a page without the cache: the site has to send everything again
//! that the user has not changed.
//!
//! The requests should say so with `Cache-Control: no-cache`, but WebKit leaves
//! that out for the pages of frames and for what is in them, and WebView2 for
//! all of them.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use http::{header, HeaderMap, HeaderValue};

use super::policy::has_directive;

/// The window whose page is on its way, and since when.
static RELOADING: Mutex<Option<(String, Instant)>> = Mutex::new(None);

/// For pages that never finish.
const LONGEST: Duration = Duration::from_secs(30);

fn reloading() -> MutexGuard<'static, Option<(String, Instant)>> {
    RELOADING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `window` loads its page again without the cache.
pub(crate) fn begin(window: &str) {
    *reloading() = Some((window.to_owned(), Instant::now()));
}

/// The page in `window` is complete.
pub(crate) fn end(window: &str) {
    reloading().take_if(|(reloading, _)| reloading == window);
}

/// Add what the web view leaves out. Requests do not tell which window they are
/// for, so for this moment it goes for all of them.
pub(crate) fn complete(request: &mut HeaderMap) {
    let since = reloading().as_ref().map(|(_, since)| since.elapsed());
    if since.is_some_and(|since| since < LONGEST) && !has_directive(request, "no-cache") {
        request.append(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
}
