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
    let guard = lock(&dir)?.ok_or("未取得操作锁")?;
    assert!(handoff(&dir, version, &attempt, busy).is_err());
    drop(guard);
    assert!(handoff(&dir, "98.0.0", &attempt, busy).is_err());
    assert_eq!(calls.get(), 0);
    assert_eq!(
        handoff(&dir, version, &attempt, busy),
        Err("有任务尚未完成".into())
    );
    assert_eq!(observe(&dir)?, Status::Ready(version.into()));
    fs::write(package, b"tampering").map_err(io_error)?;
    assert!(handoff(&dir, version, &attempt, busy).is_err());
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
