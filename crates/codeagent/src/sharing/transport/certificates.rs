//! Windows 的 ROOT 是信任锚，CA 仅用于补齐服务端漏发的中间证书。
use std::sync::Arc;

use rustls::client::{
    danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    WebPkiServerVerifier,
};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme,
};

use super::ConnectFault;

fn enumerate(name: windows_sys::core::PCWSTR, mut add: impl FnMut(CertificateDer<'_>)) {
    use windows_sys::Win32::Security::Cryptography::{
        CertCloseStore, CertEnumCertificatesInStore, CertOpenSystemStoreW,
    };
    // SAFETY: 两个调用点均传入静态的 NUL 终止 UTF-16 库名。
    let store = unsafe { CertOpenSystemStoreW(0, name) };
    if store.is_null() {
        tracing::warn!(
            component = "codeagent",
            event = "codeagent_cert_store_failed",
            os_code = std::io::Error::last_os_error().raw_os_error(),
            "打开 Windows 证书库失败"
        );
        return;
    }
    let mut cert = std::ptr::null_mut();
    loop {
        // SAFETY: 枚举接管上次的上下文，首次为空。
        cert = unsafe { CertEnumCertificatesInStore(store, cert) };
        if cert.is_null() {
            break;
        }
        // SAFETY: 本轮枚举结束前上下文与 DER 编码有效，回调不保留借用。
        let context = unsafe { &*cert };
        // SAFETY: Windows 提供编码缓冲区及其字节长度。
        let bytes = unsafe {
            std::slice::from_raw_parts(context.pbCertEncoded, context.cbCertEncoded as usize)
        };
        add(CertificateDer::from(bytes));
    }
    // SAFETY: 枚举已结束，当前函数持有打开的库句柄。
    unsafe { CertCloseStore(store, 0) };
}

pub(super) fn windows_client() -> Result<Arc<ClientConfig>, ConnectFault> {
    let mut roots = RootCertStore::empty();
    enumerate(windows_sys::core::w!("ROOT"), |cert| {
        let _ = roots.add(cert);
    });
    client_with_roots(roots, cached_intermediates)
}

fn client_with_roots(
    roots: RootCertStore,
    intermediates: fn() -> Vec<CertificateDer<'static>>,
) -> Result<Arc<ClientConfig>, ConnectFault> {
    tracing::debug!(
        component = "codeagent",
        event = "codeagent_tls_roots",
        count = roots.len(),
        "已加载 Windows 根证书"
    );
    let verifier =
        WebPkiServerVerifier::builder_with_provider(Arc::new(roots), super::ring_provider())
            .build()
            .map_err(|_| ConnectFault::NoRoots)?;
    let mut config = ClientConfig::builder_with_provider(super::ring_provider())
        .with_safe_default_protocol_versions()
        .map_err(|_| ConnectFault::Tls)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(WithIntermediates(
            verifier,
            intermediates,
        )))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

fn cached_intermediates() -> Vec<CertificateDer<'static>> {
    let mut certs = Vec::new();
    enumerate(windows_sys::core::w!("CA"), |cert| {
        certs.push(cert.into_owned());
    });
    certs
}

// 仅去重成功重验的日志。每次连接仍执行完整校验，不缓存信任决定。
fn repeated_chain_retry(
    name: &ServerName<'_>,
    leaf: &CertificateDer<'_>,
    chain: &[CertificateDer<'_>],
) -> bool {
    use ring::digest::{Context, SHA256};
    use std::sync::Mutex;

    const LIMIT: usize = 64;
    static SEEN: Mutex<Vec<[u8; 32]>> = Mutex::new(Vec::new());
    let mut hash = Context::new(&SHA256);
    hash.update(name.to_str().as_bytes());
    for cert in std::iter::once(leaf.as_ref()).chain(chain.iter().map(|cert| cert.as_ref())) {
        hash.update(&cert.len().to_be_bytes());
        hash.update(cert);
    }
    let mut key = [0; 32];
    key.copy_from_slice(hash.finish().as_ref());
    let Ok(mut seen) = SEEN.lock() else {
        return false;
    };
    if seen.contains(&key) {
        return true;
    }
    if seen.len() == LIMIT {
        seen.remove(0);
    }
    seen.push(key);
    false
}

#[derive(Debug)]
struct WithIntermediates(
    Arc<WebPkiServerVerifier>,
    fn() -> Vec<CertificateDer<'static>>,
);

impl ServerCertVerifier for WithIntermediates {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let verify =
            |certs: &[CertificateDer<'_>]| self.0.verify_server_cert(leaf, certs, name, ocsp, now);
        match verify(chain) {
            Err(Error::InvalidCertificate(CertificateError::UnknownIssuer)) => {
                let mut extended = chain.to_vec();
                extended.extend((self.1)());
                // 再次执行同一完整校验，不能将中间证书升级为根或忽略主机名。
                let result = verify(&extended);
                let supplied = chain.len();
                let local = extended.len() - supplied;
                if result.is_ok() && repeated_chain_retry(name, leaf, chain) {
                    tracing::debug!(
                        component = "codeagent",
                        event = "codeagent_tls_chain_retry",
                        supplied,
                        local,
                        verified = true,
                        "相同上游证书链再次使用本机中间证书重验成功"
                    );
                } else {
                    tracing::warn!(
                        component = "codeagent",
                        event = "codeagent_tls_chain_retry",
                        supplied,
                        local,
                        verified = result.is_ok(),
                        "上游证书链缺少可信签发者，已使用本机中间证书重验"
                    );
                }
                result
            }
            result => result,
        }
    }

    fn verify_tls12_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.0.verify_tls12_signature(msg, cert, sig)
    }
    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.0.verify_tls13_signature(msg, cert, sig)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

// CS-08：仅含公开证书的离线三层测试链。中间证书可补链，但不能成为信任锚。
#[test]
fn cached_issuer_still_requires_a_trusted_root_and_matching_name() {
    use rustls::pki_types::pem::PemObject;
    fn chain() -> Vec<CertificateDer<'static>> {
        CertificateDer::pem_slice_iter(include_bytes!("../../../tests/tls/cache-chain.pem"))
            .collect::<Result<_, _>>()
            .unwrap()
    }
    let verify = |root, host: &'static str| {
        let mut roots = RootCertStore::empty();
        roots.add(root).unwrap();
        let verifier =
            WebPkiServerVerifier::builder_with_provider(Arc::new(roots), super::ring_provider())
                .build()
                .unwrap();
        let name = ServerName::try_from(host).unwrap();
        let now = UnixTime::since_unix_epoch(std::time::Duration::from_hours(500_000));
        let leaf = chain().pop().unwrap();
        assert!(matches!(
            verifier.verify_server_cert(&leaf, &[], &name, &[], now),
            Err(Error::InvalidCertificate(CertificateError::UnknownIssuer))
        ));
        WithIntermediates(verifier, || vec![chain().remove(1)]).verify_server_cert(
            &leaf,
            &[],
            &name,
            &[],
            now,
        )
    };
    for _ in 0..2 {
        verify(chain().remove(0), "localhost").unwrap();
    }
    assert!(matches!(
        verify(chain().remove(0), "other.invalid"),
        Err(Error::InvalidCertificate(
            CertificateError::NotValidForNameContext { .. } | CertificateError::NotValidForName
        ))
    ));
    let other =
        CertificateDer::from_pem_slice(include_bytes!("../../../tests/tls/ca.pem")).unwrap();
    assert!(matches!(
        verify(other, "localhost"),
        Err(Error::InvalidCertificate(CertificateError::UnknownIssuer))
    ));
}

#[test]
fn repeated_chain_retry_deduplicates_identical_chains() {
    let name = ServerName::try_from("localhost").unwrap();
    let leaf = CertificateDer::from(vec![7u8; 32]);
    let chain = vec![CertificateDer::from(vec![9u8; 32])];
    assert!(!repeated_chain_retry(&name, &leaf, &chain));
    assert!(repeated_chain_retry(&name, &leaf, &chain));
    let other_leaf = CertificateDer::from(vec![8u8; 32]);
    assert!(!repeated_chain_retry(&name, &other_leaf, &chain));
}

#[test]
fn gateway_client_requires_roots_and_offers_only_http_1_1() {
    use rustls::pki_types::pem::PemObject;
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(include_bytes!("../../../tests/tls/ca.pem")).unwrap())
        .unwrap();
    assert_eq!(
        client_with_roots(RootCertStore::empty(), Vec::new).err(),
        Some(ConnectFault::NoRoots)
    );
    let config = client_with_roots(roots.clone(), Vec::new).unwrap();
    let verifier = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), super::ring_provider())
        .build()
        .unwrap();
    let wrapped = WithIntermediates(verifier, Vec::new);
    assert!(!wrapped.supported_verify_schemes().is_empty());
    assert_eq!(config.alpn_protocols, [b"http/1.1".to_vec()]);
}
