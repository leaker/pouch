//! What WebKit asks before it goes on with a request (macOS):
//!
//! - whether it may talk to a server whose certificate nobody vouches for. That
//!   is how the web views get to accept the proxy, and nothing else on this Mac
//!   has to.
//! - who the user is, for a site that wants to know. See [`crate::sign_in`].

use block2::Block;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{class, msg_send};
use objc2_foundation::{
    NSURLAuthenticationChallenge, NSURLCredential, NSURLSessionAuthChallengeDisposition,
};
use objc2_security::{SecCertificate, SecTrust};
use objc2_web_kit::WKWebView;

use crate::{mitm, sign_in};

pub(crate) type Answer = Block<dyn Fn(NSURLSessionAuthChallengeDisposition, *mut NSURLCredential)>;

/// `webView:didReceiveAuthenticationChallenge:completionHandler:`
pub(crate) extern "C-unwind" fn from_page(
    _: &AnyObject,
    _: Sel,
    view: &WKWebView,
    challenge: &NSURLAuthenticationChallenge,
    done: &Answer,
) {
    answer(challenge, Some(view), done);
}

/// `view` is where the request comes from.
pub(crate) fn answer(
    challenge: &NSURLAuthenticationChallenge,
    view: Option<&WKWebView>,
    done: &Answer,
) {
    let space = challenge.protectionSpace();
    // SAFETY: a plain getter.
    let trust: Option<&SecTrust> = unsafe { msg_send![&space, serverTrust] };
    if let Some(trust) = trust {
        // SAFETY: the method takes a `SecTrust` and returns a credential.
        let credential: Option<Retained<NSURLCredential>> = is_proxy(trust)
            .then(|| unsafe { msg_send![class!(NSURLCredential), credentialForTrust: trust] });
        return go_on(done, credential.as_deref());
    }
    if !sign_in::is_possible(&space) {
        // The site may offer another way.
        return done.call((
            NSURLSessionAuthChallengeDisposition::RejectProtectionSpace,
            std::ptr::null_mut(),
        ));
    }
    let Some(window) = view.and_then(|view| view.window()) else {
        return go_on(done, None);
    };
    let done = done.copy();
    sign_in::ask(&window, challenge, move |credential| {
        go_on(&done, credential.as_deref());
    });
}

/// Go on with the request. Without a credential macOS refuses a certificate
/// that it does not know, and shows what a site has for people who do not sign
/// in.
fn go_on(done: &Answer, credential: Option<&NSURLCredential>) {
    match credential {
        Some(credential) => done.call((
            NSURLSessionAuthChallengeDisposition::UseCredential,
            std::ptr::from_ref(credential).cast_mut(),
        )),
        None => done.call((
            NSURLSessionAuthChallengeDisposition::PerformDefaultHandling,
            std::ptr::null_mut(),
        )),
    }
}

/// Whether the server shows the certificate of the proxy. TLS makes sure that
/// it has the key to it, too.
fn is_proxy(trust: &SecTrust) -> bool {
    // SAFETY: the array holds certificates, and nobody changes the data.
    unsafe {
        let first = trust
            .certificate_chain()
            .and_then(|chain| chain.cast_unchecked::<SecCertificate>().get(0));
        first.is_some_and(|certificate| {
            mitm::is_own_certificate(certificate.data().as_bytes_unchecked())
        })
    }
}
