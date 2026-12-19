use std::io::Read as _;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use super::*;
use jchtools_foundation::system_proxy::SystemProxy;
use ureq::http::Response;
use ureq::Body;

fn response(status: u16, body: &[u8]) -> Response<Body> {
    Response::builder()
        .status(status)
        .body(Body::builder().data(body.to_vec()))
        .expect("构造离线响应")
}

// P-16：只接受精确坐标的 200 响应；重定向不跟随，非 200 明确失败。
#[test]
fn accept_only_allows_ok_and_rejects_redirects_and_error_statuses() {
    let body = accept(response(200, b"payload")).expect("200 应通过");
    let mut text = String::new();
    body.into_reader()
        .read_to_string(&mut text)
        .expect("响应体应可读");
    assert_eq!(text, "payload");

    for status in [301_u16, 302, 307] {
        let error = accept(response(status, b"")).expect_err("重定向必须拒绝");
        assert!(error.contains("跳转"), "{status}：{error}");
    }
    for status in [204_u16, 400, 404, 500] {
        let error = accept(response(status, b"")).expect_err("非 200 必须拒绝");
        assert!(
            error.contains(&format!("HTTP {status}")),
            "{status}：{error}"
        );
    }
}

// 取消预置时在任何连接前停止（不触网）。
#[test]
fn get_cancelled_before_connect() {
    let error = receive(
        "https://example.invalid/stable-index.json",
        &SystemProxy::default(),
        Duration::from_secs(30),
        &AtomicBool::new(true),
        &mut send_http,

    )
    .expect_err("预置取消必须立即停止");
    assert!(error.contains("CNB 更新请求未完成"), "{error}");
    assert!(error.contains("已停止"), "{error}");
}


