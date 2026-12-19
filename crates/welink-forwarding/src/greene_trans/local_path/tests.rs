#![allow(clippy::unwrap_used)]

use super::*;
use std::{ffi::OsStr, fs::OpenOptions, io};

fn junction(link: &Path, target: &Path) {
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{
        Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT},
        System::IO::DeviceIoControl,
    };

    fs::create_dir_all(link).unwrap();
    let file = OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(link)
        .unwrap();
    let print: Vec<_> = target.as_os_str().encode_wide().collect();
    let substitute: Vec<_> = r"\??\"
        .encode_utf16()
        .chain(print.iter().copied())
        .collect();
    let substitute_len = u16::try_from(substitute.len() * 2).unwrap();
    let print_len = u16::try_from(print.len() * 2).unwrap();
    let mut data = Vec::new();
    data.extend(0xA000_0003u32.to_le_bytes()); // IO_REPARSE_TAG_MOUNT_POINT
    data.extend((8 + substitute_len + print_len + 4).to_le_bytes());
    data.extend(0u16.to_le_bytes()); // Reserved
    for offset in [0, substitute_len, substitute_len + 2, print_len] {
        data.extend(offset.to_le_bytes());
    }
    for value in substitute.into_iter().chain([0]).chain(print).chain([0]) {
        data.extend(value.to_le_bytes());
    }
    let mut returned = 0;
    // SAFETY: 有效本地目录和完整挂载点缓冲区；同步调用不借用到返回以后。
    let success = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            0x0009_00a4, // FSCTL_SET_REPARSE_POINT
            data.as_ptr().cast(),
            u32::try_from(data.len()).unwrap(),
            std::ptr::null_mut(),
            0,
            &raw mut returned,
            std::ptr::null_mut(),
        )
    };
    assert_ne!(
        success,
        0,
        "无法创建真实 junction：{}",
        io::Error::last_os_error()
    );
}

#[test]
fn only_absolute_paths_on_local_drives_qualify() {
    let root = tempfile::tempdir().unwrap();
    assert!(on_local_drive(root.path()));
    assert!(on_local_drive(Path::new(r"C:\Windows")));
    assert!(!on_local_drive(Path::new(r"\\server\share\file")));
    assert!(!on_local_drive(Path::new(r"C:file")));
    assert!(!on_local_drive(Path::new("relative\\file")));
    assert!(!on_local_drive(Path::new("")));
}

#[test]
fn names_compare_case_insensitively_including_non_ascii() {
    assert!(same_name(OsStr::new("Photo.PNG"), OsStr::new("photo.png")));
    assert!(same_name(OsStr::new("截图.png"), OsStr::new("截图.PNG")));
    assert!(!same_name(OsStr::new("a.txt"), OsStr::new("b.txt")));
    assert!(!same_name(OsStr::new("截图.png"), OsStr::new("图截.png")));
}

#[test]
fn relative_paths_stay_under_the_same_drive_root() {
    let root = Path::new(r"C:\Account\IM");
    let nested = relative_under(root, Path::new(r"c:\account\im\2026\photo.png")).unwrap();
    assert_eq!(nested, Path::new(r"2026\photo.png"));
    assert_eq!(relative_under(root, root).unwrap(), Path::new(""));
    assert!(relative_under(Path::new(r"\\?\C:\Account"), Path::new(r"C:\Account\file")).is_some());
    assert!(relative_under(root, Path::new(r"C:\AccountCopy\file")).is_none());
    assert!(relative_under(root, Path::new(r"D:\Account\IM\file")).is_none());
    assert!(relative_under(root, Path::new(r"C:\Account")).is_none());
    assert!(relative_under(root, Path::new("IM\\file")).is_none());
    assert!(relative_under(
        Path::new(r"\\server\share"),
        Path::new(r"\\server\share\file")
    )
    .is_none());

    assert!(same_path(
        Path::new(r"C:\Account"),
        Path::new(r"c:\ACCOUNT")
    ));
    assert!(!same_path(
        Path::new(r"C:\Account"),
        Path::new(r"C:\Account\child")
    ));
    assert!(!same_path(
        Path::new(r"C:\Account"),
        Path::new(r"D:\Account")
    ));
}

#[test]
fn dos_paths_reject_drives_relative_unc_and_colon_components() {
    assert_eq!(
        local_dos_path(Path::new(r"c:\Account\Sub Dir\file.txt")).unwrap(),
        PathBuf::from(r"C:\Account\Sub Dir\file.txt")
    );
    for invalid in [
        r"\\server\share\file",
        "relative\\file",
        r"C:file",
        r"C:\a:b\file",
    ] {
        let error = local_dos_path(Path::new(invalid)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{invalid}");
    }
}

#[test]
fn resolve_and_verify_follow_local_junctions_only() {
    let root = tempfile::tempdir().unwrap();
    let real = root.path().join("real storage");
    let alias = root.path().join("alias");
    let file = real.join("payload.zip");
    fs::create_dir_all(&real).unwrap();
    fs::write(&file, b"payload").unwrap();
    junction(&alias, &real);

    assert_eq!(
        resolve_local_path(&alias.join("payload.zip"), false).unwrap(),
        file
    );
    assert_eq!(
        verified_local_file(&alias.join("payload.zip")).unwrap(),
        file
    );
    assert_eq!(resolve_local_path(&file, false).unwrap(), file);

    let missing = real.join("not-there").join("deep.zip");
    assert_eq!(resolve_local_path(&missing, true).unwrap(), missing);
    assert!(resolve_local_path(&missing, false).is_err());
    assert!(verified_local_file(&missing).is_err());
    assert!(verified_local_file(&real).is_err());
}

#[test]
fn final_paths_and_reparse_flags_describe_open_files() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("data.bin");
    fs::write(&file, b"data").unwrap();
    let opened = File::open(&file).unwrap();
    let resolved = final_path(&opened).unwrap();
    assert!(
        same_path(Path::new(&resolved), &file),
        "{} vs {}",
        resolved.display(),
        file.display()
    );
    assert!(!is_reparse(&fs::symlink_metadata(&file).unwrap()));

    let alias = root.path().join("alias");
    junction(&alias, root.path());
    assert!(is_reparse(&fs::symlink_metadata(&alias).unwrap()));
}

#[test]
fn terminal_junction_and_cyclic_redirect_are_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let alias = temp.path().join("cycle");
    junction(&alias, temp.path());
    assert_eq!(
        resolve_local_path(&alias, true).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    fs::remove_dir(&alias).unwrap();
    junction(&alias, &alias);
    assert_eq!(
        resolve_local_path(&alias.join("data"), true)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    fs::remove_dir(&alias).unwrap();
}

#[test]
fn final_path_is_not_truncated_for_long_cache_paths() {
    let temp = tempfile::tempdir().unwrap();
    let mut directory = fs::canonicalize(temp.path()).unwrap();
    for index in 0..8 {
        directory.push(format!("{index}-{}", "folder".repeat(12)));
    }
    fs::create_dir_all(&directory).unwrap();
    let path = directory.join("data.bin");
    fs::write(&path, b"payload").unwrap();
    let file = File::open(&path).unwrap();
    let resolved = final_path(&file).unwrap();
    assert!(same_path(&resolved, &path));
}
