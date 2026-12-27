//! 离线 UT 共享替身：固定时钟、内存行情的传输层与临时数据库。
//! 不发起网络、不启动子进程、不读写真实用户配置。
mod api;
mod core;
#[path = "store.rs"]
mod store_tests;
mod worker;

use super::{
    api::{Client, Error, Response, Transport},
    store, Form, Task,
};
use serde_json::{json, Value};
use std::{cell::RefCell, collections::VecDeque, rc::Rc};

thread_local! {
    pub(super) static CLOCK: std::cell::Cell<Option<i64>> =
        const { std::cell::Cell::new(None) };
    pub(super) static REQUEST_TIMES: RefCell<Vec<i64>> =
        const { RefCell::new(Vec::new()) };
}

/// 北京时间 2030-01-01 15:00:00 对应的毫秒时间戳（固定时钟基准）。
pub(super) const B: i64 = 1_893_481_200_000;

pub(super) fn set_clock(at: i64) {
    CLOCK.set(Some(at));
}

pub(super) fn clear_clock() {
    CLOCK.set(None);
}

/// 隔离临时数据库、固定时钟并清空请求时间记录。状态类用例开始时调用。
pub(super) fn fresh() {
    match store::reset_for_test() {
        Ok(()) => {}
        Err(e) => panic!("reset test database: {e}"),
    }
    set_clock(B);
    REQUEST_TIMES.with_borrow_mut(Vec::clear);
}

pub(super) fn response(status: u16, body: Value) -> Response {
    Response {
        status,
        headers: String::new(),
        body,
    }
}

pub(super) fn redirect(status: u16, target: &str) -> Response {
    Response {
        status,
        headers: format!("location: {target}\r\nSet-Cookie: session=cookie-secret; Secure"),
        body: Value::Null,
    }
}

pub(super) fn sample() -> Form {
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

pub(super) type Calls = Rc<RefCell<Vec<(String, String, Value)>>>;

pub(super) struct Mock {
    pub(super) replies: VecDeque<Response>,
    pub(super) calls: Calls,
}

impl Transport for Mock {
    fn request(
        &mut self,
        url: &url::Url,
        headers: &str,
        body: Option<&[u8]>,
        cancel: &dyn Fn() -> bool,
    ) -> super::api::Reply<Response> {
        if cancel() {
            return Err(Error::Cancelled);
        }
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

pub(super) fn session(extra: Vec<Response>, calls: &Calls) -> Client {
    session_with(extra, calls, |mock| Box::new(mock))
}

fn session_with(
    extra: Vec<Response>,
    calls: &Calls,
    transport: impl FnOnce(Mock) -> Box<dyn Transport>,
) -> Client {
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
        transport(Mock {
            replies,
            calls: Rc::clone(calls),
        }),
        "sample".into(),
        "dummy".into(),
    )
}

pub(super) fn two_rooms() -> Response {
    response(
        200,
        json!({"rooms":[{"id":17,"displayName":"U8-A","capacity":10},{"id":18,"displayName":"U8-B","capacity":11}]}),
    )
}

pub(super) fn empty_page() -> Response {
    response(200, json!({"totalSize":0,"spans":[]}))
}

pub(super) fn prepared(immediate: bool) -> super::Result<Task> {
    fresh();
    set_clock(B - 5000);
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

pub(super) fn running_task() -> super::Result<Task> {
    fresh();
    let t = Task {
        id: "test".into(),
        phase: super::Phase::Running,
        account: "sample".into(),
        form: sample(),
        start: B + 3_600_000,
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
