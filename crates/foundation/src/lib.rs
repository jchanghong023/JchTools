//! 无业务依赖的共享基础设施：诊断日志、性能打点、应用配置与系统代理。
#[cfg(windows)]
pub mod app_exit;
#[cfg(feature = "download-http")]
pub mod download_http;
pub mod logging;
pub mod perf;
pub mod process_identity;
pub mod proxy_config;
#[cfg(windows)]
pub mod process_job;
#[cfg(feature = "realtest")]
pub mod realtest;
#[cfg(all(test, feature = "realtest"))]
mod realtest_batch;
#[cfg(all(test, feature = "realtest"))]
mod realtest_permissions;
pub mod system_proxy;
pub mod xberg_settings;

/// 与主程序共用工作区版本，不取各功能模块的独立版本。
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 隔离测试支持；环境覆盖只在测试或显式 `test-hooks` 特性下可用。
#[cfg(any(test, feature = "test-hooks"))]
pub mod test_support;
