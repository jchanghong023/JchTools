//! PM-05 / PM-06：真实 Git 配置，以 Git 本身解析作用域、来源和目标覆盖。
use jchtools_foundation::{logging, proxy_config, system_proxy::SystemProxy};
use std::{
    os::windows::process::CommandExt as _,
    path::{Path, PathBuf},
    process::Command,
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
        format!("{value}（{scope} {}）", self.origin)
    }
}

pub(super) struct Git {
    exe: PathBuf,
    home: PathBuf,
}

impl Git {
    pub(super) fn find() -> Result<Self, String> {
        let exe = jchtools_git_tools::git_tools::find_git().map_err(|error| error.to_string())?;
        let home = logging::environment_var("USERPROFILE")
            .map(PathBuf::from)
            .ok_or_else(|| "找不到当前用户的主目录".to_owned())?;
        Ok(Self { exe, home })
    }

    pub(super) fn global(&self) -> Result<Option<Value>, String> {
        self.read(&self.home, &["--global", "--includes"], PROXY_KEY, None)
    }

    pub(super) fn save(&self, raw: &str) -> Result<(), String> {
        let value = raw.trim();
        if !value.is_empty() && normalized(value).is_none() {
            return Err("Git 代理地址不正确，应形如 主机:端口 或 http://主机:端口".to_owned());
        }
        let old = self.global()?;
        let safe = |value: &str| normalized(value).map(|url| logging::safe_endpoint(&url));
        tracing::info!(
            event = "git_proxy_save_requested",
            key = PROXY_KEY,
            old_present = old.is_some(),
            old_endpoint = old.as_ref().and_then(|old| safe(&old.text)),
            new_present = !value.is_empty(),
            new_endpoint = safe(value),
            "准备修改 Git 全局代理"
        );
        if !value.is_empty() {
            self.run(
                &self.home,
                &["config", "--global", "--replace-all", PROXY_KEY, value],
                "config_set",
            )?;
        } else if self
            .read(&self.home, &["--global", "--no-includes"], PROXY_KEY, None)?
            .is_some()
        {
            self.run(
                &self.home,
                &["config", "--global", "--unset-all", PROXY_KEY],
                "config_unset",
            )?;
        }
        let after = self.global()?;
        let wanted = (!value.is_empty()).then_some(value);
        let effective = after.as_ref().map(|item| item.text.as_str());
        tracing::info!(
            event = "git_proxy_save_verified",
            key = PROXY_KEY,
            matched = effective == wanted,
            effective_present = effective.is_some(),
            effective_endpoint = effective.and_then(safe),
            effective_source = after.as_ref().map(|item| item.origin.as_str()),
            effective_scope = after.as_ref().map(|item| item.scope.as_str()),
            "已核对 Git 全局代理实际生效值"
        );
        if effective != wanted {
            return Err("全局代理仍被 Git 包含文件覆盖；请查看页面显示的生效来源。".to_owned());
        }
        Ok(())
    }

    pub(super) fn repo_result(&self, path: &Path) -> Result<String, String> {
        if !path.is_dir() {
            return Err(format!("路径不存在或不是文件夹：{}", path.display()));
        }
        self.run(path, &["rev-parse", "--git-dir"], "repo_path")?;
        let output = self.run(path, &["remote", "get-url", "origin"], "remote_get_url");
        let url = match &output {
            Ok(output) if !output.trim().is_empty() => output.trim(),
            _ => {
                let value = self.read(path, &[], PROXY_KEY, None)?;
                return Ok(format!(
                    "未读取到远程 origin。仓库通用代理：{}",
                    shown(value.as_ref())
                ));
            }
        };
        let scheme = remote_scheme(url);
        let summary = format!("远程 origin：{url}（{scheme}）");
        if scheme == "SSH" {
            return Ok(format!("{summary}\nHTTP 代理配置对 SSH 不生效。"));
        }
        if !matches!(scheme, "HTTP" | "HTTPS") {
            return Ok(format!("{summary}\n不按 HTTP(S) 代理配置判断。"));
        }
        let value = match self.read(path, &[], "remote.origin.proxy", None)? {
            Some(value) => Some(value),
            None => self.read(path, &[], PROXY_KEY, Some(url))?,
        };
        let proxy = value.as_ref().map_or_else(
            || "无 Git 专用代理；由命令行环境变量决定。".to_owned(),
            |value| {
                format!(
                    "该远程的 Git 代理配置：{}；最终选路仍受适用例外影响。",
                    value.shown()
                )
            },
        );
        Ok(format!("{summary}\n{proxy}"))
    }

    fn read(
        &self,
        cwd: &Path,
        scope: &[&str],
        key: &str,
        url: Option<&str>,
    ) -> Result<Option<Value>, String> {
        let mut args = vec!["config"];
        args.extend_from_slice(scope);
        args.extend(["--show-origin", "--show-scope"]);
        match url {
            Some(url) => args.extend(["--get-urlmatch", key, url]),
            None => args.extend(["--get", key]),
        }
        let output = self.run(cwd, &args, "config_get")?;
        parse_scoped_value(&output)
    }

    fn run(&self, cwd: &Path, args: &[&str], stage: &'static str) -> Result<String, String> {
        run_git_local(&self.exe, cwd, args, stage)
    }
}

pub(super) fn shown(value: Option<&Value>) -> String {
    value.map_or_else(|| "未配置".to_owned(), Value::shown)
}

pub(super) fn normalized(value: &str) -> Option<String> {
    if value.contains("://") {
        proxy_config::normalize_proxy(value)
    } else {
        proxy_config::normalize_proxy(&format!("http://{}", value.trim()))
    }
}

pub(super) fn system_endpoint(proxy: &SystemProxy) -> Result<String, &'static str> {
    let http = proxy_config::endpoint_for_scheme(proxy, "http").ok_or("系统代理未开启")?;
    let https = proxy_config::endpoint_for_scheme(proxy, "https").ok_or("系统代理未开启")?;
    let http_key = normalized(&http).ok_or("Windows 系统代理地址不正确")?;
    if Some(http_key.as_str()) != normalized(&https).as_deref() {
        return Err("Windows 对 HTTP 和 HTTPS 使用不同的代理；请为 Git 手动选择一个。");
    }
    Ok(http)
}

fn run_git_local(
    git: &Path,
    cwd: &Path,
    args: &[&str],
    stage: &'static str,
) -> Result<String, String> {
    let request_id = logging::new_operation_id();
    let _span = tracing::info_span!("git_proxy_request", %request_id, attempt = 1, stage).entered();
    let started = Instant::now();
    tracing::info!(event = "git_proxy_command_started", executable = %git.display(), cwd = %cwd.display(), "开始读取或修改 Git 代理配置");
    let output = Command::new(git)
        .args(args)
        .current_dir(cwd)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_CONFIG")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|error| {
            tracing::error!(
                event = "git_proxy_start_failed",
                os_error = error.raw_os_error(),
                elapsed_ms = logging::elapsed_ms(started),
                "Git 未能启动"
            );
            format!("启动 Git 失败：{error}")
        })?;
    let code = output.status.code();
    let missing = code == Some(1) && stage == "config_get";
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

fn parse_scoped_value(output: &str) -> Result<Option<Value>, String> {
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

    // PM-05：缺失的配置不是失败，多值导致的写入失败也不能当成成功。
    #[test]
    fn proxy_git_distinguishes_missing_and_duplicate_values() {
        let git = jchtools_git_tools::git_tools::find_git().expect("应安装系统 Git");
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("gitconfig");
        let config = config.to_str().unwrap();
        std::fs::write(config, "[http]\n\tproxy = first:80\n\tproxy = second:80\n").unwrap();
        let missing = run_git_local(
            &git,
            dir.path(),
            &["config", "--file", config, "--get", "http.notpresent"],
            "config_get",
        );
        let duplicate = run_git_local(
            &git,
            dir.path(),
            &["config", "--file", config, "--unset", "http.proxy"],
            "config_unset",
        );
        assert!(matches!(missing, Ok(text) if text.is_empty()));
        assert!(duplicate.is_err(), "Git 未清除多值时不能报告成功");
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
            normalized("127.0.0.1:8080").as_deref(),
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
}
