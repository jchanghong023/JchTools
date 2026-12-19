//! In-memory HTTP transport; only the socket, resolver and handshake are replaced.
#![allow(clippy::unwrap_used)]

use super::*;
use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};
use ureq::config::Config;
use ureq::http::Uri;
use ureq::unversioned::resolver::{ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{Buffers, LazyBuffers, NextTimeout};

#[derive(Debug)]
struct FixtureResolver;

impl Resolver for FixtureResolver {
    fn resolve(&self, _: &Uri, _: &Config, _: NextTimeout) -> Result<ResolvedSocketAddrs, Error> {
        let mut addresses = self.empty();
        addresses.push("192.0.2.1:443".parse().unwrap());
        Ok(addresses)
    }
}

#[derive(Debug)]
struct ResponseTransport {
    buffers: LazyBuffers,
    response: Option<&'static [u8]>,
}

impl Transport for ResponseTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }
    fn transmit_output(&mut self, _: usize, _: NextTimeout) -> Result<(), Error> {
        Ok(())
    }
    fn await_input(&mut self, _: NextTimeout) -> Result<bool, Error> {
        let Some(bytes) = self.response.take() else {
            return Ok(false);
        };
        self.buffers.input_append_buf()[..bytes.len()].copy_from_slice(bytes);
        self.buffers.input_appended(bytes.len());
        Ok(true)
    }
    fn is_open(&mut self) -> bool {
        self.response.is_some()
    }
    fn is_tls(&self) -> bool {
        true
    }
}

type ConnectionStep = (bool, Result<&'static [u8], Error>);

#[derive(Debug, Clone)]
struct Script(Arc<Mutex<VecDeque<ConnectionStep>>>);

impl Script {
    fn new(steps: impl IntoIterator<Item = ConnectionStep>) -> Self {
        Self(Arc::new(Mutex::new(steps.into_iter().collect())))
    }
    fn finished(&self) -> bool {
        self.0.lock().unwrap().is_empty()
    }
    fn agent(&self, config: Config, retry_proxy_tunnel: bool) -> Agent {
        Agent::with_parts(
            config,
            ConnectionStage {
                inner: self.clone(),
                retry_proxy_tunnel,
            },
            FixtureResolver,
        )
    }
}

impl Connector for Script {
    type Out = ResponseTransport;

    fn connect(
        &self,
        details: &ConnectionDetails<'_>,
        _: Option<()>,
    ) -> Result<Option<Self::Out>, Error> {
        let (expect_proxy, outcome) = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected extra connection");
        assert_eq!(details.config.proxy().is_some(), expect_proxy);
        Ok(Some(ResponseTransport {
            buffers: LazyBuffers::new(1024, 1024),
            response: Some(outcome?),
        }))
    }
}

const OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\ncontent";
const GONE: &[u8] = b"HTTP/1.1 410 Gone\r\nContent-Length: 0\r\n\r\n";
const MOVED: &[u8] =
    b"HTTP/1.1 302 Found\r\nLocation: https://other.invalid/\r\nContent-Length: 0\r\n\r\n";

fn refused(status: u16) -> Error {
    Error::ConnectProxyFailed(format!("proxy server responded {status}/private detail"))
}

fn download() -> Download<'static> {
    let proxy =
        crate::system_proxy::SystemProxy::from_registry_values(1, Some("proxy.invalid:8080"), None);
    Download::new("https://origin.invalid/file", &proxy)
}

fn get(
    download: &mut Download<'_>,
    script: &Script,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    download.get_with(
        Agent::config_builder,
        "fixture",
        || Ok(()),
        |config, retry| script.agent(config, retry),
    )
}

#[test]
fn transient_connect_refusal_retries_proxy_before_any_direct_fallback() {
    let script = Script::new([(true, Err(refused(503))), (true, Ok(OK))]);
    let mut request = download();
    let mut response = get(&mut request, &script).unwrap();
    assert_eq!(response.body_mut().read_to_string().unwrap(), "content");
    assert!(!request.is_fallback());
    assert!(script.finished());
}

#[test]
fn direct_retry_preserves_redirects_but_reports_failure_status_with_original_proxy_cause() {
    for (raw, status) in [(MOVED, 302), (GONE, 410)] {
        let script = Script::new([
            (true, Err(refused(502))),
            (true, Err(refused(504))),
            (false, Ok(raw)),
        ]);
        let mut request = download();
        let result = get(&mut request, &script);
        if status == 302 {
            assert_eq!(result.unwrap().status().as_u16(), status);
        } else {
            let error = result.unwrap_err();
            assert!(
                error.contains("HTTP 504") && error.contains("HTTP 410"),
                "{error}"
            );
            assert!(!error.contains("private detail"), "{error}");
        }
        assert!(request.is_fallback());
        assert!(script.finished());
    }
}

#[test]
fn transport_errors_distinguish_single_direct_retry_proxy_and_direct_failures() {
    let timed_out = || Error::Timeout(Timeout::Connect);
    let script = Script::new([(true, Err(timed_out())), (false, Err(Error::HostNotFound))]);
    let error = get(&mut download(), &script).unwrap_err();
    assert!(
        error.contains("建立代理隧道失败：连接时间已耗尽") && error.contains("找不到主机地址"),
        "{error}"
    );
    assert!(script.finished());

    let script = Script::new([(true, Err(Error::TlsRequired))]);
    let mut request = download();
    let error = get(&mut request, &script).unwrap_err();
    assert!(
        error.starts_with("经系统代理访问失败") && error.contains("证书"),
        "{error}"
    );
    assert!(!request.is_fallback());

    let script = Script::new([(
        false,
        Err(Error::Io(io::ErrorKind::ConnectionRefused.into())),
    )]);
    let mut direct = Download::new(
        "https://origin.invalid/file",
        &crate::system_proxy::SystemProxy::default(),
    );
    let error = get(&mut direct, &script).unwrap_err();
    assert!(error.starts_with("直连失败：建立网络连接失败"), "{error}");
    assert!(error.contains("ConnectionRefused"), "{error}");
}

#[test]
fn probe_refused_connect_ends_without_retry_and_status_responses_keep_their_status() {
    let request = download();
    let script = Script::new([(true, Err(refused(502))), (true, Ok(GONE))]);
    let probe = request
        .latency_probe_with(Duration::from_secs(1), "fixture", |config, retry| {
            script.agent(config, retry)
        })
        .unwrap();
    let failure = probe.head().unwrap_err();
    assert_eq!(failure.kind, ProbeFailureKind::ProxyConnection);
    assert!(failure.detail.contains("502") && !failure.detail.contains("private detail"));
    assert_eq!(probe.head().unwrap().0, 410);
    assert!(script.finished());
    let failure = probe
        .head_with(|| {
            probe.cancel();
            Ok(200)
        })
        .unwrap_err();
    assert_eq!(failure.kind, ProbeFailureKind::Cancelled);
}

#[test]
fn normal_http_status_and_malformed_response_do_not_trigger_a_direct_retry() {
    let mut request = download();
    let script = Script::new([(true, Ok(GONE))]);
    assert_eq!(get(&mut request, &script).unwrap().status().as_u16(), 410);
    assert!(script.finished());
    assert!(!request.is_fallback());

    const MALFORMED: &[u8] = b"nonsense reply\r\n\r\n";
    let script = Script::new([(true, Ok(MALFORMED))]);
    let error = get(&mut request, &script).unwrap_err();
    assert!(
        error.starts_with("经系统代理访问失败：HTTP 协议错误"),
        "{error}"
    );
    assert!(script.finished());
    assert!(!request.is_fallback());
}

#[test]
fn malformed_configured_proxy_cannot_silently_bypass_proxy_or_leak_configuration() {
    let proxy =
        crate::system_proxy::SystemProxy::from_registry_values(1, Some("[broken-ipv6:443"), None);
    let mut request = Download::new("https://origin.invalid/file", &proxy);
    let error = request
        .get_with(
            Agent::config_builder,
            "fixture",
            || Ok(()),
            |_, _| panic!("无效代理配置不能发出请求"),
        )
        .unwrap_err();
    assert_eq!(error, "无法解析 Windows 系统代理");
    assert!(!error.contains("broken-ipv6"));
    assert!(!request.is_fallback());
}

#[test]
fn cancellation_between_proxy_failure_and_direct_attempt_prevents_any_second_connection() {
    let attempts = std::cell::Cell::new(0);
    let mut request = download();
    let script = Script::new([(true, Err(refused(407)))]);
    let result = request.get_with(
        Agent::config_builder,
        "fixture",
        || {
            attempts.set(attempts.get() + 1);
            if attempts.get() == 1 {
                Ok(())
            } else {
                Err("cancelled by caller".into())
            }
        },
        |config, retry| script.agent(config, retry),
    );
    assert_eq!(result.unwrap_err(), "cancelled by caller");
    assert!(script.finished());
    assert_eq!(attempts.get(), 2);
}

#[derive(Debug)]
struct TimeoutHandshake;

impl Connector<ResponseTransport> for TimeoutHandshake {
    type Out = ResponseTransport;

    fn connect(
        &self,
        _: &ConnectionDetails<'_>,
        _: Option<ResponseTransport>,
    ) -> Result<Option<Self::Out>, Error> {
        Err(Error::Timeout(Timeout::Connect))
    }
}

#[test]
fn handshake_timeout_is_not_a_proxy_fallback_and_plain_http_is_not_labelled_tls() {
    for (url, https) in [
        ("https://origin.invalid/", true),
        ("http://origin.invalid/", false),
    ] {
        let script = Script::new([(true, Ok(OK))]);
        let proxy = crate::system_proxy::SystemProxy::from_registry_values(
            1,
            Some("proxy.invalid:8080"),
            None,
        );
        let mut request = Download::new(url, &proxy);
        let error = request
            .get_with(
                Agent::config_builder,
                "fixture",
                || Ok(()),
                |config, _| {
                    Agent::with_parts(
                        config,
                        script.clone().chain(HandshakeStage(TimeoutHandshake)),
                        FixtureResolver,
                    )
                },
            )
            .unwrap_err();
        assert!(!request.is_fallback());
        assert!(script.finished());
        assert_eq!(error.contains("TLS 握手"), https, "{error}");
        assert!(error.contains("连接时间已耗尽"), "{error}");
    }
}
