//! P-09：应用自己的 HTTP 下载共用客户端。调用方负责来源、预算和取消。
use std::{
    io::ErrorKind,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use ureq::tls::{TlsConfig, TlsProvider};
use ureq::unversioned::{
    resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver},
    transport::{
        ConnectProxyConnector, ConnectionDetails, Connector, NextTimeout, RustlsConnector,
        SocksConnector, TcpConnector, Transport,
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
    cancelled: Option<Arc<AtomicBool>>,
    cancellation: Option<&'a DownloadCancellation>,
}

/// 一个串行下载任务的取消开关。可关闭正在等待响应头或响应体的连接；
/// DNS 与操作系统中尚未返回的连接建立仍受配置的超时限制。
#[derive(Default)]
pub struct DownloadCancellation {
    cancelled: Arc<AtomicBool>,
    agent: Mutex<Option<Agent>>,
}

impl DownloadCancellation {
    /// 与调用方共享停止标志；在途连接仍需调用 cancel 主动关闭。
    #[must_use]
    pub fn from_flag(cancelled: Arc<AtomicBool>) -> Self {
        Self { cancelled, agent: Mutex::new(None) }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let agent = self
            .agent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(agent) = agent {
            agent.shutdown();
        }
    }

    fn attach(&self, agent: &Agent) {
        let mut active = self
            .agent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.cancelled.load(Ordering::Acquire) {
            drop(active);
            agent.clone().shutdown();
        } else {
            *active = Some(agent.clone());
        }
    }
}

pub type Settings = ureq::config::ConfigBuilder<ureq::typestate::AgentScope>;

impl<'a> Download<'a> {
    #[must_use]
    pub fn new(url: &'a str, proxy: &crate::system_proxy::SystemProxy) -> Self {
        Self {
            endpoint: proxy.endpoint_for_url(url),
            ..Self::direct(url)
        }
    }

    /// 固定直连来源不读取或记录系统代理选择。
    #[must_use]
    pub fn direct(url: &'a str) -> Self {
        Self {
            url,
            endpoint: None,
            fallback: false,
            cancelled: None,
            cancellation: None,
        }
    }

    /// 使用调用方已有的停止标志，不在取消后启动新的连接或 CONNECT 重试。
    #[must_use]
    pub fn with_cancel_flag(mut self, cancelled: Arc<AtomicBool>) -> Self {
        self.cancelled = Some(cancelled);
        self.cancellation = None;
        self
    }

    /// 注册关闭在途连接的取消开关；其生命周期须覆盖响应体读取。
    #[must_use]
    pub fn with_cancellation(self, cancellation: &'a DownloadCancellation) -> Self {
        let mut request = self.with_cancel_flag(Arc::clone(&cancellation.cancelled));
        request.cancellation = Some(cancellation);
        request
    }

    /// 纯 HTTP 转发可能由代理直接返回 407；隧道建立后收到的状态属于目标。
    #[must_use]
    pub fn uses_http_forward_proxy(&self) -> bool {
        self.url
            .split_once("://")
            .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("http"))
            && self
                .endpoint()
                .is_some_and(|endpoint| endpoint.starts_with("http://"))
    }

    fn is_cancelled(&self) -> bool {
        cancelled(self.cancelled.as_deref())
    }

    fn attach_agent(&self, agent: &Agent) {
        if let Some(cancellation) = self.cancellation {
            cancellation.attach(agent);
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
        let agent = agent(self.config(settings)?, true, self.cancelled.clone());
        self.attach_agent(&agent);
        Ok(agent.get(self.url))
    }

    /// PM-07：复用下载的代理和平台证书策略，但不跳转、不重试、不回退。
    pub fn latency_probe(
        &self,
        timeout: Duration,
        user_agent: &str,
    ) -> Result<LatencyProbe<'a>, ProbeFailure> {
        self.latency_probe_with(timeout, user_agent, |config, retry| {
            agent(config, retry, None)
        })
    }

    fn latency_probe_with(
        &self,
        timeout: Duration,
        user_agent: &str,
        make_agent: impl FnOnce(ureq::config::Config, bool) -> Agent,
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
            agent: make_agent(config, false),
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
            .http_forward_proxy(self.uses_http_forward_proxy())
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
        self.get_with(settings, request_id, ensure_running, agent)
    }

    fn get_with(
        &mut self,
        settings: impl Fn() -> Settings,
        request_id: &str,
        ensure_running: impl Fn() -> Result<(), String>,
        make_agent: impl Fn(ureq::config::Config, bool, Option<Arc<AtomicBool>>) -> Agent,
    ) -> Result<ureq::http::Response<ureq::Body>, String> {
        let mut first = None;
        loop {
            ensure_running()?;
            if self.is_cancelled() {
                return Err("下载已取消".into());
            }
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
            let agent = make_agent(config, true, self.cancelled.clone());
            self.attach_agent(&agent);
            let result = agent.get(self.url).call();
            let elapsed_ms = crate::logging::elapsed_ms(started);
            if self.is_cancelled() {
                tracing::info!(
                    event = "download_request_cancelled",
                    elapsed_ms,
                    "下载请求已取消"
                );
                ensure_running()?;
                return Err("下载已取消".into());
            }
            let result = match result {
                Ok(response)
                    if self.uses_http_forward_proxy()
                        && response.status()
                            == ureq::http::StatusCode::PROXY_AUTHENTICATION_REQUIRED =>
                {
                    Err(Error::ConnectProxyFailed(
                        "proxy server responded 407/".into(),
                    ))
                }
                result => result,
            };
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
        self.head_with(|| {
            self.agent
                .head(self.url)
                .call()
                .map(|response| response.status().as_u16())
        })
    }

    fn head_with(
        &self,
        request_head: impl FnOnce() -> Result<u16, Error>,
    ) -> Result<(u16, Duration), ProbeFailure> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(ProbeFailure::cancelled());
        }
        let started = Instant::now();
        let response = request_head();
        let elapsed = started.elapsed();
        if self.cancelled.load(Ordering::Acquire) {
            return Err(ProbeFailure::cancelled());
        }
        response
            .map(|status| (status, elapsed))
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
    ProxyDns,
    Dns,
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
            Self::ProxyDns => "代理名称解析失败",
            Self::Dns => "目标名称解析失败",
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
        Error::HostNotFound => ProbeFailureKind::Dns,
        Error::ConnectionFailed if via_proxy => ProbeFailureKind::ProxyConnection,
        Error::ConnectionFailed => ProbeFailureKind::Connection,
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
            if let Some(dns) = inner.downcast_ref::<DnsFailure>() {
                return if dns.via_proxy {
                    ProbeFailureKind::ProxyDns
                } else {
                    ProbeFailureKind::Dns
                };
            }
            inner
                .downcast_ref::<ConnectionFailure>()
                .map_or(ProbeFailureKind::Other, |failure| match probe_failure_kind(
                    &failure.cause,
                    via_proxy,
                ) {
                    ProbeFailureKind::Dns if failure.stage == SetupStage::Tunnel => {
                        ProbeFailureKind::ProxyDns
                    }
                    ProbeFailureKind::Connection if failure.stage == SetupStage::Tunnel => {
                        ProbeFailureKind::ProxyConnection
                    }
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

fn cancelled(flag: Option<&AtomicBool>) -> bool {
    flag.is_some_and(|flag| flag.load(Ordering::Acquire))
}

fn agent(
    config: ureq::config::Config,
    retry_proxy_tunnel: bool,
    cancelled: Option<Arc<AtomicBool>>,
) -> Agent {
    // 仅标识 TLS 之前的连接失败。握手阶段的 I/O 故障不得触发直连回退。
    let connection =
        ().chain(SocksConnector::default())
            .chain(ConnectProxyConnector::default())
            .chain(TcpConnector::default());
    let connector = ConnectionStage {
        inner: connection,
        retry_proxy_tunnel,
        cancelled,
    }
    .chain(HandshakeStage(RustlsConnector::default()));
    Agent::with_parts(
        config,
        connector,
        DownloadResolver(DefaultResolver::default()),
    )
}

#[derive(Debug)]
struct DownloadResolver<R>(R);

impl<R: Resolver> Resolver for DownloadResolver<R> {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, Error> {
        self.0.resolve(uri, config, timeout).map_err(|cause| {
            if matches!(cause, Error::Io(_) | Error::HostNotFound) {
                let via_proxy = config.proxy().is_some_and(|proxy| proxy.uri() == uri);
                Error::Other(Box::new(DnsFailure { via_proxy, cause }))
            } else {
                cause
            }
        })
    }
}

#[derive(Debug)]
struct DnsFailure {
    via_proxy: bool,
    cause: Error,
}

impl std::fmt::Display for DnsFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let endpoint = if self.via_proxy { "代理" } else { "目标" };
        write!(formatter, "{endpoint}名称解析失败")
    }
}

impl std::error::Error for DnsFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

#[derive(Debug)]
struct ConnectionStage<C> {
    inner: C,
    retry_proxy_tunnel: bool,
    cancelled: Option<Arc<AtomicBool>>,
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
struct HandshakeStage<C>(C);

impl<T: Transport, C: Connector<T>> Connector<T> for HandshakeStage<C> {
    type Out = C::Out;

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
        if cancelled(self.cancelled.as_deref()) {
            return Err(Error::Io(ErrorKind::Interrupted.into()));
        }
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
            if cancelled(self.cancelled.as_deref()) {
                tracing::info!(
                    event = "proxy_connect_retry_cancelled",
                    status,
                    "下载已取消，不再建立代理隧道"
                );
                return Err(Error::Io(ErrorKind::Interrupted.into()));
            }
            // CONNECT 尚未建隧道，未发送业务请求。复用原 details，ureq 以
            // details.now 为起点扣除已耗时间，不能重置连接超时或递归重试。
            tracing::warn!(
                event = "proxy_connect_retry",
                status,
                connect_attempt = 2,
                "代理网关暂时不可用，在剩余连接时间内重新建立一次隧道"
            );
            if cancelled(self.cancelled.as_deref()) {
                return Err(Error::Io(ErrorKind::Interrupted.into()));
            }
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
            if matches!(error, Error::Io(_) | Error::Timeout(_) | Error::HostNotFound)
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
        Error::Other(error) => {
            error
                .downcast_ref::<ConnectionFailure>()
                .is_some_and(|failure| failure.stage != SetupStage::Tls)
                || error
                    .downcast_ref::<DnsFailure>()
                    .is_some_and(|failure| failure.via_proxy)
        }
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

/// 仅传输中断或超时允许代理响应体直连回退；不重试格式、证书或内容错误。
#[must_use]
pub fn body_transport_failed(error: &std::io::Error) -> bool {
    if let Some(error) = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<Error>())
    {
        return matches!(error, Error::Timeout(_))
            || matches!(error, Error::Io(error) if body_transport_failed(error));
    }
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
        .is_none()
        && matches!(
            error.kind(),
            ErrorKind::TimedOut
                | ErrorKind::WouldBlock
                | ErrorKind::UnexpectedEof
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
                | ErrorKind::NotConnected
                | ErrorKind::NetworkDown
                | ErrorKind::NetworkUnreachable
        )
}

/// 保留结构化读体原因，不透传可能包含请求或响应内容的错误原文。
#[must_use]
pub fn body_failure_reason(error: &std::io::Error) -> String {
    if let Some(error) = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<Error>())
    {
        failure_reason(error)
    } else {
        io_failure_reason(error)
    }
}

fn io_failure_reason(io: &std::io::Error) -> String {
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

#[must_use]
pub fn failure_reason(error: &Error) -> String {
    if let Error::Other(inner) = error {
        if let Some(failure) = inner.downcast_ref::<DnsFailure>() {
            return format!("{failure}：{}", failure_reason(&failure.cause));
        }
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
        Error::Io(io) => io_failure_reason(io),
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
mod tests;
#[cfg(test)]
mod tests_transport;
