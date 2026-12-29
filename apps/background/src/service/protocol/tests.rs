//! 控制协议离线回归：消息边界、请求期限、更新身份限制与响应交付。

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "test_events.rs"]
mod test_events;

use super::{
    bind_pipe, claim_instance_for, diagnostic_command, dispatch_to_service, handle_request,
    initialize_listener, open_server_thread, process_image, read_request_line, same_install_gui,
    serve_clients, serve_connection, valid_diagnostic_id, watch_request, with_request_deadline,
    Command, DispatchFailure, InstanceCalls, PipeCalls, PipeControl, ProcessCalls, RequestDeadline,
    ThreadCalls, ERROR_ALREADY_EXISTS, ERROR_NO_DATA, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL,
    INVALID_HANDLE_VALUE, OVERLAPPED, PIPE_ACCESS_DUPLEX, PIPE_REJECT_REMOTE_CLIENTS,
    PROCESS_QUERY_LIMITED_INFORMATION, PSECURITY_DESCRIPTOR, SDDL_REVISION_1, SECURITY_ATTRIBUTES,
    THREAD_TERMINATE,
};
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};
use test_events::capture;
use tracing::Level;

struct FailingReader;

impl Read for FailingReader {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
    }
}

#[test]
fn request_line_reads_until_newline() {
    let mut reader = Cursor::new(b"{\"command\":\"ping\"}\nrest".to_vec());
    let read = read_request_line(&mut reader, Instant::now(), || false, None);
    assert!(read.terminated);
    assert_eq!(read.bytes, b"{\"command\":\"ping\"}");
}

#[test]
fn request_line_without_newline_at_eof_is_unterminated() {
    let mut reader = Cursor::new(b"{\"command\":\"ping\"".to_vec());
    let read = read_request_line(&mut reader, Instant::now(), || false, None);
    assert!(!read.terminated);
    assert_eq!(read.bytes, b"{\"command\":\"ping\"");
}

#[test]
fn newline_has_to_fit_within_the_frame_limit() {
    for (payload_size, terminated) in [(4095, true), (4096, false), (5000, false)] {
        let mut input = vec![b'x'; payload_size];
        input.push(b'\n');
        let mut reader = Cursor::new(input);
        let read = read_request_line(&mut reader, Instant::now(), || false, None);
        assert_eq!(read.terminated, terminated);
        assert_eq!(read.bytes.len(), payload_size.min(4096));
        assert_eq!(reader.position(), 4096);
    }
}

#[test]
fn request_line_read_failure_is_unterminated() {
    let mut reader = FailingReader;
    let (read, events) =
        capture(|| read_request_line(&mut reader, Instant::now(), || false, Some(42)));
    assert!(!read.terminated);
    assert!(read.bytes.is_empty());
    assert!(events.iter().any(|event| event.level() == Level::WARN
        && event.field("event") == Some("ocr_control_read_failed")
        && event.field("peer_pid") == Some("42")));
}

#[test]
fn request_line_with_expired_deadline_reads_nothing() {
    let mut reader = Cursor::new(b"ping\n".to_vec());
    let read = read_request_line(&mut reader, Instant::now(), || true, None);
    assert!(!read.terminated);
    assert!(read.bytes.is_empty());
}

#[test]
fn diagnostic_id_validation_accepts_only_short_identifier_charset() {
    assert!(valid_diagnostic_id("test-control-123"));
    assert!(valid_diagnostic_id("a_b.C-9"));
    assert!(valid_diagnostic_id(&"x".repeat(96)));
    assert!(!valid_diagnostic_id(""));
    assert!(!valid_diagnostic_id(&"x".repeat(97)));
    assert!(!valid_diagnostic_id("has space"));
    assert!(!valid_diagnostic_id("slash/path"));
    assert!(!valid_diagnostic_id("非ascii"));
}

#[test]
fn diagnostic_command_maps_every_known_command() {
    for command in [
        "ping",
        "get-state",
        "open-settings",
        "save-settings",
        "save-copy-settings",
        "save-autostart",
        "attach-main-exe",
        "retry-load",
        "capture",
        "copy-capture",
        "cancel",
        "shutdown",
        "check-updates",
    ] {
        assert_eq!(diagnostic_command(Some(command)), command);
    }
    assert_eq!(diagnostic_command(Some("unknown")), "unknown");
    assert_eq!(diagnostic_command(None), "unknown");
}

#[test]
fn wide_encodes_utf16_with_nul_terminator() {
    assert_eq!(super::wide("ab"), vec![97, 98, 0]);
    assert_eq!(super::wide(""), vec![0]);
    assert_eq!(super::wide("中"), vec![0x4e2d_u16, 0]);
}

#[test]
fn only_the_gui_of_the_same_installation_is_authorized() {
    fn canonicalize(path: &Path) -> io::Result<PathBuf> {
        if path == Path::new("unavailable") {
            return Err(io::ErrorKind::NotFound.into());
        }
        if path == Path::new("alias/JchTools.exe") {
            return Ok(PathBuf::from("install/JchTools.exe"));
        }
        Ok(path.to_path_buf())
    }
    for (image, expected) in [
        (Some("install/JchTools.exe"), true),
        (Some("alias/JchTools.exe"), true),
        (Some("other-install/JchTools.exe"), false),
        (Some("install/JchTools.Background.exe"), false),
        (Some("unavailable"), false),
        (None, false),
    ] {
        assert_eq!(
            same_install_gui(
                42,
                Ok(PathBuf::from("install/JchTools.Background.exe")),
                |_| image.map(PathBuf::from),
                canonicalize,
            ),
            expected,
            "映像路径：{image:?}"
        );
    }
    assert!(!same_install_gui(
        42,
        Err(io::ErrorKind::PermissionDenied.into()),
        |_| panic!("未确定本安装路径不得查询客户端"),
        canonicalize,
    ));
    assert!(!same_install_gui(
        42,
        Ok(PathBuf::from("install/JchTools.Background.exe")),
        |_| panic!("未定位本安装主程序不得查询客户端"),
        |_| Err(io::ErrorKind::NotFound.into()),
    ));
}

struct MemoryPipe<'a> {
    input: Cursor<&'a [u8]>,
    output: Vec<u8>,
    disconnected: bool,
}

impl<'a> MemoryPipe<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self {
            input: Cursor::new(input),
            output: Vec::new(),
            disconnected: false,
        }
    }

    fn response(&self) -> Value {
        let (last, body) = self.output.split_last().expect("缺少控制响应");
        assert_eq!(*last, b'\n');
        assert!(!body.contains(&b'\n'));
        serde_json::from_slice(body).expect("控制响应必须是单行 JSON")
    }
}

impl Read for MemoryPipe<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.input.read(bytes)
    }
}

impl Write for MemoryPipe<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.disconnected {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        self.output.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn no_gui(_pid: u32) -> bool {
    panic!("此请求不得查询客户端进程")
}

fn no_dispatch(_request: Value, _span: tracing::Span) -> Result<Value, DispatchFailure> {
    panic!("无效或过期请求不得发送给服务")
}

#[test]
fn framing_and_json_errors_do_not_reach_the_service() {
    for (input, error) in [
        (&b"{\"command\":\"shutdown\"}"[..], "控制消息过长或未完成"),
        (&b"{\"command\":\n"[..], "无效的控制消息"),
        (&b"\xff\n"[..], "无效的控制消息"),
    ] {
        let mut pipe = MemoryPipe::new(input);
        handle_request(
            &mut pipe,
            None,
            Instant::now(),
            || false,
            no_gui,
            no_dispatch,
            || Ok(()),
        );
        let response = pipe.response();
        assert_eq!(response["ok"], false);
        assert_eq!(response["error"], error);
        assert!(response["diagnostic_id"].is_string());
    }
}

#[test]
fn only_one_command_is_dispatched_and_response_id_is_preserved() {
    let mut pipe = MemoryPipe::new(
        b"{\"command\":\"get-state\",\"diagnostic_id\":\"state.1\"}\n{\"command\":\"shutdown\"}\n",
    );
    handle_request(
        &mut pipe,
        None,
        Instant::now(),
        || false,
        no_gui,
        |value, span| {
            dispatch_to_service(value, span, |command| {
                let Command::Pipe(request, reply, _) = command else {
                    panic!("控制协议只分派管道命令");
                };
                assert_eq!(request["command"], "get-state");
                reply
                    .send(json!({"ok": true, "model": "loading", "diagnostic_id": "wrong"}))
                    .expect("首条请求仍应等待回复");
                true
            })
        },
        || Ok(()),
    );
    assert_eq!(
        &pipe.input.get_ref()[usize::try_from(pipe.input.position()).unwrap()..],
        b"{\"command\":\"shutdown\"}\n"
    );
    assert_eq!(
        pipe.response(),
        json!({"ok":true, "model":"loading", "diagnostic_id":"state.1"})
    );
}

#[test]
fn unsafe_client_ids_do_not_become_response_correlations() {
    for diagnostic_id in [json!("private/path"), json!(37), Value::Null] {
        let mut input =
            serde_json::to_vec(&json!({"command":"ping", "diagnostic_id":diagnostic_id})).unwrap();
        input.push(b'\n');
        let mut pipe = MemoryPipe::new(&input);
        handle_request(
            &mut pipe,
            None,
            Instant::now(),
            || false,
            no_gui,
            |_, _| Ok(json!({"ok": true})),
            || Ok(()),
        );
        let response = pipe.response();
        assert_eq!(response["ok"], true);
        assert_ne!(response["diagnostic_id"], diagnostic_id);
        assert!(response["diagnostic_id"]
            .as_str()
            .is_some_and(valid_diagnostic_id));
    }
}

#[test]
fn attachment_and_update_commands_require_a_verified_gui_peer() {
    for command in [
        "attach-main-exe",
        "check-updates",
    ] {
        let input = format!("{{\"command\":\"{command}\"}}\n");
        for pid in [None, Some(18)] {
            let mut pipe = MemoryPipe::new(input.as_bytes());
            handle_request(
                &mut pipe,
                pid,
                Instant::now(),
                || false,
                |pid| pid == 42,
                no_dispatch,
                || Ok(()),
            );
            let response = pipe.response();
            assert_eq!(response["ok"], false);
            assert_eq!(response["error"], "只接受本安装和登录会话的工具箱控制请求");
        }
        let mut pipe = MemoryPipe::new(input.as_bytes());
        handle_request(
            &mut pipe,
            Some(42),
            Instant::now(),
            || false,
            |pid| pid == 42,
            |request, _| {
                assert_eq!(request["command"], command);
                Ok(json!({"ok": true}))
            },
            || Ok(()),
        );
        assert_eq!(pipe.response()["ok"], true);
    }
}

#[test]
fn response_distinguishes_a_closed_service_from_an_unanswered_request() {
    for (accepted, error) in [(false, "截图服务已关闭"), (true, "截图服务响应超时")]
    {
        let mut pipe = MemoryPipe::new(b"{\"command\":\"ping\"}\n");
        // 服务关闭时队列拒绝；已接受但处理方退出时，回复通道无终态。
        handle_request(
            &mut pipe,
            None,
            Instant::now(),
            || false,
            no_gui,
            |request, span| dispatch_to_service(request, span, |_| accepted),
            || Ok(()),
        );
        let response = pipe.response();
        assert_eq!(response["ok"], false);
        assert_eq!(response["error"], error);
    }
}

#[test]
fn expired_requests_do_not_write_or_flush_responses() {
    let mut pipe = MemoryPipe::new(b"{\"command\":\"ping\"}\n");
    let (_, events) = capture(|| {
        handle_request(
            &mut pipe,
            None,
            Instant::now(),
            || true,
            no_gui,
            no_dispatch,
            || panic!("过期请求不得刷新响应"),
        );
    });
    assert!(pipe.output.is_empty());
    assert_eq!(pipe.input.position(), 0);
    assert!(
        events
            .iter()
            .any(|event| event.level() == Level::WARN
                && event.field("stage") == Some("read_deadline"))
    );

    let mut pipe = MemoryPipe::new(b"{\"command\":\"ping\"}\n");
    let expired = Cell::new(false);
    let (_, events) = capture(|| {
        handle_request(
            &mut pipe,
            None,
            Instant::now(),
            || expired.get(),
            no_gui,
            |_, _| {
                expired.set(true);
                Ok(json!({"ok": true}))
            },
            || panic!("迟到的响应不得刷新"),
        );
    });
    assert!(pipe.output.is_empty());
    assert!(events.iter().any(
        |event| event.level() == Level::WARN && event.field("stage") == Some("write_deadline")
    ));
}

#[test]
fn failed_write_is_not_flushed_or_reported_as_delivered() {
    let mut pipe = MemoryPipe::new(b"{\"command\":\"ping\"}\n");
    pipe.disconnected = true;
    let (_, events) = capture(|| {
        handle_request(
            &mut pipe,
            None,
            Instant::now(),
            || false,
            no_gui,
            |_, _| Ok(json!({"ok": true})),
            || panic!("写入失败不能刷新"),
        );
    });
    assert!(pipe.output.is_empty());
    assert!(events.iter().any(
        |event| event.field("event") == Some("ocr_control_request_failed")
            && event.field("stage") == Some("write")
            && event.field("delivered") == Some("false")
    ));
}

#[test]
fn diagnostics_distinguish_heartbeat_rejection_and_undelivered_response() {
    for (command, flush, accepted, level, event, stage, delivered) in [
        (
            "get-state",
            Ok(()),
            true,
            Level::DEBUG,
            "ocr_control_request_completed",
            None,
            None,
        ),
        (
            "ping",
            Ok(()),
            true,
            Level::INFO,
            "ocr_control_request_completed",
            None,
            None,
        ),
        (
            "ping",
            Ok(()),
            false,
            Level::WARN,
            "ocr_control_request_failed",
            Some("command"),
            Some("true"),
        ),
        (
            "ping",
            Err(109),
            true,
            Level::WARN,
            "ocr_control_request_failed",
            Some("flush"),
            Some("false"),
        ),
    ] {
        let input = format!("{{\"command\":\"{command}\",\"diagnostic_id\":\"record-12\",\"text\":\"private-input\"}}\n");
        let mut pipe = MemoryPipe::new(input.as_bytes());
        let (_, events) = capture(|| {
            handle_request(
                &mut pipe,
                None,
                Instant::now(),
                || false,
                no_gui,
                |_, _| Ok(json!({"ok": accepted, "text": "private-output"})),
                || flush,
            );
        });
        assert_eq!(pipe.response()["ok"], accepted);
        let terminal = events
            .iter()
            .find(|record| record.field("event") == Some(event))
            .expect("单次连接必须记录请求终态");
        assert_eq!(terminal.level(), level);
        assert_eq!(terminal.field("request_id"), Some("record-12"));
        assert_eq!(terminal.field("stage"), stage);
        assert_eq!(terminal.field("delivered"), delivered);
        assert!(!events.iter().any(|record| record.contains("private-")));
    }
}

#[test]
fn watchdog_cancels_pending_io_and_stops_before_the_next_client() {
    let (cancellations, notice) = mpsc::channel();
    let ((), events) = capture(|| {
        let deadline = RequestDeadline::start(Duration::ZERO, move || {
            let _ = cancellations.send(());
        })
        .expect("可启动同步 I/O watchdog");
        notice
            .recv_timeout(Duration::from_secs(2))
            .expect("过期连接必须取消未完成的 I/O");
        drop(deadline);
        while notice.try_recv().is_ok() {}
        assert_eq!(notice.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    });
    assert!(events.iter().any(|event| event.level() == Level::WARN
        && event.field("event") == Some("ocr_control_deadline_expired")));
}

#[test]
fn watchdog_retries_cancellation_only_until_connection_finishes() {
    for end in [Ok(()), Err(RecvTimeoutError::Disconnected)] {
        let cancellations = Cell::new(0);
        let mut signals = [
            Err(RecvTimeoutError::Timeout),
            Err(RecvTimeoutError::Timeout),
            end,
        ]
        .into_iter();
        watch_request(
            Duration::from_secs(15),
            |_| signals.next().expect("已结束的请求不应继续等待"),
            || cancellations.set(cancellations.get() + 1),
        );
        assert_eq!(cancellations.get(), 2);
    }
    watch_request(
        Duration::from_secs(15),
        |_| Ok(()),
        || panic!("如期完成的连接不得被取消"),
    );
}

struct DropSignal<'a>(&'a Cell<u32>);

impl Drop for DropSignal<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
    }
}

#[test]
fn connection_requires_deadline_protection_until_disconnect() {
    let disconnected = Cell::new(false);
    with_request_deadline::<()>(
        Instant::now(),
        Some(42),
        || Err("无法启动请求计时器".into()),
        || panic!("没有期限保护时不得接收请求"),
        || disconnected.set(true),
    );
    assert!(disconnected.get());

    let drops = Cell::new(0);
    with_request_deadline(
        Instant::now(),
        Some(42),
        || Ok(DropSignal(&drops)),
        || assert_eq!(drops.get(), 0, "读写期间需要期限保护"),
        || assert_eq!(drops.get(), 0, "保护不能在断开前撤销"),
    );
    assert_eq!(drops.get(), 1);
}

struct MemoryControl {
    pid: Option<u32>,
    disconnected: Cell<bool>,
    flushed: Cell<bool>,
}

impl PipeControl for MemoryControl {
    fn peer_pid(&self) -> Option<u32> {
        self.pid
    }

    fn flush_response(&self) -> Result<(), u32> {
        self.flushed.set(true);
        Ok(())
    }

    fn disconnect(&self) {
        self.disconnected.set(true);
    }
}

#[test]
fn connection_releases_the_instance_after_accepting_or_rejecting_the_request() {
    for (watchdog_ready, peer_pid, ok) in [
        (true, Some(42), true),
        (true, None, false),
        (false, Some(42), false),
    ] {
        let control = MemoryControl {
            pid: peer_pid,
            disconnected: Cell::new(false),
            flushed: Cell::new(false),
        };
        let guard_drops = Cell::new(0);
        let mut pipe = MemoryPipe::new(b"{\"command\":\"check-updates\"}\n");
        let (_, events) = capture(|| {
            serve_connection(
                &mut pipe,
                &control,
                Duration::MAX,
                |_| {
                    if watchdog_ready {
                        Ok(DropSignal(&guard_drops))
                    } else {
                        Err("watchdog failed".into())
                    }
                },
                |pid| pid == 42,
                |_, _| {
                    assert!(ok, "不可验证的客户端不得调用更新检查");
                    assert_eq!(guard_drops.get(), 0);
                    Ok(json!({"ok": true}))
                },
            );
        });
        assert!(control.disconnected.get());
        assert_eq!(control.flushed.get(), watchdog_ready);
        assert_eq!(guard_drops.get(), u32::from(watchdog_ready));
        if watchdog_ready {
            assert_eq!(pipe.response()["ok"], ok);
        } else {
            assert!(pipe.output.is_empty());
            assert_eq!(pipe.input.position(), 0);
            assert!(events.iter().any(|event| event.level() == Level::ERROR
                && event.field("stage") == Some("deadline_start")));
        }
    }
}

#[test]
fn failed_image_or_session_checks_never_authorize_the_client() {
    for (pid, same_session, image_success, approved, queried, acquired) in [
        (42, true, true, true, 1, 1),
        (42, true, false, false, 1, 1),
        (42, false, true, false, 0, 1),
        (0, true, true, false, 0, 0),
    ] {
        let (allowed, state) = with_session(
            Session {
                image_success,
                same_session,
                ..Session::default()
            },
            || {
                same_install_gui(
                    pid,
                    Ok(PathBuf::from(r"C:\同一安装\JchTools.Background.exe")),
                    |pid| process_image(pid, &TEST_PROCESS),
                    |path| Ok(path.to_path_buf()),
                )
            },
        );
        assert_eq!(allowed, approved);
        assert_eq!(state.process_queries, queried);
        assert_eq!(state.process_closes, acquired);
        assert!(!state.process_live);
    }
}

#[test]
fn an_existing_session_lock_never_becomes_a_second_instance_guard() {
    let endpoint = r"\\.\pipe\jchtools-snap-ocr-abc123";
    let ((), state) = with_session(Session::default(), || {
        let first = claim_instance_for(Ok(endpoint.into()), &TEST_INSTANCE)
            .unwrap()
            .unwrap();
        let duplicate = claim_instance_for(Ok(endpoint.into()), &TEST_INSTANCE).unwrap();
        assert!(duplicate.is_none());
        SESSION.with_borrow(|session| {
            assert_eq!(session.mutex_handles, 1);
            assert_eq!(session.mutex_closes, 1);
        });
        drop(first);
    });
    assert_eq!(state.mutex_handles, 0);
    assert_eq!(state.mutex_closes, 2);
}

#[test]
fn failed_instance_identity_never_falls_back_to_a_shared_mutex() {
    for (endpoint, error) in [
        (Err("用户会话无法确定".into()), "用户会话无法确定"),
        (Ok("invalid".into()), "后台实例身份无效"),
    ] {
        let (claim, state) = with_session(Session::default(), || {
            claim_instance_for(endpoint, &TEST_INSTANCE)
        });
        assert_eq!(claim.err().as_deref(), Some(error));
        assert_eq!(state.mutex_creates, 0, "身份无效不得尝试建立锁");
    }

    let ((result, events), state) = with_session(
        Session {
            mutex_error: Some(5),
            ..Session::default()
        },
        || capture(|| claim_instance_for(Ok("pipe-test".into()), &TEST_INSTANCE)),
    );
    assert_eq!(state.mutex_creates, 1);
    assert_eq!(state.mutex_closes, 0, "创建失败不得关闭无效句柄");
    assert!(events
        .iter()
        .any(|event| event.field("stage") == Some("create_mutex")
            && event.field("error_code") == Some("5")));
    assert_eq!(result.err().as_deref(), Some("截图服务单实例锁创建失败"));
}

#[test]
fn listener_never_reports_ready_when_identity_or_deadline_setup_fails() {
    let (ready, status) = mpsc::sync_channel(1);
    let result = initialize_listener::<(), ()>(
        Err("身份无法确定".into()),
        &ready,
        || panic!("无法确定身份时不得启动监听"),
        |_, _| panic!("不得创建默认端点"),
    );
    assert!(result.is_none());
    assert_eq!(status.try_recv().unwrap(), Err("身份无法确定".into()));

    let (result, state) = with_session(
        Session {
            thread_error: Some(5),
            ..Session::default()
        },
        || {
            initialize_listener::<(), _>(
                Ok("named-endpoint".into()),
                &ready,
                || open_server_thread(&TEST_THREAD),
                |_, _| panic!("无法限制客户端占用时间时不得启动管道"),
            )
        },
    );
    assert!(result.is_none());
    assert_eq!(state.last_error, 5);
    assert_eq!(state.thread_closes, 0);
    assert_eq!(
        status.try_recv().unwrap(),
        Err("截图控制管道无法设置请求期限".into())
    );
}

enum Incoming {
    Abandoned,
    Failure(u32),
    Client {
        early: bool,
        pid: Option<u32>,
        request: &'static [u8],
    },
}

#[derive(Clone, Copy)]
enum BindFailure {
    Security(u32),
    Creation(u32),
}

#[derive(Default)]
struct Session {
    pending: VecDeque<Incoming>,
    active: Option<(Option<u32>, MemoryPipe<'static>)>,
    responses: Vec<Vec<u8>>,
    last_error: u32,
    bind_failure: Option<BindFailure>,
    flush_failure: Option<u32>,
    descriptor_live: bool,
    descriptor_releases: u32,
    mutex_error: Option<u32>,
    mutex_creates: u32,
    mutex_handles: u32,
    mutex_closes: u32,
    thread_error: Option<u32>,
    thread_live: bool,
    thread_closes: u32,
    image_success: bool,
    same_session: bool,
    process_live: bool,
    process_queries: u32,
    process_closes: u32,
}

thread_local! {
    static SESSION: RefCell<Session> = RefCell::new(Session::default());
}

fn with_session<T>(session: Session, run: impl FnOnce() -> T) -> (T, Session) {
    SESSION.with_borrow_mut(|state| *state = session);
    let result = run();
    (result, SESSION.with_borrow_mut(std::mem::take))
}

struct ListenerStream;

impl Read for ListenerStream {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        SESSION.with_borrow_mut(|state| state.active.as_mut().expect("连接已丢失").1.read(bytes))
    }
}

impl Write for ListenerStream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        SESSION.with_borrow_mut(|state| state.active.as_mut().expect("连接已丢失").1.write(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// 模拟句柄是不可解引用的标记，只有 ABI 参数里的缓冲区是真正的指针。
fn token(value: usize) -> HANDLE {
    std::ptr::without_provenance_mut(value)
}

unsafe fn wide_equal(pointer: *const u16, expected: &str) -> bool {
    !pointer.is_null()
        && expected
            .encode_utf16()
            .chain(std::iter::once(0))
            .enumerate()
            .all(|(index, unit)| {
                // SAFETY: 调用方借入 NUL 结尾字符串；遇到不匹配（含提前 NUL）立即停止。
                unsafe { pointer.add(index).read() == unit }
            })
}

unsafe extern "system" fn native_error() -> u32 {
    SESSION.with_borrow(|state| state.last_error)
}

unsafe extern "system" fn native_mutex(
    attrs: *const SECURITY_ATTRIBUTES,
    owned: i32,
    name: *const u16,
) -> HANDLE {
    // SAFETY: 调用方传入的实例锁名在调用期间以 NUL 结尾。
    let named = unsafe {
        wide_equal(name, "Local\\JchToolsSnapOcr-abc123")
            || wide_equal(name, "Local\\JchToolsSnapOcr-test")
    };
    SESSION.with_borrow_mut(|state| {
        state.mutex_creates += 1;
        if !named || !attrs.is_null() || owned != 0 {
            state.last_error = 87;
            return std::ptr::null_mut();
        }
        if let Some(error) = state.mutex_error {
            state.last_error = error;
            return std::ptr::null_mut();
        }
        state.last_error = if state.mutex_handles == 0 {
            0
        } else {
            ERROR_ALREADY_EXISTS
        };
        state.mutex_handles += 1;
        token(3)
    })
}

unsafe extern "system" fn native_close(handle: HANDLE) -> i32 {
    SESSION.with_borrow_mut(|state| {
        if handle == token(3) && state.mutex_handles != 0 {
            state.mutex_handles -= 1;
            state.mutex_closes += 1;
            1
        } else if handle == token(4) && state.thread_live {
            state.thread_live = false;
            state.thread_closes += 1;
            1
        } else if handle == token(5) && state.process_live {
            state.process_live = false;
            state.process_closes += 1;
            1
        } else {
            0
        }
    })
}

const TEST_INSTANCE: InstanceCalls = InstanceCalls {
    create: native_mutex,
    close: native_close,
    last_error: native_error,
};

unsafe extern "system" fn native_current_thread() -> u32 {
    15
}

unsafe extern "system" fn native_open_thread(access: u32, inherit: i32, tid: u32) -> HANDLE {
    SESSION.with_borrow_mut(|state| {
        if access != THREAD_TERMINATE || inherit != 0 || tid != 15 {
            state.last_error = 87;
            return std::ptr::null_mut();
        }
        if let Some(error) = state.thread_error {
            state.last_error = error;
            return std::ptr::null_mut();
        }
        state.thread_live = true;
        token(4)
    })
}

const TEST_THREAD: ThreadCalls = ThreadCalls {
    current: native_current_thread,
    open: native_open_thread,
    close: native_close,
    last_error: native_error,
};

unsafe extern "system" fn native_open_process(access: u32, inherit: i32, pid: u32) -> HANDLE {
    if access != PROCESS_QUERY_LIMITED_INFORMATION || inherit != 0 || pid != 42 {
        return std::ptr::null_mut();
    }
    SESSION.with_borrow_mut(|state| state.process_live = true);
    token(5)
}

unsafe extern "system" fn native_image(
    handle: HANDLE,
    flags: u32,
    output: *mut u16,
    length: *mut u32,
) -> i32 {
    SESSION.with_borrow_mut(|state| {
        state.process_queries += 1;
        if !state.process_live
            || handle != token(5)
            || flags != 0
            || output.is_null()
            || length.is_null()
        {
            return 0;
        }
        let path: Vec<_> = r"C:\同一安装\JchTools.exe".encode_utf16().collect();
        let Ok(units) = u32::try_from(path.len()) else {
            return 0;
        };
        // SAFETY: length 指向调用方提供的容量，output 至少包含该长度的可写单元。
        unsafe {
            if length.read() <= units {
                return 0;
            }
            output.copy_from_nonoverlapping(path.as_ptr(), path.len());
            output.add(path.len()).write(b'X'.into());
            length.write(units);
        }
        i32::from(state.image_success)
    })
}

const TEST_PROCESS: ProcessCalls = ProcessCalls {
    open: native_open_process,
    image: native_image,
    close: native_close,
    same_session: |process| {
        SESSION.with_borrow(|state| state.process_live && process.raw == token(5) && state.same_session)
    },
};

unsafe extern "system" fn native_convert(
    sddl: *const u16,
    revision: u32,
    out: *mut PSECURITY_DESCRIPTOR,
    size: *mut u32,
) -> i32 {
    // SAFETY: 调用方提供终止的 SDDL 字符串，比较在 NUL 或不匹配时停止。
    let restricted = unsafe { wide_equal(sddl, "D:P(A;;GA;;;SY)(A;;GA;;;OW)") };
    SESSION.with_borrow_mut(|state| {
        if !restricted || revision != SDDL_REVISION_1 || out.is_null() || !size.is_null() {
            state.last_error = 87;
            return 0;
        }
        if let Some(BindFailure::Security(error)) = state.bind_failure {
            state.last_error = error;
            return 0;
        }
        // SAFETY: 调用方提供了非空可写描述符出参。
        unsafe { out.write(token(1)) };
        state.descriptor_live = true;
        1
    })
}

unsafe extern "system" fn native_free(descriptor: HLOCAL) -> HLOCAL {
    SESSION.with_borrow_mut(|state| {
        if descriptor != token(1) || !state.descriptor_live {
            return descriptor;
        }
        state.descriptor_live = false;
        state.descriptor_releases += 1;
        state.last_error = 6;
        std::ptr::null_mut()
    })
}

unsafe extern "system" fn native_create(
    name: *const u16,
    access: u32,
    mode: u32,
    instances: u32,
    _: u32,
    _: u32,
    _: u32,
    attrs: *const SECURITY_ATTRIBUTES,
) -> HANDLE {
    // SAFETY: 调用方在整个绑定调用内持有权限结构；接受空指针但判为无权限。
    let attrs = unsafe { attrs.as_ref() };
    SESSION.with_borrow_mut(|state| {
        if name.is_null()
            || access != PIPE_ACCESS_DUPLEX
            || mode & PIPE_REJECT_REMOTE_CLIENTS == 0
            || instances != 1
            || !state.descriptor_live
            || !attrs.is_some_and(|attrs| {
                attrs.lpSecurityDescriptor == token(1) && attrs.bInheritHandle == 0
            })
        {
            state.last_error = 87;
            return INVALID_HANDLE_VALUE;
        }
        if let Some(BindFailure::Creation(error)) = state.bind_failure {
            state.last_error = error;
            INVALID_HANDLE_VALUE
        } else {
            token(2)
        }
    })
}

unsafe extern "system" fn native_connect(handle: HANDLE, overlapped: *mut OVERLAPPED) -> i32 {
    SESSION.with_borrow_mut(|state| {
        if handle != token(2) || !overlapped.is_null() || state.active.is_some() {
            state.last_error = 87;
            return 0;
        }
        match state.pending.pop_front() {
            Some(Incoming::Abandoned) => {
                state.active = Some((None, MemoryPipe::new(&[])));
                state.last_error = ERROR_NO_DATA;
                0
            }
            Some(Incoming::Failure(error)) => {
                state.last_error = error;
                0
            }
            Some(Incoming::Client {
                early,
                pid,
                request,
            }) => {
                state.active = Some((pid, MemoryPipe::new(request)));
                if early {
                    state.last_error = ERROR_PIPE_CONNECTED;
                    0
                } else {
                    1
                }
            }
            None => {
                state.last_error = 6;
                0
            }
        }
    })
}

unsafe extern "system" fn native_pid(handle: HANDLE, output: *mut u32) -> i32 {
    SESSION.with_borrow(|state| {
        if handle != token(2) || output.is_null() {
            return 0;
        }
        let Some((pid, _)) = state.active.as_ref() else {
            return 0;
        };
        // SAFETY: 本次调用提供非空可写 PID 出参；失败时保留一个不可用于授权的值。
        unsafe { output.write(pid.unwrap_or(42)) };
        i32::from(pid.is_some())
    })
}

unsafe extern "system" fn native_flush(handle: HANDLE) -> i32 {
    SESSION.with_borrow_mut(|state| {
        if handle != token(2)
            || !state
                .active
                .as_ref()
                .is_some_and(|(_, pipe)| pipe.output.ends_with(b"\n"))
        {
            state.last_error = 87;
            return 0;
        }
        if let Some(error) = state.flush_failure.take() {
            state.last_error = error;
            0
        } else {
            1
        }
    })
}

unsafe extern "system" fn native_disconnect(handle: HANDLE) -> i32 {
    SESSION.with_borrow_mut(|state| {
        if handle != token(2) {
            return 0;
        }
        let Some((_, active)) = state.active.take() else {
            return 0;
        };
        state.responses.push(active.output);
        1
    })
}

const TEST_PIPE: PipeCalls = PipeCalls {
    convert_security: native_convert,
    free_security: native_free,
    create: native_create,
    connect: native_connect,
    client_pid: native_pid,
    flush: native_flush,
    disconnect: native_disconnect,
    last_error: native_error,
};

#[test]
fn listener_recovers_the_instance_and_keeps_authorization_scoped_to_each_client() {
    let request = b"{\"command\":\"check-updates\"}\n";
    let session = Session {
        pending: [
            Incoming::Abandoned,
            Incoming::Client {
                early: true,
                pid: Some(42),
                request,
            },
            Incoming::Failure(5),
            Incoming::Client {
                early: false,
                pid: None,
                request,
            },
            Incoming::Client {
                early: false,
                pid: Some(42),
                request: b"{\"command\":\"get-state\"}\n",
            },
        ]
        .into(),
        flush_failure: Some(109),
        ..Session::default()
    };
    let attempts = session.pending.len();
    let (ready, status) = mpsc::sync_channel(1);
    let dropped = Cell::new(0);
    let dispatched = RefCell::new(Vec::new());
    let (((), events), session) = with_session(session, || {
        capture(|| {
            let ((mut pipe, control), thread) = initialize_listener(
                Ok("session-control".into()),
                &ready,
                || open_server_thread(&TEST_THREAD),
                |name, started| bind_pipe(name, started, &TEST_PIPE, |_| ListenerStream),
            )
            .expect("只允许创建带权限保护的本地管道");
            serve_clients(
                &mut pipe,
                &control,
                std::iter::repeat_n((), attempts),
                |_| {
                    assert!(SESSION.with_borrow(|state| state.thread_live));
                    Ok(DropSignal(&dropped))
                },
                |pid| pid == 42,
                |command| {
                    let Command::Pipe(value, reply, _) = command else {
                        panic!("错误的后台命令类别");
                    };
                    dispatched
                        .borrow_mut()
                        .push(value["command"].as_str().unwrap().to_owned());
                    reply.send(json!({"ok": true, "model": "ready"})).unwrap();
                    true
                },
            );
            drop(thread);
        })
    });
    assert_eq!(status.try_recv().unwrap(), Ok(()));
    assert_eq!(session.thread_closes, 1);
    assert_eq!(dispatched.into_inner(), ["check-updates", "get-state"]);
    assert_eq!(dropped.get(), 3);
    assert!(session.pending.is_empty());
    assert!(session.active.is_none());
    assert!(!session.descriptor_live);
    assert_eq!(session.descriptor_releases, 1);
    let [abandoned, early, rejected, last] = session.responses.as_slice() else {
        panic!("每个连接都应释放唯一管道实例");
    };
    assert!(abandoned.is_empty());
    assert_eq!(serde_json::from_slice::<Value>(early).unwrap()["ok"], true);
    assert_eq!(
        serde_json::from_slice::<Value>(rejected).unwrap()["error"],
        "只接受本安装和登录会话的工具箱控制请求"
    );
    assert_eq!(
        serde_json::from_slice::<Value>(last).unwrap()["model"],
        "ready"
    );
    assert!(events
        .iter()
        .any(|event| event.field("stage") == Some("connect")
            && event.field("error_code") == Some("5")));
    assert!(events.iter().any(
        |event| event.field("event") == Some("ocr_control_flush_failed")
            && event.field("error_code") == Some("109")
    ));
    assert!(events.iter().any(
        |event| event.field("event") == Some("ocr_control_request_failed")
            && event.field("stage") == Some("flush")
            && event.field("delivered") == Some("false")
    ));
}

#[test]
fn abandoned_startup_releases_the_listener_instead_of_accepting_commands() {
    let (ready, status) = mpsc::sync_channel(1);
    drop(status);
    let released = Cell::new(0);
    let ((listener, events), session) = with_session(Session::default(), || {
        capture(|| {
            initialize_listener(
                Ok("session-control".into()),
                &ready,
                || open_server_thread(&TEST_THREAD),
                |name, started| bind_pipe(name, started, &TEST_PIPE, |_| DropSignal(&released)),
            )
        })
    });
    assert!(listener.is_none());
    assert_eq!(released.get(), 1);
    assert_eq!(session.thread_closes, 1);
    assert_eq!(session.descriptor_releases, 1);
    assert!(events
        .iter()
        .any(|event| event.field("stage") == Some("ready_ack")));
    assert!(!events
        .iter()
        .any(|event| event.field("event") == Some("ocr_control_listener_ready")));
}

#[test]
fn bind_failure_never_adopts_an_invalid_handle_and_keeps_the_original_error() {
    for (failure, released, expected) in [
        (
            BindFailure::Security(1338),
            0,
            "截图控制管道权限初始化失败：1338",
        ),
        (BindFailure::Creation(5), 1, "截图控制管道创建失败：5"),
    ] {
        let session = Session {
            bind_failure: Some(failure),
            ..Session::default()
        };
        let (ready, status) = mpsc::sync_channel(1);
        let ((result, events), session) = with_session(session, || {
            capture(|| {
                initialize_listener(
                    Ok("control".into()),
                    &ready,
                    || open_server_thread(&TEST_THREAD),
                    |name, start| {
                        bind_pipe::<()>(name, start, &TEST_PIPE, |_| {
                            panic!("初始化失败时不能移交句柄")
                        })
                    },
                )
            })
        });
        assert!(result.is_none());
        assert_eq!(session.thread_closes, 1);
        let (stage, code) = match failure {
            BindFailure::Security(code) => ("security_descriptor", code),
            BindFailure::Creation(code) => ("create_pipe", code),
        };
        let failure = events
            .iter()
            .find(|event| event.field("stage") == Some(stage))
            .unwrap();
        assert_eq!(failure.field("error_code"), Some(code.to_string().as_str()));
        assert_eq!(
            status.try_recv().unwrap().expect_err("管道创建应失败"),
            expected
        );
        assert!(!session.descriptor_live);
        assert_eq!(session.descriptor_releases, released);
    }
}
