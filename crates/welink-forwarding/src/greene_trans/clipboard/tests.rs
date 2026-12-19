#![allow(clippy::unwrap_used)]

use super::*;
use crate::greene_trans::tests::compile_fixture;
use tempfile::tempdir;

fn fixture_lease(root: &Path) -> String {
    format!(
        r"Local\JchTools-test-red-clipboard-{}",
        root.file_name().unwrap().to_string_lossy()
    )
}

#[test]
fn missing_managed_approval_blocks_before_client_discovery() {
    let temp = tempdir().unwrap();
    let state = temp.path().join("state");
    let result = ClipboardTransfer::configure_guarded(
        &state,
        &fixture_lease(temp.path()),
        || None,
        || panic!("must not discover or launch a realtest client without managed approval"),
        false,
    );
    assert_eq!(result.err().as_deref(), Some(POLICY_ERROR));
    assert!(!state.exists());
}

#[test]
fn fixed_name_overwrites_only_on_confirmed_current_attempt_and_pending_survives_restart() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let state = root.join("state");
    let programs = root.join("Program Files");
    let appdata = root.join("AppData");
    let destination = root.join("fixture destination");
    let first = root.join("source one").join(CLIPBOARD_ZIP);
    let second = root.join("source two").join(CLIPBOARD_ZIP);
    for directory in [
        programs.join("GreeneTransClient"),
        appdata.join("GreeneTrans"),
        destination.clone(),
        first.parent().unwrap().into(),
        second.parent().unwrap().into(),
    ] {
        fs::create_dir_all(directory).unwrap();
    }
    fs::copy(
        compile_fixture(root),
        programs.join("GreeneTransClient/GreeneTransClientTool.exe"),
    )
    .unwrap();
    fs::write(&first, b"first payload").unwrap();
    fs::write(&second, b"second payload").unwrap();
    let log = appdata.join("GreeneTrans/log.txt");
    fs::write(
        &log,
        format!("STOR {CLIPBOARD_ZIP}\r\n226 Transfer complete.\r\n"),
    )
    .unwrap();
    let lease_name = fixture_lease(root);
    let configure = |generation| {
        ClipboardTransfer::configure_with(
            &state,
            &lease_name,
            || generation,
            || Transfer::in_folders(&programs, &appdata, Some(&appdata)),
        )
    };
    let await_fixture = |transfer: &ClipboardTransfer, zip: &Path, generation, mode: &str| {
        transfer.upload_with(
            zip,
            || generation,
            timeouts(),
            |command| {
                command
                    .env("APPDATA", &appdata)
                    .env("fixture_clipboard", "1")
                    .env("fixture_destination", &destination)
                    .env("fixture_outcome", mode)
                    .spawn()
            },
        )
    };
    // RCB-01：普通工具没有本机授权策略时仍可启动并调用现有客户端。
    let transfer = configure(None).unwrap();
    assert!(configure(None).is_err()); // An overlapping publisher cannot start.
    for name in ["other.zip", "Jchtools_red_clipboard_v1.zip"] {
        let result = transfer.upload_with(&root.join(name), || None, timeouts(), no_spawn);
        assert_eq!(result, Err(ClipboardFailure::NotStarted(NAME_ERROR.into())));
    }
    let cancelled = transfer.upload_with(
        &first,
        || None,
        timeouts(),
        |_| Err(io::ErrorKind::Interrupted.into()),
    );
    assert!(matches!(cancelled, Err(ClipboardFailure::NotStarted(_))));

    let original_log = fs::read(&log).unwrap();
    fs::write(&log, b"STOR other.zip\r\n150 Opening data connection.\r\n").unwrap();
    let concurrent = transfer.upload_with(&first, || None, timeouts(), no_spawn);
    assert!(matches!(concurrent, Err(ClipboardFailure::NotStarted(_))));
    fs::write(&log, &original_log).unwrap();
    assert_eq!(await_fixture(&transfer, &first, None, "ok"), Ok(()));
    let installed = destination.join(CLIPBOARD_ZIP);
    assert_eq!(fs::read(&installed).unwrap(), b"first payload");
    let rejected = await_fixture(&transfer, &second, None, "reject");
    assert_eq!(
        rejected,
        Err(ClipboardFailure::Rejected(
            "GreeneTrans 服务端拒绝本次固定包名上传（FTP 550）".into()
        ))
    );
    assert_eq!(fs::read(&installed).unwrap(), b"first payload");
    assert_eq!(await_fixture(&transfer, &second, None, "ok"), Ok(()));
    assert_eq!(fs::read(&installed).unwrap(), b"second payload");
    assert_eq!(fs::read_dir(&destination).unwrap().count(), 1);

    // The fixture adds only a late 226. Neither that reply nor either old
    // same-name STOR/226 pair can confirm the current subprocess.
    let late = await_fixture(&transfer, &first, None, "late");
    assert!(matches!(late, Err(ClipboardFailure::Unconfirmed(_))));
    assert_eq!(fs::read(&installed).unwrap(), b"second payload");
    for generation in [None, Some(1)] {
        let blocked = transfer.upload_with(&first, || generation, timeouts(), no_spawn);
        assert_eq!(
            blocked,
            Err(ClipboardFailure::Unconfirmed(PENDING_ERROR.into()))
        );
    }
    assert_eq!(
        fs::read(state.join(PENDING_FILE)).unwrap(),
        1u32.to_le_bytes()
    );
    drop(transfer);
    assert_eq!(configure(None).err().as_deref(), Some(PENDING_ERROR));
    assert_eq!(configure(Some(1)).err().as_deref(), Some(PENDING_ERROR));
    // Test-only managed advancement represents an administrator verifying
    // terminal completion and advancing the approval, not an automatic retry.
    let transfer = configure(Some(2)).unwrap();
    assert_eq!(await_fixture(&transfer, &first, Some(2), "ok"), Ok(()));
    assert_eq!(fs::read(&installed).unwrap(), b"first payload");
    let interleaved = await_fixture(&transfer, &second, Some(2), "interleaved");
    assert!(matches!(interleaved, Err(ClipboardFailure::Unconfirmed(_))));
    let blocked = transfer.upload_with(&second, || Some(2), timeouts(), no_spawn);
    assert_eq!(
        blocked,
        Err(ClipboardFailure::Unconfirmed(PENDING_ERROR.into()))
    );
    drop(transfer);
    // 即使刚看到同名的新 STOR，一条没有对应数据连接的迟到 226 也不能确认。
    fs::write(&log, original_log).unwrap();
    let transfer = configure(Some(3)).unwrap();
    let late = await_fixture(&transfer, &second, Some(3), "late_after_stor");
    assert!(matches!(late, Err(ClipboardFailure::Unconfirmed(_))));
    assert_eq!(fs::read(&installed).unwrap(), b"first payload");
}

fn timeouts() -> (Duration, Duration) {
    (Duration::from_secs(1), Duration::from_millis(100))
}

fn no_spawn(_: &mut Command) -> io::Result<Child> {
    panic!("must not spawn")
}
