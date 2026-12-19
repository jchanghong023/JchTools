#![allow(clippy::unwrap_used)]

use super::*;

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
    let packed = queue
        .pack(Duration::from_secs(5), |ids, path| {
            fs::write(path, serde_json::to_vec(ids).unwrap()).map_err(|error| error.to_string())
        })
        .unwrap()
        .unwrap();
    assert_eq!(fs::read_to_string(packed).unwrap(), "[101,102,106]");
    assert_eq!(cursor, 106);
}

// WF-01 / WF-06 / WF-07：独立进程的受控状态目录没有密钥；旧环境不能触发采集或上传。
#[test]
fn unconfigured_backend_rejects_start_even_with_legacy_environment() {
    const CHILD: &str = "JCHTOOLS_TEST_WELINK_UNCONFIGURED_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let test = module_path!().split_once("::").unwrap().1;
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(format!(
                "{test}::unconfigured_backend_rejects_start_even_with_legacy_environment"
            ))
            .env(CHILD, "1")
            .env("JCHTOOLS_TEST_STATE_DIR", root.path())
            .env("WELINK_DB_KEY", "synthetic legacy value")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}"
        );
        return;
    }
    let mut controller = Controller::default();
    assert!(controller
        .command("start")
        .unwrap_err()
        .contains("未配置 DB Key"));
    let status = controller.snapshot_with(root, || Ok(false)).unwrap();
    assert_eq!(status.phase, Phase::Stopped);
    assert!(!root().unwrap().exists());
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

// WF-02：后台被系统终止后，不依赖主动清理也能释放整机对象。
#[test]
fn another_process_releases_the_machine_lease_when_terminated() {
    const CHILD: &str = "JCHTOOLS_TEST_WELINK_LEASE_CHILD";
    const READY: &str = "JCHTOOLS_TEST_WELINK_LEASE_READY";
    if let Some(name) = std::env::var_os(CHILD) {
        let _lease = Lease::named(name.to_str().unwrap()).unwrap().unwrap();
        fs::write(std::env::var_os(READY).unwrap(), b"ready").unwrap();
        thread::sleep(Duration::from_secs(10));
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let ready = temp.path().join("leased");
    let name = format!(
        r"Global\JchTools-WeLink-process-test-{}",
        logging::new_operation_id()
    );
    let module = module_path!().split_once("::").unwrap().1;
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("{module}::another_process_releases_the_machine_lease_when_terminated"),
        ])
        .env(CHILD, &name)
        .env(READY, &ready)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(3);
    while !ready.exists() && Instant::now() < until && child.try_wait().unwrap().is_none() {
        thread::sleep(Duration::from_millis(10));
    }
    let held = ready.exists() && Lease::named(&name).unwrap().is_none();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(held, "真实子进程未取得整机锁");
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
    run.update(|status| {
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
        pid: Some(1),
        history: Some(("account", "original")),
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
    run.update(|status| {
        status.last_message = Some("2026-12-19 12:01:02".into());
        status.last_upload = Some("2026-12-19 12:01:10 上传失败".into());
        status.error = Some("GreeneTrans 上传未确认".into());
        true
    });
    run.update(|status| {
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
    assert_eq!(status.error.as_deref(), Some("GreeneTrans 上传未确认"));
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
    let status = Controller::default()
        .snapshot_with(|| Ok(root.path().into()), || Ok(false))
        .unwrap();
    assert_eq!(status.phase, Phase::Stopped);
    assert_eq!(status.error.as_deref(), Some(START_TIMEOUT_MESSAGE));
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
