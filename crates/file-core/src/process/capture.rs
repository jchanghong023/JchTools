#[cfg(windows)]
use super::job::attach_job_or_reap;
use super::pipe::executable_kind;
use crate::control::Control;
use anyhow::{bail, Result};
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::{sync::mpsc, thread};
use std::time::{Duration, Instant};

/// 单流捕获上限：nettest/proxy 等调用方的正常输出很小；
/// 超过上限说明输出异常膨胀，截断保存并标记 truncated，避免内存无界增长。
pub(crate) const MAX_CAPTURE_BYTES: usize = 8 * 1024 * 1024;

/// 捕获到的子进程输出（只读查询用；无 shell）。
#[derive(Debug)]
pub struct CapturedOutput {
    pub status: std::process::ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// stdout 是否因超过捕获上限 `MAX_CAPTURE_BYTES` 被截断
    pub stdout_truncated: bool,
    /// stderr 是否因超过捕获上限 `MAX_CAPTURE_BYTES` 被截断
    pub stderr_truncated: bool,
}

impl CapturedOutput {
    /// 任一流超过捕获上限被截断时返回提示。截断的输出不完整，调用方不得把它
    /// 当完整结果解析（否则进程/端口列表会静默缺项），应报错或并入备注。
    pub fn truncation_note(&self) -> Option<String> {
        capture_truncation_note(self.stdout_truncated, self.stderr_truncated)
    }
}

/// 截断提示的纯逻辑：任一流被截断即输出不完整，调用方不得当完整结果解析。
pub(super) fn capture_truncation_note(
    stdout_truncated: bool,
    stderr_truncated: bool,
) -> Option<String> {
    let which = match (stdout_truncated, stderr_truncated) {
        (true, true) => "stdout 与 stderr",
        (true, false) => "stdout",
        (false, true) => "stderr",
        _ => return None,
    };
    Some(format!(
        "子进程{which}输出不完整（超过捕获上限被截断，或子进程退出后管道未能排空、读取超时被放弃）"
    ))
}

/// 外部进程边界的退出状态：真实子进程用 `ExitStatus`，UT 替身用内存状态，
/// 核心流程只依赖成功与否和退出码，不直接构造 `ExitStatus`。
pub(super) trait ChildStatus {
    fn is_success(&self) -> bool;
    fn exit_code(&self) -> Option<i32>;
}

impl ChildStatus for std::process::ExitStatus {
    fn is_success(&self) -> bool {
        std::process::ExitStatus::success(self)
    }
    fn exit_code(&self) -> Option<i32> {
        std::process::ExitStatus::code(self)
    }
}

/// 捕获与流式处理共用的子进程操作。具体管道类型由实现决定。
pub(super) trait ChildProcess {
    type Status: ChildStatus;
    type Stdout: Read + Send + 'static;
    type Stderr: Read + Send + 'static;
    type Stdin: Write + Send + 'static;

    fn id(&self) -> u32;
    fn kill(&mut self) -> std::io::Result<()>;
    fn wait(&mut self) -> std::io::Result<Self::Status>;
    fn try_wait(&mut self) -> std::io::Result<Option<Self::Status>>;
    fn take_stdout(&mut self) -> Option<Self::Stdout>;
    fn take_stderr(&mut self) -> Option<Self::Stderr>;
    fn take_stdin(&mut self) -> Option<Self::Stdin>;
}

impl ChildProcess for Child {
    type Status = std::process::ExitStatus;
    type Stdout = std::process::ChildStdout;
    type Stderr = std::process::ChildStderr;
    type Stdin = std::process::ChildStdin;

    fn id(&self) -> u32 {
        self.id()
    }
    fn kill(&mut self) -> std::io::Result<()> {
        self.kill()
    }
    fn wait(&mut self) -> std::io::Result<Self::Status> {
        self.wait()
    }
    fn try_wait(&mut self) -> std::io::Result<Option<Self::Status>> {
        self.try_wait()
    }
    fn take_stdout(&mut self) -> Option<Self::Stdout> {
        self.stdout.take()
    }
    fn take_stderr(&mut self) -> Option<Self::Stderr> {
        self.stderr.take()
    }
    fn take_stdin(&mut self) -> Option<Self::Stdin> {
        self.stdin.take()
    }
}

/// 非 Windows 生产路径的占位进程树守卫：`drop` 无系统副作用，仅保证
/// “恢复执行前加入、终态回收前释放”的时序在所有平台一致。Windows 真实守卫
/// 是 kill-on-close Job，UT 替身用自有守卫记录释放事件。
#[cfg(not(windows))]
pub(super) struct NoopTreeGuard;

/// 核心捕获结果：与 [`CapturedOutput`] 字段相同，仅退出状态泛型化以便替身驱动。
#[derive(Debug)]
pub(super) struct CapturedCore<S> {
    pub(super) status: S,
    pub(super) stdout: Vec<u8>,
    pub(super) stderr: Vec<u8>,
    pub(super) stdout_truncated: bool,
    pub(super) stderr_truncated: bool,
}

impl From<CapturedCore<std::process::ExitStatus>> for CapturedOutput {
    fn from(core: CapturedCore<std::process::ExitStatus>) -> Self {
        Self {
            status: core.status,
            stdout: core.stdout,
            stderr: core.stderr,
            stdout_truncated: core.stdout_truncated,
            stderr_truncated: core.stderr_truncated,
        }
    }
}

type CaptureReport<'a> = &'a mut dyn FnMut(bool, &[u8]);
type CaptureChunk = (bool, Vec<u8>);

/// The process could not be started, rather than reporting an unsuccessful exit.
#[derive(Debug)]
pub struct SpawnFailure(String);

impl std::fmt::Display for SpawnFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SpawnFailure {}

/// 捕获核心的一次调用规格：生产路径填 [`PIPE_DRAIN_GRACE`]，UT 填短宽限。
pub(super) struct CaptureSpec<'a> {
    pub(super) stdin_data: Option<&'a [u8]>,
    pub(super) timeout: Option<Duration>,
    pub(super) cancel: Option<&'a CancelSource<'a>>,
    pub(super) capture_limit: usize,
    pub(super) reject_truncation: bool,
    pub(super) drain_grace: Duration,
    pub(super) report: Option<CaptureReport<'a>>,
}

/// 子进程退出后等待管道读线程收尾的宽限：正常情况下进程退出管道随即 EOF，读线程几乎立刻结束；
/// 孙进程继承管道写端时 EOF 永不到来，若无上限的 join 会把"宿主总超时"承诺变成永久阻塞。
pub(crate) const PIPE_DRAIN_GRACE: Duration = Duration::from_secs(2);

/// 限时回收线程：超限后放弃（JoinHandle 落地即 detach，读线程仍在排空管道并会在
/// 写端全部关闭后自行退出），返回 None。仅用于子进程已退出/被回收之后的收尾。
pub fn join_with_deadline<T>(handle: thread::JoinHandle<T>, limit: Duration) -> Option<T> {
    let deadline = Instant::now() + limit;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            tracing::warn!(
                component = "process",
                event = "thread_drain_abandoned",
                stage = "join",
                timeout_ms = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX),
                "子进程收尾线程超时，保留原有分离策略"
            );
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
    if let Ok(value) = handle.join() {
        Some(value)
    } else {
        tracing::error!(
            component = "process",
            event = "thread_join_failed",
            stage = "join",
            error_type = "thread_panic",
            "子进程收尾线程异常退出"
        );
        None
    }
}

/// 等待子进程时的取消来源：既支持旧工具链路的 [`Control`]，
/// 也支持转 Markdown 链路的裸 [`AtomicBool`](std::sync::atomic::AtomicBool)。
pub(super) enum CancelSource<'a> {
    Control(&'a Control),
    Atomic(&'a std::sync::atomic::AtomicBool),
}

impl CancelSource<'_> {
    fn is_cancelled(&self) -> bool {
        match self {
            Self::Control(control) => control.is_cancelled(),
            Self::Atomic(flag) => flag.load(std::sync::atomic::Ordering::Relaxed),
        }
    }
}

/// 回收子进程：kill 之后必须 wait（成对不变量，拆开执行会残留进程或句柄）。
pub(super) fn reap<C: ChildProcess>(child: &mut C) {
    let started = Instant::now();
    tracing::warn!(
        event = "subprocess_kill_started",
        peer_pid = child.id(),
        "开始终止并回收子进程"
    );
    match child.kill() {
        Ok(()) => tracing::debug!(
            event = "subprocess_kill_completed",
            peer_pid = child.id(),
            "子进程终止请求已执行"
        ),
        Err(error) => {
            tracing::warn!(event = "subprocess_kill_failed", peer_pid = child.id(), error_type = ?error.kind(), error_code = error.raw_os_error(), "子进程终止请求失败，继续回收");
        }
    }
    match child.wait() {
        Ok(status) => tracing::debug!(
            event = "subprocess_reap_completed",
            peer_pid = child.id(),
            success = status.is_success(),
            exit_code = status.exit_code(),
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "子进程已回收"
        ),
        Err(error) => {
            tracing::error!(event = "subprocess_reap_failed", peer_pid = child.id(), error_type = ?error.kind(), error_code = error.raw_os_error(), elapsed_ms = jchtools_foundation::logging::elapsed_ms(started), "子进程回收失败");
        }
    }
}

/// 带宿主侧总超时地运行命令并捕获全部输出。
/// 超时后回收进程；Windows 下所有后代也归入本次拥有的 kill-on-close Job。
pub fn run_with_timeout(command: &mut Command, timeout: Duration) -> Result<CapturedOutput> {
    run_with_timeout_ext(command, None, Some(timeout), None, MAX_CAPTURE_BYTES, false)
}

/// 有界捕获 stdout/stderr，但不设命令 deadline，也不在等待期间响应取消。
/// Git 等需要保留正在执行的写操作的调用方应在命令自然结束后自行检查停止标志。
pub fn run_to_completion(command: &mut Command) -> Result<CapturedOutput> {
    run_with_timeout_ext(command, None, None, None, MAX_CAPTURE_BYTES, false)
}

/// Same natural-exit policy as [`run_to_completion`]; report bounded raw chunks on the
/// caller thread while the child is running. `true` denotes stderr.
pub fn run_to_completion_reporting(
    command: &mut Command,
    report: &mut dyn FnMut(bool, &[u8]),
) -> Result<CapturedOutput> {
    capture_command(
        command,
        CaptureSpec {
            stdin_data: None,
            timeout: None,
            cancel: None,
            capture_limit: MAX_CAPTURE_BYTES,
            reject_truncation: false,
            drain_grace: PIPE_DRAIN_GRACE,
            report: Some(report),
        },
    )
}

/// 同 [`run_with_timeout`]，另支持外部取消标志；预取消不启动命令，
/// 启动期间或等待期间取消则回收进程树并返回取消错误（转 Markdown 格式探测等使用）。
pub fn run_with_timeout_cancel(
    command: &mut Command,
    timeout: Duration,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<CapturedOutput> {
    run_with_timeout_cancel_limit(command, timeout, cancel, MAX_CAPTURE_BYTES)
}

/// 同 [`run_with_timeout_cancel`]，由调用方指定单流捕获上限，超限时标记截断。
pub fn run_with_timeout_cancel_limit(
    command: &mut Command,
    timeout: Duration,
    cancel: &std::sync::atomic::AtomicBool,
    capture_limit: usize,
) -> Result<CapturedOutput> {
    run_with_timeout_ext(
        command,
        None,
        Some(timeout),
        Some(&CancelSource::Atomic(cancel)),
        capture_limit,
        false,
    )
}

/// 只读判型查询：使用调用方的单流捕获上限及任务取消来源。
/// Windows 下先暂停创建，再加入 kill-on-close Job 后恢复，保证后代也在回收边界内。
/// 任一流超限视为失败，不返回可被误当完整结果解析的截断输出。
pub fn run_with_timeout_control_limit(
    command: &mut Command,
    timeout: Duration,
    control: &Control,
    capture_limit: usize,
) -> Result<CapturedOutput> {
    if let Err(error) = control.check_cancelled() {
        let span = jchtools_foundation::logging::operation_span("process", "capture");
        let _entered = span.enter();
        tracing::info!(
            event = "subprocess_cancelled",
            stage = "pre_cancelled",
            state = "cancelled",
            elapsed_ms = 0,
            "操作已取消，未启动子进程"
        );
        return Err(error);
    }
    run_with_timeout_ext(
        command,
        None,
        Some(timeout),
        Some(&CancelSource::Control(control)),
        capture_limit,
        true,
    )
}

/// 以隐藏窗口 + SUSPENDED 状态创建子进程：统一 spawn 失败的日志与「无法启动」
/// 错误包装，成功后登记 peer_pid 并记录 spawn_completed。各入口的取消检查与
/// 管道装配留在调用方（两入口时机与阶段标签不同）。
pub fn spawn_suspended(command: &mut Command) -> Result<Child> {
    spawn_suspended_with(command, |command| command.spawn())
}

pub(super) fn spawn_suspended_with<C: ChildProcess>(
    command: &mut Command,
    spawn: impl FnOnce(&mut Command) -> std::io::Result<C>,
) -> Result<C> {
    // 与 run / run_with_idle_timeout 一致：GUI 下不弹控制台窗口。
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // 捕获策略不决定进程所有权：普通/Atomic 入口同样必须回收持管道的后代。
        command
            .creation_flags(0x0800_0000 | windows_sys::Win32::System::Threading::CREATE_SUSPENDED);
    }
    // 错误必须带上程序名与系统原因：调用方（nettest/proxy）用 `to_string()` 展示，
    // 只取最外层文本；一旦只写"无法启动子进程"，用户就无从判断是哪个程序、为何失败。
    let child = spawn(command).map_err(|error| {
        tracing::error!(event = "spawn_failed", stage = "spawn", error_type = ?error.kind(), error_code = error.raw_os_error(), "子进程启动失败");
        SpawnFailure(format!(
            "无法启动 {}：{error}",
            command.get_program().to_string_lossy()
        ))
    })?;
    tracing::Span::current().record("peer_pid", child.id());
    tracing::debug!(
        event = "spawn_completed",
        peer_pid = child.id(),
        "子进程已创建"
    );
    Ok(child)
}

pub(super) fn run_with_timeout_ext(
    command: &mut Command,
    stdin_data: Option<&[u8]>,
    timeout: Option<Duration>,
    cancel: Option<&CancelSource<'_>>,
    capture_limit: usize,
    reject_truncation: bool,
) -> Result<CapturedOutput> {
    capture_command(
        command,
        CaptureSpec {
            stdin_data,
            timeout,
            cancel,
            capture_limit,
            reject_truncation,
            drain_grace: PIPE_DRAIN_GRACE,
            report: None,
        },
    )
}

fn capture_command(command: &mut Command, spec: CaptureSpec<'_>) -> Result<CapturedOutput> {
    #[cfg(windows)]
    let attach = |child: &mut Child| attach_job_or_reap(child, true);
    #[cfg(not(windows))]
    let attach = |_: &mut Child| -> Result<NoopTreeGuard> { Ok(NoopTreeGuard) };
    run_capture_logged(command, |command| command.spawn(), attach, spec).map(Into::into)
}

/// 只保留可公开记录的首个安全位置参数（git 子命令），避免把 URL、路径或凭据写进日志。
pub(super) fn subcommand(command: &Command) -> Option<&str> {
    if executable_kind(command) != "git" {
        return None;
    }
    let mut args = command.get_args();
    while let Some(arg) = args.next() {
        let text = arg.to_str()?;
        if text == "-c" || text == "-C" {
            args.next();
            continue;
        }
        if text.starts_with('-') {
            continue;
        }
        return (!text.is_empty()
            && text.len() <= 32
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'))
        .then_some(text);
    }
    None
}

pub(super) fn run_capture_logged<C: ChildProcess, G>(
    command: &mut Command,
    spawn: impl FnOnce(&mut Command) -> std::io::Result<C>,
    attach: impl FnOnce(&mut C) -> Result<G>,
    spec: CaptureSpec<'_>,
) -> Result<CapturedCore<C::Status>> {
    let CaptureSpec { timeout, capture_limit, stdin_data, cancel, .. } = spec;
    let operation = jchtools_foundation::logging::operation_span("process", "capture");
    let _operation = operation.enter();
    let span = tracing::info_span!(
        "subprocess",
        executable = executable_kind(command),
        subcommand = tracing::field::Empty,
        request_id = %jchtools_foundation::logging::new_operation_id(),
        attempt = 1,
        peer_pid = tracing::field::Empty
    );
    if let Some(subcommand) = subcommand(command) {
        span.record("subcommand", subcommand);
    }
    let _entered = span.enter();
    let started = Instant::now();
    tracing::debug!(
        event = "spawn_started",
        program = %std::path::Path::new(command.get_program()).is_absolute().then(|| std::path::Path::new(command.get_program()).display().to_string()).unwrap_or_else(|| "unresolved_relative_program".to_string()),
        cwd = %command.get_current_dir().map(|p| p.display().to_string()).unwrap_or_else(|| "inherited".to_string()),
        argument_count = command.get_args().count(),
        environment_override_count = command.get_envs().count(),
        timeout_ms = timeout.map(|limit| u64::try_from(limit.as_millis()).unwrap_or(u64::MAX)),
        capture_limit,
        stdin_present = stdin_data.is_some(),
        stdin_bytes = stdin_data.map_or(0, <[u8]>::len),
        "开始启动捕获子进程"
    );
    let result = run_capture_core(
        move || {
            if stdin_data.is_some() {
                command.stdin(Stdio::piped());
            } else {
                command.stdin(Stdio::null());
            }
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
            spawn_suspended_with(command, spawn)
        },
        attach,
        spec,
    );
    match &result {
        Ok(output) => tracing::debug!(
            event = "subprocess_completed",
            success = output.status.is_success(),
            exit_code = output.status.exit_code(),
            stdout_bytes = output.stdout.len(),
            stderr_bytes = output.stderr.len(),
            stdout_truncated = output.stdout_truncated,
            stderr_truncated = output.stderr_truncated,
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "捕获子进程执行结束"
        ),
        Err(_) if cancel.is_some_and(CancelSource::is_cancelled) => tracing::info!(
            event = "subprocess_cancelled",
            stage = "terminal",
            state = "cancelled",
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "捕获子进程操作已取消"
        ),
        Err(_) => tracing::error!(
            event = "subprocess_failed",
            state = "failed",
            error_type = "subprocess_error",
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "捕获子进程执行失败，详见关联阶段事件"
        ),
    }
    result
}

/// 捕获核心：只依赖 [`ChildProcess`] 边界与调用方给出的进程树守卫挂接点，
/// 真实子进程与 UT 内存替身走同一份取消、限读、超时与收尾逻辑。
/// `attach` 失败时须已按自身契约回收子进程（如 `attach_job_or_reap`）；
/// 成功返回的守卫在终态收尾（或取消）时由本函数 `drop` 释放。
pub(super) fn run_capture_core<C: ChildProcess, G>(
    spawn: impl FnOnce() -> Result<C>,
    attach: impl FnOnce(&mut C) -> Result<G>,
    spec: CaptureSpec<'_>,
) -> Result<CapturedCore<C::Status>> {
    let CaptureSpec {
        stdin_data,
        timeout,
        cancel,
        capture_limit,
        reject_truncation,
        drain_grace,
        mut report,
    } = spec;
    if cancel.is_some_and(CancelSource::is_cancelled) {
        tracing::warn!(
            event = "subprocess_cancelled",
            stage = "before_spawn",
            "操作已取消，未启动子进程"
        );
        bail!("操作已取消，未启动子进程");
    }
    let mut child = spawn()?;
    // spawn 是同步系统调用；若取消在创建期间到达，不再启动读写线程或恢复暂停进程。
    if cancel.is_some_and(CancelSource::is_cancelled) {
        tracing::warn!(
            event = "subprocess_cancelled",
            stage = "after_spawn",
            "创建期间收到取消，回收子进程"
        );
        reap(&mut child);
        bail!("操作已取消，子进程已终止");
    }
    let guard = attach(&mut child)?;
    if cancel.is_some_and(CancelSource::is_cancelled) {
        tracing::warn!(
            event = "subprocess_cancelled",
            stage = "after_resume",
            "恢复期间收到取消，回收子进程树"
        );
        #[cfg(windows)]
        {
            tracing::warn!(
                event = "subprocess_tree_release",
                reason = "cancelled",
                "关闭进程组，按既有策略回收子进程树"
            );
        }
        drop(guard);
        reap(&mut child);
        bail!("操作已取消，子进程已终止");
    }

    // stdin 必须在独立线程写入：子进程可能在读完 stdin 前持续写 stdout。
    // 若在本线程同步 write_all，双方会分别卡在 stdin/stdout 管道满上形成互锁，
    // 永远进不了 wait_child_with_deadline，timeout 形同虚设，可无限期挂死。
    // 复制一份数据以满足线程的 'static 要求；写完后 drop stdin 发送 EOF。
    let stdin_owned = stdin_data.map(<[u8]>::to_vec);
    let stdin_span = tracing::Span::current();
    let stdin_dispatcher = tracing::dispatcher::get_default(Clone::clone);
    let stdin_thread = match (stdin_owned, child.take_stdin()) {
        (Some(data), Some(mut stdin)) => Some(thread::spawn(move || {
            let _dispatcher = tracing::dispatcher::set_default(&stdin_dispatcher);
            let _entered = stdin_span.enter();
            let result = stdin.write_all(&data).and_then(|()| stdin.flush());
            if result.is_ok() {
                tracing::debug!(
                    event = "pipe_write_completed",
                    stream = "stdin",
                    bytes = data.len(),
                    "子进程输入写入完成"
                );
            }
            if let Err(error) = &result {
                tracing::warn!(event = "pipe_write_failed", stream = "stdin", error_type = ?error.kind(), error_code = error.raw_os_error(), "子进程输入管道写入失败，按退出状态判断结果");
            }
            drop(stdin);
            result
        })),
        (Some(_), None) => {
            tracing::error!(
                event = "pipe_missing",
                stream = "stdin",
                stage = "capture_setup",
                "子进程缺少输入管道，保持既有无写入行为"
            );
            None
        }
        _ => None,
    };

    // take 失败时必须 kill+wait 回收子进程，并等 stdin 线程结束，避免残留与悬挂。
    let Some(stdout_pipe) = child.take_stdout() else {
        tracing::error!(
            event = "pipe_missing",
            stream = "stdout",
            stage = "capture_setup",
            "子进程缺少输出管道"
        );
        reap(&mut child);
        if let Some(handle) = stdin_thread {
            if handle.join().is_err() {
                tracing::error!(
                    event = "thread_join_failed",
                    stream = "stdin",
                    stage = "capture_setup_cleanup",
                    error_type = "thread_panic",
                    "输入管道清理线程异常退出"
                );
            }
        }
        bail!("缺少 stdout");
    };
    let Some(stderr_pipe) = child.take_stderr() else {
        tracing::error!(
            event = "pipe_missing",
            stream = "stderr",
            stage = "capture_setup",
            "子进程缺少错误管道"
        );
        reap(&mut child);
        drop(stdout_pipe);
        if let Some(handle) = stdin_thread {
            if handle.join().is_err() {
                tracing::error!(
                    event = "thread_join_failed",
                    stream = "stdin",
                    stage = "capture_setup_cleanup",
                    error_type = "thread_panic",
                    "输入管道清理线程异常退出"
                );
            }
        }
        bail!("缺少 stderr");
    };
    // 截断/读错误必须让调用方感知：超限时继续 drain 到 EOF（避免子进程写满管道卡死），
    // 旧入口仍只保留 MAX_CAPTURE_BYTES；判型入口超限时通知等待循环回收进程树。
    let exceeded =
        reject_truncation.then(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
    let (stdout_report, stderr_report, receiver) = if report.is_some() {
        let (sender, receiver) = mpsc::sync_channel(16);
        (Some(sender.clone()), Some(sender), Some(receiver))
    } else {
        (None, None, None)
    };
    let stdout_exceeded = exceeded.clone();
    let stdout_span = tracing::Span::current();
    let stdout_dispatcher = tracing::dispatcher::get_default(Clone::clone);
    // 两个读线程会并发首次使用同名 span；先在本线程创建，确保各自 callsite 已注册且不丢失流标识。
    let stdout_stream = tracing::info_span!("pipe_capture", stream = "stdout");
    let stdout_thread = thread::spawn(move || {
        let _dispatcher = tracing::dispatcher::set_default(&stdout_dispatcher);
        let _entered = stdout_span.enter();
        let _stream = stdout_stream.entered();
        read_capped_reporting(stdout_pipe, capture_limit, stdout_exceeded.as_deref(), |chunk| {
            if let Some(sender) = &stdout_report {
                let _ = sender.send((false, chunk.to_vec()));
            }
        })
    });
    let stderr_exceeded = exceeded.clone();
    let stderr_span = tracing::Span::current();
    let stderr_dispatcher = tracing::dispatcher::get_default(Clone::clone);
    let stderr_stream = tracing::info_span!("pipe_capture", stream = "stderr");
    let stderr_thread = thread::spawn(move || {
        let _dispatcher = tracing::dispatcher::set_default(&stderr_dispatcher);
        let _entered = stderr_span.enter();
        let _stream = stderr_stream.entered();
        read_capped_reporting(stderr_pipe, capture_limit, stderr_exceeded.as_deref(), |chunk| {
            if let Some(sender) = &stderr_report {
                let _ = sender.send((true, chunk.to_vec()));
            }
        })
    });
    let status = match timeout {
        Some(timeout) => wait_child_with_deadline(&mut child, timeout, cancel, exceeded.as_deref()),
        None => match (&receiver, report.as_deref_mut()) {
            (Some(receiver), Some(report)) => wait_reporting(&mut child, receiver, report),
            _ => child.wait(),
        }
        .map_err(|error| {
            tracing::error!(event = "subprocess_wait_failed", peer_pid = child.id(), stage = "wait", error_type = ?error.kind(), error_code = error.raw_os_error(), "等待子进程自然结束失败");
            anyhow::anyhow!("等待子进程自然结束失败：{error}")
        }),
    };
    match status {
        Ok(status) => {
            tracing::debug!(
                event = "subprocess_exited",
                peer_pid = child.id(),
                success = status.is_success(),
                exit_code = status.exit_code(),
                "子进程已退出，开始收尾管道"
            );
            // 初始进程已退出仍可能有持管道的后代；先关闭 Job 再排空输出。
            #[cfg(windows)]
            {
                tracing::debug!(
                    event = "subprocess_tree_release",
                    reason = "root_exited",
                    "根进程已退出，关闭进程组以回收持管道后代"
                );
            }
            drop(guard);
            if let (Some(receiver), Some(report)) = (&receiver, report) {
                let deadline = Instant::now() + drain_grace;
                while let Ok((stderr, bytes)) = receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    report(stderr, &bytes);
                    if Instant::now() >= deadline {
                        break;
                    }
                }
            }
            drop(receiver);
            // 读线程被放弃时输出不完整：如实标记截断，不得把半截输出当成完整结果。
            let drain_abandoned = |handle: thread::JoinHandle<ReadCapture>,
                                   stream: &'static str| {
                let _stream = tracing::info_span!("pipe_drain", stream).entered();
                join_with_deadline(handle, drain_grace).unwrap_or_else(|| ReadCapture {
                    truncated: true,
                    ..Default::default()
                })
            };
            let stdout = drain_abandoned(stdout_thread, "stdout");
            let stderr = drain_abandoned(stderr_thread, "stderr");
            if reject_truncation && (stdout.truncated || stderr.truncated) {
                tracing::error!(
                    event = "capture_rejected",
                    stage = "pipe_drain",
                    stdout_truncated = stdout.truncated,
                    stderr_truncated = stderr.truncated,
                    "子进程输出不完整，拒绝解析"
                );
                bail!("查询子进程输出超过捕获上限或管道未能排空，已拒绝解析");
            }
            // stdin 写入失败：子进程已成功退出时多半是提前关掉 stdin（EPIPE），不必判失败；
            // 子进程未成功时上报写入错误，便于定位管道问题。
            if let Some(handle) = stdin_thread {
                let _stream = tracing::info_span!("pipe_drain", stream = "stdin").entered();
                if let Some(Err(error)) = join_with_deadline(handle, drain_grace) {
                    if !status.is_success() {
                        tracing::error!(event = "subprocess_pipe_failed", stage = "stdin_write", error_type = ?error.kind(), error_code = error.raw_os_error(), "子进程失败且输入管道写入失败");
                        bail!("向子进程写入 stdin 失败：{error}");
                    }
                    tracing::warn!(
                        event = "pipe_write_failure_ignored",
                        stream = "stdin",
                        result = "child_success",
                        "子进程成功，保持提前关闭输入管道的既有容错"
                    );
                }
            }
            // 管道读失败必须上抛：静默吞掉会让调用方把半截输出当成完整结果。
            if let Some(error) = stdout.error {
                tracing::error!(
                    event = "subprocess_pipe_failed",
                    stage = "stdout_read",
                    error_type = "io_error",
                    "输出管道读取失败，拒绝不完整结果"
                );
                bail!("读取子进程 stdout 失败：{error}");
            }
            if let Some(error) = stderr.error {
                tracing::error!(
                    event = "subprocess_pipe_failed",
                    stage = "stderr_read",
                    error_type = "io_error",
                    "错误管道读取失败，拒绝不完整结果"
                );
                bail!("读取子进程 stderr 失败：{error}");
            }
            Ok(CapturedCore {
                status,
                stdout: stdout.data,
                stderr: stderr.data,
                stdout_truncated: stdout.truncated,
                stderr_truncated: stderr.truncated,
            })
        }
        Err(error) => {
            // 超时/取消/等待失败：先关闭 Job 回收整树，再 wait 根进程并限时收尾读写线程。
            #[cfg(windows)]
            {
                tracing::warn!(
                    event = "subprocess_tree_release",
                    reason = "wait_failed",
                    "等待失败，关闭进程组以回收子进程树"
                );
            }
            drop(guard);
            reap(&mut child);
            drop(receiver);
            let _ = join_with_deadline(stdout_thread, drain_grace);
            let _ = join_with_deadline(stderr_thread, drain_grace);
            if let Some(handle) = stdin_thread {
                let _ = join_with_deadline(handle, drain_grace);
            }
            Err(error)
        }
    }
}

/// 有上限的整流捕获结果。
#[derive(Default)]
pub(crate) struct ReadCapture {
    pub(crate) data: Vec<u8>,
    pub(crate) truncated: bool,
    pub(crate) error: Option<String>,
}

/// 读满到 `limit` 后截断并继续 drain 到 EOF；读错误记入 `error`，不再静默丢弃。
#[cfg(test)]
pub(crate) fn read_all_capped<R: Read>(reader: R, limit: usize) -> ReadCapture {
    read_all_capped_ext(reader, limit, None)
}

#[cfg(test)]
pub(super) fn read_all_capped_ext<R: Read>(
    reader: R,
    limit: usize,
    exceeded: Option<&std::sync::atomic::AtomicBool>,
) -> ReadCapture {
    read_capped_reporting(reader, limit, exceeded, |_| {})
}

fn read_capped_reporting<R: Read>(
    mut reader: R,
    limit: usize,
    exceeded: Option<&std::sync::atomic::AtomicBool>,
    mut report: impl FnMut(&[u8]),
) -> ReadCapture {
    let mut capture = ReadCapture {
        data: Vec::new(),
        truncated: false,
        error: None,
    };
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                report(&chunk[..n]);
                if capture.truncated {
                    // 已截断：继续丢弃读完，保证管道排空、子进程不会写满阻塞。
                    continue;
                }
                let room = limit.saturating_sub(capture.data.len());
                if n <= room {
                    capture.data.extend_from_slice(&chunk[..n]);
                } else {
                    capture.data.extend_from_slice(&chunk[..room]);
                    tracing::warn!(
                        event = "pipe_capture_truncated",
                        limit_bytes = limit,
                        "子进程输出超过捕获上限，继续排空管道"
                    );
                    capture.truncated = true;
                    if let Some(exceeded) = exceeded {
                        exceeded.store(true, std::sync::atomic::Ordering::Release);
                    }
                }
            }
            Err(error) => {
                tracing::error!(event = "pipe_read_failed", error_type = ?error.kind(), error_code = error.raw_os_error(), "子进程管道读取失败");
                capture.error = Some(error.to_string());
                break;
            }
        }
    }
    capture
}

fn wait_reporting<C: ChildProcess>(
    child: &mut C,
    receiver: &mpsc::Receiver<CaptureChunk>,
    report: CaptureReport<'_>,
) -> std::io::Result<C::Status> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        match receiver.recv_timeout(Duration::from_millis(50)) {
            Ok((stderr, bytes)) => report(stderr, &bytes),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return child.wait(),
        }
    }
}

pub(super) fn wait_child_with_deadline<C: ChildProcess>(
    child: &mut C,
    timeout: Duration,
    cancel: Option<&CancelSource<'_>>,
    exceeded: Option<&std::sync::atomic::AtomicBool>,
) -> Result<C::Status> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(source) = cancel {
            if source.is_cancelled() {
                tracing::warn!(
                    event = "subprocess_cancelled",
                    peer_pid = child.id(),
                    stage = "wait",
                    "等待期间收到取消"
                );
                bail!("操作已取消，子进程已终止");
            }
        }
        if exceeded.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
            tracing::error!(
                event = "capture_rejected",
                peer_pid = child.id(),
                stage = "wait",
                error_type = "capture_limit",
                "子进程输出超过捕获上限"
            );
            bail!("查询子进程输出超过捕获上限，已拒绝解析");
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    tracing::warn!(
                        event = "subprocess_timeout",
                        peer_pid = child.id(),
                        stage = "wait",
                        timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                        "等待子进程超过总超时"
                    );
                    bail!(
                        "子进程超过 {} 毫秒未结束，已按超时处理",
                        timeout.as_millis()
                    );
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(error) => {
                tracing::error!(event = "subprocess_wait_failed", peer_pid = child.id(), stage = "wait", error_type = ?error.kind(), error_code = error.raw_os_error(), "查询子进程退出状态失败");
                bail!("等待子进程状态失败：{error}");
            }
        }
    }
}
