//! The TLS cipher suites this process offers, in the order its CPU runs fastest.
//!
//! rustls offers AES-GCM first. On a CPU without AES instructions, such as the
//! CardputerZero's Cortex-A53, AES runs in software several times slower than
//! ChaCha20-Poly1305, so there ChaCha goes first. A server that weighs the
//! client's order then picks it.

use rustls::CipherSuite;
use rustls::crypto::{CryptoProvider, aws_lc_rs};

/// rustls's default provider, with ChaCha20-Poly1305 ahead of AES-GCM in each
/// protocol version when `aes` is false.
#[must_use]
pub fn provider(aes: bool) -> CryptoProvider {
    let mut provider = aws_lc_rs::default_provider();
    if !aes {
        // A stable sort: everything else keeps rustls's order.
        provider
            .cipher_suites
            .sort_by_key(|suite| !is_chacha(suite.suite()));
    }
    provider
}

/// Makes [`provider`] for this CPU the process default. A second call, or
/// one after another provider was installed, changes nothing.
pub fn install() {
    let _ = provider(has_aes()).install_default();
}

/// Whether this CPU has AES instructions.
#[must_use]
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
