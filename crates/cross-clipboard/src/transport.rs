use super::{Item, LIMIT};
use jchtools_file_core::process::CapturedOutput;
use jchtools_foundation::system_proxy::SystemProxy;
use std::{
    cell::OnceCell,
    fs,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    process::Command,
    str,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tempfile::TempDir;

#[cfg(test)]
mod tests;
mod wire;

const BRANCH: &str = "refs/heads/jch-clipboard";
const V1_BODY: &str = "jch-clipboard-v1.txt";
const V1_MARKER: &str = "JchTools cross-clipboard v1";
const V2_BODY: &str = "jch-clipboard-v2.bin";
const V2_MARKER: &str = "JchTools cross-clipboard v2";
const TOO_LARGE: &str = "原始内容合计最多 1 MB（1,048,576 字节），请缩减后再发送。";
const REMOTE_TOO_LARGE: &str = "远端原始内容合计超过 1 MB（1,048,576 字节），未写入剪贴板。";
const TEMP_WRITE: &str = "无法写入跨机剪贴板的临时内容。";
const BAD_BRANCH: &str = "远端 jch-clipboard 是普通分支，跨机剪贴板不会读取或覆盖。";
const BAD_REPLY: &str = "Git 返回的分支或对象信息无效。";
const CANCELLED: &str = "操作已取消。";
pub const SEND_UNCONFIRMED: &str = "未收到远端发送确认";

pub fn check(url: &str, cancel: &AtomicBool) -> Result<(), String> {
    Session::new(url, cancel, true)?.probe().map(|_| ())
}

pub(crate) fn latest(url: &str, cancel: &AtomicBool) -> Result<Option<String>, String> {
    Session::new(url, cancel, false)?.probe()
}

pub fn send(url: &str, items: &[Arc<Item>], cancel: &AtomicBool) -> Result<(), String> {
    wire::validate(items)?;
    let git = Session::new(url, cancel, false)?;
    let advertised = git.probe()?;
    git.init(advertised.as_deref())?;
    git.verify_push_target()?;
    let previous = if advertised.is_some() {
        let fetched = git.fetch()?;
        git.clipboard_blob(&fetched)?;
        Some(fetched)
    } else {
        None
    };
    write_body(git.root.path(), items)?;
    let new = git.make_commit(V2_BODY, V2_MARKER)?;
    let mut command = git.push_command(&new, previous.as_deref())?;
    let span = tracing::info_span!(
        "cross_clipboard_push",
        request_id = %jchtools_foundation::logging::new_operation_id(),
        attempt = 1,
        branch = BRANCH,
        expected_commit = previous.as_deref().unwrap_or("absent"),
        new_commit = %new,
    );
    let _entered = span.enter();
    tracing::info!(event = "cross_clipboard_push_started", "仅当远端仍为已核实的版本时发送");
    let result = git.push_once(&mut command);
    match &result {
        Ok(()) => tracing::info!(event = "cross_clipboard_push_completed", "跨机剪贴板已发送"),
        Err(error) => tracing::warn!(event = "cross_clipboard_push_failed", %error, "发送失败，不自动重推"),
    }
    result
}

pub(crate) type Items = Option<(String, Result<Vec<Item>, String>)>;

pub(crate) fn receive(
    url: &str,
    skip: impl Fn(&str) -> bool,
    cancel: &AtomicBool,
) -> Result<Items, String> {
    Session::new(url, cancel, false)?.receive(skip)
}

fn write_body(root: &Path, items: &[Arc<Item>]) -> Result<(), &'static str> {
    let mut writer = BufWriter::new(fs::File::create(root.join(V2_BODY)).map_err(|_| TEMP_WRITE)?);
    wire::write(&mut writer, items).map_err(|_| TEMP_WRITE)?;
    writer.flush().map_err(|_| TEMP_WRITE)
}

fn read_items(
    blob: &str,
    version: Version,
    mut git: impl FnMut(&str, &[&str], Option<usize>) -> Result<Vec<u8>, String>,
) -> Result<Vec<Item>, String> {
    let size = git("检查内容大小", &["cat-file", "-s", blob], None)?;
    let size = str::from_utf8(&size)
        .ok()
        .and_then(|size| size.trim_ascii().parse::<usize>().ok())
        .ok_or(BAD_REPLY)?;
    match version {
        Version::V1 if size > LIMIT => return Err(REMOTE_TOO_LARGE.into()),
        Version::V1 if size == 0 => return Err("远端正文为空，未写入剪贴板。".into()),
        Version::V2 if size > wire::MAX_BLOB => return Err(wire::BAD_WIRE.into()),
        _ => {}
    }

    let data = git("读取内容", &["cat-file", "blob", blob], Some(size))?;
    if data.len() != size {
        return Err(BAD_REPLY.into());
    }
    let items = match version {
        Version::V1 => {
            let text = String::from_utf8(data).map_err(|_| "远端正文不是有效的 UTF-8 文字。")?;
            vec![Item::Text(text)]
        }
        Version::V2 => wire::read(&data)?,
    };
    Ok(items)
}

enum Version {
    V1,
    V2,
}

struct Session<'a> {
    exe: PathBuf,
    root: TempDir,
    url: &'a str,
    cancel: &'a AtomicBool,
    interactive: bool,
    read_url: OnceCell<String>,
    batch_ssh: OnceCell<String>,
}

impl<'a> Session<'a> {
    fn new(url: &'a str, cancel: &'a AtomicBool, interactive: bool) -> Result<Self, String> {
        Self::new_in(url, cancel, interactive, None)
    }

    fn new_in(
        url: &'a str,
        cancel: &'a AtomicBool,
        interactive: bool,
        parent: Option<&Path>,
    ) -> Result<Self, String> {
        if cancel.load(Ordering::Acquire) {
            return Err(CANCELLED.into());
        }
        let url = url.trim();
        if url.is_empty() {
            return Err("请填写仓库地址。".into());
        }
        if url.chars().any(char::is_control) || !(url.contains(':') || Path::new(url).is_absolute())
        {
            return Err("请输入 Git 仓库地址，而不是远端名称或相对路径。".into());
        }
        let exe = git_executable().ok_or("找不到系统 Git，请安装 Git 并将其加入 PATH。")?;
        let mut builder = tempfile::Builder::new();
        builder.prefix("jch-clipboard-").rand_bytes(16);
        let root = match parent {
            Some(dir) => builder.tempdir_in(dir),
            None => builder.tempdir(),
        }
        .map_err(|_| "无法建立跨机剪贴板的临时 Git 缓存。")?;
        Ok(Self {
            exe,
            root,
            url,
            cancel,
            interactive,
            read_url: OnceCell::new(),
            batch_ssh: OnceCell::new(),
        })
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.exe);
        let root = self.root.path();
        cmd.current_dir(root)
            .arg("--no-replace-objects")
            .env("LC_ALL", "C")
            .env("LANGUAGE", "C")
            .env("GIT_AUTHOR_NAME", "JchTools Clipboard")
            .env("GIT_AUTHOR_EMAIL", "clipboard@jchtools.invalid")
            .env("GIT_COMMITTER_NAME", "JchTools Clipboard")
            .env("GIT_COMMITTER_EMAIL", "clipboard@jchtools.invalid")
            .env("GIT_ALLOW_PROTOCOL", "https:http:ssh:git:file")
            .env("GIT_CEILING_DIRECTORIES", root.parent().unwrap_or(root))
            // 禁止继承可把凭据、请求或对象写到外部文件的跟踪设置。
            .env("GIT_TRACE2", "0")
            .env("GIT_TRACE2_EVENT", "0")
            .env("GIT_TRACE2_PERF", "0");
        // 保留系统/用户级代理、凭据和 SSH 配置，不继承调用者选定的仓库或对象库。
        for key in [
            "GIT_DIR",
            "GIT_CONFIG",
            "GIT_COMMON_DIR",
            "GIT_WORK_TREE",
            "GIT_IMPLICIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_NAMESPACE",
            "GIT_SHALLOW_FILE",
            "GIT_QUARANTINE_PATH",
            "GIT_AUTHOR_DATE",
            "GIT_COMMITTER_DATE",
            "GIT_CURL_VERBOSE",
            "GIT_TRACE",
            "GIT_TRACE_CURL",
            "GIT_TRACE_PACKET",
            "GIT_TRACE_PACKFILE",
            "GIT_TRACE_PACK_ACCESS",
            "GIT_TRACE_PERFORMANCE",
            "GIT_TRACE_SETUP",
            "GIT_TRACE_SHALLOW",
            "GIT_TRACE_REFS",
            "GCM_TRACE",
            "GCM_TRACE_SECRETS",
        ] {
            cmd.env_remove(key);
        }
        if !self.interactive {
            cmd.args(["-c", "credential.interactive=false"])
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GCM_INTERACTIVE", "never")
                .env("GIT_ASKPASS", "")
                .env("SSH_ASKPASS_REQUIRE", "never");
        }
        cmd
    }

    fn read_target(&self) -> Result<&str, String> {
        if let Some(url) = self.read_url.get() {
            return Ok(url);
        }
        let url = self.network_url(false)?;
        Ok(self.read_url.get_or_init(|| url))
    }

    fn verify_push_target(&self) -> Result<(), String> {
        if self.read_target()? != self.network_url(true)? {
            return Err("系统 Git 的读取与写入仓库地址不同，未发送。请检查 Git 的地址重写配置。".into());
        }
        Ok(())
    }

    fn apply_network_defaults(&self, command: &mut Command) -> Result<(), String> {
        let url = self.read_target()?;
        if !self.interactive && ssh_target(url) {
            if self.batch_ssh.get().is_none() {
                let ssh = self.configured_ssh()?;
                let _ = self.batch_ssh.set(batch_ssh(&ssh)?);
            }
            if let Some(ssh) = self.batch_ssh.get() {
                command.env("GIT_SSH_COMMAND", ssh);
            }
        }
        let proxy = system_proxy();
        if proxy.is_enabled() {
            if let Some((name, endpoint)) =
                jchtools_git_tools::git_tools::system_proxy_default(url, &proxy)
            {
                command.env(name, endpoint);
            }
        }
        Ok(())
    }

    fn configured_ssh(&self) -> Result<String, String> {
        if let Some(command) = environment("GIT_SSH_COMMAND")? {
            return Ok(command);
        }
        let mut git = self.command();
        git.args(["config", "--get", "core.sshCommand"]);
        let invalid = "无法读取系统 Git 的 SSH 客户端设置。";
        let output = capture_git(&mut git, Duration::from_secs(8), self.cancel, None)
            .map_err(|_| invalid)?;
        match output.status.code() {
            Some(0) if !output.stdout_truncated => {
                let command = str::from_utf8(&output.stdout).map_err(|_| invalid)?;
                return Ok(command.trim_end_matches(['\r', '\n']).to_owned());
            }
            Some(1) if output.stderr.is_empty() => {}
            _ => return Err(invalid.into()),
        }
        Ok(environment("GIT_SSH")?.map_or_else(
            || "ssh -oStrictHostKeyChecking=yes".into(),
            |path| format!("'{}'", path.replace('\'', "'\\''")),
        ))
    }

    fn network_url(&self, push: bool) -> Result<String, String> {
        // 只在本地展开 Git 的 insteadOf 和 pushInsteadOf，保持隔离环境和取消边界。
        let mut resolve = self.command();
        // Git 2.56 可列出 -c 临时远端，但 remote get-url 要求已写入仓库的远端。
        // 用本次隔离目录的随机名定位 push 行，不将 URL 写入配置文件。
        let remote = self
            .root
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("无法确定临时 Git 缓存名称。")?;
        if push {
            resolve
                .arg("-c")
                .arg(format!("remote.{remote}.url={}", self.url))
                .args(["remote", "--verbose"]);
        } else {
            resolve.args(["ls-remote", "--get-url", "--", self.url]);
        }
        let error = "无法确定系统 Git 的目标地址。";
        let output =
            capture_git(&mut resolve, Duration::from_secs(8), self.cancel, None).map_err(|_| {
                if self.cancel.load(Ordering::Acquire) {
                    CANCELLED
                } else {
                    error
                }
            })?;
        if !output.status.success() || output.stdout_truncated {
            return Err(error.into());
        }
        let text = str::from_utf8(&output.stdout).map_err(|_| error)?;
        let url = if push {
            text.lines()
                .find_map(|line| {
                    line.strip_prefix(remote)?
                        .strip_prefix('\t')?
                        .strip_suffix(" (push)")
                })
                .ok_or(error)?
        } else {
            text.trim_end()
        };
        if url.is_empty() || url.chars().any(char::is_control) {
            return Err(error.into());
        }
        Ok(url.to_owned())
    }

    fn execute(&self, stage: &str, args: &[&str]) -> Result<CapturedOutput, String> {
        self.execute_bounded(stage, args, None)
    }

    fn execute_bounded(
        &self,
        stage: &str,
        args: &[&str],
        limit: Option<usize>,
    ) -> Result<CapturedOutput, String> {
        let timeout = Duration::from_secs(if self.interactive { 120 } else { 20 });
        let mut command = self.execution_command(args)?;
        self.execute_command(&mut command, stage, limit, timeout)
    }

    fn execution_command(&self, args: &[&str]) -> Result<Command, String> {
        let network = matches!(args.first(), Some(&"ls-remote" | &"fetch"));
        let mut command = self.command();
        if network {
            self.apply_network_defaults(&mut command)?;
        }
        command.args(args);
        Ok(command)
    }

    fn execute_command(
        &self,
        command: &mut Command,
        stage: &str,
        limit: Option<usize>,
        timeout: Duration,
    ) -> Result<CapturedOutput, String> {
        // 两条流共用上限；小正文失败时仍应拿到可分类的 Git 诊断。
        let output = capture_git(
            command,
            timeout,
            self.cancel,
            limit.map(|size| size.max(4096)),
        );
        output.map_err(|error| {
            // 只分类，不返回 Git 诊断原文、远端地址、命令参数或路径。
            if self.cancel.load(Ordering::Acquire) {
                CANCELLED.into()
            } else if error.contains("已按超时处理") {
                format!("{stage}超时，请检查网络、代理或认证。")
            } else {
                format!("{stage}失败：无法完成系统 Git 命令。")
            }
        })
    }

    fn run(&self, stage: &str, args: &[&str]) -> Result<Vec<u8>, String> {
        checked_stdout(self.execute(stage, args)?, stage)
    }

    fn probe(&self) -> Result<Option<String>, String> {
        let stage = "检查远端专用分支";
        let output = self.execute(
            stage,
            &["ls-remote", "--refs", "--exit-code", "--", self.url, BRANCH],
        )?;
        probe_output(output)
    }

    fn init(&self, known_oid: Option<&str>) -> Result<(), String> {
        let mut args = vec!["init", "--bare", "--template="];
        if let Some(oid) = known_oid {
            args.push(if oid.len() == 64 {
                "--object-format=sha256"
            } else {
                "--object-format=sha1"
            });
        }
        self.run("初始化临时 Git 缓存", &args)?;
        Ok(())
    }

    fn fetch(&self) -> Result<String, String> {
        self.run(
            "下载远端提交",
            &[
                "fetch",
                "--depth=1",
                "--no-tags",
                "--no-recurse-submodules",
                "--no-auto-maintenance",
                "--",
                self.url,
                BRANCH,
            ],
        )?;
        object_id(self.run("读取远端提交编号", &["rev-parse", "--verify", "FETCH_HEAD"])?)
    }

    fn push_command(&self, new: &str, previous: Option<&str>) -> Result<Command, String> {
        // 空期望值要求远端分支仍不存在；已有分支只允许替换实际抓取并验证过的提交。
        let lease = format!("--force-with-lease={BRANCH}:{}", previous.unwrap_or_default());
        let refspec = format!("{new}:{BRANCH}");
        // 以显式 pushurl 禁用隐含 pushInsteadOf；即使用户设置在核对后改动，
        // 推送也不会走一个只用于写入的不同重写规则。
        self.verify_push_target()?;
        let remote = self.root.path().file_name().and_then(|name| name.to_str())
            .ok_or("无法确定临时 Git 缓存名称。")?;
        let assigned = format!("remote.{remote}.url={}", self.url);
        let push_url = format!("remote.{remote}.pushurl={}", self.url);
        let mut command = self.command();
        self.apply_network_defaults(&mut command)?;
        command.args([
            "-c",
            &assigned,
            "-c",
            &push_url,
            "push",
            "--porcelain",
            "--no-follow-tags",
            "--recurse-submodules=no",
            "--no-signed",
            "--no-verify",
            &lease,
            "--",
            remote,
            &refspec,
        ]);
        Ok(command)
    }

    fn push_once(&self, command: &mut Command) -> Result<(), String> {
        let stage = "发送内容";
        let unconfirmed = |reason| format!("{SEND_UNCONFIRMED}：{reason} 保留草稿，请先检查远端是否已收到，不要直接重复发送。");
        let output = self.execute_command(command, stage, None, Duration::from_secs(20))
            .map_err(unconfirmed)?;
        if output.status.success() && !output.stdout_truncated {
            return Ok(());
        }
        // --porcelain 将租约冲突写在标准输出的拒绝行，标准错误可能只有通用失败提示。
        let rejection = output
            .stdout
            .split(|byte| *byte == b'\n')
            .find(|line| line.starts_with(b"!\t"));
        let explicitly_rejected = rejection.is_some();
        let error = match rejection {
            Some(line)
                if line
                    .strip_suffix(b"\r")
                    .unwrap_or(line)
                    .ends_with(b"(stale info)") =>
            {
                format!("{stage}失败：{STALE_BRANCH}")
            }
            _ => git_error(stage, &output.stderr),
        };
        if explicitly_rejected || error.ends_with(STALE_BRANCH) || error.contains("远端拒绝过大的请求") {
            Err(error)
        } else {
            Err(unconfirmed(error))
        }
    }

    fn receive(
        &self,
        skip: impl Fn(&str) -> bool,
    ) -> Result<Items, String> {
        let Some(advertised) = self.probe()? else {
            return Ok(None);
        };
        if skip(&advertised) {
            return Ok(None);
        }
        self.init(Some(&advertised))?;
        let fetched = self.fetch()?;
        // 分支在探测和抓取间可能改变，仍须过滤已处理的实际提交。
        if skip(&fetched) {
            return Ok(None);
        }
        let items = self.clipboard_blob(&fetched).and_then(|(blob, version)| {
            read_items(&blob, version, |stage, args, size| {
                checked_stdout(self.execute_bounded(stage, args, size)?, stage)
            })
        });
        match items.as_ref().err().map(String::as_str) {
            None | Some(BAD_BRANCH | BAD_REPLY | REMOTE_TOO_LARGE | wire::BAD_WIRE
                | "远端正文为空，未写入剪贴板。" | "远端正文不是有效的 UTF-8 文字。") => {
                Ok(Some((fetched, items)))
            }
            Some(_) => items.map(|_| None),
        }
    }

    fn clipboard_blob(&self, commit: &str) -> Result<(String, Version), String> {
        clipboard_blob(commit, |stage, args| self.run(stage, args))
    }

    fn make_commit(&self, body: &str, marker: &str) -> Result<String, String> {
        // 同一秒重发完全相同的内容，用随机目录名生成新编号。
        let nonce = self
            .root
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(BAD_REPLY)?;
        make_commit(self.root.path(), body, marker, nonce, |stage, args| {
            self.run(stage, args)
        })
    }
}

fn ssh_target(url: &str) -> bool {
    if let Some((scheme, _)) = url.split_once("://") {
        return scheme.eq_ignore_ascii_case("ssh");
    }
    url.find(':').is_some_and(|colon| colon > 1 && !url[..colon].contains(['/', '\\']))
}

fn environment(key: &str) -> Result<Option<String>, String> {
    #[cfg(not(test))]
    return std::env::var_os(key)
        .map(|value| value.into_string().map_err(|_| "系统 Git 的 SSH 设置编码无效。".into()))
        .transpose();
    #[cfg(test)]
    {
        let _ = key;
        Ok(None)
    }
}

fn batch_ssh(command: &str) -> Result<String, String> {
    let command = command.trim();
    let delimiter = command.chars().next().filter(|ch| matches!(ch, '\'' | '"'));
    let end = if let Some(quote) = delimiter {
        command[1..].find(quote).map_or(command.len(), |index| index + 2)
    } else {
        command.find(char::is_whitespace).unwrap_or(command.len())
    };
    let (program, args) = command.split_at(end);
    let client = program.trim_matches(['\'', '"']).rsplit(['/', '\\']).next().unwrap_or_default();
    if client.eq_ignore_ascii_case("ssh") || client.eq_ignore_ascii_case("ssh.exe") {
        Ok(format!("{program} -oBatchMode=yes{args}"))
    } else if ["plink", "plink.exe", "tortoiseplink", "tortoiseplink.exe"]
        .iter().any(|candidate| client.eq_ignore_ascii_case(candidate))
    {
        Ok(format!("{program} -batch{args}"))
    } else {
        Err("无法确保自定义 SSH 客户端不弹出认证；请使用 OpenSSH 或 Plink。".into())
    }
}

fn git_executable() -> Option<PathBuf> {
    #[cfg(not(test))]
    return jchtools_git_tools::git_tools::find_git().ok();
    #[cfg(test)]
    tests::git_executable()
}

fn system_proxy() -> SystemProxy {
    #[cfg(not(test))]
    return jchtools_foundation::system_proxy::read();
    #[cfg(test)]
    tests::system_proxy()
}

fn capture_git(
    command: &mut Command,
    timeout: Duration,
    cancel: &AtomicBool,
    limit: Option<usize>,
) -> Result<CapturedOutput, String> {
    #[cfg(not(test))]
    {
        use jchtools_file_core::process::{run_with_timeout_cancel, run_with_timeout_cancel_limit};

        match limit {
            Some(size) => run_with_timeout_cancel_limit(command, timeout, cancel, size),
            None => run_with_timeout_cancel(command, timeout, cancel),
        }
        .map_err(|error| error.to_string())
    }
    #[cfg(test)]
    tests::capture_git(command, timeout, cancel, limit)
}

fn clipboard_blob(
    commit: &str,
    mut git: impl FnMut(&str, &[&str]) -> Result<Vec<u8>, String>,
) -> Result<(String, Version), String> {
    let raw = git("检查远端分支类型", &["cat-file", "commit", commit])?;
    let raw = str::from_utf8(&raw).map_err(|_| BAD_BRANCH)?;
    let (headers, message) = raw.split_once("\n\n").ok_or(BAD_BRANCH)?;
    // 不用 rev-list 判父提交：浅克隆会隐藏普通提交的父节点。
    if headers.lines().any(|line| line.starts_with("parent ")) {
        return Err(BAD_BRANCH.into());
    }
    let (body, version) = match message.lines().next() {
        Some(V1_MARKER) => (V1_BODY, Version::V1),
        Some(V2_MARKER) => (V2_BODY, Version::V2),
        _ => return Err(BAD_BRANCH.into()),
    };
    let tree = git("检查远端内容", &["ls-tree", "-z", commit])?;
    let (entry, name) = str::from_utf8(&tree)
        .map_err(|_| BAD_BRANCH)?
        .strip_suffix('\0')
        .and_then(|tree| tree.split_once('\t'))
        .ok_or(BAD_BRANCH)?;
    let oid = entry.strip_prefix("100644 blob ").ok_or(BAD_BRANCH)?;
    if name != body || !is_oid(oid) {
        return Err(BAD_BRANCH.into());
    }
    Ok((oid.into(), version))
}

fn make_commit(
    root: &Path,
    body: &str,
    marker: &str,
    nonce: &str,
    mut git: impl FnMut(&str, &[&str]) -> Result<Vec<u8>, String>,
) -> Result<String, String> {
    let blob = object_id(git(
        "写入 Git 内容对象",
        &["hash-object", "-w", "--no-filters", "--", body],
    )?)?;
    fs::remove_file(root.join(body)).map_err(|_| "无法清理跨机剪贴板的临时内容。")?;
    let entry = format!("100644,{blob},{body}");
    git(
        "写入 Git 索引",
        &["update-index", "--add", "--cacheinfo", &entry],
    )?;
    let tree = object_id(git("生成 Git 内容树", &["write-tree"])?)?;
    object_id(git(
        "生成独立 Git 提交",
        &[
            "-c",
            "commit.gpgSign=false",
            "commit-tree",
            &tree,
            "-m",
            marker,
            "-m",
            nonce,
        ],
    )?)
}

fn checked_stdout(output: CapturedOutput, stage: &str) -> Result<Vec<u8>, String> {
    if !output.status.success() {
        return Err(git_error(stage, &output.stderr));
    }
    if output.stdout_truncated {
        return Err(format!("{stage}失败：Git 返回的信息过大或不完整。"));
    }
    Ok(output.stdout)
}

fn probe_output(output: CapturedOutput) -> Result<Option<String>, String> {
    let stage = "检查远端专用分支";
    if output.status.code() == Some(2) && output.stdout.is_empty() && !output.stdout_truncated {
        return Ok(None);
    }
    let output = checked_stdout(output, stage)?;
    let (oid, reference) = str::from_utf8(&output)
        .map_err(|_| BAD_REPLY)?
        .trim_ascii_end()
        .split_once('\t')
        .ok_or(BAD_REPLY)?;
    if reference != BRANCH || !is_oid(oid) {
        return Err(BAD_REPLY.into());
    }
    Ok(Some(oid.into()))
}

fn is_oid(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn object_id(output: Vec<u8>) -> Result<String, String> {
    let mut text = String::from_utf8(output).map_err(|_| BAD_REPLY)?;
    text.truncate(text.trim_ascii_end().len());
    if !is_oid(&text) {
        return Err(BAD_REPLY.into());
    }
    Ok(text)
}

const STALE_BRANCH: &str = "远端分支已变化，本次未覆盖，请检查后重新发送。";

fn git_error(stage: &str, stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    let has = |patterns: &[&str]| patterns.iter().any(|pattern| text.contains(pattern));
    let reason = if has(&["(stale info)"]) {
        STALE_BRANCH
    } else if has(&[
        "error: 413",
        "http 413",
        "payload too large",
        "request entity too large",
        "maximum allowed size",
        "exceeds the file size limit",
        "exceeds maximum size",
        "pack exceeds",
        "push too large",
    ]) {
        "远端拒绝过大的请求，请缩减内容后再发送。"
    } else if has(&[
        "host key verification failed",
        "remote host identification has changed",
    ]) {
        "SSH 主机身份未确认或已变更，请在系统 Git 中核实。"
    } else if has(&["certificate", "ssl connect", "tls connect"]) {
        "TLS 连接或证书校验失败，请检查系统 Git 和代理配置。"
    } else if has(&["proxy", "error: 407", "http 407"]) {
        "代理连接或认证失败，请检查系统 Git 的代理设置。"
    } else if has(&[
        "authentication failed",
        "could not read username",
        "could not read password",
        "terminal prompts disabled",
        "permission denied (",
        "error: 401",
        "http 401",
    ]) {
        "认证失败或缺少凭据，请先主动测试连接并完成授权。"
    } else if has(&[
        "not found",
        "does not appear to be a git repository",
        "error: 404",
        "http 404",
    ]) {
        "仓库或分支不存在，或没有访问权限；请检查地址和权限。"
    } else if has(&[
        "could not resolve",
        "failed to connect",
        "connection refused",
        "connection reset",
        "timed out",
        "network is unreachable",
    ]) {
        "无法连接远端，请检查网络和仓库地址。"
    } else if has(&[
        "not allowed",
        "protocol error",
        "unsupported protocol",
        "object format",
    ]) {
        "仓库地址使用的 Git 协议或对象格式不受支持。"
    } else if has(&[
        "remote rejected",
        "hook declined",
        "protected branch",
        "permission denied",
        "error: 403",
        "http 403",
    ]) {
        "远端拒绝操作，请检查仓库权限及专用分支是否允许强推。"
    } else {
        "系统 Git 操作失败，请检查仓库地址、权限和网络。"
    };
    format!("{stage}失败：{reason}")
}
