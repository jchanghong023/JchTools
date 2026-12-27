use super::dedup::action;
use super::resolve::{
    parent_of, path_is_at_or_below, resolve_all, same_folded, sorted_prefix_hit, source_levels,
    protect_derived_stem, Item, NameParts,
};
use super::task_git_roots;
use anyhow::Result;
use jchtools_file_core::{
    config::DeleteMode,
    control::{Control, TaskCancelled},
    db::{Database, FILE_COLUMNS},
    fsutil::{self, fold_rel as fold},
    model::{Action, ActionKind, FileRecord},
    rules,
    task::{is_fixed_container_name, Job, GIT_COLLECTION_DIR},
};
use rusqlite::params;
use std::{collections::HashMap, path::Path};

/// C-14：Git 项目整体移入所选根下的「Git项目集合」。
/// 返回已计划移动的项目根列表（供文件归类阶段忽略其内部占用）。
#[cfg_attr(
    feature = "perf-tracing",
    tracing::instrument(target = "perf", name = "plan_git_collection", skip_all)
)]
pub(super) fn git_collection(job: &mut Job) -> Result<Vec<String>> {
    let roots: Vec<String> = {
        let mut statement = job
            .db
            .conn
            .prepare("SELECT rel FROM git_roots ORDER BY rel")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut items: Vec<Item> = Vec::new();
    for rel in &roots {
        // 已位于本次所选根的「Git项目集合」下：不再移动（C-10 幂等 / C-14）。
        if same_folded(parent_of(rel), GIT_COLLECTION_DIR) {
            continue;
        }
        let Some(name) = Path::new(rel).file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        // S-01：根层固定容器被 Git 项目占用时同样不能挪走项目腾位。
        // 嵌套目录下的同名项目并非本次根的容器占用，仍按 C-14 整体归类。
        if parent_of(rel).is_empty() && is_fixed_container_name(name) {
            job.log(
                "Git归类",
                rel,
                "",
                "保留",
                "固定容器被 Git 项目占用：不挪走占用项目，相关归类保留源项（S-01）",
                0,
            )?;
            continue;
        }
        let parent = parent_of(rel).to_string();
        // 项目来源排除分类层级与直接集合容器（C-14）；项目无大类段可比对剔除。
        let sources = source_levels(&parent, true, false);
        items.push(Item::new(
            0,
            rel.clone(),
            NameParts {
                current_name: name.to_string(),
                stem: name.to_string(),
                extension: String::new(),
            },
            GIT_COLLECTION_DIR.to_string(),
            sources,
            false,
        ));
    }
    if items.is_empty() {
        // 没有待移入项目：不创建集合目录，全部项目保持 staying。
        return Ok(Vec::new());
    }
    resolve_all(&mut items, job, &[], None)?;
    let mut moved: Vec<String> = Vec::new();
    for item in &items {
        let target = format!("{GIT_COLLECTION_DIR}/{}", item.candidate);
        if let Some(reason) = &item.failed {
            record_blocked_move(job, "Git归类", &item.rel, &target, reason, None)?;
            continue;
        }
        if let Err(error) = fsutil::safe_relative(&target) {
            job.log(
                "Git归类",
                &item.rel,
                "",
                "失败",
                &format!("目标名不合法，原项目保留：{error}"),
                0,
            )?;
            job.summary.errors += 1;
            continue;
        }
        let planned = Action {
            id: 0,
            kind: ActionKind::Move,
            source: item.rel.clone(),
            target: Some(target.clone()),
            reason: "Git 项目整体移入「Git项目集合」（C-14：不进入项目内部）".into(),
            expected: None,
            keeper: None,
            hash: None,
            mode: DeleteMode::Keep,
            selected: true,
            state: "pending".into(),
        };
        job.db.add_action(&planned)?;
        job.summary.planned_move += 1;
        job.summary.planned_git += 1;
        moved.push(item.rel.clone());
    }
    if !moved.is_empty() {
        job.log(
            "Git归类",
            "",
            "",
            "提示",
            &format!(
                "识别到 {} 个 Git 项目，其中 {} 个将整体移入「{}」（其余项目保持原位）；项目内部不做任何处理",
                roots.len(),
                moved.len(),
                GIT_COLLECTION_DIR
            ),
            0,
        )?;
    }
    Ok(moved)
}

/// C-05 / C-16～C-21：存活文件的固定归类与命名（目标目录 = 大类，一级结构）。
#[cfg_attr(
    feature = "perf-tracing",
    tracing::instrument(target = "perf", name = "plan_classify", skip_all)
)]
pub(super) fn classify_files(job: &mut Job, moved_roots: &[String]) -> Result<()> {
    // 保留已有 plan_classify，恢复分类移动计划的稳定性能口径（只增不改名）。
    jchtools_foundation::perf::perf_span!("plan_moves");
    job.context
        .status("按「大类」确定存活文件的归类目标与最终名称");
    // C-05 一级结构：逐文件确定派生名、最终扩展名与大类（C-01 / C-08 / 附录 A），
    // 直接构建定位项，随后统一消解冲突（C-17～C-21）。
    let mut items: Vec<Item> = Vec::new();
    let mut cursor = 0;
    loop {
        let batch = job.db.files(
            &format!(
                "SELECT {FILE_COLUMNS} FROM files WHERE id>?1 AND active=1 ORDER BY id LIMIT 256"
            ),
            [cursor],
        )?;
        if batch.is_empty() {
            break;
        }
        for file in batch {
            job.context.control.checkpoint()?;
            cursor = file.id;
            let Some(current_name) = Path::new(&file.rel)
                .file_name()
                .and_then(|value| value.to_str())
            else {
                continue;
            };
            let (mut stem, mut extension) = rules::derive_stem_ext(current_name, &job.config);
            if job.config.fix_extension {
                if let Some(detected) = corrected_extension(job, &file, current_name, &extension)? {
                    extension = format!(".{detected}");
                }
            }
            // 仅真正改变的完整名授权合法化；单纯归类不剥除既有主体的合法尾点。
            if format!("{stem}{extension}") != current_name {
                stem = rules::stabilize_derived_stem(&stem, &job.config);
                protect_derived_stem(&mut stem, &extension, &job.config);
            }
            let derived_name = format!("{stem}{extension}");
            if let Err(error) = fsutil::validate_component(&derived_name) {
                job.log(
                    "归类",
                    &file.rel,
                    "",
                    "失败",
                    &format!("派生名称不合法，保留源项：{error}"),
                    0,
                )?;
                job.summary.errors += 1;
                continue;
            }
            let category = if job.config.large_files
                && file.snapshot.size >= job.config.large_threshold_bytes
            {
                "大文件"
            } else {
                rules::category_for(&derived_name.to_lowercase())
            };
            let parent = parent_of(&file.rel).to_string();
            let target_dir = category.to_string();
            let in_place = same_folded(&parent, &target_dir);
            let sources = source_levels(&parent, false, job.config.normalize_names);
            items.push(Item::new(
                file.id,
                file.rel.clone(),
                NameParts {
                    current_name: current_name.to_string(),
                    stem,
                    extension,
                },
                target_dir,
                sources,
                in_place,
            ));
        }
    }
    resolve_all(&mut items, job, moved_roots, Some(&job.config))?;
    for item in &items {
        let target = format!("{}/{}", item.target_dir, item.candidate);
        if let Some(reason) = &item.failed {
            let file = job.db.file(item.id)?;
            record_blocked_move(job, "归类", &item.rel, &target, reason, Some(&file))?;
            continue;
        }
        // 占用用折叠名，是否需要改名则按实际落盘拼写判断。
        if same_folded(&item.target_dir, item.source_parent())
            && item.candidate == item.current_name
        {
            continue;
        }
        if let Err(error) = fsutil::safe_relative(&target) {
            job.log(
                "归类",
                &item.rel,
                "",
                "失败",
                &format!("目标路径不合法，保留源项：{error}"),
                0,
            )?;
            job.summary.errors += 1;
            continue;
        }
        let file = job.db.file(item.id)?;
        let mut planned = action(
            &file,
            ActionKind::Move,
            "按「大类」归类（同名冲突已统一消解；目标不覆盖）",
            DeleteMode::Keep,
        );
        planned.target = Some(target.clone());
        job.db.add_action(&planned)?;
        job.summary.planned_move += 1;
    }
    Ok(())
}

fn record_blocked_move(
    job: &mut Job,
    phase: &str,
    source: &str,
    target: &str,
    reason: &str,
    file: Option<&FileRecord>,
) -> Result<()> {
    let reason = format!("{reason}；保留源项");
    let row = Action {
        kind: ActionKind::Move,
        source: source.into(),
        target: Some(target.into()),
        reason,
        expected: file.map(|file| file.snapshot.clone()),
        mode: DeleteMode::Keep,
        selected: false,
        ..Action::default()
    };
    let id = job.db.add_action(&row)?;
    job.db.mark_action(id, "failed")?;
    job.log(phase, source, target, "失败", &row.reason, 0)?;
    job.summary.errors += 1;
    Ok(())
}

fn corrected_extension(
    job: &Job,
    file: &FileRecord,
    name: &str,
    extension: &str,
) -> Result<Option<&'static str>> {
    let detected = fsutil::safe_join(&job.root, &file.rel)
        .and_then(|source| rules::detect_extension(&source, &job.context.control));
    match detected {
        Ok(Some(detected)) if rules::extension_needs_fix(name, detected) => {
            job.log(
                "类型检测", &file.rel, "", "发现",
                &format!("扩展名 {extension}，内容识别为 {detected}，将按识别结果修正"),
                file.snapshot.size,
            )?;
            Ok(Some(detected))
        }
        Ok(_) => Ok(None),
        Err(error) if error.is::<TaskCancelled>() => Err(error),
        Err(error) => {
            tracing::warn!(
                event = "organizer_signature_unavailable",
                source = %jchtools_foundation::logging::safe_error(&file.rel),
                error_code = error.chain().find_map(|cause| cause.downcast_ref::<std::io::Error>()).and_then(std::io::Error::raw_os_error),
                "读取内容签名失败，保留原扩展名"
            );
            job.log(
                "类型检测", &file.rel, "", "跳过",
                &format!("无法读取内容签名，保留原扩展名：{error:#}"),
                file.snapshot.size,
            )?;
            Ok(None)
        }
    }
}

#[cfg_attr(
    feature = "perf-tracing",
    tracing::instrument(target = "perf", name = "plan_empty_dirs", skip_all)
)]
pub(crate) fn empty_directories(db: &Database, control: &Control, recursive: bool) -> Result<(u64, usize)> {
    // C-07/H-05：空目录清理是强制步骤——没有开关，也不受文件删除方式（全局或按类别覆盖）
    // 影响；删除对象只可能是执行期复查后实际为空的目录，不涉及任何文件内容。
    // 递归关闭时子目录内容未知（扫描未下钻），不得据库内条目判定为空目录。
    if !recursive {
        return Ok((0, 0));
    }
    const EXPECTED_EMPTY: &str = "当前选择执行后预计为空；收尾只删除实际为空的目录";
    let empty_kind = serde_json::to_string(&ActionKind::EmptyDirectory)?;
    let mut previous: HashMap<String, (i64, bool)> = {
        let mut statement = db.conn.prepare(
            "SELECT source,id,selected FROM actions WHERE kind=?1",
        )?;
        let rows = statement.query_map([&empty_kind], |row| {
            Ok((row.get(0)?, (row.get(1)?, row.get(2)?)))
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    // 自底向上推算：只把“计划执行后仍会为空”的目录写进计划。
    // 目录为空 = 其下没有会留在原地的文件，且其子目录也都为空。
    // 「会留在原地」= 磁盘上仍会存在：没有选中的删除/移动。分卷源、失败包等 protected 文件
    // 虽 active=0，但仍占目录，不能被算成空目录。
    //
    // 性能：旧实现对每个目录跑三次 `rel LIKE '前缀%'` 全表扫描，目录多的树上会到
    // O(目录数×文件数)。这里预先把文件/目录按“父目录”物化成带索引的临时表，全部
    // 查询退化为等值查找；配合自底向上的处理顺序，深层留驻文件会通过“子目录不在
    // empty_will”逐层向上传播，结果与按全部后代判断完全一致。
    let mut cursor = 0i64;
    prepare_empty_tables(db)?;
    let move_targets = prefetch_move_targets(db)?;
    let staying_git_roots = prefetch_staying_git_roots(db)?;
    let mut count = 0;
    loop {
        let batch = {
            let mut statement = db.conn.prepare_cached(
                "SELECT seq,rel FROM empty_order WHERE seq>?1 ORDER BY seq LIMIT 256",
            )?;
            let rows = statement.query_map([cursor], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if batch.is_empty() {
            break;
        }
        for (seq, rel) in batch {
            cursor = seq;
            control.checkpoint()?;
            // H-06：本目录或其子树内仍有保持原位的 Git 项目时不按空目录处理。
            let rel_folded = fold(&rel);
            let holds_git = staying_git_roots
                .iter()
                .any(|root| path_is_at_or_below(root, &rel_folded) || path_is_at_or_below(&rel_folded, root));
            if holds_git {
                continue;
            }
            // 污点自底向上传播（empty_order 按 depth DESC，子目录必然先处理）：
            // 自身或任一子目录里存在「盘上可见但未入盘点」的内容（扫描期被过滤/读取
            // 失败，记录于 scan_taint）时，本目录不得按空目录处理，且继续向祖先传播。
            let tainted: bool = {
                let mut self_stmt = db.conn
                    .prepare_cached("SELECT EXISTS(SELECT 1 FROM scan_taint WHERE rel=?1)")?;
                let direct: bool = self_stmt.query_row([&rel], |r| r.get(0))?;
                let mut child_stmt = db.conn.prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM dir_children AS c JOIN tainted_will AS t ON t.rel=c.rel WHERE c.parent=?1)")?;
                let via_child: bool = child_stmt.query_row([&rel], |r| r.get(0))?;
                direct || via_child
            };
            if tainted {
                let mut insert = db.conn
                    .prepare_cached("INSERT OR IGNORE INTO tainted_will(rel) VALUES(?1)")?;
                insert.execute([&rel])?;
                continue;
            }
            // 执行后该目录（含子树）将接收被 Move 进来的内容时，不能按空目录处理。
            if sorted_prefix_hit(&move_targets, &format!("{rel_folded}/")) {
                continue;
            }
            // 执行后会留在该目录（含其子树）里的文件：深层留驻文件会让对应子目录进不了
            // empty_will，在这里只需检查直接子文件即可得到相同结论。
            let has_file: bool = {
                let mut statement = db.conn
                    .prepare_cached("SELECT EXISTS(SELECT 1 FROM stay_parents WHERE parent=?1)")?;
                statement.query_row([&rel], |r| r.get(0))?
            };
            if has_file {
                continue;
            }
            // 子目录是否都已判定会为空
            let child_total: i64 = db.conn.query_row(
                "SELECT COUNT(1) FROM dir_children WHERE parent=?1",
                [&rel],
                |r| r.get(0),
            )?;
            let child_empty: i64 = db.conn.query_row(
                "SELECT COUNT(1) FROM dir_children WHERE parent=?1 AND rel IN (SELECT rel FROM empty_will)",[&rel],|r|r.get(0))?;
            if child_total > child_empty {
                continue;
            }
            {
                let mut statement = db.conn
                    .prepare_cached("INSERT OR IGNORE INTO empty_will(rel) VALUES(?1)")?;
                statement.execute([&rel])?;
            }
            if let Some((id, selected)) = previous.remove(&rel) {
                if !selected {
                    db.conn.execute(
                        "UPDATE actions SET state='pending', selected=1, body=json_set(body,'$.reason',?1) WHERE id=?2",
                        params![EXPECTED_EMPTY, id],
                    )?;
                }
            } else {
                db.add_action(&Action {
                    kind: ActionKind::EmptyDirectory,
                    source: rel,
                    reason: EXPECTED_EMPTY.into(),
                    mode: DeleteMode::Permanent,
                    selected: true,
                    ..Action::default()
                })?;
            }
            count += 1;
        }
    }
    let mut withdrawn = 0;
    for (id, selected) in previous.into_values() {
        if selected {
            db.conn.execute(
                "UPDATE actions SET state='skipped', selected=0, body=json_set(body,'$.reason',?1) WHERE id=?2",
                params!["当前选择执行后预计不会为空；收尾只删除实际为空的目录", id],
            )?;
            withdrawn += 1;
        }
    }
    Ok((count, withdrawn))
}

/// 建立空目录判定的临时表（doomed_sources / stay_parents / dir_children /
/// empty_will / tainted_will / empty_order）。
fn prepare_empty_tables(db: &Database) -> Result<()> {
    // kind 在库里是 serde_json 序列化的枚举字符串，只可能是这两个值之一，直接内联安全。
    let move_kind = serde_json::to_string(&ActionKind::Move)?;
    let delete_kind = serde_json::to_string(&ActionKind::Delete)?;
    db.conn.execute_batch(&format!(
        "DROP TABLE IF EXISTS empty_order; DROP TABLE IF EXISTS empty_will;
         DROP TABLE IF EXISTS stay_parents; DROP TABLE IF EXISTS dir_children;
         DROP TABLE IF EXISTS doomed_sources; DROP TABLE IF EXISTS tainted_will;
         CREATE TEMP TABLE doomed_sources (rel TEXT PRIMARY KEY);
         INSERT OR IGNORE INTO doomed_sources SELECT source FROM actions
          WHERE kind IN ('{move_kind}','{delete_kind}') AND selected=1 AND state='pending';
         CREATE TEMP TABLE stay_parents (parent TEXT);
         INSERT INTO stay_parents SELECT rtrim(rtrim(rel,replace(rel,'/','')),'/') FROM files
          WHERE NOT EXISTS (SELECT 1 FROM doomed_sources WHERE doomed_sources.rel=files.rel);
         CREATE INDEX stay_parents_parent ON stay_parents(parent);
         CREATE TEMP TABLE dir_children (parent TEXT, rel TEXT PRIMARY KEY);
         INSERT INTO dir_children SELECT rtrim(rtrim(rel,replace(rel,'/','')),'/'),rel FROM directories;
         CREATE INDEX dir_children_parent ON dir_children(parent);
         CREATE TEMP TABLE empty_will (rel TEXT PRIMARY KEY);
         CREATE TEMP TABLE tainted_will (rel TEXT PRIMARY KEY);"))?;
    db.conn.execute_batch(
        // seq 是本表唯一的游标列，CREATE TABLE AS SELECT 不会继承任何约束或索引；
        // 缺索引时分页会退化成「每次重扫全表 + 临时 B 树排序」（实测 20 万目录 4.9s vs 0.07s）。
        "CREATE TEMP TABLE empty_order AS SELECT ROW_NUMBER() OVER(ORDER BY depth DESC,rel) seq,rel FROM directories;
         CREATE INDEX empty_order_seq ON empty_order(seq);")?;
    Ok(())
}

/// 预取全部待执行 Move 的目标并折叠排序去重：stay_parents 只覆盖「无 Delete/Move、
/// 执行后仍在原地」的文件。同目录改名（A/x → A/y）与迁入新建子目录
///（A/x → A/分类/x，分类在规划时可能尚未入库、不在 directories 表里）会让 source
/// 带 Move 而离开 stay_parents，若只看 stay_parents 会把仍被占用的源目录误标进
/// empty_will。凡落点在该目录（或其子树）下的，执行后该目录仍非空。
/// Windows 前缀比较按 Unicode 折叠（与 under_path 口径一致）。目标清单固定，
/// 在此预折叠一次；折叠必须在排序之前——排序结果要用于二分定位前缀区间
///（sorted_prefix_hit），折叠会改变字符的字典序。折叠后相同的目标去重，
/// 每个前缀只需检查一次。
fn prefetch_move_targets(db: &Database) -> Result<Vec<String>> {
    let move_kind = serde_json::to_string(&ActionKind::Move)?;
    let mut stmt = db.conn.prepare(
        "SELECT target FROM actions WHERE kind=?1 AND selected=1 AND state='pending' AND target IS NOT NULL")?;
    let rows = stmt.query_map([&move_kind], |r| Ok(fold(&r.get::<_, String>(0)?)))?;
    let mut move_targets = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    move_targets.sort_unstable();
    move_targets.dedup();
    Ok(move_targets)
}

/// 预取保持原位的 Git 项目根，按原路径排除已移动项后再折叠。
/// C-14：保持原位的 Git 项目整树仍受 H-06 保护——其祖先目录不得被当成空目录
///（顺着删祖先等于间接改动该树）；已计划移入集合的项目不再保护，移走后变空的
/// 祖先按 C-07 消失。分析与重算均以当前有效的移动为准。
/// 前缀比较按 Unicode 折叠（与 fold 同口径）。
fn prefetch_staying_git_roots(db: &Database) -> Result<Vec<String>> {
    let roots = task_git_roots(db)?;
    if roots.is_empty() {
        return Ok(roots);
    }
    let move_kind = serde_json::to_string(&ActionKind::Move)?;
    let mut stmt = db.conn.prepare(
        "SELECT EXISTS(SELECT 1 FROM actions
         WHERE kind=?1 AND source=?2 AND selected=1 AND state='pending')",
    )?;
    let mut staying = Vec::new();
    for root in roots {
        let moving: bool = stmt.query_row(params![move_kind, root], |row| row.get(0))?;
        if !moving {
            staying.push(fold(&root));
        }
    }
    Ok(staying)
}
