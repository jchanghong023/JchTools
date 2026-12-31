#![allow(clippy::unwrap_used)]

use super::*;
use crate::{
    transfer::{pack, ATTACHMENT_LIMIT},
    Message,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use chrono::{Local, TimeZone};
use flate2::{write::GzEncoder, Compression};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    fs,
    io::Write,
    os::windows::{ffi::OsStrExt, process::ExitStatusExt},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tempfile::tempdir;
use zip::ZipArchive;

const BATCH: &str = "omp_welink_1797327076176_101_103.zip";
const DONE: &str = "226 Transfer complete.\r\n";

/// Scripted replacement for the managed client process: each step answers one
/// bounded wait, and `stop` records that cleanup was requested.
#[derive(Clone, Copy)]
pub(crate) enum FakeWait {
    Exit(u32),
    Running,
    WaitError,
    ExitStatusError,
}

pub(crate) struct FakeChild {
    steps: VecDeque<FakeWait>,
    stop_code: Option<i32>,
    pub(crate) stopped: Arc<AtomicBool>,
}

impl FakeChild {
    pub(crate) fn scripted(
        steps: impl IntoIterator<Item = FakeWait>,
        stop_code: Option<i32>,
    ) -> (Self, Arc<AtomicBool>) {
        let stopped = Arc::new(AtomicBool::new(false));
        (
            Self {
                steps: steps.into_iter().collect(),
                stop_code,
                stopped: Arc::clone(&stopped),
            },
            stopped,
        )
    }

    pub(crate) fn exiting(code: u32) -> (Self, Arc<AtomicBool>) {
        Self::scripted([FakeWait::Exit(code)], None)
    }
}

impl LaunchedChild for FakeChild {
    fn pid(&self) -> u32 {
        4242
    }

    fn wait_step(&mut self, _timeout: Duration) -> io::Result<ChildWait> {
        match self.steps.pop_front() {
            Some(FakeWait::Exit(code)) => Ok(ChildWait::Exited(Ok(ExitStatusExt::from_raw(code)))),
            Some(FakeWait::WaitError) => Err(io::Error::other("fake wait failure")),
            Some(FakeWait::ExitStatusError) => Ok(ChildWait::Exited(Err(io::Error::other(
                "fake exit status failure",
            )))),
            _ => Ok(ChildWait::Running),
        }
    }

    fn stop(&mut self) -> Option<i32> {
        self.stopped.store(true, Ordering::SeqCst);
        self.stop_code
    }
}

fn fake_transfer(root: &Path) -> Transfer {
    Transfer {
        tool: root.join("GreeneTransClientTool.exe"),
        log: root.join("log.txt"),
    }
}

fn write(path: &Path, contents: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn append(path: &Path, contents: impl AsRef<[u8]>) {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap()
        .write_all(contents.as_ref())
        .unwrap();
}

fn confirmed(receipt: &mut UploadConfirmation<'_>, path: &Path) -> bool {
    receipt
        .read(path, Instant::now() + Duration::from_secs(2))
        .unwrap()
}

/// 未确认包括继续等待、收到拒绝或日志无法归属本次上传。
fn not_confirmed(receipt: &mut UploadConfirmation<'_>, path: &Path) -> bool {
    !matches!(
        receipt.read(path, Instant::now() + Duration::from_secs(2)),
        Ok(true)
    )
}

fn packed(path: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut archive = ZipArchive::new(File::open(path).unwrap()).unwrap();
    (0..archive.len())
        .map(|index| {
            let mut file = archive.by_index(index).unwrap();
            let mut content = Vec::new();
            file.read_to_end(&mut content).unwrap();
            (file.name().unwrap().into_owned(), content)
        })
        .collect()
}

fn files(info: Value) -> String {
    STANDARD.encode(serde_json::to_vec(&[info]).unwrap())
}

fn compressed_files(info: Value) -> String {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    serde_json::to_writer(&mut encoder, &[info]).unwrap();
    STANDARD.encode(encoder.finish().unwrap())
}

fn message(id: u64, text: &str, files: String) -> Message {
    Message {
        id,
        time: Local
            .with_ymd_and_hms(2026, 12, 14, 10, 30, 1)
            .single()
            .unwrap()
            .timestamp_millis(),
        text: text.into(),
        files,
    }
}

#[test]
fn archive_matches_receiver_transcript_and_never_reads_untrusted_paths() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("account");
    let picture = root.join("ReceiveFiles/截图.png");
    let outside = temp.path().join("another_account/ReceiveFiles/private.txt");
    let outside_similar_root = temp.path().join("account-copy/ReceiveFiles/secret.txt");
    let non_cache = root.join("other/private.txt");
    write(&picture, b"pixels");
    for path in [&outside, &outside_similar_root, &non_cache] {
        write(path, b"private");
    }
    let path_traversal = root.join(r"ReceiveFiles\..\..\another_account\ReceiveFiles\private.txt");
    let ads = format!("{}:secret", picture.display());
    fs::write(&ads, b"private").unwrap();
    let output = temp.path().join(BATCH);
    let photo = compressed_files(json!({"file_name":"D:\\local\\截图.png", "file_path":picture}));
    let untrusted = [
        outside,
        outside_similar_root,
        non_cache,
        path_traversal,
        ads.into(),
    ];
    let mut messages = vec![
        message(101, "请分析", String::new()),
        message(102, "不上传图片描述", photo),
    ];
    messages.extend(untrusted.iter().enumerate().map(|(index, path)| {
        message(
            103 + index as u64,
            "",
            files(json!({"file_name":"../private?.txt. ", "file_path":path})),
        )
    }));
    pack(&root, &messages, &output).unwrap();

    let actual = packed(&output);
    let markdown = "messages/2026-12-14_103001_101-107.md";
    assert_eq!(
        actual.keys().map(String::as_str).collect::<Vec<_>>(),
        ["files/102_截图.png", markdown]
    );
    assert_eq!(actual["files/102_截图.png"], b"pixels");
    let expected = "[2026-12-14 10:30:01] 请分析\n[2026-12-14 10:30:01] [图片] files/102_截图.png\n"
        .to_owned()
        + &"[2026-12-14 10:30:01] [文件] 未取到本地文件（private_.txt）\n".repeat(5);
    assert_eq!(actual[markdown], expected.into_bytes());
}

#[test]
fn uses_verified_original_and_preview_without_guessing_and_skips_large_files() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let photo = root.join("ReceiveFiles/photo.png");
    let preview = root.join("ReceiveFiles/preview.png");
    let original = root.join("originalImgfiles/photo.png");
    let other_chat = root.join("other/ReceiveFiles/guess.txt");
    let large = root.join("ReceiveFiles/big.pdf");
    write(&photo, b"thumbnail");
    write(&preview, b"preview");
    write(&original, b"hello");
    write(&other_chat, b"other chat");
    File::create(&large)
        .unwrap()
        .set_len(ATTACHMENT_LIMIT + 1)
        .unwrap();
    let output = root.join(BATCH);
    let digest = "5d41402abc4b2a76b9719d911017c592"; // MD5 of the fixture bytes `hello`.
    let images = |name: &str, path: &Path| {
        files(json!({"file_name":name, "file_path":path, "file_md5":digest}))
    };
    let messages = [
        message(101, "", images("photo.png", &photo)),
        message(102, "", images("preview.png", &preview)),
        message(103, "", files(json!({"file_name":"guess.txt"}))),
        message(
            104,
            "",
            files(json!({"file_name":"big.pdf", "file_path":large})),
        ),
        message(105, "仍然转发后续文字", String::new()),
        message(
            106,
            &format!("/:um_begin{{md5: {digest}|x|y|photo.png}}/:um_end"),
            files(json!({"file_type":"Img"})),
        ),
    ];
    pack(root, &messages, &output).unwrap();

    let actual = packed(&output);
    assert_eq!(actual["files/101_photo.png"], b"hello");
    assert_eq!(actual["files/102_preview.png"], b"preview");
    assert_eq!(actual["files/106_photo.png"], b"hello");
    assert_eq!(actual.len(), 4);
    let transcript = std::str::from_utf8(&actual["messages/2026-12-14_103001_101-106.md"]).unwrap();
    assert!(transcript.contains("[文件] 未取到本地文件（guess.txt）\n"));
    assert!(transcript.contains("[文件] 附件超出内网收件大小限制，已跳过（big.pdf）\n"));
    assert!(transcript.contains("仍然转发后续文字\n"));
}

#[test]
fn forwarding_confirmation_requires_the_batch_stor_data_connection_and_226() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    let target = format!("STOR {BATCH}\r\n");
    // 快照之前的其他上传事务属于旧日志。
    write(
        &log,
        format!("STOR other.zip\r\n150 Opening data connection.\r\n{DONE}"),
    );
    let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
    append(&log, format!("{target}150 Opening data connection.\r\n{DONE}"));
    assert_eq!(
        receipt
            .read_receipt(&log, Instant::now() + Duration::from_secs(2))
            .unwrap(),
        Some(Receipt::Confirmed)
    );
}

#[test]
fn forwarding_confirmation_rejects_other_files_failures_and_incomplete_transfers() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    let target = format!("STOR {BATCH}\r\n");
    write(&log, "old\n");
    // 其他文件的完整事务与本批无关。
    let mut other = UploadConfirmation::start(&log, BATCH).unwrap();
    append(
        &log,
        format!("STOR other.zip\r\n150 Opening data connection.\r\n{DONE}"),
    );
    assert!(not_confirmed(&mut other, &log));

    // 本批 STOR 之后的明确失败回执应报告拒绝及其 FTP 状态码。
    let mut failed = UploadConfirmation::start(&log, BATCH).unwrap();
    append(&log, format!("{target}451 Local error.\r\n"));
    assert_eq!(
        failed
            .read_receipt(&log, Instant::now() + Duration::from_secs(2))
            .unwrap(),
        Some(Receipt::Rejected(451))
    );

    // 数据连接之后的非确认回执不确认。
    let mut closed = UploadConfirmation::start(&log, BATCH).unwrap();
    append(
        &log,
        format!("{target}150 Opening data connection.\r\n226 Data connection closed.\r\n"),
    );
    assert!(not_confirmed(&mut closed, &log));
}

#[test]
fn forwarding_requires_a_fresh_stor_after_interruption() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    write(&log, "old\n");
    for interruption in [
        "STOR other.zip\r\n150 Opening.\r\n",
        "150 Opening.\r\nMLSD\r\n150 Listing.\r\n",
        "150 Opening.\r\n426 Transfer aborted.\r\n",
        "150 Opening.\r\n125 Another connection.\r\n",
        "150 Opening.\r\n227 Entering Passive Mode.\r\n",
        "150 Opening.\r\n226 Closing data connection.\r\n",
    ] {
        let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
        append(&log, format!("STOR {BATCH}\r\n{interruption}{DONE}"));
        assert!(not_confirmed(&mut receipt, &log), "{interruption}");
        append(&log, format!("STOR {BATCH}\r\n125 Opening.\r\n{DONE}"));
        assert!(confirmed(&mut receipt, &log));
    }
}

#[test]
fn forwarding_keeps_listing_support_after_an_empty_log() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    write(&log, "");
    let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
    receipt.observe_empty_log(&log);
    append(
        &log,
        format!(
            "MLSD\r\n150 Listing.\r\n226 Closing data connection.\r\n\
             STOR {BATCH}\r\n150 Opening.\r\n{DONE}"
        ),
    );
    assert!(confirmed(&mut receipt, &log));
}
#[test]
fn forwarding_confirmation_ignores_an_old_partial_command() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    write(&log, "old log prefix with an incomplete command: ST");
    let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
    // 旧日志的半行不能与本批 STOR 拼接；数据连接无法归属到本批。
    append(
        &log,
        format!("OR {BATCH}\r\n150 Opening data connection.\r\n{DONE}"),
    );
    assert!(not_confirmed(&mut receipt, &log));
}

#[test]
fn forwarding_confirmation_waits_for_a_complete_final_line() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    write(&log, "old\n");
    let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
    let mut bytes = format!("STOR {BATCH}\r\n150 Opening data connection.\r\n").into_bytes();
    bytes.extend_from_slice(b"<MASK> \x81\x40 226 Transfer com");
    append(&log, bytes);
    assert!(not_confirmed(&mut receipt, &log));
    append(&log, b"plete."); // 未换行的半行不确认。
    assert!(not_confirmed(&mut receipt, &log));
    append(&log, b"\r\n");
    assert!(confirmed(&mut receipt, &log));
}

#[test]
fn confirmation_ignores_a_new_command_joined_to_an_unterminated_old_line() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    write(&log, "old log prefix without a newline: ");
    let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
    // 旧日志未换行的半行会吞掉紧随其后的 STOR，其数据连接无法确认本次上传。
    append(
        &log,
        format!("STOR {BATCH}\r\n150 Opening data connection.\r\n{DONE}"),
    );
    assert!(not_confirmed(&mut receipt, &log));

    // 先结束旧半行后，全新的本批事务才能确认。
    let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
    append(
        &log,
        format!("\r\nSTOR {BATCH}\r\n150 Opening data connection.\r\n{DONE}"),
    );
    assert!(confirmed(&mut receipt, &log));
}

#[test]
fn confirmation_tracks_an_observed_empty_replacement_without_reusing_previous_stor() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    write(&log, "old\n");
    let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
    append(&log, format!("STOR {BATCH}\r\n"));
    assert!(!confirmed(&mut receipt, &log));

    fs::rename(&log, temp.path().join("rotated.log")).unwrap();
    let exclusive_writer = OpenOptions::new()
        .create_new(true)
        .write(true)
        .share_mode(0)
        .open(&log)
        .unwrap();
    receipt.observe_empty_log(&log);
    drop(exclusive_writer);
    append(&log, DONE);
    // 上一代的 STOR 不能关联到新日志的 226。
    assert!(not_confirmed(&mut receipt, &log));
    // 新日志中的新批次仍需自己的完整事务。
    let mut fresh = UploadConfirmation::start(&log, BATCH).unwrap();
    append(
        &log,
        format!("STOR {BATCH}\r\n150 Opening data connection.\r\n{DONE}"),
    );
    assert!(confirmed(&mut fresh, &log));
}

#[test]
fn forwarding_receipt_ignores_a_late_226_and_confirms_its_own_data_connection() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    write(&log, "previous session\n");
    let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
    append(&log, format!("STOR {BATCH}\r\n"));
    assert!(not_confirmed(&mut receipt, &log));
    // 客户端按缓冲成批落盘，上一次尝试迟到的 226 会落在本批 STOR 之后；
    // 没有本批的数据连接就不能确认，也不能因此判为无法归属而中断重试。
    append(&log, DONE);
    assert!(not_confirmed(&mut receipt, &log));
    append(&log, format!("150 Opening data connection.\r\n{DONE}"));
    assert!(confirmed(&mut receipt, &log));
}

#[test]
fn forwarding_receipt_ignores_a_226_for_an_unrelated_data_connection() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    // 快照之前已有其他上传者的数据连接在途，其回执不能确认本批。
    write(&log, "150 Opening data connection for other.zip.\r\n");
    let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
    append(&log, format!("STOR {BATCH}\r\n{DONE}"));
    assert!(not_confirmed(&mut receipt, &log));
}

#[test]
fn forwarding_receipt_accepts_a_listing_before_the_batch_overwrite() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    write(&log, "previous session\n");
    let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
    // 目标位置已有同名文件时客户端先列目录再覆盖，列举回执不属于本批事务。
    append(
        &log,
        format!(
            "状态: 读取目录列表...\r\n命令: MLSD\r\n\
             响应: 150 File status okay; about to open data connection.\r\n\
             响应: 226 Closing data connection.\r\n命令: PASV\r\n\
             响应: 227 Entering Passive Mode (10,116,156,104,31,157)\r\n\
             命令: STOR {BATCH}\r\n\
             响应: 150 File status okay; about to open data connection.\r\n{DONE}"
        ),
    );
    assert!(confirmed(&mut receipt, &log));
}

#[test]
fn forwarding_upload_preserves_the_batch_when_only_a_foreign_226_follows_its_stor() {
    let temp = tempdir().unwrap();
    let transfer = fake_transfer(temp.path());
    let zip = temp.path().join(BATCH);
    write(&zip, b"archive");
    // 快照前的外来事务已结束，其 226 属于旧日志。
    write(
        &transfer.log,
        b"STOR other.zip\r\n150 Opening data connection.\r\n226 Transfer complete.\r\n",
    );
    let (child, stopped) = FakeChild::exiting(0);
    let result = transfer.forwarding_upload(
        &zip,
        (Duration::from_secs(1), Duration::from_millis(80)),
        |_| {
            append(&transfer.log, format!("STOR {BATCH}\r\n{DONE}"));
            Ok(child)
        },
    );
    assert_eq!(
        result.unwrap_err(),
        "GreeneTrans 上传确认超时，待发包已保留"
    );
    assert!(!stopped.load(Ordering::SeqCst));
    assert_eq!(fs::read(&zip).unwrap(), b"archive");
}

#[test]
fn forwarding_launches_from_an_unfinished_log_but_clipboard_still_checks_it() {
    let temp = tempdir().unwrap();
    let transfer = fake_transfer(temp.path());
    let zip = temp.path().join(BATCH);
    write(&zip, b"archive");
    let timeouts = (Duration::from_secs(1), Duration::from_secs(1));
    for old in ["STOR other.zip\r\n", "150 Opening.\r\n", "STOR other"] {
        write(&transfer.log, old);
        let (child, _) = FakeChild::exiting(0);
        transfer
            .forwarding_upload(&zip, timeouts, |_| {
                append(&transfer.log, format!("\r\nSTOR {BATCH}\r\n150 Opening.\r\n{DONE}"));
                Ok(child)
            })
            .unwrap();
    }
    let clipboard = temp.path().join(CLIPBOARD_ZIP);
    write(&clipboard, b"clipboard");
    write(&transfer.log, "STOR other.zip\r\n");
    assert!(matches!(
        transfer.invoke_with(&clipboard, UploadKind::Clipboard, timeouts, no_launch),
        Err(UploadFailure(Cause::Upload, ClipboardFailure::NotStarted(_)))
    ));
}

#[test]
fn forwarding_never_joins_an_old_partial_header_to_a_new_command() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    write(&log, "2026-12-29 16:12:13 7904 1 命令: ");
    let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
    append(&log, format!("STOR {BATCH}\r\n150 Opening.\r\n{DONE}"));
    assert!(not_confirmed(&mut receipt, &log));
    append(&log, format!("STOR {BATCH}\r\n125 Opening.\r\n{DONE}"));
    assert!(confirmed(&mut receipt, &log));
}

#[test]
fn forwarding_follows_only_the_target_process_and_connection() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    let own = "2026-12-29 16:12:13 7904 1 ";
    for other in ["2026-12-29 16:12:13 7904 2 ", "2026-12-29 16:12:13 7905 1 "] {
        let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
        append(&log, format!("{own}命令: STOR {BATCH}\r\n{other}150 Opening.\r\n{own}{DONE}"));
        assert!(not_confirmed(&mut receipt, &log));
        append(&log, format!("{other}550 Denied.\r\n{own}125 Opening.\r\n{other}MLSD\r\n{other}150 Listing.\r\n{other}{DONE}"));
        assert!(not_confirmed(&mut receipt, &log));
        append(&log, format!("{own}响应: {DONE}"));
        assert!(confirmed(&mut receipt, &log));
    }
}

#[test]
fn forwarding_retry_can_finish_on_a_new_connection_without_the_old_receipt() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    let old = "2026-12-29 16:12:13 7904 1 ";
    for new in ["2026-12-29 16:12:14 7904 2 ", "2026-12-29 16:12:14 7905 1 "] {
        let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
        append(&log, format!("{old}STOR {BATCH}\r\n{old}150 Opening.\r\n{new}STOR {BATCH}\r\n{new}{DONE}"));
        assert!(not_confirmed(&mut receipt, &log));
        append(&log, format!("{new}150 Opening.\r\n{old}550 Denied.\r\n{new}{DONE}"));
        assert!(confirmed(&mut receipt, &log));
    }
}

#[test]
fn forwarding_does_not_mix_anonymous_and_identified_records() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    let id = "2026-12-29 16:12:13 7904 1 ";
    for (command, open, done) in [(id, "", id), ("", id, id), (id, id, ""), ("", "", id)] {
        let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
        append(&log, format!("{command}STOR {BATCH}\r\n{open}150 Opening.\r\n{done}{DONE}"));
        assert!(not_confirmed(&mut receipt, &log));
    }
}

#[test]
fn confirmation_accepts_a_log_created_after_an_absent_snapshot() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    // 快照时日志不存在；其后新建的日志只按回执内容归属，不看创建时间。
    let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
    append(
        &log,
        format!("STOR {BATCH}\r\n150 Opening data connection.\r\n{DONE}"),
    );
    assert!(confirmed(&mut receipt, &log));
}

#[test]
fn confirmation_rejects_replaced_and_rewritten_logs() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    let stale = temp.path().join("older.log");
    write(&log, "before\n");
    write(&stale, format!("before\nSTOR {BATCH}\r\n{DONE}"));
    let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
    fs::rename(&log, temp.path().join("rotated.log")).unwrap();
    fs::rename(stale, &log).unwrap();
    assert!(receipt
        .read(&log, Instant::now() + Duration::from_secs(2))
        .is_err());
    let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
    write(
        &log,
        format!("different contents padded to exceed previous length\r\nSTOR {BATCH}\r\n{DONE}"),
    );
    assert!(receipt
        .read(&log, Instant::now() + Duration::from_secs(2))
        .is_err());
}

#[test]
fn confirmation_rejects_a_replaced_log_even_with_a_complete_transaction() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    let old = format!("previous session\nSTOR {BATCH}\r\n");
    write(&log, &old);
    let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
    fs::rename(&log, temp.path().join("rotated.log")).unwrap();
    write(
        &log,
        format!("{old}STOR {BATCH}\r\n150 Opening data connection.\r\n{DONE}"),
    );
    // 日志文件已被替换，其中任何事务都不能归属到本次上传。
    assert_eq!(
        receipt
            .read_receipt(&log, Instant::now() + Duration::from_secs(2))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
}

fn junction(link: &Path, target: &Path) {
    use windows_sys::Win32::{
        Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT},
        System::IO::DeviceIoControl,
    };

    fs::create_dir_all(link).unwrap();
    let file = OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(link)
        .unwrap();
    let print: Vec<_> = target.as_os_str().encode_wide().collect();
    let substitute: Vec<_> = r"\??\"
        .encode_utf16()
        .chain(print.iter().copied())
        .collect();
    let substitute_len = u16::try_from(substitute.len() * 2).unwrap();
    let print_len = u16::try_from(print.len() * 2).unwrap();
    let mut data = Vec::new();
    data.extend(0xA000_0003u32.to_le_bytes()); // IO_REPARSE_TAG_MOUNT_POINT
    data.extend((8 + substitute_len + print_len + 4).to_le_bytes());
    data.extend(0u16.to_le_bytes()); // Reserved
    for offset in [0, substitute_len, substitute_len + 2, print_len] {
        data.extend(offset.to_le_bytes());
    }
    for value in substitute.into_iter().chain([0]).chain(print).chain([0]) {
        data.extend(value.to_le_bytes());
    }
    let mut returned = 0;
    // SAFETY: 有效本地目录和完整挂载点缓冲区；同步调用不借用到返回以后。
    let success = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            0x0009_00a4, // FSCTL_SET_REPARSE_POINT
            data.as_ptr().cast(),
            u32::try_from(data.len()).unwrap(),
            ptr::null_mut(),
            0,
            &raw mut returned,
            ptr::null_mut(),
        )
    };
    assert_ne!(
        success,
        0,
        "无法创建真实 junction：{}",
        io::Error::last_os_error()
    );
}

#[test]
fn attachment_search_does_not_follow_a_cache_junction_outside_the_account() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("account");
    let linked = root.join("ReceiveFiles/linked");
    let outside = temp.path().join("private");
    write(&outside.join("photo.png"), b"hello");
    junction(&linked, &outside);
    let messages = [message(
        101,
        "",
        files(json!({
            "file_name":"photo.png",
            "file_path":linked.join("photo.png"),
            "file_md5":"5d41402abc4b2a76b9719d911017c592",
        })),
    )];
    let output = temp.path().join(BATCH);
    pack(&root, &messages, &output).unwrap();
    let actual = packed(&output);
    assert_eq!(actual.len(), 1);
    let transcript = &actual["messages/2026-12-14_103001_101.md"];
    assert_eq!(
        transcript,
        "[2026-12-14 10:30:01] [图片] 未取到本地文件（photo.png）\n".as_bytes()
    );
}

#[test]
fn client_zip_uses_the_final_dos_path_of_a_local_directory_alias() {
    let temp = tempdir().unwrap();
    let real = temp.path().join("batch storage");
    let alias = temp.path().join("state");
    let zip = real.join(BATCH);
    write(&zip, b"local batch");
    junction(&alias, &real);
    assert_eq!(verified_local_file(&alias.join(BATCH)).unwrap(), zip);
}

#[test]
fn in_folders_resolves_the_managed_install_and_rejects_stale_profiles() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let programs = root.join("Program Files (x86)");
    let appdata = root.join("AppData");
    let install = root.join("managed install");
    let user_log = root.join("managed log");
    fs::create_dir_all(&install).unwrap();
    fs::create_dir_all(&user_log).unwrap();
    junction(&programs.join("GreeneTransClient"), &install);
    junction(&appdata.join("GreeneTrans"), &user_log);
    fs::write(install.join("GreeneTransClientTool.exe"), b"synthetic tool").unwrap();

    let transfer = Transfer::in_folders(&programs, &appdata, Some(&appdata)).unwrap();
    assert_eq!(transfer.tool, install.join("GreeneTransClientTool.exe"));
    assert_eq!(transfer.log, user_log.join("log.txt"));
    assert!(!transfer.log.exists());

    // 允许首次使用时还没有日志；目录、不可读文件不可用状态在采集前拒绝。
    let stale = Transfer::in_folders(&programs, &appdata, Some(&root.join("OldProfile")));
    assert!(stale
        .err()
        .is_some_and(|error| error.cause == Cause::TransferProfile && error.reason.contains("与当前 Windows 用户不一致")));
    let missing_profile = Transfer::in_folders(&programs, &appdata, None);
    assert!(missing_profile
        .err()
        .is_some_and(|error| error.cause == Cause::TransferProfile && error.reason.contains("与当前 Windows 用户不一致")));

    fs::create_dir(&transfer.log).unwrap();
    let reason = Transfer::in_folders(&programs, &appdata, Some(&appdata))
        .err()
        .expect("日志目录不是可读日志");
    assert!(reason.reason.contains("无法读取 GreeneTrans 日志"), "{reason}");
    assert_eq!(reason.cause, Cause::TransferLog);

    fs::remove_file(install.join("GreeneTransClientTool.exe")).unwrap();
    let reason = Transfer::in_folders(&programs, &appdata, Some(&appdata))
        .err()
        .unwrap();
    assert!(
        reason.reason.contains("未找到本地安装的 GreeneTrans 客户端"),
        "{reason}"
    );
}

fn no_launch(_: &mut Command) -> io::Result<FakeChild> {
    panic!("must not launch the managed client");
}

fn interrupted_launch(_: &mut Command) -> io::Result<FakeChild> {
    Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
}

fn denied_launch(_: &mut Command) -> io::Result<FakeChild> {
    Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))
}

#[test]
fn invoke_preflight_failures_never_launch() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let transfer = fake_transfer(root);
    let timeouts = (Duration::from_secs(1), Duration::from_millis(50));
    let batch = root.join(BATCH);
    write(&batch, b"synthetic batch bytes");

    let missing = root.join("missing.zip");
    assert_eq!(
        transfer.upload(&missing, Command::spawn).unwrap_err(),
        UploadFailure(Cause::Storage, ClipboardFailure::NotStarted("GreeneTrans 待发包路径不可用".into()))
    );

    let wrong_name = root.join("other.zip");
    write(&wrong_name, b"bytes");
    assert_eq!(
        transfer.invoke_with(&wrong_name, UploadKind::Clipboard, timeouts, no_launch),
        Err(UploadFailure(Cause::Storage, ClipboardFailure::NotStarted(
            "红区粘贴板上传只允许使用预留的固定 ZIP 名称".into()
        )))
    );

    let directory_log = fake_transfer(&root.join("state"));
    fs::create_dir_all(&directory_log.log).unwrap();
    assert_eq!(
        directory_log.invoke_with(&batch, UploadKind::Forwarding, timeouts, no_launch),
        Err(UploadFailure(Cause::TransferLog, ClipboardFailure::NotStarted(
            "无法读取 GreeneTrans 日志，请检查当前用户的客户端配置".into()
        )))
    );

    let clipboard_zip = root.join(CLIPBOARD_ZIP);
    write(&clipboard_zip, b"bytes");
    for (kind, zip_path, expected) in [
        (
            UploadKind::Forwarding,
            &batch as &Path,
            "上传在启动前已停止",
        ),
        (
            UploadKind::Clipboard,
            &clipboard_zip as &Path,
            "上传在启动前已停止",
        ),
    ] {
        assert_eq!(
            transfer.invoke_with(zip_path, kind, timeouts, interrupted_launch,),
            Err(UploadFailure(Cause::Other, ClipboardFailure::NotStarted(expected.into())))
        );
    }
    assert_eq!(
        transfer.invoke_with(
            &clipboard_zip,
            UploadKind::Clipboard,
            timeouts,
            denied_launch,
        ),
        Err(UploadFailure(Cause::TransferInstall, ClipboardFailure::NotStarted(
            "无法启动 GreeneTrans，请检查受管理的客户端安装".into()
        )))
    );
}

#[test]
fn invoke_with_fake_child_confirms_and_classifies_forwarding_outcomes() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let transfer = fake_transfer(root);
    let zip = root.join(BATCH);
    write(&zip, b"synthetic batch bytes");
    let log = transfer.log.clone();
    let timeouts = (Duration::from_secs(1), Duration::from_secs(2));

    let (child, _stopped) = FakeChild::scripted([FakeWait::Running, FakeWait::Exit(0)], None);
    let writing = {
        let log = log.clone();
        move |_: &mut Command| -> io::Result<FakeChild> {
            append(
                &log,
                format!("STOR {BATCH}\r\n150 Opening data connection.\r\n{DONE}"),
            );
            Ok(child)
        }
    };
    assert_eq!(
        transfer.invoke_with(&zip, UploadKind::Forwarding, timeouts, writing),
        Ok(())
    );

    let (child, _stopped) = FakeChild::exiting(17);
    assert_eq!(
        transfer.invoke_with(&zip, UploadKind::Forwarding, timeouts, |_| Ok(child),),
        Err(UploadFailure(Cause::Upload, ClipboardFailure::Unconfirmed(
            "GreeneTrans 上传工具失败，请检查客户端".into()
        )))
    );

    let (child, stopped) = FakeChild::scripted([], None);
    let outcome = transfer.invoke_with(
        &zip,
        UploadKind::Forwarding,
        (Duration::from_millis(60), Duration::from_millis(50)),
        |_| Ok(child),
    );
    assert_eq!(
        outcome,
        Err(UploadFailure(Cause::Upload, ClipboardFailure::Unconfirmed(
            "GreeneTrans 上传工具超时，待发包已保留".into()
        )))
    );
    assert!(stopped.load(Ordering::SeqCst));

    let (child, stopped) = FakeChild::scripted([FakeWait::WaitError], None);
    assert_eq!(
        transfer.invoke_with(&zip, UploadKind::Forwarding, timeouts, |_| Ok(child),),
        Err(UploadFailure(Cause::Upload, ClipboardFailure::Unconfirmed(
            "无法确认 GreeneTrans 上传工具的退出结果".into()
        )))
    );
    assert!(stopped.load(Ordering::SeqCst));

    let (child, _stopped) = FakeChild::exiting(0);
    let fresh = fake_transfer(&root.join("fresh"));
    fs::create_dir_all(fresh.log.parent().unwrap()).unwrap();
    assert_eq!(
        fresh.invoke_with(
            &zip,
            UploadKind::Forwarding,
            (Duration::from_secs(1), Duration::from_millis(30)),
            |_| Ok(child),
        ),
        Err(UploadFailure(Cause::Upload, ClipboardFailure::Unconfirmed(
            "GreeneTrans 上传确认超时，待发包已保留".into()
        )))
    );
}

#[test]
fn invoke_with_fake_child_classifies_strict_clipboard_receipts() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let transfer = fake_transfer(root);
    let zip = root.join(CLIPBOARD_ZIP);
    write(&zip, b"synthetic clipboard bytes");
    let log = transfer.log.clone();
    // The log exists before the boundary snapshot, as with a running client.
    write(&log, b"");
    let prefix = "<MASK> <MASK> <MASK> ";
    let timeouts = (Duration::from_secs(1), Duration::from_secs(2));

    let (child, _stopped) = FakeChild::exiting(0);
    let confirmed = {
        let log = log.clone();
        move |_: &mut Command| -> io::Result<FakeChild> {
            append(
                &log,
                format!("{prefix}STOR {CLIPBOARD_ZIP}\r\n{prefix}150 Opening data connection.\r\n{prefix}{DONE}"),
            );
            Ok(child)
        }
    };
    assert_eq!(
        transfer.invoke_with(&zip, UploadKind::Clipboard, timeouts, confirmed),
        Ok(())
    );

    let (child, _stopped) = FakeChild::exiting(17);
    let rejected = {
        let log = log.clone();
        move |_: &mut Command| -> io::Result<FakeChild> {
            append(
                &log,
                format!("STOR {CLIPBOARD_ZIP}\r\n550 Overwrite denied.\r\n"),
            );
            Ok(child)
        }
    };
    assert_eq!(
        transfer.invoke_with(&zip, UploadKind::Clipboard, timeouts, rejected),
        Err(UploadFailure(Cause::Upload, ClipboardFailure::Rejected(
            "GreeneTrans 服务端拒绝本次固定包名上传（FTP 550）".into()
        )))
    );

    let (child, _stopped) = FakeChild::exiting(0);
    let rejected_after_exit = {
        let log = log.clone();
        move |_: &mut Command| -> io::Result<FakeChild> {
            append(
                &log,
                format!("STOR {CLIPBOARD_ZIP}\r\n553 Requested action not taken.\r\n"),
            );
            Ok(child)
        }
    };
    assert_eq!(
        transfer.invoke_with(&zip, UploadKind::Clipboard, timeouts, rejected_after_exit),
        Err(UploadFailure(Cause::Upload, ClipboardFailure::Rejected(
            "GreeneTrans 服务端拒绝本次固定包名上传（FTP 553）".into()
        )))
    );

    let (child, _stopped) = FakeChild::exiting(0);
    let late = {
        let log = log.clone();
        move |_: &mut Command| -> io::Result<FakeChild> {
            append(&log, DONE);
            Ok(child)
        }
    };
    assert_eq!(
        transfer.invoke_with(&zip, UploadKind::Clipboard, timeouts, late),
        Err(UploadFailure(Cause::Upload, ClipboardFailure::Unconfirmed(
            "无法将 GreeneTrans 新日志归属到本次上传".into()
        )))
    );

    let (child, stopped) = FakeChild::scripted([], Some(5));
    assert_eq!(
        transfer.invoke_with(
            &zip,
            UploadKind::Clipboard,
            (Duration::from_millis(60), Duration::from_millis(50)),
            |_| Ok(child),
        ),
        Err(UploadFailure(Cause::Upload, ClipboardFailure::Unconfirmed(
            CHILD_CLEANUP_UNCONFIRMED.into()
        )))
    );
    assert!(stopped.load(Ordering::SeqCst));
}

#[test]
fn clipboard_overwrite_confirms_only_the_upload_after_a_complete_listing() {
    let temp = tempdir().unwrap();
    let transfer = fake_transfer(temp.path());
    let zip = temp.path().join(CLIPBOARD_ZIP);
    write(&zip, b"synthetic clipboard bytes");
    let own = "2026-12-29 16:12:13 7904 1 ";
    let (child, _stopped) = FakeChild::exiting(0);
    let result = transfer.invoke_with(
        &zip,
        UploadKind::Clipboard,
        (Duration::from_secs(1), Duration::from_secs(2)),
        |_| {
            append(
                &transfer.log,
                format!(
                    "{own}命令: MLSD\r\n\
                     {own}响应: 150 File status okay; about to open data connection.\r\n\
                     {own}响应: 226 Closing data connection.\r\n\
                     {own}命令: PASV\r\n\
                     {own}响应: 227 Entering Passive Mode (10,116,156,104,31,157)\r\n\
                     {own}命令: STOR {CLIPBOARD_ZIP}\r\n\
                     {own}响应: 150 Opening data connection.\r\n{own}响应: {DONE}"
                ),
            );
            Ok(child)
        },
    );
    assert_eq!(result, Ok(()));
}

#[test]
fn clipboard_never_joins_data_replies_across_processes_or_connections() {
    let own = "2026-12-29 16:12:13 7904 1 ";
    for other in ["2026-12-29 16:12:13 7904 2 ", "2026-12-29 16:12:13 7905 1 ", ""] {
        for (opening, completion) in [(own, other), (other, own), (other, other)] {
            let temp = tempdir().unwrap();
            let transfer = fake_transfer(temp.path());
            let zip = temp.path().join(CLIPBOARD_ZIP);
            write(&zip, b"synthetic clipboard bytes");
            let (child, _stopped) = FakeChild::exiting(0);
            let result = transfer.invoke_with(
                &zip,
                UploadKind::Clipboard,
                (Duration::from_secs(1), Duration::from_secs(2)),
                |_| {
                    append(
                        &transfer.log,
                        format!(
                            "{own}命令: STOR {CLIPBOARD_ZIP}\r\n\
                             {opening}响应: 150 Opening data connection.\r\n\
                             {completion}响应: {DONE}"
                        ),
                    );
                    Ok(child)
                },
            );
            assert!(matches!(
                result,
                Err(UploadFailure(Cause::Upload, ClipboardFailure::Unconfirmed(_)))
            ));
        }
    }
}

#[test]
fn clipboard_listing_cannot_supply_the_upload_data_connection() {
    let own = "2026-12-29 16:12:13 7904 1 ";
    let other = "2026-12-29 16:12:13 7904 2 ";
    let opening = format!("{own}响应: 150 Opening data connection.\r\n");
    for (end, upload_opening) in [
        (String::new(), ""),
        (format!("{other}响应: {DONE}"), ""),
        (format!("{own}响应: {DONE}"), ""),
        (String::new(), opening.as_str()),
        (format!("{other}响应: {DONE}"), opening.as_str()),
    ] {
        let temp = tempdir().unwrap();
        let log = temp.path().join("log.txt");
        let mut receipt = UploadConfirmation::at_boundary(&log, CLIPBOARD_ZIP, true).unwrap();
        append(
            &log,
            format!(
                "{own}命令: MLSD\r\n{own}响应: 150 Listing.\r\n{end}\
                 {own}命令: STOR {CLIPBOARD_ZIP}\r\n{upload_opening}{own}响应: {DONE}"
            ),
        );
        assert!(not_confirmed(&mut receipt, &log));
    }
}

#[test]
fn clipboard_protocol_records_start_at_the_first_protocol_field() {
    assert_eq!(
        clipboard_protocol_record(b"  <MASK> STOR x.zip\r\n"),
        b"STOR x.zip"
    );
    assert_eq!(
        clipboard_protocol_record(b"2026-01-01 226 Transfer complete.\r\n"),
        b"226 Transfer complete."
    );
    assert_eq!(
        clipboard_protocol_record(b"plain log line"),
        b"plain log line"
    );
    // An earlier reply wins over a later data command.
    assert_eq!(
        clipboard_protocol_record(b"226 first STOR x.zip"),
        b"226 first STOR x.zip"
    );
}

#[test]
fn clipboard_receipt_scan_requires_one_complete_data_transaction() {
    let name = CLIPBOARD_ZIP.as_bytes();
    let mut receipt = ClipboardReceipt::default();
    receipt
        .scan(b"STOR jchtools_red_clipboard_v1.zip\r\n", name)
        .unwrap();
    assert!(receipt
        .scan(b"STOR jchtools_red_clipboard_v1.zip\r\n", name)
        .is_err());
    receipt
        .scan(b"150 Opening data connection.\r\n", name)
        .unwrap();
    assert!(receipt.scan(b"226 Transfer complete.\r\n", name).is_ok());
    assert_eq!(receipt.terminal, Some(Receipt::Confirmed));

    let mut rejected = ClipboardReceipt::default();
    rejected
        .scan(format!("STOR {CLIPBOARD_ZIP}\r\n").as_bytes(), name)
        .unwrap();
    rejected.scan(b"553 Overwrite denied.\r\n", name).unwrap();
    assert_eq!(rejected.terminal, Some(Receipt::Rejected(553)));

    let mut early = ClipboardReceipt::default();
    early
        .scan(format!("STOR {CLIPBOARD_ZIP}\r\n").as_bytes(), name)
        .unwrap();
    assert!(early.scan(DONE.as_bytes(), name).is_err());

    let mut discarded = ClipboardReceipt {
        discard_prefix: true,
        ..ClipboardReceipt::default()
    };
    discarded.scan(b"226 Transfer complete.\r\n", name).unwrap();
    assert!(!discarded.discard_prefix);
    assert_eq!(discarded.terminal, None);
}

#[test]
fn log_boundary_rejects_visible_open_transactions_only() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    let check = |content: &[u8]| -> bool {
        write(&log, content);
        let mut file = File::open(&log).unwrap();
        check_log_boundary(&mut file, content.len() as u64).is_ok()
    };
    assert!(check(b""));
    assert!(check(b"226 Transfer complete.\r\n"));
    assert!(check(
        b"MLSD\r\n150 Listing.\r\n226 Closing data connection.\r\n"
    ));
    assert!(check(b"LIST\r\n125 Listing.\r\n250 Listing complete.\r\n"));
    assert!(!check(b"MLSD\r\n150 Listing.\r\n226-Closing.\r\n"));
    assert!(check(
        "2026-12-29 16:12:13 7904 1 响应: 226 Transfer complete.\r\n\
         2026-12-29 16:12:13 7904 1 状态: 文件传输成功，传输了 264,125 字节 (用时1 秒)\r\n\
         2026-12-29 16:13:13 7904 1 状态: 已从服务器断开\r\n"
            .as_bytes()
    ));
    assert!(!check(
        "命令: STOR other.zip\r\n状态: 已传输 1,550 字节\r\n".as_bytes()
    ));
    assert!(check(b"451 Local error.\r\n"));
    assert!(check(b"unrelated log line\r\n"));
    assert!(!check(b"STOR x.zip\r\n"));
    assert!(!check(
        "2026-12-29 16:12:13 7904 1 命令: STOR x.zip\r\n\
         2026-12-29 16:12:13 7904 2 响应: 226 Transfer complete.\r\n"
            .as_bytes()
    ));
    assert!(!check(b"150 Opening data connection.\r\n"));
    assert!(!check(
        b"125 Data connection already open; transfer starting.\r\n"
    ));
}

#[test]
fn status_messages_cannot_supply_or_invalidate_transfer_receipts() {
    for reusable_batch in [false, true] {
        let mut receipt = ClipboardReceipt {
            reusable_batch,
            ..Default::default()
        };
        let name = b"test.zip";
        for line in [
            "2026-12-29 16:12:11 550 1 命令: STOR test.zip",
            "状态: 已传输 264,150 字节",
            "状态: 226 Transfer complete.",
        ] {
            receipt.scan(line.as_bytes(), name).unwrap();
        }
        assert!(receipt.terminal.is_none());
        for line in [
            "2026-12-29 16:12:12 550 1 响应: 125 Data connection already open.",
            "2026-12-29 16:12:13 550 1 响应: 226 Transfer complete.",
            "状态: 文件传输成功，传输了 264,125 字节",
        ] {
            receipt.scan(line.as_bytes(), name).unwrap();
        }
        assert!(matches!(receipt.terminal, Some(Receipt::Confirmed)));
    }
}

#[test]
fn log_boundary_and_length_helpers_are_bounded() {
    assert_eq!(bounded_len(5, 32), 5);
    assert_eq!(bounded_len(100, 32), 32);
    assert_eq!(bounded_len(u64::MAX, 32), 32);
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    write(&log, b"0123456789");
    let mut file = File::open(&log).unwrap();
    assert_eq!(log_boundary(&mut file, 0).unwrap(), [0; 32]);
    let mut expected = [0; 32];
    expected[27..].copy_from_slice(b"01234");
    assert_eq!(log_boundary(&mut file, 5).unwrap(), expected);
    let mut expected = [0; 32];
    expected[22..].copy_from_slice(b"0123456789");
    assert_eq!(log_boundary(&mut file, 10).unwrap(), expected);
    assert!(log_boundary(&mut file, 40).is_err());
}

#[test]
fn open_log_and_identity_classify_managed_log_files() {
    let temp = tempdir().unwrap();
    let missing = temp.path().join("missing.txt");
    assert!(open_log(&missing, false).unwrap().is_none());
    let log = temp.path().join("log.txt");
    write(&log, b"contents");
    let (file, metadata) = open_log(&log, false).unwrap().unwrap();
    assert_eq!(metadata.len(), 8);
    let identity = log_identity(&file).unwrap();
    let (again, _) = open_log(&log, false).unwrap().unwrap();
    assert_eq!(log_identity(&again).unwrap(), identity);
    let other = temp.path().join("other.txt");
    write(&other, b"contents");
    let (other_file, _) = open_log(&other, false).unwrap().unwrap();
    assert_ne!(log_identity(&other_file).unwrap(), identity);
    let error = open_log(temp.path(), false).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
}

#[test]
fn strict_confirmation_reads_clipboard_receipts_attributably() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    write(&log, "previous session without a newline");
    let mut receipt = UploadConfirmation::at_boundary(&log, CLIPBOARD_ZIP, true).unwrap();
    append(
        &log,
        format!(" continuation\r\nSTOR {CLIPBOARD_ZIP}\r\n150 Opening data connection.\r\n{DONE}"),
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    assert_eq!(
        receipt.read_receipt(&log, deadline).unwrap(),
        Some(Receipt::Confirmed)
    );

    let mut rejected = UploadConfirmation::at_boundary(&log, CLIPBOARD_ZIP, true).unwrap();
    append(
        &log,
        format!("STOR {CLIPBOARD_ZIP}\r\n550 Overwrite denied.\r\n"),
    );
    assert_eq!(
        rejected.read_receipt(&log, deadline).unwrap(),
        Some(Receipt::Rejected(550))
    );

    fs::remove_file(&log).unwrap();
    assert_eq!(
        rejected.read_receipt(&log, deadline).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn strict_confirmation_rejects_oversized_partial_lines() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    write(&log, "old\r\n");
    let mut receipt = UploadConfirmation::at_boundary(&log, CLIPBOARD_ZIP, true).unwrap();
    append(&log, vec![b'x'; 70_000]);
    assert_eq!(
        receipt
            .read_receipt(&log, Instant::now() + Duration::from_secs(2))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn log_busy_errors_are_only_sharing_or_lock_violations() {
    assert!(log_is_busy(&io::Error::from_raw_os_error(32))); // ERROR_SHARING_VIOLATION
    assert!(log_is_busy(&io::Error::from_raw_os_error(33))); // ERROR_LOCK_VIOLATION
    assert!(!log_is_busy(&io::Error::from_raw_os_error(2)));
    assert!(!log_is_busy(&io::Error::new(
        io::ErrorKind::InvalidData,
        "synthetic"
    )));
}

#[test]
fn discovery_reports_the_missing_folder_and_preserves_managed_profile_rules() {
    use windows_sys::Win32::UI::Shell::FOLDERID_ProgramFilesX86;

    let temp = tempdir().unwrap();
    let programs = temp.path().join("programs");
    let appdata = temp.path().join("fixture-profile");
    write(
        &programs.join("GreeneTransClient/GreeneTransClientTool.exe"),
        b"not executed",
    );
    let logs = crate::test_support::diagnostics(|| {
        let absent = Transfer::configured_with(|| Transfer::discover_in(|_| None, || None));
        assert_eq!(
            absent.err(),
            Some(Cause::TransferInstall.failure("无法定位 Windows 的 GreeneTrans 安装目录"))
        );
        let missing_profile = Transfer::configured_with(|| {
            Transfer::discover_in(
                |id| (id.data1 == FOLDERID_ProgramFilesX86.data1).then(|| programs.clone()),
                || panic!("cannot read inherited profile before discovering the managed path"),
            )
        });
        assert_eq!(
            missing_profile.err(),
            Some(Cause::TransferLog.failure("当前用户的应用数据目录不可用，无法读取 GreeneTrans 日志"))
        );
        let transfer = Transfer::configured_with(|| {
            Transfer::discover_in(
                |id| {
                    Some(if id.data1 == FOLDERID_ProgramFilesX86.data1 {
                        programs.clone()
                    } else {
                        appdata.clone()
                    })
                },
                || Some(appdata.clone()),
            )
        })
        .unwrap();
        assert_eq!(transfer.log, appdata.join("GreeneTrans/log.txt"));
    });
    assert!(logs.contains("outcome=\"rejected\""));
    assert!(logs.contains("outcome=\"local_ready\""));
}

#[test]
fn forwarding_upload_reports_confirmation_without_logging_payload() {
    let temp = tempdir().unwrap();
    let transfer = fake_transfer(temp.path());
    let zip = temp.path().join(BATCH);
    let payload = b"fixture payload must never enter logs";
    write(&zip, payload);
    let logs = crate::test_support::diagnostics(|| {
        let (child, stopped) = FakeChild::exiting(0);
        transfer
            .forwarding_upload(
                &zip,
                (Duration::from_secs(1), Duration::from_secs(1)),
                |_| {
                    append(
                        &transfer.log,
                        format!("STOR {BATCH}\r\n150 Opening data connection.\r\n{DONE}"),
                    );
                    Ok(child)
                },
            )
            .unwrap();
        assert!(!stopped.load(Ordering::SeqCst));
        assert_eq!(fs::read(&zip).unwrap(), payload);
    });
    assert!(logs.contains("outcome=\"confirmed\""));
    assert!(logs.contains("ftp_code=226"));
    assert!(!logs.contains(std::str::from_utf8(payload).unwrap()));
}

#[test]
fn non_profile_known_folder_resolves_an_absolute_path_and_unknown_id_fails() {
    use windows_sys::{core::GUID, Win32::UI::Shell::FOLDERID_System};

    let system = known_folder(&FOLDERID_System).unwrap();
    assert!(system.is_absolute());
    assert!(system.is_dir());
    assert!(known_folder(&GUID::from_u128(0)).is_none());
}

#[test]
fn exit_status_failure_does_not_attempt_to_kill_an_exited_process() {
    let temp = tempdir().unwrap();
    let transfer = fake_transfer(temp.path());
    let zip = temp.path().join(BATCH);
    write(&zip, b"archive");
    let (child, stopped) = FakeChild::scripted([FakeWait::ExitStatusError], None);
    let outcome =
        transfer.forwarding_upload(&zip, (Duration::from_secs(1), Duration::ZERO), |_| {
            Ok(child)
        });
    assert_eq!(
        outcome.unwrap_err(),
        "无法确认 GreeneTrans 上传工具的退出结果"
    );
    assert!(!stopped.load(Ordering::SeqCst));
}

#[test]
fn non_unicode_archive_name_is_rejected_before_upload() {
    use std::os::windows::ffi::OsStringExt as _;

    let temp = tempdir().unwrap();
    let transfer = fake_transfer(temp.path());
    let zip = temp.path().join(OsString::from_wide(&[
        0xd800,
        b'.'.into(),
        b'z'.into(),
        b'i'.into(),
        b'p'.into(),
    ]));
    fs::write(&zip, b"archive").unwrap();
    let result = transfer.forwarding_upload(&zip, (Duration::ZERO, Duration::ZERO), no_launch);
    assert_eq!(result.unwrap_err(), "GreeneTrans 待发包名称不可用");
}

#[test]
fn log_errors_after_launch_preserve_the_archive_with_a_distinct_reason() {
    let temp = tempdir().unwrap();
    let transfer = fake_transfer(temp.path());
    let zip = temp.path().join(BATCH);
    write(&zip, b"archive");
    let timeouts = (Duration::from_secs(1), Duration::from_secs(1));

    write(&transfer.log, b"prior log\n");
    let (child, _) = FakeChild::exiting(0);
    let changed = transfer.forwarding_upload(&zip, timeouts, |_| {
        write(&transfer.log, format!("rewritten\nSTOR {BATCH}\r\n{DONE}"));
        Ok(child)
    });
    assert_eq!(
        changed.unwrap_err(),
        "无法核实本次 GreeneTrans 新日志，待发包已保留"
    );

    let (child, _) = FakeChild::exiting(0);
    let unreadable = transfer.forwarding_upload(&zip, timeouts, |_| {
        fs::remove_file(&transfer.log).unwrap();
        fs::create_dir(&transfer.log).unwrap();
        Ok(child)
    });
    assert_eq!(unreadable.unwrap_err(), LOG_ERROR);
    assert_eq!(fs::read(&zip).unwrap(), b"archive");
}

#[test]
fn strict_receipt_timeout_and_failed_cleanup_are_unconfirmed() {
    let temp = tempdir().unwrap();
    let transfer = fake_transfer(temp.path());
    let zip = temp.path().join(CLIPBOARD_ZIP);
    write(&zip, b"archive");
    write(&transfer.log, b"");

    let (child, stopped) = FakeChild::scripted([], None);
    let timeout = transfer.invoke_with(
        &zip,
        UploadKind::Clipboard,
        (Duration::ZERO, Duration::ZERO),
        |_| Ok(child),
    );
    assert_eq!(
        timeout.unwrap_err().1,
        ClipboardFailure::Unconfirmed("GreeneTrans 上传工具超时，上传结果未知".into())
    );
    assert!(stopped.load(Ordering::SeqCst));
    let (child, stopped) = FakeChild::scripted([FakeWait::WaitError], Some(5));
    let cleanup = transfer.invoke_with(
        &zip,
        UploadKind::Clipboard,
        (Duration::ZERO, Duration::ZERO),
        |_| Ok(child),
    );
    assert_eq!(
        cleanup.unwrap_err().1,
        ClipboardFailure::Unconfirmed(CHILD_CLEANUP_UNCONFIRMED.into())
    );
    assert!(stopped.load(Ordering::SeqCst));
    let (child, _) = FakeChild::exiting(0);
    let timeout = transfer.invoke_with(
        &zip,
        UploadKind::Clipboard,
        (Duration::ZERO, Duration::ZERO),
        |_| Ok(child),
    );
    assert_eq!(
        timeout.unwrap_err().1,
        ClipboardFailure::Unconfirmed("GreeneTrans 上传确认超时，上传结果未知".into())
    );
}

#[test]
fn foreign_log_alias_and_strict_rotation_cannot_confirm() {
    let temp = tempdir().unwrap();
    let log_dir = temp.path().join("outside");
    let log = log_dir.join("log.txt");
    write(&log, b"previous log\n");
    let alias = temp.path().join("alias");
    junction(&alias, &log_dir);
    assert_eq!(
        open_log(&alias.join("log.txt"), false).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );

    let mut receipt = UploadConfirmation::at_boundary(&log, CLIPBOARD_ZIP, true).unwrap();
    fs::rename(&log, log_dir.join("backup")).unwrap();
    write(&log, b"prior log\n");
    append(
        &log,
        format!("STOR {CLIPBOARD_ZIP}\r\n125 Opening data connection.\r\n{DONE}"),
    );
    assert_eq!(
        receipt
            .read_receipt(&log, Instant::now() + Duration::from_secs(1))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn receipt_timeout_does_not_consume_an_unread_boundary() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    write(&log, b"old\n");
    let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
    append(
        &log,
        format!("STOR {BATCH}\r\n150 Opening data connection.\r\n{DONE}"),
    );
    assert!(!receipt.read(&log, Instant::now()).unwrap());
    assert!(confirmed(&mut receipt, &log));
}

#[test]
fn forwarding_does_not_confirm_a_receipt_it_cannot_read_under_sharing_lock() {
    let temp = tempdir().unwrap();
    let transfer = fake_transfer(temp.path());
    let zip = temp.path().join(BATCH);
    write(&zip, b"archive");
    write(&transfer.log, b"previous\n");
    let (child, _) = FakeChild::exiting(0);
    let mut locked = None;
    let result =
        transfer.forwarding_upload(&zip, (Duration::ZERO, Duration::from_millis(40)), |_| {
            append(&transfer.log, format!("STOR {BATCH}\r\n{DONE}"));
            locked = Some(
                OpenOptions::new()
                    .write(true)
                    .share_mode(0)
                    .open(&transfer.log)
                    .unwrap(),
            );
            Ok(child)
        });
    assert_eq!(
        result.unwrap_err(),
        "GreeneTrans 上传确认超时，待发包已保留"
    );
    assert_eq!(fs::read(zip).unwrap(), b"archive");
    drop(locked);
}

#[test]
fn strict_mode_rejects_an_extra_data_reply_after_a_terminal_receipt() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    let mut prior = vec![b'x'; 4 * 1024];
    prior.extend_from_slice(b"partial prefix\nunrelated diagnostic\n");
    write(&log, prior);
    let mut receipt = UploadConfirmation::at_boundary(&log, CLIPBOARD_ZIP, true).unwrap();
    // A normal FTP 125/226 transaction is accepted alongside unrelated diagnostics.
    append(
        &log,
        format!("STOR {CLIPBOARD_ZIP}\r\n125 Opening data connection.\r\n{DONE}"),
    );
    let deadline = Instant::now() + Duration::from_secs(1);
    assert_eq!(
        receipt.read_receipt(&log, deadline).unwrap(),
        Some(Receipt::Confirmed)
    );
    append(&log, DONE);
    assert_eq!(
        receipt.read_receipt(&log, deadline).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}
