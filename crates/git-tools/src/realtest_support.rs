//! P-20：真实测试使用的隔离 Git 命令边界，不包含业务操作。
use crate::git_tools::{find_git, system_proxy_default};
use jchtools_file_core::process::run_with_timeout_cancel;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::AtomicBool,
    time::Duration,
};

const REMOTE: &str = "jch-realtest";
pub const ORDINARY_URL: &str = "https://gitcode.com/jiangchanghong/cppcode.git";
const BOUNDARY: &str = "未验证：无法核实 Git 实际目标或安全配置；未推送";

/// 可选的独立安全声明，不是运行授权。Git 的读写地址、分支和权限均不能证明没有远端自动化。
pub fn require_no_automation() -> Result<(), &'static str> {
    if env::var("REALTEST_NO_AUTOMATION").as_deref() == Ok("1") {
        Ok(())
    } else {
        Err("未验证：未确认专用分支的远端自动化已关闭；未推送")
    }
}

/// 只接受明确核准的 p2p 完整 HTTPS 地址，拒绝别名和带凭据的地址。
pub fn clipboard_url(value: &str) -> bool {
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    if url.scheme() != "https"
        || url.host_str().is_none()
        || url.as_str() != value
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    let Some((authority, path)) = value
        .strip_prefix("https://")
        .and_then(|v| v.split_once('/'))
    else {
        return false;
    };
    let segment = |name: &str| {
        !name.is_empty()
            && !name.starts_with('.')
            && !name.ends_with('.')
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    let Some((owner, repository)) = path.rsplit_once('/') else {
        return false;
    };
    !authority.contains('@')
        && owner.split('/').all(segment)
        && matches!(repository, "p2p" | "p2p.git")
}

pub struct GitBoundary<'a> {
    executable: PathBuf,
    exec_path: PathBuf,
    path: std::ffi::OsString,
    settings_dir: PathBuf,
    url: &'a str,
    settings: Vec<(String, String)>,
}

impl<'a> GitBoundary<'a> {
    pub fn open(root: &Path, url: &'a str) -> Result<Self, &'static str> {
        if !(url == ORDINARY_URL || clipboard_url(url))
            || env::var_os("GIT_SSL_NO_VERIFY").is_some()
            || [
                "GIT_CONFIG",
                "GIT_PROXY_SSL_NO_VERIFY",
                "GCM_CREDENTIAL_STORE",
            ]
            .iter()
            .any(|name| env::var_os(name).is_some())
        {
            return Err(BOUNDARY);
        }
        #[cfg(windows)]
        jchtools_foundation::xberg_settings::check_local_realtest_path(root)
            .map_err(|_| BOUNDARY)?;

        const TOOL: &str = "未验证：找不到可核实的系统 Git 或 HTTPS 组件；未推送";
        let (program_files, system_dir) = system_paths().ok_or(TOOL)?;
        let install = program_files.canonicalize().map_err(|_| TOOL)?.join("Git");
        if install.canonicalize().map_err(|_| TOOL)? != install {
            return Err(TOOL);
        }
        let executable = find_git()
            .map_err(|_| TOOL)?
            .canonicalize()
            .map_err(|_| TOOL)?;
        if !["cmd/git.exe", "bin/git.exe", "mingw64/bin/git.exe"]
            .iter()
            .any(|p| install.join(p) == executable)
        {
            return Err(TOOL);
        }
        let exec_path = install.join("mingw64/libexec/git-core");
        if !fixed_file(&exec_path.join("git-remote-https.exe"))
            || !fixed_file(&install.join("mingw64/bin/git.exe"))
        {
            return Err(TOOL);
        }
        let path = env::join_paths([
            install.join("mingw64/bin"),
            install.join("usr/bin"),
            install.join("cmd"),
            system_dir,
        ])
        .map_err(|_| TOOL)?;
        let settings_dir = root.join("git-boundary");
        fs::create_dir(&settings_dir).map_err(|_| BOUNDARY)?;
        let mut boundary = Self {
            executable,
            exec_path,
            path,
            settings_dir,
            url,
            settings: Vec::new(),
        };
        let mut cmd = boundary.command(&boundary.settings_dir, false);
        local(cmd.args(["init", "--bare", "--template="]))?;
        let mut cmd = boundary.command(&boundary.settings_dir, false);
        local(cmd.args(["config", "--local", &format!("remote.{REMOTE}.url"), url]))?;
        boundary.settings = boundary.inspect()?;
        Ok(boundary)
    }

    fn command(&self, root: &Path, original_config: bool) -> Command {
        let mut command = Command::new(&self.executable);
        // 禁止继承调用者的仓库、可启动外部程序的覆盖项，以及会泄露原始数据的跟踪项。
        for (key, _) in env::vars_os() {
            let name = key.to_string_lossy().to_ascii_uppercase();
            let keep = matches!(
                name.as_str(),
                "GIT_SSL_CAINFO"
                    | "GIT_SSL_CAPATH"
                    | "GIT_SSL_CERT"
                    | "GIT_SSL_KEY"
                    | "GIT_SSL_VERSION"
                    | "GIT_SSL_CIPHER_LIST"
                    | "GIT_SSL_CERT_PASSWORD_PROTECTED"
                    | "GIT_HTTP_LOW_SPEED_LIMIT"
                    | "GIT_HTTP_LOW_SPEED_TIME"
                    | "GIT_HTTP_USER_AGENT"
            );
            if (name.starts_with("GIT_")
                && !keep
                && !(original_config && name.starts_with("GIT_CONFIG_")))
                || name.starts_with("GCM_")
                || name == "SSLKEYLOGFILE"
            {
                command.env_remove(key);
            }
        }
        command
            .current_dir(root)
            .args(["--no-replace-objects", "--literal-pathspecs"])
            .env("PATH", &self.path)
            .env("LC_ALL", "C")
            .env("LANGUAGE", "C")
            .env("GIT_EXEC_PATH", &self.exec_path)
            .env("GIT_ALLOW_PROTOCOL", "https")
            .env("GIT_CEILING_DIRECTORIES", root.parent().unwrap_or(root))
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "")
            .env("GCM_INTERACTIVE", "never")
            .env("GCM_GUI_PROMPT", "0")
            .env("GCM_PROVIDER", "generic")
            .env("GIT_AUTHOR_NAME", "JchTools Realtest")
            .env("GIT_AUTHOR_EMAIL", "realtest@jchtools.invalid")
            .env("GIT_COMMITTER_NAME", "JchTools Realtest")
            .env("GIT_COMMITTER_EMAIL", "realtest@jchtools.invalid");
        if !original_config {
            command
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env(
                    "GIT_CONFIG_GLOBAL",
                    if cfg!(windows) { "NUL" } else { "/dev/null" },
                )
                .env("GIT_ATTR_NOSYSTEM", "1")
                .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"]);
        }
        command
    }

    /// 固定已核实的网络配置，避免推送时再次解析可能已改变的地址重写。
    pub fn isolated_command(
        &self,
        root: &Path,
        network: bool,
        push: bool,
    ) -> Result<Command, &'static str> {
        let mut command = self.command(root, false);
        if !network {
            return Ok(command);
        }
        if push && self.inspect()? != self.settings {
            return Err(BOUNDARY);
        }
        let fixed = [
            ("http.followRedirects", "false"),
            ("http.sslVerify", "true"),
            ("http.proxySSLVerify", "true"),
            ("credential.interactive", "false"),
        ];
        // 配置可能含有认证信息，值不能出现在命令行。
        let settings = self
            .settings
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .chain(fixed);
        for (i, (key, value)) in settings.enumerate() {
            command
                .env(format!("GIT_CONFIG_KEY_{i}"), key)
                .env(format!("GIT_CONFIG_VALUE_{i}"), value);
        }
        command.env(
            "GIT_CONFIG_COUNT",
            (self.settings.len() + fixed.len()).to_string(),
        );
        if let Some((name, endpoint)) =
            system_proxy_default(self.url, &jchtools_foundation::system_proxy::read())
        {
            command.env(name, endpoint);
        }
        Ok(command)
    }

    fn inspect(&self) -> Result<Vec<(String, String)>, &'static str> {
        for push in [false, true] {
            let mut cmd = self.command(&self.settings_dir, true);
            cmd.args(["remote", "get-url", "--all"]);
            if push {
                cmd.arg("--push");
            }
            let raw = local(cmd.arg(REMOTE))?;
            let text = std::str::from_utf8(&raw).map_err(|_| BOUNDARY)?;
            if text
                .strip_suffix("\r\n")
                .or_else(|| text.strip_suffix('\n'))
                != Some(self.url)
            {
                return Err(BOUNDARY);
            }
        }
        let mut cmd = self.command(&self.settings_dir, true);
        let raw = local(cmd.args(["config", "--null", "--list", "--includes"]))?;
        let raw = std::str::from_utf8(&raw).map_err(|_| BOUNDARY)?;
        let mut settings = Vec::new();
        for entry in raw.strip_suffix('\0').ok_or(BOUNDARY)?.split('\0') {
            let (key, value) = entry
                .split_once('\n')
                .map_or((entry, "true"), |(key, value)| (key, value));
            let (section, rest) = key.split_once('.').ok_or(BOUNDARY)?;
            let option = rest.rsplit('.').next().ok_or(BOUNDARY)?;
            match (section, option) {
                ("http", "sslverify" | "proxysslverify") => {
                    if !matches!(value, "true" | "yes" | "on" | "1") {
                        return Err(BOUNDARY);
                    }
                }
                ("http", "followredirects") => {}
                ("http", "cookiefile" | "curloptresolve") if !value.is_empty() => {
                    return Err(BOUNDARY)
                }
                ("http", "savecookies") if !matches!(value, "" | "false" | "no" | "off" | "0") => {
                    return Err(BOUNDARY)
                }
                ("http", "extraheader")
                    if !value.is_empty()
                        && (value.chars().any(char::is_control)
                            || !value.split_once(':').is_some_and(|(name, _)| {
                                name.eq_ignore_ascii_case("authorization")
                            })) =>
                {
                    return Err(BOUNDARY)
                }
                ("http", _) | ("credential", "username" | "usehttppath") => {
                    settings.push((key.into(), value.into()))
                }
                ("credential", "helper") => {
                    settings.push((key.into(), self.read_only_helper(value)?))
                }
                ("credential", "interactive") => {}
                ("credential", "provider") if value == "generic" => {}
                ("credential", _) => return Err(BOUNDARY),
                ("remote", option) if rest.starts_with("jch-realtest.") && option != "url" => {
                    return Err(BOUNDARY)
                }
                ("push", "pushoption") if !value.is_empty() => return Err(BOUNDARY),
                _ => {}
            }
        }
        Ok(settings)
    }

    fn read_only_helper(&self, name: &str) -> Result<String, &'static str> {
        if name.is_empty() {
            return Ok(String::new());
        }
        if !matches!(name, "manager" | "manager-core" | "wincred") {
            return Err(BOUNDARY);
        }
        let executable = format!("git-credential-{name}.exe");
        let bin = self
            .exec_path
            .parent()
            .and_then(Path::parent)
            .ok_or(BOUNDARY)?
            .join("bin");
        if !fixed_file(&self.exec_path.join(&executable)) && !fixed_file(&bin.join(executable)) {
            return Err(BOUNDARY);
        }
        Ok(format!(
            "!f() {{ if test \"$1\" = get; then git credential-{name} get; fi; }}; f"
        ))
    }
}

fn local(command: &mut Command) -> Result<Vec<u8>, &'static str> {
    let out = run_with_timeout_cancel(command, Duration::from_secs(5), &AtomicBool::new(false))
        .map_err(|_| BOUNDARY)?;
    if !out.status.success() || out.stdout_truncated || out.stderr_truncated {
        return Err(BOUNDARY);
    }
    Ok(out.stdout)
}

fn fixed_file(path: &Path) -> bool {
    path.is_file() && path.canonicalize().is_ok_and(|resolved| resolved == path)
}

#[cfg(windows)]
fn system_paths() -> Option<(PathBuf, PathBuf)> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt, ptr};
    use windows_sys::Win32::{
        System::{Com::CoTaskMemFree, SystemInformation::GetSystemDirectoryW},
        UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath},
    };
    const CAPACITY: u32 = 260;
    let mut system = [0; CAPACITY as usize];
    // SAFETY: 缓冲区可写，传入的容量以宽字符计。
    let len =
        usize::try_from(unsafe { GetSystemDirectoryW(system.as_mut_ptr(), CAPACITY) }).ok()?;
    if len == 0 || len >= system.len() {
        return None;
    }
    let mut raw = ptr::null_mut();
    // SAFETY: 已知目录 ID 有效，输出指针可写；结果由 Windows 分配。
    let status =
        unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, ptr::null_mut(), &mut raw) };
    if status < 0 || raw.is_null() {
        return None;
    }
    // SAFETY: 成功调用返回 COM 分配的 NUL 结尾宽字符串。
    let folder_len = (0..)
        .take_while(|n| unsafe { *raw.wrapping_add(*n) != 0 })
        .count();
    // SAFETY: 实测长度不含结尾 NUL；复制完成前尚未释放内存。
    let program_files = OsString::from_wide(unsafe { std::slice::from_raw_parts(raw, folder_len) });
    // SAFETY: 指针由 COM 分配，且不再使用。
    unsafe { CoTaskMemFree(raw.cast()) };
    Some((
        program_files.into(),
        OsString::from_wide(&system[..len]).into(),
    ))
}

#[cfg(not(windows))]
fn system_paths() -> Option<(PathBuf, PathBuf)> {
    None
}
