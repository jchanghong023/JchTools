//! P-09：应用自己的 HTTP 下载共用客户端。调用方负责来源、预算和取消。
use std::{
    io::ErrorKind,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use ureq::tls::{TlsConfig, TlsProvider};
use ureq::unversioned::{
    resolver::DefaultResolver,
    transport::{
        ConnectProxyConnector, ConnectionDetails, Connector, RustlsConnector, SocksConnector,
        TcpConnector, Transport,
    },
};
use ureq::{Agent, Error, Timeout};

fn tls_config() -> TlsConfig {
    #[allow(deprecated)]
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(provider)
        .build()
}

/// 一次请求只绑定一个目标。重定向必须新建请求，按新目标重新匹配代理例外。
pub struct Download<'a> {
    url: &'a str,
    endpoint: Option<String>,
    fallback: bool,
}

pub type Settings = ureq::config::ConfigBuilder<ureq::typestate::AgentScope>;

impl<'a> Download<'a> {
    #[must_use]
    pub fn new(url: &'a str, proxy: &crate::system_proxy::SystemProxy) -> Self {
        Self {
            url,
            endpoint: proxy.endpoint_for_url(url),
            fallback: false,
        }
    }

    #[must_use]
    pub fn url(&self) -> &str {
        self.url
    }

    #[must_use]
    pub fn endpoint(&self) -> Option<&str> {
        self.endpoint.as_deref()
    }

    #[must_use]
    pub fn route(&self) -> &'static str {
        if self.fallback {
            "direct_fallback"
        } else if self.endpoint.is_some() {
            "proxy"
        } else {
            "direct"
        }
    }

    #[must_use]
    pub fn is_fallback(&self) -> bool {
        self.fallback
    }

    /// 代理连接或流式传输失败时使用。初始直连和已经回退的请求都不会再次回退。
    #[must_use]
    pub fn fallback_once(&mut self) -> bool {
        if self.endpoint.take().is_none() {
            return false;
        }
        self.fallback = true;
        true
    }

    /// 仅供需要在读取响应体时一并处理回退的流式下载使用。
    pub fn request(
        &self,
        settings: Settings,
    ) -> Result<ureq::RequestBuilder<ureq::typestate::WithoutBody>, Error> {
        Ok(agent(self.config(settings)?, true).get(self.url))
    }

    /// PM-07：复用下载的代理和平台证书策略，但不跳转、不重试、不回退。
    pub fn latency_probe(
        &self,
        timeout: Duration,
        user_agent: &str,
    ) -> Result<LatencyProbe<'a>, ProbeFailure> {
        let config = self
            .config(
                Agent::config_builder()
                    .https_only(true)
                    .timeout_global(Some(timeout))
                    .timeout_resolve(Some(timeout))
                    .timeout_connect(Some(timeout))
                    .max_idle_connections(0)
                    .user_agent(user_agent),
            )
            .map_err(|_| ProbeFailure {
                kind: ProbeFailureKind::Other,
                detail: "无法解析 Windows 系统代理".into(),
            })?;
        Ok(LatencyProbe {
            agent: agent(config, false),
            url: self.url,
            via_proxy: self.endpoint.is_some(),
            cancelled: AtomicBool::new(false),
        })
    }

    /// 实际生效的配置，便于离线核对选路、超时和信任策略。
    pub fn config(&self, settings: Settings) -> Result<ureq::config::Config, Error> {
        let proxy = self.endpoint().map(ureq::Proxy::new).transpose()?;
        Ok(settings
            .proxy(proxy)
            .tls_config(tls_config())
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .build())
    }

    /// 常规 GET 统一处理代理连接回退、取消和脱敏诊断。调用方检查 HTTP 状态与内容。
    pub fn get(
        &mut self,
        settings: impl Fn() -> Settings,
        request_id: &str,
        ensure_running: impl Fn() -> Result<(), String>,
    ) -> Result<ureq::http::Response<ureq::Body>, String> {
        let mut first = None;
        loop {
            ensure_running()?;
            let attempt = 1 + u8::from(self.fallback);
            let route = self.route();
            let started = std::time::Instant::now();
            let config = self
                .config(settings())
                .map_err(|_| "无法解析 Windows 系统代理")?;
            let timeouts = config.timeouts();
            let _scope = tracing::info_span!("download_http", request_id, attempt, route,
                method = "GET", target = %crate::logging::safe_endpoint(self.url),
                proxy_endpoint = self.endpoint().map(crate::logging::safe_endpoint),
                trust = "platform", resolve_timeout = ?timeouts.resolve, connect_timeout = ?timeouts.connect,
                headers_timeout = ?timeouts.recv_response, body_timeout = ?timeouts.recv_body,
                per_read_timeout = ?config.timeout_per_read(), per_write_timeout = ?config.timeout_per_write())
            .entered();
            tracing::info!(event = "download_request_started", "下载请求开始");
            let result = agent(config, true).get(self.url).call();
            let elapsed_ms = crate::logging::elapsed_ms(started);
            match result {
                Ok(response) => {
                    if let Some(cause) = first {
                        if !response.status().is_success() && !response.status().is_redirection() {
                            tracing::error!(
                                event = "download_response_received",
                                stage = "response_status",
                                http_status = response.status().as_u16(),
                                elapsed_ms,
                                "直连重试返回失败状态"
                            );
                            return Err(format!(
                                "代理连接失败（{cause}），直连返回 HTTP {}",
                                response.status().as_u16()
                            ));
                        }
                    }
                    tracing::info!(
                        event = "download_response_received",
                        status = response.status().as_u16(),
                        elapsed_ms,
                        "收到下载响应"
                    );
                    return Ok(response);
                }
                Err(error) => {
                    let reason = failure_reason(&error);
                    tracing::warn!(event = "download_request_failed", %reason, elapsed_ms, "下载请求失败");
                    if proxy_connection_failed(&error) && self.fallback_once() {
                        tracing::warn!(
                            event = "download_proxy_retry",
                            decision = "direct",
                            "代理连接失败，直连重试一次"
                        );
                        first = Some(reason);
                        continue;
                    }
                    return Err(match first {
                        Some(cause) => format!("代理连接失败（{cause}），直连重试失败（{reason}）"),
                        None if self.endpoint.is_some() => format!("经系统代理访问失败：{reason}"),
                        None => format!("直连失败：{reason}"),
                    });
                }
            }
        }
    }
}

/// 一次性 HTTPS 响应头测速。关闭 Agent 会中断在途连接和握手；DNS 和正在
/// 建立的 TCP 连接由解析、连接与全局超时共同限制。
pub struct LatencyProbe<'a> {
    agent: Agent,
    url: &'a str,
    via_proxy: bool,
    cancelled: AtomicBool,
}

impl LatencyProbe<'_> {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.agent.clone().shutdown();
    }

    /// 以完整响应头到达计时，不下载正文；HTTP 状态码不视为网络错误。
    pub fn head(&self) -> Result<(u16, Duration), ProbeFailure> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(ProbeFailure::cancelled());
        }
        let started = Instant::now();
        let response = self.agent.head(self.url).call();
        let elapsed = started.elapsed();
        if self.cancelled.load(Ordering::Acquire) {
            return Err(ProbeFailure::cancelled());
        }
        response
            .map(|response| (response.status().as_u16(), elapsed))
            .map_err(|error| ProbeFailure {
                kind: probe_failure_kind(&error, self.via_proxy),
                detail: failure_reason(&error),
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeFailureKind {
    Cancelled,
    Timeout,
    ProxyConnection,
    Connection,
    Certificate,
    Other,
}

impl ProbeFailureKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Cancelled => "已取消",
            Self::Timeout => "超时",
            Self::ProxyConnection => "代理连接失败",
            Self::Connection => "连接失败",
            Self::Certificate => "证书错误",
            Self::Other => "其他错误",
        }
    }
}

#[derive(Debug)]
pub struct ProbeFailure {
    pub kind: ProbeFailureKind,
    /// 仅由结构化错误生成，不含请求、响应或代理配置原文。
    pub detail: String,
}

impl ProbeFailure {
    fn cancelled() -> Self {
        Self {
            kind: ProbeFailureKind::Cancelled,
            detail: "已关闭测速连接".into(),
        }
    }
}

fn probe_failure_kind(error: &Error, via_proxy: bool) -> ProbeFailureKind {
    let certificate = |error: &rustls::Error| {
        matches!(
            error,
            rustls::Error::InvalidCertificate(_) | rustls::Error::NoCertificatesPresented
        )
    };
    match error {
        Error::Timeout(_) => ProbeFailureKind::Timeout,
        Error::Io(io) if matches!(io.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
            ProbeFailureKind::Timeout
        }
        Error::Rustls(error) if certificate(error) => ProbeFailureKind::Certificate,
        Error::Io(io)
            if io
                .get_ref()
                .and_then(|source| source.downcast_ref::<rustls::Error>())
                .is_some_and(certificate) =>
        {
            ProbeFailureKind::Certificate
        }
        Error::ConnectProxyFailed(_) => ProbeFailureKind::ProxyConnection,
        Error::HostNotFound | Error::ConnectionFailed if via_proxy => {
            ProbeFailureKind::ProxyConnection
        }
        Error::HostNotFound | Error::ConnectionFailed => ProbeFailureKind::Connection,
        Error::Io(io)
            if matches!(
                io.kind(),
                ErrorKind::ConnectionRefused
                    | ErrorKind::HostUnreachable
                    | ErrorKind::NetworkUnreachable
            ) =>
        {
            ProbeFailureKind::Connection
        }
        Error::Other(inner) => {
            inner
                .downcast_ref::<ConnectionFailure>()
                .map_or(ProbeFailureKind::Other, |failure| match probe_failure_kind(
                    &failure.cause,
                    via_proxy,
                ) {
                    ProbeFailureKind::Other => match failure.stage {
                        SetupStage::Socket => ProbeFailureKind::Connection,
                        SetupStage::Tunnel => ProbeFailureKind::ProxyConnection,
                        SetupStage::Tls => ProbeFailureKind::Other,
                    },
                    kind => kind,
                })
        }
        _ => ProbeFailureKind::Other,
    }
}

fn agent(config: ureq::config::Config, retry_proxy_tunnel: bool) -> Agent {
    // 仅标识 TLS 之前的连接失败。握手阶段的 I/O 故障不得触发直连回退。
    let connection =
        ().chain(SocksConnector::default())
            .chain(ConnectProxyConnector::default())
            .chain(TcpConnector::default());
    let connector = ConnectionStage {
        inner: connection,
        retry_proxy_tunnel,
    }
    .chain(HandshakeStage(RustlsConnector::default()));
    #[cfg(feature = "realtest")]
    let resolver = ObservedResolver(DefaultResolver::default());
    #[cfg(not(feature = "realtest"))]
    let resolver = DefaultResolver::default();
    Agent::with_parts(config, connector, resolver)
}

#[cfg(feature = "realtest")]
#[derive(Debug)]
struct ObservedResolver(DefaultResolver);

#[cfg(feature = "realtest")]
impl ureq::unversioned::resolver::Resolver for ObservedResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, Error> {
        let result = self.0.resolve(uri, config, timeout);
        tracing::debug!(
            event = "download_dns_finished",
            success = result.is_ok(),
            literal = uri.host().is_some_and(|host| {
                host.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok()
            }),
            proxy_endpoint = config.proxy().is_some_and(|proxy| proxy.uri() == uri),
            "系统解析阶段结束"
        );
        result
    }
}

#[derive(Debug)]
struct ConnectionStage<C> {
    inner: C,
    retry_proxy_tunnel: bool,
}

#[derive(Debug)]
struct ConnectionFailure {
    stage: SetupStage,
    cause: Error,
}

#[derive(Debug, PartialEq, Eq)]
enum SetupStage {
    Socket,
    Tunnel,
    Tls,
}

impl SetupStage {
    fn description(&self) -> &'static str {
        match self {
            Self::Socket => "建立网络连接",
            Self::Tunnel => "建立代理隧道",
            Self::Tls => "TLS 握手",
        }
    }
}

impl std::fmt::Display for ConnectionFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}失败", self.stage.description())
    }
}

impl std::error::Error for ConnectionFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

// 在实际握手处标记超时，不能仅按 Timeout::Connect 判断是否允许直连。
#[derive(Debug)]
struct HandshakeStage(RustlsConnector);

impl<T: Transport> Connector<T> for HandshakeStage {
    type Out = <RustlsConnector as Connector<T>>::Out;

    fn connect(
        &self,
        details: &ConnectionDetails<'_>,
        chained: Option<T>,
    ) -> Result<Option<Self::Out>, Error> {
        if !details.needs_tls() {
            return self.0.connect(details, chained);
        }
        let started = std::time::Instant::now();
        let result = self.0.connect(details, chained);
        tracing::debug!(
            event = "download_tls_finished",
            success = result.as_ref().is_ok_and(Option::is_some),
            elapsed_ms = crate::logging::elapsed_ms(started),
            "TLS 握手结束"
        );
        result.map_err(|cause| match cause {
            Error::Timeout(_) => Error::Other(Box::new(ConnectionFailure {
                stage: SetupStage::Tls,
                cause,
            })),
            _ => cause,
        })
    }
}

impl<C: Connector> Connector for ConnectionStage<C> {
    type Out = C::Out;

    fn connect(
        &self,
        details: &ConnectionDetails<'_>,
        chained: Option<()>,
    ) -> Result<Option<Self::Out>, Error> {
        let started = std::time::Instant::now();
        let via_proxy = details.config.proxy().is_some();
        let mut result = self.inner.connect(details, chained);
        let retry_status = match &result {
            Err(Error::ConnectProxyFailed(reason)) if self.retry_proxy_tunnel => {
                connect_status(reason).filter(|status| (502..=504).contains(status))
            }
            _ => None,
        };
        if let Some(status) = retry_status {
            // CONNECT 尚未建隧道，未发送业务请求。复用原 details，ureq 以
            // details.now 为起点扣除已耗时间，不能重置连接超时或递归重试。
            tracing::warn!(
                event = "proxy_connect_retry",
                status,
                connect_attempt = 2,
                "代理网关暂时不可用，在剩余连接时间内重新建立一次隧道"
            );
            result = self.inner.connect(details, None);
            tracing::info!(
                event = "proxy_connect_retry_completed",
                connect_attempt = 2,
                connected = result.is_ok(),
                "代理重连结束"
            );
        }
        if let Err(Error::ConnectProxyFailed(reason)) = &result {
            tracing::warn!(
                event = "download_proxy_connect_refused",
                status = connect_status(reason),
                "代理未建立 CONNECT 隧道"
            );
        }
        let stage = if via_proxy {
            SetupStage::Tunnel
        } else {
            SetupStage::Socket
        };
        tracing::debug!(event = "download_connection_finished", stage = ?stage, success = result.is_ok(),
            elapsed_ms = crate::logging::elapsed_ms(started), "网络连接阶段结束");
        result.map_err(|error| {
            if matches!(error, Error::Io(_) | Error::Timeout(_))
                || (!self.retry_proxy_tunnel && via_proxy && matches!(error, Error::Protocol(_)))
            {
                Error::Other(Box::new(ConnectionFailure {
                    stage,
                    cause: error,
                }))
            } else {
                error
            }
        })
    }
}

#[must_use]
pub fn proxy_connection_failed(error: &Error) -> bool {
    match error {
        Error::HostNotFound | Error::ConnectionFailed | Error::ConnectProxyFailed(_) => true,
        Error::Other(error) => error
            .downcast_ref::<ConnectionFailure>()
            .is_some_and(|failure| failure.stage != SetupStage::Tls),
        _ => false,
    }
}

/// 只接受 HTTP(S) 地址，禁止降级或从跳转地址引入凭据。
#[must_use]
pub fn valid_redirect(source: &url::Url, target: &url::Url) -> bool {
    (target.scheme() == "https" || (source.scheme() == "http" && target.scheme() == "http"))
        && target.host_str().is_some()
        && target.username().is_empty()
        && target.password().is_none()
}

#[must_use]
pub fn tls_failed(error: &Error) -> bool {
    match error {
        Error::Rustls(_) | Error::Tls(_) | Error::TlsRequired => true,
        Error::Io(io) => io
            .get_ref()
            .and_then(|e| e.downcast_ref::<rustls::Error>())
            .is_some(),
        _ => false,
    }
}

#[must_use]
pub fn failure_reason(error: &Error) -> String {
    if let Error::Other(inner) = error {
        if let Some(failure) = inner.downcast_ref::<ConnectionFailure>() {
            return format!(
                "{}失败：{}",
                failure.stage.description(),
                failure_reason(&failure.cause)
            );
        }
    }
    match error {
        Error::Rustls(tls) => tls_reason(tls),
        Error::Tls(_) | Error::TlsRequired => "HTTPS 证书或握手验证失败".into(),
        Error::Io(io) => {
            if let Some(tls) = io
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<rustls::Error>())
            {
                return tls_reason(tls);
            }
            match io.raw_os_error() {
                Some(code) => format!("网络 I/O 失败（系统错误 {code}）"),
                None => format!("网络 I/O 失败（{:?}）", io.kind()),
            }
        }
        Error::HostNotFound => "找不到主机地址".into(),
        Error::Timeout(Timeout::PerRead) => "单次读取超时".into(),
        Error::Timeout(Timeout::PerWrite) => "单次写入超时".into(),
        Error::Timeout(Timeout::Connect) => "连接时间已耗尽".into(),
        Error::Timeout(Timeout::Resolve) => "解析主机地址超时".into(),
        Error::Timeout(Timeout::RecvResponse) => "等待 HTTP 响应头超时".into(),
        Error::Timeout(Timeout::RecvBody) => "读取响应体超时".into(),
        Error::Timeout(stage) => format!("网络超时（{stage}）"),
        Error::ConnectProxyFailed(reason) => match connect_status(reason) {
            Some(407) => "代理要求身份验证（HTTP 407）".into(),
            Some(status) => format!("代理拒绝 CONNECT（HTTP {status}）"),
            None => "代理未建立 CONNECT 隧道".into(),
        },
        Error::Protocol(_) => "HTTP 协议错误".into(),
        _ => "无法建立连接或读取响应".into(),
    }
}

// 锁定的 ureq 仅提供字符串原因。只取 CONNECT 状态码，不透传代理返回的文本。
fn connect_status(reason: &str) -> Option<u16> {
    reason
        .strip_prefix("proxy server responded ")?
        .split_once('/')?
        .0
        .parse()
        .ok()
}

fn tls_reason(error: &rustls::Error) -> String {
    use rustls::CertificateError as Cert;
    let cause = match error {
        rustls::Error::InvalidCertificate(cert) => match cert {
            Cert::UnknownIssuer => "系统不信任证书签发者或证书链不完整，请检查系统时间和企业根证书",
            Cert::Expired | Cert::ExpiredContext { .. } => "证书已过期",
            Cert::NotValidYet | Cert::NotValidYetContext { .. } => "证书尚未生效",
            Cert::NotValidForName | Cert::NotValidForNameContext { .. } => "证书域名不匹配",
            Cert::Revoked => "证书已吊销",
            _ => "证书无效",
        },
        _ => "TLS 握手失败",
    };
    format!("HTTPS 证书或握手验证失败（{cause}）")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{self, BufRead, BufReader, Write},
        net::TcpListener,
        thread,
    };

    // PM-07：本地代理返回 502 时，测速在第一次 CONNECT 结束，不消耗重连预算。
    #[test]
    fn proxy_latency_stops_after_first_connect_refusal() -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let endpoint = format!("https={}", listener.local_addr()?);
        let proxy =
            crate::system_proxy::SystemProxy::from_registry_values(1, Some(&endpoint), None);
        let download = Download::new("https://example.invalid/", &proxy);
        assert!(download.endpoint().is_some());
        let budget = Duration::from_secs(2);
        let fixture = thread::spawn(move || -> io::Result<TcpListener> {
            let deadline = Instant::now() + budget;
            let (mut stream, _) = loop {
                match listener.accept() {
                    Err(error)
                        if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(2));
                    }
                    result => break result?,
                }
            };
            stream.set_read_timeout(Some(budget))?;
            let mut request = BufReader::new(&stream);
            let mut line = String::new();
            while request.read_line(&mut line)? != 0 && line != "\r\n" {
                line.clear();
            }
            stream.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")?;
            Ok(listener)
        });
        let Ok(probe) = download.latency_probe(budget, "JchTools-Test") else {
            panic!("本地测速客户端配置失败");
        };
        let result = probe.head();
        let Ok(listener) = fixture.join() else {
            panic!("本地代理夹具异常退出");
        };
        let listener = listener?;
        let Err(failure) = result else {
            panic!("CONNECT 拒绝不能视为收到目标响应");
        };
        assert_eq!(failure.kind, ProbeFailureKind::ProxyConnection);
        assert!(failure.detail.contains("502"));
        assert!(matches!(listener.accept(), Err(error) if error.kind() == ErrorKind::WouldBlock));
        Ok(())
    }
}
