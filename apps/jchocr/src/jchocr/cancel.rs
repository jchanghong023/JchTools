use super::cli::Failure;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub(super) const CHECK_INTERVAL: Duration = Duration::from_millis(20);

pub(super) fn check(cancel: &AtomicBool, stage: &'static str) -> Result<(), Failure> {
    if cancel.load(Ordering::Acquire) {
        Err(Failure::new(1, "runtime", "已取消图片识别").at(stage, "cancelled"))
    } else {
        Ok(())
    }
}

pub(super) fn reader<'a, R: Read + 'a>(inner: R, cancel: &'a AtomicBool) -> impl Read + 'a {
    struct Reader<'a, R> {
        inner: R,
        cancel: &'a AtomicBool,
    }

    impl<R: Read> Read for Reader<'_, R> {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            if self.cancel.load(Ordering::Acquire) {
                // read_to_end 会重试 Interrupted，取消不是一次可重试的读取。
                return Err(io::Error::other("图片读取已取消"));
            }
            self.inner.read(bytes)
        }
    }

    Reader { inner, cancel }
}

#[cfg(windows)]
mod windows {
    use super::{AtomicBool, Failure, Ordering, CHECK_INTERVAL};
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::sync::{mpsc, Mutex, MutexGuard, PoisonError};
    use windows_sys::Win32::System::{
        Console::{SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT},
        Threading::{GetCurrentThreadId, OpenThread, THREAD_TERMINATE},
        IO::CancelSynchronousIo,
    };

    static HANDLER: Mutex<()> = Mutex::new(());
    static CANCELLED: AtomicBool = AtomicBool::new(false);

    unsafe extern "system" fn on_signal(event: u32) -> i32 {
        if matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
            CANCELLED.store(true, Ordering::Release);
            1
        } else {
            0
        }
    }

    struct ConsoleSignal<F: FnMut(bool) -> io::Result<()>> {
        _registration: MutexGuard<'static, ()>,
        register: F,
    }

    impl<F: FnMut(bool) -> io::Result<()>> AsRef<AtomicBool> for ConsoleSignal<F> {
        fn as_ref(&self) -> &AtomicBool {
            &CANCELLED
        }
    }

    impl<F: FnMut(bool) -> io::Result<()>> Drop for ConsoleSignal<F> {
        fn drop(&mut self) {
            let _ = (self.register)(false);
        }
    }

    pub(in crate::jchocr) fn install() -> Result<impl AsRef<AtomicBool>, Failure> {
        install_with(|add| {
            // SAFETY: 处理函数为静态函数，符合 Win32 ABI，回调只设置原子标志。
            if unsafe { SetConsoleCtrlHandler(Some(on_signal), i32::from(add)) } == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        })
    }

    fn install_with<F>(mut register: F) -> Result<ConsoleSignal<F>, Failure>
    where
        F: FnMut(bool) -> io::Result<()>,
    {
        let registration = HANDLER.lock().unwrap_or_else(PoisonError::into_inner);
        CANCELLED.store(false, Ordering::Release);
        register(true).map_err(|error| {
            Failure::new(1, "runtime", format!("无法监听命令中断：{error}"))
                .at("signal_registration", "handler_registration_failed")
        })?;
        Ok(ConsoleSignal {
            _registration: registration,
            register,
        })
    }

    pub(in crate::jchocr) fn with_io<T>(
        cancel: &AtomicBool,
        stage: &'static str,
        work: impl FnOnce() -> T,
    ) -> Result<T, Failure> {
        with_io_using(cancel, stage, open_interrupt, work)
    }

    fn open_interrupt() -> io::Result<impl Fn() + Send> {
        // SAFETY: 当前线程必定活到作用域退出；句柄不继承，仅请求取消同步 I/O 所需权限。
        let thread_id = unsafe { GetCurrentThreadId() };
        // SAFETY: thread_id 是当前存活线程的 ID。
        let raw = unsafe { OpenThread(THREAD_TERMINATE, 0, thread_id) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: 非空句柄由 OpenThread 返回，所有权一次性转移给守卫。
        let thread = unsafe { OwnedHandle::from_raw_handle(raw) };
        Ok(move || {
            // SAFETY: 闭包持有目标线程句柄，只中断该线程的当前同步 I/O。
            unsafe { CancelSynchronousIo(thread.as_raw_handle()) };
        })
    }

    fn with_io_using<T, I: Fn() + Send>(
        cancel: &AtomicBool,
        stage: &'static str,
        open: impl FnOnce() -> io::Result<I>,
        work: impl FnOnce() -> T,
    ) -> Result<T, Failure> {
        super::check(cancel, stage)?;
        let failed = |error| {
            Failure::new(1, "runtime", format!("无法监听 I/O 中断：{error}"))
                .at(stage, "io_interrupt_setup_failed")
        };
        let interrupt = open().map_err(failed)?;
        let (done, waiting) = mpsc::channel::<()>();
        let result = std::thread::scope(move |scope| -> Result<T, Failure> {
            let _watch = std::thread::Builder::new()
                .spawn_scoped(scope, move || {
                    while waiting.recv_timeout(CHECK_INTERVAL)
                        == Err(mpsc::RecvTimeoutError::Timeout)
                    {
                        if cancel.load(Ordering::Acquire) {
                            interrupt();
                        }
                    }
                })
                .map_err(failed)?;
            let result = work();
            drop(done);
            Ok(result)
        })?;
        super::check(cancel, stage)?;
        Ok(result)
    }

    #[cfg(test)]
    mod tests {
        use super::{
            install_with, on_signal, with_io_using, AtomicBool, Ordering, CTRL_BREAK_EVENT,
            CTRL_C_EVENT,
        };
        use std::cell::RefCell;
        use std::io;
        use windows_sys::Win32::System::Console::CTRL_CLOSE_EVENT;

        #[test]
        fn interrupt_signals_cancel_without_swallowing_console_close() {
            let events = RefCell::new(Vec::new());
            for event in [CTRL_C_EVENT, CTRL_BREAK_EVENT] {
                let signal = install_with(|add| {
                    events.borrow_mut().push(add);
                    Ok(())
                })
                .unwrap_or_else(|error| panic!("{}", error.message));
                // SAFETY: 直接调用静态回调，不注册处理器，也不发送控制台事件。
                assert_eq!(unsafe { on_signal(CTRL_CLOSE_EVENT) }, 0);
                assert!(!signal.as_ref().load(Ordering::Acquire));
                // SAFETY: 直接调用静态回调，只有一个数字入参且只更新进程内标志。
                assert_eq!(unsafe { on_signal(event) }, 1);
                assert!(signal.as_ref().load(Ordering::Acquire));
            }
            assert_eq!(*events.borrow(), [true, false, true, false]);
        }

        #[test]
        fn denied_console_registration_leaves_no_handler_to_remove() {
            let calls = RefCell::new(Vec::new());
            let result = install_with(|add| {
                calls.borrow_mut().push(add);
                Err(io::ErrorKind::PermissionDenied.into())
            });
            let Err(error) = result else {
                panic!("denied console registration must fail");
            };
            assert_eq!(
                (error.code, error.kind, error.stage),
                (1, "runtime", "signal_registration")
            );
            assert_eq!(*calls.borrow(), [true]);
        }

        #[test]
        fn unavailable_io_interrupt_fails_before_any_blocking_work() {
            let result: Result<(), _> = with_io_using(
                &AtomicBool::new(false),
                "input_read",
                || Err::<fn(), _>(io::ErrorKind::PermissionDenied.into()),
                || panic!("no uninterruptible read should start"),
            );
            let Err(error) = result else {
                panic!("unavailable IO interruption must fail");
            };
            assert_eq!(
                (error.code, error.kind, error.stage),
                (1, "runtime", "input_read")
            );
            assert_eq!(error.diagnostic_reason, Some("io_interrupt_setup_failed"));
        }
    }
}

#[cfg(windows)]
pub(super) use windows::{install, with_io};

#[cfg(not(windows))]
pub(super) fn install() -> Result<impl AsRef<AtomicBool>, Failure> {
    // 交付目标为 Windows；其他平台只保留控制台逻辑供开发使用。
    Ok(std::sync::Arc::new(AtomicBool::new(false)))
}

#[cfg(not(windows))]
pub(super) fn with_io<T>(
    cancel: &AtomicBool,
    stage: &'static str,
    work: impl FnOnce() -> T,
) -> Result<T, Failure> {
    check(cancel, stage)?;
    let result = work();
    check(cancel, stage)?;
    Ok(result)
}
