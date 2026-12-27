//! 手动启停的独立系统压力记录器；生产输出位置、周期与保留时长固定。

#[cfg(windows)]
mod collector;
#[cfg(windows)]
mod service;
#[cfg(any(windows, test))]
mod window;

/// D盘存在时固定输出到其根目录，否则使用系统临时目录；写入失败不切换目录。
#[cfg(windows)]
fn output_path() -> std::path::PathBuf {
    // SAFETY: GetLogicalDrives takes no arguments and does not access drive contents.
    let drives = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    output_path_for(drives)
}

#[cfg(any(windows, test))]
fn output_path_for(drives: u32) -> std::path::PathBuf {
    // A failed enumeration is not evidence that D: is absent. Use the preferred
    // location and let the actual read/write report any access error there.
    if drives == 0 || drives & (1 << 3) != 0 {
        std::path::Path::new(r"D:\").join("秒启工具箱-performance.csv")
    } else {
        std::env::temp_dir().join("秒启工具箱-performance.csv")
    }
}

#[test]
fn pressure_uses_temp_only_for_a_confirmed_missing_drive() {
    let name = "秒启工具箱-performance.csv";
    let preferred = std::path::Path::new(r"D:\").join(name);
    assert_eq!(output_path_for(0b1100), preferred);
    assert_eq!(output_path_for(0), preferred);
    assert_eq!(output_path_for(0b0100), std::env::temp_dir().join(name));
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub running: bool,
    pub error: Option<String>,
    /// 后台选择的输出位置；尚未开始过时，状态查询提供预计位置。
    pub output_path: Option<String>,
}

#[cfg(windows)]
pub use service::{serve, start, status, stop};

/// 查询真实后台状态；不会启动后台或创建输出文件。
#[cfg(not(windows))]
pub fn status() -> Result<Snapshot, String> {
    Err("系统压力记录仅支持 Windows".into())
}

/// 手动启动独立后台，完成初始化后返回。
#[cfg(not(windows))]
pub fn start() -> Result<Snapshot, String> {
    Err("系统压力记录仅支持 Windows".into())
}

/// 等待后台停止后返回；保留已输出的 CSV。
#[cfg(not(windows))]
pub fn stop() -> Result<Snapshot, String> {
    Err("系统压力记录仅支持 Windows".into())
}

/// 仅供主程序内部后台模式调用，不依赖 GUI 生命周期。
#[cfg(not(windows))]
pub fn serve() -> Result<(), String> {
    Err("系统压力记录仅支持 Windows".into())
}
