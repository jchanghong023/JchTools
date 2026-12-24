use super::{Access, Attributes, FileSystem};
use std::{
    ffi::c_void,
    fs::File,
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, RawHandle},
    ptr,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, FILE_TYPE_DISK, GetFileInformationByHandle,
    GetFileType, QueryDosDeviceW,
};

// NtOpenFile 的 NT 对象属性及打开选项，不是 CreateFileW 的 Win32 FILE_FLAG_*。
const OBJ_CASE_INSENSITIVE: u32 = 0x40;
const OBJ_DONT_REPARSE: u32 = 0x1000;
const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0000_0020;
const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const SYNCHRONIZE: u32 = 0x0010_0000;

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *const u16,
}

#[repr(C)]
struct ObjectAttributes {
    length: u32,
    root_directory: RawHandle,
    object_name: *const UnicodeString,
    attributes: u32,
    security_descriptor: *const c_void,
    security_quality_of_service: *const c_void,
}

#[repr(C)]
struct IoStatusBlock {
    status_or_pointer: usize,
    information: usize,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtOpenFile(
        file_handle: *mut RawHandle,
        desired_access: u32,
        object_attributes: *const ObjectAttributes,
        io_status_block: *mut IoStatusBlock,
        share_access: u32,
        open_options: u32,
    ) -> i32;
    fn RtlNtStatusToDosError(status: i32) -> u32;
}

pub(super) struct Windows;

impl FileSystem for Windows {
    type Handle = File;

    fn root(&self, drive: u8) -> io::Result<File> {
        let drive = [u16::from(drive), u16::from(b':'), 0];
        let mut target = [0_u16; 512];
        // SAFETY: drive 以 NUL 结尾，target 在调用期间可写，长度与实际数组一致。
        if unsafe { QueryDosDeviceW(drive.as_ptr(), target.as_mut_ptr(), 512) } == 0 {
            return Err(volume_error(io::Error::last_os_error()));
        }
        // 第一项是当前 DOS 映射，其余项是旧映射。仅接受可直接打开的内核本地卷名，
        // 不尝试打开 UNC 重定向器、映射网络驱动器或指向任意目录的 SUBST 别名。
        let end = target.iter().position(|&unit| unit == 0)
            .filter(|&end| is_local_volume(&target[..end]))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "指定盘符不是直接映射的本地盘"))?;
        target[end] = u16::from(b'\\');
        // 直接打开已识别的设备名，不再解析盘符，避免盘符重映射竞态。
        nt_open(ptr::null_mut(), &target[..=end], Access::Directory).map_err(volume_error)
    }

    fn child(&self, parent: &File, name: &str, access: Access) -> io::Result<File> {
        let name: Vec<_> = name.encode_utf16().collect();
        nt_open(parent.as_raw_handle(), &name, access)
    }

    fn attributes(&self, handle: &File) -> io::Result<Attributes> {
        // SAFETY: 文件拥有有效句柄，且整个系统调用期间保持打开。
        if unsafe { GetFileType(handle.as_raw_handle()) } != FILE_TYPE_DISK {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "请求的句柄不属于磁盘文件系统"));
        }
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: 文件句柄有效，info 是可完整写入的 Win32 输出结构。
        if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &raw mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Attributes {
            volume: info.dwVolumeSerialNumber,
            directory: info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0,
            regular_disk_entry: info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DEVICE) == 0,
        })
    }
}

fn volume_error(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::NotFound {
        // 未确认卷根，不能当成允许的尾部文件缺失。
        return io::Error::new(io::ErrorKind::InvalidInput, format!("无法确认指定盘符的本地卷：{error}"));
    }
    error
}

pub(super) fn is_local_volume(target: &[u16]) -> bool {
    [r"\Device\HarddiskVolume", r"\Device\CdRom", r"\Device\Floppy"]
        .iter()
        .any(|prefix| {
            target.split_at_checked(prefix.len()).is_some_and(|(head, suffix)| {
                head.iter().copied().eq(prefix.encode_utf16())
                    && !suffix.is_empty()
                    && suffix.iter().all(|unit| (u16::from(b'0')..=u16::from(b'9')).contains(unit))
            })
        })
}

fn nt_open(parent: RawHandle, name: &[u16], access: Access) -> io::Result<File> {
    let length = u16::try_from(std::mem::size_of_val(name)).map_err(|_| super::invalid_path())?;
    let name = UnicodeString {
        length,
        maximum_length: length,
        buffer: name.as_ptr(),
    };
    // NT ABI 的固定结构大小在所有目标架构上均适合 u32。
    #[allow(clippy::cast_possible_truncation)]
    const ATTRIBUTES_SIZE: u32 = std::mem::size_of::<ObjectAttributes>() as u32;
    let attributes = ObjectAttributes {
        length: ATTRIBUTES_SIZE,
        root_directory: parent,
        object_name: &raw const name,
        attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        security_descriptor: ptr::null(),
        security_quality_of_service: ptr::null(),
    };
    let (rights, share, kind) = match access {
        Access::Directory => (FILE_TRAVERSE, FILE_SHARE_READ | FILE_SHARE_WRITE, FILE_DIRECTORY_FILE),
        Access::Metadata => (0, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, FILE_NON_DIRECTORY_FILE),
        // 允许其他读者与原子替换；拒绝已有或之后打开的正文写入者及其可写映射。
        Access::Read => (FILE_READ_DATA, FILE_SHARE_READ | FILE_SHARE_DELETE, FILE_NON_DIRECTORY_FILE),
    };
    let mut handle = ptr::null_mut();
    let mut status_block = IoStatusBlock { status_or_pointer: 0, information: 0 };
    // SAFETY: 所有输入和输出指针的布局符合 NT ABI；parent 在调用期间由调用者保活，
    // 目录使用卷根绝对 NT 名或单个已验证的相对分量，普通文件从不以写入或创建方式打开。
    let status = unsafe {
        NtOpenFile(
            &raw mut handle,
            rights | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &raw const attributes,
            &raw mut status_block,
            share,
            kind | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
        )
    };
    if status < 0 {
        // SAFETY: 该函数只将 NTSTATUS 整数映射到系统错误码，无指针或所有权要求。
        let error = unsafe { RtlNtStatusToDosError(status) };
        return Err(io::Error::from_raw_os_error(error.cast_signed()));
    }
    // SAFETY: 成功的 NtOpenFile 交出唯一应关闭的有效文件句柄，转由 File 管理。
    Ok(unsafe { File::from_raw_handle(handle) })
}
