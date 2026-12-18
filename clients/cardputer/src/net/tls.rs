//! TLS for a server named with `https://`: rustls on ring, checked against
//! the certificates the device trusts.

use std::sync::Arc;

use rustls::client::ClientConfig;
use rustls::crypto::{CryptoProvider, ring};
use rustls::{CertificateError, CipherSuite, NamedGroup, RootCertStore};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, ServerName};

/// Where the trusted certificates are: Debian's list (the `ca-certificates`
/// package), then the one macOS and Alpine keep, for `--sim`.
const SYSTEM_ROOTS: [&str; 2] = ["/etc/ssl/certs/ca-certificates.crt", "/etc/ssl/cert.pem"];

/// Which certificates a server's chain must end in.
#[derive(Debug, Clone, Default)]
pub enum Roots {
    /// The device's own list.
    #[default]
    System,
    /// These alone.
    Only(Vec<CertificateDer<'static>>),
}

/// What a secure connection needs: the name the certificate must carry, and
/// the settings.
#[derive(Clone)]
pub struct Tls {
    /// The name as the user typed it, never the address it looked up to.
    pub name: ServerName<'static>,
    /// Shared by every connection.
    pub config: Arc<ClientConfig>,
}

impl PartialEq for Tls {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && Arc::ptr_eq(&self.config, &other.config)
    }
}

impl Eq for Tls {}

impl std::fmt::Debug for Tls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Tls({})", self.name.to_str())
    }
}

/// Why a secure connection failed, as far as the user can act on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsFailure {
    /// The chain ends in no certificate the device trusts.
    Untrusted,
    /// The certificate is for another name.
    WrongName,
    /// Out of date or not yet valid: often the device's clock.
    Expired,
    /// Anything else, such as no shared cipher.
    Other,
}

impl TlsFailure {
    /// The kind of `error`.
    pub fn of(error: &rustls::Error) -> Self {
        match error {
            rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            ) => Self::WrongName,
            rustls::Error::InvalidCertificate(
                CertificateError::Expired
                | CertificateError::ExpiredContext { .. }
                | CertificateError::NotValidYet
                | CertificateError::NotValidYetContext { .. },
            ) => Self::Expired,
            rustls::Error::InvalidCertificate(_) => Self::Untrusted,
            _ => Self::Other,
        }
    }
}

/// ring, X25519 first, with ChaCha20-Poly1305 ahead of AES-GCM in each version
/// when `aes` is false: without AES instructions, as on the CardputerZero,
/// AES runs in software, several times slower.
pub fn provider(aes: bool) -> CryptoProvider {
    // Deprecated for lacking post-quantum key exchange. aws-lc-rs has it, but
    // needs CMake for the device and about a megabyte of binary.
    #[allow(deprecated)]
    let mut provider = ring::default_provider();
    // ring lists secp384r1 first, and a server that prefers X25519 (most do)
    // then asks for a second hello. One nginx refused that second hello
    // whenever ChaCha20 was chosen. X25519 is also the cheapest here.
    provider
        .kx_groups
        .sort_by_key(|group| group.name() != NamedGroup::X25519);
    if !aes {
        // A stable sort: everything else keeps rustls's order.
        provider
            .cipher_suites
            .sort_by_key(|suite| !is_chacha(suite.suite()));
    }
    provider
}

/// Whether this CPU has AES instructions.
pub fn has_aes() -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        std::arch::is_aarch64_feature_detected!("aes")
    }
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("aes")
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        false
    }
}

fn is_chacha(suite: CipherSuite) -> bool {
    matches!(
        suite,
        CipherSuite::TLS13_CHACHA20_POLY1305_SHA256
            | CipherSuite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256
            | CipherSuite::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256
    )
}

/// Settings that trust `roots`. A list that cannot be read trusts nothing,
/// so each server is refused as untrusted rather than let through.
pub fn config(roots: &Roots) -> Arc<ClientConfig> {
    let mut store = RootCertStore::empty();
    match roots {
        Roots::System => {
            if let Some(certs) = SYSTEM_ROOTS
                .iter()
                .find_map(|path| CertificateDer::pem_file_iter(path).ok())
            {
                store.add_parsable_certificates(certs.flatten());
            }
        }
        Roots::Only(certs) => {
            store.add_parsable_certificates(certs.iter().cloned());
        }
    }
    // Our own provider, not the process default, which whatever builds a
    // config first would set. ring's suites and groups always agree, so the
    // fallback is never taken.
    let builder = ClientConfig::builder_with_provider(Arc::new(provider(has_aes())))
        .with_safe_default_protocol_versions()
        .unwrap_or_else(|_| ClientConfig::builder());
    // No ALPN: a server then speaks HTTP/1.1, which the WebSocket upgrade
    // needs.
    Arc::new(builder.with_root_certificates(store).with_no_client_auth())
}
