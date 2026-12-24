use std::{fs::File, io};

mod windows;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    Directory,
    Metadata,
    Read,
}

#[derive(Clone, Copy)]
struct Attributes {
    volume: u32,
    directory: bool,
    regular_disk_entry: bool,
}

trait FileSystem {
    type Handle;

    fn root(&self, drive: u8) -> io::Result<Self::Handle>;
    fn child(&self, parent: &Self::Handle, name: &str, access: Access) -> io::Result<Self::Handle>;
    fn attributes(&self, handle: &Self::Handle) -> io::Result<Attributes>;
}

struct LocalPath<'a> {
    drive: u8,
    rest: &'a str,
}

impl LocalPath<'_> {
    fn parse(path: &str) -> io::Result<LocalPath<'_>> {
        let path = path.strip_prefix(r"\\?\").unwrap_or(path);
        let [drive, b':', separator, ..] = path.as_bytes() else {
            return Err(invalid_path());
        };
        if !drive.is_ascii_alphabetic() || !matches!(*separator, b'/' | b'\\') {
            return Err(invalid_path());
        }
        let rest = &path[3..];
        if !rest.split(['\\', '/']).all(valid_name) {
            return Err(invalid_path());
        }
        Ok(LocalPath {
            drive: drive.to_ascii_uppercase(),
            rest,
        })
    }
}

fn valid_name(name: &str) -> bool {
    if name.is_empty()
        || name.ends_with(['.', ' '])
        || name.chars().any(|c| c <= '\u{1f}' || matches!(c, ':' | '"' | '<' | '>' | '*' | '?' | '|'))
    {
        return false;
    }
    // DOS 保留名即使带扩展名也不作为普通文件发布。
    let stem = name.split('.').next().unwrap_or_default().trim_end_matches(' ');
    !["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "CLOCK$"]
        .iter()
        .any(|device| stem.eq_ignore_ascii_case(device))
        && !stem.split_at_checked(3).is_some_and(|(prefix, number)| {
            (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
                && (matches!(number.as_bytes(), [b'0'..=b'9']) || matches!(number, "¹" | "²" | "³"))
        })
}

fn invalid_path() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "要求本地盘上的绝对普通文件路径")
}

pub(crate) fn validate_path(path: &str) -> Result<(), String> {
    LocalPath::parse(path).map(|_| ()).map_err(|error| error.to_string())
}

pub fn availability(path: &str) -> Result<bool, String> {
    match open(path, true) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

pub(crate) fn open(path: &str, metadata_only: bool) -> io::Result<File> {
    open_with(&windows::Windows, path, metadata_only)
}

fn open_with<F: FileSystem>(fs: &F, path: &str, metadata_only: bool) -> io::Result<F::Handle> {
    let span = jchtools_foundation::logging::operation_span("file_server", "open_local_file");
    let _entered = span.enter();
    tracing::debug!(component = "file_server", event = "file_access_started", path, metadata_only, "正在打开发布文件");
    let result = walk(fs, path, metadata_only);
    match &result {
        Ok(_) => tracing::debug!(component = "file_server", event = "file_access_completed", path, "已验证发布文件句柄"),
        Err(error) => tracing::debug!(component = "file_server", event = "file_access_completed", path, error_type = ?error.kind(), error_code = error.raw_os_error(), "未打开发布文件"),
    }
    result
}

fn walk<F: FileSystem>(fs: &F, path: &str, metadata_only: bool) -> io::Result<F::Handle> {
    let path = checked("parse_path", LocalPath::parse(path))?;
    let root = checked("open_volume_root", fs.root(path.drive))?;
    let root_info = checked("verify_volume_root", verify(fs, &root, Access::Directory, None))?;
    let (directories, file_name) = path.rest.rsplit_once(['\\', '/']).unwrap_or(("", path.rest));
    // 从卷根开始固定所有父目录，逐项相对已打开的句柄解析。父目录不共享删除，
    // 防止遍历期间被改名移出原树；取得最终文件后才释放父目录句柄。
    let mut ancestors = Vec::new();
    let volume = Some(root_info.volume);
    for name in directories.split_terminator(['\\', '/']) {
        let parent = ancestors.last().unwrap_or(&root);
        let child = checked("open_directory", fs.child(parent, name, Access::Directory))?;
        checked("verify_directory", verify(fs, &child, Access::Directory, volume))?;
        ancestors.push(child);
    }
    let parent = ancestors.last().unwrap_or(&root);
    let access = if metadata_only { Access::Metadata } else { Access::Read };
    let file = checked("open_file", fs.child(parent, file_name, access))?;
    checked("verify_file", verify(fs, &file, access, volume))?;
    Ok(file)
}

fn verify<F: FileSystem>(fs: &F, handle: &F::Handle, access: Access, volume: Option<u32>) -> io::Result<Attributes> {
    let info = fs.attributes(handle)?;
    if !info.regular_disk_entry || info.directory != (access == Access::Directory) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "不是可发布的普通文件路径，或路径含重解析点"));
    }
    if volume.is_some_and(|volume| volume != info.volume) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "文件句柄不在选定的本地卷上"));
    }
    Ok(info)
}

fn checked<T>(stage: &str, result: io::Result<T>) -> io::Result<T> {
    result.inspect_err(|error| {
        tracing::debug!(component = "file_server", event = "file_access_stage_failed", stage, error_type = ?error.kind(), error_code = error.raw_os_error(), error = %error, "本地文件校验未通过");
    })
}

#[cfg(test)]
mod tests;
