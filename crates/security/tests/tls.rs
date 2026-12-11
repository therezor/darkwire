use darkwire_security::tls::{has_aes, install, provider};
use rustls::crypto::CryptoProvider;
use rustls::{CipherSuite, ProtocolVersion, SupportedCipherSuite};

fn suites(provider: &CryptoProvider) -> Vec<CipherSuite> {
    provider
        .cipher_suites
        .iter()
        .map(SupportedCipherSuite::suite)
        .collect()
}

fn first_of(aes: bool, version: ProtocolVersion) -> CipherSuite {
    provider(aes)
        .cipher_suites
        .iter()
        .find(|suite| suite.version().version == version)
        .map(SupportedCipherSuite::suite)
        .unwrap()
}

#[test]
fn a_cpu_with_aes_keeps_the_rustls_order() {
    let default = rustls::crypto::aws_lc_rs::default_provider();
    assert_eq!(suites(&provider(true)), suites(&default));
    assert_eq!(
        first_of(true, ProtocolVersion::TLSv1_3),
        CipherSuite::TLS13_AES_256_GCM_SHA384
    );
}

#[test]
fn a_cpu_without_aes_offers_chacha_first_in_each_version() {
    assert_eq!(
        first_of(false, ProtocolVersion::TLSv1_3),
        CipherSuite::TLS13_CHACHA20_POLY1305_SHA256
    );
    assert_eq!(
        first_of(false, ProtocolVersion::TLSv1_2),
        CipherSuite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256
    );
    // The same suites, only reordered.
    let mut with = suites(&provider(true));
    let mut without = suites(&provider(false));
    with.sort_by_key(|suite| u16::from(*suite));
    without.sort_by_key(|suite| u16::from(*suite));
    assert_eq!(with, without);
}

#[test]
fn install_makes_this_cpus_order_the_default() {
    install();
    let installed = CryptoProvider::get_default().unwrap();
    assert_eq!(suites(installed), suites(&provider(has_aes())));
}
