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

pub(crate) struct Completion {
    task_id: i64,
    run_id: i64,
    started: i64,
    ended: i64,
    outcome: &'static str,
    code: Option<i32>,
}

impl Completion {
    fn unstarted(start: &Start, outcome: &'static str) -> Self {
        Self {
            task_id: start.task.id,
            run_id: start.run_id,
            started: start.started,
            ended: storage::now(),
            outcome,
            code: None,
        }
    }

    pub(crate) fn save(&self) {
        self.save_with_delay(thread::sleep);
    }

    fn save_with_delay(&self, mut delay: impl FnMut(Duration)) {
        let category = match self.outcome {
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
            if storage::finish(
                self.task_id,
                self.run_id,
                self.started,
                self.ended,
                self.outcome,
                self.code,
            )
            .is_ok()
            {
                return;
            }
            delay(Duration::from_millis(100));
        }
        tracing::error!(
            event = "scheduled_run_finish_failed",
            task_id = self.task_id,
            run_id = self.run_id,
            category = "database",
            elapsed_ms = self.ended.saturating_sub(self.started),
            "定时任务执行结果保存失败"
        );
    }
}

pub(crate) fn execute(start: Start, shutdown: &AtomicBool) {
    execute_with::<NativeProcess>(start, shutdown);
}

fn execute_with<P: Process>(start: Start, shutdown: &AtomicBool) {
    if shutdown.load(Ordering::Relaxed) {
        return Completion::unstarted(&start, "已停止").save();
    }
    let mut execution = match Execution::<P>::scheduled(start) {
        Ok(execution) => execution,
        Err(completed) => return completed.save(),
    };
    loop {
        if let Some(outcome) = execution.poll(shutdown.load(Ordering::Relaxed)) {
            if let (_, Some(completed)) = execution.finish(outcome) {
                completed.save();
            }
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

pub(crate) trait Process: Sized {
    type Stdout: Read + Send + 'static;
    type Stderr: Read + Send + 'static;

    fn spawn(command: &mut Command) -> Result<Self, Option<std::io::Error>>;
    #[cfg(windows)]
    fn attach(&mut self) -> Result<(), Option<std::io::Error>>;
    fn id(&self) -> u32;
    fn take_output(&mut self) -> (Option<Self::Stdout>, Option<Self::Stderr>);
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

pub(crate) struct NativeProcess {
    child: Child,
    #[cfg(windows)]
    job: Option<jchtools_file_core::process::ProcessTreeJob>,
}

impl Process for NativeProcess {
    type Stdout = std::process::ChildStdout;
    type Stderr = std::process::ChildStderr;

    fn spawn(command: &mut Command) -> Result<Self, Option<std::io::Error>> {
        #[cfg(windows)]
        let child = jchtools_file_core::process::spawn_suspended(command)
            .map_err(|error| error.downcast::<std::io::Error>().ok())?;
        #[cfg(not(windows))]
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

pub(crate) struct Execution<P = NativeProcess> {
    child: P,
    request_id: String,
    task_id: i64,
    output: Output,
    readers: [thread::JoinHandle<()>; 2],
    history: Option<History>,
    exit: Option<ExitStatus>,
    began: Instant,
    demand_limit: Duration,
    #[cfg(windows)]
    pub(crate) started: i64,
    stop_error_logged: bool,
}

impl<P: Process> Execution<P> {
    pub(crate) fn scheduled(start: Start) -> Result<Self, Completion> {
        match Self::launch(
            &start.task,
            start.prepare_directory,
            start.run_id,
            start.started,
        ) {
            Ok(mut execution) => {
                execution.link(start);
                Ok(execution)
            }
            Err(()) => Err(Completion::unstarted(&start, "失败")),
        }
    }

    #[cfg(windows)]
    pub(crate) fn on_demand() -> Option<Self> {
        let task = storage::refresh_task().ok()?;
        Self::launch(&task, true, 0, storage::now()).ok()
    }

    pub(crate) fn link(&mut self, start: Start) {
        let mut history = History::new(start);
        history.flush(&self.output);
        self.history = Some(history);
    }

    #[cfg(windows)]
    pub(crate) fn task_id(&self) -> Option<i64> {
        self.history.as_ref().map(|history| history.start.task.id)
    }

    #[cfg(windows)]
    pub(crate) fn task_name(&self) -> Option<&str> {
        self.history
            .as_ref()
            .map(|history| history.start.task.name.as_str())
    }

    fn launch(task: &Task, prepare_directory: bool, run_id: i64, started: i64) -> Result<Self, ()> {
        let began = Instant::now();
        let request_id = jchtools_foundation::logging::new_operation_id();
        tracing::info!(event = "scheduled_run_attempt_started", task_id = task.id, run_id, %request_id, attempt = 1, shell = %task.shell, working_directory = %task.working_directory, environment_override_count = task.environment.len(), timeout_seconds = ?task.timeout_seconds, "定时任务执行开始");
        #[cfg(not(windows))]
        let _ = started;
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
        let mut command = command(task, prepare_directory)
            .inspect_err(|category| fail(*category))
            .map_err(|_| ())?;
        jchtools_foundation::logging::child_environment(&command, &request_id);
        tracing::debug!(event = "scheduled_run_process_started", task_id = task.id, %request_id, run_id, attempt = 1, executable = %command.get_program().to_string_lossy(), working_directory = %task.working_directory, "开始创建定时任务进程");
        let mut child = P::spawn(&mut command).map_err(|error| {
            let cause = error.as_ref();
            tracing::error!(event = "scheduled_run_process_spawn_failed", task_id = task.id, %request_id, run_id, attempt = 1, error_kind = ?cause.map(std::io::Error::kind), error_code = cause.and_then(std::io::Error::raw_os_error), "创建定时任务进程失败");
            fail("spawn")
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
            })?;
        let (Some(stdout), Some(stderr)) = child.take_output() else {
            fail("output_pipe");
            let _ = child.kill();
            let _ = child.wait();
            return Err(());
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
        Ok(Self {
            child,
            request_id,
            task_id: task.id,
            output: Output { tail, failed },
            readers,
            history: None,
            exit: None,
            began,
            demand_limit: crate::REFRESH_LIMIT,
            #[cfg(windows)]
            started,
            stop_error_logged: false,
        })
    }

    /// 仅查询内核状态，不读写数据库，可在推进计划的事务中判定归属。
    pub(crate) fn active(&mut self) -> std::io::Result<bool> {
        if self.exit.is_none() {
            self.exit = self.child.try_wait().inspect_err(|error| {
                tracing::error!(event = "scheduled_run_process_wait_failed", task_id = self.task_id, request_id = %self.request_id, attempt = 1, peer_pid = self.child.id(), error_kind = ?error.kind(), error_code = error.raw_os_error(), "查询定时任务进程失败");
            })?;
        }
        #[cfg(windows)]
        let remaining = self.child.active_processes().inspect_err(|error| {
            tracing::error!(event = "scheduled_run_job_query_failed", task_id = self.task_id, request_id = %self.request_id, attempt = 1, peer_pid = self.child.id(), error_type = ?error.kind(), error_code = error.raw_os_error(), "无法查询定时任务进程组活动状态");
        })? != 0;
        #[cfg(not(windows))]
        let remaining = false;
        Ok(remaining || self.exit.is_none())
    }

    #[cfg(windows)]
    pub(crate) fn demand_active(&mut self) -> bool {
        self.began.elapsed() < self.demand_limit && self.active().unwrap_or(false)
    }

    // Some("") 表示命令自然结束；其他值是需要终止进程树的结果。
    pub(crate) fn poll(&mut self, cancel: bool) -> Option<&'static str> {
        match self.active() {
            Ok(false) => return Some(""),
            Err(_) => {
                tracing::error!(
                    event = "scheduled_run_wait_failed",
                    run_id = self.history.as_ref().map_or(0, |h| h.start.run_id),
                    category = "process",
                    "查询任务进程组失败"
                );
                return Some("失败");
            }
            Ok(true) => {}
        }
        if cancel {
            return Some("已停止");
        }
        let Some(history) = self.history.as_mut() else {
            return (self.began.elapsed() >= self.demand_limit).then_some("超时");
        };
        if history.last_flush.elapsed() >= Duration::from_millis(250) {
            history.flush(&self.output);
        }
        match storage::stop_requested(history.start.task.id, history.start.run_id) {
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

    pub(crate) fn finish(mut self, outcome: &'static str) -> (bool, Option<Completion>) {
        if !outcome.is_empty() {
            tracing::info!(event = "scheduled_run_stop_started", task_id = self.task_id, request_id = %self.request_id, attempt = 1, peer_pid = self.child.id(), outcome, elapsed_ms = jchtools_foundation::logging::elapsed_ms(self.began), "开始终止定时任务进程");
            #[cfg(windows)]
            if self.child.terminate().is_ok() {
                while self.child.active_processes().is_ok_and(|count| count != 0) {
                    thread::sleep(Duration::from_millis(20));
                }
            } else {
                // 终止调用失败时仍由关闭 Job 终止整个进程树。
                self.child.close_job();
            }
            #[cfg(not(windows))]
            if let Err(error) = self.child.kill() {
                tracing::warn!(event = "scheduled_run_stop_failed", task_id = self.task_id, request_id = %self.request_id, attempt = 1, peer_pid = self.child.id(), error_kind = ?error.kind(), error_code = error.raw_os_error(), "终止定时任务进程失败");
            }
            if self.exit.is_none() {
                self.exit = self.child.wait().ok();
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
        let completion = self.history.map(|mut history| {
            // 捕获线程已完成，落盘包括命令退出前的尾部。
            history.flush(&self.output);
            Completion {
                task_id: history.start.task.id,
                run_id: history.start.run_id,
                started: history.start.started,
                ended,
                outcome: if result == "成功"
                    && (history.writer.is_none() || self.output.failed.load(Ordering::Relaxed))
                {
                    "失败"
                } else {
                    result
                },
                code: self.exit.and_then(|value| value.code()),
            }
        });
        (result == "成功", completion)
    }
}

#[cfg(windows)]
fn system_cmd() -> Result<std::path::PathBuf, &'static str> {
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
) -> Result<std::path::PathBuf, &'static str> {
    use std::os::windows::ffi::OsStringExt;
    let mut buffer = [0_u16; 260];
    let len = query(&mut buffer);
    if len == 0 || len >= buffer.len() {
        return Err("system_directory");
    }
    Ok(std::path::PathBuf::from(std::ffi::OsString::from_wide(&buffer[..len])).join("cmd.exe"))
}

fn command(task: &Task, prepare_directory: bool) -> Result<Command, &'static str> {
    let is_cmd = task.shell.eq_ignore_ascii_case("cmd.exe");
    let script = task.command.as_str();
    let fixed = script.trim().eq_ignore_ascii_case(storage::REFRESH_COMMAND);
    let safe_lookup = fixed && prepare_directory && task.environment.is_empty();
    #[cfg(windows)]
    let mut command = if is_cmd && safe_lookup {
        Command::new(system_cmd()?)
    } else {
        Command::new(&task.shell)
    };
    #[cfg(not(windows))]
    let mut command = Command::new(&task.shell);
    if is_cmd {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.args(["/D", "/S", "/C"]);
            // cmd 采用自身的引号规则，保留用户的完整命令。
            command.raw_arg(format!("\"{script}\""));
        }
        #[cfg(not(windows))]
        command.args(["/D", "/S", "/C", script]);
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
    if prepare_directory {
        std::fs::create_dir_all(&task.working_directory).map_err(|_| "directory")?;
        // 避免从可写的临时工作目录解析同名程序。
        command.env("NoDefaultCurrentDirectoryInExePath", "1");
    }
    if safe_lookup {
        let path = jchtools_foundation::logging::environment_var("PATH").unwrap_or_default();
        let trusted =
            std::env::join_paths(std::env::split_paths(&path).filter(|dir| dir.is_absolute()))
                .map_err(|_| "search_path")?;
        command.env("PATH", trusted);
    }
    if !task.working_directory.is_empty() {
        command.current_dir(&task.working_directory);
    }
    command
        .envs(&task.environment)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok(command)
}

#[cfg(test)]
pub(crate) mod tests;
