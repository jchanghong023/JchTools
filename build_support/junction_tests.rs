//! 部署与 Markdown 测试共用的本地目录夹具，不启动外部程序或要求符号链接权限。
use std::{
    ffi::c_void,
    fs, io,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn DeviceIoControl(
        handle: *mut c_void,
        code: u32,
        input: *const c_void,
        input_size: u32,
        output: *mut c_void,
        output_size: u32,
        returned: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
}

pub(super) fn make_dir_link(link: &Path, target: &Path) -> io::Result<()> {
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00a4;
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xa000_0003;

    let absolute = target.canonicalize()?;
    let wide: Vec<_> = absolute.as_os_str().encode_wide().collect();
    let print = wide.strip_prefix(&[92, 92, 63, 92]).unwrap_or(&wide); // 去掉 Windows 长路径前缀。
    let print_len = u16::try_from(print.len() * 2).unwrap();
    let substitute_len = print_len + 8; // NT 路径前缀 \??\
    let mut data = Vec::new();
    data.extend(IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    data.extend((8 + substitute_len + print_len + 4).to_le_bytes());
    data.extend(0u16.to_le_bytes());
    for offset in [0, substitute_len, substitute_len + 2, print_len] {
        data.extend(offset.to_le_bytes());
    }
    for unit in r"\??\"
        .encode_utf16()
        .chain(print.iter().copied())
        .chain([0])
        .chain(print.iter().copied())
        .chain([0])
    {
        data.extend(unit.to_le_bytes());
    }
    fs::create_dir(link)?;
    let file = fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(link)?;
    let mut returned = 0;
    // SAFETY: 独占夹具中的目录句柄、完整挂载点数据及返回长度在同步调用期间均有效。
    let success = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_REPARSE_POINT,
            data.as_ptr().cast(),
            u32::try_from(data.len()).unwrap(),
            std::ptr::null_mut(),
            0,
            &raw mut returned,
            std::ptr::null_mut(),
        )
    };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    assert_eq!(link.canonicalize()?, absolute, "目录链接未指向夹具目标");
    Ok(())
}
