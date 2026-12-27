use super::super::super::{ActionKind, PlanSnapshot, Summary};
use super::*;
use jchtools_file_core::model::{Action, Snapshot};
use slint::Model;
use std::{path::PathBuf, sync::atomic::Ordering::Relaxed};

#[test]
fn choice_recompute_waits_for_current_batch_and_failure_blocks_old_plan() {
    let (pump, ui) = fixture();
    let task = PathBuf::from("当前任务");
    {
        let mut state = pump.state.borrow_mut();
        state.task = Some(task.clone());
        state.pending_selection = 2;
        state.page = 1;
        state.page_starts = vec![0, 100];
        state.plan_filter = Some("move".into());
    }
    ui.set_ready(true);
    dispatch(
        &pump,
        &ui,
        Event::SelectionSaved("旧任务".into(), None, Some("旧错误".into())),
    );
    dispatch(
        &pump,
        &ui,
        Event::SelectionSaved(task.clone(), Some((101, false)), None),
    );
    assert!(*ui.ready.borrow());
    assert!(ui.error_text.borrow().is_empty());
    assert!(effects(&ui).is_empty());
    dispatch(
        &pump,
        &ui,
        Event::SelectionSaved(task.clone(), None, Some("保存失败".into())),
    );
    assert_eq!(ui.error_text.borrow().as_str(), "保存失败");
    assert!(!*ui.ready.borrow());
    assert_eq!(effects(&ui), [Effect::Recompute(task.clone())]);
    dispatch(&pump, &ui, Event::PlanRecomputed("旧任务".into(), Ok(5)));
    assert_eq!(pump.state.borrow().plan_recompute_inflight, 1);
    dispatch(&pump, &ui, Event::PlanRecomputed(task.clone(), Ok(3)));
    assert!(ui.get_status().contains("已更新受选择影响的 3 项"));
    assert_eq!(
        effects(&ui),
        [Effect::LoadPlan {
            path: task.clone(),
            directory: String::new(),
            page: Some((100, 1, Some("move".into()))),
            summary: true
        }]
    );

    pump.state.borrow_mut().pending_selection = 1;
    dispatch(&pump, &ui, Event::PlanRecomputed(task.clone(), Ok(2)));
    assert!(effects(&ui).is_empty());
    dispatch(
        &pump,
        &ui,
        Event::PlanRecomputed(task.clone(), Err("计划重算失败".into())),
    );
    assert!(pump.state.borrow().plan_recompute_failed);
    assert!(!*ui.ready.borrow());
    assert_eq!(ui.error_text.borrow().as_str(), "计划重算失败");
    assert!(effects(&ui).is_empty());
}

#[test]
fn page_uses_requested_filter_cursor_and_honest_action_labels() {
    let (pump, ui) = fixture();
    let task = PathBuf::from("当前任务");
    {
        let mut state = pump.state.borrow_mut();
        state.task = Some(task.clone());
        state.plan_load.page.store(8, Relaxed);
        state.plan_load.state.store(10, Relaxed);
        state.plan_filter = Some("all".into());
    }
    let mut rows: Vec<_> = (1..=101)
        .map(|id| Action {
            id,
            source: format!("文件{id}"),
            ..Action::default()
        })
        .collect();
    rows[0].kind = ActionKind::EmptyDirectory;
    rows[0].reason = "复查".into();
    rows[1].kind = ActionKind::Move;
    rows[1].target = Some("分类/文件2".into());
    rows[1].state = "done".into();
    rows[2].selected = false;
    rows[2].keeper = Some((
        "完整原档".into(),
        Snapshot {
            size: 1,
            modified_ns: Some(1),
            created_ns: None,
            identity: "保留文件".into(),
            links: 1,
        },
    ));
    let snapshot = PlanSnapshot {
        status: Some("ready".into()),
        config_json: None,
        root_matches: true,
        requested_directory: String::new(),
        summary: Some(Summary {
            scanned: 99,
            ..Summary::default()
        }),
    };
    dispatch(
        &pump,
        &ui,
        Event::PlanPage(
            "旧任务".into(),
            rows.clone(),
            0,
            8,
            Some("all".into()),
            9,
            Some(snapshot.clone()),
        ),
    );
    dispatch(
        &pump,
        &ui,
        Event::PlanPage(
            task.clone(),
            rows.clone(),
            0,
            7,
            Some("all".into()),
            9,
            Some(snapshot.clone()),
        ),
    );
    dispatch(
        &pump,
        &ui,
        Event::PlanPage(
            task.clone(),
            rows.clone(),
            0,
            8,
            Some("move".into()),
            9,
            Some(snapshot.clone()),
        ),
    );
    pump.state.borrow_mut().pending_selection = 1;
    dispatch(
        &pump,
        &ui,
        Event::PlanPage(
            task.clone(),
            rows.clone(),
            0,
            8,
            Some("all".into()),
            9,
            Some(snapshot.clone()),
        ),
    );
    assert!(ui.plan_page_label.borrow().is_empty());
    assert!(effects(&ui).is_empty());

    pump.state.borrow_mut().pending_selection = 0;
    dispatch(
        &pump,
        &ui,
        Event::PlanPage(
            task.clone(),
            rows,
            0,
            8,
            Some("all".into()),
            9,
            Some(snapshot),
        ),
    );
    let model = ui.plans.borrow();
    assert_eq!(model.row_count(), 100);
    assert!(model.row_data(0).unwrap().reason.contains("不可取消"));
    let moved = model.row_data(1).unwrap();
    assert_eq!(moved.kind, "移动/重命名");
    assert_eq!(moved.target, "分类/文件2");
    assert_eq!(moved.state, "已执行");
    let unselected = model.row_data(2).unwrap();
    assert_eq!(unselected.state, "已取消勾选");
    assert_eq!(unselected.target, "保留 完整原档");
    assert_eq!(model.row_data(99).unwrap().id, "100");
    drop(model);
    assert!(!*ui.plan_prev_enabled.borrow() && *ui.plan_next_enabled.borrow());
    assert!(ui.summary.borrow().contains("扫描 99 个文件"));
    assert_eq!(pump.state.borrow().page_starts, [0, 100]);
    assert_eq!(
        effects(&ui),
        [
            Effect::ApplyReadiness,
            Effect::LoadPlan {
                path: task.clone(),
                directory: String::new(),
                page: None,
                summary: false
            }
        ]
    );

    ui.set_busy(true);
    dispatch(
        &pump,
        &ui,
        Event::PlanPage(task, Vec::new(), 1, 8, Some("all".into()), 10, None),
    );
    assert!(*ui.plan_prev_enabled.borrow() && !*ui.plan_next_enabled.borrow());
    assert_eq!(
        ui.plan_page_label.borrow().as_str(),
        "第 2 页 · 每页最多 100 条"
    );
    assert!(effects(&ui).is_empty());
}

#[test]
fn only_latest_plan_state_can_reopen_controls_and_stale_failures_stay_hidden() {
    let (pump, ui) = fixture();
    let task = PathBuf::from("当前任务");
    {
        let mut state = pump.state.borrow_mut();
        state.task = Some(task.clone());
        state.plan_load.state.store(8, Relaxed);
        state.plan_load.page.store(5, Relaxed);
        state.plan_filter = Some("delete".into());
        state.page = 1;
        state.page_starts = vec![0, 100, 200];
    }
    dispatch(&pump, &ui, Event::PlanState("旧任务".into(), 8, None));
    dispatch(&pump, &ui, Event::PlanState(task.clone(), 7, None));
    pump.state.borrow_mut().plan_page_pending = true;
    dispatch(&pump, &ui, Event::PlanState(task.clone(), 8, None));
    assert!(effects(&ui).is_empty());
    pump.state.borrow_mut().plan_page_pending = false;
    dispatch(&pump, &ui, Event::PlanState(task, 8, None));
    assert_eq!(effects(&ui), [Effect::ApplyReadiness]);

    ui.set_has_task(true);
    ui.set_ready(true);
    ui.set_plan_editable(true);
    dispatch(
        &pump,
        &ui,
        Event::PlanLoadFailed("旧的错误".into(), 5, Some("move".into())),
    );
    assert!(ui.error_text.borrow().is_empty());
    assert!(*ui.ready.borrow());
    dispatch(
        &pump,
        &ui,
        Event::PlanLoadFailed("计划库暂不可读".into(), 5, Some("delete".into())),
    );
    assert!(!*ui.ready.borrow() && !*ui.plan_editable.borrow());
    assert_eq!(ui.error_text.borrow().as_str(), "计划库暂不可读");
    dispatch(&pump, &ui, Event::Error("筛选失败".into()));
    assert!(*ui.plan_prev_enabled.borrow() && *ui.plan_next_enabled.borrow());
    assert_eq!(
        ui.plan_page_label.borrow().as_str(),
        "第 2 页 · 每页最多 100 条"
    );
}
