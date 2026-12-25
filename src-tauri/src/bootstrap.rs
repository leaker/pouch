//! What a new user starts with: a commented `hook.conf.toml` and two example
//! scripts in `inject/`. They are part of the program, so that even a bare
//! `pouch.exe` has them.

use std::fs;
use std::io;
use std::path::Path;

use tracing::{info, warn};

use crate::util::{self, UserDataKind};

/// A path in the user's folder and the content of the file.
type Sample = (&'static str, &'static str);

const CONFIG: Sample = ("hook.conf.toml", include_str!("../../hook.conf.toml"));
const SCRIPTS: [Sample; 2] = [
    ("inject/global.js", include_str!("../../inject/global.js")),
    (
        "inject/www.leelib.com/leelib.js",
        include_str!("../../inject/www.leelib.com/leelib.js"),
    ),
];

/// Write the samples when Pouch starts for the first time. A development build
/// uses the originals in the repository.
pub(crate) fn bootstrap_user_dir() {
    if cfg!(debug_assertions) {
        return;
    }
    let config = util::user_data_path(UserDataKind::Config);
    let Some(folder) = config.as_deref().and_then(Path::parent) else {
        return;
    };
    match write_samples(folder) {
        Ok(0) => {}
        Ok(n) => info!(target: "hook", "[bootstrap] {n} samples are in {}", folder.display()),
        Err(e) => warn!(target: "hook", "[bootstrap] no samples in {}: {e}", folder.display()),
    }
}

/// Write the samples if there is no `hook.conf.toml`, and return how many. The
/// scripts are left out if there is an `inject/` already, even an empty one.
pub(crate) fn write_samples(folder: &Path) -> io::Result<usize> {
    if folder.join(CONFIG.0).try_exists()? {
        return Ok(0);
    }
    let mut samples = vec![CONFIG];
    if !folder.join("inject").try_exists()? {
        samples.extend(SCRIPTS);
    }
    for (path, content) in &samples {
        let path = folder.join(path);
        fs::create_dir_all(path.parent().unwrap_or(folder))?;
        fs::write(path, content)?;
    }
    Ok(samples.len())
}

/// Remove the samples that nobody has changed, to make room for the user's own
/// files.
#[cfg(any(windows, test))]
pub(crate) fn remove_untouched(folder: &Path) -> io::Result<()> {
    for (path, content) in SCRIPTS.iter().chain([&CONFIG]) {
        let path = folder.join(path);
        if fs::read_to_string(&path).is_ok_and(|text| text == *content) {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_start_writes_the_samples() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().join("Pouch");
        assert_eq!(write_samples(&root).unwrap(), 3);
        for (path, content) in SCRIPTS.iter().chain([&CONFIG]) {
            assert_eq!(fs::read_to_string(root.join(path)).unwrap(), *content);
        }
    }

    #[test]
    fn later_starts_leave_the_users_files_alone() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        write_samples(root).unwrap();
        fs::write(root.join("hook.conf.toml"), "# mine").unwrap();
        fs::remove_dir_all(root.join("inject")).unwrap();
        assert_eq!(write_samples(root).unwrap(), 0);
        assert!(!root.join("inject").exists());

        // Whoever deletes the configuration to get a new one keeps the scripts.
        fs::remove_file(root.join("hook.conf.toml")).unwrap();
        fs::create_dir(root.join("inject")).unwrap();
        assert_eq!(write_samples(root).unwrap(), 1);
        assert!(!root.join(SCRIPTS[0].0).exists());
    }

    #[test]
    fn only_untouched_samples_make_room() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        write_samples(root).unwrap();
        let mine = root.join(SCRIPTS[0].0);
        fs::write(&mine, "// mine").unwrap();
        remove_untouched(root).unwrap();
        assert!(!root.join(CONFIG.0).exists());
        assert!(!root.join(SCRIPTS[1].0).exists());
        assert_eq!(fs::read_to_string(mine).unwrap(), "// mine");
    }
}
