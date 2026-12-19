//! 应用后台的临时子进程从创建时就属于拥有它们的宿主。
//! 各具体执行仍有自己的工作 Job；这里补齐进程创建至绑定之间的窗口。

use std::ffi::c_void;
use std::sync::Mutex;
use windows_sys::Win32::{
    Foundation::{CloseHandle, GetLastError, HANDLE},
    Security::SECURITY_ATTRIBUTES,
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECTINFOCLASS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        },
        Threading::GetCurrentProcess,
    },
};

struct JobApi {
    create: unsafe extern "system" fn(*const SECURITY_ATTRIBUTES, *const u16) -> HANDLE,
    configure: unsafe extern "system" fn(HANDLE, JOBOBJECTINFOCLASS, *const c_void, u32) -> i32,
    current_process: unsafe extern "system" fn() -> HANDLE,
    assign: unsafe extern "system" fn(HANDLE, HANDLE) -> i32,
    close: unsafe extern "system" fn(HANDLE) -> i32,
    last_error: unsafe extern "system" fn() -> u32,
}

struct Job {
    handle: HANDLE,
    close: unsafe extern "system" fn(HANDLE) -> i32,
}

// SAFETY: Job 句柄可由本进程内任意线程使用和关闭，Job 独占其所有权。
unsafe impl Send for Job {}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: 只关闭成功创建、仍归本对象独占的 Job 句柄。
        unsafe { (self.close)(self.handle) };
    }
}

pub fn protect_child_tree() -> Result<(), String> {
    static SERVICE_JOB: Mutex<Option<Job>> = Mutex::new(None);
    const WINDOWS: JobApi = JobApi {
        create: CreateJobObjectW,
        configure: SetInformationJobObject,
        current_process: GetCurrentProcess,
        assign: AssignProcessToJobObject,
        close: CloseHandle,
        last_error: GetLastError,
    };
    protect_with(&SERVICE_JOB, &WINDOWS)
}

fn protect_with(service_job: &Mutex<Option<Job>>, api: &JobApi) -> Result<(), String> {
    // 串行绑定，避免并发调用把同一宿主加入多个开启了关闭即终止的 Job。
    let mut service_job = service_job.lock().unwrap();
    if service_job.is_some() {
        return Ok(());
    }
    // SAFETY: 两个空指针请求默认安全属性和匿名 Job。
    let handle = unsafe { (api.create)(std::ptr::null(), std::ptr::null()) };
    if handle.is_null() {
        return Err(job_failure(api, "CreateJobObjectW", "无法创建后台进程组"));
    }
    let job = Job {
        handle,
        close: api.close,
    };
    // SAFETY: Job 配置结构是可零初始化的 Windows POD。
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
    // SAFETY: 句柄、配置结构和固定 ABI 长度均对应 Job 扩展限制信息。
    if unsafe {
        (api.configure)(
            handle,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            std::mem::size_of_val(&limits) as u32,
        )
    } == 0
    {
        return Err(job_failure(
            api,
            "SetInformationJobObject",
            "无法配置后台进程组",
        ));
    }
    // SAFETY: 当前进程伪句柄有效，Job 已配置为关闭时终止进程树。
    if unsafe { (api.assign)(handle, (api.current_process)()) } == 0 {
        return Err(job_failure(
            api,
            "AssignProcessToJobObject",
            "无法加入后台进程组",
        ));
    }
    *service_job = Some(job);
    Ok(())
}

fn job_failure(api: &JobApi, operation: &'static str, message: &str) -> String {
    // SAFETY: 在当前线程读取刚发生的错误，必须先于关闭部分配置的 Job。
    let error = std::io::Error::from_raw_os_error(unsafe { (api.last_error)() } as i32);
    tracing::error!(
        component = "process_job",
        event = "child_tree_protection_failed",
        stage = "protect_child_tree",
        api = operation,
        error_type = ?error.kind(),
        error_code = error.raw_os_error(),
        "后台进程组保护初始化失败"
    );
    message.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const JOB: usize = 1;
    const PROCESS: usize = 2;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Failure {
        Create,
        Configure,
        Assign,
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Create(bool),
        Configure(usize, JOBOBJECTINFOCLASS, u32, Option<u32>),
        CurrentProcess,
        Assign(usize, usize),
        ReadError,
        Close(usize),
    }

    #[derive(Default)]
    struct Fixture {
        calls: Vec<Call>,
        failure: Option<Failure>,
        error: u32,
    }

    thread_local! {
        static FIXTURE: RefCell<Fixture> = RefCell::new(Fixture::default());
        static LOGS: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }

    struct LogWriter;
    impl std::io::Write for LogWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            LOGS.with_borrow_mut(|logs| logs.extend_from_slice(bytes));
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    const FAKE: JobApi = JobApi {
        create,
        configure,
        current_process,
        assign,
        close,
        last_error,
    };

    unsafe extern "system" fn create(
        attributes: *const SECURITY_ATTRIBUTES,
        name: *const u16,
    ) -> HANDLE {
        FIXTURE.with_borrow_mut(|fixture| {
            fixture
                .calls
                .push(Call::Create(attributes.is_null() && name.is_null()));
            if fixture.failure == Some(Failure::Create) {
                std::ptr::null_mut()
            } else {
                std::ptr::without_provenance_mut(JOB)
            }
        })
    }

    unsafe extern "system" fn configure(
        job: HANDLE,
        class: JOBOBJECTINFOCLASS,
        limits: *const c_void,
        size: u32,
    ) -> i32 {
        let flags = if class == JobObjectExtendedLimitInformation
            && size as usize == std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()
            && !limits.is_null()
        {
            // SAFETY: protect_with passes a live, aligned limits structure for this class and size.
            Some(unsafe {
                (*limits.cast::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                    .BasicLimitInformation
                    .LimitFlags
            })
        } else {
            None
        };
        FIXTURE.with_borrow_mut(|fixture| {
            fixture
                .calls
                .push(Call::Configure(job.addr(), class, size, flags));
            i32::from(fixture.failure != Some(Failure::Configure))
        })
    }

    unsafe extern "system" fn current_process() -> HANDLE {
        FIXTURE.with_borrow_mut(|fixture| fixture.calls.push(Call::CurrentProcess));
        std::ptr::without_provenance_mut(PROCESS)
    }

    unsafe extern "system" fn assign(job: HANDLE, process: HANDLE) -> i32 {
        FIXTURE.with_borrow_mut(|fixture| {
            fixture.calls.push(Call::Assign(job.addr(), process.addr()));
            i32::from(fixture.failure != Some(Failure::Assign))
        })
    }

    unsafe extern "system" fn close(job: HANDLE) -> i32 {
        FIXTURE.with_borrow_mut(|fixture| {
            fixture.calls.push(Call::Close(job.addr()));
            fixture.error = 0;
        });
        1
    }

    unsafe extern "system" fn last_error() -> u32 {
        FIXTURE.with_borrow_mut(|fixture| {
            fixture.calls.push(Call::ReadError);
            fixture.error
        })
    }

    fn expected_configuration() -> Call {
        Call::Configure(
            JOB,
            JobObjectExtendedLimitInformation,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            Some(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK),
        )
    }

    fn take_calls() -> Vec<Call> {
        FIXTURE.with_borrow_mut(|fixture| std::mem::take(&mut fixture.calls))
    }

    #[test]
    fn failed_native_job_stages_report_the_original_error_and_allow_retry() {
        let assigned = Mutex::new(None);
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(|| LogWriter)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            for (failure, code, api, message) in [
                (Failure::Create, 5, "CreateJobObjectW", "无法创建后台进程组"),
                (
                    Failure::Configure,
                    87,
                    "SetInformationJobObject",
                    "无法配置后台进程组",
                ),
                (
                    Failure::Assign,
                    6,
                    "AssignProcessToJobObject",
                    "无法加入后台进程组",
                ),
            ] {
                FIXTURE.with_borrow_mut(|fixture| {
                    fixture.failure = Some(failure);
                    fixture.error = code;
                });
                assert_eq!(protect_with(&assigned, &FAKE), Err(message.into()));
                let mut expected = vec![Call::Create(true)];
                if failure != Failure::Create {
                    expected.push(expected_configuration());
                }
                if failure == Failure::Assign {
                    expected.extend([Call::CurrentProcess, Call::Assign(JOB, PROCESS)]);
                }
                expected.push(Call::ReadError);
                if failure != Failure::Create {
                    expected.push(Call::Close(JOB));
                }
                assert_eq!(take_calls(), expected);
                let logs = String::from_utf8(LOGS.take()).unwrap();
                assert!(logs.contains("child_tree_protection_failed"), "{logs}");
                assert!(logs.contains(&format!("api=\"{api}\"")), "{logs}");
                assert!(logs.contains(&format!("error_code={code}")), "{logs}");
            }
        });
        FIXTURE.with_borrow_mut(|fixture| fixture.failure = None);
        assert_eq!(protect_with(&assigned, &FAKE), Ok(()));
    }

    #[test]
    fn configured_job_is_retained_and_reused_until_owner_drops() {
        let assigned = Mutex::new(None);
        assert_eq!(protect_with(&assigned, &FAKE), Ok(()));
        assert_eq!(protect_with(&assigned, &FAKE), Ok(()));
        assert_eq!(
            take_calls(),
            [
                Call::Create(true),
                expected_configuration(),
                Call::CurrentProcess,
                Call::Assign(JOB, PROCESS)
            ]
        );
        drop(assigned);
        assert_eq!(take_calls(), [Call::Close(JOB)]);
    }
}
