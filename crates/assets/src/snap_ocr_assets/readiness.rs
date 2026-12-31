use super::manifest::{load_manifest, SnapAsset, SnapWorker, DATA_DIRECTORY};
use crate::asset_util::{
    require_component_members, resolve_xberg_component, state_dir_asset_root, verify_file,
    verify_file_with_cancel,
};
use jchtools_foundation::{app_identity::BACKGROUND_EXE, app_paths};
use sha2::{Digest, Sha256};
use std::fmt::Write as FmtWrite;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// 仅单元测试从隔离夹具读取截图资产，不回退到安装目录。
#[cfg(test)]
fn test_asset_root_override() -> Option<PathBuf> {
    std::env::var_os("JCHTOOLS_SNAP_OCR_TEST_ASSET_ROOT")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// 用户状态目录下的 snap-ocr/ 仅保存许可证 notice、暂存和清单声明的扩展资产。
/// 回退链共用 `asset_util::state_dir_asset_root`（包内私有助手）。
pub fn asset_root() -> PathBuf {
    #[cfg(test)]
    if let Some(path) = test_asset_root_override() {
        return path;
    }
    state_dir_asset_root(DATA_DIRECTORY)
}

/// 截图服务命名管道名：`\\.\pipe\jchtools-snap-ocr-<hash>`，hash 为当前进程
/// TokenUser SID、TokenSessionId 和实际安装目录 SHA-256 的前 16 个小写字符。
/// 身份查询失败时拒绝连接。
pub fn pipe_name() -> Result<String, String> {
    let identity = jchtools_foundation::process_identity::user_session_key()?;
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    pipe_at(identity, &executable)
}

/// 两端窗口属性与截图控制管道使用同一用户、会话及安装身份，名称含 UTF-16 结束符。
pub struct RecorderProperties {
    pub recording: Vec<u16>,
    pub recorded: Vec<u16>,
}

impl RecorderProperties {
    pub fn current() -> Result<&'static Self, String> {
        // 只缓存运行时已核实的身份；安装目录暂时不可读时，下一次仍可重新确定。
        static NAMES: std::sync::OnceLock<RecorderProperties> = std::sync::OnceLock::new();
        if let Some(names) = NAMES.get() {
            return Ok(names);
        }
        let pipe = pipe_name()?;
        Ok(NAMES.get_or_init(|| Self::for_pipe(&pipe)))
    }

    pub(super) fn for_pipe(pipe: &str) -> Self {
        let name = |suffix: &str| {
            pipe.encode_utf16()
                .chain(suffix.encode_utf16())
                .chain(std::iter::once(0))
                .collect()
        };
        Self { recording: name(".Recording"), recorded: name(".Recorded") }
    }
}

pub(super) fn pipe_at(identity: &str, executable: &Path) -> Result<String, String> {
    let install = executable
        .parent()
        .ok_or("无法确定后台安装目录")?
        .canonicalize()
        .map_err(|error| format!("无法核实后台安装目录：{error}"))?;
    let mut digest = Sha256::new();
    digest.update(identity.as_bytes());
    digest.update([0]);
    digest.update(install.as_os_str().as_encoded_bytes());
    let digest = digest.finalize();
    let mut hash = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        // 两位十六进制，无格式化失败路径。
        let _ = write!(&mut hash, "{byte:02x}");
    }
    Ok(format!(r"\\.\pipe\jchtools-snap-ocr-{hash}"))
}

fn background_directory() -> Result<PathBuf, String> {
    #[cfg(test)]
    if let Some(root) = test_asset_root_override() {
        return Ok(root.join("install"));
    }
    app_paths::application_directory()
}

pub fn worker_install_path() -> Result<PathBuf, String> {
    let manifest = load_manifest()?;
    worker_install_path_in(&manifest.workers[0], background_directory)
}

/// 就绪检查、初始化与启动链统一校验唯一随包映像。旧缓存不参与判定。
pub(super) fn worker_install_path_in(
    worker: &SnapWorker,
    application: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<PathBuf, String> {
    worker_install_path_with_cancel(worker, application, None)
}

pub(super) fn worker_install_path_with_cancel(
    worker: &SnapWorker,
    application: impl FnOnce() -> Result<PathBuf, String>,
    cancel: Option<&AtomicBool>,
) -> Result<PathBuf, String> {
    if worker.is_pending() {
        tracing::debug!(
            event = "asset_worker_unavailable",
            reason = "pending_build",
            "轻量构建没有回填随包后台摘要"
        );
        return Err(format!(
            "后台程序清单仍为构建期占位（{}）；请使用完整开发组装，或{}",
            worker.id,
            worker_repair_message(worker)
        ));
    }
    let location = application().inspect_err(|_| {
        tracing::warn!(
            event = "asset_worker_directory_unavailable",
            "无法定位后台程序目录"
        );
    });
    location
        .and_then(|directory| {
            let path = directory.join(BACKGROUND_EXE);
            // 摘要相同的链接也不是随包映像。
            let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
                tracing::warn!(
                    event = "asset_worker_file_unavailable",
                    error_kind = ?error.kind(),
                    error_code = error.raw_os_error(),
                    "无法读取随包后台文件"
                );
                error.to_string()
            })?;
            if metadata.file_type().is_symlink() {
                tracing::warn!(event = "asset_worker_link_rejected", "拒绝以链接替代随包后台");
                return Err("随包后台程序不能是符号链接".to_string());
            }
            verify_at(&path, worker.size_bytes, &worker.sha256, cancel)?;
            Ok(path)
        })
        .map_err(|error| format!("后台程序校验失败：{error}；{}", worker_repair_message(worker)))
}

#[cfg(test)]
pub(super) fn worker_readiness(worker: &SnapWorker) -> Result<(), String> {
    worker_readiness_with_cancel(worker, None)
}

pub(super) fn worker_readiness_with_cancel(
    worker: &SnapWorker,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    worker_install_path_with_cancel(worker, background_directory, cancel).map(|_| ())
}

/// 离线检查资产，不创建目录、不修改文件。
pub fn readiness() -> Result<(), String> {
    check_readiness(None, None)
}

/// 校验 GUI 已恢复的生效目录，不重新读取设置。
pub fn readiness_at(runtime: &Path) -> Result<(), String> {
    check_readiness(Some(runtime), None)
}

pub(super) fn readiness_with_cancel(cancel: &AtomicBool) -> Result<(), String> {
    check_readiness(None, Some(cancel))
}

fn check_readiness(runtime: Option<&Path>, cancel: Option<&AtomicBool>) -> Result<(), String> {
    let manifest = load_manifest()?;
    let root = asset_root();
    check_readiness_for_with_cancel(&manifest, &root, cancel, || {
        snapshot_readiness_with(runtime, resolve_xberg_component)
    })
}

#[cfg(test)]
pub(super) fn check_readiness_for(
    manifest: &super::manifest::SnapAssetManifest,
    root: &Path,
    check_inference: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    check_readiness_for_with_cancel(manifest, root, None, check_inference)
}

fn check_readiness_for_with_cancel(
    manifest: &super::manifest::SnapAssetManifest,
    root: &Path,
    cancel: Option<&AtomicBool>,
    check_inference: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    local_asset_readiness_with_cancel(&manifest.assets, root, cancel)?;
    worker_readiness_with_cancel(&manifest.workers[0], cancel)?;
    check_inference()
}

#[cfg(test)]
pub(super) fn local_asset_readiness(assets: &[SnapAsset], root: &Path) -> Result<(), String> {
    local_asset_readiness_with_cancel(assets, root, None)
}

fn local_asset_readiness_with_cancel(
    assets: &[SnapAsset],
    root: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    for asset in assets {
        if asset.is_embedded() {
            continue;
        }
        // S7-05：透传具体失败原因（缺失/大小/摘要），GUI 侧直接展示该文案；
        // 压缩成统一「未安装或校验失败」会丢失失败种类（O-09/O-30）。
        if let Err(error) = asset_ready_with_cancel(asset, root, cancel) {
            tracing::error!(
                component = "snap_ocr_assets",
                event = "asset_readiness_failed",
                stage = "local_asset_verify",
                asset_id = %asset.id,
                result = "not_ready",
                "截图 OCR 资产就绪检查失败"
            );
            return Err(format!("资产 {}：{}", asset.id, error));
        }
    }
    Ok(())
}

/// 截图就绪与 worker 启动共用完整的 snapshot 成员清单；共同运行库不可遗漏，
/// 文档模型与音频可选资产不构成截图场景前置条件（XB-09）。
pub(super) fn readiness_inference_pack(_root: &Path) -> Result<(), String> {
    snapshot_readiness_with(None, resolve_xberg_component)
}

pub(super) fn snapshot_readiness_with(
    runtime: Option<&Path>,
    configured_component: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<(), String> {
    match runtime {
        Some(runtime) => snapshot_readiness(runtime),
        None => {
            let component = configured_component()?;
            snapshot_readiness(&component)
        }
    }
}

pub(super) fn snapshot_readiness(component: &Path) -> Result<(), String> {
    xberg_layout_ready(component)?;
    jchtools_xberg::xberg_runtime::validate_assets(component, "snapshot")
}

/// Xberg 推理组件安装根：`<资产根>/xberg-inference/`（每个发布版本一个 tag 子目录）。
#[must_use]
pub fn xberg_inference_root() -> PathBuf {
    asset_root().join("xberg-inference")
}

/// Xberg 推理组件的在位校验（存在性；XB-09 2026-10-02 修订后运行时不比对
/// 摘要）：
/// `xberg.exe` + `models/snapshot-ocr/{det.onnx,rec.onnx,dict/dict.txt}` + `onnxruntime.dll`。
/// `_root` 形参保留调用点形状；组件目录一律由共享解析规则提供（其删除属
/// 基线再生成事项，另行确认）。
pub fn xberg_inference_ready(_root: &Path) -> Result<PathBuf, String> {
    let component = resolve_xberg_component()?;
    xberg_layout_ready(&component).map(|()| component)
}

/// 单个组件目录的在位校验（存在性，不做摘要；XB-09 2026-10-02 修订后运行时不比对
/// 摘要）：`xberg.exe` + `models/snapshot-ocr/{det.onnx,rec.onnx,dict/dict.txt}` +
/// `onnxruntime.dll`。
pub(super) fn xberg_layout_ready(component: &Path) -> Result<(), String> {
    let required = [
        component.join("xberg.exe"),
        component
            .join("models")
            .join("snapshot-ocr")
            .join("det.onnx"),
        component
            .join("models")
            .join("snapshot-ocr")
            .join("rec.onnx"),
        component
            .join("models")
            .join("snapshot-ocr")
            .join("dict")
            .join("dict.txt"),
        component.join("onnxruntime.dll"),
    ];
    require_component_members(component, &required)
}

fn worker_repair_message(worker: &SnapWorker) -> String {
    format!(
        "重新安装当前版本的秒启工具箱以修复随包后台（{}）；不会下载其他版本",
        worker.install_path
    )
}

/// 单个资产（含全部成员）是否已在最终位置校验通过。
#[cfg(test)]
pub(super) fn asset_ready(asset: &SnapAsset, root: &Path) -> Result<(), String> {
    asset_ready_with_cancel(asset, root, None)
}

pub(super) fn asset_ready_with_cancel(
    asset: &SnapAsset,
    root: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    match asset.archive_type.as_str() {
        "file" => {
            let install_path = asset
                .install_path
                .as_ref()
                .ok_or_else(|| format!("文件资产 {} 缺少安装路径", asset.id))?;
            verify_at(
                &root.join(install_path),
                asset.size_bytes,
                &asset.sha256,
                cancel,
            )
        }
        "zip" => {
            if asset.members.is_empty() {
                return Err(format!("归档资产 {} 没有成员清单", asset.id));
            }
            for member in &asset.members {
                verify_at(
                    &root.join(&member.install_path),
                    member.size_bytes,
                    &member.sha256,
                    cancel,
                )?;
            }
            Ok(())
        }
        other => Err(format!("不支持的资产归档格式：{other}")),
    }
}

fn verify_at(
    path: &Path,
    size: u64,
    digest: &str,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    match cancel {
        Some(cancel) => verify_file_with_cancel(path, size, digest, cancel),
        None => verify_file(path, size, digest),
    }
}

