use super::super::cli::Failure;
use super::super::download::{
    download_image, fetch_image_with, image_settings, receive_download, url_origin,
};
use super::{capture_logs, FailingReader};
use jchtools_foundation::{download_http::Download, system_proxy::SystemProxy};
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;
use ureq::{http::Response, Body};

const URL: &str = "https://images.example.invalid/a.png";

fn body(status: u16, bytes: &[u8]) -> Response<Body> {
    Response::builder()
        .status(status)
        .body(Body::builder().data(bytes))
        .expect("response")
}

fn redirect(status: u16, location: &str) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("location", location)
        .body(Body::builder().data([]))
        .expect("redirect")
}

fn serve(
    url: &str,
    replies: &[&str],
    responses: Vec<Response<Body>>,
    limit: u64,
) -> Result<Vec<u8>, Failure> {
    let mut responses = responses.into_iter();
    let mut requests = Vec::new();
    let result = fetch_image_with(
        url.into(),
        SystemProxy::default,
        |request, _| {
            requests.push(request.url().to_owned());
            Ok(responses.next().expect("unexpected repeat HTTP request"))
        },
        limit,
        &AtomicBool::new(false),
    );
    assert_eq!(requests, replies);
    result
}

#[test]
fn download_requires_system_certificate_validation() {
    let settings = Download::new(URL, &SystemProxy::default())
        .config(image_settings())
        .expect("test client configuration");
    let tls = settings.tls_config();
    assert!(matches!(
        tls.root_certs(),
        ureq::tls::RootCerts::PlatformVerifier
    ));
    assert!(!tls.disable_verification());
}

#[test]
fn origin_drops_credentials_path_query_and_fragment() {
    assert_eq!(
        url_origin("https://user:pass@example.invalid:8443/a.png?token=secret#part"),
        "https://example.invalid:8443"
    );
    assert_eq!(url_origin("not a URL"), "invalid");
}

#[test]
fn body_at_limit_succeeds_without_requiring_content_length() {
    let bytes = serve(URL, &[URL], vec![body(200, b"img")], 3).expect("download");
    assert_eq!(bytes, b"img");
}

#[test]
fn streaming_download_is_bounded_even_without_a_length_header() {
    let bytes = b"four";
    let stream = Body::builder().reader(bytes.as_slice());
    let response = Response::builder().body(stream).expect("streamed body");
    let error = serve(URL, &[URL], vec![response], 3).expect_err("over budget");
    assert_eq!((error.code, error.kind), (1, "network"));
    assert!(error.message.contains("3 字节"), "{}", error.message);
}

#[test]
fn declared_length_is_rejected_before_consuming_body() {
    struct Unreadable;
    impl Read for Unreadable {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("body must not be read after its declared length is rejected")
        }
    }
    let response = Response::builder()
        .header("content-length", " 4 ")
        .body(Body::builder().reader(Unreadable))
        .expect("oversized response");
    let error = serve(URL, &[URL], vec![response], 3).expect_err("over budget");
    assert_eq!((error.code, error.kind), (1, "network"));
    assert!(error.message.contains("3 字节"), "{}", error.message);
}

#[test]
fn malformed_or_exact_content_length_still_checks_body() {
    for header in ["not-a-number", "3"] {
        let response = Response::builder()
            .header("content-length", header)
            .body(Body::builder().data(b"img"))
            .expect("response");
        let bytes = serve(URL, &[URL], vec![response], 3).expect("legal body");
        assert_eq!(bytes, b"img");
    }
}

#[test]
fn transport_error_is_explained_without_trying_another_route() {
    let mut calls = 0;
    let error = fetch_image_with(
        URL.into(),
        SystemProxy::default,
        |_, _| {
            calls += 1;
            Err("连接失败".into())
        },
        3,
        &AtomicBool::new(false),
    )
    .expect_err("network error");
    assert_eq!(calls, 1);
    assert_eq!((error.code, error.kind), (1, "network"));
    assert!(error.message.contains("连接失败"), "{}", error.message);
}

#[test]
fn cancelling_while_download_is_blocked_does_not_wait_for_transport() {
    let cancelled = AtomicBool::new(false);
    let (started, reading) = mpsc::channel();
    let (release, unblock) = mpsc::channel();
    let (stopped, complete) = mpsc::channel();
    let (result, observed) = mpsc::channel();
    std::thread::scope(|scope| {
        let cancelled = &cancelled;
        let _command = scope.spawn(move || {
            let outcome = download_image(
                URL.into(),
                cancelled,
                SystemProxy::default,
                move |request, _, transport_cancel| {
                    assert_eq!(request.url(), URL);
                    let _ = started.send(());
                    let _ = unblock.recv();
                    let _ = stopped.send(transport_cancel.load(Ordering::Acquire));
                    Ok(body(200, b"late body"))
                },
            );
            let _ = result.send(outcome);
        });
        let entered = reading.recv_timeout(Duration::from_secs(1));
        cancelled.store(true, Ordering::Release);
        let outcome = observed.recv_timeout(Duration::from_secs(1));
        let _ = release.send(());
        entered.expect("download entered transport");
        let failure = outcome
            .expect("cancellation must return before the transport")
            .expect_err("no late download body");
        assert_eq!((failure.code, failure.kind), (1, "runtime"));
        assert!(complete
            .recv_timeout(Duration::from_secs(1))
            .expect("worker stopped"));
    });
}

#[test]
fn cancelling_while_a_redirect_arrives_prevents_the_next_request() {
    let cancelled = AtomicBool::new(false);
    let error = fetch_image_with(
        URL.into(),
        SystemProxy::default,
        |request, _| {
            assert_eq!(request.url(), URL, "no next hop after cancellation");
            cancelled.store(true, Ordering::Release);
            Ok(redirect(302, "/next.png"))
        },
        3,
        &cancelled,
    )
    .expect_err("cancelled redirect");
    assert_eq!(
        (error.code, error.kind, error.stage),
        (1, "runtime", "input_download")
    );
}

#[test]
fn cancelled_body_does_not_read_another_chunk() {
    struct CancellingBody(Arc<AtomicBool>);
    impl Read for CancellingBody {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            assert!(!self.0.swap(true, Ordering::AcqRel), "no second body read");
            bytes[0] = 1;
            Ok(1)
        }
    }

    let cancelled = Arc::new(AtomicBool::new(false));
    let error = fetch_image_with(
        URL.into(),
        SystemProxy::default,
        |_, _| {
            let body = Body::builder().reader(CancellingBody(Arc::clone(&cancelled)));
            Ok(Response::new(body))
        },
        3,
        &cancelled,
    )
    .expect_err("cancelled body");
    assert_eq!(
        (error.code, error.kind, error.stage),
        (1, "runtime", "input_download")
    );
}

#[test]
fn download_delivers_completed_bytes_after_redirect() {
    let mut first = true;
    let bytes = download_image(
        URL.into(),
        &AtomicBool::new(false),
        SystemProxy::default,
        move |request, _, _| {
            if first {
                first = false;
                assert_eq!(request.url(), URL);
                Ok(redirect(302, "/next.png"))
            } else {
                assert_eq!(request.url(), "https://images.example.invalid/next.png");
                Ok(body(200, b"image"))
            }
        },
    )
    .expect("downloaded image");
    assert_eq!(bytes, b"image");
}

#[test]
fn initially_cancelled_download_does_not_resolve_proxy_or_send_request() {
    let failure = download_image(
        URL.into(),
        &AtomicBool::new(true),
        || panic!("cancelled call must not read proxy settings"),
        |_, _, _| panic!("cancelled call must not send a network request"),
    )
    .expect_err("cancelled download");
    assert_eq!((failure.code, failure.kind), (1, "runtime"));
    assert_eq!(failure.diagnostic_reason, Some("cancelled"));
}

#[test]
fn lost_download_worker_reports_runtime_instead_of_empty_bytes() {
    let (send, receive) = mpsc::channel();
    drop(send);
    let failure = receive_download(&AtomicBool::new(false), &AtomicBool::new(false), &receive)
        .expect_err("worker exited without a result");
    assert_eq!((failure.code, failure.kind), (1, "runtime"));
    assert_eq!(failure.diagnostic_reason, Some("download_worker_lost"));
    assert!(failure.message.contains("意外结束"));
}

#[test]
fn body_read_failure_is_network_error() {
    let response = Response::builder()
        .body(Body::builder().reader(FailingReader))
        .expect("failing body fixture");
    let error = serve(URL, &[URL], vec![response], 3).expect_err("body error");
    assert_eq!((error.code, error.kind), (1, "network"));
    assert!(
        error.message.contains("读取图片响应失败"),
        "{}",
        error.message
    );
}

#[test]
fn relative_then_https_redirects_deliver_original_body_bytes() {
    let url = "http://images.example.invalid/a.png";
    let target = "https://cdn.example.invalid/final.png";
    let (result, logs) = capture_logs(|| {
        serve(
            url,
            &[url, "http://images.example.invalid/next.png", target],
            vec![
                redirect(302, "/next.png"),
                redirect(308, target),
                body(200, b"img"),
            ],
            3,
        )
    });
    assert_eq!(result.expect("download"), b"img");
    let completion = logs
        .lines()
        .find(|line| line.contains("image_download_completed"))
        .expect("completion diagnostic");
    assert!(completion.contains("bytes=3"), "{completion}");
    assert!(completion.contains("redirect_hop=2"), "{completion}");
}

#[test]
fn a_third_redirect_does_not_start_a_fourth_request() {
    let error = serve(
        URL,
        &[
            URL,
            "https://images.example.invalid/second.png",
            "https://images.example.invalid/third.png",
        ],
        vec![
            redirect(301, "/second.png"),
            redirect(302, "/third.png"),
            redirect(307, "/fourth.png"),
        ],
        3,
    )
    .expect_err("too many redirects");
    assert_eq!((error.code, error.kind), (1, "network"));
    assert!(
        error.message.contains("重定向次数过多"),
        "{}",
        error.message
    );
}

#[test]
fn redirects_reject_missing_invalid_downgraded_or_credentialed_targets() {
    for (response, detail) in [
        (body(302, b""), "未返回有效的重定向地址"),
        (redirect(302, "http://[bad"), "重定向目标地址无效"),
        (
            redirect(302, "http://example.invalid/a"),
            "已拒绝图片重定向",
        ),
        (
            redirect(303, "https://user:pass@example.invalid/a"),
            "已拒绝图片重定向",
        ),
    ] {
        let error = serve(URL, &[URL], vec![response], 3).expect_err("unsafe redirect");
        assert_eq!((error.code, error.kind), (1, "network"));
        assert!(error.message.contains(detail), "{}", error.message);
    }
    let error = serve("not a URL", &["not a URL"], vec![redirect(302, "/next")], 3)
        .expect_err("invalid redirect source");
    assert!(
        error.message.contains("重定向源地址无效"),
        "{}",
        error.message
    );
}

#[test]
fn http_failure_logs_status_and_route_without_request_or_body_secrets() {
    let secret_url =
        "https://private-user:private-pass@images.example.invalid/private-path?token=private-token";
    let (result, logs) = capture_logs(|| {
        serve(
            secret_url,
            &[secret_url],
            vec![body(404, b"private-body")],
            3,
        )
    });
    let error = result.expect_err("bad status");
    assert_eq!((error.code, error.kind), (1, "network"));
    assert!(error.message.contains("HTTP 404"), "{}", error.message);
    let failed = logs
        .lines()
        .find(|line| line.contains("http_status=404"))
        .expect("HTTP failure diagnostic");
    for field in [
        "response_status",
        "route=\"direct\"",
        "attempt=1",
        "operation_id=",
    ] {
        assert!(failed.contains(field), "{failed}");
    }
    assert!(
        logs.lines()
            .any(|line| line.contains("elapsed_ms=") && line.contains("response_status")),
        "{logs}"
    );
    for secret in [
        "private-user",
        "private-pass",
        "private-path",
        "private-token",
        "private-body",
    ] {
        assert!(!logs.contains(secret), "{logs}");
    }
}
