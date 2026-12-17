use std::sync::atomic::AtomicBool;
use std::time::Duration;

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
    let proxy = proxy
        .map(ureq::Proxy::new)
        .transpose()
        .map_err(|_| "无法解析更新检查所用的 Windows 系统代理")?;
    let via_proxy = proxy.is_some();
    let mut result = request(url, proxy, body_budget);
    if via_proxy && result.as_ref().is_err_and(proxy_connection_failed) {
        ensure_running(cancel)?;
        result = request(url, None, body_budget);
    }
    let response = result.map_err(|error| match error {
        Error::Rustls(_) | Error::Tls(_) => "CNB 正式版仓库的 HTTPS 证书或握手验证失败",
        Error::Io(error)
            if error
                .get_ref()
                .is_some_and(<dyn std::error::Error + Send + Sync>::is::<rustls::Error>) =>
        {
            "CNB 正式版仓库的 HTTPS 证书或握手验证失败"
        }
        Error::Timeout(_) => "访问 CNB 正式版仓库超时",
        _ => "无法连接 CNB 正式版仓库，请检查网络或系统代理",
    })?;
    accept(response)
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

fn request(
    url: &str,
    proxy: Option<ureq::Proxy>,
    body_budget: Duration,
) -> Result<Response<Body>, Error> {
    // 显式指定代理或直连，避免继承进程环境代理。
    let config = Agent::config_builder()
        .https_only(true)
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_resolve(Some(Duration::from_secs(10)))
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_per_read(Some(Duration::from_secs(10)))
        .timeout_per_write(Some(Duration::from_secs(10)))
        .timeout_recv_body(Some(body_budget))
        .user_agent("JchTools-AppUpdate/1")
        .proxy(proxy)
        .tls_config(
            TlsConfig::builder()
                .provider(TlsProvider::Rustls)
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
        .get(url)
        .call()
}

#[derive(Debug)]
struct ConnectionStage<C>(C);

#[derive(Debug)]
struct ConnectionFailure;

impl std::fmt::Display for ConnectionFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("代理连接阶段失败")
    }
}

impl std::error::Error for ConnectionFailure {}

impl<C: Connector> Connector for ConnectionStage<C> {
    type Out = C::Out;

    fn connect(
        &self,
        details: &ConnectionDetails<'_>,
        chained: Option<()>,
    ) -> Result<Option<Self::Out>, Error> {
        self.0.connect(details, chained).map_err(|error| {
            if matches!(error, Error::Io(_) | Error::Timeout(ureq::Timeout::Connect)) {
                Error::Other(Box::new(ConnectionFailure))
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
