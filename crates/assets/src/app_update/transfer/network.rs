use std::io::{self, Read};
use std::time::{Duration, Instant};

use jchtools_foundation::download_http::{body_transport_failed, Download, DownloadCancellation, Settings};
use jchtools_foundation::{logging, system_proxy::SystemProxy, update_source::{CENTER_IP, PATH, PORT}};
use ureq::http::Response;
use ureq::{Agent, Body};

pub(super) type Sender<'a> = dyn FnMut(
    &mut Download<'_>,
    &dyn Fn() -> Settings,
    &str,
    &dyn Fn() -> Result<(), String>,
) -> Result<Response<Body>, String> + 'a;

pub(super) struct Request<'a> {
    pub(super) coordinate: &'a str,
    pub(super) cnb_proxy: Option<&'a SystemProxy>,
    pub(super) body_budget: Duration,
    pub(super) center_size: Option<u64>,
}

pub(super) fn receive<T>(
    request: Request<'_>,
    cancellation: &DownloadCancellation,
    ensure: &dyn Fn() -> Result<(), String>,
    send: &mut Sender<'_>,
    mut consume: impl FnMut(&mut dyn Read) -> Result<T, String>,
) -> Result<T, String> {
    // 这两个 URL 只由固定来源和已通过清单校验的正式坐标组成。
    let cnb = request.cnb_proxy.is_some();
    let (url, source) = if cnb {
        (format!("{}/{}", super::REPOSITORY, request.coordinate), "CNB")
    } else {
        (format!("http://{CENTER_IP}:{PORT}{PATH}"), "局域网更新中心")
    };
    let mut download = match request.cnb_proxy {
        Some(proxy) => Download::new(&url, proxy),
        None => Download::direct(&url),
    }.with_cancellation(cancellation);
    let request_id = logging::new_operation_id();
    let _request = tracing::info_span!("app_update_fetch", request_id = request_id.as_str(),
        coordinate = request.coordinate, target = url.as_str(), source).entered();
    let mut first_failure = None;
    loop {
        let started = Instant::now();
        let response = send(
            &mut download, &|| settings(request.body_budget, cnb), &request_id, ensure,
        ).map_err(|reason| format!("{source} 更新请求未完成：{reason}"));
        // 唤醒等待响应头或正文的 socket 时，优先保留真正的取消/让位原因。
        let accepted = match response {
            Ok(response) => {
                ensure().and_then(|()| {
                    accept(response, request.center_size).map_err(|error| format!("{source}{error}"))
                })
            }
            Err(error) => Err(ensure().err().unwrap_or(error)),
        };
        let route = download.route();
        let attempt = 1 + u8::from(download.is_fallback());
        let (result, transport_error) = match accepted {
            Ok(body) => {
                let mut observed = ObservedBody {
                    reader: body.into_reader(), bytes: 0, eof: false, transport_error: false,
                };
                let result = consume(&mut observed);
                let result = ensure().and(result);
                let elapsed_ms = logging::elapsed_ms(started);
                if let Err(error) = &result {
                    tracing::warn!(event = "update_response_body_failed", request_id, route, attempt,
                        bytes = observed.bytes, eof = observed.eof, elapsed_ms,
                        reason = %logging::safe_error(error));
                } else {
                    tracing::info!(event = "update_response_body_verified", request_id, route, attempt,
                        bytes = observed.bytes, eof = observed.eof, elapsed_ms);
                }
                (result, observed.transport_error)
            }
            Err(error) => {
                tracing::warn!(event = "update_response_not_consumed", request_id, route, attempt,
                    bytes = 0, elapsed_ms = logging::elapsed_ms(started), reason = %logging::safe_error(&error));
                (Err(error), false)
            }
        };
        match result {
            Err(error) if error == super::super::INSTALL_YIELD => return Err(error),
            Err(error) if transport_error && ensure().is_ok() && download.fallback_once() => {
                tracing::warn!(event = "update_proxy_body_retry", request_id, route, attempt,
                    decision = "direct", reason = %logging::safe_error(&error));
                first_failure = Some(error);
            }
            Err(error) => {
                return Err(match first_failure {
                    Some(first) => format!("{first}；直连重试失败：{error}"),
                    None => error,
                });
            }
            Ok(value) => return Ok(value),
        }
    }
}

struct ObservedBody<R> {
    reader: R,
    bytes: u64,
    eof: bool,
    transport_error: bool,
}

impl<R: Read> Read for ObservedBody<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self.reader.read(buffer) {
            Ok(size) => {
                self.bytes += size as u64;
                self.eof |= size == 0 && !buffer.is_empty();
                Ok(size)
            }
            Err(error) => {
                self.transport_error = body_transport_failed(&error);
                Err(error)
            }
        }
    }
}

pub(super) fn send_http(
    download: &mut Download<'_>,
    settings: &dyn Fn() -> Settings,
    request_id: &str,
    ensure_running: &dyn Fn() -> Result<(), String>,
) -> Result<Response<Body>, String> {
    download.get(settings, request_id, ensure_running)
}

fn accept(response: Response<Body>, center_size: Option<u64>) -> Result<Body, String> {
    let status = response.status();
    if status.is_redirection() {
        return Err("发生跳转，已停止更新检查".into());
    }
    if status != ureq::http::StatusCode::OK {
        return Err(format!("返回 HTTP {}", status.as_u16()));
    }
    let headers = response.headers();
    let plain = headers.get("Content-Encoding").is_none_or(|value| value == "identity");
    if let Some(expected) = center_size.filter(|_| plain) {
        if let Some(actual) = headers.get("Content-Length")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|&actual| actual != expected)
        {
            return Err(format!("返回的安装包长度与正式版清单不符（{actual} / {expected} 字节）"));
        }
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
