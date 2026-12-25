//! Downloads (macOS). On Windows, WebView2 brings its own list of them.
//!
//! wry has WebKit write a file straight to its final name and says nothing
//! about it, so a download that is cut short leaves half a file that looks
//! complete. Here a file is called `<name>.part` until it is complete, the
//! titlebars say how far it is, and the user hears about a failure.

use std::cell::{OnceCell, RefCell};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use block2::{Block, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadOnly, Message};
use objc2_app_kit::{NSApplication, NSApplicationTerminateReply};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSData, NSDistributedNotificationCenter, NSError,
    NSHTTPURLResponse, NSObject, NSObjectProtocol, NSProgress, NSProgressReporting, NSString,
    NSTimer, NSURLAuthenticationChallenge, NSURLErrorCancelled, NSURLResponse, NSURL,
};
use objc2_web_kit::{WKDownload, WKDownloadDelegate, WKWebView};
use tauri::{AppHandle, Manager};

use crate::{alert, challenge, dialog, objc, titlebar, window};

/// How often the titlebars are brought up to date, in seconds.
const REFRESH: f64 = 0.5;
/// How long they say that a file has arrived.
const NOTICE: Duration = Duration::from_secs(5);

thread_local! {
    /// Lives as long as Pouch: WebKit does not keep its delegate alive.
    static DOWNLOADS: OnceCell<Retained<Downloads>> = const { OnceCell::new() };
}

/// Look after the downloads of `view` and of all web views created later: they
/// share the class of their navigation delegate.
pub(crate) fn take_over(app: &AppHandle, view: &WKWebView) {
    let mtm = view.mtm();
    DOWNLOADS.with(|cell| {
        let _ = cell.set(Downloads::new(mtm, app.clone()));
    });

    // SAFETY: a plain getter of a live object.
    if let Some(delegate) = unsafe { view.navigationDelegate() } {
        let delegate: &AnyObject = (*delegate).as_ref();
        for selector in [
            sel!(webView:navigationAction:didBecomeDownload:),
            sel!(webView:navigationResponse:didBecomeDownload:),
        ] {
            // SAFETY: the function has the signature of the protocol's methods,
            // which differ only in the class of an object that it does not use,
            // and the type string says the same.
            unsafe {
                objc::set_method(
                    delegate.class(),
                    selector,
                    became_download as *const (),
                    c"v@:@@@",
                );
            }
        }
        // SAFETY: as above. This one is not in the public protocol: WebKit has
        // no other way to hand over what the user picks in the context menu,
        // and drops it if nobody takes it.
        unsafe {
            objc::add_method(
                delegate.class(),
                sel!(_webView:contextMenuDidCreateDownload:),
                was_picked as *const (),
                c"v@:@@",
            );
        }
    }
    if let Some(delegate) = NSApplication::sharedApplication(mtm).delegate() {
        let delegate: &AnyObject = (*delegate).as_ref();
        // SAFETY: the function has the signature of the protocol's method, and
        // the type string says the same.
        unsafe {
            objc::add_method(
                delegate.class(),
                sel!(applicationShouldTerminate:),
                should_terminate as *const (),
                c"Q@:@",
            );
        }
    }
}

/// Whether Pouch may stop. It asks the user if that would cut off a download;
/// `action` is what the button for it says.
pub(crate) fn may_stop(action: &str) -> bool {
    let names = with(Downloads::names).unwrap_or_default();
    let title = match &names[..] {
        [] => return true,
        [name] => format!("{name} is still downloading"),
        names => format!("{} files are still downloading", names.len()),
    };
    let message = format!(
        "If you {} now, you have to start again.",
        action.to_lowercase()
    );
    MainThreadMarker::new().is_none_or(|mtm| {
        let alert = alert::new(mtm, &title, &message, &[action, "Cancel"]);
        alert::run(&alert)
    })
}

/// Remove what has arrived of unfinished downloads. Call it before Pouch quits.
pub(crate) fn discard() {
    with(|downloads| {
        for download in downloads.ivars().running.take() {
            download.discard();
        }
    });
}

/// The download of a new version of Pouch, for as long as this exists. The
/// titlebars show it like the others.
pub(crate) struct Updating;

/// How far [`Updating`] is.
static UPDATE: Mutex<Option<Progress>> = Mutex::new(None);

impl Updating {
    pub(crate) fn new(app: &AppHandle, name: &str) -> Self {
        *lock_update() = Some(Progress {
            name: name.to_owned(),
            done: 0,
            total: 0,
        });
        // From now on, a timer looks after it.
        let _ = app.run_on_main_thread(|| {
            with(Downloads::refresh);
        });
        Self
    }

    /// `size` more bytes of `total` have arrived.
    pub(crate) fn add(&self, size: usize, total: Option<u64>) {
        if let Some(progress) = &mut *lock_update() {
            progress.done += size as i64;
            progress.total = total.and_then(|total| total.try_into().ok()).unwrap_or(0);
        }
    }
}

impl Drop for Updating {
    fn drop(&mut self) {
        *lock_update() = None;
    }
}

/// Whether a new version of Pouch is being downloaded.
pub(crate) fn is_updating() -> bool {
    lock_update().is_some()
}

fn lock_update() -> MutexGuard<'static, Option<Progress>> {
    UPDATE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn with<T>(function: impl FnOnce(&Downloads) -> T) -> Option<T> {
    DOWNLOADS.with(|cell| cell.get().map(|downloads| function(downloads)))
}

/// What a page was to load is a file.
extern "C-unwind" fn became_download(
    _: &AnyObject,
    _: Sel,
    view: &WKWebView,
    _: &AnyObject,
    download: &WKDownload,
) {
    with(|downloads| {
        downloads.begin(download);
        window::close_if_empty(&downloads.ivars().app, view);
    });
}

/// "Download Linked File", "Download Image" and the like in the context menu.
extern "C-unwind" fn was_picked(_: &AnyObject, _: Sel, _: &WKWebView, download: &WKDownload) {
    with(|downloads| downloads.begin(download));
}

/// Cmd+Q, "Quit" in the Dock, and logging out.
extern "C-unwind" fn should_terminate(
    _: &AnyObject,
    _: Sel,
    _: &NSApplication,
) -> NSApplicationTerminateReply {
    if may_stop("Quit") {
        NSApplicationTerminateReply::TerminateNow
    } else {
        NSApplicationTerminateReply::TerminateCancel
    }
}

struct Download {
    webkit: Retained<WKDownload>,
    progress: Retained<NSProgress>,
    /// Where the complete file goes; `None` until the server has answered.
    path: Option<PathBuf>,
}

impl Download {
    fn name(&self) -> Option<String> {
        self.path.as_deref().map(name_of)
    }

    fn discard(self) {
        if let Some(path) = &self.path {
            self.progress.unpublish();
            if let Err(e) = std::fs::remove_file(part(path)) {
                tracing::warn!(target: "hook", "[download] {}: {e}", part(path).display());
            }
        }
    }
}

struct Ivars {
    app: AppHandle,
    running: RefCell<Vec<Download>>,
    /// The file that arrived last, and when.
    arrived: RefCell<Option<(String, Instant)>>,
    /// Runs while the titlebars have something to say.
    timer: RefCell<Option<Retained<NSTimer>>>,
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "PouchDownloads"]
    #[ivars = Ivars]
    struct Downloads;

    unsafe impl NSObjectProtocol for Downloads {}

    unsafe impl WKDownloadDelegate for Downloads {
        #[unsafe(method(download:decideDestinationUsingResponse:suggestedFilename:completionHandler:))]
        fn decide_destination(
            &self,
            download: &WKDownload,
            response: &NSURLResponse,
            suggested_name: &NSString,
            answer: &Block<dyn Fn(*mut NSURL)>,
        ) {
            let url = self.destination(download, response, &file_name(&suggested_name.to_string()));
            answer.call((url.as_deref().map_or(std::ptr::null_mut(), |url| {
                std::ptr::from_ref(url).cast_mut()
            }),));
        }

        /// Asked for a download from the context menu; for others, the web view is.
        #[unsafe(method(download:didReceiveAuthenticationChallenge:completionHandler:))]
        fn did_receive_challenge(
            &self,
            download: &WKDownload,
            challenge: &NSURLAuthenticationChallenge,
            done: &challenge::Answer,
        ) {
            // SAFETY: a plain getter.
            let view = unsafe { download.webView() };
            challenge::answer(challenge, view.as_deref(), done);
        }

        #[unsafe(method(downloadDidFinish:))]
        fn did_finish(&self, download: &WKDownload) {
            self.finish(download);
        }

        #[unsafe(method(download:didFailWithError:resumeData:))]
        fn did_fail(&self, download: &WKDownload, error: &NSError, _: Option<&NSData>) {
            self.fail(download, error);
        }
    }
);

impl Downloads {
    fn new(mtm: MainThreadMarker, app: AppHandle) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars {
            app,
            running: RefCell::default(),
            arrived: RefCell::default(),
            timer: RefCell::default(),
        });
        // SAFETY: NSObject's initialiser.
        unsafe { msg_send![super(this), init] }
    }

    fn begin(&self, download: &WKDownload) {
        // SAFETY: `DOWNLOADS` keeps the delegate alive.
        unsafe { download.setDelegate(Some(ProtocolObject::from_ref(self))) };
        self.ivars().running.borrow_mut().push(Download {
            webkit: download.retain(),
            progress: download.progress(),
            path: None,
        });
    }

    /// The server has answered. `None` cancels the download.
    fn destination(
        &self,
        download: &WKDownload,
        response: &NSURLResponse,
        name: &str,
    ) -> Option<Retained<NSURL>> {
        let status = response
            .downcast_ref::<NSHTTPURLResponse>()
            .map_or(200, NSHTTPURLResponse::statusCode);
        if status >= 400 {
            self.take(download);
            // What was suggested is a name for the server's error message.
            let asked = response.URL().and_then(|url| url.lastPathComponent());
            let asked = asked.map(|name| file_name(&name.to_string()));
            let name = asked.as_deref().filter(|name| *name != "/").unwrap_or(name);
            let meaning = NSHTTPURLResponse::localizedStringForStatusCode(status);
            self.tell_failure(name, format!("The server answered {status} ({meaning})."));
            return None;
        }

        let folder = match self.ivars().app.path().download_dir() {
            Ok(folder) => folder,
            Err(e) => {
                self.take(download);
                self.tell_failure(name, e.to_string());
                return None;
            }
        };
        // If this fails, writing the file does too, and the user hears of that.
        let _ = std::fs::create_dir_all(&folder);

        let path = self.free_path(&folder, name);
        let url = NSURL::from_file_path(part(&path))?;
        let mut running = self.ivars().running.borrow_mut();
        let entry = running
            .iter_mut()
            .find(|entry| *entry.webkit == *download)?;
        // Shows the progress on the file in the Finder, with a button to
        // cancel, and on the Downloads folder in the Dock.
        entry.progress.setFileURL(Some(&url));
        entry.progress.publish();
        entry.path = Some(path);
        drop(running);
        self.refresh();
        Some(url)
    }

    fn finish(&self, download: &WKDownload) {
        let Some(finished) = self.take(download) else {
            return;
        };
        let Some(path) = finished.path else {
            return;
        };
        finished.progress.unpublish();
        let part = part(&path);
        // Somebody else may have used the name in the meantime.
        let path = match path.parent() {
            Some(folder) if exists(&path) => self.free_path(folder, &name_of(&path)),
            _ => path,
        };
        match std::fs::rename(&part, &path) {
            Ok(()) => {
                announce(&path);
                self.ivars()
                    .arrived
                    .replace(Some((name_of(&path), Instant::now())));
            }
            Err(e) => self.tell_failure(&name_of(&path), e.to_string()),
        }
        self.refresh();
    }

    fn fail(&self, download: &WKDownload, error: &NSError) {
        let Some(failed) = self.take(download) else {
            return;
        };
        let name = failed.name();
        failed.discard();
        self.refresh();
        if error.code() != NSURLErrorCancelled {
            let name = name.as_deref().unwrap_or("The file");
            self.tell_failure(name, error.localizedDescription().to_string());
        }
    }

    /// Bring the titlebars up to date, now and until they have nothing left to
    /// say.
    fn refresh(&self) {
        let ivars = self.ivars();
        // WebKit does not report that a download was cancelled in the Finder.
        let cancelled: Vec<_> = ivars
            .running
            .borrow_mut()
            .extract_if(.., |download| download.progress.isCancelled())
            .collect();
        cancelled.into_iter().for_each(Download::discard);

        let running: Vec<_> = ivars
            .running
            .borrow()
            .iter()
            .filter_map(|download| {
                Some(Progress {
                    name: download.name()?,
                    done: download.progress.completedUnitCount(),
                    total: download.progress.totalUnitCount(),
                })
            })
            .chain(lock_update().clone())
            .collect();
        let mut arrived = ivars.arrived.borrow_mut();
        if arrived
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() > NOTICE)
        {
            *arrived = None;
        }
        let text = status(&running, arrived.as_ref().map(|(name, _)| name.as_str()));
        titlebar::set_subtitle(&ivars.app, &text);

        let mut timer = ivars.timer.borrow_mut();
        if text.is_empty() {
            if let Some(timer) = timer.take() {
                timer.invalidate();
            }
        } else if timer.is_none() {
            let tick = RcBlock::new(|_: NonNull<NSTimer>| {
                with(Self::refresh);
            });
            // SAFETY: the timer calls the block on this thread.
            *timer = Some(unsafe {
                NSTimer::scheduledTimerWithTimeInterval_repeats_block(REFRESH, true, &tick)
            });
        }
    }

    fn take(&self, download: &WKDownload) -> Option<Download> {
        let mut running = self.ivars().running.borrow_mut();
        let index = running
            .iter()
            .position(|entry| *entry.webkit == *download)?;
        Some(running.remove(index))
    }

    /// The names of the files that are on their way.
    fn names(&self) -> Vec<String> {
        let running = self.ivars().running.borrow();
        running.iter().filter_map(Download::name).collect()
    }

    fn free_path(&self, folder: &Path, name: &str) -> PathBuf {
        let running = self.ivars().running.borrow();
        let promised = |path: &Path| {
            running
                .iter()
                .any(|entry| entry.path.as_deref() == Some(path))
        };
        free_path(folder, name, |path| exists(path) || promised(path))
    }

    fn tell_failure(&self, name: &str, reason: String) {
        tracing::warn!(target: "hook", "[download] {name}: {reason}");
        let app = self.ivars().app.clone();
        let title = format!("{name} could not be downloaded");
        tauri::async_runtime::spawn(async move { dialog::tell(&app, &title, &reason).await });
    }
}

#[derive(Clone)]
struct Progress {
    name: String,
    /// In bytes, like `total`.
    done: i64,
    /// Not positive if the server did not say.
    total: i64,
}

/// What the titlebars say: how far the running downloads are, or which file has
/// just arrived.
fn status(running: &[Progress], arrived: Option<&str>) -> String {
    let what = match (running, arrived) {
        ([], None) => return String::new(),
        ([], Some(name)) => return format!("{} is in Downloads", shorten(name)),
        ([one], _) => shorten(&one.name),
        (several, _) => format!("{} files", several.len()),
    };
    // The totals are whatever the servers claim, so the sums need more room than
    // one of them.
    let done: i128 = running
        .iter()
        .map(|download| i128::from(download.done))
        .sum();
    let total: Option<i128> = running
        .iter()
        .map(|download| (download.total > 0).then_some(i128::from(download.total)))
        .sum();
    match total {
        Some(total) => {
            let percent = (100 * done / total).clamp(0, 100);
            format!("Downloading {what} ({percent}% of {})", size(total))
        }
        None if done == 0 => format!("Downloading {what}"),
        None => format!("Downloading {what} ({})", size(done)),
    }
}

/// Leave out the middle of a name that would push the progress off the titlebar.
fn shorten(name: &str) -> String {
    const LONGEST: usize = 40;
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= LONGEST {
        return name.to_owned();
    }
    let (start, end) = (&chars[..LONGEST / 2], &chars[chars.len() - LONGEST / 2..]);
    start.iter().chain(&['\u{2026}']).chain(end).collect()
}

fn size(bytes: i128) -> String {
    let bytes = bytes as f64;
    if bytes < 1e6 {
        format!("{:.0} KB", bytes / 1e3)
    } else if bytes < 1e9 {
        format!("{:.1} MB", bytes / 1e6)
    } else {
        format!("{:.2} GB", bytes / 1e9)
    }
}

/// The name a server or a page suggests, made safe to use. A name that starts
/// with a dot would be invisible in the Finder.
fn file_name(suggested: &str) -> String {
    let name = suggested.trim_start_matches('.').replace('/', "_");
    if name.is_empty() {
        "download".to_owned()
    } else {
        name
    }
}

/// A path in `folder` for a new file called `name`. As in other browsers, a
/// number sets it apart from the files that are there already.
fn free_path(folder: &Path, name: &str, is_taken: impl Fn(&Path) -> bool) -> PathBuf {
    /// APFS allows 255 characters; this leaves room for what is added.
    const LONGEST_STEM: usize = 200;
    let (stem, extension) = split_name(name);
    let stem: String = stem.chars().take(LONGEST_STEM).collect();
    let mut path = folder.join(format!("{stem}{extension}"));
    let mut number = 1;
    while is_taken(&path) || is_taken(&part(&path)) {
        path = folder.join(format!("{stem} ({number}){extension}"));
        number += 1;
    }
    path
}

/// Split off the extension with its dot; ".tar.gz" counts as one.
fn split_name(name: &str) -> (&str, &str) {
    /// What is longer has nothing to do with the type of the file.
    const LONGEST_EXTENSION: usize = 20;
    let Some(dot) = name.rfind('.').filter(|dot| *dot > 0) else {
        return (name, "");
    };
    let stem = &name[..dot];
    let stem = stem.strip_suffix(".tar").unwrap_or(stem);
    let extension = &name[stem.len()..];
    if extension.len() > LONGEST_EXTENSION {
        return (name, "");
    }
    (stem, extension)
}

/// What the file is called until it is complete.
fn part(path: &Path) -> PathBuf {
    path.with_added_extension("part")
}

fn name_of(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

/// Whether something has this name, be it a link that leads nowhere.
fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// Makes the Downloads folder in the Dock jump.
fn announce(path: &Path) {
    let path = NSString::from_str(&path.to_string_lossy());
    // SAFETY: there is no `userInfo`.
    unsafe {
        NSDistributedNotificationCenter::defaultCenter()
            .postNotificationName_object_userInfo_deliverImmediately(
                ns_string!("com.apple.DownloadFileFinished"),
                Some(&path),
                None,
                true,
            );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn progress(name: &str, done: i64, total: i64) -> Progress {
        Progress {
            name: name.into(),
            done,
            total,
        }
    }

    #[test]
    fn the_titlebar_says_what_goes_on() {
        assert_eq!(status(&[], None), "");
        assert_eq!(status(&[], Some("a.zip")), "a.zip is in Downloads");
        let one = [progress("a.zip", 54_000_000, 120_000_000)];
        let text = "Downloading a.zip (45% of 120.0 MB)";
        assert_eq!(status(&one, None), text);
        assert_eq!(status(&one, Some("b.zip")), text);
    }

    #[test]
    fn several_downloads_are_added_up() {
        let mut several = vec![
            progress("a.zip", 1_500_000_000, 2_000_000_000),
            progress("b.zip", 0, 1_000_000_000),
        ];
        assert_eq!(
            status(&several, None),
            "Downloading 2 files (50% of 3.00 GB)"
        );
        several.push(progress("c.zip", 12_340_000, -1));
        assert_eq!(status(&several, None), "Downloading 3 files (1.51 GB)");
    }

    #[test]
    fn the_server_may_say_nothing_about_the_size_or_something_wrong() {
        let text = |done, total| status(&[progress("a", done, total)], None);
        assert_eq!(text(0, -1), "Downloading a");
        assert_eq!(text(37_400, -1), "Downloading a (37 KB)");
        assert_eq!(text(3_000_000, 1_000_000), "Downloading a (100% of 1.0 MB)");
    }

    /// Four times 2^62 is zero in 64 bits.
    #[test]
    fn absurd_sizes_do_no_harm() {
        for total in [1 << 62, i64::MAX] {
            let several: Vec<_> = (0..4).map(|_| progress("a", i64::MAX, total)).collect();
            assert!(status(&several, None).starts_with("Downloading 4 files (100% of "));
        }
    }

    #[test]
    fn a_long_name_loses_its_middle() {
        assert_eq!(shorten(&"é".repeat(40)), "é".repeat(40));
        assert_eq!(
            shorten("quarterly report for the whole company 2026.zip"),
            "quarterly report for\u{2026}ole company 2026.zip"
        );
    }

    #[test]
    fn a_suggested_name_stays_in_the_folder() {
        assert_eq!(file_name("report.zip"), "report.zip");
        assert_eq!(file_name("../../evil.txt"), "_.._evil.txt");
        assert_eq!(file_name(".zshrc"), "zshrc");
        assert_eq!(file_name(".."), "download");
        assert_eq!(file_name(""), "download");
    }

    #[test]
    fn a_new_file_replaces_no_other() {
        let folder = Path::new("/d");
        let free = |name: &str, taken: &[&str]| {
            let path = free_path(folder, name, |path| {
                taken.iter().any(|name| folder.join(name) == path)
            });
            name_of(&path)
        };
        assert_eq!(free("a.zip", &[]), "a.zip");
        assert_eq!(free("a.zip", &["a.zip"]), "a (1).zip");
        assert_eq!(free("a.zip", &["a.zip", "a (1).zip.part"]), "a (2).zip");
        assert_eq!(free("a.tar.gz", &["a.tar.gz"]), "a (1).tar.gz");
        assert_eq!(free("README", &["README"]), "README (1)");
        assert_eq!(free("1. A long story", &[]), "1. A long story");
        let long = "é".repeat(300);
        let cut = format!("{} (1).pdf", "é".repeat(200));
        assert_eq!(
            free(&format!("{long}.pdf"), &[&cut.replace(" (1)", "")]),
            cut
        );
    }
}
