use super::*;
use super::installation::{launch, settle};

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

#[test]
fn automatic_check_only_offers_a_ready_version_after_unlock_and_before_cancellation() -> Result<(), String> {
    use jchtools_foundation::background_runtime::Status as Runtime;
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    let cancel = AtomicBool::new(false);
    for (result, cancelled, expected, offered) in [
        (Ok(Some("99.0.0".into())), false, Runtime::Ready, Some("99.0.0")),
        (Ok(None), false, Runtime::Ready, None),
        (Err("下载失败".into()), false, Runtime::Failed, None),
        (Ok(Some("99.0.0".into())), true, Runtime::Stopping, None),
    ] {
        let mut changes = Vec::new();
        let version = automatic_with(
            &cancel,
            || {
                let status = run_with(dir, &cancel, |_| false, |_| result);
                cancel.store(cancelled, Ordering::Release);
                status
            },
            |state, reason| {
                assert!(lock(dir).unwrap().is_some(), "不能持锁发布可安装状态");
                changes.push((state, reason));
            },
        );
        let reason = (expected == Runtime::Failed).then_some("无法完成自动更新检查");
        assert_eq!(changes, [(Runtime::Working, None), (expected, reason)]);
        assert_eq!(version.as_deref(), offered);
    }
    Ok(())
}

#[test]
fn failed_check_remains_visible_without_discarding_a_verified_package() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    transfer::cache_fixture(dir, "99.0.0", b"installer");
    let cache = DisplayCache::new(None);
    for failure in ["无法连接正式索引", "更新中心仍在提供旧包"] {
        let result = run_with(dir, &AtomicBool::new(false), |_| false, |_| Err(failure.into()))?;
        assert_eq!(result, Status::Failed(failure.into()));
        let view = observe_with(dir, &cache, |_| false)?;
        assert_eq!(view.status, Status::Failed(failure.into()));
        assert_eq!(view.installable.as_deref(), Some("99.0.0"));
    }
    Ok(())
}

#[test]
fn verified_cross_root_upgrade_keeps_schedule_and_attempt_namespace() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let state = tmp.path();
    let old = state.join("old");
    let new = state.join("new");
    fs::create_dir(&new).map_err(io_error)?;
    let resolve = |exe: &Path| cache_path(|| Ok(exe.to_owned()), || Ok(state.to_owned()));
    let existing = directory_at(&resolve(&old.join("app.exe"))?)?;
    fs::write(existing.join("schedule"), b"last initiation").map_err(io_error)?;
    fs::write(existing.join("installer.attempt"), b"unsettled").map_err(io_error)?;
    let marker = new.join(".jchtools-update-cache-root");
    assert_ne!(resolve(&new.join("app.exe"))?, existing);
    fs::write(&marker, "../old").map_err(io_error)?;
    assert_ne!(resolve(&new.join("app.exe"))?, existing);
    fs::write(&marker, old.to_str().ok_or("测试目录不是 UTF-8")?).map_err(io_error)?;
    let resumed = resolve(&new.join("app.exe"))?;
    assert_eq!(resumed, existing);
    assert_eq!(fs::read(resumed.join("schedule")).map_err(io_error)?, b"last initiation");
    assert_eq!(fs::read(resumed.join("installer.attempt")).map_err(io_error)?, b"unsettled");
    Ok(())
}

#[test]
fn observation_keeps_a_live_install_and_recovers_the_package_after_exit() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    let version = "99.0.0";
    transfer::cache_fixture(dir, version, b"installer");
    launch(dir, version, Uuid::new_v4(), |_| Ok(false), |_, _| Ok(42))?;
    let cache = DisplayCache::new(None);
    let guard = lock(dir)?.ok_or("未取得更新锁")?;
    assert_eq!(
        observe_with(dir, &cache, |_| panic!("不能在其他入口持锁时结算"))?.status,
        Status::Installing
    );
    drop(guard);
    assert_eq!(
        observe_with(dir, &cache, |dir| settle(dir, |_| Ok(true)))?.status,
        Status::Installing
    );
    let view = observe_with(dir, &cache, |dir| settle(dir, |_| Ok(false)))?;
    assert!(!matches!(view.status, Status::Installing));
    assert_eq!(view.installable.as_deref(), Some(version));
    Ok(())
}

#[test]
fn accepted_check_publishes_fresh_progress_before_starting_the_worker() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    record(dir, &Status::Current)?;
    let lock = prepare_at(dir)?.ok_or("未受理检查")?;
    assert_eq!(observe(dir)?.status, Status::Checking);
    assert!(prepare_at(dir)?.is_none(), "另一进程不能重复开始检查");
    let result = run_prepared(dir, lock, &AtomicBool::new(false), |_| false, |_| {
        Err("本次索引不可用".into())
    })?;
    assert_eq!(observe(dir)?.status, result);
    assert!(matches!(result, Status::Failed(_)));
    Ok(())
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
    assert_eq!(observe(dir)?.status, downloading);
    drop(guard);
    assert_eq!(observe(dir)?.status, Status::Idle);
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
    assert_eq!(run_with(&dir, &cancel, |_| false, |_| panic!("另一更新仍占用"))?, Status::Checking);
    drop(guard);
    assert_eq!(run_with(&dir, &cancel, |_| true, |_| panic!("交接尚未确认"))?, Status::Installing);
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

/// P-17：过期通知、并发点击和伪造缓存都不能启动安装器。
#[test]
fn install_revalidates_exact_package_and_serializes_submission() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path().join("updates").join("app");
    fs::create_dir_all(&dir).map_err(io_error)?;
    let version = "99.0.0";
    let package = transfer::cache_fixture(&dir, version, b"installer");
    let refused = || panic!("不能启动非本次已验证的安装包");
    let id = Uuid::new_v4();
    let guard = lock(&dir)?.ok_or("未取得操作锁")?;
    let mut waits = Vec::new();
    assert!(installation::launch_with(
        &dir,
        version,
        id,
        |_| Ok(false),
        |_, _| refused(),
        |delay| waits.push(delay),
    )
    .is_err());
    assert_eq!(waits.len(), 19);
    drop(guard);
    assert!(launch(&dir, "98.0.0", id, |_| Ok(false), |_, _| refused()).is_err());
    fs::write(package, b"tampering").map_err(io_error)?;
    assert!(launch(&dir, version, id, |_| Ok(false), |_, _| refused()).is_err());
    Ok(())
}

/// P-10 / P-17：只接受当前安装器的固定终态，不归因于无关回执或未知内容。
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

    assert!(!settle(dir, |_| Ok(false)));
    assert!(old_receipt.exists());
    assert!(current_receipt.exists());

    // 无法查询进程时不得让另一次点击接管，即使旧向导已写回终态。
    store(dir, "installer.attempt", &serde_json::to_vec(&serde_json::json!({
        "id": current,
        "package": "installer.exe",
    })).map_err(io_error)?)?;
    fs::write(&current_receipt, b"postinstall_incomplete").map_err(io_error)?;
    assert!(settle(dir, |_| Err(io::ErrorKind::PermissionDenied.into())));
    assert!(dir.join("installer.attempt").exists() && current_receipt.exists());
    assert!(settle(dir, |_| Ok(true)));
    // 历史终态照常归档，但不能作为本次安装成功。
    assert!(!settle(dir, |_| Ok(false)));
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
    assert_eq!(observe(tmp.path())?.status, Status::Current);
    // 无进度文件、无缓存包：回到 Idle。
    let empty = tempfile::tempdir().map_err(io_error)?;
    assert_eq!(observe(empty.path())?.status, Status::Idle);
    record(empty.path(), &Status::Failed("bad".to_string()))?;
    assert_eq!(observe(empty.path())?.status, Status::Failed("bad".to_string()));
    Ok(())
}

#[test]
fn installer_receipts_reopen_the_ready_package_without_claiming_success() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    let version = "99.0.0";
    let package = transfer::cache_fixture(dir, version, b"verified installer");
    for result in [
        "cancelled", "closed", "disk_full", "maintenance_failed", "not_started",
        "policy_rejected", "install_root_mismatch", "install_directory_denied",
        "cli_preparation_failed", "program_directory_failed", "prepared_but_incomplete",
        "install_incomplete", "postinstall_incomplete",
    ] {
        let id = Uuid::new_v4();
        launch(dir, version, id, |_| Ok(false), |_, _| Ok(42))?;
        let receipt = dir.join(format!("installer-{}.result", id.simple()));
        fs::write(&receipt, result).map_err(io_error)?;
        let (active, events) = capture_events(|| settle(dir, |_| Ok(false)));
        assert!(!active && !receipt.exists());
        let archived = dir.join(format!("installer-{}.outcome", id.simple()));
        assert_eq!(fs::read_to_string(archived).map_err(io_error)?, result);
        assert!(events.iter().all(|event| !event.contains("result=completed")));
        assert_eq!(observe(dir)?.installable.as_deref(), Some(version));
        assert_eq!(fs::read(&package).map_err(io_error)?, b"verified installer");
    }
    Ok(())
}

#[test]
fn corrupt_display_result_is_reused_only_for_unchanged_package_metadata() -> Result<(), String> {
    use std::time::{Duration, UNIX_EPOCH};
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    let version = "99.0.0";
    let package = transfer::cache_fixture(dir, version, b"installer");
    let stamp = |seconds| {
        OpenOptions::new()
            .write(true)
            .open(&package)
            .and_then(|file| file.set_modified(UNIX_EPOCH + Duration::from_secs(seconds)))
            .map_err(io_error)
    };
    let cache = DisplayCache::new(None);
    fs::write(&package, b"tampered!").map_err(io_error)?;
    stamp(1000)?;
    let error = display_package(dir, &cache, false).expect_err("拒绝损坏的缓存包");
    assert!(error.contains("SHA-256"));
    // 保持显示用元数据不变：若页面重复散列，会提前读到修复后的内容。
    fs::write(&package, b"installer").map_err(io_error)?;
    stamp(1000)?;
    record(dir, &Status::Checking)?;
    assert_eq!(display_package(dir, &cache, true), Err(error.clone()));
    assert_eq!(display_package(dir, &cache, false), Err(error));
    assert!(
        transfer::verified(dir, version).is_ok(),
        "安装不复用页面结论"
    );
    stamp(2000)?;
    assert_eq!(
        display_package(dir, &cache, false)?.as_deref(),
        Some(version)
    );
    Ok(())
}

#[test]
fn progress_replacement_invalidates_display_cache_but_launch_always_revalidates(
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
    assert_eq!(observe()?.installable.as_deref(), Some(version));
    fs::write(package, b"tampered!").map_err(io_error)?;
    assert_eq!(observe()?.installable.as_deref(), Some(version));
    assert!(launch(
        &dir,
        version,
        Uuid::new_v4(),
        |_| Ok(false),
        |_, _| panic!("篡改后不可启动安装器"),
    )
    .expect_err("安装前必须独立复验")
    .contains("SHA-256"));
    record(&dir, &Status::Ready(version.into()))?;
    stamp(2000)?;
    assert!(observe().expect_err("新进度文件触发复验").contains("SHA-256"));
    Ok(())
}

#[test]
fn ready_result_releases_install_lock_without_spending_prompt_or_legacy_ticket() -> Result<(), String> {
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
    )?;
    assert_eq!(actual, Status::Ready(version.into()));
    assert_eq!(shared_status(dir), actual);
    assert_eq!(observe(dir)?.status, actual);
    assert!(!dir.join("notification").exists());
    assert!(!notification::shown_at(dir, version)?);
    launch(dir, version, Uuid::new_v4(), |_| Ok(false), |_, _| Ok(42))?;
    assert_eq!(shared_status(dir), Status::Installing);
    Ok(())
}

#[test]
fn progress_write_failure_does_not_discard_the_final_check_result() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    let path = dir.join("progress.json");
    let (result, events) = capture_events(|| {
        run_with(dir, &AtomicBool::new(false), |_| false, |progress| {
            fs::remove_file(&path).map_err(io_error)?;
            fs::create_dir(&path).map_err(io_error)?;
            progress(1, 2);
            fs::remove_dir(&path).map_err(io_error)?;
            Ok(None)
        })
    });
    assert_eq!(result?, Status::Current);
    assert_eq!(observe(dir)?, Status::Current.into());
    assert!(events.iter().any(|event| event.contains("event=update_progress_failed")));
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
        )?;
        assert_eq!(actual, expected);
        assert_eq!(observe(dir)?, expected.into());
    }
    Ok(())
}

#[test]
fn interrupted_or_zero_exit_without_a_receipt_does_not_claim_success_or_replay() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    let version = "99.0.0";
    let package = transfer::cache_fixture(dir, version, b"verified installer");
    let id = Uuid::new_v4();
    launch(dir, version, id, |_| Ok(false), |path, args| {
        assert_eq!(path, package.as_path());
        let diagnostic = format!("/JchUpdateDiagnostic={}", id.simple());
        assert_eq!(args, ["/JchUpdate", diagnostic.as_str()]);
        Ok(42)
    })?;
    let stale = dir.join(format!("installer-{}.result", Uuid::new_v4().simple()));
    fs::write(&stale, b"completed").map_err(io_error)?;
    let (active, events) = capture_events(|| settle(dir, |_| Ok(false)));
    assert!(!active);
    assert!(events.iter().any(|event| event.contains("event=update_installer_unconfirmed")
        && event.contains("reason=no_terminal_receipt")));
    assert!(events.iter().all(|event| !event.contains("result=completed")));
    assert!(stale.is_file());
    assert_eq!(observe(dir)?, Status::Ready(version.into()).into());
    assert!(package.is_file());
    assert!(!dir.join("installer.attempt").exists());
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
    assert_eq!(observe(&dir)?, Status::Ready(version.into()).into());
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
        run_with(cache, cancel, |_| false, |_| panic!("无法保存状态时不可下载"))
    });
    assert!(matches!(failed, Status::Failed(reason) if reason.contains("无法访问更新缓存")));
    assert_eq!(fs::read_dir(dir).map_err(io_error)?.count(), 2, "只保留原目录和更新锁");
    Ok(())
}

#[test]
fn a_live_installer_blocks_duplicate_clicks_and_downloads_even_with_a_receipt() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    let id = Uuid::new_v4();
    let version = "99.0.0";
    let package = transfer::cache_fixture(dir, version, b"installer");
    launch(dir, version, id, |_| Ok(false), |_, _| Ok(42))?;
    let running = |path: &Path| {
        assert_eq!(path, package.as_path());
        Ok(true)
    };
    let receipt = dir.join(format!("installer-{}.result", id.simple()));
    fs::write(&receipt, "cancelled").map_err(io_error)?;
    let status = run_with(dir, &AtomicBool::new(false), |dir| settle(dir, running),
        |_| panic!("正在安装不应下载"))?;
    assert_eq!(status, Status::Installing);
    assert!(launch(dir, version, Uuid::new_v4(), running, |_, _| {
        panic!("原安装器未退出，不得启动第二个")
    }).is_err());
    assert!(receipt.is_file(), "退出前不结算终态");
    assert!(!settle(dir, |_| Ok(false)));
    assert_eq!(observe(dir)?, Status::Ready(version.into()).into());
    Ok(())
}

#[test]
fn a_stale_attempt_and_process_inspection_error_cannot_block_a_verified_install() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    let version = "99.0.0";
    let expected = transfer::cache_fixture(dir, version, b"verified installer");
    launch(dir, version, Uuid::new_v4(), |_| Ok(false), |_, _| Ok(41))?;
    let next = Uuid::new_v4();
    let mut opened = None;
    launch(dir, version, next, |_| Err(io::Error::from_raw_os_error(2)), |package, args| {
        assert_eq!(package, expected);
        assert_eq!(args[0], "/JchUpdate");
        opened = Some(args[1].to_owned());
        Ok(42)
    })?;
    assert_eq!(opened, Some(format!("/JchUpdateDiagnostic={}", next.simple())));
    assert!(settle(dir, |_| Ok(true)));
    Ok(())
}

#[test]
fn legacy_attempt_uses_its_original_package_and_does_not_require_a_release_receipt() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    let version = "99.0.0";
    let package = transfer::cache_fixture(dir, version, b"legacy installer");
    let id = Uuid::new_v4().simple().to_string();
    let lease = dir.join(format!("handoff-{id}"));
    fs::create_dir(&lease).map_err(io_error)?;
    store(&lease, "intent.json", &serde_json::to_vec(&serde_json::json!({
        "installer": package,
    })).map_err(io_error)?)?;
    store(&lease, "accepted", b"42")?;
    store(dir, "installer.attempt", id.as_bytes())?;
    record(dir, &Status::Installing)?;

    assert!(settle(dir, |path| {
        assert_eq!(path, package.as_path());
        Ok(true)
    }));
    store(dir, &format!("installer-{id}.result"), b"maintenance_failed")?;
    assert!(!settle(dir, |_| Ok(false)));
    assert_eq!(observe(dir)?, Status::Ready(version.into()).into());
    assert!(dir.join(format!("installer-{id}.outcome")).is_file());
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
    )?;
    assert_eq!(result, Status::Ready("99.0.0".into()));
    assert_eq!(observe(dir)?, result.into());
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

    assert!(!settle(dir, |_| Ok(false)));
    assert_eq!(
        fs::read(&receipt).map_err(io_error)?,
        b"completed",
        "终态回执不得因落位失败而丢失"
    );
    assert!(outcome.is_dir(), "被占用的落位路径不得被删除");

    fs::remove_dir(&outcome).map_err(io_error)?;
    let (active, events) = capture_events(|| settle(dir, |_| Ok(false)));
    assert!(!active);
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

    let (active, repeated) = capture_events(|| settle(dir, |_| Ok(false)));
    assert!(!active);
    assert!(repeated.is_empty(), "同一终态不得被重复消费或重复记录：{repeated:?}");
    Ok(())
}

/// 启动失败不写安装器回执，不重试，诊断记录原因和保留包的处置。
#[test]
fn spawn_failure_leaves_the_verified_package_available() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    let version = "99.0.0";
    transfer::cache_fixture(dir, version, b"verified installer");
    let id = Uuid::new_v4();
    let (outcome, events) = capture_events(|| {
        launch(dir, version, id, |_| Ok(false), |_, _| {
            Err(io::Error::other("启动被系统阻止"))
        })
    });
    assert!(outcome.is_err());
    assert!(!dir.join(format!("installer-{}.outcome", id.simple())).exists());
    assert_eq!(observe(dir)?, Status::Ready(version.into()).into());
    assert!(
        events.iter().any(|event| event.contains("event=update_installer_not_started")
            && event.contains("disposition=retain_package")
            && event.contains("启动被系统阻止")),
        "诊断事件必须还原启动失败原因和处置：{events:?}"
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



#[test]
fn yield_to_install_leaves_update_idle_instead_of_failed() -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(io_error)?;
    let dir = tmp.path();
    let cancel = AtomicBool::new(false);
    let status = run_with(dir, &cancel, |_| false, |_| Err(INSTALL_YIELD.into()))?;
    assert_eq!(status, Status::Idle);
    assert_eq!(shared_status(dir), Status::Idle);
    Ok(())
}
