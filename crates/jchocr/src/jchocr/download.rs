use jchtools_foundation::download_http::{self, Download, Settings};
use jchtools_xberg::xberg_runtime::MAX_MESSAGE_BYTES;
use std::io::Read;
use std::time::Duration;

use super::cli::Failure;

#[cfg(all(test, feature = "realtest"))]
mod realtest;

// 为共享协议 envelope 的有界元数据预留 256 KiB，其余预算覆盖 Base64 的 4:3 扩张。
const MAX_DOWNLOADED_IMAGE_BYTES: u64 = ((MAX_MESSAGE_BYTES - 256 * 1024) / 4) * 3;

// 图片 URL 的路径可能包含签名或访问令牌，仅记录来源。
fn url_origin(value: &str) -> String {
    url::Url::parse(value).map_or_else(
        |_| "invalid".to_string(),
        |url| url.origin().ascii_serialization(),
    )
}

#[test]
fn image_download_requires_system_certificate_validation() {
    let settings = Download::new(
        "https://example.invalid",
        &jchtools_foundation::system_proxy::SystemProxy::default(),
    )
    .config(image_settings())
    .expect("测试客户端");
    let config = settings.tls_config();
    assert!(matches!(
        config.root_certs(),
        ureq::tls::RootCerts::PlatformVerifier
    ));
    assert!(!config.disable_verification());
}

fn image_settings() -> Settings {
    ureq::Agent::config_builder()
        .timeout_resolve(Some(Duration::from_secs(30)))
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_recv_body(Some(Duration::from_secs(30)))
}

fn image_download_over_budget(stage: &'static str) -> Failure {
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
        format!("图片超过下载上限（{MAX_DOWNLOADED_IMAGE_BYTES} 字节），请压缩图片后重试"),
    )
}

pub(super) fn fetch_image(url: String) -> Result<Vec<u8>, Failure> {
    fetch_image_with_redirects(url, true)
}

fn fetch_image_with_redirects(mut url: String, allow_redirects: bool) -> Result<Vec<u8>, Failure> {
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
        let proxy = jchtools_foundation::system_proxy::read();
        for hop in 0..3 {
            let request_id = jchtools_foundation::logging::new_operation_id();
            let mut request = Download::new(&url, &proxy);
            let _hop = tracing::info_span!("image_download_hop", %request_id, redirect_hop = hop, timeout_seconds = 30).entered();
            stage = "http_request";
            let response = request
                .get(image_settings, &request_id, || Ok(()))
                .map_err(|reason| Failure::new(1, "network", format!("图片下载失败：{reason}")))?;
            let attempt = 1 + u8::from(request.is_fallback());
            let route = request.route();
            if matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                if !allow_redirects {
                    tracing::warn!(
                        event = "image_redirect_scope_refused",
                        "固定图片地址不允许跳转"
                    );
                    return Err(Failure::new(1, "network", "固定图片地址发生跳转"));
                }
                stage = "redirect_limit";
                if hop == 2 {
                    return Err(Failure::new(
                        1,
                        "network",
                        "图片重定向次数过多，请提供图片的直接地址",
                    ));
                }
                stage = "redirect_location";
                let location = response
                    .headers()
                    .get("location")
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
                tracing::info!(component = "jchocr", event = "image_download_redirect", %request_id, attempt, redirect_hop = hop, source = %url_origin(&url), target = %url_origin(target.as_str()), http_status = response.status().as_u16(), "图片下载跟随重定向");
                url = target.to_string();
                continue;
            }
            stage = "response_status";
            if !(200..300).contains(&response.status().as_u16()) {
                tracing::error!(
                    component = "jchocr",
                    event = "image_download_failed",
                    target = "image_download",
                    stage = "response_status",
                    %request_id,
                    http_status = response.status().as_u16(),
                    redirect_hop = hop,
                    route,
                    attempt,
                    "图片下载返回失败状态"
                );
                return Err(Failure::new(
                    1,
                    "network",
                    format!("图片下载失败：HTTP {}", response.status().as_u16()),
                ));
            }
            stage = "content_length";
            if response
                .headers()
                .get("content-length")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                .is_some_and(|length| length > MAX_DOWNLOADED_IMAGE_BYTES)
            {
                return Err(image_download_over_budget("content_length"));
            }
            stage = "body_read";
            let mut bytes = Vec::new();
            response
                .into_body()
                .into_reader()
                .take(MAX_DOWNLOADED_IMAGE_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| Failure::new(1, "network", "读取图片响应失败，请检查网络后重试"))?;
            if bytes.len() as u64 > MAX_DOWNLOADED_IMAGE_BYTES {
                return Err(image_download_over_budget("body"));
            }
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
