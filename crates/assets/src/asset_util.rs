//! 可选资产层共享的底层工具：路径安全校验、SHA-256 校验、原子落位、
//! zip 安全解包与 Xberg 推理组件包安装核心。
//!
//! 实现按本目录下的私有子模块组织：`verify`（SHA-256 摘要与文件校验）、
//! `atomic`（原子落位）、`zip_extract`（zip 安全解包）、`inference`（推理
//! 组件包安装核心）；本文件保留两个资产模块共用的初始化骨架与路径/根目录
//! 助手，并统一 re-export 全部对外条目，`crate::asset_util::X` 与外部
//! `jchtools_assets::asset_util::X` 引用路径保持不变。
//!
//! 共享运行资产（`runtime_assets`）与截图宿主资产（`snap_ocr_assets`）各自维护
//! 清单与就绪口径，但路径安全、校验与原子落位语义必须同源（XB-09/XB-10）；
//! 标准截图的嵌入/共享资产默认只校验，构建环境增补的非内置条目仍按清单补缺
//! 安装；共享落位/校验实现也服务于转 Markdown 的许可 notice 与主动音频可选
//! 资产安装。HTTP 下载原语（`ureq`）按 P-03 执法测试的文件白名单留在
//! `snap_ocr_assets`，本模块保持离线。

mod atomic;
mod inference;
mod verify;
mod zip_extract;

pub use atomic::atomic_replace_dir;
pub(crate) use atomic::{atomic_replace_file, publish_new_file};
#[cfg(test)]
pub(crate) use atomic::restore_backup;
#[cfg(test)]
pub use inference::{inference_ready, install_inference_pack, resolve_component_with_tag};

pub use inference::{AssetDownloader, InferenceManifest, InferenceMember};
pub(crate) use verify::{verify_file, verify_file_inner, VerificationError};
pub use verify::{sha256_file_inner, verify_file_with_cancel};
pub use zip_extract::extract_zip_safely;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// 组件在位校验（存在性，不做摘要）：清单声明的成员在组件目录内逐个存在，
/// 缺失时报「推理组件不完整」并指明首个缺失成员与组件目录（截图 OCR 与
/// 转 Markdown 共用同一口径与文案）。`required` 由调用方以组件目录为前缀
/// 拼接，错误文案里的相对路径分隔符因此与各调用方的 join 链保持一致。
pub fn require_component_members(component: &Path, required: &[PathBuf]) -> Result<(), String> {
    for path in required {
        if !path.is_file() {
            let relative = path.strip_prefix(component).unwrap_or(path);
            return Err(format!(
                "推理组件不完整：缺少 {}（组件目录 {}）",
                relative.display(),
                component.display()
            ));
        }
    }
    Ok(())
}

/// 资产根目录的固定回退链（不含各功能的测试覆盖变量）：用户状态目录 →
/// LOCALAPPDATA\JchTools → 系统临时目录；截图 OCR 与转 Markdown 两个资产
/// 模块共用，保证回退口径只有一处实现。
pub fn state_dir_asset_root(data_directory: &str) -> PathBuf {
    state_asset_root(
        data_directory,
        jchtools_file_core::config::state_dir().ok(),
        || jchtools_foundation::logging::environment_var("LOCALAPPDATA"),
        std::env::temp_dir,
    )
}

fn state_asset_root(
    data_directory: &str,
    state: Option<PathBuf>,
    local_app_data: impl FnOnce() -> Option<std::ffi::OsString>,
    temp_dir: impl FnOnce() -> PathBuf,
) -> PathBuf {
    if let Some(path) = state {
        return path.join(data_directory);
    }
    if let Some(local_app_data) = local_app_data() {
        return PathBuf::from(local_app_data)
            .join("JchTools")
            .join(data_directory);
    }
    temp_dir().join("JchTools").join(data_directory)
}

/// 推理组件包 tag 合法性：非空且不含路径分隔符、`..` 与冒号（防止落位到
/// 组件目录之外）。两侧清单校验共用同一谓词。
pub fn valid_component_tag(tag: &str) -> bool {
    !tag.is_empty()
        && !tag.contains('/')
        && !tag.contains('\\')
        && !tag.contains("..")
        && !tag.contains(':')
}

pub fn validate_relative_path(path: &str) -> Result<(), String> {
    let path = path.replace('\\', "/");
    let candidate = Path::new(&path);
    if path.is_empty()
        || candidate.is_absolute()
        || path.starts_with('/')
        || path.contains('\0')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        || path.contains(':')
    {
        return Err(format!("资产路径不安全：{path}"));
    }
    Ok(())
}

/// 停止信号可能来自关窗或其他进程，阻塞中的工作无法自行轮询。
/// 工作结束即唤醒并回收监视线程，避免影响下一次任务。
pub(crate) fn with_interrupt<T>(
    name: &'static str,
    should_stop: impl Fn() -> bool + Send,
    interrupt: impl FnOnce() + Send,
    run: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    std::thread::scope(|scope| {
        let (done, finished) = std::sync::mpsc::channel::<()>();
        let span = tracing::Span::current();
        std::thread::Builder::new().name(name.into()).spawn_scoped(scope, move || {
            let _entered = span.enter();
            while finished.recv_timeout(std::time::Duration::from_millis(100))
                == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            {
                if should_stop() {
                    interrupt();
                    break;
                }
            }
        }).map_err(|error| format!("无法启动取消监视：{error}"))?;
        let result = run();
        drop(done);
        result
    })
}

pub fn ensure_not_cancelled(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        Err("用户已取消初始化".to_string())
    } else {
        Ok(())
    }
}

// ── 两资产模块共享的初始化骨架 ─────────────────────────────────────────
// runtime_assets 与 snap_ocr_assets 对同一安装语义（组件解析、staging 收尾、
// 残留兜底、成员校验）此前各留一份相同实现，仅靠注释约定同步；收敛到本模块
// 后一处修改即可同时生效（XB-09/XB-16 同口径），模块只保留各自的清单与文案。

/// 组件目录解析：只取应用 SQLite 保存的共享 Xberg 目录（XB-18/XB-19），
/// 即设置页保存的目录或产品内下载后保存的目录（2026-10-04 用户指示删除
/// `JCHTOOLS_XBERG_INFERENCE_DIR` 环境变量覆盖）。两个功能必须用同一规则
/// 解析同一安装，不允许出现第二套目录口径。
pub fn resolve_xberg_component() -> Result<PathBuf, String> {
    jchtools_foundation::xberg_settings::required()
}

/// 就绪检查的推理组件成员检查：只检查请求场景需要的成员是否在场（XB-16
/// 场景隔离，归属规则见 `xberg_runtime::asset_for_scenario`），逐成员做
/// 存在性检查（XB-09 2026-10-02 修订：运行时不比对大小与 SHA-256，用户
/// 可自行替换引擎文件；成员缺失仍明确报错），错误统一带成员相对路径。
pub fn require_inference_members_for_scenario(
    component: &Path,
    scenario: &str,
    members: &[InferenceMember],
) -> Result<(), String> {
    for member in members {
        if jchtools_xberg::xberg_runtime::asset_for_scenario(&member.install_path, scenario)
            && !component.join(&member.install_path).is_file()
        {
            return Err(format!(
                "推理组件成员 {} 缺失（组件目录 {}）",
                member.install_path,
                component.display()
            ));
        }
    }
    Ok(())
}

/// 初始化收尾：删除本轮 staging 目录，主结果优先返回。
///
/// staging 清理是尽力而为（B-1）：关键变更已成功时清理失败只经 progress
/// 发出警告、维持 Ok（Windows 上防护软件短暂持有句柄曾把成功初始化误报为
/// 失败）；残留目录由下次 initialize 入口的 [`cleanup_stale_staging_dirs`]
/// 兜底收集。
pub fn finalize_staging(
    result: Result<(), String>,
    staging: &Path,
    progress: &mut dyn FnMut(String),
) -> Result<(), String> {
    if let Err(error) = fs::remove_dir_all(staging) {
        if result.is_ok() {
            tracing::warn!(
                component = "asset_util",
                event = "asset_staging_cleanup_failed",
                stage = "finalize_staging",
                error_type = ?error.kind(),
                error_code = ?error.raw_os_error(),
                "初始化完成后清理临时目录失败"
            );
            progress(format!("警告：清理初始化临时目录失败：{error}"));
        }
    }
    result
}

/// 各安装副本共用同一状态目录。整个清理与落位事务持有该目录的进程间锁。
pub(crate) fn take_initialization_lease(root: &Path) -> Result<fs::File, String> {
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

/// 兜底清理资产根下历史残留的 `.staging-*` 目录（B-2），单项失败跳过继续；
/// 各模块特有的残留（旧选择临时文件、expected-tag 标记）由调用方在本函数
/// 之后自行清扫。
///
/// 调用方必须从扫描至初始化结束持有资产根的进程间初始化锁。
/// `.staging-*` 前缀的非目录条目不是本流程产物，按设计跳过。
pub fn cleanup_stale_staging_dirs(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_staging = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(".staging-"));
        if is_staging && path.is_dir() {
            // 尽力而为：残留被防护软件短暂锁定时跳过，下次初始化再试。
            let _ = fs::remove_dir_all(&path);
        }
    }
}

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
mod tests {
    use super::{atomic_replace_dir, atomic_replace_file, restore_backup, verify_file_with_cancel};
    use std::fs;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn audio_publication_does_not_replace_an_existing_name() {
        let root = tempfile::tempdir().unwrap();
        let prepared = root.path().join("prepared");
        let target = root.path().join("target");
        fs::write(&prepared, b"verified").unwrap();
        fs::write(&target, b"concurrent writer").unwrap();
        assert!(super::publish_new_file(&prepared, &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"concurrent writer");
        assert_eq!(fs::read(&prepared).unwrap(), b"verified");

        fs::remove_file(&target).unwrap();
        super::publish_new_file(&prepared, &target).unwrap();
        assert_eq!(fs::read(target).unwrap(), b"verified");
    }

    #[test]
    fn restore_backup_reports_failure_and_preserves_backup() {
        let root = tempfile::tempdir().expect("创建测试目录");
        let backup = root.path().join("backup");
        let destination = root.path().join("destination");
        fs::write(&backup, b"old-content").expect("写入备份");
        fs::create_dir(&destination).expect("创建冲突目录");

        let error =
            restore_backup(&backup, &destination, "文件").expect_err("目标冲突时恢复必须报告失败");

        assert!(error.contains("恢复旧文件失败"));
        assert!(error.contains("旧文件仍保留在"));
        assert!(backup.exists(), "恢复失败时不得丢弃备份");
        assert!(destination.is_dir(), "冲突目标必须保持不变");
    }

    // 覆盖 XB-10 / T-06 / O-09：Windows 等价成员不能覆盖已解出的成员。
    #[test]
    fn zip_case_collision_preserves_first_member() {
        let root = tempfile::tempdir().expect("创建测试目录");
        let archive = root.path().join("assets.zip");
        let mut writer = zip::ZipWriter::new(fs::File::create(&archive).expect("创建压缩包"));
        for (name, bytes) in [("asset.bin", b"first".as_slice()), ("ASSET.BIN", b"second")] {
            writer
                .start_file(name, zip::write::SimpleFileOptions::default())
                .expect("创建压缩包成员");
            std::io::Write::write_all(&mut writer, bytes).expect("写入成员");
        }
        writer.finish().expect("完成压缩包");
        let extracted = root.path().join("extracted");
        fs::create_dir(&extracted).expect("创建解包目录");

        let result = super::extract_zip_safely(&archive, &extracted, &AtomicBool::new(false));

        assert!(result.is_err(), "Windows 同名成员必须拒绝而非覆盖");
        assert_eq!(fs::read(extracted.join("asset.bin")).unwrap(), b"first");
    }

    // 覆盖 XB-10 / T-06 / O-09：资产成员路径不能寻址 Windows 替代数据流。
    #[test]
    fn asset_path_rejects_alternate_data_stream() {
        for path in ["dir/file:stream", "file.bin:stream", "dir/file::$DATA"] {
            assert!(
                super::validate_relative_path(path).is_err(),
                "必须拒绝替代数据流路径：{path}"
            );
        }
        assert!(super::validate_relative_path("dir/file.bin").is_ok());
    }

    // 覆盖 XB-10 / T-06 / O-09：下载归档的成员同样不能写入替代数据流。
    #[test]
    fn zip_rejects_alternate_data_stream_member() {
        let root = tempfile::tempdir().expect("创建测试目录");
        let archive = root.path().join("assets.zip");
        let mut writer = zip::ZipWriter::new(fs::File::create(&archive).expect("创建压缩包"));
        writer
            .start_file("dir/file:stream", zip::write::SimpleFileOptions::default())
            .expect("创建压缩包成员");
        std::io::Write::write_all(&mut writer, b"stream").expect("写入成员");
        writer.finish().expect("完成压缩包");
        let extracted = root.path().join("extracted");
        fs::create_dir(&extracted).expect("创建解包目录");

        let result = super::extract_zip_safely(&archive, &extracted, &AtomicBool::new(false));

        assert!(result.is_err(), "压缩包替代数据流成员必须拒绝");
        assert!(!extracted.join("dir/file").exists(), "不能创建流的宿主文件");
    }

    #[test]
    fn verify_file_with_cancel_stops_before_hashing() {
        let root = tempfile::tempdir().expect("创建测试目录");
        let file = root.path().join("asset.bin");
        fs::write(&file, b"asset").expect("写入资产");
        let cancel = AtomicBool::new(true);

        let error = verify_file_with_cancel(&file, 5, &"00".repeat(32), &cancel)
            .expect_err("已取消的哈希校验必须立即停止");
        assert_eq!(error, "用户已取消初始化");
    }

    // 覆盖 B-1：原子就位成功后，旧备份清理失败不得把已成功的安装误报为失败。
    // 注入方式：旧目标本身是目录时，备份（改名后的目录）无法被 remove_file
    // 删除，稳定复现「两次关键 rename 均已成功、仅清理失败」。生产触发是
    // 防护软件/索引器短暂持有句柄（不可控），此处以确定性删除失败替代；
    // 勿用句柄方案：句柄需在改名前打开，而无共享删除的句柄会先阻塞第一次
    // rename，根本走不到清理分支。
    #[test]
    fn atomic_replace_file_cleanup_failure_still_succeeds() {
        let root = tempfile::tempdir().expect("创建测试目录");
        let destination = root.path().join("asset.bin");
        fs::create_dir(&destination).expect("旧目标预置为目录（使备份不可删除）");
        let staged = root.path().join("staged.bin");
        fs::write(&staged, b"new-asset").expect("写入新资产");

        atomic_replace_file(&staged, &destination)
            .expect("关键变更已就位时清理失败不得报失败（B-1）");

        assert_eq!(
            fs::read(&destination).expect("新资产必须已就位"),
            b"new-asset",
            "destination 必须是新资产内容"
        );
    }

    #[test]
    fn atomic_replace_dir_installs_fresh_and_replaces_existing() {
        let root = tempfile::tempdir().expect("创建测试目录");
        let staged = root.path().join("staged");
        fs::create_dir_all(&staged).expect("创建暂存目录");
        fs::write(staged.join("new.txt"), b"new").expect("写入新资产");
        let destination = root.path().join("dest");
        atomic_replace_dir(&staged, &destination).expect("首次落位应成功");
        assert_eq!(fs::read(destination.join("new.txt")).unwrap(), b"new");
        assert!(!staged.exists(), "暂存目录应被移走");

        let staged2 = root.path().join("staged2");
        fs::create_dir_all(&staged2).expect("创建第二暂存目录");
        fs::write(staged2.join("new.txt"), b"newer").expect("写入新资产");
        atomic_replace_dir(&staged2, &destination).expect("覆盖落位应成功");
        assert_eq!(fs::read(destination.join("new.txt")).unwrap(), b"newer");
    }

    #[test]
    fn atomic_replace_missing_staged_preserves_existing_file_and_dir() {
        let root = tempfile::tempdir().expect("创建测试目录");
        // 文件：暂存缺失时第二段 rename 失败，旧文件经备份恢复原样。
        let destination_file = root.path().join("asset.bin");
        fs::write(&destination_file, b"old-file").expect("预置旧文件");
        let error = atomic_replace_file(&root.path().join("missing.bin"), &destination_file)
            .expect_err("暂存缺失必须失败");
        assert!(error.contains("原子就位文件失败"), "{error}");
        assert_eq!(fs::read(&destination_file).unwrap(), b"old-file");
        // 目录：同理恢复旧目录。
        let destination_dir = root.path().join("asset-dir");
        fs::create_dir_all(&destination_dir).expect("预置旧目录");
        fs::write(destination_dir.join("old.txt"), b"old-dir").expect("写入旧目录文件");
        let error = atomic_replace_dir(&root.path().join("missing-dir"), &destination_dir)
            .expect_err("暂存缺失必须失败");
        assert!(error.contains("原子就位资产失败"), "{error}");
        assert_eq!(fs::read(destination_dir.join("old.txt")).unwrap(), b"old-dir");
    }

    #[test]
    fn atomic_replace_file_fresh_install() {
        let root = tempfile::tempdir().expect("创建测试目录");
        let staged = root.path().join("staged.bin");
        fs::write(&staged, b"fresh").expect("写入暂存文件");
        let destination = root.path().join("nested").join("asset.bin");
        atomic_replace_file(&staged, &destination).expect("首次落位应连带创建父目录");
        assert_eq!(fs::read(&destination).unwrap(), b"fresh");
    }

    #[test]
    fn path_and_tag_guards_cover_their_rejection_tables() {
        for bad in ["", "/abs.bin", "C:\\abs.bin", "a/../b.bin", "a/./b.bin", "a//b.bin", "a\\..\\b.bin", "a:b.bin", "a\0b.bin"] {
            assert!(super::validate_relative_path(bad).is_err(), "必须拒绝：{bad:?}");
        }
        for good in ["a.bin", "dir/sub/a.bin", "dir\\sub\\a.bin", "a b.bin"] {
            super::validate_relative_path(good).expect("合法路径应放行");

        }
        for bad_tag in ["", "a/b", "a\\b", "a..b", "a:b"] {
            assert!(!super::valid_component_tag(bad_tag), "tag 必须拒绝：{bad_tag}");
        }
        for good_tag in ["v1", "v2026.10.19-local.cad2c07b", "release-1.0"] {
            assert!(super::valid_component_tag(good_tag), "tag 应放行：{good_tag}");
        }
        assert!(super::ensure_not_cancelled(&AtomicBool::new(false)).is_ok());
        assert_eq!(
            super::ensure_not_cancelled(&AtomicBool::new(true)).expect_err("取消必须报错"),
            "用户已取消初始化"
        );
    }

    #[test]
    fn require_component_members_names_first_missing_member() {
        let root = tempfile::tempdir().expect("创建测试目录");
        let component = root.path().join("component");
        fs::create_dir_all(component.join("models")).expect("创建组件目录");
        fs::write(component.join("models/det.onnx"), b"stub").expect("写入成员");
        let required = vec![
            component.join("models/det.onnx"),
            component.join("models/rec.onnx"),
        ];
        let error = super::require_component_members(&component, &required)
            .expect_err("缺失成员必须失败");
        assert!(error.contains("推理组件不完整") && error.contains("rec.onnx"), "{error}");
        fs::write(component.join("models/rec.onnx"), b"stub").expect("补写成员");
        super::require_component_members(&component, &required).expect("齐备应通过");
        super::require_component_members(&component, &[]).expect("空清单应通过");
    }

    #[test]
    fn require_inference_members_for_scenario_checks_only_that_scenario() {
        let root = tempfile::tempdir().expect("创建测试目录");
        let component = root.path().join("component");
        fs::create_dir_all(component.join("models/snapshot-ocr")).expect("创建组件目录");
        fs::write(component.join("models/snapshot-ocr/det.onnx"), b"stub").expect("写入快照成员");
        let member = |install_path: &str| super::InferenceMember {
            path: install_path.to_string(),
            install_path: install_path.to_string(),
            size_bytes: 0,
            sha256: String::new(),
        };
        let members = vec![
            member("models/snapshot-ocr/det.onnx"),
            member("models/document-ocr/det.onnx"),
        ];
        super::require_inference_members_for_scenario(&component, "snapshot", &members)
            .expect("快照成员在、文档成员缺失不应影响快照场景");
        let error = super::require_inference_members_for_scenario(
            &component,
            "document",
            &members,
        )
        .expect_err("文档场景缺失其成员必须失败");
        assert!(error.contains("models/document-ocr/det.onnx"), "{error}");
    }


    #[test]
    fn state_asset_root_prefers_configured_state_then_local_then_temporary() {
        let base = tempfile::tempdir().expect("隔离根");
        let state = base.path().join("state");
        let local = base.path().join("local-app-data");
        let temp = base.path().join("temp");
        assert_eq!(
            super::state_asset_root(
                "snap-ocr",
                Some(state.clone()),
                || panic!("已知状态目录不应读取回退位置"),
                || panic!("已知状态目录不应读取临时目录")
            ),
            state.join("snap-ocr")
        );
        assert_eq!(
            super::state_asset_root(
                "snap-ocr",
                None,
                || Some(local.clone().into_os_string()),
                || panic!("已知 LOCALAPPDATA 不应读取临时目录")
            ),
            local.join("JchTools/snap-ocr")
        );
        assert_eq!(
            super::state_asset_root("snap-ocr", None, || None, || temp.clone()),
            temp.join("JchTools/snap-ocr")
        );
    }

    #[test]
    fn cleanup_stale_staging_dirs_only_removes_staging_directories() {
        let root = tempfile::tempdir().expect("创建测试目录");
        let staging = root.path().join(".staging-old");
        fs::create_dir_all(staging.join("inner")).expect("预置残留");
        fs::write(staging.join("inner/download.zip"), b"x").expect("写入残留文件");
        let staging_file = root.path().join(".staging-note");
        fs::write(&staging_file, b"note").expect("预置同名文件条目");
        let keep_dir = root.path().join("licenses");
        fs::create_dir_all(&keep_dir).expect("创建保留目录");
        super::cleanup_stale_staging_dirs(root.path());
        assert!(!staging.exists(), "残留 staging 目录应被清理");
        assert!(staging_file.exists(), "非目录 staging 条目按设计保留");
        assert!(keep_dir.exists());
        // 根不存在：静默返回。
        super::cleanup_stale_staging_dirs(&root.path().join("absent"));
    }

    #[test]
    fn verify_file_distinguishes_missing_size_hash_and_non_file() {
        use sha2::{Digest, Sha256};
        let root = tempfile::tempdir().expect("创建测试目录");
        let file = root.path().join("asset.bin");
        let bytes = b"verify-payload";
        fs::write(&file, bytes).expect("写入资产");
        let digest = hex::encode(Sha256::digest(bytes));
        let cancel = AtomicBool::new(false);
        super::verify_file_with_cancel(&file, bytes.len() as u64, &digest.to_uppercase(), &cancel)
            .expect("大小与摘要（大小写不敏感）应通过");
        let missing = super::verify_file_with_cancel(&root.path().join("absent.bin"), 1, &digest, &cancel)
            .expect_err("缺失文件必须失败");
        assert!(!missing.is_empty());
        let sized = super::verify_file_with_cancel(&file, 999, &digest, &cancel)
            .expect_err("大小不符必须失败");
        assert!(sized.contains("大小"), "{sized}");
        let hashed = super::verify_file_with_cancel(&file, bytes.len() as u64, &"00".repeat(32), &cancel)
            .expect_err("摘要不符必须失败");
        assert!(hashed.contains("SHA256"), "{hashed}");
        let dir_error = super::verify_file_with_cancel(root.path(), 0, &digest, &cancel)
            .expect_err("目录不是普通文件");
        assert!(dir_error.contains("不是普通文件"), "{dir_error}");
        // sha256_file_inner 直查：取消预置返回 Interrupted，缺失文件报错。
        assert_eq!(
            super::sha256_file_inner(&file, None).expect("无取消应成功"),
            digest
        );
        let interrupted = super::sha256_file_inner(&file, Some(&AtomicBool::new(true)))
            .expect_err("预置取消必须中断");
        assert_eq!(interrupted.kind(), std::io::ErrorKind::Interrupted);
        assert!(super::sha256_file_inner(&root.path().join("absent.bin"), None).is_err());
    }

    fn crc32_ieee(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for byte in data {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    fn raw_stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let crc = crc32_ieee(data);
            let offset = out.len() as u32;
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(data);
            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn write_zip(path: &std::path::Path, entries: &[(&str, &[u8])]) {
        use std::io::Write as _;
        let mut writer =
            zip::ZipWriter::new(fs::File::create(path).expect("创建压缩包"));
        for (name, bytes) in entries {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .expect("创建成员");
            writer.write_all(bytes).expect("写入成员");
        }
        writer.finish().expect("完成压缩包");
    }

    #[test]
    fn zip_parent_collision_preserves_existing_file_and_stops_before_later_members() {
        let root = tempfile::tempdir().expect("隔离目录");
        let archive = root.path().join("assets.zip");
        let out = root.path().join("extracted");
        fs::create_dir(&out).expect("解包目录");
        fs::write(out.join("blocked"), b"original").expect("普通文件挡住归档目录");
        write_zip(&archive, &[("blocked/model.onnx", b"model"), ("after", b"later")]);
        let error = super::extract_zip_safely(&archive, &out, &AtomicBool::new(false))
            .expect_err("不能覆盖目录位置上的普通文件");
        assert!(error.contains("创建解包目录失败"), "{error}");
        assert_eq!(fs::read(out.join("blocked")).expect("读取原文件"), b"original");
        assert!(!out.join("after").exists());
    }

    #[test]
    fn zip_extracts_nested_members_and_dir_entries() {
        let root = tempfile::tempdir().expect("创建测试目录");
        let archive = root.path().join("assets.zip");
        write_zip(&archive, &[("a/b.txt", b"bee"), ("c.txt", b"see")]);
        let extracted = root.path().join("extracted");
        fs::create_dir(&extracted).expect("创建解包目录");
        super::extract_zip_safely(&archive, &extracted, &AtomicBool::new(false))
            .expect("正常归档应解包");
        assert_eq!(fs::read(extracted.join("a/b.txt")).unwrap(), b"bee");
        assert_eq!(fs::read(extracted.join("c.txt")).unwrap(), b"see");

        // 顶层目录条目
        let archive2 = root.path().join("assets2.zip");
        write_zip(&archive2, &[("plain/", b""), ("plain/x.txt", b"ex")]);
        let extracted2 = root.path().join("extracted2");
        fs::create_dir(&extracted2).expect("创建解包目录");
        super::extract_zip_safely(&archive2, &extracted2, &AtomicBool::new(false))
            .expect("含目录条目的归档应解包");
        assert_eq!(fs::read(extracted2.join("plain/x.txt")).unwrap(), b"ex");
    }

    #[test]
    fn zip_rejects_traversal_duplicate_symlink_and_cancel() {
        let root = tempfile::tempdir().expect("创建测试目录");
        // 路径越界成员
        let traversal = root.path().join("t.zip");
        write_zip(&traversal, &[("../evil.txt", b"evil")]);
        let out = root.path().join("out-t");
        fs::create_dir(&out).expect("创建目录");
        assert!(super::extract_zip_safely(&traversal, &out, &AtomicBool::new(false)).is_err());
        assert!(!root.path().join("evil.txt").exists());

        // 大小写折叠的重复路径（zip9 读取索引按名去重，精确重名无法形成双条目；
        // Windows 文件系统同名碰撞由 create_new 拒绝且保留首个成员内容）
        let duplicate = root.path().join("d.zip");
        fs::write(&duplicate, raw_stored_zip(&[("same.txt", b"one"), ("SAME.txt", b"two")]))
            .expect("写入手工重复包");
        let out = root.path().join("out-d");
        fs::create_dir(&out).expect("创建目录");
        let error = super::extract_zip_safely(&duplicate, &out, &AtomicBool::new(false))
            .expect_err("重复路径必须拒绝");
        assert!(!error.is_empty(), "{error}");
        assert_eq!(
            fs::read(out.join("same.txt")).expect("首个成员内容保留"),
            b"one"
        );


        // 符号链接成员
        let link_zip = root.path().join("l.zip");
        {
            let mut writer =
                zip::ZipWriter::new(fs::File::create(&link_zip).expect("创建链接包"));
            writer
                .add_symlink(
                    "link.txt",
                    "target.txt",
                    zip::write::SimpleFileOptions::default(),
                )
                .expect("写入符号链接成员");
            writer.finish().expect("完成压缩包");
        }
        let out = root.path().join("out-l");
        fs::create_dir(&out).expect("创建目录");
        let error = super::extract_zip_safely(&link_zip, &out, &AtomicBool::new(false))
            .expect_err("符号链接成员必须拒绝");
        assert!(error.contains("符号链接"), "{error}");

        // 预置取消：打开前即停。
        let error = super::extract_zip_safely(&traversal, &out, &AtomicBool::new(true))
            .expect_err("取消必须停止解包");
        assert_eq!(error, "用户已取消初始化");

        // 不存在 / 非 zip 的归档
        assert!(super::extract_zip_safely(&root.path().join("absent.zip"), &out, &AtomicBool::new(false)).is_err());
        let garbage = root.path().join("garbage.zip");
        fs::write(&garbage, b"not a zip").expect("写坏包");
        assert!(super::extract_zip_safely(&garbage, &out, &AtomicBool::new(false)).is_err());
    }
}
