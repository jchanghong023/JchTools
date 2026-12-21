use std::{
    fs::{self, OpenOptions},
    io,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
};

#[link(name = "kernel32")]
extern "system" {
    fn MoveFileExW(source: *const u16, target: *const u16, flags: u32) -> i32;
    fn SetFileInformationByHandle(
        file: std::os::windows::io::RawHandle,
        class: i32,
        information: *const u32,
        size: u32,
    ) -> i32;
}

pub(super) fn move_file(source: &Path, target: &Path) -> io::Result<()> {
    const WRITE_THROUGH: u32 = 8;
    let source: Vec<_> = source.as_os_str().encode_wide().chain([0]).collect();
    let target: Vec<_> = target.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: 两个缓冲区均为有效的 NUL 结尾 UTF-16 路径，调用期间保持有效。
    if unsafe { MoveFileExW(source.as_ptr(), target.as_ptr(), WRITE_THROUGH) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(super) fn remove_file(path: &Path) -> io::Result<()> {
    const FILE_DISPOSITION_INFO_EX: i32 = 21;
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => (),
        result => return result,
    }
    // 直接解除目录项，不清除文件的只读位（这一位也可能属于用户保留的其他硬链接）。
    let file = OpenOptions::new()
        .access_mode(0x1_0000) // DELETE
        .custom_flags(0x0020_0000) // FILE_FLAG_OPEN_REPARSE_POINT
        .open(path)?;
    let flags = 0x13_u32; // DELETE | POSIX_SEMANTICS | IGNORE_READONLY_ATTRIBUTE
    // SAFETY: file 是仍打开的 Windows 句柄，flags 的地址和 4 字节长度符合 FILE_DISPOSITION_INFO_EX。
    if unsafe {
        SetFileInformationByHandle(file.as_raw_handle(), FILE_DISPOSITION_INFO_EX, &flags, 4)
    } == 0
    {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
