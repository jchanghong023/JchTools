use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Threading::{GetCurrentThreadId, OpenThread, THREAD_TERMINATE};
use windows_sys::Win32::System::IO::CancelSynchronousIo;

/// 看门狗反复取消当前线程同步 I/O，覆盖期限到达恰在两次 I/O 之间的竞态。
pub(super) struct IoDeadline {
    done: mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl IoDeadline {
    pub(super) fn new(timeout: Duration) -> Result<Self, String> {
        Self::start(timeout, open_current_thread, |handle| {
            // SAFETY: 看门狗独占句柄，目标线程在 guard 析构前存活。
            unsafe {
                CancelSynchronousIo(handle.as_raw_handle());
            }
        })
    }

    pub(super) fn start<T: Send + 'static>(
        timeout: Duration,
        open: impl FnOnce() -> std::io::Result<T>,
        mut cancel_io: impl FnMut(&T) + Send + 'static,
    ) -> Result<Self, String> {
        let handle = open().map_err(|error| {
            let error_code = error.raw_os_error();
            tracing::warn!(
                event = "xberg_io_deadline_failed",
                stage = "thread_handle",
                error_code,
                "无法取得同步通信看门狗所需的线程句柄"
            );
            "无法设置共享管道通信期限"
        })?;
        let (done, receiver) = mpsc::channel();
        let span = tracing::Span::current();
        let thread = std::thread::spawn(move || {
            let _entered = span.enter();
            watch_deadline(&receiver, timeout, || cancel_io(&handle));
        });
        Ok(Self {
            done,
            thread: Some(thread),
        })
    }
}
/// 调用方持有原连接；中断同步 I/O 后释放连接，不另开可能失效的取消通道。
pub(super) fn with_interruptible_io<T>(
    deadline: Instant,
    cancel: &AtomicBool,
    run: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    interruptible_io_with(
        deadline,
        cancel,
        open_current_thread,
        |handle| {
            // SAFETY: I/O 线程在此作用域内存活，句柄由看门狗独占。
            unsafe { CancelSynchronousIo(handle.as_raw_handle()) };
        },
        run,
    )
}

fn interruptible_io_with<T, H: Send>(
    deadline: Instant,
    cancel: &AtomicBool,
    open: impl FnOnce() -> std::io::Result<H>,
    mut cancel_io: impl FnMut(&H) + Send,
    run: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    check_budget(deadline, cancel)?;
    let handle = open().map_err(|e| format!("无法观察共享管道取消：{e}"))?;
    let result = std::thread::scope(|scope| {
        let (done, receiver) = mpsc::channel();
        scope.spawn(move || {
            while check_budget(deadline, cancel).is_ok() {
                let poll = Duration::from_millis(10)
                    .min(deadline.saturating_duration_since(Instant::now()));
                if receiver.recv_timeout(poll) != Err(mpsc::RecvTimeoutError::Timeout) {
                    return;
                }
            }
            cancel_until_done(&receiver, || cancel_io(&handle));
        });
        let result = check_budget(deadline, cancel).and_then(|()| run());
        drop(done);
        result
    });
    check_budget(deadline, cancel)?;
    result
}

pub(super) fn check_budget(deadline: Instant, cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        Err("请求已取消".into())
    } else if Instant::now() >= deadline {
        Err("共享 Xberg 请求期限已到".into())
    } else {
        Ok(())
    }
}

fn open_current_thread() -> std::io::Result<OwnedHandle> {
    // SAFETY: 打开当前线程的真实句柄，供看门狗取消同步 I/O；不继承句柄。
    let id = unsafe { GetCurrentThreadId() };
    let handle = unsafe { OpenThread(THREAD_TERMINATE, 0, id) };
    if handle.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: 成功打开的句柄独占归调用方，由 OwnedHandle 关闭。
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn watch_deadline(receiver: &mpsc::Receiver<()>, timeout: Duration, cancel_io: impl FnMut()) {
    if !matches!(
        receiver.recv_timeout(timeout),
        Err(mpsc::RecvTimeoutError::Timeout)
    ) {
        return;
    }
    tracing::warn!(
        event = "xberg_io_deadline_reached",
        stage = "synchronous_io",
        timed_out = true,
        timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
        "共享管道同步通信期限已到，开始取消阻塞调用"
    );
    cancel_until_done(receiver, cancel_io);
}

fn cancel_until_done(receiver: &mpsc::Receiver<()>, mut cancel_io: impl FnMut()) {
    while receiver.try_recv() == Err(mpsc::TryRecvError::Empty) {
        cancel_io();
        if !matches!(
            receiver.recv_timeout(Duration::from_millis(5)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            return;
        }
    }
}

impl Drop for IoDeadline {
    fn drop(&mut self) {
        let _ = self.done.send(());
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                tracing::warn!(
                    event = "xberg_io_watchdog_thread_failed",
                    stage = "watchdog_join",
                    "共享管道通信看门狗线程异常退出"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_watchdog_setup_reports_native_boundary_without_unbounded_io() {
        use super::super::super::test_diagnostics::capture;

        let (result, events) = capture(|| {
            IoDeadline::start(
                Duration::from_secs(1),
                || Err::<(), _>(std::io::Error::from_raw_os_error(5)),
                |_| panic!("未取得句柄时不得运行看门狗"),
            )
        });
        assert_eq!(result.err().as_deref(), Some("无法设置共享管道通信期限"));
        assert!(events.iter().any(|event| {
            event
                .get("event")
                .is_some_and(|event| event == "xberg_io_deadline_failed")
                && event["stage"] == "thread_handle"
        }));
    }

    #[test]
    fn signal_interrupts_a_blocked_exchange_and_cannot_start_another() {
        let deadline = Instant::now() + Duration::from_secs(2);
        let cancel = AtomicBool::new(false);
        let (interrupt, interrupted) = mpsc::channel();
        let outcome = interruptible_io_with(
            deadline,
            &cancel,
            || Ok(()),
            |_| { let _ = interrupt.send(()); },
            || {
                cancel.store(true, Ordering::Release);
                interrupted.recv_timeout(Duration::from_secs(1)).expect("取消须唤醒等待中的通信");
                Ok("不得报告为成功")
            },
        );
        assert_eq!(outcome.unwrap_err(), "请求已取消");
        let outcome = interruptible_io_with(
            deadline,
            &cancel,
            || panic!("已取消不应开始通信"),
            |_: &()| panic!("已取消不应建立观察"),
            || Ok("不得报告为成功"),
        );
        assert_eq!(outcome.unwrap_err(), "请求已取消");

        cancel.store(false, Ordering::Release);
        let terminal = interruptible_io_with(
            deadline, &cancel, || Ok(()),
            |_| panic!("已收到终态不应尝试中断"),
            || Ok("合法终态"),
        );
        assert_eq!(terminal.unwrap(), "合法终态");
    }

    #[test]
    fn completed_exchange_never_cancels_synchronous_io() {
        let (done, receiver) = mpsc::channel();
        done.send(()).unwrap();
        watch_deadline(&receiver, Duration::ZERO, || panic!("完成后不得取消 I/O"));
    }

    #[test]
    fn expired_watchdog_retries_until_exchange_finishes() {
        let (done, receiver) = mpsc::channel();
        let mut attempts = 0;
        watch_deadline(&receiver, Duration::ZERO, || {
            attempts += 1;
            if attempts == 2 {
                done.send(()).unwrap();
            }
        });
        assert_eq!(attempts, 2, "覆盖期限到达时第一次尚无阻塞调用的竞态");
    }
}
