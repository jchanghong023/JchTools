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
use std::{fs, io::Write, os::windows::ffi::OsStrExt};
use tempfile::tempdir;
use zip::ZipArchive;

const BATCH: &str = "omp_welink_1797327076176_101_103.zip";
const DONE: &str = "226 Transfer complete.\r\n";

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
fn confirmation_ignores_old_stor_other_uploads_lists_aborts_and_failures() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    let target = format!("STOR {BATCH}\r\n");
    write(&log, &target);
    let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
    append(
        &log,
        format!("{DONE}{target}STOR other.zip\r\n{DONE}{target}ML"),
    );
    assert!(!confirmed(&mut receipt, &log));
    append(&log, format!("SD\r\n150 Opening data connection.\r\n{DONE}{target}ABOR\r\n{DONE}{target}451 Local error.\r\n{DONE}"));
    assert!(!confirmed(&mut receipt, &log));
    append(&log, format!("{target}226 Data connection closed.\r\n"));
    assert!(!confirmed(&mut receipt, &log));
    append(&log, DONE);
    assert!(confirmed(&mut receipt, &log));
}

#[test]
fn confirmation_distinguishes_old_partial_line_and_new_split_lines_beyond_two_mib() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    write(&log, "old log prefix with an incomplete command: ST");
    let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
    append(&log, format!("OR {BATCH}\r\n{DONE}"));
    assert!(!confirmed(&mut receipt, &log));

    let mut bytes = ("x".repeat(254) + "\r\n").repeat(8_200).into_bytes();
    bytes.resize(33 * 64 * 1024 - DONE.len() - 5, b'x');
    bytes.extend_from_slice(format!("\nSTOR {BATCH}\r\n").as_bytes());
    bytes.extend_from_slice(b"<MASK> \x81\x40 226 Transfer com");
    append(&log, bytes);
    assert!(!confirmed(&mut receipt, &log));
    append(&log, b"plete."); // The writer may not have finished the final newline.
    assert!(confirmed(&mut receipt, &log));
}

#[test]
fn confirmation_accepts_wholly_new_command_after_an_unterminated_line() {
    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    write(&log, "old log prefix without a newline: ");
    let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
    append(&log, format!("STOR {BATCH}\r\n{DONE}"));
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
    assert!(!confirmed(&mut receipt, &log));
    append(&log, format!("STOR {BATCH}\r\n{DONE}"));
    assert!(confirmed(&mut receipt, &log));
}

#[test]
fn confirmation_rejects_replaced_and_rewritten_logs() {
    use std::{fs::FileTimes, os::windows::fs::FileTimesExt, time::SystemTime};

    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    let stale = temp.path().join("older.log");
    write(&log, "before\n");
    write(&stale, format!("before\nSTOR {BATCH}\r\n{DONE}"));
    File::options()
        .write(true)
        .open(&stale)
        .unwrap()
        .set_times(FileTimes::new().set_created(SystemTime::now() - Duration::from_secs(60)))
        .unwrap();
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
fn confirmation_accepts_receipt_after_a_proven_boundary_in_a_new_log() {
    use std::{fs::FileTimes, os::windows::fs::FileTimesExt};

    let temp = tempdir().unwrap();
    let log = temp.path().join("log.txt");
    let old = format!("previous session\nSTOR {BATCH}\r\n");
    write(&log, &old);
    let mut receipt = UploadConfirmation::start(&log, BATCH).unwrap();
    fs::rename(&log, temp.path().join("rotated.log")).unwrap();
    write(&log, format!("{old}{DONE}"));
    File::options()
        .write(true)
        .open(&log)
        .unwrap()
        .set_times(FileTimes::new().set_created(receipt.started + Duration::from_secs(1)))
        .unwrap();
    assert!(!confirmed(&mut receipt, &log));
    append(&log, format!("STOR {BATCH}\r\n{DONE}"));
    assert!(confirmed(&mut receipt, &log));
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

pub(super) fn compile_fixture(root: &Path) -> PathBuf {
    let source = root.join("upload_fixture.rs");
    let executable = root.join("greene-fixture.exe");
    write(&source, include_str!("upload_fixture.rs"));
    let result = Command::new("rustc")
        .args(["--edition=2021", "-o"])
        .arg(&executable)
        .arg(&source)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    executable
}

fn fixture_command(executable: &Path, outcome: &str) -> Command {
    let mut command = Command::new(executable);
    command
        .env("fixture_outcome", outcome)
        .env("WELINK_DB_KEY", "test must not inherit this value");
    command
}

#[test]
fn external_child_requires_normal_exit_and_new_receipt() {
    const CHILD: &str = "JCHTOOLS_TEST_GREENE_TRANS_CHILD";
    if env::var_os(CHILD).is_none() {
        let temp = tempdir().unwrap();
        let programs = temp.path().join("Program Files (x86)");
        let appdata = temp.path().join("AppData");
        let install = temp.path().join("managed install");
        let user_log = temp.path().join("managed log");
        fs::create_dir_all(&install).unwrap();
        fs::create_dir_all(&user_log).unwrap();
        junction(&programs.join("GreeneTransClient"), &install);
        junction(&appdata.join("GreeneTrans"), &user_log);
        fs::copy(
            compile_fixture(temp.path()),
            install.join("GreeneTransClientTool.exe"),
        )
        .unwrap();
        let module = module_path!().split_once("::").unwrap().1;
        let output = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("{module}::external_child_requires_normal_exit_and_new_receipt"),
            ])
            .env(CHILD, temp.path())
            .env("ProgramFiles(x86)", programs)
            .env("APPDATA", appdata)
            .env_remove("JCH_LOG_LEVEL")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}"
        );
        return;
    }

    let root = PathBuf::from(env::var_os(CHILD).unwrap());
    let diagnostics = logging::init(&root).unwrap();
    logging::hold_for_process(diagnostics);
    let state = root.join("space in path");
    let zip = state.join(BATCH);
    write(&zip, b"synthetic batch bytes");
    let programs = root.join("Program Files (x86)");
    let appdata = root.join("AppData");
    let transfer = Transfer::in_folders(&programs, &appdata, Some(&appdata)).unwrap();
    assert_eq!(transfer.log, root.join("managed log/log.txt"));
    assert!(!transfer.log.exists());
    let stale_profile = Transfer::in_folders(&programs, &appdata, Some(&root.join("OldProfile")));
    assert!(stale_profile
        .err()
        .is_some_and(|reason| reason.contains("与当前 Windows 用户不一致")));
    let canonical_zip = fs::canonicalize(&zip).unwrap();
    let attempt = |outcome| {
        transfer.invoke(
            fixture_command(&transfer.tool, outcome),
            &canonical_zip,
            Duration::from_secs(1),
            Duration::from_millis(80),
        )
    };

    assert_eq!(attempt("ok"), Ok(())); // Starts without log.txt.
    let error = attempt("old_only").unwrap_err();
    assert!(error.contains("上传确认超时"), "{error}");
    let error = attempt("nonzero").unwrap_err(); // It wrote a valid receipt but did not exit normally.
    assert!(error.contains("上传工具失败"), "{error}");
    let error = transfer
        .invoke(
            fixture_command(&transfer.tool, "hang"),
            &zip,
            Duration::from_millis(70),
            Duration::from_millis(80),
        )
        .unwrap_err();
    assert!(error.contains("上传工具超时"), "{error}");
    assert_eq!(fs::read(zip).unwrap(), b"synthetic batch bytes");
    logging::flush_before_exit();
    let logs = root.join("logs");
    let info = fs::read_to_string(logs.join("info.log")).unwrap();
    let warn = fs::read_to_string(logs.join("warn.log")).unwrap();
    assert!(info.contains("outcome=\"confirmed\"") && info.contains("GreeneTransClientTool.exe"));
    for failure in ["confirmation_timeout", "nonzero_exit", "process_timeout"] {
        assert!(warn.contains(failure), "默认诊断缺少 {failure}");
    }
    for level in ["debug", "info", "warn", "error"] {
        let text = fs::read_to_string(logs.join(format!("{level}.log"))).unwrap();
        assert!(!text.contains("test must not inherit this value"));
        assert!(!text.contains("synthetic batch bytes"));
    }

    fs::remove_file(&transfer.log).unwrap();
    fs::create_dir(&transfer.log).unwrap();
    let reason = Transfer::in_folders(&programs, &appdata, Some(&appdata))
        .err()
        .expect("日志目录不是可读日志");
    assert!(reason.contains("无法读取 GreeneTrans 日志"), "{reason}");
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
