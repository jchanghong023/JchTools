use std::{
    fs::{self, File},
    io::Read as _,
    path::Path,
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::json;
use tempfile::tempdir;
use zip::{CompressionMethod, ZipArchive};

use super::{
    attachment, copy_pack_data, decode_md5, local_time, pack_with_limit, safe_name,
    zip_entry_overhead, Cause, Message,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const TIME: i64 = 1_797_216_000_123;

fn message(id: u64, text: String, files: String) -> Message {
    Message {
        id,
        time: TIME,
        text,
        files,
    }
}

fn file_message(id: u64, name: &str, path: Option<&Path>) -> Message {
    message(
        id,
        String::new(),
        STANDARD.encode(json!([{"file_name": name, "file_path": path}]).to_string()),
    )
}

fn entry(
    archive: &mut ZipArchive<File>,
    index: usize,
) -> TestResult<(String, CompressionMethod, Vec<u8>)> {
    let mut file = archive.by_index(index)?;
    let mut content = Vec::new();
    file.read_to_end(&mut content)?;
    Ok((file.name()?.into_owned(), file.compression(), content))
}

#[test]
fn pack_budget_skips_large_member_but_still_admits_small_member() -> TestResult {
    let temp = tempdir()?;
    let cache = temp.path().join("ReceiveFiles");
    fs::create_dir(&cache)?;
    let large = cache.join("large.bin");
    let small = cache.join("small.bin");
    let mut state = 0x1234_5678_u32;
    let bytes: [u8; 600] = std::array::from_fn(|_| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state.to_le_bytes()[0]
    });
    fs::write(&large, bytes)?;
    fs::write(&small, b"small")?;
    let messages = [
        file_message(101, "large.bin", Some(&large)),
        file_message(102, "small.bin", Some(&small)),
        message(103, "仍然转发后续文字".into(), String::new()),
    ];
    let output = temp.path().join("batch.zip");
    let limit = 600;
    pack_with_limit(temp.path(), &messages, &output, limit)?;

    let file = File::open(output)?;
    assert!(file.metadata()?.len() <= limit);
    let mut archive = ZipArchive::new(file)?;
    assert_eq!(archive.len(), 2);
    let (name, method, content) = entry(&mut archive, 0)?;
    assert_eq!(name, "files/102_small.bin");
    assert_eq!(method, CompressionMethod::Stored);
    assert_eq!(content, b"small");
    let (_, _, markdown) = entry(&mut archive, 1)?;
    let markdown = String::from_utf8(markdown)?;
    assert!(markdown.contains("附件超出内网收件大小限制，已跳过（large.bin）"));
    assert!(markdown.contains("files/102_small.bin"));
    assert!(markdown.ends_with(" 仍然转发后续文字\n"));
    Ok(())
}

#[test]
fn pack_budget_accounts_for_compression_and_preserves_missing_names() -> TestResult {
    let temp = tempdir()?;
    let cache = temp.path().join("ReceiveFiles");
    fs::create_dir(&cache)?;
    let large = cache.join("local.bin");
    fs::write(&large, [b'x'; 1400])?;
    let missing = "远".repeat(400) + ".txt";
    let messages = [
        file_message(101, "local.bin", Some(&large)),
        file_message(102, &missing, None),
    ];
    let output = temp.path().join("batch.zip");
    let limit = 2048;
    pack_with_limit(temp.path(), &messages, &output, limit)?;

    let file = File::open(output)?;
    assert!(file.metadata()?.len() <= limit);
    let mut archive = ZipArchive::new(file)?;
    assert_eq!(archive.len(), 2);
    let (member, method, body) = entry(&mut archive, 0)?;
    assert_eq!(member, "files/101_local.bin");
    assert_eq!(method, CompressionMethod::Deflated);
    assert_eq!(body, [b'x'; 1400]);
    let (name, _, markdown) = entry(&mut archive, 1)?;
    assert!(name.ends_with("_101-102.md"));
    let markdown = String::from_utf8(markdown)?;
    let mut lines = markdown.lines();
    assert!(lines.next().is_some_and(|line| line.ends_with(&member)));
    assert!(lines
        .next()
        .is_some_and(|line| line.ends_with(&format!("未取到本地文件（{missing}）"))));
    Ok(())
}

#[test]
fn pack_budget_deflates_compressible_members_without_changing_content() -> TestResult {
    let temp = tempdir()?;
    let cache = temp.path().join("ReceiveFiles");
    fs::create_dir(&cache)?;
    let attachment = cache.join("local.txt");
    let content = "本地附件\n".repeat(1024);
    fs::write(&attachment, &content)?;
    let text = "重复正文的内容\n".repeat(1024);
    let messages = [
        file_message(101, "local.txt", Some(&attachment)),
        message(102, text.clone(), String::new()),
    ];
    let output = temp.path().join("batch.zip");
    pack_with_limit(temp.path(), &messages, &output, 2048)?;

    let file = File::open(output)?;
    assert!(file.metadata()?.len() < 2048);
    let mut archive = ZipArchive::new(file)?;
    let (name, method, data) = entry(&mut archive, 0)?;
    assert_eq!(name, "files/101_local.txt");
    assert_eq!(method, CompressionMethod::Deflated);
    assert_eq!(data, content.as_bytes());
    let (_, method, markdown) = entry(&mut archive, 1)?;
    assert_eq!(method, CompressionMethod::Deflated);
    assert!(markdown.ends_with(format!(" {text}\n").as_bytes()));
    Ok(())
}

#[test]
fn pack_rejects_empty_batches_and_invalid_message_times() -> TestResult {
    let temp = tempdir()?;
    let output = temp.path().join("batch.zip");
    assert_eq!(
        pack_with_limit(temp.path(), &[], &output, 1024).unwrap_err().reason,
        "没有可打包的 WeLink 消息"
    );
    let invalid = message(i64::MAX as u64, "text".into(), String::new());
    let invalid = Message {
        time: i64::MAX,
        ..invalid
    };
    assert_eq!(
        pack_with_limit(temp.path(), &[invalid], &output, 1024).unwrap_err().reason,
        "WeLink 消息时间无效，无法创建待发包"
    );
    Ok(())
}

#[test]
fn attachment_decoding_accepts_plain_gzip_and_urlsafe_forms_only() -> TestResult {
    use flate2::{write::GzEncoder, Compression};
    use std::io::Write as _;

    assert!(attachment("").is_none());
    assert!(attachment("!!! not base64 !!!").is_none());
    assert!(attachment(&STANDARD.encode(b"not json")).is_none());
    assert!(attachment(&STANDARD.encode(br#""just text""#)).is_none());
    assert!(attachment(&STANDARD.encode(b"[]")).is_none());
    assert!(attachment(&STANDARD.encode(b"42")).is_none());

    let one = attachment(&STANDARD.encode(br#"{"file_name":"a.txt"}"#)).unwrap();
    assert_eq!(one["file_name"], "a.txt");
    let first = attachment(&STANDARD.encode(br#"[{"n":1},{"n":2}]"#)).unwrap();
    assert_eq!(first["n"], 1);
    let nested = attachment(&STANDARD.encode(br#"[["x"]]"#)).unwrap();
    assert_eq!(nested, serde_json::json!(["x"]));

    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(br#"{"file_name":"gz.txt"}"#)?;
    let gzipped = STANDARD.encode(encoder.finish()?);
    assert_eq!(attachment(&gzipped).unwrap()["file_name"], "gz.txt");
    assert!(attachment(&STANDARD.encode([31, 139, 0, 1, 2, 3])).is_none());

    // URL-safe alphabet and embedded whitespace use the fallback decoder.
    let noisy = "{\"file_name\":\"a?b>c.txt\"}";
    let mut urlsafe = STANDARD
        .encode(noisy.as_bytes())
        .replace('+', "-")
        .replace('/', "_");
    urlsafe.insert(4, '\n');
    urlsafe.insert(9, ' ');
    assert_eq!(attachment(&urlsafe).unwrap()["file_name"], "a?b>c.txt");
    Ok(())
}

#[test]
fn safe_names_strip_drives_and_neutralize_illegal_characters() {
    assert_eq!(safe_name(r"D:\local\截图.png"), "截图.png");
    assert_eq!(safe_name("C:file.txt"), "file.txt");
    assert_eq!(safe_name("dir/sub/file.txt"), "file.txt");
    assert_eq!(safe_name("dir\\"), "dir");
    assert_eq!(safe_name("trailing.txt. . "), "trailing.txt");
    assert_eq!(safe_name("../private?.txt. "), "private_.txt");
    assert_eq!(safe_name("a<b>c:d\"e|f?g*h"), "a_b_c_d_e_f_g_h");
    assert_eq!(safe_name("bad\u{0001}name"), "bad_name");
    assert_eq!(safe_name(""), "");
    assert_eq!(safe_name("/"), "");
    assert_eq!(safe_name("///"), "");
}

#[test]
fn md5_and_time_helpers_validate_their_inputs() {
    assert_eq!(
        decode_md5("5d41402abc4b2a76b9719d911017c592").unwrap(),
        [
            0x5d, 0x41, 0x40, 0x2a, 0xbc, 0x4b, 0x2a, 0x76, 0xb9, 0x71, 0x9d, 0x91, 0x10, 0x17,
            0xc5, 0x92
        ]
    );
    assert!(decode_md5("5D41402ABC4B2A76B9719D911017C592").is_some());
    assert!(decode_md5("5d41").is_none());
    assert!(decode_md5("zz41402abc4b2a76b9719d911017c592").is_none());
    assert!(decode_md5("").is_none());

    assert_eq!(local_time(0).unwrap().timestamp_millis(), 0);
    assert_eq!(
        local_time(1_700_000_000_123).unwrap().timestamp_millis(),
        1_700_000_000_123
    );
    assert!(local_time(i64::MAX).is_err());
    assert!(local_time(i64::MIN).is_err());
}

#[test]
fn zip_overhead_and_changed_attachment_detection() -> TestResult {
    assert_eq!(zip_entry_overhead("a.md"), 30 + 46 + 8);
    assert_eq!(zip_entry_overhead(""), 76);

    let temp = tempdir()?;
    let path = temp.path().join("data.bin");
    fs::write(&path, b"0123456789")?;
    let mut source = File::open(&path)?;
    let mut copied = Vec::new();
    copy_pack_data(&mut source, &mut copied, 10)?;
    assert_eq!(copied, b"0123456789");

    // Both shrinking below the planned size and growing past it are changes.
    for size in [4_u64, 11] {
        let mut changed = File::open(&path)?;
        let mut sink = Vec::new();
        assert_eq!(
            copy_pack_data(&mut changed, &mut sink, size).unwrap_err(),
            "WeLink 本地附件在打包时发生变化，将保留待发消息",
            "size {size}"
        );
    }
    Ok(())
}

#[test]
fn transcript_that_exceeds_budget_is_rejected_before_replacing_output() -> TestResult {
    let temp = tempdir()?;
    let output = temp.path().join("existing.zip");
    fs::write(&output, b"previous payload")?;
    let batch = [message(101, "转发正文".repeat(100), String::new())];
    assert_eq!(
        pack_with_limit(temp.path(), &batch, &output, 125).unwrap_err(),
        Cause::Oversize.failure("WeLink 消息包超出内网收件大小限制，未发送")
    );
    assert_eq!(fs::read(output)?, b"previous payload");
    Ok(())
}

#[test]
fn unnamed_attachments_use_verified_cache_basename_and_digest_candidates() -> TestResult {
    let temp = tempdir()?;
    let root = temp.path();
    let preview = root.join("ReceiveFiles").join("photo.png");
    let original_dir = root.join("originalImgfiles");
    fs::create_dir_all(preview.parent().unwrap())?;
    fs::create_dir(&original_dir)?;
    let digest = "5d41402abc4b2a76b9719d911017c592";
    let digest_name = format!("{digest}.webp");
    let original = original_dir.join(&digest_name);
    fs::write(&preview, b"preview")?;
    fs::write(&original, b"hello")?;
    let records = [
        message(
            101,
            String::new(),
            STANDARD.encode(
                json!({"file_type":"image","file_path":preview,"file_md5":digest}).to_string(),
            ),
        ),
        message(
            102,
            String::new(),
            STANDARD.encode(json!({"file_type":"image","file_md5":digest}).to_string()),
        ),
    ];
    let output = root.join("batch.zip");
    pack_with_limit(root, &records, &output, 4096)?;
    let mut zip = ZipArchive::new(File::open(output)?)?;
    let (name, _, body) = entry(&mut zip, 0)?;
    assert_eq!(name, format!("files/101_{digest_name}"));
    assert_eq!(body, b"hello");
    let (name, _, body) = entry(&mut zip, 1)?;
    assert_eq!(name, format!("files/102_{digest_name}"));
    assert_eq!(body, b"hello");
    let (_, _, markdown) = entry(&mut zip, 2)?;
    let markdown = String::from_utf8(markdown)?;
    assert!(markdown.contains(&format!("[图片] files/101_{digest_name}")));
    assert!(markdown.contains(&format!("[图片] files/102_{digest_name}")));
    Ok(())
}
