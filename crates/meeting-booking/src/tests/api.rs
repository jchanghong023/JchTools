use super::{response, sample, session, Calls, Mock, B};
use crate::{
    api::{self, Booking, Client, Error, Response},
    store, Task,
};
use serde_json::{json, Value};
use std::{collections::VecDeque, rc::Rc};

fn mock_client(replies: Vec<Response>, calls: &Calls) -> Client {
    Client::new(
        Box::new(Mock {
            replies: VecDeque::from(replies),
            calls: Rc::clone(calls),
        }),
        "sample".into(),
        "dummy".into(),
    )
}

fn redirect_to(target: &str) -> Response {
    Response {
        status: 302,
        headers: format!("Location: {target}"),
        body: Value::Null,
    }
}

#[test]
fn classify_missing_code_does_not_imply_success() {
    super::set_clock(B);
    for (http, body) in [
        (200, json!({"error":"失效"})),
        (200, json!({})),
        (200, json!({"code":null})),
        (200, json!({"code":0,"success":"false"})),
        (202, json!({"code":0})),
        (200, json!({"code":false})),
        (200, json!({"code":"0","success":false})),
        (307, json!({})),
        (500, json!({"code":0})),
        (204, json!({"code":0})),
        (400, json!({"code":0})),
        (200, json!({"code":0,"errors":[1]})),
        (200, json!({"code":0,"errorCode":"E1"})),
        (200, json!({"code":0,"message":"预约失败"})),
        (201, json!({"code":"0","success":true,"errorMessage":"预约冲突"})),
        (200, json!({"code":0,"msg":"未受理"})),
        (200, json!({"code":0,"status":"done"})),
        (200, json!({"code":0,"ok":false})),
        (200, json!({"code":0,"data":{"success":false,"error":"未受理"}})),
        (201, json!({"code":"0","data":{"unknown":true}})),
    ] {
        assert!(
            matches!(
                api::classify(&response(http, body.clone())),
                Booking::Unknown
            ),
            "{http} {body}"
        );
    }
    for code in [json!(0), json!("0")] {
        for http in [200, 201] {
            assert!(matches!(
                api::classify(&response(http, json!({"code":code}))),
                Booking::Success
            ));
        }
        assert!(matches!(
            api::classify(&response(
                200,
                json!({"code":code,"success":true,"ok":true})
            )),
            Booking::Success
        ));
    }
    assert!(matches!(
        api::classify(&response(401, json!({}))),
        Booking::Refresh
    ));
    assert!(matches!(
        api::classify(&response(403, json!({}))),
        Booking::Refresh
    ));
    assert!(matches!(
        api::classify(&Response {
            status: 429,
            headers: "Retry-After: 120".into(),
            body: Value::Null,
        }),
        Booking::Limited(until) if until == B + 120_000
    ));
    assert!(matches!(
        api::classify(&response(400, json!({"code":11007}))),
        Booking::Rejected(reason) if reason.contains("最长预约时长")
    ));
    assert!(matches!(
        api::classify(&response(409, json!({"code":"11008","details":[{"advanceDays":3}]}))),
        Booking::Rejected(reason) if reason.contains("提前 3 天")
    ));
    assert!(matches!(
        api::classify(&response(422, json!({"code":11008}))),
        Booking::Rejected(reason) if reason.contains("尚未开放预约")
    ));
    assert!(matches!(
        api::classify(&response(200, json!({"code":9876}))),
        Booking::Unknown
    ));
}

#[test]
fn query_refresh_and_booking() -> api::Reply<()> {
    super::set_clock(B);
    let calls = Calls::default();
    let one = json!({"id":17,"displayName":"U8-A","capacity":"10","state":null,"maxBookingTime":0});
    let mut client = session(
        vec![
            response(401, Value::Null),
            response(200, json!({"token":"second"})),
            response(200, json!({"rooms":vec![one;30],"totalSize":"31"})),
            response(
                200,
                json!({"rooms":[{"id":"17","displayName":"U8-A","capacity":10,"state":"normal"}]}),
            ),
            response(200, json!({"code":0})),
        ],
        &calls,
    );
    let rooms = client.search("u8", 10, &|| false)?;
    assert_eq!(rooms.len(), 1);
    assert_eq!(rooms[0].id, "17");
    assert_eq!(calls.borrow().len(), 9);
    let task = store::create(sample(), 0, "e", "guest").map_err(|_| Error::Protocol)?;
    assert!(matches!(
        client.book(&rooms[0], &task, &|| false)?,
        Booking::Success
    ));
    let sent = calls.borrow();
    assert_eq!(sent.len(), 10);
    assert!(sent[9].1.contains("Authorization: second\r\n"));
    assert!(sent[9].1.contains("x-xsrf-token: demo"));
    assert_eq!(
        sent[9].2["roomBookings"][0],
        json!({"roomId":"17","length":90,"startTime":task.start / 1_000})
    );
    Ok(())
}

#[test]
fn next_day_booking_sends_unix_seconds_on_every_attempt() -> api::Reply<()> {
    let form = crate::Form {
        keyword: "U8-2".into(),
        date: "2026-12-18".into(),
        from: "09:00".into(),
        to: "10:00".into(),
        ..sample()
    };
    let now = chrono::DateTime::parse_from_rfc3339("2026-12-17T17:20:00+08:00")
        .map_err(|_| Error::Protocol)?
        .timestamp_millis();
    let task = store::create(form, now, "e", "guest").map_err(|_| Error::Protocol)?;
    assert_eq!(task.start, 1_797_555_600_000);
    assert_eq!(task.start - now, 940 * 60_000);
    assert_eq!(task.next, now + 300_000);
    let calls = Calls::default();
    let mut client = session(
        vec![
            response(
                200,
                json!({"rooms":[{"id":17,"displayName":"U8-2","capacity":10,"advanceDays":3}]}),
            ),
            response(429, Value::Null),
            response(200, json!({"code":0})),
        ],
        &calls,
    );
    let rooms = client.search(&task.form.keyword, task.form.capacity, &|| false)?;
    assert!(matches!(
        client.book(&rooms[0], &task, &|| false)?,
        Booking::Limited(_)
    ));
    assert!(matches!(
        client.book(&rooms[0], &task, &|| false)?,
        Booking::Success
    ));
    let sent = calls.borrow();
    for request in &sent[6..=7] {
        assert_eq!(
            request.2["roomBookings"],
            json!([{"roomId":17,"length":60,"startTime":1_797_555_600}])
        );
    }
    Ok(())
}

#[test]
fn cancel_and_allowed_origins() {
    let calls = Calls::default();
    let mut client = session(vec![], &calls);
    assert_eq!(client.login(&|| true), Err(Error::Cancelled));
    assert!(calls.borrow().is_empty());
    for ok in [
        "https://login.huawei.com/login1/rest/hwidcenter/login",
        "https://login.inner.welink.huawei.com/sso/v1/loginenduser",
        "https://inner.welink.huawei.com/meetingroom/",
        "https://inner.welink.huawei.com:443/meetingroom/",
    ] {
        assert!(url::Url::parse(ok).is_ok_and(|u| api::allowed(&u)), "{ok}");
    }
    for denied in [
        "https://inner.welink.huawei.com.evil.invalid/",
        "http://login.huawei.com/",
        "https://login.huawei.com:8080/",
        "https://login.huawei.com:0/",
        "https://user@login.huawei.com/",
        "https://user:secret@login.huawei.com/",
        "https://uniportal.huawei.com/",
        "https://other.huawei.com/",
        "https://login.huawei.com.evil.invalid/",
    ] {
        assert!(
            url::Url::parse(denied).is_ok_and(|u| !api::allowed(&u)),
            "{denied}"
        );
    }
}

#[test]
fn login_w3_rejections() {
    let cases: Vec<(Response, fn(&Error) -> bool, &str)> = vec![
        (response(401, Value::Null), |e| *e == Error::Auth, "401"),
        (response(403, Value::Null), |e| *e == Error::Auth, "403"),
        (response(500, Value::Null), |e| *e == Error::Network, "500"),
        (
            response(429, Value::Null),
            |e| matches!(e, Error::Rate(_)),
            "429",
        ),
        (response(200, json!([])), |e| *e == Error::Auth, "array"),
        (
            response(200, json!({"statusCode":1})),
            |e| *e == Error::Auth,
            "statusCode 1",
        ),
        (
            response(200, json!({"statusCode":"x"})),
            |e| *e == Error::Auth,
            "statusCode x",
        ),
        (
            redirect_to("https://login.huawei.com/next"),
            |e| *e == Error::Auth,
            "redirect",
        ),
    ];
    for (reply, matches, label) in cases {
        let calls = Calls::default();
        let mut client = mock_client(vec![reply], &calls);
        let result = client.login(&|| false);
        assert!(
            matches!(&result, Err(e) if matches(e)),
            "{label}: {result:?}"
        );
        assert_eq!(calls.borrow().len(), 1, "{label}");
    }
    // 传输层无响应时按协议错误收敛，且密码只发送一次（已记录的请求）。
    let calls = Calls::default();
    let mut empty = mock_client(vec![], &calls);
    assert_eq!(empty.login(&|| false), Err(Error::Protocol));
    assert_eq!(calls.borrow().len(), 1);
    assert_eq!(calls.borrow()[0].2["password"], "dummy");
}

#[test]
fn sso_code_on_unavailable_landing_does_not_authorize_callback() {
    let calls = Calls::default();
    let mut client = mock_client(
        vec![
            response(200, json!({"statusCode":0})),
            redirect_to("https://inner.welink.huawei.com/meetingroom/?code=demo"),
            response(503, Value::Null),
            response(200, Value::Null),
            response(200, json!({"token":"not-from-a-successful-landing"})),
        ],
        &calls,
    );
    assert_eq!(client.login(&|| false), Err(Error::Network));
    assert_eq!(calls.borrow().len(), 3);
}

#[test]
fn login_token_replies() {
    let cases: Vec<(Response, fn(&Result<(), Error>) -> bool, &str)> = vec![
        (
            response(200, json!({"token":"tok"})),
            |r| r.is_ok(),
            "bare token",
        ),
        (
            response(200, json!({"data":123,"token":"tok2"})),
            |r| r.is_ok(),
            "fallback token",
        ),
        (
            response(200, json!({"data":""})),
            |r| *r == Err(Error::Protocol),
            "empty token",
        ),
        (
            response(200, json!({"token":"bad\u{1}value"})),
            |r| *r == Err(Error::Protocol),
            "control token",
        ),
        (
            response(401, Value::Null),
            |r| *r == Err(Error::Expired),
            "token 401",
        ),
        (
            Response {
                status: 302,
                headers: "Location: https://inner.welink.huawei.com/".into(),
                body: json!({}),
            },
            |r| *r == Err(Error::Redirect),
            "token redirect",
        ),
        (
            response(500, Value::Null),
            |r| *r == Err(Error::Network),
            "token 500",
        ),
    ];
    for (token_reply, matches, label) in cases {
        let calls = Calls::default();
        let mut client = mock_client(
            vec![
                response(200, json!({"statusCode":0})),
                redirect_to("https://inner.welink.huawei.com/meetingroom/?code=demo"),
                response(200, Value::Null),
                response(200, Value::Null),
                token_reply,
            ],
            &calls,
        );
        let result = client.login(&|| false);
        assert!(matches(&result), "{label}: {result:?}");
        assert_eq!(calls.borrow().len(), 5, "{label}");
    }
}

#[test]
fn redirect_failure_modes() {
    let failures = vec![
        (super::redirect(302, ""), "missing_location"),
        (super::redirect(302, "https://[bad"), "invalid_location"),
        (
            Response {
                status: 302,
                headers: "location: /first\r\nLocation: /second".into(),
                body: Value::Null,
            },
            "ambiguous_location",
        ),
        (super::redirect(302, "http://login.huawei.com/test"), "origin_denied"),
        (
            super::redirect(302, "https://alice:secret@login.huawei.com/test"),
            "origin_denied",
        ),
        (
            super::redirect(
                302,
                "https://inner.welink.huawei.com/meetingroom/schedule/v1/bookings",
            ),
            "path_denied",
        ),
        (
            super::redirect(
                302,
                "https://inner.welink.huawei.com/meetingroom/schedule/v1/bookings/-/roomBookings/-/spans:search",
            ),
            "path_denied",
        ),
    ];
    for (reply, reason) in failures {
        let calls = Calls::default();
        let mut client = mock_client(vec![response(200, json!({"statusCode":0})), reply], &calls);
        assert_eq!(client.login(&|| false), Err(Error::Redirect), "{reason}");
        assert_eq!(calls.borrow().len(), 2, "{reason}");
        assert_eq!(calls.borrow()[0].2["password"], "dummy");
    }
}

#[test]
fn sso_chain_functional() {
    let calls = Calls::default();
    let mut client = mock_client(
        vec![
            response(200, json!({"statusCode":0})),
            super::redirect(302, "https://login.huawei.com/auth/step"),
            super::redirect(303, "../authorize"),
            super::redirect(307, "//login.inner.welink.huawei.com/bridge"),
            super::redirect(
                302,
                "https://inner.welink.huawei.com/meetingroom/?code=demo",
            ),
            response(200, Value::Null),
            super::redirect(308, "/callback/complete"),
            response(200, Value::Null),
            response(200, json!({"token":"demo-token"})),
        ],
        &calls,
    );
    assert_eq!(client.login(&|| false), Ok(()));
    let requests = calls.borrow();
    assert_eq!(requests.len(), 9);
    assert!(requests[0].2["password"].is_string());
    assert_eq!(requests[2].0, "/auth/step");
    assert_eq!(requests[3].0, "/authorize");
    assert_eq!(requests[6].0, "/sso/v3/auth/callbackCode/switch");
    for (i, (_, headers, body)) in requests.iter().enumerate() {
        assert!(!headers.contains("Authorization:"));
        if i > 0 {
            assert!(body.is_null(), "request {i} body replayed");
        }
        if i == 0 || i == 8 {
            assert!(headers.contains("Accept: application/json"), "request {i}");
        } else {
            assert!(headers.contains("Accept: */*"), "request {i}");
        }
    }
}

#[test]
fn navigation_limits_and_password_not_replayed() {
    for status in [307, 308] {
        let calls = Calls::default();
        let mut client = mock_client(
            vec![super::redirect(
                status,
                "https://login.inner.welink.huawei.com/sso/",
            )],
            &calls,
        );
        assert_eq!(client.login(&|| false), Err(Error::Auth));
        assert_eq!(calls.borrow().len(), 1);
    }
    let calls = Calls::default();
    let mut replies = vec![response(200, json!({"statusCode":0}))];
    replies.extend((0..21).map(|_| super::redirect(302, "/loop")));
    let mut client = mock_client(replies, &calls);
    assert_eq!(client.login(&|| false), Err(Error::Redirect));
    assert_eq!(calls.borrow().len(), 22);
}

#[test]
fn code_landing_variants() {
    // 多个 code：拒绝。
    let calls = Calls::default();
    let mut multi = mock_client(
        vec![
            response(200, json!({"statusCode":0})),
            redirect_to("https://inner.welink.huawei.com/meetingroom/?code=a&code=b"),
            response(200, Value::Null),
        ],
        &calls,
    );
    assert_eq!(multi.login(&|| false), Err(Error::Redirect));
    // 首个 code 为空：不采用后续 code，按缺码处理。
    let calls = Calls::default();
    let mut empty = mock_client(
        vec![
            response(200, json!({"statusCode":0})),
            redirect_to("https://inner.welink.huawei.com/meetingroom/?code=&code=b"),
            response(200, Value::Null),
        ],
        &calls,
    );
    assert_eq!(empty.login(&|| false), Err(Error::Auth));
    // 直接落在非会议室页面且无 code：拒绝跳转落点。
    let calls = Calls::default();
    let mut other = mock_client(
        vec![
            response(200, json!({"statusCode":0})),
            response(200, Value::Null),
        ],
        &calls,
    );
    assert_eq!(other.login(&|| false), Err(Error::Redirect));
    // 落在会议室页面但无 code：认证失败。
    let calls = Calls::default();
    let mut meeting = mock_client(
        vec![
            response(200, json!({"statusCode":0})),
            redirect_to("https://inner.welink.huawei.com/meetingroom/"),
            response(200, Value::Null),
        ],
        &calls,
    );
    assert_eq!(meeting.login(&|| false), Err(Error::Auth));
    // 回调端点返回错误状态时按状态收敛，不进入会话令牌请求。
    for (status, expected) in [
        (403, Error::Expired),
        (404, Error::Protocol),
        (500, Error::Network),
    ] {
        let calls = Calls::default();
        let mut client = mock_client(
            vec![
                response(200, json!({"statusCode":0})),
                redirect_to("https://inner.welink.huawei.com/meetingroom/?code=demo"),
                response(200, Value::Null),
                response(status, Value::Null),
            ],
            &calls,
        );
        assert_eq!(client.login(&|| false), Err(expected), "callback {status}");
        assert_eq!(calls.borrow().len(), 4);
    }
    // SSO 落点非 3xx 且无 code 时按落点状态收敛。
    let calls = Calls::default();
    let mut missing = mock_client(
        vec![
            response(200, json!({"statusCode":0})),
            redirect_to("https://login.huawei.com/landing"),
            response(404, Value::Null),
        ],
        &calls,
    );
    assert_eq!(missing.login(&|| false), Err(Error::Protocol));
}

#[test]
fn code_on_trusted_sso_landing_uses_fixed_callback() {
    let calls = Calls::default();
    let mut client = mock_client(
        vec![
            response(200, json!({"statusCode":0})),
            redirect_to("https://inner.welink.huawei.com/sso/finish?code=demo"),
            response(200, Value::Null),
            response(200, Value::Null),
            response(200, json!({"data":"demo-token"})),
        ],
        &calls,
    );
    assert_eq!(client.login(&|| false), Ok(()));
    let requests = calls.borrow();
    assert_eq!(requests.len(), 5);
    assert_eq!(requests[3].0, "/sso/v3/auth/callbackCode/switch");
    assert_eq!(requests[4].0, "/sso/v1/session/token");
}

#[test]
fn expired_xsrf_not_reused_after_refresh() -> api::Reply<()> {
    let calls = Calls::default();
    let mut client = session(
        vec![
            response(401, Value::Null),
            Response {
                status: 200,
                headers:
                    "Set-Cookie: X-XSRF-TOKEN=stale; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Secure"
                        .into(),
                body: json!({"token":"renewed"}),
            },
            response(200, json!({"rooms":[]})),
        ],
        &calls,
    );
    client.search("u8", 10, &|| false)?;
    let requests = calls.borrow();
    assert!(requests[5].1.contains("x-xsrf-token: demo\r\n"));
    assert!(requests[7].1.contains("x-xsrf-token: \r\n"));
    assert!(!requests[7].1.contains("stale"));
    Ok(())
}

#[test]
fn cookie_chain_domain_path_and_rotation() -> api::Reply<()> {
    let calls = Calls::default();
    let mut client = mock_client(
        vec![
            Response {
                status: 200,
                headers: "Set-Cookie: root=parent; Domain=.huawei.com; Path=/; Secure; HttpOnly\r\nSet-Cookie: only=local; Path=/; Secure\r\nSet-Cookie: bad=foreign; Domain=.com; Path=/".into(),
                body: json!({"statusCode":0}),
            },
            Response {
                status: 302,
                headers: "Location: https://inner.welink.huawei.com/meetingroom/?code=demo\r\nSet-Cookie: bridge=one; Path=/sso; Secure\r\nSet-Cookie: root=rotated; Domain=huawei.com; Path=/".into(),
                body: Value::Null,
            },
            response(200, Value::Null),
            Response {
                status: 200,
                headers: "Set-Cookie: root=; Domain=huawei.com; Path=/; Max-Age=0\r\nSet-Cookie: shared=ok; Domain=.inner.welink.huawei.com; Path=/; Secure".into(),
                body: Value::Null,
            },
            Response {
                status: 200,
                headers: "Set-Cookie: X-XSRF-TOKEN=csrf; Path=/; Secure".into(),
                body: json!({"data":"first"}),
            },
            response(200, json!({"rooms":[]})),
        ],
        &calls,
    );
    client.search("u8", 10, &|| false)?;
    let requests = calls.borrow();
    let cookies = |i: usize| {
        requests[i]
            .1
            .lines()
            .find_map(|h| h.strip_prefix("Cookie: "))
            .unwrap_or("")
            .to_owned()
    };
    assert_eq!(cookies(0), "");
    assert_eq!(cookies(1), "root=parent");
    assert_eq!(cookies(2), "root=rotated");
    assert_eq!(cookies(3), "bridge=one; root=rotated");
    assert_eq!(cookies(4), "shared=ok");
    assert!(cookies(5).contains("shared=ok"));
    assert!(cookies(5).contains("X-XSRF-TOKEN=csrf"));
    assert!(requests[5].1.contains("x-xsrf-token: csrf\r\n"));
    Ok(())
}

#[test]
fn cookie_recovery_isolation() -> api::Reply<()> {
    let calls = Calls::default();
    let mut client = session(
        vec![
            Response {
                status: 401,
                headers: "Set-Cookie: private-name=private-old; Domain=huawei.com; Path=/; Secure\r\nSet-Cookie: foreign=private-foreign; Domain=invalid.test; Path=/".into(),
                body: Value::Null,
            },
            Response {
                status: 403,
                headers: "Set-Cookie: private-name=private-new; Domain=huawei.com; Path=/; Secure\r\nSet-Cookie: X-XSRF-TOKEN=; Max-Age=0".into(),
                body: Value::Null,
            },
            response(200, json!({"statusCode":0})),
            super::redirect(302, "https://inner.welink.huawei.com/meetingroom/?code=code"),
            response(200, Value::Null),
            response(200, Value::Null),
            response(200, json!({"token":"token"})),
            response(200, json!({"rooms":[]})),
        ],
        &calls,
    );
    assert!(client.search("u8", 10, &|| false).is_ok());
    let sent = calls.borrow();
    assert_eq!(sent.len(), 13);
    assert!(sent[6].1.contains("private-name=private-old"));
    assert!(sent[7].1.contains("Cookie: private-name=private-new"));
    assert!(!sent[7].1.contains("Authorization:"));
    assert!(sent[12].1.contains("x-xsrf-token: \r\n"));
    drop(sent);
    let other_calls = Calls::default();
    let mut other = mock_client(vec![response(401, Value::Null)], &other_calls);
    assert_eq!(other.login(&|| false), Err(Error::Auth));
    assert!(!other_calls.borrow()[0].1.contains("Cookie:"));
    Ok(())
}

#[test]
fn refresh_rotates_xsrf_scope_without_reusing_old_header() -> api::Reply<()> {
    let calls = Calls::default();
    let mut client = session(
        vec![
            Response {
                status: 401,
                headers: "Set-Cookie: X-XSRF-TOKEN=old; Path=/; Secure".into(),
                body: Value::Null,
            },
            Response {
                status: 200,
                headers: "Set-Cookie: X-XSRF-TOKEN=new; Secure".into(),
                body: json!({"token":"renewed"}),
            },
            response(200, json!({"rooms":[]})),
        ],
        &calls,
    );
    client.search("u8", 10, &|| false)?;
    let sent = calls.borrow();
    assert!(sent[7].1.contains("x-xsrf-token: new\r\n"));
    assert!(!sent[7].1.contains("x-xsrf-token: old\r\n"));
    Ok(())
}

#[test]
fn uniportal_sso_navigation_only() {
    let calls = Calls::default();
    let mut client = mock_client(
        vec![
            Response {
                status: 200,
                headers: "Set-Cookie: sso=shared; Domain=.huawei.com; Path=/; Secure\r\nSet-Cookie: private=local; Path=/; Secure".into(),
                body: json!({"statusCode":0}),
            },
            super::redirect(302, "https://uniportal.huawei.com/example/sso/start?state=demo"),
            super::redirect(302, "/example/sso/finish"),
            super::redirect(302, "https://inner.welink.huawei.com/meetingroom/?code=demo"),
            response(200, Value::Null),
            response(200, Value::Null),
            response(200, json!({"token":"demo-token"})),
        ],
        &calls,
    );
    assert_eq!(client.login(&|| false), Ok(()));
    let sent = calls.borrow();
    assert_eq!(sent.len(), 7);
    assert_eq!(sent[2].0, "/example/sso/start");
    assert_eq!(sent[3].0, "/example/sso/finish");
    for (_, headers, body) in &sent[2..=3] {
        assert!(body.is_null());
        assert!(headers.contains("sso=shared"));
        assert!(!headers.contains("private=local"));
        assert!(!headers.contains("Authorization:"));
        assert!(!headers.contains("x-xsrf-token:"));
    }
    assert_eq!(sent[5].0, "/sso/v3/auth/callbackCode/switch");
    assert_eq!(sent[6].0, "/sso/v1/session/token");
}

#[test]
fn follow_dynamic_sso_to_final_code() {
    struct Chain(usize);
    impl api::Transport for Chain {
        fn request(
            &mut self,
            url: &url::Url,
            headers: &str,
            body: Option<&[u8]>,
            cancel: &dyn Fn() -> bool,
        ) -> api::Reply<Response> {
            if cancel() {
                return Err(Error::Cancelled);
            }
            self.0 += 1;
            assert_eq!(body.is_some(), self.0 == 1);
            assert!(!headers.contains("Authorization:"));
            assert!(!headers.contains("x-xsrf-token:"));
            let origin = url.origin().ascii_serialization();
            let next = match self.0 {
                1 => {
                    assert_eq!(origin, "https://login.huawei.com");
                    return Ok(Response {
                        status: 200,
                        headers: "Set-Cookie: w3=private; Domain=huawei.com; Path=/; Secure".into(),
                        body: json!({"statusCode":0}),
                    });
                }
                2 => "https://uniportal.huawei.com/example/sso/one",
                3 => "/example/sso/two",
                4 => "https://api.inner.welink.huawei.com/sso/example/callback?code=intermediate",
                5 => {
                    assert_eq!(origin, "https://api.inner.welink.huawei.com");
                    assert_eq!(url.query(), Some("code=intermediate"));
                    assert!(headers.contains("w3=private"));
                    "https://new-idp.example.org/unknown/step"
                }
                6 => {
                    assert_eq!(origin, "https://new-idp.example.org");
                    assert!(!headers.contains("w3=private"));
                    return Ok(Response {
                        status: 302,
                        headers: "Location: ./continue\r\nSet-Cookie: idp=isolated; Path=/; Secure\r\nSet-Cookie: second=exact; Domain=new-idp.example.org; Path=/; Secure".into(),
                        body: Value::Null,
                    });
                }
                7 => {
                    assert_eq!(url.path(), "/unknown/continue");
                    assert!(headers.contains("idp=isolated"));
                    assert!(headers.contains("second=exact"));
                    assert!(!headers.contains("w3=private"));
                    "https://next-idp.huawei.com/new/step"
                }
                8 => {
                    assert_eq!(origin, "https://next-idp.huawei.com");
                    assert!(!headers.contains("idp=isolated"));
                    "https://inner.welink.huawei.com/new/landing?code=final%2Bvalue"
                }
                9 => {
                    assert_eq!(origin, "https://inner.welink.huawei.com");
                    assert_eq!(url.path(), "/new/landing");
                    assert_eq!(url.query(), Some("code=final%2Bvalue"));
                    assert!(!headers.contains("idp=isolated"));
                    assert!(!headers.contains("second=exact"));
                    return Ok(response(200, Value::Null));
                }
                10 => {
                    assert_eq!(origin, "https://login.inner.welink.huawei.com");
                    assert_eq!(url.path(), "/sso/v3/auth/callbackCode/switch");
                    assert_eq!(url.query(), Some("code=final%2Bvalue"));
                    "https://another.example.org:8443/new/callback"
                }
                11 => {
                    assert_eq!(origin, "https://another.example.org:8443");
                    assert!(!headers.contains("w3=private"));
                    assert!(!headers.contains("idp=isolated"));
                    return Ok(response(200, Value::Null));
                }
                12 => {
                    assert_eq!(
                        url.as_str(),
                        "https://inner.welink.huawei.com/sso/v1/session/token"
                    );
                    return Ok(response(200, json!({"token":"demo"})));
                }
                _ => return Err(Error::Protocol),
            };
            Ok(super::redirect(302, next))
        }
    }
    let mut client = Client::new(Box::new(Chain(0)), "sample".into(), "dummy".into());
    assert_eq!(client.login(&|| false), Ok(()));
}

#[test]
fn external_navigation_cannot_supply_session_code() {
    let calls = Calls::default();
    let mut client = mock_client(
        vec![
            response(200, json!({"statusCode":0})),
            super::redirect(
                302,
                "https://inner.welink.huawei.com.example.org/entry?code=foreign",
            ),
            response(200, Value::Null),
        ],
        &calls,
    );
    assert_eq!(client.login(&|| false), Err(Error::Redirect));
    let sent = calls.borrow();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[2].0, "/entry");
    assert!(!sent[2].1.contains("Authorization:"));
    assert!(sent[2].2.is_null());
}

#[test]
fn external_redirect_cannot_force_callback() {
    for endpoint in [
        "https://login.inner.welink.huawei.com/sso/v3/auth/callbackCode/switch?code=foreign",
        "https://inner.welink.huawei.com/nonexistent?code=foreign",
    ] {
        let calls = Calls::default();
        let mut client = mock_client(
            vec![
                response(200, json!({"statusCode":0})),
                super::redirect(302, "https://example.org/entry"),
                super::redirect(302, endpoint),
                response(404, Value::Null),
            ],
            &calls,
        );
        assert_eq!(client.login(&|| false), Err(Error::Redirect));
        assert_eq!(calls.borrow().len(), 3);
    }
}

#[test]
fn spans_cannot_be_opened_as_login_redirect() {
    let calls = Calls::default();
    let mut client = mock_client(
        vec![
            response(200, json!({"statusCode":0})),
            super::redirect(
                302,
                "https://inner.welink.huawei.com/meetingroom/schedule/v1/bookings/-/roomBookings/-/spans:search",
            ),
        ],
        &calls,
    );
    assert_eq!(client.login(&|| false), Err(Error::Redirect));
    assert!(client.login_blocked(Error::Redirect));
    assert_eq!(calls.borrow().len(), 2);
}

#[test]
fn recover_variants() -> api::Reply<()> {
    // 令牌刷新成功。
    let calls = Calls::default();
    let mut client = mock_client(vec![response(200, json!({"token":"tok"}))], &calls);
    client.recover(&|| false)?;
    assert_eq!(calls.borrow().len(), 1);
    assert_eq!(calls.borrow()[0].0, "/sso/v1/session/token");
    // 令牌失效后重置连接并重新登录。
    let calls = Calls::default();
    let mut client = mock_client(
        vec![
            response(401, Value::Null),
            response(200, json!({"statusCode":0})),
            redirect_to("https://inner.welink.huawei.com/meetingroom/?code=demo"),
            response(200, Value::Null),
            response(200, Value::Null),
            response(200, json!({"data":"tok"})),
        ],
        &calls,
    );
    client.recover(&|| false)?;
    assert_eq!(calls.borrow().len(), 6);
    // 其他错误不触发重新登录。
    let calls = Calls::default();
    let mut client = mock_client(vec![response(500, Value::Null)], &calls);
    assert_eq!(client.recover(&|| false), Err(Error::Network));
    assert_eq!(calls.borrow().len(), 1);
    Ok(())
}

#[test]
fn search_variants() -> api::Reply<()> {
    // rooms 不是数组。
    let calls = Calls::default();
    let mut client = session(vec![response(200, json!({"rooms":{}}))], &calls);
    assert_eq!(client.search("u8", 10, &|| false), Err(Error::Protocol));
    // 页面状态错误按网络错误收敛。
    let calls = Calls::default();
    let mut client = session(vec![response(503, Value::Null)], &calls);
    assert_eq!(client.search("u8", 10, &|| false), Err(Error::Network));
    // 已有令牌时取消不发送查询请求。
    let calls = Calls::default();
    let mut client = session(vec![], &calls);
    client.login(&|| false)?;
    assert_eq!(client.search("u8", 10, &|| true), Err(Error::Cancelled));
    assert_eq!(calls.borrow().len(), 5);
    // totalSize 恰好满一页时不再请求下一页。
    let page: Vec<Value> = (0..30)
        .map(|i| json!({"id":i,"displayName":format!("U8-{i}"),"capacity":10}))
        .collect();
    let calls = Calls::default();
    let mut client = session(
        vec![response(200, json!({"rooms":page,"totalSize":30}))],
        &calls,
    );
    let result = client.search_with_scope("u8", 10, &|| false)?;
    assert_eq!(result.rooms.len(), 30);
    assert!(!result.truncated);
    assert_eq!(calls.borrow().len(), 6);

    // HTTP 成功不代表分页成功；第二页的错误不能产出第一页候选。
    let calls = Calls::default();
    let mut client = session(
        vec![
            response(
                200,
                json!({"rooms":vec![json!({"id":7,"displayName":"U8-A","capacity":10});30]}),
            ),
            response(200, json!({"error":"查询失败","rooms":[]})),
        ],
        &calls,
    );
    assert_eq!(client.search("u8", 10, &|| false), Err(Error::Protocol));
    assert_eq!(calls.borrow().len(), 7);
    // 五页上限耗尽后返回已收集结果。
    let mut pages = Vec::new();
    for page_index in 0..5 {
        let rooms_page: Vec<Value> = (0..30)
            .map(|i| {
                json!({"id":page_index * 30 + i,"displayName":format!("U8-{}-{}", page_index, i),"capacity":10})
            })
            .collect();
        pages.push(response(200, json!({"rooms":rooms_page,"totalSize":1000})));
    }
    let calls = Calls::default();
    let mut client = session(pages, &calls);
    let result = client.search_with_scope("u8", 10, &|| false)?;
    assert_eq!(result.rooms.len(), 150);
    assert!(result.truncated);
    assert_eq!(calls.borrow().len(), 10);
    Ok(())
}

#[test]
fn room_filtering() {
    let room =
        json!({"id":17,"displayName":"U8-A","capacity":10,"advanceDays":"3","maxBookingTime":120});
    let Some(found) = api::room(&room, "u8", 10) else {
        panic!("满足搜索条件的会议室应当可见");
    };
    assert_eq!(found.capacity, 10);
    assert_eq!(found.advance, Some(3));
    assert_eq!(found.limit, Some(120));
    let mut zero_limit = room.clone();
    zero_limit["maxBookingTime"] = json!(0);
    assert_eq!(
        api::room(&zero_limit, "u8", 10).map(|r| r.limit),
        Some(None)
    );
    for (value, key, min) in [
        (json!({"displayName":"U8-A","capacity":10}), "u8", 10),
        (json!({"id":17,"capacity":10}), "u8", 10),
        (json!({"id":17,"displayName":"U8-A"}), "u8", 10),
        (
            json!({"id":"","displayName":"U8-A","capacity":10}),
            "u8",
            10,
        ),
        (
            json!({"id":"  ","displayName":"U8-A","capacity":10}),
            "u8",
            10,
        ),
        (
            json!({"id":true,"displayName":"U8-A","capacity":10}),
            "u8",
            10,
        ),
        (json!({"id":17,"displayName":"U8-A","capacity":9}), "u8", 10),
        (
            json!({"id":17,"displayName":"U8-A","capacity":10,"state":"closed"}),
            "u8",
            10,
        ),
        (
            json!({"id":17,"displayName":"Other","capacity":10}),
            "u8",
            10,
        ),
        (
            json!({"id":17,"displayName":"U8-A","capacity":-1}),
            "u8",
            10,
        ),
    ] {
        assert!(api::room(&value, key, min).is_none(), "{value}");
    }
    let mut no_state = room.clone();
    no_state["state"] = json!(null);
    assert!(api::room(&no_state, "U8", 10).is_some());
}

#[test]
fn book_variants() -> api::Reply<()> {
    let room = crate::Room {
        id: json!(17),
        name: "U8-A".into(),
        capacity: 10,
        advance: None,
        limit: None,
    };
    let task = store::create(sample(), 0, "e", "guest").map_err(|_| Error::Protocol)?;
    // 预约提交本身不自动登录（由查询/核实路径先建立会话），令牌为空时在发送前拒绝。
    let calls = Calls::default();
    let mut client = session(vec![response(200, json!({"code":0}))], &calls);
    assert!(matches!(
        client.book(&room, &task, &|| false),
        Err(Error::Protocol)
    ));
    assert!(calls.borrow().is_empty());
    client.login(&|| false)?;
    assert!(matches!(
        client.book(&room, &task, &|| false)?,
        Booking::Success
    ));
    assert_eq!(calls.borrow().len(), 6);
    // 登录后的分类结果。
    for (reply, check, label) in [
        (
            response(401, Value::Null),
            (|b: &Booking| matches!(b, Booking::Refresh)) as fn(&Booking) -> bool,
            "401",
        ),
        (
            response(429, Value::Null),
            (|b: &Booking| matches!(b, Booking::Limited(_))) as fn(&Booking) -> bool,
            "429",
        ),
        (
            response(500, Value::Null),
            (|b: &Booking| matches!(b, Booking::Unknown)) as fn(&Booking) -> bool,
            "500",
        ),
        (
            response(400, json!({"code":11008,"details":[{"advanceDays":2}]})),
            (|b: &Booking| matches!(b, Booking::Rejected(reason) if reason.contains("提前 2 天")))
                as fn(&Booking) -> bool,
            "advance",
        ),
    ] {
        let calls = Calls::default();
        let mut client = session(vec![reply], &calls);
        client.login(&|| false)?;
        let booked = client.book(&room, &task, &|| false)?;
        assert!(check(&booked), "{label}");
    }
    // 取消时不发送预约请求。
    let calls = Calls::default();
    let mut client = session(vec![], &calls);
    client.login(&|| false)?;
    assert!(matches!(
        client.book(&room, &task, &|| true),
        Err(Error::Cancelled)
    ));
    assert_eq!(calls.borrow().len(), 5);
    Ok(())
}

/// 用于判定命中的完整 span：房间、起止时间与时长均与任务一致。
fn complete_span(t: &Task, extra: Value) -> Value {
    let mut span = serde_json::Map::new();
    span.insert("roomId".into(), json!(t.room_id.clone()));
    span.insert("startTime".into(), json!(t.start / 1000));
    span.insert("endTime".into(), json!(t.start / 1000 + t.duration * 60));
    span.insert("length".into(), json!(t.duration));
    if let Value::Object(extra) = extra {
        span.extend(extra);
    }
    Value::Object(span)
}

#[test]
fn booked_pagination_and_pending() -> api::Reply<()> {
    // 分页第二页命中。
    let page1: Vec<Value> = (0..15).map(|_| json!({"roomId":18})).collect();
    let calls = Calls::default();
    let mut t = Task::default();
    t.room_id = "17".into();
    let page2 = complete_span(&t, json!({}));
    let mut client = session(
        vec![
            response(200, json!({"totalSize":16,"spans":page1})),
            response(200, json!({"totalSize":16,"spans":[page2]})),
        ],
        &calls,
    );
    assert_eq!(client.booked(&t, &|| false), Ok(true));
    // 全部为待审批时保留待核实错误。
    let calls = Calls::default();
    let mut client = session(
        vec![response(
            200,
            json!({"spans":[complete_span(&Task::default(), json!({"approveState":"pending"}))],
                "totalSize":1}),
        )],
        &calls,
    );
    assert_eq!(
        client.booked(&Task::default(), &|| false),
        Err(Error::PendingApproval)
    );
    // 第二页会话失效后，原会话的页面作废；下次核实从新会话首页开始。
    let calls = Calls::default();
    let mut client = session(
        vec![
            response(
                200,
                json!({"totalSize":16,"spans":vec![json!({"roomId":18});15]}),
            ),
            response(401, Value::Null),
            response(200, json!({"token":"second"})),
            response(
                200,
                json!({"spans":[complete_span(&t, json!({}))],"totalSize":1}),
            ),
        ],
        &calls,
    );
    assert_eq!(
        client.booked(&t, &|| false),
        Err(Error::VerificationRestart)
    );
    assert_eq!(calls.borrow().len(), 8);
    assert_eq!(client.booked(&t, &|| false), Ok(true));
    assert!(calls.borrow()[8].0.ends_with("spans:search"));
    assert!(calls.borrow()[8].1.contains("Authorization: second\r\n"));

    let calls = Calls::default();
    let mut client = session(
        vec![
            response(401, Value::Null),
            response(200, json!({"token":"second"})),
            response(403, Value::Null),
        ],
        &calls,
    );
    assert_eq!(
        client.booked(&t, &|| false),
        Err(Error::VerificationRestart)
    );
    assert_eq!(client.booked(&t, &|| false), Err(Error::Expired));
    assert_eq!(calls.borrow().len(), 8);
    // 取消时不发送查询。
    let calls = Calls::default();
    let mut client = session(vec![], &calls);
    client.login(&|| false)?;
    assert_eq!(
        client.booked(&Task::default(), &|| true),
        Err(Error::Cancelled)
    );
    assert_eq!(calls.borrow().len(), 5);
    Ok(())
}

#[test]
fn booked_span_matching_rules() {
    let mut t = Task::default();
    t.account = "sample".into();
    t.room_id = "17".into();
    t.start = 1_000_000;
    t.duration = 60;
    let cases: Vec<(Value, bool)> = vec![
        (
            json!({"roomId":17,"startTime":1000,"endTime":4600,"length":60}),
            true,
        ),
        (
            json!({"roomId":"17","startTime":"1000","endTime":"4600","length":"60"}),
            true,
        ),
        (json!({"bookerOrConvenerId":"other","roomId":17}), false),
        (
            complete_span(&t, json!({"bookerOrConvenerId":"SAMPLE"})),
            true,
        ),
        (json!({"roomId":18}), false),
        (
            json!({"roomId":17,"startTime":1000,"endTime":4600,"length":61}),
            false,
        ),
        (
            json!({"roomId":17,"startTime":1000,"endTime":4600,"length":60,
                "cancelled":true}),
            false,
        ),
    ];
    for (span, expected) in cases {
        let calls = Calls::default();
        let mut client = session(
            vec![response(200, json!({"spans":[span.clone()],"totalSize":1}))],
            &calls,
        );
        assert_eq!(client.booked(&t, &|| false), Ok(expected), "{span}");
    }
    let protocol_cases = vec![
        json!({"spans":[{"roomId":true}],"totalSize":1}),
        json!({"spans":[]}),
        json!({"totalSize":0}),
        json!({"spans":[{}],"totalSize":2}),
        json!({"spans":[],"totalSize":1,"code":11008}),
    ];
    for body in protocol_cases {
        let calls = Calls::default();
        let mut client = session(vec![response(200, body.clone())], &calls);
        assert_eq!(
            client.booked(&Task::default(), &|| false),
            Err(Error::Protocol),
            "{body}"
        );
    }
    // 状态为 201 的查询页不符合 spans 协议。
    let calls = Calls::default();
    let mut client = session(
        vec![response(201, json!({"spans":[],"totalSize":0}))],
        &calls,
    );
    assert_eq!(
        client.booked(&Task::default(), &|| false),
        Err(Error::Protocol)
    );
    // 第二页总数变化视为协议错误。
    let page1: Vec<Value> = (0..15).map(|_| json!({"roomId":18})).collect();
    let calls = Calls::default();
    let mut client = session(
        vec![
            response(200, json!({"totalSize":16,"spans":page1})),
            response(200, json!({"totalSize":17,"spans":[{}]})),
        ],
        &calls,
    );
    assert_eq!(client.booked(&t, &|| false), Err(Error::Protocol));
}

#[test]
fn span_with_unrecognized_state_cannot_confirm_or_rule_out_booking() {
    let t = Task {
        account: "sample".into(),
        room_id: "17".into(),
        start: 1_000_000,
        duration: 60,
        ..Task::default()
    };
    for extra in [
        json!({"state":"unknown"}),
        json!({"state":false}),
        json!({"state":null}),
        json!({"state":"unknown","approveState":"approved"}),
        json!({"cancelled":"true"}),
    ] {
        let span = complete_span(&t, extra);
        let calls = Calls::default();
        let page = response(200, json!({"spans":[span],"totalSize":1}));
        let mut client = session(vec![page], &calls);
        assert_eq!(client.booked(&t, &|| false), Err(Error::Protocol), "{span}");
    }
}

#[test]
fn span_status_excludes_only_known_invalid_meetings() {
    let t = Task {
        account: "sample".into(),
        room_id: "17".into(),
        start: 1_000_000,
        duration: 60,
        ..Task::default()
    };
    for (extra, found) in [
        (json!({"approveState":"rejected"}), false),
        (
            json!({"approveState":"approved","state":"completed"}),
            false,
        ),
        (json!({"approveState":"pending","state":"cancelled"}), false),
        (
            json!({"approveState":"approved","state":"inProgress"}),
            true,
        ),
        (json!({"approveState":"needless"}), true),
        (json!({"approveState":"unknown"}), false),
        (json!({}), true),
        (json!({"approveState":"pending"}), false),
    ] {
        let span = complete_span(&t, extra);
        let calls = Calls::default();
        let page = response(200, json!({"spans":[span.clone()],"totalSize":1}));
        let mut client = session(vec![page], &calls);
        let result = client.booked(&t, &|| false);
        match span["approveState"].as_str() {
            Some("pending") if span.get("state").is_none() => {
                assert_eq!(result, Err(Error::PendingApproval), "{span}");
            }
            Some("unknown") => assert_eq!(result, Err(Error::Protocol), "{span}"),
            _ => assert_eq!(result, Ok(found), "{span}"),
        }
    }
    // 缺房间、起止和时长的非空 span 无法核实，按查询异常处理，不得判为命中。
    let calls = Calls::default();
    let mut client = session(
        vec![response(200, json!({"spans":[{}],"totalSize":1}))],
        &calls,
    );
    assert_eq!(
        client.booked(&Task::default(), &|| false),
        Err(Error::Protocol)
    );

    for body in [
        json!({}),
        json!({"spans":[],"totalSize":0,"code":11008}),
        json!({"spans":[null],"totalSize":1}),
        json!({"spans":[],"totalSize":0,"error":"失效"}),
    ] {
        let calls = Calls::default();
        let mut client = session(vec![response(200, body.clone())], &calls);
        assert_eq!(
            client.booked(&Task::default(), &|| false),
            Err(Error::Protocol),
            "{body}"
        );
    }
}

#[test]
fn login_blocked_and_open() -> api::Reply<()> {
    let calls = Calls::default();
    let mut client = session(vec![], &calls);
    for error in [
        Error::Auth,
        Error::Expired,
        Error::Redirect,
        Error::Protocol,
    ] {
        assert!(client.login_blocked(error), "{error:?}");
    }
    for error in [
        Error::Network,
        Error::Rate(1),
        Error::Cancelled,
        Error::PendingApproval,
    ] {
        assert!(!client.login_blocked(error), "{error:?}");
    }
    client.login(&|| false)?;
    assert!(!client.login_blocked(Error::Redirect));
    assert!(!client.login_blocked(Error::Protocol));
    assert!(client.login_blocked(Error::Auth));
    assert!(client.login_blocked(Error::Certificate));

    assert!(api::open(String::new(), "pw".into()).is_err());
    assert!(api::open("user".into(), String::new()).is_err());
    assert!(api::open("  ".into(), "pw".into()).is_err());
    assert!(api::open("user".into(), "pw".into()).is_ok());
    Ok(())
}
