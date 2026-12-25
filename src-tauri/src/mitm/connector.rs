//! The connections from the proxy to the sites.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use http::uri::{Authority, Scheme};
use http::Uri;
#[cfg(not(test))]
use hyper_util::client::legacy::connect::dns::GaiResolver as Resolver;
use hyper_util::client::legacy::connect::{Connected, Connection, HttpConnector};
use hyper_util::rt::TokioIo;
use native_tls::Certificate;
use rustls_platform_verifier::Verifier;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::rustls;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::ClientConfig;
use tower_service::Service;

#[cfg(test)]
use super::tests::Resolver;
use super::MitmError;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// How long a site may take to accept a connection, and again for TLS.
const PATIENCE: Duration = Duration::from_secs(30);

/// Opens connections to the sites, with TLS for https.
///
/// The TLS of the system goes first, because it still reaches old servers that
/// rustls refuses. It does not speak TLS 1.3 though, so rustls gets a try where
/// it fails. Both accept what the keychain trusts.
#[derive(Clone)]
pub struct Connector {
    tcp: HttpConnector<Resolver>,
    system: tokio_native_tls::TlsConnector,
    rustls: tokio_rustls::TlsConnector,
}

impl Connector {
    /// `protocols` are the versions of HTTP that a site may choose from.
    /// `roots` are trusted in addition to the keychain.
    pub fn new(roots: &[Certificate], protocols: &[&str]) -> Result<Self, MitmError> {
        let mut tcp = HttpConnector::new_with_resolver(Resolver::new());
        tcp.enforce_http(false);
        tcp.set_nodelay(true);
        tcp.set_connect_timeout(Some(PATIENCE));
        // Notice when the other end is gone.
        tcp.set_keepalive(Some(Duration::from_secs(30)));
        tcp.set_keepalive_interval(Some(Duration::from_secs(10)));
        tcp.set_keepalive_retries(Some(3));

        let system = system_tls(roots, protocols).map_err(|e| MitmError::Build(e.to_string()))?;
        let rustls = rustls_tls(roots, protocols).map_err(|e| MitmError::Build(e.to_string()))?;
        Ok(Self {
            tcp,
            system,
            rustls,
        })
    }

    /// A bare connection to a site.
    pub async fn tcp(&self, site: &Authority) -> Result<TcpStream, BoxError> {
        let address = Uri::builder()
            .scheme(Scheme::HTTP)
            .authority(site.clone())
            .path_and_query("/")
            .build()?;
        Ok(self.tcp.clone().call(address).await?.into_inner())
    }

    async fn connect(self, address: Uri) -> Result<TokioIo<Box<dyn Stream>>, BoxError> {
        let tcp = async || self.tcp.clone().call(address.clone()).await;
        let stream = tcp().await?.into_inner();
        if address.scheme() != Some(&Scheme::HTTPS) {
            return Ok(TokioIo::new(Box::new(stream)));
        }
        let host = address.host().unwrap_or_default();
        let host = host.trim_matches(['[', ']']);
        let reason = match timeout(PATIENCE, self.system.connect(host, stream)).await? {
            Ok(stream) => return Ok(TokioIo::new(Box::new(stream))),
            Err(e) => e,
        };
        let name = ServerName::try_from(host)?.to_owned();
        let stream = tcp().await?.into_inner();
        match timeout(PATIENCE, self.rustls.connect(name, stream)).await? {
            Ok(stream) => Ok(TokioIo::new(Box::new(stream))),
            Err(e) if is_about_the_certificate(&e) => Err(e.into()),
            Err(_) => Err(reason.into()),
        }
    }
}

fn is_about_the_certificate(error: &io::Error) -> bool {
    let error = error.get_ref().and_then(|e| e.downcast_ref());
    matches!(error, Some(rustls::Error::InvalidCertificate(_)))
}

fn system_tls(
    roots: &[Certificate],
    protocols: &[&str],
) -> Result<tokio_native_tls::TlsConnector, native_tls::Error> {
    let mut tls = native_tls::TlsConnector::builder();
    for root in roots {
        tls.add_root_certificate(root.clone());
    }
    Ok(tls.request_alpns(protocols).build()?.into())
}

fn rustls_tls(
    roots: &[Certificate],
    protocols: &[&str],
) -> Result<tokio_rustls::TlsConnector, BoxError> {
    let roots: Result<Vec<_>, _> = roots.iter().map(Certificate::to_der).collect();
    let roots = roots?.into_iter().map(CertificateDer::from);
    let crypto = Arc::new(aws_lc_rs::default_provider());
    let verifier = Verifier::new_with_extra_roots(roots, Arc::clone(&crypto))?;
    let mut config = ClientConfig::builder_with_provider(crypto)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = protocols.iter().map(|name| (*name).into()).collect();
    Ok(Arc::new(config).into())
}

impl Service<Uri> for Connector {
    type Response = TokioIo<Box<dyn Stream>>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, address: Uri) -> Self::Future {
        Box::pin(self.clone().connect(address))
    }
}

/// An open connection.
pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin {
    /// The protocol that the site chose in the TLS handshake.
    fn protocol(&self) -> Option<Vec<u8>>;
}

impl Stream for TcpStream {
    fn protocol(&self) -> Option<Vec<u8>> {
        None
    }
}

impl Stream for tokio_native_tls::TlsStream<TcpStream> {
    fn protocol(&self) -> Option<Vec<u8>> {
        self.get_ref().negotiated_alpn().ok()?
    }
}

impl Stream for tokio_rustls::client::TlsStream<TcpStream> {
    fn protocol(&self) -> Option<Vec<u8>> {
        self.get_ref().1.alpn_protocol().map(<[u8]>::to_vec)
    }
}

impl Connection for Box<dyn Stream> {
    fn connected(&self) -> Connected {
        let connected = Connected::new();
        if self.protocol().as_deref() == Some(b"h2") {
            connected.negotiated_h2()
        } else {
            connected
        }
    }
}
