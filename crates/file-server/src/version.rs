//! 手动替换后按当前文件身份及系统变更时间识别续传版本，不预读文件正文。
use sha2::{Digest, Sha256};
use std::{fs::File, mem::size_of, os::windows::io::AsRawHandle};
use windows_sys::Win32::Storage::FileSystem::{
    FileBasicInfo, FileIdInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO, FILE_ID_INFO,
};

pub(crate) fn etag(file: &File, length: u64) -> Option<String> {
    let handle = file.as_raw_handle();
    let mut id = FILE_ID_INFO::default();
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: 从同一有效文件句柄同步读取各信息类对应的结构，大小与缓冲区一致。
    let got_id = unsafe {
        GetFileInformationByHandleEx(handle, FileIdInfo, (&raw mut id).cast(), size_of::<FILE_ID_INFO>() as u32)
    };
    // SAFETY: 句柄由 file 持有，basic 的地址和长度在调用期间有效。
    let got_basic = unsafe {
        GetFileInformationByHandleEx(handle, FileBasicInfo, (&raw mut basic).cast(), size_of::<FILE_BASIC_INFO>() as u32)
    };
    if got_id == 0 || got_basic == 0 || basic.ChangeTime == 0 || id.FileId.Identifier == [0; 16] {
        return None;
    }
    let hash = Sha256::new()
        .chain_update(id.VolumeSerialNumber.to_le_bytes())
        .chain_update(id.FileId.Identifier)
        .chain_update(basic.ChangeTime.to_le_bytes())
        .chain_update(basic.LastWriteTime.to_le_bytes())
        .chain_update(length.to_le_bytes())
        .finalize();
    Some(format!("\"v1-{}\"", hex::encode(hash)))
}
