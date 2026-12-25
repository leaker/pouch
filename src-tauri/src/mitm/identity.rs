//! What the proxy shows to the web views in the place of a site's certificate.
//!
//! They accept it because Pouch tells them to (`crate::challenge`). Nothing
//! else on this Mac trusts it, and its key never leaves the memory.

use std::sync::Arc;

use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair};
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::ServerConfig;

use super::BoxError;

pub struct Identity {
    pub certificate: CertificateDer<'static>,
    pub tls: Arc<ServerConfig>,
}

impl Identity {
    /// Make a new one. It serves for all sites, because the web views know the
    /// certificate and do not look for a name in it.
    pub fn new() -> Result<Self, BoxError> {
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params.distinguished_name.push(DnType::CommonName, "Pouch");
        let certificate = CertificateDer::from(params.self_signed(&key)?);

        let key = PrivatePkcs8KeyDer::from(key.serialize_der());
        let crypto = Arc::new(aws_lc_rs::default_provider());
        let mut tls = ServerConfig::builder_with_provider(crypto)
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![certificate.clone()], key.into())?;
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(Self {
            certificate,
            tls: Arc::new(tls),
        })
    }
}
