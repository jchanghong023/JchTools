use jchtools_foundation::{
    download_http::{self, Download, Settings},
    system_proxy::{self, SystemProxy},
};
use jchtools_xberg::xberg_runtime::MAX_MESSAGE_BYTES;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;
use ureq::{http, Body};

use super::{cancel, cli::Failure};

// 为共享协议 envelope 的有界元数据预留 256 KiB，其余预算覆盖 Base64 的 4:3 扩张。
pub(super) const MAX_DOWNLOADED_IMAGE_BYTES: u64 = ((MAX_MESSAGE_BYTES - 256 * 1024) / 4) * 3;

// 图片 URL 的路径可能包含签名或访问令牌，仅记录来源。
pub(super) fn url_origin(value: &str) -> String {
    url::Url::parse(value).map_or_else(
        |_| "invalid".to_string(),
        |url| url.origin().ascii_serialization(),
    )
}

pub(super) fn image_settings() -> Settings {
    ureq::Agent::config_builder()
        .timeout_resolve(Some(Duration::from_secs(30)))
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_recv_body(Some(Duration::from_secs(30)))
}

fn image_download_over_budget(stage: &'static str, limit: u64) -> Failure {
    tracing::warn!(
        component = "jchocr",
        event = "image_download_rejected",
        stage,
        reason = "message_budget_exceeded",
        "图片下载超过共享协议容量预算"
    );
    Failure::new(
        1,
        "network",
        format!("图片超过下载上限（{limit} 字节），请压缩图片后重试"),
    )
}

fn response_header<'a>(headers: &'a http::HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn read_limited_image(
    reader: impl Read,
    limit: u64,
    cancelled: &AtomicBool,
) -> (Vec<u8>, io::Result<usize>) {
    let mut bytes = Vec::new();
    let read = cancel::reader(reader, cancelled)
        .take(limit + 1)
        .read_to_end(&mut bytes);
    (bytes, read)
}

pub(super) fn fetch_image(url: String, cancelled: &AtomicBool) -> Result<Vec<u8>, Failure> {
    download_image(
        url,
        cancelled,
        system_proxy::read,
        |request, id, stop| {
            request.get(image_settings, id, || {
                cancel::check(stop, "input_download").map_err(|error| error.message)
            })
        },
    )
}

pub(super) fn download_image(
    url: String,
    cancelled: &AtomicBool,
    select_proxy: impl FnOnce() -> SystemProxy + Send + 'static,
    mut get: impl FnMut(&mut Download<'_>, &str, &AtomicBool) -> Result<http::Response<Body>, String>
        + Send
        + 'static,
) -> Result<Vec<u8>, Failure> {
    wait_for_download(cancelled, move |stop| {
        fetch_image_with(
            url,
            select_proxy,
            |request, id| get(request, id, stop),
            MAX_DOWNLOADED_IMAGE_BYTES,
            stop,
        )
    })
}

/// 同步 HTTP 可能卡在 DNS、握手或读响应。本次命令不等待卡住的调用退出；
/// 工作线程在阶段边界停止，命令进程退出时关闭其尚未返回的连接。
fn wait_for_download(
    cancelled: &AtomicBool,
    download: impl FnOnce(&Arc<AtomicBool>) -> Result<Vec<u8>, Failure> + Send + 'static,
) -> Result<Vec<u8>, Failure> {
    const STAGE: &str = "input_download";
    cancel::check(cancelled, STAGE)?;
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop);
    let span = tracing::Span::current();
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    let (send, receive) = mpsc::channel();
    std::thread::Builder::new()
        .name("jchocr-download".into())
        .spawn(move || {
            tracing::dispatcher::with_default(&dispatch, || {
                let _entered = span.enter();
                let _ = send.send(download(&worker_stop));
            });
        })
        .map_err(|error| {
            Failure::new(1, "runtime", format!("无法启动图片下载：{error}"))
                .at(STAGE, "download_thread_failed")
        })?;
    receive_download(cancelled, &stop, &receive)
}

pub(super) fn receive_download(
    cancelled: &AtomicBool,
    stop: &AtomicBool,
    receive: &mpsc::Receiver<Result<Vec<u8>, Failure>>,
) -> Result<Vec<u8>, Failure> {
    const STAGE: &str = "input_download";
    loop {
        if let Err(error) = cancel::check(cancelled, STAGE) {
            stop.store(true, Ordering::Release);
            return Err(error);
        }
        match receive.recv_timeout(cancel::CHECK_INTERVAL) {
            Ok(result) => {
                cancel::check(cancelled, STAGE)?;
                return result;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                cancel::check(cancelled, STAGE)?;
                return Err(Failure::new(1, "runtime", "图片下载意外结束")
                    .at(STAGE, "download_worker_lost"));
            }
        }
    }
}

enum HopResponse {
    Redirect {
        status: http::StatusCode,
        location: Option<http::HeaderValue>,
    },
    Image(Vec<u8>),
}

fn fetch_hop(
    request: &mut Download<'_>,
    request_id: &str,
    hop: u8,
    limit: u64,
    cancelled: &AtomicBool,
    stage: &mut &'static str,
    mut get: impl FnMut(&mut Download<'_>, &str) -> Result<http::Response<Body>, String>,
) -> Result<HopResponse, Failure> {
    loop {
        cancel::check(cancelled, "input_download")?;
        *stage = "http_request";
        let response = get(request, request_id);
        cancel::check(cancelled, "input_download")?;
        let response = response
            .map_err(|reason| Failure::new(1, "network", format!("图片下载失败：{reason}")))?;
        let attempt = 1 + u8::from(request.is_fallback());
        let route = request.route();
        let status = response.status();
        if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            let (mut headers, _) = response.into_parts();
            return Ok(HopResponse::Redirect {
                status,
                location: headers.headers.remove(http::header::LOCATION),
            });
        }

        *stage = "response_status";
        // 没有发送 Range，只接受完整响应；不能把分段 Content-Length 当成原图大小。
        if !status.is_success() || status == http::StatusCode::PARTIAL_CONTENT {
            let detail = if status == http::StatusCode::PARTIAL_CONTENT {
                "服务器只返回了部分图片，请提供完整图片的直接地址"
            } else {
                "服务器未返回图片"
            };
            tracing::error!(
                component = "jchocr",
                event = "image_download_failed",
                target = "image_download",
                stage = *stage,
                %request_id,
                http_status = status.as_u16(),
                redirect_hop = hop,
                route,
                attempt,
                "图片下载未收到完整响应"
            );
            return Err(Failure::new(
                1,
                "network",
                format!("图片下载失败：HTTP {}，{detail}", status.as_u16()),
            ));
        }
        *stage = "content_length";
        if response_header(response.headers(), "content-length")
            .and_then(|value| value.trim().parse::<u64>().ok())
            .is_some_and(|length| length > limit)
        {
            return Err(image_download_over_budget("content_length", limit));
        }

        *stage = "body_read";
        let started = std::time::Instant::now();
        let (bytes, result) =
            read_limited_image(response.into_body().into_reader(), limit, cancelled);
        let stop = cancel::check(cancelled, "input_download");
        if result.is_err() || stop.is_err() {
            let error = result.err();
            let retry = stop.is_ok()
                && error
                    .as_ref()
                    .is_some_and(download_http::body_transport_failed)
                && request.fallback_once();
            let decision = if stop.is_err() {
                "cancel"
            } else if retry {
                "direct"
            } else {
                "stop"
            };
            let reason = error
                .as_ref()
                .map_or_else(|| "已取消".into(), download_http::body_failure_reason);
            tracing::warn!(
                component = "jchocr",
                event = "image_download_body_failed",
                stage = *stage,
                %request_id,
                attempt,
                redirect_hop = hop,
                route,
                http_status = status.as_u16(),
                bytes_read = bytes.len(),
                error_type = ?error.as_ref().map(io::Error::kind),
                error_code = error.as_ref().and_then(io::Error::raw_os_error),
                %reason,
                decision,
                elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
                "读取图片响应未完成"
            );
            stop?;
            if retry {
                continue;
            }
            return Err(Failure::new(
                1,
                "network",
                format!("读取图片响应失败：{reason}，请检查网络后重试"),
            ));
        }
        if bytes.len() as u64 > limit {
            return Err(image_download_over_budget("body", limit));
        }
        tracing::info!(
            component = "jchocr",
            event = "image_download_completed",
            %request_id,
            attempt,
            redirect_hop = hop,
            bytes = bytes.len(),
            route,
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "图片下载完成"
        );
        return Ok(HopResponse::Image(bytes));
    }
}

pub(super) fn fetch_image_with(
    mut url: String,
    select_proxy: impl FnOnce() -> SystemProxy,
    mut get: impl FnMut(&mut Download<'_>, &str) -> Result<http::Response<Body>, String>,
    limit: u64,
    cancelled: &Arc<AtomicBool>,
) -> Result<Vec<u8>, Failure> {
    let operation_id = jchtools_foundation::logging::new_operation_id();
    let started = std::time::Instant::now();
    let span = jchtools_foundation::logging::operation_span_with_id(
        "jchocr",
        "image_download",
        &operation_id,
    );
    let _entered = span.enter();
    let mut stage = "proxy_selection";
    tracing::debug!(component = "jchocr", event = "image_download_route_selection", stage, target = %url_origin(&url), "选择图片下载路由");
    let result = (|| {
        cancel::check(cancelled, "input_download")?;
        let proxy = select_proxy();
        for hop in 0..3 {
            cancel::check(cancelled, "input_download")?;
            let request_id = jchtools_foundation::logging::new_operation_id();
            let _hop = tracing::info_span!(
                "image_download_hop",
                %request_id,
                redirect_hop = hop,
                timeout_seconds = 30
            )
            .entered();
            let mut request = Download::new(&url, &proxy).with_cancel_flag(Arc::clone(cancelled));
            let (status, location) = match fetch_hop(
                &mut request,
                &request_id,
                hop,
                limit,
                cancelled,
                &mut stage,
                &mut get,
            )? {
                HopResponse::Image(bytes) => return Ok(bytes),
                HopResponse::Redirect { status, location } => (status, location),
            };
            let attempt = 1 + u8::from(request.is_fallback());
            stage = "redirect_limit";
            if hop == 2 {
                return Err(Failure::new(
                    1,
                    "network",
                    "图片重定向次数过多，请提供图片的直接地址",
                ));
            }
            stage = "redirect_location";
            let location = location
                .as_ref()
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| {
                    Failure::new(
                        1,
                        "network",
                        "服务器未返回有效的重定向地址，请提供图片的直接地址",
                    )
                })?;
            stage = "redirect_source";
            let source = url::Url::parse(&url)
                .map_err(|_| Failure::new(1, "network", "图片重定向源地址无效"))?;
            stage = "redirect_target";
            let target = source
                .join(location)
                .map_err(|_| Failure::new(1, "network", "图片重定向目标地址无效"))?;
            if !download_http::valid_redirect(&source, &target) {
                return Err(Failure::new(
                    1,
                    "network",
                    "已拒绝图片重定向，请提供不含凭据的 HTTPS 图片直链",
                ));
            }
            tracing::info!(component = "jchocr", event = "image_download_redirect", %request_id, attempt, redirect_hop = hop, source = %url_origin(&url), target = %url_origin(target.as_str()), http_status = status.as_u16(), "图片下载跟随重定向");
            url = target.to_string();
        }
        unreachable!("最后一跳必然结束重定向循环")
    })();
    if let Err(error) = &result {
        tracing::warn!(
            component = "jchocr",
            event = "image_download_failed",
            stage,
            error_kind = error.kind,
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "图片下载未完成"
        );
    }
    result
}
