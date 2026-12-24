use super::Error;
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

    /// `true` 表示本次调用停止了尚未发布成品的任务。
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
        let mut temp = TempFile::write(target, &self.name, &self.chunks, cancellation)?;
        for index in 0_u64.. {
            cancellation.check()?;
            let name = candidate_name(&self.name, index);
            let path = target.join(name.as_ref());
            let mut status = cancellation.lock();
            if *status == Status::Cancelled {
                return Err(Error::Cancelled);
            }
            match temp.publish(&path) {
                Ok(()) => {
                    *status = Status::Published;
                    return Ok(directory.join(name.as_ref()));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                Err(error) => return Err(Error::Save(error)),
            }
        }
        unreachable!("保存名称序号不可能耗尽")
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

fn candidate_name(name: &str, index: u64) -> std::borrow::Cow<'_, str> {
    if index == 0 {
        return name.into();
    }
    let suffix = format!(" ({index})");
    let (stem, extension) = name.rsplit_once('.').filter(|(stem, ext)| !stem.is_empty() && ext.len() + suffix.len() < 254)
        .map_or((name, ""), |(stem, _)| (stem, &name[stem.len()..]));
    let mut end = (255 - suffix.len() - extension.len()).min(stem.len());
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}{extension}", &stem[..end]).into()
}

struct TempFile { path: PathBuf }

impl TempFile {
    fn write(directory: &Path, original_name: &str, chunks: &[Option<Box<[u8]>>], cancellation: &Cancellation) -> Result<Self, Error> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let (temp, mut file) = loop {
            cancellation.check()?;
            let number = NEXT.fetch_add(1, Ordering::Relaxed).wrapping_add(std::process::id());
            // 使用 8.3 兼容名，不会出现能作为成品名的另一 Windows 短路径别名。
            let name = format!("{number:08X}.TMP");
            if name.eq_ignore_ascii_case(original_name) {
                continue;
            }
            let path = directory.join(name);
            match File::create_new(&path) {
                Ok(file) => break (Self { path }, file),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => (),
                Err(err) => return Err(Error::Save(err)),
            }
        };
        for chunk in chunks {
            cancellation.check()?;
            file.write_all(chunk.as_deref().ok_or(Error::Incomplete)?).map_err(Error::Save)?;
        }
        file.sync_all().map_err(Error::Save)?;
        Ok(temp)
    }

    fn publish(&mut self, to: &Path) -> io::Result<()> {
        publish(&self.path, to)?;
        #[cfg(windows)]
        // MoveFileW 已移走临时文件，不碰原来的路径。
        self.path.clear();
        Ok(())
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.path);
        }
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
