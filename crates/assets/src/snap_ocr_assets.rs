//! 截图 OCR（O 分区）的随包资产校验与就绪检查。
//!
//! 资产清单（resources/snap-ocr-assets.json）编译进主程序：结果窗专用字体和
//! OFL 许可证直接内置于随包 worker，按清单固定大小与 SHA-256 校验（O-05/O-09）；
//! 识别用的模型、推理运行库与 `xberg.exe` 从应用级 SQLite 保存的共享目录读取，
//! 按截图场景固定清单检查成员存在性。标准清单中的后台程序、字体与共享组件
//! 均随主包交付，初始化和检查默认不联网、不下载或更新截图组件（O-06/O-10）；
//! 构建环境增补的非内置清单条目仍按清单校验并补缺安装。
//! 初始化入口复核清单并原子写入许可 notice：取消或失败删除本轮 staging，
//! 不覆盖已经校验通过的完整资产。
//! 底层校验/原子落位与推理组件安装核心与转 Markdown 共用
//! [`crate::asset_util`]；流式下载原语与转 Markdown 音频可选资产下载共用。
//! P-10：初始化、共享下载和测试传输路径共用 operation span；每次 GET 的 request_id
//! 关联逐跳代理选择、重定向和直连回退。日志只记录安全 URL、分类码与计数，
//! 不记录响应正文、完整错误文本、路径内容或认证信息；UI 错误文案保持原样。

mod download;
mod install;
mod manifest;
mod metadata;
mod readiness;

pub use download::download_asset;
pub use install::initialize;
pub use metadata::fetch_release_json;
pub use readiness::{
    asset_root, pipe_name, readiness, readiness_at, worker_install_path, xberg_inference_ready,
    xberg_inference_root,
};

#[cfg(test)]
use crate::asset_util::finalize_staging;

#[cfg(test)]
use {
    download::{
        checked_download_total, download_asset_with, download_attempt_scoped,
        download_attempt_error, download_asset_scoped, download_body_budget, download_response_body,
        http_status_failure,

        is_read_timeout, proxy_direct_failure, request_retry, resolve_redirect, NetworkDownloader,
        Retry,
    },
    install::{initialize_staged_at_component, initialize_staged_with, initialize_with},

    manifest::{
        load_manifest, validate_manifest, write_notice, SnapAsset, SnapAssetManifest,
        SnapInferencePack, SnapLicense, SnapMember, SnapWorker,
    },
    metadata::{fetch_release_json_with_proxy, read_release_body},
    readiness::{
        asset_ready, local_asset_readiness, snapshot_readiness, verify_bundled_worker,
        worker_readiness, worker_ready, worker_repair_message, xberg_layout_ready,
    },
};

#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(test)]
mod tests;
#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(test)]
mod tests_initialize;
#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(test)]
mod tests_manifest;
#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(test)]
mod tests_readiness;
#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(test)]
mod tests_support;
#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(test)]
mod tests_transport;
