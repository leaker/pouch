//! What the proxy does with the requests of the web views: a file from
//! `overrides/` answers, or the site does and a copy is saved. The rules for
//! that are in [`policy`].

use std::error::Error;
use std::io;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use http::{header, HeaderMap, HeaderValue, Request, Response, StatusCode, Uri};
use http_body_util::BodyExt;
use hyper::body::{Body as _, Incoming};
use hyper_util::client::legacy as client;
use hyper_util::rt::TokioIo;
use tokio::sync::Semaphore;
use tokio_rustls::rustls;
use tracing::{debug, info, warn};

use super::copy::{self, Copied};
use super::proxy::{describe, Proxy};
use super::sites::{self, Answer, Body};
use crate::cache_store::{Cache, Metadata};
use crate::failed_page;
use crate::hook::{policy, renewal};
use crate::logging::TRAFFIC;

/// Lists every request that a file answered.
static LOG_HITS: LazyLock<bool> = LazyLock::new(|| {
    std::env::var("POUCH_MITM_LOG_HITS")
        .is_ok_and(|value| matches!(&*value.trim().to_lowercase(), "1" | "true" | "yes" | "on"))
});

/// Requests that take longer are worth a warning.
static SLOW: LazyLock<Duration> = LazyLock::new(|| {
    let milliseconds = std::env::var("POUCH_MITM_SLOW_MS")
        .ok()
        .and_then(|value| value.trim().parse().ok());
    Duration::from_millis(milliseconds.unwrap_or(1000))
});

/// Unpacking and writing files is hard work, and some pages load hundreds.
static SAVING: Semaphore = Semaphore::const_new(4);

impl Proxy {
    pub(super) async fn answer(self: Arc<Self>, mut req: Request<Incoming>) -> Response<Body> {
        if req.headers().contains_key(header::UPGRADE) {
            return self.open_socket(req).await;
        }
        renewal::complete(req.headers_mut());
        let url = req.uri().to_string();
        let request = policy::Request::new(req.method(), &url, req.headers());
        let mut outdated = None;
        if let Some(request) = &request {
            let (cache, asked) = (self.cache.clone(), request.clone());
            let found = tokio::task::spawn_blocking(move || {
                let found = asked.look_up(&cache)?;
                Some(if found.is_outdated {
                    Err((asked, found.file))
                } else {
                    Ok(asked.answer(found.file))
                })
            });
            match found.await {
                Ok(Some(Ok(answer))) => {
                    if *LOG_HITS {
                        info!(target: TRAFFIC, "[mitm] HIT {url}");
                    }
                    return answer.map(sites::full);
                }
                Ok(Some(Err(copy))) => outdated = Some(copy),
                _ => {}
            }
        }

        let (uri, is_page) = (req.uri().clone(), policy::is_page(req.headers()));
        let asks_for_newer = outdated.as_ref().is_some_and(|(_, copy)| {
            policy::Request::ask_for_newer(req.headers_mut(), &copy.metadata)
        });
        let sent = Instant::now();
        let res = self.sites.send(req.map(BodyExt::boxed_unsync)).await;
        let mut res = match (res, outdated) {
            (Ok(mut res), Some((request, copy)))
                if asks_for_newer && res.status() == StatusCode::NOT_MODIFIED =>
            {
                let (cache, asked) = (self.cache.clone(), request.clone());
                let mut answer = request.answer(copy);
                for cookie in res.headers().get_all(header::SET_COOKIE) {
                    answer
                        .headers_mut()
                        .append(header::SET_COOKIE, cookie.clone());
                }
                let headers = std::mem::take(res.headers_mut());
                tokio::task::spawn_blocking(move || asked.confirm(&cache, &headers));
                return answer.map(sites::full);
            }
            (Ok(res), _) => res,
            (Err(e), Some((request, copy))) => {
                warn!(target: "hook", "[mitm] no answer, so the copy has to do: {url}: {}", describe(&e));
                return request.answer(copy).map(sites::full);
            }
            (Err(e), None) => return failed(&uri, &e, is_page),
        };
        if is_page && says_nothing(&res) {
            return unexplained(&uri, res.headers(), res.status());
        }
        if sent.elapsed() > *SLOW {
            warn!(target: TRAFFIC, "[mitm] {} ms until the answer from {url}", sent.elapsed().as_millis());
        }
        let Some(request) = request else {
            return res.map(BodyExt::boxed_unsync);
        };
        let kept = request.keep(res.status(), res.headers());
        ask_again_next_time(res.headers_mut(), kept.is_ok());
        match kept {
            Ok(metadata) => save_a_copy(res, self.cache.clone(), request, metadata),
            Err(reason) => {
                debug!(target: "hook", "not saved ({reason}): {url}");
                res.map(BodyExt::boxed_unsync)
            }
        }
    }

    /// Connect a WebSocket to its site. From then on Pouch only passes on the
    /// bytes, so it does not matter what the two ends agree on.
    async fn open_socket(&self, mut req: Request<Incoming>) -> Response<Body> {
        let url = req.uri().clone();
        let page_end = hyper::upgrade::on(&mut req);
        let mut res = match self.sites.open_socket(req.map(BodyExt::boxed_unsync)).await {
            Ok(res) => res,
            Err(e) => return failed(&url, &e, false),
        };
        if res.status() == StatusCode::SWITCHING_PROTOCOLS {
            let site_end = hyper::upgrade::on(&mut res);
            tokio::spawn(async move {
                let (page, site) = match tokio::try_join!(page_end, site_end) {
                    Ok(ends) => ends,
                    Err(e) => {
                        debug!(target: "hook", "[mitm] no WebSocket to {url}: {e}");
                        return;
                    }
                };
                let (mut page, mut site) = (TokioIo::new(page), TokioIo::new(site));
                if let Err(e) = tokio::io::copy_bidirectional(&mut page, &mut site).await {
                    debug!(target: "hook", "[mitm] lost the WebSocket to {url}: {e}");
                }
            });
        }
        res.map(BodyExt::boxed_unsync)
    }
}

fn failed(url: &Uri, error: &client::Error, is_page: bool) -> Response<Body> {
    let details = describe(error);
    warn!(target: "hook", "[mitm] no answer from {url}: {details}");
    let mut response = if is_page {
        page(url, &reason(url, error), &details)
    } else {
        Response::new(sites::empty())
    };
    *response.status_mut() = StatusCode::BAD_GATEWAY;
    response
}

/// An error for which the site sent no page. The window would stay empty.
fn says_nothing(res: &Response<Answer>) -> bool {
    let is_error = res.status().is_client_error() || res.status().is_server_error();
    is_error && (res.body().is_end_stream() || res.body().size_hint().exact() == Some(0))
}

fn unexplained(url: &Uri, headers: &HeaderMap, status: StatusCode) -> Response<Body> {
    let site = url.authority().map_or("The site", |site| site.as_str());
    let reason = format!("{site} answered with an error and did not say more.");
    let mut response = page(url, &reason, &status.to_string());
    *response.status_mut() = status;
    // The rest was for the page that is not there. These go on working.
    for name in [header::SET_COOKIE, header::WWW_AUTHENTICATE] {
        for value in headers.get_all(&name) {
            response.headers_mut().append(&name, value.clone());
        }
    }
    response
}

/// A page of Pouch's own.
fn page(url: &Uri, reason: &str, details: &str) -> Response<Body> {
    let html = failed_page::html(&url.to_string(), reason, details);
    let mut response = Response::new(sites::full(html));
    let headers = response.headers_mut();
    let html = HeaderValue::from_static("text/html; charset=utf-8");
    headers.insert(header::CONTENT_TYPE, html);
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// What an error means, for people who do not know the technology.
fn reason(url: &Uri, error: &client::Error) -> String {
    let site = url.authority().map_or("The site", |site| site.as_str());
    if !error.is_connect() {
        return format!("{site} closed the connection without an answer.");
    }
    let mut cause = error.source();
    while let Some(error) = cause {
        let io = error.downcast_ref::<io::Error>();
        let rustls = io.and_then(|e| e.get_ref()?.downcast_ref::<rustls::Error>());
        if error.is::<native_tls::Error>() || rustls.is_some() {
            return format!(
                "Pouch could not make a secure connection to {site}. Its certificate may be out \
                 of date, made for another name, or from someone this Mac does not trust."
            );
        }
        // Looking up a name is the only thing that fails without an error code.
        if io.is_some_and(|e| e.raw_os_error().is_none() && e.kind() != io::ErrorKind::TimedOut) {
            return format!(
                "There is no site called {site}, or this Mac is not connected to the internet."
            );
        }
        cause = error.source();
    }
    format!("{site} does not answer.")
}

/// Pass a response on as it comes in, and save it once it is complete.
fn save_a_copy(
    res: Response<Answer>,
    cache: Cache,
    request: policy::Request,
    metadata: Metadata,
) -> Response<Body> {
    let encoding = copy::encoding(res.headers());
    let done = move |copy: Result<Vec<u8>, &'static str>| match copy {
        Ok(body) => {
            tokio::spawn(async move {
                let _turn = SAVING.acquire().await;
                let saving = tokio::task::spawn_blocking(move || {
                    match copy::unpack(body, &encoding, policy::MAX_BODY) {
                        Ok(file) => request.save(&cache, &file, metadata),
                        Err(e) => {
                            let url = &metadata.original_url;
                            warn!(target: "hook", "not saved (cannot unpack {encoding}, {e}): {url}");
                        }
                    }
                });
                let _ = saving.await;
            });
        }
        Err(reason) => {
            debug!(target: "hook", "not saved ({reason}): {}", metadata.original_url);
        }
    };
    res.map(|body| Copied::new(body, done).boxed_unsync())
}

/// Have WebKit ask each time instead of using its own cache.
///
/// That cache comes before the proxy. While it holds a file, the user could
/// change, add or delete the one in `overrides/` and see no difference.
fn ask_again_next_time(headers: &mut HeaderMap, saved: bool) {
    if !policy::has_directive(headers, "no-store") {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
    if saved {
        // Next time the file answers, so a version of the site's is no use.
        // Without one WebKit does not store the response a second time.
        headers.remove(header::ETAG);
        headers.remove(header::LAST_MODIFIED);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webkit_asks_again_each_time() {
        let after = |cache_control: &str, saved: bool| {
            let mut headers = HeaderMap::new();
            headers.insert(header::CACHE_CONTROL, cache_control.parse().unwrap());
            headers.insert(header::ETAG, HeaderValue::from_static("\"1\""));
            headers.insert(header::LAST_MODIFIED, HeaderValue::from_static("today"));
            ask_again_next_time(&mut headers, saved);
            let cache_control = headers[header::CACHE_CONTROL].to_str().unwrap().to_owned();
            let versions = headers.contains_key(header::ETAG) as usize
                + headers.contains_key(header::LAST_MODIFIED) as usize;
            (cache_control, versions)
        };
        assert_eq!(after("max-age=60, immutable", true), ("no-cache".into(), 0));
        // The site may answer the next request with "not modified".
        assert_eq!(after("private, max-age=60", false), ("no-cache".into(), 2));
        assert_eq!(
            after("private, no-store", false),
            ("private, no-store".into(), 2)
        );
    }
}
