//! 离线单元测试：只构造错误对象与配置，不建立任何网络连接。
#![allow(clippy::unwrap_used)]

use super::*;
use rustls::CertificateError as Cert;
use std::io;

fn proxied_download() -> Download<'static> {
    let proxy =
        crate::system_proxy::SystemProxy::from_registry_values(1, Some("127.0.0.1:7890"), None);
    Download::new("https://example.invalid/a", &proxy)
}

fn other(connection: ConnectionFailure) -> Error {
    Error::Other(Box::new(connection) as Box<dyn std::error::Error + Send + Sync>)
}

#[test]
fn download_routing_and_single_fallback() {
    let mut download = proxied_download();
    assert_eq!(download.url(), "https://example.invalid/a");
    assert_eq!(download.endpoint(), Some("http://127.0.0.1:7890"));
    assert_eq!(download.route(), "proxy");
    assert!(!download.is_fallback());
    assert!(download.fallback_once());
    assert!(download.is_fallback());
    assert_eq!(download.endpoint(), None);
    assert_eq!(download.route(), "direct_fallback");
    assert!(!download.fallback_once(), "已经回退的请求不能再次回退");

    let mut direct = Download::new(
        "https://example.invalid/",
        &crate::system_proxy::SystemProxy::default(),
    );
    assert_eq!(direct.route(), "direct");
    assert!(!direct.fallback_once(), "初始直连没有可回退的代理端点");
}

#[test]
fn config_keeps_proxy_and_caller_timeouts() {
    let download = proxied_download();
    let config = download
        .config(
            Agent::config_builder()
                .timeout_connect(Some(Duration::from_secs(3)))
                .timeout_resolve(Some(Duration::from_secs(2))),
        )
        .unwrap();
    assert_eq!(
        config.proxy().map(|proxy| proxy.uri().to_string()),
        Some("http://127.0.0.1:7890/".to_string())
    );
    let timeouts = config.timeouts();
    assert_eq!(timeouts.connect, Some(Duration::from_secs(3)));
    assert_eq!(timeouts.resolve, Some(Duration::from_secs(2)));

    let mut invalid = proxied_download();
    invalid.endpoint = Some("http://bad url".to_string());
    assert!(invalid.config(Agent::config_builder()).is_err());
    assert!(invalid.request(Agent::config_builder()).is_err());

    // request() 只构建请求对象，不断网。
    assert!(download.request(Agent::config_builder()).is_ok());
}

#[test]
fn bypass_and_direct_fallback_clear_a_preconfigured_proxy() {
    let system = crate::system_proxy::SystemProxy::from_registry_values(
        1,
        Some("proxy.invalid:8080"),
        Some("*.corp.invalid"),
    );
    let settings = || {
        Agent::config_builder().proxy(Some(ureq::Proxy::new("http://other.invalid:8888").unwrap()))
    };
    let bypass = Download::new("https://files.corp.invalid/a", &system);
    assert!(bypass.config(settings()).unwrap().proxy().is_none());

    let mut external = Download::new("https://files.invalid/a", &system);
    assert_eq!(
        external.config(settings()).unwrap().proxy().unwrap().uri().host(),
        Some("proxy.invalid")
    );
    assert!(external.fallback_once());
    assert!(external.config(settings()).unwrap().proxy().is_none());
}

#[test]
fn get_stops_before_any_request_when_caller_cancelled() {
    let mut download = proxied_download();
    let error = download
        .get(
            || Agent::config_builder(),
            "test-request",
            || Err("已取消".to_string()),
        )
        .unwrap_err();
    assert_eq!(error, "已取消");
    assert_eq!(download.endpoint(), Some("http://127.0.0.1:7890"));
}

#[test]
fn latency_probe_cancelled_head_needs_no_connection() {
    let download = proxied_download();
    let probe = download
        .latency_probe(Duration::from_secs(1), "JchTools-Test")
        .unwrap();
    assert!(probe.via_proxy);
    probe.cancel();
    let failure = probe.head().unwrap_err();
    assert_eq!(failure.kind, ProbeFailureKind::Cancelled);
    assert_eq!(failure.kind.label(), "已取消");
    assert_eq!(failure.detail, "已关闭测速连接");

    let mut invalid = proxied_download();
    invalid.endpoint = Some("http://bad url".to_string());
    let failure = match invalid.latency_probe(Duration::from_secs(1), "JchTools-Test") {
        Ok(_) => panic!("无效端点必须拒绝构造测速客户端"),
        Err(failure) => failure,
    };
    assert_eq!(failure.kind, ProbeFailureKind::Other);
    assert_eq!(failure.detail, "无法解析 Windows 系统代理");
}

#[test]
fn probe_failure_kind_labels_cover_all_variants() {
    assert_eq!(ProbeFailureKind::Cancelled.label(), "已取消");
    assert_eq!(ProbeFailureKind::Timeout.label(), "超时");
    assert_eq!(ProbeFailureKind::ProxyConnection.label(), "代理连接失败");
    assert_eq!(ProbeFailureKind::Connection.label(), "连接失败");
    assert_eq!(ProbeFailureKind::Certificate.label(), "证书错误");
    assert_eq!(ProbeFailureKind::Other.label(), "其他错误");
}

#[test]
fn probe_failure_kind_classifies_constructed_errors() {
    assert_eq!(
        probe_failure_kind(&Error::Timeout(Timeout::Connect), false),
        ProbeFailureKind::Timeout
    );
    assert_eq!(
        probe_failure_kind(&Error::Io(io::Error::from(ErrorKind::TimedOut)), false),
        ProbeFailureKind::Timeout
    );
    assert_eq!(
        probe_failure_kind(
            &other(ConnectionFailure {
                stage: SetupStage::Tunnel,
                cause: Error::HostNotFound,
            }),
            true,
        ),
        ProbeFailureKind::ProxyDns
    );
    assert_eq!(
        probe_failure_kind(&Error::HostNotFound, false),
        ProbeFailureKind::Dns
    );
    assert_eq!(
        probe_failure_kind(&Error::HostNotFound, true),
        ProbeFailureKind::Dns
    );
    assert_eq!(
        probe_failure_kind(
            &Error::ConnectProxyFailed("proxy server responded 502".to_string()),
            false
        ),
        ProbeFailureKind::ProxyConnection
    );
    assert_eq!(
        probe_failure_kind(
            &Error::Io(io::Error::from(ErrorKind::ConnectionRefused)),
            false
        ),
        ProbeFailureKind::Connection
    );
    assert_eq!(
        probe_failure_kind(
            &Error::Rustls(rustls::Error::InvalidCertificate(Cert::Expired)),
            false
        ),
        ProbeFailureKind::Certificate
    );
    assert_eq!(
        probe_failure_kind(
            &Error::Io(io::Error::new(
                io::ErrorKind::Other,
                rustls::Error::InvalidCertificate(Cert::UnknownIssuer),
            )),
            false
        ),
        ProbeFailureKind::Certificate
    );
    // 非证书类 TLS 错误与其他错误归为 Other。
    assert_eq!(
        probe_failure_kind(&Error::TlsRequired, false),
        ProbeFailureKind::Other
    );
    // ConnectionFailure 按阶段映射：Socket→连接、Tunnel→代理、TLS→其他。
    for (stage, expected) in [
        (SetupStage::Socket, ProbeFailureKind::Connection),
        (SetupStage::Tunnel, ProbeFailureKind::ProxyConnection),
        (SetupStage::Tls, ProbeFailureKind::Other),
    ] {
        assert_eq!(
            probe_failure_kind(
                &other(ConnectionFailure {
                    stage,
                    cause: Error::TlsRequired
                }),
                false
            ),
            expected
        );
    }
    // 底层错误已有明确类别时优先于阶段标记。
    assert_eq!(
        probe_failure_kind(
            &other(ConnectionFailure {
                stage: SetupStage::Tls,
                cause: Error::Timeout(Timeout::Connect),
            }),
            false
        ),
        ProbeFailureKind::Timeout
    );
}

#[test]
fn proxy_connection_failed_distinguishes_tls_stage() {
    assert!(proxy_connection_failed(&Error::HostNotFound));
    assert!(proxy_connection_failed(&Error::ConnectionFailed));
    assert!(proxy_connection_failed(&Error::ConnectProxyFailed(
        "proxy server responded 503".to_string()
    )));
    for stage in [SetupStage::Socket, SetupStage::Tunnel] {
        assert!(proxy_connection_failed(&other(ConnectionFailure {
            stage,
            cause: Error::Timeout(Timeout::Connect),
        })));
    }
    assert!(!proxy_connection_failed(&other(ConnectionFailure {
        stage: SetupStage::Tls,
        cause: Error::Timeout(Timeout::Connect),
    })));
    assert!(!proxy_connection_failed(&Error::Timeout(Timeout::Connect)));
    assert!(!proxy_connection_failed(&Error::Other(Box::new(
        io::Error::new(io::ErrorKind::Other, "boom",)
    ))));
}

#[test]
fn tls_failed_only_for_tls_errors() {
    assert!(tls_failed(&Error::Rustls(
        rustls::Error::InvalidCertificate(Cert::Revoked)
    )));
    assert!(tls_failed(&Error::TlsRequired));
    assert!(tls_failed(&Error::Io(io::Error::new(
        io::ErrorKind::Other,
        rustls::Error::InvalidCertificate(Cert::Expired),
    ))));
    assert!(!tls_failed(&Error::Io(io::Error::from(
        ErrorKind::ConnectionRefused
    ))));
    assert!(!tls_failed(&Error::HostNotFound));
}

#[test]
fn failure_reason_covers_each_error_family() {
    assert_eq!(failure_reason(&Error::HostNotFound), "找不到主机地址");
    assert_eq!(
        failure_reason(&Error::ConnectionFailed),
        "无法建立连接或读取响应"
    );
    assert_eq!(
        failure_reason(&Error::TlsRequired),
        "HTTPS 证书或握手验证失败"
    );
    for (timeout, expected) in [
        (Timeout::Connect, "连接时间已耗尽"),
        (Timeout::Resolve, "解析主机地址超时"),
        (Timeout::RecvResponse, "等待 HTTP 响应头超时"),
        (Timeout::RecvBody, "读取响应体超时"),
        (Timeout::PerRead, "单次读取超时"),
        (Timeout::PerWrite, "单次写入超时"),
    ] {
        assert_eq!(failure_reason(&Error::Timeout(timeout)), expected);
    }
    assert_eq!(
        failure_reason(&Error::ConnectProxyFailed(
            "proxy server responded 407/auth".to_string()
        )),
        "代理要求身份验证（HTTP 407）"
    );
    assert_eq!(
        failure_reason(&Error::ConnectProxyFailed(
            "proxy server responded 502/Bad Gateway".to_string()
        )),
        "代理拒绝 CONNECT（HTTP 502）"
    );
    assert_eq!(
        failure_reason(&Error::ConnectProxyFailed("boom".to_string())),
        "代理未建立 CONNECT 隧道"
    );
    assert_eq!(
        failure_reason(&Error::Io(io::Error::from_raw_os_error(10061))),
        "网络 I/O 失败（系统错误 10061）"
    );
    assert_eq!(
        failure_reason(&Error::Io(io::Error::new(ErrorKind::BrokenPipe, "x"))),
        "网络 I/O 失败（BrokenPipe）"
    );
}

#[test]
fn connection_diagnostics_keep_the_cause_but_do_not_display_private_io_details() {
    use std::error::Error as _;
    let failure = ConnectionFailure {
        stage: SetupStage::Tunnel,
        cause: Error::Io(io::Error::new(
            ErrorKind::ConnectionReset,
            "private-proxy-token",
        )),
    };
    assert_eq!(failure.to_string(), "建立代理隧道失败");
    assert!(matches!(
        failure.source().and_then(|source| source.downcast_ref::<Error>()),
        Some(Error::Io(error)) if error.kind() == ErrorKind::ConnectionReset
    ));
    let error = other(failure);
    assert!(proxy_connection_failed(&error));
    let message = failure_reason(&error);
    assert!(message.contains("建立代理隧道") && message.contains("ConnectionReset"));
    assert!(!message.contains("private-proxy-token"));
}

#[test]
fn failure_reason_reports_certificate_and_stage_details() {
    for (cert, fragment) in [
        (Cert::UnknownIssuer, "系统不信任证书签发者"),
        (Cert::Expired, "证书已过期"),
        (Cert::NotValidYet, "证书尚未生效"),
        (Cert::NotValidForName, "证书域名不匹配"),
        (Cert::Revoked, "证书已吊销"),
        (Cert::BadEncoding, "证书无效"),
    ] {
        let reason = failure_reason(&Error::Rustls(rustls::Error::InvalidCertificate(cert)));
        assert!(
            reason.starts_with("HTTPS 证书或握手验证失败（") && reason.contains(fragment),
            "{reason}"
        );
    }
    assert_eq!(
        failure_reason(&Error::Rustls(rustls::Error::NoCertificatesPresented)),
        "HTTPS 证书或握手验证失败（TLS 握手失败）"
    );
    assert!(failure_reason(&Error::Io(io::Error::new(
        io::ErrorKind::Other,
        rustls::Error::InvalidCertificate(Cert::Expired),
    )))
    .contains("证书已过期"));
    assert_eq!(
        failure_reason(&other(ConnectionFailure {
            stage: SetupStage::Tunnel,
            cause: Error::Timeout(Timeout::Connect),
        })),
        "建立代理隧道失败：连接时间已耗尽"
    );
    assert_eq!(
        failure_reason(&other(ConnectionFailure {
            stage: SetupStage::Socket,
            cause: Error::HostNotFound,
        })),
        "建立网络连接失败：找不到主机地址"
    );
    assert_eq!(
        failure_reason(&other(ConnectionFailure {
            stage: SetupStage::Tls,
            cause: Error::TlsRequired,
        })),
        "TLS 握手失败：HTTPS 证书或握手验证失败"
    );
}

#[test]
fn connect_status_extracts_only_the_status_code() {
    assert_eq!(connect_status("proxy server responded 502/Bad"), Some(502));
    assert_eq!(connect_status("proxy server responded 407"), None);
    assert_eq!(connect_status("proxy server responded nope/Bad"), None);
    assert_eq!(connect_status("boom"), None);
}

#[test]
fn valid_redirect_rejects_downgrade_and_credentials() {
    let parse = |value: &str| url::Url::parse(value).unwrap();
    let https = parse("https://example.invalid/a");
    let http = parse("http://example.invalid/a");
    assert!(valid_redirect(&http, &https));
    assert!(valid_redirect(&http, &parse("http://example.invalid/b")));
    assert!(valid_redirect(&https, &parse("https://example.invalid/b")));
    assert!(!valid_redirect(&https, &http), "HTTPS 不能降级为 HTTP");
    assert!(!valid_redirect(&http, &parse("ftp://example.invalid/b")));
    assert!(!valid_redirect(
        &http,
        &parse("https://user@example.invalid/b")
    ));
    assert!(!valid_redirect(
        &http,
        &parse("https://:pass@example.invalid/b")
    ));
    assert!(valid_redirect(
        &http,
        &parse("https://example.invalid:8443/b")
    ));
}
