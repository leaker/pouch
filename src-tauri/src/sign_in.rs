//! Asks for the user name and password of a site that wants them the HTTP way
//! (macOS). WebKit leaves the question to the app; without an answer the user
//! only gets to see the page for people who have not signed in. WebView2 asks
//! by itself.

use objc2::rc::Retained;
use objc2::MainThreadOnly;
use objc2_app_kit::{NSSecureTextField, NSTextField, NSView, NSWindow};
use objc2_foundation::{
    ns_string, NSPoint, NSRect, NSSize, NSURLAuthenticationChallenge,
    NSURLAuthenticationMethodHTTPBasic, NSURLAuthenticationMethodHTTPDigest, NSURLCredential,
    NSURLCredentialPersistence, NSURLProtectionSpace,
};

use crate::alert;

const FIELD: NSSize = NSSize::new(280.0, 24.0);
/// From the bottom of one field to that of the other.
const LINE: f64 = 32.0;

/// Whether the way to sign in is one that works in Pouch. The others, NTLM and
/// Kerberos, count for a connection, and the proxy uses its own.
pub(crate) fn is_possible(space: &NSURLProtectionSpace) -> bool {
    let method = space.authenticationMethod();
    // SAFETY: constants of Foundation.
    let methods = unsafe {
        [
            NSURLAuthenticationMethodHTTPBasic,
            NSURLAuthenticationMethodHTTPDigest,
        ]
    };
    methods.contains(&&*method)
}

/// Ask on `window`. The answer is `None` if the user cancels. WebKit remembers
/// the credential until Pouch quits.
pub(crate) fn ask(
    window: &NSWindow,
    challenge: &NSURLAuthenticationChallenge,
    answer: impl FnOnce(Option<Retained<NSURLCredential>>) + 'static,
) {
    let mtm = window.mtm();
    let space = challenge.protectionSpace();
    // macOS may have failed before without a word, with a Kerberos ticket.
    let tried = challenge
        .proposedCredential()
        .filter(|_| challenge.previousFailureCount() > 0);
    let alert = alert::new(
        mtm,
        &title(
            &space.host().to_string(),
            space.port(),
            &space.protocol().map(|p| p.to_string()).unwrap_or_default(),
        ),
        &message(tried.is_some(), space.receivesCredentialSecurely()),
        &["Sign In", "Cancel"],
    );
    alert::set_symbol(&alert, "key");

    let line = |number: f64| NSRect::new(NSPoint::new(0.0, number * LINE), FIELD);
    let name = NSTextField::initWithFrame(NSTextField::alloc(mtm), line(1.0));
    name.setPlaceholderString(Some(ns_string!("User name")));
    let password = NSSecureTextField::initWithFrame(NSSecureTextField::alloc(mtm), line(0.0));
    password.setPlaceholderString(Some(ns_string!("Password")));
    // SAFETY: the alert keeps both fields, one as long as the other.
    unsafe {
        name.setNextKeyView(Some(&password));
        password.setNextKeyView(Some(&name));
    }
    let size = NSSize::new(FIELD.width, LINE + FIELD.height);
    let fields = NSView::initWithFrame(NSView::alloc(mtm), NSRect::new(NSPoint::ZERO, size));
    fields.addSubview(&name);
    fields.addSubview(&password);
    alert.setAccessoryView(Some(&fields));

    // The name is rarely what was wrong.
    let known = tried.and_then(|tried| tried.user());
    let first = match known.filter(|known| !known.is_empty()) {
        Some(known) => {
            name.setStringValue(&known);
            &*password as &NSTextField
        }
        None => &name,
    };
    alert.window().setInitialFirstResponder(Some(first));

    alert::show_on(&alert, window, move |signed_in| {
        answer(signed_in.then(|| {
            NSURLCredential::credentialWithUser_password_persistence(
                &name.stringValue(),
                &password.stringValue(),
                NSURLCredentialPersistence::ForSession,
            )
        }));
    });
}

/// Who asks: a page can hold a frame of another site. The site's own words for
/// it (the "realm") are left out, because they could say anything.
fn title(host: &str, port: isize, scheme: &str) -> String {
    match (scheme, port) {
        ("http", 80) | ("https", 443) => format!("Sign in to {host}"),
        _ => format!("Sign in to {host}:{port}"),
    }
}

fn message(failed: bool, secure: bool) -> String {
    let first = if failed {
        "The user name or password is wrong."
    } else {
        "This site asks for a user name and password."
    };
    let warning = if secure {
        ""
    } else {
        " They will be sent unencrypted."
    };
    format!("{first}{warning}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_question_names_the_site() {
        assert_eq!(title("example.com", 443, "https"), "Sign in to example.com");
        assert_eq!(title("example.com", 80, "http"), "Sign in to example.com");
        assert_eq!(
            title("example.com", 443, "http"),
            "Sign in to example.com:443"
        );
        assert_eq!(title("nas", 8080, "http"), "Sign in to nas:8080");
    }

    #[test]
    fn the_question_says_what_the_user_should_know() {
        assert_eq!(
            message(false, true),
            "This site asks for a user name and password."
        );
        assert_eq!(
            message(true, false),
            "The user name or password is wrong. They will be sent unencrypted."
        );
    }
}
