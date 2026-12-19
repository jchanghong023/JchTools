use jchtools_foundation::{
    download_http::{self, Download, Settings},
    system_proxy::{self, SystemProxy},
};
use jchtools_xberg::xberg_runtime::MAX_MESSAGE_BYTES;
use std::io::Read;
use std::time::Duration;
use ureq::{http, Body};

use super::cli::Failure;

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

fn read_limited_image(reader: impl Read, limit: u64) -> Result<Vec<u8>, Failure> {
    let mut bytes = Vec::new();
    reader
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Failure::new(1, "network", "读取图片响应失败，请检查网络后重试"))?;
    if bytes.len() as u64 > limit {
        return Err(image_download_over_budget("body", limit));
    }
    Ok(bytes)
}

pub(super) fn fetch_image(url: String) -> Result<Vec<u8>, Failure> {
    fetch_image_with(
        url,
        system_proxy::read,
        |request, id| request.get(image_settings, id, || Ok(())),
        MAX_DOWNLOADED_IMAGE_BYTES,
    )
}

pub(super) fn fetch_image_with(
    mut url: String,
    select_proxy: impl FnOnce() -> SystemProxy,
    mut get: impl FnMut(&mut Download<'_>, &str) -> Result<http::Response<Body>, String>,
    limit: u64,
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
        let proxy = select_proxy();
        for hop in 0..3 {
            let request_id = jchtools_foundation::logging::new_operation_id();
            let _hop = tracing::info_span!("image_download_hop", %request_id, redirect_hop = hop, timeout_seconds = 30).entered();
            let mut request = Download::new(&url, &proxy);
            stage = "http_request";
            let response = get(&mut request, &request_id)
                .map_err(|reason| Failure::new(1, "network", format!("图片下载失败：{reason}")))?;
            let attempt = 1 + u8::from(request.is_fallback());
            let route = request.route();
            let status = response.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                stage = "redirect_limit";
                if hop == 2 {
                    return Err(Failure::new(
                        1,
                        "network",
                        "图片重定向次数过多，请提供图片的直接地址",
                    ));
                }
                stage = "redirect_location";
                let location =
                    response_header(response.headers(), "location").ok_or_else(|| {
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
                tracing::info!(component = "jchocr", event = "image_download_redirect", %request_id, attempt, redirect_hop = hop, source = %url_origin(&url), target = %url_origin(target.as_str()), http_status = status, "图片下载跟随重定向");
                url = target.to_string();
                continue;
            }
            stage = "response_status";
            if !(200..300).contains(&status) {
                tracing::error!(
                    component = "jchocr",
                    event = "image_download_failed",
                    target = "image_download",
                    stage = "response_status",
                    %request_id,
                    http_status = status,
                    redirect_hop = hop,
                    route,
                    attempt,
                    "图片下载返回失败状态"
                );
                return Err(Failure::new(
                    1,
                    "network",
                    format!("图片下载失败：HTTP {status}"),
                ));
            }
            stage = "content_length";
            if response_header(response.headers(), "content-length")
                .and_then(|value| value.trim().parse::<u64>().ok())
                .is_some_and(|length| length > limit)
            {
                return Err(image_download_over_budget("content_length", limit));
            }
            stage = "body_read";
            let bytes = read_limited_image(response.into_body().into_reader(), limit)?;
            tracing::info!(
                component = "jchocr",
                event = "image_download_completed",
                %request_id, attempt, redirect_hop = hop, bytes = bytes.len(),
                "图片下载完成"
            );
            return Ok(bytes);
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
