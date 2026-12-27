//! push 尝试分类与 NeedMerge 后的退避重试（G-08~G-11）。
use std::path::Path;

use jchtools_file_core::{control::Control, process::SpawnFailure};

use super::command::{output_text, summarize, GitRunner, NetworkNotStarted};

#[cfg(test)]
mod tests;
use super::merge::{fetch_and_merge, MergeAttempts, MergeOutcome};
use super::recovery::Pending;
use super::shared::{Ctx, StepOutcome};

pub(super) const PUSH_ARGS: &[&str] = &["push", "--porcelain", "--no-recurse-submodules"];

fn stopped_push(unconfirmed: bool) -> StepOutcome {
    if unconfirmed {
        StepOutcome::PushUnconfirmed
    } else {
        StepOutcome::Cancelled
    }
}

/// push 的结果分类。
enum PushOutcome {
    Ok,
    /// 远端有新提交（non-fast-forward / fetch first / stale info），需要 fetch + merge。
    NeedMerge,
    /// 可重试失败（网络、认证、超时等）。
    Retryable(String, bool),
}

/// 一次 push 尝试（G-08：不带额外远程/分支参数，用已配置 upstream）。
fn try_push(
    git: &dyn GitRunner,
    root: &Path,
    remote: &str,
    upstream_branch: &str,
    log: &dyn Fn(&str),
    control: &Control,
) -> PushOutcome {
    // P-03：子模块有各自的远端，不能借递归推送突破当前upstream边界。
    log("git push --porcelain --no-recurse-submodules");
    let out = match git.run_network(root, remote, PUSH_ARGS, control, log) {
        Ok(out) => out,
        Err(error) => {
            let unconfirmed = !error.is::<NetworkNotStarted>() && !error.is::<SpawnFailure>();
            return PushOutcome::Retryable(format!("{error:#}"), unconfirmed);
        }
    };
    let stdout = output_text(&out.stdout);
    let stderr = output_text(&out.stderr);
    let rejection = (!out.stdout_truncated)
        .then(|| target_rejection(&stdout, upstream_branch))
        .flatten();
    if out.success && !out.stdout_truncated && !stdout.lines().any(|line| line.starts_with('!')) {
        tracing::debug!(
            event = "git_push_classified",
            result = "success",
            "Git 推送结果为成功"
        );
        return PushOutcome::Ok;
    }
    if matches!(
        rejection,
        Some("[rejected] (fetch first)" | "[rejected] (non-fast-forward)" | "[rejected] (stale info)")
    ) {
        tracing::warn!(
            event = "git_push_classified",
            result = "need_merge",
            "Git 推送被远端新提交拒绝，转入自动合并"
        );
        return PushOutcome::NeedMerge;
    }
    tracing::warn!(
        event = "git_push_classified",
        result = "retryable",
        "Git 推送失败，允许退避重试"
    );
    PushOutcome::Retryable(summarize(&stderr, &stdout), rejection.is_none())
}

fn target_rejection<'a>(stdout: &'a str, upstream_branch: &str) -> Option<&'a str> {
    stdout.lines().find_map(|line| {
        let (refs, reason) = line.strip_prefix("!\t")?.split_once('\t')?;
        let (_, target) = refs.split_once(':')?;
        (target.strip_prefix("refs/heads/") == Some(upstream_branch)).then_some(reason)
    })
}

/// push 当前分支（G-08~G-11）：NeedMerge 时自动 fetch+merge 后重试 push（不 rebase），
/// 可重试失败按退避无限重试；供 process_change 的单文件流程、冲突续接的合并提交与
/// 只推送补推流程（F12）共用。
pub(super) fn push_with_retry(
    git: &dyn GitRunner,
    root: &Path,
    remote: &str,
    upstream_branch: &str,
    ctx: &Ctx<'_>,
    attempt: &mut u64,
) -> StepOutcome {
    let mut unconfirmed = false;
    loop {
        let _attempt =
            tracing::info_span!("git_push_attempt", attempt = attempt.saturating_add(1)).entered();
        if ctx.control.is_cancelled() {
            return stopped_push(unconfirmed);
        }
        ctx.shared.start_attempt("push", *attempt);
        match try_push(git, root, remote, upstream_branch, ctx.log, ctx.control) {
            PushOutcome::Ok => {
                Pending::clear(git, root);
                return StepOutcome::Done;
            }
            PushOutcome::NeedMerge => {
                let mut fetched = false;
                let mut attempts = MergeAttempts::default();
                loop {
                    match fetch_and_merge(git, root, remote, upstream_branch, ctx, &mut fetched, &attempts) {
                        MergeOutcome::Merged => {
                            *attempt = 0;
                            break;
                        }
                        MergeOutcome::UpToDate => {
                            (ctx.log)("远端未提供可合并的新提交；等待后再重试推送");
                            if !ctx.wait_retry(attempt) {
                                return stopped_push(unconfirmed);
                            }
                            break;
                        }
                        MergeOutcome::Cancelled => return stopped_push(unconfirmed),
                        MergeOutcome::Conflict(files) => return StepOutcome::Conflict(files),
                        MergeOutcome::BlockedByDirty(reason) => {
                            return StepOutcome::Fatal(format!(
                                "合并被本地未提交变更阻挡：{reason}（阶段：merge）"
                            ));
                        }
                        MergeOutcome::Fatal(reason) => return StepOutcome::Fatal(reason),
                        MergeOutcome::Retryable(reason) => {
                            let (stage, count) = if fetched {
                                ("merge", &mut attempts.merge)
                            } else {
                                ("fetch", &mut attempts.fetch)
                            };
                            tracing::warn!(
                                event = "git_retryable_failure",
                                stage,
                                error_type = "fetch_merge_failed",
                                failed_attempt = count.saturating_add(1),
                                "Git fetch/merge 失败，进入退避重试"
                            );
                            (ctx.log)(&format!("fetch/merge 失败：{reason}"));
                            if !ctx.wait_retry(count) {
                                return stopped_push(unconfirmed);
                            }
                        }
                    }
                }
            }
            PushOutcome::Retryable(reason, this_unconfirmed) => {
                unconfirmed |= this_unconfirmed;
                tracing::warn!(
                    event = "git_retryable_failure",
                    stage = "push",
                    error_type = "push_failed",
                    failed_attempt = attempt.saturating_add(1),
                    "Git push 失败，进入退避重试"
                );
                (ctx.log)(&format!("push 失败：{reason}"));
                if !ctx.wait_retry(attempt) {
                    return stopped_push(unconfirmed);
                }
            }
        }
    }
}
