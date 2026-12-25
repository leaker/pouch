//! What happens to the requests of the web views.
//!
//! - `policy` has the rules for what a file answers and what is saved.
//! - `ignore_filter` has the addresses that the user excluded.
//! - `platform` connects both to the web view on Windows. On macOS the proxy
//!   does that; see `crate::mitm`.

pub mod ignore_filter;
pub mod platform;
pub mod policy;
