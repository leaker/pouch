//! The certificates of the proxy: a root that the user trusts once, stored at
//! `~/Library/Application Support/Pouch/ca/pouch-ca.{pem,key}`, and one for
//! every site that a web view connects to, made on the fly.
//!
//! ECDSA P-256 / SHA-256 — small, fast, universally accepted.

use std::collections::HashMap;
use std::fs::{OpenOptions, Permissions};
use std::io::Write;
use std::net::IpAddr;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, SanType,
};
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::ServerConfig;

use super::MitmError;

const DAY: Duration = Duration::from_secs(60 * 60 * 24);
const ROOT_VALIDITY: Duration = Duration::from_secs(DAY.as_secs() * 365 * 10);
/// Apple's limit for certificates of sites is 825 days. These are never stored.
const SITE_VALIDITY: Duration = Duration::from_secs(DAY.as_secs() * 365);

/// Makes the certificates that the proxy shows to the web views.
pub struct Authority {
    root: Issuer<'static, KeyPair>,
    /// The key of all the certificates it makes.
    key: KeyPair,
    made: Mutex<HashMap<String, Arc<ServerConfig>>>,
}

impl Authority {
    pub fn new(cert_pem: &str, key_pem: &str) -> Result<Self, MitmError> {
        let key = KeyPair::from_pem(key_pem)
            .map_err(|e| MitmError::Ca(format!("parse CA key PEM: {e}")))?;
        let root = Issuer::from_ca_cert_pem(cert_pem, key)
            .map_err(|e| MitmError::Ca(format!("parse CA cert PEM: {e}")))?;
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
            .map_err(|e| MitmError::Ca(format!("KeyPair::generate_for: {e}")))?;
        Ok(Self {
            root,
            key,
            made: Mutex::default(),
        })
    }

    /// How to pose as `host`. A site keeps its certificate until Pouch quits,
    /// because pages may notice if it changes.
    pub fn server_config(&self, host: &str) -> Result<Arc<ServerConfig>, MitmError> {
        let mut made = self.made.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(config) = made.get(host) {
            return Ok(Arc::clone(config));
        }
        let config = self
            .make(host)
            .map_err(|e| MitmError::Ca(format!("certificate for {host}: {e}")))?;
        made.insert(host.to_string(), Arc::clone(&config));
        Ok(config)
    }

    fn make(
        &self,
        host: &str,
    ) -> Result<Arc<ServerConfig>, Box<dyn std::error::Error + Send + Sync>> {
        // Addresses need a field of their own, or WebKit refuses them.
        let name = host.trim_start_matches('[').trim_end_matches([']', '.']);
        let name = match name.parse::<IpAddr>() {
            Ok(ip) => SanType::IpAddress(ip),
            Err(_) => SanType::DnsName(name.try_into()?),
        };
        let mut params = CertificateParams::default();
        params.subject_alt_names = vec![name];
        params.distinguished_name = DistinguishedName::new();
        params.distinguished_name.push(DnType::CommonName, "Pouch");
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.use_authority_key_identifier_extension = true;
        set_validity(&mut params, SITE_VALIDITY);
        let certificate = params.signed_by(&self.key, &self.root)?;

        let key = PrivatePkcs8KeyDer::from(self.key.serialize_der());
        let crypto = Arc::new(aws_lc_rs::default_provider());
        let mut config = ServerConfig::builder_with_provider(crypto)
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![certificate.into()], PrivateKeyDer::from(key))?;
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    }
}

fn set_validity(params: &mut CertificateParams, validity: Duration) {
    let now = SystemTime::now();
    params.not_before = (now - DAY).into();
    params.not_after = (now - DAY + validity).into();
}

/// Load `~/Library/Application Support/Pouch/ca/pouch-ca.{pem,key}` if both
/// files exist; otherwise generate a fresh ECDSA P-256 root CA and persist it.
pub fn load_or_create_authority() -> Result<Authority, MitmError> {
    let dir = ca_directory()?;
    std::fs::create_dir_all(&dir)
        .map_err(|e| MitmError::Ca(format!("create_dir_all({}): {e}", dir.display())))?;

    let pem_path = dir.join("pouch-ca.pem");
    let key_path = dir.join("pouch-ca.key");

    let (cert_pem, key_pem) = if pem_path.exists() && key_path.exists() {
        let cert_pem = std::fs::read_to_string(&pem_path)
            .map_err(|e| MitmError::Ca(format!("read {}: {e}", pem_path.display())))?;
        let key_pem = std::fs::read_to_string(&key_path)
            .map_err(|e| MitmError::Ca(format!("read {}: {e}", key_path.display())))?;
        // Versions up to 2.1.4 created the key readable by every account.
        if let Err(e) = restrict_to_owner(&key_path) {
            tracing::warn!(target: "hook", "[mitm] could not restrict access to the CA key: {e}");
        }
        tracing::info!(
            target: "hook",
            "[mitm] loaded existing CA from {}",
            dir.display()
        );
        (cert_pem, key_pem)
    } else {
        let (cert_pem, key_pem) = generate_self_signed_ca()?;
        std::fs::write(&pem_path, &cert_pem)
            .map_err(|e| MitmError::Ca(format!("write {}: {e}", pem_path.display())))?;
        write_private(&key_path, &key_pem)
            .map_err(|e| MitmError::Ca(format!("write {}: {e}", key_path.display())))?;
        tracing::info!(
            target: "hook",
            "[mitm] generated new CA at {}",
            dir.display()
        );
        (cert_pem, key_pem)
    };
    Authority::new(&cert_pem, &key_pem)
}

/// Write a file only the current user can read. Whoever has the CA key can
/// impersonate every HTTPS site to this Mac.
fn write_private(path: &Path, contents: &str) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // `mode` has no effect on a file that already existed.
    restrict_to_owner(path)?;
    file.write_all(contents.as_bytes())
}

fn restrict_to_owner(path: &Path) -> std::io::Result<()> {
    std::fs::set_permissions(path, Permissions::from_mode(0o600))
}

/// Generate a fresh ECDSA P-256 self-signed root CA. Returns `(cert_pem,
/// key_pem)` — the caller persists both to disk and re-parses them through
/// [`Issuer::from_ca_cert_pem`] so the on-disk and in-memory representations
/// always agree.
pub fn generate_self_signed_ca() -> Result<(String, String), MitmError> {
    let mut params = CertificateParams::new(Vec::<String>::new())
        .map_err(|e| MitmError::Ca(format!("CertificateParams::new: {e}")))?;

    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "Pouch Root CA");
    dn.push(DnType::OrganizationName, "Pouch");
    params.distinguished_name = dn;

    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];

    set_validity(&mut params, ROOT_VALIDITY);

    let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|e| MitmError::Ca(format!("KeyPair::generate_for: {e}")))?;
    let cert = params
        .self_signed(&key)
        .map_err(|e| MitmError::Ca(format!("self_signed: {e}")))?;

    Ok((cert.pem(), key.serialize_pem()))
}

/// Resolve `<app data>/ca/`. Reuses [`crate::util::macos_app_support_dir`] so
/// dev and prod both land at `~/Library/Application Support/Pouch/ca/` —
/// matches the convention used by storage.db / cache_root.
fn ca_directory() -> Result<PathBuf, MitmError> {
    let root = crate::util::macos_app_support_dir()
        .ok_or_else(|| MitmError::Ca("macos_app_support_dir unavailable ($HOME unset?)".into()))?;
    Ok(root.join("ca"))
}

/// Absolute path of the persisted CA's PEM file. Phase 2b's trust-detection
/// / install path passes this to the macOS `security` CLI. Returns `None`
/// when `$HOME` is unset (same fallthrough as [`ca_directory`]); callers
/// treat that as "trust check inconclusive" and skip the install prompt.
pub fn ca_pem_path() -> Option<PathBuf> {
    ca_directory().ok().map(|d| d.join("pouch-ca.pem"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_is_readable_by_its_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;

        let fresh = dir.path().join("fresh.key");
        write_private(&fresh, "secret").unwrap();
        assert_eq!(mode(&fresh), 0o600);

        let existing = dir.path().join("existing.key");
        std::fs::write(&existing, "an older and longer secret").unwrap();
        std::fs::set_permissions(&existing, Permissions::from_mode(0o644)).unwrap();
        write_private(&existing, "secret").unwrap();
        assert_eq!(mode(&existing), 0o600);
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "secret");
    }
}
