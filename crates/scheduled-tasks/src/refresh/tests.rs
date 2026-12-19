#![allow(clippy::unwrap_used)]
use super::*;
use crate::{
    refresh_pipe::tests::{client, MemPipe, USER},
    runner::tests::simulated::{spawn_next, ChildState, FakeChild},
    storage::TestStateRoot,
};

fn claim_preset(refresh: &mut Refresh<FakeChild, MemPipe>) -> Start {
    let mut starts = storage::poll(|| refresh.adopt_started_at()).unwrap();
    assert_eq!(starts.len(), 1);
    starts.pop().unwrap()
}

#[test]
fn scheduled_refresh_adopts_active_demand_and_replies_to_all_waiters() {
    let root = TestStateRoot::new();
    storage::recover().unwrap();
    let first = client();
    let mut refresh =
        Refresh::<FakeChild, MemPipe>::with_server(Server::new_with(root.path(), Ok(USER)));
    let child = spawn_next(ChildState::default());
    let mut workers = Vec::new();
    refresh.poll(&mut workers, true);
    assert!(refresh.busy());
    refresh.attach_waiters();
    let born = refresh.adopt_started_at().unwrap();
    let labels = &mut Vec::new();
    refresh.append_active_labels(labels);
    assert_eq!(labels, &["CodeAgent 刷新"]);

    let start = claim_preset(&mut refresh);
    let (id, run_id) = (start.task.id, start.run_id);
    assert!(start.adopted);
    assert_eq!(start.started, born);
    refresh.start_scheduled(start, &mut workers);
    assert_eq!(refresh.adopt_started_at(), None);
    labels.clear();
    refresh.append_active_labels(labels);
    assert_eq!(labels, &["定时任务：codeagent"]);

    let second = client();
    refresh.poll(&mut workers, true);
    refresh.attach_waiters();
    child.exit.set(Some(0));
    refresh.poll(&mut workers, true);
    refresh.poll(&mut workers, true);
    assert_eq!(first.borrow().outgoing, b"1");
    assert_eq!(second.borrow().outgoing, b"1");
    assert!(!refresh.busy());
    for worker in workers {
        worker.join();
    }
    assert_eq!(crate::history(id).unwrap()[0].status, "成功");
    assert_eq!(crate::read_log(run_id).unwrap().stdout, "stdout\n");
}

#[test]
fn refresh_rejects_paused_requests_and_delivers_spawn_failure_without_leaking_work() {
    let root = TestStateRoot::new();
    let paused = client();
    let mut refresh =
        Refresh::<FakeChild, MemPipe>::with_server(Server::new_with(root.path(), Ok(USER)));
    let mut workers = Vec::new();
    refresh.poll(&mut workers, false);
    refresh.poll(&mut workers, false);
    assert_eq!(paused.borrow().outgoing, b"0");
    assert!(!refresh.busy());

    let failed = client();
    refresh.poll(&mut workers, true);
    refresh.attach_waiters();
    refresh.poll(&mut workers, true);
    assert_eq!(failed.borrow().outgoing, b"0");
    assert!(!refresh.busy());

    storage::recover().unwrap();
    let start = claim_preset(&mut refresh);
    let id = start.task.id;
    refresh.start_scheduled(start, &mut workers);
    for worker in workers {
        worker.join();
    }
    assert_eq!(crate::history(id).unwrap()[0].status, "失败");
}

#[test]
fn standalone_cancellation_on_last_disconnect_and_shutdown_stop_scheduled_run() {
    let root = TestStateRoot::new();
    let only = client();
    let mut refresh =
        Refresh::<FakeChild, MemPipe>::with_server(Server::new_with(root.path(), Ok(USER)));
    let standalone = spawn_next(ChildState::default());
    let mut workers = Vec::new();
    refresh.poll(&mut workers, true);
    refresh.attach_waiters();
    only.borrow_mut().disconnected = true;
    refresh.poll(&mut workers, true);
    assert!(standalone.killed.get());
    assert!(!refresh.busy());

    storage::recover().unwrap();
    let start = claim_preset(&mut refresh);
    let id = start.task.id;
    let scheduled = spawn_next(ChildState::default());
    refresh.start_scheduled(start, &mut workers);
    let waiter = client();
    refresh.poll(&mut workers, true);
    assert!(waiter.borrow().outgoing.is_empty());
    assert!(!scheduled.killed.get());
    refresh.shutdown(&mut workers);
    assert!(scheduled.killed.get());
    assert!(waiter.borrow().server_closed);
    for worker in workers {
        worker.join();
    }
    assert_eq!(crate::history(id).unwrap()[0].status, "已停止");
}

#[test]
fn edited_preset_cannot_absorb_fixed_refresh_waiter() {
    let root = TestStateRoot::new();
    storage::recover().unwrap();
    let initial_client = client();
    initial_client.borrow_mut().incoming.clear();
    let mut refresh =
        Refresh::<FakeChild, MemPipe>::with_server(Server::new_with(root.path(), Ok(USER)));
    let mut workers = Vec::new();
    let start = claim_preset(&mut refresh);
    let id = start.task.id;
    let mut edited = start.task.clone();
    let scheduled = spawn_next(ChildState::default());
    refresh.start_scheduled(start, &mut workers);
    edited.command = "echo different work".into();
    crate::save(&edited).unwrap();

    let waiter = client();
    let standalone = spawn_next(ChildState::default());
    refresh.poll(&mut workers, true);
    refresh.attach_waiters();
    let mut labels = Vec::new();
    refresh.append_active_labels(&mut labels);
    assert_eq!(labels, ["定时任务：codeagent", "CodeAgent 刷新"]);
    scheduled.exit.set(Some(0));
    refresh.poll(&mut workers, true);
    refresh.poll(&mut workers, true);
    assert!(
        waiter.borrow().outgoing.is_empty(),
        "已编辑的定时任务结束不能替代固定刷新"
    );
    standalone.exit.set(Some(0));
    refresh.poll(&mut workers, true);
    refresh.poll(&mut workers, true);
    assert_eq!(waiter.borrow().outgoing, b"1");
    for worker in workers {
        worker.join();
    }
    assert_eq!(
        crate::history(id).unwrap()[0].command,
        "codeagent -p hello",
        "执行历史保存认领前的配置"
    );
}

#[test]
fn failed_process_query_reports_uncertainty_and_finishes_the_refresh_waiter() {
    let root = TestStateRoot::new();
    let waiter = client();
    let mut refresh =
        Refresh::<FakeChild, MemPipe>::with_server(Server::new_with(root.path(), Ok(USER)));
    let child = spawn_next(ChildState::default());
    let mut workers = Vec::new();
    refresh.poll(&mut workers, true);
    refresh.attach_waiters();
    assert!(refresh.adopt_started_at().is_some());
    child.fail_wait();

    let diagnostics = crate::trace_fixture::events(|| {
        refresh.poll(&mut workers, true);
        refresh.poll(&mut workers, true);
    });
    assert_eq!(
        waiter.borrow().outgoing,
        b"0",
        "进程状态无法确定时不得回复成功"
    );
    assert!(!refresh.busy());
    assert!(child.killed.get());
    let failure = diagnostics
        .iter()
        .find(|event| event.get("event") == Some("scheduled_run_wait_failed"))
        .unwrap();
    assert_eq!(failure.get("category"), Some("process"));
    assert_eq!(
        failure.get("run_id"),
        Some("0"),
        "独立刷新不得被误报为某条定时执行"
    );
}
