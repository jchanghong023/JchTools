//! PM-07：固定站点的系统代理与持久环境变量双路径测速。
use jchtools_foundation::{
    download_http::{Download, LatencyProbe, ProbeFailureKind},
    logging,
    proxy_config::{PersistedEnv, PROXY_ENV_NAMES},
    system_proxy,
};
use std::{
    borrow::Cow,
    ffi::OsString,
    io,
    os::windows::{ffi::OsStringExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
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

#[derive(Default)]
pub(super) struct ProbeBatch {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    cancelled: bool,
    system: [Option<Arc<LatencyProbe<'static>>>; TARGETS.len()],
    curl: [Option<Child>; TARGETS.len()],
}

impl ProbeBatch {
    fn state(&self) -> MutexGuard<'_, State> {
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

    pub(super) fn run(&self, report: impl Fn(usize, String) + Sync) {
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
            let system = system_proxy::read();
            let persisted = PersistedEnv::read();
            let env = PROXY_ENV_NAMES.map(|name| persisted.effective(name).map(|item| item.value));
            let directory = system_directory();
            thread::scope(|scope| {
                for (site, url) in TARGETS.into_iter().enumerate() {
                    let report = &report;
                    let parent = &span;
                    let system = &system;
                    scope.spawn(move || {
                        let _scope = request_span(parent, site * 2, "system", url).entered();
                        let started = Instant::now();
                        let result = self.system_probe(site, url, system);
                        report(site * 2, result.display(started));
                    });
                    let directory = &directory;
                    scope.spawn(move || {
                        let _scope = request_span(parent, site * 2 + 1, "cli", url).entered();
                        let started = Instant::now();
                        let result = self.curl_probe(site, url, directory, env);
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
    ) -> Outcome {
        if self.state().cancelled {
            return Outcome::Cancelled;
        }
        let download = Download::new(url, system);
        let probe = match download.latency_probe(TIMEOUT, USER_AGENT) {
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
        let deadline = {
            // 此锁将启动与取消排序；取消前启动的子进程会被终止，由后台回收。
            let mut state = self.state();
            if state.cancelled {
                return Outcome::Cancelled;
            }
            tracing::info!(event = "proxy_latency_test_started", executable = %executable.display(),
                cwd = %directory.display(), inherit_environment = false, read_curl_config = false,
                proxy_endpoint = candidate.map(safe_proxy_endpoint), no_proxy_set = env[3].is_some(),
                "启动系统 curl 测速");
            let started = Instant::now();
            match command.spawn() {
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
                    return if error.kind() == io::ErrorKind::NotFound {
                        Outcome::Unavailable("找不到系统 curl.exe")
                    } else {
                        Outcome::Failed(ProbeFailureKind::Other, "无法启动系统 curl".into())
                    };
                }
            }
            started + TIMEOUT
        };
        let (child, failure) = loop {
            if let Some(result) = self.poll_curl(site, deadline) {
                break result;
            }
            thread::sleep(
                Duration::from_millis(10).min(deadline.saturating_duration_since(Instant::now())),
            );
        };
        let result = collect_curl(child, failure, candidate.is_some());
        if self.state().cancelled {
            Outcome::Cancelled
        } else {
            result
        }
    }

    fn poll_curl(&self, site: usize, deadline: Instant) -> Option<(Child, Option<Outcome>)> {
        let mut state = self.state();
        let cancelled = state.cancelled;
        let child = state.curl[site].as_mut()?;
        let failure = if cancelled {
            Some(Outcome::Cancelled)
        } else {
            match child.try_wait() {
                Ok(Some(_)) => None,
                Ok(None) if Instant::now() < deadline => return None,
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
    let mut buffer = [0_u16; 260];
    // SAFETY: 传入可写的 260 个 UTF-16 单元，长度与实际缓冲区一致。
    let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), 260) } as usize;
    if len == 0 {
        Err(io::Error::last_os_error())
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
    command
}

fn stop_curl(child: &mut Child) {
    if let Err(error) = child.kill() {
        process_error("terminate", &error);
    }
}

fn collect_curl(mut child: Child, failure: Option<Outcome>, has_proxy: bool) -> Outcome {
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
        Some("1") => Some(true),
        Some("0") => Some(false),
        _ if connect.is_some() || matches!(code, Some(5 | 97)) => Some(true),
        _ if !has_proxy => Some(false),
        // 旧版系统 curl 未提供 proxy_used，不能猜测是 SOCKS 还是直连。
        _ => None,
    };
    tracing::info!(
        event = "proxy_latency_curl_reaped",
        child_pid,
        exit_code = code,
        connect_status = connect,
        stdout_bytes = output.stdout.len(),
        route = match via_proxy {
            Some(true) => "proxy",
            Some(false) => "direct",
            None => "unknown",
        },
        "系统 curl 已退出并回收"
    );
    if output.status.success() {
        if let (Some(status), Some(elapsed)) = (http, elapsed) {
            return Outcome::Http(status, elapsed);
        }
    }
    Outcome::Failed(
        curl_failure(code, connect, via_proxy),
        "系统 curl 未成功收到完整响应头".into(),
    )
}

fn curl_failure(
    code: Option<i32>,
    connect: Option<u16>,
    via_proxy: Option<bool>,
) -> ProbeFailureKind {
    use ProbeFailureKind::{Certificate, Connection, Other, ProxyConnection, Timeout};
    match code {
        Some(28) => Timeout,
        Some(51 | 58 | 60 | 77 | 83 | 91) => Certificate,
        _ if connect.is_some_and(|status| !(200..300).contains(&status)) => ProxyConnection,
        Some(5 | 97) => ProxyConnection,
        Some(7) if via_proxy == Some(true) => ProxyConnection,
        Some(6 | 7) => Connection,
        _ => Other,
    }
}

fn process_error(stage: &str, error: &io::Error) {
    tracing::error!(event = "proxy_latency_curl_failed", stage, error_type = ?error.kind(),
        error_code = error.raw_os_error(), "系统 curl 操作失败");
}

enum Outcome {
    Http(u16, Duration),
    Failed(ProbeFailureKind, Cow<'static, str>),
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
