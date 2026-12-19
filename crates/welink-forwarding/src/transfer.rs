use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
        process::CommandExt,
    },
    path::{Component, Path, PathBuf, Prefix},
    process::{Child, Command, Stdio},
    ptr,
    sync::{
        atomic::{AtomicU64, Ordering},
        LazyLock,
    },
    thread,
    time::{Duration, Instant},
};

use base64::{
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
    Engine,
};
use chrono::{DateTime, Local};
use flate2::read::GzDecoder;
use jchtools_foundation::logging;
use regex::{bytes::Regex as BytesRegex, Regex};
use serde_json::Value;
use walkdir::WalkDir;
use windows_sys::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    Globalization::CompareStringOrdinal,
    Security::Cryptography::{
        BCryptCreateHash, BCryptDestroyHash, BCryptFinishHash, BCryptHashData, BCRYPT_HASH_HANDLE,
        BCRYPT_MD5_ALG_HANDLE,
    },
    Storage::FileSystem::{
        GetDriveTypeW, GetFileInformationByHandle, GetFinalPathNameByHandleW,
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_SHARE_DELETE,
        FILE_SHARE_READ,
    },
    System::Threading::{WaitForSingleObject, CREATE_NO_WINDOW},
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

use crate::Message;

const ATTACHMENT_LIMIT: u64 = 128 * 1024 * 1024;
const ARCHIVE_LIMIT: u64 = 256 * 1024 * 1024;
const ATTACHMENT_COUNT_LIMIT: usize = 9_999;
const PACK_ERROR: &str = "无法创建 WeLink 消息包，请检查本地待发目录和磁盘空间";
const ARCHIVE_LIMIT_ERROR: &str = "WeLink 消息包超出内网收件大小限制，未发送";
const IO_BUFFER_BYTES: usize = 64 * 1024;

fn regex_literal<T>(result: Result<T, regex::Error>) -> T {
    // 这里只编译源码中固定的表达式，失败表示代码写错，而不是输入有误。
    match result {
        Ok(regex) => regex,
        Err(error) => panic!("固定的正则表达式无效：{error}"),
    }
}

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

fn disk(prefix: Prefix<'_>) -> Option<u8> {
    match prefix {
        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => Some(drive.to_ascii_uppercase()),
        _ => None,
    }
}

fn on_local_drive(path: &Path) -> bool {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let Some(drive) = disk(prefix.kind()).filter(|_| path.is_absolute()) else {
        return false;
    };
    let root = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: The argument is a live, NUL-terminated DOS drive root.
    let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
    matches!(kind, 2 | 3 | 6) // DRIVE_REMOVABLE, DRIVE_FIXED, DRIVE_RAMDISK
}

fn same_name(a: &OsStr, b: &OsStr) -> bool {
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    if a.as_encoded_bytes().is_ascii() && b.as_encoded_bytes().is_ascii() {
        return false;
    }
    let a: Vec<_> = a.encode_wide().collect();
    let b: Vec<_> = b.encode_wide().collect();
    let (Ok(a_len), Ok(b_len)) = (i32::try_from(a.len()), i32::try_from(b.len())) else {
        return false;
    };
    // SAFETY: 两个 UTF-16 切片在调用期间有效，长度均可由 Win32 参数表示。
    unsafe { CompareStringOrdinal(a.as_ptr(), a_len, b.as_ptr(), b_len, 1) == 2 }
}

fn relative_under<'a>(root: &Path, path: &'a Path) -> Option<&'a Path> {
    let (mut root, mut path) = (root.components(), path.components());
    let (Some(Component::Prefix(a)), Some(Component::Prefix(b))) = (root.next(), path.next())
    else {
        return None;
    };
    if disk(a.kind())? != disk(b.kind())?
        || root.next() != Some(Component::RootDir)
        || path.next() != Some(Component::RootDir)
    {
        return None;
    }
    for part in root {
        match (part, path.next()) {
            (Component::Normal(a), Some(Component::Normal(b))) if same_name(a, b) => {}
            _ => return None,
        }
    }
    Some(path.as_path())
}

fn same_path(a: &Path, b: &Path) -> bool {
    relative_under(a, b).is_some_and(|relative| relative.as_os_str().is_empty())
}

fn invalid_local_path() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "要求可确认的本地文件路径")
}

fn local_dos_path(path: &Path) -> io::Result<PathBuf> {
    if !on_local_drive(path) {
        return Err(invalid_local_path());
    }
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return Err(invalid_local_path());
    };
    let drive = disk(prefix.kind()).ok_or_else(invalid_local_path)?;
    if parts.next() != Some(Component::RootDir) {
        return Err(invalid_local_path());
    }
    let mut dos = PathBuf::from(format!("{}:\\", char::from(drive)));
    for part in parts {
        let Component::Normal(name) = part else {
            return Err(invalid_local_path());
        };
        if name.as_encoded_bytes().contains(&b':') {
            return Err(invalid_local_path());
        }
        dos.push(name);
    }
    Ok(dos)
}

fn resolve_local_path(path: &Path, allow_missing: bool) -> io::Result<PathBuf> {
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;

    let mut path = local_dos_path(path)?;
    // 逐级打开重解析点本身；先检查联接目标是本地盘，才访问其内容。
    'redirect: for _ in 0..63 {
        let mut parts = path.components().peekable();
        let mut prefix = PathBuf::new();
        for part in parts.by_ref().take(2) {
            prefix.push(part);
        }
        while let Some(part) = parts.next() {
            prefix.push(part);
            let metadata = match fs::symlink_metadata(&prefix) {
                Ok(metadata) => metadata,
                Err(error) if allow_missing && error.kind() == io::ErrorKind::NotFound => {
                    return Ok(path);
                }
                Err(error) => return Err(error),
            };
            if is_reparse(&metadata) {
                if metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY == 0
                    || parts.peek().is_none()
                {
                    return Err(invalid_local_path());
                }
                let mut target = local_dos_path(&fs::read_link(&prefix)?)?;
                target.extend(parts);
                path = target;
                continue 'redirect;
            }
        }
        return Ok(path);
    }
    Err(invalid_local_path())
}

fn verified_local_file(path: &Path) -> io::Result<PathBuf> {
    let path = resolve_local_path(path, false)?;
    if !fs::symlink_metadata(&path)?.is_file() || !same_path(&path, &fs::canonicalize(&path)?) {
        return Err(invalid_local_path());
    }
    // 客户端接受普通 DOS 路径。
    Ok(path)
}

fn is_reparse(metadata: &Metadata) -> bool {
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn final_path(file: &File) -> Option<PathBuf> {
    let mut path = [0u16; 512];
    let capacity = u32::try_from(path.len()).ok()?;
    // SAFETY: 文件句柄和指定长度的可写路径缓冲区在调用期间有效。
    let required =
        unsafe { GetFinalPathNameByHandleW(file.as_raw_handle(), path.as_mut_ptr(), capacity, 0) };
    let count = usize::try_from(required).ok()?;
    if count == 0 {
        return None;
    }
    if count < path.len() {
        return Some(OsString::from_wide(&path[..count]).into());
    }
    let mut path = vec![0u16; count];
    // SAFETY: 文件句柄仍然有效，缓冲区已按返回的容量分配。
    let written =
        unsafe { GetFinalPathNameByHandleW(file.as_raw_handle(), path.as_mut_ptr(), required, 0) };
    let count = usize::try_from(written).ok()?;
    (count != 0 && count < path.len()).then(|| OsString::from_wide(&path[..count]).into())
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
        let name = if name.is_empty() {
            preview
                .as_ref()
                .and_then(|preview| preview.path.file_name())
                .and_then(OsStr::to_str)
                .unwrap_or("")
        } else {
            name
        };
        let suffix = name
            .rsplit_once('.')
            .filter(|(base, _)| !base.is_empty())
            .map(|(_, ext)| ext);
        let name = name.to_lowercase();
        let digest_names: Vec<_> = match suffix {
            Some(ext) => vec![format!("{md5}.{ext}").to_lowercase()],
            None => ["jpg", "png", "gif", "webp"]
                .map(|ext| format!("{md5}.{ext}").to_ascii_lowercase())
                .into(),
        };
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
            if basename != name && !digest_names.contains(&basename) {
                continue;
            }
            let Some(mut found) = self.local(entry.path()) else {
                continue;
            };
            if (preview.is_some() && !found.original) || found.size > ATTACHMENT_LIMIT {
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

pub(super) fn pack(account: &Path, messages: &[Message], output: &Path) -> Result<(), String> {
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

fn write_pack_member(
    zip: &mut ZipWriter<File>,
    scratch: &mut File,
    name: &str,
    size: u64,
    mut write_data: impl FnMut(&mut dyn Write) -> Result<(), String>,
) -> Result<(), String> {
    let options = SimpleFileOptions::default();
    if size != 0 {
        // 单个候选放在可复用的临时文件中，避免把大附件读进内存，也不重复压缩。
        scratch.set_len(0).map_err(|_| PACK_ERROR)?;
        scratch.rewind().map_err(|_| PACK_ERROR)?;
        let mut deflated = ZipWriter::new(&mut *scratch);
        deflated
            .start_file(
                name,
                options.compression_method(CompressionMethod::Deflated),
            )
            .map_err(|_| PACK_ERROR)?;
        write_data(&mut deflated)?;
        let mut deflated = deflated.finish_into_readable().map_err(|_| PACK_ERROR)?;
        let compressed_size = deflated
            .by_index_raw(0)
            .map_err(|_| PACK_ERROR)?
            .compressed_size();
        if compressed_size < size {
            zip.merge_archive(deflated).map_err(|_| PACK_ERROR)?;
            return Ok(());
        }
    }

    zip.start_file(name, options.compression_method(CompressionMethod::Stored))
        .map_err(|_| PACK_ERROR)?;
    write_data(zip)
}

fn pack_with_limit(
    account: &Path,
    messages: &[Message],
    output: &Path,
    archive_limit: u64,
) -> Result<(), String> {
    use std::fmt::Write as _;

    let first = messages.first().ok_or("没有可打包的 WeLink 消息")?;
    let time = local_time(first.time)?;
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
        let stamp = local_time(*time)?.format("%Y-%m-%d %H:%M:%S").to_string();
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

    // 先预留正文、缺失和跳过标注，再按消息顺序以引用替换可收纳的附件标注。
    // 每个成员只在压缩后更小时用 Deflate，所以 Stored 总长是可靠的容量上界。
    let transcript_overhead = ZIP_END_BYTES + zip_entry_overhead(&transcript_path);
    let mut transcript_size = transcript.len() as u64;
    if transcript_overhead + transcript_size > archive_limit {
        return Err(ARCHIVE_LIMIT_ERROR.to_string());
    }
    let mut zip = ZipWriter::new(File::create(output).map_err(|_| PACK_ERROR)?);
    let mut scratch =
        tempfile::tempfile_in(output.parent().ok_or(PACK_ERROR)?).map_err(|_| PACK_ERROR)?;
    let mut references = Vec::new();
    let mut attachments_size = 0;
    for PlannedAttachment {
        skipped,
        member,
        mut file,
        size: payload,
    } in candidates
    {
        let next_transcript_size = transcript_size - skipped.len() as u64 + member.len() as u64;
        let next_attachments_size = attachments_size + zip_entry_overhead(&member) + payload;
        if transcript_overhead + next_transcript_size + next_attachments_size > archive_limit {
            continue;
        }
        write_pack_member(&mut zip, &mut scratch, &member, payload, |zip| {
            copy_pack_data(&mut file, zip, payload)
        })?;
        transcript_size = next_transcript_size;
        attachments_size = next_attachments_size;
        references.push((skipped, member));
        if references.len() == ATTACHMENT_COUNT_LIMIT {
            break;
        }
    }
    write_pack_member(
        &mut zip,
        &mut scratch,
        &transcript_path,
        transcript_size,
        |zip| {
            let mut cursor = 0;
            for (skipped, member) in &references {
                zip.write_all(&transcript.as_bytes()[cursor..skipped.start])
                    .map_err(|_| PACK_ERROR)?;
                zip.write_all(member.as_bytes()).map_err(|_| PACK_ERROR)?;
                cursor = skipped.end;
            }
            zip.write_all(&transcript.as_bytes()[cursor..])
                .map_err(|_| PACK_ERROR)?;
            Ok(())
        },
    )?;
    let file = zip.finish().map_err(|_| PACK_ERROR)?;
    if file.metadata().map_err(|_| PACK_ERROR)?.len() > archive_limit {
        return Err(ARCHIVE_LIMIT_ERROR.to_string());
    }
    Ok(())
}

const PROCESS_TIMEOUT: Duration = Duration::from_secs(30);
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(180);
const CONFIRM_POLL: Duration = Duration::from_millis(250);
const LOG_ERROR: &str = "无法读取 GreeneTrans 日志，请检查当前用户的客户端配置";
static NEXT_OPERATION: AtomicU64 = AtomicU64::new(1);

fn known_folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    use windows_sys::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{SHGetKnownFolderPath, KF_FLAG_DONT_VERIFY},
    };

    let mut value = ptr::null_mut();
    // SAFETY: 系统目录 ID 和输出槽有效；不创建目录，也不要求存在。
    let result = unsafe {
        SHGetKnownFolderPath(
            id,
            KF_FLAG_DONT_VERIFY as u32,
            ptr::null_mut(),
            &raw mut value,
        )
    };
    let path = if result >= 0 && !value.is_null() {
        let mut len = 0;
        // SAFETY: 成功返回的是 CoTaskMem 分配的以零结尾的 UTF-16 字符串。
        while unsafe { *value.wrapping_add(len) } != 0 {
            len += 1;
        }
        // SAFETY: 上一步得到实际长度；输出缓冲区尚未释放。
        let data = unsafe { std::slice::from_raw_parts(value, len) };
        Some(PathBuf::from(OsString::from_wide(data)))
    } else {
        None
    };
    // SAFETY: 输出指针由当前调用所有，允许为空。
    unsafe { CoTaskMemFree(value.cast()) };
    path
}

#[derive(Clone)]
pub(super) struct Transfer {
    tool: PathBuf,
    log: PathBuf,
}

impl Transfer {
    pub(super) fn configured() -> Result<Self, String> {
        use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFilesX86, FOLDERID_RoamingAppData};

        let operation_id = NEXT_OPERATION.fetch_add(1, Ordering::Relaxed);
        tracing::info!(
            operation_id,
            component = "welink_forwarding",
            peer = "GreeneTrans",
            stage = "configure",
            folder_source = "Windows_known_folders",
            "welink_transfer_request"
        );
        let result = (|| {
            let installed = known_folder(&FOLDERID_ProgramFilesX86)
                .ok_or("无法定位 Windows 的 GreeneTrans 安装目录")?;
            let appdata = known_folder(&FOLDERID_RoamingAppData)
                .ok_or("当前用户的应用数据目录不可用，无法读取 GreeneTrans 日志")?;
            let inherited = env::var_os("APPDATA").map(PathBuf::from);
            Self::in_folders(&installed, &appdata, inherited.as_deref())
        })();
        match result {
            Ok(transfer) => {
                tracing::info!(operation_id, component = "welink_forwarding", peer = "GreeneTrans", stage = "configure", outcome = "local_ready", destination_visibility = "not_exposed_by_client", program = %transfer.tool.display(), log = %transfer.log.display(), "welink_transfer_result");
                Ok(transfer)
            }
            Err(reason) => {
                tracing::error!(
                    operation_id,
                    component = "welink_forwarding",
                    peer = "GreeneTrans",
                    stage = "configure",
                    outcome = "rejected",
                    reason = reason.as_str(),
                    "welink_transfer_result"
                );
                Err(reason)
            }
        }
    }

    fn in_folders(
        installed: &Path,
        appdata: &Path,
        inherited_appdata: Option<&Path>,
    ) -> Result<Self, String> {
        const INSTALL_ERROR: &str = "未找到本地安装的 GreeneTrans 客户端，请检查受管理安装";
        const PROFILE_ERROR: &str =
            "托盘后台的应用数据目录与当前 Windows 用户不一致，请退出整个工具箱后重新打开";
        let tool = installed
            .join("GreeneTransClient")
            .join("GreeneTransClientTool.exe");
        let tool = verified_local_file(&tool).map_err(|_| INSTALL_ERROR)?;
        let log_path =
            |root: &Path| resolve_local_path(&root.join("GreeneTrans").join("log.txt"), true);
        let log = log_path(appdata).map_err(|_| LOG_ERROR)?;
        let inherited = inherited_appdata
            .ok_or(PROFILE_ERROR)
            .and_then(|folder| log_path(folder).map_err(|_| PROFILE_ERROR))?;
        if !same_path(&log, &inherited) {
            return Err(PROFILE_ERROR.into());
        }
        // 允许首次使用时还没有日志；目录、不可读文件等不可用状态在采集前拒绝。
        open_log(&log, false).map_err(|_| LOG_ERROR)?;
        Ok(Self { tool, log })
    }

    pub(super) fn upload(&self, zip: &Path) -> Result<(), String> {
        self.invoke(
            Command::new(&self.tool),
            zip,
            PROCESS_TIMEOUT,
            CONFIRM_TIMEOUT,
        )
    }

    fn invoke(
        &self,
        mut command: Command,
        zip: &Path,
        process_timeout: Duration,
        confirm_timeout: Duration,
    ) -> Result<(), String> {
        let started = Instant::now();
        let operation_id = NEXT_OPERATION.fetch_add(1, Ordering::Relaxed);
        let process_timeout_ms = u64::try_from(process_timeout.as_millis()).unwrap_or(u64::MAX);
        tracing::info!(
            operation_id,
            component = "welink_forwarding",
            peer = "GreeneTrans",
            stage = "upload",
            program = %self.tool.display(),
            arguments = "-r <待发 ZIP> -h",
            environment = "background_process_inherited_without_db_key_and_worker_overrides",
            process_timeout_ms,
            confirm_timeout_ms = u64::try_from(confirm_timeout.as_millis()).unwrap_or(u64::MAX),
            "welink_transfer_request"
        );
        macro_rules! failed {
            ($stage:literal, $kind:literal, $error:expr, $ ($fields:tt)*) => {{
                tracing::warn!(operation_id, component = "welink_forwarding", peer = "GreeneTrans", stage = $stage, outcome = $kind, elapsed_ms = logging::elapsed_ms(started), $ ($fields)* "welink_transfer_result");
                return Err($error.to_string());
            }};
        }
        let zip = match verified_local_file(zip) {
            Ok(path) => path,
            Err(error) => failed!(
                "prepare",
                "path_error",
                "GreeneTrans 待发包路径不可用",
                os_code = error.raw_os_error(),
            ),
        };
        let Some(filename) = zip.file_name().and_then(OsStr::to_str) else {
            failed!("prepare", "filename_error", "GreeneTrans 待发包名称不可用",);
        };
        let mut receipt = match UploadConfirmation::start(&self.log, filename) {
            Ok(receipt) => receipt,
            Err(error) => failed!(
                "snapshot_log",
                "log_error",
                LOG_ERROR,
                os_code = error.raw_os_error(),
            ),
        };
        let Some(batch_directory) = zip.parent() else {
            failed!("prepare", "cwd_error", "GreeneTrans 待发包目录不可用",);
        };
        // OMP 后台在自身状态目录启动客户端，和待上传的包在同一目录。
        command
            .arg("-r")
            .arg(&zip)
            .arg("-h")
            .current_dir(batch_directory)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for name in [
            "WELINK_DB_KEY",
            "OMP_YELLOW_INSTANCE",
            "GIT_DIR",
            "GIT_COMMON_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        ] {
            command.env_remove(name);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => failed!(
                "spawn",
                "spawn_error",
                "无法启动 GreeneTrans，请检查受管理的客户端安装",
                os_code = error.raw_os_error(),
            ),
        };
        let pid = child.id();
        tracing::info!(
            operation_id,
            component = "welink_forwarding",
            peer = "GreeneTrans",
            stage = "spawn",
            outcome = "started",
            pid,
            "welink_transfer_progress"
        );
        let process_deadline = Instant::now() + process_timeout;
        let status = loop {
            let remaining = process_deadline.saturating_duration_since(Instant::now());
            let wait_ms = u32::try_from(remaining.min(CONFIRM_POLL).as_millis()).unwrap_or(250);
            // SAFETY: 子进程句柄在等待期间保持打开，超时值小于 INFINITE。
            let wait = unsafe { WaitForSingleObject(child.as_raw_handle(), wait_ms) };
            match wait {
                WAIT_OBJECT_0 => match child.wait() {
                    Ok(status) => break status,
                    Err(error) => failed!(
                        "exit",
                        "wait_error",
                        "无法确认 GreeneTrans 上传工具的退出结果",
                        pid,
                        os_code = error.raw_os_error(),
                    ),
                },
                WAIT_TIMEOUT if remaining.is_zero() => {
                    let cleanup_os_code = stop_child(&mut child);
                    failed!(
                        "exit",
                        "process_timeout",
                        "GreeneTrans 上传工具超时，待发包已保留",
                        pid,
                        cleanup_os_code,
                    );
                }
                WAIT_TIMEOUT => {
                    // 仅查元数据，不用读权限句柄争抢正在写入的日志。
                    receipt.observe_empty_log(&self.log);
                }
                _ => {
                    let os_code = io::Error::last_os_error().raw_os_error();
                    let cleanup_os_code = stop_child(&mut child);
                    failed!(
                        "exit",
                        "wait_error",
                        "无法确认 GreeneTrans 上传工具的退出结果",
                        pid,
                        os_code,
                        cleanup_os_code,
                    );
                }
            }
        };
        if !status.success() {
            failed!(
                "exit",
                "nonzero_exit",
                "GreeneTrans 上传工具失败，请检查客户端",
                pid,
                exit_code = status.code(),
            );
        }
        tracing::info!(
            operation_id,
            component = "welink_forwarding",
            peer = "GreeneTrans",
            stage = "confirmation",
            outcome = "waiting",
            pid,
            exit_code = 0,
            "welink_transfer_progress"
        );
        let deadline = Instant::now() + confirm_timeout;
        while Instant::now() < deadline {
            let result = receipt.read(&self.log, deadline);
            match result {
                Ok(true) => {
                    tracing::info!(
                        operation_id,
                        component = "welink_forwarding",
                        peer = "GreeneTrans",
                        stage = "confirmation",
                        outcome = "confirmed",
                        ftp_code = 226,
                        pid,
                        elapsed_ms = logging::elapsed_ms(started),
                        "welink_transfer_result"
                    );
                    return Ok(());
                }
                Ok(false) => thread::sleep(
                    CONFIRM_POLL.min(deadline.saturating_duration_since(Instant::now())),
                ),
                Err(error) if log_is_busy(&error) => {
                    thread::sleep(
                        CONFIRM_POLL.min(deadline.saturating_duration_since(Instant::now())),
                    );
                }
                Err(error) if error.kind() == io::ErrorKind::InvalidData => failed!(
                    "confirmation",
                    "log_generation_unverified",
                    "无法核实轮转后的 GreeneTrans 新日志，待发包已保留",
                    pid,
                ),
                Err(error) => failed!(
                    "confirmation",
                    "log_error",
                    LOG_ERROR,
                    pid,
                    os_code = error.raw_os_error(),
                ),
            }
        }
        failed!(
            "confirmation",
            "confirmation_timeout",
            "GreeneTrans 上传确认超时，待发包已保留",
            pid,
        );
    }
}

fn stop_child(child: &mut Child) -> Option<i32> {
    child
        .kill()
        .and_then(|()| child.wait())
        .err()
        .and_then(|error| error.raw_os_error())
}

fn log_is_busy(error: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};
    error.raw_os_error().is_some_and(|code| {
        matches!(
            code.cast_unsigned(),
            ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION
        )
    })
}

fn open_log(path: &Path, metadata_only: bool) -> io::Result<Option<(File, Metadata)>> {
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    if metadata_only {
        options.access_mode(0);
    }
    match options.open(path) {
        Ok(file) => {
            let metadata = file.metadata()?;
            if !metadata.is_file()
                || is_reparse(&metadata)
                || !final_path(&file).is_some_and(|real| same_path(path, &real))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid managed log path",
                ));
            }
            Ok(Some((file, metadata)))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct LogIdentity {
    volume: u32,
    index: (u32, u32),
}

fn log_identity(log: &File) -> io::Result<LogIdentity> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: The file and writable information struct are valid for the call.
    if unsafe { GetFileInformationByHandle(log.as_raw_handle(), &raw mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(LogIdentity {
        volume: info.dwVolumeSerialNumber,
        index: (info.nFileIndexHigh, info.nFileIndexLow),
    })
}

const LOG_BOUNDARY_BYTES: usize = 32;

fn bounded_len(len: u64, limit: usize) -> usize {
    usize::try_from(len).map_or(limit, |len| len.min(limit))
}

fn log_boundary(log: &mut File, offset: u64) -> io::Result<[u8; LOG_BOUNDARY_BYTES]> {
    let mut bytes = [0; LOG_BOUNDARY_BYTES];
    let count = bounded_len(offset, bytes.len());
    if count != 0 {
        log.seek(SeekFrom::Start(offset - count as u64))?;
        log.read_exact(&mut bytes[LOG_BOUNDARY_BYTES - count..])?;
    }
    Ok(bytes)
}

struct UploadConfirmation<'a> {
    started: std::time::SystemTime,
    identity: Option<LogIdentity>,
    boundary: [u8; LOG_BOUNDARY_BYTES],
    offset: u64,
    target: bool,
    partial: Vec<u8>,
    buffer: Vec<u8>,
    filename: &'a [u8],
}

impl<'a> UploadConfirmation<'a> {
    fn start(path: &Path, filename: &'a str) -> io::Result<Self> {
        let started = std::time::SystemTime::now();
        let (identity, boundary, offset) = match open_log(path, false)? {
            Some((mut log, metadata)) => {
                let offset = metadata.len();
                (
                    Some(log_identity(&log)?),
                    log_boundary(&mut log, offset)?,
                    offset,
                )
            }
            None => (None, [0; LOG_BOUNDARY_BYTES], 0),
        };
        Ok(Self {
            started,
            identity,
            boundary,
            offset,
            target: false,
            partial: Vec::new(),
            buffer: Vec::new(),
            filename: filename.as_bytes(),
        })
    }

    fn reset_empty(&mut self, identity: LogIdentity) {
        self.identity = Some(identity);
        self.offset = 0;
        self.boundary = [0; LOG_BOUNDARY_BYTES];
        self.partial.clear();
        self.target = false;
    }

    fn observe_empty_log(&mut self, path: &Path) {
        let Ok(Some((file, metadata))) = open_log(path, true) else {
            return;
        };
        if metadata.len() == 0 {
            if let Ok(identity) = log_identity(&file) {
                self.reset_empty(identity);
            }
        }
    }

    fn read(&mut self, path: &Path, deadline: Instant) -> io::Result<bool> {
        // Don't keep a read handle across the child invocation or between polls:
        // the managed client owns log writing and may need exclusive access.
        let Some((mut log, metadata)) = open_log(path, false)? else {
            return Ok(false);
        };
        let identity = log_identity(&log)?;
        let end = metadata.len();
        let replaced = self.identity.is_some_and(|previous| identity != previous);
        if (replaced || self.offset != 0) && end == 0 {
            // 实际看到空日志才能从零重读，上一代的 STOR 不能关联到下一代的 226。
            self.reset_empty(identity);
        } else {
            let anchored =
                self.offset <= end && log_boundary(&mut log, self.offset)? == self.boundary;
            if !anchored || (replaced && (self.offset == 0 || metadata.created()? <= self.started))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "日志被替换或缩短，无法证明新增范围",
                ));
            }
            if replaced {
                // 仅从已观测的字节边界向后读。复制而来的 STOR 和半行不延续。
                self.partial.clear();
                self.target = false;
            }
        }
        self.identity = Some(identity);
        if self.offset < end {
            self.buffer.resize(IO_BUFFER_BYTES, 0);
        }
        while self.offset < end {
            if Instant::now() >= deadline {
                break;
            }
            let limit = bounded_len(end - self.offset, self.buffer.len());
            let count = log.read(&mut self.buffer[..limit])?;
            if count == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "managed log changed",
                ));
            }
            self.offset += count as u64;
            for part in self.buffer[..count].split_inclusive(|byte| *byte == b'\n') {
                if part.last() == Some(&b'\n') {
                    let line = if self.partial.is_empty() {
                        part
                    } else {
                        self.partial.extend_from_slice(part);
                        &self.partial
                    };
                    let (target, receipt) = scan_line(line, self.target, self.filename);
                    self.target = target;
                    self.partial.clear();
                    if receipt {
                        return Ok(true);
                    }
                } else {
                    self.partial.extend_from_slice(part);
                }
            }
        }
        self.boundary = log_boundary(&mut log, self.offset)?;
        Ok(self.offset == end && scan_line(&self.partial, self.target, self.filename).1)
    }
}

fn scan_line(line: &[u8], mut target: bool, filename: &[u8]) -> (bool, bool) {
    static COMMAND: LazyLock<BytesRegex> = LazyLock::new(|| {
        regex_literal(BytesRegex::new(
            r"(?-u)\b(STOR|STOU|RETR|LIST|NLST|MLSD|APPE|ABOR)(?:[ \t]+([^\s]+)|[\s]|$)",
        ))
    });
    static FAILED: LazyLock<BytesRegex> =
        LazyLock::new(|| regex_literal(BytesRegex::new(r"(?-u)\b[45]\d\d[ -]")));
    const RECEIPT: &[u8] = b"226 Transfer complete.";
    if let Some(command) = COMMAND.captures(line) {
        target = &command[1] == b"STOR"
            && command
                .get(2)
                .is_some_and(|entry| entry.as_bytes() == filename);
    }
    target &= !FAILED.is_match(line);
    (
        target,
        target && line.windows(RECEIPT.len()).any(|part| part == RECEIPT),
    )
}

#[cfg(test)]
mod tests;
