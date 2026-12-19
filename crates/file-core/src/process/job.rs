use super::capture::{reap, ChildProcess};
use anyhow::{bail, Context, Result};
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::Child;
use windows_sys::Win32::{
    Foundation::INVALID_HANDLE_VALUE,
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
        },
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAccountingInformation,
            JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
            TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        },
        Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME},
    },
};

pub struct ProcessTreeJob(OwnedHandle);

impl ProcessTreeJob {
    /// Terminates all processes owned by this job.
    pub fn terminate(&self) -> io::Result<()> {
        // SAFETY: the owned job handle remains valid throughout the call.
        if unsafe { TerminateJobObject(self.0.as_raw_handle().cast(), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Returns the number of processes still associated with this job.
    pub fn active_processes(&self) -> io::Result<u32> {
        // SAFETY: the Windows accounting structure is a zero-initializable POD.
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
        let size = u32::try_from(std::mem::size_of_val(&info)).map_err(io::Error::other)?;
        // SAFETY: the valid handle and output buffer match the information class and size.
        if unsafe {
            QueryInformationJobObject(
                self.0.as_raw_handle().cast(),
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(info.ActiveProcesses)
    }
}

/// 恢复执行前把暂停子进程加入本次拥有的 Job；挂接或恢复失败时回收子进程。
pub fn attach_job_or_reap(child: &mut Child, report_failure: bool) -> Result<ProcessTreeJob> {
    attach_or_reap(child, report_failure, |child| {
        attach_and_resume(&WindowsJob(child), child.id())
    })
}

pub(super) fn attach_or_reap<C: ChildProcess, J>(
    child: &mut C,
    report_failure: bool,
    attach: impl FnOnce(&C) -> Result<J>,
) -> Result<J> {
    match attach(child) {
        Ok(job) => Ok(job),
        Err(error) => {
            if report_failure {
                tracing::error!(
                    event = "subprocess_job_failed",
                    stage = "job_attach_resume",
                    error_code = error.downcast_ref::<io::Error>().and_then(io::Error::raw_os_error),
                    "子进程组加入或恢复失败"
                );
            }
            reap(child);
            Err(error)
        }
    }
}

/// The operating system owns the handles; the policy below owns their ordering and lifetimes.
trait JobApi {
    type Job;
    type Thread;
    type Threads: Iterator<Item = (u32, u32)>;

    fn create(&self) -> io::Result<Self::Job>;
    fn configure(&self, job: &Self::Job) -> io::Result<()>;
    fn assign(&self, job: &Self::Job) -> io::Result<()>;
    fn threads(&self) -> io::Result<Self::Threads>;
    fn open_thread(&self, thread_id: u32) -> io::Result<Self::Thread>;
    fn resume(&self, thread: &Self::Thread) -> io::Result<()>;
}

fn job_result<T>(result: io::Result<T>, stage: &'static str, context: &'static str) -> Result<T> {
    result.inspect_err(|error| {
        tracing::error!(event = "subprocess_job_failed", stage, error_type = ?error.kind(), error_code = error.raw_os_error(), "子进程组系统调用失败");
    }).context(context)
}

fn attach_and_resume<A: JobApi>(api: &A, child_pid: u32) -> Result<A::Job> {
    let job = job_result(api.create(), "job_create", "无法创建查询进程组")?;
    job_result(api.configure(&job), "job_configure", "无法配置查询进程组")?;
    job_result(api.assign(&job), "job_assign", "无法加入查询进程组")?;
    // 暂停创建的子进程只有一个线程；必须先加入 Job，再读取并恢复它。
    let mut threads = job_result(api.threads(), "thread_snapshot", "无法查询暂停进程的线程")?;
    for (owner_pid, thread_id) in &mut threads {
        if owner_pid == child_pid {
            let thread = job_result(api.open_thread(thread_id), "thread_open", "无法打开暂停进程的线程")?;
            job_result(api.resume(&thread), "thread_resume", "无法恢复查询进程")?;
            return Ok(job);
        }
    }
    tracing::error!(
        event = "subprocess_job_failed",
        stage = "thread_lookup",
        error_type = "initial_thread_missing",
        "找不到暂停子进程的初始线程"
    );
    bail!("找不到暂停查询进程的初始线程");
}

struct WindowsJob<'a>(&'a Child);

impl JobApi for WindowsJob<'_> {
    type Job = ProcessTreeJob;
    type Thread = OwnedHandle;
    type Threads = ThreadEntries;

    fn create(&self) -> io::Result<Self::Job> {
        // SAFETY: 无继承的未命名 Job；成功后将唯一句柄交给 OwnedHandle 关闭。
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: 句柄有效且尚未转移所有权。
        Ok(ProcessTreeJob(unsafe { OwnedHandle::from_raw_handle(handle.cast()) }))
    }

    fn configure(&self, job: &Self::Job) -> io::Result<()> {
        // SAFETY: C POD 结构允许全零初始化，配置结构与尺寸配套。
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let size = u32::try_from(std::mem::size_of_val(&limits)).map_err(io::Error::other)?;
        // SAFETY: 有效 Job 句柄与配套 POD 配置指针，尺寸已经受检转换。
        if unsafe {
            SetInformationJobObject(
                job.0.as_raw_handle().cast(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size,
            )
        } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn assign(&self, job: &Self::Job) -> io::Result<()> {
        // SAFETY: 子进程仍处于 CREATE_SUSPENDED，尚不能创建未受 Job 管理的后代。
        if unsafe { AssignProcessToJobObject(job.0.as_raw_handle().cast(), self.0.as_raw_handle().cast()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn threads(&self) -> io::Result<Self::Threads> {
        // SAFETY: 只读线程快照；无效句柄不会交给 OwnedHandle。
        let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: 成功的快照句柄有效且尚未转移所有权。
        let handle = unsafe { OwnedHandle::from_raw_handle(handle.cast()) };
        // SAFETY: C POD 结构允许全零初始化；next 在调用前设置缓冲区尺寸。
        let entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
        Ok(ThreadEntries {
            handle,
            entry,
            size: u32::try_from(std::mem::size_of::<THREADENTRY32>()).map_err(io::Error::other)?,
            first: true,
        })
    }

    fn open_thread(&self, thread_id: u32) -> io::Result<Self::Thread> {
        // SAFETY: 只对已过滤的目标线程请求恢复权限，且不继承句柄。
        let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, thread_id) };
        if thread.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: 成功的线程句柄有效且尚未转移所有权。
        Ok(unsafe { OwnedHandle::from_raw_handle(thread.cast()) })
    }

    fn resume(&self, thread: &Self::Thread) -> io::Result<()> {
        // SAFETY: 有效初始线程句柄，子进程已加入拥有的 Job。
        if unsafe { ResumeThread(thread.as_raw_handle().cast()) } == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

struct ThreadEntries {
    handle: OwnedHandle,
    entry: THREADENTRY32,
    size: u32,
    first: bool,
}

impl Iterator for ThreadEntries {
    type Item = (u32, u32);

    fn next(&mut self) -> Option<Self::Item> {
        self.entry.dwSize = self.size;
        let handle = self.handle.as_raw_handle().cast();
        let present = if std::mem::replace(&mut self.first, false) {
            // SAFETY: 有效初始快照句柄及配套线程信息缓冲区。
            unsafe { Thread32First(handle, &raw mut self.entry) }
        } else {
            // SAFETY: 有效快照句柄及重新设置尺寸的线程信息缓冲区。
            unsafe { Thread32Next(handle, &raw mut self.entry) }
        };
        (present != 0).then_some((self.entry.th32OwnerProcessID, self.entry.th32ThreadID))
    }
}

#[cfg(test)]
mod tests;
