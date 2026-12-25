//! What WebKit has of its own, which comes before the proxy.
//!
//! The proxy has WebKit ask each time, but that only helps with what WebKit
//! loads from now on. What an older version of Pouch passed on can count as
//! fresh for a year, and so can files of addresses that were in `ignore_urls`
//! until now. The service workers of sites have copies as well. For all of
//! these, a file in `overrides/` would not show.

use std::cell::Cell;
use std::rc::Rc;

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSRunLoop, NSSet, NSUUID};
use objc2_web_kit::{
    WKWebsiteDataStore, WKWebsiteDataTypeDiskCache, WKWebsiteDataTypeMemoryCache,
    WKWebsiteDataTypeServiceWorkerRegistrations,
};
use tracing::{debug, warn};

use crate::hook::ignore_filter;
use crate::storage;

/// Goes up when WebKit has to forget what earlier versions let it keep.
const VERSION: u32 = 1;

const STORAGE_KEY: &str = "web_view_cache";

/// How long the first window waits. The rest then happens in the background.
const PATIENCE_SECONDS: f64 = 3.0;

/// Empty the cache if it is from before such a change. Cookies and everything
/// else that sites store stay. Must run before the first window opens.
pub(super) fn empty_if_outdated(data_store: [u8; 16], mtm: MainThreadMarker) {
    let rules = format!("{VERSION} {}", ignore_filter::fingerprint());
    if storage::get(STORAGE_KEY).is_some_and(|emptied: String| emptied == rules) {
        return;
    }

    let done = Rc::new(Cell::new(false));
    let report = Rc::clone(&done);
    // SAFETY: on the main thread. WebKit exports the constants, and calls the
    // block there as well.
    unsafe {
        let store =
            WKWebsiteDataStore::dataStoreForIdentifier(&NSUUID::from_bytes(data_store), mtm);
        store.removeDataOfTypes_modifiedSince_completionHandler(
            &NSSet::from_slice(&[
                WKWebsiteDataTypeDiskCache,
                WKWebsiteDataTypeMemoryCache,
                WKWebsiteDataTypeServiceWorkerRegistrations,
            ]),
            &NSDate::distantPast(),
            &RcBlock::new(move || report.set(true)),
        );
    }

    let deadline = NSDate::dateWithTimeIntervalSinceNow(PATIENCE_SECONDS);
    let run_loop = NSRunLoop::currentRunLoop();
    while !done.get() && deadline.timeIntervalSinceNow() > 0.0 {
        // SAFETY: Foundation exports the constant.
        run_loop.runMode_beforeDate(unsafe { NSDefaultRunLoopMode }, &deadline);
    }
    if done.get() {
        debug!(target: "hook", "[mitm] emptied the cache of the web views");
        storage::set(STORAGE_KEY, &rules);
    } else {
        warn!(target: "hook", "[mitm] the cache of the web views takes long to empty; edits may not show yet");
    }
}
