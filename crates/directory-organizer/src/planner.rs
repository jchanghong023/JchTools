mod classify;
mod dedup;
mod resolve;

pub(crate) use dedup::{cleanup_candidates, count_logical_bytes};
pub(crate) use resolve::path_is_at_or_below;

use anyhow::Result;
use classify::{classify_files, git_collection};
pub(crate) use classify::empty_directories;
use dedup::deduplicate;
use jchtools_file_core::{
    db::Database,
    model::ActionKind,
    task::{Job, GIT_COLLECTION_DIR},
};
use rusqlite::{params, OptionalExtension};
use std::collections::HashSet;

/// Git 边界随分析结果持久化；旧任务仅能从 Git 归类动作恢复边界。
pub(crate) fn task_git_roots(db: &Database) -> Result<Vec<String>> {
    if let Some(value) = db
        .conn
        .query_row(
            "SELECT value FROM metadata WHERE key=?1",
            ["git_roots"],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    {
        return Ok(serde_json::from_str(&value)?);
    }
    let move_kind = serde_json::to_string(&ActionKind::Move)?;
    let collection_target = format!("{GIT_COLLECTION_DIR}/%");
    let mut statement = db
        .conn
        .prepare("SELECT source FROM actions WHERE kind=?1 AND target LIKE ?2")?;
    let rows = statement.query_map(params![move_kind, collection_target], |row| row.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[cfg_attr(
    feature = "perf-tracing",
    tracing::instrument(target = "perf", name = "plan", skip_all)
)]
pub fn build(job: &mut Job) -> Result<()> {
    job.db.conn.execute_batch("DELETE FROM actions;")?;
    let mut identities = HashSet::new();
    job.summary.candidate_bytes = 0;
    cleanup_candidates(job, &mut identities)?; // 永久清理项不能成为唯一去重保留者。
    build_after_cleanup(job, &mut identities)
}

/// C-01：分析入口已在哈希前确定清理项；这里只规划存活文件，不重置或重复清理。
#[cfg_attr(
    feature = "perf-tracing",
    tracing::instrument(target = "perf", name = "plan", skip_all)
)]
pub(crate) fn build_after_cleanup(job: &mut Job, identities: &mut HashSet<String>) -> Result<()> {
    deduplicate(job, identities)?;
    // C-14 先于文件归类：项目移动先行执行，腾出的目录名可被分类层级复用；
    // 空目录规划依赖当前选中的 Git 移动，也必须在集合规划之后。
    let moved_roots = git_collection(job)?;
    classify_files(job, &moved_roots)?;
    job.summary.planned_empty = empty_directories(&job.db, &job.context.control, job.config.recursive)?.0;
    Ok(())
}

#[cfg(test)]
mod signature_control_tests;
#[cfg(test)]
mod resolve_tests;
#[cfg(test)]
mod resolve_more_tests;
