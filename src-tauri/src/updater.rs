//! Looks for new versions of Pouch on GitHub.
//!
//! On macOS, `tauri-plugin-updater` downloads the new app, checks its signature
//! and puts it in the place of this one; where it looks and the key for the
//! signatures are in `tauri.conf.json`. On Windows, Pouch only says that there
//! is a new version and how to get it.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::AppHandle;
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::{dialog, storage};

#[cfg(target_os = "macos")]
use macos::{find, offer};
#[cfg(windows)]
use windows::{find, offer};

const RELEASES_URL: &str = "https://github.com/leaker/pouch/releases/latest";

/// How long GitHub may keep Pouch waiting before the connection counts as dead,
/// for example because the computer has slept.
const PATIENCE: Duration = Duration::from_secs(30);

/// The version that has been installed since this one was started, and that
/// takes over at the next start. Locked during a check: there is one at a time.
static INSTALLED: Mutex<Option<String>> = Mutex::const_new(None);

/// Look for an update without being asked. The user only hears about it if
/// there is one.
pub(crate) async fn check_silent(app: AppHandle) {
    // A development build comes from the repository, not from a release.
    if cfg!(debug_assertions) {
        return;
    }
    let Ok(mut installed) = INSTALLED.try_lock() else {
        return;
    };
    match find(&app).await {
        Ok(Some(update)) => {
            let version = update.version.to_string();
            if may_ask(storage::get(ASKED).as_ref(), &version, now()) {
                offer(&app, update, &mut installed).await;
            } else {
                info!(target: "hook", "[updater] v{version} is there, but it was put off");
            }
        }
        Ok(None) => info!(target: "hook", "[updater] this is the latest version"),
        Err(e) => warn!(target: "hook", "[updater] could not look for updates: {e}"),
    }
}

/// The key of the last [`Asked`] in the storage.
const ASKED: &str = "update_asked";

/// When the user put off which update.
#[derive(Debug, Serialize, Deserialize)]
struct Asked {
    version: String,
    /// In seconds since 1970.
    at: u64,
}

/// Whether to come back to `version` without being asked. After "Later" that
/// takes a day, however often Pouch is started meanwhile.
fn may_ask(asked: Option<&Asked>, version: &str, now: u64) -> bool {
    // Pouch looks once a day, so a full day would often make it two.
    const PAUSE: u64 = 20 * 60 * 60;
    asked.is_none_or(|asked| {
        let since = now.checked_sub(asked.at);
        asked.version != version || since.is_none_or(|since| since >= PAUSE)
    })
}

/// Remember that the user has put off `version`.
fn put_off(version: &str) {
    info!(target: "hook", "[updater] v{version} is put off");
    let version = version.to_owned();
    storage::set(ASKED, &Asked { version, at: now() });
}

fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs())
}

fn open_in_browser(url: &str) {
    if let Err(e) = open::that_detached(url) {
        warn!(target: "hook", "[updater] could not open {url}: {e}");
    }
}

#[cfg(target_os = "macos")]
pub(crate) use macos::check_interactive;

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::CString;
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    use tauri_plugin_updater::{Error, Update, UpdaterExt};

    use super::*;
    use crate::downloads;
    use crate::util::macos_app_bundle;

    /// Look for an update because the user has asked for it. That always ends
    /// with a message.
    pub(crate) async fn check_interactive(app: AppHandle) {
        if downloads::is_updating() {
            let message = "The title bar shows how far it is.";
            return dialog::tell(&app, "The new version is being downloaded", message).await;
        }
        let mut installed = INSTALLED.lock().await;
        match find(&app).await {
            Ok(Some(update)) => offer(&app, update, &mut installed).await,
            Ok(None) => {
                let message = concat!("v", env!("CARGO_PKG_VERSION"), " is the latest version.");
                dialog::tell(&app, "Pouch is up to date", message).await;
            }
            Err(e) => {
                warn!(target: "hook", "[updater] could not look for updates: {e}");
                let message = "Check your internet connection and try again, \
                               or have a look at the releases page yourself.";
                offer_releases_page(&app, "Could not look for updates", message).await;
            }
        }
    }

    /// The latest version, if it is newer than this one.
    pub(super) async fn find(app: &AppHandle) -> Result<Option<Update>, Error> {
        app.updater_builder()
            .configure_client(|client| client.connect_timeout(PATIENCE).read_timeout(PATIENCE))
            .build()?
            .check()
            .await
    }

    /// Offer `update` to the user, and install it if they want it.
    pub(super) async fn offer(app: &AppHandle, update: Update, installed: &mut Option<String>) {
        let version = &update.version;
        if installed.as_ref() == Some(version) {
            return offer_restart(app, version).await;
        }
        let title = format!("Pouch v{version} is available");
        let current = &update.current_version;
        if macos_app_bundle().is_none_or(|bundle| is_read_only(&bundle)) {
            // It was opened from the disk image or, which macOS turns into much
            // the same, from the folder that the browser has put it into.
            let message = format!(
                "You have v{current}, and this copy cannot update itself. \
                 Download the new version and move it to the Applications folder."
            );
            offer_releases_page(app, &title, &message).await;
            return put_off(version);
        }
        let message = format!(
            "You have v{current}. You can go on while Pouch downloads the new version, \
             and it asks before it restarts."
        );
        let news = (
            format!("What is new in v{version}"),
            format!("https://github.com/leaker/pouch/releases/tag/v{version}"),
        );
        let link = Some((news.0.as_str(), news.1.as_str()));
        if !dialog::ask_with_link(app, &title, &message, link, "Update", "Later").await {
            return put_off(version);
        }
        if let Err(e) = install(app, &update).await {
            warn!(target: "hook", "[updater] v{version} could not be installed: {e}");
            let title = format!("Pouch v{version} could not be installed");
            let reason = match e {
                Error::Reqwest(_) | Error::Network(_) => {
                    "The download was interrupted. To try again, choose \
                     Check for Updates… in the Pouch menu."
                        .to_owned()
                }
                e => format!("{}.", e.to_string().trim_end_matches('.')),
            };
            let message =
                format!("{reason}\n\nYou can also download it yourself from the releases page.");
            return offer_releases_page(app, &title, &message).await;
        }
        info!(target: "hook", "[updater] v{version} is installed");
        *installed = Some(version.clone());
        offer_restart(app, version).await;
    }

    async fn install(app: &AppHandle, update: &Update) -> Result<(), Error> {
        let progress = downloads::Updating::new(app, &format!("Pouch v{}", update.version));
        let on_chunk = |size, total| progress.add(size, total);
        update.download_and_install(on_chunk, || {}).await
    }

    async fn offer_restart(app: &AppHandle, version: &str) {
        let title = format!("Pouch v{version} is installed");
        let message = "Restart Pouch to use it. That closes the pages you have open. \
                       Otherwise the new version starts the next time you open Pouch.";
        if !dialog::ask(app, &title, message, "Restart", "Later").await {
            return put_off(version);
        }
        let handle = app.clone();
        let restarts = app.run_on_main_thread(move || crate::restart(&handle, "Restart"));
        if let Err(e) = restarts {
            warn!(target: "hook", "[updater] no restart: {e}");
        }
    }

    async fn offer_releases_page(app: &AppHandle, title: &str, message: &str) {
        if dialog::ask(app, title, message, "Open Releases Page", "Close").await {
            open_in_browser(RELEASES_URL);
        }
    }

    /// Whether `path` is on a volume that cannot be changed.
    fn is_read_only(path: &Path) -> bool {
        let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        let mut volume = MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: the path ends with a zero, and there is room for the result,
        // which is complete if the function returns 0.
        unsafe {
            libc::statfs(path.as_ptr(), volume.as_mut_ptr()) == 0
                && volume.assume_init().f_flags & libc::MNT_RDONLY as u32 != 0
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_read_only_volume_is_recognised() {
            // The system volume of every supported macOS is sealed.
            assert!(is_read_only(Path::new("/usr/bin")));
            assert!(!is_read_only(&std::env::temp_dir()));
            assert!(!is_read_only(Path::new("/no/such/path")));
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::error::Error;

    use super::*;

    /// What GitHub has. `latest.json` has no package for Windows, so the plugin
    /// for macOS would refuse it.
    const LATEST_JSON_URL: &str =
        "https://github.com/leaker/pouch/releases/latest/download/latest.json";

    pub(super) struct Update {
        pub(super) version: semver::Version,
    }

    /// The latest version, if it is newer than this one.
    pub(super) async fn find(_app: &AppHandle) -> Result<Option<Update>, Box<dyn Error + Send>> {
        async {
            #[derive(Deserialize)]
            struct Manifest {
                version: String,
            }
            let manifest: Manifest = reqwest::Client::builder()
                .connect_timeout(PATIENCE)
                .read_timeout(PATIENCE)
                .user_agent(concat!("pouch-updater/", env!("CARGO_PKG_VERSION")))
                .build()?
                .get(LATEST_JSON_URL)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let version = semver::Version::parse(&manifest.version)?;
            let current = semver::Version::parse(env!("CARGO_PKG_VERSION"))?;
            Ok::<_, Box<dyn Error + Send + Sync>>((version > current).then_some(Update { version }))
        }
        .await
        .map_err(|e| e as Box<dyn Error + Send>)
    }

    /// Say that there is `update` and how to get it.
    pub(super) async fn offer(app: &AppHandle, update: Update, _: &mut Option<String>) {
        const COMMAND: &str = "scoop update pouch";
        let version = update.version.to_string();
        let title = format!("Pouch v{version} is available");
        let program = std::env::current_exe().unwrap_or_default();
        let current = env!("CARGO_PKG_VERSION");
        if is_from_scoop(&program) {
            let message = format!(
                "You have v{current}. To update, close Pouch and run this in PowerShell:\n\n{COMMAND}"
            );
            if dialog::ask(app, &title, &message, "Copy command", "Later").await {
                let copied =
                    arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(COMMAND));
                if let Err(e) = copied {
                    warn!(target: "hook", "[updater] nothing copied: {e}");
                }
            }
        } else {
            let message = format!(
                "You have v{current}. To update, download the new version, close Pouch and \
                 replace this file:\n\n{}",
                program.display()
            );
            if dialog::ask(app, &title, &message, "Open releases page", "Later").await {
                open_in_browser(RELEASES_URL);
            }
        }
        put_off(&version);
    }
}

/// Whether Scoop has installed `program`: it is in `apps\pouch\<version>` then,
/// next to the folder `shims`. The user may have chosen any name for the folder
/// around these.
#[cfg(any(windows, test))]
fn is_from_scoop(program: &std::path::Path) -> bool {
    let mut folders = program.ancestors().skip(2);
    let mut is = |name| {
        let folder = folders.next().and_then(std::path::Path::file_name);
        folder.is_some_and(|folder| folder.eq_ignore_ascii_case(name))
    };
    is("pouch")
        && is("apps")
        && folders
            .next()
            .is_some_and(|root| root.join("shims").is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_update_that_was_put_off_comes_back_after_a_day() {
        const HOUR: u64 = 60 * 60;
        let asked = Asked {
            version: "2.2.0".into(),
            at: 1000 * HOUR,
        };
        let may_ask = |version, now| may_ask(Some(&asked), version, now);
        assert!(!may_ask("2.2.0", 1000 * HOUR));
        assert!(!may_ask("2.2.0", 1019 * HOUR));
        assert!(may_ask("2.2.0", 1024 * HOUR - 60));
        assert!(may_ask("2.2.1", 1001 * HOUR));
        // The clock was wrong when the user was asked.
        assert!(may_ask("2.2.0", 999 * HOUR));
        assert!(super::may_ask(None, "2.2.0", 0));
    }

    #[test]
    fn scoop_is_recognised_in_any_folder() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().join("my apps");
        let program = |app: &str| root.join("apps").join(app).join("current/pouch.exe");
        assert!(!is_from_scoop(&program("pouch")));
        std::fs::create_dir_all(root.join("shims")).unwrap();
        assert!(is_from_scoop(&program("pouch")));
        assert!(is_from_scoop(&program("Pouch")));
        assert!(!is_from_scoop(&program("other")));
        assert!(!is_from_scoop(&root.join("pouch.exe")));
        assert!(!is_from_scoop(std::path::Path::new("pouch.exe")));
    }
}
