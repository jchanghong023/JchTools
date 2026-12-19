use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, Metadata},
    io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
};
use windows_sys::Win32::{
    Globalization::CompareStringOrdinal,
    Storage::FileSystem::{GetDriveTypeW, GetFinalPathNameByHandleW, FILE_ATTRIBUTE_REPARSE_POINT},
};

fn disk(prefix: Prefix<'_>) -> Option<u8> {
    match prefix {
        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => Some(drive.to_ascii_uppercase()),
        _ => None,
    }
}

pub(crate) fn on_local_drive(path: &Path) -> bool {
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

pub(crate) fn same_name(a: &OsStr, b: &OsStr) -> bool {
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

pub(crate) fn relative_under<'a>(root: &Path, path: &'a Path) -> Option<&'a Path> {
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

pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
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

pub(crate) fn resolve_local_path(path: &Path, allow_missing: bool) -> io::Result<PathBuf> {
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

pub(crate) fn verified_local_file(path: &Path) -> io::Result<PathBuf> {
    let path = resolve_local_path(path, false)?;
    if !fs::symlink_metadata(&path)?.is_file() || !same_path(&path, &fs::canonicalize(&path)?) {
        return Err(invalid_local_path());
    }
    // 客户端接受普通 DOS 路径。
    Ok(path)
}

pub(crate) fn is_reparse(metadata: &Metadata) -> bool {
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

pub(crate) fn final_path(file: &File) -> Option<PathBuf> {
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

#[cfg(test)]
mod tests;
