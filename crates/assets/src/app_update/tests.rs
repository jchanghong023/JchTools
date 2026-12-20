use super::*;
use super::installation::{handoff, InstallFailure};

#[derive(Clone)]
struct CaptureEvents(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

struct EventFields<'a>(&'a mut String);

impl tracing::field::Visit for EventFields<'_> {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        use std::fmt::Write as _;
        let _ = write!(self.0, " {}={}", field.name(), value);
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write as _;
        let _ = write!(self.0, " {}={:?}", field.name(), value);
    }
}

impl tracing::Subscriber for CaptureEvents {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut line = String::new();
        event.record(&mut EventFields(&mut line));
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(line.trim_start().to_owned());
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

/// 捕获当前线程的诊断事件，用注入的替身驱动器还原操作结果。
pub(super) fn capture_events<T>(action: impl FnOnce() -> T) -> (T, Vec<String>) {
    let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let dispatch = tracing::Dispatch::new(CaptureEvents(captured.clone()));
    let outcome = tracing::dispatcher::with_default(&dispatch, action);
    let events = captured
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    (outcome, events)
}

/// 安装交接和接单暂停是进程级状态；触及它们的用例串行执行。
pub(super) fn native_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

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

#[test]
fn reclaim_waits_for_updates_and_retains_schedule_receipts_and_other_installations() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let state = tmp.path();
    let root = state.join("install");
    let replacement = root.join("JchTools-update-42");
    fs::create_dir_all(&replacement).map_err(io_error)?;
    fs::write(replacement.join("update-installed"), b"").map_err(io_error)?;
    let old = cache_path(|| Ok(root.join("app.exe")), || Ok(state.to_path_buf()))?;
    let dir = directory_at(&cache_path(
        || Ok(replacement.join("app.exe")),
        || Ok(state.to_path_buf()),
    )?)?;
    assert_eq!(old, dir, "编号版必须继续使用原安装的去重状态和回执");
    let other = directory_at(&cache_path(
        || Ok(state.join("other/app.exe")),
        || Ok(state.to_path_buf()),
    )?)?;
    let protected = [
        ("logs/background.log", "diagnostic"),
        ("assets/xberg/ffmpeg/avcodec-63.dll", "reusable media"),
        ("data/work/result.md", "work product"),
    ];
    for (path, data) in protected {
        let path = state.join(path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(io_error)?;
        }
        fs::write(path, data).map_err(io_error)?;
    }
    let version = jchtools_foundation::APP_VERSION;
    let other_package = transfer::cache_fixture(&other, version, b"other installer");
    let stale_package = transfer::cache_fixture(&dir, version, b"installed version");
    let future_package = transfer::cache_fixture(&dir, "999.0.0", b"future installer");
    for (name, contents) in [
        ("schedule", "last-automatic-date"),
        ("installer.attempt", "pending attempt"),
        ("installer-51d0f89a45984a999b8913434aa29ae4.result", "partial receipt"),
        ("installer.part", "interrupted download"),
        ("stable-index.part", "interrupted index"),
        ("unowned.exe", "user output"),
        ("installer-0.0.0-not-a-digest.exe", "unknown file"),
    ] {
        fs::write(dir.join(name), contents).map_err(io_error)?;
    }
    #[cfg(windows)]
    let occupied_file = {
        use std::os::windows::fs::OpenOptionsExt;
        let occupied = dir.join(format!("installer-0.0.0-{}.exe", "f".repeat(64)));
        fs::write(&occupied, b"opened").map_err(io_error)?;
        let file = OpenOptions::new().read(true).share_mode(3).open(&occupied).map_err(io_error)?;
        (occupied, file)
    };

    let cancel = AtomicBool::new(false);
    let guard = lock(&dir)?.ok_or("未取得下载锁")?;
    assert_eq!(run_with(&dir, &cancel, |_| false, |_| panic!("另一更新仍占用"), |_, _| Ok(()))?, Status::Checking);
    drop(guard);
    assert_eq!(run_with(&dir, &cancel, |_| true, |_| panic!("交接尚未确认"), |_, _| Ok(()))?, Status::Installing);
    assert!(stale_package.exists());
    assert!(dir.join("installer.part").exists());

    run_with(
        &dir,
        &cancel,
        |_| false,
        |_| {
            assert!(!stale_package.exists());
            assert!(!dir.join("installer.part").exists());
            assert!(!dir.join("stable-index.part").exists());
            Ok(None)
        },
        |_, _| Ok(()),
    )?;
    #[cfg(windows)]
    assert_eq!(fs::read(occupied_file.0).map_err(io_error)?, b"opened");
    assert_eq!(transfer::ready(&dir)?.as_deref(), Some("999.0.0"));
    assert!(future_package.is_file());
    assert!(other_package.is_file());
    for (path, contents) in protected {
        assert_eq!(fs::read_to_string(state.join(path)).map_err(io_error)?, contents);
    }
    for (name, contents) in [
        ("schedule", "last-automatic-date"),
        ("installer.attempt", "pending attempt"),
        ("installer-51d0f89a45984a999b8913434aa29ae4.result", "partial receipt"),
        ("unowned.exe", "user output"),
        ("installer-0.0.0-not-a-digest.exe", "unknown file"),
    ] {
        assert_eq!(fs::read_to_string(dir.join(name)).map_err(io_error)?, contents);
    }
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
    let attempt = Uuid::new_v4().simple().to_string();
    let guard = lock(&dir)?.ok_or("未取得操作锁")?;
    assert!(handoff(&dir, version, &attempt, |_| -> Result<(), InstallFailure> { panic!("操作锁忙时不可停任务") }).is_err());
    drop(guard);
    assert!(handoff(&dir, "98.0.0", &attempt, |_| -> Result<(), InstallFailure> { panic!("旧通知不可停任务") }).is_err());
    assert_eq!(calls.get(), 0);
    assert_eq!(
        handoff(&dir, version, &attempt, |_| -> Result<(), InstallFailure> {
            calls.set(calls.get() + 1);
            Err(InstallFailure::NotStarted("有任务尚未完成".into()))
        }),
        Err("有任务尚未完成".into())
    );
    assert_eq!(observe(&dir)?, Status::Ready(version.into()));
    fs::write(package, b"tampering").map_err(io_error)?;
    assert!(handoff(&dir, version, &attempt, |_| -> Result<(), InstallFailure> { panic!("损坏的包不可停任务") }).is_err());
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
    let entry = cache_key(Path::new(r"C:\Tools\JchTools"), "stable");
    assert_eq!(entry.len(), 64);
    assert!(entry.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(entry, cache_key(Path::new(r"C:\Tools\JchTools"), "stable"));
    assert_ne!(entry, cache_key(Path::new(r"D:\Tools\JchTools"), "stable"));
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
        |_| -> Result<(), InstallFailure> { panic!("篡改后不可停任务或启动安装器") }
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
            assert_eq!(observe(dir)?, Status::Checking, "锁释放前不允许立即安装");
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
fn installer_handoff_cannot_retry_unknown_and_preserves_a_verified_package_after_spawn_failure() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    let version = "99.0.0";
    transfer::cache_fixture(dir, version, b"verified installer");
    let id = Uuid::new_v4().simple().to_string();
    let failure = handoff(dir, version, &id, |attempt| -> Result<(), InstallFailure> {
        attempt.record_launch_intent()?;
        Err(InstallFailure::NotStarted("无法启动安装程序".into()))
    });
    assert_eq!(failure, Err("无法启动安装程序".into()));
    assert_eq!(observe(dir)?, Status::Ready(version.into()));

    let id = Uuid::new_v4().simple().to_string();
    let unknown = handoff(dir, version, &id, |attempt| -> Result<(), InstallFailure> {
        attempt.record_launch_intent()?;
        Err(InstallFailure::Unknown("启动结果未知".into()))
    });
    assert_eq!(unknown, Err("启动结果未知".into()));
    assert_eq!(observe(dir)?, Status::Installing);
    assert!(handoff(dir, version, "later-attempt", |_| -> Result<(), InstallFailure> { panic!("未确认结果不能重复安装") }).is_err());
    store(dir, &format!("installer-{id}.result"), b"maintenance_failed")?;
    assert_eq!(observe(dir)?, Status::Ready(version.into()));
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
fn an_unreadable_existing_install_attempt_refuses_a_second_launch() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    fs::create_dir(dir.join("installer.attempt")).map_err(io_error)?;
    transfer::cache_fixture(dir, "99.0.0", b"installer");
    let result = handoff(dir, "99.0.0", "attempt", |_| -> Result<(), InstallFailure> {
        panic!("不能覆盖无法核实的旧安装交接");
    });
    assert!(result.expect_err("旧尝试必须得到终态才允许再次启动").contains("上次安装"));
    assert_eq!(observe(dir)?, Status::Ready("99.0.0".into()));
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
fn accepted_receipt_and_terminal_result_do_not_permit_retry_until_the_gate_releases() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    let id = Uuid::new_v4().simple().to_string();
    let lease = dir.join(format!("handoff-{id}"));
    fs::create_dir(&lease).map_err(io_error)?;
    store(&lease, "accepted", b"72")?;
    store(dir, "installer.attempt", id.as_bytes())?;
    store(dir, &format!("installer-{id}.result"), b"maintenance_failed")?;
    let version = "99.0.0";
    transfer::cache_fixture(dir, version, b"installer");
    record(dir, &Status::Installing)?;
    assert_eq!(observe(dir)?, Status::Installing);

    let status = run_with(dir, &AtomicBool::new(false), installing,
        |_| panic!("正在安装不应下载"), |_, _| panic!("正在安装不应重复通知"))?;
    assert_eq!(status, Status::Installing);
    store(&lease, "released", b"73")?;
    assert_eq!(observe(dir)?, Status::Installing);
    store(&lease, "released", b"72")?;
    assert_eq!(observe(dir)?, Status::Ready(version.into()));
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
    let other = tmp.path().join("another-installation");
    assert!(cache_path(|| Ok(PathBuf::from("JchTools.exe")), || panic!("不得查询工作目录下的另一安装")).is_err());
    assert_ne!(cache_key(&root, "stable"), cache_key(&other, "stable"));
    assert_ne!(cache_key(&root, "stable"), cache_key(&root, "snapshot"));
    assert_eq!(cache_key(&root, "stable"), cache_key(&migrated, "stable"));
    assert_eq!(
        cache_path(|| Ok(root.join("app.exe")), || Err("状态目录不可读".into())),
        Err("状态目录不可读".into())
    );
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

/// 终态回执落位被占用时不得丢失；落位后诊断事件可还原操作编号与终态。
#[test]
fn blocked_outcome_keeps_receipt_and_records_terminal_result_once() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    let id = Uuid::new_v4().simple().to_string();
    store(dir, "installer.attempt", id.as_bytes())?;
    let receipt = dir.join(format!("installer-{id}.result"));
    let outcome = dir.join(format!("installer-{id}.outcome"));
    fs::write(&receipt, b"completed").map_err(io_error)?;
    fs::create_dir(&outcome).map_err(io_error)?;

    observe_install_receipt(dir);
    assert_eq!(
        fs::read(&receipt).map_err(io_error)?,
        b"completed",
        "终态回执不得因落位失败而丢失"
    );
    assert!(outcome.is_dir(), "被占用的落位路径不得被删除");

    fs::remove_dir(&outcome).map_err(io_error)?;
    let ((), events) = capture_events(|| observe_install_receipt(dir));
    assert!(!receipt.exists());
    assert_eq!(
        fs::read(dir.join(format!("installer-{id}.outcome"))).map_err(io_error)?,
        b"completed"
    );
    assert!(
        events.iter().any(|event| event.contains("event=update_installer_outcome")
            && event.contains(id.as_str())
            && event.contains("result=completed")),
        "诊断事件必须还原终态结果：{events:?}"
    );

    let ((), repeated) = capture_events(|| observe_install_receipt(dir));
    assert!(repeated.is_empty(), "同一终态不得被重复消费或重复记录：{repeated:?}");
    Ok(())
}

/// 安装交接在启动意图之后失败时留下可核实终态，诊断事件可还原失败操作与阶段。
#[test]
fn failed_handoff_logs_operation_and_retains_not_started_receipt() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    let version = "99.0.0";
    transfer::cache_fixture(dir, version, b"verified installer");
    let id = Uuid::new_v4().simple().to_string();
    let (outcome, events) = capture_events(|| {
        handoff(dir, version, &id, |attempt| -> Result<(), InstallFailure> {
            attempt.record_launch_intent()?;
            Err(InstallFailure::NotStarted("启动器被安全策略阻止".into()))
        })
    });
    assert_eq!(outcome, Err("启动器被安全策略阻止".into()));
    assert_eq!(
        fs::read(dir.join(format!("installer-{id}.outcome"))).map_err(io_error)?,
        b"not_started"
    );
    assert_eq!(observe(dir)?, Status::Ready(version.into()));
    assert!(
        events.iter().any(|event| event.contains("event=app_update_failed")
            && event.contains("operation=install")
            && event.contains("stage=not_started")
            && event.contains("启动器被安全策略阻止")),
        "诊断事件必须还原失败操作、阶段与原因：{events:?}"
    );
    Ok(())
}

/// 原件保护：更新目录被普通文件冒充时，pin 拒绝锁定。
#[cfg(windows)]
#[test]
fn pin_rejects_regular_file_standing_in_for_cache_directory() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let file = tmp.path().join("plain.file");
    fs::write(&file, b"x").map_err(io_error)?;
    let error = pin(&file).expect_err("普通文件不得固定为缓存目录");
    assert!(error.contains("已被替换"), "{error}");
    let _held = pin(tmp.path())?;
    Ok(())
}

/// 清理不存在的更新目录时只记录失败，不创建目录或触碰其它路径。
#[test]
fn reclaim_ignores_missing_update_directory_without_creating_it() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let missing = tmp.path().join("absent-updates");
    transfer::reclaim(&missing);
    assert!(!missing.exists(), "清理不得创建不存在的更新目录");
    Ok(())
}


