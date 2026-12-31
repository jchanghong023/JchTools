use crate::{
    storage::{self, Start},
    Task,
};
use std::collections::VecDeque;
use std::io::Read;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

const LOG_LIMIT: usize = 1_000_000;

#[derive(Default)]
struct Tail {
    chunks: VecDeque<(bool, Vec<u8>, usize)>,
    spare: Vec<Vec<u8>>,
    len: usize,
    truncated: bool,
    version: u64,
}

impl Tail {
    fn append(&mut self, stderr: bool, data: &[u8]) {
        if let Some((_, bytes, _)) = self
            .chunks
            .back_mut()
            .filter(|(channel, bytes, _)| *channel == stderr && bytes.len() + data.len() <= 8192)
        {
            bytes.extend_from_slice(data);
        } else {
            let mut chunk = self.spare.pop().unwrap_or_default();
            chunk.clear();
            chunk.extend_from_slice(data);
            self.chunks.push_back((stderr, chunk, 0));
        }
        self.len += data.len();
        self.version = self.version.wrapping_add(1);
        while self.len > LOG_LIMIT {
            let excess = self.len - LOG_LIMIT;
            if let Some((_, first, offset)) = self.chunks.front_mut() {
                let available = first.len() - *offset;
                if available <= excess {
                    self.len -= available;
                    if let Some((_, chunk, _)) = self.chunks.pop_front() {
                        if self.spare.len() < 2 {
                            self.spare.push(chunk);
                        }
                    }
                } else {
                    *offset += excess;
                    self.len -= excess;
                }
                self.truncated = true;
            }
        }
    }

    fn snapshot(&self, stdout: &mut Vec<u8>, stderr: &mut Vec<u8>) {
        stdout.clear();
        stderr.clear();
        for (is_stderr, bytes, offset) in &self.chunks {
            if *is_stderr {
                stderr.extend_from_slice(&bytes[*offset..]);
            } else {
                stdout.extend_from_slice(&bytes[*offset..]);
            }
        }
    }
}

fn capture<R: Read + Send + 'static>(
    mut reader: R,
    stderr: bool,
    run_id: i64,
    tail: Arc<Mutex<Tail>>,
    failed: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut buffer = [0_u8; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    let mut output = tail
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    output.append(stderr, &buffer[..count]);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => {
                    tracing::warn!(
                        event = "scheduled_capture_failed",
                        run_id,
                        category = "io",
                        stream = if stderr { "stderr" } else { "stdout" },
                        "读取任务输出失败"
                    );
                    failed.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
    })
}

struct Output {
    tail: Arc<Mutex<Tail>>,
    failed: Arc<AtomicBool>,
}

struct History {
    start: Start,
    writer: Option<storage::LogWriter>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    saved_version: Option<u64>,
    last_flush: Instant,
}

impl History {
    fn new(start: Start) -> Self {
        tracing::info!(
            event = "scheduled_run_started",
            task_id = start.task.id,
            run_id = start.run_id,
            category = "start",
            elapsed_ms = storage::now().saturating_sub(start.started),
            "定时任务开始执行"
        );
        let writer = storage::LogWriter::new(start.run_id).ok();
        if writer.is_none() {
            tracing::warn!(
                event = "scheduled_log_open_failed",
                task_id = start.task.id,
                run_id = start.run_id,
                category = "storage",
                "创建任务日志失败"
            );
        }
        Self {
            start,
            writer,
            stdout: Vec::new(),
            stderr: Vec::new(),
            saved_version: None,
            last_flush: Instant::now(),
        }
    }

    fn flush(&mut self, output: &Output) {
        self.last_flush = Instant::now();
        let Some(writer) = self.writer.as_mut() else {
            return;
        };
        let (version, truncated) = {
            let tail = output
                .tail
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.saved_version == Some(tail.version) {
                return;
            }
            tail.snapshot(&mut self.stdout, &mut self.stderr);
            (tail.version, tail.truncated)
        };
        if writer.write(&self.stdout, &self.stderr, truncated).is_ok() {
            self.saved_version = Some(version);
        } else {
            tracing::warn!(
                event = "scheduled_log_write_failed",
                run_id = self.start.run_id,
                category = "storage",
                "保存任务日志失败"
            );
            output.failed.store(true, Ordering::Relaxed);
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Completion {
    task_id: i64,
    run_id: i64,
    started: i64,
    ended: i64,
    outcome: std::borrow::Cow<'static, str>,
    code: Option<i32>,
    launch_failure: Option<String>,
}

impl Completion {
    fn unstarted(start: &Start, outcome: &'static str) -> Self {
        Self {
            task_id: start.task.id,
            run_id: start.run_id,
            started: start.started,
            ended: storage::now(),
            outcome: outcome.into(),
            code: None,
            launch_failure: None,
        }
    }

    fn launch_failed(start: &Start, step: &str, error: Option<&std::io::Error>) -> Self {
        let mut result = Self::unstarted(start, "失败");
        let mut detail = format!("无法{step}");
        if let Some(error) = error {
            use std::fmt::Write as _;
            if let Some(code) = error.raw_os_error() {
                let _ = write!(detail, "（系统错误码 {code}）");
            } else {
                let _ = write!(detail, "（{}）", error.kind());
            }
        }
        result.launch_failure = Some(detail);
        result
    }

    fn save(&self) -> bool {
        self.save_with_delay(thread::sleep)
    }

    pub(crate) fn persist(&self) -> Result<(), String> {
        self.persist_in(&mut storage::open_poll()?)
    }

    fn persist_in(&self, db: &mut rusqlite::Connection) -> Result<(), String> {
        storage::finish_with(
            db,
            self.task_id,
            self.run_id,
            self.started..self.ended,
            &self.outcome,
            self.code,
            self.launch_failure.as_deref(),
        )
    }

    #[cfg(windows)]
    pub(crate) fn pending_label(&self) -> String {
        format!("定时任务 #{}（执行 #{}，结果待保存）", self.task_id, self.run_id)
    }

    pub(crate) fn restore(&self, db: &mut rusqlite::Connection) -> Result<(), String> {
        // 上次补写提交后可能尚未来得及移除文件。已结束或已删除的执行不能覆盖。
        let unfinished: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE id=?1 AND task_id=?2 AND started=?3
             AND ended IS NULL AND status='运行中')",
            [self.run_id, self.task_id, self.started],
            |row| row.get(0),
        ).map_err(|_| "无法核对待补执行记录")?;
        if unfinished {
            self.persist_in(db)?;
        }
        Ok(())
    }

    fn save_with_delay(&self, mut delay: impl FnMut(Duration)) -> bool {
        let category = match self.outcome.as_ref() {
            "成功" => "success",
            "超时" => "timeout",
            "已停止" => "stopped",
            _ => "failure",
        };
        tracing::info!(
            event = "scheduled_run_finished",
            task_id = self.task_id,
            run_id = self.run_id,
            category,
            elapsed_ms = self.ended.saturating_sub(self.started),
            "定时任务执行结束"
        );
        // 执行已回收，单独完成持久化，避免等待数据库时阻塞其他执行。
        for _ in 0..20 {
            if self.persist().is_ok() {
                return true;
            }
            delay(Duration::from_millis(100));
        }
        tracing::error!(
            event = "scheduled_run_finish_failed",
            task_id = self.task_id,
            run_id = self.run_id,
            category = "database",
            elapsed_ms = self.ended.saturating_sub(self.started),
            "定时任务执行结果暂未保存，将在后台继续重试"
        );
        false
    }
}

pub(crate) fn execute(start: Start, shutdown: &AtomicBool) -> Option<Completion> {
    execute_with::<NativeProcess>(start, shutdown)
}

fn execute_with<P: Process>(start: Start, shutdown: &AtomicBool) -> Option<Completion> {
    let completion = if shutdown.load(Ordering::Relaxed) {
        Completion::unstarted(&start, "已停止")
    } else {
        match Execution::<P>::scheduled(start, shutdown) {
            Ok(mut execution) => loop {
                if let Some(outcome) = execution.poll(shutdown.load(Ordering::Relaxed)) {
                    break execution.finish(outcome);
                }
                thread::sleep(Duration::from_millis(50));
            },
            Err(completed) => completed,
        }
    };
    (!completion.save()).then_some(completion)
}

trait Process: Sized {
    type Stdout: Read + Send + 'static;
    type Stderr: Read + Send + 'static;

    fn spawn(command: &mut Command) -> Result<Self, Option<std::io::Error>>;
    #[cfg(windows)]
    fn attach(&mut self) -> Result<(), Option<std::io::Error>>;
    fn id(&self) -> u32;
    fn take_output(&mut self) -> (Option<Self::Stdout>, Option<Self::Stderr>);
    #[cfg(not(windows))]
    fn kill(&mut self) -> std::io::Result<()>;
    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>>;
    fn wait(&mut self) -> std::io::Result<ExitStatus>;
    #[cfg(windows)]
    fn active_processes(&self) -> std::io::Result<u32>;
    #[cfg(windows)]
    fn terminate(&self) -> std::io::Result<()>;
    #[cfg(windows)]
    fn close_job(&mut self);
}

struct NativeProcess {
    child: Child,
    #[cfg(windows)]
    job: Option<jchtools_file_core::process::ProcessTreeJob>,
}

impl Process for NativeProcess {
    type Stdout = std::process::ChildStdout;
    type Stderr = std::process::ChildStderr;

    fn spawn(command: &mut Command) -> Result<Self, Option<std::io::Error>> {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};
            // 暂停创建直到挂入 Job；保留原始 OS 错误以便安全报告错误码。
            command.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
        }
        let child = command.spawn().map_err(Some)?;
        Ok(Self {
            child,
            #[cfg(windows)]
            job: None,
        })
    }

    #[cfg(windows)]
    fn attach(&mut self) -> Result<(), Option<std::io::Error>> {
        self.job = Some(
            jchtools_file_core::process::attach_job_or_reap(&mut self.child, false)
                .map_err(|error| error.downcast::<std::io::Error>().ok())?,
        );
        Ok(())
    }

    fn id(&self) -> u32 {
        self.child.id()
    }

    fn take_output(&mut self) -> (Option<Self::Stdout>, Option<Self::Stderr>) {
        (self.child.stdout.take(), self.child.stderr.take())
    }

    #[cfg(not(windows))]
    fn kill(&mut self) -> std::io::Result<()> {
        self.child.kill()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    fn wait(&mut self) -> std::io::Result<ExitStatus> {
        self.child.wait()
    }

    #[cfg(windows)]
    fn active_processes(&self) -> std::io::Result<u32> {
        self.job
            .as_ref()
            .map_or(Ok(0), |job| job.active_processes())
    }

    #[cfg(windows)]
    fn terminate(&self) -> std::io::Result<()> {
        self.job.as_ref().map_or(Ok(()), |job| job.terminate())
    }

    #[cfg(windows)]
    fn close_job(&mut self) {
        drop(self.job.take());
    }
}

struct ProcessFailure {
    step: &'static str,
    error: std::io::Error,
}

impl ProcessFailure {
    fn new(step: &'static str, error: std::io::Error) -> Self {
        Self { step, error }
    }

    #[cfg(windows)]
    fn refresh_message(&self) -> String {
        refresh_error(self.step, Some(&self.error))
    }
}

fn process_active(
    child: &mut impl Process,
    exit: &mut Option<ExitStatus>,
) -> Result<bool, ProcessFailure> {
    if exit.is_none() {
        *exit = child
            .try_wait()
            .map_err(|error| ProcessFailure::new("查询进程退出状态", error))?;
    }
    #[cfg(windows)]
    if child
        .active_processes()
        .map_err(|error| ProcessFailure::new("查询进程组活动状态", error))?
        != 0
    {
        return Ok(true);
    }
    Ok(exit.is_none())
}

fn stop_process(
    child: &mut impl Process,
    exit: &mut Option<ExitStatus>,
) -> Result<(), ProcessFailure> {
    #[cfg(windows)]
    let stopped = child
        .terminate()
        .map_err(|error| ProcessFailure::new("终止进程组", error))
        .and_then(|()| loop {
            match child.active_processes() {
                Ok(0) => break Ok(()),
                Ok(_) => thread::sleep(Duration::from_millis(20)),
                Err(error) => break Err(ProcessFailure::new("确认进程组退出", error)),
            }
        });
    #[cfg(windows)]
    if stopped.is_err() {
        // 终止或查询失败时，由关闭 Job 终止整个进程树。
        child.close_job();
    }
    #[cfg(not(windows))]
    let stopped = child
        .kill()
        .map_err(|error| ProcessFailure::new("终止进程", error));
    let reaped = if exit.is_none() {
        child
            .wait()
            .map(|status| *exit = Some(status))
            .map_err(|error| ProcessFailure::new("回收进程", error))
    } else {
        Ok(())
    };
    stopped.and(reaped)
}

struct Execution<P> {
    db: storage::PollDb,
    child: P,
    request_id: String,
    task_id: i64,
    output: Output,
    readers: [thread::JoinHandle<()>; 2],
    history: History,
    exit: Option<ExitStatus>,
    began: Instant,
    stop_error_logged: bool,
}

impl<P: Process> Execution<P> {
    fn scheduled(start: Start, shutdown: &AtomicBool) -> Result<Self, Completion> {
        let task = &start.task;
        let run_id = start.run_id;
        let began = Instant::now();
        let request_id = jchtools_foundation::logging::new_operation_id();
        tracing::info!(event = "scheduled_run_attempt_started", task_id = task.id, run_id, %request_id, attempt = 1, shell = %task.shell, working_directory = %task.working_directory, environment_override_count = task.environment.len(), timeout_seconds = ?task.timeout_seconds, "定时任务执行开始");
        let fail = |category| {
            tracing::error!(
                event = "scheduled_run_launch_failed",
                task_id = task.id,
                run_id,
                %request_id,
                attempt = 1,
                category,
                "定时任务启动失败"
            );
        };
        let mut command = command(task);
        if let Some(directory) = &start.inherited_directory {
            command.current_dir(directory);
        } else if task.working_directory.is_empty() {
            fail("working_directory");
            return Err(Completion::launch_failed(&start, "确定后台工作目录", None));
        }
        jchtools_foundation::logging::child_environment(&command, &request_id);
        tracing::debug!(event = "scheduled_run_process_started", task_id = task.id, %request_id, run_id, attempt = 1, executable = %command.get_program().to_string_lossy(), working_directory = %task.working_directory, "开始创建定时任务进程");
        let (db, child) = storage::PollDb::launch(task.id, run_id, || {
            (!shutdown.load(Ordering::Relaxed)).then(|| P::spawn(&mut command))
        })
        .map_err(|reason| {
            tracing::error!(event = "scheduled_launch_check_failed", task_id = task.id, run_id,
                %request_id, %reason, "无法确认停止状态，拒绝启动命令");
            Completion::launch_failed(&start, "确认停止状态", None)
        })?;
        let Some(child) = child else {
            tracing::info!(event = "scheduled_launch_cancelled", task_id = task.id, run_id,
                %request_id, "本次执行已停止，未创建进程");
            return Err(Completion::unstarted(&start, "已停止"));
        };
        let mut child = child.map_err(|error| {
            let cause = error.as_ref();
            tracing::error!(event = "scheduled_run_process_spawn_failed", task_id = task.id, %request_id, run_id, attempt = 1, error_kind = ?cause.map(std::io::Error::kind), error_code = cause.and_then(std::io::Error::raw_os_error), "创建定时任务进程失败");
            fail("spawn");
            Completion::launch_failed(&start, "创建进程，请检查工作目录和命令解释器", cause)
        })?;
        tracing::debug!(
            event = "scheduled_run_process_spawned",
            task_id = task.id,
            %request_id,
            run_id,
            attempt = 1,
            peer_pid = child.id(),
            "定时任务进程已创建"
        );
        #[cfg(windows)]
        let peer_pid = child.id();
        #[cfg(windows)]
        child.attach().map_err(|error| {
                let cause = error.as_ref();
                tracing::error!(event = "scheduled_run_job_attach_failed", task_id = task.id, %request_id, run_id, attempt = 1, peer_pid, error_type = ?cause.map(std::io::Error::kind), error_code = cause.and_then(std::io::Error::raw_os_error), "无法限制定时任务进程组");
                fail("job");
                Completion::launch_failed(&start, "初始化任务进程组", cause)
            })?;
        let (Some(stdout), Some(stderr)) = child.take_output() else {
            fail("output_pipe");
            let _ = stop_process(&mut child, &mut None);
            return Err(Completion::launch_failed(&start, "获取任务输出管道", None));
        };
        let tail = Arc::new(Mutex::new(Tail::default()));
        let failed = Arc::new(AtomicBool::new(false));
        let readers = [
            capture(
                stdout,
                false,
                run_id,
                Arc::clone(&tail),
                Arc::clone(&failed),
            ),
            capture(stderr, true, run_id, Arc::clone(&tail), Arc::clone(&failed)),
        ];
        let task_id = task.id;
        let output = Output { tail, failed };
        let mut history = History::new(start);
        history.flush(&output);
        Ok(Self {
            db,
            child,
            request_id,
            task_id,
            output,
            readers,
            history,
            exit: None,
            began,
            stop_error_logged: false,
        })
    }

    // Some("") 表示命令自然结束；其他值是需要终止进程树的结果。
    fn poll(&mut self, cancel: bool) -> Option<&'static str> {
        match process_active(&mut self.child, &mut self.exit) {
            Ok(false) => return Some(""),
            Err(failure) => {
                tracing::error!(
                    event = "scheduled_run_wait_failed",
                    task_id = self.task_id,
                    request_id = %self.request_id,
                    peer_pid = self.child.id(),
                    run_id = self.history.start.run_id,
                    category = "process",
                    step = failure.step,
                    error_kind = ?failure.error.kind(),
                    error_code = failure.error.raw_os_error(),
                    "查询任务进程组失败"
                );
                return Some("失败");
            }
            Ok(true) => {}
        }
        if cancel {
            return Some("已停止");
        }
        let history = &mut self.history;
        if history.last_flush.elapsed() >= Duration::from_millis(250) {
            history.flush(&self.output);
        }
        match self.db.stop_requested(history.start.task.id, history.start.run_id) {
            Ok(true) => return Some("已停止"),
            Ok(false) => self.stop_error_logged = false,
            Err(_) if !self.stop_error_logged => {
                tracing::warn!(
                    event = "scheduled_stop_query_failed",
                    run_id = history.start.run_id,
                    category = "database",
                    "读取停止请求失败"
                );
                self.stop_error_logged = true;
            }
            Err(_) => {}
        }
        history
            .start
            .task
            .timeout_seconds
            .filter(|seconds| self.began.elapsed() >= Duration::from_secs(*seconds))
            .map(|_| "超时")
    }

    fn finish(mut self, outcome: &'static str) -> Completion {
        if !outcome.is_empty() {
            tracing::info!(event = "scheduled_run_stop_started", task_id = self.task_id, request_id = %self.request_id, attempt = 1, peer_pid = self.child.id(), outcome, elapsed_ms = jchtools_foundation::logging::elapsed_ms(self.began), "开始终止定时任务进程");
            if let Err(failure) = stop_process(&mut self.child, &mut self.exit) {
                tracing::warn!(event = "scheduled_run_stop_failed", task_id = self.task_id, request_id = %self.request_id, attempt = 1, peer_pid = self.child.id(), step = failure.step, error_kind = ?failure.error.kind(), error_code = failure.error.raw_os_error(), "终止定时任务进程失败");
            }
        }
        let ended = storage::now();
        for reader in self.readers {
            if reader.join().is_err() {
                self.output.failed.store(true, Ordering::Relaxed);
            }
        }
        let result = if !outcome.is_empty() {
            outcome
        } else if !self.exit.is_some_and(|value| value.success()) {
            "失败"
        } else {
            "成功"
        };
        tracing::info!(event = "scheduled_run_process_finished", task_id = self.task_id, request_id = %self.request_id, attempt = 1, peer_pid = self.child.id(), exit_code = ?self.exit.and_then(|status| status.code()), outcome = result, elapsed_ms = jchtools_foundation::logging::elapsed_ms(self.began), "定时任务进程结束");
        // 捕获线程已完成，落盘包括命令退出前的尾部。
        self.history.flush(&self.output);
        Completion {
            task_id: self.history.start.task.id,
            run_id: self.history.start.run_id,
            started: self.history.start.started,
            ended,
            outcome: if result == "成功"
                && (self.history.writer.is_none() || self.output.failed.load(Ordering::Relaxed))
            {
                "失败"
            } else {
                result
            }.into(),
            code: self.exit.and_then(|value| value.code()),
            launch_failure: None,
        }
    }
}

#[cfg(windows)]
const REFRESH_COMMAND: &str = "codeagent -p hello";

#[cfg(windows)]
const REFRESH_LIMIT: Duration = Duration::from_secs(60);

#[cfg(windows)]
pub(crate) fn refresh_codeagent(cancel: &dyn Fn() -> bool) -> Result<(), String> {
    refresh_at::<NativeProcess>(&std::env::temp_dir(), cancel)
}

#[cfg(windows)]
fn refresh_at<P: Process>(
    temp: &std::path::Path,
    cancel: &dyn Fn() -> bool,
) -> Result<(), String> {
    let directory = temp.join("JchTools").join("codeagent-refresh");
    let started = Instant::now();
    tracing::info!(event = "codeagent_test_requested", directory = %directory.display(),
        timeout_seconds = REFRESH_LIMIT.as_secs(), command = REFRESH_COMMAND, "请求执行 CodeAgent 业务测试");
    let result = refresh_with::<P>(&directory, REFRESH_LIMIT, cancel);
    let elapsed_ms = jchtools_foundation::logging::elapsed_ms(started);
    match &result {
        Ok(()) => tracing::info!(event = "codeagent_test_succeeded", exit_code = 0, elapsed_ms,
            "业务测试成功，允许同步凭证"),
        Err(reason) => tracing::warn!(event = "codeagent_test_failed", %reason, elapsed_ms,
            "业务测试失败，跳过凭证同步"),
    }
    result
}

#[cfg(windows)]
fn refresh_error(step: &str, error: Option<&std::io::Error>) -> String {
    let mut message = format!("CodeAgent 刷新失败：无法{step}");
    if let Some(error) = error {
        use std::fmt::Write;
        if let Some(code) = error.raw_os_error() {
            let _ = write!(message, "（系统错误码 {code}）");
        } else {
            let _ = write!(message, "（{}）", error.kind());
        }
    }
    message
}

#[cfg(windows)]
fn refresh_with<P: Process>(
    directory: &std::path::Path,
    limit: Duration,
    cancel: &dyn Fn() -> bool,
) -> Result<(), String> {
    refresh_with_clock::<P>(directory, limit, cancel, |began| began.elapsed())
}

#[cfg(windows)]
fn refresh_with_clock<P: Process>(
    directory: &std::path::Path,
    limit: Duration,
    cancel: &dyn Fn() -> bool,
    elapsed: impl Fn(Instant) -> Duration,
) -> Result<(), String> {
    let path = jchtools_foundation::logging::environment_var("PATH").unwrap_or_default();
    let mut command = refresh_command(directory, &path)?;
    if cancel() {
        return Err("CodeAgent 刷新已取消".into());
    }
    let began = Instant::now();
    let mut child = P::spawn(&mut command)
        .map_err(|error| refresh_error("创建刷新进程", error.as_ref()))?;
    tracing::info!(event = "codeagent_test_spawned", peer_pid = child.id(),
        shell = ?command.get_program(), "已创建业务测试进程，准备挂接进程组");
    child
        .attach()
        .map_err(|error| refresh_error("挂接进程组或恢复刷新进程", error.as_ref()))?;
    let mut exit = None;
    let timeout = || format!("CodeAgent 刷新超时：命令在 {} 秒内未结束", limit.as_secs());
    let failure = loop {
        if cancel() {
            break "CodeAgent 刷新已取消".into();
        }
        if elapsed(began) >= limit {
            break timeout();
        }
        match process_active(&mut child, &mut exit) {
            Ok(false) => {
                if elapsed(began) >= limit {
                    break timeout();
                }
                return match exit.and_then(|status| status.code()) {
                    Some(0) => Ok(()),
                    Some(9009) => Err("命令解释器找不到命令（退出码 9009），请检查 CodeAgent 安装和 PATH".into()),
                    Some(code) => Err(format!(
                        "CodeAgent 刷新失败：命令执行未成功（退出码 {code}）"
                    )),
                    None => Err("CodeAgent 刷新失败：未取得命令退出码".into()),
                };
            }
            Err(failure) => break failure.refresh_message(),
            Ok(true) => {}
        }
        thread::sleep(Duration::from_millis(50));
    };
    let peer_pid = child.id();
    tracing::warn!(
        event = "codeagent_test_stop_requested",
        peer_pid,
        reason = %failure,
        "业务测试未完成，终止关联进程组"
    );
    match stop_process(&mut child, &mut exit) {
        Ok(()) => {
            tracing::info!(event = "codeagent_test_stopped", peer_pid, "已回收业务测试进程组");
            Err(failure)
        }
        Err(cleanup) => {
            tracing::warn!(
                event = "codeagent_test_cleanup_failed",
                peer_pid,
                stage = cleanup.step,
                error_kind = ?cleanup.error.kind(),
                error_code = cleanup.error.raw_os_error(),
                "业务测试进程组清理失败"
            );
            Err(format!("{failure}；{}", cleanup.refresh_message()))
        }
    }
}

#[cfg(windows)]
fn refresh_command(directory: &std::path::Path, path: &std::ffi::OsStr) -> Result<Command, String> {
    let shell = system_cmd()?;
    let mut command = Command::new(&shell);
    let mut trusted = std::env::join_paths(std::env::split_paths(path).filter(|dir| dir.is_absolute()))
        .map_err(|_| refresh_error("配置命令搜索路径", None))?;
    // 空 PATH 在 Windows 会被解释为一个空路径项，不允许回到当前目录查找命令。
    if trusted.is_empty() {
        trusted = shell.parent().ok_or("找不到系统命令解释器目录")?.as_os_str().to_owned();
    }
    std::fs::create_dir_all(directory)
        .map_err(|error| refresh_error("创建刷新工作目录", Some(&error)))?;
    cmd_args(&mut command, REFRESH_COMMAND);
    command
        .current_dir(directory)
        .env("NoDefaultCurrentDirectoryInExePath", "1")
        .env("PATH", trusted)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(command)
}

#[cfg(windows)]
fn system_cmd() -> Result<std::path::PathBuf, String> {
    system_cmd_from(|buffer| {
        // SAFETY: 缓冲区可写，长度以 UTF-16 代码单元计。
        unsafe {
            windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW(
                buffer.as_mut_ptr(),
                260,
            ) as usize
        }
    })
}

#[cfg(windows)]
fn system_cmd_from(
    query: impl FnOnce(&mut [u16; 260]) -> usize,
) -> Result<std::path::PathBuf, String> {
    use std::os::windows::ffi::OsStringExt;
    let mut buffer = [0_u16; 260];
    let len = query(&mut buffer);
    if len == 0 {
        return Err(refresh_error(
            "读取系统命令解释器目录",
            Some(&std::io::Error::last_os_error()),
        ));
    }
    if len >= buffer.len() {
        return Err("CodeAgent 刷新失败：系统命令解释器目录过长".into());
    }
    Ok(std::path::PathBuf::from(std::ffi::OsString::from_wide(&buffer[..len])).join("cmd.exe"))
}

fn cmd_args(command: &mut Command, script: &str) {
    command.args(["/D", "/S", "/C"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // cmd 采用自身的引号规则，保留完整命令。
        command.raw_arg(format!("\"{script}\""));
    }
    #[cfg(not(windows))]
    command.arg(script);
}

fn command(task: &Task) -> Command {
    let script = task.command.as_str();
    let mut command = Command::new(&task.shell);
    if task.shell.eq_ignore_ascii_case("cmd.exe") {
        cmd_args(&mut command, script);
    } else {
        let script = format!(
            "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); $OutputEncoding = [Console]::OutputEncoding; {script}"
        );
        command.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &script,
        ]);
    }
    if !task.working_directory.is_empty() {
        command.current_dir(&task.working_directory);
    }
    command
        .envs(&task.environment)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

#[cfg(test)]
mod tests;
