use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Component, Path, PathBuf},
    ptr,
    sync::LazyLock,
};

use base64::{
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
    Engine,
};
use chrono::{DateTime, Local};
use flate2::read::GzDecoder;
use regex::Regex;
use serde_json::Value;
use walkdir::WalkDir;
use windows_sys::Win32::{
    Security::Cryptography::{
        BCryptCreateHash, BCryptDestroyHash, BCryptFinishHash, BCryptHashData, BCRYPT_HASH_HANDLE,
        BCRYPT_MD5_ALG_HANDLE,
    },
    Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ},
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

use crate::{
    greene_trans::{
        local_path::{final_path, is_reparse, on_local_drive, relative_under, same_path},
        regex_literal,
    },
    Message,
};

pub(super) use crate::greene_trans::Transfer;
use crate::{Cause, Failure};

pub(super) const ATTACHMENT_LIMIT: u64 = 128 * 1024 * 1024;
const ARCHIVE_LIMIT: u64 = 256 * 1024 * 1024;
const ATTACHMENT_COUNT_LIMIT: usize = 9_999;
const PACK_ERROR: &str = "无法创建 WeLink 消息包，请检查本地待发目录和磁盘空间";
const ARCHIVE_LIMIT_ERROR: &str = "WeLink 消息包超出内网收件大小限制，未发送";
const IO_BUFFER_BYTES: usize = 64 * 1024;

fn attachment(files: &str) -> Option<Value> {
    static BASE64: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    if files.is_empty() {
        return None;
    }
    // The WeLink client writes base64 JSON, optionally gzip-compressed.
    let decoded = BASE64
        .decode(files)
        .or_else(|_| {
            let normalized: Vec<u8> = files
                .bytes()
                .filter_map(|byte| match byte {
                    b'-' => Some(b'+'),
                    b'_' => Some(b'/'),
                    b if b.is_ascii_whitespace() => None,
                    b => Some(b),
                })
                .collect();
            BASE64.decode(normalized)
        })
        .ok()?;
    let value: Value = if decoded.starts_with(&[31, 139]) {
        serde_json::from_reader(GzDecoder::new(decoded.as_slice())).ok()?
    } else {
        serde_json::from_slice(&decoded).ok()?
    };
    let value = match value {
        Value::Array(items) => items.into_iter().next()?,
        other => other,
    };
    (value.is_object() || value.is_array()).then_some(value)
}

fn safe_name(name: &str) -> String {
    let base = name
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("");
    let base = if base.as_bytes().get(1) == Some(&b':') && base.as_bytes()[0].is_ascii_alphabetic()
    {
        &base[2..]
    } else {
        base
    };
    base.trim_end_matches([' ', '.'])
        .chars()
        .map(|ch| match ch {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\0'..='\x1f' => '_',
            _ => ch,
        })
        .collect()
}

struct CachedFile {
    file: File,
    size: u64,
    original: bool,
    path: PathBuf,
}

struct Cache<'a> {
    account: &'a Path,
    root: PathBuf,
}

impl<'a> Cache<'a> {
    fn open(account: &'a Path) -> Option<Self> {
        if !on_local_drive(account) {
            return None;
        }
        let root = fs::canonicalize(account).ok()?;
        if !on_local_drive(&root) {
            return None;
        }
        Some(Self { account, root })
    }

    fn local(&self, path: &Path) -> Option<CachedFile> {
        let relative =
            relative_under(&self.root, path).or_else(|| relative_under(self.account, path))?;
        let mut cache = false;
        let mut original = false;
        let mut parts = relative.components().peekable();
        // Validate the entire relative path before consulting the filesystem.
        while let Some(part) = parts.next() {
            let Component::Normal(name) = part else {
                return None;
            };
            if name.as_encoded_bytes().contains(&b':') {
                return None;
            }
            if parts.peek().is_some() {
                original |= name.eq_ignore_ascii_case("originalImgfiles");
                cache |= original || name.eq_ignore_ascii_case("ReceiveFiles");
            }
        }
        if !cache {
            return None;
        }
        let mut path = self.root.clone();
        for part in relative.components() {
            path.push(part);
            if is_reparse(&fs::symlink_metadata(&path).ok()?) {
                return None;
            }
        }
        // Hold the checked file open while hashing and packing, with writes denied.
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .open(&path)
            .ok()?;
        if !same_path(&path, &final_path(&file)?) {
            return None;
        }
        let metadata = file.metadata().ok()?;
        metadata.is_file().then(|| CachedFile {
            file,
            size: metadata.len(),
            original,
            path,
        })
    }

    fn resolve(
        &self,
        info: &Value,
        name: &str,
        image: bool,
        md5: Option<&str>,
    ) -> Option<CachedFile> {
        let mut preview = None;
        for path in ["file_path", "file_real_save_path"]
            .into_iter()
            .filter_map(|key| info[key].as_str())
        {
            let Some(found) = self.local(Path::new(path)) else {
                continue;
            };
            if !image || found.original {
                return Some(found);
            }
            if preview.is_none() {
                preview = Some(found);
            }
        }
        let Some(md5) = md5 else { return preview };
        let Some(expected) = decode_md5(md5) else {
            return preview;
        };
        let name = name.to_lowercase();
        for entry in WalkDir::new(&self.root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                entry.depth() == 0
                    || !entry.file_type().is_dir()
                    || fs::symlink_metadata(entry.path())
                        .is_ok_and(|metadata| !is_reparse(&metadata))
            })
            .filter_map(Result::ok)
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let Some(basename) = entry.file_name().to_str() else {
                continue;
            };
            let basename = basename.to_lowercase();
            let digest_named = basename
                .rsplit_once('.')
                .is_some_and(|(stem, _)| stem.eq_ignore_ascii_case(md5));
            if basename != name && !digest_named {
                continue;
            }
            let Some(mut found) = self.local(entry.path()) else {
                continue;
            };
            if preview.is_some() && !found.original {
                continue;
            }
            if checksum(&mut found.file) == Some(expected) && found.file.rewind().is_ok() {
                return Some(found);
            }
        }
        preview
    }
}

fn decode_md5(md5: &str) -> Option<[u8; 16]> {
    let mut digest = [0; 16];
    for (index, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(md5.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }
    Some(digest)
}

// CNG supplies the file checksum used by WeLink metadata. It is not an authentication check.
fn checksum(file: &mut File) -> Option<[u8; 16]> {
    struct Hash(BCRYPT_HASH_HANDLE);
    impl Drop for Hash {
        fn drop(&mut self) {
            // SAFETY: The handle was returned by BCryptCreateHash and is owned here.
            unsafe { BCryptDestroyHash(self.0) };
        }
    }
    let mut handle = ptr::null_mut();
    // SAFETY: The provider pseudo-handle is valid on Windows 11; CNG allocates the hash object.
    if unsafe {
        BCryptCreateHash(
            BCRYPT_MD5_ALG_HANDLE,
            &raw mut handle,
            ptr::null_mut(),
            0,
            ptr::null(),
            0,
            0,
        )
    } < 0
    {
        return None;
    }
    let hash = Hash(handle);
    let mut chunk = vec![0; IO_BUFFER_BYTES];
    loop {
        let read = u32::try_from(file.read(&mut chunk).ok()?).ok()?;
        if read == 0 {
            break;
        }
        // SAFETY: 输入缓冲区已初始化，其中读取到的字节在调用期间有效。
        if unsafe { BCryptHashData(hash.0, chunk.as_ptr(), read, 0) } < 0 {
            return None;
        }
    }
    let mut result = [0u8; 16];
    let len = u32::try_from(result.len()).ok()?;
    // SAFETY: MD5 写入 16 字节，调用方提供了等长的可写缓冲区。
    (unsafe { BCryptFinishHash(hash.0, result.as_mut_ptr(), len, 0) } >= 0).then_some(result)
}

fn local_time(timestamp: i64) -> Result<DateTime<Local>, String> {
    DateTime::from_timestamp_millis(timestamp)
        .map(|time| time.with_timezone(&Local))
        .ok_or_else(|| "WeLink 消息时间无效，无法创建待发包".to_string())
}

pub(super) fn pack(account: &Path, messages: &[Message], output: &Path) -> Result<(), Failure> {
    pack_with_limit(account, messages, output, ARCHIVE_LIMIT)
}

#[cfg(test)]
mod archive_tests;

// 可寻址的 ZIP32 无数据描述符、扩展字段或注释；文件名在本地头和中央目录各写一次。
const ZIP_END_BYTES: u64 = 22;
const ZIP_LOCAL_HEADER_BYTES: usize = 30;
const ZIP_CENTRAL_HEADER_BYTES: usize = 46;

fn zip_entry_overhead(name: &str) -> u64 {
    (ZIP_LOCAL_HEADER_BYTES + ZIP_CENTRAL_HEADER_BYTES + 2 * name.len()) as u64
}

struct PlannedAttachment {
    skipped: std::ops::Range<usize>,
    member: String,
    file: File,
    size: u64,
}

fn copy_pack_data(source: &mut File, zip: &mut dyn Write, size: u64) -> Result<(), String> {
    source.rewind().map_err(|_| PACK_ERROR)?;
    let copied = io::copy(&mut source.take(size + 1), zip).map_err(|_| PACK_ERROR)?;
    if copied != size {
        return Err("WeLink 本地附件在打包时发生变化，将保留待发消息".to_string());
    }
    Ok(())
}

fn prepare_member<'a>(
    scratch: &'a mut File,
    name: &str,
    raw_size: u64,
    write_data: impl FnOnce(&mut dyn Write) -> Result<(), String>,
) -> Result<(u64, Option<zip::ZipArchive<&'a mut File>>), String> {
    if raw_size == 0 {
        return Ok((0, None));
    }
    // 在可复用的临时文件中单次压缩候选；已有压缩字节可直接合入最终包。
    scratch.set_len(0).map_err(|_| PACK_ERROR)?;
    scratch.rewind().map_err(|_| PACK_ERROR)?;
    let mut deflated = ZipWriter::new(scratch);
    deflated
        .start_file(name, SimpleFileOptions::default().compression_method(CompressionMethod::Deflated))
        .map_err(|_| PACK_ERROR)?;
    write_data(&mut deflated)?;
    let mut deflated = deflated.finish_into_readable().map_err(|_| PACK_ERROR)?;
    let size = deflated.by_index_raw(0).map_err(|_| PACK_ERROR)?.compressed_size();
    Ok(if size < raw_size { (size, Some(deflated)) } else { (raw_size, None) })
}

fn commit_member(
    zip: &mut ZipWriter<File>,
    name: &str,
    deflated: Option<zip::ZipArchive<&mut File>>,
    write_data: impl FnOnce(&mut dyn Write) -> Result<(), String>,
) -> Result<(), String> {
    if let Some(deflated) = deflated {
        zip.merge_archive(deflated).map_err(|_| PACK_ERROR)?;
        return Ok(());
    }
    zip.start_file(name, SimpleFileOptions::default().compression_method(CompressionMethod::Stored))
        .map_err(|_| PACK_ERROR)?;
    write_data(zip)
}

fn write_transcript(
    zip: &mut dyn Write,
    transcript: &str,
    references: &[(std::ops::Range<usize>, String)],
) -> Result<(), String> {
    let mut cursor = 0;
    for (skipped, member) in references {
        zip.write_all(&transcript.as_bytes()[cursor..skipped.start])
            .map_err(|_| PACK_ERROR)?;
        zip.write_all(member.as_bytes()).map_err(|_| PACK_ERROR)?;
        cursor = skipped.end;
    }
    zip.write_all(&transcript.as_bytes()[cursor..]).map_err(|_| PACK_ERROR.into())
}

fn pack_with_limit(
    account: &Path,
    messages: &[Message],
    output: &Path,
    archive_limit: u64,
) -> Result<(), Failure> {
    use std::fmt::Write as _;

    let first = messages.first().ok_or_else(|| Cause::Other.failure("没有可打包的 WeLink 消息"))?;
    let time = local_time(first.time).map_err(Failure::storage)?;
    let suffix = if let Some(last) = messages.last().filter(|_| messages.len() > 1) {
        format!("-{}", last.id)
    } else {
        String::new()
    };
    let transcript_path = format!(
        "messages/{}_{}{suffix}.md",
        time.format("%Y-%m-%d_%H%M%S"),
        first.id
    );
    let mut transcript = String::new();
    let mut cache = None;
    let mut candidates = Vec::new();
    static DESCRIPTOR_MD5: LazyLock<Regex> =
        LazyLock::new(|| regex_literal(Regex::new(r"(?i)md5:\s*([a-f0-9]{32})(?-u:\b)")));
    // 写入 String 的格式参数都是字符串，不会返回 fmt::Error。
    for Message {
        id,
        time,
        text,
        files,
    } in messages
    {
        let stamp = local_time(*time).map_err(Failure::storage)?.format("%Y-%m-%d %H:%M:%S").to_string();
        let Some(info) = attachment(files) else {
            let _ = write!(transcript, "[{stamp}]");
            if !text.is_empty() {
                let _ = write!(transcript, " {text}");
            }
            transcript.push('\n');
            continue;
        };
        let descriptor = text
            .split_once("/:um_begin{")
            .and_then(|(_, rest)| rest.split_once("}/:um_end"))
            .map(|(descriptor, _)| descriptor);
        let md5 = info["file_md5"]
            .as_str()
            .filter(|value| value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit()))
            .or_else(|| {
                descriptor
                    .and_then(|value| DESCRIPTOR_MD5.captures(value))
                    .and_then(|m| m.get(1))
                    .map(|m| m.as_str())
            });
        let name = safe_name(
            [
                info["file_name"].as_str(),
                info["file_real_save_name"].as_str(),
                descriptor.and_then(|value| value.split('|').nth(3)),
            ]
            .into_iter()
            .flatten()
            .find(|value| !value.is_empty())
            .unwrap_or(""),
        );
        let image = info["file_type"].as_str().is_some_and(|kind| {
            ["img", "image", "picture"]
                .iter()
                .any(|item| kind.eq_ignore_ascii_case(item))
        }) || name.rsplit_once('.').is_some_and(|(_, ext)| {
            ["jpg", "jpeg", "png", "gif", "bmp", "webp", "heic", "heif"]
                .iter()
                .any(|item| ext.eq_ignore_ascii_case(item))
        });
        let label = if image { "图片" } else { "文件" };
        let _ = write!(transcript, "[{stamp}] [{label}] ");
        let cache = cache.get_or_insert_with(|| Cache::open(account));
        let Some(found) = cache
            .as_ref()
            .and_then(|cache| cache.resolve(&info, &name, image, md5))
        else {
            transcript.push_str("未取到本地文件");
            if !name.is_empty() {
                let _ = write!(transcript, "（{name}）");
            }
            transcript.push('\n');
            continue;
        };
        let start = transcript.len();
        let _ = write!(transcript, "附件超出内网收件大小限制，已跳过（{name}）");
        let skipped = start..transcript.len();
        transcript.push('\n');

        if found.size <= ATTACHMENT_LIMIT {
            let member = if name.is_empty() {
                let fallback =
                    safe_name(&found.path.file_name().unwrap_or_default().to_string_lossy());
                format!("files/{id}_{fallback}")
            } else {
                format!("files/{id}_{name}")
            };
            // ZIP 中央目录的单条记录（连同固定头）不能超过 64 KiB。
            if member.len() <= usize::from(u16::MAX) - ZIP_CENTRAL_HEADER_BYTES {
                candidates.push(PlannedAttachment {
                    skipped,
                    member,
                    file: found.file,
                    size: found.size,
                });
            }
        }
    }

    let transcript_overhead = ZIP_END_BYTES + zip_entry_overhead(&transcript_path);
    let mut transcript_size = transcript.len() as u64;
    let parent = output.parent().ok_or_else(|| Failure::storage(PACK_ERROR))?;
    let mut transcript_scratch = tempfile::tempfile_in(parent).map_err(|_| Failure::storage(PACK_ERROR))?;
    let mut references = Vec::new();
    if transcript_overhead + transcript_size > archive_limit {
        let (size, _) = prepare_member(&mut transcript_scratch, &transcript_path, transcript_size, |zip| {
            write_transcript(zip, &transcript, &references)
        }).map_err(Failure::storage)?;
        if transcript_overhead + size > archive_limit {
            return Err(Cause::Oversize.failure(ARCHIVE_LIMIT_ERROR));
        }
    }
    let mut zip = ZipWriter::new(File::create(output).map_err(|_| Failure::storage(PACK_ERROR))?);
    let mut scratch = tempfile::tempfile_in(parent).map_err(|_| Failure::storage(PACK_ERROR))?;
    let mut attachments_size = 0;
    for PlannedAttachment {
        skipped,
        member,
        mut file,
        size: payload,
    } in candidates
    {
        let next_transcript_size = transcript_size - skipped.len() as u64 + member.len() as u64;
        let entries_overhead = transcript_overhead + attachments_size + zip_entry_overhead(&member);
        if entries_overhead > archive_limit {
            continue;
        }
        let (size, prepared) = prepare_member(&mut scratch, &member, payload, |zip| {
            copy_pack_data(&mut file, zip, payload)
        }).map_err(Failure::storage)?;
        let occupied = entries_overhead + size;
        if occupied > archive_limit {
            continue;
        }
        references.push((skipped, member));
        if occupied + next_transcript_size > archive_limit {
            let (compressed, _) = prepare_member(
                &mut transcript_scratch,
                &transcript_path,
                next_transcript_size,
                |zip| write_transcript(zip, &transcript, &references),
            ).map_err(Failure::storage)?;
            if occupied + compressed > archive_limit {
                references.pop();
                continue;
            }
        }
        if let Some((_, member)) = references.last() {
            commit_member(&mut zip, member, prepared, |zip| copy_pack_data(&mut file, zip, payload))
                .map_err(Failure::storage)?;
        }
        transcript_size = next_transcript_size;
        attachments_size = occupied - transcript_overhead;
        if references.len() == ATTACHMENT_COUNT_LIMIT {
            break;
        }
    }
    let write = |zip: &mut dyn Write| write_transcript(zip, &transcript, &references);
    let (_, prepared) = prepare_member(&mut transcript_scratch, &transcript_path, transcript_size, write)
        .map_err(Failure::storage)?;
    commit_member(&mut zip, &transcript_path, prepared, write).map_err(Failure::storage)?;
    let file = zip.finish().map_err(|_| Failure::storage(PACK_ERROR))?;
    if file.metadata().map_err(|_| Failure::storage(PACK_ERROR))?.len() > archive_limit {
        return Err(Cause::Oversize.failure(ARCHIVE_LIMIT_ERROR));
    }
    Ok(())
}
