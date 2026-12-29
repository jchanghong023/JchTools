#![allow(clippy::unwrap_used)]

use super::*;

#[test]
fn migrated_pending_batch_reuses_the_original_zip_and_receipt_identity() {
    let state = tempfile::tempdir().unwrap();
    let old = state.path().join("welink-forwarding");
    fs::create_dir(&old).unwrap();
    let name = "omp_welink_1797753600000_101_102.zip";
    let pending = format!(
        r#"{{"account":"account","group":"redomp","current":{{"ids":[101,102],"file":"{name}","ready":true}},"next":[103]}}"#
    );
    fs::write(old.join("pending.json"), &pending).unwrap();
    fs::write(old.join(name), b"already packed").unwrap();
    assert_eq!(queue_directory(state.path(), app_paths::read_group_dir).unwrap(), old);
    let directory = queue_directory(state.path(), app_paths::group_dir).unwrap();
    let mut queue = Queue::open(&directory, Path::new("account"), "redomp").unwrap();
    assert_eq!(queue.count(), 3);
    let original = queue.pack(Duration::ZERO, |_, _| panic!("不允许重新打包既有待发批次")).unwrap().unwrap();
    assert_eq!(original.file_name().unwrap(), std::ffi::OsStr::new(name));
    assert_eq!(fs::read(original).unwrap(), b"already packed");
    assert_eq!(fs::read_to_string(old.join("pending.json")).unwrap(), pending);
}

// WF-03：采集失败不前进，恢复时从本次库尾采集而不是补扫停机期间。
#[test]
fn advances_only_persisted_records_and_skips_the_offline_interval() {
    let tmp = tempfile::tempdir().unwrap();
    let account = Path::new("account");
    let mut queue = Queue::open(tmp.path(), account, "redomp").unwrap();
    let mut cursor = 100;
    assert!(collect(
        &mut queue,
        &mut cursor,
        || Duration::ZERO,
        |_| Err("WeLink 暂不可用".into())
    )
    .is_err());
    assert_eq!(cursor, 100);
    assert!(collect(
        &mut queue,
        &mut cursor,
        || Duration::from_secs(1),
        |id| Ok((id + 1..=102).collect())
    )
    .unwrap());
    assert_eq!(cursor, 102);
    drop(queue);

    let mut queue = Queue::open(tmp.path(), account, "redomp").unwrap();
    let mut cursor = 105;
    assert!(collect(
        &mut queue,
        &mut cursor,
        || Duration::ZERO,
        |id| Ok((id + 1..=106).collect())
    )
    .unwrap());
    let record = |ids: &[u64], path: &Path| {
        fs::write(path, serde_json::to_vec(ids).unwrap()).map_err(|error| error.to_string())
    };
    let recovered = queue.pack(Duration::ZERO, record).unwrap().unwrap();
    assert_eq!(fs::read_to_string(&recovered).unwrap(), "[101,102]");
    queue.confirm(&recovered).unwrap();

    let new_batch = queue
        .pack(Duration::from_secs(5), record)
        .unwrap()
        .unwrap();
    assert_eq!(fs::read_to_string(new_batch).unwrap(), "[106]");
    assert_eq!(cursor, 106);
}

// WF-02：Windows 独占对象随句柄释放；竞争者不成为所有者。
#[test]
fn global_lease_excludes_competitor_and_can_be_reacquired() {
    let suffix = logging::new_operation_id();
    let name = format!(r"Global\JchTools-WeLink-test-{suffix}");
    let owner = Lease::named(&name).unwrap().unwrap();
    let competitor = thread::spawn({
        let name = name.clone();
        move || Lease::named(&name).unwrap().is_none()
    });
    assert!(competitor.join().unwrap());
    drop(owner);
    assert!(Lease::named(&name).unwrap().is_some());
}

// WF-02：退出确认取消不停止；重复停止等待同一个工作状态。
#[test]
fn exit_cancel_and_repeated_stop_preserve_pending() {
    let root = tempfile::tempdir().unwrap();
    let run = Run::new(
        root.path().into(),
        Status {
            phase: Phase::Uploading,
            pending: 2,
            ..Status::default()
        },
        None,
    );
    assert_eq!(
        run.exit(app_exit::Phase::Prepare).unwrap(),
        ["WeLink 黄区转发（保留未确认消息）"]
    );
    run.exit(app_exit::Phase::Cancel).unwrap();
    assert_eq!(run.snapshot().phase, Phase::Uploading);
    run.request_stop();
    let first = run.lock().stop;
    run.request_stop();
    assert_eq!(run.lock().stop, first);
    run.update_state(|state| {
        let status = &mut state.status;
        status.phase = Phase::Retrying;
        false
    });
    assert_eq!(run.snapshot().phase, Phase::Stopping);
    run.finish(Ok(()), None);
    run.exit(app_exit::Phase::Stop).unwrap();
    assert_eq!(run.snapshot().phase, Phase::Stopped);
    assert_eq!(run.snapshot().pending, 2);
}

// WF-02：停止超时不冒报已停止，托盘不能据此退出。
#[test]
fn timed_out_stop_is_not_a_completed_stop() {
    let root = tempfile::tempdir().unwrap();
    let run = Run::new(
        root.path().into(),
        Status {
            phase: Phase::Stopping,
            pending: 1,
            ..Status::default()
        },
        None,
    );
    run.lock().stop = Instant::now().checked_sub(STOP_TIMEOUT);
    assert_eq!(
        run.exit(app_exit::Phase::Stop).unwrap_err(),
        STOP_TIMEOUT_MESSAGE
    );
    let status = run.snapshot();
    assert_eq!(status.phase, Phase::Stopping);
    assert_eq!(status.pending, 1);
    assert_eq!(status.error.as_deref(), Some(STOP_TIMEOUT_MESSAGE));
}

#[test]
fn regression_quiet_starts_after_discovery_and_persistence() {
    let tmp = tempfile::tempdir().unwrap();
    let mut queue = Queue::open(tmp.path(), Path::new("account"), "redomp").unwrap();
    let mut cursor = 100;
    let clock = std::cell::Cell::new(Duration::from_secs(1));
    let saved = std::cell::Cell::new(0);
    assert!(collect(
        &mut queue,
        &mut cursor,
        || {
            saved.set(Queue::stored_count(tmp.path()).unwrap());
            clock.get()
        },
        |_| {
            clock.set(Duration::from_secs(4));
            Ok(vec![101])
        }
    )
    .unwrap());
    let pack = |_: &[u64], path: &Path| fs::write(path, b"zip").map_err(|error| error.to_string());
    assert!(queue.pack(Duration::from_secs(8), pack).unwrap().is_none());
    assert_eq!(saved.get(), 1);
    assert!(queue.pack(Duration::from_secs(9), pack).unwrap().is_some());
}

#[test]
fn regression_idle_status_tracks_the_machine_lease_without_leaking_identity() {
    let root = tempfile::tempdir().unwrap();
    let name = format!(
        r"Global\JchTools-WeLink-status-test-{}",
        logging::new_operation_id()
    );
    let probe = || Lease::occupied(&name);
    let state_dir = || Ok(root.path().into());
    let mut controller = Controller::default();
    assert_eq!(
        controller.snapshot_with(state_dir, probe).unwrap().phase,
        Phase::Stopped
    );
    let owner = Lease::named(&name).unwrap().unwrap();
    let status = controller.snapshot_with(state_dir, probe).unwrap();
    assert_eq!(status.phase, Phase::Busy);
    assert!(status.pid.is_none());
    assert!(status.group_name.is_none());
    drop(owner);
    assert_eq!(controller.refresh_overview_with(probe).unwrap(), Some(false));
    assert_eq!(
        controller.snapshot_with(state_dir, probe).unwrap().phase,
        Phase::Stopped
    );

    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    // SAFETY: 名称以零终止；此测试用同名事件模拟无法确认占用状态。
    let raw = unsafe {
        windows_sys::Win32::System::Threading::CreateEventW(std::ptr::null(), 0, 0, wide.as_ptr())
    };
    assert!(!raw.is_null());
    // SAFETY: 接管上面刚返回的测试事件句柄。
    let _event = unsafe { OwnedHandle::from_raw_handle(raw) };
    assert!(controller
        .snapshot_with(state_dir, probe)
        .unwrap_err()
        .contains("无法确认本机 WeLink 转发状态"));
}

#[test]
fn regression_failed_client_enumeration_revokes_history_until_reconfirmed() {
    let first = Instant::now();
    let mut source = Source {
        key: "",
        history: Some(("account", "original")),
        last_error: None,
        account: PathBuf::from("account"),
        group: "original".into(),
        next_check: first,
    };
    fn binding<'a>(history: &'a (&str, &str)) -> (&'a Path, &'a str) {
        (Path::new(history.0), history.1)
    }
    let unexpected_open = |_: &str| panic!("不应打开历史库");
    assert!(source
        .current_at(first, || Err("无法枚举".into()), unexpected_open, binding)
        .is_err());
    assert!(source
        .current_at(
            first + POLL,
            || panic!("尚未到探测时间"),
            unexpected_open,
            binding,
        )
        .is_err());
    assert!(source
        .current_at(
            first + CLIENT_POLL,
            || Ok(Some(1)),
            |_| Ok(("other", "original")),
            binding,
        )
        .is_err());
    assert!(source
        .current_at(
            first + CLIENT_POLL * 2,
            || Ok(Some(1)),
            |_| Ok(("account", "wrong")),
            binding,
        )
        .is_err());
    assert_eq!(
        *source
            .current_at(
                first + CLIENT_POLL * 3,
                || Ok(Some(1)),
                |_| Ok(("account", "original")),
                binding,
            )
            .unwrap(),
        ("account", "original")
    );
}

#[test]
fn regression_start_timeout_reports_stopping_until_actual_worker_exit() {
    let root = tempfile::tempdir().unwrap();
    let before = Instant::now();
    let run = Run::new(
        root.path().into(),
        Status {
            phase: Phase::Starting,
            pid: Some(123),
            pending: 3,
            ..Status::default()
        },
        None,
    );
    let after = Instant::now();
    let deadline = run.lock().start_deadline.unwrap();
    assert!((before..=after).contains(&deadline.checked_sub(Duration::from_secs(20)).unwrap()));
    let name = format!(
        r"Global\JchTools-WeLink-timeout-test-{}",
        logging::new_operation_id()
    );
    let lease = Lease::named(&name).unwrap().unwrap();
    assert_eq!(
        run.snapshot_at(deadline.checked_sub(Duration::from_millis(1)).unwrap())
            .phase,
        Phase::Starting
    );
    let status = run.snapshot_at(deadline);
    assert_eq!(status.phase, Phase::Stopping);
    assert_eq!(status.pid, Some(123));
    assert_eq!(status.pending, 3);
    let error = status.error.unwrap();
    assert!(error.contains("启动超时"));
    assert!(run.stopping());
    assert!(Lease::occupied(&name).unwrap());
    run.finish(Err("阻塞调用稍后失败".into()), Some(lease));
    assert!(!Lease::occupied(&name).unwrap());
    let status = run.snapshot();
    assert_eq!(status.phase, Phase::Stopped);
    assert!(status.pid.is_none());
    assert_eq!(status.error.as_deref(), Some(error.as_str()));
}

#[test]
fn regression_new_controller_recovers_summary_and_recounts_queue() {
    let root = tempfile::tempdir().unwrap();
    let run = Run::new(
        root.path().into(),
        Status {
            phase: Phase::Running,
            pid: Some(123),
            group_name: Some("redomp".into()),
            pending: 300,
            ..Status::default()
        },
        None,
    );
    run.update_state(|state| {
        let status = &mut state.status;
        status.last_message = Some("2026-12-19 12:01:02".into());
        status.last_upload = Some("2026-12-19 12:01:10 上传失败".into());
        status.error = Some("GreeneTrans 上传未确认".into());
        true
    });
    run.update_state(|state| {
        let status = &mut state.status;
        status.error = None;
        false
    });
    run.finish(Ok(()), None);
    drop(run);
    let mut queue = Queue::open(root.path(), Path::new("account"), "redomp").unwrap();
    queue.append(&[101, 102], || Duration::ZERO).unwrap();
    let status = Controller::default()
        .snapshot_with(|| Ok(root.path().into()), || Ok(false))
        .unwrap();
    assert_eq!(status.phase, Phase::Stopped);
    assert!(status.pid.is_none());
    assert!(status.group_name.is_none());
    assert_eq!(status.pending, 2);
    assert_eq!(status.last_message.as_deref(), Some("2026-12-19 12:01:02"));
    assert_eq!(
        status.last_upload.as_deref(),
        Some("2026-12-19 12:01:10 上传失败")
    );
    assert_eq!(status.error, None);
}

#[test]
fn regression_worker_cannot_become_ready_after_the_deadline_without_a_status_query() {
    let root = tempfile::tempdir().unwrap();
    let run = Run::new(
        root.path().into(),
        Status {
            phase: Phase::Starting,
            ..Status::default()
        },
        None,
    );
    run.lock().start_deadline = Some(Instant::now());
    assert!(!run.ready(3, "redomp"));
    assert_eq!(run.snapshot().phase, Phase::Stopping);
    run.finish(Ok(()), None);
    let status = run.snapshot();
    assert_eq!(status.phase, Phase::Stopped);
    assert_eq!(status.error.as_deref(), Some(START_TIMEOUT_MESSAGE));
    // 本次启动超时要说明原因，但不能让下一次后台继承这次失败。
    let restarted = Controller::default()
        .snapshot_with(|| Ok(root.path().into()), || Ok(false))
        .unwrap();
    assert_eq!(restarted.phase, Phase::Stopped);
    assert_eq!(restarted.error, None);
}

#[test]
fn regression_summary_write_failure_does_not_undo_upload_confirmation() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("summary.json")).unwrap();
    let mut queue = Queue::open(root.path(), Path::new("account"), "redomp").unwrap();
    queue.append(&[101], || Duration::ZERO).unwrap();
    let zip = queue
        .pack(Duration::from_secs(5), |_, path| {
            fs::write(path, b"zip").map_err(|error| error.to_string())
        })
        .unwrap()
        .unwrap();
    let mut flight = Some(Flight {
        zip: zip.clone(),
        worker: None,
        result: Some(Ok(())),
    });
    let run = Run::new(
        root.path().into(),
        Status {
            phase: Phase::Uploading,
            pending: 1,
            ..Status::default()
        },
        None,
    );
    assert!(finish_upload(&mut flight, &mut queue, &run, false)
        .unwrap()
        .is_none());
    assert_eq!(Queue::stored_count(root.path()).unwrap(), 0);
    assert!(!zip.exists());
    let status = run.snapshot();
    assert_eq!(status.pending, 0);
    assert!(status.last_upload.unwrap().ends_with(" 上传成功"));
}

#[test]
fn command_rejects_unknown_verbs() {
    let mut controller = Controller::default();
    assert_eq!(
        controller.command("restart").unwrap_err(),
        "不支持此 WeLink 后台请求"
    );
}

#[test]
fn start_and_stop_on_an_active_run_reuse_the_same_run() {
    let root = tempfile::tempdir().unwrap();
    let run = Arc::new(Run::new(
        root.path().into(),
        Status {
            phase: Phase::Running,
            pid: Some(7),
            pending: 1,
            ..Status::default()
        },
        None,
    ));
    let mut controller = Controller { run: Some(run), ..Controller::default() };
    let status = serde_json::from_str::<Status>(&controller.command("start").unwrap()).unwrap();
    assert_eq!(status.phase, Phase::Running);
    let status = serde_json::from_str::<Status>(&controller.command("status").unwrap()).unwrap();
    assert_eq!(status.phase, Phase::Running);
    assert_eq!(status.pid, Some(7));
    assert_eq!(status.pending, 1);
    let status = serde_json::from_str::<Status>(&controller.command("stop").unwrap()).unwrap();
    assert_eq!(status.phase, Phase::Stopping);
}

#[test]
fn snapshot_after_completion_recounts_the_stored_queue_and_drops_identity() {
    let root = tempfile::tempdir().unwrap();
    let mut queue = Queue::open(root.path(), Path::new("account"), "redomp").unwrap();
    queue.append(&[101, 102], || Duration::ZERO).unwrap();
    drop(queue);
    let run = Arc::new(Run::new(
        root.path().into(),
        Status {
            phase: Phase::Running,
            pid: Some(9),
            group_name: Some("redomp".into()),
            pending: 99,
            ..Status::default()
        },
        None,
    ));
    run.finish(Ok(()), None);
    let mut controller = Controller { run: Some(run), ..Controller::default() };
    let status = controller
        .snapshot_with(|| Ok(root.path().into()), || Ok(false))
        .unwrap();
    assert_eq!(status.phase, Phase::Stopped);
    assert_eq!(status.pending, 2);
    assert_eq!(status.group_name, None);
    assert!(controller.run.is_none());
}

#[test]
fn summary_round_trips_and_survives_corrupt_files() {
    let root = tempfile::tempdir().unwrap();
    let summary = Summary {
        last_message: Some("2026-12-19 12:01:02".into()),
        last_upload: Some("2026-12-19 12:01:10 上传成功".into()),
        error: Some("synthetic error".into()),
    };
    summary.save(root.path());
    let loaded = Summary::load(root.path());
    assert_eq!(
        loaded.last_message.as_deref(),
        summary.last_message.as_deref()
    );
    assert_eq!(
        loaded.last_upload.as_deref(),
        summary.last_upload.as_deref()
    );
    assert_eq!(loaded.error.as_deref(), summary.error.as_deref());

    fs::write(root.path().join("summary.json"), b"not json").unwrap();
    let loaded = Summary::load(root.path());
    assert_eq!(loaded.last_message, None);
    assert_eq!(loaded.error, None);
    assert_eq!(
        Summary::load(&root.path().join("missing")).last_upload,
        None
    );
}

#[test]
fn summary_omits_transient_client_errors_and_keeps_actual_times() {
    let root = tempfile::tempdir().unwrap();
    let run = Run::new(
        root.path().into(),
        Status {
            phase: Phase::Running,
            ..Status::default()
        },
        None,
    );
    run.update_state(|state| {
        let status = &mut state.status;
        status.error = Some("first error".into());
        true
    });
    let path = root.path().join("summary.json");
    assert_eq!(Summary::load(root.path()).error, None);

    fs::write(&path, "manual edit").unwrap();
    run.update_state(|state| {
        let status = &mut state.status;
        status.error = Some("first error".into());
        false
    });
    assert_eq!(fs::read_to_string(&path).unwrap(), "manual edit");

    run.update_state(|state| {
        let status = &mut state.status;
        status.last_message = Some("2026-12-19 12:02:03".into());
        true
    });
    let rewritten = fs::read_to_string(&path).unwrap();
    assert!(rewritten.contains("2026-12-19 12:02:03"), "{rewritten}");
    assert!(!rewritten.contains("first error"), "{rewritten}");
}

#[test]
fn ready_is_refused_once_stopping_and_stop_timeout_is_reported() {
    let root = tempfile::tempdir().unwrap();
    let run = Run::new(
        root.path().into(),
        Status {
            phase: Phase::Running,
            pending: 2,
            ..Status::default()
        },
        None,
    );
    run.request_stop();
    assert!(!run.ready(0, "redomp"));
    assert_eq!(run.snapshot().phase, Phase::Stopping);

    let timed_out = Run::new(
        root.path().into(),
        Status {
            phase: Phase::Stopping,
            pending: 1,
            ..Status::default()
        },
        None,
    );
    let stop_at = Instant::now() - STOP_TIMEOUT;
    timed_out.lock().stop = Some(stop_at);
    let status = timed_out.snapshot_at(stop_at + STOP_TIMEOUT);
    assert_eq!(status.error.as_deref(), Some(STOP_TIMEOUT_MESSAGE));
}

#[test]
fn wait_tick_wakes_promptly_on_stop() {
    let root = tempfile::tempdir().unwrap();
    let run = Arc::new(Run::new(
        root.path().into(),
        Status {
            phase: Phase::Running,
            ..Status::default()
        },
        None,
    ));
    let stopping = Arc::clone(&run);
    let thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        stopping.request_stop();
    });
    let started = Instant::now();
    run.wait_tick(Duration::from_secs(30));
    thread.join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(run.stopping());
}

#[test]
fn source_rechecks_identity_on_schedule_and_recovers() {
    fn binding<'a>(history: &'a (&str, &str)) -> (&'a Path, &'a str) {
        (Path::new(history.0), history.1)
    }
    let first = Instant::now();
    let mut source = Source {
        key: "synthetic",
        history: Some(("account", "original")),
        last_error: None,
        account: PathBuf::from("account"),
        group: "original".into(),
        next_check: first + CLIENT_POLL,
    };
    assert_eq!(
        *source
            .current_at(
                first,
                || panic!("not due yet"),
                |_| panic!("not due yet"),
                binding
            )
            .unwrap(),
        ("account", "original")
    );
    // 同一个 PID 下切换到另一个账号，不能继续使用缓存的历史库。
    assert!(source
        .current_at(
            first + CLIENT_POLL,
            || Ok(Some(1)),
            |_| Ok(("different", "original")),
            binding,
        )
        .is_err());
    assert!(source.history.is_none());
    let waiting_error = |source: &mut Source<'_, (&str, &str)>, attempt| {
        source
            .current_at(
                first + CLIENT_POLL * attempt + POLL,
                || panic!("尚未到探测时间"),
                |_| panic!("不应打开历史库"),
                binding,
            )
            .unwrap_err()
    };
    let changed = "WeLink 账号或群已变更，等待原账号和群恢复";
    assert_eq!(waiting_error(&mut source, 1), changed);
    // 客户端消失不应覆盖已知的具体错误。
    assert!(source
        .current_at(
            first + CLIENT_POLL * 2,
            || Ok(None),
            |_| panic!("no client"),
            binding
        )
        .is_err());
    assert!(source.history.is_none());
    assert_eq!(waiting_error(&mut source, 2), changed);
    // 重新打开失败后应显示新的原因。
    assert!(source
        .current_at(
            first + CLIENT_POLL * 3,
            || Ok(Some(2)),
            |_| Err("open failed".into()),
            binding
        )
        .is_err());
    assert!(source.history.is_none());
    assert_eq!(waiting_error(&mut source, 3), "open failed");
    assert_eq!(
        *source
            .current_at(
                first + CLIENT_POLL * 4,
                || Ok(Some(2)),
                |_| Ok(("account", "original")),
                binding,
            )
            .unwrap(),
        ("account", "original")
    );
}

#[test]
fn accepting_stop_after_upload_preflight_prevents_first_submission() {
    let root = tempfile::tempdir().unwrap();
    let run = Run::new(
        root.path().into(),
        Status { phase: Phase::Uploading, ..Status::default() },
        None,
    );
    let gate = Arc::clone(&run.state);
    run.request_stop();
    let result = submit_if_running::<()>(&gate, || panic!("must not launch after stop"));
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
}

#[test]
fn flight_settle_joins_worker_results() {
    let mut finished = Flight {
        zip: PathBuf::from("batch.zip"),
        worker: Some(thread::spawn(|| Err(ClipboardFailure::Unconfirmed("boom".into())))),
        result: None,
    };
    finished.settle(true);
    assert_eq!(finished.result, Some(Err(ClipboardFailure::Unconfirmed("boom".into()))));
    assert!(finished.worker.is_none());

    let mut pending = Flight {
        zip: PathBuf::from("batch.zip"),
        worker: Some(thread::spawn(|| {
            thread::sleep(Duration::from_millis(50));
            Ok(())
        })),
        result: None,
    };
    pending.settle(false);
    if pending.result.is_none() {
        pending.settle(true);
    }
    assert_eq!(pending.result, Some(Ok(())));
}

#[test]
fn confirmed_upload_resets_the_next_batch_delay_and_recovery_clock() {
    let now = Instant::now();
    let mut retry = UploadRetry::default();
    retry.settled(now, Some("上传未确认".into()));
    retry.settled(now + Duration::from_secs(5), Some("通道占用".into()));
    retry.settled(now + Duration::from_secs(15), None);
    assert_eq!(retry.since, None);
    assert_eq!(retry.next, None);
    let later = now + Duration::from_secs(90);
    retry.settled(later, Some("上传未确认".into()));
    assert_eq!(retry.since, Some(later));
    assert_eq!(retry.next, Some(later + Duration::from_secs(5)));
}

#[test]
fn finish_upload_failure_preserves_the_queue_and_reports() {
    let root = tempfile::tempdir().unwrap();
    let mut queue = Queue::open(root.path(), Path::new("account"), "redomp").unwrap();
    assert!(finish_upload(
        &mut None,
        &mut queue,
        &Run::new(root.path().into(), Status::default(), None),
        false
    )
    .unwrap()
    .is_none());
    queue.append(&[101], || Duration::ZERO).unwrap();
    let zip = queue
        .pack(Duration::from_secs(5), |_, path| {
            fs::write(path, b"zip").map_err(|error| error.to_string())
        })
        .unwrap()
        .unwrap();
    let run = Run::new(
        root.path().into(),
        Status {
            phase: Phase::Uploading,
            pending: 1,
            ..Status::default()
        },
        None,
    );
    let mut flight = Some(Flight {
        zip: zip.clone(),
        worker: None,
        result: Some(Err(ClipboardFailure::Unconfirmed("synthetic upload failure".into()))),
    });
    let error = finish_upload(&mut flight, &mut queue, &run, false).unwrap();
    assert_eq!(error.as_deref(), Some("synthetic upload failure"));
    assert!(flight.is_none());
    assert_eq!(Queue::stored_count(root.path()).unwrap(), 1);
    assert!(zip.exists());
    let status = run.snapshot();
    assert_eq!(status.pending, 1);
    assert_eq!(status.error.as_deref(), Some("synthetic upload failure"));
    assert_eq!(status.recovering_secs, Some(0));
    assert!(status.last_upload.unwrap().ends_with(" 上传未确认"));

    let mut retry = Some(Flight { zip, worker: None, result: Some(Ok(())) });
    assert!(finish_upload(&mut retry, &mut queue, &run, false).unwrap().is_none());
    run.finish(Ok(()), None);
    let status = Controller::stored_status(root.path()).unwrap();
    assert!(status.last_upload.unwrap().ends_with(" 上传成功"));
    assert_eq!(status.error, None);
}

#[test]
fn settling_an_upload_before_client_recheck_keeps_the_collection_problem() {
    let root = tempfile::tempdir().unwrap();
    let mut queue = Queue::open(root.path(), Path::new("account"), "redomp").unwrap();
    queue.append(&[101], || Duration::ZERO).unwrap();
    let zip = queue.pack(Duration::from_secs(5), |_, path| {
        fs::write(path, b"zip").map_err(|error| error.to_string())
    }).unwrap().unwrap();
    let run = Run::new(root.path().into(), Status {
        phase: Phase::Uploading,
        pending: 1,
        error: Some("等待 WeLink 恢复".into()),
        recovering_secs: Some(64),
        ..Status::default()
    }, Some("上次上传未确认".into()));
    run.lock().collection_fault = Some(CollectionFault::Client);
    let mut flight = Some(Flight { zip, worker: None, result: Some(Ok(())) });
    finish_upload(&mut flight, &mut queue, &run, false).unwrap();
    let status = run.snapshot();
    assert_eq!(status.pending, 0);
    assert!(status.last_upload.unwrap().ends_with("上传成功"));
    assert_eq!(status.phase, Phase::Retrying);
    assert_eq!(status.error.as_deref(), Some("等待 WeLink 恢复"));
    assert_eq!(status.recovering_secs, Some(64));
    assert!(Summary::load(root.path()).error.is_none());
}

#[test]
fn collect_with_no_new_records_keeps_cursor_and_create_state_dir_validates() {
    let tmp = tempfile::tempdir().unwrap();
    let mut queue = Queue::open(tmp.path(), Path::new("account"), "redomp").unwrap();
    let mut cursor = 42;
    assert!(!collect(&mut queue, &mut cursor, || Duration::ZERO, |_| Ok(vec![])).unwrap());
    assert_eq!(cursor, 42);

    let nested = tmp.path().join("a").join("b");
    create_state_dir(&nested).unwrap();
    assert!(nested.is_dir());
    let file = tmp.path().join("a-file");
    fs::write(&file, b"x").unwrap();
    assert!(create_state_dir(&file)
        .unwrap_err()
        .contains("无法创建 WeLink 待发状态目录"));
}

#[test]
fn platform_check_and_busy_status_match_this_windows_host() {
    assert!(check_platform().is_ok());
    let status = busy_status();
    assert_eq!(status.phase, Phase::Busy);
    assert!(!status.phase.active());
    assert_eq!(status.pid, None);
    assert!(status.error.unwrap().contains("正在启动或运行"));
}

#[test]
fn pending_receipt_is_kept_if_the_confirmation_cannot_be_persisted() {
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

    let root = tempfile::tempdir().unwrap();
    let mut queue = Queue::open(root.path(), Path::new("fixture-account"), "redomp").unwrap();
    queue.append(&[101], || Duration::ZERO).unwrap();
    let zip = queue
        .pack(Duration::from_secs(5), |_, path| {
            fs::write(path, b"batch").map_err(|error| error.to_string())
        })
        .unwrap()
        .unwrap();
    let pending = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(root.path().join("pending.json"))
        .unwrap();
    let run = Run::new(
        root.path().into(),
        Status {
            phase: Phase::Uploading,
            pending: 1,
            ..Status::default()
        },
        None,
    );
    let mut flight = Some(Flight {
        zip: zip.clone(),
        worker: None,
        result: Some(Ok(())),
    });
    let logs = crate::test_support::diagnostics(|| {
        let result = finish_upload(&mut flight, &mut queue, &run, false);
        assert_eq!(result.unwrap_err(), "无法确认 WeLink 待发状态");
        assert_eq!(Queue::stored_count(root.path()).unwrap(), 1);
        assert_eq!(run.snapshot().last_upload, None);
        assert!(zip.is_file());
    });
    assert!(logs.contains("transfer_confirmed=true"));
    assert!(logs.contains("queue_confirmed=false"));

    drop(pending);
    finish_upload(&mut flight, &mut queue, &run, false).unwrap();
    assert_eq!(Queue::stored_count(root.path()).unwrap(), 0);
    assert!(!zip.exists());
    assert!(flight.is_none());
}

#[test]
fn exit_prompts_only_if_starting_busy_with_work_or_stopping() {
    let root = tempfile::tempdir().unwrap();
    for (phase, pending, prompt) in [
        (Phase::Stopped, 0, false),
        (Phase::Running, 0, false),
        (Phase::Starting, 0, true),
        (Phase::Uploading, 0, true),
        (Phase::Stopping, 0, true),
        (Phase::Running, 1, true),
    ] {
        let run = Run::new(
            root.path().into(),
            Status {
                phase,
                pending,
                ..Status::default()
            },
            None,
        );
        let messages = run.exit(app_exit::Phase::Prepare).unwrap();
        if prompt {
            assert_eq!(messages, ["WeLink 黄区转发（保留未确认消息）"]);
        } else {
            assert!(messages.is_empty(), "{phase:?}");
        }
    }
}

#[test]
fn unreadable_summary_is_reported_but_kept_out_of_user_status() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("summary.json")).unwrap();
    let mut controller = Controller::default();
    let logs = crate::test_support::diagnostics(|| {
        let status = controller
            .snapshot_with(|| Ok(root.path().into()), || Ok(false))
            .unwrap();
        assert_eq!(status.phase, Phase::Stopped);
        assert_eq!(status.last_upload, None);
        assert_eq!(status.error, None);
    });
    assert!(logs.contains("welink_summary_read_failed"));
}

#[test]
fn polling_does_not_confirm_a_worker_that_is_still_waiting_for_a_receipt() {
    let root = tempfile::tempdir().unwrap();
    let mut queue = Queue::open(root.path(), Path::new("fixture-account"), "redomp").unwrap();
    queue.append(&[101], || Duration::ZERO).unwrap();
    let zip = queue
        .pack(Duration::from_secs(5), |_, path| {
            fs::write(path, b"batch").map_err(|error| error.to_string())
        })
        .unwrap()
        .unwrap();
    let (confirm, receipt) = std::sync::mpsc::channel();
    let worker = Flight::start(zip.clone(), move |_| {
        receipt
            .recv_timeout(Duration::from_secs(1))
            .map_err(|error| ClipboardFailure::Unconfirmed(error.to_string()))
    })
    .unwrap();
    let mut flight = Some(worker);
    let run = Run::new(
        root.path().into(),
        Status {
            phase: Phase::Uploading,
            pending: 1,
            ..Status::default()
        },
        None,
    );

    let polled = finish_upload(&mut flight, &mut queue, &run, false);
    let persisted_while_waiting = Queue::stored_count(root.path());
    confirm.send(()).unwrap();
    assert!(polled.unwrap().is_none());
    assert_eq!(persisted_while_waiting.unwrap(), 1);
    assert_eq!(run.snapshot().last_upload, None);
    finish_upload(&mut flight, &mut queue, &run, true).unwrap();
    assert_eq!(Queue::stored_count(root.path()).unwrap(), 0);
    assert!(!zip.exists());
}
