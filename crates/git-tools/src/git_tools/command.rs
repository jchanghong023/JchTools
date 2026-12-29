//! git 子进程执行、输出整理与配置读取（G-04/G-05/G-14）。
use anyhow::{bail, Context as _, Result};
use std::{
    cell::OnceCell,
    path::{Path, PathBuf},
    process::Command,
};

use jchtools_file_core::{
    control::Control,
    process::{self, CapturedOutput},
};

#[cfg(test)]
mod tests;

/// 按系统 PATH 顺序解析 git.exe 的绝对路径；
/// 跳过空目录和相对目录，避免当前仓库内同名程序劫持。
pub fn find_git() -> Result<PathBuf> {
    find_git_with_path(|| jchtools_foundation::logging::environment_var("PATH"))
}

fn find_git_with_path(read_path: impl FnOnce() -> Option<std::ffi::OsString>) -> Result<PathBuf> {
    let span = jchtools_foundation::logging::operation_span("git", "resolve_executable");
    let _entered = span.enter();
    let started = std::time::Instant::now();
    tracing::debug!(event = "git_resolve_started", "开始查找 Git 可执行程序");
    let result = (|| {
        if let Some(paths) = read_path() {
            if let Some(candidate) = resolve_git(std::env::split_paths(&paths)) {
                return Ok(candidate);
            }
        }
        bail!("找不到 git.exe：请安装 Git for Windows 并将其加入系统 PATH")
    })();
    if let Ok(path) = &result {
        tracing::info!(
            event = "git_resolve_completed", executable = %path.display(),
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "已找到 Git 可执行程序"
        );
    } else {
        tracing::error!(
            event = "git_resolve_failed",
            error_type = "executable_missing",
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "未找到 Git 可执行程序"
        );
    }
    result
}

/// 在 PATH 目录中按顺序找第一个含 `git.exe` 的绝对目录；相对目录跳过，
/// 避免当前仓库内同名程序劫持（纯选择逻辑，文件存在性除外）。
fn resolve_git(dirs: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    dirs.into_iter()
        .find(|directory| directory.is_absolute() && directory.join("git.exe").is_file())
        .map(|directory| directory.join("git.exe"))
}

/// 一次 Git 调用的归一化输出：生产实现由真实子进程填充，测试由脚本化
/// runner 填充，两者共用同一套成功/失败/截断判定。
#[derive(Debug, Clone, Default)]
pub(super) struct GitOutput {
    pub(super) success: bool,
    pub(super) code: Option<i32>,
    pub(super) stdout: Vec<u8>,
    pub(super) stderr: Vec<u8>,
    pub(super) stdout_truncated: bool,
    pub(super) stderr_truncated: bool,
}

impl GitOutput {
    fn from_captured(out: CapturedOutput) -> Self {
        Self {
            success: out.status.success(),
            code: out.status.code(),
            stdout: out.stdout,
            stderr: out.stderr,
            stdout_truncated: out.stdout_truncated,
            stderr_truncated: out.stderr_truncated,
        }
    }

    pub(super) fn truncation_note(&self) -> Option<String> {
        let which = match (self.stdout_truncated, self.stderr_truncated) {
            (true, true) => "stdout 与 stderr",
            (true, false) => "stdout",
            (false, true) => "stderr",
            _ => return None,
        };
        Some(format!(
            "子进程{which}输出不完整（超过捕获上限被截断，或子进程退出后管道未能排空、读取超时被放弃）"
        ))
    }
}

/// 只读检查可由多个 Git 命令组成；停止后不再启动下一条探测。
pub(super) struct Probe<'a>(pub(super) &'a dyn GitRunner, pub(super) &'a Control);

impl GitRunner for Probe<'_> {
    fn run(&self, cwd: &Path, args: &[&str]) -> Result<GitOutput> {
        self.1.check_cancelled()?;
        self.0.run(cwd, args)
    }

    fn recovery_file(&self, cwd: &Path) -> Result<PathBuf> {
        self.1.check_cancelled()?;
        self.0.recovery_file(cwd)
    }
}

/// Git 命令执行接缝：生产实现是真实子进程，测试替换为脚本化应答。
pub(super) trait GitRunner {
    fn run(&self, cwd: &Path, args: &[&str]) -> Result<GitOutput>;

    fn recovery_file(&self, cwd: &Path) -> Result<PathBuf>;

    fn run_reported(
        &self,
        cwd: &Path,
        args: &[&str],
        _proxy: Option<(&str, &str)>,
        label: &str,
        log: &dyn Fn(&str),
    ) -> Result<GitOutput> {
        let out = self.run(cwd, args)?;
        log_command_output(log, label, &out);
        Ok(out)
    }

    fn proxy_env(
        &self,
        _cwd: &Path,
        _remote: &str,
        _push: bool,
    ) -> Result<Option<(&'static str, String)>> {
        Ok(None)
    }

    /// 运行并要求退出码为 0，否则把 stderr 摘要并入错误（U-13 可定位）。
    fn run_ok(&self, cwd: &Path, args: &[&str]) -> Result<String> {
        let subcommand = args.first().copied().unwrap_or("");
        let out = self
            .run(cwd, args)
            .with_context(|| format!("执行 git {subcommand} 失败"))?;
        if !out.success {
            bail!(
                "git {subcommand} 失败（退出码 {}）：{}",
                out.code.unwrap_or(-1),
                summarize(&output_text(&out.stderr), &output_text(&out.stdout))
            );
        }
        if let Some(note) = out.truncation_note() {
            bail!("git {subcommand} 输出不完整：{note}；拒绝解析");
        }
        Ok(output_text(&out.stdout))
    }

    /// 网络类 git 命令（fetch / push）：检查取消，按 G-17 补充系统代理缺省值。
    fn run_network(
        &self,
        cwd: &Path,
        remote: &str,
        args: &[&str],
        control: &Control,
        log: &dyn Fn(&str),
    ) -> Result<GitOutput> {
        let operation = jchtools_foundation::logging::operation_span("git", "network");
        let _entered = operation.enter();
        let stage = command_stage(args);
        let started = std::time::Instant::now();
        control.check_cancelled().inspect_err(|_| {
            tracing::warn!(
                event = "git_network_cancelled",
                stage = "before_command",
                "Git 网络操作启动前已停止"
            );
        }).context(NetworkNotStarted)?;
        tracing::info!(
            event = "git_network_started",
            stage,
            route = "delegated_to_git",
            "开始 Git 网络操作"
        );
        let result = (|| {
            let push = args.first() == Some(&"push");
            let proxy = self.proxy_env(cwd, remote, push).context(NetworkNotStarted)?;
            control.check_cancelled().context(NetworkNotStarted)?;
            self.run_reported(
                cwd,
                args,
                proxy
                    .as_ref()
                    .map(|(name, endpoint)| (*name, endpoint.as_str())),
                if push { "git push" } else { "git fetch" },
                log,
            )
        })();
        match &result {
            Ok(out) if out.success => tracing::info!(
                event = "git_network_completed",
                stage,
                exit_code = out.code,
                elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
                "Git 网络操作成功"
            ),
            Ok(out) => tracing::warn!(
                event = "git_network_failed",
                stage,
                error_type = "nonzero_exit",
                reason = git_failure_hint(&out.stderr),
                exit_code = out.code,
                elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
                "Git 网络操作失败"
            ),
            Err(_) => tracing::warn!(
                event = "git_network_failed",
                stage,
                error_type = if control.is_cancelled() {
                    "cancelled"
                } else {
                    "subprocess_error"
                },
                elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
                "Git 网络操作未完成"
            ),
        }
        result
    }
}

#[derive(Debug)]
pub(super) struct NetworkNotStarted;

impl std::fmt::Display for NetworkNotStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("未启动 Git 网络命令")
    }
}

/// 生产 runner：真实 Git 子进程（无 shell，继承用户配置与环境）。
pub(super) struct ProcessGit<'a> {
    exe: &'a Path,
    recovery_file: OnceCell<PathBuf>,
}

impl<'a> ProcessGit<'a> {
    pub(super) fn new(exe: &'a Path) -> Self {
        Self { exe, recovery_file: OnceCell::new() }
    }
}

impl GitRunner for ProcessGit<'_> {
    fn run(&self, cwd: &Path, args: &[&str]) -> Result<GitOutput> {
        run_git(self.exe, cwd, args, None, None)
    }

    fn recovery_file(&self, cwd: &Path) -> Result<PathBuf> {
        if let Some(file) = self.recovery_file.get() {
            return Ok(file.clone());
        }
        let file = super::status::git_dir(self, cwd)?.join(super::recovery::STATE_FILE);
        let _ = self.recovery_file.set(file.clone());
        Ok(file)
    }

    fn run_reported(
        &self,
        cwd: &Path,
        args: &[&str],
        proxy: Option<(&str, &str)>,
        label: &str,
        log: &dyn Fn(&str),
    ) -> Result<GitOutput> {
        let mut reporter = OutputReporter::new(label, log);
        let result = run_git(self.exe, cwd, args, proxy, Some(&mut reporter));
        reporter.finish();
        if let Ok(out) = &result {
            if let Some(note) = out.truncation_note() {
                log(&format!("{label}：{note}"));
            }
        }
        result
    }

    fn proxy_env(
        &self,
        cwd: &Path,
        remote: &str,
        push: bool,
    ) -> Result<Option<(&'static str, String)>> {
        super::proxy::environment(self, cwd, remote, push)
    }
}

fn command_stage(args: &[&str]) -> &'static str {
    match args.first().copied() {
        Some("rev-parse") => "rev_parse",
        Some("symbolic-ref") => "symbolic_ref",
        Some("config") => "config",
        Some("status") => "status",
        Some("diff") => "diff",
        Some("diff-tree") => "diff_tree",
        Some("rev-list") => "rev_list",
        Some("remote") => "remote",
        Some("add") => "add",
        Some("commit") => "commit",
        Some("push") => "push",
        Some("fetch") => "fetch",
        Some("merge") => "merge",
        _ => "other",
    }
}

/// 只从固定的 Git 诊断标记推断类别，不把终端输出或远端正文写入诊断。
fn git_failure_hint(stderr: &[u8]) -> &'static str {
    let contains = |needle: &[u8]| {
        stderr
            .windows(needle.len())
            .any(|part| part.eq_ignore_ascii_case(needle))
    };
    if contains(b"authentication failed") || contains(b"permission denied (publickey)") {
        "authentication"
    } else if contains(b"could not resolve host") || contains(b"could not resolve hostname") {
        "dns"
    } else if contains(b"certificate problem") || contains(b"host key verification failed") {
        "peer_identity"
    } else if contains(b"non-fast-forward") || contains(b"fetch first") {
        "remote_ref_moved"
    } else if contains(b"remote rejected") {
        "remote_rejected"
    } else if contains(b"index.lock") {
        "index_lock"
    } else if contains(b"not a git repository") {
        "not_a_repository"
    } else if contains(b"unable to access") || contains(b"connection timed out") {
        "transport"
    } else {
        "unclassified"
    }
}

fn run_git(
    git: &Path,
    cwd: &Path,
    args: &[&str],
    proxy: Option<(&str, &str)>,
    reporter: Option<&mut OutputReporter<'_>>,
) -> Result<GitOutput> {
    let operation = jchtools_foundation::logging::operation_span("git", "command");
    let _entered = operation.enter();
    let stage = command_stage(args);
    let started = std::time::Instant::now();
    let request_id = jchtools_foundation::logging::new_operation_id();
    let request_span = tracing::info_span!("git_request", request_id = %request_id, attempt = 1);
    let _request_entered = request_span.enter();
    tracing::debug!(event = "git_command_started", request_id, attempt = 1, stage,
        executable = %git.display(), cwd = %cwd.display(),
        proxy_override = proxy.map(|(name, _)| name).unwrap_or("none"),
        argument_count = args.len(),
        timeout = "none", "开始执行 Git 子命令");
    let mut command = Command::new(git);
    // G-04/G-05：porcelain 输出的文件名按字面匹配，避免 pathspec 通配语义
    // 导致错误暂存兄弟文件；使用 Git 参数，不改用户环境或配置。
    command
        .arg("--literal-pathspecs")
        .args(args)
        .current_dir(cwd);
    if let Some((variable, endpoint)) = proxy {
        // G-17：仅设置本条 HTTP(S) 命令的缺省代理，不改宿主环境或 Git 配置。
        command.env(variable, endpoint);
    }
    jchtools_foundation::logging::child_environment(&command, &request_id);
    // G-15：停止只在命令边界生效，不能因宿主 deadline 强杀 Git/hook/filter。
    let result = match reporter {
        Some(reporter) => process::run_to_completion_reporting(
            &mut command,
            &mut |stderr, bytes| reporter.receive(stderr, bytes),
        ),
        None => process::run_to_completion(&mut command),
    }
    .map(GitOutput::from_captured);
    match &result {
        Ok(out) if out.success => tracing::debug!(
            event = "git_command_completed",
            request_id,
            attempt = 1,
            stage,
            exit_code = out.code,
            stdout_bytes = out.stdout.len(),
            stderr_bytes = out.stderr.len(),
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "Git 子命令成功"
        ),
        Ok(out) => tracing::warn!(
            event = "git_command_failed",
            request_id,
            attempt = 1,
            stage,
            error_type = "nonzero_exit",
            reason = git_failure_hint(&out.stderr),
            exit_code = out.code,
            stdout_bytes = out.stdout.len(),
            stderr_bytes = out.stderr.len(),
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "Git 子命令返回失败状态"
        ),
        Err(_) => tracing::warn!(
            event = "git_command_failed",
            request_id,
            attempt = 1,
            stage,
            error_type = "subprocess_error",
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "Git 子命令执行失败，详见子进程阶段"
        ),
    }
    result
}

pub(super) fn output_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// 失败摘要：优先 stderr，保留完整阶段的可读上下文（G-14）。
pub(super) fn summarize(stderr: &str, stdout: &str) -> String {
    let pick = |text: &str| {
        text.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .take(8)
            .collect::<Vec<_>>()
            .join(" | ")
    };
    let chosen = pick(stderr);
    if chosen.is_empty() {
        pick(stdout)
    } else {
        chosen
    }
}

/// 有界截断（F14/G-14）：单条日志保留的最多字符数，防止异常巨大的 git 输出
/// 刷爆界面日志容量。
pub(super) fn bounded_text(text: &str) -> String {
    if text.chars().count() > UI_OUTPUT_LIMIT {
        let mut cut: String = text.chars().take(UI_OUTPUT_LIMIT).collect();
        cut.push_str("\n…（输出过长，已截断）");
        cut
    } else {
        text.to_owned()
    }
}

/// 把一次 git 命令的真实输出整理成日志条目（F14/G-14：成功路径也必须采集真实
/// stdout/stderr，不能只记命令文本）。两流都为空时返回 None（git add 成功通常
/// 无输出，不产生空条目）。
pub(super) fn output_log_entry(stdout: &str, stderr: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if !stdout.trim().is_empty() {
        parts.push(format!("stdout：\n{}", bounded_text(stdout)));
    }
    if !stderr.trim().is_empty() {
        parts.push(format!("stderr：\n{}", bounded_text(stderr)));
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}

const UI_OUTPUT_LIMIT: usize = 2000;

struct OutputReporter<'a> {
    label: &'a str,
    log: &'a dyn Fn(&str),
    streams: [StreamOutput; 2],
}

#[derive(Default)]
struct StreamOutput {
    incomplete: Vec<u8>,
    shown: usize,
    truncated: bool,
}

impl<'a> OutputReporter<'a> {
    fn new(label: &'a str, log: &'a dyn Fn(&str)) -> Self {
        Self { label, log, streams: [StreamOutput::default(), StreamOutput::default()] }
    }

    fn receive(&mut self, stderr: bool, bytes: &[u8]) {
        self.receive_inner(stderr, bytes, false);
    }

    fn finish(&mut self) {
        self.receive_inner(false, &[], true);
        self.receive_inner(true, &[], true);
    }

    fn receive_inner(&mut self, stderr: bool, bytes: &[u8], finished: bool) {
        let stream = &mut self.streams[usize::from(u8::from(stderr))];
        if stream.truncated {
            return;
        }
        let mut pending = std::mem::take(&mut stream.incomplete);
        let bytes = if pending.is_empty() {
            bytes
        } else {
            pending.extend_from_slice(bytes);
            &pending
        };
        let end = if finished {
            bytes.len()
        } else {
            // 一个读取块可能在 UTF-8 字符中间结束，保留未完整的最后几个字节。
            bytes.utf8_chunks().last().map_or(bytes.len(), |chunk| {
                let invalid = chunk.invalid();
                if std::str::from_utf8(invalid).is_err_and(|error| error.error_len().is_none()) {
                    bytes.len() - invalid.len()
                } else {
                    bytes.len()
                }
            })
        };
        stream.incomplete.extend_from_slice(&bytes[end..]);
        let text = String::from_utf8_lossy(&bytes[..end]);
        let remaining = UI_OUTPUT_LIMIT - stream.shown;
        let cutoff = text.char_indices().nth(remaining).map(|(index, _)| index);
        let shown = &text[..cutoff.unwrap_or(text.len())];
        stream.shown += shown.chars().count();
        stream.truncated = cutoff.is_some();
        if !shown.is_empty() || stream.truncated {
            let name = if stderr { "stderr" } else { "stdout" };
            let note = if stream.truncated { "\n…（输出过长，已截断）" } else { "" };
            (self.log)(&format!("{} 输出：\n{name}：\n{shown}{note}", self.label));
        }
    }
}

/// 把一次 git 命令的真实输出按「{label} 输出：」条目写入界面日志（F14/G-14）。
/// 内部复用 [`output_log_entry`]：两流都为空时不记条目（如 add 成功通常无输出）。
pub(super) fn log_command_output(log: &dyn Fn(&str), label: &str, out: &GitOutput) {
    let stdout = output_text(&out.stdout);
    let stderr = output_text(&out.stderr);
    if let Some(entry) = output_log_entry(&stdout, &stderr) {
        (log)(&format!("{label} 输出：\n{entry}"));
    }
}

/// F10/P-03/G-08：读取可选的合并配置项。未设置（或读取失败）返回 None——预检只
/// 拒绝明确配置出的危险形态，读取不到按未设置处理，不因此拒绝正常仓库。
pub(super) fn config_get_opt(git: &dyn GitRunner, root: &Path, key: &str) -> Option<String> {
    let out = git.run(root, &["config", "--get", key]).ok()?;
    if !out.success {
        return None;
    }
    let value = output_text(&out.stdout).trim().to_owned();
    (!value.is_empty()).then_some(value)
}

/// 安全门的布尔配置读取：只把 Git 明确报告的未设置当作关闭。
pub(super) fn git_bool_setting(git: &dyn GitRunner, root: &Path, key: &str) -> Result<bool> {
    let out = git.run(root, &["config", "--bool", "--get", key])?;
    match (out.success, out.code, out.truncation_note(), output_text(&out.stdout).trim()) {
        (true, _, None, "true") => Ok(true),
        (true, _, None, "false") | (false, Some(1), None, "") if out.stderr.is_empty() => Ok(false),
        _ => bail!("无法核对 Git 配置 {key}：{}", summarize(&output_text(&out.stderr), &output_text(&out.stdout))),
    }
}

/// 读取 Git 布尔配置，由 Git 规范化 yes/on/1 等真值同义词。
pub(super) fn config_get_bool(git: &dyn GitRunner, root: &Path, key: &str) -> Option<bool> {
    let out = git.run(root, &["config", "--bool", "--get", key]).ok()?;
    if !out.success {
        return None;
    }
    match output_text(&out.stdout).trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}
