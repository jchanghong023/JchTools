use std::sync::atomic::AtomicBool;
use std::time::Duration;

use jchtools_foundation::logging;
use ureq::http::Response;
use ureq::tls::{TlsConfig, TlsProvider};
use ureq::unversioned::{
    resolver::DefaultResolver,
    transport::{
        ConnectProxyConnector, ConnectionDetails, Connector, RustlsConnector, SocksConnector,
        TcpConnector,
    },
};
use ureq::{Agent, Body, Error};

use super::ensure_running;

pub(super) fn get(
    url: &str,
    proxy: Option<&str>,
    body_budget: Duration,
    cancel: &AtomicBool,
) -> Result<Body, String> {
    ensure_running(cancel)?;
    let endpoint = proxy.map(logging::safe_endpoint);
    let proxy = proxy
        .map(ureq::Proxy::new)
        .transpose()
        .map_err(|_| "无法解析更新检查所用的 Windows 系统代理")?;
    let request_id = logging::new_operation_id();
    let attempt = |number: u8, proxy: Option<ureq::Proxy>| {
        let started = std::time::Instant::now();
        let route = if proxy.is_some() { "proxy" } else { "direct" };
        let proxy_endpoint = proxy.as_ref().and(endpoint.as_deref());
        let _scope = tracing::info_span!("update_http", %request_id, attempt = number,
            method = "GET", target = %logging::safe_url(url), route, proxy_endpoint,
            client = "ureq/rustls", trust = "platform")
        .entered();
        tracing::info!(event = "update_request_started", "请求 CNB 正式版");
        let result = agent(proxy, body_budget).get(url).call();
        let elapsed_ms = logging::elapsed_ms(started);
        match &result {
            Ok(response) => tracing::info!(
                event = "update_response_received",
                http_status = response.status().as_u16(),
                elapsed_ms,
                "已收到更新响应"
            ),
            Err(error) => tracing::warn!(event = "update_request_failed",
                reason = %failure_reason(error), elapsed_ms, "更新请求失败"),
        }
        result
    };
    let via_proxy = proxy.is_some();
    match attempt(1, proxy) {
        Ok(response) => accept(response),
        Err(error) if via_proxy && proxy_connection_failed(&error) => {
            ensure_running(cancel)?;
            tracing::warn!(event = "update_proxy_retry", %request_id, decision = "direct",
                "代理连接失败，直连重试一次");
            attempt(2, None)
                .map_err(|e| failure_reason(&e))
                .and_then(accept)
                .map_err(|e| {
                    format!(
                        "CNB 代理连接失败（{}），直连重试失败（{e}）",
                        failure_reason(&error)
                    )
                })
        }
        Err(error) => {
            let route = if via_proxy {
                "经系统代理"
            } else {
                "直连"
            };
            Err(format!("{route}访问 CNB 失败：{}", failure_reason(&error)))
        }
    }
}

fn failure_reason(error: &Error) -> String {
    let error = match error {
        Error::Other(inner) => inner
            .downcast_ref::<ConnectionFailure>()
            .map_or(error, |e| &e.0),
        _ => error,
    };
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
        Error::Timeout(stage) => format!("网络超时（{stage}）"),
        // 锁定的 ureq 仅提供字符串原因。只取 CONNECT 状态码，不透传代理返回的文本。
        Error::ConnectProxyFailed(reason) => match reason
            .strip_prefix("proxy server responded ")
            .and_then(|text| text.split_once('/'))
            .and_then(|(status, _)| status.parse::<u16>().ok())
        {
            Some(407) => "代理要求身份验证（HTTP 407）".into(),
            Some(status) => format!("代理拒绝 CONNECT（HTTP {status}）"),
            None => "代理未建立 CONNECT 隧道".into(),
        },
        Error::Protocol(_) => "HTTP 协议错误".into(),
        _ => "无法建立连接或读取响应".into(),
    }
}

fn tls_reason(error: &rustls::Error) -> String {
    use rustls::CertificateError as Cert;
    let cause = match error {
        rustls::Error::InvalidCertificate(cert) => match cert {
            Cert::UnknownIssuer => "系统不信任证书签发者或证书链不完整",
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

fn accept(response: Response<Body>) -> Result<Body, String> {
    let status = response.status();
    if status.is_redirection() {
        // 仅允许精确的清单和安装包坐标，不跟随跳转。
        return Err("CNB 正式版仓库发生跳转，已停止更新检查".into());
    }
    if status != ureq::http::StatusCode::OK {
        return Err(format!("CNB 正式版仓库返回 HTTP {}", status.as_u16()));
    }
    Ok(response.into_body())
}

fn agent(proxy: Option<ureq::Proxy>, body_budget: Duration) -> Agent {
    // 显式指定代理或直连，避免继承进程环境代理。
    let config = Agent::config_builder()
        .https_only(true)
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_resolve(Some(Duration::from_secs(10)))
        // Windows 证书链验证本身可能等待 10 秒，给代理连接与握手保留时间。
        .timeout_connect(Some(Duration::from_secs(25)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_per_read(Some(Duration::from_secs(10)))
        .timeout_per_write(Some(Duration::from_secs(10)))
        .timeout_recv_body(Some(body_budget))
        .user_agent("JchTools-AppUpdate/1")
        .proxy(proxy)
        .tls_config(
            TlsConfig::builder()
                .provider(TlsProvider::Rustls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .unversioned_rustls_crypto_provider(crate::download_tls::ring_provider())
                .build(),
        )
        .build();
    // 仅标识 TLS 之前的连接失败。握手阶段的 I/O 故障不得触发直连回退。
    let connection =
        ().chain(SocksConnector::default())
            .chain(ConnectProxyConnector::default())
            .chain(TcpConnector::default());
    let connector = ConnectionStage(connection).chain(RustlsConnector::default());
    Agent::with_parts(config, connector, DefaultResolver::default())
}

#[derive(Debug)]
struct ConnectionStage<C>(C);

#[derive(Debug)]
struct ConnectionFailure(Error);

impl std::fmt::Display for ConnectionFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("连接阶段失败")
    }
}

impl std::error::Error for ConnectionFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

impl<C: Connector> Connector for ConnectionStage<C> {
    type Out = C::Out;

    fn connect(
        &self,
        details: &ConnectionDetails<'_>,
        chained: Option<()>,
    ) -> Result<Option<Self::Out>, Error> {
        self.0.connect(details, chained).map_err(|error| {
            if matches!(error, Error::Io(_) | Error::Timeout(ureq::Timeout::Connect)) {
                Error::Other(Box::new(ConnectionFailure(error)))
            } else {
                error
            }
        })
    }
}

fn proxy_connection_failed(error: &Error) -> bool {
    match error {
        Error::HostNotFound | Error::ConnectionFailed | Error::ConnectProxyFailed(_) => true,
        Error::Other(error) => error.is::<ConnectionFailure>(),
        _ => false,
    }
}

#[cfg(test)]
mod tests;
