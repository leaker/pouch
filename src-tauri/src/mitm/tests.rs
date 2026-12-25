//! The whole way from a page to a site and back, over real connections.

use std::convert::Infallible;
use std::future::{ready, Future, Ready};
use std::iter::{once, Once};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use http::{header, HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::{Body as _, Bytes, Frame, Incoming};
use hyper::client::conn::{http1, http2};
use hyper::service::service_fn;
use hyper_util::client::legacy::connect::dns::Name;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Notify};
use tokio::time::timeout;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::{self, aws_lc_rs};
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use tokio_rustls::rustls::version::TLS13;
use tokio_rustls::rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error, ServerConfig, SignatureScheme,
    SupportedProtocolVersion, ALL_VERSIONS,
};
use tokio_rustls::{client, server, TlsAcceptor, TlsConnector};
use tower_service::Service;

use super::identity::Identity;
use super::proxy::Proxy;
use super::sites::{empty, full, Body, Sites};
use crate::cache_store::{Cache, Stored};
use crate::hook::policy;

/// Every name belongs to this computer, except those that end with `.invalid`.
#[derive(Clone)]
pub struct Resolver;

impl Resolver {
    pub fn new() -> Self {
        Self
    }
}

impl Service<Name> for Resolver {
    type Response = Once<SocketAddr>;
    type Error = std::io::Error;
    type Future = Ready<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, name: Name) -> Self::Future {
        ready(if name.as_str().ends_with(".invalid") {
            Err(std::io::Error::other("no such name"))
        } else {
            Ok(once(SocketAddr::from(([127, 0, 0, 1], 0))))
        })
    }
}

static ONLY_TLS_1_3: &[&SupportedProtocolVersion] = &[&TLS13];

/// Someone who vouches for sites that call themselves site.test.
struct Root {
    certificate: CertificateDer<'static>,
    site: CertificateDer<'static>,
    key: Vec<u8>,
    /// The versions of TLS that they speak.
    versions: &'static [&'static SupportedProtocolVersion],
}

impl Root {
    fn new() -> Self {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let key = KeyPair::generate().unwrap();
        let certificate = params.self_signed(&key).unwrap().into();
        let root = Issuer::new(params, key);

        let mut params = CertificateParams::new(["site.test".to_string()]).unwrap();
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        // macOS trusts none that are valid for more than 825 days.
        let day = Duration::from_secs(60 * 60 * 24);
        params.not_before = (SystemTime::now() - day).into();
        params.not_after = (SystemTime::now() + day).into();
        let key = KeyPair::generate().unwrap();
        Self {
            certificate,
            site: params.signed_by(&key, &root).unwrap().into(),
            key: key.serialize_der(),
            versions: ALL_VERSIONS,
        }
    }

    /// Start a site at a port of its own.
    async fn site<F, A>(&self, protocols: &[&str], talk: F) -> u16
    where
        F: Fn(server::TlsStream<TcpStream>) -> A + Send + Sync + 'static,
        A: Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let key = PrivatePkcs8KeyDer::from(self.key.clone());
        let crypto = Arc::new(aws_lc_rs::default_provider());
        let mut config = ServerConfig::builder_with_provider(crypto)
            .with_protocol_versions(self.versions)
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![self.site.clone()], key.into())
            .unwrap();
        config.alpn_protocols = protocols
            .iter()
            .map(|name| name.as_bytes().into())
            .collect();
        let tls = TlsAcceptor::from(Arc::new(config));
        let talk = Arc::new(talk);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (tls, talk) = (tls.clone(), Arc::clone(&talk));
                tokio::spawn(async move {
                    if let Ok(stream) = tls.accept(stream).await {
                        talk(stream).await;
                    }
                });
            }
        });
        port
    }

    /// Start a site that answers requests.
    async fn answering<F, A>(&self, protocols: &[&str], answer: F) -> u16
    where
        F: Fn(Request<Incoming>) -> A + Clone + Send + Sync + 'static,
        A: Future<Output = Response<Body>> + Send + 'static,
    {
        let talk = move |stream| serve(stream, answer.clone());
        self.site(protocols, talk).await
    }
}

async fn serve<S, F, A>(stream: S, answer: F)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    F: Fn(Request<Incoming>) -> A + Send + Sync + 'static,
    A: Future<Output = Response<Body>> + Send + 'static,
{
    let mut server = auto::Builder::new(TokioExecutor::new());
    server.http1().max_headers(1000);
    server.http2().max_header_list_size(256 * 1024);
    let service = service_fn(|req| {
        let answer = answer(req);
        async move { Ok::<_, Infallible>(answer.await) }
    });
    let _ = server.serve_connection(TokioIo::new(stream), service).await;
}

/// Accepts this certificate and no other, like the web views.
#[derive(Debug)]
struct Only(CertificateDer<'static>);

impl ServerCertVerifier for Only {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        if *certificate == self.0 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(CertificateError::UnknownIssuer.into())
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let algorithms = aws_lc_rs::default_provider().signature_verification_algorithms;
        crypto::verify_tls12_signature(message, certificate, signature, &algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let algorithms = aws_lc_rs::default_provider().signature_verification_algorithms;
        crypto::verify_tls13_signature(message, certificate, signature, &algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        let algorithms = aws_lc_rs::default_provider().signature_verification_algorithms;
        algorithms.supported_schemes()
    }
}

/// A running proxy, a folder for its files, and what a page needs to use it.
struct World {
    proxy: SocketAddr,
    certificate: CertificateDer<'static>,
    cache: Cache,
    _folder: TempDir,
    theirs: Root,
}

impl World {
    async fn new() -> Self {
        let _ = tracing_subscriber::fmt()
            .with_test_writer()
            .with_env_filter("hook=warn")
            .try_init();
        let theirs = Root::new();
        let folder = tempfile::tempdir().unwrap();
        let cache = Cache::at(folder.path());
        let root = native_tls::Certificate::from_der(&theirs.certificate).unwrap();
        let sites = Sites::new(&[root]).unwrap();
        let identity = Identity::new().unwrap();
        let proxy = Arc::new(Proxy::new(&identity, sites, cache.clone()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(proxy.run(listener));
        Self {
            proxy: address,
            certificate: identity.certificate,
            cache,
            _folder: folder,
            theirs,
        }
    }

    async fn tunnel(&self, site: &str) -> TcpStream {
        let mut stream = TcpStream::connect(self.proxy).await.unwrap();
        let request = format!("CONNECT {site} HTTP/1.1\r\nHost: {site}\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let answer = read_head(&mut stream).await;
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
        stream
    }

    /// Connect to a site as a page would.
    async fn secure_tunnel(&self, site: &str, protocol: &str) -> client::TlsStream<TcpStream> {
        let crypto = Arc::new(aws_lc_rs::default_provider());
        let mut config = ClientConfig::builder_with_provider(crypto)
            .with_safe_default_protocol_versions()
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Only(self.certificate.clone())))
            .with_no_client_auth();
        config.alpn_protocols = vec![protocol.into()];
        let name = site.rsplit_once(':').unwrap().0.to_string();
        let name = ServerName::try_from(name).unwrap();
        let stream = self.tunnel(site).await;
        let connector = TlsConnector::from(Arc::new(config));
        connector.connect(name, stream).await.unwrap()
    }

    async fn page(&self, site: &str, protocol: &str) -> Page {
        let stream = self.secure_tunnel(site, protocol).await;
        assert_eq!(
            stream.get_ref().1.alpn_protocol(),
            Some(protocol.as_bytes())
        );
        let stream = TokioIo::new(stream);
        let connection = if protocol == "h2" {
            let mut client = http2::Builder::new(TokioExecutor::new());
            client.max_header_list_size(256 * 1024);
            let (requests, connection) = client.handshake(stream).await.unwrap();
            tokio::spawn(connection);
            Connection::Http2(requests)
        } else {
            let mut client = http1::Builder::new();
            client.max_headers(1000);
            let (requests, connection) = client.handshake(stream).await.unwrap();
            tokio::spawn(connection);
            Connection::Http1(requests)
        };
        Page {
            connection,
            site: site.to_string(),
        }
    }

    /// Without TLS.
    async fn plain_page(&self, site: &str) -> Page {
        let stream = TokioIo::new(self.tunnel(site).await);
        let (requests, connection) = http1::handshake(stream).await.unwrap();
        tokio::spawn(connection);
        Page {
            connection: Connection::Http1(requests),
            site: site.to_string(),
        }
    }

    /// The file for a URL, as soon as it is there.
    async fn saved(&self, url: &str) -> Stored {
        let request = policy::Request::new(&Method::GET, url, &HeaderMap::new()).unwrap();
        for _ in 0..500 {
            if let Some(stored) = request.find(&self.cache) {
                return stored;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{url} was not saved");
    }
}

/// A connection of a web view.
struct Page {
    connection: Connection,
    site: String,
}

enum Connection {
    Http1(http1::SendRequest<Body>),
    Http2(http2::SendRequest<Body>),
}

impl Page {
    async fn send(&mut self, mut req: Request<Body>) -> Response<Incoming> {
        let path = req.uri().path_and_query().unwrap().to_string();
        let answer = match &mut self.connection {
            Connection::Http1(requests) => {
                let site = self.site.parse().unwrap();
                req.headers_mut().insert(header::HOST, site);
                requests.ready().await.unwrap();
                requests.send_request(req).await
            }
            Connection::Http2(requests) => {
                *req.uri_mut() = format!("https://{}{path}", self.site).parse().unwrap();
                requests.ready().await.unwrap();
                requests.send_request(req).await
            }
        };
        answer.unwrap()
    }

    async fn get(&mut self, path: &str) -> (StatusCode, Bytes) {
        let answer = self.send(get(path)).await;
        let status = answer.status();
        (
            status,
            answer.into_body().collect().await.unwrap().to_bytes(),
        )
    }
}

fn get(path: &str) -> Request<Body> {
    Request::get(path).body(empty()).unwrap()
}

/// Everything up to the empty line.
async fn read_head(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.unwrap());
    }
    String::from_utf8(head).unwrap()
}

/// No test may hang, that is one of the things they are about.
async fn within<T>(seconds: u64, work: impl Future<Output = T>) -> T {
    let result = timeout(Duration::from_secs(seconds), work).await;
    result.expect("took too long")
}

#[tokio::test]
async fn a_copy_is_saved_and_answers_next_time() {
    let world = World::new().await;
    let asked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&asked);
    let port = world
        .theirs
        .answering(&["h2"], move |req| {
            let turn = count.fetch_add(1, Ordering::Relaxed);
            async move {
                Response::builder()
                    .header(header::CONTENT_TYPE, "text/javascript")
                    .header(header::ETAG, "\"1\"")
                    .body(full(format!("{} {turn}", req.uri().path())))
                    .unwrap()
            }
        })
        .await;
    within(20, async {
        for protocol in ["h2", "http/1.1"] {
            let mut page = world.page(&format!("site.test:{port}"), protocol).await;
            let path = format!("/{}.js", protocol.replace('/', "-"));
            let before = asked.load(Ordering::Relaxed);
            let first = page.send(get(&path)).await;
            assert_eq!(first.headers()[header::CACHE_CONTROL], "no-cache");
            assert!(!first.headers().contains_key(header::ETAG));
            let first = first.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(first, format!("{path} {before}"));

            let url = format!("https://site.test:{port}{path}");
            let stored = world.saved(&url).await;
            assert_eq!(stored.body, first);
            assert_eq!(stored.metadata.original_url, url);
            assert_eq!(page.get(&path).await, (StatusCode::OK, first));
            assert_eq!(asked.load(Ordering::Relaxed), before + 1);
        }
    })
    .await;
}

#[tokio::test]
async fn pieces_arrive_as_they_come() {
    let world = World::new().await;
    let go_on = Arc::new(Notify::new());
    let wait = Arc::clone(&go_on);
    let port = world
        .theirs
        .answering(&["h2"], move |_| {
            let wait = Arc::clone(&wait);
            async move {
                let (pieces, body) = mpsc::unbounded_channel();
                tokio::spawn(async move {
                    pieces.send("one ").unwrap();
                    wait.notified().await;
                    pieces.send("two").unwrap();
                });
                Response::new(Pieces(body).boxed_unsync())
            }
        })
        .await;
    within(20, async {
        for (path, protocol) in [("/2", "h2"), ("/1", "http/1.1")] {
            let mut page = world.page(&format!("site.test:{port}"), protocol).await;
            let mut body = page.send(get(path)).await.into_body();
            let first = body.frame().await.unwrap().unwrap();
            assert_eq!(first.data_ref().unwrap(), "one ");
            go_on.notify_one();
            assert_eq!(body.collect().await.unwrap().to_bytes(), "two");
            let url = format!("https://site.test:{port}{path}");
            assert_eq!(world.saved(&url).await.body, b"one two");
        }
    })
    .await;
}

/// A body of unknown length.
struct Pieces(mpsc::UnboundedReceiver<&'static str>);

impl hyper::body::Body for Pieces {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let piece = self.0.poll_recv(cx);
        piece.map(|piece| piece.map(|text| Ok(Frame::data(Bytes::from(text)))))
    }
}

#[tokio::test]
async fn long_headers_get_through() {
    let world = World::new().await;
    for protocol in ["h2", "http/1.1"] {
        let port = world
            .theirs
            .answering(&[protocol], |req| async move {
                let cookies = req.headers()[header::COOKIE].len();
                let lines = req.headers().keys().filter(|name| *name != header::HOST);
                let mut res = Response::builder();
                for line in 0..150 {
                    res = res.header(format!("x-line-{line}"), "x".repeat(500));
                }
                let seen = format!("{cookies} {}", lines.count());
                res.body(full(seen)).unwrap()
            })
            .await;
        within(20, async {
            let mut page = world.page(&format!("site.test:{port}"), protocol).await;
            let mut req = get("/");
            let headers = req.headers_mut();
            headers.insert(header::COOKIE, "c".repeat(60_000).parse().unwrap());
            for line in 0..150 {
                let name = header::HeaderName::try_from(format!("x-line-{line}")).unwrap();
                headers.insert(name, "y".parse().unwrap());
            }
            let answer = page.send(req).await;
            assert_eq!(answer.status(), StatusCode::OK);
            assert_eq!(answer.headers()["x-line-149"].len(), 500);
            let body = answer.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(body, "60000 151");
        })
        .await;
    }
}

/// Pages put a line for every cookie into a request over HTTP/2, and servers
/// that speak HTTP/1.1 only read the first.
#[tokio::test]
async fn uploads_and_cookies_arrive_whole() {
    let world = World::new().await;
    let port = world
        .theirs
        .answering(&["h2"], |req| async move {
            let cookies = req.headers()[header::COOKIE].clone();
            assert_eq!(req.headers().get_all(header::COOKIE).iter().count(), 1);
            let length = req.headers()[header::CONTENT_LENGTH].clone();
            let body = req.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(length, body.len().to_string());
            assert!(body.iter().all(|byte| *byte == 7));
            let mut res = Response::new(full(body.len().to_string()));
            res.headers_mut().insert("x-cookies", cookies);
            res
        })
        .await;
    within(20, async {
        for protocol in ["h2", "http/1.1"] {
            let mut page = world.page(&format!("site.test:{port}"), protocol).await;
            let body = Bytes::from(vec![7; 5_000_000]);
            let req = Request::post("/upload")
                .header(header::COOKIE, "a=1")
                .header(header::COOKIE, "b=2")
                .header(header::CONTENT_LENGTH, body.len())
                .body(full(body))
                .unwrap();
            let answer = page.send(req).await;
            assert_eq!(answer.headers()["x-cookies"], "a=1; b=2");
            let body = answer.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(body, "5000000");
        }
    })
    .await;
}

/// Servers close idle connections, sometimes just when a request goes out.
#[tokio::test]
async fn a_closed_connection_does_not_show() {
    let world = World::new().await;
    let port = world
        .theirs
        .site(&["http/1.1"], |mut stream| async move {
            read_head(&mut stream).await;
            let answer = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
            stream.write_all(answer.as_bytes()).await.unwrap();
            // The next one gets no answer.
            let _ = stream.read_u8().await;
        })
        .await;
    within(20, async {
        let mut page = world.page(&format!("site.test:{port}"), "h2").await;
        for turn in 0..20 {
            let answer = page.get(&format!("/{turn}")).await;
            assert_eq!(answer, (StatusCode::OK, Bytes::from("ok")), "{turn}");
        }
    })
    .await;
}

/// A page asks for everything at once, and some sites turn down more
/// connections than browsers open.
#[tokio::test]
async fn six_connections_at_most() {
    let world = World::new().await;
    for protocol in ["http/1.1", "h2"] {
        let busy = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let peak = Arc::clone(&most);
        let port = world
            .theirs
            .answering(&[protocol], move |_| {
                let busy = Arc::clone(&busy);
                most.fetch_max(busy.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
                let (pieces, body) = mpsc::unbounded_channel();
                tokio::spawn(async move {
                    pieces.send("sl").unwrap();
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    busy.fetch_sub(1, Ordering::Relaxed);
                    pieces.send("ow").unwrap();
                });
                ready(Response::new(Pieces(body).boxed_unsync()))
            })
            .await;
        let site = format!("site.test:{port}");
        let Connection::Http2(requests) = world.page(&site, "h2").await.connection else {
            unreachable!()
        };
        within(20, async {
            let answers = (0..30).map(|number| {
                let mut requests = requests.clone();
                let request = get(&format!("https://{site}/{number}"));
                tokio::spawn(async move {
                    let answer = requests.send_request(request).await.unwrap();
                    answer.into_body().collect().await.unwrap().to_bytes()
                })
            });
            for answer in answers.collect::<Vec<_>>() {
                assert_eq!(answer.await.unwrap(), "slow");
            }
        })
        .await;
        let peak = peak.load(Ordering::Relaxed);
        // HTTP/2 takes them all over the same connection.
        assert!(
            if protocol == "h2" {
                peak > 6
            } else {
                peak == 6
            },
            "{peak}"
        );
    }
}

/// Pages that show several videos leave most of them waiting.
#[tokio::test]
async fn waiting_responses_hold_up_nothing() {
    let world = World::new().await;
    let port = world
        .theirs
        .answering(&["h2"], |req| async move {
            let length = if req.uri().path() == "/small" {
                10
            } else {
                20_000_000
            };
            let res = Response::builder().header(header::CACHE_CONTROL, "no-store");
            res.body(full(vec![1; length])).unwrap()
        })
        .await;
    within(30, async {
        let site = format!("site.test:{port}");
        let mut waiting = Vec::new();
        for _ in 0..8 {
            let mut page = world.page(&site, "h2").await;
            waiting.push((page.send(get("/video")).await, page));
        }
        // Until all of them are stuck.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut page = world.page(&site, "h2").await;
        assert_eq!(page.get("/small").await.1.len(), 10);
        for (video, _page) in waiting {
            let body = video.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(body.len(), 20_000_000);
        }
    })
    .await;
}

#[tokio::test]
async fn websockets_are_up_to_page_and_site() {
    let world = World::new().await;
    let port = world
        .theirs
        .site(&["http/1.1"], |mut stream| async move {
            let request = read_head(&mut stream).await;
            if request.starts_with("GET /refused ") {
                let answer = "HTTP/1.1 403 Forbidden\r\nContent-Length: 2\r\n\r\nno";
                stream.write_all(answer.as_bytes()).await.unwrap();
                return;
            }
            assert!(request.contains("\r\nSec-WebSocket-Extensions: permessage-deflate\r\n"));
            assert!(request.contains("\r\nSec-WebSocket-Protocol: a, b\r\n"));
            assert_eq!(request.to_lowercase().matches("\r\nhost: ").count(), 1);
            // Some servers do not wait before they send the first message.
            let answer = "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\n\
                 Upgrade: websocket\r\nSec-WebSocket-Protocol: b\r\n\r\nhello ";
            stream.write_all(answer.as_bytes()).await.unwrap();
            let (mut from, mut to) = tokio::io::split(stream);
            let _ = tokio::io::copy(&mut (&mut from).take(5), &mut to).await;
        })
        .await;
    let site = format!("site.test:{port}");
    let request = |path: &str| {
        format!(
            "GET {path} HTTP/1.1\r\nHost: {site}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
             Sec-WebSocket-Key: a\r\nSec-WebSocket-Protocol: a, b\r\n\
             Sec-WebSocket-Extensions: permessage-deflate\r\n\r\n"
        )
    };
    within(20, async {
        let mut socket = world.secure_tunnel(&site, "http/1.1").await;
        socket.write_all(request("/chat").as_bytes()).await.unwrap();
        let answer = read_head(&mut socket).await;
        assert!(answer.starts_with("HTTP/1.1 101 "), "{answer}");
        assert!(
            answer.contains("\r\nSec-WebSocket-Protocol: b\r\n"),
            "{answer}"
        );
        socket.write_all(b"world").await.unwrap();
        // The site hangs up after that, and so does the proxy.
        let mut messages = Vec::new();
        let _ = socket.read_to_end(&mut messages).await;
        assert_eq!(messages, b"hello world");

        let mut socket = world.secure_tunnel(&site, "http/1.1").await;
        socket
            .write_all(request("/refused").as_bytes())
            .await
            .unwrap();
        let answer = read_head(&mut socket).await;
        assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
    })
    .await;
}

/// The TLS of the system does not speak it.
#[tokio::test]
async fn sites_may_insist_on_tls_1_3() {
    let mut world = World::new().await;
    world.theirs.versions = ONLY_TLS_1_3;
    for (protocol, expected) in [("h2", "HTTP/2.0 data"), ("http/1.1", "HTTP/1.1 data")] {
        let answer = |req: Request<Incoming>| async move {
            let version = req.version();
            let body = req.into_body().collect().await.unwrap().to_bytes();
            let body = str::from_utf8(&body).unwrap();
            Response::new(full(format!("{version:?} {body}")))
        };
        let port = world.theirs.answering(&[protocol], answer).await;
        within(20, async {
            let mut page = world.page(&format!("site.test:{port}"), "h2").await;
            let answer = page.send(Request::post("/").body(full("data")).unwrap());
            let answer = answer.await.into_body().collect().await.unwrap();
            assert_eq!(answer.to_bytes(), expected);
        })
        .await;
    }
}

/// Nobody but the real site may answer, no matter which TLS talks to it.
#[tokio::test]
async fn certificates_have_to_be_right() {
    let world = World::new().await;
    let mut nobody = Root::new();
    for versions in [ALL_VERSIONS, ONLY_TLS_1_3] {
        nobody.versions = versions;
        let answer = |_| async { Response::new(full("answer")) };
        let unknown = nobody.answering(&["h2"], answer).await;
        let known = world.theirs.answering(&["h2"], answer).await;
        for (site, status) in [
            (format!("site.test:{unknown}"), StatusCode::BAD_GATEWAY),
            (format!("other.test:{known}"), StatusCode::BAD_GATEWAY),
            (format!("site.test:{known}"), StatusCode::OK),
        ] {
            let mut page = within(20, world.page(&site, "h2")).await;
            assert_eq!(within(20, page.get("/")).await.0, status, "{site}");
        }
    }
}

/// Web views use the same connection for all kinds of requests.
#[tokio::test]
async fn files_answer_after_other_requests() {
    let world = World::new().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve(stream, |req| async move {
                Response::new(full(format!("{} from the site", req.method())))
            }));
        }
    });
    within(20, async {
        for (turn, method) in ["OPTIONS", "POST", "GET"].into_iter().enumerate() {
            let mut page = world.plain_page(&format!("site.test:{port}")).await;
            let first = Request::builder().method(method).uri("/api");
            let first = page.send(first.body(empty()).unwrap()).await;
            let first = first.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(first, format!("{method} from the site"));

            let path = format!("/{turn}.js");
            let key = format!("http://site.test:{port}{path}");
            let file = policy::Request::new(&Method::GET, &key, &HeaderMap::new()).unwrap();
            let metadata = file.keep(StatusCode::OK, &HeaderMap::new()).unwrap();
            file.save(&world.cache, b"from the file", metadata);
            assert_eq!(page.get(&path).await.1, "from the file");
        }
    })
    .await;
}

#[tokio::test]
async fn a_page_says_why_it_does_not_load() {
    let world = World::new().await;
    let mut strangers = Root::new();
    strangers.versions = ONLY_TLS_1_3;
    let stranger = strangers.answering(&["h2"], |_| async { Response::new(empty()) });
    let stranger = stranger.await;
    // It answers TLS with nonsense, and nothing at all to what is shorter.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let odd = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            if stream.read_u8().await.is_ok_and(|first| first == 0x16) {
                let _ = stream.write_all(&[b'?'; 100]).await;
            }
        }
    });

    // Nothing listens on port 1.
    for (address, reason, details) in [
        (
            "https://127.0.0.1:1",
            "127.0.0.1:1 does not answer.",
            "refused",
        ),
        (
            "https://a.invalid:443",
            "There is no site called a.invalid",
            "no such name",
        ),
        // Of the two attempts, the one that got further has more to say.
        (
            &format!("https://site.test:{stranger}"),
            "secure connection",
            "invalid peer certificate",
        ),
        (
            &format!("https://site.test:{odd}"),
            "secure connection",
            "client error (Connect): ",
        ),
        (
            &format!("http://site.test:{odd}"),
            "without an answer.",
            "client error (SendRequest): ",
        ),
    ] {
        let mut page = match address.split_once("://").unwrap() {
            ("https", site) => within(20, world.page(site, "h2")).await,
            (_, site) => world.plain_page(site).await,
        };
        let mut req = get("/?a&b");
        req.headers_mut().insert(
            header::ACCEPT,
            HeaderValue::from_static("text/html,*/*;q=0.8"),
        );
        let answer = within(20, page.send(req)).await;
        assert_eq!(answer.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            answer.headers()[header::CONTENT_TYPE],
            "text/html; charset=utf-8"
        );
        let html = answer.into_body().collect().await.unwrap().to_bytes();
        let html = str::from_utf8(&html).unwrap();
        for text in [reason, details, &format!("{address}/?a&amp;b")] {
            assert!(html.contains(text), "{text}: {html}");
        }
        assert!(!html.contains("corrupt message"), "{html}");
    }
}

/// Everything else gets an empty answer.
#[tokio::test]
async fn only_what_a_window_shows_says_why() {
    let world = World::new().await;
    let mut page = within(20, world.page("127.0.0.1:1", "h2")).await;
    let html = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";
    for (accept, destination, says_why) in [
        (html, None, true),
        (html, Some("document"), true),
        (html, Some("iframe"), false),
        ("*/*", None, false),
        ("text/css,*/*;q=0.1", Some("style"), false),
    ] {
        let mut req = get("/");
        req.headers_mut()
            .insert(header::ACCEPT, HeaderValue::from_static(accept));
        if let Some(destination) = destination {
            let destination = HeaderValue::from_static(destination);
            req.headers_mut().insert("sec-fetch-dest", destination);
        }
        let answer = within(20, page.send(req)).await;
        assert_eq!(answer.status(), StatusCode::BAD_GATEWAY);
        let body = answer.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(!body.is_empty(), says_why, "{accept} {destination:?}");
    }
}

/// The first byte tells that this is neither TLS nor HTTP.
#[tokio::test]
async fn other_protocols_are_passed_on() {
    let world = World::new().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (mut from, mut to) = stream.split();
        tokio::io::copy(&mut from, &mut to).await.unwrap();
    });
    within(20, async {
        let mut stream = world.tunnel(&format!("site.test:{port}")).await;
        stream.write_all(b"\x05\x01\x00").await.unwrap();
        stream.shutdown().await.unwrap();
        let mut echo = Vec::new();
        stream.read_to_end(&mut echo).await.unwrap();
        assert_eq!(echo, b"\x05\x01\x00");
    })
    .await;
}

/// Thousands of requests, of which pages cancel some: every other one is
/// answered, with the right body.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_request_is_lost() {
    const PAGES: usize = 8;
    const REQUESTS: usize = 400;
    let world = World::new().await;
    let port = world
        .theirs
        .answering(&["h2"], |req| async move {
            let number: usize = req.uri().path()[1..].parse().unwrap();
            let mut res = Response::new(full(body(number)));
            if number % 5 != 0 {
                let headers = res.headers_mut();
                headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
            }
            res
        })
        .await;
    /// From nothing to about 300 KB.
    fn body(number: usize) -> Vec<u8> {
        vec![number as u8; (number * 7919) % 1000 * (number % 3) * 150]
    }
    within(90, async {
        let site = format!("site.test:{port}");
        let mut pages = Vec::new();
        for page_number in 0..PAGES {
            let page = world.page(&site, "h2").await;
            let Connection::Http2(requests) = page.connection else {
                unreachable!()
            };
            for turn in 0..REQUESTS {
                let mut requests = requests.clone();
                // Half of the pages ask for the same.
                let number = page_number / 2 * REQUESTS + turn;
                let url = format!("https://{site}/{number}");
                pages.push(tokio::spawn(async move {
                    requests.ready().await.unwrap();
                    let answer = requests.send_request(get(&url)).await.unwrap();
                    assert_eq!(answer.status(), StatusCode::OK, "{url}");
                    let mut answer = answer.into_body();
                    if number % 7 == 0 {
                        // The user leaves the page.
                        let _ = answer.frame().await;
                        return;
                    }
                    assert_eq!(answer.size_hint().exact(), Some(body(number).len() as u64));
                    let answer = answer.collect().await.unwrap().to_bytes();
                    assert!(answer == body(number), "{url}");
                }));
            }
        }
        for page in pages {
            page.await.unwrap();
        }
    })
    .await;
}
