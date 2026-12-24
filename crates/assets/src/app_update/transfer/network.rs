use std::sync::atomic::AtomicBool;
use std::time::Duration;

use jchtools_foundation::download_http::{Download, Settings};
use jchtools_foundation::{logging, system_proxy::SystemProxy, update_source::{CENTER_IP, PATH, PORT}};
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
    coordinate: &str,
    cnb_proxy: Option<&SystemProxy>,
    body_budget: Duration,
    cancel: &AtomicBool,
    send: &mut Sender<'_>,
) -> Result<Body, String> {

    // 两个来源各自固定；索引中的安装包坐标不能改变直连目标。
    let direct = SystemProxy::default();
    let (url, proxy, source) = match cnb_proxy {
        Some(proxy) => (format!("{}/{coordinate}", super::REPOSITORY), proxy, "CNB"),
        None => (format!("http://{CENTER_IP}:{PORT}{PATH}"), &direct, "局域网更新中心"),
    };
    let request_id = logging::new_operation_id();
    let response = send(
        &mut Download::new(&url, proxy),
        &|| settings(body_budget, cnb_proxy.is_some()),
        &request_id,
        &|| ensure_running(cancel),
    )
    .map_err(|reason| format!("{source} 更新请求未完成：{reason}"))?;
    accept(response).map_err(|error| format!("{source}{error}"))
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
        return Err("发生跳转，已停止更新检查".into());
    }
    if status != ureq::http::StatusCode::OK {
        return Err(format!("返回 HTTP {}", status.as_u16()));
    }
    Ok(response.into_body())
}

fn settings(body_budget: Duration, cnb: bool) -> Settings {
    // ureq 在整个连接、握手和响应头阶段也应用单次读取上限。
    // 让各阶段预算先到期，同时保留安装包单次读取的停滞保护。
    const CONNECT: Duration = Duration::from_secs(25);
    const HEADERS: Duration = Duration::from_secs(30);
    Agent::config_builder()
        .https_only(cnb)
        .timeout_resolve(Some(Duration::from_secs(10)))
        // Windows 证书链验证本身可能等待 10 秒，给代理连接与握手保留时间。
        .timeout_connect(Some(if cnb { CONNECT } else { Duration::from_secs(5) }))
        .timeout_recv_response(Some(HEADERS))
        .timeout_per_read(Some(CONNECT.max(HEADERS)))
        .timeout_per_write(Some(Duration::from_secs(10)))
        .timeout_recv_body(Some(body_budget))
        .user_agent("JchTools-AppUpdate/1")
}

#[cfg(test)]
mod tests;
