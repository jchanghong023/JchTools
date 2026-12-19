use std::{
    fs::{self, File},
    io::Read as _,
    path::Path,
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::json;
use tempfile::tempdir;
use zip::{CompressionMethod, ZipArchive};

use super::{pack_with_limit, Message};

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
    fs::write(&large, [b'x'; 600])?;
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
fn pack_budget_reserves_long_missing_names_after_local_members() -> TestResult {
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
    assert_eq!(archive.len(), 1);
    let (name, _, markdown) = entry(&mut archive, 0)?;
    assert!(name.ends_with("_101-102.md"));
    let markdown = String::from_utf8(markdown)?;
    let mut lines = markdown.lines();
    assert!(lines
        .next()
        .is_some_and(|line| line.ends_with("附件超出内网收件大小限制，已跳过（local.bin）")));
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
    pack_with_limit(temp.path(), &messages, &output, 64 * 1024)?;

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
