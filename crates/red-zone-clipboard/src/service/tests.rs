#![allow(clippy::unwrap_used)]

use std::{fs::File, io::Read as _, path::Path};

use jchtools_welink_forwarding::greene_trans::CLIPBOARD_ZIP;
use tempfile::tempdir;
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

fn empty_test_process() -> Command {
    let mut child = Command::new(std::env::current_exe().unwrap());
    child.arg("--exact").arg("rcb_test_child_no_tests");
    child
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    child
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
    let end = run.drive(
        tmp.path(),
        |sequence| {
            seen.push(sequence);
            Read::Payload(Payload::Text("仅第三份\n第二行".into()))
        },
        || 13,
        |path, launch| {
            assert_eq!(path.file_name().unwrap(), CLIPBOARD_ZIP);
            assert_eq!(text_member(path), "仅第三份\n第二行");
            let mut child = launch(&mut empty_test_process()).unwrap();
            assert_eq!(run.status().phase, Phase::Uploading);
            run.on_change(14); // 等待中的新内容不会并发上传。
            run.stop();
            assert_eq!(run.status().phase, Phase::Stopping);
            assert!(child.wait().unwrap().success());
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
    let end = run.drive(
        tmp.path(),
        |_| Read::Payload(Payload::Text("不应出站".into())),
        || 13,
        |_, launch| {
            eligible += 1;
            run.stop();
            assert_eq!(
                launch(&mut empty_test_process()).unwrap_err().kind(),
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
    let end = run.drive(
        tmp.path(),
        |_| Read::Payload(Payload::Text("测试文字".into())),
        || 13,
        |_, launch| {
            sends += 1;
            assert!(launch(&mut empty_test_process())
                .unwrap()
                .wait()
                .unwrap()
                .success());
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
