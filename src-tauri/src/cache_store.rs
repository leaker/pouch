//! Files on disk that stand in for responses from the network.
//!
//! Layout:
//! - `<cache root>/<host>/<path>`: the body, meant to be edited by the user
//! - `<cache root>/<host>/<path>.meta.json`: content type and headers
//!
//! Two rules hold everywhere in this module:
//! - Pages choose their own URLs, so a URL must never name a file outside the
//!   folder of its own host. [`CacheKey`] enforces this.
//! - A body that exists belongs to the user. [`write`] never replaces one, and
//!   [`read`] serves it even when its sidecar is gone.

use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

/// Appended to the name of a body to get the name of its sidecar.
const SIDECAR_SUFFIX: &str = ".meta.json";

/// Why a URL has no place in the cache.
#[derive(Debug, Error)]
pub enum CacheKeyError {
    #[error("invalid URL: {0}")]
    Parse(#[from] url::ParseError),
    #[error("URL is missing a host component")]
    MissingHost,
    #[error("URL does not map to plain file names")]
    UnsafeName,
}

/// Where the response for one URL lives inside the cache folder.
///
/// - **No query**: `<host>/<path>`, percent-decoded so the files stay readable.
///   A trailing `/` becomes `index.html`.
/// - **With query**: `<host>/<path>.__qs_<hash>__<ext>`. The hash keeps URLs
///   apart that differ only in their query, otherwise a stale signed token
///   would be replayed. The extension is repeated so editors still recognise
///   the file type. Query order is not normalised, as in every HTTP cache.
/// - **Non-default port**: the folder is `<host>_<port>`.
///
/// Every URL segment becomes exactly one plain file name (see [`file_name`]),
/// so joining a key to the cache root cannot leave the root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheKey {
    /// Folder of the host, followed by one name per path segment.
    names: Vec<String>,
    /// The URL this key was made from, to recognise files that belong to a
    /// different one.
    url: Url,
}

impl CacheKey {
    pub fn from_url(url: &str) -> Result<Self, CacheKeyError> {
        let url = Url::parse(url)?;
        let host = url
            .host_str()
            .filter(|host| !host.is_empty())
            .ok_or(CacheKeyError::MissingHost)?;

        let mut names = vec![match url.port() {
            Some(port) => file_name(&format!("{host}_{port}")),
            None => file_name(host),
        }];
        names.extend(
            url.path()
                .split('/')
                .filter(|segment| !segment.is_empty())
                .map(file_name),
        );
        if names.len() == 1 || url.path().ends_with('/') {
            names.push("index.html".to_string());
        }

        // A body named like a sidecar would be read as the headers of the file
        // next to it, so such URLs always carry the marker.
        let query = url.query().unwrap_or_default();
        if let Some(last) = names.last_mut() {
            if !query.is_empty() || last.to_ascii_lowercase().ends_with(SIDECAR_SUFFIX) {
                *last = with_query_marker(last, query);
            }
        }

        // `file_name` already guarantees this. Checked again because a mistake
        // there would let any web page read and write the user's files.
        if !names.iter().all(|name| is_plain_name(name)) {
            return Err(CacheKeyError::UnsafeName);
        }
        Ok(Self { names, url })
    }

    fn body_path(&self, root: &Path) -> PathBuf {
        let mut path = root.to_path_buf();
        path.extend(&self.names);
        path
    }

    /// Where versions up to 2.1.4 kept this body: they left the port out of
    /// the folder name. `None` when the port never mattered.
    fn body_path_without_port(&self, root: &Path) -> Option<PathBuf> {
        self.url.port()?;
        let mut path = root.join(file_name(self.url.host_str()?));
        path.extend(&self.names[1..]);
        Some(path)
    }

    /// Whether a file saved for `original_url` may answer this URL. Different
    /// URLs can end up at the same file: names are decoded, macOS and Windows
    /// ignore letter case, and the query hash is short.
    fn accepts(&self, original_url: &str) -> bool {
        let Ok(stored) = Url::parse(original_url) else {
            // Only a hand-written sidecar has no usable URL.
            return true;
        };
        // Anyone on the network can forge an http response, so it must never
        // stand in for https.
        if self.url.scheme() == "https" && stored.scheme() != "https" {
            return false;
        }
        let query = |url: &Url| url.query().unwrap_or_default().to_string();
        self.url.host_str() == stored.host_str()
            && self.url.port() == stored.port()
            && self.url.path() == stored.path()
            && query(&self.url) == query(&stored)
    }
}

impl fmt::Display for CacheKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.names.join("/"))
    }
}

/// Turn one percent-encoded URL segment into one file name.
fn file_name(segment: &str) -> String {
    file_name_for(segment, cfg!(windows))
}

/// Decode `segment`, then percent-encode again whatever the file system would
/// not take as part of a plain name: separators, `.` and `..`, control
/// characters, and on Windows its reserved characters and device names.
fn file_name_for(segment: &str, windows: bool) -> String {
    let decoded = percent_decode_str(segment).decode_utf8_lossy();
    let reserved: &[char] = if windows {
        &['/', '\\', ':', '*', '?', '"', '<', '>', '|']
    } else {
        &['/']
    };

    let mut name = String::with_capacity(decoded.len());
    for c in decoded.chars() {
        if c.is_control() || reserved.contains(&c) {
            push_encoded(&mut name, c);
        } else {
            name.push(c);
        }
    }

    if name == "." || name == ".." {
        return name.replace('.', "%2E");
    }
    if windows {
        // Windows drops trailing dots and spaces, which would merge files.
        if let Some(last) = name.pop() {
            if last == '.' || last == ' ' {
                push_encoded(&mut name, last);
            } else {
                name.push(last);
            }
        }
        if is_windows_device(&name) {
            let first = name.remove(0);
            let mut encoded = String::new();
            push_encoded(&mut encoded, first);
            name.insert_str(0, &encoded);
        }
    }
    name
}

fn push_encoded(out: &mut String, c: char) {
    for byte in c.encode_utf8(&mut [0; 4]).bytes() {
        out.push_str(&format!("%{byte:02X}"));
    }
}

/// `CON`, `aux.js`, `LPT1.txt` and the like open a device instead of a file.
fn is_windows_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let stem = stem.to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    stem.strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|rest| {
            let mut chars = rest.chars();
            matches!(
                (chars.next(), chars.next()),
                (Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'), None)
            )
        })
}

/// Whether `name` is one ordinary path component on this system.
fn is_plain_name(name: &str) -> bool {
    let mut components = Path::new(name).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(only)), None) if only == name
    )
}

/// Append `.__qs_<hash>__` to a file name and repeat its extension:
/// `foo.js` → `foo.js.__qs_<hash>__.js`. Names without an extension, including
/// `.htaccess`, get the marker only.
fn with_query_marker(name: &str, query: &str) -> String {
    let hash = short_query_hash(query);
    let ext = match name.rfind('.') {
        Some(idx) if idx > 0 => &name[idx..],
        _ => "",
    };
    format!("{name}.__qs_{hash}__{ext}")
}

/// 32-bit hex digest of the raw query string. Not a security boundary: a
/// collision is caught by [`CacheKey::accepts`].
///
/// std does not promise that `DefaultHasher` stays the same between Rust
/// releases, but files on disk depend on it. A test pins its output.
fn short_query_hash(query: &str) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};

    let mut h = DefaultHasher::new();
    query.hash(&mut h);
    let full = h.finish();
    // Take the low 32 bits as 8 hex chars; `format!("{:08x}", x as u32)` is
    // explicit about the truncation and guarantees a fixed-width suffix.
    format!("{:08x}", full as u32)
}

/// Decision returned by [`should_cache`] for a given response Cache-Control
/// header. Used by upstream callers (in `policy.rs`) to skip the disk write
/// for opt-out responses while still serving the freshly-fetched bytes to
/// the webview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachePolicy {
    /// Persist the body + sidecar to disk. The default for a normal 200
    /// response with no Cache-Control restrictions.
    Store,
    /// Skip the disk write and serve the response straight to the webview.
    /// Logged once per response so the user can see why a particular URL
    /// never appears in `overrides/`.
    Skip { reason: &'static str },
}

/// Inspect a response's Cache-Control header and decide whether to persist
/// the body. We honour the conservative subset of [RFC 7234] that pouch can
/// implement without a freshness clock:
///
/// - `no-store` — never write to disk, never read from disk
/// - `no-cache` — read requires revalidation; we don't support conditional
///   GET (see `http_fetcher::STRIPPED_REQUEST_HEADERS`), so the safe choice
///   is to skip the write entirely
/// - `private` — pouch is single-user but we treat it as opt-out anyway
/// - `max-age=0`, `s-maxage=0` — already-stale on arrival, never persist
///
/// Not yet implemented (cost > benefit for pouch's offline-cache use case):
/// - `Pragma: no-cache` (HTTP/1.0 compat) — modern servers ship Cache-Control
/// - `Expires: 0` / past Expires — needs date parsing + a clock
/// - `max-age` countdown / staleness tracking — pouch is "cache forever
///   until the user wipes overrides/", not a freshness-aware cache
///
/// [RFC 7234]: https://datatracker.ietf.org/doc/html/rfc7234#section-5.2
pub fn should_cache(cache_control: Option<&str>) -> CachePolicy {
    let Some(raw) = cache_control else {
        return CachePolicy::Store;
    };

    // Tokenise on commas (top-level Cache-Control directives are
    // comma-separated; the trailing `=value` is optional).
    for token in raw.split(',') {
        let directive = token.trim();
        if directive.is_empty() {
            continue;
        }
        let lower_directive = directive.to_ascii_lowercase();
        let (name, value) = match lower_directive.split_once('=') {
            Some((n, v)) => (n.trim(), Some(v.trim().trim_matches('"'))),
            None => (lower_directive.as_str(), None),
        };

        match name {
            "no-store" => return CachePolicy::Skip { reason: "no-store" },
            "no-cache" => return CachePolicy::Skip { reason: "no-cache" },
            "private" => return CachePolicy::Skip { reason: "private" },
            "max-age" | "s-maxage" => {
                if matches!(value, Some("0")) {
                    return CachePolicy::Skip {
                        reason: if name == "max-age" {
                            "max-age=0"
                        } else {
                            "s-maxage=0"
                        },
                    };
                }
            }
            _ => {}
        }
    }
    CachePolicy::Store
}

/// Sidecar metadata recorded alongside each cached file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Metadata {
    pub original_url: String,
    pub content_type: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// ISO 8601 timestamp of when the entry was written.
    pub saved_at: String,

    /// Headers from the upstream response that were forwarded to the webview
    /// at cache write time. Excludes `Set-Cookie` (replay would leak stale
    /// session cookies) and the hop-by-hop blacklist already filtered by
    /// `forward_response_headers`. These are replayed verbatim on cache HIT
    /// so CORS / Cache-Control / X-Frame-Options / CSP / Vary stay consistent
    /// between the first MISS response and subsequent HITs.
    ///
    /// `#[serde(default)]` keeps old sidecars (written before this field
    /// existed) deserialising cleanly — they fall back to an empty vec, which
    /// preserves the pre-fix HIT behaviour for already-cached entries until
    /// the user clears overrides/.
    #[serde(default)]
    pub forwarded_headers: Vec<(String, String)>,
}

/// The current time in the format of [`Metadata::saved_at`].
pub fn timestamp() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

static CACHE_ROOT: OnceLock<PathBuf> = OnceLock::new();

#[cfg(test)]
pub(crate) static CACHE_ROOT_OVERRIDE_LOCK: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

/// Returns the absolute path of the cache root.
///
/// `overrides/` in the user data folder (see [`crate::util::user_data_dir`]),
/// or in the repo root for dev builds.
///
/// Honours the `CACHE_ROOT_OVERRIDE` env var (used by tests). The directory
/// is created on first call, and its absolute path is logged once at INFO.
pub fn cache_root() -> &'static Path {
    // Tests need to redirect the cache root per-test; honour the override every
    // call rather than caching it (the OnceLock is for the production path).
    if let Ok(override_path) = std::env::var("CACHE_ROOT_OVERRIDE") {
        // Leak to obtain a 'static reference; tests run with a tempdir per test
        // and only set the override inside their own scope, so this is acceptable.
        let path: &'static Path = Box::leak(PathBuf::from(override_path).into_boxed_path());
        let _ = std::fs::create_dir_all(path);
        return path;
    }

    CACHE_ROOT
        .get_or_init(|| {
            // Falls back to `./overrides` (cwd-relative) in the extremely
            // unlikely case that none of the resolver tiers can give us a
            // path — keeps cache_root() infallible like the rest of pouch's
            // boot path.
            let candidate = crate::util::user_data_dir(crate::util::UserDataKind::Overrides)
                .unwrap_or_else(|| PathBuf::from("overrides"));
            if let Err(e) = std::fs::create_dir_all(&candidate) {
                tracing::warn!(
                    "[hook] failed to create cache root {}: {}",
                    crate::util::pretty_path(&candidate).display(),
                    e
                );
            }
            let resolved = candidate
                .canonicalize()
                .unwrap_or_else(|_| crate::util::pretty_path(&candidate));
            tracing::info!("[hook] cache root: {}", resolved.display());
            resolved
        })
        .as_path()
}

fn sidecar_path(body: &Path) -> PathBuf {
    let mut path = body.as_os_str().to_owned();
    path.push(SIDECAR_SUFFIX);
    PathBuf::from(path)
}

/// Read a cached entry. Returns `None` when there is no body, or when the body
/// was saved for a different URL.
pub async fn read(key: &CacheKey) -> Option<(Vec<u8>, Metadata)> {
    let key = key.clone();
    tokio::task::spawn_blocking(move || read_from(cache_root(), &key))
        .await
        .ok()
        .flatten()
}

fn read_from(root: &Path, key: &CacheKey) -> Option<(Vec<u8>, Metadata)> {
    let path = key.body_path(root);
    let Ok(body) = std::fs::read(&path) else {
        let path = key.body_path_without_port(root)?;
        let meta = read_sidecar(&path)?;
        if !key.accepts(&meta.original_url) {
            return None;
        }
        return Some((std::fs::read(&path).ok()?, meta));
    };

    if let Some(meta) = read_sidecar(&path) {
        if !key.accepts(&meta.original_url) {
            tracing::debug!(
                target: "hook",
                "cached file belongs to another URL key={} saved_for={}",
                key,
                meta.original_url
            );
            return None;
        }
        return Some((body, meta));
    }

    // No sidecar: the user put this file here, or lost the sidecar. Either way
    // it is what they want served.
    let name = key.names.last()?;
    if is_system_litter(name) {
        return None;
    }
    let meta = Metadata {
        original_url: key.url.to_string(),
        content_type: guess_content_type(name).map(str::to_string),
        ..Metadata::default()
    };
    Some((body, meta))
}

fn read_sidecar(body: &Path) -> Option<Metadata> {
    let path = sidecar_path(body);
    let json = std::fs::read(&path).ok()?;
    match serde_json::from_slice(&json) {
        Ok(meta) => Some(meta),
        Err(e) => {
            tracing::warn!(
                target: "hook",
                "ignoring unreadable sidecar {}: {e}",
                path.display()
            );
            None
        }
    }
}

/// Files Finder and Explorer leave in folders. They list what is around them,
/// which is none of a page's business.
fn is_system_litter(name: &str) -> bool {
    name.starts_with("._")
        || [".DS_Store", "Thumbs.db", "desktop.ini"]
            .iter()
            .any(|litter| name.eq_ignore_ascii_case(litter))
}

/// Content type for a body without a sidecar, judged by its extension. `None`
/// lets the webview find out by itself.
fn guess_content_type(name: &str) -> Option<&'static str> {
    let (_, extension) = name.rsplit_once('.')?;
    Some(match extension.to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" | "cjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "xml" => "application/xml",
        "txt" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "pdf" => "application/pdf",
        _ => return None,
    })
}

/// What [`write`] did with a response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    Stored,
    /// There already was a file. It may hold the user's changes, so it stays.
    KeptExisting,
}

/// Store a response, unless its file already exists.
pub async fn write(key: &CacheKey, body: &[u8], meta: &Metadata) -> std::io::Result<WriteOutcome> {
    let (key, body, meta) = (key.clone(), body.to_vec(), meta.clone());
    tokio::task::spawn_blocking(move || write_to(cache_root(), &key, &body, &meta))
        .await
        .map_err(std::io::Error::other)?
}

fn write_to(
    root: &Path,
    key: &CacheKey,
    body: &[u8],
    meta: &Metadata,
) -> std::io::Result<WriteOutcome> {
    /// Held while a pair of files gets its final names, so a body never ends up
    /// next to the sidecar of another response.
    static RENAMING: Mutex<()> = Mutex::new(());

    let body_target = key.body_path(root);
    if body_target.try_exists()? {
        return Ok(WriteOutcome::KeptExisting);
    }
    let parent = body_target
        .parent()
        .ok_or_else(|| std::io::Error::other("cache path has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let meta_file = temp_file_with(parent, &serde_json::to_vec_pretty(meta)?)?;
    let body_file = temp_file_with(parent, body)?;

    let _renaming = RENAMING.lock().unwrap_or_else(PoisonError::into_inner);
    if body_target.try_exists()? {
        return Ok(WriteOutcome::KeptExisting);
    }
    // Sidecar first: if Pouch dies in between, a sidecar alone counts as "not
    // cached", while a body alone would be served without its headers.
    meta_file.persist(sidecar_path(&body_target))?;
    body_file.persist(&body_target)?;
    Ok(WriteOutcome::Stored)
}

fn temp_file_with(folder: &Path, contents: &[u8]) -> std::io::Result<tempfile::NamedTempFile> {
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    std::io::Write::write_all(&mut file, contents)?;
    file.as_file().sync_all()?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn key(url: &str) -> CacheKey {
        CacheKey::from_url(url).unwrap_or_else(|e| panic!("{url}: {e}"))
    }

    fn name_of(url: &str) -> String {
        key(url).to_string()
    }

    fn meta_for(url: &str) -> Metadata {
        Metadata {
            original_url: url.to_string(),
            content_type: Some("text/plain".to_string()),
            etag: Some("\"abc\"".to_string()),
            last_modified: Some("Wed, 01 Jan 2025 00:00:00 GMT".to_string()),
            saved_at: "2026-05-06T12:00:00Z".to_string(),
            forwarded_headers: Vec::new(),
        }
    }

    /// Store `body` the way the proxy does: key and sidecar from the same URL.
    fn store(root: &TempDir, url: &str, body: &[u8]) -> WriteOutcome {
        write_to(root.path(), &key(url), body, &meta_for(url)).unwrap()
    }

    fn load(root: &TempDir, url: &str) -> Option<Vec<u8>> {
        read_from(root.path(), &key(url)).map(|(body, _)| body)
    }

    // --- names ------------------------------------------------------------

    #[test]
    fn urls_without_a_query_keep_their_path() {
        assert_eq!(name_of("https://x.com/a"), "x.com/a");
        assert_eq!(name_of("https://x.com/path/bar.css"), "x.com/path/bar.css");
        assert_eq!(name_of("http://x.com/a.png"), "x.com/a.png");
        assert_eq!(name_of("https://x.com:443/a.png"), "x.com/a.png");
        assert_eq!(name_of("https://x.com/a?"), "x.com/a");
        assert_eq!(name_of("https://x.com/a#frag"), "x.com/a");
        assert_eq!(name_of("https://x.com/p%20q.png"), "x.com/p q.png");
    }

    #[test]
    fn folder_urls_become_index_html() {
        assert_eq!(name_of("https://x.com"), "x.com/index.html");
        assert_eq!(name_of("https://x.com/"), "x.com/index.html");
        assert_eq!(name_of("https://x.com/path/"), "x.com/path/index.html");
        assert_eq!(name_of("https://x.com//"), "x.com/index.html");
    }

    /// Every query-string file in existing `overrides/` folders depends on
    /// these exact values. If this fails after a Rust update, std changed
    /// `DefaultHasher`: bring the old algorithm along instead of editing the
    /// expected names.
    #[test]
    fn query_markers_never_change() {
        assert_eq!(
            name_of("https://x.com/foo.js?v=1"),
            "x.com/foo.js.__qs_d2788de5__.js"
        );
        assert_eq!(
            name_of("https://x.com/foo.js?v=2"),
            "x.com/foo.js.__qs_236fb5e3__.js"
        );
        assert_eq!(
            name_of("https://x.com/.htaccess?v=1"),
            "x.com/.htaccess.__qs_d2788de5__"
        );
        assert_eq!(
            name_of("https://x.com/f.tar.gz?v=1"),
            "x.com/f.tar.gz.__qs_d2788de5__.gz"
        );
        assert_eq!(
            name_of("https://x.com/api?v=1"),
            "x.com/api.__qs_d2788de5__"
        );
        assert_eq!(
            name_of("https://x.com/?v=1#frag"),
            "x.com/index.html.__qs_d2788de5__.html"
        );
    }

    #[test]
    fn other_ports_get_their_own_folder() {
        assert_eq!(name_of("http://localhost:3000/a.js"), "localhost_3000/a.js");
        assert_eq!(name_of("http://localhost:4000/a.js"), "localhost_4000/a.js");
        assert_eq!(name_of("http://x.com:443/a.js"), "x.com_443/a.js");
    }

    #[test]
    fn urls_without_a_host_have_no_key() {
        assert!(matches!(
            CacheKey::from_url("not a url"),
            Err(CacheKeyError::Parse(_))
        ));
        assert!(matches!(
            CacheKey::from_url("file:///etc/hosts"),
            Err(CacheKeyError::MissingHost)
        ));
    }

    // --- staying inside the cache folder ----------------------------------

    /// What a hostile page can put into a URL to climb out of its folder.
    const CLIMBING_URLS: &[&str] = &[
        "https://evil.example/..%2F..%2Fsecret",
        "https://evil.example/..%2f..%2fsecret",
        "https://evil.example/..%5C..%5Csecret",
        "https://evil.example/a/..%2F..%2F..%2Fsecret",
        "https://evil.example/%2Fetc%2Fpasswd",
        "https://evil.example/C:%5CWindows%5Csystem.ini",
        "https://evil.example/C%3A",
        "https://evil.example/%5C%5Cserver%5Cshare",
        "https://evil.example/%2e%2e%2fsecret",
        "https://evil.example/..%00%2Fsecret",
        "https://evil.example/..%2F..%2Fsecret?v=1",
        "https://evil.example/a.js?..%2F..%2Fsecret",
        "https://../secret",
        "https://./secret",
    ];

    #[test]
    fn no_url_leaves_the_cache_folder() {
        for url in CLIMBING_URLS {
            let Ok(key) = CacheKey::from_url(url) else {
                continue;
            };
            assert!(key.names.len() >= 2, "{url}: {:?}", key.names);
            for name in &key.names {
                assert!(is_plain_name(name), "{url}: {name:?}");
            }
            let path = key.body_path(Path::new("/root"));
            assert!(
                path.strip_prefix("/root")
                    .unwrap()
                    .components()
                    .all(|c| matches!(c, Component::Normal(_))),
                "{url}: {path:?}"
            );
        }
    }

    #[test]
    fn hostile_urls_cannot_touch_files_outside_the_cache() {
        let home = TempDir::new().unwrap();
        let root = home.path().join("overrides");
        std::fs::create_dir_all(root.join("evil.example")).unwrap();
        std::fs::write(home.path().join("secret"), b"private").unwrap();
        std::fs::write(
            home.path().join("secret.meta.json"),
            serde_json::to_vec(&meta_for("https://evil.example/")).unwrap(),
        )
        .unwrap();

        for url in CLIMBING_URLS {
            let Ok(key) = CacheKey::from_url(url) else {
                continue;
            };
            let leaked = read_from(&root, &key).map(|(body, _)| body);
            assert_ne!(leaked.as_deref(), Some(&b"private"[..]), "{url}");
            let _ = write_to(&root, &key, b"attacker", &meta_for(url));
        }

        assert_eq!(
            std::fs::read(home.path().join("secret")).unwrap(),
            b"private"
        );
        let mut outside: Vec<_> = std::fs::read_dir(home.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        outside.sort();
        assert_eq!(outside, ["overrides", "secret", "secret.meta.json"]);
    }

    #[test]
    fn segments_become_single_names_on_both_systems() {
        for (segment, mac, windows) in [
            ("a%2Fb", "a%2Fb", "a%2Fb"),
            ("a%5Cb", "a\\b", "a%5Cb"),
            ("..", "%2E%2E", "%2E%2E"),
            (".", "%2E", "%2E"),
            ("a%00b%0Ac", "a%00b%0Ac", "a%00b%0Ac"),
            ("preview:1.png", "preview:1.png", "preview%3A1.png"),
            ("a%3Fb%2Ac", "a?b*c", "a%3Fb%2Ac"),
            ("name.", "name.", "name%2E"),
            ("name%20", "name ", "name%20"),
            ("aux.js", "aux.js", "%61ux.js"),
            ("COM1", "COM1", "%43OM1"),
            ("nul%20.txt", "nul .txt", "%6Eul .txt"),
            ("common.js", "common.js", "common.js"),
            ("com10.js", "com10.js", "com10.js"),
            (
                "%E4%B8%AD%E6%96%87.js",
                "\u{4e2d}\u{6587}.js",
                "\u{4e2d}\u{6587}.js",
            ),
        ] {
            assert_eq!(file_name_for(segment, false), mac, "macOS {segment}");
            assert_eq!(file_name_for(segment, true), windows, "Windows {segment}");
        }
    }

    // --- reading and writing ----------------------------------------------

    #[test]
    fn a_stored_response_comes_back_unchanged() {
        let root = TempDir::new().unwrap();
        let url = "https://api.example.com/data?id=7";
        let mut meta = meta_for(url);
        meta.forwarded_headers = vec![
            ("Access-Control-Allow-Origin".into(), "*".into()),
            ("Vary".into(), "Accept-Encoding".into()),
        ];

        let outcome = write_to(root.path(), &key(url), b"{}", &meta).unwrap();

        assert_eq!(outcome, WriteOutcome::Stored);
        assert_eq!(
            read_from(root.path(), &key(url)),
            Some((b"{}".to_vec(), meta))
        );
        assert_eq!(load(&root, "https://api.example.com/data?id=8"), None);
    }

    #[test]
    fn a_response_never_replaces_a_file() {
        let root = TempDir::new().unwrap();
        let url = "https://x.com/app.js";
        store(&root, url, b"from the site");
        let file = root.path().join("x.com/app.js");
        std::fs::write(&file, b"edited").unwrap();

        assert_eq!(store(&root, url, b"newer"), WriteOutcome::KeptExisting);
        assert_eq!(load(&root, url).unwrap(), b"edited");

        // Losing or breaking the sidecar must not cost the user their edit.
        for broken in [None, Some("{ not json")] {
            let sidecar = root.path().join("x.com/app.js.meta.json");
            match broken {
                None => std::fs::remove_file(&sidecar).unwrap(),
                Some(text) => std::fs::write(&sidecar, text).unwrap(),
            }
            assert_eq!(store(&root, url, b"newer"), WriteOutcome::KeptExisting);
            let (body, meta) = read_from(root.path(), &key(url)).unwrap();
            assert_eq!(body, b"edited");
            assert_eq!(
                meta.content_type.as_deref(),
                Some("text/javascript; charset=utf-8")
            );
        }
    }

    #[test]
    fn deleting_a_body_fetches_it_again() {
        let root = TempDir::new().unwrap();
        let url = "https://x.com/app.js";
        store(&root, url, b"old");
        std::fs::remove_file(root.path().join("x.com/app.js")).unwrap();

        assert_eq!(load(&root, url), None);
        assert_eq!(store(&root, url, b"new"), WriteOutcome::Stored);
        assert_eq!(load(&root, url).unwrap(), b"new");
    }

    #[test]
    fn files_dropped_in_by_hand_are_served() {
        let root = TempDir::new().unwrap();
        std::fs::create_dir_all(root.path().join("x.com")).unwrap();
        for name in ["mine.css", ".DS_Store", "._mine.css"] {
            std::fs::write(root.path().join("x.com").join(name), b"x").unwrap();
        }

        let (body, meta) = read_from(root.path(), &key("https://x.com/mine.css")).unwrap();
        assert_eq!(body, b"x");
        assert_eq!(
            meta.content_type.as_deref(),
            Some("text/css; charset=utf-8")
        );
        assert_eq!(load(&root, "https://x.com/.DS_Store"), None);
        assert_eq!(load(&root, "https://x.com/._mine.css"), None);
    }

    #[test]
    fn a_file_only_answers_the_url_it_was_saved_for() {
        // Pairs that share one file: `//`, `/` and `index.html`, encoded
        // slashes, and letter case on the default macOS and Windows disks.
        for (saved, asked) in [
            ("https://x.com//a.js", "https://x.com/a.js"),
            ("https://x.com/docs/", "https://x.com/docs/index.html"),
            ("https://x.com/a%2Fb", "https://x.com/a%252Fb"),
            ("https://x.com/A.js", "https://x.com/a.js"),
        ] {
            let root = TempDir::new().unwrap();
            store(&root, saved, b"saved");
            assert_eq!(load(&root, asked), None, "{asked} got {saved}");
            store(&root, asked, b"asked");
            assert_eq!(
                load(&root, saved).unwrap(),
                b"saved",
                "{asked} replaced {saved}"
            );
        }
    }

    #[test]
    fn http_responses_never_answer_https() {
        let root = TempDir::new().unwrap();
        store(&root, "http://x.com/a.js", b"anyone could have sent this");
        assert_eq!(load(&root, "https://x.com/a.js"), None);
        assert!(load(&root, "http://x.com/a.js").is_some());

        store(&root, "https://x.com/b.js", b"authentic");
        assert_eq!(load(&root, "http://x.com/b.js").unwrap(), b"authentic");
    }

    #[test]
    fn a_body_is_never_taken_for_a_sidecar() {
        let root = TempDir::new().unwrap();
        let planted = serde_json::to_vec(&Metadata {
            content_type: Some("text/html".to_string()),
            ..meta_for("https://x.com/note.txt")
        })
        .unwrap();
        for url in [
            "https://x.com/note.txt.meta.json",
            "https://x.com/note.txt.META.json",
            "https://x.com/note.txt.meta%2Ejson",
        ] {
            store(&root, url, &planted);
        }
        assert!(!root.path().join("x.com/note.txt.meta.json").exists());

        store(&root, "https://x.com/note.txt", b"note");
        let (_, meta) = read_from(root.path(), &key("https://x.com/note.txt")).unwrap();
        assert_eq!(meta.content_type.as_deref(), Some("text/plain"));
        assert_eq!(
            load(&root, "https://x.com/note.txt.meta.json").unwrap(),
            planted
        );
    }

    /// Up to 2.1.4 the port was not part of the folder name. Those files may
    /// have been edited, so they still count.
    #[test]
    fn files_saved_without_the_port_are_still_found() {
        let root = TempDir::new().unwrap();
        let url = "http://localhost:3000/app.js";
        let old = root.path().join("localhost/app.js");
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, b"edited").unwrap();
        std::fs::write(
            sidecar_path(&old),
            serde_json::to_vec(&meta_for(url)).unwrap(),
        )
        .unwrap();

        assert_eq!(load(&root, url).unwrap(), b"edited");
        assert_eq!(load(&root, "http://localhost:4000/app.js"), None);
    }

    /// Sidecars from before `forwarded_headers` existed must stay readable.
    #[test]
    fn old_sidecars_stay_readable() {
        let root = TempDir::new().unwrap();
        let body = root.path().join("legacy.example.com/old.txt");
        std::fs::create_dir_all(body.parent().unwrap()).unwrap();
        std::fs::write(&body, b"legacy").unwrap();
        std::fs::write(
            sidecar_path(&body),
            br#"{
                "original_url": "https://legacy.example.com/old.txt",
                "content_type": "text/plain",
                "etag": null,
                "last_modified": null,
                "saved_at": "2026-05-01T00:00:00Z"
            }"#,
        )
        .unwrap();

        let (body, meta) =
            read_from(root.path(), &key("https://legacy.example.com/old.txt")).unwrap();
        assert_eq!(body, b"legacy");
        assert_eq!(meta.content_type.as_deref(), Some("text/plain"));
        assert!(meta.forwarded_headers.is_empty());
    }

    /// Two responses racing for one file: whichever wins, its headers win too.
    #[test]
    fn racing_writes_keep_body_and_sidecar_together() {
        let root = TempDir::new().unwrap();
        let url = "https://x.com/race.js";
        std::thread::scope(|scope| {
            for i in 0..16 {
                let root = root.path();
                scope.spawn(move || {
                    let mut meta = meta_for(url);
                    meta.etag = Some(i.to_string());
                    write_to(root, &key(url), i.to_string().as_bytes(), &meta).unwrap();
                });
            }
        });
        let (body, meta) = read_from(root.path(), &key(url)).unwrap();
        assert_eq!(String::from_utf8(body).ok(), meta.etag);
        assert_eq!(
            std::fs::read_dir(root.path().join("x.com"))
                .unwrap()
                .count(),
            2
        );
    }

    // --- Cache-Control ----------------------------------------------------

    #[test]
    fn cache_control_decides_what_is_stored() {
        for stored in [None, Some("public"), Some("max-age=300")] {
            assert_eq!(should_cache(stored), CachePolicy::Store, "{stored:?}");
        }
        for (header, reason) in [
            ("no-store", "no-store"),
            ("No-Store", "no-store"),
            ("private, max-age=300", "private"),
            ("no-cache", "no-cache"),
            ("max-age=0", "max-age=0"),
            ("s-maxage=0", "s-maxage=0"),
        ] {
            assert_eq!(
                should_cache(Some(header)),
                CachePolicy::Skip { reason },
                "{header}"
            );
        }
    }
}
