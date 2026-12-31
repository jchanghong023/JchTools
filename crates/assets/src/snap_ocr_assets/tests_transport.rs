use std::fs;
use std::io::{self, Read};
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use ureq::http::Response;
use ureq::Body;

fn response(status: u16, location: Option<&str>, body: &[u8]) -> Response<Body> {
    let mut builder = Response::builder().status(status);
    if let Some(location) = location {
        builder = builder.header("location", location);
    }
    builder
        .body(Body::builder().data(body.to_vec()))
        .expect("构造离线响应")
}

// ── resolve_redirect：逐跳重定向代数（纯离线，以构造响应驱动）──

#[test]
fn resolve_redirect_follows_relative_and_absolute_locations() {
    for (current, location, expected) in [
        (
            "https://example.com/a/b.zip",
            "/c/d.zip",
            "https://example.com/c/d.zip",
        ),
        (
            "https://example.com/a/b.zip",
            "https://cdn.example.com/d.zip?sig=1",
            "https://cdn.example.com/d.zip?sig=1",
        ),
        (
            "http://example.com/a.zip",
            "http://example.com/b.zip",
            "http://example.com/b.zip",
        ),
    ] {
        let resp = response(302, Some(location), b"");
        let mut proxy_failure: Option<String> = None;
        let (status, next) = super::resolve_redirect(
            &resp,
            current,
            0,
            false,
            std::time::Instant::now(),
            &mut proxy_failure,
            |_| true,
        )
        .expect("合法重定向应可跟随（同原有 ureq 2 口径）");
        assert_eq!(status, 302);
        assert_eq!(next.expect("应给出下一跳").as_str(), expected);
    }
}

#[test]
fn resolve_redirect_rejects_third_hop_downgrade_credentials_and_unauthorized_scope() {
    let mut proxy_failure: Option<String> = None;
    // 第三跳（已跟随 2 次后再次 3xx）：即使无 Location 也先于上限检查拒绝。
    for (resp, followed, current) in [
        (response(302, Some("/x"), b""), 2, "https://example.com/a"),
        (response(301, None, b""), 2, "https://example.com/a"),
    ] {
        let error = super::resolve_redirect(
            &resp,
            current,
            followed,
            false,
            std::time::Instant::now(),
            &mut proxy_failure,
            |_| true,
        )
        .expect_err("达到重定向上限必须拒绝");
        assert!(error.0.contains("重定向次数上限"), "{error:?}");
        assert_eq!(error.1, super::Retry::NextAttempt);
    }
    // HTTPS 降级到 HTTP：安全策略拒绝且不可重试。
    let resp = response(302, Some("http://example.com/b.zip"), b"");
    let error = super::resolve_redirect(
        &resp,
        "https://example.com/a.zip",
        0,
        false,
        std::time::Instant::now(),
        &mut proxy_failure,
        |_| true,
    )
    .expect_err("HTTPS 降级必须拒绝");
    assert!(error.0.contains("不安全的资产重定向"), "{error:?}");
    assert_eq!(error.1, super::Retry::Stop);
    // 携带凭据的目标同样拒绝。
    let resp = response(302, Some("https://user:pw@example.com/b.zip"), b"");
    let error = super::resolve_redirect(
        &resp,
        "https://example.com/a.zip",
        0,
        false,
        std::time::Instant::now(),
        &mut proxy_failure,
        |_| true,
    )
    .expect_err("携带凭据的重定向必须拒绝");
    assert_eq!(error.1, super::Retry::Stop);
    // 目标不在许可范围：由 permits_redirect 回调拒绝。
    let resp = response(302, Some("https://other.example/b.zip"), b"");
    let error = super::resolve_redirect(
        &resp,
        "https://example.com/a.zip",
        0,
        false,
        std::time::Instant::now(),
        &mut proxy_failure,
        |url| url.host_str() == Some("example.com"),
    )
    .expect_err("范围外目标必须拒绝");
    assert!(error.0.contains("未获授权"), "{error:?}");
    assert_eq!(error.1, super::Retry::Stop);
}

#[test]
fn resolve_redirect_passes_through_non_redirect_and_unfollowable_statuses() {
    let mut proxy_failure: Option<String> = None;
    for resp in [
        response(200, None, b"ok"),
        response(404, None, b""),
        response(300, Some("/x"), b""), // 300 不在可跟随状态集：由调用方分类
        response(302, None, b""),       // 无 Location：不跟随
    ] {
        let (status, next) = super::resolve_redirect(
            &resp,
            "https://example.com/a.zip",
            0,
            false,
            std::time::Instant::now(),
            &mut proxy_failure,
            |_| true,
        )
        .expect("非可跟随重定向应原样通过");
        assert_eq!(status, resp.status().as_u16());
        assert!(next.is_none());
    }
    // 源地址本身无效：解析失败走普通错误分类（不误报安全拒绝）。
    let resp = response(302, Some("/x"), b"");
    let error = super::resolve_redirect(
        &resp,
        "://not-a-url",
        0,
        false,
        std::time::Instant::now(),
        &mut proxy_failure,
        |_| true,
    )
    .expect_err("无效源地址必须失败");
    assert_eq!(error.1, super::Retry::NextAttempt);
    assert!(error.0.contains("下载请求失败"), "{error:?}");
    // 目标地址无效（非法端口）：同样普通失败。
    let resp = response(302, Some("https://example.com:99999/x"), b"");
    let error = super::resolve_redirect(
        &resp,
        "https://example.com/a.zip",
        0,
        false,
        std::time::Instant::now(),
        &mut proxy_failure,
        |_| true,
    )
    .expect_err("无效目标地址必须失败");
    assert!(error.0.contains("重定向地址无效"), "{error:?}");
}

// ── download_response_body：内存响应体落盘（无端口）──

#[test]
fn response_body_writes_file_and_reports_percent_progress() {
    let root = tempfile::tempdir().expect("创建测试目录");
    let partial = root.path().join("asset.part");
    let body = b"hello-body";
    let mut messages = Vec::new();
    super::download_response_body(
        response(200, None, body),
        &partial,
        body.len() as u64,
        &AtomicBool::new(false),
        &mut |message| messages.push(message),
    )
    .expect("完整响应体应落盘");
    assert_eq!(fs::read(&partial).expect("读取落盘内容"), body);
    assert!(
        messages.iter().any(|m| m.contains("100%")),
        "应报告完成进度：{messages:?}"
    );
}

#[test]
fn response_body_reports_each_changed_percentage_once() {
    struct SlowReader(u16);
    impl Read for SlowReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0 == 0 || buf.is_empty() {
                return Ok(0);
            }
            self.0 -= 1;
            buf[0] = 42;
            Ok(1)
        }
    }

    let root = tempfile::tempdir().expect("创建测试目录");
    let partial = root.path().join("asset.part");
    let response = Response::builder()
        .body(Body::builder().reader(SlowReader(200)))
        .expect("构造逐字节响应");
    let mut messages = Vec::new();
    super::download_response_body(
        response,
        &partial,
        200,
        &AtomicBool::new(false),
        &mut |message| messages.push(message),
    )
    .expect("逐字节读取完成");
    assert_eq!(fs::read(partial).unwrap(), [42; 200]);
    assert!(messages
        .into_iter()
        .eq((0..=100).map(|p| format!("下载进度：{p}%"))));
}

#[test]
fn response_body_with_zero_expected_size_reports_byte_progress() {
    let root = tempfile::tempdir().expect("创建测试目录");
    let partial = root.path().join("asset.part");
    let mut messages = Vec::new();
    super::download_response_body(
        response(200, None, b"abc"),
        &partial,
        0,
        &AtomicBool::new(false),
        &mut |message| messages.push(message),
    )
    .expect("未知大小（清单 0）也应落盘，校验由上层负责");
    assert_eq!(fs::read(&partial).expect("读取落盘内容"), b"abc");
    assert!(
        messages.iter().any(|m| m.contains("3 字节")),
        "未知大小应报告字节数：{messages:?}"
    );
}

#[test]
fn response_body_rejects_payload_over_manifest_size_and_cleans_partial() {
    let root = tempfile::tempdir().expect("创建测试目录");
    let partial = root.path().join("asset.part");
    let error = super::download_response_body(
        response(200, None, b"more-than-expected"),
        &partial,
        4,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .expect_err("超过清单大小必须在写盘整块前拒绝");
    assert!(error.0.contains("超过清单大小"), "{error:?}");
    assert!(!error.1, "大小超限不可回退直连");
    assert!(!partial.exists(), "超限必须清理 .part");
}

#[test]
fn response_body_cancelled_before_read_cleans_partial() {
    let root = tempfile::tempdir().expect("创建测试目录");
    let partial = root.path().join("asset.part");
    fs::write(&partial, b"stale").expect("预置残留");
    let error = super::download_response_body(
        response(200, None, b"data"),
        &partial,
        4,
        &AtomicBool::new(true),
        &mut |_| {},
    )
    .expect_err("预置取消必须在读取前停止");
    assert!(error.0.contains("取消"), "{error:?}");
    assert!(!partial.exists(), "取消必须清理 .part");
}

#[test]
fn response_body_uncreatable_partial_path_reports_create_failure() {
    let root = tempfile::tempdir().expect("创建测试目录");
    let partial = root.path().join("missing-dir").join("asset.part");
    let error = super::download_response_body(
        response(200, None, b"data"),
        &partial,
        4,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .expect_err("父目录不存在时创建必须失败");
    assert!(error.0.contains("创建下载文件失败"), "{error:?}");
    assert!(!error.1);
}

// ── 纯分类与预算helper ──

#[test]
fn body_budget_scales_from_sixty_seconds_by_mebibyte() {
    assert_eq!(super::download_body_budget(0), Duration::from_secs(60));
    assert_eq!(
        super::download_body_budget(1024 * 1024 - 1),
        Duration::from_secs(60)
    );
    assert_eq!(
        super::download_body_budget(3 * 1024 * 1024),
        Duration::from_secs(66)
    );
    // 饱和：极大清单大小不溢出回绕为小预算。
    assert_eq!(
        super::download_body_budget(u64::MAX),
        Duration::from_secs(60_u64.saturating_add((u64::MAX / (1024 * 1024)).saturating_mul(2)))
    );
}

#[test]
fn read_timeout_recognizes_both_error_shapes() {
    assert!(super::is_read_timeout(&io::Error::new(
        io::ErrorKind::TimedOut,
        "slow"
    )));
    assert!(super::is_read_timeout(&io::Error::new(
        io::ErrorKind::WouldBlock,
        "slow"
    )));
    assert!(super::is_read_timeout(&io::Error::new(
        io::ErrorKind::Other,
        ureq::Error::Timeout(ureq::Timeout::Connect)
    )));
    assert!(!super::is_read_timeout(&io::Error::new(
        io::ErrorKind::Other,
        "plain"
    )));
    assert!(!super::is_read_timeout(&io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "eof"
    )));
}

#[test]
fn http_status_failure_classifies_success_redirect_and_proxy_auth() {
    for status in [200_u16, 204, 301, 302, 399] {
        assert!(
            super::http_status_failure(status, false).is_none(),
            "{status}"
        );
        assert!(
            super::http_status_failure(status, true).is_none(),
            "{status}"
        );
    }
    for (status, via_proxy, expected) in [
        (404_u16, false, super::Retry::NextAttempt),
        (500, true, super::Retry::NextAttempt),
        (407, false, super::Retry::NextAttempt),
        (407, true, super::Retry::Direct),
    ] {
        let (message, retry) =
            super::http_status_failure(status, via_proxy).expect("失败状态必须分类");
        assert!(message.contains(&status.to_string()), "{message}");
        assert_eq!(retry, expected, "{status} via_proxy={via_proxy}");
    }
}

#[test]
fn request_retry_classifies_tls_proxy_and_other_errors() {
    assert_eq!(
        super::request_retry(&ureq::Error::TlsRequired),
        super::Retry::Stop
    );
    assert_eq!(
        super::request_retry(&ureq::Error::HostNotFound),
        super::Retry::Direct
    );
    assert_eq!(
        super::request_retry(&ureq::Error::Timeout(ureq::Timeout::Connect)),
        super::Retry::NextAttempt
    );
    assert_eq!(
        super::request_retry(&ureq::Error::StatusCode(503)),
        super::Retry::NextAttempt
    );
}

#[test]
fn attempt_error_combines_proxy_cause_only_once() {
    let mut proxy_failure = Some("代理原因".to_string());
    let (message, retry) = super::download_attempt_error(
        "https://example.com/a.zip",
        &mut proxy_failure,
        "直连原因".into(),
    );
    assert!(
        message.contains("代理原因") && message.contains("直连原因"),
        "{message}"
    );
    assert_eq!(retry, super::Retry::Stop);
    assert!(proxy_failure.is_none(), "代理原因消费后不得残留");
    let (message, retry) = super::download_attempt_error(
        "https://example.com/a.zip",
        &mut proxy_failure,
        "直连原因".into(),
    );
    assert_eq!(message, "直连原因");
    assert_eq!(retry, super::Retry::NextAttempt);

    let (message, retry) = super::proxy_direct_failure(
        "https://example.com/a.zip?token=secret",
        "代理原因",
        "直连原因",
    );
    assert!(
        message.contains("代理原因") && message.contains("直连原因"),
        "{message}"
    );
    assert!(
        !message.contains("secret"),
        "错误文案不得带出查询凭据：{message}"
    );
    assert_eq!(retry, super::Retry::Stop);
}


// ── 取消预置：不发起真实请求即返回取消 ──

#[test]
fn download_attempt_cancelled_before_request_makes_no_request() {
    let root = tempfile::tempdir().expect("创建测试目录");
    let partial = root.path().join("asset.part");
    let proxy = jchtools_foundation::system_proxy::SystemProxy::default();
    let (message, retry) = super::download_attempt_scoped(
        "https://example.invalid/asset.zip",
        &partial,
        8,
        &AtomicBool::new(true),
        &mut |_| {},
        &proxy,
        &mut |_, _| panic!("取消后不得发送请求"),
        &mut super::download::RequestPolicy::default(),
    )
    .expect_err("预置取消必须在请求前停止");
    assert!(message.contains("取消"), "{message}");
    assert_eq!(retry, super::Retry::Stop);
    assert!(!partial.exists());
}

#[test]
fn download_asset_cancelled_makes_no_request_and_preserves_existing() {
    let root = tempfile::tempdir().expect("创建测试目录");
    let destination = root.path().join("asset.bin");
    fs::write(&destination, b"existing").expect("预置既有资产");
    let error = super::download_asset(
        "https://example.invalid/asset.zip",
        &destination,
        8,
        &"00".repeat(32),
        &AtomicBool::new(true),
        &mut |_| {},
    )
    .expect_err("预置取消不得发起请求");
    assert!(error.contains("取消"), "{error}");
    assert_eq!(fs::read(&destination).expect("既有资产保留"), b"existing");
    assert!(!root.path().join("asset.bin.part").exists());
}

#[test]
fn network_downloader_cancelled_makes_no_request() {
    use crate::asset_util::AssetDownloader as _;
    let root = tempfile::tempdir().expect("创建测试目录");
    let destination = root.path().join("asset.bin");
    let mut downloader = super::NetworkDownloader;
    let error = downloader
        .download(
            "https://example.invalid/asset.zip",
            &destination,
            8,
            &"00".repeat(32),
            &AtomicBool::new(true),
            &mut |_| {},
        )
        .expect_err("取消必须透传给共享下载原语");
    assert!(error.contains("取消"), "{error}");
    assert!(!destination.exists());
}

struct FailingReader;

impl Read for FailingReader {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::ConnectionReset, "模拟读失败"))
    }
}

const SOURCE: &str = "https://origin.example.test/releases/asset.zip";
const CDN: &str = "https://mirror.example.test/releases/asset.zip";

fn proxy_with_mirror_bypass() -> jchtools_foundation::system_proxy::SystemProxy {
    jchtools_foundation::system_proxy::SystemProxy::from_registry_values(
        1,
        Some("https=proxy.example.test:8080"),
        Some("mirror.example.test"),
    )
}

fn broken_body() -> Response<Body> {
    Response::builder()
        .status(200)
        .body(Body::builder().reader(FailingReader))
        .expect("构造正文中断响应")
}

#[test]
fn pinned_release_only_follows_github_release_distribution() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("asset.zip");
    let url = "https://github.com/jchanghong023/xberg/releases/download/v2099.1/xberg-audio-assets-x86_64-pc-windows-msvc.zip";
    let cdn = "https://release-assets.githubusercontent.com/github-production-release-asset/123/id?sig=fixture";
    for rejected in [
        "https://release-assets.githubusercontent.com.evil.test/github-production-release-asset/123/id",
        "https://release-assets.githubusercontent.com:444/github-production-release-asset/123/id",
        "https://release-assets.githubusercontent.com/other/123/id",
        "https://github.com/other/release.zip",
    ] {
        let mut seen = Vec::new();
        let result = super::download_asset_scoped(
            url, &target, 3, &super::tests_support::sha256_bytes(b"new"),
            &AtomicBool::new(false), &mut |_| {},
            jchtools_foundation::system_proxy::SystemProxy::default,
            &mut |request, _| {
                seen.push(request.url().to_owned());
                Ok(if request.url() == url {
                    response(302, Some(cdn), b"")
                } else {
                    response(302, Some(rejected), b"")
                })
            },
            super::download::RequestPolicy::github_release(None),
        );
        assert!(result.unwrap_err().contains("未获授权"));
        assert_eq!(seen, [url, cdn]);
        assert!(!target.exists());
    }
    super::download_asset_scoped(
        url, &target, 3, &super::tests_support::sha256_bytes(b"new"),
        &AtomicBool::new(false), &mut |_| {},
        jchtools_foundation::system_proxy::SystemProxy::default,
        &mut |request, _| Ok(if request.url() == url {
            response(302, Some(cdn), b"")
        } else {
            assert_eq!(request.url(), cdn);
            response(200, None, b"new")
        }),
        super::download::RequestPolicy::github_release(None),
    ).unwrap();
    assert_eq!(fs::read(target).unwrap(), b"new");
}

#[test]
fn audio_origin_and_distribution_each_recover_once_from_proxy_failure() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("asset.zip");
    let origin = "https://github.com/owner/project/releases/download/v1/audio.zip";
    let cdn = "https://release-assets.githubusercontent.com/github-production-release-asset/123/id?sig=fixture";
    for body_failure in [false, true] {
        let mut requests = [
            (origin, "proxy", Err(ureq::Error::ConnectProxyFailed("503".into()))),
            (origin, "direct_fallback", Ok(response(302, Some(cdn), b""))),
            (cdn, "proxy", if body_failure {
                Ok(broken_body())
            } else {
                Err(ureq::Error::ConnectionFailed)
            }),
            (cdn, "direct_fallback", Ok(response(200, None, b"new"))),
        ].into_iter();
        super::download_asset_scoped(
            origin, &target, 3, &super::tests_support::sha256_bytes(b"new"),
            &AtomicBool::new(false), &mut |_| {}, proxy_with_mirror_bypass,
            &mut |request, _| {
                let (url, route, reply) = requests.next().expect("不能重复回退");
                assert_eq!((request.url(), request.route()), (url, route));
                reply
            },
            super::download::RequestPolicy::github_release(None),
        ).unwrap();
        assert!(requests.next().is_none());
        assert_eq!(fs::read(&target).unwrap(), b"new");
        fs::remove_file(&target).unwrap();
    }
}

#[test]
fn interrupted_audio_read_after_cancellation_does_not_announce_direct_retry() {
    use std::sync::{atomic::Ordering, mpsc, Arc, Mutex};
    struct Interrupted {
        cancel: Arc<AtomicBool>,
        wake: Mutex<mpsc::Receiver<()>>,
    }
    impl Read for Interrupted {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            self.cancel.store(true, Ordering::Release);
            self.wake.get_mut().unwrap().recv_timeout(Duration::from_secs(2))
                .expect("阻塞的响应体应由取消监视主动唤醒");
            Err(io::ErrorKind::ConnectionAborted.into())
        }
    }

    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("asset.zip");
    let cancel = Arc::new(AtomicBool::new(false));
    let mut messages = Vec::new();
    let (interrupt, wake) = mpsc::channel();
    let mut reader = Some(Interrupted { cancel: Arc::clone(&cancel), wake: Mutex::new(wake) });
    let cancellation = jchtools_foundation::download_http::DownloadCancellation::from_flag(Arc::clone(&cancel));
    let error = super::download::with_audio_interrupt(&cancel, || interrupt.send(()).unwrap(), || {
        super::download_asset_scoped(
            SOURCE, &target, 3, "unused", &cancel, &mut |message| messages.push(message),
            proxy_with_mirror_bypass,
            &mut |request, _| {
                assert_eq!(request.route(), "proxy");
                Ok(Response::new(Body::builder().reader(reader.take().expect("取消不得重发"))))
            },
            super::download::RequestPolicy::github_release(Some(&cancellation)),
        )
    }).unwrap_err();
    assert!(error.contains("取消"));
    assert!(!messages.iter().any(|message| message.contains("重试")), "{messages:?}");
    assert!(!target.exists() && !target.with_extension("zip.part").exists());
}

#[test]
fn malformed_proxy_body_does_not_trigger_direct_retry() {
    struct Malformed;
    impl Read for Malformed {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::InvalidData.into())
        }
    }
    let root = tempfile::tempdir().unwrap();
    let mut routes = Vec::new();
    let error = super::download_asset_scoped(
        SOURCE, &root.path().join("asset.zip"), 3, "unused",
        &AtomicBool::new(false), &mut |_| {}, proxy_with_mirror_bypass,
        &mut |request, _| {
            routes.push(request.route());
            Ok(Response::new(Body::builder().reader(Malformed)))
        },
        super::download::RequestPolicy::default(),
    ).unwrap_err();
    assert!(error.contains("读取下载数据失败"));
    assert_eq!(routes, ["proxy"; 3]);
}

#[test]
fn routed_download_never_falls_back_on_https_target_407() {
    let root = tempfile::tempdir().unwrap();
    let mut routes = Vec::new();
    let error = super::download_asset_scoped(
        SOURCE, &root.path().join("asset.zip"), 3, "unused",
        &AtomicBool::new(false), &mut |_| {}, proxy_with_mirror_bypass,
        &mut |request, _| {
            routes.push(request.route());
            Ok(response(407, None, b""))
        },
        super::download::RequestPolicy::default(),
    ).unwrap_err();
    assert!(error.contains("407"));
    assert_eq!(routes, ["proxy"; 3]);
}

#[test]
fn routed_download_uses_only_one_fallback_even_if_first_copy_fails_digest() {
    let root = tempfile::tempdir().unwrap();
    let mut routes = Vec::new();
    let mut reply = [
        Err(ureq::Error::ConnectProxyFailed("503".into())),
        Ok(response(200, None, b"bad")),
        Err(ureq::Error::ConnectProxyFailed("503".into())),
    ].into_iter();
    let error = super::download_asset_scoped(
        SOURCE, &root.path().join("asset.zip"), 3, &super::tests_support::sha256_bytes(b"new"),
        &AtomicBool::new(false), &mut |_| {}, proxy_with_mirror_bypass,
        &mut |request, _| {
            routes.push(request.route());
            reply.next().expect("不能二次回退")
        },
        super::download::RequestPolicy::default(),
    ).unwrap_err();
    assert!(error.contains("代理"));
    assert_eq!(routes, ["proxy", "direct_fallback", "proxy"]);
}
#[test]
fn routed_download_falls_back_then_rechecks_proxy_after_redirect() {
    let root = tempfile::tempdir().expect("隔离缓存");
    let destination = root.path().join("assets/asset.zip");
    let mut requests = [
        (SOURCE, "proxy", Err(ureq::Error::ConnectProxyFailed("407".into()))),
        (SOURCE, "direct_fallback", Ok(response(302, Some(CDN), b""))),
        (CDN, "direct", Ok(response(200, None, b"asset bytes"))),
    ]
    .into_iter();
    let mut messages = Vec::new();
    super::download_asset_scoped(
        SOURCE,
        &destination,
        11,
        &super::tests_support::sha256_bytes(b"asset bytes"),
        &AtomicBool::new(false),
        &mut |message| messages.push(message),
        proxy_with_mirror_bypass,
        &mut |request, _| {
            let (url, route, reply) = requests.next().expect("没有更多响应");
            assert_eq!((request.url(), request.route()), (url, route));
            reply
        },
        super::download::RequestPolicy::default(),
    )
    .expect("代理隧道 407 后直连并跟随镜像");
    assert!(requests.next().is_none());
    assert_eq!(fs::read(&destination).expect("已落位"), b"asset bytes");
    assert!(!destination.with_file_name("asset.zip.part").exists());
    assert!(messages.iter().any(|m| m.contains("回退直连")));
}

#[test]
fn routed_download_retries_verified_corruption_but_not_a_tls_failure() {
    let root = tempfile::tempdir().expect("隔离缓存");
    let destination = root.path().join("asset.zip");
    fs::write(&destination, b"old").expect("上次成功下载");
    let mut requests = [
        Ok(response(200, None, b"wro")),
        Ok(response(200, None, b"bad")),
        Err(ureq::Error::TlsRequired),
    ]
    .into_iter();
    let mut messages = Vec::new();
    let error = super::download_asset_scoped(
        SOURCE,
        &destination,
        3,
        &super::tests_support::sha256_bytes(b"new"),
        &AtomicBool::new(false),
        &mut |message| messages.push(message),
        proxy_with_mirror_bypass,
        &mut |request, _| {
            assert_eq!(request.route(), "proxy", "信任失败不得回退到直连");
            requests.next().expect("最多三次尝试")
        },
        super::download::RequestPolicy::default(),
    )
    .expect_err("无校验通过的内容");
    assert!(error.starts_with("下载请求失败"), "{error}");
    assert!(requests.next().is_none());
    assert_eq!(messages.iter().filter(|m| m.contains("资产校验失败")).count(), 2);
    assert_eq!(fs::read(&destination).expect("保留旧资产"), b"old");
    assert!(!destination.with_file_name("asset.zip.part").exists());

    let mut sends = 0;
    let error = super::download_asset_scoped(
        SOURCE,
        &destination,
        3,
        &super::tests_support::sha256_bytes(b"new"),
        &AtomicBool::new(false),
        &mut |_| {},
        proxy_with_mirror_bypass,
        &mut |_, _| {
            sends += 1;
            Err(ureq::Error::TlsRequired)
        },
        super::download::RequestPolicy::default(),
    )
    .expect_err("首次 TLS 失败也终止");
    assert!(error.starts_with("下载请求失败"), "{error}");
    assert_eq!(sends, 1);

    let error = super::download_asset_scoped(
        SOURCE,
        &destination,
        3,
        &super::tests_support::sha256_bytes(b"new"),
        &AtomicBool::new(false),
        &mut |_| {},
        proxy_with_mirror_bypass,
        &mut |_, _| Ok(response(200, None, b"bad")),
        super::download::RequestPolicy::default(),
    )
    .expect_err("校验失败重试耗尽");
    assert!(error.contains("下载资产校验失败") && error.contains("SHA256"), "{error}");
    assert!(!destination.with_file_name("asset.zip.part").exists());
}

#[test]
fn routed_download_reports_both_causes_and_does_not_retry_same_proxy_hop() {
    let root = tempfile::tempdir().expect("隔离缓存");
    let partial = root.path().join("asset.part");
    let proxy = proxy_with_mirror_bypass();
    for (first, second, retry, clue) in [
        (
            Ok(broken_body()),
            Ok(response(503, None, b"")),
            super::Retry::Stop,
            "503",
        ),
        (
            Ok(broken_body()),
            Ok(broken_body()),
            super::Retry::Stop,
            "读取下载数据失败",
        ),
        (
            Err(ureq::Error::HostNotFound),
            Err(ureq::Error::TlsRequired),
            super::Retry::Stop,
            "直连：下载请求失败",
        ),
        (
            Err(ureq::Error::ConnectProxyFailed("407".into())),
            Ok(response(304, None, b"")),
            super::Retry::Stop,
            "304",
        ),
    ] {
        let mut replies = [("proxy", first), ("direct_fallback", second)].into_iter();
        let (message, kind) = super::download_attempt_scoped(
            SOURCE,
            &partial,
            3,
            &AtomicBool::new(false),
            &mut |_| {},
            &proxy,
            &mut |request, _| {
                let (route, reply) = replies.next().expect("同一跳最多回退一次");
                assert_eq!(request.route(), route);
                reply
            },
            &mut super::download::RequestPolicy::default(),
        )
        .expect_err("代理和直连都未返回可用正文");
        assert_eq!(kind, retry);
        assert!(message.contains("系统代理与直连均失败") && message.contains(clue), "{message}");
        assert!(replies.next().is_none());
    }
}

#[test]
fn download_attempt_recovers_from_proxy_body_interruption() {
    let root = tempfile::tempdir().expect("隔离缓存");
    let partial = root.path().join("asset.part");
    let mut replies = [
        ("proxy", broken_body()),
        ("direct_fallback", response(200, None, b"new")),
    ]
    .into_iter();
    super::download_attempt_scoped(
        SOURCE,
        &partial,
        3,
        &AtomicBool::new(false),
        &mut |_| {},
        &proxy_with_mirror_bypass(),
        &mut |request, _| {
            let (route, reply) = replies.next().expect("只回退一次");
            assert_eq!(request.route(), route);
            if route == "direct_fallback" {
                assert!(!partial.exists(), "必须先清理代理的残留");
            }
            Ok(reply)
        },
        &mut super::download::RequestPolicy::default(),
    )
    .expect("直连正文可恢复下载");
    assert_eq!(fs::read(partial).expect("已下载"), b"new");
    assert!(replies.next().is_none());
}

#[test]
fn preparation_failure_never_requests_the_asset() {
    let root = tempfile::tempdir().expect("隔离缓存");
    let blocked = root.path().join("blocked");
    fs::write(&blocked, b"keep").expect("预置同名文件");
    let error = super::download_asset_scoped(
        SOURCE,
        &blocked.join("asset.zip"),
        3,
        "unused",
        &AtomicBool::new(false),
        &mut |_| {},
        proxy_with_mirror_bypass,
        &mut |_, _| panic!("无下载目录时不得发送请求"),
        super::download::RequestPolicy::default(),
    )
    .expect_err("父目录被普通文件占用");
    assert!(error.contains("创建下载目录失败"), "{error}");
    assert_eq!(fs::read(blocked).expect("不可覆盖原文件"), b"keep");
}

#[test]
fn cancelling_after_progress_keeps_existing_asset_and_does_not_fall_back() {

    let root = tempfile::tempdir().expect("隔离缓存");
    let destination = root.path().join("asset.zip");
    fs::write(&destination, b"verified old asset").expect("预置已验证资产");
    let cancel = AtomicBool::new(false);
    let mut sends = 0;
    let error = super::download_asset_scoped(
        SOURCE,
        &destination,
        7,
        &super::tests_support::sha256_bytes(b"payload"),
        &cancel,
        &mut |message| {
            if message.contains("下载进度") {
                cancel.store(true, std::sync::atomic::Ordering::Release);
            }
        },
        proxy_with_mirror_bypass,
        &mut |_, _| {
            sends += 1;
            Ok(response(200, None, b"payload"))
        },
        super::download::RequestPolicy::default(),
    )
    .expect_err("进度回调要求取消，不能提交新包或回退代理");
    assert!(error.contains("取消"), "{error}");
    assert_eq!(sends, 1);
    assert_eq!(
        fs::read(&destination).expect("读原资产"),
        b"verified old asset"
    );
    assert!(!destination.with_file_name("asset.zip.part").exists());
}
