use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf, Prefix};
use windows_sys::Win32::Storage::FileSystem::{
    GetDriveTypeW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

const MAX_CREDENTIAL_BYTES: u64 = 1024 * 1024;
const DRIVE_FIXED: u32 = 3;

fn unsafe_path() -> io::Error {
    io::ErrorKind::InvalidInput.into()
}

// 先拒绝 UNC、设备名、ADS 和上跳，避免在核定前解析任何远端路径。
fn local_parts(path: &Path) -> Option<(u8, impl Iterator<Item = &std::ffi::OsStr>)> {
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return None;
    };
    let Prefix::Disk(drive) = prefix.kind() else {
        return None;
    };
    if parts.next() != Some(Component::RootDir)
        || !parts.clone().all(|part| {
            matches!(part, Component::Normal(name) if !name.as_encoded_bytes().contains(&b':')
                && !name.as_encoded_bytes().ends_with(b".") && !name.as_encoded_bytes().ends_with(b" "))
        })
    {
        return None;
    }
    Some((drive, parts.map(|part| part.as_os_str())))
}

pub(super) fn read_local_credentials(source: &Path) -> io::Result<Vec<u8>> {
    let (drive, parts) = local_parts(source).ok_or_else(unsafe_path)?;
    let root = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: root 是有效且以 NUL 结尾的 DOS 盘符根路径。
    if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_FIXED {
        return Err(unsafe_path());
    }
    let mut path = PathBuf::from(format!("{}:\\", char::from(drive)));
    let mut parents = Vec::new();
    let mut parts = parts.peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        let is_dir = parts.peek().is_some();
        // 逐级打开重解析点本身，并持有不共享删除权限的目录句柄直到读取完毕。
        let file = OpenOptions::new()
            .read(true)
            .share_mode(if is_dir {
                FILE_SHARE_READ | FILE_SHARE_WRITE
            } else {
                FILE_SHARE_READ
            })
            .custom_flags(
                FILE_FLAG_OPEN_REPARSE_POINT
                    | if is_dir {
                        FILE_FLAG_BACKUP_SEMANTICS
                    } else {
                        0
                    },
            )
            .open(&path)?;
        let meta = file.metadata()?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || if is_dir {
                !meta.is_dir()
            } else {
                !meta.is_file()
            }
        {
            return Err(unsafe_path());
        }
        if is_dir {
            parents.push(file);
        } else {
            let mut bytes = Vec::new();
            file.take(MAX_CREDENTIAL_BYTES + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_CREDENTIAL_BYTES {
                return Err(io::ErrorKind::InvalidData.into());
            }
            return Ok(bytes);
        }
    }
    Err(unsafe_path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_path_rejects_remote_redirect_or_alternate_stream_syntax() {
        assert!(local_parts(Path::new(r"C:\Users\example\.cac\.credentials.json")).is_some());
        for path in [
            r"\\host\share\.cac\.credentials.json",
            r"\\?\UNC\host\share\.cac\.credentials.json",
            r"\\.\C:\Users\example\.cac\.credentials.json",
            r"C:relative\.cac\.credentials.json",
            r"C:\Users\example\..\.cac\.credentials.json",
            r"C:\Users\example.\.cac\.credentials.json",
            r"C:\Users\example\.cac\.credentials.json:other",
        ] {
            assert!(local_parts(Path::new(path)).is_none(), "{path}");
        }
    }
}
