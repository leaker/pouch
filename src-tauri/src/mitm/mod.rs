//! The local proxy that shows pages the files in `overrides/` (macOS only).
//!
//! The web views send everything through `127.0.0.1:<port>`, by Tauri's
//! `macos-proxy` feature. [`proxy`] faces them, [`sites`] the internet, and
//! [`handler`] decides between a file and the site.
//!
//! Windows needs no proxy: WebView2 has events for all of this (see
//! `hook/platform/windows.rs`).

mod connector;
mod copy;
mod handler;
mod identity;
mod network;
pub mod old_root;
mod proxy;
mod sites;
#[cfg(test)]
mod tests;
mod web_view_cache;

use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};

use tokio::runtime::Runtime;
use tokio_rustls::rustls::pki_types::CertificateDer;

use crate::cache_store::Cache;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Set on successful [`start`] so other modules (the webview builder) can
/// ask "what port did the proxy bind to?" without re-running startup.
static PROXY_PORT: OnceLock<u16> = OnceLock::new();

/// What the proxy shows to the web views.
static CERTIFICATE: OnceLock<CertificateDer> = OnceLock::new();

/// Dedicated multi-thread runtime for the proxy. Separate from Tauri's runtime,
/// so nothing that happens there slows pages down.
static MITM_RT: OnceLock<Runtime> = OnceLock::new();

/// Start the proxy on a free port of `127.0.0.1`, in a runtime of its own.
pub fn start(cache: Cache) -> Result<(), BoxError> {
    allow_many_open_files();
    remove_old_list();

    let identity = identity::Identity::new()?;
    let proxy = proxy::Proxy::new(&identity, sites::Sites::new(&[])?, cache);

    // Listening does not wait for the runtime, so that the port is known before
    // the first window opens.
    let listener = std::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();

    let rt = MITM_RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("mitm-tokio")
            .build()
            .expect("failed to build tokio runtime for the MITM proxy")
    });
    // Handing the socket to tokio only works inside of its runtime.
    let _enter = rt.enter();
    let listener = tokio::net::TcpListener::from_std(listener)?;
    rt.spawn(Arc::new(proxy).run(listener));

    let _ = CERTIFICATE.set(identity.certificate);
    let _ = PROXY_PORT.set(port);
    tracing::info!(target: "hook", "[mitm] listening on 127.0.0.1:{port}");
    Ok(())
}

/// Whether a server that shows this certificate is the proxy.
pub fn is_own_certificate(der: &[u8]) -> bool {
    CERTIFICATE.get().is_some_and(|own| **own == *der)
}

/// Every connection of a page takes two sockets here, and apps that the Finder
/// starts may only have 256 files open.
fn allow_many_open_files() {
    /// `OPEN_MAX` in macOS' <sys/syslimits.h>, which every Mac allows.
    const ENOUGH: libc::rlim_t = 10_240;
    // SAFETY: both calls only read or write the struct behind the pointer.
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < ENOUGH {
            limit.rlim_cur = limit.rlim_max.min(ENOUGH);
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

/// Up to version 2.1 Pouch kept a list of sites that it left alone.
fn remove_old_list() {
    if let Some(folder) = crate::util::macos_app_support_dir() {
        let folder = folder.join("cache");
        if std::fs::remove_file(folder.join("learned_passthrough.db")).is_ok() {
            // Only works if nothing else is in there.
            let _ = std::fs::remove_dir(folder);
        }
    }
}

/// Port the proxy is listening on, if [`start`] succeeded. Read by
/// [`apply_proxy_to_builder`] when configuring each WKWebView.
pub fn proxy_port() -> Option<u16> {
    PROXY_PORT.get().copied()
}

/// Stable, well-known data-store identifier for every Pouch WKWebView
/// (`WKWebsiteDataStore::dataStoreForIdentifier:`). Hard-coded so it
/// never changes across launches — switching identifiers would create a
/// fresh empty data store and orphan all previously-persisted cookies /
/// `localStorage` / IndexedDB.
///
/// The identifier itself is not user-identifying — every Pouch install
/// uses the same UUID; it's effectively a namespace tag the WebKit
/// network process uses to derive the on-disk container at
/// `~/Library/WebKit/<bundle>/WebsiteDataStore/<UUID>/`.
///
/// **Why this exists:** WKWebView's `defaultDataStore` resolves its
/// container path via `_WKWebsiteDataStoreConfiguration` defaults that
/// rely on a code-signed app container. For unsigned / ad-hoc-signed
/// debug binaries (everything except a notarised release on macOS),
/// container resolution fails inside the NetworkProcess and cookies
/// silently never reach disk. Calling
/// `dataStoreForIdentifier:` instead routes the data store through the
/// per-identifier path which **does** persist for unsigned binaries —
/// confirmed by inspecting `~/Library/WebKit/.../Cookies/` after a
/// relaunch.
///
/// Generated via `uuidgen` on 2026-05-10. UUID:
/// `1E295A15-F723-4732-A4E4-62A8E89946C6`. Decoded big-endian to bytes
/// below; do not edit by hand without re-decoding.
#[cfg(target_os = "macos")]
const POUCH_DATA_STORE_ID: [u8; 16] = [
    0x1E, 0x29, 0x5A, 0x15, 0xF7, 0x23, 0x47, 0x32, 0xA4, 0xE4, 0x62, 0xA8, 0xE8, 0x99, 0x46, 0xC6,
];

/// Configure a [`tauri::WebviewWindowBuilder`] for the macOS WKWebView path.
/// Two responsibilities, intentionally chained in this order:
///
/// 1. **`.profile_identifier(...)`** — pin the WKWebView to a
///    `dataStoreForIdentifier:`-backed `WKWebsiteDataStore` so cookies
///    and other site data persist across launches even for
///    unsigned / ad-hoc-signed binaries (see [`POUCH_DATA_STORE_ID`]
///    docs for the full rationale). Must be set before `.proxy_url(...)`
///    in case wry's builder applies them in declaration order — proxy
///    config lives on the data store object on macOS 14+, so the data
///    store has to exist first.
/// 2. **`.proxy_url(...)`** — route the WKWebView's network stack
///    through the local MITM proxy. Requires the `macos-proxy` Tauri
///    feature flag (enabled in `Cargo.toml`); under the hood wry
///    forwards this to macOS 14+'s `nw_proxy_config_create_http_connect`
///    for `WKWebsiteDataStore.proxyConfigurations`.
///
/// No-ops gracefully (returns `builder` unchanged with a log line) when
/// either the proxy hasn't started yet or the localhost URL fails to
/// parse — neither should happen in practice (setup guarantees `start()`
/// runs before any webview is created), but we don't want a spurious
/// panic to take down the entire window-creation path.
///
/// macOS-only: Windows uses WebView2's native `WebResourceRequested`
/// API (see `hook/platform/windows.rs`), so the windows builder does
/// not call this helper.
#[cfg(target_os = "macos")]
pub fn apply_proxy_to_builder<R: tauri::Runtime, M: tauri::Manager<R>>(
    builder: tauri::WebviewWindowBuilder<'_, R, M>,
) -> tauri::WebviewWindowBuilder<'_, R, M> {
    // Pin to a per-identifier data store so cookies persist on unsigned
    // binaries. Always applied regardless of proxy state — the two configs
    // are independent and the cookie fix matters even if the proxy somehow
    // failed to start.
    let builder = builder
        .incognito(false)
        .profile_identifier(POUCH_DATA_STORE_ID);
    tracing::info!(
        target: "hook",
        "[mitm] webview data_store_identifier set"
    );

    let Some(port) = proxy_port() else {
        tracing::warn!(
            target: "hook",
            "[mitm] proxy_port() unavailable, webview not routed through proxy"
        );
        return builder;
    };
    match format!("http://127.0.0.1:{port}").parse::<url::Url>() {
        Ok(proxy_url) => {
            tracing::info!(
                target: "hook",
                "[mitm] webview proxy_url set to 127.0.0.1:{port}"
            );
            builder.proxy_url(proxy_url)
        }
        Err(e) => {
            tracing::error!(target: "hook", "[mitm] proxy_url parse failed: {e}");
            builder
        }
    }
}

/// Make WebKit forget what it loaded under other rules, if there is any of it.
/// Call it on the main thread, before the first window opens.
pub fn empty_outdated_web_view_cache() {
    if let Some(mtm) = objc2::MainThreadMarker::new() {
        web_view_cache::empty_if_outdated(POUCH_DATA_STORE_ID, mtm);
    }
}
