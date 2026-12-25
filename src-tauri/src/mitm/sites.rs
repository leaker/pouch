//! The connections from the proxy to the sites.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use http::uri::{Authority, Scheme};
use http::{header, HeaderMap, HeaderValue, Method, Request, Response, Uri, Version};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::{Body as _, Bytes, Frame, Incoming, SizeHint};
use hyper_tls::HttpsConnector;
#[cfg(not(test))]
use hyper_util::client::legacy::connect::dns::GaiResolver as Resolver;
use hyper_util::client::legacy::connect::{capture_connection, Connected, HttpConnector};
use hyper_util::client::legacy::{Builder, Client, Error};
use hyper_util::rt::{TokioExecutor, TokioTimer};
use native_tls::{Certificate, TlsConnector};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tower_service::Service;

use super::network::Network;
#[cfg(test)]
use super::tests::Resolver;
use super::MitmError;

pub type Body = UnsyncBoxBody<Bytes, hyper::Error>;

/// Browsers accept headers of this size, hyper only a sixteenth of it.
pub const MAX_HEADERS: u32 = 256 * 1024;

/// Browsers open as many to a site at the same time. Some sites turn down more,
/// and Pouch passes the requests of a page on as fast as they come.
const MAX_CONNECTIONS: usize = 6;

type Connector = HttpsConnector<HttpConnector<Resolver>>;

pub fn empty() -> Body {
    Empty::new().map_err(|never| match never {}).boxed_unsync()
}

pub fn full(body: impl Into<Bytes>) -> Body {
    let body = Full::new(body.into());
    body.map_err(|never| match never {}).boxed_unsync()
}

/// Sends requests to the sites, over connections that stay open for the next
/// ones.
///
/// It uses the TLS of the system. That accepts what the keychain trusts, and
/// it still reaches old servers that rustls refuses.
pub struct Sites {
    tcp: HttpConnector<Resolver>,
    https: Connector,
    client: Builder,
    /// The open connections, and the network they belong to.
    pages: Mutex<(Network, Client<Connector, Body>)>,
    /// WebSockets only work over HTTP/1.1, so they do not offer HTTP/2.
    sockets: Client<Connector, Body>,
    turns: Mutex<HashMap<String, Arc<Semaphore>>>,
}

impl Sites {
    /// `roots` are trusted in addition to the keychain.
    pub fn new(roots: &[Certificate]) -> Result<Self, MitmError> {
        let mut tcp = HttpConnector::new_with_resolver(Resolver::new());
        tcp.enforce_http(false);
        tcp.set_nodelay(true);
        tcp.set_connect_timeout(Some(Duration::from_secs(30)));
        // Notice when the other end is gone.
        tcp.set_keepalive(Some(Duration::from_secs(30)));
        tcp.set_keepalive_interval(Some(Duration::from_secs(10)));
        tcp.set_keepalive_retries(Some(3));

        let connector = |protocols: &[&str]| {
            let mut tls = TlsConnector::builder();
            for root in roots {
                tls.add_root_certificate(root.clone());
            }
            let tls = tls.request_alpns(protocols).build();
            let tls = tls.map_err(|e| MitmError::Build(e.to_string()))?;
            Ok::<_, MitmError>(HttpsConnector::from((tcp.clone(), tls.into())))
        };
        let https = connector(&["h2", "http/1.1"])?;
        let mut client = Client::builder(TokioExecutor::new());
        client
            .timer(TokioTimer::new())
            .pool_timer(TokioTimer::new())
            .http1_title_case_headers(true)
            .http1_preserve_header_case(true)
            .http1_max_headers(1000)
            .http2_max_header_list_size(MAX_HEADERS)
            // Pages may leave some responses waiting, such as videos that do
            // not play. Those must not hold up everything else.
            .http2_initial_stream_window_size(6 * 1024 * 1024)
            .http2_initial_connection_window_size(256 * 1024 * 1024)
            .http2_keep_alive_interval(Duration::from_secs(20))
            .http2_keep_alive_timeout(Duration::from_secs(10))
            .http2_keep_alive_while_idle(true);
        Ok(Self {
            pages: Mutex::new((Network::now(), client.build(https.clone()))),
            sockets: client
                .clone()
                .pool_max_idle_per_host(0)
                .build(connector(&["http/1.1"])?),
            turns: Mutex::default(),
            tcp,
            https,
            client,
        })
    }

    pub async fn send(&self, req: Request<Body>) -> Result<Response<Answer>, Error> {
        let (mut parts, body) = req.into_parts();
        adapt(&mut parts);
        let repeatable = matches!(parts.method, Method::GET | Method::HEAD) && body.is_end_stream();
        let again = repeatable.then(|| parts.clone());
        let answer = self.ask(Request::from_parts(parts, body)).await;
        match (answer, again) {
            // The site may close a connection just when the next request goes
            // out, or give up on a few at once. Browsers simply try again.
            (Err(e), Some(parts)) if !e.is_connect() => {
                self.ask(Request::from_parts(parts, empty())).await
            }
            (answer, _) => answer,
        }
    }

    async fn ask(&self, mut req: Request<Body>) -> Result<Response<Answer>, Error> {
        let mut turn = self.turn(req.uri()).await;
        let mut connection = capture_connection(&mut req);
        let mut answer = self.pages().request(req);
        let early = tokio::select! {
            answer = &mut answer => Some(answer),
            connection = connection.wait_for_connection_metadata() => {
                // HTTP/2 has room for all requests on the same connection.
                if connection.as_ref().is_some_and(Connected::is_negotiated_h2) {
                    turn = None;
                }
                None
            }
        };
        let answer = match early {
            Some(answer) => answer,
            None => answer.await,
        };
        Ok(answer?.map(|body| Answer { body, _turn: turn }))
    }

    /// Wait until the site may get another connection.
    async fn turn(&self, uri: &Uri) -> Option<OwnedSemaphorePermit> {
        let site = format!("{:?} {:?}", uri.scheme(), uri.authority());
        let turns = {
            let mut turns = self.turns.lock().unwrap_or_else(PoisonError::into_inner);
            let turns = turns.entry(site);
            Arc::clone(turns.or_insert_with(|| Arc::new(Semaphore::new(MAX_CONNECTIONS))))
        };
        turns.acquire_owned().await.ok()
    }

    fn pages(&self) -> Client<Connector, Body> {
        let now = Network::now();
        let mut pages = self.pages.lock().unwrap_or_else(PoisonError::into_inner);
        if !now.is_same_as(&pages.0) {
            tracing::debug!(target: "hook", "[mitm] new connections for a new network");
            *pages = (now, self.client.build(self.https.clone()));
        }
        pages.1.clone()
    }

    /// Ask for a WebSocket. If the site agrees, the connection is the socket.
    pub async fn open_socket(&self, req: Request<Body>) -> Result<Response<Incoming>, Error> {
        let (mut parts, body) = req.into_parts();
        adapt(&mut parts);
        let req = Request::from_parts(parts, body);
        self.sockets.request(req).await
    }

    /// A bare connection to a site.
    pub async fn connect(
        &self,
        site: &Authority,
    ) -> Result<TcpStream, Box<dyn std::error::Error + Send + Sync>> {
        let uri = Uri::builder()
            .scheme(Scheme::HTTP)
            .authority(site.clone())
            .path_and_query("/")
            .build()?;
        Ok(self.tcp.clone().call(uri).await?.into_inner())
    }
}

/// What a site sends. Over HTTP/1.1 it has a connection to itself, and the next
/// request only gets that when this is gone.
pub struct Answer {
    body: Incoming,
    _turn: Option<OwnedSemaphorePermit>,
}

impl hyper::body::Body for Answer {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// Make a request fit for a connection that may speak another version of HTTP
/// than the web view does.
fn adapt(request: &mut http::request::Parts) {
    request.version = Version::HTTP_11;
    // The client derives it from the address.
    request.headers.remove(header::HOST);
    join_cookies(&mut request.headers);
}

/// HTTP/2 allows several `Cookie` lines, HTTP/1.1 does not.
fn join_cookies(headers: &mut HeaderMap) {
    let lines: Vec<_> = headers.get_all(header::COOKIE).iter().collect();
    if lines.len() > 1 {
        let joined = lines
            .iter()
            .map(|line| line.as_bytes())
            .collect::<Vec<_>>()
            .join(&b"; "[..]);
        if let Ok(cookies) = HeaderValue::from_bytes(&joined) {
            headers.insert(header::COOKIE, cookies);
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// Laptops go to sleep, move to another Wi-Fi, connect to a VPN.
    #[tokio::test]
    async fn a_new_network_needs_new_connections() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for connection in 1..10 {
                let (mut stream, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let answer =
                        format!("HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n{connection}");
                    let mut request = [0; 1000];
                    while stream
                        .read(&mut request)
                        .await
                        .is_ok_and(|length| length > 0)
                    {
                        stream.write_all(answer.as_bytes()).await.unwrap();
                    }
                });
            }
        });

        let sites = Sites::new(&[]).unwrap();
        let connection = async || {
            let request = Request::get(format!("http://site.test:{port}/"));
            let answer = sites.send(request.body(empty()).unwrap()).await.unwrap();
            answer.into_body().collect().await.unwrap().to_bytes()
        };
        assert_eq!(connection().await, "1");
        assert_eq!(connection().await, "1");
        sites.pages.lock().unwrap().0 = Network::elsewhere();
        assert_eq!(connection().await, "2");
        assert_eq!(connection().await, "2");
    }
}
