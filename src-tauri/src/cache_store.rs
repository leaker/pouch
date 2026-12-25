//! Files on disk that stand in for responses from the network.
//!
//! Layout:
//! - `<cache root>/<host>/<path>`: the body, meant to be edited by the user
//! - `<cache root>/<host>/<path>.meta.json`: content type and headers
//!
//! An address can be a page and a folder at once, like `/blog` next to
//! `/blog/post`, but a name on disk cannot. Whichever comes second gets another
//! one: `blog.__file__`, or `blog.__dir__/post`.
//!
//! Two rules hold everywhere in this module:
//! - Pages choose their own URLs, so a URL must never name a file outside the
//!   folder of its own host. [`CacheKey`] enforces this.
//! - A body that exists belongs to the user. [`Cache::write`] never replaces
//!   one, and [`Cache::read`] serves it even when its sidecar is gone.
//!
//! Which responses are kept, and when a file answers a request, is decided in
//! [`crate::hook::policy`].

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

/// Appended to the name of a body to get the name of its sidecar.
const SIDECAR_SUFFIX: &str = ".meta.json";

/// Appended to the name of a body when a folder has the name.
const FILE_MARKER: &str = ".__file__";
/// Appended to the name of a folder when a body has the name.
const FOLDER_MARKER: &str = ".__dir__";

/// The longest name for a body whose sidecar still fits: file systems take 255
/// UTF-16 units.
const MAX_NAME: usize = 255 - SIDECAR_SUFFIX.len();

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
/// - **Very long names**: `<beginning>.__cut_<hash>__<ext>`.
///
/// Every URL segment becomes exactly one plain file name (see [`file_name`]),
/// so joining a key to the cache root cannot leave the root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheKey {
    /// Folder of the host, followed by one name per path segment.
    names: Vec<String>,
    /// The URL this key was made from, to recognise files that belong to a
    /// different one. It has no fragment, and no port that goes without saying.
    url: Url,
}

impl CacheKey {
    pub fn from_url(url: &str) -> Result<Self, CacheKeyError> {
        let mut url = Url::parse(url)?;
        url.set_fragment(None);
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
        for name in &mut names {
            if name.encode_utf16().count() > MAX_NAME {
                *name = cut(name);
            }
        }

        // `file_name` already guarantees this. Checked again because a mistake
        // there would let any web page read and write the user's files.
        if !names.iter().all(|name| is_plain_name(name)) {
            return Err(CacheKeyError::UnsafeName);
        }
        Ok(Self { names, url })
    }

    /// The address of the file, in its normal form.
    pub fn url(&self) -> &Url {
        &self.url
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

    /// Whether the site's response for this URL may change a file saved for
    /// `original_url`. A forged http response must not touch one from https,
    /// not even to say that it is still current.
    pub fn may_renew(&self, original_url: &str) -> bool {
        self.accepts(original_url)
            && Url::parse(original_url).is_ok_and(|stored| stored.scheme() == self.url.scheme())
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
    format!("{name}.__qs_{}__{}", short_hash(query), extension(name))
}

/// Shorten a name that the file system would not take. Some sites put a token
/// of several hundred characters into the path.
fn cut(name: &str) -> String {
    let beginning = &name[..name.floor_char_boundary(100)];
    let ext = Some(extension(name)).filter(|ext| ext.len() <= 10);
    format!(
        "{beginning}.__cut_{}__{}",
        short_hash(name),
        ext.unwrap_or_default()
    )
}

/// The extension with its dot. A dot at the start does not begin one.
fn extension(name: &str) -> &str {
    match name.rfind('.') {
        Some(idx) if idx > 0 => &name[idx..],
        _ => "",
    }
}

/// 32-bit hex digest. Not a security boundary: a collision is caught by
/// [`CacheKey::accepts`].
///
/// std does not promise that `DefaultHasher` stays the same between Rust
/// releases, but files on disk depend on it. A test pins its output.
fn short_hash(text: &str) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};

    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    let full = h.finish();
    // Take the low 32 bits as 8 hex chars; `format!("{:08x}", x as u32)` is
    // explicit about the truncation and guarantees a fixed-width suffix.
    format!("{:08x}", full as u32)
}

/// What the sidecar holds. No field is required: older versions did not write
/// all of them, and users can write a sidecar for a file of their own.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct Metadata {
    pub original_url: String,
    pub content_type: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// ISO 8601 timestamp of when the entry was written.
    pub saved_at: String,
    /// The other headers of the response.
    pub forwarded_headers: Vec<(String, String)>,
    /// The request headers that the site says its answer depends on (`Vary`),
    /// with checksums of the values they had. `null` means "not sent".
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub vary: BTreeMap<String, Option<u32>>,
    /// Checksum of the body and the headers as Pouch saved them, which is how
    /// an edited file is told from an untouched one. [`Cache::write`] fills it
    /// in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crc32: Option<u32>,
}

impl Metadata {
    /// Of `body` and of what the user can change here about the response.
    fn checksum(&self, body: &[u8]) -> u32 {
        let mut hasher = crc32fast::Hasher::new();
        hasher.update(body);
        hasher.update(self.content_type.as_deref().unwrap_or_default().as_bytes());
        for (name, value) in &self.forwarded_headers {
            hasher.update(format!("\n{name}:{value}").as_bytes());
        }
        hasher.finalize()
    }

    /// The first value among [`Self::forwarded_headers`].
    pub fn header(&self, name: &str) -> Option<&str> {
        self.forwarded_headers
            .iter()
            .find(|(known, _)| known.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// The current time in the format of [`Metadata::saved_at`].
pub fn timestamp() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// A file that can answer a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    pub body: Vec<u8>,
    pub metadata: Metadata,
    /// Whether the user made or changed this file, as opposed to a copy of
    /// what the site sent.
    pub edited: bool,
}

/// What [`Cache::write`] did with a response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    Stored,
    /// There already was a file.
    KeptExisting,
}

/// Held while names are given to files and folders. A body never ends up next to
/// the sidecar of another response, and a folder never where a body is about to
/// be.
static NAMING: Mutex<()> = Mutex::new(());

fn naming() -> MutexGuard<'static, ()> {
    NAMING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The folder with the files. Reading and writing block.
#[derive(Debug, Clone)]
pub struct Cache {
    root: Arc<Path>,
}

impl Cache {
    /// `overrides/` in the user data folder (see [`crate::util::user_data_path`]),
    /// or in the repo root for dev builds.
    pub fn open() -> Self {
        // Falls back to `./overrides` in the extremely unlikely case that the
        // system names no folder for user data.
        let folder = crate::util::user_data_path(crate::util::UserDataKind::Overrides)
            .unwrap_or_else(|| PathBuf::from("overrides"));
        if let Err(e) = std::fs::create_dir_all(&folder) {
            tracing::warn!(target: "hook", "[cache] cannot create {}: {e}", folder.display());
        }
        let root = folder
            .canonicalize()
            .unwrap_or_else(|_| crate::util::pretty_path(&folder));
        tracing::info!(target: "hook", "[cache] files are in {}", root.display());
        Self::at(&root)
    }

    pub(crate) fn at(root: &Path) -> Self {
        Self { root: root.into() }
    }

    /// The file for `key`. `None` when there is none, or when it was saved for
    /// a different URL.
    pub fn read(&self, key: &CacheKey) -> Option<Stored> {
        let plain = key.body_path(&self.root);
        let found = match std::fs::read(&plain) {
            Ok(body) => Some((plain, body)),
            Err(_) => find(&self.root, &key.names)
                .and_then(|marked| Some((marked.clone(), std::fs::read(marked).ok()?))),
        };
        let Some((path, body)) = found else {
            let path = key.body_path_without_port(&self.root)?;
            let metadata = read_sidecar(&path)?;
            if !key.accepts(&metadata.original_url) {
                return None;
            }
            return Some(Stored::new(std::fs::read(&path).ok()?, metadata, &path));
        };

        if let Some(metadata) = read_sidecar(&path) {
            if !key.accepts(&metadata.original_url) {
                tracing::debug!(
                    target: "hook",
                    "[cache] {key} belongs to another URL: {}",
                    metadata.original_url
                );
                return None;
            }
            return Some(Stored::new(body, metadata, &path));
        }

        // No sidecar: the user put this file here, or lost the sidecar. Either
        // way it is what they want served.
        if is_system_litter(key.names.last()?) {
            return None;
        }
        let metadata = Metadata {
            original_url: key.url.to_string(),
            ..Metadata::default()
        };
        Some(Stored::new(body, metadata, &path))
    }

    /// Store a response, unless its file already exists. With `refresh` it takes
    /// the place of a copy that the user has surely not changed.
    pub fn write(
        &self,
        key: &CacheKey,
        body: &[u8],
        mut metadata: Metadata,
        refresh: bool,
    ) -> std::io::Result<WriteOutcome> {
        metadata.crc32 = Some(metadata.checksum(body));
        let checksum = metadata.crc32;
        let stays = |file: &Path| {
            let copy = untouched_copy(key, file);
            !refresh || copy.is_none_or(|(copy, _)| copy.crc32 == checksum)
        };

        let (name, folders) = key
            .names
            .split_last()
            .ok_or_else(|| std::io::Error::other("no name"))?;
        let folder = {
            let _naming = naming();
            if find(&self.root, &key.names).is_some_and(|file| stays(&file)) {
                return Ok(WriteOutcome::KeptExisting);
            }
            let mut folder = self.root.to_path_buf();
            for name in folders {
                folder = free(&folder, name, FOLDER_MARKER, Path::is_file);
            }
            std::fs::create_dir_all(&folder)?;
            folder
        };
        let sidecar_file = temp_file_with(&folder, &serde_json::to_vec_pretty(&metadata)?)?;
        let body_file = temp_file_with(&folder, body)?;

        let _naming = naming();
        let target = match find(&self.root, &key.names) {
            Some(file) if stays(&file) => return Ok(WriteOutcome::KeptExisting),
            Some(file) => {
                std::fs::remove_file(&file)?;
                file
            }
            None => free(&folder, name, FILE_MARKER, Path::is_dir),
        };
        // Sidecar first: if Pouch dies in between, a sidecar alone counts as
        // "not cached", while a body alone would be served without its headers.
        sidecar_file.persist(sidecar_path(&target))?;
        body_file.persist(&target)?;
        Ok(WriteOutcome::Stored)
    }

    /// Correct what the sidecar of an untouched copy says, if `change` returns
    /// that it is worth it. The body stays as it is.
    pub fn amend(
        &self,
        key: &CacheKey,
        change: impl FnOnce(&mut Metadata) -> bool,
    ) -> std::io::Result<()> {
        let _naming = naming();
        let Some(file) = find(&self.root, &key.names) else {
            return Ok(());
        };
        let Some((mut metadata, body)) = untouched_copy(key, &file) else {
            return Ok(());
        };
        if change(&mut metadata) {
            metadata.crc32 = Some(metadata.checksum(&body));
            let folder = file.parent().unwrap_or(&self.root);
            temp_file_with(folder, &serde_json::to_vec_pretty(&metadata)?)?
                .persist(sidecar_path(&file))?;
        }
        Ok(())
    }
}

/// The body called `names` in `folder`, each with or without its marker.
fn find(folder: &Path, names: &[String]) -> Option<PathBuf> {
    let (name, rest) = names.split_first()?;
    let marker = if rest.is_empty() {
        FILE_MARKER
    } else {
        FOLDER_MARKER
    };
    [folder.join(name), folder.join(format!("{name}{marker}"))]
        .into_iter()
        .find_map(|path| match rest {
            [] => path.is_file().then_some(path),
            _ if path.is_dir() => find(&path, rest),
            _ => None,
        })
}

/// What is known about `file`, and what is in it, if it is a copy that Pouch
/// saved, that `key` may renew, and that nobody has changed. Copies without a
/// checksum do not count: they come from version 2.1.4 or before, and the times
/// of the files prove little.
fn untouched_copy(key: &CacheKey, file: &Path) -> Option<(Metadata, Vec<u8>)> {
    let metadata = read_sidecar(file)?;
    let body = std::fs::read(file).ok()?;
    let is_untouched = metadata.crc32 == Some(metadata.checksum(&body));
    (is_untouched && key.may_renew(&metadata.original_url)).then_some((metadata, body))
}

/// `name` in `folder`, or with `marker` if something else `is_taken`.
fn free(folder: &Path, name: &str, marker: &str, is_taken: fn(&Path) -> bool) -> PathBuf {
    let path = folder.join(name);
    if is_taken(&path) {
        return folder.join(format!("{name}{marker}"));
    }
    path
}

impl Stored {
    fn new(body: Vec<u8>, mut metadata: Metadata, path: &Path) -> Self {
        // Pouch always writes the time. Without it, the user made this file,
        // and at most a sidecar with a few headers.
        let is_the_users = metadata.crc32.is_none() && metadata.saved_at.is_empty();
        let edited = match metadata.crc32 {
            _ if is_the_users => true,
            Some(saved) => metadata.checksum(&body) != saved,
            None => modified_apart(path, &sidecar_path(path)),
        };
        if is_the_users && metadata.content_type.is_none() {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            metadata.content_type = metadata
                .header("content-type")
                .or_else(|| type_of_name(&name))
                .or_else(|| type_of_markup(&body))
                .map(str::to_owned);
        }
        Self {
            body,
            metadata,
            edited,
        }
    }
}

/// Whether a body was changed after its sidecar was written, judged by the
/// times of the two files: versions up to 2.1.4 saved no checksum. They wrote
/// the body first and the sidecar right after it. A body that is much older
/// than its sidecar was put there by hand.
fn modified_apart(body: &Path, sidecar: &Path) -> bool {
    let time = |path: &Path| path.metadata().and_then(|file| file.modified());
    let (Ok(body), Ok(sidecar)) = (time(body), time(sidecar)) else {
        return true;
    };
    let later = |a: SystemTime, b: SystemTime| a.duration_since(b).unwrap_or_default();
    later(body, sidecar) > Duration::from_secs(5) || later(sidecar, body) > Duration::from_secs(60)
}

fn sidecar_path(body: &Path) -> PathBuf {
    let mut path = body.as_os_str().to_owned();
    path.push(SIDECAR_SUFFIX);
    PathBuf::from(path)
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

/// Content type of a text that begins with a tag. The web view would take many
/// for plain text, and the letters for those of another encoding. It finds out
/// the type of anything else by itself.
fn type_of_markup(body: &[u8]) -> Option<&'static str> {
    let text = std::str::from_utf8(body).ok()?;
    let text = text.trim_start_matches('\u{feff}').trim_start();
    if text.starts_with("<svg") {
        Some("image/svg+xml")
    } else if text.starts_with("<?xml") {
        Some("application/xml")
    } else {
        text.starts_with('<').then_some("text/html; charset=utf-8")
    }
}

/// Content type of a file with this name, if the extension tells.
pub fn type_of_name(name: &str) -> Option<&'static str> {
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
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "eot" => "application/vnd.ms-fontobject",
        "wasm" => "application/wasm",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "pdf" => "application/pdf",
        _ => return None,
    })
}

/// A new file in `folder` that has reached the disk, or at least will do so
/// before anything written later. Otherwise a power failure could leave a file
/// with the right name and no contents, which would count as edited.
fn temp_file_with(folder: &Path, contents: &[u8]) -> std::io::Result<tempfile::NamedTempFile> {
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    std::io::Write::write_all(&mut file, contents)?;
    // `sync_all` takes 7 ms per file on macOS, this takes 1 ms.
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: a plain call on a file that stays open meanwhile.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) } == 0 {
            return Ok(file);
        }
    }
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
            ..Metadata::default()
        }
    }

    fn cache(root: &TempDir) -> Cache {
        Cache::at(root.path())
    }

    /// Store `body` the way the proxy does: key and sidecar from the same URL.
    fn store(root: &TempDir, url: &str, body: &[u8]) -> WriteOutcome {
        let cache = cache(root);
        cache.write(&key(url), body, meta_for(url), false).unwrap()
    }

    /// The same for a reload that asks the site for everything again.
    fn refresh(root: &TempDir, url: &str, body: &[u8]) -> WriteOutcome {
        let cache = cache(root);
        cache.write(&key(url), body, meta_for(url), true).unwrap()
    }

    fn read(root: &TempDir, url: &str) -> Option<Stored> {
        cache(root).read(&key(url))
    }

    fn load(root: &TempDir, url: &str) -> Option<Vec<u8>> {
        read(root, url).map(|stored| stored.body)
    }

    fn touch(file: &Path, time: SystemTime) {
        let file = std::fs::File::options().write(true).open(file).unwrap();
        file.set_modified(time).unwrap();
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
    fn very_long_names_are_cut() {
        let fits = "a".repeat(MAX_NAME - 3) + ".js";
        assert_eq!(
            name_of(&format!("https://x.com/{fits}")),
            format!("x.com/{fits}")
        );

        let root = TempDir::new().unwrap();
        let long = "\u{5b57}".repeat(300);
        for (i, url) in [
            format!("https://x.com/{long}.js"),
            format!("https://x.com/{long}!.js"),
            format!("https://x.com/{long}.js?v=1"),
            format!("https://x.com/{long}/{long}/b.js"),
            format!("https://x.com/{}.{long}", "a".repeat(200)),
            // Fits, but its sidecar would not.
            format!("https://x.com/{}", "a".repeat(250)),
        ]
        .iter()
        .enumerate()
        {
            let names = key(url).names;
            assert!(
                names.iter().all(|name| name.chars().count() < 140),
                "{names:?}"
            );
            assert_eq!(names.last().unwrap().ends_with(".js"), i < 4, "{names:?}");
            assert_eq!(store(&root, url, url.as_bytes()), WriteOutcome::Stored);
            assert_eq!(load(&root, url).unwrap(), url.as_bytes());
        }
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
            let leaked = Cache::at(&root).read(&key).map(|stored| stored.body);
            assert_ne!(leaked.as_deref(), Some(&b"private"[..]), "{url}");
            let _ = Cache::at(&root).write(&key, b"attacker", meta_for(url), false);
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

        meta.vary = [("x-tenant".to_string(), None)].into();

        let outcome = cache(&root)
            .write(&key(url), b"{}", meta.clone(), false)
            .unwrap();

        assert_eq!(outcome, WriteOutcome::Stored);
        meta.crc32 = Some(0xFAA4_8C6F);
        assert_eq!(
            read(&root, url),
            Some(Stored {
                body: b"{}".to_vec(),
                metadata: meta,
                edited: false
            })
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
            let stored = read(&root, url).unwrap();
            assert_eq!(stored.body, b"edited");
            assert_eq!(
                stored.metadata.content_type.as_deref(),
                Some("text/javascript; charset=utf-8")
            );
        }
    }

    #[test]
    fn a_refresh_replaces_untouched_copies_only() {
        let root = TempDir::new().unwrap();
        let url = "https://x.com/app.js";
        let file = root.path().join("x.com/app.js");
        let sidecar = sidecar_path(&file);

        assert_eq!(refresh(&root, url, b"1"), WriteOutcome::Stored);
        assert_eq!(refresh(&root, url, b"1"), WriteOutcome::KeptExisting);
        assert_eq!(refresh(&root, url, b"2"), WriteOutcome::Stored);
        let stored = read(&root, url).unwrap();
        assert_eq!((&stored.body[..], stored.edited), (&b"2"[..], false));

        // Another address that ends up at the same file.
        let twin = CacheKey {
            url: Url::parse("https://x.com/%61pp.js").unwrap(),
            names: key(url).names,
        };
        let outcome = cache(&root).write(&twin, b"3", meta_for(twin.url.as_str()), true);
        assert_eq!(outcome.unwrap(), WriteOutcome::KeptExisting);

        // From version 2.1.4 or before.
        let copy = std::fs::read(&sidecar).unwrap();
        let mut old = stored.metadata;
        old.crc32 = None;
        std::fs::write(&sidecar, serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(refresh(&root, url, b"3"), WriteOutcome::KeptExisting);

        std::fs::write(&sidecar, &copy).unwrap();
        std::fs::write(&file, b"edited").unwrap();
        assert_eq!(refresh(&root, url, b"3"), WriteOutcome::KeptExisting);
        std::fs::remove_file(&sidecar).unwrap();
        assert_eq!(refresh(&root, url, b"3"), WriteOutcome::KeptExisting);
        assert_eq!(load(&root, url).unwrap(), b"edited");
    }

    #[test]
    fn a_page_can_be_a_folder_too() {
        let orders = [
            ["https://x.com/blog", "https://x.com/blog/post/1"],
            ["https://x.com/blog/post/1", "https://x.com/blog"],
        ];
        for urls in orders {
            let root = TempDir::new().unwrap();
            // The one in the middle finds one name taken by a page and the
            // other by a folder.
            for url in urls.into_iter().chain(["https://x.com/blog/post"]) {
                assert_eq!(store(&root, url, url.as_bytes()), WriteOutcome::Stored);
                assert_eq!(store(&root, url, b"newer"), WriteOutcome::KeptExisting);
            }
            for url in urls.into_iter().chain(["https://x.com/blog/post"]) {
                let stored = read(&root, url).unwrap();
                assert_eq!(stored.body, url.as_bytes());
                assert!(!stored.edited, "{url}");
            }
            assert_eq!(load(&root, "https://x.com/blog/"), None);
        }
    }

    #[test]
    fn files_next_to_a_deleted_page_are_still_found() {
        let root = TempDir::new().unwrap();
        store(&root, "https://x.com/blog", b"page");
        store(&root, "https://x.com/blog/post", b"post");
        let post = root.path().join("x.com/blog.__dir__/post");
        std::fs::write(&post, b"edited").unwrap();
        std::fs::remove_file(root.path().join("x.com/blog")).unwrap();

        store(&root, "https://x.com/blog/other", b"other");
        assert!(root.path().join("x.com/blog/other").is_file());
        assert_eq!(load(&root, "https://x.com/blog/post").unwrap(), b"edited");
        assert_eq!(
            store(&root, "https://x.com/blog/post", b"newer"),
            WriteOutcome::KeptExisting
        );
        assert_eq!(
            store(&root, "https://x.com/blog", b"page"),
            WriteOutcome::Stored
        );
        assert_eq!(load(&root, "https://x.com/blog").unwrap(), b"page");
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

        let stored = read(&root, "https://x.com/mine.css").unwrap();
        assert_eq!(stored.body, b"x");
        assert!(stored.edited);
        assert_eq!(
            stored.metadata.content_type.as_deref(),
            Some("text/css; charset=utf-8")
        );
        assert_eq!(load(&root, "https://x.com/.DS_Store"), None);
        assert_eq!(load(&root, "https://x.com/._mine.css"), None);
    }

    #[test]
    fn files_of_the_user_have_a_content_type() {
        let root = TempDir::new().unwrap();
        std::fs::create_dir_all(root.path().join("x.com")).unwrap();
        let html = Some("text/html; charset=utf-8");
        for (name, body, sidecar, expected) in [
            ("page", "<h1>\u{732b}</h1>", None, html),
            ("page.php", "\u{feff}\n<!-- x --><p>", None, html),
            ("page.html", "cat", None, html),
            ("picture", "<svg xmlns=''/>", None, Some("image/svg+xml")),
            (
                "feed",
                "<?xml version='1.0'?>",
                None,
                Some("application/xml"),
            ),
            ("text", "cat <b>", None, None),
            // The first sidecar is the one in README.md.
            (
                "data.json",
                "{}",
                Some(r#"{"forwarded_headers": [["Access-Control-Allow-Origin", "*"]]}"#),
                Some("application/json"),
            ),
            (
                "data",
                "{}",
                Some(r#"{"forwarded_headers": [["Content-Type", "text/x-cat"]]}"#),
                Some("text/x-cat"),
            ),
            (
                "own",
                "<p>",
                Some(r#"{"content_type": "text/plain"}"#),
                Some("text/plain"),
            ),
        ] {
            let file = root.path().join("x.com").join(name);
            std::fs::write(&file, body).unwrap();
            if let Some(sidecar) = sidecar {
                std::fs::write(sidecar_path(&file), sidecar).unwrap();
            }
            let stored = read(&root, &format!("https://x.com/{name}")).unwrap();
            assert!(stored.edited, "{name}");
            assert_eq!(stored.metadata.content_type.as_deref(), expected, "{name}");
        }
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
        let stored = read(&root, "https://x.com/note.txt").unwrap();
        assert_eq!(stored.metadata.content_type.as_deref(), Some("text/plain"));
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

        let stored = read(&root, "https://legacy.example.com/old.txt").unwrap();
        assert_eq!(stored.body, b"legacy");
        assert_eq!(stored.metadata.content_type.as_deref(), Some("text/plain"));
        assert!(stored.metadata.forwarded_headers.is_empty());
    }

    #[test]
    fn edits_are_told_from_untouched_copies() {
        let root = TempDir::new().unwrap();
        let url = "https://x.com/app.js";
        store(&root, url, b"let speed = 1;");
        let file = root.path().join("x.com/app.js");
        let sidecar = sidecar_path(&file);
        let edited = || read(&root, url).unwrap().edited;
        assert!(!edited());

        // The times of the files mean nothing once there is a checksum: they
        // change when a folder is copied or restored.
        let now = SystemTime::now();
        touch(&file, now + Duration::from_secs(3600));
        assert!(!edited());
        std::fs::write(&file, b"let speed = 9;").unwrap();
        touch(&file, now);
        assert!(edited());

        // A header that the user changes counts, too.
        std::fs::write(&file, b"let speed = 1;").unwrap();
        assert!(!edited());
        let saved = std::fs::read(&sidecar).unwrap();
        let mut metadata: Metadata = serde_json::from_slice(&saved).unwrap();
        metadata.content_type = Some("text/css".into());
        std::fs::write(&sidecar, serde_json::to_vec(&metadata).unwrap()).unwrap();
        assert!(edited());
        // So does a sidecar that the user wrote, whenever that was.
        std::fs::write(&sidecar, r#"{"forwarded_headers": [["X-Mine", "1"]]}"#).unwrap();
        assert!(edited());

        // Up to 2.1.4 there was none, so the times have to do.
        let mut old = meta_for(url);
        old.crc32 = None;
        std::fs::write(&sidecar, serde_json::to_vec(&old).unwrap()).unwrap();
        for (body_is_newer_by, expected) in [
            (0, false),
            (2, false),
            (-30, false),
            (60, true),
            (-3600, true),
        ] {
            touch(&sidecar, now);
            let offset = Duration::from_secs(i64::unsigned_abs(body_is_newer_by));
            touch(
                &file,
                if body_is_newer_by < 0 {
                    now - offset
                } else {
                    now + offset
                },
            );
            assert_eq!(edited(), expected, "{body_is_newer_by} s");
        }
    }

    #[test]
    fn a_page_and_its_folder_can_be_saved_at_the_same_time() {
        for round in 0..60 {
            let root = TempDir::new().unwrap();
            let urls = ["blog", "blog/a", "blog/a/b", "blog/a/b/c"]
                .map(|path| format!("https://x.com/{path}"));
            std::thread::scope(|scope| {
                for url in &urls {
                    let root = &root;
                    scope.spawn(move || assert_eq!(store(root, url, b"x"), WriteOutcome::Stored));
                    std::thread::sleep(Duration::from_micros(round * 50));
                }
            });
            for url in &urls {
                assert_eq!(load(&root, url).as_deref(), Some(&b"x"[..]), "{url}");
            }
        }
    }

    /// Two responses racing for one file: whichever wins, its headers win too.
    #[test]
    fn racing_writes_keep_body_and_sidecar_together() {
        let root = TempDir::new().unwrap();
        let url = "https://x.com/race.js";
        std::thread::scope(|scope| {
            for i in 0..16 {
                let cache = cache(&root);
                scope.spawn(move || {
                    let mut meta = meta_for(url);
                    meta.etag = Some(i.to_string());
                    cache
                        .write(&key(url), i.to_string().as_bytes(), meta, false)
                        .unwrap();
                });
            }
        });
        let stored = read(&root, url).unwrap();
        assert_eq!(String::from_utf8(stored.body).ok(), stored.metadata.etag);
        assert_eq!(
            std::fs::read_dir(root.path().join("x.com"))
                .unwrap()
                .count(),
            2
        );
    }
}
