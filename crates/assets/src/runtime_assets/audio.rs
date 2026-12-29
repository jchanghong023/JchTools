use crate::asset_util::{
    ensure_not_cancelled, publish_new_file, valid_component_tag, validate_relative_path,
    verify_file_inner, verify_file_with_cancel, AssetDownloader, VerificationError,
};
use jchtools_file_core::{fsutil::snapshot, hash_cache::identity_is_degenerate};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{atomic::AtomicBool, Arc};

use uuid::Uuid;

use super::manifest::AssetFile;
use super::runtime::{configured_runtime_dir, runtime_dir};

pub(super) const XBERG_RELEASE_RECEIPT: &str = "jchtools-xberg-release.json";
pub(super) const XBERG_LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/jchanghong023/xberg/releases/latest";
pub(super) const XBERG_TARGET: &str = "x86_64-pc-windows-msvc";
pub(super) const XBERG_COMPONENT_MANIFEST: &str = "xberg-components-x86_64-pc-windows-msvc.json";
pub(super) const XBERG_ARCHIVE_PREFIX: &str = "xberg-cli-x86_64-pc-windows-msvc";
pub(super) const AUDIO_ARCHIVE: &str = "xberg-audio-assets-x86_64-pc-windows-msvc.zip";
static OPTIONAL_INSTALL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 生产下载器：只访问清单固定地址（T-21），HTTP 原语复用截图 OCR 侧的
/// 流式下载器（P-03 联网边界测试限制 `ureq` 只出现在两个资产模块内）。
pub(super) type DownloadAsset<'a> =
    dyn FnMut(&str, &Path, u64, &str, &AtomicBool, &mut dyn FnMut(String)) -> Result<(), String>
        + 'a;

struct NetworkDownloader<'a>(&'a mut DownloadAsset<'a>);

impl AssetDownloader for NetworkDownloader<'_> {
    fn download(
        &mut self,
        url: &str,
        destination: &Path,
        expected_size: u64,
        expected_sha256: &str,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(String),
    ) -> Result<(), String> {
        (self.0)(
            url,
            destination,
            expected_size,
            expected_sha256,
            cancel,
            progress,
        )
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct ReleaseAsset {
    pub(super) archive: String,
    pub(super) url: String,
    pub(super) size_bytes: u64,
    pub(super) sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct FeatureComponent {
    pub(super) id: String,
    pub(super) archive: String,
    pub(super) requires: Vec<String>,
    pub(super) size_bytes: u64,
    pub(super) sha256: String,
    pub(super) members: Vec<AssetFile>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct AudioAsset {
    #[serde(flatten)]
    pub(super) component: FeatureComponent,
    pub(super) url: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct ComponentReceipt {
    pub(super) owner: String,
    pub(super) tag: String,
    pub(super) source: String,
    pub(super) manifest: ReleaseAsset,
    pub(super) components: Vec<FeatureComponent>,
    pub(super) audio_assets: AudioAsset,
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) fn optional_audio_path(path: &str) -> bool {
    path.starts_with("ffmpeg/")
        || path.starts_with("models/vad/")
        || path.strip_prefix("models/").is_some_and(|tail| {
            tail.split_once('/')
                .is_some_and(|(directory, _)| directory.starts_with("sense_voice_"))
        })
        || path.starts_with("samples/")
}

fn validate_member(member: &AssetFile) -> Result<(), String> {
    validate_relative_path(&member.path)?;
    // Windows 路径别名、ADS、大小写冲突不能借用音频清单覆盖基础成员。
    if member.path.contains('\\')
        || !valid_digest(&member.sha256)
        || member.path.split('/').any(|part| {
            let stem = part.split('.').next().unwrap_or("").to_ascii_uppercase();
            part.ends_with(['.', ' '])
                || part.chars().any(|c| c < ' ' || "<>\"|?*".contains(c))
                || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                || (stem.len() == 4
                    && (stem.starts_with("COM") || stem.starts_with("LPT"))
                    && matches!(stem.as_bytes()[3], b'1'..=b'9'))
        })
    {
        return Err(format!("Xberg 收据成员路径或摘要无效：{}", member.path));
    }
    Ok(())
}

fn load_receipt(root: &Path) -> Result<ComponentReceipt, String> {
    let bytes = fs::read(root.join(XBERG_RELEASE_RECEIPT))
        .map_err(|error| format!("无法读取随包 Xberg 发布收据，请修复安装包：{error}"))?;
    let receipt: ComponentReceipt = serde_json::from_slice(&bytes)
        .map_err(|error| format!("随包 Xberg 发布收据无效：{error}"))?;
    let release_url = |archive: &str| {
        format!(
            "https://github.com/jchanghong023/xberg/releases/download/{}/{archive}",
            receipt.tag
        )
    };
    if receipt.owner != "JchTools-bundled-xberg-v1"
        || receipt.source != XBERG_LATEST_RELEASE_URL
        || !valid_component_tag(&receipt.tag)
        || receipt.manifest.archive != XBERG_COMPONENT_MANIFEST
        || receipt.manifest.url != release_url(XBERG_COMPONENT_MANIFEST)
        || receipt.manifest.size_bytes == 0
        || !valid_digest(&receipt.manifest.sha256)
        || receipt.components.len() != 2
    {
        return Err("随包 Xberg 发布收据来源、版本或基础组件无效".into());
    }
    let mut ids = BTreeSet::new();
    let mut base_paths: BTreeMap<String, &AssetFile> = BTreeMap::new();
    for component in &receipt.components {
        if !matches!(component.id.as_str(), "document" | "snapshot")
            || !ids.insert(component.id.as_str())
            || !component.requires.is_empty()
            || component.archive != format!("xberg-{}-{XBERG_TARGET}.zip", component.id)
            || component.size_bytes == 0
            || !valid_digest(&component.sha256)
            || component.members.is_empty()
        {
            return Err("随包 Xberg 基础组件记录无效".into());
        }
        let mut own_paths = BTreeSet::new();
        for member in &component.members {
            validate_member(member)?;
            let key = member.path.to_ascii_lowercase();
            if optional_audio_path(&key)
                || key == XBERG_RELEASE_RECEIPT
                || !own_paths.insert(key.clone())
                || base_paths
                    .get(&key)
                    .is_some_and(|previous| *previous != member)
            {
                return Err("随包 Xberg 基础成员冲突或混入可选音频资产".into());
            }
            base_paths.insert(key, member);
        }
    }
    let audio = &receipt.audio_assets.component;
    if audio.id != "audio-assets"
        || audio.archive != AUDIO_ARCHIVE
        || receipt.audio_assets.url != release_url(AUDIO_ARCHIVE)
        || !audio.requires.is_empty()
        || audio.size_bytes == 0
        || !valid_digest(&audio.sha256)
        || audio.members.is_empty()
    {
        return Err("随包 Xberg 音频收据与锁定发布资产不一致".into());
    }
    let mut audio_paths = BTreeSet::new();
    for member in &audio.members {
        validate_member(member)?;
        let key = member.path.to_ascii_lowercase();
        if !optional_audio_path(&member.path)
            || base_paths.contains_key(&key)
            || !audio_paths.insert(key)
        {
            return Err("音频收据包含基础文件、未知目录或重复成员，拒绝安装".into());
        }
    }
    Ok(receipt)
}

fn safe_member_path(root: &Path, relative: &str) -> Result<PathBuf, String> {
    validate_relative_path(relative)?;
    let mut current = root.to_path_buf();
    for segment in std::iter::once(None).chain(relative.split('/').map(Some)) {
        if let Some(segment) = segment {
            current.push(segment);
        }
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                let mut linked = metadata.file_type().is_symlink();
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    linked |= metadata.file_attributes() & 0x400 != 0;
                }
                if linked {
                    return Err("音频资产路径包含符号链接或重解析点，拒绝安装".into());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("检查音频资产路径失败：{error}")),
        }
    }
    Ok(current)
}

fn verify_member(root: &Path, member: &AssetFile, cancel: &AtomicBool) -> Result<(), String> {
    verify_file_with_cancel(
        &safe_member_path(root, &member.path)?,
        member.size_bytes,
        &member.sha256,
        cancel,
    )
}

fn migration_member_matches(
    root: &Path,
    member: &AssetFile,
    cancel: &AtomicBool,
    source: bool,
) -> Result<bool, String> {
    let check = || {
        let path = safe_member_path(root, &member.path)?;
        match verify_file_inner(&path, member.size_bytes, &member.sha256, Some(cancel)) {
            Ok(()) => Ok(true),
            Err(VerificationError::Metadata(error))
                if error.kind() == std::io::ErrorKind::NotFound =>
            {
                Ok(false)
            }
            Err(VerificationError::Mismatch(_)) => Ok(false),
            Err(VerificationError::NonFile) if !source => Err("音频目标被非普通文件占用".into()),
            Err(error) => Err(error.to_string()),
        }
    };
    check().map_err(|error: String| format!("无法核对音频成员 {}：{error}", member.path))
}

pub(super) fn verify_component(
    root: &Path,
    component: &FeatureComponent,
    cancel: &AtomicBool,
) -> Result<(), String> {
    for member in &component.members {
        ensure_not_cancelled(cancel)?;
        verify_member(root, member, cancel)?;
    }
    Ok(())
}

fn collect_files(root: &Path, paths: &mut BTreeSet<String>, relative: &Path) -> Result<(), String> {
    for entry in
        fs::read_dir(root.join(relative)).map_err(|error| format!("读取解包目录失败：{error}"))?
    {
        let entry = entry.map_err(|error| format!("读取解包成员失败：{error}"))?;
        let path = relative.join(entry.file_name());
        let kind = entry
            .file_type()
            .map_err(|error| format!("读取解包成员类型失败：{error}"))?;
        if kind.is_dir() {
            collect_files(root, paths, &path)?;
        } else if kind.is_file() {
            paths.insert(
                path.to_str()
                    .ok_or("组件路径无法编码为 Unicode")?
                    .replace('\\', "/"),
            );
        } else {
            return Err("组件归档包含非普通文件".into());
        }
    }
    Ok(())
}

/// 只在用户主动操作时下载当前生效引擎锁定的音频附加包，不查询最新发布。
pub fn download_audio_runtime(
    cancel: &Arc<AtomicBool>,
    progress: impl FnMut(String),
) -> Result<PathBuf, String> {
    #[cfg(not(test))]
    let _work = jchtools_foundation::xberg_settings::runtime_work_lease()?;
    download_audio_with_transport(
        cancel,
        progress,
        &mut |url, target, size, digest, _, progress| {
            crate::snap_ocr_assets::download_github_release_asset(
                url, target, size, digest, cancel, progress,
            )
        },
    )
}

pub(super) fn download_audio_with_transport<'a>(
    cancel: &AtomicBool,
    progress: impl FnMut(String),
    download: &'a mut DownloadAsset<'a>,
) -> Result<PathBuf, String> {
    download_audio_runtime_with(cancel, progress, &mut NetworkDownloader(download))
}

/// 注入真实资产供给器；来源、归档、成员与落位仍经过完整生产校验。
#[cfg(test)]
pub fn download_audio_runtime_with_downloader(
    cancel: &AtomicBool,
    progress: impl FnMut(String),
    downloader: &mut dyn AssetDownloader,
) -> Result<PathBuf, String> {
    download_audio_runtime_with(cancel, progress, downloader)
}

fn download_audio_runtime_with(
    cancel: &AtomicBool,
    progress: impl FnMut(String),
    downloader: &mut dyn AssetDownloader,
) -> Result<PathBuf, String> {
    download_audio_runtime_with_cleanup(cancel, progress, downloader, |path| {
        fs::remove_dir_all(path)
    })
}

pub(super) fn download_audio_runtime_with_cleanup(
    cancel: &AtomicBool,
    mut progress: impl FnMut(String),
    downloader: &mut dyn AssetDownloader,
    remove_staging: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<PathBuf, String> {
    let _guard = OPTIONAL_INSTALL.lock().map_err(|_| "音频安装锁不可用")?;
    ensure_not_cancelled(cancel)?;
    let root = runtime_dir()?;
    let receipt = load_receipt(&root)?;
    let audio = &receipt.audio_assets.component;
    if verify_component(&root, audio, cancel).is_ok() {
        ensure_not_cancelled(cancel)?;
        progress(format!("已复用 {} 的完整音频资产，无需下载", receipt.tag));
        return Ok(root);
    }
    ensure_not_cancelled(cancel)?;
    with_audio_staging_with(&root, &mut progress, remove_staging, |staging, progress| {
        progress(format!("正在下载 {} 的可选音频资产…", receipt.tag));
        let archive = staging.path.join(AUDIO_ARCHIVE);
        downloader.download(
            &receipt.audio_assets.url,
            &archive,
            audio.size_bytes,
            &audio.sha256,
            cancel,
            progress,
        )?;
        verify_file_with_cancel(&archive, audio.size_bytes, &audio.sha256, cancel)?;
        let extracted = staging.path.join("extracted");
        fs::create_dir(&extracted).map_err(|error| format!("创建音频解包目录失败：{error}"))?;
        crate::asset_util::extract_zip_safely(&archive, &extracted, cancel)?;
        let mut actual = BTreeSet::new();
        collect_files(&extracted, &mut actual, Path::new(""))?;
        let expected = audio
            .members
            .iter()
            .map(|member| format!("{XBERG_ARCHIVE_PREFIX}/{}", member.path))
            .collect::<BTreeSet<_>>();
        if actual != expected {
            return Err("音频归档成员与锁定收据不一致，拒绝安装".into());
        }
        let source = extracted.join(XBERG_ARCHIVE_PREFIX);
        verify_component(&source, audio, cancel)?;
        install_audio_members(&root, &source, &audio.members, staging, cancel, || {
            // 同根补入资产不切换来源、不重启正在执行的唯一 worker。
            ensure_not_cancelled(cancel)
        })?;
        progress("可选音频资产已安装，现有文档与截图任务不受影响".into());
        Ok(root.clone())
    })
}

// 清理决策属于本次事务，不依赖磁盘上的恢复提示文件是否可写、可读。
pub(super) struct AudioStaging<'a> {
    path: &'a Path,
    retain: bool,
}

impl<'a> AudioStaging<'a> {
    pub(super) fn new(path: &'a Path) -> Self {
        Self {
            path,
            retain: false,
        }
    }
}

pub(super) fn with_audio_staging<T>(
    root: &Path,
    progress: &mut impl FnMut(String),
    operation: impl FnOnce(&mut AudioStaging<'_>, &mut dyn FnMut(String)) -> Result<T, String>,
) -> Result<T, String> {
    with_audio_staging_with(root, progress, |path| fs::remove_dir_all(path), operation)
}

fn with_audio_staging_with<T>(
    root: &Path,
    progress: &mut impl FnMut(String),
    remove_staging: impl FnOnce(&Path) -> std::io::Result<()>,
    operation: impl FnOnce(&mut AudioStaging<'_>, &mut dyn FnMut(String)) -> Result<T, String>,
) -> Result<T, String> {
    let staging = root.join(format!(".audio-staging-{}", Uuid::new_v4()));
    fs::create_dir(&staging).map_err(|error| format!("创建音频暂存目录失败：{error}"))?;
    let mut transaction = AudioStaging::new(&staging);
    let result = operation(&mut transaction, progress);
    if !transaction.retain {
        if let Err(error) = remove_staging(&staging) {
            tracing::warn!(event = "audio_staging_cleanup_failed", error_kind = ?error.kind(), "音频暂存目录清理失败");
            progress(format!("警告：音频暂存目录清理失败：{error}"));
        }
    }
    result
}

/// 成员事务只写附加包路径；有效现有成员原位复用，失败恢复原有无效成员。
pub(super) fn install_audio_members(
    root: &Path,
    source: &Path,
    members: &[AssetFile],
    staging: &mut AudioStaging<'_>,
    cancel: &AtomicBool,
    commit: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let mut installed = Vec::new();
    let mut backups = Vec::new();
    let mut directories = Vec::new();
    let result = (|| {
        for (index, member) in members.iter().enumerate() {
            ensure_not_cancelled(cancel)?;
            if !optional_audio_path(&member.path) {
                return Err("拒绝通过音频安装覆盖基础文件".into());
            }
            if verify_member(root, member, cancel).is_ok() {
                continue;
            }
            ensure_not_cancelled(cancel)?;
            // 下载解包和离线迁移均已核对来源；发布前只需独立核对实际暂存副本。
            let target = safe_member_path(root, &member.path)?;
            let parent = target.parent().ok_or("音频成员缺少父目录")?;
            let mut missing = Vec::new();
            let mut cursor = parent;
            while !cursor.exists() {
                missing.push(cursor.to_path_buf());
                cursor = cursor.parent().ok_or("音频目录缺少父目录")?;
            }
            for directory in missing.into_iter().rev() {
                fs::create_dir(&directory)
                    .map_err(|error| format!("创建音频成员目录失败：{error}"))?;
                directories.push(directory);
            }
            let prepared = staging.path.join(format!("member-{index}"));
            fs::copy(safe_member_path(source, &member.path)?, &prepared)
                .map_err(|error| format!("暂存音频成员失败：{error}"))?;
            // Windows FlushFileBuffers 需要写权限；仅打开本次自有暂存文件。
            File::options()
                .write(true)
                .open(&prepared)
                .and_then(|file| file.sync_all())
                .map_err(|error| format!("同步音频暂存成员失败：{error}"))?;
            verify_file_with_cancel(&prepared, member.size_bytes, &member.sha256, cancel)?;
            let identity = snapshot(&prepared)
                .map_err(|error| format!("读取音频暂存成员身份失败：{error}"))?
                .identity;
            ensure_not_cancelled(cancel)?;
            safe_member_path(root, &member.path)?;
            if target.exists() {
                if !target.is_file() {
                    return Err("音频目标被非普通文件占用".into());
                }
                let backup = staging.path.join(format!("backup-{index}"));
                fs::rename(&target, &backup)
                    .map_err(|error| format!("备份已有音频成员失败：{error}"))?;
                backups.push((target.clone(), backup));
            }
            // 同卷以 create-new 语义发布，绝不覆盖并发出现的文件。
            publish_new_file(&prepared, &target)
                .map_err(|error| format!("安装音频成员失败：{error}"))?;
            installed.push((member, identity));
        }
        ensure_not_cancelled(cancel)?;
        commit()
    })();
    if let Err(error) = result {
        let mut recovery = Vec::new();
        for (member, identity) in installed.iter().rev() {
            if let Err(error) = remove_installed_member(root, member, identity) {
                recovery.push(format!("未删除音频成员 {}：{error}", member.path));
            }
        }
        for (target, backup) in backups.iter().rev() {
            if let Err(error) = publish_new_file(backup, target) {
                recovery.push(format!("恢复原音频成员 {} 失败：{error}", target.display()));
            }
        }
        for directory in directories.iter().rev() {
            let _ = fs::remove_dir(directory);
        }
        if !recovery.is_empty() {
            staging.retain = true;
            if let Err(marker_error) = File::create_new(staging.path.join("recovery-required")) {
                recovery.push(format!("恢复标记写入失败：{marker_error}"));
            }
            let reason = recovery.join("；");
            tracing::warn!(event = "audio_rollback_incomplete", staging = %staging.path.display(), %reason, "音频回滚未完成，保留暂存目录");
            return Err(format!(
                "{error}；{reason}；原文件备份保留于 {}",
                staging.path.display()
            ));
        }
        return Err(error);
    }
    Ok(())
}

// 只撤销本轮发布且内容未变的文件。即使安装因取消中断，回滚也必须完成核验。
fn remove_installed_member(root: &Path, member: &AssetFile, identity: &str) -> Result<(), String> {
    let path = safe_member_path(root, &member.path)?;
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_SHARE_READ};
        // 核验期间禁止改写和替换，最后按同一把句柄删除，不再按路径删除。
        File::options()
            .access_mode(DELETE)
            .share_mode(FILE_SHARE_READ)
            .open(&path)
            .map_err(|error| format!("锁定回滚目标失败：{error}"))?
    };
    if identity_is_degenerate(identity)
        || snapshot(&path).map_err(|error| error.to_string())?.identity != identity
    {
        return Err("无法确认文件属于本轮安装".into());
    }
    verify_file_inner(&path, member.size_bytes, &member.sha256, None)
        .map_err(|error| error.to_string())?;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Storage::FileSystem::{
            FileDispositionInfo, SetFileInformationByHandle, FILE_DISPOSITION_INFO,
        };
        let disposition = FILE_DISPOSITION_INFO {
            DeleteFile: true.into(),
        };
        // SAFETY: 句柄在调用期间有效且具有删除权限；参数类型和长度对应 FileDispositionInfo。
        let result = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileDispositionInfo,
                (&raw const disposition).cast(),
                std::mem::size_of_val(&disposition) as u32,
            )
        };
        if result == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    fs::remove_file(path).map_err(|error| error.to_string())
}

/// 离线迁移兼容音频成员后，交由 broker 在空闲边界提交唯一随包运行目录。
/// 迁移失败保留并返回旧生效目录，不把已就绪媒体静默变为不可用。
pub fn migrate_bundled_runtime(
    cancel: &AtomicBool,
    progress: impl FnMut(String),
) -> Result<PathBuf, String> {
    migrate_bundled_runtime_with_activation(cancel, progress, |root, preserve_media| {
        jchtools_xberg::xberg_runtime::activate_bundled_runtime(root, preserve_media)
    })
}

pub(super) fn migrate_bundled_runtime_with_activation(
    cancel: &AtomicBool,
    mut progress: impl FnMut(String),
    mut activate: impl FnMut(&Path, bool) -> Result<(), String>,
) -> Result<PathBuf, String> {
    let _guard = OPTIONAL_INSTALL.lock().map_err(|_| "音频迁移锁不可用")?;
    let selection = super::runtime::selection_for_migration()?;
    let previous = selection.active;
    let source = selection.configured.as_deref().filter(|path| path.is_absolute());
    let use_retained = source.is_some() && source != previous.as_deref();
    if let Some(warning) = selection.warning {
        progress(warning);
        if !use_retained {
            return previous.ok_or_else(|| "旧配置未保存，且没有可继续使用的运行目录".into());
        }
    }
    let old_media_ready = previous
        .as_ref()
        .is_some_and(|old| jchtools_xberg::xberg_runtime::validate_assets(old, "media").is_ok());
    let attempt = (|| -> Result<MigrationOutcome, String> {
        ensure_not_cancelled(cancel)?;
        let bundled =
            super::runtime::bundled_runtime_dir()?.ok_or("未找到随包 Xberg 目录，请修复安装包")?;
        let bundled =
            fs::canonicalize(&bundled).map_err(|error| format!("解析随包运行目录失败：{error}"))?;
        let receipt = load_receipt(&bundled)?;
        jchtools_xberg::xberg_runtime::validate_assets(&bundled, "document")?;
        jchtools_xberg::xberg_runtime::validate_assets(&bundled, "snapshot")?;
        if previous.as_ref() == Some(&bundled) && !use_retained {
            ensure_not_cancelled(cancel)?;
            activate(&bundled, old_media_ready)?;
            return Ok(MigrationOutcome::Committed(bundled));
        }
        with_audio_staging(&bundled, &mut progress, |staging, progress| {
            Ok(migrate_audio_into_bundled(
                &bundled,
                source,
                old_media_ready && !use_retained,
                &receipt,
                staging,
                cancel,
                progress,
                &mut activate,
            ))
        })
    })();
    match attempt {
        Ok(MigrationOutcome::Committed(root)) => Ok(root),
        Ok(MigrationOutcome::Uncertain(error)) => {
            tracing::warn!(
                event = "bundled_runtime_migration_deferred",
                cancelled = cancel.load(std::sync::atomic::Ordering::Acquire),
                "随包运行目录迁移未获确认，保留既有文件与来源记录"
            );
            progress(error.clone());
            Err(error)
        }
        Ok(MigrationOutcome::Deferred(error)) | Err(error) => {
            tracing::warn!(
                event = "bundled_runtime_migration_deferred",
                cancelled = cancel.load(std::sync::atomic::Ordering::Acquire),
                "随包运行目录迁移未获确认，保留既有文件与来源记录"
            );
            if let Some(previous) = previous.filter(|_| !use_retained) {
                progress(format!("随包迁移未提交，继续使用原运行目录：{error}"));
                Ok(previous)
            } else {
                Err(error)
            }
        }
    }
}

/// 随包音频迁移的结果去向：外层据此分流收尾，不再依赖跨闭包的 uncertain
/// 状态位。Uncertain 与 Deferred 的差异在于 Uncertain 不能回退旧目录——
/// 来源提交状态不可确认时必须如实返回错误。
enum MigrationOutcome {
    /// 迁移已提交：随包目录已成为生效来源。
    Committed(PathBuf),
    /// 来源已提交但代理确认失败：目标音频资产已保留，如实返回错误。
    Uncertain(String),
    /// 迁移未提交：保留既有来源（旧目录可回退）。
    Deferred(String),
}

/// 把旧来源中与目标发布兼容、随包目录缺失的音频成员离线迁入 staging 所在的
/// 随包目录，并在成员事务的 commit 回调内激活新来源；激活确认丢失时以
/// [`MigrationOutcome::Uncertain`] 承载，不删除可能已生效的目标媒体。
#[allow(clippy::too_many_arguments)]
fn migrate_audio_into_bundled(
    bundled: &Path,
    previous: Option<&Path>,
    old_media_ready: bool,
    receipt: &ComponentReceipt,
    staging: &mut AudioStaging<'_>,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
    activate: &mut dyn FnMut(&Path, bool) -> Result<(), String>,
) -> MigrationOutcome {
    let mut uncertain = None;
    let attempt = (|| -> Result<MigrationOutcome, String> {
        let mut compatible = Vec::new();
        for member in &receipt.audio_assets.component.members {
            ensure_not_cancelled(cancel)?;
            if migration_member_matches(bundled, member, cancel, false)? {
                continue;
            }
            ensure_not_cancelled(cancel)?;
            if let Some(old) = previous {
                if migration_member_matches(old, member, cancel, true)? {
                    compatible.push(member.clone());
                    continue;
                }
            }
            ensure_not_cancelled(cancel)?;
            if old_media_ready {
                return Err(format!(
                    "旧目录音频已就绪，但成员与目标发布不兼容：{}；保留旧来源",
                    member.path
                ));
            }
        }
        let source = previous.unwrap_or(bundled);
        progress(format!(
            "离线迁移 {} 项目标发布兼容的音频成员",
            compatible.len()
        ));
        install_audio_members(bundled, source, &compatible, staging, cancel, || {
            ensure_not_cancelled(cancel)?;
            if old_media_ready {
                jchtools_xberg::xberg_runtime::validate_assets(bundled, "media")?;
            }
            match activate(bundled, old_media_ready) {
                Ok(()) => Ok(()),
                Err(error) => {
                    match configured_runtime_dir() {
                        Ok(Some(active)) if active == bundled => {
                            tracing::warn!(
                                event = "bundled_runtime_commit_reply_lost",
                                "来源已提交但代理确认失败，保留目标音频资产"
                            );
                            Ok(())
                        }
                        Ok(_) => Err(error),
                        Err(read_error) => {
                            // IPC 确认丢失且配置暂不可读时不能删除可能已生效的媒体文件。
                            uncertain = Some(format!(
                                "来源提交状态暂不可确认，已保留目标音频资产：{error}；{read_error}"
                            ));
                            Ok(())
                        }
                    }
                }
            }
        })?;
        if let Some(error) = uncertain {
            return Ok(MigrationOutcome::Uncertain(error));
        }
        Ok(MigrationOutcome::Committed(bundled.to_path_buf()))
    })();
    match attempt {
        Ok(outcome) => outcome,
        Err(error) => MigrationOutcome::Deferred(error),
    }
}
