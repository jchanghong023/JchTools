//! PM-07：固定站点的系统代理与持久环境变量双路径测速。
use super::EnvSnapshot;
use jchtools_foundation::{
    download_http::{Download, LatencyProbe, ProbeFailure, ProbeFailureKind},
    logging,
    proxy_config::{self, PersistedEnv, PROXY_ENV_NAMES},
    system_proxy,
};
use std::{
    borrow::Cow,
    ffi::OsString,
    io,
    os::windows::{ffi::OsStringExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Output, Stdio},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::System::{
    SystemInformation::GetSystemDirectoryW, Threading::CREATE_NO_WINDOW,
};

const TARGETS: [&str; 3] = [
    "https://www.google.com/generate_204",
    "https://github.com/",
    "https://www.baidu.com/",
];
const TIMEOUT: Duration = Duration::from_secs(10);
const USER_AGENT: &str = "JchTools-ProxyTest/1";

pub(super) struct ProbeBatch<P = LatencyProbe<'static>, C = Child> {
    state: Mutex<State<P, C>>,
}

struct State<P, C> {
    cancelled: bool,
    system: [Option<Arc<P>>; TARGETS.len()],
    curl: [Option<C>; TARGETS.len()],
}

impl<P, C> Default for ProbeBatch<P, C> {
    fn default() -> Self {
        Self {
            state: Mutex::new(State {
                cancelled: false,
                system: [const { None }; TARGETS.len()],
                curl: [const { None }; TARGETS.len()],
            }),
        }
    }
}

pub(super) trait SystemRequest: Send + Sync {
    fn cancel(&self);
    fn head(&self) -> Result<(u16, Duration), ProbeFailure>;
}

impl SystemRequest for LatencyProbe<'static> {
    fn cancel(&self) {
        LatencyProbe::cancel(self);
    }

    fn head(&self) -> Result<(u16, Duration), ProbeFailure> {
        LatencyProbe::head(self)
    }
}

pub(super) trait CurlProcess: Send {
    fn id(&self) -> u32;
    fn kill(&mut self) -> io::Result<()>;
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>>;
    fn wait(&mut self) -> io::Result<ExitStatus>;
    fn wait_with_output(self) -> io::Result<Output>;
}

impl CurlProcess for Child {
    fn id(&self) -> u32 {
        Child::id(self)
    }

    fn kill(&mut self) -> io::Result<()> {
        Child::kill(self)
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Child::try_wait(self)
    }

    fn wait(&mut self) -> io::Result<ExitStatus> {
        Child::wait(self)
    }

    fn wait_with_output(self) -> io::Result<Output> {
        Child::wait_with_output(self)
    }
}

impl ProbeBatch {
    pub(super) fn run(&self, report: impl Fn(usize, String) + Sync) {
        self.run_with(
            report,
            || {
                (
                    system_proxy::read(),
                    PersistedEnv::read(),
                    system_directory(),
                )
            },
            |download| download.latency_probe(TIMEOUT, USER_AGENT),
            Command::spawn,
        );
    }
}

impl<P: SystemRequest, C: CurlProcess> ProbeBatch<P, C> {
    fn state(&self) -> MutexGuard<'_, State<P, C>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn cancel(&self) {
        let mut state = self.state();
        if state.cancelled {
            return;
        }
        state.cancelled = true;
        for probe in state.system.iter().flatten() {
            probe.cancel();
        }
        for child in state.curl.iter_mut().flatten() {
            stop_curl(child);
        }
    }

    pub(super) fn run_with<E: EnvSnapshot>(
        &self,
        report: impl Fn(usize, String) + Sync,
        inputs: impl FnOnce() -> (system_proxy::SystemProxy, E, io::Result<PathBuf>),
        connect: impl Fn(&Download<'static>) -> Result<P, ProbeFailure> + Sync,
        spawn: impl Fn(&mut Command) -> io::Result<C> + Sync,
    ) {
        let started = Instant::now();
        let operation_id = logging::new_operation_id();
        let span = logging::operation_span_with_id("proxy_management", "latency", &operation_id);
        let _scope = span.enter();
        tracing::info!(event = "proxy_latency_batch_started", "代理延迟测试开始");
        if self.state().cancelled {
            for index in 0..2 * TARGETS.len() {
                report(index, "已取消".into());
            }
        } else {
            let (system, persisted, directory) = inputs();
            let values = persisted.values();
            let definitions = std::array::from_fn::<_, 4, _>(|index| values.effective(index));
            let cli_known = definitions[1..].iter().all(|entry| !entry.unavailable);
            let env = definitions.map(proxy_config::EnvEntry::current);
            thread::scope(|scope| {
                for (site, url) in TARGETS.into_iter().enumerate() {
                    let report = &report;
                    let parent = &span;
                    let system = &system;
                    let connect = &connect;
                    scope.spawn(move || {
                        let _scope = request_span(parent, site * 2, "system", url).entered();
                        let started = Instant::now();
                        let result = self.system_probe(site, url, system, connect);
                        report(site * 2, result.display(started));
                    });
                    let directory = &directory;
                    let spawn = &spawn;
                    scope.spawn(move || {
                        let _scope = request_span(parent, site * 2 + 1, "cli", url).entered();
                        let started = Instant::now();
                        let result = if cli_known {
                            self.curl_probe(site, url, directory, env, spawn)
                        } else {
                            Outcome::Unavailable("无法确认新终端的代理环境变量")
                        };
                        report(site * 2 + 1, result.display(started));
                    });
                }
            });
        }
        tracing::info!(
            event = "proxy_latency_batch_completed",
            cancelled = self.state().cancelled,
            elapsed_ms = logging::elapsed_ms(started),
            "代理延迟测试结束"
        );
    }

    fn system_probe(
        &self,
        site: usize,
        url: &'static str,
        system: &system_proxy::SystemProxy,
        connect: impl FnOnce(&Download<'static>) -> Result<P, ProbeFailure>,
    ) -> Outcome {
        if self.state().cancelled {
            return Outcome::Cancelled;
        }
        let download = Download::new(url, system);
        let probe = match connect(&download) {
            Ok(probe) => Arc::new(probe),
            Err(error) => return Outcome::Failed(error.kind, error.detail.into()),
        };
        {
            let mut state = self.state();
            if state.cancelled {
                return Outcome::Cancelled;
            }
            tracing::info!(
                event = "proxy_latency_test_started",
                route = download.route(),
                proxy_endpoint = download.endpoint().map(logging::safe_endpoint),
                "开始系统代理路径测试"
            );
            state.system[site] = Some(Arc::clone(&probe));
        }
        let result = probe.head();
        let mut state = self.state();
        state.system[site] = None;
        if state.cancelled {
            return Outcome::Cancelled;
        }
        drop(state);
        match result {
            Ok((status, elapsed)) => Outcome::Http(status, elapsed),
            Err(error) => Outcome::Failed(error.kind, error.detail.into()),
        }
    }

    fn curl_probe(
        &self,
        site: usize,
        url: &str,
        directory: &io::Result<PathBuf>,
        env: [Option<&str>; 4],
        spawn: impl FnOnce(&mut Command) -> io::Result<C>,
    ) -> Outcome {
        if self.state().cancelled {
            return Outcome::Cancelled;
        }
        let directory = match directory {
            Ok(directory) => directory,
            Err(error) => {
                process_error("system_directory", error);
                return Outcome::Unavailable("无法定位系统 curl.exe");
            }
        };
        let candidate = env[1..3]
            .iter()
            .flatten()
            .copied()
            .find(|value| !value.is_empty());
        let executable = directory.join("curl.exe");
        let mut command = curl_command(&executable, directory, url);
        command.envs(
            PROXY_ENV_NAMES
                .into_iter()
                .zip(env)
                .filter_map(|(name, value)| Some((name, value?))),
        );
        let deadline = match self.start_curl(
            site,
            &mut command,
            directory,
            candidate,
            env[3],
            spawn,
        ) {
            Ok(deadline) => deadline,
            Err(failure) => return failure,
        };
        self.wait_curl(
            site,
            deadline,
            candidate.is_some(),
            Instant::now,
            thread::sleep,
        )
    }

    fn start_curl(
        &self,
        site: usize,
        command: &mut Command,
        directory: &Path,
        candidate: Option<&str>,
        no_proxy: Option<&str>,
        spawn: impl FnOnce(&mut Command) -> io::Result<C>,
    ) -> Result<Instant, Outcome> {
        // 此锁将启动与取消排序；取消前启动的子进程会被终止，由后台回收。
        let mut state = self.state();
        if state.cancelled {
            return Err(Outcome::Cancelled);
        }
        tracing::info!(event = "proxy_latency_test_started", executable = %Path::new(command.get_program()).display(),
            cwd = %directory.display(), inherit_environment = false, read_curl_config = false,
            proxy_endpoint = candidate.map(safe_proxy_endpoint), no_proxy_set = no_proxy.is_some(),
            no_proxy = no_proxy.map(|value| proxy_config::sanitized_value("no_proxy", value)),
            "启动系统 curl 测速");
        let started = Instant::now();
        match spawn(command) {
            Ok(child) => {
                tracing::info!(
                    event = "proxy_latency_curl_spawned",
                    child_pid = child.id(),
                    "系统 curl 已启动"
                );
                state.curl[site] = Some(child);
            }
            Err(error) => {
                process_error("spawn", &error);
                return Err(if error.kind() == io::ErrorKind::NotFound {
                    Outcome::Unavailable("找不到系统 curl.exe")
                } else {
                    Outcome::Failed(ProbeFailureKind::Other, "无法启动系统 curl".into())
                });
            }
        }
        Ok(started + TIMEOUT)
    }

    fn wait_curl(
        &self,
        site: usize,
        deadline: Instant,
        has_proxy: bool,
        now: impl Fn() -> Instant,
        mut pause: impl FnMut(Duration),
    ) -> Outcome {
        let (child, failure) = loop {
            if let Some(result) = self.poll_curl(site, deadline, &now) {
                break result;
            }
            pause(Duration::from_millis(10).min(deadline.saturating_duration_since(now())));
        };
        let result = collect_curl(child, failure, has_proxy);
        if self.state().cancelled {
            Outcome::Cancelled
        } else {
            result
        }
    }

    fn poll_curl(
        &self,
        site: usize,
        deadline: Instant,
        now: impl FnOnce() -> Instant,
    ) -> Option<(C, Option<Outcome>)> {
        let mut state = self.state();
        let cancelled = state.cancelled;
        let child = state.curl[site].as_mut()?;
        let failure = if cancelled {
            Some(Outcome::Cancelled)
        } else {
            match child.try_wait() {
                Ok(Some(_)) => None,
                Ok(None) if now() < deadline => return None,
                Ok(None) => {
                    stop_curl(child);
                    Some(Outcome::Failed(
                        ProbeFailureKind::Timeout,
                        "系统 curl 达到总时限".into(),
                    ))
                }
                Err(error) => {
                    process_error("wait", &error);
                    stop_curl(child);
                    Some(Outcome::Failed(
                        ProbeFailureKind::Other,
                        "等待系统 curl 失败".into(),
                    ))
                }
            }
        };
        state.curl[site].take().map(|child| (child, failure))
    }
}

fn request_span(parent: &tracing::Span, index: usize, path: &str, target: &str) -> tracing::Span {
    tracing::info_span!(parent: parent, "proxy_latency_request", request_id = index, attempt = 1,
        path, target, method = "HEAD", trust = "platform", timeout_ms = 10_000,
        retries = 0, redirects = 0)
}

fn system_directory() -> io::Result<PathBuf> {
    system_directory_with(
        |buffer| {
            // SAFETY: 长度与实际可写 UTF-16 缓冲区一致。
            unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) as usize }
        },
        io::Error::last_os_error,
    )
}

fn system_directory_with(
    load: impl FnOnce(&mut [u16]) -> usize,
    last_error: impl FnOnce() -> io::Error,
) -> io::Result<PathBuf> {
    let mut buffer = [0_u16; 260];
    let len = load(&mut buffer);
    if len == 0 {
        Err(last_error())
    } else if len >= buffer.len() {
        Err(io::ErrorKind::InvalidData.into())
    } else {
        Ok(PathBuf::from(OsString::from_wide(&buffer[..len])))
    }
}

fn safe_proxy_endpoint(value: &str) -> String {
    if value.contains("://") {
        logging::safe_endpoint(value)
    } else {
        logging::safe_endpoint(&format!("http://{value}"))
    }
}

fn curl_command(executable: &Path, cwd: &Path, url: &str) -> Command {
    let mut command = Command::new(executable);
    // Windows 自带 curl 使用 Schannel；禁用 curlrc 并清除继承环境（包括 CA 变量）。
    // 两路均不下载正文；curl 的 time_total 不含启动进程时间。
    command
        .args([
            "--disable",
            "--silent",
            "--globoff",
            "--head",
            "--http1.1",
            "--proto",
            "=https",
            "--retry",
            "0",
            "--max-redirs",
            "0",
            "--max-time",
            "10",
            "--ssl-revoke-best-effort",
            "--no-ssl-auto-client-cert",
            "--user-agent",
            USER_AGENT,
            "--output",
            "NUL",
            "--write-out",
            "%{http_code}\n%{http_connect}\n%{time_total}\n%{proxy_used}\n",
            "--",
            url,
        ])
        .env_clear()
        .current_dir(cwd)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Winsock 解析服务需要系统根目录；从已定位的系统目录恢复，不继承旧代理或证书配置。
    if let Some(root) = cwd.parent() {
        command.env("SystemRoot", root);
    }
    command
}

fn stop_curl(child: &mut impl CurlProcess) {
    if let Err(error) = child.kill() {
        process_error("terminate", &error);
    }
}

fn collect_curl(mut child: impl CurlProcess, failure: Option<Outcome>, has_proxy: bool) -> Outcome {
    let child_pid = child.id();
    if let Some(failure) = failure {
        match child.wait() {
            Ok(status) => tracing::info!(
                event = "proxy_latency_curl_reaped",
                child_pid,
                exit_code = status.code(),
                "系统 curl 已回收"
            ),
            Err(error) => process_error("reap", &error),
        }
        return failure;
    }
    let output = match child.wait_with_output() {
        Ok(output) => output,
        Err(error) => {
            process_error("read_metrics", &error);
            return Outcome::Failed(ProbeFailureKind::Other, "无法读取系统 curl 测量数据".into());
        }
    };
    let mut lines = std::str::from_utf8(&output.stdout)
        .unwrap_or_default()
        .lines();
    let status_code = |value: Option<&str>| {
        value?
            .parse::<u16>()
            .ok()
            .filter(|code| (100..=999).contains(code))
    };
    let http = status_code(lines.next());
    let connect = status_code(lines.next());
    let elapsed = lines
        .next()
        .and_then(|value| value.parse().ok())
        .and_then(|value| Duration::try_from_secs_f64(value).ok());
    let code = output.status.code();
    let via_proxy = match lines.next() {
        _ if connect.is_some() || matches!(code, Some(5 | 97)) => Some(true),
        Some("1") => Some(true),
        Some("0") => Some(false),
        _ if !has_proxy => Some(false),
        // 旧版系统 curl 未提供 proxy_used，不能猜测是 SOCKS 还是直连。
        _ => None,
    };
    let route = match via_proxy {
        Some(true) => "proxy",
        Some(false) => "direct",
        None => "unknown",
    };
    tracing::info!(
        event = "proxy_latency_curl_reaped",
        child_pid,
        exit_code = code,
        connect_status = connect,
        stdout_bytes = output.stdout.len(),
        route,
        "系统 curl 已退出并回收"
    );
    if output.status.success() {
        if let (Some(status), Some(elapsed)) = (http, elapsed) {
            return Outcome::Http(status, elapsed);
        }
    }
    use ProbeFailureKind::{Certificate, Connection, Other, ProxyConnection, Timeout};
    let (kind, stage) = match code {
        Some(28) => (Timeout, "请求超时"),
        Some(51 | 58 | 60 | 77 | 83 | 91) => (Certificate, "证书校验失败"),
        _ if connect.is_some_and(|status| !(200..300).contains(&status)) => {
            (ProxyConnection, "代理隧道建立失败")
        }
        Some(5) => (ProxyConnection, "代理名称解析失败"),
        Some(6) => (Connection, "目标名称解析失败"),
        Some(7) => match via_proxy {
            Some(true) => (ProxyConnection, "代理连接建立失败"),
            Some(false) => (Connection, "目标连接建立失败"),
            None => (Connection, "连接建立失败，无法确认连接对象"),
        },
        Some(97) => (ProxyConnection, "代理握手失败"),
        Some(35) => (Other, "TLS 握手失败"),
        Some(0) => (Other, "测速数据不完整"),
        _ => (Other, "系统 curl 请求失败，阶段未知"),
    };
    Outcome::CurlFailed {
        kind,
        stage,
        code,
        connect,
        route,
    }
}

fn process_error(stage: &str, error: &io::Error) {
    tracing::error!(event = "proxy_latency_curl_failed", stage, error_type = ?error.kind(),
        error_code = error.raw_os_error(), "系统 curl 操作失败");
}

enum Outcome {
    Http(u16, Duration),
    Failed(ProbeFailureKind, Cow<'static, str>),
    CurlFailed {
        kind: ProbeFailureKind,
        stage: &'static str,
        code: Option<i32>,
        connect: Option<u16>,
        route: &'static str,
    },
    Unavailable(&'static str),
    Cancelled,
}

impl Outcome {
    fn display(self, started: Instant) -> String {
        match self {
            Self::Http(status, elapsed) => {
                let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
                tracing::info!(
                    event = "proxy_latency_test_completed",
                    status,
                    elapsed_ms,
                    success = true,
                    "已收到测速响应头"
                );
                format!("{elapsed_ms} ms（HTTP {status}）")
            }
            Self::Failed(ProbeFailureKind::Cancelled, _) | Self::Cancelled => {
                tracing::info!(
                    event = "proxy_latency_test_completed",
                    cancelled = true,
                    "测速已取消"
                );
                "已取消".into()
            }
            Self::CurlFailed {
                kind,
                stage,
                code,
                connect,
                route,
            } => {
                let elapsed_ms = logging::elapsed_ms(started);
                let exit_code = code.map_or_else(|| "unknown".to_owned(), |n| n.to_string());
                let connect_status =
                    connect.map_or_else(|| "unknown".to_owned(), |n| n.to_string());
                tracing::error!(
                    event = "proxy_latency_test_completed",
                    success = false,
                    reason = kind.label(),
                    stage,
                    exit_code,
                    route,
                    connect_status,
                    elapsed_ms,
                    "测速失败"
                );
                format!("失败：{stage}（{elapsed_ms} ms）")
            }
            Self::Failed(kind, detail) => {
                let reason = kind.label();
                let elapsed_ms = logging::elapsed_ms(started);
                tracing::error!(event = "proxy_latency_test_completed", success = false, reason, %detail,
                    elapsed_ms, "测速失败");
                format!("失败：{reason}（{elapsed_ms} ms）")
            }
            Self::Unavailable(reason) => {
                tracing::error!(
                    event = "proxy_latency_test_completed",
                    success = false,
                    reason,
                    "未发出测速请求"
                );
                format!("失败：{reason}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::windows::process::ExitStatusExt, sync::mpsc};

    type Batch = ProbeBatch<Request, Curl>;

    struct Request(Result<(u16, Duration), ProbeFailure>);

    impl SystemRequest for Request {
        fn cancel(&self) {}

        fn head(&self) -> Result<(u16, Duration), ProbeFailure> {
            self.0.as_ref().copied().map_err(|error| ProbeFailure {
                kind: error.kind,
                detail: error.detail.clone(),
            })
        }
    }

    struct Curl {
        poll: io::Result<Option<ExitStatus>>,
        output: io::Result<Output>,
        killed: bool,
        kill_fails: bool,
        reap_fails: bool,
        on_collect: Option<Box<dyn FnOnce() + Send>>,
    }

    impl Curl {
        fn metrics(code: u32, bytes: &[u8]) -> Self {
            let status = ExitStatus::from_raw(code);
            Self {
                poll: Ok(Some(status)),
                output: Ok(Output {
                    status,
                    stdout: bytes.to_vec(),
                    stderr: Vec::new(),
                }),
                killed: false,
                kill_fails: false,
                reap_fails: false,
                on_collect: None,
            }
        }
    }

    impl CurlProcess for Curl {
        fn id(&self) -> u32 {
            17
        }

        fn kill(&mut self) -> io::Result<()> {
            self.killed = true;
            if self.kill_fails {
                Err(io::ErrorKind::PermissionDenied.into())
            } else {
                Ok(())
            }
        }

        fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            self.poll
                .as_ref()
                .copied()
                .map_err(|error| error.kind().into())
        }

        fn wait(&mut self) -> io::Result<ExitStatus> {
            assert!(self.killed, "异常收尾必须先终止进程再回收");
            if self.reap_fails {
                Err(io::ErrorKind::Other.into())
            } else {
                Ok(ExitStatus::from_raw(1))
            }
        }

        fn wait_with_output(self) -> io::Result<Output> {
            if let Some(finished) = self.on_collect {
                finished();
            }
            self.output
        }
    }

    fn inputs() -> (system_proxy::SystemProxy, PersistedEnv, io::Result<PathBuf>) {
        (
            system_proxy::SystemProxy::default(),
            PersistedEnv::default(),
            Ok(PathBuf::from(r"D:\测试系统\System32")),
        )
    }

    #[test]
    fn all_sites_publish_distinct_system_and_cli_results() {
        let values = Mutex::new(Vec::new());
        Batch::default().run_with(
            |index, value| values.lock().unwrap().push((index, value)),
            inputs,
            |_| Ok(Request(Ok((204, Duration::from_millis(8))))),
            |_| Ok(Curl::metrics(0, b"403\n000\n0.025\n0\n")),
        );
        let mut values = values.into_inner().unwrap();
        values.sort_unstable();
        assert_eq!(
            values,
            [
                (0, "8 ms（HTTP 204）".to_owned()),
                (1, "25 ms（HTTP 403）".to_owned()),
                (2, "8 ms（HTTP 204）".to_owned()),
                (3, "25 ms（HTTP 403）".to_owned()),
                (4, "8 ms（HTTP 204）".to_owned()),
                (5, "25 ms（HTTP 403）".to_owned()),
            ]
        );
    }

    #[test]
    fn batch_uses_system_exclusions_and_user_persisted_values_per_target() {
        let ui = Mutex::new([const { String::new() }; 6]);
        Batch::default().run_with(
            |index, value| ui.lock().unwrap()[index] = value,
            || {
                (
                    system_proxy::SystemProxy::from_registry_values(
                        1,
                        Some("system:8888"),
                        Some("github.com"),
                    ),
                    super::super::EnvValues {
                        user: [
                            proxy_config::EnvEntry::default(),
                            proxy_config::EnvEntry {
                                raw: Some("%USER_PROXY%"),
                                expanded: Some("http://user:8080"),
                                unavailable: false,
                            },
                            proxy_config::EnvEntry::default(),
                            proxy_config::EnvEntry::plain(Some("www.baidu.com")),
                        ],
                        machine: [None, Some("http://machine:8181"), None, None]
                            .map(proxy_config::EnvEntry::plain),
                    },
                    inputs().2,
                )
            },
            |download| {
                let ms = match (download.url(), download.endpoint()) {
                    ("https://www.google.com/generate_204", Some("http://system:8888")) => 51,
                    ("https://github.com/", None) => 12,
                    ("https://www.baidu.com/", Some("http://system:8888")) => 53,
                    _ => {
                        return Err(ProbeFailure {
                            kind: ProbeFailureKind::Connection,
                            detail: "离线路由不可达".into(),
                        })
                    }
                };
                Ok(Request(Ok((204, Duration::from_millis(ms)))))
            },
            |command| {
                // 只模拟命令行网络边界：到达用户代理或命中持久例外时才返回响应。
                let var = |key: &str| {
                    command
                        .get_envs()
                        .find(|(name, _)| name.to_str() == Some(key))
                        .and_then(|(_, value)| value.and_then(|text| text.to_str()))
                };
                if var("SystemRoot") != Some(r"D:\测试系统") {
                    return Ok(Curl::metrics(6, b"000\n000\n0.001\n0\n"));
                }
                let url = command.get_args().last().and_then(|url| url.to_str());
                Ok(match (url, var("https_proxy"), var("no_proxy")) {
                    (Some("https://www.google.com/generate_204"), Some("http://user:8080"), _) => {
                        Curl::metrics(0, b"200\n000\n0.061\n1\n")
                    }
                    (Some("https://github.com/"), Some("http://user:8080"), _) => {
                        Curl::metrics(0, b"200\n000\n0.062\n1\n")
                    }
                    (Some("https://www.baidu.com/"), _, Some("www.baidu.com")) => {
                        Curl::metrics(0, b"200\n000\n0.013\n0\n")
                    }
                    _ => Curl::metrics(7, b"000\n000\n0.010\n0\n"),
                })
            },
        );
        let ui = ui.into_inner().unwrap();
        assert_eq!(
            ui.each_ref().map(String::as_str),
            [
                "51 ms（HTTP 204）",
                "61 ms（HTTP 200）",
                "12 ms（HTTP 204）",
                "62 ms（HTTP 200）",
                "53 ms（HTTP 204）",
                "13 ms（HTTP 200）",
            ]
        );
    }

    #[test]
    fn cancellation_before_dispatch_reports_each_path_without_resolving_dependencies() {
        let batch = Batch::default();
        batch.cancel();
        batch.cancel();
        let values = Mutex::new(Vec::new());
        batch.run_with(
            |index, value| values.lock().unwrap().push((index, value)),
            || -> (system_proxy::SystemProxy, PersistedEnv, io::Result<PathBuf>) {
                panic!("取消后不得读取代理配置")
            },
            |_| panic!("取消后不得创建系统请求"),
            |_| panic!("取消后不得启动 curl"),
        );
        assert_eq!(
            values.into_inner().unwrap(),
            (0..6)
                .map(|index| (index, "已取消".to_owned()))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn system_errors_and_cancellation_during_connection_are_not_successes() {
        let batch = Batch::default();
        let system = system_proxy::SystemProxy::default();
        let create_error = batch.system_probe(0, TARGETS[0], &system, |_| {
            Err(ProbeFailure {
                kind: ProbeFailureKind::ProxyConnection,
                detail: "无法解析代理".into(),
            })
        });
        assert!(matches!(
            create_error,
            Outcome::Failed(ProbeFailureKind::ProxyConnection, _)
        ));

        let head_error = batch.system_probe(0, TARGETS[0], &system, |_| {
            Ok(Request(Err(ProbeFailure {
                kind: ProbeFailureKind::Certificate,
                detail: "证书无效".into(),
            })))
        });
        assert!(matches!(
            head_error,
            Outcome::Failed(ProbeFailureKind::Certificate, _)
        ));

        assert!(matches!(
            batch.system_probe(0, TARGETS[0], &system, |_| {
                batch.cancel();
                Ok(Request(Ok((200, Duration::ZERO))))
            }),
            Outcome::Cancelled
        ));
        assert!(matches!(
            batch.system_probe(0, TARGETS[0], &system, |_| panic!("不应重连")),
            Outcome::Cancelled
        ));
        assert!(matches!(
            batch.curl_probe(0, TARGETS[0], &inputs().2, [None; 4], |_| panic!(
                "不应启动"
            )),
            Outcome::Cancelled
        ));
    }

    #[test]
    fn cancelling_an_active_system_request_discards_its_late_success() {
        struct ActiveRequest {
            ready: mpsc::Sender<()>,
            wait: Mutex<mpsc::Receiver<()>>,
            abort: mpsc::Sender<()>,
        }

        impl SystemRequest for ActiveRequest {
            fn cancel(&self) {
                self.abort.send(()).unwrap();
            }
            fn head(&self) -> Result<(u16, Duration), ProbeFailure> {
                self.ready.send(()).unwrap();
                self.wait.lock().unwrap().recv().unwrap();
                Ok((200, Duration::ZERO))
            }
        }

        let batch = ProbeBatch::<ActiveRequest, Curl>::default();
        let (ready, started) = mpsc::channel();
        let (abort, wait) = mpsc::channel();
        thread::scope(|scope| {
            let request = ActiveRequest {
                ready,
                wait: Mutex::new(wait),
                abort,
            };
            let worker = scope.spawn(|| {
                batch.system_probe(0, TARGETS[0], &system_proxy::SystemProxy::default(), |_| {
                    Ok(request)
                })
            });
            started.recv().unwrap();
            batch.cancel();
            assert!(matches!(worker.join().unwrap(), Outcome::Cancelled));
        });
    }

    #[test]
    fn curl_availability_distinguishes_missing_directory_executable_and_start_failure() {
        let batch = Batch::default();
        let directory = Err(io::ErrorKind::PermissionDenied.into());
        let missing = batch.curl_probe(0, TARGETS[0], &directory, [None; 4], |_| {
            panic!("没有系统目录")
        });
        let started = Instant::now();
        assert_eq!(missing.display(started), "失败：无法定位系统 curl.exe");

        let dir = inputs().2;
        let missing = batch.curl_probe(0, TARGETS[0], &dir, [None; 4], |_| {
            Err(io::ErrorKind::NotFound.into())
        });
        assert_eq!(missing.display(started), "失败：找不到系统 curl.exe");

        let denied = batch.curl_probe(
            0,
            TARGETS[0],
            &dir,
            [
                Some("ignored:8080"),
                Some(""),
                Some("socks5://localhost:8080"),
                Some("localhost"),
            ],
            |_| Err(io::ErrorKind::PermissionDenied.into()),
        );
        assert!(denied.display(started).starts_with("失败：其他错误"));
    }

    #[test]
    fn final_error_identifies_curl_stage_and_observed_route() {
        for (code, metrics, stage, route, connect) in [
            (5, "000\n000\n0.01\n", "代理名称解析", "proxy", "unknown"),
            (
                6,
                "000\n000\n0.01\n0\n",
                "目标名称解析",
                "direct",
                "unknown",
            ),
            (7, "000\n000\n0.01\n", "连接建立", "unknown", "unknown"),
            (7, "000\n000\n0.01\n1\n", "连接建立", "proxy", "unknown"),
            (56, "000\n407\n0.01\n", "代理隧道", "proxy", "407"),
        ] {
            let (_, events) = super::super::audit::capture(|| {
                let output = format!("{metrics}\nproxy-password");
                collect_curl(Curl::metrics(code, output.as_bytes()), None, true)
                    .display(Instant::now())
            });
            let error = events
                .iter()
                .find(|event| event.get("event") == Some("proxy_latency_test_completed"))
                .unwrap();
            assert_eq!(error.get("exit_code"), Some(code.to_string().as_str()));
            assert_eq!(error.get("route"), Some(route));
            assert_eq!(error.get("connect_status"), Some(connect));
            assert!(error.contains_value(stage));
            assert!(!events
                .iter()
                .any(|event| event.contains_value("proxy-password")));
        }
    }

    #[test]
    fn curl_requires_complete_metrics_and_does_not_assume_proxy_use_when_bypassed() {
        for (code, metrics, configured, kind) in [
            (
                7,
                b"000\n000\n0.010\n1\n".as_slice(),
                true,
                ProbeFailureKind::ProxyConnection,
            ),
            (
                7,
                b"000\n000\n0.010\n0\n",
                true,
                ProbeFailureKind::Connection,
            ),
            (7, b"000\n000\n0.010\n", true, ProbeFailureKind::Connection),
            (7, b"000\n000\n0.010\n", false, ProbeFailureKind::Connection),
            (
                56,
                b"000\n407\n0.010\n",
                true,
                ProbeFailureKind::ProxyConnection,
            ),
            (
                5,
                b"000\n000\n0.010\n",
                true,
                ProbeFailureKind::ProxyConnection,
            ),
            (28, b"000\n407\n0.010\n", true, ProbeFailureKind::Timeout),
            (
                60,
                b"000\n000\n0.010\n",
                true,
                ProbeFailureKind::Certificate,
            ),
            (0, b"200\n000\nNaN\n", false, ProbeFailureKind::Other),
            (0, b"\xff", false, ProbeFailureKind::Other),
        ] {
            let actual = collect_curl(Curl::metrics(code, metrics), None, configured);
            assert!(matches!(actual, Outcome::CurlFailed { kind: result, .. } if result == kind));
        }
        let mut process = Curl::metrics(0, b"200\n000\n0.010\n");
        process.output = Err(io::ErrorKind::BrokenPipe.into());
        assert!(matches!(
            collect_curl(process, None, false),
            Outcome::Failed(ProbeFailureKind::Other, _)
        ));
    }

    #[test]
    fn curl_timeout_wait_failure_and_cancellation_keep_their_own_outcome() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        let batch = Batch::default();
        let mut running = Curl::metrics(0, b"200\n000\n0.010\n");
        running.poll = Ok(None);
        batch.state().curl[0] = Some(running);
        assert!(batch.poll_curl(0, deadline, || now).is_none());
        let (child, failure) = batch.poll_curl(0, deadline, || deadline).unwrap();
        assert!(matches!(
            collect_curl(child, failure, false),
            Outcome::Failed(ProbeFailureKind::Timeout, _)
        ));
        assert!(batch.poll_curl(0, deadline, || deadline).is_none());

        let mut broken = Curl::metrics(0, b"200\n000\n0.010\n");
        broken.poll = Err(io::ErrorKind::Other.into());
        broken.kill_fails = true;
        broken.reap_fails = true;
        batch.state().curl[1] = Some(broken);
        let (child, failure) = batch.poll_curl(1, deadline, || now).unwrap();
        assert!(matches!(
            collect_curl(child, failure, false),
            Outcome::Failed(ProbeFailureKind::Other, _)
        ));

        batch.state().curl[2] = Some(Curl::metrics(0, b"200\n000\n0.010\n"));
        batch.cancel();
        let (child, failure) = batch.poll_curl(2, deadline, || now).unwrap();
        assert_eq!(collect_curl(child, failure, false).display(now), "已取消");
    }

    #[test]
    fn system_directory_rejects_oversized_paths_without_truncation() {
        let denied = system_directory_with(|_| 0, || io::ErrorKind::PermissionDenied.into());
        assert_eq!(denied.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        let result = system_directory_with(|buffer| buffer.len(), || panic!("路径长度非零"));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        let directory = system_directory_with(
            |buffer| {
                let mut len = 0;
                for (index, unit) in r"C:\系统".encode_utf16().enumerate() {
                    buffer[index] = unit;
                    len += 1;
                }
                len
            },
            || panic!("路径非空时不应读取上一次系统错误"),
        )
        .unwrap();
        assert_eq!(directory, PathBuf::from(r"C:\系统"));
    }

    #[test]
    fn cancelled_batch_cannot_admit_a_prepared_curl_process() {
        let batch = Batch::default();
        let directory = Path::new("synthetic-system-directory");
        let mut command = curl_command(&directory.join("curl.exe"), directory, TARGETS[0]);
        batch.cancel();
        assert!(matches!(
            batch.start_curl(0, &mut command, directory, None, None, |_| {
                panic!("命令已准备，但取消后的请求不能启动子进程")
            }),
            Err(Outcome::Cancelled)
        ));
    }

    #[test]
    fn curl_and_system_audits_distinguish_route_failures_without_exposing_credentials() {
        let batch = Batch::default();
        let system = system_proxy::SystemProxy::from_registry_values(1, Some("system:8888"), None);
        let (_, events) = super::super::audit::capture(|| {
            let outcome = batch.system_probe(0, TARGETS[0], &system, |_| {
                Ok(Request(Ok((204, Duration::ZERO))))
            });
            assert_eq!(outcome.display(Instant::now()), "0 ms（HTTP 204）");

            for (env, metrics, error) in [
                (
                    "person:cli-password@cli:8888",
                    b"000\n407\n0.010\n1\n".as_slice(),
                    ProbeFailureKind::ProxyConnection,
                ),
                (
                    "https://person:cli-password@cli:8888?opaque=auth-query",
                    b"000\n000\n0.010\n0\n".as_slice(),
                    ProbeFailureKind::Connection,
                ),
                (
                    "socks5://person:cli-password@cli:8888",
                    b"000\n000\n0.010\n".as_slice(),
                    ProbeFailureKind::Connection,
                ),
            ] {
                let outcome = batch.curl_probe(
                    0,
                    TARGETS[0],
                    &inputs().2,
                    [None, Some(env), None, Some("sensitive-exclusion.invalid")],
                    |_| Ok(Curl::metrics(7, metrics)),
                );
                assert!(matches!(outcome, Outcome::CurlFailed { kind, .. } if kind == error));
            }
        });
        let started: Vec<_> = events
            .iter()
            .filter(|fields| fields.get("event") == Some("proxy_latency_test_started"))
            .collect();
        assert!(started.iter().any(|fields| {
            fields
                .get("proxy_endpoint")
                .unwrap_or("")
                .contains("http://system:8888")
        }));
        assert!(started.iter().any(|fields| {
            fields
                .get("proxy_endpoint")
                .unwrap_or("")
                .contains("http://cli:8888")
                && fields.get("no_proxy_set") == Some("true")
                && fields
                    .get("no_proxy")
                    .is_some_and(|value| value.contains("sensitive-exclusion.invalid"))
        }));
        let routes: Vec<_> = events
            .iter()
            .filter(|fields| fields.get("event") == Some("proxy_latency_curl_reaped"))
            .filter_map(|fields| fields.get("route"))
            .collect();
        assert_eq!(routes, ["proxy", "direct", "unknown"]);
        for private in ["cli-password", "auth-query"] {
            assert!(!events.iter().any(|fields| fields.contains_value(private)));
        }
    }

    #[test]
    fn cancelling_while_collecting_curl_metrics_discards_a_late_http_success() {
        let batch = Arc::new(Batch::default());
        let late_cancel = Arc::clone(&batch);
        let outcome = batch.curl_probe(
            0,
            TARGETS[0],
            &inputs().2,
            [None, Some("proxy:8080"), None, None],
            |_| {
                let mut process = Curl::metrics(0, b"200\n000\n0.010\n1\n");
                process.on_collect = Some(Box::new(move || late_cancel.cancel()));
                Ok(process)
            },
        );
        assert_eq!(outcome.display(Instant::now()), "已取消");
    }

    #[test]
    fn cancelling_curl_while_waiting_reaps_and_reports_cancelled_not_timeout() {
        let now = Instant::now();
        let batch = Batch::default();
        let mut process = Curl::metrics(0, b"200\n000\n0.010\n0\n");
        process.poll = Ok(None);
        batch.state().curl[0] = Some(process);
        let result = batch.wait_curl(
            0,
            now + Duration::from_millis(4),
            true,
            || now,
            |delay| {
                assert_eq!(delay, Duration::from_millis(4));
                batch.cancel();
            },
        );
        assert_eq!(result.display(now), "已取消");
        assert!(batch.poll_curl(0, now, || now).is_none());
    }
}
