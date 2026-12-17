//! 仅供本包回环测试。显式选择测试根，仍校验主机、有效期、证书链和握手签名。
#![allow(clippy::unwrap_used)]
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivatePkcs8KeyDer};
use std::sync::Arc;
use ureq::tls::{Certificate, RootCerts, TlsConfig};

pub(crate) fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    #[allow(deprecated)]
    Arc::new(rustls::crypto::ring::default_provider())
}

pub(crate) fn leaf() -> CertificateDer<'static> {
    CertificateDer::from_pem_slice(include_bytes!("../../codeagent/tests/tls/loopback.pem"))
        .unwrap()
}
pub(crate) fn key() -> PrivatePkcs8KeyDer<'static> {
    PrivatePkcs8KeyDer::from_pem_slice(include_bytes!("../../codeagent/tests/tls/loopback.key"))
        .unwrap()
}

thread_local! {
    static TRUST_FIXTURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) struct FixtureTrust;

pub(crate) fn trust_fixture() -> FixtureTrust {
    assert!(!TRUST_FIXTURE.replace(true));
    FixtureTrust
}
impl Drop for FixtureTrust {
    fn drop(&mut self) {
        TRUST_FIXTURE.set(false);
    }
}

pub(crate) fn fixture_config() -> Option<TlsConfig> {
    TRUST_FIXTURE.get().then(|| {
        let root =
            Certificate::from_pem(include_bytes!("../../codeagent/tests/tls/ca.pem")).unwrap();
        TlsConfig::builder()
            .root_certs(RootCerts::new_with_certs(&[root]))
            .unversioned_rustls_crypto_provider(ring_provider())
            .build()
    })
}
