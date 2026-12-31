use crate::asset_util::{ensure_not_cancelled, verify_file_with_cancel, AssetDownloader};
use jchtools_foundation::{
    download_http::{self, Download, DownloadCancellation},
    logging::safe_endpoint,
};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use ureq::{http::Response, typestate::WithoutBody, Body, RequestBuilder};

use jchtools_foundation::system_proxy::SystemProxy;

pub(super) type RequestSender<'a> =
    dyn FnMut(&Download<'_>, RequestBuilder<WithoutBody>) -> Result<Response<Body>, ureq::Error>
        + 'a;

pub(super) fn send_http(
    _: &Download<'_>,
    request: RequestBuilder<WithoutBody>,
) -> Result<Response<Body>, ureq::Error> {
    request.call()
}

/// 标准截图 OCR 不联网。构建时补充的清单条目与音频组件共用下载、校验和落位。
pub(super) struct NetworkDownloader;

impl AssetDownloader for NetworkDownloader {
    fn download(
        &mut self,
        url: &str,
        destination: &Path,
        expected_size: u64,
        expected_sha256: &str,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(String),
    ) -> Result<(), String> {
        let mut sink = |message: String| progress(message);
        download_asset(
            url,
            destination,
            expected_size,
            expected_sha256,
            cancel,
            &mut sink,
        )
    }
}

/// 流式下载到 `.part` 并按清单摘要校验；下载中断与校验失败均最多重试 3 次
/// （C-3：弱网一次中断不作废整包），成功后原子改名落位。
/// 转 Markdown 的音频可选资产下载复用同一原语（T-05/T-21 同口径）。
pub fn download_asset(
    url: &str,
    destination: &Path,
    expected_size: u64,
    expected_sha256: &str,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Result<(), String> {
    download_asset_scoped(
        url,
        destination,
        expected_size,
        expected_sha256,
        cancel,
        progress,
        jchtools_foundation::system_proxy::read,
        &mut send_http,
        RequestPolicy::default(),
    )
}

pub(crate) fn download_github_release_asset(
    url: &str,
    destination: &Path,
    expected_size: u64,
    expected_sha256: &str,
    cancel: &Arc<AtomicBool>,
    progress: &mut dyn FnMut(String),
) -> Result<(), String> {
    let cancellation = DownloadCancellation::from_flag(Arc::clone(cancel));
    with_audio_interrupt(cancel, || cancellation.cancel(), || {
        download_asset_scoped(
            url,
            destination,
            expected_size,
            expected_sha256,
            cancel,
            progress,
            jchtools_foundation::system_proxy::read,
            &mut send_http,
            RequestPolicy::github_release(Some(&cancellation)),
        )
    })
}

pub(super) fn with_audio_interrupt(
    cancel: &AtomicBool,
    interrupt: impl FnOnce() + Send,
    run: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    crate::asset_util::with_interrupt(
        "jchtools-audio-interrupt",
        || cancel.load(Ordering::Acquire),
        || {
            tracing::info!(event = "audio_download_interrupted", "取消音频资产在途请求");
            interrupt();
        },
        run,
    )
}

#[derive(Default)]
pub(super) struct RequestPolicy<'a> {
    pinned_github_release: bool,
    fallback_origins: Vec<url::Origin>,
    cancellation: Option<&'a DownloadCancellation>,
}

impl<'a> RequestPolicy<'a> {
    pub(super) fn github_release(cancellation: Option<&'a DownloadCancellation>) -> Self {
        Self { pinned_github_release: true, cancellation, ..Self::default() }
    }

    fn allows_redirect(&self, original: &str, target: &url::Url) -> bool {
        !self.pinned_github_release
            || target.as_str() == original
            || (target.scheme() == "https" && target.port().is_none()
                && target.host_str() == Some("release-assets.githubusercontent.com")
                && target.path().starts_with("/github-production-release-asset/"))
    }

    fn fallback_once(&mut self, request: &mut Download<'_>, cancel: &AtomicBool) -> bool {
        if request.endpoint().is_none() || cancel.load(Ordering::Acquire) {
            return false;
        }
        // 同一来源即使更换签名参数、循环跳转或重新校验，也不再追加回退。
        let Ok(target) = url::Url::parse(request.url()) else {
            return false;
        };
        let origin = target.origin();
        if self.fallback_origins.contains(&origin) || !request.fallback_once() {
            return false;
        }
        self.fallback_origins.push(origin);
        true
    }

    fn new_request<'u>(&self, url: &'u str, proxy: &SystemProxy) -> Download<'u>
    where
        'a: 'u,
    {
        let request = Download::new(url, proxy);
        if let Some(cancellation) = self.cancellation {
            request.with_cancellation(cancellation)
        } else {
            request
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn download_asset_scoped(
    url: &str,
    destination: &Path,
    expected_size: u64,
    expected_sha256: &str,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
    read_proxy: impl Fn() -> SystemProxy,
    send: &mut RequestSender<'_>,
    mut policy: RequestPolicy<'_>,
) -> Result<(), String> {
    let span = jchtools_foundation::logging::operation_span("snap_ocr_assets", "download_asset");
    let _entered = span.enter();
    let started = std::time::Instant::now();
    tracing::info!(event = "asset_download_started", url = %safe_endpoint(url), size_bytes = expected_size, "资产下载开始");
    let mut stage = "prepare_directory";
    let result = (|| {
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                tracing::error!(event = "asset_download_prepare_failed", stage = "prepare_directory", error_kind = ?error.kind(), error_code = error.raw_os_error(), "创建下载目录失败");
                format!("创建下载目录失败：{error}")
            })?;
        }
        // 追加后缀而非替换扩展名，避免目标自身为 .part 时清理误删已安装资产。
        let mut partial = destination.as_os_str().to_os_string();
        partial.push(".part");
        let partial = PathBuf::from(partial);
        cleanup_download_partial(&partial, "prepare_partial");
        stage = "download_verify_install";
        let mut fetch = |partial: &Path, progress: &mut dyn FnMut(String)| {
            // 按实际目标重新匹配例外，各来源的直连回退额度贯穿本次操作。
            let proxy = read_proxy();
            download_attempt_scoped(
                url,
                partial,
                expected_size,
                cancel,
                progress,
                &proxy,
                send,
                &mut policy,
            )
        };
        download_with_policy(
            destination,
            &partial,
            expected_size,
            expected_sha256,
            cancel,
            progress,
            &mut fetch,
        )
    })();
    let elapsed_ms = jchtools_foundation::logging::elapsed_ms(started);
    match &result {
        Ok(()) => tracing::info!(
            event = "asset_download_completed",
            elapsed_ms,
            bytes = expected_size,
            result = "verified_installed",
            "资产下载完成"
        ),
        Err(_) if cancel.load(std::sync::atomic::Ordering::Acquire) => tracing::info!(
            event = "asset_download_cancelled",
            stage,
            elapsed_ms,
            "资产下载已取消"
        ),
        Err(_) => tracing::error!(
            event = "asset_download_failed",
            stage,
            elapsed_ms,
            "资产下载失败"
        ),
    }
    result
}

fn cleanup_download_partial(partial: &Path, stage: &'static str) {
    if let Err(error) = fs::remove_file(partial) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(event = "asset_partial_cleanup_failed", stage, error_kind = ?error.kind(), error_code = error.raw_os_error(), error = %jchtools_foundation::logging::safe_error(&error.to_string()), "下载临时文件清理失败，保留既有错误处理策略");
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Retry {
    Direct,
    NextAttempt,
    Stop,
}

#[cfg(test)]
pub(super) fn download_asset_with<F>(
    destination: &Path,
    partial: &Path,
    expected_size: u64,
    expected_sha256: &str,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
    fetch: &mut F,
) -> Result<(), String>
where
    F: FnMut(&Path, &mut dyn FnMut(String)) -> Result<(), String>,
{
    download_with_policy(
        destination,
        partial,
        expected_size,
        expected_sha256,
        cancel,
        progress,
        &mut |path, report| fetch(path, report).map_err(|error| (error, Retry::NextAttempt)),
    )
}

/// 下载 + 校验重试核心：单次流式拉取经 `fetch` 注入（生产为 HTTP 流式下载
/// [`download_stream`]，测试注入中断脚本），`.part` 命名与目录准备由调用方
/// 承担。重试语义（C-3）：拉取中断与校验失败均最多重试 3 次；第 3 次仍失败
/// 时返回含最后一次错误信息的 Err；取消或最终落位失败也清理 `.part`，保留既有目标。
fn download_with_policy<F>(
    destination: &Path,
    partial: &Path,
    expected_size: u64,
    expected_sha256: &str,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
    fetch: &mut F,
) -> Result<(), String>
where
    F: FnMut(&Path, &mut dyn FnMut(String)) -> Result<(), (String, Retry)>,
{
    let started = std::time::Instant::now();
    for attempt in 1..=3 {
        let attempt_span = tracing::info_span!("asset_download_attempt", attempt, max_attempts = 3);
        let _attempt_entered = attempt_span.enter();
        let attempt_started = std::time::Instant::now();
        tracing::debug!(event = "asset_attempt_started", attempt, "资产下载尝试开始");
        ensure_not_cancelled(cancel)?;
        if let Err((error, retry)) = fetch(partial, progress) {
            // 取消优先于重试语义：用户取消时不发重试提示，直接收场。
            if let Err(cancelled) = ensure_not_cancelled(cancel) {
                cleanup_download_partial(partial, "cancel_fetch_error");
                return Err(cancelled);
            }
            if retry == Retry::Stop {
                cleanup_download_partial(partial, "trust_failed");
                return Err(error);
            }
            if attempt < 3 {
                tracing::warn!(
                    event = "asset_attempt_retrying",
                    attempt,
                    next_attempt = attempt + 1,
                    stage = "fetch",
                    elapsed_ms = jchtools_foundation::logging::elapsed_ms(attempt_started),
                    "资产下载中断，准备重试"
                );
                progress(format!("下载中断，准备重试（{attempt}/3）：{error}"));
                cleanup_download_partial(partial, "fetch_retry");
                continue;
            }
            tracing::error!(
                event = "asset_attempt_exhausted",
                attempt,
                stage = "fetch",
                elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
                "资产下载失败（重试耗尽）"
            );
            cleanup_download_partial(partial, "fetch_exhausted");
            return Err(format!("下载资产失败：{error}"));
        }
        match verify_file_with_cancel(partial, expected_size, expected_sha256, cancel) {
            Ok(()) => {
                if let Err(error) = ensure_not_cancelled(cancel) {
                    tracing::info!(
                        event = "asset_attempt_cancelled",
                        stage = "before_install",
                        elapsed_ms = jchtools_foundation::logging::elapsed_ms(attempt_started),
                        "资产下载尝试已取消"
                    );
                    cleanup_download_partial(partial, "cancel_before_install");
                    return Err(error);
                }
                if let Err(error) = fs::rename(partial, destination) {
                    tracing::error!(event = "asset_install_failed", stage = "rename", error_kind = ?error.kind(), error_code = error.raw_os_error(), elapsed_ms = jchtools_foundation::logging::elapsed_ms(attempt_started), "下载资产落位失败");
                    cleanup_download_partial(partial, "install_failed");
                    return Err(format!("写入下载资产失败：{error}"));
                }
                tracing::debug!(
                    event = "asset_attempt_completed",
                    attempt,
                    elapsed_ms = jchtools_foundation::logging::elapsed_ms(attempt_started),
                    bytes = expected_size,
                    result = "verified_installed",
                    "资产下载校验落位完成"
                );
                return Ok(());
            }
            Err(_) if cancel.load(std::sync::atomic::Ordering::Acquire) => {
                tracing::info!(
                    event = "asset_attempt_cancelled",
                    stage = "verify",
                    elapsed_ms = jchtools_foundation::logging::elapsed_ms(attempt_started),
                    "资产校验尝试已取消"
                );
                cleanup_download_partial(partial, "cancel_verify");
                return Err("用户已取消初始化".to_string());
            }
            Err(error) if attempt < 3 => {
                tracing::warn!(
                    event = "asset_attempt_retrying",
                    attempt,
                    next_attempt = attempt + 1,
                    stage = "verify",
                    elapsed_ms = jchtools_foundation::logging::elapsed_ms(attempt_started),
                    "资产校验失败，准备重试"
                );
                progress(format!("资产校验失败，准备重试（{attempt}/3）：{error}"));
                cleanup_download_partial(partial, "verify_retry");
            }
            Err(error) => {
                tracing::error!(
                    event = "asset_attempt_exhausted",
                    attempt,
                    stage = "verify",
                    elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
                    "资产校验失败（重试耗尽）"
                );
                cleanup_download_partial(partial, "verify_exhausted");
                return Err(format!("下载资产校验失败：{error}"));
            }
        }
    }
    Err("下载资产失败".to_string())
}

pub(super) fn announce_tls(progress: &mut dyn FnMut(String)) {
    tracing::debug!(
        event = "asset_tls_policy",
        certificate_verification = true,
        trust = "platform",
        "HTTPS 使用系统信任链"
    );
    progress("HTTPS 下载使用系统证书校验".into());
}

/// 响应体读取预算（P-09：下载超时口径）。
///
/// ureq 3 移除了 ureq 2 的单次读超时（`timeout_read`，60 秒无进展即报错），
/// 响应体只有 `timeout_recv_body` 总预算：自响应头收讫起算、不按次重置。
/// 为兼顾两个原有目标——「慢速但持续的大包（约 291MB 推理组件包）不被
/// 提前中断」与「停滞连接最终报错进入既有重试/直连回退」——按清单大小
/// 线性放大预算：60 秒起步、每 MiB 追加 2 秒（约 512 KiB/s 的地板平均
/// 速率）。用户取消音频下载时主动关闭在途连接，不必等完剩余预算。
pub(super) fn download_body_budget(expected_size: u64) -> Duration {
    const MEBIBYTE: u64 = 1024 * 1024;
    let mebibytes = expected_size / MEBIBYTE;
    Duration::from_secs(60_u64.saturating_add(mebibytes.saturating_mul(2)))
}

/// 判断读体错误是否为超时：ureq 3 的超时以 `io::Error(Other)` 包装
/// `ureq::Error::Timeout` 返回，不再体现为 `io::ErrorKind::TimedOut`，
/// 两种形态都视为超时（保持日志 `timed_out` 字段与直连回退判据的口径）。
pub(super) fn is_read_timeout(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    ) || error.get_ref().is_some_and(|inner| {
        inner
            .downcast_ref::<ureq::Error>()
            .is_some_and(|error| matches!(error, ureq::Error::Timeout(_)))
    })
}

/// 单次下载尝试：逐跳重新选择系统代理；整项操作每个来源只允许一次代理失败后回退。
/// 重定向上限与既有 ureq 2.12.1 `.redirects(3)` 口径一致（最多跟随两跳）；
/// ureq 3 侧以 `max_redirects(0)` 关闭自动跟随，由本函数逐跳手工处理。
#[allow(clippy::too_many_arguments)]
pub(super) fn download_attempt_scoped(
    url: &str,
    partial: &Path,
    expected_size: u64,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
    proxy: &SystemProxy,
    send: &mut RequestSender<'_>,
    policy: &mut RequestPolicy<'_>,
) -> Result<(), (String, Retry)> {
    let mut current_url = url.to_string();
    let mut redirects_followed = 0_u32;
    let mut request = policy.new_request(&current_url, proxy);
    let mut proxy_failure = None;
    // ureq 3 的响应体超时是总预算（见 download_body_budget），同一尝试的
    // 代理跳与直连回退跳共用同一预算。
    let recv_body = download_body_budget(expected_size);
    announce_tls(progress);
    loop {
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            tracing::info!(
                event = "asset_attempt_cancelled",
                stage = "before_request",
                "资产请求尝试已取消"
            );
            cleanup_download_partial(partial, "cancel_before_request");
            return Err(("用户已取消初始化".to_string(), Retry::Stop));
        }
        let retry_direct = request.is_fallback();
        let request_id = jchtools_foundation::logging::new_operation_id();
        let hop_span = tracing::info_span!("asset_http_hop", request_id = %request_id, redirect_hop = redirects_followed, route = request.route());
        let _hop_entered = hop_span.enter();
        let hop_started = std::time::Instant::now();
        if retry_direct {
            tracing::debug!(
                event = "asset_direct_fallback_started",
                stage = "request",
                "资产请求开始直连回退"
            );
        }
        let response = match download_request(&request, recv_body, &request_id, send) {
            Ok(response) => response,
            Err((proxy_message, Retry::Direct)) if policy.fallback_once(&mut request, cancel) => {
                tracing::warn!(
                    event = "asset_direct_fallback_retrying",
                    stage = "request",
                    elapsed_ms = jchtools_foundation::logging::elapsed_ms(hop_started),
                    url = %safe_endpoint(&current_url),
                    "系统代理连接失败，按 P-09 自动回退直连重试"
                );
                progress("系统代理连接失败，自动回退直连重试".to_string());
                proxy_failure = Some(proxy_message);
                continue;
            }
            Err((reason, Retry::Direct)) if request.endpoint().is_some() => {
                return Err((format!("系统代理连接失败，已使用本次直连回退：{reason}"), Retry::Stop));
            }
            Err((reason, Retry::Stop)) => {
                let (message, _) = download_attempt_error(&current_url, &mut proxy_failure, reason);
                return Err((message, Retry::Stop));
            }
            Err((direct_message, _)) => {
                if retry_direct {
                    tracing::error!(
                        event = "asset_direct_fallback_failed",
                        stage = "request",
                        elapsed_ms = jchtools_foundation::logging::elapsed_ms(hop_started),
                        "资产直连回退请求失败"
                    );
                }
                return Err(download_attempt_error(
                    &current_url,
                    &mut proxy_failure,
                    direct_message,
                ));
            }
        };

        let (status, next_url) = resolve_redirect(
            &response,
            &current_url,
            redirects_followed,
            retry_direct,
            hop_started,
            &mut proxy_failure,
            |target| policy.allows_redirect(url, target),
        )?;
        if let Some(next_url) = next_url {
            drop(response);
            current_url = next_url.to_string();
            redirects_followed += 1;
            request = policy.new_request(&current_url, proxy);
            proxy_failure = None;
            continue;
        }
        if !(200..300).contains(&status) {
            tracing::error!(
                event = "asset_http_status_failed",
                stage = "http_status",
                status,
                "资产请求返回非成功状态"
            );
            return Err(download_attempt_error(
                &current_url,
                &mut proxy_failure,
                format!("下载请求返回 HTTP {status}"),
            ));
        }

        match download_response_body(response, partial, expected_size, cancel, progress) {
            Ok(()) => {
                if retry_direct {
                    tracing::info!(
                        event = "asset_direct_fallback_completed",
                        elapsed_ms = jchtools_foundation::logging::elapsed_ms(hop_started),
                        result = "body_received",
                        "资产直连回退下载完成"
                    );
                }
                return Ok(());
            }
            Err((proxy_message, true)) if policy.fallback_once(&mut request, cancel) => {
                tracing::warn!(
                    event = "asset_direct_fallback_retrying",
                    stage = "body_read",
                    elapsed_ms = jchtools_foundation::logging::elapsed_ms(hop_started),
                    url = %safe_endpoint(&current_url),
                    "系统代理读取失败，按 P-09 自动回退直连重试"
                );
                progress("系统代理连接失败，自动回退直连重试".to_string());
                cleanup_download_partial(partial, "proxy_body_fallback");
                proxy_failure = Some(proxy_message);
            }
            Err((direct_message, _)) => {
                if retry_direct {
                    tracing::error!(
                        event = "asset_direct_fallback_failed",
                        stage = "body_read",
                        elapsed_ms = jchtools_foundation::logging::elapsed_ms(hop_started),
                        "资产直连回退数据读取失败"
                    );
                }
                return Err(download_attempt_error(
                    &current_url,
                    &mut proxy_failure,
                    direct_message,
                ));
            }
        }
    }
}

/// 处理单跳响应的重定向代数（上限检查、Location 提取、地址解析与跟随日志）。
/// 返回 `(状态码, Some(下一跳地址))`：为 `Some` 时跟随日志已记录，由调用点
/// 更新逐跳状态并 continue；为 `None` 时表示非重定向，调用点按普通响应以
/// 状态码继续分类。返回 `Err` 时失败日志已记录，由调用点直接传播。
pub(super) fn resolve_redirect(
    response: &ureq::http::Response<ureq::Body>,
    current_url: &str,
    redirects_followed: u32,
    retry_direct: bool,
    hop_started: std::time::Instant,
    proxy_failure: &mut Option<String>,
    permits_redirect: impl Fn(&url::Url) -> bool,
) -> Result<(u16, Option<url::Url>), (String, Retry)> {
    let status = response.status().as_u16();
    // ureq checks the redirect limit before looking up Location, including
    // a third 3xx response without a Location header.
    if (300..400).contains(&status) && redirects_followed + 1 >= 3 {
        tracing::error!(
            event = "asset_redirect_failed",
            stage = "redirect_limit",
            status,
            redirect_hop = redirects_followed,
            "资产请求达到重定向上限"
        );
        return Err(download_attempt_error(
            current_url,
            proxy_failure,
            format!(
                "下载请求失败：达到重定向次数上限（3）：{}",
                safe_endpoint(current_url)
            ),
        ));
    }
    let location = if matches!(status, 301 | 302 | 303 | 307 | 308) {
        response
            .headers()
            .get("location")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    } else {
        None
    };
    if let Some(location) = location {
        // ureq 3 移除了 request_url()（URL 校验/规范化），改用 url crate
        // 完成同等的源地址解析与相对 Location 拼接。
        let request_url = match url::Url::parse(current_url) {
            Ok(url) => url,
            Err(error) => {
                tracing::error!(
                    event = "asset_redirect_failed",
                    stage = "redirect_source_url",
                    "资产重定向源地址无效"
                );
                return Err(download_attempt_error(
                    current_url,
                    proxy_failure,
                    format!("下载请求失败：{error}"),
                ));
            }
        };
        let next_url = match request_url.join(&location) {
            Ok(url) => url,
            Err(error) => {
                tracing::error!(
                    event = "asset_redirect_failed",
                    stage = "redirect_target_url",
                    "资产重定向目标地址无效"
                );
                return Err(download_attempt_error(
                    current_url,
                    proxy_failure,
                    format!("下载重定向地址无效：{error}"),
                ));
            }
        };
        if !download_http::valid_redirect(&request_url, &next_url) {
            return Err((
                "拒绝不安全的资产重定向，禁止 HTTPS 降级或携带凭据".into(),
                Retry::Stop,
            ));
        }
        if !permits_redirect(&next_url) {
            tracing::warn!(
                event = "asset_redirect_scope_refused",
                "跳转目标不在许可范围"
            );
            return Err(("资产跳转目标未获授权".into(), Retry::Stop));
        }
        tracing::debug!(event = "asset_redirect_followed", status, next_url = %safe_endpoint(next_url.as_str()), next_hop = redirects_followed + 1, "资产请求跟随重定向");
        if retry_direct {
            tracing::info!(
                event = "asset_direct_fallback_completed",
                elapsed_ms = jchtools_foundation::logging::elapsed_ms(hop_started),
                result = "redirect",
                "资产直连回退收到重定向"
            );
        }
        Ok((status, Some(next_url)))
    } else {
        Ok((status, None))
    }
}

pub(super) fn download_attempt_error(
    url: &str,
    proxy_failure: &mut Option<String>,
    direct_message: String,
) -> (String, Retry) {
    if let Some(proxy_message) = proxy_failure.take() {
        proxy_direct_failure(url, &proxy_message, &direct_message)
    } else {
        (direct_message, Retry::NextAttempt)
    }
}

pub(super) fn proxy_direct_failure(
    url: &str,
    proxy_message: &str,
    direct_message: &str,
) -> (String, Retry) {
    tracing::error!(
        event = "asset_proxy_and_direct_failed",
        url = %safe_endpoint(url),
        result = "proxy_and_direct_failed",
        "系统代理与直连均失败"
    );
    (
        format!("系统代理与直连均失败——系统代理：{proxy_message}；直连：{direct_message}"),
        Retry::Stop,
    )
}

pub(super) fn download_response_body(
    response: ureq::http::Response<ureq::Body>,
    partial: &Path,
    expected_size: u64,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Result<(), (String, bool)> {
    let started = std::time::Instant::now();
    tracing::debug!(
        event = "asset_body_started",
        expected_size,
        read_timeout_ms =
            u64::try_from(download_body_budget(expected_size).as_millis()).unwrap_or(u64::MAX),
        "资产响应数据读取开始"
    );
    let mut reader = response.into_body().into_reader();
    let mut output = File::create(partial).map_err(|error| {
        tracing::error!(event = "asset_body_failed", stage = "file_create", error_kind = ?error.kind(), error_code = error.raw_os_error(), elapsed_ms = jchtools_foundation::logging::elapsed_ms(started), "创建下载文件失败");
        (format!("创建下载文件失败：{error}"), false)
    })?;
    let mut buffer = vec![0_u8; 1024 * 1024];
    let mut current = 0_u64;
    let mut last_percent = None;
    loop {
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            tracing::info!(
                event = "asset_body_cancelled",
                stage = "body_read",
                bytes = current,
                elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
                "资产数据读取已取消"
            );
            drop(output);
            cleanup_download_partial(partial, "cancel_body_read");
            return Err(("用户已取消初始化".to_string(), false));
        }
        let read = reader
            .read(&mut buffer)
            .map_err(|error| {
                tracing::warn!(event = "asset_body_failed", stage = "body_read", error_kind = ?error.kind(), error_code = error.raw_os_error(), timed_out = is_read_timeout(&error), bytes = current, elapsed_ms = jchtools_foundation::logging::elapsed_ms(started), "读取下载数据失败");
                (
                    format!("读取下载数据失败：{}", download_http::body_failure_reason(&error)),
                    download_http::body_transport_failed(&error),
                )
            })?;
        if read == 0 {
            break;
        }
        let next = match checked_download_total(
            current,
            u64::try_from(read).unwrap_or(u64::MAX),
            expected_size,
        ) {
            Ok(next) => next,
            Err(error) => {
                tracing::error!(
                    event = "asset_body_failed",
                    stage = "size_limit",
                    expected_size,
                    bytes = current,
                    elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
                    "资产下载数据超过清单大小"
                );
                drop(output);
                cleanup_download_partial(partial, "body_size_limit");
                return Err((error, false));
            }
        };
        output
            .write_all(&buffer[..read])
            .map_err(|error| {
                tracing::error!(event = "asset_body_failed", stage = "file_write", error_kind = ?error.kind(), error_code = error.raw_os_error(), bytes = current, elapsed_ms = jchtools_foundation::logging::elapsed_ms(started), "写入下载数据失败");
                (format!("写入下载数据失败：{error}"), false)
            })?;
        current = next;
        if expected_size > 0 {
            let percent = current
                .saturating_mul(100)
                .checked_div(expected_size)
                .unwrap_or(100)
                .min(100);
            if last_percent != Some(percent) {
                last_percent = Some(percent);
                progress(format!("下载进度：{percent}%"));
            }
        } else {
            progress(format!("下载进度：{current} 字节"));
        }
    }
    output
        .sync_all()
        .map_err(|error| {
            tracing::error!(event = "asset_body_failed", stage = "file_sync", error_kind = ?error.kind(), error_code = error.raw_os_error(), elapsed_ms = jchtools_foundation::logging::elapsed_ms(started), "同步下载文件失败");
            (format!("同步下载文件失败：{error}"), false)
        })?;
    tracing::debug!(
        event = "asset_body_completed",
        bytes = current,
        elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
        result = "synced",
        "资产响应数据读取完成"
    );
    Ok(())
}

/// 发起一个不自动跟随重定向的 GET；调用方按新 URL 重新应用系统代理策略。
/// `recv_body` 为响应体读取总预算（下载与元数据两路口径不同，见
/// [`download_body_budget`]）。
pub(super) fn download_request(
    download: &Download<'_>,
    recv_body: Duration,
    request_id: &str,
    send: &mut RequestSender<'_>,
) -> Result<Response<Body>, (String, Retry)> {
    let span = tracing::info_span!("asset_http_request", request_id);
    let _entered = span.enter();
    let started = std::time::Instant::now();
    let route = if download.endpoint().is_some() {
        "proxy"
    } else {
        "direct"
    };
    let url = download.url();
    let proxy = download.endpoint();
    let config = ureq::Agent::config_builder()
        .timeout_resolve(Some(Duration::from_secs(30)))
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .timeout_recv_body(Some(recv_body))
        .user_agent("JchTools-snap-ocr-assets/1");
    tracing::debug!(event = "asset_http_request_started", method = "GET", url = %safe_endpoint(url), route, proxy_endpoint = %proxy.map(safe_endpoint).unwrap_or_default(), certificate_verification = true, trust = "platform", connect_timeout_ms = 30_000, read_timeout_ms = u64::try_from(recv_body.as_millis()).unwrap_or(u64::MAX), automatic_redirects = 0, "资产 GET 请求开始");
    let request = download
        .request(config)
        .map_err(|_| ("无法解析下载所用的系统代理".to_string(), Retry::Direct))?;
    let result = send(download, request);

    let elapsed_ms = jchtools_foundation::logging::elapsed_ms(started);
    let response = match result {
        Ok(response) => response,
        Err(error) => {
            let retry = request_retry(&error);
            let stage = match &error {
                ureq::Error::ConnectProxyFailed(_) => "proxy_connect",
                ureq::Error::HostNotFound => "dns",
                _ if retry == Retry::Stop => "tls",
                _ if retry == Retry::Direct => "connect",
                _ => "transport",
            };
            let reason = download_http::failure_reason(&error);
            tracing::error!(event="asset_http_request_failed", route,stage, elapsed_ms,
                 retryable = retry == Retry::Direct, %reason, "资产 GET 请求传输失败");
            return Err((format!("下载请求失败：{reason}"), retry));
        }
    };
    let status = response.status().as_u16();
    if (200..300).contains(&status) || (300..400).contains(&status) {
        tracing::debug!(
            event = "asset_http_request_completed",
            status,
            route,
            elapsed_ms,
            result = "headers_received",
            "资产 GET 请求收到响应"
        );
        return Ok(response);
    }
    // 只把未经过隧道的 HTTP 正向代理 407 归为代理失败；隧道响应属于目标站点。
    let (message, retry) = http_status_failure(status, download.uses_http_forward_proxy())
        .expect("非 2xx/3xx 状态已在上方分流，此处必然是失败状态");
    let retryable = retry == Retry::Direct;
    tracing::error!(
        event = "asset_http_request_failed",
        stage = "http_status",
        error_type = "HttpStatus",
        status,
        route,
        retryable,
        elapsed_ms,
        timed_out = false,
        "资产 GET 请求返回错误状态"
    );
    Err((message, retry))
}

/// 传输错误的重试分类：TLS 失败停止（直连同样失败）、代理连接失败直连
/// 回退一次、其余按普通尝试重试。
pub(super) fn request_retry(error: &ureq::Error) -> Retry {
    if download_http::tls_failed(error) {
        Retry::Stop
    } else if download_http::proxy_connection_failed(error) {
        Retry::Direct
    } else {
        Retry::NextAttempt
    }
}

/// 响应状态的失败分类：2xx/3xx 由调用方继续处理（返回 `None`）；只有实际
/// 经 HTTP 正向代理的 407 进入直连回退，其余 4xx/5xx 按普通尝试重试。
pub(super) fn http_status_failure(status: u16, via_http_forward_proxy: bool) -> Option<(String, Retry)> {
    if (200..300).contains(&status) || (300..400).contains(&status) {
        return None;
    }
    Some((
        format!("下载请求失败：http status: {status}"),
        if via_http_forward_proxy && status == 407 {
            Retry::Direct
        } else {
            Retry::NextAttempt
        },
    ))
}

pub(super) fn checked_download_total(
    current: u64,
    chunk: u64,
    expected_size: u64,
) -> Result<u64, String> {
    let next = current.saturating_add(chunk);
    if expected_size > 0 && next > expected_size {
        Err(format!("下载数据超过清单大小（预期 {expected_size} 字节）"))
    } else {
        Ok(next)
    }
}
