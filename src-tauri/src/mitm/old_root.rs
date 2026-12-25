//! The root certificate that versions up to 2.1.3 had this Mac trust. Whoever
//! has got hold of its key can pose as any website to any program.

use std::process::Command;

use tauri::async_runtime::spawn_blocking;
use tauri::AppHandle;
use tracing::{info, warn};

use super::BoxError;
use crate::{dialog, storage, util};

const NAME: &str = "Pouch Root CA";

/// The storage has the time of the last "Not Now" under this key.
const KEPT: &str = "old_certificate_kept";

/// How long that is good for, in seconds. The certificate does no harm as long
/// as nobody has a copy of its key.
const PAUSE: u64 = 7 * 24 * 60 * 60;

/// Delete the key, and the certificate if the user agrees.
pub async fn remove(app: AppHandle) {
    // An older Pouch still needs it while a new one is being developed.
    if cfg!(debug_assertions) {
        return;
    }
    let Some(folder) = util::macos_app_support_dir().map(|folder| folder.join("ca")) else {
        return;
    };
    if !folder.exists() {
        return;
    }
    let _ = std::fs::remove_file(folder.join("pouch-ca.key"));
    let since = |kept| util::now().checked_sub(kept);
    let kept = storage::get(KEPT).and_then(since);
    if kept.is_some_and(|seconds| seconds < PAUSE) {
        return;
    }
    match remove_certificate(&app).await {
        Ok(true) => {
            let _ = std::fs::remove_dir_all(folder);
            info!(target: "hook", "[mitm] the old root certificate is gone");
        }
        Ok(false) => storage::set(KEPT, &util::now()),
        Err(e) => {
            warn!(target: "hook", "[mitm] the old root certificate is still there: {e}");
            let message = format!(
                "{e}\n\nPouch will ask again the next time it starts. You can also delete \
                 \u{201c}{NAME}\u{201d} in Keychain Access."
            );
            dialog::tell(&app, "The old certificate is still there", &message).await;
        }
    }
}

/// Returns false if the user wants to keep it for now.
async fn remove_certificate(app: &AppHandle) -> Result<bool, BoxError> {
    let found = security(&["find-certificate", "-a", "-Z", "-c", NAME]).await?;
    let found = hashes(&found);
    if found.is_empty() {
        return Ok(true);
    }
    let agreed = dialog::ask(
        app,
        "Remove the old Pouch certificate?",
        "Earlier versions of Pouch made your Mac trust a certificate of their own. This version \
         works without it, and once it is gone, nobody can use it to imitate websites.\n\n\
         macOS will ask for your password.",
        "Remove",
        "Not Now",
    );
    if !agreed.await {
        return Ok(false);
    }
    for hash in found {
        // `-t` is for the settings that make the Mac trust it.
        security(&["delete-certificate", "-t", "-Z", hash]).await?;
    }
    Ok(true)
}

/// Let the tool of the system work on the user's keychain.
async fn security(arguments: &[&str]) -> Result<String, BoxError> {
    let home = std::env::home_dir().ok_or("no home folder")?;
    let mut command = Command::new("security");
    command
        .args(arguments)
        .arg(home.join("Library/Keychains/login.keychain-db"));
    let output = spawn_blocking(move || command.output()).await??;
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_owned();
    if output.status.success() {
        Ok(text(&output.stdout))
    } else {
        Err(text(&output.stderr).into())
    }
}

/// The SHA-1 hashes in the output of `security find-certificate -Z`.
fn hashes(found: &str) -> Vec<&str> {
    found
        .lines()
        .filter_map(|line| line.strip_prefix("SHA-1 hash: "))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_are_found() {
        let found = "\
SHA-256 hash: 6D0D1F2E
SHA-1 hash: 0A1B2C3D
keychain: \"/Users/alice/Library/Keychains/login.keychain-db\"
    \"labl\"<blob>=\"Pouch Root CA\"
SHA-256 hash: 11223344
SHA-1 hash: 4E5F6071
";
        assert_eq!(hashes(found), ["0A1B2C3D", "4E5F6071"]);
        assert!(hashes("").is_empty());
    }
}
