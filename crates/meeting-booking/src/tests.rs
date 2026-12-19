//! 仅使用离线响应、固定时间与临时数据库，不连接服务或读写用户配置。
use super::{
    api::{self, Booking, Client, Error, Response, Transport},
    store, Form, Phase, Task,
};
use serde_json::{json, Value};
use std::{cell::RefCell, collections::VecDeque, rc::Rc};

fn response(status: u16, body: Value) -> Response {
    Response {
        status,
        headers: String::new(),
        body,
    }
}
fn sample() -> Form {
    Form {
        keyword: "U8".into(),
        capacity: 10,
        date: "2030-01-02".into(),
        from: "14:30".into(),
        to: "16".into(),
        interval: 5,
        minutes: true,
        ..Form::default()
    }
}

#[test]
fn mb02_form_and_mb05_clock() -> Result<(), String> {
    let at = chrono::DateTime::parse_from_rfc3339("2030-01-01T10:32:17+08:00")
        .map_err(|e| e.to_string())?
        .timestamp_millis();
    let mut t = store::create(sample(), at, "a", "guest")?;
    assert_eq!(t.form.topic, "1/2 14:30-16:00 预定");
    assert_eq!(t.duration, 90);
    assert_eq!(super::time(t.next), "01/01 10:35:00");
    let boundary = t.next;
    t.schedule(boundary + 2000, boundary + 362_000);
    assert_eq!(super::time(t.next), "01/01 10:45:00");
    t.last = boundary;
    t.schedule(at, 0);
    assert_eq!(super::time(t.next), "01/01 10:40:00");
    t.form.interval = 7;
    t.schedule(t.anchor + 1435 * 60000, 0);
    assert_eq!(super::time(t.next), "01/02 00:02:00");
    t.form.interval = 30;
    t.form.minutes = false;
    t.last = at;
    t.schedule(at, 0);
    assert_eq!(super::time(t.next), "01/01 10:32:30");
    let mut f = sample();
    f.selection = Some(std::collections::BTreeSet::default());
    assert!(f.prepare(at).is_err());
    f.selection = None;
    f.to = "14:30".into();
    assert!(f.prepare(at).is_err());
    Ok(())
}

#[test]
fn mb04_missing_code_does_not_imply_success() {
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
    ] {
        assert!(matches!(
            api::classify(&response(http, body)),
            Booking::Unknown
        ));
    }
    for code in [json!(0), json!("0")] {
        assert!(matches!(
            api::classify(&response(200, json!({"code":code}))),
            Booking::Success
        ));
    }
    for code in [json!(11007), json!("11008")] {
        assert!(matches!(
            api::classify(&response(400, json!({"code":code}))),
            Booking::Rejected(_)
        ));
    }
}

thread_local! {
    pub(super) static CLOCK: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
    static REQUEST_TIMES: RefCell<Vec<i64>> = const { RefCell::new(Vec::new()) };
}

type Calls = Rc<RefCell<Vec<(String, String, Value)>>>;
struct Mock {
    replies: VecDeque<Response>,
    calls: Calls,
}
impl Transport for Mock {
    fn request(
        &mut self,
        url: &url::Url,
        headers: &str,
        body: Option<&[u8]>,
    ) -> api::Reply<Response> {
        if let Some(at) = CLOCK.get() {
            REQUEST_TIMES.with_borrow_mut(|times| times.push(at));
        }
        self.calls.borrow_mut().push((
            url.path().to_owned(),
            headers.to_owned(),
            body.and_then(|b| serde_json::from_slice(b).ok())
                .unwrap_or_default(),
        ));
        self.replies.pop_front().ok_or(Error::Protocol)
    }
}
fn session(extra: Vec<Response>, calls: &Calls) -> Client {
    let mut replies = VecDeque::from([
        response(200, json!({"statusCode":"0"})),
        Response {
            status: 302,
            headers: "Location: https://inner.welink.huawei.com/meetingroom/?code=demo".into(),
            body: Value::Null,
        },
        response(200, Value::Null),
        response(200, Value::Null),
        Response {
            status: 200,
            headers: "Set-Cookie: X-XSRF-TOKEN=demo; Secure".into(),
            body: json!({"data":"first"}),
        },
    ]);
    replies.extend(extra);
    Client::new(
        Box::new(Mock {
            replies,
            calls: Rc::clone(calls),
        }),
        "sample".into(),
        "dummy".into(),
    )
}

#[test]
fn mb03_mb06_query_refresh_and_booking() -> api::Reply<()> {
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

// MB-04 / MB-05：本地时间和轮询使用毫秒，WeLink 首次提交和重试均使用秒。
#[test]
fn mb04_next_day_booking_sends_unix_seconds_on_every_attempt() -> api::Reply<()> {
    let form = Form {
        keyword: "U8-2".into(),
        date: "2026-12-18".into(),
        from: "09:00".into(),
        to: "10:00".into(),
        ..sample()
    };
    let now = chrono::DateTime::parse_from_rfc3339("2026-12-17T17:20:00+08:00")
        .unwrap()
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
fn mb06_stop_and_redirect() {
    let calls = Calls::default();
    let mut client = session(vec![], &calls);
    assert_eq!(client.login(&|| true), Err(Error::Cancelled));
    assert!(calls.borrow().is_empty());
    for text in [
        "https://inner.welink.huawei.com.evil.invalid/",
        "http://login.huawei.com/",
        "https://login.huawei.com:8080/",
    ] {
        assert!(url::Url::parse(text).is_ok_and(|u| !api::allowed(&u)));
    }
}

#[test]
fn mb07_history_and_crash_recovery() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let path = dir.path().join("state.sqlite3");
    let mut db = rusqlite::Connection::open(&path).map_err(|e| e.to_string())?;
    db.execute_batch(include_str!("schema.sql"))
        .map_err(|e| e.to_string())?;
    store::transaction(&mut db, |_, t| {
        *t = Task {
            phase: Phase::Running,
            pending: Some("first".into()),
            room: "A".into(),
            ..Task::default()
        };
        for i in 0..301 {
            t.log(&format!("第{i}条"));
        }
        store::request_stop(t);
        assert_eq!(t.phase, Phase::Stopping);
        Ok(())
    })?;
    drop(db);
    let mut db = rusqlite::Connection::open(path).map_err(|e| e.to_string())?;
    store::transaction(&mut db, |_, t| {
        assert_eq!(t.logs.len(), 300);
        assert!(t.logs[0].ends_with("第300条"));
        store::interrupted(t);
        assert_eq!(t.phase, Phase::Stopped);
        assert!(t.pending.is_none());
        assert_eq!(t.room, "A");
        Ok(())
    })
}

// 独立进程避免其他并行测试先注册无订阅者的调用点，导致首条事件未被捕获。
fn capture_child(test_name: &str) -> std::io::Result<bool> {
    const MARKER: &str = "JCHTOOLS_TEST_MEETING_LOG_CHILD";
    if std::env::var(MARKER).as_deref() == Ok(test_name) {
        return Ok(true);
    }
    let status = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", test_name, "--nocapture"])
        .env(MARKER, test_name)
        .env_remove("JCH_LOG_LEVEL")
        .status()?;
    assert!(status.success(), "会议日志隔离测试失败");
    Ok(false)
}

#[test]
fn mb06_redirect_failure_logs_reason_without_credentials() -> std::io::Result<()> {
    if !capture_child("tests::mb06_redirect_failure_logs_reason_without_credentials")? {
        return Ok(());
    }
    let log = tempfile::NamedTempFile::new()?;
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(std::sync::Mutex::new(log.reopen()?))
        .finish();
    let calls = Calls::default();
    let mut client = Client::new(
        Box::new(Mock {
            replies: VecDeque::from([
                response(200, json!({"statusCode":0})),
                Response {
                    status: 302,
                    headers:
                        "Location: http://private.invalid/private-path-secret?code=private-code"
                            .into(),
                    body: Value::Null,
                },
            ]),
            calls: Rc::clone(&calls),
        }),
        "private-account".into(),
        "private-password".into(),
    );
    let result = tracing::subscriber::with_default(subscriber, || client.login(&|| false));
    assert_eq!(result, Err(Error::Redirect));
    assert_eq!(calls.borrow().len(), 2);
    let text = std::fs::read_to_string(log.path())?;
    assert_eq!(text.matches("meeting_login_failed").count(), 1);
    assert!(text.contains("ERROR"));
    assert!(text.contains("redirects=1"));
    assert!(text.contains("last_status=302"));
    assert!(text.contains("sso_redirect"));
    assert!(text.contains("origin_denied"));
    assert!(text.contains("private-account"));
    assert!(text.contains("operation_id"));
    assert!(text.contains("request_id"));
    assert!(text.contains("meeting_request_started"));
    assert!(!text.contains("private-password"));
    assert!(!text.contains("private-code"));
    assert!(!text.contains("private-path-secret"));
    assert!(text.contains("private.invalid"));
    assert!(text.contains("path_class"));
    Ok(())
}

#[test]
fn mb06_login_success_logs_correlation_without_secrets() -> std::io::Result<()> {
    if !capture_child("tests::mb06_login_success_logs_correlation_without_secrets")? {
        return Ok(());
    }
    let log = tempfile::NamedTempFile::new()?;
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(std::sync::Mutex::new(log.reopen()?))
        .finish();
    let calls = Calls::default();
    let mut client = session(vec![], &calls);
    assert_eq!(
        tracing::subscriber::with_default(subscriber, || client.login(&|| false)),
        Ok(())
    );
    let text = std::fs::read_to_string(log.path())?;
    for expected in [
        "meeting_login_started",
        "meeting_login_succeeded",
        "sample",
        "operation_id",
        "request_id",
        "sso_redirect",
        "sso_callback",
        "session_token",
        "meeting_redirect",
    ] {
        assert!(text.contains(expected), "missing {expected}: {text}");
    }
    for secret in ["dummy", "code=demo", "X-XSRF-TOKEN", "first"] {
        assert!(!text.contains(secret), "leaked {secret}");
    }
    assert_eq!(text.matches("meeting_request_started").count(), 5);
    assert_eq!(text.matches("event=\"meeting_request\"").count(), 5);
    Ok(())
}

#[test]
fn mb06_retry_identifies_both_attempts_without_query_body() -> std::io::Result<()> {
    if !capture_child("tests::mb06_retry_identifies_both_attempts_without_query_body")? {
        return Ok(());
    }
    let log = tempfile::NamedTempFile::new()?;
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(log.reopen()?))
        .finish();
    let calls = Calls::default();
    let mut client = session(
        vec![
            response(401, Value::Null),
            response(200, json!({"token":"replacement-secret"})),
            response(200, json!({"rooms":[], "totalSize":0})),
        ],
        &calls,
    );
    let result = tracing::subscriber::with_default(subscriber, || {
        client.search("private-input", 4, &|| false)
    });
    assert!(result.is_ok());
    let text = std::fs::read_to_string(log.path())?;
    let requests: Vec<_> = text
        .lines()
        .filter(|line| line.contains("rooms:search") && line.contains("meeting_request_started"))
        .collect();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].contains("attempt=1"));
    assert!(requests[1].contains("attempt=2"));
    let ids: Vec<_> = requests
        .iter()
        .filter_map(|line| line.split_once("request_id="))
        .filter_map(|(_, tail)| tail.split_whitespace().next())
        .collect();
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[0], ids[1]);
    assert!(!text.contains("replacement-secret") && !text.contains("private-input"));
    Ok(())
}

fn redirect(status: u16, target: &str) -> Response {
    Response {
        status,
        headers: format!("location: {target}\r\nSet-Cookie: session=cookie-secret; Secure"),
        body: Value::Null,
    }
}

#[test]
fn mb06_python_sso_chain_and_diagnostics() -> std::io::Result<()> {
    if !capture_child("tests::mb06_python_sso_chain_and_diagnostics")? {
        return Ok(());
    }
    let log = tempfile::NamedTempFile::new()?;
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_max_level(tracing::Level::INFO)
        .with_writer(std::sync::Mutex::new(log.reopen()?))
        .finish();
    let calls = Calls::default();
    let mut client = Client::new(
        Box::new(Mock {
            replies: VecDeque::from([
                response(200, json!({"statusCode":0})),
                redirect(
                    302,
                    "https://login.huawei.com/auth/opaque-secret?state=state-secret",
                ),
                redirect(303, "../authorize"),
                redirect(307, "//login.inner.welink.huawei.com/bridge"),
                redirect(
                    302,
                    "https://inner.welink.huawei.com/meetingroom/?code=code-secret",
                ),
                response(200, Value::Null),
                redirect(308, "/callback/complete"),
                response(200, Value::Null),
                response(200, json!({"token":"token-secret"})),
            ]),
            calls: Rc::clone(&calls),
        }),
        "account".into(),
        "password-secret".into(),
    );
    assert_eq!(
        tracing::subscriber::with_default(subscriber, || client.login(&|| false)),
        Ok(())
    );
    let requests = calls.borrow();
    assert_eq!(requests.len(), 9);
    assert_eq!(requests[0].2["password"], "password-secret");
    assert_eq!(requests[2].0, "/auth/opaque-secret");
    assert_eq!(requests[3].0, "/authorize");
    assert_eq!(requests[6].0, "/sso/v3/auth/callbackCode/switch");
    for (i, (_, headers, body)) in requests.iter().enumerate() {
        assert!(!headers.contains("Authorization:"));
        if i > 0 {
            assert!(body.is_null());
        }
        if i == 0 || i == 8 {
            assert!(headers.contains("Accept: application/json"));
        } else {
            assert!(headers.contains("Accept: */*"));
        }
    }
    let text = std::fs::read_to_string(log.path())?;
    assert_eq!(text.matches("event=\"meeting_redirect\"").count(), 5);
    for expected in [
        "meeting_login_succeeded",
        "decision=\"follow\"",
        "code_present=true",
        "set_cookie_count=1",
        "token_present=true",
        "login.huawei.com",
        "elapsed_ms",
    ] {
        assert!(text.contains(expected), "missing {expected}");
    }
    assert!(!text.contains("-secret"));
    Ok(())
}

#[test]
fn mb06_login_failures_in_default_log() -> std::io::Result<()> {
    if !capture_child("tests::mb06_login_failures_in_default_log")? {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let guard = jchtools_foundation::logging::init(dir.path())
        .ok_or_else(|| std::io::Error::other("未初始化诊断日志"))?;
    let mut failures = vec![
        (redirect(302, ""), "missing_location"),
        (redirect(302, "https://[bad"), "invalid_location"),
        (
            redirect(302, "/first\r\nLocation: /second"),
            "ambiguous_location",
        ),
        (
            redirect(302, "http://login.huawei.com/test"),
            "origin_denied",
        ),
        (
            redirect(302, "https://alice:password-secret@login.huawei.com/test"),
            "origin_denied",
        ),
        (
            redirect(
                302,
                "https://inner.welink.huawei.com/meetingroom/schedule/v1/bookings",
            ),
            "path_denied",
        ),
    ];
    let mut expected = Vec::new();
    for (reply, reason) in failures.drain(..) {
        let calls = Calls::default();
        let mut client = Client::new(
            Box::new(Mock {
                replies: VecDeque::from([response(200, json!({"statusCode":0})), reply]),
                calls: Rc::clone(&calls),
            }),
            "sample-account".into(),
            "password-secret".into(),
        );
        assert_eq!(client.login(&|| false), Err(Error::Redirect));
        assert_eq!(calls.borrow().len(), 2);
        expected.push(reason);
    }
    drop(guard);
    let mut text = String::new();
    for entry in std::fs::read_dir(dir.path().join("logs"))? {
        text.push_str(&std::fs::read_to_string(entry?.path())?);
    }
    assert_eq!(
        text.matches("event=meeting_login_failed").count(),
        expected.len()
    );
    for field in expected.into_iter().chain([
        "w3_sso_v2",
        "sample-account",
        "operation_id=",
        "request_id=",
        "stage=\"sso_redirect\"",
        "last_status=302",
        "set_cookie_count=1",
        "decision=\"stop\"",
        "[ERROR]",
    ]) {
        assert!(text.contains(field), "missing {field}");
    }
    assert!(!text.contains("-secret"));
    Ok(())
}

#[test]
fn mb06_navigation_limits_and_password_not_replayed() {
    for status in [307, 308] {
        let calls = Calls::default();
        let mut client = Client::new(
            Box::new(Mock {
                replies: VecDeque::from([redirect(
                    status,
                    "https://login.inner.welink.huawei.com/sso/",
                )]),
                calls: Rc::clone(&calls),
            }),
            "sample".into(),
            "password-secret".into(),
        );
        assert_eq!(client.login(&|| false), Err(Error::Auth));
        assert_eq!(calls.borrow().len(), 1);
    }
    let calls = Calls::default();
    let mut replies = VecDeque::from([response(200, json!({"statusCode":0}))]);
    replies.extend((0..21).map(|_| redirect(302, "/loop")));
    let mut client = Client::new(
        Box::new(Mock {
            replies,
            calls: Rc::clone(&calls),
        }),
        "sample".into(),
        "dummy".into(),
    );
    assert_eq!(client.login(&|| false), Err(Error::Redirect));
    assert_eq!(calls.borrow().len(), 22);
}

#[test]
fn mb06_code_on_trusted_sso_landing_uses_fixed_callback() {
    let calls = Calls::default();
    let mut client = Client::new(
        Box::new(Mock {
            replies: VecDeque::from([
                response(200, json!({"statusCode":0})),
                redirect(302, "https://inner.welink.huawei.com/sso/finish?code=demo"),
                response(200, Value::Null),
                response(200, Value::Null),
                response(200, json!({"data":"demo-token"})),
            ]),
            calls: Rc::clone(&calls),
        }),
        "sample".into(),
        "dummy".into(),
    );
    assert_eq!(client.login(&|| false), Ok(()));
    let requests = calls.borrow();
    assert_eq!(requests.len(), 5);
    assert_eq!(requests[3].0, "/sso/v3/auth/callbackCode/switch");
    assert_eq!(requests[4].0, "/sso/v1/session/token");
}

#[test]
fn mb06_expired_xsrf_not_reused_after_refresh() -> api::Reply<()> {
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
fn mb06_cookie_chain_domain_path_and_rotation() -> api::Reply<()> {
    let calls = Calls::default();
    let mut client = Client::new(Box::new(Mock {
        replies: VecDeque::from([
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
        ]),
        calls: Rc::clone(&calls),
    }), "sample".into(), "dummy".into());
    client.search("u8", 10, &|| false)?;
    let requests = calls.borrow();
    let cookies = |i: usize| {
        requests[i]
            .1
            .lines()
            .find_map(|h| h.strip_prefix("Cookie: "))
            .unwrap_or("")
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
fn mb06_cookie_recovery_isolation_and_safe_diagnostics() -> std::io::Result<()> {
    if !capture_child("tests::mb06_cookie_recovery_isolation_and_safe_diagnostics")? {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let guard = jchtools_foundation::logging::init(dir.path())
        .ok_or_else(|| std::io::Error::other("未初始化诊断日志"))?;
    let calls = Calls::default();
    let mut client = session(vec![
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
        redirect(302,"https://inner.welink.huawei.com/meetingroom/?code=private-code"),
        response(200,Value::Null),
        response(200,Value::Null),
        response(200,json!({"token":"private-token"})),
        response(200,json!({"rooms":[]})),
    ], &calls);
    assert!(client.search("u8", 10, &|| false).is_ok());
    let sent = calls.borrow();
    assert_eq!(sent.len(), 13);
    assert!(sent[6].1.contains("private-name=private-old"));
    assert!(sent[7].1.contains("Cookie: private-name=private-new"));
    assert!(!sent[7].1.contains("Authorization:"));
    assert!(sent[12].1.contains("x-xsrf-token: \r\n"));
    let other_calls = Calls::default();
    let mut other = Client::new(
        Box::new(Mock {
            replies: VecDeque::from([response(401, Value::Null)]),
            calls: Rc::clone(&other_calls),
        }),
        "another-account".into(),
        "private-password".into(),
    );
    assert_eq!(other.login(&|| false), Err(Error::Auth));
    assert!(!other_calls.borrow()[0].1.contains("Cookie:"));
    drop(guard);
    let mut text = String::new();
    for entry in std::fs::read_dir(dir.path().join("logs"))? {
        text.push_str(&std::fs::read_to_string(entry?.path())?);
    }
    for field in [
        "meeting_cookie_selection",
        "meeting_cookie_update",
        "meeting_cookie_recovery",
        "meeting_cookie_rejected",
        "domain_mismatch",
        "action=\"replace\"",
        "action=\"delete\"",
        "xsrf_source=\"missing\"",
        "selected_count=1",
        "request_id=",
        "domain=\"huawei.com\"",
    ] {
        assert!(text.contains(field), "missing {field}");
    }
    assert!(!text.contains("private-"));
    assert!(!text.contains("X-XSRF-TOKEN"));
    Ok(())
}

#[test]
fn mb06_refresh_rotates_xsrf_scope_without_reusing_old_header() -> api::Reply<()> {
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
fn mb06_uniportal_sso_navigation_only() {
    let calls = Calls::default();
    let mut client = Client::new(Box::new(Mock {
        replies: VecDeque::from([
            Response {
                status: 200,
                headers: "Set-Cookie: sso=shared; Domain=.huawei.com; Path=/; Secure\r\nSet-Cookie: private=local; Path=/; Secure".into(),
                body: json!({"statusCode":0}),
            },
            redirect(302, "https://uniportal.huawei.com/example/sso/start?state=demo"),
            redirect(302, "/example/sso/finish"),
            redirect(302, "https://inner.welink.huawei.com/meetingroom/?code=demo"),
            response(200, Value::Null),
            response(200, Value::Null),
            response(200, json!({"token":"demo-token"})),
        ]),
        calls: Rc::clone(&calls),
    }), "sample".into(), "dummy".into());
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
    for denied in [
        "http://uniportal.huawei.com/",
        "https://uniportal.huawei.com:444/",
        "https://uniportal.huawei.com.evil.invalid/",
        "https://user@uniportal.huawei.com/",
        "https://other.huawei.com/",
    ] {
        assert!(url::Url::parse(denied).is_ok_and(|u| !api::allowed(&u)));
    }
}

#[test]
fn mb06_follow_dynamic_sso_to_final_code() {
    struct Chain(usize);
    impl Transport for Chain {
        fn request(
            &mut self,
            url: &url::Url,
            headers: &str,
            body: Option<&[u8]>,
        ) -> api::Reply<Response> {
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
                    assert!(!headers.contains("idp=isolated"));
                    assert!(!headers.contains("second=exact"));
                    return Ok(response(404, Value::Null));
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
            Ok(redirect(302, next))
        }
    }
    let mut client = Client::new(Box::new(Chain(0)), "sample".into(), "dummy".into());
    assert_eq!(client.login(&|| false), Ok(()));
}

#[test]
fn mb06_external_navigation_cannot_supply_session_code() {
    let calls = Calls::default();
    let mut client = Client::new(
        Box::new(Mock {
            replies: VecDeque::from([
                response(200, json!({"statusCode":0})),
                redirect(
                    302,
                    "https://inner.welink.huawei.com.example.org/entry?code=foreign",
                ),
                response(200, Value::Null),
            ]),
            calls: Rc::clone(&calls),
        }),
        "sample".into(),
        "dummy".into(),
    );
    assert_eq!(client.login(&|| false), Err(Error::Redirect));
    let sent = calls.borrow();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[2].0, "/entry");
    assert!(!sent[2].1.contains("Authorization:"));
    assert!(sent[2].2.is_null());
}

#[test]
fn mb06_external_redirect_cannot_force_callback() {
    for endpoint in [
        "https://login.inner.welink.huawei.com/sso/v3/auth/callbackCode/switch?code=foreign",
        "https://inner.welink.huawei.com/nonexistent?code=foreign",
    ] {
        let calls = Calls::default();
        let mut client = Client::new(
            Box::new(Mock {
                replies: VecDeque::from([
                    response(200, json!({"statusCode":0})),
                    redirect(302, "https://example.org/entry"),
                    redirect(302, endpoint),
                    response(404, Value::Null),
                ]),
                calls: Rc::clone(&calls),
            }),
            "sample".into(),
            "dummy".into(),
        );
        assert_eq!(client.login(&|| false), Err(Error::Redirect));
        assert_eq!(calls.borrow().len(), 3);
    }
}

fn running_task() -> Result<Task, String> {
    let t = Task {
        id: "test".into(),
        phase: Phase::Running,
        account: "sample".into(),
        form: sample(),
        start: super::now() + 3_600_000,
        duration: 90,
        rounds: 1,
        ..Task::default()
    };
    store::modify(|db, current| {
        db.execute("UPDATE meeting_state SET account='sample' WHERE id=1", [])
            .map_err(|e| e.to_string())?;
        *current = t.clone();
        Ok(t)
    })
}

// MB-05：北京时间 2030-01-01 15:00，固定时钟仅属于当前测试线程。
const B: i64 = 1_893_481_200_000;

#[test]
fn mb05_log_distinguishes_target_from_late_submission() -> std::io::Result<()> {
    if !capture_child("tests::mb05_log_distinguishes_target_from_late_submission")? {
        return Ok(());
    }
    let log = tempfile::NamedTempFile::new()?;
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(std::sync::Mutex::new(log.reopen()?))
        .finish();
    let t = prepared(false).map_err(std::io::Error::other)?;
    CLOCK.set(Some(B + 725));
    let mut client = session(
        vec![two_rooms(), response(200, json!({"code":0}))],
        &Calls::default(),
    );
    tracing::subscriber::with_default(subscriber, || super::worker::round(&mut client, &t))
        .map_err(std::io::Error::other)?;
    let text = std::fs::read_to_string(log.path())?;
    assert!(text.contains(&format!("prepared_ms={}", B + 725)));
    let line = text
        .lines()
        .find(|s| s.contains("meeting_submit_time"))
        .ok_or_else(|| std::io::Error::other("缺少预约提交时间"))?;
    assert!(line.contains(&format!("target_ms={}", B + 100)));
    assert!(line.contains(&format!("sent_ms={}", B + 725)));
    assert!(line.contains("delay_ms=625"));
    Ok(())
}

#[test]
fn mb05_prepare_window_and_consumed_boundary() -> Result<(), String> {
    let mut t = store::create(sample(), B - 6000, "", "sample")?;
    assert_eq!(t.next, B);
    assert!(t.summary().contains("15:00:00.100"));
    assert!(!super::worker::begin(&mut t, B - 5001));
    assert!(super::worker::begin(&mut t, B - 5000));
    assert!(t.summary().contains("15:00:00.100"));
    assert_eq!(t.rounds, 1);
    t.schedule(B - 4000, 0);
    assert_eq!(t.next, B + 300_000);
    t.schedule(B, B + 299_500);
    assert_eq!(t.wake_at(), B + 299_500);
    assert!(!super::worker::begin(&mut t, B + 302_000));
    assert_eq!(t.next, B + 600_000);
    let mut short = sample();
    short.interval = 1;
    short.minutes = false;
    let mut t = store::create(short, B - 200, "", "sample")?;
    assert_eq!(t.wake_at(), B - 500);
    assert!(super::worker::begin(&mut t, B - 200));
    t.schedule(B - 600, 0);
    assert_eq!(t.next, B + 1000);
    t.start = t.target();
    assert_eq!(t.wake_at(), t.start);
    assert!(!super::worker::begin(&mut t, B + 1000));
    store::request_stop(&mut t);
    assert_eq!(t.next, 0);
    assert!(!t.summary().contains("计划提交"));
    Ok(())
}

// MB-07：核实请求临时失败或限流后，重新查询仍属于原提交轮次。
#[test]
fn mb07_verification_retries_do_not_start_new_rounds() -> Result<(), String> {
    let mut t = prepared(false)?;
    t.pending = Some("original-submit".into());
    t.room_id = "17".into();
    t.next = 0;

    for (status, until) in [(503, 0), (429, B + 1500)] {
        CLOCK.set(Some(B));
        store::modify(|_, current| {
            *current = t.clone();
            Ok(())
        })?;
        let calls = Calls::default();
        let mut client = session(vec![response(status, Value::Null)], &calls);
        assert!(matches!(
            super::worker::round(&mut client, &t)?,
            super::worker::Outcome::Later(retry) if retry == until
        ));
        assert!(calls.borrow().last().unwrap().0.ends_with("spans:search"));

        t.schedule(B, until);
        let wake = t.wake_at();
        assert!(super::worker::begin(&mut t, wake));
        assert_eq!(t.rounds, 1, "核实重试不应计作新一轮");
        assert_eq!(t.pending.as_deref(), Some("original-submit"));
        assert!(t.summary().starts_with("正在查询预约结果"));
    }

    t.pending = None;
    t.schedule(t.last, 0);
    let wake = t.wake_at();
    assert!(super::worker::begin(&mut t, wake));
    assert_eq!(t.rounds, 2, "下一轮实际预约应正常计数");
    Ok(())
}

fn prepared(immediate: bool) -> Result<Task, String> {
    CLOCK.set(Some(B - 5000));
    REQUEST_TIMES.with_borrow_mut(Vec::clear);
    let mut form = sample();
    form.immediate = immediate;
    let mut t = store::create(form, B - 5000, "", "sample")?;
    assert!(super::worker::begin(&mut t, super::now()));
    store::modify(|db, current| {
        db.execute(
            "UPDATE meeting_state SET account='sample',epoch='' WHERE id=1",
            [],
        )
        .map_err(|e| e.to_string())?;
        *current = t.clone();
        Ok(t)
    })
}

#[test]
fn mb05_search_once_then_submit_at_first_allowed_millisecond() -> Result<(), String> {
    for (immediate, offset, expected) in [
        (false, -5000, 100),
        (false, -1, 100),
        (false, 0, 100),
        (false, 99, 100),
        (false, 100, 100),
        (false, 725, 725),
        (true, -800, -800),
        (true, 0, 100),
        (true, 99, 100),
    ] {
        let t = prepared(immediate)?;
        CLOCK.set(Some(B + offset));
        let calls = Calls::default();
        let mut client = session(vec![two_rooms(), response(200, json!({"code":0}))], &calls);
        assert!(matches!(
            super::worker::round(&mut client, &t)?,
            super::worker::Outcome::Success
        ));
        let sent = calls.borrow();
        assert_eq!(sent.len(), 7);
        assert!(sent[5].0.ends_with("rooms:search"));
        assert_eq!(sent[6].2["roomBookings"][0]["roomId"], 17);
        REQUEST_TIMES.with_borrow(|times| assert_eq!(times[5..], [B + offset, B + expected]));
        assert_eq!(store::read(&store::connect()?)?.rounds, 1);
    }
    Ok(())
}

#[test]
fn mb05_incomplete_empty_and_stale_candidates_never_submit() -> Result<(), String> {
    let room = json!({"id":17,"displayName":"U8-A","capacity":10});
    for (responses, offset, pages) in [
        (vec![response(200, json!({"rooms":[]}))], -5000, 1),
        (
            vec![
                response(200, json!({"rooms":vec![room;30],"totalSize":31})),
                response(503, Value::Null),
            ],
            -5000,
            2,
        ),
        (vec![two_rooms()], 300_000, 1),
    ] {
        let mut t = prepared(false)?;
        CLOCK.set(Some(B + offset));
        let calls = Calls::default();
        let mut client = session(responses, &calls);
        let _ = super::worker::round(&mut client, &t)?;
        assert_eq!(calls.borrow().len(), 5 + pages);
        assert!(calls
            .borrow()
            .iter()
            .all(|(_, _, body)| body.get("roomBookings").is_none()));
        t.schedule(super::now(), 0);
        assert!(t.next > B);
    }
    Ok(())
}

#[test]
fn mb05_registration_failure_and_cancel_prevent_submission() -> Result<(), String> {
    for action in ["stop", "deadline", "account", "storage"] {
        let t = prepared(false)?;
        match action {
            "stop" => store::stop(&t.id)?,
            "deadline" => CLOCK.set(Some(t.start)),
            "account" => store::configure(None)?,
            _ => store::connect()?
                .execute_batch(
                    "CREATE TRIGGER reject_pending BEFORE UPDATE ON meeting_state
                 WHEN json_extract(NEW.task,'$.pending') IS NOT NULL
                 BEGIN SELECT RAISE(ABORT,'write failed'); END;",
                )
                .map_err(|e| e.to_string())?,
        }
        let calls = Calls::default();
        let mut client = session(vec![two_rooms()], &calls);
        let result = super::worker::round(&mut client, &t);
        if action == "storage" {
            assert_eq!(result.err().as_deref(), Some(store::DB));
            assert_eq!(calls.borrow().len(), 6);
        } else {
            assert!(matches!(result?, super::worker::Outcome::Stop));
            assert!(calls.borrow().is_empty());
        }
        assert!(store::read(&store::connect()?)?.pending.is_none());
    }
    Ok(())
}

#[test]
fn mb05_refresh_and_rate_limit_keep_original_budgets() -> Result<(), String> {
    let t = prepared(false)?;
    let calls = Calls::default();
    let mut client = session(
        vec![
            two_rooms(),
            response(401, Value::Null),
            response(200, json!({"token":"second"})),
            response(429, Value::Null),
            response(429, Value::Null),
        ],
        &calls,
    );
    assert!(
        matches!(super::worker::round(&mut client,&t)?, super::worker::Outcome::Later(until) if until == B + 3100)
    );
    REQUEST_TIMES
        .with_borrow(|times| assert_eq!(times[6..], [B + 100, B + 100, B + 100, B + 1600]));
    assert_eq!(
        calls
            .borrow()
            .iter()
            .filter(|(_, _, body)| body.get("roomBookings").is_some())
            .count(),
        3
    );
    Ok(())
}

fn two_rooms() -> Response {
    response(
        200,
        json!({"rooms":[{"id":17,"displayName":"U8-A","capacity":10},{"id":18,"displayName":"U8-B","capacity":11}]}),
    )
}
fn empty_page() -> Response {
    response(200, json!({"totalSize":0,"spans":[]}))
}

#[test]
fn mb04_mb07_two_empty_queries_then_next_room() -> Result<(), String> {
    let t = running_task()?;
    let calls = Calls::default();
    let mut client = session(
        vec![
            two_rooms(),
            response(200, json!({"code":9876})),
            empty_page(),
            empty_page(),
            response(200, json!({"code":0})),
        ],
        &calls,
    );
    let begin = std::time::Instant::now();
    assert!(matches!(
        super::worker::round(&mut client, &t)?,
        super::worker::Outcome::Success
    ));
    assert!(begin.elapsed() >= std::time::Duration::from_secs(5));
    let sent = calls.borrow();
    assert_eq!(sent.len(), 10);
    assert_eq!(sent[6].2["roomBookings"][0]["roomId"], 17);
    for (path, headers, body) in &sent[7..9] {
        assert_eq!(
            path,
            "/meetingroom/schedule/v1/bookings/-/roomBookings/-/spans:search"
        );
        assert!(headers.contains("Authorization: first"));
        assert_eq!(
            *body,
            json!({"bookerId":"","bookerOrConvenerId":"sample","completeRoomBooking":true,
            "queryAll":false,"searchKey":"","state":"to_attend","timeOrder":"asc","startTimeFrom":t.start/1000,"startTimeTo":t.start/1000+90*60-1})
        );
    }
    assert_eq!(sent[9].2["roomBookings"][0]["roomId"], 18);
    let saved = store::read(&store::connect()?)?;
    assert_eq!(saved.phase, Phase::Success);
    assert_eq!(saved.rounds, 1);
    assert!(saved.pending.is_none());
    assert!(saved.logs.iter().any(|line| line.contains("业务码 9876")));
    Ok(())
}

#[test]
fn mb07_delay_then_hit_never_resubmits() -> Result<(), String> {
    let t = running_task()?;
    let calls = Calls::default();
    let mut client = session(
        vec![
            two_rooms(),
            response(500, Value::Null),
            empty_page(),
            response(200, json!({"spans":[{"id":"example"}],"totalSize":1})),
        ],
        &calls,
    );
    assert!(matches!(
        super::worker::round(&mut client, &t)?,
        super::worker::Outcome::Success
    ));
    assert_eq!(calls.borrow().len(), 9);
    let saved = store::read(&store::connect()?)?;
    assert_eq!(saved.room_id, "17");
    assert_eq!(saved.phase, Phase::Success);
    Ok(())
}

#[test]
fn mb07_incomplete_page_keeps_pending_and_recovers_before_search() -> Result<(), String> {
    let t = running_task()?;
    let calls = Calls::default();
    let mut client = session(
        vec![
            two_rooms(),
            response(202, json!({})),
            response(200, json!({"totalSize":1,"spans":[]})),
            response(429, Value::Null),
            response(401, Value::Null),
            response(200, json!({"token":"second"})),
            response(
                200,
                json!({"totalSize":16,"spans":vec![json!({"roomId":18});15]}),
            ),
            response(
                200,
                json!({"totalSize":16,"spans":[{"roomId":"17","startTime":t.start/1000}]}),
            ),
        ],
        &calls,
    );
    assert!(matches!(
        super::worker::round(&mut client, &t)?,
        super::worker::Outcome::Failed(Error::Protocol)
    ));
    let pending = store::read(&store::connect()?)?;
    assert!(pending.pending.is_some());
    assert!(
        matches!(super::worker::round(&mut client,&pending)?,super::worker::Outcome::Later(until) if until>super::now())
    );
    assert_eq!(store::read(&store::connect()?)?.pending, pending.pending);
    assert!(matches!(
        super::worker::round(&mut client, &pending)?,
        super::worker::Outcome::Success
    ));
    assert_eq!(
        calls
            .borrow()
            .iter()
            .filter(|(p, _, _)| p.ends_with("/bookings"))
            .count(),
        1
    );
    assert_eq!(
        calls
            .borrow()
            .iter()
            .filter(|(p, _, _)| p.ends_with("rooms:search"))
            .count(),
        1
    );
    Ok(())
}

#[test]
fn mb07_legacy_and_cancelled_tasks() -> Result<(), String> {
    let mut t = running_task()?;
    t.phase = Phase::Review;
    t.room = "U8 (17)".into();
    t.pending = Some("previous".into());
    store::interrupted(&mut t);
    assert_eq!(t.phase, Phase::Waiting);
    assert_eq!(t.room_id, "17");
    assert_eq!(t.pending.as_deref(), Some("previous"));
    let mut expired = t.clone();
    expired.start = super::now();
    store::interrupted(&mut expired);
    assert_eq!(expired.phase, Phase::Expired);
    store::request_stop(&mut t);
    store::interrupted(&mut t);
    assert_eq!(t.phase, Phase::Stopped);
    assert!(t.pending.is_none());
    Ok(())
}

#[test]
fn mb06_spans_cannot_be_opened_as_login_redirect() {
    let calls = Calls::default();
    let mut client = Client::new(
        Box::new(Mock {
            replies: VecDeque::from([
                response(200, json!({"statusCode":0})),
                redirect(
                    302,
                    "https://inner.welink.huawei.com/meetingroom/schedule/v1/bookings/-/roomBookings/-/spans:search",
                ),
            ]),
            calls: Rc::clone(&calls),
        }),
        "sample".into(),
        "dummy".into(),
    );
    assert_eq!(client.login(&|| false), Err(Error::Redirect));
    assert!(client.login_blocked(Error::Redirect));
    assert_eq!(calls.borrow().len(), 2);
}

#[test]
fn mb07_stop_deadline_and_account_change_prevent_lookup() -> Result<(), String> {
    for action in ["stop", "deadline", "credentials"] {
        let mut t = running_task()?;
        t.pending = Some("previous".into());
        store::modify(|_, current| {
            *current = t.clone();
            Ok(())
        })?;
        match action {
            "stop" => store::stop(&t.id)?,
            "deadline" => store::modify(|_, current| {
                current.start = super::now();
                Ok(())
            })?,
            _ => store::configure(None)?,
        }
        let calls = Calls::default();
        let mut client = session(vec![], &calls);
        assert!(matches!(
            super::worker::round(&mut client, &t)?,
            super::worker::Outcome::Stop
        ));
        assert!(calls.borrow().is_empty());
        let saved = store::read(&store::connect()?)?;
        assert_eq!(saved.pending, t.pending);
        if action == "credentials" {
            assert_eq!(saved.phase, Phase::Running);
            assert_eq!(saved.account, "sample");
        }
    }
    Ok(())
}

#[test]
fn mb07_span_status_excludes_only_known_invalid_meetings() {
    for (span, found) in [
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
        (json!({"approveState":"unknown"}), true),
        (json!({}), true),
    ] {
        let calls = Calls::default();
        let page = response(200, json!({"spans":[span],"totalSize":1}));
        let mut client = session(vec![page], &calls);
        assert_eq!(
            client.booked(&Task::default(), &|| false),
            Ok(found),
            "{span}"
        );
    }
}

#[test]
fn mb07_pending_approval_rechecks_without_resubmitting() -> Result<(), String> {
    let t = running_task()?;
    let calls = Calls::default();
    let pending = json!({"approveState":"pending"});
    let mut client = session(
        vec![
            two_rooms(),
            response(500, Value::Null),
            response(200, json!({"spans":[pending],"totalSize":1})),
            response(
                200,
                json!({"spans":[pending,{"approveState":"approved"}],"totalSize":2}),
            ),
        ],
        &calls,
    );
    super::worker::round(&mut client, &t)?;
    let saved = store::read(&store::connect()?)?;
    assert!(saved.pending.is_some());
    assert_eq!(saved.phase, Phase::Running);
    assert!(matches!(
        super::worker::round(&mut client, &saved)?,
        super::worker::Outcome::Success
    ));
    assert_eq!(
        calls
            .borrow()
            .iter()
            .filter(|(p, _, _)| p.ends_with("/bookings"))
            .count(),
        1
    );
    Ok(())
}

#[test]
fn mb07_invalid_query_is_neither_success_nor_miss() {
    for body in [
        json!({}),
        json!({"spans":[],"totalSize":0,"code":11008}),
        json!({"spans":[null],"totalSize":1}),
        json!({"spans":[],"totalSize":0,"error":"失效"}),
    ] {
        let calls = Calls::default();
        let mut client = session(vec![response(200, body)], &calls);
        assert_eq!(
            client.booked(&Task::default(), &|| false),
            Err(Error::Protocol)
        );
    }
}
