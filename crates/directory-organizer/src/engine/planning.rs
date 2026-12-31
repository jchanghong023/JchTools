use crate::planner::{empty_directories, path_is_at_or_below, task_git_roots};
use anyhow::{Context, Result};
use jchtools_file_core::{
    control::Control,
    db::Database,
    fsutil,
    model::{Action, ActionKind, SelectedFileActions},
    task::observe,
};
use rusqlite::params;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

/// apply 的锁目录决策：优先 prepare 记录的全局锁目录；记录缺失或失效时，仅当任务
/// 目录仍处于「…/tasks/<任务>」布局才退回上一级推导（搬到别的机器后放回新机器的
/// tasks/ 布局仍可执行），其余位置一律拒绝——不得在陌生位置创建锁文件。
/// 布局判定成立时 derived 必然已存在（它包含 tasks/ 这一级），无需再查 is_dir。
pub(super) fn lock_dir_for(directory: &Path, recorded: Option<&Path>) -> Result<PathBuf> {
    if let Some(recorded) = recorded.filter(|p| p.is_dir()) {
        return Ok(recorded.to_path_buf());
    }
    let derived = directory
        .parent()
        .and_then(Path::parent)
        .context("任务目录结构无效")?;
    // 盘根（X:\）与 UNC 共享根（\\server\share\）不是状态目录：在那里落锁会留下
    // 陌生位置的锁文件。判定：derived 不含任何 Normal 组件（盘根/共享根只有
    // Prefix+RootDir；UNC 前缀不可拆分，不能用祖先层数统计，否则会误拒共享盘上
    // 正常深度的状态目录）。
    let root_level = !derived
        .components()
        .any(|c| matches!(c, std::path::Component::Normal(_)));
    anyhow::ensure!(
        !root_level&&directory.parent().and_then(Path::file_name).is_some_and(|name|name=="tasks"),
        "任务库缺少有效的全局锁目录记录且任务目录已离开原位置；为避免互斥失效，请重新「解压与分析」后再执行");
    Ok(derived.to_path_buf())
}
/// C-01：按实际勾选重算会留在源位置的文件和依赖，不改变既有移动目标。
/// 必须收尾的空目录不是用户勾选项，使用本次分析资料重新推算预计结果。
pub fn recompute_plan(directory: &Path) -> Result<usize> {
    observe("recompute_plan", None, |stage| {
        *stage = "plan_database";
        let result: Result<usize> = (|| {
            // open_existing：任务库文件消失时不静默创建空库（apply 同口径）。
            let db = Database::open_existing(directory)?;
            let transaction = db.conn.unchecked_transaction()?;
            let status: String = db.get("status")?;
            anyhow::ensure!(
                status == "ready",
                "任务不是待确认状态（{status}），不重算受影响计划"
            );
            let move_kind = serde_json::to_string(&ActionKind::Move)?;
            let delete_kind = serde_json::to_string(&ActionKind::Delete)?;
            let mut cancelled = recompute_file_dependencies(&db)?;
            let (planned_empty, withdrawn) =
                empty_directories(&db, &Control::default(), db.config()?.recursive)?;
            cancelled += withdrawn;
            // 文件勾选与空目录预估使用同一事务提交。
            let (deletes, moves): (i64, i64) = transaction.query_row(
                "SELECT COUNT(*) FILTER (WHERE kind=?1), COUNT(*) FILTER (WHERE kind=?2)
                 FROM actions WHERE selected=1 AND state='pending' AND kind IN (?1, ?2)",
                params![delete_kind, move_kind],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let selected = SelectedFileActions {
                delete: u64::try_from(deletes)?,
                move_count: u64::try_from(moves)?,
            };
            let mut summary = db.summary()?;
            summary.selected_file_actions = Some(selected);
            summary.planned_empty = planned_empty;
            db.set("summary", &summary)?;
            transaction.commit()?;
            Ok(cancelled)
        })();
        if let Ok(count) = &result {
            tracing::debug!(
                event = "plan_recomputed",
                deselected = count,
                "计划重算完成"
            );
        }
        result
    })
}

fn recompute_file_dependencies(db: &Database) -> Result<usize> {
    const DEPENDENCY_NOTE: &str = "；依赖失效：";
    let mut actions = Vec::new();
    let mut cursor = 0;
    loop {
        let page = db.actions_page(cursor, 256)?;
        if page.is_empty() {
            break;
        }
        cursor = page.last().map_or(cursor, |row| row.id);
        actions.extend(page.into_iter().filter(|row| {
            row.state == "pending" && row.kind != ActionKind::EmptyDirectory
        }));
    }
    // 互相依赖的两项不可能在同一点击中恢复。先合并仍在等待的显式选择，
    // 再统一求出可执行集合；不能让默认选中项在依赖恢复后自行复活。
    let mut requested = db.requested_selections()?;
    let mut waiting = HashSet::new();
    if !requested.is_empty() {
        for row in &mut actions {
            if !row.selected && requested.contains(&row.id) {
                waiting.insert(row.id);
                row.selected = true;
            }
        }
    }
    let folded: Vec<_> = actions.iter().map(|row| fsutil::fold_rel(&row.source)).collect();
    let mut git_roots: Vec<_> = task_git_roots(db)?
        .into_iter()
        .map(|root| fsutil::fold_rel(&root))
        .collect();
    git_roots.sort_unstable();
    git_roots.dedup();
    let mut cancelled = 0;
    loop {
        let occupied: HashMap<_, _> = actions.iter().zip(&folded)
            .filter(|(row, _)| !row.selected)
            .map(|(row, source)| (source.as_str(), row.source.as_str()))
            .collect();
        let moved_git_roots: HashSet<_> = actions.iter().zip(&folded)
            .filter(|(row, _)| row.selected && row.kind == ActionKind::Move)
            .map(|(_, source)| source.as_str())
            .collect();
        let stay_git_roots: Vec<_> = git_roots.iter()
            .filter(|root| !moved_git_roots.contains(root.as_str()))
            .collect();
        let cancelled_moves: HashSet<_> = actions.iter().zip(&folded)
            .filter(|(row, _)| !row.selected && row.kind == ActionKind::Move)
            .map(|(_, source)| source.as_str())
            .collect();
        let reasons: Vec<_> = actions.iter().map(|row| {
            dependency_reason(row, &occupied, &stay_git_roots, &cancelled_moves)
        }).collect();
        let mut new = false;
        for (row, reason) in actions.iter_mut().zip(reasons) {
            let deselected = reason.is_some() && row.selected;
            let persisted_change = deselected && !waiting.contains(&row.id);
            if deselected {
                row.selected = false;
                new = true;
                requested.remove(&row.id);
                if persisted_change {
                    cancelled += 1;
                }
            }
            let existing = row.reason.split_once(DEPENDENCY_NOTE);
            if existing.map(|(_, detail)| detail) != reason.as_deref() || persisted_change {
                let original = existing.map_or(row.reason.as_str(), |(text, _)| text);
                let next = reason.map_or_else(
                    || original.to_owned(),
                    |reason| format!("{original}{DEPENDENCY_NOTE}{reason}"),
                );
                db.conn.execute(
                    "UPDATE actions SET selected=?1, body=json_set(body,'$.reason',?2) WHERE id=?3",
                    params![row.selected, next, row.id],
                )?;
                row.reason = next;
            }
        }
        if !new {
            for id in requested {
                db.clear_selection_request(id)?;
            }
            return Ok(cancelled);
        }
    }
}

fn dependency_reason(
    row: &Action,
    occupied: &HashMap<&str, &str>,
    stay_git_roots: &[&String],
    cancelled_moves: &HashSet<&str>,
) -> Option<String> {
    match row.kind {
        ActionKind::Move => {
            let target = row.target.as_deref()?;
            let folded = fsutil::fold_rel(target);
            if let Some(source) = occupied.get(folded.as_str()).filter(|&&source| source != row.source.as_str()) {
                return Some(format!("目标「{target}」被「{source}」占用；先重新勾选释放该位置的操作，再勾选本项，或重新分析"));
            }
            stay_git_roots.iter()
                .find(|root| path_is_at_or_below(&folded, root))
                .map(|root| format!("目标「{target}」进入仍在原位的 Git 项目「{root}」；请先重新勾选项目移动，或重新分析"))
        }
        ActionKind::Delete => {
            let (keeper, _) = row.keeper.as_ref()?;
            cancelled_moves.contains(fsutil::fold_rel(keeper).as_str()).then(|| {
                format!("保留者「{keeper}」的移动未勾选；请重新勾选该移动与本项，两项依赖均满足后才可执行")
            })
        }
        ActionKind::EmptyDirectory => None,
    }
}
