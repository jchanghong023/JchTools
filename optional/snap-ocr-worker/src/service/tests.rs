//! `service` 测试公共根：共享的服务构造夹具与按域拆分的测试子模块。

use crate::service::autostart::{autostart_update_required, AutostartValue};
use crate::service::inference::{
    ocr_error, redact_user_path, reload_plan, reuse_inference, stop_background_with_retry,
    verify_component, verify_font_assets, verify_manifest_file, warm_up_failure, worker,
    ReloadPlan, WORKER_STOP_ATTEMPTS,
};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use crate::service::{
    selection_cancel_is_current, tray, ActivityPhase, Command, CopyTask, LoadFailure, ModelState,
    OcrError, PendingCopyHotkey, PendingHotkey, Service, Settings, Work, DEFAULT_COPY_HOTKEY,
    DEFAULT_MAX_IMAGE_BYTES,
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
    single_use_lifetimes,
)]
mod tray_cases;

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
    single_use_lifetimes,
)]
mod hotkey;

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
    single_use_lifetimes,
)]
mod model_state;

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
    single_use_lifetimes,
)]
mod inference_assets;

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
    single_use_lifetimes,
)]
mod autostart;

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
    single_use_lifetimes,
)]
mod clipboard;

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
    single_use_lifetimes,
)]
mod settings;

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
    single_use_lifetimes,
)]
mod modules;

/// 状态 JSON（自启值注入 Absent，避免测试触碰注册表）。
pub(super) fn status_of(service: &Service) -> serde_json::Value {
    service.status_with_autostart(&Ok(AutostartValue::Absent))
}

/// 构造可直接喂 [`Command::OcrFinished`] 的最小服务（模型就绪、任务进行中），
/// 返回服务与 Work 接收端（供断言后台重载指令）。
fn ready_busy_service(root: &Path) -> (Service, mpsc::Receiver<Work>) {
    let (commands, _) = mpsc::channel();
    let (work, work_rx) = mpsc::channel();
    let mut service = Service::new(
        root.to_path_buf(),
        Settings::load(root),
        tray::TrayHandle::for_test(),
        None,
        commands,
        work,
        Arc::new(AtomicBool::new(false)),
    );
    service.model = ModelState::Ready;
    service.phase = ActivityPhase::Processing;
    (service, work_rx)
}
