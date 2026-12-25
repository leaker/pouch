//! The log file. Neither the installed app on macOS nor `pouch.exe` has a
//! terminal, so without it nobody could say why something does not work.
//!
//! Users attach it to reports, so it leaves out what an address may give away
//! (the query, the fragment and the password) and the name of their home folder.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tracing_subscriber::fmt::MakeWriter;

use crate::util::{self, UserDataKind};

/// `pouch.log` starts over at this size. The one before is kept, too.
const MAX_SIZE: usize = 1024 * 1024;

pub(super) struct LogFile {
    path: PathBuf,
    /// The home folder of the user, which shows up in paths.
    home: Option<String>,
    /// The file and its size. None after an error.
    file: Mutex<Option<(File, usize)>>,
}

impl LogFile {
    /// Start a new file and keep that of the last run as `pouch-before.log`.
    pub(super) fn create() -> io::Result<Self> {
        let folder = util::user_data_path(UserDataKind::Logs).ok_or(io::ErrorKind::NotFound)?;
        Self::create_in(&folder)
    }

    fn create_in(folder: &Path) -> io::Result<Self> {
        fs::create_dir_all(folder)?;
        let path = folder.join("pouch.log");
        let file = Mutex::new(Some(start_over(&path)?));
        let home = std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
        let home = home.ok().filter(|home| home.len() > 1);
        Ok(Self { path, home, file })
    }
}

fn start_over(path: &Path) -> io::Result<(File, usize)> {
    if path.try_exists()? {
        fs::rename(path, path.with_file_name("pouch-before.log"))?;
    }
    let mut file = File::create(path)?;
    let heading = format!("Pouch {} on {}\n", env!("CARGO_PKG_VERSION"), system());
    file.write_all(heading.as_bytes())?;
    Ok((file, heading.len()))
}

/// What Pouch runs on, for the first line.
fn system() -> String {
    let web_view = tauri::webview_version().unwrap_or_else(|e| format!("not found ({e})"));
    let (system, architecture) = (system_version(), std::env::consts::ARCH);
    let engine = if cfg!(windows) { "WebView2" } else { "WebKit" };
    format!("{system} ({architecture}), {engine} {web_view}")
}

#[cfg(target_os = "macos")]
fn system_version() -> String {
    let process = objc2_foundation::NSProcessInfo::processInfo();
    let version = process.operatingSystemVersionString().to_string();
    format!("macOS {}", version.trim_start_matches("Version "))
}

#[cfg(target_os = "windows")]
fn system_version() -> String {
    use windows::Wdk::System::SystemServices::RtlGetVersion;
    use windows::Win32::System::SystemInformation::OSVERSIONINFOW;

    let mut version = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // SAFETY: the struct says how large it is.
    let _ = unsafe { RtlGetVersion(&mut version) };
    let (major, minor) = (version.dwMajorVersion, version.dwMinorVersion);
    format!("Windows {major}.{minor}.{}", version.dwBuildNumber)
}

impl<'a> MakeWriter<'a> for LogFile {
    type Writer = &'a LogFile;

    fn make_writer(&'a self) -> Self::Writer {
        self
    }
}

/// `tracing` writes every entry at once.
impl Write for &LogFile {
    fn write(&mut self, entry: &[u8]) -> io::Result<usize> {
        let text = String::from_utf8_lossy(entry);
        let mut line = without_secrets(&text);
        if let Some(home) = &self.home {
            line = line.replace(home, "~");
        }
        let mut file = self.file.lock().unwrap_or_else(|e| e.into_inner());
        if file
            .as_ref()
            .is_some_and(|(_, size)| size + line.len() > MAX_SIZE)
        {
            // Windows does not rename a file that is open.
            *file = None;
            *file = Some(start_over(&self.path)?);
        }
        if let Some((open, size)) = file.as_mut() {
            open.write_all(line.as_bytes())?;
            *size += line.len();
        }
        Ok(entry.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// `text` with the addresses in it cut off at their query, and without names
/// and passwords in front of the host.
fn without_secrets(text: &str) -> String {
    text.split_inclusive(char::is_whitespace)
        .map(clean)
        .collect()
}

fn clean(word: &str) -> String {
    let (before, rest) = match word.find("://") {
        Some(at) => word.split_at(at + 3),
        // The name of a saved file or, hopefully, something harmless.
        None if word.contains(['/', '\\']) => ("", word),
        None => return word.to_owned(),
    };
    let site = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
    let rest = rest[..site]
        .rfind('@')
        .map_or(rest, |login| &rest[login + 1..]);
    // Some sites have an address in the path of another, with its query.
    let letters = rest.to_ascii_lowercase();
    let ends = ["?", "#", "%3f", "%23"].map(|sign| letters.find(sign));
    match ends.into_iter().flatten().min() {
        Some(end) => {
            let space = &word[word.trim_end().len()..];
            format!("{before}{}…{space}", &rest[..end])
        }
        None => format!("{before}{rest}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_stay_out() {
        for (text, clean) in [
            ("[mitm] ready\n", "[mitm] ready\n"),
            (
                "no answer from https://a.example/b/c?token=secret: timed out\n",
                "no answer from https://a.example/b/c… timed out\n",
            ),
            ("https://a.example/#secret\n", "https://a.example/…\n"),
            ("https://a.example?secret", "https://a.example…"),
            (
                "at (https://me:secret@a.example:81/b) twice: http://b.example/@c",
                "at (https://a.example:81/b) twice: http://b.example/@c",
            ),
            (
                "cannot save a.example/b.js%3Fkey=secret: disk full",
                "cannot save a.example/b.js… disk full",
            ),
            (
                "cannot save a.example/b?key=secret: disk full",
                "cannot save a.example/b… disk full",
            ),
            (
                r"cannot read Z:\overrides\a.example\b.js%3Fkey=secret: denied",
                r"cannot read Z:\overrides\a.example\b.js… denied",
            ),
            (
                "https://a.example/login/https%3a%2f%2fb.example%2f%3fsecret\n",
                "https://a.example/login/https%3a%2f%2fb.example%2f…\n",
            ),
            (
                "refused blob:https://a.example/1-2#secret",
                "refused blob:https://a.example/1-2…",
            ),
            ("is that so? #1\n", "is that so? #1\n"),
        ] {
            assert_eq!(without_secrets(text), clean);
        }
    }

    #[test]
    fn the_last_log_is_kept_and_none_grows_for_ever() {
        let folder = tempfile::tempdir().unwrap();
        let read = |name: &str| fs::read_to_string(folder.path().join(name)).unwrap();
        let home = Some("/Users/alice".to_owned());
        for run in ["first\n", "second\n", "/Users/alice/a\n"] {
            let mut log = LogFile::create_in(folder.path()).unwrap();
            log.home = home.clone();
            log.make_writer().write_all(run.as_bytes()).unwrap();
        }
        assert!(read("pouch.log").starts_with(concat!("Pouch ", env!("CARGO_PKG_VERSION"))));
        assert!(read("pouch.log").ends_with("\n~/a\n"));
        assert!(read("pouch-before.log").ends_with("\nsecond\n"));

        let log = LogFile::create_in(folder.path()).unwrap();
        let line = "x".repeat(MAX_SIZE / 4);
        for _ in 0..5 {
            log.make_writer().write_all(line.as_bytes()).unwrap();
        }
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 2);
        assert!(read("pouch-before.log").len() <= MAX_SIZE);
        assert!(read("pouch.log").starts_with("Pouch ") && read("pouch.log").contains("xxx"));
    }
}
