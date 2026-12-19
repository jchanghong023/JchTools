use std::sync::atomic::AtomicBool;
use std::time::Duration;

use jchtools_foundation::download_http::{Download, Settings};
use jchtools_foundation::logging;
use ureq::http::Response;
use ureq::{Agent, Body};

use super::ensure_running;

pub(super) type Sender<'a> = dyn FnMut(
    &mut Download<'_>,
    &dyn Fn() -> Settings,
    &str,
    &dyn Fn() -> Result<(), String>,
) -> Result<Response<Body>, String> + 'a;

pub(super) fn receive(
    url: &str,
    proxy: &jchtools_foundation::system_proxy::SystemProxy,
    body_budget: Duration,
    cancel: &AtomicBool,
    send: &mut Sender<'_>,
) -> Result<Body, String> {

    let request_id = logging::new_operation_id();
    let response = send(
        &mut Download::new(url, proxy),
        &|| settings(body_budget),
        &request_id,
        &|| ensure_running(cancel),
    )
    .map_err(|reason| format!("CNB 更新请求未完成：{reason}"))?;
    accept(response)
}

pub(super) fn send_http(
    download: &mut Download<'_>,
    settings: &dyn Fn() -> Settings,
    request_id: &str,
    ensure_running: &dyn Fn() -> Result<(), String>,
) -> Result<Response<Body>, String> {
    download.get(settings, request_id, ensure_running)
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

fn settings(body_budget: Duration) -> Settings {
    // ureq 在整个连接、握手和响应头阶段也应用单次读取上限。
    // 让各阶段预算先到期，同时保留安装包单次读取的停滞保护。
    const CONNECT: Duration = Duration::from_secs(25);
    const HEADERS: Duration = Duration::from_secs(30);
    Agent::config_builder()
        .https_only(true)
        .timeout_resolve(Some(Duration::from_secs(10)))
        // Windows 证书链验证本身可能等待 10 秒，给代理连接与握手保留时间。
        .timeout_connect(Some(CONNECT))
        .timeout_recv_response(Some(HEADERS))
        .timeout_per_read(Some(CONNECT.max(HEADERS)))
        .timeout_per_write(Some(Duration::from_secs(10)))
        .timeout_recv_body(Some(body_budget))
        .user_agent("JchTools-AppUpdate/1")
}

#[cfg(test)]
mod tests;
