use super::*;

/// P-16：手动检查和托盘检查争用时，第二个入口读取真实下载进度，不再建立连接。
#[test]
fn concurrent_request_observes_the_existing_transfer() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    let guard = lock(dir)?.ok_or("未取得下载锁")?;
    let downloading = Status::Downloading(1024, 4096);
    record(dir, &downloading)?;
    assert_eq!(run(dir, &AtomicBool::new(false))?, downloading);
    assert_eq!(observe(dir)?, downloading);
    drop(guard);
    assert_eq!(observe(dir)?, Status::Idle);
    Ok(())
}

/// P-17：过期通知、并发点击、缓存被替换不能让正在工作的应用开始退出。
#[test]
fn only_verified_idle_package_can_request_handoff() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path().join("updates").join("app");
    fs::create_dir_all(&dir).map_err(io_error)?;
    let version = "99.0.0";
    let package = transfer::cache_fixture(&dir, version, b"installer");
    let calls = std::cell::Cell::new(0);
    let busy = || {
        calls.set(calls.get() + 1);
        Err("有任务尚未完成".to_owned())
    };
    let attempt = Uuid::new_v4().simple().to_string();
    let no_launch = |_: &mut std::process::Command| panic!("未通过预检时禁止启动");
    let guard = lock(&dir)?.ok_or("未取得操作锁")?;
    assert!(handoff(&dir, version, &attempt, busy, no_launch).is_err());
    drop(guard);
    assert!(handoff(&dir, "98.0.0", &attempt, busy, no_launch).is_err());
    assert_eq!(calls.get(), 0);
    assert_eq!(
        handoff(&dir, version, &attempt, busy, no_launch),
        Err("有任务尚未完成".into())
    );
    assert_eq!(observe(&dir)?, Status::Ready(version.into()));
    fs::write(package, b"tampering").map_err(io_error)?;
    assert!(handoff(&dir, version, &attempt, busy, no_launch).is_err());
    assert_eq!(calls.get(), 1);
    Ok(())
}

/// P-10 / P-17：只接受当前交接回执的固定终态，不错误消费旧回执或半条回执。
#[test]
fn diagnostic_install_receipt_is_scoped_to_current_attempt() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(io_error)?;
    let dir = temp.path();
    let current = Uuid::new_v4().simple().to_string();
    let old_receipt = dir.join(format!("installer-{}.result", Uuid::new_v4().simple()));
    let current_receipt = dir.join(format!("installer-{current}.result"));
    fs::write(&old_receipt, b"completed").map_err(io_error)?;
    fs::write(&current_receipt, b"postinstall_in").map_err(io_error)?;
    store(dir, "installer.attempt", current.as_bytes())?;

    observe_install_receipt(dir);
    assert!(old_receipt.exists());
    assert!(current_receipt.exists());

    fs::write(&current_receipt, b"postinstall_incomplete").map_err(io_error)?;
    observe_install_receipt(dir);
    assert!(!current_receipt.exists());
    assert!(old_receipt.exists());
    Ok(())
}

/// O-15 / P-16：仅安装器创建的切换目录沿用原安装的补查和通知记录。
#[test]
fn migrated_install_keeps_daily_identity() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path().join("秒启工具箱-update-123");
    fs::create_dir(&dir).map_err(io_error)?;
    assert_eq!(install_root(&dir), dir);
    fs::write(dir.join("update-installed"), b"").map_err(io_error)?;
    assert_eq!(install_root(&dir), tmp.path());
    Ok(())
}

#[test]
fn install_root_ignores_non_numeric_suffixes() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    for name in [
        "JchTools-update-12a",
        "JchTools-update-",
        "JchTools-update",
        "unrelated-123",
    ] {
        let dir = tmp.path().join(name);
        fs::create_dir(&dir).map_err(io_error)?;
        fs::write(dir.join("update-installed"), b"").map_err(io_error)?;
        assert_eq!(install_root(&dir), dir, "{name} 不应被视为切换目录");
    }
    let numbered = tmp.path().join("JchTools-update-42");
    fs::create_dir(&numbered).map_err(io_error)?;
    assert_eq!(install_root(&numbered), numbered, "无回执文件不应上移");
    Ok(())
}

#[test]
fn safe_dir_creates_missing_and_rejects_files() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let nested = tmp.path().join("a").join("b");
    let error = safe_dir(&nested).expect_err("父目录缺失时 create_dir 应失败");
    assert!(!error.is_empty());
    fs::create_dir(tmp.path().join("a")).map_err(io_error)?;
    safe_dir(&nested)?;
    assert!(nested.is_dir());
    safe_dir(&nested)?; // 幂等
    let file = tmp.path().join("plain.file");
    fs::write(&file, b"x").map_err(io_error)?;
    let error = safe_dir(&file).expect_err("普通文件不得冒充缓存目录");
    assert!(error.contains("不安全"), "{error}");
    Ok(())
}

#[test]
fn directory_at_builds_three_levels_and_rejects_file_state() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path().join("state").join("updates").join("cache");
    assert_eq!(directory_at(&dir)?, dir);
    assert!(dir.is_dir());
    assert_eq!(directory_at(&dir)?, dir, "重复进入应幂等");

    // 父级不足两层时明确报错（相对单段路径无父子链）。
    assert!(directory_at(Path::new("cache")).is_err());

    // state 位置是普通文件时拒绝（不覆盖文件）。
    let other = tempfile::tempdir().map_err(io_error)?;
    fs::write(other.path().join("state"), b"x").map_err(io_error)?;
    let blocked = other.path().join("state").join("updates").join("cache");
    let error = directory_at(&blocked).expect_err("文件冒充状态目录必须失败");
    assert!(error.contains("不安全"), "{error}");
    Ok(())
}

#[test]
fn cache_key_is_stable_and_scoped_to_install_root() {
    let entry = cache_key(Path::new(r"C:\Tools\JchTools"));
    assert_eq!(entry.len(), 64);
    assert!(entry.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(entry, cache_key(Path::new(r"C:\Tools\JchTools")));
    assert_ne!(entry, cache_key(Path::new(r"D:\Tools\JchTools")));
}

#[test]
fn record_shared_status_roundtrips_and_corrupt_file_reads_as_idle() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    assert_eq!(shared_status(dir), Status::Idle);
    for status in [
        Status::Checking,
        Status::Downloading(10, 20),
        Status::Ready("200.0.0".to_string()),
        Status::Failed("boom".to_string()),
        Status::Current,
        Status::Installing,
    ] {
        record(dir, &status)?;
        assert_eq!(shared_status(dir), status);
    }
    fs::write(dir.join("progress.json"), b"not json").map_err(io_error)?;
    assert_eq!(shared_status(dir), Status::Idle, "损坏进度文件按默认状态读");
    Ok(())
}

#[test]
fn in_progress_preserves_active_transfer_and_reports_checking_otherwise() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    assert_eq!(in_progress(dir), Status::Checking);
    record(dir, &Status::Downloading(1, 2))?;
    assert_eq!(in_progress(dir), Status::Downloading(1, 2));
    record(dir, &Status::Installing)?;
    assert_eq!(in_progress(dir), Status::Installing);
    record(dir, &Status::Ready("200.0.0".to_string()))?;
    assert_eq!(in_progress(dir), Status::Checking);
    record(dir, &Status::Failed("x".to_string()))?;
    assert_eq!(in_progress(dir), Status::Checking);
    Ok(())
}

#[test]
fn observe_returns_current_status_without_touching_package() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    record(tmp.path(), &Status::Current)?;
    assert_eq!(observe(tmp.path())?, Status::Current);
    // 无进度文件、无缓存包：回到 Idle。
    let empty = tempfile::tempdir().map_err(io_error)?;
    assert_eq!(observe(empty.path())?, Status::Idle);
    record(empty.path(), &Status::Failed("bad".to_string()))?;
    assert_eq!(observe(empty.path())?, Status::Failed("bad".to_string()));
    Ok(())
}

#[test]
fn completed_and_failed_installer_receipts_are_consumed_once() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    let id = Uuid::new_v4().simple().to_string();
    let marker = dir.join("installer.attempt");
    fs::write(&marker, &id).map_err(io_error)?;
    let receipt = dir.join(format!("installer-{id}.result"));
    for result in [
        "completed",
        "not_started",
        "policy_rejected",
        "install_root_mismatch",
        "install_directory_denied",
        "maintenance_failed",
        "cli_preparation_failed",
        "program_directory_failed",
        "prepared_but_incomplete",
        "install_incomplete",
        "postinstall_incomplete",
    ] {
        fs::write(&receipt, result).map_err(io_error)?;
        observe_install_receipt(dir);
        assert!(!receipt.exists(), "终态回执未被消费：{result}");
        assert_eq!(fs::read_to_string(&marker).map_err(io_error)?, id);
    }
    Ok(())
}

#[test]
fn progress_replacement_invalidates_display_cache_but_handoff_always_revalidates(
) -> Result<(), String> {
    use std::time::{Duration, UNIX_EPOCH};
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path().join("updates/cache");
    fs::create_dir_all(&dir).map_err(io_error)?;
    let version = "99.0.0";
    let package = transfer::cache_fixture(&dir, version, b"installer");
    let stamp = |offset| {
        OpenOptions::new()
            .write(true)
            .open(dir.join("progress.json"))
            .and_then(|file| file.set_modified(UNIX_EPOCH + Duration::from_secs(offset)))
            .map_err(io_error)
    };
    record(&dir, &Status::Ready(version.into()))?;
    stamp(1000)?;
    let cache = DisplayCache::new(None);
    let observe = || observe_with(&dir, &cache, |_| false);
    assert_eq!(observe()?, Status::Ready(version.into()));
    fs::write(package, b"tampered!").map_err(io_error)?;
    assert_eq!(observe()?, Status::Ready(version.into()));
    assert!(handoff(
        &dir,
        version,
        "current-attempt",
        || panic!("篡改后不可停任务"),
        |_| panic!("篡改后不可启动")
    )
    .expect_err("安装前必须独立复验")
    .contains("SHA-256"));
    record(&dir, &Status::Ready(version.into()))?;
    stamp(2000)?;
    assert!(observe().expect_err("新进度文件触发复验").contains("SHA-256"));
    Ok(())
}

#[test]
fn observe_install_receipt_ignores_malformed_attempt_and_unknown_result() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    // attempt 指针不是 UUID：直接返回，不动任何回执。
    fs::write(dir.join("installer.attempt"), b"not-a-uuid").map_err(io_error)?;
    let receipt = dir.join("installer-0123456789abcdef0123456789abcdef.result");
    fs::write(&receipt, b"completed").map_err(io_error)?;
    observe_install_receipt(dir);
    assert!(receipt.exists());
    // 合法 attempt 但回执内容未知：保留待下次观察（安装器可能仍在写入）。
    let id = Uuid::new_v4().simple().to_string();
    fs::write(dir.join("installer.attempt"), id.as_bytes()).map_err(io_error)?;
    let unknown = dir.join(format!("installer-{id}.result"));
    fs::write(&unknown, b"half-written").map_err(io_error)?;
    observe_install_receipt(dir);
    assert!(unknown.exists(), "未知/半条回执不得消费");
    // attempt 指针缺失：无操作。
    fs::remove_file(dir.join("installer.attempt")).map_err(io_error)?;
    observe_install_receipt(dir);
    assert!(unknown.exists());
    Ok(())
}

#[test]
fn update_progress_persists_and_notification_failure_does_not_discard_ready_installer(
) -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    let version = "99.0.0";
    let cancel = AtomicBool::new(false);
    let actual = run_with(
        dir,
        &cancel,
        |_| false,
        |progress| {
            assert_eq!(shared_status(dir), Status::Checking);
            progress(0, 10);
            assert_eq!(shared_status(dir), Status::Downloading(0, 10));
            progress(10, 10);
            assert_eq!(shared_status(dir), Status::Downloading(10, 10));
            transfer::cache_fixture(dir, version, b"installer");
            Ok(Some(version.into()))
        },
        |notified_dir, notified_version| {
            assert_eq!(notified_dir, dir);
            assert_eq!(notified_version, version);
            assert_eq!(shared_status(dir), Status::Ready(version.into()));
            Err("通知不可用".into())
        },
    )?;
    assert_eq!(actual, Status::Ready(version.into()));
    assert_eq!(observe(dir)?, Status::Ready(version.into()));
    Ok(())
}

#[test]
fn cancelled_failed_and_current_updates_persist_distinct_outcomes() -> Result<(), String> {
    for (cancelled, fetch, expected) in [
        (false, Ok(None), Status::Current),
        (false, Err("索引不可读".into()), Status::Failed("索引不可读".into())),
        (true, Err("索引不可读".into()), Status::Idle),
    ] {
        let tmp = tempfile::tempdir().map_err(io_error)?;
        let dir = tmp.path();
        let cancel = AtomicBool::new(false);
        let actual = run_with(
            dir,
            &cancel,
            |_| false,
            |progress| {
                progress(5, 10);
                cancel.store(cancelled, Ordering::Release);
                fetch
            },
            |_, _| panic!("未就绪的版本不得弹出安装通知"),
        )?;
        assert_eq!(actual, expected);
        assert_eq!(observe(dir)?, expected);
    }
    Ok(())
}

#[test]
fn installer_handoff_records_attempt_only_after_successful_launch() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path().join("updates/cache");
    fs::create_dir_all(&dir).map_err(io_error)?;
    let version = "99.0.0";
    let package = transfer::cache_fixture(&dir, version, b"verified installer");
    let id = Uuid::new_v4().simple().to_string();
    let prepared = std::cell::Cell::new(false);
    let prepare = || {
        assert_eq!(shared_status(&dir), Status::Installing);
        prepared.set(true);
        Ok(())
    };
    let error = handoff(&dir, version, &id, prepare, |_| {
        assert!(prepared.get());
        Err(io::Error::from(io::ErrorKind::PermissionDenied))
    })
    .expect_err("安装器启动失败");
    assert!(error.contains("无法启动安装程序"), "{error}");
    assert_eq!(shared_status(&dir), Status::Ready(version.into()));
    assert!(!dir.join("installer.pid").exists());
    assert!(!dir.join("installer.attempt").exists());

    prepared.set(false);
    handoff(&dir, version, &id, prepare, |command| {
        assert!(prepared.get());
        assert_eq!(Path::new(command.get_program()), package);
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                std::ffi::OsStr::new("/JchUpdate"),
                std::ffi::OsStr::new(&format!("/JchUpdateDiagnostic={id}")),
            ]
        );
        Ok(4178)
    })?;
    assert_eq!(shared_status(&dir), Status::Installing);
    assert_eq!(fs::read_to_string(dir.join("installer.attempt")).map_err(io_error)?, id);
    assert_eq!(fs::read_to_string(dir.join("installer.pid")).map_err(io_error)?, "4178");
    Ok(())
}

#[test]
#[cfg(windows)]
fn recovery_does_not_overwrite_cache_locked_for_installation() -> Result<(), String> {
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path().join("updates/cache");
    fs::create_dir_all(&dir).map_err(io_error)?;
    let version = "99.0.0";
    let package = transfer::cache_fixture(&dir, version, b"installer");
    let holding = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&package)
        .map_err(io_error)?;
    assert!(observe(&dir).expect_err("当前占用，应报告无法验证").contains("无法安全打开"));
    drop(holding);
    assert_eq!(observe(&dir)?, Status::Ready(version.into()));
    Ok(())
}

#[test]
fn handoff_remains_installing_if_attempt_or_pid_cannot_be_persisted() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path().join("updates/cache");
    fs::create_dir_all(dir.join("installer.attempt")).map_err(io_error)?;
    fs::create_dir(dir.join("installer.pid")).map_err(io_error)?;
    transfer::cache_fixture(&dir, "99.0.0", b"installer");
    handoff(&dir, "99.0.0", "attempt", || Ok(()), |_| Ok(4178))?;
    assert_eq!(shared_status(&dir), Status::Installing);
    assert!(dir.join("installer.attempt").is_dir() && dir.join("installer.pid").is_dir());
    Ok(())
}

#[test]
fn manual_check_reports_cache_and_persistence_errors_without_starting_download(
) -> Result<(), String> {
    let inaccessible = manual_check(Err("无法定位状态目录".into()), |_, _| {
        panic!("没有缓存不应开始更新")
    });
    assert_eq!(inaccessible, Status::Failed("无法定位状态目录".into()));

    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    fs::create_dir(dir.join("progress.json")).map_err(io_error)?;
    let failed = manual_check(Ok(dir.to_owned()), |cache, cancel| {
        run_with(cache, cancel, |_| false, |_| panic!("无法保存状态时不可下载"), |_, _| {
            panic!("无可用更新")
        })
    });
    assert!(matches!(failed, Status::Failed(reason) if reason.contains("无法访问更新缓存")));
    assert_eq!(fs::read_dir(dir).map_err(io_error)?.count(), 2, "只保留原目录和更新锁");
    Ok(())
}

#[test]
fn a_running_installer_blocks_a_second_check_and_stale_pid_does_not_hide_ready_installer(
) -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    fs::write(dir.join("installer.pid"), "12345").map_err(io_error)?;
    let version = "99.0.0";
    transfer::cache_fixture(dir, version, b"installer");
    record(dir, &Status::Installing)?;
    let probe = |dir: &Path| installer_running(dir, |pid| pid == 12345);
    let cache = DisplayCache::new(None);

    assert_eq!(observe_with(dir, &cache, probe)?, Status::Installing);
    let status = run_with(
        dir,
        &AtomicBool::new(false),
        probe,
        |_| panic!("正在安装不应下载"),
        |_, _| panic!("正在安装不应重复通知"),
    )?;
    assert_eq!(status, Status::Installing);
    fs::write(dir.join("installer.pid"), "incomplete").map_err(io_error)?;
    let stale = |dir: &Path| installer_running(dir, |_| panic!("不应查询无效 PID"));
    assert_eq!(observe_with(dir, &cache, stale)?, Status::Ready(version.into()));
    Ok(())
}

#[test]
fn numbered_installation_uses_original_cache_only_after_completed_migration() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let root = tmp.path().join("installation");
    let migrated = root.join("JchTools-update-17");
    let state = tmp.path().join("state");
    fs::create_dir_all(&migrated).map_err(io_error)?;
    let original = || cache_path(|| Ok(root.join("app.exe")), || Ok(state.clone()));
    let replacement = || cache_path(|| Ok(migrated.join("app.exe")), || Ok(state.clone()));
    assert_ne!(original()?, replacement()?);
    fs::write(migrated.join("update-installed"), b"").map_err(io_error)?;
    assert_eq!(original()?, replacement()?);
    assert_eq!(
        cache_path(|| Ok(root.join("app.exe")), || Err("状态目录不可读".into())),
        Err("状态目录不可读".into())
    );
    Ok(())
}

#[test]
fn install_entry_uses_a_fresh_receipt_id_and_aborts_if_cache_is_unavailable(
) -> Result<(), String> {
    let blocked = install_with(
        "99.0.0",
        || panic!("缓存不可用时不得停止正在执行的任务"),
        || Err("缓存不可用".into()),
        |_| panic!("缓存不可用时不得启动"),
    );
    assert_eq!(blocked, Err("缓存不可用".into()));

    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path().join("updates/cache");
    fs::create_dir_all(&dir).map_err(io_error)?;
    let package = transfer::cache_fixture(&dir, "99.0.0", b"installer");
    let launch_args = std::cell::RefCell::new(None);
    install_with("99.0.0", || Ok(()), || Ok(dir.clone()), |command| {
        assert_eq!(Path::new(command.get_program()), package);
        *launch_args.borrow_mut() = command.get_args().nth(1).map(std::ffi::OsStr::to_owned);
        Ok(12345)
    })?;
    let id = fs::read_to_string(dir.join("installer.attempt")).map_err(io_error)?;
    assert!(Uuid::parse_str(&id).is_ok());
    let diagnostic = format!("/JchUpdateDiagnostic={id}");
    assert_eq!(launch_args.into_inner().as_deref(), Some(std::ffi::OsStr::new(&diagnostic)));
    Ok(())
}

#[test]
fn completed_download_remains_available_after_temporary_progress_write_failure(
) -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    let progress_path = dir.join("progress.json");
    let result = run_with(
        dir,
        &AtomicBool::new(false),
        |_| false,
        |progress| {
            assert_eq!(shared_status(dir), Status::Checking);
            fs::remove_file(&progress_path).map_err(io_error)?;
            fs::create_dir(&progress_path).map_err(io_error)?;
            progress(5, 10);
            assert!(progress_path.is_dir());
            fs::remove_dir(&progress_path).map_err(io_error)?;
            progress(10, 10);
            assert_eq!(shared_status(dir), Status::Downloading(10, 10));
            transfer::cache_fixture(dir, "99.0.0", b"installer");
            Ok(Some("99.0.0".into()))
        },
        |_, _| Ok(()),
    )?;
    assert_eq!(result, Status::Ready("99.0.0".into()));
    assert_eq!(observe(dir)?, result);
    assert_eq!(fs::read_dir(dir).map_err(io_error)?.count(), 4, "无旧进度临时文件");
    Ok(())
}


