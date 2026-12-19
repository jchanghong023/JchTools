//! 应用后台的临时子进程从创建时就属于拥有它们的宿主。
//! 各具体执行仍有自己的工作 Job；这里补齐进程创建至绑定之间的窗口。

pub fn protect_child_tree() -> Result<(), String> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        },
        Threading::GetCurrentProcess,
    };
    static SERVICE_JOB: std::sync::OnceLock<OwnedHandle> = std::sync::OnceLock::new();
    if SERVICE_JOB.get().is_some() {
        return Ok(());
    }
    // 子进程自创建起继承宿主 Job，覆盖暂停创建到加入执行 Job 的间隙。
    // SAFETY: 两个空指针分别请求默认安全属性和匿名 Job。
    let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if handle.is_null() {
        return Err(job_failure("CreateJobObjectW", "无法创建后台进程组"));
    }
    // SAFETY: 新建成功的句柄由 OwnedHandle 独占关闭。
    let job = unsafe { OwnedHandle::from_raw_handle(handle.cast()) };
    // SAFETY: Job 配置结构是可零初始化的 Windows POD。
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
    let size = u32::try_from(std::mem::size_of_val(&limits)).map_err(|_| "无法配置后台进程组")?;
    // SAFETY: 句柄、配置结构和长度均对应 Job 扩展限制信息。
    if unsafe {
        SetInformationJobObject(
            job.as_raw_handle().cast(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size,
        )
    } == 0
    {
        return Err(job_failure("SetInformationJobObject", "无法配置后台进程组"));
    }
    // SAFETY: GetCurrentProcess 无参数，返回始终有效的当前进程伪句柄。
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: 当前进程伪句柄有效，Job 已配置为关闭时终止进程树。
    if unsafe { AssignProcessToJobObject(job.as_raw_handle().cast(), process) } == 0 {
        return Err(job_failure(
            "AssignProcessToJobObject",
            "无法加入后台进程组",
        ));
    }
    SERVICE_JOB.set(job).map_err(|_| "后台进程组已登记")?;
    Ok(())
}

fn job_failure(api: &'static str, message: &str) -> String {
    let error = std::io::Error::last_os_error();
    tracing::error!(
        component = "process_job",
        event = "child_tree_protection_failed",
        stage = "protect_child_tree",
        api,
        error_type = ?error.kind(),
        error_code = error.raw_os_error(),
        "后台进程组保护初始化失败"
    );
    message.to_owned()
}
