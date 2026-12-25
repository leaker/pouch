//! What the proxy does with the requests of the web views: a file from
//! `overrides/` answers, or the site does and a copy is saved. The rules for
//! that are in [`policy`].

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use http::{header, HeaderMap, HeaderValue, Request, Response, StatusCode};
use http_body_util::BodyExt;
use hudsucker::{Body, HttpContext, HttpHandler, RequestOrResponse};
use tracing::{debug, info, warn};

use super::is_learned_passthrough;
use crate::cache_store::{Cache, Metadata};
use crate::hook::policy;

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

/// hudsucker clones it for every request, and passes the request and then its
/// response to the same clone.
#[derive(Clone)]
pub struct PouchHandler {
    cache: Cache,
    /// The request that the site is answering, if Pouch has a say in it.
    sent: Option<Sent>,
}

#[derive(Clone)]
struct Sent {
    request: policy::Request,
    url: String,
    at: Instant,
}

impl PouchHandler {
    pub fn new(cache: Cache) -> Self {
        Self { cache, sent: None }
    }
}

impl HttpHandler for PouchHandler {
    /// `false` passes the connection on as it is. Sites that insist on their
    /// own certificate need that; see [`super::LearnerLayer`].
    async fn should_intercept_connect(&mut self, _: &HttpContext, req: &Request<Body>) -> bool {
        let Some(host) = req.uri().authority() else {
            return true;
        };
        let passed_on = is_learned_passthrough(host.as_str());
        if passed_on {
            debug!(target: "hook", "[mitm] not intercepted: {host}");
        }
        !passed_on
    }

    async fn handle_request(&mut self, _: &HttpContext, req: Request<Body>) -> RequestOrResponse {
        let url = req.uri().to_string();
        let Some(request) = policy::Request::new(req.method(), &url, req.headers()) else {
            return req.into();
        };
        let (cache, asked) = (self.cache.clone(), request.clone());
        let answer = tokio::task::spawn_blocking(move || {
            let file = asked.find(&cache)?;
            Some(asked.answer(file))
        });
        if let Ok(Some(answer)) = answer.await {
            if *LOG_HITS {
                info!(target: "hook", "[mitm] HIT {url}");
            }
            return answer.map(Body::from).into();
        }
        self.sent = Some(Sent {
            request,
            url,
            at: Instant::now(),
        });
        req.into()
    }

    async fn handle_response(
        &mut self,
        _: &HttpContext,
        mut res: Response<Body>,
    ) -> Response<Body> {
        let Some(Sent { request, url, at }) = self.sent.take() else {
            return res;
        };
        if at.elapsed() > *SLOW {
            warn!(target: "hook", "[mitm] {} ms until the answer from {url}", at.elapsed().as_millis());
        }
        let kept = request.keep(res.status(), res.headers());
        ask_again_next_time(res.headers_mut(), kept.is_ok());
        match kept {
            Ok(metadata) => self.save(res, request, metadata).await,
            Err(reason) => {
                debug!(target: "hook", "not saved ({reason}): {url}");
                res
            }
        }
    }
}

impl PouchHandler {
    /// Save a copy of the response, which itself goes on unchanged.
    async fn save(
        &self,
        res: Response<Body>,
        request: policy::Request,
        metadata: Metadata,
    ) -> Response<Body> {
        let (parts, body) = res.into_parts();
        let body = match body.collect().await {
            Ok(body) => body.to_bytes(),
            Err(e) => {
                warn!(target: "hook", "[mitm] broke off ({e}): {}", metadata.original_url);
                let mut gateway_error = Response::new(Body::empty());
                *gateway_error.status_mut() = StatusCode::BAD_GATEWAY;
                return gateway_error;
            }
        };
        let copy = Response::from_parts(parts.clone(), Body::from(body.clone()));
        match decoded(copy).await {
            Ok(copy) => {
                let cache = self.cache.clone();
                tokio::task::spawn_blocking(move || request.save(&cache, &copy, metadata));
            }
            Err(e) => {
                warn!(target: "hook", "not saved (cannot decode, {e}): {}", metadata.original_url);
            }
        }
        Response::from_parts(parts, Body::from(body))
    }
}

/// The body without its `Content-Encoding`.
async fn decoded(res: Response<Body>) -> Result<hudsucker::hyper::body::Bytes, hudsucker::Error> {
    let body = hudsucker::decode_response(res)?.into_body();
    Ok(body.collect().await?.to_bytes())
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
