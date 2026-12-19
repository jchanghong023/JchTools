#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::*;
use crate::storage::{self, Start, TestStateRoot};
use crate::{IntervalUnit, Task};
use fs2::FileExt;
use std::collections::BTreeMap;
use std::path::Path;

fn dummy_task(dir: &Path, name: &str) -> Task {
    Task {
        id: 999_999,
        name: name.into(),
        command: "echo ok".into(),
        working_directory: dir.to_string_lossy().into_owned(),
        interval: 1,
        unit: IntervalUnit::Minutes,
        enabled: true,
        shell: "cmd.exe".into(),
        environment: BTreeMap::new(),
        timeout_seconds: None,
    }
}

fn fabricated_start(dir: &Path, name: &str, run_id: i64) -> Start {
    Start {
        task: dummy_task(dir, name),
        run_id,
        started: storage::now(),
        prepare_directory: false,
        #[cfg(windows)]
        merge_eligible: false,
        #[cfg(windows)]
        adopted: false,
    }
}

fn hold_service_lock() -> File {
    let file = lock_file("scheduled-tasks-service.lock").unwrap();
    FileExt::try_lock_exclusive(&file).unwrap();
    file
}

#[test]
fn root_status_and_lock_files() {
    let root = TestStateRoot::new();
    assert_eq!(service_root_path(), root.path());
    assert_eq!(status().unwrap(), (false, None));
    let lock = lock_file("probe.lock").unwrap();
    assert!(root.path().join("probe.lock").exists());
    drop(lock);

    let contended_error =
        std::io::Error::from_raw_os_error(fs2::lock_contended_error().raw_os_error().unwrap());
    assert!(contended(&contended_error));
    assert!(!contended(&std::io::Error::from_raw_os_error(5)));

    let held = hold_service_lock();
    let pid_path = root.path().join("scheduled-tasks-service.pid");
    assert_eq!(status().unwrap(), (true, None), "缺 PID 文件时无身份");
    std::fs::write(&pid_path, "12345").unwrap();
    assert_eq!(status().unwrap(), (true, Some(12345)));
    std::fs::write(&pid_path, "0").unwrap();
    assert_eq!(status().unwrap(), (true, None), "PID 0 视为无身份");
    std::fs::write(&pid_path, "garbage").unwrap();
    assert_eq!(status().unwrap(), (true, None));
    std::fs::remove_file(&pid_path).unwrap();
    drop(held);
    assert_eq!(status().unwrap(), (false, None));

    let present = root.path().join("present.txt");
    std::fs::write(&present, b"x").unwrap();
    remove_if_present(&present).unwrap();
    assert!(!present.exists());
    remove_if_present(&present).unwrap();
    assert!(
        remove_if_present(root.path()).is_err(),
        "目录不可按文件删除"
    );
    assert_eq!(
        update_request(root.path(), 42),
        root.path().join("scheduled-tasks-service.42.update")
    );
}

fn service_root_path() -> PathBuf {
    root().unwrap()
}

#[cfg(windows)]
#[test]
fn ensure_hosted_reuses_already_running_service() {
    let root = TestStateRoot::new();
    let held = hold_service_lock();
    std::fs::write(
        root.path().join("scheduled-tasks-service.pid"),
        std::process::id().to_string(),
    )
    .unwrap();
    crate::ensure_started().unwrap();
    drop(held);
}

#[test]
fn serve_returns_when_another_instance_holds_lock() {
    let _root = TestStateRoot::new();
    let _held = hold_service_lock();
    crate::serve().unwrap();
}

#[test]
fn stop_service_not_running_clears_stop_file() {
    let root = TestStateRoot::new();
    let stop = root.path().join("scheduled-tasks-service.stop");
    std::fs::write(&stop, b"stop").unwrap();
    crate::stop_service().unwrap();
    assert!(!stop.exists());
    #[cfg(windows)]
    {
        let _held = hold_service_lock();
        std::fs::write(root.path().join("scheduled-tasks-service.pid"), "0").unwrap();
        assert!(
            stop_service().is_err(),
            "运行中但无可等待进程句柄时拒绝假报停止"
        );
    }
}

#[test]
fn stop_if_idle_checks_identity_then_waits_for_release() {
    let root = TestStateRoot::new();
    crate::stop_if_idle(111).unwrap();
    let held = hold_service_lock();
    std::fs::write(root.path().join("scheduled-tasks-service.pid"), "111").unwrap();
    assert!(stop_if_idle(222).is_err(), "PID 不匹配拒绝停止");
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        drop(held);
    });
    stop_if_idle(111).unwrap();
    releaser.join().unwrap();
    assert!(!update_request(root.path(), 111).exists());
}

#[test]
fn expired_maintenance_attempt_leaves_service_running_and_removes_its_own_request() {
    let state = TestStateRoot::new();
    let maintenance = control_lock().unwrap();
    assert!(
        control_lock_for(Duration::from_millis(150)).is_err(),
        "短时等待后也不能覆盖其他调用者的维护锁"
    );
    drop(maintenance);

    let _held = hold_service_lock();
    std::fs::write(state.path().join("scheduled-tasks-service.pid"), "133").unwrap();
    let request = update_request(state.path(), 133);
    std::fs::write(&request, b"earlier attempt").unwrap();
    assert_eq!(
        stop_if_idle_for(133, Duration::ZERO).unwrap_err(),
        "无法请求定时任务后台空闲退出"
    );
    assert_eq!(std::fs::read(&request).unwrap(), b"earlier attempt");
    std::fs::remove_file(&request).unwrap();

    assert_eq!(
        stop_if_idle_for(133, Duration::ZERO).unwrap_err(),
        "定时任务后台未确认空闲退出"
    );
    assert!(!request.exists(), "超时应撤回自己的空闲退出请求");
    assert_eq!(status().unwrap(), (true, Some(133)));
    assert!(!state.path().join("scheduled-tasks-service.stop").exists());
}

#[test]
fn maintenance_refuses_changed_service_identity_and_clears_only_its_own_request() {
    let state = TestStateRoot::new();
    let _held = hold_service_lock();
    let path = state.path().join("scheduled-tasks-service.pid");
    let request = update_request(state.path(), 10);
    std::fs::write(&path, "10").unwrap();
    assert_eq!(
        stop_if_idle_with(10, Duration::ZERO, || {
            if request.exists() {
                std::fs::write(&path, "12").unwrap();
            }
            status()
        })
        .unwrap_err(),
        "定时任务后台身份已变化",
    );
    assert!(!request.exists());
    assert_eq!(status().unwrap(), (true, Some(12)));
    assert!(!state.path().join("scheduled-tasks-service.stop").exists());
}

#[cfg(windows)]
#[test]
fn exit_listener_prepare_cancel_stop_phases() {
    let shutdown = Arc::new(AtomicBool::new(false));
    let (prepare, handle) = exit_listener(&shutdown);
    assert!(handle(Phase::Cancel).unwrap().is_empty());
    assert!(!shutdown.load(Ordering::Relaxed));

    let responder = std::thread::spawn(move || {
        let reply = prepare.recv().unwrap();
        reply.send(vec!["定时任务：甲".to_string()]).unwrap();
    });
    assert_eq!(
        handle(Phase::Prepare).unwrap(),
        vec!["定时任务：甲".to_string()]
    );
    responder.join().unwrap();

    assert!(handle(Phase::Stop).unwrap().is_empty());
    assert!(shutdown.load(Ordering::Relaxed));
    assert!(
        handle(Phase::Prepare).unwrap().is_empty(),
        "已停止后 Prepare 直接返回空"
    );

    let shutdown2 = Arc::new(AtomicBool::new(false));
    let (prepare2, handle2) = exit_listener(&shutdown2);
    drop(prepare2);
    assert!(handle2(Phase::Prepare).is_err(), "无调度线程时报告失败");
}

#[test]
fn worker_dispatch_joins_shutdown_preset_execution() {
    let root = TestStateRoot::new();
    let shutdown = Arc::new(AtomicBool::new(true));
    let worker = Worker::dispatch(
        fabricated_start(root.path(), "派发任务", 555_555),
        &shutdown,
    );
    #[cfg(windows)]
    assert_eq!(worker.name.as_deref(), Some("派发任务"));
    worker.handle.join().unwrap();
}

#[cfg(windows)]
#[test]
fn run_loop_exits_on_update_request_and_stop_file() {
    use crate::refresh::Refresh;
    let root = TestStateRoot::new();
    let root_path = root.path().to_path_buf();
    let shutdown = Arc::new(AtomicBool::new(false));
    let (_sender, prepare) = std::sync::mpsc::channel::<std::sync::mpsc::Sender<Vec<String>>>();
    let update = update_request(&root_path, 7);
    std::fs::write(&update, b"update").unwrap();
    run(
        &root_path,
        &update,
        &shutdown,
        Refresh::without_pipe_for_test(),
        prepare,
        || false,
        Worker::dispatch,
    );
    assert!(shutdown.load(Ordering::Relaxed), "空闲更新请求使循环退出");

    let shutdown = Arc::new(AtomicBool::new(false));
    let (_sender, prepare) = std::sync::mpsc::channel::<std::sync::mpsc::Sender<Vec<String>>>();
    let stop_path = root_path.join("scheduled-tasks-service.stop");
    let writer = {
        let stop_path = stop_path.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            std::fs::write(stop_path, b"stop").unwrap();
        })
    };
    let update = update_request(&root_path, 8);
    run(
        &root_path,
        &update,
        &shutdown,
        Refresh::without_pipe_for_test(),
        prepare,
        || false,
        Worker::dispatch,
    );
    writer.join().unwrap();
    assert!(shutdown.load(Ordering::Relaxed));
}

#[cfg(windows)]
#[test]
fn startup_clears_stale_stop_and_requires_ready_pid() {
    let state = TestStateRoot::new();
    let pid = state.path().join("scheduled-tasks-service.pid");
    let stop = state.path().join("scheduled-tasks-service.stop");
    std::fs::write(&pid, "123").unwrap();
    std::fs::write(&stop, "stop").unwrap();

    assert!(
        ensure_hosted_with(
            || {
                assert!(!pid.exists() && !stop.exists(), "宿主拉起前清除上次状态");
                Ok(())
            },
            Duration::from_millis(150)
        )
        .is_err(),
        "激活成功且等待完整就绪期限仍不等于已就绪"
    );
    let lock = std::cell::RefCell::new(None);
    ensure_hosted_with(
        || {
            *lock.borrow_mut() = Some(hold_service_lock());
            std::fs::write(&pid, "234").unwrap();
            Ok(())
        },
        Duration::from_secs(1),
    )
    .unwrap();
    assert_eq!(status().unwrap(), (true, Some(234)));
}

#[cfg(windows)]
struct OfflineHost {
    forbid_protection: bool,
    lifetime: Option<std::sync::OnceLock<File>>,
}

#[cfg(windows)]
impl ServiceHost for OfflineHost {
    type Subscription = ();
    fn protect(&self) -> Result<()> {
        if self.forbid_protection {
            Err("进程组初始化失败".into())
        } else {
            Ok(())
        }
    }
    fn subscribe(
        &self,
        handler: impl Fn(Phase) -> Result<Vec<String>> + Send + Sync + 'static,
    ) -> Result<()> {
        handler(Phase::Stop).map(|_| ())
    }
    fn refresh(&self, _: &Path) -> crate::refresh::Refresh {
        crate::refresh::Refresh::without_pipe_for_test()
    }
    fn lifetime_lock(&self) -> Option<&std::sync::OnceLock<File>> {
        self.lifetime.as_ref()
    }
    fn paused(&self) -> bool {
        true
    }
}

#[cfg(windows)]
#[test]
fn service_recovers_pending_run_before_publishing_ready_and_releases_the_right_lock() {
    let state = TestStateRoot::new();
    let mut task = dummy_task(state.path(), "被中断任务");
    task.id = 0;
    let id = crate::save(&task).unwrap();
    crate::run_now(id).unwrap();
    assert_eq!(storage::poll(|| None).unwrap().len(), 1);
    let old_update = update_request(state.path(), std::process::id());
    std::fs::write(&old_update, b"update").unwrap();
    assert!(serve_with(&OfflineHost {
        forbid_protection: true,
        lifetime: None
    })
    .is_err());
    assert_eq!(
        crate::history(id).unwrap()[0].status,
        "运行中",
        "进程组未就绪不修改在途数据"
    );
    assert_eq!(status().unwrap(), (false, None));

    serve_with(&OfflineHost {
        forbid_protection: false,
        lifetime: None,
    })
    .unwrap();
    assert_eq!(crate::history(id).unwrap()[0].status, "中断");
    assert!(!old_update.exists(), "不接受上次服务留下的更新请求");
    assert_eq!(status().unwrap(), (false, None), "统一模块退出时立即释放锁");

    let standalone = OfflineHost {
        forbid_protection: false,
        lifetime: Some(std::sync::OnceLock::new()),
    };
    serve_with(&standalone).unwrap();
    assert_eq!(
        status().unwrap(),
        (true, Some(std::process::id())),
        "独立宿主须持锁直至退出"
    );
    drop(standalone);
    assert_eq!(status().unwrap(), (false, None));
}

#[cfg(windows)]
#[test]
fn stop_uses_published_identity_and_preserves_request_until_confirmed() {
    let state = TestStateRoot::new();
    let pid = state.path().join("scheduled-tasks-service.pid");
    let stop = state.path().join("scheduled-tasks-service.stop");
    std::fs::write(&pid, "804").unwrap();
    let lock = hold_service_lock();
    assert!(stop_service_with(
        |_| Err::<(), _>("no handle".into()),
        |_| false,
        |_| unreachable!(),
        Duration::ZERO,
    )
    .is_err());
    assert!(!stop.exists(), "无法确认原进程时不得发送停止");

    assert!(stop_service_with(
        Ok,
        |_| false,
        |target| {
            assert_eq!(target, 804);
            assert_eq!(std::fs::read(&stop).unwrap(), b"stop");
            false
        },
        Duration::ZERO,
    )
    .is_err());
    assert!(stop.exists(), "尚未确认退出时保留停止请求");
    stop_service_with(
        Ok,
        |_| false,
        |target| {
            assert_eq!(target, 804);
            drop(lock);
            true
        },
        Duration::ZERO,
    )
    .unwrap();
    assert!(!stop.exists());

    let lock = hold_service_lock();
    stop_service_with(
        Ok,
        |pid| {
            assert_eq!(pid, 804);
            assert!(stop.exists());
            drop(lock);
            true
        },
        |_| unreachable!("模块退出只等服务锁，不等统一宿主进程"),
        Duration::ZERO,
    )
    .unwrap();
    assert!(!stop.exists());
}

#[cfg(windows)]
#[test]
fn active_worker_refuses_idle_update_and_pause_keeps_new_requests_unclaimed() {
    let state = TestStateRoot::new();
    let prepare_shutdown = Arc::new(AtomicBool::new(false));
    let (prepare, handle) = exit_listener(&prepare_shutdown);
    let mut task = dummy_task(state.path(), "处理中");
    task.id = 0;
    let running_id = crate::save(&task).unwrap();
    task.name = "等待中".into();
    let queued_id = crate::save(&task).unwrap();
    crate::run_now(running_id).unwrap();
    let update = update_request(state.path(), 5);
    let _held = hold_service_lock();
    std::fs::write(state.path().join("scheduled-tasks-service.pid"), "5").unwrap();
    let paused = AtomicBool::new(false);
    let (started, running) = mpsc::channel();
    let release = Arc::clone(&prepare_shutdown);
    thread::scope(|scope| {
        let paused = &paused;
        let shutdown = &prepare_shutdown;
        let root = state.path();
        let controller = scope.spawn(move || {
            running.recv_timeout(Duration::from_secs(3)).unwrap();
            paused.store(true, Ordering::Relaxed);
            crate::run_now(queued_id).unwrap();
            let labels = handle(Phase::Prepare).unwrap();
            assert_eq!(labels, ["定时任务：处理中"]);
            assert_eq!(crate::history(running_id).unwrap()[0].status, "运行中");
            assert_eq!(
                crate::stop_if_idle(5).unwrap_err(),
                "定时任务正在运行，请稍后安装",
            );
            assert!(crate::history(queued_id).unwrap().is_empty());
        });
        struct StopOnDrop(Arc<AtomicBool>);
        impl Drop for StopOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        // 使用有界等待观察协调线程结束；发生断言失败时也退出调度循环。
        scope.spawn(move || {
            let _stop = StopOnDrop(release);
            controller.join().unwrap();
        });
        run(
            root,
            &update,
            shutdown,
            crate::refresh::Refresh::without_pipe_for_test(),
            prepare,
            || paused.load(Ordering::Relaxed),
            |start, shutdown| {
                assert_eq!(start.task.id, running_id);
                let shutdown = Arc::clone(shutdown);
                let name = Some(start.task.name);
                let worker = Worker {
                    handle: thread::spawn(move || {
                        while !shutdown.load(Ordering::Relaxed) {
                            thread::park_timeout(Duration::from_millis(10));
                        }
                        storage::finish(
                            running_id,
                            start.run_id,
                            start.started,
                            start.started,
                            "已停止",
                            None,
                        )
                        .unwrap();
                    }),
                    name,
                };
                started.send(()).unwrap();
                worker
            },
        );
    });
    assert_eq!(crate::history(running_id).unwrap()[0].status, "已停止");
    assert!(crate::history(queued_id).unwrap().is_empty());
}

#[cfg(windows)]
#[test]
fn loop_retries_locked_database_without_losing_queued_run() {
    let state = TestStateRoot::new();
    let mut task = dummy_task(state.path(), "争用重试");
    task.id = 0;
    let id = crate::save(&task).unwrap();
    crate::run_now(id).unwrap();
    let lock = storage::open().unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let held = std::cell::RefCell::new(Some(lock));
    let calls = std::cell::Cell::new(0);
    let shutdown = Arc::new(AtomicBool::new(false));
    let (_, prepare) = mpsc::channel();
    run(
        state.path(),
        &update_request(state.path(), 99),
        &shutdown,
        crate::refresh::Refresh::without_pipe_for_test(),
        prepare,
        || {
            calls.set(calls.get() + 1);
            if calls.get() == 2 {
                assert!(crate::history(id).unwrap().is_empty());
                drop(held.borrow_mut().take());
            } else if calls.get() >= 4 {
                shutdown.store(true, Ordering::Relaxed);
            }
            false
        },
        |start, shutdown| {
            assert_eq!(start.task.id, id);
            shutdown.store(true, Ordering::Relaxed);
            Worker::dispatch(start, shutdown)
        },
    );
    let history = crate::history(id).unwrap();
    assert_eq!(history.len(), 1, "写锁解除后恰好认领一次");
    assert_eq!(history[0].status, "已停止", "退出前仍保存已认领执行的结算");
}

#[cfg(windows)]
#[test]
fn refresh_only_uses_a_ready_service_pid_from_its_active_lock() {
    let state = TestStateRoot::new();
    let pid = state.path().join("scheduled-tasks-service.pid");
    std::fs::write(&pid, "707").unwrap();
    assert!(!crate::refresh_codeagent_with(&|| false, |_, _, _| panic!(
        "无活锁时不可投递"
    )));
    let _held = hold_service_lock();
    assert!(crate::refresh_codeagent_with(
        &|| false,
        |root, actual, cancel| {
            assert_eq!(root, state.path());
            assert_eq!(actual, 707);
            !cancel()
        }
    ));
    assert!(!crate::refresh_codeagent_with(&|| true, |_, _, _| panic!(
        "已取消时不可投递"
    )));
}

#[cfg(windows)]
#[test]
fn stop_does_not_wait_for_an_exited_identity_and_keeps_an_unconfirmed_module_stop() {
    let state = TestStateRoot::new();
    let pid = state.path().join("scheduled-tasks-service.pid");
    let stop = state.path().join("scheduled-tasks-service.stop");
    std::fs::write(&pid, "804").unwrap();
    let lock = hold_service_lock();
    assert_eq!(
        stop_service_with(
            Ok,
            |_| true,
            |_| panic!("不得等待统一宿主"),
            Duration::from_millis(150),
        )
        .unwrap_err(),
        "等待定时任务模块退出超时",
    );
    assert!(stop.exists(), "不确认退出时仍保留停止请求");
    stop_service_with(
        |_| {
            drop(lock);
            Err::<(), _>("原进程已退出".into())
        },
        |_| unreachable!(),
        |_| unreachable!(),
        Duration::ZERO,
    )
    .unwrap();
    assert!(!stop.exists(), "打开进程前已退出时清除残留停止请求");
}

#[cfg(windows)]
#[test]
fn dispatch_loop_keeps_preset_queued_while_paused_and_saves_its_output_on_resume() {
    use crate::{
        refresh::Refresh,
        refresh_pipe::tests::MemPipe,
        runner::tests::simulated::{spawn_next, ChildState, FakeChild},
    };
    let state = TestStateRoot::new();
    storage::recover().unwrap();
    let preset = crate::list().unwrap().tasks[0].task.clone();
    let child = spawn_next(ChildState::default());
    let mut refresh = None;
    let startup = crate::trace_fixture::events(|| {
        refresh = Some(Refresh::<FakeChild, MemPipe>::with_server(Err(
            "刷新通道不可用".into(),
        )));
    });
    assert!(startup
        .iter()
        .any(|event| event.get("event") == Some("scheduled_refresh_ipc_failed")));
    let shutdown = Arc::new(AtomicBool::new(false));
    let (_, prepare) = mpsc::channel();
    let turn = std::cell::Cell::new(0);
    run(
        state.path(),
        &update_request(state.path(), 909),
        &shutdown,
        refresh.unwrap(),
        prepare,
        || {
            turn.set(turn.get() + 1);
            match turn.get() {
                1 => return true,
                2 => assert!(crate::history(preset.id).unwrap().is_empty()),
                3 => {
                    assert_eq!(crate::history(preset.id).unwrap()[0].status, "运行中");
                    child.exit.set(Some(0));
                }
                _ => shutdown.store(true, Ordering::Relaxed),
            }
            false
        },
        |_, _| panic!("预置任务不得进入普通任务的进程槽"),
    );
    let history = crate::history(preset.id).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].status, "成功");
    assert_eq!(crate::read_log(history[0].id).unwrap().stdout, "stdout\n");
}
