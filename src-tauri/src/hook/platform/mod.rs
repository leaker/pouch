//! How requests are intercepted on Windows: by a handler that every web view
//! gets. macOS needs nothing here, because there all traffic goes through a
//! proxy (`crate::mitm`).

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub(crate) use windows::intercept_requests;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
compile_error!("pouch only supports macOS and Windows");
