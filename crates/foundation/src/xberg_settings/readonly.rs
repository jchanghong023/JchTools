use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf, Prefix};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, FILE_ATTRIBUTE_REPARSE_POINT};

use super::{default_state_dir, discovery, settings_from_db, store, valid_runtime_directory};

fn drive_letter(path: &Path) -> Option<u8> {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return None;
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return None;
    };
    (matches!(components.next(), Some(Component::RootDir))
        && components.all(|component| {
            matches!(component, Component::Normal(name) if !name.as_encoded_bytes().contains(&b':'))
        }))
    .then_some(letter)
}

/// 访问文件前拒绝远程路径和重解析点，保留“文件不存在”和“不安全”的区别。
pub fn check_local_realtest_path(path: &Path) -> Result<(), String> {
    let drive = drive_letter(path).ok_or("验收路径不是绝对本地卷路径")?;
    let root = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: root 是以 NUL 结尾且无嵌入 NUL 的盘符根路径。
    if unsafe { GetDriveTypeW(root.as_ptr()) } != 3 {
        return Err("验收只读取固定本地磁盘上的资料".into());
    }
    let mut components = path.components();
    let mut prefix = PathBuf::new();
    prefix.extend(components.by_ref().take(2));
    for component in components {
        prefix.push(component);
        match fs::symlink_metadata(&prefix) {
            Ok(metadata) if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 => {
                return Err("验收路径包含重解析点".into());
            }
            Ok(_) => (),
            Err(error) if error.kind() == ErrorKind::NotFound => break,
            Err(_) => return Err("无法检查验收路径".into()),
        }
    }
    Ok(())
}

fn saved_directory(root: &Path) -> Result<Option<PathBuf>, String> {
    let load_legacy = || {
        let path = root.join("markdown-assets").join("xberg-runtime-path.txt");
        check_local_realtest_path(&path)?;
        store::read_legacy_file(&path)
    };
    let path = root.join("config.sqlite3");
    check_local_realtest_path(&path)?;
    let mut file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return load_legacy().map(|value| value.map(|value| PathBuf::from(value.trim())));
        }
        Err(_) => return Err("无法读取现有应用配置".into()),
    };
    let mut header = [0_u8; 20];
    // 应用配置使用回滚日志。只读打开 WAL 仍可能创建旁路文件，因此拒绝。
    if file.read_exact(&mut header).is_err()
        || &header[..16] != b"SQLite format 3\0"
        || header[18..20] != [1, 1]
    {
        return Err("无法在不创建数据库旁路文件的条件下读取配置".into());
    }
    drop(file);
    check_local_realtest_path(&root.join("config.sqlite3-journal"))?;
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| "无法只读打开应用配置")?;
    db.busy_timeout(Duration::from_secs(2))
        .map_err(|_| "无法限制配置读取等待时间")?;
    Ok(settings_from_db(&db, load_legacy, false)?
        .directory()
        .map(Path::to_owned))
}

fn existing_runtime(path: PathBuf) -> Result<Option<PathBuf>, String> {
    if !path.is_absolute() {
        return Ok(None);
    }
    check_local_realtest_path(&path.join("xberg.exe"))?;
    Ok(valid_runtime_directory(&path)?.then_some(path))
}

/// 从真实应用配置和安装器登记只读发现生效目录，不初始化、迁移或保存设置。
pub fn readonly_effective_directory() -> Result<Option<PathBuf>, String> {
    if let Some(path) = saved_directory(&default_state_dir()?)? {
        if let Some(existing) = existing_runtime(path)? {
            return Ok(Some(existing));
        }
    }
    match discovery::installed_directory()? {
        Some(installed) => existing_runtime(installed.join("xberg")),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::drive_letter;
    use std::path::Path;

    #[test]
    fn rejects_network_devices_relative_paths_and_alternate_streams() {
        for path in [
            r"\\host\share\xberg",
            r"\\?\UNC\host\share\xberg",
            r"\\.\C:\xberg",
            r"C:xberg",
            r"C:\xberg\..\elsewhere",
            r"C:\xberg\xberg.exe:payload",
        ] {
            assert_eq!(drive_letter(Path::new(path)), None, "{path}");
        }
        assert_eq!(
            drive_letter(Path::new(r"\\?\C:\JchTools\xberg")),
            Some(b'C')
        );
    }
}
