//! 无业务依赖的共享基础设施：诊断日志、性能打点、应用配置与系统代理。
#[cfg(windows)]
pub mod app_exit;
pub mod app_identity;
pub mod app_paths;
pub mod background_runtime;
#[cfg(feature = "download-http")]
pub mod download_http;
pub mod logging;
pub mod perf;
pub mod process_identity;
#[cfg(windows)]
pub mod process_job;
pub mod proxy_config;
pub mod system_proxy;
pub mod tool_catalog;

/// 中心电脑的固定发布地址；正式版身份和校验信息仍取自 CNB。
pub mod update_source {
    pub const CENTER_IP: &str = "10.242.201.214";
    pub const PORT: u16 = 47863;
    pub const PATH: &str = "/JchTools-Setup.exe";
}
pub mod xberg_settings;

/// RegGetValueW 的原生边界；系统代理和安装目录查询使用各自的根键和视图。
#[cfg(windows)]
type RegistryQuery = unsafe extern "system" fn(
    windows_sys::Win32::System::Registry::HKEY,
    *const u16,
    *const u16,
    u32,
    *mut u32,
    *mut std::ffi::c_void,
    *mut u32,
) -> u32;

/// 与主程序共用工作区版本，不取各功能模块的独立版本。
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 隔离测试支持；只在本包单元测试编译时可用。
#[cfg(test)]
pub mod test_support;
