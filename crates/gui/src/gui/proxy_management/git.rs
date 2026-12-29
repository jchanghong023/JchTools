//! PM-05 / PM-06：真实 Git 配置，以 Git 本身解析作用域、来源和目标覆盖。
use jchtools_foundation::{logging, proxy_config::normalize_proxy, system_proxy::SystemProxy};
use std::{
    os::windows::process::CommandExt as _,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::Instant,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const PROXY_KEY: &str = "http.proxy";

#[derive(Debug)]
pub(super) struct Value {
    scope: String,
    origin: String,
    pub(super) text: String,
}

pub(super) struct Global {
    pub(super) effective: Option<Value>,
    pub(super) editable: bool,
}

impl Value {
    pub(super) fn shown(&self) -> String {
        let scope = match self.scope.as_str() {
            "local" => "仓库本地",
            "worktree" => "工作区",
            "global" => "全局",
            "system" => "系统",
            "command" => "命令行临时",
            _ => "未知来源",
        };
        let value = if self.text.is_empty() {
            "（显式空值：不使用代理）"
        } else {
            &self.text
        };
        let source = if self.origin.is_empty() {
            scope.to_owned()
        } else {
            format!("{scope} {}", self.origin)
        };
        format!("{value}（{source}）")
    }
}

pub(super) struct Git<R = fn(&mut Command) -> std::io::Result<Output>> {
    exe: PathBuf,
    home: PathBuf,
    execute: R,
}

impl Git {
    pub(super) fn find() -> Result<Self, String> {
        Self::find_with(
            || jchtools_git_tools::git_tools::find_git().map_err(|error| error.to_string()),
            || logging::environment_var("USERPROFILE"),
        )
    }

    fn find_with(
        locate: impl FnOnce() -> Result<PathBuf, String>,
        profile: impl FnOnce() -> Option<std::ffi::OsString>,
    ) -> Result<Self, String> {
        let exe = locate()?;
        let home = profile()
            .map(PathBuf::from)
            .ok_or_else(|| "找不到当前用户的主目录".to_owned())?;
        Ok(Self::with_executor(exe, home, Command::output))
    }
}

impl<R: Fn(&mut Command) -> std::io::Result<Output>> Git<R> {
    pub(super) fn with_executor(exe: PathBuf, home: PathBuf, execute: R) -> Self {
        Self { exe, home, execute }
    }

    pub(super) fn global(&self) -> Result<Global, String> {
        let mut values = self.global_values()?;
        let editable = self.user_files(&values).is_some();
        Ok(Global {
            effective: values.pop(),
            editable,
        })
    }

    fn global_values(&self) -> Result<Vec<Value>, String> {
        // --global 只选一个文件；让 Git 按正常顺序加载 XDG、用户配置及包含项，再筛选作用域。
        let args = [
            "config",
            "--includes",
            "--null",
            "--show-origin",
            "--show-scope",
            "--get-all",
            PROXY_KEY,
        ];
        tracing::info!(
            event = "git_proxy_global_read",
            key = PROXY_KEY,
            includes = true,
            "按 Git 配置顺序读取全部代理值，仅采用最后一个全局值"
        );
        let values = self.run(&self.home, &args, "config_get")
            .and_then(|text| parse_global_values(&text))
            .inspect_err(|error| {
                tracing::warn!(event = "git_proxy_global_read_failed", %error, "无法确认 Git 全局代理");
            })?;
        let effective = values.last();
        tracing::info!(
            event = "git_proxy_global_result",
            key = PROXY_KEY,
            count = values.len(),
            source = effective.map(|item| logging::safe_error(&item.origin)),
            explicit_empty = effective.is_some_and(|item| item.text.is_empty()),
            endpoint = effective
                .and_then(|item| normalize_proxy(&item.text))
                .map(|url| logging::safe_endpoint(&url)),
            "已筛选 Git 全局代理"
        );
        Ok(values)
    }

    fn user_files(&self, values: &[Value]) -> Option<Vec<PathBuf>> {
        if values.is_empty() {
            return Some(Vec::new());
        }
        let home = self.home.canonicalize().ok()?;
        let mut files = Vec::new();
        for value in values {
            let path = user_file(&home, &self.home, value)?;
            if let Some(index) = files.iter().position(|previous| *previous == path) {
                files.remove(index);
            }
            files.push(path);
        }
        Some(files)
    }

    pub(super) fn save(&self, raw: &str) -> Result<(), String> {
        let value = raw.trim();
        if !value.is_empty() && normalize_proxy(value).is_none() {
            return Err("Git 代理地址不正确，应形如 主机:端口 或 http://主机:端口".to_owned());
        }
        let old = self.global_values()?;
        let files = self
            .user_files(&old)
            .ok_or_else(|| "不能确认 Git 配置文件属于当前用户的全局代理设置，只读。".to_owned())?;
        let safe = |value: &str| normalize_proxy(value).map(|url| logging::safe_endpoint(&url));
        tracing::info!(
            event = "git_proxy_save_requested",
            key = PROXY_KEY,
            old_present = !old.is_empty(),
            old_endpoint = old.last().and_then(|old| safe(&old.text)),
            new_present = !value.is_empty(),
            new_endpoint = safe(value),
            "准备修改 Git 全局代理"
        );
        if value.is_empty() {
            for file in &files {
                self.run_file(file, &["--unset-all", PROXY_KEY], "config_unset")?;
            }
        } else if let Some(file) = files.last() {
            self.run_file(file, &["--replace-all", PROXY_KEY, value], "config_set")?;
        } else {
            self.run(
                &self.home,
                &["config", "--global", "--replace-all", PROXY_KEY, value],
                "config_set",
            )?;
        }
        let after = self.global()?.effective;
        let wanted = (!value.is_empty()).then_some(value);
        let effective = after.as_ref().map(|item| item.text.as_str());
        tracing::info!(
            event = "git_proxy_save_verified",
            key = PROXY_KEY,
            matched = effective == wanted,
            effective_present = effective.is_some(),
            effective_endpoint = effective.and_then(safe),
            effective_source = after.as_ref().map(|item| logging::safe_error(&item.origin)),
            effective_scope = after.as_ref().map(|item| item.scope.as_str()),
            "已核对 Git 全局代理实际生效值"
        );
        if effective != wanted {
            return Err("Git 全局代理复核不符，可能被其他全局配置或包含文件覆盖；请查看页面显示的生效来源。".to_owned());
        }
        Ok(())
    }

    pub(super) fn repo_result(&self, path: &Path) -> Result<String, String> {
        if !path.is_dir() {
            return Err(format!("路径不存在或不是文件夹：{}", path.display()));
        }
        self.run(path, &["rev-parse", "--git-dir"], "repo_path")?;
        let remote = self.default_remote(path)?;
        let output = if remote == "." {
            ".".to_owned()
        } else {
            self.run(path, &["remote", "get-url", "--", &remote], "remote_get_url")?
        };
        let url = output.trim();
        let scheme = remote_scheme(url);
        tracing::info!(
            event = "git_proxy_remote_result",
            remote = %logging::safe_error(&remote),
            scheme,
            endpoint = url.contains("://").then(|| logging::safe_endpoint(url)),
            found = !url.is_empty(),
            "已读取仓库默认远程地址"
        );
        if url.is_empty() {
            let value = self.read(path, PROXY_KEY, None)?;
            return Ok(format!(
                "未读取到远程 {remote}。仓库通用代理：{}",
                shown(value.as_ref())
            ));
        }
        let summary = format!("远程 {remote}：{}（{scheme}）", display_remote(url));
        let remote_key = format!("remote.{remote}.proxy");
        let value = if remote == "." {
            self.read(path, PROXY_KEY, None)?
        } else {
            match self.read(path, &remote_key, None)? {
                Some(value) => Some(value),
                None if matches!(scheme, "HTTP" | "HTTPS") => {
                    self.read(path, PROXY_KEY, Some(url))?
                }
                None => self.read(path, PROXY_KEY, None)?,
            }
        };
        let proxy = value.as_ref().map_or_else(
            || {
                if matches!(scheme, "HTTP" | "HTTPS") {
                    "无 Git 专用代理；由命令行环境变量决定。".to_owned()
                } else {
                    "无 Git 专用 HTTP 代理。".to_owned()
                }
            },
            |value| {
                format!(
                    "该远程的 Git 代理配置：{}；最终选路仍受适用例外影响。",
                    value.shown()
                )
            },
        );
        let notice = match scheme {
            "SSH" => "\nHTTP 代理配置对 SSH 不生效。",
            "HTTP" | "HTTPS" => "",
            _ => "\n不按 HTTP(S) 代理配置判断。",
        };
        Ok(format!("{summary}\n{proxy}{notice}"))
    }

    fn default_remote(&self, cwd: &Path) -> Result<String, String> {
        let branch = self.run(cwd, &["symbolic-ref", "--quiet", "HEAD"], "branch")?;
        if let Some(branch) = branch.trim_end().strip_prefix("refs/heads/") {
            let key = format!("branch.{branch}.remote");
            let remote = self.run(cwd, &["config", "--get", &key], "config_get")?;
            let remote = remote.trim_end_matches(['\r', '\n']);
            if !remote.is_empty() {
                tracing::info!(event = "git_proxy_remote_selection", source = "branch",
                    remote = %logging::safe_error(remote), "从当前分支选择默认远程");
                return Ok(remote.to_owned());
            }
        }

        let output = self.run(cwd, &["remote"], "remote_list")?;
        let mut remotes = output.lines().filter(|line| !line.is_empty());
        let sole = remotes.next().filter(|_| remotes.next().is_none());
        let remote = sole.unwrap_or("origin");
        tracing::info!(event = "git_proxy_remote_selection",
            source = if sole.is_some() { "sole_remote" } else { "default_origin" },
            remote = %logging::safe_error(remote), "按 Git 默认规则选择远程");
        Ok(remote.to_owned())
    }

    fn read(&self, cwd: &Path, key: &str, url: Option<&str>) -> Result<Option<Value>, String> {
        if let Some(url) = url {
            let args = ["config", "--show-scope", "--get-urlmatch", key, url];
            self.run(cwd, &args, "config_get")
                .and_then(|output| parse_urlmatch_value(&output))
        } else {
            let args = ["config", "--show-origin", "--show-scope", "--get", key];
            self.run(cwd, &args, "config_get")
                .and_then(|output| parse_scoped_value(&output))
        }
    }

    fn run_file(&self, file: &Path, args: &[&str], stage: &'static str) -> Result<String, String> {
        let file = file.to_str().ok_or("无法识别 Git 配置文件路径")?;
        tracing::info!(event = "git_proxy_file_write", source = %logging::safe_error(file), stage,
            key = PROXY_KEY, "修改已确认的用户全局配置文件");
        let mut command = vec!["config", "--file", file];
        command.extend_from_slice(args);
        self.run(&self.home, &command, stage)
    }

    fn run(&self, cwd: &Path, args: &[&str], stage: &'static str) -> Result<String, String> {
        run_git_local(&self.exe, cwd, args, stage, &self.execute)
    }
}

fn user_file(home: &Path, cwd: &Path, value: &Value) -> Option<PathBuf> {
    if value.scope != "global" {
        return None;
    }
    let file = cwd
        .join(value.origin.strip_prefix("file:")?)
        .canonicalize()
        .ok()?;
    let relative = file.strip_prefix(home).ok()?;
    let repo_metadata = relative
        .components()
        .any(|part| part.as_os_str().eq_ignore_ascii_case(".git"));
    let repo_config = relative.file_name().is_some_and(|name| {
        name.eq_ignore_ascii_case("config.worktree")
            || (name.eq_ignore_ascii_case("config")
                && file.parent().is_some_and(|dir| dir.join("HEAD").exists()))
    });
    (!repo_metadata && !repo_config && file.is_file() && file.to_str().is_some()).then_some(file)
}

fn parse_global_values(output: &str) -> Result<Vec<Value>, String> {
    if output.is_empty() {
        return Ok(Vec::new());
    }
    let malformed = || "无法读取 Git 全局配置值的来源".to_owned();
    let mut fields = output.strip_suffix('\0').ok_or_else(malformed)?.split('\0');
    let mut values = Vec::new();
    while let Some(scope) = fields.next() {
        let origin = fields.next().ok_or_else(malformed)?;
        let text = fields.next().ok_or_else(malformed)?;
        if scope != "global" {
            continue;
        }
        values.push(Value {
            scope: scope.into(),
            origin: origin.into(),
            text: text.into(),
        });
    }
    Ok(values)
}

pub(super) fn shown(value: Option<&Value>) -> String {
    value.map_or_else(|| "未配置".to_owned(), Value::shown)
}

pub(super) fn system_endpoint(proxy: &SystemProxy) -> Result<String, &'static str> {
    let unavailable = if !super::system_readable(proxy) {
        "无法读取 Windows 系统代理设置"
    } else if proxy.manual_proxy_enabled() {
        super::SYSTEM_PROXY_NO_ENDPOINT
    } else {
        "系统代理未开启"
    };
    if !super::has_sync_endpoint(proxy) {
        return Err(unavailable);
    }
    let http = proxy.proxy_for_scheme("http").ok_or(unavailable)?;
    let https = proxy.proxy_for_scheme("https").ok_or(unavailable)?;
    let http_key = normalize_proxy(http).ok_or("Windows 系统代理地址不正确")?;
    if Some(http_key.as_str()) != normalize_proxy(https).as_deref() {
        return Err("Windows 对 HTTP 和 HTTPS 使用不同的代理；请为 Git 手动选择一个。");
    }
    Ok(http.to_owned())
}

fn run_git_local(
    git: &Path,
    cwd: &Path,
    args: &[&str],
    stage: &'static str,
    execute: impl FnOnce(&mut Command) -> std::io::Result<Output>,
) -> Result<String, String> {
    let request_id = logging::new_operation_id();
    let _span = tracing::info_span!("git_proxy_request", %request_id, attempt = 1, stage).entered();
    let started = Instant::now();
    tracing::info!(event = "git_proxy_command_started", executable = %git.display(), cwd = %cwd.display(), "开始读取或修改 Git 代理配置");
    let mut command = Command::new(git);
    command
        .args(args)
        .current_dir(cwd)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_CONFIG")
        .creation_flags(CREATE_NO_WINDOW);
    let output = execute(&mut command).map_err(|error| {
        tracing::error!(
            event = "git_proxy_start_failed",
            os_error = error.raw_os_error(),
            elapsed_ms = logging::elapsed_ms(started),
            "Git 未能启动"
        );
        format!("启动 Git 失败：{error}")
    })?;
    let code = output.status.code();
    let missing = matches!(
        (code, stage),
        (Some(1), "config_get" | "branch") | (Some(2), "remote_get_url")
    );
    let success = output.status.success();
    tracing::info!(
        event = "git_proxy_command_completed",
        exit_code = code,
        success,
        missing,
        stdout_bytes = output.stdout.len(),
        stderr_bytes = output.stderr.len(),
        elapsed_ms = logging::elapsed_ms(started),
        "Git 代理配置调用结束"
    );
    if missing {
        return Ok(String::new());
    }
    if !success {
        return Err(format!(
            "Git {stage} 未完成（退出码 {}）",
            code.map_or_else(|| "未知".into(), |code| code.to_string())
        ));
    }
    String::from_utf8(output.stdout).map_err(|_| "Git 返回了无法识别的文本".to_owned())
}

pub(super) fn parse_scoped_value(output: &str) -> Result<Option<Value>, String> {
    if output.is_empty() {
        return Ok(None);
    }
    let record = output
        .strip_suffix("\r\n")
        .or_else(|| output.strip_suffix('\n'))
        .unwrap_or(output);
    let mut fields = record.splitn(3, '\t');
    match (fields.next(), fields.next(), fields.next()) {
        (Some(scope), Some(origin), Some(text)) => Ok(Some(Value {
            scope: scope.into(),
            origin: origin.into(),
            text: text.into(),
        })),
        _ => Err("无法读取 Git 配置值的来源".to_owned()),
    }
}

/// `--show-scope --get-urlmatch` 在真实 Git 中只输出 `scope<TAB>value`；`--show-origin`
/// 不支持与 `--get-urlmatch` 组合（Git 会直接以 129 退出），因此这里不承诺来源文件。
pub(super) fn parse_urlmatch_value(output: &str) -> Result<Option<Value>, String> {
    if output.is_empty() {
        return Ok(None);
    }
    let record = output
        .strip_suffix("\r\n")
        .or_else(|| output.strip_suffix('\n'))
        .unwrap_or(output);
    match record.split_once('\t') {
        Some((scope, text)) if !scope.is_empty() => Ok(Some(Value {
            scope: scope.into(),
            origin: String::new(),
            text: text.into(),
        })),
        _ => Err("无法读取 Git 配置值的来源".to_owned()),
    }
}

fn display_remote(url: &str) -> String {
    if url.contains("://") {
        logging::safe_url(url)
    } else {
        let without_user = url.rsplit_once('@').map_or(url, |(_, rest)| rest);
        logging::safe_error(without_user)
    }
}

fn remote_scheme(url: &str) -> &str {
    if let Some((scheme, _)) = url.split_once("://") {
        return match scheme.to_ascii_lowercase().as_str() {
            "http" => "HTTP",
            "https" => "HTTPS",
            "ssh" | "git+ssh" | "ssh+git" => "SSH",
            "git" => "Git 协议",
            "file" => "文件",
            _ => "其他协议",
        };
    }
    if let Some((host, _)) = url.split_once(':') {
        if !host.contains(['/', '\\'])
            && (host.len() != 1 || !host.as_bytes()[0].is_ascii_alphabetic())
        {
            return "SSH";
        }
    }
    "本地路径"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, collections::VecDeque, os::windows::process::ExitStatusExt};

    fn output(code: u32, stdout: impl Into<Vec<u8>>) -> std::io::Result<Output> {
        Ok(Output {
            status: std::process::ExitStatus::from_raw(code),
            stdout: stdout.into(),
            stderr: Vec::new(),
        })
    }

    type Step<'a> = (&'a [&'a str], std::io::Result<Output>);

    fn scripted_git<'a>(
        home: &Path,
        steps: impl IntoIterator<Item = Step<'a>>,
    ) -> Git<impl Fn(&mut Command) -> std::io::Result<Output> + 'a> {
        let steps = RefCell::new(steps.into_iter().collect::<VecDeque<_>>());
        Git {
            exe: PathBuf::from("git.exe"),
            home: home.into(),
            execute: move |command: &mut Command| {
                let matches = |expected: &[&str]| {
                    command.get_args().eq(expected.iter().copied().map(std::ffi::OsStr::new))
                };
                let mut steps = steps.borrow_mut();
                if steps.front().is_some_and(|(expected, _)| matches(expected)) {
                    return steps.pop_front().unwrap().1;
                }
                if matches(HEAD) {
                    return output(1, []);
                }
                if matches(REMOTE_LIST) {
                    return output(0, "origin\nbackup\n");
                }
                panic!("不应执行额外 Git 操作：{:?}", command.get_args());
            },
        }
    }

    const GLOBAL_ALL: &[&str] = &[
        "config",
        "--includes",
        "--null",
        "--show-origin",
        "--show-scope",
        "--get-all",
        "http.proxy",
    ];
    const ROOT: &[&str] = &["rev-parse", "--git-dir"];
    const ORIGIN: &[&str] = &["remote", "get-url", "--", "origin"];
    const HEAD: &[&str] = &["symbolic-ref", "--quiet", "HEAD"];
    const REMOTE_LIST: &[&str] = &["remote"];
    const GET_REMOTE: &[&str] = &[
        "config",
        "--show-origin",
        "--show-scope",
        "--get",
        "remote.origin.proxy",
    ];

    #[test]
    fn saved_proxy_reports_include_override_instead_of_claiming_success() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("included.cfg");
        std::fs::write(&file, "").unwrap();
        let file = file.canonicalize().unwrap();
        let set: &[&str] = &[
            "config",
            "--file",
            file.to_str().unwrap(),
            "--replace-all",
            "http.proxy",
            "localhost:8080",
        ];
        let overridden = b"global\0file:included.cfg\0localhost:9090\0";
        let git = scripted_git(
            home.path(),
            [
                (GLOBAL_ALL, output(0, overridden.as_slice())),
                (set, output(0, [])),
                (GLOBAL_ALL, output(0, overridden.as_slice())),
            ],
        );
        assert!(git
            .save(" localhost:8080 ")
            .unwrap_err()
            .contains("包含文件覆盖"));

        let add: &[&str] = &[
            "config", "--global", "--replace-all", "http.proxy", "localhost:8080",
        ];
        let git = scripted_git(
            home.path(),
            [
                (GLOBAL_ALL, output(1, [])),
                (add, output(0, [])),
                (
                    GLOBAL_ALL,
                    output(0, b"global\0file:.gitconfig\0localhost:8080\0".as_slice()),
                ),
            ],
        );
        assert_eq!(git.save(" localhost:8080 "), Ok(()));
    }

    #[test]
    fn reset_clears_values_from_confirmed_user_includes_and_rejects_other_sources() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("included.cfg");
        std::fs::write(&file, "[http]\n\tproxy = localhost:9090\n").unwrap();
        let file = file.canonicalize().unwrap();
        let file = file.to_str().unwrap();
        let all = "global\0file:included.cfg\0localhost:9090\0";
        let unset = &["config", "--file", file, "--unset-all", "http.proxy"][..];
        let git = scripted_git(
            home.path(),
            [
                (GLOBAL_ALL, output(0, all)),
                (unset, output(0, [])),
                (GLOBAL_ALL, output(1, [])),
            ],
        );
        assert_eq!(git.save(""), Ok(()));

        let repo_git_dir = home.path().join("repo").join(".git");
        std::fs::create_dir_all(&repo_git_dir).unwrap();
        std::fs::write(repo_git_dir.join("config"), "[http]\n\tproxy = localhost:8888\n").unwrap();
        let outside = "global\0file:repo/.git/config\0localhost:8888\0";
        let git = scripted_git(home.path(), [(GLOBAL_ALL, output(0, outside))]);
        let config = git.global().unwrap();
        assert!(!config.editable);
        assert_eq!(config.effective.unwrap().text, "localhost:8888");
        let git = scripted_git(home.path(), [(GLOBAL_ALL, output(0, outside))]);
        assert!(git.save("").unwrap_err().contains("只读"));
    }

    #[test]
    fn global_proxy_follows_both_user_files_and_rechecks_after_clear() {
        let home = tempfile::tempdir().unwrap();
        let xdg = home.path().join(".config/git/config");
        let direct = home.path().join(".gitconfig");
        std::fs::create_dir_all(xdg.parent().unwrap()).unwrap();
        for file in [&xdg, &direct] {
            std::fs::write(file, "").unwrap();
        }
        let xdg = xdg.canonicalize().unwrap();
        let direct = direct.canonicalize().unwrap();
        let xdg_only = concat!(
            "system\0file:system.cfg\0system:80\0",
            "global\0file:.config/git/config\0xdg:8080\0",
            "local\0file:.git/config\0local:80\0",
            "worktree\0file:.git/config.worktree\0tree:80\0",
            "command\0command line:\0temporary:80\0"
        );
        let both = concat!(
            "global\0file:.config/git/config\0xdg:8080\0",
            "global\0file:.gitconfig\0home:9090\0",
            "local\0file:.git/config\0local:80\0"
        );
        let unset_xdg = &[
            "config",
            "--file",
            xdg.to_str().unwrap(),
            "--unset-all",
            "http.proxy",
        ][..];
        let unset_home = &[
            "config",
            "--file",
            direct.to_str().unwrap(),
            "--unset-all",
            "http.proxy",
        ][..];
        let git = scripted_git(
            home.path(),
            [
                (GLOBAL_ALL, output(0, xdg_only)),
                (GLOBAL_ALL, output(0, both)),
                (GLOBAL_ALL, output(0, both)),
                (unset_xdg, output(0, [])),
                (unset_home, output(0, [])),
                (GLOBAL_ALL, output(0, xdg_only)),
            ],
        );
        let global = git.global().unwrap();
        assert!(global.editable);
        assert_eq!(
            global.effective.unwrap().shown(),
            "xdg:8080（全局 file:.config/git/config）"
        );
        assert_eq!(
            git.global().unwrap().effective.unwrap().shown(),
            "home:9090（全局 file:.gitconfig）"
        );
        assert!(git.save("").is_err());
    }

    #[test]
    fn reset_removes_each_user_global_source_without_touching_other_files() {
        let home = tempfile::tempdir().unwrap();
        let direct = home.path().join(".gitconfig");
        let include = home.path().join("included.cfg");
        for file in [&direct, &include] {
            std::fs::write(file, "").unwrap();
        }
        let direct = direct.canonicalize().unwrap();
        let include = include.canonicalize().unwrap();
        let unset_direct = &["config", "--file", direct.to_str().unwrap(), "--unset-all", "http.proxy"][..];
        let unset_include = &["config", "--file", include.to_str().unwrap(), "--unset-all", "http.proxy"][..];
        let both = concat!(
            "global\0file:.gitconfig\0localhost:8080\0",
            "global\0file:included.cfg\0localhost:9090\0"
        );
        let git = scripted_git(
            home.path(),
            [
                (GLOBAL_ALL, output(0, both)),
                (unset_direct, output(0, [])),
                (unset_include, output(0, [])),
                (GLOBAL_ALL, output(1, [])),
            ],
        );
        assert_eq!(git.save(" "), Ok(()));
    }

    #[test]
    fn invalid_input_and_failed_reads_do_not_modify_global_configuration() {
        let git = scripted_git(Path::new("unused"), []);
        assert!(git
            .save("http://host:invalid")
            .unwrap_err()
            .contains("代理地址不正确"));

        let git = scripted_git(Path::new("unused"), [(GLOBAL_ALL, output(2, []))]);
        assert!(git.save("localhost:8080").unwrap_err().contains("退出码 2"));
        let git = scripted_git(Path::new("unused"), [(GLOBAL_ALL, output(0, [0xff]))]);
        assert!(git.global().err().unwrap().contains("无法识别的文本"));
        let git = scripted_git(
            Path::new("unused"),
            [(GLOBAL_ALL, Err(std::io::ErrorKind::NotFound.into()))],
        );
        assert!(git.global().err().unwrap().contains("启动 Git 失败"));
    }

    #[test]
    fn current_branch_remote_takes_precedence_and_shows_its_selected_policy() {
        let home = tempfile::tempdir().unwrap();
        let git = scripted_git(
            home.path(),
            [
                (ROOT, output(0, ".git\n")),
                (HEAD, output(0, "refs/heads/feature/topic\n")),
                (
                    &["config", "--get", "branch.feature/topic.remote"][..],
                    output(0, "upstream\n"),
                ),
                (
                    &["remote", "get-url", "--", "upstream"][..],
                    output(0, "git@example.invalid:repo\n"),
                ),
                (
                    &["config", "--show-origin", "--show-scope", "--get", "remote.upstream.proxy"][..],
                    output(0, "local\tfile:.git/config\thttp://upstream-proxy:8080\n"),
                ),
            ],
        );
        let result = git.repo_result(home.path()).unwrap();
        assert!(result.contains("远程 upstream") && result.contains("HTTP 代理配置对 SSH 不生效"));
        assert!(result.contains("upstream-proxy:8080") && result.contains("仓库本地"));
    }

    #[test]
    fn detached_head_uses_sole_remote_instead_of_assuming_origin() {
        let home = tempfile::tempdir().unwrap();
        let git = scripted_git(
            home.path(),
            [
                (ROOT, output(0, ".git\n")),
                (HEAD, output(1, [])),
                (REMOTE_LIST, output(0, "sole\n")),
                (
                    &["remote", "get-url", "--", "sole"][..],
                    output(0, "git@example.invalid:repo"),
                ),
                (
                    &["config", "--show-origin", "--show-scope", "--get", "remote.sole.proxy"][..],
                    output(0, "local\tfile:.git/config\tproxy:8080\n"),
                ),
            ],
        );
        let result = git.repo_result(home.path()).unwrap();
        assert!(result.contains("远程 sole") && result.contains("对 SSH 不生效"));
    }

    #[test]
    fn repository_prefers_explicit_remote_policy_then_matching_url() {
        let home = tempfile::tempdir().unwrap();
        let url = "https://example.invalid/repo";
        let url_match: &[&str] = &[
            "config",
            "--show-scope",
            "--get-urlmatch",
            "http.proxy",
            url,
        ];
        let git = scripted_git(
            home.path(),
            [
                (ROOT, output(0, ".git\n")),
                (ORIGIN, output(0, url)),
                (GET_REMOTE, output(0, "local\tfile:.git/config\t\n")),
            ],
        );
        let result = git.repo_result(home.path()).unwrap();
        assert!(result.contains("显式空值：不使用代理"));
        assert!(result.contains("仓库本地"));

        let git = scripted_git(
            home.path(),
            [
                (ROOT, output(0, ".git\n")),
                (ORIGIN, output(0, url)),
                (GET_REMOTE, output(1, [])),
                (url_match, output(0, "worktree\tlocalhost:8080\n")),
            ],
        );
        let result = git.repo_result(home.path()).unwrap();
        assert!(result.contains("localhost:8080（工作区）"));

        let git = scripted_git(
            home.path(),
            [
                (ROOT, output(0, ".git\n")),
                (ORIGIN, output(0, url)),
                (GET_REMOTE, output(1, [])),
                (url_match, output(1, [])),
            ],
        );
        assert!(git
            .repo_result(home.path())
            .unwrap()
            .contains("由命令行环境变量决定"));
    }

    #[test]
    fn absent_origin_reports_generic_policy_but_non_http_origins_ignore_it() {
        let home = tempfile::tempdir().unwrap();
        let common: &[&str] = &[
            "config",
            "--show-origin",
            "--show-scope",
            "--get",
            "http.proxy",
        ];
        let git = scripted_git(
            home.path(),
            [
                (ROOT, output(0, ".git\n")),
                (ORIGIN, output(2, [])),
                (
                    common,
                    output(0, "system\tfile:system.cfg\tlocalhost:8080\n"),
                ),
            ],
        );
        let result = git.repo_result(home.path()).unwrap();
        assert!(result.contains("未读取到远程 origin"));
        assert!(result.contains("localhost:8080（系统 file:system.cfg）"));

        const REPO_GET_REMOTE: &[&str] = &[
            "config",
            "--show-origin",
            "--show-scope",
            "--get",
            "remote.origin.proxy",
        ];
        for (url, expected) in [
            ("git@example.invalid:repo", "HTTP 代理配置对 SSH 不生效"),
            ("file:///repo", "不按 HTTP(S) 代理配置判断"),
        ] {
            let git = scripted_git(
                home.path(),
                [
                    (ROOT, output(0, ".git\n")),
                    (ORIGIN, output(0, url)),
                    (REPO_GET_REMOTE, output(1, [])),
                    (
                        common,
                        output(0, "local\tfile:.git/config\tlocalhost:9090\n"),
                    ),
                ],
            );
            let result = git.repo_result(home.path()).unwrap();
            assert!(result.contains(expected), "{result}");
            assert!(result.contains("localhost:9090（仓库本地 file:.git/config）"));
        }

        let git = scripted_git(
            home.path(),
            [
                (ROOT, output(0, ".git\n")),
                (ORIGIN, output(0, "git@example.invalid:repo")),
                (
                    REPO_GET_REMOTE,
                    output(0, "local\tfile:.git/config\tproxy.example:8888\n"),
                ),
            ],
        );
        let result = git.repo_result(home.path()).unwrap();
        assert!(result.contains("proxy.example:8888（仓库本地 file:.git/config）"));
        assert!(result.contains("HTTP 代理配置对 SSH 不生效"));

        let git = scripted_git(home.path(), []);
        assert!(git
            .repo_result(&home.path().join("missing"))
            .unwrap_err()
            .contains("路径不存在或不是文件夹"));
    }

    #[test]
    fn git_audit_distinguishes_include_override_from_a_failed_command() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("included.cfg");
        std::fs::write(&file, "").unwrap();
        let file = file.canonicalize().unwrap();
        let set: &[&str] = &[
            "config",
            "--file",
            file.to_str().unwrap(),
            "--replace-all",
            "http.proxy",
            "localhost:8080",
        ];
        let override_value = "global\0file:included.cfg\0proxy:9090\0";
        let git = scripted_git(
            home.path(),
            [
                (
                    GLOBAL_ALL,
                    output(
                        0,
                        "global\0file:included.cfg\0http://test:cfg-password@proxy:9090\0",
                    ),
                ),
                (set, output(0, [])),
                (GLOBAL_ALL, output(0, override_value)),
            ],
        );
        let (result, events) = super::super::audit::capture(|| git.save("localhost:8080"));
        assert!(result.unwrap_err().contains("包含文件覆盖"));
        let verified = events
            .iter()
            .find(|fields| fields.get("event") == Some("git_proxy_save_verified"))
            .unwrap();
        assert_eq!(verified.get("matched"), Some("false"));
        assert!(verified
            .get("effective_source")
            .unwrap()
            .contains("included.cfg"));
        assert!(verified
            .get("effective_endpoint")
            .unwrap()
            .contains("http://proxy:9090"));
        assert!(!events
            .iter()
            .any(|fields| fields.contains_value("cfg-password")));

        let git = scripted_git(
            Path::new("unused"),
            [(GLOBAL_ALL, Err(std::io::ErrorKind::PermissionDenied.into()))],
        );
        let (result, events) = super::super::audit::capture(|| git.save("localhost:8080"));
        assert!(result.unwrap_err().contains("启动 Git 失败"));
        assert!(events
            .iter()
            .any(|fields| fields.get("event") == Some("git_proxy_start_failed")));
        assert!(!events
            .iter()
            .any(|fields| fields.get("event") == Some("git_proxy_save_verified")));
    }

    #[test]
    fn repository_hides_remote_credentials_and_url_match_parses_scope_only() {
        let home = tempfile::tempdir().unwrap();
        let secret_url = "https://user:remote-secret@example.invalid/repo?token=query-secret";
        let url_match: &[&str] = &[
            "config",
            "--show-scope",
            "--get-urlmatch",
            "http.proxy",
            secret_url,
        ];
        let git = scripted_git(
            home.path(),
            [
                (ROOT, output(0, ".git\n")),
                (ORIGIN, output(0, secret_url)),
                (GET_REMOTE, output(1, [])),
                (url_match, output(0, "global\tlocalhost:8080\n")),
            ],
        );
        let result = git.repo_result(home.path()).unwrap();
        assert!(result.contains("https://example.invalid/repo（HTTPS）"), "{result}");
        assert!(result.contains("localhost:8080（全局）"), "{result}");
        for secret in ["user", "remote-secret", "query-secret"] {
            assert!(!result.contains(secret), "{result}");
        }
        assert_eq!(
            parse_urlmatch_value("")
                .unwrap()
                .map(|value| value.shown()),
            None
        );
        assert_eq!(
            parse_urlmatch_value("worktree\tvalue:8080\n")
                .unwrap()
                .map(|value| value.shown())
                .as_deref(),
            Some("value:8080（工作区）")
        );
        for malformed in ["only-one-field", "\tmissing-scope"] {
            assert!(parse_urlmatch_value(malformed).is_err());
        }
    }

    #[test]
    fn repository_shows_command_scoped_override_and_unknown_config_scope() {
        let root = tempfile::tempdir().unwrap();
        for (scope, label) in [("command", "命令行临时"), ("new-scope", "未知来源")] {
            let git = scripted_git(
                root.path(),
                [
                    (ROOT, output(0, ".git\n")),
                    (ORIGIN, output(0, "https://repo.invalid/project\n")),
                    (
                        GET_REMOTE,
                        output(0, format!("{scope}\tcommand line:\tlocalhost:8888\n")),
                    ),
                ],
            );
            assert!(git
                .repo_result(root.path())
                .unwrap()
                .contains(&format!("localhost:8888（{label} command line:）")));
        }
    }

    #[test]
    fn git_discovery_explains_missing_executable_and_user_profile() {
        let no_git = Git::find_with(
            || Err("未找到 Git".into()),
            || panic!("Git 不可用时无需读取主目录"),
        );
        assert_eq!(no_git.err().as_deref(), Some("未找到 Git"));
        let no_profile = Git::find_with(|| Ok("synthetic-git.exe".into()), || None);
        assert_eq!(no_profile.err().as_deref(), Some("找不到当前用户的主目录"));
    }

    #[test]
    fn denied_git_write_is_not_reported_as_verified() {
        let set: &[&str] = &[
            "config",
            "--global",
            "--replace-all",
            "http.proxy",
            "localhost:8080",
        ];
        let git = scripted_git(
            Path::new("unused"),
            [(GLOBAL_ALL, output(1, [])), (set, output(1, []))],
        );
        assert!(git
            .save("localhost:8080")
            .unwrap_err()
            .contains("config_set 未完成"));
    }

    // PM-05：Git 只有一个通用键，不能把两个不同端点报告为可同步。
    #[test]
    fn proxy_git_does_not_flatten_different_windows_endpoints() {
        let proxy = SystemProxy::from_registry_values(
            1,
            Some("http=localhost:8010;https=localhost:8011"),
            None,
        );
        assert!(system_endpoint(&proxy).is_err());
        let shared = SystemProxy::from_registry_values(1, Some("127.0.0.1:8080"), None);
        assert_eq!(
            system_endpoint(&shared).as_deref(),
            Ok("http://127.0.0.1:8080")
        );
        assert_eq!(
            normalize_proxy("127.0.0.1:8080").as_deref(),
            Some("http://127.0.0.1:8080")
        );
    }

    // PM-05/PM-06：确保显式直连不同于键缺失，并保留来源。
    #[test]
    fn proxy_git_reads_explicit_direct_policy() {
        assert!(parse_scoped_value("").unwrap().is_none());
        let value = parse_scoped_value("local\tfile:.git/config\t\n")
            .unwrap()
            .unwrap();
        assert!(value.shown().contains("显式空值：不使用代理"));
        assert!(value.shown().contains("仓库本地 file:.git/config"));
        assert_eq!(remote_scheme("ssh+git://server/repo"), "SSH");
        assert_eq!(remote_scheme("git://server/repo"), "Git 协议");
    }

    #[test]
    fn proxy_git_parsing_rejects_malformed_scoped_values() {
        assert!(parse_scoped_value("only-one-field").is_err());
        assert!(parse_scoped_value("scope\tonly-origin").is_err());
        assert!(parse_scoped_value("").unwrap().is_none());
        let scoped = parse_scoped_value("global\tC:/cfg\tlocalhost:8010\n").unwrap();
        assert_eq!(
            scoped.as_ref().map(|value| value.text.as_str()),
            Some("localhost:8010")
        );
    }

    #[test]
    fn proxy_git_remote_scheme_and_shown_defaults() {
        assert_eq!(remote_scheme("https://server/repo"), "HTTPS");
        assert_eq!(remote_scheme("HTTP://server/repo"), "HTTP");
        assert_eq!(remote_scheme("file:///repo"), "文件");
        assert_eq!(remote_scheme("unknown://server/repo"), "其他协议");
        assert_eq!(remote_scheme("git@host:repo.git"), "SSH");
        assert_eq!(remote_scheme("C:\\repo"), "本地路径");
        assert_eq!(remote_scheme("/repo/path"), "本地路径");
        assert_eq!(shown(None), "未配置");
    }

    #[test]
    fn proxy_git_normalized_requires_a_valid_endpoint() {
        assert_eq!(
            normalize_proxy("http://127.0.0.1:8080").as_deref(),
            Some("http://127.0.0.1:8080")
        );
        assert!(normalize_proxy("").is_none());
        assert!(normalize_proxy("not a host").is_none());
    }
}
