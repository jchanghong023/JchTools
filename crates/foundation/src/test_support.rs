//! 基础库内的隔离测试夹具。
//!
//! 资产、运行时和设置测试会改写隔离覆盖变量；并行线程共享进程环境，
//! 必须经同一把锁串行，避免相互覆盖。
use std::sync::{LazyLock, Mutex};

/// 同一测试进程内，各模块共用一把环境锁。
pub fn env_lock() -> &'static Mutex<()> {
    static LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
    &LOCK
}

#[cfg(windows)]
pub(crate) mod registry {
    /// SAFETY: 调用方提供只读的 NUL 结尾宽字符串或空指针。
    pub(crate) unsafe fn matches(ptr: *const u16, expected: &str) -> bool {
        !ptr.is_null()
            && expected
                .encode_utf16()
                .chain([0])
                .enumerate()
                // SAFETY: 碰到实际名称的 NUL 时一定停止。
                .all(|(index, unit)| unsafe { *ptr.add(index) } == unit)
    }

    /// SAFETY: data 为空（查询长度）或有 size 字节可写容量。
    pub(crate) unsafe fn return_text(
        text: &str,
        data: *mut std::ffi::c_void,
        size: &mut u32,
    ) -> u32 {
        let units: Vec<_> = text.encode_utf16().chain([0]).collect();
        let needed = (units.len() * 2) as u32;
        let capacity = std::mem::replace(size, needed);
        if !data.is_null() {
            if capacity < needed {
                return windows_sys::Win32::Foundation::ERROR_MORE_DATA;
            }
            // SAFETY: 已核实容量；调用方的缓冲区与局部字节不重叠。
            unsafe {
                std::ptr::copy_nonoverlapping(
                    units.as_ptr().cast::<u8>(),
                    data.cast(),
                    needed as usize,
                )
            };
        }
        0
    }
}
