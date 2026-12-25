//! What WebKit asks before it goes on with a request (macOS): whether it may
//! talk to a server whose certificate nobody vouches for. That is how the web
//! views get to accept the proxy, and nothing else on this Mac has to.

use block2::Block;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{class, msg_send};
use objc2_foundation::{
    NSURLAuthenticationChallenge, NSURLCredential, NSURLSessionAuthChallengeDisposition,
};
use objc2_security::{SecCertificate, SecTrust};

use crate::mitm;

pub(crate) type Answer = Block<dyn Fn(NSURLSessionAuthChallengeDisposition, *mut NSURLCredential)>;

/// `webView:didReceiveAuthenticationChallenge:completionHandler:`
pub(crate) extern "C-unwind" fn from_page(
    _: &AnyObject,
    _: Sel,
    _: &AnyObject,
    challenge: &NSURLAuthenticationChallenge,
    done: &Answer,
) {
    answer(challenge, done);
}

pub(crate) fn answer(challenge: &NSURLAuthenticationChallenge, done: &Answer) {
    let space = challenge.protectionSpace();
    // SAFETY: a plain getter. It is null unless this is about a certificate.
    let trust: Option<&SecTrust> = unsafe { msg_send![&space, serverTrust] };
    if let Some(trust) = trust.filter(|trust| is_proxy(trust)) {
        // SAFETY: the method takes a `SecTrust` and returns a credential.
        let credential: Retained<NSURLCredential> =
            unsafe { msg_send![class!(NSURLCredential), credentialForTrust: trust] };
        done.call((
            NSURLSessionAuthChallengeDisposition::UseCredential,
            Retained::as_ptr(&credential).cast_mut(),
        ));
    } else {
        done.call((
            NSURLSessionAuthChallengeDisposition::PerformDefaultHandling,
            std::ptr::null_mut(),
        ));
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
