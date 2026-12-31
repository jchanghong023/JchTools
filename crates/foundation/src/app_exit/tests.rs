#![allow(clippy::unwrap_used)]

use super::{
    acquire_gate, admit_registration, create_single_pipe_with, gate_exists, message, respond,
    serve_exit_peer, wide, Phase, PipeSystem, ProcessSystem, ERROR_FILE_NOT_FOUND,
    ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, FILE_FLAG_FIRST_PIPE_INSTANCE,
    INVALID_HANDLE_VALUE, PIPE_ACCESS_DUPLEX, PIPE_REJECT_REMOTE_CLIENTS,
};
use std::cell::{Cell, RefCell};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use super::ExitPause;
use std::sync::atomic::Ordering;
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_NO_DATA};

#[test]
fn cancellation_tracks_only_the_current_process_preparation_window() {
    let pause = ExitPause::new(false);
    assert_eq!(pause.cancelled(), None);
    assert!(!pause.begin(100));
    assert!(pause.begin(130));
    assert_eq!(pause.cancelled(), None);
    pause.cancel(150);
    assert_eq!(pause.cancelled(), Some((100, 150)));
    assert!(!pause.begin(200));
    assert_eq!(pause.cancelled(), None);
    pause.cancel(230);
    assert_eq!(pause.cancelled(), Some((200, 230)));
    assert!(!pause.begin(300));
    pause.cancel(280);
    assert_eq!(pause.cancelled(), None);
}

#[derive(Default)]
pub(super) struct PipeBytes<'a> {
    inbound: io::Cursor<&'a [u8]>,
    pub(super) outbound: Vec<u8>,
    read_error: Option<io::ErrorKind>,
    write_error: Option<io::ErrorKind>,
}

impl<'a> PipeBytes<'a> {
    pub(super) fn new(input: &'a [u8]) -> Self {
        Self {
            inbound: io::Cursor::new(input),
            ..Self::default()
        }
    }
}

impl Read for PipeBytes<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if let Some(error) = self.read_error {
            return Err(error.into());
        }
        self.inbound.read(buffer)
    }
}

impl Write for PipeBytes<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(error) = self.write_error {
            return Err(error.into());
        }
        self.outbound.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn exit_gate_distinguishes_an_existing_exit_from_missing_and_unreadable_events() {
    let gate = Rc::new(());
    let owned = acquire_gate(Ok((Rc::clone(&gate), false))).unwrap();
    assert!(gate_exists(Ok(Rc::clone(&gate))).unwrap());
    assert_eq!(
        acquire_gate(Ok((Rc::clone(&gate), true))).unwrap_err(),
        "秒启工具箱正在退出"
    );
    let marker = Rc::downgrade(&gate);
    drop(gate);
    drop(owned);
    assert!(marker.upgrade().is_none(), "重复退出不得泄漏事件句柄");
    assert!(!gate_exists::<()>(Err(io::Error::from_raw_os_error(
        ERROR_FILE_NOT_FOUND.cast_signed()
    )))
    .unwrap());
    assert_eq!(
        gate_exists::<()>(Err(io::Error::other("access denied"))),
        Err(message("access denied")),
        "无法探测不能当作没有退出标记"
    );
    assert_eq!(
        acquire_gate::<()>(Err(io::Error::other("event unavailable"))),
        Err(message("event unavailable"))
    );
}

#[test]
fn participant_releases_publication_when_exit_overlaps_registration() {
    let name = wide(r"\\.\pipe\test-participant");
    for status in [Ok(false), Ok(true), Err("probe failed".into())] {
        let published = RefCell::new(std::rc::Weak::new());
        let result = admit_registration(
            || {
                create_single_pipe_with(
                    &name,
                    16,
                    |_, access, mode, instances, _, _, _, security| {
                        assert_eq!(access, PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE);
                        assert_eq!(mode, PIPE_REJECT_REMOTE_CLIENTS);
                        assert_eq!(instances, 1);
                        assert!(security.is_null(), "子进程不得继承监听句柄");
                        std::ptr::dangling_mut()
                    },
                    || panic!("创建成功不读取上一次系统错误"),
                    |_| {
                        let pipe = Rc::new(());
                        published.replace(Rc::downgrade(&pipe));
                        pipe
                    },
                )
            },
            || {
                assert!(
                    published.borrow().upgrade().is_some(),
                    "先发布再检查退出标记"
                );
                status.clone()
            },
        );
        match status {
            Ok(false) => {
                let pipe = result.unwrap().expect("无退出时必须保留端点");
                assert!(published.borrow().upgrade().is_some());
                drop(pipe);
            }
            Ok(true) => assert!(result.unwrap().is_none()),
            Err(error) => assert_eq!(result, Err(error)),
        }
        assert!(published.borrow().upgrade().is_none());
    }
    assert_eq!(
        admit_registration::<()>(
            || create_single_pipe_with(
                &name,
                16,
                |_, _, _, _, _, _, _, _| INVALID_HANDLE_VALUE,
                || io::Error::from_raw_os_error(ERROR_ACCESS_DENIED.cast_signed()),
                |_| panic!("创建失败不得接管无效句柄"),
            ),
            || panic!("未发布时不能加入退出流程"),
        ),
        Err(message(io::Error::from_raw_os_error(
            ERROR_ACCESS_DENIED.cast_signed()
        )))
    );
}

#[test]
fn broker_reports_role_and_only_treats_disconnect_as_normal() {
    for kind in [
        None,
        Some(io::ErrorKind::BrokenPipe),
        Some(io::ErrorKind::PermissionDenied),
    ] {
        let mut pipe = PipeBytes {
            read_error: kind,
            ..PipeBytes::default()
        };
        let paused = ExitPause::new(false);
        let result = respond(&mut pipe, true, &paused, &|_| {
            panic!("代理不应调用业务 handler")
        });
        if kind == Some(io::ErrorKind::PermissionDenied) {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        } else {
            result.unwrap();
        }
        assert_eq!(pipe.outbound, b"B\n");
        assert!(!paused.load(Ordering::Acquire));
    }
}

#[test]
fn prepare_then_disconnect_cancels_only_a_pause_owned_by_this_request() {
    for was_paused in [false, true] {
        let paused = ExitPause::new(was_paused);
        let mut pipe = PipeBytes::default();
        let phases = RefCell::new(Vec::new());
        let result = respond(&mut pipe, false, &paused, &|phase| {
            phases.borrow_mut().push(phase);
            match phase {
                Phase::Prepare => Ok(vec!["任务A".into(), "bad\tlabel".into()]),
                Phase::Cancel => Ok(Vec::new()),
                Phase::Stop => panic!("未提交不能停止"),
            }
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        let expected = if was_paused {
            &[Phase::Prepare][..]
        } else {
            &[Phase::Prepare, Phase::Cancel]
        };
        assert_eq!(phases.into_inner().as_slice(), expected);
        assert_eq!(paused.load(Ordering::Acquire), was_paused);
        assert_eq!(pipe.outbound, "P任务A\tbad label\n".as_bytes());
    }
}

#[test]
fn failed_preflight_reports_a_single_line_and_never_honors_stop() {
    for (labels, reply) in [
        (Err("失败\n原因".to_owned()), "E失败 原因\nC\n"),
        (
            Ok(vec!["忙".repeat(8192 / 3 + 1)]),
            "E活动任务清单过长，请先结束部分任务再退出\nC\n",
        ),
    ] {
        let paused = ExitPause::new(false);
        let mut pipe = PipeBytes::new(b"S");
        let phases = RefCell::new(Vec::new());
        respond(&mut pipe, false, &paused, &|phase| {
            phases.borrow_mut().push(phase);
            match phase {
                Phase::Prepare => labels.clone(),
                Phase::Cancel => Ok(Vec::new()),
                Phase::Stop => panic!("无有效预检不能停止"),
            }
        })
        .unwrap();
        assert_eq!(pipe.outbound, reply.as_bytes());
        assert_eq!(phases.into_inner(), [Phase::Prepare, Phase::Cancel]);
        assert!(!paused.load(Ordering::Acquire));
    }
}

#[test]
fn invalid_decision_cancels_even_if_business_cancellation_reports_an_error() {
    let paused = ExitPause::new(false);
    let mut pipe = PipeBytes::new(b"?");
    let cancelled = Cell::new(false);
    respond(&mut pipe, false, &paused, &|phase| match phase {
        Phase::Prepare => Ok(Vec::new()),
        Phase::Cancel => {
            cancelled.set(true);
            Err("cancel hook failed".into())
        }
        Phase::Stop => panic!("未知指令不能停止"),
    })
    .unwrap();
    assert_eq!(pipe.outbound, b"P\nC\n");
    assert!(cancelled.get());
    assert!(!paused.load(Ordering::Acquire));
}

#[test]
fn lost_preflight_reply_cannot_leave_a_module_paused_or_allow_stop() {
    let paused = ExitPause::new(false);
    let mut pipe = PipeBytes {
        write_error: Some(io::ErrorKind::BrokenPipe),
        ..PipeBytes::new(b"S")
    };
    let phases = RefCell::new(Vec::new());
    let error = respond(&mut pipe, false, &paused, &|phase| {
        phases.borrow_mut().push(phase);
        Ok(Vec::new())
    })
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(phases.into_inner(), [Phase::Prepare, Phase::Cancel]);
    assert!(!paused.load(Ordering::Acquire));
}

#[test]
fn stop_result_is_returned_in_one_frame_without_resuming_jobs() {
    for (stop, reply) in [
        (Ok(Vec::new()), &b"Pjob\nS\n"[..]),
        (
            Err("cleanup failed\nretry required".to_owned()),
            &b"Pjob\nEcleanup failed retry required\n"[..],
        ),
    ] {
        let paused = ExitPause::new(false);
        let phases = RefCell::new(Vec::new());
        let mut pipe = PipeBytes::new(b"S");
        respond(&mut pipe, false, &paused, &|phase| {
            phases.borrow_mut().push(phase);
            match phase {
                Phase::Prepare => Ok(vec!["job".to_owned()]),
                Phase::Stop => stop.clone(),
                Phase::Cancel => panic!("已提交后不能撤销"),
            }
        })
        .unwrap();
        assert!(paused.load(Ordering::Acquire));
        assert_eq!(pipe.outbound, reply);
        assert_eq!(phases.into_inner(), [Phase::Prepare, Phase::Stop]);
    }
}

pub(super) const GUI_PID: u32 = 42;
pub(super) const WORKER_PID: u32 = 43;
pub(super) const WRONG_SESSION_PID: u32 = 44;
const WRONG_USER_PID: u32 = 45;
const OTHER_INSTALL_PID: u32 = 46;
const UNKNOWN_IMAGE_PID: u32 = 47;
const MISSING_IMAGE_PID: u32 = 48;
const TEST_BINARY_PID: u32 = 49;
const NO_TOKEN_PID: u32 = 50;

#[derive(Debug, PartialEq)]
pub(super) struct FakeProcess(u32);

pub(super) const PROCESS_FIXTURE: ProcessSystem<FakeProcess> = ProcessSystem {
    open: |pid| match pid {
        GUI_PID..=NO_TOKEN_PID => Ok(FakeProcess(pid)),
        _ => Err(io::Error::other("process gone")),
    },
    image: |process, buffer| {
        let image = match process.0 {
            GUI_PID => "C:/alias/JchTools.exe",
            WORKER_PID => "C:/install/JchTools.Background.exe",
            OTHER_INSTALL_PID => "C:/other/JchTools.exe",
            UNKNOWN_IMAGE_PID => return Err(io::Error::other("image query failed")),
            MISSING_IMAGE_PID => "C:/gone/JchTools.exe",
            TEST_BINARY_PID => "C:/install/foundation-test.exe",
            _ => "C:/install/JchTools.exe",
        };
        let mut len = 0;
        for (slot, unit) in buffer.iter_mut().zip(image.encode_utf16()) {
            *slot = unit;
            len += 1;
        }
        Ok(len)
    },
    canonicalize: |path| match path.parent() {
        Some(parent) if parent == Path::new("C:/alias") => {
            Ok(Path::new("C:/install").join(path.file_name().unwrap()))
        }
        Some(parent) if parent == Path::new("C:/gone") => Err(io::Error::other("image missing")),
        _ => Ok(path.to_path_buf()),
    },
    current_exe: || Ok(PathBuf::from("C:/install/foundation-test.exe")),
    peer_session: |process| {
        let session = match process.0 {
            WRONG_SESSION_PID => "user-1:session-7",
            WRONG_USER_PID => "user-2:session-3",
            NO_TOKEN_PID => return Err("token inaccessible".into()),
            _ => "user-1:session-3",
        };
        Ok(session.into())
    },
    current_session: || Ok("user-1:session-3"),
};

#[test]
fn exit_listener_resets_after_failed_accept_and_only_dispatches_verified_workers() {
    struct Attempt {
        connect_error: Option<u32>,
        pid: Option<Result<u32, u32>>,
        reset_error: Option<u32>,
        bytes: PipeBytes<'static>,
    }

    struct Listener {
        attempts: [Attempt; 7],
        active: Option<usize>,
        disconnected: usize,
        last_error: u32,
    }

    let system = PipeSystem::<Listener> {
        connect: |listener| {
            assert!(listener.active.is_none(), "接收下一位前必须先断开");
            let active = listener.disconnected;
            listener.active = Some(active);
            if let Some(error) = listener.attempts[active].connect_error {
                listener.last_error = error;
                return false;
            }
            true
        },
        client_pid: |listener, pid| {
            let attempt = &mut listener.attempts[listener.active.unwrap()];
            match attempt.pid.take().expect("接收失败不得查询客户端") {
                Ok(peer) => {
                    *pid = peer;
                    true
                }
                Err(error) => {
                    // 失败的输出即使恰好是合法 PID，也不能用于核验。
                    *pid = WORKER_PID;
                    listener.last_error = error;
                    false
                }
            }
        },
        disconnect: |listener| {
            let attempt = &listener.attempts[listener.active.take().unwrap()];
            assert!(attempt.pid.is_none(), "已接收的连接必须查询 PID");
            listener.disconnected += 1;
            if let Some(error) = attempt.reset_error {
                listener.last_error = error;
                return false;
            }
            true
        },
        last_error: |listener| io::Error::from_raw_os_error(listener.last_error.cast_signed()),
    };

    let mut listener = Listener {
        attempts: [
            (Some(ERROR_NO_DATA), None, None, &b"S"[..]),
            (
                Some(ERROR_PIPE_CONNECTED),
                Some(Ok(WORKER_PID)),
                None,
                &b""[..],
            ),
            (None, Some(Err(ERROR_ACCESS_DENIED)), None, &b"S"[..]),
            (None, Some(Ok(GUI_PID)), None, &b"S"[..]),
            (None, Some(Ok(WRONG_SESSION_PID)), None, &b"S"[..]),
            (
                Some(ERROR_NO_DATA),
                None,
                Some(ERROR_PIPE_NOT_CONNECTED),
                &b"S"[..],
            ),
            (
                None,
                Some(Ok(WORKER_PID)),
                Some(ERROR_ACCESS_DENIED),
                &b"S"[..],
            ),
        ]
        .map(|(connect_error, pid, reset_error, input)| Attempt {
            connect_error,
            pid,
            reset_error,
            bytes: PipeBytes::new(input),
        }),
        active: None,
        disconnected: 0,
        last_error: 0,
    };
    let paused = ExitPause::new(false);
    let phases = RefCell::new(Vec::new());
    let error = system
        .serve(&mut listener, |state, pid| {
            serve_exit_peer(
                &mut state.attempts[state.active.unwrap()].bytes,
                pid,
                |pid, role| PROCESS_FIXTURE.verified_process(pid, role),
                false,
                &paused,
                &|phase| {
                    phases.borrow_mut().push(phase);
                    match phase {
                        Phase::Prepare => Ok(vec!["job".into()]),
                        Phase::Cancel | Phase::Stop => Ok(Vec::new()),
                    }
                },
            );
        })
        .unwrap_err();

    assert_eq!(
        error.raw_os_error(),
        Some(ERROR_ACCESS_DENIED.cast_signed())
    );
    assert_eq!(listener.disconnected, listener.attempts.len());
    assert_eq!(
        phases.into_inner(),
        [Phase::Prepare, Phase::Cancel, Phase::Prepare, Phase::Stop]
    );
    for (attempt, (outbound, consumed)) in listener.attempts.iter().zip([
        (&b""[..], 0),
        (&b"Pjob\n"[..], 0),
        (&b""[..], 0),
        (&b""[..], 0),
        (&b""[..], 0),
        (&b""[..], 0),
        (&b"Pjob\nS\n"[..], 1),
    ]) {
        assert_eq!(attempt.bytes.outbound, outbound);
        assert_eq!(attempt.bytes.inbound.position(), consumed);
    }
    assert!(paused.load(Ordering::Acquire));
}

#[test]
fn peer_must_match_canonical_install_role_user_and_session() {
    for (pid, client) in [(GUI_PID, false), (WORKER_PID, true)] {
        assert_eq!(
            PROCESS_FIXTURE.verified_process(pid, client),
            Ok(FakeProcess(pid))
        );
    }
    for (pid, client) in [
        (GUI_PID, true),
        (WORKER_PID, false),
        (WRONG_USER_PID, false),
        (WRONG_SESSION_PID, false),
        (OTHER_INSTALL_PID, false),
        (TEST_BINARY_PID, false),
        (TEST_BINARY_PID, true),
    ] {
        assert_eq!(
            PROCESS_FIXTURE.verified_process(pid, client),
            Err("不属于当前安装或登录用户".into())
        );
    }
}

#[test]
fn incomplete_identity_queries_fail_closed() {
    for (pid, error) in [
        (0, message("process gone")),
        (UNKNOWN_IMAGE_PID, message("image query failed")),
        (MISSING_IMAGE_PID, message("image missing")),
        (NO_TOKEN_PID, "token inaccessible".into()),
    ] {
        assert_eq!(PROCESS_FIXTURE.verified_process(pid, false), Err(error));
    }
    let no_session = ProcessSystem {
        current_session: || Err("current session unavailable".into()),
        ..PROCESS_FIXTURE
    };
    assert_eq!(
        no_session.verified_process(GUI_PID, false),
        Err("current session unavailable".into())
    );
}
