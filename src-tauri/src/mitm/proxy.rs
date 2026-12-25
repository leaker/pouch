//! The side of the proxy that faces the web views. They ask for a tunnel to
//! every site, for http as well as for https, and Pouch answers in the place of
//! the site at the other end of it.

use std::collections::HashSet;
use std::convert::Infallible;
use std::error::Error;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use http::uri::{Authority, Scheme};
use http::{Method, Request, Response, StatusCode, Uri};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{rustls, TlsAcceptor};
use tracing::{debug, error, warn};

use super::ca::Authority as CertificateAuthority;
use super::connector::BoxError;
use super::sites::{self, Body, Sites};
use crate::cache_store::Cache;

type Result<T> = std::result::Result<T, BoxError>;

pub struct Proxy {
    certificates: Arc<CertificateAuthority>,
    pub sites: Sites,
    pub cache: Cache,
    /// Sites that the web view only believes with their real certificate.
    refused: Mutex<HashSet<Authority>>,
}

impl Proxy {
    pub fn new(certificates: Arc<CertificateAuthority>, sites: Sites, cache: Cache) -> Self {
        Self {
            certificates,
            sites,
            cache,
            refused: Mutex::default(),
        }
    }

    pub async fn run(self: Arc<Self>, listener: TcpListener) {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    tokio::spawn(Arc::clone(&self).connection(stream));
                }
                Err(e) => {
                    // Most likely too many files are open. That passes.
                    error!(target: "hook", "[mitm] cannot accept a connection: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    async fn connection(self: Arc<Self>, stream: TcpStream) {
        let service = service_fn(move |req| {
            let response = Arc::clone(&self).open_tunnel(req);
            async move { Ok::<_, Infallible>(response) }
        });
        let connection = http1::Builder::new()
            .serve_connection(TokioIo::new(stream), service)
            .with_upgrades();
        if let Err(e) = connection.await {
            debug!(target: "hook", "[mitm] no tunnel: {e}");
        }
    }

    fn open_tunnel(self: Arc<Self>, req: Request<Incoming>) -> Response<Body> {
        let mut response = Response::new(sites::empty());
        let site = req.uri().authority().cloned();
        let Some(site) = site.filter(|_| req.method() == Method::CONNECT) else {
            *response.status_mut() = StatusCode::BAD_REQUEST;
            return response;
        };
        tokio::spawn(async move {
            let end = match hyper::upgrade::on(req).await {
                Ok(stream) => self.tunnel(TokioIo::new(stream), site.clone()).await,
                Err(e) => Err(e.into()),
            };
            if let Err(e) = end {
                debug!(target: "hook", "[mitm] end of a tunnel to {site}: {}", describe(&*e));
            }
        });
        response
    }

    async fn tunnel<S>(self: Arc<Self>, stream: S, site: Authority) -> Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mut stream = BufReader::new(stream);
        let Some(&first) = stream.fill_buf().await?.first() else {
            return Ok(());
        };
        if first.is_ascii_uppercase() {
            return self.serve(stream, Scheme::HTTP, site).await;
        }
        let is_tls = first == 0x16;
        if !is_tls || self.refused().contains(&site) {
            debug!(target: "hook", "[mitm] not intercepted: {site}");
            let mut server = self.sites.connect(&site).await?;
            tokio::io::copy_bidirectional(&mut stream, &mut server).await?;
            return Ok(());
        }
        let tls = TlsAcceptor::from(self.certificates.server_config(site.host())?);
        match tls.accept(stream).await {
            Ok(stream) => self.serve(stream, Scheme::HTTPS, site).await,
            Err(e) => {
                let reason = e.get_ref().and_then(|e| e.downcast_ref());
                if let Some(rustls::Error::AlertReceived(alert)) = reason {
                    warn!(target: "hook", "[mitm] the web view refuses our certificate for {site}: {alert:?}");
                    self.refused().insert(site);
                }
                Err(e.into())
            }
        }
    }

    fn refused(&self) -> MutexGuard<'_, HashSet<Authority>> {
        self.refused.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Answer the requests to a site.
    async fn serve<S>(self: Arc<Self>, stream: S, scheme: Scheme, site: Authority) -> Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mut server = auto::Builder::new(TokioExecutor::new());
        server
            .http1()
            .title_case_headers(true)
            .preserve_header_case(true)
            .max_headers(1000)
            .http2()
            .max_header_list_size(sites::MAX_HEADERS);
        let service = service_fn(move |mut req: Request<Incoming>| {
            let proxy = Arc::clone(&self);
            let uri = absolute(req.uri(), &scheme, &site);
            async move {
                Ok::<_, Infallible>(match uri {
                    Ok(uri) => {
                        *req.uri_mut() = uri;
                        proxy.answer(req).await
                    }
                    Err(_) => {
                        let mut response = Response::new(sites::empty());
                        *response.status_mut() = StatusCode::BAD_REQUEST;
                        response
                    }
                })
            }
        });
        server
            .serve_connection_with_upgrades(TokioIo::new(stream), service)
            .await
    }
}

/// The whole address. Requests over HTTP/1.1 only name the path.
fn absolute(uri: &Uri, scheme: &Scheme, site: &Authority) -> std::result::Result<Uri, http::Error> {
    if uri.authority().is_some() {
        return Ok(uri.clone());
    }
    let usual_port = if *scheme == Scheme::HTTP {
        ":80"
    } else {
        ":443"
    };
    let site = site.as_str();
    let mut builder = Uri::builder()
        .scheme(scheme.clone())
        .authority(site.strip_suffix(usual_port).unwrap_or(site));
    if let Some(path) = uri.path_and_query() {
        builder = builder.path_and_query(path.clone());
    }
    builder.build()
}

/// An error with everything that led to it.
pub fn describe(error: &(dyn Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        text = format!("{text}: {error}");
        cause = error.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_completed() {
        let site = Authority::from_static;
        let absolute = |uri: &str, scheme: Scheme, authority: &'static str| {
            let uri = uri.parse().unwrap();
            absolute(&uri, &scheme, &site(authority))
                .unwrap()
                .to_string()
        };
        assert_eq!(
            absolute("/a?b", Scheme::HTTPS, "x.test:443"),
            "https://x.test/a?b"
        );
        assert_eq!(
            absolute("/", Scheme::HTTP, "x.test:8080"),
            "http://x.test:8080/"
        );
        assert_eq!(absolute("/", Scheme::HTTP, "[::1]:80"), "http://[::1]/");
        assert_eq!(
            absolute("https://y.test/", Scheme::HTTPS, "x.test:443"),
            "https://y.test/"
        );
    }
}
