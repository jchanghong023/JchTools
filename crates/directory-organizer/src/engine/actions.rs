use crate::planner::{self, task_git_roots};
use anyhow::{Context, Result};
use jchtools_file_core::{
    control::TaskCancelled,
    fsutil,
    model::{Action, ActionKind},
    platform::{self, DeleteResult},
    task::{observe, Job},
};
use rayon::prelude::*;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

pub(super) fn is_selected_delete(action: &Action) -> bool {
    action.kind == ActionKind::Delete && action.selected && action.state == "pending"
}

fn record_action_failure(job: &mut Job, action: &Action, error: &anyhow::Error) -> Result<()> {
    tracing::error!(event = "action_failed", action_id = action.id, action_kind = ?action.kind,
        stage = "execute", error_type = "action_boundary",
        error_code = error.chain().find_map(|cause| cause.downcast_ref::<std::io::Error>()).and_then(std::io::Error::raw_os_error),
        "计划动作执行失败");
    job.summary.errors += 1;
    job.db.mark_action(action.id, "failed")?;
    // 失败日志统一 phase「执行」、带目标，便于按口径筛选。
    job.log(
        "执行",
        &action.source,
        action.target.as_deref().unwrap_or(""),
        "失败",
        &format!("{error:#}"),
        0,
    )?;
    Ok(())
}

pub(super) fn record_unselected(job: &mut Job, action: &Action) -> Result<()> {
    job.context.control.checkpoint()?;
    job.summary.skipped += 1;
    job.db.mark_action(action.id, "unselected")
}

/// 并行执行一段相互独立的删除类动作：先整段记审计（意图先于任何变更落账），
/// 再在 IO 池上并行做文件系统变更，最后按段内顺序串行结算（日志、计数、任务库状态）。
/// 路径只用字符串级校验（safe_relative）：P-08 假定处理期间文件不被其他程序改动，
/// 且 platform::remove 自身复查链接并拒绝非空目录；写入类动作仍走 safe_join 全校验。
pub(super) fn execute_run(
    job: &mut Job,
    pool: &rayon::ThreadPool,
    run: &[Action],
    identities: &mut HashSet<String>,
) -> Result<()> {
    job.context.control.checkpoint()?;
    job.context.status(if run.len() > 1 {
        format!(
            "执行 {:?}：{} 等 {} 项",
            run[0].kind,
            run[0].source,
            run.len()
        )
    } else {
        format!("执行 {:?}：{}", run[0].kind, run[0].source)
    });
    let size = |action: &Action| action.expected.as_ref().map_or(0, |snapshot| snapshot.size);
    for action in run {
        let action_span =
            tracing::info_span!("task_action", action_id = action.id, action_kind = ?action.kind);
        let _action_entered = action_span.enter();
        job.log(
            "删除",
            &action.source,
            "",
            "准备",
            &action.reason,
            size(action),
        )?;
    }
    let mut targets = Vec::with_capacity(run.len());
    for action in run {
        let path = job.root.join(fsutil::safe_relative(&action.source)?);
        targets.push((path, action.mode, action.id));
    }
    let control = job.context.control.clone();
    let parent_span = tracing::Span::current();
    let results: Vec<_> = pool.install(|| {
        targets
            .par_iter()
            .map(|(path, mode, action_id)| {
                let _entered = parent_span.enter();
                let action_span = tracing::info_span!("task_action", action_id = action_id);
                let _action_entered = action_span.enter();
                observe("parallel_action", Some(&control), |stage| {
                    *stage = "delete_file";
                    platform::remove(path, *mode, &control)
                })
            })
            .collect()
    });
    settle_parallel_results(job, run, results, identities)
}

pub(super) fn settle_parallel_results(
    job: &mut Job,
    run: &[Action],
    results: Vec<Result<DeleteResult>>,
    identities: &mut HashSet<String>,
) -> Result<()> {
    let size = |action: &Action| action.expected.as_ref().map_or(0, |snapshot| snapshot.size);
    let mut cancellation = None;
    for (action, result) in run.iter().zip(results) {
        let action_span =
            tracing::info_span!("task_action", action_id = action.id, action_kind = ?action.kind);
        let _action_entered = action_span.enter();
        match result {
            Err(error) if error.is::<TaskCancelled>() => {
                // 并行文件操作已全部返回；先登记同批成功项，再按取消收尾。
                // 未启动/未完成的取消项保持 pending，不计失败或完成数。
                cancellation.get_or_insert(error);
                continue;
            }
            Err(error) => record_action_failure(job, action, &error)?,
            Ok(DeleteResult::Kept) => {
                job.summary.skipped += 1;
                job.log(
                    "删除",
                    &action.source,
                    "",
                    "保留",
                    &action.reason,
                    size(action),
                )?;
                job.db.mark_action(action.id, "skipped")?;
            }
            Ok(DeleteResult::Permanent) => {
                record_permanent_delete(job, action, identities)?;
                job.log(
                    "删除",
                    &action.source,
                    "",
                    "已永久删除",
                    &action.reason,
                    size(action),
                )?;
                job.db.mark_action(action.id, "done")?;
            }
        }
        job.context
            .control
            .completed
            .fetch_add(1, Ordering::Relaxed);
    }
    if let Some(error) = cancellation {
        return Err(error);
    }
    job.context.control.check_cancelled()
}

fn record_permanent_delete(
    job: &mut Job,
    action: &Action,
    identities: &mut HashSet<String>,
) -> Result<()> {
    job.summary.deleted += 1;
    job.summary.permanent_bytes =
        job.summary
            .permanent_bytes
            .saturating_add(planner::count_logical_bytes(
                action.expected.as_ref(),
                identities,
            ));
    job.db.deactivate_file_rel(&action.source)?;
    Ok(())
}
/// 执行所有归类/项目移动，并处理「目标是另一项源」的依赖。
/// `a -> b` 与 `b -> c` 要先释放依赖源；交换环则先把一个源临时暂存。
/// Git 项目根始终受保护，直到其 C-14 Move 真正成功；失败后拒绝树内目标，独立项继续执行。
pub(super) fn execute_planned_moves(job: &mut Job) -> Result<()> {
    let mut actions = Vec::new();
    let mut cursor = 0;
    loop {
        let page = job.db.actions_page_filtered(cursor, 256, Some("move"))?;
        if page.is_empty() {
            break;
        }
        cursor = page.last().map_or(cursor, |action| action.id);
        actions.extend(page.into_iter().filter(|action| action.state == "pending"));
    }
    if actions.is_empty() {
        return Ok(());
    }
    let mut protected_git_roots: HashSet<_> = task_git_roots(&job.db)?
        .into_iter()
        .map(|root| fsutil::fold_rel(&root))
        .collect();
    // 未勾选项先按计划顺序结算，不占用移动源。
    let mut unselected = actions.iter().filter(|action| !action.selected).peekable();
    while unselected.peek().is_some() {
        super::apply_batch(job, |job| {
            for action in unselected.by_ref().take(super::APPLY_BATCH) {
                record_unselected(job, action)?;
            }
            Ok(())
        })?;
    }
    actions.retain(|action| action.selected);
    let sources: Vec<_> = actions
        .iter()
        .map(|a| fsutil::fold_rel(&a.source))
        .collect();
    let targets: Vec<_> = actions
        .iter()
        .map(|a| a.target.as_deref().map(fsutil::fold_rel))
        .collect();
    let mut schedule = MoveSchedule::new(&sources, &targets, &protected_git_roots);
    // 交换环可能跨事务，暂存守卫随动作而非批次存活。
    let mut staged = HashMap::new();
    let mut remaining = actions.len();
    while remaining > 0 {
        super::apply_batch(job, |job| {
            for _ in 0..remaining.min(super::APPLY_BATCH) {
                let index = if let Some(index) = schedule.ready.pop_first() {
                    index
                } else {
                    job.context.control.checkpoint()?;
                    let index = schedule.cycle_source()?;
                    let action = &actions[index];
                    let source = fsutil::safe_join(&job.root, &action.source)?;
                    match stage_move(&source, action.id) {
                        Ok(stage) => {
                            staged.insert(index, stage);
                            schedule.release(index);
                            continue;
                        }
                        Err(error) => {
                            record_move_failure(job, action, &error)?;
                            job.context
                                .control
                                .completed
                                .fetch_add(1, Ordering::Relaxed);
                            schedule.release(index);
                            remaining -= 1;
                            continue;
                        }
                    }
                };
                let action = &actions[index];
                let stage = staged.remove(&index);
                let original;
                let source = if let Some((_, path)) = &stage {
                    path
                } else {
                    original = fsutil::safe_join(&job.root, &action.source)?;
                    &original
                };
                let protected = targets[index].as_deref().and_then(|target| {
                    prefixes(target).find(|root| protected_git_roots.contains(*root))
                });
                let moved = execute_move_sequential(
                    job,
                    action,
                    source,
                    stage.is_none() && staged.is_empty(),
                    stage.is_some(),
                    protected,
                )?;
                if moved {
                    protected_git_roots.remove(&sources[index]);
                }
                schedule.release(index);
                remaining -= 1;
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn prefixes(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/')
        .map(move |(end, _)| &path[..end])
        .chain(std::iter::once(path))
}

/// 仅在源释放时通知等待它的项；就绪集合按计划序号取最小值，保留原来的执行顺序。
struct MoveSchedule {
    ready: BTreeSet<usize>,
    occupied: BTreeSet<usize>,
    blockers: Vec<Vec<usize>>,
    waiters: Vec<Vec<usize>>,
    needed: Vec<usize>,
}

impl MoveSchedule {
    fn new(sources: &[String], targets: &[Option<String>], git: &HashSet<String>) -> Self {
        let mut owners: HashMap<&str, Vec<usize>> = HashMap::new();
        for (index, source) in sources.iter().enumerate() {
            owners.entry(source).or_default().push(index);
        }
        let mut blockers = vec![Vec::new(); sources.len()];
        let mut waiters = vec![Vec::new(); sources.len()];
        let mut ready = BTreeSet::new();
        for (index, target) in targets.iter().enumerate() {
            if let Some(target) = target {
                for root in prefixes(target) {
                    // 精确占用及选中移动的 Git 祖先均须先释放。
                    if root != target && !git.contains(root) {
                        continue;
                    }
                    if let Some(indices) = owners.get(root) {
                        for &owner in indices {
                            if owner != index {
                                blockers[index].push(owner);
                                waiters[owner].push(index);
                            }
                        }
                    }
                }
            }
            if blockers[index].is_empty() {
                ready.insert(index);
            }
        }
        Self {
            ready,
            occupied: (0..sources.len()).collect(),
            needed: blockers.iter().map(Vec::len).collect(),
            blockers,
            waiters,
        }
    }

    fn release(&mut self, index: usize) {
        self.occupied.remove(&index);
        for waiter in self.waiters[index].drain(..) {
            self.needed[waiter] -= 1;
            if self.needed[waiter] == 0 {
                self.ready.insert(waiter);
            }
        }
    }

    // 没有就绪项时每个未释放的源都仍有依赖。沿依赖进入环，不暂存环外等待者。
    fn cycle_source(&self) -> Result<usize> {
        let mut index = *self
            .occupied
            .first()
            .context("移动依赖未完成但没有待释放的源")?;
        let mut seen = HashSet::new();
        while seen.insert(index) {
            index = *self.blockers[index]
                .iter()
                .find(|owner| self.occupied.contains(*owner))
                .context("未就绪的移动缺少依赖源")?;
        }
        Ok(index)
    }
}

fn stage_move(source: &Path, id: i64) -> Result<(MoveStageGuard, PathBuf)> {
    let guard = MoveStageGuard::new(source.parent().context("交换环源路径没有父目录")?)?;
    let temporary = guard.directory.join("content").join(id.to_string());
    fsutil::move_file_preserving_times(source, &temporary)?;
    Ok((guard, temporary))
}

pub(super) struct MoveStageGuard {
    pub(super) directory: PathBuf,
    pub(super) owner: String,
    pub(super) initialized: bool,
}

impl MoveStageGuard {
    pub(super) fn new(parent: &Path) -> Result<Self> {
        // 不复用任何既有容器（包括同名用户目录/Git/链接），只清理本次独占创建项。
        let container = (0u64..)
            .find_map(|index| {
                let path = parent.join(if index == 0 {
                    ".jchtools-work".to_string()
                } else {
                    fsutil::suffixed_candidate(".jchtools-work", "", index)
                });
                match fs::create_dir(&path) {
                    Ok(()) => Some(Ok(path)),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => None,
                    Err(error) => Some(Err(error)),
                }
            })
            .context("无法选择交换环暂存目录")??;
        let owner = uuid::Uuid::new_v4().to_string();
        let directory = container.join(&owner);
        if let Err(error) = fs::create_dir(&directory) {
            let _ = fs::remove_dir(&container);
            return Err(error).context("无法创建交换环暂存工作区");
        }
        // 独占创建后立即持有守卫，OWNER/content 初始化失败也只清理自己的空目录。
        let mut guard = Self {
            directory,
            owner,
            initialized: false,
        };
        fs::write(guard.directory.join("OWNER"), &guard.owner)
            .context("无法写入交换环暂存所有权标记")?;
        fs::create_dir(guard.directory.join("content")).context("无法创建交换环暂存内容目录")?;
        guard.initialized = true;
        Ok(guard)
    }
}

impl Drop for MoveStageGuard {
    fn drop(&mut self) {
        if self.initialized
            && fs::read_to_string(self.directory.join("OWNER"))
                .ok()
                .as_deref()
                != Some(self.owner.as_str())
        {
            return;
        }
        // 失败时 content 可能仍有唯一副本，绝不递归删除；保留完整标记供扫描保护和恢复。
        let Ok(entries) = fs::read_dir(&self.directory) else {
            return;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return;
            };
            if entry.file_name() != "OWNER" && entry.file_name() != "content" {
                return;
            }
        }
        match fs::remove_dir(self.directory.join("content")) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return,
        }
        match fs::remove_file(self.directory.join("OWNER")) {
            Ok(()) => {}
            Err(error) if !self.initialized && error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return,
        }
        if fs::remove_dir(&self.directory).is_ok() {
            if let Some(parent) = self.directory.parent() {
                let _ = fs::remove_dir(parent);
            }
        }
    }
}

fn execute_move_sequential(
    job: &mut Job,
    action: &Action,
    source: &Path,
    checkpoint: bool,
    restore_on_error: bool,
    protected_root: Option<&str>,
) -> Result<bool> {
    let span =
        tracing::info_span!("task_action", action_id = action.id, action_kind = ?action.kind);
    let _entered = span.enter();
    let control = job.context.control.clone();
    observe("execute_move", Some(&control), |stage| {
        *stage = "move_execution_and_record";
        if checkpoint {
            job.context.control.checkpoint()?;
        }
        job.context
            .status(format!("执行 {:?}：{}", action.kind, action.source));
        let result = match protected_root {
            Some(root) => Err(anyhow::anyhow!(
                "移动目标位于仍受保护的 Git 项目「{root}」内，按 H-06 保留源项"
            )),
            None => execute_move_at(job, action, source),
        };
        let moved = match result {
            Ok(()) => {
                job.db.mark_action(action.id, "done")?;
                true
            }
            Err(error) => {
                if restore_on_error {
                    let original = fsutil::safe_join(&job.root, &action.source)?;
                    if !original.exists() && source.exists() {
                        if let Err(restore_error) =
                            fsutil::move_file_preserving_times(source, &original)
                        {
                            job.log(
                        "移动",
                        &action.source,
                        "",
                        "恢复失败",
                        &format!(
                            "移动目标失败后，临时暂存无法恢复到原位置：{restore_error:#}；暂存路径：{}",
                            source.display()
                        ),
                        0,
                    )?;
                        }
                    } else if original.exists() && source.exists() {
                        job.log(
                            "移动",
                            &action.source,
                            "",
                            "恢复失败",
                            &format!(
                                "原位置已被占用，无法放回暂存中的文件；请从暂存路径恢复：{}",
                                source.display()
                            ),
                            0,
                        )?;
                    } else if !original.exists() {
                        job.log(
                            "移动",
                            &action.source,
                            "",
                            "恢复失败",
                            &format!(
                                "移动目标失败后原位置与临时暂存均不存在；暂存路径：{}",
                                source.display()
                            ),
                            0,
                        )?;
                    }
                }
                record_move_failure(job, action, &error)?;
                job.context.control.check_cancelled()?;
                false
            }
        };
        job.context
            .control
            .completed
            .fetch_add(1, Ordering::Relaxed);
        Ok(moved)
    })
}

fn record_move_failure(job: &mut Job, action: &Action, error: &anyhow::Error) -> Result<()> {
    tracing::error!(event = "action_failed", action_id = action.id, action_kind = ?action.kind,
        stage = "move", error_type = "action_boundary",
        error_code = error.chain().find_map(|cause| cause.downcast_ref::<std::io::Error>()).and_then(std::io::Error::raw_os_error),
        "计划移动执行失败");
    job.summary.errors += 1;
    job.db.mark_action(action.id, "failed")?;
    job.log(
        "执行",
        &action.source,
        action.target.as_deref().unwrap_or(""),
        "失败",
        &format!("{error:#}"),
        0,
    )?;
    Ok(())
}

fn execute_move_at(job: &mut Job, action: &Action, source: &Path) -> Result<()> {
    let target = fsutil::safe_join(
        &job.root,
        action.target.as_deref().context("移动操作缺少目标")?,
    )?;
    let parent_created = fsutil::ensure_parent(&job.root, &target)?;
    if parent_created && !job.config.recursive {
        let parent = target.parent().context("移动目标没有父目录")?;
        let rel = fsutil::relative_string(&job.root, parent)?;
        job.db.conn.execute(
            "INSERT OR IGNORE INTO organizer_created_dirs(rel) VALUES(?1)",
            [&rel],
        )?;
    }
    job.log(
        "移动",
        &action.source,
        action.target.as_deref().unwrap_or(""),
        "准备",
        &action.reason,
        action.expected.as_ref().map_or(0, |snapshot| snapshot.size),
    )?;
    tracing::debug!(event = "organizer_move_started", source = %source.display(), target = %target.display(), "开始移动文件");
    let moved = fsutil::move_file_preserving_times(source, &target);
    match &moved {
        Ok(()) => {
            tracing::debug!(event = "organizer_move_completed", source = %source.display(), target = %target.display(), "文件移动完成")
        }
        Err(error) => {
            tracing::error!(event = "organizer_move_failed", source = %source.display(), target = %target.display(), error_code = error.chain().find_map(|cause| cause.downcast_ref::<std::io::Error>()).and_then(std::io::Error::raw_os_error), "文件移动失败")
        }
    }
    moved?;
    job.summary.moved += 1;
    job.log(
        "移动",
        &action.source,
        action.target.as_deref().unwrap_or(""),
        "成功",
        &action.reason,
        0,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{execute_move_sequential, Action, ActionKind, MoveStageGuard};
    use crate::engine::test_support::Fixture;
    use jchtools_file_core::config::Config;
    use std::fs;

    #[test]
    fn failed_staged_move_restores_original_or_retains_recoverable_payload() {
        for original_occupied in [false, true] {
            let fixture = Fixture::new();
            fixture.write_now("blocked", b"existing file");
            let mut job = fixture.job(Config::default());
            let guard = MoveStageGuard::new(&fixture.root).unwrap();
            let staged = guard.directory.join("content/payload");
            fs::write(&staged, b"unique original bytes").unwrap();
            if original_occupied {
                fixture.write_now("original.txt", b"arrived during exchange");
            }
            let mut action = Action {
                kind: ActionKind::Move,
                source: "original.txt".into(),
                target: Some("blocked/destination.txt".into()),
                ..Action::default()
            };
            action.id = job.db.add_action(&action).unwrap();
            assert!(!execute_move_sequential(
                &mut job,
                &action,
                &staged,
                false,
                true,
                None,
            )
            .unwrap());
            assert_eq!(job.db.action(action.id).unwrap().state, "failed");
            let stage = guard.directory.clone();
            drop(guard);
            assert_eq!(fs::read(fixture.root.join("blocked")).unwrap(), b"existing file");
            if original_occupied {
                assert_eq!(fs::read(&staged).unwrap(), b"unique original bytes");
                assert_eq!(fs::read(fixture.root.join("original.txt")).unwrap(), b"arrived during exchange");
                let recovery: String = job.db.conn.query_row(
                    "SELECT reason FROM events WHERE result='恢复失败'",
                    [],
                    |row| row.get(0),
                ).unwrap();
                assert!(recovery.contains(&staged.display().to_string()));
            } else {
                assert_eq!(fs::read(fixture.root.join("original.txt")).unwrap(), b"unique original bytes");
                assert!(!stage.exists());
            }
        }
    }
}
