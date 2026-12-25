//! Where the files of the user are, how to print a path, and what time it is.

use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The files and folders that belong to the user.
#[derive(Debug, Clone, Copy)]
pub(crate) enum UserDataKind {
    /// The user's scripts.
    Inject,
    /// The files that Pouch saves and the user edits.
    Overrides,
    /// The config file.
    Config,
    /// What Pouch writes about itself.
    Logs,
}

impl UserDataKind {
    fn name(self) -> &'static str {
        match self {
            UserDataKind::Inject => "inject",
            UserDataKind::Overrides => "overrides",
            UserDataKind::Config => "hook.conf.toml",
            UserDataKind::Logs => "logs",
        }
    }
}

/// `~/Library/Application Support/Pouch`.
#[cfg(target_os = "macos")]
pub(crate) fn macos_app_support_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Application Support/Pouch"))
}

/// macOS only: the app that Pouch runs from. A development build is none.
#[cfg(target_os = "macos")]
pub(crate) fn macos_app_bundle() -> Option<PathBuf> {
    bundle_of(&std::env::current_exe().ok()?)
}

/// `Pouch.app` for `Pouch.app/Contents/MacOS/pouch`.
#[cfg(target_os = "macos")]
fn bundle_of(program: &Path) -> Option<PathBuf> {
    let bundle = program.ancestors().nth(3)?;
    (bundle.extension()? == "app").then(|| bundle.to_owned())
}

/// `%APPDATA%\Pouch`. An update by Scoop replaces the folder of the program, but
/// not this one.
#[cfg(target_os = "windows")]
pub(crate) fn windows_appdata_dir() -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    Some(PathBuf::from(appdata).join("Pouch"))
}

/// The folder of `pouch.exe`, where version 2.0 kept the files of the user.
#[cfg(target_os = "windows")]
pub(crate) fn windows_legacy_portable_dir() -> Option<PathBuf> {
    let program = std::env::current_exe().ok()?;
    program.parent().map(PathBuf::from)
}

/// Open the folder with `hook.conf.toml`, `inject/` and `overrides/` in Finder
/// or Explorer, for the user to edit them.
pub(crate) fn reveal_pouch_folder() -> std::io::Result<()> {
    let config = user_data_path(UserDataKind::Config);
    let folder = config
        .as_deref()
        .and_then(Path::parent)
        .ok_or(std::io::ErrorKind::NotFound)?;
    std::fs::create_dir_all(folder)?;
    open::that_detached(folder)
}

/// Where `kind` belongs, whether it is there or not.
///
/// A development build uses the files in the repository, so that it cannot
/// change those of the installed Pouch. In a session without a home folder,
/// the folder of the program has to do.
pub(crate) fn user_data_path(kind: UserDataKind) -> Option<PathBuf> {
    if cfg!(debug_assertions) {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        return Some(manifest_dir.join("..").join(kind.name()));
    }
    #[cfg(target_os = "macos")]
    let folder = macos_app_support_dir();
    #[cfg(target_os = "windows")]
    let folder = windows_appdata_dir();
    let folder = folder.or_else(|| std::env::current_exe().ok()?.parent().map(PathBuf::from))?;
    Some(folder.join(kind.name()))
}

/// The time in seconds since 1970, for the storage.
pub(crate) fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs())
}

/// `lines` for a message box, which must not grow off the screen.
pub(crate) fn list(lines: &[String]) -> String {
    const SHOWN: usize = 5;
    if lines.len() <= SHOWN {
        return lines.join("\n\n");
    }
    let (shown, more) = lines.split_at(SHOWN - 1);
    format!("{}\n\nAnd {} more.", shown.join("\n\n"), more.len())
}

/// `p` the way it reads best in the log: absolute, without `.` and `..`. The
/// file system is not asked, so `p` need not exist, and links keep their names.
pub(crate) fn pretty_path(p: &Path) -> PathBuf {
    let absolute = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(p))
            .unwrap_or_else(|_| p.to_path_buf())
    };
    lexical_normalize(&absolute)
}

/// Collapse `.` and `..` segments without touching the filesystem.
///
/// Cross-platform safe: `Component::Prefix` (Windows drive letter / UNC) and
/// `Component::RootDir` are pushed verbatim and never popped past. A `..` at
/// the start of a *relative* path is preserved (no anchor to resolve it
/// against); a `..` against an absolute root is dropped (matching Go's
/// `path/filepath.Clean`).
fn lexical_normalize(p: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    // Tracks whether the last pushed component is a real path segment we are
    // allowed to pop. Prefix/RootDir/leading `..` are anchors and must NOT
    // disappear when a later `..` is processed.
    let mut popped_segments: usize = 0;
    let mut has_root = false;

    for comp in p.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => {
                result.push(comp.as_os_str());
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if popped_segments > 0 {
                    // We have a real segment to drop.
                    result.pop();
                    popped_segments -= 1;
                } else if !has_root {
                    // Relative path with no segment to pop — preserve `..`
                    // because we have no anchor to resolve it against.
                    result.push("..");
                }
                // If has_root and no segments to pop: this is `/..`; per
                // POSIX `..` of `/` is `/`, so silently drop the `..`.
            }
            Component::Normal(seg) => {
                result.push(seg);
                popped_segments += 1;
            }
        }
    }
    if result.as_os_str().is_empty() {
        result.push(".");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn a_long_list_is_cut() {
        let shown = |count: usize| list(&(1..=count).map(|i| i.to_string()).collect::<Vec<_>>());
        assert_eq!(shown(1), "1");
        assert_eq!(shown(5), "1\n\n2\n\n3\n\n4\n\n5");
        assert_eq!(shown(40), "1\n\n2\n\n3\n\n4\n\nAnd 36 more.");
    }

    #[test]
    fn collapses_parent_in_middle() {
        assert_eq!(
            lexical_normalize(Path::new("/a/b/../c")),
            PathBuf::from("/a/c")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn collapses_trailing_parent() {
        assert_eq!(
            lexical_normalize(Path::new("/a/b/c/..")),
            PathBuf::from("/a/b")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn drops_current_dir_segments() {
        assert_eq!(
            lexical_normalize(Path::new("/a/./b")),
            PathBuf::from("/a/b")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn preserves_leading_parent_in_relative() {
        // Relative paths whose `..` escapes the start must keep the `..` —
        // we have no anchor to resolve them against at lexical level.
        assert_eq!(
            lexical_normalize(Path::new("../foo")),
            PathBuf::from("../foo")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn collapses_real_world_inject_path() {
        // The exact shape the user reported: src-tauri/.. cancels out.
        assert_eq!(
            lexical_normalize(Path::new("/Users/x/pouch/src-tauri/../inject/global.js")),
            PathBuf::from("/Users/x/pouch/inject/global.js")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn cannot_pop_past_root() {
        // `..` against `/` stays at `/` (matches `path/filepath.Clean`).
        assert_eq!(lexical_normalize(Path::new("/..")), PathBuf::from("/"));
        assert_eq!(lexical_normalize(Path::new("/../..")), PathBuf::from("/"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn empty_input_becomes_dot() {
        assert_eq!(lexical_normalize(Path::new("")), PathBuf::from("."));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn relative_parent_after_segment_pops_segment_only() {
        // `a/b/../../c` should collapse to `c`, NOT to `../c`.
        assert_eq!(
            lexical_normalize(Path::new("a/b/../../c")),
            PathBuf::from("c")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn relative_parent_then_segment_then_parent() {
        // `../a/..` keeps the leading `..` (no anchor) and folds the inner pair.
        assert_eq!(lexical_normalize(Path::new("../a/..")), PathBuf::from(".."));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pretty_path_is_absolute_for_relative_input() {
        let cwd = std::env::current_dir().expect("cwd");
        let pretty = pretty_path(Path::new("inject/global.js"));
        // Either the cwd-joined absolute (happy path) or the original input
        // (current_dir() fail path); never an intermediate state.
        let expected = lexical_normalize(&cwd.join("inject/global.js"));
        assert_eq!(pretty, expected);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn a_development_build_uses_the_files_in_the_repository() {
        let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for (kind, name) in [
            (UserDataKind::Inject, "inject"),
            (UserDataKind::Overrides, "overrides"),
            (UserDataKind::Config, "hook.conf.toml"),
        ] {
            assert_eq!(user_data_path(kind), Some(repository.join(name)));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn only_an_app_has_a_bundle() {
        let app = Path::new("/Applications/Pouch 2.app");
        let program = app.join("Contents/MacOS/pouch");
        assert_eq!(bundle_of(&program).as_deref(), Some(app));
        assert_eq!(bundle_of(Path::new("/repo/target/release/pouch")), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_app_support_dir_is_in_the_home_folder() {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap();
        assert_eq!(
            macos_app_support_dir(),
            Some(home.join("Library/Application Support/Pouch"))
        );
    }
}
