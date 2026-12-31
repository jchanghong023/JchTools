#![allow(clippy::unwrap_used)]

use super::*;
use crate::greene_trans::tests::FakeChild;
use tempfile::tempdir;

fn fixture_lease(root: &Path) -> String {
    format!(
        r"Local\JchTools-test-red-clipboard-{}",
        root.file_name().unwrap().to_string_lossy()
    )
}

fn timeouts() -> (Duration, Duration) {
    (Duration::from_secs(1), Duration::from_secs(2))
}

fn no_spawn(_: &mut Command) -> io::Result<FakeChild> {
    panic!("must not spawn")
}

fn interrupted(_: &mut Command) -> io::Result<FakeChild> {
    Err(io::ErrorKind::Interrupted.into())
}

fn append(path: &Path, contents: &str) {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap()
        .write_all(contents.as_bytes())
        .unwrap();
}

/// Runs one attempt whose fake client appends `lines` to the log when
/// "launched" and then exits with `code`.
fn attempt(
    transfer: &ClipboardTransfer,
    zip: &Path,
    generation: Option<u32>,
    log: &Path,
    lines: String,
    code: u32,
) -> Result<(), ClipboardFailure> {
    let (child, _stopped) = FakeChild::exiting(code);
    let log = log.to_path_buf();
    transfer.upload_with(
        zip,
        || generation,
        timeouts(),
        move |_| {
            append(&log, &lines);
            Ok(child)
        },
    )
}

#[test]
fn configure_reports_busy_lease_discover_failure_and_bad_state() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let state = root.join("state");

    let held = Lease::named(&fixture_lease(root)).unwrap().unwrap();
    let busy = ClipboardTransfer::configure_with(
        &state,
        &fixture_lease(root),
        || None,
        || panic!("must not discover while the lease is busy"),
    );
    assert_eq!(
        busy.err().as_deref(),
        Some("本机已有红区粘贴板发布者，请停止后再启动")
    );
    drop(held);

    let undiscovered = ClipboardTransfer::configure_with(
        &state,
        &fixture_lease(root),
        || None,
        || Err(crate::Cause::TransferInstall.failure("synthetic discover failure")),
    );
    assert_eq!(
        undiscovered.err().as_deref(),
        Some("synthetic discover failure")
    );

    let broken_state = root.join("broken");
    fs::create_dir_all(broken_state.join(PENDING_FILE)).unwrap();
    let broken = ClipboardTransfer::configure_with(
        &broken_state,
        &fixture_lease(root),
        || None,
        || panic!("must not discover with a corrupt pending marker"),
    );
    assert_eq!(broken.err().as_deref(), Some(STATE_ERROR));
}

#[test]
fn fixed_name_confirms_only_current_attempt_and_pending_survives_restart() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let state = root.join("state");
    let programs = root.join("Program Files");
    let appdata = root.join("AppData");
    let first = root.join("source one").join(CLIPBOARD_ZIP);
    let second = root.join("source two").join(CLIPBOARD_ZIP);
    for directory in [
        programs.join("GreeneTransClient"),
        appdata.join("GreeneTrans"),
        first.parent().unwrap().into(),
        second.parent().unwrap().into(),
    ] {
        fs::create_dir_all(directory).unwrap();
    }
    fs::write(
        programs.join("GreeneTransClient/GreeneTransClientTool.exe"),
        b"fake tool",
    )
    .unwrap();
    fs::write(&first, b"first payload").unwrap();
    fs::write(&second, b"second payload").unwrap();
    let log = appdata.join("GreeneTrans/log.txt");
    let original_log = format!("STOR {CLIPBOARD_ZIP}\r\n226 Transfer complete.\r\n");
    fs::write(&log, &original_log).unwrap();
    let lease_name = fixture_lease(root);
    let configure = |generation: Option<u32>| {
        ClipboardTransfer::configure_with(
            &state,
            &lease_name,
            || generation,
            || Transfer::in_folders(&programs, &appdata, Some(&appdata)),
        )
    };
    let stor = format!("STOR {CLIPBOARD_ZIP}\r\n");
    let confirmed = format!("{stor}150 Opening data connection.\r\n226 Transfer complete.\r\n");

    // 没有本机授权策略时仍可启动并调用现有客户端。
    let transfer = configure(None).unwrap();
    assert_eq!(
        configure(None).err().as_deref(),
        Some("本机已有红区粘贴板发布者，请停止后再启动")
    );
    for name in ["other.zip", "Jchtools_red_clipboard_v1.zip"] {
        let result = transfer.upload_with(&root.join(name), || None, timeouts(), no_spawn);
        assert_eq!(result, Err(ClipboardFailure::NotStarted(NAME_ERROR.into())));
    }
    assert_eq!(
        transfer.upload_with(&first, || None, timeouts(), interrupted),
        Err(ClipboardFailure::NotStarted("上传在启动前已停止".into()))
    );

    let other_tool = Transfer::invocation_lease(&log).unwrap().unwrap();
    fs::write(&log, b"STOR other.zip\r\n150 Opening data connection.\r\n").unwrap();
    assert!(matches!(
        transfer.upload_with(&first, || None, timeouts(), no_spawn),
        Err(ClipboardFailure::Deferred(_))
    ));
    assert!(fs::read(state.join(PENDING_FILE)).unwrap().is_empty());
    drop(other_tool);
    let concurrent = transfer.upload_with(&first, || None, timeouts(), no_spawn);
    assert_eq!(
        concurrent,
        Err(ClipboardFailure::NotStarted(
            "无法确定 GreeneTrans 日志起点是否无其他在途上传".into()
        ))
    );
    fs::write(&log, &original_log).unwrap();
    assert_eq!(
        attempt(&transfer, &first, None, &log, confirmed.clone(), 0),
        Ok(())
    );
    assert!(fs::read(state.join(PENDING_FILE)).unwrap().is_empty());

    for code in [452, 550, 552] {
        let rejected = attempt(
            &transfer,
            &second,
            None,
            &log,
            format!("{stor}{code} Overwrite denied.\r\n"),
            17,
        );
        assert_eq!(
            rejected,
            Err(ClipboardFailure::Rejected(format!(
                "GreeneTrans 服务端拒绝本次固定包名上传（FTP {code}）"
            )))
        );
        assert!(fs::read(state.join(PENDING_FILE)).unwrap().is_empty());
    }
    assert_eq!(
        attempt(&transfer, &second, None, &log, confirmed.clone(), 0),
        Ok(())
    );

    // 迟到的 226、旧的同名 STOR/226 都不能确认本次尝试，代次标记保留。
    let late = attempt(
        &transfer,
        &first,
        None,
        &log,
        "226 Transfer complete.\r\n".into(),
        0,
    );
    assert_eq!(
        late,
        Err(ClipboardFailure::Unconfirmed(
            "无法将 GreeneTrans 新日志归属到本次上传".into()
        ))
    );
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

    // 管理员推进代次后恢复；交错的另一上传不能确认本次尝试。
    let transfer = configure(Some(2)).unwrap();
    assert_eq!(
        attempt(&transfer, &first, Some(2), &log, confirmed.clone(), 0),
        Ok(())
    );
    let interleaved = attempt(
        &transfer,
        &second,
        Some(2),
        &log,
        format!("{stor}STOR other.zip\r\n226 Transfer complete.\r\n"),
        0,
    );
    assert_eq!(
        interleaved,
        Err(ClipboardFailure::Unconfirmed(
            "无法将 GreeneTrans 新日志归属到本次上传".into()
        ))
    );
    let blocked = transfer.upload_with(&second, || Some(2), timeouts(), no_spawn);
    assert_eq!(
        blocked,
        Err(ClipboardFailure::Unconfirmed(PENDING_ERROR.into()))
    );
    drop(transfer);

    // 没有对应数据连接的同名 STOR + 226 也不能确认。
    fs::write(&log, &original_log).unwrap();
    let transfer = configure(Some(3)).unwrap();
    let late_after_stor = attempt(
        &transfer,
        &second,
        Some(3),
        &log,
        format!("{stor}226 Transfer complete.\r\n"),
        0,
    );
    assert_eq!(
        late_after_stor,
        Err(ClipboardFailure::Unconfirmed(
            "无法将 GreeneTrans 新日志归属到本次上传".into()
        ))
    );
}

#[test]
fn attempt_rejects_bad_names_and_corrupt_pending_before_launch() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let programs = root.join("Program Files");
    let appdata = root.join("AppData");
    fs::create_dir_all(programs.join("GreeneTransClient")).unwrap();
    fs::create_dir_all(appdata.join("GreeneTrans")).unwrap();
    fs::write(
        programs.join("GreeneTransClient/GreeneTransClientTool.exe"),
        b"fake tool",
    )
    .unwrap();
    let client = Transfer::in_folders(&programs, &appdata, Some(&appdata)).unwrap();
    let pending_path = root.join("state").join(PENDING_FILE);
    let transfer = ClipboardTransfer {
        client,
        pending_path: pending_path.clone(),
        _lease: Lease::named(&fixture_lease(root)).unwrap().unwrap(),
    };

    let wrong_name = transfer.upload(root.join("other.zip").as_path(), |_| {
        panic!("must not read policy or start a client for a different filename");
    });
    assert_eq!(
        wrong_name,
        Err(ClipboardFailure::NotStarted(NAME_ERROR.into()))
    );
    assert!(!pending_path.exists());

    let zip = root.join(CLIPBOARD_ZIP);
    fs::write(&zip, b"payload").unwrap();
    fs::create_dir_all(pending_path.parent().unwrap()).unwrap();
    fs::write(&pending_path, b"bad").unwrap();
    let corrupt = transfer.upload_with(&zip, || None, timeouts(), no_spawn);
    assert_eq!(
        corrupt,
        Err(ClipboardFailure::Unconfirmed(STATE_ERROR.into()))
    );
}

#[test]
fn open_pending_round_trips_generations_and_rejects_corruption() {
    let temp = tempdir().unwrap();
    let path = temp.path().join(PENDING_FILE);

    assert_eq!(
        open_pending(&path, false).err().unwrap().kind(),
        io::ErrorKind::NotFound
    );
    let (file, generation) = open_pending(&path, true).unwrap();
    assert_eq!(generation, 0);
    drop(file);

    fs::write(&path, 7u32.to_le_bytes()).unwrap();
    let (file, generation) = open_pending(&path, false).unwrap();
    assert_eq!(generation, 7);
    drop(file);

    let zero = 0u32.to_le_bytes();
    for contents in [&b"bad"[..], &b"12345"[..], &zero[..]] {
        fs::write(&path, contents).unwrap();
        assert_eq!(
            open_pending(&path, false).err().unwrap().kind(),
            io::ErrorKind::InvalidData,
            "{contents:?}"
        );
    }
    assert!(open_pending(temp.path(), true).is_err());
}

#[test]
fn pending_marker_blocks_only_at_or_above_the_current_generation() {
    assert!(!pending_blocks(0, 1));
    assert!(pending_blocks(1, 1));
    assert!(pending_blocks(2, 1));
    assert!(!pending_blocks(2, 3));
}

#[test]
fn failures_render_their_user_reason() {
    for (failure, reason) in [
        (ClipboardFailure::NotStarted("a".into()), "a"),
        (ClipboardFailure::Rejected("b".into()), "b"),
        (ClipboardFailure::Unconfirmed("c".into()), "c"),
    ] {
        assert_eq!(failure.into_reason(), reason);
    }
    assert_eq!(
        rejected(553).into_reason(),
        "GreeneTrans 服务端拒绝本次固定包名上传（FTP 553）"
    );
}

#[test]
fn only_complete_successful_positive_policy_values_unlock_the_marker() {
    for (status, bytes, generation, expected) in [
        (ERROR_SUCCESS, 4, 8, Some(8)),
        (ERROR_SUCCESS, 4, 0, None),
        (ERROR_SUCCESS, 2, 8, None),
        (5, 4, 8, None),
    ] {
        let value = read_generation(|value, len| {
            *value = generation;
            *len = bytes;
            status
        });
        assert_eq!(value, expected);
        assert_eq!(
            pending_blocks(7, value.unwrap_or(INITIAL_GENERATION)),
            expected.is_none()
        );
    }
}
