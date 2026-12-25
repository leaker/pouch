//! What happens to the requests of the web views.
//!
//! - `policy` has the rules for what a file answers and what is saved.
//! - `ignore_filter` has the addresses that the user excluded.
//! - `renewal` knows when the user wants everything anew.
//! - `platform` connects them to the web view on Windows. On macOS the proxy
//!   does that; see `crate::mitm`.

pub mod ignore_filter;
pub mod platform;
pub mod policy;
pub mod renewal;

use tauri::AppHandle;

/// Tell the user that the web views load everything from the sites, because
/// `error` keeps Pouch from looking at the requests.
pub(crate) async fn tell_disconnected(app: &AppHandle, error: &str) {
    let message = format!(
        "Pages open as their sites made them: Pouch does not use the files in \"overrides\" and \
         saves none. Your scripts run as usual.\n\n{error}\n\nStart Pouch again. If this comes \
         back, please report it with the file logs/pouch.log from Pouch's folder."
    );
    crate::ask_to_open_folder(app, "Your edited files are not in use", &message).await;
}
