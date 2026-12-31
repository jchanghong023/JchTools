//! 任务主流程：逐文件 add→commit→验证→push、冲突续接与无变更收尾（G-03~G-16）。
use anyhow::{bail, Context as _, Result};
use std::{
    path::Path,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

use jchtools_file_core::control::Control;

use super::command::{output_text, summarize, GitRunner, Probe, ProcessGit};

#[cfg(test)]
mod tests;
use super::merge::{complete_merge_commit, refresh_pending_head};
use super::preflight::{
    check_change_structure, check_commit_identity, deletion_fully_staged,
    partial_stage_divergence, push_target_preflight, verify_commit_message, verify_single_path_commit,
};
use super::push::push_with_retry;
use super::recovery::{head_id, merge_generation, staged_diff, staging_matches, Pending};
use super::shared::{Ctx, GitShared, StepOutcome};
use super::status::{
    inspect_with, middle_state_with, status_changes_with, FileChange, MiddleState, RepoInfo,
};

fn process_change(
    git: &dyn GitRunner,
    root: &Path,
    change: &FileChange,
    remote: &str,
    upstream_branch: &str,
    ctx: &Ctx<'_>,
) -> StepOutcome {
    let operation = jchtools_foundation::logging::operation_span("git", "file_change");
    let _entered = operation.enter();
    let started = std::time::Instant::now();
    tracing::debug!(event = "git_file_started", "开始处理一个 Git 文件变更");
    let result = process_change_inner(git, root, change, remote, upstream_branch, ctx);
    match &result {
        StepOutcome::Done => tracing::debug!(
            event = "git_file_completed",
            state = "success",
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "Git 文件变更已提交并推送"
        ),
        StepOutcome::Cancelled | StepOutcome::PushUnconfirmed => tracing::info!(
            event = "git_file_cancelled",
            state = "cancelled",
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "Git 文件变更处理已停止"
        ),
        StepOutcome::Conflict(files) => tracing::error!(
            event = "git_file_failed",
            state = "conflict",
            conflict_count = files.len(),
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "Git 文件变更处理因冲突停止"
        ),
        StepOutcome::Fatal(_) => tracing::error!(
            event = "git_file_failed",
            state = "failed",
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "Git 文件变更处理失败，详见关联阶段"
        ),
    }
    result
}

fn process_change_inner(
    git: &dyn GitRunner,
    root: &Path,
    change: &FileChange,
    remote: &str,
    upstream_branch: &str,
    ctx: &Ctx<'_>,
) -> StepOutcome {
    let commit_paths = change.commit_paths();
    let display = change.display_path();
    let message = format!("update: {display}");
    // F11/G-06：处理该文件前检测部分暂存分叉——暂存区与工作区对该路径各有一份
    // 不同改动时，add 会用工作区内容覆盖用户已暂存的版本；该文件计为失败并停止
    // 自动处理（保护 staged 版本），不执行 add。
    match partial_stage_divergence(git, root, &commit_paths) {
        Ok(false) => {}
        Ok(true) => {
            tracing::error!(
                event = "git_file_preflight_failed",
                stage = "partial_stage",
                error_type = "staged_divergence",
                "文件存在部分暂存分叉，停止以保护用户暂存内容"
            );
            let text = format!(
                "{display} 处于部分暂存状态受保护：暂存区与工作区对该文件各有一份不同的改动，\
                 继续处理会覆盖用户已暂存的版本（G-06）；该文件计为失败，未执行 add/commit，\
                 请先自行统一该文件的暂存区与工作区状态后重新开始任务"
            );
            return StepOutcome::Fatal(text);
        }
        Err(error) => {
            tracing::error!(
                event = "git_file_preflight_failed",
                stage = "partial_stage",
                error_type = "git_query_failed",
                "文件部分暂存检查失败"
            );
            let text = format!("{error:#}（当前文件：{display}，阶段：add 前预检）");
            return StepOutcome::Fatal(text);
        }
    }
    let mut added = false;
    let mut add_attempt = 0u64;
    let mut commit_attempt = 0u64;
    loop {
        if ctx.control.is_cancelled() {
            return StepOutcome::Cancelled;
        }
        if !added {
            match add_stage(git, root, change, ctx, &mut add_attempt) {
                StageStep::Done => added = true,
                StageStep::Retry => continue,
                StageStep::Cancelled => return StepOutcome::Cancelled,
                StageStep::Fatal(text) => return StepOutcome::Fatal(text),
            }
        }
        match commit_stage(git, root, &message, &commit_paths, ctx, &mut commit_attempt) {
            StageStep::Done => {}
            StageStep::Retry => continue,
            StageStep::Cancelled => return StepOutcome::Cancelled,
            StageStep::Fatal(text) => return StepOutcome::Fatal(text),
        }
        // F13/G-15：commit 自然结束后、验证命令启动前同样检查停止标志
        if ctx.control.is_cancelled() {
            return StepOutcome::Cancelled;
        }
        // G-05：验证本次 commit 只包含当前文件变更
        tracing::debug!(
            event = "git_stage_started",
            stage = "commit_verify",
            "开始验证 Git 单文件提交范围"
        );
        match verify_single_path_commit(git, root, &commit_paths) {
            Ok(true) => {}
            Ok(false) => return StepOutcome::Fatal("提交验证未通过".into()),
            Err(error) => {
                return StepOutcome::Fatal(format!(
                    "{error:#}（当前文件：{display}，阶段：commit 验证）"
                ));
            }
        }
        if ctx.control.is_cancelled() {
            return StepOutcome::Cancelled;
        }
        let head = match verify_commit_message(git, root, &message) {
            Ok(head) => head,
            Err(error) => return StepOutcome::Fatal(format!("{error:#}（当前文件：{display}，阶段：commit 验证）")),
        };
        if ctx.control.is_cancelled() {
            return StepOutcome::Cancelled;
        }
        let mut pending = Pending {
            head, remote: remote.to_owned(), branch: upstream_branch.to_owned(),
            local_branch: ctx.branch.to_owned(),
            address_digest: jchtools_file_core::rules::path_digest(ctx.push_url, 64),
            path: display.clone(), conflict: None,
        };
        if let Err(error) = pending.save(git, root) {
            return StepOutcome::Fatal(format!("{error:#}；提交已在本地完成，未推送"));
        }
        let outcome = push_with_retry(git, root, &mut pending, ctx, &mut 0);
        if matches!(outcome, StepOutcome::Done) {
            (ctx.log)(&format!("push 成功：{display}"));
        }
        return outcome;
    }
}

/// add/commit 单阶段的执行去向：Done 表示阶段完成可进入下一步，
/// Retry 表示可重试失败（已按 G-09 进入退避等待），Cancelled/Fatal 终止任务。
enum StageStep {
    Done,
    Retry,
    Cancelled,
    Fatal(String),
}

pub(super) fn add_args(paths: &[String]) -> Vec<&str> {
    let mut args = vec!["add", "--"];
    args.extend(paths.iter().map(String::as_str));
    args
}

pub(super) fn commit_args<'a>(message: &'a str, paths: &'a [String]) -> Vec<&'a str> {
    let mut args = vec!["commit", "--only", "-m", message, "--"];
    args.extend(paths.iter().map(String::as_str));
    args
}

/// G-03/G-04/G-06：add 阶段——结构预检与写入索引；用户已预暂存的删除核实
/// 后跳过 add 直接提交。两种情况都以 [`StageStep::Done`] 进入提交阶段。
fn add_stage(
    git: &dyn GitRunner,
    root: &Path,
    change: &FileChange,
    ctx: &Ctx<'_>,
    attempt: &mut u64,
) -> StageStep {
    let stage_paths = change.stage_paths();
    let commit_paths = change.commit_paths();
    let display = change.display_path();
    if let Err(error) = check_change_structure(git, root, change, ctx.control) {
        if ctx.control.is_cancelled() {
            return StageStep::Cancelled;
        }
        tracing::error!(
            event = "git_file_preflight_failed",
            stage = "change_structure",
            error_type = "unsafe_or_uncommittable_change",
            "文件结构不能安全逐文件提交，未写入索引"
        );
        let text = format!("{error:#}（当前文件：{display}，阶段：add 前预检）");
        return StageStep::Fatal(text);
    }
    ctx.shared.start_attempt("add", *attempt);
    let args = add_args(&stage_paths);
    (ctx.log)(&format!("git add -- {}", stage_paths.join(" ")));
    if ctx.control.is_cancelled() {
        return StageStep::Cancelled;
    }
    match git.run_reported(root, &args, None, "git add", ctx.log) {
        Ok(out) if out.success => StageStep::Done,
        Ok(out) => {
            if ctx.control.is_cancelled() {
                return StageStep::Cancelled;
            }
            let why = summarize(&output_text(&out.stderr), &output_text(&out.stdout));
            (ctx.log)(&format!("git add 失败：{why}"));
            // G-06：用户启动前已暂存的删除（git rm，或删除后 git add）在索引中
            // 已无条目，`git add -- <path>` 必然报 pathspec 不匹配——这是确定性
            // 状态而非可重试失败。核实这些路径的删除确已完全暂存（porcelain
            // `D ` 形态）后跳过 add 直接提交（G-04：删除也是合法变更，
            // `commit --only -- <path>` 对完全暂存删除可直接落提交）。
            if deletion_fully_staged(git, root, &commit_paths) {
                (ctx.log)("该删除已由用户预先暂存（索引已无条目），跳过 add 直接提交");
                tracing::debug!(
                    event = "git_add_skipped",
                    reason = "deletion_already_staged",
                    "删除已完全暂存，跳过 add"
                );
                return StageStep::Done;
            }
            if !ctx.wait_retry(attempt) {
                return StageStep::Cancelled;
            }
            StageStep::Retry
        }
        Err(error) => {
            (ctx.log)(&format!("git add 失败：{error:#}"));
            if !ctx.wait_retry(attempt) {
                return StageStep::Cancelled;
            }
            StageStep::Retry
        }
    }
}

/// G-03/G-05：commit 阶段——单文件 `commit --only`；非零退出时先核实提交身份，
/// 再按真实路径状态区分“已提交但退出码非零”与可重试失败。
fn commit_stage(
    git: &dyn GitRunner,
    root: &Path,
    message: &str,
    commit_paths: &[String],
    ctx: &Ctx<'_>,
    attempt: &mut u64,
) -> StageStep {
    // F13/G-15：add 成功后进入 commit 前同样检查停止标志——停止检查不能只在
    // 循环顶：add 与 commit 同轮衔接时，add 执行期间发出的停止请求会漏过。
    if ctx.control.is_cancelled() {
        return StageStep::Cancelled;
    }
    ctx.shared.start_attempt("commit", *attempt);
    let args = commit_args(message, commit_paths);
    (ctx.log)(&format!(
        "git commit --only -m \"{message}\" -- {}",
        commit_paths.join(" ")
    ));
    if ctx.control.is_cancelled() {
        return StageStep::Cancelled;
    }
    match git.run_reported(root, &args, None, "git commit", ctx.log) {
        Ok(out) if out.success => {}
        Ok(out) => {
            if ctx.control.is_cancelled() {
                return StageStep::Cancelled;
            }
            // 用 Git 实际解析的身份判定配置错误，不依赖诊断语言。
            if let Err(error) = check_commit_identity(git, root, ctx.control) {
                tracing::error!(
                    event = "git_commit_rejected",
                    stage = "commit",
                    error_type = "identity_missing",
                    "Git 提交身份未配置，停止任务"
                );
                return if ctx.control.is_cancelled() {
                    StageStep::Cancelled
                } else {
                    StageStep::Fatal(format!("{error:#}"))
                };
            }
            if ctx.control.is_cancelled() {
                return StageStep::Cancelled;
            }
            // 非零退出也可能发生在实际提交之后；按真实路径状态核实，
            // 后续仍执行 G-05 验证，不能把“nothing to commit”翻译当作协议。
            let mut check: Vec<&str> = vec!["status", "--porcelain=v1", "-z", "--"];
            check.extend(commit_paths.iter().map(String::as_str));
            match git.run_ok(root, &check) {
                Ok(text) if text.is_empty() => {}
                Ok(_) => {
                    (ctx.log)(&format!(
                        "git commit 失败：{}",
                        summarize(&output_text(&out.stderr), &output_text(&out.stdout))
                    ));
                    if !ctx.wait_retry(attempt) {
                        return StageStep::Cancelled;
                    }
                    return StageStep::Retry;
                }
                Err(error) => {
                    return StageStep::Fatal(format!("核实提交状态失败：{error:#}"));
                }
            }
        }
        Err(error) => {
            (ctx.log)(&format!("git commit 失败：{error:#}"));
            if !ctx.wait_retry(attempt) {
                return StageStep::Cancelled;
            }
            return StageStep::Retry;
        }
    }
    StageStep::Done
}

/// F12/G-12/G-16：统计 HEAD 与本地已知 upstream 引用的提交差集，返回
/// (upstream 领先数, 本地领先数)。不访问远端，因此不能据此确认实际远端一致。
/// porcelain 干净也不代表本地没有尚未推送的提交。
fn ahead_behind(git: &dyn GitRunner, root: &Path) -> Result<(u64, u64)> {
    let out = git
        .run(
            root,
            &["rev-list", "--left-right", "--count", "@{u}...HEAD"],
        )
        .with_context(|| "执行 git rev-list 失败".to_string())?;
    if let Some(note) = out.truncation_note() {
        bail!("无法核对本地领先提交：{note}");
    }
    if !out.success {
        bail!(
            "git rev-list 失败：{}",
            summarize(&output_text(&out.stderr), &output_text(&out.stdout))
        );
    }
    let text = output_text(&out.stdout);
    let mut parts = text.split_whitespace();
    let (Some(behind), Some(ahead)) = (parts.next(), parts.next()) else {
        bail!("无法解析 git rev-list --count 输出：{text:?}");
    };
    let behind: u64 = behind
        .parse()
        .with_context(|| format!("无法解析远端领先数 {behind:?}"))?;
    let ahead: u64 = ahead
        .parse()
        .with_context(|| format!("无法解析本地领先数 {ahead:?}"))?;
    if parts.next().is_some() {
        bail!("无法解析 git rev-list --count 输出：{text:?}");
    }
    Ok((behind, ahead))
}

/// 先续办本工具已核验、但尚未确认推送的一项；不能确认归属时不得越过它提交下一项。
fn recover_pending(git: &dyn GitRunner, info: &RepoInfo, ctx: &Ctx<'_>, ahead: u64) -> Result<Option<Pending>> {
    let pending = Pending::load(git, &info.root)?;
    if ahead == 0 && pending.is_none() {
        return Ok(None);
    }
    let head = head_id(git, &info.root, ctx.control)?;
    let Some(mut pending) = pending else {
        tracing::error!(event = "git_recovery_unverified", ahead, "不能核实本地领先提交属于已核验的逐文件任务");
        bail!("本地领先 upstream {ahead} 个提交，未能确认它们已通过本工具的提交核验；不会自动推送或开始下一项，请先在 Git 中核对并处理这些提交");
    };
    pending.verify_destination(ctx.branch, ctx.push_url)?;
    if !pending.matches_target(&info.upstream_remote, &info.upstream_branch) {
        bail!("上游远端或目标分支已变化，已保留待推送记录");
    }
    if let Some(conflict) = &pending.conflict {
        let expected_staged = if conflict.generation.is_some() {
            // 外部合并必须恰有原来的两个父提交，且不能借解决冲突带入其他文件。
            let tip = git.run_ok(&info.root, &["rev-list", "--parents", "-n", "1", "HEAD"])?;
            if !tip.split_whitespace().eq([head.as_str(), pending.head.as_str(), conflict.incoming.as_str()]) {
                bail!("HEAD 不是本次冲突的合并提交，已保留待推送记录");
            }
            let committed = git.run_ok(&info.root, &[
                "diff", "--raw", "--no-abbrev", "--no-renames", "--ignore-submodules=none",
                "-z", "HEAD^1", "HEAD", "--",
            ])?;
            if !staging_matches(&conflict.staged, &committed, &conflict.paths)? {
                bail!("外部合并提交改动了非冲突文件，已保留待推送记录");
            }
            ""
        } else {
            if pending.head != head {
                bail!("自动暂存恢复冲突后的 HEAD 已变化，已保留待推送记录");
            }
            conflict.staged.as_str()
        };
        let staged = staged_diff(git, &info.root, ctx.control)?;
        if !staging_matches(expected_staged, &staged, &conflict.paths)? {
            bail!("解决冲突后暂存区含有额外改动，已保留待推送记录");
        }
        tracing::info!(event = "git_merge_resume_verified", external_commit = conflict.generation.is_some(),
            "已核实冲突解决后的提交和非冲突路径");
        pending.head = head;
        pending.conflict = None;
        if ahead != 0 {
            pending.save(git, &info.root)?;
        }
    } else if pending.head != head {
        bail!("HEAD 已从待推送提交 {} 变为 {head}，已保留待推送记录", pending.head);
    }
    if ahead == 0 {
        // 只有原分支、原目标和提交仍匹配时，才可按已同步处理，避免新任务覆盖旧凭据。
        ctx.control.check_cancelled()?;
        Pending::clear(git, &info.root);
        return Ok(None);
    }
    Ok(Some(pending))
}

fn finish_without_changes(behind: u64) -> String {
    if behind == 0 {
        "没有需要提交的变更：HEAD 与本地已知 upstream 记录一致，未核实实际远端状态".into()
    } else {
        format!("没有需要提交的变更：本地没有领先远端的提交（远端领先 {behind} 个提交，本工具不自动拉取）")
    }
}

/// 主入口：逐文件提交并推送（G-03~G-16）。返回收尾文案（状态与统计），
/// 详细过程经 `log`/`status` 回调实时上报（G-14）。
/// `repo` 可位于仓库子目录；验证后统一从仓库根执行，合并暂存区保护覆盖整个仓库。
/// `unit` 为退避基准（生产用 [`BACKOFF_UNIT`]，测试注入小值）。
pub fn run(
    git: &Path,
    repo: &Path,
    control: &Control,
    shared: &Arc<GitShared>,
    log: &dyn Fn(&str),
    status: &dyn Fn(&str),
    unit: Duration,
) -> String {
    let operation = jchtools_foundation::logging::operation_span("git", "task");
    let _entered = operation.enter();
    tracing::info!(event = "git_task_started", "Git 任务开始");
    let started = std::time::Instant::now();
    let result = run_task(
        &ProcessGit::new(git),
        repo,
        control,
        shared,
        log,
        status,
        unit,
    );
    let state = shared.state();
    let total = shared.total.load(Ordering::Relaxed);
    let done = shared.done.load(Ordering::Relaxed);
    let last_retry_attempt = shared.retry.load(Ordering::Relaxed);
    let elapsed_ms = jchtools_foundation::logging::elapsed_ms(started);
    match state.as_str() {
        "完成" => tracing::info!(
            event = "git_task_completed",
            state = "success",
            total,
            done,
            last_retry_attempt,
            elapsed_ms,
            "Git 任务完成"
        ),
        "已停止" => tracing::info!(
            event = "git_task_cancelled",
            state = "cancelled",
            total,
            done,
            last_retry_attempt,
            elapsed_ms,
            "Git 任务已停止"
        ),
        "冲突" => tracing::error!(
            event = "git_task_failed",
            state = "conflict",
            total,
            done,
            last_retry_attempt,
            elapsed_ms,
            "Git 任务因合并冲突停止"
        ),
        _ => tracing::error!(
            event = "git_task_failed",
            state = "failed",
            total,
            done,
            last_retry_attempt,
            elapsed_ms,
            "Git 任务失败，详见关联阶段"
        ),
    }
    result
}

fn run_task(
    git: &dyn GitRunner,
    repo: &Path,
    control: &Control,
    shared: &Arc<GitShared>,
    log: &dyn Fn(&str),
    status: &dyn Fn(&str),
    unit: Duration,
) -> String {
    shared.total.store(0, Ordering::Relaxed);
    shared.done.store(0, Ordering::Relaxed);
    shared.set_current("");
    shared.set_state("检查仓库");
    shared.set_stage("扫描");
    status("正在验证仓库（分支、upstream 与仓库状态）");
    let probe = Probe(git, control);
    let stopped = || {
        shared.set_state("已停止");
        shared.set_stage("已停止");
        String::from("任务已停止：尚未开始处理文件")
    };
    let info = match inspect_with(&probe, repo) {
        _ if control.is_cancelled() => return stopped(),
        Ok(info) => info,
        Err(error) => {
            tracing::error!(
                event = "git_preflight_failed",
                stage = "inspect",
                error_type = "repository_invalid",
                "Git 仓库检查失败"
            );
            let text = format!("{error:#}");
            shared.set_failed();
            return format!("无法开始：{text}");
        }
    };
    // G-06：后续命令统一从仓库根执行，避免 diff.relative 将合并范围检查
    // 限制在用户选定的子目录，却由 commit --no-edit 提交整个暂存区。
    let repo = info.root.as_path();
    GitShared::set_text(&shared.repo, &info.root.display().to_string());
    GitShared::set_text(&shared.branch, &info.branch);
    GitShared::set_text(&shared.upstream, &info.upstream);
    log(&format!(
        "仓库：{}\n分支：{}\nupstream：{}",
        info.root.display(),
        info.branch,
        info.upstream
    ));
    // F10/P-03/G-08：任务启动预检——在任何写命令之前核实裸 git push 的实际推送
    // 目标确实是 upstream 远端，且没有会改变推送对象/范围的用户配置（只读检查）。
    tracing::debug!(
        event = "git_stage_started",
        stage = "push_target_preflight",
        "开始验证 Git 推送目标策略"
    );
    let push_url = match push_target_preflight(
        &probe,
        repo,
        &info.branch,
        &info.upstream_remote,
        &info.upstream_branch,
    ) {
        _ if control.is_cancelled() => return stopped(),
        Ok(url) => url,
        Err(error) => {
            tracing::error!(
                event = "git_preflight_failed",
                stage = "push_target",
                error_type = "target_policy",
                "Git 推送目标预检失败"
            );
            shared.set_failed();
            return format!("无法开始：{error:#}");
        }
    };
    tracing::debug!(
        event = "git_stage_completed",
        stage = "push_target_preflight",
        result = "allowed",
        "Git 推送目标策略验证通过"
    );
    // 预检通过后进入实际处理：总体状态不再停留在「检查仓库」，直到出现终态。
    shared.set_state("运行中");
    // 中间态处理（G-06/G-11）；任务级公共上下文在此构造，供中间态续接与
    // 后续逐文件处理复用。
    let ctx = Ctx {
        branch: &info.branch,
        push_url: &push_url,
        control,
        shared,
        log,
        unit,
    };
    tracing::debug!(
        event = "git_stage_started",
        stage = "middle_state",
        "开始检查 Git 仓库中间态"
    );
    match middle_state_with(&probe, repo) {
        _ if control.is_cancelled() => return stopped(),
        Ok(MiddleState::Clean) => {}
        Ok(MiddleState::Merge { unresolved }) => {
            if unresolved.is_empty() {
                let pending = match confirm_merge_ownership(&probe, &info, &ctx) {
                    Ok(pending) => pending,
                    Err(_) if control.is_cancelled() => {
                        shared.set_state("已停止");
                        return "任务已停止：保留未完成的合并".into();
                    }
                    Err(error) => {
                        shared.set_failed();
                        tracing::error!(event = "git_merge_resume_refused", "无法安全续办合并，已保留现场");
                        return format!("{error:#}");
                    }
                };
                shared.set_current(&pending.path);
                shared.total.store(1, Ordering::Relaxed);
                if let Some(text) = resume_resolved_merge(git, repo, pending, &ctx) {
                    return text;
                }
                shared.done.store(1, Ordering::Relaxed);
            } else {
                shared.set_state("冲突");
                shared.set_stage("冲突");
                let text = format!(
                    "仓库存在未解决的合并冲突（{} 个文件：{}）；请在仓库中解决冲突后重新开始任务，已成功推送的文件不会被重复提交（G-11/G-12）",
                    unresolved.len(),
                    unresolved.join("、")
                );
                return text;
            }
        }
        Ok(MiddleState::Other(kind)) => {
            tracing::error!(
                event = "git_preflight_failed",
                stage = "middle_state",
                error_type = "unfinished_operation",
                operation_kind = kind,
                "仓库处于未完成操作，不能安全逐文件提交"
            );
            let text = format!(
                "仓库处于未完成的 {kind}，无法安全保证单文件提交；请先手动完成或中止（G-06）"
            );
            shared.set_failed();
            return text;
        }
        Err(error) => {
            tracing::error!(
                event = "git_preflight_failed",
                stage = "middle_state",
                error_type = "git_query_failed",
                "Git 仓库中间态检查失败"
            );
            let text = format!("检查仓库状态失败：{error:#}");
            shared.set_failed();
            return text;
        }
    }
    tracing::debug!(
        event = "git_stage_completed",
        stage = "middle_state",
        result = "ready",
        "Git 仓库中间态检查及必要续接完成"
    );
    if control.is_cancelled() {
        shared.set_state("已停止");
        return "任务已停止：尚未开始处理文件".into();
    }
    // 扫描（G-12）
    shared.set_stage("扫描");
    status("正在扫描未提交变更（以 git 状态为准）");
    let scan = status_changes_with(&probe, &info.root);
    if control.is_cancelled() {
        shared.set_state("已停止");
        return "任务已停止：尚未开始处理文件".into();
    }
    let changes = match scan {
        Ok(changes) => changes,
        Err(error) => {
            tracing::error!(
                event = "git_scan_failed",
                stage = "status_scan",
                error_type = "status_query_or_parse",
                "Git 未提交变更扫描失败"
            );
            let text = format!("{error:#}");
            shared.set_failed();
            return format!("扫描失败：{text}");
        }
    };
    let sync = ahead_behind(&probe, repo);
    if control.is_cancelled() {
        shared.set_state("已停止");
        return "任务已停止：未开始处理新的文件".into();
    }
    let (behind, ahead) = match sync {
        Ok(counts) => counts,
        Err(error) => {
            tracing::error!(event = "git_sync_status_failed", stage = "ahead_behind", "无法核实本地与上游的提交差异");
            shared.set_failed();
            return format!("无法核实与远端的同步状态：{error:#}");
        }
    };
    let mut done = shared.done.load(Ordering::Relaxed);
    let mut total = changes.len() as u64 + done;
    let pending = match recover_pending(&probe, &info, &ctx, ahead) {
        _ if control.is_cancelled() => {
            shared.set_state("已停止");
            return "任务已停止：未开始处理新的文件".into();
        }
        Ok(pending) => pending,
        Err(error) => {
            tracing::error!(event = "git_recovery_refused", ahead, branch = %info.branch,
                error_type = "pending_verification_failed", "核对待推送记录失败，未启动下一项");
            shared.set_failed();
            return format!("{error:#}");
        }
    };
    if let Some(mut pending) = pending {
        total += 1;
        shared.total.store(total, Ordering::Relaxed);
        shared.set_current(&pending.path);
        status(&format!("正在补推已核验的文件：{}", pending.path));
        match push_with_retry(git, repo, &mut pending, &ctx, &mut 0) {
            StepOutcome::Done => {
                done += 1;
                shared.done.store(done, Ordering::Relaxed);
                log(&format!("已补推已核验的文件：{}", pending.path));
            }
            StepOutcome::Cancelled => {
                shared.set_state("已停止");
                return "任务已停止：补推尚未成功，本地提交保留".into();
            }
            StepOutcome::PushUnconfirmed => {
                shared.set_state("已停止");
                return "任务已停止：未收到补推结果，请核对远端，本地提交保留".into();
            }
            StepOutcome::Conflict(files) => {
                shared.set_state("冲突");
                shared.set_stage("冲突");
                return format!("补推时自动合并出现冲突（{}）；已保留现场，请解决后重新开始（G-11）", files.join("、"));
            }
            StepOutcome::Fatal(reason) => {
                shared.set_failed();
                return format!("补推停止：{reason}");
            }
        }
    }
    tracing::debug!(
        event = "git_scan_completed",
        change_count = changes.len(),
        "Git 未提交变更扫描完成"
    );
    shared.total.store(total, Ordering::Relaxed);
    log(&format!("待处理变更：{total} 个逻辑文件变更"));
    if total == 0 {
        shared.set_state("完成");
        shared.set_stage("完成");
        return finish_without_changes(behind);
    }
    for change in &changes {
        if control.is_cancelled() {
            break;
        }
        shared.set_current(&change.display_path());
        status(&format!(
            "正在处理 {}（{done} / {total}）",
            change.display_path()
        ));
        log(&format!("开始处理：{}", change.display_path()));
        match process_change(
            git,
            &info.root,
            change,
            &info.upstream_remote,
            &info.upstream_branch,
            &ctx,
        ) {
            StepOutcome::Done => {
                done += 1;
                shared.done.store(done, Ordering::Relaxed);
                status(&format!(
                    "已完成 {done} / {total}：{}",
                    change.display_path()
                ));
            }
            StepOutcome::Cancelled => break,
            StepOutcome::PushUnconfirmed => {
                shared.set_state("已停止");
                return format!("任务已停止：已完成 {done} / {total}；当前推送结果未确认，请核对远端，本地提交保留");
            }
            StepOutcome::Conflict(files) => {
                shared.set_state("冲突");
                shared.set_stage("冲突");
                let text = format!(
                    "自动合并出现冲突（当前文件：{}，阶段：merge）：冲突文件 {} 个（{}）。已停止自动处理并保留冲突现场；请在仓库中解决冲突后重新开始任务继续（G-11）",
                    change.display_path(),
                    files.len(),
                    files.join("、")
                );
                return text;
            }
            StepOutcome::Fatal(reason) => {
                shared.set_failed();
                let text = format!(
                    "任务停止：{reason}（已完成 {done} / {total}；成功推送的文件保持成功）"
                );
                return text;
            }
        }
    }
    if control.is_cancelled() {
        shared.set_state("已停止");
        return format!(
            "任务已停止：已完成 {done} / {total}；已成功 commit + push 的文件保持成功状态（G-15）"
        );
    }
    shared.set_state("完成");
    shared.set_stage("完成");
    format!("全部完成：{done} / {total} 个文件已逐个 commit 并 push 成功")
}

fn confirm_merge_ownership(git: &dyn GitRunner, info: &RepoInfo, ctx: &Ctx<'_>) -> Result<Pending> {
    let control = ctx.control;
    control.check_cancelled()?;
    let root = &info.root;
    const UNOWNED: &str = "无法确认此合并由本工具启动；已保留现场，未提交或推送，请在 Git 中手动处理";
    let pending = Pending::load(git, root)?.context(UNOWNED)?;
    pending.verify_destination(ctx.branch, ctx.push_url)?;
    let conflict = pending.conflict.as_ref().context(UNOWNED)?;
    if !pending.matches_target(&info.upstream_remote, &info.upstream_branch)
        || conflict.generation.as_ref().context(UNOWNED)? != &merge_generation(git, root).context(UNOWNED)?
    {
        bail!("{UNOWNED}");
    }
    let parents = git.run_ok(root, &["rev-parse", "HEAD", "MERGE_HEAD"])?;
    control.check_cancelled()?;
    if !parents.split_whitespace().eq([pending.head.as_str(), conflict.incoming.as_str()]) {
        bail!("{UNOWNED}");
    }
    let current = staged_diff(git, root, control)?;
    if !staging_matches(&conflict.staged, &current, &conflict.paths)? {
        bail!("合并暂存区含有额外改动或已变更非冲突文件（G-06）；已保留现场，未提交或推送，请先核对暂存内容");
    }
    Ok(pending)
}

/// 已解决合并的续接（G-11 续段）：完成合并提交并补推；合并提交必须推送成功
/// 才算完成当前任务。返回 `None` 表示继续扫描剩余变更，`Some(终止文案)` 由
/// [`run_task`] 原样返回；取消/失败时的 set_state/set_stage 写入留在本函数内。
fn resume_resolved_merge(
    git: &dyn GitRunner,
    repo: &Path,
    mut pending: Pending,
    ctx: &Ctx<'_>,
) -> Option<String> {
    // F13/G-15：完成合并提交也是一条会改仓库状态的 git 命令，启动前检查
    // 停止标志——停止后不得再启动任何 git 命令。
    if ctx.control.is_cancelled() {
        ctx.shared.set_state("已停止");
        return Some("任务已停止：合并已解决但尚未完成合并提交（可重新开始任务继续）".into());
    }
    // 用户已在冲突后解决并暂存：完成合并提交后继续（G-11 续段）。
    // 合并提交必须推送成功才算完成当前任务，然后继续扫描剩余变更。
    let mut attempt = 0u64;
    match complete_merge_commit(git, repo, ctx, &mut attempt) {
        StepOutcome::Done => {}
        StepOutcome::Cancelled | StepOutcome::PushUnconfirmed => {
            ctx.shared.set_state("已停止");
            return Some("任务已停止：已保留合并现场与本地提交，下次按 Git 实际状态继续".into());
        }
        StepOutcome::Conflict(files) => {
            ctx.shared.set_state("冲突");
            ctx.shared.set_stage("冲突");
            let text = format!(
                "完成合并提交时发现未解决冲突（{} 个文件：{}）；已停止并保留现场（G-11）",
                files.len(),
                files.join("、")
            );
            return Some(text);
        }
        StepOutcome::Fatal(reason) => {
            ctx.shared.set_failed();
            return Some(reason);
        }
    }
    if ctx.control.is_cancelled() {
        ctx.shared.set_state("已停止");
        return Some("任务已停止：合并提交已在本地完成，尚未启动推送".into());
    }
    if let Err(error) = refresh_pending_head(git, repo, ctx.control, &mut pending) {
        if ctx.control.is_cancelled() {
            ctx.shared.set_state("已停止");
            return Some("任务已停止：合并提交已在本地完成，尚未启动推送".into());
        }
        ctx.shared.set_failed();
        return Some(format!("无法保存已合并的待推送状态：{error:#}"));
    }
    match push_with_retry(git, repo, &mut pending, ctx, &mut 0) {
        StepOutcome::Done => {
            (ctx.log)("合并提交已 push 成功；继续扫描剩余变更");
        }
        StepOutcome::Cancelled => {
            ctx.shared.set_state("已停止");
            return Some("任务已停止：合并提交已在本地完成，推送尚未成功".into());
        }
        StepOutcome::PushUnconfirmed => {
            ctx.shared.set_state("已停止");
            return Some("任务已停止：合并提交已在本地完成，未收到推送结果，请核对远端".into());
        }
        StepOutcome::Conflict(files) => {
            ctx.shared.set_state("冲突");
            ctx.shared.set_stage("冲突");
            let text = format!(
                "合并提交的推送再次遇到冲突（{} 个文件：{}）；请解决后重新开始任务（G-11）",
                files.len(),
                files.join("、")
            );
            return Some(text);
        }
        StepOutcome::Fatal(reason) => {
            ctx.shared.set_failed();
            let text = format!("合并提交推送失败：{reason}");
            return Some(text);
        }
    }
    None
}
