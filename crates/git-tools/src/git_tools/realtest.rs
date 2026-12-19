use super::{
    parse_status,
    preflight::verify_commit_paths,
    push::PUSH_ARGS,
    task::{add_args, commit_args},
    FileChange,
};
use crate::realtest_support::{GitBoundary, ORDINARY_URL};
use jchtools_file_core::process::{run_with_timeout_cancel, CapturedOutput};
use jchtools_foundation::realtest::{log, run};
use std::{env, fs, path::Path, sync::atomic::AtomicBool, time::Duration};

const BRANCH: &str = "refs/heads/test";
const LOCAL: &str = "隔离仓库的单文件提交准备失败；未推送";
const READ: &str = "远端专用分支只读检查失败；未推送";
const RACE: &str = "远端专用分支版本已改变；未写入，未重试";
const UNKNOWN: &str = "普通 Git 推送可能已生效；回执或回读不足，未重试";

#[test]
fn git() {
    run("git", |dir: &Path| -> Result<(), &'static str> {
        if env::var("REALTEST_NO_AUTOMATION").as_deref() != Ok("1") {
            return Err("未验证：未确认普通 Git 测试分支的远端自动化已关闭");
        }
        let guard = GitBoundary::open(dir, ORDINARY_URL)?;
        let writer = dir.join("writer");
        fs::create_dir(&writer).map_err(|_| LOCAL)?;
        log("普通 Git：读写目标已核实，检查专用分支");
        let advertised = execute(
            &guard,
            &writer,
            &[
                "ls-remote",
                "--refs",
                "--exit-code",
                "--",
                ORDINARY_URL,
                BRANCH,
            ],
        )
        .map_err(|_| READ)?;
        let previous = if advertised.status.code() == Some(2) && advertised.stdout.is_empty() {
            None
        } else {
            let advertised = text(advertised).ok_or(READ)?;
            let (oid, branch) = advertised.trim_ascii_end().split_once('\t').ok_or(READ)?;
            if branch != BRANCH || !is_oid(oid) {
                return Err(READ);
            }
            Some(oid.to_owned())
        };
        let format = if previous.as_ref().is_some_and(|oid| oid.len() == 64) {
            "--object-format=sha256"
        } else {
            "--object-format=sha1"
        };
        let nonce = dir
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(LOCAL)?;
        let filename = format!("jchtools-{nonce}.txt");
        let body = format!("JchTools realtest {nonce}\n");
        local(
            &guard,
            &writer,
            &["init", "--template=", "--initial-branch=test", format],
        )?;
        if let Some(previous) = &previous {
            if fetch(&guard, &writer)? != *previous {
                return Err(RACE);
            }
            if !local(
                &guard,
                &writer,
                &["ls-tree", "-z", "--name-only", previous, "--", &filename],
            )?
            .is_empty()
            {
                return Err("合成文件名在远端分支已存在；未推送");
            }
            // 只填充索引，不检出或查看分支已有文件的正文。
            local(&guard, &writer, &["read-tree", previous])?;
            local(&guard, &writer, &["update-ref", "HEAD", previous])?;
        }
        fs::write(writer.join(&filename), &body).map_err(|_| LOCAL)?;
        let status = local(
            &guard,
            &writer,
            &[
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--",
                &filename,
            ],
        )?;
        let changes = parse_status(&status).map_err(|_| LOCAL)?;
        let [change @ FileChange::Added(path)] = changes.as_slice() else {
            return Err(LOCAL);
        };
        if path != &filename {
            return Err(LOCAL);
        }
        let paths = change.commit_paths();
        local(&guard, &writer, &add_args(&change.stage_paths()))?;
        local(&guard, &writer, &commit_args("JchTools realtest", &paths))?;
        if !verify_commit_paths(&paths, |args| {
            local(&guard, &writer, args).map_err(|_| anyhow::anyhow!(LOCAL))
        })
        .map_err(|_| LOCAL)?
        {
            return Err(LOCAL);
        }
        let ancestry = local(
            &guard,
            &writer,
            &["rev-list", "--parents", "-n", "1", "HEAD"],
        )?;
        let mut commits = ancestry.split_ascii_whitespace();
        let new = commits.next().filter(|id| is_oid(id)).ok_or(LOCAL)?;
        if commits.next() != previous.as_deref() || commits.next().is_some() {
            return Err(LOCAL);
        }
        let lease = format!(
            "--force-with-lease={BRANCH}:{}",
            previous.as_deref().unwrap_or_default()
        );
        let refspec = format!("{new}:{BRANCH}");
        let mut push = guard.isolated_command(&writer, true, true)?;
        push.args(PUSH_ARGS).args([
            "--no-follow-tags",
            "--no-verify",
            "--no-signed",
            &lease,
            "--",
            ORDINARY_URL,
            &refspec,
        ]);
        log("普通 Git：已核实单文件提交，尝试一次带版本保护的推送");
        let out = capture(&mut push, true).map_err(|_| UNKNOWN)?;
        let report = std::str::from_utf8(&out.stdout).map_err(|_| UNKNOWN)?;
        let mut reports = report.lines().filter_map(|line| {
            let (flag, rest) = line.split_once('\t')?;
            let (refs, summary) = rest.split_once('\t')?;
            let (_, reference) = refs.split_once(':')?;
            Some((flag, reference, summary))
        });
        let (flag, reference, summary) = reports.next().ok_or(UNKNOWN)?;
        if reference != BRANCH || reports.next().is_some() {
            return Err(UNKNOWN);
        }
        match (out.status.success(), flag) {
            (true, " " | "*") => {}
            (false, "!") if summary == "[rejected] (stale info)" => return Err(RACE),
            (false, "!")
                if summary.starts_with("[rejected]")
                    || summary.starts_with("[remote rejected]") =>
            {
                return Err("Git 明确拒绝推送；未写入，未重试");
            }
            _ => return Err(UNKNOWN),
        }
        log("普通 Git：推送已获回执，在独立仓库核对提交与合成文件");
        let reader = dir.join("reader");
        fs::create_dir(&reader).map_err(|_| UNKNOWN)?;
        local(&guard, &reader, &["init", "--bare", "--template=", format]).map_err(|_| UNKNOWN)?;
        if fetch(&guard, &reader).map_err(|_| UNKNOWN)? != new
            || local(
                &guard,
                &reader,
                &["cat-file", "blob", &format!("{new}:{filename}")],
            )
            .map_err(|_| UNKNOWN)?
                != body
        {
            return Err(UNKNOWN);
        }
        Ok(())
    });
}

fn is_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn local(guard: &GitBoundary<'_>, root: &Path, args: &[&str]) -> Result<String, &'static str> {
    text(execute(guard, root, args)?).ok_or(LOCAL)
}

fn fetch(guard: &GitBoundary<'_>, root: &Path) -> Result<String, &'static str> {
    let output = execute(
        guard,
        root,
        &[
            "fetch",
            "--depth=1",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-auto-maintenance",
            "--",
            ORDINARY_URL,
            BRANCH,
        ],
    )
    .map_err(|_| READ)?;
    if !output.status.success() {
        return Err(READ);
    }
    let mut oid = local(guard, root, &["rev-parse", "--verify", "FETCH_HEAD"])?;
    oid.truncate(oid.trim_ascii_end().len());
    if !is_oid(&oid) {
        return Err(READ);
    }
    Ok(oid)
}

fn execute(
    guard: &GitBoundary<'_>,
    root: &Path,
    args: &[&str],
) -> Result<CapturedOutput, &'static str> {
    let network = matches!(args.first(), Some(&"ls-remote" | &"fetch"));
    let mut command = guard.isolated_command(root, network, false)?;
    capture(command.args(args), network)
}

fn capture(
    command: &mut std::process::Command,
    network: bool,
) -> Result<CapturedOutput, &'static str> {
    let duration = Duration::from_secs(if network { 20 } else { 5 });
    let out =
        run_with_timeout_cancel(command, duration, &AtomicBool::new(false)).map_err(|_| LOCAL)?;
    if out.stdout_truncated || out.stderr_truncated {
        return Err(LOCAL);
    }
    Ok(out)
}

fn text(out: CapturedOutput) -> Option<String> {
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}
