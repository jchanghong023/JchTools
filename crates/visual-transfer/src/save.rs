use super::Error;
use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Status {
    #[default]
    Active,
    Cancelled,
    Published,
    Failed,
}

/// 一次接收任务的停止信号。它和成品发布使用同一个提交点，不会回删已发布文件。
#[derive(Default)]
pub struct Cancellation {
    status: Mutex<Status>,
}

impl Cancellation {
    pub fn new() -> Self {
        Self::default()
    }

    /// `true` 表示本次调用向尚未结束的任务发出了停止请求。
    pub fn cancel(&self) -> bool {
        let mut status = self.lock();
        if *status != Status::Active {
            return false;
        }
        *status = Status::Cancelled;
        true
    }

    pub fn is_cancelled(&self) -> bool {
        *self.lock() == Status::Cancelled
    }

    /// 检测到实际故障后保留失败终态，不让稍后的停止覆盖它。
    pub fn finish_failed(&self) {
        *self.lock() = Status::Failed;
    }

    pub(super) fn check(&self) -> Result<(), Error> {
        if self.is_cancelled() { Err(Error::Cancelled) } else { Ok(()) }
    }

    fn lock(&self) -> MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// 完成长度和 SHA-256 校验但尚未发布的文件。丢弃它不会留下文件。
pub struct VerifiedFile {
    name: String,
    chunks: Vec<Option<Box<[u8]>>>,
}

impl VerifiedFile {
    pub(super) fn new(name: String, chunks: Vec<Option<Box<[u8]>>>) -> Self {
        Self { name, chunks }
    }

    /// `directory` 是适配器解析的最终保存目录（Windows 为下载目录下的「视觉传输」）。
    /// 保存失败或取消不会发布部分文件；重名时生成新路径，绝不覆盖。
    pub fn save(self, directory: &Path, cancellation: &Cancellation) -> Result<PathBuf, Error> {
        cancellation.check()?;
        fs::create_dir_all(directory).map_err(Error::Save)?;
        // Windows 使用绝对的 verbatim 路径发布，支持长下载目录。
        #[cfg(windows)]
        let target = &fs::canonicalize(directory).map_err(Error::Save)?;
        #[cfg(not(windows))]
        let target = directory;
        let mut temp = TempFile::create(target, &self.name, cancellation)?;
        let result = temp.write(&self.chunks, cancellation).and_then(|()| {
            for index in 0_u64.. {
                cancellation.check()?;
                let name = candidate_name(&self.name, index);
                let path = target.join(name.as_ref());
                let mut status = cancellation.lock();
                if *status == Status::Cancelled {
                    return Err(Error::Cancelled);
                }
                match publish(&temp.path, &path) {
                    Ok(()) => {
                        *status = Status::Published;
                        return Ok(directory.join(name.as_ref()));
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                    Err(error) => return Err(Error::Save(error)),
                }
            }
            unreachable!("保存名称序号不可能耗尽")
        });
        // MoveFileW 已移走源文件；Unix 验证路径则使用同目录硬链接。
        if cfg!(windows) && result.is_ok() {
            result
        } else {
            finish_save(result, &temp.path, || remove_temporary(&temp))
        }
    }
}

pub(super) fn safe_basename(name: &str) -> bool {
    if name.is_empty() || name.ends_with([' ', '.']) || name.encode_utf16().count() > 255
        || name.chars().any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
    {
        return false;
    }
    let stem = name.split('.').next().unwrap_or_default().trim_end_matches(' ');
    if ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "CLOCK$"]
        .iter().any(|reserved| stem.eq_ignore_ascii_case(reserved))
    {
        return false;
    }
    let mut letters = stem.chars();
    if let Some(last) = letters.next_back() {
        if matches!(last, '1'..='9' | '¹' | '²' | '³')
            && ["COM", "LPT"].iter().any(|reserved| letters.as_str().eq_ignore_ascii_case(reserved))
        {
            return false;
        }
    }
    true
}

fn name_units(c: char) -> usize {
    if cfg!(windows) { c.len_utf16() } else { c.len_utf8() }
}

fn candidate_name(name: &str, index: u64) -> Cow<'_, str> {
    if index == 0 {
        return name.into();
    }
    let suffix = format!(" ({index})");
    let limit = 255 - suffix.len();
    let (stem, extension, used) = name.rsplit_once('.')
        .filter(|(stem, _)| !stem.is_empty())
        .and_then(|(stem, ext)| {
            let units = 1 + ext.chars().map(name_units).sum::<usize>();
            (units + name_units(stem.chars().next()?) <= limit)
                .then(|| (stem, &name[stem.len()..], units))
        })
        .unwrap_or((name, "", 0));
    let mut remaining = limit - used;
    let end = stem.char_indices().find_map(|(position, c)| {
        if let Some(rest) = remaining.checked_sub(name_units(c)) {
            remaining = rest;
            None
        } else {
            Some(position)
        }
    }).unwrap_or(stem.len());
    format!("{}{suffix}{extension}", &stem[..end]).into()
}

pub(super) fn finish_save<T>(
    result: Result<T, Error>,
    path: &Path,
    cleanup: impl FnOnce() -> io::Result<()>,
) -> Result<T, Error> {
    match cleanup() {
        Ok(()) => result,
        Err(error) => Err(Error::Cleanup {
            path: path.to_owned(),
            error,
            cause: result.err().map(Box::new),
        }),
    }
}

struct TempFile {
    path: PathBuf,
    file: File,
}

impl TempFile {
    fn create(directory: &Path, original_name: &str, cancellation: &Cancellation) -> Result<Self, Error> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        loop {
            cancellation.check()?;
            let number = NEXT.fetch_add(1, Ordering::Relaxed).wrapping_add(std::process::id());
            // 使用 8.3 兼容名，不会出现能作为成品名的另一 Windows 短路径别名。
            let name = format!("{number:08X}.TMP");
            if name.eq_ignore_ascii_case(original_name) {
                continue;
            }
            let path = directory.join(name);
            match create_temporary(&path) {
                Ok(file) => return Ok(Self { path, file }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                Err(error) => return Err(Error::Save(error)),
            }
        }
    }

    fn write(&mut self, chunks: &[Option<Box<[u8]>>], cancellation: &Cancellation) -> Result<(), Error> {
        for chunk in chunks {
            cancellation.check()?;
            self.file.write_all(chunk.as_deref().ok_or(Error::Incomplete)?).map_err(Error::Save)?;
        }
        self.file.sync_all().map_err(Error::Save)
    }
}

#[cfg(not(windows))]
fn create_temporary(path: &Path) -> io::Result<File> {
    File::create_new(path)
}

#[cfg(windows)]
fn create_temporary(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;

    const GENERIC_WRITE: u32 = 0x4000_0000;
    const DELETE: u32 = 0x0001_0000;
    // 在创建时即取得删除权限。只有新文件创建成功后才写入正文。
    File::options().write(true).create_new(true).access_mode(GENERIC_WRITE | DELETE).open(path)
}

#[cfg(not(windows))]
fn remove_temporary(temp: &TempFile) -> io::Result<()> {
    fs::remove_file(&temp.path)
}

#[cfg(windows)]
fn remove_temporary(temp: &TempFile) -> io::Result<()> {
    use std::ffi::c_void;
    use std::os::windows::io::{AsRawHandle, RawHandle};

    #[link(name = "kernel32")]
    extern "system" {
        fn SetFileInformationByHandle(
            handle: RawHandle,
            class: i32,
            information: *const c_void,
            size: u32,
        ) -> i32;
    }

    const FILE_DISPOSITION_INFO: i32 = 4;
    let delete_file: u8 = 1;
    // SAFETY: 句柄归 temp 所有且以 DELETE 权限打开；FileDispositionInfo 接收一个 BOOLEAN。
    // 删除时不按路径重新打开，避免误删被重命名后占用旧路径的其他文件。
    let result = unsafe {
        SetFileInformationByHandle(temp.file.as_raw_handle(), FILE_DISPOSITION_INFO, (&raw const delete_file).cast(), 1)
    };
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn publish(from: &Path, to: &Path) -> io::Result<()> {
    // 同目录的硬链接一次性发布现有内容；目标已存在时不更改它。
    fs::hard_link(from, to)
}

#[cfg(windows)]
fn publish(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileW(from: *const u16, to: *const u16) -> i32;
    }

    let wide = |path: &Path| path.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
    let from = wide(from);
    let to = wide(to);
    // SAFETY: 两个缓冲区是活到调用结束的 NUL 结尾 UTF-16 路径；MoveFileW 不覆盖现有目标。
    if unsafe { MoveFileW(from.as_ptr(), to.as_ptr()) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
