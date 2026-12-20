use crate::asset_util::{
    atomic_replace_dir, ensure_not_cancelled, finalize_staging, require_component_members,
    require_inference_members_for_scenario,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use uuid::Uuid;

use super::manifest::{asset_root, load_manifest, write_notice, AssetManifest};

const RUNTIME_SELECTION_FILE: &str = "xberg-runtime-path.txt";
/// 隔离单元测试的运行目录覆盖变量名（仅 cfg(test) 读取，生产行为不变）。
#[cfg_attr(not(test), allow(dead_code))]
pub(super) const TEST_RUNTIME_DIR_ENV: &str = "JCHTOOLS_MARKDOWN_TEST_RUNTIME_DIR";
#[cfg_attr(not(test), allow(dead_code))]
pub(super) const TEST_BUNDLED_DIR_ENV: &str = "JCHTOOLS_MARKDOWN_TEST_BUNDLED_DIR";
#[cfg_attr(not(test), allow(dead_code))]
pub(super) const TEST_MIGRATION_WARNING_ENV: &str = "JCHTOOLS_MARKDOWN_TEST_MIGRATION_WARNING";

/// 测试覆盖读取：变量不存在返回 None（无覆盖）；存在且为空表示无目录；
/// 存在且非空表示覆盖目录，非绝对路径视为非法覆盖并报错，避免误读真实配置。
/// 生产构建恒无覆盖。
#[cfg(test)]
fn test_dir_override(name: &str) -> Result<Option<Option<PathBuf>>, String> {
    let Some(value) = std::env::var_os(name) else {
        return Ok(None);
    };
    if value.is_empty() {
        return Ok(Some(None));
    }
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        return Err("测试 Xberg 目录覆盖必须是绝对路径".to_string());
    }
    Ok(Some(Some(path)))
}

#[cfg(not(test))]
fn test_dir_override(_name: &str) -> Result<Option<Option<PathBuf>>, String> {
    Ok(None)
}

/// 测试迁移警告覆盖：外层 None 表示无覆盖；生产构建恒无覆盖。
#[cfg(test)]
fn test_migration_warning() -> Option<Option<String>> {
    std::env::var_os(TEST_MIGRATION_WARNING_ENV).map(|value| {
        if value.is_empty() {
            None
        } else {
            Some(value.to_string_lossy().into_owned())
        }
    })
}

#[cfg(not(test))]
fn test_migration_warning() -> Option<Option<String>> {
    None
}

/// 组件目录解析：测试覆盖优先（与已保存运行目录同一覆盖），生产走共享解析规则。
pub(super) fn resolve_component_dir() -> Result<PathBuf, String> {
    if let Some(override_dir) = test_dir_override(TEST_RUNTIME_DIR_ENV)? {
        return override_dir.ok_or_else(|| {
            "未找到有效的 Xberg 运行目录：请在设置页检查状态，并从安装包修复随包资产".to_string()
        });
    }
    crate::asset_util::resolve_xberg_component()
}

/// 随包目录解析：测试覆盖优先，生产走 foundation 的随包发现。
pub(super) fn bundled_runtime_dir() -> Result<Option<PathBuf>, String> {
    if let Some(override_dir) = test_dir_override(TEST_BUNDLED_DIR_ENV)? {
        return Ok(override_dir);
    }
    jchtools_foundation::xberg_settings::bundled_directory()
}

/// 同一次只读查询返回有效来源和迁移警告，避免切换前再次写入配置。
pub(super) fn selection_for_migration() -> Result<(Option<PathBuf>, Option<String>), String> {
    if let Some(directory) = test_dir_override(TEST_RUNTIME_DIR_ENV)? {
        return Ok((directory, test_migration_warning().flatten()));
    }
    jchtools_foundation::xberg_settings::effective_directory_with_warning()
}

/// 读取应用级 SQLite 保存的共享 Xberg 运行目录。
pub fn load_saved_runtime_dir() -> Result<Option<PathBuf>, String> {
    if let Some(override_dir) = test_dir_override(TEST_RUNTIME_DIR_ENV)? {
        return Ok(override_dir);
    }
    jchtools_foundation::xberg_settings::effective_directory()
}

/// 校验已下载的 Xberg 运行目录：只做 document 场景成员存在性检查
/// （T-06 / XB-09：不比对大小与 SHA-256，用户可自行替换或更新引擎版本），
/// 缺失时汇总指认缺失项。
pub fn validate_runtime_dir(path: &Path) -> Result<(), String> {
    let manifest = load_manifest()?;
    if !path.is_dir() {
        return Err(format!(
            "Xberg 运行目录不存在或不是目录：{}",
            path.display()
        ));
    }
    let mut missing = Vec::new();
    for member in &manifest.xberg.members {
        if !jchtools_xberg::xberg_runtime::asset_for_scenario(&member.path, "document") {
            continue;
        }
        if !path.join(&member.path).is_file() {
            missing.push(member.path.clone());
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "Xberg 运行目录缺失必需文件（{} 项）：{}",
            missing.len(),
            missing.join("；")
        ))
    }
}

/// 保存运行目录：隔离测试已安装覆盖（变量存在）时只更新覆盖变量，
/// 不触碰真实应用配置；生产恒走 foundation 的 SQLite 保存。
fn persist_runtime_dir(path: &Path) -> Result<(), String> {
    if cfg!(test) && std::env::var_os(TEST_RUNTIME_DIR_ENV).is_some() {
        std::env::set_var(TEST_RUNTIME_DIR_ENV, path);
        return Ok(());
    }
    jchtools_foundation::xberg_settings::save(path)
}

/// 保存共享目录到 SQLite；各功能启动前分别校验其模型和运行库。
///
/// 保存成功后同步闭合文档场景就绪链（T-06/XB-19，S3-01 集成：转换页初始
/// 化入口移除后这里是 notice 的生产写点之一）：notice 缺失时原子补写。
/// notice 写入失败不回滚已保存的目录，但错误文本明确告知保存已生效，
/// 避免用户把有效目录当坏目录（目录本身有效，仅记录写入受阻）。
pub fn save_runtime_dir(path: &Path) -> Result<(), String> {
    persist_runtime_dir(path)?;
    ensure_document_notice().map_err(|error| {
        format!(
            "目录已保存，但许可证 notice 写入失败（文档场景就绪检查会被阻断，可重试保存）：{error}"
        )
    })
}

/// 确保文档场景就绪链的许可证 notice 已落盘（T-06）。
///
/// 已存在时幂等返回；缺失时先完整写入自有 staging，再以 create-new 语义原子发布文件。
/// 并发修复只复用已完整发布的成品，不交换整个 licenses 目录，不截断或覆盖既有文件。
/// 设置页保存、启动就绪检查与下载共用此闭环。
pub fn ensure_document_notice() -> Result<(), String> {
    ensure_document_notice_in(&asset_root()?)
}

pub fn ensure_document_notice_in(root: &Path) -> Result<(), String> {
    ensure_document_notice_with(root, |source, target| fs::hard_link(source, target))
}

pub(super) fn ensure_document_notice_with(
    root: &Path,
    publish: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), String> {
    let manifest = load_manifest()?;
    let licenses = root.join("licenses");
    let target = licenses.join("THIRD_PARTY_NOTICES.md");
    if target.is_file() {
        return Ok(());
    }
    fs::create_dir_all(&licenses).map_err(|error| format!("创建许可证目录失败：{error}"))?;
    let staging = root.join(format!(".notice-staging-{}", Uuid::new_v4().simple()));
    fs::create_dir_all(&staging).map_err(|error| format!("创建许可证临时目录失败：{error}"))?;
    let prepared = staging.join("THIRD_PARTY_NOTICES.md");
    let result =
        write_notice(&prepared, &manifest).and_then(|()| match publish(&prepared, &target) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && target.is_file() => {
                Ok(())
            }
            Err(error) => Err(format!("原子就位许可证 notice 失败：{error}")),
        });
    if let Err(error) = fs::remove_dir_all(&staging) {
        tracing::warn!(
            event = "notice_staging_cleanup_failed",
            error_type = ?error.kind(),
            "许可证暂存目录清理失败"
        );
    }
    result
}
/// 返回应用唯一生效运行目录（含未打开 GUI 的随包默认目录）。
pub fn runtime_dir() -> Result<PathBuf, String> {
    load_saved_runtime_dir()?
        .ok_or_else(|| "未找到 Xberg 运行目录，请检查安装包或设置页的共享目录".to_string())
}

/// 组件目录解析规则与就绪成员检查共用 [`crate::asset_util`] 的共享实现
/// （同一安装只能有一个解析口径，XB-09/XB-19）。
///
/// 媒体转录组件的在位校验（存在性；XB-09 2026-10-02 修订后运行时不比对
/// 摘要，与截图 OCR 侧口径一致）：`xberg.exe` + SenseVoice/VAD 模型 +
/// sherpa-onnx 四 DLL + FFmpeg 四 DLL。返回解析出的组件目录供转录进程注入
/// 环境变量。
#[cfg(test)]
pub(super) fn media_component_dir() -> Result<PathBuf, String> {
    let component = resolve_component_dir()?;
    require_media_component(&component)?;
    Ok(component)
}

fn require_media_component(component: &Path) -> Result<(), String> {
    let required = [
        component.join("xberg.exe"),
        component
            .join("models")
            .join("sense_voice_zh_en_ja_ko_yue_2024_07_17")
            .join("model.int8.onnx"),
        component
            .join("models")
            .join("sense_voice_zh_en_ja_ko_yue_2024_07_17")
            .join("tokens.txt"),
        component.join("models").join("vad").join("silero_vad.onnx"),
        component.join("sherpa-onnx").join("sherpa-onnx-c-api.dll"),
        component
            .join("sherpa-onnx")
            .join("sherpa-onnx-cxx-api.dll"),
        component.join("sherpa-onnx").join("onnxruntime.dll"),
        component
            .join("sherpa-onnx")
            .join("onnxruntime_providers_shared.dll"),
        component.join("ffmpeg").join("avutil-61.dll"),
        component.join("ffmpeg").join("swresample-7.dll"),
        component.join("ffmpeg").join("avcodec-63.dll"),
        component.join("ffmpeg").join("avformat-63.dll"),
    ];
    require_component_members(component, &required)
}

/// 使用媒体能力前校验它独有的固定资产；文档初始化不要求媒体模型。
pub fn validate_media() -> Result<(), String> {
    resolve_component_dir().and_then(|component| validate_media_at(&component))
}

pub fn validate_media_at(component: &Path) -> Result<(), String> {
    let result = (|| {
        check_media_manifest(&load_manifest()?, component)?;
        require_media_component(component)
    })();
    result.map_err(|error| {
        format!("缺少可选音频资产（FFmpeg 与音频模型），请在设置页主动下载；不会自动联网：{error}")
    })
}

/// 检查文档场景及许可证；读取应用配置时可首次迁移旧文本，不联网。
pub fn readiness() -> Result<(), String> {
    // 先校验内置清单本身：失效清单不得被当作可运行环境。
    load_manifest()?;
    let runtime = runtime_dir()?;
    validate_runtime_dir(&runtime)?;
    ensure_document_notice()?;
    Ok(())
}

/// 就绪检查的推理组件段：成员级存在性检查（XB-09 2026-10-02 修订；清单
/// 未接入时在位校验已覆盖）。
///
/// 成员检查基于共享解析规则（C-2，与截图 OCR 侧同口径）：组件目录只来自
/// 应用 SQLite 保存的共享 Xberg 目录（设置页保存或产品内下载；2026-10-04
/// 起不再有环境变量覆盖），成员检查必须与在位校验
/// （[`media_component_dir`]）使用同一目录——此前成员校验直接按资产根拼
/// `xberg-inference/<tag>/`，绕过共享解析，导致配置目录在位校验通过后仍必报
/// 成员校验失败、永远无法就绪（markdown::run 阻断转换，initialize 还会重复
/// 下载约 291MB 组件包）。markdown 清单成员的 install_path 本就是组件目录相对
/// 路径（无 `xberg-inference/<tag>/` 前缀，与 snap 清单不同），成员过滤与
/// 存在性检查经 [`crate::asset_util::require_inference_members_for_scenario`]
/// 与截图侧共用同一实现。
#[cfg(test)]
pub(super) fn readiness_inference_pack(manifest: &AssetManifest) -> Result<(), String> {
    check_media_manifest(manifest, &resolve_component_dir()?)
}

fn check_media_manifest(manifest: &AssetManifest, component: &Path) -> Result<(), String> {
    if let Some(inference) = &manifest.xberg_inference {
        require_inference_members_for_scenario(component, "media", &inference.members)?;
    }
    Ok(())
}

/// 校验用户运行目录并写入许可证 notice；不下载 Xberg（XB-10）。
///
/// 组件缺失时返回明确错误并指引
/// （不冒称就绪）。取消会删除本轮 staging 目录。
pub fn initialize(cancel: &AtomicBool, mut progress: impl FnMut(String)) -> Result<(), String> {
    let span = jchtools_foundation::logging::operation_span("runtime_assets", "initialize");
    let _entered = span.enter();
    let started = std::time::Instant::now();
    tracing::info!(
        event = "runtime_assets_initialize_started",
        "转 Markdown 组件初始化开始"
    );
    let mut stage = "prepare";
    let result = (|| {
        let root = asset_root()?;
        stage = "create_root";
        fs::create_dir_all(&root).map_err(|error| format!("创建资产目录失败：{error}"))?;
        if jchtools_file_core::fsutil::is_link(
            &fs::symlink_metadata(&root).map_err(|error| format!("检查资产目录失败：{error}"))?,
        ) {
            return Err("不能在指向其他位置的资产目录中初始化".into());
        }
        let _lease = take_initialization_lease(&root)?;
        cleanup_stale_staging(&root);
        ensure_not_cancelled(cancel)?;
        if readiness().is_ok() {
            tracing::debug!(
                event = "runtime_assets_reused",
                result = "already_ready",
                "转 Markdown 组件已就绪"
            );
            progress("转 Markdown 组件已就绪".to_string());
            return Ok(());
        }
        stage = "manifest";
        let manifest = load_manifest()?;
        let staging = root.join(format!(".staging-{}", Uuid::new_v4().simple()));
        stage = "create_staging";
        fs::create_dir_all(&staging).map_err(|error| format!("创建初始化临时目录失败：{error}"))?;
        stage = "runtime_validate_notice_install";
        let result = initialize_staged(&manifest, cancel, &mut progress, &staging, &root);
        stage = "finalize_staging";
        finalize_staging(result, &staging, &mut progress)
    })();
    let elapsed_ms = jchtools_foundation::logging::elapsed_ms(started);
    match &result {
        Ok(()) => tracing::info!(
            event = "runtime_assets_initialize_completed",
            elapsed_ms,
            result = "ready",
            "转 Markdown 组件初始化完成"
        ),
        Err(_) if cancel.load(std::sync::atomic::Ordering::Acquire) => tracing::info!(
            event = "runtime_assets_initialize_cancelled",
            stage,
            elapsed_ms,
            "转 Markdown 组件初始化已取消"
        ),
        Err(_) => tracing::error!(
            event = "runtime_assets_initialize_failed",
            stage,
            elapsed_ms,
            "转 Markdown 组件初始化失败"
        ),
    }
    result
}

fn take_initialization_lease(root: &Path) -> Result<fs::File, String> {
    let mut options = fs::OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    }
    let file = options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("initialization.lock"))
        .map_err(|error| format!("打开共享资产初始化锁失败：{error}"))?;
    if jchtools_file_core::fsutil::is_link(
        &file.metadata().map_err(|error| format!("检查共享资产初始化锁失败：{error}"))?,
    ) {
        return Err("共享资产初始化锁路径不安全".into());
    }
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => Err("共享资产初始化尚未空闲".into()),
        Err(fs::TryLockError::Error(error)) => Err(format!("获取共享资产初始化锁失败：{error}")),
    }
}

/// 仅回收当前资产根中初始化锁保护的暂存；不触碰旧资产源、音频回滚备份及成果。
fn cleanup_stale_staging(root: &Path) {
    let selection_temp_prefix = format!(".{RUNTIME_SELECTION_FILE}.");
    let owned = |suffix: Option<&str>| {
        suffix.is_some_and(|id| id.len() == 32 && Uuid::parse_str(id).is_ok())
    };
    let result = (|| {
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let staging = owned(name.strip_prefix(".staging-"));
            let selection = owned(name.strip_prefix(&selection_temp_prefix));
            if !staging && !selection {
                continue;
            }
            let path = entry.path();
            let result = fs::symlink_metadata(&path).and_then(|metadata| {
                if jchtools_file_core::fsutil::is_link(&metadata) {
                    return Ok(());
                }
                if staging && metadata.is_dir() {
                    fs::remove_dir_all(&path)
                } else if selection && metadata.is_file() {
                    fs::remove_file(&path)
                } else {
                    Ok(())
                }
            });
            if let Err(error) = result {
                tracing::warn!(event = "runtime_staging_cleanup_failed", %name, error_type = ?error.kind(), "运行资产暂存仍保留，留待下次重试");
            }
        }
        Ok::<_, std::io::Error>(())
    })();
    if let Err(error) = result {
        tracing::warn!(event = "runtime_staging_cleanup_failed", error_type = ?error.kind(), "无法枚举运行资产暂存目录");
    }
}

fn initialize_staged(
    manifest: &AssetManifest,
    cancel: &AtomicBool,
    progress: &mut impl FnMut(String),
    staging: &Path,
    root: &Path,
) -> Result<(), String> {
    let started = std::time::Instant::now();
    let mut stage = "runtime_directory";
    let result = (|| {
        ensure_not_cancelled(cancel)?;
        // 已下载组件缺失时如实报告；转 Markdown 初始化不自动补装功能组件。
        let runtime = runtime_dir()?;
        stage = "runtime_validate";
        validate_runtime_dir(&runtime)?;
        let notice_stage = staging.join("licenses");
        stage = "notice_create";
        fs::create_dir_all(&notice_stage)
            .map_err(|error| format!("创建许可证目录失败：{error}"))?;
        stage = "notice_write";
        write_notice(&notice_stage.join("THIRD_PARTY_NOTICES.md"), manifest)?;
        // T-05：校验或 notice 写入期间的取消必须在最终落位前生效。
        ensure_not_cancelled(cancel)?;
        stage = "notice_install";
        atomic_replace_dir(&notice_stage, &root.join("licenses"))?;
        // XB-10：Xberg 功能组件由设置页独立下载，本阶段只检查已有目录并生成 notice。
        progress("转 Markdown 组件初始化完成".to_string());
        Ok(())
    })();
    match &result {
        Ok(()) => tracing::debug!(
            event = "runtime_assets_staged_completed",
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            result = "validated_notice_installed",
            "转 Markdown 运行目录校验与许可证落位完成"
        ),
        Err(_) if cancel.load(std::sync::atomic::Ordering::Acquire) => tracing::info!(
            component = "runtime_assets",
            event = "runtime_assets_staged_cancelled",
            stage,
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "转 Markdown 运行目录校验与许可证落位已取消"
        ),
        Err(_) => tracing::error!(
            event = "runtime_assets_staged_failed",
            stage,
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "转 Markdown 运行目录校验或许可证落位失败"
        ),
    }
    result
}
