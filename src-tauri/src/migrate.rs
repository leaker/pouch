//! Up to version 2.0.1, Pouch for Windows kept its files next to `pouch.exe`.
//! Now they are in `%APPDATA%\Pouch`. The first start after the upgrade copies
//! them there; the old ones stay where they are.

use std::fs;
use std::io;
use std::path::Path;

use tracing::warn;

use crate::bootstrap;

/// An empty file that says the old files have been copied.
const MARKER: &str = ".migrated-from-portable";

/// Copy the files of an old version that lie next to `pouch.exe`.
#[cfg(windows)]
pub(crate) fn migrate_legacy_windows_data() {
    use crate::util;
    if cfg!(debug_assertions) {
        return;
    }
    let old = util::windows_legacy_portable_dir();
    let new = util::windows_appdata_dir();
    let (Some(old), Some(new)) = (old, new) else {
        return;
    };
    match migrate(&old, &new) {
        Ok(false) => {}
        Ok(true) => tracing::info!(
            target: "hook",
            "[migrate] copied the files of an old version from {} to {}",
            old.display(),
            new.display()
        ),
        Err(e) => warn!(
            target: "hook",
            "[migrate] not everything in {} could be copied, the next start tries again: {e}",
            old.display()
        ),
    }
}

/// Copy the user's files from `old` to `new`, once; true if there were any.
fn migrate(old: &Path, new: &Path) -> io::Result<bool> {
    let marker = new.join(MARKER);
    let has = |name| old.join(name).exists();
    if old == new
        || marker.exists()
        || !(has("hook.conf.toml") || has("inject") || has("overrides"))
    {
        return Ok(false);
    }
    bootstrap::remove_untouched(new)?;
    for name in ["hook.conf.toml", "inject"] {
        copy(&old.join(name), &new.join(name))?;
    }
    // Among so many files there may be one that can never be copied, and that
    // must not cost time at every start.
    if let Err(e) = copy(&old.join("overrides"), &new.join("overrides")) {
        warn!(target: "hook", "[migrate] overrides/ is not complete: {e}");
    }
    fs::write(marker, "")?;
    Ok(true)
}

/// Copy a file or a folder, if it exists, without replacing anything. A failure
/// does not keep the other files of a folder from being copied.
fn copy(from: &Path, to: &Path) -> io::Result<()> {
    if from.is_dir() {
        fs::create_dir_all(to)?;
        let mut result = Ok(());
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            result = result.and(copy(&entry.path(), &to.join(entry.file_name())));
        }
        return result;
    }
    if !from.exists() || to.exists() {
        return Ok(());
    }
    // Pouch may be ended meanwhile, and half a file must not count as copied.
    let unfinished = to.with_file_name("copying.part");
    if let Some(folder) = to.parent() {
        fs::create_dir_all(folder)?;
    }
    fs::copy(from, &unfinished)?;
    fs::rename(unfinished, to)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The folder of an old version, and an empty place for the new one.
    fn folders() -> (tempfile::TempDir, tempfile::TempDir) {
        let old = tempfile::tempdir().unwrap();
        for (path, content) in [
            ("hook.conf.toml", "# mine"),
            ("inject/global.js", "// mine"),
            ("overrides/a.example/deep/b.js", "edited"),
            ("pouch.exe", "program"),
        ] {
            let path = old.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        (old, tempfile::tempdir().unwrap())
    }

    fn read(folder: &tempfile::TempDir, path: &str) -> String {
        fs::read_to_string(folder.path().join(path)).unwrap_or_default()
    }

    #[test]
    fn old_files_are_copied_once() {
        let (old, new) = folders();
        let root = new.path().join("Pouch");
        assert!(migrate(old.path(), &root).unwrap());
        assert_eq!(read(&new, "Pouch/hook.conf.toml"), "# mine");
        assert_eq!(read(&new, "Pouch/inject/global.js"), "// mine");
        assert_eq!(read(&new, "Pouch/overrides/a.example/deep/b.js"), "edited");
        assert!(!root.join("pouch.exe").exists());
        assert!(!root.join("copying.part").exists());
        assert_eq!(read(&old, "hook.conf.toml"), "# mine");

        // What the user deletes afterwards stays away.
        fs::remove_file(root.join("inject/global.js")).unwrap();
        assert!(!migrate(old.path(), &root).unwrap());
        assert!(!root.join("inject/global.js").exists());
    }

    #[test]
    fn nothing_the_user_has_changed_is_replaced() {
        let (old, new) = folders();
        fs::create_dir(new.path().join("inject")).unwrap();
        fs::write(new.path().join("inject/global.js"), "// newer").unwrap();
        assert!(migrate(old.path(), new.path()).unwrap());
        assert_eq!(read(&new, "inject/global.js"), "// newer");
        assert_eq!(read(&new, "hook.conf.toml"), "# mine");
    }

    #[test]
    fn a_program_without_old_files_leaves_nothing_behind() {
        let (old, new) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        assert!(!migrate(old.path(), new.path()).unwrap());
        assert_eq!(fs::read_dir(new.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_failure_is_tried_again_at_the_next_start() {
        let (old, new) = folders();
        // A file where a folder has to be.
        fs::write(new.path().join("inject"), "").unwrap();
        assert!(migrate(old.path(), new.path()).is_err());
        assert_eq!(read(&new, "hook.conf.toml"), "# mine");
        fs::remove_file(new.path().join("inject")).unwrap();
        assert!(migrate(old.path(), new.path()).unwrap());
        assert_eq!(read(&new, "inject/global.js"), "// mine");

        // The cache does not hold up the rest.
        let (old, new) = folders();
        fs::write(new.path().join("overrides"), "").unwrap();
        assert!(migrate(old.path(), new.path()).unwrap());
        assert!(!migrate(old.path(), new.path()).unwrap());
    }

    #[test]
    fn one_file_that_cannot_be_copied_does_not_hold_up_the_others() {
        let (old, new) = folders();
        for path in ["inject/a.js", "inject/site/x.js", "inject/z.js"] {
            let path = old.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "// mine").unwrap();
        }
        fs::create_dir(new.path().join("inject")).unwrap();
        fs::write(new.path().join("inject/site"), "").unwrap();
        assert!(migrate(old.path(), new.path()).is_err());
        assert_eq!(read(&new, "inject/a.js"), "// mine");
        assert_eq!(read(&new, "inject/z.js"), "// mine");
    }

    #[test]
    fn untouched_samples_make_room_for_old_files() {
        let (old, new) = folders();
        bootstrap::write_samples(new.path()).unwrap();
        assert!(migrate(old.path(), new.path()).unwrap());
        assert_eq!(read(&new, "hook.conf.toml"), "# mine");
        assert_eq!(read(&new, "inject/global.js"), "// mine");
    }
}
