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
    output_path_for(std::path::Path::new(r"D:\"))
}

#[cfg(any(windows, test))]
fn output_path_for(root: &std::path::Path) -> std::path::PathBuf {
    if root.is_dir() {
        root.join("秒启工具箱-performance.csv")
    } else {
        std::env::temp_dir().join("秒启工具箱-performance.csv")
    }
}

/// SPL-04、H-10：查询路径只判断根目录是否存在，不能创建采集文件。
#[test]
fn pressure_path_uses_existing_drive_or_temp_without_starting_capture() -> std::io::Result<()> {
    let drive = tempfile::tempdir()?;
    let name = "秒启工具箱-performance.csv";
    assert_eq!(output_path_for(drive.path()), drive.path().join(name));
    assert!(!drive.path().join(name).exists());
    assert_eq!(
        output_path_for(&drive.path().join("missing-drive")),
        std::env::temp_dir().join(name)
    );
    Ok(())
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
