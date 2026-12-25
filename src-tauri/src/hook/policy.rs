//! The rules for what Pouch answers from `overrides/` and what it saves there.
//! Both interceptors follow them: the proxy on macOS (`crate::mitm::handler`)
//! and the handler in the web view on Windows (`crate::hook::platform`).
//!
//! A file that the user made or changed always answers. An untouched copy is
//! only a cache: it steps back when the page wants live data, or when the site
//! may have answered this request differently.
//!
//! Unless the user switches `static_files_only` off, sites work as in any
//! browser: Pouch keeps copies of static files only (see
//! [`Request::not_static`]), and once the time is up for which the site lets
//! them be used, it asks for a newer one.

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use std::sync::{Mutex, OnceLock, PoisonError};

use http::header::{self, AsHeaderName, HeaderMap, HeaderName, HeaderValue};
use http::{Method, Response, StatusCode};
use time::format_description::well_known::{Rfc2822, Rfc3339};
use time::{Duration, OffsetDateTime};
use tracing::{debug, info, warn};
use url::{Host, Url};

use crate::cache_store::{self, Cache, CacheKey, Metadata, Stored, WriteOutcome};
use crate::hook::ignore_filter;
use crate::logging::TRAFFIC;

/// The largest body that is saved.
pub const MAX_BODY: u64 = 512 * 1024 * 1024;

/// Response headers that describe a single transfer instead of the file, or
/// that must not take effect a second time. The content type has its own field.
const NOT_SAVED: &[&str] = &[
    "age",
    "clear-site-data",
    "connection",
    "content-encoding",
    "content-length",
    "content-type",
    "date",
    "keep-alive",
    "proxy-authenticate",
    "proxy-connection",
    "set-cookie",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Response headers that the sidecar shows, but that do not go out with the
/// file. The user may change the file at any time, so the web view has to ask
/// again each time, and what the site said about its own version is void.
const NOT_REPLAYED: &[&str] = &[
    "accept-ranges",
    "cache-control",
    "content-range",
    "etag",
    "expires",
    "last-modified",
    "pragma",
];

/// `static_files_only` of `hook.conf.toml`, once that has been read.
static STATIC_FILES_ONLY: OnceLock<bool> = OnceLock::new();

/// Whether to keep copies of static files only, from now on.
pub fn set_static_files_only(on: bool) {
    let _ = STATIC_FILES_ONLY.set(on);
}

/// What there is in `overrides/` for a request.
pub struct Found {
    pub file: Stored,
    /// It is an untouched copy, and the site may have a newer version by now.
    pub is_outdated: bool,
}

/// A request that Pouch has a say in.
#[derive(Debug, Clone)]
pub struct Request {
    key: CacheKey,
    headers: HeaderMap,
    static_files_only: bool,
}

impl Request {
    /// `None` means hands off, for the request and for its response: it is not
    /// a GET, opens a WebSocket, stays on this computer, or the user listed its
    /// address in `ignore_urls`.
    pub fn new(method: &Method, url: &str, headers: &HeaderMap) -> Option<Self> {
        if method != Method::GET
            || headers.contains_key(header::UPGRADE)
            || headers.contains_key(header::SEC_WEBSOCKET_KEY)
        {
            return None;
        }
        let key = CacheKey::from_url(url)
            .inspect_err(|e| debug!(target: "hook", "left alone ({e}): {url}"))
            .ok()?;
        if is_this_computer(key.url()) || ignore_filter::is_ignored(key.url()) {
            return None;
        }
        Some(Self {
            key,
            headers: headers.clone(),
            static_files_only: STATIC_FILES_ONLY.get().is_some_and(|on| *on),
        })
    }

    /// The file that answers this request, if there is one. Blocks.
    #[cfg(any(windows, test))]
    pub fn find(&self, cache: &Cache) -> Option<Stored> {
        let found = self.look_up(cache)?;
        (!found.is_outdated).then_some(found.file)
    }

    /// The file for this request, unless it is a copy of another answer. Blocks.
    pub fn look_up(&self, cache: &Cache) -> Option<Found> {
        let file = cache.read(&self.key)?;
        let fits = file.edited || self.fits(&file.metadata);
        let is_outdated = !file.edited && self.is_outdated(&file.metadata);
        debug!(
            target: "hook",
            "{} {} ({} bytes, {})",
            if fits && !is_outdated { "answered from" } else { "not answered from" },
            self.key,
            file.body.len(),
            match (file.edited, is_outdated) {
                (true, _) => "edited",
                (false, true) => "outdated",
                (false, false) => "untouched",
            }
        );
        if file.edited {
            self.tell_that_it_answers();
        }
        fits.then_some(Found { file, is_outdated })
    }

    /// The log says once which files of the user's own are in use. Nothing else
    /// shows whether a file has the right name.
    fn tell_that_it_answers(&self) {
        static TOLD: Mutex<Option<HashSet<String>>> = Mutex::new(None);
        let file = self.key.to_string();
        let mut told = TOLD.lock().unwrap_or_else(PoisonError::into_inner);
        if told.get_or_insert_default().insert(file) {
            info!(target: "hook", "[overrides] in use: {}", self.key);
        }
    }

    /// Whether an untouched copy is as good as the answer of the site.
    fn fits(&self, copy: &Metadata) -> bool {
        !self.wants_live_data()
            // Saved by an older version, or while `static_files_only` was off.
            && !(self.static_files_only && self.not_static(copy).is_some())
            && self.unwelcome_origin(copy).is_none()
            && copy
                .vary
                .iter()
                .all(|(name, checksum)| header_checksum(&self.headers, name) == *checksum)
    }

    /// As when the user reloads a page without the cache.
    fn wants_a_new_copy(&self) -> bool {
        has_directive(&self.headers, "no-cache")
            || tokens(&self.headers, header::PRAGMA).any(|token| token == "no-cache")
    }

    fn wants_live_data(&self) -> bool {
        self.wants_a_new_copy()
            || has_directive(&self.headers, "no-store")
            || tokens(&self.headers, header::ACCEPT)
                .any(|accepted| without_parameters(&accepted) == "text/event-stream")
            || self.headers.contains_key(header::AUTHORIZATION)
    }

    /// Why a copy of this file could keep the site from working, if it could:
    /// the site forbids to keep it, or it is a page or data, which change.
    ///
    /// Servers also make up scripts and pictures as they are asked for them,
    /// such as the picture of a captcha. So the address has to look like that of
    /// a file, or the site has to say that it can be used again.
    fn not_static(&self, file: &Metadata) -> Option<&'static str> {
        let headers = header_map(&file.forwarded_headers);
        let reusable = reusable(&headers, &file.saved_at);
        if reusable == Some(false) || file.vary.contains_key("*") {
            return Some("the site forbids it");
        }
        let segments = self.key.url().path_segments();
        let name = segments.and_then(Iterator::last).unwrap_or_default();
        let is_named = cache_store::type_of_name(name).is_some_and(is_building_block);
        let content_type = file.content_type.as_deref().unwrap_or_default();
        let is_static = match without_parameters(content_type).as_str() {
            // The server does not know the type.
            "" | "application/octet-stream" | "binary/octet-stream" => is_named,
            // The list of the parts of a live stream.
            essence if essence.ends_with("mpegurl") => false,
            essence => is_building_block(essence) && (is_named || reusable == Some(true)),
        };
        (!is_static).then_some("not a static file")
    }

    /// Whether the site has to be asked for a newer version of this copy.
    /// Without `static_files_only`, copies stay until the user wants new ones.
    fn is_outdated(&self, copy: &Metadata) -> bool {
        self.static_files_only && !is_current(copy, OffsetDateTime::now_utc())
    }

    /// The site of the page that asks, if the headers saved with the file keep
    /// that site out. The web view only names it for requests that follow CORS.
    fn unwelcome_origin(&self, saved: &Metadata) -> Option<&HeaderValue> {
        let origin = self.headers.get(header::ORIGIN)?;
        let welcome = saved
            .header("access-control-allow-origin")
            .is_some_and(|allowed| allowed == "*" || origin == allowed)
            || origin == self.key.url().origin().ascii_serialization().as_str();
        (!welcome).then_some(origin)
    }

    /// The response for a file that [`Self::find`] returned.
    pub fn answer(&self, stored: Stored) -> Response<Vec<u8>> {
        let mut headers = header_map(&stored.metadata.forwarded_headers);
        for name in NOT_SAVED.iter().chain(NOT_REPLAYED) {
            headers.remove(*name);
        }
        let content_type = stored.metadata.content_type.as_deref();
        if let Some(value) = content_type.and_then(|value| HeaderValue::from_str(value).ok()) {
            headers.insert(header::CONTENT_TYPE, value);
        }
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));

        // Sites often name the one page that asked, so an edited font or script
        // would fail on the next page. Documents and data stay closed: they may
        // be private, and any site could ask for them. Users can open a file of
        // their own with this header in its sidecar.
        if let Some(origin) = self
            .unwelcome_origin(&stored.metadata)
            .filter(|_| content_type.is_some_and(is_building_block))
        {
            headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
        }

        let mut body = stored.body;
        let length = body.len();
        let (status, content_range) = match requested_range(&self.headers, length) {
            Ok(None) => (StatusCode::OK, None),
            Ok(Some(range)) => {
                body.truncate(range.end);
                body.drain(..range.start);
                let sent = format!("bytes {}-{}/{length}", range.start, range.end - 1);
                (StatusCode::PARTIAL_CONTENT, Some(sent))
            }
            Err(Unsatisfiable) => {
                body.clear();
                let available = format!("bytes */{length}");
                (StatusCode::RANGE_NOT_SATISFIABLE, Some(available))
            }
        };
        if let Some(value) = content_range.and_then(|text| HeaderValue::try_from(text).ok()) {
            headers.insert(header::CONTENT_RANGE, value);
        }
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(body.len()));

        let mut response = Response::new(body);
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        response
    }

    /// Whether the site's response is saved: either what to write next to its
    /// body, or the reason why not.
    ///
    /// Some of what is saved hardly ever answers a request untouched, such as
    /// pages that depend on cookies. Those copies are there to be edited.
    pub fn keep(&self, status: StatusCode, headers: &HeaderMap) -> Result<Metadata, &'static str> {
        if status != StatusCode::OK {
            return Err("status");
        }
        if let Some(reason) = single_use(headers) {
            return Err(reason);
        }
        if has_directive(headers, "private") {
            return Err("private");
        }
        if has_directive(&self.headers, "no-store") {
            return Err("no-store in the request");
        }
        let text = |name: HeaderName| Some(headers.get(name)?.to_str().ok()?.to_string());
        let content_type = text(header::CONTENT_TYPE);
        if content_type.as_deref().is_some_and(is_endless) {
            return Err("stream");
        }
        let opens =
            |content_type: &str| is_document(content_type) || is_building_block(content_type);
        if is_download(headers)
            // A link to a file, which the web view does not know how to show.
            || is_page(&self.headers) && !content_type.as_deref().is_none_or(opens)
        {
            return Err("download");
        }
        if text(header::CONTENT_LENGTH)
            .and_then(|length| length.parse::<u64>().ok())
            .is_some_and(|length| length > MAX_BODY)
        {
            return Err("size");
        }

        let metadata = Metadata {
            original_url: self.key.url().to_string(),
            content_type,
            etag: text(header::ETAG),
            last_modified: text(header::LAST_MODIFIED),
            saved_at: cache_store::timestamp(),
            forwarded_headers: headers
                .iter()
                .filter(|(name, _)| !NOT_SAVED.contains(&name.as_str()))
                .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.into())))
                .collect(),
            vary: self.varying(headers),
            crc32: None,
        };
        match self.not_static(&metadata) {
            Some(reason) if self.static_files_only => Err(reason),
            _ => Ok(metadata),
        }
    }

    /// Checksums of the request headers that this response depends on.
    fn varying(&self, response: &HeaderMap) -> BTreeMap<String, Option<u32>> {
        let signed_in = self.headers.contains_key(header::AUTHORIZATION);
        // Few sites say that a page is another one after signing in. Load
        // balancers send cookies with everything, so building blocks do not
        // count, neither here nor below.
        let depends_on_cookies = !response
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(is_building_block);
        // A page that comes with a cookie often holds a token that only works
        // together with it, and the cookie is not saved.
        let for_one_visit = depends_on_cookies && response.contains_key(header::SET_COOKIE);
        tokens(response, header::VARY)
            .chain(signed_in.then(|| header::AUTHORIZATION.to_string()))
            .chain(depends_on_cookies.then(|| header::COOKIE.to_string()))
            .chain(for_one_visit.then(|| "*".to_string()))
            // These never change here, or have a rule of their own.
            .filter(|name| {
                !name.starts_with("sec-ch-")
                    && !matches!(
                        name.as_str(),
                        "accept-encoding" | "accept-language" | "origin" | "user-agent"
                    )
            })
            .map(|name| {
                // `*` means "more than the headers". No request has a header of
                // that name, so any checksum keeps the copy from answering.
                let checksum = match name.as_str() {
                    "*" => Some(0),
                    _ => header_checksum(&self.headers, &name),
                };
                (name, checksum)
            })
            .collect()
    }

    /// Have the site send the file only if it has another one than `copy`, as
    /// far as that has a version, and the web view does not ask for one itself.
    /// Without another one, the site answers with "not modified".
    #[cfg(any(target_os = "macos", test))]
    pub fn ask_for_newer(&self, headers: &mut HeaderMap, copy: &Metadata) -> bool {
        const CONDITIONS: [HeaderName; 5] = [
            header::IF_MATCH,
            header::IF_MODIFIED_SINCE,
            header::IF_NONE_MATCH,
            header::IF_RANGE,
            header::IF_UNMODIFIED_SINCE,
        ];
        if CONDITIONS.iter().any(|name| headers.contains_key(name))
            || !self.key.may_renew(&copy.original_url)
        {
            return false;
        }
        for (name, version) in [
            (header::IF_NONE_MATCH, &copy.etag),
            (header::IF_MODIFIED_SINCE, &copy.last_modified),
        ] {
            let value = version.as_deref().map(HeaderValue::from_str);
            if let Some(Ok(value)) = value {
                headers.insert(name, value);
            }
        }
        CONDITIONS.iter().any(|name| headers.contains_key(name))
    }

    /// The site has no newer version than the copy in `cache`, so the time for
    /// which that can be used starts again. Blocks.
    pub fn confirm(&self, cache: &Cache, response: &HeaderMap) {
        let amended = cache.amend(&self.key, |copy| {
            for name in [header::CACHE_CONTROL, header::EXPIRES] {
                if !response.contains_key(&name) {
                    continue;
                }
                let is_other =
                    |(known, _): &(String, String)| !known.eq_ignore_ascii_case(name.as_str());
                copy.forwarded_headers.retain(is_other);
                let lines = response.get_all(&name).into_iter();
                let lines =
                    lines.filter_map(|value| Some((name.to_string(), value.to_str().ok()?.into())));
                copy.forwarded_headers.extend(lines);
            }
            copy.saved_at = cache_store::timestamp();
            // Otherwise the site is asked each time anyway.
            is_current(copy, OffsetDateTime::now_utc())
        });
        if let Err(e) = amended {
            warn!(target: "hook", "cannot save that {} is current: {e}", self.key);
        }
    }

    /// Save a response that [`Self::keep`] approved of. If the site had to be
    /// asked for a page, this is the version that the user sees and may want to
    /// edit, so it replaces an untouched copy, as it does one that is out of
    /// date. Blocks.
    pub fn save(&self, cache: &Cache, body: &[u8], metadata: Metadata) {
        if body.is_empty() {
            debug!(target: "hook", "not saved (empty): {}", self.key);
            return;
        }
        let is_outdated = cache
            .read(&self.key)
            .is_some_and(|copy| !copy.edited && self.is_outdated(&copy.metadata));
        let renew = is_outdated || self.wants_a_new_copy() || is_page(&self.headers);
        match cache.write(&self.key, body, metadata, renew) {
            Ok(WriteOutcome::Stored) => {
                info!(target: TRAFFIC, "saved {} ({} bytes)", self.key, body.len());
            }
            Ok(WriteOutcome::KeptExisting) => {
                debug!(target: "hook", "not saved (there is a file): {}", self.key);
                if is_outdated {
                    // The site sent the same file again.
                    self.confirm(cache, &HeaderMap::new());
                }
            }
            Err(e) => warn!(target: "hook", "cannot save {}: {e}", self.key),
        }
    }
}

/// Why this response is out of date as soon as it arrives, if it is.
pub fn single_use(response: &HeaderMap) -> Option<&'static str> {
    ["no-store", "no-cache", "max-age=0", "s-maxage=0"]
        .into_iter()
        .find(|directive| has_directive(response, directive))
}

/// Whether the time for which the site lets a copy be used is not over at `now`.
fn is_current(copy: &Metadata, now: OffsetDateTime) -> bool {
    OffsetDateTime::parse(&copy.saved_at, &Rfc3339)
        .is_ok_and(|saved| (Duration::ZERO..lifetime(copy, saved)).contains(&(now - saved)))
}

/// For how long a copy can be used, as browsers calculate it (RFC 9111, 4.2).
/// The time that the file spent in other caches is not known any more.
fn lifetime(copy: &Metadata, saved: OffsetDateTime) -> Duration {
    let headers = header_map(&copy.forwarded_headers);
    if has_directive(&headers, "max-age") {
        let seconds = directives(&headers)
            .find_map(|directive| directive.strip_prefix("max-age=")?.parse::<u32>().ok());
        return Duration::seconds(seconds.unwrap_or_default().into());
    }
    let date = |text: &str| OffsetDateTime::parse(text, &Rfc2822).ok();
    if let Some(expires) = copy.header("expires") {
        return date(expires).map_or(Duration::ZERO, |expires| expires - saved);
    }
    // The site leaves it open. What has not changed for long will hardly do so
    // right now.
    let changed = copy.last_modified.as_deref().and_then(date);
    changed.map_or(Duration::ZERO, |changed| (saved - changed) / 10)
}

/// Whether the site lets a file be used again, if it says anything about that.
/// `Cache-Control` counts before the older headers (RFC 9111, 5.3 and 5.4).
fn reusable(response: &HeaderMap, received: &str) -> Option<bool> {
    let allows = |directive: &&str| has_directive(response, directive);
    if single_use(response).is_some() || has_directive(response, "private") {
        return Some(false);
    }
    if ["max-age", "s-maxage", "immutable"].iter().any(allows) {
        return Some(true);
    }
    if !response.contains_key(header::CACHE_CONTROL)
        && tokens(response, header::PRAGMA).any(|token| token == "no-cache")
    {
        return Some(false);
    }
    // Many sites send `0`, or a day long ago.
    let expires = response.get(header::EXPIRES)?.to_str().ok();
    let expires = expires.and_then(|date| OffsetDateTime::parse(date, &Rfc2822).ok());
    Some(expires > OffsetDateTime::parse(received, &Rfc3339).ok())
}

/// The headers of a sidecar, without those that make no sense.
fn header_map(lines: &[(String, String)]) -> HeaderMap {
    let lines = lines.iter().filter_map(|(name, value)| {
        let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
        Some((name, HeaderValue::from_str(value).ok()?))
    });
    let mut headers = HeaderMap::new();
    for (name, value) in lines {
        headers.append(name, value);
    }
    headers
}

/// Whether any `Cache-Control` line contains `wanted`, which is either a name
/// (`private`) or a name with a value (`max-age=0`).
pub fn has_directive(headers: &HeaderMap, wanted: &str) -> bool {
    directives(headers)
        .any(|directive| directive == wanted || directive.split('=').next() == Some(wanted))
}

/// What all `Cache-Control` lines say. Some sites separate the parts with a
/// semicolon.
fn directives(headers: &HeaderMap) -> impl Iterator<Item = String> + '_ {
    tokens(headers, header::CACHE_CONTROL).flat_map(|token| {
        let parts = token.split(';').map(|part| part.replace([' ', '"'], ""));
        parts.collect::<Vec<_>>()
    })
}

/// Whether the answer to a request is what a window shows. (Without
/// `Sec-Fetch-Dest`, frames look the same.)
pub fn is_page(request: &HeaderMap) -> bool {
    match request.get("sec-fetch-dest") {
        Some(destination) => destination == "document",
        // WebKit tells http sites nothing about it.
        None => request
            .get(header::ACCEPT)
            .is_some_and(|types| types.as_bytes().starts_with(b"text/html")),
    }
}

/// The comma-separated values of a header in lower case, from all its lines.
pub fn tokens(headers: &HeaderMap, name: impl AsHeaderName) -> impl Iterator<Item = String> + '_ {
    headers
        .get_all(name)
        .into_iter()
        .filter_map(|line| line.to_str().ok())
        .flat_map(|line| line.split(','))
        .map(|token| token.trim().to_ascii_lowercase())
        .filter(|token| !token.is_empty())
}

/// `Text/HTML; charset=utf-8` → `text/html`
fn without_parameters(value: &str) -> String {
    let essence = value.split(';').next().unwrap_or_default();
    essence.trim().to_ascii_lowercase()
}

/// `None` when the request has no such header. A checksum, because the value
/// may be a secret and this ends up in a file.
fn header_checksum(headers: &HeaderMap, name: &str) -> Option<u32> {
    let mut lines = headers.get_all(name).iter().peekable();
    lines.peek()?;
    let mut hasher = crc32fast::Hasher::new();
    for line in lines {
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
    }
    Some(hasher.finalize())
}

/// A server on this computer is usually the user's own, its files at hand.
fn is_this_computer(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(name)) => {
            let name = name.trim_end_matches('.');
            name == "localhost" || name.ends_with(".localhost")
        }
        Some(Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Some(Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unspecified(),
        None => true,
    }
}

/// Responses that go on for as long as the page listens.
fn is_endless(content_type: &str) -> bool {
    matches!(
        without_parameters(content_type).as_str(),
        "text/event-stream" | "multipart/x-mixed-replace"
    )
}

fn is_download(response: &HeaderMap) -> bool {
    // The file name in there is often not ASCII.
    response
        .get(header::CONTENT_DISPOSITION)
        .map(|value| String::from_utf8_lossy(value.as_bytes()))
        .is_some_and(|disposition| without_parameters(&disposition) == "attachment")
}

/// What a window can show, apart from pictures, sound and video.
fn is_document(content_type: &str) -> bool {
    let essence = without_parameters(content_type);
    essence.starts_with("text/")
        || essence.ends_with("+xml")
        || essence.ends_with("+json")
        || matches!(
            essence.as_str(),
            "application/json" | "application/pdf" | "application/xml"
        )
}

/// What pages are made of, as opposed to documents and data.
fn is_building_block(content_type: &str) -> bool {
    let essence = without_parameters(content_type);
    [
        "application/font",
        "application/x-font",
        "audio/",
        "font/",
        "image/",
        "video/",
    ]
    .iter()
    .any(|family| essence.starts_with(family))
        || matches!(
            essence.as_str(),
            "application/javascript"
                | "application/vnd.ms-fontobject"
                | "application/wasm"
                | "application/x-javascript"
                | "text/css"
                | "text/javascript"
        )
}

#[derive(Debug, PartialEq, Eq)]
struct Unsatisfiable;

/// The part of a file that the request asks for, as players of sound and video
/// do. `None` is all of it, which is always a valid answer and good enough for
/// the rare forms: several parts at once, or a part that only counts if the
/// file is still the same (`If-Range`).
fn requested_range(
    headers: &HeaderMap,
    length: usize,
) -> Result<Option<Range<usize>>, Unsatisfiable> {
    let Some((first, last)) = headers
        .get(header::RANGE)
        .filter(|_| !headers.contains_key(header::IF_RANGE))
        .and_then(|value| value.to_str().ok()?.trim().strip_prefix("bytes="))
        .and_then(|range| range.split_once('-'))
    else {
        return Ok(None);
    };
    let range = match (first.trim(), last.trim()) {
        ("", count) => count.parse().map(|n| length.saturating_sub(n)..length),
        (first, "") => first.parse().map(|first| first..length),
        (first, last) => first.parse().and_then(|first| {
            let last: usize = last.parse()?;
            Ok(first..last.saturating_add(1).min(length))
        }),
    };
    match range {
        Ok(range) if range.is_empty() => Err(Unsatisfiable),
        Ok(range) => Ok(Some(range)),
        Err(_) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    type Lines = &'static [(&'static str, &'static str)];

    fn map(lines: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in lines {
            headers.append(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        headers
    }

    fn get(url: &str, headers: &[(&str, &str)]) -> Request {
        Request::new(&Method::GET, url, &map(headers)).unwrap()
    }

    /// A cache with what the site answered to `request`.
    fn cache_with(request: &Request, body: &[u8], response: &[(&str, &str)]) -> (TempDir, Cache) {
        let folder = TempDir::new().unwrap();
        let cache = Cache::at(folder.path());
        let metadata = request.keep(StatusCode::OK, &map(response)).unwrap();
        request.save(&cache, body, metadata);
        (folder, cache)
    }

    /// What the user does to the file for [`URL`].
    fn edit(folder: &TempDir) {
        std::fs::write(folder.path().join("x.com/app.js"), b"edited").unwrap();
    }

    const URL: &str = "https://x.com/app.js";
    const SCRIPT: (&str, &str) = ("content-type", "text/javascript");

    #[test]
    fn some_requests_are_left_alone() {
        let ours = |method: Method, url: &str, headers: Lines| {
            Request::new(&method, url, &map(headers)).is_some()
        };
        assert!(ours(Method::GET, URL, &[]));
        assert!(ours(
            Method::GET,
            URL,
            &[
                ("connection", "keep-alive"),
                ("upgrade-insecure-requests", "1")
            ]
        ));
        assert!(ours(Method::GET, "https://localhost.example.com/", &[]));
        assert!(ours(Method::GET, "http://192.168.0.1/", &[]));

        assert!(!ours(Method::POST, URL, &[]));
        assert!(!ours(Method::HEAD, URL, &[]));
        assert!(!ours(Method::GET, URL, &[("upgrade", "WebSocket")]));
        assert!(!ours(Method::GET, URL, &[("sec-websocket-key", "dGhl")]));
        for url in [
            "http://localhost:3000/",
            "http://LOCALHOST./",
            "http://app.localhost/",
            "http://127.0.0.1:3000/",
            "http://127.1.2.3/",
            "http://0.0.0.0/",
            "http://[::1]:3000/",
            "data:text/plain,x",
            "file:///etc/hosts",
        ] {
            assert!(!ours(Method::GET, url, &[]), "{url}");
        }
    }

    #[test]
    fn untouched_copies_step_back_for_live_data() {
        let (folder, cache) = cache_with(&get(URL, &[]), b"site", &[SCRIPT]);
        let cases: &[(Lines, bool)] = &[
            (&[], true),
            // An ordinary reload, and a page that revalidates.
            (&[("cache-control", "max-age=0")], true),
            (&[("if-none-match", "\"1\"")], true),
            (&[("cache-control", "max-age=0, No-Cache")], false),
            (&[("cache-control", "no-store")], false),
            (&[("pragma", "no-cache")], false),
            (&[("authorization", "Bearer 1")], false),
            (&[("accept", "*/*, Text/Event-Stream;q=1")], false),
        ];
        for (headers, answers) in cases {
            let found = get(URL, headers).find(&cache);
            assert_eq!(found.is_some(), *answers, "{headers:?}");
        }

        edit(&folder);
        for (headers, _) in cases {
            let found = get(URL, headers).find(&cache);
            assert_eq!(found.unwrap().body, b"edited", "{headers:?}");
        }
    }

    #[test]
    fn untouched_copies_respect_vary() {
        let saved_for = get(URL, &[("accept", "text/html"), ("x-key", "secret")]);
        let cases: &[(&str, Lines, bool)] = &[
            ("Accept", &[("accept", "text/html")], true),
            ("Accept", &[("accept", "application/json")], false),
            ("RSC, Accept-Encoding", &[], true),
            ("RSC, Accept-Encoding", &[("rsc", "1")], false),
            ("X-Key", &[("x-key", "secret")], true),
            ("X-Key", &[("x-key", "other")], false),
            ("X-Key", &[], false),
            ("Cookie", &[], true),
            ("Cookie", &[("cookie", "sid=1")], false),
            ("User-Agent", &[("user-agent", "newer")], true),
            ("Sec-CH-UA", &[("sec-ch-ua", "newer")], true),
            ("*", &[], false),
        ];
        for (vary, headers, answers) in cases {
            let (folder, cache) = cache_with(&saved_for, b"site", &[SCRIPT, ("vary", vary)]);
            let found = get(URL, headers).find(&cache);
            assert_eq!(found.is_some(), *answers, "{vary} {headers:?}");
            let sidecar = folder.path().join("x.com/app.js.meta.json");
            let sidecar = std::fs::read_to_string(sidecar).unwrap();
            assert!(!sidecar.contains("secret"), "{sidecar}");
        }
    }

    /// What a signed-in page got is saved so that it can be edited, but nobody
    /// gets it as it is.
    #[test]
    fn signed_in_answers_only_come_back_edited() {
        let signed_in = get(URL, &[("authorization", "Bearer 1")]);
        let (folder, cache) = cache_with(&signed_in, b"yours", &[SCRIPT]);
        assert!(signed_in.find(&cache).is_none());
        assert!(get(URL, &[]).find(&cache).is_none());
        edit(&folder);
        assert!(signed_in.find(&cache).is_some());
    }

    #[test]
    fn pages_that_came_with_a_cookie_only_come_back_edited() {
        for (content_type, answers) in [
            ("text/html; charset=utf-8", false),
            ("application/json", false),
            ("text/javascript", true),
            ("image/png", true),
        ] {
            let request = get(URL, &[]);
            let response = [("content-type", content_type), ("set-cookie", "sid=1")];
            let (folder, cache) = cache_with(&request, b"site", &response);
            assert_eq!(request.find(&cache).is_some(), answers, "{content_type}");
            edit(&folder);
            assert!(request.find(&cache).is_some(), "{content_type}");
        }
    }

    /// Signing in, signing out, another account.
    #[test]
    fn a_page_is_asked_for_again_when_the_cookies_have_changed() {
        const PAGE: (&str, &str) = ("content-type", "text/html");
        const STRANGER: Lines = &[("accept", "text/html")];
        const BOB: Lines = &[("accept", "text/html"), ("cookie", "sid=bob")];
        let (folder, cache) = cache_with(&get(URL, STRANGER), b"please sign in", &[PAGE]);
        assert!(get(URL, STRANGER).find(&cache).is_some());
        assert!(get(URL, BOB).find(&cache).is_none());

        let metadata = get(URL, BOB).keep(StatusCode::OK, &map(&[PAGE])).unwrap();
        get(URL, BOB).save(&cache, b"hello bob", metadata);
        assert_eq!(get(URL, BOB).find(&cache).unwrap().body, b"hello bob");
        assert!(get(URL, STRANGER).find(&cache).is_none());
        edit(&folder);
        assert!(get(URL, STRANGER).find(&cache).is_some());

        for (content_type, answers) in [("application/json", false), (SCRIPT.1, true)] {
            let (_folder, cache) =
                cache_with(&get(URL, &[]), b"1", &[("content-type", content_type)]);
            let found = get(URL, &[("cookie", "sid=bob")]).find(&cache);
            assert_eq!(found.is_some(), answers, "{content_type}");
        }
    }

    #[test]
    fn other_sites_get_what_the_site_allows() {
        const PAGE: &str = "https://page.example";
        const FROM_PAGE: Lines = &[("origin", PAGE)];
        const JSON: (&str, &str) = ("content-type", "application/json");
        const ALLOW_ALL: (&str, &str) = ("access-control-allow-origin", "*");
        const ALLOW_PAGE: (&str, &str) = ("access-control-allow-origin", PAGE);
        const ALLOW_OTHER: (&str, &str) = ("access-control-allow-origin", "https://other.example");
        let cases: &[(Lines, Lines, bool, Option<&str>)] = &[
            (&[SCRIPT, ALLOW_ALL], FROM_PAGE, true, Some("*")),
            (&[SCRIPT, ALLOW_PAGE], FROM_PAGE, true, Some(PAGE)),
            (&[SCRIPT], &[], true, None),
            (&[JSON], &[("origin", "https://x.com")], true, None),
            // Building blocks are opened to the page, but not data.
            (&[SCRIPT], FROM_PAGE, false, Some(PAGE)),
            (&[SCRIPT, ALLOW_OTHER], FROM_PAGE, false, Some(PAGE)),
            (&[JSON], FROM_PAGE, false, None),
            (&[JSON, ALLOW_OTHER], FROM_PAGE, false, Some(ALLOW_OTHER.1)),
        ];
        let allowed = |answer: &Response<Vec<u8>>| {
            let values = answer
                .headers()
                .get_all(header::ACCESS_CONTROL_ALLOW_ORIGIN);
            Vec::from_iter(
                values
                    .iter()
                    .map(|value| value.to_str().unwrap().to_owned()),
            )
        };
        for (response, headers, untouched, expected) in cases {
            let (folder, cache) = cache_with(&get(URL, &[]), b"site", response);
            let request = get(URL, headers);
            assert_eq!(request.find(&cache).is_some(), *untouched, "{response:?}");
            edit(&folder);
            let answer = request.answer(request.find(&cache).unwrap());
            assert_eq!(allowed(&answer), Vec::from_iter(*expected), "{response:?}");
        }

        // Files that the user added. A sidecar can open them.
        let folder = TempDir::new().unwrap();
        let site = folder.path().join("api.example");
        std::fs::create_dir(&site).unwrap();
        for name in ["me.json", "open.json", "app.js"] {
            std::fs::write(site.join(name), b"{}").unwrap();
        }
        let sidecar = r#"{"forwarded_headers": [["Access-Control-Allow-Origin", "*"]]}"#;
        std::fs::write(site.join("open.json.meta.json"), sidecar).unwrap();
        for (name, expected) in [
            ("me.json", None),
            ("open.json", Some("*")),
            ("app.js", Some(PAGE)),
        ] {
            let request = get(&format!("https://api.example/{name}"), FROM_PAGE);
            let answer = request.answer(request.find(&Cache::at(folder.path())).unwrap());
            assert_eq!(allowed(&answer), Vec::from_iter(expected), "{name}");
        }
    }

    #[test]
    fn answers_make_the_web_view_ask_again() {
        let request = get(URL, &[]);
        let caching = "public, max-age=31536000, immutable";
        let (_folder, cache) = cache_with(
            &request,
            b"site",
            &[
                SCRIPT,
                ("cache-control", caching),
                ("etag", "\"1\""),
                ("last-modified", "Wed, 01 Jan 2025 00:00:00 GMT"),
                ("expires", "Fri, 01 Jan 2027 00:00:00 GMT"),
                ("date", "Fri, 25 Dec 2026 00:00:00 GMT"),
                ("age", "7"),
                ("content-encoding", "gzip"),
                ("content-length", "1234"),
                ("transfer-encoding", "chunked"),
                ("set-cookie", "sid=1"),
                ("content-security-policy", "default-src 'self'"),
                ("link", "</a.css>; rel=preload"),
                ("link", "</b.css>; rel=preload"),
            ],
        );
        let stored = request.find(&cache).unwrap();
        assert_eq!(stored.metadata.etag.as_deref(), Some("\"1\""));
        assert_eq!(stored.metadata.header("cache-control"), Some(caching));
        assert_eq!(stored.metadata.header("set-cookie"), None);

        let answer = request.answer(stored);
        assert_eq!(answer.status(), StatusCode::OK);
        assert_eq!(answer.body(), b"site");
        assert_eq!(
            *answer.headers(),
            map(&[
                SCRIPT,
                ("accept-ranges", "bytes"),
                ("cache-control", "no-cache"),
                ("content-length", "4"),
                ("content-security-policy", "default-src 'self'"),
                ("link", "</a.css>; rel=preload"),
                ("link", "</b.css>; rel=preload"),
            ])
        );
        // On Windows an answer comes back as if the site had sent it.
        assert!(request.keep(answer.status(), answer.headers()).is_err());
    }

    #[test]
    fn players_get_the_part_they_ask_for() {
        let audio = [("content-type", "audio/mpeg")];
        let (_folder, cache) = cache_with(&get(URL, &[]), b"0123456789", &audio);
        for (range, status, body, content_range) in [
            ("bytes=0-1", 206, "01", Some("bytes 0-1/10")),
            ("bytes=0-", 206, "0123456789", Some("bytes 0-9/10")),
            ("bytes=7-99", 206, "789", Some("bytes 7-9/10")),
            ("bytes=-3", 206, "789", Some("bytes 7-9/10")),
            ("bytes=-99", 206, "0123456789", Some("bytes 0-9/10")),
            ("bytes=10-", 416, "", Some("bytes */10")),
            ("bytes=-0", 416, "", Some("bytes */10")),
            ("bytes=0-1,4-5", 200, "0123456789", None),
            ("bytes=x-y", 200, "0123456789", None),
            ("lines=0-1", 200, "0123456789", None),
        ] {
            let request = get(URL, &[("range", range)]);
            let answer = request.answer(request.find(&cache).unwrap());
            assert_eq!(answer.status().as_u16(), status, "{range}");
            assert_eq!(answer.body(), body.as_bytes(), "{range}");
            let header = |name: &str| answer.headers().get(name).map(|v| v.to_str().unwrap());
            assert_eq!(header("content-range"), content_range, "{range}");
            assert_eq!(header("content-length"), Some(&*body.len().to_string()));
        }
        let request = get(URL, &[("range", "bytes=0-1"), ("if-range", "\"1\"")]);
        let answer = request.answer(request.find(&cache).unwrap());
        assert_eq!(answer.status(), StatusCode::OK);
    }

    #[test]
    fn the_response_decides_what_is_saved() {
        let request = get(URL, &[]);
        let saved: &[Lines] = &[
            &[],
            &[("cache-control", "public, max-age=300")],
            &[("cache-control", "max-age=300, must-revalidate")],
            &[("content-disposition", "inline; filename=attachment")],
            &[("content-length", "536870912")],
            &[("set-cookie", "sid=1")],
            &[("vary", "Cookie")],
        ];
        for headers in saved {
            let kept = request.keep(StatusCode::OK, &map(headers));
            assert!(kept.is_ok(), "{headers:?}");
        }
        let not_saved: &[(Lines, &str)] = &[
            (&[("cache-control", "No-Store")], "no-store"),
            (&[("cache-control", "no-cache")], "no-cache"),
            (&[("cache-control", "private, max-age=300")], "private"),
            (&[("cache-control", "private; max-age=300")], "private"),
            (&[("cache-control", "public, max-age=0")], "max-age=0"),
            (&[("cache-control", "max-age=\"0\"")], "max-age=0"),
            (&[("cache-control", "s-maxage=0")], "s-maxage=0"),
            (
                &[("cache-control", "public"), ("cache-control", "no-store")],
                "no-store",
            ),
            (&[("content-type", "Text/Event-Stream; q=1")], "stream"),
            (&[("content-disposition", "Attachment; x=y")], "download"),
            (&[("content-length", "536870913")], "size"),
        ];
        for (headers, reason) in not_saved {
            let kept = request.keep(StatusCode::OK, &map(headers));
            assert_eq!(kept, Err(*reason), "{headers:?}");
        }
        for status in [201, 202, 206, 301, 304, 404, 503] {
            let status = StatusCode::from_u16(status).unwrap();
            assert_eq!(request.keep(status, &map(&[])), Err("status"), "{status}");
        }
        let secretive = get(URL, &[("cache-control", "no-store")]);
        assert!(secretive.keep(StatusCode::OK, &map(&[])).is_err());

        let mut foreign = map(&[]);
        let name = HeaderValue::from_bytes("attachment; filename=\"\u{e9}.zip\"".as_bytes());
        foreign.insert(header::CONTENT_DISPOSITION, name.unwrap());
        assert_eq!(request.keep(StatusCode::OK, &foreign), Err("download"));
    }

    /// A request with `static_files_only = true`, the default.
    fn get_static(url: &str) -> Request {
        Request {
            static_files_only: true,
            ..get(url, &[])
        }
    }

    #[test]
    fn only_static_files_are_kept() {
        const LONG: (&str, &str) = ("cache-control", "public, max-age=600");
        let cases: &[(&str, Lines, bool)] = &[
            ("app.js", &[SCRIPT], true),
            ("app.js?v=2", &[SCRIPT], true),
            ("site.css", &[("content-type", "text/css"), LONG], true),
            ("logo.svg", &[("content-type", "image/svg+xml")], true),
            ("a.woff2", &[("content-type", "font/woff2")], true),
            // Servers that do not know the type.
            ("a.woff2", &[], true),
            (
                "a.wasm",
                &[("content-type", "application/octet-stream")],
                true,
            ),
            ("a.png", &[("content-type", "binary/octet-stream")], true),
            (
                "a.dat",
                &[("content-type", "application/octet-stream")],
                false,
            ),
            ("a", &[LONG], false),
            // Pages and data, whatever the site says about keeping them.
            (
                "",
                &[("content-type", "text/html; charset=utf-8"), LONG],
                false,
            ),
            ("a.html", &[("content-type", "text/html"), LONG], false),
            (
                "a.json",
                &[("content-type", "application/json"), LONG],
                false,
            ),
            ("a.txt", &[("content-type", "text/plain"), LONG], false),
            (
                "feed",
                &[("content-type", "application/rss+xml"), LONG],
                false,
            ),
            ("live", &[("content-type", "audio/x-mpegurl"), LONG], false),
            // An error page in place of a script.
            ("app.js", &[("content-type", "text/html"), LONG], false),
            // Possibly made up for this one request, unless the site says more.
            ("captcha", &[("content-type", "image/png")], false),
            ("api.php?callback=f", &[SCRIPT], false),
            ("photo/1", &[("content-type", "image/png"), LONG], true),
            (
                "photo/1",
                &[
                    ("content-type", "image/png"),
                    ("expires", "Fri, 31 Dec 9999 23:59:59 GMT"),
                ],
                true,
            ),
        ];
        for (name, response, expected) in cases {
            let request = get_static(&format!("https://x.com/{name}"));
            let kept = request.keep(StatusCode::OK, &map(response));
            assert_eq!(kept.is_ok(), *expected, "{name} {response:?} {kept:?}");
        }
    }

    #[test]
    fn what_the_site_forbids_is_not_kept() {
        const PAST: (&str, &str) = ("expires", "Thu, 19 Nov 1981 08:52:00 GMT");
        let forbidden: &[Lines] = &[
            &[("pragma", "no-cache")],
            &[("expires", "0")],
            &[("expires", "-1")],
            &[PAST],
            &[("cache-control", "must-revalidate"), PAST],
            &[("vary", "Accept, *")],
        ];
        let allowed: &[Lines] = &[
            // The newer header counts.
            &[("cache-control", "max-age=600"), PAST],
            &[("cache-control", "public"), ("pragma", "no-cache")],
            &[("vary", "Accept-Encoding")],
        ];
        for (cases, expected) in [
            (forbidden, Err("the site forbids it")),
            (allowed, Ok(SCRIPT.1.to_string())),
        ] {
            for case in cases {
                let response = map(&[&[SCRIPT], *case].concat());
                let kept = |request: Request| {
                    let metadata = request.keep(StatusCode::OK, &response)?;
                    Ok(metadata.content_type.unwrap_or_default())
                };
                assert_eq!(kept(get_static(URL)), expected, "{case:?}");
                assert!(kept(get(URL, &[])).is_ok(), "{case:?}");
            }
        }
    }

    #[test]
    fn copies_are_current_as_long_as_in_a_browser() {
        const CHANGED: (&str, &str) = ("last-modified", "Tue, 15 Dec 2026 00:00:00 GMT");
        const HOUR: i64 = 3600;
        let cases: &[(Lines, i64)] = &[
            (&[("cache-control", "public, max-age=600")], 600),
            (
                &[("cache-control", "max-age=\"600\"; public"), CHANGED],
                600,
            ),
            (&[("cache-control", "max-age=99999999999")], 0),
            (&[("cache-control", "max-age")], 0),
            (
                &[
                    ("cache-control", "max-age=600"),
                    ("expires", "Fri, 25 Dec 2026 01:00:00 GMT"),
                ],
                600,
            ),
            (&[("expires", "Fri, 25 Dec 2026 01:00:00 GMT")], HOUR),
            (&[("expires", "Thu, 24 Dec 2026 01:00:00 GMT")], 0),
            (&[("expires", "0"), CHANGED], 0),
            // A tenth of the ten days since then.
            (&[CHANGED], 24 * HOUR),
            (&[("cache-control", "public"), CHANGED], 24 * HOUR),
            (&[("last-modified", "yesterday")], 0),
            (&[], 0),
        ];
        let saved = time::macros::datetime!(2026-12-25 00:00 UTC);
        for (response, seconds) in cases {
            let mut copy = get(URL, &[]).keep(StatusCode::OK, &map(response)).unwrap();
            copy.saved_at = saved.format(&Rfc3339).unwrap();
            let current = |seconds| is_current(&copy, saved + Duration::seconds(seconds));
            assert_eq!(current(seconds - 1), *seconds > 0, "{response:?}");
            assert!(!current(*seconds), "{response:?}");
            // Someone corrected the clock.
            assert!(!current(-1), "{response:?}");
        }
    }

    /// The copy of what `response` brought, `seconds` ago.
    fn copy_from(seconds: i64, response: Lines) -> (TempDir, Cache) {
        let (folder, cache) = cache_with(&get(URL, &[]), b"1", response);
        let amended = cache.amend(&get(URL, &[]).key, |copy| {
            let saved = OffsetDateTime::now_utc() - Duration::seconds(seconds);
            copy.saved_at = saved.format(&Rfc3339).unwrap();
            true
        });
        amended.unwrap();
        (folder, cache)
    }

    const TEN_MINUTES: (&str, &str) = ("cache-control", "max-age=600");

    #[test]
    fn an_outdated_copy_waits_for_the_site() {
        for (seconds, response, answers) in [
            (500, &[SCRIPT, TEN_MINUTES] as Lines, true),
            (700, &[SCRIPT, TEN_MINUTES], false),
            (0, &[SCRIPT], false),
        ] {
            let (folder, cache) = copy_from(seconds, response);
            let found = get_static(URL).find(&cache);
            assert_eq!(found.is_some(), answers, "{seconds} {response:?}");
            let found = get_static(URL).look_up(&cache);
            assert_eq!(found.is_some_and(|found| !found.is_outdated), answers);
            // As with `static_files_only = false`.
            assert!(get(URL, &[]).find(&cache).is_some());
            edit(&folder);
            assert_eq!(get_static(URL).find(&cache).unwrap().body, b"edited");
        }
    }

    #[test]
    fn a_newer_file_replaces_an_outdated_copy() {
        let save = |cache: &Cache, body: &[u8], response: Lines| {
            let metadata = get_static(URL).keep(StatusCode::OK, &map(response));
            get_static(URL).save(cache, body, metadata.unwrap());
            get_static(URL).find(cache).map(|file| file.body)
        };
        const RESPONSE: Lines = &[SCRIPT, TEN_MINUTES];
        let (_folder, cache) = copy_from(500, RESPONSE);
        assert_eq!(save(&cache, b"2", RESPONSE).unwrap(), b"1");
        let (folder, cache) = copy_from(700, RESPONSE);
        assert_eq!(save(&cache, b"2", RESPONSE).unwrap(), b"2");
        edit(&folder);
        assert_eq!(save(&cache, b"3", RESPONSE).unwrap(), b"edited");
        // The same one again is as good as new.
        let (_folder, cache) = copy_from(700, RESPONSE);
        assert_eq!(save(&cache, b"1", RESPONSE).unwrap(), b"1");
        let (_folder, cache) = copy_from(700, &[SCRIPT]);
        assert_eq!(save(&cache, b"1", &[SCRIPT]), None);
    }

    #[test]
    fn a_site_can_confirm_a_copy() {
        const EXPIRED: (&str, &str) = ("expires", "Thu, 24 Dec 2026 01:00:00 GMT");
        const LATER: (&str, &str) = ("expires", "Fri, 31 Dec 9999 23:59:59 GMT");
        let cases: &[(Lines, Lines, bool)] = &[
            (&[SCRIPT, TEN_MINUTES], &[], true),
            (&[SCRIPT, EXPIRED], &[], false),
            (&[SCRIPT, EXPIRED], &[LATER], true),
            (
                &[SCRIPT, TEN_MINUTES],
                &[("cache-control", "no-store")],
                false,
            ),
            (&[SCRIPT], &[("cache-control", "public"), LATER], true),
        ];
        for (response, not_modified, answers) in cases {
            let (folder, cache) = copy_from(700, response);
            assert!(get_static(URL).find(&cache).is_none(), "{response:?}");
            get_static(URL).confirm(&cache, &map(not_modified));
            let found = get_static(URL).find(&cache);
            assert_eq!(found.is_some(), *answers, "{response:?} {not_modified:?}");
            assert!(!get(URL, &[]).find(&cache).unwrap().edited);
            // The user can be quicker.
            edit(&folder);
            get_static(URL).confirm(&cache, &map(not_modified));
            assert!(get_static(URL).find(&cache).unwrap().edited);
        }
    }

    #[test]
    fn only_a_newer_file_has_to_be_sent() {
        const DAY: &str = "Tue, 15 Dec 2026 00:00:00 GMT";
        let asked_at = |url: &str, headers: Lines, response: Lines| {
            let copy = get(URL, &[]).keep(StatusCode::OK, &map(response)).unwrap();
            let mut headers = map(headers);
            let asks = get(url, &[]).ask_for_newer(&mut headers, &copy);
            (asks, headers)
        };
        let asked = |headers, response| asked_at(URL, headers, response);
        const VERSIONS: Lines = &[("etag", "W/\"1\""), ("last-modified", DAY)];
        let (asks, headers) = asked(&[("accept", "*/*")], VERSIONS);
        let expected = [
            ("accept", "*/*"),
            ("if-none-match", "W/\"1\""),
            ("if-modified-since", DAY),
        ];
        assert_eq!((asks, headers), (true, map(&expected)));
        assert_eq!(asked(&[], &[]), (false, map(&[])));
        // The web view has a version of its own.
        let own: Lines = &[("if-none-match", "\"2\"")];
        assert_eq!(asked(own, VERSIONS), (false, map(own)));
        // Versions of files from https are nobody's business.
        assert_eq!(asked_at(PLAIN_URL, &[], VERSIONS), (false, map(&[])));
    }

    /// The same file without TLS, where anyone on the network can answer.
    const PLAIN_URL: &str = "http://x.com/app.js";

    #[test]
    fn http_does_not_change_what_came_from_https() {
        const FOR_EVER: Lines = &[SCRIPT, ("cache-control", "max-age=4294967295")];
        let (_folder, cache) = copy_from(700, &[SCRIPT, TEN_MINUTES]);
        let before = get(URL, &[]).find(&cache).unwrap().metadata;
        get_static(PLAIN_URL).confirm(&cache, &map(FOR_EVER));
        for request in [
            get_static(PLAIN_URL),
            // As after a reload without the cache.
            get(PLAIN_URL, &[("cache-control", "no-cache")]),
        ] {
            for body in [b"1", b"2"] {
                let metadata = request.keep(StatusCode::OK, &map(FOR_EVER)).unwrap();
                request.save(&cache, body, metadata);
            }
        }
        let after = get(URL, &[]).find(&cache).unwrap();
        assert_eq!((after.body, after.metadata), (b"1".to_vec(), before));
        assert!(get_static(URL).find(&cache).is_none());
    }

    /// Those from an older version, or from before `static_files_only`.
    #[test]
    fn other_copies_only_come_back_edited() {
        for (response, answers) in [
            (&[SCRIPT, TEN_MINUTES] as Lines, true),
            (&[SCRIPT, ("expires", "0")], false),
            (&[("content-type", "text/html")], false),
            (&[("content-type", "application/json")], false),
        ] {
            let (folder, cache) = cache_with(&get(URL, &[]), b"site", response);
            assert!(get(URL, &[]).find(&cache).is_some(), "{response:?}");
            let found = get_static(URL).find(&cache);
            assert_eq!(found.is_some(), answers, "{response:?}");
            edit(&folder);
            let found = get_static(URL).find(&cache);
            assert_eq!(found.unwrap().body, b"edited", "{response:?}");
        }
    }

    #[test]
    fn linked_files_are_not_saved() {
        let in_a_window: Lines = &[("accept", "text/html,application/xhtml+xml,*/*;q=0.8")];
        let document: Lines = &[("sec-fetch-dest", "document"), ("accept", "*/*")];
        let in_a_page: Lines = &[("sec-fetch-dest", "script"), ("accept", "*/*")];
        let kept = |request: Lines, content_type: &str| {
            let response = map(&[("content-type", content_type)]);
            get(URL, request).keep(StatusCode::OK, &response)
        };
        for file in ["application/zip", "Application/Octet-Stream; x=y"] {
            assert_eq!(kept(in_a_window, file), Err("download"), "{file}");
            assert_eq!(kept(document, file), Err("download"), "{file}");
            assert!(kept(in_a_page, file).is_ok(), "{file}");
        }
        for shown in [
            "text/html; charset=utf-8",
            "application/xhtml+xml",
            "application/json",
            "application/ld+json",
            "application/pdf",
            "image/png",
            "video/mp4",
            "text/javascript",
        ] {
            assert!(kept(in_a_window, shown).is_ok(), "{shown}");
        }
        let untyped = get(URL, in_a_window).keep(StatusCode::OK, &map(&[]));
        assert!(untyped.is_ok());
    }

    #[test]
    fn a_reload_without_the_cache_renews_untouched_copies() {
        let (folder, cache) = cache_with(&get(URL, &[]), b"1", &[SCRIPT]);
        let save = |headers: Lines, body: &[u8]| {
            let request = get(URL, headers);
            let metadata = request.keep(StatusCode::OK, &map(&[SCRIPT])).unwrap();
            request.save(&cache, body, metadata);
            get(URL, &[]).find(&cache).unwrap().body
        };
        assert_eq!(save(&[("cache-control", "max-age=0")], b"2"), b"1");
        assert_eq!(save(&[("pragma", "no-cache")], b"3"), b"3");
        assert_eq!(save(&[("cache-control", "no-cache")], b"4"), b"4");
        edit(&folder);
        assert_eq!(save(&[("cache-control", "no-cache")], b"5"), b"edited");
    }

    #[test]
    fn empty_bodies_are_not_saved() {
        let request = get(URL, &[]);
        let (folder, cache) = cache_with(&request, b"", &[SCRIPT]);
        assert!(request.find(&cache).is_none());
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);
    }
}
