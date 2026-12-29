#![allow(clippy::unwrap_used)]

use std::{
    cell::{Cell, RefCell},
    fs::File,
    io::Read as _,
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    thread,
};

use arboard::ImageData;
use jchtools_welink_forwarding::greene_trans::CLIPBOARD_ZIP;
use tempfile::{tempdir, TempDir};
use zip::ZipArchive;

use super::*;
use crate::source::Payload;

fn waiting_with_three_copies() -> Run {
    let run = Run::default();
    let now = Instant::now().checked_sub(Duration::from_secs(9)).unwrap();
    let mut state = run.lock();
    state.status.phase = Phase::Waiting;
    for (delta, seq) in [(0, 11), (2, 12), (4, 13)] {
        assert!(state
            .schedule
            .observe(seq, now + Duration::from_secs(delta)));
    }
    drop(state);
    run
}

fn waiting_arc() -> Arc<Run> {
    Arc::new(waiting_with_three_copies())
}

fn unexpected_launch() -> io::Result<()> {
    panic!("upload should have been cancelled before launch")
}

fn text_member(zip: &Path) -> String {
    let mut archive = ZipArchive::new(File::open(zip).unwrap()).unwrap();
    assert_eq!(archive.len(), 1);
    let mut text = String::new();
    archive
        .by_name("clipboard.md")
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    text
}

fn wait_until(condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for drive");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn startup_registers_lifetime_and_ignores_duplicate_start_until_stopped() {
    use std::sync::mpsc;

    struct Lifetime(mpsc::Sender<()>);
    impl Drop for Lifetime {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    let controller = Controller::default();
    let (begun, started) = mpsc::channel();
    let (dropped, ended) = mpsc::channel();
    let mut exit = None;
    controller
        .start_with(
            |run| {
                exit = Some(Run::exit_handler(run));
                Ok(Lifetime(dropped))
            },
            move |run| {
                begun.send(run.status().phase).unwrap();
                assert_eq!(run.next_due(), None);
                Ok(End::Stopped)
            },
        )
        .unwrap();
    assert_eq!(
        started.recv_timeout(Duration::from_secs(2)).unwrap(),
        Phase::Starting
    );
    controller
        .start_with::<()>(
            |_| panic!("already started: cannot register twice"),
            |_| panic!("already started: cannot launch twice"),
        )
        .unwrap();

    let exit = exit.unwrap();
    assert_eq!(exit(app_exit::Phase::Prepare).unwrap(), ["红区粘贴板"]);
    exit(app_exit::Phase::Stop).unwrap();
    ended.try_recv().unwrap();
    assert_eq!(controller.run.status().phase, Phase::Stopped);
    drop(controller);
    assert!(exit(app_exit::Phase::Prepare).unwrap().is_empty());
}

#[test]
fn failed_exit_registration_leaves_controller_stopped_and_worker_panic_is_reported() {
    let controller = Controller::default();
    let error = controller
        .start_with::<()>(
            |_| Err("统一后台正在退出".into()),
            |_| panic!("registration failed"),
        )
        .unwrap_err();
    assert_eq!(error, "统一后台正在退出");
    assert_eq!(controller.run.status().phase, Phase::Stopped);

    controller
        .start_with(|_| Ok(()), |_| panic!("synthetic backend error"))
        .unwrap();
    let state = controller.run.lock();
    let (state, _) = controller
        .run
        .wake
        .wait_timeout_while(state, Duration::from_secs(2), |state| {
            state.status.phase != Phase::Stopped
        })
        .unwrap();
    assert_eq!(state.status.phase, Phase::Stopped);
    assert_eq!(
        state.status.error.as_deref(),
        Some("红区粘贴板后台异常停止；无法确认的同名上传不会重发"),
    );
}

fn watch_with_initial_change(run: &Arc<Run>, seq: u32) -> Result<Watch, String> {
    Watch::start_with(Run::change_handler(run), move |_, _, ready, change| {
        change(source::Event::Changed(seq));
        ready.send(Ok(())).unwrap();
    })
}

#[test]
fn listener_failure_ends_idle_worker_and_reports_failure() {
    let run = Arc::new(Run::default());
    run.lock().status.phase = Phase::Listening;
    let worker = drive_in_thread(Arc::clone(&run), tempdir().unwrap(), |_| Read::Stale, || 0);
    Run::change_handler(&run)(source::Event::Failed);
    assert_eq!(run.status().phase, Phase::Stopping);
    run.finish(Ok(worker.join().unwrap()));
    assert_eq!(run.status().phase, Phase::Stopped);
    assert!(run.status().error.is_some());
    assert_eq!(run.lock().background_status().0, BackgroundStatus::Failed);
}

#[test]
fn forwarding_preserves_a_change_during_listener_start_and_releases_watch_after_stop() {
    let tmp = tempdir().unwrap();
    let run = Arc::new(Run::default());
    run.lock().status.phase = Phase::Starting;
    let end = run
        .forward_with(
            tmp.path(),
            |root| {
                assert_eq!(root, tmp.path());
                Ok("isolated transfer")
            },
            |run| watch_with_initial_change(run, 15),
            |run, staging, transfer| {
                assert_eq!(transfer, "isolated transfer");
                assert_eq!(staging, tmp.path().join("staging"));
                assert!(staging.is_dir());
                assert_eq!(run.status().phase, Phase::Waiting);
                assert_eq!(
                    run.lock().schedule.next().map(|(sequence, _)| sequence),
                    Some(15)
                );
                run.stop();
                assert!(run.lock().watch.is_none());
                End::Stopped
            },
        )
        .unwrap();
    assert!(matches!(end, End::Stopped));
    run.finish(Ok(end));
    assert_eq!(run.status().phase, Phase::Stopped);
}

#[test]
fn forwarding_honors_stop_while_configuring_or_subscribing() {
    let tmp = tempdir().unwrap();
    let run = Arc::new(Run::default());
    run.lock().status.phase = Phase::Starting;
    let end = run
        .forward_with(
            tmp.path(),
            |_| {
                run.stop();
                Ok(())
            },
            |_| panic!("cannot subscribe after stop"),
            |_, _, ()| panic!("cannot read after stop"),
        )
        .unwrap();
    assert!(matches!(end, End::Stopped));
    assert!(!tmp.path().join("staging").exists());

    let run = Arc::new(Run::default());
    run.lock().status.phase = Phase::Starting;
    let end = run
        .forward_with(
            tmp.path(),
            |_| Ok(()),
            |run| {
                let watch = watch_with_initial_change(run, 15)?;
                run.stop();
                Ok(watch)
            },
            |_, _, ()| panic!("cannot read after stop"),
        )
        .unwrap();
    assert!(matches!(end, End::Stopped));
    assert!(run.lock().watch.is_none());
}

fn drive_in_thread(
    run: Arc<Run>,
    tmp: TempDir,
    read: impl FnMut(u32) -> Read + Send + 'static,
    current: impl FnMut() -> u32 + Send + 'static,
) -> thread::JoinHandle<End> {
    thread::spawn(move || {
        run.drive::<()>(tmp.path(), read, current, |_, _| {
            panic!("upload must not start in this scenario")
        })
    })
}

#[test]
fn rcb_isolated_backend_latest_copy_cancel_exit_stop_and_record() {
    let tmp = tempdir().unwrap();
    let run = waiting_with_three_copies();
    assert_eq!(
        run.exit(app_exit::Phase::Prepare).unwrap(),
        vec!["红区粘贴板"]
    );
    assert_eq!(
        run.exit(app_exit::Phase::Cancel).unwrap(),
        Vec::<String>::new()
    );
    let mut seen = Vec::new();
    let end = run.drive::<()>(
        tmp.path(),
        |sequence| {
            seen.push(sequence);
            Read::Payload(Payload::Text("仅第三份\n第二行".into()))
        },
        || 13,
        |path, launch| {
            assert_eq!(path.file_name().unwrap(), CLIPBOARD_ZIP);
            assert_eq!(text_member(path), "仅第三份\n第二行");
            launch(&mut || Ok(())).unwrap();
            assert_eq!(run.status().phase, Phase::Uploading);
            run.on_change(14); // 等待中的新内容不会并发上传。
            run.stop();
            assert_eq!(run.status().phase, Phase::Stopping);
            Ok(())
        },
    );
    run.finish(Ok(end));
    let status = run.status();
    assert_eq!(status.phase, Phase::Stopped);
    assert_eq!(seen, vec![13]);
    assert_eq!(status.records.len(), 1);
    assert_eq!(status.records[0].outcome, Outcome::Success);
    assert_eq!(status.records[0].bytes, "仅第三份\n第二行".len() as u64);
    assert!(!serde_json::to_string(&status).unwrap().contains("仅第三份"));
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
}

#[test]
fn rcb_stopping_before_spawn_creates_no_upload_record() {
    let tmp = tempdir().unwrap();
    let run = waiting_with_three_copies();
    let mut eligible = 0;
    let end = run.drive::<()>(
        tmp.path(),
        |_| Read::Payload(Payload::Text("不应出站".into())),
        || 13,
        |_, launch| {
            eligible += 1;
            run.stop();
            assert_eq!(
                launch(&mut unexpected_launch).unwrap_err().kind(),
                io::ErrorKind::Interrupted
            );
            Err(ClipboardFailure::NotStarted("已停止".into()))
        },
    );
    run.finish(Ok(end));
    assert_eq!(eligible, 1);
    assert_eq!(run.status(), Status::default());
}

#[test]
fn rcb_unconfirmed_fixed_name_stops_followup_upload_and_preserves_diagnostics() {
    let tmp = tempdir().unwrap();
    let run = waiting_with_three_copies();
    let mut sends = 0;
    let end = run.drive::<()>(
        tmp.path(),
        |_| Read::Payload(Payload::Text("测试文字".into())),
        || 13,
        |_, launch| {
            sends += 1;
            launch(&mut || Ok(())).unwrap();
            run.on_change(14);
            Err(ClipboardFailure::Unconfirmed("同名回执无法归属".into()))
        },
    );
    run.finish(Ok(end));
    let status = run.status();
    assert_eq!(sends, 1);
    assert_eq!(status.phase, Phase::Suspended);
    assert_eq!(status.records[0].outcome, Outcome::Unconfirmed);
    assert_eq!(
        status.records[0].reason.as_deref(),
        Some("同名回执无法归属")
    );
}

#[test]
fn stopping_with_an_unconfirmed_upload_blocks_restart_until_settlement() {
    let tmp = tempdir().unwrap();
    let controller = Controller {
        run: Arc::new(waiting_with_three_copies()),
    };
    let run = &controller.run;
    let status = |command| -> Status {
        serde_json::from_str(&controller.command(command).unwrap()).unwrap()
    };
    let end = run.drive::<()>(
        tmp.path(),
        |sequence| {
            assert_eq!(sequence, 13, "停止后不能读取新复制的内容");
            Read::Payload(Payload::Text("已提交正文".into()))
        },
        || 13,
        |path, launch| {
            assert_eq!(text_member(path), "已提交正文");
            launch(&mut || Ok(())).unwrap();
            run.on_change(14);
            let stopping = status("stop");
            assert_eq!(stopping.phase, Phase::Stopping);
            assert_eq!(stopping.records.len(), 1);
            assert_eq!(stopping.records[0].outcome, Outcome::Uploading);
            controller
                .start_with::<()>(
                    |_| panic!("在途上传收尾期间不能重新注册"),
                    |_| panic!("在途上传收尾期间不能重新监听"),
                )
                .unwrap();
            Err(ClipboardFailure::Unconfirmed("未收到本次上传确认".into()))
        },
    );
    run.finish(Ok(end));
    let stopped = status("status");
    assert_eq!(stopped.phase, Phase::Stopped);
    assert_eq!(stopped.records.len(), 1);
    assert_eq!(stopped.records[0].outcome, Outcome::Unconfirmed);
    assert_eq!(
        stopped.records[0].reason.as_deref(),
        Some("未收到本次上传确认")
    );
    assert_eq!(status("stop"), stopped);
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
}

#[test]
fn rcb_start_cleans_only_feature_owned_abandoned_packets() {
    let root = tempdir().unwrap();
    let stage = staging_directory(root.path()).unwrap();
    let orphan = stage.join("clipboard-old");
    let unrelated = stage.join("user-files");
    let other_file = unrelated.join(CLIPBOARD_ZIP);
    std::fs::create_dir(&orphan).unwrap();
    std::fs::create_dir(&unrelated).unwrap();
    std::fs::write(orphan.join(CLIPBOARD_ZIP), b"old private data").unwrap();
    std::fs::write(&other_file, b"outside the temporary namespace").unwrap();

    assert_eq!(staging_directory(root.path()).unwrap(), stage);
    assert!(!orphan.exists());
    assert_eq!(
        std::fs::read(other_file).unwrap(),
        b"outside the temporary namespace"
    );
}

#[test]
fn staging_directory_rejects_file_roots_and_preserves_unowned_entries() {
    let message = "剪贴板临时包目录不可用，请检查应用数据权限";
    let root = tempdir().unwrap();
    let file_root = root.path().join("not-a-directory");
    std::fs::write(&file_root, b"x").unwrap();
    assert_eq!(staging_directory(&file_root).unwrap_err(), message);

    let root = tempdir().unwrap();
    let staging_file = root.path().join("staging");
    std::fs::write(&staging_file, b"keep me").unwrap();
    assert_eq!(staging_directory(root.path()).unwrap_err(), message);
    assert_eq!(std::fs::read(&staging_file).unwrap(), b"keep me");

    let root = tempdir().unwrap();
    let stage = staging_directory(root.path()).unwrap();
    let orphan = stage.join("clipboard-orphan");
    std::fs::create_dir(&orphan).unwrap();
    std::fs::write(orphan.join(CLIPBOARD_ZIP), b"stale").unwrap();
    std::fs::write(orphan.join("keep.txt"), b"keep").unwrap();
    let plain_file = stage.join("clipboard-plain");
    std::fs::write(&plain_file, b"keep").unwrap();
    let packet_dir = stage.join("clipboard-packetdir");
    std::fs::create_dir(&packet_dir).unwrap();
    std::fs::create_dir(packet_dir.join(CLIPBOARD_ZIP)).unwrap();

    assert_eq!(staging_directory(root.path()).unwrap(), stage);
    assert!(!orphan.join(CLIPBOARD_ZIP).exists());
    assert_eq!(std::fs::read(orphan.join("keep.txt")).unwrap(), b"keep");
    assert_eq!(std::fs::read(&plain_file).unwrap(), b"keep");
    assert!(packet_dir.join(CLIPBOARD_ZIP).is_dir());
}

#[test]
fn rcb_recent_uploads_are_bounded_newest_first_and_survive_stop() {
    let tmp = tempdir().unwrap();
    let run = Run::default();
    {
        let mut state = run.lock();
        for size in 1..=12 {
            let packet = Packet::pack(Payload::Text("x".repeat(size)), tmp.path()).unwrap();
            state.record_attempt(&packet);
        }
    }
    run.stop();
    run.finish(Ok(End::Stopped));
    let status = run.status();
    assert_eq!(status.phase, Phase::Stopped);
    assert_eq!(
        status
            .records
            .iter()
            .map(|record| record.bytes)
            .collect::<Vec<_>>(),
        (3..=12).rev().collect::<Vec<_>>()
    );
    assert_eq!(
        Controller::default().run.status().records,
        Vec::<Record>::new()
    );
}

#[test]
fn drive_busy_then_payload_uploads_once_after_retry() {
    let tmp = tempdir().unwrap();
    let run = waiting_with_three_copies();
    let reads = Cell::new(0);
    let mut sends = 0;
    let end = run.drive::<()>(
        tmp.path(),
        |_| {
            reads.set(reads.get() + 1);
            if reads.get() == 1 {
                Read::Busy
            } else {
                Read::Payload(Payload::Text("忙后正文".into()))
            }
        },
        || 13,
        |_, launch| {
            sends += 1;
            launch(&mut || Ok(())).unwrap();
            run.stop();
            Ok(())
        },
    );
    run.finish(Ok(end));
    assert_eq!(reads.get(), 2);
    assert_eq!(sends, 1);
    let status = run.status();
    assert_eq!(status.records.len(), 1);
    assert_eq!(status.records[0].outcome, Outcome::Success);
    assert_eq!(status.error, None);
}

#[test]
fn drive_busy_exhaustion_reports_occupied_without_uploading() {
    let tmp = tempdir().unwrap();
    let run = waiting_arc();
    let reads = Arc::new(AtomicUsize::new(0));
    let thread_reads = Arc::clone(&reads);
    let thread_run = Arc::clone(&run);
    let handle = thread::spawn(move || {
        thread_run.drive::<()>(
            tmp.path(),
            |_| {
                thread_reads.fetch_add(1, Ordering::SeqCst);
                Read::Busy
            },
            || 13,
            |_, _| panic!("busy clipboard must not upload"),
        )
    });
    wait_until(|| run.status().error.as_deref() == Some("剪贴板正在被占用，未上传本次内容"));
    assert!(reads.load(Ordering::SeqCst) >= 2);
    run.stop();
    let end = handle.join().unwrap();
    assert!(matches!(end, End::Stopped));
    run.finish(Ok(end));
    assert!(run.status().records.is_empty());
    assert_eq!(run.status().phase, Phase::Stopped);
    assert_eq!(
        run.status().error.as_deref(),
        Some("剪贴板正在被占用，未上传本次内容")
    );
}

#[test]
fn drive_stale_same_sequence_is_consumed_and_skipped_is_discarded() {
    // Stale 且当前序号仍是本项：直接消费，不重读正文。
    let run = waiting_arc();
    let handle = drive_in_thread(Arc::clone(&run), tempdir().unwrap(), |_| Read::Stale, || 13);
    wait_until(|| {
        let state = run.lock();
        state.schedule.next().is_none() && state.status.phase == Phase::Listening
    });
    run.stop();
    let end = handle.join().unwrap();
    run.finish(Ok(end));
    assert!(run.status().records.is_empty());
    assert_eq!(run.status().error, None);

    // Skipped：记录原因并消费该序号。
    let run = waiting_arc();
    let handle = drive_in_thread(
        Arc::clone(&run),
        tempdir().unwrap(),
        |_| Read::Skipped("已跳过文件或目录列表"),
        || 13,
    );
    wait_until(|| run.status().error.as_deref() == Some("已跳过文件或目录列表"));
    run.stop();
    let end = handle.join().unwrap();
    run.finish(Ok(end));
    assert!(run.status().records.is_empty());
    assert_eq!(run.status().error.as_deref(), Some("已跳过文件或目录列表"));
    assert_eq!(
        run.lock().background_status(),
        (BackgroundStatus::Pending, None)
    );
}

#[test]
fn drive_stale_with_newer_sequence_reads_the_new_copy() {
    let tmp = tempdir().unwrap();
    let run = waiting_with_three_copies();
    let seen: RefCell<Vec<u32>> = RefCell::new(Vec::new());
    let end = run.drive::<()>(
        tmp.path(),
        |sequence| {
            seen.borrow_mut().push(sequence);
            if sequence == 13 {
                Read::Stale
            } else {
                Read::Payload(Payload::Text("最新正文".into()))
            }
        },
        || 14,
        |path, launch| {
            assert_eq!(text_member(path), "最新正文");
            launch(&mut || Ok(())).unwrap();
            run.stop();
            Ok(())
        },
    );
    run.finish(Ok(end));
    assert_eq!(*seen.borrow(), [13, 14]);
    assert_eq!(run.status().records.len(), 1);
    assert_eq!(run.status().records[0].outcome, Outcome::Success);
}

#[test]
fn drive_payload_superseded_during_read_uploads_only_the_new_copy() {
    let tmp = tempdir().unwrap();
    let run = waiting_arc();
    let reads = Cell::new(0);
    let uploads = Cell::new(0);
    let reader_run = Arc::clone(&run);
    let end = run.drive::<()>(
        tmp.path(),
        |sequence| {
            reads.set(reads.get() + 1);
            if sequence == 13 {
                reader_run.on_change(14);
                Read::Payload(Payload::Text("旧正文".into()))
            } else {
                Read::Payload(Payload::Text("新正文".into()))
            }
        },
        || 14,
        |path, launch| {
            uploads.set(uploads.get() + 1);
            assert_eq!(text_member(path), "新正文");
            launch(&mut || Ok(())).unwrap();
            run.stop();
            Ok(())
        },
    );
    run.finish(Ok(end));
    assert_eq!(reads.get(), 2);
    assert_eq!(uploads.get(), 1);
    assert_eq!(run.status().records[0].bytes, "新正文".len() as u64);
}

#[test]
fn drive_invalid_image_payload_is_discarded_with_pack_reason() {
    let run = waiting_arc();
    let handle = drive_in_thread(
        Arc::clone(&run),
        tempdir().unwrap(),
        |_| {
            Read::Payload(Payload::Image(ImageData {
                width: 2,
                height: 1,
                bytes: vec![1, 2].into(),
            }))
        },
        || 13,
    );
    wait_until(|| run.status().error.as_deref() == Some("剪贴板图片无效，未打包"));
    run.stop();
    let end = handle.join().unwrap();
    run.finish(Ok(end));
    assert!(run.status().records.is_empty());
    assert_eq!(
        run.status().error.as_deref(),
        Some("剪贴板图片无效，未打包")
    );
}

fn waiting_packet() -> (Run, TempDir, Packet) {
    let tmp = tempdir().unwrap();
    let run = waiting_with_three_copies();
    let packet = Packet::pack(Payload::Text("直发正文".into()), tmp.path()).unwrap();
    (run, tmp, packet)
}

#[test]
fn send_skips_upload_when_sequence_is_no_longer_current() {
    let run = Run::default();
    let tmp = tempdir().unwrap();
    let packet = Packet::pack(Payload::Text("直发正文".into()), tmp.path()).unwrap();
    let result = run.send::<()>(13, &packet, &mut || 13, &mut |_, _| {
        panic!("superseded packet must not upload")
    });
    assert!(matches!(result, AfterUpload::Listen));
    assert!(run.status().records.is_empty());
}

#[test]
fn send_maps_confirmed_rejected_and_unconfirmed_outcomes() {
    let (run, _tmp, packet) = waiting_packet();
    let result = run.send::<()>(13, &packet, &mut || 13, &mut |_, launch| {
        launch(&mut || Ok(())).unwrap();
        Ok(())
    });
    assert!(matches!(result, AfterUpload::Listen));
    let status = run.status();
    assert_eq!(status.records[0].outcome, Outcome::Success);
    assert_eq!(status.records[0].reason, None);
    assert_eq!(status.phase, Phase::Listening);

    let (run, _tmp, packet) = waiting_packet();
    let result = run.send::<()>(13, &packet, &mut || 13, &mut |_, launch| {
        launch(&mut || Ok(())).unwrap();
        Err(ClipboardFailure::Rejected("远端拒绝".into()))
    });
    assert!(matches!(result, AfterUpload::Listen));
    assert_eq!(run.status().records[0].outcome, Outcome::Failed);
    assert_eq!(run.status().records[0].reason.as_deref(), Some("远端拒绝"));
    assert_eq!(run.status().error.as_deref(), Some("远端拒绝"));

    let (run, _tmp, packet) = waiting_packet();
    let result = run.send::<()>(13, &packet, &mut || 13, &mut |_, launch| {
        launch(&mut || Ok(())).unwrap();
        Err(ClipboardFailure::Unconfirmed("同名回执无法归属".into()))
    });
    assert!(matches!(result, AfterUpload::Suspend));
    assert_eq!(run.status().records[0].outcome, Outcome::Unconfirmed);
}

#[test]
fn send_notstarted_without_launch_keeps_listening_but_after_attempt_fails() {
    let (run, _tmp, packet) = waiting_packet();
    let result = run.send::<()>(13, &packet, &mut || 13, &mut |_, _| {
        Err(ClipboardFailure::NotStarted("客户端未启动".into()))
    });
    assert!(matches!(result, AfterUpload::Listen));
    let status = run.status();
    assert!(status.records.is_empty());
    assert_eq!(status.phase, Phase::Listening);
    assert_eq!(status.error.as_deref(), Some("客户端未启动"));
    assert!(run.lock().schedule.next().is_none());

    let (run, _tmp, packet) = waiting_packet();
    let result = run.send::<()>(13, &packet, &mut || 13, &mut |_, launch| {
        let error = launch(&mut || Err(io::Error::from(io::ErrorKind::NotFound))).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        Err(ClipboardFailure::NotStarted("启动失败".into()))
    });
    assert!(matches!(result, AfterUpload::Listen));
    assert_eq!(run.status().records[0].outcome, Outcome::Failed);
    assert_eq!(run.status().records[0].reason.as_deref(), Some("启动失败"));
}

#[test]
fn superseded_launch_suspends_when_pending_marker_cleanup_is_unconfirmed() {
    let (run, _tmp, packet) = waiting_packet();
    let result = run.send::<()>(13, &packet, &mut || 99, &mut |_, launch| {
        assert_eq!(
            launch(&mut unexpected_launch).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        Err(ClipboardFailure::Unconfirmed("无法清除待确认标记".into()))
    });
    assert!(matches!(result, AfterUpload::Suspend));
    run.finish(Ok(End::Suspended));
    let status = run.status();
    assert_eq!(status.phase, Phase::Suspended);
    assert_eq!(status.error.as_deref(), Some("无法清除待确认标记"));
    assert!(status.records.is_empty());
    assert!(run.lock().schedule.next().is_none());
}

#[test]
fn send_launch_gate_rejects_stopped_superseded_and_not_due_sequences() {
    // 已请求停止：启动门禁直接中断，不记账。
    let (run, _tmp, packet) = waiting_packet();
    let result = run.send::<()>(13, &packet, &mut || 13, &mut |_, launch| {
        run.stop();
        assert_eq!(
            launch(&mut unexpected_launch).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        Err(ClipboardFailure::NotStarted("已停止".into()))
    });
    assert!(matches!(result, AfterUpload::Listen));
    assert!(run.status().records.is_empty());
    assert_eq!(run.status().phase, Phase::Stopping);

    // 当前序号已变化：门禁把新序号排入等待队列且不记账。
    let (run, _tmp, packet) = waiting_packet();
    let result = run.send::<()>(13, &packet, &mut || 99, &mut |_, launch| {
        assert_eq!(
            launch(&mut unexpected_launch).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        Err(ClipboardFailure::NotStarted("已替换".into()))
    });
    assert!(matches!(result, AfterUpload::Listen));
    assert!(run.status().records.is_empty());
    assert_eq!(run.status().phase, Phase::Waiting);
    assert_eq!(run.lock().schedule.next().map(|(seq, _)| seq), Some(99));

    // 尚未到期：begin_attempt 拒绝，本项仍留在队列中。
    let run = Run::default();
    let tmp = tempdir().unwrap();
    assert!(run.lock().schedule.observe(5, Instant::now()));
    let packet = Packet::pack(Payload::Text("未到期".into()), tmp.path()).unwrap();
    let result = run.send::<()>(5, &packet, &mut || 5, &mut |_, launch| {
        assert_eq!(
            launch(&mut unexpected_launch).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        Err(ClipboardFailure::NotStarted("未到期".into()))
    });
    assert!(matches!(result, AfterUpload::Listen));
    assert!(run.status().records.is_empty());
    assert_eq!(run.lock().schedule.next().map(|(seq, _)| seq), Some(5));
}

#[test]
fn controller_commands_status_stop_and_unknown_without_starting() {
    let controller = Controller::default();
    let status: Status = serde_json::from_str(&controller.command("status").unwrap()).unwrap();
    assert_eq!(status.phase, Phase::Stopped);
    let status: Status = serde_json::from_str(&controller.command("stop").unwrap()).unwrap();
    assert_eq!(status.phase, Phase::Stopped);
    assert_eq!(
        controller.command("bogus").unwrap_err(),
        "不支持此红区粘贴板请求"
    );

    controller.run.lock().status.phase = Phase::Listening;
    let status: Status = serde_json::from_str(&controller.command("start").unwrap()).unwrap();
    assert_eq!(status.phase, Phase::Listening);
}

#[test]
fn run_status_surfaces_stop_timeout_only_while_stopping() {
    let run = Run::default();
    {
        let mut state = run.lock();
        state.status.phase = Phase::Stopping;
        state.stop_at = Instant::now().checked_sub(STOP_LIMIT + Duration::from_secs(1));
    }
    assert_eq!(run.status().error.as_deref(), Some(STOP_TIMEOUT));

    let run = Run::default();
    {
        let mut state = run.lock();
        state.status.phase = Phase::Listening;
        state.stop_at = Instant::now().checked_sub(STOP_LIMIT + Duration::from_secs(1));
    }
    assert_eq!(run.status().error, None);

    let run = Run::default();
    {
        let mut state = run.lock();
        state.status.phase = Phase::Stopping;
        state.stop_at = Some(Instant::now());
    }
    assert_eq!(run.status().error, None);
}

#[test]
fn run_stop_and_finish_cover_suspended_stopped_and_error_transitions() {
    let run = Run::default();
    run.stop();
    assert_eq!(run.status().phase, Phase::Stopped);
    assert!(run.lock().stop_at.is_none());

    let run = Run::default();
    run.lock().status.phase = Phase::Suspended;
    run.stop();
    assert_eq!(run.status().phase, Phase::Stopped);

    let run = Run::default();
    {
        let mut state = run.lock();
        state.status.phase = Phase::Listening;
        assert!(state.schedule.observe(1, Instant::now()));
    }
    run.stop();
    let first_stop = run.lock().stop_at;
    assert_eq!(run.status().phase, Phase::Stopping);
    assert!(run.lock().schedule.next().is_none());
    run.stop();
    assert_eq!(run.lock().stop_at, first_stop);
    run.finish(Ok(End::Suspended));
    assert_eq!(run.status().phase, Phase::Stopped);

    let run = Run::default();
    run.finish(Ok(End::Suspended));
    assert_eq!(run.status().phase, Phase::Suspended);
    run.finish(Ok(End::Stopped));
    assert_eq!(run.status().phase, Phase::Stopped);

    let run = Run::default();
    {
        let mut state = run.lock();
        assert!(state.schedule.observe(2, Instant::now()));
    }
    run.finish(Err("后台异常".into()));
    assert_eq!(run.status().phase, Phase::Stopped);
    assert_eq!(run.status().error.as_deref(), Some("后台异常"));
    assert!(run.lock().schedule.next().is_none());
}

#[test]
fn run_exit_prepare_cancel_and_stop_timeout() {
    let run = Run::default();
    assert_eq!(
        run.exit(app_exit::Phase::Prepare).unwrap(),
        Vec::<String>::new()
    );
    assert!(run.exit(app_exit::Phase::Stop).unwrap().is_empty());
    assert!(run.exit(app_exit::Phase::Cancel).unwrap().is_empty());

    {
        let mut state = run.lock();
        state.status.phase = Phase::Stopping;
        state.stop_at = Instant::now().checked_sub(STOP_LIMIT + Duration::from_secs(1));
    }
    assert_eq!(run.exit(app_exit::Phase::Stop).unwrap_err(), STOP_TIMEOUT);

    let run = Run::default();
    for phase in [Phase::Listening, Phase::Suspended] {
        run.lock().status.phase = phase;
        assert!(run.exit(app_exit::Phase::Prepare).unwrap().is_empty());
    }
    run.lock().status.phase = Phase::Listening;
    run.on_change(1);
    assert_eq!(
        run.exit(app_exit::Phase::Prepare).unwrap(),
        vec!["红区粘贴板".to_string()]
    );
    for phase in [Phase::Uploading, Phase::Stopping] {
        run.lock().status.phase = phase;
        assert_eq!(run.exit(app_exit::Phase::Prepare).unwrap(), ["红区粘贴板"]);
    }
}

#[test]
fn on_change_reflect_pending_and_next_due_follow_schedule() {
    let run = Run::default();
    run.lock().status.phase = Phase::Listening;
    run.on_change(7);
    assert_eq!(run.status().phase, Phase::Waiting);
    run.on_change(7);
    assert_eq!(run.lock().schedule.next().map(|(seq, _)| seq), Some(7));

    let run = Run::default();
    run.lock().status.phase = Phase::Starting;
    run.on_change(8);
    assert_eq!(run.status().phase, Phase::Starting);
    assert_eq!(run.lock().schedule.next().map(|(seq, _)| seq), Some(8));

    let run = Run::default();
    {
        let mut state = run.lock();
        state.status.phase = Phase::Listening;
        state.stop_at = Some(Instant::now());
    }
    run.on_change(9);
    assert!(run.lock().schedule.next().is_none());
    assert_eq!(run.status().phase, Phase::Listening);
    assert_eq!(run.next_due(), None);

    // reflect_pending 在停止请求存在时不改阶段。
    let run = Run::default();
    {
        let mut state = run.lock();
        state.status.phase = Phase::Uploading;
        state.stop_at = Some(Instant::now());
        assert!(state.schedule.observe(3, Instant::now()));
        state.reflect_pending();
        assert_eq!(state.status.phase, Phase::Uploading);
        state.stop_at = None;
        state.reflect_pending();
        assert_eq!(state.status.phase, Phase::Waiting);
        assert!(state.schedule.consume(3));
        state.reflect_pending();
        assert_eq!(state.status.phase, Phase::Listening);
    }

    let run = waiting_with_three_copies();
    assert_eq!(run.next_due(), Some(13));
}

#[test]
fn next_due_wakes_when_stop_is_requested() {
    let run = Arc::new(Run::default());
    run.lock().status.phase = Phase::Listening;
    let thread_run = Arc::clone(&run);
    let handle = thread::spawn(move || thread_run.next_due());
    thread::sleep(Duration::from_millis(50));
    run.stop();
    assert_eq!(handle.join().unwrap(), None);
    assert_eq!(run.status().phase, Phase::Stopping);
}
