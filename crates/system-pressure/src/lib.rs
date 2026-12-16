//! 手动启停的独立系统压力记录器；生产输出位置、周期与保留时长固定。

#[cfg(windows)]
mod collector;
#[cfg(windows)]
mod service;
#[cfg(any(windows, test))]
mod window;

/// D盘存在时固定输出到其根目录，否则使用系统临时目录；写入失败不切换目录。
pub fn output_path() -> std::path::PathBuf {
    #[cfg(feature = "test-hooks")]
    if let Some(path) = std::env::var_os("JCHTOOLS_TEST_SYSTEM_PRESSURE_OUTPUT") {
        return std::path::PathBuf::from(path);
    }
    output_path_for(std::path::Path::new(r"D:\"))
}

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
}

/// 查询真实后台状态；不会启动后台或创建输出文件。
pub fn status() -> Result<Snapshot, String> {
    #[cfg(windows)]
    {
        service::status()
    }
    #[cfg(not(windows))]
    {
        Err("系统压力记录仅支持 Windows".into())
    }
}

/// 手动启动独立后台，完成初始化后返回；running表示后台存活且已就绪，不代表CSV写入正常。
/// 文件占用时仍返回running=true并附error告警，后台继续采样及每2秒重试，解除占用后清除告警。
pub fn start() -> Result<Snapshot, String> {
    #[cfg(windows)]
    {
        service::start(
            std::env::current_exe()
                .map_err(|error| format!("无法取得系统压力记录程序路径：{error}"))?,
        )
    }
    #[cfg(not(windows))]
    {
        Err("系统压力记录仅支持 Windows".into())
    }
}

/// 等待后台停止后返回；保留已输出的 CSV。
pub fn stop() -> Result<Snapshot, String> {
    #[cfg(windows)]
    {
        service::stop()
    }
    #[cfg(not(windows))]
    {
        Err("系统压力记录仅支持 Windows".into())
    }
}

/// 仅供主程序内部后台模式调用，不依赖 GUI 生命周期。
pub fn serve() -> Result<(), String> {
    #[cfg(windows)]
    {
        service::serve()
    }
    #[cfg(not(windows))]
    {
        Err("系统压力记录仅支持 Windows".into())
    }
}

/// 产品测试使用真实主程序入口，生产启动始终使用当前程序。
#[cfg(all(windows, feature = "test-hooks"))]
pub fn start_for_test(executable: std::path::PathBuf) -> Result<Snapshot, String> {
    service::start(executable)
}
