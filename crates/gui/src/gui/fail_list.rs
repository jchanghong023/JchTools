//! U-10 解压失败列表：分页取数 worker、任务库就绪通知与列表重置（自 gui.rs 拆分）。
use super::ui_pump::PumpView;
use super::{
    mpsc, wake_event_loop, Database, Duration, FailRow, Path, PathBuf, Rc, RefCell, Result, State,
    VecModel,
};

/// U-10 失败列表的一行数据（worker 取数结果）：一个失败包或 X-10 卷集对应一项。
#[derive(Debug)]
pub(super) struct FailItem {
    /// 阶段标识：解压失败 / 未完全解开 / 源包清理失败（X-05 单独标明，不冒充坏包）。
    pub(super) stage: &'static str,
    /// 本次任务的原路径，与随后选中的目录无关。
    pub(super) source: String,
    /// 失败原因（任务库事件 reason 字段）。
    pub(super) reason: String,
    /// 隔离后位置；无隔离记录时为空（界面如实显示「未记录隔离位置」，不编造「已隔离」）。
    pub(super) target: String,
}

/// 失败列表分页 worker 的取数结果。
#[derive(Debug)]
pub(super) struct FailPage {
    pub(super) task: PathBuf,
    pub(super) generation: u64,
    pub(super) page: usize,
    pub(super) items: Vec<FailItem>,
    pub(super) total: u64,
    pub(super) has_more: bool,
    /// 本页最后一项的任务库事件 id：下一页的取数游标。
    pub(super) last_id: i64,
    pub(super) error: Option<String>,
}

/// 失败列表专用通道的消息。`Event` 枚举属于引擎事件协议（control.rs），这里不扩展它：
/// 解压失败列表的分页结果与任务目录发现走独立通道，并唤醒事件泵，
/// 与计划页 worker 同一「界面线程不开库、后台分页取数」架构（H-02）。
#[derive(Debug)]
pub(super) enum FailChannelMsg {
    /// 当前解压任务的任务库已就绪；迟到的通知按发起解压时的请求代际丢弃。
    TaskFound(PathBuf, u64),
    /// 分页取数结果。
    Page(FailPage),
}

/// 解压失败列表的取数条件（U-10/X-06/S-07）：
/// - `解压` 阶段的 `失败`（引擎报错）与 `未完全解开`（成员被跳过/排除等）记录：一个
///   失败包或卷集对应一项；
/// - `删除` 阶段的 `失败` 记录：源包清理失败按 X-05 单独标明阶段，不冒充坏包；
/// - `移入解压失败` 记录不单独成项，只作为其后最近一个失败项的隔离后位置归属。
const FAIL_ITEM_PREDICATE: &str =
    "(phase='解压' AND result IN ('失败','未完全解开','中止','范围跳过')) OR (phase='删除' AND result IN ('失败','清理已取消'))";

/// 运行中失败列表的自动刷新间隔（U-10「运行中可查看已经发生的失败」）。
pub(super) const FAIL_REFRESH_MIN: Duration = Duration::from_secs(2);

/// 引擎初始化本次任务库后立即通知界面，不等待解压结束，也不猜测目录归属。
pub(super) fn notify_extract_task(
    path: &Path,
    generation: u64,
    sender: &mpsc::Sender<FailChannelMsg>,
) {
    if sender
        .send(FailChannelMsg::TaskFound(path.to_path_buf(), generation))
        .is_ok()
    {
        wake_event_loop();
    }
}

/// 发起失败列表分页取数：worker 线程开任务库查询（界面线程不开库，H-02），
/// 结果经专用通道由事件泵应用；请求代际递增，迟到的旧结果整体丢弃。
pub(super) fn request_fail_page(state: &Rc<RefCell<State>>, page: usize) {
    request_page(state, page, wake_event_loop);
}

fn request_page(state: &RefCell<State>, page: usize, wake: impl FnOnce() + Send + 'static) {
    let (task, generation, start, sender) = {
        let mut s = state.borrow_mut();
        let Some(task) = s.extract_task.clone() else {
            return;
        };
        s.fail_gen += 1;
        s.fail_requested_page = page;
        (
            task,
            s.fail_gen,
            s.fail_page_starts.get(page).copied().unwrap_or(0),
            s.fail_sender.clone(),
        )
    };
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            query_fail_page(&task, start, page, generation)
        }));
        let fail = result
            .unwrap_or_else(|_| Err(anyhow::anyhow!("失败列表加载时后台操作意外退出")))
            .unwrap_or_else(|error| FailPage {
                task: task.clone(),
                generation,
                page,
                items: Vec::new(),
                total: 0,
                has_more: false,
                last_id: 0,
                error: Some(format!("{error:#}")),
            });
        if sender.send(FailChannelMsg::Page(fail)).is_ok() {
            wake();
        }
    });
}

#[cfg(test)]
#[test]
fn page_worker_preserves_cursor_and_distinguishes_lost_database_from_empty_page() {
    let root = tempfile::tempdir().unwrap();
    let state = RefCell::new(super::run::initial_state());
    request_page(&state, 0, || panic!("无任务时不应发起分页"));
    assert_eq!(state.borrow().fail_gen, 0);
    let task = root.path().to_path_buf();
    let db = Database::create(&task).unwrap();
    db.log("解压", "first.zip", "", "失败", "损坏", 0).unwrap();
    let first_id = db.conn.last_insert_rowid();
    db.log("解压", "second.zip", "", "失败", "损坏", 0).unwrap();
    drop(db);
    {
        let mut s = state.borrow_mut();
        s.extract_task = Some(task);
        s.fail_page_starts = vec![0, first_id];
    }
    let fetch = |page| {
        let (tx, rx) = mpsc::channel();
        request_page(&state, page, move || tx.send(()).unwrap());
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let s = state.borrow();
        let msg = s.fail_receiver.borrow().try_recv().unwrap();
        let FailChannelMsg::Page(result) = msg else {
            panic!("应返回分页结果")
        };
        assert_eq!(result.page, page);
        assert_eq!(Some(&result.task), s.extract_task.as_ref());
        result
    };
    let second = fetch(1);
    assert_eq!(second.items.len(), 1);
    assert_eq!(second.items[0].source, "second.zip");
    assert_eq!(second.total, 2);
    state.borrow_mut().extract_task = Some(root.path().join("missing"));
    let failed = fetch(0);
    assert!(failed.generation > second.generation);
    assert!(failed.error.is_some() && failed.items.is_empty() && !failed.has_more);
}

#[cfg(test)]
#[test]
fn failure_list_shows_actual_root_and_full_saved_reason() {
    let root = tempfile::tempdir().unwrap();
    let task = root.path().join("task");
    let db = Database::create(&task).unwrap();
    db.set("root", &root.path().display().to_string()).unwrap();
    let raw =
        "解压失败（可能已损坏、加密或格式不受支持）: 7-Zip 退出码 2（警告也不视为完整成功）：\
        ERROR: C:\\Users\\demo\\many\\fail_001_corrupt_archive.zip : \
        C:\\Users\\demo\\many\\fail_001_corrupt_archive.zip | \
        Open ERROR: Cannot open the file as [zip] archive | ERRORS: Is not archive";
    db.log(
        "解压",
        "many/fail_001_corrupt_archive.zip",
        "",
        "失败",
        raw,
        0,
    )
    .unwrap();
    db.log("解压", "other.zip", "", "失败", "自定义阶段错误", 0)
        .unwrap();
    drop(db);

    let page = query_fail_page(&task, 0, 0, 9).unwrap();
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[0].reason, raw);
    assert_eq!(page.items[0].source, root.path().join("many/fail_001_corrupt_archive.zip").display().to_string());
    assert_eq!(page.items[1].reason, "自定义阶段错误");

    // 完整原文保留在任务库，不依赖运行日志的最近 300 条。
    let db = Database::open_existing(&task).unwrap();
    let stored: String = db
        .conn
        .query_row(
            "SELECT reason FROM events WHERE source='many/fail_001_corrupt_archive.zip'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, raw);
}

/// 查询一页失败项（U-10）：只在 worker 线程调用。隔离后位置按事件顺序归组——
/// 一个失败包的「移入解压失败」记录紧跟该包的失败记录、且先于下一个失败记录
/// （解压按包串行处理），据此把整组卷的隔离位置合并进同一项。
pub(super) fn query_fail_page(
    task: &Path,
    start: i64,
    page: usize,
    generation: u64,
) -> Result<FailPage> {
    let db = Database::open_existing(task)?;
    let root = db.get::<String>("root").ok().map(PathBuf::from);
    let display_path = |relative: &str| {
        root.as_ref().map_or_else(
            || relative.to_owned(),
            |root| jchtools_file_core::platform::display_path_text(&root.join(relative).to_string_lossy()),
        )
    };
    let txn = db.conn.unchecked_transaction()?;
    let total: i64 = txn.query_row(
        &format!("SELECT COUNT(*) FROM events WHERE ({FAIL_ITEM_PREDICATE})"),
        [],
        |row| row.get(0),
    )?;
    // 多取一条探测「还有下一页」，随后截断到 100 行（与计划页每页 100 条同口径）。
    // 注意谓词含 OR，必须整体加括号再与 `id > ?1` 组合，否则 AND 优先级会把游标
    // 条件吞进第二个分支（回归：失败列表翻页失效、隔离位置归组为空）。
    let mut stmt = txn.prepare(&format!(
        "SELECT id, phase, result, source, reason FROM events WHERE ({FAIL_ITEM_PREDICATE}) AND id > ?1 ORDER BY id LIMIT 101"
    ))?;
    let query = stmt.query_map(rusqlite::params![start], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;
    let mut rows = query.collect::<rusqlite::Result<Vec<_>>>()?;
    let has_more = rows.len() > 100;
    rows.truncate(100);
    // 本页末项的隔离记录上界：下一个失败项的事件 id（没有则直到库尾）。
    let upper_bound: i64 = match rows.last() {
        None => 0,
        Some((last_id, ..)) => txn.query_row(
                &format!("SELECT MIN(id) FROM events WHERE ({FAIL_ITEM_PREDICATE}) AND id > ?1"),
                rusqlite::params![last_id],
                |row| row.get::<_, Option<i64>>(0),
            )?
            .unwrap_or(i64::MAX),
    };
    let mut items = Vec::new();
    if !rows.is_empty() {
        let first_id = rows[0].0;
        let mut qstmt = txn.prepare(
            "SELECT id, target, result, reason FROM events WHERE result IN ('移入解压失败','隔离失败') AND id > ?1 AND id < ?2 ORDER BY id",
        )?;
        let quarantine_query =
            qstmt.query_map(rusqlite::params![first_id, upper_bound], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?;
        let quarantines = quarantine_query.collect::<rusqlite::Result<Vec<_>>>()?;
        let mut quarantines = quarantines.iter().peekable();
        for (index, (_, phase, result, source, reason)) in rows.iter().enumerate() {
            // 归组区间 (本项 id, 下一失败项 id)：页内以下一项为界，页末项用 upper_bound。
            let bound = rows
                .get(index + 1)
                .map_or(upper_bound, |(next_id, ..)| *next_id);
            let mut moved = Vec::new();
            let mut reason = reason.clone();
            while quarantines.peek().is_some_and(|(qid, ..)| *qid < bound) {
                let Some((_, target, result, detail)) = quarantines.next() else {
                    break;
                };
                if result == "移入解压失败" {
                    moved.push(display_path(target));
                } else {
                    reason.push_str("\n隔离失败：");
                    reason.push_str(detail);
                }
            }
            let mut target = moved.join("；");
            if moved.len() > 1 {
                use std::fmt::Write as _;
                write!(target, "（已隔离 {} 个卷）", moved.len())?;
            }
            let stage = match (phase.as_str(), result.as_str()) {
                ("删除", "清理已取消") => "已取消源包清理",
                ("删除", _) => "源包清理失败（X-05）",
                (_, "中止") => "解压中止",
                (_, "范围跳过") => "保留未处理",
                (_, "未完全解开") => "未完全解开",
                _ => "解压失败",
            };
            items.push(FailItem {
                stage,
                source: display_path(source),
                reason,
                target,
            });
        }
    }
    Ok(FailPage {
        task: task.to_path_buf(),
        generation,
        page,
        total: u64::try_from(total.max(0)).unwrap_or(0),
        has_more,
        last_id: rows.last().map_or(0, |(id, ..)| *id),
        items,
        error: None,
    })
}

/// U-10：失败列表只保留「本次」解压任务的数据——启动下一次解压任务时清空上一任务的
/// 列表与分页游标并使其在途结果过期（任务结束/取消后、切换工具时不清空）。
pub(super) fn reset_fail_list(ui: &impl PumpView, state: &mut State) {
    state.extract_task = None;
    state.fail_page = 0;
    state.fail_requested_page = 0;
    state.fail_page_starts = vec![0];
    state.fail_gen += 1;
    ui.set_fail_ready(false);
    ui.set_fail_rows(Rc::new(VecModel::from(Vec::<FailRow>::new())).into());
    ui.set_fail_total(0);
    ui.set_fail_prev_enabled(false);
    ui.set_fail_next_enabled(false);
    ui.set_fail_page_label("第 1 页".into());
}
