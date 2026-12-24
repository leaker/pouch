//! macOS root CA trust detection + automated install via the `security` CLI.
//!
//! Phase 2b: on launch we check whether the persistent Pouch CA is trusted by
//! the user's keychain for SSL. If not, we put up a native NSAlert explaining
//! what's about to happen and (on user consent) shell out to
//! `security add-trusted-cert -k <login keychain> <ca.pem>`. The `security`
//! invocation triggers Apple's standard "allow modifying the keychain" /
//! authorization dialog — which is non-bypassable by design — so the only UX
//! we control is the explanatory NSAlert before it.
//!
//! macOS-only: this whole module is gated by the `#[cfg(target_os = "macos")]
//! mod mitm` declaration in `lib.rs`; no extra inner cfg is needed.

use std::path::Path;
use std::process::Command;

use objc2_foundation::MainThreadMarker;

use crate::alert;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustState {
    Trusted,
    NotTrusted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserChoice {
    Install,
    Cancel,
}

/// Check whether `ca_pem_path` is trusted by macOS for SSL. Shells out to
/// `security verify-cert -c <pem> -p ssl`; exit 0 == trusted, anything else
/// (including spawn failure) is treated as not trusted so the install path
/// runs and surfaces the real error.
pub fn check_trust(ca_pem_path: &Path) -> TrustState {
    let Some(p) = ca_pem_path.to_str() else {
        return TrustState::NotTrusted;
    };
    let output = Command::new("security")
        .args(["verify-cert", "-c", p, "-p", "ssl"])
        .output();
    match output {
        Ok(out) if out.status.success() => TrustState::Trusted,
        _ => TrustState::NotTrusted,
    }
}

/// Install the CA into the user's login keychain via
/// `security add-trusted-cert -k <login> <pem>`. macOS will prompt the user
/// for their password; the call is synchronous and blocks until the OS
/// dialog resolves (success or cancel). User-cancel surfaces here as a
/// non-zero exit code and is reported back to the caller via `Err`.
pub fn install_to_login_keychain(ca_pem_path: &Path) -> Result<(), String> {
    let home = std::env::var("HOME").map_err(|e| format!("HOME unset: {e}"))?;
    let login_keychain = format!("{home}/Library/Keychains/login.keychain-db");
    let pem = ca_pem_path.to_str().ok_or("CA path not utf8")?;

    let output = Command::new("security")
        .args(["add-trusted-cert", "-k", &login_keychain, pem])
        .output()
        .map_err(|e| format!("spawn security: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "security exit {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    Ok(())
}

/// Explain the certificate and ask for consent. The system asks for the
/// password itself.
pub fn show_install_prompt() -> UserChoice {
    // `setup` runs on the main thread, so this always succeeds.
    let Some(mtm) = MainThreadMarker::new() else {
        return UserChoice::Cancel;
    };
    let alert = alert::new(
        mtm,
        "Install Pouch Root Certificate",
        "Pouch needs to install a self-signed root certificate into your \
         login keychain. This is required to intercept HTTPS traffic for \
         caching and script injection. The certificate is only used by \
         Pouch on this machine and you can remove it any time from \
         Keychain Access.\n\n\
         You will be asked for your macOS password by the system.",
        &["Install Now", "Cancel and Quit"],
    );
    alert::set_symbol(&alert, "lock.shield");
    if alert::run(&alert) {
        UserChoice::Install
    } else {
        UserChoice::Cancel
    }
}

/// Say why Pouch is about to close instead of vanishing without a word: the
/// certificate was declined or could not be installed.
pub fn show_quit_explanation(reason: &str) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let message = format!(
        "Pouch requires a trusted root certificate to intercept HTTPS \
         traffic. It will now exit. Relaunch Pouch to try again.\n\n\
         Detail: {reason}"
    );
    alert::run(&alert::new(mtm, "Pouch cannot start", &message, &["Quit"]));
}
